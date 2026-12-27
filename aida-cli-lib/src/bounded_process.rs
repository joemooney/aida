// trace:TASK-3428 | ai:codex
use crate::RetryEtxtbsy;

// trace:STORY-4170 | ai:codex
#[derive(Debug)]
struct PostSpawnError(std::io::Error);

impl std::fmt::Display for PostSpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for PostSpawnError {}

fn mark_post_spawn(error: std::io::Error) -> std::io::Error {
    std::io::Error::new(error.kind(), PostSpawnError(error))
}

pub(crate) fn is_post_spawn_error(error: &std::io::Error) -> bool {
    matches!(error.get_ref(), Some(cause) if cause.is::<PostSpawnError>())
}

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
    kill_owned_group(pid, "");
}

// trace:BUG-3054 | ai:codex
#[cfg(unix)]
pub(crate) fn kill_owned_group(pid: u32, reason: &str) {
    // SAFETY: `pid` is this process's own child (see the doc comment above),
    // and `libc::killpg` is a plain signal-delivery syscall — no pointers,
    // no aliasing concerns.
    unsafe {
        let rc = libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        crate::forwarded_signals::record(-(pid as i32), &[], libc::SIGKILL, reason, rc);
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
    run_bounded(cmd, timeout, cap, None, false)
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
    run_bounded(cmd, timeout, u64::MAX, None, false).map(|(out, _, _)| out)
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
    run_bounded(cmd, timeout, u64::MAX, None, true).map_or(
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
    reason: &'static str,
) -> std::io::Result<(BoundedCommandOutput, Option<i32>)> {
    run_bounded(cmd, timeout, cap, Some(reason), false).map(|(out, signal, _)| (out, signal))
}

/// How long a child forwarded a terminal signal may take to exit before its
/// tree is SIGKILLed.
#[cfg(unix)]
const FORWARDED_SIGNAL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Kill a child spawned by [`run_bounded`]: its group, and with `forward`
/// also every group its descendants moved into.
// trace:STORY-1917 | ai:claude
#[cfg(unix)]
fn kill_bounded_child(pid: u32, forward: Option<&'static str>) {
    if let Some(reason) = forward {
        let tree = crate::exit_signal::collect_process_tree(pid);
        crate::forwarded_signals::signal_child_tree(pid, &tree, libc::SIGKILL, reason);
    } else {
        kill_process_group(pid);
    }
}

// Keep the leader's PID reserved until cleanup and the readers can no longer
// signal it. Helpers that leave its group and escape the existing tree walk may survive.
// trace:TASK-4042 | ai:codex
#[cfg(unix)]
struct Leader {
    pid: u32,
    reaped: std::sync::Mutex<bool>,
    #[cfg(test)]
    before_kill: Option<fn(u32)>,
    #[cfg(test)]
    hook: Option<test_hooks::Hook>,
}

#[cfg(unix)]
impl Leader {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            reaped: std::sync::Mutex::new(false),
            #[cfg(test)]
            before_kill: test_hooks::BEFORE_KILL.get(),
            #[cfg(test)]
            hook: test_hooks::HOOK.take(),
        }
    }

    fn with_unreaped<T>(&self, op: impl FnOnce(std::io::Result<Option<()>>) -> T) -> Option<T> {
        self.check(&mut self.reaped.lock().unwrap()).map(op)
    }

    fn check(&self, reaped: &mut bool) -> Option<std::io::Result<Option<()>>> {
        if !*reaped {
            let observed = self.observe(libc::WNOHANG);
            *reaped = observed.is_none();
            return observed;
        }
        None
    }
    // None means ECHILD: the PID is no longer reserved by this child.
    fn observe(&self, options: libc::c_int) -> Option<std::io::Result<Option<()>>> {
        loop {
            // SAFETY: waitid writes into info; WNOWAIT keeps the leader unreaped.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let flags = libc::WEXITED | libc::WNOWAIT | options;
            // SAFETY: info is writable and pid is the spawned child's ID.
            if unsafe { libc::waitid(libc::P_PID, self.pid as libc::id_t, &mut info, flags) } == 0 {
                // SAFETY: waitid set si_pid, or it stayed zero if the child is running.
                return Some(Ok((unsafe { info.si_pid() } != 0).then_some(())));
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) => return None,
                _ => return Some(Err(err)),
            }
        }
    }

    #[cfg(test)]
    fn event(&self, event: &str) {
        if let Some(hook) = &self.hook {
            hook(event);
        }
    }

    fn kill(&self, forward: Option<&'static str>, child: Option<&mut std::process::Child>) {
        self.with_unreaped(|_| {
            #[cfg(test)]
            self.event(if child.is_none() { "kill" } else { "" });
            #[cfg(test)]
            if let Some(hook) = self.before_kill {
                hook(self.pid);
            }
            kill_bounded_child(self.pid, forward);
            if let Some(child) = child {
                let _ = child.kill();
            }
        });
    }

    fn reap(&self, child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
        // Disable signals before the real wait, even if it returns ECHILD.
        if std::mem::replace(&mut *self.reaped.lock().unwrap(), true) {
            return None;
        }
        child.wait().ok()
    }
}

