//! Store write lock for the git-canonical requirements store.
//!
//! Every write to a git store's `objects/` tree and `metadata.yaml` runs under
//! one advisory file lock at `<store>/.aida/store-write.lock`. The file is
//! always empty (it is never rewritten, so it never shows up as a change),
//! and `.aida/*.lock` is excluded from git in every store the lock is taken
//! in: via the store `.gitignore` where present, else the store worktree's
//! `info/exclude`, so `git add -A` can never commit it. Holding it for the whole
//! read-modify-write window turns a per-spec update into a compare-and-swap:
//! the writer re-reads the object under the lock, so no other lock-respecting
//! writer can land between that read and the write.
//!
//! The lock is re-entrant per thread and store: a write path that already
//! holds it (for example `CachedGitBackend`, which keeps it across the cache
//! upsert) can call an inner write path that takes it again. Other threads and
//! processes open their own descriptor and block, because `flock(2)` /
//! `LockFileEx` locks conflict across open file descriptions.
//!
//! trace:BUG-1612 | ai:claude

use crate::proc_identity::DiagnosticProcessIdentity;
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// Default wait for the lock before giving up. A whole-store save of a large
/// store (write + commit) is the longest holder. Overridable with
/// `AIDA_STORE_LOCK_TIMEOUT_SECS`.
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Lock file name inside `<store>/.aida/`.
pub(crate) const STORE_WRITE_LOCK_FILE: &str = "store-write.lock";

thread_local! {
    /// Per-thread hold count by canonical store root (re-entrancy).
    static HELD: RefCell<HashMap<PathBuf, usize>> = RefCell::new(HashMap::new());
    /// Descriptor of the lock file the outermost guard owns, by store.
    // trace:BUG-2840 | ai:claude
    #[cfg(unix)]
    static HELD_FD: RefCell<HashMap<PathBuf, std::os::fd::RawFd>> = RefCell::new(HashMap::new());
}

/// Process-wide count of `try_lock_exclusive` contention events (`EWOULDBLOCK`)
/// on the store write lock. Used by barrier-based concurrency tests to wait
/// deterministically until a contender is actively blocked on `store-write.lock`.
// trace:TASK-1930 | ai:agy
static CONTENDED_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CONTENDED_BY_STORE: std::sync::Mutex<Option<HashMap<PathBuf, usize>>> =
    std::sync::Mutex::new(None);

/// Number of store-write-lock contention events observed in this process.
// trace:TASK-1930 | ai:agy
pub fn store_write_lock_contended_count() -> usize {
    CONTENDED_COUNT.load(std::sync::atomic::Ordering::SeqCst)
}

/// Number of store-write-lock contention events observed specifically for `root`.
// trace:TASK-1930 | ai:agy
pub fn store_write_lock_contended_for(root: &Path) -> usize {
    let key = lock_key(root);
    let guard = CONTENDED_BY_STORE.lock().unwrap_or_else(|p| p.into_inner());
    guard
        .as_ref()
        .and_then(|m| m.get(&key).copied())
        .unwrap_or(0)
}

/// RAII guard for the store write lock. Dropping it releases one level of the
/// per-thread hold; the file lock is released when the outermost guard drops.
#[must_use = "the store write lock is released when the guard is dropped"]
pub(crate) struct StoreWriteGuard {
    key: PathBuf,
    file: Option<(File, Instant)>,
}

impl Drop for StoreWriteGuard {
    fn drop(&mut self) {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(n) = held.get_mut(&self.key) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    held.remove(&self.key);
                }
            }
        });
        if let Some((file, acquired_at)) = self.file.take() {
            use fs2::FileExt;
            #[cfg(unix)] // trace:BUG-2840 | ai:claude
            HELD_FD.with(|fds| fds.borrow_mut().remove(&self.key));
            let _ = std::fs::remove_file(holder_path(&self.key));
            let _ = FileExt::unlock(&file);
            drop(file);
            let held_for = acquired_at.elapsed();
            // Canonical permits dropped inside the transaction release now,
            // outside every Store-held region. trace:STORY-1843 | ai:claude
            crate::mailbox_lifecycle::release_deferred_permits();
            report_hold(&self.key, held_for);
        }
    }
}

fn lock_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn timeout() -> Duration {
    let secs = std::env::var("AIDA_STORE_LOCK_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

// trace:BUG-2861 | ai:codex
fn report_hold(root: &Path, elapsed: Duration) {
    use std::io::Write;
    static SETTINGS: std::sync::OnceLock<(Duration, bool)> = std::sync::OnceLock::new();
    let &(threshold, trace) = SETTINGS.get_or_init(|| {
        let env = crate::exec_context::Environment::capture();
        let secs = env
            .var("AIDA_STORE_LOCK_WARN_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10);
        (
            Duration::from_secs(secs),
            env.var("AIDA_STORE_LOCK_TRACE") == Ok("1"),
        )
    });
    let slow = elapsed > threshold;
    if slow || trace {
        let operation = WRITER_OPERATION
            .get()
            .map_or("unknown operation", String::as_str);
        let prefix = if slow { "warning" } else { "trace" };
        let _ = writeln!(
            std::io::stderr().lock(),
            "{prefix}: store write lock held {} ms by {operation} (pid {}, {})",
            elapsed.as_millis(),
            std::process::id(),
            root.display(),
        );
    }
}

/// Store roots whose lock exclusion is already confirmed in this process.
static EXCLUDED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Make sure `.aida/*.lock` can never be committed from the store at `root`.
/// Checked once per process per store: a `.gitignore` line is enough (no git
/// call); otherwise the pattern is added to the worktree's `info/exclude`. A
/// directory that is not a git worktree root yet is re-checked next time.
// trace:BUG-1612 | ai:claude
fn ensure_lock_excluded(root: &Path) {
    let key = lock_key(root);
    let mut done = EXCLUDED.lock().unwrap_or_else(|p| p.into_inner());
    if done.contains(&key) {
        return;
    }
    let ignored = std::fs::read_to_string(root.join(".gitignore"))
        .map(|g| g.lines().any(|l| l.trim() == ".aida/*.lock"))
        .unwrap_or(false);
    if ignored {
        done.push(key);
        return;
    }
    if !root.join(".git").exists() {
        return;
    }
    if crate::git_ops::ensure_store_lock_excluded(root).is_ok() {
        done.push(key);
    }
}

// Use kernel labels. A process can put arguments in its first cmdline field,
// and reading that field can fault in the holder's argument pages.
// trace:TASK-3855 | ai:codex
fn holder_command(procfs: &Path, pid: u32) -> Option<String> {
    let process = procfs.join(pid.to_string());
    let comm = || -> std::io::Result<String> {
        let mut bytes = Vec::new();
        File::open(process.join("comm"))?
            .take(4096)
            .read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(bytes.strip_suffix(b"\n").unwrap_or(&bytes)).into_owned())
    };
    comm()
        .ok()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            let exe = std::fs::read_link(process.join("exe")).ok()?;
            let name = exe.file_name()?.to_string_lossy();
            (!name.trim().is_empty()).then(|| name.into_owned())
        })
}

