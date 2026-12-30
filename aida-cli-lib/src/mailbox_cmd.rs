//! `aida mailbox` command cluster — the inter-agent comms surface.
//!
//! Extracted verbatim from `main.rs` (SPIKE-78, pure movement; no behavior
//! change). Covers `aida mailbox send / inbox / notice / list / retract /
//! delete / thread / sync`: sending direct/broadcast messages, reading an
//! agent's inbox (with watermark advance), the ambient unread notice, the
//! per-agent overview + stranded-mail view, retract/delete markers, thread
//! views, and the local→canonical digest.
//!
//! The mailbox-only private helpers (`mailbox_policy`, `resolve_mailbox_message`,
//! `ensure_mailbox_mutation_allowed`, `print_mailbox_line`, …) and the
//! shared ones the notice/statusline surfaces also use (`inbox_identities`,
//! `render_mailbox_notice`, `known_mailbox_identities`,
//! `digest_mailbox_to_canonical`) stay in `main.rs`; this dispatcher reaches
//! them via `crate::`.

use crate::process_retry::RetryEtxtbsy;
use crate::{digest, human};
use crate::{format_mail_age, format_mail_timestamp};
use anyhow::{Context as _, Result};
use clap::Parser;
use colored::Colorize;
use std::io::{Read, Write};

// trace:STORY-1728 | ai:claude
#[path = "mailbox_cmd_args.rs"]
pub(crate) mod mailbox_cmd_args;
pub(crate) use mailbox_cmd_args::*;

use crate::cli::MailboxCommand;
use crate::{
    digest_mailbox_to_canonical, ensure_mailbox_mutation_allowed, humanize_relative,
    inbox_identities, list_roles, mailbox_line_body, mailbox_policy, mailbox_store,
    print_mailbox_line, print_mailbox_line_tagged, render_mailbox_notice, resolve_mailbox_message,
    Cli, Command,
};
use anyhow::Context;

// trace:STORY-1843 | ai:codex
#[path = "mailbox_migration.rs"]
mod mailbox_migration;
#[path = "mailbox_purge.rs"]
mod mailbox_purge;

/// Largest recorded read latency among the recipient's 100 most recent
/// acknowledgements. Keeping this calculation shared lets transport-level
/// acknowledgement tests verify the same history consumed by the CLI.
/// STORY-1843: the receipts come from the same [`mailbox_store::ReadEvidence`]
/// (every product worktree) that counts the row's unread mail.
// trace:TASK-1271 trace:STORY-1843 | ai:codex
pub(crate) fn max_read_latency_ms(
    evidence: &mailbox_store::ReadEvidence,
    recipient: &str,
    messages: &[aida_core::mailbox::Message],
) -> Option<i64> {
    // Only mail addressed to the recipient can carry its receipt.
    let mut read_latencies: Vec<(i64, i64)> = aida_core::mailbox::inbox_for(recipient, messages)
        .into_iter()
        .filter_map(|message| {
            evidence
                .receipt_at(recipient, message)
                .map(|seen| (seen, seen.saturating_sub(message.timestamp).max(0)))
        })
        .collect();
    read_latencies.sort_by_key(|(seen, _)| std::cmp::Reverse(*seen));
    read_latencies
        .into_iter()
        .take(100)
        .map(|(_, latency)| latency)
        .max()
}

/// The `aida mailbox latency` rows, one per recipient, plus the partial
/// note to print. STORY-1843: unread counts and read latencies come from the
/// verified audience's logical view (only mail with no read evidence is
/// unread; a receipt in any worktree is a read). A recipient that is not one
/// of this session's inboxes is an operator inspection over this checkout
/// and the store, the only path that reads them directly.
// trace:STORY-1843 | ai:claude
pub(crate) fn latency_rows(
    project_root: &std::path::Path,
    store_root: &std::path::Path,
    own: &aida_core::mailbox_logical::ResolvedAudience,
    recipient: Option<&str>,
    now: i64,
) -> Result<(Vec<serde_json::Value>, Option<String>)> {
    let (audience, identities) = match recipient {
        Some(r) => match own.narrowed_to(r) {
            Some(narrowed) => {
                let keys = narrowed.keys().map(str::to_string).collect();
                (Some(narrowed), keys)
            }
            None => (None, vec![r.to_string()]),
        },
        None => (Some(own.clone()), own.keys().map(str::to_string).collect()),
    };
    let view = audience.map(|audience| {
        crate::mailbox_view::read_own_mail(
            project_root,
            store_root,
            &audience,
            &crate::mailbox_view::explicit_limits(),
        )
    });
    let inspected = match &view {
        Some(_) => Vec::new(),
        None => {
            let local = mailbox_store::read_local_messages(project_root)?;
            let canonical = mailbox_store::read_canonical_messages(store_root)?;
            aida_core::mailbox::merge_dedup(&local, &canonical)
        }
    };
    let evidence = match &view {
        Some(_) => None,
        None => Some(mailbox_store::ReadEvidence::load(project_root)?),
    };
    let rows = identities
        .iter()
        .map(|who| {
            let (unread, oldest, max_read) = match &view {
                Some(view) => {
                    let unread = view.unread_for(&[who.as_str()]);
                    let oldest = unread.iter().map(|m| m.timestamp).min();
                    (
                        unread.len(),
                        oldest.map(|ts| (now - ts).max(0)),
                        view_read_latency_ms(view, who),
                    )
                }
                None => {
                    let watermark = mailbox_store::read_watermark(project_root, who);
                    // trace:STORY-1843 | ai:claude — receipts are reads too,
                    // and the latency comes from the same evidence scope.
                    let (unread_side, max_read) = match &evidence {
                        Some(evidence) => {
                            // Look up only mail this recipient can hold
                            // receipts for, so other recipients' mail never
                            // spends the shared lookup deadline.
                            let mine: Vec<aida_core::mailbox::Message> =
                                aida_core::mailbox::inbox_for(who, &inspected)
                                    .into_iter()
                                    .cloned()
                                    .collect();
                            (
                                evidence.without_receipted_for(who, &mine),
                                max_read_latency_ms(evidence, who, &mine),
                            )
                        }
                        None => (inspected.clone(), None),
                    };
                    let latency =
                        aida_core::mailbox::mailbox_latency(who, &unread_side, watermark, now);
                    (latency.unread, latency.oldest_unread_age_ms, max_read)
                }
            };
            serde_json::json!({
                "recipient": who,
                "last_seen_at": mailbox_store::read_last_seen(project_root, who),
                "unread": unread,
                "oldest_unread_age_ms": oldest,
                "max_read_latency_ms": max_read,
                "partial": view.as_ref().is_some_and(|v| v.is_partial())
                    || evidence.as_ref().is_some_and(|e| e.partial()),
                "inspection": view.is_none(),
            })
        })
        .collect();
    let note = view.as_ref().and_then(|v| v.partial_note()).or_else(|| {
        evidence
            .as_ref()
            .filter(|e| e.partial())
            .map(|_| crate::mailbox_store::PARTIAL_EVIDENCE_NOTE.to_string())
    });
    Ok((rows, note))
}

/// [`max_read_latency_ms`] over a logical view: the largest read latency
/// among `who`'s 100 most recent per-ID receipts, in any worktree.
// trace:STORY-1843 | ai:claude
fn view_read_latency_ms(view: &crate::mailbox_view::OwnMail, who: &str) -> Option<i64> {
    let mut reads: Vec<(i64, i64)> = view
        .records()
        .iter()
        .filter_map(|r| match &r.read {
            // An ACK that resolved a legacy watermark has no read time.
            aida_core::mailbox_logical::ReadEvidence::Acknowledged {
                origin: aida_core::mailbox_logical::AckOrigin::Anchor { legacy: true },
                ..
            } => None,
            aida_core::mailbox_logical::ReadEvidence::Acknowledged { key, at, .. }
                if key.eq_ignore_ascii_case(who) =>
            {
                Some((*at, at.saturating_sub(r.message.timestamp).max(0)))
            }
            _ => None,
        })
        .collect();
    reads.sort_by_key(|(seen, _)| std::cmp::Reverse(*seen));
    reads.into_iter().take(100).map(|(_, l)| l).max()
}

// trace:BUG-2892 | ai:codex
pub(crate) const INBOX_INCOMPLETE_EXIT_CODE: i32 = 37;

#[derive(Debug)]
pub(crate) struct InboxReadIncomplete;
impl std::fmt::Display for InboxReadIncomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("inbox read incomplete")
    }
}
impl std::error::Error for InboxReadIncomplete {}

pub(crate) enum MailboxCaller {
    Internal,
    Lane { explicit_report_to: bool },
    Cli,
}

pub(crate) struct MailboxTarget<'a>(pub &'a std::path::Path, pub MailboxCaller);

impl<'a, P: AsRef<std::path::Path> + ?Sized> From<&'a P> for MailboxTarget<'a> {
    fn from(path: &'a P) -> Self {
        Self(path.as_ref(), MailboxCaller::Internal)
    }
}

