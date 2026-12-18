// trace:BUG-2970 | ai:claude
use super::*;
use crate::coordination::tests::{bug2586_store, bug_2902_git as run, bug_2902_seed as seed};
use crate::session_hygiene::{after_reap, render_summary, HygieneOutcome, SOFT_BUDGET};

fn fixture(count: usize) -> (tempfile::TempDir, PathBuf, Claim) {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join(".aida-store");
    fs::rename(bug2586_store(dir.path()), &store).unwrap();
    fs::create_dir_all(leases_dir(&store)).unwrap();
    let mut claim = build_claim(&store, "PR-999", dir.path(), "test", true);
    let write = |c: &Claim| fs::write(claim_path(&store, &c.scope), toml::to_string(c).unwrap());
    write(&claim).unwrap();
    let old = "2000-01-01T00:00:00Z";
    (claim.started_at, claim.heartbeat_at) = (old.into(), old.into());
    for n in std::iter::once(0).chain((1..=count).rev()) {
        (claim.scope, claim.review_verb) = (format!("PR-{n:03}"), n != 0);
        write(&claim).unwrap();
    }
    seed(&store, &claim);
    (dir, store, claim)
}

#[test]
fn bug_2970_local_commit_pushes_nothing() {
    for count in [3, 501] {
        let (dir, store, _) = fixture(count);
        let origin = dir.path().join("origin.git");
        let refs = || run(&origin, &["for-each-ref"]);
        let (hub, before) = (refs(), git::head_sha(&store).unwrap());
        let n = count.min(500);
        assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), n);
        let after = git::head_sha(&store).unwrap();
        let parent = run(&store, &["rev-parse", &format!("{after}^")]);
        assert_eq!(parent, format!("{before}\n").as_bytes());
        let name = |i| sanitize_scope(&format!("PR-{i:03}"));
        let row = |i| format!("D\t{LEASES_SUBDIR}/{}.toml\n", name(i));
        let gone: String = (1..=n).map(row).collect();
        let args = ["diff-tree", "-r", "--name-status", &before, &after];
        assert_eq!(run(&store, &args), gone.as_bytes());
        assert!(claim_path(&store, "PR-999").exists() && claim_path(&store, "PR-000").exists());
        assert!(run(&store, &["status", "--porcelain", "-uno"]).is_empty());
        assert_eq!(refs(), hub);
    }
}

#[test]
fn bug_2970_live_reviewer_without_lease_id_keeps_its_claim() {
    let (dir, store, mut claim) = fixture(0);
    let root = dir.path();
    let ns = crate::agent_registry::current_pid_namespace().unwrap();
    let (live, broken) = (root.join("live"), root.join("broken"));
    fs::create_dir_all(live.join("wt")).unwrap();
    fs::create_dir_all(live.join(".aida/sessions")).unwrap();
    fs::create_dir_all(broken.join(".aida/sessions")).unwrap();
    fs::write(broken.join(".aida/sessions/feedbeef0002.toml"), "scope = [").unwrap();
    let wt = live.join("wt").display().to_string();
    let now = Utc::now().to_rfc3339();
    let lease = format!("id = \"feedbeef0001\"\nscope = \"PR-101\"\nslug = \"pr-101\"\nowner = \"t\"\nbranch = \"pr-101\"\nhostname = \"h\"\nworktree_path = {wt:?}\nstarted_at = \"{now}\"\npid_namespace = {ns}\n");
    fs::write(live.join(".aida/sessions/feedbeef0001.toml"), lease).unwrap();
    let (gone, absent) = (root.join("gone"), root.join("absent/clone"));
    let clones = [&live, &gone, &broken, &absent];
    for (n, clone) in (101..).zip(clones) {
        (claim.scope, claim.review_verb) = (format!("PR-{n}"), true);
        claim.clone_path = clone.display().to_string();
        seed(&store, &claim);
    }
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 1);
    let left = [101, 102, 103, 104].map(|n| claim_path(&store, &format!("PR-{n}")).exists());
    assert_eq!(left, [true, false, true, true]);
}

#[test]
fn bug_2970_off_store_branch_removes_nothing() {
    let (dir, store, _) = fixture(1);
    let linked = dir.path().join("linked");
    let linked_arg = linked.to_str().unwrap();
    run(&store, &["worktree", "add", "-b", "other", linked_arg]);
    let head = git::head_sha(&linked).unwrap();
    assert!(expire_review_claims(&linked, Utc::now(), false).is_err());
    assert_eq!(git::head_sha(&linked).unwrap(), head);
    assert!(run(&linked, &["status", "--porcelain"]).is_empty());
}

#[test]
fn bug_2970_slow_expiry_after_complete_reap_keeps_reclaim_window() {
    for (ago, ran) in [(119, true), (241, false)] {
        let started = std::time::Instant::now() - std::time::Duration::from_secs(ago);
        let (order, mut outcome) = (std::cell::RefCell::new(vec![]), HygieneOutcome::default());
        let reclaim = |deadline, _: &mut _| order.borrow_mut().push(("reclaim", deadline));
        // A slow expiry: run first, it would spend reclaim's whole window.
        let slow = started + SOFT_BUDGET * 2;
        after_reap(started, &mut outcome, reclaim, || {
            order.borrow_mut().push(("expire", slow));
            Ok(1)
        });
        let expected = [("reclaim", started + SOFT_BUDGET), ("expire", slow)];
        assert_eq!(order.into_inner(), expected[..if ran { 2 } else { 0 }]);
        let skipped = "claims    : skipped — no time left in this run";
        assert_eq!(render_summary(&outcome, false).contains(skipped), !ran);
    }
}

#[test]
fn bug_2970_batch_and_dry_run() {
    let (_dir, store, _) = fixture(501);
    let status = || run(&store, &["status", "--porcelain"]);
    let state = || (git::head_sha(&store).unwrap(), status());
    let before = state();
    let n = expire_review_claims(&store, Utc::now(), true).unwrap();
    assert_eq!((n, state()), (501, before));
    let mut outcome = HygieneOutcome::default();
    outcome.expired_claims = Some(Ok(n));
    let summary = render_summary(&outcome, true);
    assert!(summary.contains("501 candidate review claim(s)") && !summary.contains("would remove"));
}

#[test]
fn bug_2970_hub_renewal_wins_over_expiry() {
    let (dir, store, mut claim) = fixture(2);
    let branch = git::current_branch(&store).unwrap();
    run(dir.path(), &["clone", "-b", &branch, "origin.git", "other"]);
    let other = dir.path().join("other");
    git::configure_user(&other, "Test", "test@example.com").unwrap();
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 2);
    claim.agent = "renewed on the hub".into();
    let renewed = seed(&other, &claim);
    git::pull_rebase_auto_merge(&store, "origin", &branch).unwrap();
    assert_eq!(fs::read(claim_path(&store, &claim.scope)).unwrap(), renewed);
    assert!(!claim_path(&store, "PR-002").exists());
    assert!(run(&store, &["status", "--porcelain"]).is_empty());
}

#[test]
fn bug_2970_legacy_store_cannot_use_enclosing_origin() {
    let (dir, store, _) = fixture(1);
    let before = git::head_sha(&store).unwrap();
    fs::rename(store.join(".git"), dir.path().join(".git")).unwrap();
    let status = run(dir.path(), &["status", "--porcelain"]);
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 0);
    assert_eq!(run(dir.path(), &["status", "--porcelain"]), status);
    assert_eq!(git::head_sha(dir.path()).unwrap(), before);
}
