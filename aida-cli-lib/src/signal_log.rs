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
/// [`init`] for a checkout whose main checkout is not known yet. Reads files
/// only: it stands right before a launch, where a git that hangs would keep
/// the child from starting and its watchdog from being asked.
// trace:BUG-3054 | ai:claude
pub(crate) fn init_from(checkout: &Path) {
    match crate::seat_clone::main_for(checkout) {
        crate::seat_clone::MainFor::Verified(main) => init(&main),
        crate::seat_clone::MainFor::Unverified(_) => (),
        crate::seat_clone::MainFor::NotAClone => {
            if let Some(main) = crate::now::primary_root_from_files(checkout) {
                init(&main);
            }
        }
    }
}
/// One write, or none when the line would pass this process's file size limit:
/// the kernel would cut it, or raise SIGXFSZ and end the process before the
/// signals that follow the line are sent.
// trace:BUG-3054 | ai:claude
pub(crate) fn append(file: &mut fs::File, line: &[u8]) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes into the valid local struct.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) } == 0;
    let end = file.metadata().map(|m| m.len() + line.len() as u64);
    if known && end.is_ok_and(|end| end <= limit.rlim_cur) {
        let _ = file.write(line);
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