/// Test hooks (TASK-3792), kept in a cfg(test) module so the ambient-input
/// inventory never sees them as production inputs.
#[cfg(test)]
pub(crate) mod test_hooks {
    #[cfg(unix)]
    pub(super) type Hook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;
    #[cfg(unix)]
    thread_local! {
        pub(super) static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
        pub(super) static BEFORE_KILL: std::cell::Cell<Option<fn(u32)>> = const { std::cell::Cell::new(None) };
    }
    // trace:BUG-2402 | ai:codex
    pub(crate) static FAIL_STDERR_SPAWN: std::sync::atomic::AtomicU8 =
        std::sync::atomic::AtomicU8::new(0);
    /// Every child [`super::run_bounded`] spawns while a scoped read deadline
    /// is active carries this variable, so a fixture's fake binary can count
    /// the spawns that ran without one.
    pub(crate) const SCOPED_DEADLINE_SPAWN_ENV: &str = "AIDA_TEST_SCOPED_DEADLINE_SPAWN";
}

// trace:BUG-2868 | ai:codex
pub(super) fn run_bounded(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    cap: u64,
    forward: Option<&'static str>,
    retain_timeout_stderr: bool,
) -> std::io::Result<(BoundedCommandOutput, Option<i32>, Vec<u8>)> {
    run_bounded_inner(cmd, timeout, cap, forward, retain_timeout_stderr, false)
}

