//! STORY-1843 B2b adapter conformance on one real common-Git repository:
//! main, a sibling worktree and the canonical store worktree. Every
//! own-audience reader sees the same logical view, a partial view is never
//! an empty success, and the explicit read marks exactly what it displayed.
// trace:STORY-1843 | ai:claude
use super::*;
use aida_core::mailbox_logical::ResolvedAudience;
use std::path::PathBuf;
use std::process::Command;

pub(crate) fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t.t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t.t")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// `main` (a Git checkout), a sibling worktree `sib`, and the store
/// worktree at `main/.aida-store` on the `aida-store` branch.
pub(crate) struct MailRepo {
    _dir: tempfile::TempDir,
    pub(crate) main: PathBuf,
    pub(crate) sib: PathBuf,
    pub(crate) store: PathBuf,
}

pub(crate) fn mail_repo() -> MailRepo {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join("README.md"), "seed").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "seed"]);
    let sib = base.join("sib");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "sib", sib.to_str().unwrap()],
    );
    let store = main.join(".aida-store");
    git(&main, &["branch", "aida-store"]);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            store.to_str().unwrap(),
            "aida-store",
        ],
    );
    MailRepo {
        _dir: dir,
        main,
        sib,
        store,
    }
}

pub(crate) fn mail(id: &str, to: &str, ts: i64, urgent: bool) -> Message {
    Message {
        id: id.to_string(),
        thread_id: id.to_string(),
        from: "sender".to_string(),
        to: aida_core::mailbox::Recipient::Agent(to.to_string()),
        timestamp: ts,
        in_reply_to: None,
        body: format!("body of {id}"),
        subject: None,
        urgent,
        intent: aida_core::mailbox::Intent::Fyi,
        retracted: false,
        deleted: false,
        archived: false,
        from_source: aida_core::mailbox::SenderSource::Explicit,
        from_role: None,
        from_seat: None,
        from_session: None,
        from_vendor: None,
        relayed_from: None,
    }
}

pub(crate) fn put_canonical(store: &Path, m: &Message) {
    let dir = crate::mailbox_store::canonical_dir(store);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{}.json", m.id)),
        serde_json::to_vec(m).unwrap(),
    )
    .unwrap();
}

fn operator() -> ResolvedAudience {
    ResolvedAudience::from_facts(&unbound_facts("operator", Some("advisor"), None))
}

// trace:BUG-3084 | ai:codex
/// Keep the passive caps when a test needs a complete read on a busy runner.
pub(crate) fn passive_limits_with_wide_deadline() -> ReadLimits {
    let mut limits = passive_limits();
    limits.deadline = explicit_limits().deadline;
    limits
}

fn view_from(root: &Path, store: &Path, audience: &ResolvedAudience) -> OwnMail {
    read_own_mail(root, store, audience, &explicit_limits())
}

#[test]
fn bug2839_mailbox_digest_keeps_boundary_message_readable() {
    use crate::mailbox_store::{
        canonical_dir, digest_local_to_canonical, mailbox_dir, write_message,
    };
    use aida_core::mailbox_lifecycle::{activation::test_writer_scan, guard::retire_checkout};

    let r = mail_repo();
    let mut large = mail("large", "operator", 1_700_000_000_000, false);
    let small = mail("small", "operator", large.timestamp + 1, false);
    large.body.clear();
    large.body = "x".repeat(1_048_483 - serde_json::to_vec_pretty(&large).unwrap().len());
    assert_eq!(serde_json::to_vec_pretty(&large).unwrap().len(), 1_048_483);
    large.from_session = Some(format!("session:{}", "a".repeat(64)));
    assert_eq!(serde_json::to_vec_pretty(&large).unwrap().len(), 1_048_577);
    let compact = serde_json::to_vec(&large).unwrap();
    assert!(compact.len() <= 1_048_576);
    write_message(&r.sib, &small).unwrap();
    std::fs::write(mailbox_dir(&r.sib).join("large.json"), compact).unwrap();

    assert_eq!(digest_local_to_canonical(&r.store, &r.sib).unwrap(), 2);
    let shared = std::fs::read(canonical_dir(&r.store).join("large.json")).unwrap();
    assert_eq!(shared.len(), 1_048_483);
    assert!(serde_json::from_slice::<Message>(&shared)
        .unwrap()
        .from_session
        .is_none());
    let view = view_from(&r.main, &r.store, &operator());
    assert_eq!(view.coverage(), &crate::mailbox_view::Coverage::Complete);
    let bodies: Vec<_> = view
        .records()
        .iter()
        .map(|r| r.message.body.as_str())
        .collect();
    assert_eq!(bodies, [large.body.as_str(), small.body.as_str()]);
    assert_eq!(digest_local_to_canonical(&r.store, &r.sib).unwrap(), 0);

    let _writers = test_writer_scan(true);
    retire_checkout(&r.sib, "digest boundary fixture")
        .unwrap()
        .unwrap()
        .reopen()
        .unwrap();
}

fn ids(messages: &[&Message]) -> Vec<String> {
    let mut out: Vec<String> = messages.iter().map(|m| m.id.clone()).collect();
    out.sort();
    out
}

/// The shared matrix: a sibling-only message and a canonical-only urgent
/// message are visible to every own-audience adapter from main; reading
/// them from main marks them so every adapter, from either checkout, sees
/// them read.
#[test]
fn story1843_adapters_share_one_logical_view_and_one_read_state() {
    let r = mail_repo();
    let audience = operator();
    crate::mailbox_store::write_message(&r.sib, &mail("sib-only", "operator", 10, false)).unwrap();
    put_canonical(&r.store, &mail("canon-urgent", "advisor", 20, true));
    crate::mailbox_store::write_message(&r.main, &mail("someone-else", "stranger", 30, true))
        .unwrap();

    let view = view_from(&r.main, &r.store, &audience);
    assert_eq!(view.coverage(), &Coverage::Complete);
    assert_eq!(ids(&view.unread()), vec!["canon-urgent", "sib-only"]);
    // Notice, statusline urgent count and the latency warning agree.
    let keys: Vec<String> = audience.keys().map(str::to_string).collect();
    let notice = crate::mailbox_cmd::notice_text(&view, &keys, 10);
    assert!(notice.contains("2 unread"), "{notice}");
    assert!(!notice.contains("partial"), "{notice}");
    assert_eq!(
        crate::read_urgent_unread_count_for(&r.main, &audience, &explicit_limits()),
        Some(1)
    );
    assert!(crate::mailbox_latency_warning_for(&view, 1_000_000, 0)
        .is_some_and(|w| w.contains("oldest unread") && !w.contains("partial")));
    // The sibling sees the same view.
    let from_sib = view_from(&r.sib, &r.store, &audience);
    assert_eq!(ids(&from_sib.unread()), vec!["canon-urgent", "sib-only"]);

    // The explicit inbox shows both and marks exactly those, in main.
    let rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, true, 0);
    assert_eq!(rows.len(), 2);
    ack_displayed(&r.main, &view, &rows).unwrap();

    for root in [&r.main, &r.sib] {
        let after = view_from(root, &r.store, &audience);
        assert!(after.unread().is_empty(), "read from {root:?}");
        assert!(after
            .records()
            .iter()
            .all(|rec| ReadState::of(rec) == ReadState::Read));
        assert_eq!(crate::mailbox_cmd::notice_text(&after, &keys, 10), "");
    }
    assert_eq!(
        crate::read_urgent_unread_count_for(&r.main, &audience, &explicit_limits()),
        Some(0)
    );
    // The receipts are per key the message was addressed to.
    assert!(crate::mailbox_store::read_receipts(&r.main, "operator").contains_key("sib-only"));
    assert!(crate::mailbox_store::read_receipts(&r.main, "advisor").contains_key("canon-urgent"));
    // Another recipient's mail never entered the view or got a receipt.
    assert!(crate::mailbox_store::read_receipts(&r.main, "stranger").is_empty());
}

/// A legacy watermark alone is not new mail (passive surfaces stay quiet)
/// and reads as `read (legacy)` in the explicit inbox. Displaying it
/// explicitly acknowledges it in the receipt anchor (B2c) with no read time
/// claimed: no local timed receipt is invented for it.
#[test]
fn story1843_legacy_watermark_is_not_new_and_is_labelled() {
    let r = mail_repo();
    let audience = operator();
    crate::mailbox_store::write_message(&r.main, &mail("old", "operator", 10, true)).unwrap();
    crate::mailbox_store::set_watermark(&r.main, "operator", 10).unwrap();
    crate::mailbox_store::write_message(&r.main, &mail("new", "operator", 20, false)).unwrap();

    let view = view_from(&r.main, &r.store, &audience);
    assert_eq!(ids(&view.unread()), vec!["new"]);
    assert_eq!(
        crate::read_urgent_unread_count_for(&r.main, &audience, &explicit_limits()),
        Some(0),
        "a legacy-read urgent message does not light the statusline"
    );
    let unread_rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, true, 0);
    assert_eq!(unread_rows.len(), 1);
    let default_rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, false, 5);
    let states: Vec<_> = default_rows
        .iter()
        .map(|rec| (rec.message.id.as_str(), ReadState::of(rec).as_str()))
        .collect();
    assert_eq!(states, vec![("new", "unread"), ("old", "read (legacy)")]);

    ack_displayed(&r.main, &view, &default_rows).unwrap();
    let receipts = crate::mailbox_store::read_receipts(&r.main, "operator");
    assert!(receipts.contains_key("new"));
    assert!(
        !receipts.contains_key("old"),
        "a legacy read has no known read time; no receipt is invented"
    );
    let after = view_from(&r.main, &r.store, &audience);
    assert!(after
        .records()
        .iter()
        .all(|rec| ReadState::of(rec) == ReadState::Read));
    assert!(matches!(
        after
            .records()
            .iter()
            .find(|rec| rec.message.id == "old")
            .unwrap()
            .read,
        aida_core::mailbox_logical::ReadEvidence::Acknowledged {
            origin: aida_core::mailbox_logical::AckOrigin::Anchor { legacy: true },
            ..
        }
    ));
}

/// A worktree that vanished from disk makes every adapter say the view is
/// partial; none of them reports caught up or empty.
#[test]
fn story1843_partial_view_is_never_an_empty_success() {
    let r = mail_repo();
    let audience = operator();
    std::fs::remove_dir_all(&r.sib).unwrap();

    let view = view_from(&r.main, &r.store, &audience);
    assert!(view.is_partial());
    assert!(view.unread().is_empty());
    let keys: Vec<String> = audience.keys().map(str::to_string).collect();
    let notice = crate::mailbox_cmd::notice_text(&view, &keys, 10);
    assert!(notice.contains("mail view partial"), "{notice}");
    assert!(notice.contains("Worktree"), "{notice}");
    assert!(
        !notice.contains(r.sib.to_str().unwrap()),
        "no private path in the notice"
    );
    assert_eq!(
        crate::mailbox_latency_warning_for(&view, 1_000_000, 0).as_deref(),
        Some("⚠ mail: view partial — some mail may be missing")
    );
}

#[test]
fn bug2892_inbox_names_bounded_places_without_leaking_to_notice() {
    let r = mail_repo();
    for n in 0..3 {
        let path = r.sib.with_file_name(format!("gone\n{n}"));
        git(
            &r.main,
            &["worktree", "add", "--detach", path.to_str().unwrap()],
        );
        std::fs::remove_dir_all(path).unwrap();
    }
    std::fs::remove_dir_all(&r.sib).unwrap();
    put_canonical(&r.store, &mail("large", "operator", 1, false));
    let mut limits = explicit_limits();
    limits.max_message_bytes = 1;
    let audience = operator();
    let view = read_own_mail(&r.main, &r.store, &audience, &limits);
    let note = view.inbox_partial_note().unwrap();
    let prefix = "mail view partial: canonical store (too many bytes),";
    assert!(note.starts_with(prefix), "{note}");
    assert_eq!(note.matches("(Worktree").count(), 2, "{note}");
    assert!(
        note.contains("gone\\n") && note.contains("and 2 more"),
        "{note}"
    );
    assert!(note.contains("and 2 more;"), "{note}");
    assert_eq!(note.lines().count(), 1, "{note}");
    let keys = audience.keys().map(str::to_string).collect::<Vec<_>>();
    let notice = crate::mailbox_cmd::notice_text(&view, &keys, 10);
    let fixture_path = r.main.parent().unwrap().to_str().unwrap();
    for text in [view.partial_note().unwrap(), notice] {
        assert!(!text.contains(fixture_path), "{text}");
        assert!(!text.contains("inbox --unread"), "{text}");
    }
    assert!(!note.contains("inbox --unread"), "{note}");
}

