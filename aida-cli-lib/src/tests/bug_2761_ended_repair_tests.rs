//! BUG-2761 slice 1: a repair round records its own end, and the next round
//! may then take its reservation over with an audited release of its merge.
//! trace:BUG-2761 | ai:claude

use super::seat_publish_tests::{git_ok, no_commit, opts, seat_with_commit, test_bundle};
use super::tests::{fixture, ref_exists, Fixture};
use crate::repair_journal::{EndResult, RepairEntry, RepairGuard, RepairKey, SpawnOutcome};
use std::path::{Path, PathBuf};

const HEAD: &str = "2761276127612761276127612761276127612761";
const BASE: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
const REFUSED: &str = "repair head already reserved";

fn entry(main: &Path, pr: u64, lane: &str, tree: &Path, head: &str, base: &str) -> RepairEntry {
    RepairEntry {
        key: RepairKey {
            repository: main.to_path_buf(),
            pr,
            original_head: head.into(),
        },
        dispatched_by: "test".into(),
        reserved_at: format!("2026-12-11T00:00:00Z-{lane}"),
        lane_id: lane.into(),
        tree_path: tree.to_path_buf(),
        branch: "feat".into(),
        base: base.into(),
        spawn: SpawnOutcome::Unknown,
        original_conflict_paths: vec!["README.md".into()],
        regeneration_success: None,
        regenerated_tree: None,
        snapshot_deferred: None,
        preparation_success: None,
        validation: None,
        refusal_notice: None,
        ended: None,
    }
}

fn journal(main: &Path) -> serde_json::Value {
    let bytes = std::fs::read(main.join(".aida/repair-journal.json")).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn lanes_and_ends(main: &Path) -> Vec<(String, Option<String>)> {
    journal(main)["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let end = e["ended"]["result"].as_str().map(str::to_owned);
            (e["lane_id"].as_str().unwrap().to_owned(), end)
        })
        .collect()
}

