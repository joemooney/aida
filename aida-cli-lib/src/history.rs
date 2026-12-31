// trace:TASK-3429 | ai:codex
//! `aida history` — project event timeline decoded from the orphan branch.
//!
//! Walks `git log` on the `aida-store` orphan branch via shell-out,
//! parses each commit's YAML diff with `serde_yaml::Value`, and emits one
//! logical Event per change. Output is reverse-chronological so the most
//! recent activity is at the top, matching `git log` defaults.
//!
//! trace:FR-1-037 | ai:claude

use anyhow::{Context, Result};
use colored::Colorize;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use serde_yaml::Value;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command as ProcessCommand;

// trace:STORY-1728 | ai:claude
#[path = "history_args.rs"]
pub(crate) mod history_args;
pub(crate) use history_args::*;

/// Options threaded down from the CLI handler. Keeps the public function
/// signature stable when new filters get added.
#[derive(Debug, Clone)]
pub struct HistoryOpts {
    pub limit: usize,
    pub max_commits: usize,
    /// Whether `max_commits` came from an explicit `--max-commits` (vs the
    /// `(limit*5).max(50)` events-mode default computed when the flag was
    /// omitted). Gates the BUG-1617 "window ran out" notice: a caller who
    /// pinned the window on purpose already knows it's narrow, so the hint
    /// on how to widen it would be noise.
    // trace:BUG-1617 | ai:claude
    pub max_commits_explicit: bool,
    pub events_mode: bool,
    pub id_filter: Option<String>,
    pub type_filter: Option<String>,
    pub author_filter: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub status_changes_only: bool,
    /// TASK-507: `--shipped` — only transitions into Completed (merged to the
    /// default branch), from any prior status: the "did my ship register?"
    /// view, vs `--all`'s recency-blind archive dump. Implies events mode.
    // trace:TASK-507 | ai:claude
    // trace:BUG-1636 | ai:claude
    pub shipped_only: bool,
    /// `--to <status>`: keep status transitions whose new status is this
    /// one (canonical form from [`resolve_status_filter`]). Implies events
    /// mode. See [`event_kind_allowed`] for how it combines with the other
    /// event selectors.
    // trace:TASK-1512 | ai:claude
    pub to_status: Option<String>,
    /// `--from <status>`: keep status transitions leaving this status.
    /// Combined with `--to`, both ends must match.
    // trace:TASK-1512 | ai:claude
    pub from_status: Option<String>,
    /// `--opened` / `--created`: keep spec-creation (`added`) events, the
    /// specs filed in the window, whatever status they were filed at.
    // trace:TASK-1512 | ai:claude
    pub opened_only: bool,
    pub comments_only: bool,
    pub oneline: bool,
    /// Spec-IDs currently archived. The default `aida history` view hides
    /// rows whose spec_id is in this set. Empty when `--all` or `--archived`
    /// was passed (no hiding needed). trace:STORY-441 | ai:claude
    pub archived_specs: std::collections::HashSet<String>,
    /// When `Some`, only rows whose spec_id is in this set are shown.
    /// Used by `--archived` to narrow the view to the archive itself.
    /// trace:STORY-441 | ai:claude
    pub archived_only_specs: Option<std::collections::HashSet<String>>,
    /// Spec-IDs currently deferred (flag set OR `deferred:*`-tagged). The
    /// default `aida history` view hides rows whose spec_id is in this set.
    /// Empty when `--all` or `--deferred` was passed. trace:STORY-584 | ai:claude
    pub deferred_specs: std::collections::HashSet<String>,
    /// When `Some`, only rows whose spec_id is in this set are shown.
    /// Used by `--deferred` to narrow to the primed shelf. trace:STORY-584 | ai:claude
    pub deferred_only_specs: Option<std::collections::HashSet<String>>,
    /// STORY-737 (delight #4): hide stateless internal META rows (the 6
    /// AI-prompt templates `aida init` seeds) from the default activity view
    /// so a fresh project's one real spec isn't drowned — matching `aida list`
    /// and `aida status`, which already exclude them. The caller leaves this
    /// `false` when `--include-meta` or an explicit `--type meta` was passed.
    // trace:STORY-737 | ai:claude
    pub exclude_meta: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct CommitMeta {
    pub(crate) sha: String,
    pub(crate) iso_timestamp: String,
    /// Author email from `git log %ae`. We prefer the YAML's
    /// `last_modified_by` field at event-rendering time, but the git
    /// author is the fallback when the YAML doesn't have one.
    pub(crate) git_author: String,
    /// Authorizing seat/grant or orchestrator parsed from git trailers
    /// (`Aida-Authority`, `Aida-Seat`, `Aida-Grant`).
    // trace:TASK-1737 | ai:antigravity
    pub(crate) authority: Option<EventAuthority>,
}

/// Authority recorded on an advisor-gated status advance (`TASK-1737`).
// trace:TASK-1737 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventAuthority {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
}

impl EventAuthority {
    /// Human-readable authority clause for `aida history events`.
    // trace:TASK-1737 | ai:antigravity
    pub fn display_clause(&self) -> String {
        match (
            self.kind.as_str(),
            self.seat.as_deref(),
            self.grant.as_deref(),
        ) {
            ("grant", Some(seat), Some(grant)) => {
                format!("authority: grant ({seat}, {grant})")
            }
            ("grant", Some(seat), None) => format!("authority: grant ({seat})"),
            ("grant", None, Some(grant)) => format!("authority: grant ({grant})"),
            (kind, _, _) => format!("authority: {kind}"),
        }
    }
}

/// TASK-507: is this event a ship — a status transition into Completed
/// (merged to the default branch)? The `--shipped` view keeps only these.
///
/// BUG-1636: any prior status counts, not just Done. The merge path now
/// writes `InProgress → Completed` directly, and older ships went through
/// `Done → Completed`; both are ships. A `Completed → Completed` no-op and a
/// reopen away from Completed are not. A reopen followed by a re-complete
/// does count: the second completion is a separate merge of reworked
/// content, so it is its own ship event. `--shipped` is therefore the same
/// as `--to completed`.
// trace:TASK-507 | ai:claude
// trace:BUG-1636 | ai:claude
pub(crate) fn is_ship_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::StatusChange { from, to, .. }
            if to.eq_ignore_ascii_case("Completed") && !from.eq_ignore_ascii_case("Completed")
    )
}

/// `--status-changes` and `--comments` each narrow to "just this kind of
/// event." Applied as two independent hard (AND) filters, passing both at
/// once used to silently produce an always-empty result — no event is ever
/// both a status change AND a comment — an incoherence TASK-1480's "keep
/// --status-changes, --comments ... coherent" acceptance bar calls out.
/// Combine them with OR instead: with both set, either kind passes; with
/// neither set, everything passes (unchanged from before).
///
/// TASK-1512 adds two more selectors to the same union: `--opened` selects
/// spec-creation events, and `--to`/`--from` select status transitions.
/// `--to`/`--from` also refine every status transition the query keeps,
/// so `--status-changes --to approved` is just the approvals, while
/// `--opened --to approved` is the specs filed plus the approvals.
// trace:TASK-1480 | ai:claude
// trace:TASK-1512 | ai:claude
fn event_kind_allowed(kind: &EventKind, opts: &HistoryOpts) -> bool {
    let transition = has_transition_filter(opts);
    if !opts.status_changes_only && !opts.comments_only && !opts.opened_only && !transition {
        return true;
    }
    match kind {
        EventKind::StatusChange { from, to, .. } => {
            (opts.status_changes_only || transition) && transition_matches(from, to, opts)
        }
        EventKind::CommentsAdded { .. } => opts.comments_only,
        EventKind::Added { .. } => opts.opened_only,
        _ => false,
    }
}

/// Whether `--to` or `--from` was given.
// trace:TASK-1512 | ai:claude
pub(crate) fn has_transition_filter(opts: &HistoryOpts) -> bool {
    opts.to_status.is_some() || opts.from_status.is_some()
}

/// A status spelling reduced to its letters, lowercased, so the stored
/// `In Progress` / `InProgress` / `in_progress` forms all compare equal.
// trace:TASK-1512 | ai:claude
pub(crate) fn status_key(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Does the transition `from → to` pass `--to`/`--from`? A transition must
/// change the status (a respelling such as `In Progress → InProgress` is
/// not one), so `--to completed` is exactly `--shipped`'s "a transition
/// into Completed from any other status".
// trace:TASK-1512 | ai:claude
fn transition_matches(from: &str, to: &str, opts: &HistoryOpts) -> bool {
    if !has_transition_filter(opts) {
        return true;
    }
    let (from_key, to_key) = (status_key(from), status_key(to));
    if from_key == to_key {
        return false;
    }
    let to_ok = opts
        .to_status
        .as_deref()
        .is_none_or(|want| status_key(want) == to_key);
    let from_ok = opts
        .from_status
        .as_deref()
        .is_none_or(|want| status_key(want) == from_key);
    to_ok && from_ok
}

/// Refuse `--from X --to X`: a transition always changes the status, so
/// the pair could never match anything. `from`/`to` are canonical names
/// from [`resolve_status_filter`]; the flag names are how the caller
/// spells them (`--from`/`--to` on the CLI, `from`/`to` over MCP). The
/// message starts with `invalid combination:` so MCP reports it as an
/// invalid argument.
// trace:TASK-1512 | ai:claude
pub fn validate_transition_pair(
    from: Option<&str>,
    to: Option<&str>,
    from_flag: &str,
    to_flag: &str,
) -> Result<()> {
    if let (Some(f), Some(t)) = (from, to) {
        if status_key(f) == status_key(t) {
            anyhow::bail!(
                "invalid combination: {from_flag} and {to_flag} are both `{t}`; a transition \
                 always changes the status, so nothing can match. Use {to_flag} alone for \
                 transitions into it, or {from_flag} alone for transitions out of it"
            );
        }
    }
    Ok(())
}

/// Resolve a `--to`/`--from` value to its canonical status name. Accepts
/// the spellings `aida edit --status` accepts (`in-progress`,
/// `in_progress`, `InProgress`, any case), plus `accepted` for Approved
/// (the ADR spelling). An unknown value is an error naming the valid set.
// trace:TASK-1512 | ai:claude
pub fn resolve_status_filter(flag: &str, raw: &str) -> Result<String> {
    if raw.trim().eq_ignore_ascii_case("accepted") {
        return Ok("Approved".to_string());
    }
    crate::validate_status_input(raw.trim())
        .map(str::to_string)
        .map_err(|_| {
            anyhow::anyhow!(
                "invalid status `{raw}` for {flag}: expected one of: {} (or `accepted`, \
                 which means approved)",
                crate::VALID_STATUS_INPUTS
            )
        })
}

/// Serializable so the history index can store each decoded event and
/// render it byte-identically to a fresh git walk. Any change to this
/// shape must bump `history_cache::HISTORY_DECODER_VERSION`.
// trace:TASK-1507 | ai:claude
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum EventKind {
    Added {
        title: String,
        req_type: String,
        priority: String,
        /// The status the spec was filed at, so the status flow can show a
        /// creation as `(new) → <status>`. Not rendered by the events feed.
        // trace:STORY-1650 | ai:claude
        #[serde(default)]
        status: String,
    },
    Deleted {
        title: String,
    },
    StatusChange {
        from: String,
        to: String,
        // trace:TASK-1737 | ai:antigravity
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authority: Option<EventAuthority>,
    },
    PriorityChange {
        from: String,
        to: String,
    },
    TitleChange {
        from: String,
        to: String,
    },
    DescriptionEdited,
    OwnerChange {
        from: String,
        to: String,
    },
    FeatureChange {
        from: String,
        to: String,
    },
    TypeChange {
        from: String,
        to: String,
    },
    TagsChange {
        added: Vec<String>,
        removed: Vec<String>,
    },
    CommentsAdded {
        count: usize,
        author: Option<String>,
    },
    RelationshipsChange {
        added: usize,
        removed: usize,
        /// BUG-1631: the edges that changed, so the feed can show
        /// `STORY-1 → child TASK-2` instead of only a count. Empty on an
        /// event decoded before edges were recorded.
        // trace:BUG-1631 | ai:claude
        #[serde(default)]
        edges: Vec<RelEdge>,
    },
}

/// One relationship edge added to or removed from a spec, as stored on the
/// spec's YAML (`rel_type` + the target's UUID). `target` is the target's
/// spec ID, filled in after the events are collected (see
/// [`resolve_edge_targets`]); the history index stores it unresolved.
// trace:BUG-1631 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct RelEdge {
    pub(crate) added: bool,
    pub(crate) rel_type: String,
    pub(crate) target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
}

impl RelEdge {
    /// The target as a reader should see it: its spec ID when known, else
    /// the first 8 characters of its UUID (a since-deleted target).
    // trace:BUG-1631 | ai:claude
    pub(crate) fn target_label(&self) -> String {
        match &self.target {
            Some(t) => t.clone(),
            None => self.target_id.chars().take(8).collect(),
        }
    }

    /// The edge from `source`'s side, e.g. `STORY-1 → child TASK-2`.
    /// Stored `rel_type` names the source's role toward the target
    /// (`Parent` on the parent), so `Parent`/`Child` read as the target's
    /// role: STORY-1 `Parent` TASK-2 means TASK-2 is STORY-1's child.
    // trace:BUG-1631 | ai:claude
    pub(crate) fn describe(&self, source: &str) -> String {
        format!(
            "{source} \u{2192} {} {}",
            rel_label(&self.rel_type),
            self.target_label()
        )
    }
}

/// Reader-facing label for a stored `rel_type`: `Parent` → `child`,
/// `Child` → `parent`, other variants kebab-cased (`BlockedBy` →
/// `blocked-by`), custom names unchanged.
// trace:BUG-1631 | ai:claude
fn rel_label(rel_type: &str) -> String {
    match rel_type {
        "Parent" => "child".to_string(),
        "Child" => "parent".to_string(),
        other => {
            let mut out = String::new();
            for (i, ch) in other.chars().enumerate() {
                if ch.is_ascii_uppercase() {
                    if i > 0 {
                        out.push('-');
                    }
                    out.push(ch.to_ascii_lowercase());
                } else {
                    out.push(ch);
                }
            }
            out
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Event {
    pub(crate) sha: String,
    pub(crate) timestamp: String,
    /// Resolved author — YAML's `last_modified_by` if present, else git
    /// committer email's local-part.
    pub(crate) author: String,
    pub(crate) spec_id: String,
    pub(crate) short_id: String,
    pub(crate) req_type: String,
    pub(crate) kind: EventKind,
}

/// Structured event record for MCP and other programmatic consumers.
/// It is derived from the same orphan-branch decoder used by `aida history`
/// so CLI and MCP history views cannot drift.
/// trace:TASK-538 | ai:codex
#[derive(Debug, Clone, Serialize)]
pub struct HistoryEventRecord {
    pub sha: String,
    pub timestamp: String,
    pub author: String,
    pub spec_id: String,
    pub req_type: String,
    pub kind: String,
    pub summary: String,
    pub detail: JsonValue,
    /// The spec ID again, under the short per-event row name (`id`) the
    /// JSON projection documents; same value as `spec_id`.
    // trace:BUG-1635 | ai:claude
    pub id: String,
    pub short_id: String,
    /// The event time again, under the short row name `ts`; same value as
    /// `timestamp`.
    // trace:BUG-1635 | ai:claude
    pub ts: String,
    /// Old value for a field transition (status, priority, title, owner,
    /// feature, type); `null` for any other kind of event.
    // trace:BUG-1635 | ai:claude
    pub from: Option<String>,
    /// New value for a field transition; `null` for any other kind.
    // trace:BUG-1635 | ai:claude
    pub to: Option<String>,
    /// Authority recorded on an advisor-gated status advance (`TASK-1737`),
    /// omitted when absent.
    // trace:TASK-1737 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<EventAuthority>,
}

/// Whether a single-spec `aida history` call (`--id` or the positional
/// SPEC-ID alias, both resolved into `opts.id_filter` before this point)
/// renders the status-progression view rather than the full event trail.
/// `--full`/`events` (an explicit request for the complete trail) and
/// `--shipped` set `events_mode`, which wins.
///
/// BUG-1635: this no longer depends on whether the caller is a human at a
/// terminal. Agent/piped callers used to fall back to a one-row digest,
/// so they never saw the transitions a human saw; now every output format
/// renders the same progression (human prose, TOON rows, JSON rows).
// trace:TASK-1480 | ai:claude
// trace:BUG-1635 | ai:claude
pub(crate) fn single_spec_uses_progress_view(opts: &HistoryOpts) -> bool {
    opts.id_filter.is_some() && !opts.events_mode
}

/// Which flags switch `aida history` from the per-spec digest to the
/// per-event feed. Returns the `events_mode` the CLI stores in
/// [`HistoryOpts`].
///
/// `--full`/`events` and the event selectors (`--shipped`, `--to`,
/// `--from`, `--opened`, passed together as `event_selector`) always do.
/// Without a SPEC-ID, so do
/// the flags that only mean something per event: `--status-changes`,
/// `--comments`, `--oneline` and `--json` (the digest has one row per
/// spec, so honoring them there is impossible and ignoring them silently
/// answered a different question). With a SPEC-ID they narrow or restyle
/// the status-progression view instead, so they leave `events_mode` off.
// trace:BUG-1635 | ai:claude
// trace:TASK-1512 | ai:claude
pub(crate) fn resolve_events_mode(
    explicit_events: bool,
    single_spec: bool,
    event_selector: bool,
    status_changes: bool,
    comments: bool,
    oneline: bool,
    json: bool,
) -> bool {
    explicit_events
        || event_selector
        || (!single_spec && (status_changes || comments || oneline || json))
}

/// The default `--max-commits` window when the caller did not pin one.
/// A bare `--full`/`events` feed, or a bare multi-spec `--json`, walks
/// 5x `--limit` (at least 50): it decodes every commit, so it scans
/// shallow. Everything else walks 250: the digest touches each commit
/// once, and a narrowing filter (`--shipped`, `--to`, `--from`,
/// `--opened`, `--status-changes`, `--comments`, `--oneline`; the first
/// four arrive together as `event_selector`) or a single SPEC-ID needs
/// depth to find
/// anything. The window follows the mode, never the output format:
/// adding `--json` to a filtered query does not change it.
// trace:BUG-1635 | ai:claude
// trace:TASK-1512 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn default_max_commits(
    limit: usize,
    explicit_events: bool,
    single_spec: bool,
    json: bool,
    event_selector: bool,
    status_changes: bool,
    comments: bool,
    oneline: bool,
) -> usize {
    let filtered = event_selector || status_changes || comments || oneline;
    let shallow = explicit_events || (json && !single_spec && !filtered);
    if shallow {
        (limit * 5).max(50)
    } else {
        250
    }
}

/// How one `aida history` answer is rendered. Precedence: `--json`, then
/// `--oneline`, then TOON for agent/piped callers, else the human view.
// trace:BUG-1635 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryOutput {
    Human,
    Toon,
    Json,
    Oneline,
}

impl HistoryOutput {
    pub(crate) fn select(json: bool, oneline: bool, agent_mode: bool) -> Self {
        if json {
            HistoryOutput::Json
        } else if oneline {
            HistoryOutput::Oneline
        } else if agent_mode {
            HistoryOutput::Toon
        } else {
            HistoryOutput::Human
        }
    }
}

// trace:TASK-1502 | ai:claude
type ResolvedWindow = (
    HistoryOpts,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
);

/// Resolve `opts.since`/`opts.until` into concrete UTC instants up front,
/// before any git shelling. Accepts every form `queue_cmd::parse_since_arg_at`
/// does: a compact relative duration (`5h`, `7d`, `30m`, `2w`), the phrase
/// form (`24 hours ago`), an RFC3339 timestamp (zone honored exactly), a
/// zone-less ISO datetime (local time), or a bare ISO date (local midnight).
///
/// Reuses the same grammar `aida archive --older-than` and `aida queue
/// progress --since` use rather than adding another parser. Bounds are
/// resolved here, not left to `git log --since=`, because git's approxidate
/// parser misreads compact units (`git log --since=30m` is read as a date
/// on the 30th and matches nothing) and silently ignores unparseable values.
/// Returns a clone of `opts` with `since`/`until` rewritten to unambiguous
/// RFC3339 strings, so every downstream `git log` call works unmodified,
/// plus the resolved instants for display. Rejects `--since` later than
/// `--until`, since that window can never match anything. `now` and `tz`
/// are injectable so tests get deterministic output regardless of the wall
/// clock or system timezone; production passes `chrono::Local`.
// trace:TASK-1502 | ai:claude
pub(crate) fn resolve_history_window<Tz>(
    opts: &HistoryOpts,
    now: chrono::DateTime<chrono::Utc>,
    tz: &Tz,
) -> Result<ResolvedWindow>
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    let since_at = opts
        .since
        .as_deref()
        .map(|raw| parse_history_bound(raw, "--since", now, tz))
        .transpose()?;
    let until_at = opts
        .until
        .as_deref()
        .map(|raw| parse_history_bound(raw, "--until", now, tz))
        .transpose()?;
    validate_window_order(since_at, until_at, tz)?;
    let mut resolved = opts.clone();
    resolved.since = since_at.map(|d| d.to_rfc3339());
    resolved.until = until_at.map(|d| d.to_rfc3339());
    Ok((resolved, since_at, until_at))
}

