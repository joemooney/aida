// trace:TASK-4015 | ai:codex
#[test]
fn mailbox_person_alert_reaches_unseated_operator() {
    use crate::{collect_mail_channel, mailbox_view};
    use aida_core::mailbox::{Intent, Recipient};
    let project = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
    let root = project.path();
    let store = root.join(".aida-store");
    std::fs::create_dir_all(store.join("registry")).unwrap();
    let names: Vec<_> = (122..=129).map(|len| "x".repeat(len)).collect();
    let mut roster = "[members]\njoe = [\"operator\"]\n\"person:joe\" = []\n".to_owned();
    for name in &names {
        roster.push_str(&format!("{name} = []\n"));
    }
    std::fs::write(store.join("registry/team.toml"), roster).unwrap();
    let enroll = aida_core::team::write_member_seats(&store, "PeRsOn:joe", None, |_| Some(vec![]));
    assert_eq!(enroll.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);

    let env = crate::test_env::AgentSessionIsolation::apply(&[
        ("AIDA_USER", Some("joe")),
        ("AIDA_AGENT_NAME", Some("launcher")),
    ]);
    let send =
        |to: &str, body: &str| handle_mailbox_command(&send_to(to, body, None, false), &store);
    let read = || mailbox_store::read_local_messages(root).unwrap();
    mailbox_store::set_watermark(root, "person_joe", chrono::Utc::now().timestamp_millis())
        .unwrap();
    send(" PERSON:Joe ", "You were mentioned on TASK-4015").unwrap();
    let mut alert = read().pop().unwrap();
    alert.timestamp -= 2 * 86_400_000;
    alert.urgent = true;
    alert.intent = Intent::Request;
    mailbox_store::write_message(root, &alert).unwrap();
    send("joe", "direct").unwrap();
    assert_eq!(
        read().into_iter().map(|m| m.to).collect::<Vec<_>>(),
        vec![Recipient::Agent("joe".into()); 2]
    );

    let limits = mailbox_view::explicit_limits();
    let read_channel =
        |facts: &crate::MailIdentityFacts| collect_mail_channel(root, None, facts, &limits, None);
    let facts = crate::collect_mail_identity_facts_in(Some(root));
    assert_eq!(read_channel(&facts).unread, 2);
    let bound = mailbox_view::bound_facts("joe", "codex");
    assert_eq!(bound.own_handle(), Some("joe"));
    let channel = read_channel(&bound);
    assert_eq!(channel.urgent, 1);
    assert_eq!(channel.overdue_requests.len(), 1);
    let known = crate::known_mailbox_identities(root);
    assert!(known.contains("joe") && !known.contains("person:joe"));
    let unread = mailbox_store::oldest_unread_by_recipient(root, &store).unwrap();
    let known = crate::shift::known_mail_recipients(root);
    let now = chrono::Utc::now();
    let plan = crate::shift::mail_escalations(60, &unread, &known, &Default::default(), now);
    assert_eq!(plan.escalate, ["joe"]);
    let gc = archive_phantom_inboxes_for(&store, &[]).unwrap();
    assert_eq!((gc.archived, gc.readdressed), (0, 0));
    mailbox_store::record_seen(root, "joe", &[&alert.id]).unwrap();
    archive_mailbox_older_than(root, &store, None, "1m").unwrap();
    assert!(read().iter().any(|m| m.id == alert.id && m.archived));
    for (i, spelling) in ["person:joe", "PERSON:Joe"].into_iter().enumerate() {
        let mut legacy = alert.clone();
        legacy.id = format!("legacy-literal-inbox-{i}");
        legacy.to = Recipient::Agent(spelling.into());
        mailbox_store::write_message(root, &legacy).unwrap();
    }
    assert_eq!(read_channel(&facts).unread, 1);
    drop(env);
    for name in &names[..7] {
        send(&format!("person:{name}"), "boundary").unwrap();
        let facts = mailbox_view::unbound_facts(name, None, None);
        assert_eq!(read_channel(&facts).unread, 1);
    }
    assert!(send(&format!("person:{}", names[7]), "too long").is_err());
}
