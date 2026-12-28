//! Process supervision for the operator's script deputy.
// trace:STORY-2775 | ai:codex
use super::Queue;
use crate::deputy::progress::{diagnostic, Progress};
use aida_core::proc_identity::{observe, ProcIdentity, Verdict};
use anyhow::{Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::{fs::OpenOptionsExt, process::ExitStatusExt};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize)]
struct State {
    pid: u32,
    identity: Option<ProcIdentity>,
    restarts: u64,
}

pub(crate) fn record_exit(q: &Queue, reason: &str) -> Result<()> {
    let line = format!(
        "{} deputy {:?}: {}",
        chrono::Utc::now().to_rfc3339(),
        q.name,
        reason.replace(['\r', '\n'], " ")
    );
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(q.root.join("runner.log"))
        .context("open runner.log")?;
    writeln!(log, "{line}")?;
    Ok(())
}

pub(crate) fn write_status(q: &Queue, out: &mut dyn Write) -> Result<()> {
    // trace:TASK-4407 | ai:codex
    let state = match std::fs::read(q.root.join("loop.json")) {
        Ok(bytes) => match serde_json::from_slice::<State>(&bytes) {
            Ok(state) => Some(state),
            Err(_) => return Ok(writeln!(out, "loop: unknown (invalid loop.json)")?),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Ok(writeln!(out, "loop: unknown (cannot read loop.json: {e})")?),
    };
    if let Some(s) = state.filter(|s| {
        // Informational status requires the recorded boot and PID coordinates.
        // Legacy/incomplete records cannot establish a live loop.
        // trace:STORY-2775 | ai:codex
        s.identity
            .as_ref()
            .is_some_and(|id| id.pid == s.pid && observe(id, true) == Verdict::Alive)
    }) {
        writeln!(out, "loop: live, pid {}, restarts {}", s.pid, s.restarts)?;
    } else {
        writeln!(out, "loop: off")?;
    }
    Ok(())
}

fn next_delay(previous: Duration, uptime: Duration) -> Duration {
    if uptime >= Duration::from_secs(600) {
        Duration::from_secs(1)
    } else {
        (previous * 2).min(Duration::from_secs(60))
    }
}

pub(crate) fn run(q: &Queue, progress: Progress) -> Result<()> {
    // trace:BUG-2654 | ai:codex
    let program = crate::stale_binary::service_program()?;
    let mut command = Command::new(&program);
    command.env("AIDA_BIN", &program);
    command.args(std::env::args_os().skip(1).filter(|a| a != "--loop"));
    run_command(q, &mut command, progress)
}

fn run_command(q: &Queue, command: &mut Command, progress: Progress) -> Result<()> {
    // A separate lock spans runner exits and backoff. Never unlink lock files:
    // unlinking a flock inode would allow a second owner on a replacement inode.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(q.root.join("loop.lock"))?;
    lock.try_lock_exclusive()
        .context("a supervisor for this deputy is already running")?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut handlers = Vec::new();
    // Terminal hangup ends the supervisor too: a replacement runner cannot
    // pass terminal admission after the controlling terminal has gone away.
    // trace:STORY-2775 | ai:codex
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        handlers.push(signal_hook::flag::register(signal, stop.clone())?);
    }
    let result = supervise(q, &stop, command, progress);
    for handler in handlers {
        signal_hook::low_level::unregister(handler);
    }
    let _ = std::fs::remove_file(q.root.join("loop.json"));
    result
}

