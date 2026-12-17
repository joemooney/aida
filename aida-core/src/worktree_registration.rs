use std::fs::{self, File, Metadata};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::{ffi::OsStr, io::ErrorKind};

// How a registration-clear attempt for an absent lease path ended.
// trace:BUG-1694 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationClearOutcome {
    /// The stale admin registration was removed.
    Cleared,
    /// The path could not be confirmed unoccupied (or the removal itself
    /// failed), so the registration was kept. Fail closed: a stale
    /// registration is strictly better than orphaning a live worktree.
    Declined,
    /// No admin registration names this path (or the repository state was
    /// unreadable); there was nothing to clear.
    NoRegistration,
}

pub fn inspect_missing_registration(
    project_root: &std::path::Path,
    worktree_path: &std::path::Path,
    pinned_tip: Option<&str>,
    dry_run: bool,
    include_locked: bool,
    before_clear: impl FnOnce(),
    after_final_check: impl FnOnce(),
) -> RegistrationClearOutcome {
    if !worktree_path.is_absolute() {
        return RegistrationClearOutcome::Declined;
    }
    if worktree_path.exists() {
        return RegistrationClearOutcome::Declined;
    }
    before_clear();
    if worktree_path.exists() {
        return RegistrationClearOutcome::Declined;
    }

    // Unreadable repository state cannot establish that no registration names
    // this path — decline loudly rather than fall through to branch deletion.
    // trace:BUG-1694 | ai:claude
    let output = crate::git_ops::host_git_command(project_root)
        .args(["rev-parse", "--git-common-dir"])
        .output();
    let Ok(output) = output else {
        return RegistrationClearOutcome::Declined;
    };
    if !output.status.success() {
        return RegistrationClearOutcome::Declined;
    }
    let common_dir = std::path::PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let common_dir = if common_dir.is_absolute() {
        common_dir
    } else {
        project_root.join(common_dir)
    };
    let worktrees_dir = common_dir.join("worktrees");
    let expected_gitdir = worktree_path.join(".git");
    // A missing worktrees dir means no registrations exist at all (the common
    // already-pruned case); any OTHER read failure is unreadable state and
    // declines like the above. trace:BUG-1694 | ai:claude
    let entries = match std::fs::read_dir(worktrees_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return RegistrationClearOutcome::NoRegistration;
        }
        Err(_) => return RegistrationClearOutcome::Declined,
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return RegistrationClearOutcome::Declined;
        };
        let admin_dir = entry.path();
        let Ok(gitdir) = std::fs::read_to_string(admin_dir.join("gitdir")) else {
            return RegistrationClearOutcome::Declined;
        };
        if worktree_gitdir_matches(gitdir.trim(), &expected_gitdir) {
            if worktree_path.exists() {
                return RegistrationClearOutcome::Declined;
            }
            let absent = |name| matches!(std::fs::symlink_metadata(admin_dir.join(name)), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
            if !include_locked && !absent("locked") {
                return RegistrationClearOutcome::Declined;
            }
            if dry_run {
                return if absent("index.lock")
                    && registered_index_matches_tip(&admin_dir, pinned_tip)
                {
                    RegistrationClearOutcome::Cleared
                } else {
                    RegistrationClearOutcome::Declined
                };
            }
            after_final_check();
            if std::fs::create_dir(worktree_path).is_err() {
                return RegistrationClearOutcome::Declined;
            }
            let lock = admin_dir.join("index.lock");
            let removed = std::fs::File::create_new(&lock).is_ok_and(|_writer_guard| {
                // Rename the whole locked directory first. Recursive removal alone
                // could unlink index.lock while the old registration still exists.
                let retired = registered_index_matches_tip(&admin_dir, pinned_tip)
                    && tempfile::tempdir_in(&common_dir).is_ok_and(|quarantine| {
                        std::fs::rename(&admin_dir, quarantine.path().join("registration")).is_ok()
                    });
                if !retired {
                    let _ = std::fs::remove_file(lock);
                }
                retired
            });
            // Release the claim on both outcomes; non-recursive, so a creator
            // that already populated the empty directory keeps it (ENOTEMPTY).
            let _ = std::fs::remove_dir(worktree_path);
            return if removed {
                RegistrationClearOutcome::Cleared
            } else {
                RegistrationClearOutcome::Declined
            };
        }
    }
    RegistrationClearOutcome::NoRegistration
}

fn link(path: &Path, prefix: &[u8]) -> Option<PathBuf> {
    let bytes = crate::seat_clone_detect::read_regular_file_bytes(path).ok()?;
    let bytes = bytes.strip_prefix(prefix)?;
    let end = bytes.iter().rposition(|b| !matches!(b, b'\n' | b'\r'))?;
    Some(path.with_file_name(OsStr::from_bytes(&bytes[..=end])))
}

fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn same_path(a: &Path, b: &Path) -> bool {
    let metadata = |path: &Path| path.canonicalize()?.metadata();
    matches!((metadata(a), metadata(b)), (Ok(a), Ok(b)) if same_inode(&a, &b))
}

