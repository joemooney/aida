// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use super::*;
use aida_core::models::Requirement;
use aida_core::{CachedGitBackend, DatabaseBackend, RequirementStatus};
use tempfile::tempdir;

fn empty_user_ctx(role: Option<&str>) -> UserStatusContext {
    UserStatusContext {
        session: None,
        role: role.map(String::from),
        branch: None,
        pr: None,
        queue_head: Vec::new(),
        queue_total: 0,
        agents: Vec::new(),
    }
}

fn open_backend(project_root: &std::path::Path) -> CachedGitBackend {
    // STORY-1843: the mail channel reads the repository's logical view, so
    // the project is a real Git checkout (a non-Git one is a partial view).
    crate::mailbox_view::tests::git(project_root, &["init", "-q", "-b", "main"]);
    let store_root = project_root.join("store");
    let cache_path = aida_core::db::project_cache_path(&project_root);
    std::fs::create_dir_all(&store_root).unwrap();
    crate::test_env::home_fixture_cached_backend(&store_root, &cache_path).unwrap()
}

/// BUG-697 / TASK-1532: hold the process-wide env lock and clear ambient env
/// vars that could affect collect_awaiting_report (operator identity, session
/// role, agent type, session id).
// trace:TASK-1532 | ai:agy
fn awaiting_clean_env() -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_USER", Some("operator-under-test")),
        ("AIDA_SESSION_ROLE", None),
        ("AIDA_AGENT_TYPE", None),
        ("AIDA_SESSION_ID", None),
    ])
}

/// The full awaiting report with an unbound `operator-under-test` reader's
/// mail facts (role from `ctx` only), so the mail split never depends on the
/// session binding of whoever runs the suite.
// trace:TASK-2345 | ai:claude
fn awaiting_report_unbound(
    project_root: &std::path::Path,
    backend: &CachedGitBackend,
    ctx: &UserStatusContext,
) -> awaiting_you::AwaitingReport {
    collect_awaiting_report_with_mail_facts(
        project_root,
        backend,
        ctx,
        true,
        false,
        crate::status_awaiting::AwaitingView::Report,
        None,
        crate::mailbox_view::observed_unbound_facts,
    )
}

// STORY-465 acceptance: with no findings, no escalations, no briefs,
// and `--no-ci` short-circuiting the gh call, the report comes back
// empty so the section stays hidden. The quiet-day signal. trace:STORY-465
#[test]
fn empty_state_produces_hidden_report() {
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    let ctx = empty_user_ctx(Some("implementer"));

    let report = collect_awaiting_report(dir.path(), &backend, &ctx, true);
    assert!(
        report.is_empty(),
        "fresh project must have nothing awaiting"
    );
    assert_eq!(report.total(), 0);
}

// STORY-741: unread mail folds into the awaiting-you report, and the
// `no_ci` path used by the per-turn notice makes NO network call — the
// gh-backed PR channel stays empty. A broadcast from another agent lands
// in every identity's inbox and, with no read-watermark, is unread.
// trace:STORY-741
#[test]
fn awaiting_report_folds_in_unread_mail_without_a_network_call() {
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());

    let msg = aida_core::mailbox::Message {
        subject: None,
        id: "m-awaiting-mail-1".to_string(),
        thread_id: "t1".to_string(),
        from: "other-agent".to_string(),
        to: aida_core::mailbox::Recipient::Broadcast,
        timestamp: 1_000,
        in_reply_to: None,
        body: "please review the drain".to_string(),
        urgent: true,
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
    };
    crate::mailbox_store::write_message(dir.path(), &msg).unwrap();

    let ctx = empty_user_ctx(Some("implementer"));
    // no_ci = true → the gh-backed PR probe is skipped (the network-free
    // path the per-turn notice rides).
    let report = awaiting_report_unbound(dir.path(), &backend, &ctx);

    assert!(
        report.mail.unread >= 1,
        "unread mail must populate the mail channel"
    );
    assert_eq!(report.mail.urgent, 1, "urgent flag must carry through");
    assert!(
        report.mergeable_prs.is_empty(),
        "no_ci must skip the network PR probe"
    );
    // The report is now non-empty on mail alone, so the per-turn line fires.
    let line = report
        .compact_line()
        .expect("a report with unread mail yields a per-turn line");
    assert!(
        line.contains("mail"),
        "compact line must name the mail channel: {line}"
    );
}

