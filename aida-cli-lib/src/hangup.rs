//! A closed terminal must not end a foreground native launch before its
//! post-exit step commits the session's work. trace:TASK-4361 | ai:claude

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};
use std::time::{Duration, Instant};

static SEEN: AtomicBool = AtomicBool::new(false);
/// /dev/null, opened before the handler exists.
static NULL: AtomicI32 = AtomicI32::new(-1);
/// Bit 1: fd 1 was a terminal. Bit 2: fd 2 was.
static TTY: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_hangup(_: libc::c_int) {
    // Async-signal-safe only. The first print to a closed terminal would panic.
    unsafe {
        let saved = *errno();
        SEEN.store(true, SeqCst);
        let null = NULL.load(SeqCst);
        for fd in [1, 2] {
            if null >= 0 && TTY.load(SeqCst) & fd != 0 {
                libc::dup2(null, fd);
            }
        }
        *errno() = saved;
    }
}

#[cfg(target_os = "linux")]
unsafe fn errno() -> *mut libc::c_int {
    libc::__errno_location()
}

#[cfg(not(target_os = "linux"))]
unsafe fn errno() -> *mut libc::c_int {
    libc::__error()
}

/// Catches SIGHUP alone while alive; the previous action comes back on drop.
pub(crate) struct Guard {
    old: Option<libc::sigaction>,
}

impl Guard {
    pub(crate) fn install() -> std::io::Result<Self> {
        use std::os::fd::IntoRawFd;
        let null = std::fs::File::options().write(true).open("/dev/null")?;
        let old = unsafe {
            TTY.store(libc::isatty(1) | libc::isatty(2) << 1, SeqCst);
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Under nohup the launcher and its child keep ignoring it.
            if old.sa_sigaction == libc::SIG_IGN {
                return Ok(Self { old: None });
            }
            // Kept open: a handler on another thread may still use it.
            NULL.store(null.into_raw_fd(), SeqCst);
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = on_hangup as libc::sighandler_t;
            new.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut new.sa_mask);
            if libc::sigaction(libc::SIGHUP, &new, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            old
        };
        Ok(Self { old: Some(old) })
    }

    pub(crate) fn seen(&self) -> bool {
        seen()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(old) = self.old.take() {
            unsafe { libc::sigaction(libc::SIGHUP, &old, std::ptr::null_mut()) };
        }
    }
}

/// Whether a guard caught a hangup.
pub(crate) fn seen() -> bool {
    SEEN.load(SeqCst)
}

/// Waits for `child`. Once `seen`, it gets SIGHUP, SIGTERM after `limit` and
/// SIGKILL after another `limit`. Each goes right after `try_wait` found it
/// running: it is not reaped yet, so its pid is still its own.
pub(crate) fn wait(
    child: &mut std::process::Child,
    seen: impl Fn() -> bool,
    limit: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let mut since = None;
    let mut sent = 0;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if seen() {
            let since = *since.get_or_insert_with(Instant::now);
            let due = (since.elapsed().as_secs_f64() / limit.as_secs_f64()) as usize;
            if sent <= due.min(2) {
                let sig = [libc::SIGHUP, libc::SIGTERM, libc::SIGKILL][sent];
                unsafe { libc::kill(child.id() as libc::pid_t, sig) };
                sent += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
