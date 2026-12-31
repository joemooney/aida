// trace:TASK-3781 | ai:codex

use super::*;
use crate::disk_emergency::{self as de, FsStats};

/// The whole of the light path's work, pure over `project_root`: config read
/// + disk probe → report. Split out so a fixture can pin that it never needs
/// a loadable store.
// trace:BUG-1675 | ai:claude
// trace:STORY-1916 | ai:claude
pub(crate) fn disk_headroom_light_report(project_root: &std::path::Path) -> DoctorReport {
    let cfg = crate::read_project_config_value(project_root);
    let emergency = crate::disk_emergency::emergency_config(cfg.as_ref());
    let scheduled = std::env::var_os("AIDA_SCHEDULE_CHILD").is_some_and(|v| v == "1");
    // statvfs first: it resolves a bind-mounted `<main>/target` to its own
    // filesystem, which the mount-table lookup by path prefix may not.
    let free = |p: &std::path::Path| {
        crate::disk_emergency::fs_stats(p)
            .map(|s| s.avail)
            .or_else(|| disk_free_bytes(p))
    };
    let mut report = disk_headroom_light_report_finish(
        project_root,
        cfg.as_ref(),
        scheduled,
        DiskInputs {
            folders: de::other_folders(),
            ..Default::default()
        },
        || {
            crate::disk_emergency::run_emergency(project_root, &emergency)
                .map_or(0, |outcome| outcome.freed_bytes)
        },
        || disk_headroom_light_report_with(project_root, free, cargo_slot_dir()),
        || de::probe_paths(project_root, de::fs_stats),
        // trace:TASK-4331 | ai:claude
        || de::probe_paths(project_root, de::growth_fs_stats),
        // trace:STORY-2351 | ai:claude
        || floor_reclaim(project_root),
        |dev, _role| {
            let reclaimable = crate::disk_emergency::reclaimable_on(project_root, dev);
            // trace:STORY-1916.ac641c6e | ai:claude
            let top = if crate::disk_emergency::target_on_device(project_root, dev) {
                crate::disk_emergency::top_consumers(project_root, 5)
            } else {
                Vec::new()
            };
            (reclaimable, top)
        },
    );
    // Outside the injected halves: the walk is host state, measured once per run.
    // trace:TASK-3910 | ai:claude
    report.findings.extend(ci_cache_findings(cfg.as_ref()));
    report.total = report.findings.len();
    report
}

// trace:BUG-3148 | ai:codex
pub(super) fn add_other_disks(
    report: &mut DoctorReport,
    cfg: Option<&toml::Value>,
    folders: Vec<de::Folder>,
    stats: impl Fn(&std::path::Path) -> Option<FsStats>,
) {
    const GIB: u64 = 1 << 30;
    report.disk_stuck = crate::maintenance_schedule::disk_stuck_detail(&report.findings);
    let fixed = crate::kernel::config_lookup(cfg, "doctor", "disk_headroom")
        .and_then(|d| d.get("other_min_free_gib"))
        .and_then(|v| v.as_integer())
        .and_then(|v| u64::try_from(v).ok());

    let Some(status) = report.disk_status.as_mut() else {
        return;
    };
    let added = if fixed == Some(0) {
        Vec::new()
    } else {
        de::other_filesystems(&mut status.filesystems, folders, stats)
    };
    for row in status.filesystems.iter().filter(|r| r.folders.len() > 1) {
        let id = disk_headroom_finding_id(row.role);
        if let Some(f) = report.findings.iter_mut().find(|f| f.id == id) {
            let also = row.also();
            f.summary.push_str(&format!(" On the same disk: {also}"));
        }
    }
    for (fs, paths) in added {
        let floor = fixed.map_or_else(
            || (fs.total as u128 * 15 / 100).min(100 * GIB as u128) as u64,
            |gib| gib.saturating_mul(GIB),
        );
        let (role, path) = &paths[0];
        let mut row = de::FsStatus::new(role, path, fs);
        row.other_floor = Some(floor);
        row.folders = paths.clone();
        if fs.avail < floor {
            let names = paths
                .iter()
                .map(|(name, path)| format!("{name} ({})", path.display()))
                .collect::<Vec<_>>()
                .join(", ");
            let free = crate::worktree_reclaim::human_bytes(fs.avail);
            let limit = crate::worktree_reclaim::human_bytes(floor);
            let low = format!("{free} free, below the {limit} floor");
            report.disk_alerts.push(format!("{}: {low}", row.names()));
            report.findings.push(DoctorFinding {
                category: DISK_HEADROOM_CATEGORY.into(),
                id: format!("disk-headroom-{role}"),
                summary: format!(
                    "{names}: {low} (`[doctor.disk_headroom] other_min_free_gib`)"
                ),
                action: "This project's build caches are on another disk. Nothing is reclaimed automatically. aida deletes nothing here.".into(),
                safe_heal: false,
            });
        }
        status.filesystems.push(row);
    }
    report.total = report.findings.len();
}