/// Shared by `resolve_history_window` and `history_kind_report`'s `--kind`
/// path so the reversed-order check (and its error wording) lives in one
/// place instead of being duplicated per `aida history` sub-mode.
// trace:TASK-1502 | ai:claude
pub(crate) fn validate_window_order<Tz>(
    since_at: Option<chrono::DateTime<chrono::Utc>>,
    until_at: Option<chrono::DateTime<chrono::Utc>>,
    tz: &Tz,
) -> Result<()>
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    if let (Some(s), Some(u)) = (since_at, until_at) {
        if s > u {
            anyhow::bail!(
                "--since resolves to {} which is later than --until's {} — \
                 that window can never match anything; swap the bounds or \
                 widen one",
                fmt_window_ts(s, tz),
                fmt_window_ts(u, tz),
            );
        }
    }
    Ok(())
}

/// One time bound for `aida history`, with an error message labeled for the
/// flag that actually produced it (`parse_since_arg_at`'s own message always
/// says `--since`, which would misname a bad `--until`). A DST gap/overlap
/// error is kept verbatim so the caller learns why the value was refused.
// trace:TASK-1502 | ai:claude
pub(crate) fn parse_history_bound<Tz: chrono::TimeZone>(
    raw: &str,
    flag: &str,
    now: chrono::DateTime<chrono::Utc>,
    tz: &Tz,
) -> Result<chrono::DateTime<chrono::Utc>> {
    // trace:TASK-1509 | ai:claude — the relabeling now lives beside the
    // shared parser so every time-bound flag reports errors the same way.
    crate::queue_cmd::parse_time_bound_at(raw, flag, now, tz)
}

/// Renders `d` in timezone `tz` with an explicit numeric zone (`%z`) taken
/// from that instant's own offset, so the `Window:` line (and any error
/// quoting a bound) states the offset actually in effect on that date,
/// including across a DST change.
// trace:TASK-1502 | ai:claude
fn fmt_window_ts<Tz>(d: chrono::DateTime<chrono::Utc>, tz: &Tz) -> String
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    d.with_timezone(tz).format("%Y-%m-%d %H:%M %z").to_string()
}

/// The human-output "here's what I actually queried" line, unambiguous
/// even when the caller typed a relative duration or a bare date. `None`
/// when neither bound was given (nothing to show).
// trace:TASK-1502 | ai:claude
pub(crate) fn format_resolved_window<Tz>(
    since_at: Option<chrono::DateTime<chrono::Utc>>,
    until_at: Option<chrono::DateTime<chrono::Utc>>,
    tz: &Tz,
) -> Option<String>
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    match (since_at, until_at) {
        (None, None) => None,
        (Some(s), None) => Some(format!(
            "Window: since {} (open-ended)",
            fmt_window_ts(s, tz)
        )),
        (None, Some(u)) => Some(format!(
            "Window: until {} (unbounded start)",
            fmt_window_ts(u, tz)
        )),
        (Some(s), Some(u)) => Some(format!(
            "Window: {} \u{2192} {}",
            fmt_window_ts(s, tz),
            fmt_window_ts(u, tz)
        )),
    }
}

/// What a query with no SPEC-ID and no events mode shows.
// trace:STORY-1650 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareView {
    /// The status flow (the default): one line per status change, served
    /// only from the history index; the digest plus a note when the index
    /// cannot answer.
    Flow,
    /// `--digest`: one row per requirement, sorted by last touch.
    Digest,
}

/// `json` selects the JSON projection of the chosen view (`--json` /
/// `--format json`). `bare` picks what a query with no SPEC-ID and no
/// events mode shows.
// trace:BUG-1631 | ai:claude
// trace:STORY-1650 | ai:claude
pub fn run(store_path: &Path, opts: &HistoryOpts, json: bool, bare: BareView) -> Result<()> {
    if !store_path.is_dir() {
        anyhow::bail!(
            "Not a git-canonical AIDA store: {}\n\
             aida history walks the orphan branch's git log; the legacy SQLite\n\
             backend has no per-edit history surface.",
            store_path.display()
        );
    }

    // trace:TASK-1502 | ai:claude
    let (resolved_opts, since_at, until_at) =
        resolve_history_window(opts, chrono::Utc::now(), &chrono::Local)?;
    let opts = &resolved_opts;
    // BUG-1631: `--json` stdout is pure JSON, even at a human terminal.
    // trace:BUG-1631 | ai:claude
    if show_window_line(json, crate::agent_output_mode()) {
        if let Some(line) = format_resolved_window(since_at, until_at, &chrono::Local) {
            println!("{}", line.dimmed());
        }
    }

    // BUG-1635: one output selection for every view, so the progression
    // and the events feed render the same rows whether a human or a script
    // is reading. trace:BUG-1635 | ai:claude
    let output = HistoryOutput::select(json, opts.oneline, crate::agent_output_mode());

    // TASK-1480: a single spec (`--id` / the positional SPEC-ID alias)
    // without `--full`/`events` gets the status-progression view, in
    // every output format (BUG-1635). trace:TASK-1480 | ai:claude
    if single_spec_uses_progress_view(opts) {
        return run_single_spec_progress(store_path, opts, output);
    }

    // trace:STORY-1650 | ai:claude
    if !opts.events_mode {
        return match bare {
            BareView::Flow => crate::history_flow::run(store_path, opts, output),
            BareView::Digest => run_digest_view(store_path, opts, output),
        };
    }

    let (filtered, hidden_archived, window_exhausted, source) =
        collect_filtered_events_sourced(store_path, opts)?;

    // BUG-1631: the JSON projection mirrors the MCP history tool's shape;
    // every record carries its `spec_id`.
    if output == HistoryOutput::Json {
        let payload = events_json(&filtered, window_exhausted, &source);
        println!("{}", crate::cache_output::json_pretty(&payload)?);
        return Ok(());
    }

    if filtered.is_empty() {
        eprintln!("{}", "(no events match the filter)".dimmed());
        // BUG-1636: `hidden_archived` counts every archived spec, not the
        // events this filter hid, so a count here pointed at archiving as
        // the likely cause of an empty result when it usually is not. Say
        // neutrally that the view excludes archived specs.
        // trace:BUG-1636 | ai:claude
        if hidden_archived > 0 {
            eprintln!(
                "{}",
                "(this view excludes archived specs; --all includes them, --archived shows only them)"
                    .dimmed()
            );
        }
        print_window_exhausted_notice(opts, window_exhausted, filtered.len());
        print_fallback_footer(&source);
        return Ok(());
    }

    print!("{}", render_events_feed(&filtered, opts, output));

    print_window_exhausted_notice(opts, window_exhausted, filtered.len());
    print_fallback_footer(&source);

    Ok(())
}

/// The events feed as text for every non-JSON output: one line per event
/// for `--oneline`, a TOON table (BUG-1631) for agent callers, else the
/// human blocks. Always newline-terminated.
// trace:BUG-1635 | ai:claude
pub(crate) fn render_events_feed(
    events: &[Event],
    opts: &HistoryOpts,
    output: HistoryOutput,
) -> String {
    match output {
        HistoryOutput::Oneline => render_oneline(events),
        HistoryOutput::Toon => format!("{}\n", render_events_toon(events)),
        HistoryOutput::Human => render_events_human(events, opts.id_filter.is_none()),
        // `run` prints JSON through `events_json` before it ever renders
        // text, so this arm is never reached.
        HistoryOutput::Json => unreachable!("render_events_feed: JSON is rendered by events_json"),
    }
}

/// One `format_oneline` line per event.
// trace:BUG-1635 | ai:claude
fn render_oneline(events: &[Event]) -> String {
    events
        .iter()
        .map(|e| format!("{}\n", format_oneline(e)))
        .collect()
}

/// Whether `run` prints the human `Window: …` line on stdout: never for
/// `--json` (its stdout must parse as JSON) nor for agent output.
// trace:BUG-1631 | ai:claude
pub(crate) fn show_window_line(json: bool, agent_mode: bool) -> bool {
    !json && !agent_mode
}

/// Where a history answer came from. MCP reports it as `source` (plus
/// `index_tip`); a human terminal gets a footer only on a fallback.
// trace:TASK-1508 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistorySource {
    /// Served from the history index, as of this store commit.
    Index { tip: String },
    /// Read by walking the store's git log. `fallback` is true when the
    /// index was switched on but could not answer (a miss or an error),
    /// false when it was switched off with `AIDA_HISTORY_CACHE=0`.
    GitWalk { fallback: bool },
}

impl HistorySource {
    /// The machine-readable `source` value.
    pub fn as_str(&self) -> &'static str {
        match self {
            HistorySource::Index { .. } => "history-cache",
            HistorySource::GitWalk { .. } => "git-walk",
        }
    }

    /// The store commit an index-served answer reflects; `None` for a walk.
    pub fn index_tip(&self) -> Option<&str> {
        match self {
            HistorySource::Index { tip } => Some(tip),
            HistorySource::GitWalk { .. } => None,
        }
    }
}

/// Records for MCP and other programmatic consumers, with provenance.
// trace:TASK-1508 | ai:claude
#[derive(Debug, Clone)]
pub struct EventRecords {
    pub events: Vec<HistoryEventRecord>,
    pub window_exhausted: bool,
    pub source: HistorySource,
}

/// The dim footer a human sees when the fast path could not answer and the
/// slower full read did. `None` when the index answered, when it was
/// switched off on purpose (then the slow read is expected, not news), or
/// for agent/piped output (`agent_mode`), which stays script-clean like the
/// other `(...)` hints; MCP reports `source` instead.
// trace:TASK-1508 | ai:claude
pub(crate) fn fallback_footer_text(
    source: &HistorySource,
    agent_mode: bool,
) -> Option<&'static str> {
    if agent_mode {
        return None;
    }
    match source {
        HistorySource::GitWalk { fallback: true } => Some(
            "(answered from the full change history, not the faster saved copy — this can take longer)",
        ),
        _ => None,
    }
}

/// Print [`fallback_footer_text`] on stderr (human terminal only).
// trace:TASK-1508 | ai:claude
fn print_fallback_footer(source: &HistorySource) {
    if let Some(msg) = fallback_footer_text(source, crate::agent_output_mode()) {
        eprintln!("{}", msg.dimmed());
    }
}

/// BUG-1617: `aida history events` bounds its `git log` walk to
/// `opts.max_commits` commits (by default `(limit*5).max(50)`). When that
/// window is used up before `--limit` events were found, the command used
/// to just... stop, with no indication fewer results came back than asked
/// for. Tell a human caller how to widen the walk — but only when it's
/// actually the DEFAULT window that ran out (an explicit `--max-commits`
/// means the caller already knows they narrowed it) and only when a human
/// is reading (agent/piped output is script-parsed; `window_exhausted` in
/// the JSON/MCP surface is the machine-readable equivalent there, and
/// injecting a prose line into that stream would just be noise to strip).
/// Prints to stderr like the other `(...)` hints in this module, so it
/// never pollutes stdout for a caller piping the event lines themselves.
// trace:BUG-1617 | ai:claude
pub(crate) fn print_window_exhausted_notice(
    opts: &HistoryOpts,
    window_exhausted: bool,
    shown: usize,
) {
    // Agent/piped output is script-parsed; `window_exhausted` in the
    // JSON/MCP surface is the machine-readable equivalent there, and a
    // prose line would just be noise a script has to filter back out.
    if crate::agent_output_mode() {
        return;
    }
    if let Some(msg) = window_exhausted_notice_text(opts, window_exhausted, shown) {
        eprintln!("{}", msg.dimmed());
    }
}

/// The notice text (if any) for [`print_window_exhausted_notice`] — split
/// out as a pure function so the "when do we print" logic is testable
/// without capturing stdout/stderr. `None` when the limit was met, no
/// events were exhausted, or the caller explicitly pinned `--max-commits`
/// (they already know they narrowed the walk).
// trace:BUG-1617 | ai:claude
fn window_exhausted_notice_text(
    opts: &HistoryOpts,
    window_exhausted: bool,
    shown: usize,
) -> Option<String> {
    if !window_exhausted || opts.max_commits_explicit {
        return None;
    }
    Some(format!(
        "(only {shown} of the requested {limit} found — the default {max_commits}-commit history window ran out first; widen it with --max-commits <N>, or bound the walk with --since/--until)",
        shown = shown,
        limit = opts.limit,
        max_commits = opts.max_commits,
    ))
}

/// TASK-1480: the default view for a single spec (`--id` / positional
/// SPEC-ID) without `--full`/`events` — status transitions (or, with
/// `--comments`, a comment timeline; the CLI layer already folded
/// "neither flag given" into `status_changes_only`) in chronological
/// order, each with a timestamp and old→new status. Reuses the exact same
/// decoder and filters as the full events feed (`collect_filtered_events`)
/// so this view can never drift from it — it only narrows *which* event
/// kinds show and reads oldest-first (a progression reads forward in
/// time), the opposite of the full trail's git-log-style newest-first.
///
/// BUG-1635: every output format renders the same rows — the human view,
/// a TOON table (one row per transition) and a JSON document.
// trace:TASK-1480 | ai:claude
// trace:BUG-1635 | ai:claude
fn run_single_spec_progress(
    store_path: &Path,
    opts: &HistoryOpts,
    output: HistoryOutput,
) -> Result<()> {
    let id = opts
        .id_filter
        .as_deref()
        .expect("run_single_spec_progress requires opts.id_filter");

    let (mut filtered, _hidden_archived, window_exhausted, source) =
        collect_filtered_events_unresolved(store_path, opts)?;
    resolve_edge_targets(store_path, &mut filtered);

    if filtered.is_empty() {
        // Errors when the id never had any recorded history at all.
        ensure_spec_has_history(store_path, opts, id)?;
    }

    // Oldest-first: see the doc comment above.
    filtered.reverse();

    // trace:BUG-3045 | ai:codex
    let (current_status, title, mut short_id) = current_snapshot(store_path, id);
    relabel(store_path, [(id, &mut short_id)]);
    for event in &mut filtered {
        event.short_id.clone_from(&short_id);
    }
    let view = Progression {
        id,
        short_id,
        title,
        current_status,
        events: &filtered,
    };
    match output {
        HistoryOutput::Json => {
            let payload = progression_json(&view, opts, window_exhausted, &source);
            println!("{}", crate::cache_output::json_pretty(&payload)?);
            return Ok(());
        }
        _ if filtered.is_empty() => {
            if output == HistoryOutput::Toon {
                print!("{}", render_progression_toon(&view, opts));
            } else {
                report_empty_single_spec(&view.short_id);
            }
        }
        HistoryOutput::Oneline => print!("{}", render_oneline(&filtered)),
        HistoryOutput::Toon => print!("{}", render_progression_toon(&view, opts)),
        HistoryOutput::Human => print!("{}", render_progression_human(&view, opts)),
    }
    print_fallback_footer(&source);
    Ok(())
}

/// One spec's progression, oldest-first, with the header facts every
/// rendering shows.
// trace:BUG-1635 | ai:claude
pub(crate) struct Progression<'a> {
    pub(crate) short_id: String,
    pub(crate) id: &'a str,
    /// Current title; empty when the spec is no longer in the store.
    pub(crate) title: String,
    /// Current status; `None` when the spec is no longer in the store.
    pub(crate) current_status: Option<String>,
    pub(crate) events: &'a [Event],
}

/// The progression's heading and its machine `view` name, by which event
/// kinds the caller asked for.
// trace:BUG-1635 | ai:claude
fn progression_label(opts: &HistoryOpts) -> (&'static str, &'static str) {
    match (opts.status_changes_only, opts.comments_only) {
        (true, true) => (
            "Status + comment timeline",
            "history-status-comment-timeline",
        ),
        (_, true) => ("Comment timeline", "history-comment-timeline"),
        _ => ("Status progression", "history-progression"),
    }
}

