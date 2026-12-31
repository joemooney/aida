//! Tests for BUG-1675: `aida doctor check disk-headroom` takes a light entry
//! path that never loads the AIDA store.
//
// trace:BUG-1675 | ai:claude

use super::*;

const GIB: u64 = 1024 * 1024 * 1024;

/// A project root whose `.aida-store` is a regular file, so any
/// `Storage::load()` of it fails. The light path must not care.
fn project_with_unloadable_store(min_free_gib: u64) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida").join("config.toml"),
        format!("[doctor.disk_headroom]\nmin_free_gib = {min_free_gib}\nother_min_free_gib = 0\n"),
    )
    .unwrap();
    std::fs::write(tmp.path().join(".aida-store"), b"not a store\n").unwrap();
    tmp
}

/// The fixture really is unloadable through the full path's loader.
#[test]
fn bug_1675_fixture_store_is_unloadable() {
    let tmp = project_with_unloadable_store(1);
    assert!(
        Storage::new(&tmp.path().join(".aida-store"))
            .load()
            .is_err(),
        "fixture must be a store the full doctor path cannot load"
    );
}

/// Healthy floor: no finding, and the store was never needed. The free-space
/// reading is injected so the verdict does not depend on the host's disk.
#[test]
fn bug_1675_light_path_reports_healthy_without_loading_store() {
    let tmp = project_with_unloadable_store(60);
    let report = disk_headroom_light_report_with(tmp.path(), |_| Some(100 * GIB), None);
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert_eq!(report.total, 0);
    assert!(report.healed.is_empty());
    assert!(report.runaway_seats.is_none());
}

/// Below the configured floor: exactly one disk-headroom finding, still
/// without the store, and the same finding the full path's scanner builds
/// from the same reading.
#[test]
fn bug_1675_light_path_reports_below_floor_without_loading_store() {
    let tmp = project_with_unloadable_store(60);
    let report = disk_headroom_light_report_with(tmp.path(), |_| Some(16 * 1024), None);
    assert_eq!(report.total, 1);
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].category, DISK_HEADROOM_CATEGORY);
    assert_eq!(report.findings[0].id, DISK_HEADROOM_CATEGORY);
    assert!(!report.findings[0].safe_heal);
    assert!(
        report.findings[0].summary.contains("60 GiB"),
        "{}",
        report.findings[0].summary
    );
    let full = disk_headroom_findings(Some(16 * 1024), 60);
    assert_eq!(full.len(), 1);
    assert_eq!(report.findings[0].category, full[0].category);
    assert_eq!(report.findings[0].id, full[0].id);
    assert_eq!(
        report.findings[0].summary, full[0].summary,
        "light path and full-path scanner must agree"
    );
}

/// The configured floor, not the default, decides: 50 GiB free clears a
/// 40 GiB floor but not the 60 GiB default.
#[test]
fn bug_1675_light_path_honors_configured_floor() {
    let tuned = project_with_unloadable_store(40);
    assert!(
        disk_headroom_light_report_with(tuned.path(), |_| Some(50 * GIB), None)
            .findings
            .is_empty()
    );
    let untuned = tempfile::tempdir().unwrap();
    std::fs::write(untuned.path().join(".aida-store"), b"not a store\n").unwrap();
    assert_eq!(
        disk_headroom_light_report_with(untuned.path(), |_| Some(50 * GIB), None)
            .findings
            .len(),
        1
    );
}

/// An unresolvable filesystem stays silent (no false disk trip), matching the
/// full path.
#[test]
fn bug_1675_light_path_unresolved_disk_is_silent() {
    let tmp = project_with_unloadable_store(60);
    let report = disk_headroom_light_report_with(tmp.path(), |_| None, None);
    assert!(report.findings.is_empty());
    assert_eq!(report.total, 0);
}

/// No config at all: the default floor applies (60 GiB), the report still
/// renders, and JSON keeps the full path's field names.
#[test]
fn bug_1675_light_path_without_config_uses_default_and_serializes() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(".aida-store"), b"not a store\n").unwrap();
    let report = disk_headroom_light_report_with(tmp.path(), |_| Some(59 * GIB), None);
    assert_eq!(report.findings.len(), 1, "default 60 GiB floor applies");
    let json = serde_json::to_value(&report).unwrap();
    assert!(json.get("total").is_some());
    assert!(json.get("findings").is_some());
    assert_eq!(
        json["total"].as_u64().unwrap() as usize,
        report.findings.len()
    );
}

