// trace:BUG-3054 | ai:codex
use crate::events::open_checked_event_log;
use rustix::fs::{Mode, OFlags};
use std::{fs, io::Write, path::Path, sync::OnceLock};
static DIR: OnceLock<fs::File> = OnceLock::new();
pub(crate) fn init(main: &Path) {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let open = || rustix::fs::open(main.join(".aida"), flags, Mode::empty());
    if let Some(Ok(dir)) = main.is_absolute().then(open) {
        let _ = DIR.set(dir.into());
    }
}
fn name(pid: i32) -> String {
    let pid = pid.unsigned_abs();
    let bytes = fs::read(format!("/proc/{pid}/comm")).unwrap_or_else(|_| b"unknown".to_vec());
    String::from_utf8_lossy(bytes.strip_suffix(b"\n").unwrap_or(&bytes))
        .replace(|c: char| c.is_whitespace() || c.is_control(), "_")
}
/// One write. At a file size limit the kernel also raises SIGXFSZ in this
/// thread, which ends the process by default: hold it back and drop it, so
/// the signals that follow the line are still sent.
// trace:BUG-3054 | ai:claude
fn append(file: &mut fs::File, line: &[u8]) {
    // SAFETY: local signal sets; only this thread's mask changes, and it is
    // restored before the function returns.
    unsafe {
        let (mut limit, mut before, mut pending) =
            std::mem::zeroed::<(libc::sigset_t, libc::sigset_t, libc::sigset_t)>();
        libc::sigemptyset(&mut limit);
        libc::sigaddset(&mut limit, libc::SIGXFSZ);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &limit, &mut before) != 0 {
            return;
        }
        libc::sigpending(&mut pending);
        let _ = file.write(line);
        // One that was pending before belongs to somebody else.
        if libc::sigismember(&pending, libc::SIGXFSZ) == 0 {
            let now = std::mem::zeroed::<libc::timespec>();
            libc::sigtimedwait(&limit, std::ptr::null_mut(), &now);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
    }
}
pub(crate) struct Note(i32, &'static str, Option<String>);
pub(crate) fn note(target: i32, reason: &'static str) -> Note {
    Note(target, reason, DIR.get().map(|_| name(target)))
}
impl Note {
    pub(crate) fn sent(&self, sig: impl std::fmt::Display) {
        let (Some(dir), Self(target, reason, Some(comm))) = (DIR.get(), self) else {
            return;
        };
        let flags = libc::O_WRONLY | libc::O_CREAT;
        if let Ok(mut file) = open_checked_event_log(dir, c"signals.log", flags) {
            let pid = std::process::id() as i32;
            let time = chrono::Utc::now().timestamp_millis();
            let sender = name(pid);
            let line = format!("{time} {sig} {target} {comm} {reason} {pid} {sender}\n");
            append(&mut file, line.as_bytes());
        }
    }
}
pub(crate) fn start(pid: u32) {
    let Some(dir) = DIR.get() else { return };
    let log = open_checked_event_log(dir, c"signals.log", libc::O_RDONLY);
    let meta = log.and_then(|f| f.metadata());
    if meta.is_ok_and(|m| m.len() > 1 << 20) {
        let _ = rustix::fs::renameat(dir, "signals.log", dir, "signals.log.1");
    }
    // SAFETY: getpgid only queries the spawned child.
    let pgid = unsafe { libc::getpgid(pid as i32) };
    note(pid as i32, "lane-start").sent(format_args!("pgid={pgid}"));
}
