// trace:TASK-3428 | ai:codex
use crate::RetryEtxtbsy;

/// BUG-1288: the wall-clock ceiling a single forge-CLI subprocess (`gh`/`glab`)
/// may run before [`command_output_with_timeout`] gives up on it. Measured
/// cause of this spec's `aida status --full` / `aida awaiting --json` stall:
/// one `gh api .../branches/main/protection` call took 10.5s in this
/// repository while every other `gh` call in the same run finished in under a
/// second — `gh` itself has no request-timeout flag, so an occasional slow
/// endpoint or rate-limit backoff can otherwise consume the whole machine-
/// readable budget on ONE subprocess.
// trace:BUG-1288 | ai:claude
pub(crate) const FORGE_CLI_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Review follow-up (BUG-1288): on unix, kill the CHILD'S WHOLE PROCESS
/// GROUP rather than only the direct child. `command_output_with_timeout`
/// spawns with `process_group(0)` below, which makes the child's own pid its
/// process group id, so any grandchild it forks (a credential-manager
/// helper, a background `git` op) inherits that same group — `killpg` reaps
/// the group in one signal instead of leaving a grandchild alive to hold the
/// stdout/stderr pipe write ends open past the timeout. `pid` must be a pid
/// this process spawned with `process_group(0)` (the only caller), which is
/// what makes it both safe to signal and a valid process-group id.
// trace:BUG-1288 | ai:claude
#[cfg(unix)]
pub(crate) fn kill_process_group(pid: u32) {
    // SAFETY: `pid` is this process's own child (see the doc comment above),
    // and `libc::killpg` is a plain signal-delivery syscall — no pointers,
    // no aliasing concerns.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

// trace:TASK-1535 | ai:codex
pub(crate) enum BoundedCommandOutput {
    Completed(std::process::Output),
    SpawnFailed,
    TimedOut,
}

pub(crate) fn command_output_with_timeout_detail(
    cmd: std::process::Command,
    timeout: std::time::Duration,
) -> BoundedCommandOutput {
    command_output_with_timeout_capped(cmd, timeout, u64::MAX)
}

/// [`command_output_with_timeout_detail`] that also stops reading either
/// pipe after `cap` bytes: the reader keeps `cap + 1` bytes, kills the
/// process group and stops, so a child streaming without end can neither
/// grow this process nor run to the timeout. A captured stream longer than
/// `cap` means the output was cut off.
// trace:TASK-2053 | ai:claude
pub(crate) fn command_output_with_timeout_capped(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    cap: u64,
) -> BoundedCommandOutput {
    run_bounded(cmd, timeout, cap, false, false)
        .map_or(BoundedCommandOutput::SpawnFailed, |(out, _, _)| out)
}

/// [`command_output_with_timeout_detail`] with the spawn error kept: `Err`
/// carries its errno (ENOENT, EACCES); `Ok` never holds
/// [`BoundedCommandOutput::SpawnFailed`].
// trace:STORY-3120 | ai:claude
pub(crate) fn command_output_with_timeout_io(
    cmd: std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<BoundedCommandOutput> {
    run_bounded(cmd, timeout, u64::MAX, false, false).map(|(out, _, _)| out)
}

/// How long a `<cli> --version` availability probe may run. An agent CLI
/// that waits on a TTY, a login or the network in CI used to hold `aida init`
/// until the CI job's 45-minute limit killed it.
// trace:TASK-3965 | ai:claude
pub(crate) const VERSION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Result of [`probe_version`].
// trace:TASK-3965 | ai:claude
pub(crate) enum VersionProbe {
    /// The program exited; its status may still be non-zero.
    Answered(std::process::Output),
    /// The program could not be started (not installed, not executable).
    Missing,
    /// The program was killed after not answering within the bound.
    TimedOut,
}

impl VersionProbe {
    /// The `--version` banner (stdout then stderr) of a successful run.
    pub(crate) fn banner(&self) -> Option<String> {
        match self {
            Self::Answered(out) if out.status.success() => Some(format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )),
            _ => None,
        }
    }
}

/// The one way to run `<program> --version`: stdin is /dev/null, the run is
/// bounded by `timeout`, and the whole process group is killed at the bound.
// trace:TASK-3965 | ai:claude
pub(crate) fn probe_version_within(
    program: impl AsRef<std::ffi::OsStr>,
    timeout: std::time::Duration,
) -> VersionProbe {
    let program = program.as_ref();
    let mut cmd = std::process::Command::new(program);
    cmd.arg("--version").stdin(std::process::Stdio::null());
    match command_output_with_timeout_io(cmd, timeout) {
        Ok(BoundedCommandOutput::Completed(out)) => VersionProbe::Answered(out),
        Ok(BoundedCommandOutput::TimedOut) => {
            eprintln!(
                "Note: {}",
                version_probe_timeout_message(&program.to_string_lossy(), timeout)
            );
            VersionProbe::TimedOut
        }
        Ok(BoundedCommandOutput::SpawnFailed) | Err(_) => VersionProbe::Missing,
    }
}

/// [`probe_version_within`] at [`VERSION_PROBE_TIMEOUT`].
pub(crate) fn probe_version(program: impl AsRef<std::ffi::OsStr>) -> VersionProbe {
    probe_version_within(program, VERSION_PROBE_TIMEOUT)
}

/// True when `program --version` exits 0 within [`VERSION_PROBE_TIMEOUT`].
pub(crate) fn version_probe_available(program: impl AsRef<std::ffi::OsStr>) -> bool {
    probe_version(program).banner().is_some()
}

pub(crate) fn version_probe_timeout_message(program: &str, timeout: std::time::Duration) -> String {
    format!(
        "`{program}` did not answer --version within {}s; treating it as unavailable.",
        timeout.as_secs()
    )
}

/// Retain stderr collected after killing a scheduled child for phase diagnostics.
// trace:BUG-2667 | ai:codex
pub(crate) fn command_output_with_timeout_stderr(
    cmd: std::process::Command,
    timeout: std::time::Duration,
) -> (BoundedCommandOutput, Vec<u8>) {
    run_bounded(cmd, timeout, u64::MAX, false, true).map_or(
        (BoundedCommandOutput::SpawnFailed, Vec::new()),
        |(out, _, timeout_stderr)| (out, timeout_stderr),
    )
}

/// [`command_output_with_timeout_capped`] for a long headless child that
/// launches work in process groups of its own (a reviewer `aida queue work`
/// and its vendor). The child gets its own group, with the stdin `cmd` sets;
/// SIGINT, SIGTERM and SIGHUP this process receives while it
/// runs are forwarded to the child's whole tree, and at the bound, the cap or
/// a forwarded signal's grace the tree is SIGKILLed, descendants in other
/// groups included. Returns the forwarded signal, if any, for the caller to
/// re-raise. `run_review_verb` re-raises it right after one log line, before
/// any outcome is recorded, so the dying worker's request is closed later by
/// the dead-worker reap, not with a forwarded-signal summary. A spawn failure comes back as
/// `Err` with its cause; `Ok` never holds [`BoundedCommandOutput::SpawnFailed`].
// trace:STORY-1917 | ai:claude
pub(crate) fn command_output_with_timeout_forwarding(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    cap: u64,
) -> std::io::Result<(BoundedCommandOutput, Option<i32>)> {
    run_bounded(cmd, timeout, cap, true, false).map(|(out, signal, _)| (out, signal))
}

/// How long a child forwarded a terminal signal may take to exit before its
/// tree is SIGKILLed.
#[cfg(unix)]
const FORWARDED_SIGNAL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Kill a child spawned by [`run_bounded`]: its group, and with `forward`
/// also every group its descendants moved into.
// trace:STORY-1917 | ai:claude
#[cfg(unix)]
fn kill_bounded_child(pid: u32, forward: bool) {
    if forward {
        let tree = crate::exit_signal::collect_process_tree(pid);
        crate::forwarded_signals::signal_child_tree(pid, &tree, libc::SIGKILL);
    } else {
        kill_process_group(pid);
    }
}

/// Pins one of this run's pipes and names it as `/proc/<pid>/fd` links do.
/// The retained duplicate keeps the pipe's inode from being reused while the
/// name is compared.
// trace:TASK-4042 | ai:claude
#[cfg(target_os = "linux")]
fn pipe_identity(
    pipe: &impl std::os::fd::AsFd,
) -> Option<(std::os::fd::OwnedFd, std::path::PathBuf)> {
    use std::os::fd::AsRawFd;
    let keep = pipe.as_fd().try_clone_to_owned().ok()?;
    let name = std::fs::read_link(format!("/proc/self/fd/{}", keep.as_raw_fd())).ok()?;
    name.to_str()?.starts_with("pipe:[").then_some((keep, name))
}

/// `(ppid, starttime)` from `/proc/<pid>/stat`. Split from bytes after the
/// name, which may hold any byte, `)` and invalid UTF-8 included.
#[cfg(target_os = "linux")]
fn proc_stat(pid: u32) -> Option<(u32, u64)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let at = stat.windows(2).rposition(|w| w == b") ")?;
    let mut fields = std::str::from_utf8(&stat[at + 2..]).ok()?.split(' ');
    Some((fields.nth(1)?.parse().ok()?, fields.nth(17)?.parse().ok()?))
}