#[test]
fn bug2892_inbox_names_the_cause_of_an_omitted_place() {
    let r = mail_repo();
    for name in ["gone-a", "gone-b"] {
        let path = r.sib.with_file_name(name);
        git(
            &r.main,
            &["worktree", "add", "--detach", path.to_str().unwrap()],
        );
        std::fs::remove_dir_all(path).unwrap();
    }
    std::fs::remove_dir_all(&r.sib).unwrap();
    let mailbox = crate::mailbox_store::canonical_dir(&r.store);
    std::fs::create_dir_all(&mailbox).unwrap();
    std::fs::write(mailbox.join("corrupt.json"), "{").unwrap();

    let view = view_from(&r.main, &r.store, &operator());
    let note = view.inbox_partial_note().unwrap();
    for name in ["gone-a", "gone-b", "sib"] {
        let path = r.sib.with_file_name(name);
        assert!(
            note.contains(&format!("{} (Worktree", path.display())),
            "{note}"
        );
    }
    assert!(note.contains("and 1 more (CorruptMessage);"), "{note}");
    assert_eq!(note.matches("CorruptMessage").count(), 1, "{note}");
    assert!(!note.contains("canonical store"), "{note}");
    assert!(
        note.contains(crate::mail_retention::PRUNE_COMMAND),
        "{note}"
    );
}

/// A non-Git project reads its own local mailbox, typed partial.
#[test]
fn story1843_local_only_project_reads_its_own_mail_as_partial() {
    let dir = tempfile::tempdir().unwrap();
    let audience = operator();
    crate::mailbox_store::write_message(dir.path(), &mail("local", "operator", 1, false)).unwrap();
    let view = view_from(dir.path(), &dir.path().join(".aida-store"), &audience);
    assert_eq!(ids(&view.unread()), vec!["local"]);
    assert!(view
        .partial_note()
        .is_some_and(|n| n.contains("NotAGitCheckout")));
}

/// `--agent` narrows the verified audience; it never widens it.
#[test]
fn story1843_selector_only_narrows() {
    let audience = operator();
    assert!(audience.narrowed_to("advisor").is_some());
    assert!(audience.narrowed_to("Operator").is_some());
    assert!(audience.narrowed_to("stranger").is_none());
}

/// The collector reads the env adapters it owns; with the suite runner's
/// own session hidden it projects no binding.
#[test]
fn story1843_collector_reads_env_and_projects_no_binding_when_isolated() {
    let _g = crate::test_env::AgentSessionIsolation::apply(&[
        ("AIDA_USER", Some("collector-user")),
        (crate::agent_handle::HANDLE_ENV, Some("child-handle")),
        ("AIDA_AGENT_NAME", Some("launch-name")),
        ("AIDA_SESSION_ROLE", Some("reviewer")),
        ("AIDA_AGENT_TYPE", Some("codex")),
    ]);
    let facts = crate::collect_mail_identity_facts();
    assert_eq!(facts.own_handle(), None);
    assert!(!facts.binding_unverified());
    assert_eq!(
        aida_core::mailbox_identity::inbox_identities(&facts),
        vec![
            "collector-user",
            "child-handle",
            "launch-name",
            "reviewer",
            "codex"
        ]
    );
}

/// Hold the env lock with no ambient session and an unbound `operator`
/// reader in the `advisor` role, as every own-audience command sees it.
fn operator_env() -> crate::test_env::AgentSessionIsolation {
    crate::test_env::AgentSessionIsolation::apply(&[
        ("AIDA_USER", Some("operator")),
        ("AIDA_SESSION_ROLE", Some("advisor")),
        ("AIDA_AGENT_TYPE", None),
    ])
}

fn run(store: &Path, cmd: crate::cli::MailboxCommand) -> Result<()> {
    crate::mailbox_cmd::handle_mailbox_command(&cmd, store)
}

/// F1 (PR #2952 review, round 1): every ID an own-audience listing displays
/// resolves in the follow-up verbs against the same logical snapshot. A
/// sibling-only message is listed by the inbox, then read, threaded and
/// replied to from main; a source-local write to it refuses and names the
/// worktree that holds it. The reader's own sent mail resolves too.
#[test]
fn story1843_every_listed_id_resolves_in_the_follow_up_verbs() {
    use crate::cli::MailboxCommand;
    let _env = operator_env();
    let r = mail_repo();
    crate::mailbox_store::write_message(&r.sib, &mail("sib-only", "operator", 10, false)).unwrap();
    let mut sent = mail("sent-from-sib", "someone", 15, false);
    sent.from = "operator".into();
    sent.thread_id = "sib-only".into();
    crate::mailbox_store::write_message(&r.sib, &sent).unwrap();
    crate::mailbox_store::write_message(&r.main, &mail("main-local", "operator", 20, false))
        .unwrap();

    // The inbox lists the sibling-only message...
    let view = view_from(&r.main, &r.store, &own_audience());
    assert!(view
        .records()
        .iter()
        .any(|rec| rec.message.id == "sib-only"));
    // ...and every follow-up verb resolves it, by ID and by prefix.
    run(
        &r.store,
        MailboxCommand::Read {
            message_id: "sib-only".into(),
            json: false,
        },
    )
    .unwrap();
    run(
        &r.store,
        MailboxCommand::Read {
            message_id: "sib-o".into(),
            json: false,
        },
    )
    .unwrap();
    run(
        &r.store,
        MailboxCommand::Thread {
            thread_id: "sib-only".into(),
        },
    )
    .unwrap();
    let book = crate::mailbox_view::addressable(&r.main, &r.store);
    assert_eq!(
        aida_core::mailbox::reply_target_thread("sib-only", book.messages()).as_deref(),
        Some("sib-only"),
        "a reply attaches to the listed message's thread"
    );
    let thread = aida_core::mailbox::thread("sib-only", book.messages());
    let ids: Vec<&str> = thread.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["sib-only", "sent-from-sib"],
        "own sent mail joins"
    );

    // Writes stay source-local: archiving a sibling-only message (read
    // first) and retracting one's own sibling-only send both refuse, naming
    // the worktree that holds it.
    let rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, true, 0);
    ack_displayed(&r.main, &view, &rows).unwrap();
    let archive = |id: &str| MailboxCommand::Archive {
        message_id: Some(id.into()),
        older_than: None,
        read_only: false,
        agent: None,
    };
    let err = run(&r.store, archive("sib-only")).unwrap_err().to_string();
    assert!(err.contains("another worktree"), "{err}");
    assert!(err.contains(r.sib.to_str().unwrap()), "{err}");
    let err = run(
        &r.store,
        MailboxCommand::Retract {
            message_id: "sent-from-sib".into(),
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("another worktree"), "{err}");
    // A message this checkout holds archives once read: the receipt the
    // inbox wrote is the read evidence (no legacy watermark is advanced).
    run(&r.store, archive("main-local")).unwrap();
    assert_eq!(
        crate::mailbox_store::read_watermark(&r.main, "operator"),
        None
    );
    // An unknown ID is still a typed not-found.
    let err = run(
        &r.store,
        MailboxCommand::Read {
            message_id: "nope".into(),
            json: false,
        },
    )
    .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<crate::MailboxResolveFailure>(),
        Some(crate::MailboxResolveFailure::NotFound { .. })
    ));
}

/// F3 (ruling 76 Q3): an inbox read writes per-ID receipts only. A late,
/// old-timestamp arrival in the same local source after a read that
/// displayed newer sibling and canonical mail is still new to every passive
/// surface.
#[test]
fn story1843_a_late_old_arrival_after_a_read_is_still_new() {
    let r = mail_repo();
    let audience = operator();
    crate::mailbox_store::write_message(&r.sib, &mail("sib-new", "operator", 100, false)).unwrap();
    put_canonical(&r.store, &mail("canon-new", "advisor", 200, false));
    let view = view_from(&r.main, &r.store, &audience);
    let rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, true, 0);
    ack_displayed(&r.main, &view, &rows).unwrap();
    assert_eq!(
        crate::mailbox_store::read_watermark(&r.main, "operator"),
        None
    );
    assert_eq!(
        crate::mailbox_store::read_watermark(&r.main, "advisor"),
        None
    );

    crate::mailbox_store::write_message(&r.main, &mail("late-old", "operator", 50, true)).unwrap();
    let after = view_from(&r.main, &r.store, &audience);
    assert_eq!(ids(&after.unread()), vec!["late-old"]);
    let keys: Vec<String> = audience.keys().map(str::to_string).collect();
    let notice = crate::mailbox_cmd::notice_text(&after, &keys, 10);
    assert!(notice.contains("1 unread"), "{notice}");
    assert_eq!(
        crate::read_urgent_unread_count_for(&r.main, &audience, &explicit_limits()),
        Some(1)
    );
}

/// F5: `aida mailbox latency --json` rows read the same view: unread and
/// oldest age before a read, the read latency from the receipt after, a
/// partial view flagged on every row, and another inbox an inspection.
#[test]
fn story1843_latency_rows_share_the_view() {
    let r = mail_repo();
    let audience = operator();
    crate::mailbox_store::write_message(&r.sib, &mail("sib-only", "operator", 1_000, false))
        .unwrap();
    let now = 5_000;
    let (rows, note) =
        crate::mailbox_cmd::latency_rows(&r.main, &r.store, &audience, None, now).unwrap();
    assert!(note.is_none());
    let op = rows
        .iter()
        .find(|row| row["recipient"] == "operator")
        .unwrap();
    assert_eq!(op["unread"], 1);
    assert_eq!(op["oldest_unread_age_ms"], 4_000);
    assert_eq!(op["partial"], false);
    assert_eq!(op["inspection"], false);

    let view = view_from(&r.main, &r.store, &audience);
    let shown = crate::mailbox_cmd::select_inbox_rows(view.records(), false, true, 0);
    ack_displayed(&r.main, &view, &shown).unwrap();
    let (rows, _) =
        crate::mailbox_cmd::latency_rows(&r.main, &r.store, &audience, Some("operator"), now)
            .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["unread"], 0);
    assert!(
        rows[0]["max_read_latency_ms"].as_i64().is_some(),
        "{rows:?}"
    );

    let (rows, _) =
        crate::mailbox_cmd::latency_rows(&r.main, &r.store, &audience, Some("stranger"), now)
            .unwrap();
    assert_eq!(rows[0]["inspection"], true);

    std::fs::remove_dir_all(&r.sib).unwrap();
    let (rows, note) =
        crate::mailbox_cmd::latency_rows(&r.main, &r.store, &audience, None, now).unwrap();
    assert!(note.is_some_and(|n| n.contains("partial")));
    assert!(rows.iter().all(|row| row["partial"] == true));
}

fn awaiting_mail(
    root: &Path,
    facts: impl FnOnce() -> crate::MailIdentityFacts,
) -> crate::awaiting_you::MailChannel {
    let backend_store = root.join("backend-store");
    std::fs::create_dir_all(&backend_store).unwrap();
    let backend = crate::test_env::home_fixture_cached_backend(
        &backend_store,
        &aida_core::db::project_cache_path(&root),
    )
    .unwrap();
    let ctx = crate::UserStatusContext {
        session: None,
        role: None,
        branch: None,
        pr: None,
        queue_head: Vec::new(),
        queue_total: 0,
        agents: Vec::new(),
    };
    crate::collect_awaiting_report_with_mail_facts(
        root,
        &backend,
        &ctx,
        true,
        false,
        crate::status_awaiting::AwaitingView::Report,
        None,
        facts,
    )
    .mail
}

/// F5: the awaiting mail channel counts the same view and says when it is
/// partial instead of reading as caught up.
#[test]
fn story1843_awaiting_mail_channel_shares_the_view() {
    let r = mail_repo();
    crate::mailbox_store::write_message(&r.sib, &mail("sib-only", "operator", 10, false)).unwrap();
    put_canonical(&r.store, &mail("canon-urgent", "operator", 20, true));
    let facts = || unbound_facts("operator", None, None);
    let mail = awaiting_mail(&r.main, facts);
    assert_eq!(mail.unread, 2);
    assert_eq!(mail.urgent, 1);
    assert!(!mail.partial);

    std::fs::remove_dir_all(&r.sib).unwrap();
    let mail = awaiting_mail(&r.main, facts);
    // A missing worktree does not hide independently readable urgent mail.
    // trace:BUG-2449 | ai:codex
    assert_eq!(mail.unread, 1);
    assert_eq!(mail.urgent, 1);
    assert!(mail.partial, "a missing worktree is never caught up");
}