// BUG-767: the awaiting mail count is scoped to the OPERATOR's own inbox.
// Mail addressed to the SHARED session-role inbox (agent-to-agent traffic) is
// reported on its own labelled channel — so an operator whose personal inbox is
// empty reads 0, not the role backlog's size.
#[test]
fn role_addressed_mail_does_not_inflate_the_operator_mail_count() {
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());

    for i in 0..3 {
        let msg = aida_core::mailbox::Message {
            subject: None,
            id: format!("m-role-{i}"),
            thread_id: "t1".to_string(),
            from: "claude-product-1".to_string(),
            to: aida_core::mailbox::Recipient::Agent("advisor".to_string()),
            timestamp: 1_000 + i,
            in_reply_to: None,
            body: "handoff".to_string(),
            urgent: false,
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
        };
        crate::mailbox_store::write_message(dir.path(), &msg).unwrap();
    }

    let _env = awaiting_clean_env();
    let ctx = empty_user_ctx(Some("advisor"));
    let report = awaiting_report_unbound(dir.path(), &backend, &ctx);

    assert_eq!(
        report.mail.unread, 0,
        "the operator's own inbox is empty — role mail must not be counted as theirs"
    );
    assert_eq!(
        report.mail.shared_unread, 3,
        "role mail is kept, on its own labelled channel"
    );
    assert_eq!(report.mail.shared_scope.as_deref(), Some("advisor"));
}

// TASK-1245: the event-driven advisor heartbeat constructs an advisor status
// context even when launched from an operator/plain env. The awaiting mail
// surface must therefore honor ctx.role, not only AIDA_SESSION_ROLE, or
// advisor-addressed mail can fail to wake the heartbeat. trace:TASK-1245
#[test]
fn ctx_role_includes_shared_role_mail_when_env_role_is_absent() {
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());

    let msg = aida_core::mailbox::Message {
        subject: None,
        id: "m-advisor-context-role".to_string(),
        thread_id: "t-advisor-context-role".to_string(),
        from: "implementer".to_string(),
        to: aida_core::mailbox::Recipient::Agent("advisor".to_string()),
        timestamp: 1_000,
        in_reply_to: None,
        body: "advisor wake-up".to_string(),
        urgent: false,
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
    };
    crate::mailbox_store::write_message(dir.path(), &msg).unwrap();

    let _env = awaiting_clean_env();
    let ctx = empty_user_ctx(Some("advisor"));
    let report = awaiting_report_unbound(dir.path(), &backend, &ctx);

    assert_eq!(
        report.mail.unread, 0,
        "advisor shared inbox mail must stay out of the operator's own count"
    );
    assert_eq!(
        report.mail.shared_unread, 1,
        "ctx.role=advisor must include advisor-addressed mail even with no env role"
    );
    let line = report
        .compact_line()
        .expect("advisor shared mail must wake the compact awaiting line");
    assert!(
        line.contains("shared mail"),
        "compact line should name the shared mail channel: {line}"
    );
}

/// One unread message addressed to `to`.
// trace:TASK-2345 | ai:claude
fn write_mail_to(project_root: &std::path::Path, id: &str, to: &str) {
    let msg = aida_core::mailbox::Message {
        subject: None,
        id: id.to_string(),
        thread_id: format!("t-{id}"),
        from: "someone-else".to_string(),
        to: aida_core::mailbox::Recipient::Agent(to.to_string()),
        timestamp: 1_000,
        in_reply_to: None,
        body: "hello".to_string(),
        urgent: false,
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
    };
    crate::mailbox_store::write_message(project_root, &msg).unwrap();
}