/// The human progression view: header, one line per event, count footer.
// trace:TASK-1480 | ai:claude
// trace:BUG-1635 | ai:claude
pub(crate) fn render_progression_human(view: &Progression<'_>, opts: &HistoryOpts) -> String {
    let header_title = if view.title.is_empty() {
        String::new()
    } else {
        format!(" — {}", view.title)
    };
    let header_status = match &view.current_status {
        Some(s) => format!("  [current: {}]", s.green()),
        None => "  [not currently in the store]".dimmed().to_string(),
    };
    let id = view.short_id.bold();
    let mut out = format!("{id}{header_title}{header_status}\n");
    let (label, _) = progression_label(opts);
    out.push_str(&format!("{} (oldest → newest):\n\n", label.dimmed()));
    for e in view.events {
        out.push_str(&format!(
            "  {}  {}  {}  {}\n",
            e.timestamp.dimmed(),
            e.short_id.bold(),
            format_event_body(e),
            format!("(by {})", e.author).dimmed()
        ));
    }
    out.push_str(&format!(
        "\n{} event(s) shown. Pass --full for the complete edit/comment trail{}.\n",
        view.events.len(),
        if opts.comments_only {
            ""
        } else {
            ", or --comments for comment history"
        }
    ));
    out
}

/// The TOON progression view for agent/piped callers: the same header
/// facts and one row per event as the human view.
// trace:BUG-1635 | ai:claude
pub(crate) fn render_progression_toon(view: &Progression<'_>, opts: &HistoryOpts) -> String {
    let (_, view_name) = progression_label(opts);
    let rows: Vec<Vec<String>> = view
        .events
        .iter()
        .map(|e| {
            let r = event_record(e);
            vec![
                r.sha.chars().take(8).collect(),
                r.ts,
                r.author,
                r.short_id,
                r.kind,
                r.from.unwrap_or_default(),
                r.to.unwrap_or_default(),
                r.summary,
            ]
        })
        .collect();
    let mut out = format!(
        "view: {view_name}\n{}\n{}\n{}\norder: oldest-first\ncount: {}\n",
        crate::toon::scalar("id", &view.short_id),
        crate::toon::scalar("title", &view.title),
        crate::toon::scalar("current", view.current_status.as_deref().unwrap_or("")),
        rows.len()
    );
    out.push_str(&crate::toon::table_raw(
        "events",
        &[
            "sha", "when", "author", "id", "kind", "from", "to", "summary",
        ],
        &rows,
    ));
    out.push('\n');
    out
}

/// The JSON progression document: the events-feed shape (per-event rows
/// with `id`, `ts`, `author`, `kind`, `from`, `to`, `summary`) plus the
/// header facts and `order: "oldest-first"`.
// trace:BUG-1635 | ai:claude
pub(crate) fn progression_json(
    view: &Progression<'_>,
    opts: &HistoryOpts,
    window_exhausted: bool,
    source: &HistorySource,
) -> JsonValue {
    let (_, view_name) = progression_label(opts);
    let mut doc = events_json(view.events, window_exhausted, source);
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("view".into(), json!(view_name));
        obj.insert("id".into(), json!(view.id));
        obj.insert("short_id".into(), json!(view.short_id));
        obj.insert(
            "title".into(),
            if view.title.is_empty() {
                JsonValue::Null
            } else {
                json!(view.title)
            },
        );
        obj.insert("current_status".into(), json!(view.current_status));
        obj.insert("order".into(), json!("oldest-first"));
    }
    doc
}

/// TASK-1480: an id that never had any recorded history at all is an
/// "invalid ID gets a clear error" case, not a quiet empty view. The
/// re-check lifts every kind/date narrowing but keeps the id's pathspec
/// scope, so it's still a cheap, bounded git-log walk — not a full-store
/// scan.
// trace:TASK-1480 | ai:claude
fn ensure_spec_has_history(store_path: &Path, opts: &HistoryOpts, id: &str) -> Result<()> {
    let mut probe = opts.clone();
    probe.status_changes_only = false;
    probe.comments_only = false;
    probe.shipped_only = false;
    // trace:TASK-1512 | ai:claude
    probe.to_status = None;
    probe.from_status = None;
    probe.opened_only = false;
    probe.since = None;
    probe.until = None;
    let (any, _, _) = collect_filtered_events(store_path, &probe)?;
    if any.is_empty() {
        return Err(crate::not_found::requirement_not_found_in_loaded_store(id));
    }
    Ok(())
}

/// TASK-1480: the human "nothing here" hint for a real spec that is simply
/// quiet in this view.
// trace:TASK-1480 | ai:claude
fn report_empty_single_spec(id: &str) {
    eprintln!(
        "{}",
        format!("(no matching history for {id} in this view)").dimmed()
    );
    eprintln!(
        "{}",
        "(this spec has other recorded history — try --full for the complete trail)".dimmed()
    );
}

/// Best-effort "what does this spec look like right now" read for the
/// progression view's header — current status + title, straight from the
/// live YAML. `None`/empty when the spec has since been deleted (its
/// object file no longer exists); the progression view still renders fine
/// without it.
// trace:TASK-1480 | ai:claude
fn current_snapshot(store_path: &Path, spec_id: &str) -> (Option<String>, String, String) {
    let objects_root = store_path.join("objects");
    let Ok(yaml_path) = aida_core::object_store::object_path(&objects_root, spec_id) else {
        let id = aida_core::node_alias::display_spec_id(spec_id);
        return (None, String::new(), id);
    };
    let (status, title, _, short_id) = read_current(&yaml_path, spec_id);
    if status == "(deleted)" {
        (None, String::new(), short_id)
    } else {
        (Some(status), title, short_id)
    }
}

/// [`current_snapshot`] for callers outside this module — the timeline view
/// shows the same header facts as the status-progression view.
// trace:STORY-1478 | ai:claude
pub(crate) fn current_snapshot_for(store_path: &Path, spec_id: &str) -> (Option<String>, String) {
    let (status, title, _) = current_snapshot(store_path, spec_id);
    (status, title)
}

/// Collect structured event records using the same filters as
/// `aida history events`. Intended for MCP and other non-TTY consumers.
/// Returns the records, `window_exhausted` (see [`collect_filtered_events`];
/// MCP surfaces it as a top-level JSON field so a caller can tell "fewer
/// results" from "that's everything") and where the answer came from.
// trace:TASK-538 | ai:codex
// trace:BUG-1617 | ai:claude
// trace:TASK-1508 | ai:claude
pub fn collect_event_records(store_path: &Path, opts: &HistoryOpts) -> Result<EventRecords> {
    if !store_path.is_dir() {
        anyhow::bail!(
            "Not a git-canonical AIDA store: {}\n\
             aida history walks the orphan branch's git log; the legacy SQLite\n\
             backend has no per-edit history surface.",
            store_path.display()
        );
    }

    // TASK-1502: MCP's history tool shares this path, so it gets the same
    // relative-duration acceptance and since/until validation as the CLI.
    let (resolved_opts, _since_at, _until_at) =
        resolve_history_window(opts, chrono::Utc::now(), &chrono::Local)?;
    let (events, _, window_exhausted, source) =
        collect_filtered_events_sourced(store_path, &resolved_opts)?;
    Ok(EventRecords {
        events: events.iter().map(event_record).collect(),
        window_exhausted,
        source,
    })
}

// trace:STORY-1477 | ai:codex
pub fn render_template_alias(
    store_path: &Path,
    opts: &HistoryOpts,
    oneline: bool,
) -> Result<String> {
    let (resolved, _, _) = resolve_history_window(opts, chrono::Utc::now(), &chrono::Local)?;
    let (events, _, _, _) = collect_filtered_events_sourced(store_path, &resolved)?;
    Ok(render_events_feed(
        &events,
        opts,
        if oneline {
            HistoryOutput::Oneline
        } else {
            HistoryOutput::Human
        },
    ))
}

/// Returns `(events, archived_hidden_count, window_exhausted)`.
/// `window_exhausted` is true when the commit walk found at least one more
/// commit beyond `max_commits` (real history continues past the cap — see
/// the over-fetch-by-one comment on the `git log` call below) AND fewer
/// than `opts.limit` matching events were found. History that is exactly
/// `max_commits` commits long, or shorter, is NOT exhaustion — there was
/// nothing more to find regardless of window size.
// trace:BUG-1617 | ai:claude
// trace:TASK-1507 | ai:claude
fn collect_filtered_events(
    store_path: &Path,
    opts: &HistoryOpts,
) -> Result<(Vec<Event>, usize, bool)> {
    let (events, hidden, exhausted, _) = collect_filtered_events_unresolved(store_path, opts)?;
    Ok((events, hidden, exhausted))
}

/// [`collect_filtered_events`] plus where the answer came from, with
/// relationship edge targets resolved to spec IDs (BUG-1631).
// trace:TASK-1508 | ai:claude
// trace:BUG-1631 | ai:claude
pub(crate) fn collect_filtered_events_sourced(
    store_path: &Path,
    opts: &HistoryOpts,
) -> Result<(Vec<Event>, usize, bool, HistorySource)> {
    let (mut events, hidden, exhausted, source) =
        collect_filtered_events_unresolved(store_path, opts)?;
    resolve_edge_targets(store_path, &mut events);
    // trace:BUG-3045 | ai:codex
    let mut ids = std::collections::HashMap::new();
    for event in &mut events {
        event.short_id = ids
            .entry(event.spec_id.clone())
            .or_insert_with(|| crate::history_flow::current_title(store_path, &event.spec_id).1)
            .clone();
    }
    let ids = events.iter_mut().map(|e| (&*e.spec_id, &mut e.short_id));
    relabel(store_path, ids);
    Ok((events, hidden, exhausted, source))
}

/// Fill in each relationship edge's `target` spec ID. Runs after
/// filtering, and only when an edge needs it. The requirements cache's
/// uuid→spec_id rows answer first (one indexed lookup per target), but
/// only while the cache reflects the store's current HEAD: a spec's ID
/// can change for the same UUID (duplicate repair, renumbering, agreed-id
/// promotion), and a long-lived caller such as the MCP server can hold a
/// cache that has not caught up. With no readable cache, or a stale one,
/// the object files are scanned instead. A target the source cannot name (a
/// since-deleted spec) keeps `target: None` and renders as its short UUID.
// trace:BUG-1631 | ai:claude
pub(crate) fn resolve_edge_targets(store_path: &Path, events: &mut [Event]) {
    use std::collections::{HashMap, HashSet};

    let mut wanted: HashSet<String> = HashSet::new();
    for e in events.iter() {
        if let EventKind::RelationshipsChange { edges, .. } = &e.kind {
            for edge in edges {
                if edge.target.is_none() {
                    wanted.insert(edge.target_id.clone());
                }
            }
        }
    }
    if wanted.is_empty() {
        return;
    }
    let found: HashMap<String, String> = edge_targets_from_cache(store_path, &wanted)
        .unwrap_or_else(|| edge_targets_from_objects(store_path, &wanted));
    for e in events.iter_mut() {
        if let EventKind::RelationshipsChange { edges, .. } = &mut e.kind {
            for edge in edges.iter_mut() {
                if edge.target.is_none() {
                    edge.target = found.get(&edge.target_id).cloned();
                }
            }
        }
    }
}

/// uuid→spec_id from the project's requirements cache, opened read-only.
/// `None` when there is no cache, it cannot be read, or its recorded
/// `source_head_sha` is not the store's current HEAD (stale).
// trace:BUG-1631 | ai:claude
fn edge_targets_from_cache(
    store_path: &Path,
    wanted: &std::collections::HashSet<String>,
) -> Option<std::collections::HashMap<String, String>> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let path = aida_core::CachedGitBackend::default_cache_path(store_path);
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let recorded = aida_core::db::Cache::recorded_source_head(&path, &conn)?;
    let head = aida_core::git_ops::head_sha(store_path).ok()?;
    if recorded.trim().is_empty() || recorded.trim() != head.trim() {
        return None;
    }
    let mut stmt = conn
        .prepare("SELECT spec_id FROM requirements_cache WHERE id = ?1")
        .ok()?;
    let mut found = std::collections::HashMap::new();
    for uuid in wanted {
        let row: Option<Option<String>> = stmt
            .query_row([uuid], |row| row.get::<_, Option<String>>(0))
            .optional()
            .ok()?;
        if let Some(Some(spec_id)) = row {
            found.insert(uuid.clone(), spec_id);
        }
    }
    Some(found)
}

/// uuid→spec_id by reading the `id:` line near the top of each object
/// file: the fallback when no cache is readable.
// trace:BUG-1631 | ai:claude
fn edge_targets_from_objects(
    store_path: &Path,
    wanted: &std::collections::HashSet<String>,
) -> std::collections::HashMap<String, String> {
    use std::io::BufRead;
    let mut found = std::collections::HashMap::new();
    let Ok(objects) = aida_core::object_store::list_objects(&store_path.join("objects")) else {
        return found;
    };
    for (spec_id, path) in objects {
        if found.len() == wanted.len() {
            break;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        for line in std::io::BufReader::new(file).lines().take(8) {
            let Ok(line) = line else { break };
            if let Some(uuid) = line.strip_prefix("id:") {
                let uuid = uuid.trim().trim_matches(|c| c == '\'' || c == '"');
                if wanted.contains(uuid) {
                    found.insert(uuid.to_string(), spec_id.clone());
                }
                break;
            }
        }
    }
    found
}

/// The index-or-walk answer before edge targets are resolved.
// trace:TASK-1508 | ai:claude
fn collect_filtered_events_unresolved(
    store_path: &Path,
    opts: &HistoryOpts,
) -> Result<(Vec<Event>, usize, bool, HistorySource)> {
    // Switched off (`AIDA_HISTORY_CACHE=0`): the walk is the chosen path,
    // not a fallback, so no footer is owed.
    if !crate::history_cache::cache_enabled() {
        let (events, hidden, exhausted) = collect_filtered_events_git(store_path, opts)?;
        return Ok((
            events,
            hidden,
            exhausted,
            HistorySource::GitWalk { fallback: false },
        ));
    }
    // The history index answers only when it provably holds the whole
    // answer; on a miss or an error it returns `None` and the git walk
    // below (the canonical source) answers instead.
    if let Some(answer) = crate::history_cache::serve(store_path, opts) {
        return Ok((
            answer.events,
            answer.hidden_archived,
            answer.window_exhausted,
            HistorySource::Index { tip: answer.tip },
        ));
    }
    let (events, hidden, exhausted) = collect_filtered_events_git(store_path, opts)?;
    Ok((
        events,
        hidden,
        exhausted,
        HistorySource::GitWalk { fallback: true },
    ))
}

#[cfg(test)]
thread_local! {
    /// How many times this thread ran the per-commit git walk, so tests can
    /// assert structurally that a path never takes it.
    static GIT_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COLLISION_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CURRENT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of per-commit git walks this thread has run.
// trace:STORY-1650 | ai:claude
#[cfg(test)]
pub(crate) fn git_walk_count() -> usize {
    GIT_WALKS.with(|c| c.get())
}

/// Parse an RFC3339 string, unix timestamp, or ISO datetime into a unix epoch
/// timestamp in seconds. Used so git log --since/--until commands receive
/// unambiguous numeric timestamps, avoiding Git approxidate parser bugs
/// where years >= 2100 are misinterpreted as times of day (HHMM).
// trace:SPEC-441 | ai:antigravity
pub(crate) fn parse_history_timestamp_bound(raw: &str) -> Option<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp());
    }
    if let Some(stripped) = raw.strip_prefix('@') {
        if let Ok(ts) = stripped.parse::<i64>() {
            return Some(ts);
        }
    }
    if let Ok(ts) = raw.parse::<i64>() {
        return Some(ts);
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Some(dt.and_utc().timestamp());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc().timestamp());
    }
    None
}

/// Convert a time bound string for `git log --since=` or `--until=` into an
/// unambiguous numeric timestamp if parseable, or retain the raw string.
/// Passing a numeric timestamp avoids Git's approxidate parser bug where
/// 4-digit years >= 2100 are misinterpreted as time-of-day (HHMM).
// trace:SPEC-441 | ai:antigravity
pub(crate) fn format_git_log_bound(raw: &str) -> String {
    if let Some(ts) = parse_history_timestamp_bound(raw) {
        ts.to_string()
    } else {
        raw.to_string()
    }
}