/// The production entry wires the real probe: an impossible floor against the
/// real filesystem reports (proves path -> mount -> free-space wiring).
#[test]
fn bug_1675_light_report_wires_the_real_disk_probe() {
    let tmp = project_with_unloadable_store(u64::MAX / GIB);
    let report = disk_headroom_light_report(tmp.path());
    // BUG-1702 added host-dependent Cargo-slot findings to this same category, so assert the
    // project-root verdict by id rather than by a total count the host can change.
    // trace:BUG-1702 | ai:claude
    let headroom = report
        .findings
        .iter()
        .find(|f| f.id == "disk-headroom")
        .expect("the real disk probe must produce the project-root headroom finding");
    assert_eq!(headroom.category, DISK_HEADROOM_CATEGORY);
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.category == DISK_HEADROOM_CATEGORY),
        "every finding from this entry belongs to the category: {:?}",
        report.findings
    );
}

/// BUG-1702: the runtime tmpfs holding the Cargo slot locks filled to 0 bytes free because a
/// Cargo target directory was pointed at it. A seat's build then died at link time with
/// "Disk full?" and a bus error, which is not a compile failure and must not be read as one.
/// The artifacts and the free space are separate findings because they need separate actions.
// trace:BUG-1702 | ai:claude
#[test]
fn cargo_slot_findings_separate_the_cause_from_the_symptom() {
    const GIB: u64 = 1024 * 1024 * 1024;

    // Healthy: room to link, nothing but lock files.
    assert!(cargo_slot_findings(Some(6 * GIB), &[], 1).is_empty());

    // The observed state: 0 bytes free AND a target directory sitting in the slot dir.
    let artifacts = vec!["debug/".to_string(), ".rustc_info.json".to_string()];
    let findings = cargo_slot_findings(Some(0), &artifacts, 1);
    let ids: Vec<&str> = findings.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(ids, vec!["cargo-slot-target-dir", "cargo-slot-free"]);
    assert!(findings.iter().all(|f| f.category == "disk-headroom"));
    assert!(
        findings.iter().all(|f| !f.safe_heal),
        "deleting build state is never an automatic heal"
    );

    // The cause names the artifacts and warns off CARGO_TARGET_DIR; the symptom explains the
    // failure mode so an orchestrator does not retry it as if the code were wrong.
    assert!(findings[0].summary.contains("debug/"), "{:?}", findings[0]);
    assert!(findings[0].action.contains("CARGO_TARGET_DIR"));
    assert!(findings[0].action.contains(".lock"), "keep the lock files");
    assert!(
        findings[1].summary.contains("Disk full?"),
        "{:?}",
        findings[1]
    );
    assert!(findings[1].action.contains("not failing on"));

    // Artifacts present but plenty of room: still the cause, not yet the symptom.
    let findings = cargo_slot_findings(Some(6 * GIB), &artifacts, 1);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].id, "cargo-slot-target-dir");

    // Low space with a clean slot dir: the symptom alone (something else filled the tmpfs).
    let findings = cargo_slot_findings(Some(100 * 1024 * 1024), &[], 1);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].id, "cargo-slot-free");

    // An unresolved filesystem stays silent rather than risking a false positive, matching
    // the BUG-1675 contract above.
    assert!(cargo_slot_findings(None, &[], 1).is_empty());
}

/// BUG-1702: only a POPULATED profile directory or a real target marker counts. An empty `tmp/`
/// is ordinary scratch, and a slot directory holding just its lock files must stay silent.
// trace:BUG-1702 | ai:claude
#[test]
fn cargo_slot_target_artifacts_ignores_lock_files_and_empty_scratch() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();

    // The legitimate contents: advisory lock files only.
    for lock in ["slot-0.lock", "slot-1.lock", "queue.lock"] {
        std::fs::write(dir.join(lock), "").unwrap();
    }
    std::fs::create_dir_all(dir.join("tmp")).unwrap();
    assert!(
        cargo_slot_target_artifacts(dir).is_empty(),
        "lock files and an empty tmp/ are not build artifacts"
    );

    // A populated profile directory is.
    std::fs::create_dir_all(dir.join("debug")).unwrap();
    std::fs::write(dir.join("debug/aida"), "binary").unwrap();
    std::fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
    let found = cargo_slot_target_artifacts(dir);
    assert!(found.contains(&"debug/".to_string()), "{found:?}");
    assert!(found.contains(&".rustc_info.json".to_string()), "{found:?}");
}

