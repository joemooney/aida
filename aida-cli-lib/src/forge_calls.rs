//! Per-caller attribution of GitHub CLI invocations. GitHub reports one
//! account-wide core budget; this local log records which AIDA poller spent
//! it, so `aida doctor` can name the seat starving the train.
//!
//! Tracked GitHub CLI launches append `<unix-seconds> <caller>` lines to
//! `~/.aida/forge-calls.log`. Availability probes are excluded. Pollers
//! label their calling thread, which defaults to `cli`.
//! Recording is best effort: an unwritable log never fails the forge call.
// trace:BUG-2735 | ai:claude

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use crate::process_retry::RetryEtxtbsy;

// trace:TASK-3682 | ai:codex
thread_local! {
    static CALLER: Cell<&'static str> = const { Cell::new("cli") };
    static SCOPES: RefCell<Vec<Rc<&'static str>>> = const { RefCell::new(Vec::new()) };
}
const LOG: &str = "forge-calls.log";
/// Rotate to `<log>.1` past this size; ~50k lines, well over an hour of calls.
const ROTATE_BYTES: u64 = 1 << 20;
const WINDOW_SECS: i64 = 3600;
/// How long one append waits for a busy log lock before it drops the record.
const LOCK_WAIT: Duration = Duration::from_millis(250);

/// Label this thread's unscoped forge calls.
pub(crate) fn set_caller(label: &'static str) {
    CALLER.set(label);
}

/// Removes only its own scope on drop. The guard stays on its creating thread.
pub(crate) struct CallerScope(Rc<&'static str>);

impl Drop for CallerScope {
    fn drop(&mut self) {
        let retain = |active: &Rc<_>| !Rc::ptr_eq(active, &self.0);
        let _ = SCOPES.try_with(|scopes| scopes.borrow_mut().retain(retain));
    }
}

/// Label forge calls on this thread until the returned guard drops.
pub(crate) fn scope(label: &'static str) -> CallerScope {
    let label = Rc::new(label);
    SCOPES.with_borrow_mut(|scopes| scopes.push(Rc::clone(&label)));
    CallerScope(label)
}

pub(crate) fn log_path() -> Option<PathBuf> {
    Some(crate::kernel::aida_home_dir()?.join(".aida").join(LOG))
}

/// Attribute a successful launch in a shared process runner by its program name.
pub(crate) fn record_command(cmd: &std::process::Command) {
    if tracks(cmd) {
        record();
    }
}

// trace:TASK-4013 | ai:codex
pub(crate) fn output(cmd: &mut std::process::Command) -> io::Result<std::process::Output> {
    if tracks(cmd) {
        cmd.output_at_launch(crate::forge_calls::record)
    } else {
        cmd.output_retrying_etxtbsy()
    }
}

pub(crate) fn tracks(cmd: &std::process::Command) -> bool {
    let exe = cmd.get_program();
    let named_gh = Path::new(exe).file_name().is_some_and(|name| name == "gh");
    !cmd.get_args().eq(["--version"])
        && (named_gh
            || aida_core::exec_context::Environment::capture()
                .var("AIDA_TEST_GH_BINARY")
                .is_ok_and(|path| exe == path))
}

type AppendJob = Box<dyn FnOnce() + Send>;
static APPENDS: OnceLock<mpsc::Sender<AppendJob>> = OnceLock::new();
static PENDING: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static EXIT_FLUSH_STARTED: OnceLock<()> = OnceLock::new();

fn appends() -> &'static mpsc::Sender<AppendJob> {
    APPENDS.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<AppendJob>();
        let _ = std::thread::Builder::new().spawn(move || rx.into_iter().for_each(|job| job()));
        tx
    })
}

