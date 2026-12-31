// trace:TASK-3902 | ai:codex
#[test]
fn task_3902_session_hygiene_dry_run_preserves_unshipped_markers() {
    let (_tmp, root) = primary_checkout();
    let mut ambient = crate::test_env::AmbientGuard::hermetic(&root, None);
    ambient.unset_key(crate::events::EVENTS_DISABLE_ENV);
    // Detection needs an answered listing. trace:BUG-3162 | ai:codex
    let gh = root.join(".aida/gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\n[ \"$1 $2\" = 'pr list' ] && echo '[]'\n");
    ambient.set_key("AIDA_TEST_GH_BINARY", gh.to_str().unwrap());
    let branch = "task-3902-work";
    git(&root, &["checkout", "-qb", branch]);
    let output = crate::test_git::git_command()
        .current_dir(&root)
        .args(["commit", "-qam", "local work (TASK-3902)"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    git(&root, &["checkout", "-q", "main"]);
    let mut lease = lease_json("adad1e083902", &root, serde_json::json!({}));
    lease.branch = branch.into();
    write_lease(&root, &lease);
    let markers = root.join(".aida/unshipped-work-seen");
    let hygiene = |dry_run| {
        crate::session_hygiene::run(&crate::session_hygiene::HygieneOptions {
            dry_run,
            idle_hours: 24,
        })
        .unwrap();
    };
    hygiene(true);
    let fields = [crate::schedule_predicate::Field::SessionsFinishedUnreaped].into();
    crate::maintenance_schedule::collect_snapshot(&root, &fields, None);
    assert!(!markers.exists(), "dry run created a detection marker");
    std::fs::create_dir(&markers).unwrap();
    let directory = std::fs::File::open(&markers).unwrap();
    directory.set_modified(std::time::UNIX_EPOCH).unwrap();
    let before = directory.metadata().unwrap().modified().unwrap();
    hygiene(true);
    assert_eq!(std::fs::read_dir(&markers).unwrap().count(), 0);
    assert_eq!(directory.metadata().unwrap().modified().unwrap(), before);
    let events = || crate::events::read_all(&root);
    let (pid, identity) = dead_pid_with_identity();
    let gone = lease_json(
        "adad1e083903",
        &root.join("missing-worktree"),
        serde_json::json!({"active_pid": pid, "active_pid_start_time": identity}),
    );
    write_lease(&root, &gone);
    crate::session_hygiene::apply_with_detection(&root, std::time::Instant::now());
    assert!(!lease_path(&root, &gone.id).exists(), "reap did not run");
    assert_eq!(std::fs::read_dir(&markers).unwrap().count(), 0);
    hygiene(false);
    assert_eq!(std::fs::read_dir(&markers).unwrap().count(), 1);
    assert_eq!(events()[0].kind.name(), "UnshippedWorkDetected");
    hygiene(false);
    assert_eq!(events().len(), 1);
}