fn releases(main: &Path) -> Vec<serde_json::Value> {
    journal(main)["releases"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

struct Main {
    _tmp: tempfile::TempDir,
    main: PathBuf,
    old_tree: PathBuf,
    new_tree: PathBuf,
}

fn main_with_reserved_round() -> Main {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let main = root.join("main");
    std::fs::create_dir_all(&main).unwrap();
    let old_tree = root.join("old-seat");
    std::fs::create_dir_all(&old_tree).unwrap();
    let new_tree = root.join("new-seat");
    RepairGuard::lock(&main)
        .unwrap()
        .reserve(entry(&main, 7, "old-lane", &old_tree, HEAD, BASE))
        .unwrap();
    Main {
        _tmp: tmp,
        main,
        old_tree,
        new_tree,
    }
}

fn end_old(m: &Main, result: EndResult) {
    RepairGuard::mark_lane(&m.main, &m.old_tree, "feat", "old-lane", Some(result)).unwrap();
}

fn reserve_new(m: &Main) -> anyhow::Result<crate::repair_journal::AttemptReservation> {
    RepairGuard::lock(&m.main)?.reserve(entry(&m.main, 7, "new-lane", &m.new_tree, HEAD, BASE))
}

// b. A refused publication records the end; the next round takes over at
// once, with one release record carrying the old merge.
#[test]
fn bug_2761_refused_publication_ends_the_round_and_the_next_takes_over() {
    let fx = fixture();
    let lane = "c0ffee276101";
    let (clone, tip) = seat_with_commit(&fx, "ended", lane, "feat", "fix: seat change (BUG-1)");
    RepairGuard::lock(&fx.main)
        .unwrap()
        .reserve(entry(&fx.main, 7, lane, &clone, &tip, BASE))
        .unwrap();
    let result = crate::ship_from_seat::publish_queue_exit_recorded(
        &fx.main, &clone, "BUG-1", lane, true, false,
    );
    assert!(result.is_err(), "the fixture has no fast-gate receipt");
    assert_eq!(
        lanes_and_ends(&fx.main),
        [(lane.into(), Some("refused".into()))]
    );

    let next = fx.root.join("next-seat");
    RepairGuard::lock(&fx.main)
        .unwrap()
        .reserve(entry(&fx.main, 7, "next-lane", &next, &tip, BASE))
        .unwrap();
    assert_eq!(lanes_and_ends(&fx.main), [("next-lane".into(), None)]);
    let releases = releases(&fx.main);
    assert_eq!(releases.len(), 1, "{releases:?}");
    assert_eq!(releases[0]["reason"], "lane ended: refused");
    assert_eq!(releases[0]["id"], format!("pr-7-{tip}-{lane}"));
    assert_eq!(releases[0]["merge"]["head"], tip.as_str());
    assert_eq!(releases[0]["merge"]["base"], BASE);
    assert_eq!(releases[0]["merge"]["branch"], "feat");
    assert_eq!(releases[0]["uid"], unsafe { libc::geteuid() });
}

// c. Without `ended`, and in a journal written before the field existed, the
// head stays reserved as today.
#[test]
fn bug_2761_unended_and_old_journal_entries_stay_reserved() {
    let m = main_with_reserved_round();
    let text = std::fs::read_to_string(m.main.join(".aida/repair-journal.json")).unwrap();
    assert!(!text.contains("ended"), "{text}");
    let err = reserve_new(&m).unwrap_err().to_string();
    assert!(err.starts_with(REFUSED), "{err}");

    // A journal as an older host wrote it: compact, and no `ended` key.
    let old = journal(&m.main);
    assert!(old["entries"][0].get("ended").is_none());
    std::fs::write(
        m.main.join(".aida/repair-journal.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    let err = reserve_new(&m).unwrap_err().to_string();
    assert!(err.starts_with(REFUSED), "{err}");
    assert!(releases(&m.main).is_empty());
}

// d. A round that starts again on its entry clears the end first: an explicit
// resume (staged or already committed merge) and an adopting successor.
#[test]
fn bug_2761_resumed_or_adopted_round_keeps_its_reservation() {
    for committed in [false, true] {
        let m = main_with_reserved_round();
        if committed {
            let mut guard = RepairGuard::lock(&m.main).unwrap();
            let key = guard
                .for_tree(&m.old_tree, "feat", HEAD, BASE)
                .unwrap()
                .key
                .clone();
            guard.record_preparation(&key, true).unwrap();
            let tree = "7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e";
            guard.record_regenerated_tree(&key, tree, None).unwrap();
            guard
                .record_validation(&key, tree, &["true".into()], true, false)
                .unwrap();
        }
        end_old(&m, EndResult::Refused);
        RepairGuard::mark_lane(&m.main, &m.old_tree, "feat", "old-lane", None).unwrap();
        assert_eq!(lanes_and_ends(&m.main), [("old-lane".into(), None)]);
        let err = reserve_new(&m).unwrap_err().to_string();
        assert!(err.starts_with(REFUSED), "committed={committed}: {err}");
    }
    let m = main_with_reserved_round();
    end_old(&m, EndResult::Skipped);
    RepairGuard::lock(&m.main)
        .unwrap()
        .transfer_adopted_lane(&m.old_tree, "feat", "old-lane", "successor")
        .unwrap();
    assert_eq!(lanes_and_ends(&m.main), [("successor".into(), None)]);
    let err = reserve_new(&m).unwrap_err().to_string();
    assert!(err.starts_with(REFUSED), "{err}");
}

// e. Once taken over, the old lane can neither resume nor publish its merge.
#[test]
fn bug_2761_taken_over_round_cannot_resume_or_publish() {
    let m = main_with_reserved_round();
    end_old(&m, EndResult::Refused);
    reserve_new(&m).unwrap();
    let err = RepairGuard::mark_lane(&m.main, &m.old_tree, "feat", "old-lane", None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("taken over"), "{err}");
    let err = RepairGuard::lock(&m.main)
        .unwrap()
        .transfer_adopted_lane(&m.old_tree, "feat", "old-lane", "successor")
        .unwrap_err()
        .to_string();
    assert!(err.contains("taken over"), "{err}");
    let merge = ["7e7e".repeat(10), HEAD.into(), BASE.into()];
    let err = RepairGuard::lock(&m.main)
        .unwrap()
        .require_validated_merges("feat", &[merge])
        .unwrap_err();
    assert!(err
        .downcast_ref::<crate::repair_journal::UnvalidatedRepairPublication>()
        .is_some_and(|refusal| refusal.pr == 7));
    assert_eq!(lanes_and_ends(&m.main), [("new-lane".into(), None)]);
}

// g. Only this lane's entries are marked: another lane on the same branch
// keeps an unknown end.
#[test]
fn bug_2761_another_lanes_entry_on_the_same_branch_is_not_marked() {
    let m = main_with_reserved_round();
    let other = entry(&m.main, 8, "other-lane", &m.new_tree, BASE, HEAD);
    RepairGuard::lock(&m.main).unwrap().reserve(other).unwrap();
    end_old(&m, EndResult::Published);
    assert_eq!(
        lanes_and_ends(&m.main),
        [
            ("old-lane".into(), Some("published".into())),
            ("other-lane".into(), None)
        ]
    );
    let err = RepairGuard::lock(&m.main)
        .unwrap()
        .reserve(entry(&m.main, 8, "third", &m.old_tree, BASE, HEAD))
        .unwrap_err()
        .to_string();
    assert!(err.starts_with(REFUSED), "{err}");
}

// i. A takeover that rolls back restores the ended entry; a second takeover
// still works, adding a second identical release record.
#[test]
fn bug_2761_rolled_back_takeover_restores_the_ended_round() {
    let m = main_with_reserved_round();
    end_old(&m, EndResult::Refused);
    let attempt = reserve_new(&m).unwrap();
    assert!(RepairGuard::lock(&m.main)
        .unwrap()
        .roll_back_attempt(&attempt)
        .unwrap());
    assert_eq!(
        lanes_and_ends(&m.main),
        [("old-lane".into(), Some("refused".into()))]
    );
    reserve_new(&m).unwrap();
    assert_eq!(lanes_and_ends(&m.main), [("new-lane".into(), None)]);
    let releases = releases(&m.main);
    assert_eq!(releases.len(), 2, "{releases:?}");
    // The two records of one takeover differ only in their time.
    let timeless = |mut r: serde_json::Value| {
        r.as_object_mut().unwrap().remove("at");
        r
    };
    assert_eq!(timeless(releases[0].clone()), timeless(releases[1].clone()));
}

/// A seat whose branch carries a host-validated repair merge of `head` with
/// `base`; returns the clone and the merge commit.
fn validated_repair(fx: &Fixture, lane: &str) -> (PathBuf, String) {
    let (clone, head) = seat_with_commit(fx, "takeover", lane, "feat", "fix: seat change (BUG-1)");
    git_ok(&clone, &["checkout", "-qb", "side", "HEAD~1"]);
    std::fs::write(clone.join("base.txt"), "base\n").unwrap();
    git_ok(&clone, &["add", "base.txt"]);
    git_ok(
        &clone,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "base moved",
        ],
    );
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    git_ok(&clone, &["checkout", "-q", "feat"]);
    git_ok(
        &clone,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "core.hooksPath=/dev/null",
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "fix: repair merge (BUG-1)",
            "side",
        ],
    );
    let merge = git_ok(&clone, &["rev-parse", "HEAD"]);
    let tree = git_ok(&clone, &["rev-parse", "HEAD^{tree}"]);
    let mut guard = RepairGuard::lock(&fx.main).unwrap();
    let reserved = entry(&fx.main, 7, lane, &clone, &head, &base);
    let key = reserved.key.clone();
    guard.reserve(reserved).unwrap();
    guard.record_preparation(&key, true).unwrap();
    guard.record_regenerated_tree(&key, &tree, None).unwrap();
    guard
        .record_validation(&key, &tree, &["true".into()], true, false)
        .unwrap();
    (clone, merge)
}

struct Hook;
impl Hook {
    fn set(hook: impl Fn(&Path) + 'static) -> Self {
        crate::ship_from_seat::BEFORE_SECOND_JOURNAL_READ
            .with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Hook
    }
}
impl Drop for Hook {
    fn drop(&mut self) {
        crate::ship_from_seat::BEFORE_SECOND_JOURNAL_READ.with(|slot| *slot.borrow_mut() = None);
    }
}

fn publish(fx: &Fixture, clone: &Path) -> anyhow::Result<()> {
    crate::ship_from_seat::run_from(
        &fx.main,
        opts(clone, false, true),
        &crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| panic!("--no-pr must not open a PR"),
            after_open: &|_, _| {},
        },
    )
}

// f. A takeover between the first journal read and the push is refused by the
// second read, and nothing reaches origin.
#[test]
fn bug_2761_takeover_after_the_first_read_is_refused_before_the_push() {
    let fx = fixture();
    let lane = "c0ffee276102";
    let (clone, _) = validated_repair(&fx, lane);
    let ours = journal(&fx.main)["entries"][0].clone();
    let (tree, head, base) = (
        clone.clone(),
        ours["key"]["original_head"].as_str().unwrap().to_owned(),
        ours["base"].as_str().unwrap().to_owned(),
    );
    let next = fx.root.join("next-seat");
    let _hook = Hook::set(move |main| {
        RepairGuard::mark_lane(main, &tree, "feat", lane, Some(EndResult::Refused)).unwrap();
        RepairGuard::lock(main)
            .unwrap()
            .reserve(entry(main, 7, "next-lane", &next, &head, &base))
            .unwrap();
    });
    let err = publish(&fx, &clone).unwrap_err();
    assert!(
        err.downcast_ref::<crate::repair_journal::UnvalidatedRepairPublication>()
            .is_some(),
        "{err:#}"
    );
    assert!(!ref_exists(&fx.origin, "refs/heads/feat"));
    assert_eq!(releases(&fx.main).len(), 1);
}

// h. Against a real bare remote: when the other round pushed first, the late
// push is refused by the remote and the other round's commit stays.
#[test]
fn bug_2761_late_push_after_the_other_round_is_refused_by_the_remote() {
    let fx = fixture();
    let (clone, merge) = validated_repair(&fx, "c0ffee276103");
    let other = git_ok(
        &fx.main,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "other round",
        ],
    );
    let pushed = other.clone();
    let _hook = Hook::set(move |main| {
        git_ok(
            main,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "push",
                "-q",
                "origin",
                &format!("{pushed}:refs/heads/feat"),
            ],
        );
    });
    let err = format!("{:#}", publish(&fx, &clone).unwrap_err());
    assert!(err.contains("failed"), "{err}");
    assert_eq!(git_ok(&fx.origin, &["rev-parse", "refs/heads/feat"]), other);
    assert_ne!(other, merge);
}

