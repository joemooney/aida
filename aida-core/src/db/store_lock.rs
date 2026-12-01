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
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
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
    file: Option<File>,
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
        if let Some(file) = self.file.take() {
            use fs2::FileExt;
            let _ = std::fs::remove_file(holder_path(&self.key));
            let _ = FileExt::unlock(&file);
            drop(file);
            // Canonical permits dropped inside the transaction release now,
            // outside every Store-held region. trace:STORY-1843 | ai:claude
            crate::mailbox_lifecycle::release_deferred_permits();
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

/// Diagnostic only. Match the open file's device and inode, skipping queued
/// waiters. A holder can exit or be invisible in this PID namespace.
// trace:BUG-2740 | ai:codex
fn holder_description(root: &Path, file: &File) -> String {
    describe_observed_holder(root, file, || std::fs::read_to_string("/proc/locks").ok())
}

fn describe_observed_holder(
    root: &Path,
    file: &File,
    mut locks: impl FnMut() -> Option<String>,
) -> String {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = file.metadata() else {
        return "holder unavailable".into();
    };
    let pids = crate::file_lock::scan_lock_rows(|| {
        let locks = locks()?;
        Some(crate::file_lock::flock_holders(
            &locks,
            meta.dev(),
            meta.ino(),
        ))
    });
    let record = recorded_holder(root);
    if pids.is_empty() {
        return record.map_or_else(
            || "holder unavailable".into(),
            |record| format!("holder unavailable; {}", record.unverified_description()),
        );
    }
    pids.into_iter()
        .map(|pid| {
            let live = live_command(pid);
            let identity = (live.is_none() && record.as_ref().is_some_and(|r| r.pid == pid))
                .then(|| DiagnosticProcessIdentity::capture(Some(pid), pid));
            describe_pid(pid, live, identity.as_ref(), record.as_ref())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe_pid(
    pid: u32,
    live: Option<String>,
    identity: Option<&DiagnosticProcessIdentity>,
    record: Option<&HolderRecord>,
) -> String {
    if let Some(command) = live {
        return format!("holder pid={pid} command={command}");
    }
    let unavailable = format!("holder pid={pid} command=<unavailable>");
    let Some(record) = record else {
        return unavailable;
    };
    if pid == record.pid && identity.is_some_and(|live| live.matches(&record.identity)) {
        return format!("holder pid={pid} command={}", record.command);
    }
    format!("{unavailable}; {}", record.unverified_description())
}

// Options from aida-cmdkit's GlobalArgs. Root-only options precede the first
// subcommand. Consume opaque values even when they resemble command words.
fn next_command_word<'a>(
    args: &mut impl Iterator<Item = &'a [u8]>,
    at_root: bool,
) -> Option<&'a [u8]> {
    loop {
        let arg = args.next()?;
        let (flag, inline) = match arg.iter().position(|&b| b == b'=') {
            Some(eq) => (&arg[..eq], true),
            None => (arg, false),
        };
        match flag {
            b"--canonical-ids" if !inline => continue,
            b"--asciinema" | b"--path" if at_root && !inline => continue,
            b"--format" => {}
            b"--file" | b"--project" | b"-p" | b"--server" | b"-s" | b"--cast-out"
            | b"--cast-title"
                if at_root => {}
            _ if at_root && arg.len() > 2 && (arg.starts_with(b"-p") || arg.starts_with(b"-s")) => {
                continue;
            }
            _ => return Some(arg),
        }
        if !inline && args.next()?.starts_with(b"-") {
            return Some(b"<redacted>");
        }
    }
}

// Only expose recognized words in their command positions. Arbitrary
// positionals can contain prompts, comment bodies and credentials.
fn command_summary(argv: &[u8]) -> Option<String> {
    let mut args = argv.strip_suffix(&[0]).unwrap_or(argv).split(|&b| b == 0);
    let program = std::str::from_utf8(args.next()?).ok()?;
    let program = Path::new(program).file_name()?.to_str()?;
    let mut command: String = program
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
        .take(256)
        .collect();
    if command.is_empty() {
        return None;
    }
    let has_redacted_args = if program == "aida" {
        loop {
            let Some(arg) = next_command_word(&mut args, command == "aida") else {
                break false;
            };
            let word = match (command.as_str(), arg) {
                ("aida", b"db") => " db",
                ("aida", b"queue") => " queue",
                ("aida", b"comment") => " comment",
                ("aida", b"cache") => " cache",
                ("aida", b"edit") => " edit",
                ("aida db", b"sync") => " sync",
                ("aida queue", b"work") => " work",
                ("aida comment", b"add") => " add",
                ("aida cache", b"refresh") => " refresh",
                ("aida db sync", b"--pull") => " --pull",
                _ => break true,
            };
            command.push_str(word);
        }
    } else {
        args.next().is_some()
    };
    if has_redacted_args && command.len() + " <redacted>".len() <= 256 {
        command.push_str(" <redacted>");
    }
    Some(command)
}

fn live_command(pid: u32) -> Option<String> {
    use std::io::Read;
    let mut args = Vec::new();
    File::open(format!("/proc/{pid}/cmdline"))
        .ok()?
        .take(4096)
        .read_to_end(&mut args)
        .ok()?;
    command_summary(&args)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct HolderRecord {
    pid: u32,
    command: String,
    #[serde(flatten)]
    identity: DiagnosticProcessIdentity,
}

impl HolderRecord {
    fn unverified_description(&self) -> String {
        format!(
            "unverified (recorded by an earlier writer) pid={} command={}",
            self.pid, self.command
        )
    }
}

// A killed writer can leave a record. Never use it for admission or reclamation.
fn holder_path(root: &Path) -> PathBuf {
    root.join(".aida/store-writer-info.lock")
}

fn record_holder(root: &Path) -> std::io::Result<()> {
    let pid = std::process::id();
    let proc_pid = std::fs::read_link("/proc/self")
        .ok()
        .and_then(|path| path.to_str()?.parse::<u32>().ok());
    persist_holder(
        root,
        &HolderRecord {
            pid,
            command: proc_pid
                .and_then(live_command)
                .unwrap_or_else(|| "<unavailable>".into()),
            identity: DiagnosticProcessIdentity::capture(proc_pid, pid),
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
        if record.command.len() > 256
            || !record
                .command
                .bytes()
                .all(|c| c.is_ascii_graphic() || c == b' ')
        {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(record)
    };
    read().ok()
}

/// Acquire the store write lock for the git store rooted at `root`.
// trace:BUG-1612 | ai:claude
pub(crate) fn acquire(root: &Path) -> Result<StoreWriteGuard> {
    acquire_until(root, crate::io_pressure::fail_fast_lock_deadline(), None)
}

/// [`acquire`] with the fail-fast deadline as a parameter: past `deadline`,
/// a wait whose holder is blocked (saturated disk, or a cache holder in
/// another PID namespace) gives up with the IO-pressure message instead of
/// running the full timeout. trace:BUG-HOME-041 | ai:claude
fn acquire_until(
    root: &Path,
    deadline: Option<std::time::SystemTime>,
    budget: Option<Duration>,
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
    ensure_lock_excluded(root);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("Failed to open store write lock {}", path.display()))?;

    let start = Instant::now();
    let limit = budget.unwrap_or_else(timeout);
    let mut recorded_contention = false;
    let mut notice = crate::io_pressure::LockWaitNotice::new();
    let mut waits = 0u32;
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
                if start.elapsed() >= limit {
                    // trace:TASK-3223 | ai:codex — bounded service admission
                    if budget.is_some() {
                        return Err(
                            anyhow::anyhow!(holder_description(root, &file)).context("Busy")
                        );
                    }
                    // On a saturated disk the holder is waiting on the device,
                    // not stuck: say so. trace:BUG-HOME-041 | ai:claude
                    if let Some(disk) = crate::io_pressure::observe_disk_saturation(None) {
                        anyhow::bail!(
                            "Timed out after {}s waiting for the store write lock {} ({}): {}.",
                            limit.as_secs(),
                            path.display(),
                            holder_description(root, &file),
                            disk.describe()
                        );
                    }
                    anyhow::bail!(
                        "Timed out after {}s waiting for the store write lock {} ({}). \
                         Another AIDA command is writing the store; retry when it finishes.",
                        limit.as_secs(),
                        path.display(),
                        holder_description(root, &file)
                    );
                }
                // trace:BUG-HOME-041 | ai:claude
                notice.tick("store write lock", || None);
                // Evidence is probed about once a second, starting at once.
                if waits % 50 == 0 {
                    if let Some(blocked) = crate::io_pressure::give_up_lock_wait(
                        deadline,
                        std::time::SystemTime::now(),
                        || {
                            super::cache_lock::blocked_lock_holder(
                                &super::cache_lock::cache_lock_info_path(
                                    &crate::CachedGitBackend::default_cache_path(root),
                                ),
                            )
                        },
                    ) {
                        anyhow::bail!(
                            "Gave up waiting for the store write lock {} at the {}s fail-fast \
                             deadline: {} ({}). Retry when IO pressure drops.",
                            path.display(),
                            crate::io_pressure::FAIL_FAST_LOCK_BUDGET.as_secs(),
                            blocked.describe(),
                            holder_description(root, &file)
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

    let _ = record_holder(root);
    HELD.with(|held| held.borrow_mut().insert(key.clone(), 1));
    let guard = StoreWriteGuard {
        key,
        file: Some(file),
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
    let guard = acquire_until(root, None, Some(Duration::from_secs(5)))?;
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

        let _held = acquire_until(&root, None, None).unwrap();
        let r2 = root.clone();
        let started = Instant::now();
        let err = std::thread::spawn(move || {
            acquire_until(&r2, Some(std::time::UNIX_EPOCH), None).map(|_| ())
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
#[test]
// trace:BUG-2740.AC2 | ai:codex
fn bug_2740_missed_scan_and_namespace_hidden_holder() {
    let mut scans = [vec![], vec![17]].into_iter();
    assert_eq!(crate::file_lock::scan_lock_rows(|| scans.next()), vec![17]);
    let root = tempfile::tempdir().unwrap();
    let guard = acquire(root.path()).unwrap();
    let record = recorded_holder(root.path()).unwrap();
    assert!(record.identity.pid_start_time.is_some());
    assert_eq!(
        record.identity.pid_namespace,
        crate::pid_observer::current_pid_namespace()
    );
    let description = describe_observed_holder(root.path(), guard.file.as_ref().unwrap(), || {
        Some(String::new())
    });
    assert!(
        description.contains(&format!(
            "unverified (recorded by an earlier writer) pid={} command=",
            std::process::id()
        )),
        "{description}"
    );
    drop(guard);
    assert!(!holder_path(root.path()).exists());
}

#[cfg(test)]
#[test]
fn bug_2740_private_argv_and_stale_holder_record() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".aida")).unwrap();
    for secret in [
        "--token\0private",
        "--key=private",
        "CREDENTIAL=private",
        "private comment",
    ] {
        let argv = format!("/bin/aida\0db\0sync\0{secret}\0");
        let command = command_summary(argv.as_bytes()).unwrap();
        assert_eq!(command, "aida db sync <redacted>");
        let identity = DiagnosticProcessIdentity {
            pid_start_time: Some(20),
            pid_namespace: Some(30),
            boot_id: Some("test-boot".into()),
        };
        persist_holder(
            root.path(),
            &HolderRecord {
                pid: 17,
                command,
                identity,
            },
        )
        .unwrap();
        assert!(!std::fs::read_to_string(holder_path(root.path()))
            .unwrap()
            .contains("private"));
        let record = recorded_holder(root.path()).unwrap();
        assert_eq!(
            describe_pid(17, None, Some(&record.identity), Some(&record)),
            "holder pid=17 command=aida db sync <redacted>"
        );
        assert_eq!(
            describe_pid(18, None, Some(&record.identity), Some(&record)),
            "holder pid=18 command=<unavailable>; unverified (recorded by an earlier writer) pid=17 command=aida db sync <redacted>"
        );
        for (start, namespace) in [(Some(21), Some(30)), (Some(20), Some(31)), (None, None)] {
            let observed = DiagnosticProcessIdentity {
                pid_start_time: start,
                pid_namespace: namespace,
                boot_id: Some("test-boot".into()),
            };
            assert_eq!(
                describe_pid(17, None, Some(&observed), Some(&record)),
                "holder pid=17 command=<unavailable>; unverified (recorded by an earlier writer) pid=17 command=aida db sync <redacted>"
            );
        }
    }
    let legacy: HolderRecord =
        serde_json::from_str(r#"{"pid":17,"command":"aida db sync"}"#).unwrap();
    assert_eq!(
        describe_pid(17, None, Some(&legacy.identity), Some(&legacy)),
        "holder pid=17 command=<unavailable>; unverified (recorded by an earlier writer) pid=17 command=aida db sync"
    );
    for (argv, expected) in [
        (
            b"aida\0--project\0db\0--format=json\0queue\0--canonical-ids\0work\0sync\0".as_slice(),
            "aida queue work <redacted>",
        ),
        (
            b"aida\0-pprivate\0-s=private\0--file\0private\0db\0sync\0--pull\0",
            "aida db sync --pull",
        ),
        (b"aida\0--\0db\0sync\0", "aida <redacted>"),
        (b"aida\0--unknown\0db\0sync\0", "aida <redacted>"),
    ] {
        assert_eq!(command_summary(argv).as_deref(), Some(expected));
    }
    assert_eq!(command_summary(&vec![b'x'; 300]).unwrap().len(), 256);
}
