//! Live worktree removal, synchronized with the index it was judged on.
//!
//! The checkout is renamed aside while the registration's `index.lock` is held,
//! then rechecked against the index pinned at entry. Only an unchanged index is
//! deleted. Every other outcome puts the checkout back and keeps the registration.
//! Residual: a writer that ignores `index.lock` after the recheck is not seen.
// trace:BUG-2760 | ai:claude

use crate::git_ops::{host_git_command, retire_missing_registration};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Seams for deterministic race tests; production uses [`Hooks::NONE`].
pub(crate) struct Hooks<'a> {
    pub after_pin: &'a dyn Fn(),
    pub rename: &'a dyn Fn(&Path, &Path) -> std::io::Result<()>,
    pub after_rename: &'a dyn Fn(&Path),
    pub before_commit: &'a dyn Fn() -> Result<()>,
}

impl Hooks<'_> {
    pub const NONE: Hooks<'static> = Hooks {
        after_pin: &|| {},
        rename: &|from, to| fs::rename(from, to),
        after_rename: &|_| {},
        before_commit: &|| Ok(()),
    };
}

/// The registration state a removal was judged on.
#[derive(PartialEq, serde::Serialize)]
struct IndexPin {
    /// SHA-256 of the index bytes; `None` when there is no index.
    index: Option<String>,
    head: String,
}

