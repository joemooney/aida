//! STORY-122 v1: per-invocation usage telemetry.
//!
//! Local-only, append-only JSONL log at `~/.aida/usage.jsonl`. Each
//! aida CLI invocation writes one line with cmd shape + outcome —
//! never argument values, file paths, or requirement content. The data
//! lets `aida usage` answer "which subcommands actually get used" and
//! "where do we have high error rates" without phoning home.
//!
//! Opt-out via `[telemetry] enabled = false` in `.aida/config.toml`.
//! Default is enabled (still local-only) — telemetry only earns its
//! keep if the data is there when we want to answer questions.
//!
//! Privacy floor:
//!   - cmd: top-level subcommand path (e.g. "queue list", "rel add")
//!   - args_count: number of positional/flag args, NOT their values
//!   - exit_code, duration_ms, ts: machine outcome
//!   - binary_sha: short hash from build banner (release tracking)
//!   - role / scope: derived from env / lease, NOT inferred from args
//!
//! trace:STORY-122 | ai:claude

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageEvent {
    pub ts: String,
    pub cmd: String,
    pub args_count: usize,
    pub exit_code: i32,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// BUG-1600: which driver invoked `schedule tick` — `"hook"` (the
    /// per-turn hook, `--hook`), `"cron"` (the installed crontab entry,
    /// `AIDA_SCHEDULE_INVOKER=cron`), `"systemd"` (a systemd user timer,
    /// `AIDA_SCHEDULE_INVOKER=systemd` — STORY-1218), or `"manual"` (neither
    /// — a human or script ran it directly). `None` for every other command;
    /// older records predate this field and also read back as `None`.
    // trace:BUG-1600 trace:STORY-1218 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_source: Option<String>,
    /// BUG-1993: wall-clock milliseconds spent in each named phase of the
    /// invocation, for commands that arm [`arm_phases`] (today: `show`).
    /// Lets a latency regression be attributed to a phase (cache open,
    /// lookup, git linkage) instead of only the total. Empty for every
    /// other command and for older records.
    // trace:BUG-1993 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<PhaseTiming>,
}

/// BUG-1993: one named phase and its accumulated wall-clock time.
// trace:BUG-1993 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseTiming {
    pub name: String,
    pub ms: u64,
}

// BUG-1993: process-global phase recorder. `None` until a command arms it,
// so instrumented code shared with other commands records nothing for them.
// trace:BUG-1993 | ai:claude
static PHASES: std::sync::Mutex<Option<Vec<PhaseTiming>>> = std::sync::Mutex::new(None);

/// BUG-1993: start collecting phase timings for this invocation.
pub fn arm_phases() {
    if let Ok(mut g) = PHASES.lock() {
        g.get_or_insert_with(Vec::new);
    }
}

/// BUG-1993: add `elapsed` to the phase `name`. A repeated name accumulates
/// into its first entry, so phase order is first-seen order. No-op unless
/// [`arm_phases`] ran.
pub fn record_phase(name: &str, elapsed: std::time::Duration) {
    let Ok(mut g) = PHASES.lock() else {
        return;
    };
    if let Some(phases) = g.as_mut() {
        accumulate_phase(phases, name, elapsed.as_millis() as u64);
    }
}

fn accumulate_phase(phases: &mut Vec<PhaseTiming>, name: &str, ms: u64) {
    match phases.iter_mut().find(|p| p.name == name) {
        Some(p) => p.ms = p.ms.saturating_add(ms),
        None => phases.push(PhaseTiming {
            name: name.to_string(),
            ms,
        }),
    }
}

/// BUG-1993: drain the recorded phases (empty when never armed) and disarm.
pub fn take_phases() -> Vec<PhaseTiming> {
    PHASES
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .unwrap_or_default()
}

/// BUG-b6b1278890774ef993d2ebc327862470-008: the name of the phase that
/// carries whatever part of `duration_ms` no other top-level phase measured.
pub const RESIDUAL_PHASE: &str = "residual";

