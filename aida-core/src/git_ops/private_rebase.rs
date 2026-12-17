//! Replay stays in a private checkout until publication. A Git ref transaction
//! holds the branch and HEAD locks while the live index and worktree are updated.
use super::{
    head_sha, host_git_command, is_ancestor, is_store_tree, rebase_in_worktree, StorePullOutcome,
};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

// trace:BUG-2840 | ai:codex
pub(super) fn rebase_auto_merge_onto(repo: &Path, target: &str) -> Result<StorePullOutcome> {
    let branch = checked(repo, &["symbolic-ref", "HEAD"])?;
    let start = head_sha(repo)?;
    if is_ancestor(repo, target, &start)? {
        return Ok(StorePullOutcome::Clean);
    }
    let mut private = None;
    let (result, outcome) = if is_ancestor(repo, &start, target)? {
        (target.to_owned(), StorePullOutcome::Clean)
    } else {
        let run = private.insert(PrivateWorktree::allocate(repo)?);
        let path = run.entry.join(run.leaf);
        let arg = std::str::from_utf8(path.as_os_str().as_encoded_bytes())?;
        checked(
            repo,
            &["worktree", "add", "--no-checkout", "--detach", arg, &start],
        )?;
        let private_git = git_dir(&path)?;
        if private_git == git_dir(repo)? {
            anyhow::bail!("private checkout uses live Git dir");
        }
        let info = private_git.join("info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("sparse-checkout"), "/.none\n")?;
        let read = ["-c", "core.sparseCheckout=true", "read-tree", "-mu", "HEAD"];
        checked(&path, &read)?;
        let outcome = rebase_in_worktree(&path, target)?;
        (head_sha(&path)?, outcome)
    };

    publish(repo, &branch, &start, &result)?;
    if let Some(run) = &mut private {
        run.succeeded = true;
    }
    Ok(outcome)
}

fn publish(repo: &Path, branch: &[u8], start: &str, result: &str) -> Result<()> {
    const MOVED: &str = "store pull refused: the store moved during the pull; nothing was changed";
    super::git(repo, &["update-index", "-q", "--refresh"])?;
    let name = branch.strip_suffix(b"\n").context("missing branch name")?;
    let mut child = host_git_command(repo)
        .args(["update-ref", "-m", "aida pull", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().expect("piped stdin");
    let mut replies = BufReader::new(child.stdout.as_mut().expect("piped stdout"));
    let mut expect_reply = |expected: &str| -> Result<()> {
        let mut line = String::new();
        replies.read_line(&mut line)?;
        ensure!(line == expected, "unexpected update-ref reply: {line:?}");
        Ok(())
    };
    let publication = (|| -> Result<()> {
        (|| -> Result<()> {
            input.write_all(b"start\nupdate ")?;
            input.write_all(name)?;
            writeln!(input, " {result} {start}\nprepare")?;
            expect_reply("start: ok\n")?;
            expect_reply("prepare: ok\n")
        })()
        .context(MOVED)?;
        checked(repo, &["symbolic-ref", "-q", "HEAD"])
            .ok()
            .filter(|now| now == branch)
            .context(MOVED)
            .and_then(|_| checked(repo, &["read-tree", "-m", "-u", start, result]))
            .inspect_err(|_| {
                let _ = writeln!(input, "abort");
            })?;
        writeln!(input, "commit")?;
        expect_reply("commit: ok\n")
    })();
    drop(input);
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    publication.map_err(|err| match stderr.trim() {
        "" => err,
        text => anyhow::anyhow!("{err:#}: {text}"),
    })?;
    ensure!(output.status.success(), "update-ref failed: {stderr}");
    Ok(())
}

struct PrivateWorktree<'a> {
    repo: &'a Path,
    entry: PathBuf,
    leaf: &'static str,
    succeeded: bool,
}

impl<'a> PrivateWorktree<'a> {
    fn allocate(repo: &'a Path) -> Result<Self> {
        let leaf = if is_store_tree(repo) {
            ".aida-store"
        } else {
            "store"
        };
        let root = git_dir(repo)?.join("aida-pull");
        fs::create_dir_all(&root)?;
        require_directory(&root)?;
        let entries = fs::read_dir(&root)?.collect::<std::io::Result<Vec<_>>>()?;
        for entry in &entries {
            require_directory(&entry.path())?;
        }
        for entry in entries {
            cleanup(repo, &entry.path(), leaf)?;
        }
        let entry = root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&entry)?;
        Ok(Self {
            repo,
            entry,
            leaf,
            succeeded: false,
        })
    }
}

impl Drop for PrivateWorktree<'_> {
    fn drop(&mut self) {
        match cleanup(self.repo, &self.entry, self.leaf) {
            Err(err) if self.succeeded => eprintln!(
                "warning: store pull could not clean up {}: {err:#}",
                self.entry.display()
            ),
            _ => {}
        }
    }
}

fn cleanup(repo: &Path, entry: &Path, leaf: &str) -> Result<()> {
    require_directory(entry.parent().context("store pull entry has no parent")?)?;
    require_directory(entry)?;
    let path = entry.join(leaf);
    match fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    // The missing checkout can be removed even when its .git was never
    // written. Double force clears an interrupted add's initializing lock.
    let listed = checked(repo, &["worktree", "list", "--porcelain", "-z"])?;
    if listed.split(|&b| b == 0).any(|record| {
        record.strip_prefix(b"worktree ") == Some(path.as_os_str().as_encoded_bytes())
    }) {
        let arg = std::str::from_utf8(path.as_os_str().as_encoded_bytes())?;
        checked(repo, &["worktree", "remove", "-f", "-f", arg])?;
    }
    fs::remove_dir(entry)?;
    Ok(())
}

fn require_directory(path: &Path) -> Result<()> {
    let real_dir = fs::symlink_metadata(path)?.is_dir();
    let path = path.display();
    ensure!(
        real_dir,
        "store pull cleanup refused: {path} is not a real directory"
    );
    Ok(())
}

fn git_dir(repo: &Path) -> Result<PathBuf> {
    let bytes = checked(repo, &["rev-parse", "--absolute-git-dir"])?;
    let path = bytes.strip_suffix(b"\n").context("missing git directory")?;
    Ok(fs::canonicalize(std::str::from_utf8(path)?)?)
}

fn checked(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = host_git_command(repo).args(args).output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{}", stderr.trim());
    Ok(output.stdout)
}
