//! Shared work-liveness machinery: the `/proc` process probe plus the lease
//! and per-spec liveness classifiers.
//!
//! This module was lifted out of `aida-cli` (BUG-677) so BOTH surfaces that
//! need "is a live process working this?" can share ONE implementation:
//!
//!   - `aida-cli` — `aida ps`, `aida status <spec>`, `aida session leases`,
//!     the orchestrator's crash-corroboration checks, etc. re-export the probe
//!     from here (the module path `crate::process_probe` still resolves via a
//!     re-export, so the ~80 existing call sites are untouched).
//!   - `aida-tui` — the cockpit's per-row liveness glyph. Before BUG-677 the
//!     TUI shelled out to `aida ps --json` (a ~1.3s subprocess) to borrow the
//!     already-computed verdict, because it must NOT depend on `aida-cli`. Now
//!     it calls [`spec_liveness_map`] in-process — same probe, same
//!     classifiers, no subprocess.
//!
//! The verdict a caller gets here is byte-for-byte the verdict the old
//! aida-cli path produced: the classifiers ([`classify_lease_state`],
//! [`classify_spec_liveness`]) and the `/proc` probe are the SAME code, and
//! [`spec_liveness_map`] reads the SAME `.aida/sessions/*.toml` lease files
//! `aida ps` reads, so the CLI table and the TUI glyph can never disagree.
//!
//! trace:BUG-677 | ai:claude

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sysinfo::{ProcessRefreshKind, RefreshKind, System};

/// True when a serialized drain member state denotes an active pipeline phase.
///
/// Drain state is shared by the CLI producer and read-only consumers such as
/// the TUI. Keep the format-dependent comparison here so those surfaces cannot
/// silently disagree if the serialized spelling changes.
// trace:BUG-1429 | ai:codex
pub fn drain_member_is_running(state: &str) -> bool {
    state.starts_with("in-phase-")
}

// ============================================================================
// /proc process probe (moved verbatim from aida-cli/src/process_probe.rs).
// STORY-69 foundation: enumerate live `claude` (Claude Code) processes, map
// each to its working directory, and best-effort surface the active session
// jsonl. trace:STORY-69 | ai:claude
// ============================================================================

/// Live `claude` process candidate paired with its (best-effort) project cwd
/// and recently-touched session jsonl.
#[derive(Debug, Clone)]
pub struct LiveSession {
    pub pid: u32,
    /// Cwd of the process. If `stale_cwd` is true, this is the path with the
    /// `(deleted)` suffix stripped — i.e., the path the process WAS in before
    /// the inode was unlinked.
    pub cwd: PathBuf,
    /// Best-effort: the most-recently-touched session jsonl under
    /// `~/.claude/projects/<encoded-cwd>/`, if mtime within
    /// [`RECENT_JSONL_WINDOW`].
    pub jsonl: Option<PathBuf>,
    /// True if /proc reported the cwd as `<path> (deleted)` — i.e., the
    /// directory inode is unlinked but the process still holds it open.
    /// This is the signature of BUG-61 (session end removed the worktree
    /// but didn't terminate claude).
    pub stale_cwd: bool,
}

/// Process-tree snapshot with integer ages sampled once at probe time.
#[derive(Debug, Clone)]
pub struct ProcTree {
    nodes: Vec<ProcNode>,
}

/// One process leader and its parent, with age in whole seconds.
#[derive(Debug, Clone)]
pub struct ProcNode {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub age_secs: Option<i64>,
}

/// A root's descendants, split into the ages that were sampled and a count of
/// the ones that were not.
///
/// BUG-1727: a bare `Vec<i64>` cannot encode "this descendant is live but I
/// could not age it", so a caller that saw only the ages had no way to tell an
/// empty subtree apart from an unsampleable one and fell toward Idle on both.
/// The count travels beside the ages so the caller can fail toward Busy on
/// incomplete evidence, matching the missing-root fail-safe.
// trace:BUG-1727 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescendantAges {
    /// One age in whole seconds per descendant whose start time was sampled.
    pub ages: Vec<i64>,
    /// Descendants reachable from the root whose age could not be sampled.
    pub unsampled: usize,
}

impl ProcTree {
    // trace:BUG-1704 | ai:codex
    pub fn from_nodes(nodes: Vec<ProcNode>) -> Self {
        Self { nodes }
    }

    /// Descendant ages and unsampled count, excluding the root; `None` means the
    /// root was not sampled.
    // trace:BUG-1727 | ai:claude
    pub fn descendant_age_summary(&self, root: u32) -> Option<DescendantAges> {
        if !self.nodes.iter().any(|node| node.pid == root) {
            return None;
        }
        let mut summary = DescendantAges::default();
        for node in &self.nodes {
            if node.pid == root {
                continue;
            }
            let mut current = node.ppid;
            let mut seen = std::collections::HashSet::new();
            while let Some(pid) = current {
                if pid == root {
                    match node.age_secs {
                        Some(age_secs) => summary.ages.push(age_secs),
                        // Reached the root, so this descendant is real; only its age is
                        // missing. Report it rather than dropping it. trace:BUG-1727
                        None => summary.unsampled += 1,
                    }
                    break;
                }
                if !seen.insert(pid) {
                    break;
                }
                current = self
                    .nodes
                    .iter()
                    .find(|candidate| candidate.pid == pid)
                    .and_then(|parent| parent.ppid);
            }
        }
        Some(summary)
    }
}

/// Return a memoized process tree snapshot for short-lived CLI runs only.
///
/// The snapshot is memoized for the process lifetime. A long-lived caller,
/// such as an MCP server or watch loop, must use
/// [`probe_process_tree_uncached`] because a stale tree omits recently-started
/// children and therefore fails toward Idle.
// trace:BUG-1704 | ai:codex
pub fn probe_process_tree() -> ProcTree {
    use std::sync::OnceLock;
    static CACHE: OnceLock<ProcTree> = OnceLock::new();
    CACHE.get_or_init(probe_process_tree_uncached).clone()
}

// trace:BUG-1704 | ai:codex
pub fn probe_process_tree_uncached() -> ProcTree {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let sys =
        System::new_with_specifics(RefreshKind::new().with_processes(ProcessRefreshKind::new()));
    let nodes = sys
        .processes()
        .values()
        .filter_map(|proc| {
            if proc.thread_kind().is_some() {
                return None;
            }
            let start = proc.start_time();
            Some(ProcNode {
                pid: proc.pid().as_u32(),
                ppid: proc.parent().map(|parent| parent.as_u32()),
                age_secs: (start != 0).then(|| (now - start as i64).max(0)),
            })
        })
        .collect();
    ProcTree::from_nodes(nodes)
}

/// Window for "this jsonl was just written" — short enough that a quiescent
/// session won't be classified as live, long enough to absorb a normal
/// inter-tool-call gap.
pub const RECENT_JSONL_WINDOW: Duration = Duration::from_secs(60);

/// Enumerate live `claude` Claude Code processes on this host.
///
/// Returns an empty vec on platforms where sysinfo can't read process info
/// (Windows pre-Vista, restricted procfs). Never panics — degrades to mtime-
/// only callers without crashing.
///
/// BUG-613: the full `sysinfo` process refresh is expensive — on Linux it
/// enumerates every process AND every thread under `/proc/<pid>/task/...`
/// (tens of thousands of `openat`/`read` on a busy host). A single `aida
/// status` calls this from several sections (agent classify, worktree rows,
/// the cross-substrate Claude Code view), so the raw walk used to fire 3+
/// times per invocation. Process liveness does not meaningfully change within
/// one short-lived CLI run, so we memoize the first result for the lifetime of
/// the process and hand every later caller a cheap clone. The uncached walk is
/// still available as [`probe_live_claude_sessions_uncached`] for the rare
/// caller that must observe fresh state.
// trace:BUG-613 | ai:claude
pub fn probe_live_claude_sessions() -> Vec<LiveSession> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Vec<LiveSession>> = OnceLock::new();
    // STORY-993: project the (memoized) claude+codex walk rather than walking
    // again, so a run that needs both views still touches `/proc` once.
    CACHE
        .get_or_init(|| claude_sessions_from_agent_processes(&probe_live_agent_processes()))
        .clone()
}

/// BUG-613: the uncached single-walk probe. Prefer [`probe_live_claude_sessions`]
/// (process-lifetime memoized) on the read-mostly status/listing paths; reach
/// for this only when fresh liveness is required mid-process.
///
/// STORY-993: derived from the ONE agent-process walk
/// ([`walk_live_agent_processes`]) so the claude-only view and the
/// claude+codex view share a single `/proc` scan per CLI run.
// trace:BUG-613 trace:STORY-993
pub fn probe_live_claude_sessions_uncached() -> Vec<LiveSession> {
    claude_sessions_from_agent_processes(&walk_live_agent_processes())
}

/// STORY-993: project the claude rows of an agent-process walk into the
/// historical [`LiveSession`] shape (with the recent-jsonl lookup).
// trace:STORY-993 | ai:claude
fn claude_sessions_from_agent_processes(procs: &[LiveAgentProcess]) -> Vec<LiveSession> {
    procs
        .iter()
        .filter(|p| p.agent == AgentKind::Claude)
        .map(|p| {
            let jsonl = if p.stale_cwd {
                None
            } else {
                recent_jsonl_in_project(&p.cwd)
            };
            LiveSession {
                pid: p.pid,
                cwd: p.cwd.clone(),
                jsonl,
                stale_cwd: p.stale_cwd,
            }
        })
        .collect()
}

/// BUG-2382: the live claude **and** codex sessions, projected from the same
/// memoized walk as [`probe_live_claude_sessions`]. A codex started by hand
/// inside a session's clone is that session's agent, but the claude-only
/// view never saw it, so `aida ps` called the session dead and salvageable.
// trace:BUG-2382 | ai:claude
pub fn probe_live_agent_sessions() -> Vec<LiveSession> {
    agent_sessions_from_agent_processes(&probe_live_agent_processes())
}

/// BUG-2382: the claude rows (with the recent-jsonl lookup) followed by the
/// codex rows (no claude transcript, so `jsonl` is `None`). Pure over the walk.
// trace:BUG-2382 | ai:claude
pub fn agent_sessions_from_agent_processes(procs: &[LiveAgentProcess]) -> Vec<LiveSession> {
    let mut out = claude_sessions_from_agent_processes(procs);
    out.extend(
        procs
            .iter()
            .filter(|p| p.agent == AgentKind::Codex)
            .map(|p| LiveSession {
                pid: p.pid,
                cwd: p.cwd.clone(),
                jsonl: None,
                stale_cwd: p.stale_cwd,
            }),
    );
    out
}

/// BUG-2382: a live process whose cwd is inside a worktree, whatever binary
/// it is. `agent` is set when it is a recognised coding-agent harness.
// trace:BUG-2382 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdOccupant {
    pub pid: u32,
    /// The kernel's short process name (`/proc/<pid>/comm`).
    pub name: String,
    pub agent: Option<AgentKind>,
}

/// BUG-2382: find a live process (not in `exclude`) whose cwd is `dir` or
/// below it. Prefers a coding-agent harness, then the lowest pid, so the
/// answer is deterministic. A process whose cwd was unlinked is not counted.
/// Linux only (`/proc`); `None` elsewhere, which keeps the caller's verdict.
// trace:BUG-2382 | ai:claude
pub fn live_process_with_cwd_in(
    dir: &Path,
    exclude: &std::collections::HashSet<u32>,
) -> Option<CwdOccupant> {
    if dir.as_os_str().is_empty() {
        return None;
    }
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut best: Option<CwdOccupant> = None;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if exclude.contains(&pid) {
            continue;
        }
        let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
            continue;
        };
        let (cwd, stale) = strip_deleted_suffix(&cwd);
        if stale || !(cwd == dir || cwd.starts_with(&dir)) || !pid_is_alive(pid) {
            continue;
        }
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let cmd: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|raw| {
                raw.split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let candidate = CwdOccupant {
            pid,
            agent: harness_kind(&name, &cmd),
            name,
        };
        let better = match &best {
            None => true,
            Some(b) => (candidate.agent.is_none(), candidate.pid) < (b.agent.is_none(), b.pid),
        };
        if better {
            best = Some(candidate);
        }
    }
    best
}

/// Which coding-agent binary a live process is. Only the agents whose
/// transcripts `aida session conversations` lists are recognised; anything
/// else is skipped by the walk.
// trace:STORY-993 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentKind {
    Claude,
    Codex,
}

impl AgentKind {
    /// The `SessionMeta.agent` / registry `agent_type` spelling.
    pub fn label(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
        }
    }
}

/// One live coding-agent process (claude or codex) with the facts the
/// conversation table needs to attach a PID to a transcript: cwd (for the
/// session-cwd match), start time (for the "started at or before the last
/// resume" bound and the process-elapsed cell), and controlling tty (so a
/// human can find the terminal). Every field is read from the same `/proc`
/// walk — no per-process spawn. `start_time` / `tty` are `None` when the
/// platform can't report them; they are never guessed.
// trace:STORY-993 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAgentProcess {
    pub pid: u32,
    pub agent: AgentKind,
    /// Cwd with any ` (deleted)` suffix stripped (see [`LiveSession::cwd`]).
    pub cwd: PathBuf,
    pub stale_cwd: bool,
    /// Process start time (UTC), from the kernel's per-process start tick.
    pub start_time: Option<chrono::DateTime<chrono::Utc>>,
    /// Controlling terminal as `/dev/…` (e.g. `/dev/pts/3`), from the
    /// process's stdin link. `None` for headless / redirected processes.
    pub tty: Option<String>,
}

/// STORY-993: enumerate every live claude **and** codex process on this host,
/// memoized for the process lifetime exactly like
/// [`probe_live_claude_sessions`] (the two share one walk — the claude probe
/// is a projection of this one).
// trace:STORY-993 | ai:claude
pub fn probe_live_agent_processes() -> Vec<LiveAgentProcess> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Vec<LiveAgentProcess>> = OnceLock::new();
    CACHE.get_or_init(walk_live_agent_processes).clone()
}

/// The single uncached `/proc` walk behind both probes. One sysinfo refresh
/// (processes + cwd + cmd); start time comes from the same refresh; the tty
/// is one `readlink` per *matched* agent process (a handful), never per row.
// trace:BUG-613 trace:STORY-993 | ai:claude
fn walk_live_agent_processes() -> Vec<LiveAgentProcess> {
    // One refresh, not two: `new_with_specifics` already performs the initial
    // process walk for the given `RefreshKind`, so the previous extra
    // `refresh_processes_specifics` call doubled the `/proc` scan for no gain.
    // trace:BUG-613 | ai:claude
    let sys = System::new_with_specifics(
        RefreshKind::new().with_processes(
            ProcessRefreshKind::new()
                .with_cwd(sysinfo::UpdateKind::Always)
                .with_cmd(sysinfo::UpdateKind::Always),
        ),
    );

    let mut out = Vec::new();
    for proc in sys.processes().values() {
        // sysinfo on Linux enumerates per-thread entries from /proc/<tgid>/task/*.
        // We only want process leaders — `thread_kind()` returns Some(_) for
        // worker threads, None for the actual process. Without this filter a
        // single multi-threaded `claude` shows up 16+ times.
        if proc.thread_kind().is_some() {
            continue;
        }
        let agent = if is_claude_process(proc.name(), proc.cmd()) {
            AgentKind::Claude
        } else if is_codex_process(proc.name(), proc.cmd()) {
            AgentKind::Codex
        } else {
            continue;
        };
        let raw_cwd = match proc.cwd() {
            Some(p) => p.to_path_buf(),
            None => continue,
        };
        let (cwd, stale_cwd) = strip_deleted_suffix(&raw_cwd);
        let pid = proc.pid().as_u32();
        let start_time = match proc.start_time() {
            0 => None,
            secs => chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0),
        };
        out.push(LiveAgentProcess {
            pid,
            agent,
            cwd,
            stale_cwd,
            start_time,
            tty: process_tty(pid),
        });
    }
    out
}