// The PID in procfs can use ancestor coordinates when /proc is inherited.
// trace:TASK-3855 | ai:codex
fn proc_self_pid(procfs: &Path) -> Option<u32> {
    std::fs::read_link(procfs.join("self"))
        .ok()?
        .to_str()?
        .parse()
        .ok()
}

const HOLDER_UNAVAILABLE: &str = "holder unavailable; operation unknown";

// A filtered /proc/locks cannot confirm the sidecar. Compare the boot and
// namespace before treating the recorded PID as a coordinate in this view.
// trace:TASK-3855 | ai:codex
fn describe_recorded_holder(procfs: &Path, record: HolderRecord) -> Option<String> {
    let reader = DiagnosticProcessIdentity::capture(procfs, proc_self_pid(procfs));
    let namespace = record.identity.pid_namespace.filter(|&ns| ns != 0)?;
    let pid = record.pid;
    if pid == 0
        || record.identity.pid_start_time.is_none()
        || reader.boot_id.as_ref()? != record.identity.boot_id.as_ref()?
    {
        return None;
    }
    if reader.pid_namespace? != namespace {
        return Some(format!(
            "{HOLDER_UNAVAILABLE}; last recorded holder in another PID namespace: {namespace} (current holder unverified)"
        ));
    }
    let capture = || DiagnosticProcessIdentity::capture(procfs, Some(pid));
    if !capture().matches(&record.identity) {
        return None;
    }
    let label = holder_command(procfs, pid).map_or_else(
        || "holder unavailable".into(),
        |name| format!("command={name:?}"),
    );
    let operation = operation_detail(record.operation.as_deref());
    capture()
        .matches(&record.identity)
        .then(|| format!("unconfirmed holder: recorded writer pid={pid} {label}; {operation}"))
}

fn operation_detail(operation: Option<&str>) -> String {
    operation.map_or_else(
        || "operation unknown".into(),
        |op| format!("operation={op}"),
    )
}

/// Match the open file's device and inode, skipping queued waiters.
// trace:BUG-2740 TASK-3723 TASK-3855 | ai:codex
fn describe_observed_holder(
    procfs: &Path,
    meta: Option<&Metadata>,
    mut locks: impl FnMut() -> Option<String>,
    fallback: impl FnOnce() -> Option<HolderRecord>,
) -> String {
    let mut scan = || {
        crate::file_lock::scan_lock_rows(|| {
            let meta = meta?;
            Some(crate::file_lock::flock_holders(
                &locks()?,
                meta.dev(),
                meta.ino(),
            ))
        })
    };
    let pids = scan();
    let recorded = fallback();
    if pids.is_empty() {
        return recorded
            .and_then(|record| describe_recorded_holder(procfs, record))
            .unwrap_or_else(|| HOLDER_UNAVAILABLE.into());
    }
    let before: Vec<_> = pids
        .into_iter()
        .map(|pid| {
            let identity = DiagnosticProcessIdentity::capture(procfs, Some(pid));
            let command = identity
                .pid_start_time
                .and_then(|_| holder_command(procfs, pid));
            (pid, identity, command)
        })
        .collect();
    let current = scan();
    let reader = DiagnosticProcessIdentity::capture(procfs, proc_self_pid(procfs));
    before
        .into_iter()
        .map(|(pid, identity, command)| {
            if !current.contains(&pid)
                || identity != DiagnosticProcessIdentity::capture(procfs, Some(pid))
            {
                return format!("holder pid={pid}: holder changed; operation unknown");
            }
            // Only the matching process may supply the recorded operation.
            // trace:BUG-2824 | ai:claude
            let operation = operation_detail(
                recorded
                    .as_ref()
                    .filter(|r| r.pid == pid && identity.matches(&r.identity))
                    .and_then(|r| r.operation.as_deref()),
            );
            if let (Some(start), Some(name)) = (identity.pid_start_time, command) {
                return format!("holder pid={pid} starttime={start} command={name:?}; {operation}");
            }
            if let Some(namespace) = identity
                .pid_namespace
                .filter(|&ns| reader.pid_namespace.is_some_and(|reader| reader != ns))
            {
                return format!(
                    "holder pid={pid}: holder in another PID namespace: {namespace}; {operation}"
                );
            }
            format!("holder pid={pid}: holder unavailable; {operation}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct HolderRecord {
    pid: u32,
    operation: Option<String>,
    #[serde(flatten)]
    identity: DiagnosticProcessIdentity,
}

static WRITER_OPERATION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Supply the invoking writer's parsed command label (no argument values).
// trace:BUG-2740.AC2 | ai:codex
pub fn set_store_writer_operation(command: &str, subcommand: Option<&str>) {
    let _ = WRITER_OPERATION.set(match subcommand {
        Some(subcommand) => format!("aida {command} {subcommand}"),
        None => format!("aida {command}"),
    });
}

// A killed writer can leave a record. Never use it for admission or reclamation.
fn holder_path(root: &Path) -> PathBuf {
    root.join(".aida/store-writer-info.lock")
}

fn record_holder(root: &Path) -> std::io::Result<()> {
    let procfs = Path::new("/proc");
    let proc_pid = proc_self_pid(procfs);
    persist_holder(
        root,
        &HolderRecord {
            pid: proc_pid.unwrap_or_else(std::process::id),
            operation: WRITER_OPERATION.get().cloned(),
            identity: DiagnosticProcessIdentity::capture(procfs, proc_pid),
        },
    )
}

fn persist_holder(root: &Path, record: &HolderRecord) -> std::io::Result<()> {
    let mut staged = tempfile::Builder::new()
        .suffix(".lock")
        .tempfile_in(root.join(".aida"))?;
    serde_json::to_writer(&mut staged, record)?;
    staged.persist(holder_path(root))?;
    Ok(())
}

fn recorded_holder(root: &Path) -> Option<HolderRecord> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let read = || -> std::io::Result<HolderRecord> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(holder_path(root))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > 512 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let record: HolderRecord = serde_json::from_reader(file.take(513))?;
        if record.operation.as_ref().is_some_and(|operation| {
            operation.is_empty()
                || operation.len() > 256
                || !operation.bytes().all(|c| c.is_ascii_graphic() || c == b' ')
        }) {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(record)
    };
    read().ok()
}

// The sidecar can share a stalled device. Probe during contention and use
// only a result already available when the wait ends.
// trace:TASK-3855 | ai:codex
fn probe_recorded_holder(root: PathBuf, procfs: PathBuf) -> Receiver<Option<String>> {
    static PROBING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        let Ok(_probe) = PROBING.try_lock() else {
            return;
        };
        let description =
            recorded_holder(&root).and_then(|record| describe_recorded_holder(&procfs, record));
        let _ = tx.send(description);
    });
    rx
}

