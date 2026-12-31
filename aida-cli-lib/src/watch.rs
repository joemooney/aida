//! `aida watch` — the streaming event classifier (STORY-712 slice 2).
//!
//! # Why this exists
//!
//! Slice 1 ([`crate::events`]) gave the drain an append-only event stream at
//! `.aida/events.jsonl` — one structured line per state change. This slice adds
//! the **cheap consumer**: a `tail -f`-style follow over that stream that
//! classifies every line in code via [`crate::events::EventKind::is_actionable`]
//! and prints **one wake line only on an actionable verb**, staying silent on
//! the benign majority (phase churn, run-started bookkeeping).
//!
//! The intended consumer is the harness `Monitor` tool over
//! `aida watch --emit-wakes`: it blocks on this streaming command and turns each
//! emitted wake line into a session event with **zero token cost while silent**.
//! The supervising LLM session therefore burns nothing until something
//! actionable actually happens.
//!
//! This is a purely **additive, read-only** command — a new reader of slice-1's
//! events; it changes no control flow in the drain.
//!
//! # Where follow mode starts
//!
//! Follow mode seeks to **end-of-file** on start, exactly like `tail -f`: a
//! supervisor arming this command wakes only on events appended *after* it
//! armed. `--once` is the drain-the-backlog mode (classify what is there and
//! exit); `--backlog` is the explicit opt-in to replay history *and then*
//! follow. trace:TASK-146 | ai:claude
//!
//! # Liveness
//!
//! A crashed drain would otherwise leave a `Monitor` blocked forever on a stream
//! that never emits again. So on every follow tick we poll
//! [`crate::drain_state::probe`]; a [`Stale`](crate::drain_state::DrainStatus::Stale)
//! verdict (the recorded orchestrator PID is dead) emits one `WAKE drain-crashed`
//! line and exits, so a supervisor blocked on this command learns the drain died
//! instead of waiting indefinitely.
//!
//! # The verbose debugging feed
//!
//! `--verbose` is the *human* end of the same stream: it implies `--all` (every
//! event, not just the actionable ones) and stamps each line with the event's
//! local wall-clock time and the run correlation id, then appends the raw
//! payload — the fields the one-line hint elides (per-candidate bake-off scores,
//! a punt's spec, a shelve's phase/kind). That is what makes a live drain
//! debuggable: *when* did it happen, *which run* emitted it, and *exactly* what
//! the drain wrote. The wake-lines-only default stays the machine surface.
//! trace:TASK-994 | ai:claude
//!
//! trace:TASK-990 trace:STORY-712 | ai:claude

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use aida_core::mailbox_identity::{canonical_role_name, effective_seat, seat_address};
use anyhow::Result;
use chrono::Local;

use crate::drain_state::{self, DrainStatus};
use crate::events::{self, Event, EventKind};

/// Follow-poll interval — short enough to feel live, not so short it busy-spins.
/// Mirrors `headless_tail::FOLLOW_POLL`.
// trace:TASK-990 | ai:claude
const FOLLOW_POLL: Duration = Duration::from_millis(250);

/// Caller-supplied options for `aida watch`.
#[derive(Debug, Clone, Default)]
pub struct WatchOpts {
    pub seat: Option<String>,
    /// Also print the benign (non-actionable) events as an indented debug feed.
    /// Default (`false`) absorbs them silently — the whole point of the lever.
    pub all: bool,
    /// Preserve each event as JSONL for contract consumers.
    // trace:STORY-1352 | ai:codex
    pub json: bool,
    /// Verbose live-debugging feed: implies [`all`](Self::all), timestamps and
    /// run-tags every line, and appends each event's raw payload.
    // trace:TASK-994 | ai:claude
    pub verbose: bool,
    /// Drain the current backlog, classify it, and exit (cron / test mode).
    /// Without it, the command follows the stream like `tail -f`.
    pub once: bool,
    /// Follow mode only: replay the whole historical backlog before following
    /// instead of starting at end-of-file. Off by default — a fresh follower
    /// wants only what happens from now on.
    // trace:TASK-146 | ai:claude
    pub backlog: bool,
}

// trace:STORY-4638 | ai:claude
/// The selected seat and the role catalog of the mail resolver. A bare
/// address means a role only if it is in the catalog; every other one can be
/// a vendor group, a person or a session, and is printed.
#[derive(Debug, PartialEq, Eq)]
struct SeatFilter {
    selected: String,
    roles: BTreeSet<String>,
}

impl SeatFilter {
    /// A seat that is no role has a holder with some role, whose mail it
    /// reads: no role is another one for it.
    fn is_other_role(&self, name: &str) -> bool {
        let (name, own) = (
            canonical_role_name(name),
            canonical_role_name(&self.selected),
        );
        self.roles.contains(&own) && self.roles.contains(&name) && name != own
    }
}

fn seat_name(raw: &str) -> Option<String> {
    seat_address(raw).map(|address| address["seat:".len()..].to_owned())
}

// The known seats only serve to refuse a misspelled `--seat`.
fn seat_filter(root: &Path, raw: &str) -> Result<SeatFilter> {
    use crate::mailbox_resolver::{builtin_roles, listed_roles};
    let mut roles: BTreeSet<_> = builtin_roles().into_keys().collect();
    match listed_roles(root) {
        Ok(listed) => roles.extend(listed.into_keys()),
        Err(e) => eprintln!("warning: role files unavailable: {e:#}"),
    }
    let mut known = crate::seat_rotation::handoff_seats(root);
    known.extend(roles.iter().cloned());
    for (_, agent) in crate::agent_registry::load_entries(root) {
        known.extend(effective_seat(agent.role.as_deref(), agent.seat.as_deref()));
    }
    match crate::maintenance_schedule::scheduled_seats(root) {
        Ok(seats) => known.extend(seats),
        Err(e) => eprintln!("warning: scheduled seats unavailable: {e:#}"),
    }
    let known: BTreeSet<_> = known.iter().filter_map(|name| seat_name(name)).collect();
    let Some(selected) = seat_name(raw).filter(|name| known.contains(name)) else {
        let names = known.into_iter().collect::<Vec<_>>().join(", ");
        anyhow::bail!("unknown seat '{raw}' (known seats: {names})");
    };
    Ok(SeatFilter { selected, roles })
}

/// The rendering levers, resolved once and threaded through the follow
/// loop so the debug feed and the default wake feed share one code path.
// trace:TASK-994 | ai:claude
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Feed<'a> {
    seat: Option<&'a SeatFilter>,
    /// Surface the benign (non-actionable) events too.
    all: bool,
    json: bool,
    /// Stamp each line with local time + run tag and append the raw payload.
    verbose: bool,
}

impl<'a> Feed<'a> {
    /// Resolve the caller's flags. `--verbose` **implies** `--all`: a debugging
    /// feed that still swallowed the benign majority would hide exactly the
    /// phase churn you turned it on to watch.
    // trace:TASK-994 | ai:claude
    fn from_opts(opts: &WatchOpts, seat: Option<&'a SeatFilter>) -> Self {
        Self {
            seat,
            all: opts.all || opts.verbose,
            json: opts.json,
            verbose: opts.verbose,
        }
    }
}

/// Top-level entry point — invoked from the early command dispatch in `main.rs`
/// (read-only; needs no storage handle).
// trace:TASK-990 | ai:claude
pub fn handle_watch(project_root: &Path, opts: &WatchOpts) -> Result<()> {
    let path = events::events_path(project_root);
    let filter = match &opts.seat {
        Some(raw) => Some(seat_filter(project_root, raw)?),
        None => None,
    };
    let feed = Feed::from_opts(opts, filter.as_ref());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    // The verbose header goes to STDERR, never stdout: stdout is the wake
    // stream a `Monitor`/`grep` consumer parses, and a banner there would read
    // as an event. On stderr it is visible to the human running the feed and
    // invisible to a pipe. trace:TASK-994 | ai:claude
    if feed.verbose {
        eprintln!(
            "feed: {} — {}",
            path.display(),
            if opts.once {
                "classifying the existing backlog, then exiting"
            } else if opts.backlog {
                "replaying the backlog, then following"
            } else {
                "following from end of file"
            }
        );
        eprintln!("cols: time · run · WAKE|benign · verb · spec — hint · payload");
    }

    // `--once` drains the current backlog and exits — that is the documented
    // catch-up mode. Follow mode instead starts at end-of-file like `tail -f`
    // so a fresh supervisor wakes only on events appended *after* it armed;
    // replaying a months-old backlog burned a wake plus tokens on stale noise
    // (and risked the Monitor being auto-stopped for volume). `--backlog`
    // opts back into the historical replay-then-follow behavior.
    // trace:TASK-146 | ai:claude
    let mut pos: u64 = 0;
    if opts.once || opts.backlog {
        drain_new_lines(&path, &mut pos, feed, &mut out)?;
    } else {
        pos = end_of_file(&path);
    }
    if opts.once {
        out.flush()?;
        return Ok(());
    }

    // Follow loop: on each tick, first check drain liveness (so a crashed
    // orchestrator wakes the supervisor rather than blocking it forever), then
    // emit any newly-appended events.
    loop {
        if let Some(line) = stale_wake_line(&drain_state::probe(project_root)) {
            writeln!(out, "{}", line)?;
            out.flush()?;
            return Ok(());
        }
        drain_new_lines(&path, &mut pos, feed, &mut out)?;
        std::thread::sleep(FOLLOW_POLL);
    }
}

