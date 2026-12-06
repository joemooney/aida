//! BUG-2844: seat cleanup refuses to delete a primary checkout. Every fixture
//! is built inside a `TempDir` this test creates; nothing here deletes.
// trace:BUG-2844 | ai:claude

use aida_core::primary_checkout::{is_primary_checkout, refuse_primary_checkout};
use std::fs;
use std::path::{Path, PathBuf};

/// A primary checkout: `.git` is a directory with an object store.
fn primary(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir.join(".git/objects/info")).unwrap();
    dir.to_path_buf()
}

/// A private-clone seat whose alternates borrow `primary`'s objects.
fn clone_seat(dir: &Path, primary: &Path) -> PathBuf {
    fs::create_dir_all(dir.join(".git/objects/info")).unwrap();
    let objects = primary.join(".git/objects");
    fs::write(
        dir.join(".git/objects/info/alternates"),
        format!("{}\n", objects.display()),
    )
    .unwrap();
    dir.to_path_buf()
}

#[test]
fn is_primary_checkout_refuses_git_dir_with_worktrees() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = primary(&tmp.path().join("root"));
    let other = primary(&tmp.path().join("other"));
    fs::create_dir_all(other.join(".git/worktrees/seat")).unwrap();
    assert!(is_primary_checkout(&other, &root));
    let err = refuse_primary_checkout(&other, &root)
        .unwrap_err()
        .to_string();
    assert!(err.contains("refusing to delete"), "{err}");
    assert!(err.contains("linked worktrees"), "{err}");
    assert!(err.contains("never delete it"), "{err}");
    assert!(
        err.contains("aida session leases --prune-stale --yes"),
        "{err}"
    );
}

#[test]
fn is_primary_checkout_refuses_project_root() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    // A spelling with `..` still canonicalizes to the root.
    let spelled = root.join("sub").join("..");
    fs::create_dir_all(root.join("sub")).unwrap();
    let err = refuse_primary_checkout(&spelled, &root)
        .unwrap_err()
        .to_string();
    assert!(err.contains("it is the project root"), "{err}");
}

#[test]
fn is_primary_checkout_refuses_alternates_target() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().join("unrelated-root");
    fs::create_dir_all(&root).unwrap();
    // No worktrees/ and not the root: only a seat's alternates mark it.
    let main = primary(&tmp.path().join("aida"));
    assert!(!is_primary_checkout(&main, &root));
    // Seats one level down in a sibling parent, as `../aida-worktrees/*`.
    clone_seat(&tmp.path().join("aida-worktrees/aida-seat-1"), &main);
    let err = refuse_primary_checkout(&main, &root)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("borrows its objects through alternates"),
        "{err}"
    );
}

#[test]
fn is_primary_checkout_allows_private_clone_and_gitfile_seats() {
    let tmp = tempfile::TempDir::new().unwrap();
    let main = primary(&tmp.path().join("aida"));
    fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
    let parent = tmp.path().join("aida-worktrees");
    let clone = clone_seat(&parent.join("aida-seat-1"), &main);
    let linked = parent.join("aida-wt");
    fs::create_dir_all(&linked).unwrap();
    fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", main.join(".git/worktrees/wt").display()),
    )
    .unwrap();
    assert!(refuse_primary_checkout(&clone, &main).is_ok());
    assert!(refuse_primary_checkout(&linked, &main).is_ok());
    // A path already gone has nothing to delete.
    assert!(!is_primary_checkout(&parent.join("missing"), &main));
}

#[test]
fn is_primary_checkout_guards_seat_clone_destroy() {
    let tmp = tempfile::TempDir::new().unwrap();
    let main = primary(&tmp.path().join("aida"));
    let err = crate::seat_clone::destroy(
        &main,
        &main,
        crate::seat_clone::DestroyMode::KeepUnshipped,
        None,
    )
    .err()
    .expect("destroying the main checkout is refused")
    .to_string();
    assert!(
        err.contains("this is a primary checkout (it is the project root)"),
        "{err}"
    );
    assert!(main.join(".git/objects").is_dir());
}