/// The awaiting report for a session bound to `handle` (vendor `claude`)
/// while the inherited user is `operator-under-test`.
// trace:TASK-2345 | ai:claude
fn awaiting_report_bound(
    project_root: &std::path::Path,
    backend: &CachedGitBackend,
    ctx: &UserStatusContext,
    handle: &str,
) -> awaiting_you::AwaitingReport {
    collect_awaiting_report_with_mail_facts(
        project_root,
        backend,
        ctx,
        true,
        false,
        crate::status_awaiting::AwaitingView::Report,
        None,
        || crate::mailbox_view::bound_facts(handle, "claude"),
    )
}

// A bound session's headline is its own handle; its vendor and role inboxes
// are shared, and the inherited user's inbox is neither. trace:TASK-2345
#[test]
fn bound_session_headline_is_its_handle_and_vendor_is_shared() {
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    write_mail_to(dir.path(), "m-handle", "seat-handle");
    write_mail_to(dir.path(), "m-vendor", "claude");
    write_mail_to(dir.path(), "m-role", "advisor");
    write_mail_to(dir.path(), "m-user", "operator-under-test");

    let _env = awaiting_clean_env();
    let ctx = empty_user_ctx(Some("advisor"));
    let report = awaiting_report_bound(dir.path(), &backend, &ctx, "seat-handle");

    assert_eq!(
        report.mail.unread, 1,
        "only the handle's own mail headlines"
    );
    assert_eq!(report.mail.shared_unread, 2, "vendor + role mail is shared");
    assert_eq!(
        report.mail.shared_scope.as_deref(),
        Some("claude + advisor"),
        "shared scopes hold the vendor and role, never the handle or user"
    );
}

// A binding whose registry name fails the handle spelling rules is not a
// handle: the headline falls back to the user with only the role shared,
// exactly as an unbound reader. trace:TASK-2345
#[test]
fn misspelled_bound_handle_falls_back_to_the_user_headline() {
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    write_mail_to(dir.path(), "m-handle", "Claude_Reviewer");
    write_mail_to(dir.path(), "m-vendor", "claude");
    write_mail_to(dir.path(), "m-role", "advisor");
    write_mail_to(dir.path(), "m-user", "operator-under-test");

    let _env = awaiting_clean_env();
    let ctx = empty_user_ctx(Some("advisor"));
    let report = awaiting_report_bound(dir.path(), &backend, &ctx, "Claude_Reviewer");

    assert_eq!(report.mail.unread, 1, "the user's own mail headlines");
    assert_eq!(
        report.mail.shared_unread, 1,
        "only the role inbox is shared"
    );
    assert_eq!(report.mail.shared_scope.as_deref(), Some("advisor"));
}

// A spec parked in NeedsAttention surfaces as an escalation line —
// the implementer→advisor→human cascade landing in front of the
// operator without them having to grep `aida list --status`.
#[test]
fn needs_attention_spec_surfaces_as_escalation() {
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());

    let mut parked = Requirement::new("punted overnight".into(), String::new());
    parked.spec_id = Some("SPIKE-12".into());
    parked.status = RequirementStatus::NeedsAttention;
    backend.add_requirement(parked).unwrap();

    let ctx = empty_user_ctx(Some("implementer"));
    let report = collect_awaiting_report(dir.path(), &backend, &ctx, true);

    assert!(!report.is_empty());
    assert_eq!(report.escalations.len(), 1);
    assert_eq!(report.escalations[0].spec_id, "SPIKE-12");
    assert_eq!(report.escalations[0].title, "punted overnight");
}

