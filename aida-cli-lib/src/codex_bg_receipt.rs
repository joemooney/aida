//! STORY-2254: private, host-owned runtime receipts for detached Codex
//! launches, and the project-common scope admission they implement.
//!
//! One receipt per launch attempt, under
//! `$AIDA_HOME/.aida/launch-attempts/<project-key>/` (a 0700 directory owned
//! by this user, outside every model-writable project root), as 0600 regular
//! files replaced atomically, beside a permanent `admission.lock` sidecar.
//! A receipt holds identifiers, resource identities, the public grant
//! selector, phase, PID/start pairs, the log path and terminal evidence:
//! never a grant key, a registry/handle token, a prompt or an environment.
//!
//! Receipts are recovery EVIDENCE, never authority: nothing here mints, binds
//! or widens a grant. A corrupt, foreign, wrong-version, symlinked or
//! unreadable receipt is UNKNOWN, and unknown never frees a scope.
// trace:STORY-2254 | ai:claude

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The receipt schema version this build reads and writes.
pub(crate) const RECEIPT_VERSION: u32 = 1;
/// A receipt larger than this is not one of ours.
const RECEIPT_MAX_BYTES: u64 = 64 * 1024;
/// How long a launch waits for the admission lock before it reports the
/// state as uncertain rather than guessing.
pub(crate) const ADMISSION_LOCK_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);
const LOCK_FILE: &str = "admission.lock";
const ATTEMPTS_DIR: &str = "attempts";
/// Retired unknown receipts are kept here as evidence, outside admission.
const RETIRED_DIR: &str = "retired";
/// Terminal receipts older than this are pruned at the next admission.
pub(crate) const TERMINAL_RETENTION: chrono::Duration = chrono::Duration::days(14);
/// At most this many terminal receipts are kept, newest first.
pub(crate) const TERMINAL_KEEP_MAX: usize = 64;

/// A process named by pid AND kernel start identity (no PID reuse).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProcId {
    pub pid: u32,
    pub start: String,
}

impl ProcId {
    /// This process, when its start identity reads.
    pub(crate) fn current() -> Option<Self> {
        let pid = std::process::id();
        Some(Self {
            pid,
            start: aida_core::liveness::process_start_identity(pid)?,
        })
    }
    /// Whether the process is alive with exactly this start identity.
    pub(crate) fn is_live(&self) -> bool {
        aida_core::liveness::process_start_identity(self.pid).as_deref()
            == Some(self.start.as_str())
    }
    /// Fail-closed liveness: `Gone` only when `/proc/<pid>` is absent or now
    /// names a different start identity (the pid was reused). A recorded
    /// identity without a start, or a present process whose start cannot be
    /// read, is `Unknown`, never gone.
    // trace:STORY-2254 | ai:claude
    pub(crate) fn state(&self) -> ProcState {
        if self.start.is_empty() || self.pid == 0 {
            return ProcState::Unknown(format!("pid {} has no recorded start identity", self.pid));
        }
        match std::fs::symlink_metadata(format!("/proc/{}", self.pid)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ProcState::Gone,
            Err(e) => return ProcState::Unknown(format!("/proc/{} is unreadable: {e}", self.pid)),
            Ok(_) => {}
        }
        match aida_core::liveness::process_start_identity(self.pid) {
            Some(start) if start == self.start => ProcState::Live,
            Some(_) => ProcState::Gone,
            None => {
                if std::fs::symlink_metadata(format!("/proc/{}", self.pid)).is_err() {
                    ProcState::Gone
                } else {
                    ProcState::Unknown(format!("pid {}'s start identity is unreadable", self.pid))
                }
            }
        }
    }
}

/// Fail-closed process state for recovery decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProcState {
    Live,
    Gone,
    Unknown(String),
}

/// What a fresh scan of every process found for one attempt.
// trace:STORY-2254 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Occupancy {
    /// Every process was inspected and none belongs to the attempt.
    Clear,
    /// A live process is in the worktree, the attempt's session/group, or
    /// names the attempt on its command line.
    Occupied(String),
    /// Some process of this user could not be inspected, or `/proc` itself
    /// could not be read: nothing may be concluded.
    Unknown(String),
}

/// What [`scan_occupancy_in`] looks for.
#[derive(Debug, Default)]
pub(crate) struct OccupancyProbe<'a> {
    /// During recovery, invocation ancestry exempts only command-line evidence.
    pub recovery: bool,
    /// Every process whose cwd is within this tree.
    pub worktree: Option<&'a Path>,
    /// Every process in this process group (the worker leads its own).
    pub group: Option<u32>,
    /// Every process in this session (the supervisor leads its own).
    pub session: Option<u32>,
    /// Every process whose command line names this attempt id.
    pub attempt: Option<&'a str>,
    /// Kernel start tick of the attempt's FIRST recorded process. A process
    /// of this user whose details are unreadable (a PAM helper, a process
    /// holding capabilities) and that started strictly before it cannot be
    /// the attempt's work; without this bound, unreadable means unknown.
    /// A younger one is passed over only when its chain of parents proves it
    /// unrelated ([`proven_unrelated`]): every ssh login starts a process of
    /// this user that hides its details.
    pub not_before: Option<u64>,
}