fn supervise(
    q: &Queue,
    stop: &AtomicBool,
    command: &mut Command,
    progress: Progress,
) -> Result<()> {
    let mut state = State {
        pid: std::process::id(),
        identity: ProcIdentity::capture(std::process::id()).ok(),
        restarts: 0,
    };
    let mut delay = Duration::ZERO;
    while !stop.load(Ordering::SeqCst) {
        let tmp = q.root.join(format!(".loop.{}.tmp", uuid::Uuid::new_v4()));
        crate::deputy::write_private_new(&tmp, &serde_json::to_vec(&state)?)?;
        std::fs::rename(tmp, q.root.join("loop.json"))?;
        let began = Instant::now();
        let (reason, failed) = match command.spawn() {
            Err(e) => (format!("spawn failed: {e}"), true),
            Ok(mut child) => {
                // The child inherits the foreground process group and terminal.
                // Forward TERM also when only the supervisor PID was targeted.
                let mut forwarded = false;
                let status = loop {
                    if stop.load(Ordering::SeqCst) && !forwarded {
                        unsafe {
                            libc::kill(child.id() as i32, libc::SIGTERM);
                        }
                        forwarded = true;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => break status,
                        Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                        Err(e) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(e.into());
                        }
                    }
                };
                (
                    format!(
                        "rc={:?} signal={:?} uptime={}s",
                        status.code(),
                        status.signal(),
                        began.elapsed().as_secs()
                    ),
                    !status.success(),
                )
            }
        };
        record_exit(q, &reason)?;
        // trace:STORY-2853 | ai:claude
        let message = format!("script deputy {:?} runner exited: {reason}", q.name);
        if failed && !stop.load(Ordering::SeqCst) {
            diagnostic(chrono::Utc::now(), format_args!("{message}"));
        } else {
            progress.event(chrono::Utc::now(), format_args!("{message}"));
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        delay = next_delay(delay, began.elapsed()).max(Duration::from_secs(1));
        let until = Instant::now() + delay;
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if !stop.load(Ordering::SeqCst) {
            state.restarts += 1;
        }
    }
    Ok(())
}

