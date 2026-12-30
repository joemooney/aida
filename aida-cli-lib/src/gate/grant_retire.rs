// mandate-gate
//! STORY-4458: `aida mandate retire-grants` puts old session grant records
//! away, unchanged and never deleted, in
//! `session-grants-archive/<first two hex>/<id>.json`. A put-away grant that
//! is presented is refused with its own reason ([`super::with_archive`]);
//! every other reader sees it as absent. Nothing but this command moves one.
// trace:STORY-4458 | ai:claude

use super::{binding_process, grant_archive_dir, grant_dir, lock_grant_record_bounded, SeatGrant};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// `--days` below this is refused: status shows ended grants 24 hours back.
// trace:STORY-4458 | ai:claude
pub(crate) const MIN_DAYS: u32 = 2;
/// A record whose binding names no process is old only this long after it
/// ended, whatever `--days` says (a larger `--days` still counts).
// trace:STORY-4458 | ai:claude
const NO_PROCESS_DAYS: i64 = 30;

const BUSY: &str = "busy";
const LIVE_CHILD: &str = "live child";
const LIVE_PROCESS: &str = "live process";
const IN_BOTH_PLACES: &str = "in both places";
const NAMES_NO_PROCESS: &str = "names no process, younger than 30 days";

// trace:STORY-4458 | ai:claude
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetireOptions {
    pub days: u32,
    pub max: usize,
    pub dry_run: bool,
}

/// What one run did. `skipped`: the records old by their end that stay, by
/// reason; `left`: the old ones `--max` left for the next run.
// trace:STORY-4458 | ai:claude
#[derive(Debug, Default, Serialize)]
pub(crate) struct RetireReport {
    pub folder: PathBuf,
    pub dry_run: bool,
    pub another_run_active: bool,
    pub files_read: usize,
    pub vanished: usize,
    pub moved: Vec<String>,
    pub would_put_away: Vec<String>,
    pub skipped: BTreeMap<&'static str, Vec<String>>,
    pub left: usize,
}

impl RetireReport {
    fn skip(&mut self, id: &str, reason: &'static str) {
        self.skipped.entry(reason).or_default().push(id.to_string());
    }

    /// The report for a person.
    // trace:STORY-4458 | ai:claude
    pub(crate) fn text(&self) -> String {
        if self.another_run_active {
            return "another retire-grants run is active; 0 moved\n".into();
        }
        let (n, verb) = match self.dry_run {
            true => (self.would_put_away.len(), "would put away"),
            false => (self.moved.len(), "moved"),
        };
        let mut out = format!(
            "{n} {verb} to {}; {} grant files read, {} gone while reading\n",
            self.folder.display(),
            self.files_read,
            self.vanished
        );
        for (reason, ids) in &self.skipped {
            out += &format!("skipped {} ({reason}): {}\n", ids.len(), ids.join(", "));
        }
        out + &format!("{} left for the next run\n", self.left)
    }
}

/// The floor of the other operator commands of `aida mandate`, with their
/// refusal; also refused in a contained lane and off the host.
// trace:STORY-4458 | ai:claude
pub(crate) fn retire_grants_as_operator(opts: RetireOptions) -> Result<RetireReport> {
    if crate::gate::mandate::require_mandate_human().is_err()
        || crate::gate::ledger::contained()
        || super::in_foreign_pid_namespace()
        || crate::gate::mandate::operator_principal().trim().is_empty()
    {
        bail!("{}", crate::gate::mandate::MANDATE_HUMAN_REFUSAL);
    }
    retire_grants(opts, Utc::now())
}

/// How a record stands by its own part of the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Own {
    NotOld,
    Old,
    Stays(&'static str),
}

/// The record's own part of "old" (rules a, c and d): ended (revoked or
/// expired) more than `days` ago, the later of the two times counting; no
/// process it is bound to alive (one in another pid namespace, or one that
/// cannot be judged, counts as alive: this keeps the expired root of a
/// running relay, whose renewal reads it); and, when no binding names a
/// process, ended more than [`NO_PROCESS_DAYS`] ago.
// trace:STORY-4458 | ai:claude
fn own_rule(g: &SeatGrant, now: DateTime<Utc>, days: u32) -> Own {
    let age = now - g.revoked_at.map_or(g.expires_at, |r| r.max(g.expires_at));
    let canonical = uuid::Uuid::parse_str(&g.id).is_ok_and(|u| u.hyphenated().to_string() == g.id);
    if !canonical || age <= Duration::days(days.into()) {
        return Own::NotOld;
    }
    let here = crate::gate::review_authority::non_host_pid_ns();
    let mut processes = g
        .binding
        .iter()
        .filter_map(|t| binding_process(t))
        .peekable();
    if processes.peek().is_none() && age <= Duration::days(NO_PROCESS_DAYS) {
        return Own::Stays(NAMES_NO_PROCESS);
    }
    // A token of another namespace is alive. Every other token names a
    // process of this one (the command runs only in the host's), so it is
    // judged there; only a proven death (gone, exited, reused) is dead.
    let mine = aida_core::pid_observer::current_pid_namespace();
    match processes.any(|(pid, ns, start)| {
        ns.is_some_and(|ns| here.as_deref() != Some(ns))
            || !matches!(
                aida_core::proc_identity::observe_legacy_registry(pid, Some(start), mine),
                aida_core::proc_identity::Verdict::Dead(_)
            )
    }) {
        true => Own::Stays(LIVE_PROCESS),
        false => Own::Old,
    }
}

