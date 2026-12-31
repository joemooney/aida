//! STORY-1916 — the disk guard's emergency tier, stuck escalation and status.
//!
//! Every fixture is a tempdir; the usage probe, the clock and the delete are
//! injected, so nothing here reads or writes the real build filesystem.
// trace:STORY-1916 | ai:claude

use super::*;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const HOUR: Duration = Duration::from_secs(3600);

/// Set the mtime of `path` and everything under it to `at`.
fn age_tree(path: &Path, at: SystemTime) {
    let md = std::fs::symlink_metadata(path).unwrap();
    if md.is_dir() {
        for entry in std::fs::read_dir(path).unwrap().flatten() {
            age_tree(&entry.path(), at);
        }
    }
    std::fs::File::open(path).unwrap().set_modified(at).unwrap();
}

/// A main checkout with `target/{agent,worktrees}` in a tempdir. Returns
/// (main, cache_root).
fn layout(root: &Path) -> (PathBuf, PathBuf) {
    let main = root.join("main");
    std::fs::create_dir_all(main.join("target/agent")).unwrap();
    std::fs::write(main.join("target/agent/aida"), b"live").unwrap();
    std::fs::create_dir_all(main.join("target/worktrees")).unwrap();
    let cache_root = main.join("target/worktrees").canonicalize().unwrap();
    (main.canonicalize().unwrap(), cache_root)
}

/// A cache `<cache_root>/<name>` with a `debug/` profile holding `fill`
/// bytes, all written `ago` before now.
fn cache(cache_root: &Path, name: &str, fill: usize, ago: Duration) -> PathBuf {
    let dir = cache_root.join(name);
    std::fs::create_dir_all(dir.join("debug/deps")).unwrap();
    std::fs::write(dir.join("debug/deps/lib.rlib"), vec![0u8; fill]).unwrap();
    std::fs::write(dir.join("debug/.cargo-lock"), b"").unwrap();
    age_tree(&dir, SystemTime::now() - ago);
    dir
}

fn cfg() -> EmergencyConfig {
    EmergencyConfig {
        used_pct: 95,
        margin_pct: 5,
        idle_hours: 2,
        scratch_jobs_root: None,
        scratch_tmp_root: None,
    }
}

fn allow(main: &Path, cache_root: &Path) -> Allowlist {
    Allowlist::for_main(main, cache_root.to_path_buf(), None, &[])
}

fn candidate(path: &Path, reason: Reason, idle: Duration) -> Candidate {
    Candidate {
        path: path.to_path_buf(),
        bytes: 100,
        idle,
        reason,
        holder: (reason == Reason::IdleLiveLease).then(|| Holder {
            worktree: PathBuf::from("/wt/x"),
            scope: "STORY-1".into(),
            pid: Some(1),
        }),
    }
}

/// A used% probe that drops by `step` after each delete the test records.
struct Usage {
    pct: Cell<u8>,
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_config_defaults_overrides_and_disable() {
    assert_eq!(
        emergency_config(None),
        EmergencyConfig {
            used_pct: 95,
            margin_pct: 5,
            idle_hours: 2,
            scratch_jobs_root: None,
            scratch_tmp_root: None,
        }
    );
    let tuned: toml::Value = "[doctor.disk_headroom]\nemergency_used_pct = 90\nemergency_margin_pct = 10\nemergency_idle_hours = 6\n"
        .parse()
        .unwrap();
    let c = emergency_config(Some(&tuned));
    assert_eq!((c.used_pct, c.margin_pct, c.idle_hours), (90, 10, 6));
    assert_eq!(c.stop_below(), 80);
    let off: toml::Value = "[doctor.disk_headroom]\nemergency_used_pct = 0\n"
        .parse()
        .unwrap();
    assert!(!emergency_config(Some(&off)).enabled());
    let bogus: toml::Value =
        "[doctor.disk_headroom]\nemergency_used_pct = 400\nemergency_idle_hours = 0\n"
            .parse()
            .unwrap();
    let c = emergency_config(Some(&bogus));
    assert_eq!(
        (c.used_pct, c.idle_hours),
        (95, 2),
        "out of range falls back"
    );
}

// ---------------------------------------------------------------------------
// Allowlist
// ---------------------------------------------------------------------------

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_allowlist_accepts_only_direct_cache_children() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let ok = cache(&root, "take-1", 10, 3 * HOUR);
    let a = allow(&main, &root);
    a.check(&ok).expect("a direct child cache is deletable");

    // The live dev build, the main target, the main checkout, a nested dir.
    for bad in [
        main.join("target/agent"),
        main.join("target"),
        main.clone(),
        ok.join("debug"),
        tmp.path().join("elsewhere"),
    ] {
        let err = a.check(&bad).expect_err("must refuse");
        assert!(err.to_string().contains("refusing to delete"), "{err}");
    }
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_allowlist_refuses_a_symlinked_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let outside = tmp.path().join("precious");
    std::fs::create_dir_all(&outside).unwrap();
    let link = root.join("take-2");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let err = allow(&main, &root)
        .check(&link)
        .expect_err("symlink refused");
    assert!(err.to_string().contains("symlink"), "{err}");
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_allowlist_refuses_overlap_with_sources_and_live_binary() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let c = cache(&root, "odd", 10, 3 * HOUR);
    // A worktree source living inside the cache dir.
    let src = c.join("src-checkout");
    std::fs::create_dir_all(&src).unwrap();
    let wts = vec![WorktreeEntry {
        path: src.clone(),
        branch: Some("b".into()),
    }];
    let a = Allowlist::for_main(&main, root.clone(), None, &wts);
    assert!(
        a.check(&c).is_err(),
        "a cache containing a worktree source is refused"
    );

    // The live binary directory inside the cache dir (home placed there).
    let c2 = cache(&root, "home", 10, 3 * HOUR);
    std::fs::create_dir_all(c2.join(".local/share/aida/live")).unwrap();
    let a = Allowlist::for_main(&main, root.clone(), Some(&c2), &[]);
    let err = a.check(&c2).expect_err("live binary overlap refused");
    assert!(err.to_string().contains("protected path"), "{err}");
}

// trace:STORY-3962 | ai:codex
#[test]
fn story_3962_installed_links_protect_old_builds() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let bin = tmp.path().join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["aida-server", "aida-porcelain"] {
        let old = cache(&root, name, 10, 9 * HOUR);
        let target = old.join("debug").join(name);
        std::fs::write(&target, b"installed").unwrap();
        age_tree(&old, SystemTime::now() - 9 * HOUR);
        std::os::unix::fs::symlink(target, bin.join(name)).unwrap();
        let allow = Allowlist::for_main(&main, root.clone(), Some(tmp.path()), &[]);
        apply(
            &allow,
            &[candidate(&old, Reason::WorktreeGone, 9 * HOUR)],
            &cfg(),
            SystemTime::now(),
            || Some(97),
            |p| Ok(std::fs::remove_dir_all(p)?),
            |_| {},
            |_| {},
        );
        assert!(old.exists(), "deleted the build for {name}");
    }
}