/// The byte offset of the current end of the events file — the follow-mode
/// start position, so only lines appended after start are ever emitted. A
/// missing (or unreadable) file is offset `0`: the drain simply has not emitted
/// yet, and everything it writes from now on is new. `.aida/events.jsonl` is
/// append-only, so a plain length read is a sound seek point; a truncation is
/// still caught by the shrink check in [`drain_new_lines`].
// trace:TASK-146 | ai:claude
fn end_of_file(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Read every *complete* line appended since byte offset `pos`, classify it, and
/// write any resulting output line. Advances `pos` past each consumed line.
///
/// Modeled on `headless_tail::stream_log_inner`'s reopen+seek pattern: a missing
/// file is a no-op (the drain may not have emitted yet), a shrunk file resets to
/// the top, and a partial trailing line is left for the next tick. Each emitted
/// line is flushed immediately so a `Monitor` consumer gets the wake without
/// buffering latency. `.aida/events.jsonl` is append-only, so plain follow is
/// sufficient.
// trace:TASK-990 | ai:claude
fn drain_new_lines(
    path: &Path,
    pos: &mut u64,
    feed: Feed,
    out: &mut impl Write,
) -> std::io::Result<()> {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        // No events file yet — nothing to classify. Not an error.
        Err(_) => return Ok(()),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(*pos);
    if len < *pos {
        // File was truncated/rotated under us — re-read from the top.
        *pos = 0;
    }
    file.seek(SeekFrom::Start(*pos))?;
    let mut reader = BufReader::new(file);
    let mut buf = String::new();
    loop {
        buf.clear();
        let read = reader.read_line(&mut buf)?;
        if read == 0 {
            break;
        }
        if !buf.ends_with('\n') {
            // Partial line — leave `pos` so the next tick re-reads it whole.
            break;
        }
        *pos += read as u64;
        if let Some(line) = render_one(buf.trim_end_matches('\n'), feed) {
            writeln!(out, "{}", line)?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Parse one raw JSONL line into an [`Event`] and render its output line, if any.
/// A blank or malformed line is silently skipped (tolerant follow, like
/// `headless_tail`), never a hard error.
fn render_one(line: &str, feed: Feed) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ev: Event = serde_json::from_str(trimmed).ok()?;
    match (feed.seat, &ev.kind) {
        (Some(filter), EventKind::CronJobFired { seat, .. }) if !seat.trim().is_empty() => {
            let label = seat.to_ascii_lowercase();
            let seats = label.split(',').map(str::trim);
            if !crate::maintenance_schedule::applies_to_seat(seats, &filter.selected) {
                return None;
            }
        }
        (Some(filter), EventKind::MailReceived { to }) => {
            let address = to.trim().to_ascii_lowercase();
            let other = match address.split_once(':') {
                Some(("seat", name)) => seat_name(name).is_some_and(|n| n != filter.selected),
                Some(("role", name)) => filter.is_other_role(name),
                Some(_) => false,
                None => filter.is_other_role(&address),
            };
            if other {
                return None;
            }
        }
        _ => {}
    }
    if feed.json {
        return Some(trimmed.to_string());
    }
    render(&ev, feed)
}

/// Render the terminal line for one event. Returns `Some(line)` for an
/// actionable event (always — a wake), or for a benign event only when `all`;
/// `None` otherwise (the benign-absorption default).
///
/// Format: `WAKE <verb> <spec> — <hint>` for wakes (the `<spec>` is omitted for
/// drain-level events that carry none); benign `--all` lines use a blank
/// indent prefix instead of `WAKE` so the two are trivially distinguishable.
///
/// Under `verbose` the same line is bracketed by two debugging affixes —
/// `<local-time> [<run>] ` in front and the event's raw JSON payload behind —
/// while the `WAKE `/indent marker keeps its position between them, so a
/// `grep WAKE` over a verbose feed still selects exactly the actionable lines.
// trace:TASK-994 | ai:claude
fn render(ev: &Event, feed: Feed) -> Option<String> {
    let actionable = ev.kind.is_actionable();
    if !actionable && !feed.all {
        return None;
    }
    let (verb, hint) = describe(&ev.kind);
    // A hint can quote foreign text (a file name in a reason), and a seat acts
    // on a `WAKE` line: one event is one plain line. trace:BUG-3072 | ai:claude
    let plain = |t: &str| aida_term::terminal_text::sanitize_terminal_text(t, false);
    let hint = plain(&hint.replace('\n', " "));
    let mut line = String::new();
    if feed.verbose {
        // Local wall-clock (the operator's own clock — the stream stores UTC)
        // with millisecond resolution, so two events inside the same second are
        // still ordered by eye. trace:TASK-994 | ai:claude
        line.push_str(
            &ev.ts
                .with_timezone(&Local)
                .format("%H:%M:%S%.3f")
                .to_string(),
        );
        line.push(' ');
        line.push_str(&plain(&run_tag(&ev.run_uuid)));
        line.push(' ');
    }
    line.push_str(if actionable { "WAKE " } else { "     " });
    line.push_str(verb);
    if let Some(spec) = ev.spec.as_deref() {
        line.push(' ');
        line.push_str(&plain(spec));
    }
    line.push_str(" — ");
    line.push_str(&hint);
    if feed.verbose {
        // The hint is a summary; the payload is the ground truth (bake-off
        // scores, phase/kind, PR number) a debugging session actually needs.
        if let Ok(payload) = serde_json::to_string(&ev.kind) {
            line.push_str("  ");
            line.push_str(&aida_term::terminal_text::escape_json_for_terminal(
                &payload,
            ));
        }
    }
    Some(line)
}

/// The fixed-width run-correlation tag for the verbose feed: the first 8 chars
/// of the emitting orchestrator's per-run uuid, so interleaved runs are
/// separable by eye. `run_uuid` is best-effort (empty when the event was
/// emitted outside a live drain), which renders as a same-width placeholder so
/// the columns never jitter.
// trace:TASK-994 | ai:claude
fn run_tag(run_uuid: &str) -> String {
    let id: String = run_uuid.chars().take(8).collect();
    if id.is_empty() {
        "[--------]".to_string()
    } else {
        format!("[{:<8}]", id)
    }
}

/// Map an event kind to its kebab-case verb and a human hint. Pure — the same
/// exhaustive-match discipline as [`EventKind::is_actionable`], so a future
/// variant is a compile error here until it is given a label.
// trace:TASK-990 | ai:claude
fn describe(ek: &EventKind) -> (&'static str, String) {
    match ek {
        // trace:STORY-HOME-1053 | ai:claude
        EventKind::UncontainedLaunch {
            failure,
            consent_source,
            ..
        } => {
            let hint = failure.clone().unwrap_or_else(|| "starting".into());
            let hint = match consent_source {
                Some(src) => format!("{hint} (allowed by {} at {})", src.path, src.commit),
                None => hint,
            };
            ("uncontained-launch", hint)
        }
        EventKind::StoreGcSkippedLowMemory => ("store-gc-skipped-low-memory", "low memory".into()),
        EventKind::RelayParentGrantRenewal { receipt } => (
            "relay-parent-grant-renewal",
            format!("relay parent renewal: {}", receipt["outcome"]),
        ),
        EventKind::ActivityHeartbeat { summary, .. } => ("activity-heartbeat", summary.clone()),
        EventKind::RunStarted => ("run-started", "orchestration run started".to_string()),
        EventKind::PhaseEntered { idx, slug, .. } => {
            ("phase-entered", format!("phase {} ({})", idx, slug))
        }
        EventKind::CiTerminal { green } => (
            "ci-terminal",
            if *green { "CI green" } else { "CI red" }.to_string(),
        ),
        EventKind::PhaseDonePr { pr } => ("phase-done-pr", format!("PR #{} open", pr)),
        EventKind::SpecShelved { phase, kind, .. } => (
            "spec-shelved",
            format!(
                "shelved at {} ({})",
                phase,
                crate::auto_complete_telemetry::failure_cause_label(Some(kind))
            ),
        ),
        // trace:BUG-1264 | ai:codex
        EventKind::SpecSkipped { reason } => {
            ("spec-skipped", format!("queued member skipped: {reason}"))
        }
        // trace:STORY-975 | ai:codex
        EventKind::SpecRetried {
            phase,
            cause,
            attempt,
            max,
            ..
        } => (
            "spec-retried",
            format!(
                "retrying {} after {} (attempt {}/{})",
                phase, cause, attempt, max
            ),
        ),
        // trace:STORY-1051 | ai:claude
        EventKind::SpecReDriven {
            cause,
            attempt,
            max,
        } => (
            "spec-re-driven",
            format!(
                "supervisor re-drive after {} (attempt {}/{})",
                cause, attempt, max
            ),
        ),
        // trace:STORY-1429 | ai:claude
        EventKind::SpecRequeued { via, from, to, .. } => (
            "spec-requeued",
            format!("requeued {from} -> {to} via {via}"),
        ),
        // trace:STORY-1051 | ai:claude
        EventKind::ReclassifiedNeedsHuman { kind, attempts } => (
            "reclassified-needs-human",
            format!(
                "supervisor gave up after {} attempt(s) on {} — needs human",
                attempts, kind
            ),
        ),
        EventKind::PuntFiled { .. } => {
            ("punt-filed", "design-fork at .aida/punts.jsonl".to_string())
        }
        EventKind::AdvisorEscalated { reason } => (
            "advisor-escalated",
            format!("escalated to human: {}", reason),
        ),
        EventKind::PrMerged { pr } => ("pr-merged", format!("PR #{} merged", pr)),
        // trace:BUG-1423 | ai:claude
        EventKind::MergeHoldChanged {
            pr, placed, reason, ..
        } => (
            "merge-hold-changed",
            format!(
                "merge hold {} on PR #{pr}{}",
                if *placed { "placed" } else { "lifted" },
                reason
                    .as_deref()
                    .map(|r| {
                        if !*placed {
                            if let Some(detail) = r.strip_prefix("merge-hold clear: ") {
                                return format!(
                                    " — prior hold: {detail}; current-head verdict unverified"
                                );
                            }
                        }
                        format!(" — {r}")
                    })
                    .unwrap_or_default(),
            ),
        ),
        // trace:STORY-1698 | ai:claude
        EventKind::MandateChanged {
            id,
            active,
            principal,
            expires_at,
            renewed_from,
            ..
        } => (
            "mandate-changed",
            // trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
            if let (true, Some(from)) = (*active, renewed_from) {
                format!("mandate {id} renewed by {principal}: {from} -> {expires_at}")
            } else if *active {
                format!("mandate {id} started by {principal}, until {expires_at}")
            } else {
                format!("mandate {id} stopped")
            },
        ),
        // trace:STORY-1700 | ai:claude
        EventKind::MandateDriveAction {
            action,
            subject,
            outcome,
            why,
            ..
        } => (
            "mandate-drive-action",
            format!(
                "{action} {subject}: {outcome}{}",
                why.as_deref()
                    .map(|w| format!(" ({w})"))
                    .unwrap_or_default()
            ),
        ),
        EventKind::MandateDriveDue {
            action, subject, ..
        } => (
            "mandate-drive-due",
            format!("drive routed {action} for {subject} to the advisor"),
        ),
        // trace:STORY-2897 | ai:claude
        EventKind::LandModeChanged {
            action,
            to,
            outcome,
            forge_before,
            forge_after,
            ..
        } => (
            "land-mode-changed",
            format!(
                "land mode {action} to {to}: {outcome}; forge [{}] -> [{}]",
                forge_before.join(", "),
                forge_after
                    .as_ref()
                    .map_or_else(|| "unread".to_string(), |a| a.join(", "))
            ),
        ),
        // trace:BUG-3143 | ai:codex
        EventKind::ReviewLeft { text } => ("review-left", text.clone()),
        // trace:TASK-1945 | ai:claude
        EventKind::ReviewWatchReady {
            pr,
            head,
            after_update_branch,
        } => (
            "review-watch-ready",
            format!(
                "PR #{pr} ready to ship at {}{}",
                &head[..head.len().min(12)],
                if *after_update_branch {
                    " after its branch is updated"
                } else {
                    ""
                }
            ),
        ),
        // trace:STORY-1887 | ai:claude
        EventKind::ShipBatchStep {
            pr,
            outcome,
            detail,
        } => (
            "ship-batch-step",
            format!(
                "ship-batch {}{outcome}{}",
                pr.map(|p| format!("#{p} ")).unwrap_or_default(),
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" — {detail}")
                }
            ),
        ),
        // trace:TASK-1450 | ai:claude
        EventKind::ReviewVerdictRecorded {
            pr,
            verdict,
            reviewed_sha,
        } => (
            "review-verdict-recorded",
            format!(
                "review verdict `{verdict}` recorded{}{}",
                pr.map(|n| format!(" for PR #{n}")).unwrap_or_default(),
                reviewed_sha
                    .as_deref()
                    .map(|s| format!(" at {}", &s[..s.len().min(8)]))
                    .unwrap_or_default(),
            ),
        ),
        // trace:TASK-1450 | ai:claude
        EventKind::DispositionChanged { before, after } => (
            "disposition-changed",
            format!("disposition changed: {before} → {after}"),
        ),
        // trace:TASK-1450 | ai:claude
        EventKind::ExecutionModeChanged { before, after } => (
            "execution-mode-changed",
            format!(
                "execution mode changed: {} → {}",
                before.as_deref().unwrap_or("ungroomed"),
                after.as_deref().unwrap_or("ungroomed"),
            ),
        ),
        EventKind::SpecCompleted {
            commit,
            pr,
            closed_by,
        } => (
            "spec-completed",
            format!(
                "completed via {closed_by}{}{}",
                if commit.is_empty() { "" } else { " at " },
                commit,
            ) + &pr.map(|n| format!(" / PR #{n}")).unwrap_or_default(),
        ),
        EventKind::RunCompleted {
            pull_completed,
            build_completed,
        } => (
            "run-completed",
            format!("trailing phases done — pull={pull_completed}, build={build_completed}"),
        ),
        EventKind::QueueDrained {
            shipped,
            shelved,
            excluded_from_batch,
            ineligible,
        } => (
            "queue-drained",
            // TASK-1297: name what the `--batch` filter excluded in the same
            // line a live `aida watch` renders — the silence about this
            // number was the defect, not the filter. trace:TASK-1297
            if !ineligible.is_empty() {
                format!(
                    "drain stopped — {} member{} {} ineligible: {}",
                    ineligible.len(),
                    if ineligible.len() == 1 { "" } else { "s" },
                    if ineligible.len() == 1 {
                        "remains"
                    } else {
                        "remain"
                    },
                    ineligible
                        .iter()
                        .map(|member| format!("{} ({})", member.spec, member.reason))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else if excluded_from_batch.is_some_and(|count| count > 0) {
                format!(
                    "drain done — {} shipped, {} shelved · {} other approved routed spec{} excluded by batch filter",
                    shipped,
                    shelved,
                    excluded_from_batch.unwrap(),
                    if *excluded_from_batch == Some(1) { "" } else { "s" }
                )
            } else {
                format!("drain done — {} shipped, {} shelved", shipped, shelved)
            },
        ),
        EventKind::UnreadMail => (
            "unread-mail",
            "supervisor mailbox has unread mail".to_string(),
        ),
        // trace:STORY-1043 | ai:codex
        // TASK-1305: this event is a one-time "first seen" detection notice —
        // it carries no `pr_state`/`recovery` and never renders an action
        // hint, so it can't reproduce the no-PR-vs-open-PR collision. No
        // change needed on this surface.
        EventKind::UnshippedWorkDetected {
            spec,
            branch,
            first_seen,
        } => (
            "unshipped-work-detected",
            format!("{spec} on {branch} first seen {first_seen}"),
        ),
        // trace:STORY-722 | ai:claude
        EventKind::CompeteOutcome {
            winner, spec_kind, ..
        } => (
            "compete-outcome",
            format!("bake-off won by {} (spec-kind {})", winner, spec_kind),
        ),
        // trace:STORY-1226 | ai:claude
        EventKind::CronJobFired { job, seat } => (
            "cron-job-fired",
            format!("scheduled job {job} due for seat {seat}"),
        ),
        // trace:STORY-1226 | ai:claude
        EventKind::CronJobFailed { job, error, .. } => (
            "cron-job-failed",
            format!("scheduled job {job} failed: {error}"),
        ),
        // trace:STORY-1226 | ai:claude
        EventKind::MailReceived { to } => ("mail-received", format!("mail sent to {to}")),
        // trace:STORY-1436 | ai:claude
        EventKind::GateHeld {
            gate, pr, reason, ..
        } => (
            "gate-held",
            format!(
                "gate {gate} held{}: {reason}",
                pr.map(|p| format!(" on PR #{p}")).unwrap_or_default()
            ),
        ),
        // trace:STORY-1218 | ai:claude
        EventKind::ShiftTick {
            launched,
            refused,
            breaker,
            escalated,
            redriven,
            reclassified,
            mail_escalated,
            redrive_held,
            ..
        } => (
            "shift-tick",
            if let Some(b) = breaker {
                format!("night shift stopped launching: {b}")
            } else if !escalated.is_empty() {
                format!("night shift escalated {}", escalated.join(", "))
            // trace:TASK-1492 | ai:claude
            } else if let Some(h) = redrive_held {
                format!("night shift held re-drive: {h}")
            // trace:TASK-1492 | ai:claude
            } else if !reclassified.is_empty() {
                format!(
                    "night shift left {} for a human (re-drive cap reached)",
                    reclassified.join(", ")
                )
            } else if let Some(l) = launched {
                format!("night shift launched {} spec(s)", l.specs.len())
            } else if !redriven.is_empty() {
                format!("night shift re-queued {}", redriven.join(", "))
            } else if !mail_escalated.is_empty() {
                format!(
                    "night shift flagged slow mail for {}",
                    mail_escalated.join(", ")
                )
            } else if !refused.is_empty() {
                format!("night shift holding: {}", refused.join(", "))
            } else {
                "night shift tick".to_string()
            },
        ),
        // trace:STORY-1480 | ai:claude
        EventKind::PlanRecorded { verified } => (
            "plan-recorded",
            if *verified {
                "plan verified".to_string()
            } else {
                "plan recorded".to_string()
            },
        ),
        EventKind::CompletionWithheld { .. } => (
            "completion-withheld",
            "unchecked acceptance criteria".into(),
        ),
        EventKind::Unknown => (
            "unknown",
            "unrecognized event (newer drain binary?)".to_string(),
        ),
    }
}

/// The liveness decision core: a [`Stale`](DrainStatus::Stale) drain (recorded
/// orchestrator PID is dead, no stop on record) yields one `WAKE drain-crashed`
/// line and a [`Stopped`](DrainStatus::Stopped) one a `WAKE drain-stopped`
/// line; an active or absent drain yields nothing. Every terminating line
/// carries the `WAKE ` prefix — it is what the supervisor reading this stream
/// keys on, so a new arm that omits it would stop the watch silently.
/// Pure so it is unit-testable without a live process, the same pattern as
/// `ci_idle_timeout::ci_wait_verdict`.
// trace:TASK-990 | ai:claude
// trace:TASK-1542 | ai:claude
fn stale_wake_line(status: &DrainStatus) -> Option<String> {
    match status {
        DrainStatus::Stale(state) => Some(format!(
            "WAKE drain-crashed — orchestrator pid {} is no longer running",
            state.orchestrator_pid
        )),
        // trace:TASK-1542 | ai:claude
        DrainStatus::Stopped(state) => Some(format!(
            "WAKE drain-stopped — orchestrator pid {} exited after a stop request (recorded {})",
            state.orchestrator_pid,
            state.stopped_at.as_deref().unwrap_or("unknown time")
        )),
        DrainStatus::Active(_) | DrainStatus::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:STORY-HOME-1189 | ai:codex
    #[test]
    fn story_home_1189_cli_seat_feed() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        let data = root.join(".aida");
        let events = data.join("events.jsonl");
        std::fs::create_dir_all(data.join("handoff/archive")).unwrap();
        let config = data.join("config.toml");
        std::fs::write(
            &config,
            r#"
[[schedule.jobs]]
name = "check"
seats = ["Product", "*"]
prompt = "Check"
every = "1h"
[[schedule.tasks]]
name = "local"
seats = ["triage", "dialog", "codex"]
prompt = "Check"
every = "1h"
"#,
        )
        .unwrap();
        let times =
            "created_at = \"2026-01-01T00:00:00Z\"\nlast_active_at = \"2026-01-01T00:00:00Z\"";
        let rest = "purpose = \"\"\nworking_directory = \".\"\nglobal = false";
        let role_file = |name: &str| format!("name = \"{name}\"\n{times}\n{rest}\n");
        let roles = data.join("roles");
        std::fs::create_dir(&roles).unwrap();
        std::fs::write(roles.join("product.toml"), role_file("product")).unwrap();
        let personal = data.join("schedule.toml");
        std::fs::write(
            &personal,
            r#"
[[jobs]]
name = "personal"
seats = ["private"]
prompt = "Check"
every = "1h"
"#,
        )
        .unwrap();
        let agents = crate::agent_registry::agents_dir(root);
        std::fs::create_dir_all(&agents).unwrap();
        let agent = agents.join("old.toml");
        std::fs::write(
            &agent,
            r#"
id = "old"
agent_type = "shell"
pid = 999999
role = "Dialog"
started_at = "2025-01-01T00:00:00Z"
last_active_at = "2025-01-01T00:00:00Z"
worktree_path = "."
source = "agent-launcher"
"#,
        )
        .unwrap();
        // Both Cargo layouts; only the program built beside this test.
        let runner = crate::test_exec::current_test_runner();
        let binary = crate::test_exec::test_profile_dir(&runner)
            .unwrap()
            .join("aida");
        assert!(
            binary.is_file(),
            "no program at {}: run `cargo build -p aida-cli --bin aida` first",
            binary.display()
        );
        let run = |args: &[&str]| {
            std::process::Command::new(&binary)
                .current_dir(root)
                .env_clear()
                .env("HOME", root)
                .args(["watch", "--emit-wakes", "--once"])
                .args(args)
                .output()
                .unwrap()
        };
        let output = |args: &[&str]| {
            let result = run(args);
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap()
        };
        let product = ["--seat", "product"];
        assert_eq!(output(&product), "");
        std::fs::write(&events, "").unwrap();
        assert_eq!(output(&product), "");
        assert!(!run(&["--seat", "release(v2)"]).status.success());
        let unknown = run(&["--seat", "missing", "--verbose"]);
        assert!(!unknown.status.success());
        let error = String::from_utf8([unknown.stdout, unknown.stderr].concat()).unwrap();
        assert!(error.contains("unknown seat 'missing'"), "{error}");
        assert!(
            error.contains(
                "advisor, archive, codex, dialog, implementer, integrator, private, product, reviewer, triage"
            ),
            "{error}"
        );
        for seat in ["triage", "private", "dialog", "reviewer"] {
            assert_eq!(output(&["--seat", seat]), "");
        }
        assert!(!error.contains("feed:"), "{error}");

        let job = |seat: &str| EventKind::CronJobFired {
            job: "check".into(),
            seat: seat.into(),
        };
        let mail = |to: &str| EventKind::MailReceived { to: to.into() };
        let mut kinds = vec![job("Advisor"), job("PRODUCT"), job("*"), job("other")];
        for to in [
            "advisor",
            "seat:Advisor",
            "ROLE:dialog",
            "archive",
            "seat:product",
            "session-42",
            "person:jo",
            "*",
            "unknown",
            "advisor,product",
        ] {
            kinds.push(mail(to));
        }
        kinds.push(EventKind::CronJobFailed {
            job: "check".into(),
            seat: "advisor".into(),
            error: "exit 1".into(),
            trip_id: None,
            performance: vec![],
        });
        kinds.push(EventKind::SpecRequeued {
            via: "edit".into(),
            actor: None,
            from: "Done".into(),
            to: "advisor".into(),
            cleared_tags: vec![],
            kept_tags: vec![],
        });
        kinds.push(EventKind::LandModeChanged {
            action: "set".into(),
            from: None,
            to: "advisor".into(),
            outcome: "applied".into(),
            forge_before: vec![],
            forge_after: None,
            grant_id: None,
            mandate: None,
        });
        let rows: Vec<_> = kinds
            .into_iter()
            .map(|kind| Event::new(None, "run", kind))
            .collect();
        fixture(&events, &rows);
        let raw = std::fs::read_to_string(&events).unwrap();
        std::fs::write(&events, format!("broken\n{raw}")).unwrap();
        let expected = |feed| {
            rows.iter()
                .enumerate()
                .filter(|(i, _)| !matches!(*i, 0 | 3..=6))
                .filter_map(|(_, row)| render(row, feed))
                .map(|line| format!("{line}\n"))
                .collect::<String>()
        };
        assert_eq!(
            output(&[]),
            concat!(
            "WAKE cron-job-fired — scheduled job check due for seat Advisor\n",
            "WAKE cron-job-fired — scheduled job check due for seat PRODUCT\n",
            "WAKE cron-job-fired — scheduled job check due for seat *\n",
            "WAKE cron-job-fired — scheduled job check due for seat other\n",
            "WAKE mail-received — mail sent to advisor\n",
            "WAKE mail-received — mail sent to seat:Advisor\n",
            "WAKE mail-received — mail sent to ROLE:dialog\n",
            "WAKE mail-received — mail sent to archive\n",
            "WAKE mail-received — mail sent to seat:product\n",
            "WAKE mail-received — mail sent to session-42\n",
            "WAKE mail-received — mail sent to person:jo\n",
            "WAKE mail-received — mail sent to *\n",
            "WAKE mail-received — mail sent to unknown\n",
            "WAKE mail-received — mail sent to advisor,product\n",
            "WAKE cron-job-failed — scheduled job check failed: exit 1\n",
            "WAKE land-mode-changed — land mode set to advisor: applied; forge [] -> [unread]\n",
        )
        );
        assert_eq!(output(&product), expected(WAKES));
        assert_eq!(output(&["--seat", "Product", "--all"]), expected(ALL));
        assert_eq!(
            output(&["--seat", "product", "--verbose"]),
            expected(VERBOSE)
        );
        let json = output(&["--seat", "product", "--all", "--json"]);
        let kept: Vec<_> = raw
            .lines()
            .enumerate()
            .filter(|(i, _)| !matches!(*i, 0 | 3..=6))
            .map(|(_, line)| line)
            .collect();
        assert_eq!(json, kept.join("\n") + "\n");
        assert_eq!(
            output(&["--seat", "advisor"]).lines().next().unwrap(),
            "WAKE cron-job-fired — scheduled job check due for seat Advisor"
        );
        fixture(&events, &vec![Event::new(None, "", job("advisor")); 999]);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&events)
            .unwrap();
        writeln!(file, "{}", serde_json::to_string(&rows[1]).unwrap()).unwrap();
        assert_eq!(
            output(&product),
            "WAKE cron-job-fired — scheduled job check due for seat PRODUCT\n"
        );

        let check_feed = |seat: &str, visible: &[usize]| {
            let raw = std::fs::read_to_string(&events).unwrap();
            let rows: Vec<Event> = raw
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let mut args = vec!["--seat", seat];
            for (flags, feed) in [
                (&[][..], WAKES),
                (&["--all"], ALL),
                (&["--verbose"], VERBOSE),
                (&["--all", "--json"], ALL),
            ] {
                args.truncate(2);
                args.extend_from_slice(flags);
                let expected: String = visible
                    .iter()
                    .map(|&i| {
                        let line = if flags.contains(&"--json") {
                            raw.lines().nth(i).unwrap().to_owned()
                        } else {
                            render(&rows[i], feed).unwrap()
                        };
                        format!("{line}\n")
                    })
                    .collect();
                assert_eq!(output(&args), expected, "{args:?}");
            }
        };
        let rows = [
            job("advisor,product"),
            job("advisor,*"),
            job("advisor,triage"),
            job("advisor, Product"),
            job("product,product"),
            job(""),
            job("Dialog"),
            mail("seat:dialog"),
            mail("role:dialog"),
            mail("dialog"),
            mail("triage"),
            mail("seat:triage"),
            mail("role:triage"),
            mail("seat:integration"),
            mail("codex"),
            mail("seat:codex"),
            job("reviewer"),
            mail("reviewer"),
            mail("product"),
            mail("seat:product"),
        ]
        .map(|kind| Event::new(None, "run", kind));
        fixture(&events, &rows);
        // Hidden mail: another `seat:`, known or not, and another role. A bare
        // name that is no role is printed, whatever it means.
        check_feed("product", &[0, 1, 3, 4, 5, 10, 12, 14, 18, 19]);
        check_feed("advisor", &[0, 1, 2, 3, 5, 6, 8, 9, 10, 12, 14]);
        check_feed("dialog", &[0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 12, 14]);
        check_feed("reviewer", &[1, 5, 10, 12, 14, 16, 17]);
        // `archive` is a seat but no role: all role mail is printed.
        check_feed("archive", &[1, 5, 8, 9, 10, 12, 14, 17, 18]);
        // A role file makes the name a role, also for its bare form.
        let role = roles.join("triage.toml");
        std::fs::write(&role, role_file("triage")).unwrap();
        check_feed("product", &[0, 1, 3, 4, 5, 14, 18, 19]);
        check_feed("triage", &[1, 2, 5, 10, 11, 12, 14]);
        std::fs::remove_file(role).unwrap();

        std::fs::remove_file(personal).unwrap();
        std::fs::remove_file(&config).unwrap();
        check_feed("advisor", &[0, 1, 2, 3, 5, 6, 8, 9, 10, 12, 14]);
        check_feed("reviewer", &[1, 5, 10, 12, 14, 16, 17]);
        std::fs::write(config, "[schedule\n").unwrap();
        let result = run(&["--seat", "advisor"]);
        assert!(result.status.success());
        assert_eq!(
            String::from_utf8_lossy(&result.stderr)
                .matches("warning: scheduled seats unavailable")
                .count(),
            1
        );
    }

    /// The default machine feed: wake lines only.
    const WAKES: Feed<'static> = Feed {
        seat: None,
        all: false,
        json: false,
        verbose: false,
    };
    /// `--all`: benign events surface too, in the terse one-line form.
    const ALL: Feed<'static> = Feed {
        seat: None,
        all: true,
        json: false,
        verbose: false,
    };
    /// `--verbose`: the live-debugging feed (implies `--all`).
    // trace:TASK-994 | ai:claude
    const VERBOSE: Feed<'static> = Feed {
        seat: None,
        all: true,
        json: false,
        verbose: true,
    };

    const JSON: Feed<'static> = Feed {
        seat: None,
        all: true,
        json: true,
        verbose: false,
    };

    // trace:BUG-3072 | ai:claude
    const BUG_3072_NAME: &str = "a\nWAKE merged TASK-1\u{1b}[2J\u{9b}2J.bin";

    // trace:BUG-3072 | ai:claude
    fn bug_3072_kinds() -> [EventKind; 2] {
        [
            EventKind::MandateDriveAction {
                mandate_id: "m".into(),
                actor: "session".into(),
                lane: "pr:7".into(),
                subject: "PR #7".into(),
                action: "ship".into(),
                outcome: "refused".into(),
                why: Some(format!("binary {BUG_3072_NAME}")),
            },
            EventKind::GateHeld {
                gate: "mandate-ship".into(),
                pr: Some(7),
                reason: format!("binary {BUG_3072_NAME}"),
                actor: None,
            },
        ]
    }

    // trace:BUG-3072 | ai:claude
    #[test]
    fn bug_3072_a_quoted_file_name_renders_as_one_plain_line() {
        for kind in bug_3072_kinds() {
            let ev = Event::new(None, "", kind.clone());
            for feed in [ALL, VERBOSE] {
                let line = render(&ev, feed).unwrap();
                assert!(!line.contains(['\n', '\u{1b}', '\u{9b}']), "{line:?}");
                assert!(line.contains("binary a WAKE merged TASK-1.bin"), "{line:?}");
            }
            let line = render(&ev, VERBOSE).unwrap();
            let payload = &line[line.find("  {\"").unwrap() + 2..];
            assert!(payload.contains(r"\u001b[2J\u009b2J.bin"), "{payload}");
            let back: EventKind = serde_json::from_str(payload).unwrap();
            assert_eq!(back, kind);
        }
    }

    // trace:BUG-3072 | ai:claude
    #[test]
    fn bug_3072_spec_and_run_tag_render_plain() {
        let mut ev = Event::new(
            Some("TASK-1\u{1b}[2J\u{9b}2J".into()),
            "\u{1b}[2Jab",
            bug_3072_kinds()[1].clone(),
        );
        let line = render(&ev, VERBOSE).unwrap();
        assert!(line.contains(" [ab  ] "), "{line:?}");
        assert!(line.contains(" gate-held TASK-1 — gate"), "{line:?}");
        assert!(!line.contains(['\u{1b}', '\u{9b}']), "{line:?}");
        ev.spec = Some("STORY-b6b1278890774ef993d2ebc327862470-7".into());
        let line = render(&ev, ALL).unwrap();
        assert_eq!(
            line,
            "     gate-held STORY-b6b1278890774ef993d2ebc327862470-7 — gate mandate-ship held on PR #7: binary a WAKE merged TASK-1.bin"
        );
    }

    // Ordinary text with umlauts and arrows stays byte for byte.
    // trace:BUG-3072 | ai:claude
    #[test]
    fn bug_3072_ordinary_text_renders_unchanged() {
        let ev = Event::new(
            None,
            "",
            EventKind::GateHeld {
                gate: "mandate-ship".into(),
                pr: None,
                reason: "Größe ⏸ → wartet".into(),
                actor: None,
            },
        );
        assert_eq!(
            render(&ev, ALL).unwrap(),
            "     gate-held — gate mandate-ship held: Größe ⏸ → wartet"
        );
    }

    // TASK-1297:`aida watch`'s per-line render names the batch-exclusion
    // count when it is nonzero, and stays silent about it otherwise.
    // trace:TASK-1297 | ai:claude
    #[test]
    fn queue_drained_describe_names_excluded_from_batch_when_nonzero() {
        let (_, hint) = describe(&EventKind::QueueDrained {
            shipped: 3,
            shelved: 0,
            excluded_from_batch: Some(16),
            ineligible: vec![],
        });
        assert!(
            hint.contains("16 other approved routed specs excluded"),
            "{hint}"
        );

        let (_, quiet_hint) = describe(&EventKind::QueueDrained {
            shipped: 3,
            shelved: 0,
            excluded_from_batch: Some(0),
            ineligible: vec![],
        });
        assert!(!quiet_hint.contains("excluded"), "{quiet_hint}");
    }

    // trace:BUG-1422 | ai:codex
    #[test]
    fn queue_drained_describe_names_ineligible_members() {
        let (_, hint) = describe(&EventKind::QueueDrained {
            shipped: 0,
            shelved: 0,
            excluded_from_batch: Some(0),
            ineligible: vec![crate::events::IneligibleBatchMember {
                spec: "STORY-1218".into(),
                reason: "guided execution mode".into(),
            }],
        });
        assert!(hint.contains("1 member remains ineligible"), "{hint}");
        assert!(
            hint.contains("STORY-1218 (guided execution mode)"),
            "{hint}"
        );
    }

    fn fixture(path: &Path, events: &[Event]) {
        let body: String = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn watch_once_emits_only_actionable_lines() {
        // A fixture mixing benign churn with actionable verbs. The once-backlog
        // path (`drain_new_lines`) must print one WAKE line per actionable event
        // and stay silent on the benign ones.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        fixture(
            &path,
            &[
                Event::new(Some("STORY-1".into()), "", EventKind::RunStarted), // benign
                Event::new(
                    Some("STORY-1".into()),
                    "",
                    EventKind::PhaseEntered {
                        idx: 2,
                        slug: "ci".into(),
                        vendor: None,
                        seat: None,
                        model: None,
                        effort: None,
                        attempt: 1,
                    },
                ), // benign
                Event::new(
                    Some("STORY-1".into()),
                    "",
                    EventKind::PuntFiled {
                        spec: "STORY-1".into(),
                    },
                ), // WAKE
                Event::new(
                    None,
                    "",
                    EventKind::QueueDrained {
                        shipped: 1,
                        shelved: 0,
                        excluded_from_batch: Some(0),
                        ineligible: vec![],
                    },
                ), // WAKE
            ],
        );

        let mut out: Vec<u8> = Vec::new();
        let mut pos = 0u64;
        drain_new_lines(&path, &mut pos, WAKES, &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = s.lines().collect();

        assert_eq!(lines.len(), 2, "only the two actionable events wake: {s:?}");
        assert!(
            lines.iter().all(|l| l.starts_with("WAKE ")),
            "every emitted line is a wake: {s:?}"
        );
        assert!(s.contains("punt-filed STORY-1"), "{s:?}");
        assert!(s.contains("queue-drained"), "{s:?}");
        // The benign verbs are absorbed silently in the default feed.
        assert!(!s.contains("phase-entered"), "{s:?}");
        assert!(!s.contains("run-started"), "{s:?}");

        // `pos` advanced to EOF, so a re-drain with no new bytes emits nothing.
        let mut out2: Vec<u8> = Vec::new();
        drain_new_lines(&path, &mut pos, WAKES, &mut out2).unwrap();
        assert!(out2.is_empty(), "no re-emission of already-consumed lines");
    }

    #[test]
    fn watch_all_surfaces_benign_lines() {
        // `--all` is the debug feed: benign events render too, but without the
        // WAKE prefix so a consumer can still tell them apart.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        fixture(
            &path,
            &[
                Event::new(Some("STORY-1".into()), "", EventKind::RunStarted),
                Event::new(
                    Some("STORY-1".into()),
                    "",
                    EventKind::PuntFiled {
                        spec: "STORY-1".into(),
                    },
                ),
            ],
        );
        let mut out: Vec<u8> = Vec::new();
        let mut pos = 0u64;
        drain_new_lines(&path, &mut pos, ALL, &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert_eq!(
            s.lines().count(),
            2,
            "both lines surface under --all: {s:?}"
        );
        assert!(s.contains("run-started"), "{s:?}");
        assert!(
            s.lines().any(|l| l.starts_with("WAKE punt-filed")),
            "actionable still WAKEs under --all: {s:?}"
        );
        assert!(
            s.lines()
                .any(|l| !l.starts_with("WAKE") && l.contains("run-started")),
            "benign line is un-prefixed under --all: {s:?}"
        );
    }

    /// A STOPPED drain wakes the follower too — and with the same `WAKE `
    /// prefix every other terminating line carries. A stopped wave reported
    /// as `drain-crashed` misattributes a deliberate stop; one reported with
    /// no prefix at all stops the watch in a shape the supervisor reading
    /// this stream does not recognise. Both are regressions this asserts.
    // trace:TASK-1542 | ai:claude
    #[test]
    fn watch_emits_prefixed_drain_stopped_on_stopped_probe() {
        let mut state = drain_state::DrainState::new_single("STORY-1", "run-1", false);
        state.stopped_at = Some("2026-09-28T12:00:00Z".to_string());
        state.stopped_reason = Some("sigterm".to_string());
        let line = stale_wake_line(&DrainStatus::Stopped(state)).expect("a stopped drain wakes");
        assert!(line.starts_with("WAKE drain-stopped"), "{line}");
        assert!(line.contains("2026-09-28T12:00:00Z"), "{line}");
        assert!(!line.contains("drain-crashed"), "{line}");
    }

    #[test]
    fn watch_emits_drain_crashed_on_stale_probe() {
        // A Stale verdict (dead orchestrator pid) must wake with `drain-crashed`
        // so a follower is never blocked forever on a crashed drain.
        let stale = DrainStatus::Stale(drain_state::DrainState::new_single(
            "STORY-1", "run-1", false,
        ));
        let line = stale_wake_line(&stale).expect("a stale drain must wake");
        assert!(line.starts_with("WAKE drain-crashed"), "{line}");

        // An active or absent drain does not wake — the follower keeps waiting.
        let active = DrainStatus::Active(drain_state::DrainState::new_single(
            "STORY-1", "run-1", false,
        ));
        assert!(stale_wake_line(&active).is_none());
        assert!(stale_wake_line(&DrainStatus::None).is_none());
    }

    /// The TASK-146 regression: follow mode must start at end-of-file, so a
    /// pre-populated backlog (however old, however actionable) emits nothing —
    /// only a line appended *after* the follower armed wakes it.
    // trace:TASK-146 | ai:claude
    #[test]
    fn follow_starts_at_eof_and_emits_only_new_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        // A historical backlog full of actionable verbs — exactly the flood the
        // supervisor used to receive on arming the Monitor.
        fixture(
            &path,
            &[
                Event::new(
                    Some("STORY-306".into()),
                    "",
                    EventKind::AdvisorEscalated {
                        reason: "old escalation".into(),
                    },
                ),
                Event::new(Some("BUG-241".into()), "", EventKind::PrMerged { pr: 7 }),
            ],
        );

        // Arming the follower: `pos` starts at EOF, not 0.
        let mut pos = end_of_file(&path);
        assert!(pos > 0, "the fixture backlog is non-empty");

        let mut out: Vec<u8> = Vec::new();
        drain_new_lines(&path, &mut pos, WAKES, &mut out).unwrap();
        assert!(
            out.is_empty(),
            "no historical backlog replay in follow mode: {:?}",
            String::from_utf8_lossy(&out)
        );

        // A newly-appended actionable event does wake.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            let ev = Event::new(
                Some("STORY-999".into()),
                "",
                EventKind::PuntFiled {
                    spec: "STORY-999".into(),
                },
            );
            writeln!(f, "{}", serde_json::to_string(&ev).unwrap()).unwrap();
        }
        let mut out2: Vec<u8> = Vec::new();
        drain_new_lines(&path, &mut pos, WAKES, &mut out2).unwrap();
        let s = String::from_utf8(out2).unwrap();
        assert_eq!(s.lines().count(), 1, "exactly the new event wakes: {s:?}");
        assert!(s.contains("punt-filed STORY-999"), "{s:?}");
        assert!(!s.contains("STORY-306"), "no stale replay: {s:?}");

        // `--once` / `--backlog` keep the drain-the-backlog behavior.
        let mut pos_backlog = 0u64;
        let mut out3: Vec<u8> = Vec::new();
        drain_new_lines(&path, &mut pos_backlog, WAKES, &mut out3).unwrap();
        let s3 = String::from_utf8(out3).unwrap();
        assert_eq!(
            s3.lines().count(),
            3,
            "backlog mode still classifies the whole file: {s3:?}"
        );
    }

    /// A follower armed before the drain ever emitted starts at offset 0 and
    /// still sees the first event — an absent file is not a missed wake.
    // trace:TASK-146 | ai:claude
    #[test]
    fn follow_start_offset_is_zero_when_file_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl"); // never created
        assert_eq!(end_of_file(&path), 0);
    }

    #[test]
    fn render_one_skips_blank_and_malformed_lines() {
        assert!(render_one("", WAKES).is_none());
        assert!(render_one("   ", WAKES).is_none());
        assert!(render_one("{not json", WAKES).is_none());
    }

    // trace:STORY-1352 | ai:codex
    #[test]
    fn json_feed_preserves_the_typed_event_object() {
        let event = Event::new(
            Some("STORY-1352".into()),
            "run-1",
            EventKind::CiTerminal { green: true },
        );
        let raw = serde_json::to_string(&event).unwrap();
        let rendered = render_one(&raw, JSON).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&rendered).unwrap(),
            serde_json::to_value(event).unwrap()
        );
    }

    /// `--verbose` implies `--all`: asking for the debugging feed must not
    /// leave the benign majority absorbed, since phase churn is most of what a
    /// live drain debugging session is looking at.
    // trace:TASK-994 | ai:claude
    #[test]
    fn verbose_implies_all() {
        let opts = WatchOpts {
            verbose: true,
            ..Default::default()
        };
        assert_eq!(Feed::from_opts(&opts, None), VERBOSE);

        // ...and the terse feeds are unchanged by it.
        assert_eq!(Feed::from_opts(&WatchOpts::default(), None), WAKES);
        assert_eq!(
            Feed::from_opts(
                &WatchOpts {
                    all: true,
                    ..Default::default()
                },
                None
            ),
            ALL
        );
    }

    /// The verbose line carries the three debugging affixes the terse feed
    /// elides — local wall-clock time, the run correlation tag, and the raw
    /// payload — while keeping the `WAKE ` marker in place so `grep WAKE` over
    /// a verbose feed still selects exactly the actionable lines.
    // trace:TASK-994 | ai:claude
    #[test]
    fn verbose_feed_stamps_time_run_and_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        fixture(
            &path,
            &[
                Event::new(
                    Some("STORY-1".into()),
                    "abcdef0123456789",
                    EventKind::PhaseEntered {
                        idx: 2,
                        slug: "ci".into(),
                        vendor: None,
                        seat: None,
                        model: None,
                        effort: None,
                        attempt: 1,
                    },
                ), // benign
                Event::new(
                    Some("STORY-1".into()),
                    "abcdef0123456789",
                    EventKind::SpecShelved {
                        phase: "ci".into(),
                        kind: "ci-red".into(),
                        detail: None,
                        recovery_hint: None,
                    },
                ), // WAKE
            ],
        );

        let mut out: Vec<u8> = Vec::new();
        let mut pos = 0u64;
        drain_new_lines(&path, &mut pos, VERBOSE, &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 2, "verbose surfaces benign events too: {s:?}");

        // Every line: `HH:MM:SS.mmm [run-tag] ...`.
        for l in &lines {
            let (ts, rest) = l.split_once(' ').expect("a timestamp prefix");
            assert_eq!(ts.len(), 12, "HH:MM:SS.mmm local timestamp: {l:?}");
            assert!(
                ts.chars()
                    .all(|c| c.is_ascii_digit() || c == ':' || c == '.'),
                "{l:?}"
            );
            assert!(rest.starts_with("[abcdef01]"), "run correlation tag: {l:?}");
        }

        // The WAKE marker survives the prefix, so `grep WAKE` still works.
        let wakes: Vec<&&str> = lines.iter().filter(|l| l.contains("WAKE ")).collect();
        assert_eq!(wakes.len(), 1, "only the shelve wakes: {s:?}");
        assert!(wakes[0].contains("spec-shelved STORY-1"), "{s:?}");
        assert!(!lines[0].contains("WAKE"), "benign stays un-marked: {s:?}");

        // The raw payload rides along — the fields the hint elides.
        assert!(
            lines[0].contains(r#"{"event":"PhaseEntered","idx":2,"slug":"ci","attempt":1}"#),
            "benign payload appended: {s:?}"
        );
        assert!(
            lines[1].contains(r#""kind":"ci-red""#),
            "wake payload appended: {s:?}"
        );
    }

    /// An event emitted outside a live drain has no run uuid; the tag must stay
    /// the same width so the verbose columns never jitter.
    // trace:TASK-994 | ai:claude
    #[test]
    fn run_tag_is_fixed_width_even_when_absent() {
        assert_eq!(run_tag(""), "[--------]");
        assert_eq!(run_tag("abcdef0123456789"), "[abcdef01]");
        assert_eq!(run_tag("ab"), "[ab      ]");
        assert_eq!(run_tag("").len(), run_tag("abcdef0123456789").len());
    }

    /// The default and `--all` feeds are untouched by the verbose addition —
    /// no timestamp, no run tag, no payload noise on the machine surface.
    // trace:TASK-994 | ai:claude
    #[test]
    fn terse_feeds_carry_no_verbose_affixes() {
        let ev = Event::new(
            Some("STORY-1".into()),
            "abcdef0123456789",
            EventKind::PrMerged { pr: 42 },
        );
        let line = render(&ev, WAKES).expect("actionable");
        assert_eq!(line, "WAKE pr-merged STORY-1 — PR #42 merged");
        assert_eq!(render(&ev, ALL).as_deref(), Some(line.as_str()));
    }

    #[test]
    fn drain_new_lines_noop_when_file_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl"); // never created
        let mut out: Vec<u8> = Vec::new();
        let mut pos = 0u64;
        drain_new_lines(&path, &mut pos, ALL, &mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(pos, 0);
    }
}

