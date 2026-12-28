//! `aida punt`/`aida done`/`aida punts` handlers, mention notifications and the completion crescendo (STORY-1488 slice 1)
// trace:STORY-1488 | ai:claude

use crate::{
    advisor, agent_output_mode, completion, current_user_id, find_project_root, glyph,
    mailbox_store, not_found, punt, record_caller_status_transition, record_role_activity,
    status_advance_requires_advisor_authority, PuntsCommand, StakeholderAction,
};
use aida_core::DatabaseBackend;
use aida_core::{forbidden_attention_transition, AttentionReason, RequirementStatus};
use anyhow::Result;
use colored::Colorize;

// trace:STORY-1728 | ai:claude
#[path = "punt_done_args.rs"]
pub(crate) mod punt_done_args;
pub(crate) use punt_done_args::*;

pub(crate) fn locate_for_status(
    reg: &advisor::AdvisorRegistration,
) -> Option<advisor::LiveAdvisor> {
    let home = crate::home_dir()?;
    let jsonl = home
        .join(".claude")
        .join("projects")
        .join(&reg.project_slug)
        .join(format!("{}.jsonl", reg.uuid));
    let meta = std::fs::metadata(&jsonl).ok()?;
    Some(advisor::LiveAdvisor {
        uuid: reg.uuid.clone(),
        project_slug: reg.project_slug.clone(),
        source_jsonl: jsonl,
        jsonl_size_bytes: meta.len(),
        discovery: advisor::Discovery::Registration,
    })
}

#[cfg(test)]
thread_local! {
    pub(crate) static COMMENT_BEFORE_PUNT: std::cell::Cell<Option<aida_core::Comment>> = const { std::cell::Cell::new(None) };
}

/// `aida punt` — pause a spec in `NeedsAttention` with a structured reason
/// instead of guessing past a design-fork (STORY-332). The transition is
/// enforced (`InProgress → NeedsAttention` only); a punt record is appended
/// to the ledger; control returns immediately so an orchestrator advances.
/// trace:STORY-332 | ai:claude
pub(crate) fn handle_punt_command(
    id: &str,
    category: &str,
    reason: &str,
    lean: Option<&str>,
    backend: &aida_core::CachedGitBackend,
    store_path: &std::path::Path,
    host: Option<&std::path::Path>,
) -> Result<()> {
    let category = punt::parse_punt_category(category).map_err(|e| anyhow::anyhow!(e))?;

    let req = backend
        .get_requirement_unambiguous(id)? // trace:TASK-1468 | ai:claude
        .ok_or_else(|| not_found::requirement_not_found(id, Some(store_path)))?;
    let display_id = req.spec_id.clone().unwrap_or_else(|| id.to_string());

    // trace:BUG-3017 | ai:codex
    #[cfg(test)]
    if let Some(comment) = COMMENT_BEFORE_PUNT.take() {
        backend.update_spec_atomically(&req, |row| row.add_comment(comment))?;
    }
    let raised_by = std::env::var("AIDA_SESSION_ROLE")
        .ok()
        .filter(|r| !r.is_empty());
    let now = chrono::Utc::now();

    let attention = AttentionReason {
        category,
        detail: reason.to_string(),
        lean: lean.map(|s| s.to_string()),
        raised_by: raised_by.clone(),
        raised_at: now,
    };
    let mut refused = None;
    let updated = backend.update_spec_atomically(&req, |req| {
        let next = RequirementStatus::NeedsAttention;
        if forbidden_attention_transition(&req.status, &next).is_some() {
            refused = Some(req.status.clone());
            return;
        }
        // trace:BUG-1637 | ai:claude
        let from = std::mem::replace(&mut req.status, next);
        record_caller_status_transition(req, &from);
        req.attention_reason = Some(attention);
        req.modified_at = now;
    })?;
    updated.ok_or_else(|| not_found::requirement_not_found(id, Some(store_path)))?;
    if let Some(status) = refused {
        anyhow::bail!(
            "{display_id} is {} — only an In Progress spec can be punted \
             (punting is the \"I was working this and hit a fork\" move). \
             Take it to In Progress first if you mean to pause it.",
            status
        );
    }
    record_role_activity(&display_id, "punt");

    // Append the punt ledger record (`.aida/punts.jsonl`). Best-effort — a
    // ledger-write failure must not undo the status flip, which is the
    // load-bearing part; warn and continue. trace:STORY-325 | ai:claude
    if let Ok(project_root) = host.map_or_else(find_project_root, |root| Ok(root.to_path_buf())) {
        let record = punt::PuntRecord {
            timestamp: now,
            spec: display_id.clone(),
            category,
            detail: reason.to_string(),
            lean: lean.map(|s| s.to_string()),
            raised_by: raised_by.clone(),
            resolution_path: "punted".to_string(),
            // STORY-306 advisor fields — a plain implementer punt the advisor
            // has not yet judged; the orchestrator's advisor tier fills these.
            classification: None,
            escalation_reason: None,
            answer: None,
            answered_by: None,
            decision: None,
            principle_link: None,
            calibration_pair: None,
            paused_at: Some(now),
            resolved_at: None,
        };
        if let Err(e) = punt::append_to_ledger(&project_root, &record) {
            eprintln!(
                "{} could not write punt ledger record: {e}",
                "Note:".dimmed()
            );
        }
    }

    // STORY-276: when an `--auto-complete` orchestrator launched this session
    // it set `AIDA_PUNT_SIGNAL_FILE` to a path it watches. Drop the signal
    // there so the orchestrator learns the spec was punted — not shipped —
    // once the implementer session exits. Best-effort: a missing var means a
    // standalone `aida punt` with no orchestrator, and a write failure must
    // not undo the status flip. trace:STORY-276 | ai:claude
    // trace:BUG-3017 | ai:codex — the host already wrote its own veto.
    if let Some(signal_path) = std::env::var(punt::SIGNAL_FILE_ENV)
        .ok()
        .filter(|s| host.is_none() && !s.is_empty())
    {
        let signal = punt::PuntSignal {
            spec: display_id.clone(),
            category,
            detail: reason.to_string(),
            lean: lean.map(|s| s.to_string()),
        };
        if let Err(e) = punt::write_signal(std::path::Path::new(&signal_path), &signal) {
            eprintln!("{} could not write punt signal file: {e}", "Note:".dimmed());
        }
    }

    println!(
        "{} {display_id} → {}",
        "Punted".magenta().bold(),
        "Needs Attention".magenta().bold()
    );
    println!("  {}  {category}", "Category:".dimmed());
    println!("  {}    {reason}", "Reason:".dimmed());
    if let Some(l) = lean {
        println!("  {}      {l}", "Lean:".dimmed());
    }
    println!(
        "{}",
        "The spec is paused awaiting triage. An orchestrator can continue to \
         the next item."
            .dimmed()
    );
    println!(
        "{}",
        format!(
            "Triage: `aida findings` lists it · resume with \
             `aida edit {display_id} --status in-progress` · \
             drop with `--status rejected`."
        )
        .dimmed()
    );

    // TASK-349: a blocked-dependency punt names the work it's blocked on — that
    // dependency belongs in the requirement graph as a blocked-by edge, not
    // just in the punt prose. If the reason/lean text named blocker spec(s),
    // nudge the operator to record the edge. A suggestion, not an auto-file:
    // id-parsing from free text is best-effort, so the operator confirms.
    // trace:TASK-349 | ai:claude
    if let Some(suggestion) = punt::suggest_blocked_by(&display_id, category, reason, lean) {
        let blockers = suggestion.blockers.join(", ");
        println!(
            "{} Looks blocked on {blockers} — record it in the graph so \
             `aida graph blocked-by {display_id}` sees the dependency:",
            crate::glyph(crate::glyphs::Glyph::Info).cyan()
        );
        println!("  {}", suggestion.suggested_command().cyan());
    }

    Ok(())
}

