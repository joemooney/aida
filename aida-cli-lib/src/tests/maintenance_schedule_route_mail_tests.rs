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
    let events = bug_1655_trip_disk_guard(root, 1, "alarm report");
    let trip = &events[0];
    let route = |name, seat| seat_task(name, &[seat], None, &["CronJobFailed"]);
    let first = route("ops/route", " Seat:Integration ");
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| deliver_route_mail(root, &r.store, &first, trip).unwrap());
        }
    });
    let view = read_own_mail(root, &r.store, &own_audience_in(root), &passive_limits());
    assert_eq!(view.unread().len(), 1);
    let mut archived = view.unread()[0].clone();
    archived.archived = true;
    write_message(root, &archived).unwrap();
    let second = route("ops_route", "seat:integration");
    let routes = vec![route("broken", "seat:absent"), first, second];
    bug_1655_route(root, routes, &events);
    let state = load_state(root).unwrap();
    assert_eq!(state.tasks["broken"].last_seen_event_ts, Some(at(11)));
    assert_eq!(state.tasks["ops/route"].last_seen_event_ts, Some(trip.ts));
    assert_eq!(state.tasks["ops_route"].last_seen_event_ts, Some(trip.ts));
    let mail = read_local_messages(root).unwrap();
    assert_eq!(mail.len(), 2);
    assert!(mail.contains(&archived));
}
