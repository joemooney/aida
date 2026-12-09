use crate::DoctorFinding;
use chrono::{DateTime, TimeDelta, Utc};
use rustix::fs::{flock, mkdirat, open, openat, FlockOperation, Mode, OFlags};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io::Write};

// trace:TASK-4264 | ai:codex
pub(crate) const CATEGORY: &str = "landing-read-failure";
const DIR: &str = "landing-read-failures";

#[derive(PartialEq, serde::Deserialize, serde::Serialize)]
struct Failure {
    count: u32,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    error: String,
}

// Resolve both runtime components relative to open, non-symlink directories.
fn directory(main: &Path, create: bool) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root = open(main, flags, Mode::empty())?;
    let runtime = openat(root, ".aida", flags, Mode::empty())?;
    if create {
        let _ = mkdirat(&runtime, DIR, Mode::from_bits_truncate(0o755));
    }
    openat(runtime, DIR, flags, Mode::empty())
}

fn pinned(fd: &OwnedFd) -> PathBuf {
    format!("/proc/self/fd/{}", fd.as_raw_fd()).into()
}

fn load(path: &Path) -> Option<Failure> {
    let bytes = crate::gate::dispatch_io::read_bounded_regular_file(path, 4096, false).ok()?;
    let row: Failure = serde_json::from_slice(&bytes).ok()?;
    (row.count > 0 && row.first <= row.last && row.error.chars().count() <= 300).then_some(row)
}

pub(crate) fn record(root: &Path, pr: u64, error: impl std::fmt::Display) {
    let main = crate::main_worktree_root_from(root);
    let _ = record_at(&main, pr, &error.to_string(), Utc::now());
}

fn record_at(main: &Path, pr: u64, error: &str, now: DateTime<Utc>) -> anyhow::Result<()> {
    let fd = directory(main, true)?;
    flock(&fd, FlockOperation::NonBlockingLockExclusive)?;
    let result = (|| {
        let dir = pinned(&fd);
        let path = dir.join(format!("PR-{pr}.json"));
        let mut row = load(&path).unwrap_or(Failure {
            count: 0,
            first: now,
            last: now,
            error: String::new(),
        });
        row.count = row.count.saturating_add(1);
        row.first = row.first.min(now);
        row.last = row.last.max(now);
        row.error = error.chars().take(300).collect();
        let mut staged = tempfile::NamedTempFile::new_in(dir)?;
        staged.write_all(&serde_json::to_vec(&row)?)?;
        staged.persist(path)?;
        Ok(())
    })();
    let _ = flock(&fd, FlockOperation::Unlock);
    result
}

pub(crate) fn scan(main: &Path) -> Vec<DoctorFinding> {
    use crate::forge::{forge_for_kind, github_stall_read, resolve_forge_kind_readonly, ForgeKind};
    scan_with(main, Utc::now(), |pr| {
        let timeout = Duration::from_secs(15);
        crate::forge_lookup::with_forge_lookup_deadline(timeout, || {
            let kind = resolve_forge_kind_readonly(main);
            if kind == ForgeKind::GitHub {
                let args = ["pr", "view", &pr.to_string(), "--json", "baseRefName"];
                let raw = github_stall_read(main, &args, timeout).ok()?;
                let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
                return Some(value["baseRefName"].as_str()?.to_owned());
            }
            forge_for_kind(main, kind)
                .change_metadata(pr, &mut crate::network_retry::NoopSink)
                .ok()
                .map(|meta| meta.base_ref)
        })
    })
}

fn scan_with(
    main: &Path,
    now: DateTime<Utc>,
    mut read_base: impl FnMut(u64) -> Option<String>,
) -> Vec<DoctorFinding> {
    let mut findings = Vec::new();
    let Ok(fd) = directory(main, false) else {
        return findings;
    };
    let dir = pinned(&fd);
    let mut records: Vec<_> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name();
            let stem = file.to_str()?.strip_prefix("PR-")?.strip_suffix(".json")?;
            let pr: u64 = stem.parse().ok()?;
            (pr != 0 && stem == pr.to_string()).then_some(())?;
            Some((pr, load(&entry.path())?))
        })
        .collect();
    records.sort_unstable_by_key(|(pr, row)| (row.last, *pr));
    let (mut misses, mut unchecked) = (0, 0);
    for (index, (pr, row)) in records.into_iter().enumerate() {
        let expired = now - row.last > TimeDelta::days(7);
        let qualifies =
            row.count >= 3 || (row.count >= 2 && row.last - row.first > TimeDelta::minutes(30));
        let skipped = index >= 100 || misses >= 2;
        if skipped {
            unchecked += 1;
        } else if expired
            || (qualifies && read_base(pr).is_some_and(|base| !base.trim().is_empty()))
        {
            let path = dir.join(format!("PR-{pr}.json"));
            // Preserve any failure recorded while the forge read was in flight.
            let locked = flock(&fd, FlockOperation::NonBlockingLockExclusive).is_ok();
            if locked && load(&path).as_ref() == Some(&row) {
                let _ = fs::remove_file(path);
            }
            let _ = flock(&fd, FlockOperation::Unlock);
            continue;
        } else if qualifies {
            misses += 1;
        }
        if qualifies && !expired {
            let suffix = ["", " (not checked again now)"][usize::from(skipped)];
            findings.push(finding(
                format!("PR-{pr}"),
                format!(
                    "{} failed base reads since {}: {}{suffix}",
                    row.count, row.first, row.error
                ),
            ));
        }
    }
    let summary = format!("{unchecked} records not checked again now");
    findings.extend((unchecked > 0).then(|| finding("coverage".into(), summary)));
    findings
}