/// A floor no real filesystem meets, so the tempdir is always below it.
const HUGE_FLOOR_GIB: u64 = 1_000_000_000;

/// TASK-2264 (folded into STORY-1916): a manual light check below the floor
/// reports the breach and the status block, and never runs the emergency
/// tier or the stuck scan (a reclaim dry run: `gh`, the offline merge scan,
/// a walk of every cache).
// trace:STORY-1916.Visibility | ai:claude
#[test]
fn story_1916_manual_light_check_makes_no_gh_call_and_no_cache_walk() {
    let tmp = project_with_unloadable_store(HUGE_FLOOR_GIB);
    let cfg = crate::read_project_config_value(tmp.path());
    let report = disk_headroom_light_report_finish(
        tmp.path(),
        cfg.as_ref(),
        false,
        DiskInputs::default(),
        || panic!("a manual check must not run the emergency tier"),
        || disk_headroom_light_report_with(tmp.path(), |_| Some(0), None),
        Vec::new,
        Vec::new,
        || panic!("a manual check must not reclaim"),
        |_, _| panic!("a manual check must not run the reclaim scan (gh, cache walk)"),
    );
    assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
    assert_eq!(report.findings[0].id, "disk-headroom");
    assert!(!report.findings[0].summary.contains("STUCK"));
    let status = report.disk_status.expect("status block");
    assert_eq!(status.floor_gib, HUGE_FLOOR_GIB);
}

/// The substrate run does run both, and a scan that cannot cover the
/// deficit marks the finding STUCK.
// trace:STORY-1916.ac641c6e | ai:claude
#[test]
fn story_1916_substrate_run_scans_and_marks_a_stuck_floor() {
    let tmp = project_with_unloadable_store(HUGE_FLOOR_GIB);
    let cfg = crate::read_project_config_value(tmp.path());
    let ran = std::cell::Cell::new(false);
    let scans = std::cell::Cell::new(0);
    let report = disk_headroom_light_report_finish(
        tmp.path(),
        cfg.as_ref(),
        true,
        DiskInputs::default(),
        || {
            ran.set(true);
            0
        },
        || disk_headroom_light_report_with(tmp.path(), |_| Some(0), None),
        Vec::new,
        Vec::new,
        || 0,
        |_, _| {
            scans.set(scans.get() + 1);
            (GIB, Vec::new())
        },
    );
    assert!(ran.get(), "the substrate run drives the emergency tier");
    assert_eq!(scans.get(), 1);
    assert!(
        report.findings[0].summary.contains("STUCK"),
        "{}",
        report.findings[0].summary
    );
}

/// AC3: the `--fail-on-findings` reason is one line that leads with the
/// STUCK sentence, so the route's last-stderr-line evidence carries it.
// trace:STORY-1916.ac641c6e | ai:claude
#[test]
fn story_1916_fail_reason_leads_with_the_stuck_sentence() {
    assert_eq!(disk_headroom_fail_reason(&[], None, ""), None);
    let mut finding = disk_headroom_finding(GIB, 60).unwrap();
    let plain = disk_headroom_fail_reason(std::slice::from_ref(&finding), None, "").unwrap();
    assert!(
        plain.starts_with("1 finding(s) in disk-headroom"),
        "{plain}"
    );
    finding.summary = format!(
        "{}. {}",
        finding.summary,
        crate::disk_emergency::stuck_summary(
            GIB,
            59 * GIB,
            &[(std::path::PathBuf::from("/t/worktrees/take-2845"), 39 * GIB)]
        )
    );
    let findings = [finding];
    let stuck = crate::maintenance_schedule::disk_stuck_detail(&findings);
    let reason = disk_headroom_fail_reason(&findings, stuck.as_deref(), "").unwrap();
    assert!(reason.starts_with("STUCK:"), "{reason}");
    assert!(
        reason.contains("39.0 GiB /t/worktrees/take-2845"),
        "{reason}"
    );
    assert!(
        reason.contains("failing because --fail-on-findings"),
        "{reason}"
    );
    assert_eq!(reason.lines().count(), 1, "one stderr line: {reason}");
}