/// F5: a bound child session that inherited its parent's `AIDA_USER` and
/// `AIDA_HANDLE` gets no notice, body, count or receipt of the parent's
/// private mail on any adapter; its own mail is read normally.
#[test]
fn story1843_bound_child_never_sees_inherited_parent_mail() {
    let _env = crate::test_env::AgentSessionIsolation::apply(&[
        ("AIDA_USER", Some("parent-user")),
        (crate::agent_handle::HANDLE_ENV, Some("parent-handle")),
        ("AIDA_SESSION_ROLE", None),
        ("AIDA_AGENT_TYPE", None),
    ]);
    let r = mail_repo();
    for (id, to) in [
        ("to-parent-user", "parent-user"),
        ("to-parent-handle", "parent-handle"),
        ("to-child", "child-seat"),
    ] {
        crate::mailbox_store::write_message(&r.sib, &mail(id, to, 10, true)).unwrap();
    }
    let facts = bound_facts("child-seat", "claude");
    let audience = ResolvedAudience::from_facts(&facts);
    assert_eq!(audience.private_keys(), ["child-seat"]);

    let view = view_from(&r.main, &r.store, &audience);
    let shown: Vec<&str> = view
        .records()
        .iter()
        .map(|rec| rec.message.id.as_str())
        .collect();
    assert_eq!(shown, vec!["to-child"], "no parent body is ever displayed");
    let keys: Vec<String> = audience.keys().map(str::to_string).collect();
    let notice = crate::mailbox_cmd::notice_text(&view, &keys, 10);
    assert!(notice.contains("1 unread"), "{notice}");
    assert!(!notice.contains("parent"), "{notice}");
    assert_eq!(
        crate::read_urgent_unread_count_for(&r.main, &audience, &explicit_limits()),
        Some(1)
    );
    let (rows, _) =
        crate::mailbox_cmd::latency_rows(&r.main, &r.store, &audience, None, 1_000).unwrap();
    assert!(rows
        .iter()
        .all(|row| !row["recipient"].as_str().unwrap().starts_with("parent")));
    let mail = awaiting_mail(&r.main, || facts.clone());
    assert_eq!(mail.unread + mail.shared_unread + mail.role_unread, 1);

    let rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, false, 10);
    ack_displayed(&r.main, &view, &rows).unwrap();
    assert!(crate::mailbox_store::read_receipts(&r.main, "parent-user").is_empty());
    assert!(crate::mailbox_store::read_receipts(&r.main, "parent-handle").is_empty());
    assert!(crate::mailbox_store::read_receipts(&r.main, "child-seat").contains_key("to-child"));
}

/// R2-F1 (advisor ruling, round 3): an inbox read writes receipts only, so
/// every fleet-wide unread reader counts a receipt in any worktree as a
/// read. The operator reads from the sibling; from main the night-shift
/// probe, the maintenance snapshot, the launch section and the read
/// predicate behind `mailbox list`/inspection then all report 0 unread.
#[test]
fn story1843_inbox_read_clears_every_fleet_wide_unread_reader() {
    let r = mail_repo();
    let audience = operator();
    crate::mailbox_store::write_message(&r.main, &mail("main-mail", "operator", 10, true)).unwrap();
    put_canonical(&r.store, &mail("canon-mail", "operator", 20, false));
    let fields: std::collections::BTreeSet<_> =
        [crate::schedule_predicate::Field::MailUnread].into();
    let shift_unread = || {
        crate::mailbox_store::oldest_unread_by_recipient(&r.main, &r.store)
            .unwrap()
            .get("operator")
            .map_or(0, |u| u.count)
    };
    let maintenance_unread =
        || crate::maintenance_schedule::collect_snapshot(&r.main, &fields, None).mail_unread;
    let launch = || crate::agent_launch::render_launch_mailbox_section(&r.main, "operator");
    let inspected_unread = || {
        let evidence = crate::mailbox_store::ReadEvidence::load(&r.main).unwrap();
        ["main-mail", "canon-mail"]
            .iter()
            .filter(|id| !evidence.read_by("operator", &mail(id, "operator", 10, false)))
            .count()
    };
    assert_eq!(shift_unread(), 2);
    assert_eq!(maintenance_unread(), 2);
    assert!(
        !launch().contains("No unread mailbox messages"),
        "{}",
        launch()
    );
    assert_eq!(inspected_unread(), 2);

    let view = view_from(&r.sib, &r.store, &audience);
    let rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, true, 0);
    assert_eq!(rows.len(), 2);
    ack_displayed(&r.sib, &view, &rows).unwrap();
    assert_eq!(
        crate::mailbox_store::read_watermark(&r.sib, "operator"),
        None
    );

    assert_eq!(shift_unread(), 0);
    assert_eq!(maintenance_unread(), 0);
    assert!(
        launch().contains("No unread mailbox messages"),
        "{}",
        launch()
    );
    assert_eq!(inspected_unread(), 0);
    let local = crate::mailbox_store::read_local_messages(&r.main).unwrap();
    let canonical = crate::mailbox_store::read_canonical_messages(&r.store).unwrap();
    let merged = aida_core::mailbox::merge_dedup(&local, &canonical);
    let evidence = crate::mailbox_store::ReadEvidence::load(&r.main).unwrap();
    let summaries = aida_core::mailbox::agent_summaries_read_by(
        &merged,
        &evidence.watermarks,
        ["operator"],
        |agent, m| evidence.read_by(agent, m),
    );
    assert_eq!(summaries[0].unread, 0, "{summaries:?}");
    assert_eq!(summaries[0].total, 2, "{summaries:?}");
    let stranded = aida_core::mailbox::stranded_recipients_read_by(
        &merged,
        |_| false,
        |who, m| evidence.read_by(who, m),
    );
    assert!(stranded.is_empty(), "{stranded:?}");
}

/// R3-F2: an unreadable watermark directory fails closed in the unattended
/// counters: the mail still counts as unread (and the evidence says it is
/// partial), never as zero unread.
#[test]
fn story1843_unreadable_watermarks_fail_closed() {
    let r = mail_repo();
    crate::mailbox_store::write_message(&r.main, &mail("main-mail", "operator", 10, true)).unwrap();
    put_canonical(&r.store, &mail("canon-mail", "operator", 20, false));
    let marks = r.main.join(".aida/mailbox/.read");
    let _ = std::fs::remove_dir_all(&marks);
    std::fs::write(&marks, "not a directory").unwrap();

    assert!(crate::mailbox_store::ReadEvidence::load(&r.main).is_err());
    let evidence = crate::mailbox_store::ReadEvidence::load_fail_closed(&r.main);
    assert!(evidence.partial());
    let fields: std::collections::BTreeSet<_> =
        [crate::schedule_predicate::Field::MailUnread].into();
    assert_eq!(
        crate::maintenance_schedule::collect_snapshot(&r.main, &fields, None).mail_unread,
        2
    );
    let launch = crate::agent_launch::render_launch_mailbox_section(&r.main, "operator");
    assert!(!launch.contains("No unread mailbox messages"), "{launch}");
    assert!(
        launch.contains(crate::mailbox_store::PARTIAL_EVIDENCE_NOTE),
        "{launch}"
    );
}

/// R3-F1: a receipt that cannot be read counts its message unread and makes
/// the fleet-wide evidence a typed partial; a readable receipt elsewhere
/// still counts as a read.
#[test]
fn story1843_unanswerable_receipt_is_partial_not_absent() {
    let r = mail_repo();
    let read = mail("read-mail", "operator", 10, false);
    let unknown = mail("unknown-mail", "operator", 20, false);
    let dir = r.sib.join(".aida/mailbox/.read-receipts/operator");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("read-mail.txt"), "15").unwrap();
    std::fs::write(dir.join("unknown-mail.txt"), "garbage").unwrap();

    let evidence = crate::mailbox_store::ReadEvidence::load(&r.main).unwrap();
    assert!(evidence.read_by("operator", &read));
    assert!(!evidence.partial());
    assert!(!evidence.read_by("operator", &unknown));
    assert!(evidence.partial());
    assert_eq!(
        crate::mailbox_cmd::max_read_latency_ms(&evidence, "operator", &[read, unknown]),
        Some(5),
        "latency reads the same fleet-wide receipts as the unread count"
    );
}

fn inbox_cmd() -> crate::cli::MailboxCommand {
    crate::cli::MailboxCommand::Inbox {
        agent: None,
        all: false,
        archived: false,
        peek: false,
        unread: false,
        recent_read_tail: 5,
        no_limit: false,
    }
}

/// B2c: `aida mailbox inbox` acknowledges, after its output is flushed,
/// exactly what it showed, in the common-Git receipt anchor; the ACK
/// survives the removal of the worktree that held the mail and of every
/// local receipt. A partial view shows the mail but acknowledges nothing.
#[test]
fn story1843_b2c_inbox_acknowledges_after_flush_into_the_anchor() {
    let audience = operator();
    let _env = operator_env();
    let r = mail_repo();
    crate::mailbox_store::write_message(&r.sib, &mail("sib-only", "operator", 10, false)).unwrap();
    put_canonical(&r.store, &mail("canon", "advisor", 20, false));

    run(&r.store, inbox_cmd()).unwrap();
    let after = view_from(&r.main, &r.store, &audience);
    assert!(after.unread().is_empty());
    assert!(after.records().iter().all(|rec| matches!(
        rec.read,
        aida_core::mailbox_logical::ReadEvidence::Acknowledged {
            origin: aida_core::mailbox_logical::AckOrigin::Anchor { legacy: false },
            ..
        }
    )));
    // The local compatibility copy is there too, for older readers.
    assert!(crate::mailbox_store::read_receipts(&r.main, "operator").contains_key("sib-only"));
    std::fs::remove_dir_all(r.main.join(".aida/mailbox/.read-receipts")).unwrap();
    let after = view_from(&r.main, &r.store, &audience);
    assert!(
        after.unread().is_empty(),
        "the anchor outlives local receipts"
    );

    // A new message with one sibling unreadable: shown, not acknowledged.
    crate::mailbox_store::write_message(&r.main, &mail("main-new", "operator", 30, false)).unwrap();
    let late = r.sib.join(".aida/mailbox/broken.json");
    std::fs::write(&late, "{not json").unwrap();
    run(&r.store, inbox_cmd()).unwrap();
    std::fs::remove_file(&late).unwrap();
    let after = view_from(&r.main, &r.store, &audience);
    assert_eq!(ids(&after.unread()), vec!["main-new"]);
}

/// Signoff 60 #4: a commit that fails after the output was flushed exits
/// non-zero with a message that says the mail was shown but not fully
/// recorded, the mail stays unread, and running the read again records it.
/// The failure here is a receipt lock another process holds past the
/// bounded wait.
#[test]
fn story1843_b2c_inbox_commit_failure_exits_non_zero_and_a_retry_records() {
    let audience = operator();
    let _env = operator_env();
    let r = mail_repo();
    // A first read creates the receipt anchor and its lock file.
    crate::mailbox_store::write_message(&r.main, &mail("first", "operator", 10, false)).unwrap();
    run(&r.store, inbox_cmd()).unwrap();
    crate::mailbox_store::write_message(&r.main, &mail("second", "operator", 20, false)).unwrap();

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(r.main.join(".git/aida/mail-lifecycle/receipts.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let err = run(&r.store, inbox_cmd()).unwrap_err();
    fs2::FileExt::unlock(&lock).unwrap();
    let text = format!("{err:#}");
    assert!(
        text.contains("the mail above was shown, but recording it as read did not finish"),
        "{text}"
    );
    assert!(text.contains("run `aida mailbox inbox` again"), "{text}");
    assert_eq!(
        ids(&view_from(&r.main, &r.store, &audience).unread()),
        vec!["second"]
    );

    run(&r.store, inbox_cmd()).unwrap();
    assert!(view_from(&r.main, &r.store, &audience).unread().is_empty());
}

// STORY-1843 D1 / F1: the verified session binding carries the recipient
// UUID its reservation names, and a reader whose live identity does not own
// that UUID never takes queued role mail.
// trace:STORY-1843 | ai:claude
#[test]
fn story1843_d1_queued_role_mail_is_taken_only_by_its_live_owner() {
    let r = mail_repo();
    let uuid = "00000000-0000-4000-8000-0000000000aa";
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_SESSION_ROLE", Some("reviewer")),
        ("AIDA_HANDLE", None),
        ("AIDA_AGENT_NAME", None),
        ("AIDA_HOOK_PAYLOAD", None),
    ]);
    let facts = bound_facts_with_recipient("rev-a", "codex", uuid);
    assert_eq!(facts.own_recipient().map(|u| u.as_str()), Some(uuid));
    let audience = ResolvedAudience::from_facts(&facts);
    assert!(audience.recipient().is_some());

    let sidecar = aida_core::mailbox_delivery::DeliverySidecar::queued("q1", "reviewer", 5);
    crate::mailbox_store::write_message_with_deliveries(
        &r.sib,
        &mail("q1", "reviewer", 5, false),
        Some(&sidecar),
    )
    .unwrap();
    // This test process has no registry row in the repository, so its live
    // identity owns no UUID: the explicit read re-checks and binds nothing.
    let view = read_own_mail_binding(
        &r.main,
        &r.store,
        &audience,
        &explicit_limits(),
        BindWait::Explicit,
    );
    assert!(view.records().is_empty());
    let (taken, _) = snapshot_view(
        &r.main,
        &r.store,
        &audience,
        &Query::Inbox,
        &explicit_limits(),
    );
    assert_eq!(taken.unwrap().1.pending_deliveries.len(), 1, "still queued");
}