// The cache can share the stalled device. Keep at most one cache probe in
// flight per process and never wait for it on the store-lock thread.
// trace:TASK-3723 | ai:codex
fn probe_blocked_cache_holder(root: PathBuf) -> Receiver<crate::io_pressure::BlockedHolder> {
    static PROBING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        let Ok(_probe) = PROBING.try_lock() else {
            return;
        };
        let roots = crate::store_locate::real_temp_roots();
        let cache = crate::CachedGitBackend::cache_path_with_roots(&root, &roots, false);
        let path = super::cache_lock::cache_lock_info_path(&cache);
        if let Some(blocked) = super::cache_lock::blocked_lock_holder(&path) {
            let _ = tx.send(blocked);
        }
    });
    rx
}

/// Acquire the store write lock for the git store rooted at `root`.
// trace:BUG-1612 | ai:claude
pub(crate) fn acquire(root: &Path) -> Result<StoreWriteGuard> {
    let deadline = crate::io_pressure::fail_fast_lock_deadline();
    acquire_until(
        root,
        deadline,
        timeout(),
        false,
        Path::new("/proc"),
        File::metadata,
    )
}

/// [`acquire`] with the fail-fast deadline as a parameter: past `deadline`,
/// a wait whose holder is blocked (saturated disk, or a cache holder in
/// another PID namespace) gives up with the IO-pressure message instead of
/// running the full timeout. trace:BUG-HOME-041 | ai:claude
fn acquire_until(
    root: &Path,
    deadline: Option<std::time::SystemTime>,
    limit: Duration,
    budgeted: bool,
    procfs: &Path,
    lock_metadata: impl FnOnce(&File) -> std::io::Result<Metadata>,
) -> Result<StoreWriteGuard> {
    let key = lock_key(root);
    let reentrant = HELD.with(|held| {
        let mut held = held.borrow_mut();
        match held.get_mut(&key) {
            Some(n) if *n > 0 => {
                *n += 1;
                true
            }
            _ => false,
        }
    });
    if reentrant {
        return Ok(StoreWriteGuard { key, file: None });
    }
    // trace:TASK-1930 | ai:agy — enforce A1 lock order: never acquire
    // store_write_lock while already holding blocks.lock on this thread.
    if crate::node::dispense_lock_held() {
        anyhow::bail!(
            "A1 lock-order violation: refusing to acquire store write lock {} while already \
             holding blocks.lock; acquire with_store_write_lock before BlockRegistry::with_dispense_lock",
            root.display()
        );
    }

    // The mailbox Lifecycle lock is a leaf: nothing is acquired under it.
    // trace:STORY-1843 | ai:claude
    #[cfg(unix)]
    if crate::mailbox_lifecycle::lifecycle_lock_held() {
        anyhow::bail!(
            "lock-order violation: refusing to acquire store write lock {} while holding \
             the mailbox lifecycle lock",
            root.display()
        );
    }

    let dir = root.join(".aida");
    std::fs::create_dir_all(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    let path = dir.join(STORE_WRITE_LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("Failed to open store write lock {}", path.display()))?;

    let start = Instant::now();
    let mut recorded_contention = false;
    let mut notice = crate::io_pressure::LockWaitNotice::new();
    let mut waits = 0u32;
    let mut cache_probe: Option<Receiver<_>> = None;
    let mut holder_probe: Option<Receiver<Option<String>>> = None;
    let mut recorded_description = None;
    loop {
        use fs2::FileExt;
        match file.try_lock_exclusive() {
            Ok(()) => break,
            Err(e) if crate::file_lock::is_lock_contended(&e) => {
                if !recorded_contention {
                    recorded_contention = true;
                    CONTENDED_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    {
                        let mut map = CONTENDED_BY_STORE.lock().unwrap_or_else(|p| p.into_inner());
                        *map.get_or_insert_with(HashMap::new)
                            .entry(key.clone())
                            .or_insert(0) += 1;
                    }
                    // The cross-process team test executes the unit-test binary;
                    // production builds must never consume this path.
                    // trace:TASK-1981 | ai:codex
                    #[cfg(test)]
                    if let Some(signal_path) =
                        std::env::var_os("AIDA_TEST_STORE_LOCK_CONTENDED_FILE")
                    {
                        let _ = std::fs::write(signal_path, "contended");
                    }
                }
                if let Some(probe) = &holder_probe {
                    match probe.try_recv() {
                        Ok(description) => {
                            recorded_description = description;
                            holder_probe = None;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => holder_probe = None,
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                }
                if start.elapsed() >= limit {
                    // trace:TASK-3223 | ai:codex — bounded service admission
                    if budgeted {
                        return Err(anyhow::anyhow!(HOLDER_UNAVAILABLE).context("Busy"));
                    }
                    // fstat and the sidecar can stall. With fail-fast armed,
                    // consume only a completed background observation.
                    // trace:TASK-3723 TASK-3855 | ai:codex
                    let description = if deadline.is_some() {
                        recorded_description.unwrap_or_else(|| HOLDER_UNAVAILABLE.into())
                    } else {
                        let meta = lock_metadata(&file).ok();
                        describe_observed_holder(
                            procfs,
                            meta.as_ref(),
                            || std::fs::read_to_string(procfs.join("locks")).ok(),
                            || recorded_holder(root),
                        )
                    };
                    // On a saturated disk the holder is waiting on the device,
                    // not stuck: say so. trace:BUG-HOME-041 | ai:claude
                    if let Some(disk) = crate::io_pressure::observe_disk_saturation(None) {
                        anyhow::bail!(
                            "Timed out after {}s waiting for the store write lock {} ({}): {}.",
                            limit.as_secs(),
                            path.display(),
                            description,
                            disk.describe()
                        );
                    }
                    anyhow::bail!(
                        "Timed out after {}s waiting for the store write lock {} ({}). \
                         Another AIDA command is writing the store; retry when it finishes.",
                        limit.as_secs(),
                        path.display(),
                        description
                    );
                }
                if deadline.is_some() && !budgeted && holder_probe.is_none() && waits % 50 == 0 {
                    holder_probe = Some(probe_recorded_holder(root.into(), procfs.into()));
                }
                // trace:BUG-HOME-041 | ai:claude
                notice.tick("store write lock", || None);
                let cached = cache_probe.as_ref().and_then(|rx| rx.try_recv().ok());
                // Refresh evidence about once a second, checking for ready results each tick.
                if waits % 50 == 0 || cached.is_some() {
                    if let Some(blocked) = crate::io_pressure::give_up_lock_wait(
                        deadline,
                        std::time::SystemTime::now(),
                        || {
                            if cached.is_some() {
                                return cached;
                            }
                            if let Some(disk) = crate::io_pressure::observe_disk_saturation(None) {
                                return Some(crate::io_pressure::BlockedHolder::Disk(disk));
                            }
                            cache_probe = Some(probe_blocked_cache_holder(root.to_path_buf()));
                            None
                        },
                    ) {
                        anyhow::bail!(
                            "Gave up waiting for the store write lock {} at the {}s fail-fast \
                             deadline: {} ({}). Retry when IO pressure drops.",
                            path.display(),
                            crate::io_pressure::FAIL_FAST_LOCK_BUDGET.as_secs(),
                            blocked.describe(),
                            HOLDER_UNAVAILABLE
                        );
                    }
                }
                waits += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to acquire store write lock {}", path.display())
                })
            }
        }
    }

    let acquired_at = Instant::now();
    // Check before redo recovery can change canonical files. Re-entry above
    // keeps transactions free to finish a merge they started under this lock.
    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-018 | ai:codex
    if let Some(issue) = crate::git_ops::store_merge_issue(root)? {
        anyhow::bail!("Refusing AIDA store write. Nothing was written. {issue}");
    }
    ensure_lock_excluded(root);
    let _ = record_holder(root);
    HELD.with(|held| held.borrow_mut().insert(key.clone(), 1));
    #[cfg(unix)] // trace:BUG-2840 | ai:claude
    HELD_FD.with(|fds| {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        fds.borrow_mut().insert(key.clone(), fd)
    });
    let guard = StoreWriteGuard {
        key,
        file: Some((file, acquired_at)),
    };
    super::redo::recover(root)?;
    Ok(guard)
}

// trace:TASK-1526 | ai:codex
pub(super) fn holding_write() -> bool {
    HELD.with(|held| !held.borrow().is_empty())
}

impl StoreWriteGuard {
    /// True for the guard that owns the file lock (the outermost acquisition
    /// on this thread), false for a re-entrant level.
    // trace:TASK-1717 | ai:claude
    pub(crate) fn is_outermost(&self) -> bool {
        self.file.is_some()
    }
}

/// Run `f` as one store-writer transaction: take the store write lock for the
/// git store at `root`, check that the store is safe to write while holding
/// it, then run `f` and release on return. Everything a caller does inside
/// `f` (reading the branch, index, HEAD or canonical files, staging,
/// committing, rebasing and its own cleanup) is serialized with every other
/// writer of the same store, including `GitBackend`'s spec and queue writes.
///
/// The lock is the one `GitBackend` uses (same file, same canonical root,
/// re-entrant on this thread), so `f` may call backend writers or nest this
/// function. It is not handed to child processes: the lock file is opened
/// close-on-exec, so a hook or `git` child neither holds nor inherits it.
/// One exception: a store pull's publication (`update-index --refresh`,
/// `update-ref --stdin`, `read-tree -m -u` on the live store, started only
/// through the hardened store `git` builder) inherits a copy of it, so no
/// writer starts while one of those children still changes the live store,
/// even after AIDA itself is killed ([`held_store_write_lock`]).
/// Do not run network pushes, forge calls or cache refreshes inside `f`.
///
/// Before `f` changes anything, the outermost holder also refuses a hook
/// profile git would run inside the transaction that can call back into an
/// `aida` writer (see `git_ops::ensure_store_hooks_supported`): such a hook
/// would wait on this lock forever.
// trace:TASK-1717 | ai:claude
pub fn with_store_write_lock<T>(root: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let guard = acquire(root)?;
    // A refused host hook profile is not a detached/missing repository.
    // Validate it before state probes so its plain-language refusal survives.
    // trace:BUG-1929 | ai:codex
    if guard.is_outermost() {
        crate::git_ops::ensure_store_hooks_supported(root)?;
    }
    crate::git_ops::ensure_store_write_safe(root)?;
    f()
}

/// Explicit mediated admission budget, without process-global environment changes.
// trace:TASK-3223 | ai:codex
pub fn with_store_write_lock_bounded<T>(root: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let guard = acquire_until(
        root,
        None,
        Duration::from_secs(5),
        true,
        Path::new("/proc"),
        File::metadata,
    )?;
    if guard.is_outermost() {
        crate::git_ops::ensure_store_hooks_supported(root)?;
    }
    crate::git_ops::ensure_store_write_safe(root)?;
    f()
}

/// The store write lock held for a caller-scoped span, with the shared WORK
/// transport admission entered first when this clone is enrolled (admission
/// must precede the store and counter locks). Dropping it releases the lock,
/// then the admission. A multi-step writer (dispense an ID, save its object,
/// hand the ID back on a refused save) holds it so no other writer runs in
/// between; nested writers re-enter both.
// trace:BUG-2420 | ai:claude
#[must_use = "the store write lock is released when the hold is dropped"]
pub struct StoreWriteHold {
    _store: StoreWriteGuard,
    #[cfg(unix)]
    _admission: crate::transport_policy::Admission,
}

/// Enter WORK admission (when enrolled), then take the store write lock for
/// `root`, keeping both until the returned hold drops. Same checks as
/// [`with_store_write_lock`].
// trace:BUG-2420 | ai:claude
pub fn hold_store_write(root: &Path) -> Result<StoreWriteHold> {
    #[cfg(unix)]
    let admission = crate::transport_policy::Admission::enter(root)?;
    let guard = acquire(root)?;
    if guard.is_outermost() {
        crate::git_ops::ensure_store_hooks_supported(root)?;
    }
    crate::git_ops::ensure_store_write_safe(root)?;
    Ok(StoreWriteHold {
        _store: guard,
        #[cfg(unix)]
        _admission: admission,
    })
}

/// Whether this thread holds the store write lock for `root`.
// trace:TASK-1717 | ai:claude
pub fn store_write_lock_held(root: &Path) -> bool {
    let key = lock_key(root);
    HELD.with(|held| held.borrow().get(&key).is_some_and(|n| *n > 0))
}

/// A new close-on-exec descriptor of the store write lock this thread holds
/// for `root`, for store-pull publication only (see [`with_store_write_lock`]).
// trace:BUG-2840 | ai:claude
#[cfg(unix)]
pub(crate) fn held_store_write_lock(root: &Path) -> Result<File> {
    let fd = HELD_FD.with(|fds| fds.borrow().get(&lock_key(root)).copied());
    let fd = fd.context("this thread does not hold the store write lock")?;
    // SAFETY: HELD_FD names the fd only while this thread's outermost guard owns its File.
    let held = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    Ok(File::from(held.try_clone_to_owned()?))
}

/// Whether this thread holds the store write lock for any store.
// trace:TASK-1717 | ai:claude
pub fn any_store_write_lock_held() -> bool {
    holding_write()
}

/// Path of the store write lock file for the store rooted at `root`.
// trace:TASK-1717 | ai:claude
pub fn store_write_lock_path(root: &Path) -> PathBuf {
    root.join(".aida").join(STORE_WRITE_LOCK_FILE)
}

/// Whether this thread currently holds the store write lock for `root`.
#[cfg(test)]
pub(crate) fn held_by_this_thread(root: &Path) -> bool {
    store_write_lock_held(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn lock_is_reentrant_on_one_thread() {
        let dir = tempfile::tempdir().unwrap();
        let outer = acquire(dir.path()).unwrap();
        {
            let _inner = acquire(dir.path()).unwrap();
            assert!(held_by_this_thread(dir.path()));
        }
        assert!(held_by_this_thread(dir.path()));
        drop(outer);
        assert!(!held_by_this_thread(dir.path()));
    }

    // trace:BUG-2861 | ai:codex
    #[test]
    fn bug2861_hold_warning_reports_one_outermost_release() {
        let dir = tempfile::tempdir().unwrap();
        const FIXTURE: &str = "AIDA_TEST_BUG2861_LOCK_ROOT";
        let env = crate::exec_context::Environment::capture();
        if let Some(root) = env.get(FIXTURE) {
            let root = Path::new(root);
            set_store_writer_operation("add", None);
            let outer = acquire(root).unwrap();
            drop(acquire(root).unwrap());
            std::thread::sleep(Duration::from_millis(2));
            drop(outer);
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "db::store_lock::tests::bug2861_hold_warning_reports_one_outermost_release",
            ])
            .env(FIXTURE, dir.path())
            .env("AIDA_STORE_LOCK_WARN_SECS", "0")
            .output()
            .unwrap();
        assert!(output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.matches("warning: store write lock held ").count(),
            1,
            "{stderr}"
        );
        assert!(stderr.contains(" ms by aida add (pid "), "{stderr}");
    }

    // trace:BUG-1677 | ai:claude — the store is a linked worktree of the
    // project repo, so its `info/exclude` is the project's shared one. Taking
    // the store lock may add the anchored `.aida/*.lock` there and nothing
    // else: a legitimate `*.tmp.*` file in the project must stay visible.
    #[test]
    fn bug_1677_acquire_never_hides_project_files_through_the_shared_exclude() {
        use std::process::Command;
        fn git(cwd: &Path, args: &[&str]) -> std::process::Output {
            crate::test_git::git_command()
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap_or_else(|e| panic!("git {args:?} in {}: {e}", cwd.display()))
        }
        fn git_ok(cwd: &Path, args: &[&str]) -> String {
            let out = git(cwd, args);
            assert!(
                out.status.success(),
                "git {args:?} failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        git_ok(&project, &["init", "-q", "-b", "main"]);
        git_ok(&project, &["config", "user.email", "aida@example.invalid"]);
        git_ok(&project, &["config", "user.name", "AIDA Test"]);
        std::fs::write(project.join("README.md"), "seed\n").unwrap();
        git_ok(&project, &["add", "-A"]);
        git_ok(&project, &["commit", "-qm", "seed"]);
        // The store as `aida init` attaches it: a linked worktree on an
        // orphan branch, whose .gitignore carries the bare `*.lock` line
        // (not `.aida/*.lock`), so the exclude fallback really runs.
        let store = project.join(".aida-store");
        git_ok(
            &project,
            &["worktree", "add", "-q", "--detach", store.to_str().unwrap()],
        );
        git_ok(&store, &["checkout", "-q", "--orphan", "aida-store"]);
        std::fs::write(
            store.join(".gitignore"),
            "# Node-local state\n.aida/\n*.lock\n",
        )
        .unwrap();

        let guard = acquire(&store).unwrap();
        drop(guard);

        // The project's own files are untouched by the store lock.
        std::fs::write(project.join("notes.tmp.txt"), "keep me\n").unwrap();
        let check = git(&project, &["check-ignore", "-q", "notes.tmp.txt"]);
        assert!(
            !check.status.success(),
            "notes.tmp.txt in the project worktree must not be ignored"
        );
        // The lock exclusion itself still lands, anchored to `.aida/`.
        let exclude = git_ok(&store, &["rev-parse", "--git-path", "info/exclude"]);
        let exclude = if Path::new(&exclude).is_absolute() {
            PathBuf::from(exclude)
        } else {
            store.join(exclude)
        };
        let exclude = std::fs::read_to_string(&exclude).unwrap_or_default();
        assert!(
            exclude.lines().any(|l| l.trim() == ".aida/*.lock"),
            "{exclude}"
        );
        assert!(
            !exclude.lines().any(|l| l.trim().contains("tmp")),
            "no staging-file pattern may reach the shared exclude: {exclude}"
        );
    }

    // BUG-HOME-041: a store-lock wait past its fail-fast deadline, with the
    // cache held by a writer in another PID namespace, gives up at once with
    // the IO-pressure message instead of waiting out the 120 s timeout.
    // trace:BUG-HOME-041 | ai:claude
    #[test]
    fn bug_home_041_store_lock_wait_gives_up_at_the_fail_fast_deadline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        let root = dir.path().join(".aida-store");
        std::fs::create_dir_all(&root).unwrap();
        let lock_info = super::super::cache_lock::cache_lock_info_path(
            &crate::CachedGitBackend::default_cache_path(&root),
        );
        // The lock-info sidecar lives in the cache directory, which a fresh
        // project has not created yet.
        std::fs::create_dir_all(lock_info.parent().unwrap()).unwrap();
        let seen = (chrono::Utc::now() - chrono::Duration::hours(10)).to_rfc3339();
        let info = super::super::cache_lock::CacheLockInfo {
            pid: 19,
            pid_ns: Some("not-a-local-ns".into()),
            command: "aida cache refresh --worker".into(),
            started_at: seen.clone(),
            heartbeat_at: Some(seen),
            ..Default::default()
        };
        std::fs::write(&lock_info, serde_json::to_string(&info).unwrap()).unwrap();

        let _held = acquire(&root).unwrap();
        let r2 = root.clone();
        let started = Instant::now();
        let err = std::thread::spawn(move || {
            let read_metadata = |_: &File| panic!("read lock metadata");
            acquire_until(
                &r2,
                Some(std::time::UNIX_EPOCH),
                Duration::from_secs(120),
                false,
                Path::new("/proc"),
                read_metadata,
            )
            .map(|_| ())
        })
        .join()
        .unwrap()
        .expect_err("a blocked holder past the deadline gives up");
        assert!(started.elapsed() < Duration::from_secs(1));
        let text = err.to_string();
        assert!(text.contains("fail-fast deadline"), "{text}");
        assert!(text.contains("another PID namespace"), "{text}");
        assert!(text.contains("Retry when IO pressure drops"), "{text}");
    }

    // trace:TASK-3723 | ai:codex
    #[test]
    fn expired_admission_budget_returns_busy_without_reading_lock_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let _held = acquire(dir.path()).unwrap();
        let root = dir.path().to_owned();
        let err = std::thread::spawn(move || {
            let read_metadata = |_: &File| panic!("read lock metadata");
            acquire_until(
                &root,
                None,
                Duration::ZERO,
                true,
                Path::new("/proc"),
                read_metadata,
            )
            .map(|_| ())
        })
        .join()
        .unwrap()
        .unwrap_err();
        assert_eq!(err.to_string(), "Busy");
    }

    #[test]
    fn lock_excludes_another_thread_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let guard = acquire(&root).unwrap();
        let (tx, rx) = mpsc::channel();
        let r2 = root.clone();
        let handle = std::thread::spawn(move || {
            let _g = acquire(&r2).unwrap();
            tx.send(Instant::now()).unwrap();
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            rx.try_recv().is_err(),
            "second thread must block while the lock is held"
        );
        let released = Instant::now();
        drop(guard);
        let acquired = rx.recv().unwrap();
        handle.join().unwrap();
        assert!(acquired >= released);
    }

    // trace:TASK-1717 | ai:claude
    #[test]
    fn task_1717_closure_nests_and_excludes_other_threads_until_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let r2 = root.clone();
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let entered2 = entered.clone();
        let other = std::thread::spawn(move || {
            entered2.wait();
            with_store_write_lock(&r2, || {
                tx.send(Instant::now()).unwrap();
                Ok(())
            })
            .unwrap();
        });
        let released = with_store_write_lock(&root, || {
            // Same-thread nesting works and keeps the outer hold.
            with_store_write_lock(&root, || {
                assert!(store_write_lock_held(&root));
                Ok(())
            })?;
            assert!(store_write_lock_held(&root));
            entered.wait();
            std::thread::sleep(Duration::from_millis(200));
            assert!(rx.try_recv().is_err(), "another thread waits");
            Ok(Instant::now())
        })
        .unwrap();
        assert!(!store_write_lock_held(&root));
        let acquired = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        other.join().unwrap();
        assert!(acquired >= released);
    }

    // trace:TASK-1717 | ai:claude — a symlinked path to the store names the
    // same lock (same file, same inode), and a different store does not wait.
    #[cfg(unix)]
    #[test]
    fn task_1717_symlinked_root_shares_the_lock_and_other_stores_do_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        std::fs::create_dir_all(&root).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let guard = acquire(&root).unwrap();
        {
            use std::os::unix::fs::MetadataExt;
            let a = std::fs::metadata(store_write_lock_path(&root)).unwrap();
            let b = std::fs::metadata(store_write_lock_path(&link)).unwrap();
            assert_eq!(a.ino(), b.ino());
        }
        let (tx, rx) = mpsc::channel();
        let l2 = link.clone();
        let o2 = other.clone();
        let handle = std::thread::spawn(move || {
            with_store_write_lock(&o2, || Ok(())).unwrap();
            tx.send("other").unwrap();
            with_store_write_lock(&l2, || Ok(())).unwrap();
            tx.send("link").unwrap();
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap(), "other");
        std::thread::sleep(Duration::from_millis(200));
        assert!(rx.try_recv().is_err(), "the symlinked path waits");
        drop(guard);
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap(), "link");
        handle.join().unwrap();
    }

    // trace:TASK-1717 | ai:claude — the safety check runs after the lock is
    // taken, and the closure never runs on an unsafe store.
    #[test]
    fn task_1717_closure_refuses_a_store_mid_rebase_without_running() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(crate::test_git::git_command()
            .current_dir(root)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        std::fs::create_dir_all(root.join(".git").join("rebase-merge")).unwrap();
        let mut ran = false;
        let err = with_store_write_lock(root, || {
            ran = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!ran);
        assert!(err.to_string().contains("rebase in progress"), "{err:#}");
        assert!(!store_write_lock_held(root), "released on refusal");
    }

    // trace:TASK-1930 | ai:agy — A1 lock-order enforcement: acquiring
    // store_write_lock while already holding blocks.lock (without having
    // acquired store_write_lock first) is refused as an A1 violation, while
    // store_write_lock -> blocks.lock (including re-entrant store_write_lock
    // inside) succeeds.
    #[test]
    fn task_1930_a1_refuses_store_write_lock_inside_dispense_lock_and_allows_store_then_dispense() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(Command::new("git")
            .current_dir(root)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        let blocks_path = root.join("registry").join("blocks.yaml");

        // Inverted order (blocks.lock -> store_write_lock) MUST be refused.
        let inverted_err = crate::BlockRegistry::with_dispense_lock(&blocks_path, || {
            with_store_write_lock(root, || Ok(()))
        })
        .unwrap_err();
        assert!(
            inverted_err.to_string().contains("A1 lock-order violation"),
            "expected A1 lock-order refusal, got: {inverted_err:#}"
        );

        // Canonical order (store_write_lock -> blocks.lock, plus re-entrant
        // store_write_lock inside) MUST succeed.
        with_store_write_lock(root, || {
            crate::BlockRegistry::with_dispense_lock(&blocks_path, || {
                with_store_write_lock(root, || Ok(()))
            })
        })
        .unwrap();
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
#[test]
// trace:BUG-2740.AC2 | ai:codex
// trace:TASK-3723 | ai:codex
fn bug_2740_reused_pid_and_holder_change() {
    let root = tempfile::tempdir().unwrap();
    let guard = acquire(root.path()).unwrap();
    let (file, _) = guard.file.as_ref().unwrap();
    let meta = file.metadata().unwrap();
    let mut record = recorded_holder(root.path()).unwrap();
    let pid = record.pid;
    let start = record.identity.pid_start_time.unwrap();
    let device = format!(
        "{:x}:{:x}:{}",
        libc::major(meta.dev()),
        libc::minor(meta.dev()),
        meta.ino()
    );
    let row = format!("1: FLOCK ADVISORY WRITE {pid} {device} 0 EOF");
    record.operation = Some("aida add".into());
    let describe = |rows: String| {
        describe_observed_holder(
            Path::new("/proc"),
            Some(&meta),
            || Some(rows.clone()),
            // The sidecar read refuses a symlink, and attribution checks identity.
            || recorded_holder(root.path()),
        )
    };
    std::fs::remove_file(holder_path(root.path())).unwrap();
    std::os::unix::fs::symlink("missing", holder_path(root.path())).unwrap();
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap();
    let name = comm.strip_suffix('\n').unwrap();
    assert_eq!(
        describe(row.clone()),
        format!("holder pid={pid} starttime={start} command={name:?}; operation unknown")
    );
    persist_holder(root.path(), &record).unwrap();
    assert_eq!(
        describe(String::new()),
        format!(
            "unconfirmed holder: recorded writer pid={pid} command={name:?}; operation=aida add"
        )
    );
    // A confirmed holder names its recorded operation. trace:BUG-2824 | ai:claude
    assert_eq!(
        describe(row.clone()),
        format!("holder pid={pid} starttime={start} command={name:?}; operation=aida add")
    );
    record.identity.pid_start_time = Some(start + 1);
    persist_holder(root.path(), &record).unwrap();
    assert_eq!(
        describe(String::new()),
        "holder unavailable; operation unknown"
    );

    let replacement = format!("1: FLOCK ADVISORY WRITE {} {device} 0 EOF", pid + 1);
    let mut scans = [String::new(), row, replacement].into_iter();
    assert_eq!(
        describe_observed_holder(Path::new("/proc"), Some(&meta), || scans.next(), || None),
        format!("holder pid={pid}: holder changed; operation unknown"),
    );
    let description = describe_observed_holder(
        Path::new("/proc"),
        Some(&meta),
        || Some(String::new()),
        || None,
    );
    assert_eq!(description, "holder unavailable; operation unknown");
    drop(guard);
    assert!(!holder_path(root.path()).exists());
}

#[cfg(test)]
mod holder_diagnostics_tests {
    use super::*;
    use crate::process_probe::{fixture::FakeProc, INITIAL_PID_NAMESPACE_INODE};
    use std::fs;
    use std::os::unix::fs::symlink;

    fn namespace(procfs: &Path, pid: u32, inode: u64) {
        let ns = procfs.join(pid.to_string()).join("ns");
        fs::create_dir_all(&ns).unwrap();
        symlink(format!("pid:[{inode}]"), ns.join("pid")).unwrap();
    }

    fn lock_row(meta: &Metadata, pid: u32) -> String {
        format!(
            "1: FLOCK ADVISORY WRITE {pid} {:x}:{:x}:{} 0 EOF",
            libc::major(meta.dev()),
            libc::minor(meta.dev()),
            meta.ino()
        )
    }

    #[test]
    // trace:TASK-3855 trace:TASK-b6b1278890774ef993d2ebc327862470-1291.AC1 | ai:codex
    fn reports_holder_across_pid_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let host = FakeProc::new(&dir.path().join("host"), "boot-a");
        let lane = FakeProc::new(&dir.path().join("lane"), "boot-a");
        let host_ns = INITIAL_PID_NAMESPACE_INODE;
        let lane_ns = host_ns + 42;
        host.add(10, 1, "host", 'S', 100, &["/usr/bin/host-writer"]);
        host.add(
            41,
            10,
            "lane",
            'S',
            200,
            &["/usr/bin/lane-writer --token secret-fixture"],
        );
        lane.add(10, 1, "lane", 'S', 200, &["/usr/bin/lane-writer"]);
        namespace(&host.root, 10, host_ns);
        namespace(&host.root, 41, lane_ns);
        fs::write(host.root.join("41/comm"), "lane-writer\n").unwrap();
        namespace(&lane.root, 10, lane_ns);
        symlink("10", host.root.join("self")).unwrap();
        symlink("10", lane.root.join("self")).unwrap();

        let meta = tempfile::tempfile().unwrap().metadata().unwrap();
        assert_eq!(
            describe_observed_holder(
                &host.root,
                Some(&meta),
                || Some(lock_row(&meta, 41)),
                || None
            ),
            "holder pid=41 starttime=200 command=\"lane-writer\"; operation unknown"
        );
        // The host writer's PID is hidden in the lane. The same number names
        // a different process there and must never supply a command label.
        let host_writer = HolderRecord {
            pid: 10,
            operation: Some("aida add".into()),
            identity: DiagnosticProcessIdentity::capture(&host.root, Some(10)),
        };
        fs::create_dir(dir.path().join(".aida")).unwrap();
        persist_holder(dir.path(), &host_writer).unwrap();
        let describe = || {
            describe_observed_holder(
                &lane.root,
                Some(&meta),
                || Some(String::new()),
                || recorded_holder(dir.path()),
            )
        };
        let unverified = format!(
            "{HOLDER_UNAVAILABLE}; last recorded holder in another PID namespace: {host_ns} (current holder unverified)"
        );
        assert_eq!(describe(), unverified);

        // The old host writer dies. A sibling writer now holds the flock and
        // is also invisible to the lane. The same-boot sidecar remains.
        host.remove(10);
        host.add(51, 1, "sibling", 'S', 300, &[]);
        namespace(&host.root, 51, lane_ns + 1);
        fs::write(host.root.join("51/comm"), "sibling\n").unwrap();
        assert_eq!(
            describe_observed_holder(
                &host.root,
                Some(&meta),
                || Some(lock_row(&meta, 51)),
                || recorded_holder(dir.path()),
            ),
            "holder pid=51 starttime=300 command=\"sibling\"; operation unknown"
        );
        assert_eq!(describe(), unverified);
        lane.set_boot_id("boot-b");
        assert_eq!(describe(), HOLDER_UNAVAILABLE);
    }

    #[test]
    // trace:TASK-3855 trace:TASK-b6b1278890774ef993d2ebc327862470-1291.AC2 | ai:codex
    fn falls_back_when_holder_cmdline_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let procfs = FakeProc::new(dir.path(), "boot-a");
        let pid = 42;
        procfs.add(
            pid,
            1,
            "worker",
            'S',
            100,
            &["/usr/bin/worker", "hidden-arg"],
        );
        namespace(&procfs.root, pid, INITIAL_PID_NAMESPACE_INODE);
        symlink(pid.to_string(), procfs.root.join("self")).unwrap();
        let process = procfs.root.join(pid.to_string());
        fs::remove_file(process.join("cmdline")).unwrap();
        // Reading a directory as cmdline fails even for a privileged test runner.
        fs::create_dir(process.join("cmdline")).unwrap();
        fs::write(process.join("comm"), "worker\nname\n").unwrap();
        symlink("/usr/bin/worker-exe", process.join("exe")).unwrap();

        let meta = tempfile::tempfile().unwrap().metadata().unwrap();
        let describe = || {
            describe_observed_holder(
                &procfs.root,
                Some(&meta),
                || Some(lock_row(&meta, pid)),
                || None,
            )
        };
        assert_eq!(
            describe(),
            "holder pid=42 starttime=100 command=\"worker\\nname\"; operation unknown"
        );
        let describe_sidecar = || {
            describe_observed_holder(
                &procfs.root,
                Some(&meta),
                || None,
                || {
                    Some(HolderRecord {
                        pid,
                        operation: Some("aida add".into()),
                        identity: DiagnosticProcessIdentity::capture(&procfs.root, Some(pid)),
                    })
                },
            )
        };
        assert_eq!(
            describe_sidecar(),
            "unconfirmed holder: recorded writer pid=42 command=\"worker\\nname\"; operation=aida add"
        );
        fs::remove_file(process.join("comm")).unwrap();
        assert_eq!(
            describe(),
            "holder pid=42 starttime=100 command=\"worker-exe\"; operation unknown"
        );
        assert_eq!(
            describe_sidecar(),
            "unconfirmed holder: recorded writer pid=42 command=\"worker-exe\"; operation=aida add"
        );
        fs::remove_file(process.join("exe")).unwrap();
        assert_eq!(
            describe(),
            "holder pid=42: holder unavailable; operation unknown"
        );
        assert_eq!(
            describe_sidecar(),
            "unconfirmed holder: recorded writer pid=42 holder unavailable; operation=aida add"
        );
    }

    #[test]
    // trace:TASK-3855 trace:TASK-b6b1278890774ef993d2ebc327862470-1291.AC1 | ai:codex
    fn armed_store_timeout_reports_foreign_record_without_reading_lock_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let lane = FakeProc::new(&root.join("proc"), "boot-a");
        let host_ns = INITIAL_PID_NAMESPACE_INODE;
        lane.add(1, 0, "lane", 'S', 100, &[]);
        namespace(&lane.root, 1, host_ns + 1);
        symlink("1", lane.root.join("self")).unwrap();

        let _held = acquire(root).unwrap();
        persist_holder(
            root,
            &HolderRecord {
                pid: 420,
                operation: Some("aida add".into()),
                identity: DiagnosticProcessIdentity {
                    pid_start_time: Some(500),
                    pid_namespace: Some(host_ns),
                    boot_id: Some("boot-a".into()),
                },
            },
        )
        .unwrap();

        // rel add arms this deadline, but with no IO-pressure refusal the
        // contender reaches the ordinary timeout first.
        let err = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    acquire_until(
                        root,
                        Some(
                            std::time::SystemTime::now()
                                + crate::io_pressure::FAIL_FAST_LOCK_BUDGET,
                        ),
                        Duration::from_millis(1250),
                        false,
                        &lane.root,
                        |_| panic!("read lock metadata"),
                    )
                    .map(|_| ())
                    .unwrap_err()
                })
                .join()
                .unwrap()
        });
        let message = err.to_string();
        assert!(message.contains("Timed out"), "{message}");
        assert!(
            message.contains(&format!(
                "last recorded holder in another PID namespace: {host_ns}"
            )),
            "{message}"
        );
    }
}
