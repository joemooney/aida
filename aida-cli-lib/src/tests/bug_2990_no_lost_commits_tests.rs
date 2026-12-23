use crate::dispatch::{move_lane_branch, prepare_lane_worktree, TEST_BEFORE_LANE_RECHECK};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().into()
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-qb", "main"]);
    fs::write(dir.path().join("tracked"), "seed").unwrap();
    git(dir.path(), &["add", "tracked"]);
    git(dir.path(), &["commit", "-qm", "seed"]);
    dir
}

fn worktree(root: &Path, branch: &str) -> PathBuf {
    let wt = root.join(branch);
    git(
        root,
        &["worktree", "add", "-qb", branch, wt.to_str().unwrap()],
    );
    fs::create_dir_all(wt.join(".aida")).unwrap();
    wt
}

// trace:BUG-2990 | ai:codex
#[test]
fn take_fetch_preserves_local_lane() {
    let repo = repo();
    let root = repo.path();
    let origin = tempfile::tempdir().unwrap();
    git(origin.path(), &["init", "-q", "--bare"]);
    git(
        root,
        &["remote", "add", "origin", origin.path().to_str().unwrap()],
    );
    git(root, &["push", "-q", "origin", "main:lane"]);
    git(
        root,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/lane:refs/heads/lane",
        ],
    );
    let work = worktree(root, "work");
    git(&work, &["commit", "-qm", "local", "--allow-empty"]);
    git(root, &["branch", "lane", "work"]);
    let result = prepare_lane_worktree(root, &root.join("fresh"), "lane", "lane", "origin/lane");
    assert!(
        format!("{result:?}").contains("1 commit(s)"),
        "fetch erased the unpublished tip: {result:?}"
    );
    assert_eq!(
        git(root, &["rev-parse", "lane"]),
        git(&work, &["rev-parse", "HEAD"])
    );
}

// trace:BUG-2990 | ai:codex
#[test]
fn moved_during_retirement_is_refused() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "prior");
    let other = worktree(root, "other");
    git(root, &["branch", "lane"]);
    let mail = wt.join(".aida/mailbox/m.json");
    fs::create_dir_all(mail.parent().unwrap()).unwrap();
    let message = br#"{"id":"m","thread_id":"m","from":"alice","to":{"kind":"agent","agent":"bob"},"timestamp":1,"body":"mail"}"#;
    fs::write(&mail, message).unwrap();
    crate::mail_retention::preserve_fixture_mail(root, &wt);
    let writer = other.clone();
    TEST_BEFORE_LANE_RECHECK.with(|hook| {
        hook.replace(Some(Box::new(move |_| {
            git(&writer, &["commit", "-qm", "late", "--allow-empty"]);
            git(&writer, &["branch", "-f", "lane", "HEAD"]);
        })))
    });
    let result = prepare_lane_worktree(root, &wt, "lane", "main", "main");
    assert!(
        result.is_err(),
        "reuse erased a commit made during retirement"
    );
    assert_eq!(
        git(root, &["rev-parse", "lane"]),
        git(&other, &["rev-parse", "HEAD"])
    );
    assert_eq!(fs::read(mail).unwrap(), message);
}

// trace:BUG-2990 | ai:codex
#[test]
fn branch_created_after_comparison_is_refused() {
    let repo = repo();
    let root = repo.path();
    let start = git(root, &["rev-parse", "HEAD"]);
    git(root, &["commit", "-qm", "concurrent", "--allow-empty"]);
    git(root, &["branch", "lane"]);
    let result = move_lane_branch(root, "lane", &start, None);
    assert!(
        result.is_err(),
        "CAS overwrote a concurrently created branch"
    );
    assert_eq!(
        git(root, &["rev-parse", "lane"]),
        git(root, &["rev-parse", "HEAD"])
    );
    let fresh = root.join("fresh");
    prepare_lane_worktree(root, &fresh, "new", "main", &start).unwrap();
    assert_eq!(git(&fresh, &["rev-parse", "new"]), start);
}

