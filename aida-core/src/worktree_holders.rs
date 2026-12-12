//! Live-process guard for worktree removal.
//!
//! Before any command deletes a worktree directory (`git worktree remove`, or
//! a teardown that ends in one), it asks [`check_worktree_removal`] whether a
//! live process is still using the tree. On 2026-10-10 a stale-session sweep
//! salvage-committed and then removed worktrees in which implementers were
//! running cargo, which killed their builds mid-flight. The salvage commit was
//! harmless; the deletion was not.
//!
//! ## What counts as "using" a worktree (Linux)
//!
//! For every readable `/proc/<pid>`, a process holds the worktree when any of
//! these resolve to a path at or under the canonical worktree path:
//!
//! - `cwd`: its working directory (a shell, an agent, `cargo build`),
//! - `root`: its root directory (a chroot inside the tree),
//! - `exe`: its executable (a test binary built into the tree's `target/`),
//! - any `fd/*` link: an open file (a cargo lock, an editor buffer),
//! - any `map_files/*` link: a file mapped into memory (a shared library or
//!   an mmapped database), which holds the tree even with no open fd.
//!
//! Entries the caller cannot read, such as other users' processes or ones that
//! exit mid-scan, are skipped. The scan is bounded: at most
//! [`MAX_FDS_PER_PROCESS`] fd links and [`MAX_MAPPINGS_PER_PROCESS`] mapping
//! links are read per process. `map_files` needs ptrace-read access to the
//! process (the same user, unless Yama or a container policy restricts it);
//! where it is unreadable, mappings are not checked for that process.
//!
//! ## Who is NOT counted (the self-exclusion rule)
//!
//! A session is legitimately ended from inside its own worktree: the operator's
//! shell, or the agent that owns the session, runs `aida session end` with its
//! cwd in the tree. Counting those processes would make ending your own
//! session impossible. So the scan excludes:
//!
//! 1. the current process and every ancestor (the `aida` invocation, the
//!    shell that ran it, the agent that ran the shell, and so on up to init);
//! 2. descendants of `T`, the *highest* ancestor in the unbroken run (starting
//!    at this process) whose cwd is inside the worktree, but ONLY those whose
//!    session id (`/proc/<pid>/stat` field 6) is the session of some process
//!    on the chain from the caller up to `T`. That covers the caller's own
//!    shell and its background jobs (the shell's session), and the agent that
//!    ran the shell together with its helpers (MCP servers, language servers),
//!    which the agent forked into its own session.
//!
//! The session bound keeps a terminal multiplexer or editor that was started
//! in the worktree from exempting everything under it. A tmux server calls
//! `setsid`, and so does every pane it opens; VS Code's integrated terminals
//! each get their own session too. A codex or `cargo build` running in a
//! SIBLING pane or terminal is therefore in a different session from both the
//! caller and `T`, so it still counts as a holder. Claude Code's Bash tool
//! also runs every command under `setsid`: the tool shell leads its own
//! session, while the agent stays in the session it was started in, and a
//! daemonized agent sits under a pty host that has a session of its own. That
//! is why every session on the chain is exempt, not just the caller's and
//! `T`'s. Without that, the agent's own MCP servers would block it from
//! ending its own session. A sibling pane is never on the caller's chain, so
//! its session stays counted. A background command the agent started from a
//! separate tool call has its own session, so it DOES block; stop it first,
//! or pass the override flag.
//!
//! The run must be unbroken: an orchestrator whose cwd is the main checkout
//! does not pass the exemption to the implementers it spawned into other
//! worktrees. That cross-worktree case is exactly what this guard exists to
//! refuse.
//!
//! The session's own *recorded* owner pid gets no special treatment. If that
//! process is dead it is not in `/proc` and cannot block. If it is alive and
//! outside the caller's own chain, it is a live implementer, and the guard
//! refuses, as intended.
//!
//! ## When the scan cannot be trusted
//!
//! A single unreadable entry (another user's process, or one that exited
//! mid-scan) is skipped. It cannot be attributed, and refusing on it would
//! block every removal on a busy machine. The scan as a WHOLE is
//! "unverified" when `/proc` itself cannot be listed, when the caller
//! cannot see its own pid there (a `/proc` belonging to another pid
//! namespace, or a restricted mount), or when the caller runs in a pid
//! namespace other than the host's. The last is read from the inode of
//! `/proc/<self>/ns/pid`: the kernel reserves a fixed inode for the initial
//! namespace, and that is the one signal that still holds when the namespace
//! mounts its own `/proc` (there it looks complete and `NSpid` shows a single
//! level). In a separate pid namespace the processes inside it are still
//! scanned, and any holder found there is reported as a holder, so every
//! check refuses on it. Only a scan that finds no holder is unverified there,
//! since a holder outside the namespace would be hidden.
//! Setting `AIDA_TRUST_PID_NAMESPACE=1` waives the namespace check
//! for a container that owns its worktrees (nothing outside it can be using
//! them); the other two unverified cases still apply. A `hidepid` mount that
//! still shows the caller's own pid is NOT detected; other users' processes
//! are then skipped like any unreadable entry. [`check_worktree_removal`],
//! which every bulk or automatic path uses, treats an unverified scan as a
//! refusal, so those paths keep the tree. [`check_worktree_removal_interactive`],
//! used when an operator ends one session by name, warns and proceeds when
//! the scan is unverified and found no holder; a visible holder refuses.
//!
//! ## Other platforms
//!
//! Without `/proc` the scan cannot run. Both checks then allow the removal
//! and print a one-line warning that the check was skipped.
//!
// trace:BUG-1947 | ai:claude
// trace:BUG-2476 | ai:codex

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// Upper bound on fd links read per process. This keeps a process with a huge
/// descriptor table (a database, a browser) from dominating the scan.
// trace:BUG-1947 | ai:claude
pub const MAX_FDS_PER_PROCESS: usize = 4096;

/// Upper bound on `map_files` links read per process, for the same reason as
/// [`MAX_FDS_PER_PROCESS`].
// trace:BUG-1986 | ai:claude
pub const MAX_MAPPINGS_PER_PROCESS: usize = 8192;

/// Upper bound on parent-chain hops. It protects against a corrupt or cyclic
/// ppid map.
const MAX_ANCESTRY_DEPTH: usize = 128;

/// How a process holds the worktree.
// trace:BUG-1947 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldKind {
    /// Its working directory is inside the worktree.
    Cwd,
    /// Its root directory is inside the worktree.
    Root,
    /// Its executable lives inside the worktree.
    Executable,
    /// It has this file under the worktree open.
    OpenFile(PathBuf),
    /// It has this file under the worktree mapped into memory.
    // trace:BUG-1986 | ai:claude
    MappedFile(PathBuf),
}

impl HoldKind {
    fn describe(&self) -> String {
        match self {
            HoldKind::Cwd => "working directory is inside the worktree".to_string(),
            HoldKind::Root => "root directory is inside the worktree".to_string(),
            HoldKind::Executable => "running a program from inside the worktree".to_string(),
            HoldKind::OpenFile(p) => format!("has {} open", p.display()),
            HoldKind::MappedFile(p) => format!("has {} mapped into memory", p.display()),
        }
    }
}

/// One live process that is using a worktree.
// trace:BUG-1947 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeHolder {
    pub pid: u32,
    /// Command line, falling back to the short process name. Truncated for display.
    pub command: String,
    pub hold: HoldKind,
}

