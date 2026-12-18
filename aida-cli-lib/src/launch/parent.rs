use std::io;
use std::process::{Child, Command};

// trace:BUG-2883 | ai:codex
pub(crate) fn set_child_umask(cmd: &mut Command, mode: libc::mode_t) {
    use std::os::unix::process::CommandExt;
    // SAFETY: umask is async-signal-safe and affects only the child here.
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(mode);
            Ok(())
        });
    }
}

/// Arm and judge processes must die even if compete is killed without cleanup.
/// Arm before exec and recheck the parent to close the fork/prctl race.
// trace:BUG-2439 | ai:codex
pub(crate) fn bind_child_to_parent(cmd: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: the post-fork closure uses only async-signal-safe syscalls,
        // allocates nothing, and changes only the child process's death signal.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ECHILD));
                }
                Ok(())
            });
        }
    }
}

// trace:TASK-HOME-2151 | ai:codex
// trace:TASK-HOME-2152 | ai:codex
#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn spawn_next(
    mut cmd: Command,
    writer: i32,
    set: libc::sigset_t,
    successor: bool,
    marked: bool,
) -> io::Result<Option<Child>> {
    use crate::launch_sequence::SIGNALS;
    use std::ffi::CString;
    use std::os::unix::process::CommandExt;
    // Outside Linux's errno range, so an unrelated spawn error passes through.
    const STATUS_UNAVAILABLE: i32 = 4096;
    let path = CString::new(format!("/proc/{}/status", std::process::id())).unwrap();
    let mask = SIGNALS
        .into_iter()
        .filter(|&signal| unsafe { libc::sigismember(&set, signal) == 1 })
        .fold(0, |mask, signal| mask | (1_u64 << (signal - 1)));
    // SAFETY: the child hook calls only async-signal-safe operations.
    unsafe {
        cmd.pre_exec(move || {
            // The parent stays blocked inside spawn while we inspect its pending signals.
            // A later parent-PID signal belongs to this launch and is handled after spawn.
            match parent_pending(&path) {
                Ok(Some(pending)) if pending & mask != 0 => {
                    return Err(io::Error::from_raw_os_error(libc::ECANCELED));
                }
                // The caller can free its mark and try again. trace:TASK-4360 | ai:claude
                Err(e)
                    if marked && matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) =>
                {
                    return Err(e);
                }
                Ok(None) | Err(_) if successor => {
                    return Err(io::Error::from_raw_os_error(STATUS_UNAVAILABLE));
                }
                _ => {}
            }
            // trace:TASK-4355 | ai:codex
            for signal in SIGNALS {
                if libc::sigismember(&set, signal) == 1
                    && libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR
                {
                    return Err(io::Error::last_os_error());
                }
            }
            let ready = libc::fcntl(writer, libc::F_SETFD, 0) >= 0
                && libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) >= 0;
            ready.then_some(()).ok_or_else(io::Error::last_os_error)
        });
    }
    match cmd.spawn() {
        Err(error) if error.raw_os_error() == Some(STATUS_UNAVAILABLE) => Ok(None),
        result => result.map(Some),
    }
}

#[cfg(target_os = "linux")]
fn parent_pending(path: &std::ffi::CStr) -> io::Result<Option<u64>> {
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let fd = unsafe { libc::open(path.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let pending = read_pending(fd);
    unsafe { libc::close(fd) };
    Ok(pending)
}

#[cfg(target_os = "linux")]
fn read_pending(fd: i32) -> Option<u64> {
    let mut chunk = [0_u8; 512];
    let mut line = [0_u8; 24]; // Eight-byte field name and separator, then 16 hex digits.
    let (mut len, mut thread_pending) = (0, None);
    loop {
        let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            return None;
        }
        for &byte in &chunk[..n as usize] {
            if byte == b'\n' {
                if len == line.len() && line[8..].iter().all(u8::is_ascii_hexdigit) {
                    let parse =
                        || u64::from_str_radix(std::str::from_utf8(&line[8..]).ok()?, 16).ok();
                    match &line[..8] {
                        b"SigPnd:\t" => thread_pending = parse(),
                        b"ShdPnd:\t" => return Some(thread_pending? | parse()?),
                        _ => {}
                    }
                }
                len = 0;
            } else {
                if let Some(slot) = line.get_mut(len) {
                    *slot = byte;
                }
                len = (len + 1).min(line.len() + 1);
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn interrupt_sequence_fixture(cmd: &mut Command, signal: i32, child: bool) {
    use std::os::unix::process::CommandExt;
    let pid = std::process::id() as libc::pid_t;
    unsafe {
        cmd.pre_exec(move || {
            if libc::getppid() != pid {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            let target = if child { libc::getpid() } else { pid };
            (libc::kill(target, signal) == 0)
                .then_some(())
                .ok_or_else(io::Error::last_os_error)
        });
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn limit_sequence_fixture(cmd: &mut Command, limit: i32) {
    use std::os::unix::process::CommandExt;
    let (rlim_cur, rlim_max) = (limit as libc::rlim_t, 128);
    let limit = libc::rlimit { rlim_cur, rlim_max };
    let set = move || match unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    };
    // SAFETY: the hook only lowers the child's own descriptor limit.
    unsafe { cmd.pre_exec(set) };
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn mask_reserved_sequence_fixture(how: libc::c_int, signal: i32) -> io::Result<()> {
    const WORD_BITS: usize = libc::c_ulong::BITS as usize;
    let mut set = [0 as libc::c_ulong; 128 / WORD_BITS];
    let bit = (signal - 1) as usize;
    set[bit / WORD_BITS] = 1 << (bit % WORD_BITS);
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            how,
            set.as_ptr(),
            std::ptr::null_mut::<libc::c_void>(),
            (libc::SIGRTMAX() as usize).div_ceil(64) * 8,
        )
    };
    (rc == 0).then_some(()).ok_or_else(io::Error::last_os_error)
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn unblock_reserved_sequence_fixture(cmd: &mut Command, signal: i32) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the hook only builds a stack mask and invokes the raw syscall.
    unsafe { cmd.pre_exec(move || mask_reserved_sequence_fixture(libc::SIG_UNBLOCK, signal)) };
}

// The fixture driver must not inherit glibc's ignored posix_spawn signals.
// trace:TASK-4355 BUG-2926 | ai:claude
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn restore_reserved_sequence_fixture(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the child hook uses only stack data and signal syscalls.
    unsafe {
        cmd.pre_exec(|| {
            let mask_bytes = (libc::SIGRTMAX() as usize).div_ceil(64) * 8;
            let action = [0_u64; 8];
            for signal in [32, 33] {
                if libc::syscall(
                    libc::SYS_rt_sigaction,
                    signal,
                    action.as_ptr(),
                    std::ptr::null_mut::<libc::c_void>(),
                    mask_bytes,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                mask_reserved_sequence_fixture(libc::SIG_UNBLOCK, signal)?;
            }
            Ok(())
        });
    }
}
