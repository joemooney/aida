use super::super::s4_host_git_tests::leased_at;
use super::*;

fn git_write(dir: &Path, args: &[&str]) {
    let args = [aida_core::git_ops::NO_AUTO_MAINTENANCE.as_slice(), args].concat();
    git_ok(dir, &args);
}

// trace:BUG-2804 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-564.AC1 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-564.AC2 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-564.AC3 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-564.AC4 | ai:codex
#[test]
fn bug_2804_ship_from_seat_checks_only_seat_trailers() {
    for base in ["main", "integration"] {
        check_seat_trailers(base);
    }
}

// trace:BUG-2804 | ai:codex
#[test]
fn bug_2804_ship_from_seat_tracking_base_cannot_exempt_post_launch_trailers() {
    let fx = fixture();
    let mut store = aida_core::RequirementsStore::new();
    store.requirements.push(title_spec("Seat publication"));
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    let branch = "seat-retarget";
    let (clone, tip) = seat_with_commit(
        &fx,
        "retarget",
        "c0ffee280401",
        branch,
        "fix: unresolved seat trailer (TASK-999999)",
    );
    // Simulate a retarget to a base containing the first post-launch commit.
    git_write(
        &clone,
        &["push", "-q", "origin", "HEAD:refs/heads/integration"],
    );
    git_write(&fx.main, &["fetch", "-q", "origin"]);
    assert_eq!(git_ok(&fx.main, &["rev-parse", "origin/integration"]), tip);
    git_write(
        &clone,
        &[
            "commit",
            "--allow-empty",
            "-qm",
            "fix: valid follow-up (BUG-1)",
        ],
    );
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| panic!("no PR requested"),
        after_open: &|_, _| panic!("no PR requested"),
    };
    let before = all_refs(&fx.main);
    let publish = || {
        crate::ship_from_seat::run_from_with_reconciliation(
            &fx.main,
            opts(&clone, false, true),
            &deps,
            false,
            false,
            "integration",
        )
    };
    let short = git_ok(&fx.main, &["rev-parse", "--short", &tip]);
    let assert_refused = || {
        let error = publish().unwrap_err().to_string();
        assert!(
            error.contains(&format!("{short} (TASK-999999) does not resolve")),
            "{error}"
        );
    };
    assert_refused();
    assert!(!ref_exists(&fx.origin, &format!("refs/heads/{branch}")));
    assert_eq!(all_refs(&fx.main), before);

    // Even host preparation inherits nothing when the base is already in HEAD.
    git_write(&clone, &["push", "-q", "origin", branch]);
    let paths = crate::seat_clone::prepare_rework_merge_with_base(
        &fx.main,
        &clone,
        branch,
        false,
        1,
        "c0ffee280401",
        None,
        || Ok("integration".into()),
    )
    .unwrap();
    assert!(paths.is_empty());
    let pin = crate::seat_clone::rework_pin_ref(&clone).unwrap();
    assert!(!ref_exists(&fx.main, &pin));
    assert_refused();
}

