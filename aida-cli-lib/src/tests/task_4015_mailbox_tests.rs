// trace:TASK-4015 | ai:codex
#[test]
fn mailbox_person_alert_reaches_unseated_operator() {
    use aida_core::mailbox::Recipient;
    assert!(aida_core::mailbox_identity::person_address(&"x".repeat(121)).is_some());
    assert!(aida_core::mailbox_identity::person_address(&"İ".repeat(41)).is_none());
    let (project, store) = store_with_person_joe();
    let root = project.path();
    let _env = crate::test_env::AgentSessionIsolation::apply(&[
        ("AIDA_USER", Some("jOE")),
        ("AIDA_AGENT_NAME", Some("person:someone-else")),
    ]);
    handle_mailbox_command(&send_to("PERSON:Joe", "lane alert", None, false), &store).unwrap();
    let messages = mailbox_store::read_local_messages(root).unwrap();
    let alert = &messages[0];
    assert_eq!(alert.to, Recipient::Agent("person:joe".into()));
    let facts = crate::collect_mail_identity_facts_in(Some(root));
    assert!(!aida_core::mailbox_identity::inbox_identities(&facts)
        .iter()
        .any(|key| key == "person:someone-else"));
    let limits = crate::mailbox_view::explicit_limits();
    let channel = crate::collect_mail_channel(root, None, &facts, &limits, None);
    assert_eq!((channel.unread, channel.shared_unread), (1, 0));
    assert_eq!(channel.previews[0].subject, "lane alert");
    let evidence = mailbox_store::ReadEvidence::load(root).unwrap();
    assert!(stranded_mail_rows(root, &messages, &evidence).is_empty());
    let unread = mailbox_store::oldest_unread_by_recipient(root, &store).unwrap();
    let known = crate::shift::known_mail_recipients(root);
    let later = chrono::DateTime::from_timestamp_millis(alert.timestamp + 120_000).unwrap();
    let plan = crate::shift::mail_escalations(60, &unread, &known, &Default::default(), later);
    assert_eq!(plan.escalate, ["person:joe"]);
    let archive = || archive_mailbox_older_than(root, &store, None, "-1m").unwrap();
    archive();
    assert!(!mailbox_store::read_local_messages(root).unwrap()[0].archived);
    mailbox_store::record_seen(root, "person:joe", &[&alert.id]).unwrap();
    archive();
    assert!(mailbox_store::read_local_messages(root).unwrap()[0].archived);
}