#[test]
fn failure_reason_shelf_surfaces_as_rework_not_escalation() {
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());

    let mut parked = Requirement::new("stale base retry".into(), String::new());
    parked.spec_id = Some("BUG-1023".into());
    parked.status = RequirementStatus::NeedsAttention;
    parked.failure_reason = Some(aida_core::FailureReason {
        phase: "preflight".into(),
        phase_index: 1,
        kind: "stale-base".into(),
        detail: "branch is behind main".into(),
        recovery_hint: Some("rebase and retry".into()),
        shelved_by: Some("codex".into()),
        shelved_at: chrono::Utc::now(),
    });
    backend.add_requirement(parked).unwrap();

    let ctx = empty_user_ctx(Some("implementer"));
    let report = collect_awaiting_report(dir.path(), &backend, &ctx, true);

    assert_eq!(report.escalations.len(), 0);
    assert_eq!(report.shelved_total, 1);
    assert_eq!(report.compact_line().unwrap().contains("1 in rework"), true);
}

// trace:BUG-2477 | ai:codex
#[test]
fn colliding_display_labels_classify_each_escalation_by_uuid() {
    let _env = awaiting_clean_env();
    // Exercise both lookup orders: either colliding record can be shelved.
    for shelved_index in 0..2 {
        let dir = tempdir().unwrap();
        let backend = open_backend(dir.path());
        let mut records = [
            Requirement::new("first escalation".into(), String::new()),
            Requirement::new("second escalation".into(), String::new()),
        ];
        for (index, req) in records.iter_mut().enumerate() {
            req.spec_id = Some(format!("BUG-{}", 24770 + index));
            req.agreed_id = Some("BUG-2477".into());
            req.status = RequirementStatus::NeedsAttention;
            if index == shelved_index {
                req.failure_reason = Some(aida_core::FailureReason {
                    phase: "preflight".into(),
                    phase_index: 1,
                    kind: "stale-base".into(),
                    detail: "branch is behind main".into(),
                    recovery_hint: None,
                    shelved_by: Some("codex".into()),
                    shelved_at: chrono::Utc::now(),
                });
            }
            // Model a collision imported by sync, bypassing allocation guards.
            aida_core::object_store::write_object(&dir.path().join("store/objects"), req).unwrap();
        }
        backend.rebuild_cache().unwrap();
        let summaries = backend
            .list_summaries(&aida_core::ListFilter::default())
            .unwrap();
        assert_eq!(summaries.len(), 2);
        assert!(summaries
            .iter()
            .all(|s| s.agreed_id.as_deref() == Some("BUG-2477")));

        let ctx = empty_user_ctx(Some("implementer"));
        let report = collect_awaiting_report(dir.path(), &backend, &ctx, true);

        assert_eq!(report.shelved_total, 1);
        assert_eq!(report.escalations.len(), 1);
        assert_eq!(report.escalations[0].spec_id, "BUG-2477");
        assert_eq!(
            report.escalations[0].title,
            records[1 - shelved_index].title
        );
    }
}

// Briefs are filed under `.aida/agent-briefs/<agent>/`. The classifier
// narrows to the running agent's directory when `AIDA_AGENT_TYPE` is a
// known value, so we set it explicitly to make detection deterministic
// under any test env. trace:STORY-465 | ai:claude
#[test]
fn unacked_briefs_for_running_agent_surface_in_the_report() {
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    let briefs_dir = dir.path().join(".aida").join("agent-briefs").join("claude");
    std::fs::create_dir_all(&briefs_dir).unwrap();
    std::fs::write(
        briefs_dir.join("STORY-100.md"),
        "---\nspec_id: STORY-100\ngenerated_at: 2026-05-25T00:00:00Z\n---\nbody\n",
    )
    .unwrap();

    // Pin agent detection to `claude` so the classifier narrows to the
    // dir our fixture wrote to, regardless of the test host's env. The guard
    // holds the shared env lock until the end of the test and restores the
    // prior value on drop. trace:BUG-1666 | ai:claude
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_USER", Some("operator-under-test")),
        ("AIDA_SESSION_ROLE", None),
        ("AIDA_AGENT_TYPE", Some("claude")),
        ("AIDA_SESSION_ID", None),
    ]);

    let ctx = empty_user_ctx(Some("implementer"));
    let report = collect_awaiting_report(dir.path(), &backend, &ctx, true);

    assert_eq!(
        report.pending_briefs.len(),
        1,
        "the filed brief surfaces for the running agent"
    );
    assert_eq!(report.pending_briefs[0].spec_id, "STORY-100");
    assert_eq!(report.pending_briefs[0].agent, "claude");
}