/// BUG-b6b1278890774ef993d2ebc327862470-008: append the [`RESIDUAL_PHASE`] —
/// `total_ms` minus the sum of the top-level phases — so a recorded event's
/// phases always account for its whole duration and a new unmeasured wait
/// shows up by name instead of as a silent gap. Dotted names (`linkage.log`)
/// are sub-spans that overlap their aggregate and are not summed. An
/// unarmed (empty) phase list stays empty.
// trace:BUG-b6b1278890774ef993d2ebc327862470-008 | ai:claude
pub fn with_residual(mut phases: Vec<PhaseTiming>, total_ms: u64) -> Vec<PhaseTiming> {
    if phases.is_empty() {
        return phases;
    }
    let measured: u64 = phases
        .iter()
        // trace:BUG-3087 | ai:codex — worker spans overlap the activity wait.
        .filter(|p| !p.name.contains('.') && !p.name.starts_with("activity-"))
        .map(|p| p.ms)
        .sum();
    accumulate_phase(
        &mut phases,
        RESIDUAL_PHASE,
        total_ms.saturating_sub(measured),
    );
    phases
}

/// BUG-1993: records the time from construction to drop under `name`.
pub struct PhaseTimer {
    name: &'static str,
    started: std::time::Instant,
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        record_phase(self.name, self.started.elapsed());
    }
}

/// BUG-1993: time the rest of the enclosing scope as phase `name`:
/// `let _phase = usage::phase("linkage");`.
pub fn phase(name: &'static str) -> PhaseTimer {
    PhaseTimer {
        name,
        started: std::time::Instant::now(),
    }
}

/// Resolve `~/.aida/usage.jsonl`. Returns `None` when the home dir
/// can't be located (treat as "telemetry off" — never error out).
///
/// The caller supplies its resolved home, including any `AIDA_HOME` override.
/// This leaf never discovers a home directory or falls back to the host profile.
// trace:TASK-3783 | ai:codex
// trace:BUG-1646 | ai:claude
pub fn log_path(home: Option<&std::path::Path>) -> Option<PathBuf> {
    home.map(|h| h.join(".aida").join("usage.jsonl"))
}

/// Check whether telemetry is enabled. Resolution order:
///   1. `AIDA_TELEMETRY=0` env var (universal kill-switch)
///   2. `[telemetry] enabled = false` in the project's `.aida/config.toml`
///   3. default: enabled
///
/// Errors are swallowed — telemetry never blocks the user.
pub fn is_enabled(project_dir: Option<&std::path::Path>) -> bool {
    if let Ok(v) = std::env::var("AIDA_TELEMETRY") {
        if matches!(v.trim(), "0" | "false" | "no" | "off") {
            return false;
        }
    }
    let Some(dir) = project_dir else {
        return true;
    };
    let path = dir.join(".aida").join("config.toml");
    let Ok(content) = std::fs::read_to_string(&path) else {
        return true;
    };
    parse_telemetry_enabled(&content).unwrap_or(true)
}

/// Parse `[telemetry] enabled = false` out of a TOML string. Returns
/// `Some(true|false)` when the key is present, `None` when absent or
/// unparseable. Pulled out for unit testing.
pub fn parse_telemetry_enabled(content: &str) -> Option<bool> {
    let mut in_telemetry = false;
    for raw in content.lines() {
        let line = raw.split('#').next()?.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            in_telemetry = rest.trim_end_matches(']').trim() == "telemetry";
            continue;
        }
        if !in_telemetry {
            continue;
        }
        if let Some(rest) = line.strip_prefix("enabled") {
            let val = rest.split('=').nth(1)?.trim().trim_matches('"');
            return match val {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
        }
    }
    None
}

/// Append a single event as JSONL. Errors are intentionally swallowed
/// (telemetry must never break the foreground command).
pub fn append_event(event: &UsageEvent, home: Option<&std::path::Path>) {
    let Some(path) = log_path(home) else {
        return;
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let Ok(json) = serde_json::to_string(event) else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{}", json);
    }
}

/// Append an arbitrary structured JSON record (e.g. a TASK-967
/// `drain_summary` event) as one JSONL line. Same opt-out + swallow-errors
/// contract as [`append_event`]; the caller decides whether to write (gating
/// on [`is_enabled`]). The distinct `event` discriminator on the record means
/// [`read_events`]'s `UsageEvent` parse skips it, so per-invocation stats stay
/// uncontaminated while a cost-per-drain reader can select it.
// trace:TASK-967 | ai:claude
pub fn append_value(value: &serde_json::Value, home: Option<&std::path::Path>) {
    let Some(path) = log_path(home) else {
        return;
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let Ok(json) = serde_json::to_string(value) else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{}", json);
    }
}