/// Handler for `aida mailbox` — the local layer of the hybrid inter-agent
/// mailbox (STORY-493). Reads/writes `.aida/mailbox/` via the pure
/// `aida_core::mailbox` core; the git-canonical digest is a later slice.
// trace:STORY-493 trace:TASK-603 | ai:claude
pub(crate) fn handle_mailbox_command<'a>(
    cmd: &MailboxCommand,
    store_path: impl Into<MailboxTarget<'a>>,
) -> Result<()> {
    use aida_core::mailbox::{
        default_inbox_view, inbox_for, merge_dedup, thread as thread_view, Message, Recipient,
    };
    // store_path is the orphan-store worktree root (the canonical layer lives at
    // <store_root>/mailbox); its parent is the project root (the local layer at
    // <project_root>/.aida/mailbox).
    let MailboxTarget(store_path, caller) = store_path.into();
    let lane = matches!(caller, MailboxCaller::Lane { .. });
    let store_root = store_path;
    let checkout_root = store_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot derive project root from store path"))?;
    // A seat clone's `.aida-store` aliases the primary's store, so its parent
    // is the clone; mail written there reaches no other inbox. Route a
    // verified clone to the primary checkout's mailbox.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-031 | ai:claude
    let home = mailbox_store::mailbox_home(checkout_root);
    let project_root = home.root();

    match cmd {
        // trace:STORY-4595 | ai:claude
        MailboxCommand::Purge(args) => {
            mailbox_purge::run(checkout_root, store_root, args).map(|s| println!("{s}"))
        }
        // trace:TASK-3074 | ai:codex
        MailboxCommand::Disposition {
            message_id,
            outcome,
            reason,
            evidence,
            until,
            json,
        } => crate::mailbox_action::record(
            project_root,
            store_root,
            message_id,
            *outcome,
            reason,
            evidence.as_deref(),
            until.as_deref(),
            *json,
        ),
        // trace:TASK-2347 | ai:codex
        MailboxCommand::WakeSnapshot {
            local_root,
            recipient,
            json: _,
        } => {
            // STORY-1843 W: the notice's audience over the logical view, as a
            // pure read (never binds queued role mail); the watcher's own
            // caller budget is the explicit read profile.
            // trace:STORY-1843 | ai:claude
            let root = local_root.as_deref().unwrap_or(project_root);
            // trace:STORY-HOME-096 | ai:claude — narrows only: this CLI never
            // holds the watcher's lock, so it reads only the caller's own mail.
            let audience = crate::mailbox_wake::audience_for_recipient(
                &crate::mailbox_view::own_audience(),
                recipient,
                None,
            )?;
            let snapshot = crate::mailbox_wake::snapshot(root, store_root, &audience)?;
            println!("{}", serde_json::to_string(&snapshot)?);
            Ok(())
        }
        // trace:STORY-HOME-096 | ai:claude
        MailboxCommand::WakeRun {
            project,
            codex,
            interval,
            batch_seconds,
            once,
            recover,
            accepted,
            retry: _,
        } => {
            let project = project
                .as_deref()
                .unwrap_or(project_root)
                .canonicalize()
                .context("resolving --project")?;
            let state_root = crate::mailbox_wake_run::state_root(&project);
            if let Some(thread) = recover {
                let recovered =
                    crate::mailbox_wake_run::recover_thread(&state_root, thread, *accepted)?;
                println!("{}", serde_json::json!({ "recovered": recovered }));
                return Ok(());
            }
            if !(1..=3600).contains(interval) || !(0.0..=300.0).contains(batch_seconds) {
                anyhow::bail!("--interval must be 1..3600 seconds and --batch-seconds 0..300");
            }
            let codex = match codex {
                Some(c) => c.clone(),
                None => crate::mailbox_wake_run::which("codex")
                    .ok_or_else(|| anyhow::anyhow!("codex is not on PATH; pass --codex <path>"))?,
            };
            crate::mailbox_wake_run::run(&crate::mailbox_wake_run::RunOptions {
                store: project.join(".aida-store"),
                state_root,
                project,
                codex,
                interval: std::time::Duration::from_secs(*interval),
                batch_seconds: *batch_seconds,
                once: *once,
            })
        }
        // trace:STORY-HOME-096 | ai:claude
        MailboxCommand::WakeService {
            action,
            codex,
            dry_run,
        } => {
            let project = crate::main_worktree_root_from(project_root)
                .canonicalize()
                .context("resolving the project root")?;
            crate::mailbox_wake_run::service(&project, *action, codex.as_deref(), *dry_run)
        }
        MailboxCommand::Migrate { dry_run, json } => {
            // trace:STORY-1843 | ai:codex
            if !dry_run {
                anyhow::bail!("mailbox migration requires --dry-run; write mode is unavailable");
            }
            let report = mailbox_migration::report(project_root, store_root)?;
            mailbox_migration::print_report(&report, *json || crate::output_format_is_json())
        }
        // trace:STORY-1843 | ai:claude
        MailboxCommand::Retention { command } => match command {
            self::mailbox_cmd_args::RetentionCommand::Activate { dry_run, json } => {
                let json = *json || crate::output_format_is_json();
                if *dry_run {
                    return print_retention_report(project_root, json);
                }
                if !crate::gate::role_authority::has_integrity_floor_authority() {
                    anyhow::bail!(
                        "recording mail retention activation runs only for a human operator at \
                         an interactive terminal; agents can run `{}`",
                        aida_core::mailbox_lifecycle::ACTIVATION_COMMAND
                    );
                }
                record_retention_activation(project_root, json)
            }
            self::mailbox_cmd_args::RetentionCommand::Prune {
                include_locked,
                dry_run,
                json,
            } => print_retention_prune(
                project_root,
                *include_locked,
                *dry_run,
                *json || crate::output_format_is_json(),
            ),
        },
        MailboxCommand::Latency { recipient, json } => {
            let (rows, note) = latency_rows(
                project_root,
                store_root,
                &crate::mailbox_view::own_audience(),
                recipient.as_deref(),
                chrono::Utc::now().timestamp_millis(),
            )?;
            if let Some(note) = note {
                eprintln!("{note}");
            }
            if *json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for row in rows {
                    let who = row["recipient"].as_str().unwrap_or("?");
                    let seen = row["last_seen_at"]
                        .as_i64()
                        .map(format_mail_timestamp)
                        .unwrap_or_else(|| "never".into());
                    let unread = row["unread"].as_u64().unwrap_or(0);
                    let oldest = row["oldest_unread_age_ms"]
                        .as_i64()
                        .map(format_mail_age)
                        .unwrap_or_else(|| "—".into());
                    let max_read = row["max_read_latency_ms"]
                        .as_i64()
                        .map(format_mail_age)
                        .unwrap_or_else(|| "—".into());
                    println!("{who}: last read {seen} · {unread} unread · oldest {oldest} · max read latency {max_read}");
                }
            }
            Ok(())
        }
        MailboxCommand::Send {
            to,
            broadcast,
            body,
            subject,
            body_file,
            stdin,
            thread,
            in_reply_to,
            from,
            urgent,
            intent,
            relayed_from,
            allow_second_person,
            queue_for_role,
        } => {
            // Resolve before any message write; historical registry rows are not readers.
            // trace:STORY-1843 | ai:codex
            let mut seat_fallback = None;
            let resolution = if *broadcast {
                None
            } else {
                let directory = crate::mailbox_resolver::RecipientDirectory::load_for_send(
                    project_root,
                    store_root,
                );
                if let Ok(directory) = &directory {
                    for warning in directory.warnings() {
                        eprintln!("{warning}");
                    }
                }
                match (to.as_deref(), in_reply_to.as_deref()) {
                    // trace:TASK-3978 | ai:codex
                    (Some(seat), None)
                        if matches!(
                            caller,
                            MailboxCaller::Lane {
                                explicit_report_to: true
                            }
                        ) && seat.starts_with("seat:") =>
                    {
                        Some(
                            directory
                                .and_then(|d| d.resolve_report_seat(seat))
                                .unwrap_or_else(|error| {
                                    seat_fallback = Some((seat, error));
                                    crate::mailbox_resolver::RecipientDirectory::queued_for_seat(
                                        seat,
                                    )
                                }),
                        )
                    }
                    (Some(target), _) => Some(directory?.resolve_send(target, *queue_for_role)?),
                    // A reply without --to goes back to the parent's sender:
                    // its seat, else its role, else its id. trace:STORY-2745 | ai:claude
                    (None, Some(reply_target)) => {
                        let directory = directory?;
                        let merged = crate::mailbox_view::addressable(project_root, store_root)
                            .messages()
                            .to_vec();
                        let parent = resolve_mailbox_message(&merged, reply_target)
                            .with_context(|| {
                                format!("--in-reply-to '{reply_target}' was not resolved; reply refused")
                            })?;
                        let (target, resolved) =
                            resolve_reply_recipient(&directory, parent, *queue_for_role)?;
                        eprintln!("replying to {target}");
                        Some(resolved)
                    }
                    (None, None) => {
                        directory?;
                        anyhow::bail!(
                            "specify --to <agent>, --to seat:<name>, --in-reply-to <id> or --broadcast"
                        )
                    }
                }
            };
            // A lane alert keeps the person address, in its one spelling.
            // trace:TASK-4015 | ai:claude
            let personal = to
                .as_deref()
                .filter(|s| lane && crate::is_person_address(s))
                .and_then(aida_core::mailbox::person_address);
            let recipient = resolution
                .as_ref()
                .map(|r| Recipient::Agent(personal.clone().unwrap_or_else(|| r.address.clone())))
                .unwrap_or(Recipient::Broadcast);
            if let Some(note) = resolution.as_ref().and_then(|r| r.reader_notice.as_ref()) {
                eprintln!("{note}");
            }
            // trace:TASK-782 | ai:claude
            let parsed_intent = aida_core::mailbox::Intent::parse(intent).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid --intent '{intent}'; expected one of: fyi, request, handoff"
                )
            })?;
            // trace:BUG-1533 | ai:claude — resolve authorship with the same
            // precedence session identity uses (agent name / AIDA_USER /
            // role), never the BUG-89 queue-key order, and record which
            // tier won so the envelope never looks silently attributed.
            let (sender, from_source) = crate::resolve_mail_sender_identity(from.as_deref());
            // trace:BUG-1592 | ai:claude
            let from_role = crate::resolve_mail_sender_role();
            // trace:STORY-2745 | ai:claude
            let from_seat = crate::resolve_mail_sender_seat();
            let id = uuid::Uuid::new_v4().to_string();
            // A role send records its send-time cohort beside the message.
            // trace:STORY-1843 | ai:claude
            // Personal lane alerts also ignore relays matching the catalog name.
            let resolution = resolution.filter(|_| personal.is_none());
            let (deliveries, delivery_warnings) = match &resolution {
                Some(r) => crate::mailbox_resolver::delivery_sidecar(
                    r,
                    &id,
                    chrono::Utc::now().timestamp_millis(),
                    true,
                )?,
                None => (None, Vec::new()),
            };
            let body = read_send_body(body.as_deref(), body_file.as_deref(), *stdin)?;
            // BUG-557: a reply must attach to the ORIGINAL message's thread, not
            // open a new one. Precedence: an explicit `--thread` wins; else
            // `--in-reply-to <id>` resolves to that target's thread so the
            // exchange chains under one `aida mailbox thread <id>`; else the
            // message starts its own thread (id == thread_id). A dangling
            // `--in-reply-to` (target not found) is rejected: detaching a reply
            // loses the conversation. Message-id prefixes resolve consistently
            // across every mailbox surface. trace:BUG-557 trace:BUG-1297 | ai:codex
            // BUG-1297 F1: the reply target is resolved WHENEVER --in-reply-to is
            // given, independent of --thread. It used to sit in an ELSE-IF, so
            // `--thread X --in-reply-to Y` took the thread branch, never resolved
            // Y, and wrote the raw user string into the message — an unknown or
            // ambiguous reply id landed unvalidated. Threading still prefers an
            // explicit --thread; validation no longer depends on which branch
            // wins. trace:BUG-1297 | ai:claude
            // STORY-1843: a reply target or thread reference resolves
            // against the same logical snapshot the inbox lists.
            // trace:STORY-1843 | ai:claude
            let merged = if thread.is_some() || in_reply_to.is_some() {
                crate::mailbox_view::addressable(project_root, store_root)
                    .messages()
                    .to_vec()
            } else {
                Vec::new()
            };
            let mut resolved_reply_id = None;
            let mut reply_target_thread = None;
            if let Some(reply_target) = in_reply_to.as_deref() {
                // Keep the typed resolution failure in the anyhow chain. Besides
                // preserving the not-found/ambiguous distinction for callers and
                // tests, the ambiguous variant tells the operator how to recover.
                // trace:BUG-1465 | ai:codex
                let target = resolve_mailbox_message(&merged, reply_target).with_context(|| {
                    format!("--in-reply-to '{reply_target}' was not resolved; reply refused")
                })?;
                resolved_reply_id = Some(target.id.clone());
                reply_target_thread = Some(target.thread_id.clone());
            }
            // BUG-1534: a second-person body that more than one seat reads
            // credits each reader with the other's claim. Refuse it at the
            // send — a prose rule failed on its own adopter within forty
            // minutes. Checked against this sender's recent mail (local +
            // canonical) so a body sent twice in two commands is caught.
            // trace:BUG-1534 | ai:claude
            // Pronoun check first: a body with no second person never loads
            // the mailbox, and a canonical-store read error never fails a
            // plain send (best-effort, as on the MCP path).
            if !*allow_second_person && !aida_core::mailbox::second_person_terms(&body).is_empty() {
                let recent = if merged.is_empty() {
                    let local = mailbox_store::read_local_messages(project_root)?;
                    let canonical =
                        mailbox_store::read_canonical_messages(store_root).unwrap_or_default();
                    merge_dedup(&local, &canonical)
                } else {
                    merged.clone()
                };
                if let Some(reason) = aida_core::mailbox::second_person_multicast_refusal(
                    &recent,
                    &sender,
                    &recipient,
                    &body,
                    chrono::Utc::now().timestamp_millis(),
                ) {
                    anyhow::bail!(
                        "send refused: {reason}.\n  Name the seat whose claim it is (\"claude-reviewer-1's tally\", not \"your tally\"), \
                         or write one body per recipient.\n  If the reader really is meant as \"you\", pass --allow-second-person."
                    );
                }
            }
            let relayed_from = relayed_from
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string);
            let thread_id = if let Some(t) = thread.as_deref() {
                resolve_mailbox_thread(&merged, t, true)?
            } else if let Some(t) = reply_target_thread {
                t
            } else {
                id.clone()
            };
            let msg = Message {
                id: id.clone(),
                thread_id: thread_id.clone(),
                from: sender,
                to: recipient,
                timestamp: chrono::Utc::now().timestamp_millis(),
                in_reply_to: resolved_reply_id,
                body,
                subject: subject.clone(),
                urgent: *urgent,
                intent: parsed_intent,
                retracted: false,
                deleted: false,
                archived: false,
                from_source,
                from_role,
                from_seat,
                from_session: crate::agent_handle::mail_sender_session(project_root)
                    .map(|session| session.into_address()),
                from_vendor: crate::resolve_mail_sender_vendor_in(project_root), // trace:STORY-2767 | ai:claude
                relayed_from,
            };
            mailbox_store::write_message_with_deliveries(project_root, &msg, deliveries.as_ref())?;
            if let Some((seat, error)) = seat_fallback {
                eprintln!("Lane no-work alert queued for {seat}; nobody may read it: {error:#}");
            }
            for warning in &delivery_warnings {
                eprintln!("{warning}");
            }
            // STORY-1226: the event fast-path for `on = ["MailReceived"]`
            // schedule jobs (mailbox-triage). Best-effort, never fails the send.
            // trace:STORY-1226 | ai:claude
            crate::events::emit(
                project_root,
                &crate::events::Event::new(
                    None,
                    "",
                    crate::events::EventKind::MailReceived {
                        to: match &msg.to {
                            aida_core::mailbox::Recipient::Agent(a) => a.clone(),
                            aida_core::mailbox::Recipient::Broadcast => "*".to_string(),
                        },
                    },
                ),
            );
            let mut flag = String::new();
            if *urgent {
                flag.push_str(&format!(" {}", "[urgent]".red().bold()));
            }
            // Echo a non-default intent so the sender confirms it landed; fyi is
            // the default, so it stays quiet (mirrors the urgent flag).
            if parsed_intent.is_actionable() {
                flag.push_str(&format!(
                    " {}",
                    format!("[{}]", parsed_intent.as_str()).blue()
                ));
            }
            println!(
                "{} sent {} (thread {}){}",
                crate::glyph(crate::glyphs::Glyph::Mailbox).green(),
                id.cyan(),
                thread_id.dimmed(),
                flag
            );
            // trace:BUG-B6B1278890774EF993D2EBC327862470-031 | ai:claude
            if let Some(note) = home.send_note() {
                println!("  {}", note.dimmed());
            }
            Ok(())
        }
        MailboxCommand::Inbox {
            agent,
            all,
            archived,
            peek,
            unread,
            recent_read_tail,
            no_limit,
        } => {
            // trace:BUG-2892 | ai:codex
            let finish = |incomplete| {
                if matches!(caller, MailboxCaller::Cli) && incomplete {
                    std::io::stdout().flush().context("writing the inbox")?;
                    return Err(InboxReadIncomplete.into());
                }
                Ok(())
            };
            // Operator-wide read-only view: every message across all agents.
            // It and an inspection of another inbox read this checkout and
            // the store directly; the own-audience path below reads only the
            // budgeted logical snapshot. trace:STORY-1843 | ai:claude
            let own = crate::mailbox_view::own_audience_in(checkout_root);
            // trace:BUG-2839 | ai:claude
            let source_local = |operator: bool| -> Result<Vec<Message>> {
                let local = mailbox_store::read_local_messages(project_root)?;
                let canonical = mailbox_store::read_canonical_messages(store_root)?;
                Ok(match operator {
                    true => merge_dedup(&local, &canonical),
                    false => own.owned_merge(&local, &canonical),
                })
            };
            if *all {
                let operator = matches!(caller, MailboxCaller::Cli)
                    && crate::gate::seat_authority::terminal_operator(None).is_ok();
                let merged = source_local(operator)?;
                let mut msgs: Vec<&Message> = merged.iter().filter(|m| !m.deleted).collect();
                msgs.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
                if msgs.is_empty() {
                    println!(
                        "{} no messages",
                        crate::glyph(crate::glyphs::Glyph::Mailbox).dimmed()
                    );
                    return Ok(());
                }
                println!(
                    "{} {}",
                    "All messages".bold(),
                    format!("({})", msgs.len()).dimmed()
                );
                for m in msgs {
                    print_mailbox_line(m);
                }
                return Ok(());
            }

            // BUG-555: with no explicit --agent, read across the SAME identity
            // set the notice/hook spans, so reading clears exactly what the
            // notice surfaces. STORY-1843: that set is the audience the core
            // identity policy grants this process, read as one logical view
            // across this repository's worktrees and the canonical store.
            // `--agent` can only narrow it to one of its own inboxes; naming
            // anyone else's inbox is a read-only operator inspection.
            // trace:BUG-555 trace:STORY-1843 | ai:claude
            let audience = match agent {
                Some(a) if !own.permits_session_key(a) => {
                    anyhow::bail!("`{a}` is not this session's inbox");
                }
                None => own.clone(),
                Some(a) => match own.narrowed_to(a) {
                    Some(narrowed) => narrowed,
                    None => {
                        return inspect_inbox(
                            &source_local(false)?,
                            a,
                            *archived,
                            *unread,
                            *recent_read_tail,
                            *no_limit,
                            project_root,
                        )
                    }
                },
            };
            // An explicit read takes queued role mail. trace:STORY-1843 | ai:claude
            let view = crate::mailbox_view::read_own_mail_binding(
                project_root,
                store_root,
                &audience,
                &crate::mailbox_view::explicit_limits(),
                crate::mailbox_view::BindWait::Explicit,
            );
            // trace:TASK-3846 | ai:codex
            if let Some(note) = view.missing_sidecar_note() {
                eprintln!("{note}");
            }
            let mut inbox =
                select_inbox_rows(view.records(), *archived, *unread, *recent_read_tail);
            // Rows left out here are neither printed nor marked seen below.
            // trace:BUG-3040 | ai:claude
            let left_out = keep_newest_unread(
                &mut inbox,
                *archived || *no_limit,
                |r| crate::mailbox_view::ReadState::of(r) == crate::mailbox_view::ReadState::Unread,
                |r| r.message.timestamp,
            );
            // Display separately from the rows used to plan and finish the read.
            // trace:BUG-2892 | ai:codex
            let unchecked = if !archived && matches!(caller, MailboxCaller::Cli) {
                view.unchecked_receipt_mail()
            } else {
                Vec::new()
            };
            let print_unchecked = || {
                const LIMIT: usize = 20;
                if !unchecked.is_empty() {
                    println!(
                        "May already be read (receipts could not be checked) ({})",
                        unchecked.len()
                    );
                    for message in unchecked.iter().take(LIMIT) {
                        print_mailbox_line(message);
                    }
                    if unchecked.len() > LIMIT {
                        println!("  and {} more", unchecked.len() - LIMIT);
                    }
                }
            };
            let who_label = audience.keys().collect::<Vec<_>>().join(" + ");
            let partial = view.inbox_partial_note();
            if inbox.is_empty() {
                let label = if *archived {
                    "no archived mail for"
                } else if *unread {
                    "no unread mail for"
                } else {
                    "inbox empty for"
                };
                match &partial {
                    // A partial view never reads as an empty inbox.
                    Some(note) => println!(
                        "{} {} {} — {}",
                        crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                        if unchecked.is_empty() {
                            "nothing shown for"
                        } else {
                            "no mail confirmed unread for"
                        }
                        .yellow(),
                        who_label.cyan(),
                        note
                    ),
                    None => println!(
                        "{} {} {}",
                        crate::glyph(crate::glyphs::Glyph::Mailbox).dimmed(),
                        label,
                        who_label.cyan()
                    ),
                }
                print_unchecked();
                // trace:BUG-2892 | ai:codex
                let complete_unread = view.truncated_history().is_some_and(|s| {
                    s.inspection_unknown_ids.is_empty()
                        && (*unread || *recent_read_tail == 0 || !s.non_archived_history_truncated)
                });
                return finish(!archived && !peek && view.is_partial() && !complete_unread);
            }
            // Reading acknowledges what it displays (STORY-539) — UNLESS
            // `--peek`, which surfaces without consuming (STORY-585 #1/#4).
            //
            // STORY-1843 B2c, the explicit successor to BUG-1482's
            // write-before-print marking: plan the ACK of exactly the
            // displayed records now (nothing is written), print and flush,
            // and commit only after the flush succeeded. A reader that
            // closes the pipe early (`aida mailbox inbox | head`) ends this
            // process through SIGPIPE (BUG-99's default disposition) before
            // the commit, so mail it never received stays unread and is
            // shown again: a possible duplicate read beats silent loss. A
            // view with incomplete discovery plans no ACK and says so;
            // history omission alone may retain certified unread ACKs.
            // trace:BUG-1482 trace:STORY-1843 | ai:claude
            let (plan, ack_note) = if *archived || *peek {
                (None, None)
            } else {
                match crate::mailbox_view::plan_ack(&view, &inbox) {
                    Ok(plan) => (plan, None),
                    Err(e) => (None, Some(format!("not marked read: {e}"))),
                }
            };
            let header = if *archived {
                "Archived for"
            } else if *unread {
                "Unread for"
            } else {
                "Inbox for"
            };
            println!(
                "{} {}",
                format!("{header} {who_label}").bold(),
                format!("({})", inbox.len()).dimmed()
            );
            if let Some(note) = &partial {
                println!(
                    "  {} {}",
                    crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                    note.yellow()
                );
            }
            for record in &inbox {
                let tag = match crate::mailbox_view::ReadState::of(record) {
                    crate::mailbox_view::ReadState::ReadLegacy => {
                        Some(crate::mailbox_view::ReadState::ReadLegacy.as_str())
                    }
                    _ => None,
                };
                print_mailbox_line_tagged(&record.message, tag);
            }
            print_left_out(left_out);
            print_unchecked();
            if *peek {
                println!(
                    "{}",
                    "  (peek — not marked seen; `aida mailbox inbox` to read + ack)".dimmed()
                );
            }
            if let Some(note) = &ack_note {
                println!("  {}", note.yellow());
            }
            let shown = if *archived || *peek {
                Vec::new()
            } else {
                inbox.clone()
            };
            for handle in crate::mailbox_cmd::finish_inbox_read(
                &mut std::io::stdout(),
                project_root,
                store_root,
                plan,
                &shown,
                || crate::mailbox_view::own_audience_in(checkout_root),
            )? {
                println!(
                    "  {}",
                    format!("acked the advisor-handshake hello from {handle}").dimmed()
                );
            }
            finish(
                ack_note.is_some()
                    && inbox.iter().any(|row| {
                        crate::mailbox_view::ReadState::of(row)
                            == crate::mailbox_view::ReadState::Unread
                    }),
            )
        }
        // trace:STORY-B6B1278890774EF993D2EBC327862470-100 | ai:claude
        MailboxCommand::Hello { hook } => {
            for line in crate::advisor_handshake::run(&home, checkout_root, store_root, *hook)? {
                println!("{line}");
            }
            Ok(())
        }
        MailboxCommand::Notice { agent, cap } => {
            // Ambient, non-marking unread summary for an agent's context (the
            // SessionStart / per-turn hook calls this). Plain text, capped,
            // scoped to the session's identity set; silent when caught up.
            // trace:STORY-585 | ai:claude
            // STORY-1843: the same verified audience and logical view as
            // `inbox`; only mail with no read evidence is new (a legacy
            // watermark is not). A partial view says so instead of going
            // quiet. `--agent` narrows to one of this session's own inboxes;
            // any other name is not this session's mail and gets no notice.
            // trace:STORY-1843 | ai:claude
            let own = crate::mailbox_view::own_audience();
            let audience = match agent {
                None => own,
                Some(a) => match own.narrowed_to(a) {
                    Some(narrowed) => narrowed,
                    None => anyhow::bail!(
                        "`{a}` is not one of this session's inboxes ({}); a notice covers only your own mail",
                        own.keys().collect::<Vec<_>>().join(", ")
                    ),
                },
            };
            // The per-turn notice tries briefly to take queued role mail and never waits. trace:STORY-1843 | ai:claude
            let view = crate::mailbox_view::read_own_mail_binding(
                project_root,
                store_root,
                &audience,
                &crate::mailbox_view::passive_limits(),
                crate::mailbox_view::BindWait::Notice,
            );
            let identities: Vec<String> = audience.keys().map(str::to_string).collect();
            let cap = cap.unwrap_or(aida_core::mailbox::NOTICE_DEFAULT_CAP);
            print!("{}", notice_text(&view, &identities, cap));
            Ok(())
        }
        MailboxCommand::List { stranded, json } => {
            let (local, canonical, unreadable) =
                mailbox_store::read_messages_for_list(project_root, store_root)?;
            // trace:BUG-3015 | ai:codex
            if unreadable > 0 {
                let warning = if unreadable == 1 {
                    "1 message file could not be read and is not listed".to_string()
                } else {
                    format!("{unreadable} message files could not be read and are not listed")
                };
                eprintln!(
                    "{} {warning}",
                    crate::glyph(crate::glyphs::Glyph::Warning).yellow()
                );
            }
            let merged = merge_dedup(&local, &canonical);
            // trace:STORY-1843 | ai:claude — receipts are reads too.
            let evidence = mailbox_store::ReadEvidence::load(project_root)?;
            // BUG-679: dead-letter view — recipients with unread mail that
            // match no known role / registered agent. Pure classification over
            // the mailbox + the same known-identity set the send-time warning
            // uses, so a misaddressed handoff is visible instead of silently
            // stranded. trace:BUG-679 | ai:claude
            if *stranded {
                let rows = stranded_rows(project_root, &merged, &evidence);
                warn_partial_evidence(&evidence);
                if rows.is_empty() {
                    println!(
                        "{} no stranded mail — every recipient with unread mail matches a known role or registered agent",
                        crate::glyph(crate::glyphs::Glyph::Mailbox).dimmed()
                    );
                    return Ok(());
                }
                println!(
                    "{} {}",
                    "Stranded mail".bold(),
                    "(unread mail addressed to no known role or registered agent)".dimmed()
                );
                for s in &rows {
                    let when = chrono::DateTime::from_timestamp_millis(s.latest_ts)
                        .filter(|_| aida_core::mailbox::timestamp_is_known(s.latest_ts))
                        .map(|dt| humanize_relative(dt.with_timezone(&chrono::Utc)))
                        .unwrap_or_else(|| "unknown time".to_string());
                    println!(
                        "  {} {:<14} {} unread / {} total  {}",
                        crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                        s.recipient.yellow().bold(),
                        s.unread.to_string().cyan(),
                        s.total,
                        when.dimmed()
                    );
                }
                println!(
                    "{}",
                    "  Check for a typo'd recipient, or register the intended reader with `aida agent new`.".dimmed()
                );
                return Ok(());
            }
            // trace:BUG-513 | ai:codex
            let known_agents: Vec<String> = list_roles(project_root)
                .unwrap_or_default()
                .into_iter()
                .map(|role| role.name)
                .collect();
            let (summaries, partial, evidence) =
                list_summaries(project_root, store_root, &merged, &known_agents)?;
            if partial {
                eprintln!("{}", mailbox_store::PARTIAL_EVIDENCE_NOTE);
            } else {
                warn_partial_evidence(&evidence);
            }
            if *json {
                let incomplete = partial || evidence.partial() || unreadable > 0;
                println!("{}", list_json(&summaries, incomplete));
                return Ok(());
            }
            if summaries.is_empty() {
                println!(
                    "{} no agents have mail",
                    crate::glyph(crate::glyphs::Glyph::Mailbox).dimmed()
                );
                return Ok(());
            }
            // trace:BUG-2986 | ai:claude
            let env = aida_core::exec_context::Environment::capture();
            let pin = aida_term::output_format::output_format_override();
            let terminal = crate::authority_stdout_is_terminal();
            let table =
                crate::human_table::use_table(pin, env.var("AIDA_AGENT_OUTPUT").ok(), terminal);
            let (rows, more) = if table {
                let live = live_agents(project_root);
                let own = crate::mailbox_view::own_audience_in(project_root);
                let operator = own.keys().map(crate::mail_key).collect();
                let now = chrono::Utc::now();
                let roles = protected_roles(&known_agents);
                short_list(&summaries, &roles, live.as_ref(), &operator, now)
            } else {
                (summaries.iter().collect(), None)
            };
            println!("{}", "Mailbox overview".bold());
            for s in rows {
                let when = chrono::DateTime::from_timestamp_millis(s.latest_ts)
                    .filter(|_| aida_core::mailbox::timestamp_is_known(s.latest_ts))
                    .map(|dt| humanize_relative(dt.with_timezone(&chrono::Utc)))
                    .unwrap_or_else(|| "unknown time".to_string());
                let unread = if s.unread > 0 {
                    format!("{} unread", s.unread).cyan().to_string()
                } else {
                    "all read".dimmed().to_string()
                };
                let urgent = if s.urgent_unread > 0 {
                    format!(
                        " {}",
                        format!(
                            "{} {} urgent",
                            crate::glyph(crate::glyphs::Glyph::Warning),
                            s.urgent_unread
                        )
                        .red()
                        .bold()
                    )
                } else {
                    String::new()
                };
                println!(
                    "  {:<14} {} total · {}{}  {}",
                    s.agent.yellow().bold(),
                    s.total,
                    unread,
                    urgent,
                    when.dimmed()
                );
            }
            if let Some(more) = more {
                println!("  {}", more.dimmed());
            }
            Ok(())
        }
        // A targeted read is deliberately non-consuming: unlike `inbox`, it
        // never advances a watermark or writes a receipt. trace:BUG-1297 | ai:codex
        // STORY-1843: every verb taking a message ID resolves against the
        // same logical snapshot the inbox lists (ruling on PR #2952 F1).
        // trace:STORY-1843 | ai:claude
        // trace:TASK-3074 | ai:codex
        MailboxCommand::Read { message_id, json } => {
            let book = crate::mailbox_view::addressable(project_root, store_root);
            // trace:STORY-4595 | ai:claude
            let msg = (book.resolve(message_id))
                .inspect_err(|e| archive_hint(project_root, message_id, e))?;
            let action = crate::mailbox_action::inspect(project_root, store_root, msg);
            if *json || crate::output_format_is_json() {
                println!(
                    "{}",
                    serde_json::to_string(&crate::mailbox_action::read_json(msg, &action))?
                );
            } else {
                print_mailbox_line(msg);
                println!(
                    "action: {}",
                    crate::mailbox_action::read_summary(msg, &action)
                );
            }
            Ok(())
        }
        MailboxCommand::Retract { message_id } => {
            let policy = mailbox_policy(project_root);
            if !policy.allow_retract {
                anyhow::bail!("mailbox retract is disabled by [mailbox] allow_retract = false");
            }
            let book = crate::mailbox_view::addressable(project_root, store_root);
            let msg = book.resolve(message_id)?;
            if msg.deleted {
                anyhow::bail!("message {} is deleted", message_id);
            }
            ensure_mailbox_mutation_allowed(msg)?;
            book.ensure_writable_here(msg, "retract")?;
            let marker = Message {
                retracted: true,
                body: String::new(),
                ..msg.clone()
            };
            mailbox_store::write_message_marker(project_root, &marker)?;
            println!(
                "{} retracted {}",
                crate::glyph(crate::glyphs::Glyph::Mailbox).green(),
                msg.id.cyan()
            );
            Ok(())
        }
        MailboxCommand::Delete { message_id } => {
            let policy = mailbox_policy(project_root);
            if !policy.allow_delete {
                anyhow::bail!("mailbox delete is disabled by [mailbox] allow_delete = false");
            }
            let book = crate::mailbox_view::addressable(project_root, store_root);
            let msg = book.resolve(message_id)?;
            ensure_mailbox_mutation_allowed(msg)?;
            book.ensure_writable_here(msg, "delete")?;
            let marker = Message {
                deleted: true,
                retracted: false,
                body: String::new(),
                ..msg.clone()
            };
            mailbox_store::write_message_marker(project_root, &marker)?;
            println!(
                "{} deleted {}",
                crate::glyph(crate::glyphs::Glyph::Mailbox).green(),
                msg.id.cyan()
            );
            Ok(())
        }
        MailboxCommand::Archive {
            message_id,
            older_than,
            read_only,
            agent,
        } => {
            if older_than.is_some() && !*read_only {
                anyhow::bail!("mailbox archive --older-than requires --read-only");
            }
            match (message_id.as_deref(), older_than.as_deref()) {
                (Some(id), None) => {
                    let book = crate::mailbox_view::addressable(project_root, store_root);
                    let msg = book.resolve(id)?;
                    if msg.deleted {
                        anyhow::bail!("message {id} is deleted");
                    }
                    if msg.archived {
                        println!(
                            "{} message {} is already archived",
                            crate::glyph(crate::glyphs::Glyph::Mailbox).dimmed(),
                            msg.id.cyan()
                        );
                        return Ok(());
                    }
                    book.ensure_writable_here(msg, "archive")?;
                    // An own-audience record's read state is the logical
                    // view's (a per-ID receipt or a legacy watermark); any
                    // other inbox is inspected over this checkout.
                    let own_read = match (book.record(&msg.id), agent) {
                        (Some(record), None) => Some(
                            crate::mailbox_view::ReadState::of(record)
                                != crate::mailbox_view::ReadState::Unread,
                        ),
                        _ => None,
                    };
                    let who_list: Vec<String> = match agent {
                        Some(a) => vec![a.clone()],
                        None => inbox_identities(),
                    };
                    let read = match own_read {
                        Some(read) => read,
                        None => message_read_by_all_selected_visible_identities(
                            msg,
                            book.messages(),
                            &mailbox_store::ReadEvidence::load(project_root)?,
                            &who_list,
                        ),
                    };
                    if !read {
                        anyhow::bail!(
                            "message {id} is unread or not visible to the selected inbox; read it before archiving"
                        );
                    }
                    let marker = Message {
                        archived: true,
                        ..msg.clone()
                    };
                    mailbox_store::write_message_marker(project_root, &marker)?;
                    println!(
                        "{} archived {}",
                        crate::glyph(crate::glyphs::Glyph::Mailbox).green(),
                        msg.id.cyan()
                    );
                    Ok(())
                }
                (None, Some(duration)) => {
                    archive_mailbox_older_than(project_root, store_root, agent.as_deref(), duration)
                }
                _ => anyhow::bail!(
                    "pass a message id or --older-than <duration> (for example: aida mailbox archive <id>)"
                ),
            }
        }
        MailboxCommand::Gc {
            older_than,
            agent,
            phantoms,
        } => {
            if *phantoms {
                // trace:TASK-1766 | ai:claude — explicit, reported cleanup.
                let report = archive_phantom_inboxes(store_root)?;
                for line in &report.lines {
                    println!("{line}");
                }
                println!(
                    "Archived {} phantom-recipient message(s); re-addressed {}.",
                    report.archived, report.readdressed
                );
                return Ok(());
            }
            archive_mailbox_older_than(project_root, store_root, agent.as_deref(), older_than)
        }
        MailboxCommand::Thread { thread_id } => {
            let book = crate::mailbox_view::addressable(project_root, store_root);
            let all = book.messages();
            let resolved_thread = resolve_mailbox_thread(all, thread_id, false)
                .inspect_err(|e| archive_hint(project_root, thread_id, e))?;
            let msgs = thread_view(&resolved_thread, all);
            if msgs.is_empty() {
                anyhow::bail!("thread {resolved_thread} exists but has no visible messages");
            }
            println!(
                "{} {}",
                format!("Thread {resolved_thread}").bold(),
                format!("({})", msgs.len()).dimmed()
            );
            for m in msgs {
                print_mailbox_line(m);
            }
            Ok(())
        }
        MailboxCommand::Sync { all_local_mail } => {
            // BUG-3033: with automatic copying off, the mail stays here unless the
            // person asks for it by name. trace:BUG-3033 | ai:claude
            // trace:BUG-3033 | ai:codex
            if !all_local_mail {
                if let Some(setting) = crate::mailbox_autosync_opt_out(project_root) {
                    anyhow::bail!(
                        "Automatic mail copying is off ({setting}), so copying all local mail \
                         into the store branch for publication on the next push requires \
                         `aida mailbox sync --all-local-mail`."
                    );
                }
            }
            // Digest the local layer into the git-canonical layer (orphan
            // store), then stage + commit it. Append-only/id-keyed, so this is
            // idempotent. The orphan branch is pushed by the normal store-sync
            // path (`aida db sync --push` / `aida pull`); this only advances it
            // locally. The same digest is auto-triggered (best-effort) at
            // session-end and drain-end via `maybe_digest_mailbox_best_effort`,
            // so a manual `mailbox sync` is rarely needed. trace:TASK-605
            // trace:STORY-493 | ai:claude
            let n = digest_mailbox_to_canonical(store_root, project_root)?;
            if n == 0 {
                println!(
                    "{} mailbox already in sync (nothing new to digest)",
                    crate::glyph(crate::glyphs::Glyph::Mailbox).dimmed()
                );
                return Ok(());
            }
            println!(
                "{} digested {} message(s) to the canonical store",
                crate::glyph(crate::glyphs::Glyph::Mailbox).green(),
                n.to_string().cyan(),
            );
            Ok(())
        }
    }
}

