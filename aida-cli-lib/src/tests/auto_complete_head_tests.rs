use super::*;
use aida_core::RequirementStatus::*;

/// Only pre-implementation statuses are drivable by the orchestrator from
/// scratch — In Progress / Done are mid-flight, Completed / Rejected are
// terminal. trace:TASK-292 | ai:claude
#[test]
fn drivable_statuses_are_pre_implementation_only() {
    // A queued Draft is undisposed; dispatch must not become implicit approval.
    // trace:STORY-1353 | ai:codex
    assert!(!auto_complete_head_drivable(&Draft));
    assert!(auto_complete_head_drivable(&Approved));
    assert!(auto_complete_head_drivable(&Planned));
    assert!(!auto_complete_head_drivable(&InProgress));
    assert!(!auto_complete_head_drivable(&Done));
    assert!(!auto_complete_head_drivable(&Completed));
    assert!(!auto_complete_head_drivable(&Rejected));
}

/// The common case: the head is drivable, so it is picked with no skips.
#[test]
fn picks_drivable_head_with_no_skips() {
    let candidates = vec![
        ("TASK-1".to_string(), Approved),
        ("TASK-2".to_string(), Draft),
    ];
    let (spec, skipped) = pick_auto_complete_head(&candidates).expect("a drivable head");
    assert_eq!(spec, "TASK-1");
    assert!(skipped.is_empty());
}

/// Acceptance criterion: an in-flight head is skipped to the next eligible
/// item, and every skipped item is reported back to the caller so it can
// surface a note. trace:TASK-292 | ai:claude
#[test]
fn skips_in_flight_head_to_next_eligible() {
    let candidates = vec![
        ("TASK-1".to_string(), InProgress),
        ("TASK-2".to_string(), Done),
        ("TASK-3".to_string(), Approved),
    ];
    let (spec, skipped) = pick_auto_complete_head(&candidates).expect("a drivable item");
    assert_eq!(spec, "TASK-3");
    assert_eq!(
        skipped,
        vec![
            ("TASK-1".to_string(), InProgress),
            ("TASK-2".to_string(), Done),
        ]
    );
}

/// Acceptance criterion: a genuinely empty queue yields an empty skip
/// list — the caller renders "queue is empty … nothing to drive".
#[test]
fn empty_queue_yields_empty_skip_list() {
    let candidates: Vec<(String, RequirementStatus)> = Vec::new();
    let skipped = pick_auto_complete_head(&candidates).expect_err("no drivable item");
    assert!(skipped.is_empty());
}

/// A queue holding only in-flight / terminal items is not drivable: the
/// error carries every skipped item so the caller can name them — a
// distinct case from the empty queue. trace:TASK-292 | ai:claude
#[test]
fn all_in_flight_queue_is_not_drivable() {
    let candidates = vec![
        ("TASK-1".to_string(), InProgress),
        ("TASK-2".to_string(), Completed),
    ];
    let skipped = pick_auto_complete_head(&candidates).expect_err("nothing drivable");
    assert_eq!(
        skipped,
        vec![
            ("TASK-1".to_string(), InProgress),
            ("TASK-2".to_string(), Completed),
        ]
    );
}

/// BUG-1517: `--resume-dry-run` is a read-only preview (never re-enters the
/// drain), so it must succeed under a non-dispatching seat. A live
/// (non-dry-run) launch under that same seat must still be refused — pinning
/// both halves of the acceptance criteria so a fix that drops the gate
/// entirely (rather than exempting only the dry-run branch) fails.
// trace:BUG-1517 | ai:claude
#[test]
fn resume_dry_run_bypasses_dispatch_authority_but_live_dispatch_stays_gated() {
    // Non-advisor seat (no dispatch authority): dry-run is allowed.
    assert!(auto_complete_dispatch_authority_ok(true, false).is_ok());
    // Same seat, no dry-run: a real dispatch is still refused.
    assert!(auto_complete_dispatch_authority_ok(false, false).is_err());
    // Dispatch authority present: both succeed regardless of dry-run.
    assert!(auto_complete_dispatch_authority_ok(true, true).is_ok());
    assert!(auto_complete_dispatch_authority_ok(false, true).is_ok());
}

