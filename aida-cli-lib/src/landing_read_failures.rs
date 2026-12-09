use crate::DoctorFinding;
use chrono::{DateTime, TimeDelta, Utc};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

// trace:TASK-4264 | ai:codex
pub(crate) const CATEGORY: &str = "landing-read-failure";
const DIR: &str = ".aida/landing-read-failures";

#[derive(serde::Deserialize, serde::Serialize)]
struct Failure {
    count: u32,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    error: String,
}

fn path(main: &Path, pr: u64) -> PathBuf {
    main.join(DIR).join(format!("PR-{pr}.json"))
}

fn load(path: &Path) -> Option<Failure> {
    let bytes = crate::gate::dispatch_io::read_bounded_regular_file(path, 4096, false).ok()?;
    let row: Failure = serde_json::from_slice(&bytes).ok()?;
    (row.count > 0 && row.first <= row.last && row.error.chars().count() <= 300).then_some(row)
}

pub(crate) fn record(root: &Path, pr: u64, error: impl std::fmt::Display) {
    record_at(&crate::main_worktree_root_from(root), pr, error, Utc::now());
}

fn record_at(main: &Path, pr: u64, error: impl std::fmt::Display, now: DateTime<Utc>) {
    let dir = main.join(DIR);
    if fs::create_dir_all(&dir).is_err() || !is_record_dir(&dir) {
        return;
    }
    let path = path(main, pr);
    let previous = load(&path);
    let row = Failure {
        count: previous
            .as_ref()
            .map_or(1, |row| row.count.saturating_add(1)),
        first: previous.map_or(now, |row| row.first.min(now)),
        last: now,
        error: error.to_string().chars().take(300).collect(),
    };
    if let Ok(bytes) = serde_json::to_vec(&row) {
        let _ = aida_core::write_atomic(&path, bytes);
    }
}

fn is_record_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir())
}

pub(crate) fn clear(root: &Path, pr: u64) {
    let main = crate::main_worktree_root_from(root);
    if is_record_dir(&main.join(DIR)) {
        let _ = fs::remove_file(path(&main, pr));
    }
}

pub(crate) fn scan(main: &Path) -> Vec<DoctorFinding> {
    use crate::forge::{forge_for_kind, github_stall_read, resolve_forge_kind_readonly, ForgeKind};
    scan_with(main, |pr| {
        let kind = resolve_forge_kind_readonly(main);
        let timeout = Duration::from_secs(15);
        if kind == ForgeKind::GitHub {
            let args = ["pr", "view", &pr.to_string(), "--json", "baseRefName"];
            let raw = github_stall_read(main, &args, timeout).ok()?;
            let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
            return Some(value["baseRefName"].as_str()?.to_owned());
        }
        crate::with_forge_lookup_timeout(timeout, || {
            forge_for_kind(main, kind)
                .change_metadata(pr, &mut crate::network_retry::NoopSink)
                .ok()
                .map(|meta| meta.base_ref)
        })
    })
}

fn scan_with(main: &Path, mut read_base: impl FnMut(u64) -> Option<String>) -> Vec<DoctorFinding> {
    let dir = main.join(DIR);
    if !is_record_dir(&dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    for entry in entries.take(100).flatten() {
        let Some(pr) = entry.file_name().to_str().and_then(|name| {
            name.strip_prefix("PR-")?
                .strip_suffix(".json")?
                .parse::<u64>()
                .ok()
        }) else {
            continue;
        };
        let path = path(main, pr);
        if pr == 0 || entry.path() != path {
            continue;
        }
        let Some(row) = load(&path) else { continue };
        if row.count < 3 && (row.count < 2 || row.last - row.first <= TimeDelta::minutes(30)) {
            continue;
        }
        if read_base(pr).is_some_and(|base| !base.trim().is_empty()) {
            let _ = fs::remove_file(path);
            continue;
        }
        findings.push(DoctorFinding {
            category: CATEGORY.into(),
            id: format!("PR-{pr}"),
            summary: format!(
                "{} consecutive landing base read failures since {}: {}",
                row.count, row.first, row.error
            ),
            action: "Check the forge login and network, then land the PR again.".into(),
            safe_heal: false,
        });
    }
    findings
}

#[cfg(test)]
#[test]
fn doctor_landing_read_failure_threshold_and_recovery() {
    use crate::forge::{fake::RecordingForge, ChangeState, Forge};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let first = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let no_read = |_| panic!("doctor read metadata below the threshold");
    assert!(scan_with(root, no_read).is_empty());
    for (minutes, count, report) in [(30, 2, false), (31, 2, true), (1, 3, true)] {
        for index in 0..count {
            let now = first + TimeDelta::minutes(if index == 0 { 0 } else { minutes });
            record_at(root, 7, "login failed", now);
        }
        if !report {
            assert!(scan_with(root, no_read).is_empty());
            clear(root, 7);
            continue;
        }
        let mut reads = Vec::new();
        let rows = scan_with(root, |pr| {
            reads.push(pr);
            None
        });
        assert_eq!(reads, [7]);
        assert_eq!(rows[0].id, "PR-7");
        assert_eq!(load(&path(root, 7)).unwrap().count, count);

        let mut forge = RecordingForge::new();
        if minutes == 1 {
            forge.metadata_state = ChangeState::Closed;
        }
        assert!(scan_with(root, |pr| {
            forge
                .change_metadata(pr, &mut crate::network_retry::NoopSink)
                .ok()
                .map(|meta| meta.base_ref)
        })
        .is_empty());
        assert!(!path(root, 7).exists());
    }
}