/// Read every event from the log, newest-first order is the caller's
/// problem (this returns insertion order). Best-effort — malformed
/// lines are skipped silently.
pub fn read_events(home: Option<&std::path::Path>) -> Vec<UsageEvent> {
    let Some(path) = log_path(home) else {
        return Vec::new();
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    content.lines().filter_map(parse_event).collect()
}

// trace:BUG-3102 | ai:codex
fn parse_event(line: &str) -> Option<UsageEvent> {
    let mut ev: UsageEvent = serde_json::from_str(line).ok()?;
    // BUG-699: collapse leaked positional ids for every report lens.
    ev.cmd = normalize_shape(&ev.cmd);
    Some(ev)
}

use chrono::{DateTime, Utc};
use std::io::{self, Read, Seek, SeekFrom};

pub struct UsageWindow {
    pub events: Vec<UsageEvent>,
    pub complete: bool,
}

pub fn read_events_since(
    home: Option<&std::path::Path>,
    cutoff: DateTime<Utc>,
    max_bytes: u64,
) -> UsageWindow {
    let mut events = Vec::new();
    let scan = |path| {
        let mut file = std::fs::File::open(path)?;
        scan_usage(&mut file, Some(cutoff), max_bytes, |event, time| {
            if time >= cutoff {
                events.push(event);
            }
            false
        })
    };
    let complete = match log_path(home).map(scan) {
        None => true,
        Some(Ok(result)) => result.complete,
        Some(Err(e)) => e.kind() == io::ErrorKind::NotFound,
    };
    events.reverse();
    UsageWindow { events, complete }
}

pub struct UsageScan {
    pub complete: bool,
    pub peak_buffer_bytes: usize,
}

/// Visit in reverse append order. A true vote raises the cutoff to at least this time.
/// Writers timestamp immediately before appending. Measured backward steps were under two seconds.
// trace:BUG-3102 | ai:codex
pub fn scan_usage(
    reader: &mut (impl Read + Seek),
    mut cutoff: Option<DateTime<Utc>>,
    max_bytes: u64,
    mut visit: impl FnMut(UsageEvent, DateTime<Utc>) -> bool,
) -> io::Result<UsageScan> {
    const PIECE: usize = 256 * 1024;
    const MAX_LINE: usize = 4 * PIECE;
    let mut end = reader.seek(SeekFrom::End(0))?;
    let floor = end.saturating_sub(max_bytes);
    let mut buf = Vec::new();
    let mut peak_buffer_bytes = 0;
    let mut skipping = false;
    let mut skipped = false;
    let mut covered = false;
    while end > floor && !covered {
        let mut newest = None;
        let n = (end - floor).min(PIECE as u64) as usize;
        end -= n as u64;
        reader.seek(SeekFrom::Start(end))?;
        // Keep only the unfinished line, joining raw bytes before UTF-8 decoding.
        let carry = buf.len();
        buf.resize(n + carry, 0);
        buf.copy_within(..carry, n);
        peak_buffer_bytes = peak_buffer_bytes.max(buf.capacity());
        reader.read_exact(&mut buf[..n])?;
        let mut lines = buf.rsplit(|&b| b == b'\n').peekable();
        let mut keep = 0;
        while let Some(line) = lines.next() {
            if lines.peek().is_none() && end != 0 {
                skipping |= line.len() > MAX_LINE;
                skipped |= skipping;
                if !skipping {
                    keep = line.len();
                }
                break;
            }
            if std::mem::take(&mut skipping) || line.len() > MAX_LINE {
                skipped = true;
                continue;
            }
            let Some(ev) = std::str::from_utf8(line).ok().and_then(parse_event) else {
                continue;
            };
            let Ok(ts) = DateTime::parse_from_rfc3339(&ev.ts) else {
                continue;
            };
            let time = ts.to_utc();
            newest = newest.max(Some(time));
            if visit(ev, time) {
                cutoff = cutoff.max(Some(time));
            }
        }
        covered = cutoff
            .zip(newest)
            .is_some_and(|(c, t)| c - t > chrono::Duration::seconds(60));
        buf.resize(keep, 0);
    }
    Ok(UsageScan {
        complete: !skipped && (covered || end == 0),
        peak_buffer_bytes,
    })
}

/// Derive the command-shape string from raw argv. We slice off the
/// program name and any value-bearing pieces (positional ids,
/// option-values starting without `--`). Subcommand path is captured
/// up to the first non-subcommand-looking token. The point is "what
/// command shape did the user invoke", NOT "what argument values did
/// they pass."
///
/// Example: `aida queue list --tags batch:foo --status approved`
///   → cmd = "queue list"
///
/// Limits the depth to two subcommand levels — enough for nested
/// command trees (e.g. `db sync`, `queue list`) without leaking
/// positional arg shapes into the cmd string.
pub fn derive_cmd_shape(argv: &[String]) -> String {
    let mut iter = argv.iter().skip(1); // skip program name
    let mut parts: Vec<String> = Vec::new();
    while let Some(tok) = iter.next() {
        if tok.starts_with('-') {
            // BUG-2129: a root-level flag before the subcommand
            // (`aida --format toon show X`) is skipped, with its value,
            // so the call is still logged as `show`. Any other flag
            // stops capturing the subcommand path.
            // trace:TASK-1954 | ai:claude  trace:BUG-2129 | ai:claude
            if parts.is_empty() {
                match root_flag_arity(tok) {
                    Some(RootFlag::Switch) => continue,
                    Some(RootFlag::TakesValue) => {
                        iter.next();
                        continue;
                    }
                    None => {}
                }
            }
            break;
        }
        // A subcommand looks like a lowercase word with maybe a hyphen.
        // Anything containing `/`, `.`, ID-shaped uppercase, etc. is an
        // arg value, not a subcommand — stop.
        if !is_subcommand_token(tok) {
            break;
        }
        parts.push(tok.clone());
        if parts.len() >= 2 {
            break;
        }
    }
    if parts.is_empty() {
        "<root>".to_string()
    } else {
        parts.join(" ")
    }
}

/// How a root-level (`GlobalArgs`) flag consumes argv, for
/// [`derive_cmd_shape`]. trace:TASK-1954 | ai:claude  trace:BUG-2129 | ai:claude
enum RootFlag {
    /// A boolean switch, or a `--flag=value` form: the token alone.
    Switch,
    /// A flag whose value is the next token.
    TakesValue,
}

/// Classify a flag the root command accepts before its subcommand
/// (`GlobalArgs` in cli.rs). `None` for anything else — `--version`,
/// `--help`, `--path` (all exit before a subcommand runs) and unknown
/// flags — so the shape stays `<root>`. A plain slice match: the
/// statusline logs on a hot path.
fn root_flag_arity(tok: &str) -> Option<RootFlag> {
    const VALUED: &[&str] = &[
        "--format",
        "--file",
        "--project",
        "-p",
        "--cast-out",
        "--cast-title",
    ];
    const SWITCHES: &[&str] = &["--canonical-ids", "--asciinema"];
    // Attached short values consume no following token. trace:TASK-3112 | ai:codex
    if tok.len() > 2 && tok.starts_with("-p") {
        return Some(RootFlag::Switch);
    }
    if let Some((name, _)) = tok.split_once('=') {
        return VALUED.contains(&name).then_some(RootFlag::Switch);
    }
    if VALUED.contains(&tok) {
        Some(RootFlag::TakesValue)
    } else if SWITCHES.contains(&tok) {
        Some(RootFlag::Switch)
    } else {
        None
    }
}

fn is_subcommand_token(tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    // BUG-699: a real aida subcommand is lowercase ASCII with optional internal
    // hyphens and NEVER contains a digit (verified: no subcommand has one). Every
    // id/positional value a user passes carries a digit or uppercase — `STORY-74`,
    // `story-74`, `12345`, `tsk-1`, `pr-43` — so excluding digits keeps arg values
    // out of the command shape and honors the "no argument values" privacy floor.
    // Cheap (no clap-tree walk) so the hot `statusline` log path stays fast.
    // trace:BUG-699 | ai:claude
    tok.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
}

/// BUG-699: re-normalize a stored command-shape string, collapsing any positional
/// arg value that leaked in before the [`is_subcommand_token`] fix (e.g.
/// `"show story-74"` → `"show"`, `"show not-a-real-id"` → `"show"`). Idempotent
/// for already-clean shapes and a no-op for `"<root>"`. Applied at
/// [`read_events`] so every report lens sees clean shapes with no leaked ids.
// trace:BUG-699 | ai:claude
pub fn normalize_shape(cmd: &str) -> String {
    if cmd == "<root>" || cmd.is_empty() {
        return cmd.to_string();
    }
    let kept: Vec<&str> = cmd
        .split_whitespace()
        .take_while(|t| is_subcommand_token(t))
        .take(2)
        .collect();
    if kept.is_empty() {
        // First token isn't subcommand-shaped (shouldn't happen for a logged
        // shape) — return as-is rather than silently dropping it.
        cmd.to_string()
    } else {
        kept.join(" ")
    }
}

/// How a logged command shape relates to the requirement/intent graph.
///
/// The trace-read-rate audit (TASK-872) asks the cheap internal falsifier
/// for P2b: is AIDA's rich intent graph CONSULTED (read) or merely WRITTEN?
/// A high read:write ratio is evidence the typed layer earns its keep; a
/// written-but-near-zero-read shape would falsify P2b cleanly.
///
/// trace:TASK-872 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphAccess {
    /// Consults the intent graph (list/show/search/graph/why/history/…).
    Read,
    /// Mutates the intent graph (add/edit/comment/rel/queue add/defer/…).
    Write,
    /// Neither — machinery, sync, dev tooling, statusline, telemetry, etc.
    /// Excluded from the ratio so plumbing noise doesn't drown the signal.
    Neither,
}