impl ProcId {
    /// The Linux start tick of a recorded identity, when it is one.
    pub(crate) fn start_tick(&self) -> Option<u64> {
        if self.pid == 0 {
            return None;
        }
        self.start.strip_prefix("linux-starttime:")?.parse().ok()
    }
}

/// A FRESH scan (never cached) of every process. Processes of another user
/// whose details are unreadable cannot be this user's worker and are
/// skipped; any process of THIS user that vanishes is skipped, but one that
/// is present and unreadable makes the result `Unknown`, unless it predates
/// the attempt or [`proven_unrelated`] holds (an ssh login during the scan
/// must not keep a finished launch's scope). A process whose
/// cwd was deleted but lay inside the tree still counts as occupying it.
// trace:STORY-2254 | ai:claude
pub(crate) fn scan_occupancy(
    probe: &OccupancyProbe<'_>,
    exclude: &std::collections::HashSet<u32>,
) -> Occupancy {
    scan_occupancy_in(Path::new("/proc"), probe, exclude)
}

pub(crate) fn scan_occupancy_in(
    proc_root: &Path,
    probe: &OccupancyProbe<'_>,
    exclude: &std::collections::HashSet<u32>,
) -> Occupancy {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid only reads this process's credentials.
    #[cfg(unix)]
    let me = unsafe { libc::geteuid() };
    scan_occupancy_in_with_owner(proc_root, probe, exclude, |meta| {
        #[cfg(unix)]
        {
            meta.uid() == me
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            true
        }
    })
}

// Keep ownership injectable so foreign-uid regressions need neither root nor
// changes to the test process's credentials. Production always uses geteuid.
// trace:BUG-2511 | ai:codex
pub(crate) fn scan_occupancy_in_with_owner(
    proc_root: &Path,
    probe: &OccupancyProbe<'_>,
    exclude: &std::collections::HashSet<u32>,
    is_ours: impl Fn(&std::fs::Metadata) -> bool,
) -> Occupancy {
    let tree = probe
        .worktree
        .filter(|t| !t.as_os_str().is_empty())
        .map(|t| t.canonicalize().unwrap_or_else(|_| t.to_path_buf()));
    let entries = match std::fs::read_dir(proc_root) {
        Ok(entries) => entries,
        Err(e) => return Occupancy::Unknown(format!("{} is unreadable: {e}", proc_root.display())),
    };
    let gone = |e: &std::io::Error| {
        e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
    };
    let mut seen = 0usize;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return Occupancy::Unknown(format!("listing processes failed: {e}")),
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        seen += 1;
        if !probe.recovery && exclude.contains(&pid) {
            continue;
        }
        let base = entry.path();
        let meta = match std::fs::metadata(&base) {
            Ok(meta) => meta,
            Err(e) if gone(&e) => continue,
            Err(e) => return Occupancy::Unknown(format!("process {pid} is unreadable: {e}")),
        };
        let ours = is_ours(&meta);
        let stat = match std::fs::read_to_string(base.join("stat")) {
            Ok(stat) => stat,
            Err(e) if gone(&e) => continue,
            Err(e) if !ours => {
                let _ = e;
                continue;
            }
            Err(e) => {
                return Occupancy::Unknown(format!("process {pid}'s stat is unreadable: {e}"))
            }
        };
        // Fields after the `)` closing comm: state ppid pgrp session ...
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.split_whitespace().collect())
            .unwrap_or_default();
        let started = fields.get(19).and_then(|f| f.parse::<u64>().ok());
        // An unreadable detail of this user's process is decisive only for a
        // process that could be the attempt's: one started before the
        // attempt's first process cannot be.
        let predates = matches!((probe.not_before, started), (Some(bound), Some(at)) if at < bound);
        // trace:BUG-2941 | ai:claude
        let unrelated = || proven_unrelated(proc_root, probe, pid, &stat, &is_ours) == Some(true);
        let (Some(pgrp), Some(sid)) = (
            fields.get(2).and_then(|f| f.parse::<u32>().ok()),
            fields.get(3).and_then(|f| f.parse::<u32>().ok()),
        ) else {
            if ours {
                return Occupancy::Unknown(format!("process {pid}'s stat is malformed"));
            }
            continue;
        };
        if fields.first() == Some(&"Z") && probe.group != Some(pgrp) && probe.session != Some(sid) {
            // An unrelated zombie holds no cwd and runs nothing.
            continue;
        }
        if probe.group == Some(pgrp) {
            return Occupancy::Occupied(format!(
                "pid {pid} is in the worker's process group {pgrp}"
            ));
        }
        if probe.session == Some(sid) {
            return Occupancy::Occupied(format!("pid {pid} is in the supervisor's session {sid}"));
        }
        if let Some(attempt) = probe.attempt {
            // trace:BUG-2747 | ai:codex
            if probe.recovery {
                match std::fs::read(base.join("environ")) {
                    Ok(raw) => {
                        if raw.split(|&b| b == 0).any(|field| {
                            field
                                .iter()
                                .position(|&b| b == b'=')
                                .is_some_and(|i| &field[i + 1..] == attempt.as_bytes())
                        }) {
                            return Occupancy::Occupied(format!(
                                "pid {pid} carries attempt {attempt}"
                            ));
                        }
                    }
                    Err(e) if gone(&e) || !ours || predates => {}
                    // Unreadable environ alone cannot implicate a non-ancestor.
                    // Its argv, group, session and cwd checks still apply.
                    Err(_) if !exclude.contains(&pid) => {}
                    Err(e) => {
                        return Occupancy::Unknown(format!(
                            "process {pid}'s environment is unreadable: {e}"
                        ))
                    }
                }
            }
            match std::fs::read(base.join("cmdline")) {
                Ok(raw) => {
                    let args = raw.strip_suffix(&[0]).unwrap_or(&raw).split(|&b| b == 0);
                    let operand = if probe.recovery && exclude.contains(&pid) {
                        let command: Vec<_> = args.clone().take(7).collect();
                        recovery_operand(&base, &command, attempt.as_bytes())
                    } else {
                        None
                    };
                    let names_attempt = args.enumerate().any(|(i, arg)| {
                        Some(i) != operand && String::from_utf8_lossy(arg).contains(attempt)
                    });
                    if names_attempt {
                        return Occupancy::Occupied(format!("pid {pid} names attempt {attempt}"));
                    }
                }
                Err(e) if gone(&e) || !ours || predates || unrelated() => {}
                Err(e) => {
                    return Occupancy::Unknown(format!(
                        "process {pid}'s command line is unreadable: {e}"
                    ))
                }
            }
        }
        if let Some(tree) = &tree {
            match std::fs::read_link(base.join("cwd")) {
                Ok(cwd) => {
                    let raw = cwd.to_string_lossy();
                    let cwd = PathBuf::from(raw.strip_suffix(" (deleted)").unwrap_or(&raw));
                    if cwd == *tree || cwd.starts_with(tree) {
                        return Occupancy::Occupied(format!(
                            "pid {pid} is running in {}",
                            tree.display()
                        ));
                    }
                }
                Err(e) if gone(&e) || !ours || predates || unrelated() => {}
                Err(e) => {
                    return Occupancy::Unknown(format!("process {pid}'s cwd is unreadable: {e}"))
                }
            }
        }
    }
    if seen == 0 {
        return Occupancy::Unknown(format!("{} lists no processes", proc_root.display()));
    }
    Occupancy::Clear
}