/// Resolve either an exact thread id or a message id/prefix naming that thread.
/// `--thread` retains support for starting a caller-named thread; the read-only
/// thread verb instead reports an unknown reference distinctly.
// trace:BUG-1297 | ai:codex
fn resolve_mailbox_thread(
    messages: &[aida_core::mailbox::Message],
    query: &str,
    allow_new: bool,
) -> Result<String> {
    if messages.iter().any(|m| m.thread_id == query) {
        return Ok(query.to_string());
    }
    match resolve_mailbox_message(messages, query) {
        Ok(message) => Ok(message.thread_id.clone()),
        // BUG-1297: match the TYPE, not the wording. The previous
        // `error.to_string().contains("ambiguous")` meant rewording that bail
        // message rerouted an ambiguous prefix into the allow_new arm below,
        // silently creating a detached thread. trace:BUG-1297 | ai:claude
        Err(error)
            if matches!(
                error.downcast_ref::<crate::MailboxResolveFailure>(),
                Some(crate::MailboxResolveFailure::AmbiguousPrefix { .. })
            ) =>
        {
            Err(error)
        }
        Err(_) if allow_new => Ok(query.to_string()),
        Err(_) => anyhow::bail!("no such mailbox message or thread: {query}"),
    }
}

// trace:STORY-4595 | ai:claude
/// One line on error output for an ID that is not found, when this project
/// has an archive folder; stdout and the error itself stay as they are.
fn archive_hint(project_root: &std::path::Path, id: &str, error: &anyhow::Error) {
    let ambiguous = matches!(
        error.downcast_ref::<crate::MailboxResolveFailure>(),
        Some(crate::MailboxResolveFailure::AmbiguousPrefix { .. })
    );
    if let Some(line) = (!ambiguous)
        .then(|| mailbox_purge::archive_hint(project_root, id))
        .flatten()
    {
        eprintln!("{line}");
    }
}

// trace:TASK-1250 | ai:codex
fn read_send_body(
    body: Option<&str>,
    body_file: Option<&std::path::Path>,
    stdin: bool,
) -> Result<String> {
    match (body, body_file, stdin) {
        (Some(body), None, false) => Ok(body.to_string()),
        (None, Some(path), false) => std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read --body-file {}: {e}", path.display())),
        (None, None, true) => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| anyhow::anyhow!("failed to read mailbox body from stdin: {e}"))?;
            Ok(buf)
        }
        (None, None, false) => anyhow::bail!(
            "provide exactly one mailbox body source; valid forms: `aida mailbox send <BODY>`, `aida mailbox send --body-file <PATH>`, or `aida mailbox send --stdin`"
        ),
        _ => anyhow::bail!(
            "choose exactly one mailbox body source; valid forms: `aida mailbox send <BODY>`, `aida mailbox send --body-file <PATH>`, or `aida mailbox send --stdin`"
        ),
    }
}

