// trace:BUG-2970 | ai:codex
use super::*;
use crate::coordination::{acquire_claim, claim_path, read_claim, AcquireOutcome};
use crate::test_git::{self, commit_fixture, submodule::git};
use std::{fs, path::Path};

fn save_lease(root: &Path, lease: &SessionLease) {
    let path = lease_path(root, &lease.id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, toml::to_string(lease).unwrap()).unwrap();
}

fn check_reap(row: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let tip = commit_fixture(root);
    let tree = root.join("review");
    git(root, &["worktree", "add", "-qb", "review", "review"]);
    let store = root.join(".aida-store");
    fs::create_dir(&store).unwrap();
    commit_fixture(&store);
    git(&store, &["branch", "-m", "aida-store"]);
    git(root, &["init", "--bare", "-b", "aida-store", "hub.git"]);
    let mut hub = root.join("hub.git");
    git(&store, &["remote", "add", "origin", hub.to_str().unwrap()]);
    test_git::submodule::git(&store, &["push", "-qu", "origin", "aida-store"]);

    let acquire = |checkout: &Path| {
        git(checkout, &["config", "user.name", "Fixture"]);
        git(checkout, &["config", "user.email", "fixture@example.test"]);
        assert_eq!(
            acquire_claim(checkout, "PR-1", root, "reviewer", true, false).unwrap(),
            AcquireOutcome::Acquired
        );
    };
    acquire(&store);
    let path = claim_path(&store, "PR-1");
    let rel = path.strip_prefix(&store).unwrap().to_str().unwrap();
    let mut claim = read_claim(&path).unwrap();
    let lease: SessionLease = serde_json::from_value(serde_json::json!({
        "id": "review-one", "scope": "PR-1", "slug": "pr-1", "owner": "test",
        "worktree_path": tree, "branch": "review", "hostname": claim.host,
        "review_verb": true, "started_at": chrono::Utc::now(),
    }))
    .unwrap();
    save_lease(root, &lease);

    match row {
        "finished" => {}
        "dirty" => fs::write(tree.join("draft"), "uncommitted").unwrap(),
        "newer" => acquire(&store),
        "overlap" => {
            let mut other = lease.clone();
            other.id = "review-two".into();
            other.scope = "pr-1".into();
            save_lease(root, &other);
        }
        "remote" => {
            git(root, &["clone", "-q", "hub.git", "second"]);
            acquire(&root.join("second"));
            assert_eq!(read_claim(&path).unwrap(), claim);
        }
        "offline" => {
            let moved = root.join("offline.git");
            fs::rename(&hub, &moved).unwrap();
            hub = moved;
        }
        _ => {
            match row {
                "local" => claim.review_verb = false,
                "host" => claim.host.push_str("-other"),
                "legacy" => claim.claim_id = None,
                _ => panic!("unknown case {row}"),
            }
            fs::write(&path, toml::to_string(&claim).unwrap()).unwrap();
            test_git::submodule::git(&store, &["commit", "-qam", "change claim"]);
            test_git::submodule::git(&store, &["push", "-q"]);
        }
    }

    // The tree entry contains the blob ID, so equality checks every byte.
    let origin_claim = || git(&hub, &["ls-tree", "refs/heads/aida-store", "--", rel]);
    let before = origin_claim();
    assert!(!before.is_empty(), "{row}");
    let outcome = reap_one(root, &lease, Some(&tip));
    let kept = row == "dirty";
    let prefix = if kept { "skipped" } else { "reaped" };
    assert!(outcome.starts_with(prefix), "{row}: {outcome}");
    assert_eq!(tree.exists(), kept, "{row}");
    assert_eq!(lease_path(root, &lease.id).exists(), kept, "{row}");
    let expected = if row == "finished" { "" } else { &before };
    assert_eq!(origin_claim(), expected, "{row}");
}

#[test]
fn bug_2970_review_claim_release() {
    let rows = [
        "finished", "dirty", "newer", "overlap", "remote", "local", "host", "legacy", "offline",
    ];
    for row in rows {
        check_reap(row);
    }
}