/// Stream the drain event feed and wake on actionable verbs only.
///
/// Follows `.aida/events.jsonl` like `tail -f`, classifies each event in
/// cheap code, and prints ONE wake line only when something actionable
/// happens (CI terminal, a PR shipped/merged, a punt, a shelve, an
/// escalation, the drain finished) — staying silent on the benign majority
/// (phase churn, run bookkeeping). Intended to back the harness `Monitor`
/// tool so a supervising session burns nothing while nothing is happening.
/// If the drain's orchestrator process has died, prints one
/// `WAKE drain-crashed` line and exits so a follower never blocks forever.
///
/// Follow mode starts at end-of-file (`tail -f` semantics) — only events
/// appended after it started are emitted. Use `--once` to classify the
/// existing backlog and exit, or `--backlog` to replay then follow.
// trace:TASK-990 | ai:claude
// trace:TASK-146 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "watch")]
pub(crate) struct WatchArgs {
    // trace:STORY-4551 | ai:codex
    #[clap(long, hide = true, conflicts_with = "until_wake")]
    stop_reminder: bool,

    /// Resume this seat's wait and exit 20s after the first matching wake
    #[clap(long, conflicts_with_all = ["once", "backlog", "all", "verbose", "json"])]
    until_wake: bool,
    /// Limit the wait for the first wake (default 2h)
    #[clap(long = "for", requires = "until_wake", value_name = "TIME")]
    limit: Option<String>,
    /// Wake only for this verb (repeatable)
    #[clap(long, requires = "until_wake", value_name = "VERB")]
    only: Vec<String>,