/// The git-walk implementation of [`collect_filtered_events`]: the
/// canonical answer, used whenever the history index cannot serve a query,
/// and the oracle the index's parity tests compare against.
// trace:BUG-1617 | ai:claude
// trace:TASK-1507 | ai:claude
// trace:SPEC-441 | ai:antigravity
pub(crate) fn collect_filtered_events_git(
    store_path: &Path,
    opts: &HistoryOpts,
) -> Result<(Vec<Event>, usize, bool)> {
    #[cfg(test)]
    GIT_WALKS.with(|c| c.set(c.get() + 1));
    // Build a `git log` command bounded by --since / --until / --max_commits.
    // BUG-1617 review fix: over-fetch by one commit. `-n<max_commits>` alone
    // can't distinguish "history is exactly max_commits commits long" (not
    // exhausted — that's everything) from "there's more beyond the cap"
    // (exhausted) — both return exactly `max_commits` lines. Asking for one
    // extra and only ever DECODING the first `max_commits` (truncated right
    // after the log call, below) gives an unambiguous signal at the cost of
    // one extra `git log` line, not one extra `git show`.
    // trace:BUG-1617 | ai:claude
    let mut log_args: Vec<String> = vec![
        "log".into(),
        "--pretty=format:%H%x09%aI%x09%ae%x09%(trailers:key=Aida-Authority,key=Aida-Seat,key=Aida-Grant,only,unfold,separator=%x1f)".into(),
        format!("-n{}", opts.max_commits.saturating_add(1)),
    ];
    if let Some(s) = &opts.since {
        log_args.push(format!("--since={}", format_git_log_bound(s)));
    }
    if let Some(u) = &opts.until {
        log_args.push(format!("--until={}", format_git_log_bound(u)));
    }

    // Path-scope the log walk to the one spec when `--id` is set. Without
    // this, git walks the entire orphan-branch history (~15.7k commits on the
    // AIDA store) and the spec filter happens in-memory below; the pathspec
    // makes git emit only the handful of commits that touched this spec's
    // YAML, so a targeted `--id` query is ~as fast as the spec's edit count
    // rather than the whole-store walk. The in-memory id filter below still
    // runs (it also resolves UUIDs/agreed-ids to the canonical spec_id), so
    // correctness is unchanged — this just shrinks the candidate set.
    // trace:TASK-1055
    let id_pathspec: Option<String> = opts
        .id_filter
        .as_deref()
        .and_then(|id| aida_core::object_store::relative_object_path(id).ok());
    if let Some(ref path) = id_pathspec {
        // `--full-history`: git's default path simplification follows only
        // one TREESAME parent of a merge, so it drops a merged side branch
        // whose changes did not survive the merge (an `-s ours` merge, for
        // one). Unfiltered `history events` shows those side commits, so
        // `--id` must too. With it, git walks every commit the unfiltered
        // walk does, in the same order, and prints the ones whose path
        // differs from at least one parent: a subsequence of the
        // unfiltered walk. A merge that kept one side's version is listed
        // but decodes to no events (its combined diff is empty), as in the
        // unfiltered walk.
        // trace:BUG-1620 | ai:claude
        log_args.push("--full-history".into());
        log_args.push("--".into());
        log_args.push(path.clone());
    }

    let log_output = run_git(store_path, &log_args)?;
    let mut commits: Vec<CommitMeta> = log_output.lines().filter_map(parse_log_line).collect();

    // More than `max_commits` came back only because we asked for one extra
    // as a probe — that extra commit means real history continues past the
    // cap. Exactly `max_commits` (or fewer) means the cap either wasn't hit
    // or landed exactly on the true end of history; either way, nothing is
    // being hidden. Truncate back down to `max_commits` before doing any of
    // the expensive per-commit `git show` work below — the probe commit
    // itself is never decoded into events. trace:BUG-1617 | ai:claude
    let commit_walk_capped = commits.len() > opts.max_commits;
    commits.truncate(opts.max_commits);

    let mut events: Vec<Event> = Vec::new();

    for commit in &commits {
        // Only commits that actually touch object YAML files contribute
        // events. The auto-commit "chore: update requirements store" still
        // gets walked because each individual file change inside it is
        // its own event.
        // `--no-renames`: git's default rename detection pairs a delete plus
        // a similar add into one `R<score>\told\tnew` line, which the
        // single-path parse below cannot read, so both events were dropped.
        // With renames off, git reports the separate D and A lines.
        // trace:BUG-1616 | ai:claude
        let mut show_args: Vec<String> = vec![
            "show".into(),
            "--name-status".into(),
            "--no-renames".into(),
            "--format=".into(),
            commit.sha.clone(),
        ];
        // When path-scoped (`--id`), restrict the file listing to the spec's
        // YAML so a bulk "chore: update requirements store" commit that
        // happens to touch this spec doesn't also decode every other file it
        // changed. trace:TASK-1055
        if let Some(ref path) = id_pathspec {
            show_args.push("--".into());
            show_args.push(path.clone());
        }
        let changed = run_git(store_path, &show_args)?;
        for line in changed.lines() {
            // Lines look like:  M\tobjects/FR/000/FR-1-011.yaml
            //                   A\tobjects/TASK/000/TASK-1-021.yaml
            //                   D\tobjects/EPIC/000/EPIC-9999.yaml
            let mut parts = line.splitn(2, '\t');
            let status = parts.next().unwrap_or("").trim();
            let path = parts.next().unwrap_or("").trim();
            if path.is_empty() || !path.starts_with("objects/") || !path.ends_with(".yaml") {
                continue;
            }

            // Pull before/after content via `git show <sha>^:path` and
            // `git show <sha>:path`. The `^` form fails on the first commit
            // — that's fine; we treat absence as "added".
            let after = git_show_blob(store_path, &commit.sha, path).ok();
            let before = git_show_blob(store_path, &format!("{}^", commit.sha), path).ok();

            decode_into_events(
                commit,
                status,
                path,
                before.as_deref(),
                after.as_deref(),
                &mut events,
            );
        }
    }

    // Apply filters not handled by `git log` itself.
    // STORY-441: archive filtering replaces the older terminal-status hide.
    // `archived_specs` (non-empty when default `--non-archived`) hides those
    // spec events; `archived_only_specs` (Some(...) when `--archived`)
    // narrows to only those. trace:STORY-441 | ai:claude
    let mut filtered: Vec<Event> = events
        .into_iter()
        .filter(|e| event_passes_filters(e, opts))
        .collect();

    // BUG-1617: `commit_walk_capped` (computed above, right after the log
    // call) already tells us whether real history continues past the cap.
    // Combine with "did we still fall short of --limit" — a limit-satisfying
    // result is never "exhausted" even if the walk was also capped.
    // trace:BUG-1617 | ai:claude
    let window_exhausted = commit_walk_capped && filtered.len() < opts.limit;

    filtered.truncate(opts.limit);

    Ok((filtered, opts.archived_specs.len(), window_exhausted))
}

/// Every in-memory filter `aida history events` applies after decoding,
/// shared by the git walk and the history index so the two paths cannot
/// drift. `--since`/`--until`/`--max-commits` are commit-level bounds and
/// are applied before decoding, not here.
// trace:TASK-1507 | ai:claude
pub(crate) fn event_passes_filters(e: &Event, opts: &HistoryOpts) -> bool {
    if let Some(id) = &opts.id_filter {
        if !e.spec_id.eq_ignore_ascii_case(id) {
            return false;
        }
    }
    if let Some(t) = &opts.type_filter {
        if !e.req_type.eq_ignore_ascii_case(t) {
            return false;
        }
    }
    // STORY-737 (delight #4): drop stateless META prompt-template rows from
    // the default view. trace:STORY-737 | ai:claude
    if opts.exclude_meta && e.req_type.eq_ignore_ascii_case("meta") {
        return false;
    }
    // A case-sensitive substring match, deliberately (see the history index,
    // which must match it exactly).
    if let Some(a) = &opts.author_filter {
        if !e.author.contains(a.as_str()) {
            return false;
        }
    }
    if !event_kind_allowed(&e.kind, opts) {
        return false;
    }
    // TASK-507: `--shipped` keeps only transitions into Completed — the
    // merge-to-default ship event, whatever the prior status (BUG-1636).
    // trace:TASK-507 | ai:claude
    if opts.shipped_only && !is_ship_event(&e.kind) {
        return false;
    }
    // STORY-441: archive filtering. `archived_specs` (non-empty for the
    // default non-archived view) hides those specs; `archived_only_specs`
    // (Some for `--archived`) narrows to them. trace:STORY-441 | ai:claude
    if opts.archived_specs.contains(&e.spec_id) {
        return false;
    }
    if let Some(only) = &opts.archived_only_specs {
        if !only.contains(&e.spec_id) {
            return false;
        }
    }
    // STORY-584: same shape on the defer axis. trace:STORY-584 | ai:claude
    if opts.deferred_specs.contains(&e.spec_id) {
        return false;
    }
    if let Some(only) = &opts.deferred_only_specs {
        if !only.contains(&e.spec_id) {
            return false;
        }
    }
    true
}

/// Digest mode (default): one row per recently-touched requirement, sorted
/// by last-touch time. Aimed at "what was I up to last session?" — answers
/// in a glance without decoding every individual diff.
///
/// Source of truth for "when did this actually change" is each YAML's own
/// `modified_at` field, NOT the git commit timestamp. Reason: the legacy
/// Storage façade still calls `GitBackend::save(&store)` for some paths,
/// which rewrites every YAML and produces "chore: update requirements
/// store" bulk-commits that touch dozens of files at once but don't bump
/// modified_at on any of them. Sorting by git ts would cluster every spec
/// into the most recent bulk commit's timestamp; sorting by modified_at
/// reflects real edits.
///
/// "C" column counts only commits whose subject explicitly mentions this
/// spec_id (`update X`, `add X`, `delete X`) so chore bulk-saves don't
/// inflate it.
///
/// Speed: one `git log --name-status` call + one filesystem read per
/// distinct requirement that surfaces. Sub-second on the AIDA store.
/// trace:FR-1-037 | ai:claude
fn run_digest(store_path: &Path, opts: &HistoryOpts) -> Result<()> {
    let (entries, archived_hidden, deferred_hidden) = build_digest_rows(store_path, opts)?;

    if entries.is_empty() {
        eprintln!("{}", "(no recent activity)".dimmed());
        if archived_hidden > 0 {
            eprintln!(
                "{}",
                format!(
                    "({archived_hidden} archived hidden — pass --all or --archived to see them)"
                )
                .dimmed()
            );
        }
        if deferred_hidden > 0 {
            eprintln!(
                "{}",
                format!(
                    "({deferred_hidden} deferred hidden — pass --all or --deferred to see them)"
                )
                .dimmed()
            );
        }
        return Ok(());
    }

    // Agent mode: token-efficient TOON, mirroring `aida ps` / `aida integrate`
    // so `aida history` (the default digest) gives agents flat scalars + a
    // uniform table instead of the human ID/TYPE/STATUS/WHEN column table.
    // `aida history events --json` remains the structured event-stream path.
    // trace:STORY-753 | ai:claude
    if crate::agent_output_mode() {
        println!("view: history");
        println!("count: {}", entries.len());
        let table: Vec<Vec<String>> = entries
            .iter()
            .map(|e| {
                let change = if e.had_delete {
                    "del"
                } else if e.had_add {
                    "add"
                } else {
                    "edit"
                };
                vec![
                    // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
                    e.short_id.clone(),
                    display_type_name(&e.req_type).to_string(),
                    e.status.clone(),
                    short_clock(&e.last_ts_iso),
                    change.to_string(),
                    e.title.clone(),
                ]
            })
            .collect();
        println!(
            "{}",
            crate::toon::table_raw(
                "history",
                &["id", "type", "status", "when", "change", "title"],
                &table
            )
        );
        return Ok(());
    }

    // Width-align spec_id column so the rest reads as a table.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
    let id_w = entries.iter().map(|e| e.short_id.len()).max().unwrap_or(8);
    let status_w = entries.iter().map(|e| e.status.len()).max().unwrap_or(10);
    // Time column needs to fit the widest rendered value (today's HH:MM
    // collapses to 5 chars; older "MM-DD HH:MM" is 11). Compute once.
    let time_w = entries
        .iter()
        .map(|e| short_clock(&e.last_ts_iso).len())
        .max()
        .unwrap_or(5);

    // Header: same column widths as rows. dimmed() applies after padding
    // so the color codes don't break alignment of the row data below.
    let header = format!(
        "{:<2} {:<id_w$}  {:<8}  {:<status_w$}  {:<time_w$}  {}",
        "",
        "ID",
        "TYPE",
        "STATUS",
        "WHEN",
        "TITLE",
        id_w = id_w,
        status_w = status_w,
        time_w = time_w,
    );
    println!("{}", header.dimmed());

    for e in &entries {
        // Inline marker per row: "+" for added in window, "−" for deleted,
        // "·" for edited. Keeps the C-column noise out and makes the
        // "what's new" answer immediately visible.
        let marker = if e.had_delete {
            "−".red().to_string()
        } else if e.had_add {
            "+".green().bold().to_string()
        } else {
            "·".dimmed().to_string()
        };

        let time = short_clock(&e.last_ts_iso);
        let title = shorten(&e.title, 70);

        // Pad PLAIN text first, THEN apply color — Rust's `{:<width$}`
        // counts bytes (including ANSI escape codes) so colorizing before
        // padding produces visibly misaligned columns.
        let id_padded = format!("{:<id_w$}", e.short_id, id_w = id_w);
        let type_padded = format!("{:<8}", display_type_name(&e.req_type));
        let status_padded = format!("{:<status_w$}", e.status, status_w = status_w);
        let time_padded = format!("{:<time_w$}", time, time_w = time_w);

        println!(
            "{:<2} {}  {}  {}  {}  {}",
            marker,
            id_padded.bold(),
            type_padded,
            colorize_status(&status_padded),
            time_padded,
            title.dimmed(),
        );
    }

    if archived_hidden > 0 {
        println!(
            "{}",
            format!("  ({archived_hidden} archived hidden — pass --all or --archived to see them)")
                .dimmed()
        );
    }
    if deferred_hidden > 0 {
        println!(
            "{}",
            format!("  ({deferred_hidden} deferred hidden — pass --all or --deferred to see them)")
                .dimmed()
        );
    }

    Ok(())
}

/// The digest in the selected output: `--digest`, and the status flow's
/// fallback when the history index cannot answer.
///
/// JSON is [`digest_json`], the TOON digest's fields as JSON, for both
/// `--digest --json` and the flow's JSON fallback. Before the status flow
/// the digest had no JSON (a bare `--json` printed the events feed); that
/// change is intentional and noted in the changelog.
// trace:STORY-1650 | ai:claude
pub(crate) fn run_digest_view(
    store_path: &Path,
    opts: &HistoryOpts,
    output: HistoryOutput,
) -> Result<()> {
    if output == HistoryOutput::Json {
        let doc = digest_json(store_path, opts)?;
        println!("{}", crate::cache_output::json_pretty(&doc)?);
        return Ok(());
    }
    run_digest(store_path, opts)
}

/// The digest as JSON: `view: "history"`, `count`, the hidden counts, and
/// one `history` row per requirement with the TOON digest's fields (`id`,
/// `type`, `status`, `when`, `change`, `title`).
// trace:STORY-1650 | ai:claude
pub(crate) fn digest_json(store_path: &Path, opts: &HistoryOpts) -> Result<JsonValue> {
    let (entries, archived_hidden, deferred_hidden) = build_digest_rows(store_path, opts)?;
    let rows: Vec<JsonValue> = entries
        .iter()
        .map(|e| {
            json!({
                "id": e.spec_id,
                "short_id": e.short_id,
                "type": display_type_name(&e.req_type),
                "status": e.status,
                "when": short_clock(&e.last_ts_iso),
                "change": digest_change(e.had_add, e.had_delete),
                "title": e.title,
            })
        })
        .collect();
    Ok(json!({
        "view": "history",
        "count": rows.len(),
        "archived_hidden": archived_hidden,
        "deferred_hidden": deferred_hidden,
        "history": rows,
    }))
}

/// The digest's `change` cell: `del`, `add` or `edit`.
// trace:STORY-1650 | ai:claude
fn digest_change(had_add: bool, had_delete: bool) -> &'static str {
    if had_delete {
        "del"
    } else if had_add {
        "add"
    } else {
        "edit"
    }
}

/// Builds the sorted, filtered digest rows for `run_digest` (extracted so the
/// shard-resolution fix — BUG-1596 — can be exercised directly by tests
/// without capturing stdout). Returns (rows, archived_hidden_count,
/// deferred_hidden_count).
// trace:BUG-1596 | ai:claude
fn build_digest_rows(
    store_path: &Path,
    opts: &HistoryOpts,
) -> Result<(Vec<DigestRow>, usize, usize)> {
    let mut log_args: Vec<String> = vec![
        "log".into(),
        "--name-status".into(),
        // Report a delete plus a similar add as separate D and A lines, not
        // one `R<score>` line, so the digest's add/delete markers stay
        // accurate. trace:BUG-1616 | ai:claude
        "--no-renames".into(),
        "--pretty=format:%H%x09%aI%x09%ae%x09%s".into(),
        format!("-n{}", opts.max_commits),
    ];
    // trace:SPEC-441 | ai:antigravity
    if let Some(s) = &opts.since {
        log_args.push(format!("--since={}", format_git_log_bound(s)));
    }
    if let Some(u) = &opts.until {
        log_args.push(format!("--until={}", format_git_log_bound(u)));
    }

    let log_output = run_git(store_path, &log_args)?;

    // Walk the streamed output line-by-line. Commit-metadata lines have
    // exactly three tabs (sha\tts\tauthor\tsubject); --name-status lines
    // have one (M\tpath / A\tpath / D\tpath). Blank lines separate commits.
    use std::collections::BTreeMap;
    let mut summaries: BTreeMap<String, DigestEntry> = BTreeMap::new();
    let mut current: Option<CommitInfo> = None;

    for line in log_output.lines() {
        if line.is_empty() {
            continue;
        }
        let tabs = line.bytes().filter(|b| *b == b'\t').count();
        if tabs >= 3 {
            // commit metadata
            let mut parts = line.splitn(4, '\t');
            let sha = parts.next().unwrap_or("").to_string();
            let ts = parts.next().unwrap_or("").to_string();
            let author = parts.next().unwrap_or("").to_string();
            let subject = parts.next().unwrap_or("").to_string();
            current = Some(CommitInfo {
                sha,
                ts,
                author,
                subject_spec: targeted_spec_id_from_subject(&subject),
            });
            continue;
        }

        // Otherwise treat as a name-status line. Skip non-object paths (the
        // orphan branch carries oplog.yaml and a few control files we don't
        // want surfacing here).
        let mut parts = line.split('\t');
        let status_letter = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        if !path.starts_with("objects/") || !path.ends_with(".yaml") {
            continue;
        }
        let Some(commit) = current.as_ref() else {
            continue;
        };

        let spec_id = spec_id_from_path(&path);
        let req_type = req_type_from_path(&path);

        let entry = summaries
            .entry(spec_id.clone())
            .or_insert_with(|| DigestEntry {
                spec_id: spec_id.clone(),
                req_type,
                last_git_ts: commit.ts.clone(),
                last_author_email: commit.author.clone(),
                had_add: false,
                had_delete: false,
            });
        // Track whether this YAML was added or deleted somewhere in the
        // window so we can show "+ / − / ·" markers. Status letter is the
        // one from `git log --name-status`.
        match status_letter.chars().next() {
            Some('A') => entry.had_add = true,
            Some('D') => entry.had_delete = true,
            _ => {}
        }
    }

    // Read the current state for each surfaced spec_id from the worktree.
    // YAML's `modified_at` is the canonical timestamp — git commit ts is
    // only the fallback for deleted requirements (no YAML to read).
    let mut entries: Vec<DigestRow> = summaries
        .into_values()
        .map(|e| {
            // BUG-1596: resolve the canonical object path the same way the
            // store itself does (shard derived from the id's sequence
            // number), instead of hard-coding shard 000 — an id whose
            // sequence lives in shard 001+ was read from a path that never
            // existed and fell through to `read_current`'s "(deleted)"
            // fallback even though the YAML was present under its real
            // shard. trace:BUG-1596 | ai:claude
            let objects_root = store_path.join("objects");
            let yaml_path = aida_core::object_store::object_path(&objects_root, &e.spec_id)
                .unwrap_or_else(|_| {
                    objects_root
                        .join(&e.req_type)
                        .join("000")
                        .join(format!("{}.yaml", e.spec_id))
                });
            let (status, title, modified_at, short_id) = read_current(&yaml_path, &e.spec_id);
            // Prefer the YAML's modified_at (canonical), fall back to git ts.
            let last_ts_iso = modified_at.unwrap_or_else(|| e.last_git_ts.clone());
            DigestRow {
                short_id,
                spec_id: e.spec_id,
                req_type: e.req_type,
                status,
                title,
                last_ts_iso,
                last_author: pick_author_email(&e.last_author_email),
                had_add: e.had_add,
                had_delete: e.had_delete,
            }
        })
        .collect();

    // Apply filters that depend on the resolved row.
    let id_filter = opts.id_filter.clone();
    let type_filter = opts.type_filter.clone();
    let author_filter = opts.author_filter.clone();
    entries.retain(|e| {
        if let Some(ref id) = id_filter {
            if !e.spec_id.eq_ignore_ascii_case(id) {
                return false;
            }
        }
        if let Some(ref t) = type_filter {
            // Allow either the path-prefix form ("FR") or the human form
            // ("functional"). Path prefix is the canonical hit.
            let want = t.to_uppercase();
            let path_prefix = e.req_type.to_uppercase();
            let display = display_type_name(&e.req_type).to_uppercase();
            if path_prefix != want && display != want {
                return false;
            }
        }
        if let Some(ref a) = author_filter {
            if !e.last_author.contains(a) {
                return false;
            }
        }
        // STORY-737 (delight #4): hide stateless META prompt-template rows from
        // the default digest. `e.req_type` is the path-prefix form ("META"), so
        // a case-insensitive compare catches it. trace:STORY-737 | ai:claude
        if opts.exclude_meta && e.req_type.eq_ignore_ascii_case("meta") {
            return false;
        }
        true
    });

    // STORY-441: hide archived rows in the default view; count drops so we
    // can print a "(N archived hidden — pass --all …)" hint that mirrors
    // `aida list`. With `--archived`, narrow to the archive itself.
    // trace:STORY-441 | ai:claude
    let archived_hidden = {
        let before = entries.len();
        entries.retain(|e| !opts.archived_specs.contains(&e.spec_id));
        before - entries.len()
    };
    if let Some(only) = &opts.archived_only_specs {
        entries.retain(|e| only.contains(&e.spec_id));
    }

    // STORY-584: same shape on the defer axis. trace:STORY-584 | ai:claude
    let deferred_hidden = {
        let before = entries.len();
        entries.retain(|e| !opts.deferred_specs.contains(&e.spec_id));
        before - entries.len()
    };
    if let Some(only) = &opts.deferred_only_specs {
        entries.retain(|e| only.contains(&e.spec_id));
    }

    // Sort newest-first by instant (not by string: the timestamps mix YAML
    // `...Z` with git `%aI` offsets). trace:BUG-1945 | ai:claude
    sort_digest_rows(&mut entries);
    entries.truncate(opts.limit);
    let ids = entries.iter_mut().map(|e| (&*e.spec_id, &mut e.short_id));
    relabel(store_path, ids);

    Ok((entries, archived_hidden, deferred_hidden))
}