// trace:BUG-2990 | ai:codex
#[test]
fn checkout_elsewhere_refuses_both_paths() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let other = worktree(root, "lane");
    let wt = worktree(root, "prior");
    let tip = git(&other, &["rev-parse", "HEAD"]);
    git(root, &["commit", "-qm", "start", "--allow-empty"]);
    let fresh = root.join("fresh");
    for target in [&fresh, &wt] {
        let err = prepare_lane_worktree(root, target, "lane", "main", "main").unwrap_err();
        assert!(format!("{err:#}").contains("is checked out in"), "{err:#}");
        assert_eq!(git(&other, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(root, &["rev-parse", "lane"]), tip);
        assert_eq!(git(&wt, &["branch", "--show-current"]), "prior");
        assert!(!fresh.exists());
    }
}

// trace:BUG-2990 | ai:codex
#[test]
fn dirty_reuse_preserves_checkout() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "lane");
    let tip = git(&wt, &["rev-parse", "HEAD"]);
    git(root, &["commit", "-qm", "start", "--allow-empty"]);
    fs::write(wt.join("tracked"), "dirty").unwrap();
    let result = prepare_lane_worktree(root, &wt, "lane", "main", "main");
    assert!(
        format!("{result:?}").contains("has uncommitted changes"),
        "reuse carried tracked changes into the new checkout: {result:?}"
    );
    assert_eq!(fs::read(wt.join("tracked")).unwrap(), b"dirty");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), tip);
    assert_eq!(git(root, &["rev-parse", "lane"]), tip);
}

// trace:BUG-2990 | ai:codex
#[test]
fn reuse_on_target_branch_refreshes_index_and_files() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "lane");
    fs::write(root.join("tracked"), "start").unwrap();
    git(root, &["commit", "-qam", "start"]);
    prepare_lane_worktree(root, &wt, "lane", "main", "main").unwrap();
    assert_eq!(git(&wt, &["branch", "--show-current"]), "lane");
    assert_eq!(
        git(&wt, &["rev-parse", "HEAD"]),
        git(root, &["rev-parse", "main"])
    );
    assert_eq!(git(&wt, &["status", "--porcelain", "-uno"]), "");
    assert_eq!(fs::read(wt.join("tracked")).unwrap(), b"start");
}

// trace:BUG-2990 | ai:claude
#[test]
fn symbolic_tracking_ref_is_refused_before_fetch() {
    let (repo, origin) = (repo(), tempfile::tempdir().unwrap());
    let root = repo.path();
    git(origin.path(), &["init", "-q", "--bare"]);
    git(
        root,
        &["remote", "add", "origin", origin.path().to_str().unwrap()],
    );
    git(root, &["push", "-q", "origin", "main:lane"]);
    git(root, &["config", "--unset-all", "remote.origin.fetch"]);
    let work = worktree(root, "work");
    git(&work, &["commit", "-qm", "local", "--allow-empty"]);
    git(root, &["branch", "lane", "work"]);
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/lane",
            "refs/heads/lane",
        ],
    );
    let err = prepare_lane_worktree(root, &root.join("fresh"), "lane", "lane", "origin/lane");
    assert!(format!("{err:?}").contains("is a symbolic ref"), "{err:?}");
    assert_eq!(
        git(root, &["rev-parse", "lane"]),
        git(&work, &["rev-parse", "HEAD"])
    );
}

#[test]
fn paused_rebase_elsewhere_refuses_before_the_move() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let other = worktree(root, "lane");
    fs::write(other.join("tracked"), "lane").unwrap();
    git(&other, &["commit", "-qam", "lane work"]);
    git(root, &["merge", "-q", "--ff-only", "lane"]);
    git(root, &["commit", "-qm", "start", "--allow-empty"]);
    let tip = git(&other, &["rev-parse", "HEAD"]);
    let edit = "sequence.editor=sed -i s/^pick/edit/";
    git(
        &other,
        &["-c", edit, "rebase", "-qi", "--force-rebase", "HEAD~1"],
    );
    let err = prepare_lane_worktree(root, &root.join("fresh"), "lane", "main", "main");
    assert!(
        format!("{err:?}").contains("reserved by a paused rebase"),
        "{err:?}"
    );
    assert_eq!(git(root, &["rev-parse", "lane"]), tip);
}