// ---------------------------------------------------------------------------
// Idle test and planning
// ---------------------------------------------------------------------------

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_a_fresh_file_deep_in_the_tree_blocks_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let (_main, root) = layout(tmp.path());
    let c = cache(&root, "take-3", 10, 5 * HOUR);
    // Cargo writes deep; the root's own mtime stays old.
    let deep = c.join("debug/deps/new.o");
    std::fs::write(&deep, b"x").unwrap();
    std::fs::File::open(c.join("debug/deps"))
        .unwrap()
        .set_modified(SystemTime::now() - 5 * HOUR)
        .unwrap();
    std::fs::File::open(&c)
        .unwrap()
        .set_modified(SystemTime::now() - 5 * HOUR)
        .unwrap();
    let survey = EmergencySurvey {
        caches: vec![CacheEntry {
            walk: walk_cache(&c),
            path: c.clone(),
        }],
        worktrees: Vec::new(),
        holders: Vec::new(),
        finished_branches: Default::default(),
        finished_prs: Default::default(),
        now: SystemTime::now(),
        idle: 2 * HOUR,
    };
    let (candidates, held) = plan(&survey);
    assert!(
        candidates.is_empty(),
        "a cache written just now is never a candidate"
    );
    assert_eq!(held.len(), 1);
    assert!(held[0].1.contains("idle window"), "{:?}", held[0]);
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_future_mtime_is_fresh() {
    let walk = CacheWalk {
        bytes: 1,
        newest: Some(SystemTime::now() + HOUR),
    };
    assert_eq!(idle_for(&walk, SystemTime::now()), None);
    assert_eq!(idle_for(&CacheWalk::default(), SystemTime::now()), None);
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_plan_orders_by_tier_then_oldest_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let (_main, root) = layout(tmp.path());
    let gone = cache(&root, "gone", 10, 3 * HOUR);
    let merged = cache(&root, "merged-wt", 10, 4 * HOUR);
    let idle_old = cache(&root, "idle-old", 10, 9 * HOUR);
    let idle_new = cache(&root, "idle-new", 10, 3 * HOUR);
    let live = cache(&root, "live-wt", 10, 20 * HOUR);
    let wt = |n: &str, b: &str| WorktreeEntry {
        path: tmp.path().join("wts").join(n),
        branch: Some(b.into()),
    };
    let survey = EmergencySurvey {
        caches: [&gone, &merged, &idle_old, &idle_new, &live]
            .iter()
            .map(|p| CacheEntry {
                walk: walk_cache(p),
                path: p.to_path_buf(),
            })
            .collect(),
        worktrees: vec![
            wt("merged-wt", "done"),
            wt("idle-old", "a"),
            wt("idle-new", "b"),
            wt("live-wt", "c"),
        ],
        holders: vec![Holder {
            worktree: tmp.path().join("wts/live-wt"),
            scope: "STORY-9".into(),
            pid: Some(42),
        }],
        finished_branches: [("done".to_string(), Reason::Merged)].into_iter().collect(),
        finished_prs: Default::default(),
        now: SystemTime::now(),
        idle: 2 * HOUR,
    };
    let (candidates, _) = plan(&survey);
    let order: Vec<(String, Reason)> = candidates
        .iter()
        .map(|c| {
            (
                c.path.file_name().unwrap().to_string_lossy().into(),
                c.reason,
            )
        })
        .collect();
    assert_eq!(
        order,
        vec![
            ("merged-wt".into(), Reason::Merged),
            ("gone".into(), Reason::WorktreeGone),
            ("idle-old".into(), Reason::Idle),
            ("idle-new".into(), Reason::Idle),
            ("live-wt".into(), Reason::IdleLiveLease),
        ],
        "tier 0 first (oldest idle first within it), the live-held cache last"
    );
    assert_eq!(candidates[4].holder.as_ref().unwrap().scope, "STORY-9");
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_plan_maps_detached_take_worktree_to_its_closed_pr() {
    let tmp = tempfile::tempdir().unwrap();
    let (_main, root) = layout(tmp.path());
    let c = cache(&root, "take-2830", 10, 3 * HOUR);
    let survey = EmergencySurvey {
        caches: vec![CacheEntry {
            walk: walk_cache(&c),
            path: c,
        }],
        worktrees: vec![WorktreeEntry {
            path: tmp.path().join("take-2830"),
            branch: None,
        }],
        holders: Vec::new(),
        finished_branches: Default::default(),
        finished_prs: [(2830, Reason::Closed)].into_iter().collect(),
        now: SystemTime::now(),
        idle: 2 * HOUR,
    };
    let (candidates, _) = plan(&survey);
    assert_eq!(candidates[0].reason, Reason::Closed);
}

// ---------------------------------------------------------------------------
// Apply: stop condition, tier 2, busy, refusal
// ---------------------------------------------------------------------------

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_apply_stops_once_below_ceiling_minus_margin() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let a = cache(&root, "a", 10, 9 * HOUR);
    let b = cache(&root, "b", 10, 8 * HOUR);
    let c = cache(&root, "c", 10, 7 * HOUR);
    let plan = vec![
        candidate(&a, Reason::WorktreeGone, 9 * HOUR),
        candidate(&b, Reason::Idle, 8 * HOUR),
        candidate(&c, Reason::Idle, 7 * HOUR),
    ];
    // 97% -> 93% after the first delete -> 89% after the second.
    let usage = Usage { pct: Cell::new(97) };
    let outcome = apply(
        &allow(&main, &root),
        &plan,
        &cfg(),
        SystemTime::now(),
        || Some(usage.pct.get()),
        |p| {
            std::fs::remove_dir_all(p)?;
            usage.pct.set(usage.pct.get() - 4);
            Ok(())
        },
        |_| {},
        |_| {},
    );
    assert!(!a.exists() && !b.exists(), "deleted until below 90%");
    assert!(c.exists(), "left warm once usage fell below the margin");
    assert_eq!(outcome.stopped, Stop::BelowMargin);
    assert_eq!(outcome.deleted.len(), 2);
    assert_eq!(outcome.used_pct_before, Some(97));
    assert_eq!(outcome.used_pct_after, Some(89));
    assert!(matches!(
        outcome.rows.first(),
        Some(LedgerRow::Delete {
            reason: Reason::WorktreeGone,
            used_pct_before: Some(97),
            ..
        })
    ));
    assert!(matches!(
        outcome.rows.last(),
        Some(LedgerRow::Run { deleted: 2, .. })
    ));
    assert!(
        main.join("target/agent/aida").is_file(),
        "live build untouched"
    );
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_tier2_runs_only_while_still_at_or_above_the_ceiling() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let held = cache(&root, "held", 10, 9 * HOUR);
    let plan = vec![candidate(&held, Reason::IdleLiveLease, 9 * HOUR)];
    let mailed = RefCell::new(Vec::new());

    // 93%: above the margin, below the ceiling — tier 2 must not run.
    let outcome = apply(
        &allow(&main, &root),
        &plan,
        &cfg(),
        SystemTime::now(),
        || Some(93),
        |p| std::fs::remove_dir_all(p),
        |c| mailed.borrow_mut().push(c.path.clone()),
        |_| {},
    );
    assert!(held.exists());
    assert_eq!(outcome.stopped, Stop::Tier2BelowCeiling);
    assert!(mailed.borrow().is_empty());

    // 96%: still over the ceiling after tiers 0-1 — tier 2 runs and mails.
    let outcome = apply(
        &allow(&main, &root),
        &plan,
        &cfg(),
        SystemTime::now(),
        || Some(96),
        |p| std::fs::remove_dir_all(p),
        |c| mailed.borrow_mut().push(c.path.clone()),
        |_| {},
    );
    assert!(!held.exists());
    assert_eq!(outcome.deleted.len(), 1);
    assert_eq!(mailed.borrow().as_slice(), &[held.clone()]);
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_held_cargo_lock_skips_the_cache_as_busy() {
    use fs2::FileExt;
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let c = cache(&root, "building", 10, 9 * HOUR);
    // A cargo build holds the lock (its own open file description).
    let lock = std::fs::File::open(c.join("debug/.cargo-lock")).unwrap();
    lock.lock_exclusive().unwrap();
    let outcome = apply(
        &allow(&main, &root),
        &[candidate(&c, Reason::Idle, 9 * HOUR)],
        &cfg(),
        SystemTime::now(),
        || Some(99),
        |p| std::fs::remove_dir_all(p),
        |_| {},
        |_| {},
    );
    assert!(
        c.exists(),
        "a cache whose cargo lock is held is never deleted"
    );
    assert!(
        matches!(&outcome.rows[0], LedgerRow::Skip { why, .. } if why.contains("busy") && why.contains(".cargo-lock")),
        "{:?}",
        outcome.rows
    );
    FileExt::unlock(&lock).unwrap();
    assert_eq!(
        busy_reason(&c, SystemTime::now(), 2 * HOUR),
        None,
        "released lock, idle tree"
    );
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_a_write_since_planning_skips_the_cache_as_busy() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let c = cache(&root, "restarted", 10, 9 * HOUR);
    // A build started between planning and the delete.
    std::fs::write(c.join("debug/deps/fresh.o"), b"x").unwrap();
    let why = busy_reason(&c, SystemTime::now(), 2 * HOUR).expect("busy");
    assert!(why.contains("60 s"), "{why}");
    let outcome = apply(
        &allow(&main, &root),
        &[candidate(&c, Reason::Idle, 9 * HOUR)],
        &cfg(),
        SystemTime::now(),
        || Some(99),
        |p| std::fs::remove_dir_all(p),
        |_| {},
        |_| {},
    );
    assert!(c.exists());
    assert!(outcome.deleted.is_empty());
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_a_refusal_stops_the_run_and_keeps_earlier_ledger_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let valid = cache(&root, "valid", 10, 9 * HOUR);
    let agent = main.join("target/agent");
    let after = cache(&root, "after", 10, 9 * HOUR);
    let removed = RefCell::new(Vec::new());
    let outcome = apply(
        &allow(&main, &root),
        &[
            candidate(&valid, Reason::WorktreeGone, 9 * HOUR),
            // A forged entry reaching the live dev build.
            candidate(&agent, Reason::WorktreeGone, 9 * HOUR),
            candidate(&after, Reason::Idle, 9 * HOUR),
        ],
        &cfg(),
        SystemTime::now(),
        || Some(99),
        |p| {
            removed.borrow_mut().push(p.to_path_buf());
            std::fs::remove_dir_all(p)
        },
        |_| {},
        |_| {},
    );
    assert_eq!(
        removed.borrow().as_slice(),
        &[valid.clone()],
        "nothing after the refusal"
    );
    assert!(agent.join("aida").is_file() && after.exists());
    assert_eq!(outcome.stopped, Stop::Refused);
    assert!(outcome
        .refusal
        .as_deref()
        .is_some_and(|r| r.contains("refusing to delete")));
    // The delete before the refusal is still ledgered, then the refusal,
    // then the run summary.
    assert!(
        matches!(&outcome.rows[0], LedgerRow::Delete { path, .. } if path.ends_with("valid")),
        "{:?}",
        outcome.rows
    );
    assert!(
        matches!(&outcome.rows[1], LedgerRow::Fail { error, .. } if error.contains("refusing"))
    );
    assert!(
        matches!(&outcome.rows[2], LedgerRow::Run { stopped, deleted: 1, .. } if stopped == "refused")
    );
    let (title, body) = emergency_notice(&outcome, &cfg()).expect("a refusal is news");
    assert!(title.contains("refused"), "{title}");
    assert!(body.contains("Stopped by the allowlist"), "{body}");
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_apply_stops_when_the_probe_is_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let c = cache(&root, "a", 10, 9 * HOUR);
    let outcome = apply(
        &allow(&main, &root),
        &[candidate(&c, Reason::Idle, 9 * HOUR)],
        &cfg(),
        SystemTime::now(),
        || None,
        |p| std::fs::remove_dir_all(p),
        |_| {},
        |_| {},
    );
    assert!(c.exists());
    assert_eq!(outcome.stopped, Stop::ProbeLost);
}

// ---------------------------------------------------------------------------
// Notice, ledger, status
// ---------------------------------------------------------------------------

fn outcome_with(deleted: Vec<Candidate>, after: Option<u8>) -> RunOutcome {
    RunOutcome {
        rows: Vec::new(),
        freed_bytes: deleted.iter().map(|c| c.bytes).sum(),
        deleted,
        stopped: Stop::BelowMargin,
        used_pct_before: Some(97),
        used_pct_after: after,
        refusal: None,
    }
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_notice_only_when_something_happened_or_recovery_failed() {
    assert!(emergency_notice(&outcome_with(Vec::new(), Some(80)), &cfg()).is_none());
    let c = candidate(Path::new("/c/take-1"), Reason::Merged, HOUR);
    let (title, body) = emergency_notice(&outcome_with(vec![c], Some(85)), &cfg()).unwrap();
    assert!(title.contains("auto-reclaimed"), "{title}");
    assert!(
        body.contains("/c/take-1") && body.contains("merged"),
        "{body}"
    );
    let (title, body) = emergency_notice(&outcome_with(Vec::new(), Some(96)), &cfg()).unwrap();
    assert!(title.contains("still at 96%"), "{title}");
    assert!(body.contains("aida worktree reclaim"), "{body}");
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_ledger_round_trips_and_reports_the_last_run() {
    let tmp = tempfile::tempdir().unwrap();
    let ts = Utc::now();
    let rows = vec![
        LedgerRow::Delete {
            ts,
            path: "/c/a".into(),
            bytes: 5,
            reason: Reason::Idle,
            idle_secs: 7200,
            used_pct_before: Some(96),
        },
        LedgerRow::Run {
            ts,
            freed_bytes: 5,
            deleted: 1,
            used_pct_before: Some(96),
            used_pct_after: Some(88),
            stopped: "below-margin".into(),
        },
    ];
    append_ledger(tmp.path(), &rows).unwrap();
    let text = std::fs::read_to_string(ledger_path(tmp.path())).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(text.contains(r#""kind":"delete""#) && text.contains(r#""reason":"idle""#));
    let last = last_reclaim(tmp.path()).unwrap();
    assert_eq!(
        (last.freed_bytes, last.deleted, last.used_pct_after),
        (5, 1, Some(88))
    );
    assert!(last_reclaim(&tmp.path().join("none")).is_none());
}

// trace:STORY-1916.ac641c6e | ai:claude
#[test]
fn story_1916_stuck_escalation_dedupes_by_time_and_growth() {
    let now = Utc::now();
    assert!(should_escalate(&GuardState::default(), now, GIB));
    let state = GuardState {
        last_stuck_at: Some(now - chrono::Duration::hours(1)),
        last_stuck_deficit: Some(20 * GIB),
        ..GuardState::default()
    };
    assert!(
        !should_escalate(&state, now, 25 * GIB),
        "within 6h and grew < 10 GiB"
    );
    assert!(
        should_escalate(&state, now, 30 * GIB),
        "deficit grew 10 GiB"
    );
    assert!(should_escalate(
        &state,
        now + chrono::Duration::hours(6),
        20 * GIB
    ));

    let tmp = tempfile::tempdir().unwrap();
    save_guard_state(tmp.path(), &state).unwrap();
    assert_eq!(load_guard_state(tmp.path()), state);
}

// trace:STORY-1916.ac641c6e | ai:claude
#[test]
fn story_1916_stuck_summary_names_the_shortfall_and_top_consumers() {
    let text = stuck_summary(
        3 * GIB,
        40 * GIB,
        &[(PathBuf::from("/t/worktrees/take-2845"), 39 * GIB)],
    );
    assert!(text.starts_with("STUCK"), "{text}");
    assert!(text.contains("3.0 GiB of the 40.0 GiB"), "{text}");
    assert!(text.contains("39.0 GiB /t/worktrees/take-2845"), "{text}");
}

// trace:STORY-1916.ac641c6e | ai:claude
#[test]
fn story_1916_top_consumers_counts_each_worktree_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    cache(&root, "big", 5000, HOUR);
    cache(&root, "small", 10, HOUR);
    let top = top_consumers(&main, 2);
    assert_eq!(top.len(), 2);
    assert!(top[0].0.ends_with("big"), "{top:?}");
    assert!(
        top.iter().all(|(p, _)| !p.ends_with("worktrees")),
        "{top:?}"
    );
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_finished_rows_open_wins_and_merged_beats_closed() {
    let rows: Vec<serde_json::Value> = serde_json::from_str(
        r#"[
          {"number": 1, "headRefName": "reopened", "state": "CLOSED"},
          {"number": 2, "headRefName": "reopened", "state": "OPEN"},
          {"number": 3, "headRefName": "landed", "state": "CLOSED"},
          {"number": 4, "headRefName": "landed", "state": "MERGED"},
          {"number": 5, "headRefName": "dropped", "state": "CLOSED"}
        ]"#,
    )
    .unwrap();
    let (branches, numbers) = finished_from_rows(&rows);
    assert!(
        !branches.contains_key("reopened"),
        "an open PR keeps the branch live"
    );
    assert_eq!(branches.get("landed"), Some(&Reason::Merged));
    assert_eq!(branches.get("dropped"), Some(&Reason::Closed));
    assert_eq!(numbers.get(&1), Some(&Reason::Closed));
    assert!(!numbers.contains_key(&2));
}

// trace:STORY-1916.Visibility | ai:claude
#[test]
fn story_1916_probe_paths_adds_the_cache_fs_only_when_distinct() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, _) = layout(tmp.path());
    let same = |_: &Path| {
        Some(FsStats {
            total: 100,
            avail: 50,
            dev: 1,
        })
    };
    assert_eq!(probe_paths(&main, same).len(), 1, "one filesystem, one row");
    let target = main.join("target");
    let split = |p: &Path| {
        Some(FsStats {
            total: 100,
            avail: 4,
            dev: if p == target { 2 } else { 1 },
        })
    };
    let rows = probe_paths(&main, split);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].0, "build-cache");
    assert_eq!(rows[1].2.used_pct(), 96);
}

