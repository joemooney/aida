use super::*;
use crate::coordination::tests::{
    bug2586_store, bug_2902_git as run, bug_2902_hook as reject_push, bug_2902_origin_tip as tip,
    bug_2902_seed as seed, bug_2902_store_snapshot as snapshot,
};

fn fixture(count: usize) -> (tempfile::TempDir, PathBuf, Claim) {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join(".aida-store");
    fs::rename(bug2586_store(dir.path()), &store).unwrap();
    fs::create_dir_all(leases_dir(&store)).unwrap();
    let mut claim = build_claim(&store, "PR-999", dir.path(), "test", true);
    let young = toml::to_string(&claim).unwrap();
    fs::write(claim_path(&store, "PR-999"), young).unwrap();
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

fn expire_review_claims(store: &Path, now: DateTime<Utc>, dry_run: bool) -> Result<usize> {
    let push_by = Instant::now() + std::time::Duration::from_secs(60);
    super::expire_review_claims(store, now, dry_run, push_by)
}

#[test]
fn bug_2970_batch_and_dry_run() {
    for count in [3, 501] {
        let (dir, store, claim) = fixture(count);
        assert_retention(&claim);
        let origin = dir.path().join("origin.git");
        let before = tip(dir.path(), &store);
        let late = super::expire_review_claims(&store, Utc::now(), false, Instant::now());
        assert_eq!(
            late.unwrap_err().to_string(),
            "no time left for the push in this run"
        );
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
fn bug_2970_the_tip_decides() {
    let (dir, store, mut claim) = fixture(1);
    let branch = git::current_branch(&store).unwrap();
    run(dir.path(), &["clone", "-b", &branch, "origin.git", "other"]);
    let other = dir.path().join("other");
    git::configure_user(&other, "Test", "test@example.com").unwrap();
    let mut young = claim.clone();
    young.started_at = Utc::now().to_rfc3339();
    young.heartbeat_at = young.started_at.clone();
    seed(&other, &young);
    let before = tip(dir.path(), &store);
    let mut local = claim.clone();
    local.scope = "PR-1234".into();
    let record = toml::to_string(&local).unwrap();
    fs::write(claim_path(&store, &local.scope), &record).unwrap();
    run(&store, &["add", LEASES_SUBDIR]);
    run(&store, &["commit", "-m", "local-only claim"]);
    let state = snapshot(&store);
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 0);
    assert_eq!(tip(dir.path(), &store), before);

    let comment = "x".repeat(64 * 1024);
    fs::write(
        claim_path(&other, &local.scope),
        format!("{record}# {comment}\n"),
    )
    .unwrap();
    run(&other, &["add", LEASES_SUBDIR]);
    run(&other, &["commit", "-m", "oversized claim"]);
    run(&other, &["push", "origin", "HEAD"]);
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 0);

    claim.agent = "other bytes".into();
    seed(&other, &claim);
    let before = tip(dir.path(), &store);
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 1);
    assert_ne!(tip(dir.path(), &store), before);
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 0);
    assert_eq!(snapshot(&store), state);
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

#[test]
fn bug_2970_one_hub_for_fetch_and_push() {
    use crate::session_hygiene::{render_summary, HygieneOutcome};
    let (dir, store, _) = fixture(1);
    let (root, branch) = (dir.path(), git::current_branch(&store).unwrap());
    run(root, &["clone", "--bare", "origin.git", "second.git"]);
    let url = String::from_utf8(run(&store, &["remote", "get-url", "origin"])).unwrap();
    let second = root.join("second.git");
    let tips = || (tip(root, &store), run(&second, &["rev-parse", &branch]));
    let before = tips();
    // First the push URL is the second repository only, then both.
    for (flag, push) in [
        ("--replace-all", second.to_str().unwrap()),
        ("--add", url.trim()),
    ] {
        run(&store, &["config", flag, "remote.origin.pushurl", push]);
        let err = expire_review_claims(&store, Utc::now(), false).unwrap_err();
        let outcome = HygieneOutcome {
            expired_claims: Some(Err(format!("{err:#}"))),
            ..Default::default()
        };
        let why = "claims kept: the hub `origin` pushes to another address than it fetches from";
        assert!(render_summary(&outcome, false).contains(why), "{err:#}");
        assert_eq!(tips(), before);
    }
}

