use super::*;

// trace:STORY-3321 | ai:codex
#[test]
fn failure_reports_retry_and_mail_one_rendered_trip() {
    let tmp = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
    let root = tmp.path();
    let routes = vec![
        seat_task("guard-route", &["advisor"], None, &["CronJobFailed"]),
        seat_task("wildcard-route", &["*"], None, &["CronJobFailed"]),
    ];
    let events = bug_1655_trip_disk_guard(root, 1, "");
    let mailbox = crate::mailbox_store::mailbox_dir(root);
    std::fs::write(&mailbox, "blocks delivery").unwrap();
    bug_1655_route(root, routes.clone(), &events);
    let route = schedule_ledger::load(&store_root(root), "guard-route").unwrap();
    let pending = route.trip_mail.values().next().unwrap().as_ref().unwrap();
    assert!(pending.contains("finding: "));
    let state = load_state(root).unwrap();
    assert_eq!(state.tasks["guard-route"].last_seen_event_ts, Some(at(11)));
    std::fs::remove_file(&mailbox).unwrap();

    std::thread::scope(|scope| {
        let tick = || {
            if let Some(_lock) = try_tick_lock(root).unwrap() {
                bug_1655_route(root, routes.clone(), &events);
            }
        };
        scope.spawn(tick);
        tick();
    });
    assert_eq!(
        load_state(root).unwrap().tasks["guard-route"].last_seen_event_ts,
        events.last().map(|event| event.ts)
    );
    let mail = crate::mailbox_store::read_local_messages(root).unwrap();
    let operator = aida_core::mailbox::inbox_for("operator", &mail);
    assert_eq!(mail.len(), 1);
    assert_eq!(operator.len(), 1);
    assert!(mail[0].body.contains("\nfinding: "));
    assert!(!mail[0].body.contains("\"findings\""));
    let ledger = schedule_ledger::load(&store_root(root), "disk-headroom-guard").unwrap();
    let report = ledger.failure_trips[0].report.as_ref().unwrap();
    assert_eq!(report.len(), 8190);
    assert!(std::fs::read_to_string(log_path(root))
        .unwrap()
        .contains(report));
    std::fs::remove_file(mailbox.join(format!("{}.json", mail[0].id))).unwrap();
    bug_1655_route(root, routes, &events);
    assert!(crate::mailbox_store::read_local_messages(root)
        .unwrap()
        .is_empty());
}