// trace:STORY-1916.Visibility | ai:claude
#[test]
fn story_1916_status_block_shows_floor_ceiling_last_run_and_reclaim() {
    let at = "2026-10-23T17:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let s = DiskStatus {
        filesystems: vec![FsStatus::new(
            "build-cache",
            Path::new("/mnt/build/aida-target"),
            FsStats {
                dev: 1,
                avail: 60 * GIB,
                total: 469 * GIB,
            },
        )],
        floor_gib: 60,
        emergency: cfg(),
        last_guard_run: Some(at),
        last_guard_result: Some("ok".into()),
        growth_gib_per_day: Some(40.0),
        last_reclaim: Some(LastReclaim {
            at,
            freed_bytes: 77 * GIB,
            deleted: 6,
            used_pct_after: Some(71),
            stopped: "below-margin".into(),
        }),
    };
    let text = render_status(&s);
    for want in [
        "build-cache",
        "60.0 GiB free of 469.0 GiB (87% used)",
        "floor        60 GiB",
        "ceiling      95% used",
        "down to 90%",
        "last run     2026-10-23 17:00 UTC (ok)",
        "freed 77.0 GiB across 6 cache(s), 71% after",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    let json = serde_json::to_value(&s).unwrap();
    assert_eq!(json["emergency"]["used_pct"], 95);
    assert_eq!(json["last_reclaim"]["deleted"], 6);

    let off = DiskStatus {
        emergency: EmergencyConfig {
            used_pct: 0,
            ..cfg()
        },
        last_guard_run: None,
        last_reclaim: None,
        ..s
    };
    let text = render_status(&off);
    assert!(
        text.contains("ceiling      off")
            && text.contains("never recorded")
            && text.contains("last reclaim none")
    );
}