/// `[parent, group, session, start tick]` from the text of a `stat` file.
// trace:BUG-2941 | ai:claude
fn lineage(stat: &str) -> Option<[u64; 4]> {
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let field = |i: usize| fields.get(i)?.parse::<u64>().ok();
    Some([field(1)?, field(2)?, field(3)?, field(19)?])
}

/// Whether the parents of `pid` prove that it is not the attempt's work,
/// although its details are unreadable. `Some(true)` only for the shape of an
/// ssh login: a direct parent no older than the attempt, then at least one
/// parent older than it, all of another user, up to PID 1. Anything that
/// cannot be read or parsed is no proof. `stat` is what the scan read.
// trace:BUG-2941 | ai:claude
fn proven_unrelated(
    proc_root: &Path,
    probe: &OccupancyProbe<'_>,
    pid: u32,
    stat: &str,
    is_ours: &impl Fn(&std::fs::Metadata) -> bool,
) -> Option<bool> {
    const MAX_PARENTS: usize = 64;
    let bound = probe.not_before?;
    let read = |base: &Path| lineage(&std::fs::read_to_string(base.join("stat")).ok()?);
    let [own_parent, _, _, own_start] = lineage(stat)?;
    let (mut parent, mut child_start) = (own_parent, own_start);
    let mut older_parent = false;
    for step in 0..MAX_PARENTS {
        let base = proc_root.join(parent.to_string());
        let meta = std::fs::metadata(&base).ok()?;
        let [next, group, session, start] = read(&base)?;
        // A parent younger than its child is a reused PID, not its parent.
        if start > child_start
            || probe.group.map(u64::from) == Some(group)
            || probe.session.map(u64::from) == Some(session)
        {
            return Some(false);
        }
        if parent == 1 {
            // PID 1 proves nothing itself, so a parent before it must have.
            // The process must still be the one this chain was read for.
            let [now_parent, _, _, now_start] = read(&proc_root.join(pid.to_string()))?;
            return Some(older_parent && (now_parent, now_start) == (own_parent, own_start));
        }
        // An older direct parent may have ADOPTED the process: an orphan of
        // the attempt goes to the nearest subreaper, which predates it.
        if is_ours(&meta) || (step == 0 && start < bound) {
            return Some(false);
        }
        older_parent |= start < bound;
        (parent, child_start) = (next, start);
    }
    Some(false)
}

// The recovery CLI has one positional UUID and one boolean switch.
fn recovery_operand(base: &Path, args: &[&[u8]], attempt: &[u8]) -> Option<usize> {
    use std::os::unix::fs::MetadataExt;
    let [_, b"agent", b"recover-launch", tail @ ..] = args else {
        return None;
    };
    let index = match tail {
        [token] | [token, b"--retire-unknown"] if *token == attempt => 3,
        [b"--" | b"--retire-unknown", token] if *token == attempt => 4,
        [b"--retire-unknown", b"--", token] if *token == attempt => 5,
        _ => return None,
    };
    let exe = std::fs::metadata(base.join("exe")).ok()?;
    let current = std::fs::metadata("/proc/self/exe").ok()?;
    ((exe.dev(), exe.ino()) == (current.dev(), current.ino())).then_some(index)
}