impl IndexPin {
    fn read(admin: &Path) -> Result<Self> {
        // A split index keeps entries outside `index`, so its digest proves nothing.
        for entry in fs::read_dir(admin)? {
            let name = entry?.file_name();
            let shared = name.as_encoded_bytes().starts_with(b"sharedindex.");
            ensure!(!shared, "its index is split");
        }
        let index = match fs::read(admin.join("index")) {
            Ok(bytes) => {
                let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
                Some(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
            }
            Err(e) if e.kind() == NotFound => None,
            Err(e) => return Err(e).context("read its index"),
        };
        let head = fs::read_to_string(admin.join("HEAD")).context("read its HEAD")?;
        Ok(Self { index, head })
    }
}

/// The registration's `index.lock`, dropped only while it is still ours.
struct IndexLock(PathBuf, Option<u64>);

impl IndexLock {
    fn take(admin: &Path) -> Result<Self> {
        let path = admin.join("index.lock");
        fs::File::create_new(&path)
            .with_context(|| format!("cannot take {} (never stolen)", path.display()))?;
        let inode = inode(&path);
        Ok(Self(path, inode))
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if inode(&self.0) == self.1 {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// What crash recovery needs to finish or undo an interrupted removal.
#[derive(serde::Serialize)]
struct Journal<'a> {
    orig: &'a Path,
    quarantine: PathBuf,
    admin: &'a Path,
    pid: u32,
    boot_id: Option<String>,
    lock_inode: Option<u64>,
    pin: &'a IndexPin,
    phase: &'static str,
    #[serde(skip)]
    file: PathBuf,
}

impl Journal<'_> {
    fn record(&mut self, phase: &'static str) -> Result<()> {
        self.phase = phase;
        crate::fs_atomic::write_atomic(&self.file, serde_json::to_vec(self)?)?;
        #[cfg(unix)]
        fs::File::open(&self.file)?.sync_all()?;
        Ok(())
    }

    /// Undo the rename. A path re-created meanwhile is never overwritten (rename
    /// only replaces an empty directory): the checkout then stays quarantined.
    fn restore(&mut self, cause: anyhow::Error) -> anyhow::Error {
        let (orig, kept) = (self.orig.display(), self.quarantine.display());
        let Err(e) = fs::rename(&self.quarantine, self.orig) else {
            let _ = fs::remove_file(&self.file);
            return cause.context(format!("retained worktree {orig}"));
        };
        let note = format!("retained worktree {orig}: its checkout is at {kept} ({e})");
        let _ = self.record("stranded");
        cause.context(note)
    }
}

/// Remove the live linked worktree at `target`, or keep it and say why.
pub(crate) fn remove_worktree_synchronized(
    repo: &Path,
    target: &Path,
    force: bool,
    hooks: &Hooks,
) -> Result<()> {
    let orig = target.canonicalize()?;
    let retained = || format!("failed to remove worktree {}", orig.display());
    let (common, admin, named) = registration(repo, &orig).with_context(retained)?;
    let pin = IndexPin::read(&admin).with_context(retained)?;
    (hooks.after_pin)();
    let lock = IndexLock::take(&admin).with_context(retained)?;
    let unlocked = absent(&admin.join("locked"));
    ensure!(unlocked, "{}: it is locked", retained());

    let (parent, name) = (orig.parent().with_context(retained)?, orig.file_name());
    let name = name.with_context(retained)?.to_string_lossy();
    let journals = common.join("aida-removals");
    fs::create_dir_all(&journals).with_context(retained)?;
    let file = |n: &String| journals.join(format!("{n}.json"));
    let aside = |n: &String| parent.join(format!(".{name}.aida-removing-{n}"));
    let nonce = (0..3)
        .map(|_| uuid::Uuid::new_v4().simple().to_string())
        .find(|n| absent(&file(n)) && absent(&aside(n)))
        .with_context(retained)?;
    let quarantine = aside(&nonce);
    let mut journal = Journal {
        orig: &orig,
        quarantine: quarantine.clone(),
        admin: &admin,
        pid: std::process::id(),
        boot_id: crate::process_probe::boot_id(Path::new("/proc")).ok(),
        lock_inode: lock.1,
        pin: &pin,
        phase: "",
        file: file(&nonce),
    };
    let renamed = journal.record("quarantined").and_then(|()| {
        // No copy fallback: a mount point (EXDEV, EBUSY) is refused.
        Ok((hooks.rename)(&orig, &quarantine)?)
    });
    if let Err(e) = renamed {
        let _ = fs::remove_file(&journal.file);
        drop(lock);
        if absent(&orig) && absent(&quarantine) {
            // The checkout vanished; this keeps an index that holds staged work.
            return retire_missing_registration(&common, &orig);
        }
        return Err(e).with_context(retained);
    }
    (hooks.after_rename)(&quarantine);

    let committed = recheck(&quarantine, &admin, &pin, force)
        .and_then(|()| (hooks.before_commit)())
        .and_then(|()| {
            ensure!(absent(&orig), "its path was re-created");
            journal.record("committed")?;
            // Git prunes only this registration, since its path is missing. No
            // `--force`, so a checkout re-created here is still checked by git.
            let out = git(&common)
                .args(["worktree", "remove", "--"])
                .arg(&named)
                .output()?;
            let why = String::from_utf8_lossy(&out.stderr);
            ensure!(absent(&admin), "git kept the registration: {why}");
            Ok(())
        });
    if let Err(cause) = committed {
        // Recovery must not finish a removal that is being undone.
        let _ = journal.record("quarantined");
        return Err(journal.restore(cause));
    }
    fs::remove_dir_all(&quarantine)
        .with_context(|| format!("{}: delete {}", retained(), quarantine.display()))?;
    let _ = fs::remove_file(&journal.file);
    Ok(())
}

/// The common dir, admin dir and git's own spelling of `orig`, which must be
/// linked both ways.
fn registration(repo: &Path, orig: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let dot_git = orig.join(".git");
    let link = fs::read_to_string(&dot_git).context("not a linked worktree")?;
    let link = link
        .strip_prefix("gitdir: ")
        .context("malformed .git file")?;
    let admin = orig.join(link.trim_end()).canonicalize()?;
    let back = fs::read_to_string(admin.join("gitdir")).context("read its backlink")?;
    let back = admin.join(back.trim_end());
    let named = back.parent().context("malformed backlink")?.to_path_buf();
    let back = back.canonicalize()?;
    ensure!(back == dot_git, "its registration names {}", back.display());
    let out = git(repo).args(["rev-parse", "--git-common-dir"]).output()?;
    ensure!(out.status.success(), "cannot resolve the repository");
    let common = repo
        .join(String::from_utf8(out.stdout)?.trim_end())
        .canonicalize()?;
    let ours = admin.parent() == Some(common.join("worktrees").as_path());
    ensure!(ours, "it belongs to another repository");
    Ok((common, admin, named))
}

fn recheck(quarantine: &Path, admin: &Path, pin: &IndexPin, force: bool) -> Result<()> {
    let meta = fs::symlink_metadata(quarantine)?;
    ensure!(meta.is_dir(), "its checkout is not a directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = fs::metadata(quarantine.parent().context("no parent")?)?;
        ensure!(meta.dev() == parent.dev(), "its checkout is a mount point");
    }
    ensure!(IndexPin::read(admin)? == *pin, "its index or HEAD changed");
    if force {
        return Ok(());
    }
    // The checks `git worktree remove` makes without `--force`.
    let read = |args: &[&str]| -> Result<String> {
        let mut cmd = git(quarantine);
        cmd.arg("--git-dir").arg(admin);
        cmd.arg("--work-tree").arg(quarantine);
        let out = cmd.env("GIT_OPTIONAL_LOCKS", "0").args(args).output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "cannot check it: {}", stderr.trim());
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let modules = fs::read_dir(admin.join("modules")).is_ok_and(|mut d| d.next().is_some());
    let entries = read(&["ls-files", "--stage"])?;
    let modules = modules || entries.lines().any(|l| l.starts_with("160000 "));
    ensure!(!modules, "it contains submodules");
    let status = read(&["status", "--porcelain", "--ignore-submodules=none"])?;
    ensure!(status.is_empty(), "it contains modified or untracked files");
    Ok(())
}

/// Host git without inherited `GIT_*` overrides. HOME stays: the user's global
/// ignores and filters decide what counts as clean.
fn git(cwd: &Path) -> Command {
    let mut cmd = host_git_command(cwd);
    let kept: Vec<_> = cmd.get_envs().map(|(key, _)| key.to_owned()).collect();
    for (key, _) in crate::exec_context::Environment::capture().to_pairs() {
        if key.as_encoded_bytes().starts_with(b"GIT_") && !kept.contains(&key) {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == NotFound)
}

fn inode(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    return fs::symlink_metadata(path)
        .ok()
        .map(|m| std::os::unix::fs::MetadataExt::ino(&m));
    #[cfg(not(unix))]
    return path.metadata().ok().map(|_| 0);
}

#[cfg(test)]
#[path = "worktree_quarantine_tests.rs"]
mod tests;
