//! Runaway-seat watchdog: the `runaway-seats` doctor category.
//!
//! BUG-1589: two Claude seats answered a mail tick every ~7-10s — ~460 wakes
//! and ~700M tokens an hour each — and nothing noticed for ~24h. Every
//! signal needed was already on disk. This module reads it and judges it,
//! without a model call.
//!
//! Evidence:
//! - Claude Code transcripts under `~/.claude/projects/<slug>/**/*.jsonl` for
//!   the project root AND every registered worktree. These carry timestamps,
//!   per-request usage, the injected prompts (`isMeta` / `promptSource`),
//!   scheduled-task fires (with their declared cron) and compaction
//!   boundaries.
//! - Headless session logs under `.aida/headless-logs/` and `.aida/burndown/`
//!   (stream-json). These usually carry NO per-line timestamps, so they count
//!   toward the daily budget at the file's mtime, and their hourly rates are
//!   reported as unknown, never as ok.
//! - Codex session logs under `~/.codex/sessions/**/*.jsonl` (or
//!   `AIDA_CODEX_SESSIONS_DIR`). That tree is machine-global, so a file
//!   counts only when its first-line `session_meta` cwd is the project root,
//!   a registered worktree or a clone seat (or under one). Token counts come
//!   from `token_count` events, wakes and repeated prompts from
//!   `user_message`, replies from `task_complete`, compactions from
//!   `compacted` lines; Codex has no model-side mail-poll tool to detect.
//! - The agent registry (`.aida/agents/*.toml`), only to name a seat and pid
//!   for a session id.
//!
//! Deliberately NOT read: `~/.aida/usage.jsonl` (machine-global, no session
//! id). The coverage report says so rather than implying it was checked.
// trace:BUG-2391 | ai:claude
//!
//! Calibration (backtest over 2026-09-17..23 of this repo's transcripts): an
//! ordinary lead seat peaked at 229M tokens/h, 34 wakes/h, 19 repeats of one
//! injected prompt per hour, 44% no-op replies, 3 compactions a day, and
//! routinely reached the ~967k auto-compaction context; the ordinary day spent
//! 2.25B. The storm sessions ran ~460 wakes/h, ~460 repeats/h, 99% no-op
//! replies, ~700M tokens/h and 6-7 compactions/day. The defaults sit between
//! with a wide margin on the ordinary side, and lean on the storm's SHAPE
//! (wakes, repeats, no-ops) rather than raw volume.
//!
//! State lives in `.aida/watchdog/state.json` (runtime, gitignored): a byte
//! offset per file and per-session per-minute aggregates for the trailing
//! day, so a tick reads only bytes appended since the last one; and the set
//! of rules currently tripped, so each rule reports once per crossing and not
//! again until it clears. A run cut short by its byte/time budget, or one
//! that could read nothing, is reported as degraded/unknown evidence in the
//! coverage block — never as ok, and never as a finding (a finding makes
//! `--fail-on-findings` page a seat, and a slow disk is not a runaway seat).
//! The module calls no model and makes no network request; its only
//! subprocess is the one `git worktree list` (in `aida_core::git_ops`) that
//! finds the worktree slugs.
//!
//! TASK-1473 (PRIN-5): degraded/unknown evidence is silent by design — but a
//! watchdog that STAYS degraded or blind never pages anyone, including about
//! its own blindness, which is exactly the failure BUG-1589 was. The state
//! file also tracks a consecutive degraded/unknown run streak
//! (`consecutive_blind`); once it crosses `[watchdog] blind_alert_after`
//! (default 4, ~1h at the scaffolded 15-minute tick) a single `watchdog-blind`
//! finding fires, deduped through the same `active` once-per-crossing set as
//! every rule above, and clears itself the first run evidence is read
//! cleanly again.
// trace:STORY-1462 trace:TASK-1473 | ai:claude

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::DoctorFinding;

pub(crate) const CATEGORY: &str = "runaway-seats";

/// Lines longer than this are skipped unparsed (a giant tool result carries
/// no usage worth reading and would dominate the run's cost).
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const DAY_MINUTES: i64 = 24 * 60;
const STATE_VERSION: u32 = 1;

/// Thresholds, read from `[watchdog]` in `.aida/config.toml`. See the module
/// doc for the backtest each default is placed against.
// trace:STORY-1462 | ai:claude
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WatchdogPolicy {
    /// Trailing window the per-session rate rules judge.
    pub(crate) window_minutes: i64,
    /// New turns (prompts delivered to the model) per session per window.
    /// Ordinary peak 34, storm ~460.
    pub(crate) max_wakes_per_hour: u64,
    /// Tokens (uncached input + cache read + cache write + output) per
    /// session per window. Ordinary peak 229M, storm ~700M.
    pub(crate) max_tokens_per_hour: u64,
    /// Project-wide token budget per trailing 24h. Ordinary day 2.25B.
    pub(crate) daily_token_budget: u64,
    /// Alert once this share of the daily budget is spent: near the budget,
    /// before it is gone.
    pub(crate) budget_alert_pct: u64,
    /// The same injected (non-human) prompt per session per window.
    /// Ordinary peak 19, storm ~460.
    pub(crate) max_repeated_prompts_per_hour: u64,
    /// Share of end-of-turn replies that are no-ops, over the window.
    /// Ordinary peak 44%, storm 99%.
    pub(crate) max_idle_ratio_pct: u64,
    /// Minimum replies in the window before the idle ratio is judged.
    pub(crate) idle_min_replies: u64,
    /// A reply of at most this many characters counts as a no-op.
    pub(crate) noop_reply_max_chars: usize,
    /// Per-call context above which a restart is recommended. `0` = off, the
    /// default: every long ordinary session reaches the ~967k compaction
    /// point, so no ceiling is silent on an ordinary day. Opt in to trade
    /// one alert per session crossing for cheaper calls.
    pub(crate) restart_context_tokens: u64,
    /// Auto-compactions per session per trailing 24h. Ordinary peak 3,
    /// storm 6-7.
    pub(crate) max_compactions_per_day: u64,
    /// Bytes read from one file on first sight (older bytes are skipped).
    pub(crate) max_bytes_per_file: u64,
    /// Bytes read across all files in one run; the rest resumes next run.
    pub(crate) max_total_bytes: u64,
    /// Wall-clock budget for one run; the rest resumes next run.
    pub(crate) time_budget_ms: u64,
    /// Consecutive `degraded`/`unknown` runs before the watchdog raises ONE
    /// deduped alert on ITSELF (PRIN-5: a watchdog that stays blind never
    /// pages anyone about anything, including its own blindness). `0` turns
    /// the check off. Default 4 runs ~= 1h at the scheduled 15-minute tick.
    // trace:TASK-1473 | ai:claude
    pub(crate) blind_alert_after: u64,
}

impl Default for WatchdogPolicy {
    fn default() -> Self {
        Self {
            window_minutes: 60,
            max_wakes_per_hour: 120,
            max_tokens_per_hour: 500_000_000,
            daily_token_budget: 6_000_000_000,
            budget_alert_pct: 90,
            max_repeated_prompts_per_hour: 60,
            max_idle_ratio_pct: 80,
            idle_min_replies: 20,
            noop_reply_max_chars: 60,
            restart_context_tokens: 0,
            max_compactions_per_day: 4,
            blind_alert_after: 4,
            max_bytes_per_file: 256 * 1024 * 1024,
            max_total_bytes: 1024 * 1024 * 1024,
            time_budget_ms: 10_000,
        }
    }
}

/// Read `[watchdog]`, keeping the default for any key that is absent,
/// non-integer or out of range. `restart_context_tokens = 0` and
/// `blind_alert_after = 0` are both honoured (each is that field's "off"
/// value).
// trace:STORY-1462 | ai:claude
pub(crate) fn policy(cfg: Option<&toml::Value>) -> WatchdogPolicy {
    let mut p = WatchdogPolicy::default();
    let Some(section) = cfg.and_then(|c| c.get("watchdog")) else {
        return p;
    };
    let raw = |key: &str| section.get(key).and_then(|v| v.as_integer());
    let get = |key: &str| raw(key).filter(|v| *v > 0).map(|v| v as u64);
    if let Some(v) = get("window_minutes") {
        p.window_minutes = v as i64;
    }
    macro_rules! set {
        ($($field:ident),*) => {$(
            if let Some(v) = get(stringify!($field)) {
                p.$field = v;
            }
        )*};
    }
    set!(
        max_wakes_per_hour,
        max_tokens_per_hour,
        daily_token_budget,
        max_repeated_prompts_per_hour,
        idle_min_replies,
        max_compactions_per_day,
        max_bytes_per_file,
        max_total_bytes,
        time_budget_ms
    );
    if let Some(v) = raw("restart_context_tokens").filter(|v| *v >= 0) {
        p.restart_context_tokens = v as u64;
    }
    if let Some(v) = raw("blind_alert_after").filter(|v| *v >= 0) {
        p.blind_alert_after = v as u64;
    }
    if let Some(v) = get("budget_alert_pct").filter(|v| *v <= 100) {
        p.budget_alert_pct = v;
    }
    if let Some(v) = get("max_idle_ratio_pct").filter(|v| *v <= 100) {
        p.max_idle_ratio_pct = v;
    }
    if let Some(v) = get("noop_reply_max_chars") {
        p.noop_reply_max_chars = v as usize;
    }
    p
}

/// Where the evidence lives. Injectable so tests never touch `$HOME`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sources {
    /// Claude Code project transcript directories; the first is the project
    /// root's own slug, the rest are worktree slugs.
    pub(crate) transcript_dirs: Vec<PathBuf>,
    /// Headless / burndown stream-json log directories.
    pub(crate) headless_dirs: Vec<PathBuf>,
    /// Codex session-log trees (machine-global, filtered by `codex_roots`).
    // trace:BUG-2391 | ai:claude
    pub(crate) codex_dirs: Vec<PathBuf>,
    /// A Codex session file is this project's when its `session_meta` cwd is
    /// one of these directories or under one.
    pub(crate) codex_roots: Vec<PathBuf>,
    /// State file; `None` = stateless (full re-read, no dedupe).
    pub(crate) state_path: Option<PathBuf>,
}

/// The project root, its worktrees, and its contained clone seats: every
/// directory a seat of this project runs in. Shared with `aida status`'s
/// Codex section (BUG-2396).
// trace:STORY-1462 | ai:claude
pub(crate) fn project_seat_roots(project_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![project_root.to_path_buf()];
    // TASK-2053: contained seats' private clones are seats too.
    // trace:TASK-2053 | ai:claude
    let clones = crate::clone_seat_trees(project_root)
        .into_iter()
        .map(|wt| wt.path);
    for wt in aida_core::git_ops::list_worktree_paths(project_root)
        .into_iter()
        .chain(clones)
    {
        if !roots.contains(&wt) {
            roots.push(wt);
        }
    }
    roots
}

/// The real sources for `project_root`.
// trace:STORY-1462 | ai:claude
pub(crate) fn default_sources(project_root: &Path) -> Sources {
    let roots = project_seat_roots(project_root);
    let transcript_dirs = match crate::home_dir() {
        Some(home) => roots
            .iter()
            .map(|r| {
                home.join(".claude")
                    .join("projects")
                    .join(aida_core::liveness::encode_cwd_for_projects(r))
            })
            .collect(),
        None => Vec::new(),
    };
    Sources {
        transcript_dirs,
        headless_dirs: vec![
            project_root.join(".aida").join("headless-logs"),
            project_root.join(".aida").join("burndown"),
        ],
        // trace:BUG-2391 | ai:claude
        codex_dirs: crate::vendor_activity::codex_sessions_root()
            .into_iter()
            .collect(),
        codex_roots: roots,
        state_path: Some(
            project_root
                .join(".aida")
                .join("watchdog")
                .join("state.json"),
        ),
    }
}

/// Seat identity for a session id, from the agent registry.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SeatInfo {
    pub(crate) seat: String,
    pub(crate) pid: Option<u32>,
}

/// Map Claude / native session ids to the registry's seat label and pid.
// trace:STORY-1462 | ai:claude
pub(crate) fn registry_attribution(project_root: &Path) -> HashMap<String, SeatInfo> {
    attribute_entries(
        crate::agent_registry::load_entries(project_root)
            .into_iter()
            .map(|(_, e)| e),
        aida_core::liveness::pid_is_alive,
    )
}

/// A resumed session keeps its id, so dead entries sit beside the live one.
/// Rank any live-PID entry first, then the most recently active, so neither
/// `read_dir` order nor a newer dead entry hides a live holder. `ended_at` is
/// ignored: a reused `claude-<pid>.toml` keeps a stale one, and only a dead
/// PID proves the holder gone.
// trace:BUG-2120 | ai:claude
fn attribute_entries(
    entries: impl IntoIterator<Item = crate::agent_registry::AgentRegistryEntry>,
    alive: impl Fn(u32) -> bool,
) -> HashMap<String, SeatInfo> {
    let mut best: HashMap<String, ((bool, DateTime<Utc>), SeatInfo)> = HashMap::new();
    for e in entries {
        let rank = (alive(e.pid), e.last_active_at); // trace:BUG-2120 | ai:claude
        let seat = e
            .role
            .clone()
            .or_else(|| e.name.clone())
            .unwrap_or_else(|| e.id.clone());
        for sid in [&e.claude_session_id, &e.native_session_id]
            .into_iter()
            .flatten()
        {
            if best.get(sid).is_none_or(|(held, _)| rank > *held) {
                let info = SeatInfo {
                    seat: seat.clone(),
                    pid: Some(e.pid),
                };
                best.insert(sid.clone(), (rank, info));
            }
        }
    }
    best.into_iter()
        .map(|(sid, (_, info))| (sid, info))
        .collect()
}

/// One evidence source's state. `unavailable` and `not-read` are never read
/// as "nothing wrong".
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct SourceStatus {
    pub(crate) source: String,
    pub(crate) path: String,
    /// `available` | `unavailable` | `not-read`
    pub(crate) state: String,
    pub(crate) detail: String,
}

/// What the run could and could not see, and what it is still holding.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Coverage {
    pub(crate) sources: Vec<SourceStatus>,
    pub(crate) files_scanned: usize,
    /// New bytes read this run (a steady-state tick reads only appends).
    pub(crate) bytes_read: u64,
    pub(crate) sessions: usize,
    /// Sessions whose logs carry no timestamps: hourly rules are unknown.
    pub(crate) sessions_timing_unknown: usize,
    /// A byte or time budget stopped the run; the rest resumes next run.
    pub(crate) partial: bool,
    pub(crate) elapsed_ms: u64,
    /// Rules still tripped from an earlier run: already reported once, not
    /// reported again until they clear.
    // trace:BUG-1962 | ai:antigravity
    pub(crate) still_tripped: Vec<String>,
    /// `ok` (evidence read, nothing tripped), `tripped`, `degraded` (the run
    /// was budget-cut; judged on what was read) or `unknown` (no evidence
    /// source was readable). Neither `degraded` nor `unknown` is itself a
    /// finding — except that enough of them IN A ROW is: see
    /// `blind_alert_after` / the `watchdog-blind` finding (TASK-1473).
    pub(crate) verdict: String,
}

/// One minute of one session.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
struct Bucket {
    #[serde(default, skip_serializing_if = "is_zero32")]
    wakes: u32,
    #[serde(default, skip_serializing_if = "is_zero32")]
    calls: u32,
    #[serde(default, skip_serializing_if = "is_zero64")]
    tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero32")]
    replies: u32,
    #[serde(default, skip_serializing_if = "is_zero32")]
    noop: u32,
    #[serde(default, skip_serializing_if = "is_zero32")]
    compactions: u32,
    #[serde(default, skip_serializing_if = "is_zero32")]
    polls: u32,
    /// Context of the latest call in this minute.
    #[serde(default, skip_serializing_if = "is_zero64")]
    last_ctx: u64,
    #[serde(default, skip_serializing_if = "is_zero64")]
    last_ctx_ts: u64,
}