/// Send a best-effort notification message into `recipient`'s mailbox (the
/// fast local layer; STORY-643 auto-sync propagates it to other clones on the
/// next pull/push). Reuses the existing message-send path — no new notification
/// system. Failures are swallowed with a dimmed warning so a mailbox problem
/// never breaks the verb that triggered the notice (assign / comment).
/// trace:STORY-644 | ai:claude
pub(crate) fn send_notification(
    store_path: &std::path::Path,
    sender: &str,
    recipient: &str,
    body: String,
) {
    send_notification_with_deliveries(store_path, sender, recipient, body, |_| Ok(None));
}

/// [`send_notification`] to a resolved recipient: the message carries the
/// delivery record the shared send helper gives it (a role cohort or a
/// relay run), exactly as an explicit send would.
// trace:STORY-1843 | ai:claude
pub(crate) fn send_resolved_notification(
    store_path: &std::path::Path,
    sender: &str,
    recipient: &crate::mailbox_resolver::ResolvedRecipient,
    body: String,
) {
    send_notification_with_deliveries(store_path, sender, &recipient.address, body, |id| {
        // A mention never queues and is never refused for want of a reader
        // UUID: a role whose readers all lack one gets the mention as plain
        // role mail, as before delivery records. trace:STORY-1843 | ai:claude
        if let Some(cohort) = recipient
            .cohort
            .as_ref()
            .filter(|c| !c.queued && c.readers.is_empty())
        {
            for label in &cohort.uuidless {
                eprintln!(
                    "  {}",
                    format!(
                        "warning: {label} has no recipient UUID; the mention is plain role mail"
                    )
                    .dimmed()
                );
            }
            return Ok(None);
        }
        let (sidecar, warnings) = crate::mailbox_resolver::delivery_sidecar(
            recipient,
            id,
            chrono::Utc::now().timestamp_millis(),
            false,
        )?;
        for warning in warnings {
            eprintln!("  {}", warning.dimmed());
        }
        Ok(sidecar)
    });
}

fn send_notification_with_deliveries(
    store_path: &std::path::Path,
    sender: &str,
    recipient: &str,
    body: String,
    deliveries: impl FnOnce(
        &str,
    ) -> anyhow::Result<Option<aida_core::mailbox_delivery::DeliverySidecar>>,
) {
    use aida_core::mailbox::{Intent, Message, Recipient};
    // TASK-1766: trim recipient id so Recipient::Agent stores the same trimmed
    // id that recipient_id_rejection validates. trace:TASK-1766 | ai:antigravity
    let recipient = recipient.trim();
    // BUG-2132: never open a mailbox for a junk id (a flag, a number, a spec
    // ID, a line ref) — that mail is never read. trace:BUG-2132 | ai:claude
    if aida_core::mailbox::recipient_id_rejection(recipient).is_some() {
        return;
    }
    let project_root = match store_path.parent() {
        Some(p) => p,
        None => return,
    };
    let id = uuid::Uuid::new_v4().to_string();
    let sidecar = match deliveries(&id) {
        Ok(sidecar) => sidecar,
        Err(e) => {
            eprintln!(
                "  {}",
                format!("(could not send mailbox notice to {recipient}: {e})").dimmed()
            );
            return;
        }
    };
    let msg = Message {
        subject: None,
        id: id.clone(),
        thread_id: id,
        from: sender.to_string(),
        to: Recipient::Agent(recipient.to_string()),
        timestamp: chrono::Utc::now().timestamp_millis(),
        in_reply_to: None,
        body,
        urgent: false,
        intent: Intent::Fyi,
        retracted: false,
        deleted: false,
        archived: false,
        // The caller names `sender` explicitly (a fixed system/CLI identity,
        // e.g. "web", "aida-session-reap"), not an ambiguous env fallback.
        // trace:BUG-1533 | ai:claude
        from_source: aida_core::mailbox::SenderSource::Explicit,
        from_role: None,
        from_seat: None,
        from_session: None,
        from_vendor: None,
        relayed_from: None,
    };
    if let Err(e) =
        mailbox_store::write_message_with_deliveries(project_root, &msg, sidecar.as_ref())
    {
        eprintln!(
            "  {}",
            format!("(could not send mailbox notice to {recipient}: {e})").dimmed()
        );
    }
}