/// Classify a logged command shape (e.g. `"queue list"`, `"rel add"`) as a
/// graph READ, a graph WRITE, or NEITHER.
///
/// Matching is on the command shape string `usage::derive_cmd_shape`
/// produces — the first one or two subcommand tokens, never arg values.
/// We classify on the two-token shape first (so `queue list` ≠ `queue add`),
/// then fall back to the single leading token.
///
/// READ = the command's job is to consult the graph: read a spec, walk
/// relationships, search, or render history/status derived from specs.
/// WRITE = the command's job is to mutate the graph: file/edit a spec,
/// comment, add a relationship, queue/defer/archive a spec.
/// NEITHER = git sync, dev shell, statusline, telemetry, init, etc. — these
/// touch the *store plumbing* but aren't graph consultation or authorship,
/// so counting them would muddy the read:write signal.
pub fn classify_access(cmd: &str) -> GraphAccess {
    let cmd = cmd.trim();
    // Two-token shapes that need disambiguation from their sibling verbs.
    match cmd {
        // queue: `list`/`next`/`progress` read the routed graph; `add` writes
        // a routing edge; `done`/`move`/`remove`/`rework`/`work` mutate state.
        "queue list" | "queue next" | "queue progress" => return GraphAccess::Read,
        "queue add" | "queue done" | "queue move" | "queue remove" | "queue rework"
        | "queue work" => return GraphAccess::Write,
        // findings: `list`/`calibration` read; `add`/`triage` write.
        "findings list" | "findings calibration" => return GraphAccess::Read,
        "findings add" | "findings triage" => return GraphAccess::Write,
        // relationships: `rel add`/`rel rm` mutate graph edges; `rel list`/
        // `rel show` consult them (a graph READ — walking typed edges is the
        // canonical "is the graph consulted" signal).
        "rel add" | "rel rm" | "rel remove" => return GraphAccess::Write,
        "rel list" | "rel show" => return GraphAccess::Read,
        // comments: `comment add` authors graph content.
        "comment add" => return GraphAccess::Write,
        // doc: `doc add` authors a Doc node + edge; `doc list`/`doc show` read.
        "doc add" => return GraphAccess::Write,
        "doc list" | "doc show" => return GraphAccess::Read,
        // db: sync/merge-gate/reconcile are plumbing, not graph consultation.
        _ => {}
    }
    // Single leading-token shapes.
    let head = cmd.split_whitespace().next().unwrap_or("");
    match head {
        // READ — consult the graph.
        "list" | "show" | "search" | "graph" | "why" | "history" | "tree" | "find" | "intent"
        | "status" | "lint" => GraphAccess::Read,
        // WRITE — mutate the graph. (`rel`/`comment`/`queue`/`findings`/`doc`
        // are deliberately absent: their read-vs-write split is decided by the
        // two-token match above, so a bare leading token alone is ambiguous
        // and classed NEITHER rather than guessed.)
        "add" | "edit" | "defer" | "undefer" | "archive" | "unarchive" | "decompose" | "import" => {
            GraphAccess::Write
        }
        // NEITHER — plumbing / machinery / dev tooling.
        _ => GraphAccess::Neither,
    }
}