fn is_zero32(n: &u32) -> bool {
    *n == 0
}
fn is_zero64(n: &u64) -> bool {
    *n == 0
}

/// A session's trailing-day aggregate. Prompt text is never stored: an
/// injected prompt is keyed by a short hash.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct SessionAgg {
    #[serde(default)]
    timed: bool,
    /// Latest parsed activity, including messages without usage or rate evidence.
    // trace:BUG-2120 | ai:codex
    #[serde(default)]
    last_activity_minute: Option<i64>,
    /// Last usage-bearing message id: Claude writes one line per content
    /// block, all carrying the same usage, consecutively.
    #[serde(default)]
    last_msg: Option<String>,
    #[serde(default)]
    minutes: BTreeMap<i64, Bucket>,
    /// Prompt hash -> minute -> count.
    #[serde(default)]
    prompts: BTreeMap<String, BTreeMap<i64, u32>>,
    /// Prompt hash -> declared cron interval in minutes.
    #[serde(default)]
    declared: BTreeMap<String, u64>,
    /// When the transcript was last written.
    // trace:BUG-1962 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_written_at: Option<DateTime<Utc>>,
    /// The Codex turn in progress, carried across incremental reads.
    // trace:BUG-2391 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_turn: Option<CodexTurn>,
}

/// One Codex turn: the minute its wake was counted and the prompt hash
/// recorded for it, so a later, better prompt source replaces the earlier
/// one instead of counting the turn twice.
// trace:BUG-2391 | ai:claude
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct CodexTurn {
    minute: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    /// The prompt came from `event_msg/user_message`, which wins over the
    /// turn's `response_item` user text.
    #[serde(default)]
    from_user_message: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    version: u32,
    /// File path -> byte offset already folded.
    #[serde(default)]
    files: BTreeMap<String, u64>,
    #[serde(default)]
    sessions: BTreeMap<String, SessionAgg>,
    /// Finding ids tripped as of the last run.
    #[serde(default)]
    active: BTreeSet<String>,
    /// Consecutive `degraded`/`unknown` runs, for the PRIN-5 self-blind
    /// alert. Resets to 0 the first run evidence is read cleanly again.
    // trace:TASK-1473 | ai:claude
    #[serde(default)]
    consecutive_blind: u64,
    /// When the last run finished, and its verdict. Read by the night-shift
    /// tick's budget-evidence guard: an old or blind run is not evidence.
    // trace:STORY-1218 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_run_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_verdict: Option<String>,
    /// Whether the last run read a Codex sessions tree (`codex-sessions`
    /// source `available`). The budget-evidence guard claims Codex spend is
    /// measured only when this is true.
    // trace:TASK-2731 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_codex_available: Option<bool>,
    /// Codex session file -> its session id when it is this project's,
    /// `None` when its `session_meta` cwd is another project's. Holds only
    /// files seen in the last run, so it never grows with `~/.codex`.
    // trace:BUG-2391 | ai:claude
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    codex_scope: BTreeMap<String, Option<String>>,
}

fn load_state(path: Option<&Path>) -> State {
    path.and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<State>(&s).ok())
        .filter(|s| s.version == STATE_VERSION)
        .unwrap_or_default()
}

fn save_state(path: Option<&Path>, state: &State) {
    let Some(path) = path else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(body) = serde_json::to_string(state) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, body).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }
}

#[derive(Deserialize, Default)]
struct Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

/// One content block. A tool call's `input` is deliberately not a field, so
/// serde skips it unparsed: it can be a whole file.
#[derive(Deserialize, Default)]
struct Block {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
    name: Option<String>,
}

/// Message content: a plain string (a prompt) or a list of blocks.
#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Deserialize, Default)]
struct Message {
    id: Option<String>,
    stop_reason: Option<String>,
    usage: Option<Usage>,
    content: Option<Content>,
}

#[derive(Deserialize, Default)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    subtype: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "sessionId")]
    session_camel: Option<String>,
    session_id: Option<String>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    #[serde(rename = "promptSource")]
    prompt_source: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    message: Option<Message>,
    cron: Option<String>,
    prompt: Option<String>,
}

/// Which log format a file holds, and for Codex the session it belongs to
/// (its `session_meta` sits on the first line, which a resumed read skips).
// trace:BUG-2391 | ai:claude
#[derive(Clone, Copy)]
enum LogKind<'a> {
    Claude,
    Codex { session: &'a str },
}

/// One Codex rollout line: `{timestamp, type, payload}`. Only the fields the
/// rules read; everything else is skipped unparsed.
// trace:BUG-2391 | ai:claude
#[derive(Deserialize, Default)]
struct CodexLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    payload: Option<CodexPayload>,
}

#[derive(Deserialize, Default)]
struct CodexPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    /// `user_message` text.
    message: Option<serde_json::Value>,
    /// `task_complete` final reply; `null` for a tool-only turn.
    last_agent_message: Option<String>,
    /// `response_item` message role.
    role: Option<String>,
    /// `response_item` message content parts.
    content: Option<serde_json::Value>,
    /// `token_count` usage.
    info: Option<CodexInfo>,
}

#[derive(Deserialize, Default)]
struct CodexInfo {
    last_token_usage: Option<CodexUsage>,
    total_token_usage: Option<CodexUsage>,
}

/// Codex's `input_tokens` already includes `cached_input_tokens`, and
/// `output_tokens` includes reasoning.
#[derive(Deserialize, Default)]
struct CodexUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

/// First-line `session_meta`: which project a Codex session file is.
#[derive(Deserialize)]
struct CodexMeta {
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<CodexMetaPayload>,
}

#[derive(Deserialize)]
struct CodexMetaPayload {
    id: Option<String>,
    session_id: Option<String>,
    cwd: Option<String>,
}

/// `Some(Some(id))` when `path` is a session of a project under `roots`,
/// `Some(None)` when it is another project's (or carries no cwd), `None`
/// when its first line is still being written (decide on a later run).
// trace:BUG-2391 | ai:claude
fn codex_session_scope(path: &Path, roots: &[PathBuf]) -> Option<Option<String>> {
    let meta = codex_rollout_meta(path)?;
    Some(meta.and_then(|(id, cwd)| roots.iter().any(|r| cwd.starts_with(r)).then_some(id)))
}

/// `Some(Some((session id, cwd)))` from a Codex rollout's first-line
/// `session_meta`; `Some(None)` when that line names no cwd or is not a
/// `session_meta`; `None` while the first line is still being written.
// trace:BUG-2391 | ai:claude
// trace:BUG-2396 | ai:claude — shared with `aida status`'s Codex section.
pub(crate) fn codex_rollout_meta(path: &Path) -> Option<Option<(String, PathBuf)>> {
    use std::io::Read;
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file).take(MAX_LINE_BYTES as u64 + 1);
    let mut buf = Vec::new();
    reader.read_until(b'\n', &mut buf).ok()?;
    if buf.last() != Some(&b'\n') {
        // Over the line cap is never going to parse: not attributable.
        return (buf.len() > MAX_LINE_BYTES).then_some(None);
    }
    let Ok(meta) = serde_json::from_slice::<CodexMeta>(&buf) else {
        return Some(None);
    };
    let Some(payload) = meta
        .payload
        .filter(|_| meta.kind.as_deref() == Some("session_meta"))
    else {
        return Some(None);
    };
    let Some(cwd) = payload.cwd.map(PathBuf::from) else {
        return Some(None);
    };
    let id = payload.session_id.or(payload.id).unwrap_or_else(|| {
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
    });
    Some(Some((id, cwd)))
}

/// Byte gate for Codex lines: only the event kinds the rules read, plus
/// user-role messages (a headless `codex exec` turn carries its prompt only
/// there).
// trace:BUG-2391 | ai:claude
fn codex_worth_parsing(line: &[u8]) -> bool {
    static TYPE_TAG: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
    TYPE_TAG
        .get_or_init(|| {
            regex::bytes::Regex::new(
                r#""type":"(token_count|user_message|task_started|task_complete|compacted)"|"role":"user""#,
            )
            .expect("static regex")
        })
        .is_match(line)
}

/// Fold one Codex line into `session`'s aggregates. Codex lines all carry a
/// timestamp; a line without one is skipped rather than guessed.
// trace:BUG-2391 | ai:claude
fn fold_codex_line(
    line: &CodexLine,
    session: &str,
    policy: &WatchdogPolicy,
    day_start: DateTime<Utc>,
    sessions: &mut BTreeMap<String, SessionAgg>,
) {
    let Some(ts) = line
        .timestamp
        .as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
    else {
        return;
    };
    if ts < day_start {
        return;
    }
    let s = sessions.entry(session.to_string()).or_default();
    s.timed = true;
    s.last_written_at = Some(s.last_written_at.map_or(ts, |prev| prev.max(ts)));
    let minute = minute_of(ts);
    s.last_activity_minute = Some(s.last_activity_minute.unwrap_or(minute).max(minute));
    if line.kind.as_deref() == Some("compacted") {
        s.minutes.entry(minute).or_default().compactions += 1;
        return;
    }
    let Some(p) = &line.payload else { return };
    if line.kind.as_deref() == Some("response_item") {
        // A headless `codex exec` turn emits no `user_message`: its prompt
        // is the turn's last user-role text (earlier ones are injected
        // context). A `user_message`, when present, is authoritative.
        if p.kind.as_deref() == Some("message") && p.role.as_deref() == Some("user") {
            let text = codex_user_text(p.content.as_ref());
            if let Some(turn) = s.codex_turn.as_mut() {
                if !turn.from_user_message && !text.trim().is_empty() {
                    set_turn_prompt(&mut s.prompts, turn, prompt_hash(&text));
                }
            }
        }
        return;
    }
    if line.kind.as_deref() != Some("event_msg") {
        return;
    }
    match p.kind.as_deref() {
        Some("task_started") => {
            // One wake per turn, interactive or headless.
            s.minutes.entry(minute).or_default().wakes += 1;
            s.codex_turn = Some(CodexTurn {
                minute,
                ..Default::default()
            });
        }
        Some("token_count") => {
            let Some(info) = &p.info else { return };
            let Some(last) = &info.last_token_usage else {
                return;
            };
            // Codex re-emits an unchanged checkpoint (e.g. a rate-limit
            // update): the cumulative total names the call.
            let key = info
                .total_token_usage
                .as_ref()
                .map(|t| format!("codex-total:{}", t.total_tokens));
            if key.is_some() && key == s.last_msg {
                return;
            }
            s.last_msg = key;
            let b = s.minutes.entry(minute).or_default();
            b.calls += 1;
            b.tokens += last.input_tokens + last.output_tokens;
            let at = ts.timestamp().max(0) as u64;
            if at >= b.last_ctx_ts {
                b.last_ctx_ts = at;
                b.last_ctx = last.input_tokens;
            }
        }
        Some("user_message") => {
            let text = match &p.message {
                Some(serde_json::Value::String(t)) => t.as_str(),
                _ => "",
            };
            // Codex does not mark injected prompts, so every prompt counts
            // toward the repeat rule; a human retyping one prompt 60 times
            // an hour is not an ordinary seat either.
            match s.codex_turn.as_mut() {
                // The turn's wake was counted at `task_started`.
                Some(turn) if !turn.from_user_message => {
                    turn.from_user_message = true;
                    set_turn_prompt(&mut s.prompts, turn, prompt_hash(text));
                }
                Some(_) => {}
                // An older Codex without `task_started`: the prompt is the wake.
                None => {
                    s.minutes.entry(minute).or_default().wakes += 1;
                    *s.prompts
                        .entry(prompt_hash(text))
                        .or_default()
                        .entry(minute)
                        .or_default() += 1;
                }
            }
        }
        Some("task_complete") => {
            s.codex_turn = None;
            let b = s.minutes.entry(minute).or_default();
            b.replies += 1;
            // A `null` final message is a tool-only turn: it did work, so it
            // is a reply but not a no-op.
            if let Some(text) = p.last_agent_message.as_deref() {
                if text.trim().chars().count() <= policy.noop_reply_max_chars {
                    b.noop += 1;
                }
            }
        }
        _ => {}
    }
}

/// Concatenated `input_text` parts of a Codex user-role message.
// trace:BUG-2391 | ai:claude
fn codex_user_text(content: Option<&serde_json::Value>) -> String {
    let Some(serde_json::Value::Array(parts)) = content else {
        return String::new();
    };
    parts
        .iter()
        .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("input_text"))
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Record `hash` as `turn`'s prompt at the turn's minute, retracting any
/// prompt recorded for it earlier so one turn counts once.
// trace:BUG-2391 | ai:claude
fn set_turn_prompt(
    prompts: &mut BTreeMap<String, BTreeMap<i64, u32>>,
    turn: &mut CodexTurn,
    hash: String,
) {
    if turn.prompt.as_deref() == Some(hash.as_str()) {
        return;
    }
    if let Some(old) = turn.prompt.take() {
        if let Some(per_minute) = prompts.get_mut(&old) {
            if let Some(n) = per_minute.get_mut(&turn.minute) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    per_minute.remove(&turn.minute);
                }
            }
            if per_minute.is_empty() {
                prompts.remove(&old);
            }
        }
    }
    *prompts
        .entry(hash.clone())
        .or_default()
        .entry(turn.minute)
        .or_default() += 1;
    turn.prompt = Some(hash);
}

/// Short, content-free key for an injected prompt: a hash of its collapsed
/// leading text, so the same tick with a different trailing timestamp keys
/// together and the text itself is never stored or reported.
/// Cross-session messages use their sender and full body.
// trace:BUG-2965 | ai:codex
fn prompt_hash(text: &str) -> String {
    let short_hash = |digest: sha2::digest::Output<Sha256>| {
        digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
    };
    if let Some(digest) = peer_message_digest(text) {
        return short_hash(digest);
    }
    let collapsed: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect();
    short_hash(Sha256::digest(collapsed.as_bytes()))
}

fn peer_message_digest(text: &str) -> Option<sha2::digest::Output<Sha256>> {
    let envelope = text.trim().strip_prefix("<cross-session-message ")?;
    let (attributes, body) = envelope.split_once(">\n")?;
    let (sender, _) = attributes
        .strip_prefix("from=\"")
        .or_else(|| attributes.strip_prefix("from-session=\""))?
        .split_once('"')?;
    let body = body.strip_suffix("\n</cross-session-message>")?;
    (!sender.is_empty()).then(|| {
        Sha256::new()
            .chain_update(b"cross-session-message\0")
            .chain_update(sender)
            .chain_update([0])
            .chain_update(body)
            .finalize()
    })
}

/// Rough interval of a 5-field cron expression's minute field, when the hour
/// field is `*`. `None` when the cadence cannot be read cheaply.
fn cron_interval_minutes(cron: &str) -> Option<u64> {
    let fields: Vec<&str> = cron.split_whitespace().collect();
    if fields.len() < 5 || fields[1] != "*" {
        return None;
    }
    let minute = fields[0];
    if minute == "*" {
        return Some(1);
    }
    if let Some(step) = minute.strip_prefix("*/") {
        return step.parse().ok().filter(|s| *s > 0);
    }
    let n = minute.split(',').count() as u64;
    (n > 0).then(|| 60 / n)
}

fn mentions_mailbox(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("mailbox") || t.contains("inbox") || t.contains("mail tick")
}