// trace:TASK-4375 | ai:claude
#[test]
fn task_4375_fail_reason_carries_stuck_and_growth() {
    let finding = |id: &str, summary: &str| DoctorFinding {
        category: DISK_HEADROOM_CATEGORY.into(),
        id: id.into(),
        summary: summary.into(),
        action: String::new(),
        safe_heal: false,
    };
    let stuck = finding("disk-headroom", "Below floor. STUCK: 1.0 GiB short");
    let growth = finding("disk-headroom-growth", "24h disk growth is 40.0 GiB/day");
    let reason = |findings: &[DoctorFinding]| {
        let stuck = crate::maintenance_schedule::disk_stuck_detail(findings);
        disk_headroom_fail_reason(findings, stuck.as_deref(), "").unwrap()
    };
    let one = "— 1 finding(s) in disk-headroom";
    assert!(reason(&[stuck.clone()]).starts_with(&format!("STUCK: 1.0 GiB short {one}")));
    let only_growth = reason(&[growth.clone()]);
    assert!(only_growth.starts_with(&format!("24h disk growth is 40.0 GiB/day {one}")));
    let both = reason(&[growth, stuck]);
    assert!(
        both.starts_with("STUCK: 1.0 GiB short; 24h disk growth is 40.0 GiB/day — 2 finding(s)"),
        "{both}"
    );
}

/// AC4: the default agent (TOON) rendering carries the status block too.
// trace:STORY-1916.Visibility | ai:claude
#[test]
fn story_1916_toon_report_carries_the_disk_status() {
    let tmp = project_with_unloadable_store(60);
    let cfg = crate::read_project_config_value(tmp.path());
    let report = disk_headroom_light_report_finish(
        tmp.path(),
        cfg.as_ref(),
        false,
        DiskInputs::default(),
        || 0,
        || disk_headroom_light_report_with(tmp.path(), |_| Some(100 * GIB), None),
        Vec::new,
        Vec::new,
        || panic!("no floor breach, nothing to reclaim"),
        |_, _| (0, Vec::new()),
    );
    let toon = render_doctor_report_toon(&report);
    for want in [
        "disk_floor_gib",
        "disk_ceiling_pct",
        "disk_last_guard_run",
        "disk_24h_growth",
        "unknown (not enough history, or guard runs overlapped)",
        "disk_last_reclaim",
    ] {
        assert!(toon.contains(want), "missing {want}: {toon}");
    }
}

/// STORY-2351 AC4: a substrate run below the floor reclaims BEFORE it
/// routes. A breach the reclaim fixes leaves no finding (nothing routes);
/// one it does not fix routes saying what the guard already freed.
// trace:STORY-2351 | ai:claude
#[test]
fn story_2351_guard_reclaims_before_routing_a_floor_breach() {
    let tmp = project_with_unloadable_store(60);
    let cfg = crate::read_project_config_value(tmp.path());
    let free = std::cell::Cell::new(0u64);
    let reclaims = std::cell::Cell::new(0);
    let report = disk_headroom_light_report_finish(
        tmp.path(),
        cfg.as_ref(),
        true,
        DiskInputs::default(),
        || 0,
        || disk_headroom_light_report_with(tmp.path(), |_| Some(free.get()), None),
        Vec::new,
        Vec::new,
        || {
            reclaims.set(reclaims.get() + 1);
            free.set(100 * GIB);
            40 * GIB
        },
        // The stuck scan probes the host's real filesystems; it has no
        // finding left to annotate here.
        |_, _| (0, Vec::new()),
    );
    assert_eq!(reclaims.get(), 1);
    assert!(report.findings.is_empty(), "{:?}", report.findings);

    let still = disk_headroom_light_report_finish(
        tmp.path(),
        cfg.as_ref(),
        true,
        DiskInputs::default(),
        || 0,
        || disk_headroom_light_report_with(tmp.path(), |_| Some(GIB), None),
        Vec::new,
        Vec::new,
        || 3 * GIB,
        |_, _| (0, Vec::new()),
    );
    assert_eq!(still.findings.len(), 1, "{:?}", still.findings);
    assert!(
        still.findings[0]
            .summary
            .contains("the guard already ran cache reclaim and freed 3.0 GiB"),
        "{}",
        still.findings[0].summary
    );
}