/// Extract distinct `@mention` handles from free text (STORY-644). Conservative
/// word-boundary parse: a `@` that is NOT preceded by a word char (so `foo@bar`
/// email locals and `a@b` are ignored) followed by `[A-Za-z0-9_.-]+`, ignoring
/// any `@` inside Markdown backtick code spans/fences (TASK-1766). The
/// trailing run is trimmed of `.` and `-` so sentence punctuation (`@bob.`) and
/// hyphen-tails don't leak into the handle. Returns handles in first-seen order,
/// deduped. trace:STORY-644 | ai:claude
// trace:TASK-1766 | ai:antigravity
pub(crate) fn extract_mentions(text: &str) -> Vec<String> {
    extract_raw_mention_tokens(text)
        .into_iter()
        .filter(|h| is_mention_handle(h))
        .collect()
}

/// Extract all `@token` candidates outside backtick code spans that pass
/// non-code/non-spec/non-numeric shape checks, including all-uppercase handles
/// such as `@QA` or `@ADVISOR`.
// trace:TASK-1766 | ai:antigravity
pub(crate) fn extract_mention_candidates(text: &str) -> Vec<String> {
    extract_raw_mention_tokens(text)
        .into_iter()
        .filter(|h| is_mention_candidate(h))
        .collect()
}