fn finding(id: String, summary: String) -> DoctorFinding {
    DoctorFinding {
        category: CATEGORY.into(),
        id,
        summary,
        action: "Check the forge login and network, then land the PR again.".into(),
        safe_heal: false,
    }
}

#[cfg(test)]
#[test]
fn doctor_landing_read_failure_recovery_and_link_refusal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join(".aida").join(DIR);
    fs::create_dir_all(&dir).unwrap();
    let first = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let now = first + TimeDelta::hours(1);
    let no_read = |_| panic!("doctor read metadata below the threshold");
    for (id, minutes, count) in [(1, 30, 2), (2, 31, 2), (3, 1, 3)] {
        let last = first + TimeDelta::minutes(minutes);
        let row =
            serde_json::json!({"count": count, "first": first, "last": last, "error": "offline"});
        fs::write(dir.join(format!("PR-{id}.json")), row.to_string()).unwrap();
    }
    assert_link_refusals(root, now);
    let rows = scan_with(root, now, |_| None);
    assert_eq!([rows[0].id.as_str(), rows[1].id.as_str()], ["PR-3", "PR-2"]);
    assert_eq!(rows.len(), 2);
    assert!(scan_with(root, now, |_| Some("main".into())).is_empty());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    assert!(scan_with(root, now + TimeDelta::days(8), no_read).is_empty());
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
}

#[cfg(test)]
#[test]
fn doctor_landing_read_failure_scan_limits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let dir = root.join(".aida").join(DIR);
    fs::create_dir_all(&dir).unwrap();
    for id in (1..=103).rev() {
        let last = now - TimeDelta::seconds(104 - id as i64);
        let count = if id == 100 { 1 } else { 3 };
        let row =
            serde_json::json!({"count": count, "first": last, "last": last, "error": "offline"});
        fs::write(dir.join(format!("PR-{id}.json")), row.to_string()).unwrap();
    }
    fs::copy(dir.join("PR-1.json"), dir.join("PR-0001.json")).unwrap();
    for misses in [true, false] {
        let mut reads = Vec::new();
        let report = scan_with(root, now, |id| {
            reads.push(id);
            (!misses).then(|| "main".into())
        });
        let checked = if misses { 2 } else { 100 };
        let expected: Vec<_> = (1..=checked).filter(|&id| id != 100).collect();
        assert_eq!(reads, expected);
        let coverage = format!("{} records not checked again now", 103 - checked);
        assert_eq!(report.last().unwrap().summary, coverage);
        let last = report.iter().find(|row| row.id == "PR-103").unwrap();
        assert!(last.summary.contains("not checked again now"));
    }
}

#[cfg(test)]
fn assert_link_refusals(other: &Path, now: DateTime<Utc>) {
    use std::os::unix::fs::symlink;
    let runtime = other.join(".aida");
    let file = runtime.join(DIR).join("PR-3.json");
    let before = fs::read(&file).unwrap();
    for link_runtime in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        crate::test_git::commit_fixture(root);
        if link_runtime {
            symlink(&runtime, root.join(".aida")).unwrap();
        } else {
            fs::create_dir(root.join(".aida")).unwrap();
            symlink(runtime.join(DIR), root.join(".aida").join(DIR)).unwrap();
        }
        let mut forge = crate::forge::fake::RecordingForge::new();
        forge.metadata_error = Some("read failed".into());
        assert!(crate::gate::landing_merge::admit_base(root, &forge, 3).is_err());
        assert_eq!(fs::read(&file).unwrap(), before);
        assert!(scan_with(root, now, |_| Some("main".into())).is_empty());
        assert_eq!(fs::read(&file).unwrap(), before);
    }
}