pub(crate) const D1_SESSION: &str = "d1-test-thread-0001";

/// Register this test process's own session as a `reviewer` reader in
/// `root`'s registry so its live identity owns a recipient UUID, and return
/// that UUID's audience. Two rows are registered: one keyed to the nearest
/// vendor ancestor (a developer's or reviewer's client), one keyed to this
/// process and the Codex thread id [`d1_env`] exports (CI, with no vendor
/// ancestor). The reservation is then written for whichever row the
/// production session lookup actually selects, read back from disk, so it
/// names that row's id and handle exactly as `SessionBindingFacts::verify`
/// sees them.
// trace:STORY-1843 | ai:claude
pub(crate) fn register_self_as_reviewer(root: &Path) -> ResolvedAudience {
    let me = std::process::id();
    let nearest = ["claude", "codex", "antigravity"]
        .into_iter()
        .filter_map(|vendor| {
            let pid = crate::agent_registry::session_start_agent_pid(me, vendor)?;
            let depth = crate::agent_registry::ancestor_depth(me, pid)?;
            Some((depth, pid, vendor))
        })
        .min_by_key(|(depth, _, _)| *depth);
    let mut rows = vec![(me, "codex", "rev-me")];
    if let Some((_, pid, vendor)) = nearest {
        rows.push((pid, vendor, "rev-host"));
    }
    for (pid, vendor, handle) in rows {
        let mut entry = crate::agent_registry::register_existing_agent(
            root,
            vendor,
            pid,
            "reviewer".into(),
            None,
            root.to_path_buf(),
            Some(handle.into()),
            None,
        )
        .unwrap();
        if pid == me {
            entry.native_session_id = Some(D1_SESSION.into());
            crate::agent_registry::write_entry(root, &entry).unwrap();
        }
    }
    let row = crate::agent_handle::current_session_row_in(root)
        .expect("the session lookup selects one of the registered rows");
    let id = row.file_stem().unwrap().to_str().unwrap().to_string();
    let entry = crate::agent_registry::load_entries(root)
        .into_iter()
        .map(|(_, e)| e)
        .find(|e| e.id == id)
        .expect("the selected row is on disk");
    crate::mailbox_resolver::reserve_test_reader(root, &entry);
    let audience = own_audience_in(root);
    assert!(
        audience.recipient().is_some(),
        "row {id} (handle {:?}) must own its reservation's UUID",
        entry.name
    );
    audience
}

fn d1_env() -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_SESSION_ROLE", Some("reviewer")),
        ("AIDA_HANDLE", None),
        ("AIDA_AGENT_NAME", None),
        ("AIDA_HOOK_PAYLOAD", None),
        ("CODEX_THREAD_ID", Some(D1_SESSION)),
        // The caller's own Claude session must not win the native-session
        // fallback where vendor ancestors are hidden.
        ("CLAUDE_CODE_SESSION_ID", None),
        ("CLAUDE_PID", None),
    ])
}

fn queue_role_mail(root: &Path, id: &str, ts: i64) {
    let sidecar = aida_core::mailbox_delivery::DeliverySidecar::queued(id, "reviewer", ts);
    crate::mailbox_store::write_message_with_deliveries(
        root,
        &mail(id, "reviewer", ts, false),
        Some(&sidecar),
    )
    .unwrap();
}

fn pending(r: &MailRepo, audience: &ResolvedAudience) -> usize {
    let (taken, _) = snapshot_view(
        &r.main,
        &r.store,
        audience,
        &Query::Inbox,
        &explicit_limits(),
    );
    taken.unwrap().1.pending_deliveries.len()
}

// trace:BUG-3049 | ai:codex
#[test]
fn bug_3049_deleted_role_and_seat_mail_never_binds() {
    use crate::mailbox_store::{write_message_marker, write_message_with_deliveries};
    use aida_core::mailbox_delivery::{binding_file_name, DeliverySidecar};

    for to in ["reviewer", "seat:integration"] {
        for replicated in [false, true] {
            let r = mail_repo();
            let _env = d1_env();
            let mut msg = mail("gone", to, 10, false);
            let sidecar = DeliverySidecar::queued(&msg.id, to, msg.timestamp);
            write_message_with_deliveries(&r.sib, &msg, Some(&sidecar)).unwrap();
            if replicated {
                write_message_with_deliveries(&r.main, &msg, Some(&sidecar)).unwrap();
            }
            msg.deleted = true;
            msg.body.clear();
            let sender = if replicated { &r.main } else { &r.sib };
            write_message_marker(sender, &msg).unwrap();
            if replicated {
                let copies = crate::mailbox_store::read_local_messages(&r.sib).unwrap();
                assert_eq!(copies.len(), 1);
                assert!(!copies[0].deleted);
            }

            register_self_as_reviewer(&r.main);
            if to == "seat:integration" {
                for (_, mut entry) in crate::agent_registry::load_entries(&r.main) {
                    entry.seat = Some("integration".into());
                    crate::agent_registry::write_entry(&r.main, &entry).unwrap();
                }
            }
            let audience = own_audience_in(&r.main);
            assert!(audience.keys().any(|key| key == to));
            let status = crate::collect_mail_channel(
                &r.main,
                None,
                &crate::collect_mail_identity_facts_in(Some(&r.main)),
                &passive_limits_with_wide_deadline(),
                None,
            );
            assert_eq!(status.queued, 0, "{to}, replicated={replicated}");
            let wake = crate::mailbox_wake::snapshot(&r.main, &r.store, &audience)
                .unwrap()
                .scan();
            assert_eq!(wake.role_pending, 0);
            assert!(wake.role_ids.is_empty());
            let inbox = read_own_mail_binding(
                &r.main,
                &r.store,
                &audience,
                &explicit_limits(),
                BindWait::Explicit,
            );
            assert!(inbox.records().is_empty());
            assert_eq!(inbox.pending_deliveries(), 0);
            let file = binding_file_name(sidecar.queued_ids().next().unwrap());
            assert!(!r
                .main
                .join(".git/aida/mail-lifecycle/deliveries/bound")
                .join(file)
                .exists());
        }
    }
}

// trace:BUG-3049 | ai:codex
#[test]
fn bug_3049_only_live_and_retracted_mail_wait() {
    use crate::mailbox_store::{write_message_marker, write_message_with_deliveries};
    use aida_core::mailbox_delivery::{binding_file_name, DeliverySidecar};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let r = mail_repo();
    let _env = d1_env();
    let audience = register_self_as_reviewer(&r.main);
    assert_eq!(pending(&r, &audience), 0);
    queue_role_mail(&r.sib, "live", 10);
    queue_role_mail(&r.sib, "gone", 20);
    let mut marker = mail("gone", "reviewer", 20, false);
    marker.deleted = true;
    marker.body.clear();
    write_message_marker(&r.sib, &marker).unwrap();
    assert_eq!(pending(&r, &audience), 1);

    queue_role_mail(&r.sib, "withdrawn", 30);
    let mut marker = mail("withdrawn", "reviewer", 30, false);
    marker.retracted = true;
    marker.body.clear();
    write_message_marker(&r.sib, &marker).unwrap();
    let torn = DeliverySidecar::queued("torn", "reviewer", 40);
    write_message_with_deliveries(&r.sib, &mail("torn", "reviewer", 40, false), Some(&torn))
        .unwrap();
    let bound = r.main.join(".git/aida/mail-lifecycle/deliveries/bound");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&bound)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(bound.join(binding_file_name(torn.queued_ids().next().unwrap())))
        .unwrap();
    let (taken, _) = snapshot_view(
        &r.main,
        &r.store,
        &audience,
        &Query::Inbox,
        &explicit_limits(),
    );
    assert_eq!(taken.unwrap().1.inspection_unknown_ids, ["torn"]);
    let wake = crate::mailbox_wake::snapshot(&r.main, &r.store, &audience)
        .unwrap()
        .scan();
    assert_eq!(wake.role_pending, 2);
    assert!(wake.role_ids.iter().eq(["live", "withdrawn"]));
    let inbox = read_own_mail_binding(
        &r.main,
        &r.store,
        &audience,
        &explicit_limits(),
        BindWait::Explicit,
    );
    assert_eq!(inbox.pending_deliveries(), 0);
    assert_eq!(inbox.records().len(), 2);
    let withdrawn = &inbox.records()[1].message;
    assert!(withdrawn.retracted && withdrawn.body.is_empty());
}

// trace:BUG-3038 | ai:codex
#[test]
fn bug_3038_status_counts_pending_and_notice_takes_it_once() {
    use crate::awaiting_you::AwaitingReport;

    let r = mail_repo();
    let _env = d1_env();
    queue_role_mail(&r.sib, "waiting", 10);
    let audience = register_self_as_reviewer(&r.main);
    let collect = |bind| AwaitingReport {
        mail: crate::collect_mail_channel(
            &r.main,
            None,
            &crate::collect_mail_identity_facts_in(Some(&r.main)),
            &passive_limits_with_wide_deadline(),
            bind,
        ),
        ..Default::default()
    };
    let status = collect(None);
    assert_eq!(status.total(), 1);
    assert_eq!(status.mail.queued, 1);
    assert_eq!(status.mail.role_unread, 0);
    assert_eq!(pending(&r, &audience), 1);
    let compact = status.compact_line().unwrap();
    assert_eq!(
        compact
            .matches("1 mail waits for you — `aida mailbox inbox`")
            .count(),
        1
    );
    assert!(status.mail_preview_lines().is_empty());
    assert!(crate::statusbar_cmd::you_channels(&status).is_empty());

    let notice = collect(Some(BindWait::Notice));
    assert_eq!(pending(&r, &audience), 0);
    assert_eq!(notice.mail.queued, 0);
    assert_eq!(notice.mail.role_unread, 1);
    assert!(!notice.compact_line().unwrap().contains("waits for you"));
    assert_eq!(notice.mail_preview_lines().len(), 1);
    assert!(!notice.render_agent_view().contains("mail_queued"));
    let mut human = Vec::new();
    notice.render(false, &mut human).unwrap();
    assert!(!String::from_utf8(human).unwrap().contains("waits for you"));
}

// F4 happy path through the adapter: an owning reader binds queued role mail
// from an explicit read and from the notice, and the re-taken view shows it
// as delivered to its UUID.
// trace:STORY-1843 | ai:claude
#[test]
fn story1843_d1_owning_reader_takes_queued_mail_on_explicit_read_and_notice() {
    let r = mail_repo();
    let _env = d1_env();
    let audience = register_self_as_reviewer(&r.main);
    let own = audience
        .recipient()
        .cloned()
        .expect("the registered session owns a recipient UUID");

    for (id, wait) in [
        ("q-explicit", BindWait::Explicit),
        ("q-notice", BindWait::Notice),
    ] {
        queue_role_mail(&r.sib, id, 10);
        assert_eq!(pending(&r, &audience), 1, "{id} waits for a reader");
        let limits = match wait {
            BindWait::Explicit => explicit_limits(),
            BindWait::Notice => passive_limits_with_wide_deadline(),
        };
        let view = read_own_mail_binding(&r.main, &r.store, &audience, &limits, wait);
        let record = view
            .records()
            .iter()
            .find(|rec| rec.message.id == id)
            .unwrap_or_else(|| panic!("{id} is shown once taken"));
        assert_eq!(record.delivered_to.as_ref(), Some(&own), "{id}");
        assert_eq!(pending(&r, &audience), 0, "{id} is bound");
    }
}

