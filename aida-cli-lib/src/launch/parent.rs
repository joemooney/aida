use std::io;
use std::process::{Child, Command};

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
#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn spawn_next(mut cmd: Command, writer: i32, set: libc::sigset_t) -> io::Result<Child> {
    use crate::launch_sequence::{FD, SIGNALS};
    use std::os::unix::process::CommandExt;
    // SAFETY: the child hook calls only async-signal-safe operations.
    unsafe {
        cmd.pre_exec(move || {
            for signal in SIGNALS {
                libc::signal(signal, libc::SIG_DFL);
            }
            let ready = libc::dup2(writer, FD) >= 0
                && libc::fcntl(FD, libc::F_SETFD, 0) >= 0
                && libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) >= 0;
            ready.then_some(()).ok_or_else(io::Error::last_os_error)
        });
    }
    cmd.spawn()
}