/// Controlling terminal of `pid` as a `/dev/…` path, read from the stdin
/// link under `/proc` (unix only; `None` elsewhere or when stdin is not a
/// terminal).
// trace:STORY-993 | ai:claude
#[cfg(unix)]
pub fn process_tty(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/fd/0"))
        .ok()
        .and_then(|p| tty_from_stdin_link(&p.display().to_string()))
}

/// The terminal a process's stdin link names — `/dev/pts/N` or `/dev/ttyN`
/// — or `None` for anything that is not a terminal (`/dev/null` for a
/// headless agent, `pipe:[…]`, `socket:[…]`, a regular file). A `/dev/`
/// prefix alone is not enough: a headless implementer's stdin IS `/dev/null`
/// and must render `-`, not `null`.
// trace:STORY-993 | ai:claude
pub fn tty_from_stdin_link(link: &str) -> Option<String> {
    let is_tty = link.starts_with("/dev/pts/")
        || (link.starts_with("/dev/tty") && link.len() > "/dev/tty".len());
    is_tty.then(|| link.to_string())
}

#[cfg(not(unix))]
pub fn process_tty(_pid: u32) -> Option<String> {
    None
}

/// Start time of ONE process (UTC) via a single-pid sysinfo refresh — for a
/// lease-recorded pid that the agent walk did not classify as claude/codex
/// (e.g. a wrapper the lease stamped). Not a table walk.
// trace:STORY-993 | ai:claude
pub fn process_start_time(pid: u32) -> Option<chrono::DateTime<chrono::Utc>> {
    use sysinfo::Pid;
    let target = Pid::from_u32(pid);
    let mut sys = System::new();
    // trace:STORY-4484 | ai:claude — reads /proc/<pid> only; the plural walks all of /proc.
    sys.refresh_process_specifics(target, ProcessRefreshKind::new());
    match sys.process(target)?.start_time() {
        0 => None,
        secs => chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0),
    }
}

/// Heuristic: does this look like a Codex CLI process? The binary is named
/// `codex` (`codex`, `codex exec …`); match the name or the command's first
/// token's basename exactly so `codex-something` never false-positives.
// trace:STORY-993 | ai:claude
fn is_codex_process(name: &str, cmd: &[String]) -> bool {
    if name == "codex" {
        return true;
    }
    cmd.first()
        .map(|arg| {
            Path::new(arg)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(arg)
                == "codex"
        })
        .unwrap_or(false)
}

/// Heuristic: does this look like a Claude Code process? `claude` matches by
/// name on Linux (the binary is literally named `claude`); on macOS the name
/// can be truncated. Fall back only to executable/script positions in the
/// command line so an orchestrator flag like `--vendor claude` does not turn
/// the orchestrator itself into a Claude Code process.
// trace:BUG-911 | ai:codex
fn is_claude_process(name: &str, cmd: &[String]) -> bool {
    if is_claude_command_name(name) {
        return true;
    }
    let Some(first) = cmd.first() else {
        return false;
    };
    let first_bare = basename(first);
    if is_claude_command_name(first_bare) {
        return true;
    }
    if !is_javascript_runtime(first_bare) {
        return false;
    }
    cmd.get(1)
        .filter(|script| !script.starts_with('-'))
        .map(|script| is_claude_command_name(basename(script)))
        .unwrap_or(false)
}

/// Which coding-agent harness (if any) a process is, by the same executable /
/// script-position heuristics the live-agent walk uses. Exposed for the
/// seat-occupancy anchor walk so both agree on what counts as a harness.
// trace:TASK-1607 | ai:claude
pub fn harness_kind(name: &str, cmd: &[String]) -> Option<AgentKind> {
    if is_claude_process(name, cmd) {
        Some(AgentKind::Claude)
    } else if is_codex_process(name, cmd) {
        Some(AgentKind::Codex)
    } else {
        None
    }
}

// trace:TASK-1499 | ai:codex
fn is_aida_process(name: &str, cmd: &[String]) -> bool {
    let matches = |s: &str| {
        basename(s).eq_ignore_ascii_case("aida") || basename(s).eq_ignore_ascii_case("aida.exe")
    };
    matches(name) || cmd.first().is_some_and(|first| matches(first))
}

fn basename(arg: &str) -> &str {
    Path::new(arg)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(arg)
}

fn is_claude_command_name(name: &str) -> bool {
    matches!(name, "claude" | "Claude" | "Claude Code")
}

fn is_javascript_runtime(name: &str) -> bool {
    matches!(name, "node" | "bun" | "deno")
}

/// Linux's procfs reports the cwd of a process whose directory has been
/// unlinked as `<original-path> (deleted)`. sysinfo preserves this in the
/// PathBuf verbatim. Detect it, strip the suffix, and signal staleness so
/// the caller can warn (BUG-61) or skip.
fn strip_deleted_suffix(p: &Path) -> (PathBuf, bool) {
    let s = p.to_string_lossy();
    if let Some(real) = s.strip_suffix(" (deleted)") {
        (PathBuf::from(real), true)
    } else {
        (p.to_path_buf(), false)
    }
}

/// Find the most-recently-modified `*.jsonl` under
/// `~/.claude/projects/<encoded-cwd>/`, if its mtime is within
/// [`RECENT_JSONL_WINDOW`] of now. Returns `None` when no project dir
/// exists, no jsonl is present, or the newest one is older than the window.
///
/// Encoding follows Claude Code's own convention: replace each `/` in the
/// absolute cwd with `-`, including the leading slash. So
/// `/home/joe/ai/aida-epic-20` → `-home-joe-ai-aida-epic-20`. The decoding
/// is ambiguous (a literal `-` in the path is indistinguishable from `/`),
/// but we only need to encode forwards, not decode.
pub fn recent_jsonl_in_project(cwd: &Path) -> Option<PathBuf> {
    let proj_dir = claude_projects_dir_for_cwd(cwd)?;
    let now = SystemTime::now();
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    let entries = std::fs::read_dir(&proj_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let mtime = entry.metadata().and_then(|m| m.modified()).ok();
        if let Some(t) = mtime {
            if newest.as_ref().map(|(prev, _)| t > *prev).unwrap_or(true) {
                newest = Some((t, p));
            }
        }
    }
    let (mtime, path) = newest?;
    let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
    if age <= RECENT_JSONL_WINDOW {
        Some(path)
    } else {
        None
    }
}

/// Path to `~/.claude/projects/<encoded-cwd>/` for a given absolute cwd, or
/// `None` if HOME isn't set or the directory doesn't exist.
pub fn claude_projects_dir_for_cwd(cwd: &Path) -> Option<PathBuf> {
    let home = crate::home::home_dir()?;
    let encoded = encode_cwd_for_projects(cwd);
    let candidate = home.join(".claude").join("projects").join(encoded);
    if candidate.is_dir() {
        Some(candidate)
    } else {
        None
    }
}

/// Encode a cwd to Claude Code's project-dir naming convention: replace each
/// `/` (including leading) with `-`.
pub fn encode_cwd_for_projects(cwd: &Path) -> String {
    let s = cwd.to_string_lossy().to_string();
    // Claude Code's project directory slug replaces path separators with
    // hyphens. Tests and cross-platform paths can contain either separator
    // spelling, so normalize both rather than keying off MAIN_SEPARATOR.
    // trace:BUG-346 | ai:codex
    s.replace(['\\', '/'], "-")
}

/// Walk the chain of parent PIDs starting from `start` (typically the PID of
/// the calling shell — get with `std::process::id()`'s parent if you can, or
/// just `start = std::process::id()` and accept that the immediate parent is
/// usually `aida` itself which is fine: ancestors of aida are ancestors of
/// the shell that invoked it).
///
/// The chain INCLUDES the start pid. Stops at PID 1 (init) or when a PPid
/// can't be read. Used by STORY-73 to match a calling shell against any
/// session lease's `creator_pid`.
pub fn walk_ancestor_pids(start: u32) -> Vec<u32> {
    let mut sys =
        System::new_with_specifics(RefreshKind::new().with_processes(ProcessRefreshKind::new()));
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    let mut chain = Vec::new();
    let mut cur = sysinfo::Pid::from_u32(start);
    let mut seen = std::collections::HashSet::new();
    while seen.insert(cur) {
        chain.push(cur.as_u32());
        let Some(proc) = sys.process(cur) else { break };
        let Some(parent) = proc.parent() else { break };
        if parent == sysinfo::Pid::from_u32(1) || parent == cur {
            chain.push(parent.as_u32());
            break;
        }
        cur = parent;
    }
    chain
}

/// BUG-752: the nearest live Claude Code process in the ancestor chain of
/// `start` (inclusive), or `None` when no ancestor is a claude process.
///
/// Why this exists: an Agent-tool (harness) subagent runs INSIDE the parent
/// `claude` process, whose cwd is the parent project root — never the
/// subagent's isolation worktree. So the cwd-based worktree probe
/// ([`probe_live_claude_sessions`] matched against a lease's worktree path)
/// can never see it, and a harness-worktree lease with no recorded pid reads
/// dormant/dead while the agent is actively working — the third liveness
/// false-negative variant (after BUG-511's review leases and BUG-741's
/// headless codex children). The SubagentStart hook's register command runs
/// as a child of that same harness process, so walking its own ancestry finds
/// the one pid whose lifetime bounds the subagent's: stamp it on the lease
/// (`active_pid`) and the existing pid-liveness classifiers do the rest.
// trace:BUG-752 | ai:claude
pub fn nearest_claude_ancestor_pid(start: u32) -> Option<u32> {
    let sys = System::new_with_specifics(
        RefreshKind::new()
            .with_processes(ProcessRefreshKind::new().with_cmd(sysinfo::UpdateKind::Always)),
    );
    let mut chain: Vec<(u32, &str, &[String])> = Vec::new();
    let mut cur = sysinfo::Pid::from_u32(start);
    let mut seen = std::collections::HashSet::new();
    while seen.insert(cur) {
        let Some(proc) = sys.process(cur) else { break };
        chain.push((cur.as_u32(), proc.name(), proc.cmd()));
        let Some(parent) = proc.parent() else { break };
        if parent == sysinfo::Pid::from_u32(1) || parent == cur {
            break;
        }
        cur = parent;
    }
    nearest_claude_in_chain(chain)
}

/// BUG-752: the pure core of [`nearest_claude_ancestor_pid`] — given an
/// already-walked ancestor chain of `(pid, name, cmd)` triples (nearest
/// first), pick the first claude process. Split out so the selection rule is
/// unit-testable without a live process tree.
// trace:BUG-752 | ai:claude
pub fn nearest_claude_in_chain<'a>(
    chain: impl IntoIterator<Item = (u32, &'a str, &'a [String])>,
) -> Option<u32> {
    chain
        .into_iter()
        .find(|(_, name, cmd)| is_claude_process(name, cmd))
        .map(|(pid, _, _)| pid)
}

/// The nearest live Codex CLI process in the ancestor chain of `start`
/// (inclusive), or `None` when no ancestor is a codex process. `aida advisor
/// register` run from a Codex thread records it so the advisor's liveness
/// check has a PID, as it does for Claude. trace:STORY-2255 | ai:claude
pub fn nearest_codex_ancestor_pid(start: u32) -> Option<u32> {
    let sys = System::new_with_specifics(
        RefreshKind::new()
            .with_processes(ProcessRefreshKind::new().with_cmd(sysinfo::UpdateKind::Always)),
    );
    let mut cur = sysinfo::Pid::from_u32(start);
    let mut seen = std::collections::HashSet::new();
    while seen.insert(cur) {
        let proc = sys.process(cur)?;
        if is_codex_process(proc.name(), proc.cmd()) {
            return Some(cur.as_u32());
        }
        let parent = proc.parent()?;
        if parent == sysinfo::Pid::from_u32(1) || parent == cur {
            return None;
        }
        cur = parent;
    }
    None
}

/// Return the nearest AIDA process in `start`'s inclusive ancestor chain.
/// Each PID is refreshed as it is visited, so this is not a consistent
/// process-table snapshot. If an ancestor exits between refreshes, the walk
/// can end early and spuriously decline the `AIDA_BIN` override; callers then
/// fall back to the running executable and PATH in `aida_bin::resolve`;
/// that resolver emits no separate decline diagnostic. Traversal stops on
/// missing parents, PID 1, or a repeated PID.
// trace:TASK-1499 | ai:codex
pub fn nearest_aida_ancestor_pid(start: u32) -> Option<u32> {
    let mut sys = System::new();
    let mut chain = Vec::new();
    let mut cur = sysinfo::Pid::from_u32(start);
    let mut seen = std::collections::HashSet::new();
    while seen.insert(cur) {
        sys.refresh_process_specifics(
            cur,
            ProcessRefreshKind::new().with_cmd(sysinfo::UpdateKind::Always),
        );
        let Some(proc) = sys.process(cur) else { break };
        chain.push((cur.as_u32(), proc.name().to_string(), proc.cmd().to_vec()));
        let Some(parent) = proc.parent() else { break };
        if parent == sysinfo::Pid::from_u32(1) || parent == cur {
            break;
        }
        cur = parent;
    }
    nearest_aida_in_chain(
        chain
            .iter()
            .map(|(pid, name, cmd)| (*pid, name.as_str(), cmd.as_slice())),
    )
}

/// Select the nearest AIDA process from an already-walked chain, nearest first.
/// Kept pure so process identification can be tested without a live tree.
// trace:TASK-1499 | ai:codex
pub fn nearest_aida_in_chain<'a>(
    chain: impl IntoIterator<Item = (u32, &'a str, &'a [String])>,
) -> Option<u32> {
    chain
        .into_iter()
        .find(|(_, name, cmd)| is_aida_process(name, cmd))
        .map(|(pid, _, _)| pid)
}

/// Is process `pid` currently alive? A thin wrapper over `sysinfo`'s process
/// table — `true` iff the kernel still has an entry for `pid`.
///
/// Used by BUG-233's orchestrator-run corroboration: a child trusts its
/// `AIDA_AUTO_COMPLETE_TOKEN` only when the marker file it names records a PID
/// that is still running. Returns `false` on platforms where the process table
/// can't be read — corroboration fails safe (treat as not-orchestrated).
// trace:BUG-233 | ai:claude
pub fn pid_is_alive(pid: u32) -> bool {
    // pid 0 is never a probeable user process, and it means different dangerous
    // things per platform: on Unix `kill(0, …)` addresses the caller's WHOLE
    // process group; on Windows pid 0 is the System Idle Process, which sysinfo
    // reports as existing. Reject it up front so liveness reads `false` on every
    // platform (the Windows fallback below has no other way to exclude it).
    // trace:BUG-613 | ai:claude
    if pid == 0 {
        return false;
    }
    pid_is_alive_impl(pid)
}

/// Return the legacy bare-rfc3339 start timestamp for `pid` derived via
/// `sysinfo::Process::start_time` (`btime + starttime / HZ`). Retained so
/// [`compare_recorded_identity`] can still read pre-upgrade records written in
/// bare-rfc3339 format.
// trace:TASK-1284 | ai:codex
// trace:BUG-2130 | ai:agy
pub fn process_start_identity_legacy(pid: u32) -> Option<String> {
    process_start_time(pid).map(|time| time.to_rfc3339())
}

/// Return the canonical kernel start identity for `pid` (`linux-starttime:<ticks>`
/// on Linux, `sysinfo-start:<rfc3339>` elsewhere). Together with the PID this is a
/// stable process identity that is immune to `btime` / wall-clock steps.
// trace:TASK-1284 | ai:codex
// trace:BUG-2130 | ai:agy
pub fn process_start_identity(pid: u32) -> Option<String> {
    process_start_identity_exact(pid)
}

