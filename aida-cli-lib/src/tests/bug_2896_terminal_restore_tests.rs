use super::*;
use aida_core::{launch_policy::LaunchVendor, vendors::profile};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::ptr::null_mut;

thread_local! {
    static TAKEOVER: std::cell::Cell<Option<(bool, RawFd, libc::pid_t)>> = const { std::cell::Cell::new(None) };
    static SHORT_WRITE: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
}

pub(super) fn before_call(writing: bool) {
    if let Some((at_write, fd, owner)) = TAKEOVER.get() {
        if at_write == writing {
            assert!(fd >= 0, "background restore attempted a terminal operation");
            assert_eq!(unsafe { libc::tcsetpgrp(fd, owner) }, 0);
            TAKEOVER.set(None);
        }
    }
}

pub(super) fn write_reset(fd: RawFd, bytes: &[u8]) -> Option<isize> {
    let (calls, stalled) = SHORT_WRITE.get()?;
    SHORT_WRITE.set(Some((calls + 1, stalled)));
    Some(if calls == 1 || (stalled && calls > 1) {
        unsafe { *libc::__errno_location() = libc::EAGAIN };
        -1
    } else {
        let len = if calls == 0 { 2 } else { bytes.len() };
        unsafe { libc::write(fd, bytes.as_ptr().cast(), len) }
    })
}

