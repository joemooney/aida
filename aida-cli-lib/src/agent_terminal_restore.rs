// trace:BUG-2896 | ai:codex
use std::os::{fd::RawFd, unix::process::ExitStatusExt};
use std::process::ExitStatus;

// Leave the alternate screen before popping the main screen's keyboard mode.
const RESET: &str = concat!(
    "\x1b[?2026l\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l",
    "\x1b[?1049l\x1b[<1u\x1b[>4;0m\x1b[?2004l\x1b[?1004l\x1b[0 q\x1b[?25h",
);

pub(crate) struct TerminalRestore {
    input: RawFd,
    output: RawFd,
    saved: libc::termios,
}

#[cfg(test)]
#[path = "tests/bug_2896_terminal_restore_tests.rs"]
mod tests;

impl TerminalRestore {
    pub(crate) fn capture(enabled: bool, input: RawFd, output: RawFd) -> Option<Self> {
        if !enabled || unsafe { libc::isatty(input) != 1 || libc::isatty(output) != 1 } {
            return None;
        }
        Some(Self {
            input,
            output,
            saved: settings(input)?,
        })
    }

    pub(crate) fn after_exit(self, status: ExitStatus) {
        let group = unsafe { libc::getpgrp() };
        if status.signal().is_none() || unsafe { libc::tcgetpgrp(self.input) } != group {
            return;
        }
        let Some(current) = settings(self.input) else {
            return;
        };
        let saved = self.saved;
        if current.c_iflag == saved.c_iflag
            && current.c_oflag == saved.c_oflag
            && current.c_cflag == saved.c_cflag
            && current.c_lflag == saved.c_lflag
            && current.c_line == saved.c_line
            && current.c_cc == saved.c_cc
            && unsafe { libc::cfgetispeed(&current) == libc::cfgetispeed(&saved) }
            && unsafe { libc::cfgetospeed(&current) == libc::cfgetospeed(&saved) }
        {
            return;
        }
        unsafe {
            libc::tcsetattr(self.input, libc::TCSANOW, &saved);
            if libc::tcgetpgrp(self.output) != group {
                return;
            }
            let tty = libc::open(
                c"/dev/tty".as_ptr(),
                libc::O_WRONLY | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            );
            if tty >= 0 {
                if libc::tcgetpgrp(tty) == group {
                    libc::write(tty, RESET.as_ptr().cast(), RESET.len());
                }
                libc::close(tty);
            }
        }
    }
}

fn settings(fd: RawFd) -> Option<libc::termios> {
    // SAFETY: termios contains only integer fields.
    let mut value = unsafe { std::mem::zeroed() };
    (unsafe { libc::tcgetattr(fd, &mut value) } == 0).then_some(value)
}