// trace:TASK-1766 | ai:antigravity
fn extract_raw_mention_tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        // TASK-1766: skip backtick-delimited inline code spans (`...`, ``...``)
        // and fenced code blocks (```...```) so `@param`, `@dataclass`, etc.
        // inside code spans are never extracted as mentions.
        if chars[i] == '`' {
            let mut tick_len = 0usize;
            while i + tick_len < chars.len() && chars[i + tick_len] == '`' {
                tick_len += 1;
            }
            let mut k = i + tick_len;
            let mut close_end = None;
            while k < chars.len() {
                if chars[k] == '`' {
                    let mut run = 0usize;
                    while k + run < chars.len() && chars[k + run] == '`' {
                        run += 1;
                    }
                    if run == tick_len || (tick_len >= 3 && run >= tick_len) {
                        close_end = Some(k + run);
                        break;
                    }
                    k += run;
                } else {
                    k += 1;
                }
            }
            if let Some(end) = close_end {
                i = end;
                continue;
            } else if tick_len >= 3 {
                // Unclosed fenced code block extends to end of text.
                break;
            } else {
                i += tick_len;
                continue;
            }
        }
        if chars[i] == '@' {
            // Word-boundary: skip `foo@bar` (email local-part / handle-in-word)
            // and a `:`/`/` that ends a line-ref or path (`main.rs:@L4425`,
            // `src/x/@y`), while prose such as `cc:@advisor` still mentions.
            // trace:TASK-1766 | ai:claude
            let prev_is_word = i > 0 && {
                let p = chars[i - 1];
                p.is_alphanumeric()
                    || p == '_'
                    || ((p == ':' || p == '/') && follows_line_ref_shape(&chars[..i - 1]))
            };
            if !prev_is_word {
                let mut j = i + 1;
                while j < chars.len() {
                    let c = chars[j];
                    if c.is_alphanumeric() || c == '_' || c == '.' || c == '-' {
                        j += 1;
                    } else {
                        break;
                    }
                }
                let raw: String = chars[i + 1..j].iter().collect();
                // Trim trailing sentence punctuation so `@bob.` -> `bob`.
                let handle = raw.trim_end_matches(['.', '-']).to_string();
                if !handle.is_empty() && !out.contains(&handle) {
                    out.push(handle);
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Whether the non-whitespace run ending `before` looks like a source path or
/// line ref (`main.rs`, `main.rs:47`, `src/x`), so a `:`/`/` after it and
/// before `@` is part of that reference rather than prose.
// trace:TASK-1766 | ai:claude
fn follows_line_ref_shape(before: &[char]) -> bool {
    let start = before
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |k| k + 1);
    let run = &before[start..];
    run.last().is_some_and(|c| c.is_ascii_digit()) || run.iter().any(|c| *c == '.' || *c == '/')
}

/// BUG-2132 / TASK-1766: whether an `@token` in comment prose is a candidate
/// mention handle (excluding flags, bare numbers, spec IDs, line refs, source
/// filenames, and hex commit SHAs).
// trace:BUG-2132 | ai:claude
// trace:TASK-1766 | ai:antigravity
fn is_mention_candidate(handle: &str) -> bool {
    const SOURCE_EXTS: &[&str] = &[
        ".rs", ".md", ".toml", ".json", ".yaml", ".yml", ".ts", ".tsx", ".js", ".py", ".sh",
    ];
    aida_core::mailbox::recipient_id_rejection(handle).is_none()
        && !SOURCE_EXTS.iter().any(|ext| handle.ends_with(ext))
        && !aida_core::mailbox::looks_like_hex_sha(handle)
}

/// BUG-2132: whether an `@token` in comment prose is plausibly a person or
/// agent rather than code-ish text when no roster/registry is consulted.
// trace:BUG-2132 | ai:claude
fn is_mention_handle(handle: &str) -> bool {
    is_mention_candidate(handle) && handle.chars().any(|c| c.is_lowercase())
}

/// TASK-1766: resolve `@mention` tokens in comment text against the project's
/// known mailbox recipients (canonical roles, role files, registered agents,
/// and the people roster), delivering each under its stored spelling.
/// Returns `(deliverable_handles, warnings)`:
/// - Known handles (including all-uppercase handles like `@QA` or `@ADVISOR`
///   when present in the roster/registry) are returned in `deliverable_handles`.
/// - Unknown handles (including unknown all-uppercase handles like `@QA`) are
///   dropped with a warning and NEVER delivered, preventing phantom inboxes.
/// - Spec-ID-shaped, numeric, flag, line-ref, source-file, and hex-SHA tokens
///   never count as mentions at all.
// trace:TASK-1766 | ai:antigravity
pub(crate) fn resolve_comment_mentions(
    store_root: &std::path::Path,
    comment_author: &str,
    text: &str,
) -> (Vec<String>, Vec<String>) {
    let (resolved, warnings) = resolve_comment_mention_recipients(store_root, comment_author, text);
    (resolved.into_iter().map(|r| r.address).collect(), warnings)
}

/// [`resolve_comment_mentions`] keeping each resolution, so delivery goes
/// through the shared send helper.
// trace:STORY-1843 | ai:claude
pub(crate) fn resolve_comment_mention_recipients(
    store_root: &std::path::Path,
    comment_author: &str,
    text: &str,
) -> (Vec<crate::mailbox_resolver::ResolvedRecipient>, Vec<String>) {
    // trace:TASK-1766 | ai:claude — people (team roster, user handles, aliases)
    // are known too, and delivery uses the identity's stored spelling.
    // Resolve known raw tokens before shape filtering, preserving SHA-shaped
    // live names while still dropping unknown code-like tokens.
    // trace:STORY-1843 trace:TASK-1955 | ai:codex
    let candidates = extract_raw_mention_tokens(text);
    if candidates.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let known = crate::known_mailbox_recipients(store_root);
    let project_root = store_root.parent().unwrap_or(store_root);
    let directory = match crate::mailbox_resolver::RecipientDirectory::load_for_send(
        project_root,
        store_root,
    ) {
        Ok(directory) => directory,
        Err(error) => {
            return (
                Vec::new(),
                vec![format!("mention delivery refused: {error}")],
            )
        }
    };
    let author_trimmed = comment_author.trim();
    let mut deliverable = Vec::new();
    let mut warnings = directory.warnings().to_vec();
    for handle in candidates {
        let trimmed = handle.trim();
        if trimmed.eq_ignore_ascii_case(author_trimmed)
            || (!known.contains_key(&trimmed.to_lowercase()) && !is_mention_candidate(trimmed))
        {
            continue;
        }
        match directory.resolve_mention(trimmed) {
            Ok(mut resolved) => {
                if let Some(note) = resolved.reader_notice.take() {
                    warnings.push(note);
                }
                if !deliverable
                    .iter()
                    .any(|r: &crate::mailbox_resolver::ResolvedRecipient| {
                        r.address == resolved.address
                    })
                {
                    deliverable.push(resolved);
                }
            }
            Err(error) => {
                // Presentation only: a comment mention is not an explicit send.
                // trace:STORY-1843 | ai:codex
                let message = error.to_string();
                let detail = message.strip_prefix("send refused: ").unwrap_or(&message);
                warnings.push(format!("@{trimmed}: {detail}; mention dropped"));
            }
        }
    }
    (deliverable, warnings)
}

/// One-line snippet of `text` for a mention notice: collapsed whitespace,
/// truncated to `max` chars with an ellipsis. trace:STORY-644 | ai:claude
pub(crate) fn mention_snippet(text: &str, max: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// `aida done <SPEC>` — the newcomer's "I finished it" verb. Marks a spec
/// Completed, the solo end of the capture → build → done loop. Found running a
/// novice's first session: there was no `aida done`, and `aida edit --status
/// completed` is jargon (and authority-gated off a TTY). A human at a terminal
/// IS the authority (TTY satisfies the advisor gate), so for a solo user this
/// just works. trace:TASK-727 | ai:claude
pub(crate) fn handle_done_command(
    id: &str,
    backend: &aida_core::CachedGitBackend,
    store_path: &std::path::Path,
) -> Result<()> {
    use aida_core::RequirementStatus;
    let req = backend
        .get_requirement_unambiguous(id)? // trace:TASK-1468 | ai:claude
        .ok_or_else(|| not_found::requirement_not_found(id, Some(store_path)))?;
    let display_id = req.spec_id.clone().unwrap_or_else(|| id.to_string());
    let already_done = || {
        println!(
            "{} {display_id} is already done.",
            crate::glyph(crate::glyphs::Glyph::Check).green().bold()
        );
        Ok(())
    };
    if matches!(req.status, RequirementStatus::Completed) {
        return already_done();
    }
    if status_advance_requires_advisor_authority(&req.status, &RequirementStatus::Completed)
        && !crate::gate::role_authority::has_advisor_authority()
    {
        // BUG-585: name the ACTUAL escape hatches, not a circular re-run of the
        // same command. A non-TTY agent/script gets nothing new by re-running
        // `aida done`; the working path is a valid session grant established
        // through `aida role enter advisor` at a human TTY.
        // trace:BUG-585 | ai:claude
        anyhow::bail!(
            "marking {display_id} done needs advisor authority. Run `{}` in your own terminal and repeat the command, or ask an advisor session to do it.",
            crate::role::enter_command("advisor") // trace:BUG-3023 | ai:claude
        );
    }
    // BUG-1286 F1: `aida done` is an into-Completed transition and must emit the
    // durable ship record. STORY-1418: the stamp, the persist and the emission
    // go through the one seam so the rule and the call live in one place.
    // trace:BUG-1286 trace:STORY-1418 | ai:claude
    // trace:BUG-2914 | ai:claude
    let root = store_path.parent();
    let authority = if aida_core::conflict::is_terminal_status(&req.status) {
        completion::Authority::Evidence // refused under the lock; nothing to ask
    } else {
        completion::authority_or_withhold(&req, root)?
    };
    let outcome = completion::transition_to_completed_atomically(
        backend,
        &req,
        root,
        &display_id,
        "",
        "done",
        authority,
        |req, prior| {
            // BUG-1637: caller-authored (same identity as before), through the
            // one shared history helper. trace:BUG-1637 | ai:claude
            aida_core::conflict::record_status_transition(req, &current_user_id(None), prior);
        },
    )?;
    let reason = match outcome {
        completion::AtomicCompletion::Completed => None,
        completion::AtomicCompletion::AlreadyCompleted => return already_done(),
        completion::AtomicCompletion::Withheld => Some(completion::CRITERIA_CHANGED.to_string()),
        completion::AtomicCompletion::Gone => Some("it no longer exists".into()),
        completion::AtomicCompletion::Refused(status) => {
            Some(format!("it is {status}, a final status"))
        }
    };
    if let Some(reason) = reason {
        return Err(completion::not_completed(&req, reason));
    }
    record_role_activity(&display_id, "done");
    // STORY-738: `aida done` is always an into-Completed transition (the
    // already-Completed case returned early above), so the human path gets
    // the completion crescendo instead of the flat check-mark `done` line. The
    // agent/TOON surface keeps the terse machine line. trace:STORY-738
    if agent_output_mode() {
        println!(
            "{} {display_id} — {}",
            crate::glyph(crate::glyphs::Glyph::Check).green().bold(),
            "done".green()
        );
    } else {
        render_completion_crescendo(&display_id, &req.title);
    }
    // BUG-1958: `aida done` is an into-Completed transition like `aida edit
    // --status completed`, so it gets the same warn-never-refuse check for a
    // code spec with nothing shipped on the default branch.
    // trace:BUG-1958 | ai:claude
    if let Some(root) = store_path.parent() {
        crate::shipped_linkage::warn_if_completed_without_shipped_commit(root, &req);
    }
    Ok(())
}

/// STORY-738: the completion crescendo. When a spec transitions INTO
/// Completed — the payoff state the thought→merged arc exists for — render a
/// distinct, felt close instead of the flat generic `Updated: <id>` line
/// (which is reused for any tag edit) or the bare check-mark `done` line. The
/// render names the spec + title, shows the arc terminating (filed → built →
/// merged → completed, the loop closed), and points forward to `aida show
/// <id>` for the commit that landed it. Honors STORY-700 AC3 (BINDING): the
/// completion is the felt moment, not a generic done message. Glyphs come
/// from the registry so it stays ascii-safe; the `aida show <id>` breadcrumb
/// is the one deliberate SPEC-ID in the copy (the caller just typed the id,
/// so naming it matches the done/Updated house style).
// trace:STORY-738 | ai:claude
pub(crate) fn render_completion_crescendo(display_id: &str, title: &str) {
    for line in completion_crescendo_lines(display_id, title) {
        println!("{line}");
    }
}

/// Pure renderer for [`render_completion_crescendo`] — returns the rendered
/// (colored) lines so the felt elements are unit-testable without capturing
/// stdout.
// trace:STORY-738 | ai:claude
pub(crate) fn completion_crescendo_lines(display_id: &str, title: &str) -> Vec<String> {
    use crate::glyphs::Glyph;
    let check = crate::glyph(Glyph::Check);
    let arrow = crate::glyph(Glyph::Arrow);
    let sub = crate::glyph(Glyph::SubArrow);
    let mut lines = Vec::new();
    lines.push(format!(
        "{} {} reached {} — the loop closed.",
        check.green().bold(),
        display_id.bold(),
        "Completed".green().bold()
    ));
    let title = title.trim();
    if !title.is_empty() {
        lines.push(format!("  {}", title.dimmed()));
    }
    let arc = format!("filed {arrow} built {arrow} merged {arrow} completed");
    lines.push(format!("  {} {}", sub.dimmed(), arc.dimmed()));
    lines.push(format!(
        "  {} {}  to see the commit that landed it.",
        sub.dimmed(),
        format!("aida show {display_id}").cyan()
    ));
    lines
}

/// STORY-738: is this status edit a transition INTO Completed? True only when
/// the prior status was something other than Completed and the new canonical
/// status is `Completed` — a no-op re-set of an already-Completed spec is not
/// a crescendo moment.
// trace:STORY-738 | ai:claude
pub(crate) fn is_into_completed_transition(
    old: &aida_core::RequirementStatus,
    new_canonical: &str,
) -> bool {
    !matches!(old, aida_core::RequirementStatus::Completed) && new_canonical == "Completed"
}

/// STORY-738: which render the `aida edit` status-change path emits. The
/// crescendo fires only on a true into-Completed transition AND only on the
/// human surface; the agent/TOON path and every non-completion edit keep the
/// flat Updated line.
// trace:STORY-738 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EditCompletionRender {
    Crescendo,
    Updated,
}

pub(crate) fn edit_completion_render(
    into_completed: bool,
    agent_mode: bool,
) -> EditCompletionRender {
    if into_completed && !agent_mode {
        EditCompletionRender::Crescendo
    } else {
        EditCompletionRender::Updated
    }
}

#[cfg(test)]
#[path = "tests/story_738_completion_crescendo_tests.rs"]
mod story_738_completion_crescendo_tests;

/// Local truncate helper for archive listings; mirrors `history::shorten`.
/// Char-boundary-safe: titles carry emoji/unicode (e.g. the pause/arrow glyphs),
/// so slicing by raw byte index panics mid-codepoint. Truncate by chars instead.
// trace:BUG-424 | ai:claude
pub(crate) fn shorten_text(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// TASK-730: when the default `aida list` view (no status filter) shows a MIX of
/// finished and unfinished work, point a returning user at `aida list open` —
/// the "what's left to do" view they'd otherwise never discover (Completed
/// specs stay visible until archived, by design). No tip when everything's done
/// or everything's open, or when a status filter is already applied.
// trace:TASK-730 | ai:claude
pub(crate) fn maybe_print_whats_left_tip(
    status_filter: Option<&str>,
    reqs: &[aida_core::RequirementSummary],
) {
    if status_filter.is_some() {
        return;
    }
    let has_done = reqs
        .iter()
        .any(|r| r.status.eq_ignore_ascii_case("completed"));
    let has_open = reqs
        .iter()
        .any(|r| !r.status.eq_ignore_ascii_case("completed"));
    if has_done && has_open {
        println!(
            "{}",
            "  Tip: `aida list open` shows just what's left to do.".dimmed()
        );
    }
}

/// STORY-584 (criterion 4): in the `--deferred` view, print each spec's revisit
/// trigger so the operator can scan "what is primed, and what brings each back."
/// The trigger comes from the `deferred_until` field when set; for rows deferred
/// only via a legacy `deferred:*` parking tag, fall back to the tag's suffix
/// (e.g. `deferred:stabilization-first` → "stabilization-first"). Prints nothing
/// outside the deferred view or when no rows carry a discoverable trigger.
/// trace:STORY-584 | ai:claude
pub(crate) fn print_deferred_triggers(deferred_view: bool, reqs: &[aida_core::RequirementSummary]) {
    if !deferred_view || reqs.is_empty() {
        return;
    }
    // Derive a trigger string for a row: explicit field first, else the
    // suffix of the first `deferred:*` tag.
    let trigger_of = |r: &aida_core::RequirementSummary| -> Option<String> {
        if let Some(cond) = r.deferred_until.as_deref() {
            if !cond.is_empty() {
                // Canonicalize typed triggers; legacy text remains readable until migration.
                // trace:STORY-2402 | ai:codex
                return Some(
                    cond.parse::<aida_core::condition::Condition>()
                        .map(|condition| condition.to_string())
                        .unwrap_or_else(|_| cond.to_string()),
                );
            }
        }
        r.tags
            .iter()
            .find_map(|t| t.strip_prefix("deferred:"))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };

    println!("\n{}", "Revisit triggers:".bold());
    for r in reqs {
        let display_id = r
            .agreed_id
            .as_deref()
            .or(r.spec_id.as_deref())
            .unwrap_or("?");
        match trigger_of(r) {
            Some(cond) => println!("  {}  {}", display_id.bold(), cond.dimmed()),
            None => println!(
                "  {}  {}",
                display_id.bold(),
                "(no trigger — set one with `aida defer <id> --until \"…\"`)".dimmed()
            ),
        }
    }
}

pub(crate) fn handle_punts_command(cmd: PuntsCommand) -> Result<()> {
    let project_root = find_project_root()?;
    let records = punt::read_ledger(&project_root);

    match cmd {
        PuntsCommand::List {
            spec,
            category,
            resolution,
            all,
        } => {
            let mut filtered = records;
            // BUG-674: hide auto-filed session-end visibility warnings by
            // default so genuine decision-punts aren't buried; `--all` shows
            // them. trace:BUG-674 | ai:claude
            if !all {
                filtered.retain(|r| !punt::is_session_end_noise(r));
            }
            if let Some(s) = spec {
                filtered.retain(|r| r.spec.eq_ignore_ascii_case(&s));
            }
            if let Some(c) = category {
                filtered.retain(|r| r.category.to_string().eq_ignore_ascii_case(&c));
            }
            if let Some(r) = resolution {
                filtered.retain(|rec| rec.resolution_path.eq_ignore_ascii_case(&r));
            }

            if filtered.is_empty() {
                println!("No punt records found matching criteria.");
                return Ok(());
            }

            println!(
                "{:<24} {:<12} {:<20} {:<12} {}",
                "TIMESTAMP".dimmed(),
                "SPEC".dimmed(),
                "RESOLUTION PATH".dimmed(),
                "DECISION".dimmed(),
                "DETAIL".dimmed()
            );
            println!("{}", "─".repeat(80).dimmed());
            for r in filtered {
                let ts = r.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();
                let dec = r.decision.as_deref().unwrap_or("-");
                let dec_colored = match dec {
                    "resolved" => dec.green(),
                    "escalated" => dec.red(),
                    "deferred" => dec.yellow(),
                    _ => dec.normal(),
                };
                let res_colored = match r.resolution_path.as_str() {
                    "advisor-resolved" => r.resolution_path.green(),
                    "escalated-to-human" => r.resolution_path.red(),
                    "punted" => r.resolution_path.yellow(),
                    _ => r.resolution_path.normal(),
                };
                println!(
                    "{:<24} {:<12} {:<20} {:<12} {}",
                    ts.dimmed(),
                    r.spec.cyan().bold(),
                    res_colored,
                    dec_colored,
                    r.detail
                );
            }
        }
        PuntsCommand::Analyze { all } => {
            // BUG-674: exclude auto-filed session-end visibility warnings from
            // the analytics by default (they are not decision-punts); `--all`
            // includes them. trace:BUG-674 | ai:claude
            let records: Vec<punt::PuntRecord> = if all {
                records
            } else {
                records
                    .into_iter()
                    .filter(|r| !punt::is_session_end_noise(r))
                    .collect()
            };
            let total = records.len();
            if total == 0 {
                println!("The punt ledger is empty.");
                return Ok(());
            }

            let mut punted_count = 0;
            let mut resolved_count = 0;
            let mut escalated_count = 0;
            let mut total_judged = 0;

            let mut category_counts = std::collections::HashMap::new();
            let mut classification_counts = std::collections::HashMap::new();
            let mut durations = Vec::new();

            for r in &records {
                *category_counts.entry(r.category).or_insert(0) += 1;
                if let Some(ref cls) = r.classification {
                    *classification_counts.entry(cls.clone()).or_insert(0) += 1;
                }

                // BUG-674: only a genuinely OPEN record is "Awaiting Triage".
                // Resolved / escalated (incl. the CLI/MCP direct-close slugs)
                // land in their own buckets; dismissed + shelved-by-failure
                // records are closed and counted in neither triage bucket.
                if punt::is_open(r) {
                    punted_count += 1;
                } else if r.resolution_path == "advisor-resolved"
                    || r.resolution_path == punt::RESOLUTION_HUMAN_RESOLVED
                    || r.decision.as_deref() == Some("resolved")
                {
                    resolved_count += 1;
                    total_judged += 1;
                } else if r.resolution_path == "escalated-to-human"
                    || r.decision.as_deref() == Some("escalated")
                {
                    escalated_count += 1;
                    total_judged += 1;
                }

                if let (Some(paused), Some(resolved)) = (r.paused_at, r.resolved_at) {
                    if resolved >= paused {
                        durations.push(resolved.signed_duration_since(paused));
                    }
                }
            }

            let escalation_rate = if total_judged > 0 {
                (escalated_count as f64 / total_judged as f64) * 100.0
            } else {
                0.0
            };

            println!("{}", "◆ AIDA Punt Ledger Analytics ◆".magenta().bold());
            println!(
                "{}",
                "──────────────────────────────────────────────────".dimmed()
            );
            println!(
                "{:<30} {}",
                "Total Recorded Punts:",
                total.to_string().bold()
            );
            println!(
                "{:<30} {}",
                "  Punted (Awaiting Triage):",
                punted_count.to_string().yellow()
            );
            println!(
                "{:<30} {}",
                "  Resolved by Advisor:",
                resolved_count.to_string().green()
            );
            println!(
                "{:<30} {}",
                "  Escalated to Human:",
                escalated_count.to_string().red()
            );
            println!(
                "{:<30} {:.1}% ({}/{})",
                "Escalation Rate (Advisor):", escalation_rate, escalated_count, total_judged
            );

            if !durations.is_empty() {
                let total_sec: i64 = durations.iter().map(|d| d.num_seconds()).sum();
                let avg_sec = total_sec / durations.len() as i64;
                let avg_duration = chrono::Duration::seconds(avg_sec);
                println!(
                    "{:<30} {}m {}s",
                    "Average Resolution Time:",
                    avg_duration.num_minutes(),
                    avg_duration.num_seconds() % 60
                );
            }

            println!("\n{}", "Category Breakdown:".bold());
            let mut categories: Vec<_> = category_counts.into_iter().collect();
            categories.sort_by(|a, b| b.1.cmp(&a.1));
            for (cat, count) in categories {
                println!(
                    "  {:<28} {}",
                    cat.to_string().blue(),
                    count.to_string().bold()
                );
            }

            println!(
                "\n{}",
                "Classification Triage Patterns (Question Shapes):".bold()
            );
            if classification_counts.is_empty() {
                println!("  No classifications recorded yet.");
            } else {
                let mut classes: Vec<_> = classification_counts.into_iter().collect();
                classes.sort_by(|a, b| b.1.cmp(&a.1));
                for (cls, count) in classes {
                    println!("  {:<28} {}", cls.cyan(), count.to_string().bold());
                }
            }
            println!(
                "{}",
                "──────────────────────────────────────────────────".dimmed()
            );
        }
        PuntsCommand::Resolve {
            id,
            answer,
            reasoning,
            classification,
        } => {
            // BUG-674: resolve via the shared core (parity with the
            // `resolve_punt` MCP tool) — writes the orchestrator resume
            // response AND closes the open ledger record(s). trace:BUG-674
            let reasoning =
                reasoning.unwrap_or_else(|| "resolved via `aida punts resolve`".to_string());
            let (path, closed) = punt::resolve_punt_core(
                &project_root,
                &id,
                &answer,
                &reasoning,
                classification,
                Some("cli"),
            )?;
            if closed == 0 {
                println!(
                    "No open punt found for {} — wrote resolution response to {}.",
                    id.cyan(),
                    path.display().to_string().dimmed()
                );
            } else {
                println!(
                    "{} Resolved {} and closed {} ledger record{}. A live drain resumes on the response.",
                    glyph(crate::glyphs::Glyph::Check).green(),
                    id.cyan(),
                    closed,
                    if closed == 1 { "" } else { "s" }
                );
            }
        }
        PuntsCommand::Dismiss { id, reason } => {
            // BUG-674: dismiss just closes the ledger record — no orchestrator
            // response (a dismissed punt does not resume an implementer).
            let closed = punt::dismiss_punt_core(&project_root, &id, Some("cli"))?;
            if closed == 0 {
                println!("No open punt found for {}.", id.cyan());
            } else {
                let note = reason.map(|r| format!(" ({r})")).unwrap_or_default();
                println!(
                    "{} Dismissed {} — closed {} ledger record{}{}.",
                    glyph(crate::glyphs::Glyph::Check).green(),
                    id.cyan(),
                    closed,
                    if closed == 1 { "" } else { "s" },
                    note
                );
            }
        }
        PuntsCommand::Escalate {
            id,
            reasoning,
            escalation_reason,
            classification,
        } => {
            // BUG-674: escalate via the shared core (parity with the
            // `escalate_punt` MCP tool) — writes the park response AND closes
            // the ledger record as escalated-to-human. trace:BUG-674
            let (path, closed) = punt::escalate_punt_core(
                &project_root,
                &id,
                &reasoning,
                escalation_reason,
                classification,
                Some("cli"),
            )?;
            if closed == 0 {
                println!(
                    "No open punt found for {} — wrote escalation response to {}.",
                    id.cyan(),
                    path.display().to_string().dimmed()
                );
            } else {
                println!(
                    "{} Escalated {} to a human and closed {} ledger record{}.",
                    glyph(crate::glyphs::Glyph::Warning).yellow(),
                    id.cyan(),
                    closed,
                    if closed == 1 { "" } else { "s" }
                );
            }
        }
        PuntsCommand::Read { id } => {
            // Most recent record for the spec is the live one (mirrors the
            // `read_punt` MCP tool). trace:BUG-674
            let record = records
                .iter()
                .rev()
                .find(|r| r.spec.eq_ignore_ascii_case(&id))
                .ok_or_else(|| {
                    anyhow::anyhow!("No punt record found in ledger for spec ID '{}'", id)
                })?;
            println!("{}", serde_json::to_string_pretty(record)?);
        }
        PuntsCommand::Promote { id, memory_name } => {
            let record = records
                .iter()
                .find(|r| r.spec.eq_ignore_ascii_case(&id))
                .ok_or_else(|| {
                    anyhow::anyhow!("No punt record found in ledger for spec ID '{}'", id)
                })?;

            let target_path = if memory_name.starts_with("docs/") {
                project_root.join(&memory_name)
            } else if memory_name.starts_with("discipline/") {
                project_root.join("docs").join(&memory_name)
            } else {
                project_root.join(&memory_name)
            };

            if let Some(parent) = target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }

            let title = record.classification.as_deref().unwrap_or(&record.detail);
            let slug = memory_name
                .trim_end_matches(".md")
                .replace(['/', ' ', '-'], "_");
            let date_str = chrono::Utc::now().format("%Y-%m-%d").to_string();

            let mut content = String::new();
            if !target_path.exists() {
                content.push_str(&format!(
                    "# {}\n\n\
                     **Last updated**: {}\n\
                     **Principle Trace**: `feedback_{}` | `{}`\n\n\
                     ## Context & Design Fork\n\
                     - **Spec**: {}\n\
                     - **Category**: {}\n\
                     - **Raised By**: {}\n\
                     - **Resolution Path**: {}\n\n\
                     ## Decision / Principle\n\
                     {}\n",
                    title,
                    date_str,
                    slug,
                    record.spec,
                    record.spec,
                    record.category,
                    record.raised_by.as_deref().unwrap_or("unknown"),
                    record.resolution_path,
                    record
                        .answer
                        .as_deref()
                        .or(record.classification.as_deref())
                        .unwrap_or(&record.detail)
                ));
                std::fs::write(&target_path, &content)?;
                println!(
                    "Created new memory pack entry at: {}",
                    target_path.display().to_string().cyan()
                );
            } else {
                content.push_str(&format!(
                    "\n---\n\n\
                     ## Principle Trace: `feedback_{}` | `{}`\n\
                     - **Spec**: {}\n\
                     - **Category**: {}\n\
                     - **Decision**: {}\n\n\
                     ### Context\n\
                     {}\n\n\
                     ### Resolution\n\
                     {}\n",
                    slug,
                    record.spec,
                    record.spec,
                    record.category,
                    record.decision.as_deref().unwrap_or("-"),
                    record.detail,
                    record
                        .answer
                        .as_deref()
                        .or(record.classification.as_deref())
                        .unwrap_or(&record.detail)
                ));
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&target_path)?;
                file.write_all(content.as_bytes())?;
                println!(
                    "Appended design-fork pattern to existing memory pack entry at: {}",
                    target_path.display().to_string().cyan()
                );
            }

            // Update the record's principle_link in the ledger
            let mut updated_records = records.clone();
            let mut found = false;
            for r in &mut updated_records {
                if r.spec.eq_ignore_ascii_case(&id) {
                    r.principle_link = Some(memory_name.clone());
                    found = true;
                    break;
                }
            }

            if found {
                let path = punt::ledger_path(&project_root);
                let mut file = std::fs::File::create(&path)?;
                for r in &updated_records {
                    let serialized = serde_json::to_string(r)?;
                    use std::io::Write;
                    writeln!(file, "{}", serialized)?;
                }
                println!(
                    "Updated punt record '{}' with principle link to '{}'.",
                    id.cyan(),
                    memory_name.green()
                );
            }
        }
    }

    Ok(())
}

/// Browse and analyze the local design-fork punt ledger.
// trace:STORY-325 | ai:claude
// trace:TASK-956 | ai:claude — hidden from top-level --help (still runs).
#[derive(clap::Parser, Debug)]
#[clap(name = "punts")]
#[clap(hide = true)]
pub(crate) struct PuntsArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::PuntsCommand,
}

