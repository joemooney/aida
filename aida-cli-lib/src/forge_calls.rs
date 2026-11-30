//! Per-caller attribution of GitHub CLI invocations. GitHub reports one
//! account-wide core budget; this local log records which AIDA poller spent
//! it, so `aida doctor` can name the seat starving the train.
//!
//! Every `gh` resolution (and review-watch's pinned PATH spawn) appends one
//! `<unix-seconds> <caller>` line to `~/.aida/forge-calls.log`. The caller is
//! a process-wide label that poller entrypoints set; anything else is `cli`.
//! Recording is best effort: an unwritable log never fails the forge call.
// trace:BUG-2735 | ai:claude

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static CALLER: Mutex<&str> = Mutex::new("cli");
const LOG: &str = "forge-calls.log";
/// Rotate to `<log>.1` past this size; ~50k lines, well over an hour of calls.
const ROTATE_BYTES: u64 = 1 << 20;
const WINDOW_SECS: i64 = 3600;

fn swap(label: &'static str) -> &'static str {
    let mut caller = CALLER.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::replace(&mut *caller, label)
}

/// Label this process's forge calls for the rest of its life.
pub(crate) fn set_caller(label: &'static str) {
    swap(label);
}

/// Restores the previous caller label when dropped.
pub(crate) struct CallerScope(&'static str);

impl Drop for CallerScope {
    fn drop(&mut self) {
        swap(self.0);
    }
}

/// Label forge calls made until the returned guard drops.
pub(crate) fn scope(label: &'static str) -> CallerScope {
    CallerScope(swap(label))
}

pub(crate) fn log_path() -> Option<PathBuf> {
    Some(crate::kernel::aida_home_dir()?.join(".aida").join(LOG))
}

/// Append one call for the current caller.
pub(crate) fn record() {
    let caller = *CALLER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = log_path() else { return };
    let _ = append(&path, chrono::Utc::now().timestamp(), caller);
}

pub(crate) fn append(path: &Path, at: i64, caller: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_BYTES) {
        std::fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    // One short O_APPEND write per line keeps concurrent writers whole.
    options
        .open(path)?
        .write_all(format!("{at} {caller}\n").as_bytes())
}

/// Calls per caller since `now - 1h`, most first, from the log at `path`
/// and its rotated predecessor.
fn top_consumers(path: &Path, now: i64) -> Vec<(String, u64)> {
    let mut counts = BTreeMap::<String, u64>::new();
    for file in [path.with_extension("log.1"), path.to_path_buf()] {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        for line in text.lines() {
            let Some((at, caller)) = line.split_once(' ') else {
                continue;
            };
            if at
                .parse::<i64>()
                .is_ok_and(|at| at > now - WINDOW_SECS && at <= now)
            {
                *counts.entry(caller.to_owned()).or_default() += 1;
            }
        }
    }
    let mut top: Vec<_> = counts.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top
}

fn describe_in(path: &Path, now: i64) -> String {
    let top = top_consumers(path, now);
    if top.is_empty() {
        return "Top consumers in the last hour: none recorded.".into();
    }
    let list: Vec<_> = top
        .iter()
        .take(5)
        .map(|(caller, n)| format!("{caller} {n}"))
        .collect();
    format!("Top consumers in the last hour: {}.", list.join(", "))
}

/// `Top consumers in the last hour: review-watch 120, cli 4.`
pub(crate) fn describe_top_consumers(now: i64) -> String {
    match log_path() {
        Some(path) => describe_in(&path, now),
        None => "Top consumers in the last hour: unknown.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug2735_top_consumers_counts_the_last_hour_per_caller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".aida").join(LOG);
        assert_eq!(
            describe_in(&path, 10_000),
            "Top consumers in the last hour: none recorded."
        );
        let now = 10_000;
        for (at, caller) in [
            (now - 4000, "review-watch"), // outside the window
            (now + 5, "cli"),             // future: clock skew, not counted
            (now - 10, "review-watch"),
            (now - 20, "review-watch"),
            (now - 30, "auto-train"),
            (now - 5, "main-watch"),
        ] {
            append(&path, at, caller).unwrap();
        }
        std::fs::write(
            path.with_extension("log.1"),
            "9990 review-watch\nbad line\n",
        )
        .unwrap();
        assert_eq!(
            describe_in(&path, now),
            "Top consumers in the last hour: review-watch 3, auto-train 1, main-watch 1."
        );
    }

    #[test]
    fn bug2735_oversized_log_rotates_and_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG);
        std::fs::write(
            &path,
            format!("100 seat-watcher\n{}", " ".repeat(ROTATE_BYTES as usize)),
        )
        .unwrap();
        append(&path, 200, "seat-watcher").unwrap();
        assert!(path.with_extension("log.1").exists());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "200 seat-watcher\n"
        );
        assert_eq!(
            describe_in(&path, 300),
            "Top consumers in the last hour: seat-watcher 2."
        );
    }
}