#[cfg(target_os = "linux")]
#[test]
fn bug_2896_terminal_restore() -> io::Result<()> {
    let codex = profile(LaunchVendor::Codex).restore_terminal_on_signal;
    let env = aida_core::exec_context::Environment::capture();
    if env.get("BUG_2896_BG").is_some() {
        assert_ne!(unsafe { libc::tcgetpgrp(0) }, unsafe { libc::getpgrp() });
        let previous = unsafe { libc::signal(libc::SIGTTOU, libc::SIG_DFL) };
        assert_ne!(previous, libc::SIG_ERR);
        let mut guard = TerminalRestore::capture(codex, 0, 1).unwrap();
        guard.saved.c_lflag ^= libc::ECHO;
        TAKEOVER.set(Some((false, -1, 0)));
        guard.after_exit(ExitStatus::from_raw(libc::SIGTERM), false);
        return Ok(());
    }
    if let Some(case) = env.get("BUG_2896_RACE") {
        let master = env
            .get("BUG_2896_MASTER")
            .and_then(|fd| fd.to_str()?.parse().ok())
            .unwrap();
        return takeover(case.to_str().unwrap(), master);
    }
    if env.get("BUG_2896_PTY").is_none() {
        let status = Command::new("timeout")
            .args(["-s", "KILL", "10"])
            .arg(format!("/proc/{}/exe", std::process::id()))
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env("BUG_2896_PTY", "1")
            .status()?;
        assert!(status.success(), "terminal restore probes: {status}");
        return Ok(());
    }
    let (mut master, mut slave, mut peer, mut foreign) = (-1, -1, -1, -1);
    unsafe {
        assert!(libc::setsid() > 0);
        // Closing the controlling PTY at teardown can deliver SIGHUP.
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        let opened = libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut());
        assert_eq!(opened, 0);
        assert_eq!(libc::ioctl(slave, libc::TIOCSCTTY, 0), 0);
        assert_eq!(
            libc::openpty(&mut peer, &mut foreign, null_mut(), null_mut(), null_mut()),
            0
        );
        assert_eq!(libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK), 0);
        assert_eq!(libc::fcntl(peer, libc::F_SETFL, libc::O_NONBLOCK), 0);
    }
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let (mut peer, foreign) = unsafe { (File::from_raw_fd(peer), File::from_raw_fd(foreign)) };
    let fd = slave.as_raw_fd();
    let tty = || slave.try_clone().unwrap();
    let null = File::open("/dev/null")?;
    assert!(TerminalRestore::capture(codex, fd, null.as_raw_fd()).is_none());
    assert!(TerminalRestore::capture(codex, null.as_raw_fd(), fd).is_none());
    let mut stty = Command::new("stty");
    stty.arg("-g");
    let mut state = || {
        let output = stty.stdin(tty()).output().unwrap();
        assert!(output.status.success());
        output.stdout
    };
    let drain = |master: &mut File| {
        let mut bytes = Vec::new();
        let err = master.read_to_end(&mut bytes).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        bytes
    };
    assert!(Command::new("stty")
        .arg("-echo")
        .stdin(tty())
        .status()?
        .success());
    let cooked = state();
    for (name, output, script) in [
        ("startup", &slave, "kill -TERM $$"),
        ("foreign", &foreign, "stty raw && kill -TERM $$"),
        ("stopped", &slave, "stty raw && kill -TERM $$"),
    ] {
        let restore = TerminalRestore::capture(codex, fd, output.as_raw_fd()).unwrap();
        if name == "startup" {
            master.write_all(b"queued\n")?;
        }
        let status = Command::new("sh")
            .args(["-c", script])
            .stdin(tty())
            .status()?;
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        if name == "stopped" {
            assert_eq!(unsafe { libc::tcflow(fd, libc::TCOOFF) }, 0);
        }
        restore.after_exit(status, false);
        assert_eq!(state(), cooked, "{name}");
        assert!(drain(&mut master).is_empty(), "{name}");
        assert!(drain(&mut peer).is_empty(), "{name}");
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        if name == "startup" {
            let mut line = [0; 7];
            (&slave).read_exact(&mut line)?;
            assert_eq!(&line, b"queued\n");
        }
        if name == "stopped" {
            assert_eq!(unsafe { libc::tcflow(fd, libc::TCOON) }, 0);
        }
    }
    let status = ExitStatus::from_raw(libc::SIGTERM);
    for stalled in [false, true] {
        let guard = TerminalRestore::capture(codex, fd, fd).unwrap();
        let mut raw = guard.saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        assert_eq!(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) }, 0);
        SHORT_WRITE.set(Some((0, stalled)));
        let start = Instant::now();
        guard.after_exit(status, false);
        SHORT_WRITE.set(None);
        let len = if stalled { 2 } else { RESET.len() };
        assert!(!stalled || start.elapsed() >= Duration::from_millis(240));
        assert_eq!(state(), cooked);
        assert_eq!(drain(&mut master), RESET.as_bytes()[..len]);
    }
    for case in ["setattr", "write", "ignored"] {
        let result = Command::new("timeout")
            .args(["-s", "KILL", "10"])
            .arg(format!("/proc/{}/exe", std::process::id()))
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("BUG_2896_RACE", case)
            .env("BUG_2896_MASTER", master.as_raw_fd().to_string())
            .stdin(tty())
            .status()?;
        assert!(result.success(), "{case} takeover: {result}");
    }
    let enabled = "\x1b[?1049h\x1b[?2026h\x1b[?1000h\x1b[?2004h";
    let expected = b"\x1b[?2026l\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[<1u\x1b[>4;0m\x1b[?2004l\x1b[?1004l\x1b[0 q\x1b[?25h";
    // trace:TASK-4359 | ai:codex
    for (handler, expected_status) in [(":", libc::SIGKILL), ("exit 0", 0)] {
        use crate::agent_rotation::{end_pinned_child, PINNED_SENDS};
        use std::os::fd::OwnedFd;
        use std::process::Stdio;
        use std::sync::atomic::AtomicBool;

        let guard = TerminalRestore::capture(codex, fd, fd).unwrap();
        let script = format!(
            "trap 'printf T; {handler}' TERM; stty raw -echo || exit 99; \
             printf R; while :; do read -r line; done"
        );
        let mut command = Command::new("sh");
        command
            .args(["-c", &script])
            .stdin(tty())
            .stdout(Stdio::piped());
        let parent = unsafe { libc::getpid() };
        // The outer watchdog may kill the harness even if the fake is stuck.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let mut receipts = child.stdout.take().unwrap();
        let pinned = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
        assert!(
            pinned >= 0,
            "pin fake child: {}",
            io::Error::last_os_error()
        );
        let pinned = unsafe { OwnedFd::from_raw_fd(pinned as RawFd) };
        let mut byte = [0];
        receipts.read_exact(&mut byte)?;
        assert_eq!(&byte, b"R");
        let stop_shutdown = end_pinned_child(&pinned, &AtomicBool::new(false));
        assert!(stop_shutdown);
        let status = child.wait()?;
        let sends = PINNED_SENDS.with_borrow_mut(std::mem::take);
        assert_eq!(
            sends.iter().map(|(signal, _)| *signal).collect::<Vec<_>>(),
            if expected_status == 0 {
                vec![libc::SIGTERM]
            } else {
                vec![libc::SIGTERM, libc::SIGKILL]
            }
        );
        if let [(_, term), (_, kill)] = sends.as_slice() {
            let grace = kill.duration_since(*term);
            assert!(
                grace >= Duration::from_secs(2),
                "TERM-to-KILL grace: {grace:?}"
            );
            eprintln!("TERM-to-KILL grace: {grace:?}");
        }
        receipts.read_exact(&mut byte)?;
        assert_eq!(&byte, b"T");
        assert_eq!(status.into_raw(), expected_status);
        assert_eq!(unsafe { libc::tcgetpgrp(fd) }, unsafe { libc::getpgrp() });
        assert_ne!(state(), cooked);
        guard.after_exit(status, stop_shutdown);
        assert_eq!(
            state(),
            cooked,
            "restore terminal settings after Stop with {status}"
        );
        assert_eq!(drain(&mut master), expected);
        eprintln!(
            "Stop with {status} (raw {expected_status}): TERM receipt, {} signal requests, foreground modes restored and one reset",
            sends.len()
        );
    }
    let other = profile(LaunchVendor::Claude).restore_terminal_on_signal;
    for (ending, wait_status, vendor_flag, restores) in [
        ("kill -TERM $$", libc::SIGTERM, codex, true),
        ("kill -KILL $$", libc::SIGKILL, codex, true),
        ("exit 0", 0, codex, false),
        ("exit 1", 256, codex, false),
        ("kill -TERM $$", libc::SIGTERM, other, false),
    ] {
        let guard = TerminalRestore::capture(vendor_flag, fd, fd);
        let script = format!("stty raw -echo || exit 99; printf '%s' '{enabled}'; {ending}");
        let mut child = Command::new("sh");
        child.args(["-c", &script]);
        let status = child.stdin(tty()).stdout(tty()).status()?;
        assert_eq!(status.into_raw(), wait_status);
        assert_eq!(drain(&mut master), enabled.as_bytes());
        let raw = state();
        assert_ne!(raw, cooked);
        if let Some(guard) = guard {
            guard.after_exit(status, false);
        }
        let bytes = if restores { expected.as_slice() } else { &[] };
        assert_eq!(drain(&mut master), bytes);
        assert_eq!(&state(), if restores { &cooked } else { &raw });
    }
    let status = Command::new("timeout")
        .args(["-s", "KILL", "10"])
        .arg(format!("/proc/{}/exe", std::process::id()))
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("BUG_2896_BG", "1")
        .process_group(0)
        .stdin(tty())
        .stdout(tty())
        .status()?;
    assert!(status.success(), "background restore probe: {status}");
    assert!(!drain(&mut master).windows(8).any(|b| b == b"\x1b[?2026l"));
    Ok(())
}

