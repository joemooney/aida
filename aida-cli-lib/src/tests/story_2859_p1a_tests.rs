// trace:STORY-2859 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn story_2859_p1a_receipts() {
    use HealthOutcome::*;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let now = Utc::now();
    let queue = crate::deputy_shell::queue_in(root, "fixture").unwrap();
    let probe = || probe_health(root, now, &Ok(Default::default()), Ok(root.into()));
    let outcomes = |report: &HealthReceipt| (report.controller, report.supervisor);
    let dir = directory(root, true).unwrap().unwrap();
    assert_eq!(outcomes(&probe()), (Disabled, Disabled));
    dir.write("service-initialized", b"").unwrap();
    assert!(probe().to_string().contains("receipt is missing"));
    dir.write(SERVICE, b"invalid").unwrap();
    assert_eq!(outcomes(&probe()), (Unknown, Unknown));
    let live = Identity::current().unwrap();
    let mut dead = live.clone();
    dead.pid = i32::MAX as u32;
    let mut foreign = live.clone();
    foreign.start = format!("{}0", live.start);
    let stale = now - chrono::Duration::seconds(120);
    let fresh = Some(now);
    let check = |worker, host, checked_at, expected| {
        write_health_fixture(&dir, now, worker, host, checked_at, true, false);
        let report = probe();
        assert_eq!(outcomes(&report), expected);
        report
    };
    // Both exclusive handles outlive the same-thread probe.
    let owner = Directory::open(&root.join(".aida/admission-owner")).unwrap();
    let locks = [
        dir.file("admission.lock", true).unwrap(),
        owner.file("receipts.lock", true).unwrap(),
    ];
    for file in &locks {
        fs2::FileExt::lock_exclusive(file).unwrap();
    }
    let healthy = check(&live, &live, fresh, (Healthy, Healthy));
    assert_eq!((healthy.service, healthy.at), (NAME, now));
    assert!(healthy.diagnostics.is_empty());
    drop(locks);
    check(&dead, &live, fresh, (Stopped, Healthy));
    check(&live, &live, Some(stale), (Healthy, NoProgress));
    let missing = check(&live, &live, None, (Healthy, Unknown));
    let mismatch = check(&foreign, &live, fresh, (Unknown, Healthy));
    for (report, reason) in [
        (missing, "supervisor: missing checked_at heartbeat"),
        (mismatch, "controller: PID start time mismatch"),
    ] {
        assert!(report.to_string().contains(reason));
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["diagnostics"][0], reason);
    }

    std::fs::create_dir(&queue.root).unwrap();
    std::fs::write(queue.paused_path(), "").unwrap();
    assert_eq!(outcomes(&probe()), (Disabled, Disabled));
    std::fs::remove_file(queue.paused_path()).unwrap();
    crate::admission_drain::fixture_drain(root, "fixture", "maintenance", 600, now).unwrap();
    assert_eq!(outcomes(&probe()), (Disabled, Disabled));
}

#[cfg(target_os = "linux")]
fn write_health_fixture(
    dir: &Directory,
    now: DateTime<Utc>,
    worker: &Identity,
    host: &Identity,
    checked_at: Option<DateTime<Utc>>,
    host_active: bool,
    image_handoff: bool,
) {
    let state = serde_json::json!({
        "version": 1, "deputy": "fixture",
        "binding": {"grant": "fixture", "subject": "fixture", "principal": "fixture", "issued_at": now, "delegations": []},
        "worker": worker, "child_grant": "fixture", "host_active": host_active, "host": host,
        "checked_at": checked_at, "retry_after": now, "image_handoff": image_handoff,
    });
    dir.write(SERVICE, &serde_json::to_vec(&state).unwrap())
        .unwrap();
}

// trace:STORY-2859 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn story_2859_p1a_expired_drain_is_read_only() {
    use aida_core::exec_context::Environment;
    use HealthOutcome::Healthy;
    const CHILD_ROOT: &str = "STORY_2859_P1A_PROBE_ROOT";
    let Some(root) = Environment::capture().get(CHILD_ROOT).map(PathBuf::from) else {
        let temp = tempfile::tempdir().unwrap();
        let thread = std::thread::current();
        // A blocking flock regression must fail the test within the child deadline.
        let output = std::process::Command::new("/usr/bin/timeout")
            .args(["--kill-after=2s", "30s"])
            .arg(crate::test_exec::current_test_runner())
            .args(["--exact", "--nocapture", thread.name().unwrap()])
            .env(CHILD_ROOT, temp.path())
            .env("HOME", temp.path())
            .env_remove("AIDA_HOME")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "expired-drain probe child: {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    };

    let now = Utc::now();
    let live = Identity::current().unwrap();
    let dir = directory(&root, true).unwrap().unwrap();
    write_health_fixture(&dir, now, &live, &live, Some(now), true, false);
    let issued_at = now - chrono::Duration::seconds(120);
    crate::admission_drain::fixture_drain(&root, "fixture", "maintenance", 60, issued_at).unwrap();
    let owner = root.join(".aida/admission-owner");
    let drain_lock = owner.join("drain.lock");
    std::fs::remove_file(&drain_lock).unwrap();
    let journal = owner.join("loops-drain.journal");
    let before = std::fs::read(&journal).unwrap();

    let probe = || {
        let receipt = health_receipt(&root, now, &Ok(Default::default()));
        assert_eq!((receipt.service, receipt.at), (NAME, now));
        assert_eq!((receipt.controller, receipt.supervisor), (Healthy, Healthy));
        assert!(receipt.diagnostics.is_empty());
        let after = std::fs::read(&journal).unwrap();
        assert_eq!(after, before, "probe rewrote the expired drain journal");
    };
    probe();
    for path in [&drain_lock, &owner.join("receipts.lock")] {
        let error = path.symlink_metadata().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{path:?}");
    }

    let lock = std::fs::File::create(&drain_lock).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    probe();
    drop(lock);
}