/// Who may perform destructive cleanup for an attempt. Exactly one owner;
/// the transfer from dispatcher to supervisor is a compare-update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub(crate) enum Owner {
    Dispatcher(ProcId),
    Supervisor(ProcId),
    /// Nobody: terminal, or released by an explicit recovery.
    Released,
}

/// The attempt's lifecycle. Internal schema, not a monitor contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Phase {
    /// The dispatcher owns setup; no worker has executed.
    Prepared,
    /// Ownership moved to the supervisor; the worker is still gated.
    SupervisorOwned,
    /// Grant binding, lease, authorship and registry all match the worker.
    Registered,
    /// The vendor executable was observed running at the worker PID.
    AcceptedRunning,
    /// The worker exited (or never ran past an observed terminal outcome).
    Exited,
    /// Refused before any model work could start; resources rolled back.
    RefusedBeforeExecution,
    /// State is uncertain; resources are retained for explicit recovery.
    RecoveryRequired,
}

impl Phase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::SupervisorOwned => "supervisor-owned",
            Self::Registered => "registered",
            Self::AcceptedRunning => "accepted-running",
            Self::Exited => "exited",
            Self::RefusedBeforeExecution => "refused-before-execution",
            Self::RecoveryRequired => "recovery-required",
        }
    }
    /// Whether this attempt still holds its scope.
    pub(crate) fn holds_scope(self) -> bool {
        !matches!(self, Self::Exited | Self::RefusedBeforeExecution)
    }
}

/// The worker's terminal evidence. `unknown` is distinct from any exit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TerminalRecord {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// Why the outcome is not known (wait failed, process unobservable).
    pub unknown: Option<String>,
}

/// The normalized scope a detached driver owns: project + role + spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopeKey {
    pub role: String,
    pub spec: String,
}