/// Orders digest rows newest-first by the UTC instant of `last_ts_iso`.
///
/// A live spec's timestamp comes from YAML `modified_at` (`...Z`); a deleted
/// spec's comes from git `%aI`, which prints UTC as `+00:00` or `Z` depending
/// on the git version, or a local offset. Comparing those strings orders
/// equal instants by format and non-UTC offsets wrongly, so parse first.
/// Ties break by spec id ascending, so the order never depends on which
/// string form produced the instant. Unparseable timestamps sort after every
/// parseable one (newest string first among themselves, then spec id). The
/// rendered string is left untouched.
// trace:BUG-1945 | ai:claude
fn sort_digest_rows(entries: &mut [DigestRow]) {
    entries.sort_by(|a, b| {
        let ta = chrono::DateTime::parse_from_rfc3339(&a.last_ts_iso).ok();
        let tb = chrono::DateTime::parse_from_rfc3339(&b.last_ts_iso).ok();
        let by_time = match (ta, tb) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.last_ts_iso.cmp(&a.last_ts_iso),
        };
        by_time.then_with(|| a.spec_id.cmp(&b.spec_id))
    });
}

/// In-flight commit metadata while parsing `git log --name-status`.
#[derive(Debug)]
struct CommitInfo {
    #[allow(dead_code)] // kept for symmetry / future per-row "last sha" column
    sha: String,
    ts: String,
    author: String,
    /// SPEC-ID explicitly named in the commit subject (e.g. "update FR-1-037").
    /// Currently unused after the C-column simplification but kept for a
    /// future "targeted edits only" filter — the parsing is essentially
    /// free and removing/restoring it churns the format string.
    #[allow(dead_code)]
    subject_spec: Option<String>,
}

#[derive(Debug)]
struct DigestEntry {
    spec_id: String,
    req_type: String,
    /// Newest git commit ts that touched this YAML (chore commits included).
    /// Used only as a fallback when the YAML's `modified_at` can't be read
    /// (e.g. the file was deleted).
    last_git_ts: String,
    last_author_email: String,
    had_add: bool,
    had_delete: bool,
}

#[derive(Debug)]
struct DigestRow {
    short_id: String,
    spec_id: String,
    req_type: String,
    status: String,
    title: String,
    last_ts_iso: String,
    last_author: String,
    had_add: bool,
    had_delete: bool,
}

// trace:BUG-3045 | ai:codex
pub(crate) fn relabel<'a>(store: &Path, rows: impl IntoIterator<Item = (&'a str, &'a mut String)>) {
    let mut rows = rows.into_iter().peekable();
    if rows.peek().is_none() || aida_core::node_alias::canonical_ids() {
        return;
    }
    #[cfg(test)]
    COLLISION_SCANS.with(|n| n.set(n.get() + 1));
    let Ok(collisions) = aida_core::CachedGitBackend::snapshot_id_collisions(store) else {
        for (id, short_id) in rows {
            *short_id = aida_core::node_alias::display_spec_id(id);
        }
        return;
    };
    let moved = aida_core::id_collisions::relabel_to_native(&collisions);
    let candidates = collisions.iter().flat_map(|c| &c.candidates);
    let ids: std::collections::HashSet<_> = candidates
        .filter(|c| moved.contains(&c.uuid))
        .filter_map(|c| c.spec_id.as_deref())
        .collect();
    // trace:BUG-3048 | ai:codex
    // The snapshot can miss a new object or a deleted holder still in this answer.
    let mut rows: Vec<_> = rows.collect();
    for (id, short_id) in &mut rows {
        if ids.contains(*id) {
            **short_id = aida_core::node_alias::display_spec_id(id);
        }
    }
    // A native label can itself be another spec's agreed label.
    loop {
        let mut owners = std::collections::HashMap::new();
        for (id, short_id) in &rows {
            let owner = owners.entry(short_id.to_string()).or_insert(Some(*id));
            if *owner != Some(*id) {
                *owner = None;
            }
        }
        let mut changed = false;
        for (id, short_id) in &mut rows {
            if owners[short_id.as_str()].is_some() {
                continue;
            }
            let native = aida_core::node_alias::display_spec_id(id);
            if **short_id != native {
                **short_id = native;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Returns (status, title, modified_at, short_id). `modified_at` is None for
/// deleted requirements or when the field is missing — the caller then
/// falls back to the git commit timestamp.
// trace:BUG-3045 | ai:codex
type Current = (String, String, Option<String>, String);
pub(crate) fn read_current(yaml_path: &Path, spec_id: &str) -> Current {
    use aida_core::node_alias::{canonical_ids, display_spec_id};
    #[cfg(test)]
    CURRENT_READS.with(|n| n.set(n.get() + 1));
    let fallback = || display_spec_id(spec_id);
    let Ok(text) = std::fs::read_to_string(yaml_path) else {
        return ("(deleted)".to_string(), String::new(), None, fallback());
    };
    let v: Value = match serde_yaml::from_str(&text) {
        Ok(v) => v,
        Err(_) => return ("(parse-error)".to_string(), String::new(), None, fallback()),
    };
    let status = effective(&v, "status", "custom_status").unwrap_or_default();
    let title = yaml_string(&v, "title").unwrap_or_default();
    let modified_at = yaml_string(&v, "modified_at");
    let short_id = yaml_string(&v, "agreed_id")
        .as_deref()
        .filter(|id| !id.trim().is_empty() && !canonical_ids())
        .map_or_else(fallback, display_spec_id);
    (status, title, modified_at, short_id)
}

/// Extract the SPEC-ID a commit's subject line explicitly targets, if any.
/// Subjects emitted by GitBackend look like "update FR-1-037" / "add
/// FR-1-037 — title" / "delete FR-1-037". The bulk-save path emits
/// "chore: update requirements store" — None for those, so they don't
/// inflate the per-spec commit count.
/// trace:FR-1-037 | ai:claude
fn targeted_spec_id_from_subject(subject: &str) -> Option<String> {
    let s = subject.trim();
    for prefix in ["update ", "add ", "delete "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            // Take the first whitespace- or em-dash-separated token.
            let token: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '—')
                .collect();
            // trace:TASK-b6b1278890774ef993d2ebc327862470-007 | ai:claude
            if crate::looks_like_spec_id(&token) {
                return Some(token);
            }
        }
    }
    None
}

fn pick_author_email(email: &str) -> String {
    email.split('@').next().unwrap_or(email).to_string()
}

/// HH:MM if today (in the user's local tz), else "MM-DD HH:MM". Always
/// converts the input ISO timestamp from UTC (or whatever offset it
/// carries) into the user's local time first — YAML modified_at fields
/// are stored as UTC (`Z` suffix), so showing the raw HH:MM made
/// timestamps look up to 12 hours in the future on west-of-UTC
/// machines.
/// trace:FR-1-037 | ai:claude
fn short_clock(iso: &str) -> String {
    use chrono::{DateTime, FixedOffset, Local};
    let Ok(dt_offset) = iso.parse::<DateTime<FixedOffset>>() else {
        return iso.to_string();
    };
    let dt_local = dt_offset.with_timezone(&Local);
    let today = Local::now().date_naive();
    if dt_local.date_naive() == today {
        dt_local.format("%H:%M").to_string()
    } else {
        dt_local.format("%m-%d %H:%M").to_string()
    }
}

fn display_type_name(s: &str) -> String {
    // Path prefixes are uppercase "FR", "EPIC", "TASK", "BUG", "STORY",
    // etc. Map to short display tokens that fit an 8-char column.
    match s {
        "FR" => "Func".into(),
        "NFR" => "NonFn".into(),
        "BUG" => "Bug".into(),
        "EPIC" => "Epic".into(),
        "STORY" => "Story".into(),
        "TASK" => "Task".into(),
        "SPIKE" => "Spike".into(),
        "SPRINT" => "Sprint".into(),
        "FOLDER" => "Folder".into(),
        "META" => "Meta".into(),
        "UR" => "User".into(),
        "SR" => "System".into(),
        "CR" => "ChgReq".into(),
        other => other.to_string(),
    }
}

/// Colourise an already-padded status cell for the `aida history` table.
/// TASK-269 unified the per-command palettes — this delegates to the shared
/// `status_display` module. `status` arrives column-padded; `paint_status`
/// normalises the trailing spaces away when picking the colour. No glyph is
/// added here: a 2-char glyph prefix would break the fixed-width column.
/// trace:TASK-269 | ai:claude
fn colorize_status(status: &str) -> String {
    crate::status_display::paint_status(status, status).to_string()
}

// trace:STORY-1478 | ai:claude — the timeline collector reuses this walk.
// trace:TASK-1737 | ai:antigravity
pub(crate) fn parse_log_line(line: &str) -> Option<CommitMeta> {
    // The trailer block is the last field, so a tab inside a trailer value
    // stays in that field.
    let mut parts = line.splitn(4, '\t');
    let sha = parts.next()?.to_string();
    let iso_timestamp = parts.next()?.to_string();
    let git_author = parts.next()?.to_string();
    let authority = parts.next().and_then(parse_authority_trailers);
    Some(CommitMeta {
        sha,
        iso_timestamp,
        git_author,
        authority,
    })
}

/// Parse `Aida-Authority`, `Aida-Seat`, and `Aida-Grant` trailers from a raw
/// trailer block (separated by `\x1f` from `%(trailers:only,separator=%x1f)`
/// or by newlines). Tolerates empty input, missing trailers, malformed lines,
/// and unknown trailer keys (`TASK-1737` condition 2).
// trace:TASK-1737 | ai:antigravity
pub(crate) fn parse_authority_trailers(raw: &str) -> Option<EventAuthority> {
    let mut authority_kind: Option<String> = None;
    let mut seat: Option<String> = None;
    let mut grant: Option<String> = None;

    for entry in raw.split(|c| c == '\x1f' || c == '\n') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((key, value)) = entry.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if key.eq_ignore_ascii_case("Aida-Authority") {
            authority_kind = Some(value.to_string());
        } else if key.eq_ignore_ascii_case("Aida-Seat") {
            seat = Some(value.to_string());
        } else if key.eq_ignore_ascii_case("Aida-Grant") {
            grant = Some(value.chars().take(8).collect());
        }
    }

    let kind = authority_kind?;
    Some(EventAuthority { kind, seat, grant })
}