/// Reclaim unheld, ended lane overlays first, then worktree caches with the existing
/// reclaim rails (no live lease, no open PR, one-hour minimum age, no agent
/// scratch). Returns estimated bytes freed.
///
/// It runs inside the `disk-headroom-guard` child, which the scheduler kills
/// at [`crate::maintenance_schedule::SCHEDULED_COMMAND_TIMEOUT`]. A killed
/// guard routes a timeout instead of the "freed X" evidence, so the survey
/// and every deletion run against [`FLOOR_RECLAIM_BUDGET`]: once it passes,
/// the remaining caches stay for the next guard run and the report still
/// says what was freed.
// trace:STORY-2351 | ai:claude
pub(super) fn floor_reclaim(project_root: &std::path::Path) -> u64 {
    let deadline = std::time::Instant::now() + FLOOR_RECLAIM_BUDGET;
    // trace:BUG-2681 | ai:codex
    let overlay_bytes = crate::worktree_lifecycle_gc::reclaim_lane_overlays(project_root, deadline);
    if std::time::Instant::now() >= deadline {
        return overlay_bytes;
    }
    let opts = crate::worktree_reclaim::ReclaimOptions {
        apply: true,
        min_age_mins: 60,
        target_pct: None,
        include_live: false,
        include_open_prs: false,
        json: false,
        scratch_age_days: crate::scratch_reclaim::DEFAULT_MIN_AGE_DAYS,
        no_scratch: true,
    };
    let Ok(survey) = crate::worktree_reclaim::survey_from_env(project_root, &opts) else {
        return overlay_bytes;
    };
    let plan = crate::worktree_reclaim::plan(&survey);
    let worktree_bytes =
        crate::worktree_reclaim::apply_until(&plan, deadline, |p| std::fs::remove_dir_all(p))
            .map(|done| {
                for (_, reason) in done.failed {
                    eprintln!("disk reclaim kept a candidate: {reason}");
                }
                done.freed_bytes
            })
            .unwrap_or(0);
    overlay_bytes.saturating_add(worktree_bytes)
}

/// A finding the guard's floor reclaim can act on (the project or build-cache
/// filesystem below the floor; the Cargo slot tmpfs is not reclaimable here).
// trace:STORY-2351 | ai:claude
pub(super) fn is_floor_finding(f: &DoctorFinding) -> bool {
    f.id == disk_headroom_finding_id("project") || f.id == disk_headroom_finding_id("build-cache")
}

// trace:BUG-3148 | ai:codex
pub(super) struct DiskInputs {
    pub folders: Vec<de::Folder>,
    pub stats: fn(&std::path::Path) -> Option<FsStats>,
    pub growth_stats: fn(&std::path::Path) -> Option<FsStats>,
    pub host: Option<String>,
    pub now: Option<chrono::DateTime<chrono::Utc>>,
}

impl Default for DiskInputs {
    fn default() -> Self {
        Self {
            folders: vec![],
            stats: de::fs_stats,
            growth_stats: de::growth_fs_stats,
            host: sysinfo::System::host_name(),
            now: None,
        }
    }
}

#[derive(Default)]
struct Reclaimed {
    total: u64,
    by_device: std::collections::HashMap<u64, u64>,
}

