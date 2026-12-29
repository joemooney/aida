#![cfg(target_os = "linux")]
//! Black-box acceptance for STORY-1484 slice C (TASK-1527): the durable
//! refresh request and the detached refresh worker.
//!
//! Story acceptance #3 is the load-bearing test here: killing the worker
//! mid-refresh leaves the previous committed cache readable and the request
//! file present, and the next `--if-requested` run completes the refresh. The
//! kill is made deterministic by holding `BEGIN IMMEDIATE` on the fixture
//! cache, which parks the worker inside the SQLite retry ladder (~25 s of
//! budget) while the signal lands.
// trace:TASK-1527 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use aida_core::db::refresh_request;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    home: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> Output {
    test_git::git_command()
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git")
}

fn aida(fixture: &Fixture, args: &[&str]) -> Output {
    aida_command(fixture, args).output().expect("run aida")
}

fn aida_command(fixture: &Fixture, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aida"));
    command
        .current_dir(&fixture.repo)
        .env("HOME", &fixture.home)
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_SESSION_ROLE", "advisor")
        .env_remove("AIDA_CACHE_NO_DETACH")
        .args(args);
    command
}

fn init_fixture() -> Fixture {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonical tempdir");
    let repo = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    assert!(git(&repo, &["init", "-q", "-b", "main"]).status.success());
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    // Explicit trust evidence must stay private under the lane's umask 0002.
    // trace:BUG-2466 | ai:codex
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            repo.join(".git/aida-allocation.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    assert!(git(&repo, &["config", "user.email", "test@example.com"])
        .status
        .success());
    assert!(git(&repo, &["config", "user.name", "TASK-1527 Test"])
        .status
        .success());
    assert!(git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"])
        .status
        .success());
    let fixture = Fixture {
        _tmp: tmp,
        repo,
        home,
    };
    let init = aida(
        &fixture,
        &[
            "init",
            "--force",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ],
    );
    assert!(
        init.status.success(),
        "init failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    fixture
}

fn store_path(fixture: &Fixture) -> PathBuf {
    fixture.repo.join(".aida-store")
}

fn cache_path(fixture: &Fixture) -> PathBuf {
    aida_core::CachedGitBackend::default_cache_path(&store_path(fixture))
}

/// Move the store HEAD without touching the cache: the staleness every test
/// here starts from, created the way a foreign writer creates it.
fn make_store_stale(fixture: &Fixture) {
    let store = store_path(fixture);
    assert!(
        git(&store, &["commit", "-q", "--allow-empty", "-m", "external"])
            .status
            .success(),
        "external store commit failed"
    );
}

fn store_head(fixture: &Fixture) -> String {
    let out = git(&store_path(fixture), &["rev-parse", "HEAD"]);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn seeded_fixture() -> Fixture {
    let fixture = init_fixture();
    let add = aida(&fixture, &["add", "Durable refresh seed", "--type", "task"]);
    assert!(add.status.success(), "add failed");
    // A read builds the cache so every test starts from a committed snapshot.
    assert!(aida(&fixture, &["list"]).status.success());
    fixture
}

// trace:BUG-3063 | ai:codex
fn damage_task_and_rebuild(fixture: &Fixture) -> (PathBuf, Vec<u8>) {
    let store = store_path(fixture);
    let files = aida_core::object_store::list_objects(&store.join("objects")).unwrap();
    let (_, task) = files
        .into_iter()
        .find(|(id, _)| id.starts_with("TASK-"))
        .unwrap();
    let saved = std::fs::read(&task).unwrap();
    std::fs::write(&task, b"[").unwrap();
    let backend = aida_core::CachedGitBackend::open(&store, &cache_path(fixture)).unwrap();
    backend.rebuild_cache().unwrap();
    (task, saved)
}

// trace:BUG-3097 | ai:codex
#[cfg(target_os = "linux")]
fn wait_for_refresh_workers(cache: &Path, log: &Path) {
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut pids = Vec::new();
        let mut saw_itself = false;
        for entry in std::fs::read_dir("/proc").unwrap() {
            let entry = entry.unwrap();
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let cmdline = match std::fs::read(entry.path().join("cmdline")) {
                Ok(bytes) => bytes,
                // Gone, also between open and read (ESRCH), or another user's.
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied)
                        || e.raw_os_error() == Some(libc::ESRCH) =>
                {
                    continue;
                }
                Err(e) => panic!("reading /proc/{pid}/cmdline: {e}"),
            };
            saw_itself |= pid == std::process::id() && !cmdline.is_empty();
            let args: Vec<_> = cmdline.split(|&byte| byte == 0).collect();
            if args.contains(&cache.as_os_str().as_encoded_bytes())
                && args
                    .windows(3)
                    .any(|args| args == [b"cache".as_slice(), b"refresh", b"--worker"])
            {
                pids.push(pid);
            }
        }
        // A scan that skips everything proves nothing.
        assert!(saw_itself, "/proc does not show this test's own process");
        if pids.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "refresh workers still running: {pids:?}, log:\n{}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

// trace:BUG-3063 | ai:codex
#[test]
fn bug_3063_worker_rebuilds_after_a_repair_without_a_commit() {
    let fixture = seeded_fixture();
    let cache = cache_path(&fixture);
    let request = refresh_request::refresh_request_path(&cache);
    let log = refresh_request::refresh_log_path(&cache);
    // Leave a second file unreadable across the worker's rebuild.
    let objects = store_path(&fixture).join("objects");
    let other = aida_core::object_store::object_path(&objects, "BUG-1").unwrap();
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(other, b"[").unwrap();
    let (task, saved) = damage_task_and_rebuild(&fixture);
    std::fs::write(task, saved).unwrap();

    assert!(aida(&fixture, &["list"]).status.success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if !request.exists() && text.contains("refresh worker: Refreshed") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker did not finish the repair; request={}, log:\n{text}",
            request.exists()
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let list = aida(&fixture, &["list"]);
    assert!(list.status.success());
    assert!(String::from_utf8_lossy(&list.stdout).contains("Durable refresh seed"));
    assert!(String::from_utf8_lossy(&list.stderr).contains("missing here: BUG-1"));
    let worker_count = || {
        std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|line| line.contains("refresh worker:"))
            .count()
    };
    wait_for_refresh_workers(&cache, &log);
    let count = worker_count();
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.matches("refresh worker: Refreshed").count(), 1);
    assert!(aida(&fixture, &["list"]).status.success());
    wait_for_refresh_workers(&cache, &log);
    assert!(!request.exists());
    assert_eq!(worker_count(), count);
}

// trace:BUG-3063 | ai:codex
#[test]
fn bug_3063_worker_leaves_a_file_that_is_still_damaged() {
    let fixture = seeded_fixture();
    let store = store_path(&fixture);
    let cache = cache_path(&fixture);
    let request = refresh_request::refresh_request_path(&cache);
    damage_task_and_rebuild(&fixture);
    refresh_request::file_request(&cache, &store_head(&fixture)).unwrap();
    let out = aida_command(
        &fixture,
        &[
            "cache",
            "refresh",
            "--worker",
            "--store",
            store.to_str().unwrap(),
            "--cache",
            cache.to_str().unwrap(),
        ],
    )
    .env("AIDA_CACHE_WORKER", "1")
    .output()
    .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("refresh worker: AlreadyFresh"));
    assert!(!request.exists());
    assert!(aida(&fixture, &["list"]).status.success());
    assert!(!request.exists());
}

