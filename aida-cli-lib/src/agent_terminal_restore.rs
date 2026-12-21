// trace:BUG-2896 | ai:codex
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::{fs::OpenOptionsExt, process::ExitStatusExt};
use std::process::ExitStatus;
use std::time::{Duration, Instant};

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

    // trace:TASK-4359 | ai:codex
    pub(crate) fn after_exit(self, status: ExitStatus, stop_shutdown: bool) {
        let group = unsafe { libc::getpgrp() };
        if (!stop_shutdown && status.signal().is_none())
            || unsafe { libc::tcgetpgrp(self.input) } != group
        {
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
        let _serial = SIGTTOU_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let Some(_signal) = TerminalSignal::install() else {
            return;
        };
        let foreground = |fd| unsafe { libc::tcgetpgrp(fd) == group };
        let retry = |fd, call: &mut dyn FnMut() -> isize| {
            let result = call();
            if result < 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                && foreground(fd)
            {
                return call();
            }
            result
        };
        #[cfg(test)]
        tests::before_call(false);
        if retry(self.input, &mut || unsafe {
            libc::tcsetattr(self.input, libc::TCSANOW, &saved) as isize
        }) < 0
            || !foreground(self.output)
        {
            return;
        }
        let Ok(tty) = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open("/dev/tty")
        else {
            return;
        };
        let (fd, mut bytes) = (tty.as_raw_fd(), RESET.as_bytes());
        let mut deadline: Option<Instant> = None;
        while foreground(fd) {
            #[cfg(test)]
            tests::before_call(true);
            let written = retry(fd, &mut || {
                if deadline.is_some_and(|end| Instant::now() >= end) {
                    return 0;
                }
                #[cfg(test)]
                if let Some(result) = tests::write_reset(fd, bytes) {
                    return result;
                }
                unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) }
            });
            if written > 0 {
                bytes = &bytes[written as usize..];
                if bytes.is_empty() {
                    return;
                }
                deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(250));
            } else if written == 0 || io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock
            {
                return;
            }
            let Some(end) = deadline else { return };
            let millis = end.saturating_duration_since(Instant::now()).as_millis() as i32;
            let mut poll_fd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            if unsafe { libc::poll(&mut poll_fd, 1, millis) } <= 0
                || poll_fd.revents & libc::POLLOUT == 0
            {
                return;
            }
        }
    }
}

// Signal dispositions are process-wide, while the mask is per-thread.
static SIGTTOU_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TerminalSignal {
    action: libc::sigaction,
    mask: libc::sigset_t,
}

impl TerminalSignal {
    fn install() -> Option<Self> {
        extern "C" fn interrupt(_: libc::c_int) {}
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = interrupt as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            let (mut previous, mut mask, mut unblock) =
                (std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed());
            libc::sigemptyset(&mut unblock);
            libc::sigaddset(&mut unblock, libc::SIGTTOU);
            if libc::sigaction(libc::SIGTTOU, &action, &mut previous) != 0 {
                return None;
            }
            if libc::pthread_sigmask(libc::SIG_UNBLOCK, &unblock, &mut mask) != 0 {
                libc::sigaction(libc::SIGTTOU, &previous, std::ptr::null_mut());
                return None;
            }
            Some(Self {
                action: previous,
                mask,
            })
        }
    }
}

impl Drop for TerminalSignal {
    fn drop(&mut self) {
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.mask, std::ptr::null_mut());
            libc::sigaction(libc::SIGTTOU, &self.action, std::ptr::null_mut());
        }
    }
}

fn settings(fd: RawFd) -> Option<libc::termios> {
    // SAFETY: termios contains only integer fields.
    let mut value = unsafe { std::mem::zeroed() };
    (unsafe { libc::tcgetattr(fd, &mut value) } == 0).then_some(value)
}