/// Count args (excluding the program name) for the event's
/// `args_count`. Counts every argv element after argv[0], so flags
/// and positional values both contribute. This is a coarse signal —
/// "did the user pass anything beyond the subcommand path" — and
/// deliberately doesn't try to distinguish flag-vs-positional.
pub fn count_args(argv: &[String]) -> usize {
    argv.len().saturating_sub(1)
}

/// BUG-1600: classify which driver invoked this process, for `UsageEvent`'s
/// `schedule_source`. `None` for anything that isn't `schedule tick` — the
/// field only has meaning there. Checked in this order:
///   1. `AIDA_SCHEDULE_INVOKER` env var — set by the generated crontab entry
///      (`"cron"`) or a systemd user timer unit (`"systemd"`, STORY-1218);
///      the one explicit, forgeable-by-nobody-else signal.
///   2. `--hook` on argv — the per-turn hook's own flag, already
///      self-identifying (see `MaintenanceScheduleCommand::Tick`).
///   3. neither — `"manual"` (an operator or script ran it directly).
pub fn schedule_invocation_source(argv: &[String]) -> Option<String> {
    if derive_cmd_shape(argv) != "schedule tick" {
        return None;
    }
    if let Ok(v) = std::env::var("AIDA_SCHEDULE_INVOKER") {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    if argv.iter().any(|a| a == "--hook") {
        return Some("hook".to_string());
    }
    Some("manual".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:BUG-b6b1278890774ef993d2ebc327862470-008 | ai:claude
    #[test]
    fn residual_names_the_unmeasured_remainder_of_top_level_phases() {
        let phase = |name: &str, ms| PhaseTiming {
            name: name.to_string(),
            ms,
        };
        let phases = with_residual(
            vec![
                phase("open", 30),
                phase("linkage.content", 400),
                phase("linkage", 500),
                phase("activity", 100),
                phase("activity-read", 80),
            ],
            1_000,
        );
        let residual = phases.iter().find(|p| p.name == RESIDUAL_PHASE).unwrap();
        // Sub-spans overlap their aggregate and are not counted twice.
        assert_eq!(residual.ms, 370);
        // Overlapping rounding never underflows.
        let phases = with_residual(vec![phase("open", 30)], 10);
        assert_eq!(phases.last().unwrap().ms, 0);
        // An unarmed command records no phases at all.
        assert!(with_residual(Vec::new(), 1_000).is_empty());
    }

    // BUG-1993: a repeated phase accumulates into its first entry, so the
    // order is first-seen order. (The armed/unarmed global is exercised
    // end-to-end by aida-cli/tests/bug_1993_show_phase_timings.rs, in its
    // own process, so no in-process test races on it.)
    // trace:BUG-1993 | ai:claude
    #[test]
    fn accumulate_phase_sums_repeats_in_first_seen_order() {
        let mut phases = Vec::new();
        accumulate_phase(&mut phases, "lookup", 5);
        accumulate_phase(&mut phases, "linkage", 7);
        accumulate_phase(&mut phases, "lookup", 3);
        assert_eq!(
            phases,
            vec![
                PhaseTiming {
                    name: "lookup".into(),
                    ms: 8
                },
                PhaseTiming {
                    name: "linkage".into(),
                    ms: 7
                },
            ]
        );
    }

    #[test]
    fn phases_serialize_only_when_present() {
        let mut ev = UsageEvent {
            ts: "t".into(),
            cmd: "show".into(),
            args_count: 1,
            exit_code: 0,
            duration_ms: 10,
            binary_sha: None,
            role: None,
            scope: None,
            schedule_source: None,
            phases: Vec::new(),
        };
        assert!(!serde_json::to_string(&ev).unwrap().contains("phases"));
        ev.phases.push(PhaseTiming {
            name: "open".into(),
            ms: 4,
        });
        let json = serde_json::to_string(&ev).unwrap();
        assert!(
            json.contains(r#""phases":[{"name":"open","ms":4}]"#),
            "{json}"
        );
        let old: UsageEvent = serde_json::from_str(
            r#"{"ts":"t","cmd":"show","args_count":1,"exit_code":0,"duration_ms":1}"#,
        )
        .unwrap();
        assert!(old.phases.is_empty());
    }

    #[test]
    fn parse_telemetry_enabled_finds_false() {
        let toml = r#"
[telemetry]
enabled = false
"#;
        assert_eq!(parse_telemetry_enabled(toml), Some(false));
    }

    #[test]
    fn parse_telemetry_enabled_finds_true() {
        let toml = r#"
[telemetry]
enabled = true
"#;
        assert_eq!(parse_telemetry_enabled(toml), Some(true));
    }

    #[test]
    fn parse_telemetry_enabled_other_section_ignored() {
        let toml = r#"
[behavior]
enabled = false

[telemetry]
enabled = true
"#;
        assert_eq!(parse_telemetry_enabled(toml), Some(true));
    }

    #[test]
    fn parse_telemetry_enabled_absent() {
        let toml = "[behavior]\npermission_mode = \"auto\"\n";
        assert_eq!(parse_telemetry_enabled(toml), None);
    }

    #[test]
    fn parse_telemetry_strips_inline_comment() {
        let toml = "[telemetry]\nenabled = false  # opted out\n";
        assert_eq!(parse_telemetry_enabled(toml), Some(false));
    }

    #[test]
    fn derive_cmd_shape_captures_two_levels() {
        let argv = vec![
            "aida".to_string(),
            "queue".to_string(),
            "list".to_string(),
            "--tags".to_string(),
            "batch:foo".to_string(),
        ];
        assert_eq!(derive_cmd_shape(&argv), "queue list");
    }

    #[test]
    fn derive_cmd_shape_stops_at_first_flag() {
        let argv = vec![
            "aida".to_string(),
            "list".to_string(),
            "--status".to_string(),
            "approved".to_string(),
        ];
        assert_eq!(derive_cmd_shape(&argv), "list");
    }

    // BUG-2129: a root-level flag before the subcommand must not hide the
    // call as `<root>`. trace:TASK-1954 | ai:claude  trace:BUG-2129 | ai:claude
    // trace:BUG-2129.acbd0e82 | ai:codex
    // trace:BUG-2129.ac086007 | ai:codex
    #[test]
    fn derive_cmd_shape_skips_leading_global_flags() {
        let shape = |args: &[&str]| {
            let argv: Vec<String> = std::iter::once("aida")
                .chain(args.iter().copied())
                .map(String::from)
                .collect();
            derive_cmd_shape(&argv)
        };
        assert_eq!(shape(&["--format", "toon", "show", "BUG-1"]), "show");
        for flag in [
            "--format",
            "--file",
            "--project",
            "-p",
            "--cast-out",
            "--cast-title",
        ] {
            assert_eq!(shape(&[flag, "v", "show", "BUG-1"]), "show", "{flag}");
            let joined = format!("{flag}=v");
            if flag.starts_with("--") {
                assert_eq!(
                    shape(&[joined.as_str(), "show", "BUG-1"]),
                    "show",
                    "{joined}"
                );
            }
        }
        assert_eq!(shape(&["--canonical-ids", "queue", "list"]), "queue list");
        assert_eq!(
            shape(&["--format", "json", "--canonical-ids", "db", "sync"]),
            "db sync"
        );
        // A flag after the subcommand still stops the path.
        assert_eq!(shape(&["list", "--format", "toon", "extra"]), "list");
        assert_eq!(shape(&[]), "<root>");
        assert_eq!(shape(&["--version"]), "<root>");
        assert_eq!(shape(&["--help", "show"]), "<root>");
        assert_eq!(shape(&["--format", "toon"]), "<root>");
    }

    #[test]
    fn derive_cmd_shape_no_subcommand() {
        let argv = vec!["aida".to_string()];
        assert_eq!(derive_cmd_shape(&argv), "<root>");
    }

    #[test]
    fn derive_cmd_shape_stops_at_arg_value() {
        // `aida show STORY-42` — STORY-42 is a positional value, not a
        // subcommand. The cmd shape should be just "show".
        let argv = vec![
            "aida".to_string(),
            "show".to_string(),
            "STORY-42".to_string(),
        ];
        assert_eq!(derive_cmd_shape(&argv), "show");
    }

    // BUG-699: the leak the operator caught — a LOWERCASE id slipped the old
    // `is_ascii_digit()` allowance and got captured into the shape.
    #[test]
    fn derive_cmd_shape_stops_at_lowercase_id() {
        for id in ["story-74", "task-931", "12345", "tsk-1", "pr-43"] {
            let argv = vec!["aida".to_string(), "show".to_string(), id.to_string()];
            assert_eq!(derive_cmd_shape(&argv), "show", "id `{id}` must not leak");
        }
        // A real hyphenated subcommand (no digit) is still captured.
        let argv = vec![
            "aida".to_string(),
            "doctor".to_string(),
            "verify-relationships".to_string(),
        ];
        assert_eq!(derive_cmd_shape(&argv), "doctor verify-relationships");
    }

    #[test]
    fn normalize_shape_collapses_leaked_ids() {
        assert_eq!(normalize_shape("show story-74"), "show");
        assert_eq!(normalize_shape("show 12345"), "show");
        assert_eq!(normalize_shape("queue list"), "queue list"); // already clean
        assert_eq!(normalize_shape("<root>"), "<root>");
        assert_eq!(normalize_shape("rel add"), "rel add");
    }

    #[test]
    fn count_args_excludes_program_name() {
        let argv = vec!["aida".to_string(), "queue".to_string(), "list".to_string()];
        assert_eq!(count_args(&argv), 2);
    }

    // trace:BUG-1600 | ai:claude

    #[test]
    fn classify_access_reads() {
        // trace:TASK-872 | ai:claude
        for cmd in [
            "list",
            "show",
            "search",
            "graph",
            "why",
            "history",
            "queue list",
            "queue next",
            "queue progress",
            "findings list",
            "doc show",
            "rel list",
            "rel show",
        ] {
            assert_eq!(
                classify_access(cmd),
                GraphAccess::Read,
                "{cmd} should be READ"
            );
        }
    }

    #[test]
    fn classify_access_writes() {
        // trace:TASK-872 | ai:claude
        for cmd in [
            "add",
            "edit",
            "comment add",
            "rel add",
            "rel rm",
            "defer",
            "archive",
            "queue add",
            "queue done",
            "findings add",
            "doc add",
        ] {
            assert_eq!(
                classify_access(cmd),
                GraphAccess::Write,
                "{cmd} should be WRITE"
            );
        }
    }

    #[test]
    fn classify_access_neither() {
        // Plumbing / machinery / dev tooling must NOT count toward the
        // read:write ratio. trace:TASK-872 | ai:claude
        for cmd in [
            "pull",
            "push",
            "fetch",
            "db sync",
            "db merge-gate",
            "cache status",
            "statusline",
            "usage",
            "init",
            "dev activate",
            "session start",
            "<root>",
        ] {
            assert_eq!(
                classify_access(cmd),
                GraphAccess::Neither,
                "{cmd} should be NEITHER"
            );
        }
    }

    #[test]
    fn classify_access_queue_verbs_split_read_vs_write() {
        // The two-token disambiguation is the load-bearing case: `queue list`
        // is a graph read, `queue add` is a graph write. trace:TASK-872
        assert_eq!(classify_access("queue list"), GraphAccess::Read);
        assert_eq!(classify_access("queue add"), GraphAccess::Write);
    }
}

// trace:TASK-3783 | ai:codex
#[cfg(test)]
mod explicit_home_tests {
    use super::*;

    #[test]
    fn telemetry_round_trips_only_through_the_supplied_home() {
        let home = tempfile::tempdir().unwrap();
        let event = UsageEvent {
            ts: "2026-11-13T00:00:00Z".into(),
            cmd: "show".into(),
            args_count: 1,
            exit_code: 0,
            duration_ms: 5,
            binary_sha: None,
            role: None,
            scope: None,
            schedule_source: None,
            phases: vec![],
        };
        append_event(&event, Some(home.path()));
        let events = read_events(Some(home.path()));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].cmd, "show");
        assert_eq!(events[0].duration_ms, 5);
        assert!(home.path().join(".aida/usage.jsonl").is_file());
        assert_eq!(log_path(None), None);
        assert!(read_events(None).is_empty());
    }

    // trace:BUG-3102 | ai:codex
    #[test]
    fn bug_3102_usage_boundaries() {
        let home = tempfile::tempdir().unwrap();
        let root = Some(home.path());
        let path = log_path(root).unwrap();
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let read = || read_events_since(root, DateTime::UNIX_EPOCH, u64::MAX);
        assert!(read().complete && read().events.is_empty());
        std::fs::write(&path, "").unwrap();
        assert!(read().complete && read().events.is_empty());
        let line = r#"{"ts":"2020-01-01T00:00:00Z","cmd":"show story-74","args_count":0,"duration_ms":1,"exit_code":0,"scope":"é"}"#;
        let suffix = "\"}\n\n{}\n{\"ts\":";
        let pad = " ".repeat((256 << 10) - suffix.len() - 1);
        let data = format!(
            "{}{}\n{line}{}\n{}é{suffix}{pad}",
            line.replace("é", "oversize"),
            " ".repeat(1 << 20),
            " ".repeat(300 << 10),
            line.trim_end_matches("é\"}")
        );
        std::fs::write(path, data).unwrap();
        let window = read();
        assert!(!window.complete);
        let events = window.events;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].scope.as_deref(), Some("é"));
        assert_eq!(events[0].cmd, "show");
    }
}
