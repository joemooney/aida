//! trace:BUG-3038 | ai:codex
use aida_core::mailbox_delivery::DeliverySidecar;
use std::process::Command;

#[test]
fn bug_3038_awaiting_leaves_role_mail_for_inbox() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let pid = std::process::id().to_string();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_aida"))
            .current_dir(project.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("AIDA_USER", "reader")
            .env("AIDA_SESSION_ROLE", "advisor")
            .env("CLAUDE_PID", &pid)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["init", "--git-init"]);
    for role in ["advisor", "product"] {
        let message = serde_json::from_value(serde_json::json!({
            "id": role, "thread_id": role, "from": "private-sender",
            "to": {"kind": "agent", "agent": role},
            "timestamp": 1790000000000_i64, "subject": "private-subject",
            "body": format!("private-body-{role}"),
        }))
        .unwrap();
        let delivery = DeliverySidecar::queued(role, role, 1790000000000);
        aida_cli_lib::mailbox_store::write_message_with_deliveries(
            project.path(),
            &message,
            Some(&delivery),
        )
        .unwrap();
    }
    run(&[
        "agent", "register", &pid, "--type", "claude", "--role", "advisor", "--name", "reader",
    ]);
    let human = run(&["awaiting", "--no-ci", "--format", "human"]);
    let toon = run(&["awaiting"]);
    let json = run(&["awaiting", "--no-ci", "--json"]);
    for output in [&human, &toon, &json] {
        assert!(!output.contains("private-"), "{output}");
    }
    let line = "1 mail waits for you — `aida mailbox inbox`";
    assert_eq!(human.matches(line).count(), 1, "{human}");
    assert_eq!(
        toon.matches("mail_role_queued: 1\nmail_role_queued_cmd: aida mailbox inbox\n")
            .count(),
        1,
        "{toon}"
    );
    let report: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(report["mail"]["role_queued"], 1, "{json}");
    assert_eq!(
        report["mail"]["role_queued_cmd"], "aida mailbox inbox",
        "{json}"
    );
    for key in ["unread", "role_unread", "shared_unread"] {
        assert_eq!(report["mail"][key], 0, "{json}");
    }
    let inbox = run(&["mailbox", "inbox"]);
    assert!(inbox.contains("private-body-advisor"), "{inbox}");
    assert!(!inbox.contains("private-body-product"), "{inbox}");
    let after = run(&["awaiting", "--no-ci", "--json"]);
    let report: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert!(report["mail"].get("role_queued").is_none(), "{after}");
    assert!(report["mail"].get("role_queued_cmd").is_none(), "{after}");
}