/// Scheme prefix of the exact Linux start identity: clock ticks since boot,
/// field 22 of the process stat file. Immune to boot-time (btime) shifts.
const EXACT_LINUX_SCHEME: &str = "linux-starttime:";

/// Scheme prefix of the non-Linux fallback of [`process_start_identity_exact`]:
/// the same rfc3339 value [`process_start_identity_legacy`] returns, prefixed.
const EXACT_SYSINFO_SCHEME: &str = "sysinfo-start:";

/// The scheme [`process_start_identity`] records on this platform.
// trace:TASK-1955 | ai:claude (TASK-2050)
pub const NATIVE_EXACT_SCHEME: &str = if cfg!(target_os = "linux") {
    EXACT_LINUX_SCHEME
} else {
    EXACT_SYSINFO_SCHEME
};

/// Scheme-prefixed kernel start identity of `pid`, or `None` when it cannot be
/// read. Linux reads the `starttime` field (clock ticks since boot) from the
/// process stat file, which is exact and never changes for a process's life:
/// `linux-starttime:<ticks>`. Elsewhere it is sysinfo's start time (seconds
/// resolution): `sysinfo-start:<rfc3339>`.
// trace:TASK-1484 | ai:claude
// trace:TASK-1750 | ai:claude
// trace:BUG-2130 | ai:agy
#[cfg(target_os = "linux")]
pub fn process_start_identity_exact(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_starttime(&stat).map(|ticks| format!("{EXACT_LINUX_SCHEME}{ticks}"))
}

/// Best effort elsewhere: sysinfo's start time (seconds resolution).
// trace:TASK-1484 | ai:claude
// trace:TASK-1750 | ai:claude
// trace:BUG-2130 | ai:agy
#[cfg(not(target_os = "linux"))]
pub fn process_start_identity_exact(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    process_start_identity_legacy(pid).map(|t| format!("{EXACT_SYSINFO_SCHEME}{t}"))
}

/// Field 22 (`starttime`) of a Linux process stat line. The command name
/// (field 2) is parenthesised and may itself contain spaces or `)`, so parsing
/// resumes after the LAST `)`; the next token is field 3.
// trace:TASK-1484 | ai:claude
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_stat_starttime(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// Liveness and exact start identity of one pid, taken from ONE observation.
///
/// Probing liveness with `kill(pid, 0)` and then reading the process stat file
/// for the zombie state or start time is two reads: a zombie reaped between
/// them leaves the stat read failing, which reads as "not a zombie" / "start
/// time unknown", so the gone process is reported alive (BUG-HOME-039). On
/// Linux the snapshot is one stat-file read that yields existence, state and
/// start time together; `kill` is consulted only when that read fails.
// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessSnapshot {
    alive: bool,
    /// The exact identity read in the same observation as `alive`. `None` when
    /// the stat file was unreadable and only `kill` vouched for the pid.
    #[cfg(target_os = "linux")]
    exact_identity: Option<String>,
}

impl ProcessSnapshot {
    const DEAD: Self = Self {
        alive: false,
        #[cfg(target_os = "linux")]
        exact_identity: None,
    };

    /// The exact start identity to compare against. Linux returns the value
    /// read with the liveness verdict; elsewhere there is no single-read
    /// source, so it is probed now.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
    fn exact_identity(self, pid: u32) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            let _ = pid;
            self.exact_identity
        }
        #[cfg(not(target_os = "linux"))]
        {
            if self.alive {
                process_start_identity_exact(pid)
            } else {
                None
            }
        }
    }
}

// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
#[cfg(target_os = "linux")]
fn process_snapshot(pid: u32) -> ProcessSnapshot {
    process_snapshot_with(
        pid,
        |pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok(),
        kill_probe,
    )
}

#[cfg(not(target_os = "linux"))]
fn process_snapshot(pid: u32) -> ProcessSnapshot {
    ProcessSnapshot {
        alive: pid_is_alive(pid),
    }
}

/// Linux snapshot from the stat file, read once.
///
/// - Readable, state `Z`: dead. `kill(pid, 0)` answers 0 for a zombie because
///   the kernel keeps the entry until the parent reaps it, but a zombie cannot
///   do work or hold anything meaningfully (BUG-1741).
/// - Readable, any other state: alive, with the start time from the same read.
/// - Unreadable or unparsable: `kill` decides, with no identity. The stat file
///   vanishes once the process is reaped, and `kill` runs after that, so a
///   process reaped before or during the read is reported dead. `kill` also
///   keeps another user's process alive (EPERM) where procfs hides it.
///
/// The comm field (field 2) is parenthesised and may contain spaces or `)`,
/// so the state is parsed after the LAST `)`.
// trace:BUG-1741 | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
#[cfg(target_os = "linux")]
fn process_snapshot_with(
    pid: u32,
    read_stat: impl FnOnce(u32) -> Option<String>,
    kill_probe: impl FnOnce(u32) -> bool,
) -> ProcessSnapshot {
    if pid == 0 {
        return ProcessSnapshot::DEAD;
    }
    if let Some(stat) = read_stat(pid) {
        let state = stat
            .rfind(')')
            .and_then(|i| stat[i + 1..].split_whitespace().next());
        match state {
            Some("Z") => return ProcessSnapshot::DEAD,
            Some(_) => {
                return ProcessSnapshot {
                    alive: true,
                    exact_identity: parse_proc_stat_starttime(&stat)
                        .map(|ticks| format!("{EXACT_LINUX_SCHEME}{ticks}")),
                }
            }
            None => {}
        }
    }
    ProcessSnapshot {
        alive: kill_probe(pid),
        exact_identity: None,
    }
}

/// True when the PID is alive unless both the recorded and live kernel start
/// times are available and differ. Missing start-time data degrades to the
/// pre-TASK-1284 PID-only check so legacy lock holders are never reclaimed
/// merely because their record predates process identities or the platform
/// cannot report a live start time.
///
/// The recorded value is compared in its OWN format (TASK-1750 / BUG-2130): a
/// bare rfc3339 value against [`process_start_identity_legacy`], and a
/// scheme-prefixed value (`linux-starttime:` / `sysinfo-start:`, what
/// [`process_start_identity`] and [`process_start_identity_exact`] write)
/// against the exact identity. A value in neither recognised format, or one
/// whose live identity is in a different scheme, cannot be compared and reads
/// alive: fail closed toward holding a lock, never toward reclaiming it.
///
/// Liveness and the exact identity come from one [`ProcessSnapshot`], so a
/// process reaped mid-check reads dead rather than alive-with-unknown-identity.
// trace:TASK-1284 | ai:codex
// trace:TASK-1750 | ai:claude
// trace:BUG-2130 | ai:agy
// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
pub fn process_identity_is_alive(pid: u32, recorded_start_time: Option<&str>) -> bool {
    identity_alive_from_snapshot(pid, recorded_start_time, process_snapshot(pid))
}

// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
fn identity_alive_from_snapshot(
    pid: u32,
    recorded_start_time: Option<&str>,
    snapshot: ProcessSnapshot,
) -> bool {
    let alive = snapshot.alive;
    process_identity_is_alive_with(
        pid,
        recorded_start_time,
        |_| alive,
        process_start_identity_legacy,
        |pid| snapshot.exact_identity(pid),
    )
}

/// Verdict of comparing a recorded start identity against the live process.
// trace:TASK-1750 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityMatch {
    /// Same process.
    Same,
    /// The pid now names a different process (it was reused).
    Different,
    /// Not comparable: unrecognised or unparsable record, unreadable live
    /// identity, or a live identity in another scheme. Callers treat it as
    /// alive.
    Unknown,
}

/// The format a recorded start identity was written in.
// trace:TASK-1750 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedIdentityFormat {
    /// Bare rfc3339 from [`process_start_identity`].
    Legacy,
    /// Scheme-prefixed from [`process_start_identity_exact`].
    Exact,
    /// Neither: an unknown scheme or a malformed payload.
    Unrecognised,
}

// trace:TASK-1750 | ai:claude
fn recorded_identity_format(recorded: &str) -> RecordedIdentityFormat {
    if let Some(ticks) = recorded.strip_prefix(EXACT_LINUX_SCHEME) {
        // Only the canonical spelling the writer emits: plain ASCII digits, no
        // sign and no leading zero. `u64::from_str` alone would accept `+5`
        // and `007`, which no writer produces (TASK-1768).
        // trace:TASK-1768 | ai:claude
        let canonical = !ticks.is_empty()
            && ticks.bytes().all(|b| b.is_ascii_digit())
            && (ticks == "0" || !ticks.starts_with('0'));
        return if canonical && ticks.parse::<u64>().is_ok() {
            RecordedIdentityFormat::Exact
        } else {
            RecordedIdentityFormat::Unrecognised
        };
    }
    if let Some(time) = recorded.strip_prefix(EXACT_SYSINFO_SCHEME) {
        return if chrono::DateTime::parse_from_rfc3339(time).is_ok() {
            RecordedIdentityFormat::Exact
        } else {
            RecordedIdentityFormat::Unrecognised
        };
    }
    if chrono::DateTime::parse_from_rfc3339(recorded).is_ok() {
        RecordedIdentityFormat::Legacy
    } else {
        RecordedIdentityFormat::Unrecognised
    }
}

/// Scheme of an exact identity: everything up to and including the first `:`.
fn exact_identity_scheme(identity: &str) -> &str {
    identity.find(':').map(|i| &identity[..=i]).unwrap_or("")
}

/// Compare `recorded` against the live identity of `pid`, probing ONLY the
/// identity source that matches the record's own format.
// trace:TASK-1750 | ai:claude
fn compare_recorded_identity(
    pid: u32,
    recorded: &str,
    live_legacy: impl FnOnce(u32) -> Option<String>,
    live_exact: impl FnOnce(u32) -> Option<String>,
) -> IdentityMatch {
    match recorded_identity_format(recorded) {
        RecordedIdentityFormat::Unrecognised => IdentityMatch::Unknown,
        RecordedIdentityFormat::Legacy => match live_legacy(pid) {
            Some(actual) if actual == recorded => IdentityMatch::Same,
            Some(_) => IdentityMatch::Different,
            None => IdentityMatch::Unknown,
        },
        RecordedIdentityFormat::Exact => match live_exact(pid) {
            Some(actual) if exact_identity_scheme(&actual) != exact_identity_scheme(recorded) => {
                IdentityMatch::Unknown
            }
            Some(actual) if actual == recorded => IdentityMatch::Same,
            Some(_) => IdentityMatch::Different,
            None => IdentityMatch::Unknown,
        },
    }
}

/// STRICT identity check for paths that SIGNAL a process: true only when the
/// pid is alive AND its live start identity positively equals `recorded`.
///
/// [`process_identity_is_alive`] reads "cannot tell" (an unrecognised or
/// unparsable record, an unreadable live identity, or a live identity in
/// another scheme) as alive, which is the safe answer for holding a lock but
/// the DANGEROUS answer before a `kill`: it would signal a process that may
/// not be the one recorded. Here every such case is "no match". Lock-reclaim
/// callers keep the lenient [`process_identity_is_alive`].
// trace:TASK-1768 | ai:claude
// trace:BUG-2130 | ai:agy
// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
pub fn process_identity_matches_strict(pid: u32, recorded_start_time: &str) -> bool {
    let snapshot = process_snapshot(pid);
    let alive = snapshot.alive;
    process_identity_matches_strict_with(
        pid,
        recorded_start_time,
        |_| alive,
        process_start_identity_legacy,
        |pid| snapshot.exact_identity(pid),
    )
}

// trace:TASK-1768 | ai:claude
// trace:BUG-2130 | ai:agy
pub fn process_identity_matches_strict_with(
    pid: u32,
    recorded_start_time: &str,
    is_pid_alive: impl FnOnce(u32) -> bool,
    live_start_time: impl FnOnce(u32) -> Option<String>,
    live_exact_start_time: impl FnOnce(u32) -> Option<String>,
) -> bool {
    is_pid_alive(pid)
        && compare_recorded_identity(
            pid,
            recorded_start_time,
            live_start_time,
            live_exact_start_time,
        ) == IdentityMatch::Same
}

fn process_identity_is_alive_with(
    pid: u32,
    recorded_start_time: Option<&str>,
    is_pid_alive: impl FnOnce(u32) -> bool,
    live_start_time: impl FnOnce(u32) -> Option<String>,
    live_exact_start_time: impl FnOnce(u32) -> Option<String>,
) -> bool {
    if !is_pid_alive(pid) {
        return false;
    }

    let Some(recorded) = recorded_start_time else {
        return true;
    };

    compare_recorded_identity(pid, recorded, live_start_time, live_exact_start_time)
        != IdentityMatch::Different
}

/// Is `pid` PROVABLY dead? True when the pid is absent from the process table,
/// or when it is alive but its live start identity positively differs from
/// `recorded_start_time` (the pid was reused by another process).
///
/// Every "cannot tell" case is NOT dead: a live pid with no recorded identity,
/// an unrecognised record, an unreadable live identity, or one in another
/// scheme. This is the gate for releasing a lease without any other evidence,
/// so it fails closed toward keeping the lease. A pid of 0 is never a real
/// recorded owner and is not proof of anything.
// trace:BUG-2197 | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
pub fn process_provably_dead(pid: u32, recorded_start_time: Option<&str>) -> bool {
    let snapshot = process_snapshot(pid);
    let alive = snapshot.alive;
    process_provably_dead_with(
        pid,
        recorded_start_time,
        |_| alive,
        process_start_identity_legacy,
        |pid| snapshot.exact_identity(pid),
    )
}

// trace:BUG-2197 | ai:claude
pub fn process_provably_dead_with(
    pid: u32,
    recorded_start_time: Option<&str>,
    is_pid_alive: impl FnOnce(u32) -> bool,
    live_start_time: impl FnOnce(u32) -> Option<String>,
    live_exact_start_time: impl FnOnce(u32) -> Option<String>,
) -> bool {
    if pid == 0 {
        return false;
    }
    if !is_pid_alive(pid) {
        return true;
    }
    recorded_start_time.is_some_and(|recorded| {
        compare_recorded_identity(pid, recorded, live_start_time, live_exact_start_time)
            == IdentityMatch::Different
    })
}

/// What a lease's recorded pids prove about its owner.
// trace:BUG-2197 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedLeaseOwner {
    /// No DURABLE owner identity is recorded: no `active_pid`, or one without
    /// its kernel start identity. Unknown owner, neither live nor dead. A
    /// `creator_pid` alone is never durable: from an agent's shell tool it is
    /// a per-command `bash -c` that exits seconds after minting the lease
    /// while the session it belongs to keeps running.
    Unrecorded,
    /// The durable owner (`active_pid` + start identity) is provably dead
    /// (see [`process_provably_dead`]) and no recorded pid is still alive.
    Dead,
    /// A recorded pid is alive or cannot be proven dead.
    NotProvablyDead,
}

/// Classify a lease's recorded owner pids. Only `active_pid` WITH its recorded
/// start identity can prove the owner dead. Any recorded pid that is not
/// provably dead (the durable owner, or a still-running creator shell) keeps
/// the lease, even under an explicit unknown-owner release.
/// `provably_dead` is injected so the matrix is testable without real
/// processes; production callers pass [`process_provably_dead`].
// trace:BUG-2197 | ai:claude
pub fn recorded_lease_owner(
    active: Option<(u32, Option<&str>)>,
    creator: Option<(u32, Option<&str>)>,
    provably_dead: impl Fn(u32, Option<&str>) -> bool,
) -> RecordedLeaseOwner {
    let any_alive = active
        .into_iter()
        .chain(creator)
        .any(|(pid, start)| !provably_dead(pid, start));
    if any_alive {
        return RecordedLeaseOwner::NotProvablyDead;
    }
    match active {
        Some((_, Some(_))) => RecordedLeaseOwner::Dead,
        _ => RecordedLeaseOwner::Unrecorded,
    }
}