// STORY-325: punt ledger CLI command. Dispatched before storage init —
// it reads only `.aida/punts.jsonl`, no requirement store.
// trace:STORY-325 | ai:antigravity
fn run_punts(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> anyhow::Result<()> {
    let args = <PuntsArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let punts_cmd = &args.inner;
    return handle_punts_command(punts_cmd.clone());
}

// trace:STORY-1728 | ai:claude
pub(crate) static PUNTS: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "punts",
    help_after: "punt",
    command: <PuntsArgs as clap::CommandFactory>::command,
    policy: punts_cli_policy,
    run: crate::cmdkit::Handler::Early(run_punts),
};

// The read-only verbs stay open to guest stakeholders; every other verb is
// gated as Write. An unparseable invocation is not treated as a read.
// trace:STORY-1728 | ai:claude
fn punts_cli_policy(matches: &clap::ArgMatches) -> crate::cmdkit::CmdPolicy {
    use crate::cli::PuntsCommand;
    use crate::stakeholder_role::StakeholderAction;
    let read = <PuntsArgs as clap::FromArgMatches>::from_arg_matches(matches).is_ok_and(|args| {
        matches!(
            args.inner,
            PuntsCommand::List { .. } | PuntsCommand::Read { .. }
        )
    });
    crate::cmdkit::CmdPolicy {
        stakeholder: if read {
            StakeholderAction::Read
        } else {
            StakeholderAction::Write
        },
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    }
}