impl ScopeKey {
    pub(crate) fn new(role: &str, spec: &str) -> Self {
        Self {
            role: aida_core::team::canonical_role(role.trim()),
            spec: spec.trim().to_ascii_uppercase(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LaunchReceipt {
    pub version: u32,
    pub attempt: String,
    pub project_root: PathBuf,
    pub scope: ScopeKey,
    pub phase: Phase,
    pub owner: Owner,
    /// Original launcher identity, retained across ownership transfer.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub dispatcher: Option<ProcId>,
    /// Set only by the dispatcher rollback or recovery of a verified Prepared receipt.
    #[serde(default)]
    pub released_before_transfer: bool,
    /// Bumped by every compare-update; a writer that read an older value
    /// never clobbers a newer one.
    pub generation: u64,
    pub agent_name: String,
    pub lease_id: Option<String>,
    /// Public selector of the attempt's own child grant (never its key).
    pub grant_id: Option<String>,
    pub worktree: PathBuf,
    pub log_path: PathBuf,
    pub context_path: Option<PathBuf>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub supervisor: Option<ProcId>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub worker: Option<ProcId>,
    pub terminal: Option<TerminalRecord>,
    /// The last precise cause or uncertainty, for status output.
    pub reason: Option<String>,
    pub updated_at: String,
}

impl LaunchReceipt {
    pub(crate) fn new(
        project_root: &Path,
        attempt: &str,
        scope: ScopeKey,
        owner: ProcId,
        agent_name: &str,
        worktree: &Path,
        log_path: &Path,
    ) -> Self {
        Self {
            version: RECEIPT_VERSION,
            attempt: attempt.to_string(),
            project_root: project_root.to_path_buf(),
            scope,
            phase: Phase::Prepared,
            dispatcher: Some(owner.clone()),
            released_before_transfer: false,
            owner: Owner::Dispatcher(owner),
            generation: 0,
            agent_name: agent_name.to_string(),
            lease_id: None,
            grant_id: None,
            worktree: worktree.to_path_buf(),
            log_path: log_path.to_path_buf(),
            context_path: None,
            supervisor: None,
            worker: None,
            terminal: None,
            reason: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }
}

/// A receipt as read from disk. Anything not provably ours is `Unknown`.
#[derive(Debug)]
pub(crate) enum ReceiptRead {
    Known(Box<LaunchReceipt>),
    Unknown(String),
}

/// The runtime directory for `project_root`, created 0700 when absent and
/// refused when it is not a private directory owned by this user.
pub(crate) fn runtime_dir(project_root: &Path) -> Result<PathBuf> {
    let home = crate::gate::kernel_deps::aida_home_dir()
        .context("cannot locate the AIDA home for launch receipts")?;
    let dir = home
        .join(".aida")
        .join("launch-attempts")
        .join(project_key(project_root));
    ensure_private_dir(&dir)?;
    ensure_private_dir(&dir.join(ATTEMPTS_DIR))?;
    Ok(dir)
}

/// Read-only lookup of the runtime directory: never creates it.
pub(crate) fn existing_runtime_dir(project_root: &Path) -> Option<PathBuf> {
    let home = crate::gate::kernel_deps::aida_home_dir()?;
    let dir = home
        .join(".aida")
        .join("launch-attempts")
        .join(project_key(project_root));
    check_private_dir(&dir).ok().map(|_| dir)
}

/// Stable per-project key: a digest of the canonical main checkout path.
pub(crate) fn project_key(project_root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let main = crate::main_worktree_root_from(project_root);
    let canonical = main.canonicalize().unwrap_or(main);
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    format!("{:x}", digest)[..24].to_string()
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    if std::fs::symlink_metadata(dir).is_err() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(dir)?;
    }
    check_private_dir(dir)
}

fn check_private_dir(dir: &Path) -> Result<()> {
    let meta =
        std::fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    anyhow::ensure!(
        meta.file_type().is_dir(),
        "launch receipt directory {} is not a plain directory",
        dir.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid only reads this process's credentials.
        let me = unsafe { libc::geteuid() };
        anyhow::ensure!(
            meta.uid() == me && meta.mode() & 0o077 == 0,
            "launch receipt directory {} must be owned by this user with mode 0700",
            dir.display()
        );
    }
    Ok(())
}

fn receipt_path(dir: &Path, attempt: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        uuid::Uuid::parse_str(attempt).is_ok(),
        "launch attempt id must be a UUID"
    );
    Ok(dir.join(ATTEMPTS_DIR).join(format!("{attempt}.json")))
}

/// Run `f` under the project's permanent admission lock, waiting at most
/// [`ADMISSION_LOCK_BUDGET`]. Callers hold NO other lock when they take it
/// (admission is first in the lock order), and take at most one resource
/// lock at a time inside it, never across IPC, exec or a model wait.
pub(crate) fn with_admission_lock<T>(dir: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    use fs2::FileExt;
    let path = dir.join(LOCK_FILE);
    // flock needs no write access: a read-only view of the same lock file
    // (a contained seat's home) still serialises with the host.
    let lock = match open_private(&path, false) {
        Ok(lock) => lock,
        Err(error) => {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW);
            }
            options.open(&path).map_err(|_| error)?
        }
    };
    let started = std::time::Instant::now();
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => break,
            Err(e) if aida_core::file_lock::is_lock_contended(&e) => {
                anyhow::ensure!(
                    started.elapsed() < ADMISSION_LOCK_BUDGET,
                    "launch admission lock {} stayed held for {}s; the launch state is uncertain, nothing was changed",
                    path.display(),
                    ADMISSION_LOCK_BUDGET.as_secs()
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => return Err(e).with_context(|| format!("locking {}", path.display())),
        }
    }
    let out = f();
    let _ = FileExt::unlock(&lock);
    out
}

fn open_private(path: &Path, truncate: bool) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Checked read: regular file, bounded size, our version, our project.
pub(crate) fn read_receipt(dir: &Path, project_root: &Path, attempt: &str) -> ReceiptRead {
    let path = match receipt_path(dir, attempt) {
        Ok(path) => path,
        Err(e) => return ReceiptRead::Unknown(format!("{e:#}")),
    };
    read_receipt_at(&path, project_root, &project_key(project_root))
}

/// `key` is `project_key(project_root)`, computed once by the caller: the
/// key resolves the main checkout, which a listing must not repeat per file.
fn read_receipt_at(path: &Path, project_root: &Path, key: &str) -> ReceiptRead {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) => return ReceiptRead::Unknown(format!("receipt unreadable: {e}")),
    };
    if !meta.file_type().is_file() || meta.len() > RECEIPT_MAX_BYTES {
        return ReceiptRead::Unknown("receipt is not a bounded regular file".into());
    }
    let body = match std::fs::read(path) {
        Ok(body) => body,
        Err(e) => return ReceiptRead::Unknown(format!("receipt unreadable: {e}")),
    };
    let receipt: LaunchReceipt = match serde_json::from_slice(&body) {
        Ok(receipt) => receipt,
        Err(e) => return ReceiptRead::Unknown(format!("incomplete receipt: {e}")),
    };
    if receipt.version != RECEIPT_VERSION {
        return ReceiptRead::Unknown(format!(
            "receipt version {} is not {RECEIPT_VERSION}",
            receipt.version
        ));
    }
    // trace:STORY-2254 | ai:claude — an identical root has the same key.
    if receipt.project_root != project_root && project_key(&receipt.project_root) != key {
        return ReceiptRead::Unknown("receipt belongs to another project".into());
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if receipt.attempt != stem {
        return ReceiptRead::Unknown("receipt attempt id does not match its file".into());
    }
    // trace:BUG-2748 | ai:codex — only the dispatcher's pre-transfer paths
    // write two null process identities. Recovery records that boundary before releasing.
    if dispatcher_tick(&receipt.owner, receipt.dispatcher.as_ref()).is_none() {
        return ReceiptRead::Unknown("incomplete receipt: missing dispatcher identity".into());
    }
    let processes_valid = match (&receipt.worker, &receipt.supervisor) {
        (None, None) => match (&receipt.owner, receipt.phase) {
            (Owner::Dispatcher(_), Phase::Prepared) => true,
            (Owner::Released, phase) => !phase.holds_scope() && receipt.released_before_transfer,
            _ => false,
        },
        (Some(w), Some(s)) => {
            receipt.phase != Phase::Prepared
                && w.start_tick().is_some()
                && supervisor_tick(&receipt.owner, s).is_some()
        }
        _ => false,
    };
    if !receipt.worktree.is_absolute() || !processes_valid {
        return ReceiptRead::Unknown("incomplete receipt attribution".into());
    }
    ReceiptRead::Known(Box::new(receipt))
}