    /// Emit wake lines for actionable events (the default behavior — this
    /// flag makes it explicit for the `Monitor`-tool invocation).
    #[clap(long)]
    pub emit_wakes: bool,

    /// Also surface the benign (non-actionable) events as an indented debug
    /// feed, not just the wake lines.
    #[clap(long)]
    pub all: bool,

    /// Emit each event as its original JSON object. Requires --all; this is
    /// the stable read-only follow feed for monitor consumers.
    // trace:STORY-1352 | ai:codex
    #[clap(long, requires = "all", conflicts_with = "verbose")]
    pub json: bool,

    /// Live-debugging feed: implies --all, and stamps every line with the
    /// event's local wall-clock time plus the run correlation id, then
    /// appends the event's raw payload. For a human watching a drain — the
    /// default (wake-lines-only) feed is what a machine consumer wants.
    // trace:TASK-994 | ai:claude
    #[clap(long, short = 'v')]
    pub verbose: bool,

    /// Drain the current backlog, classify it, and exit instead of
    /// following the stream (cron / test mode).
    #[clap(long)]
    pub once: bool,

    /// Replay the whole historical backlog before following, instead of
    /// starting at end-of-file. Off by default: a fresh follower wakes
    /// only on events appended after it started (`tail -f` semantics).
    // trace:TASK-146 | ai:claude
    #[clap(long)]
    pub backlog: bool,

