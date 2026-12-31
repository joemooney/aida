// trace:BUG-3148 | ai:codex
use super::*;
use crate::disk_emergency as de;
use std::cell::Cell;
use std::path::Path;

const GIB: u64 = 1 << 30;

fn stats(dev: u64, total: u64, free: u64) -> de::FsStats {
    de::FsStats {
        dev,
        total: total * GIB,
        avail: free * GIB,
    }
}

#[test]
fn bug_3148_groups_devices() {
    let folders = vec![
        ("home", "/h".into()),
        ("aida-home", "/h/.aida".into()),
        ("claude", "/c".into()),
        ("codex", "/x".into()),
        ("antigravity", "/missing".into()),
        ("temp", "/t".into()),
    ];
    let project = stats(1, 1000, 500);
    let monitored = [de::FsStatus::new("project", Path::new("/p"), project)];
    let home = stats(2, 915, 63);
    let temp = stats(3, 100, 16);
    let groups = de::other_filesystems(&monitored, folders.clone(), |p| match p.to_str()? {
        "/c" => Some(project),
        "/missing" => None,
        "/t" => Some(temp),
        _ => Some(home),
    });
    let shared = vec![folders[0].clone(), folders[1].clone(), folders[3].clone()];
    assert_eq!(
        groups,
        vec![(home, shared), (temp, vec![folders[5].clone()])]
    );
    assert!(de::other_filesystems(&monitored, folders, |_| Some(project)).is_empty());
}

fn report(root: &Path, total: u64, free: u64, setting: &str) -> DoctorReport {
    let cfg = format!("[doctor.disk_headroom]\nother_min_free_gib = {setting}")
        .parse()
        .unwrap();
    let mut report = disk_headroom_light_report_probing(root, |_| Some(200 * GIB), None, None);
    report.disk_status = Some(de::status(root, 60, de::emergency_config(None)));
    let folders = vec![("home", "/h".into()), ("codex", "/x".into())];
    add_other_disks(&mut report, Some(&cfg), folders, |_| {
        Some(stats(u64::MAX, total, free))
    });
    report
}

#[test]
fn bug_3148_floors() {
    let tmp = tempfile::tempdir().unwrap();
    for (total, low, high) in [(1000, 99, 101), (915, 63, 101), (100, 14, 16)] {
        for (free, finding) in [(low, 1), (high, 0)] {
            assert_eq!(report(tmp.path(), total, free, "-1").total, finding);
        }
    }
    for (setting, free, finding) in [("20", 19, 1), ("20", 20, 0), ("0", 0, 0), ("1.5", 14, 1)] {
        assert_eq!(report(tmp.path(), 100, free, setting).total, finding);
    }
}

#[test]
fn bug_3148_report_and_reclaim() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let added = report(root, 915, 63, "-1");
    assert_eq!(added.disk_free_bytes, Some(200 * GIB));
    assert_eq!(added.total, 1);
    let f = &added.findings[0];
    assert_eq!(f.id, "disk-headroom-home");
    assert_eq!(f.category, "disk-headroom");
    assert!(!f.safe_heal && !is_floor_finding(f));
    for part in [
        "home (/h)",
        "codex (/x)",
        "63.0 GiB",
        "100.0 GiB",
        "other_min_free_gib",
    ] {
        assert!(f.summary.contains(part));
    }
    assert!(f.action.contains("build caches are on another disk"));
    assert!(f.action.contains("aida deletes nothing here"));
    let text = de::render_status(added.disk_status.as_ref().unwrap());
    assert!(
        text.contains("home         63.0 GiB free of 915.0 GiB (93% used)  /h  floor 100.0 GiB")
    );
    assert!(render_doctor_report_toon(&added).contains("home,/h,"));
    for (cache_free, reclaims) in [(200, 0), (1, 1)] {
        let emergency = Cell::new(0);
        let reclaim = Cell::new(0);
        let free = |p: &Path| Some(if p == root { 200 } else { cache_free } * GIB);
        let run = disk_headroom_light_report_finish(
            root,
            None,
            true,
            || {
                emergency.set(emergency.get() + 1);
                0
            },
            || {
                let mut r =
                    disk_headroom_light_report_probing(root, free, None, Some(root.join("target")));
                r.findings.push(f.clone());
                r
            },
            Vec::new,
            Vec::new,
            || {
                reclaim.set(reclaim.get() + 1);
                0
            },
            |_, _| (0, vec![]),
        );
        assert_eq!(emergency.get(), 1);
        assert_eq!(reclaim.get(), reclaims);
        assert_eq!(run.floor_reclaim_freed_bytes.is_some(), reclaims == 1);
    }
}