// trace:STORY-1478 | ai:claude
pub(crate) fn run_git(cwd: &Path, args: &[String]) -> Result<String> {
    // `cwd` is often the store. trace:BUG-1929 | ai:claude
    let mut cmd = aida_core::git_ops::host_git_command(cwd);
    cmd.args(args);
    let out = crate::forge_lookup::deadline_output(cmd, std::process::Command::output)
        .with_context(|| format!("failed to run git in {}", cwd.display()))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

// trace:STORY-1478 | ai:claude
pub(crate) fn git_show_blob(cwd: &Path, rev: &str, path: &str) -> Result<String> {
    run_git(cwd, &["show".into(), format!("{}:{}", rev, path)])
}

/// Decode one (commit, path) tuple into zero or more events and append
/// them to `out`. `status` is the git `--name-status` letter (A/M/D/...).
pub(crate) fn decode_into_events(
    commit: &CommitMeta,
    status: &str,
    path: &str,
    before: Option<&str>,
    after: Option<&str>,
    out: &mut Vec<Event>,
) {
    let req_type = req_type_from_path(path);

    let after_yaml = after.and_then(|s| serde_yaml::from_str::<Value>(s).ok());
    let before_yaml = before.and_then(|s| serde_yaml::from_str::<Value>(s).ok());

    let spec_id = after_yaml
        .as_ref()
        .or(before_yaml.as_ref())
        .and_then(|v| v.get("spec_id").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| spec_id_from_path(path));

    let author = pick_author(&before_yaml, &after_yaml, commit);
    let mk = |kind: EventKind| Event {
        short_id: spec_id.clone(),
        sha: commit.sha.clone(),
        timestamp: human_timestamp(&commit.iso_timestamp),
        author: author.clone(),
        spec_id: spec_id.clone(),
        req_type: req_type.clone(),
        kind,
    };

    match status.chars().next() {
        Some('A') => {
            if let Some(v) = &after_yaml {
                out.push(mk(EventKind::Added {
                    title: yaml_string(v, "title").unwrap_or_default(),
                    req_type: yaml_string(v, "req_type")
                        .or_else(|| yaml_string(v, "type"))
                        .unwrap_or_else(|| req_type.clone()),
                    priority: effective(v, "priority", "custom_priority").unwrap_or_default(),
                    // trace:STORY-1650 | ai:claude
                    status: effective(v, "status", "custom_status").unwrap_or_default(),
                }));
            }
        }
        Some('D') => {
            if let Some(v) = &before_yaml {
                out.push(mk(EventKind::Deleted {
                    title: yaml_string(v, "title").unwrap_or_default(),
                }));
            }
        }
        _ => {
            // Modified — diff before vs after.
            if let (Some(a), Some(b)) = (&before_yaml, &after_yaml) {
                diff_modified_with_authority(a, b, commit.authority.as_ref(), &mk, out);
            }
        }
    }
}

/// Compare scalar fields and emit a tagged event for each that changed.
/// Uses the `mk` closure so every emitted event inherits the commit
/// metadata without us re-cloning it inline.
#[cfg(test)]
fn diff_modified(
    before: &Value,
    after: &Value,
    mk: &dyn Fn(EventKind) -> Event,
    out: &mut Vec<Event>,
) {
    diff_modified_with_authority(before, after, None, mk, out);
}

fn diff_modified_with_authority(
    before: &Value,
    after: &Value,
    authority: Option<&EventAuthority>,
    mk: &dyn Fn(EventKind) -> Event,
    out: &mut Vec<Event>,
) {
    // Status — read effective (custom_status overrides) so we report the
    // user-visible value, not the underlying enum that might lag behind.
    let s_before = effective(before, "status", "custom_status");
    let s_after = effective(after, "status", "custom_status");
    if s_before != s_after {
        // The trailers describe the whole commit, so only the gated advance
        // that set them carries the authority — not an ungated flip in the
        // same batch commit.
        // trace:TASK-1737 | ai:claude
        let gated = matches!(
            (yaml_status(before), yaml_status(after)),
            (Some(from), Some(to))
                if aida_core::lifecycle::status_advance_records_authority_trailers(&from, &to)
        );
        out.push(mk(EventKind::StatusChange {
            from: s_before.clone().unwrap_or_else(|| "—".into()),
            to: s_after.clone().unwrap_or_else(|| "—".into()),
            authority: authority.filter(|_| gated).cloned(),
        }));
    }

    let p_before = effective(before, "priority", "custom_priority");
    let p_after = effective(after, "priority", "custom_priority");
    if p_before != p_after {
        out.push(mk(EventKind::PriorityChange {
            from: p_before.unwrap_or_else(|| "—".into()),
            to: p_after.unwrap_or_else(|| "—".into()),
        }));
    }

    let t_before = yaml_string(before, "title");
    let t_after = yaml_string(after, "title");
    if t_before != t_after {
        out.push(mk(EventKind::TitleChange {
            from: t_before.unwrap_or_default(),
            to: t_after.unwrap_or_default(),
        }));
    }

    if yaml_string(before, "description") != yaml_string(after, "description") {
        out.push(mk(EventKind::DescriptionEdited));
    }

    if yaml_string(before, "owner") != yaml_string(after, "owner") {
        out.push(mk(EventKind::OwnerChange {
            from: yaml_string(before, "owner").unwrap_or_default(),
            to: yaml_string(after, "owner").unwrap_or_default(),
        }));
    }
    if yaml_string(before, "feature") != yaml_string(after, "feature") {
        out.push(mk(EventKind::FeatureChange {
            from: yaml_string(before, "feature").unwrap_or_default(),
            to: yaml_string(after, "feature").unwrap_or_default(),
        }));
    }

    let rt_before = yaml_string(before, "req_type").or_else(|| yaml_string(before, "type"));
    let rt_after = yaml_string(after, "req_type").or_else(|| yaml_string(after, "type"));
    if rt_before != rt_after {
        out.push(mk(EventKind::TypeChange {
            from: rt_before.unwrap_or_default(),
            to: rt_after.unwrap_or_default(),
        }));
    }

    // Tags — set diff so {a,b} → {b,c} reports +c, -a.
    let tags_before = yaml_string_set(before, "tags");
    let tags_after = yaml_string_set(after, "tags");
    if tags_before != tags_after {
        let added: Vec<String> = tags_after.difference(&tags_before).cloned().collect();
        let removed: Vec<String> = tags_before.difference(&tags_after).cloned().collect();
        out.push(mk(EventKind::TagsChange { added, removed }));
    }

    // Comments — count delta on the array. If the array grew, the new
    // tail entry's `author` field is surfaced.
    let cb = yaml_array_len(before, "comments");
    let ca = yaml_array_len(after, "comments");
    if ca > cb {
        let last_author = after
            .get("comments")
            .and_then(Value::as_sequence)
            .and_then(|s| s.last())
            .and_then(|v| v.get("author"))
            .and_then(Value::as_str)
            .map(String::from);
        out.push(mk(EventKind::CommentsAdded {
            count: ca - cb,
            author: last_author,
        }));
    }

    // BUG-1631: a multiset diff on (rel_type, target) so the event names
    // the edges that changed, not just how many. Every entry counts, a
    // duplicate once per copy and an unreadable one as `unknown`, so
    // [X, X] → [X, Y] is +Y and -X, and the totals always match the
    // entries that really changed.
    let edges_before = yaml_edge_counts(before);
    let edges_after = yaml_edge_counts(after);
    let mut edges: Vec<RelEdge> = Vec::new();
    for ((rel_type, target_id), n_after) in &edges_after {
        let n_before = edges_before
            .get(&(rel_type.clone(), target_id.clone()))
            .copied()
            .unwrap_or(0);
        for _ in n_before..*n_after {
            edges.push(RelEdge {
                added: true,
                rel_type: rel_type.clone(),
                target_id: target_id.clone(),
                target: None,
            });
        }
    }
    for ((rel_type, target_id), n_before) in &edges_before {
        let n_after = edges_after
            .get(&(rel_type.clone(), target_id.clone()))
            .copied()
            .unwrap_or(0);
        for _ in n_after..*n_before {
            edges.push(RelEdge {
                added: false,
                rel_type: rel_type.clone(),
                target_id: target_id.clone(),
                target: None,
            });
        }
    }
    if !edges.is_empty() {
        let added = edges.iter().filter(|e| e.added).count();
        let removed = edges.len() - added;
        out.push(mk(EventKind::RelationshipsChange {
            added,
            removed,
            edges,
        }));
    }
}

/// How many times each `(rel_type, target_id)` pair appears in a spec's
/// `relationships` array. Every entry counts: an unreadable `rel_type` keys
/// as `unknown`, a missing `target_id` as `?`.
// trace:BUG-1631 | ai:claude
fn yaml_edge_counts(v: &Value) -> std::collections::BTreeMap<(String, String), usize> {
    let mut counts = std::collections::BTreeMap::new();
    let Some(seq) = v.get("relationships").and_then(Value::as_sequence) else {
        return counts;
    };
    for key in seq.iter().map(|rel| {
        let rel_type = rel
            .get("rel_type")
            .map(rel_type_key)
            .unwrap_or_else(|| UNKNOWN_REL.to_string());
        let target = rel
            .get("target_id")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        (rel_type, target)
    }) {
        *counts.entry(key).or_insert(0) += 1;
    }
    counts
}

/// Label for an edge whose `rel_type` cannot be read at all.
// trace:BUG-1631 | ai:claude
const UNKNOWN_REL: &str = "unknown";

/// One canonical key per relationship type, whatever its stored form:
/// a bare string (`Parent`, or a custom `implemented-by`), the legacy
/// tagged `!Custom name`, or the current mapping `{custom: name}`. Parsed
/// through `RelationshipType`'s own deserializer, so a store-wide rewrite
/// from one form to another yields the same key and no false edge events.
/// Standard types key as their stored variant name (`Parent`), custom ones
/// as their name.
// trace:BUG-1631 | ai:claude
fn rel_type_key(v: &Value) -> String {
    use aida_core::models::RelationshipType;
    match serde_yaml::from_value::<RelationshipType>(v.clone()) {
        Ok(RelationshipType::Custom(name)) => name,
        Ok(rt) => serde_json::to_value(&rt)
            .ok()
            .and_then(|j| j.as_str().map(str::to_string))
            .unwrap_or_else(|| rt.to_string()),
        Err(_) => UNKNOWN_REL.to_string(),
    }
}

fn pick_author(before: &Option<Value>, after: &Option<Value>, commit: &CommitMeta) -> String {
    // Prefer the YAML's last_modified_by if the field exists and is set.
    // Falls back to the git committer's local-part.
    let from_yaml = after
        .as_ref()
        .or(before.as_ref())
        .and_then(|v| yaml_string(v, "last_modified_by"));
    if let Some(name) = from_yaml {
        if !name.is_empty() {
            return name;
        }
    }
    commit
        .git_author
        .split('@')
        .next()
        .unwrap_or(&commit.git_author)
        .to_string()
}

/// "objects/FR/000/FR-1-011.yaml" → "FR-1-011"
fn spec_id_from_path(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("?")
        .to_string()
}

/// "objects/FR/000/FR-1-011.yaml" → "FR"
fn req_type_from_path(path: &str) -> String {
    path.strip_prefix("objects/")
        .and_then(|s| s.split('/').next())
        .unwrap_or("?")
        .to_string()
}

fn yaml_string(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(String::from)
}

/// The underlying lifecycle enum of a spec snapshot's `status` field.
fn yaml_status(v: &Value) -> Option<aida_core::models::RequirementStatus> {
    serde_yaml::from_value(v.get("status")?.clone()).ok()
}

/// Read `key` first; if absent or empty, fall back to `custom_key`. This
/// mirrors `effective_status()` / `effective_priority()` semantics on the
/// model side.
// trace:TASK-1953 | ai:claude — doc moved back above its own fn.
fn effective(v: &Value, key: &str, custom_key: &str) -> Option<String> {
    if let Some(custom) = yaml_string(v, custom_key) {
        if !custom.is_empty() {
            return Some(custom);
        }
    }
    yaml_string(v, key)
}

fn yaml_string_set(v: &Value, key: &str) -> BTreeSet<String> {
    v.get(key)
        .and_then(Value::as_sequence)
        .map(|seq| {
            seq.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn yaml_array_len(v: &Value, key: &str) -> usize {
    v.get(key)
        .and_then(Value::as_sequence)
        .map(|s| s.len())
        .unwrap_or(0)
}

/// "YYYY-MM-DD HH:MM" in the user's LOCAL timezone. Full RFC3339 is too
/// noisy for a feed view, but date+time without timezone is enough to
/// scan. Always converts to local — input ISO strings are usually UTC
/// (`Z` suffix on YAML modified_at) and showing them raw made timestamps
/// look up to 12 hours in the future on west-of-UTC machines.
/// trace:FR-1-037 | ai:claude
pub(crate) fn human_timestamp(iso: &str) -> String {
    use chrono::{DateTime, FixedOffset, Local};
    let Ok(dt_offset) = iso.parse::<DateTime<FixedOffset>>() else {
        return iso.to_string();
    };
    dt_offset
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// Human block rendering of the events feed. Events are grouped under a
/// `commit <sha>` header. In a multi-spec feed (`multi_spec`) the header
/// also names the spec and a new block starts for each spec a commit
/// touched, so every event reads with its spec ID (BUG-1631). The
/// single-spec view keeps the ID implicit.
// trace:BUG-1631 | ai:claude
pub(crate) fn render_events_human(events: &[Event], multi_spec: bool) -> String {
    let mut out = String::new();
    let mut last: Option<(&str, &str)> = None;
    for e in events {
        let key = (
            e.sha.as_str(),
            if multi_spec { e.spec_id.as_str() } else { "" },
        );
        if last != Some(key) {
            if last.is_some() {
                out.push('\n');
            }
            let meta = format!("({}, by {})", e.timestamp, e.author).dimmed();
            let sha = &e.sha[..e.sha.len().min(8)];
            if multi_spec {
                out.push_str(&format!(
                    "{} {}  {}  {}\n",
                    "commit".yellow(),
                    sha.yellow(),
                    e.short_id.bold(),
                    meta
                ));
            } else {
                out.push_str(&format!(
                    "{} {}  {}\n",
                    "commit".yellow(),
                    sha.yellow(),
                    meta
                ));
            }
            last = Some(key);
        }
        out.push_str(&format!("  {}\n", format_event_body(e)));
    }
    out
}

/// TOON rendering of the events feed for agent callers: one row per
/// event, each with its spec ID.
// trace:BUG-1631 | ai:claude
pub(crate) fn render_events_toon(events: &[Event]) -> String {
    let rows: Vec<Vec<String>> = events
        .iter()
        .map(|e| {
            let r = event_record(e);
            vec![
                r.sha.chars().take(8).collect(),
                r.timestamp,
                r.author,
                r.short_id,
                r.kind,
                r.summary,
            ]
        })
        .collect();
    format!(
        "view: history-events\ncount: {}\n{}",
        rows.len(),
        crate::toon::table_raw(
            "events",
            &["sha", "when", "author", "id", "kind", "summary"],
            &rows
        )
    )
}

/// JSON projection of the events feed, the same shape the MCP history
/// tool returns.
// trace:BUG-1631 | ai:claude
pub(crate) fn events_json(
    events: &[Event],
    window_exhausted: bool,
    source: &HistorySource,
) -> JsonValue {
    let records: Vec<HistoryEventRecord> = events.iter().map(event_record).collect();
    records_json(&records, window_exhausted, source)
}

/// The history JSON document for already-built records; shared by the CLI
/// (`--json`) and the MCP history tool so the two cannot drift.
// trace:BUG-1631 | ai:claude
pub fn records_json(
    records: &[HistoryEventRecord],
    window_exhausted: bool,
    source: &HistorySource,
) -> JsonValue {
    json!({
        "count": records.len(),
        "events": records,
        "window_exhausted": window_exhausted,
        "source": source.as_str(),
        "index_tip": source.index_tip(),
    })
}

fn format_oneline(e: &Event) -> String {
    let head = format!(
        "{} {} {}",
        e.timestamp.dimmed(),
        e.author.cyan(),
        e.short_id.bold()
    );
    format!("{}  {}", head, format_event_body(e))
}

pub(crate) fn event_record(e: &Event) -> HistoryEventRecord {
    let (kind, summary, detail) = event_kind_record(&e.kind, &e.spec_id);
    let (from, to) = kind_from_to(&e.kind);
    let authority = match &e.kind {
        EventKind::StatusChange { authority, .. } => authority.clone(),
        _ => None,
    };
    HistoryEventRecord {
        sha: e.sha.clone(),
        timestamp: e.timestamp.clone(),
        author: e.author.clone(),
        spec_id: e.spec_id.clone(),
        req_type: e.req_type.clone(),
        kind,
        summary,
        detail,
        id: e.spec_id.clone(),
        short_id: e.short_id.clone(),
        ts: e.timestamp.clone(),
        from,
        to,
        authority,
    }
}

/// The old and new value of a field transition, for the per-event row's
/// `from`/`to`; `(None, None)` for events that are not a transition.
// trace:BUG-1635 | ai:claude
fn kind_from_to(kind: &EventKind) -> (Option<String>, Option<String>) {
    match kind {
        EventKind::StatusChange { from, to, .. }
        | EventKind::PriorityChange { from, to }
        | EventKind::TitleChange { from, to }
        | EventKind::OwnerChange { from, to }
        | EventKind::FeatureChange { from, to }
        | EventKind::TypeChange { from, to } => (Some(from.clone()), Some(to.clone())),
        _ => (None, None),
    }
}

fn event_kind_record(kind: &EventKind, spec_id: &str) -> (String, String, JsonValue) {
    match kind {
        EventKind::Added {
            title,
            req_type,
            priority,
            ..
        } => (
            "added".to_string(),
            format!("added ({req_type}, {priority}) {}", shorten(title, 80)),
            json!({
                "title": title,
                "req_type": req_type,
                "priority": priority,
            }),
        ),
        EventKind::Deleted { title } => (
            "deleted".to_string(),
            format!("deleted {}", shorten(title, 80)),
            json!({ "title": title }),
        ),
        EventKind::StatusChange {
            from,
            to,
            authority,
        } => {
            let summary = match authority {
                Some(auth) => format!("status: {from} -> {to} ({})", auth.display_clause()),
                None => format!("status: {from} -> {to}"),
            };
            let detail = match authority {
                Some(auth) => json!({ "from": from, "to": to, "authority": auth }),
                None => json!({ "from": from, "to": to }),
            };
            ("status_change".to_string(), summary, detail)
        }
        EventKind::PriorityChange { from, to } => (
            "priority_change".to_string(),
            format!("priority: {from} -> {to}"),
            json!({ "from": from, "to": to }),
        ),
        EventKind::TitleChange { from, to } => (
            "title_change".to_string(),
            format!("title: {} -> {}", shorten(from, 40), shorten(to, 40)),
            json!({ "from": from, "to": to }),
        ),
        EventKind::DescriptionEdited => (
            "description_edited".to_string(),
            "description edited".to_string(),
            json!({}),
        ),
        EventKind::OwnerChange { from, to } => (
            "owner_change".to_string(),
            format!("owner: {} -> {}", maybe_dash(from), maybe_dash(to)),
            json!({ "from": from, "to": to }),
        ),
        EventKind::FeatureChange { from, to } => (
            "feature_change".to_string(),
            format!("feature: {} -> {}", maybe_dash(from), maybe_dash(to)),
            json!({ "from": from, "to": to }),
        ),
        EventKind::TypeChange { from, to } => (
            "type_change".to_string(),
            format!("type: {from} -> {to}"),
            json!({ "from": from, "to": to }),
        ),
        EventKind::TagsChange { added, removed } => {
            let mut parts: Vec<String> = added.iter().map(|t| format!("+{t}")).collect();
            parts.extend(removed.iter().map(|t| format!("-{t}")));
            (
                "tags_change".to_string(),
                format!("tags: {}", parts.join(" ")),
                json!({ "added": added, "removed": removed }),
            )
        }
        EventKind::CommentsAdded { count, author } => {
            let noun = if *count == 1 {
                "comment added"
            } else {
                "comments added"
            };
            let summary = match author {
                Some(a) => format!("{noun} {count} by {a}"),
                None => format!("{noun} {count}"),
            };
            (
                "comments_added".to_string(),
                summary,
                json!({ "count": count, "author": author }),
            )
        }
        // trace:BUG-1631 | ai:claude
        EventKind::RelationshipsChange {
            added,
            removed,
            edges,
        } => {
            let summary = if edges.is_empty() {
                format!("relationships: +{added} added, -{removed} removed")
            } else {
                let mut parts: Vec<String> = edges
                    .iter()
                    .map(|edge| {
                        let sign = if edge.added { '+' } else { '-' };
                        format!("{sign}{}", edge.describe(spec_id))
                    })
                    .collect();
                let (more_added, more_removed) = unnamed_edge_counts(*added, *removed, edges);
                if more_added > 0 {
                    parts.push(format!("+{more_added} more"));
                }
                if more_removed > 0 {
                    parts.push(format!("-{more_removed} more"));
                }
                format!("relationships: {}", parts.join(", "))
            };
            let edge_detail: Vec<JsonValue> = edges
                .iter()
                .map(|edge| {
                    json!({
                        "op": if edge.added { "added" } else { "removed" },
                        "from": spec_id,
                        "rel_type": edge.rel_type,
                        "label": rel_label(&edge.rel_type),
                        "to": edge.target,
                        "target_id": edge.target_id,
                    })
                })
                .collect();
            (
                "relationships_change".to_string(),
                summary,
                json!({ "added": added, "removed": removed, "edges": edge_detail }),
            )
        }
    }
}

fn format_event_body(e: &Event) -> String {
    match &e.kind {
        EventKind::Added {
            title,
            req_type,
            priority,
            ..
        } => format!(
            "{} ({}, {}) {}",
            "added".green(),
            req_type,
            priority,
            shorten(title, 80).dimmed()
        ),
        EventKind::Deleted { title } => {
            format!("{} {}", "deleted".red(), shorten(title, 80).dimmed())
        }
        EventKind::StatusChange {
            from,
            to,
            authority,
        } => match authority {
            Some(auth) => format!(
                "{}: {} → {} {}",
                "status".bold(),
                from.yellow(),
                to.green(),
                format!("({})", auth.display_clause()).dimmed()
            ),
            None => format!("{}: {} → {}", "status".bold(), from.yellow(), to.green()),
        },
        EventKind::PriorityChange { from, to } => {
            format!("{}: {} → {}", "priority".bold(), from, to)
        }
        EventKind::TitleChange { from, to } => format!(
            "{}: {} → {}",
            "title".bold(),
            shorten(from, 40).dimmed(),
            shorten(to, 40)
        ),
        EventKind::DescriptionEdited => format!("{}", "description edited".bold()),
        EventKind::OwnerChange { from, to } => {
            format!(
                "{}: {} → {}",
                "owner".bold(),
                maybe_dash(from),
                maybe_dash(to)
            )
        }
        EventKind::FeatureChange { from, to } => format!(
            "{}: {} → {}",
            "feature".bold(),
            maybe_dash(from),
            maybe_dash(to)
        ),
        EventKind::TypeChange { from, to } => {
            format!("{}: {} → {}", "type".bold(), from, to)
        }
        EventKind::TagsChange { added, removed } => {
            let mut parts: Vec<String> = Vec::new();
            for t in added {
                parts.push(format!("+{}", t).green().to_string());
            }
            for t in removed {
                parts.push(format!("-{}", t).red().to_string());
            }
            format!("{}: {}", "tags".bold(), parts.join(" "))
        }
        EventKind::CommentsAdded { count, author } => {
            let by = match author {
                Some(a) => format!(" by {}", a.cyan()),
                None => String::new(),
            };
            if *count == 1 {
                format!("{}{}", "comment added".bold(), by)
            } else {
                format!("{} {}{}", "comments added".bold(), count, by)
            }
        }
        // BUG-1631: name each changed edge when it is known.
        // trace:BUG-1631 | ai:claude
        EventKind::RelationshipsChange {
            edges,
            added,
            removed,
        } if !edges.is_empty() => {
            let mut parts: Vec<String> = edges
                .iter()
                .map(|edge| {
                    let text = edge.describe(&e.spec_id);
                    if edge.added {
                        format!("+{text}").green().to_string()
                    } else {
                        format!("-{text}").red().to_string()
                    }
                })
                .collect();
            let (more_added, more_removed) = unnamed_edge_counts(*added, *removed, edges);
            if more_added > 0 {
                parts.push(format!("+{more_added} more").green().to_string());
            }
            if more_removed > 0 {
                parts.push(format!("-{more_removed} more").red().to_string());
            }
            format!("{}: {}", "relationships".bold(), parts.join(", "))
        }
        EventKind::RelationshipsChange { added, removed, .. } => {
            let mut parts = Vec::new();
            if *added > 0 {
                parts.push(format!("+{} added", added).green().to_string());
            }
            if *removed > 0 {
                parts.push(format!("-{} removed", removed).red().to_string());
            }
            format!("{}: {}", "relationships".bold(), parts.join(", "))
        }
    }
}

/// Changed edges counted in `added`/`removed` but not named in `edges`.
// trace:BUG-1631 | ai:claude
fn unnamed_edge_counts(added: usize, removed: usize, edges: &[RelEdge]) -> (usize, usize) {
    let named_added = edges.iter().filter(|e| e.added).count();
    let named_removed = edges.len() - named_added;
    (
        added.saturating_sub(named_added),
        removed.saturating_sub(named_removed),
    )
}

fn maybe_dash(s: &str) -> String {
    if s.is_empty() {
        "—".into()
    } else {
        s.to_string()
    }
}

// Char-boundary-safe truncation: titles carry emoji/unicode, so slicing by raw
// byte index panics mid-codepoint (BUG-424). Truncate by chars. trace:BUG-424
pub(crate) fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
#[path = "tests/history_tests_inline_tests.rs"]
mod tests;

/// Project activity — what's been touched and how it stands now.
/// Default mode (no SPEC-ID) is the status flow: one line per status
/// change, newest first, each with its time, SPEC-ID, old → new status
/// and title (a spec filed in the window shows as `(new) → <status>`).
/// It reads the history index; when the index can't answer, you get the
/// per-spec digest instead, with a one-line note naming the cause and
/// the fix. `--digest` asks for that digest directly: one row per
/// requirement sorted by last-touch time, which was the default before
/// the status flow. Pass a SPEC-ID (`aida history <SPEC-ID>`, short for `--id <SPEC-ID>`) to
/// switch to that one spec's status-progression view instead — its
/// status transitions in chronological order, each with a timestamp
/// and old→new status, in human, TOON and JSON output alike. Add
/// `--full` (or the `events` subcommand) for the complete edit/comment
/// trail, not just status changes. Per-event flags (`--status-changes`,
/// `--comments`, `--oneline`, `--shipped`) switch a multi-spec query to
/// the events feed. `--to`/`--from <STATUS>` select status transitions
/// by target and source status, and `--opened` selects the specs filed;
/// alone they narrow the status flow, and with a SPEC-ID or a per-event
/// flag they select from the events feed.
// trace:FR-1-037 | ai:claude
// trace:STORY-1650 | ai:claude
// trace:BUG-1635 | ai:claude
// trace:TASK-1480 | ai:claude
// trace:TASK-1512 | ai:claude
// trace:TASK-1214 | ai:codex
#[derive(clap::Parser, Debug)]
#[clap(name = "history")]
pub(crate) struct HistoryArgs {
    /// SPEC-ID to focus on — shorthand for `--id <SPEC-ID>`.
    /// `aida history <SPEC-ID>` is equivalent to `aida history --id
    /// <SPEC-ID>`: it selects that one spec's status-progression view.
    /// Accepts the same forms as `--id` (SPEC-ID, agreed id, or raw
    /// UUID). Not combinable with `--id` — pass one or the other.
    // trace:TASK-1480 | ai:claude
    // trace:BUG-B6B1278890774EF993D2EBC327862470-015 | ai:claude
    #[clap(value_name = "SPEC_ID", conflicts_with = "id", value_parser = crate::spec_arg::spec_id)]
    pub spec: Option<String>,

    /// Human event layout: a name (user > project > builtin), or inline when it
    /// contains `{`. Fields: commit,date[:strftime],author,id,type,priority,title,
    /// kind,event,from,to,comment. Escape {{/}}. Title is Added/Deleted/TitleChange;
    /// priority is Added/PriorityChange; otherwise empty. Comment is a count/summary,
    /// never a body. No literal newlines; max 4096 bytes, rendered line 16384 bytes.
    // trace:STORY-1477 | ai:codex
    #[clap(long, global = true, conflicts_with_all = ["fields", "oneline", "full", "kind"])]
    pub template: Option<String>,

    /// Ordered event columns: commit,date,author,id,type,priority,title,kind,event,
    /// from,to,comment. Selects the full feed in human/TOON/JSON. Missing values
    /// are empty cells or JSON null; title/priority/comment are event-local.
    #[clap(long, global = true, conflicts_with_all = ["oneline", "kind"])]
    pub fields: Option<String>,

    /// Save the inline template as [user:|project:]NAME; user is the default.
    /// Names: [A-Za-z][A-Za-z0-9_-]*, max 64 bytes. Project config needs committing.
    #[clap(long, global = true, requires = "template")]
    pub save_as_template: Option<String>,

    /// Overwrite a template in the selected scope (only with --save-as-template).
    #[clap(long, global = true, requires = "save_as_template")]
    pub force: bool,

    /// Number of items to show. In the status flow (default) this caps
    /// the number of status changes; with --digest it caps the number
    /// of distinct requirements; in events mode it caps the number of
    /// decoded events. Default 20, configurable via `[history] limit`
    /// in `.aida/config.toml` or env `AIDA_HISTORY_LIMIT` (this flag
    /// beats env, which beats config).
    // trace:STORY-1644 | ai:claude — plain `//` keeps the marker out of `--help`.
    #[clap(long, short = 'n', global = true)]
    pub limit: Option<usize>,

    /// Walk at most N commits on the orphan branch. Default 5x --limit
    /// (at least 50) for --full/events; 250 for the status flow, the
    /// digest, a single SPEC-ID, and any query with --shipped, --to,
    /// --from, --opened, --status-changes, --comments or --oneline
    /// (adding --json does not change it).
    // trace:BUG-1635 | ai:claude
    // trace:TASK-1512 | ai:claude
    #[clap(long, global = true)]
    pub max_commits: Option<usize>,

    /// The complete edit/event trail — every status change, comment,
    /// tag edit, and field edit, chronological newest-first.
    /// Equivalent to the `events` subcommand, but composes naturally
    /// after a SPEC-ID: `aida history <SPEC-ID> --full`. Without it, a
    /// single spec (`--id` / positional SPEC-ID) shows the shorter
    /// status-progression view instead of the full trail.
    // trace:TASK-1480 | ai:claude
    #[clap(long, global = true)]
    pub full: bool,

    /// The per-requirement digest: one row per requirement touched in
    /// the window, sorted by last-touch time, with its current status
    /// ("what was I up to last session?"). This was the default before
    /// the status flow; the output is unchanged. Honors --limit,
    /// --since, --until, --author, --type and the archive/defer flags.
    // trace:STORY-1650 | ai:claude
    #[clap(
        long,
        conflicts_with_all = [
            "spec", "id", "full", "timeline", "status_changes",
            "comments", "oneline", "shipped", "to", "from", "opened",
            "template", "fields", "kind",
        ]
    )]
    pub digest: bool,

    /// Only show entries for this requirement (accepts a SPEC-ID, an
    /// agreed short ID, or the raw UUID `aida show` prints — a UUID
    /// is resolved to its canonical spec_id). Works both before and
    /// after the `events` subcommand, e.g. `aida history events --id
    /// <ID>`. The positional SPEC-ID form (`aida history <SPEC-ID>`)
    /// is shorthand for this same flag.
    // trace:BUG-1652 | ai:claude
    // trace:BUG-1474 | ai:claude — global so it parses after `events`, not
    // just before it, matching the documented invocation.
    // trace:TASK-1480 | ai:claude
    #[clap(long, global = true, value_parser = crate::spec_arg::spec_id)]
    pub id: Option<String>,

    /// Only show entries for requirements of this type (functional,
    /// bug, …).
    #[clap(long, global = true)]
    pub r#type: Option<String>,

    /// Only show entries authored by this user (matches against the
    /// last_modified_by HLC field if present, else the git committer
    /// email).
    #[clap(long, global = true)]
    pub author: Option<String>,

    /// Only show events after this point. Accepts a relative duration
    /// meaning "that far before now" (`30m`, `5h`, `7d`, `2w`, or
    /// `24 hours ago`), an ISO date (`2026-05-01`, local midnight), a
    /// zone-less ISO datetime (`2026-05-01T10:00`, local time), or a
    /// full RFC3339 timestamp. The resolved window prints at the top of
    /// human output so a relative form is never ambiguous.
    // trace:TASK-1502 | ai:claude
    #[clap(long, global = true)]
    pub since: Option<String>,

    /// Only show events before this point. Same forms as `--since`. Rejected if
    /// it resolves earlier than `--since`.
    // trace:TASK-1502 | ai:claude
    #[clap(long, global = true)]
    pub until: Option<String>,

    /// Filter to status-transition events. Without a SPEC-ID this
    /// implies events mode (one row per transition, not the per-spec
    /// digest), as --shipped does. For a single spec (`--id` /
    /// positional SPEC-ID) without `--full`, status transitions are
    /// already the default view; paired with `--full`/`events` it
    /// narrows the complete trail down to just the status changes.
    // trace:TASK-1480 | ai:claude
    // trace:BUG-1635 | ai:claude
    #[clap(long, global = true)]
    pub status_changes: bool,

    /// Read the local event feed (`.aida/events.jsonl`) instead of the
    /// spec history, showing only events of this kind — e.g.
    /// `gate-held`: every gate that refused or held (a merge-hold floor,
    /// a stale approval, a review in progress, a blocked pickup, a
    /// closure hold, an ambiguous id), with a per-gate count and the
    /// merge-hold floor's refusals beside its releases for the same
    /// window. Honors --since/--until/--limit; `--author me` narrows to
    /// what YOU tried to do and could not.
    // trace:STORY-1436 | ai:claude
    // trace:TASK-1512 | ai:claude — the event feed has no status
    // transitions, so the transition/creation selectors conflict.
    #[clap(
        long,
        global = true,
        value_name = "KIND",
        conflicts_with_all = ["to", "from", "opened"]
    )]
    pub kind: Option<String>,

    /// Only transitions into Completed (merged to the default branch),
    /// from any prior status — the "did my ship register?" view. Unlike
    /// `--all` (a recency-blind dump of every terminal-status spec), this
    /// shows just what merged-to-default, newest first. Equivalent to
    /// `--to completed`, so it cannot be combined with --to or --opened.
    /// Implies events mode; composes with --since/--until/--limit.
    // trace:TASK-507 | ai:claude — plain `//` keeps the marker out of `--help`.
    // trace:BUG-1636 | ai:claude
    // trace:TASK-1512 | ai:claude
    #[clap(long, global = true, conflicts_with_all = ["to", "opened"])]
    pub shipped: bool,

    /// Only status transitions INTO this status, newest first, e.g.
    /// `--to approved` for what got approved. Accepts the spellings
    /// `aida edit --status` does (`in-progress`, `needs-attention`, any
    /// case) plus `accepted` for approved. With --from, both ends must
    /// match. Narrows the status flow; with --shipped, --status-changes
    /// or --comments it narrows the events feed. With --status-changes
    /// it narrows the transitions; with --comments or --opened the
    /// result is the union of those events and the matching
    /// transitions.
    // trace:TASK-1512 | ai:claude
    #[clap(long, global = true, value_name = "STATUS")]
    pub to: Option<String>,

    /// Only status transitions OUT OF this status, e.g. `--from
    /// in-progress --to approved` for work sent back from in progress.
    /// Alone it matches any transition leaving that status. Same
    /// spellings and combination rules as --to.
    /// `--from X --to X` is refused, since a transition always changes
    /// the status.
    // trace:TASK-1512 | ai:claude
    #[clap(long, global = true, value_name = "STATUS")]
    pub from: Option<String>,

    /// Only spec-creation events: the specs filed in the window,
    /// whatever status they were filed at (a spec filed straight as
    /// approved is included). Creation is not a status transition, so
    /// with --to/--from (or --status-changes/--comments) the result is
    /// the union of both kinds of event. In the status flow each one
    /// shows as `(new) → <status>`.
    // trace:TASK-1512 | ai:claude
    #[clap(long, global = true, visible_alias = "created")]
    pub opened: bool,

    /// Filter to comment events. Without a SPEC-ID this implies events
    /// mode, as --shipped does. For a single spec (`--id` / positional
    /// SPEC-ID) without `--full`, this switches the status-progression
    /// view to a comment timeline instead; paired with `--full`/`events`
    /// it narrows the complete trail to just comments.
    // trace:TASK-1480 | ai:claude
    // trace:BUG-1635 | ai:claude
    #[clap(long, global = true)]
    pub comments: bool,

    /// Terse one-line-per-event format. Applies to the events feed,
    /// the status-progression view, and the comment timeline alike.
    /// Without a SPEC-ID it implies events mode: the per-spec digest
    /// has no per-event lines, so the flag is never silently ignored.
    // trace:TASK-1480 | ai:claude
    // trace:BUG-1635 | ai:claude
    #[clap(long, global = true)]
    pub oneline: bool,

    /// Emit JSON (same shape as the MCP history tool): `count`,
    /// `events`, `window_exhausted`, `source`, `index_tip`. Each event
    /// row has `id`, `ts`, `author`, `kind`, `from`, `to`, `summary`
    /// (plus `sha`, `spec_id`, `timestamp`, `req_type`, `detail`) for
    /// the events feed. Without a SPEC-ID it is the status flow:
    /// `view`, `count`, `source`, `index_tip`, `window_exhausted` and
    /// `transitions` rows (`when`, `id`, `from`, `to`, `title`, `kind`,
    /// `author`, `sha`); with --digest, `view`, `count` and `history`
    /// rows (`id`, `type`, `status`, `when`, `change`, `title`). With a
    /// SPEC-ID (and no `--full`) it is the status progression, oldest
    /// first, adding `view`, `id`, `title`, `current_status`, `order`.
    /// `--format json` is the same.
    // trace:BUG-1631 | ai:claude
    // trace:BUG-1635 | ai:claude
    #[clap(long, conflicts_with = "template")]
    pub json: bool,

    /// Include archived AND deferred requirements (everything-escape-hatch).
    /// Symmetric with `aida list --all`. By default `aida history`
    /// surfaces every active spec (including freshly-Completed ships) but
    /// hides archived and deferred rows; `--all` widens to the full union.
    // trace:STORY-441 | ai:claude — supersedes TASK-64's terminal-status hide.
    // trace:STORY-584 | ai:claude — now widens the defer axis too.
    #[clap(long, conflicts_with_all = ["archived", "deferred"], global = true)]
    pub all: bool,

    /// Show only archived requirements.
    // trace:STORY-441 | ai:claude
    #[clap(long, conflicts_with_all = ["all", "deferred"], global = true)]
    pub archived: bool,

    /// Show only deferred requirements (the primed/conditional shelf).
    // trace:STORY-584 | ai:claude
    #[clap(long, conflicts_with_all = ["all", "archived"], global = true)]
    pub deferred: bool,

    /// Include META requirements (AI prompt customization seeded by
    /// `aida init`) in the activity view. By default META rows are
    /// hidden so the 6 seeded prompt templates don't drown a fresh
    /// project's real work — matching `aida list` and `aida status`,
    /// which already exclude them. Pass `--include-meta` to see them,
    /// or filter explicitly with `--type meta`.
    // trace:STORY-737 | ai:claude
    #[clap(long, global = true)]
    pub include_meta: bool,

    /// Where one spec's elapsed time actually went: a chronological list
    /// of spans, each labelled `work`, `wait` or `unknown`, rebuilt from
    /// the store's status transitions, the local drain feed, and the
    /// pull-request and CI timestamps when a forge CLI is available.
    /// Requires one SPEC-ID. Time that no source accounts for is shown as
    /// its own `unknown` span and counted separately — it is never folded
    /// into the span beside it, so the totals cannot overstate how much of
    /// the window was really measured. Renders human, TOON and JSON; the
    /// windowing and event-selector flags are refused rather than
    /// silently producing partial totals that read as complete.
    // trace:STORY-1478 | ai:claude — plain `//` keeps the marker out of `--help`.
    // trace:TASK-1214 | ai:codex — conflicts name arguments, not retired mode flags.
    #[clap(
        long,
        conflicts_with_all = [
            "full", "status_changes", "comments", "oneline",
            "shipped", "opened", "to", "from", "kind", "since", "until",
            "max_commits", "type", "author", "all", "archived", "deferred",
        ]
    )]
    pub timeline: bool,

    /// History view. `events` switches to the full chronological feed
    /// (same as `--full`); most day-to-day use never needs it — the
    /// bare command (digest) or a SPEC-ID (status progression) covers
    /// it.
    // trace:STORY-1028 | ai:codex
    // trace:TASK-1480 | ai:claude
    #[clap(subcommand)]
    pub cmd: Option<crate::cli::HistoryCommand>,
}