/// True when `/proc` numbers processes as `pidfd_open` does: `NSpid` is this
/// pid alone. A procfs of an ancestor PID namespace lists two or more.
#[cfg(target_os = "linux")]
fn procfs_is_own_namespace(status: &str, pid: u32) -> bool {
    let ids = status.lines().find_map(|line| line.strip_prefix("NSpid:"));
    ids.is_some_and(|ids| ids.trim() == pid.to_string())
}

/// Pins whatever process has `pid` now. What `/proc/<pid>` says afterwards is
/// about that process whenever a later [`pidfd_signal`] succeeds: the number
/// is not reused before the pinned process is reaped.
#[cfg(target_os = "linux")]
fn pin(pid: u32) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: `pidfd_open` takes integers and returns a new descriptor or -1.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    // SAFETY: a non-negative return is a fresh descriptor nothing else owns.
    (raw >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as libc::c_int) })
}

/// Signals the pinned process (0 only probes); false once it has been reaped.
#[cfg(target_os = "linux")]
fn pidfd_signal(pin: &std::os::fd::OwnedFd, sig: libc::c_int) -> bool {
    use std::os::fd::AsRawFd;
    let none = std::ptr::null::<libc::siginfo_t>();
    // SAFETY: signal delivery only; a null siginfo is allowed.
    unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pin.as_raw_fd(), sig, none, 0) == 0 }
}

