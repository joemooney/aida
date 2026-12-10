//! BUG-2912 — the review branch-conflict check reads the leased worktree's
//! actual HEAD instead of trusting only the branch the lease recorded.
//
// trace:BUG-2912 | ai:claude

use super::*;
use std::path::{Path, PathBuf};

fn git(root: &Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn lease(worktree: &Path, branch: &str) -> SessionLease {
    serde_json::from_value(serde_json::json!({
        "id": "bug2912-lease",
        "scope": "BUG-2912",
        "slug": "bug-2912",
        "owner": "test",
        "worktree_path": worktree,
        "branch": branch,
        "started_at": "2026-12-10T00:00:00Z",
        "hostname": crate::coordination::hostname(),
    }))
    .expect("fixture lease parses")
}

/// A repository whose branches `x` and `y` both sit on a commit that is also
/// `origin/x` (published), plus a linked worktree checked out on `y`.
fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("README.md"), "base\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(&root, &["commit", "-q", "-m", "init"]);
    git(&root, &["branch", "x"]);
    git(&root, &["branch", "y"]);
    git(
        &root,
        &["update-ref", "refs/remotes/origin/x", "refs/heads/x"],
    );
    let wt = tmp.path().join("wt");
    git(&root, &["worktree", "add", "-q", wt.to_str().unwrap(), "y"]);
    (tmp, root, wt)
}

#[test]
fn bug_2912_left_published_branch_is_not_held() {
    let (_tmp, _root, wt) = fixture();
    assert!(!lease_holds_branch(&lease(&wt, "x"), "x"));
}

#[test]
fn bug_2912_worktree_really_on_branch_holds_it() {
    let (_tmp, _root, wt) = fixture();
    assert!(lease_holds_branch(&lease(&wt, "x"), "y"));
    assert!(lease_holds_branch(&lease(&wt, "y"), "y"));
    assert!(!lease_holds_branch(&lease(&wt, "y"), "x"));
}

#[test]
fn bug_2912_left_branch_with_unpublished_commit_still_holds() {
    let (_tmp, root, wt) = fixture();
    git(&root, &["checkout", "-q", "x"]);
    std::fs::write(root.join("README.md"), "local only\n").unwrap();
    git(&root, &["commit", "-q", "-am", "unpublished"]);
    assert!(lease_holds_branch(&lease(&wt, "x"), "x"));
    // A local branch with no remote-tracking ref counts as unpublished.
    git(&root, &["update-ref", "-d", "refs/remotes/origin/x"]);
    assert!(lease_holds_branch(&lease(&wt, "x"), "x"));
}

#[test]
fn bug_2912_missing_worktree_falls_back_to_recorded_branch() {
    let (tmp, _root, _wt) = fixture();
    let gone = tmp.path().join("gone");
    assert!(lease_holds_branch(&lease(&gone, "x"), "x"));
    assert!(!lease_holds_branch(&lease(&gone, "y"), "x"));
}

#[test]
fn bug_2912_detached_head_falls_back_to_recorded_branch() {
    let (_tmp, _root, wt) = fixture();
    git(&wt, &["checkout", "-q", "--detach"]);
    assert!(lease_holds_branch(&lease(&wt, "x"), "x"));
    assert!(!lease_holds_branch(&lease(&wt, "y"), "x"));
}

#[test]
fn bug_2912_tag_named_like_branch_does_not_count() {
    let (_tmp, root, wt) = fixture();
    git(&root, &["tag", "x"]);
    assert!(!lease_holds_branch(&lease(&wt, "y"), "x"));
    assert!(!lease_holds_branch(&lease(&wt, "x"), "x"));
}