// Reviewer-role queue items only surface when the active role IS
// `reviewer` — otherwise the Awaiting-you section would duplicate
// the Queue section directly below it. trace:STORY-465 | ai:claude
#[test]
fn reviewer_queue_items_only_surface_for_reviewer_role() {
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());

    let queue_row = QueueRow {
        spec_id: "PR-42".into(),
        title: "verdict needed".into(),
        status: "Approved".into(),
        for_role: Some("reviewer".into()),
        in_progress: false,
        lease_id: None,
        lease_started_at: None,
    };

    // Implementer role: reviewer-queue items must NOT surface here.
    let mut ctx_impl = empty_user_ctx(Some("implementer"));
    ctx_impl.queue_head = vec![queue_row.clone()];
    let report = collect_awaiting_report(dir.path(), &backend, &ctx_impl, true);
    assert!(
        report.reviewer_queue_items.is_empty(),
        "implementer must not see verdict items"
    );

    // Reviewer role: the same row surfaces as a verdict-needed line.
    let mut ctx_rev = empty_user_ctx(Some("reviewer"));
    ctx_rev.queue_head = vec![queue_row];
    let report = collect_awaiting_report(dir.path(), &backend, &ctx_rev, true);
    assert_eq!(report.reviewer_queue_items.len(), 1);
    assert_eq!(report.reviewer_queue_items[0].spec_id, "PR-42");
}

// TASK-1146: a directive enqueued by the human-audit path (the STORY-768
// enqueue writer onto the local worker-directive file) folds into the
// awaiting-you report — so the request surfaces in the unified inbox the
// advisor polls, not only in the worker directives view. The `no_ci` path
// (the per-turn notice) picks it up too: the channel is a single local
// file read, no network. trace:TASK-1146
#[test]
fn enqueued_worker_directive_surfaces_in_awaiting_report() {
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());

    // Fresh project: no directive file → the channel is empty and silent.
    let ctx = empty_user_ctx(Some("advisor"));
    let report = collect_awaiting_report(dir.path(), &backend, &ctx, true);
    assert_eq!(report.worker_directives.pending, 0);
    assert!(report.worker_directives.next.is_none());

    // Enqueue via the exact writer `aida human audit` uses.
    crate::human_audit::post_directive_line_enqueue(dir.path()).unwrap();

    let report = collect_awaiting_report(dir.path(), &backend, &ctx, true);
    assert_eq!(
        report.worker_directives.pending, 1,
        "the enqueued directive must populate the channel"
    );
    assert_eq!(
        report.worker_directives.next.as_deref(),
        Some(crate::human_audit::directive_line().as_str()),
        "the FIFO-head summary names the enqueued directive"
    );
    assert!(!report.is_empty(), "directives alone make the report fire");

    // The per-turn notice line names the channel (network-free path).
    let line = report
        .compact_line()
        .expect("a report with a pending directive yields a per-turn line");
    assert!(
        line.contains("1 directive"),
        "compact line must name the directives channel: {line}"
    );
}

