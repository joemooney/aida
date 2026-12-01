use super::*;

// trace:TASK-3737 | ai:codex
#[test]
fn schedule_done_preserves_host_skipped_watch_identity() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", crate::test_home::test_home());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = store_root(root);
    init_watch_node(root, "A");
    tracking(root, Some("B"));
    sync_local(root);
    let config = root.join(".aida/config.toml");
    let watch = std::fs::read_to_string(&config).unwrap();
    let duplicate = "[[schedule.jobs]]\nname='renamed-watch'\ncommand='doctor'\nevery='1h'\n";
    let builtin = "lane-liveness-advisor";
    assert!(builtin_routed_seat_task(&store, builtin).is_some());

    for (job, body) in [
        ("renamed-watch", watch.clone()),
        ("renamed-watch", format!("{watch}{duplicate}")),
        (builtin, watch.replace("renamed-watch", builtin)),
        (
            MANDATE_RENEWAL_JOB,
            watch.replace("renamed-watch", MANDATE_RENEWAL_JOB),
        ),
    ] {
        std::fs::write(&config, body).unwrap();
        let mut ledger = JobLedger::new(job);
        ledger.last_run = Some(at(11));
        ledger.due_since = Some(at(12));
        schedule_ledger::save(&store, &ledger).unwrap();
        let mut state = ScheduleState::default();
        state.tasks.entry(job.into()).or_default().last_run_at = Some(at(11));
        save_state(root, &state).unwrap();
        let paths = [schedule_ledger::ledger_path(&store, job), state_path(root)];
        let before = paths.each_ref().map(|path| std::fs::read(path).unwrap());

        let err = done_as(root, job, Some("reported"), Ok(None), false).unwrap_err();
        assert_eq!(err.to_string(), format!("{job}: skipped: watch_host is B"));
        assert_eq!(paths.map(|path| std::fs::read(path).unwrap()), before);
    }
}