fn text_of(content: &Content) -> Option<String> {
    match content {
        Content::Text(s) => Some(s.clone()),
        Content::Blocks(items) => {
            if items
                .iter()
                .any(|i| i.kind.as_deref() == Some("tool_result"))
            {
                return None;
            }
            let parts: Vec<&str> = items
                .iter()
                .filter(|i| i.kind.as_deref() == Some("text"))
                .filter_map(|i| i.text.as_deref())
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
    }
}

/// Cheap byte-level gate before any JSON parse: only assistant, user and
/// system lines carry evidence, and a user line carrying a tool result (the
/// bulk of a transcript's bytes) is never a wake.
fn worth_parsing(line: &[u8]) -> bool {
    // One SIMD-accelerated pass (regex's literal prefilter) rather than a
    // byte-window compare per needle: tool-result lines run to megabytes.
    static TYPE_TAG: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
    let re = TYPE_TAG.get_or_init(|| {
        regex::bytes::Regex::new(r#""type":"(assistant|system|user|tool_result)""#)
            .expect("static regex")
    });
    let (mut user, mut tool_result) = (false, false);
    for cap in re.captures_iter(line) {
        match &cap[1] {
            b"assistant" | b"system" => return true,
            b"user" => user = true,
            _ => tool_result = true,
        }
    }
    user && !tool_result
}

fn minute_of(t: DateTime<Utc>) -> i64 {
    t.timestamp().div_euclid(60)
}

fn file_mtime(path: &Path) -> Option<DateTime<Utc>> {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(DateTime::<Utc>::from)
}

pub(crate) fn walk_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            walk_jsonl(&path, out);
        } else if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

struct Budget {
    started: Instant,
    bytes: u64,
    partial: bool,
}

impl Budget {
    fn exhausted(&mut self, policy: &WatchdogPolicy) -> bool {
        if self.bytes >= policy.max_total_bytes
            || self.started.elapsed().as_millis() as u64 >= policy.time_budget_ms
        {
            self.partial = true;
        }
        self.partial
    }
}

/// Fold one parsed line into the aggregates. `untimed_minute` is where a line
/// without a timestamp lands (the file's mtime minute).
fn fold_line(
    line: &Line,
    raw: &[u8],
    fallback_session: &str,
    policy: &WatchdogPolicy,
    day_start: DateTime<Utc>,
    untimed_minute: i64,
    file_mtime: Option<DateTime<Utc>>,
    sessions: &mut BTreeMap<String, SessionAgg>,
) {
    let ts = line
        .timestamp
        .as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc));
    if ts.is_some_and(|t| t < day_start) {
        return;
    }
    let sid = line
        .session_camel
        .clone()
        .or_else(|| line.session_id.clone())
        .unwrap_or_else(|| fallback_session.to_string());
    let s = sessions.entry(sid).or_default();
    // trace:BUG-1962 | ai:antigravity
    if let Some(t) = ts {
        s.timed = true;
        s.last_written_at = Some(s.last_written_at.map_or(t, |prev| prev.max(t)));
    } else if let Some(mtime) = file_mtime {
        s.last_written_at = Some(s.last_written_at.map_or(mtime, |prev| prev.max(mtime)));
    }
    let minute = ts.map(minute_of).unwrap_or(untimed_minute);
    if ts.is_some() {
        s.last_activity_minute = Some(s.last_activity_minute.unwrap_or(minute).max(minute));
    }
    match line.kind.as_deref() {
        Some("assistant") => {
            let Some(msg) = &line.message else { return };
            if let Some(u) = &msg.usage {
                let fresh = msg.id.is_none() || msg.id != s.last_msg;
                if fresh {
                    s.last_msg = msg.id.clone();
                    let context =
                        u.input_tokens + u.cache_read_input_tokens + u.cache_creation_input_tokens;
                    let b = s.minutes.entry(minute).or_default();
                    b.calls += 1;
                    b.tokens += context + u.output_tokens;
                    let at = ts.map(|t| t.timestamp().max(0) as u64).unwrap_or(0);
                    if at >= b.last_ctx_ts {
                        b.last_ctx_ts = at;
                        b.last_ctx = context;
                    }
                }
            }
            let (Some(_), Some(Content::Blocks(items))) = (ts, &msg.content) else {
                return;
            };
            for item in items {
                match item.kind.as_deref() {
                    Some("text") if msg.stop_reason.as_deref() == Some("end_turn") => {
                        let text = item.text.as_deref().unwrap_or("");
                        let b = s.minutes.entry(minute).or_default();
                        b.replies += 1;
                        if text.trim().chars().count() <= policy.noop_reply_max_chars {
                            b.noop += 1;
                        }
                    }
                    Some("tool_use") => {
                        let name = item.name.as_deref().unwrap_or("");
                        // The input was skipped unparsed; the raw line holds
                        // it, and a poll prompt names the mailbox.
                        if matches!(name, "CronCreate" | "ScheduleWakeup")
                            && mentions_mailbox(&String::from_utf8_lossy(raw))
                        {
                            s.minutes.entry(minute).or_default().polls += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        Some("user") => {
            let (Some(_), Some(msg)) = (ts, &line.message) else {
                return;
            };
            if line.is_sidechain == Some(true) {
                return;
            }
            let Some(text) = msg.content.as_ref().and_then(text_of) else {
                return;
            };
            s.minutes.entry(minute).or_default().wakes += 1;
            let injected = line.is_meta == Some(true)
                || matches!(line.prompt_source.as_deref(), Some(src) if src != "typed" && src != "queued");
            if injected {
                *s.prompts
                    .entry(prompt_hash(&text))
                    .or_default()
                    .entry(minute)
                    .or_default() += 1;
            } else if text.trim_start().starts_with("/loop") && mentions_mailbox(&text) {
                s.minutes.entry(minute).or_default().polls += 1;
            }
        }
        Some("system") => {
            if ts.is_none() {
                return;
            }
            match line.subtype.as_deref() {
                Some("compact_boundary") => s.minutes.entry(minute).or_default().compactions += 1,
                Some("scheduled_task_fire") => {
                    let prompt = line.prompt.as_deref().unwrap_or("");
                    if let Some(mins) = line.cron.as_deref().and_then(cron_interval_minutes) {
                        s.declared.insert(prompt_hash(prompt), mins);
                    }
                    if mentions_mailbox(prompt) {
                        s.minutes.entry(minute).or_default().polls += 1;
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Fold `path` from `start` (or a bounded tail on first sight) up to the
/// last complete line, or until the run's budget is spent. Returns the byte
/// offset reached — the next run resumes exactly there.
fn scan_file(
    path: &Path,
    kind: LogKind<'_>,
    start: Option<u64>,
    policy: &WatchdogPolicy,
    day_start: DateTime<Utc>,
    sessions: &mut BTreeMap<String, SessionAgg>,
    budget: &mut Budget,
) -> std::io::Result<u64> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let (mut offset, skip_partial) = match start {
        Some(w) if w <= len => (w, false),
        // Shrunk below the recorded offset: rewritten, start over.
        Some(_) => (0, false),
        None if len > policy.max_bytes_per_file => (len - policy.max_bytes_per_file, true),
        None => (0, false),
    };
    if offset == len {
        return Ok(offset);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut buf = Vec::new();
    if skip_partial {
        offset += reader.read_until(b'\n', &mut buf)? as u64;
    }
    let fallback = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let mtime = file_mtime(path);
    let untimed_minute = mtime.map(minute_of).unwrap_or(0);
    loop {
        if budget.exhausted(policy) {
            break;
        }
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        // EOF, or a line still being written: stop before it.
        if n == 0 || buf.last() != Some(&b'\n') {
            break;
        }
        budget.bytes += n as u64;
        offset += n as u64;
        if n > MAX_LINE_BYTES {
            continue;
        }
        // trace:BUG-2391 | ai:claude
        if let LogKind::Codex { session } = kind {
            if codex_worth_parsing(&buf) {
                if let Ok(line) = serde_json::from_slice::<CodexLine>(&buf) {
                    fold_codex_line(&line, session, policy, day_start, sessions);
                }
            }
            continue;
        }
        if !worth_parsing(&buf) {
            continue;
        }
        if let Ok(line) = serde_json::from_slice::<Line>(&buf) {
            fold_line(
                &line,
                &buf,
                &fallback,
                policy,
                day_start,
                untimed_minute,
                mtime,
                sessions,
            );
        }
    }
    Ok(offset)
}

fn fmt_tokens(n: u64) -> String {
    match n {
        n if n >= 1_000_000_000 => format!("{:.2}B", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.0}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

/// Drop everything older than the trailing day.
fn prune(sessions: &mut BTreeMap<String, SessionAgg>, day_start_minute: i64) {
    for s in sessions.values_mut() {
        s.minutes = s.minutes.split_off(&day_start_minute);
        for per_minute in s.prompts.values_mut() {
            *per_minute = per_minute.split_off(&day_start_minute);
        }
        s.prompts.retain(|_, m| !m.is_empty());
    }
    sessions.retain(|_, s| !s.minutes.is_empty() || !s.prompts.is_empty());
}

// trace:BUG-1962 | ai:antigravity
fn format_age(from: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let delta = now.signed_duration_since(from);
    let secs = delta.num_seconds();
    if secs < 0 {
        return "just now".to_string();
    }
    if secs < 60 {
        return format!("{}s ago", secs);
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{}m ago", mins);
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{}h ago", hours);
    }
    let days = hours / 24;
    format!("{}d ago", days)
}

// trace:BUG-1962 | ai:antigravity
fn session_last_write(s: &SessionAgg) -> Option<DateTime<Utc>> {
    s.last_written_at.or_else(|| {
        s.minutes
            .keys()
            .next_back()
            .and_then(|m| Utc.timestamp_opt(m * 60, 0).single())
    })
}

/// Every rule currently tripped, as (id, summary, action).
fn judge(
    project_label: &str,
    sessions: &BTreeMap<String, SessionAgg>,
    policy: &WatchdogPolicy,
    now: DateTime<Utc>,
    seats: &HashMap<String, SeatInfo>,
) -> Vec<DoctorFinding> {
    let now_minute = minute_of(now);
    let window_start = now_minute - policy.window_minutes + 1;
    let day_start = now_minute - DAY_MINUTES + 1;
    let window_label = format!(
        "{}m window ending {}",
        policy.window_minutes,
        now.format("%Y-%m-%dT%H:%MZ")
    );
    let mut findings = Vec::new();
    let mut day_tokens: u64 = 0;
    for (sid, s) in sessions {
        day_tokens += s
            .minutes
            .range(day_start..=now_minute)
            .map(|(_, b)| b.tokens)
            .sum::<u64>();
        if !s.timed {
            continue;
        }
        // trace:BUG-1962 | ai:antigravity
        let last_write_label = match session_last_write(s) {
            Some(t) => format!(", transcript last written {}", format_age(t, now)),
            None => String::new(),
        };
        let who = match seats.get(sid) {
            Some(info) => format!(
                "session {sid} (seat {}{}{last_write_label}) in {project_label}",
                info.seat,
                info.pid.map(|p| format!(", pid {p}")).unwrap_or_default()
            ),
            None => format!("session {sid} (seat unresolved{last_write_label}) in {project_label}"),
        };
        let mut push = |rule: &str, summary: String, action: &str| {
            findings.push(DoctorFinding {
                category: CATEGORY.to_string(),
                id: format!("{rule}:{sid}"),
                summary: format!("{rule}: {who}: {summary}"),
                action: action.to_string(),
                safe_heal: false,
            });
        };
        let window: Vec<&Bucket> = s
            .minutes
            .range(window_start..=now_minute)
            .map(|(_, b)| b)
            .collect();
        let sum = |f: fn(&Bucket) -> u64| window.iter().map(|b| f(b)).sum::<u64>();

        let wakes = sum(|b| b.wakes as u64);
        if wakes > policy.max_wakes_per_hour {
            push(
                "wake-rate",
                format!(
                    "{wakes} wakes in the {window_label} (threshold {})",
                    policy.max_wakes_per_hour
                ),
                "find what is waking this seat (a cron, loop or tick) and stop it",
            );
        }
        let tokens = sum(|b| b.tokens);
        if tokens > policy.max_tokens_per_hour {
            push(
                "token-rate",
                format!(
                    "{} tokens over {} calls in the {window_label} (threshold {})",
                    fmt_tokens(tokens),
                    sum(|b| b.calls as u64),
                    fmt_tokens(policy.max_tokens_per_hour)
                ),
                "stop or restart the seat; it is spending far faster than an ordinary working seat",
            );
        }
        for (hash, per_minute) in &s.prompts {
            let count: u64 = per_minute
                .range(window_start..=now_minute)
                .map(|(_, n)| *n as u64)
                .sum();
            let declared = s.declared.get(hash).copied();
            let expected = declared.map(|m| (policy.window_minutes as u64 / m.max(1)).max(1));
            let over_declared = expected.is_some_and(|e| count > e * 2 + 1);
            if count > policy.max_repeated_prompts_per_hour || over_declared {
                let declared_note = match (declared, expected) {
                    (Some(m), Some(e)) => format!(", declared every {m}m so ~{e} expected"),
                    _ => String::new(),
                };
                push(
                    "repeated-prompt",
                    format!(
                        "injected prompt #{hash} fired {count} times in the {window_label} (threshold {}{declared_note})",
                        policy.max_repeated_prompts_per_hour
                    ),
                    "delete the cron/loop that injects this prompt; mail reaches a seat through hooks, not model-side polling",
                );
            }
        }
        let replies = sum(|b| b.replies as u64);
        let noop = sum(|b| b.noop as u64);
        if replies >= policy.idle_min_replies && noop * 100 > policy.max_idle_ratio_pct * replies {
            push(
                "idle-ratio",
                format!(
                    "{noop} of {replies} replies ({}%) were no-ops in the {window_label} (threshold {}%)",
                    noop * 100 / replies.max(1),
                    policy.max_idle_ratio_pct
                ),
                "the seat is being woken with nothing to do; stop the tick that wakes it",
            );
        }
        if policy.restart_context_tokens > 0 {
            if let Some(latest) = window
                .iter()
                .filter(|b| b.calls > 0)
                .max_by_key(|b| b.last_ctx_ts)
                .filter(|b| b.last_ctx > policy.restart_context_tokens)
            {
                push(
                    "restart-recommended",
                    format!(
                        "per-call context is {} (ceiling {}, `[watchdog] restart_context_tokens`)",
                        fmt_tokens(latest.last_ctx),
                        fmt_tokens(policy.restart_context_tokens)
                    ),
                    "run /aida-handoff in that seat, then start a fresh session",
                );
            }
        }
        let compactions: u64 = s
            .minutes
            .range(day_start..=now_minute)
            .map(|(_, b)| b.compactions as u64)
            .sum();
        if compactions > policy.max_compactions_per_day {
            push(
                "compactions",
                format!(
                    "{compactions} auto-compactions in the last 24h (threshold {})",
                    policy.max_compactions_per_day
                ),
                "run /aida-handoff in that seat, then start a fresh session",
            );
        }
        // A setup is session-scoped: silence past the policy window or a
        // known dead holder must clear it, even without a CronDelete. Old
        // caches lack last_activity_minute, so use their latest bucket.
        // Unregistered sessions retain recent transcript evidence as fallback.
        // Future-stamped activity counts as recent (fail closed): the value is
        // a running max, so one skewed line must not hide a live poll.
        // trace:BUG-2120 | ai:codex
        // trace:BUG-2120 | ai:claude
        let recent = s
            .last_activity_minute
            .or_else(|| s.minutes.last_key_value().map(|(minute, _)| *minute))
            .is_some_and(|minute| minute >= window_start);
        let holder_alive = seats
            .get(sid)
            .and_then(|info| info.pid)
            .is_none_or(aida_core::liveness::pid_is_alive);
        if let Some((minute, _)) = s
            .minutes
            .range(day_start..=now_minute)
            .rev()
            .find(|(_, b)| b.polls > 0)
            .filter(|_| recent && holder_alive)
        {
            let at = Utc
                .timestamp_opt(minute * 60, 0)
                .single()
                .map(|t| t.format("%Y-%m-%dT%H:%MZ").to_string())
                .unwrap_or_default();
            push(
                "mail-poll-setup",
                format!("a model-side mailbox poll was active at {at}"),
                "delete the cron/loop in that seat; unread mail reaches a seat through the prompt hook",
            );
        }
    }

    let alert_at = policy.daily_token_budget / 100 * policy.budget_alert_pct;
    if day_tokens > 0 && day_tokens >= alert_at {
        findings.push(DoctorFinding {
            category: CATEGORY.to_string(),
            id: "daily-budget".to_string(),
            summary: format!(
                "daily-budget: {project_label} spent {} tokens in the last 24h, {}% of the {} budget (alert at {}%)",
                fmt_tokens(day_tokens),
                day_tokens.saturating_mul(100) / policy.daily_token_budget.max(1),
                fmt_tokens(policy.daily_token_budget),
                policy.budget_alert_pct
            ),
            action: "find the session carrying the spend before the budget is gone".to_string(),
            safe_heal: false,
        });
    }
    findings.sort_by(|a, b| a.id.cmp(&b.id));
    findings
}

/// Run the watchdog once: fold new bytes into the persisted aggregates,
/// judge the trailing window, and report only rules that newly crossed.
// trace:STORY-1462 | ai:claude
pub(crate) fn scan(
    project_label: &str,
    sources: &Sources,
    policy: &WatchdogPolicy,
    now: DateTime<Utc>,
    seats: &HashMap<String, SeatInfo>,
) -> (Vec<DoctorFinding>, Coverage) {
    let day_start = now - Duration::minutes(DAY_MINUTES);
    let mut coverage = Coverage::default();
    let mut budget = Budget {
        started: Instant::now(),
        bytes: 0,
        partial: false,
    };
    let mut state = load_state(sources.state_path.as_deref());
    // Offsets of files this run does not visit (budget-cut, or quiet for a
    // day) carry forward; only files that no longer exist are dropped.
    state.files.retain(|p, _| Path::new(p).exists());

    let groups = [
        ("claude-transcripts", &sources.transcript_dirs),
        ("headless-logs", &sources.headless_dirs),
    ];
    let mut absent_worktree_slugs = 0usize;
    for (label, dirs) in groups {
        for (i, dir) in dirs.iter().enumerate() {
            if !dir.is_dir() {
                // Most worktrees never host a session of their own; only the
                // project root's slug being absent is worth its own line.
                if label == "claude-transcripts" && i > 0 {
                    absent_worktree_slugs += 1;
                } else {
                    coverage.sources.push(SourceStatus {
                        source: label.to_string(),
                        path: dir.display().to_string(),
                        state: "unavailable".into(),
                        detail: "directory not present".into(),
                    });
                }
                continue;
            }
            let mut files = Vec::new();
            walk_jsonl(dir, &mut files);
            files.sort();
            let mut read = 0usize;
            for file in files {
                if file_mtime(&file).is_none_or(|m| m < day_start) {
                    continue;
                }
                if budget.exhausted(policy) {
                    break;
                }
                let key = file.display().to_string();
                let start = state.files.get(&key).copied();
                if let Ok(offset) = scan_file(
                    &file,
                    LogKind::Claude,
                    start,
                    policy,
                    day_start,
                    &mut state.sessions,
                    &mut budget,
                ) {
                    if start != Some(offset) {
                        read += 1;
                    }
                    state.files.insert(key, offset);
                }
            }
            coverage.files_scanned += read;
            coverage.sources.push(SourceStatus {
                source: label.to_string(),
                path: dir.display().to_string(),
                state: "available".into(),
                detail: format!("{read} file(s) with new bytes"),
            });
        }
    }
    if absent_worktree_slugs > 0 {
        coverage.sources.push(SourceStatus {
            source: "claude-transcripts".into(),
            path: "(worktree slugs)".into(),
            state: "unavailable".into(),
            detail: format!("{absent_worktree_slugs} worktree(s) have no transcript directory"),
        });
    }
    coverage.sources.push(SourceStatus {
        source: "usage-jsonl".into(),
        path: "~/.aida/usage.jsonl".into(),
        state: "not-read".into(),
        detail: "machine-global and carries no session id, so it cannot attribute a rate to a seat"
            .into(),
    });
    // Codex: one machine-global tree, kept to this project's sessions by the
    // first-line cwd. Only files touched in the last day are opened, and a
    // file's scope is decided once and carried in the state.
    // trace:BUG-2391 | ai:claude
    let mut codex_scope = BTreeMap::new();
    for dir in &sources.codex_dirs {
        if !dir.is_dir() {
            coverage.sources.push(SourceStatus {
                source: "codex-sessions".into(),
                path: dir.display().to_string(),
                state: "unavailable".into(),
                detail: "directory not present".into(),
            });
            continue;
        }
        let mut files = Vec::new();
        walk_jsonl(dir, &mut files);
        files.sort();
        let (mut read, mut in_project) = (0usize, 0usize);
        for file in files {
            if file_mtime(&file).is_none_or(|m| m < day_start) {
                continue;
            }
            if budget.exhausted(policy) {
                break;
            }
            let key = file.display().to_string();
            let scope = match state.codex_scope.get(&key) {
                Some(known) => known.clone(),
                None => match codex_session_scope(&file, &sources.codex_roots) {
                    Some(decided) => decided,
                    None => continue,
                },
            };
            codex_scope.insert(key.clone(), scope.clone());
            let Some(session) = scope else { continue };
            in_project += 1;
            let start = state.files.get(&key).copied();
            if let Ok(offset) = scan_file(
                &file,
                LogKind::Codex { session: &session },
                start,
                policy,
                day_start,
                &mut state.sessions,
                &mut budget,
            ) {
                if start != Some(offset) {
                    read += 1;
                }
                state.files.insert(key, offset);
            }
        }
        coverage.files_scanned += read;
        coverage.sources.push(SourceStatus {
            source: "codex-sessions".into(),
            path: dir.display().to_string(),
            state: "available".into(),
            detail: format!(
                "{read} file(s) with new bytes; {in_project} session file(s) of this project active in the last 24h"
            ),
        });
    }
    state.codex_scope = codex_scope;

    prune(&mut state.sessions, minute_of(day_start));
    let tripped = judge(project_label, &state.sessions, policy, now, seats);
    let mut tripped_ids: BTreeSet<String> = tripped.iter().map(|f| f.id.clone()).collect();
    let mut findings: Vec<DoctorFinding> = tripped
        .into_iter()
        .filter(|f| !state.active.contains(&f.id))
        .collect();

    coverage.bytes_read = budget.bytes;
    coverage.partial = budget.partial;
    coverage.sessions = state.sessions.len();
    coverage.sessions_timing_unknown = state.sessions.values().filter(|s| !s.timed).count();
    coverage.elapsed_ms = budget.started.elapsed().as_millis() as u64;
    let any_available = coverage.sources.iter().any(|s| s.state == "available");
    let verdict = if !any_available {
        "unknown"
    } else if !tripped_ids.is_empty() {
        "tripped"
    } else if budget.partial {
        "degraded"
    } else {
        "ok"
    };

    // PRIN-5: a watchdog that stays degraded/blind indefinitely never pages
    // anyone — the findings it would raise are exactly what it stopped
    // seeing. Track a persisted consecutive-run streak and raise ONE
    // deduped alert once it crosses `blind_alert_after`, reusing the same
    // once-per-crossing `active` dedup as every other rule: it fires once,
    // not every run, and clears itself the first run evidence is read
    // cleanly again (verdict `ok` or `tripped`).
    // trace:TASK-1473 | ai:claude
    state.consecutive_blind = if verdict == "degraded" || verdict == "unknown" {
        state.consecutive_blind.saturating_add(1)
    } else {
        0
    };
    if policy.blind_alert_after > 0 && state.consecutive_blind >= policy.blind_alert_after {
        let id = "watchdog-blind".to_string();
        tripped_ids.insert(id.clone());
        if !state.active.contains(&id) {
            findings.push(DoctorFinding {
                category: CATEGORY.to_string(),
                id: id.clone(),
                summary: format!(
                    "watchdog-blind: the runaway-seat watchdog itself has been {verdict} for {} consecutive run(s) (threshold {}) — it may not be seeing anything",
                    state.consecutive_blind, policy.blind_alert_after
                ),
                action: "run `aida doctor check runaway-seats` interactively and read the evidence block below it; a persistently unavailable or budget-cut source usually means a missing transcript directory or a budget too small for this project's log volume".to_string(),
                safe_heal: false,
            });
        }
    }

    // trace:BUG-1962 | ai:antigravity
    coverage.still_tripped = tripped_ids.intersection(&state.active).cloned().collect();
    // A budget-cut run judged incomplete aggregates: never let it clear a
    // rule (that would re-alert on the next complete run).
    state.active = if budget.partial {
        state.active.union(&tripped_ids).cloned().collect()
    } else {
        tripped_ids.clone()
    };
    state.version = STATE_VERSION;
    // trace:STORY-1218 | ai:claude
    state.last_run_at = Some(now);
    state.last_verdict = Some(verdict.to_string());
    // trace:TASK-2731 | ai:claude
    state.last_codex_available = Some(
        coverage
            .sources
            .iter()
            .any(|s| s.source == "codex-sessions" && s.state == "available"),
    );
    save_state(sources.state_path.as_deref(), &state);

    coverage.verdict = verdict.into();
    (findings, coverage)
}

/// What the persisted watchdog aggregates say about spend, for the
/// night-shift budget guards. Reads the state file only: no rescan, no
/// transcript read, zero tokens.
// trace:STORY-1218 | ai:claude
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BudgetEvidence {
    /// Tokens in the trailing 24h across every session the watchdog saw.
    pub(crate) spent_24h: u64,
    /// When the watchdog last ran (`None` for a state file written before
    /// this field existed).
    pub(crate) last_run_at: Option<DateTime<Utc>>,
    /// That run's verdict (`ok`, `tripped`, `degraded`, `unknown`).
    pub(crate) last_verdict: Option<String>,
    /// Whether that run could read Codex sessions; `false` for a state file
    /// written before this was recorded (unproven is not measured).
    // trace:TASK-2731 | ai:claude
    pub(crate) codex_available: bool,
}

/// `None` when the state file is missing, unreadable or of another version.
// trace:STORY-1218 | ai:claude
pub(crate) fn budget_evidence(state_path: &Path, now: DateTime<Utc>) -> Option<BudgetEvidence> {
    let body = fs::read_to_string(state_path).ok()?;
    let state = serde_json::from_str::<State>(&body)
        .ok()
        .filter(|s| s.version == STATE_VERSION)?;
    let day_start = minute_of(now - Duration::minutes(DAY_MINUTES));
    let spent_24h = state
        .sessions
        .values()
        .flat_map(|s| s.minutes.range(day_start..))
        .map(|(_, b)| b.tokens)
        .sum();
    Some(BudgetEvidence {
        spent_24h,
        last_run_at: state.last_run_at,
        last_verdict: state.last_verdict,
        codex_available: state.last_codex_available.unwrap_or(false),
    })
}

/// Text rendering of the coverage block, printed under the doctor report.
pub(crate) fn render_coverage(c: &Coverage) -> String {
    let mut out = format!(
        "runaway-seats evidence: verdict {} — {} file(s) with new bytes, {} bytes read, {} session(s), {} with unknown timing ({} ms)\n",
        c.verdict, c.files_scanned, c.bytes_read, c.sessions, c.sessions_timing_unknown, c.elapsed_ms
    );
    if c.verdict == "unknown" {
        out.push_str("  UNKNOWN: no transcript or headless log directory was readable, so no seat was judged — this is not a clean result\n");
    }
    if c.partial {
        out.push_str("  DEGRADED: the run stopped at its byte/time budget; unread bytes resume on the next run (raise `[watchdog] max_total_bytes` / `time_budget_ms` to finish sooner)\n");
    }
    // trace:BUG-1962 | ai:antigravity
    if !c.still_tripped.is_empty() {
        out.push_str(&format!(
            "  still tripped (already reported once): {}\n",
            c.still_tripped.join(", ")
        ));
    }
    for s in &c.sources {
        out.push_str(&format!(
            "  {:<11} {:<18} {} — {}\n",
            s.state, s.source, s.path, s.detail
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-09-21T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn ts(offset_secs: i64) -> String {
        (t0() + Duration::seconds(offset_secs)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    const TICK: &str = "Advisor mail tick: run `aida mailbox inbox --unread` and `aida awaiting --notice` in the repo. If nothing is unread, reply \"mail tick: quiet\".";

    /// The BUG-1589 storm shape as measured: a mail tick every 8s (~450 an
    /// hour), each answered "mail tick: quiet" on a ~580k context, ~700M
    /// tokens an hour at 3 calls per tick, plus the declared-every-10m
    /// scheduled fire and the CronCreate that set it up.
    fn storm_transcript(session: &str, start_secs: i64, ticks: i64) -> String {
        let mut out = String::new();
        let line = |v: serde_json::Value| format!("{v}\n");
        out.push_str(&line(serde_json::json!({"type":"assistant","timestamp":ts(start_secs),"sessionId":session,
            "message":{"id":format!("{session}-cron-{start_secs}"),"stop_reason":"tool_use",
            "usage":{"input_tokens":5,"cache_read_input_tokens":500000,"cache_creation_input_tokens":1000,"output_tokens":50},
            "content":[{"type":"tool_use","name":"CronCreate","input":{"cron":"7,17,27,37,47,57 * * * *","prompt":TICK}}]}})));
        for i in 0..ticks {
            let at = start_secs + 8 * i + 1;
            out.push_str(&line(serde_json::json!({"type":"system","subtype":"scheduled_task_fire","timestamp":ts(at),"sessionId":session,
                "cron":"7,17,27,37,47,57 * * * *","prompt":TICK})));
            out.push_str(&line(serde_json::json!({"type":"user","timestamp":ts(at),"sessionId":session,"isMeta":true,"promptSource":"system",
                "message":{"role":"user","content":TICK}})));
            for call in 0..3 {
                let last = call == 2;
                out.push_str(&line(serde_json::json!({"type":"assistant","timestamp":ts(at + 1 + call),"sessionId":session,
                    "message":{"id":format!("{session}-{start_secs}-{i}-{call}"),"stop_reason":if last {"end_turn"} else {"tool_use"},
                    "usage":{"input_tokens":3,"cache_read_input_tokens":518000,"cache_creation_input_tokens":2000,"output_tokens":20},
                    "content":[if last {serde_json::json!({"type":"text","text":"mail tick: quiet"})} else {serde_json::json!({"type":"tool_use","name":"Bash","input":{"command":"aida mailbox inbox --unread"}})}]}})));
            }
        }
        out
    }

    /// An ordinary lead seat at the measured 2026-09-23 peak, sustained for
    /// `hours`: 30 wakes an hour (19 of them the same injected stop-hook
    /// prompt), ~229M tokens an hour on a ~900k context, 44% short replies,
    /// and 3 compactions over the day.
    fn ordinary_transcript(session: &str, hours: i64) -> String {
        let mut out = String::new();
        let line = |v: serde_json::Value| format!("{v}\n");
        for h in 0..hours {
            let base = h * 3600;
            if h % 3 == 0 && h > 0 {
                out.push_str(&line(serde_json::json!({"type":"system","subtype":"compact_boundary","timestamp":ts(base),"sessionId":session})));
            }
            for w in 0..30 {
                let at = base + w * 115;
                let injected = w < 19;
                let prompt = if injected {
                    "Stop hook feedback: [all open specs terminal] is not yet met".to_string()
                } else {
                    format!("please take the next step {h}-{w}")
                };
                out.push_str(&line(
                    serde_json::json!({"type":"user","timestamp":ts(at),"sessionId":session,
                    "isMeta": injected, "promptSource": if injected {"system"} else {"typed"},
                    "message":{"role":"user","content":prompt}}),
                ));
                // 254 calls/h * ~902k = ~229M tokens/h.
                let calls = if w < 14 { 9 } else { 8 };
                for c in 0..calls {
                    let last = c == calls - 1;
                    let text = if w % 9 < 4 {
                        "Done."
                    } else {
                        "Implemented the change, added tests, and verified the suite passes end to end."
                    };
                    out.push_str(&line(serde_json::json!({"type":"assistant","timestamp":ts(at + 1 + c),"sessionId":session,
                        "message":{"id":format!("{session}-{h}-{w}-{c}"),"stop_reason":if last {"end_turn"} else {"tool_use"},
                        "usage":{"input_tokens":3,"cache_read_input_tokens":898000,"cache_creation_input_tokens":3000,"output_tokens":400},
                        "content":[if last {serde_json::json!({"type":"text","text":text})} else {serde_json::json!({"type":"tool_use","name":"Bash","input":{"command":"cargo test"}})}]}})));
                }
            }
        }
        out
    }

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        p
    }

    fn append(path: &Path, body: &str) {
        let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
    }

    fn sources(root: &Path) -> Sources {
        fs::create_dir_all(root.join("headless")).unwrap();
        Sources {
            transcript_dirs: vec![root.join("claude")],
            headless_dirs: vec![root.join("headless")],
            state_path: Some(root.join("state").join("state.json")),
            ..Default::default()
        }
    }

    /// The BUG-1589 storm shape as a Codex rollout: a `session_meta` naming
    /// `cwd`, then a mail tick every 8s answered "mail tick: quiet" on a
    /// ~520k context over 3 calls, each checkpoint re-emitted once unchanged
    /// (which must count once), and a compaction every 50 ticks. Each turn
    /// opens with `task_started` and carries its prompt as a user-role
    /// `response_item` plus an `event_msg/user_message`, as interactive
    /// Codex writes it.
    // trace:BUG-2391 | ai:claude
    fn codex_storm(session: &str, cwd: &Path, ticks: i64) -> String {
        codex_rollout(session, cwd, ticks, false)
    }

    /// The storm as headless `codex exec` writes it: no `user_message`; each
    /// turn's prompt is its last user-role `response_item`, after injected
    /// context that differs per turn.
    // trace:BUG-2391 | ai:claude
    fn codex_exec_storm(session: &str, cwd: &Path, ticks: i64) -> String {
        codex_rollout(session, cwd, ticks, true)
    }

    // trace:BUG-2391 | ai:claude
    fn codex_rollout(session: &str, cwd: &Path, ticks: i64, exec: bool) -> String {
        let mut out = String::new();
        let line = |v: serde_json::Value| format!("{v}\n");
        out.push_str(&line(serde_json::json!({"timestamp":ts(0),"type":"session_meta",
            "payload":{"id":session,"timestamp":ts(0),"cwd":cwd,"originator":"codex_exec","instructions":"x"}})));
        let mut total = 0u64;
        for i in 0..ticks {
            let at = 8 * i + 1;
            out.push_str(&line(serde_json::json!({"timestamp":ts(at),"type":"event_msg",
                "payload":{"type":"task_started","turn_id":format!("t{i}"),"model_context_window":272_000}})));
            if exec {
                let ctx = format!("<environment_context>turn {i}</environment_context>");
                out.push_str(&line(serde_json::json!({"timestamp":ts(at),"type":"response_item",
                    "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":ctx}]}})));
            }
            out.push_str(&line(serde_json::json!({"timestamp":ts(at),"type":"response_item",
                "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":TICK}]}})));
            if !exec {
                out.push_str(&line(
                    serde_json::json!({"timestamp":ts(at),"type":"event_msg",
                    "payload":{"type":"user_message","message":TICK,"kind":"plain"}}),
                ));
            }
            for call in 0..3 {
                total += 520_020;
                let tc = serde_json::json!({"timestamp":ts(at + 1 + call),"type":"event_msg",
                    "payload":{"type":"token_count","info":{
                        "total_token_usage":{"input_tokens":total - 20,"cached_input_tokens":0,"output_tokens":20,"total_tokens":total},
                        "last_token_usage":{"input_tokens":520_000,"cached_input_tokens":518_000,"output_tokens":20,"total_tokens":520_020}},
                        "rate_limits":null}});
                out.push_str(&line(tc.clone()));
                out.push_str(&line(tc));
            }
            out.push_str(&line(
                serde_json::json!({"timestamp":ts(at + 4),"type":"event_msg",
                "payload":{"type":"task_complete","last_agent_message":"mail tick: quiet"}}),
            ));
            if i % 50 == 49 {
                out.push_str(&line(
                    serde_json::json!({"timestamp":ts(at + 5),"type":"compacted",
                    "payload":{"message":"summary"}}),
                ));
            }
        }
        out
    }

    /// Sources reading only a Codex tree whose project root is `project`.
    // trace:BUG-2391 | ai:claude
    fn codex_sources(root: &Path, project: &Path) -> Sources {
        Sources {
            codex_dirs: vec![root.join("codex").join("sessions")],
            codex_roots: vec![project.to_path_buf()],
            state_path: Some(root.join("state").join("state.json")),
            ..Default::default()
        }
    }

    /// A Codex storm in this project trips the same rules as a Claude one;
    /// the identical storm from another project's cwd is not this project's.
    // trace:BUG-2391 | ai:claude
    #[test]
    fn codex_storm_in_project_trips_and_foreign_cwd_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let day = tmp.path().join("codex/sessions/2026/09/21");
        let src = codex_sources(tmp.path(), &project);
        write(
            &day,
            "rollout-a.jsonl",
            &codex_storm("codex-mine", &project.join("sub"), 450),
        );
        write(
            &day,
            "rollout-b.jsonl",
            &codex_storm("codex-other", &tmp.path().join("other"), 450),
        );
        // The inclusive 60m window ending at minute 59 holds every tick.
        let now = t0() + Duration::minutes(59);
        let (findings, cov) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        assert_eq!(
            rules(&findings, "codex-mine"),
            vec![
                "compactions",
                "idle-ratio",
                "repeated-prompt",
                "token-rate",
                "wake-rate"
            ]
        );
        assert!(rules(&findings, "codex-other").is_empty());
        assert_eq!(cov.verdict, "tripped");
        assert_eq!(cov.sessions, 1);
        let codex = cov
            .sources
            .iter()
            .find(|s| s.source == "codex-sessions")
            .unwrap();
        assert_eq!(codex.state, "available");
        assert!(codex.detail.contains("1 session file(s) of this project"));
        // Duplicate checkpoints count once: 450 ticks * 3 calls * 520,020.
        let token = findings
            .iter()
            .find(|f| f.id == "token-rate:codex-mine")
            .unwrap();
        assert!(
            token.summary.contains("over 1350 calls"),
            "{}",
            token.summary
        );
        // `task_started` and `user_message` are one turn: one wake, one prompt.
        let wake = findings
            .iter()
            .find(|f| f.id == "wake-rate:codex-mine")
            .unwrap();
        assert!(wake.summary.contains(": 450 wakes"), "{}", wake.summary);
        let repeat = findings
            .iter()
            .find(|f| f.id.starts_with("repeated-prompt:") && f.id.ends_with("codex-mine"))
            .unwrap();
        assert!(
            repeat.summary.contains("fired 450 times"),
            "{}",
            repeat.summary
        );
    }

    /// A headless `codex exec` storm, which writes no `user_message`, trips
    /// wake-rate and repeated-prompt from `task_started` and the turn's last
    /// user-role text, not the per-turn injected context.
    // trace:BUG-2391 | ai:claude
    #[test]
    fn codex_exec_storm_trips_wake_and_repeat_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let day = tmp.path().join("codex/sessions/2026/09/21");
        let src = codex_sources(tmp.path(), &project);
        let body = codex_exec_storm("codex-exec", &project, 450);
        assert!(!body.contains("\"user_message\""));
        write(&day, "rollout-e.jsonl", &body);
        let now = t0() + Duration::minutes(59);
        let (findings, _) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        assert_eq!(
            rules(&findings, "codex-exec"),
            vec![
                "compactions",
                "idle-ratio",
                "repeated-prompt",
                "token-rate",
                "wake-rate"
            ]
        );
        let repeat: Vec<_> = findings
            .iter()
            .filter(|f| f.id.starts_with("repeated-prompt:") && f.id.ends_with("codex-exec"))
            .collect();
        assert_eq!(repeat.len(), 1, "{repeat:?}");
        assert!(
            repeat[0].summary.contains("fired 450 times"),
            "{}",
            repeat[0].summary
        );
    }

    /// A tool-only turn (`last_agent_message: null`) is a reply, not a no-op.
    // trace:BUG-2391 | ai:claude
    #[test]
    fn codex_null_final_message_is_not_a_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let day = tmp.path().join("codex/sessions/2026/09/21");
        let src = codex_sources(tmp.path(), &project);
        let body = codex_storm("codex-tools", &project, 60).replace(
            "\"last_agent_message\":\"mail tick: quiet\"",
            "\"last_agent_message\":null",
        );
        write(&day, "rollout-f.jsonl", &body);
        let now = t0() + Duration::minutes(59);
        let (findings, _) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        assert!(
            !rules(&findings, "codex-tools").contains(&"idle-ratio".to_string()),
            "{findings:?}"
        );
    }

    /// An ordinary Codex seat stays quiet, a tick reads only appended bytes,
    /// and the scope decision is carried in the state, not re-read.
    // trace:BUG-2391 | ai:claude
    #[test]
    fn codex_ordinary_seat_is_quiet_and_resumes_from_its_offset() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let day = tmp.path().join("codex/sessions/2026/09/21");
        let src = codex_sources(tmp.path(), &project);
        let path = write(
            &day,
            "rollout-c.jsonl",
            &codex_storm("codex-calm", &project, 19),
        );
        let now = t0() + Duration::minutes(30);
        let (findings, first) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(first.verdict, "ok");
        assert_eq!(first.files_scanned, 1);
        let (_, idle) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        assert_eq!((idle.files_scanned, idle.bytes_read), (0, 0));
        let more = codex_storm("ignored", &project, 20);
        let tail = more.lines().last().unwrap();
        append(&path, &format!("{tail}\n"));
        let (_, next) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        assert_eq!(next.files_scanned, 1);
        assert_eq!(next.bytes_read, tail.len() as u64 + 1);
    }

    /// A rollout whose first line is still being written is decided later,
    /// not filed as foreign forever.
    // trace:BUG-2391 | ai:claude
    #[test]
    fn codex_scope_waits_for_a_complete_session_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let f = tmp.path().join("rollout-d.jsonl");
        let body = codex_storm("codex-late", &project, 1);
        let first = body.lines().next().unwrap();
        fs::write(&f, &first[..first.len() / 2]).unwrap();
        assert_eq!(
            codex_session_scope(&f, std::slice::from_ref(&project)),
            None
        );
        fs::write(&f, &body).unwrap();
        assert_eq!(
            codex_session_scope(&f, std::slice::from_ref(&project)),
            Some(Some("codex-late".to_string()))
        );
        assert_eq!(
            codex_session_scope(&f, &[tmp.path().join("elsewhere")]),
            Some(None)
        );
    }

    fn rules(findings: &[DoctorFinding], sid: &str) -> Vec<String> {
        let mut r: Vec<String> = findings
            .iter()
            .filter(|f| f.id.ends_with(sid))
            .filter_map(|f| f.id.split_once(':').map(|(rule, _)| rule.to_string()))
            .collect();
        r.sort();
        r
    }

    // trace:BUG-2120 | ai:codex
    fn poll_setup(sid: &str, tool: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type":"assistant","timestamp":ts(0),"sessionId":sid,
                "message":{"id":"setup","stop_reason":"tool_use","content":[
                    {"type":"tool_use","name":tool,"input":{
                        "cron":"7,27,47 * * * *","prompt":TICK}}]}})
        )
    }

    /// Replay the advisor's CronCreate followed by silence, retaining state
    /// across ticks. The same lifetime rule covers ScheduleWakeup.
    // trace:BUG-2120 | ai:codex
    #[test]
    fn silent_poll_setup_clears_persisted_watchdog_failure() {
        for tool in ["CronCreate", "ScheduleWakeup"] {
            let tmp = tempfile::tempdir().unwrap();
            let src = sources(tmp.path());
            let sid = "6fd5497b-0c27-4e83-9725-0bf46198f394";
            write(
                &tmp.path().join("claude"),
                "advisor.jsonl",
                &poll_setup(sid, tool),
            );
            let p = WatchdogPolicy {
                window_minutes: 30,
                ..WatchdogPolicy::default()
            };
            let seats = HashMap::new();
            let (first, _) = scan("aida", &src, &p, t0(), &seats);
            assert_eq!(rules(&first, sid), vec!["mail-poll-setup"]);
            let (_, active) = scan("aida", &src, &p, t0(), &seats);
            assert_eq!(active.still_tripped, vec![format!("mail-poll-setup:{sid}")]);
            // Beyond the configured window, not merely beyond the default.
            let now = t0() + Duration::minutes(p.window_minutes);
            let (findings, quiet) = scan("aida", &src, &p, now, &seats);
            assert!(findings.is_empty());
            assert!(quiet.still_tripped.is_empty());
            assert_eq!(quiet.verdict, "ok");
            assert!(load_state(src.state_path.as_deref()).active.is_empty());
            let (findings, quiet) = scan("aida", &src, &p, t0() + Duration::hours(10), &seats);
            assert!(findings.is_empty());
            assert!(quiet.still_tripped.is_empty());
            assert_eq!(quiet.verdict, "ok");
            // Shift consumes this persisted evidence; quiet ticks no longer
            // create failed watchdog jobs (old failures age out after 2h).
            let evidence = budget_evidence(
                src.state_path.as_deref().unwrap(),
                t0() + Duration::hours(10),
            )
            .unwrap();
            assert_eq!(evidence.last_verdict.as_deref(), Some("ok"));
        }
    }

    // trace:BUG-2120 | ai:codex
    #[test]
    fn live_session_keeps_old_poll_setup_active_with_recent_usage_free_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let src = sources(tmp.path());
        let path = write(
            &tmp.path().join("claude"),
            "live.jsonl",
            &poll_setup("live", "CronCreate"),
        );
        let p = WatchdogPolicy::default();
        let seats = HashMap::from([(
            "live".into(),
            SeatInfo {
                seat: "advisor".into(),
                pid: Some(std::process::id()),
            },
        )]);
        let (first, _) = scan("aida", &src, &p, t0(), &seats);
        assert_eq!(rules(&first, "live"), vec!["mail-poll-setup"]);
        // An ordinary tool turn proves activity even without usage fields.
        append(
            &path,
            &format!(
                "{}\n",
                serde_json::json!({
            "type":"assistant","timestamp":ts(7200),"sessionId":"live",
            "message":{"content":[{"type":"tool_use","name":"Bash"}]}})
            ),
        );
        let (findings, cov) = scan("aida", &src, &p, t0() + Duration::hours(2), &seats);
        assert!(findings.is_empty(), "already reported, but still tripped");
        assert_eq!(cov.still_tripped, vec!["mail-poll-setup:live"]);
        assert_eq!(cov.verdict, "tripped");
    }

    // trace:BUG-2120 | ai:codex
    #[test]
    fn dead_holder_clears_poll_setup_even_with_recent_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let src = sources(tmp.path());
        write(
            &tmp.path().join("claude"),
            "dead.jsonl",
            &poll_setup("dead", "ScheduleWakeup"),
        );
        let p = WatchdogPolicy::default();
        let (first, _) = scan("aida", &src, &p, t0(), &HashMap::new());
        assert_eq!(rules(&first, "dead"), vec!["mail-poll-setup"]);
        let seats = HashMap::from([(
            "dead".into(),
            SeatInfo {
                seat: "advisor".into(),
                pid: Some(0),
            },
        )]);
        let (findings, cov) = scan("aida", &src, &p, t0(), &seats);
        assert!(findings.is_empty());
        assert!(cov.still_tripped.is_empty());
        assert_eq!(cov.verdict, "ok");
    }

    // trace:BUG-2120 | ai:claude
    fn registry_entry(
        id: &str,
        sid: &str,
        pid: u32,
        last_active: &str,
    ) -> crate::agent_registry::AgentRegistryEntry {
        toml::from_str(&format!(
            "id = \"{id}\"\nagent_type = \"claude\"\npid = {pid}\n\
             started_at = \"2026-09-21T08:00:00Z\"\nlast_active_at = \"{last_active}\"\n\
             role = \"advisor\"\nworktree_path = \"wt\"\nsource = \"test\"\n\
             claude_session_id = \"{sid}\"\n"
        ))
        .unwrap()
    }

    /// A resumed session leaves dead-PID entries beside its live one: the
    /// holder is live whichever entry `read_dir` happens to return last,
    /// and even when a dead entry is the most recently active.
    // trace:BUG-2120 | ai:claude
    #[test]
    fn live_registry_entry_beats_dead_entries_for_the_same_session_in_any_order() {
        let tmp = tempfile::tempdir().unwrap();
        let src = sources(tmp.path());
        write(
            &tmp.path().join("claude"),
            "resumed.jsonl",
            &poll_setup("resumed", "CronCreate"),
        );
        let live = registry_entry(
            "live",
            "resumed",
            std::process::id(),
            "2026-09-21T09:00:00Z",
        );
        let dead = [
            registry_entry("dead-a", "resumed", 0, "2026-09-21T09:30:00Z"),
            registry_entry("dead-b", "resumed", 0, "2026-09-21T09:59:00Z"),
        ];
        let forward = [dead[0].clone(), dead[1].clone(), live.clone()];
        let backward = [live, dead[1].clone(), dead[0].clone()];
        for order in [forward, backward] {
            let seats = attribute_entries(order, aida_core::liveness::pid_is_alive);
            assert_eq!(seats["resumed"].pid, Some(std::process::id()));
            let mut stateless = src.clone();
            stateless.state_path = None;
            let (findings, _) = scan("aida", &stateless, &WatchdogPolicy::default(), t0(), &seats);
            assert_eq!(rules(&findings, "resumed"), vec!["mail-poll-setup"]);
        }
        // Every entry dead: the holder is known dead and the setup clears.
        let seats = attribute_entries(dead, aida_core::liveness::pid_is_alive);
        let (findings, _) = scan("aida", &src, &WatchdogPolicy::default(), t0(), &seats);
        assert!(rules(&findings, "resumed").is_empty());
    }

    /// The window is inclusive: activity `window_minutes - 1` old is inside it.
    // trace:BUG-2120 | ai:claude
    #[test]
    fn poll_setup_stays_active_at_the_window_start_minute() {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = sources(tmp.path());
        src.state_path = None;
        write(
            &tmp.path().join("claude"),
            "edge.jsonl",
            &poll_setup("edge", "CronCreate"),
        );
        let p = WatchdogPolicy {
            window_minutes: 30,
            ..WatchdogPolicy::default()
        };
        let now = t0() + Duration::minutes(p.window_minutes - 1);
        let (findings, _) = scan("aida", &src, &p, now, &HashMap::new());
        assert_eq!(rules(&findings, "edge"), vec!["mail-poll-setup"]);
    }

    /// A cache persisted before `last_activity_minute` existed falls back to
    /// its LATEST bucket, not its first.
    // trace:BUG-2120 | ai:claude
    #[test]
    fn legacy_aggregate_without_last_activity_uses_its_latest_bucket() {
        let now = t0() + Duration::hours(2);
        let (old, recent) = (minute_of(t0()), minute_of(now));
        let agg: SessionAgg = serde_json::from_value(serde_json::json!({
            "timed": true,
            "minutes": {
                old.to_string(): {"polls": 1},
                recent.to_string(): {"calls": 1, "tokens": 10}
            }
        }))
        .unwrap();
        assert_eq!(agg.last_activity_minute, None);
        let sessions = BTreeMap::from([("legacy".to_string(), agg)]);
        let p = WatchdogPolicy {
            window_minutes: 30,
            ..WatchdogPolicy::default()
        };
        let findings = judge("aida", &sessions, &p, now, &HashMap::new());
        assert_eq!(rules(&findings, "legacy"), vec!["mail-poll-setup"]);
    }

    /// An ended entry whose PID is still live (a reused `claude-<pid>.toml`
    /// keeps its stale `ended_at`) beats a newer dead un-ended entry: only a
    /// dead PID proves the holder gone.
    // trace:BUG-2120 | ai:claude
    #[test]
    fn ended_entry_with_live_pid_beats_newer_dead_entry_in_any_order() {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = sources(tmp.path());
        src.state_path = None;
        write(
            &tmp.path().join("claude"),
            "reused.jsonl",
            &poll_setup("reused", "CronCreate"),
        );
        let mut ended_live = registry_entry(
            "ended-live",
            "reused",
            std::process::id(),
            "2026-09-21T09:00:00Z",
        );
        ended_live.ended_at = Some(t0() - Duration::hours(1));
        let newer_dead = registry_entry("newer-dead", "reused", 0, "2026-09-21T09:59:00Z");
        let forward = [ended_live.clone(), newer_dead.clone()];
        let backward = [newer_dead, ended_live];
        for order in [forward, backward] {
            let seats = attribute_entries(order, aida_core::liveness::pid_is_alive);
            assert_eq!(seats["reused"].pid, Some(std::process::id()));
            let (findings, _) = scan("aida", &src, &WatchdogPolicy::default(), t0(), &seats);
            assert_eq!(rules(&findings, "reused"), vec!["mail-poll-setup"]);
        }
    }

    /// Last activity is a running max across files: whichever transcript is
    /// folded last, if it holds only older lines for the same session it must
    /// not make a live session look idle. (In real layouts a subagent's
    /// `<sid>/subagents/x.jsonl` sorts BEFORE `<sid>.jsonl`; this test just
    /// pins a fold order where the older file comes last.)
    // trace:BUG-2120 | ai:claude
    // trace:TASK-1755 | ai:claude
    #[test]
    fn later_sorted_transcript_with_older_lines_keeps_recent_poll_active() {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = sources(tmp.path());
        src.state_path = None;
        let dir = tmp.path().join("claude");
        let recent = serde_json::json!({"type":"assistant","timestamp":ts(7200),"sessionId":"multi",
            "message":{"id":"setup","stop_reason":"tool_use","content":[
                {"type":"tool_use","name":"CronCreate","input":{
                    "cron":"7,27,47 * * * *","prompt":TICK}}]}});
        let older = serde_json::json!({"type":"assistant","timestamp":ts(0),"sessionId":"multi",
            "message":{"content":[{"type":"tool_use","name":"Bash"}]}});
        let first = write(&dir, "a-main.jsonl", &format!("{recent}\n"));
        let second = write(&dir, "b-subagent.jsonl", &format!("{older}\n"));
        // Pin the fold order the scan uses: the older file is folded last.
        let mut files = Vec::new();
        walk_jsonl(&dir, &mut files);
        files.sort();
        assert_eq!(files, vec![first, second]);
        let p = WatchdogPolicy {
            window_minutes: 30,
            ..WatchdogPolicy::default()
        };
        let now = t0() + Duration::hours(2);
        let (findings, _) = scan("aida", &src, &p, now, &HashMap::new());
        assert_eq!(rules(&findings, "multi"), vec!["mail-poll-setup"]);
    }

    /// A future-stamped activity minute (clock skew) counts as recent, so a
    /// live poll fails closed instead of clearing.
    // trace:BUG-2120 | ai:claude
    #[test]
    fn future_last_activity_still_counts_as_recent() {
        let now = t0();
        let now_minute = minute_of(now);
        let agg: SessionAgg = serde_json::from_value(serde_json::json!({
            "timed": true,
            "last_activity_minute": now_minute + 10,
            "minutes": { now_minute.to_string(): {"polls": 1} }
        }))
        .unwrap();
        let sessions = BTreeMap::from([("skewed".to_string(), agg)]);
        let findings = judge(
            "aida",
            &sessions,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        assert_eq!(rules(&findings, "skewed"), vec!["mail-poll-setup"]);
    }

    /// Acceptance 2: replaying the storm shape for both BUG-1589 sessions
    /// trips wake-rate, token-rate, repeated-prompt and idle-ratio on each
    /// within the first simulated hour, under the calibrated defaults.
    // trace:STORY-1462 | ai:claude
    #[test]
    fn storm_replay_trips_the_storm_rules_on_both_sessions_within_the_first_hour() {
        let tmp = tempfile::tempdir().unwrap();
        let a = "01a0bfde-0000-7000-8000-000000000001";
        let b = "01a0adee-16e1-7982-ac9f-e15abb207b6c";
        write(
            &tmp.path().join("claude"),
            &format!("{a}.jsonl"),
            &storm_transcript(a, 0, 450),
        );
        write(
            &tmp.path().join("claude"),
            &format!("{b}.jsonl"),
            &storm_transcript(b, 0, 450),
        );
        let mut seats = HashMap::new();
        seats.insert(
            b.to_string(),
            SeatInfo {
                seat: "advisor".into(),
                pid: Some(std::process::id()),
            },
        );
        let now = t0() + Duration::minutes(60);
        let (findings, coverage) = scan(
            "aida",
            &sources(tmp.path()),
            &WatchdogPolicy::default(),
            now,
            &seats,
        );
        for sid in [a, b] {
            let got = rules(&findings, sid);
            for rule in [
                "idle-ratio",
                "mail-poll-setup",
                "repeated-prompt",
                "token-rate",
                "wake-rate",
            ] {
                assert!(
                    got.contains(&rule.to_string()),
                    "{sid}: {rule} missing from {got:?}"
                );
            }
            assert!(
                !got.contains(&"restart-recommended".to_string()),
                "restart is opt-in"
            );
        }
        assert_eq!(coverage.verdict, "tripped");
        let wake = findings
            .iter()
            .find(|f| f.id == format!("wake-rate:{b}"))
            .unwrap();
        assert!(
            wake.summary
                .contains(&format!("seat advisor, pid {}", std::process::id())),
            "{}",
            wake.summary
        );
        assert!(wake.summary.contains("in aida"));
        assert!(wake.summary.contains("threshold 120"));
        assert!(wake.summary.contains("60m window ending"));
        let repeated = findings
            .iter()
            .find(|f| f.id == format!("repeated-prompt:{a}"))
            .unwrap();
        assert!(repeated.summary.contains("declared every 10m"));
    }

    /// Privacy: a repeated prompt is reported as a short hash and a count,
    /// and neither findings nor persisted state carry the prompt text.
    #[test]
    fn repeated_prompts_are_reported_by_hash_never_by_text() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("claude"),
            "s.jsonl",
            &storm_transcript("s", 0, 450),
        );
        let src = sources(tmp.path());
        let (findings, _) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            t0() + Duration::minutes(60),
            &HashMap::new(),
        );
        let repeated = findings
            .iter()
            .find(|f| f.id == "repeated-prompt:s")
            .unwrap();
        assert!(repeated
            .summary
            .contains(&format!("#{}", prompt_hash(TICK))));
        for f in &findings {
            assert!(!f.summary.contains("mail tick"), "{}", f.summary);
            assert!(!f.summary.contains("mailbox inbox"), "{}", f.summary);
        }
        let state = fs::read_to_string(src.state_path.unwrap()).unwrap();
        assert!(!state.contains("mailbox inbox"));
    }

    fn bug_2965_peer_message(sender: &str, body: &str) -> String {
        format!("<cross-session-message from=\"{sender}\">\n{body}\n</cross-session-message>")
    }

    fn bug_2965_repeated_prompt(prompt: impl Fn(i64) -> String) -> Option<String> {
        let tmp = tempfile::tempdir().unwrap();
        let transcript: String = (0..70)
            .map(|i| {
                let line = serde_json::json!({
                    "type": "user",
                    "timestamp": ts(i * 50),
                    "sessionId": "s",
                    "isMeta": true,
                    "promptSource": "system",
                    "message": {"role": "user", "content": prompt(i)},
                });
                format!("{line}\n")
            })
            .collect();
        write(&tmp.path().join("claude"), "s.jsonl", &transcript);
        let (findings, coverage) = scan(
            "aida",
            &sources(tmp.path()),
            &WatchdogPolicy::default(),
            t0() + Duration::minutes(59),
            &HashMap::new(),
        );
        assert_eq!(coverage.sessions, 1);
        findings
            .into_iter()
            .find(|f| f.id == "repeated-prompt:s")
            .map(|f| f.summary)
    }

    #[test]
    fn bug_2965_distinct_peer_bodies_do_not_repeat() {
        let finding = bug_2965_repeated_prompt(|i| {
            bug_2965_peer_message(
                "advisor@01a0bfde-0000-7000-8000-000000000001",
                &format!("Please review the latest integration changes and report back with your findings on item {i}."),
            )
        });
        assert!(finding.is_none(), "unexpected finding: {finding:?}");
    }

    #[test]
    fn bug_2965_distinct_peer_senders_do_not_repeat() {
        let finding = bug_2965_repeated_prompt(|i| {
            bug_2965_peer_message(&format!("advisor-{i}"), "Please check integration.")
        });
        assert!(finding.is_none(), "unexpected finding: {finding:?}");
    }

    #[test]
    fn bug_2965_identical_peer_messages_still_repeat() {
        let finding = bug_2965_repeated_prompt(|_| {
            bug_2965_peer_message("advisor@example", "Please check integration.")
        })
        .expect("identical peer messages should trip repeated-prompt");
        assert!(finding.contains("fired 70 times"), "{finding}");
        assert!(!finding.contains("advisor@example"), "{finding}");
        assert!(!finding.contains("Please check integration"), "{finding}");
    }

    #[test]
    fn bug_2965_peer_wrapper_metadata_does_not_change_the_key() {
        let finding = bug_2965_repeated_prompt(|i| {
            format!(
                "<cross-session-message from-session=\"session_01a0bfde\" from-name=\"Advisor {i}\">\nPlease check integration.\n</cross-session-message>"
            )
        })
        .expect("the same sender and body should trip despite changing wrapper metadata");
        assert!(finding.contains("fired 70 times"), "{finding}");
    }

    #[test]
    fn bug_2965_identical_injected_cron_prompts_still_repeat() {
        let finding = bug_2965_repeated_prompt(|_| TICK.to_string())
            .expect("identical cron prompts should trip repeated-prompt");
        assert!(finding.contains("fired 70 times"), "{finding}");
    }

    /// Restart recommendation is opt-in and, when on, names the context.
    #[test]
    fn restart_recommendation_fires_when_a_ceiling_is_configured() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("claude"),
            "s.jsonl",
            &storm_transcript("s", 0, 10),
        );
        let policy = WatchdogPolicy {
            restart_context_tokens: 300_000,
            ..WatchdogPolicy::default()
        };
        let (findings, _) = scan(
            "aida",
            &sources(tmp.path()),
            &policy,
            t0() + Duration::minutes(5),
            &HashMap::new(),
        );
        let f = findings
            .iter()
            .find(|f| f.id == "restart-recommended:s")
            .unwrap();
        assert!(f.summary.contains("520k"), "{}", f.summary);
        assert!(f.action.contains("/aida-handoff"));
    }

    /// Calibration: a seat at the measured ordinary peak, held for ten
    /// hours (2.29B tokens, above the 2.25B ordinary day), is silent.
    #[test]
    fn a_busy_ordinary_seat_is_silent_and_reported_ok() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("claude"),
            "lead.jsonl",
            &ordinary_transcript("lead", 10),
        );
        let src = sources(tmp.path());
        for hour in 1..=10 {
            let now = t0() + Duration::minutes(60 * hour);
            let (findings, coverage) = scan(
                "aida",
                &src,
                &WatchdogPolicy::default(),
                now,
                &HashMap::new(),
            );
            assert!(findings.is_empty(), "hour {hour}: {findings:?}");
            assert_eq!(coverage.verdict, "ok");
        }
    }

    /// Acceptance 3 and 8: each rule reports once per crossing, stays quiet
    /// while it holds, and reports again only after it clears and recrosses.
    // trace:STORY-1462 | ai:claude
    #[test]
    fn each_rule_reports_once_per_crossing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(
            &tmp.path().join("claude"),
            "s.jsonl",
            &storm_transcript("s", 0, 450),
        );
        let src = sources(tmp.path());
        let policy = WatchdogPolicy::default();
        let now = t0() + Duration::minutes(60);
        let (first, _) = scan("aida", &src, &policy, now, &HashMap::new());
        assert!(first.iter().any(|f| f.id == "wake-rate:s"));
        let (second, cov) = scan("aida", &src, &policy, now, &HashMap::new());
        assert!(second.is_empty(), "{second:?}");
        assert!(cov.still_tripped.contains(&"wake-rate:s".to_string()));
        assert_eq!(cov.verdict, "tripped");
        // Two quiet hours later the hourly rules have cleared.
        let quiet = t0() + Duration::minutes(180);
        let (third, cov) = scan("aida", &src, &policy, quiet, &HashMap::new());
        assert!(third.is_empty());
        assert!(!cov
            .still_tripped
            .iter()
            .any(|id| id.starts_with("wake-rate")));
        // A fresh storm is a new crossing.
        append(&path, &storm_transcript("s", 3 * 3600, 450));
        let (fourth, _) = scan(
            "aida",
            &src,
            &policy,
            t0() + Duration::minutes(240),
            &HashMap::new(),
        );
        assert!(fourth.iter().any(|f| f.id == "wake-rate:s"), "{fourth:?}");
    }

    /// Incremental: an unchanged file costs nothing, the aggregate carries
    /// the judgment across runs, and appended bytes are the only bytes read.
    #[test]
    fn a_tick_reads_only_new_bytes_and_keeps_its_aggregates() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(
            &tmp.path().join("claude"),
            "s.jsonl",
            &storm_transcript("s", 0, 200),
        );
        let src = sources(tmp.path());
        let policy = WatchdogPolicy::default();
        let (_, first) = scan(
            "aida",
            &src,
            &policy,
            t0() + Duration::minutes(30),
            &HashMap::new(),
        );
        assert_eq!(first.bytes_read, fs::metadata(&path).unwrap().len());
        let (_, second) = scan(
            "aida",
            &src,
            &policy,
            t0() + Duration::minutes(30),
            &HashMap::new(),
        );
        assert_eq!(second.bytes_read, 0);
        assert!(second.still_tripped.contains(&"wake-rate:s".to_string()));
        let extra = storm_transcript("s", 1800, 5);
        append(&path, &extra);
        let (_, third) = scan(
            "aida",
            &src,
            &policy,
            t0() + Duration::minutes(40),
            &HashMap::new(),
        );
        assert_eq!(third.bytes_read, extra.len() as u64);
        // A half-written trailing line is left for the next run.
        append(&path, "{\"type\":\"user\"");
        let (_, fourth) = scan(
            "aida",
            &src,
            &policy,
            t0() + Duration::minutes(40),
            &HashMap::new(),
        );
        assert_eq!(fourth.bytes_read, 0);
    }

    /// A budget-cut run is degraded evidence, not a finding (so it cannot
    /// page a seat under --fail-on-findings); unvisited files keep their
    /// offsets and the read resumes where it stopped.
    #[test]
    fn a_budget_cut_run_is_degraded_and_resumes() {
        let tmp = tempfile::tempdir().unwrap();
        let one = write(
            &tmp.path().join("claude"),
            "a.jsonl",
            &ordinary_transcript("a", 1),
        );
        let two = write(
            &tmp.path().join("claude"),
            "b.jsonl",
            &ordinary_transcript("b", 1),
        );
        let total = fs::metadata(&one).unwrap().len() + fs::metadata(&two).unwrap().len();
        let src = sources(tmp.path());
        let tight = WatchdogPolicy {
            max_total_bytes: 50_000,
            ..WatchdogPolicy::default()
        };
        let now = t0() + Duration::minutes(60);
        let mut read = 0;
        for _ in 0..200 {
            let (findings, cov) = scan("aida", &src, &tight, now, &HashMap::new());
            assert!(
                findings.is_empty(),
                "degraded evidence is never a finding: {findings:?}"
            );
            read += cov.bytes_read;
            if !cov.partial {
                assert_eq!(cov.verdict, "ok");
                break;
            }
            assert_eq!(cov.verdict, "degraded");
            assert!(render_coverage(&cov).contains("DEGRADED"));
        }
        assert_eq!(
            read, total,
            "every byte read exactly once across the resumed runs"
        );
    }

    /// Unavailable evidence is reported as unknown, never as ok — and is not
    /// a finding.
    #[test]
    fn missing_evidence_is_unknown_not_ok() {
        let tmp = tempfile::tempdir().unwrap();
        let src = Sources {
            transcript_dirs: vec![tmp.path().join("claude")],
            headless_dirs: vec![tmp.path().join("headless")],
            state_path: None,
            ..Default::default()
        };
        let (findings, coverage) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            t0(),
            &HashMap::new(),
        );
        assert_eq!(coverage.verdict, "unknown");
        assert!(findings.is_empty());
        assert!(render_coverage(&coverage).contains("UNKNOWN"));
    }

    /// Untimed headless stream-json counts toward the daily budget but its
    /// hourly rates are not judged.
    #[test]
    fn untimed_headless_logs_feed_the_budget_and_report_unknown_timing() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("claude")).unwrap();
        let mut body = String::new();
        for i in 0..20 {
            body.push_str(&format!(
                "{}\n",
                serde_json::json!({"type":"assistant","session_id":"headless-1",
                    "message":{"id":format!("m{i}"),"usage":{"input_tokens":1,"cache_read_input_tokens":60_000_000,"output_tokens":1}}})
            ));
        }
        write(&tmp.path().join("headless"), "task-1-work.jsonl", &body);
        let policy = WatchdogPolicy {
            daily_token_budget: 1_000_000_000,
            ..WatchdogPolicy::default()
        };
        let (findings, coverage) = scan(
            "aida",
            &sources(tmp.path()),
            &policy,
            Utc::now(),
            &HashMap::new(),
        );
        assert_eq!(coverage.sessions_timing_unknown, 1);
        assert!(
            findings.iter().any(|f| f.id == "daily-budget"),
            "{findings:?}"
        );
        assert!(!findings.iter().any(|f| f.id.starts_with("token-rate")));
    }

    /// Acceptance 6: bounded runtime and zero model calls — no process
    /// spawn, HTTP client or vendor SDK in the watchdog itself.
    // trace:STORY-1462 | ai:claude
    #[test]
    fn the_watchdog_is_bounded_and_spawns_nothing() {
        let src = include_str!("runaway_seats.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        for forbidden in ["Command::new", "std::process", "reqwest", "anthropic"] {
            assert!(
                !body.contains(forbidden),
                "watchdog must stay zero-token: found {forbidden}"
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("claude");
        let one = storm_transcript("big", 0, 400);
        for i in 0..5 {
            write(&dir, &format!("big-{i}.jsonl"), &one);
        }
        let fixture_bytes = 5 * one.len() as u64;
        let src = sources(tmp.path());
        let now = t0() + Duration::minutes(60);
        // The default 10s scan budget would cut the run short on a slow host
        // and leave the byte/file counts below, which are the real assertions
        // here, measuring the cutoff instead of the work. This test is about
        // bytes, not about the cutoff, so raise the cutoff out of the way and
        // let the ceiling below catch a genuine hang. trace:BUG-1730
        let policy = WatchdogPolicy {
            time_budget_ms: 600_000,
            ..WatchdogPolicy::default()
        };
        let started = Instant::now();
        let (_, coverage) = scan("aida", &src, &policy, now, &HashMap::new());
        assert!(!coverage.partial);
        // "Bounded" is a claim about work, not about wall clock, so assert the
        // work directly: exactly one pass over the fixture, no file read twice.
        // This holds on any host, which the old `elapsed().as_secs() < 3` did
        // not — it had barely 30% margin and went red under ordinary load.
        // trace:BUG-1730
        assert_eq!(coverage.files_scanned, 5);
        assert_eq!(coverage.bytes_read, fixture_bytes);
        // The real coverage is the two assertions above, which hold anywhere.
        // The 3s budget is kept as a performance signal on a quiet host; the
        // 60s ceiling is the hang guard and is enforced on every host.
        crate::test_timing::assert_within_budget(
            started,
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(60),
            "watchdog scan of 5 storm transcripts",
        );
        let (_, again) = scan("aida", &src, &policy, now, &HashMap::new());
        // `files_scanned` counts files with NEW bytes, so a steady-state
        // rescan must touch none of them.
        assert_eq!(again.bytes_read, 0);
        assert_eq!(again.files_scanned, 0);
    }

    #[test]
    fn policy_reads_the_watchdog_section_and_keeps_defaults_for_bad_values() {
        assert_eq!(policy(None), WatchdogPolicy::default());
        let cfg: toml::Value = toml::from_str(
            "[watchdog]\nmax_wakes_per_hour = 60\nrestart_context_tokens = 300000\nbudget_alert_pct = 150\nmax_idle_ratio_pct = -5\n",
        )
        .unwrap();
        let p = policy(Some(&cfg));
        assert_eq!(p.max_wakes_per_hour, 60);
        assert_eq!(p.restart_context_tokens, 300_000);
        assert_eq!(p.budget_alert_pct, 90);
        assert_eq!(p.max_idle_ratio_pct, 80);
    }

    #[test]
    fn cron_interval_reads_common_minute_fields() {
        assert_eq!(cron_interval_minutes("7,17,27,37,47,57 * * * *"), Some(10));
        assert_eq!(cron_interval_minutes("*/5 * * * *"), Some(5));
        assert_eq!(cron_interval_minutes("* * * * *"), Some(1));
        assert_eq!(cron_interval_minutes("0 9 * * *"), None);
    }

    /// `blind_alert_after` reads from `[watchdog]` like every other knob, and
    /// `0` is honoured as its explicit "off" value (same shape as
    /// `restart_context_tokens`).
    // trace:TASK-1473 | ai:claude
    #[test]
    fn policy_reads_blind_alert_after_and_honours_zero_as_off() {
        assert_eq!(WatchdogPolicy::default().blind_alert_after, 4);
        let cfg: toml::Value = toml::from_str("[watchdog]\nblind_alert_after = 6\n").unwrap();
        assert_eq!(policy(Some(&cfg)).blind_alert_after, 6);
        let off: toml::Value = toml::from_str("[watchdog]\nblind_alert_after = 0\n").unwrap();
        assert_eq!(policy(Some(&off)).blind_alert_after, 0);
    }

    /// PRIN-5 (TASK-1473): a watchdog that stays blind never pages anyone —
    /// so N consecutive `unknown`-evidence runs raise exactly ONE deduped
    /// `watchdog-blind` finding, reusing the same once-per-crossing `active`
    /// dedup as every other rule: it does not re-fire on later still-blind
    /// runs, and a run that reads evidence cleanly again clears it.
    #[test]
    fn watchdog_alerts_once_after_n_consecutive_blind_runs_then_clears() {
        let tmp = tempfile::tempdir().unwrap();
        // Neither transcript nor headless dir exists yet: every run is
        // `unknown` evidence (nothing readable), never a finding on its own.
        let src = Sources {
            transcript_dirs: vec![tmp.path().join("claude")],
            headless_dirs: vec![tmp.path().join("headless")],
            state_path: Some(tmp.path().join("state").join("state.json")),
            ..Default::default()
        };
        let policy = WatchdogPolicy {
            blind_alert_after: 3,
            ..WatchdogPolicy::default()
        };

        let mut alerts = 0usize;
        for i in 0..3 {
            let (findings, coverage) = scan(
                "aida",
                &src,
                &policy,
                t0() + Duration::minutes(i),
                &HashMap::new(),
            );
            assert_eq!(coverage.verdict, "unknown");
            assert!(
                findings.iter().all(|f| f.id != "watchdog-blind" || i == 2),
                "watchdog-blind must not fire before the streak crosses the threshold: run {i}"
            );
            alerts += findings.iter().filter(|f| f.id == "watchdog-blind").count();
        }
        assert_eq!(
            alerts, 1,
            "exactly one deduped watchdog-blind alert once the streak crosses the threshold"
        );

        // Still blind on the next run: the alert stays quiet (already
        // reported once) but shows as still-active evidence.
        let (findings, coverage) = scan(
            "aida",
            &src,
            &policy,
            t0() + Duration::minutes(10),
            &HashMap::new(),
        );
        assert_eq!(coverage.verdict, "unknown");
        assert!(findings.iter().all(|f| f.id != "watchdog-blind"));
        assert!(coverage
            .still_tripped
            .contains(&"watchdog-blind".to_string()));

        // A run that reads evidence cleanly resets the streak and clears it.
        fs::create_dir_all(tmp.path().join("claude")).unwrap();
        fs::create_dir_all(tmp.path().join("headless")).unwrap();
        let (findings, healthy) = scan(
            "aida",
            &src,
            &policy,
            t0() + Duration::minutes(20),
            &HashMap::new(),
        );
        assert_eq!(healthy.verdict, "ok");
        assert!(findings.is_empty());
        assert!(healthy.still_tripped.is_empty());
    }

    /// `blind_alert_after = 0` turns the self-blind check off entirely, even
    /// across many consecutive blind runs.
    #[test]
    fn blind_alert_after_zero_disables_the_self_alert() {
        let tmp = tempfile::tempdir().unwrap();
        let src = Sources {
            transcript_dirs: vec![tmp.path().join("claude")],
            headless_dirs: vec![tmp.path().join("headless")],
            state_path: Some(tmp.path().join("state").join("state.json")),
            ..Default::default()
        };
        let policy = WatchdogPolicy {
            blind_alert_after: 0,
            ..WatchdogPolicy::default()
        };
        for i in 0..10 {
            let (findings, coverage) = scan(
                "aida",
                &src,
                &policy,
                t0() + Duration::minutes(i),
                &HashMap::new(),
            );
            assert_eq!(coverage.verdict, "unknown");
            assert!(findings.is_empty());
        }
    }

    /// STORY-1218: the night-shift budget guard reads spend and freshness
    /// from the persisted aggregates alone.
    // trace:STORY-1218 | ai:claude
    #[test]
    fn budget_evidence_reads_trailing_day_and_last_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("claude"),
            "s.jsonl",
            &ordinary_transcript("s", 2),
        );
        // A Codex tree that does not exist yet: the source reads unavailable.
        // trace:TASK-2731 | ai:claude
        let src = Sources {
            codex_dirs: vec![tmp.path().join("codex").join("sessions")],
            ..sources(tmp.path())
        };
        let state_path = src.state_path.clone().unwrap();
        assert_eq!(budget_evidence(&state_path, t0()), None, "no state yet");
        let now = t0() + Duration::minutes(150);
        let (_, cov) = scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now,
            &HashMap::new(),
        );
        let ev = budget_evidence(&state_path, now).expect("state written");
        assert!(ev.spent_24h > 0, "{ev:?}");
        assert_eq!(ev.last_run_at, Some(now));
        assert_eq!(ev.last_verdict.as_deref(), Some(cov.verdict.as_str()));
        // TASK-2731: no Codex sessions tree, so Codex spend was not measured.
        // trace:TASK-2731 | ai:claude
        assert!(!ev.codex_available, "{ev:?}");
        // Two days later the same aggregates fall out of the trailing day.
        let later = budget_evidence(&state_path, now + Duration::days(2)).unwrap();
        assert_eq!(later.spent_24h, 0);
        // Once the tree exists, the next run records Codex as measured.
        std::fs::create_dir_all(&src.codex_dirs[0]).unwrap();
        scan(
            "aida",
            &src,
            &WatchdogPolicy::default(),
            now + Duration::minutes(1),
            &HashMap::new(),
        );
        let ev = budget_evidence(&state_path, now + Duration::minutes(1)).unwrap();
        assert!(ev.codex_available, "{ev:?}");
    }

    /// BUG-1962: an ended or idle session with trailing compactions reports
    /// its transcript last-write age in the finding summary, and on subsequent
    /// runs is recorded in `still_tripped` (not `still_active`).
    // trace:BUG-1962 | ai:antigravity
    #[test]
    fn ended_or_idle_session_reports_transcript_last_write_age_and_still_tripped() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "01a12b25-0000-7000-8000-000000000001";
        // Create a transcript with 4 compactions over the first 10 minutes.
        let mut transcript = String::new();
        let line = |v: serde_json::Value| format!("{v}\n");
        for i in 0..4 {
            let at = i * 120;
            transcript.push_str(&line(serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "timestamp": ts(at),
                "sessionId": sid,
            })));
            transcript.push_str(&line(serde_json::json!({
                "type": "assistant",
                "timestamp": ts(at + 1),
                "sessionId": sid,
                "message": {
                    "id": format!("{sid}-{i}"),
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 10},
                    "content": [{"type": "text", "text": "compaction done"}]
                }
            })));
        }
        write(
            &tmp.path().join("claude"),
            &format!("{sid}.jsonl"),
            &transcript,
        );
        let src = sources(tmp.path());
        let policy = WatchdogPolicy {
            max_compactions_per_day: 2,
            ..WatchdogPolicy::default()
        };
        // Run scan 4 hours after the transcript ended (last event at 361s).
        let now = t0() + Duration::seconds(361) + Duration::hours(4);
        let (findings, cov) = scan("aida", &src, &policy, now, &HashMap::new());
        assert_eq!(cov.verdict, "tripped");
        assert!(
            cov.still_tripped.is_empty(),
            "first run has no previously tripped rules"
        );
        let compaction_finding = findings
            .iter()
            .find(|f| f.id == format!("compactions:{sid}"))
            .expect("compactions rule should trip");
        assert!(
            compaction_finding
                .summary
                .contains("transcript last written 4h ago"),
            "finding summary should contain transcript age: {}",
            compaction_finding.summary
        );
        assert!(
            compaction_finding
                .summary
                .contains("4 auto-compactions in the last 24h"),
            "{}",
            compaction_finding.summary
        );

        // Second run at the same time: finding is deduped, and rule is in still_tripped.
        let (second_findings, second_cov) = scan("aida", &src, &policy, now, &HashMap::new());
        assert!(second_findings.is_empty(), "rule already reported once");
        assert!(
            second_cov
                .still_tripped
                .contains(&format!("compactions:{sid}")),
            "rule should be in still_tripped"
        );
        assert_eq!(second_cov.verdict, "tripped");
    }

    /// BUG-1962: sub-minute precision pins that `last_written_at` records the
    /// exact second of the event, failing if dropped or if the minute-bucket
    /// fallback is used.
    // trace:BUG-1962 | ai:antigravity
    #[test]
    fn last_written_at_subminute_precision_pins_exact_timestamp() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "01a12b25-0000-7000-8000-000000000002";
        let mut transcript = String::new();
        let line = |v: serde_json::Value| format!("{v}\n");
        for (i, at) in [0, 20, 50].iter().enumerate() {
            transcript.push_str(&line(serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "timestamp": ts(*at),
                "sessionId": sid,
            })));
            transcript.push_str(&line(serde_json::json!({
                "type": "assistant",
                "timestamp": ts(*at),
                "sessionId": sid,
                "message": {
                    "id": format!("{sid}-{i}"),
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 10},
                    "content": [{"type": "text", "text": "compaction done"}]
                }
            })));
        }
        write(
            &tmp.path().join("claude"),
            &format!("{sid}.jsonl"),
            &transcript,
        );
        let src = sources(tmp.path());
        let policy = WatchdogPolicy {
            max_compactions_per_day: 2,
            ..WatchdogPolicy::default()
        };
        // Scan at 60s (exactly 10s after last event at 50s).
        // With exact last_written_at (50s), age is 10s ("10s ago").
        // Dropping last_written_at falls back to minute 0 (0s), which gives 60s ("1m ago").
        let now = t0() + Duration::seconds(60);
        let (findings, _) = scan("aida", &src, &policy, now, &HashMap::new());
        let finding = findings
            .iter()
            .find(|f| f.id == format!("compactions:{sid}"))
            .expect("compactions rule should trip");
        assert!(
            finding.summary.contains("transcript last written 10s ago"),
            "finding summary must contain exact sub-minute age '10s ago': {}",
            finding.summary
        );
        assert!(
            !finding.summary.contains("1m ago"),
            "minute bucket fallback must not override sub-minute precision: {}",
            finding.summary
        );
    }

    /// BUG-1962: verifies that `last_written_at` updates via `prev.max(t)`,
    /// catching any regression to `prev.min(t)`.
    // trace:BUG-1962 | ai:antigravity
    #[test]
    fn last_written_at_pins_max_over_min_across_hours() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "01a12b25-0000-7000-8000-000000000003";
        let mut transcript = String::new();
        let line = |v: serde_json::Value| format!("{v}\n");
        let times = [0, 3600, 7200];
        for (i, at) in times.iter().enumerate() {
            transcript.push_str(&line(serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "timestamp": ts(*at),
                "sessionId": sid,
            })));
            transcript.push_str(&line(serde_json::json!({
                "type": "assistant",
                "timestamp": ts(*at),
                "sessionId": sid,
                "message": {
                    "id": format!("{sid}-{i}"),
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 10},
                    "content": [{"type": "text", "text": "compaction done"}]
                }
            })));
        }
        write(
            &tmp.path().join("claude"),
            &format!("{sid}.jsonl"),
            &transcript,
        );
        let src = sources(tmp.path());
        let policy = WatchdogPolicy {
            max_compactions_per_day: 2,
            ..WatchdogPolicy::default()
        };
        // Scan at t0 + 3 hours (10800s).
        // With max(t), last write is at 7201s (2h in), so age is 1h ("1h ago").
        // With min(t), last write would stay at 0s, giving age 3h ("3h ago").
        let now = t0() + Duration::hours(3);
        let (findings, _) = scan("aida", &src, &policy, now, &HashMap::new());
        let finding = findings
            .iter()
            .find(|f| f.id == format!("compactions:{sid}"))
            .expect("compactions rule should trip");
        assert!(
            finding.summary.contains("transcript last written 1h ago"),
            "finding summary must use max(t) to report '1h ago': {}",
            finding.summary
        );
        assert!(
            !finding.summary.contains("3h ago"),
            "swapping prev.max for prev.min must not pass: {}",
            finding.summary
        );
    }

    /// BUG-1962: `file_mtime` records `last_written_at` when lines lack timestamps.
    // trace:BUG-1962 | ai:antigravity
    #[test]
    fn last_written_at_records_file_mtime_for_untimed_lines() {
        let mut sessions = BTreeMap::new();
        let sid = "session-mtime";
        let line = Line {
            kind: Some("assistant".to_string()),
            timestamp: None,
            session_id: Some(sid.to_string()),
            ..Line::default()
        };
        let mtime = t0() + Duration::minutes(45);
        fold_line(
            &line,
            b"{}",
            sid,
            &WatchdogPolicy::default(),
            t0(),
            0,
            Some(mtime),
            &mut sessions,
        );
        let s = sessions.get(sid).expect("session aggregate recorded");
        assert_eq!(
            s.last_written_at,
            Some(mtime),
            "file_mtime branch must record last_written_at when timestamp is absent"
        );
    }

    /// BUG-1962: `last_written_at` is serialized in state.json and preserved
    /// across incremental scans where no new bytes are read.
    // trace:BUG-1962 | ai:antigravity
    #[test]
    fn last_written_at_persisted_and_retained_across_incremental_scans() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "01a12b25-0000-7000-8000-000000000004";
        let mut transcript = String::new();
        let line = |v: serde_json::Value| format!("{v}\n");
        for i in 0..3 {
            let at = i * 60;
            transcript.push_str(&line(serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "timestamp": ts(at),
                "sessionId": sid,
            })));
            transcript.push_str(&line(serde_json::json!({
                "type": "assistant",
                "timestamp": ts(at + 1),
                "sessionId": sid,
                "message": {
                    "id": format!("{sid}-{i}"),
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 10},
                    "content": [{"type": "text", "text": "compaction done"}]
                }
            })));
        }
        write(
            &tmp.path().join("claude"),
            &format!("{sid}.jsonl"),
            &transcript,
        );
        let src = sources(tmp.path());
        let policy = WatchdogPolicy {
            max_compactions_per_day: 2,
            ..WatchdogPolicy::default()
        };
        let now1 = t0() + Duration::seconds(121) + Duration::hours(1);
        let (findings1, cov1) = scan("aida", &src, &policy, now1, &HashMap::new());
        assert_eq!(cov1.verdict, "tripped");
        assert_eq!(findings1.len(), 1);
        assert!(findings1[0]
            .summary
            .contains("transcript last written 1h ago"));

        let state_path = src.state_path.as_ref().unwrap();
        let state_json = std::fs::read_to_string(state_path).unwrap();
        assert!(
            state_json.contains("last_written_at"),
            "state.json must serialize last_written_at: {state_json}"
        );

        let now2 = now1 + Duration::hours(2);
        let (findings2, cov2) = scan("aida", &src, &policy, now2, &HashMap::new());
        assert!(findings2.is_empty(), "already reported finding is deduped");
        assert!(
            cov2.still_tripped.contains(&format!("compactions:{sid}")),
            "rule is retained in still_tripped: {:?}",
            cov2.still_tripped
        );
    }

    /// TASK-1756 (1): `last_written_at` survives a state round-trip, so an
    /// incremental scan reads back the persisted value.
    // trace:TASK-1756 | ai:claude
    #[test]
    fn task_1756_last_written_at_round_trips_through_state_json() {
        let at = t0() + Duration::seconds(50);
        let agg = SessionAgg {
            timed: true,
            last_written_at: Some(at),
            ..SessionAgg::default()
        };
        let json = serde_json::to_string(&agg).unwrap();
        let back: SessionAgg = serde_json::from_str(&json).unwrap();
        assert_eq!(back.last_written_at, Some(at), "{json}");
    }

    /// TASK-1756 (2): an untimed line's file mtime folds with `max`: a later
    /// mtime wins over an earlier timed line, an earlier one keeps it.
    // trace:TASK-1756 | ai:claude
    #[test]
    fn task_1756_untimed_mtime_folds_with_max_over_timed_line() {
        let sid = "session-fold";
        let fold = |line: &Line, mtime: Option<DateTime<Utc>>, s: &mut BTreeMap<_, _>| {
            fold_line(
                line,
                b"{}",
                sid,
                &WatchdogPolicy::default(),
                t0(),
                0,
                mtime,
                s,
            )
        };
        let timed = Line {
            kind: Some("assistant".to_string()),
            timestamp: Some(ts(600)),
            session_id: Some(sid.to_string()),
            ..Line::default()
        };
        let untimed = Line {
            kind: Some("assistant".to_string()),
            session_id: Some(sid.to_string()),
            ..Line::default()
        };
        let mut later = BTreeMap::new();
        fold(&timed, None, &mut later);
        let late = t0() + Duration::seconds(900);
        fold(&untimed, Some(late), &mut later);
        assert_eq!(later[sid].last_written_at, Some(late));

        let mut earlier = BTreeMap::new();
        fold(&timed, None, &mut earlier);
        fold(&untimed, Some(t0() + Duration::seconds(60)), &mut earlier);
        assert_eq!(
            earlier[sid].last_written_at,
            Some(t0() + Duration::seconds(600)),
            "an earlier mtime must not replace the newer timed write"
        );
    }

    /// TASK-1756 (3): `scan_file` passes the file's mtime into the fold, so
    /// an untimed line records it.
    // trace:TASK-1756 | ai:claude
    #[test]
    fn task_1756_scan_file_records_pinned_mtime_for_untimed_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "session-scan-mtime";
        let body = format!(
            "{}\n",
            serde_json::json!({"type": "assistant", "sessionId": sid})
        );
        let path = write(tmp.path(), &format!("{sid}.jsonl"), &body);
        let pinned = t0() + Duration::minutes(7);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::from(pinned))
            .unwrap();
        let mut sessions = BTreeMap::new();
        let mut budget = Budget {
            started: Instant::now(),
            bytes: 0,
            partial: false,
        };
        let policy = WatchdogPolicy::default();
        scan_file(
            &path,
            LogKind::Claude,
            None,
            &policy,
            t0(),
            &mut sessions,
            &mut budget,
        )
        .unwrap();
        assert_eq!(sessions[sid].last_written_at, Some(pinned));
    }

    /// TASK-1756 (4): every `format_age` branch boundary.
    // trace:TASK-1756 | ai:claude
    #[test]
    fn task_1756_format_age_branches() {
        let now = t0();
        let age = |secs: i64| format_age(now - Duration::seconds(secs), now);
        assert_eq!(age(-1), "just now");
        assert_eq!(age(0), "0s ago");
        assert_eq!(age(59), "59s ago");
        assert_eq!(age(60), "1m ago");
        assert_eq!(age(59 * 60 + 59), "59m ago");
        assert_eq!(age(3600), "1h ago");
        assert_eq!(age(23 * 3600 + 59 * 60), "23h ago");
        assert_eq!(age(24 * 3600), "1d ago");
    }

    /// TASK-1756 (5): a resolved seat's summary carries the pid and the
    /// transcript age together.
    // trace:TASK-1756 | ai:claude
    #[test]
    fn task_1756_resolved_seat_summary_names_pid_and_transcript_age() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "01a12b25-0000-7000-8000-000000001756";
        let mut transcript = String::new();
        for i in 0..3 {
            let at = i * 60;
            transcript.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "type": "system",
                    "subtype": "compact_boundary",
                    "timestamp": ts(at),
                    "sessionId": sid,
                })
            ));
        }
        write(
            &tmp.path().join("claude"),
            &format!("{sid}.jsonl"),
            &transcript,
        );
        let src = sources(tmp.path());
        let policy = WatchdogPolicy {
            max_compactions_per_day: 2,
            ..WatchdogPolicy::default()
        };
        let mut seats = HashMap::new();
        seats.insert(
            sid.to_string(),
            SeatInfo {
                seat: "implementer".to_string(),
                pid: Some(4242),
            },
        );
        let now = t0() + Duration::seconds(120) + Duration::hours(2);
        let (findings, _) = scan("aida", &src, &policy, now, &seats);
        let finding = findings
            .iter()
            .find(|f| f.id == format!("compactions:{sid}"))
            .expect("compactions rule should trip");
        assert!(
            finding
                .summary
                .contains("(seat implementer, pid 4242, transcript last written 2h ago)"),
            "{}",
            finding.summary
        );
    }

    /// TASK-1755 (3): an untimed line never moves `last_activity_minute`
    /// (it lands on the file's mtime minute, which is not activity
    /// evidence), while a timed line does.
    // trace:TASK-1755 | ai:claude
    #[test]
    fn task_1755_untimed_lines_do_not_count_as_last_activity() {
        let sid = "session-untimed-activity";
        let mut sessions = BTreeMap::new();
        let untimed = Line {
            kind: Some("assistant".to_string()),
            session_id: Some(sid.to_string()),
            ..Line::default()
        };
        let untimed_minute = minute_of(t0()) + 90;
        fold_line(
            &untimed,
            b"{}",
            sid,
            &WatchdogPolicy::default(),
            t0(),
            untimed_minute,
            None,
            &mut sessions,
        );
        assert_eq!(sessions[sid].last_activity_minute, None);
        let timed = Line {
            timestamp: Some(ts(600)),
            ..Line {
                kind: Some("assistant".to_string()),
                session_id: Some(sid.to_string()),
                ..Line::default()
            }
        };
        fold_line(
            &timed,
            b"{}",
            sid,
            &WatchdogPolicy::default(),
            t0(),
            untimed_minute,
            None,
            &mut sessions,
        );
        fold_line(
            &untimed,
            b"{}",
            sid,
            &WatchdogPolicy::default(),
            t0(),
            untimed_minute,
            None,
            &mut sessions,
        );
        assert_eq!(
            sessions[sid].last_activity_minute,
            Some(minute_of(t0()) + 10),
            "a later untimed minute must not advance last activity"
        );
    }
}