/// The light report around its expensive, injected halves: the emergency
/// run, the floor reclaim and the stuck scan (a reclaim dry run: `gh`, the
/// offline merge scan, a walk of every cache). All run only in the substrate
/// run (TASK-2264): a manual light check reports free space, the floor breach
/// and the status block, and stays cheap.
///
/// STORY-2351: on a floor breach the substrate run reclaims first and
/// re-probes, so a breach the reclaim fixes never routes to the advisor, and
/// one it does not fix routes saying what was already freed.
// trace:STORY-1916 | ai:claude
// trace:STORY-2351 | ai:claude
pub(super) fn disk_headroom_light_report_finish(
    project_root: &std::path::Path,
    cfg: Option<&toml::Value>,
    scheduled: bool,
    mut inputs: DiskInputs,
    emergency_run: impl FnOnce() -> u64,
    build_report: impl Fn() -> DoctorReport,
    probe_monitored: impl Fn() -> Vec<(&'static str, std::path::PathBuf, FsStats)>,
    probe_growth: impl FnOnce() -> Vec<(&'static str, std::path::PathBuf, FsStats)>,
    floor_reclaim: impl FnOnce() -> u64,
    stuck_scan: impl FnMut(u64, &str) -> (u64, Vec<(std::path::PathBuf, u64)>),
) -> DoctorReport {
    // trace:TASK-4375 | ai:claude
    let started_at = inputs.now.unwrap_or_else(chrono::Utc::now);
    let mut reclaimed = Reclaimed::default();
    if scheduled {
        measure_reclaim(&probe_monitored, emergency_run, &mut reclaimed);
    }
    let mut report = build_report();
    if scheduled && report.findings.iter().any(is_floor_finding) {
        let freed = measure_reclaim(&probe_monitored, floor_reclaim, &mut reclaimed);
        report = report_after_floor_reclaim(build_report(), freed);
        // The ledger keeps the reclaim even when it restored the floor and
        // the re-probed report has no finding to carry it.
        // trace:BUG-2684 | ai:claude
        let restored = !report.findings.iter().any(is_floor_finding);
        let row = crate::disk_emergency::LedgerRow::Run {
            ts: chrono::Utc::now(),
            freed_bytes: freed,
            deleted: 0,
            used_pct_before: None,
            used_pct_after: None,
            stopped: if restored {
                "floor-restored"
            } else {
                "floor-still-breached"
            }
            .into(),
        };
        if let Err(error) = crate::disk_emergency::append_ledger(project_root, &[row]) {
            eprintln!("warning: could not log the floor reclaim: {error:#}");
        }
    }
    // The guard only frees space. A lane launch refused below the floor left
    // its spec queued, and the next ordinary admission picks it up.
    // trace:BUG-2684 | ai:claude
    let min_free_gib = disk_headroom_min_free_gib(cfg);
    if scheduled {
        escalate_stuck_floor(project_root, &mut report.findings, min_free_gib, stuck_scan);
    }
    report.disk_status = Some(de::status(
        project_root,
        min_free_gib,
        de::emergency_config(cfg),
        inputs.stats,
    ));
    add_other_disks(
        &mut report,
        cfg,
        std::mem::take(&mut inputs.folders),
        inputs.stats,
    );
    report_disk_growth(
        project_root,
        cfg,
        scheduled,
        reclaimed,
        started_at,
        &mut report,
        probe_growth,
        inputs,
    );
    report
}

// trace:TASK-HOME-2123 | ai:codex
fn measure_reclaim<T>(
    probe: &impl Fn() -> Vec<(&'static str, std::path::PathBuf, FsStats)>,
    reclaim: impl FnOnce() -> T,
    reclaimed: &mut Reclaimed,
) -> T {
    let before = probe();
    let result = reclaim();
    for (_, _, fs) in probe() {
        if let Some((_, _, prior)) = before
            .iter()
            .find(|(_, _, prior)| prior.dev == fs.dev && prior.total == fs.total)
        {
            let freed = fs.avail.saturating_sub(prior.avail);
            reclaimed.total = reclaimed.total.saturating_add(freed);
            let bytes = reclaimed.by_device.entry(fs.dev).or_default();
            *bytes = bytes.saturating_add(freed);
        }
    }
    result
}

// trace:TASK-4331 | ai:codex
fn report_disk_growth(
    root: &std::path::Path,
    cfg: Option<&toml::Value>,
    scheduled: bool,
    reclaimed: Reclaimed,
    started_at: chrono::DateTime<chrono::Utc>,
    report: &mut DoctorReport,
    probe_growth: impl FnOnce() -> Vec<(&'static str, std::path::PathBuf, FsStats)>,
    inputs: DiskInputs,
) -> Option<()> {
    let host = inputs.host.filter(|host| !host.is_empty())?;
    let now = inputs.now.unwrap_or_else(chrono::Utc::now);
    let status = report.disk_status.as_mut()?;
    let sample = report.disk_free_bytes.filter(|_| scheduled).and_then(|_| {
        // One open handle per filesystem; `total` is already the growth capacity.
        let monitored = probe_growth();
        if !monitored.iter().any(|(role, _, _)| *role == "project") {
            return None;
        }
        let mut free_bytes = 0u64;
        let mut filesystems = Vec::with_capacity(monitored.len());
        let mut disks = Vec::new();
        for (_, _, fs) in monitored {
            let freed = reclaimed.by_device.get(&fs.dev).copied().unwrap_or(0);
            disks.push((fs.dev, fs.total, fs.avail, freed));
            free_bytes = free_bytes.saturating_add(fs.avail);
            filesystems.push((fs.dev, fs.total));
        }
        for row in status
            .filesystems
            .iter()
            .filter(|r| r.other_floor.is_some())
        {
            if let Some(fs) = row
                .folders
                .iter()
                .filter_map(|(_, path)| (inputs.growth_stats)(path))
                .find(|fs| fs.dev == row.dev)
            {
                if !disks.iter().any(|d| d.0 == fs.dev) {
                    disks.push((fs.dev, fs.total, fs.avail, 0));
                }
            }
        }
        filesystems.sort_unstable();
        Some(de::GrowthSample {
            at: now,
            host: host.clone(),
            free_bytes,
            reclaimed_bytes: reclaimed.total,
            disks,
            filesystems,
            started_at: Some(started_at),
        })
    });
    let sampled = sample.is_some();
    let history = match sample {
        Some(sample) => de::append_growth_sample(root, sample),
        None => de::read_growth_history(root),
    }
    .map_err(|error| eprintln!("{}", growth_history_warning(sampled, &format!("{error:#}"))))
    .ok()?;
    status.growth_gib_per_day = de::growth_rate(&history, &host, now);
    let threshold = crate::kernel::config_lookup(cfg, "doctor", "disk_headroom")
        .and_then(|d| d.get("growth_warn_gib_per_day"))
        .and_then(toml::Value::as_integer)
        .filter(|v| *v >= 0)
        .unwrap_or(30);
    let mut rates = Vec::new();
    for row in &mut status.filesystems {
        row.growth_gib_per_day = de::growth_rate_for(&history, &host, now, Some(row.dev));
        if let Some(rate) = row.growth_gib_per_day {
            rates.push((rate, row));
        }
    }
    if sampled && threshold > 0 {
        let detail = if rates.is_empty() {
            let rate = status
                .growth_gib_per_day
                .filter(|r| *r > threshold as f64)?;
            format!("{rate:.1} GiB/day")
        } else {
            rates.retain(|(rate, _)| *rate > threshold as f64);
            if rates.is_empty() {
                return None;
            }
            rates.sort_by(|a, b| b.0.total_cmp(&a.0));
            rates
                .into_iter()
                .map(|(rate, row)| {
                    format!(
                        "{rate:.1} GiB/day on the disk with {} ({})",
                        row.names(),
                        row.path
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        report.findings.push(DoctorFinding {
            category: DISK_HEADROOM_CATEGORY.into(),
            id: "disk-headroom-growth".into(),
            summary: format!(
                "24h disk growth is {detail}, above the {threshold} GiB/day threshold"
            ),
            action: "Inspect growing files and caches on the guarded filesystems".into(),
            safe_heal: false,
        });
        report.total = report.findings.len();
    }
    Some(())
}

/// A failed save loses this run's sample; a failed read only hides the rate.
// trace:TASK-4375 | ai:claude
pub(super) fn growth_history_warning(saving: bool, reason: &str) -> String {
    if saving {
        format!("warning: this run's disk guard growth sample was not saved: {reason}")
    } else {
        format!("warning: disk guard growth history unavailable: {reason}")
    }
}

/// The re-probed report after the guard's floor reclaim: a floor finding
/// still standing says how much the guard already freed, so the routed item
/// does not ask the advisor to repeat the reclaim. The freed count stays on
/// the report when the reclaim restored the floor too.
// trace:STORY-2351 | ai:claude
// trace:BUG-2684 | ai:claude
pub(super) fn report_after_floor_reclaim(mut report: DoctorReport, freed: u64) -> DoctorReport {
    report.floor_reclaim_freed_bytes = Some(freed);
    for f in report.findings.iter_mut().filter(|f| is_floor_finding(f)) {
        f.summary = format!(
            "{} (the guard already ran cache reclaim and freed {})",
            f.summary,
            crate::worktree_reclaim::human_bytes(freed)
        );
    }
    report
}

/// STORY-1916 AC3: for each filesystem below the floor, compare what a
/// reclaim dry run could free there (`stuck_scan`, keyed by device and
/// role) with the deficit. When it cannot restore the floor, say so in the
/// finding (the routed item carries it), with the top cache consumers, and
/// notify the operator, deduped. Substrate run only.
// trace:STORY-1916 | ai:claude
pub(super) fn escalate_stuck_floor(
    project_root: &std::path::Path,
    findings: &mut [DoctorFinding],
    min_free_gib: u64,
    mut stuck_scan: impl FnMut(u64, &str) -> (u64, Vec<(std::path::PathBuf, u64)>),
) {
    use crate::disk_emergency as de;
    let floor = min_free_gib.saturating_mul(1024 * 1024 * 1024);
    for (role, path, stats) in de::probe_paths(project_root, de::fs_stats) {
        if stats.avail >= floor {
            continue;
        }
        let id = disk_headroom_finding_id(role);
        let Some(finding) = findings.iter_mut().find(|f| f.id == id) else {
            continue;
        };
        let deficit = floor - stats.avail;
        let (reclaimable, top) = stuck_scan(stats.dev, role);
        if reclaimable >= deficit {
            continue;
        }
        let text = de::stuck_summary(reclaimable, deficit, &top);
        finding.summary = format!("{}. {text}", finding.summary);
        let mut state = de::load_guard_state(project_root);
        let now = chrono::Utc::now();
        if !de::should_escalate(&state, now, deficit) {
            continue;
        }
        let title = format!(
            "Disk floor cannot be restored automatically ({})",
            path.display()
        );
        if crate::notify::send_direct(project_root, "disk-stuck", &title, &finding.summary).is_ok()
        {
            state.last_stuck_at = Some(now);
            state.last_stuck_deficit = Some(deficit);
            let _ = de::save_guard_state(project_root, &state);
        }
    }
}

/// The finding id for a probed filesystem's floor breach.
// trace:STORY-1916 | ai:claude
pub(super) fn disk_headroom_finding_id(role: &str) -> &'static str {
    if role == "build-cache" {
        "disk-headroom-cache"
    } else {
        "disk-headroom"
    }
}

/// [`disk_headroom_light_report`] with the free-space probe injected, so a
/// test can pin both verdicts without depending on the host's real disk.
// trace:BUG-1675 | ai:claude
pub(super) fn disk_headroom_light_report_with(
    project_root: &std::path::Path,
    free_bytes: impl Fn(&std::path::Path) -> Option<u64>,
    // BUG-1702: injected, not discovered. Reading the real `$XDG_RUNTIME_DIR` here would put
    // host state back into tests whose whole point is a pinned verdict.
    // trace:BUG-1702 | ai:claude
    cargo_slot_dir: Option<std::path::PathBuf>,
) -> DoctorReport {
    // STORY-1916: the build cache may be its own filesystem (a bind mount of
    // `/mnt/build` on the dev host); the project-root probe never saw it.
    let cache_fs =
        crate::disk_emergency::probe_paths(project_root, crate::disk_emergency::fs_stats)
            .into_iter()
            .find(|(role, _, _)| *role == "build-cache")
            .map(|(_, path, _)| path);
    disk_headroom_light_report_probing(project_root, free_bytes, cargo_slot_dir, cache_fs)
}

/// [`disk_headroom_light_report_with`] with the separate build-cache
/// filesystem injected too.
// trace:STORY-1916 | ai:claude
pub(super) fn disk_headroom_light_report_probing(
    project_root: &std::path::Path,
    free_bytes: impl Fn(&std::path::Path) -> Option<u64>,
    cargo_slot_dir: Option<std::path::PathBuf>,
    cache_fs: Option<std::path::PathBuf>,
) -> DoctorReport {
    let cfg = crate::read_project_config_value(project_root);
    let min_free_gib = disk_headroom_min_free_gib(cfg.as_ref());
    let mut monitored_free = free_bytes(project_root);
    let mut findings = disk_headroom_findings(monitored_free, min_free_gib);
    // trace:STORY-1916 | ai:claude
    if let Some(cache_fs) = cache_fs {
        let cache_free = free_bytes(&cache_fs);
        monitored_free = monitored_free
            .zip(cache_free)
            .map(|(a, b)| a.saturating_add(b));
        findings.extend(
            disk_headroom_findings(cache_free, min_free_gib)
                .into_iter()
                .map(|mut f| {
                    f.id = disk_headroom_finding_id("build-cache").to_string();
                    f.summary = format!(
                        "build-cache filesystem ({}): {}",
                        cache_fs.display(),
                        f.summary
                    );
                    f
                }),
        );
    }
    // BUG-1702: the runtime tmpfs holding the Cargo slot locks is a separate, much smaller
    // filesystem than the project's, so the project-root floor above never sees it fill.
    // trace:BUG-1702 | ai:claude
    if let Some(slot_dir) = cargo_slot_dir {
        findings.extend(cargo_slot_permission_findings(&slot_dir, unsafe {
            libc::geteuid()
        }));
        findings.extend(cargo_slot_findings(
            free_bytes(&slot_dir),
            &cargo_slot_target_artifacts(&slot_dir),
            CARGO_SLOT_MIN_FREE_GIB,
        ));
    }
    let mut report = DoctorReport::from_findings(findings);
    report.disk_free_bytes = monitored_free;
    report
}

/// A Rust link step for this workspace needs comfortably more than a GiB of scratch; below this
/// the failure mode is "Disk full?" and a bus error, not a compile error.
// trace:BUG-1702 | ai:claude
pub(super) const CARGO_SLOT_MIN_FREE_GIB: u64 = 1;

/// STORY-1367 default: the free-space floor a project has not configured
/// explicitly. Matches the number measured against the incident this job
/// exists to catch (root hit 100% with 16K free; a check at this floor would
/// have surfaced it hours earlier).
// trace:STORY-1367 | ai:claude
pub(super) const DEFAULT_DISK_HEADROOM_MIN_FREE_GIB: u64 = 60;

/// The doctor category name the disk-headroom job is dispatched under.
// trace:BUG-1675 | ai:claude
pub(crate) const DISK_HEADROOM_CATEGORY: &str = "disk-headroom";

/// Read `[doctor.disk_headroom] min_free_gib`, falling back to the default
/// floor. A project on a smaller or larger disk than the measured incident
/// tunes this rather than the check code.
// trace:STORY-1367 | ai:claude
pub(crate) fn disk_headroom_min_free_gib(cfg: Option<&toml::Value>) -> u64 {
    cfg.and_then(|c| c.get("doctor"))
        .and_then(|d| d.get("disk_headroom"))
        .and_then(|d| d.get("min_free_gib"))
        .and_then(|v| v.as_integer())
        .filter(|v| *v > 0)
        .map(|v| v as u64)
        .unwrap_or(DEFAULT_DISK_HEADROOM_MIN_FREE_GIB)
}

/// Pure threshold judgment, separated from the disk probe so the floor logic
/// is testable without manufacturing a full filesystem (same shape as
/// `machine_readiness::decide_capacity`). `None` = healthy = no finding — a
/// job that reports every run trains people to ignore it.
// trace:STORY-1367 | ai:claude
pub(super) fn disk_headroom_finding(free_bytes: u64, min_free_gib: u64) -> Option<DoctorFinding> {
    let min_free_bytes = min_free_gib.saturating_mul(1024 * 1024 * 1024);
    if free_bytes >= min_free_bytes {
        return None;
    }
    let free_gib = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    Some(DoctorFinding {
        category: "disk-headroom".to_string(),
        id: "disk-headroom".to_string(),
        summary: format!(
            "free disk space is {free_gib:.1} GiB, below the {min_free_gib} GiB floor \
             (`[doctor.disk_headroom] min_free_gib`)"
        ),
        // The remediation must name a command that can actually reclaim THIS
        // space. `cargo clean` cannot: run inside a worktree it clears the
        // shared CARGO_TARGET_DIR, which points at the main checkout, so it
        // deletes the live fleet's cache and leaves every stale one in place.
        // trace:TASK-1562 | ai:claude
        action: "reclaim space — stale worktree build caches (`aida worktree reclaim`, dry run \
                 by default), finished worktrees (`aida session reap`), or raise \
                 `min_free_gib` deliberately if the floor no longer matches this host. \
                 `cargo clean` does not reclaim this space: inside a worktree it clears the \
                 shared CARGO_TARGET_DIR pointing at the main checkout, deleting the live \
                 cache rather than the stale ones"
            .to_string(),
        safe_heal: false,
    })
}

/// The Cargo slot coordination directory, `$XDG_RUNTIME_DIR/cargo-slots-<uid>`.
///
/// AIDA does not create this directory — it is a host convention, and seats are handed
/// `--add-dir <it>` so codex can `flock` the slot files. None when the runtime dir is unset or
/// the directory does not exist, so hosts without the convention stay silent.
// trace:BUG-1702 | ai:claude
pub(super) fn cargo_slot_dir() -> Option<std::path::PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let uid = unsafe { libc::geteuid() };
    let path = std::path::PathBuf::from(runtime).join(format!("cargo-slots-{uid}"));
    path.is_dir().then_some(path)
}

// Discovery for diagnostics deliberately differs from launch admission: an unsafe
// existing directory must remain visible and must never be widened by doctor.
// trace:STORY-2326 | ai:codex
pub(super) fn cargo_slot_permission_findings(
    path: &std::path::Path,
    uid: u32,
) -> Vec<DoctorFinding> {
    use std::os::unix::fs::MetadataExt;
    let problem = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() && m.uid() == uid && m.mode() & 0o7777 == 0o700 => return vec![],
        Ok(m) => format!("uid {}, mode {:04o}", m.uid(), m.mode() & 0o7777),
        Err(err) => format!("unreadable: {err}"),
    };
    vec![DoctorFinding {
        category: "disk-headroom".into(),
        id: "cargo-slot-permissions".into(),
        summary: format!("Cargo slot directory {} is not a uid-{uid}-owned mode-0700 directory ({problem}); launch resource admission refuses it", path.display()),
        action: "Ask the host operator to repair the cargo slot directory ownership and permissions".into(),
        safe_heal: false,
    }]
}

/// Entries in the slot directory that mean a Cargo TARGET directory was pointed at it.
///
/// The slot directory is for advisory lock files. A target directory there fills the runtime
/// tmpfs, which is small. Returns `(name, marker)` pairs. Pure over `dir`.
// trace:BUG-1702 | ai:claude
pub(super) fn cargo_slot_target_artifacts(dir: &std::path::Path) -> Vec<String> {
    const PROFILE_DIRS: [&str; 4] = ["debug", "release", "wasm32-unknown-unknown", "tmp"];
    const TARGET_MARKERS: [&str; 3] = [".rustc_info.json", "CACHEDIR.TAG", ".cargo-lock"];
    let mut found = Vec::new();
    for marker in TARGET_MARKERS {
        if dir.join(marker).exists() {
            found.push(marker.to_string());
        }
    }
    for profile in PROFILE_DIRS {
        let candidate = dir.join(profile);
        // An EMPTY `tmp/` is normal scratch; only a populated one is a target artifact.
        let populated = std::fs::read_dir(&candidate)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        if candidate.is_dir() && populated {
            found.push(format!("{profile}/"));
        }
    }
    found.sort();
    found.dedup();
    found
}

/// BUG-1702: the runtime tmpfs holding the Cargo slot locks is small (7.1 GiB on the dev host).
/// On 2026-09-27 it held a 6.8 GiB `debug/` target directory and a 280 MiB per-review target
/// directory, at 0 bytes free; an implementer's build died at link time with "Disk full?" and a
/// bus error, and it correctly refused to commit anything. A full `/run/user` also threatens the
/// systemd user session and dbus sockets, so this is not only a build failure mode.
///
/// Two findings, because they need different actions: the artifacts are the cause, the free space
/// is the symptom. Pure over its inputs so both verdicts are testable without a real tmpfs.
// trace:BUG-1702 | ai:claude
pub(super) fn cargo_slot_findings(
    free_bytes: Option<u64>,
    artifacts: &[String],
    min_free_gib: u64,
) -> Vec<DoctorFinding> {
    let mut findings = Vec::new();

    if !artifacts.is_empty() {
        findings.push(DoctorFinding {
            category: "disk-headroom".to_string(),
            id: "cargo-slot-target-dir".to_string(),
            summary: format!(
                "the Cargo slot directory holds build artifacts ({}) — a target directory was \
                 pointed at the runtime tmpfs, which is for lock files only",
                artifacts.join(", ")
            ),
            action: "never set CARGO_TARGET_DIR under $XDG_RUNTIME_DIR — `--add-dir <slot dir>` \
                     grants lock access, not a target location. Delete the artifacts and KEEP \
                     every `*.lock` file"
                .to_string(),
            safe_heal: false,
        });
    }

    if let Some(free) = free_bytes {
        let floor = min_free_gib.saturating_mul(1024 * 1024 * 1024);
        if free < floor {
            let free_mib = free as f64 / (1024.0 * 1024.0);
            findings.push(DoctorFinding {
                category: "disk-headroom".to_string(),
                id: "cargo-slot-free".to_string(),
                summary: format!(
                    "the Cargo slot filesystem has {free_mib:.0} MiB free, below the \
                     {min_free_gib} GiB a link step needs — builds will fail with \"Disk full?\" \
                     or a bus error rather than a compile error"
                ),
                action: "reclaim the runtime tmpfs (`du -sh $XDG_RUNTIME_DIR/*`), keeping the \
                         slot `*.lock` files; a seat that fails a build here is not failing on \
                         your code"
                    .to_string(),
                safe_heal: false,
            });
        }
    }

    findings
}

pub(super) fn scan_disk_headroom(
    project_root: &std::path::Path,
    min_free_gib: u64,
) -> Vec<DoctorFinding> {
    disk_headroom_findings(disk_free_bytes(project_root), min_free_gib)
}

/// Free bytes on the filesystem holding `project_root` (the longest mount
/// point that prefixes it), or `None` when no mount resolves.
// trace:STORY-1367 | ai:claude
pub(super) fn disk_free_bytes(project_root: &std::path::Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .iter()
        .filter(|d| project_root.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| d.available_space())
}

/// An unresolved filesystem is silent rather than a false positive.
// trace:BUG-1675 | ai:claude
pub(super) fn disk_headroom_findings(
    free_bytes: Option<u64>,
    min_free_gib: u64,
) -> Vec<DoctorFinding> {
    free_bytes
        .and_then(|free| disk_headroom_finding(free, min_free_gib))
        .into_iter()
        .collect()
}

/// The runner host's persistent GitLab CI cache (`/ci-cache` inside jobs):
/// the Cargo registry plus one incremental target dir per runner slot. It
/// reached 255 GiB unnoticed and took the host root to 90% (TASK-3910).
// trace:TASK-3910 | ai:claude
pub(super) const DEFAULT_CI_CACHE_DIR: &str = "/var/cache/aida-ci";

/// Two 60 GiB slot caps (`ci/prune-target-cache`) plus registry headroom.
// trace:TASK-3910 | ai:claude
pub(super) const DEFAULT_CI_CACHE_MAX_GIB: u64 = 150;

// trace:TASK-HOME-2124 | ai:codex
pub(super) const DEFAULT_CI_CACHE_STALE_WARN_GIB: u64 = 10;

/// Bound on the cache walk. The guard runs on a schedule with a timeout, and
/// a slow walk that cannot finish is inconclusive rather than an alert.
// trace:TASK-3910 | ai:claude
pub(super) const CI_CACHE_WALK_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// CI cache settings in `[doctor.disk_headroom]`. A zero `ci_cache_max_gib`
/// disables the total-size finding.
// trace:TASK-3910 | ai:claude
pub(super) fn ci_cache_config(cfg: Option<&toml::Value>) -> (std::path::PathBuf, u64, u64) {
    let section = cfg
        .and_then(|c| c.get("doctor"))
        .and_then(|d| d.get("disk_headroom"));
    let dir = section
        .and_then(|d| d.get("ci_cache_dir"))
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_CI_CACHE_DIR);
    let gib = |key, default| {
        section
            .and_then(|d| d.get(key))
            .and_then(|v| v.as_integer())
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(default)
    };
    (
        std::path::PathBuf::from(dir),
        gib("ci_cache_max_gib", DEFAULT_CI_CACHE_MAX_GIB),
        gib("ci_cache_stale_warn_gib", DEFAULT_CI_CACHE_STALE_WARN_GIB),
    )
}

/// Bytes under `dir`, skipping symlink entries. With a cap, an early lower
/// bound suffices to alert and unreadable entries are skipped. A full
/// measurement requires every read to succeed within the deadline.
// trace:TASK-3910 | ai:claude
// trace:TASK-HOME-2124 | ai:codex
pub(super) fn ci_cache_bytes(
    dir: &std::path::Path,
    stop_above: Option<u64>,
    deadline: std::time::Instant,
) -> Option<(u64, bool)> {
    let full_measurement = stop_above.is_none();
    if !(if full_measurement {
        dir.symlink_metadata().ok()?.is_dir()
    } else {
        dir.is_dir()
    }) {
        return None;
    }
    let exceeded = |total| stop_above.is_some_and(|cap| total > cap);
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        let Ok(entries) = std::fs::read_dir(&d) else {
            if full_measurement {
                return None;
            }
            continue;
        };
        for entry in entries {
            if std::time::Instant::now() >= deadline {
                return None;
            }
            match entry.and_then(|entry| entry.metadata().map(|md| (entry, md))) {
                Ok((entry, md)) if md.is_dir() => stack.push(entry.path()),
                Ok((_, md)) if md.is_file() => total = total.saturating_add(md.len()),
                Err(_) if full_measurement => return None,
                _ => {}
            }
            if exceeded(total) {
                return Some((total, true));
            }
        }
    }
    (std::time::Instant::now() < deadline).then_some((total, false))
}

/// Pure verdict: a finding when the CI cache is above its cap, silent below.
// trace:TASK-3910 | ai:claude
pub(super) fn ci_cache_finding(
    dir: &std::path::Path,
    measured: Option<(u64, bool)>,
    max_gib: u64,
) -> Option<DoctorFinding> {
    let (bytes, exceeded) = measured?;
    if !exceeded || max_gib == 0 {
        return None;
    }
    Some(DoctorFinding {
        category: DISK_HEADROOM_CATEGORY.to_string(),
        id: "disk-headroom-ci-cache".to_string(),
        summary: format!(
            "the CI cache {} holds at least {}, above its {max_gib} GiB cap \
             (`[doctor.disk_headroom] ci_cache_max_gib`)",
            dir.display(),
            crate::worktree_reclaim::human_bytes(bytes)
        ),
        action: "each CI job prunes its own slot (ci/prune-target-cache); check that jobs \
                 still run it, lower AIDA_CI_CACHE_SLOT_CAP_GIB, or remove `target-v2-*/*/\
                 incremental` while no CI job is running"
            .to_string(),
        safe_heal: false,
    })
}

fn is_live_ci_cache_slot(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"target-v2-")
}

// trace:TASK-HOME-2124 | ai:codex
pub(super) fn ci_cache_stale_finding(
    dir: &std::path::Path,
    entries: &[(std::ffi::OsString, u64)],
    warn_gib: u64,
) -> Option<DoctorFinding> {
    use crate::worktree_reclaim::human_bytes;

    let mut stale: Vec<_> = entries
        .iter()
        .filter(|(name, _)| !is_live_ci_cache_slot(name))
        .collect();
    let total = stale
        .iter()
        .fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
    if total <= warn_gib.saturating_mul(1024 * 1024 * 1024) {
        return None;
    }
    stale.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let sizes = stale
        .iter()
        .map(|(name, bytes)| format!("{name:?} ({})", human_bytes(*bytes)))
        .collect::<Vec<_>>()
        .join(", ");
    Some(DoctorFinding {
        category: DISK_HEADROOM_CATEGORY.to_string(),
        id: "disk-headroom-ci-cache-stale".to_string(),
        summary: format!(
            "non-v2 directories in the CI cache {} hold {}, above the {warn_gib} GiB warning threshold: {sizes}",
            dir.display(),
            human_bytes(total)
        ),
        action: "inspect the listed directories on the runner host".to_string(),
        safe_heal: false,
    })
}

// trace:TASK-HOME-2124 | ai:codex
pub(super) fn scan_ci_cache_stale(
    dir: &std::path::Path,
    warn_gib: u64,
    deadline: std::time::Instant,
) -> Option<DoctorFinding> {
    let mut measured = Vec::new();
    for entry in std::fs::read_dir(dir).ok()? {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        if !is_live_ci_cache_slot(&name) && entry.file_type().ok()?.is_dir() {
            let (bytes, _) = ci_cache_bytes(&entry.path(), None, deadline)?;
            measured.push((name, bytes));
        }
    }
    if std::time::Instant::now() >= deadline {
        return None;
    }
    ci_cache_stale_finding(dir, &measured, warn_gib)
}

/// Give the total-size and stale-directory findings their own walk budgets.
// trace:TASK-3910 | ai:claude
pub(super) fn ci_cache_findings(cfg: Option<&toml::Value>) -> Vec<DoctorFinding> {
    let (dir, max_gib, stale_warn_gib) = ci_cache_config(cfg);
    let mut findings = Vec::new();
    if max_gib > 0 {
        let cap = max_gib.saturating_mul(1024 * 1024 * 1024);
        let measured = ci_cache_bytes(
            &dir,
            Some(cap),
            std::time::Instant::now() + CI_CACHE_WALK_BUDGET,
        );
        findings.extend(ci_cache_finding(&dir, measured, max_gib));
    }
    findings.extend(scan_ci_cache_stale(
        &dir,
        stale_warn_gib,
        std::time::Instant::now() + CI_CACHE_WALK_BUDGET,
    ));
    findings
}