/// `aida mailbox retention activate --dry-run`: the read-only QC1 report.
// trace:STORY-1843 | ai:claude
#[cfg(unix)]
fn print_retention_report(project_root: &std::path::Path, json: bool) -> Result<()> {
    // trace:TASK-3918 | ai:claude
    let report = crate::agent_registry_root::with_leftover_scope(project_root, None, |scope| {
        aida_core::mailbox_lifecycle::activation::dry_run_report(project_root, scope)
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("Mail retention activation (dry run; nothing is recorded)");
    for line in retention_record_lines(&report) {
        println!("  {line}");
    }
    if report.hosts.is_empty() {
        println!("  no AIDA mail writers are running");
    }
    for host in &report.hosts {
        let verdict = match &host.verdict {
            aida_core::mailbox_lifecycle::activation::HostVerdict::Admitting => {
                "takes a write permit".to_string()
            }
            aida_core::mailbox_lifecycle::activation::HostVerdict::Unverified { why } => {
                format!("not known to take a write permit: {why}")
            }
        };
        println!("  pid {:>7}  {}  ({verdict})", host.pid, host.command);
        // trace:BUG-2424 | ai:codex
        if matches!(
            &host.verdict,
            aida_core::mailbox_lifecycle::activation::HostVerdict::Unverified { .. }
        ) {
            if let Ok(cgroup) = std::fs::read_to_string(format!("/proc/{}/cgroup", host.pid)) {
                if let Some(line) = retention_service_hint(&cgroup) {
                    println!("    {line}");
                }
            }
        }
    }
    if let Some(why) = &report.scan_incomplete {
        println!("  the process scan is incomplete: {why}");
    }
    for line in retention_leftover_lines(&report.leftovers) {
        println!("  {line}");
    }
    if report.would_record {
        println!("Every running mail writer takes a write permit; activation would be recorded.");
    } else {
        println!(
            "Not every mail writer is known to take a write permit; activation would NOT be \
             recorded. Restart the listed processes on this build, then re-run."
        );
    }
    Ok(())
}

// The innermost service owns the writer; user@UID.service is the manager,
// not a writer's service. Read-only /proc evidence never grants activation.
// trace:BUG-2424 | ai:codex
#[cfg(unix)]
fn retention_service_hint(cgroup: &str) -> Option<String> {
    let unit = cgroup.lines().find_map(|line| {
        let path = line.splitn(3, ':').nth(2)?;
        path.split('/').rev().find(|name| {
            name.ends_with(".service")
                && !name.starts_with("user@")
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.@:\\".contains(&b))
        })
    })?;
    // Only AIDA's own watcher units get a restart command: restarting a
    // foreign service (tmux, code-server, a terminal server) would kill every
    // session it hosts, so its owner decides.
    // trace:BUG-2424 | ai:claude
    if !unit.starts_with("aida-mail-wake-") {
        return Some(format!(
            "runs under systemd unit {unit}; that service's owner must restart it"
        ));
    }
    let quoted = if unit.contains('\\') {
        format!("'{unit}'")
    } else {
        unit.to_string()
    };
    let scope = if cgroup.lines().any(|line| line.contains("/user.slice/")) {
        " --user"
    } else {
        ""
    };
    Some(format!(
        "systemd unit {unit}; restart with `systemctl{scope} restart {quoted}`"
    ))
}

/// The report's lines about the recorded activation. A record made by
/// another source build is named as such, so an operator who already
/// activated knows to activate again after a promote or rollback (R3-F4).
// trace:STORY-1843 | ai:claude
#[cfg(unix)]
pub(crate) fn retention_record_lines(
    report: &aida_core::mailbox_lifecycle::activation::ActivationReport,
) -> Vec<String> {
    let this = report
        .this_build
        .as_deref()
        .unwrap_or("a build that names no source");
    match (&report.recorded_by_other_build, report.recorded) {
        (_, true) => vec![format!("recorded activation: yes (by this build, {this})")],
        (Some(other), false) => vec![
            format!(
                "recorded activation: no (one is recorded, by a different build: {other}; \
                 this is {this})"
            ),
            "re-run `aida mailbox retention activate` with this build to record it again"
                .to_string(),
        ],
        (None, false) => vec!["recorded activation: no".to_string()],
    }
}

/// The report's lines about mailbox tombs and other creation/reuse
/// leftovers. A tomb holding mail is never removed by AIDA.
// trace:TASK-b6b1278890774ef993d2ebc327862470-052 | ai:claude
#[cfg(unix)]
pub(crate) fn retention_leftover_lines(
    leftovers: &aida_core::mailbox_lifecycle::leftovers::Leftovers,
) -> Vec<String> {
    let mut lines: Vec<String> = leftovers
        .stranded_tombs
        .iter()
        .map(|tomb| {
            format!(
                "stranded mail: {} holds entries written after a retirement; move them out by \
                 hand, then `aida agent gc` removes it",
                tomb.display()
            )
        })
        .collect();
    // trace:TASK-b6b1278890774ef993d2ebc327862470-075 | ai:claude
    lines.extend(leftovers.corrupt.iter().map(|aside| {
        format!(
            "damaged era-marker aside: {} could not be read as a marker; inspect it and \
             remove it by hand",
            aside.display()
        )
    }));
    if !leftovers.reapable.is_empty() {
        lines.push(format!(
            "{} leftover(s) from mailbox creation or reuse; `aida agent gc` removes them",
            leftovers.reapable.len()
        ));
    }
    // trace:TASK-3918 | ai:claude
    if !leftovers.held.is_empty() {
        lines.push(format!(
            "{} leftover(s) kept: their owner is live or cannot be proven gone; \
             `aida agent gc` reports each one",
            leftovers.held.len()
        ));
    }
    lines
}

#[cfg(not(unix))]
fn print_retention_report(_project_root: &std::path::Path, _json: bool) -> Result<()> {
    anyhow::bail!("mail retention is only available on Unix")
}

/// `aida mailbox retention activate`: re-run the report and record the
/// activation only when it shows every writer taking a permit. The caller
/// checked for a human at a terminal.
// trace:STORY-1843 | ai:claude
#[cfg(unix)]
fn record_retention_activation(project_root: &std::path::Path, json: bool) -> Result<()> {
    let report = crate::agent_registry_root::with_leftover_scope(project_root, None, |scope| {
        aida_core::mailbox_lifecycle::activation::record(project_root, scope)
    })
    .map_err(|e| anyhow::anyhow!("mail retention activation could not be recorded: {e}"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.recorded {
        println!(
            "Mail retention activation recorded: every running mail writer takes a write permit."
        );
    }
    if !report.recorded {
        if !json {
            print_retention_report(project_root, false)?;
        }
        anyhow::bail!(
            "mail retention activation was NOT recorded: not every mail writer is known to take \
             a write permit"
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn record_retention_activation(_project_root: &std::path::Path, _json: bool) -> Result<()> {
    anyhow::bail!("mail retention is only available on Unix")
}

/// `aida mailbox retention prune`: drop the registrations of worktrees
/// deleted from disk, so the mail view stops reporting them as missing.
// trace:TASK-b6b1278890774ef993d2ebc327862470-118 | ai:claude
fn print_retention_prune(
    project_root: &std::path::Path,
    include_locked: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    use crate::mail_retention::PruneOutcome;
    let rows = crate::mail_retention::prune_removed_sources(project_root, include_locked, dry_run)?;
    if json {
        let rows: Vec<_> = rows
            .iter()
            .map(|(source, outcome)| {
                serde_json::json!({
                    "path": source.path,
                    "locked": source.locked,
                    "outcome": match outcome {
                        PruneOutcome::Dropped if dry_run => "would-drop",
                        PruneOutcome::Dropped => "dropped",
                        PruneOutcome::KeptLocked => "kept-locked",
                        PruneOutcome::Declined => "declined",
                    },
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dry_run": dry_run,
                "removed_worktrees": rows,
            }))?
        );
        return Ok(());
    }
    if rows.is_empty() {
        println!("No deleted worktree is still registered; nothing to prune.");
        return Ok(());
    }
    let mut kept_locked = 0;
    for (source, outcome) in &rows {
        let verdict = match outcome {
            PruneOutcome::Dropped if dry_run => "would drop",
            PruneOutcome::Dropped => "dropped",
            PruneOutcome::KeptLocked => {
                kept_locked += 1;
                "kept (locked)"
            }
            PruneOutcome::Declined => "kept (could not be cleared safely)",
        };
        println!("  {verdict:<34} {}", source.path.display());
    }
    if kept_locked > 0 {
        println!(
            "{kept_locked} locked worktree(s) kept. If they were deleted on purpose, re-run \
             with --include-locked."
        );
    }
    if dry_run {
        println!("Dry run; nothing was dropped.");
    }
    Ok(())
}

/// What `aida mailbox gc --phantoms` did: counts plus one line per message.
// trace:TASK-1766 | ai:claude
#[derive(Debug, Default)]
pub(crate) struct PhantomGcReport {
    pub archived: usize,
    pub readdressed: usize,
    pub lines: Vec<String>,
}

/// Archive live mail addressed to a phantom recipient — a junk shape `--to`
/// refuses, a commit SHA, or an `@mention` notice for a handle that is no known
/// person, role or agent. A recipient that is only whitespace-padded around a
/// deliverable id is re-addressed to that id (archive + a copy) rather than
/// lost: a known id under its stored spelling, and direct (non-mention) mail
/// to an unknown id under the trimmed id, since `--to` itself would have sent
/// it there. A known identity is never read as a SHA, so an agent named like
/// `cafe1234` keeps its mail.
// trace:TASK-1766 | ai:antigravity
// trace:TASK-1766 | ai:claude
// trace:TASK-1955 | ai:claude (TASK-1918)
pub(crate) fn archive_phantom_inboxes(store_root: &std::path::Path) -> Result<PhantomGcReport> {
    archive_phantom_inboxes_for(store_root, &crate::inbox_identities())
}

/// [`archive_phantom_inboxes`] judged against `readers`, this machine's inbox
/// identities. Re-addressing a case variant has a defined precedence: a
/// spelling a local reader reads under, or the roster's own spelling, is never
/// moved, and any other variant moves to a local reader's spelling before the
/// roster's first-registered one. So team.toml `Joe` with `USER=joe` keeps
/// `joe` mail readable here, and mail to `Joe` stays where every machine
/// agrees it belongs.
// trace:TASK-1955 | ai:claude (TASK-2122)
pub(crate) fn archive_phantom_inboxes_for(
    store_root: &std::path::Path,
    readers: &[String],
) -> Result<PhantomGcReport> {
    use aida_core::mailbox::{merge_dedup, Message, Recipient};
    use anyhow::Context as _;

    let project_root = store_root.parent().unwrap_or(store_root);
    let own = crate::mailbox_view::own_audience_in(project_root);
    let local = mailbox_store::read_local_messages(project_root)?;
    let canonical = mailbox_store::read_canonical_messages(store_root)?;
    let merged = own.owned_merge(&local, &canonical); // trace:BUG-2839 | ai:claude
    let known = crate::known_mailbox_recipients(store_root);

    let mut report = PhantomGcReport::default();
    for msg in merged {
        if msg.deleted || msg.archived {
            continue;
        }
        let Recipient::Agent(ref r) = msg.to else {
            continue;
        };
        let trimmed = r.trim();
        let roster_spelling = known.get(&trimmed.to_lowercase()).cloned();
        let known_spelling = roster_spelling.clone().map(|k| {
            readers
                .iter()
                .find(|r| r.eq_ignore_ascii_case(&k))
                .cloned()
                .unwrap_or(k)
        });
        // The roster wins over the SHA shape. trace:TASK-1955 | ai:claude (TASK-1918)
        let junk = trimmed.is_empty()
            || aida_core::mailbox::recipient_id_rejection(trimmed).is_some()
            || (known_spelling.is_none() && aida_core::mailbox::looks_like_hex_sha(trimmed));
        let unknown_mention =
            msg.body.starts_with("You were mentioned on ") && known_spelling.is_none();
        let padded = r != trimmed;
        // Mail stored to a known id in another spelling (`ADVISOR`, as MCP
        // send_message wrote before TASK-1928) reaches no inbox: `addressed_to`
        // is exact. trace:TASK-1955 | ai:claude (TASK-2085)
        // Mail already under the roster spelling is never moved: another
        // machine's reader spelling would only move it back.
        // trace:TASK-1955 | ai:claude (TASK-2122)
        let misspelled = known_spelling.as_deref().is_some_and(|k| k != trimmed)
            && roster_spelling.as_deref() != Some(trimmed)
            && !readers.iter().any(|r| r == trimmed);
        if !(padded || misspelled || junk || unknown_mention) {
            continue;
        }
        let readdress_to =
            (!junk && !unknown_mention).then(|| known_spelling.unwrap_or_else(|| trimmed.into()));
        if let Some(target) = &readdress_to {
            let copy = Message {
                id: format!("{}-readdressed", msg.id),
                to: Recipient::Agent(target.clone()),
                ..msg.clone()
            };
            mailbox_store::write_message(project_root, &copy)?;
            report.readdressed += 1;
            report
                .lines
                .push(format!("re-addressed {} '{r}' -> '{target}'", msg.id));
        } else {
            report.archived += 1;
            report.lines.push(format!("archived {} to '{r}'", msg.id));
        }
        let id = msg.id.clone();
        let marker = Message {
            archived: true,
            ..msg
        };
        mailbox_store::write_message_marker(project_root, &marker)
            .with_context(|| format!("archiving phantom-recipient message {id}"))?;
    }
    Ok(report)
}

/// `aida mailbox list --stranded`: recipients with unread mail that match no
/// known identity.
// trace:BUG-679 trace:TASK-4015 | ai:claude
pub(crate) fn stranded_rows(
    project_root: &std::path::Path,
    merged: &[aida_core::mailbox::Message],
    evidence: &mailbox_store::ReadEvidence,
) -> Vec<aida_core::mailbox::StrandedRecipient> {
    let known = crate::known_mail_keys(project_root);
    aida_core::mailbox::stranded_recipients_read_by(
        merged,
        |r| known.contains(&crate::mail_key(r)),
        |r, m| evidence.read_by(r, m),
    )
}

// trace:TASK-1211 | ai:codex
fn archive_mailbox_older_than(
    project_root: &std::path::Path,
    store_root: &std::path::Path,
    agent: Option<&str>,
    duration: &str,
) -> Result<()> {
    use aida_core::mailbox::{archive_candidates, inbox_for, merge_dedup, Message};

    // trace:TASK-1509 | ai:claude
    let age = crate::queue_cmd::parse_lookback(duration, "--older-than")?;
    let cutoff = (chrono::Utc::now() - age).timestamp_millis();
    let local = mailbox_store::read_local_messages(project_root)?;
    let canonical = mailbox_store::read_canonical_messages(store_root)?;
    let own = crate::mailbox_view::own_audience_in(store_root.parent().unwrap_or(project_root));
    let merged = own.owned_merge(&local, &canonical); // trace:BUG-2839 | ai:claude
    let who_list: Vec<String> = match agent {
        Some(a) if !own.permits_session_key(a) => {
            anyhow::bail!("`{a}` is not this session's inbox")
        }
        Some(a) => vec![a.to_string()],
        None => own.keys().map(str::to_string).collect(),
    };

    // Receipts are listed once for every identity, not once per message.
    let evidence = mailbox_store::ReadEvidence::load(project_root)?;
    let mut by_id: std::collections::BTreeMap<String, Message> = std::collections::BTreeMap::new();
    for who in &who_list {
        // Every message counts as a candidate by age; whether it was read
        // (receipt or watermark) is checked per selected identity below.
        for m in archive_candidates(inbox_for(who, &merged), Some(i64::MAX), cutoff) {
            if !message_read_by_all_selected_visible_identities(m, &merged, &evidence, &who_list) {
                continue;
            }
            by_id.entry(m.id.clone()).or_insert_with(|| m.clone());
        }
    }

    if by_id.is_empty() {
        println!(
            "{} no read mailbox messages older than {} to archive",
            crate::glyph(crate::glyphs::Glyph::Mailbox).dimmed(),
            duration
        );
        return Ok(());
    }

    let count = by_id.len();
    for msg in by_id.into_values() {
        let marker = Message {
            archived: true,
            ..msg
        };
        mailbox_store::write_message_marker(project_root, &marker)?;
    }
    println!(
        "{} archived {} read mailbox message(s) older than {}",
        crate::glyph(crate::glyphs::Glyph::Mailbox).green(),
        count.to_string().cyan(),
        duration
    );
    Ok(())
}

/// The `mailbox list` overview as it is counted: seat reads first, then
/// each agent's summary. Prints nothing.
// trace:BUG-2986 | ai:claude
pub(crate) fn list_summaries(
    project_root: &std::path::Path,
    store_root: &std::path::Path,
    merged: &[aida_core::mailbox::Message],
    known_agents: &[String],
) -> Result<(
    Vec<aida_core::mailbox::AgentMailSummary>,
    bool,
    mailbox_store::ReadEvidence,
)> {
    let roles = protected_roles(known_agents);
    let (mut reads, mut partial) =
        mailbox_store::seat_reads(project_root, store_root, merged, &roles);
    // The other rows get their full reading time. trace:BUG-2986 | ai:claude
    let evidence = mailbox_store::ReadEvidence::load(project_root)?;
    partial |= evidence.add_handle_reads(project_root, merged, &mut reads);
    let summaries = aida_core::mailbox::agent_summaries_read_by(
        merged,
        &evidence.watermarks,
        known_agents.iter().map(String::as_str),
        |agent, m| evidence.list_read_by(agent, m, &reads),
    );
    Ok((summaries, partial, evidence))
}

use aida_core::mailbox::AgentMailSummary as Summary;

// trace:STORY-4555 | ai:codex
pub(crate) fn list_json(summaries: &[Summary], incomplete: bool) -> String {
    #[derive(serde::Serialize)]
    struct List<'a> {
        schema: u8,
        incomplete: bool,
        recipients: Vec<Row<'a>>,
    }
    #[derive(serde::Serialize)]
    struct Row<'a> {
        recipient: &'a str,
        total: usize,
        unread: usize,
        urgent: usize,
        latest: Option<i64>,
        unread_ids: &'a [String],
        urgent_ids: &'a [String],
    }
    let recipients = summaries
        .iter()
        .map(|s| Row {
            recipient: &s.agent,
            total: s.total,
            unread: s.unread,
            urgent: s.urgent_unread,
            latest: aida_core::mailbox::timestamp_is_known(s.latest_ts).then_some(s.latest_ts),
            unread_ids: &s.unread_ids,
            urgent_ids: &s.urgent_ids,
        })
        .collect();
    serde_json::to_string(&List {
        schema: 1,
        incomplete,
        recipients,
    })
    .expect("mailbox summaries serialize to JSON")
}

/// The mail keys of the live registered agents; `None` when the registry
/// folder cannot be read, so the list cannot be complete.
// trace:BUG-2986 | ai:claude
fn live_agents(root: &std::path::Path) -> Option<std::collections::HashSet<String>> {
    std::fs::read_dir(crate::agent_registry::agents_dir(root)).ok()?;
    let rows = crate::agent_registry::load_live_identity_entries(root).into_iter();
    Some(
        rows.filter_map(|e| e.name.as_deref().map(crate::mail_key))
            .collect(),
    )
}

/// The roles the short list never hides: the role files and the built-in
/// roles, as mail keys.
// trace:BUG-2986 | ai:claude
fn protected_roles(names: &[String]) -> std::collections::HashSet<String> {
    let mut keys: std::collections::HashSet<_> = names.iter().map(|n| crate::mail_key(n)).collect();
    keys.extend(crate::AGENT_ROLES.iter().map(|r| crate::mail_key(r)));
    keys
}

/// At a terminal the list leaves out recipients whose newest mail has a known
/// time a week old or older and who are no role, seat, person, operator or
/// live agent, and counts them in one line. `live: None` leaves out nothing.
// trace:BUG-2986 | ai:claude
fn short_list<'a>(
    rows: &'a [Summary],
    roles: &std::collections::HashSet<String>,
    live: Option<&std::collections::HashSet<String>>,
    operator: &std::collections::HashSet<String>,
    now: chrono::DateTime<chrono::Utc>,
) -> (Vec<&'a Summary>, Option<String>) {
    let Some(live) = live else {
        return (rows.iter().collect(), None);
    };
    let week = (now - chrono::Duration::days(7)).timestamp_millis();
    let (left, shown): (Vec<_>, Vec<_>) = rows.iter().partition(|s| {
        let key = crate::mail_key(&s.agent);
        aida_core::mailbox::timestamp_is_known(s.latest_ts)
            && s.latest_ts <= week
            && !roles.contains(&key)
            && !key.starts_with("seat:")
            && !key.starts_with("person:")
            && !operator.contains(&key)
            && !live.contains(&key)
    });
    let line = (!left.is_empty()).then(|| {
        let unread: usize = left.iter().map(|s| s.unread).sum();
        let urgent: usize = left.iter().map(|s| s.urgent_unread).sum();
        format!(
            "{} more recipients without new mail for 7 days ({unread} unread, {urgent} urgent). \
             All of them: aida mailbox list | less",
            left.len()
        )
    });
    (shown, line)
}

/// Say on stderr when an inspection's read evidence is partial, so a count
/// that may include read mail is never shown as exact.
// trace:STORY-1843 | ai:claude
fn warn_partial_evidence(evidence: &mailbox_store::ReadEvidence) {
    if evidence.partial() {
        eprintln!(
            "{} {}",
            crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
            mailbox_store::PARTIAL_EVIDENCE_NOTE
        );
    }
}

// trace:TASK-1211 | ai:codex
fn message_read_by_all_selected_visible_identities(
    msg: &aida_core::mailbox::Message,
    messages: &[aida_core::mailbox::Message],
    evidence: &mailbox_store::ReadEvidence,
    identities: &[String],
) -> bool {
    let mut visible_to_any = false;
    for who in identities {
        if !aida_core::mailbox::inbox_for(who, messages)
            .iter()
            .any(|m| m.id == msg.id)
        {
            continue;
        }
        visible_to_any = true;
        if !evidence.read_by(who, msg) {
            return false;
        }
    }
    visible_to_any
}

/// The ambient notice for an own-audience view: the unread summary, plus a
/// line when the view is partial. Empty (a safe hook no-op) only when the
/// view is complete and nothing is unread.
// trace:STORY-1843 | ai:claude
pub(crate) fn notice_text(
    view: &crate::mailbox_view::OwnMail,
    identities: &[String],
    cap: usize,
) -> String {
    let unread: Vec<aida_core::mailbox::Message> = view.unread().into_iter().cloned().collect();
    let summary = aida_core::mailbox::build_notice(
        identities.iter().map(String::as_str),
        &unread,
        &std::collections::HashMap::new(),
        cap,
    );
    let mut out = String::new();
    if !summary.is_empty() {
        out.push_str(&render_mailbox_notice(&summary, identities));
    }
    if let Some(note) = view.partial_note() {
        out.push_str(&format!(
            "📬 {note}. `aida mailbox inbox` shows what could be read.\n"
        ));
    }
    out
}

/// Publish receipts only after successful output, then acknowledge precisely
/// the hellos whose message receipts are durable. Also retries handshake reply
/// failures on a later read of an already acknowledged hello.
// trace:BUG-2641 | ai:codex
pub(crate) fn finish_inbox_read(
    output: &mut impl std::io::Write,
    project_root: &std::path::Path,
    store_root: &std::path::Path,
    plan: Option<aida_core::mailbox_lifecycle::ack::AckPlan>,
    shown: &[&aida_core::mailbox_logical::SnapshotRecord],
    current: impl FnOnce() -> aida_core::mailbox_logical::ResolvedAudience,
) -> Result<Vec<String>> {
    output.flush().context("writing the inbox")?;
    let mut published = std::collections::HashSet::new();
    if let Some(plan) = plan {
        // Re-resolve authority after output, before acquiring locks.
        let committed = crate::mailbox_view::commit_ack(project_root, plan, &current())
            .map_err(|e| anyhow::anyhow!(
                "the mail above was shown, but recording it as read did not finish: {e:#}; run `aida mailbox inbox` again to show and record what is still unrecorded"
            ))?;
        published.extend(committed.by_key.values().flatten().cloned());
    }
    let hellos: Vec<_> = shown
        .iter()
        .filter(|r| {
            published.contains(&r.message.id)
                || matches!(
                    r.read,
                    aida_core::mailbox_logical::ReadEvidence::Acknowledged { .. }
                )
        })
        .map(|r| &r.message)
        .collect();
    Ok(crate::advisor_handshake::ack_hellos(
        project_root,
        store_root,
        &hellos,
        chrono::Utc::now(),
    ))
}

/// The rows an own-audience inbox shows, in display order: archived (newest
/// first), unread only (oldest first), or the default view — every unread
/// message newest first, then the `recent_read_tail` newest read ones (a
/// legacy-watermark read counts as read here and is labelled).
// trace:STORY-1843 | ai:claude
pub(crate) fn select_inbox_rows(
    records: &[aida_core::mailbox_logical::SnapshotRecord],
    archived: bool,
    unread: bool,
    recent_read_tail: usize,
) -> Vec<&aida_core::mailbox_logical::SnapshotRecord> {
    use crate::mailbox_view::ReadState;
    let newest_first = |rows: &mut Vec<&aida_core::mailbox_logical::SnapshotRecord>| {
        rows.sort_by(|a, b| {
            b.message
                .timestamp
                .cmp(&a.message.timestamp)
                .then_with(|| a.message.id.cmp(&b.message.id))
        })
    };
    if archived {
        let mut rows: Vec<_> = records.iter().filter(|r| r.message.archived).collect();
        newest_first(&mut rows);
        return rows;
    }
    let live = records.iter().filter(|r| !r.message.archived);
    let (mut new, mut read): (Vec<_>, Vec<_>) =
        live.partition(|r| ReadState::of(r) == ReadState::Unread);
    if unread {
        // `records` is already oldest first.
        return new;
    }
    newest_first(&mut new);
    newest_first(&mut read);
    read.truncate(recent_read_tail);
    new.extend(read);
    new
}

/// `aida mailbox inbox --agent <someone else>`: a read-only inspection of an
/// inbox this process does not hold. It reads the source-local layers (this
/// checkout plus the canonical store) the way the pre-STORY-1843 inbox did,
/// never marks anything, and says so.
// trace:STORY-1843 | ai:claude
fn inspect_inbox(
    merged: &[aida_core::mailbox::Message],
    who: &str,
    archived: bool,
    unread: bool,
    recent_read_tail: usize,
    no_limit: bool,
    project_root: &std::path::Path,
) -> Result<()> {
    use aida_core::mailbox::{default_inbox_view_read_by, inbox_for, Message};
    // trace:STORY-1843 | ai:claude — a receipt in any worktree is a read.
    let evidence = mailbox_store::ReadEvidence::load(project_root)?;
    let mut rows: Vec<&Message> = if archived {
        inbox_for(who, merged)
            .into_iter()
            .filter(|m| m.archived)
            .collect()
    } else if unread {
        inbox_for(who, merged)
            .into_iter()
            .filter(|m| !m.archived && !evidence.read_by(who, m))
            .collect()
    } else {
        default_inbox_view_read_by(
            inbox_for(who, merged),
            |m| evidence.read_by(who, m),
            recent_read_tail,
        )
    };
    if archived {
        rows.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
    }
    let left_out = keep_newest_unread(
        &mut rows,
        archived || no_limit,
        |m| !evidence.read_by(who, m),
        |m| m.timestamp,
    );
    warn_partial_evidence(&evidence);
    println!(
        "{} {}",
        format!("Inspecting {who}").bold(),
        format!(
            "({}; not one of your inboxes — read-only, this checkout and the store only, nothing marked)",
            rows.len()
        )
        .dimmed()
    );
    for m in rows {
        print_mailbox_line(m);
    }
    print_left_out(left_out);
    Ok(())
}

/// How many unread messages one inbox call shows: a session keeps only part
/// of a long output, and what it did not see must not count as read.
// trace:BUG-3040 | ai:claude
const UNREAD_PER_CALL: usize = 50;

/// Drop all but the newest [`UNREAD_PER_CALL`] unread rows, keeping the order
/// of the view and its read rows. Returns how many were dropped.
// trace:BUG-3040 | ai:claude
fn keep_newest_unread<T>(
    rows: &mut Vec<T>,
    no_limit: bool,
    unread: impl Fn(&T) -> bool,
    sent_at: impl Fn(&T) -> i64,
) -> usize {
    if no_limit {
        return 0;
    }
    let mut new: Vec<usize> = (0..rows.len()).filter(|&i| unread(&rows[i])).collect();
    new.sort_by_key(|&i| std::cmp::Reverse(sent_at(&rows[i])));
    let dropped: std::collections::HashSet<_> = new.into_iter().skip(UNREAD_PER_CALL).collect();
    let mut index = 0..;
    rows.retain(|_| !dropped.contains(&index.next().unwrap()));
    dropped.len()
}

fn print_left_out(count: usize) {
    if count > 0 {
        println!("  {count} older unread not shown; `--no-limit` shows all");
    }
}

/// The recipient a reply without `--to` goes to. A parent sent from a named
/// seat is answered to that seat and nowhere else: its live holder, else
/// queued for the seat's next holder. It never falls through to the
/// sender's role, which would fan the reply out to the whole role cohort.
/// A parent with no sender seat goes to its sender's role, else its id, the
/// first that resolves. Returns the address used and its resolution.
// trace:STORY-2745 | ai:claude
pub(crate) fn resolve_reply_recipient(
    directory: &crate::mailbox_resolver::RecipientDirectory,
    parent: &aida_core::mailbox::Message,
    queue_for_role: bool,
) -> Result<(String, crate::mailbox_resolver::ResolvedRecipient)> {
    let candidates = reply_candidates(parent);
    if let Some(seat) = candidates.first().filter(|t| t.starts_with("seat:")) {
        let resolved = match directory.resolve_send(seat, queue_for_role) {
            Ok(resolved) => resolved,
            Err(_) => {
                eprintln!("{seat} has no live holder; the reply is queued for its next holder");
                crate::mailbox_resolver::RecipientDirectory::queued_for_seat(seat)
            }
        };
        return Ok((seat.clone(), resolved));
    }
    let mut refusals = Vec::new();
    for target in candidates {
        match directory.resolve_send(&target, queue_for_role) {
            Ok(resolved) => return Ok((target, resolved)),
            Err(e) => refusals.push(format!("{target}: {e:#}")),
        }
    }
    anyhow::bail!(
        "reply refused: the sender of {} is not reachable ({}); pass --to",
        parent.id,
        refusals.join("; ")
    )
}

/// PURE: the reply addresses for `parent`, in order: its sender's seat, its
/// sender's role, its sender id.
// trace:STORY-2745 | ai:claude
pub(crate) fn reply_candidates(parent: &aida_core::mailbox::Message) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let seat = parent
        .from_seat
        .as_deref()
        .and_then(aida_core::mailbox_identity::seat_address);
    for target in [seat, parent.from_role.clone(), Some(parent.from.clone())]
        .into_iter()
        .flatten()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
    {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(&target)) {
            out.push(target);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command, MailboxCommand};
    use aida_core::mailbox::Recipient;
    use clap::Parser;

    // trace:STORY-4555 | ai:codex
    #[test]
    fn story4555_json_command_is_read_only() {
        use crate::mailbox_view::tests::{mail, mail_repo};
        use std::path::{Path, PathBuf};
        fn files(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
            let mut out = std::collections::BTreeMap::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.extend(files(&path));
                } else {
                    out.insert(path.clone(), std::fs::read(path).unwrap());
                }
            }
            out
        }
        let r = mail_repo();
        std::fs::create_dir_all(r.store.join("objects")).unwrap();
        let msg = mail("a", "lane-x", 1700000000000, true);
        mailbox_store::write_message(&r.main, &msg).unwrap();
        mailbox_store::record_seen(&r.main, "lane-x", &["other"]).unwrap();
        let dir = mailbox_store::mailbox_dir(&r.main);
        let before = files(&dir);
        for flags in [&["--json"][..], &["--format", "json"]] {
            let output = std::process::Command::new(crate::test_exec::matching_aida_cli())
                .current_dir(&r.main)
                .env_clear()
                .args(["mailbox", "list"])
                .args(flags)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(stdout.lines().count(), 1);
            serde_json::from_str::<serde_json::Value>(&stdout).unwrap();
            let partial =
                String::from_utf8_lossy(&output.stderr).contains("partial read evidence:");
            assert_eq!(
                stdout.trim_end(),
                concat!(
                    r#"{"schema":1,"incomplete":false,"recipients":[{"recipient":"lane-x","#,
                    r#""total":1,"unread":1,"urgent":1,"latest":1700000000000,"unread_ids":["a"],"urgent_ids":["a"]}]}"#
                ).replace("false", &partial.to_string())
            );
            assert_eq!(files(&dir), before);
        }
        assert!(crate::TEST_CLI
            .try_parse_from(["aida", "mailbox", "list", "--json", "--stranded"])
            .is_err());
    }

    // trace:BUG-3015 | ai:codex
    #[test]
    fn bug3015_list_reports_unreadable_messages() {
        use crate::mailbox_view::tests::{mail, mail_repo};
        use std::fs;

        for (case, local_bad, canonical_bad, count) in [
            ("clean", false, None, 0),
            ("gone", false, None, 0),
            ("canonical", false, Some("bad.json"), 1),
            ("local", true, None, 1),
            ("directory", false, None, 1),
            ("duplicate", true, Some("bad.json"), 1),
            ("distinct", true, Some("other.json"), 2),
        ] {
            let r = mail_repo();
            fs::create_dir_all(r.store.join("objects")).unwrap();
            mailbox_store::write_message(&r.main, &mail("a", "lane-x", 10, true)).unwrap();
            let local = mailbox_store::mailbox_dir(&r.main);
            let canonical = mailbox_store::canonical_dir(&r.store);
            fs::create_dir_all(&canonical).unwrap();
            let bad = local.join("bad.json");
            if local_bad {
                fs::write(&bad, "{").unwrap();
            }
            if let Some(name) = canonical_bad {
                fs::write(canonical.join(name), "{").unwrap();
            }
            match case {
                "gone" => std::os::unix::fs::symlink("missing", bad).unwrap(),
                "directory" => fs::create_dir(bad).unwrap(),
                _ => (),
            }
            let snapshot = || {
                [&local, &canonical]
                    .into_iter()
                    .flat_map(|dir| fs::read_dir(dir).unwrap())
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        (path.clone(), fs::read(&path).ok(), fs::read_link(path).ok())
                    })
                    .collect::<std::collections::BTreeSet<_>>()
            };
            let before = snapshot();
            for flags in [&["--json"][..], &[], &["--stranded"]] {
                let output = std::process::Command::new(crate::test_exec::matching_aida_cli())
                    .current_dir(&r.main)
                    .env_clear()
                    .envs([
                        ("PATH", "/usr/bin:/bin".as_ref()),
                        ("HOME", r.main.as_os_str()),
                    ])
                    .args(["mailbox", "list"])
                    .args(flags)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                let stderr = String::from_utf8(output.stderr).unwrap();
                let expected = match count {
                    0 => vec![],
                    1 => vec!["1 message file could not be read and is not listed"],
                    _ => vec!["2 message files could not be read and are not listed"],
                };
                let warnings = stderr.lines().filter(|l| l.contains("message file"));
                let actual: Vec<_> = warnings.map(|l| l.split_once(' ').unwrap().1).collect();
                assert_eq!(actual, expected, "{case} {flags:?} {stderr}");
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert!(stdout.contains("lane-x"), "{case} {stdout}");
                if flags == ["--json"] {
                    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
                    assert_eq!(json["incomplete"], count > 0, "{case} {stderr}");
                    assert_eq!(json["recipients"][0]["unread_ids"][0], "a");
                }
                assert_eq!(snapshot(), before, "{case}");
            }
        }
    }

    // Old lane agents go into one line; each exception alone, a time short of
    // a week and an unknown time stay; unreadable live agents leave out
    // nothing. trace:BUG-2986 | ai:claude
    #[test]
    fn bug2986_short_list_leaves_out_only_old_lane_agents() {
        let now = chrono::Utc::now();
        let ago = |h: i64| (now - chrono::Duration::hours(h)).timestamp_millis();
        let row = |agent: &str, latest_ts| Summary {
            agent: agent.into(),
            total: 3,
            unread: 2,
            urgent_unread: 1,
            unread_ids: vec!["a".into(), "b".into()],
            urgent_ids: vec!["b".into()],
            latest_ts,
        };
        let week = 7 * 24;
        let kept = ["advisor", "seat:advisor", "person:joe", "joe", "lane-live"];
        let kept = [&kept[..], &["BuildQA", "reviewer"]].concat();
        let mut rows: Vec<_> = kept.iter().map(|a| row(a, ago(week))).collect();
        rows.extend([
            row("recent", ago(week - 1)),
            row("unknown", 0),
            row("lane-x", ago(week)),
        ]);
        let (live, operator) = (["lane-live".into()].into(), ["joe".into()].into());
        // A role file with capitals, and the built-in `reviewer` given by no file.
        let roles = protected_roles(&["advisor".to_string(), "BuildQA".to_string()]);
        let run = |rows: &[Summary], live| {
            let (shown, line) = short_list(rows, &roles, live, &operator, now);
            let names: Vec<_> = shown.iter().map(|s| s.agent.clone()).collect();
            (names, line)
        };
        let (shown, line) = run(&rows, Some(&live));
        assert!(list_json(&rows, false).contains(r#""recipient":"lane-x""#));
        let empty = r#"{"schema":1,"incomplete":false,"recipients":[]}"#;
        assert_eq!(list_json(&[], false), empty);
        assert_eq!(shown, [&kept[..], &["recent", "unknown"]].concat());
        let want = "1 more recipients without new mail for 7 days (2 unread, 1 urgent). \
                    All of them: aida mailbox list | less";
        assert_eq!(line.as_deref(), Some(want));
        assert_eq!(run(&rows[..kept.len() + 2], Some(&live)), (shown, None));
        let tmp = tempfile::tempdir().unwrap();
        let registry = crate::agent_registry::agents_dir(tmp.path());
        std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
        std::fs::write(&registry, "not a folder").unwrap();
        let unreadable = live_agents(tmp.path());
        assert_eq!(run(&rows, unreadable.as_ref()).0.len(), rows.len());
        assert_eq!(run(&rows, unreadable.as_ref()).1, None);
    }

    /// Recording the activation is for a human at a terminal: a caller whose
    /// stdin is not a TTY (an agent) is refused before anything is scanned or
    /// written, and pointed at the dry run.
    // trace:STORY-1843 | ai:claude
    #[test]
    fn retention_activate_refuses_a_caller_without_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        let outer = crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
            project_root: dir.path().to_path_buf(),
            stdin_is_terminal: false,
            stdout_is_terminal: false,
            stderr_is_terminal: false,
        }));
        let cmd = MailboxCommand::Retention {
            command: RetentionCommand::Activate {
                dry_run: false,
                json: false,
            },
        };
        let result = handle_mailbox_command(&cmd, &store);
        crate::test_ambient::replace(outer);
        let err = result
            .expect_err("a non-TTY caller cannot record")
            .to_string();
        assert!(err.contains("human operator"), "{err}");
        assert!(
            err.contains(aida_core::mailbox_lifecycle::ACTIVATION_COMMAND),
            "{err}"
        );
    }

    // Send tests need actual recipients now that unknown names and empty roles refuse.
    // trace:STORY-1843 | ai:codex
    fn seed_send_recipients(store: &std::path::Path) {
        let project = store.parent().unwrap();
        std::fs::create_dir_all(store.join("registry")).unwrap();
        let roster = store.join("registry/team.toml");
        let mut body = std::fs::read_to_string(&roster).unwrap_or_else(|_| "[members]\n".into());
        body.push_str("alice = []\nbob = []\n");
        std::fs::write(roster, body).unwrap();
        for (vendor, name, role) in [
            ("codex", "claude-reviewer-1", "advisor"),
            ("claude", "agy-reviewer-task1522", "reviewer"),
            ("antigravity", "antigravity-implementer-1", "implementer"),
        ] {
            let entry = crate::agent_registry::register_existing_agent(
                project,
                vendor,
                std::process::id(),
                role.into(),
                None,
                project.to_path_buf(),
                Some(name.into()),
                None,
            )
            .unwrap();
            crate::mailbox_resolver::reserve_test_reader(project, &entry);
        }
    }

    fn message(id: &str, thread_id: &str) -> aida_core::mailbox::Message {
        aida_core::mailbox::Message {
            id: id.into(),
            thread_id: thread_id.into(),
            from: "alice".into(),
            to: aida_core::mailbox::Recipient::Agent("bob".into()),
            timestamp: 1,
            in_reply_to: None,
            body: "body".into(),
            subject: None,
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
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bug_2839_ac2a_cli() {
        use crate::agent_registry::{touch_session_start_agent, AgentBinaryIdentity};
        use aida_core::mailbox::Message;
        use std::os::unix::process::CommandExt;
        let run = |root: &std::path::Path, sid: &str| {
            std::process::Command::new("bash")
                .arg0("claude")
                .args(["-c", r#""$@"; exit $?"#, "claude"])
                .arg(crate::aida_bin::current_executable_path().unwrap())
                .args(["bug_2839_ac2a_cli", "--nocapture"])
                .current_dir(root)
                .env("AIDA_AGENT_TYPE", "claude")
                .env("AIDA_AGENT_NAME", sid)
                .env_remove(crate::agent_handle::HANDLE_ENV)
                .env("CLAUDE_CODE_SESSION_ID", sid)
                .output()
                .unwrap()
        };
        let env = aida_core::exec_context::Environment::capture();
        let sid = env.var("CLAUDE_CODE_SESSION_ID").unwrap_or_default();
        let root = std::env::current_dir().unwrap();
        let store = root.join(".aida-store");
        let messages = || mailbox_store::read_local_messages(&root).unwrap();
        let read_by = |key: &str, msg: &Message| {
            mailbox_store::ReadEvidence::load(&root)
                .unwrap()
                .read_by(key, msg)
        };
        let exec = |cmd| handle_mailbox_command(&cmd, MailboxTarget(&store, MailboxCaller::Cli));
        let inbox = |agent, all| MailboxCommand::Inbox {
            agent,
            all,
            archived: false,
            peek: false,
            unread: true,
            recent_read_tail: 0,
            no_limit: false,
        };
        const BODY: &str = "You were mentioned on a private fixture";
        const ID: &str = "private-message";
        if !matches!(sid, "bug-2839-a" | "bug-2839-b") {
            let repo = crate::mailbox_view::tests::mail_repo();
            let output = run(&repo.main, "bug-2839-a");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains(BODY));
            return;
        }
        let binary = AgentBinaryIdentity::new("fixture".into(), "fixture".into());
        touch_session_start_agent(&root, &root, Some(sid), &binary).unwrap();
        if sid == "bug-2839-a" {
            let key = crate::agent_handle::mail_sender_session(&root)
                .unwrap()
                .into_address();
            let mut msg = message(ID, "private-thread");
            msg.timestamp = 1_700_000_000_000;
            msg.to = Recipient::Agent(key.clone());
            msg.body = BODY.into();
            mailbox_store::write_message(&root, &msg).unwrap();
            let output = run(&root, "bug-2839-b");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains(BODY));
            assert_eq!(messages(), vec![msg.clone()]);
            assert!(!read_by(&key, &msg));
            exec(inbox(Some(key.clone()), false)).unwrap();
            assert!(read_by(&key, &msg));
            return;
        }

        let msg = messages().remove(0);
        let Recipient::Agent(key) = msg.to.clone() else {
            panic!("expected direct mail")
        };
        let own = crate::agent_handle::mail_sender_session(&root).unwrap();
        assert_ne!(own.address(), key);
        for all in [false, true] {
            exec(inbox(None, all)).unwrap();
        }
        let refused = exec(inbox(Some(key.clone()), false));
        let thread = exec(MailboxCommand::Thread {
            thread_id: msg.thread_id.clone(),
        });
        let read = exec(MailboxCommand::Read {
            message_id: ID.into(),
            json: true,
        });
        assert!(!read_by(&key, &msg));
        exec(MailboxCommand::Gc {
            older_than: "1d".into(),
            agent: None,
            phantoms: true,
        })
        .unwrap();
        let phantom_kept = messages() == vec![msg.clone()];
        if !phantom_kept {
            mailbox_store::write_message(&root, &msg).unwrap();
        }
        mailbox_store::record_seen(&root, &key, &[ID]).unwrap();
        let archive = exec(MailboxCommand::Archive {
            message_id: Some(ID.into()),
            older_than: None,
            read_only: false,
            agent: Some(key.clone()),
        });
        let gc = exec(MailboxCommand::Gc {
            older_than: "1d".into(),
            agent: Some(key),
            phantoms: false,
        });
        std::fs::remove_dir_all(root.join(".aida/mailbox/.read-receipts")).unwrap();
        assert!(
            refused.as_ref().is_err_and(|e| e.to_string().contains("is not this session's inbox"))
                && thread.is_err() && read.is_err() && archive.is_err() && gc.is_err()
                && phantom_kept && messages() == vec![msg],
            "explicit inbox={refused:?}, thread={thread:?}, read={read:?}, archive={archive:?}, gc={gc:?}, phantom kept={phantom_kept}"
        );
    }

    // trace:BUG-1465 | ai:codex
    #[test]
    fn blank_subject_uses_body_in_expanded_mailbox_row() {
        let mut msg = message("abcd1234-3333", "thread-c");
        msg.body = "Body-derived title\nsecond line".into();

        msg.subject = Some(String::new());
        assert_eq!(mailbox_line_body(&msg), msg.body);

        msg.subject = Some("   \t".into());
        assert_eq!(mailbox_line_body(&msg), msg.body);
    }

    // The send surface must preserve the resolver's typed distinction through
    // its added context. This intentionally inspects variants, not prose, so a
    // later wording change cannot collapse ambiguous and missing outcomes.
    // trace:BUG-1465 | ai:codex
    #[test]
    fn reply_target_ambiguity_and_not_found_remain_distinct_typed_outcomes() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        mailbox_store::write_message(project.path(), &message("0fa629d6-1111", "thread-a"))
            .unwrap();
        mailbox_store::write_message(project.path(), &message("0fa629d6-2222", "thread-b"))
            .unwrap();

        let send = |reply_target: &str| MailboxCommand::Send {
            to: Some("bob".into()),
            broadcast: false,
            body: Some("reply".into()),
            subject: None,
            body_file: None,
            stdin: false,
            thread: None,
            in_reply_to: Some(reply_target.into()),
            from: Some("alice".into()),
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: false,
            queue_for_role: false,
        };

        let ambiguous = handle_mailbox_command(&send("0fa629d6"), &store).unwrap_err();
        assert!(matches!(
            ambiguous.downcast_ref::<crate::MailboxResolveFailure>(),
            Some(crate::MailboxResolveFailure::AmbiguousPrefix { .. })
        ));
        assert!(
            ambiguous.to_string().contains("reply refused"),
            "send context should remain visible: {ambiguous}"
        );
        assert!(
            format!("{ambiguous:#}").contains("lengthen the prefix"),
            "ambiguous cause should provide recovery guidance: {ambiguous:#}"
        );

        let missing = handle_mailbox_command(&send("missing"), &store).unwrap_err();
        assert!(matches!(
            missing.downcast_ref::<crate::MailboxResolveFailure>(),
            Some(crate::MailboxResolveFailure::NotFound { .. })
        ));
    }

    // BUG-1297: an ambiguous prefix must be REFUSED by resolve_mailbox_thread,
    // and the refusal must not depend on the wording of the error. The previous
    // implementation branched on `to_string().contains("ambiguous")`, so this
    // asserts the discriminant is carried by the TYPE: the message text is
    // deliberately never inspected here.
    // trace:BUG-1297 | ai:claude
    #[test]
    fn ambiguous_prefix_is_refused_by_type_not_by_message_text() {
        let messages = vec![
            message("0fa629d6-1111", "thread-a"),
            message("0fa629d6-2222", "thread-b"),
        ];

        // allow_new = TRUE is the dangerous direction: under the old prose match,
        // a reworded message fell through to this arm and silently created a
        // detached thread from an ambiguous id.
        let err = resolve_mailbox_thread(&messages, "0fa629d6", true)
            .expect_err("an ambiguous prefix must never become a new thread");
        assert!(
            matches!(
                err.downcast_ref::<crate::MailboxResolveFailure>(),
                Some(crate::MailboxResolveFailure::AmbiguousPrefix { .. })
            ),
            "the refusal must carry the typed discriminant, got: {err}"
        );

        // and an UNKNOWN id under allow_new is still allowed through — the two
        // failures must stay distinguishable, or this fix would just refuse
        // everything and look correct.
        assert_eq!(
            resolve_mailbox_thread(&messages, "no-such-id", true).unwrap(),
            "no-such-id"
        );
    }

    // trace:BUG-1297 | ai:codex
    #[test]
    fn mailbox_message_prefix_resolves_and_ambiguity_lists_candidates() {
        let messages = vec![
            message("0fa629d6-1111", "thread-a"),
            message("0fa629d6-2222", "thread-b"),
            message("abcd1234-3333", "thread-c"),
        ];

        assert_eq!(
            resolve_mailbox_message(&messages, "abcd1234").unwrap().id,
            "abcd1234-3333"
        );
        let error = resolve_mailbox_message(&messages, "0fa629d6")
            .unwrap_err()
            .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("0fa629d6-1111"), "{error}");
        assert!(error.contains("0fa629d6-2222"), "{error}");
    }

    // trace:BUG-1297 | ai:codex
    #[test]
    fn mailbox_thread_accepts_message_prefix_and_rejects_unknown_reference() {
        let messages = vec![message("abcd1234-3333", "thread-c")];

        assert_eq!(
            resolve_mailbox_thread(&messages, "abcd1234", false).unwrap(),
            "thread-c"
        );
        let error = resolve_mailbox_thread(&messages, "missing", false)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "no such mailbox message or thread: missing");
        assert_eq!(
            resolve_mailbox_thread(&messages, "new-thread", true).unwrap(),
            "new-thread"
        );
    }

    // trace:BUG-1297 | ai:codex
    #[test]
    fn mailbox_read_cli_accepts_a_message_prefix() {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "mailbox", "read", "0fa629d6"])
            .unwrap();
        match cli.command.registered::<crate::mailbox_cmd::MailboxArgs>() {
            crate::mailbox_cmd::MailboxArgs {
                inner: MailboxCommand::Read { message_id, .. },
            } => {
                assert_eq!(message_id, "0fa629d6")
            }
            other => panic!("expected mailbox read, got {other:?}"),
        }
    }

    // A message remains addressable after an inbox watermark has passed it;
    // targeted reads neither consult nor mutate that watermark.
    // trace:BUG-1297 | ai:codex
    #[test]
    fn mailbox_read_can_reread_seen_message_without_changing_watermark() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        let msg = message("abcd1234-3333", "thread-c");
        mailbox_store::write_message(project.path(), &msg).unwrap();
        mailbox_store::set_watermark(project.path(), "bob", 99).unwrap();

        handle_mailbox_command(
            &MailboxCommand::Read {
                message_id: "abcd1234".into(),
                json: false,
            },
            &store,
        )
        .unwrap();
        handle_mailbox_command(
            &MailboxCommand::Read {
                message_id: "abcd1234".into(),
                json: false,
            },
            &store,
        )
        .unwrap();

        assert_eq!(
            mailbox_store::read_watermark(project.path(), "bob"),
            Some(99)
        );
    }

    fn plain_send(to: &str) -> MailboxCommand {
        MailboxCommand::Send {
            to: Some(to.into()),
            broadcast: false,
            body: Some("status update".into()),
            subject: None,
            body_file: None,
            stdin: false,
            thread: None,
            in_reply_to: None,
            from: Some("alice".into()),
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: false,
            queue_for_role: false,
        }
    }

    // BUG-2132: the word-split junk ids are refused and no mailbox is opened.
    // trace:BUG-2132 | ai:claude
    #[test]
    fn mailbox_send_refuses_junk_recipient_ids_without_writing() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        for junk in ["-include", "33492", "BUG-52", "EPIC-20", "L4425"] {
            let error = handle_mailbox_command(&plain_send(junk), &store)
                .unwrap_err()
                .to_string();
            assert!(error.contains("send refused"), "{junk}: {error}");
            assert!(error.contains(junk), "{junk}: {error}");
        }
        assert!(mailbox_store::read_local_messages(project.path())
            .unwrap()
            .is_empty());
    }

    // BUG-2132 positive control: agent ids and seat names still send.
    // trace:BUG-2132 | ai:claude
    #[test]
    fn mailbox_send_accepts_agent_ids_and_seat_names() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        let ok = [
            "advisor",
            "agy-reviewer-task1522",
            "antigravity-implementer-1",
        ];
        for to in ok {
            handle_mailbox_command(&plain_send(to), &store)
                .unwrap_or_else(|e| panic!("{to} must send: {e}"));
        }
        assert_eq!(
            mailbox_store::read_local_messages(project.path())
                .unwrap()
                .len(),
            ok.len()
        );
    }

    // A foreign namespace makes kill(pid, 0) uninformative, not proof of death.
    // trace:STORY-1843 | ai:codex
    #[test]
    fn mailbox_send_delivers_when_reader_pid_namespace_is_unobservable() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        let mut entry = crate::agent_registry::register_existing_agent(
            project.path(),
            "codex",
            std::process::id(),
            "advisor".into(),
            None,
            project.path().to_path_buf(),
            Some("foreign-reader".into()),
            None,
        )
        .unwrap();
        let namespace = entry
            .pid_namespace
            .expect("Linux exposes the PID namespace");
        entry.pid = u32::MAX; // Cannot be observed by the local PID probe.
        entry.pid_namespace = Some(namespace ^ 1);
        crate::agent_registry::write_entry(project.path(), &entry).unwrap();
        crate::mailbox_resolver::reserve_test_reader(project.path(), &entry);
        let directory =
            crate::mailbox_resolver::RecipientDirectory::load(project.path(), &store).unwrap();
        for target in ["advisor", "codex", "foreign-reader"] {
            let resolution = directory.resolve(target).unwrap();
            assert!(resolution.reader_notice.unwrap().contains("unknown"));
            handle_mailbox_command(&plain_send(target), &store).unwrap();
        }
        let messages = mailbox_store::read_local_messages(project.path()).unwrap();
        assert_eq!(messages.len(), 3);
        assert!(messages
            .iter()
            .any(|m| m.to == aida_core::mailbox::Recipient::Agent("advisor".into())));
        assert!(messages
            .iter()
            .any(|m| m.to == aida_core::mailbox::Recipient::Agent("foreign-reader".into())));
        entry.ended_at = Some(chrono::Utc::now());
        crate::agent_registry::write_entry(project.path(), &entry).unwrap();
        assert!(handle_mailbox_command(&plain_send("advisor"), &store).is_err());
        assert_eq!(
            mailbox_store::read_local_messages(project.path())
                .unwrap()
                .len(),
            3
        );
    }

    // trace:BUG-1297 | ai:codex
    #[test]
    fn mailbox_reply_to_unknown_message_refuses_without_writing() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        let command = MailboxCommand::Send {
            to: Some("bob".into()),
            broadcast: false,
            body: Some("reply".into()),
            subject: None,
            body_file: None,
            stdin: false,
            thread: None,
            in_reply_to: Some("missing".into()),
            from: Some("alice".into()),
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: false,
            queue_for_role: false,
        };

        let error = handle_mailbox_command(&command, &store)
            .unwrap_err()
            .to_string();
        assert!(error.contains("reply refused"), "{error}");
        assert!(mailbox_store::read_local_messages(project.path())
            .unwrap()
            .is_empty());
    }

    // BUG-1297 F1: --thread AND --in-reply-to together used to bypass reply
    // validation entirely. The --thread branch was taken first and the
    // in-reply-to resolution sat in an ELSE-IF, so the raw user string was
    // written into the message unvalidated. Both assertions matter: the unknown
    // id must be REFUSED even though --thread is present, and nothing must be
    // written.
    // trace:BUG-1297 | ai:claude
    #[test]
    fn thread_flag_does_not_bypass_reply_id_validation() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        let existing = message("abcd1234-3333", "thread-c");
        mailbox_store::write_message(project.path(), &existing).unwrap();

        let command = MailboxCommand::Send {
            to: Some("bob".into()),
            broadcast: false,
            body: Some("reply".into()),
            subject: None,
            body_file: None,
            stdin: false,
            thread: Some("thread-c".into()),
            in_reply_to: Some("definitely-not-a-real-id".into()),
            from: Some("alice".into()),
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: false,
            queue_for_role: false,
        };

        let error = handle_mailbox_command(&command, &store)
            .expect_err("an unknown --in-reply-to must be refused even with --thread given")
            .to_string();
        assert!(error.contains("reply refused"), "{error}");
        assert_eq!(
            mailbox_store::read_local_messages(project.path())
                .unwrap()
                .len(),
            1,
            "only the pre-existing message may be present; the refused send must not write"
        );
    }

    // BUG-1297 F1, the other direction: with BOTH flags and a VALID reply
    // target, --thread still decides threading and the parent id is recorded in
    // full. Without this, the fix could satisfy the refusal test by simply
    // refusing whenever both flags appear.
    // trace:BUG-1297 | ai:claude
    #[test]
    fn thread_flag_wins_threading_while_reply_id_is_still_resolved() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        mailbox_store::write_message(project.path(), &message("abcd1234-3333", "thread-c"))
            .unwrap();
        mailbox_store::write_message(project.path(), &message("eeee5555-7777", "thread-z"))
            .unwrap();

        let command = MailboxCommand::Send {
            to: Some("bob".into()),
            broadcast: false,
            body: Some("reply".into()),
            subject: None,
            body_file: None,
            stdin: false,
            thread: Some("thread-z".into()),
            in_reply_to: Some("abcd1234".into()),
            from: Some("alice".into()),
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: false,
            queue_for_role: false,
        };
        handle_mailbox_command(&command, &store).expect("valid reply target must succeed");

        let sent = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .find(|m| m.body == "reply")
            .expect("the reply must be written");
        assert_eq!(
            sent.in_reply_to.as_deref(),
            Some("abcd1234-3333"),
            "the PREFIX must be resolved to the full parent id, not stored raw"
        );
        assert_eq!(
            sent.thread_id, "thread-z",
            "--thread must still decide threading"
        );
    }

    // trace:BUG-1297 | ai:codex
    #[cfg(target_os = "linux")]
    #[test]
    fn mailbox_reply_resolves_prefix_and_records_full_parent_id() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        const SID: &str = "bug-2839-fixture";
        let env = aida_core::exec_context::Environment::capture();
        if env.get("CLAUDE_CODE_SESSION_ID") == Some(SID.as_ref()) {
            use crate::agent_registry::{self, AgentBinaryIdentity};
            let root = project.path();
            let binary = AgentBinaryIdentity::new("fixture".into(), "fixture".into());
            let mut row =
                agent_registry::touch_session_start_agent(root, root, Some(SID), &binary).unwrap();
            handle_mailbox_command(&send_command("unique"), &store).unwrap();
            let sent = mailbox_store::read_local_messages(root).unwrap();
            assert!(sent[0].from_session.is_some());
            row.id.push_str("-duplicate");
            row.name = None;
            agent_registry::write_entry(root, &row).unwrap();
            assert_eq!(crate::agent_handle::mail_sender_session(root), None);
            return;
        }
        let mut original = message("abcd1234-3333", "thread-c");
        let command = MailboxCommand::Send {
            to: None,
            broadcast: false,
            body: Some("reply".into()),
            subject: None,
            body_file: None,
            stdin: false,
            thread: None,
            in_reply_to: Some("abcd1234".into()),
            from: Some("bob".into()),
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: false,
            queue_for_role: false,
        };

        for from_session in [None, Some(format!("session:{}", "a".repeat(64)))] {
            original.from_session = from_session;
            mailbox_store::write_message(project.path(), &original).unwrap();
            handle_mailbox_command(&command, &store).unwrap();
        }

        let messages = mailbox_store::read_local_messages(project.path()).unwrap();
        let replies: Vec<_> = messages.iter().filter(|m| m.body == "reply").collect();
        assert_eq!(replies.len(), 2);
        for reply in replies {
            assert_eq!(reply.to, Recipient::Agent("alice".into()));
            assert_eq!(reply.thread_id, "thread-c");
            assert_eq!(reply.in_reply_to.as_deref(), Some("abcd1234-3333"));
            assert_eq!(reply.from_session, None);
        }
        use std::os::unix::process::CommandExt;
        let status = std::process::Command::new("bash")
            .arg0("claude")
            .args(["-c", r#""$@"; exit $?"#, "claude"])
            .arg(crate::aida_bin::current_executable_path().unwrap())
            .arg("mailbox_reply_resolves_prefix_and_records_full_parent_id")
            .env("AIDA_AGENT_TYPE", "claude")
            .env("CLAUDE_CODE_SESSION_ID", SID)
            .status()
            .unwrap();
        assert!(status.success());
    }

    // trace:TASK-1250 | ai:codex
    #[test]
    fn mailbox_send_body_file_preserves_shell_sensitive_text() {
        let dir = tempfile::tempdir().unwrap();
        let body_path = dir.path().join("mail.txt");
        let expected = "please run `aida queue next`\nnot $(clear)\n";
        std::fs::write(&body_path, expected).unwrap();

        let body = read_send_body(None, Some(&body_path), false).unwrap();

        assert_eq!(body, expected);
    }

    // trace:TASK-1250 | ai:codex
    #[test]
    fn mailbox_send_requires_exactly_one_body_source() {
        let dir = tempfile::tempdir().unwrap();
        let body_path = dir.path().join("mail.txt");
        std::fs::write(&body_path, "from file").unwrap();

        let err = read_send_body(None, None, false).unwrap_err().to_string();
        assert!(err.contains("send <BODY>"));
        assert!(err.contains("send --body-file <PATH>"));
        assert!(err.contains("send --stdin"));
        assert!(read_send_body(Some("arg"), Some(&body_path), false).is_err());
        assert!(read_send_body(Some("arg"), None, true).is_err());
        assert!(read_send_body(None, Some(&body_path), true).is_err());
    }

    // trace:TASK-1250 | ai:codex
    #[test]
    fn mailbox_send_cli_accepts_file_or_stdin_without_positional_body() {
        let from_file = crate::TEST_CLI
            .try_parse_from([
                "aida",
                "mailbox",
                "send",
                "--to",
                "codex",
                "--body-file",
                "mail.txt",
                "--subject",
                "Review requested",
            ])
            .unwrap();
        match from_file
            .command
            .registered::<crate::mailbox_cmd::MailboxArgs>()
        {
            crate::mailbox_cmd::MailboxArgs {
                inner:
                    MailboxCommand::Send {
                        body,
                        body_file,
                        subject,
                        ..
                    },
            } => {
                assert!(body.is_none());
                assert_eq!(body_file.unwrap(), std::path::PathBuf::from("mail.txt"));
                assert_eq!(subject.as_deref(), Some("Review requested"));
            }
            other => panic!("expected mailbox send, got {other:?}"),
        }

        let from_stdin = crate::TEST_CLI
            .try_parse_from(["aida", "mailbox", "send", "--broadcast", "--stdin"])
            .unwrap();
        match from_stdin
            .command
            .registered::<crate::mailbox_cmd::MailboxArgs>()
        {
            crate::mailbox_cmd::MailboxArgs {
                inner: MailboxCommand::Send { body, stdin, .. },
            } => {
                assert!(body.is_none());
                assert!(stdin);
            }
            other => panic!("expected mailbox send, got {other:?}"),
        }
    }

    // BUG-1482 successor (STORY-1843 B2c, signoff 60 #3). BUG-1482 made an
    // inbox read whose downstream reader closed the pipe early (`aida
    // mailbox inbox | head`) still mark everything it was about to display,
    // by writing the marks BEFORE printing. The explicit successor marks
    // only what was actually delivered: the ACK is planned before output and
    // committed after a successful flush, so a reader that closes early
    // leaves the undelivered mail unread, to be shown again (a possible
    // duplicate read beats silent loss).
    //
    // The established mechanism is unchanged: `install_sigpipe_handler`
    // (BUG-99) restores SIGPIPE's default disposition at binary startup, so a
    // write against a pipe whose reader is gone kills the process via the
    // signal itself, mid-loop, before the post-flush commit can run.
    //
    // That termination genuinely ends the process, so this cannot be a plain
    // in-process unit test; it re-execs this same test binary as a "worker"
    // that installs the same default SIGPIPE disposition and drives the real
    // `handle_mailbox_command` print path, while this test plays `head`'s
    // role: read through the inbox header, then drop the pipe. The second
    // message's giant body guarantees the worker is still writing (blocked on
    // the OS pipe buffer, typically 64KiB) when that happens, so it is killed
    // mid-print rather than finishing cleanly.
    // trace:BUG-1482 trace:STORY-1843 | ai:claude
    #[cfg(unix)]
    #[test]
    fn piped_inbox_closed_early_acknowledges_nothing_undelivered() {
        if std::env::var("AIDA_BUG_1482_WORKER").is_ok() {
            let project_root = std::path::PathBuf::from(
                std::env::var("AIDA_BUG_1482_PROJECT").expect("worker needs a project dir"),
            );
            // Mirror the real `aida` binary's BUG-99 startup step so the
            // worker dies the same way `aida` does: killed by SIGPIPE, not
            // Rust's default ignore-and-panic-on-EPIPE behavior.
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            }
            let store = project_root.join(".aida-store");
            let _ = handle_mailbox_command(
                &MailboxCommand::Inbox {
                    agent: Some("bob".into()),
                    all: false,
                    archived: false,
                    peek: false,
                    unread: false,
                    recent_read_tail: 5,
                    no_limit: false,
                },
                &store,
            );
            return;
        }

        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();

        let mut small = message("aaaaaaaa-1111", "thread-a");
        small.timestamp = 1;
        mailbox_store::write_message(project.path(), &small).unwrap();
        let mut huge = message("bbbbbbbb-2222", "thread-b");
        huge.timestamp = 2;
        // Newest-first sort means this one prints right after the header —
        // large enough on its own to exceed the OS pipe buffer, so the
        // worker blocks mid-write on this line once the parent stops
        // reading.
        huge.body = "x".repeat(200_000);
        mailbox_store::write_message(project.path(), &huge).unwrap();

        // The process-wide hardened resolver (TASK-1262): in a test process it resolves
        // to this test binary, which is what the re-exec needs. trace:BUG-1482
        let exe = crate::aida_exe_path();
        let mut child = std::process::Command::new(exe)
            // `--exact` matches on the FULLY QUALIFIED test name libtest
            // prints, not the bare function name.
            .arg("mailbox_cmd::tests::piped_inbox_closed_early_acknowledges_nothing_undelivered")
            .arg("--exact")
            .arg("--nocapture")
            .env("AIDA_BUG_1482_WORKER", "1")
            .env("AIDA_BUG_1482_PROJECT", project.path())
            // STORY-1843: `--agent bob` must be one of the worker's own
            // inboxes to be marked, so the worker is an unbound `bob` with
            // no inherited session evidence and no project to look one up in.
            .env("AIDA_USER", "bob")
            .env_remove("AIDA_HANDLE")
            .env_remove("AIDA_AGENT_NAME")
            .env_remove("AIDA_SESSION_ROLE")
            .env_remove("AIDA_AGENT_TYPE")
            .env_remove("AIDA_HOOK_PAYLOAD")
            .env_remove("CLAUDE_PID")
            .current_dir(project.path())
            .stdout(std::process::Stdio::piped())
            .spawn_retrying_etxtbsy()
            .expect("spawn worker");

        // Act like `| head`: read lines up through the inbox header (skipping
        // the test harness's own preamble, e.g. the blank line + "running 1
        // test" that `--nocapture` also surfaces), then close our end — the
        // worker's next big write hits the closed pipe.
        {
            let stdout = child.stdout.take().expect("worker stdout");
            let mut reader = std::io::BufReader::new(stdout);
            let mut found = false;
            for _ in 0..20 {
                let mut line = String::new();
                let n = std::io::BufRead::read_line(&mut reader, &mut line)
                    .expect("read worker stdout");
                if n == 0 {
                    break;
                }
                if line.contains("Inbox for") {
                    found = true;
                    break;
                }
            }
            assert!(
                found,
                "never saw the inbox header line in the worker's output"
            );
            // Dropping `reader` here closes the read end.
        }
        let status = child.wait().expect("wait for worker");
        assert!(
            !status.success(),
            "worker should have been killed by the closed pipe, not exited cleanly: {status:?}"
        );
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(libc::SIGPIPE),
            "worker should die specifically from SIGPIPE (the BUG-99 mechanism), got: {status:?}"
        );

        // The worker died before its post-flush commit: nothing it was about
        // to show is acknowledged, and no legacy watermark moved.
        let receipts = mailbox_store::read_receipts(project.path(), "bob");
        assert!(
            receipts.is_empty(),
            "mail the reader never received must stay unread: {receipts:?}"
        );
        assert_eq!(mailbox_store::read_watermark(project.path(), "bob"), None);
    }

    // ── BUG-1534: relayed-claim provenance + second-person multicast guard ──

    fn send_to(to: &str, body: &str, relayed_from: Option<&str>, allow: bool) -> MailboxCommand {
        let MailboxCommand::Send {
            broadcast,
            subject,
            body_file,
            stdin,
            thread,
            in_reply_to,
            from,
            urgent,
            intent,
            ..
        } = send_command(body)
        else {
            unreachable!()
        };
        MailboxCommand::Send {
            to: Some(to.into()),
            broadcast,
            body: Some(body.into()),
            subject,
            body_file,
            stdin,
            thread,
            in_reply_to,
            from,
            urgent,
            intent,
            relayed_from: relayed_from.map(str::to_string),
            allow_second_person: allow,
            queue_for_role: false,
        }
    }

    // trace:BUG-1534 | ai:claude
    #[test]
    fn second_person_body_to_a_second_recipient_is_refused_at_send() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_AGENT_NAME", Some("claude-product-1")),
            ("AIDA_USER", None),
            ("AIDA_SESSION_ROLE", None),
        ]);
        let body = "YOUR TALLY IS RIGHT";
        handle_mailbox_command(&send_to("claude-reviewer-1", body, None, false), &store).unwrap();
        let err = handle_mailbox_command(&send_to("advisor", body, None, false), &store)
            .expect_err("the second recipient of a second-person body must be refused");
        assert!(err.to_string().contains("claude-reviewer-1"), "{err}");
        let sent = mailbox_store::read_local_messages(project.path()).unwrap();
        assert_eq!(sent.iter().filter(|m| m.body == body).count(), 1);

        // The attributed form goes through, and the explicit override works.
        handle_mailbox_command(
            &send_to("advisor", "claude-reviewer-1's tally is right", None, false),
            &store,
        )
        .unwrap();
        handle_mailbox_command(&send_to("advisor", body, None, true), &store).unwrap();
    }

    // trace:BUG-1534 | ai:claude
    #[test]
    fn relayed_from_is_recorded_on_the_sent_message() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        // The sender's session handle would outrank AIDA_AGENT_NAME; isolate
        // from the session running the suite. trace:TASK-2345 | ai:claude
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", Some("claude-product-1")),
            ("AIDA_USER", None),
            ("AIDA_SESSION_ROLE", None),
        ]);
        handle_mailbox_command(
            &send_to(
                "advisor",
                "the tally is 902",
                Some("claude-reviewer-1"),
                false,
            ),
            &store,
        )
        .unwrap();
        let sent = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .find(|m| m.body == "the tally is 902")
            .unwrap();
        assert_eq!(sent.from, "claude-product-1");
        assert_eq!(sent.relayed_from.as_deref(), Some("claude-reviewer-1"));
    }

    // ── BUG-1533: mail sender identity resolution on the send path ─────────

    fn send_command(body: &str) -> MailboxCommand {
        MailboxCommand::Send {
            to: Some("bob".into()),
            broadcast: false,
            body: Some(body.into()),
            subject: None,
            body_file: None,
            stdin: false,
            thread: None,
            in_reply_to: None,
            from: None,
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: false,
            queue_for_role: false,
        }
    }

    // trace:BUG-1533 | ai:claude
    #[test]
    fn send_records_agent_name_source_without_touching_aida_user() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        // A single EnvVarsGuard::apply for every key: the guard holds the
        // process-global env lock for its whole lifetime, and a second
        // acquisition on the same thread deadlocks (it is not reentrant) —
        // see `test_env::env_lock`.
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", Some("claude-product-1")),
            ("AIDA_USER", None),
            ("AIDA_SESSION_ROLE", None),
        ]);

        handle_mailbox_command(&send_command("hello"), &store).unwrap();

        let sent = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .find(|m| m.body == "hello")
            .unwrap();
        assert_eq!(sent.from, "claude-product-1");
        assert_eq!(
            sent.from_source,
            aida_core::mailbox::SenderSource::AgentName
        );
        assert!(sent.from_source.is_attributed());
    }

    // trace:BUG-1533 | ai:claude
    #[test]
    fn send_falls_back_to_role_when_no_agent_name_or_aida_user_and_flags_shell_user_fallback() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        let role_guard = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", None),
            ("AIDA_USER", None),
            ("AIDA_SESSION_ROLE", Some("advisor")),
        ]);

        handle_mailbox_command(&send_command("role-sourced"), &store).unwrap();
        let sent = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .find(|m| m.body == "role-sourced")
            .unwrap();
        assert_eq!(sent.from, "advisor");
        assert_eq!(
            sent.from_source,
            aida_core::mailbox::SenderSource::SessionRole
        );

        // Now drop the role too (releasing the lock first): the send must
        // still succeed (never refuse), but the recorded source must mark it
        // as the ambiguous shell-user fallback rather than looking like a
        // resolved seat.
        drop(role_guard);
        let _no_role = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", None),
            ("AIDA_USER", None),
            ("AIDA_SESSION_ROLE", None),
        ]);
        handle_mailbox_command(&send_command("shell-fallback"), &store).unwrap();
        let fallback = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .find(|m| m.body == "shell-fallback")
            .unwrap();
        assert_eq!(
            fallback.from_source,
            aida_core::mailbox::SenderSource::ShellUser,
            "no attributable identity → recorded as the ShellUser fallback marker, not silent"
        );
        assert!(!fallback.from_source.is_attributed());
    }

    // trace:BUG-1533 | ai:claude
    #[test]
    fn two_seats_sharing_shell_user_send_distinguishable_envelopes_end_to_end() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);

        {
            let _env = crate::test_env::AgentSessionIsolation::apply(&[
                ("AIDA_AGENT_NAME", Some("claude-product-1")),
                ("AIDA_USER", None),
                ("AIDA_SESSION_ROLE", None),
            ]);
            handle_mailbox_command(&send_command("from-product"), &store).unwrap();
        }
        {
            let _env = crate::test_env::AgentSessionIsolation::apply(&[
                ("AIDA_AGENT_NAME", Some("claude-reviewer-1")),
                ("AIDA_USER", None),
                ("AIDA_SESSION_ROLE", None),
            ]);
            handle_mailbox_command(&send_command("from-reviewer"), &store).unwrap();
        }

        let all = mailbox_store::read_local_messages(project.path()).unwrap();
        let product = all.iter().find(|m| m.body == "from-product").unwrap();
        let reviewer = all.iter().find(|m| m.body == "from-reviewer").unwrap();
        assert_ne!(
            product.from, reviewer.from,
            "two seats must not collapse to one indistinguishable envelope identity"
        );
    }

    // ── BUG-1592: AIDA_AGENT_NAME must be a read-side inbox identity too ──

    // AC1: a seat whose AIDA_AGENT_NAME differs from AIDA_USER sends mail
    // under AIDA_AGENT_NAME (BUG-1533 precedence) but, before this fix,
    // never read that identity's inbox — replies addressed to its agent
    // name went unread. trace:BUG-1592 | ai:claude
    #[test]
    fn inbox_identities_includes_agent_name_when_distinct_from_aida_user() {
        // trace:TASK-2345 | ai:claude
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", Some("claude-impl-7")),
            ("AIDA_USER", Some("alice")),
        ]);
        let ids = inbox_identities();
        assert!(
            ids.iter().any(|i| i == "claude-impl-7"),
            "AIDA_AGENT_NAME must be one of the inbox identities: {ids:?}"
        );
        assert!(
            ids.iter().any(|i| i == "alice"),
            "AIDA_USER (the queue/current-user identity) must still be included: {ids:?}"
        );
    }

    // AC1 end-to-end: mail addressed to the agent name is actually visible
    // (and marked read) through the default `aida mailbox inbox` — not just
    // present in the identity list. trace:BUG-1592 | ai:claude
    #[test]
    fn seat_with_agent_name_distinct_from_aida_user_reads_mail_addressed_to_agent_name() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();

        let mut to_agent_name = message("cccccccc-3333", "thread-c");
        to_agent_name.to = aida_core::mailbox::Recipient::Agent("claude-impl-7".into());
        to_agent_name.timestamp = 42;
        mailbox_store::write_message(project.path(), &to_agent_name).unwrap();

        // trace:TASK-2345 | ai:claude
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", Some("claude-impl-7")),
            ("AIDA_USER", Some("alice")),
        ]);
        handle_mailbox_command(
            &MailboxCommand::Inbox {
                agent: None,
                all: false,
                archived: false,
                peek: false,
                unread: false,
                recent_read_tail: 5,
                no_limit: false,
            },
            &store,
        )
        .unwrap();

        assert!(
            mailbox_store::read_receipts(project.path(), "claude-impl-7")
                .contains_key("cccccccc-3333"),
            "the default (no --agent) inbox read must union AIDA_AGENT_NAME's inbox \
             and mark its mail seen — before the fix, mail addressed to the agent \
             name was invisible because inbox_identities() never included it"
        );
    }

    // AC2: the envelope records the sender's role alongside the agent id
    // when both are known. trace:BUG-1592 | ai:claude
    #[test]
    fn send_records_role_alongside_agent_name_when_both_are_known() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", Some("claude-impl-7")),
            ("AIDA_USER", None),
            ("AIDA_SESSION_ROLE", Some("advisor")),
        ]);

        handle_mailbox_command(&send_command("role-and-agent"), &store).unwrap();

        let sent = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .find(|m| m.body == "role-and-agent")
            .unwrap();
        assert_eq!(sent.from, "claude-impl-7");
        assert_eq!(
            sent.from_source,
            aida_core::mailbox::SenderSource::AgentName
        );
        assert_eq!(
            sent.from_role.as_deref(),
            Some("advisor"),
            "role must be recorded alongside the agent id when both are known"
        );
    }

    // trace:STORY-2767 | ai:codex
    #[test]
    fn story_2767_thread_renders_send_time_provenance() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        seed_send_recipients(&store);
        for (body, seat, vendor) in [
            ("seated", Some("integration"), Some("codex")),
            ("seatless", None, Some("codex")),
        ] {
            let _sender = crate::test_env::AgentSessionIsolation::apply(&[
                ("AIDA_AGENT_NAME", Some("original-sender")),
                ("AIDA_SESSION_ROLE", Some("advisor")),
                ("AIDA_ROTATION_SEAT", seat),
                ("AIDA_AGENT_TYPE", vendor),
            ]);
            handle_mailbox_command(&send_command(body), &store).unwrap();
        }
        let _reader = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_USER", Some("bob")),
            ("AIDA_ROTATION_SEAT", Some("successor")),
            ("AIDA_AGENT_TYPE", Some("claude")),
        ]);
        let book = crate::mailbox_view::addressable(project.path(), &store);
        for (body, expected) in [
            ("seated", "[seat:integration] [vendor:codex]"),
            ("seatless", "[role:advisor] [vendor:codex]"),
        ] {
            let sent = book.messages().iter().find(|m| m.body == body).unwrap();
            let thread = aida_core::mailbox::thread(&sent.thread_id, book.messages());
            let line = crate::mailbox_root::format_mailbox_line(thread[0], None);
            assert!(line.contains(&format!("{expected} → ")), "{line}");
        }
    }

    // AC2 (negative): no role set at send time → `from_role` stays `None`
    // rather than a guessed/forced default. trace:BUG-1592 | ai:claude
    #[test]
    fn send_leaves_from_role_none_when_no_session_role_is_set() {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        seed_send_recipients(&store);
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", Some("claude-impl-7")),
            ("AIDA_USER", None),
            ("AIDA_SESSION_ROLE", None),
        ]);

        handle_mailbox_command(&send_command("no-role"), &store).unwrap();

        let sent = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .find(|m| m.body == "no-role")
            .unwrap();
        assert_eq!(sent.from_role, None);
    }

    /// A store whose team roster lists the human `Joe` (stored spelling).
    // trace:TASK-1766 | ai:claude
    fn store_with_person_joe() -> (tempfile::TempDir, std::path::PathBuf) {
        let project = tempfile::tempdir().unwrap();
        let store = project.path().join(".aida-store");
        std::fs::create_dir_all(store.join("registry")).unwrap();
        std::fs::write(
            store.join("registry").join("team.toml"),
            "[members]\nJoe = [\"advisor\"]\n",
        )
        .unwrap();
        (project, store)
    }

    // trace:TASK-1766 | ai:antigravity
    // trace:TASK-1766 | ai:claude
    #[test]
    fn send_trims_recipient_whitespace_and_archive_phantom_inboxes_cleans_all_20_shapes() {
        let (project, store) = store_with_person_joe();
        seed_send_recipients(&store);

        handle_mailbox_command(&plain_send("  advisor  "), &store).unwrap();
        let sent = mailbox_store::read_local_messages(project.path()).unwrap();
        assert_eq!(
            sent[0].to,
            aida_core::mailbox::Recipient::Agent("advisor".into()),
            "recipient whitespace must be trimmed before storing"
        );

        let phantoms = [
            "110",
            "2",
            "4211",
            "AIDA_AGENT_NAME",
            "CODEX_CI_GIT_URL",
            "L4425",
            "PR-219",
            "PR-220",
            "STORY-752",
            "TASK-605",
            "TASK-810",
            "TYPE",
            "YES",
            "--body-file",
            "--from",
            "--intent",
            "--to",
            "6e5727ce3c",
            "advisor ",
            "joe ",
        ];
        for (idx, phantom) in phantoms.iter().enumerate() {
            let mut m = message(&format!("phantom-{idx}"), &format!("thread-{idx}"));
            m.to = aida_core::mailbox::Recipient::Agent((*phantom).to_string());
            m.body = format!("You were mentioned on TASK-1 by joe (@{phantom}):\n\n  hi");
            mailbox_store::write_message(project.path(), &m).unwrap();
        }

        // A padded real recipient is re-addressed to the trimmed, stored id;
        // every other shape is archived.
        let report = archive_phantom_inboxes_for(&store, &[]).unwrap();
        assert_eq!(report.archived, phantoms.len() - 2);
        assert_eq!(report.readdressed, 2);
        assert_eq!(report.lines.len(), phantoms.len(), "{:?}", report.lines);

        let merged = aida_core::mailbox::merge_dedup(
            &mailbox_store::read_local_messages(project.path()).unwrap(),
            &mailbox_store::read_canonical_messages(&store).unwrap(),
        );
        let watermarks = mailbox_store::read_all_watermarks(project.path()).unwrap();
        let summaries = aida_core::mailbox::agent_summaries(&merged, &watermarks);
        let mut agents: Vec<&str> = summaries.iter().map(|s| s.agent.as_str()).collect();
        agents.sort_unstable();
        assert_eq!(
            agents,
            vec!["Joe", "advisor"],
            "phantom recipients are archived; padded real ones are re-addressed"
        );
        assert_eq!(
            aida_core::mailbox::unread_inbox("Joe", &merged, None).len(),
            1,
            "the 'joe ' message must reach Joe's inbox"
        );

        // Idempotent: a second pass finds nothing left to touch.
        let again = archive_phantom_inboxes_for(&store, &[]).unwrap();
        assert_eq!((again.archived, again.readdressed), (0, 0));
    }

    /// TASK-1918: a registered agent whose name is SHA-shaped keeps its
    /// mail; padded direct mail to an unknown id is re-addressed to the
    /// trimmed id, while a padded mention of an unknown handle is archived.
    // trace:TASK-1955 | ai:claude (TASK-1918)
    #[test]
    fn archive_phantom_inboxes_checks_the_roster_before_the_sha_rule_and_reroutes_padded_direct_mail(
    ) {
        let (project, store) = store_with_person_joe();
        let roles = project.path().join(".aida").join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(
            roles.join("cafe1234.toml"),
            "name = \"cafe1234\"\ncreated_at = \"2026-10-18T00:00:00Z\"\nlast_active_at = \"2026-10-18T00:00:00Z\"\n",
        )
        .unwrap();
        for (id, to, body) in [
            ("sha-direct", "cafe1234", "direct hi"),
            (
                "sha-mention",
                "cafe1234",
                "You were mentioned on TASK-1 by joe: @cafe1234",
            ),
            ("padded-direct", " newagent ", "direct hi"),
            (
                "padded-mention",
                "stranger ",
                "You were mentioned on TASK-1 by joe: @stranger",
            ),
            ("real-sha", "6e5727ce3c", "direct hi"),
        ] {
            let mut m = message(id, &format!("thread-{id}"));
            m.to = aida_core::mailbox::Recipient::Agent(to.into());
            m.body = body.into();
            mailbox_store::write_message(project.path(), &m).unwrap();
        }

        let report = archive_phantom_inboxes_for(&store, &[]).unwrap();
        assert_eq!(
            (report.archived, report.readdressed),
            (2, 1),
            "{:?}",
            report.lines
        );
        let merged = aida_core::mailbox::merge_dedup(
            &mailbox_store::read_local_messages(project.path()).unwrap(),
            &mailbox_store::read_canonical_messages(&store).unwrap(),
        );
        assert_eq!(
            aida_core::mailbox::unread_inbox("cafe1234", &merged, None).len(),
            2,
            "a known SHA-shaped agent keeps its mail"
        );
        assert_eq!(
            aida_core::mailbox::unread_inbox("newagent", &merged, None).len(),
            1,
            "padded direct mail reaches the trimmed id"
        );
        assert!(aida_core::mailbox::unread_inbox("stranger", &merged, None).is_empty());
    }

    /// TASK-2085: unpadded mail to a known id in the wrong case is
    /// re-addressed to the stored spelling, so `ADVISOR` mail reaches advisor.
    // trace:TASK-1955 | ai:claude (TASK-2085)
    #[test]
    fn archive_phantom_inboxes_readdresses_a_case_mismatched_known_recipient() {
        let (project, store) = store_with_person_joe();
        let mut m = message("upper", "thread-upper");
        m.to = aida_core::mailbox::Recipient::Agent("ADVISOR".into());
        m.body = "direct hi".into();
        mailbox_store::write_message(project.path(), &m).unwrap();

        let report = archive_phantom_inboxes_for(&store, &[]).unwrap();
        assert_eq!(
            (report.archived, report.readdressed),
            (0, 1),
            "{:?}",
            report.lines
        );
        let merged = aida_core::mailbox::merge_dedup(
            &mailbox_store::read_local_messages(project.path()).unwrap(),
            &mailbox_store::read_canonical_messages(&store).unwrap(),
        );
        assert_eq!(
            aida_core::mailbox::unread_inbox("advisor", &merged, None).len(),
            1
        );
        // Idempotent: the stored-spelling copy is left alone.
        let again = archive_phantom_inboxes_for(&store, &[]).unwrap();
        assert_eq!((again.archived, again.readdressed), (0, 0));
    }

    /// TASK-2122: a case variant a local reader reads under stays put, and
    /// another variant moves to that reader's spelling, not the roster's, and
    /// mail under the roster spelling itself is never moved.
    // trace:TASK-1955 | ai:claude (TASK-2122)
    #[test]
    fn archive_phantom_inboxes_never_moves_mail_away_from_a_local_reader_spelling() {
        let (project, store) = store_with_person_joe();
        for (id, to) in [("lower", "joe"), ("upper", "JOE"), ("roster", "Joe")] {
            let mut m = message(id, &format!("thread-{id}"));
            m.to = aida_core::mailbox::Recipient::Agent(to.into());
            m.body = "direct hi".into();
            mailbox_store::write_message(project.path(), &m).unwrap();
        }
        let report = archive_phantom_inboxes_for(&store, &["joe".to_string()]).unwrap();
        assert_eq!(
            (report.archived, report.readdressed),
            (0, 1),
            "{:?}",
            report.lines
        );
        assert!(
            report.lines.iter().any(|l| l.contains("'JOE' -> 'joe'")),
            "{:?}",
            report.lines
        );
        assert!(
            !report.lines.iter().any(|l| l.contains("roster")),
            "mail under the roster spelling `Joe` is never moved: {:?}",
            report.lines
        );
        let merged = aida_core::mailbox::merge_dedup(
            &mailbox_store::read_local_messages(project.path()).unwrap(),
            &mailbox_store::read_canonical_messages(&store).unwrap(),
        );
        assert_eq!(
            aida_core::mailbox::unread_inbox("joe", &merged, None).len(),
            2,
            "the local reader `joe` reads its own mail and the re-addressed `JOE` copy"
        );
        assert_eq!(
            aida_core::mailbox::unread_inbox("Joe", &merged, None)
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["roster"],
            "the roster-spelled mail stays under `Joe`, unarchived"
        );
    }

    // F1: a human's existing mention mail is never archived as a phantom.
    // trace:TASK-1766 | ai:claude
    #[test]
    fn archive_phantom_inboxes_keeps_mention_mail_for_roster_people() {
        let (project, store) = store_with_person_joe();
        let mut m = message("mention-joe", "thread-joe");
        m.to = aida_core::mailbox::Recipient::Agent("joe".into());
        m.body = "You were mentioned on TASK-1 by alice: @joe please look".into();
        mailbox_store::write_message(project.path(), &m).unwrap();

        // Never archived as a phantom; since TASK-2085 the lower-case copy is
        // re-addressed to the roster spelling `Joe`, whose inbox reads it.
        // trace:TASK-1955 | ai:claude (TASK-2085)
        let report = archive_phantom_inboxes_for(&store, &[]).unwrap();
        assert_eq!((report.archived, report.readdressed), (0, 1));
        let merged = aida_core::mailbox::merge_dedup(
            &mailbox_store::read_local_messages(project.path()).unwrap(),
            &mailbox_store::read_canonical_messages(&store).unwrap(),
        );
        assert_eq!(
            aida_core::mailbox::unread_inbox("Joe", &merged, None).len(),
            1
        );
    }

    // F2: `--to` delivers a known identity under its stored spelling, the same
    // spelling an `@mention` of it is delivered under.
    // trace:TASK-1766 | ai:claude
    #[test]
    fn send_to_known_identity_uses_stored_spelling() {
        let (project, store) = store_with_person_joe();
        seed_send_recipients(&store);
        handle_mailbox_command(&plain_send("JOE"), &store).unwrap();
        handle_mailbox_command(&plain_send("ADVISOR"), &store).unwrap();
        assert!(handle_mailbox_command(&plain_send("NewAgent"), &store).is_err());
        let mut to: Vec<_> = mailbox_store::read_local_messages(project.path())
            .unwrap()
            .into_iter()
            .map(|m| m.to)
            .collect();
        to.sort_by_key(|r| format!("{r:?}"));
        assert_eq!(
            to,
            vec![
                aida_core::mailbox::Recipient::Agent("Joe".into()),
                aida_core::mailbox::Recipient::Agent("advisor".into()),
            ]
        );
    }
}