/// Story acceptance #3. The worker is killed while it owns the refresh flock
/// and is waiting in the SQLite write ladder; the previous committed cache
/// stays readable, the request survives, and the next schedule-tick run
/// (`--if-requested`) finishes the job and clears it.
// trace:TASK-1527 | ai:claude
#[test]
fn killed_worker_leaves_cache_readable_and_request_present_then_next_run_completes() {
    let fixture = seeded_fixture();
    let store = store_path(&fixture);
    let cache = cache_path(&fixture);
    make_store_stale(&fixture);
    let target = store_head(&fixture);
    aida_core::db::refresh_request::file_request(&cache, &target).unwrap();

    // Park every cache writer: BEGIN IMMEDIATE holds SQLite's write lock while
    // WAL readers keep flowing.
    let conn = rusqlite::Connection::open(&cache).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();

    let mut worker = aida_command(
        &fixture,
        &[
            "cache",
            "refresh",
            "--worker",
            "--store",
            store.to_str().unwrap(),
            "--cache",
            cache.to_str().unwrap(),
        ],
    )
    .spawn()
    .expect("spawn worker");
    // Give it time to take the flock and enter the ladder (~25 s of budget
    // remains, so this cannot race the ladder's end), then OBSERVE the flock
    // is actually held before killing it there (codex review: without this
    // observation the test would still pass if acquisition were removed).
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(
        aida_core::db::cache_refresh::RefreshLock::try_acquire(&cache)
            .unwrap()
            .is_none(),
        "the worker must hold the refresh flock when the kill lands"
    );
    worker.kill().expect("kill worker");
    let status = worker.wait().unwrap();
    assert!(
        !status.success(),
        "the worker must die by signal, not finish"
    );
    // The kernel released the dead worker's flock: no wedge for the next run.
    assert!(
        aida_core::db::cache_refresh::RefreshLock::try_acquire(&cache)
            .unwrap()
            .is_some(),
        "a dead worker must not leave the refresh flock held"
    );

    // Previous committed cache: readable. Request: present.
    assert!(
        aida_core::db::refresh_request::load(&cache).is_some(),
        "the request file must survive a dead worker"
    );
    let list = aida(&fixture, &["list"]);
    assert!(
        list.status.success(),
        "a read after a killed worker must serve the committed snapshot:\n{}",
        String::from_utf8_lossy(&list.stderr)
    );

    conn.execute_batch("ROLLBACK").unwrap();

    // The next tick completes the refresh and clears the request (A7).
    let tick = aida(&fixture, &["cache", "refresh", "--if-requested"]);
    assert!(
        tick.status.success(),
        "--if-requested failed:\n{}",
        String::from_utf8_lossy(&tick.stderr)
    );
    assert!(
        aida_core::db::refresh_request::load(&cache).is_none(),
        "a completed refresh at the current head must clear the request"
    );
    let status_out = aida(&fixture, &["cache", "status"]);
    let text = String::from_utf8_lossy(&status_out.stdout).to_string();
    assert!(
        text.contains("FRESH"),
        "cache must be fresh after the tick:\n{text}"
    );
}