/// BUG-613: liveness must be O(1), not a full process-table walk. The old
/// implementation built a fresh `sysinfo::System` and refreshed EVERY process
/// (and, on Linux, every thread via `/proc/<pid>/task/<tid>/...`) just to test
/// whether a single pid exists. Callers like `agent_registry::list_agent_views`
/// invoke this once per registered agent/session record, so on a long-lived
/// machine with many accumulated session manifests `aida status` fanned out to
/// hundreds of full `/proc` scans (~182 on the reporter's host → ~13s of
/// system time, dominated by `/proc/*/task/*` recursion). A single-pid probe
/// removes the whole hotspot.
///
/// Linux takes one [`ProcessSnapshot`]: a single read of the process stat
/// file decides existence and the zombie state together, so a process reaped
/// between two probes cannot read alive (BUG-HOME-039). Other unix platforms
/// use [`kill_probe`] alone; their process state is not readable from a cheap
/// procfs file, so a zombie still reads alive there rather than failing closed
/// and risking live processes reported dead (BUG-1741 acceptance 3).
// trace:BUG-613 | ai:claude
// trace:BUG-1741 | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
#[cfg(unix)]
fn pid_is_alive_impl(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        process_snapshot(pid).alive
    }
    #[cfg(not(target_os = "linux"))]
    {
        kill_probe(pid)
    }
}

// trace:BUG-3054 | ai:codex
/// An owned child can lack a readable start at launch. A recorded start
/// must still match on every delivery, including after visibility changes.
pub struct OwnedChildStart(Option<String>);

impl OwnedChildStart {
    pub fn read(pid: u32) -> Self {
        Self(process_start_identity(pid))
    }

    pub fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }

    pub fn allows(pid: u32, start: Option<&str>) -> bool {
        pid > 1 && start.is_none_or(|s| verified_signal_target(pid, s))
    }
}

/// Only a positive identity match can authorize a recorded target.
/// Exclude the process-group and init numbers before a numeric signal.
pub fn verified_signal_target(pid: u32, start: &str) -> bool {
    (2..=i32::MAX as u32).contains(&pid) && process_identity_matches_strict(pid, start)
}