fn open_dir(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// `mkdir` mode 700 unless present; then it must be a real directory of
/// mode 700.
fn private_dir(path: &Path) -> Result<File> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("cannot create {}", path.display()))
        }
        _ => {}
    }
    let dir =
        open_dir(path).with_context(|| format!("{} is not a real directory", path.display()))?;
    let mode = dir.metadata()?.permissions().mode() & 0o777;
    if mode != 0o700 {
        bail!("{} has mode {mode:o}; it must be 700", path.display());
    }
    Ok(dir)
}

/// The grant in `<dir>/<id>.json`: no link followed, a regular file only.
/// `Ok(None)`: it does not parse as the grant `id`.
fn read_record(dir: &Path, id: &str) -> std::io::Result<Option<SeatGrant>> {
    use std::io::Read;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(format!("{id}.json")))?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice::<SeatGrant>(&bytes)
        .ok()
        .filter(|g| g.id == id))
}

/// One `renameat2(RENAME_NOREPLACE)` between the two opened directories:
/// an archived copy is never replaced.
fn move_noreplace(from: &File, to: &File, name: &str) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let name = std::ffi::CString::new(name)?;
        // SAFETY: two open directory descriptors and one NUL-terminated name.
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
        match rc {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (from, to, name);
        Err(std::io::Error::other("grants are put away on Linux only"))
    }
}

/// The archive (mode 700, a real directory, on the live folder's file
/// system) and its run lock, held; `None` while another run holds it.
// trace:STORY-4458 | ai:claude
fn open_archive(path: &Path, live: &File) -> Result<Option<(File, File)>> {
    use fs2::FileExt;
    let dir = private_dir(path)?;
    if test_seam::archive_dev(dir.metadata()?.dev()) != live.metadata()?.dev() {
        bail!(
            "{} is on another file system than the live grants; nothing was moved",
            path.display()
        );
    }
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.join(".run.lock"))
        .context("cannot open the retire-grants run lock")?;
    match lock.try_lock_exclusive() {
        Ok(()) => Ok(Some((dir, lock))),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e).context("cannot take the retire-grants run lock"),
    }
}

