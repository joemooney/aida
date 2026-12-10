//! Mailbox content source + send action for the redesign cockpit (STORY-701).
//!
//! EPIC-53 owns the CONTENT layer — what surfaces, how it's classified, what
//! actions it offers — while EPIC-54 (this crate's `redesign` shell) owns the
//! interaction gesture (see `docs/plans/2026-06-26-epic-53-cockpit-seam.md`).
//! This module is that content layer for mail: it projects unread inbox
//! messages into [`TargetItem`] rows (mirroring [`super::store::summary_to_item`]
//! for the Queue scope's own data source) and builds the argv for the "send"
//! action that wraps `aida mailbox send`.
//!
//! Every function below the IO-boundary line is PURE (no filesystem, no env)
//! and unit-tested without a terminal or a real `.aida/mailbox/` directory —
//! the STORY-701 acceptance criterion.
//!
//! trace:STORY-701 | ai:claude

use std::path::{Path, PathBuf};

use aida_core::mailbox::{subject_line, Message};

use super::state::TargetItem;

// ---------------------------------------------------------------------------
// Pure projection: Message -> TargetItem
// ---------------------------------------------------------------------------

/// Project one unread message into a cockpit row. Pure: no I/O, so it's
/// testable straight from `Message` fixtures. `id` is the message id (NOT a
/// spec id) and `req_type` is the fixed marker `"Mail"` the Mail scope's
/// row source is the only producer of, so a mail row is never mistaken for a
/// spec row by anything that inspects `req_type`.
// trace:STORY-701 trace:BUG-1462 | ai:codex
pub fn mail_item(m: &Message) -> TargetItem {
    let title = subject_line(m, 60);
    TargetItem {
        id: m.id.clone(),
        title: if title.is_empty() {
            "(empty message)".to_string()
        } else {
            title
        },
        req_type: "Mail".to_string(),
        status: mail_status(m),
        priority: if m.urgent {
            "urgent".to_string()
        } else {
            String::new()
        },
        body: m.body.clone(),
        has_test_plan: false,
        routed_role: None,
        tags: Vec::new(),
    }
}

/// Project a slice of unread messages into cockpit rows. Pure.
// trace:STORY-701 | ai:claude
pub fn mail_items(unread: &[&Message]) -> Vec<TargetItem> {
    unread.iter().map(|m| mail_item(m)).collect()
}

/// The row's status column: sender, plus an urgent/actionable-intent flag —
/// the same signal `aida mailbox inbox` surfaces on its message lines.
// trace:STORY-701 | ai:claude
fn mail_status(m: &Message) -> String {
    let mut flags: Vec<String> = Vec::new();
    // trace:BUG-1534 | ai:claude — a relayed claim names its original seat
    // ("from X · originally Y"); kept after the sender so `mail_sender`
    // still resolves the reply target to the relaying seat.
    if let Some(orig) = m.relayed_from.as_deref().filter(|r| !r.trim().is_empty()) {
        flags.push(format!("originally {orig}"));
    }
    if m.urgent {
        flags.push("urgent".to_string());
    }
    if m.intent.is_actionable() {
        flags.push(m.intent.as_str().to_string());
    }
    if flags.is_empty() {
        format!("from {}", m.from)
    } else {
        format!("from {} · {}", m.from, flags.join(", "))
    }
}

/// The sender of a mail row, resolved from the `TargetItem`'s `status`
/// column ("from <sender>[ · flags]") — the reply target for [`Verb::Reply`].
/// Kept as a small pure parser (rather than a dedicated `TargetItem` field)
/// so the Mail scope's reply gesture doesn't need its own struct field on the
/// otherwise spec-shaped `TargetItem`. `None` if the row wasn't produced by
/// [`mail_item`] (defensive; the Mail scope is the only caller).
// trace:STORY-701 | ai:claude
pub fn mail_sender(item: &TargetItem) -> Option<&str> {
    item.status
        .strip_prefix("from ")
        .map(|rest| rest.split(" · ").next().unwrap_or(rest))
}

