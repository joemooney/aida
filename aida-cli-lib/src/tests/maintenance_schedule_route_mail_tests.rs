// trace:TASK-4017 | ai:codex
#[test]
fn task_4017_route_mail_retries_once_and_isolates_cursors() {
    use crate::mailbox_store::{read_local_messages, write_message};
    use crate::mailbox_view::{own_audience_in, passive_limits, read_own_mail, tests::*};
    let _env = d1_env();
    let r = mail_repo();
    let root = &r.main;
    register_self_as_reviewer(root);
    for (_, mut entry) in crate::agent_registry::load_entries(root) {
        entry.seat = Some("integration".into());
        crate::agent_registry::write_entry(root, &entry).unwrap();
    }
    let broken = seat_task(
        "broken",
        &["seat:absent", "seat:integration"],
        None,
        &["CronJobFailed"],
    );
    let events = bug_1655_trip_disk_guard(root, 1, "alarm report");
    let trip = &events[0];
    let route = |name, seat| seat_task(name, &[seat], None, &["CronJobFailed"]);
    let first = seat_task(
        "ops/route",
        &[" Seat:Integration ", "seat: integration"],
        None,
        &["CronJobFailed"],
    );
    let pending = route_mail(&first, trip).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| deliver_route_mail(root, &r.store, &first, &pending).unwrap());
        }
    });
    let view = read_own_mail(root, &r.store, &own_audience_in(root), &passive_limits());
    assert_eq!(view.unread().len(), 1);
    let mut archived = view.unread()[0].clone();
    archived.archived = true;
    write_message(root, &archived).unwrap();
    let second = route("ops_route", "seat:integration");
    let routes = vec![broken, first, second];
    bug_1655_route(root, routes, &events);
    let state = load_state(root).unwrap();
    assert_eq!(state.tasks["broken"].last_seen_event_ts, Some(trip.ts));
    assert_eq!(state.tasks["ops/route"].last_seen_event_ts, Some(trip.ts));
    assert_eq!(state.tasks["ops_route"].last_seen_event_ts, Some(trip.ts));
    let mail = read_local_messages(root).unwrap();
    assert_eq!(mail.len(), 3);
    assert!(schedule_ledger::load(&r.store, "broken")
        .unwrap()
        .pending_mail
        .iter()
        .any(|m| m.0 == pending.0));
    assert!(mail.contains(&archived));
    events::rotate_over_cap(root, 1);
    std::fs::write(events::events_path(root), "rotated stream").unwrap();
    events::rotate_over_cap(root, 1);
    assert!(events::read_all_with_archive(root).is_empty());
    let mut entry = crate::agent_registry::load_entries(root).remove(0).1;
    entry.id = "previous-holder".into();
    entry.seat = Some("absent".into());
    entry.name = Some("new-holder".into());
    crate::mailbox_resolver::reserve_test_reader(root, &entry);
    crate::agent_registry::write_entry(root, &entry).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        r#"
[[schedule.jobs]]
name = "broken"
seats = ["seat:absent", "seat:integration"]
on = ["CronJobFailed"]
prompt = "review"
enabled = true
"#,
    )
    .unwrap();
    run_tick(root, true, None).unwrap();
    assert_eq!(
        load_state(root).unwrap().tasks["broken"].last_seen_event_ts,
        Some(trip.ts)
    );
    let mail = read_local_messages(root).unwrap();
    assert_eq!(mail.len(), 4);
    assert!(mail.iter().any(|m| m.to
        == aida_core::mailbox::Recipient::Agent("seat:absent".into())
        && m.body.contains("alarm report")));
    assert!(schedule_ledger::load(&r.store, "broken")
        .unwrap()
        .pending_mail
        .is_empty());
}

/// Two trips are pending in the ledger and trip A cannot be delivered: B is
/// still retried and delivered on the same tick, and only A stays pending.
// trace:BUG-2832 | ai:codex
#[test]
fn task_4017_route_mail_retries_each_pending_trip_independently() {
    use crate::mailbox_store::read_local_messages;
    use crate::mailbox_view::tests::*;
    let _env = d1_env();
    let r = mail_repo();
    let root = &r.main;
    let route = seat_task("ops", &["oncall"], None, &["CronJobFailed"]);
    let trip_a: PendingMail = ("trip-a".into(), "disk: a failed".into(), at(12));
    let trip_b: PendingMail = ("trip-b".into(), "disk: b failed".into(), at(12));
    // Publish A once to learn its message path, then block that path so
    // every later delivery of A fails while B's stays writable.
    deliver_route_mail(root, &r.store, &route, &trip_a).unwrap();
    let dir = aida_core::mailbox::local_mailbox_dir(crate::mailbox_store::mailbox_home(root).root());
    let blocked = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .unwrap();
    std::fs::remove_file(&blocked).unwrap();
    std::fs::create_dir(&blocked).unwrap();
    assert!(deliver_route_mail(root, &r.store, &route, &trip_a).is_err());
    let mut ledger = JobLedger::new("ops");
    ledger.pending_mail = vec![trip_a.clone(), trip_b];
    schedule_ledger::save(&r.store, &ledger).unwrap();
    // No event is readable: the retry has only the ledger to go on.
    bug_1655_route(root, vec![route], &[]);
    let mail = read_local_messages(root).unwrap();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert!(mail[0].body.contains("b failed"));
    let pending = schedule_ledger::load(&r.store, "ops").unwrap().pending_mail;
    assert_eq!(pending, vec![trip_a]);
    assert_eq!(load_state(root).unwrap().tasks["ops"].last_seen_event_ts, Some(at(12)));
}