/// `--if-requested` with no pending request is a silent no-op, so an enabled
/// schedule job trains nobody to ignore it.
// trace:TASK-1527 | ai:claude
#[test]
fn if_requested_without_a_request_is_a_silent_noop() {
    let fixture = seeded_fixture();
    let out = aida(&fixture, &["cache", "refresh", "--if-requested"]);
    assert!(out.status.success());
    assert!(
        out.stdout.is_empty(),
        "no-request tick must print nothing, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Plain `aida cache refresh` refreshes strictly inline and clears a pending
/// request — the operator's recovery verb when the backoff has suppressed
/// spawning.
// trace:TASK-1527 | ai:claude
#[test]
fn plain_refresh_freshens_and_clears_the_request() {
    let fixture = seeded_fixture();
    let cache = cache_path(&fixture);
    make_store_stale(&fixture);
    aida_core::db::refresh_request::file_request(&cache, &store_head(&fixture)).unwrap();
    let out = aida(&fixture, &["cache", "refresh"]);
    assert!(
        out.status.success(),
        "refresh failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(aida_core::db::refresh_request::load(&cache).is_none());
    let status_out = aida(&fixture, &["cache", "status"]);
    assert!(String::from_utf8_lossy(&status_out.stdout).contains("FRESH"));
}

/// Story acceptance #5: `aida cache status` shows the pending request, the
/// worker failures, the suppression stand-down, and the refresh-lock holder.
// trace:TASK-1527 | ai:claude
#[test]
fn cache_status_shows_request_failures_suppression_and_lock_holder() {
    let fixture = seeded_fixture();
    let cache = cache_path(&fixture);
    aida_core::db::refresh_request::file_request(&cache, "feedfacefeedface").unwrap();
    for n in 0..3 {
        aida_core::db::refresh_request::record_failed_attempt(&cache, &format!("boom {n}"))
            .unwrap();
    }
    let out = aida(&fixture, &["cache", "status"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("Refresh request:  pending for feedfacefeedface"),
        "missing pending request line:\n{text}"
    );
    assert!(
        text.contains("3 failed attempt(s), last: boom 2"),
        "missing failures line:\n{text}"
    );
    assert!(
        text.contains("SUPPRESSED after repeated worker failures"),
        "missing suppression line:\n{text}"
    );
    assert!(
        text.contains("Refresh lock:     free"),
        "lock line:\n{text}"
    );

    // Hold the flock from this process: status (another process) must call
    // it held.
    let _guard = aida_core::db::cache_refresh::RefreshLock::try_acquire(&cache)
        .unwrap()
        .expect("acquire refresh flock");
    let held = aida(&fixture, &["cache", "status"]);
    let text = String::from_utf8_lossy(&held.stdout).to_string();
    assert!(
        text.contains("held (a refresh is running)"),
        "missing held lock line:\n{text}"
    );
}

/// A suppressed request (three failed attempts in the window) makes the tick
/// report and stand down instead of spawning a fourth worker (A7).
// trace:TASK-1527 | ai:claude
#[test]
fn suppressed_request_makes_the_tick_stand_down() {
    let fixture = seeded_fixture();
    let cache = cache_path(&fixture);
    make_store_stale(&fixture);
    aida_core::db::refresh_request::file_request(&cache, &store_head(&fixture)).unwrap();
    for n in 0..3 {
        aida_core::db::refresh_request::record_failed_attempt(&cache, &format!("crash {n}"))
            .unwrap();
    }
    let out = aida(&fixture, &["cache", "refresh", "--if-requested"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("suppressed after repeated worker failures"),
        "the stand-down must be visible to the tick log:\n{text}"
    );
    assert!(
        aida_core::db::refresh_request::load(&cache).is_some(),
        "standing down must not clear the request"
    );
}

/// BUG-1947 regression: the detached worker runs from a cwd that is never a
/// removable session worktree, so `cache refresh --worker --store --cache`
/// must work from a directory outside any AIDA project. It used to run
/// cwd-based project discovery first and exit non-zero, which killed
/// background refresh for everyone.
// trace:BUG-1947 | ai:claude
#[test]
fn worker_with_explicit_paths_runs_from_a_cwd_outside_any_project() {
    let fixture = seeded_fixture();
    let store = store_path(&fixture);
    let cache = cache_path(&fixture);
    make_store_stale(&fixture);
    aida_core::db::refresh_request::file_request(&cache, &store_head(&fixture)).unwrap();
    let outside = tempfile::tempdir().expect("tempdir outside any project");
    let out = aida_command(
        &fixture,
        &[
            "cache",
            "refresh",
            "--worker",
            "--store",
            store.to_str().unwrap(),
            "--cache",
            cache.to_str().unwrap(),
        ],
    )
    .current_dir(outside.path())
    .env("AIDA_CACHE_WORKER", "1")
    .output()
    .expect("run worker");
    assert!(
        out.status.success(),
        "a worker outside any project must still refresh its explicit store:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        aida_core::db::refresh_request::load(&cache).is_none(),
        "the worker's refresh must clear the request"
    );
    let status_out = aida(&fixture, &["cache", "status"]);
    assert!(
        String::from_utf8_lossy(&status_out.stdout).contains("FRESH"),
        "cache must be fresh after the worker:\n{}",
        String::from_utf8_lossy(&status_out.stdout)
    );
}

/// BUG-1947 regression, end to end through the REAL detached spawn: a reader
/// that finds the cache needing a full rebuild behind a held write lock
/// spawns the worker, which must complete the refresh once the lock is
/// released (it never reaches the cwd-based discovery that failed before).
// trace:BUG-1947 | ai:claude
#[test]
fn reader_spawned_worker_completes_the_refresh() {
    let fixture = seeded_fixture();
    let cache = cache_path(&fixture);
    // Rewrite the store head so no incremental refresh exists: the reader
    // must hand the full rebuild to the detached worker (BUG-1674's shape).
    assert!(git(
        &store_path(&fixture),
        &[
            "commit",
            "-q",
            "--allow-empty",
            "--amend",
            "-m",
            "rewritten"
        ]
    )
    .status
    .success());
    let conn = rusqlite::Connection::open(&cache).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let show = aida(&fixture, &["list"]);
    assert!(
        show.status.success(),
        "list behind a held lock must still serve:\n{}",
        String::from_utf8_lossy(&show.stderr)
    );
    conn.execute_batch("ROLLBACK").unwrap();
    drop(conn);

    let log = aida_core::db::refresh_request::refresh_log_path(&cache);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !text.contains("No AIDA project found"),
            "the spawned worker ran project discovery from its cwd:\n{text}"
        );
        if aida_core::db::refresh_request::load(&cache).is_none()
            && text.contains("refresh worker:")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the spawned worker never completed the refresh; request={:?}\nlog:\n{text}",
            aida_core::db::refresh_request::load(&cache)
                .map(|r| r.last_error().map(str::to_string))
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}
