//! A remote git call made while this thread holds a store write lock runs with
//! a deadline. A hung fetch under the lock (a publication retry or sync pull
//! nested in a store-writer transaction) otherwise stalls every other store
//! writer until the remote gives up; a store push is bounded the same way. On
//! expiry git is stopped and the call fails, so the caller's guard unwinds and releases.
//! trace:BUG-2824 | ai:claude

use anyhow::{Context, Result};
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Deadline for a remote git call under the store write lock: other writers
/// wait up to 120s for the lock, so the holder gives up well before them.
const DEADLINE: Duration = Duration::from_secs(60);

#[cfg(any(test, feature = "mailbox-test-support"))]
thread_local! {
    static TEST_DEADLINE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// Test builds only: shorten this thread's deadline so a downstream stall
/// test need not wait out the production minute. trace:BUG-2824 | ai:claude
#[cfg(any(test, feature = "mailbox-test-support"))]
pub fn set_test_deadline_for_this_thread(limit: Option<Duration>) {
    TEST_DEADLINE.with(|d| d.set(limit));
}

// trace:BUG-2824 | ai:claude
pub(super) fn deadline() -> Duration {
    #[cfg(any(test, feature = "mailbox-test-support"))]
    if let Some(limit) = TEST_DEADLINE.with(|d| d.get()) {
        return limit;
    }
    DEADLINE
}

/// Run `cmd` to completion within one `limit` budget covering exit, output
/// collection and teardown. The child stays in the caller's process group, so
/// a terminal Ctrl-C reaches it as before. Near the end git gets SIGTERM (it
/// removes its `.lock` files and kills the transport helpers it registered),
/// then SIGKILL at the deadline. A helper that keeps an output pipe open after
/// git exits is not waited for past the budget. trace:BUG-2824 | ai:claude
pub(super) fn output_with_deadline(
    mut cmd: Command,
    limit: Duration,
    what: &str,
) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to run: {what}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|p| Box::new(p) as _),
        child.stderr.take().map(|p| Box::new(p) as _),
    ];
    for (i, pipe) in pipes.into_iter().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            let _ = tx.send((i, buf));
        });
    }
    drop(tx);
    let end = Instant::now() + limit;
    let term_at = end - (limit / 2).min(Duration::from_secs(2));
    let (mut status, mut streams, mut termed) = (None, [None, None], false);
    loop {
        if status.is_none() {
            status = child.try_wait()?;
        }
        while let Ok((i, buf)) = rx.try_recv() {
            streams[i] = Some(buf);
        }
        let now = Instant::now();
        let timed_out = || {
            anyhow::anyhow!(
                "{what} timed out after {}s; it was stopped so it cannot keep other \
                 store writers waiting. Retry when the remote responds",
                limit.as_secs()
            )
        };
        match status {
            Some(_) if termed => return Err(timed_out()),
            // Done, or git exited and only a helper still holds a pipe.
            Some(status) if streams.iter().all(Option::is_some) || now >= end => {
                let [stdout, stderr] = streams.map(Option::unwrap_or_default);
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Some(_) => {}
            None if now >= end => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(timed_out());
            }
            #[cfg(unix)]
            None if now >= term_at && !termed => {
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
                termed = true;
            }
            None => {}
        }
        std::thread::sleep(Duration::from_millis(25));
    }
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
        git(dir.path(), &["init", "-q", "--bare", "hub"]);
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

    /// A stalled store push is bounded even with no lock held.
    // trace:BUG-2824 | ai:claude
    #[test]
    fn bug_2824_unlocked_store_push_to_a_hung_remote_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, repo) = (dir.path().join("hub"), dir.path().join("repo"));
        git(dir.path(), &["init", "-q", "--bare", "hub"]);
        git(dir.path(), &["init", "-q", "-b", "main", "repo"]);
        let commit = "-c user.name=t -c user.email=t@t commit -q --allow-empty -m x";
        git(&repo, &commit.split(' ').collect::<Vec<_>>());
        git(&repo, &["remote", "add", "origin", hub.to_str().unwrap()]);
        git(
            &repo,
            &[
                "config",
                "remote.origin.receivepack",
                "sleep 30; git-receive-pack",
            ],
        );
        let sha = super::super::head_sha(&repo).unwrap();
        let started = Instant::now();
        TEST_DEADLINE.with(|d| d.set(Some(Duration::from_secs(1))));
        let r = super::super::push_exact_outcome(&repo, "origin", &sha, "main");
        TEST_DEADLINE.with(|d| d.set(None));
        let err = r.expect_err("a hung push must time out");
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    /// The pinned store fetch a publication retry runs before taking the
    /// lock is bounded with no lock held.
    // trace:BUG-2824 | ai:claude
    #[test]
    fn bug_2824_unlocked_pull_rebase_fetch_from_a_hung_remote_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, repo) = (dir.path().join("hub"), dir.path().join("repo"));
        git(dir.path(), &["init", "-q", "--bare", "hub"]);
        git(dir.path(), &["init", "-q", "repo"]);
        git(&repo, &["remote", "add", "origin", hub.to_str().unwrap()]);
        let stall = ["config", "remote.origin.uploadpack", "sleep 30; false"];
        git(&repo, &stall);
        let started = Instant::now();
        TEST_DEADLINE.with(|d| d.set(Some(Duration::from_secs(1))));
        let r = super::super::fetch_store_tip(&repo, "origin", "main");
        TEST_DEADLINE.with(|d| d.set(None));
        let err = r.expect_err("a hung fetch must time out");
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    /// One budget covers output collection: a helper that keeps a pipe open
    /// after the direct child exits cannot hold the caller past the deadline.
    // trace:BUG-2824 | ai:claude
    #[test]
    fn bug_2824_child_exit_with_a_held_pipe_returns_at_the_deadline() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & exit 0"]);
        let started = Instant::now();
        let out = output_with_deadline(cmd, Duration::from_secs(1), "sh").unwrap();
        assert!(out.status.success());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// Git stays in the caller's process group, so a terminal Ctrl-C sent to
    /// a foreground store command reaches it too.
    // trace:BUG-2824 | ai:claude
    #[test]
    fn bug_2824_child_shares_the_callers_process_group() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "ps -o pgid= -p $$"]);
        let out = output_with_deadline(cmd, Duration::from_secs(10), "sh").unwrap();
        let pgid: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert_eq!(pgid, unsafe { libc::getpgrp() });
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
