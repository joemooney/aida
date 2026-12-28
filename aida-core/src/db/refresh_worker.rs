//! Detached cache refresh worker (STORY-1484 slice C, amendment A8).
//!
//! The worker is a separate `aida cache refresh --worker` process spawned from
//! `current_exe()` with EXPLICIT `--store`/`--cache` paths (never the cwd),
//! stdin null and both outputs appended to the `refresh.log` sidecar. It is
//! detached (setsid / DETACHED_PROCESS) so the requesting reader can exit; a
//! cgroup kill (systemd-run drain units) can still reap it, which the durable
//! request file covers — the next reader or schedule tick re-spawns.
// trace:TASK-1527 | ai:claude

use std::path::Path;
use std::time::Duration;

use anyhow::Result;

use super::cache_refresh::RefreshLock;
use super::cached_git_backend::CachedGitBackend;
use super::refresh_request;
use super::traits::DatabaseBackend as _;

/// Floor for the worker runtime cap.
pub const WORKER_CAP_FLOOR: Duration = Duration::from_secs(120);
/// How long a just-spawned worker polls for the refresh flock before
/// concluding another refresh owns the work. Covers the window where the
/// spawning reader has not yet dropped its own guard.
const WORKER_LOCK_PATIENCE: Duration = Duration::from_secs(3);

/// `max(120 s, 2x the last full rebuild)` (sketch; the floor covers a cache
/// that has never stamped a rebuild duration).
// trace:TASK-1527 | ai:claude
pub fn worker_runtime_cap(backend: &CachedGitBackend) -> Duration {
    let last = backend
        .cache()
        .last_full_rebuild_ms()
        .ok()
        .flatten()
        .unwrap_or(0);
    WORKER_CAP_FLOOR.max(Duration::from_millis(last.saturating_mul(2)))
}

/// What a worker run concluded. `LockHeld` is success-shaped: someone else is
/// doing the work, and exiting 0 keeps the schedule tick quiet.
// trace:TASK-1527 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub enum WorkerOutcome {
    /// The cache was stale and this process brought it current.
    Refreshed,
    /// The cache was already fresh; the request (if any) was cleared.
    AlreadyFresh,
    /// Another process holds the refresh flock.
    LockHeld,
}

/// The worker body, also run inline by `cache refresh --if-requested` under a
/// schedule tick. Amendment A7's clearing rule lives HERE and nowhere else:
/// the request is removed only when `cache_snapshot_is_stale()` is false while
/// the refresh flock is held. A head that moves during the refresh leaves the
/// request in place for the next pass rather than looping unbounded.
/// If concurrent writes leave the redo generation out of date after a successful
/// refresh, the request likewise survives for the next pass without looping.
// trace:TASK-1527 | ai:claude
// trace:BUG-3063 | ai:codex
pub fn run_refresh_worker(backend: &CachedGitBackend) -> Result<WorkerOutcome> {
    let cache_path = backend.cache().path().to_path_buf();
    let deadline = std::time::Instant::now() + WORKER_LOCK_PATIENCE;
    let _guard = loop {
        match RefreshLock::try_acquire(&cache_path)? {
            Some(guard) => break guard,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            None => return Ok(WorkerOutcome::LockHeld),
        }
    };
    if !backend.cache_snapshot_is_stale()? {
        refresh_request::clear(&cache_path)?;
        return Ok(WorkerOutcome::AlreadyFresh);
    }
    backend.ensure_cache_fresh_with_schema_retry()?;
    let head_now = crate::git_ops::head_sha(backend.path()).unwrap_or_default();
    if !backend.cache_snapshot_is_stale()? {
        refresh_request::clear(&cache_path)?;
    } else {
        // The store moved under the refresh: re-target the surviving request
        // so `cache status` names the head actually wanted.
        refresh_request::file_request(&cache_path, &head_now)?;
    }
    Ok(WorkerOutcome::Refreshed)
}

/// `AIDA_CACHE_NO_DETACH=1` (CI, tests) forbids spawning: a stale reader
/// refreshes inline strictly instead — today's behaviour (sketch Q1).
// trace:TASK-1527 | ai:claude
pub fn no_detach() -> bool {
    std::env::var("AIDA_CACHE_NO_DETACH").is_ok_and(|v| !v.is_empty() && v != "0")
}