// F4 refusal path: with the Lifecycle lock held, the notice returns well
// inside its deadline and leaves every queued delivery pending.
// trace:STORY-1843 | ai:claude
#[test]
fn story1843_d1_notice_never_waits_on_a_held_lifecycle_lock() {
    use std::os::unix::fs::DirBuilderExt;
    let r = mail_repo();
    let _env = d1_env();
    let audience = register_self_as_reviewer(&r.main);
    for (i, id) in ["q1", "q2", "q3"].into_iter().enumerate() {
        queue_role_mail(&r.sib, id, 10 + i as i64);
    }
    assert_eq!(pending(&r, &audience), 3);

    let anchor = r.main.join(".git/aida/mail-lifecycle");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&anchor)
        .unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(anchor.join("lifecycle.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();

    let started = std::time::Instant::now();
    let view = read_own_mail_binding(
        &r.main,
        &r.store,
        &audience,
        &passive_limits(),
        BindWait::Notice,
    );
    let took = started.elapsed();
    // The pass itself is capped at 50 ms; the rest is two bounded snapshot
    // reads. One Explicit per-call wait alone would be 2 s.
    assert!(
        took < std::time::Duration::from_secs(1),
        "the notice waited {took:?} on a held lock"
    );
    assert!(view.records().is_empty());
    assert_eq!(pending(&r, &audience), 3, "nothing was bound");
    fs2::FileExt::unlock(&lock).unwrap();
}

/// A worktree deleted from disk while Git still registers it (locked, so
/// `git worktree prune` keeps it) holds the view partial and names the
/// remedy; `aida mailbox retention prune --include-locked` drops it and the
/// view is complete again. A lock is honoured without the flag, and a dry
/// run drops nothing.
// trace:TASK-b6b1278890774ef993d2ebc327862470-118 | ai:claude
#[test]
fn task118_pruning_a_deleted_worktree_completes_the_view() {
    use crate::mail_retention::{prune_removed_sources, removed_sources, PruneOutcome};
    let r = mail_repo();
    let audience = operator();
    git(&r.main, &["worktree", "lock", r.sib.to_str().unwrap()]);
    std::fs::remove_dir_all(&r.sib).unwrap();

    let view = view_from(&r.main, &r.store, &audience);
    assert!(view.is_partial());
    let note = view.partial_note().unwrap();
    assert!(
        note.contains(crate::mail_retention::PRUNE_COMMAND),
        "{note}"
    );

    let sources = removed_sources(&r.main).unwrap();
    assert_eq!(sources.len(), 1, "{sources:?}");
    assert_eq!(sources[0].path, r.sib);
    assert!(sources[0].locked);

    let kept = prune_removed_sources(&r.main, false, false).unwrap();
    assert_eq!(kept[0].1, PruneOutcome::KeptLocked);
    let dry = prune_removed_sources(&r.main, true, true).unwrap();
    assert_eq!(dry[0].1, PruneOutcome::Dropped);
    assert!(view_from(&r.main, &r.store, &audience).is_partial());

    let done = prune_removed_sources(&r.main, true, false).unwrap();
    assert_eq!(done[0].1, PruneOutcome::Dropped);
    assert!(removed_sources(&r.main).unwrap().is_empty());
    let view = view_from(&r.main, &r.store, &audience);
    assert!(!view.is_partial(), "{:?}", view.partial_note());
    assert!(view.partial_note().is_none());
}

/// A registered worktree whose parent directory is gone too may be on
/// unmounted media: it is never offered for pruning.
// trace:TASK-b6b1278890774ef993d2ebc327862470-118 | ai:claude
#[test]
fn task118_a_worktree_on_absent_media_is_never_pruned() {
    let r = mail_repo();
    let media = r.main.parent().unwrap().join("media");
    let tree = media.join("tree");
    std::fs::create_dir_all(&media).unwrap();
    git(
        &r.main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "media",
            tree.to_str().unwrap(),
        ],
    );
    git(&r.main, &["worktree", "lock", tree.to_str().unwrap()]);
    std::fs::remove_dir_all(&media).unwrap();

    assert!(crate::mail_retention::removed_sources(&r.main)
        .unwrap()
        .is_empty());
    let rows = crate::mail_retention::prune_removed_sources(&r.main, true, false).unwrap();
    assert!(rows.is_empty());
    assert!(view_from(&r.main, &r.store, &operator()).is_partial());
}

/// Write `m` raw into `dir` with its `timestamp` replaced by `ts` (`None`
/// drops the key), the shape an unstamping writer leaves on disk.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
fn put_raw_timestamp(dir: &Path, m: &Message, ts: Option<serde_json::Value>) {
    let mut value = serde_json::to_value(m).unwrap();
    let obj = value.as_object_mut().unwrap();
    match ts {
        Some(ts) => obj.insert("timestamp".into(), ts),
        None => obj.remove("timestamp"),
    };
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join(format!("{}.json", m.id)),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
}

/// The default own-audience view (`aida mailbox inbox`, MCP `read_inbox`)
/// reads mail with no time and mail stamped in seconds instead of failing
/// the source or dating it 1970: the unstamped ones carry a real time, the
/// seconds-scale one its own time, and an unstamped message replicated in a
/// local mailbox and the canonical store is one record, not a conflict.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
#[test]
fn bug_032_own_view_dates_unstamped_and_seconds_scale_mail() {
    let r = mail_repo();
    let audience = operator();
    let before = chrono::Utc::now().timestamp_millis() - 60_000;
    let local = crate::mailbox_store::mailbox_dir(&r.main);
    let canonical = crate::mailbox_store::canonical_dir(&r.store);
    put_raw_timestamp(&local, &mail("absent", "operator", 0, false), None);
    put_raw_timestamp(
        &crate::mailbox_store::mailbox_dir(&r.sib),
        &mail("null", "operator", 0, false),
        Some(serde_json::Value::Null),
    );
    put_raw_timestamp(
        &canonical,
        &mail("seconds", "operator", 0, false),
        Some(1_793_050_232.into()),
    );
    let twin = mail("twin", "operator", 0, false);
    put_raw_timestamp(&local, &twin, None);
    put_raw_timestamp(&canonical, &twin, None);

    let view = view_from(&r.main, &r.store, &audience);
    assert_eq!(view.coverage(), &Coverage::Complete);
    assert_eq!(
        ids(&view.unread()),
        vec!["absent", "null", "seconds", "twin"]
    );
    let ts = |id: &str| {
        view.records()
            .iter()
            .find(|rec| rec.message.id == id)
            .unwrap()
            .message
            .timestamp
    };
    for id in ["absent", "null", "twin"] {
        assert!(ts(id) >= before, "{id} is dated by its file, not the epoch");
    }
    assert_eq!(ts("seconds"), 1_793_050_232_000);
    for id in ["absent", "null", "seconds", "twin"] {
        let shown = crate::mailbox_root::format_mail_timestamp(ts(id));
        assert!(!shown.starts_with("1970"), "{id} renders as {shown}");
    }
}

/// Failed receipt evidence must not turn historical mail into new inbox rows.
/// Recovery uses the same receipts, without re-sending or acknowledging mail.
// trace:BUG-2449 | ai:codex
#[test]
fn bug2449_failed_receipts_stay_unknown_until_the_next_read_recovers() {
    use aida_core::mailbox_logical::{receipt_ledger_name, RECEIPT_ANCHOR_PATH};
    let r = mail_repo();
    let audience = operator();
    for n in 0..100 {
        crate::mailbox_store::write_message(
            &r.sib,
            &mail(&format!("old-{n:03}"), "advisor", n + 1, false),
        )
        .unwrap();
    }
    let view = view_from(&r.sib, &r.store, &audience);
    let rows = view.records().iter().collect::<Vec<_>>();
    let plan = plan_ack(&view, &rows).unwrap().unwrap();
    // Write the durable anchor only, so a compatibility mirror cannot mask
    // an anchor failure. Read again from another worktree.
    plan.commit(&audience).unwrap();
    assert!(view_from(&r.main, &r.store, &audience).unread().is_empty());
    crate::mailbox_store::write_message(&r.main, &mail("fresh", "operator", 200, false)).unwrap();

    let ledger = RECEIPT_ANCHOR_PATH
        .iter()
        .fold(r.main.join(".git"), |p, c| p.join(c))
        .join(receipt_ledger_name("advisor"));
    let original = std::fs::read(&ledger).unwrap();
    // Exercise both parse failure and a refused non-regular receipt. Neither
    // may be interpreted as absence of a receipt.
    for refused in [false, true] {
        if refused {
            std::fs::remove_file(&ledger).unwrap();
            std::os::unix::fs::symlink("missing-ledger", &ledger).unwrap();
        } else {
            std::fs::write(&ledger, b"{broken").unwrap();
        }
        let failed = view_from(&r.main, &r.store, &audience);
        assert!(failed.is_partial());
        assert_eq!(ids(&failed.unread()), ["fresh"]);
        let rows = failed.records().iter().collect::<Vec<_>>();
        assert_eq!(
            rows.iter()
                .map(|r| r.message.id.as_str())
                .collect::<Vec<_>>(),
            ["fresh"]
        );
        assert!(matches!(plan_ack(&failed, &rows), Err(AckError::Partial)));
        let keys = audience.keys().map(str::to_string).collect::<Vec<_>>();
        let notice = crate::mailbox_cmd::notice_text(&failed, &keys, 10);
        assert!(notice.contains("partial"), "{notice}");
        assert!(!notice.contains("old-"), "{notice}");
        // An explicit ID read still resolves sibling-only mail, with a
        // partial warning, even though uncertain inbox rows were withheld.
        assert!(addressable_for(&r.main, &r.store, &audience)
            .resolve("old-000")
            .is_ok());
        std::fs::remove_file(&ledger).unwrap();
        std::fs::write(&ledger, &original).unwrap();
    }
    for root in [&r.main, &r.sib] {
        let restored = view_from(root, &r.store, &audience);
        assert!(!restored.is_partial(), "{:?}", restored.partial_note());
        assert_eq!(ids(&restored.unread()), ["fresh"]);
        assert_eq!(restored.records().len(), 101);
    }
    assert_eq!(std::fs::read(&ledger).unwrap(), original);
}

/// A per-ID source receipt failure has the same unknown semantics as an
/// anchor failure; independently readable new mail remains visible.
// trace:BUG-2449 | ai:codex
#[test]
fn bug2449_corrupt_local_receipt_is_not_an_unread_inbox_row() {
    let r = mail_repo();
    let audience = operator();
    crate::mailbox_store::write_message(&r.main, &mail("seen", "advisor", 1, false)).unwrap();
    crate::mailbox_store::write_message(&r.main, &mail("fresh", "advisor", 2, false)).unwrap();
    crate::mailbox_store::record_seen(&r.sib, "advisor", &["seen"]).unwrap();
    let receipt = r.sib.join(".aida/mailbox/.read-receipts/advisor/seen.txt");
    let original = std::fs::read(&receipt).unwrap();
    std::fs::write(&receipt, "broken").unwrap();
    let view = view_from(&r.main, &r.store, &audience);
    assert!(view.is_partial());
    assert_eq!(ids(&view.unread()), ["fresh"]);
    std::fs::write(receipt, original).unwrap();
    let restored = view_from(&r.main, &r.store, &audience);
    assert!(!restored.is_partial());
    assert_eq!(ids(&restored.unread()), ["fresh"]);
}

// trace:BUG-2892 | ai:codex
#[test]
fn bug2892_unchecked_receipt_mail_requires_no_read_evidence_and_known_owner() {
    let r = mail_repo();
    let audience = operator();
    let receipts = r.main.join(".aida/mailbox/.read-receipts/operator");
    std::fs::create_dir_all(&receipts).unwrap();
    for (id, timestamp) in [
        ("archived", 2),
        ("acknowledged", 2),
        ("legacy", 1),
        ("fresh", 2),
    ] {
        let mut message = mail(id, "operator", timestamp, false);
        message.archived = id == "archived";
        crate::mailbox_store::write_message(&r.main, &message).unwrap();
        std::fs::write(receipts.join(format!("{id}.txt")), "bad receipt").unwrap();
    }
    crate::mailbox_store::set_watermark(&r.main, "operator", 1).unwrap();
    crate::mailbox_store::record_seen(&r.sib, "operator", &["acknowledged"]).unwrap();
    crate::mailbox_store::write_message(&r.main, &mail("role", "advisor", 3, false)).unwrap();
    let retained = r
        .main
        .join(".git/aida/mail-lifecycle/retained/k/g/data/.deliveries");
    std::fs::create_dir_all(&retained).unwrap();
    std::fs::write(retained.join("role.json"), "bad delivery").unwrap();

    let (resolved, view) = snapshot_view(
        &r.main,
        &r.store,
        &audience,
        &Query::Inbox,
        &explicit_limits(),
    );
    let (_, snapshot) = resolved.unwrap();
    for id in ["archived", "legacy", "fresh", "role"] {
        assert!(snapshot
            .inspection_unknown_ids
            .iter()
            .any(|unknown| unknown == id));
    }
    assert!(!snapshot.records.iter().any(|r| r.message.id == "role"));
    assert_eq!(ids(&view.unchecked_receipt_mail()), ["fresh"]);
    assert!(view.unread().is_empty());
}