/// Removal refused because live processes are using the worktree. `Display`
/// names every pid and command. The caller appends the override flag for its
/// own command.
// trace:BUG-1947 | ai:claude
#[derive(Debug, Clone)]
pub struct WorktreeInUse {
    pub worktree: PathBuf,
    pub holders: Vec<WorktreeHolder>,
    /// Set when the scan itself could not be trusted, so `holders` is empty
    /// and the tree is NOT known to be free. The text says why. Bulk and
    /// automatic paths keep the tree in that case.
    pub unverified: Option<String>,
    /// True when the scan was unverified because this process runs in a
    /// separate pid namespace, the one case [`TRUST_PID_NAMESPACE_ENV`]
    /// waives. Callers print the opt-out hint only then.
    // trace:BUG-1947 | ai:claude
    pub pid_namespace: bool,
}

/// Why a live-process scan could not be trusted. `pid_namespace` marks the
/// separate-pid-namespace case, the only one [`TRUST_PID_NAMESPACE_ENV`]
/// waives; `Display` adds the opt-out hint only for that case.
// trace:BUG-1947 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanUnverified {
    pub reason: String,
    pub pid_namespace: bool,
}

impl ScanUnverified {
    fn other(reason: String) -> Self {
        Self {
            reason,
            pid_namespace: false,
        }
    }
}

impl fmt::Display for ScanUnverified {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)?;
        if self.pid_namespace {
            f.write_str(&trust_pid_namespace_hint())?;
        }
        Ok(())
    }
}

/// The opt-out hint appended to a pid-namespace refusal, starting with `; `.
// trace:BUG-1947 | ai:claude
pub fn trust_pid_namespace_hint() -> String {
    format!(
        "; if nothing outside this pid namespace uses these worktrees, set \
         {TRUST_PID_NAMESPACE_ENV}=1 to trust the scan"
    )
}

