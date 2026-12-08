// trace:BUG-2896 | ai:codex
use std::io::{self, Write};
use std::os::{fd::RawFd, unix::process::ExitStatusExt};
use std::process::ExitStatus;

// End synchronized output, then mirror the vendor's normal terminal teardown
// with the device-attributes query omitted.
const RESET: &str = concat!(
    "\x1b[?2026l\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l",
    "\x1b[<1u\x1b[?1007l\x1b[?1049l\x1b[<1u\x1b[<u\x1b[>4;0m\x1b[?2004l\x1b[?1004l\x1b[?25h",
);

pub(crate) struct TerminalRestore {
    input: RawFd,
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
        // SAFETY: termios contains only integer fields.
        let mut saved = unsafe { std::mem::zeroed() };
        let captured = unsafe { libc::tcgetattr(input, &mut saved) };
        (captured == 0).then_some(Self { input, saved })
    }

    pub(crate) fn after_exit(self, status: ExitStatus, mut output: impl Write) -> io::Result<()> {
        if status.signal().is_none() || unsafe { libc::tcgetpgrp(self.input) != libc::getpgrp() } {
            return Ok(());
        }
        let reset = write!(output, "{RESET}").and_then(|()| output.flush());
        // Restore the line discipline even if writing the escape sequences failed.
        if unsafe { libc::tcsetattr(self.input, libc::TCSAFLUSH, &self.saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        reset
    }
}