/// Inter-agent mailbox: peer↔peer messaging (send / inbox / thread).
// trace:STORY-493 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "mailbox")]
pub(crate) struct MailboxArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::MailboxCommand,
}

fn run_mailbox(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    let args = <MailboxArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    match &ctx.store {
        None => {
            // Before the search for a project, which fails when it is gone.
            // trace:BUG-2995 | ai:claude
            if let crate::cli::MailboxCommand::WakeRun {
                project: Some(project),
                ..
            } = &args.inner
            {
                crate::mailbox_wake_run::stop_if_project_gone(project);
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Distributed { .. }) => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Git {
            store_path,
            backend,
        }) => {
            use crate::git_backend_cmd::*;
            let (store_path, backend) = (*store_path, *backend);
            match &args {
                MailboxArgs { inner: mailbox_cmd } => {
                    // trace:STORY-493 | ai:claude — local layer only; git-canonical
                    // digest is a later slice. Needs only the project root.
                    return crate::cmdkit::returned(self::handle_mailbox_command(
                        mailbox_cmd,
                        MailboxTarget(store_path, MailboxCaller::Cli),
                    ));
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Legacy {
            storage,
            requirements_path,
        }) => {
            let (storage, requirements_path) = (*storage, *requirements_path);
            match &args {
                MailboxArgs { inner: _ } => {
                    anyhow::bail!(
                    "aida mailbox commands are only available in git-canonical (distributed) mode. \
                     Run `aida init` (defaults to distributed) first."
                );
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static MAILBOX: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "mailbox",
    help_after: "sandbox",
    command: <MailboxArgs as clap::CommandFactory>::command,
    policy: mailbox_cli_policy,
    run: crate::cmdkit::Handler::Store(run_mailbox),
};

// Per-verb policy, carried over from the legacy stakeholder and per-write
// auto-push tables. An unparseable invocation gets the fail-closed answer.
// trace:STORY-1728 | ai:claude
fn mailbox_cli_policy(matches: &clap::ArgMatches) -> crate::cmdkit::CmdPolicy {
    use crate::cli::MailboxCommand;
    use crate::stakeholder_role::StakeholderAction as SA;
    let args = <MailboxArgs as clap::FromArgMatches>::from_arg_matches(matches).ok();
    let inner = args.as_ref().map(|args| &args.inner);
    use self::mailbox_cmd_args::RetentionCommand;
    crate::cmdkit::CmdPolicy {
        // A real prune removes Git worktree registrations, so only its dry
        // run is a read.
        // trace:TASK-b6b1278890774ef993d2ebc327862470-118 | ai:claude
        stakeholder: if matches!(
            inner,
            Some(
                MailboxCommand::Inbox { .. }
                    | MailboxCommand::WakeSnapshot { .. }
                    | MailboxCommand::WakeRun { .. }
                    | MailboxCommand::WakeService { .. }
                    | MailboxCommand::Thread { .. }
                    | MailboxCommand::Migrate { .. }
                    | MailboxCommand::Purge(Purge {
                        archive: false,
                        restore: None,
                        delete: false,
                        ..
                    })
                    | MailboxCommand::Retention {
                        command: RetentionCommand::Activate { .. }
                            | RetentionCommand::Prune { dry_run: true, .. }
                    }
            )
        ) {
            SA::Read
        } else {
            SA::Write
        },
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    }
}

// trace:BUG-2424 | ai:codex
#[cfg(test)]
mod service_hint_tests {
    use super::retention_service_hint;

    #[test]
    fn names_owning_service_with_actionable_user_restart() {
        let line = retention_service_hint("0::/user.slice/user-1000.slice/user@1000.service/app.slice/aida-mail-wake-abc.service/child\n").unwrap();
        assert!(line.contains("systemd unit aida-mail-wake-abc.service"));
        assert!(line.contains("systemctl --user restart aida-mail-wake-abc.service"));
        assert!(retention_service_hint(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/session.scope\n"
        )
        .is_none());
        assert!(retention_service_hint("malformed\n").is_none());
        assert!(
            retention_service_hint("0::/system.slice/aida-mail-wake-sys.service\n")
                .unwrap()
                .contains("`systemctl restart aida-mail-wake-sys.service`")
        );
    }

    // A foreign service hosts other sessions too: name it, never tell the
    // operator to restart it.
    // trace:BUG-2424 | ai:claude
    #[test]
    fn foreign_service_is_named_without_a_restart_command() {
        for cgroup in [
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/tmux.service\n",
            "0::/system.slice/writer.service\n",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/code\\x2dserver.service\n",
        ] {
            let line = retention_service_hint(cgroup).unwrap();
            assert!(line.contains("runs under systemd unit"), "{line}");
            assert!(line.contains("owner must restart it"), "{line}");
            assert!(!line.contains("systemctl"), "{line}");
        }
    }

    // systemd escapes '-' inside a unit-name component as `\x2d`; the
    // restart command must single-quote it so the shell keeps the backslash.
    // trace:BUG-2424 | ai:claude
    #[test]
    fn escaped_aida_unit_name_is_single_quoted() {
        let line = retention_service_hint(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/aida-mail-wake-x\\x2dy.service\n",
        )
        .unwrap();
        assert!(
            line.contains("systemd unit aida-mail-wake-x\\x2dy.service"),
            "{line}"
        );
        assert!(
            line.contains("`systemctl --user restart 'aida-mail-wake-x\\x2dy.service'`"),
            "{line}"
        );
    }
}
