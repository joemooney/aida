//! BUG-2992: `aida session start --path` with a relative path resolves it
//! once, against the current directory, for every step.
//! trace:BUG-2992 | ai:claude

use super::tests::{fixture, git_ok};

#[rustfmt::skip]
fn start(owns: &str, path: &str) -> anyhow::Result<()> {
    crate::session_start::session_start(owns, Some(&format!("b2992-{owns}")), None, false, Some(path), None, "auto",
        false, None, false, None, None, false, None, false, Some(false), true, None, false)
}

// A1: from a cwd at another depth than the primary checkout, the worktree,
// its runtime-file exclude and the lease all use the cwd-relative path.
// trace:BUG-b6b1278890774ef993d2ebc327862470-716.A1 | ai:claude
#[test]
fn a_relative_path_names_one_folder_for_every_step() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    std::fs::create_dir_all(fx.root.join("a/b")).unwrap();
    std::env::set_current_dir(fx.root.join("a/b")).unwrap();
    start("TASK-929921", "../rel-tree").unwrap();
    let tree = fx.root.join("a/rel-tree").canonicalize().unwrap();
    assert!(!fx.root.join("rel-tree").exists(), "beside the primary");
    // Worktrees share the primary's info/exclude.
    let exclude = std::fs::read_to_string(fx.main.join(".git/info/exclude"));
    assert!(exclude.unwrap().contains(".aida"));
    let leases = crate::list_leases(&fx.main);
    let lease = leases.iter().find(|l| l.scope == "TASK-929921").unwrap();
    assert_eq!(lease.worktree_path.canonicalize().unwrap(), tree);
}

// From a sibling checkout whose name is not UTF-8, a UTF-8 destination works,
// and a symlinked parent resolves to its target. trace:BUG-2992 | ai:claude
#[test]
fn a_non_utf8_cwd_and_a_symlinked_parent_resolve_through_the_filesystem() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let odd = fx
        .root
        .join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff"));
    let add = crate::test_git::git_command()
        .arg("-C")
        .arg(&fx.main)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&odd)
        .status();
    assert!(add.unwrap().success());
    std::env::set_current_dir(&odd).unwrap();
    start("TASK-929922", "../rel-utf8").unwrap();
    assert!(fx.root.join("rel-utf8").is_dir());
    std::fs::create_dir_all(fx.root.join("real")).unwrap();
    std::os::unix::fs::symlink(fx.root.join("real"), fx.root.join("link")).unwrap();
    std::env::set_current_dir(&fx.root).unwrap();
    start("TASK-929923", "link/rel-link").unwrap();
    let leases = crate::list_leases(&fx.main);
    let lease = leases.iter().find(|l| l.scope == "TASK-929923").unwrap();
    assert_eq!(
        lease.worktree_path,
        fx.root.canonicalize().unwrap().join("real/rel-link")
    );
}

// A relative --path that resolves to a non-UTF-8 path is refused by name,
// before any checkout or lease. trace:BUG-2992 | ai:claude
#[test]
fn a_non_utf8_destination_is_refused_before_any_checkout() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let odd = fx
        .root
        .join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xfe"));
    let add = crate::test_git::git_command()
        .arg("-C")
        .arg(&fx.main)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&odd)
        .status();
    assert!(add.unwrap().success());
    std::env::set_current_dir(&odd).unwrap();
    let err = format!("{:#}", start("TASK-929924", "new-leaf").unwrap_err());
    assert!(
        err.contains("--path new-leaf resolves to a path that is not valid UTF-8"),
        "{err}"
    );
    assert!(!odd.join("new-leaf").exists());
    let leases = crate::list_leases(&fx.main);
    assert!(leases.iter().all(|l| l.scope != "TASK-929924"));
}

// `link/../x` follows the link before going up, unlike lexical
// normalization. trace:BUG-2992 | ai:claude
#[test]
fn a_link_then_dotdot_resolves_through_the_link() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    std::fs::create_dir_all(fx.root.join("far/inner")).unwrap();
    std::fs::create_dir_all(fx.root.join("here")).unwrap();
    std::os::unix::fs::symlink(fx.root.join("far/inner"), fx.root.join("here/link")).unwrap();
    std::env::set_current_dir(fx.root.join("here")).unwrap();
    start("TASK-929925", "link/../x").unwrap();
    assert!(fx.root.join("far/x").is_dir());
    assert!(!fx.root.join("here/x").exists());
}

// An absolute --path is passed on exactly as given, even through a link to a
// folder whose name is not UTF-8. trace:BUG-2992 | ai:claude
#[test]
fn an_absolute_path_passes_through_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let odd = dir
        .path()
        .join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xfd"));
    std::fs::create_dir_all(&odd).unwrap();
    std::os::unix::fs::symlink(&odd, dir.path().join("link")).unwrap();
    let given = format!("{}/link/new", dir.path().to_str().unwrap());
    let resolved = crate::session_start::resolve_session_path(&given).unwrap();
    assert_eq!(resolved, std::path::PathBuf::from(&given));
}
