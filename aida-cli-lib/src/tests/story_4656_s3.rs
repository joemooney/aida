// trace:STORY-4656 | ai:codex
use super::*;
use crate::mailbox_view::{tests::mail, unbound_facts};
use std::{error::Error as _, fs};

#[test]
fn story_4656_s3_refusals() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let at = MailPlace {
        project_root: root,
        store_root: &root.join(".aida-store"),
        archive_hint: |_, id| Some(id.into()),
        audience: |_| ResolvedAudience::from_facts(&unbound_facts("reader", None, None)),
    };
    for id in ["twin-a", "twin-b", "gone"] {
        let mut msg = mail(id, "reader", 1, false);
        msg.deleted = id == "gone";
        mailbox::write_local_message_quiet(root, &msg).unwrap();
    }
    let partial = at.book().resolve("missing").unwrap_err();
    assert!(partial.chain().count() > 1);
    let files = || crate::mailbox_store::read_all_messages_strict(root).unwrap();
    let before = files();
    let request = |message| Mutation {
        message,
        actor: || "reader".into(),
        operator: || "other".into(),
    };
    let mut unknown = request("missing");
    unknown.actor = || panic!("early actor");
    let error = super::retract(&at, &RetractMail(unknown)).err().unwrap();
    assert_eq!(error.kind, NotFound);
    let retract = |id| retract(&at, &RetractMail(request(id))).err().unwrap().kind;
    let delete = |id| delete(&at, &DeleteMail(request(id))).err().unwrap().kind;
    for (id, kind) in [("missing", NotFound), ("twin", Ambiguous)] {
        let read = read(&at, &ReadMessage(id)).err().unwrap();
        let thread = thread(&at, &ReadThread(id)).err().unwrap();
        assert_eq!(read.kind, kind);
        assert_eq!(thread.kind, kind);
        assert!(read.source().unwrap().is::<MailboxResolveFailure>());
        let notes = if kind == NotFound { vec![id] } else { vec![] };
        assert_eq!(read.notes, notes);
        assert_eq!(thread.notes, notes);
        if kind == NotFound {
            assert_eq!(format!("{read:#}"), format!("{partial:#}"));
            assert_eq!(format!("{:#}", Error::new(read)), format!("{partial:#}"));
        }
        assert_eq!(retract(id), kind);
        assert_eq!(delete(id), kind);
    }
    assert_eq!(retract("twin-a"), NotAllowed);
    assert_eq!(delete("twin-a"), NotAllowed);
    assert_eq!(retract("gone"), Invalid);
    let settings = "[mailbox]\nallow_delete=false\nallow_retract=false";
    fs::write(root.join(".aida/config.toml"), settings).unwrap();
    assert_eq!(retract("missing"), NotAllowed);
    assert_eq!(delete("missing"), NotAllowed);
    assert_eq!(files(), before);
}