// STORY-769: the `--notice` command ALWAYS leads with a time+timing line,
// even when nothing awaits (the deliberate silent-when-empty → one-line-
// every-turn contract change). The awaiting-channels half stays empty; the
// time line is unconditional. `format_notice_time_line` is the pure shape,
// and `stamp_turn_clock` always returns a non-empty label — so the emitted
// line is never blank regardless of the awaiting report. trace:STORY-769
#[test]
fn notice_time_line_is_always_emitted_and_well_formed() {
    // The awaiting report is empty (nothing awaits) — the old contract would
    // have printed nothing at all.
    let report = crate::awaiting_you::AwaitingReport::default();
    assert!(report.compact_line().is_none(), "nothing awaits");

    // The time line is emitted regardless, with the exact contract shape.
    let label = "first prompt of this session";
    let line = format_notice_time_line("Tuesday 2026-07-14 20:52 PDT", label);
    assert_eq!(
        line,
        "Current date/time: Tuesday 2026-07-14 20:52 PDT. Timing: first prompt of this session."
    );
    assert!(line.starts_with("Current date/time: "));
    assert!(line.contains(". Timing: "));

    // The label source is never empty for any event/prior combination — so
    // the emitted line can never degrade to a blank "Timing: .".
    let now = chrono::Utc::now();
    assert!(!presence::stamp_turn_clock(None, true, now).is_empty());
    assert!(!presence::stamp_turn_clock(None, false, now).is_empty());
}

/// One unread message with full control over sender, intent, subject and age.
// trace:BUG-B6B1278890774EF993D2EBC327862470-040 | ai:claude
fn write_mail_full(
    project_root: &std::path::Path,
    id: &str,
    from: &str,
    to: &str,
    intent: aida_core::mailbox::Intent,
    subject: &str,
    timestamp: i64,
) {
    let msg = full_mail(id, from, to, intent, subject, timestamp);
    crate::mailbox_store::write_message(project_root, &msg).unwrap();
}

/// The message [`write_mail_full`] writes, for a test that tweaks it first.
// trace:BUG-B6B1278890774EF993D2EBC327862470-040 | ai:claude
fn full_mail(
    id: &str,
    from: &str,
    to: &str,
    intent: aida_core::mailbox::Intent,
    subject: &str,
    timestamp: i64,
) -> aida_core::mailbox::Message {
    aida_core::mailbox::Message {
        subject: Some(subject.to_string()),
        id: id.to_string(),
        thread_id: format!("t-{id}"),
        from: from.to_string(),
        to: aida_core::mailbox::Recipient::Agent(to.to_string()),
        timestamp,
        in_reply_to: None,
        body: "body".to_string(),
        urgent: false,
        intent,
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

/// A bound seat whose own facts carry role `advisor`, so the role is one of
/// its verified audience keys rather than an inspected status-context role.
// trace:BUG-B6B1278890774EF993D2EBC327862470-040 | ai:claude
fn verified_advisor_env() -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_USER", Some("operator-under-test")),
        ("AIDA_SESSION_ROLE", Some("advisor")),
        ("AIDA_AGENT_TYPE", None),
        ("AIDA_SESSION_ID", None),
    ])
}