/// An incomplete inventory warns without blanking independently readable
/// private mail, and the partial view still refuses acknowledgement.
// trace:BUG-2449 | ai:codex
#[test]
fn bug2449_inventory_gap_keeps_new_mail_and_partial_warning() {
    let r = mail_repo();
    let audience = operator();
    crate::mailbox_store::write_message(&r.main, &mail("new", "operator", 10, true)).unwrap();
    let mut limits = explicit_limits();
    limits.max_roots = 1;
    let view = read_own_mail(&r.main, &r.store, &audience, &limits);
    assert_eq!(ids(&view.unread()), ["new"]);
    assert!(view.is_partial());
    let keys: Vec<String> = audience.keys().map(str::to_string).collect();
    let notice = crate::mailbox_cmd::notice_text(&view, &keys, 10);
    assert!(notice.contains("1 unread"), "{notice}");
    assert!(notice.contains("partial"), "{notice}");
    assert!(view.partial_note().unwrap().contains("InventoryOverBudget"));
    let displayed: Vec<_> = view.records().iter().collect();
    assert!(plan_ack(&view, &displayed).is_err());
}

// STORY-2745 review F5: mail queued for a seat before its holder launched is
// taken by the per-turn notice read (the one the template-managed Codex
// UserPromptSubmit hook runs via `aida awaiting --notice`), so the holder sees
// it before its next turn. A status read never binds, so it stays hidden there.
// trace:STORY-2745 | ai:claude
#[test]
fn story2745_notice_mail_channel_takes_seat_mail_queued_before_launch() {
    let r = mail_repo();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_SESSION_ROLE", Some("reviewer")),
        ("AIDA_ROTATION_SEAT", Some("integration")),
        ("AIDA_HANDLE", None),
        ("AIDA_AGENT_NAME", None),
        ("AIDA_HOOK_PAYLOAD", None),
        ("CODEX_THREAD_ID", Some(D1_SESSION)),
        ("CLAUDE_CODE_SESSION_ID", None),
        ("CLAUDE_PID", None),
    ]);
    // Queued for the seat while no session held it.
    let sidecar =
        aida_core::mailbox_delivery::DeliverySidecar::queued("q-seat", "seat:integration", 10);
    crate::mailbox_store::write_message_with_deliveries(
        &r.sib,
        &mail("q-seat", "seat:integration", 10, false),
        Some(&sidecar),
    )
    .unwrap();
    // The seat's holder launches afterwards.
    register_self_as_reviewer(&r.main);
    for (_, mut entry) in crate::agent_registry::load_entries(&r.main) {
        entry.seat = Some("integration".into());
        crate::agent_registry::write_entry(&r.main, &entry).unwrap();
    }
    let audience = own_audience_in(&r.main);
    assert!(
        audience.keys().any(|k| k == "seat:integration"),
        "{:?}",
        audience.keys().collect::<Vec<_>>()
    );
    let facts = || crate::collect_mail_identity_facts_in(Some(&r.main));
    let total = |m: &crate::awaiting_you::MailChannel| m.unread + m.shared_unread;

    let status = crate::collect_mail_channel(
        &r.main,
        None,
        &facts(),
        &passive_limits_with_wide_deadline(),
        None,
    );
    assert_eq!(total(&status), 0, "a status read never takes queued mail");
    // trace:BUG-3038 | ai:codex
    assert_eq!(status.queued, 1);
    let report = crate::awaiting_you::AwaitingReport {
        mail: status,
        ..Default::default()
    };
    assert!(report
        .compact_line()
        .unwrap()
        .contains("1 mail waits for you — `aida mailbox inbox`"));
    assert_eq!(pending(&r, &audience), 1);

    let notice = crate::collect_mail_channel(
        &r.main,
        None,
        &facts(),
        &passive_limits_with_wide_deadline(),
        Some(BindWait::Notice),
    );
    assert_eq!(total(&notice), 1, "the notice shows the seat's queued mail");
    assert_eq!(pending(&r, &audience), 0, "and binds it to this holder");

    use crate::mailbox_store as store;
    use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
    let seat = "seat:integration";
    let other = RecipientUuid::parse("00000000-0000-0000-0000-000000000001").unwrap();
    let readers = [audience.recipient().unwrap().clone(), other.clone()];
    let cohort = mail("cohort", seat, 11, false);
    let delivery = DeliverySidecar::cohort("cohort", seat, 11, &readers);
    store::write_message_with_deliveries(&r.sib, &cohort, Some(&delivery)).unwrap();
    store::record_seen(&r.sib, &other.receipt_key(), &["cohort"]).unwrap();
    let view = view_from(&r.main, &r.store, &audience);
    let bind = Some(BindWait::Notice);
    let notice = crate::collect_mail_channel(
        &r.main,
        None,
        &facts(),
        &passive_limits_with_wide_deadline(),
        bind,
    );
    assert_eq!(total(&notice), 2);
    assert!(ids(&view.unread()).contains(&cohort.id));
    let queued = &view.records()[0];
    ack_displayed(&r.main, &view, &[queued]).unwrap();
    let messages = [cohort, queued.message.clone()];
    let (reads, _) = store::seat_reads(&r.sib, &r.store, &messages, &Default::default());
    assert_eq!(reads, ["cohort".into(), "q-seat".into()].into());
    // What `mailbox list` counts: read seat mail is not unread; one
    // message nobody read is. trace:BUG-2986 | ai:claude
    let unread = |mail: &[_]| {
        let (rows, _, _) = crate::mailbox_cmd::list_summaries(&r.sib, &r.store, mail, &[]).unwrap();
        let row = rows.into_iter().find(|s| s.agent == seat);
        row.expect("the seat's row").unread
    };
    assert_eq!(unread(&messages), 0);
    let more = [messages.to_vec(), vec![mail("nobody", seat, 12, false)]].concat();
    assert_eq!(unread(&more), 1);

    // trace:BUG-2986 | ai:codex
    use aida_core::mailbox_logical::{seat_list_reads, MailboxContext};
    let context = |root| MailboxContext::resolve_or_local(root, Some(&r.store)).unwrap();
    let seats = [("cohort", seat)];
    let partial_read = (["cohort".into()].into(), true);
    let mut limits = explicit_limits();
    limits.max_roots = 1;
    let result = seat_list_reads(&context(&r.sib), seats.into(), &limits);
    assert_eq!(result, partial_read, "capped inventory keeps reads");
    let bad = store::mailbox_dir(&r.main).join(".deliveries/bad.json");
    std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
    std::fs::write(&bad, b"invalid").unwrap();
    let result = seat_list_reads(&context(&r.main), seats.into(), &explicit_limits());
    assert_eq!(result, partial_read, "bad folder keeps reads");
    std::fs::remove_file(bad).unwrap();

    // Register empty checkouts without invoking Git for each.
    for n in 0..512 {
        let admin = r.main.join(format!(".git/worktrees/empty-{n}"));
        let root = r.main.join(format!("empty-{n}"));
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        let back = root.join(".git");
        std::fs::write(admin.join("gitdir"), back.as_os_str().as_encoded_bytes()).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }
    let (_, partial) = store::seat_reads(&r.sib, &r.store, &messages, &Default::default());
    assert!(!partial, "mailbox list covers more than 512 checkouts");
}

// trace:BUG-2986 | ai:codex
#[test]
fn bug2986_role_list_reads() {
    use crate::mailbox_store as store;
    use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
    use aida_core::mailbox_logical::{seat_list_reads, MailboxContext};
    let r = mail_repo();
    let role = "advisor";
    let holder = RecipientUuid::parse("00000000-0000-0000-0000-000000000001").unwrap();
    let other = RecipientUuid::parse("00000000-0000-0000-0000-000000000002").unwrap();
    let write = |id: &str, to: &str, reader: &RecipientUuid| {
        let msg = mail(id, to, 10, false);
        let delivery = DeliverySidecar::cohort(id, to, 10, std::slice::from_ref(reader));
        store::write_message_with_deliveries(&r.sib, &msg, Some(&delivery)).unwrap();
        msg
    };
    let held = write("held", role, &holder);
    let outside = write("outside", role, &other);
    let agent = write("agent", "alice", &holder);
    let mut mismatch = DeliverySidecar::cohort("mismatch", role, 10, &[other]);
    mismatch.deliveries[0].recipient_uuid = Some(holder.clone());
    let dir = store::mailbox_dir(&r.sib).join(".deliveries");
    std::fs::write(
        dir.join("mismatch.json"),
        serde_json::to_vec(&mismatch).unwrap(),
    )
    .unwrap();
    store::record_seen(
        &r.main,
        &holder.receipt_key(),
        &["held", "outside", "mismatch", "agent", "z", "mixed"],
    )
    .unwrap();
    store::record_seen(&r.main, role, &["named"]).unwrap();
    let count = |messages: &[Message]| {
        let (rows, partial, _) =
            crate::mailbox_cmd::list_summaries(&r.main, &r.store, messages, &[]).unwrap();
        (rows[0].unread, partial)
    };
    assert_eq!(count(std::slice::from_ref(&held)), (0, false), "holder");
    let evidence = store::ReadEvidence::load(&r.main).unwrap();
    assert_eq!(
        store::unread_by_recipient(&[held], &evidence)[role].count,
        1
    );
    assert_eq!(
        count(&[outside, mail("mismatch", role, 10, false)]),
        (2, false),
        "cohort"
    );
    assert_eq!(
        count(&[mail("old", role, 10, false)]),
        (1, false),
        "old role"
    );
    let seat = "seat:integration";
    assert_eq!(count(&[mail("old", seat, 10, false)]), (1, true));
    assert_eq!(count(&[mail("named", role, 10, false)]), (0, false));
    assert_eq!(count(&[agent]), (1, false));
    assert_eq!(count(&[write("mixed", "Advisor", &holder)]), (0, false));
    let conflict = mail("held", role, 10, false);
    let replica = DeliverySidecar::cohort("held", role, 10, std::slice::from_ref(&holder));
    store::write_message_with_deliveries(&r.main, &conflict, Some(&replica)).unwrap();
    assert_eq!(count(&[conflict]), (1, true));

    let retained = r
        .main
        .join(".git/aida/mail-lifecycle/retained/k/g/data/.deliveries");
    std::fs::create_dir_all(&retained).unwrap();
    let delivery = DeliverySidecar::cohort("z", seat, 10, &[holder]);
    std::fs::write(
        retained.join("z.json"),
        serde_json::to_vec(&delivery).unwrap(),
    )
    .unwrap();
    let ctx = MailboxContext::resolve_or_local(&r.main, Some(&r.store)).unwrap();
    let mut limits = explicit_limits();
    limits.max_retained_probes = 1;
    let candidates = [("a", role), ("b", role), ("z", seat)].into();
    let (reads, _) = seat_list_reads(&ctx, candidates, &limits);
    assert!(reads.contains("z"), "seat first");
}

// trace:BUG-2986 | ai:claude
#[test]
fn bug2986_handle_rows_count_own_receipts() {
    use crate::mailbox_store as store;
    let r = mail_repo();
    let uuid = |n: u32| format!("00000000-0000-0000-0000-{n:012}");
    let handles = crate::agent_handle::handles_dir(&r.main);
    std::fs::create_dir_all(handles.join("retired")).unwrap();
    let record = |path: &str, handle: &str| {
        let body = format!(
            "handle = \"{handle}\"\nrecipient_id = \"{}\"\nprevious_recipients = [\"{}\"]\n\
             agent_type = \"other\"\nreserved_at = \"2026-01-01T00:00:00Z\"\n",
            uuid(2),
            uuid(1)
        );
        std::fs::write(handles.join(path), body).unwrap();
    };
    record("live-01.toml", "live-01");
    record("retired/gone-01.toml", "gone-01");
    let seen = |n: u32, id: &str| {
        store::record_seen(&r.main, &format!("uuid:{}", uuid(n)), &[id]).unwrap()
    };
    seen(1, "earlier");
    seen(2, "current");
    seen(3, "foreign");
    let unread = |to: &str| {
        let messages = ["earlier", "current", "foreign", "none"].map(|id| mail(id, to, 10, false));
        let (rows, partial, _) =
            crate::mailbox_cmd::list_summaries(&r.main, &r.store, &messages, &[]).unwrap();
        (rows[0].unread_ids.clone(), partial)
    };
    let left = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        unread("live-01"),
        (left(&["foreign", "none"]), false),
        "live"
    );
    assert_eq!(
        unread("gone-01"),
        (left(&["foreign", "none"]), false),
        "retired"
    );
    let all = left(&["current", "earlier", "foreign", "none"]);
    assert_eq!(unread("nobody-01"), (all.clone(), false), "no record");
    std::fs::write(handles.join("live-01.toml"), "[").unwrap();
    assert_eq!(unread("live-01"), (all, true), "unreadable record");
}

