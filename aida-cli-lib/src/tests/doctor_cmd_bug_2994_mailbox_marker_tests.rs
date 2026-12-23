//! A wrong mailbox marker heals only when its category is named.
//! trace:BUG-2994 | ai:claude

use super::*;
use aida_core::mailbox::{write_local_message, Intent, Message, Recipient, SenderSource};

fn message(id: &str) -> Message {
    Message {
        subject: None,
        id: id.into(),
        thread_id: id.into(),
        from: "alice".into(),
        to: Recipient::Agent("bob".into()),
        timestamp: 1,
        in_reply_to: None,
        body: "b".into(),
        urgent: false,
        intent: Intent::Fyi,
        retracted: false,
        deleted: false,
        archived: false,
        from_source: SenderSource::Explicit,
        from_role: None,
        from_seat: None,
        from_session: None,
        from_vendor: None,
        relayed_from: None,
    }
}

#[test]
fn a_wrong_mailbox_marker_heals_only_when_its_category_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&root)
        .status()
        .unwrap();
    assert!(init.success());
    // A mailbox from before mailboxes had an ID, then one in a subfolder.
    std::fs::create_dir_all(root.join(".aida/mailbox")).unwrap();
    write_local_message(&root, &message("m1")).unwrap();
    assert!(
        scan_mailbox_marker(&root, true).is_none(),
        "not blocked yet"
    );
    std::fs::create_dir(root.join("sub")).unwrap();
    write_local_message(&root.join("sub"), &message("m2")).unwrap();

    let general = scan_mailbox_marker(&root, false).expect("blocked");
    assert!(!general.safe_heal, "a general --fix must not drop it");
    let named = scan_mailbox_marker(&root, true).expect("blocked");
    let opts = DoctorRunOptions {
        heal: true,
        yes: true,
        category: Some("mailbox-marker".into()),
        ..Default::default()
    };
    let skipped = heal_doctor_findings(&root, &[general], &opts, None).unwrap();
    assert_eq!(skipped[0].status, "skipped");
    // Not even `--fix --force --yes` at a terminal, which skips the gate above.
    let forced = DoctorRunOptions {
        heal: true,
        force: true,
        yes: true,
        ..Default::default()
    };
    let general = heal_doctor_finding(&root, &named, &forced).unwrap();
    assert_eq!(general.status, "skipped");
    assert!(scan_mailbox_marker(&root, true).is_some(), "still blocked");
    let healed = heal_doctor_findings(&root, &[named], &opts, None).unwrap();
    assert_eq!(healed[0].status, "healed");
    assert!(scan_mailbox_marker(&root, true).is_none());
}
