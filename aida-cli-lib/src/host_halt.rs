//! The host halt gate: a shared, store-backed record that refuses every agent
//! launch on a host (`coordination/host-halts/<host>.toml`) or on every host
//! (`coordination/host-halt-fleet.toml`). The read fails closed: only a record
//! that is absent inside a verified directory is clear.
// trace:STORY-3537 | ai:claude

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Deserialize;

/// Exit code of a launch refused because its host is halted.
pub(crate) const EXIT_CODE: i32 = 38;
const HOST_DIR: &str = "coordination/host-halts";
const COORDINATION: &str = "coordination";
const FLEET_NAME: &str = "host-halt-fleet.toml";
#[cfg_attr(not(unix), allow(dead_code))]
const MAX_BYTES: u64 = 4096;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HaltRecord {
    version: u32,
    scope: String,
    host: Option<String>,
    actor: String,
    reason: String,
    started_at: DateTime<Utc>,
    review_by: Option<DateTime<Utc>>,
}

/// A launch refused by a halt, or by halt state the gate could not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostHalted(pub(crate) String);

impl std::fmt::Display for HostHalted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostHalted {}

/// What the gate decides for this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HaltView {
    Clear,
    Halted(HostHalted),
}

/// Refuse a launch from `root` while this host is halted.
pub(crate) fn refuse_launch(root: &Path) -> Result<()> {
    match status(root) {
        HaltView::Clear => Ok(()),
        HaltView::Halted(halted) => {
            REFUSALS.with(|n| n.set(n.get() + 1));
            Err(halted.into())
        }
    }
}

/// [`refuse_launch`] from the pinned host main, else the current directory.
pub(crate) fn refuse_launch_here(host_main: Option<&Path>) -> Result<()> {
    match host_main {
        Some(root) => refuse_launch(root),
        None => refuse_launch(&std::env::current_dir().map_err(|e| {
            HostHalted(format!(
                "host halt state unreadable at the current directory: {e}; launches refused"
            ))
        })?),
    }
}

/// The one reader behind every refusal and surface.
pub(crate) fn status(root: &Path) -> HaltView {
    status_at(root, Utc::now())
}

fn status_at(root: &Path, now: DateTime<Utc>) -> HaltView {
    use aida_core::store_locate::StoreMiss;
    // Unit tests run in a checkout whose configured store CI never attaches;
    // only a test that names its host (the seam below) exercises the gate.
    #[cfg(test)]
    if TEST_HOST.with(|h| h.borrow().is_none()) {
        return HaltView::Clear;
    }
    #[cfg(test)]
    TEST_BEFORE_READ.with(|hook| hook.borrow_mut().as_mut().map(|f| f()));
    // The locator reads an unreadable config as absent; the gate must not.
    // trace:STORY-3537 | ai:claude
    if let Err(view) = configs_readable(root) {
        return view;
    }
    let store = match aida_core::store_locate::locate_distributed_store_from(root) {
        Ok(store) => store,
        Err(StoreMiss::StoreMissing { config, .. }) => {
            return unreadable(
                &config,
                "the configured store is missing or not a directory",
            );
        }
        Err(_) => return HaltView::Clear,
    };
    let host = match os_host_name().as_deref().and_then(valid_host) {
        Some(host) => host,
        None => return unreadable(&store, "this host has no valid name"),
    };
    let host_file = format!("{host}.toml");
    let reads = [
        (HOST_DIR, host_file.as_str(), Some(host.as_str())),
        (COORDINATION, FLEET_NAME, None),
    ];
    for (dir, name, stem) in reads {
        let path = store.join(dir).join(name);
        let raw = match read_record(&store, dir, name) {
            Ok(None) => continue,
            Ok(Some(raw)) => raw,
            Err(e) => return unreadable(&path, &e),
        };
        match parse(&raw, stem) {
            Ok(record) => return HaltView::Halted(HostHalted(message(&record, now))),
            Err(e) => return unreadable(&path, &e),
        }
    }
    HaltView::Clear
}

/// Every project config the locator would consult, from `root` up to the
/// first one that reads, is absent or readable: an I/O failure (permission,
/// a directory in the file's place) refuses with the path named, so a failed
/// discovery never reads as "genuinely unconfigured".
// trace:STORY-3537 | ai:claude
fn configs_readable(root: &Path) -> Result<(), HaltView> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    for dir in root.ancestors() {
        let config = dir.join(".aida").join("config.toml");
        match std::fs::read(&config) {
            Ok(_) => return Ok(()),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => {}
            Err(e) => return Err(unreadable(&config, &format!("project config: {e}"))),
        }
    }
    Ok(())
}