impl fmt::Display for WorktreeInUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(why) = &self.unverified {
            write!(
                f,
                "could not check worktree {} for live processes: {why}",
                self.worktree.display()
            )?;
            if self.pid_namespace {
                f.write_str(&trust_pid_namespace_hint())?;
            }
            return Ok(());
        }
        let n = self.holders.len();
        write!(
            f,
            "worktree {} is in use by {} live process{}:",
            self.worktree.display(),
            n,
            if n == 1 { "" } else { "es" }
        )?;
        for h in &self.holders {
            write!(
                f,
                "\n  pid {} ({}): {}",
                h.pid,
                h.command,
                h.hold.describe()
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for WorktreeInUse {}

impl WorktreeInUse {
    /// Short single-line form for table rows and skip reasons, e.g.
    /// `in use by live process(es): pid 123 (sleep 600), pid 456 (cargo build)`.
    pub fn summary(&self) -> String {
        if let Some(why) = &self.unverified {
            return format!("not verified free of live processes ({why})");
        }
        let pids: Vec<String> = self
            .holders
            .iter()
            .map(|h| format!("pid {} ({})", h.pid, h.command))
            .collect();
        format!("in use by live process(es): {}", pids.join(", "))
    }

    /// Full refusal text: the holder list plus how to override it with `flag`.
    pub fn refusal(&self, flag: &str) -> String {
        if self.unverified.is_some() {
            return format!(
                "{self}\n\nThe worktree was kept because a live process may still be \
                 using it. Pass {flag} to remove it anyway."
            );
        }
        format!(
            "{self}\n\nRemoving it now would break the work in progress. Stop those \
             processes first, or pass {flag} to remove the worktree anyway."
        )
    }
}

/// Fail with [`WorktreeInUse`] when a live process, other than the caller's
/// own process chain, is using `worktree`, OR when the scan could not be
/// trusted (see the module docs). Every bulk or automatic removal path uses
/// this strict form. An empty or missing path never blocks: nothing is on
/// disk to protect.
// trace:BUG-1947 | ai:claude
pub fn check_worktree_removal(worktree: &Path) -> Result<(), WorktreeInUse> {
    #[cfg(not(target_os = "linux"))]
    {
        warn_unsupported_platform(worktree);
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        check_removal_in(Path::new("/proc"), worktree, std::process::id())
    }
}

/// Check cache removal without exempting the caller or its process chain.
// trace:BUG-2684 | ai:codex
/// A process it skipped, or whose open files it read only in part, is "holder unknown".
pub fn check_cache_removal(path: &Path) -> Result<(), WorktreeInUse> {
    check_cache_unheld_in(Path::new("/proc"), path, std::process::id())
}

/// [`check_cache_removal`] over an explicit proc root and caller pid: any
/// process [`check_cache_removal_in`] skipped is "holder unknown" too.
// trace:TASK-3793 | ai:claude
pub fn check_cache_unheld_in(proc: &Path, path: &Path, self_pid: u32) -> Result<(), WorktreeInUse> {
    match check_cache_removal_in(proc, path, self_pid)? {
        skipped if skipped.is_empty() => Ok(()),
        skipped => Err(WorktreeInUse {
            worktree: path.to_path_buf(),
            holders: Vec::new(),
            unverified: Some(uninspectable_reason(&skipped)),
            pid_namespace: false,
        }),
    }
}

/// The cache-removal scan. `Ok` does NOT mean unheld: it lists this user's
/// uninspectable processes as `(pid, escaped comm)`, and any of them may hold it.
// trace:BUG-2684 | ai:claude
// trace:TASK-3793 | ai:claude
pub fn check_cache_removal_in(
    proc_root: &Path,
    path: &Path,
    self_pid: u32,
) -> Result<Vec<(u32, String)>, WorktreeInUse> {
    let mut skipped = Vec::new();
    check_removal_in_impl(proc_root, path, self_pid, false, &mut skipped)?;
    Ok(skipped)
}

/// Why a cache is kept when [`check_cache_removal_in`] skipped processes.
// trace:TASK-3793 | ai:claude
pub fn uninspectable_reason(skipped: &[(u32, String)]) -> String {
    let name = |(pid, comm): &(u32, String)| format!("pid {pid} ({comm})");
    let named: Vec<_> = skipped.iter().map(name).collect();
    format!("holder uninspectable: {}; retained", named.join(", "))
}

/// [`check_worktree_removal`] over an explicit proc root and caller pid, so
/// tests can drive the strict verdict with a fake `/proc` tree.
// trace:BUG-1986 | ai:claude
pub fn check_removal_in(
    proc_root: &Path,
    worktree: &Path,
    self_pid: u32,
) -> Result<(), WorktreeInUse> {
    check_removal_in_impl(proc_root, worktree, self_pid, true, &mut Vec::new())
}

fn check_removal_in_impl(
    proc_root: &Path,
    worktree: &Path,
    self_pid: u32,
    exempt_caller: bool,
    skipped: &mut Vec<(u32, String)>,
) -> Result<(), WorktreeInUse> {
    match scan_holders(proc_root, worktree, self_pid, exempt_caller, skipped) {
        Ok(holders) if holders.is_empty() => Ok(()),
        Ok(holders) => Err(WorktreeInUse {
            worktree: worktree.to_path_buf(),
            holders,
            unverified: None,
            pid_namespace: false,
        }),
        Err(why) => Err(WorktreeInUse {
            worktree: worktree.to_path_buf(),
            holders: Vec::new(),
            unverified: Some(why.reason),
            pid_namespace: why.pid_namespace,
        }),
    }
}

/// Like [`check_worktree_removal`], for an operator ending ONE session by
/// name: an unverified scan that found no holder prints a warning and allows
/// the removal instead of refusing. Any visible holder still refuses, in a
/// separate pid namespace too.
// trace:BUG-1986 | ai:claude
// trace:BUG-1947 | ai:claude
pub fn check_worktree_removal_interactive(worktree: &Path) -> Result<(), WorktreeInUse> {
    interactive_verdict(check_worktree_removal(worktree))
}

/// [`check_worktree_removal_interactive`] over an explicit proc root and
/// caller pid, for tests with a fake `/proc` tree.
// trace:BUG-1986 | ai:claude
pub fn check_removal_interactive_in(
    proc_root: &Path,
    worktree: &Path,
    self_pid: u32,
) -> Result<(), WorktreeInUse> {
    interactive_verdict(check_removal_in(proc_root, worktree, self_pid))
}

/// Downgrade an unverified scan that found no holder to a warning. A
/// verdict with holders is never downgraded.
// trace:BUG-1986 | ai:claude
fn interactive_verdict(verdict: Result<(), WorktreeInUse>) -> Result<(), WorktreeInUse> {
    downgrade_unverified(verdict).map(|warning| {
        if let Some(warning) = warning {
            eprintln!("{warning}");
        }
    })
}

/// The interactive verdict without printing: `Ok(Some(warning))` when an
/// unverified scan that found no holder is downgraded, so a caller that
/// checks the same tree several times can print the warning once.
// trace:BUG-1988 | ai:claude
pub fn downgrade_unverified(
    verdict: Result<(), WorktreeInUse>,
) -> Result<Option<String>, WorktreeInUse> {
    match verdict {
        Ok(()) => Ok(None),
        Err(e) if e.unverified.is_some() && e.holders.is_empty() => Ok(Some(format!(
            "warning: {e}; removing it without that check"
        ))),
        Err(e) => Err(e),
    }
}

#[cfg(not(target_os = "linux"))]
fn warn_unsupported_platform(worktree: &Path) {
    if !worktree.as_os_str().is_empty() && worktree.exists() {
        eprintln!(
            "warning: cannot check for live processes in {} on this platform; removing without that check",
            worktree.display()
        );
    }
}

/// Live processes using `worktree`, excluding the caller's own chain (see the
/// module docs). `Err` carries the reason the scan could not be trusted.
/// Always `Ok(empty)` off Linux, and for an empty or missing path.
// trace:BUG-1947 | ai:claude
pub fn live_worktree_holders(worktree: &Path) -> Result<Vec<WorktreeHolder>, ScanUnverified> {
    #[cfg(target_os = "linux")]
    {
        scan_holders_in(Path::new("/proc"), worktree, std::process::id())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = worktree;
        Ok(Vec::new())
    }
}

/// The scan behind [`live_worktree_holders`], parameterised over the proc root
/// and the caller's pid so tests can drive it with a fake `/proc` tree.
/// `Err` means the scan as a whole is unverified: `proc_root` cannot be
/// listed, `self_pid` is not visible in it, or the caller runs in a separate
/// pid namespace and no holder was visible (a visible holder is `Ok`).
// trace:BUG-1947 | ai:claude
pub fn scan_holders_in(
    proc_root: &Path,
    worktree: &Path,
    self_pid: u32,
) -> Result<Vec<WorktreeHolder>, ScanUnverified> {
    scan_holders(proc_root, worktree, self_pid, true, &mut Vec::new())
}

fn scan_holders(
    proc_root: &Path,
    worktree: &Path,
    self_pid: u32,
    exempt_caller: bool,
    skipped: &mut Vec<(u32, String)>,
) -> Result<Vec<WorktreeHolder>, ScanUnverified> {
    // An empty base would match every path under `starts_with`.
    if worktree.as_os_str().is_empty() {
        return Ok(Vec::new());
    }
    let Ok(canon) = worktree.canonicalize() else {
        return Ok(Vec::new()); // Missing worktree: nothing to protect.
    };
    let inside = |p: &Path| p.starts_with(&canon);

    let entries = std::fs::read_dir(proc_root).map_err(|e| {
        ScanUnverified::other(format!("{} is not readable ({e})", proc_root.display()))
    })?;
    // Sorted so refusal messages list pids deterministically.
    let pids: BTreeSet<u32> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .collect();
    // If this process cannot see itself, it is looking at a different pid
    // namespace (or a restricted mount) and other processes may be hidden.
    if !pids.contains(&self_pid) {
        return Err(ScanUnverified::other(format!(
            "this process (pid {self_pid}) is not visible in {}, so other processes may be hidden",
            proc_root.display()
        )));
    }

    // The operator can vouch that nothing outside this pid namespace uses
    // the worktrees (a dev container that owns its checkout), which would
    // otherwise leave every automatic cleanup refusing. trace:BUG-1947 | ai:claude
    //
    // In a separate pid namespace the processes inside it are still visible,
    // so the scan still runs: a holder it can see is a definite refusal. Only
    // a scan that finds nothing is unverified, because a holder outside the
    // namespace would be hidden. trace:BUG-1986 | ai:claude
    let namespace_unverified = if trust_pid_namespace() {
        None
    } else {
        separate_pid_namespace(proc_root, self_pid)
    };

    // The ppid/session maps cover every visible process, so subtree
    // membership can be decided without a second pass over /proc.
    let mut ppid: BTreeMap<u32, u32> = BTreeMap::new();
    let mut sid: BTreeMap<u32, u32> = BTreeMap::new();
    for &pid in &pids {
        if let Some((pp, s)) = read_ppid_sid(proc_root, pid) {
            ppid.insert(pid, pp);
            sid.insert(pid, s);
        }
    }

    // Rule 1: self and ancestors.
    let chain = ancestry(&ppid, self_pid);
    let excluded: BTreeSet<u32> = chain.iter().copied().collect();

    // Rule 2: T is the highest ancestor in the unbroken in-worktree run from
    // self. Only T's descendants in a session that some process on the chain
    // from self up to T belongs to are exempt (see the module docs).
    let mut subtree_root: Option<u32> = None;
    let mut run_len = 0usize;
    for &pid in &chain {
        match read_link(proc_root, pid, "cwd") {
            Some(cwd) if inside(&cwd) => {
                subtree_root = Some(pid);
                run_len += 1;
            }
            _ => break,
        }
    }
    // Self is always in its own session's set, even when its cwd is outside
    // (then there is no T and nothing below is exempt anyway).
    let exempt_sessions: BTreeSet<u32> = chain[..run_len.max(1)]
        .iter()
        .filter_map(|p| sid.get(p).copied())
        .collect();

    let mut holders = Vec::new();
    let mut incomplete = None;
    let mut skip = |pid| {
        let comm = comm_of(proc_root, pid);
        skipped.push((pid, comm.unwrap_or_else(|| "comm unreadable".into())));
    };
    for &pid in &pids {
        if exempt_caller && excluded.contains(&pid) {
            continue;
        }
        if let Some(root) = subtree_root {
            let same_session = sid.get(&pid).is_some_and(|s| exempt_sessions.contains(s));
            if exempt_caller && same_session && ancestry(&ppid, pid).contains(&root) {
                continue;
            }
        }
        // Non-dumpable or more capable (sshd, ssh-agent): the caller judges it.
        // trace:TASK-3793 | ai:claude
        if !exempt_caller && uninspectable_own(proc_root, pid) {
            skip(pid);
            continue;
        }
        // Cache removal does not exempt the caller, and a process whose open
        // files were checked only in part is a possible holder. One of ours
        // whose open files cannot be listed at all is for the caller to judge.
        // trace:BUG-2684 TASK-3793 | ai:claude
        match holds(proc_root, pid, &inside, !exempt_caller) {
            Ok(Some(hold)) => holders.push(WorktreeHolder {
                pid,
                command: command_of(proc_root, pid),
                hold,
            }),
            Ok(None) => {}
            Err(Doubt::Unlisted) => skip(pid),
            Err(Doubt::Unknown(reason)) => {
                incomplete.get_or_insert(reason);
            }
        }
    }
    if let Some(reason) = incomplete.filter(|_| holders.is_empty()) {
        return Err(ScanUnverified::other(reason));
    }
    // trace:BUG-1986 | ai:claude
    match namespace_unverified {
        Some(reason) if holders.is_empty() => Err(ScanUnverified {
            reason,
            pid_namespace: true,
        }),
        _ => Ok(holders),
    }
}

use crate::process_probe::{parse_pid_ns_link, INITIAL_PID_NAMESPACE_INODE};

/// `Some(reason)` when this process runs in a pid namespace other than the
/// host's. Processes outside the namespace (a host-side build in a
/// bind-mounted worktree) are then invisible, even though `/proc` looks
/// complete: a namespace that mounts its own `/proc` sees itself as pid 1's
/// world, and `NSpid` in its status file shows only one level. The namespace
/// link's inode is the one signal that holds there. A missing or unparsable
/// link (a kernel without pid namespaces, or a test's fake `/proc`) gives no
/// signal, so the scan proceeds.
// trace:BUG-1947 | ai:claude
pub(crate) fn separate_pid_namespace(proc_root: &Path, self_pid: u32) -> Option<String> {
    let link =
        std::fs::read_link(proc_root.join(self_pid.to_string()).join("ns").join("pid")).ok()?;
    let inode = parse_pid_ns_link(link.to_str()?)?;
    (inode != INITIAL_PID_NAMESPACE_INODE).then(|| {
        "this process runs in a separate pid namespace (a container?), so processes \
         outside it are hidden"
            .to_string()
    })
}

/// Environment opt-out for the separate-pid-namespace refusal. Set to `1`
/// (or `true`/`yes`) when no process outside this pid namespace can be using
/// the worktrees, e.g. a dev container or CI job that owns its checkout.
/// Without it, a scan from inside a container is unverified and every
/// automatic cleanup (pool reuse, gc, reap, doctor heals, stale-lease
/// release) keeps the tree. It does NOT trust a `/proc` in which this
/// process cannot see itself.
// trace:BUG-1947 | ai:claude
pub const TRUST_PID_NAMESPACE_ENV: &str = "AIDA_TRUST_PID_NAMESPACE";

/// True when [`TRUST_PID_NAMESPACE_ENV`] opts out of the pid-namespace check.
// trace:BUG-1947 | ai:claude
pub fn trust_pid_namespace() -> bool {
    std::env::var(TRUST_PID_NAMESPACE_ENV)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// `pid` followed by its ancestors, nearest first, bounded in depth.
fn ancestry(ppid: &BTreeMap<u32, u32>, pid: u32) -> Vec<u32> {
    let mut out = vec![pid];
    let mut cur = pid;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        match ppid.get(&cur) {
            Some(&p) if p != 0 && p != cur && !out.contains(&p) => {
                out.push(p);
                cur = p;
            }
            _ => break,
        }
    }
    out
}

/// Why the strict scan cannot say whether a process holds the tree: holder
/// unknown for a reason, or [`unlisted_own`] with cwd, root and exe outside it.
// trace:TASK-3793 | ai:claude
enum Doubt {
    Unlisted,
    Unknown(String),
}

impl From<String> for Doubt {
    fn from(reason: String) -> Self {
        Doubt::Unknown(reason)
    }
}

/// The first way `pid` holds the worktree, checked from cheapest to costliest.
/// `Err` (strict mode only) means some of this process's links could not be
/// read, so it may hold the tree. The fd step comes after cwd, root and exe:
/// [`Doubt::Unlisted`] relies on it.
fn holds(
    proc_root: &Path,
    pid: u32,
    inside: &dyn Fn(&Path) -> bool,
    strict: bool,
) -> Result<Option<HoldKind>, Doubt> {
    let dir = proc_root.join(pid.to_string());
    let link = |name: &str| -> Result<Option<PathBuf>, String> {
        match std::fs::read_link(dir.join(name)) {
            Ok(target) => Ok(Some(target)),
            Err(_) if !strict => Ok(None),
            Err(e) => unreadable(&dir, pid, name, &e).map(|()| None),
        }
    };
    if link("cwd")?.is_some_and(|p| inside(&p)) {
        return Ok(Some(HoldKind::Cwd));
    }
    if link("root")?.is_some_and(|p| inside(&p) && p != Path::new("/")) {
        return Ok(Some(HoldKind::Root));
    }
    if link("exe")?.is_some_and(|p| inside(&p)) {
        return Ok(Some(HoldKind::Executable));
    }
    if strict {
        if let Some(hold) = strict_fd_hold(&dir, pid, inside)? {
            return Ok(Some(hold));
        }
    } else if let Ok(fds) = std::fs::read_dir(dir.join("fd")) {
        // Unreadable: another user's process.
        for fd in fds.flatten().take(MAX_FDS_PER_PROCESS) {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                if inside(&target) {
                    return Ok(Some(HoldKind::OpenFile(target)));
                }
            }
        }
    }
    Ok(mapped_hold(&dir, inside))
}

/// Reading the cwd of `pid` is refused, and it is [`own_and_alive`].
// trace:TASK-3793 | ai:claude
#[cfg(unix)]
fn uninspectable_own(proc_root: &Path, pid: u32) -> bool {
    let dir = proc_root.join(pid.to_string());
    std::fs::read_link(dir.join("cwd")).is_err_and(|e| refused(&e)) && own_and_alive(&dir)
}

/// Opening the `fd` directory failed with `e`, a refusal, while cwd, root and
/// exe can be read, and the process is [`own_and_alive`].
// trace:TASK-3793 | ai:claude
#[cfg(unix)]
fn unlisted_own(dir: &Path, e: &std::io::Error) -> bool {
    let read = |link| std::fs::read_link(dir.join(link)).is_ok();
    refused(e) && ["cwd", "root", "exe"].into_iter().all(read) && own_and_alive(dir)
}

/// The process has not exited, and its readable status shows all four uids
/// (real, effective, saved, filesystem) equal to ours.
// trace:TASK-3793 | ai:claude
#[cfg(unix)]
fn own_and_alive(dir: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    std::fs::read_to_string(dir.join("status")).is_ok_and(|status| all_uids_are(&status, uid))
        && !exited(dir)
}

#[cfg(not(unix))]
fn uninspectable_own(_: &Path, _: u32) -> bool {
    false
}

#[cfg(not(unix))]
fn unlisted_own(_: &Path, _: &std::io::Error) -> bool {
    false
}

/// EACCES only (the ptrace-access refusal); any other error is "holder unknown".
#[cfg(unix)]
fn refused(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::EACCES)
}

