// trace:TASK-4014 | ai:codex
#[test]
fn task_4014_default_off_matches_pre_pr_launch() {
    use crate::gate::review_carryover::tests as carry;
    let (fixture, head) = carry::fixture();
    let root = fixture.path();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        (crate::review_watch::WATCH_HEAD, Some(&head)),
        ("AIDA_REVIEW_ROUND", Some("3")),
    ]);
    for setting in ["", "calibrate_findings = false # explicitly off\n"] {
        let config = format!("[review]\nfreshness = 'strict'\n{setting}");
        carry::write(root, ".aida/config.toml", &config);
        crate::review_blocking::commit_config_for_test(root);
        assert!(!freshness::project_admits_fast(root));
        let input = "/aida-review --pr 42";
        let policy = crate::review_blocking::prompt(root).unwrap();
        // This project has no remote, and a failed read is said. trace:BUG-3151 | ai:claude
        let unread =
            "The comments could not be read: set origin to the https or ssh URL of the project";
        let baseline = format!("{input}{policy}\n\n{unread}\n\n");
        let mut prompt = input.to_string();
        compose_launch_prompt(root, "reviewer", Some(42), false, false, &mut prompt).unwrap();
        assert_eq!(prompt.as_bytes(), baseline.as_bytes());
        let profile = &aida_core::vendors::PROFILES[0];
        let argv = |text| profile.headless_args(text, "session", None, None, None);
        assert_eq!(argv(&prompt).unwrap(), argv(&baseline).unwrap());
    }
}

// trace:TASK-4021 | ai:codex
#[test]
fn task_4021_direct_reviewer_uses_ledger_timestamp_and_round() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::gate::ledger::{self, ChangeKey};
    use crate::gate::review_carryover::tests as carry;
    let (fixture, h2) = carry::fixture();
    let root = fixture.path();
    let h1 = carry::git(root, &["rev-parse", "HEAD^"]);
    carry::write(root, "a.txt", "third head\n");
    let head = carry::commit(root, "third head");
    let origin = "https://github.com/test/repo";
    carry::git(root, &["config", "remote.origin.url", origin]);
    let config = "[review]\nfreshness = 'strict'\ncalibrate_findings = true\n";
    carry::write(root, ".aida/config.toml", config);
    crate::review_blocking::commit_config_for_test(root);
    let bin = root.join("fake-bin");
    std::fs::create_dir(&bin).unwrap();
    crate::test_exec::write_executable(
        &bin.join("gh"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' '{{\"url\":\"{origin}/pull/42\",\"state\":\"OPEN\",\"headRefOid\":\"{head}\",\"labels\":[]}}'\n"
        ),
    );
    let ledger_root = ledger::store_root(root).unwrap();
    let change = ChangeKey::pr(42);
    let rows = [
        (1, &h2, "2026-01-01T11:00:00Z", "2026-01-01T09:00:00Z"),
        (2, &h1, "2026-01-01T12:00:00+02:00", "2026-01-01T14:00:00Z"),
    ];
    let history: String = rows
        .into_iter()
        .map(|(seq, sha, at, recorded_at)| {
            format!("{}\n", serde_json::json!({
                "v": 1, "change": "PR-42", "seq": seq, "at": at, "kind": "verdict",
                "record": {"verdict": "request-changes", "reviewed_sha": sha, "recorded_at": recorded_at}
            }))
        })
        .collect();
    let seed = serde_json::from_str(history.lines().next().unwrap()).unwrap();
    ledger::store::append(&ledger_root, change, vec![seed]).unwrap();
    std::fs::write(ledger::store::ledger_file(&ledger_root, change), history).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let _env = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[
            ("PATH", Some(&path)),
            (crate::review_watch::WATCH_HEAD, None),
            ("AIDA_FROM_PR_HEAD_SHA", None),
            ("AIDA_REVIEW_ROUND", None),
            ("AIDA_REVIEW_VERDICT_FILE", None),
            ("AIDA_TEST_PR_HEAD_SHA", None),
        ],
    );
    assert!(crate::queue_cmd::is_standalone_reviewer("reviewer", true));
    let mut prompt = "/aida-review --pr 42".to_owned();
    compose_launch_prompt(root, "reviewer", Some(42), false, false, &mut prompt).unwrap();
    assert!(
        prompt.contains(&format!("Review round: 3. Previous reviewed head: {h2}.")),
        "{prompt}"
    );
}
