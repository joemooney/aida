//! Replay stays in a private checkout, so a kill during replay leaves the live store as it was.
//! During publication Git locks the branch and HEAD against commits and ref moves.
//! A kill or ref-commit failure after read-tree can leave upstream content staged under the old HEAD, without losing work.
//! A manual branch switch between prepare and read-tree can stage a file on the other branch or stop with Git's error. AIDA never switches the store branch.
//! A kill just before creating the lock or just after unlinking it can leave an empty entry.
use super::{
    abort_failed_store_operation, git_os_str, head_sha, host_git_command, is_ancestor,
    is_store_tree, rebase_in_progress, rebase_in_worktree, with_private_checkout, Arc,
    StorePullOutcome,
};
use anyhow::{ensure, Context, Result};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// trace:BUG-2840 | ai:codex
pub(super) fn rebase_auto_merge_onto(repo: &Path, target: &str) -> Result<StorePullOutcome> {
    if !is_store_tree(repo) {
        return match rebase_in_worktree(repo, target, false) {
            Err(err) if rebase_in_progress(repo) => {
                Err(abort_failed_store_operation(repo, "rebase", err))
            }
            outcome => outcome,
        };
    }
    let branch = checked(repo, &["symbolic-ref", "HEAD"])?;
    let start = head_sha(repo)?;
    if is_ancestor(repo, target, &start)? {
        return Ok(StorePullOutcome::Clean);
    }
    let run;
    let (result, outcome) = if is_ancestor(repo, &start, target)? {
        (target.to_owned(), StorePullOutcome::Clean)
    } else {
        run = PrivateWorktree::allocate(repo)?;
        run.replay(&start, |path| rebase_in_worktree(path, target, true))?
    };

    publish(repo, "pull", &branch, &start, &result)?;
    Ok(outcome)
}

// trace:BUG-2840 | ai:claude
impl PrivateWorktree<'_> {
    /// Run `work` in a new private checkout at `start`; return its HEAD after.
    fn replay<T>(&self, start: &str, work: impl FnOnce(&Path) -> Result<T>) -> Result<(String, T)> {
        let (repo, run) = (self.repo, self);
        let path = run.entry.join(".aida-store");
        let lock = run.lock.as_ref().expect("new entry is locked");
        let mut add = host_git_command(repo);
        #[cfg(unix)]
        super::inherit_lock(&mut add, lock.clone());
        add.args(["worktree", "add", "--no-checkout", "--detach"]);
        checked_command(add.arg(&path).arg(&start))?;
        drop(add);
        let live = fs::canonicalize(repo)?;
        with_private_checkout(&live, &path, lock, || {
            let common = git_path(&path, "--git-common-dir")?;
            let private_git = git_path(&path, "--absolute-git-dir")?;
            ensure!(
                common == git_path(&live, "--git-common-dir")?
                    && private_git != git_path(&live, "--absolute-git-dir")?,
                "private checkout is not linked to the live store with its own Git dir"
            );
            let info = private_git.join("info");
            fs::create_dir_all(&info)?;
            fs::write(info.join("sparse-checkout"), "/.none\n")?;
            let read = ["-c", "core.sparseCheckout=true", "read-tree", "-mu", "HEAD"];
            checked(&path, &read)?;
            let outcome = work(&path)?;
            Ok((head_sha(&path)?, outcome))
        })
    }
}

/// Replay in a private checkout and publish its HEAD if `replay` says so.
/// False if Git lists other settings there; a conflict is true, unpublished.
// trace:BUG-2840 | ai:claude
pub(super) fn replay_and_publish(
    repo: &Path,
    start: &str,
    replay: impl FnOnce(&Path) -> Result<bool>,
) -> Result<bool> {
    let branch = checked(repo, &["symbolic-ref", "HEAD"])?;
    let run = PrivateWorktree::allocate(repo)?;
    // Compared as bytes, so a value that is not UTF-8 cannot look equal.
    let list = |at: &Path| checked(at, &["config", "-z", "--list"]).ok();
    let (result, replayed) = run.replay(start, |path| {
        let same = list(repo).is_some_and(|live| list(path) == Some(live));
        same.then(|| replay(path)).transpose()
    })?;
    match replayed {
        None => return Ok(false),
        Some(true) => publish(repo, "rollback", &branch, start, &result)?,
        Some(false) => {}
    }
    Ok(true)
}

fn publish(repo: &Path, what: &str, branch: &[u8], start: &str, result: &str) -> Result<()> {
    // trace:BUG-2840 | ai:claude
    let moved =
        format!("store {what} refused: the store moved during the {what}; nothing was changed");
    let reflog = format!("aida {what}");
    publication_git(repo)?
        .args(["update-index", "-q", "--refresh"])
        .output()?;
    let name = branch.strip_suffix(b"\n").context("missing branch name")?;
    let mut child = publication_git(repo)?
        .args(["update-ref", "-m", &reflog, "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Drain stderr for the whole transaction so a chatty child cannot block
    // on a full pipe while we wait for its reply. trace:BUG-2840 | ai:claude
    let mut errors = child.stderr.take().expect("piped stderr");
    let drain = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = errors.read_to_end(&mut bytes);
        bytes
    });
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
            writeln!(input, " {result} {start}")?;
            writeln!(input, "update ORIG_HEAD {start}\nprepare")?;
            expect_reply("start: ok\n")?;
            expect_reply("prepare: ok\n")
        })()
        .context(moved.clone())?;
        checked(repo, &["symbolic-ref", "-q", "HEAD"])
            .ok()
            .filter(|now| now == branch)
            .context(moved.clone())
            .and_then(|_| {
                let mut read = publication_git(repo)?; // trace:BUG-2840 | ai:claude
                checked_command(read.args(["read-tree", "-m", "-u", start, result]))
            })
            .inspect_err(|_| {
                let _ = writeln!(input, "abort");
            })?;
        writeln!(input, "commit")?;
        expect_reply("commit: ok\n")
    })();
    drop(input);
    let output = child.wait_with_output()?; // drains stdout, then waits
    let errors = drain.join().unwrap_or_default(); // trace:BUG-2840 | ai:claude
    let stderr = String::from_utf8_lossy(&errors);
    publication.map_err(|err| match stderr.trim() {
        "" => err,
        text => anyhow::anyhow!("{err:#}: {text}"),
    })?;
    ensure!(output.status.success(), "update-ref failed: {stderr}");
    Ok(())
}