fn linked_registration(root: &Path, target: &Path) -> anyhow::Result<Option<(PathBuf, PathBuf)>> {
    let output = crate::git_ops::host_git_command(root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()?;
    anyhow::ensure!(output.status.success(), "unreadable Git common directory");
    let bytes = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    let admins = Path::new(OsStr::from_bytes(bytes)).join("worktrees");
    let entries = match fs::read_dir(admins) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let backlink = link(&target.join(".git"), b"gitdir: ");
    let mut found = None;
    for entry in entries {
        let admin = entry?.path();
        let reverse = backlink
            .as_ref()
            .is_some_and(|path| same_path(path, &admin));
        let gitfile = link(&admin.join("gitdir"), b"");
        let checkout = gitfile.as_deref().and_then(Path::parent);
        let forward = checkout.is_some_and(|path| path == target || same_path(path, target));
        if forward || reverse {
            let name = gitfile.as_deref().and_then(Path::file_name);
            let valid = forward && reverse && name == Some(OsStr::new(".git"));
            let location = admin.display();
            anyhow::ensure!(valid && found.is_none(), "Git links disagree at {location}");
            found = Some((admin, checkout.unwrap().canonicalize()?));
        }
    }
    Ok(found)
}

struct RemovalLock(PathBuf, File);
impl Drop for RemovalLock {
    fn drop(&mut self) {
        if self.1.metadata().is_ok_and(|ours| {
            fs::symlink_metadata(&self.0).is_ok_and(|current| same_inode(&ours, &current))
        }) {
            let _ = fs::remove_file(&self.0);
        }
    }
}

// trace:BUG-2760 | ai:codex
pub(crate) fn remove_registered_worktree(
    root: &Path,
    path: &Path,
    force: bool,
    before_lock: impl FnOnce(),
    remove: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let target = root.join(path);
    crate::primary_checkout::refuse_primary_checkout(&target, root)?;
    if !target.try_exists()? {
        return crate::git_ops::retire_missing_registration(root, path);
    }
    let shown = target.display();
    let kept = |reason| {
        anyhow::anyhow!("Kept worktree {shown}: {reason}. Nothing was deleted. Inspect it with \"git -C {shown} status\".")
    };
    let target = target.canonicalize().map_err(|e| kept(e.to_string()))?;
    let Some((admin, checkout)) =
        linked_registration(root, &target).map_err(|e| kept(e.to_string()))?
    else {
        return remove(&target);
    };
    before_lock();
    let lock_path = admin.join("index.lock");
    let file = File::create_new(&lock_path).map_err(|e| {
        let lock = lock_path.display();
        kept(match e.kind() {
            ErrorKind::AlreadyExists => {
                format!("{lock} exists; if no git command is running there, delete that one file")
            }
            _ => format!("could not create {lock}: {e}"),
        })
    })?;
    let lock = RemovalLock(lock_path, file);
    if !checkout.try_exists()? {
        drop(lock);
        crate::git_ops::retire_missing_registration(root, &checkout)?;
        let retired = !admin.try_exists()?;
        return retired
            .then_some(())
            .ok_or_else(|| kept("registration remains".into()));
    }
    anyhow::ensure!(
        force || registered_index_matches_tip(&admin, None),
        kept("the index differs from HEAD or cannot be verified".into())
    );
    remove(&checkout)
}

// The linked checkout can disappear while its index still holds staged work.
// Callers without a previously pinned branch tip use the registration's own HEAD.
// trace:BUG-2749 | ai:codex
fn registered_index_matches_tip(admin: &std::path::Path, pinned_tip: Option<&str>) -> bool {
    if !std::fs::symlink_metadata(admin.join("index")).is_ok_and(|m| m.is_file()) {
        return false;
    }
    // Preserve split indexes (including shared snapshots) for manual recovery.
    if !std::fs::read_dir(admin).is_ok_and(|mut entries| {
        entries.all(|entry| {
            entry.is_ok_and(|e| {
                !e.file_name()
                    .as_encoded_bytes()
                    .starts_with(b"sharedindex.")
            })
        })
    }) {
        return false;
    }
    let git = || {
        let mut cmd = crate::git_ops::host_git_command(admin);
        // Keep the builder's explicit safeguards while excluding inherited Git
        // overrides that could redirect the index, refs, or object database.
        let env: Vec<_> = cmd
            .get_envs()
            .filter_map(|(key, value)| value.map(|v| (key.to_owned(), v.to_owned())))
            .collect();
        cmd.env_clear()
            .envs(env)
            .args(["--no-replace-objects", "--git-dir=.", "--work-tree=."]);
        cmd
    };
    let Ok(head) = git()
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
    else {
        return false;
    };
    let Ok(tip) = std::str::from_utf8(&head.stdout) else {
        return false;
    };
    let tip = tip.trim();
    let algorithm = match tip.len() {
        40 => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        64 => &ring::digest::SHA256,
        _ => return false,
    };
    let Ok(index) = std::fs::read(admin.join("index")) else {
        return false;
    };
    let Some(body_len) = index.len().checked_sub(algorithm.output_len()) else {
        return false;
    };
    let (body, checksum) = index.split_at(body_len);
    head.status.success()
        && ring::digest::digest(algorithm, body).as_ref() == checksum
        && pinned_tip.is_none_or(|pinned| pinned == tip)
        && git()
            .args([
                "diff-index",
                "--cached",
                "--quiet",
                "--ita-visible-in-index",
                "--ignore-submodules=none",
                tip,
                "--",
            ])
            .output()
            .is_ok_and(|out| out.status.success())
}

// Windows' Git for Windows and `std::fs::canonicalize` can spell the same
// worktree with different separator, case, or `\\?\` prefix forms. The path
// is already constrained to an absolute path from this lease; normalize those
// Windows spelling differences before matching the stale administrative link.
// trace:BUG-1777 | ai:codex
fn worktree_gitdir_matches(recorded: &str, expected: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        let key = |path: &str| {
            let path = path.replace('\\', "/");
            let path = path
                .strip_prefix("//?/UNC/")
                .map(|unc| format!("//{unc}"))
                .or_else(|| path.strip_prefix("//?/").map(str::to_string))
                .unwrap_or(path);
            path.trim_end_matches('/').to_ascii_lowercase()
        };
        return key(recorded) == key(&expected.to_string_lossy());
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(recorded) == expected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_ops::{remove_at, remove_worktree_unguarded};

    fn git(dir: &Path, args: &[&str]) -> String {
        let mut cmd = crate::test_git::git_command();
        let out = cmd.current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", out);
        String::from_utf8(out.stdout).unwrap()
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (root, tree) = (dir.path().join("repo"), dir.path().join("tree"));
        git(dir.path(), &["init", "-q", "repo"]);
        fs::write(root.join("tracked"), "base").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "t@example.com"]);
        git(&root, &["commit", "-qm", "init"]);
        let path = tree.to_str().unwrap();
        git(&root, &["worktree", "add", "--detach", path]);
        let admin = root.join(".git/worktrees/tree");
        (dir, root, tree, admin)
    }

    #[test]
    fn bug_2760_staged_checkout_disappears_before_lock() {
        for force in [false, true] {
            let (_dir, root, tree, admin) = fixture();
            let stage_then_delete = || {
                fs::write(tree.join("tracked"), "staged").unwrap();
                git(&tree, &["add", "tracked"]);
                fs::remove_dir_all(&tree).unwrap();
            };
            let result = remove_registered_worktree(&root, &tree, force, stage_then_delete, |p| {
                remove_at(&root, p, force)
            });
            assert!(result.is_err());
            assert_eq!(git(&admin, &["--git-dir=.", "show", ":tracked"]), "staged");
        }
    }

    #[test]
    fn bug_2760_refuses_dirty_checkout() {
        for (file, staged, hide) in [
            ("tracked", true, false),
            ("tracked", false, false),
            ("untracked", false, false),
            ("untracked", false, true),
        ] {
            let (_dir, root, tree, admin) = fixture();
            fs::write(tree.join(file), "work").unwrap();
            if staged {
                git(&tree, &["add", file]);
            }
            if hide {
                git(&root, &["config", "status.showUntrackedFiles", "no"]);
            }
            assert!(remove_worktree_unguarded(&root, &tree, false).is_err());
            assert!(tree.is_dir() && admin.is_dir() && !admin.join("index.lock").exists());
        }
    }

    #[test]
    fn bug_2760_existing_lock() {
        let (_dir, root, tree, admin) = fixture();
        let lock = admin.join("index.lock");
        fs::write(&lock, "busy").unwrap();
        for force in [false, true] {
            let error = remove_worktree_unguarded(&root, &tree, force).unwrap_err();
            assert!(error.to_string().contains(lock.to_str().unwrap()));
            assert_eq!(fs::read_to_string(&lock).unwrap(), "busy");
        }
    }

    #[test]
    fn bug_2760_git_refusal_releases_only_our_lock() {
        let (_dir, root, tree, admin) = fixture();
        let lock = admin.join("index.lock");
        git(&root, &["worktree", "lock", tree.to_str().unwrap()]);
        let error = remove_worktree_unguarded(&root, &tree, true).unwrap_err();
        assert!(error.to_string().contains("locked working tree") && !lock.exists());
        let replace_lock = |path: &Path| {
            let result = remove_at(&root, path, true);
            fs::remove_file(&lock).unwrap();
            fs::write(&lock, "replacement").unwrap();
            result
        };
        remove_registered_worktree(&root, &tree, true, || {}, replace_lock).unwrap_err();
        assert_eq!(fs::read_to_string(&lock).unwrap(), "replacement");
    }
}
