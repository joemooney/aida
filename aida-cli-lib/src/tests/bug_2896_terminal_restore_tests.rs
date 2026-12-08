use super::*;
use aida_core::{launch_policy::LaunchVendor, vendors::profile};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::ptr::null_mut;

#[cfg(target_os = "linux")]
#[test]
fn bug_2896_terminal_restore() -> io::Result<()> {
    let codex = profile(LaunchVendor::Codex).restore_terminal_on_signal;
    let env = aida_core::exec_context::Environment::capture();
    if env.get("BUG_2896_BG").is_some() {
        assert_ne!(unsafe { libc::tcgetpgrp(0) }, unsafe { libc::getpgrp() });
        let previous = unsafe { libc::signal(libc::SIGTTOU, libc::SIG_DFL) };
        assert_ne!(previous, libc::SIG_ERR);
        let guard = TerminalRestore::capture(codex, 0, 1).unwrap();
        guard.after_exit(ExitStatus::from_raw(libc::SIGTERM));
        return Ok(());
    }
    if env.get("BUG_2896_PTY").is_none() {
        let status = Command::new("timeout")
            .args(["-s", "KILL", "2"])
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
        restore.after_exit(status);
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
    let enabled = "\x1b[?1049h\x1b[?2026h\x1b[?1000h\x1b[?2004h";
    let expected = b"\x1b[?2026l\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[<1u\x1b[>4;0m\x1b[?2004l\x1b[?1004l\x1b[0 q\x1b[?25h";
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
            guard.after_exit(status);
        }
        let bytes = if restores { expected.as_slice() } else { &[] };
        assert_eq!(drain(&mut master), bytes);
        assert_eq!(&state(), if restores { &cooked } else { &raw });
    }
    let status = Command::new("timeout")
        .args(["-s", "KILL", "2"])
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