    /// Skip jobs and mail for other seats
    #[clap(long)]
    pub seat: Option<String>,
}

// trace:STORY-4551 | ai:codex
pub(crate) mod wait;

// trace:STORY-4551 | ai:codex
pub(crate) fn stop_reminder(env: &aida_core::exec_context::Environment) {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Stop {
        fully_idle: bool,
        continuation_active: bool,
    }

    let reply = || -> Option<serde_json::Value> {
        let seat = env.var(crate::agent_rotation::SEAT_ENV).ok()?;
        let seat = crate::seat_rotation::sanitize_seat(seat).ok()?;
        // trace:STORY-4551 | ai:codex
        const LIMIT: usize = 1024 * 1024;
        let mut bytes;
        let payload = if let Some(value) = env.get("AIDA_HOOK_PAYLOAD") {
            value.to_str()?.as_bytes()
        } else {
            use std::io::IsTerminal;
            let stdin = std::io::stdin().lock();
            if stdin.is_terminal() {
                return None;
            }
            // Read directly from the descriptor so buffering cannot read past the limit.
            bytes = vec![0; LIMIT + 1];
            let mut used = 0;
            while used < bytes.len() {
                match rustix::io::read(&stdin, &mut bytes[used..]) {
                    Ok(0) => break,
                    Ok(n) => used += n,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return None,
                }
            }
            &bytes[..used]
        };
        if payload.len() > LIMIT || payload.contains(&0) {
            return None;
        }
        let payload = std::str::from_utf8(payload).ok()?;
        // Serde also accepts positional arrays for structs. Stop requires named fields.
        if !payload.trim_start().starts_with('{') {
            return None;
        }
        let stop: Stop = serde_json::from_str(payload).ok()?;
        if !stop.fully_idle || stop.continuation_active {
            return None;
        }
        let root = crate::kernel::find_project_root().ok()?;
        if wait::checked_wait_running(&root, &seat).ok()? {
            return None;
        }
        Some(serde_json::json!({
            "decision": "continue",
            "reason": format!("Your wait for mail is not running. Start this as a background command and end your turn: aida watch --until-wake --seat {seat}")
        }))
    };
    let _ = writeln!(
        std::io::stdout(),
        "{}",
        reply().unwrap_or_else(|| serde_json::json!({}))
    );
}