// ---------------------------------------------------------------------------
// The "send" ACTION (STORY-701): pure argv builder wrapping `aida mailbox send`.
// ---------------------------------------------------------------------------

/// Build the argv for `aida mailbox send`, returning the exact argument list
/// (NOT a shell string) so a caller spawns it directly via
/// `Command::new(exe).args(...)` without threading an arbitrary message body
/// through shell quoting. Pure: no I/O, fully unit-testable — the send
/// action's registerable half of the seam.
// trace:STORY-701 | ai:claude
pub fn send_mail_argv(
    to: &str,
    body: &str,
    in_reply_to: Option<&str>,
    urgent: bool,
) -> Vec<String> {
    let mut argv = vec![
        "mailbox".to_string(),
        "send".to_string(),
        "--to".to_string(),
        to.to_string(),
    ];
    if let Some(id) = in_reply_to {
        argv.push("--in-reply-to".to_string());
        argv.push(id.to_string());
    }
    if urgent {
        argv.push("--urgent".to_string());
    }
    argv.push(body.to_string());
    argv
}

// ---------------------------------------------------------------------------
// IO boundary: reading the logical mailbox view (STORY-1843) + resolving
// the project root. Not unit-tested against a terminal — these are thin,
// best-effort wrappers around aida_core::mailbox_logical + std::fs.
// ---------------------------------------------------------------------------

/// Resolve the AIDA project root from `cwd`.
///
/// TASK-1141: this MUST agree with the CLI's `aida mailbox send` (the reply
/// action shells out to it), or the cockpit can read the inbox from one root
/// while replies land in another's `.aida/mailbox/`. So this routes through
/// the exact same canonical resolver as the CLI —
/// `aida_core::store_locate::resolve_project_root_from`, which finds the
/// attached distributed store (honoring `AIDA_STORE`, and BUG-331's
/// main-worktree fallback for a linked/nested git worktree whose own
/// `.aida-store/` isn't attached) and takes its parent. Only when that
/// yields nothing (not a distributed AIDA project here — legacy/no store)
/// do we fall back to the old best-effort `.git`/`.aida/config.toml`
/// walk-up, matching [`fetch_mail_items`]'s own "any failure yields an
/// empty Vec" grace.
// trace:STORY-701 trace:TASK-1141 | ai:claude
fn resolve_project_root(cwd: &Path) -> PathBuf {
    if let Some(root) = aida_core::store_locate::resolve_project_root_from(cwd) {
        return root;
    }
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        // BUG-1598: never adopt a temp root itself as the project root —
        // see `aida_core::store_locate` for the shared rationale.
        // trace:BUG-1598 | ai:claude
        if aida_core::store_locate::is_system_temp_dir(d) {
            break;
        }
        if d.join(".git").exists() || d.join(".aida").join("config.toml").is_file() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }
    cwd.to_path_buf()
}

/// Read this operator's unread mail and project it into cockpit rows — the
/// Mail scope's item set. STORY-1843: the same logical view the CLI inbox
/// reads (every worktree of this repository plus the canonical store),
/// filtered to the audience the core identity policy grants. The session is
/// found by core's verified lookup, so a cockpit started from an agent
/// session's shell reads as that session and never takes the inherited
/// `AIDA_USER`/`AIDA_HANDLE` as its own private inbox. Read-only: never
/// marks mail seen (mirrors `aida mailbox inbox --peek`); only mail with no
/// read evidence is a row. A partial view adds one row saying so instead of
/// looking caught up.
// trace:STORY-701 trace:STORY-1843 | ai:claude
pub fn fetch_mail_items() -> Vec<TargetItem> {
    let Ok(cwd) = std::env::current_dir() else {
        return Vec::new();
    };
    mail_items_for(&resolve_project_root(&cwd))
}

