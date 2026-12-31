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
    let mut monitored = [de::FsStatus::new("project", Path::new("/p"), project)];
    let home = stats(2, 915, 63);
    let temp = stats(3, 100, 16);
    let groups = de::other_filesystems(&mut monitored, folders.clone(), |p| match p.to_str()? {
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
    assert!(de::other_filesystems(&mut monitored, folders, |_| Some(project)).is_empty());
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

fn project_report(root: &Path, floor: i64) -> DoctorReport {
    let mut r = DoctorReport::from_findings(vec![disk_headroom_finding(GIB, 60).unwrap()]);
    let mut status = de::status(root, 60, de::emergency_config(None));
    status.filesystems = vec![de::FsStatus::new(
        "project",
        Path::new("/p"),
        stats(1, 100, 1),
    )];
    r.disk_status = Some(status);
    let folders = vec![
        ("home", "/h".into()),
        ("codex", "/h/.codex".into()),
        ("temp", "/t".into()),
        ("claude", "/c".into()),
        ("aida-home", "/a".into()),
    ];
    let cfg = format!("[doctor.disk_headroom]\nother_min_free_gib = {floor}")
        .parse()
        .unwrap();
    add_other_disks(&mut r, Some(&cfg), folders, |path| {
        Some(if path.starts_with("/h") {
            stats(1, 100, 1)
        } else {
            stats(2, 100, 2)
        })
    });
    r
}

const PROJECT: &str = "    project      1.0 GiB free of 100.0 GiB (99% used)  /p";
const LOW: &str =
    "free disk space is 1.0 GiB, below the 60 GiB floor (`[doctor.disk_headroom] min_free_gib`)";

#[test]
fn bug_3148_all_folders() {
    let tmp = tempfile::tempdir().unwrap();
    let r = project_report(tmp.path(), 10);
    let status = r.disk_status.as_ref().unwrap();
    let text = de::render_status(status);
    assert_eq!(status.filesystems.len(), 2);
    let same = "home (/h), codex (/h/.codex)";
    assert!(text.contains(&format!("{PROJECT}  also: {same}\n")));
    assert_eq!(
        r.findings[0].summary,
        format!("{LOW} On the same disk: {same}")
    );
    assert!(text.contains("floor 10.0 GiB  also: claude (/c), aida-home (/a)"));
    assert!(r.findings[1]
        .summary
        .starts_with("temp (/t), claude (/c), aida-home (/a):"));
    let json = serde_json::to_value(status).unwrap();
    for row in json["filesystems"].as_array().unwrap() {
        assert_eq!(row["folders"].as_array().unwrap().len(), 3);
        assert_eq!(row["folders"][0]["name"], row["role"]);
        assert_eq!(row["folders"][0]["path"], row["path"]);
    }
    assert!(render_doctor_report_toon(&r).contains("project, home, codex"));
}

#[test]
fn bug_3148_off() {
    let tmp = tempfile::tempdir().unwrap();
    let r = project_report(tmp.path(), 0);
    let status = r.disk_status.unwrap();
    assert_eq!(status.filesystems.len(), 1);
    assert_eq!(status.filesystems[0].folders.len(), 1);
    assert_eq!(de::render_status(&status).lines().nth(2), Some(PROJECT));
    assert_eq!(r.findings[0].summary, LOW);
    assert_eq!(r.total, 1);
}

#[test]
fn bug_3148_stuck_mail() {
    use crate::test_git::submodule::{commit, git, repo};
    use std::fs;
    let tmp = repo();
    let root = tmp.path();
    fs::create_dir(root.join(".aida")).unwrap();
    fs::write(
        root.join(".aida/config.toml"),
        "[notify]\ncommand = 'cat > mail'\n[doctor.disk_headroom]\nmin_free_gib = 999999999\n",
    )
    .unwrap();
    git(root, &["add", ".aida/config.toml"]);
    let sha = commit(root, "notify fixture");
    git(root, &["update-ref", "refs/remotes/origin/main", &sha]);
    let cfg = crate::read_project_config_value(root);
    let mut r = disk_headroom_light_report_finish(
        root,
        cfg.as_ref(),
        true,
        || 0,
        || disk_headroom_light_report_with(root, |_| Some(0), None),
        Vec::new,
        Vec::new,
        || GIB,
        |_, _| (0, vec![]),
    );
    add_other_disks(&mut r, None, vec![("home", root.into())], de::fs_stats);
    let mail = fs::read_to_string(root.join("mail")).unwrap();
    assert!(mail.contains("freed 1.0 GiB") && mail.contains("STUCK:"));
    assert!(!mail.contains("On the same disk"));
    assert_eq!(
        r.findings[0].summary,
        format!("{mail} On the same disk: home ({})", root.display())
    );
}

#[test]
fn bug_3148_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let mut r = report(tmp.path(), 915, 63, "-1");
    let only = "home, codex: 63.0 GiB free, below the 100.0 GiB floor";
    let tail = "finding(s) in disk-headroom — failing because --fail-on-findings was requested";
    let reason = |r: &DoctorReport| r.disk_fail_reason().unwrap();
    assert_eq!(reason(&r), format!("{only} — 1 {tail}"));
    let mut growth = r.findings[0].clone();
    growth.id = "disk-headroom-growth".into();
    growth.summary = "growth".into();
    r.findings.push(growth);
    r.disk_stuck = Some("STUCK: short".into());
    assert_eq!(
        reason(&r),
        format!("STUCK: short; {only}; growth — 2 {tail}")
    );
    r.findings.remove(0);
    r.disk_alerts.clear();
    assert_eq!(reason(&r), format!("STUCK: short; growth — 1 {tail}"));
}

/// A folder may be called like the words that start the list of other folders.
#[test]
fn bug_3148_stuck_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let odd = "/b/build On the same disk: old";
    let top = [(odd.into(), 39 * GIB), ("/b/last".into(), GIB)];
    let stuck = de::stuck_summary(0, 60 * GIB, &top);
    assert!(stuck.ends_with("39.0 GiB /b/build On the same disk: old, 1.0 GiB /b/last"));
    let tail = "finding(s) in disk-headroom — failing because --fail-on-findings was requested";
    for (cache, id) in [(false, "disk-headroom"), (true, "disk-headroom-cache")] {
        for setting in [0, 10] {
            let free = |path: &Path| {
                Some(if (path == tmp.path()) == cache {
                    200 * GIB
                } else {
                    0
                })
            };
            let cache_fs = cache.then(|| odd.into());
            let mut r = disk_headroom_light_report_probing(tmp.path(), free, None, cache_fs);
            assert_eq!((r.total, r.findings[0].id.as_str()), (1, id));
            assert_eq!(r.findings[0].summary.contains(odd), cache);
            r.findings[0].summary.push_str(&format!(". {stuck}"));
            let mut status = de::status(tmp.path(), 60, de::emergency_config(None));
            let role = if cache { "build-cache" } else { "project" };
            status.filesystems = vec![de::FsStatus::new(role, Path::new("/b"), stats(1, 100, 0))];
            r.disk_status = Some(status);
            let cfg = format!("[doctor.disk_headroom]\nother_min_free_gib = {setting}");
            let cfg = cfg.parse().unwrap();
            let folders = vec![("home", "/h".into())];
            add_other_disks(&mut r, Some(&cfg), folders, |_| Some(stats(1, 100, 0)));
            let listed = r.findings[0]
                .summary
                .ends_with(" On the same disk: home (/h)");
            assert_eq!(listed, setting > 0);
            assert_eq!(r.disk_fail_reason(), Some(format!("{stuck} — 1 {tail}")));
        }
    }
}