// trace:BUG-2681 | ai:codex
#[test]
fn bug_2681_scheduled_floor_breach_reclaims_lane_overlay() {
    let tmp = project_with_unloadable_store(60);
    let root = tmp.path();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    let overlay = root.join("target/lane-overlay/ended");
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::write(overlay.join("cache"), "build output").unwrap();
    // trace:BUG-2934 | ai:claude
    let _view = crate::worktree_lifecycle_gc::test_proc::fixture_processes(None);
    // trace:BUG-2684 | ai:codex
    let report = disk_headroom_light_report_finish(
        root,
        crate::read_project_config_value(root).as_ref(),
        true,
        DiskInputs::default(),
        || 0,
        || {
            disk_headroom_light_report_probing(
                root,
                |_| Some(if overlay.exists() { GIB } else { 100 * GIB }),
                None,
                None,
            )
        },
        Vec::new,
        Vec::new,
        || floor_reclaim(root),
        |_, _| (0, Vec::new()),
    );
    assert!(!overlay.exists());
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    // A reclaim that restored the floor still reports and logs what it freed.
    // trace:BUG-2684 | ai:claude
    assert_eq!(report.floor_reclaim_freed_bytes, Some(12));
    let logged = crate::disk_emergency::last_reclaim(root).expect("floor reclaim logged");
    assert_eq!(logged.freed_bytes, 12);
    assert_eq!(logged.stopped, "floor-restored");
}

/// A manual (non-scheduled) check never reclaims, even below the floor.
// trace:STORY-2351 | ai:claude
#[test]
fn story_2351_manual_check_never_reclaims() {
    let tmp = project_with_unloadable_store(60);
    let cfg = crate::read_project_config_value(tmp.path());
    let report = disk_headroom_light_report_finish(
        tmp.path(),
        cfg.as_ref(),
        false,
        DiskInputs::default(),
        || 0,
        || disk_headroom_light_report_with(tmp.path(), |_| Some(GIB), None),
        Vec::new,
        Vec::new,
        || panic!("a manual check must not reclaim"),
        |_, _| panic!("a manual check must not scan"),
    );
    assert_eq!(report.findings.len(), 1);
}

// trace:TASK-HOME-2123 | ai:codex
#[test]
fn disk_growth_guard_warns_above_floor_and_honors_threshold() {
    use crate::disk_emergency as de;
    for (config, consumed, artifact) in [
        ("", 40, None),
        ("growth_warn_gib_per_day = 50", 40, None),
        ("growth_warn_gib_per_day = 0", 40, None),
        ("", 2, Some("third-device")),
        ("", 2, Some("sparse")),
    ] {
        let warns = config.is_empty() && consumed == 40;
        let tmp = project_with_unloadable_store(60);
        let root = tmp.path();
        let cache = root.join("target");
        std::fs::create_dir(&cache).unwrap();
        let artifact = artifact.map(|name| {
            let path = root.join(name);
            std::fs::File::create(&path)
                .unwrap()
                .set_len(40 * GIB)
                .unwrap();
            path
        });
        let cfg: toml::Value = format!("[doctor.disk_headroom]\n{config}").parse().unwrap();
        de::append_growth_sample(
            root,
            de::GrowthSample {
                disks: vec![],
                at: chrono::Utc::now() - chrono::Duration::days(1),
                host: sysinfo::System::host_name().unwrap(),
                free_bytes: 160 * GIB,
                reclaimed_bytes: 0,
                filesystems: vec![(1, 200 * GIB), (2, 200 * GIB)],
                started_at: None,
            },
        )
        .unwrap();
        let free = std::cell::Cell::new((60 - consumed) * GIB);
        let stats = |path: &std::path::Path| {
            let (dev, avail) = if path == cache {
                (2, free.get())
            } else if path.ends_with("third-device") {
                (3, if path.exists() { 0 } else { 40 * GIB })
            } else {
                (1, 100 * GIB)
            };
            Some(de::FsStats {
                dev,
                avail,
                total: 200 * GIB,
            })
        };
        let report = disk_headroom_light_report_finish(
            root,
            Some(&cfg),
            true,
            DiskInputs::default(),
            || {
                free.set(free.get() + if consumed == 40 { 15 * GIB } else { 0 });
                15 * GIB
            },
            || {
                disk_headroom_light_report_probing(
                    root,
                    |p| stats(p).map(|s| s.avail),
                    None,
                    Some(cache.clone()),
                )
            },
            || {
                de::probe_paths(root, stats)
                    .into_iter()
                    .map(|(role, path, fs)| (role, path.join("unavailable"), fs))
                    .collect()
            },
            || de::probe_paths(root, stats),
            || {
                if let Some(path) = &artifact {
                    std::fs::remove_file(path).unwrap();
                }
                free.set(60 * GIB);
                40 * GIB
            },
            |_, _| panic!("the re-probe restored the floor"),
        );
        assert_eq!(report.total, usize::from(warns));
        if warns {
            assert_eq!(report.findings[0].id, "disk-headroom-growth");
            assert!(disk_headroom_fail_reason(&report.findings, None, "")
                .unwrap()
                .starts_with("24h disk growth"));
        }
        assert_eq!(
            de::render_growth(report.disk_status.unwrap().growth_gib_per_day),
            format!("{consumed}.0 GiB/day")
        );
        let history = de::read_growth_history(root).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].free_bytes, 160 * GIB);
        assert_eq!(history[1].reclaimed_bytes, consumed * GIB);
    }
}

