// trace:TASK-3784 | ai:codex
pub(crate) use crate::codex_tool_env::test_support::codex_probe_script;
pub(crate) use aida_testkit::test_exec::*;

/// A duplicate of this process's descriptor for `path`, if one is open. Like the
/// copy a forked child has until it execs, it shares the file's `flock`.
// trace:TASK-4296 | ai:claude
#[cfg(target_os = "linux")]
pub(crate) fn copy_of_open_file(path: &std::path::Path) -> Option<std::fs::File> {
    let path = path.canonicalize().ok()?;
    let entries = std::fs::read_dir("/proc/self/fd").ok()?;
    let fd = entries.flatten().find_map(|entry| {
        (std::fs::read_link(entry.path()).ok()? == path)
            .then(|| entry.file_name().to_str()?.parse().ok())?
    })?;
    // SAFETY: the caller's fixture alone uses `path` and keeps it open during this call.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    fd.try_clone_to_owned().ok().map(Into::into)
}
