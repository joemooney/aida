//! BUG-2992: `aida session start --path` with a relative path resolves it
//! once, against the current directory, for every step; a setup that fails
//! after the worktree exists removes it, unless the tree has changes.
//! trace:BUG-2992 | ai:claude

use super::tests::{fixture, git_ok};
use std::path::Path;

fn start(owns: &str, path: &str) -> anyhow::Result<()> {
    crate::session_start::session_start(
        owns,
        Some("bug-2992-branch"),
        None,
        false,
        Some(path),
        None,
        "auto",
        false,
        None,
        false,
        None,
        None,
        false,
        None,
        /* force_claim */ false,
        Some(false),
        /* self_claim */ true,
        /* review_coexistence */ None,
        /* contained_seat */ false,
    )
}

fn registered(main: &Path) -> String {
    git_ok(main, &["worktree", "list", "--porcelain"])
}

fn branch_exists(main: &Path) -> bool {
    crate::test_git::git_command()
        .current_dir(main)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/bug-2992-branch",
        ])
        .status()
        .unwrap()
        .success()
}

// A1: from a cwd at another depth than the primary checkout, every step
// uses the path relative to the cwd.
// trace:BUG-2992 | ai:claude
#[test]
fn a_relative_path_names_one_folder_for_every_step() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let cwd = fx.root.join("a/b");
    std::fs::create_dir_all(&cwd).unwrap();
    std::env::set_current_dir(&cwd).unwrap();

    start("TASK-929921", "../rel-tree").unwrap();

    let tree = fx.root.join("a/rel-tree");
    assert!(
        tree.join(".git").exists(),
        "worktree not at {}",
        tree.display()
    );
    assert!(
        !fx.root.join("rel-tree").exists(),
        "worktree landed beside the primary"
    );
    let exclude = git_ok(
        &tree,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    );
    let excluded = std::fs::read_to_string(exclude.trim()).unwrap_or_default();
    assert!(
        excluded.contains(".aida"),
        "runtime files not excluded:\n{excluded}"
    );
    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|l| l.scope == "TASK-929921")
        .expect("lease");
    assert_eq!(
        lease.worktree_path.canonicalize().unwrap(),
        tree.canonicalize().unwrap()
    );
}

/// Make the step after `git worktree add` fail: git still reads the shared
/// `info/exclude`, but its atomic rewrite cannot create a file beside it.
/// The guard restores the mode so the temp dir can be removed.
struct ReadOnlyInfo(std::path::PathBuf, std::fs::Permissions);
impl Drop for ReadOnlyInfo {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, self.1.clone());
    }
}
fn break_exclude(main: &Path) -> ReadOnlyInfo {
    let info = main.join(".git/info");
    let before = std::fs::metadata(&info).unwrap().permissions();
    let mut read_only = before.clone();
    read_only.set_readonly(true);
    std::fs::set_permissions(&info, read_only).unwrap();
    ReadOnlyInfo(info, before)
}

// A2: a failed later step removes the worktree and branch this run made;
// nothing stays registered with git and no lease remains.
// trace:BUG-2992 | ai:claude
#[test]
fn a_failed_setup_removes_the_worktree_it_created() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    std::env::set_current_dir(&fx.root).unwrap();
    let _info = break_exclude(&fx.main);

    let err = format!("{:#}", start("TASK-929922", "failed-tree").unwrap_err());
    assert!(err.contains("exclude"), "{err}");

    assert!(
        !fx.root.join("failed-tree").exists(),
        "half-made worktree left behind"
    );
    assert!(
        !registered(&fx.main).contains("failed-tree"),
        "{}",
        registered(&fx.main)
    );
    assert!(!branch_exists(&fx.main), "branch left behind");
    assert!(crate::list_leases(&fx.main)
        .iter()
        .all(|l| l.scope != "TASK-929922"));
}

// A2: the cleanup never removes a tree with changes of its own; it names it.
// trace:BUG-2992 | ai:claude
#[test]
fn a_failed_setup_keeps_a_worktree_with_changes() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    std::env::set_current_dir(&fx.root).unwrap();
    // The checkout writes a file into the new tree, then the exclude fails.
    crate::test_exec::write_executable(
        &fx.main.join(".git/hooks/post-checkout"),
        "#!/bin/sh\necho work > wip.txt\n",
    );
    let _info = break_exclude(&fx.main);

    let err = format!("{:#}", start("TASK-929923", "dirty-tree").unwrap_err());
    assert!(err.contains("exclude"), "{err}");

    let tree = fx.root.join("dirty-tree");
    assert_eq!(
        std::fs::read_to_string(tree.join("wip.txt")).unwrap(),
        "work\n"
    );
}
