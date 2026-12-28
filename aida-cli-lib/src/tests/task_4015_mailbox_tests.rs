//! TASK-4015: mail sent to `person:<name>` is seen and counted the same way
//! by every inbox reader, whatever the spelling of the address.
// trace:TASK-4015 | ai:claude

use crate::cli::MailboxCommand;
use crate::mailbox_cmd::{handle_mailbox_command, MailboxCaller, MailboxTarget};
use crate::mailbox_store;
use aida_core::mailbox::{inbox_for, merge_dedup, Recipient};

fn lane_alert(to: &str) -> MailboxCommand {
    MailboxCommand::Send {
        to: Some(to.into()),
        broadcast: false,
        body: Some("TASK-1 produced no work.".into()),
        subject: Some("Lane produced no work".into()),
        body_file: None,
        stdin: false,
        thread: None,
        in_reply_to: None,
        from: Some("[aida lane launcher]".into()),
        urgent: false,
        intent: "fyi".into(),
        relayed_from: None,
        allow_second_person: true,
        queue_for_role: false,
    }
}

/// AC2: an operator with no seat lease gets a lane alert addressed with a
/// sloppy spelling of their person address. Every reader sees one message.
#[test]
fn a_person_alert_to_an_unseated_operator_is_seen_by_every_reader() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = project.path();
    let store = root.join(".aida-store");
    std::fs::create_dir_all(store.join("registry")).unwrap();
    std::fs::write(
        store.join("registry").join("team.toml"),
        "[members]\nJoe = []\n",
    )
    .unwrap();
    let home_path = home.path().to_string_lossy().into_owned();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("HOME", Some(home_path.as_str())),
        ("AIDA_USER", Some("joe")),
        ("AIDA_HANDLE", None),
        ("AIDA_AGENT_NAME", None),
        ("AIDA_SESSION_ROLE", None),
        ("AIDA_ROTATION_SEAT", None),
        ("AIDA_AGENT_TYPE", None),
        ("AIDA_HOOK_PAYLOAD", None),
        ("CLAUDE_CODE_SESSION_ID", None),
        ("CODEX_THREAD_ID", None),
        ("CODEX_SESSION_ID", None),
        ("CLAUDE_PID", None),
    ]);
    let prev = crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
        project_root: root.to_path_buf(),
        stdin_is_terminal: false,
        stdout_is_terminal: false,
        stderr_is_terminal: false,
    }));

    handle_mailbox_command(
        &lane_alert("person:Joe "),
        MailboxTarget(
            &store,
            MailboxCaller::Lane {
                explicit_report_to: false,
            },
        ),
    )
    .unwrap();

    let merged = merge_dedup(
        &mailbox_store::read_local_messages(root).unwrap(),
        &mailbox_store::read_canonical_messages(&store).unwrap(),
    );
    assert_eq!(merged.len(), 1, "the alert is delivered");
    let to = match &merged[0].to {
        Recipient::Agent(a) => a.clone(),
        Recipient::Broadcast => panic!("the alert is direct mail"),
    };
    let facts = crate::collect_mail_identity_facts_in(Some(root));
    let mut missed = Vec::new();

    // The inbox and `mailbox archive --read-only --older-than` select the
    // operator's mail through the inbox identity set.
    let ids = crate::inbox_identities_for(&facts);
    if !ids.iter().any(|id| !inbox_for(id, &merged).is_empty()) {
        missed.push(format!("inbox/archive identities {ids:?} miss {to:?}"));
    }
    // `aida awaiting` and `aida whoami` share this channel.
    let mail = crate::status_awaiting::collect_mail_channel(
        root,
        None,
        &facts,
        &crate::mailbox_view::tests::passive_limits_with_wide_deadline(),
        None,
    );
    if mail.unread != 1 {
        missed.push(format!("awaiting/whoami count {} for {to:?}", mail.unread));
    }
    let evidence = mailbox_store::ReadEvidence::load(root).unwrap();
    let stranded = crate::mailbox_cmd::stranded_rows(root, &merged, &evidence);
    if !stranded.is_empty() {
        missed.push(format!("{to:?} listed as stranded"));
    }
    let plan = crate::shift::mail_escalations(
        0,
        &mailbox_store::unread_by_recipient(&merged, &evidence),
        &crate::shift::known_mail_recipients(root),
        &Default::default(),
        chrono::Utc::now() + chrono::Duration::hours(1),
    );
    if !plan.unknown.is_empty() || plan.verdicts.iter().map(|v| v.unread).sum::<i64>() != 1 {
        missed.push(format!("shift unread check: {plan:?}"));
    }

    crate::test_ambient::replace(prev);
    assert!(missed.is_empty(), "readers missed the alert: {missed:#?}");
    assert_eq!(to, "person:joe", "the alert is stored in the one spelling");
}

/// The helper canonicalises every spelling and refuses what the recipient
/// shape check refuses.
#[test]
fn person_address_has_one_spelling_and_the_recipient_shape_bounds() {
    use aida_core::mailbox::{person_address, recipient_id_rejection};
    for raw in ["Joe", "person:Joe", " PERSON:joe ", "person: joe"] {
        assert_eq!(
            person_address(raw).as_deref(),
            Some("person:joe"),
            "{raw:?}"
        );
    }
    assert_eq!(person_address("person:"), None);
    for refused in ["", "  ", "-x", "33492", "BUG-52", "L4425"] {
        assert!(recipient_id_rejection(refused).is_some(), "{refused:?}");
        assert_eq!(person_address(refused), None, "{refused:?}");
        assert_eq!(
            person_address(&format!("person:{refused}")),
            None,
            "{refused:?}"
        );
    }
    assert_eq!(crate::mail_key(" Person:Joe "), "person:joe");
    assert_eq!(crate::mail_key(" Advisor "), "advisor");
}