/// [`fetch_mail_items`] for an explicit project root.
// trace:STORY-1843 | ai:claude
pub fn mail_items_for(project_root: &Path) -> Vec<TargetItem> {
    use aida_core::mailbox_identity::{
        IdentityEnv, MailIdentityFacts, PeopleCatalogView, SessionBinding,
    };
    use aida_core::mailbox_logical::{
        logical_snapshot, MailboxContext, Query, ReadEvidence, ReadLimits, ResolvedAudience,
    };
    let env = IdentityEnv::observed();
    let binding = SessionBinding::lookup(
        &aida_core::mailbox_identity::registry_dir_for(project_root),
        &env,
    );
    let catalog = match &binding {
        SessionBinding::Unbound => PeopleCatalogView::default(),
        _ => PeopleCatalogView::load(&project_root.join(".aida-store")),
    };
    let facts = MailIdentityFacts::observed(binding, &catalog, env);
    let audience = ResolvedAudience::from_facts(&facts);
    let store = project_root.join(".aida-store");
    let store = std::fs::symlink_metadata(&store).is_ok().then_some(store);
    let Ok(ctx) = MailboxContext::resolve_or_local(project_root, store.as_deref()) else {
        return vec![partial_row()];
    };
    let limits = ReadLimits::with_deadline(
        std::time::Instant::now() + std::time::Duration::from_millis(500),
    );
    let snapshot = logical_snapshot(&ctx, &audience, &Query::Inbox, &limits);
    let unread: Vec<&Message> = snapshot
        .records
        .iter()
        .filter(|r| !r.message.archived && r.read == ReadEvidence::Unread)
        .map(|r| &r.message)
        .collect();
    let mut rows = mail_items(&unread);
    if !snapshot.complete() {
        rows.push(partial_row());
    }
    rows
}