/// Runs the real queue-resume path in `tree` under lease `lane` with a stub
/// vendor that copies the repair journal to `seen` when it starts.
fn queue_resume(fx: &Fixture, tree: &Path, lane: &str, seen: &Path) -> anyhow::Result<()> {
    let vendor = fx.root.join("vendor");
    let journal = fx.main.join(".aida/repair-journal.json");
    crate::test_exec::write_executable(
        &vendor,
        &format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\ncp '{}' '{}'\nexit 0\n",
            journal.display(),
            seen.display()
        ),
    );
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &fx.main,
        "advisor",
        &["implementer"],
        &[
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
            ("AIDA_AGENT_CMD", Some(vendor.to_str().unwrap())),
        ],
    );
    let _cwd = crate::session::contained_cwd_seam::pin(&fx.main);
    crate::queue_cmd::run_queue_resume_to_exit(
        Some(&fx.main),
        &crate::session::HeadlessResume {
            vendor: crate::session::HeadlessVendor::Claude,
            session_id: "test",
            resume_id: "test",
        },
        "go",
        &fx.root.join("log"),
        tree,
        &crate::headless_tee::TeeOptions {
            enabled: false,
            label: None,
        },
        false,
        "implementer",
        (&fx.main, "BUG-1", lane),
        false,
    )
    .map(|_| ())
}