// trace:TASK-4375 | ai:claude
#[test]
fn task_4375_a_lost_growth_sample_changes_only_the_warning() {
    use crate::disk_emergency as de;
    use fs2::FileExt;
    let run = |locked: bool| {
        let tmp = project_with_unloadable_store(60);
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        let lock = std::fs::File::create(root.join(".aida/disk-guard-growth.lock")).unwrap();
        if locked {
            lock.lock_exclusive().unwrap();
        }
        let (dev, avail, total) = (1, GIB, GIB);
        let fs = de::FsStats { dev, avail, total };
        let report = disk_headroom_light_report_finish(
            root,
            None,
            true,
            DiskInputs::default(),
            || 0,
            || disk_headroom_light_report_with(root, |_| Some(GIB), None),
            Vec::new,
            || vec![("project", root.join("x"), fs)],
            || 3 * GIB,
            |_, _| (0, Vec::new()),
        );
        let saved = crate::disk_emergency::read_growth_history(root).map(|h| h.len());
        let kept = (report.total, report.floor_reclaim_freed_bytes);
        (saved.unwrap(), format!("{:?} {kept:?}", report.findings))
    };
    let (free, held) = (run(false), run(true));
    assert_eq!((free.0, held.0, free.1), (1, 0, held.1));
    let words = [true, false].map(|saving| growth_history_warning(saving, "busy"));
    assert_eq!(
        words,
        [
            "warning: this run's disk guard growth sample was not saved: busy",
            "warning: disk guard growth history unavailable: busy",
        ]
    );
}

#[test]
fn task_4331_disk_growth_guard_ignores_disappeared_build_cache() {
    use crate::disk_emergency as de;
    let tmp = project_with_unloadable_store(60);
    let root = tmp.path();
    de::append_growth_sample(
        root,
        de::GrowthSample {
            disks: vec![],
            at: chrono::Utc::now() - chrono::Duration::days(1),
            host: sysinfo::System::host_name().unwrap(),
            free_bytes: 160 * GIB,
            reclaimed_bytes: 0,
            filesystems: vec![(1, 200 * GIB), (2, 200 * GIB)],
            started_at: None,
        },
    )
    .unwrap();
    let report = disk_headroom_light_report_finish(
        root,
        None,
        true,
        DiskInputs::default(),
        || 0,
        || disk_headroom_light_report_with(root, |_| Some(90 * GIB), None),
        Vec::new,
        || {
            vec![(
                "project",
                root.join("unavailable"),
                de::FsStats {
                    dev: 1,
                    avail: 100 * GIB,
                    total: 200 * GIB,
                },
            )]
        },
        || panic!("project is above the floor"),
        |_, _| panic!("project is above the floor"),
    );
    assert_eq!(
        (report.total, report.disk_status.unwrap().growth_gib_per_day),
        (0, None)
    );
    let history = de::read_growth_history(root).unwrap();
    assert_eq!(history[1].free_bytes, 100 * GIB);
    assert_eq!(history[1].filesystems, [(1, 200 * GIB)]);
}