fn assert_retention(claim: &Claim) {
    let now = Utc::now();
    assert!(expired(claim, now, &claim.host));
    let young = (now - chrono::TimeDelta::hours(23)).to_rfc3339();
    let rows: [&dyn Fn(&mut Claim); 14] = [
        &|c| (c.started_at, c.heartbeat_at) = (young.clone(), young.clone()),
        &|c| c.started_at = young.clone(),
        &|c| c.heartbeat_at = young.clone(),
        &|c| c.started_at = (now + chrono::TimeDelta::hours(1)).to_rfc3339(),
        &|c| c.started_at = "bad".into(),
        &|c| c.host.push('x'),
        &|c| c.host.clear(),
        &|c| c.process_backed = true,
        &|c| c.lease_id = Some("lease".into()),
        &|c| c.review_verb = false,
        &|c| c.scope = "MR-1".into(),
        &|c| c.scope = "PR-".into(),
        &|c| c.scope = "PR-1a".into(),
        &|c| c.scope = "BUG-1".into(),
    ];
    for (i, change) in rows.into_iter().enumerate() {
        let mut kept = claim.clone();
        change(&mut kept);
        assert!(!expired(&kept, now, &claim.host), "row {i}");
    }
}

#[test]
fn bug_2970_hygiene_refusals_preserve_routing_and_store() {
    use crate::session_hygiene::{finish_hygiene, render_summary, HygieneOptions, HygieneOutcome};
    let opts = HygieneOptions {
        dry_run: false,
        idle_hours: 24,
    };
    for case in ["dirty", "offline", "hook"] {
        let (dir, store, claim) = fixture(1);
        let root = dir.path();
        let (origin, offline) = (root.join("origin.git"), root.join("offline.git"));
        let before = tip(root, &store);
        match case {
            "dirty" => fs::write(store.join("objects/BUG/000/BUG-node-1.yaml"), "dirty").unwrap(),
            "offline" => fs::rename(&origin, &offline).unwrap(),
            _ => {
                reject_push(root, "#!/bin/sh\nexit 1\n");
            }
        }
        let finish = || {
            let outcome = HygieneOutcome {
                agent_gc: Some(Err("fixture".into())),
                ..Default::default()
            };
            finish_hygiene(root, &opts, Instant::now(), outcome)
                .unwrap_err()
                .to_string()
        };
        let claim_file = claim_path(&store, &claim.scope);
        let parked = root.join("claim");
        fs::rename(&claim_file, &parked).unwrap();
        if case == "offline" {
            let link = leases_dir(&store).join("link.toml");
            std::os::unix::fs::symlink(&parked, &link).unwrap();
            fs::create_dir(leases_dir(&store).join("folder.toml")).unwrap();
            assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 0);
            fs::remove_file(link).unwrap();
        }
        let baseline = finish();
        let rel = claim_file.strip_prefix(&store).unwrap().to_str().unwrap();
        fs::rename(parked, &claim_file).unwrap();
        let state = snapshot(&store);
        if case != "dirty" {
            expire_review_claims(&store, Utc::now(), false).unwrap_err();
        }
        assert_eq!(finish(), baseline, "{case}");
        assert_eq!(snapshot(&store), state, "{case}");
        if case == "offline" {
            fs::rename(offline, &origin).unwrap();
        }
        let after = tip(root, &store);
        if case == "dirty" {
            assert!(run(&origin, &["ls-tree", &after, "--", rel]).is_empty());
        } else {
            assert_eq!(after, before);
        }
    }
    let mut outcome = HygieneOutcome::default();
    outcome.expired_claims = Some(Err("reason".into()));
    let summary = render_summary(&outcome, false);
    assert!(
        summary.contains("claims    : removal not confirmed, the next run tries again: reason\n")
    );
}