// d2. The queue-resume call site clears the recorded end before the worker
// starts, so no other round can take the head over while it runs; a lane
// whose entry was already taken over is refused before any spawn.
// trace:BUG-2761 | ai:claude
#[test]
fn bug_2761_queue_resume_clears_the_end_before_the_worker_starts() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let lane = "c0ffee276104";
    // The lease supplies the branch; the round runs in main, where the
    // hermetic seat grant is minted (as in the STORY-2640 resume tests).
    let (_, tip) = seat_with_commit(&fx, "resumed", lane, "feat", "fix: seat change (BUG-1)");
    let tree = fx.main.clone();
    RepairGuard::lock(&fx.main)
        .unwrap()
        .reserve(entry(&fx.main, 7, lane, &tree, &tip, BASE))
        .unwrap();
    RepairGuard::mark_lane(&fx.main, &tree, "feat", lane, Some(EndResult::Refused)).unwrap();
    assert_eq!(
        lanes_and_ends(&fx.main),
        [(lane.into(), Some("refused".into()))]
    );

    let seen = fx.root.join("journal-at-spawn.json");
    // The publication after the stub exits is not under test here.
    let resumed = queue_resume(&fx, &tree, lane, &seen);
    let at_spawn = std::fs::read(&seen)
        .unwrap_or_else(|e| panic!("the worker was not spawned ({e}): {resumed:?}"));
    let at_spawn: serde_json::Value = serde_json::from_slice(&at_spawn).unwrap();
    assert!(
        at_spawn["entries"][0]["ended"].is_null(),
        "the end was still recorded when the worker started: {at_spawn}"
    );
    assert_eq!(at_spawn["entries"][0]["lane_id"], lane);

    // Taken over: end the round, let the next one reserve, then resume.
    let next = fx.root.join("next-seat");
    RepairGuard::mark_lane(&fx.main, &tree, "feat", lane, Some(EndResult::Refused)).unwrap();
    RepairGuard::lock(&fx.main)
        .unwrap()
        .reserve(entry(&fx.main, 7, "next-lane", &next, &tip, BASE))
        .unwrap();
    std::fs::remove_file(&seen).unwrap();
    let err = format!("{:#}", queue_resume(&fx, &tree, lane, &seen).unwrap_err());
    assert!(err.contains("taken over"), "{err}");
    assert!(!seen.exists(), "a taken-over lane spawned its worker");
    assert_eq!(lanes_and_ends(&fx.main), [("next-lane".into(), None)]);
}