// BUG-HOME-040 AC5: a role-addressed handoff from another vendor shows by
// sender and subject in the next per-turn notice — not as "N shared mail" —
// while weeks-old automated notices collapse to one line and an unanswered
// request escalates as an awaiting item. The seat's facts carry the role, so
// `advisor` is a VERIFIED audience key (the only path that names role mail).
// trace:BUG-B6B1278890774EF993D2EBC327862470-040 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-040.Test | ai:claude
#[test]
fn role_addressed_cross_vendor_handoff_shows_by_sender_and_subject_in_the_notice() {
    use aida_core::mailbox::Intent;
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    let now = chrono::Utc::now().timestamp();
    write_mail_full(
        dir.path(),
        "m-handoff",
        "codex-implementer-01",
        "advisor",
        Intent::Handoff,
        "PR-3122 needs review routing",
        now - 600,
    );
    write_mail_full(
        dir.path(),
        "m-request",
        "codex-implementer-01",
        "advisor",
        Intent::Request,
        "lease refusal: please re-route",
        now - 2 * 3600,
    );
    for i in 0..5 {
        write_mail_full(
            dir.path(),
            &format!("m-watch-{i}"),
            "review-watch",
            "advisor",
            Intent::Fyi,
            "review-watch: PR ready",
            1_000 + i,
        );
    }

    let _env = verified_advisor_env();
    let ctx = empty_user_ctx(Some("advisor"));
    let report = awaiting_report_bound(dir.path(), &backend, &ctx, "seat-handle");

    assert_eq!(
        report.mail.role.as_deref(),
        Some("advisor"),
        "the verified role key names the role channel"
    );
    assert_eq!(report.mail.shared_unread, 0, "role mail is not shared mail");
    assert_eq!(
        report.mail.role_unread, 2,
        "old automated mail is not new mail"
    );
    assert_eq!(report.mail.stale_automated, 5);
    let line = report.compact_line().expect("role mail wakes the notice");
    assert!(line.contains("2 mail to advisor"), "{line}");
    assert!(!line.contains("shared mail"), "{line}");
    assert!(line.contains("1 overdue request"), "{line}");

    let previews = report.mail_preview_lines();
    assert_eq!(
        previews.len(),
        3,
        "two previews + one stale summary: {previews:?}"
    );
    assert!(
        previews[0].contains("[request] from codex-implementer-01")
            && previews[0].contains("lease refusal: please re-route"),
        "requests lead: {previews:?}"
    );
    assert!(
        previews[1].contains("[handoff] from codex-implementer-01")
            && previews[1].contains("PR-3122 needs review routing")
            && previews[1].contains("m ago ·"),
        "handoff named by sender, age and subject: {previews:?}"
    );
    assert!(
        previews[2].contains("5 unread notices older than 7d from automated senders"),
        "stale automated mail is one line: {previews:?}"
    );

    let mut out = Vec::new();
    report.render(false, &mut out).unwrap();
    let rendered = String::from_utf8(out).unwrap();
    assert!(
        rendered.contains("unanswered [request] from codex-implementer-01"),
        "an overdue request is an awaiting item: {rendered}"
    );
}

// TASK-1245 / STORY-1843 refusal: a role that only the status context names
// (not a verified audience key) is not recipient authority. Its mail is
// COUNTED, never projected — no sender, subject or overdue item reaches the
// notice, the render or the JSON.
// trace:BUG-B6B1278890774EF993D2EBC327862470-040 trace:STORY-1843 | ai:claude
#[test]
fn inspected_only_role_mail_is_counted_but_never_named() {
    use aida_core::mailbox::Intent;
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    let now = chrono::Utc::now().timestamp();
    write_mail_full(
        dir.path(),
        "m-inspected",
        "codex-implementer-01",
        "advisor",
        Intent::Request,
        "secret routing subject",
        now - 2 * 3600,
    );

    let _env = awaiting_clean_env();
    let ctx = empty_user_ctx(Some("advisor"));
    let report = awaiting_report_bound(dir.path(), &backend, &ctx, "seat-handle");

    assert_eq!(report.mail.shared_unread, 1, "the mail is counted");
    assert_eq!(report.mail.shared_scope.as_deref(), Some("advisor"));
    assert_eq!(report.mail.role_unread, 0, "not the seat's direct mail");
    assert!(report.mail.role.is_none());
    assert!(
        report.mail.previews.is_empty(),
        "{:?}",
        report.mail.previews
    );
    assert!(report.mail.overdue_requests.is_empty());

    let mut out = Vec::new();
    report.render(false, &mut out).unwrap();
    let surfaces = [
        report.compact_line().unwrap_or_default(),
        report.mail_preview_lines().join("\n"),
        String::from_utf8(out).unwrap(),
        report.to_json().to_string(),
    ];
    for text in surfaces {
        assert!(
            !text.contains("codex-implementer-01") && !text.contains("secret routing subject"),
            "an inspected role's sender/subject leaked: {text}"
        );
    }
}