/// Queue a launch without waiting for the log filesystem.
pub(crate) fn record() {
    // Bound append admission while leaving room to enqueue the flush marker.
    if PENDING
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < 257).then_some(n + 1)
        })
        .is_err()
    {
        return;
    }
    let caller = SCOPES
        .with_borrow(|scopes| scopes.last().map(|label| **label))
        .unwrap_or_else(|| CALLER.get());
    let at = chrono::Utc::now().timestamp();
    let job = move || {
        if let Some(path) = log_path() {
            let _ = append(&path, at, caller);
        }
        PENDING.fetch_sub(1, Ordering::Relaxed);
    };
    if appends().send(Box::new(job)).is_err() {
        PENDING.fetch_sub(1, Ordering::Relaxed);
    }
}

// trace:BUG-2812 | ai:codex
pub(crate) fn flush_on_exit() {
    #[cfg(test)]
    EXIT_FLUSH_STARTED.get_or_init(|| ());
    flush_until(Instant::now() + Duration::from_secs(5));
}
pub(crate) fn flush_until(deadline: Instant) -> bool {
    let Some(appends) = APPENDS.get() else {
        return true;
    };
    let (done, wait) = mpsc::channel();
    // The worker acknowledges only after finishing the preceding append jobs.
    let ack = move || {
        let _ = done.send(());
    };
    let result = appends
        .send(Box::new(ack))
        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        .and_then(|()| wait.recv_timeout(deadline.saturating_duration_since(Instant::now())));
    if let Err(error) = result {
        eprintln!(
            "Error flushing forge-call records: {error} ({} undelivered)",
            PENDING.load(Ordering::Relaxed)
        );
        return false;
    }
    true
}

#[cfg(test)]
pub(crate) fn flush_for_tests() {
    let (done, wait) = std::sync::mpsc::channel();
    let ack = move || {
        let _ = done.send(());
    };
    assert!(appends().send(Box::new(ack)).is_ok());
    wait.recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
}