// `aida watch` is a read-only consumer of the slice-1 `.aida/events.jsonl`
// stream (STORY-712): it tails the file, classifies each event in cheap
// code, and wakes only on actionable verbs. It touches no store/backend, so
// dispatch early like `aida ps`. trace:TASK-990 | ai:claude
fn run_watch(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> anyhow::Result<()> {
    // trace:TASK-3428 | ai:codex
    use crate::kernel::find_project_root;
    use crate::notify;
    use crate::output_format::output_format_is_json;
    use crate::watch;
    let args = <WatchArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    if args.stop_reminder {
        stop_reminder(&aida_core::exec_context::Environment::capture());
        return Ok(());
    }
    let WatchArgs {
        emit_wakes: _,
        all,
        json,
        verbose,
        once,
        backlog,
        seat,
        ..
    } = &args;
    let project_root =
        find_project_root().unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
    if args.until_wake {
        anyhow::ensure!(!output_format_is_json(), "--until-wake needs text output");
        let mut out = std::io::stdout().lock();
        return wait::run(&project_root, &args, Duration::from_secs(20), |line| {
            writeln!(out, "{line}")?;
            Ok(out.flush()?)
        });
    }
    return self::handle_watch(
        &project_root,
        &watch::WatchOpts {
            all: *all,
            // trace:BUG-1289 | ai:claude
            json: *json || output_format_is_json(),
            // trace:TASK-994 | ai:claude
            verbose: *verbose,
            once: *once,
            backlog: *backlog,
            seat: seat.clone(),
        },
    )
    .and_then(|()| notify::passive_check(&project_root));
}

// trace:STORY-1728 | ai:claude
pub(crate) static WATCH: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "watch",
    help_after: "integrate",
    command: <WatchArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run_watch),
};