#[cfg(unix)]
fn all_uids_are(status: &str, uid: u32) -> bool {
    let ids = status.lines().find_map(|line| line.strip_prefix("Uid:"));
    let ids = ids.unwrap_or("").split_whitespace().map(str::parse);
    ids.collect::<Result<Vec<_>, _>>() == Ok(vec![uid; 4])
}

/// Strict mode's verdict on a `/proc/<pid>` read that failed: `Ok` when the
/// process exited (or the link does not exist, as for a kernel thread's
/// `exe`) or belongs to another user (skipped, as in the worktree scan);
/// otherwise the holder is unknown.
// trace:BUG-2684 | ai:claude
#[cfg(unix)]
fn unreadable(dir: &Path, pid: u32, what: &str, e: &std::io::Error) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if e.kind() == std::io::ErrorKind::PermissionDenied
        && (std::fs::metadata(dir).is_ok_and(|m| m.uid() != uid) || exited(dir))
    {
        return Ok(());
    }
    Err(format!("could not read {what} of pid {pid} ({e})"))
}

/// A zombie or dead task has closed every file, but its `fd` directory
/// refuses listing with EACCES. So does a task that is exiting: it releases
/// its memory (`statm` reads all zeros) just before closing its files. A
/// process that vanished meanwhile has exited too.
#[cfg(unix)]
fn exited(dir: &Path) -> bool {
    let state = match std::fs::read_to_string(dir.join("stat")) {
        Ok(stat) => stat,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    let dead = state.rfind(')').is_some_and(|end| {
        matches!(
            state[end + 1..].split_whitespace().next(),
            Some("Z" | "X" | "x")
        )
    });
    dead || std::fs::read_to_string(dir.join("statm")).is_ok_and(|statm| {
        !statm.trim().is_empty() && statm.split_whitespace().all(|field| field == "0")
    })
}

#[cfg(not(unix))]
fn unreadable(_dir: &Path, pid: u32, what: &str, e: &std::io::Error) -> Result<(), String> {
    Err(format!("could not read {what} of pid {pid} ({e})"))
}

/// The fd pass for automatic cache removal: a list cut short at
/// [`MAX_FDS_PER_PROCESS`], an unreadable entry or link, or an unreadable fd
/// directory of one of this user's processes is "holder unknown", never
/// "unheld"; a refused directory is [`Doubt::Unlisted`] if [`unlisted_own`].
// trace:BUG-2684 TASK-3793 | ai:claude
fn strict_fd_hold(
    dir: &Path,
    pid: u32,
    inside: &dyn Fn(&Path) -> bool,
) -> Result<Option<HoldKind>, Doubt> {
    let fds = match std::fs::read_dir(dir.join("fd")) {
        Ok(fds) => fds,
        Err(e) if unlisted_own(dir, &e) => return Err(Doubt::Unlisted),
        Err(e) => return Ok(unreadable(dir, pid, "the open files", &e).map(|()| None)?),
    };
    for (seen, fd) in fds.enumerate() {
        if seen == MAX_FDS_PER_PROCESS {
            return Err(Doubt::Unknown(format!(
                "pid {pid} has more than {MAX_FDS_PER_PROCESS} open files, so not all were checked"
            )));
        }
        let fd = fd.map_err(|e| format!("could not read the open files of pid {pid} ({e})"))?;
        match std::fs::read_link(fd.path()) {
            Ok(target) if inside(&target) => return Ok(Some(HoldKind::OpenFile(target))),
            Ok(_) => {}
            Err(e) => unreadable(dir, pid, "an open file", &e)?,
        }
    }
    Ok(None)
}

fn mapped_hold(dir: &Path, inside: &dyn Fn(&Path) -> bool) -> Option<HoldKind> {
    // A file mapped into memory (a shared library or an mmapped database
    // under the tree) holds it even after its fd is closed. Each
    // `map_files/<range>` link resolves to the mapped file's path.
    // trace:BUG-1986 | ai:claude
    let maps = std::fs::read_dir(dir.join("map_files")).ok()?;
    for map in maps.flatten().take(MAX_MAPPINGS_PER_PROCESS) {
        if let Ok(target) = std::fs::read_link(map.path()) {
            if inside(&target) {
                return Some(HoldKind::MappedFile(target));
            }
        }
    }
    None
}

fn read_link(proc_root: &Path, pid: u32, name: &str) -> Option<PathBuf> {
    std::fs::read_link(proc_root.join(pid.to_string()).join(name)).ok()
}

/// Parent pid and session id (fields 4 and 6) from `/proc/<pid>/stat`. The
/// comm field can contain spaces and parentheses, so parse after the LAST `)`.
fn read_ppid_sid(proc_root: &Path, pid: u32) -> Option<(u32, u32)> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    // rest = " <state> <ppid> <pgrp> <session> ..."
    let mut f = rest.split_whitespace();
    let ppid = f.nth(1)?.parse().ok()?;
    let session = f.nth(1)?.parse().ok()?;
    Some((ppid, session))
}

