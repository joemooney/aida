// trace:STORY-4656 | ai:codex
use super::*;
use crate::mailbox_cmd::{mail_received, resolve_reply_recipient, SEND_WORDS};
use crate::mailbox_view::{tests::mail, unbound_facts};
use std::fs;

#[test]
fn story_4656_s4_options_stay_outside() {
    let program = include_str!("../mailbox_engine.rs")
        .split_once("#[cfg(test)]")
        .unwrap()
        .0;
    assert!(!program.contains("\"--"));
}

fn request() -> SendMail<'static> {
    SendMail {
        target: None,
        subject: None,
        allow_new_thread: true,
        thread: None,
        in_reply_to: None,
        urgent: false,
        intent: "fyi",
        relayed_from: None,
        allow_second_person: false,
        queue_for_role: false,
        lane: false,
        explicit_report_to: false,
        sender: Box::new(|| Sender {
            name: "reader".into(),
            source: SenderSource::Explicit,
            role: None,
            seat: None,
        }),
        provenance: |_| (Some(format!("session:{}", "a".repeat(64))), None),
        words: SEND_WORDS,
        received: mail_received,
        reply_recipient: resolve_reply_recipient,
        body: Box::new(|_| panic!("early body")),
    }
}

#[test]
fn story_4656_s4_send() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = root.join(".aida-store");
    let at = MailPlace {
        project_root: root,
        store_root: &store,
        archive_hint: |_, _| None,
        audience: |_| ResolvedAudience::from_facts(&unbound_facts("reader", None, None)),
    };
    fs::create_dir_all(store.join("registry")).unwrap();
    fs::write(store.join("registry/team.toml"), "[members]\nMira = []\n").unwrap();
    let events = crate::events::events_path(root);
    let dir = mailbox::local_mailbox_dir(root);
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    fs::write(&dir, "blocked").unwrap();
    let broadcast = || SendMail {
        target: Some(Target::Broadcast),
        body: Box::new(|_| Ok("you".into())),
        ..request()
    };
    let mut blocked = broadcast();
    blocked.allow_second_person = true;
    assert_eq!(send(&at, blocked).unwrap_err().kind, Failed);
    assert!(!events.exists());
    assert_eq!(fs::read_to_string(&dir).unwrap(), "blocked");
    fs::remove_file(dir).unwrap();
    for id in ["twin-a", "twin-b"] {
        let mut msg = mail(id, "reader", 1, false);
        msg.from = "Mira".into();
        msg.thread_id = "family".into();
        mailbox::write_local_message_quiet(root, &msg).unwrap();
    }
    let files = || mailbox_store::read_all_messages_strict(root).unwrap();
    let before = files();
    let refused = |req, kind| {
        let error = send(&at, req).unwrap_err();
        assert_eq!(error.kind, kind, "{error:?}");
        assert_eq!(files(), before);
        assert!(!events.exists());
        error.notes
    };
    refused(request(), Invalid);
    refused(broadcast(), NotAllowed);
    let mut bad = request();
    bad.target = Some(Target::Named("nobody"));
    bad.intent = "wrong";
    refused(bad, NotAllowed);
    for (q, kind) in [("missing", NotFound), ("twin", Ambiguous)] {
        let mut req = request();
        req.in_reply_to = Some(q);
        refused(req, kind);
    }
    let mut req = request();
    req.in_reply_to = Some("twin-a");
    req.intent = "wrong";
    req.sender = Box::new(|| panic!("early sender"));
    assert_eq!(refused(req, Invalid), ["replying to Mira"]);
    let mut req = request();
    req.in_reply_to = Some("twin-b");
    req.body = Box::new(|_| anyhow::bail!("body unavailable"));
    assert_eq!(refused(req, Failed), ["replying to Mira"]);

    let mut req = request();
    req.in_reply_to = Some("twin-b");
    req.body = Box::new(|notes| {
        assert_eq!(notes.as_slice(), ["replying to Mira"]);
        Ok("thanks".into())
    });
    let sent = send(&at, req).unwrap();
    assert_eq!(sent.notes, ["replying to Mira"]);
    assert_eq!(sent.thread, "family");
    let msg = files().into_iter().find(|m| m.id == sent.id).unwrap();
    assert_eq!(msg.from_session, (request().provenance)(root).0);
    assert_eq!(msg.to, sent.to);
    let event: crate::events::Event = serde_json::from_slice(&fs::read(events).unwrap()).unwrap();
    assert!(matches!(event.kind, crate::events::EventKind::MailReceived{to} if to == "Mira"));
}

#[test]
fn story_4656_s4_operator() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let registry = root.join(".aida-store/registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("team.toml"), "[members]\nMira = []\n").unwrap();
    let _env = crate::test_env::AgentSessionIsolation::apply(&[("AIDA_USER", Some("Mira"))]);
    crate::vendor_outage::mail_operator(root, "reset".into()).unwrap();
    let messages = mailbox_store::read_local_messages(root).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].to, Recipient::Agent("person:mira".into()));
    assert_eq!(messages[0].body, "reset");
}