// trace:STORY-4555 | ai:codex
#[test]
fn story4555_json_counts_and_ids() {
    use crate::mailbox_store as store;
    use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
    let r = mail_repo();
    let holder = RecipientUuid::parse("00000000-0000-0000-0000-000000000001").unwrap();
    let delivery = DeliverySidecar::cohort("held", "advisor", 10, std::slice::from_ref(&holder));
    let held = mail("held", "advisor", 10, true);
    store::write_message_with_deliveries(&r.main, &held, Some(&delivery)).unwrap();
    store::record_seen(&r.main, &holder.receipt_key(), &["held"]).unwrap();
    store::record_seen(&r.main, "alice", &["read"]).unwrap();
    let mut broadcast = mail("all", "ignored", 20, false);
    broadcast.to = aida_core::mailbox::Recipient::Broadcast;
    broadcast.from = "advisor".into();
    let messages = [
        mail("read", "alice", 30, true),
        mail("urgent", "alice", 20, true),
        broadcast,
        mail("unknown", "person:joe", 0, false),
        mail("seat", "seat:integration", 10, false),
        held,
    ];
    let (rows, partial, evidence) =
        crate::mailbox_cmd::list_summaries(&r.main, &r.store, &messages, &[]).unwrap();
    let json = crate::mailbox_cmd::list_json(&rows, partial || evidence.partial());
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["incomplete"], true);
    let recipients = value["recipients"].as_array().unwrap();
    assert_eq!(recipients.len(), rows.len());
    for (row, s) in recipients.iter().zip(&rows) {
        assert_eq!(row["recipient"], s.agent);
        assert_eq!(row["total"], s.total);
        let ids = row["unread_ids"].as_array().unwrap();
        let urgent = row["urgent_ids"].as_array().unwrap();
        assert_eq!(row["unread"], ids.len());
        assert_eq!(row["urgent"], urgent.len());
        assert_eq!(ids.len(), s.unread);
        assert_eq!(urgent.len(), s.urgent_unread);
        assert!(urgent.iter().all(|id| ids.contains(id)));
    }
    let row = |name: &str| recipients.iter().find(|r| r["recipient"] == name).unwrap();
    assert_eq!(row("advisor")["unread"], 0);
    assert_eq!(row("person:joe")["latest"], serde_json::Value::Null);
    let alice = serde_json::json!({
        "recipient":"alice", "total":3, "unread":2, "urgent":1, "latest":30,
        "unread_ids":["all","urgent"], "urgent_ids":["urgent"]
    });
    assert_eq!(row("alice"), &alice);
}

// Role mail without a delivery record costs no lookup per retained copy, so
// the allowance cannot run out and hide it.
// trace:BUG-3032 | ai:claude
#[test]
fn bug_3032_role_mail_without_a_record_is_shown_past_the_probe_limit() {
    use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
    let holder = RecipientUuid::parse("00000000-0000-0000-0000-000000000001").unwrap();
    for count in [0, 2, 1000] {
        let r = mail_repo();
        for g in ["g1", "g2", "g3"] {
            let dir = format!(".git/aida/mail-lifecycle/retained/k/{g}/data/.deliveries");
            let dir = r.main.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let record = DeliverySidecar::cohort(g, "advisor", 10, std::slice::from_ref(&holder));
            let bytes = serde_json::to_vec(&record).unwrap();
            std::fs::write(dir.join(format!("{g}.json")), bytes).unwrap();
        }
        for n in 0..count {
            put_canonical(&r.store, &mail(&format!("m{n}"), "advisor", 10 + n, false));
        }
        // Named in a retained copy and delivered to another reader: stays hidden.
        put_canonical(&r.store, &mail("g1", "advisor", 5, false));
        let mut limits = explicit_limits();
        limits.max_retained_probes = 10;
        let view = read_own_mail(&r.main, &r.store, &operator(), &limits);
        assert_eq!(view.unread().len(), count as usize, "of {count}");
        assert_eq!(view.inbox_partial_note(), None, "of {count}");
    }
}

// Only a complete listing filters the retained probes.
// trace:BUG-2986 | ai:claude
#[test]
fn bug2986_retained_names_bound_the_probes() {
    use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
    use aida_core::mailbox_logical::{seat_list_reads, MailboxContext, ReadLimits};
    let r = mail_repo();
    let holder = RecipientUuid::parse("00000000-0000-0000-0000-000000000001").unwrap();
    let put = |g: &str, id: &str, bytes: Vec<u8>| {
        let dir = format!(".git/aida/mail-lifecycle/retained/k/{g}/data/.deliveries");
        let dir = r.main.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.json")), bytes).unwrap();
    };
    let record = |id: &str, readers: &[RecipientUuid]| {
        serde_json::to_vec(&DeliverySidecar::cohort(id, "advisor", 10, readers)).unwrap()
    };
    put("g1", "bad", b"bad".to_vec());
    put("g1", "two", record("two", std::slice::from_ref(&holder)));
    put("g2", "kept", record("kept", std::slice::from_ref(&holder)));
    put("g3", "two", record("two", &[]));
    crate::mailbox_store::record_seen(&r.main, &holder.receipt_key(), &["kept"]).unwrap();
    let ctx = MailboxContext::resolve_or_local(&r.main, Some(&r.store)).unwrap();
    let old: Vec<String> = (0..40).map(|n| format!("m{n}")).collect();
    let list = |extra: &[(&'static str, &'static str)], limits: &ReadLimits| {
        let mut seats: std::collections::BTreeMap<&str, &str> =
            old.iter().map(|id| (id.as_str(), "advisor")).collect();
        seats.extend(extra.iter().copied());
        seat_list_reads(&ctx, seats, limits)
    };
    let mut limits = crate::mailbox_view::explicit_limits();
    limits.max_retained_probes = 10;
    let kept = (["kept".to_string()].into(), false);
    assert_eq!(list(&[("kept", "advisor")], &limits), kept, "a) and b)");
    let partial =
        |extra: &[(&'static str, &'static str)], limits: &ReadLimits| list(extra, limits).1;
    assert!(partial(&[("new", "seat:integration")], &limits), "e)");
    assert!(partial(&[("bad", "advisor")], &limits), "c) corrupt");
    assert!(partial(&[("two", "advisor")], &limits), "c) contradicting");
    limits.max_retained_entries = Some(4); // the folder `k` and its three generations
    assert!(partial(&[], &limits), "d) names past the entry budget");
    assert_eq!(list(&[("kept", "advisor")], &limits), (kept.0, true));

    // A name ending in `.JSON` does not use up the only probe.
    // trace:BUG-3032 | ai:claude
    let one = mail_repo();
    let dir = ".git/aida/mail-lifecycle/retained/k/g/data/.deliveries";
    let dir = one.main.join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.JSON"), "{}").unwrap();
    std::fs::write(
        dir.join("b.json"),
        record("b", std::slice::from_ref(&holder)),
    )
    .unwrap();
    crate::mailbox_store::record_seen(&one.main, &holder.receipt_key(), &["b"]).unwrap();
    let ctx = MailboxContext::resolve_or_local(&one.main, Some(&one.store)).unwrap();
    let mut limits = crate::mailbox_view::explicit_limits();
    limits.max_retained_probes = 1;
    let seats = [("a", "advisor"), ("b", "advisor")];
    let result = seat_list_reads(&ctx, seats.into(), &limits);
    assert_eq!(result, (["b".to_string()].into(), false));
}

// The template-managed Codex hook runs the mail notice before every turn,
// and that script asks `aida awaiting --notice` (the binding read above).
// trace:STORY-2745 | ai:claude
#[test]
fn story2745_codex_prompt_hook_runs_the_binding_notice() {
    let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../aida-core/templates");
    let hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(templates.join("codex-hooks.json")).unwrap())
            .unwrap();
    let commands: Vec<String> = hooks["hooks"]["UserPromptSubmit"]
        .as_array()
        .expect("a UserPromptSubmit hook")
        .iter()
        .flat_map(|h| h["hooks"].as_array().cloned().unwrap_or_default())
        .filter_map(|h| h["command"].as_str().map(str::to_string))
        .collect();
    assert!(
        commands.iter().any(|c| c.ends_with("aida-mail-notice.sh")),
        "{commands:?}"
    );
    let script = std::fs::read_to_string(templates.join("hooks/aida-mail-notice.sh")).unwrap();
    assert!(
        script.contains("set -- awaiting --notice"),
        "the notice verb changed"
    );
}

// trace:STORY-2767 | ai:codex
#[test]
fn story2767_retired_sender_preserves_seat_delivery_ownership() {
    let r = mail_repo();
    let _env = d1_env();
    let send = |body: &str, queue_for_role| {
        crate::mailbox_cmd::handle_mailbox_command(
            &crate::cli::MailboxCommand::Send {
                to: Some("Seat:Integration".into()),
                broadcast: false,
                body: Some(body.into()),
                subject: None,
                body_file: None,
                stdin: false,
                thread: None,
                in_reply_to: None,
                from: Some("sender".into()),
                urgent: false,
                intent: "fyi".into(),
                relayed_from: None,
                allow_second_person: false,
                queue_for_role,
            },
            &r.sib.join(".aida-store"),
        )
        .unwrap();
    };
    let seat_reader = |root: &Path| {
        register_self_as_reviewer(root);
        for (_, mut entry) in crate::agent_registry::load_entries(root) {
            entry.seat = Some("integration".into());
            crate::agent_registry::write_entry(root, &entry).unwrap();
        }
        own_audience_in(root)
            .narrowed_to("seat:integration")
            .unwrap()
    };
    std::fs::create_dir_all(r.sib.join(".aida/handoff/integration")).unwrap();
    send("for the next holder", true);
    // Session identity reads the main checkout's registry. Give the sending
    // worktree the same routing rows for the duration of the original seat.
    let original = seat_reader(&r.main);
    std::os::unix::fs::symlink(
        crate::agent_registry::agents_dir(&r.main),
        crate::agent_registry::agents_dir(&r.sib),
    )
    .unwrap();
    send("for the original cohort", false);
    send("missing sidecar", false);
    let retained = r
        .main
        .join(".git/aida/mail-lifecycle/retained/sender/1/data/.deliveries");
    std::fs::create_dir_all(&retained).unwrap();
    let sent = crate::mailbox_store::read_local_messages(&r.sib).unwrap();
    assert_eq!(sent.len(), 3);
    let missing_id = sent
        .iter()
        .find(|m| m.body == "missing sidecar")
        .unwrap()
        .id
        .clone();
    for m in sent.clone() {
        put_canonical(&r.store, &m);
        if m.body != "missing sidecar" {
            let file = format!("{}.json", m.id);
            std::fs::copy(
                crate::mailbox_store::mailbox_dir(&r.sib)
                    .join(".deliveries")
                    .join(&file),
                retained.join(file),
            )
            .unwrap();
        }
    }
    git(
        &r.main,
        &["worktree", "remove", "--force", r.sib.to_str().unwrap()],
    );
    let view = view_from(&r.main, &r.store, &original);
    let old = &view.records()[0];
    ack_displayed(&r.main, &view, &[old]).unwrap();
    std::fs::remove_dir_all(crate::agent_registry::agents_dir(&r.main)).unwrap();
    let successor = seat_reader(&r.main);
    assert_ne!(original.recipient(), successor.recipient());
    let bodies = |view: OwnMail| {
        view.records()
            .iter()
            .map(|r| r.message.body.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        bodies(view_from(&r.main, &r.store, &original)),
        ["for the original cohort"]
    );
    use crate::mailbox_store as store;
    let outsider = "uuid:00000000-0000-0000-0000-000000000001";
    store::record_seen(&r.main, outsider, &[&missing_id]).unwrap();
    let (reads, _) = store::seat_reads(&r.main, &r.store, &sent, &Default::default());
    assert_eq!(reads, [old.message.id.clone()].into());
    // trace:TASK-3846 | ai:codex
    let view = view_from(&r.main, &r.store, &successor);
    assert!(view.records().is_empty());
    let note = view.missing_sidecar_note().unwrap();
    assert!(note.contains("1 seat messages hidden or UNVERIFIED"));
    assert!(note.contains(&format!(
        "delivery sidecar missing — aida mailbox read {missing_id}"
    )));
    let path = crate::mailbox_store::canonical_dir(&r.store).join(format!("{missing_id}.json"));
    assert!(note.contains(&format!("{path:?}")));
    assert!(crate::mail_backlog::scan(&r.main)
        .iter()
        .any(|finding| Some(&finding.summary) == view.missing_sidecar_note().as_ref()));
    let bound = read_own_mail_binding(
        &r.main,
        &r.store,
        &successor,
        &explicit_limits(),
        BindWait::Explicit,
    );
    assert_eq!(bodies(bound), ["for the next holder"]);

    for (_, mut entry) in crate::agent_registry::load_entries(&r.main) {
        entry.seat = Some("unrelated".into());
        crate::agent_registry::write_entry(&r.main, &entry).unwrap();
    }
    std::fs::write(retained.join(format!("{missing_id}.json")), b"invalid").unwrap();
    assert!(crate::mail_backlog::scan(&r.main).iter().any(|f| f
        .summary
        .contains("1 seat messages hidden or UNVERIFIED")
        && f.summary
            .contains(&format!("UNVERIFIED — aida mailbox read {missing_id}"))));

    let mut first: Message = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    first.id = "-first-miss".into();
    put_canonical(&r.store, &first);
    let ctx = aida_core::mailbox_logical::MailboxContext::resolve_or_local(&r.main, Some(&r.store))
        .unwrap();
    let mut limits = explicit_limits();
    // The listing rules out the first; the other three need a probe.
    limits.max_retained_probes = 0;
    let (_, issues) = aida_core::mailbox_logical::inspect_seat_sidecars(&ctx, &limits);
    assert_eq!(issues.len(), 4);
    assert_eq!(issues[0].reason, "delivery sidecar missing");
    assert!(issues[1..].iter().all(|issue| issue.reason == "UNEXAMINED"));

    // trace:TASK-3851 | ai:codex
    let registry = crate::agent_registry::agents_dir(&r.main);
    std::fs::remove_dir_all(&registry).unwrap();
    std::fs::write(registry, b"not a directory").unwrap();
    assert!(crate::mailbox_resolver::RecipientDirectory::load(&r.main, &r.store).is_err());
    let findings = crate::mail_backlog::scan(&r.main);
    assert!(findings.iter().any(|f| f
        .summary
        .contains("delivery sidecar missing — aida mailbox read -- -first-miss (source")));
    assert!(findings.iter().any(|f| f.id == "mail-backlog:unknown"));
}

// The canonical copy and the read marks get a fixed mode too. Each umask
// runs in a child of this test binary, told its umask by the marker file in
// its working directory: a umask is process-wide.
// trace:BUG-2921 | ai:claude
#[test]
fn bug_2921_canonical_mail_is_readable_whatever_the_umask() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "bug-2921-umask-child";
    let Ok(umask) = std::fs::read_to_string(CHILD) else {
        for umask in ["000", "077"] {
            let cwd = tempfile::tempdir().unwrap();
            std::fs::write(cwd.path().join(CHILD), umask).unwrap();
            let name =
                "mailbox_view::tests::bug_2921_canonical_mail_is_readable_whatever_the_umask";
            let out = Command::new(crate::test_exec::current_test_runner())
                .args(["--exact", name, "--test-threads=1"])
                .current_dir(cwd.path())
                .output()
                .unwrap();
            let text = format!("umask {umask}: {out:?}");
            assert!(out.status.success(), "{text}");
            assert!(text.contains("1 passed"), "the child ran no test: {text}");
        }
        return;
    };
    let umask = u32::from_str_radix(&umask, 8).unwrap();
    // The repository is there before the sender: a store writer refuses a
    // world-writable `.git`.
    let r = mail_repo();
    // SAFETY: `umask` only swaps this child process's file-creation mask.
    unsafe { libc::umask(umask as libc::mode_t) };
    crate::mailbox_store::write_message(&r.main, &mail("m", "operator", 10, false)).unwrap();
    crate::mailbox_store::digest_local_to_canonical(&r.store, &r.main).unwrap();
    // Only the canonical copy is left to read.
    std::fs::remove_file(r.main.join(".aida/mailbox/m.json")).unwrap();
    let view = view_from(&r.main, &r.store, &operator());
    assert_eq!(view.coverage(), &Coverage::Complete);
    assert_eq!(ids(&view.unread()), ["m"]);
    ack_displayed(&r.main, &view, &view.records().iter().collect::<Vec<_>>()).unwrap();
    crate::mailbox_store::record_seen(&r.main, "operator", &["m"]).unwrap();
    crate::mailbox_store::set_watermark(&r.main, "operator", 10).unwrap();
    let view = view_from(&r.main, &r.store, &operator());
    assert_eq!(view.coverage(), &Coverage::Complete);
    assert!(view.unread().is_empty());

    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let local = r.main.join(".aida/mailbox");
    for (dir, file) in [
        (r.store.join("mailbox"), "m.json"),
        (local.join(".read"), "operator.txt"),
        (local.join(".read"), "operator.seen"),
        (local.join(".read-receipts/operator"), "m.txt"),
    ] {
        assert_eq!(mode(&dir), 0o755 & !umask, "{}", dir.display());
        assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
    }
}

