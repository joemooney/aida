// trace:BUG-2844 | ai:codex
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

#[derive(Debug, thiserror::Error)]
#[error("refusing to delete {0}: this is the primary checkout; AIDA never deletes it")]
pub struct PrimaryCheckoutRefusal(PathBuf);

fn absent<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn directory(path: &Path) -> io::Result<bool> {
    match absent(fs::symlink_metadata(path))? {
        Some(meta) if meta.is_symlink() => Err(io::Error::other("symlink in checkout evidence")),
        meta => Ok(meta.is_some_and(|meta| meta.is_dir())),
    }
}

/// Git registers each linked worktree as an entry in this folder, so an empty
/// one protects nothing. An unreadable folder or first entry is an error.
// trace:BUG-2844 | ai:claude
fn has_linked_worktree(worktrees: &Path) -> io::Result<bool> {
    if !directory(worktrees)? {
        return Ok(false);
    }
    Ok(fs::read_dir(worktrees)?.next().transpose()?.is_some())
}

pub fn refuse_primary_checkout(path: &Path, project: &Path) -> Result<(), PrimaryCheckoutRefusal> {
    if matches!(is_primary_checkout(path, project), Ok(false)) {
        return Ok(());
    }
    Err(PrimaryCheckoutRefusal(path.into()))
}

/// Whether `path` is a primary checkout of `project`: the project root, a
/// checkout whose `.git` directory registers a linked worktree, or the
/// checkout whose objects a seat of `project` borrows. Callers refuse on an
/// error, so evidence that cannot be read keeps the tree.
// trace:BUG-2844 | ai:claude
pub fn is_primary_checkout(path: &Path, project: &Path) -> io::Result<bool> {
    // Nothing is there to delete; any other spelling must resolve.
    if absent(fs::symlink_metadata(path))?.is_none() {
        return Ok(false);
    }
    let path = path.canonicalize()?;
    if absent(project.canonicalize())?.as_ref() == Some(&path) {
        return Ok(true);
    }
    let git = path.join(".git");
    // A gitfile is a linked worktree; only a real `.git` holds objects.
    match absent(fs::symlink_metadata(&git))? {
        Some(meta) if meta.is_symlink() => Ok(absent(fs::metadata(&git))?.is_some()),
        Some(meta) if meta.is_dir() => Ok(has_linked_worktree(&git.join("worktrees"))?
            || seat_borrows_objects_of(&path, project)?),
        _ => Ok(false),
    }
}

/// Whether a seat leased in `project` lists `checkout`'s object store in its
/// alternates. Seats come from the host's lease records, and each alternates
/// file is read with the bounded no-follow reader (a FIFO cannot block it).
// trace:BUG-2844 | ai:claude
fn seat_borrows_objects_of(checkout: &Path, project: &Path) -> io::Result<bool> {
    let Some(objects) = absent(checkout.join(".git/objects").canonicalize())? else {
        return Ok(false);
    };
    if let Err(error) = fs::read_dir(project.join(".aida/sessions")) {
        absent(Err::<(), _>(error))?;
    }
    for seat in crate::seat_clone_detect::clone_lease_roots(project) {
        let seat_objects = seat.join(".git/objects");
        let alternates = seat_objects.join("info/alternates");
        // A seat with no alternates, or a gitfile seat, borrows nothing.
        let body = match crate::seat_clone_detect::read_regular_file_result(&alternates) {
            Ok(body) => body,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                continue
            }
            Err(e) => return Err(e),
        };
        for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if absent(seat_objects.join(line).canonicalize())?.as_ref() == Some(&objects) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn remove_checkout(path: &Path, project: &Path) -> anyhow::Result<()> {
    refuse_primary_checkout(path, project)?;
    Ok(fs::remove_dir_all(path)?)
}

// trace:BUG-2844 | ai:claude
#[cfg(test)]
mod tests {
    use super::*;

    /// A project root and a separate clone, both with an empty `.git/worktrees`.
    fn checkouts() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let (project, clone) = (tmp.path().join("main"), tmp.path().join("clone"));
        for checkout in [&project, &clone] {
            fs::create_dir_all(checkout.join(".git/worktrees")).unwrap();
        }
        (tmp, project, clone)
    }

    #[test]
    fn bug_2844_only_a_registered_worktree_makes_a_clone_primary() {
        let (_tmp, project, clone) = checkouts();
        let entry = clone.join(".git/worktrees/linked");
        assert!(refuse_primary_checkout(&clone, &project).is_ok());
        fs::create_dir(&entry).unwrap();
        assert!(refuse_primary_checkout(&clone, &project).is_err());
        fs::remove_dir(&entry).unwrap();
        fs::write(&entry, "").unwrap();
        assert!(refuse_primary_checkout(&clone, &project).is_err());
    }

    #[test]
    fn bug_2844_project_root_with_empty_worktrees_is_refused() {
        let (_tmp, project, _clone) = checkouts();
        assert!(refuse_primary_checkout(&project, &project).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn bug_2844_unreadable_worktrees_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root reads a mode 000 directory
        }
        let (_tmp, project, clone) = checkouts();
        let worktrees = clone.join(".git/worktrees");
        let chmod = |mode| fs::set_permissions(&worktrees, fs::Permissions::from_mode(mode));
        chmod(0o000).unwrap();
        let refused = refuse_primary_checkout(&clone, &project).is_err();
        chmod(0o700).unwrap();
        assert!(refused);
    }

    #[cfg(unix)]
    #[test]
    fn bug_2844_symlinked_worktrees_is_refused() {
        let (tmp, project, clone) = checkouts();
        let (worktrees, empty) = (clone.join(".git/worktrees"), tmp.path().join("empty"));
        fs::create_dir(&empty).unwrap();
        fs::remove_dir(&worktrees).unwrap();
        std::os::unix::fs::symlink(&empty, &worktrees).unwrap();
        assert!(refuse_primary_checkout(&clone, &project).is_err());
    }
}
