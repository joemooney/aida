use super::{
    head_sha, host_git_command, is_ancestor, is_store_tree, rebase_in_worktree, StorePullOutcome,
};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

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
        let info = git_dir(&path)?.join("info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("sparse-checkout"), "/.none\n")?;
        let read = ["-c", "core.sparseCheckout=true", "read-tree", "-mu", "HEAD"];
        checked(&path, &read)?;
        let outcome = rebase_in_worktree(&path, target)?;
        (head_sha(&path)?, outcome)
    };

    let same_branch = checked(repo, &["symbolic-ref", "-q", "HEAD"]).is_ok_and(|now| now == branch);
    ensure!(
        same_branch && head_sha(repo).is_ok_and(|head| head == start),
        "store pull refused: the store moved during the pull; nothing was changed"
    );
    checked(repo, &["reset", "--keep", &result])?;
    if let Some(run) = &mut private {
        run.succeeded = true;
    }
    Ok(outcome)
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