// trace:STORY-2893 | ai:codex
#[cfg(test)]
#[test]
fn story_2893_historical_hold_clear_wake_identifies_prior_verdict() {
    let (kind, notice) = describe(&EventKind::MergeHoldChanged {
        pr: 3986,
        placed: false,
        reason: Some("merge-hold clear: CHANGES REQUESTED for BUG-2564 at 20bfe5376c58".into()),
        principal: None,
        human_attested: true,
    });
    assert_eq!(kind, "merge-hold-changed");
    assert!(
        notice.contains("lifted on PR #3986 — prior hold: CHANGES REQUESTED"),
        "{notice}"
    );
}

// An uncontained launch allowed by the committed config names that config on
// the watch line; an operator-terminal start keeps its old text.
// trace:STORY-HOME-1053 | ai:claude
#[cfg(test)]
#[test]
fn story_home_1053_watch_line_names_the_consent_source() {
    let allowed = Some(crate::events::ConfigConsent {
        path: ".aida/config.toml".into(),
        commit: "abc1234".into(),
    });
    let starting = "starting (allowed by .aida/config.toml at abc1234)";
    for (consent_source, hint) in [(allowed, starting), (None, "starting")] {
        let kind = EventKind::UncontainedLaunch {
            vendor: "v".into(),
            operator_shell_name: "o".into(),
            containment_debt: "d".into(),
            cwd: "/w".into(),
            failure: None,
            consent_source,
        };
        assert_eq!(describe(&kind), ("uncontained-launch", hint.to_owned()));
        let raw = serde_json::to_string(&Event::new(None, "run-1", kind)).unwrap();
        let line = render_one(
            &raw,
            Feed {
                seat: None,
                all: true,
                json: false,
                verbose: false,
            },
        )
        .unwrap();
        assert!(
            line.ends_with(&format!("uncontained-launch — {hint}")),
            "{line}"
        );
    }
}
