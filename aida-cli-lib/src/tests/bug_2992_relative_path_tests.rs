//! BUG-2992: `aida session start --path` with a relative path resolves it
//! once, against the current directory, for every step; a setup that fails
//! after the worktree exists removes nothing and names the tree.
//! trace:BUG-2992 | ai:claude

use super::tests::{fixture, git_ok};

#[rustfmt::skip]
fn start(owns: &str, path: &str) -> anyhow::Result<()> {
    crate::session_start::session_start(owns, Some("b2992"), None, false, Some(path), None, "auto",
        false, None, false, None, None, false, None, false, Some(false), true, None, false)
}

// A1: from a cwd at another depth than the primary checkout, the worktree,
// its runtime-file exclude and the lease all use the cwd-relative path.
// trace:BUG-2992.A1 | ai:claude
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

/// Fail the step after `git worktree add`: git still reads `info/exclude`,
/// but its rewrite cannot create a file beside it. Drop restores the mode.
struct ReadOnly(std::path::PathBuf, std::fs::Permissions);
impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, self.1.clone());
    }
}

// A2: a failed later step removes nothing (a file the checkout wrote stays);
// the refusal names the tree and the commands that inspect and remove it.
// trace:BUG-2992.A2 | ai:claude
#[test]
fn a_failed_setup_keeps_the_worktree_and_names_it() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    std::env::set_current_dir(&fx.root).unwrap();
    let hook = "#!/bin/sh\necho work > wip.txt\n";
    crate::test_exec::write_executable(&fx.main.join(".git/hooks/post-checkout"), hook);
    let info = fx.main.join(".git/info");
    let before = std::fs::metadata(&info).unwrap().permissions();
    let _restore = ReadOnly(info.clone(), before.clone());
    let mut read_only = before;
    read_only.set_readonly(true);
    std::fs::set_permissions(&info, read_only).unwrap();

    let err = format!("{:#}", start("TASK-929923", "kept-tree").unwrap_err());
    let tree = std::path::absolute(fx.root.join("kept-tree")).unwrap();
    let wip = std::fs::read_to_string(tree.join("wip.txt"));
    assert_eq!(wip.unwrap(), "work\n");
    let p = tree.display();
    for want in [
        format!("`git -C {p} status --ignored`"),
        format!("`git worktree remove {p}`"),
    ] {
        assert!(err.contains(&want), "missing {want}:\n{err}");
    }
}