// trace:STORY-1916.Visibility | ai:claude
#[test]
fn story_1916_fs_stats_reads_a_real_tempdir() {
    let tmp = tempfile::tempdir().unwrap();
    let s = fs_stats(tmp.path()).expect("statvfs on a tempdir");
    assert!(s.total > 0 && s.avail <= s.total);
    assert!(s.used_pct() <= 100);
}

// trace:STORY-1916.ac40b516 | ai:claude
#[test]
fn story_1916_emergency_notice_dedupes_a_repeating_nothing_deleted_run() {
    let now = Utc::now();
    let stuck = outcome_with(Vec::new(), Some(97));
    assert!(should_notify_emergency(&GuardState::default(), now, &stuck));
    let recent = GuardState {
        last_emergency_stuck_at: Some(now - chrono::Duration::minutes(30)),
        ..GuardState::default()
    };
    assert!(
        !should_notify_emergency(&recent, now, &stuck),
        "the next 30m tick stays quiet"
    );
    assert!(should_notify_emergency(
        &recent,
        now + chrono::Duration::hours(6),
        &stuck
    ));
    let deleted = outcome_with(
        vec![candidate(Path::new("/c/take-1"), Reason::Idle, HOUR)],
        Some(97),
    );
    assert!(
        should_notify_emergency(&recent, now, &deleted),
        "a delete is always news"
    );
}

/// TASK-1-483: a cross-target build holds `<cache>/<triple>/<profile>/
/// .cargo-lock`; the busy probe must find it one level deeper, not only the
/// mtime re-walk.
// trace:TASK-2272 | ai:claude (TASK-1-483)
#[test]
fn task_1_483_cross_target_cargo_lock_is_probed_too() {
    use fs2::FileExt;
    let tmp = tempfile::tempdir().unwrap();
    let (_main, root) = layout(tmp.path());
    let c = cache(&root, "cross", 10, 9 * HOUR);
    let triple = c.join("x86_64-unknown-linux-musl/release");
    std::fs::create_dir_all(&triple).unwrap();
    std::fs::write(triple.join(".cargo-lock"), b"").unwrap();
    age_tree(&c, SystemTime::now() - 9 * HOUR);
    let lock = std::fs::File::open(triple.join(".cargo-lock")).unwrap();
    lock.lock_exclusive().unwrap();
    let why = busy_reason(&c, SystemTime::now(), 2 * HOUR).expect("busy");
    assert!(why.contains(".cargo-lock"), "{why}");
    FileExt::unlock(&lock).unwrap();
    assert_eq!(
        busy_reason(&c, SystemTime::now(), 2 * HOUR),
        None,
        "released cross-target lock, idle tree"
    );
}

/// TASK-1-484: a refusal from a persistent plan bug re-notifies on the stuck
/// cadence, not every 30 m tick; a NEW refusal is news at once.
// trace:TASK-2272 | ai:claude (TASK-1-484)
#[test]
fn task_1_484_a_repeating_refusal_is_deduped_a_new_one_notifies() {
    let now = Utc::now();
    let mut refused = outcome_with(Vec::new(), Some(97));
    refused.refusal = Some("refusing to delete x".into());
    assert!(
        should_notify_emergency(&GuardState::default(), now, &refused),
        "a first refusal is news"
    );
    let recent = GuardState {
        last_emergency_stuck_at: Some(now - chrono::Duration::minutes(30)),
        last_emergency_refusal: Some("refusing to delete x".into()),
        ..GuardState::default()
    };
    assert!(
        !should_notify_emergency(&recent, now, &refused),
        "the same refusal 30 m later stays quiet"
    );
    assert!(
        should_notify_emergency(&recent, now + chrono::Duration::hours(6), &refused),
        "and re-notifies on the stuck cadence"
    );
    let mut other = outcome_with(Vec::new(), Some(97));
    other.refusal = Some("refusing to delete y".into());
    assert!(
        should_notify_emergency(&recent, now, &other),
        "a different refusal is news at once"
    );
}

/// TASK-2322: a partial run (deletes, then a refusal) still records the
/// refusal, so the next nothing-deleted tick carrying it is deduped; a
/// deletes-only run records nothing.
// trace:TASK-2322 | ai:claude
#[test]
fn task_2322_partial_run_records_its_refusal_for_dedupe() {
    let now = Utc::now();
    let mut partial = outcome_with(
        vec![candidate(Path::new("/c/take-1"), Reason::Idle, HOUR)],
        Some(97),
    );
    partial.refusal = Some("refusing to delete x".into());
    let mut state = GuardState::default();
    assert!(note_emergency_notified(&mut state, now, &partial));
    assert_eq!(
        state.last_emergency_refusal.as_deref(),
        Some("refusing to delete x")
    );
    assert_eq!(
        state.last_emergency_stuck_at, None,
        "deletes happened: no stuck stamp"
    );

    // The next stuck tick with the same refusal stays quiet inside the cadence.
    state.last_emergency_stuck_at = Some(now - chrono::Duration::minutes(30));
    let mut stuck = outcome_with(Vec::new(), Some(97));
    stuck.refusal = Some("refusing to delete x".into());
    assert!(!should_notify_emergency(&state, now, &stuck));

    // Deletes-only: nothing to dedupe, nothing recorded.
    let deleted = outcome_with(
        vec![candidate(Path::new("/c/take-2"), Reason::Idle, HOUR)],
        Some(89),
    );
    let mut untouched = GuardState::default();
    assert!(!note_emergency_notified(&mut untouched, now, &deleted));
    assert_eq!(untouched, GuardState::default());
}

/// TASK-2325: the glue tests inject an EMPTY scratch survey — no jobs
/// root, no TMPDIR root — so a lib-test run can never reach this host's
/// real session scratch even with usage pinned over the ceiling.
// trace:TASK-2325 | ai:claude
fn empty_scratch() -> crate::scratch_reclaim::ScratchSurvey {
    crate::scratch_reclaim::ScratchSurvey::empty(SystemTime::now())
}

/// TASK-1-482: the production glue — the lock, the gh / offline fallback,
/// the incremental ledger append (TASK-1-481) and the notice dedupe state
/// write — driven end to end with only the usage probe injected.
// trace:TASK-2272 | ai:claude (TASK-1-481, TASK-1-482)
#[test]
fn task_1_482_run_emergency_glue_locks_ledgers_and_dedupes() {
    use fs2::FileExt;
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let idle = cache(&root, "idle-a", 10, 9 * HOUR);
    let cfg = cfg();

    // Under the ceiling: no run, no lock taken, no ledger.
    assert!(run_emergency_probed(&main, &root, &cfg, empty_scratch(), || Some(50)).is_none());
    assert!(!ledger_path(&main).exists());

    // Over the ceiling: the idle cache goes, and every row was appended to
    // the ledger as it happened (the file matches the outcome row for row).
    let outcome =
        run_emergency_probed(&main, &root, &cfg, empty_scratch(), || Some(97)).expect("ran");
    assert_eq!(outcome.deleted.len(), 1);
    assert!(!idle.exists());
    let ledger = std::fs::read_to_string(ledger_path(&main)).unwrap();
    assert_eq!(ledger.lines().count(), outcome.rows.len());
    assert!(
        load_guard_state(&main).last_emergency_stuck_at.is_none(),
        "a run that deleted something sets no dedupe state"
    );

    // Nothing left to delete and still over the margin: the notice dedupe
    // state is written, and a tick 30 m later stays quiet (state unchanged).
    run_emergency_probed(&main, &root, &cfg, empty_scratch(), || Some(97)).expect("ran");
    let stuck_at = load_guard_state(&main)
        .last_emergency_stuck_at
        .expect("stuck state written");
    run_emergency_probed(&main, &root, &cfg, empty_scratch(), || Some(97)).expect("ran");
    assert_eq!(
        load_guard_state(&main).last_emergency_stuck_at,
        Some(stuck_at),
        "the repeat tick did not re-notify"
    );

    // Another holder of the emergency lock: the run steps aside.
    let lock = std::fs::File::create(main.join(".aida/disk-emergency.lock")).unwrap();
    lock.lock_exclusive().unwrap();
    assert!(run_emergency_probed(&main, &root, &cfg, empty_scratch(), || Some(97)).is_none());
}

/// A child that is being started while the lock is held keeps a copy of it.
/// The next run must not find the lock taken.
// trace:TASK-4333 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_4333_a_copy_of_the_lock_does_not_block_the_next_run() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    cache(&root, "idle-a", 10, 9 * HOUR);
    let lock = main.join(".aida/disk-emergency.lock");
    let copy = RefCell::new(None);
    let used = || {
        if copy.borrow().is_none() {
            *copy.borrow_mut() = crate::test_exec::copy_of_open_file(&lock);
        }
        Some(97)
    };
    run_emergency_probed(&main, &root, &cfg(), empty_scratch(), used).expect("first run");
    assert!(copy.borrow().is_some(), "the lock was held during the run");
    run_emergency_probed(&main, &root, &cfg(), empty_scratch(), || Some(97)).expect("second run");
}

