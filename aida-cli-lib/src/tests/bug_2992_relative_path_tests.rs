//! BUG-2992: `aida session start --path` with a relative path resolves it
//! once, against the current directory, for every step.
//! trace:BUG-2992 | ai:claude

use super::tests::{fixture, git_ok};

#[rustfmt::skip]
fn start(owns: &str, path: &str) -> anyhow::Result<()> {
    crate::session_start::session_start(owns, Some("b2992"), None, false, Some(path), None, "auto",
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

// trace:BUG-2992 | ai:claude
#[test]
fn a_non_utf8_cwd_refuses_the_relative_path() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let bad = fx
        .root
        .join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff"));
    std::fs::create_dir_all(&bad).unwrap();
    std::env::set_current_dir(&bad).unwrap();
    let err = format!("{:#}", start("TASK-929922", "../rel-tree").unwrap_err());
    assert!(
        err.contains("--path ../rel-tree is not valid UTF-8"),
        "{err}"
    );
}
