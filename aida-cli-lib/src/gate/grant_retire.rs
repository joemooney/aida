// mandate-gate
//! STORY-4458 slice 3A: `aida mandate retire-grants` puts old session grant
//! records away in `session-grants-archive/<first two hex>/<id>.json`, so
//! renewal, status and the census no longer read them. A put-away grant is
//! refused like an expired one ([`super::read_grant_checked`]).
// trace:STORY-4458 | ai:claude

use super::{binding_process, grant_archive_dir, grant_dir, lock_grant_record_bounded, SeatGrant};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

/// `--days` below this is refused: status shows ended grants 24 hours back.
// trace:STORY-4458 | ai:claude
pub(crate) const MIN_DAYS: u32 = 2;

// trace:STORY-4458 | ai:claude
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetireOptions {
    pub days: u32,
    pub max: usize,
    pub dry_run: bool,
}

/// What one run did. `left` counts the old records still live afterwards.
// trace:STORY-4458 | ai:claude
#[derive(Debug, Default, Serialize)]
pub(crate) struct RetireReport {
    pub dry_run: bool,
    pub another_run_active: bool,
    pub files_read: usize,
    pub names_ignored: usize,
    pub vanished: usize,
    pub candidates: Vec<String>,
    pub moved: Vec<String>,
    pub skipped_busy: Vec<String>,
    pub skipped_live_child: Vec<String>,
    pub skipped_live_process: Vec<String>,
    pub in_both_places: Vec<String>,
    pub left: usize,
}

impl RetireReport {
    pub(crate) fn text(&self, folder: &Path) -> String {
        if self.another_run_active {
            return "another retire-grants run is active; 0 moved\n".into();
        }
        let verb = if self.dry_run {
            "would put away"
        } else {
            "put away"
        };
        let mut out =
            format!(
            "{} old session grant(s) {verb} in {} ({} grant files read, {} other names ignored)\n",
            if self.dry_run { self.candidates.len() } else { self.moved.len() },
            folder.display(),
            self.files_read,
            self.names_ignored
        );
        for (what, ids) in [
            ("busy", &self.skipped_busy),
            ("with a live child", &self.skipped_live_child),
            ("bound to a live process", &self.skipped_live_process),
            ("in both places", &self.in_both_places),
        ] {
            out.push_str(&format!("  skipped {} {what}", ids.len()));
            if !ids.is_empty() {
                out.push_str(&format!(": {}", ids.join(", ")));
            }
            out.push('\n');
        }
        out.push_str(&format!(
            "  {} old grant(s) left in the live folder\n",
            self.left
        ));
        out
    }
}

/// The operator floor of the other mandate commands, on the host only.
// trace:STORY-4458 | ai:claude
pub(crate) fn retire_grants_as_operator(opts: RetireOptions) -> Result<RetireReport> {
    super::super::mandate::require_mandate_human()?;
    if super::super::ledger::contained() {
        bail!("`aida mandate retire-grants` runs on the host only, never in a contained lane");
    }
    if super::super::kernel_deps::operator_principal().is_empty() {
        bail!("`aida mandate retire-grants` needs a known operator ($USER)");
    }
    retire_grants(opts, Utc::now())
}

/// Why a record does not qualify by its own part of the rule.
#[derive(PartialEq)]
enum Own {
    Old,
    NotOld,
    LiveProcess,
}

/// The record's own part of "old": revoked or expired, the later of its
/// revocation and expiry more than `days` ago, and no bound process alive.
/// The last part is permanent: a relay parent renewal (TASK-3119) supersedes
/// an expired root a living relay still holds, so that root stays live. A
/// process in another pid namespace cannot be probed and counts as alive.
// trace:STORY-4458 | ai:claude
fn own_rule(g: &SeatGrant, now: DateTime<Utc>, days: u32) -> Own {
    let ended_at = g.revoked_at.map_or(g.expires_at, |r| r.max(g.expires_at));
    let ended = g.revoked_at.is_some() || g.expires_at <= now;
    if !ended || now - ended_at <= Duration::days(i64::from(days)) {
        return Own::NotOld;
    }
    let alive = g
        .binding
        .iter()
        .filter_map(|t| binding_process(t))
        .any(|(pid, ns, start)| {
            ns.is_some_and(|ns| {
                super::super::review_authority::non_host_pid_ns().as_deref() != Some(ns)
            }) || aida_core::liveness::process_identity_matches_strict(pid, start)
        });
    if alive {
        Own::LiveProcess
    } else {
        Own::Old
    }
}