// Urgent mail to the seat's verified role is urgent direct mail: it counts in
// `MailChannel.urgent` (and so the whoami urgent fold) and is flagged on the
// role line, not the own-inbox line.
// trace:BUG-B6B1278890774EF993D2EBC327862470-040 | ai:claude
#[test]
fn urgent_role_mail_counts_as_urgent_direct_mail() {
    use aida_core::mailbox::Intent;
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    let now = chrono::Utc::now().timestamp();
    let mut urgent = full_mail(
        "m-urgent",
        "codex-implementer-01",
        "advisor",
        Intent::Handoff,
        "prod is red",
        now - 60,
    );
    urgent.urgent = true;
    crate::mailbox_store::write_message(dir.path(), &urgent).unwrap();

    let _env = verified_advisor_env();
    let ctx = empty_user_ctx(Some("advisor"));
    let report = awaiting_report_bound(dir.path(), &backend, &ctx, "seat-handle");

    assert_eq!(report.mail.role_unread, 1);
    assert_eq!(report.mail.urgent, 1, "role mail is urgent direct mail");
    assert_eq!(report.mail.role_urgent, 1);
    let whoami = crate::whoami_view::MailLine::from(report.mail.clone());
    assert_eq!(whoami.urgent, 1, "whoami folds urgent role mail");
    assert_eq!(whoami.unread, 1);
    let line = report.compact_line().unwrap();
    assert!(line.contains("1 mail to advisor (1 urgent)"), "{line}");
}

// BUG-3025: awaiting no longer searches for unshipped branches. The search
// reports its status even with no default branch to compare against, so
// `None` here means it was not called at all. trace:BUG-3025 | ai:claude
#[test]
fn bug_3025_awaiting_does_not_search_for_unshipped_branches() {
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    let report = collect_awaiting_report(dir.path(), &backend, &empty_user_ctx(None), true);
    assert_eq!(report.unshipped_work_scan, None, "the search did not run");
    let json = report.to_json();
    assert!(
        json["unshipped_work_scan"].is_null(),
        "the JSON says it did not run"
    );
    assert_eq!(json["unshipped_work"], serde_json::json!([]));
    let text = report.render_agent_view();
    assert!(text.contains("unshipped: -\n"), "{text}");
}

// BUG-3021: each section waits until both have started, so run one after the
// other they time out, and a builder that skips `beside` never calls the hook.
// trace:BUG-3021 | ai:claude
#[test]
fn bug_3021_the_unowned_and_orphan_sections_run_side_by_side() {
    use std::sync::{Arc, Condvar, Mutex};
    let _env = awaiting_clean_env();
    let dir = tempdir().unwrap();
    let backend = open_backend(dir.path());
    // (sections started, sections that saw both start in time)
    let met = Arc::new((Mutex::new((0, 0)), Condvar::new()));
    let seen = Arc::clone(&met);
    let hook: crate::status_awaiting::SectionHook = Arc::new(move || {
        let (lock, all) = &*seen;
        let mut started = lock.lock().unwrap();
        started.0 += 1;
        all.notify_all();
        let wait = std::time::Duration::from_secs(10);
        let (mut met, timeout) = all.wait_timeout_while(started, wait, |s| s.0 < 2).unwrap();
        met.1 += usize::from(!timeout.timed_out());
    });
    crate::status_awaiting::SECTION_ENTERED.with(|h| *h.borrow_mut() = Some(hook));

    collect_awaiting_report(dir.path(), &backend, &empty_user_ctx(None), true);

    assert_eq!(
        *met.0.lock().unwrap(),
        (2, 2),
        "the two sections run at once"
    );
}