#[cfg(target_os = "linux")]
#[test]
fn story_2859_p1c_withdrawn_heartbeat() {
    use HealthOutcome::*;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = directory(root, true).unwrap().unwrap();
    let now = Utc::now();
    let live = Identity::current().unwrap();
    let stale = now - chrono::Duration::seconds(121);
    for (checked_at, image_handoff, expected) in [
        (Some(now), false, Stopped),
        (Some(stale), false, Stopped),
        (Some(now), true, Healthy),
        (None, false, Unknown),
    ] {
        write_health_fixture(&dir, now, &live, &live, checked_at, false, image_handoff);
        let receipt = probe_health(root, now, &Ok(Default::default()), Ok(root.into()));
        assert_eq!(
            (receipt.controller, receipt.supervisor),
            (Healthy, expected),
            "checked_at={checked_at:?}, image_handoff={image_handoff}",
        );
        if expected == Stopped {
            let reason = "supervisor: heartbeat withdrawn";
            assert!(receipt.to_string().contains(reason));
            assert_eq!(serde_json::to_value(receipt).unwrap()["diagnostics"][0], reason);
        }
    }
}

#[test]
fn story_2859_p1c_finding_names_its_command() {
    let receipt = HealthReceipt {
        service: NAME,
        at: Utc::now(),
        controller: HealthOutcome::Healthy,
        supervisor: HealthOutcome::Stopped,
        diagnostics: Vec::new(),
    };
    let expected = if TRAIN {
        "Inspect aida advisor loops train-status"
    } else {
        "Inspect aida advisor loops status"
    };
    assert_eq!(receipt.finding().unwrap().action, expected);
}

// trace:STORY-2859 | ai:codex
#[test]
fn story_2859_only_a_scheduled_check_leaves_dispatch_failures_to_the_service() {
    use HealthOutcome::*;
    let all = [Healthy, Stopped, Disabled, NoProgress, Unknown];
    for (controller, supervisor) in all.into_iter().flat_map(|c| all.map(|s| (c, s))) {
        let receipt = HealthReceipt {
            service: NAME,
            at: Utc::now(),
            controller,
            supervisor,
            diagnostics: Vec::new(),
        };
        let fails = [controller, supervisor]
            .iter()
            .any(|outcome| !matches!(outcome, Healthy | Disabled));
        let own_notice = matches!(
            (controller, supervisor),
            (NoProgress, Healthy) | (NoProgress, Disabled)
        );
        let case = format!("{controller:?} {supervisor:?}");
        assert_eq!(receipt.finding().is_some(), fails, "{case}");
        assert_eq!(receipt.fails_check(false), fails, "{case}");
        assert_eq!(receipt.fails_check(true), fails && !own_notice, "{case}");
    }
}

/// The check as a person runs it, and as the scheduler runs it.
// trace:STORY-2859 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn story_2859_doctor_check_reads_who_runs_it() {
    let check = |scheduled: Option<&str>, stopped: bool| {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // The check reads its policy from a commit.
        crate::test_git::commit_fixture(root);
        let env = [("AIDA_SCHEDULE_CHILD", scheduled)];
        let _ambient = crate::test_env::AmbientGuard::hermetic_and(root, None, &env);
        let (now, live) = (Utc::now(), Identity::current().unwrap());
        let dir = directory(root, true).unwrap().unwrap();
        write_health_fixture(&dir, now, &live, &live, Some(now), !stopped, false);
        let failures = Failures {
            count: 3,
            ..Default::default()
        };
        dir.write("failures.json", &serde_json::to_vec(&failures).unwrap())
            .unwrap();
        crate::doctor_cmd::doctor_multi_agent(crate::doctor_cmd::DoctorRunOptions {
            category: Some("controller-health".into()),
            fail_on_findings: true,
            ..Default::default()
        })
        .map_err(|error| error.to_string())
    };
    let failed = Err("advisor loop health finding".to_string());
    assert_eq!(check(None, false), failed);
    assert_eq!(check(Some("1"), false), Ok(()));
    assert_eq!(check(Some("1"), true), failed);
}