fn write_receipt(dir: &Path, receipt: &LaunchReceipt) -> Result<()> {
    let path = receipt_path(dir, &receipt.attempt)?;
    let tmp =
        dir.join(ATTEMPTS_DIR)
            .join(format!(".{}.{}.tmp", receipt.attempt, uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(receipt)?;
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Every receipt file in `dir`, read checked. Unparseable names are listed
/// as unknown too: they may belong to any scope.
pub(crate) fn list_receipts(dir: &Path, project_root: &Path) -> Vec<(String, ReceiptRead)> {
    let Ok(entries) = std::fs::read_dir(dir.join(ATTEMPTS_DIR)) else {
        return Vec::new();
    };
    let key = project_key(project_root);
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let attempt = name.strip_suffix(".json").unwrap_or(&name).to_string();
        let read = if name.ends_with(".json") && uuid::Uuid::parse_str(&attempt).is_ok() {
            read_receipt_at(&entry.path(), project_root, &key)
        } else {
            ReceiptRead::Unknown(format!("unexpected file {name}"))
        };
        out.push((attempt, read));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Why `scope` is not free, ignoring attempt `except` (the caller's own).
fn scope_blocker_except(
    dir: &Path,
    project_root: &Path,
    scope: &ScopeKey,
    except: Option<&str>,
    proc_root: &Path,
) -> Option<String> {
    for (attempt, read) in list_receipts(dir, project_root) {
        if except == Some(attempt.as_str()) {
            continue;
        }
        match read {
            ReceiptRead::Known(receipt) => {
                if receipt.scope == *scope && receipt.phase.holds_scope() {
                    return Some(format!(
                        "detached launch attempt {attempt} still owns {} {} ({}); inspect `aida agent launch-status {attempt}`",
                        scope.role,
                        scope.spec,
                        receipt.phase.as_str()
                    ));
                }
            }
            ReceiptRead::Unknown(why) => {
                // trace:STORY-2254 | ai:claude — an unknown receipt blocks the
                // scope it names; one whose scope cannot be read at all blocks
                // every scope only while something may still run for it.
                let blocks = match unknown_receipt_scope(dir, &attempt) {
                    Some(owned) => owned == *scope,
                    None => attempt_occupancy(dir, &attempt, proc_root, false) != Occupancy::Clear,
                };
                if blocks {
                    return Some(format!(
                        "detached launch attempt {attempt} has an unreadable receipt ({why}), so it may still own this scope; inspect `aida agent launch-status {attempt}`; incomplete attribution requires restoration or attested release. With complete attribution and a clear scan, use `aida agent recover-launch {attempt} --retire-unknown`"
                    ));
                }
            }
        }
    }
    None
}

/// The scope an unreadable receipt names, read leniently (any JSON object
/// with a `scope.role` and `scope.spec`). Evidence only: it narrows which
/// scope the receipt blocks, it never frees one.
// trace:STORY-2254 | ai:claude
pub(crate) fn unknown_receipt_scope(dir: &Path, attempt: &str) -> Option<ScopeKey> {
    let path = receipt_path(dir, attempt).ok()?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() || meta.len() > RECEIPT_MAX_BYTES {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    let scope = value.get("scope")?;
    let role = scope.get("role")?.as_str()?;
    let spec = scope.get("spec")?.as_str()?;
    (!role.trim().is_empty() && !spec.trim().is_empty()).then(|| ScopeKey::new(role, spec))
}

fn dispatcher_tick(owner: &Owner, recorded: Option<&ProcId>) -> Option<u64> {
    let dispatcher = recorded?;
    match owner {
        Owner::Dispatcher(p) if p != dispatcher => None,
        Owner::Supervisor(p) if p.start_tick().is_none() => None,
        _ => dispatcher.start_tick(),
    }
}

// trace:BUG-2748 | ai:codex
fn supervisor_tick(owner: &Owner, recorded: &ProcId) -> Option<u64> {
    if matches!(owner, Owner::Supervisor(p) if p != recorded) {
        return None;
    }
    recorded.start_tick()
}

/// Whether a FRESH scan proves nothing runs for an unknown attempt: no
/// process names it, and none occupies the worker group, supervisor session
/// or worktree its receipt names (read leniently). Unreadable means NO.
// trace:STORY-2254 | ai:claude
// trace:BUG-2748 | ai:codex
fn attempt_occupancy(dir: &Path, attempt: &str, proc_root: &Path, recovery: bool) -> Occupancy {
    #[derive(Deserialize)]
    struct Attribution {
        worker: ProcId,
        supervisor: ProcId,
        worktree: PathBuf,
        owner: Owner,
        dispatcher: ProcId,
    }
    let attribution = receipt_path(dir, attempt)
        .ok()
        .and_then(|p| aida_core::seat_clone_detect::read_regular_file(&p));
    let Some(fields) = attribution.and_then(|raw| serde_json::from_str::<Attribution>(&raw).ok())
    else {
        return Occupancy::Unknown("incomplete receipt attribution".into());
    };
    let ticks = (
        fields.worker.start_tick(),
        supervisor_tick(&fields.owner, &fields.supervisor),
        dispatcher_tick(&fields.owner, Some(&fields.dispatcher)),
    );
    let (Some(worker), Some(supervisor), Some(dispatcher)) = ticks else {
        return Occupancy::Unknown("incomplete receipt attribution".into());
    };
    if !fields.worktree.is_absolute() {
        return Occupancy::Unknown("incomplete receipt attribution".into());
    }
    let probe = OccupancyProbe {
        recovery,
        worktree: Some(&fields.worktree),
        group: Some(fields.worker.pid),
        session: Some(fields.supervisor.pid),
        attempt: Some(attempt),
        not_before: Some(dispatcher.min(worker).min(supervisor)),
    };
    let own = if recovery {
        super::agent_codex_background::own_process_chain()
    } else {
        [std::process::id()].into()
    };
    scan_occupancy_in(proc_root, &probe, &own)
}

/// Admit `receipt` (phase Prepared) for its scope, or refuse while any
/// attempt holds the same scope or any receipt is unknown. The check and the
/// write share one admission-lock hold, so two launches cannot both pass.
///
/// `also_free` runs inside the same lock hold, after the receipt check: the
/// caller's own check that no other route already holds the scope (a live
/// lease). Other routes write their lease under this lock too
/// ([`with_scope_entry`]), so admission and lease creation are ordered.
pub(crate) fn admit(
    dir: &Path,
    receipt: &LaunchReceipt,
    also_free: impl FnOnce() -> Result<()>,
) -> Result<()> {
    admit_in(dir, receipt, Path::new("/proc"), also_free)
}

fn admit_in(
    dir: &Path,
    receipt: &LaunchReceipt,
    proc_root: &Path,
    also_free: impl FnOnce() -> Result<()>,
) -> Result<()> {
    with_admission_lock(dir, || {
        prune_terminal_receipts(dir, &receipt.project_root, chrono::Utc::now());
        if let Some(blocker) =
            scope_blocker_except(dir, &receipt.project_root, &receipt.scope, None, proc_root)
        {
            anyhow::bail!("refusing a second detached driver: {blocker}");
        }
        also_free()?;
        write_receipt(dir, receipt)
    })
}

/// Bounded retention: delete terminal receipts (exited or refused before
/// execution, owner released) older than [`TERMINAL_RETENTION`], and all
/// but the newest [`TERMINAL_KEEP_MAX`] of them. Never touches a receipt
/// that still holds its scope or one that is unknown. Call under the
/// admission lock.
// trace:STORY-2254 | ai:claude
pub(crate) fn prune_terminal_receipts(
    dir: &Path,
    project_root: &Path,
    now: chrono::DateTime<chrono::Utc>,
) -> usize {
    let mut terminal: Vec<(chrono::DateTime<chrono::Utc>, String)> =
        list_receipts(dir, project_root)
            .into_iter()
            .filter_map(|(attempt, read)| match read {
                ReceiptRead::Known(r) if !r.phase.holds_scope() && r.owner == Owner::Released => {
                    let at = chrono::DateTime::parse_from_rfc3339(&r.updated_at)
                        .map(|t| t.with_timezone(&chrono::Utc))
                        .unwrap_or(now);
                    Some((at, attempt))
                }
                _ => None,
            })
            .collect();
    terminal.sort_by(|a, b| b.0.cmp(&a.0));
    let mut removed = 0;
    for (index, (at, attempt)) in terminal.iter().enumerate() {
        if index >= TERMINAL_KEEP_MAX || now - *at > TERMINAL_RETENTION {
            if let Ok(path) = receipt_path(dir, attempt) {
                if std::fs::remove_file(path).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    removed
}

/// Retire an UNKNOWN receipt whose attempt is provably dead: move it, as
/// evidence, out of admission into `retired/`. Refuses a readable receipt
/// (recover it instead) and any attempt a fresh scan cannot prove dead.
// trace:STORY-2254 | ai:claude
pub(crate) fn retire_unknown(
    dir: &Path,
    project_root: &Path,
    attempt: &str,
    proc_root: &Path,
) -> Result<PathBuf> {
    with_admission_lock(dir, || {
        let why = match read_receipt(dir, project_root, attempt) {
            ReceiptRead::Known(r) => anyhow::bail!(
                "attempt {attempt}'s receipt is readable ({}); use `aida agent recover-launch {attempt}` instead",
                r.phase.as_str()
            ),
            ReceiptRead::Unknown(why) => why,
        };
        let path = receipt_path(dir, attempt)?;
        anyhow::ensure!(
            std::fs::symlink_metadata(&path).is_ok(),
            "attempt {attempt} has no receipt to retire"
        );
        let occupancy = attempt_occupancy(dir, attempt, proc_root, true);
        anyhow::ensure!(
            occupancy == Occupancy::Clear,
            "attempt {attempt} ({why}) cannot be proven dead: {occupancy:?}; inspect `aida agent launch-status {attempt}`; nothing was changed"
        );
        let retired = dir.join(RETIRED_DIR);
        ensure_private_dir(&retired)?;
        let target = retired.join(format!("{attempt}.{}.json", chrono::Utc::now().timestamp()));
        std::fs::rename(&path, &target).with_context(|| format!("retiring {}", path.display()))?;
        Ok(target)
    })
}

/// The directory whose lock [`with_scope_entry`] takes; `None` when it takes
/// none. A read-only home cannot create one, so an existing one serves.
// trace:TASK-3870 | ai:claude
pub(crate) fn admission_dir(project_root: &Path) -> Option<PathBuf> {
    let created = runtime_dir(project_root).ok();
    created.or_else(|| existing_runtime_dir(project_root))
}

/// STORY-2254 cross-route admission: run `enter` (a route's own lease
/// write for `role` + `spec`) inside the admission lock, after checking that
/// no detached attempt (active, pending or unknown) holds that scope. The
/// detached admission checks live leases under the same lock, so the two
/// can never both pass. `own_attempt` exempts the detached dispatcher's own
/// lease write for its admitted attempt.
// trace:STORY-2254 | ai:claude
pub(crate) fn with_scope_entry<T>(
    project_root: &Path,
    role: &str,
    spec: &str,
    enter: impl FnOnce() -> Result<T>,
) -> Result<T> {
    // With no directory, no detached attempt exists to honour.
    let Some(dir) = admission_dir(project_root) else {
        return enter();
    };
    let scope = ScopeKey::new(role, spec);
    with_admission_lock(&dir, || {
        if let Some(blocker) = scope_blocker_except(
            &dir,
            project_root,
            &scope,
            own_attempt().as_deref(),
            Path::new("/proc"),
        ) {
            anyhow::bail!("refusing to enter `{}`: {blocker}", scope.spec);
        }
        enter()
    })
}

/// Read-only twin of [`with_scope_entry`] for routes that create nothing
/// (a resume picker): the check runs inside the admission lock. Never
/// creates the runtime directory.
// trace:STORY-2254 | ai:claude
pub(crate) fn scope_entry_blocker(project_root: &Path, role: &str, spec: &str) -> Option<String> {
    let dir = existing_runtime_dir(project_root)?;
    let scope = ScopeKey::new(role, spec);
    match with_admission_lock(&dir, || {
        Ok(scope_blocker_except(
            &dir,
            project_root,
            &scope,
            own_attempt().as_deref(),
            Path::new("/proc"),
        ))
    }) {
        Ok(blocker) => blocker,
        Err(e) => Some(format!("{e:#}")),
    }
}

thread_local! {
    static OWN_ATTEMPT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn own_attempt() -> Option<String> {
    OWN_ATTEMPT.with(|a| a.borrow().clone())
}

/// While alive, this thread's lease writes are the detached dispatcher's own
/// for `attempt` (already admitted), so they are not refused by it.
pub(crate) struct OwnAttemptScope(Option<String>);
impl OwnAttemptScope {
    pub(crate) fn enter(attempt: &str) -> Self {
        Self(OWN_ATTEMPT.with(|a| a.replace(Some(attempt.to_string()))))
    }
}
impl Drop for OwnAttemptScope {
    fn drop(&mut self) {
        OWN_ATTEMPT.with(|a| *a.borrow_mut() = self.0.take());
    }
}

/// Compare-update attempt `attempt` under the admission lock: `expect`
/// decides from the current record (by owner, phase, generation) whether the
/// caller may change it; `change` applies. The persisted result is re-read
/// and verified. Returns the updated receipt.
pub(crate) fn compare_update(
    dir: &Path,
    project_root: &Path,
    attempt: &str,
    expect: impl FnOnce(&LaunchReceipt) -> Result<()>,
    change: impl FnOnce(&mut LaunchReceipt),
) -> Result<LaunchReceipt> {
    with_admission_lock(dir, || {
        let mut receipt = match read_receipt(dir, project_root, attempt) {
            ReceiptRead::Known(receipt) => *receipt,
            ReceiptRead::Unknown(why) => {
                anyhow::bail!("launch attempt {attempt} is unknown ({why}); nothing was changed")
            }
        };
        expect(&receipt)?;
        change(&mut receipt);
        receipt.generation += 1;
        receipt.updated_at = chrono::Utc::now().to_rfc3339();
        write_receipt(dir, &receipt)?;
        match read_receipt(dir, project_root, attempt) {
            ReceiptRead::Known(now) if *now == receipt => Ok(receipt),
            _ => anyhow::bail!(
                "launch attempt {attempt}: the receipt update could not be verified; state is uncertain"
            ),
        }
    })
}

/// Read-only owner probe used by an invocation's rollback guards: does
/// `me` still own `attempt` as its dispatcher? Anything else (transferred,
/// unknown, unreadable) means NO, so the guard never destroys setup.
pub(crate) fn dispatcher_still_owns(
    dir: &Path,
    project_root: &Path,
    attempt: &str,
    me: &ProcId,
) -> bool {
    with_admission_lock(dir, || {
        Ok(matches!(
            read_receipt(dir, project_root, attempt),
            ReceiptRead::Known(r) if r.owner == Owner::Dispatcher(me.clone()) && r.phase == Phase::Prepared
        ))
    })
    .unwrap_or(false)
}

#[cfg(test)]
#[path = "tests/story_2254_codex_bg_receipt_tests.rs"]
mod story_2254_codex_bg_receipt_tests;

// trace:TASK-3901 | ai:claude
#[cfg(test)]
#[path = "tests/task_3901_receipt_review_debt_tests.rs"]
mod task_3901_receipt_review_debt_tests;