/// A negative process snapshot can mean hidden procfs. Only ESRCH proves
/// the PID is absent in this namespace.
#[cfg(unix)]
pub fn signal_target_gone(pid: u32) -> bool {
    (1..=i32::MAX as u32).contains(&pid)
        && unsafe { libc::kill(pid as i32, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Unix: `kill(pid, 0)` sends no signal but performs the existence + permission
/// check. `0` → alive and signalable; `EPERM` → the pid exists but is owned by
/// another user (still alive); `ESRCH` → no such process. Any other errno is
/// treated as not-alive (fail-safe, matching the prior platform-degrade
/// contract). `pid == 0` is rejected by callers before it reaches here, so
/// `kill` never addresses the caller's whole process group. `kill` answers 0
/// for a zombie too; callers that can see process state reject zombies.
///
/// A pid above `pid_t::MAX` would wrap negative under an `as` cast, and a
/// negative pid makes `kill` address a process GROUP — `u32::MAX` becomes
/// `kill(-1, 0)`, which probes every process the caller may signal and so
/// reads as alive. No real process has such a pid, so it is dead.
// trace:BUG-613 | ai:claude
// trace:TASK-1750 | ai:claude
#[cfg(unix)]
fn kill_probe(pid: u32) -> bool {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill` with signal 0 only probes; it never delivers a signal.
    let rc = unsafe { libc::kill(raw_pid, 0) };
    // errno == EPERM means the process exists but we may not signal it.
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Non-Unix fallback: refresh ONLY the target pid rather than the whole table.
/// `refresh_pids_specifics` (sysinfo 0.30) scopes the scan to the single pid,
/// so this stays O(1) on Windows too. No zombie handling is needed here:
/// Windows has no defunct-process state (BUG-1741).
// trace:BUG-613 | ai:claude
#[cfg(not(unix))]
fn pid_is_alive_impl(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, System};
    let target = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_pids_specifics(&[target], ProcessRefreshKind::new());
    sys.process(target).is_some()
}

// ============================================================================
// Lease-state classifier (moved from aida-cli, TASK-55).
// ============================================================================

/// TASK-55: lease liveness classification used by `session leases`, `aida ps`,
/// and the TUI's per-spec liveness glyph.
// trace:TASK-55 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseState {
    /// The owner cannot be established (foreign view, insufficient identity,
    /// or refused holder admission).
    // trace:BUG-2425 | ai:codex
    Unknown,
    /// Live claude found inside the worktree — actively working.
    Live,
    /// Worktree exists, no live claude inside, <24h old. Could be a
    /// shell-only session or a paused claude — not yet abandoned.
    Dormant,
    /// Worktree missing OR (no live claude AND >24h old) — the lease
    /// is almost certainly leaked.
    Stale,
}

impl LeaseState {
    /// Human label. Pure (no glyph rendering — that stays in aida-cli, which
    /// owns the glyph palette).
    // trace:TASK-55 | ai:claude
    pub fn label(self) -> &'static str {
        match self {
            LeaseState::Unknown => "unknown (foreign pidns)",
            LeaseState::Live => "live",
            LeaseState::Dormant => "dormant",
            LeaseState::Stale => "stale",
        }
    }
}

/// TASK-55: classify a lease using its worktree existence, live-claude
/// probe result, and age. Pure given pre-collected inputs so the
/// decision matrix is unit-testable.
// trace:TASK-55 | ai:claude
pub fn classify_lease_state(
    worktree_exists: bool,
    has_live_claude: bool,
    age_hours: i64,
) -> LeaseState {
    if !worktree_exists {
        return LeaseState::Stale;
    }
    if has_live_claude {
        return LeaseState::Live;
    }
    if age_hours >= 24 {
        return LeaseState::Stale;
    }
    LeaseState::Dormant
}

/// BUG-2425: age past which a lease whose pids cannot be probed from this
/// PID namespace is presumed over — the same 24h bound at which
/// [`classify_lease_state`] calls an ownerless lease Stale.
// trace:BUG-2425 | ai:claude
pub const FOREIGN_LEASE_BACKSTOP_HOURS: i64 = 24;

/// Whether a foreign-namespace lease last refreshed at `last_heartbeat` (its
/// lease-file mtime, never earlier than `started_at`) has gone silent for
/// [`FOREIGN_LEASE_BACKSTOP_HOURS`]. Keyed on the heartbeat, not the start,
/// so a live long-running session is not presumed gone.
// trace:BUG-2425 | ai:claude
pub fn foreign_lease_backstop_expired(
    last_heartbeat: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    now.signed_duration_since(last_heartbeat).num_hours() >= FOREIGN_LEASE_BACKSTOP_HOURS
}

/// BUG-2425: the lease state of a lease whose recorded pids live in another
/// PID namespace. Only the pid probe is skipped — a foreign namespace is not
/// evidence of death — so every pid-free signal still decides: a live claude
/// seen in the worktree is Live; a missing worktree, or the same 24h age
/// backstop [`classify_lease_state`] applies, is Stale. Otherwise the owner
/// cannot be judged from here: Unknown. `advisory` is a worktree-less
/// review/claim lock, judged on age alone.
// trace:BUG-2425 | ai:claude
pub fn classify_foreign_lease_state(
    advisory: bool,
    worktree_exists: bool,
    has_live_claude: bool,
    age_hours: i64,
) -> LeaseState {
    if !advisory && has_live_claude {
        return LeaseState::Live;
    }
    if age_hours >= FOREIGN_LEASE_BACKSTOP_HOURS || (!advisory && !worktree_exists) {
        return LeaseState::Stale;
    }
    LeaseState::Unknown
}

// ============================================================================
// Per-spec liveness classifier (moved from aida-cli, STORY-694).
// ============================================================================

/// STORY-694: is a spec's In-Progress flag actually backed by a live process?
// trace:STORY-694 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecLiveness {
    /// The recorded process cannot be observed in this PID namespace.
    // trace:BUG-2425 | ai:codex
    Unknown,
    /// A spec-scoped lease exists and its holder process is alive (a live
    /// claude is in the worktree). The In-Progress flag is liveness-backed.
    Live,
    /// A spec-scoped lease exists but no live process backs it (pid dead, or
    /// the worktree has gone idle past the threshold with no spec movement).
    /// The In-Progress flag is orphaned.
    // trace:BUG-623
    Stale,
    /// No spec-scoped lease is linked to this spec. When the spec is
    /// In-Progress this is DRIFT — the status flag is not liveness-backed.
    /// This is also the CORRECT honest signal for advisor Agent-tool
    /// fan-outs, which take generic `harness-worktree`-scoped leases that are
    /// NOT spec-linked (making the spec-to-session link is a documented
    /// follow-up, not this change).
    // trace:STORY-694
    FlagOnly,
    /// The spec is not In-Progress — no live session is expected.
    NoSession,
}

/// Pure verdict — given the spec-scoped lease's classified [`LeaseState`] (when
/// one was found) and whether the spec is In-Progress, decide the
/// [`SpecLiveness`]. Kept side-effect-free so the matrix (live lease → Live;
/// dead/stale lease → Stale; in-progress + no lease → FlagOnly; not-in-progress
/// → NoSession) is unit-testable without a store, a lease dir, or a real
/// process. A `Dormant` lease (worktree present, no live claude, <24h) counts
/// as Stale here: the operator asked specifically "is a LIVE process working
/// it?", and dormant means no live process.
// trace:STORY-694 | ai:claude
pub fn classify_spec_liveness(lease_state: Option<LeaseState>, in_progress: bool) -> SpecLiveness {
    match lease_state {
        Some(LeaseState::Unknown) => SpecLiveness::Unknown,
        Some(LeaseState::Live) => SpecLiveness::Live,
        Some(LeaseState::Dormant) | Some(LeaseState::Stale) => SpecLiveness::Stale,
        None if in_progress => SpecLiveness::FlagOnly,
        None => SpecLiveness::NoSession,
    }
}

// ============================================================================
// Orphaned-lease recovery classifier (BUG-777).
// ============================================================================

/// Can a same-scope lease conflict be recovered from without a human hand-
/// clearing it? Layered directly on the SAME [`LeaseState`] verdict `aida ps`
/// and `aida status <spec>` render (● live / ⚠ STALE) plus the lease's own
/// recorded pids — deliberately NOT a second, divergent liveness notion.
///
/// The safety floor the variants encode: only a lease whose owning process is
/// **verifiably** gone AND whose worktree holds no uncommitted work may be
/// reclaimed without a prompt. Everything else refuses.
// trace:BUG-777 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleLeaseRecovery {
    /// A process demonstrably backs this lease — never reclaimable, no matter
    /// what recovery flag the caller passed.
    Live,
    /// The owning process is verifiably gone and its worktree is clean (or no
    /// longer exists) — safe to release and take the scope.
    ReclaimableClean {
        /// The worktree directory is gone entirely: nothing at all to lose.
        worktree_missing: bool,
    },
    /// The owning process is verifiably gone but its worktree carries
    /// uncommitted work. Refuse — releasing would strand (and `--steal` would
    /// destroy) changes the operator has never seen.
    StaleDirty {
        /// `git status --porcelain` entry count in the orphaned worktree.
        dirty_entries: usize,
    },
    /// No process-liveness signal was ever recorded on this lease, so death
    /// cannot be *proven*. Refuse rather than guess (BUG-752: a harness
    /// worktree runs inside its parent's process, so "no claude in the
    /// worktree" is not evidence of death).
    UnknownLiveness,
}

/// Is the session that minted this lease verifiably gone?
///
/// `Some(true)` — the authoritative pid signal is absent from the process
/// table. `Some(false)` — the authoritative pid signal is still alive. `None`
/// — the lease recorded no pid at all, so liveness is *undeterminable* and the
/// caller must not treat absence of evidence as evidence of death.
///
/// When `active_pid` is present it is authoritative: process-backed headless
/// launches record the vendor child there, while `creator_pid` may be the live
/// orchestrator that spawned it. A dead child must therefore be reclaimable even
/// if the creator/orchestrator process is still alive.
///
/// `pid_alive` is injected so the matrix is unit-testable without spawning or
/// killing real processes; production callers pass [`pid_is_alive`].
// trace:BUG-777 | ai:claude
pub fn lease_owner_process_gone(
    active_pid: Option<u32>,
    active_pid_start_time: Option<&str>,
    creator_pid: Option<u32>,
    creator_pid_start_time: Option<&str>,
    process_alive: impl Fn(u32, Option<&str>) -> bool,
) -> Option<bool> {
    let (pid, start_time) = match active_pid {
        Some(pid) => (pid, active_pid_start_time),
        None => (creator_pid?, creator_pid_start_time),
    };
    Some(!process_alive(pid, start_time))
}

/// Pure recovery verdict for one same-scope lease conflict.
///
/// `lease_state` is the verdict [`lease_state_for`] already produced (the one
/// `aida ps` prints), `owner_process_gone` the tri-state from
/// [`lease_owner_process_gone`], and the worktree pair the `git status`
/// reading. Deliberately does NOT consult the lease-file mtime: an mtime clock
/// is the right guard for *silent* auto-release (a freshly-minted lease whose
/// shell hasn't wired up yet must not be swept), but for an explicit,
/// operator-typed recovery verb PID-death is the authoritative signal — the
/// same call [`crate::liveness`]'s consumers make on drain resume.
// trace:BUG-777 | ai:claude
pub fn classify_stale_lease_recovery(
    lease_state: LeaseState,
    owner_process_gone: Option<bool>,
    worktree_exists: bool,
    worktree_dirty_count: usize,
) -> StaleLeaseRecovery {
    // trace:BUG-2425 | ai:codex
    if lease_state == LeaseState::Unknown {
        return StaleLeaseRecovery::UnknownLiveness;
    }
    // Either liveness signal saying "alive" pins the lease as live. `aida ps`
    // showing ● live is sufficient on its own (a live claude in the worktree
    // with no recorded pid still means someone is working there).
    if lease_state == LeaseState::Live || owner_process_gone == Some(false) {
        return StaleLeaseRecovery::Live;
    }
    if owner_process_gone != Some(true) {
        return StaleLeaseRecovery::UnknownLiveness;
    }
    if worktree_exists && worktree_dirty_count > 0 {
        return StaleLeaseRecovery::StaleDirty {
            dirty_entries: worktree_dirty_count,
        };
    }
    StaleLeaseRecovery::ReclaimableClean {
        worktree_missing: !worktree_exists,
    }
}

// ============================================================================
// In-process spec-liveness map (BUG-677): the TUI's replacement for shelling
// out to `aida ps --json`.
// ============================================================================

/// A minimal read of a session lease TOML (`.aida/sessions/*.toml`), carrying
/// ONLY the fields the liveness matrix needs. Deserialized from the SAME files
/// `aida-cli`'s full `SessionLease` reads; serde ignores the other ~20 fields,
/// so the `LeaseState` this yields is identical to the one `aida ps` computes.
// trace:BUG-677 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionLeaseLite {
    // trace:STORY-2537 trace:BUG-2458 | ai:codex
    #[serde(default)]
    pub holder_record: Option<String>,
    /// Namespace in which the recorded PIDs are meaningful.
    // trace:BUG-2425 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_namespace: Option<u64>,
    /// Raw scope string the user passed to `--owns` (matched against spec ids).
    pub scope: String,
    /// Worktree path (canonicalized at write time). Empty for advisory leases.
    #[serde(default)]
    pub worktree_path: PathBuf,
    /// ISO-8601 UTC session-start time.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// PID of the process that minted the lease (the liveness signal for the
    /// worktree-less review/claim leases).
    #[serde(default)]
    pub creator_pid: Option<u32>,
    /// Kernel start identity paired with `creator_pid`. Absent on legacy leases.
    // trace:TASK-1284 | ai:codex
    #[serde(default)]
    pub creator_pid_start_time: Option<String>,
    /// BUG-741: PID of a process-backed agent child (for example headless
    /// `codex exec`). When present it is the lease's primary liveness signal.
    // trace:BUG-741 | ai:codex
    #[serde(default)]
    pub active_pid: Option<u32>,
    /// Kernel start identity paired with `active_pid`. Absent on legacy leases.
    // trace:TASK-1284 | ai:codex
    #[serde(default)]
    pub active_pid_start_time: Option<String>,
    /// BUG-511: a review lease (`aida review`) is a worktree-less advisory lock.
    #[serde(default)]
    pub review_verb: bool,
    /// TASK-957: a claim lease (`aida claim`) is a worktree-less advisory lock.
    #[serde(default)]
    pub claim_verb: bool,
    /// STORY-711 slice 1: the authorizing advisor's session/agent id, when an
    /// advisor has locked this worktree via `aida lock acquire`. `None` for
    /// every lease minted before this field existed (old TOML with no
    /// `authorized_by` key deserializes to `None` — fully backward-compatible)
    /// and for any lease an advisor hasn't explicitly authorized. Slice 1 only
    /// reads/writes this field via the manual `aida lock` CLI; nothing yet
    /// gates on it (that is slice 2's automatic bouncer).
    // trace:STORY-711 | ai:claude
    #[serde(default)]
    pub authorized_by: Option<String>,
    /// Driver that minted this lease (`relay:<run>` etc.), from
    /// `AIDA_RELAY_RUN` / `AIDA_DRIVER`. Absent on older leases.
    // trace:STORY-1653 | ai:claude
    #[serde(default)]
    pub driver: Option<String>,
    /// BUG-2425: the lease file's mtime, filled by [`read_session_leases`]
    /// (heartbeats and lease rewrites bump it). Not part of the TOML.
    // trace:BUG-2425 | ai:claude
    #[serde(skip)]
    pub file_mtime: Option<chrono::DateTime<chrono::Utc>>,
}

impl SessionLeaseLite {
    /// The lease's last sign of life: the later of `started_at` and the lease
    /// file's mtime. Mirrors `aida-cli::lease_heartbeat`, so the foreign
    /// backstop runs on one clock in both crates.
    // trace:BUG-2425 | ai:claude
    pub fn heartbeat(&self) -> chrono::DateTime<chrono::Utc> {
        self.file_mtime
            .map_or(self.started_at, |m| m.max(self.started_at))
    }
}

/// One work-item spec projected for the liveness pass — the display id, the two
/// id forms a lease scope can match against, whether it is In-Progress (an
/// orphan-pass candidate), and whether it is a rollup/stateless type (epic /
/// folder / meta) that never holds a spec-scoped lease and so is excluded from
/// the orphan pass. The caller (e.g. the TUI, from its already-loaded store)
/// builds this list.
// trace:BUG-677 | ai:claude
#[derive(Debug, Clone)]
pub struct SpecLivenessInput {
    /// agreed_id || spec_id || uuid — the id the row displays and the map keys.
    pub disp: String,
    pub agreed_id: Option<String>,
    pub spec_id: Option<String>,
    /// The spec is currently In Progress (orphan-pass candidate).
    pub in_progress: bool,
    /// Rollup / stateless type (epic / folder / meta) — excluded from the
    /// orphan pass because it never holds a spec-scoped lease.
    pub orphan_excluded: bool,
}

/// The liveness dir for a project root — `.aida/sessions/`, the same dir
/// `aida-cli::leases_dir` writes to.
// trace:BUG-677 | ai:claude
pub fn leases_dir(project_root: &Path) -> PathBuf {
    project_root.join(".aida").join("sessions")
}

/// Read the session leases at `.aida/sessions/*.toml` into the liveness-only
/// [`SessionLeaseLite`] view. Mirrors `aida-cli::list_leases`: same dir, same
/// `.toml` filter, same tolerant parse (a malformed lease is skipped, never
/// fatal).
// trace:BUG-677 | ai:claude
pub fn read_session_leases(project_root: &Path) -> Vec<SessionLeaseLite> {
    let dir = leases_dir(project_root);
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&p) {
            if let Ok(mut lease) = toml::from_str::<SessionLeaseLite>(&content) {
                lease.file_mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(chrono::DateTime::<chrono::Utc>::from);
                out.push(lease);
            }
        }
    }
    out.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    out
}

/// The lease-state of one lease, given the ONE already-computed live-session
/// slice and `now`. Mirrors `aida-cli::lease_state_for` exactly:
///   - a review/claim lease (worktree-less advisory lock) is Live iff its
///     `creator_pid` is alive, else Stale (never Dormant);
///   - otherwise the worktree/live-claude/age matrix via [`classify_lease_state`].
// trace:BUG-677 trace:BUG-511 trace:TASK-957 | ai:claude
pub fn lease_state_for(
    l: &SessionLeaseLite,
    live_sessions: &[LiveSession],
    now: chrono::DateTime<chrono::Utc>,
) -> LeaseState {
    let worktree_exists = l.worktree_path.exists();
    let has_live_claude = || {
        live_sessions.iter().any(|s| {
            !s.stale_cwd && (s.cwd == l.worktree_path || s.cwd.starts_with(&l.worktree_path))
        })
    };
    // A foreign lease ages from its heartbeat, not started_at, so a live
    // long-running foreign session is not Stale. trace:BUG-2425 | ai:claude
    if !crate::pid_observer::PidObserver::current().can_observe(l.pid_namespace) {
        let advisory = l.review_verb || l.claim_verb;
        return classify_foreign_lease_state(
            advisory,
            worktree_exists,
            !advisory && has_live_claude(),
            now.signed_duration_since(l.heartbeat()).num_hours(),
        );
    }
    // Only an admitted holder replaces legacy reader policy. Foreign expiry
    // above remains independent of admission. trace:STORY-2537 trace:BUG-2458 | ai:codex
    if let Some(raw) = l.holder_record.as_deref() {
        let admitted = serde_json::from_str::<crate::proc_identity::HolderRecord>(raw)
            .map(|record| record.refusal().is_none())
            .unwrap_or(true);
        if admitted {
            let verdict = crate::proc_identity::recorded_holder(
                raw,
                l.active_pid,
                l.active_pid_start_time.as_deref(),
                l.pid_namespace,
            )
            .and_then(|record| record.observe());
            return match verdict {
                Ok(crate::proc_identity::Verdict::Alive) => LeaseState::Live,
                Ok(crate::proc_identity::Verdict::Dead(_)) => LeaseState::Stale,
                _ => LeaseState::Unknown,
            };
        }
    }
    let age_hours = now.signed_duration_since(l.started_at).num_hours();
    if l.review_verb || l.claim_verb {
        let alive = l
            .creator_pid
            .map(|pid| process_identity_is_alive(pid, l.creator_pid_start_time.as_deref()))
            .unwrap_or(false);
        return if alive {
            LeaseState::Live
        } else {
            LeaseState::Stale
        };
    }
    if let Some(pid) = l.active_pid {
        return if process_identity_is_alive(pid, l.active_pid_start_time.as_deref()) {
            LeaseState::Live
        } else {
            LeaseState::Stale
        };
    }
    classify_lease_state(worktree_exists, has_live_claude(), age_hours)
}

/// Does `lease`'s scope resolve to `spec`? True iff the raw scope string equals
/// (case-insensitively) the spec's agreed id OR its raw spec id — the same
/// match `aida-cli::spec_scoped_lease` / the `aida ps` row pass use. A generic
/// `harness-worktree` fan-out lease matches no spec, so its liveness is not
/// attributed to any row.
// trace:BUG-677 | ai:claude
fn scope_matches_spec(scope: &str, spec: &SpecLivenessInput) -> bool {
    [spec.agreed_id.as_deref(), spec.spec_id.as_deref()]
        .into_iter()
        .flatten()
        .any(|id| scope.eq_ignore_ascii_case(id))
}

/// Pure core of [`spec_liveness_map`]: given the spec projections, the session
/// leases, the ONE live-session slice, and `now`, build the per-spec verdict
/// map keyed by UPPER-CASED display id.
///
/// This reproduces `aida ps`'s picture collapsed to the per-spec liveness the
/// TUI renders (Live / Stale). Two passes, mirroring `build_running_work`:
///
///   1. **Row pass.** Every lease whose scope resolves to a known spec marks
///      that spec Live (if the lease is [`LeaseState::Live`]) else Stale. Live
///      is the strongest verdict and never downgrades.
///   2. **Orphan pass.** Every In-Progress work-item spec (rollup/stateless
///      types excluded) with no LIVE spec-scoped lease is Stale — the
///      flag-only / crashed-session case. `aida ps`'s "likely fan-out" framing
///      is informational only and does not change the Live/Stale verdict, so
///      it is intentionally not modelled here.
///
/// A spec absent from the map is Idle (the caller's lookup default).
// trace:BUG-677 | ai:claude
pub fn spec_verdicts(
    specs: &[SpecLivenessInput],
    leases: &[SessionLeaseLite],
    live: &[LiveSession],
    now: chrono::DateTime<chrono::Utc>,
) -> HashMap<String, SpecLiveness> {
    let mut map: HashMap<String, SpecLiveness> = HashMap::new();

    // Live wins: never let a later Stale overwrite an already-recorded Live.
    let upsert = |map: &mut HashMap<String, SpecLiveness>, disp: &str, state: SpecLiveness| {
        let key = disp.trim().to_ascii_uppercase();
        if key.is_empty() {
            return;
        }
        match map.get(&key) {
            Some(SpecLiveness::Live) => {}
            Some(SpecLiveness::Unknown) if state != SpecLiveness::Live => {}
            _ => {
                map.insert(key, state);
            }
        }
    };

    // Row pass: one entry per lease that resolves to a known spec.
    for l in leases {
        let state = lease_state_for(l, live, now);
        if let Some(spec) = specs.iter().find(|s| scope_matches_spec(&l.scope, s)) {
            let verdict = classify_spec_liveness(Some(state), false);
            upsert(&mut map, &spec.disp, verdict);
        }
    }

    // Orphan pass: In-Progress work-item specs with no LIVE spec-scoped lease.
    for s in specs {
        if !s.in_progress || s.orphan_excluded {
            continue;
        }
        let lease_state = leases
            .iter()
            .filter(|l| scope_matches_spec(&l.scope, s))
            .map(|l| lease_state_for(l, live, now))
            // If several leases claim the spec, the strongest (Live) wins — the
            // spec is genuinely being worked. Unknown outranks stale/dormant
            // evidence, while an observed live session is strongest.
            .min_by_key(|st| match st {
                LeaseState::Unknown => 1,
                LeaseState::Live => 0,
                LeaseState::Dormant => 2,
                LeaseState::Stale => 3,
            });
        match classify_spec_liveness(lease_state, true) {
            SpecLiveness::Unknown => upsert(&mut map, &s.disp, SpecLiveness::Unknown),
            SpecLiveness::Live => upsert(&mut map, &s.disp, SpecLiveness::Live),
            // Stale lease OR flag-only (no lease) both surface as Stale on the
            // TUI glyph — parity with `parse_ps_json`, which maps every orphaned
            // entry to Stale regardless of the stale-vs-flag-only sub-reason.
            SpecLiveness::Stale | SpecLiveness::FlagOnly => {
                upsert(&mut map, &s.disp, SpecLiveness::Stale)
            }
            // in_progress == true, so NoSession is unreachable here.
            SpecLiveness::NoSession => {}
        }
    }

    map
}

/// The in-process replacement for `aida ps --json`: probe `/proc` ONCE, read
/// the session leases, and classify each `specs` entry into its per-spec
/// [`SpecLiveness`] verdict. Keyed by UPPER-CASED display id; a spec absent
/// from the map is Idle.
///
/// The caller supplies `specs` from its already-loaded requirement store (the
/// TUI does — it need not re-open a backend on the probe thread). Read-only and
/// non-blocking beyond the one `/proc` walk + lease-dir read.
// trace:BUG-677
pub fn spec_liveness_map(
    project_root: &Path,
    specs: &[SpecLivenessInput],
) -> HashMap<String, SpecLiveness> {
    let now = chrono::Utc::now();
    let live = probe_live_claude_sessions();
    let leases = read_session_leases(project_root);
    spec_verdicts(specs, &leases, &live, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STORY-993: a headless agent's stdin is `/dev/null` — not a terminal.
    #[test]
    fn tty_from_stdin_link_rejects_non_terminals() {
        assert_eq!(
            tty_from_stdin_link("/dev/pts/3").as_deref(),
            Some("/dev/pts/3")
        );
        assert_eq!(
            tty_from_stdin_link("/dev/tty2").as_deref(),
            Some("/dev/tty2")
        );
        assert_eq!(tty_from_stdin_link("/dev/null"), None);
        assert_eq!(tty_from_stdin_link("/dev/tty"), None);
        assert_eq!(tty_from_stdin_link("pipe:[12345]"), None);
        assert_eq!(tty_from_stdin_link("/home/joe/log.txt"), None);
    }

    // ---- probe helpers (moved from aida-cli/src/process_probe.rs) ----------

    #[test]
    fn encode_cwd_replaces_slashes() {
        let p = Path::new("/home/joe/ai/aida-epic-20");
        assert_eq!(encode_cwd_for_projects(p), "-home-joe-ai-aida-epic-20");
    }

    #[test]
    fn encode_cwd_replaces_windows_backslashes() {
        let p = Path::new(r"C:\Users\joe\ai\aida-epic-20");
        assert_eq!(encode_cwd_for_projects(p), "C:-Users-joe-ai-aida-epic-20");
    }

    #[test]
    fn encode_cwd_handles_root() {
        let p = Path::new("/");
        assert_eq!(encode_cwd_for_projects(p), "-");
    }

    #[test]
    fn strip_deleted_recognises_proc_suffix() {
        let (real, stale) = strip_deleted_suffix(Path::new("/foo/bar (deleted)"));
        assert_eq!(real, Path::new("/foo/bar"));
        assert!(stale);
    }

    #[test]
    fn strip_deleted_passthrough_when_clean() {
        let (real, stale) = strip_deleted_suffix(Path::new("/foo/bar"));
        assert_eq!(real, Path::new("/foo/bar"));
        assert!(!stale);
    }

    #[test]
    fn is_claude_process_matches_name() {
        assert!(is_claude_process("claude", &[]));
        assert!(is_claude_process("Claude", &[]));
        assert!(!is_claude_process("clauded", &[]));
        assert!(!is_claude_process("claude-helper", &[]));
    }

    #[test]
    fn is_claude_process_falls_back_to_cmd() {
        assert!(is_claude_process(
            "node",
            &[
                "/usr/local/bin/claude".to_string(),
                "--something".to_string()
            ],
        ));
        assert!(!is_claude_process(
            "node",
            &["/usr/local/bin/clauded".to_string()]
        ));
    }

    // BUG-911: only executable/script argv positions identify Claude Code.
    // AIDA orchestrators can legitimately pass `--vendor claude`, but that
    // flag value must not make the orchestrator win a lease pid join.
    // trace:BUG-911 | ai:codex
    #[test]
    fn is_claude_process_ignores_vendor_flag_argument() {
        assert!(!is_claude_process(
            "aida",
            &[
                "aida".to_string(),
                "queue".to_string(),
                "work".to_string(),
                "STORY-993".to_string(),
                "--vendor".to_string(),
                "claude".to_string(),
                "--auto-complete".to_string(),
                "--no-human=both".to_string(),
            ],
        ));
    }

    // BUG-911: keep the packaged JS launcher shape working without scanning
    // arbitrary argv tokens after flags.
    // trace:BUG-911 | ai:codex
    #[test]
    fn is_claude_process_accepts_runtime_script_position_only() {
        assert!(is_claude_process(
            "node",
            &[
                "/usr/bin/node".to_string(),
                "/usr/local/lib/node_modules/@anthropic-ai/claude-code/claude".to_string(),
            ],
        ));
        assert!(!is_claude_process(
            "node",
            &[
                "/usr/bin/node".to_string(),
                "--inspect".to_string(),
                "/usr/local/bin/claude".to_string(),
            ],
        ));
    }

    // BUG-752: the ancestor-chain claude selection — a harness (Agent-tool)
    // register hook runs as aida ← sh ← claude(harness); the selector must
    // find the harness pid, skip non-claude ancestors, and yield None when no
    // claude is anywhere in the chain. trace:BUG-752 | ai:claude
    #[test]
    fn nearest_claude_in_chain_picks_first_claude_ancestor() {
        let empty: Vec<String> = vec![];
        let chain = [
            (100_u32, "aida", empty.as_slice()),
            (90_u32, "sh", empty.as_slice()),
            (80_u32, "claude", empty.as_slice()),
            (70_u32, "claude", empty.as_slice()),
        ];
        assert_eq!(nearest_claude_in_chain(chain), Some(80));
    }

    // trace:BUG-752 | ai:claude
    #[test]
    fn nearest_claude_in_chain_none_without_claude_ancestor() {
        let empty: Vec<String> = vec![];
        let chain = [
            (100_u32, "aida", empty.as_slice()),
            (90_u32, "bash", empty.as_slice()),
            (1_u32, "systemd", empty.as_slice()),
        ];
        assert_eq!(nearest_claude_in_chain(chain), None);
    }

    #[test]
    fn nearest_aida_in_chain_selects_nearest_and_none_without_aida() {
        let chain = vec![
            (10, "worker", vec!["worker".to_string()]),
            (11, "aida", vec!["aida".to_string()]),
            (12, "aida", vec!["aida".to_string()]),
        ];
        assert_eq!(
            nearest_aida_in_chain(chain.iter().map(|(p, n, c)| (*p, *n, c.as_slice()))),
            Some(11)
        );
        let chain = vec![(10, "shell", vec!["bash".to_string()])];
        assert_eq!(
            nearest_aida_in_chain(chain.iter().map(|(p, n, c)| (*p, *n, c.as_slice()))),
            None
        );
    }

    // trace:BUG-752 | ai:claude
    #[test]
    fn nearest_claude_in_chain_matches_via_cmd_fallback() {
        let empty: Vec<String> = vec![];
        let cmd = vec!["/usr/local/bin/claude".to_string(), "-p".to_string()];
        let chain = [
            (100_u32, "aida", empty.as_slice()),
            (90_u32, "node", cmd.as_slice()),
        ];
        assert_eq!(nearest_claude_in_chain(chain), Some(90));
    }

    #[test]
    fn walk_ancestor_pids_includes_self_and_terminates() {
        let me = std::process::id();
        let chain = walk_ancestor_pids(me);
        assert!(!chain.is_empty());
        assert_eq!(chain[0], me);
        assert!(chain.len() < 100);
    }

    #[test]
    fn pid_is_alive_true_for_self() {
        assert!(pid_is_alive(std::process::id()));
    }

    #[test]
    fn process_identity_accepts_alive_legacy_record_without_start_time() {
        assert!(process_identity_is_alive_with(
            42,
            None,
            |_| true,
            |_| panic!("legacy records do not require a kernel start-time probe"),
            |_| panic!("legacy records do not require an exact start-time probe"),
        ));
    }

    #[test]
    fn process_identity_accepts_alive_pid_when_live_start_time_is_unreadable() {
        assert!(process_identity_is_alive_with(
            42,
            Some("2026-09-18T12:00:00+00:00"),
            |_| true,
            |_| None,
            |_| panic!("a legacy rfc3339 record must not probe the exact identity"),
        ));
    }

    #[test]
    fn process_identity_rejects_alive_pid_with_different_start_time() {
        assert!(!process_identity_is_alive_with(
            42,
            Some("2026-09-18T12:00:00+00:00"),
            |_| true,
            |_| Some("2026-09-18T12:00:01+00:00".to_string()),
            |_| panic!("a legacy rfc3339 record must not probe the exact identity"),
        ));
    }

    #[test]
    fn process_identity_accepts_alive_pid_with_equal_start_time() {
        assert!(process_identity_is_alive_with(
            42,
            Some("2026-09-18T12:00:00+00:00"),
            |_| true,
            |_| Some("2026-09-18T12:00:00+00:00".to_string()),
            |_| panic!("a legacy rfc3339 record must not probe the exact identity"),
        ));
    }

    // ---- TASK-1750: scheme-aware identity comparison ----------------------

    fn never_probed(_: u32) -> Option<String> {
        panic!("this identity source must not be probed for this record format")
    }

    fn identity_alive(
        recorded: &str,
        legacy: impl FnOnce(u32) -> Option<String>,
        exact: impl FnOnce(u32) -> Option<String>,
    ) -> bool {
        process_identity_is_alive_with(42, Some(recorded), |_| true, legacy, exact)
    }

    #[test]
    fn legacy_rfc3339_record_is_dead_when_the_pid_is_dead() {
        assert!(!process_identity_is_alive_with(
            42,
            Some("2026-09-18T12:00:00+00:00"),
            |_| false,
            never_probed,
            never_probed,
        ));
    }

    #[test]
    fn exact_linux_record_alive_when_ticks_match() {
        assert!(identity_alive(
            "linux-starttime:987654",
            never_probed,
            |_| Some("linux-starttime:987654".to_string()),
        ));
    }

    #[test]
    fn exact_linux_record_dead_when_pid_was_reused() {
        assert!(!identity_alive(
            "linux-starttime:987654",
            never_probed,
            |_| Some("linux-starttime:987655".to_string()),
        ));
    }

    #[test]
    fn exact_linux_record_dead_when_the_pid_is_dead() {
        assert!(!process_identity_is_alive_with(
            42,
            Some("linux-starttime:987654"),
            |_| false,
            never_probed,
            never_probed,
        ));
    }

    #[test]
    fn exact_record_alive_when_live_identity_is_unreadable() {
        assert!(identity_alive(
            "linux-starttime:987654",
            never_probed,
            |_| None
        ));
    }

    // The motivating hazard: the rfc3339 identity is derived from boot time
    // plus ticks, so a boot-time (btime) shift moves it while the process is
    // unchanged. An exact record compares ticks, never the shifted wall time.
    #[test]
    fn exact_record_survives_a_boot_time_shift() {
        let ticks = "linux-starttime:987654";
        assert!(identity_alive(
            ticks,
            // The wall-clock identity has moved by a second: a legacy
            // comparison would call this holder dead.
            |_| Some("2026-09-18T12:00:01+00:00".to_string()),
            |_| Some(ticks.to_string()),
        ));
    }

    #[test]
    fn sysinfo_start_record_matches_and_mismatches() {
        let rec = "sysinfo-start:2026-09-18T12:00:00+00:00";
        assert!(identity_alive(rec, never_probed, |_| Some(rec.to_string())));
        assert!(!identity_alive(rec, never_probed, |_| Some(
            "sysinfo-start:2026-09-18T12:00:07+00:00".to_string()
        )));
    }

    // A record written in one exact scheme read where the live identity is in
    // the other (another platform/build wrote it) is not comparable: alive.
    #[test]
    fn cross_scheme_exact_record_is_unknown_and_never_reclaimed() {
        assert!(identity_alive(
            "sysinfo-start:2026-09-18T12:00:00+00:00",
            never_probed,
            |_| Some("linux-starttime:987654".to_string()),
        ));
        assert!(identity_alive(
            "linux-starttime:987654",
            never_probed,
            |_| Some("sysinfo-start:2026-09-18T12:00:00+00:00".to_string()),
        ));
    }

    // Signoff condition (a): an unrecognised scheme or an unparsable record is
    // Unknown, which reads alive (never reclaim). Neither probe is consulted.
    #[test]
    fn unrecognised_or_unparsable_record_is_unknown_and_never_reclaimed() {
        for rec in [
            "windows-start:1234",
            "linux-starttime:not-a-number",
            "linux-starttime:",
            "sysinfo-start:yesterday",
            "garbage",
            "",
        ] {
            assert!(
                identity_alive(rec, never_probed, never_probed),
                "{rec:?} must read alive (Unknown)"
            );
        }
    }

    #[test]
    fn recorded_identity_format_classifies_each_writer() {
        assert_eq!(
            recorded_identity_format("2026-09-18T12:00:00+00:00"),
            RecordedIdentityFormat::Legacy
        );
        assert_eq!(
            recorded_identity_format("linux-starttime:1"),
            RecordedIdentityFormat::Exact
        );
        assert_eq!(
            recorded_identity_format("sysinfo-start:2026-09-18T12:00:00+00:00"),
            RecordedIdentityFormat::Exact
        );
        assert_eq!(
            recorded_identity_format("linux-starttime:-1"),
            RecordedIdentityFormat::Unrecognised
        );
        assert_eq!(
            recorded_identity_format("linux-starttime:0"),
            RecordedIdentityFormat::Exact
        );
    }

    // ---- TASK-1768: strict identity match for signal paths ----------------

    // Only the canonical ticks spelling classifies exact: a sign or a leading
    // zero (which `u64::from_str` would accept) is Unknown.
    // trace:TASK-1768 | ai:claude
    #[test]
    fn non_canonical_linux_ticks_are_unrecognised() {
        for rec in [
            "linux-starttime:+5",
            "linux-starttime:007",
            "linux-starttime: 5",
            "linux-starttime:５",
        ] {
            assert_eq!(
                recorded_identity_format(rec),
                RecordedIdentityFormat::Unrecognised,
                "{rec:?}"
            );
        }
    }

    fn strict(
        recorded: &str,
        legacy: impl FnOnce(u32) -> Option<String>,
        exact: impl FnOnce(u32) -> Option<String>,
    ) -> bool {
        process_identity_matches_strict_with(42, recorded, |_| true, legacy, exact)
    }

    // trace:TASK-1768 | ai:claude
    #[test]
    fn strict_match_is_false_for_every_unknown_record() {
        for rec in [
            "windows-start:1234",
            "linux-starttime:not-a-number",
            "linux-starttime:",
            "linux-starttime:+5",
            "linux-starttime:007",
            "sysinfo-start:yesterday",
            "garbage",
            "wrong-identity",
            "",
        ] {
            assert!(
                !strict(rec, never_probed, never_probed),
                "{rec:?} must not match"
            );
            // The lenient lock-holding probe is unchanged: Unknown reads alive.
            assert!(
                identity_alive(rec, never_probed, never_probed),
                "{rec:?} lenient"
            );
        }
    }

    // trace:TASK-1768 | ai:claude
    #[test]
    fn strict_match_is_false_for_cross_scheme_and_unreadable_live_identity() {
        let cross = |_: u32| Some("sysinfo-start:2026-09-18T12:00:00+00:00".to_string());
        assert!(!strict("linux-starttime:5", never_probed, cross));
        assert!(identity_alive("linux-starttime:5", never_probed, cross));
        assert!(!strict("linux-starttime:5", never_probed, |_| None));
        assert!(identity_alive("linux-starttime:5", never_probed, |_| None));
        let legacy = "2026-09-18T12:00:00+00:00";
        assert!(!strict(legacy, |_| None, never_probed));
        assert!(identity_alive(legacy, |_| None, never_probed));
    }

    // trace:TASK-1768 | ai:claude
    #[test]
    fn strict_match_requires_a_live_pid_and_a_positive_match() {
        let legacy = "2026-09-18T12:00:00+00:00";
        assert!(strict(legacy, |_| Some(legacy.to_string()), never_probed));
        assert!(!strict(
            legacy,
            |_| Some("2026-09-18T12:00:01+00:00".to_string()),
            never_probed
        ));
        assert!(strict("linux-starttime:5", never_probed, |_| Some(
            "linux-starttime:5".into()
        )));
        assert!(!strict("linux-starttime:5", never_probed, |_| Some(
            "linux-starttime:6".into()
        )));
        assert!(!process_identity_matches_strict_with(
            42,
            legacy,
            |_| false,
            never_probed,
            never_probed
        ));
        // And the real probe agrees for this very process.
        let me = std::process::id();
        let mine = process_start_identity(me).expect("own identity");
        assert!(process_identity_matches_strict(me, &mine));
        assert!(!process_identity_matches_strict(me, "garbage"));
    }

    // Signoff condition (b) round trip: what the current binary writes for
    // itself (`process_start_identity`, now emitting exact `linux-starttime:<ticks>`)
    // and pre-upgrade legacy records (`process_start_identity_legacy`) both
    // read alive through the canonical path.
    // trace:BUG-2130 | ai:agy
    #[test]
    fn current_writer_records_round_trip_alive_for_self() {
        let me = std::process::id();
        let current = process_start_identity(me).expect("own canonical identity");
        assert_eq!(
            recorded_identity_format(&current),
            RecordedIdentityFormat::Exact
        );
        assert!(process_identity_is_alive(me, Some(&current)));
        let legacy = process_start_identity_legacy(me).expect("own legacy identity");
        assert_eq!(
            recorded_identity_format(&legacy),
            RecordedIdentityFormat::Legacy
        );
        assert!(process_identity_is_alive(me, Some(&legacy)));
        let exact = process_start_identity_exact(me).expect("own exact identity");
        assert_eq!(current, exact);
        assert_eq!(
            recorded_identity_format(&exact),
            RecordedIdentityFormat::Exact
        );
        assert!(process_identity_is_alive(me, Some(&exact)));
    }

    // BUG-2130: when NTP / VM resume shifts btime so the legacy rfc3339 start
    // time drifts by 1-2s, a record written by `process_start_identity`
    // (`linux-starttime:<ticks>`) remains alive and strictly matching without
    // consulting the btime-dependent legacy probe.
    // trace:BUG-2130 | ai:agy
    #[test]
    fn bug_2130_exact_start_identity_survives_btime_shift() {
        let me = std::process::id();
        let recorded = process_start_identity(me).expect("own identity");
        assert!(recorded.starts_with(NATIVE_EXACT_SCHEME), "{recorded}");
        let shifted_legacy = |_: u32| Some("2026-09-18T12:00:02+00:00".to_string());
        // A legacy RFC3339 record written before the 2s btime drift fails against
        // the shifted legacy probe...
        assert!(!identity_alive(
            "2026-09-18T12:00:00+00:00",
            shifted_legacy,
            |_| Some(recorded.clone())
        ));
        // ...whereas the exact record written by `process_start_identity` ignores
        // the shifted legacy probe (and does not even invoke it) and stays alive /
        // strictly matching.
        assert!(identity_alive(&recorded, shifted_legacy, |_| Some(
            recorded.clone()
        )));
        assert!(strict(&recorded, shifted_legacy, |_| Some(
            recorded.clone()
        )));
        assert!(identity_alive(&recorded, never_probed, |_| Some(
            recorded.clone()
        )));
        assert!(strict(&recorded, never_probed, |_| Some(recorded.clone())));
    }

    // Round trip through an on-disk record: serialize the current writer's
    // identity to a file, read it back, and it still reads alive.
    #[test]
    fn on_disk_record_from_current_binary_reads_alive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("holder");
        let me = std::process::id();
        let start = process_start_identity(me).expect("own identity");
        std::fs::write(&path, format!("pid={me}\npid_start={start}\n")).expect("write");
        let body = std::fs::read_to_string(&path).expect("read");
        let recorded = body
            .lines()
            .find_map(|l| l.strip_prefix("pid_start="))
            .expect("pid_start line");
        assert!(process_identity_is_alive(me, Some(recorded)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exact_identity_for_self_is_linux_ticks_and_stable() {
        let me = std::process::id();
        let a = process_start_identity_exact(me).expect("own identity");
        assert!(a.starts_with("linux-starttime:"), "{a}");
        assert_eq!(Some(a), process_start_identity_exact(me));
        assert_eq!(process_start_identity_exact(0), None);
    }

    #[test]
    fn proc_stat_starttime_parses_field_22() {
        // Command name with spaces and a closing paren; starttime = 987654.
        let stat = "4242 (aida (tick) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 50";
        assert_eq!(parse_proc_stat_starttime(stat), Some(987_654));
        assert_eq!(parse_proc_stat_starttime("garbage"), None);
    }

    #[test]
    fn pid_is_alive_false_for_unused_pid() {
        assert!(!pid_is_alive(u32::MAX - 1));
    }

    // A pid that wraps negative as pid_t must not become a process-group
    // probe: `u32::MAX` would be `kill(-1, 0)`, which succeeds.
    // trace:TASK-1750 | ai:claude
    #[test]
    fn pid_is_alive_false_for_pids_beyond_pid_t() {
        assert!(!pid_is_alive(u32::MAX));
        assert!(!pid_is_alive(i32::MAX as u32 + 1));
    }

    // BUG-613: pid 0 must never read as alive. trace:BUG-613 | ai:claude
    #[test]
    fn pid_is_alive_false_for_pid_zero() {
        assert!(!pid_is_alive(0));
    }

    // BUG-613: a reaped child is dead. trace:BUG-613
    #[cfg(unix)]
    #[test]
    fn pid_is_alive_false_after_child_reaped() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn `true`");
        let pid = child.id();
        child.wait().expect("reap child");
        assert!(!pid_is_alive(pid));
    }

    // BUG-1741: a genuinely running child is alive. trace:BUG-1741 | ai:claude
    #[cfg(unix)]
    #[test]
    fn pid_is_alive_true_for_running_child() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn `sleep 30`");
        let pid = child.id();
        let alive = pid_is_alive(pid);
        child.kill().expect("kill child");
        child.wait().expect("reap child");
        assert!(alive, "a running, unreaped child must read alive");
    }

    /// Spawn a child, let it exit, and do NOT reap it: the kernel keeps its
    /// `/proc/<pid>/stat` entry in state `Z` until `wait()`. Returns the
    /// `Child` so the caller can reap it after asserting. Linux-only: the
    /// polling loop reads procfs to know the exit has actually happened.
    // trace:BUG-1741 | ai:claude
    #[cfg(target_os = "linux")]
    fn spawn_unreaped_zombie() -> std::process::Child {
        let child = std::process::Command::new("true")
            .spawn()
            .expect("spawn `true`");
        let stat_path = format!("/proc/{}/stat", child.id());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let stat = std::fs::read_to_string(&stat_path).expect("zombie keeps its stat file");
            let state = stat
                .rfind(')')
                .and_then(|i| stat[i + 1..].split_whitespace().next());
            if state == Some("Z") {
                return child;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child never reached state Z; last stat: {stat}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    // BUG-1741 acceptance 1/4: an exited-but-unreaped (defunct) child is NOT
    // alive, even though `kill(pid, 0)` still answers 0 for it. Mutation
    // proof (acceptance 5): against the bare `kill(pid, 0)` predicate this
    // test fails — the zombie probes as alive. trace:BUG-1741 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn pid_is_alive_false_for_unreaped_zombie() {
        let mut child = spawn_unreaped_zombie();
        let alive = pid_is_alive(child.id());
        child.wait().expect("reap zombie");
        assert!(!alive, "a defunct (state Z) process must read dead");
    }

    // BUG-1741 acceptance 6: the TASK-1284 start-time identity guard does NOT
    // cover zombies — a zombie keeps its original start time, so recorded and
    // live identities still match and only the `pid_is_alive` zombie check
    // rejects it. trace:BUG-1741 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn zombie_keeps_start_identity_so_only_the_liveness_probe_rejects_it() {
        let mut child = spawn_unreaped_zombie();
        let live_identity = process_start_identity(child.id());
        let rejected = !process_identity_is_alive(child.id(), live_identity.as_deref());
        child.wait().expect("reap zombie");
        assert!(
            live_identity.is_some(),
            "a zombie still reports a kernel start time, so the identity \
             comparison alone would pass it through"
        );
        assert!(
            rejected,
            "identity guard + zombie-aware liveness rejects it"
        );
    }

    #[cfg(target_os = "linux")]
    fn read_real_stat(pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
    }

    // BUG-HOME-039: the zombie is reaped after the stat read but before
    // anything else looks. The single read already saw state Z, so it is
    // dead, with or without a recorded identity. Mutation proof: the old
    // `kill` → reap → stat-read order saw `kill` succeed, then a missing stat
    // file, and reported the reaped process alive.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn snapshot_dead_when_zombie_reaped_after_the_stat_read() {
        let mut child = spawn_unreaped_zombie();
        let pid = child.id();
        let recorded = process_start_identity_exact(pid).expect("zombie identity");
        let snapshot = process_snapshot_with(
            pid,
            |pid| {
                let stat = read_real_stat(pid);
                child.wait().expect("reap zombie");
                stat
            },
            kill_probe,
        );
        assert_eq!(snapshot, ProcessSnapshot::DEAD);
        assert!(!identity_alive_from_snapshot(
            pid,
            Some(&recorded),
            snapshot.clone()
        ));
        assert!(!identity_alive_from_snapshot(pid, None, snapshot));
    }

    // BUG-HOME-039: the zombie is reaped before the stat read lands, so the
    // read fails. `kill` runs after the reap, finds no process, and the
    // snapshot is dead rather than alive-with-unknown-identity.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn snapshot_dead_when_zombie_reaped_before_the_stat_read() {
        let mut child = spawn_unreaped_zombie();
        let pid = child.id();
        let recorded = process_start_identity_exact(pid).expect("zombie identity");
        let snapshot = process_snapshot_with(
            pid,
            |pid| {
                child.wait().expect("reap zombie");
                read_real_stat(pid)
            },
            kill_probe,
        );
        assert_eq!(snapshot, ProcessSnapshot::DEAD);
        assert!(!identity_alive_from_snapshot(
            pid,
            Some(&recorded),
            snapshot
        ));
    }

    // The single read keeps the live verdict and the identity together: a
    // running child is alive with the identity its writer would record, and
    // `kill` is not consulted.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn snapshot_of_running_child_carries_its_identity_without_kill() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn `sleep 30`");
        let pid = child.id();
        let snapshot = process_snapshot_with(pid, read_real_stat, |_| {
            panic!("kill must not be consulted when the stat file is readable")
        });
        let recorded = process_start_identity(pid);
        child.kill().expect("kill child");
        child.wait().expect("reap child");
        assert!(snapshot.alive);
        assert_eq!(snapshot.exact_identity, recorded);
        assert!(identity_alive_from_snapshot(
            pid,
            recorded.as_deref(),
            snapshot
        ));
    }

    // An unreadable stat file (procfs hiding another user's process) defers to
    // `kill`: EPERM still means alive, and with no identity read the recorded
    // one cannot be compared, so the pid stays alive.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-039 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn snapshot_falls_back_to_kill_when_stat_is_unreadable() {
        let alive = process_snapshot_with(42, |_| None, |_| true);
        assert!(alive.alive);
        assert_eq!(alive.exact_identity, None);
        assert!(identity_alive_from_snapshot(
            42,
            Some("linux-starttime:1"),
            alive
        ));
        assert_eq!(
            process_snapshot_with(42, |_| None, |_| false),
            ProcessSnapshot::DEAD
        );
        assert_eq!(
            process_snapshot_with(42, |_| Some("garbage".into()), |_| false),
            ProcessSnapshot::DEAD
        );
        assert_eq!(
            process_snapshot_with(0, |_| panic!("pid 0 is never read"), |_| true),
            ProcessSnapshot::DEAD
        );
    }

    // ---- lease-state classifier -------------------------------------------

    #[test]
    fn classify_lease_state_matrix() {
        // Live claude in the worktree → Live regardless of age.
        assert_eq!(classify_lease_state(true, true, 0), LeaseState::Live);
        assert_eq!(classify_lease_state(true, true, 100), LeaseState::Live);
        // No claude, young worktree → Dormant.
        assert_eq!(classify_lease_state(true, false, 1), LeaseState::Dormant);
        // No claude, old worktree → Stale.
        assert_eq!(classify_lease_state(true, false, 24), LeaseState::Stale);
        // Missing worktree → Stale regardless.
        assert_eq!(classify_lease_state(false, false, 0), LeaseState::Stale);
    }

    #[test]
    fn lease_state_label_is_pure() {
        assert_eq!(LeaseState::Live.label(), "live");
        assert_eq!(LeaseState::Dormant.label(), "dormant");
        assert_eq!(LeaseState::Stale.label(), "stale");
    }

    // ---- per-spec liveness classifier (acceptance criterion 4) -------------

    // BUG-677 acceptance: the aida-core classifier returns the SAME verdict for
    // a LIVE session, a STALE session, and a FLAG-ONLY session — the exact
    // matrix the prior aida-cli `classify_spec_liveness` produced.
    // trace:BUG-677 | ai:claude
    #[test]
    fn classify_spec_liveness_live_stale_flag_only() {
        // A live spec-scoped lease → Live.
        assert_eq!(
            classify_spec_liveness(Some(LeaseState::Live), true),
            SpecLiveness::Live
        );
        // A stale (or dormant) spec-scoped lease → Stale.
        assert_eq!(
            classify_spec_liveness(Some(LeaseState::Stale), true),
            SpecLiveness::Stale
        );
        assert_eq!(
            classify_spec_liveness(Some(LeaseState::Dormant), true),
            SpecLiveness::Stale
        );
        // In-Progress with NO lease → FlagOnly (orphaned status flag).
        assert_eq!(classify_spec_liveness(None, true), SpecLiveness::FlagOnly);
        // Not In-Progress with no lease → NoSession.
        assert_eq!(classify_spec_liveness(None, false), SpecLiveness::NoSession);
    }

    // ---- spec_verdicts (in-process parity with `aida ps` → parse_ps_json) --

    fn spec(disp: &str, in_progress: bool) -> SpecLivenessInput {
        SpecLivenessInput {
            disp: disp.to_string(),
            agreed_id: Some(disp.to_string()),
            spec_id: Some(disp.to_string()),
            in_progress,
            orphan_excluded: false,
        }
    }

    fn lease(scope: &str, worktree: &str) -> SessionLeaseLite {
        SessionLeaseLite {
            holder_record: None,
            pid_namespace: crate::pid_observer::current_pid_namespace(),
            scope: scope.to_string(),
            worktree_path: PathBuf::from(worktree),
            started_at: chrono::Utc::now(),
            creator_pid: None,
            creator_pid_start_time: None,
            active_pid: None,
            active_pid_start_time: None,
            review_verb: false,
            claim_verb: false,
            authorized_by: None,
            driver: None,
            file_mtime: None,
        }
    }

    #[test]
    fn active_pid_backs_process_lease_liveness() {
        let mut l = lease("TASK-741", ".");
        l.active_pid = Some(std::process::id());
        assert_eq!(
            lease_state_for(&l, &[], chrono::Utc::now()),
            LeaseState::Live
        );
    }

    #[test]
    fn dead_active_pid_makes_process_lease_stale() {
        let mut l = lease("TASK-741", ".");
        l.active_pid = Some(0);
        assert_eq!(
            lease_state_for(&l, &[], chrono::Utc::now()),
            LeaseState::Stale
        );
    }

    // trace:STORY-2537 trace:BUG-2458 | ai:codex
    #[test]
    fn refused_holder_preserves_legacy_policy_and_foreign_backstop() {
        use crate::proc_identity::{HolderRecord, HolderRefusal};
        let now = chrono::Utc::now();
        let mut l = lease("BUG-2458", ".");
        l.active_pid = Some(std::process::id());
        l.holder_record = Some(
            serde_json::to_string(&HolderRecord::refused(HolderRefusal::EvidenceUnavailable(
                "no cooperative handoff".into(),
            )))
            .unwrap(),
        );
        assert_eq!(lease_state_for(&l, &[], now), LeaseState::Live);
        l.active_pid = Some(0);
        assert_eq!(lease_state_for(&l, &[], now), LeaseState::Stale);
        l.pid_namespace = l.pid_namespace.map(|ns| ns ^ 1);
        assert_eq!(lease_state_for(&l, &[], now), LeaseState::Unknown);
        l.started_at = now - chrono::Duration::hours(25);
        assert_eq!(lease_state_for(&l, &[], now), LeaseState::Stale);
        // Malformed admission is unknown locally, but cannot suppress the
        // separate foreign-namespace expiry policy either.
        l.holder_record = Some("broken".into());
        assert_eq!(lease_state_for(&l, &[], now), LeaseState::Stale);
        l.pid_namespace = crate::pid_observer::current_pid_namespace();
        assert_eq!(lease_state_for(&l, &[], now), LeaseState::Unknown);
    }

    #[test]
    fn spec_verdicts_marks_live_stale_and_flag_only() {
        // TASK-1 has a live lease (a live claude sits in its worktree).
        // TASK-2 has a spec-scoped lease but no live claude and a missing
        //        worktree → the lease is Stale.
        // TASK-3 is In-Progress with no lease at all → flag-only → Stale.
        // TASK-9 is not In-Progress and unleased → absent (Idle).
        let now = chrono::Utc::now();
        let live_wt = std::env::temp_dir().join("aida-bug677-live");
        std::fs::create_dir_all(&live_wt).unwrap();

        let specs = vec![
            spec("TASK-1", true),
            spec("TASK-2", true),
            spec("TASK-3", true),
            spec("TASK-9", false),
        ];
        let leases = vec![
            lease("TASK-1", live_wt.to_str().unwrap()),
            lease("TASK-2", "/nonexistent/task-2-worktree"),
        ];
        let live = vec![LiveSession {
            pid: 4242,
            cwd: live_wt.clone(),
            jsonl: None,
            stale_cwd: false,
        }];

        let map = spec_verdicts(&specs, &leases, &live, now);
        assert_eq!(map.get("TASK-1"), Some(&SpecLiveness::Live));
        assert_eq!(map.get("TASK-2"), Some(&SpecLiveness::Stale));
        assert_eq!(map.get("TASK-3"), Some(&SpecLiveness::Stale));
        assert!(!map.contains_key("TASK-9"));

        let _ = std::fs::remove_dir_all(&live_wt);
    }

    #[test]
    fn spec_verdicts_live_wins_over_stale_and_folds_case() {
        // A lowercase-scoped live lease AND an In-Progress flag for the same
        // spec: Live must win, and the key must fold to the upper-cased disp.
        let now = chrono::Utc::now();
        let live_wt = std::env::temp_dir().join("aida-bug677-livewins");
        std::fs::create_dir_all(&live_wt).unwrap();

        let specs = vec![SpecLivenessInput {
            disp: "TASK-7".to_string(),
            agreed_id: Some("TASK-7".to_string()),
            spec_id: Some("TASK-7".to_string()),
            in_progress: true,
            orphan_excluded: false,
        }];
        let leases = vec![lease("task-7", live_wt.to_str().unwrap())];
        let live = vec![LiveSession {
            pid: 99,
            cwd: live_wt.clone(),
            jsonl: None,
            stale_cwd: false,
        }];

        let map = spec_verdicts(&specs, &leases, &live, now);
        assert_eq!(map.get("TASK-7"), Some(&SpecLiveness::Live));

        let _ = std::fs::remove_dir_all(&live_wt);
    }

    #[test]
    fn spec_verdicts_excludes_rollup_types_from_orphan_pass() {
        // An In-Progress epic (rollup type) with no lease must NOT read Stale —
        // it never holds a spec-scoped lease, so `aida ps` skips it. Parity:
        // absent from the map → Idle.
        let now = chrono::Utc::now();
        let specs = vec![SpecLivenessInput {
            disp: "EPIC-1".to_string(),
            agreed_id: Some("EPIC-1".to_string()),
            spec_id: Some("EPIC-1".to_string()),
            in_progress: true,
            orphan_excluded: true,
        }];
        let map = spec_verdicts(&specs, &[], &[], now);
        assert!(!map.contains_key("EPIC-1"));
    }

    #[test]
    fn read_session_leases_missing_dir_is_empty() {
        let dir = std::env::temp_dir().join("aida-bug677-nonexistent-XYZ");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_session_leases(&dir).is_empty());
    }

    // ---- STORY-711 slice 1: `authorized_by` on SessionLeaseLite ------------

    #[test]
    fn authorized_by_round_trips_through_toml() {
        let mut l = lease("FR-1", "/tmp/wt");
        l.authorized_by = Some("advisor-abc".to_string());
        let toml_str = toml::to_string_pretty(&l).unwrap();
        let back: SessionLeaseLite = toml::from_str(&toml_str).unwrap();
        assert_eq!(back, l);
        assert_eq!(back.authorized_by.as_deref(), Some("advisor-abc"));
    }

    #[test]
    fn authorized_by_defaults_to_none_for_old_toml_without_the_field() {
        // A lease TOML written before STORY-711 has no `authorized_by` key at
        // all — it must still deserialize, reading `None`.
        let old_toml = r#"
scope = "FR-1"
worktree_path = "/tmp/wt"
started_at = "2026-01-01T00:00:00Z"
"#;
        let l: SessionLeaseLite = toml::from_str(old_toml).unwrap();
        assert_eq!(l.authorized_by, None);
    }

    // ---- BUG-777: orphaned-lease recovery matrix ---------------------------

    /// Every recorded pid absent from the process table → verifiably gone.
    #[test]
    fn owner_gone_when_every_recorded_pid_is_dead() {
        let gone = lease_owner_process_gone(Some(11), None, Some(22), None, |_, _| false);
        assert_eq!(gone, Some(true));
    }

    /// A live creator pid pins leases that have no active child pid.
    #[test]
    fn owner_not_gone_when_creator_pid_is_alive_without_active_pid() {
        let gone = lease_owner_process_gone(None, None, Some(22), None, |p, _| p == 22);
        assert_eq!(gone, Some(false));
    }

    /// BUG-1111: active_pid is the authoritative child for process-backed
    /// headless leases; a live creator/orchestrator pid must not mask a dead
    /// vendor child.
    #[test]
    fn active_pid_is_authoritative_over_live_creator_pid() {
        let gone = lease_owner_process_gone(Some(11), None, Some(22), None, |p, _| p == 22);
        assert_eq!(gone, Some(true));
    }

    #[test]
    fn live_active_pid_is_not_gone_even_if_creator_pid_is_dead() {
        let gone = lease_owner_process_gone(Some(11), None, Some(22), None, |p, _| p == 11);
        assert_eq!(gone, Some(false));
    }

    #[test]
    fn owner_gone_when_pid_is_recycled_with_different_start_identity() {
        let gone =
            lease_owner_process_gone(Some(11), Some("old-start"), None, None, |pid, start| {
                pid == 11 && start == Some("new-start")
            });
        assert_eq!(gone, Some(true));
    }

    /// No pid recorded at all → undeterminable, never "gone".
    #[test]
    fn owner_liveness_undeterminable_without_any_recorded_pid() {
        let gone = lease_owner_process_gone(None, None, None, None, |_, _| true);
        assert_eq!(gone, None);
    }

    /// (a) The canonical repro: the owning session exited, its worktree has no
    /// uncommitted changes → reclaimable, which is what lets one recovery verb
    /// take the scope.
    #[test]
    fn stale_lease_with_dead_owner_and_clean_worktree_is_reclaimable() {
        let v = classify_stale_lease_recovery(
            LeaseState::Stale,
            /* owner_process_gone */ Some(true),
            /* worktree_exists */ true,
            /* dirty */ 0,
        );
        assert_eq!(
            v,
            StaleLeaseRecovery::ReclaimableClean {
                worktree_missing: false
            }
        );
    }

    /// A `Dormant` lease (worktree present, no live claude, <24h) whose pid is
    /// demonstrably dead is equally reclaimable — the mtime/age clock guards
    /// silent sweeps, not the explicit recovery verb.
    #[test]
    fn dormant_lease_with_dead_owner_and_clean_worktree_is_reclaimable() {
        let v = classify_stale_lease_recovery(LeaseState::Dormant, Some(true), true, 0);
        assert_eq!(
            v,
            StaleLeaseRecovery::ReclaimableClean {
                worktree_missing: false
            }
        );
    }

    /// Worktree gone entirely — nothing to lose, flagged so the message can say so.
    #[test]
    fn stale_lease_with_missing_worktree_reports_worktree_missing() {
        let v = classify_stale_lease_recovery(LeaseState::Stale, Some(true), false, 0);
        assert_eq!(
            v,
            StaleLeaseRecovery::ReclaimableClean {
                worktree_missing: true
            }
        );
    }

    /// (b) A live lease is NEVER reapable, even with a clean worktree.
    #[test]
    fn live_lease_is_never_reclaimable() {
        let v = classify_stale_lease_recovery(LeaseState::Live, Some(true), true, 0);
        assert_eq!(v, StaleLeaseRecovery::Live);
    }

    /// …and a live *pid* pins it too, even when the worktree probe said stale.
    #[test]
    fn live_owner_pid_pins_lease_as_live_despite_stale_worktree_verdict() {
        let v = classify_stale_lease_recovery(LeaseState::Stale, Some(false), true, 0);
        assert_eq!(v, StaleLeaseRecovery::Live);
    }

    /// (c) A stale lease whose worktree holds uncommitted work refuses, and
    /// carries the count so the caller can name what is at risk.
    #[test]
    fn stale_lease_with_dirty_worktree_refuses_with_the_entry_count() {
        let v = classify_stale_lease_recovery(LeaseState::Stale, Some(true), true, 3);
        assert_eq!(v, StaleLeaseRecovery::StaleDirty { dirty_entries: 3 });
    }

    /// Absence of a pid signal is not evidence of death — refuse rather than guess.
    #[test]
    fn lease_without_pid_signal_is_undetermined_not_reclaimable() {
        let v = classify_stale_lease_recovery(LeaseState::Dormant, None, true, 0);
        assert_eq!(v, StaleLeaseRecovery::UnknownLiveness);
    }

    // trace:BUG-1704 | ai:codex
    #[test]
    fn descendant_age_summary_terminates_on_a_parent_cycle() {
        let tree = ProcTree::from_nodes(vec![
            ProcNode {
                pid: 1,
                ppid: Some(2),
                age_secs: Some(20),
            },
            ProcNode {
                pid: 2,
                ppid: Some(1),
                age_secs: Some(10),
            },
        ]);
        assert_eq!(
            tree.descendant_age_summary(1),
            Some(DescendantAges {
                ages: vec![10],
                unsampled: 0,
            })
        );
    }

    #[test]
    fn descendant_age_summary_traverses_through_a_node_with_unknown_age() {
        let tree = ProcTree::from_nodes(vec![
            ProcNode {
                pid: 1,
                ppid: None,
                age_secs: Some(300),
            },
            ProcNode {
                pid: 2,
                ppid: Some(1),
                age_secs: None,
            },
            ProcNode {
                pid: 3,
                ppid: Some(2),
                age_secs: Some(120),
            },
        ]);
        // The intermediate is itself a descendant, so it is reported unsampled
        // as well as traversed. trace:BUG-1727 | ai:claude
        assert_eq!(
            tree.descendant_age_summary(1),
            Some(DescendantAges {
                ages: vec![120],
                unsampled: 1,
            })
        );
    }

    /// BUG-1727 AC1 reverses BUG-1704's behaviour here. This descendant used to be
    /// dropped, which let a seat with a live-but-unsampleable child read Idle; the
    /// missing-root case already failed toward Busy. Both are "the probe could not
    /// see", so both now resolve the same way: the caller is told it exists.
    // trace:BUG-1727 | ai:claude
    #[test]
    fn descendant_age_summary_reports_an_unsampled_descendant_instead_of_dropping_it() {
        let tree = ProcTree::from_nodes(vec![
            ProcNode {
                pid: 1,
                ppid: None,
                age_secs: Some(300),
            },
            ProcNode {
                pid: 2,
                ppid: Some(1),
                age_secs: None,
            },
        ]);
        assert_eq!(
            tree.descendant_age_summary(1),
            Some(DescendantAges {
                ages: vec![],
                unsampled: 1,
            })
        );
    }

    #[test]
    fn descendant_age_summary_still_returns_none_for_an_absent_root() {
        let tree = ProcTree::from_nodes(vec![ProcNode {
            pid: 2,
            ppid: Some(1),
            age_secs: Some(120),
        }]);
        assert_eq!(tree.descendant_age_summary(1), None);
    }

    #[test]
    fn descendant_age_summary_traverses_two_stacked_unknown_age_intermediates() {
        let tree = ProcTree::from_nodes(vec![
            ProcNode {
                pid: 1,
                ppid: None,
                age_secs: Some(300),
            },
            ProcNode {
                pid: 2,
                ppid: Some(1),
                age_secs: None,
            },
            ProcNode {
                pid: 3,
                ppid: Some(2),
                age_secs: None,
            },
            ProcNode {
                pid: 4,
                ppid: Some(3),
                age_secs: Some(120),
            },
        ]);
        assert_eq!(
            tree.descendant_age_summary(1),
            Some(DescendantAges {
                ages: vec![120],
                unsampled: 2,
            })
        );
    }

    #[test]
    fn descendant_age_summary_finds_an_unknown_age_root() {
        let tree = ProcTree::from_nodes(vec![
            ProcNode {
                pid: 1,
                ppid: None,
                age_secs: None,
            },
            ProcNode {
                pid: 2,
                ppid: Some(1),
                age_secs: Some(120),
            },
        ]);
        // The root's own missing age is not a descendant signal: the root is excluded,
        // and its liveness is established by the pid probe, not by its age.
        assert_eq!(
            tree.descendant_age_summary(1),
            Some(DescendantAges {
                ages: vec![120],
                unsampled: 0,
            })
        );
    }

    #[test]
    fn descendant_age_summary_terminates_with_an_unknown_age_node_in_a_cycle() {
        let tree = ProcTree::from_nodes(vec![
            ProcNode {
                pid: 1,
                ppid: None,
                age_secs: Some(300),
            },
            ProcNode {
                pid: 2,
                ppid: Some(3),
                age_secs: None,
            },
            ProcNode {
                pid: 3,
                ppid: Some(2),
                age_secs: Some(120),
            },
        ]);
        // Neither node reaches the root, so neither is a descendant. An unknown age
        // only counts once the walk has proved the node hangs off the root.
        assert_eq!(
            tree.descendant_age_summary(1),
            Some(DescendantAges {
                ages: vec![],
                unsampled: 0,
            })
        );
    }

    #[test]
    fn descendant_age_summary_counts_an_unsampled_leaf_and_keeps_a_known_sibling() {
        let tree = ProcTree::from_nodes(vec![
            ProcNode {
                pid: 1,
                ppid: None,
                age_secs: Some(300),
            },
            ProcNode {
                pid: 2,
                ppid: Some(1),
                age_secs: None,
            },
            ProcNode {
                pid: 3,
                ppid: Some(1),
                age_secs: Some(120),
            },
        ]);
        let summary = tree.descendant_age_summary(1).unwrap();
        assert_eq!(summary.ages, vec![120]);
        assert_eq!(summary.unsampled, 1);
    }
}

#[cfg(test)]
mod bug_2425_tests {
    use super::*;

    /// A lease whose pids were recorded in a namespace this observer is not in.
    fn foreign_lease(
        ns: u64,
        worktree: &Path,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> SessionLeaseLite {
        let mut lease: SessionLeaseLite = toml::from_str(&format!(
            "scope = 'BUG-2425'\nstarted_at = '2026-01-01T00:00:00Z'\nactive_pid = 4294967294\nactive_pid_start_time = 'linux-starttime:1'\npid_namespace = {}\n", ns ^ 1
        )).unwrap();
        lease.worktree_path = worktree.to_path_buf();
        lease.started_at = started_at;
        lease
    }

    fn spec() -> SpecLivenessInput {
        SpecLivenessInput {
            disp: "BUG-2425".into(),
            agreed_id: Some("BUG-2425".into()),
            spec_id: None,
            in_progress: true,
            orphan_excluded: false,
        }
    }

    // trace:BUG-2425 | ai:codex
    #[test]
    fn foreign_namespace_keeps_core_spec_verdict_unknown() {
        let Some(ns) = crate::pid_observer::current_pid_namespace() else {
            return; // no PID namespaces on this platform
        };
        let tmp = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let lease = foreign_lease(ns, tmp.path(), now);
        assert_eq!(lease_state_for(&lease, &[], now), LeaseState::Unknown);
        assert_eq!(
            spec_verdicts(&[spec()], &[lease], &[], now)["BUG-2425"],
            SpecLiveness::Unknown
        );
        let observer = crate::pid_observer::PidObserver::current();
        assert!(observer.can_observe(Some(ns)));
        assert!(!observer.can_observe(Some(ns ^ 1)));
    }

    // Only the pid probe is skipped: the 24h age backstop and a missing
    // worktree still settle a foreign-namespace lease.
    // trace:BUG-2425 | ai:claude
    #[test]
    fn foreign_namespace_lease_still_ages_out() {
        let Some(ns) = crate::pid_observer::current_pid_namespace() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::hours(FOREIGN_LEASE_BACKSTOP_HOURS + 1);
        assert_eq!(
            lease_state_for(&foreign_lease(ns, tmp.path(), old), &[], now),
            LeaseState::Stale
        );
        let gone = tmp.path().join("gone");
        assert_eq!(
            lease_state_for(&foreign_lease(ns, &gone, now), &[], now),
            LeaseState::Stale
        );
        // A fresh heartbeat keeps an old foreign lease Unknown, and the lease
        // file mtime read_session_leases records is that heartbeat.
        let mut beating = foreign_lease(ns, tmp.path(), now - chrono::Duration::hours(48));
        assert_eq!(lease_state_for(&beating, &[], now), LeaseState::Stale);
        beating.file_mtime = Some(now);
        assert_eq!(lease_state_for(&beating, &[], now), LeaseState::Unknown);
        let dir = leases_dir(tmp.path());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("beating.toml"), toml::to_string(&beating).unwrap()).unwrap();
        let read = read_session_leases(tmp.path());
        assert_eq!(read.len(), 1);
        assert!(read[0].heartbeat() > read[0].started_at);
        assert_eq!(
            lease_state_for(&read[0], &[], chrono::Utc::now()),
            LeaseState::Unknown
        );
        assert!(foreign_lease_backstop_expired(old, now));
        assert!(!foreign_lease_backstop_expired(now, now));
        assert_eq!(
            classify_foreign_lease_state(true, false, false, 1),
            LeaseState::Unknown
        );
        assert_eq!(
            classify_foreign_lease_state(false, true, true, 30),
            LeaseState::Live
        );
    }
}
