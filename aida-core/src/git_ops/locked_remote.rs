//! A remote git call made while this thread holds a store write lock runs with
//! a deadline. A hung fetch under the lock (a publication retry or sync pull
//! nested in a store-writer transaction) otherwise stalls every other store
//! writer until the remote gives up. On expiry the whole process group is
//! killed and the call fails, so the caller's guard unwinds and releases.
//! trace:BUG-2824 | ai:claude

use anyhow::{Context, Result};
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Default deadline for a remote git call under the store write lock.
const DEFAULT_SECS: u64 = 60;

#[cfg(test)]
thread_local! {
    static TEST_DEADLINE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

// trace:BUG-2824 | ai:claude
pub(super) fn deadline() -> Duration {
    #[cfg(test)]
    if let Some(limit) = TEST_DEADLINE.with(|d| d.get()) {
        return limit;
    }
    let secs = std::env::var("AIDA_LOCKED_REMOTE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_SECS);
    Duration::from_secs(secs)
}

/// Run `cmd` to completion, or kill its process group once `limit` passes.
// trace:BUG-2824 | ai:claude
pub(super) fn output_with_deadline(
    mut cmd: Command,
    limit: Duration,
    what: &str,
) -> Result<Output> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to run: {what}"))?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= limit {
            // SIGTERM first so git removes its own `.lock` files, then SIGKILL.
            // The group takes ssh / upload-pack helpers with it, so the pipe
            // readers see EOF. trace:BUG-2824 | ai:claude
            #[cfg(unix)]
            {
                let group = child.id() as libc::pid_t;
                unsafe { libc::killpg(group, libc::SIGTERM) };
                let grace = Instant::now();
                while child.try_wait()?.is_none() && grace.elapsed() < Duration::from_secs(2) {
                    std::thread::sleep(Duration::from_millis(25));
                }
                unsafe { libc::killpg(group, libc::SIGKILL) };
            }
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(
                "{what} timed out after {}s while this command held the store write lock; \
                 it was stopped so the lock is released for other writers. Retry when the \
                 remote responds",
                limit.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

// The fixtures run `sh` and `sleep`. trace:BUG-2824 | ai:claude
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn git(cwd: &std::path::Path, args: &[&str]) {
        let ok = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    /// AC1: a remote whose upload-pack hangs, fetched while this thread holds
    /// the store write lock, fails at the deadline; the lock is then free.
    // trace:BUG-2824 | ai:claude
    #[test]
    fn bug_2824_hung_remote_under_store_lock_times_out_and_releases() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, repo) = (dir.path().join("hub"), dir.path().join("repo"));
        std::fs::create_dir_all(&hub).unwrap();
        git(&hub, &["init", "-q", "--bare"]);
        git(dir.path(), &["init", "-q", "repo"]);
        git(&repo, &["remote", "add", "origin", hub.to_str().unwrap()]);
        // The fake remote blocks like a stalled forge/hub would.
        git(
            &repo,
            &[
                "config",
                "remote.origin.uploadpack",
                "sleep 30; git-upload-pack",
            ],
        );

        let started = Instant::now();
        let result = {
            let _guard = crate::db::acquire_store_write_lock(&repo).unwrap();
            TEST_DEADLINE.with(|d| d.set(Some(Duration::from_secs(1))));
            let r = super::super::remote_git(
                &repo,
                "origin",
                &[
                    "-c",
                    "maintenance.auto=false",
                    "-c",
                    "gc.auto=0",
                    "fetch",
                    "origin",
                ],
            );
            TEST_DEADLINE.with(|d| d.set(None));
            r
        };
        let err = result.expect_err("a hung remote under the lock must time out");
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );

        // Another writer acquires the lock during what would have been the hang.
        let other = repo.clone();
        std::thread::spawn(move || drop(crate::db::acquire_store_write_lock(&other).unwrap()))
            .join()
            .unwrap();
    }

    /// A command that finishes in time keeps its exit status and both streams.
    // trace:BUG-2824 | ai:claude
    #[test]
    fn bug_2824_deadline_runner_returns_output_of_a_fast_command() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf out; printf err >&2; exit 3"]);
        let out = output_with_deadline(cmd, Duration::from_secs(5), "sh").unwrap();
        assert_eq!(out.stdout, b"out");
        assert_eq!(out.stderr, b"err");
        assert_eq!(out.status.code(), Some(3));
    }
}