/// Pins the untracked children of every tracked process, leader first. Polled
/// while the leader lives, so a helper is known as the run's before the
/// leader's exit reparents it, even one that hides its descriptors.
// trace:TASK-4042 | ai:claude
#[cfg(target_os = "linux")]
fn track_descendants(tracked: &mut Vec<(u32, std::os::fd::OwnedFd)>) {
    let mut next = 0;
    while next < tracked.len() && tracked.len() < 64 {
        let parent = tracked[next].0;
        next += 1;
        let tasks = std::fs::read_dir(format!("/proc/{parent}/task"));
        for task in tasks.into_iter().flatten().flatten() {
            let kids = std::fs::read_to_string(task.path().join("children"));
            for kid in kids.iter().flat_map(|kids| kids.split_ascii_whitespace()) {
                let kid = kid.parse().unwrap_or(parent);
                let fresh = tracked.iter().all(|t| t.0 != kid);
                // Pinned first, then checked: a reused number is not a child.
                let pinned = fresh.then(|| pin(kid)).flatten();
                let child = |_: &_| proc_stat(kid).is_some_and(|s| s.0 == parent);
                tracked.extend(pinned.filter(child).map(|fd| (kid, fd)));
            }
        }
    }
}

/// SIGKILLs this run's processes that still write to one of `pipes`.
///
/// TASK-4042: a descriptor can be passed to anyone, so a holder must also be
/// the run's: tracked, or started no earlier than the leader (`since`), as
/// every ancestor up to a tracked process or to an ancestor of this process,
/// where the run's orphans are reparented. A tracked process with unreadable
/// descriptors is killed too. Each process is pinned before it is read and
/// signalled only through that pin; with no pin or a foreign procfs, nothing
/// is sent. Read ends are skipped: a sibling thread's child holds them.
// trace:TASK-4042 | ai:claude
#[cfg(target_os = "linux")]
fn kill_run_holders(
    pipes: &[&std::path::Path],
    tracked: &[(u32, std::os::fd::OwnedFd)],
    since: u64,
) {
    use std::os::unix::fs::PermissionsExt;
    let own = std::process::id();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    if !procfs_is_own_namespace(&status, own) {
        return;
    }
    let mut reapers = vec![1];
    let mut up = own;
    while let Some((ppid, _)) = proc_stat(up).filter(|s| s.0 > 1 && reapers.len() < 64) {
        reapers.push(ppid);
        up = ppid;
    }
    let live = |t: &(u32, std::os::fd::OwnedFd), pid| t.0 == pid && pidfd_signal(&t.1, 0);
    let member = |pid: u32| tracked.iter().any(|t| live(t, pid));
    let owned = |mut pid: u32| {
        for _ in 0..64 {
            match proc_stat(pid) {
                _ if member(pid) => return true,
                Some((up, start)) if start >= since && up != own => {
                    if reapers.contains(&up) {
                        return true;
                    }
                    pid = up;
                }
                _ => return false,
            }
        }
        false
    };
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let pid = entry.file_name().to_str().and_then(|n| n.parse().ok());
        let Some((pid, pinned)) = pid.filter(|p| *p != own).and_then(|p| Some((p, pin(p)?))) else {
            continue;
        };
        // Per thread: an exited main thread hides the process-level directory.
        let (mut hidden, mut writes) = (true, false);
        let tasks = std::fs::read_dir(format!("/proc/{pid}/task"));
        for task in tasks.into_iter().flatten().flatten() {
            let Ok(fds) = std::fs::read_dir(task.path().join("fd")) else {
                continue;
            };
            hidden = false;
            writes |= fds.flatten().any(|fd| {
                let fd = fd.path();
                std::fs::symlink_metadata(&fd).is_ok_and(|m| m.permissions().mode() & 0o200 != 0)
                    && std::fs::read_link(&fd).is_ok_and(|name| pipes.contains(&name.as_path()))
            });
        }
        if (writes && owned(pid)) || (hidden && member(pid)) {
            pidfd_signal(&pinned, libc::SIGKILL);
        }
    }
}