/// Mark a spec done — the simple "I finished it". e.g. `aida done <SPEC>`.
/// A newcomer-friendly shortcut for completing a task without the
/// `edit --status completed` jargon.
// trace:TASK-727 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "done")]
pub(crate) struct DoneArgs {
    /// The spec to mark done.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-015 | ai:claude
    #[clap(value_parser = crate::spec_arg::spec_id)]
    pub spec: String,
}

fn run_done(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    use crate::{handle_done_command, DoneArgs};
    let args = <DoneArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    match &ctx.store {
        None => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Distributed { .. }) => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Git {
            store_path,
            backend,
        }) => {
            use crate::git_backend_cmd::*;
            let (store_path, backend) = (*store_path, *backend);
            match &args {
                DoneArgs { spec } => {
                    // TASK-728: the newcomer's "I finished it" verb. trace:TASK-727
                    handle_done_command(spec, backend, store_path)?;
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
                // TASK-728: `aida done` is a distributed-mode (default) verb. Legacy
                // --centralized mode keeps the explicit edit path. trace:TASK-727
                DoneArgs { .. } => {
                    anyhow::bail!(
                        "`aida done` is available in the default (distributed) mode. In legacy \
                     --centralized mode, use `aida edit <spec> --status completed`."
                    );
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static DONE: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "done",
    // trace:STORY-3962 | ai:codex
    help_after: "harvest",
    command: <DoneArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_done),
};

/// Punt a spec to Needs Attention — pause it with a structured reason
/// instead of guessing past a design-fork. The safety net an autonomous
/// drain reaches for when it hits a decision it cannot safely make.
// trace:STORY-332 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "punt")]
pub(crate) struct PuntArgs {
    /// The spec (UUID or SPEC-ID) to punt. Must currently be In Progress.
    pub id: String,

    /// The kind of obstacle. One of: design-fork, ambiguous-spec,
    /// missing-context, blocked-dependency, other.
    #[clap(long, short = 'c')]
    pub category: String,

    /// Human-readable description of the fork / obstacle that stopped you.
    // trace:BUG-1294 | ai:claude
    #[clap(long, short = 'r', allow_hyphen_values = true)]
    pub reason: String,

    /// Optional best-guess answer if forced to choose — recorded
    /// distinctly from the reason so triage can see the agent's lean.
    // trace:BUG-1294 | ai:claude
    #[clap(long, short = 'l', allow_hyphen_values = true)]
    pub lean: Option<String>,
}

fn run_punt(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    use crate::{handle_punt_command, PuntArgs};
    let args = <PuntArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    match &ctx.store {
        None => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Distributed { .. }) => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Git {
            store_path,
            backend,
        }) => {
            use crate::git_backend_cmd::*;
            let (store_path, backend) = (*store_path, *backend);
            match &args {
                PuntArgs {
                    id,
                    category,
                    reason,
                    lean,
                } => {
                    handle_punt_command(
                        id,
                        category,
                        reason,
                        lean.as_deref(),
                        backend,
                        store_path,
                        None,
                    )?;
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
                PuntArgs { .. } => {
                    // `aida punt` writes the NeedsAttention status + structured punt
                    // metadata; the deprecated SQLite backend does not persist it.
                    // trace:STORY-332 | ai:claude
                    anyhow::bail!(
                        "aida punt requires the distributed git-canonical store \
                     (run `aida init` to migrate, or this project is on the \
                     deprecated --centralized backend)"
                    );
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static PUNT: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "punt",
    help_after: "advisor",
    command: <PuntArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: true,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_punt),
};