// trace:BUG-2402 | ai:codex
pub(super) fn run_bounded_inner(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
    cap: u64,
    forward: Option<&'static str>,
    retain_timeout_stderr: bool,
    require_complete: bool,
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
    let mut forwarding = if forward.is_some() {
        Some(crate::forwarded_signals::Forwarding::install()?)
    } else {
        None
    };
    #[cfg(not(unix))]
    let _ = forward;

    // Every returned error after a successful spawn must carry the post-spawn mark.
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
    let leader = std::sync::Arc::new(Leader::new(child.id()));
    #[cfg(unix)]
    let (cap_leader, stderr_leader) = (leader.clone(), leader.clone());
    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    // trace:TASK-2053 | ai:claude
    let read_capped = move |pipe: &mut dyn Read| {
        #[cfg(all(unix, test))]
        cap_leader.event("read");
        let mut buf = Vec::new();
        let read = pipe.take(cap.saturating_add(1)).read_to_end(&mut buf);
        if buf.len() as u64 > cap {
            #[cfg(unix)]
            cap_leader.kill(forward, None);
        }
        #[cfg(all(unix, test))]
        cap_leader.event("done");
        (!require_complete || read.is_ok()).then_some(buf)
    };
    // trace:BUG-2402 | ai:codex
    let stop_child = |child: &mut std::process::Child| {
        #[cfg(unix)]
        {
            leader.kill(forward, Some(child));
            leader.reap(child);
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    };
    let read_stdout = read_capped.clone();
    let stdout_reader = std::thread::Builder::new()
        .spawn(move || {
            if let Some(bytes) = read_stdout(&mut stdout_pipe) {
                let _ = stdout_tx.send(bytes);
            }
        })
        .inspect_err(|_| stop_child(&mut child))
        .map_err(mark_post_spawn)?;
    // A detached descendant can keep stderr open after the kill. Keep a
    // bounded snapshot while reading so the scheduled child can still report
    // its progress if the reader never reaches EOF.
    const STDERR_SNAPSHOT_LIMIT: usize = 64 * 1024;
    let stderr_snapshot =
        retain_timeout_stderr.then(|| std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
    let reader_snapshot = stderr_snapshot.clone();
    let read_stderr = move || {
        let stderr = if let Some(snapshot) = reader_snapshot {
            #[cfg(all(unix, test))]
            stderr_leader.event("read");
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
                stderr_leader.kill(forward, None);
            }
            #[cfg(all(unix, test))]
            stderr_leader.event("done");
            Some(stderr)
        } else {
            read_capped(&mut stderr_pipe)
        };
        if let Some(bytes) = stderr {
            let _ = stderr_tx.send(bytes);
        }
    };
    #[cfg(all(unix, test))]
    let fail_stderr = [("log", b'l'), ("grep", b'g'), ("POST", b'p')]
        .into_iter()
        .any(|(name, code)| {
            use std::sync::atomic::Ordering::Relaxed;
            (name == "POST" || cmd.get_program() == "git")
                && cmd.get_args().nth(2).is_some_and(|arg| arg == name)
                && test_hooks::FAIL_STDERR_SPAWN
                    .compare_exchange(code, 0, Relaxed, Relaxed)
                    .is_ok()
        });
    #[cfg(not(all(unix, test)))]
    let fail_stderr = false;
    let stderr_reader = if fail_stderr {
        Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
    } else {
        std::thread::Builder::new().spawn(read_stderr)
    };
    if let Err(err) = stderr_reader {
        stop_child(&mut child);
        // Allow the first reader to release its task slot without letting an
        // inherited pipe consume the remaining scan budget.
        let grace =
            std::time::Duration::from_millis(50).min(timeout.saturating_sub(start.elapsed()));
        if stdout_rx.recv_timeout(grace).is_ok() {
            let _ = stdout_reader.join();
        }
        return Err(mark_post_spawn(err));
    }
    // BUG-1993: back off from 1 ms to 20 ms. A flat 20 ms poll added up to
    // 20 ms to every short bounded call (most git probes finish in ~10 ms),
    // which `aida show` pays several times per run.
    // trace:BUG-1993 | ai:claude
    let mut poll = std::time::Duration::from_millis(1);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut interrupted: Option<i32> = None;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut interrupt_deadline: Option<std::time::Instant> = None;
    #[cfg(all(unix, test))]
    leader.event("poll");
    let status = loop {
        #[cfg(unix)]
        let observed = match leader.reaped.try_lock() {
            Ok(mut reaped) => {
                let observed = leader.check(&mut reaped);
                if matches!(observed, Some(Ok(None))) {
                    // Take the signal only while holding the lock needed to deliver it.
                    if let Some(sig) = forwarding.as_mut().and_then(|f| f.take()) {
                        let tree = crate::exit_signal::collect_process_tree(leader.pid);
                        let reason = forward.unwrap_or_default();
                        crate::forwarded_signals::signal_child_tree(leader.pid, &tree, sig, reason);
                        interrupted = Some(sig);
                        interrupt_deadline
                            .get_or_insert(std::time::Instant::now() + FORWARDED_SIGNAL_GRACE);
                    }
                }
                observed
            }
            Err(std::sync::TryLockError::WouldBlock) => Some(Ok(None)),
            Err(std::sync::TryLockError::Poisoned(err)) => panic!("{err}"),
        };
        #[cfg(not(unix))]
        let observed = Some(child.try_wait());
        match observed {
            Some(Ok(Some(status))) => break Some(status),
            Some(Ok(None)) => {
                if start.elapsed() >= timeout
                    || interrupt_deadline.is_some_and(|d| std::time::Instant::now() >= d)
                {
                    break None;
                }
                std::thread::sleep(poll);
                poll = (poll * 2).min(std::time::Duration::from_millis(20));
            }
            _ => break None,
        }
    };
    // Report any signal left pending when the leader exited or the poll ended.
    // trace:TASK-4042 | ai:codex
    #[cfg(unix)]
    if let Some(sig) = forwarding.as_mut().and_then(|f| f.take()) {
        interrupted = Some(sig);
    }
    let killed = status.is_none();
    if killed {
        // BUG-1288 fix-up: a `try_wait` error leaves the child un-reaped
        // exactly like the timeout branch above — kill and wait it here
        // too, or it leaks as an orphan/zombie every time this arm is
        // hit instead of only on the timeout path.
        // trace:BUG-1288 | ai:claude
        #[cfg(unix)]
        {
            #[cfg(test)]
            leader.event("decided");
            leader.kill(forward, Some(&mut child));
            #[cfg(test)]
            leader.event("wait");
            if leader.observe(0).is_none() {
                *leader.reaped.lock().unwrap() = true;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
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
    if !killed && (stdout.is_none() || stderr.is_none()) {
        #[cfg(unix)]
        leader.kill(forward, None);
        let grace = std::time::Instant::now() + std::time::Duration::from_millis(500);
        stdout = stdout.or_else(|| recv_until(&stdout_rx, grace));
        stderr = stderr.or_else(|| recv_until(&stderr_rx, grace));
        if start.elapsed() >= timeout {
            status = None;
        }
    }
    #[cfg(unix)]
    let status = leader.reap(&mut child).filter(|_| status.is_some());
    // A received value means the reader has finished all pipe I/O.
    if stdout.is_some() {
        let _ = stdout_reader.join();
    }
    if let (Some(_), Ok(reader)) = (&stderr, stderr_reader) {
        let _ = reader.join();
    }
    if require_complete && status.is_some() && (stdout.is_none() || stderr.is_none()) {
        let error = std::io::Error::other("incomplete subprocess output");
        return Err(mark_post_spawn(error));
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
    use std::process::Command;
    use std::sync::{mpsc::channel, Arc, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn task_4042_group_kill_precedes_reap() {
        thread_local! {
            static LEADER: std::cell::RefCell<Option<(u32, String)>> = const { std::cell::RefCell::new(None) };
        }
        test_hooks::BEFORE_KILL.set(Some(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            LEADER.replace(Some((pid, stat)));
        }));
        task_3792_exited_leader_with_inherited_pipes_is_bounded_and_killed();
        test_hooks::BEFORE_KILL.set(None);
        let (pid, stat) = LEADER.take().expect("expected group kill");
        let (_, fields) = stat
            .rsplit_once(") ")
            .expect("leader was reaped before group kill");
        assert!(fields.starts_with(&format!("Z {} ", std::process::id())));
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn task_4042_reaped_state_refuses_cleanup_signals() {
        for external_wait in [false, true] {
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let mut leader = Leader::new(child.id());
            leader.before_kill = Some(|_| panic!("attempted to signal a reaped leader"));
            if external_wait {
                child.wait().unwrap();
                assert!(leader.with_unreaped(|_| ()).is_none());
                leader.kill(None, Some(&mut child));
            } else {
                assert!(leader.reap(&mut child).unwrap().success());
            }
            assert!(*leader.reaped.lock().unwrap());
            leader.kill(None, None); // The reader reached its cap after reap.
        }
    }

    #[test]
    fn task_4042_normal_exit_and_timeout_reap_the_leader() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo done; echo $$ >&2; exit 7"]);
        let BoundedCommandOutput::Completed(out) =
            command_output_with_timeout_detail(cmd, Duration::from_secs(5))
        else {
            panic!("expected a completed command");
        };
        assert_eq!(out.status.code(), Some(7));
        assert_eq!(out.stdout, b"done\n");
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo $$ >&2; exec sleep 30"]);
        let (result, stderr) = command_output_with_timeout_stderr(cmd, Duration::from_secs(1));
        assert!(matches!(result, BoundedCommandOutput::TimedOut));
        for pid in [out.stderr, stderr] {
            let pid: u32 = String::from_utf8(pid).unwrap().trim().parse().unwrap();
            assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        }
    }

    const WATCHDOG: Duration = Duration::from_secs(10);
    const LIMIT: Duration = Duration::from_millis(100);

    #[test]
    fn task_4042_signal_during_cap_cleanup_is_reported() {
        use crate::forwarded_signals::tests::{EXCLUSIVE, GATE};
        use std::os::unix::process::ExitStatusExt;

        // Keep the process-wide dispositions isolated from other forwarding tests.
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let _exclusive = GATE.write().unwrap_or_else(|e| e.into_inner());
        EXCLUSIVE.set(true);
        struct ResetExclusive;
        impl Drop for ResetExclusive {
            fn drop(&mut self) {
                EXCLUSIVE.set(false);
            }
        }
        let _reset_exclusive = ResetExclusive;

        struct RestoreCase(i32, libc::sigaction);
        impl Drop for RestoreCase {
            fn drop(&mut self) {
                test_hooks::BEFORE_KILL.set(None);
                // SAFETY: restore the saved process disposition while holding the gate.
                unsafe { libc::sigaction(self.0, &self.1, std::ptr::null_mut()) };
            }
        }
        extern "C" fn noop(_: i32) {}
        fn interrupt<const SIG: i32>(pid: u32) {
            // SAFETY: the reader holds the leader lock, so the spawned child
            // cannot be reaped before the kill and non-reaping wait below.
            unsafe {
                assert_eq!(libc::raise(SIG), 0);
                assert_eq!(libc::kill(pid as libc::pid_t, libc::SIGKILL), 0);
                let mut info = std::mem::zeroed();
                while libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                ) != 0
                {
                    let err = std::io::Error::last_os_error();
                    assert_eq!(err.raw_os_error(), Some(libc::EINTR), "{err}");
                }
            }
        }

        let mut failures = Vec::new();
        for (sig, hook) in [
            (libc::SIGINT, interrupt::<{ libc::SIGINT }> as fn(u32)),
            (libc::SIGTERM, interrupt::<{ libc::SIGTERM }>),
        ] {
            // SAFETY: replace a valid signal's disposition under the exclusive gate.
            let _restore = unsafe {
                let mut old = std::mem::zeroed();
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = noop as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                assert_eq!(libc::sigaction(sig, &action, &mut old), 0);
                RestoreCase(sig, old)
            };
            for (stream, script) in [
                ("stdout", "printf xx; exec sleep 30"),
                ("stderr", "printf xx >&2; exec sleep 30"),
            ] {
                test_hooks::BEFORE_KILL.set(Some(hook));
                let mut cmd = Command::new("sh");
                cmd.args(["-c", script]);
                let (out, interrupted) =
                    command_output_with_timeout_forwarding(cmd, WATCHDOG, 1, "").unwrap();
                let killed = matches!(out, BoundedCommandOutput::Completed(out)
                    if out.status.signal() == Some(libc::SIGKILL));
                if !killed || interrupted != Some(sig) {
                    failures.push(format!(
                        "{stream}, signal {sig}: completed with SIGKILL={killed}, interrupted={interrupted:?}"
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    fn fixture(script: &str, hook: impl Fn(&str) + Send + Sync + 'static) -> Command {
        test_hooks::HOOK.replace(Some(Arc::new(hook)));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn task_4042_deadline_while_reader_holds_lock() {
        let (held, ready) = channel();
        let (release, decided) = channel();
        let (ready, decided) = (Mutex::new(ready), Mutex::new(decided));
        let cmd = fixture("printf x; exec sleep 2", move |event| match event {
            "kill" => {
                held.send(()).unwrap();
                decided.lock().unwrap().recv_timeout(WATCHDOG).unwrap();
            }
            "poll" => ready.lock().unwrap().recv_timeout(WATCHDOG).unwrap(),
            "decided" => release.send(()).unwrap(),
            _ => (),
        });
        let out = command_output_with_timeout_capped(cmd, LIMIT, 0);
        assert!(matches!(out, BoundedCommandOutput::TimedOut));
    }
    #[test]
    fn task_4042_stderr_grace_starts_after_wait() {
        use std::io::Read;
        use std::os::fd::OwnedFd;
        let (control, input) = std::os::unix::net::UnixStream::pair().unwrap();
        control.set_read_timeout(Some(WATCHDOG)).unwrap();
        let script = "exec 3<&0; setsid sh -c 'head -c 65536 /dev/zero >&2; printf x >&3; read -r x; head -c 4464 /dev/zero >&2; exec 1>&- 2>&-; printf y >&3' <&3 & exec sleep 2";
        let mut cmd = fixture(script, move |event| match event {
            "poll" => (&control).read_exact(&mut [0]).unwrap(),
            "wait" => {
                std::thread::sleep(Duration::from_millis(650));
                control.shutdown(std::net::Shutdown::Write).unwrap();
                (&control).read_exact(&mut [0]).unwrap();
            }
            _ => (),
        });
        cmd.stdin(OwnedFd::from(input));
        let (out, stderr) = command_output_with_timeout_stderr(cmd, LIMIT);
        assert!(matches!(out, BoundedCommandOutput::TimedOut));
        assert_eq!(stderr, vec![0; 70000]);
    }

    #[test]
    fn task_4042_readers_exceed_cap_after_reap() {
        for snapshot in [false, true] {
            let (release, reaped) = channel();
            let (finished, reader) = channel();
            let reaped = Mutex::new(reaped);
            let script = if snapshot { "echo x >&2" } else { "echo x" };
            let cmd = fixture(script, move |event| match event {
                "read" => reaped.lock().unwrap().recv_timeout(WATCHDOG).unwrap(),
                "done" | "kill" => {
                    let _ = finished.send(event == "kill");
                }
                _ => (),
            });
            run_bounded(cmd, LIMIT, 0, None, snapshot).unwrap();
            while reader.try_recv().is_ok() {} // Discard cleanup before reap.
            for _ in 0..2 {
                release.send(()).unwrap();
                assert!(!reader.recv_timeout(WATCHDOG).unwrap());
            }
        }
    }

    /// True once `pid` is gone or a zombie awaiting its reaper.
    fn stopped(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|stat| stat.rsplit_once(") ").unwrap().1.starts_with('Z'))
            .unwrap_or(true)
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
}