fn check_seat_trailers(base: &str) {
    let fx = fixture();
    let branch = "seat-integration";
    let base_ref = "refs/remotes/origin/integration";
    let mut store = aida_core::RequirementsStore::new();
    store.requirements.push(title_spec("Seat publication"));
    let mut rejected = title_spec("Rejected spec");
    rejected.spec_id = Some("BUG-2".into());
    rejected.status = aida_core::RequirementStatus::Rejected;
    store.requirements.push(rejected);
    let mut pending = title_spec("Pending agreed ID");
    pending.spec_id = Some("TASK-0123456789abcdef0123456789abcdef-042".into());
    pending.req_type = aida_core::RequirementType::Task;
    store.requirements.push(pending);
    crate::test_env::write_project_config_fixture(&fx.main, "store_path = \".aida-store\"\n");
    crate::test_env::home_fixture_storage(fx.main.join(".aida-store"))
        .save(&store)
        .unwrap();
    let seed = "fix: inherited (TASK-0123456789abcdef0123456789abcdef-9999)";
    git_ok(&fx.main, &["checkout", "-qb", "integration"]);
    git_write(&fx.main, &["commit", "--allow-empty", "-qm", seed]);
    git_write(&fx.main, &["push", "-qu", "origin", "integration"]);
    git_ok(&fx.main, &["checkout", "-q", "main"]);
    let clone = leased_at(&fx, "lane", "c0ffee002804", branch, base_ref);
    git_ok(&clone, &["config", "user.name", "Seat"]);
    git_ok(&clone, &["config", "user.email", "seat@example.com"]);
    let commit = |subject: &str| {
        git_write(&clone, &["commit", "--allow-empty", "-qm", subject]);
        git_ok(&clone, &["rev-parse", "HEAD"])
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &crate::seat_clone::bundle_branch,
        commit: &crate::seat_clone::commit_pending,
        forge: &|_| panic!("no PR requested"),
        after_open: &|_, _| panic!("--no-pr opened a PR"),
    };
    let publish = || crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, true), &deps);
    let remote = format!("refs/heads/{branch}");
    let tip = commit("fix: seat (BUG-1)");
    publish().unwrap();
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote]), tip);
    // A tracking-ref move after launch cannot change which commits were inherited.
    git_ok(&fx.main, &["update-ref", base_ref, "origin/main"]);
    let tip = commit("fix: pending origin identity (TASK-0123456789ABCDEF0123456789ABCDEF-0042)");
    publish().unwrap();
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote]), tip);
    let advance = format!("{seed}\n\nAdvance the PR base");
    git_ok(&fx.main, &["checkout", "-q", base]);
    git_write(&fx.main, &["commit", "--allow-empty", "-qm", &advance]);
    git_write(&fx.main, &["push", "-q", "origin", base]);
    git_ok(&fx.main, &["checkout", "-q", "main"]);
    crate::seat_clone::prepare_rework_merge_with_base(
        &fx.main,
        &clone,
        branch,
        false,
        1,
        "c0ffee002804",
        None,
        || Ok(base.into()),
    )
    .unwrap();
    let tracking = format!("refs/remotes/origin/{base}");
    let prepared_sha = git_ok(&fx.main, &["rev-parse", &tracking]);
    let pin = crate::seat_clone::rework_pin_ref(&clone).unwrap();
    assert_eq!(git_ok(&fx.main, &["rev-parse", &pin]), prepared_sha);
    // The default-track offline preview also works for integration reworks.
    let before = all_refs(&fx.main);
    crate::ship_from_seat::run_from(&fx.main, opts(&clone, true, true), &deps).unwrap();
    assert_eq!(all_refs(&fx.main), before);
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote]), tip);

    git_ok(&fx.main, &["update-ref", "-d", &tracking]);
    std::fs::write(clone.join("pending.txt"), "seat fix\n").unwrap();
    let mut pending = opts(&clone, false, true);
    pending.commit_pending =
        Some("fix: seat (BUG-1 TASK-0123456789ABCDEF0123456789ABCDEF-0042)".into());
    crate::ship_from_seat::run_from(&fx.main, pending, &deps).unwrap();
    git_ok(&clone, &["rev-parse", "HEAD^^2"]);
    git_ok(
        &fx.main,
        &["update-ref", &tracking, &format!("{prepared_sha}^")],
    );
    let tip = commit("fix: valid work after base rewind (BUG-1)");
    publish().unwrap();
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote]), tip);
    git_ok(&fx.main, &["update-ref", &tracking, &prepared_sha]);
    git_ok(&fx.main, &["update-ref", "-d", &pin]);
    let error = publish().unwrap_err().to_string();
    let short = git_ok(&fx.main, &["rev-parse", "--short", &prepared_sha]);
    assert!(
        error.contains(&format!(
            "{short} (TASK-0123456789abcdef0123456789abcdef-9999) does not resolve"
        )),
        "{error}"
    );
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote]), tip);
    git_ok(&fx.main, &["update-ref", &pin, &prepared_sha]);
    git_ok(&clone, &["checkout", "-qb", "seat-side"]);
    commit("fix: unknown seat trailer (TASK-999999)");
    let missing = git_ok(&clone, &["rev-parse", "--short", "HEAD"]);
    git_ok(&clone, &["checkout", "-q", branch]);
    commit("fix: main seat line (BUG-1)");
    git_write(
        &clone,
        &["merge", "--no-ff", "-qm", "Merge seat work", "seat-side"],
    );
    let error = publish().unwrap_err().to_string();
    assert!(
        error.contains(&format!("{missing} (TASK-999999) does not resolve")),
        "{error}"
    );
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote]), tip);
    assert!(import_refs(&fx.main).is_empty());
    commit("fix: rejected seat reference (Refs BUG-2)");
    let refs = git_ok(&clone, &["rev-parse", "--short", "HEAD"]);
    let error = publish().unwrap_err().to_string();
    let summary = error.lines().next().unwrap();
    for item in [
        format!("{missing} (TASK-999999) does not resolve"),
        format!("{refs} (BUG-2) resolves to a rejected spec"),
    ] {
        assert!(summary.contains(&item), "{error}");
    }
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote]), tip);
    assert!(import_refs(&fx.main).is_empty());
}
