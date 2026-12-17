use super::*;
use crate::coordination::tests::{
    bug2586_store, bug_2902_git as run, bug_2902_origin_tip as tip, bug_2902_seed as seed,
};

fn fixture(count: usize) -> (tempfile::TempDir, PathBuf, Claim) {
    let dir = tempfile::tempdir().unwrap();
    let store = bug2586_store(dir.path());
    fs::create_dir_all(leases_dir(&store)).unwrap();
    let mut claim = build_claim(&store, "PR-001", dir.path(), "test", true);
    claim.started_at = "2000-01-01T00:00:00Z".into();
    claim.heartbeat_at = claim.started_at.clone();
    for n in std::iter::once(0).chain((1..=count).rev()) {
        claim.scope = format!("PR-{n:03}");
        claim.review_verb = n != 0;
        let record = toml::to_string(&claim).unwrap();
        fs::write(claim_path(&store, &claim.scope), record).unwrap();
    }
    seed(&store, &claim);
    (dir, store, claim)
}

#[test]
fn bug_2970_batch_and_dry_run() {
    for count in [3, 501] {
        let (dir, store, _) = fixture(count);
        let origin = dir.path().join("origin.git");
        let before = tip(dir.path(), &store);
        let preview = expire_review_claims(&store, Utc::now(), true).unwrap();
        assert_eq!(preview, count);
        assert_eq!(tip(dir.path(), &store), before);
        let n = count.min(500);
        assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), n);
        let after = tip(dir.path(), &store);
        assert_eq!(git::head_sha(&store).unwrap(), before);
        assert!(run(&store, &["status", "--porcelain", "-uno"]).is_empty());
        let parent = run(&origin, &["rev-parse", &format!("{after}^")]);
        assert_eq!(parent, format!("{before}\n").as_bytes());
        let expected: String = (1..=n)
            .map(|i| sanitize_scope(&format!("PR-{i:03}")))
            .map(|name| format!("D\t{LEASES_SUBDIR}/{name}.toml\n"))
            .collect();
        let args = ["diff-tree", "-r", "--name-status", &before, &after];
        assert_eq!(run(&origin, &args), expected.as_bytes());
    }
}

#[test]
fn bug_2970_rescans_after_refresh() {
    let (dir, store, mut claim) = fixture(1);
    let branch = git::current_branch(&store).unwrap();
    run(dir.path(), &["clone", "-b", &branch, "origin.git", "other"]);
    let other = dir.path().join("other");
    git::configure_user(&other, "Test", "test@example.com").unwrap();
    claim.started_at = Utc::now().to_rfc3339();
    seed(&other, &claim);
    let before = tip(dir.path(), &store);
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 0);
    assert_eq!(tip(dir.path(), &store), before);
}

#[test]
fn bug_2970_legacy_store_cannot_use_enclosing_origin() {
    let (dir, store, _) = fixture(1);
    let before = tip(dir.path(), &store);
    fs::rename(store.join(".git"), dir.path().join(".git")).unwrap();
    let status = run(dir.path(), &["status", "--porcelain"]);
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 0);
    assert_eq!(run(dir.path(), &["status", "--porcelain"]), status);
    assert_eq!(git::head_sha(dir.path()).unwrap(), before);
    assert_eq!(tip(dir.path(), dir.path()), before);
}
