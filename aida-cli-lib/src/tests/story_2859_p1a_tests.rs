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
        let state = serde_json::json!({
            "version": 1, "deputy": "fixture",
            "binding": {"grant": "fixture", "subject": "fixture", "principal": "fixture", "issued_at": now, "delegations": []},
            "worker": worker, "child_grant": "fixture", "host_active": true, "host": host,
            "checked_at": checked_at, "retry_after": now,
        });
        dir.write(SERVICE, &serde_json::to_vec(&state).unwrap())
            .unwrap();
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