/// The process name, which the process itself chooses: every byte but printable
/// ASCII, and the backslash, becomes `\xNN`, so it cannot forge report lines.
// trace:TASK-3793 | ai:claude
fn comm_of(proc_root: &Path, pid: u32) -> Option<String> {
    let raw = std::fs::read(proc_root.join(format!("{pid}/comm"))).ok()?;
    let raw = raw.strip_suffix(b"\n").unwrap_or(&raw);
    let escaped = raw.iter().map(|&b| match b {
        b' '..=b'~' if b != b'\\' => char::from(b).to_string(),
        _ => format!("\\x{b:02x}"),
    });
    Some(escaped.collect::<String>()).filter(|comm| !comm.trim().is_empty())
}

/// Display command: the NUL-separated cmdline joined with spaces, falling back
/// to `comm`, truncated to keep refusal messages readable.
fn command_of(proc_root: &Path, pid: u32) -> String {
    let dir = proc_root.join(pid.to_string());
    let from_cmdline = std::fs::read(dir.join("cmdline")).ok().map(|raw| {
        raw.split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    });
    let cmd = from_cmdline
        .filter(|s| !s.trim().is_empty())
        .or_else(|| comm_of(proc_root, pid))
        .unwrap_or_else(|| "?".to_string());
    const MAX: usize = 120;
    if cmd.chars().count() > MAX {
        format!("{}…", cmd.chars().take(MAX).collect::<String>())
    } else {
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Builds a fake `/proc` tree: one dir per pid with `stat`, `cmdline`,
    /// and optional `cwd`/`exe` symlinks and `fd/` links.
    struct FakeProc {
        root: PathBuf,
    }

    impl FakeProc {
        fn new(base: &Path) -> Self {
            let root = base.join("proc");
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }
        /// A process in session 1 (every test that does not care about
        /// sessions puts everything in one).
        fn add(&self, pid: u32, ppid: u32, cmd: &str, cwd: &Path) -> PathBuf {
            self.add_in(1, pid, ppid, cmd, cwd)
        }
        /// A process in session `sid` (stat field 6).
        fn add_in(&self, sid: u32, pid: u32, ppid: u32, cmd: &str, cwd: &Path) -> PathBuf {
            let dir = self.root.join(pid.to_string());
            std::fs::create_dir_all(dir.join("fd")).unwrap();
            // comm containing ") " exercises the last-paren field parse.
            std::fs::write(
                dir.join("stat"),
                format!("{pid} (we) ird) S {ppid} {sid} {sid} 0"),
            )
            .unwrap();
            std::fs::write(dir.join("cmdline"), cmd.replace(' ', "\0") + "\0").unwrap();
            symlink(cwd, dir.join("cwd")).unwrap();
            dir
        }
    }

    fn fixture() -> (tempfile::TempDir, FakeProc, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let wt = base.join("wt");
        let outside = base.join("main");
        std::fs::create_dir_all(wt.join("target")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let fake = FakeProc::new(&base);
        (tmp, fake, wt, outside)
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn task_3793_only_eacces_with_all_four_uids_ours_is_uninspectable() {
        assert!(all_uids_are("Name:\tx\nUid:\t7\t7\t7\t7\n", 7));
        for status in ["Uid:\t7\t7\t7\t0\n", "Uid:\t7\t7\t7\n", "Name:\tx\n"] {
            assert!(!all_uids_are(status, 7), "{status}");
        }
        let refuses = |errno| refused(&std::io::Error::from_raw_os_error(errno));
        assert!(refuses(libc::EACCES), "EACCES not a refusal");
        assert!(!refuses(libc::EPERM), "EPERM taken for a refusal");
        let (_t, fake, wt, outside) = fixture();
        let dir = fake.add(200, 1, "aida worktree gc", &outside);
        std::fs::write(dir.join("comm"), b"a\nb\\\xff\x1b c\n").unwrap();
        assert_eq!(comm_of(&fake.root, 200).unwrap(), r"a\x0ab\x5c\xff\x1b c");
        // cwd and status both refused: an unknown holder, never skipped.
        use std::os::unix::fs::PermissionsExt;
        let hidden = fake.add(300, 1, "hidden", &outside);
        let mode = |m| std::fs::set_permissions(&hidden, PermissionsExt::from_mode(m)).unwrap();
        mode(0);
        let verdict = check_cache_removal_in(&fake.root, &wt, 200);
        let root = std::fs::read_dir(&hidden).is_ok(); // root reads mode 000
        mode(0o755);
        assert!(root || verdict.unwrap_err().summary().contains("pid 300"));
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn task_3793_process_whose_open_files_cannot_be_listed_is_skipped_only_if_ours_and_outside() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, fake, wt, outside) = fixture();
        fake.add(200, 1, "aida worktree gc", &outside);
        let dir = fake.add(300, 1, "helper", &outside);
        let set = |link: &str, to: &Path| {
            let _ = std::fs::remove_file(dir.join(link));
            symlink(to, dir.join(link)).unwrap();
        };
        let fd = dir.join("fd");
        let mode = |m| std::fs::set_permissions(&fd, PermissionsExt::from_mode(m)).unwrap();
        let uid = unsafe { libc::geteuid() };
        let status = |saved: u32| {
            let text = format!("Uid:\t{uid}\t{uid}\t{saved}\t{uid}\n");
            std::fs::write(dir.join("status"), text).unwrap();
        };
        std::fs::write(dir.join("comm"), "helper\n").unwrap();
        set("fd/3", &outside.join("log"));
        set("root", Path::new("/"));
        set("exe", &outside);
        status(uid);
        mode(0);
        if std::fs::read_dir(&fd).is_ok() {
            return println!("SKIPPED refused fd listing: mode 000 is readable here (root)");
        }
        let scan = || check_cache_removal_in(&fake.root, &wt, 200);
        let skipped = vec![(300, "helper".to_string())];
        assert_eq!(scan().unwrap(), skipped);
        let unheld = check_cache_unheld_in(&fake.root, &wt, 200).expect_err("WRAPPER: freed");
        assert_eq!(unheld.unverified, Some(uninspectable_reason(&skipped)));
        check_removal_in(&fake.root, &wt, 200).expect("the worktree scan changed");
        for (link, back, hold) in [
            ("cwd", &*outside, HoldKind::Cwd),
            ("root", Path::new("/"), HoldKind::Root),
            ("exe", &*outside, HoldKind::Executable),
        ] {
            set(link, &wt.join("target"));
            for verdict in [scan().map(|_| ()), check_removal_in(&fake.root, &wt, 200)] {
                let holders = verdict.expect_err(link).holders;
                assert_eq!((holders[0].pid, &holders[0].hold), (300, &hold), "{link}");
            }
            set(link, back);
        }
        let unknown = |row: &str, what: &str| {
            let why = scan().expect_err(row).unverified.expect(row);
            assert!(why.contains(&format!("{what} of pid 300")), "{row}: {why}");
        };
        status(uid + 1);
        unknown("foreign uid", "the open files");
        std::fs::remove_file(dir.join("status")).unwrap();
        unknown("status unreadable", "the open files");
        status(uid);
        std::fs::remove_file(dir.join("exe")).unwrap();
        unknown("exe not read", "the open files");
        set("exe", &outside);
        mode(0o400); // the directory lists, its links are refused
        unknown("one link refused", "an open file");
        mode(0o700);
        assert_eq!(scan().unwrap(), [], "a readable list is verified");
        std::fs::remove_dir_all(&fd).unwrap();
        std::fs::write(&fd, "not a directory").unwrap();
        unknown("fd is no directory", "the open files");
    }

    fn pids(h: &[WorktreeHolder]) -> Vec<u32> {
        h.iter().map(|h| h.pid).collect()
    }

    // A cache-removal scan cut short by the fd cap is "holder unknown", even
    // when the only holding fd lies past the cap. The worktree scan keeps its
    // legacy capped policy.
    // trace:BUG-2684 | ai:claude
    #[test]
    fn bug_2684_cache_scan_past_the_fd_cap_is_unverified() {
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add(200, 1, "aida worktree gc", &outside);
        let busy = fake.add(300, 1, "server", &outside);
        for fd in 0..MAX_FDS_PER_PROCESS {
            symlink(outside.join("log"), busy.join("fd").join(fd.to_string())).unwrap();
        }
        // A zombie's fd directory refuses listing, but it holds nothing.
        let zombie = fake.add(400, 1, "defunct", &outside);
        std::fs::write(zombie.join("stat"), "400 (defunct) Z 1 1 1 0").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(zombie.join("fd"), mode).unwrap();
        }
        // Exactly at the cap every entry was read: verified, unheld.
        check_cache_removal_in(&fake.root, &wt, 200).unwrap();

        let last = busy.join("fd").join(MAX_FDS_PER_PROCESS.to_string());
        symlink(wt.join("target/cache.bin"), &last).unwrap();
        let err = check_cache_removal_in(&fake.root, &wt, 200).unwrap_err();
        // Whichever entry the listing yields last, the cache is kept.
        assert!(
            err.unverified
                .as_deref()
                .is_some_and(|why| why.contains("more than 4096 open files"))
                || pids(&err.holders) == vec![300],
            "{err}"
        );

        std::fs::remove_file(&last).unwrap();
        symlink(outside.join("log"), &last).unwrap();
        let err = check_cache_removal_in(&fake.root, &wt, 200).unwrap_err();
        assert!(err.holders.is_empty());
        assert!(err.unverified.unwrap().contains("pid 300 has more than"));
        // Legacy worktree policy is unchanged.
        check_removal_in(&fake.root, &wt, 200).unwrap();

        // An fd directory of this user's process that cannot be listed.
        std::fs::remove_dir_all(busy.join("fd")).unwrap();
        std::fs::write(busy.join("fd"), "not a directory").unwrap();
        let err = check_cache_removal_in(&fake.root, &wt, 200).unwrap_err();
        assert!(err
            .unverified
            .unwrap()
            .contains("could not read the open files of pid 300"));
        check_removal_in(&fake.root, &wt, 200).unwrap();
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn unrelated_process_with_cwd_inside_is_a_holder_named_by_command() {
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add(200, 1, "aida session end", &outside);
        fake.add(300, 1, "cargo build", &wt.join("target"));
        let h = scan_holders_in(&fake.root, &wt, 200).unwrap();
        assert_eq!(pids(&h), vec![300]);
        assert_eq!(h[0].command, "cargo build");
        assert_eq!(h[0].hold, HoldKind::Cwd);
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn self_and_ancestors_are_excluded_but_an_orchestrators_other_children_are_not() {
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        // Orchestrator in the main checkout spawned two agents.
        fake.add(50, 1, "orchestrator", &outside);
        fake.add(100, 50, "claude", &wt); // the session's own agent
        fake.add(150, 100, "bash", &wt); // its tool shell
        fake.add(200, 150, "aida session end", &wt); // self
        fake.add(160, 100, "aida mcp", &wt); // the agent's own helper
        fake.add(300, 50, "claude other", &wt); // a different live implementer
        let h = scan_holders_in(&fake.root, &wt, 200).unwrap();
        // 200/150/100/50/1 are self+ancestors; 160 is in the own-session
        // subtree rooted at 100; 300 descends from 50, which sits outside the
        // worktree, so it is NOT exempt.
        assert_eq!(pids(&h), vec![300]);
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn subtree_exemption_needs_an_unbroken_in_worktree_run_from_self() {
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add(100, 1, "shell", &wt); // ancestor in the worktree
        fake.add(200, 100, "aida", &outside); // self is OUTSIDE: run broken
        fake.add(110, 100, "cargo test", &wt); // sibling of self
        let h = scan_holders_in(&fake.root, &wt, 200).unwrap();
        assert_eq!(
            pids(&h),
            vec![110],
            "ancestor excluded, its other child is not"
        );
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn open_files_and_executables_under_the_tree_count_and_prefix_siblings_do_not() {
        let (_t, fake, wt, outside) = fixture();
        let sibling = wt.with_file_name("wt-other");
        std::fs::create_dir_all(&sibling).unwrap();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add(200, 1, "aida", &outside);
        let p = fake.add(301, 1, "editor", &outside);
        symlink(wt.join("target/.cargo-lock"), p.join("fd/7")).unwrap();
        let p = fake.add(302, 1, "testbin", &outside);
        symlink(wt.join("target/debug/testbin"), p.join("exe")).unwrap();
        fake.add(303, 1, "neighbour", &sibling); // `/wt-other` is not under `/wt`
                                                 // A pid dir with no readable links (another user's process) is skipped.
        std::fs::create_dir_all(fake.root.join("304")).unwrap();
        let h = scan_holders_in(&fake.root, &wt, 200).unwrap();
        assert_eq!(pids(&h), vec![301, 302]);
        assert!(matches!(h[0].hold, HoldKind::OpenFile(_)));
        assert_eq!(h[1].hold, HoldKind::Executable);
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn empty_or_missing_worktree_never_blocks() {
        let (_t, fake, wt, _outside) = fixture();
        fake.add(300, 1, "anything", Path::new("/"));
        assert!(scan_holders_in(&fake.root, Path::new(""), 1)
            .unwrap()
            .is_empty());
        assert!(scan_holders_in(&fake.root, &wt.join("gone"), 1)
            .unwrap()
            .is_empty());
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn tmux_started_in_the_worktree_does_not_exempt_a_sibling_pane() {
        // The operator started tmux from the worktree. Pane A runs codex and
        // a build; in pane B the operator runs aida. tmux's server and every
        // pane lead their own sessions, as real tmux does.
        let (_t, fake, wt, _outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add_in(500, 500, 1, "tmux new-session", &wt); // server
        fake.add_in(510, 510, 500, "bash", &wt); // pane A
        fake.add_in(510, 511, 510, "codex", &wt);
        fake.add_in(510, 512, 511, "cargo build", &wt.join("target"));
        fake.add_in(520, 520, 500, "bash", &wt); // pane B
        fake.add_in(520, 521, 520, "aida session reap", &wt); // self
        fake.add_in(520, 522, 520, "cargo check", &wt); // pane B's own job
        let h = scan_holders_in(&fake.root, &wt, 521).unwrap();
        // T is the tmux server (500); nothing else is in its session, and
        // pane A is in a different session from the caller, so pane A's whole
        // tree is held. Pane B's own job shares the caller's session.
        assert_eq!(pids(&h), vec![510, 511, 512]);
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn claude_code_shape_keeps_its_helpers_exempt_but_not_a_detached_build() {
        // An agent started from a terminal in the worktree. Claude Code's
        // Bash tool runs each command under setsid, so the tool shell (and
        // the caller) lead their own session while the agent and its MCP
        // servers stay in the terminal's session.
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add_in(10, 10, 1, "terminal", &outside);
        fake.add_in(20, 20, 10, "bash", &wt); // interactive shell, T
        fake.add_in(20, 100, 20, "claude", &wt);
        fake.add_in(20, 110, 100, "aida mcp-serve", &wt); // agent helper
        fake.add_in(200, 200, 100, "bash -c", &wt); // tool shell
        fake.add_in(200, 201, 200, "aida session end", &wt); // self
        fake.add_in(300, 300, 100, "cargo test", &wt); // separate tool call
        let h = scan_holders_in(&fake.root, &wt, 201).unwrap();
        assert_eq!(pids(&h), vec![300]);
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn daemonized_agent_keeps_its_own_helpers_and_jobs_exempt() {
        // Claude Code in daemon mode: a pty host started in the worktree leads
        // its own session, the agent under it leads ANOTHER, and each tool
        // shell is setsid'd. T is the pty host, so exempting only the
        // caller's and T's sessions would count the agent's own MCP server.
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add_in(5, 5, 1, "claude daemon", &outside);
        fake.add_in(50, 50, 5, "bg-pty-host", &wt); // T
        fake.add_in(100, 100, 50, "claude", &wt);
        fake.add_in(100, 110, 100, "aida mcp-serve", &wt); // agent helper
        fake.add_in(200, 200, 100, "bash -c", &wt); // tool shell
        fake.add_in(200, 201, 200, "aida session end", &wt); // self
        fake.add_in(200, 202, 200, "tail -f log", &wt); // shell's bg job
        fake.add_in(300, 300, 100, "cargo test", &wt); // separate tool call
        fake.add_in(600, 600, 5, "other agent", &wt); // not under T
        fake.add_in(700, 700, 50, "detached build", &wt); // under T, own sid
        let h = scan_holders_in(&fake.root, &wt, 201).unwrap();
        assert_eq!(pids(&h), vec![300, 600, 700]);
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn a_separate_pid_namespace_is_unverified_but_the_host_namespace_is_not() {
        let _env = crate::test_env::EnvVarGuard::unset(TRUST_PID_NAMESPACE_ENV);
        let (_t, fake, wt, _outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        let me = fake.add(200, 1, "aida session reap", &wt);
        std::fs::create_dir_all(me.join("ns")).unwrap();

        // Host namespace: the kernel's reserved inode.
        symlink("pid:[4026531836]", me.join("ns").join("pid")).unwrap();
        assert!(scan_holders_in(&fake.root, &wt, 200).unwrap().is_empty());

        // A container that mounted its own /proc: pid list looks complete,
        // but the namespace inode is a dynamically allocated one.
        std::fs::remove_file(me.join("ns").join("pid")).unwrap();
        symlink("pid:[4026533285]", me.join("ns").join("pid")).unwrap();
        let err = scan_holders_in(&fake.root, &wt, 200).unwrap_err();
        assert!(err.pid_namespace, "{err}");
        assert!(err.reason.contains("separate pid namespace"), "{err}");
        // The refusal names its opt-out, once.
        let text = err.to_string();
        assert_eq!(
            text.matches("AIDA_TRUST_PID_NAMESPACE=1").count(),
            1,
            "{text}"
        );

        // Unparsable link: no signal, scan proceeds.
        std::fs::remove_file(me.join("ns").join("pid")).unwrap();
        symlink("garbage", me.join("ns").join("pid")).unwrap();
        assert!(scan_holders_in(&fake.root, &wt, 200).is_ok());
    }

    /// The opt-out trusts a container's own pid namespace (the scan runs and
    /// still finds holders inside it), but never a /proc that hides the
    /// caller itself.
    // trace:BUG-1947 | ai:claude
    #[test]
    fn trust_pid_namespace_opt_out_verifies_a_container_scan() {
        let (_t, fake, wt, _outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        let me = fake.add(200, 1, "aida session reap", Path::new("/"));
        fake.add(300, 1, "cargo build", &wt);
        std::fs::create_dir_all(me.join("ns")).unwrap();
        symlink("pid:[4026533285]", me.join("ns").join("pid")).unwrap();

        {
            let _env = crate::test_env::EnvVarGuard::unset(TRUST_PID_NAMESPACE_ENV);
            assert!(!trust_pid_namespace());
            // A visible holder is reported even without the opt-out
            // (BUG-1986); only an empty result would be unverified.
            let h = scan_holders_in(&fake.root, &wt, 200).expect("visible holder");
            assert_eq!(pids(&h), vec![300]);
        }
        {
            let _env = crate::test_env::EnvVarGuard::set(TRUST_PID_NAMESPACE_ENV, "1");
            assert!(trust_pid_namespace());
            let h = scan_holders_in(&fake.root, &wt, 200).expect("trusted namespace");
            assert_eq!(pids(&h), vec![300], "holders inside are still found");
            // Invisible self stays unverified even with the opt-out.
            let err = scan_holders_in(&fake.root, &wt, 999).unwrap_err();
            assert!(err.reason.contains("pid 999"), "{err}");
            assert!(!err.pid_namespace, "{err}");
        }
        {
            let _env = crate::test_env::EnvVarGuard::set(TRUST_PID_NAMESPACE_ENV, "0");
            assert!(!trust_pid_namespace());
        }
    }

    /// In a container's own pid namespace, a holder the scan CAN see makes
    /// every form refuse, the interactive one included; only an empty scan
    /// there is unverified (and only then does the interactive form warn).
    // trace:BUG-1986 | ai:claude
    #[test]
    fn a_visible_holder_in_a_separate_pid_namespace_refuses_every_form() {
        let _env = crate::test_env::EnvVarGuard::unset(TRUST_PID_NAMESPACE_ENV);
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        let me = fake.add(200, 1, "aida session end", &outside);
        std::fs::create_dir_all(me.join("ns")).unwrap();
        symlink("pid:[4026533285]", me.join("ns").join("pid")).unwrap();

        // No holder visible: unverified, and the interactive form proceeds.
        let err = scan_holders_in(&fake.root, &wt, 200).unwrap_err();
        assert!(err.pid_namespace, "{err}");
        let strict = check_removal_in(&fake.root, &wt, 200).unwrap_err();
        assert!(strict.unverified.is_some() && strict.holders.is_empty());
        assert!(check_removal_interactive_in(&fake.root, &wt, 200).is_ok());

        // A visible `cargo build` in the tree: a holder, never "unverified".
        fake.add(300, 1, "cargo build", &wt.join("target"));
        let h = scan_holders_in(&fake.root, &wt, 200).expect("holder is a verdict");
        assert_eq!(pids(&h), vec![300]);
        let strict = check_removal_in(&fake.root, &wt, 200).unwrap_err();
        assert_eq!(pids(&strict.holders), vec![300]);
        assert!(strict.unverified.is_none());
        let interactive = check_removal_interactive_in(&fake.root, &wt, 200)
            .expect_err("interactive end must refuse a visible holder");
        assert_eq!(pids(&interactive.holders), vec![300]);
        assert!(interactive.refusal("--include-in-use").contains("pid 300"));
    }

    /// A process that only has a file from the tree mapped into memory (no
    /// cwd, exe or fd there) is a holder.
    // trace:BUG-1986 | ai:claude
    #[test]
    fn a_memory_mapped_file_under_the_tree_is_a_holder() {
        let (_t, fake, wt, outside) = fixture();
        fake.add(1, 0, "init", Path::new("/"));
        fake.add(200, 1, "aida", &outside);
        let p = fake.add(310, 1, "db server", &outside);
        std::fs::create_dir_all(p.join("map_files")).unwrap();
        symlink("/usr/lib/libc.so.6", p.join("map_files/7f00-7f10")).unwrap();
        symlink(wt.join("target/data.db"), p.join("map_files/7f20-7f30")).unwrap();
        let p = fake.add(311, 1, "unrelated", &outside);
        std::fs::create_dir_all(p.join("map_files")).unwrap();
        symlink("/usr/lib/libc.so.6", p.join("map_files/7f00-7f10")).unwrap();
        let h = scan_holders_in(&fake.root, &wt, 200).unwrap();
        assert_eq!(pids(&h), vec![310]);
        assert_eq!(h[0].hold, HoldKind::MappedFile(wt.join("target/data.db")));
        assert!(h[0].hold.describe().contains("mapped into memory"));
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn unreadable_proc_or_invisible_self_is_unverified_but_one_bad_entry_is_not() {
        let (_t, fake, wt, _outside) = fixture();
        let missing = fake.root.with_file_name("no-proc");
        let err = scan_holders_in(&missing, &wt, 200).unwrap_err();
        assert!(err.reason.contains("not readable"), "{err}");
        // The opt-out does nothing here, so it is not suggested.
        assert!(!err.pid_namespace, "{err}");
        assert!(!err.to_string().contains(TRUST_PID_NAMESPACE_ENV), "{err}");

        fake.add(1, 0, "init", Path::new("/"));
        fake.add(300, 1, "cargo build", &wt);
        // Self (200) is not in this proc tree: a pid namespace.
        let err = scan_holders_in(&fake.root, &wt, 200).unwrap_err();
        assert!(err.reason.contains("pid 200"), "{err}");
        assert!(!err.to_string().contains(TRUST_PID_NAMESPACE_ENV), "{err}");

        // Self visible, plus an entry with nothing readable: still verified.
        fake.add(200, 1, "aida", Path::new("/"));
        std::fs::create_dir_all(fake.root.join("400")).unwrap();
        assert_eq!(
            pids(&scan_holders_in(&fake.root, &wt, 200).unwrap()),
            vec![300]
        );
    }

    // trace:BUG-1947 | ai:claude
    #[test]
    fn unverified_result_names_the_reason_and_the_override() {
        let e = WorktreeInUse {
            worktree: PathBuf::from("/w"),
            holders: Vec::new(),
            unverified: Some("/proc is not readable".into()),
            pid_namespace: false,
        };
        assert!(e.summary().contains("not verified"), "{}", e.summary());
        let r = e.refusal("--force");
        assert!(
            r.contains("/proc is not readable") && r.contains("--force"),
            "{r}"
        );
        assert!(!r.contains(TRUST_PID_NAMESPACE_ENV), "{r}");
        let ns = WorktreeInUse {
            unverified: Some("this process runs in a separate pid namespace".into()),
            pid_namespace: true,
            ..e
        };
        let r = ns.refusal("--force");
        assert_eq!(r.matches("AIDA_TRUST_PID_NAMESPACE=1").count(), 1, "{r}");
    }

    /// Kills the child on drop so a failed assertion never leaks a `sleep`.
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // trace:BUG-1947 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn real_proc_scan_finds_a_live_sleep_inside_the_worktree() {
        // This fixture owns the temporary tree and every process entering it.
        // An empty scan in a container needs that explicit local opt-in.
        let _env = crate::test_env::EnvVarGuard::set(TRUST_PID_NAMESPACE_ENV, "1");
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        assert!(check_worktree_removal(&wt).is_ok(), "no holder yet");
        let child = KillOnDrop(
            std::process::Command::new("sleep")
                .arg("600")
                .current_dir(&wt)
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let err = check_worktree_removal(&wt).expect_err("live sleep must block");
        assert!(err
            .holders
            .iter()
            .any(|h| h.pid == pid && h.hold == HoldKind::Cwd));
        let msg = err.refusal("--force");
        assert!(msg.contains(&format!("pid {pid}")), "{msg}");
        assert!(msg.contains("sleep 600"), "{msg}");
        assert!(msg.contains("--force"), "{msg}");
        drop(child);
        assert!(
            check_worktree_removal(&wt).is_ok(),
            "holder gone after kill"
        );
    }
}
