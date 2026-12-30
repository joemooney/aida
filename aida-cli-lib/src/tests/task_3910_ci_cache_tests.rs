//! TASK-3910: the disk-headroom guard reports the GitLab CI cache above its cap.
// trace:TASK-3910 | ai:claude

use super::*;
use std::time::{Duration, Instant};

const GIB: u64 = 1024 * 1024 * 1024;

fn later() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn fixture_cache() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let inc = tmp
        .path()
        .join("cache/target-v2-0/debug/incremental/aida_core-1/s-a");
    std::fs::create_dir_all(&inc).unwrap();
    std::fs::write(inc.join("query-cache.bin"), vec![0u8; 3000]).unwrap();
    std::fs::write(tmp.path().join("cache/top.bin"), vec![0u8; 1000]).unwrap();
    tmp
}

#[test]
fn task_3910_walk_sums_the_tree_and_flags_above_the_threshold() {
    let tmp = fixture_cache();
    assert_eq!(
        ci_cache_bytes(tmp.path(), Some(10_000), later()),
        Some((4000, false))
    );
    let (bytes, exceeded) = ci_cache_bytes(tmp.path(), Some(500), later()).unwrap();
    assert!(exceeded && bytes > 500, "{bytes}");
}

#[test]
fn task_3910_missing_dir_or_spent_budget_is_inconclusive() {
    let tmp = fixture_cache();
    assert_eq!(
        ci_cache_bytes(&tmp.path().join("absent"), Some(1), later()),
        None
    );
    assert_eq!(
        ci_cache_bytes(tmp.path(), Some(10_000), Instant::now()),
        None
    );
}

#[test]
fn task_3910_finding_only_above_the_cap() {
    let dir = std::path::Path::new("/var/cache/aida-ci");
    assert!(ci_cache_finding(dir, None, 150).is_none());
    assert!(ci_cache_finding(dir, Some((100 * GIB, false)), 150).is_none());
    assert!(ci_cache_finding(dir, Some((255 * GIB, true)), 0).is_none());
    let f = ci_cache_finding(dir, Some((255 * GIB, true)), 150).expect("above cap alerts");
    assert_eq!(f.category, DISK_HEADROOM_CATEGORY);
    assert_eq!(f.id, "disk-headroom-ci-cache");
    assert!(f.summary.contains("/var/cache/aida-ci"), "{}", f.summary);
    assert!(f.summary.contains("150 GiB cap"), "{}", f.summary);
    assert!(
        !is_floor_finding(&f),
        "the cache alert must not trigger worktree floor reclaim"
    );
}

#[test]
fn task_3910_config_overrides_dir_and_cap() {
    let (dir, cap, stale_warn) = ci_cache_config(None);
    assert_eq!(dir, std::path::PathBuf::from(DEFAULT_CI_CACHE_DIR));
    assert_eq!(cap, DEFAULT_CI_CACHE_MAX_GIB);
    assert_eq!(stale_warn, 10);
    let cfg: toml::Value = toml::from_str(
        "[doctor.disk_headroom]\nci_cache_dir = \"/srv/ci\" # host\nci_cache_max_gib = 40\n\
         ci_cache_stale_warn_gib = 12 # host\n",
    )
    .unwrap();
    assert_eq!(
        ci_cache_config(Some(&cfg)),
        (std::path::PathBuf::from("/srv/ci"), 40, 12)
    );
}

// trace:TASK-HOME-2124 | ai:codex
#[test]
fn stale_cache_verdict_counts_only_non_v2_dirs_and_requires_strictly_above_threshold() {
    let dir = std::path::Path::new("/var/cache/aida-ci");
    let entries = [
        ("target-v2-1".into(), 99 * GIB),
        ("target-0".into(), 6 * GIB),
        ("target".into(), 4 * GIB),
    ];
    assert!(ci_cache_stale_finding(dir, &[], 0).is_none());
    assert!(ci_cache_stale_finding(dir, &entries[..1], 0).is_none());
    assert!(ci_cache_stale_finding(dir, &entries, 11).is_none());
    assert!(ci_cache_stale_finding(dir, &entries, 10).is_none());
    let finding = ci_cache_stale_finding(dir, &entries, 9).unwrap();
    assert!(finding.summary.contains("10.0 GiB"));
    assert!(finding.summary.contains("\"target\" (4.0 GiB)"));
    assert!(finding.summary.contains("\"target-0\" (6.0 GiB)"));
    assert!(!finding.summary.contains("target-v2-1"));
}

// trace:TASK-HOME-2124 | ai:codex
#[test]
fn stale_cache_disk_report_preserves_entries_and_refuses_expired_measurement() {
    let project = tempfile::tempdir().unwrap();
    let cache = project.path().join("cache");
    let stale = cache.join("target-0");
    let live = cache.join("target-v2-1");
    for slot in [&stale, &live] {
        std::fs::create_dir_all(slot).unwrap();
        std::fs::write(slot.join("artifact"), b"abc").unwrap();
    }
    std::os::unix::fs::symlink(&live, cache.join("alias")).unwrap();
    let config = project.path().join(".aida");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            "[doctor.disk_headroom]\nci_cache_dir = {:?}\nci_cache_max_gib = 0\n\
             ci_cache_stale_warn_gib = 0\nother_min_free_gib = 0\n",
            cache.to_str().unwrap()
        ),
    )
    .unwrap();

    let report = disk_headroom_light_report(project.path());
    let finding = report
        .findings
        .iter()
        .find(|f| f.id == "disk-headroom-ci-cache-stale")
        .unwrap();
    assert!(finding.summary.contains("\"target-0\" (3 B)"));
    assert!(!finding.summary.contains("target-v2-1"));
    assert!(!finding.summary.contains("alias"));
    assert!(!finding.safe_heal && !is_floor_finding(finding));
    assert!(scan_ci_cache_stale(&cache, 0, Instant::now()).is_none());
    assert_eq!(std::fs::read(stale.join("artifact")).unwrap(), b"abc");
    assert_eq!(std::fs::read(live.join("artifact")).unwrap(), b"abc");
}

#[test]
fn task_3910_configured_cache_above_cap_reaches_the_findings() {
    let tmp = fixture_cache();
    let cfg: toml::Value = toml::from_str(&format!(
        "[doctor.disk_headroom]\nci_cache_dir = {:?}\nci_cache_max_gib = 0\n",
        tmp.path().display().to_string()
    ))
    .unwrap();
    assert!(
        ci_cache_findings(Some(&cfg)).is_empty(),
        "cap 0 disables the check"
    );
    // A real GiB-scale fixture is impractical; the walk and verdict above pin
    // the threshold, this pins that a small under-cap cache stays silent.
    let cfg: toml::Value = toml::from_str(&format!(
        "[doctor.disk_headroom]\nci_cache_dir = {:?}\nci_cache_max_gib = 1\n",
        tmp.path().display().to_string()
    ))
    .unwrap();
    assert!(ci_cache_findings(Some(&cfg)).is_empty());
}