fn takeover(case: &str, master: RawFd) -> io::Result<()> {
    let owner = unsafe { libc::tcgetpgrp(0) };
    let mut mask = unsafe { std::mem::zeroed() };
    let blocked = case == "ignored";
    let action = [libc::SIG_DFL, libc::SIG_IGN][usize::from(blocked)];
    unsafe {
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGTTOU);
    }
    let set_mask = |how, old| unsafe { libc::pthread_sigmask(how, &mask, old) };
    assert_eq!(set_mask(libc::SIG_BLOCK, null_mut()), 0);
    assert_eq!(unsafe { libc::setpgid(0, 0) }, 0);
    assert_eq!(unsafe { libc::tcsetpgrp(0, libc::getpgrp()) }, 0);
    if !blocked {
        assert_eq!(set_mask(libc::SIG_UNBLOCK, null_mut()), 0);
    }
    assert_ne!(
        unsafe { libc::signal(libc::SIGTTOU, action) },
        libc::SIG_ERR
    );
    let original = settings(0).unwrap();
    let mut saved = original;
    saved.c_lflag |= libc::TOSTOP;
    assert_eq!(unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) }, 0);
    let guard = TerminalRestore::capture(true, 0, 0).unwrap();
    let mut raw = saved;
    unsafe { libc::cfmakeraw(&mut raw) };
    assert_eq!(unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) }, 0);
    TAKEOVER.set(Some((case == "write", 0, owner)));
    guard.after_exit(ExitStatus::from_raw(libc::SIGTERM), false);
    assert!(TAKEOVER.get().is_none());
    unsafe {
        let (mut observed, mut current) = (std::mem::zeroed(), std::mem::zeroed());
        assert_eq!(libc::sigaction(libc::SIGTTOU, null_mut(), &mut observed), 0);
        assert_eq!(observed.sa_sigaction, action);
        assert_eq!(set_mask(libc::SIG_BLOCK, &mut current), 0);
        assert_eq!(libc::sigismember(&current, libc::SIGTTOU) == 1, blocked);
        let expected = if case == "write" { saved } else { raw };
        assert_eq!(settings(0).unwrap().c_lflag, expected.c_lflag);
        let read = File::from_raw_fd(master).read(&mut [0]);
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(libc::tcsetattr(0, libc::TCSANOW, &original), 0);
    }
    Ok(())
}