fn run_history(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    // trace:TASK-3428 | ai:codex
    use crate::config_init::effective_history_limit;
    use crate::rel_cards::resolve_history_id_filter;
    use crate::{history, history_kind_report, history_should_exclude_meta, history_timeline};
    let args = <HistoryArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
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
                HistoryArgs {
                    spec,
                    template,
                    fields,
                    save_as_template,
                    force,
                    limit,
                    max_commits,
                    full,
                    digest,
                    id,
                    r#type,
                    author,
                    since,
                    until,
                    status_changes,
                    kind,
                    shipped,
                    to,
                    from,
                    opened,
                    comments,
                    oneline,
                    json,
                    all,
                    archived,
                    deferred,
                    include_meta,
                    timeline,
                    cmd,
                } => {
                    // STORY-1644: `--limit` beats env `AIDA_HISTORY_LIMIT`, which beats
                    // `[history] limit`, which beats the built-in 20.
                    // trace:STORY-1644 | ai:claude
                    let limit_flag = *limit;
                    let limit = &crate::effective_history_limit(limit_flag);
                    // trace:STORY-1477 | ai:codex
                    use crate::history_layout::{Layout, Templates};
                    // Reject even a parent-position --json before loading or mutating config.
                    if matches!(cmd, Some(HistoryCommand::Templates { .. })) && *json {
                        anyhow::bail!(
                        "history templates has no JSON projection; use --format human or --format toon"
                    );
                    }
                    let json =
                        &(*json || matches!(cmd, Some(HistoryCommand::Events { json: true })));
                    let templates = if template.is_some()
                        || matches!(cmd, Some(HistoryCommand::Templates { .. }))
                    {
                        Some(Templates::load(&crate::find_project_root_from(
                            &std::env::current_dir()?,
                        )?)?)
                    } else {
                        None
                    };
                    if let Some(HistoryCommand::Templates { cmd }) = cmd {
                        if template.is_some()
                            || fields.is_some()
                            || save_as_template.is_some()
                            || *force
                        {
                            anyhow::bail!("invalid combination: templates management cannot be combined with render/save options");
                        }
                        let templates = templates.as_ref().unwrap();
                        match cmd {
                            Some(crate::cli::HistoryTemplatesCommand::Rm { name }) => {
                                templates.remove(name)?
                            }
                            None => print!("{}", templates.list()),
                        }
                        return crate::cmdkit::returned(Ok(()));
                    }
                    // STORY-1664: the list-shaped views share only the window, type,
                    // limit, author and archive flags with the rest of `history`;
                    // a flag that picks a different view is refused, not ignored.
                    // trace:STORY-1664 | ai:claude
                    if let Some((view, args)) = cmd.as_ref().and_then(HistoryCommand::view) {
                        let other_view_flags = [
                            ("a SPEC-ID", spec.is_some() || id.is_some()),
                            ("--template", template.is_some()),
                            ("--fields", fields.is_some()),
                            ("--full", *full),
                            ("--digest", *digest),
                            ("--status-changes", *status_changes),
                            ("--kind", kind.is_some()),
                            ("--shipped", *shipped),
                            ("--to", to.is_some()),
                            ("--from", from.is_some()),
                            ("--opened", *opened),
                            ("--comments", *comments),
                            ("--oneline", *oneline),
                            ("--timeline", *timeline),
                        ];
                        if let Some((flag, _)) = other_view_flags.iter().find(|(_, set)| *set) {
                            anyhow::bail!(
                            "`aida history {}` is its own view; {flag} selects a different one. \
                             Drop {flag}, or run plain `aida history` with it",
                            view.name()
                        );
                        }
                        // trace:TASK-1954 trace:TASK-1762 | ai:claude
                        let statuses = args
                            .status
                            .as_deref()
                            .map(crate::history_views::resolve_view_status_filter)
                            .transpose()?
                            .unwrap_or_default();
                        let priority = args
                            .priority
                            .as_deref()
                            .map(crate::history_views::resolve_view_priority_filter)
                            .transpose()?;
                        let query = crate::history_views::ViewQuery {
                            since: since.clone(),
                            until: until.clone(),
                            author: author.clone(),
                            max_commits: *max_commits,
                            limit: limit_flag,
                            all_events: args.all_events,
                            oldest_first: args.oldest_first,
                            created_floor: None,
                            filters: crate::history_views::ViewFilters {
                                req_type: r#type.clone(),
                                priority,
                                tags: args.tags.clone(),
                                statuses,
                                archive: if *all {
                                    aida_core::ArchiveFilter::Both
                                } else if *archived {
                                    aida_core::ArchiveFilter::ArchivedOnly
                                } else {
                                    aida_core::ArchiveFilter::NonArchivedOnly
                                },
                                defer: if *all || *archived {
                                    aida_core::DeferFilter::Both
                                } else if *deferred {
                                    aida_core::DeferFilter::DeferredOnly
                                } else {
                                    aida_core::DeferFilter::NonDeferredOnly
                                },
                                include_meta: *include_meta,
                            },
                        };
                        let json = *json || args.json || crate::output_format_is_json();
                        return crate::cmdkit::returned(crate::history_views::run(
                            backend, store_path, view, &query, json,
                        ));
                    }
                    if template.is_some()
                        && (*json
                            || matches!(
                                crate::output_format_override(),
                                Some(
                                    crate::cli::OutputFormat::Json | crate::cli::OutputFormat::Toon
                                )
                            )
                            || matches!(cmd, Some(HistoryCommand::Events { .. })))
                    {
                        anyhow::bail!("invalid combination: --template requires human output and cannot be combined with events; use --format human and omit events");
                    }
                    let layout = template
                        .as_deref()
                        .map(|raw| templates.as_ref().unwrap().resolve(raw))
                        .transpose()?;
                    let selected_fields = fields
                        .as_deref()
                        .map(crate::history_layout::fields)
                        .transpose()?;
                    if let Some(target) = save_as_template {
                        templates.as_ref().unwrap().validate_save(
                            target,
                            template.as_deref(),
                            *force,
                        )?;
                    }
                    let oneline = &(*oneline || matches!(layout, Some(Layout::Oneline)));
                    let custom_feed =
                        matches!(layout, Some(Layout::Custom(_))) || selected_fields.is_some();
                    // TASK-1480: `aida history <SPEC-ID>` is shorthand for `aida
                    // history --id <SPEC-ID>` — clap keeps them mutually exclusive
                    // (`conflicts_with`), so at most one is ever set here.
                    // trace:TASK-1480 | ai:claude
                    let requested_id = id.as_ref().or(spec.as_ref());
                    // STORY-1436: `--kind` reads the local event feed (non-actions
                    // included) rather than the spec git log. trace:STORY-1436 | ai:claude
                    // BUG-1631: `--json` / `--format json` is the events feed's
                    // JSON projection. trace:BUG-1631 | ai:claude
                    let json = *json || crate::output_format_is_json();
                    if let Some(kind) = kind {
                        if json {
                            anyhow::bail!(
                            "`aida history --kind` has no JSON projection; use `--format human` or `--format toon`"
                        );
                        }
                        return crate::cmdkit::returned(crate::history_kind_report(
                            kind,
                            since.as_deref(),
                            until.as_deref(),
                            author.as_deref(),
                            *limit,
                        ));
                    }
                    let explicit_events = match cmd {
                        Some(HistoryCommand::Events { .. }) => true,
                        Some(HistoryCommand::Templates { .. }) => unreachable!(),
                        // trace:STORY-1664 | ai:claude — the list views returned above.
                        Some(_) => unreachable!(),
                        None => {
                            // trace:TASK-1480 | ai:claude — `--full` is the
                            // discoverable, non-hidden spelling of the same mode.
                            *full || matches!(layout, Some(Layout::Full)) || custom_feed
                        }
                    };
                    // TASK-1512: `--to`/`--from` take the status spellings `aida
                    // edit --status` does; an unknown one fails before any git walk.
                    // They and `--opened` are event selectors like `--shipped`:
                    // always the events feed, on the 250-commit default window.
                    // trace:TASK-1512 | ai:claude
                    let to_status = to
                        .as_deref()
                        .map(|raw| self::resolve_status_filter("--to", raw))
                        .transpose()?;
                    let from_status = from
                        .as_deref()
                        .map(|raw| self::resolve_status_filter("--from", raw))
                        .transpose()?;
                    self::validate_transition_pair(
                        from_status.as_deref(),
                        to_status.as_deref(),
                        "--from",
                        "--to",
                    )?;
                    let event_selector =
                        *shipped || *opened || to_status.is_some() || from_status.is_some();
                    // STORY-1650: a query with no SPEC-ID, no feed (`events`,
                    // `--full`, a custom layout) and no per-event flag (`--shipped`,
                    // `--status-changes`, `--comments`, `--oneline`) is the bare
                    // view: the status flow, or the digest with `--digest`.
                    // `--to`/`--from`/`--opened` narrow the flow as they narrow the
                    // feed; `--json` picks the flow's JSON.
                    // trace:STORY-1650 | ai:claude
                    if *digest && explicit_events {
                        anyhow::bail!(
                            "invalid combination: --digest is the per-requirement view and the \
                         `events` feed is the per-event view; pass one or the other"
                        );
                    }
                    let bare = requested_id.is_none()
                        && !explicit_events
                        && !*shipped
                        && !*status_changes
                        && !*comments
                        && !*oneline;
                    let bare_view = if *digest {
                        history::BareView::Digest
                    } else {
                        history::BareView::Flow
                    };
                    // BUG-1635: per-event flags (`--status-changes`, `--comments`,
                    // `--oneline`, `--json`) switch a multi-spec query to the events
                    // feed instead of being silently ignored by the digest; with a
                    // SPEC-ID they shape the status-progression view instead.
                    // trace:BUG-1635 | ai:claude
                    let events = !bare
                        && self::resolve_events_mode(
                            explicit_events,
                            requested_id.is_some(),
                            event_selector,
                            *status_changes,
                            *comments,
                            *oneline,
                            json,
                        );
                    // trace:FR-1-037 | ai:claude
                    // Default max_commits scales differently per mode: digest only
                    // touches each commit once (cheap, scan deeper), events shells
                    // to git per file per commit (expensive, scan shallow).
                    // BUG-1635: chosen by mode, not output format; see
                    // `history::default_max_commits`. trace:BUG-1635 | ai:claude
                    // STORY-1650: the bare view's JSON (flow or digest) walks the
                    // same 250-commit window as its human and TOON output.
                    let default_max = self::default_max_commits(
                        *limit,
                        explicit_events,
                        requested_id.is_some(),
                        json && !bare,
                        event_selector,
                        *status_changes,
                        *comments,
                        *oneline,
                    );
                    // BUG-1617: did the caller pin the window themselves? Gates the
                    // "window ran out" notice — an explicit --max-commits means they
                    // already know it's narrow. trace:BUG-1617 | ai:claude
                    let max_commits_explicit = max_commits.is_some();
                    let max = max_commits.unwrap_or(default_max);
                    // STORY-441: archive axis replaces TASK-64's terminal-status
                    // hide. Default surfaces non-archived rows; `--all` widens to
                    // the union; `--archived` narrows to archived-only. When
                    // `--id <ID>` was passed, the user named a single spec so we
                    // bypass archive filtering for that spec's timeline.
                    // trace:STORY-441 | ai:claude
                    let archive = if requested_id.is_some() || *all {
                        aida_core::ArchiveFilter::Both
                    } else if *archived {
                        aida_core::ArchiveFilter::ArchivedOnly
                    } else {
                        aida_core::ArchiveFilter::NonArchivedOnly
                    };
                    // STORY-584: parallel defer axis. `--id` bypasses (single-spec
                    // timeline); `--all` and `--archived` keep it open so those audits
                    // are complete; `--deferred` narrows to the shelf; default hides it.
                    // trace:STORY-584 | ai:claude
                    let defer = if requested_id.is_some() || *all || *archived {
                        aida_core::DeferFilter::Both
                    } else if *deferred {
                        aida_core::DeferFilter::DeferredOnly
                    } else {
                        aida_core::DeferFilter::NonDeferredOnly
                    };
                    // Build the set of archived spec_ids the caller's archive filter
                    // should hide. Cheap: one indexed SELECT. Empty when archive is
                    // Both (nothing to hide) or ArchivedOnly (handled by the
                    // include-set below). trace:STORY-441 | ai:claude
                    let archived_specs: std::collections::HashSet<String> = match archive {
                        aida_core::ArchiveFilter::NonArchivedOnly => backend
                            .list_summaries(&aida_core::ListFilter {
                                archive: aida_core::ArchiveFilter::ArchivedOnly,
                                ..Default::default()
                            })?
                            .into_iter()
                            .filter_map(|s| s.spec_id)
                            .collect(),
                        _ => std::collections::HashSet::new(),
                    };
                    let archived_only_specs: Option<std::collections::HashSet<String>> =
                        match archive {
                            aida_core::ArchiveFilter::ArchivedOnly => Some(
                                backend
                                    .list_summaries(&aida_core::ListFilter {
                                        archive: aida_core::ArchiveFilter::ArchivedOnly,
                                        ..Default::default()
                                    })?
                                    .into_iter()
                                    .filter_map(|s| s.spec_id)
                                    .collect(),
                            ),
                            _ => None,
                        };
                    // STORY-584: the same two sets on the defer axis. The DeferredOnly
                    // ListFilter honors both the flag and legacy `deferred:*` tags.
                    // trace:STORY-584 | ai:claude
                    let deferred_specs: std::collections::HashSet<String> = match defer {
                        aida_core::DeferFilter::NonDeferredOnly => backend
                            .list_summaries(&aida_core::ListFilter {
                                defer: aida_core::DeferFilter::DeferredOnly,
                                archive: aida_core::ArchiveFilter::Both,
                                ..Default::default()
                            })?
                            .into_iter()
                            .filter_map(|s| s.spec_id)
                            .collect(),
                        _ => std::collections::HashSet::new(),
                    };
                    let deferred_only_specs: Option<std::collections::HashSet<String>> = match defer
                    {
                        aida_core::DeferFilter::DeferredOnly => Some(
                            backend
                                .list_summaries(&aida_core::ListFilter {
                                    defer: aida_core::DeferFilter::DeferredOnly,
                                    archive: aida_core::ArchiveFilter::Both,
                                    ..Default::default()
                                })?
                                .into_iter()
                                .filter_map(|s| s.spec_id)
                                .collect(),
                        ),
                        _ => None,
                    };
                    // BUG-588: `aida history` filters by spec_id (the orphan-branch git
                    // log is the source-of-truth for spec-state time series, and each
                    // event is keyed by the YAML's spec_id). But `aida show` prints the
                    // raw UUID, and a user who copies that into `--id <uuid>` got an
                    // empty "(no recent activity)" — the filter never matched because it
                    // only ever compared against spec_id. Resolve a UUID (or agreed_id)
                    // to its canonical spec_id here so the documented invocation works.
                    // Also refuses early and clearly on a malformed id or one that
                    // resolves to more than one requirement (TASK-1480's "invalid or
                    // ambiguous IDs get a clear error" acceptance bar); a well-formed
                    // id that just isn't live right now (deleted, or never existed) is
                    // NOT rejected here — `history::run` decides that once it knows
                    // whether the id has any recorded history at all.
                    // trace:BUG-588 | ai:claude
                    // trace:TASK-1480 | ai:claude
                    let id_filter = match requested_id {
                        Some(raw) => Some(resolve_history_id_filter(backend, raw)?),
                        None => None,
                    };
                    // STORY-1478: the per-spec work/wait/unknown timeline. Checked
                    // here, right after the ID resolves, because it answers a
                    // different question from every other history view and shares
                    // none of their windowing.
                    // trace:STORY-1478 | ai:claude
                    if *timeline {
                        let Some(spec_id) = id_filter.as_deref() else {
                            anyhow::bail!(
                                "`aida history --timeline` needs one requirement: \
                             `aida history <SPEC-ID> --timeline`"
                            );
                        };
                        if matches!(cmd, Some(HistoryCommand::Events { .. })) {
                            anyhow::bail!(
                            "`--timeline` and the `events` feed are different views; pass one or the other"
                        );
                        }
                        // A narrowed window would still print totals that look whole.
                        if limit_flag.is_some_and(|n| n != history_timeline::HISTORY_DEFAULT_LIMIT)
                        {
                            anyhow::bail!(
                            "`--timeline` covers a requirement's whole recorded life, so `--limit` \
                             does not apply to it"
                        );
                        }
                        let output =
                            history::HistoryOutput::select(json, false, crate::agent_output_mode());
                        // Opt out of the forge lookup for an offline or fixture run.
                        let forge_enabled = std::env::var("AIDA_TIMELINE_NO_FORGE")
                            .ok()
                            .filter(|v| !v.trim().is_empty() && v != "0")
                            .is_none();
                        return crate::cmdkit::returned(history_timeline::run(
                            store_path,
                            spec_id,
                            output,
                            forge_enabled,
                        ));
                    }
                    // TASK-1480: a single spec (`--id` / positional SPEC-ID) without
                    // `--full` defaults to the status-progression view — status
                    // transitions only, so `aida history TASK-1480` reads as a
                    // timeline rather than a single digest row. An explicit
                    // `--status-changes`/`--comments` narrows exactly as it always
                    // has; `--full` (or the `events` subcommand) opts back into the
                    // complete trail. trace:TASK-1480 | ai:claude
                    let single_spec_default_progress =
                        id_filter.is_some() && !events && !*status_changes && !*comments;
                    let status_changes_only = *status_changes || single_spec_default_progress;
                    let opts = history::HistoryOpts {
                        limit: *limit,
                        max_commits: max.max(*limit),
                        max_commits_explicit,
                        // TASK-507: --shipped is an events-mode filter; implied by
                        // `resolve_events_mode` above.
                        events_mode: events,
                        id_filter,
                        type_filter: r#type.clone(),
                        author_filter: author.clone(),
                        since: since.clone(),
                        until: until.clone(),
                        status_changes_only,
                        shipped_only: *shipped,
                        // trace:TASK-1512 | ai:claude
                        to_status,
                        from_status,
                        opened_only: *opened,
                        comments_only: *comments,
                        oneline: *oneline,
                        archived_specs,
                        archived_only_specs,
                        deferred_specs,
                        deferred_only_specs,
                        // STORY-737 (delight #4): hide META by default. An explicit
                        // `--type meta` (or `--include-meta`) keeps them visible — the
                        // type filter is honored above, so we only need to suppress the
                        // default-view drowning. trace:STORY-737 | ai:claude
                        exclude_meta: history_should_exclude_meta(*include_meta, r#type.as_deref()),
                    };
                    if custom_feed {
                        // All parsing, ID/window validation and collection succeed before mutation.
                        let records = self::collect_event_records(store_path, &opts)?;
                        let output = if let Some(Layout::Custom(template)) = &layout {
                            template.render_records(&records)?
                        } else if json {
                            format!(
                                "{}\n",
                                crate::history_layout::project_json(
                                    &records,
                                    selected_fields.as_ref().unwrap()
                                )?
                            )
                        } else {
                            crate::history_layout::project_table(
                                &records,
                                selected_fields.as_ref().unwrap(),
                                crate::agent_output_mode(),
                            )
                        };
                        if let Some(target) = save_as_template {
                            templates.as_ref().unwrap().save(
                                target,
                                template.as_deref().unwrap(),
                                *force,
                            )?;
                        }
                        print!("{output}");
                    } else {
                        self::run(store_path, &opts, json, bare_view)?;
                    }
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
                HistoryArgs {
                    kind: Some(kind),
                    since,
                    until,
                    author,
                    limit,
                    ..
                } => {
                    // STORY-1436: the event feed is local runtime state, readable
                    // without the orphan store. trace:STORY-1436 | ai:claude
                    history_kind_report(
                        kind,
                        since.as_deref(),
                        until.as_deref(),
                        author.as_deref(),
                        effective_history_limit(*limit),
                    )?;
                }
                HistoryArgs { .. } => {
                    // History walks the orphan branch; only meaningful in git-canonical
                    // mode, which is dispatched via handle_git_backend_command. Falling
                    // through to legacy means the user is on a SQLite-only project.
                    anyhow::bail!(
                        "aida history requires the distributed git-canonical store \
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
pub(crate) static HISTORY: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "history",
    help_after: "search",
    command: <HistoryArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Read,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_history),
};
