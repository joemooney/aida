use super::*;

// trace:TASK-4017 | ai:codex
#[test]
fn task_4017_route_mail_retries_once_and_isolates_cursors() {
    use crate::mailbox_store::{mailbox_dir, read_local_messages, write_message};
    let tmp = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
    let root = tmp.path();
    bug_1655_trip_disk_guard(root, 1, "retained report");
    let unrelated = Event::new(None, "", EventKind::PrMerged { pr: 1 });
    events::emit(root, &unrelated);
    let mailbox = mailbox_dir(root);
    std::fs::write(&mailbox, "block writes").unwrap();
    let tasks = vec![
        seat_task("route", &["advisor", "product"], None, &["CronJobFailed"]),
        seat_task(
            "overlap",
            &["Product", "reviewer"],
            None,
            &["CronJobFailed"],
        ),
        seat_task("unrelated", &["reviewer"], None, &["PrMerged"]),
    ];
    bug_1655_route(root, tasks, &events::read_all(root));
    let cursor = load_state(root).unwrap().tasks["unrelated"].last_seen_event_ts;
    assert_eq!(cursor, Some(unrelated.ts));
    let route = schedule_ledger::load(&store_root(root), "route").unwrap();
    assert_eq!(route.trip_mail.len(), 2);
    let mut published = route.trip_mail.into_values().next().unwrap().unwrap();
    assert!(published.body.contains("retained report"));
    std::fs::rename(events::events_path(root), events::events_archive_path(root)).unwrap();
    std::fs::remove_file(mailbox).unwrap();
    published.archived = true; // Make a replay that overwrites the mailbox file observable.
    write_message(root, &published).unwrap();
    bug_1655_route(root, vec![], &events::read_all(root));
    let mail = read_local_messages(root).unwrap();
    assert_eq!(mail.len(), 3);
    assert!(mail.contains(&published));
    for seat in ["advisor", "product", "reviewer"] {
        assert!(!aida_core::mailbox::inbox_for(seat, &mail).is_empty());
    }
}