#[cfg(test)]
thread_local! {
    /// Test seam: records would-be spawns instead of forking real processes,
    /// so reader-protocol tests stay hermetic (fixtures and fake HOME only).
    pub(super) static SPAWN_LOG: std::cell::RefCell<Option<Vec<std::path::PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// The cwd the detached worker runs from: the project root that owns the
/// store (the canonicalized store root's parent — the main checkout, not a
/// session worktree, since a session's `.aida-store` resolves to the shared
/// store), falling back to the store root itself. Never the spawner's cwd,
/// which may be a removable session worktree.
// trace:BUG-1947 | ai:claude
pub fn worker_cwd_for(store_root: &Path) -> std::path::PathBuf {
    let canonical = store_root
        .canonicalize()
        .unwrap_or_else(|_| store_root.to_path_buf());
    canonical
        .parent()
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or(canonical)
}

/// Spawn the detached worker for the store at `store_root`. Returns the child
/// pid. The caller decides WHETHER to spawn (request filed, backoff clear,
/// [`no_detach`] unset); this helper only refuses recursion: a worker never
/// spawns a worker.
// trace:TASK-1527 | ai:claude
pub fn spawn_detached_worker(store_root: &Path, cache_path: &Path) -> std::io::Result<u32> {
    if std::env::var_os("AIDA_CACHE_WORKER").is_some() {
        let _ = store_root;
        return Err(std::io::Error::other(
            "refusing to spawn a refresh worker from inside a refresh worker",
        ));
    }
    // Under cfg(test), current_exe() is the TEST binary: a real spawn would
    // re-enter the harness with `cache refresh --worker` args. Armed tests
    // observe the spawn; everything else gets a refusal that surfaces as a
    // recorded failed attempt (the Deferred path).
    #[cfg(test)]
    {
        let intercepted = SPAWN_LOG.with(|log| {
            if let Some(entries) = log.borrow_mut().as_mut() {
                entries.push(cache_path.to_path_buf());
                true
            } else {
                false
            }
        });
        if intercepted {
            Ok(0)
        } else {
            Err(std::io::Error::other(
                "detached spawn disabled under cfg(test); arm SPAWN_LOG or set AIDA_CACHE_NO_DETACH",
            ))
        }
    }
    #[cfg(not(test))]
    {
        use std::process::{Command, Stdio};
        rotate_log(cache_path)?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(refresh_request::refresh_log_path(cache_path))?;
        // The worker outlives its spawner, so it must not inherit the
        // spawner's cwd: when that is a session worktree, the worker would
        // show up as a live process using the tree and block its removal.
        // Run it from the project root that owns the store (the canonical
        // store root's parent, i.e. the main checkout, which session end
        // never removes), with absolute paths so the move cannot change what
        // the arguments refer to. The CLI dispatches `--worker` before any
        // cwd-based discovery, so the cwd is only about what the process
        // pins, never about finding the project. trace:BUG-1947 | ai:claude
        let store_root = std::path::absolute(store_root)?;
        let cache_path = std::path::absolute(cache_path)?;
        let worker_cwd = worker_cwd_for(&store_root);
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("cache")
            .arg("refresh")
            .arg("--worker")
            .arg("--store")
            .arg(&store_root)
            .arg("--cache")
            .arg(&cache_path)
            .current_dir(worker_cwd)
            .env("AIDA_CACHE_WORKER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            crate::launch_policy::discard_intake_lock(&mut cmd);
            // Safety: setsid is async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        let mut child = cmd.spawn()?;
        let pid = child.id();
        // Reap in the background so a long-lived parent (the MCP server)
        // accumulates no zombies, without blocking this reader on the refresh —
        // and record a nonzero exit on the request, because a worker killed by
        // a signal or an early crash never reaches its own error path: without
        // this, crash-killed workers would be invisible to A7's suppression
        // and readers could respawn one indefinitely (codex review finding).
        let request_cache = cache_path.to_path_buf();
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                record_worker_exit(&request_cache, status.success(), || {
                    format!("worker exited abnormally ({status})")
                });
            }
        });
        Ok(pid)
    }
}