/// The row a partial mail view adds. It has no sender, so no reply gesture
/// applies to it.
// trace:STORY-1843 | ai:claude
fn partial_row() -> TargetItem {
    TargetItem {
        id: "mail-view-partial".to_string(),
        title: "Mail view partial — some mail may be missing".to_string(),
        req_type: "Mail".to_string(),
        status: "partial view · run `aida mailbox inbox`".to_string(),
        priority: String::new(),
        body: String::new(),
        has_test_plan: false,
        routed_role: None,
        tags: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aida_core::mailbox::{Intent, Recipient};

    fn mail_msg(id: &str, from: &str, body: &str, urgent: bool, ts: i64) -> Message {
        Message {
            id: id.to_string(),
            thread_id: id.to_string(),
            from: from.to_string(),
            to: Recipient::Agent("you".to_string()),
            timestamp: ts,
            in_reply_to: None,
            body: body.to_string(),
            subject: None,
            urgent,
            intent: Intent::Fyi,
            retracted: false,
            deleted: false,
            archived: false,
            from_source: aida_core::mailbox::SenderSource::Legacy,
            from_role: None,
            from_seat: None,
            from_session: None,
            from_vendor: None,
            relayed_from: None,
        }
    }

    #[test]
    fn mail_items_projects_unread_messages() {
        let m1 = mail_msg("m1", "codex", "PR ready for review\nsecond line", false, 10);
        let m2 = mail_msg("m2", "agy", "quick heads up", true, 20);
        let unread: Vec<&Message> = vec![&m1, &m2];
        let rows = mail_items(&unread);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "m1");
        assert_eq!(rows[0].title, "PR ready for review");
        assert_eq!(rows[0].req_type, "Mail");
        assert_eq!(rows[0].status, "from codex");
        assert_eq!(rows[0].priority, "");
        assert_eq!(rows[1].status, "from agy · urgent");
        assert_eq!(rows[1].priority, "urgent");
    }

    #[test]
    fn mail_item_prefers_explicit_nonblank_subject() {
        let mut m = mail_msg("m1", "codex", "body fallback", false, 10);
        m.subject = Some("  Review requested  ".to_string());
        assert_eq!(mail_item(&m).title, "Review requested");

        m.subject = Some("   ".to_string());
        assert_eq!(mail_item(&m).title, "body fallback");
    }

    #[test]
    fn mail_items_flags_actionable_intent() {
        let mut m = mail_msg("m1", "codex", "please review", false, 10);
        m.intent = Intent::Request;
        let unread = vec![&m];
        let rows = mail_items(&unread);
        assert_eq!(rows[0].status, "from codex · request");
    }

    #[test]
    fn mail_items_urgent_and_actionable_both_flag() {
        let mut m = mail_msg("m1", "codex", "drop everything", true, 10);
        m.intent = Intent::Handoff;
        let unread = vec![&m];
        let rows = mail_items(&unread);
        assert_eq!(rows[0].status, "from codex · urgent, handoff");
    }

    #[test]
    fn mail_items_truncates_long_subject_and_handles_empty_body() {
        let long_body = "x".repeat(80);
        let m1 = mail_msg("m1", "codex", &long_body, false, 10);
        let m2 = mail_msg("m2", "codex", "   \n  ", false, 20); // whitespace-only body
        let unread = vec![&m1, &m2];
        let rows = mail_items(&unread);
        assert!(rows[0].title.ends_with('…'));
        assert_eq!(rows[0].title.chars().count(), 61); // 60 chars + ellipsis
        assert_eq!(rows[1].title, "(empty message)");
    }

    #[test]
    fn mail_items_empty_input_is_empty() {
        assert!(mail_items(&[]).is_empty());
    }

    #[test]
    fn relayed_mail_names_the_original_seat_and_replies_to_the_relayer() {
        // trace:BUG-1534 | ai:claude
        let mut m = mail_msg("m1", "claude-product-1", "tally is right", false, 10);
        m.relayed_from = Some("claude-reviewer-1".to_string());
        let unread: Vec<&Message> = vec![&m];
        let rows = mail_items(&unread);
        assert_eq!(
            rows[0].status,
            "from claude-product-1 · originally claude-reviewer-1"
        );
        assert_eq!(mail_sender(&rows[0]), Some("claude-product-1"));
    }

    #[test]
    fn mail_sender_parses_the_status_column() {
        let m = mail_msg("m1", "codex", "hi", false, 10);
        let row = mail_item(&m);
        assert_eq!(mail_sender(&row), Some("codex"));
    }

    #[test]
    fn mail_sender_parses_past_trailing_flags() {
        let mut m = mail_msg("m1", "codex", "hi", true, 10);
        m.intent = Intent::Request;
        let row = mail_item(&m);
        assert_eq!(row.status, "from codex · urgent, request");
        assert_eq!(mail_sender(&row), Some("codex"));
    }

    #[test]
    fn mail_sender_none_for_a_non_mail_row() {
        let row = TargetItem {
            id: "TASK-1".to_string(),
            title: "not mail".to_string(),
            req_type: "Task".to_string(),
            status: "Draft".to_string(),
            priority: String::new(),
            body: String::new(),
            has_test_plan: false,
            routed_role: None,
            tags: Vec::new(),
        };
        assert_eq!(mail_sender(&row), None);
    }

    #[test]
    fn send_mail_argv_builds_minimal_command() {
        let argv = send_mail_argv("codex", "hello there", None, false);
        assert_eq!(
            argv,
            vec!["mailbox", "send", "--to", "codex", "hello there"]
        );
    }

    #[test]
    fn send_mail_argv_includes_reply_and_urgent_flags() {
        let argv = send_mail_argv("codex", "on it", Some("m1"), true);
        assert_eq!(
            argv,
            vec![
                "mailbox",
                "send",
                "--to",
                "codex",
                "--in-reply-to",
                "m1",
                "--urgent",
                "on it",
            ]
        );
    }

    #[test]
    fn resolve_project_root_finds_nearest_git_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(resolve_project_root(&nested), root);
    }

    #[test]
    fn resolve_project_root_finds_aida_config_when_no_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        std::fs::write(root.join(".aida").join("config.toml"), "").unwrap();
        let nested = root.join("x");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(resolve_project_root(&nested), root);
    }

    // TASK-1141: the divergent case. Before this fix, `resolve_project_root`
    // walked up from cwd for the nearest `.git` (file OR dir) — and a
    // LINKED git worktree (e.g. under `.claude/worktrees/<name>`, as this
    // very repo uses) has its OWN `.git` file, so the old walk stopped
    // there and returned the linked worktree's root. Meanwhile the CLI's
    // `aida mailbox send` (which the reply action shells out to) resolves
    // the project root via the orphan-store worktree's parent — and since
    // `.aida-store/` is only attached in the MAIN worktree, that resolves
    // to the MAIN worktree's root instead. Read (TUI) and send (CLI) would
    // silently disagree.
    //
    // This test proves the fix: `resolve_project_root` on a linked worktree
    // now returns the SAME root the CLI's canonical resolver
    // (`aida_core::store_locate`) does — the MAIN worktree, not the linked
    // one — by routing through that shared resolver instead of the old
    // ad-hoc walk.
    // trace:TASK-1141 | ai:claude
    #[test]
    fn resolve_project_root_agrees_with_cli_in_nested_worktree() {
        fn git(repo: &std::path::Path, args: &[&str]) {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .output()
                .expect("git on PATH");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let tmp = tempfile::tempdir().unwrap();
        let main_root = tmp.path().join("main");
        std::fs::create_dir_all(&main_root).unwrap();
        git(&main_root, &["init", "-q", "-b", "main"]);
        git(&main_root, &["config", "user.email", "t@t.t"]);
        git(&main_root, &["config", "user.name", "t"]);
        std::fs::create_dir_all(main_root.join(".aida")).unwrap();
        std::fs::write(
            main_root.join(".aida/config.toml"),
            "[deployment]\nmode = \"distributed\"\nstore_path = \".aida-store\"\n",
        )
        .unwrap();
        git(&main_root, &["add", "."]);
        git(&main_root, &["commit", "-q", "-m", "init"]);
        // The attached orphan-store worktree lives ONLY in the main worktree
        // — exactly the case that used to make the CLI and the TUI disagree.
        std::fs::create_dir_all(main_root.join(".aida-store")).unwrap();

        // A NESTED linked worktree, mirroring this repo's own
        // `.claude/worktrees/<agent>` convention.
        let nested = main_root.join(".claude/worktrees/agent-x");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        git(
            &main_root,
            &["worktree", "add", "--detach", nested.to_str().unwrap()],
        );
        // Sanity: the nested worktree really does have its own `.git` (a
        // file, not a dir) — the thing the OLD walk-up would have stopped
        // at, returning `nested` instead of `main_root`.
        assert!(nested.join(".git").is_file());
        assert!(!nested.join(".aida-store").exists());

        let resolved = resolve_project_root(&nested);
        assert_eq!(
            resolved.canonicalize().unwrap(),
            main_root.canonicalize().unwrap(),
            "TUI mail path must resolve to the MAIN worktree root, matching \
             `aida mailbox send`, not the nested worktree it was invoked from"
        );
    }

    /// STORY-1843: the cockpit reads the logical view. A non-Git project
    /// still shows its own unread mail, plus a row saying the view is
    /// partial instead of looking caught up; read mail is not a row.
    // trace:STORY-1843 | ai:claude
    #[test]
    fn mail_items_for_reads_the_logical_view_and_flags_a_partial_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut unread = mail_msg("m-new", "codex", "please look", false, 20);
        unread.to = Recipient::Broadcast;
        let mut read = mail_msg("m-read", "codex", "already seen", false, 10);
        read.to = Recipient::Broadcast;
        aida_core::mailbox::write_local_message(dir.path(), &unread).unwrap();
        aida_core::mailbox::write_local_message(dir.path(), &read).unwrap();
        // An unbound reader always holds its user inbox; a receipt there
        // acknowledges the broadcast `m-read`.
        let _env = EnvGuard::set(&[("AIDA_USER", Some("tui-user"))]);
        let user = "tui-user";
        let receipts = dir.path().join(".aida/mailbox/.read-receipts").join(&user);
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::write(receipts.join("m-read.txt"), "11").unwrap();
        let rows = mail_items_for(dir.path());
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"m-new"), "{ids:?}");
        assert!(!ids.contains(&"m-read"), "{ids:?}");
        assert_eq!(ids.last(), Some(&"mail-view-partial"), "{ids:?}");
        assert!(mail_sender(rows.last().unwrap()).is_none());
    }

    /// STORY-1843 F5: the cockpit reads the same logical view as the CLI: a
    /// message only a sibling worktree holds is a row, a receipt in main
    /// clears it, and a missing worktree adds the partial row.
    // trace:STORY-1843 | ai:claude
    #[test]
    fn mail_items_for_reads_sibling_worktrees() {
        let _env = EnvGuard::set(&[("AIDA_USER", Some("tui-user"))]);
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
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
        };
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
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
        let mut m = mail_msg("sib-only", "codex", "from the sibling", false, 10);
        m.to = Recipient::Agent("tui-user".to_string());
        aida_core::mailbox::write_local_message(&sib, &m).unwrap();

        let ids = || -> Vec<String> { mail_items_for(&main).into_iter().map(|r| r.id).collect() };
        assert_eq!(ids(), vec!["sib-only"]);
        let receipts = main.join(".aida/mailbox/.read-receipts/tui-user");
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::write(receipts.join("sib-only.txt"), "11").unwrap();
        assert!(ids().is_empty());
        std::fs::remove_dir_all(&sib).unwrap();
        assert_eq!(ids(), vec!["mail-view-partial"]);
    }

    /// Every env key the identity policy reads, cleared or set for one test
    /// and restored after, under one lock so tests never see each other's.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    const IDENTITY_KEYS: [&str; 10] = [
        "AIDA_USER",
        "AIDA_HANDLE",
        "AIDA_AGENT_NAME",
        "AIDA_SESSION_ROLE",
        "AIDA_AGENT_TYPE",
        "AIDA_HOOK_PAYLOAD",
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CLAUDE_PID",
    ];

    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = IDENTITY_KEYS
                .iter()
                .map(|k| (*k, std::env::var(k).ok()))
                .collect();
            for key in IDENTITY_KEYS {
                std::env::remove_var(key);
            }
            for (key, value) in vars {
                if let Some(v) = value {
                    std::env::set_var(key, v);
                }
            }
            Self { saved, _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// STORY-1843 F6: a cockpit whose process a registry row binds (a TUI
    /// started from an agent session's shell) reads as that session. The
    /// inherited parent `AIDA_USER`/`AIDA_HANDLE` are not its private
    /// inboxes: their mail never becomes a row.
    // trace:STORY-1843 | ai:claude
    #[test]
    fn mail_items_for_a_bound_session_ignores_the_inherited_parent_identity() {
        let _env = EnvGuard::set(&[
            ("AIDA_USER", Some("parent-user")),
            ("AIDA_HANDLE", Some("parent-handle")),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join(".aida/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("child-row.toml"),
            format!(
                "id = \"child-row\"\nagent_type = \"claude\"\npid = {}\nname = \"child-seat\"\npid_start = \"{}\"\n",
                std::process::id(),
                aida_core::liveness::process_start_identity(std::process::id()).unwrap_or_default()
            ),
        )
        .unwrap();
        for (id, to) in [
            ("to-child", "child-seat"),
            ("to-parent-user", "parent-user"),
            ("to-parent-handle", "parent-handle"),
        ] {
            let mut m = mail_msg(id, "codex", "hi", false, 10);
            m.to = Recipient::Agent(to.to_string());
            aida_core::mailbox::write_local_message(dir.path(), &m).unwrap();
        }
        let rows = mail_items_for(dir.path());
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"to-child"), "{ids:?}");
        assert!(!ids.contains(&"to-parent-user"), "{ids:?}");
        assert!(!ids.contains(&"to-parent-handle"), "{ids:?}");
    }
}