// trace:STORY-1916.ac641c6e | ai:claude
#[test]
fn story_1916_target_on_device_matches_a_single_filesystem_host() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let (main, _) = layout(tmp.path());
    let dev = std::fs::metadata(&main).unwrap().dev();
    assert!(
        target_on_device(&main, dev),
        "target/ on the project filesystem"
    );
    assert!(!target_on_device(&main, dev.wrapping_add(1)));
    assert!(!target_on_device(&tmp.path().join("no-such"), dev));
}

/// TASK-2325 (PR-2906 round 1): the hard-ceiling scratch pass runs ONLY over
/// the injected survey. With no injected roots, a run pinned over the
/// ceiling deletes no scratch — real-looking job and session dirs beside the
/// caches survive, and no `agent-scratch` row reaches the ledger. The real
/// TMPDIR/HOME are read only in `run_emergency`'s production glue, above the
/// injection seam.
// trace:TASK-2325 | ai:claude
#[test]
fn task_2325_emergency_without_injected_roots_touches_no_scratch() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    cache(&root, "idle-a", 10, 9 * HOUR);
    // Real-looking scratch on disk that was NOT injected.
    let jobs = tmp.path().join("jobs/aaaa1111");
    std::fs::create_dir_all(jobs.join("tmp")).unwrap();
    std::fs::write(jobs.join("tmp/out.o"), vec![0u8; 64]).unwrap();
    std::fs::write(jobs.join("state.json"), r#"{"state":"done"}"#).unwrap();
    let session = tmp.path().join("claude-1000/-proj/old-session");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("x.txt"), b"x").unwrap();
    age_tree(tmp.path(), SystemTime::now() - 30 * 24 * HOUR);

    let cfg = cfg();
    let outcome =
        run_emergency_probed(&main, &root, &cfg, empty_scratch(), || Some(97)).expect("ran");
    assert!(jobs.join("tmp/out.o").exists(), "job scratch untouched");
    assert!(session.join("x.txt").exists(), "session scratch untouched");
    let ledger = std::fs::read_to_string(ledger_path(&main)).unwrap_or_default();
    assert!(
        !ledger.contains("agent-scratch"),
        "no agent-scratch row without injected roots: {ledger}"
    );
    assert!(
        outcome.rows.iter().all(|r| !matches!(
            r,
            LedgerRow::Delete {
                reason: Reason::AgentScratch,
                ..
            }
        )),
        "no agent-scratch delete in the outcome"
    );
}

/// TASK-2325 (PR-2906 round 2): positive injected-survey coverage for the
/// hard-ceiling scratch pass:
/// - deletes terminal job `tmp/` and aged session scratch (while keeping
///   scratch inside the `min_age` / `cfg.idle()` floor),
/// - appends `LedgerRow::Delete { reason: AgentScratch }`,
/// - updates `outcome.deleted`, `outcome.freed_bytes`, `outcome.used_pct_after`,
///   and `outcome.stopped`,
/// - stops once `used_pct()` drops below `cfg.used_pct`, leaving remaining
///   scratch intact,
/// - emits the single terminal `LedgerRow::Run` summary AFTER the scratch pass
///   so `last_reclaim()` and `emergency_notice()` reflect the scratch recovery
///   even when no worktree cache was deleted.
// trace:TASK-2325 | ai:agy
#[test]
fn task_2325_emergency_hard_ceiling_scratch_deletes_ledgers_stops_and_notifies() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let now = SystemTime::now();
    let day = 24 * HOUR;

    // Two aged scratch items (5d old) and one younger than the 4d floor (3d old).
    let jobs_root = tmp.path().join("jobs");
    let job_big = jobs_root.join("aaaa1111");
    std::fs::create_dir_all(job_big.join("tmp")).unwrap();
    std::fs::write(job_big.join("tmp/big.o"), vec![0u8; 400]).unwrap();
    std::fs::write(job_big.join("state.json"), r#"{"state":"done"}"#).unwrap();
    age_tree(&job_big, now - 5 * day);

    let tmp_root = tmp.path().join("claude-1000");
    let sess_mid = tmp_root.join("-proj/sess-mid");
    std::fs::create_dir_all(&sess_mid).unwrap();
    std::fs::write(sess_mid.join("mid.txt"), vec![0u8; 200]).unwrap();
    let sess_small = tmp_root.join("-proj/sess-small");
    std::fs::create_dir_all(&sess_small).unwrap();
    std::fs::write(sess_small.join("small.txt"), vec![0u8; 100]).unwrap();
    let sess_young = tmp_root.join("-proj/sess-young");
    std::fs::create_dir_all(&sess_young).unwrap();
    std::fs::write(sess_young.join("young.txt"), vec![0u8; 900]).unwrap();
    age_tree(&sess_mid, now - 5 * day);
    age_tree(&sess_small, now - 5 * day);
    age_tree(&sess_young, now - 3 * day);
    std::fs::File::open(tmp_root.join("-proj"))
        .unwrap()
        .set_modified(now - 5 * day)
        .unwrap();
    std::fs::File::open(&tmp_root)
        .unwrap()
        .set_modified(now - 5 * day)
        .unwrap();

    // Emergency config with idle_hours = 96 (4 days), exceeding the 3-day default,
    // so the scratch survey floor (min_age.max(cfg.idle())) holds back 3-day-old
    // `sess_young`.
    let custom_cfg = EmergencyConfig {
        used_pct: 95,
        margin_pct: 5,
        idle_hours: 96,
        scratch_jobs_root: None,
        scratch_tmp_root: None,
    };
    let mut scratch = crate::scratch_reclaim::ScratchSurvey {
        jobs_root: Some(jobs_root.clone()),
        tmp_root: Some(tmp_root.clone()),
        build_caches: Vec::new(),
        live_session_dirs: BTreeSet::new(),
        min_age: 3 * day,
        now,
    };
    scratch.min_age = scratch.min_age.max(custom_cfg.idle());

    // No worktree caches exist; usage starts at 97%. First delete drops 97 -> 95
    // (still at ceiling), second delete drops 95 -> 88 (< 90 margin), so
    // `sess_small` must be left untouched.
    let probe = || {
        let mut p = 97u8;
        if !job_big.join("tmp").exists() {
            p -= 2; // 95% -> still at ceiling, continues to second row
        }
        if !sess_mid.exists() {
            p -= 7; // 88% -> below ceiling (and below 90% margin), stops before sess_small
        }
        Some(p)
    };

    let outcome =
        run_emergency_probed(&main, &root, &custom_cfg, scratch, probe).expect("emergency ran");

    assert!(
        !job_big.join("tmp").exists(),
        "largest aged job tmp deleted"
    );
    assert!(job_big.join("state.json").exists(), "job state preserved");
    assert!(!sess_mid.exists(), "second aged scratch row deleted");
    assert!(
        sess_small.exists(),
        "stopped once usage dropped below ceiling; remaining scratch kept"
    );
    assert!(
        sess_young.exists(),
        "3d scratch younger than 4d emergency idle floor kept"
    );

    assert_eq!(outcome.deleted.len(), 2);
    assert_eq!(outcome.freed_bytes, 600);
    assert_eq!(outcome.used_pct_before, Some(97));
    assert_eq!(outcome.used_pct_after, Some(88));
    assert_eq!(outcome.stopped, Stop::BelowMargin);
    assert!(outcome
        .deleted
        .iter()
        .all(|c| c.reason == Reason::AgentScratch));

    // Exactly one Run row in outcome.rows and on disk, at the end, matching the
    // post-scratch totals.
    let run_rows: Vec<_> = outcome
        .rows
        .iter()
        .filter(|r| matches!(r, LedgerRow::Run { .. }))
        .collect();
    assert_eq!(run_rows.len(), 1, "{:?}", outcome.rows);
    assert!(matches!(
        outcome.rows.last(),
        Some(LedgerRow::Run {
            freed_bytes: 600,
            deleted: 2,
            used_pct_before: Some(97),
            used_pct_after: Some(88),
            stopped,
            ..
        }) if stopped == "below-margin"
    ));

    let last = last_reclaim(&main).expect("last_reclaim reads Run row");
    assert_eq!(last.freed_bytes, 600);
    assert_eq!(last.deleted, 2);
    assert_eq!(last.used_pct_after, Some(88));
    assert_eq!(last.stopped, "below-margin");

    // Scratch-only recovery produces an operator notice listing the deleted paths.
    let (title, body) =
        emergency_notice(&outcome, &custom_cfg).expect("scratch-only recovery notifies");
    assert!(title.contains("auto-reclaimed 600 B"), "{title}");
    assert!(
        body.contains("deleted 2 idle cache(s), freeing 600 B")
            && body.contains("(agent-scratch)")
            && body.contains(&job_big.join("tmp").display().to_string()),
        "{body}"
    );
}