/// The reaper's half of amendment A7: a worker that did not exit cleanly is a
/// failed attempt, whoever killed it. Success records nothing. Separated from
/// the reaper thread so the recording rule is directly testable.
// trace:TASK-1527 | ai:claude
fn record_worker_exit(cache_path: &Path, success: bool, describe: impl FnOnce() -> String) {
    if !success {
        let _ = refresh_request::record_failed_attempt(cache_path, &describe());
    }
}

/// The worker log is append-only; cap it at ~1 MB by rotating to `.1` so a
/// crash loop cannot grow it unbounded (sketch: C).
// trace:TASK-1527 | ai:claude
const LOG_ROTATE_BYTES: u64 = 1024 * 1024;
fn rotate_log(cache_path: &Path) -> std::io::Result<()> {
    let log = refresh_request::refresh_log_path(cache_path);
    match std::fs::metadata(&log) {
        Ok(meta) if meta.len() >= LOG_ROTATE_BYTES => {
            let rotated = log.with_extension("log.1");
            std::fs::rename(&log, rotated)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session worktree's `.aida-store` is a symlink to the main checkout's
    /// store: the worker must run from the main checkout, not the session
    /// tree it was spawned from.
    // trace:BUG-1947 | ai:claude
    #[cfg(unix)]
    #[test]
    fn worker_cwd_is_the_main_checkout_not_a_session_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let main = base.join("main");
        let session = base.join("session");
        std::fs::create_dir_all(main.join(".aida-store")).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::os::unix::fs::symlink(main.join(".aida-store"), session.join(".aida-store")).unwrap();
        assert_eq!(worker_cwd_for(&session.join(".aida-store")), main);
        assert_eq!(worker_cwd_for(&main.join(".aida-store")), main);
    }

    #[test]
    fn runtime_cap_floors_at_two_minutes_and_doubles_the_last_rebuild() {
        assert_eq!(WORKER_CAP_FLOOR, Duration::from_secs(120));
        // The doubling path is exercised through worker_runtime_cap in the
        // backend tests; the pure arithmetic is pinned here.
        assert_eq!(
            WORKER_CAP_FLOOR.max(Duration::from_millis(400_000u64)),
            Duration::from_millis(400_000)
        );
        assert_eq!(
            WORKER_CAP_FLOOR.max(Duration::from_millis(10)),
            WORKER_CAP_FLOOR
        );
    }

    #[test]
    fn a_worker_never_spawns_a_worker() {
        let dir = tempfile::tempdir().unwrap();
        let _env = crate::test_env::EnvVarGuard::set("AIDA_CACHE_WORKER", "1");
        let err = spawn_detached_worker(dir.path(), &dir.path().join("cache.db"))
            .expect_err("recursion must be refused");
        assert!(err.to_string().contains("inside a refresh worker"));
    }

    /// The reaper records a failed attempt for a nonzero exit and nothing for
    /// a clean one — the recorder half of A7 (the reader-side half, that three
    /// recorded failures suppress spawning, is pinned in the backend tests).
    // trace:TASK-1527 | ai:claude
    #[test]
    fn reaper_records_abnormal_exits_and_ignores_clean_ones() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache.db");
        refresh_request::file_request(&cache, "abc").unwrap();
        record_worker_exit(&cache, true, || unreachable!("success must not describe"));
        assert!(
            refresh_request::load(&cache)
                .unwrap()
                .last_error()
                .is_none(),
            "a clean exit must not count toward suppression"
        );
        record_worker_exit(&cache, false, || {
            "worker exited abnormally (signal: 9)".into()
        });
        assert_eq!(
            refresh_request::load(&cache).unwrap().last_error(),
            Some("worker exited abnormally (signal: 9)")
        );
    }

    #[test]
    fn log_rotation_renames_at_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache.db");
        let log = refresh_request::refresh_log_path(&cache);
        std::fs::write(&log, vec![b'x'; (LOG_ROTATE_BYTES + 1) as usize]).unwrap();
        rotate_log(&cache).unwrap();
        assert!(!log.exists());
        assert!(log.with_extension("log.1").exists());
        // Under the cap: untouched.
        std::fs::write(&log, b"small").unwrap();
        rotate_log(&cache).unwrap();
        assert!(log.exists());
    }
}