pub(crate) fn append(path: &Path, at: i64, caller: &str) -> std::io::Result<()> {
    // Keep the subprocess fixture's record pending until its exit flush starts.
    #[cfg(test)]
    if caller == "resume-exit-test" {
        EXIT_FLUSH_STARTED.wait();
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let open_regular = |path: &Path| {
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok((file, metadata))
    };

    // Keep the lock inode stable across rotation and hold it through the write.
    // trace:TASK-3692 | ai:codex
    let (lock, _) = open_regular(&path.with_extension("log.lock"))?;
    #[cfg(test)]
    if caller == "stalled-log" {
        fs2::FileExt::lock_exclusive(&lock)?;
    }
    // A child just forked by another thread shares the lock until its exec.
    // trace:BUG-2938 | ai:claude
    let started = Instant::now();
    while let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        if !aida_core::file_lock::is_lock_contended(&error) || started.elapsed() >= LOCK_WAIT {
            return Err(error);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (mut log, metadata) = open_regular(path)?;
    if metadata.len() > ROTATE_BYTES {
        std::fs::rename(path, path.with_extension("log.1"))?;
        (log, _) = open_regular(path)?;
    }
    log.write_all(format!("{at} {caller}\n").as_bytes())
}

/// Calls per caller since `now - 1h`, most first, from the log at `path`
/// and its rotated predecessor.
fn top_consumers(path: &Path, now: i64) -> Vec<(String, u64)> {
    let mut counts = BTreeMap::<String, u64>::new();
    for file in [path.with_extension("log.1"), path.to_path_buf()] {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        for line in text.lines() {
            let Some((at, caller)) = line.split_once(' ') else {
                continue;
            };
            if at
                .parse::<i64>()
                .is_ok_and(|at| at > now - WINDOW_SECS && at <= now)
            {
                *counts.entry(caller.to_owned()).or_default() += 1;
            }
        }
    }
    let mut top: Vec<_> = counts.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top
}

fn describe_in(path: &Path, now: i64) -> String {
    let top = top_consumers(path, now);
    if top.is_empty() {
        return "Top consumers in the last hour: none recorded.".into();
    }
    let list: Vec<_> = top
        .iter()
        .take(5)
        .map(|(caller, n)| format!("{caller} {n}"))
        .collect();
    format!("Top consumers in the last hour: {}.", list.join(", "))
}

/// `Top consumers in the last hour: review-watch 120, cli 4.`
pub(crate) fn describe_top_consumers(now: i64) -> String {
    match log_path() {
        Some(path) => describe_in(&path, now),
        None => "Top consumers in the last hour: unknown.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug2735_top_consumers_counts_the_last_hour_per_caller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".aida").join(LOG);
        assert_eq!(
            describe_in(&path, 10_000),
            "Top consumers in the last hour: none recorded."
        );
        let now = 10_000;
        for (at, caller) in [
            (now - 4000, "review-watch"), // outside the window
            (now + 5, "cli"),             // future: clock skew, not counted
            (now - 10, "review-watch"),
            (now - 20, "review-watch"),
            (now - 30, "auto-train"),
            (now - 5, "main-watch"),
        ] {
            append(&path, at, caller).unwrap();
        }
        std::fs::write(
            path.with_extension("log.1"),
            "9990 review-watch\nbad line\n",
        )
        .unwrap();
        assert_eq!(
            describe_in(&path, now),
            "Top consumers in the last hour: review-watch 3, auto-train 1, main-watch 1."
        );
    }

    #[test]
    fn bug2735_oversized_log_rotates_and_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG);
        std::fs::write(
            &path,
            format!("100 seat-watcher\n{}", " ".repeat(ROTATE_BYTES as usize)),
        )
        .unwrap();
        append(&path, 200, "seat-watcher").unwrap();
        assert!(path.with_extension("log.1").exists());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "200 seat-watcher\n"
        );
        assert_eq!(
            describe_in(&path, 300),
            "Top consumers in the last hour: seat-watcher 2."
        );
    }

    #[test]
    fn task3692_concurrent_writers_preserve_rotation_and_every_append() {
        const WRITERS: usize = 12;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG);
        let original = format!("100 original\n{}\n", " ".repeat(ROTATE_BYTES as usize));
        std::fs::write(&path, &original).unwrap();

        let start = std::sync::Barrier::new(WRITERS);
        // Each append opens its own file description, so flock contends just
        // as it does for callers in separate processes.
        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let (start, path) = (&start, &path);
                scope.spawn(move || {
                    let caller = writer.to_string();
                    start.wait();
                    assert!((0..100).any(|_| {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        append(path, 200, &caller).is_ok()
                    }));
                });
            }
        });
        assert_eq!(
            std::fs::read_to_string(path.with_extension("log.1")).unwrap(),
            original
        );
        let mut expected: Vec<_> = (0..WRITERS).map(|writer| format!("200 {writer}")).collect();
        let text = std::fs::read_to_string(&path).unwrap();
        let mut actual: Vec<_> = text.lines().collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    // trace:BUG-2938 | ai:claude
    #[test]
    fn bug2938_append_waits_a_bounded_time_for_a_busy_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG);
        let holder = std::fs::File::create(path.with_extension("log.lock")).unwrap();

        fs2::FileExt::lock_exclusive(&holder).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                fs2::FileExt::unlock(&holder).unwrap();
            });
            append(&path, 100, "brief").unwrap();
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "100 brief\n");

        fs2::FileExt::lock_exclusive(&holder).unwrap();
        let started = Instant::now();
        let error = append(&path, 200, "stuck").unwrap_err();
        let waited = started.elapsed();
        assert!(aida_core::file_lock::is_lock_contended(&error), "{error}");
        assert!(waited >= LOCK_WAIT, "{waited:?}");
        assert!(waited < Duration::from_secs(2), "{waited:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "100 brief\n");
    }

    #[cfg(unix)]
    #[test]
    fn task3692_symlink_log_is_refused_before_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG);
        let target = dir.path().join("target");
        let original = "x".repeat(ROTATE_BYTES as usize + 1);
        std::fs::write(&target, &original).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        assert!(append(&path, 200, "cli").is_err());
        assert!(path.is_symlink());
        assert!(!path.with_extension("log.1").exists());
        assert_eq!(std::fs::read_to_string(target).unwrap(), original);
    }
}