/// Halt refusals issued on this thread; a reset taken before a launch
/// restores its prior state when this moves (see `PriorVerdict`).
// trace:STORY-3537 | ai:claude
pub(crate) fn refusals() -> u64 {
    REFUSALS.with(std::cell::Cell::get)
}

thread_local! {
    static REFUSALS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn unreadable(path: &Path, error: &str) -> HaltView {
    HaltView::Halted(HostHalted(format!(
        "host halt state unreadable at {}: {error}; launches refused",
        path.display()
    )))
}

#[cfg(test)]
thread_local! {
    /// The host name a test pretends to run on.
    pub(crate) static TEST_HOST: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    /// Runs before each read, so a test can install a halt between checks.
    // trace:STORY-3537 | ai:claude
    pub(crate) static TEST_BEFORE_READ: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// This host's name from the OS, never from a test override variable.
fn os_host_name() -> Option<String> {
    #[cfg(test)]
    if let Some(host) = TEST_HOST.with(|h| h.borrow().clone()) {
        return Some(host);
    }
    sysinfo::System::host_name()
}

/// Lowercased; letters, digits, `-`, `_` and `.`, starting with a letter or digit.
fn valid_host(raw: &str) -> Option<String> {
    let host = raw.trim().to_ascii_lowercase();
    let ok = !host.is_empty()
        && host.len() <= 253
        && host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !host.contains("..")
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then_some(host)
}

fn parse(raw: &[u8], stem: Option<&str>) -> Result<HaltRecord, String> {
    let text = std::str::from_utf8(raw).map_err(|e| e.to_string())?;
    let record: HaltRecord = toml::from_str(text).map_err(|e| e.to_string())?;
    let scope_ok = match stem {
        Some(stem) => record.scope == "host" && record.host.as_deref() == Some(stem),
        None => record.scope == "fleet" && record.host.is_none(),
    };
    if record.version != 1 {
        return Err(format!("unsupported version {}", record.version));
    }
    if !scope_ok {
        return Err("scope or host does not match the file".into());
    }
    let text_ok = |s: &str, max: usize| {
        !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
    };
    if !text_ok(&record.actor, 256) || !text_ok(&record.reason, 512) {
        return Err("actor or reason is empty, too long or has control characters".into());
    }
    if record.review_by.is_some_and(|r| r <= record.started_at) {
        return Err("review_by is not after started_at".into());
    }
    Ok(record)
}

fn message(record: &HaltRecord, now: DateTime<Utc>) -> String {
    let (who, resume) = match &record.host {
        Some(host) => (format!("host {host}"), format!("aida host resume {host}")),
        None => (
            "all hosts".to_string(),
            "aida host resume --all".to_string(),
        ),
    };
    let mut text = format!(
        "{who} halted by {} since {}: {}; resume with '{resume}'",
        record.actor,
        record
            .started_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        record.reason
    );
    // An expired halt stays halted until an explicit resume (ruling Q1).
    if let Some(review_by) = record.review_by.filter(|r| *r <= now) {
        let ago = (now - review_by).num_minutes();
        text.push_str(&format!(
            "; EXPIRED {}h{:02}m ago; still halted until '{resume}'",
            ago / 60,
            ago % 60
        ));
    }
    text
}

/// The record `dir/name` under `store`: `Ok(None)` only when a path component
/// is absent inside a directory already opened without following links.
#[cfg(unix)]
fn read_record(store: &Path, dir: &str, name: &str) -> Result<Option<Vec<u8>>, String> {
    use rustix::fs::{fstat, openat, FileType, Mode, OFlags, CWD};
    use rustix::io::Errno;
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut handle = openat(
        CWD,
        store,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("cannot open the store: {e}"))?;
    for part in dir.split('/') {
        handle = match openat(&handle, part, flags | OFlags::DIRECTORY, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(format!("{part} is not a plain directory: {e}")),
        };
    }
    let fd = match openat(&handle, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let stat = fstat(&fd).map_err(|e| e.to_string())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err("not a regular file".into());
    }
    let mut raw = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() as u64 > MAX_BYTES {
        return Err(format!("larger than {MAX_BYTES} bytes"));
    }
    Ok(Some(raw))
}

/// Without descriptor-relative reads, only absence is clear.
#[cfg(not(unix))]
fn read_record(store: &Path, dir: &str, name: &str) -> Result<Option<Vec<u8>>, String> {
    let probe = if dir == HOST_DIR {
        store.join(dir)
    } else {
        store.join(dir).join(name)
    };
    match std::fs::symlink_metadata(&probe) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err("halt state present on a platform without safe reads".into()),
    }
}
