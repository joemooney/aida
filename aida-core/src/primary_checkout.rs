//! The primary-checkout delete guard (BUG-2844).
//!
//! A seat (private clone or gitfile worktree) is disposable; the primary
//! checkout is not. It owns the object store every seat borrows through
//! `.git/objects/info/alternates`, and the `.git/worktrees/` registry every
//! linked worktree points at. Deleting it once stopped every lane on a host.
//! Every AIDA path that deletes a seat or clone directory asks
//! [`refuse_primary_checkout`] first.
// trace:BUG-2844 | ai:claude

use std::path::{Path, PathBuf};

/// Why `path` is a primary checkout, or `None` when it is not one (or does
/// not exist, so there is nothing to delete). `project_root` is the caller's
/// main checkout.
pub fn primary_checkout_reason(path: &Path, project_root: &Path) -> Option<String> {
    let canon = path.canonicalize().ok()?;
    if project_root.canonicalize().ok().as_deref() == Some(canon.as_path()) {
        return Some("it is the project root".to_string());
    }
    let git = canon.join(".git");
    // A gitfile seat or a missing `.git` never owns an object store.
    if !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    if git.join("worktrees").is_dir() {
        return Some(".git is a directory with linked worktrees".to_string());
    }
    let objects = git.join("objects").canonicalize().ok()?;
    alternates_borrower(&canon, &objects)
        .map(|seat| format!("{} borrows its objects through alternates", seat.display()))
}

/// True when `path` is a primary checkout; see [`primary_checkout_reason`].
pub fn is_primary_checkout(path: &Path, project_root: &Path) -> bool {
    primary_checkout_reason(path, project_root).is_some()
}

/// Refuse to delete `path` when it is a primary checkout.
pub fn refuse_primary_checkout(path: &Path, project_root: &Path) -> anyhow::Result<()> {
    match primary_checkout_reason(path, project_root) {
        Some(reason) => anyhow::bail!(
            "refusing to delete {}: this is a primary checkout ({reason}); never delete it. \
             To clear a stale lease use `aida session leases --prune-stale --yes`.",
            path.display()
        ),
        None => Ok(()),
    }
}

/// A checkout whose alternates name `objects`. Seats sit beside the primary
/// (`../aida-pool-*`) or one level down in a sibling parent
/// (`../aida-worktrees/aida-seat-*`), so both depths are read.
fn alternates_borrower(primary: &Path, objects: &Path) -> Option<PathBuf> {
    let children = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default()
    };
    let siblings = children(primary.parent()?);
    let nested = siblings.iter().flat_map(|s| children(s));
    siblings
        .iter()
        .cloned()
        .chain(nested)
        .filter(|seat| seat.as_path() != primary)
        .find(|seat| borrows_from(seat, objects))
}

/// Whether the checkout at `seat` lists `objects` in its alternates file.
/// Relative entries resolve against the seat's own objects directory.
fn borrows_from(seat: &Path, objects: &Path) -> bool {
    let own = seat.join(".git").join("objects");
    let Ok(body) = std::fs::read_to_string(own.join("info").join("alternates")) else {
        return false;
    };
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| own.join(l).canonicalize().ok())
        .any(|target| target == objects)
}
