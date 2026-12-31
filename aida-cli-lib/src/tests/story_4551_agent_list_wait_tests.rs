//! STORY-4551 slice 2, (h): `aida agent list`, as text and as JSON, and a
//! send to the seat say whether an Antigravity seat waits for mail: whether
//! its `aida watch --until-wake` holds the seat's lock, under the row's
//! worktree or under the main checkout.
// trace:STORY-4551 | ai:claude
use super::*;
use std::path::Path;

/// Hold the seat's wait lock under `root`, as a running wait does.
fn hold_wait(root: &Path) -> std::fs::File {
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let lock = std::fs::File::create(root.join(".aida/wait-seat-product.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    lock
}

/// (h) The list, as text and JSON, and a send say whether the seat waits.
pub(super) fn list_and_send_show_the_wait() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (held, free) = stdout.split_once("== free ==").expect("both listings");
        let row = |listing: &str| {
            listing
                .lines()
                .find(|l| l.contains("agy-product-1"))
                .unwrap_or_default()
                .to_string()
        };
        assert!(row(held).contains("waits for mail"), "{stdout}");
        assert!(row(free).contains("not waiting for mail"), "{stdout}");
        assert!(
            stderr.contains("  seat:product waits for mail."),
            "{stderr}"
        );
        assert!(
            stderr
                .contains("  seat:product is not waiting for mail; it reads it at its next turn."),
            "{stderr}"
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let worktree = root.join("seat-worktree");
    let store = root.join(".aida-store");
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    let _env = crate::test_env::AgentSessionIsolation::apply(&[
        ("AIDA_AGENT_TYPE", Some("antigravity")),
        ("AIDA_OUTPUT_FORMAT", None),
    ]);
    let entry = agent_registry::register_spawned_agent_with_row(
        &root,
        "antigravity",
        std::process::id(),
        agent_registry::SpawnedRow {
            role: Some("product".into()),
            current_spec: None,
            worktree_path: worktree.clone(),
            binary: None,
            name: Some("agy-product-1".into()),
            native_session_id: None,
            resumed_from: None,
            description: None,
            delegate_seats: Vec::new(),
            seat: Some("product".into()),
        },
    )
    .unwrap();
    crate::mailbox_resolver::reserve_test_reader(&root, &entry);
    let json = |root: &Path| {
        let ctx = agent_registry::AgentClassifyContext::new(chrono::Utc::now(), 30, vec![]);
        let (views, _) = agent_registry::agent_views_for_list(root, &ctx, false, false);
        let json = agent_list_json(root, &views, 0, false);
        json["agents"][0]["mail_wait"].clone()
    };
    let send = |body: &str| {
        crate::mailbox_cmd::handle_mailbox_command(
            &crate::MailboxCommand::Send {
                to: Some("seat:product".into()),
                broadcast: false,
                body: Some(body.into()),
                subject: None,
                body_file: None,
                stdin: false,
                thread: None,
                in_reply_to: None,
                from: Some("advisor".into()),
                urgent: false,
                intent: "fyi".into(),
                relayed_from: None,
                allow_second_person: false,
                queue_for_role: false,
            },
            &store,
        )
        .unwrap();
    };
    for held_under in [&worktree, &root] {
        let lock = hold_wait(held_under);
        assert_eq!(json(&root), "waits for mail");
        assert_eq!(
            crate::mail_wake::seat_send_notes(&root, "seat:product"),
            ["seat:product waits for mail."]
        );
        drop(lock);
    }
    let lock = hold_wait(&worktree);
    send("while it waits");
    agent_ls_in(&root, false, false, false).unwrap();
    drop(lock);
    println!("== free ==");
    assert_eq!(json(&root), "not waiting for mail");
    send("while it does not wait");
    agent_ls_in(&root, false, false, false).unwrap();
    // A row of another vendor, or without a seat, keeps its cell.
    assert_eq!(
        crate::mail_wake::seat_wait_state(&root, "codex", Some("product"), &worktree),
        None
    );
    assert_eq!(
        crate::mail_wake::seat_wait_state(&root, "antigravity", None, &worktree),
        None
    );
}

#[cfg(unix)]
#[test]
fn story_4551_list_and_send_show_the_wait() {
    list_and_send_show_the_wait();
}