/// Test hooks (TASK-3792), kept in a cfg(test) module so the ambient-input
/// inventory never sees them as production inputs.
#[cfg(test)]
pub(crate) mod test_hooks {
    /// Every child [`super::run_bounded`] spawns while a scoped read deadline
    /// is active carries this variable, so a fixture's fake binary can count
    /// the spawns that ran without one.
    pub(crate) const SCOPED_DEADLINE_SPAWN_ENV: &str = "AIDA_TEST_SCOPED_DEADLINE_SPAWN";
}

fn run_bounded(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
    cap: u64,
    forward: bool,
    retain_timeout_stderr: bool,
) -> std::io::Result<(BoundedCommandOutput, Option<i32>, Vec<u8>)> {
    use std::io::Read;

    // TASK-3792: a scoped read deadline (`aida pr train --check --timeout`)
    // tightens every bounded run made under it, whatever its own ceiling,
    // and nothing is spawned once it has passed: the caller reads that as a
    // timeout, never as a result.
    // trace:TASK-3792 | ai:claude
    let scoped = crate::forge_lookup::forge_lookup_deadline();
    let timeout = match scoped {
        Some(deadline) => {
            timeout.min(deadline.saturating_duration_since(std::time::Instant::now()))
        }
        None => timeout,
    };
    if scoped.is_some() && timeout.is_zero() {
        return Ok((BoundedCommandOutput::TimedOut, None, Vec::new()));
    }
    #[cfg(test)]
    if scoped.is_some() {
        cmd.env(test_hooks::SCOPED_DEADLINE_SPAWN_ENV, "1");
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // Installed before the spawn so a signal during it is forwarded too.
    #[cfg(unix)]
    let mut forwarding = if forward {
        Some(crate::forwarded_signals::Forwarding::install()?)
    } else {
        None
    };
    #[cfg(not(unix))]
    let _ = forward;

    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // BUG-1735: a bare spawn here turns a transient ETXTBSY into
        // `SpawnFailed`, which discards the errno and reads as "could not
        // start". Every bounded-run caller inherits that, so the retry
        // belongs in the wrapper, not at each call site.
        // trace:BUG-1735 | ai:claude
        .spawn_retrying_etxtbsy()?;
    let start = std::time::Instant::now();
    crate::forge_calls::record_command(&cmd);
    // Only used to target the kill below; on non-unix targets nothing reads
    // it, so it is cfg-gated too rather than left as a dead binding.
    #[cfg(unix)]
    let pid = child.id();
    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    // trace:TASK-4042 | ai:claude
    #[cfg(target_os = "linux")]
    let pipe_ids = [pipe_identity(&stdout_pipe), pipe_identity(&stderr_pipe)];
    #[cfg(target_os = "linux")]
    let run_start = proc_stat(pid).map_or(u64::MAX, |stat| stat.1);
    #[cfg(target_os = "linux")]
    let mut tracked = Vec::from_iter(pin(pid).map(|fd| (pid, fd)));
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    // trace:TASK-2053 | ai:claude
    let read_capped = move |pipe: &mut dyn Read| {
        let mut buf = Vec::new();
        let _ = pipe.take(cap.saturating_add(1)).read_to_end(&mut buf);
        if buf.len() as u64 > cap {
            #[cfg(unix)]
            kill_bounded_child(pid, forward);
        }
        buf
    };
    std::thread::spawn(move || {
        let _ = stdout_tx.send(read_capped(&mut stdout_pipe));
    });
    // A detached descendant can keep stderr open after the kill. Keep a
    // bounded snapshot while reading so the scheduled child can still report
    // its progress if the reader never reaches EOF.
    const STDERR_SNAPSHOT_LIMIT: usize = 64 * 1024;
    let stderr_snapshot =
        retain_timeout_stderr.then(|| std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
    let reader_snapshot = stderr_snapshot.clone();
    std::thread::spawn(move || {
        let stderr = if let Some(snapshot) = reader_snapshot {
            let mut pipe = stderr_pipe.take(cap.saturating_add(1));
            let mut stderr = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        stderr.extend_from_slice(&chunk[..n]);
                        if let Ok(mut snapshot) = snapshot.lock() {
                            let remaining = STDERR_SNAPSHOT_LIMIT - snapshot.len();
                            snapshot.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if stderr.len() as u64 > cap {
                #[cfg(unix)]
                kill_bounded_child(pid, forward);
            }
            stderr
        } else {
            read_capped(&mut stderr_pipe)
        };
        let _ = stderr_tx.send(stderr);
    });
    let mut killed = false;
    // BUG-1993: back off from 1 ms to 20 ms. A flat 20 ms poll added up to
    // 20 ms to every short bounded call (most git probes finish in ~10 ms),
    // which `aida show` pays several times per run.
    // trace:BUG-1993 | ai:claude
    let mut poll = std::time::Duration::from_millis(1);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut interrupted: Option<i32> = None;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut interrupt_deadline: Option<std::time::Instant> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                #[cfg(target_os = "linux")]
                track_descendants(&mut tracked);
                // trace:STORY-1917 | ai:claude
                #[cfg(unix)]
                if let Some(sig) = forwarding.as_mut().and_then(|f| f.take()) {
                    let tree = crate::exit_signal::collect_process_tree(pid);
                    crate::forwarded_signals::signal_child_tree(pid, &tree, sig);
                    interrupted = Some(sig);
                    interrupt_deadline
                        .get_or_insert(std::time::Instant::now() + FORWARDED_SIGNAL_GRACE);
                }
                if start.elapsed() >= timeout
                    || interrupt_deadline.is_some_and(|d| std::time::Instant::now() >= d)
                {
                    killed = true;
                    #[cfg(unix)]
                    kill_bounded_child(pid, forward);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(poll);
                poll = (poll * 2).min(std::time::Duration::from_millis(20));
            }
            // BUG-1288 fix-up: a `try_wait` error leaves the child un-reaped
            // exactly like the timeout branch above — kill and wait it here
            // too, or it leaks as an orphan/zombie every time this arm is
            // hit instead of only on the timeout path.
            // trace:BUG-1288 | ai:claude
            Err(_) => {
                killed = true;
                #[cfg(unix)]
                kill_bounded_child(pid, forward);
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // Bounded on the kill path (short — the group is already dead or dying,
    // this is only a safety net for a descendant that escaped it), generous
    // on the normal-exit path (the child already closed its own pipe ends;
    // this bound exists so a hypothetical stuck reader still can't hang the
    // caller forever, not because it is expected to be hit).
    //
    // TASK-3792: a descendant that inherited the pipes can hold them after the
    // leader exits, so the caller's timeout still bounds the read: when it (or
    // the generous wait) passes with a pipe open, the rest of the group is
    // killed, and a read cut off by the timeout is a timeout, not a result.
    // trace:TASK-3792 | ai:claude
    let read_deadline = {
        let now = std::time::Instant::now();
        if killed {
            now + std::time::Duration::from_millis(500)
        } else {
            let generous = now + std::time::Duration::from_secs(30);
            start
                .checked_add(timeout)
                .map_or(generous, |bound| bound.min(generous))
        }
    };
    let recv_until = |rx: &std::sync::mpsc::Receiver<Vec<u8>>, until: std::time::Instant| {
        rx.recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
            .ok()
    };
    let mut stdout = recv_until(&stdout_rx, read_deadline);
    let mut stderr = recv_until(&stderr_rx, read_deadline);
    let mut status = status;
    if stdout.is_none() || stderr.is_none() {
        #[cfg(unix)]
        if !killed {
            kill_bounded_child(pid, forward);
        }
        // TASK-4042: the leader may be reaped by now and a holder may sit in
        // a group of its own, out of reach of both the tree walk and the
        // group kill. Whatever still writes to an unfinished pipe is killed
        // by identity; a forking holder gets a few passes.
        // trace:TASK-4042 | ai:claude
        #[cfg(target_os = "linux")]
        {
            let open: Vec<&std::path::Path> = [stdout.is_none(), stderr.is_none()]
                .iter()
                .zip(&pipe_ids)
                .filter_map(|(open, id)| id.as_ref().filter(|_| *open).map(|id| id.1.as_path()))
                .collect();
            for _ in 0..3 {
                track_descendants(&mut tracked);
                kill_run_holders(&open, &tracked, run_start);
            }
        }
        let grace = std::time::Instant::now() + std::time::Duration::from_millis(500);
        stdout = stdout.or_else(|| recv_until(&stdout_rx, grace));
        stderr = stderr.or_else(|| recv_until(&stderr_rx, grace));
        if !killed && start.elapsed() >= timeout {
            status = None;
        }
    }
    let stdout = stdout.unwrap_or_default();
    let stderr = stderr.unwrap_or_else(|| {
        stderr_snapshot
            .and_then(|snapshot| snapshot.try_lock().ok().map(|bytes| bytes.clone()))
            .unwrap_or_default()
    });
    match status {
        Some(status) => Ok((
            BoundedCommandOutput::Completed(std::process::Output {
                status,
                stdout,
                stderr,
            }),
            interrupted,
            Vec::new(),
        )),
        None => Ok((BoundedCommandOutput::TimedOut, interrupted, stderr)),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod task_3792_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// True once `pid` is gone, or a zombie with no thread left running.
    fn stopped(pid: &str) -> bool {
        let threads = std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, |t| t.count());
        let stat = std::fs::read(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat.rsplit(|b| *b == b')').next().unwrap_or_default();
        threads <= 1 && (stat.is_empty() || state.starts_with(b" Z"))
    }

    fn wait_stopped(pid: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        while !stopped(pid) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        stopped(pid)
    }

    // The leader exits at once; a child it forked keeps stdout and stderr.
    // The timeout still bounds the call, and the child is killed.
    // trace:TASK-3792 | ai:claude
    #[test]
    fn task_3792_exited_leader_with_inherited_pipes_is_bounded_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child");
        let mut cmd = std::process::Command::new("sh");
        cmd.args([
            "-c",
            "sleep 30 & echo $! > \"$1\"; echo partial; exit 0",
            "sh",
        ])
        .arg(&pid_file);
        let started = Instant::now();
        let out = command_output_with_timeout_detail(cmd, Duration::from_secs(1));
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        assert!(matches!(out, BoundedCommandOutput::TimedOut));
        let child = std::fs::read_to_string(&pid_file).unwrap();
        assert!(wait_stopped(child.trim()), "inherited-pipe child survived");

        // Control: a leader whose children close the pipes completes.
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 1 >/dev/null 2>&1 & echo done"]);
        match command_output_with_timeout_detail(cmd, Duration::from_secs(5)) {
            BoundedCommandOutput::Completed(out) => {
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
            }
            _ => panic!("a finished leader with closed pipes must complete"),
        }
    }

    // The leader exits at once; its helper moved into a session of its own
    // and holds both pipes, where neither the tree walk nor the group kill
    // reaches it. The timeout still bounds the call and kills the helper.
    // trace:TASK-4042 | ai:claude
    #[test]
    fn task_4042_exited_leader_with_setsid_pipe_holder_is_bounded_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        for forwarding in [false, true] {
            let pid_file = dir.path().join(format!("helper-{forwarding}"));
            let mut cmd = std::process::Command::new("sh");
            cmd.args([
                "-c",
                "setsid sh -c 'echo $$ > \"$1\"; exec sleep 30' sh \"$1\" & \
                 until [ -s \"$1\" ]; do sleep 0.01; done; echo partial; exit 0",
                "sh",
            ])
            .arg(&pid_file)
            .stdin(std::process::Stdio::null());
            let started = Instant::now();
            let out = if forwarding {
                let bound = Duration::from_secs(1);
                command_output_with_timeout_forwarding(cmd, bound, u64::MAX)
                    .unwrap()
                    .0
            } else {
                command_output_with_timeout_detail(cmd, Duration::from_secs(1))
            };
            let elapsed = started.elapsed();
            assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
            assert!(matches!(out, BoundedCommandOutput::TimedOut));
            let helper = std::fs::read_to_string(&pid_file).unwrap();
            let helper = helper.trim();
            assert!(wait_stopped(helper), "setsid pipe holder survived");
        }
    }

    /// Runs, in `dir`, a leader that backgrounds the shell command `helper`,
    /// lingers to be polled and exits. Returns the helper's pid after a timeout.
    fn detached_helper_run(dir: &std::path::Path, helper: &str) -> String {
        let script =
            format!("echo $$ > leader; {helper} & echo $! > helper; sleep 0.3; echo partial");
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", &script]).current_dir(dir);
        cmd.stdin(std::process::Stdio::null());
        let out = command_output_with_timeout_detail(cmd, Duration::from_secs(1));
        assert!(matches!(out, BoundedCommandOutput::TimedOut));
        let helper = std::fs::read_to_string(dir.join("helper")).unwrap();
        helper.trim().to_owned()
    }

    // Finding 1: an already-running process handed the run's stdout survives.
    // trace:TASK-4042 | ai:claude
    #[test]
    fn task_4042_external_descriptor_recipient_survives() {
        let dir = tempfile::tempdir().unwrap();
        let take =
            "until [ -s leader ]; do sleep 0.01; done; exec sleep 30 3>/proc/$(cat leader)/fd/1";
        let mut service = std::process::Command::new("sh");
        let mut service = service
            .args(["-c", take])
            .current_dir(&dir)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let helper = detached_helper_run(dir.path(), "setsid sleep 30");
        assert!(wait_stopped(&helper), "detached helper survived");
        let held = std::fs::read_link(format!("/proc/{}/fd/3", service.id())).unwrap();
        assert!(held.to_string_lossy().starts_with("pipe:["), "{held:?}");
        assert!(service.try_wait().unwrap().is_none(), "recipient killed");
        service.kill().unwrap();
        service.wait().unwrap();
    }

    // Finding 2: a procfs that numbers this process differently is refused.
    // trace:TASK-4042 | ai:claude
    #[test]
    fn task_4042_refuses_a_procfs_of_another_pid_namespace() {
        assert!(!procfs_is_own_namespace("Name:\tx\nNSpid:\t4242\t7\n", 7));
        assert!(!procfs_is_own_namespace("Name:\tx\n", 7));
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        assert!(procfs_is_own_namespace(&status, std::process::id()));
    }

    // Finding 3: a reaped process's pin refuses; a dead pid cannot be pinned.
    // trace:TASK-4042 | ai:claude
    #[test]
    fn task_4042_signals_only_through_a_live_pin() {
        let mut child = std::process::Command::new("sleep");
        let mut child = child.arg("30").spawn().unwrap();
        let held = pin(child.id()).unwrap();
        assert!(pidfd_signal(&held, 0));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!pidfd_signal(&held, libc::SIGKILL), "stale pin signalled");
        assert!(pin(child.id()).is_none(), "pinned a reaped pid");
    }

    // Finding 4: the helper's main thread exits and a worker keeps the pipes.
    // trace:TASK-4042 | ai:claude
    #[test]
    fn task_4042_holder_whose_main_thread_exited_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let helper = "setsid python3 -c 'import threading, time, ctypes; \
            threading.Thread(target=time.sleep, args=(30,)).start(); \
            ctypes.CDLL(None).pthread_exit(None)'";
        let helper = detached_helper_run(dir.path(), helper);
        assert!(wait_stopped(&helper), "worker thread survived");
    }

    // Finding 5: the helper's name is not UTF-8.
    // trace:TASK-4042 | ai:claude
    #[test]
    fn task_4042_holder_with_a_non_utf8_name_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let helper =
            "n=$(printf 'sl\\377p'); cp \"$(command -v sleep)\" \"$n\"; setsid \"./$n\" 30";
        let helper = detached_helper_run(dir.path(), helper);
        assert!(wait_stopped(&helper), "non-UTF-8 holder survived");
    }

    // Finding 6: running an unreadable binary hides the helper's descriptors.
    // trace:TASK-4042 | ai:claude
    #[test]
    fn task_4042_holder_with_hidden_descriptors_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let helper = "cp \"$(command -v sleep)\" hid; chmod 111 hid; setsid ./hid 30";
        let helper = detached_helper_run(dir.path(), helper);
        assert!(wait_stopped(&helper), "hidden-descriptor holder survived");
    }
}