fn chmod(path: &Path, mode: u32) {
    let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
    std::fs::set_permissions(path, mode).unwrap();
}

// trace:BUG-2921 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2921_inbox_names_a_refused_mail_file_and_its_command_corrects_it() {
    use aida_core::mailbox_delivery::{handover_record, write_handover, RecipientUuid};
    let uuid = "00000000-0000-4000-8000-000000000002";
    let handover = format!(".aida/mailbox/.deliveries/handover/q.{uuid}.json");
    let taker = RecipientUuid::parse(uuid).unwrap();
    for (target, mode, command) in [
        (".aida/mailbox/m.json", 0o666, "o-w"),
        (".aida/mailbox/m.json", 0o000, "u+rw"),
        (".aida/mailbox/.deliveries/q.json", 0o666, "o-w"),
        (".aida/mailbox/.deliveries", 0o777, "o-w"),
        (".aida/mailbox/.deliveries", 0o600, "u+rwx"),
        (&handover, 0o666, "o-w"),
        (".aida/mailbox/.read/operator.txt", 0o666, "o-w"),
        (".aida/mailbox/.read-receipts/operator/s.txt", 0o666, "o-w"),
        (".aida/mailbox/.read-receipts/operator", 0o777, "o-w"),
        // A name the shell would split, in the canonical store.
        (".aida-store/mailbox/it's q.json", 0o666, "o-w"),
    ] {
        let r = mail_repo();
        let queued = aida_core::mailbox_delivery::DeliverySidecar::queued("q", "x", 10);
        let (q, m) = (mail("q", "x", 10, false), mail("m", "operator", 10, false));
        crate::mailbox_store::write_message_with_deliveries(&r.main, &q, Some(&queued)).unwrap();
        crate::mailbox_store::write_message(&r.main, &m).unwrap();
        let original = &queued.deliveries[0].delivery_id;
        write_handover(&r.main, &handover_record("q", original, &taker)).unwrap();
        // `s` is read, so `m` stays unread when its marks can be read again.
        crate::mailbox_store::write_message(&r.main, &mail("s", "operator", 5, false)).unwrap();
        crate::mailbox_store::record_seen(&r.main, "operator", &["s"]).unwrap();
        crate::mailbox_store::set_watermark(&r.main, "operator", 5).unwrap();
        put_canonical(&r.store, &q);
        let canonical = r.store.join("mailbox");
        std::fs::rename(canonical.join("q.json"), canonical.join("it's q.json")).unwrap();
        let path = r.main.join(target);
        chmod(&path, mode);

        let view = view_from(&r.main, &r.store, &operator());
        let rows: Vec<_> = view.records().iter().collect();
        assert!(view.is_partial());
        assert!(rows.is_empty() || matches!(plan_ack(&view, &rows), Err(AckError::Partial)));
        let note = view.inbox_partial_note().unwrap();
        let shown = path.to_str().unwrap().escape_debug().to_string();
        assert!(note.contains(&format!("\n  {shown} (")), "{target}: {note}");
        assert!(!view.partial_note().unwrap().contains("chmod"));
        let (_, printed) = note.split_once("run: ").expect(&note);
        let command = format!("chmod {command} -- '/");
        assert!(printed.starts_with(&command), "{note}");
        let out = Command::new("sh").args(["-c", printed]).output().unwrap();
        assert!(out.status.success(), "{printed}: {out:?}");

        let view = view_from(&r.main, &r.store, &operator());
        assert_eq!(view.coverage(), &Coverage::Complete);
        assert_eq!(ids(&view.unread()), ["m"]);
        ack_displayed(&r.main, &view, &view.records().iter().collect::<Vec<_>>()).unwrap();
    }
}

// trace:BUG-2921 | ai:claude
#[test]
fn bug_2921_inbox_bounds_the_refused_files_and_skips_links() {
    let r = mail_repo();
    let mailbox = r.main.join(".aida/mailbox");
    std::fs::create_dir_all(&mailbox).unwrap();
    let outside = r.main.join("outside.json");
    let files: Vec<_> = (0..5).map(|n| mailbox.join(format!("{n}.json"))).collect();
    for path in files.iter().chain([&outside]) {
        std::fs::write(path, "{}").unwrap();
        chmod(path, 0o666);
    }
    let view = view_from(&r.main, &r.store, &operator());
    std::os::unix::fs::symlink(&outside, mailbox.join("link.json")).unwrap();
    let note = view.inbox_partial_note().unwrap();
    assert_eq!(note.matches("chmod o-w").count(), 3, "{note}");
    assert!(note.ends_with("\n  and 2 more"), "{note}");
    let expired = ReadLimits::with_deadline(Instant::now());
    let note = view.inbox_note_within(&expired).unwrap();
    assert!(note.lines().nth(1).unwrap().contains("stopped early"));
    files.iter().for_each(|path| chmod(path, 0o600));
    let note = view.inbox_partial_note().unwrap();
    assert_eq!(note.lines().count(), 1, "{note}");
}

// trace:BUG-2921 | ai:claude
#[test]
fn bug_2921_refused_line_warns_of_another_owner_and_prints_no_unsafe_command() {
    let line = |name: &[u8], refusal| {
        refused_line(&RefusedEntry {
            root: "/r".into(),
            path: <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name).into(),
            directory: false,
            refusal,
        })
    };
    assert_eq!(
        line(b"m.json", Refusal::OtherOwner { uid: 7, own: 8 }),
        "/r/m.json (owned by another user, uid 7: look at it before you trust it); \
         only then run: sudo chown 8 -- '/r/m.json'"
    );
    for name in [&b"a\nb"[..], "a\u{202e}b".as_bytes(), b"a\xff"] {
        let text = line(name, Refusal::WorldWritable);
        assert!(text.ends_with(" (world-writable)"), "{text}");
        assert!(!text.contains(['\n', '\u{202e}']), "{text}");
    }
}

// trace:BUG-3032 | ai:codex
pub(crate) fn bug_3032_exhausted(r: &MailRepo) -> OwnMail {
    let retained = r.main.join(".git/aida/mail-lifecycle/retained/k");
    std::fs::create_dir_all(retained).unwrap();
    let mut limits = explicit_limits();
    limits.max_retained_entries = Some(0);
    limits.max_retained_probes = 0;
    read_own_mail(&r.main, &r.store, &operator(), &limits)
}

#[test]
fn bug_3032_three_copies() {
    let r = mail_repo();
    let msg = mail("triple", "advisor", 10, false);
    put_canonical(&r.store, &msg);
    for root in [&r.main, &r.sib] {
        crate::mailbox_store::write_message(root, &msg).unwrap();
    }
    let view = bug_3032_exhausted(&r);
    let note = view.partial_note().unwrap();
    assert!(
        note.contains("1 mail(s) to your role could not be checked"),
        "{note}"
    );
    assert_eq!(
        view.inbox_partial_note().unwrap().matches("triple").count(),
        1
    );
}

#[test]
fn bug_3032_seat_warning() {
    let r = mail_repo();
    put_canonical(&r.store, &mail("seated", "seat:advisor", 10, false));
    let view = bug_3032_exhausted(&r);
    let warning = view.missing_sidecar_note().unwrap();
    assert!(
        warning.contains("UNEXAMINED") && warning.contains("seated"),
        "{warning}"
    );
    let note = view.inbox_partial_note().unwrap();
    assert!(
        !note.contains("to your role") && !note.contains("seated"),
        "{note}"
    );
}

#[test]
fn bug_3032_no_record_or_ack() {
    fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut files = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(tree(&path));
                files.insert(path, vec![]);
            } else {
                files.insert(path.clone(), std::fs::read(path).unwrap());
            }
        }
        files
    }
    let r = mail_repo();
    put_canonical(&r.store, &mail("hidden", "advisor", 10, false));
    put_canonical(&r.store, &mail("personal", "operator", 11, false));
    std::fs::create_dir_all(r.main.join(".git/aida/mail-lifecycle/retained/k")).unwrap();
    let before = tree(r._dir.path());
    let view = bug_3032_exhausted(&r);
    let raw = &view.ack_basis.as_ref().unwrap().1;
    assert_eq!(raw.unchecked_role_ids, ["hidden"]);
    assert_eq!(raw.records.len(), 1);
    assert_eq!(view.unread()[0].id, "personal");
    assert!(view.unchecked_receipt_mail().is_empty());
    let rows: Vec<_> = view.records().iter().collect();
    assert!(matches!(plan_ack(&view, &rows), Err(AckError::Partial)));
    assert_eq!(tree(r._dir.path()), before);
}