/// TASK-2325 (PR-2906 round 2): if the cache tier stops with `Stop::Refused`,
/// `scratch_at_hard_ceiling` does not run, leaving scratch untouched and
/// preserving the refusal outcome and summary.
// trace:TASK-2325 | ai:agy
#[test]
fn task_2325_emergency_cache_refusal_skips_scratch_tier() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let now = SystemTime::now();
    let day = 24 * HOUR;

    let jobs_root = tmp.path().join("jobs");
    let job_done = jobs_root.join("aaaa1111");
    std::fs::create_dir_all(job_done.join("tmp")).unwrap();
    std::fs::write(job_done.join("tmp/out.o"), vec![0u8; 256]).unwrap();
    std::fs::write(job_done.join("state.json"), r#"{"state":"done"}"#).unwrap();
    age_tree(&job_done, now - 5 * day);

    let scratch = crate::scratch_reclaim::ScratchSurvey {
        jobs_root: Some(jobs_root),
        tmp_root: None,
        build_caches: Vec::new(),
        live_session_dirs: BTreeSet::new(),
        min_age: 3 * day,
        now,
    };

    let c = cfg();
    let refused_outcome = apply(
        &allow(&main, &root),
        &[candidate(
            &main.join("target/agent"),
            Reason::WorktreeGone,
            9 * HOUR,
        )],
        &c,
        now,
        || Some(97),
        |p| std::fs::remove_dir_all(p),
        |_| {},
        |row| {
            if !matches!(row, LedgerRow::Run { .. }) {
                let _ = append_ledger(&main, std::slice::from_ref(row));
            }
        },
    );
    assert_eq!(refused_outcome.stopped, Stop::Refused);

    let final_outcome =
        scratch_at_hard_ceiling(&main, &c, now, &scratch, &|| Some(97), refused_outcome);
    assert!(
        job_done.join("tmp/out.o").exists(),
        "scratch tier must not run after cache-tier Stop::Refused"
    );
    assert_eq!(final_outcome.stopped, Stop::Refused);
    assert!(final_outcome.deleted.is_empty());
    assert!(final_outcome.refusal.is_some());
    let last = last_reclaim(&main).expect("Run row written");
    assert_eq!(last.stopped, "refused");
    assert_eq!(last.deleted, 0);
}

/// F1 (PR-2906 round 3): emergency scratch deletion is restricted to the
/// pressured build-cache filesystem (`cache_root`'s device). Scratch rows on a
/// foreign device or with an unknown (`None`) device survive untouched, and an
/// unknown `cache_root` device deletes no scratch at all.
// trace:TASK-2325 | ai:agy
#[test]
fn task_2325_f1_emergency_scratch_restricts_to_pressured_filesystem_device() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let now = SystemTime::now();
    let day = 24 * HOUR;

    let jobs_root = tmp.path().join("jobs");
    let job_foreign = jobs_root.join("fore1111");
    std::fs::create_dir_all(job_foreign.join("tmp")).unwrap();
    std::fs::write(job_foreign.join("tmp/foreign.o"), vec![0u8; 500]).unwrap();
    std::fs::write(job_foreign.join("state.json"), r#"{"state":"done"}"#).unwrap();
    age_tree(&job_foreign, now - 6 * day);

    let tmp_root = tmp.path().join("claude-1000");
    let sess_unknown = tmp_root.join("-proj/sess-unknown");
    std::fs::create_dir_all(&sess_unknown).unwrap();
    std::fs::write(sess_unknown.join("unk.bin"), vec![0u8; 400]).unwrap();
    age_tree(&sess_unknown, now - 6 * day);

    let sess_local = tmp_root.join("-proj/sess-local");
    std::fs::create_dir_all(&sess_local).unwrap();
    std::fs::write(sess_local.join("local.bin"), vec![0u8; 300]).unwrap();
    age_tree(&sess_local, now - 6 * day);
    std::fs::File::open(tmp_root.join("-proj"))
        .unwrap()
        .set_modified(now - 6 * day)
        .unwrap();
    std::fs::File::open(&tmp_root)
        .unwrap()
        .set_modified(now - 6 * day)
        .unwrap();

    let scratch = crate::scratch_reclaim::ScratchSurvey {
        jobs_root: Some(jobs_root),
        tmp_root: Some(tmp_root),
        build_caches: Vec::new(),
        live_session_dirs: BTreeSet::new(),
        min_age: 3 * day,
        now,
    };

    // Case 1: cache_root device is unknown (`None`) -> nothing is deleted.
    let outcome_unknown_cache =
        run_emergency_probed_with_dev(&main, &root, &cfg(), scratch.clone(), || Some(97), |_| None)
            .expect("ran");
    assert!(outcome_unknown_cache.deleted.is_empty());
    assert!(job_foreign.join("tmp/foreign.o").exists());
    assert!(sess_unknown.join("unk.bin").exists());
    assert!(sess_local.join("local.bin").exists());

    // Case 2: cache_root is on device 100, job_foreign on device 200,
    // sess_unknown has device None, and sess_local is on device 100.
    let dev_of = |p: &Path| -> Option<u64> {
        if p.starts_with(&job_foreign) {
            Some(200)
        } else if p.starts_with(&sess_unknown) {
            None
        } else {
            Some(100)
        }
    };
    let probe = || {
        if sess_local.exists() {
            Some(97)
        } else {
            Some(88)
        }
    };
    let outcome =
        run_emergency_probed_with_dev(&main, &root, &cfg(), scratch, probe, dev_of).expect("ran");

    assert!(
        job_foreign.join("tmp/foreign.o").exists(),
        "foreign-filesystem job scratch must survive"
    );
    assert!(
        sess_unknown.join("unk.bin").exists(),
        "unknown-device session scratch must survive"
    );
    assert!(
        !sess_local.exists(),
        "pressured-device session scratch is reclaimed"
    );
    assert_eq!(outcome.deleted.len(), 1);
    assert_eq!(outcome.deleted[0].path, sess_local);
    assert_eq!(outcome.freed_bytes, 300);
    assert_eq!(outcome.stopped, Stop::BelowMargin);
}