/// A Git child of publication on the live store. It inherits the store write
/// lock this thread holds, so no writer starts before the child exits, even
/// when AIDA is killed. Only these children get it, and only through the
/// hardened store builder (fsmonitor off, hooks pinned to the verified set).
// trace:BUG-2840 | ai:claude
pub(super) fn publication_git(repo: &Path) -> Result<Command> {
    let mut cmd = host_git_command(repo);
    #[cfg(unix)]
    {
        let lock = crate::db::held_store_write_lock(repo)
            .context("store pull refused: publication needs the store write lock")?;
        super::inherit_lock(&mut cmd, Arc::new(lock));
    }
    Ok(cmd)
}

struct PrivateWorktree<'a> {
    repo: &'a Path,
    entry: PathBuf,
    lock: Option<Arc<File>>,
}

impl<'a> PrivateWorktree<'a> {
    fn allocate(repo: &'a Path) -> Result<Self> {
        let root = git_path(repo, "--absolute-git-dir")?.join("aida-pull");
        fs::create_dir_all(&root)?;
        require_directory(&root)?;
        for entry in fs::read_dir(&root)? {
            retire(repo, &entry?.path(), Duration::ZERO);
        }
        let entry = root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&entry)?;
        let lock = File::create_new(entry.join("lock"))?;
        FileExt::try_lock_exclusive(&lock)?;
        Ok(Self {
            repo,
            entry,
            lock: Some(Arc::new(lock)),
        })
    }
}

impl Drop for PrivateWorktree<'_> {
    fn drop(&mut self) {
        drop(self.lock.take());
        // Another thread may have forked and still holds a copy until exec.
        retire(self.repo, &self.entry, Duration::from_secs(1));
    }
}

fn retire(repo: &Path, entry: &Path, wait: Duration) {
    if let Err(err) = cleanup(repo, entry, wait) {
        eprintln!("warning: store pull could not clean up {entry:?}: {err:#}");
    }
}

pub(super) fn cleanup(repo: &Path, entry: &Path, wait: Duration) -> Result<()> {
    let name = entry.file_name().unwrap_or_default().as_encoded_bytes();
    if uuid::Uuid::try_parse_ascii(name).is_err() || !entry.symlink_metadata()?.is_dir() {
        return Ok(());
    }
    for child in fs::read_dir(entry)? {
        if !matches!(child?.file_name().to_str(), Some("lock" | ".aida-store")) {
            return Ok(());
        }
    }
    let lock_path = entry.join("lock");
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    // Read/write: Linux NFS refuses flock on a read-only descriptor.
    // trace:BUG-2840 | ai:claude
    let Ok(lock) = options.read(true).write(true).open(&lock_path) else {
        return Ok(());
    };
    if !lock.metadata()?.is_file() {
        return Ok(());
    }
    let deadline = Instant::now() + wait;
    while let Err(err) = FileExt::try_lock_exclusive(&lock) {
        if !crate::file_lock::is_lock_contended(&err) {
            return Err(err.into());
        }
        if Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    require_directory(entry.parent().context("store pull entry has no parent")?)?;
    let path = entry.join(".aida-store");
    match fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    // The missing checkout can be removed even when its .git was never
    // written. Double force clears an interrupted add's initializing lock.
    // No `-z` (Git 2.36): store admission also takes older Git. The path is
    // AIDA's own `<uuid>/.aida-store` under the store's Git dir, which holds
    // no newline, so its exact `worktree <path>` line identifies it.
    // trace:BUG-2840 | ai:claude
    let listed = checked(repo, &["worktree", "list", "--porcelain"])?;
    let line = [b"worktree ", path.as_os_str().as_encoded_bytes()].concat();
    if listed.split(|&b| b == b'\n').any(|record| record == line) {
        let mut remove = host_git_command(repo);
        checked_command(remove.args(["worktree", "remove", "-f", "-f"]).arg(path))?;
    }
    fs::remove_file(lock_path)?;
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

fn git_path(repo: &Path, selector: &str) -> Result<PathBuf> {
    let bytes = checked(repo, &["rev-parse", "--path-format=absolute", selector])?;
    let path = bytes.strip_suffix(b"\n").context("missing git directory")?;
    Ok(fs::canonicalize(git_os_str(path)?)?)
}

fn checked(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    checked_command(host_git_command(repo).args(args))
}

fn checked_command(cmd: &mut Command) -> Result<Vec<u8>> {
    let output = cmd.output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{}", stderr.trim());
    Ok(output.stdout)
}