/// Every file under `root`, so a refusal can prove it changed nothing.
fn bug_2867_tree(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        out.push(entry.path());
        out.extend(bug_2867_tree(&entry.path()));
    }
    out.sort();
    out
}

/// BUG-2867 (a): a preview flag the chosen route does not honour is refused
/// with a line naming the flags, before any change to the project.
// trace:BUG-2867 | ai:claude
#[test]
fn bug_2867_unhonoured_preview_flags_are_refused_before_any_change() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let storage = crate::Storage::new(project.join(".aida-store"));
    let prev = crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
        project_root: project.clone(),
        stdin_is_terminal: false,
        stdout_is_terminal: false,
        stderr_is_terminal: false,
    }));
    let before = bug_2867_tree(tmp.path());
    for argv in [
        "aida queue work --auto-complete --resume-dry-run",
        "aida queue work TASK-1 --auto-complete --resume-dry-run",
        "aida queue work next3 --auto-complete=through-merge --resume-dry-run",
    ] {
        let cli = crate::TEST_CLI
            .try_parse_from(argv.split_whitespace())
            .unwrap();
        let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
        let store = storage.path().to_path_buf();
        let err = crate::queue_cmd::handle_queue_command(&args.inner, &storage, &store)
            .expect_err(argv)
            .to_string();
        for flag in ["--resume-dry-run", "--resume-drain", "--from-pr"] {
            assert!(err.contains(flag), "{argv}: {err}");
        }
        assert_eq!(
            bug_2867_tree(tmp.path()),
            before,
            "{argv} changed the project"
        );
    }
    crate::test_ambient::replace(prev);
    for (argv, flag) in [
        ("aida queue work --drain --no-launch", "--no-launch"),
        ("aida queue work --drain --list-sessions", "--list-sessions"),
        ("aida queue work TASK-1 --drain --no-launch", "--no-launch"),
        ("aida queue work --auto-complete --no-launch", "--no-launch"),
        (
            "aida queue work --auto-complete --list-sessions",
            "--list-sessions",
        ),
    ] {
        let err = crate::TEST_CLI
            .try_parse_from(argv.split_whitespace())
            .expect_err(argv)
            .to_string();
        let first = err.lines().next().unwrap_or_default();
        assert!(first.contains(flag), "{argv}: {err}");
        assert!(
            first.contains("--drain") || first.contains("--auto-complete"),
            "{argv}: {err}"
        );
    }
}

/// BUG-2867 (b)+(c): over every route, the read-only exemption holds for
/// exactly `--resume-drain` and `--from-pr` previews, and those two still
/// pass without dispatch authority.
// trace:BUG-2867 | ai:claude
#[test]
fn bug_2867_exemption_holds_for_exactly_the_two_preview_routes() {
    for (resume_drain, from_pr) in [(false, false), (true, false), (false, true)] {
        let live = resume_dry_run_preview_route(false, resume_drain, from_pr);
        assert_eq!(live, Ok(false), "a live drive is never exempt");
        let preview = resume_dry_run_preview_route(true, resume_drain, from_pr);
        if resume_drain || from_pr {
            assert_eq!(preview, Ok(true));
            assert!(auto_complete_dispatch_authority_ok(preview.unwrap(), false).is_ok());
        } else {
            assert!(preview.is_err(), "fresh/head/batch route must refuse");
        }
    }
    for argv in [
        "aida queue work --auto-complete --resume-drain --resume-dry-run",
        "aida queue work PR-7 --auto-complete --from-pr --resume-dry-run",
    ] {
        assert!(
            crate::TEST_CLI
                .try_parse_from(argv.split_whitespace())
                .is_ok(),
            "{argv}"
        );
    }
}