/// F2 (PR-2906 round 3): `scratch_at_hard_ceiling` revalidates scratch mtime
/// and job state at the delete boundary, including when a later scratch row is
/// written or a job resumes while earlier scratch rows are being deleted.
// trace:TASK-2325 | ai:agy
#[test]
fn task_2325_f2_emergency_revalidates_mtime_and_job_state_between_scratch_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let now = SystemTime::now();
    let day = 24 * HOUR;

    let jobs_root = tmp.path().join("jobs");
    // Largest row (500 B): stays terminal and old -> deleted first.
    let job_first = jobs_root.join("aaaa1111");
    std::fs::create_dir_all(job_first.join("tmp")).unwrap();
    std::fs::write(job_first.join("tmp/1.o"), vec![0u8; 500]).unwrap();
    std::fs::write(job_first.join("state.json"), r#"{"state":"done"}"#).unwrap();
    age_tree(&job_first, now - 6 * day);

    // Second row (400 B): transitions to "working" while job_first is being deleted.
    let job_resumed = jobs_root.join("bbbb2222");
    std::fs::create_dir_all(job_resumed.join("tmp")).unwrap();
    std::fs::write(job_resumed.join("tmp/2.o"), vec![0u8; 400]).unwrap();
    std::fs::write(job_resumed.join("state.json"), r#"{"state":"done"}"#).unwrap();
    age_tree(&job_resumed, now - 6 * day);

    let tmp_root = tmp.path().join("claude-1000");
    // Third row (300 B): receives a fresh write while job_first is being deleted.
    let sess_woken = tmp_root.join("-proj/sess-woken");
    std::fs::create_dir_all(&sess_woken).unwrap();
    std::fs::write(sess_woken.join("3.bin"), vec![0u8; 300]).unwrap();
    age_tree(&sess_woken, now - 6 * day);

    // Fourth row (200 B): stays old -> deleted and brings usage below margin.
    let sess_last = tmp_root.join("-proj/sess-last");
    std::fs::create_dir_all(&sess_last).unwrap();
    std::fs::write(sess_last.join("4.bin"), vec![0u8; 200]).unwrap();
    age_tree(&sess_last, now - 6 * day);
    std::fs::File::open(tmp_root.join("-proj"))
        .unwrap()
        .set_modified(now - 6 * day)
        .unwrap();
    std::fs::File::open(&tmp_root)
        .unwrap()
        .set_modified(now - 6 * day)
        .unwrap();

    let scratch = crate::scratch_reclaim::ScratchSurvey {
        jobs_root: Some(jobs_root),
        tmp_root: Some(tmp_root),
        build_caches: Vec::new(),
        live_session_dirs: BTreeSet::new(),
        min_age: 3 * day,
        now,
    };

    let mutated = std::cell::Cell::new(false);
    let probe = || {
        // Right after the first scratch row (`job_first/tmp`) is deleted,
        // simulate concurrent activity before rows 2 and 3 reach their delete
        // boundaries: `job_resumed` flips to `working` (keeping old mtime so
        // the state check itself fires) and `sess_woken` gets a fresh write.
        if !job_first.join("tmp").exists() && !mutated.get() {
            mutated.set(true);
            std::fs::write(job_resumed.join("state.json"), r#"{"state":"working"}"#).unwrap();
            age_tree(&job_resumed, now - 6 * day);
            std::fs::write(sess_woken.join("active.txt"), b"fresh write").unwrap();
        }
        if !sess_last.exists() {
            Some(88)
        } else {
            Some(96)
        }
    };

    let outcome = run_emergency_probed(&main, &root, &cfg(), scratch, probe).expect("ran");
    assert!(!job_first.join("tmp").exists(), "first aged row deleted");
    assert!(
        job_resumed.join("tmp").exists(),
        "job that resumed mid-run must survive"
    );
    assert!(
        sess_woken.exists(),
        "session scratch written mid-run must survive"
    );
    assert!(
        !sess_last.exists(),
        "subsequent still-aged row deleted to relieve pressure"
    );
    assert_eq!(outcome.deleted.len(), 2);
    assert_eq!(outcome.freed_bytes, 700);
    assert_eq!(outcome.stopped, Stop::BelowMargin);

    let skip_reasons: Vec<(&str, &str)> = outcome
        .rows
        .iter()
        .filter_map(|r| match r {
            LedgerRow::Skip {
                path,
                reason: Reason::AgentScratch,
                why,
                ..
            } => Some((path.as_str(), why.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(skip_reasons.len(), 2, "{:?}", outcome.rows);
    let resumed_tmp = job_resumed.join("tmp").display().to_string();
    assert!(skip_reasons
        .iter()
        .any(|(p, why)| *p == resumed_tmp && why.contains("not terminal")));
    assert!(skip_reasons
        .iter()
        .any(|(p, why)| p.ends_with("sess-woken") && why.contains("inside the age window")));
}

/// F3 (PR-2906 round 3, TASK-2334): `[doctor.disk_headroom]` configures
/// `scratch_jobs_root` and `scratch_tmp_root`, and `run_emergency_configured_with`
/// (the real production root-discovery and `min_age.max(cfg.idle())` path)
/// reclaims aged job and session scratch even when `TMPDIR` is unset or points
/// to a non-claude directory.
// trace:TASK-2325 | ai:agy
// trace:TASK-2334 | ai:agy
#[test]
fn task_2325_f3_scheduled_emergency_uses_configured_scratch_roots_without_claude_tmpdir() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, root) = layout(tmp.path());
    let now = SystemTime::now();
    let day = 24 * HOUR;

    let jobs_root = tmp.path().join("configured-jobs");
    let job_old = jobs_root.join("aaaa1111");
    std::fs::create_dir_all(job_old.join("tmp")).unwrap();
    std::fs::write(job_old.join("tmp/build.o"), vec![0u8; 400]).unwrap();
    std::fs::write(job_old.join("state.json"), r#"{"state":"done"}"#).unwrap();
    age_tree(&job_old, now - 5 * day);

    let tmp_root = tmp.path().join("configured-claude-1000");
    let sess_old_1 = tmp_root.join("-proj/sess-old-1");
    let sess_old_2 = tmp_root.join("-proj/sess-old-2");
    // 3.5 days old: older than the 3-day scratch default, but younger than the
    // 4-day (`emergency_idle_hours = 96`) emergency floor, proving production
    // `emergency_scratch_survey` applies `min_age.max(cfg.idle())`.
    let sess_3d = tmp_root.join("-proj/sess-3d");
    std::fs::create_dir_all(&sess_old_1).unwrap();
    std::fs::write(sess_old_1.join("a.bin"), vec![0u8; 300]).unwrap();
    std::fs::create_dir_all(&sess_old_2).unwrap();
    std::fs::write(sess_old_2.join("b.bin"), vec![0u8; 250]).unwrap();
    std::fs::create_dir_all(&sess_3d).unwrap();
    std::fs::write(sess_3d.join("c.bin"), vec![0u8; 900]).unwrap();
    age_tree(&sess_old_1, now - 5 * day);
    age_tree(&sess_old_2, now - 5 * day);
    age_tree(&sess_3d, now - 80 * HOUR);
    std::fs::File::open(tmp_root.join("-proj"))
        .unwrap()
        .set_modified(now - 5 * day)
        .unwrap();
    std::fs::File::open(&tmp_root)
        .unwrap()
        .set_modified(now - 5 * day)
        .unwrap();

    let cfg_toml = format!(
        "[doctor.disk_headroom]\n\
         emergency_used_pct = 95\n\
         emergency_margin_pct = 5\n\
         emergency_idle_hours = 96\n\
         scratch_jobs_root = {:?}\n\
         scratch_tmp_root = {:?}\n",
        jobs_root.display().to_string(),
        tmp_root.display().to_string(),
    );
    std::fs::create_dir_all(main.join(".aida")).unwrap();
    std::fs::write(main.join(".aida/config.toml"), &cfg_toml).unwrap();

    let parsed = crate::read_project_config_value(&main);
    let ecfg = emergency_config(parsed.as_ref());
    assert_eq!(ecfg.scratch_jobs_root.as_deref(), Some(jobs_root.as_path()));
    assert_eq!(ecfg.scratch_tmp_root.as_deref(), Some(tmp_root.as_path()));
    assert_eq!(ecfg.idle_hours, 96);

    // Run 1: TMPDIR is unset (`None`) and HOME is `None`.
    let out_unset = run_emergency_configured_with(&main, &root, &ecfg, None, None, || {
        if !sess_old_1.exists() {
            Some(88)
        } else {
            Some(97)
        }
    })
    .expect("ran with unset TMPDIR");
    assert!(
        !job_old.join("tmp").exists(),
        "configured jobs_root reclaimed without TMPDIR/HOME"
    );
    assert!(
        !sess_old_1.exists(),
        "configured tmp_root reclaimed without TMPDIR"
    );
    assert!(
        sess_old_2.exists(),
        "stopped once below ceiling; remaining scratch preserved"
    );
    assert!(
        sess_3d.exists(),
        "production min_age.max(cfg.idle()) held back 80h-old scratch under 96h floor"
    );
    assert_eq!(out_unset.deleted.len(), 2);
    assert_eq!(out_unset.freed_bytes, 700);

    // Run 2: TMPDIR is a non-claude directory (e.g. `/tmp/systemd-private`);
    // configured tmp_root still discovers and reclaims `sess_old_2`.
    let non_claude_tmpdir = tmp.path().join("systemd-private-guard");
    std::fs::create_dir_all(&non_claude_tmpdir).unwrap();
    let out_non_claude =
        run_emergency_configured_with(&main, &root, &ecfg, Some(&non_claude_tmpdir), None, || {
            if !sess_old_2.exists() {
                Some(88)
            } else {
                Some(97)
            }
        })
        .expect("ran with non-claude TMPDIR");
    assert!(
        !sess_old_2.exists(),
        "configured tmp_root reclaimed with non-claude TMPDIR"
    );
    assert!(
        sess_3d.exists(),
        "80h-old scratch still held back by 96h emergency idle floor"
    );
    assert_eq!(out_non_claude.deleted.len(), 1);
    assert_eq!(out_non_claude.freed_bytes, 250);
}

// trace:TASK-HOME-2123 | ai:codex
#[test]
fn disk_growth_rate_accounts_for_reclaim_and_ignores_other_hosts() {
    let now = Utc::now();
    let sample = |at, host: &str, free: u64, reclaimed: u64| GrowthSample {
        disks: vec![],
        at,
        host: host.into(),
        free_bytes: free * GIB,
        reclaimed_bytes: reclaimed * GIB,
        filesystems: vec![(1, 200 * GIB)],
        started_at: None,
    };
    let mut history = vec![sample(now - chrono::Duration::days(1), "local", 100, 99)];
    assert_eq!(growth_rate(&history, "local", now), None);
    history.push(sample(now - chrono::Duration::hours(12), "other", 0, 900));
    let cases = [(100, 0, 0.0), (60, 0, 40.0), (100, 40, 40.0)];
    for (free, reclaimed, expected) in cases {
        history.push(sample(now, "local", free, reclaimed));
        assert_eq!(growth_rate(&history, "local", now), Some(expected));
        history.pop();
    }
}

// trace:TASK-HOME-2123 | ai:codex
#[test]
fn disk_growth_history_appends_and_trims() {
    use fs2::FileExt;
    let tmp = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let append = |days| {
        append_growth_sample(
            tmp.path(),
            GrowthSample {
                disks: vec![],
                at: now - chrono::Duration::days(days),
                host: "local".into(),
                free_bytes: 100 * GIB,
                reclaimed_bytes: 40 * GIB,
                filesystems: vec![(1, 200 * GIB)],
                started_at: None,
            },
        )
        .unwrap()
    };
    append(8);
    let lock = std::fs::File::open(tmp.path().join(".aida/disk-guard-growth.lock")).unwrap();
    lock.lock_exclusive().unwrap();
    std::thread::scope(|scope| {
        let (send, recv) = std::sync::mpsc::channel();
        for days in [1, 0] {
            let send = send.clone();
            scope.spawn(move || send.send(append(days).len()).unwrap());
        }
        assert!(recv.recv_timeout(Duration::from_millis(100)).is_err());
        drop(lock);
        assert!(recv.recv_timeout(Duration::from_secs(10)).is_ok());
        assert!(recv.recv_timeout(Duration::from_secs(10)).is_ok());
    });
    let history = read_growth_history(tmp.path()).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].at, now - chrono::Duration::days(1));
    assert_eq!(history[1].at, now);
    assert_eq!(history[1].reclaimed_bytes, 40 * GIB);
}

#[test]
fn task_4331_growth_rate_requires_matching_filesystems_throughout_window() {
    let now = Utc::now();
    let same = &[(1, 200), (2, 300)][..];
    let changed = &[(1, 200), (3, 300)][..];
    let sample = |hours, host: &str, free, filesystems: &[(u64, u64)]| GrowthSample {
        disks: vec![],
        at: now - chrono::Duration::hours(hours),
        host: host.into(),
        free_bytes: free * GIB,
        reclaimed_bytes: 0,
        filesystems: filesystems.to_vec(),
        started_at: None,
    };
    let cases = [
        (same, 12, "local", same),
        (changed, 12, "local", same),
        (&[(1, 200), (2, 301)], 12, "local", same),
        (&[(1, 200)], 12, "local", same),
        (&[(1, 200), (2, 300), (3, 400)], 12, "local", same),
        (same, 12, "local", changed),
        (same, 12, "other", changed),
        (same, 25, "local", changed),
    ];
    let rates = cases.map(|(latest, hours, host, extra)| {
        growth_rate(
            &[
                sample(24, "local", 100, same),
                sample(hours, host, 90, extra),
                sample(0, "local", 60, latest),
            ],
            "local",
            now,
        )
    });
    let rate = Some(40.0);
    assert_eq!(rates, [rate, None, None, None, None, None, rate, rate]);
}

#[test]
fn task_4331_legacy_growth_json_loads_without_comparable_history() {
    let history: Vec<GrowthSample> = serde_json::from_str(
        r#"[
          {"at":"2026-12-07T00:00:00Z","host":"local","free_bytes":107374182400,"reclaimed_bytes":0},
          {"at":"2026-12-08T00:00:00Z","host":"local","free_bytes":64424509440,"reclaimed_bytes":0}
        ]"#,
    )
    .unwrap();
    assert_eq!(growth_rate(&history, "local", history[1].at), None);
    assert!(history.iter().all(|row| row.started_at.is_none()));
}

// trace:TASK-4375 | ai:claude
fn task_4375_sample(now: DateTime<Utc>, end: i64, start: Option<i64>, gib: u64) -> GrowthSample {
    GrowthSample {
        disks: vec![],
        at: now - chrono::Duration::minutes(end),
        host: "local".into(),
        free_bytes: 100 * GIB,
        reclaimed_bytes: gib * GIB,
        filesystems: vec![(1, 200 * GIB)],
        started_at: start.map(|start| now - chrono::Duration::minutes(start)),
    }
}

// trace:TASK-4375 | ai:claude
#[test]
fn task_4375_only_a_damaged_growth_history_is_moved_aside() {
    use std::os::unix::fs::PermissionsExt;
    for kind in ["file", "symlink", "folder"] {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, real) = (tmp.path().join(".aida"), tmp.path().join("real.json"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&real, "{broken").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let file = dir.join("disk-guard-growth.json");
        match kind {
            "file" => std::fs::rename(&real, &file).unwrap(),
            "symlink" => std::os::unix::fs::symlink(&real, &file).unwrap(),
            _ => std::fs::create_dir(&file).unwrap(),
        }
        let append = |minutes| {
            let sample = task_4375_sample(Utc::now(), minutes, None, 0);
            Some(append_growth_sample(tmp.path(), sample).ok()?.len())
        };
        let aside = || {
            let names = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
            Vec::from_iter(names.filter(|p| p.to_string_lossy().contains(".malformed-")))
        };
        if kind != "file" {
            assert_eq!(append(0), None, "{kind}");
            let kept = std::fs::symlink_metadata(&file).unwrap().file_type();
            let want = (kind == "symlink", kind == "folder");
            assert_eq!((kept.is_symlink(), kept.is_dir()), want);
            assert!(aside().is_empty(), "{kind}");
            continue;
        }
        assert_eq!(append(1), Some(1));
        let moved = aside();
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert_eq!(std::fs::read(&moved[0]).unwrap(), b"{broken");
        assert_eq!((append(0), aside()), (Some(2), moved));
    }
}

// trace:TASK-4375 | ai:claude
#[test]
fn task_4375_overlapping_reclaiming_runs_make_the_rate_unknown() {
    let now = Utc::now();
    // (end, start, reclaimed GiB), minutes before `now`; the baseline ends 24h ago.
    let rate = |rows: [(i64, Option<i64>, u64); 3]| {
        let history = rows.map(|(end, start, gib)| task_4375_sample(now, end, start, gib));
        growth_rate(&history, "local", now)
    };
    let (base, early) = ((1440, Some(1450), 0), (1440, Some(1500), 5));
    let cases = [
        [base, (60, Some(180), 5), (0, Some(120), 5)],
        [base, (180, Some(200), 5), (0, Some(120), 5)],
        [base, (60, Some(180), 0), (0, Some(120), 5)],
        [early, (1380, Some(1450), 5), (0, Some(30), 5)],
        [(1440, None, 5), (60, None, 5), (0, None, 5)],
    ];
    let want = [None, Some(10.0), Some(5.0), None, Some(10.0)];
    assert_eq!(cases.map(rate), want);
}

#[test]
fn task_4331_growth_capacity_ignores_zfs_capacity_only() {
    assert_eq!(
        [0x2fc12fc1, 0xef53].map(|fs_type| capacity_for_fs_type(fs_type, 200 * GIB)),
        [0, 200 * GIB]
    );
}

#[test]
fn task_4331_split_read_mount_transition() {
    let expected = Some(FsStats {
        dev: 1,
        total: 200 * GIB,
        avail: 150 * GIB,
    });
    let probe = |change| {
        let device = Cell::new(1);
        let calls = Cell::new(0);
        let stats = fs_stats_with(
            || Some(device.get()),
            || {
                device.set(change);
                calls.set(calls.get() + 1);
                Some((200 * GIB, 150 * GIB))
            },
        );
        (stats, calls.get())
    };
    assert_eq!((probe(2), probe(1)), ((None, 1), (expected, 1)));
}

/// A growth reading binds device, space and type to the object opened once:
/// remounting the path between reads cannot mix two filesystems. Reading
/// through the path on each call (the pre-fix shape) mixes them.
// trace:TASK-4331 | ai:claude
#[test]
fn task_4331_growth_probe_reads_one_opened_filesystem() {
    // Filesystem 1 is a ZFS cache with 150 GiB free; 2 is ext4 with 80 GiB free.
    let (free, kind) = ([150 * GIB, 80 * GIB], [0x2fc12fc1, 0xef53]);
    let mounted = Cell::new(1usize);
    let read = |by_path: bool| {
        mounted.set(1);
        let fs = |handle: &usize| if by_path { mounted.get() } else { *handle } - 1;
        growth_stats_from(
            || Some(mounted.get()),
            |h| Some((fs(h) as u64 + 1, mounted.set(2)).0), // unmounted after this read
            |h| Some((200 * GIB, free[fs(h)])),
            |h| Some(kind[fs(h)]),
        )
        .map(|s| (s.dev, s.total, s.avail))
    };
    let (one, mixed) = ((1, 0, 150 * GIB), (1, 200 * GIB, 80 * GIB));
    assert_eq!((read(false), read(true)), (Some(one), Some(mixed)));
    assert_eq!(
        growth_stats_from(|| None::<u8>, |_| Some(1), |_| None, |_| None),
        None
    );
}

#[test]
fn task_4331_growth_fs_stats_reads_a_real_directory_only() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let stats = growth_fs_stats(tmp.path()).expect("an open directory reads");
    assert_eq!(stats.dev, std::fs::metadata(tmp.path()).unwrap().dev());
    assert!(stats.avail > 0);
    let file = tmp.path().join("file");
    std::fs::write(&file, b"").unwrap();
    assert_eq!(
        (
            growth_fs_stats(&file),
            growth_fs_stats(&tmp.path().join("gone"))
        ),
        (None, None)
    );
}

// trace:TASK-4331 | ai:claude
#[test]
fn task_4331_growth_fs_stats_reads_an_execute_only_directory() {
    use std::os::unix::fs::DirBuilderExt;
    // Root bypasses the read-permission check this test needs.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("search-only");
    // A search-only directory: a permission fixture, not an executable file.
    std::fs::DirBuilder::new().mode(0o111).create(&dir).unwrap();
    let stats = growth_fs_stats(&dir);
    // Removing the empty directory needs only the parent's permissions.
    std::fs::remove_dir(&dir).unwrap();
    assert!(stats.is_some(), "an execute-only directory still samples");
}