fn open_dir(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// `mkdir` (mode 700) unless present, then open it as a real directory.
fn ensure_dir(path: &Path) -> Result<File> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("cannot create {}", path.display()))
        }
        _ => {}
    }
    open_dir(path).with_context(|| format!("{} is not a real directory", path.display()))
}

fn read_nofollow(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// One `renameat2(RENAME_NOREPLACE)`: never replaces an archived copy.
fn move_noreplace(from: &File, to: &File, name: &str) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let name = std::ffi::CString::new(name)?;
        // SAFETY: two open directory fds and one NUL-terminated name.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                from.as_raw_fd(),
                name.as_ptr(),
                to.as_raw_fd(),
                name.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (from, to, name);
        Err(std::io::Error::other("grants are put away on Linux only"))
    }
}

// trace:STORY-4458 | ai:claude
fn retire_grants(opts: RetireOptions, now: DateTime<Utc>) -> Result<RetireReport> {
    use fs2::FileExt;
    if opts.days < MIN_DAYS {
        bail!("--days must be at least {MIN_DAYS}: status shows ended grants 24 hours back");
    }
    let mut report = RetireReport {
        dry_run: opts.dry_run,
        ..Default::default()
    };
    let (live_path, archive_path) = (grant_dir()?, grant_archive_dir()?);
    let archive = ensure_dir(&archive_path)?;
    // One run lock for the whole run (and for a later restore).
    let run_lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(archive_path.join(".run.lock"))
        .context("cannot open the retire-grants run lock")?;
    if run_lock.try_lock_exclusive().is_err() {
        report.another_run_active = true;
        return Ok(report);
    }
    let live = match open_dir(&live_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        other => other.with_context(|| format!("cannot open {}", live_path.display()))?,
    };
    if test_seam::archive_dev(archive.metadata()?.dev()) != live.metadata()?.dev() {
        bail!(
            "{} is on another file system than the live grants; nothing was moved",
            archive_path.display()
        );
    }
    // Scan once. Any grant-shaped file that cannot be read or parsed stops
    // the run: it could be the child of any candidate.
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&live_path)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        match name
            .strip_suffix(".json")
            .filter(|id| super::canonical_grant_id(id))
        {
            Some(id) => names.push(id.to_string()),
            None => report.names_ignored += 1,
        }
    }
    test_seam::after_listing();
    let mut records: HashMap<String, SeatGrant> = HashMap::new();
    for id in names {
        let bytes = match read_nofollow(&live_path.join(format!("{id}.json"))) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                report.vanished += 1;
                continue;
            }
            Err(e) => bail!("cannot read grant file {id}.json ({e}); nothing was moved"),
        };
        report.files_read += 1;
        match serde_json::from_slice::<SeatGrant>(&bytes) {
            Ok(g) if g.id == id => records.insert(id, g),
            _ => bail!("grant file {id}.json does not parse as its grant; nothing was moved"),
        };
    }
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for g in records.values() {
        if let Some(p) = &g.parent_grant_id {
            children.entry(p.as_str()).or_default().push(&g.id);
        }
    }
    let mut old: HashSet<&str> = HashSet::new();
    for g in records.values() {
        match own_rule(g, now, opts.days) {
            Own::Old => {
                old.insert(&g.id);
            }
            Own::LiveProcess => report.skipped_live_process.push(g.id.clone()),
            Own::NotOld => {}
        }
    }
    // A record with a child that stays live is never a candidate.
    loop {
        let blocked: Vec<&str> = old
            .iter()
            .copied()
            .filter(|id| {
                children
                    .get(id)
                    .is_some_and(|c| c.iter().any(|c| !old.contains(c)))
            })
            .collect();
        if blocked.is_empty() {
            break;
        }
        for id in blocked {
            old.remove(id);
            report.skipped_live_child.push(id.to_string());
        }
    }
    let depth = |id: &str| {
        let mut at = records.get(id).and_then(|g| g.parent_grant_id.as_deref());
        let mut n = 0;
        while let (Some(p), true) = (at, n < 64) {
            n += 1;
            at = records.get(p).and_then(|g| g.parent_grant_id.as_deref());
        }
        n
    };
    let mut order: Vec<(usize, &str)> = old.iter().map(|id| (depth(id), *id)).collect();
    order.sort_by(|a, b| b.cmp(a));
    report.candidates = order
        .iter()
        .take(opts.max)
        .map(|(_, id)| id.to_string())
        .collect();
    if opts.dry_run {
        report.left = old.len();
        return Ok(report);
    }
    // Each move takes the record lock renew's extension, revoke, stamps and
    // binds take, and re-checks the record's OWN part of the rule under it.
    // The parent -> children part comes from the scan, which is enough: a
    // child of an expired or revoked parent is never valid (a child gets its
    // parent's `expires_at`, so it is born expired; a revoked parent fails
    // the chain's parent check; a put-away parent reads as a refusal), and no
    // write makes an expired or revoked record live again (renew never
    // revives, revoke only sets `revoked_at`, a launcher cap only shortens,
    // the relay renewal mints a new record). The record lock is not absolute
    // here: `sweep_grant_locks` removes the lock file of an ended grant even
    // while held, so a revoke can rewrite the live file after the move; both
    // copies then refuse, and the next run names it "in both places".
    let mut moved: HashSet<String> = HashSet::new();
    let mut touched: HashMap<String, File> = HashMap::new();
    for id in &report.candidates {
        if children
            .get(id.as_str())
            .is_some_and(|c| c.iter().any(|c| !moved.contains(*c)))
        {
            report.skipped_live_child.push(id.clone());
            continue;
        }
        test_seam::before_lock(id);
        let Ok(lock) = lock_grant_record_bounded(id) else {
            report.skipped_busy.push(id.clone());
            continue;
        };
        let name = format!("{id}.json");
        let cur = read_nofollow(&live_path.join(&name))
            .ok()
            .and_then(|b| serde_json::from_slice::<SeatGrant>(&b).ok());
        match cur.map(|g| own_rule(&g, Utc::now(), opts.days)) {
            Some(Own::Old) => {}
            Some(Own::LiveProcess) => {
                report.skipped_live_process.push(id.clone());
                continue;
            }
            _ => continue,
        }
        let sub = id[..2].to_string();
        if !touched.contains_key(&sub) {
            touched.insert(sub.clone(), ensure_dir(&archive_path.join(&sub))?);
        }
        test_seam::before_rename(id);
        match move_noreplace(&live, &touched[&sub], &name) {
            Ok(()) => {
                moved.insert(id.clone());
            }
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
                report.in_both_places.push(id.clone())
            }
            Err(e) => bail!("cannot put away grant {id}: {e}"),
        }
        drop(lock);
    }
    // No fsync per move (a lost rename only leaves a record live): each
    // touched archive folder and the live folder once, at the end.
    for dir in touched.values().chain([&live]) {
        dir.sync_all()?;
    }
    super::sweep_grant_locks(Utc::now());
    report.moved = order
        .iter()
        .filter(|(_, id)| moved.contains(*id))
        .map(|(_, id)| id.to_string())
        .collect();
    report.left = old.len() - moved.len();
    Ok(report)
}

/// STORY-4458: names in the archive subfolders, counted by `readdir` only;
/// no archived file is opened. Status prints it.
// trace:STORY-4458 | ai:claude
pub(crate) fn archived_count() -> (usize, std::path::PathBuf) {
    let Ok(dir) = grant_archive_dir() else {
        return (0, "session-grants-archive".into());
    };
    let count = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .count();
    (count, dir)
}

/// Test seams: the hooks the race tests land a concurrent writer through and
/// an injected archive `st_dev`. Pass-through in production.
// trace:STORY-4458 | ai:claude
#[cfg(not(test))]
mod test_seam {
    pub(super) fn archive_dev(dev: u64) -> u64 {
        dev
    }
    pub(super) fn after_listing() {}
    pub(super) fn before_lock(_id: &str) {}
    pub(super) fn before_rename(_id: &str) {}
}

#[cfg(test)]
#[path = "tests/story_4458_retire_seam.rs"]
pub(crate) mod test_seam;

#[cfg(test)]
#[path = "tests/story_4458_retire_grants_tests.rs"]
mod tests;