// trace:STORY-4458 | ai:claude
fn retire_grants(opts: RetireOptions, now: DateTime<Utc>) -> Result<RetireReport> {
    if opts.days < MIN_DAYS {
        bail!("`--days` must be at least {MIN_DAYS}: status shows ended grants 24 hours back");
    }
    let (live_path, archive_path) = (grant_dir()?, grant_archive_dir()?);
    let mut report = RetireReport {
        folder: archive_path.clone(),
        dry_run: opts.dry_run,
        ..Default::default()
    };
    let live = match open_dir(&live_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        other => other.with_context(|| format!("cannot open {}", live_path.display()))?,
    };
    // A dry run creates, locks and opens for writing nothing.
    let archive = match opts.dry_run {
        true => None,
        false => match open_archive(&archive_path, &live)? {
            None => {
                report.another_run_active = true;
                return Ok(report);
            }
            some => some,
        },
    };
    // Scan once. Any file with a grant's name that cannot be read or parsed
    // stops the run before the first move: it could be a child of any
    // candidate. One that is gone between listing and reading is skipped.
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&live_path)? {
        let name = entry?.file_name();
        match name.to_str().and_then(|n| n.strip_suffix(".json")) {
            Some(id) if uuid::Uuid::parse_str(id).is_ok() => names.push(id.to_string()),
            _ => {}
        }
    }
    test_seam::after_listing();
    let mut records: HashMap<String, SeatGrant> = HashMap::new();
    for id in names {
        match read_record(&live_path, &id) {
            Ok(Some(g)) => drop(records.insert(id, g)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => report.vanished += 1,
            Ok(None) => {
                bail!("the grant file {id}.json does not parse as its grant; nothing was moved")
            }
            Err(e) => bail!("cannot read the grant file {id}.json ({e}); nothing was moved"),
        }
    }
    report.files_read = records.len();
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut old = Vec::new();
    for g in records.values() {
        if let Some(parent) = &g.parent_grant_id {
            children.entry(parent.as_str()).or_default().push(&g.id);
        }
        match own_rule(g, now, opts.days) {
            Own::Old => old.push(g.id.as_str()),
            Own::Stays(why) => report.skip(&g.id, why),
            Own::NotOld => {}
        }
    }
    // Deepest first: every child is decided before its parent, and a record
    // that a staying record names as its parent stays (rule b).
    let depth = |id: &str| {
        let (mut n, mut at) = (
            0,
            records.get(id).and_then(|g| g.parent_grant_id.as_deref()),
        );
        while let Some(parent) = at.filter(|_| n < 64) {
            n += 1;
            at = records
                .get(parent)
                .and_then(|g| g.parent_grant_id.as_deref());
        }
        n
    };
    old.sort_by_cached_key(|id| (std::cmp::Reverse(depth(id)), *id));
    // Each move takes the record lock every writer of a grant takes and
    // judges the record's own part of the rule (a, c, d) again, as it reads
    // under that lock. The parent-child part (b) may come from the scan: a
    // child of an ended parent is never valid (`grant_chain_at` checks the
    // lifetime of every ancestor), and no write makes an ended record live
    // again (a renewal never revives, a revoke only sets `revoked_at`, a
    // launcher cap only shortens, a stamp or bind changes no lifetime, a
    // relay renewal and every mint write a NEW id). A writer that took the
    // lock before the move reads the record under it and writes nothing
    // once the record is gone, except when `sweep_grant_locks` removed a
    // held lock file: then a revoke can write the live file again after the
    // move. Both copies then refuse (the live one is revoked, the archived
    // one ended), and the next run that finds the live copy old names it
    // "in both places" and replaces nothing.
    let (mut moved, mut touched) = (HashSet::new(), HashMap::<&str, File>::new());
    let (mut failure, mut taken) = (None, 0);
    for id in old {
        if children
            .get(id)
            .is_some_and(|c| c.iter().any(|c| !moved.contains(c)))
        {
            report.skip(id, LIVE_CHILD);
            continue;
        }
        if taken == opts.max {
            report.left += 1;
            continue;
        }
        taken += 1;
        if archive.is_none() {
            moved.insert(id);
            report.would_put_away.push(id.to_string());
            continue;
        }
        test_seam::before_lock(id);
        let Ok(_lock) = lock_grant_record_bounded(id) else {
            report.skip(id, BUSY);
            continue;
        };
        let Ok(Some(current)) = read_record(&live_path, id) else {
            continue;
        };
        match own_rule(&current, Utc::now(), opts.days) {
            Own::Old => {}
            Own::Stays(why) => {
                report.skip(id, why);
                continue;
            }
            Own::NotOld => continue,
        }
        let sub = &id[..2];
        if !touched.contains_key(sub) {
            match private_dir(&archive_path.join(sub)) {
                Ok(dir) => drop(touched.insert(sub, dir)),
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        test_seam::before_rename(id);
        match move_noreplace(&live, &touched[sub], &format!("{id}.json")) {
            Ok(()) => {
                moved.insert(id);
                report.moved.push(id.to_string());
            }
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => report.skip(id, IN_BOTH_PLACES),
            Err(e) => {
                failure = Some(anyhow::anyhow!("cannot put away grant {id}: {e}"));
                break;
            }
        }
    }
    let Some((archive, _run_lock)) = archive else {
        return Ok(report);
    };
    // No fsync per move (a lost rename only leaves a record live): each
    // touched folder once, at the end.
    for dir in touched.values().chain([&live, &archive]) {
        dir.sync_all()?;
    }
    super::sweep_grant_locks(Utc::now());
    match failure {
        Some(e) => Err(e.context(format!("{} were moved before", report.moved.len()))),
        None => Ok(report),
    }
}

/// The names in the archive's subfolders, counted by `readdir` alone: no
/// archived record is opened. Status prints it.
// trace:STORY-4458 | ai:claude
pub(crate) fn archived_count() -> usize {
    let Ok(dir) = grant_archive_dir() else {
        return 0;
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten())
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".json")))
        .count()
}

/// Test seams: where the race tests land a concurrent writer, and an
/// injected archive `st_dev`. Pass-through in production.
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
#[path = "tests/story_4458_retire_grants_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/story_4458_retire_seam.rs"]
pub(crate) mod test_seam;
