//! Protect the foreground native session's pending-work commit.
//! trace:TASK-HOME-2155 | ai:codex

use crate::forwarded_signals::{Forwarding, SIGNALS};
#[cfg(target_os = "linux")]
use aida_core::proc_identity::{observe, ProcIdentity, Verdict};
use std::io::{self, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(crate) fn run<T>(grace: Duration, after_kill: Duration, step: impl FnOnce() -> T) -> T {
    let Ok(mut forwarding) = Forwarding::install() else {
        warn("could not install exit-step signal handling");
        return step();
    };
    let seen = forwarding.seen;
    let tty = [1, 2].map(|fd| unsafe { libc::isatty(fd) == 1 });
    #[cfg(target_os = "linux")]
    let older = descendants();
    let (ready, startup) = mpsc::sync_channel(0);
    let (stop, stopped) = mpsc::channel::<()>();
    let watcher = std::thread::Builder::new().spawn(move || {
        // The caller owns the shared test gate until the watcher joins.
        #[cfg(test)]
        crate::forwarded_signals::tests::EXCLUSIVE.with(|flag| flag.set(true));
        let mut forwarding = Forwarding::install()?;
        forwarding.seen = seen;
        signal_mask(libc::SIG_UNBLOCK, &signal_set())?;
        let _ = ready.send(());
        let mut first = None;
        let mut selected = None;
        let mut killed: Option<Instant> = None;
        loop {
            drain(&mut forwarding, &mut selected, tty);
            if selected.is_some() {
                first.get_or_insert_with(Instant::now);
            }
            if let (Some(first), Some(sig)) = (first, selected) {
                if let Some(killed) = killed {
                    if killed.elapsed() >= after_kill {
                        unsafe {
                            libc::signal(sig, libc::SIG_DFL);
                            libc::raise(sig);
                        }
                    }
                } else if first.elapsed() >= grace {
                    #[cfg(target_os = "linux")]
                    kill_new_descendants(&older);
                    killed = Some(Instant::now());
                }
            }
            if !matches!(
                stopped.recv_timeout(Duration::from_millis(10)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
        Ok::<_, io::Error>((selected, forwarding.seen))
    });
    let watcher = match watcher {
        Ok(watcher) if startup.recv().is_ok() => watcher,
        _ => {
            warn("could not start exit-step signal watcher");
            drop(forwarding);
            return step();
        }
    };
    let previous = signal_mask(libc::SIG_BLOCK, &signal_set());
    if let Err(error) = &previous {
        warn(&format!("could not block exit-step signals: {error}"));
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(step));
    if let Ok(previous) = previous {
        let _ = signal_mask(libc::SIG_SETMASK, &previous);
    }
    drop(stop);
    let mut selected = None;
    if let Ok(Ok((signal, seen))) = watcher.join() {
        selected = signal;
        forwarding.seen = seen;
    }
    drain(&mut forwarding, &mut selected, tty);
    drop(forwarding);
    if let Some(sig) = selected {
        unsafe { libc::raise(sig) };
    }
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn drain(forwarding: &mut Forwarding, selected: &mut Option<i32>, tty: [bool; 2]) {
    use std::os::fd::AsRawFd;
    let had_signal = selected.is_some();
    while let Some(sig) = forwarding.take() {
        if sig == libc::SIGHUP && *selected != Some(sig) {
            if let Ok(null) = std::fs::File::options().write(true).open("/dev/null") {
                for (fd, was_tty) in [1, 2].into_iter().zip(tty) {
                    if was_tty {
                        unsafe { libc::dup2(null.as_raw_fd(), fd) };
                    }
                }
            }
        }
        if selected.is_none() || sig == libc::SIGHUP {
            *selected = Some(sig);
        }
    }
    if !had_signal && selected.is_some_and(|sig| sig != libc::SIGHUP) {
        // A blocked stderr reader must not hold up the deadline.
        let notice = b"Signal received. The session's work is still being saved.\n";
        let _ = std::thread::Builder::new().spawn(move || io::stderr().write_all(notice));
    }
}

fn warn(message: &str) {
    let _ = writeln!(io::stderr(), "warning: {message}");
}

fn signal_set() -> libc::sigset_t {
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in SIGNALS {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

fn signal_mask(how: i32, set: &libc::sigset_t) -> io::Result<libc::sigset_t> {
    unsafe {
        let mut old = std::mem::zeroed();
        match libc::pthread_sigmask(how, set, &mut old) {
            0 => Ok(old),
            errno => Err(io::Error::from_raw_os_error(errno)),
        }
    }
}

#[cfg(target_os = "linux")]
fn descendants() -> Vec<(u32, Option<ProcIdentity>)> {
    let root = std::process::id();
    crate::exit_signal::collect_process_tree(root)
        .into_iter()
        .filter(|&pid| pid != root)
        .map(|pid| (pid, ProcIdentity::capture(pid).ok()))
        .collect()
}

#[cfg(target_os = "linux")]
fn kill_new_descendants(older: &[(u32, Option<ProcIdentity>)]) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let candidates: Vec<_> = descendants()
        .into_iter()
        .filter_map(|(pid, start)| {
            let start = start?;
            if older.iter().any(|(old_pid, old_start)| {
                *old_pid == pid && old_start.as_ref().is_none_or(|old| *old == start)
            }) {
                return None;
            }
            // Pin before rechecking identity and ancestry. The handle prevents
            // delivery to a replacement even if the process exits immediately after.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
            (fd >= 0).then(|| (pid, start, unsafe { OwnedFd::from_raw_fd(fd as i32) }))
        })
        .collect();
    let still_descends = crate::exit_signal::collect_process_tree(std::process::id());
    for (pid, start, fd) in candidates {
        if still_descends.contains(&pid) && observe(&start, true) == Verdict::Alive {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn task_2155_exit_step() {
    use std::process::Command;
    let env = aida_core::exec_context::Environment::capture();
    if let Ok(mode) = env.var("EXIT_STEP_FIXTURE") {
        let mut helper =
            (mode == "hang").then(|| Command::new("sleep").arg("infinity").spawn().unwrap());
        crate::install_child_signal_forwarder(0).unwrap().stop();
        let snapshot = || {
            SIGNALS.map(|sig| unsafe {
                let mut mask = std::mem::zeroed();
                let mut action: libc::sigaction = std::mem::zeroed();
                libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
                libc::sigaction(sig, std::ptr::null(), &mut action);
                (libc::sigismember(&mask, sig), action.sa_sigaction)
            })
        };
        unsafe {
            libc::signal(
                libc::SIGHUP,
                if mode == "ignore" {
                    libc::SIG_IGN
                } else {
                    libc::SIG_DFL
                },
            );
        }
        let before = snapshot();
        let short = Duration::from_millis(400);
        let grace = if mode.starts_with("hang") {
            short
        } else {
            Duration::from_secs(300)
        };
        let step = || {
            let mut git = crate::test_git::git_command()
                .args(["commit", "-qm", "saved"])
                .spawn()
                .unwrap();
            std::fs::write("git-pid", git.id().to_string()).unwrap();
            let status = git.wait().unwrap();
            if mode == "hang_forever" {
                loop {
                    std::thread::park();
                }
            }
            if mode == "panic" {
                panic!("fixture panic");
            }
            eprintln!("step returned");
            std::fs::write("returned", "").unwrap();
            status
        };
        let result = std::panic::catch_unwind(|| run(grace, short, step));
        assert_eq!(snapshot(), before);
        if let Some(helper) = &mut helper {
            assert!(helper.try_wait().unwrap().is_none(), "helper was killed");
            helper.kill().unwrap();
            helper.wait().unwrap();
        }
        if mode == "panic" {
            assert_eq!(
                *result.unwrap_err().downcast::<&str>().unwrap(),
                "fixture panic"
            );
        } else if mode == "hang" {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(result.unwrap().signal(), Some(libc::SIGKILL));
        } else {
            assert!(result.unwrap().success());
        }
        std::process::exit(7);
    }
    let runner = crate::test_exec::current_test_runner();
    let output = Command::new("python3")
        .args(["-c", r#"
import fcntl, os, pathlib, pty, signal, subprocess, sys, tempfile, termios, time
INT, TERM, HUP, KILL = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGKILL)

def until(predicate):
    deadline = time.monotonic() + 10
    while not predicate():
        assert time.monotonic() < deadline, 'fixture timed out'
        time.sleep(.01)

def dead(pid):
    try:
        return pathlib.Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[0] == 'Z'
    except FileNotFoundError:
        return True

def case(signals=(), group=False, terminal=False, mode='commit'):
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        def git(*args):
            return subprocess.run(['git', '-C', directory, *args], capture_output=True)
        assert git('init', '-q').returncode == 0
        for key, value in [('user.name', 'Fixture'), ('user.email', 'fixture@example.test'),
                           ('core.hooksPath', '.git/hooks'), ('commit.gpgsign', 'false')]:
            assert git('config', key, value).returncode == 0
        (root / 'work').touch()
        assert git('add', 'work').returncode == 0
        hook = root / '.git/hooks/pre-commit'
        hook.write_text('''#!/usr/bin/python3
import os, pathlib, subprocess, time
pathlib.Path('hook-pid').write_text(str(os.getpid()))
if os.environ['EXIT_STEP_FIXTURE'].startswith('hang'):
    child = subprocess.Popen(['sleep', 'infinity'])
    pathlib.Path('grandchild-pid').write_text(str(child.pid))
    child.wait()
else:
    while not pathlib.Path('release').exists():
        time.sleep(.01)
''')
        hook.chmod(0o755)
        master, slave = pty.openpty() if terminal else (None, None)
        def session():
            os.setsid()
            if terminal:
                fcntl.ioctl(2, termios.TIOCSCTTY, 0)

        with (root / 'stderr').open('w+') as log:
            proc = subprocess.Popen(
                [sys.argv[1], '--exact', 'exit_step::task_2155_exit_step', '--nocapture'],
                cwd=directory, env=dict(os.environ, EXIT_STEP_FIXTURE=mode),
                stdin=subprocess.DEVNULL, stdout=slave if terminal else subprocess.DEVNULL,
                stderr=slave if terminal else log, preexec_fn=session)
            if terminal:
                os.close(slave)
                os.set_blocking(master, False)
            try:
                hung = mode.startswith('hang')
                files = ['git-pid', 'hook-pid'] + (['grandchild-pid'] if hung else [])
                until(lambda: all((root / f).is_file() and (root / f).stat().st_size for f in files))
                for sig in signals:
                    os.kill(-proc.pid if group else proc.pid, sig)
                    time.sleep(.03)
                    assert proc.poll() is None, (signals, group, mode, proc.returncode)
                    if sig == INT and terminal:
                        notice = bytearray()
                        def notified():
                            try:
                                notice.extend(os.read(master, 4096))
                            except BlockingIOError:
                                pass
                            return b'work is still being saved' in notice
                        until(notified)
                if terminal:
                    os.close(master)
                    master = None
                    until(lambda: proc.poll() is not None or
                          os.path.realpath(f'/proc/{proc.pid}/fd/2') == '/dev/null')
                if not hung:
                    (root / 'release').touch()
                expected = (-INT if mode == 'hang_forever' else
                            -HUP if (HUP in signals or terminal) and mode != 'ignore' else 7)
                assert proc.wait(timeout=10) == expected, (signals, group, terminal, mode, proc.returncode)
                assert (git('rev-parse', '--verify', 'HEAD').returncode == 0) == (not hung)
                if terminal:
                    assert (root / 'returned').exists(), 'step did not write after hangup'
                if hung:
                    until(lambda: all(dead(int((root / f).read_text())) for f in files))
                elif not terminal and not signals and mode == 'commit':
                    log.seek(0)
                    assert log.read() == 'step returned\n'
            finally:
                (root / 'release').touch()
                if proc.poll() is None:
                    os.killpg(proc.pid, KILL)
                    proc.wait(timeout=10)
                if master is not None:
                    os.close(master)

for sig in (INT, TERM, HUP):
    for count in (1, 2):
        for group in (False, True):
            case((sig,) * count, group=group)
case((INT, HUP), terminal=True)
case((HUP, INT))
case(terminal=True)
case((HUP,), mode='ignore')
case((TERM,), mode='hang')
case((INT,), mode='hang_forever')
case()
case(mode='panic')
"#])
        .arg(runner)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
}