// trace:BUG-2970 | ai:claude
fn refs(repo: &Path) -> String {
    String::from_utf8(run(
        repo,
        &["for-each-ref", "--format=%(objectname) %(refname)"],
    ))
    .unwrap()
}

fn assert_kept(result: Result<usize>, why: &str) {
    let err = format!("{:#}", result.unwrap_err());
    let outcome = crate::session_hygiene::HygieneOutcome {
        expired_claims: Some(Err(err.clone())),
        ..Default::default()
    };
    let summary = crate::session_hygiene::render_summary(&outcome, false);
    assert!(summary.contains(&format!("claims kept: {why}")), "{err}");
}

#[test]
fn bug_2970_system_pushurl_is_never_a_second_destination() {
    let (dir, store, _) = fixture(1);
    let root = dir.path();
    run(root, &["clone", "--bare", "origin.git", "second.git"]);
    // Only this store reads the system-level push URL; parallel tests do not.
    let (scoped, system) = (root.join("store.config"), root.join("system.config"));
    let push = format!(
        "[remote \"origin\"]\npushurl = {}\n",
        root.join("second.git").display()
    );
    fs::write(&scoped, push).unwrap();
    let gitdir = store.join(".git").canonicalize().unwrap();
    let (scoped, gitdir) = (scoped.display(), gitdir.display());
    let include = "[include]\npath = /etc/gitconfig\n";
    let include = format!("{include}[includeIf \"gitdir:{gitdir}\"]\npath = {scoped}\n");
    fs::write(&system, include).unwrap();
    let (hub, other) = (tip(root, &store), refs(&root.join("second.git")));
    let result = {
        let _env = crate::test_env::EnvVarGuard::set("GIT_CONFIG_SYSTEM", &system);
        expire_review_claims(&store, Utc::now(), false)
    };
    assert_eq!(refs(&root.join("second.git")), other, "{result:?}");
    if result.is_ok() {
        assert!(result.unwrap() == 1 && tip(root, &store) != hub);
    } else {
        assert_kept(result, "the hub `origin` pushes to another address");
        assert_eq!(tip(root, &store), hub);
    }
}

#[test]
fn bug_2970_url_rewrite_keeps_claims() {
    let (dir, store, _) = fixture(1);
    let root = dir.path();
    let (origin, before) = (root.join("origin.git"), tip(root, &store));
    // `hub:` expands to the hub, and that address is rewritten again on push.
    let base = format!("url.{}/.insteadOf", root.display());
    run(&store, &["config", &base, "hub:"]);
    run(&store, &["remote", "set-url", "origin", "hub:origin.git"]);
    let elsewhere = format!("url.{}.pushInsteadOf", root.join("second.git").display());
    run(&store, &["config", &elsewhere, origin.to_str().unwrap()]);
    let result = expire_review_claims(&store, Utc::now(), false);
    assert_kept(result, "a URL rewrite rule applies to the hub's address");
    assert_eq!(tip(root, &store), before);
}

#[test]
fn bug_2970_expiry_push_sends_no_tags() {
    let (dir, store, _) = fixture(1);
    let (root, branch) = (dir.path(), git::current_branch(&store).unwrap());
    run(&store, &["tag", "-a", "-m", "local", "local-only", "HEAD"]);
    run(&store, &["config", "push.followTags", "true"]);
    let (old, before) = (tip(root, &store), refs(&root.join("origin.git")));
    assert_eq!(expire_review_claims(&store, Utc::now(), false).unwrap(), 1);
    let line = |sha: &str| format!("{sha} refs/heads/{branch}\n");
    let expected = before.replace(&line(&old), &line(&tip(root, &store)));
    assert_ne!(expected, before);
    assert_eq!(refs(&root.join("origin.git")), expected);
}