// These subprocess fixtures depend on Linux procfs and POSIX shell signals.
// trace:STORY-2775 | ai:codex
#[cfg(target_os = "linux")]
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn story_2775_status_requires_matching_process_identity() {
        let dir = tempfile::tempdir().unwrap();
        let q = super::super::queue_in(&dir.path().join("queues"), "test").unwrap();
        q.ensure().unwrap();
        let mut state = State {
            pid: std::process::id(),
            identity: Some(ProcIdentity::capture(std::process::id()).unwrap()),
            restarts: 3,
        };
        let status = |state: &State| {
            std::fs::write(q.root.join("loop.json"), serde_json::to_vec(state).unwrap()).unwrap();
            let mut out = Vec::new();
            write_status(&q, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(status(&state).contains("restarts 3"));
        state.identity.as_mut().unwrap().starttime += 1;
        assert_eq!(status(&state), "loop: off\n");
        state.identity = Some(ProcIdentity::capture(std::process::id()).unwrap());
        state.pid += 1;
        assert_eq!(status(&state), "loop: off\n");
        std::fs::write(
            q.root.join("loop.json"),
            serde_json::to_vec(&serde_json::json!({
                "pid": std::process::id(), "identity": "linux-starttime:1", "restarts": 3
            }))
            .unwrap(),
        )
        .unwrap();
        let mut out = Vec::new();
        write_status(&q, &mut out).unwrap();
        assert_eq!(out, b"loop: unknown (invalid loop.json)\n");
    }

    #[test]
    fn story_2775_broken_stderr_preserves_exit_reason() {
        const CHILD_ROOT: &str = "AIDA_TEST_2775_BROKEN_STDERR_ROOT";
        let environment = aida_core::exec_context::Environment::capture();
        if let Some(root) = environment.get(CHILD_ROOT) {
            let q = super::super::queue_in(std::path::Path::new(root), "test").unwrap();
            record_exit(&q, "rc=7 reason=runner stopped").unwrap();
            diagnostic(
                chrono::Utc::now(),
                format_args!("rc=7 reason=runner stopped"),
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queues");
        let q = super::super::queue_in(&base, "test").unwrap();
        q.ensure().unwrap();
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(reader);
        let stderr: std::os::fd::OwnedFd = writer.into();
        let output = Command::new("/proc/self/exe")
            .args([
                "--exact",
                "deputy_shell::supervisor::tests::story_2775_broken_stderr_preserves_exit_reason",
                "--nocapture",
            ])
            .env(CHILD_ROOT, &base)
            .stderr(std::process::Stdio::from(stderr))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let log = std::fs::read_to_string(q.root.join("runner.log")).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("rc=7 reason=runner stopped"), "{log}");
    }

    #[test]
    fn story_2775_operator_signals_stop_supervisor() {
        const CHILD_ROOT: &str = "AIDA_TEST_2775_ROOT";
        let environment = aida_core::exec_context::Environment::capture();
        if let Some(root) = environment.get(CHILD_ROOT) {
            let q = super::super::queue_in(std::path::Path::new(root), "test").unwrap();
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "echo $$ > child.pid; exec sleep 30"])
                .current_dir(&q.root);
            run_command(&q, &mut command, Progress::default()).unwrap();
            return;
        }
        // HUP to the supervisor alone must reap the runner without restarting.
        // trace:STORY-2775 | ai:codex
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("queues");
            let q = super::super::queue_in(&base, "test").unwrap();
            q.ensure().unwrap();
            // Exercise the empty PID file a shell redirection can expose before echo writes.
            // trace:BUG-2743 | ai:codex
            let pid_path = q.root.join("child.pid");
            std::fs::File::create(&pid_path).unwrap();
            let mut child = Command::new("/proc/self/exe")
                .args([
                    "--exact",
                    "deputy_shell::supervisor::tests::story_2775_operator_signals_stop_supervisor",
                    "--nocapture",
                ])
                .env(CHILD_ROOT, &base)
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            let runner_pid = loop {
                if let Some(pid) = std::fs::read_to_string(&pid_path)
                    .ok()
                    .and_then(|contents| contents.trim().parse::<u32>().ok())
                {
                    break pid;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("supervisor child did not write a parseable PID");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            unsafe {
                libc::kill(child.id() as i32, signal);
            }
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    unsafe {
                        libc::kill(runner_pid as i32, libc::SIGKILL);
                    }
                    panic!("supervisor failed to stop");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(status.success(), "{status}");
            assert!(aida_core::liveness::process_start_identity(runner_pid).is_none());
            assert!(!q.root.join("loop.json").exists());
            let lock = std::fs::OpenOptions::new()
                .write(true)
                .open(q.root.join("loop.lock"))
                .unwrap();
            lock.try_lock_exclusive().unwrap();
            let log = std::fs::read_to_string(q.root.join("runner.log")).unwrap();
            assert_eq!(log.lines().count(), 1, "{log}");
        }
    }

    fn exercise(
        script: &str,
        stop_after: impl Fn(&Queue) -> bool + Send + 'static,
    ) -> (String, String) {
        let dir = tempfile::tempdir().unwrap();
        let q = super::super::queue_in(&dir.path().join("queues"), "test").unwrap();
        q.ensure().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let monitor_stop = stop.clone();
        let monitor_q = q.clone();
        let monitor = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            while !stop_after(&monitor_q) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            monitor_stop.store(true, Ordering::SeqCst);
        });
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command.current_dir(&q.root);
        supervise(&q, &stop, &mut command, Progress::default()).unwrap();
        monitor.join().unwrap();
        let log = std::fs::read_to_string(q.root.join("runner.log")).unwrap();
        let mut status = Vec::new();
        write_status(&q, &mut status).unwrap();
        (log, String::from_utf8(status).unwrap())
    }

    #[test]
    fn story_2775_restarts_clean_and_signal_exits() {
        for script in ["exit 0", "kill -KILL $$"] {
            let (log, status) = exercise(script, |q| {
                std::fs::read_to_string(q.root.join("runner.log"))
                    .is_ok_and(|s| s.lines().count() >= 2)
            });
            assert!(log.lines().count() >= 2, "{log}");
            assert!(status.contains("restarts 1"), "{status}");
            if script == "exit 0" {
                assert!(log.contains("rc=Some(0)"));
            } else {
                assert!(log.contains("signal=Some(9)"));
            }
        }
    }

    #[test]
    fn story_2775_stop_reaps_live_runner() {
        let (log, _) = exercise("exec sleep 30", |q| q.root.join("loop.json").exists());
        assert!(log.contains("signal=Some(15)"), "{log}");
        assert_eq!(log.lines().count(), 1);
    }

    #[test]
    fn story_2775_stop_during_backoff_does_not_restart() {
        let (log, status) = exercise("exit 7", |q| q.root.join("runner.log").exists());
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains("rc=Some(7)"));
        assert!(status.contains("restarts 0"));
    }

    #[test]
    fn story_2775_backoff_caps_and_resets() {
        let mut delay = Duration::ZERO;
        let mut observed = Vec::new();
        for _ in 0..9 {
            delay = next_delay(delay, Duration::ZERO).max(Duration::from_secs(1));
            observed.push(delay.as_secs());
        }
        assert_eq!(observed, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(
            next_delay(delay, Duration::from_secs(600)),
            Duration::from_secs(1)
        );
    }
}
