//! BUG-2705: a self-publishing (Claude) lane in a seat clone that exits
//! cleanly with its edits uncommitted gets the host post-exit commit before
//! its seat is published and before the fast gate requires a clean committed
//! seat. When the host does not commit, the lane says exactly why.
// trace:BUG-2705 | ai:claude

use super::seat_publish_tests::{
    bwrap_live_or_skip, git_ok, no_commit, opts, seat_with_publication_pending, seed_lane_spec,
    self_push_body, started_lane_configured, test_bundle, test_commit, RefusedLaunch,
    REFUSED_BRANCH, REFUSED_LEASE,
};
use super::tests::fixture;
use crate::headless_background::{OriginHead, SeatState};
use crate::ship_from_seat::{publication_lock, PostExitCommit};
use crate::standalone_implementer::{
    commit_leftovers, self_published_seat_exit, LaunchSeat, LeftoverCommit, Outcome, SeatExit,
};
use std::cell::{Cell, RefCell};
use std::path::Path;
include!("publication_lock.rs");

/// The seat as host git sees it. The production reader probes a recorded
/// clone through bwrap, which a unit test cannot rely on.
fn host_seat(origin: &Path, clone: &Path, branch: &str) -> SeatState {
    let head = git_ok(clone, &["rev-parse", "HEAD"]);
    let remote = crate::test_git::git_command()
        .arg("-C")
        .arg(origin)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .output()
        .unwrap();
    let origin = if remote.status.success() {
        OriginHead::At(String::from_utf8_lossy(&remote.stdout).trim().to_string())
    } else {
        OriginHead::Absent
    };
    let pushed = matches!(&origin, OriginHead::At(at) if *at == head);
    let status = git_ok(clone, &["status", "--porcelain"]);
    SeatState {
        head: Some(head),
        origin,
        uncommitted: Some(status.lines().filter(|l| !l.trim().is_empty()).count()),
        head_has_unpushed: Some(!pushed),
    }
}

/// Helper level: [`self_published_seat_exit`] with injected effects commits
/// the leftovers as a `[AI:claude]` commit and publishes it. The production
/// wiring and the real gate are covered by the `bug_2705_real_lane_*` tests
/// below.
#[test]
fn bug_2705_claude_seat_clone_leftovers_are_committed_published_and_gated() {
    let fx = fixture();
    let branch = "claude-rework";
    let clone = seat_with_publication_pending(&fx, "leftover", "c0ffee270501", branch);
    let launch = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_ne!(git_ok(&clone, &["status", "--porcelain"]), "");
    let launch_pr = (9, Some(launch.clone()));
    let launch_seat = LaunchSeat {
        pr: Some(&launch_pr),
        head: Some(&launch),
    };
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let published = Cell::new(false);
    let (outcome, note) = self_published_seat_exit(
        // A rework round: the PR is still at the launch head.
        Outcome::PrOpened {
            pr: 9,
            head: Some(launch.clone()),
        },
        true,
        &launch_seat,
        &SeatExit {
            read_seat: &|| host_seat(&fx.origin, &clone, branch),
            post_exit: &|| {
                crate::ship_from_seat::post_exit_commit_as(
                    &fx.main,
                    &clone,
                    "BUG-1",
                    "lane-2705",
                    true,
                    Some("claude"),
                    false,
                    &test_commit,
                )
            },
            publish: &|| {
                published.set(true);
                crate::ship_from_seat::run_from(
                    &fx.main,
                    opts(&clone, false, false),
                    &crate::ship_from_seat::Deps {
                        bundle: &test_bundle,
                        commit: &no_commit,
                        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
                        after_open: &|_, _| {},
                    },
                )
            },
            republished: &|| Outcome::PrOpened {
                pr: 77,
                head: Some(git_ok(
                    &fx.origin,
                    &["rev-parse", &format!("refs/heads/{branch}")],
                )),
            },
            no_change: &|outcome| Ok(outcome),
        },
    )
    .unwrap();

    assert_eq!(note, None, "a committed seat leaves no unresolved reason");
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_ne!(tip, launch, "the host made no commit");
    assert_eq!(git_ok(&clone, &["status", "--porcelain"]), "");
    let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
    assert!(subject.starts_with("[AI:claude] "), "{subject}");
    assert!(subject.ends_with("(BUG-1)"), "{subject}");
    assert!(published.get(), "the committed seat was not published");
    assert_eq!(
        git_ok(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]),
        tip
    );
    assert_eq!(
        outcome,
        Outcome::PrOpened {
            pr: 77,
            head: Some(tip.clone())
        }
    );
    assert_eq!(forge.opened.lock().unwrap().len(), 1);

    // The pushed fast gate now binds to the committed, published head and
    // runs, instead of refusing a dirty seat.
    let gated = RefCell::new(None);
    let (head, marker, _) = crate::lane_fast_gate::pushed_head_attempt(
        &host_seat(&fx.origin, &clone, branch).head.unwrap(),
        &tip,
        || {
            *gated.borrow_mut() = Some(git_ok(&clone, &["rev-parse", "HEAD"]));
            Ok((tip.clone(), "pass".into(), String::new()))
        },
    )
    .unwrap();
    assert_eq!(gated.into_inner().as_deref(), Some(tip.as_str()));
    assert_eq!((head.as_str(), marker.as_str()), (tip.as_str(), "pass"));
}

/// A failed exit's salvage commit is tagged with the lane's own vendor and
/// keeps its `(Refs SPEC)` trailer.
#[test]
fn bug_2705_post_exit_salvage_is_tagged_with_the_lanes_vendor() {
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "salvage2705", "c0ffee270502", "salvage-2705");
    let outcome = crate::ship_from_seat::post_exit_commit_as(
        &fx.main,
        &clone,
        "BUG-1",
        "lane-2705",
        false,
        Some("claude"),
        false,
        &test_commit,
    );
    assert!(
        matches!(outcome, PostExitCommit::Committed(_)),
        "{outcome:?}"
    );
    let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
    assert!(
        subject.starts_with("[AI:claude] chore(seat): salvage work "),
        "{subject}"
    );
    assert!(subject.ends_with("(Refs BUG-1)"), "{subject}");
}

const LAUNCH: &str = "1111111111111111111111111111111111111111";
const WORK: &str = "2222222222222222222222222222222222222222";

fn seat(head: &str, origin: OriginHead, uncommitted: Option<usize>) -> SeatState {
    SeatState {
        head: Some(head.into()),
        origin,
        uncommitted,
        head_has_unpushed: Some(true),
    }
}

/// Each case that leaves the edits alone says why; none runs the commit.
#[test]
fn bug_2705_leftovers_the_host_does_not_commit_carry_their_reason() {
    let never = || -> PostExitCommit { panic!("the host commit ran although it was due to skip") };
    let dirty = seat(LAUNCH, OriginHead::At(LAUNCH.into()), Some(2));
    let pushed_dirty = seat(WORK, OriginHead::At(WORK.into()), Some(2));
    for (outcome, success, state, why) in [
        (Outcome::NoPr, false, &dirty, "the lane exited non-zero"),
        (
            Outcome::NoPr,
            true,
            &pushed_dirty,
            "already published this round",
        ),
        (
            Outcome::NoPr,
            true,
            &seat(LAUNCH, OriginHead::Unknown, None),
            "could not be read",
        ),
    ] {
        let result = commit_leftovers(&outcome, success, state, Some(LAUNCH), never);
        let reason = result.unresolved().expect("a skipped commit has a reason");
        assert!(
            reason.starts_with("host post-exit commit skipped: "),
            "{reason}"
        );
        assert!(reason.contains(why), "{reason}");
    }
    for outcome in [
        Outcome::Punted {
            reason: "blocked".into(),
        },
        Outcome::Held { branch: "b".into() },
        Outcome::NoChange,
    ] {
        assert_eq!(
            commit_leftovers(&outcome, true, &dirty, Some(LAUNCH), never),
            LeftoverCommit::NotNeeded
        );
    }
    let clean = seat(LAUNCH, OriginHead::At(LAUNCH.into()), Some(0));
    assert_eq!(
        commit_leftovers(&Outcome::NoPr, true, &clean, Some(LAUNCH), never),
        LeftoverCommit::NotNeeded
    );
}

/// A refused host commit leaves the seat unpublished and its reason (the
/// git/preflight error) reaches the exit, instead of a bare gate refusal.
#[test]
fn bug_2705_failed_host_commit_reason_reaches_the_exit() {
    let dirty = seat(LAUNCH, OriginHead::At(LAUNCH.into()), Some(1));
    let launch_seat = LaunchSeat {
        pr: None,
        head: Some(LAUNCH),
    };
    let (outcome, note) = self_published_seat_exit(
        Outcome::NoPr,
        true,
        &launch_seat,
        &SeatExit {
            read_seat: &|| dirty.clone(),
            post_exit: &|| PostExitCommit::Failed("index.lock exists\nretry later".into()),
            publish: &|| panic!("a dirty seat must not be published"),
            republished: &|| panic!("nothing was published"),
            no_change: &|_| panic!("a dirty seat is never no-change"),
        },
    )
    .unwrap();
    assert_eq!(outcome, Outcome::NoPr);
    assert_eq!(
        note.as_deref(),
        Some("host post-exit commit failed: index.lock exists retry later")
    );
}

// ── Through the real lane exit driver ─────────────────────────────────────
//
// Each case below runs `standalone_implementer::run_for_test`, the runner
// `aida queue work` launches, against a leased seat clone and a mock Claude
// child: the host's own seat exit, post-exit commit, publication and pushed
// fast gate run as in production.

/// The child's uncommitted edit, which the configured fast check looks for in
/// the tree it is handed.
const LEFTOVER: &str = "leftover-2705.txt";

/// Trusted default-branch config: a forge-less publication and a fast check
/// that passes only when the child's edit is in the seat tree.
fn gate_config(forge: &str) -> String {
    format!(
        "\n[forge]\nprovider = \"{forge}\"\n\n[validation]\nfast_check = \
         \"grep -qx child-edit {LEFTOVER} && echo gate-saw-committed-tree\"\n"
    )
}

/// The mock child's shell: leave `LEFTOVER` uncommitted, then `extra`.
fn leave_edit(clone: &Path, extra: &str) -> String {
    format!(
        "cd '{}' && printf 'child-edit\\n' > {LEFTOVER}\n{extra}",
        clone.display()
    )
}

/// Run the lane through the real runner; its result and emitted lines.
fn run_lane(lane: &RefusedLaunch) -> (anyhow::Result<()>, Vec<String>) {
    run_lane_as(lane, crate::session::HeadlessVendor::Claude, false, None)
}

fn run_lane_as(
    lane: &RefusedLaunch,
    vendor: crate::session::HeadlessVendor,
    contained: bool,
    on_started: Option<&dyn Fn()>,
) -> (anyhow::Result<()>, Vec<String>) {
    let grant = crate::gate::seat_authority::HeadlessChildGrant::Baseline {
        cause: "test".into(),
    };
    crate::lane_result::take_emitted_lines();
    let result = crate::standalone_implementer::run_recorded(
        crate::standalone_implementer::Launch {
            project_root: &lane.fx.main,
            vendor,
            prompt: "go",
            session_id: "019e0000-0000-7000-8000-000000002705",
            spec: "BUG-1",
            lease_id: REFUSED_LEASE,
            branch: REFUSED_BRANCH,
            contained,
            child_grant: &grant,
            host_main: Some(&lane.fx.main),
            no_publish: on_started.is_some(),
        },
        crate::lane_admission::Startup::reserve_pickup().unwrap(),
        None,
        on_started,
        None,
    );
    (result, crate::lane_result::take_emitted_lines())
}

/// The finished lane-result receipts the host persisted for this lane.
fn lane_receipts(main: &Path) -> Vec<serde_json::Value> {
    let dir = crate::main_worktree_root_from(main).join(".aida/lane-results");
    std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .map(|e| serde_json::from_slice(&std::fs::read(e.path()).unwrap()).unwrap())
                .filter(|r: &serde_json::Value| !r["result"].is_null())
                .collect()
        })
        .unwrap_or_default()
}

/// The one finished receipt's result kind and detail.
fn finished(main: &Path) -> (String, String) {
    let receipts = lane_receipts(main);
    let [receipt] = receipts.as_slice() else {
        panic!("expected one finished lane receipt, got {receipts:?}");
    };
    (
        receipt["result"].as_str().unwrap_or_default().to_owned(),
        receipt["detail"].as_str().unwrap_or_default().to_owned(),
    )
}

/// Run `f` with the mock forge reporting PR `pr` at origin's branch tip.
fn with_pr_at_origin<T>(lane: &RefusedLaunch, pr: u64, f: impl FnOnce() -> T) -> T {
    crate::standalone_implementer::TEST_PR_AT_ORIGIN
        .with(|p| *p.borrow_mut() = Some((pr, lane.fx.origin.clone())));
    let out = f();
    crate::standalone_implementer::TEST_PR_AT_ORIGIN.with(|p| *p.borrow_mut() = None);
    out
}

// trace:BUG-3019 | ai:codex
#[test]
fn bug_3019_real_lane_prints_undeclared_last_message() {
    if !bwrap_live_or_skip() {
        return;
    }
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected = "Last message of the lane: \"Stopped.\" (newest log: ";
        assert!(stderr.contains(expected), "{stderr}");
        return;
    }
    let lane = started_lane_configured(
        true,
        "\n[contained.vendors]\ncodex = \"native\"\n",
        |_, clone| {
            leave_edit(
                clone,
                r#"echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Stopped."}}'
echo '{"type":"turn.completed"}'"#,
            )
        },
        |fx, _| {
            seed_lane_spec(fx, aida_core::RequirementStatus::InProgress);
            Vec::new()
        },
    );
    crate::lane_fast_gate::take_last_messages();
    let outcome = run_lane_as(&lane, crate::session::HeadlessVendor::Codex, true, None);
    let messages = crate::lane_fast_gate::take_last_messages();
    assert_eq!(messages.len(), 1, "{outcome:?} {messages:?}");
}

/// BUG-2705 AC1/AC3: a Claude lane on a seat clone exits 0 with its edits
/// uncommitted. The host commits them, publishes that head, and the
/// configured fast check runs on the committed tree (it finds the child's
/// edit; the gate snapshot refuses a dirty seat, so a pass means the host
/// commit ran first) and is bound to the published head; the lane's receipt
/// records the new head as pushed.
#[cfg(unix)]
#[test]
fn bug_2705_real_lane_exit_commits_leftovers_gates_the_committed_tree_and_publishes() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    let lane = started_lane_configured(
        true,
        &gate_config("pure-git"),
        |_, clone| leave_edit(clone, ""),
        |fx, _| {
            seed_lane_spec(fx, aida_core::RequirementStatus::InProgress);
            Vec::new()
        },
    );
    let launch = git_ok(&lane.clone, &["rev-parse", "HEAD"]);
    let (result, lines) = with_pr_at_origin(&lane, 7, || run_lane(&lane));

    let tip = git_ok(&lane.clone, &["rev-parse", "HEAD"]);
    assert_ne!(tip, launch, "the host made no commit: {result:?} {lines:?}");
    assert_eq!(git_ok(&lane.clone, &["status", "--porcelain"]), "");
    let subject = git_ok(&lane.clone, &["log", "-1", "--format=%s"]);
    assert!(subject.starts_with("[AI:claude] "), "{subject}");
    assert!(subject.contains("BUG-1)"), "{subject}");
    assert_eq!(
        git_ok(&lane.clone, &["show", &format!("{tip}:{LEFTOVER}")]),
        "child-edit"
    );
    assert_eq!(
        git_ok(
            &lane.fx.origin,
            &["rev-parse", &format!("refs/heads/{REFUSED_BRANCH}")]
        ),
        tip,
        "the committed head was not published"
    );
    assert_eq!(
        crate::lane_fast_gate::marker(&lane.fx.main, REFUSED_BRANCH),
        "pass",
        "{lines:?}"
    );
    // The lane's one result line binds the gate's pass to the committed,
    // published head.
    assert!(
        lines.iter().any(|l| l.starts_with("implementer: pushed ")
            && l.contains(&format!(" head={tip} "))
            && l.contains(" fast_gate=pass")),
        "{lines:?}"
    );
    assert_eq!(finished(&lane.fx.main).0, "pushed", "{result:?} {lines:?}");
}

/// The child leaves a held `index.lock` in its seat, so git refuses the host
/// post-exit commit.
const LOCK_INDEX: &str = ": > .git/index.lock";

/// BUG-2705 AC1: the host commit is refused (a held index lock) and the old
/// PR head is still blocked (conflicting), so the lane is routed as an empty
/// rework. The git refusal and the gate's dirty-seat reason reach the lane's
/// persisted result record, not only stderr.
#[cfg(unix)]
#[test]
fn bug_2705_real_lane_refused_commit_with_blocked_pr_records_both_reasons() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    let lane = started_lane_configured(
        false,
        &gate_config("github"),
        |_, clone| leave_edit(clone, LOCK_INDEX),
        |fx, clone| {
            seed_lane_spec(fx, aida_core::RequirementStatus::InProgress);
            // The forge still has the launch head, conflicting, unchecked.
            let head = git_ok(clone, &["rev-parse", "HEAD"]);
            let bin = fx.root.join("gh-bin");
            std::fs::create_dir_all(&bin).unwrap();
            crate::test_exec::write_executable(
                &bin.join("gh"),
                format!(
                    "#!/bin/sh\ncase \"$2\" in\n\
                     view) printf '%s' '{{\"state\":\"OPEN\",\"headRefOid\":\"{head}\",\"mergeable\":\"CONFLICTING\"}}' ;;\n\
                     checks) echo 'no checks reported on the rework branch' >&2; exit 1 ;;\n\
                     *) exit 1 ;;\nesac\n"
                ),
            );
            vec![
                (
                    "PATH",
                    Some(format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display())),
                ),
                ("AIDA_USER", Some("queue-fixture-user".into())),
            ]
        },
    );
    let head = git_ok(&lane.clone, &["rev-parse", "HEAD"]);
    crate::standalone_implementer::TEST_PR.with(|p| *p.borrow_mut() = Some(Some((7, Some(head)))));
    let (result, lines) = run_lane(&lane);
    crate::standalone_implementer::TEST_PR.with(|p| *p.borrow_mut() = None);

    let error = result.expect_err("an empty rework is not a success");
    assert_eq!(
        crate::exit_code_for_error(&error),
        crate::standalone_implementer::EMPTY_REWORK_EXIT_CODE,
        "{error:#} {lines:?}"
    );
    let (kind, detail) = finished(&lane.fx.main);
    assert_eq!(kind, "no-change-with-reason", "{detail}");
    assert!(
        detail.contains("host post-exit commit failed") && detail.contains("index.lock"),
        "the refused commit's git error is missing from the record: {detail}"
    );
    assert!(
        detail.contains("fast gate: fast gate needs a clean committed seat")
            && detail.contains(LEFTOVER),
        "the gate's dirty-seat reason is missing from the record: {detail}"
    );
}

/// BUG-2705 AC1: a lane that pushed its own head and then left edits gets no
/// host commit (it already published this round); its pushed record still
/// says why the seat stayed dirty and why the gate could not run.
#[cfg(unix)]
#[test]
fn bug_2705_real_lane_pushed_then_dirty_records_the_skip_reason() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    let lane = started_lane_configured(
        false,
        &gate_config("pure-git"),
        |_, clone| {
            format!(
                "{}\n{}",
                self_push_body(clone, "[AI:claude] fix: complete (BUG-1)"),
                leave_edit(clone, "")
            )
        },
        |fx, _| {
            seed_lane_spec(fx, aida_core::RequirementStatus::InProgress);
            Vec::new()
        },
    );
    let (result, lines) = with_pr_at_origin(&lane, 7, || run_lane(&lane));
    assert_ne!(
        git_ok(&lane.clone, &["status", "--porcelain"]),
        "",
        "the host must not commit after the lane's own publication"
    );
    let (kind, detail) = finished(&lane.fx.main);
    assert_eq!(kind, "pushed", "{result:?} {lines:?} {detail}");
    assert!(
        detail.contains("host post-exit commit skipped: the lane already published this round"),
        "{detail}"
    );
    assert!(
        detail.contains("fast gate: fast gate needs a clean committed seat"),
        "{detail}"
    );
}

// trace:BUG-3105 | ai:codex
#[test]
fn bug_3105_keeps_work() {
    use crate::session::HeadlessVendor::{Claude, Codex};
    use aida_core::RequirementStatus::{Approved, NeedsAttention};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (vendor, commit, exit, change) in [
        (Codex, false, 0, false),
        (Claude, true, 0, false),
        (Claude, true, 17, false),
        (Claude, false, 0, true),
    ] {
        let lane = started_lane_configured(
            false,
            "\n[forge]\nprovider = \"pure-git\"\n[contained.vendors]\ncodex = \"native\"\n",
            |_, clone| {
                let extra = if commit {
                    "git -c maintenance.auto=false -c gc.auto=0 add -A && git -c maintenance.auto=false -c gc.auto=0 -c core.hooksPath=/dev/null -c user.name=Lane -c user.email=lane@example.com commit -qm 'proof (BUG-1)'"
                } else {
                    ""
                };
                leave_edit(clone, &format!("{extra}\nexit {exit}"))
            },
            |fx, _| {
                seed_lane_spec(fx, Approved);
                Vec::new()
            },
        );
        let head = || git_ok(&lane.clone, &["rev-parse", "HEAD"]);
        let refs = || git_ok(&lane.fx.origin, &["show-ref"]);
        let before = (head(), refs());
        let ship = || crate::ship_from_seat::run_at(&lane.fx.main, opts(&lane.clone, false, false));
        let started = || {
            assert_eq!(
                ship().unwrap_err().to_string(),
                "This lane is running with --no-publish, so publication is refused."
            );
            if change {
                crate::lane_recovery::storage_for(&lane.fx.main)
                    .unwrap()
                    .update_atomically(|s| {
                        s.get_requirement_by_spec_id_mut("BUG-1").unwrap().status = NeedsAttention
                    })
                    .unwrap();
            }
        };
        let (result, lines) = run_lane_as(&lane, vendor, vendor == Codex, Some(&started));
        if exit == 0 {
            result.unwrap();
            assert_eq!(finished(&lane.fx.main).1, "kept, not published");
            let expected = format!(
                "implementer: kept reason=no-publish uncommitted={} commits={} seat={}",
                usize::from(!commit),
                usize::from(commit),
                lane.clone.display()
            );
            assert_eq!(lines, [expected]);
        } else {
            assert_eq!(crate::exit_code_for_error(&result.unwrap_err()), exit);
        }
        let status = super::seat_publish_tests::lane_bug_1_status(&lane.fx);
        assert_eq!(status, if change { NeedsAttention } else { Approved });
        assert_eq!(refs(), before.1);
        assert_eq!(head() != before.0, commit);
        assert!(lane.clone.join(LEFTOVER).is_file());
        assert!(!lane.fx.main.join(".aida/fast-gates").exists());
        if commit && exit == 0 {
            ship().unwrap();
        }
    }
}

// trace:BUG-3105 | ai:codex
#[test]
fn bug_3105_veto_and_unknown_counts() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (body, code, kind) in [
        (
            r#"echo '{"spec":"BUG-1","category":"design-fork","detail":"choose"}' > "$AIDA_PUNT_SIGNAL_FILE""#,
            32,
            "punted",
        ),
        (
            r#"echo '{"spec":"BUG-1","branch":"proof"}' > "$AIDA_HOLD_SIGNAL_FILE""#,
            33,
            "held",
        ),
        (
            r#"printf '[submodule "lib"]\npath = lib\n' > .gitmodules
exit 19"#,
            19,
            "failed-after-start",
        ),
    ] {
        let lane = started_lane_configured(
            false,
            "\n[forge]\nprovider = \"pure-git\"\n",
            |_, clone| leave_edit(clone, body),
            |fx, _| {
                seed_lane_spec(fx, aida_core::RequirementStatus::Approved);
                Vec::new()
            },
        );
        let state = || {
            (
                git_ok(&lane.clone, &["rev-parse", "HEAD"]),
                git_ok(&lane.fx.origin, &["show-ref"]),
            )
        };
        let before = state();
        let (result, lines) = run_lane_as(
            &lane,
            crate::session::HeadlessVendor::Claude,
            false,
            Some(&|| {}),
        );
        let err = result.unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), code, "{err:#}");
        assert_eq!(finished(&lane.fx.main).0, kind);
        assert_eq!(lane_receipts(&lane.fx.main)[0]["untested"], true);
        assert_eq!(lines.len(), 1);
        if code == 19 {
            assert_eq!(lines[0], format!("implementer: kept reason=no-publish uncommitted=unknown commits=unknown seat={}", lane.clone.display()));
        } else {
            assert!(
                lines[0].starts_with(&format!("implementer: {kind} ")),
                "{lines:?}"
            );
        }
        assert_eq!(state(), before);
    }
}

// trace:BUG-3105 | ai:codex
#[test]
fn bug_3105_native_declaration() {
    let fx = fixture();
    let lease = "c0ffee310501";
    let tree = seat_with_publication_pending(&fx, "proof", lease, "pending");
    crate::native_publication::prepare(&fx.main, &tree).unwrap();
    let lock = crate::ship_from_seat::publication_lock(&fx.main, lease, true).unwrap();
    let declare = || {
        crate::native_publication::declare(
            &tree,
            Some("BUG-1"),
            "[AI:codex] test(queue): proof (BUG-1)",
            false,
            false,
        )
    };
    let refs = || {
        (
            git_ok(&tree, &["rev-parse", "HEAD"]),
            git_ok(&fx.origin, &["show-ref"]),
        )
    };
    let before = refs();
    assert!(declare().unwrap_err().to_string().contains("--no-publish"));
    assert!(!tree.join(".aida/native-publication.json").exists());
    assert_eq!(refs(), before);
    drop(lock);
    let path = crate::lease_path(&fx.main, lease).with_extension("no-publish.lock");
    wait_for_free_lock(&path, None);
    declare().unwrap();
    assert!(tree.join(".aida/native-publication.json").is_file());
}

// trace:BUG-3109 | ai:codex
mod bug_3109 {
    use super::*;
    use crate::{lane_fast_gate as gate, native_publication as intent, ship_from_seat as ship};
    use std::fs;

    const NOTICE: &str = "The lane ended without committing these files; the host committed them. The lane did not say that the work is finished. Check it before you mark this ready.";
    const MARKER: &str = "Host-Commit: leftovers";
    const SUBJECT: &str = "fix: lane work (BUG-1)";
    const VENDOR_COMMIT: &str = "git -c maintenance.auto=false -c gc.auto=0 add -A &&
        git -c maintenance.auto=false -c gc.auto=0 -c core.hooksPath=/dev/null -c user.name=Lane -c user.email=lane@example.com commit -qm 'fix: lane work (BUG-1)'";

    fn lane(extra: &str, repair: bool, provider: &str) -> RefusedLaunch {
        let mut config = format!("\n[forge]\nprovider = \"{provider}\"\n");
        if repair {
            config.push_str("[validation]\nfast_check = \"test -f repaired\"\n");
        }
        started_lane_configured(
            false,
            &config,
            |_, clone| leave_edit(clone, extra),
            |fx, _| {
                seed_lane_spec(fx, aida_core::RequirementStatus::InProgress);
                crate::test_exec::write_executable(
                    &fx.root
                        .join(if provider == "github" { "gh" } else { "glab" }),
                    r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1 $2" in
  '--version ') echo 'gh version 2.0.0' ;;
  'pr list') if test -f existing; then cat existing; fi ;;
  'api -X') printf 'HTTP/1.1 200 OK\n\n[]' ;;
  'pr create'|'mr create')
    kind=$1
    echo attempt >> attempts
    if test -f fail; then rm fail; exit 1; fi
    while test "$#" -gt 0; do
      case "$1" in
        --draft) touch draft ;;
        --title) shift; printf %s "$1" > title ;;
        --body|--description) shift; printf %s "$1" > body ;;
      esac
      shift
    done
    if test "$kind" = mr; then echo https://example.test/merge_requests/77; else echo https://example.test/pull/77; fi ;;
  *) exit 1 ;;
esac
"#,
                );
                vec![("PATH", Some(format!("{}:/usr/bin:/bin", fx.root.display())))]
            },
        )
    }

    fn vendor(lane: &RefusedLaunch) {
        let mut vendor = std::process::Command::new(lane.fx.root.join("mock-claude"));
        let output = vendor.current_dir(&lane.clone).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn host(lane: &RefusedLaunch) {
        vendor(lane);
        let result = ship::post_exit_commit(
            &lane.fx.main,
            &lane.clone,
            "BUG-1",
            REFUSED_LEASE,
            true,
            &test_commit,
        );
        assert!(matches!(result, PostExitCommit::Committed(_)), "{result:?}");
    }

    fn publish(lane: &RefusedLaunch) -> anyhow::Result<()> {
        ship::run_at(&lane.fx.main, opts(&lane.clone, false, false))
    }

    fn check(lane: &RefusedLaunch, draft: bool, body: &str) {
        check_prefix(lane, draft, if draft { NOTICE } else { body });
    }

    fn check_prefix(lane: &RefusedLaunch, draft: bool, prefix: &str) {
        let root = &lane.fx.root;
        let title = fs::read_to_string(root.join("title")).unwrap();
        assert_eq!(title, git_ok(&lane.clone, &["log", "-1", "--format=%s"]));
        assert!(title.ends_with("(BUG-1)"), "{title}");
        assert_eq!(root.join("draft").is_file(), draft);
        let note = "Published from seat `aida-seat-aida-early-refusal` with `aida ship --from-seat`: bundled inside the seat sandbox, verified and pushed by the host; no seat hook ran.";
        // A notice stands above the lane's marks, the lane's text between them.
        // trace:BUG-3151 | ai:claude
        let marked = |text| crate::lane_text::replace("", text, false).unwrap();
        let expected = if draft {
            format!("{prefix}\n\n{}\n\n{note}", marked(""))
        } else {
            format!("{}\n\n{note}", marked(prefix))
        };
        assert_eq!(fs::read_to_string(root.join("body")).unwrap(), expected);
    }

    fn marked(lane: &RefusedLaunch) {
        let message = git_ok(&lane.clone, &["log", "-1", "--format=%B"]);
        assert!(!message.contains(MARKER), "{message}");
        let id = git_ok(&lane.clone, &["rev-parse", "HEAD"]);
        assert!(crate::lane_job::results_dir(&lane.fx.main, "host-commits")
            .join(id)
            .is_file());
        assert_eq!(crate::extract_spec_ids_from_commit(&message), ["BUG-1"]);
    }

    #[test]
    fn bug_3109_a_seat_leftovers() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let lane = lane("", false, "github");
        git_ok(&lane.fx.main, &["config", "trailer.separators", "#"]);
        let (result, lines) = with_pr_at_origin(&lane, 77, || run_lane(&lane));
        marked(&lane);
        check(&lane, true, "");
        assert!(
            lines.contains(&format!("PR-77 is a draft. {NOTICE}")),
            "{result:?} {lines:?}"
        );
        use super::super::seat_publish_tests::lane_bug_1_status;
        assert_eq!(
            lane_bug_1_status(&lane.fx),
            aida_core::RequirementStatus::Done
        );
    }

    #[test]
    fn bug_3109_c_vendor_committed() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let lane = lane(VENDOR_COMMIT, false, "github");
        let _ = with_pr_at_origin(&lane, 77, || run_lane(&lane));
        assert_eq!(git_ok(&lane.clone, &["log", "-1", "--format=%B"]), SUBJECT);
        check(&lane, false, "");
    }

    fn native(body: Option<&str>, repair: bool) {
        let lane = lane("", repair, "github");
        let (main, tree) = (&lane.fx.main, &lane.clone);
        intent::prepare(main, tree).unwrap();
        vendor(&lane);
        if let Some(text) = body {
            let message = intent::join_message(SUBJECT, Some(text));
            intent::declare(tree, None, &message, false, false).unwrap();
        }
        let _reservation = gate::reserve(main, REFUSED_BRANCH).unwrap();
        gate::native(
            main,
            tree,
            "BUG-1",
            REFUSED_LEASE,
            REFUSED_BRANCH,
            true,
            &gate::LastMessage::uncaptured(&lane.fx.root.join("lane.jsonl")),
            |_| {
                assert!(repair);
                intent::prepare(main, tree)?;
                fs::write(tree.join("repaired"), "fixed")?;
                Ok(true)
            },
        )
        .unwrap();
        if body.is_some() {
            assert!(!crate::lane_job::results_dir(main, "host-commits").exists());
            if repair {
                assert_eq!(gate::marker(main, REFUSED_BRANCH), "pass");
                assert_eq!(git_ok(tree, &["show", "HEAD:repaired"]), "fixed");
            }
        } else {
            marked(&lane);
            assert!(crate::punt::signal_path(main, "BUG-1").exists());
            assert!(!lane.fx.root.join("attempts").exists());
            assert!(host_seat(&lane.fx.origin, tree, REFUSED_BRANCH)
                .head_has_unpushed
                .unwrap());
            use clap::Parser;
            let cli = crate::TEST_CLI
                .try_parse_from("aida edit BUG-1 --status approved".split(' '))
                .unwrap();
            crate::git_backend_cmd::handle_git_backend_command(
                &main.join(".aida-store"),
                &cli.command,
            )
            .unwrap();
        }
        publish(&lane).unwrap();
        check(&lane, body.is_none(), body.unwrap_or_default());
    }

    #[test]
    fn bug_3109_b_native_punt_then_manual() {
        if !crate::test_env::run_path_isolated_test() {
            native(None, false);
        }
    }

    #[test]
    fn bug_3109_b2_declared_before_repair() {
        if !crate::test_env::run_path_isolated_test() {
            native(Some(""), true);
        }
    }

    #[test]
    fn bug_3109_c_native_declared() {
        if !crate::test_env::run_path_isolated_test() {
            native(Some(""), false);
        }
    }

    #[test]
    fn bug_3109_d_retry() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let lane = lane("", false, "github");
        host(&lane);
        fs::write(lane.fx.root.join("fail"), "").unwrap();
        assert!(publish(&lane).is_err());
        assert!(
            host_seat(&lane.fx.origin, &lane.clone, REFUSED_BRANCH).head_has_unpushed
                == Some(false)
        );
        publish(&lane).unwrap();
        check(&lane, true, "");
    }

    #[test]
    fn bug_3109_e_newest_non_merge() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for merge in [false, true] {
            let lane = lane("", false, "gitlab");
            host(&lane);
            let tree = &lane.clone;
            if merge {
                let run = |dir: &Path, args: &[&str]| {
                    let result = crate::test_git::git_command()
                        .current_dir(dir)
                        .args(args)
                        .output()
                        .unwrap();
                    assert!(result.status.success(), "{result:?}");
                };
                run(
                    &lane.fx.main,
                    &["commit", "--allow-empty", "-qm", "advance main"],
                );
                run(&lane.fx.main, &["push", "origin", "main"]);
                run(tree, &["fetch", "origin", "main"]);
                run(tree, &["merge", "--no-ff", "-m", SUBJECT, "origin/main"]);
            } else {
                fs::write(tree.join("finished"), "done").unwrap();
                test_commit(&lane.fx.main, tree, REFUSED_BRANCH, SUBJECT).unwrap();
            }
            publish(&lane).unwrap();
            check(&lane, merge, "");
        }
    }

    #[test]
    fn bug_3109_f_mentions() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for body in [
            "The words Host-Commit: leftovers appear here.",
            "> Host-Commit: leftovers",
        ] {
            let lane = lane("", false, "github");
            vendor(&lane);
            test_commit(
                &lane.fx.main,
                &lane.clone,
                REFUSED_BRANCH,
                &format!("{SUBJECT}\n\n{body}"),
            )
            .unwrap();
            publish(&lane).unwrap();
            check(&lane, false, body);
        }
    }

    #[test]
    fn bug_3109_g_existing_request() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let lane = lane("", false, "github");
        host(&lane);
        let row = format!("77\t{SUBJECT}\thttps://example.test/pull/77\t{REFUSED_BRANCH}\tmain\n");
        fs::write(lane.fx.root.join("existing"), row).unwrap();
        publish(&lane).unwrap();
        assert!(!lane.fx.root.join("attempts").exists());
        assert_eq!(
            host_seat(&lane.fx.origin, &lane.clone, REFUSED_BRANCH).head_has_unpushed,
            Some(false)
        );
    }

    #[test]
    fn bug_3109_h_exact_marker() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        {
            let lane = lane(&format!("{VENDOR_COMMIT} -m '{MARKER}'"), false, "github");
            let _ = with_pr_at_origin(&lane, 77, || run_lane(&lane));
            check(&lane, false, MARKER);
        }
        native(Some(MARKER), false);
    }

    #[test]
    fn bug_3109_i_receipt_failure_stops_publication() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let lane = lane("", false, "github");
        let dir = crate::lane_job::results_dir(&lane.fx.main, "host-commits");
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::write(&dir, "blocked").unwrap();
        let reason = fs::create_dir_all(&dir).unwrap_err().to_string();
        let (result, lines) = with_pr_at_origin(&lane, 77, || run_lane(&lane));
        let id = git_ok(&lane.clone, &["rev-parse", "HEAD"]);
        assert!(result.is_err(), "{lines:?}");
        let (_, report) = finished(&lane.fx.main);
        for expected in [
            &id,
            &reason,
            "Nothing was published",
            "would look finished",
            "the lane did not declare the work finished",
        ] {
            assert!(report.contains(expected), "{report}");
        }
        assert!(!lane.fx.root.join("attempts").exists());
        assert_eq!(
            host_seat(&lane.fx.origin, &lane.clone, REFUSED_BRANCH).head_has_unpushed,
            Some(true)
        );
    }

    fn local_main_only(extra: &str, draft: bool) {
        let lane = lane(extra, false, "github");
        let main = &lane.fx.main;
        let pushed = crate::test_git::git_command()
            .current_dir(main)
            .args(["push", "origin", "main"])
            .output()
            .unwrap();
        assert!(pushed.status.success(), "{pushed:?}");
        assert_eq!(
            git_ok(main, &["rev-parse", "main"]),
            git_ok(&lane.fx.origin, &["rev-parse", "main"])
        );
        if draft {
            host(&lane);
        } else {
            vendor(&lane);
        }
        // Keep incidental fetches from restoring a tracking ref for main.
        git_ok(
            main,
            &[
                "config",
                "remote.origin.fetch",
                &format!("+refs/heads/{REFUSED_BRANCH}:refs/remotes/origin/{REFUSED_BRANCH}"),
            ],
        );
        for name in ["HEAD", "main", "master"] {
            let reference = format!("refs/remotes/origin/{name}");
            git_ok(main, &["update-ref", "--no-deref", "-d", &reference]);
        }
        assert!(git_ok(main, &["branch", "-r"]).is_empty());
        publish(&lane).unwrap();
        assert_eq!(
            git_ok(main, &["branch", "-r"]),
            format!("origin/{REFUSED_BRANCH}")
        );
        check(&lane, draft, "");
    }

    #[test]
    fn bug_3109_k_local_main_vendor_committed() {
        if !crate::test_env::run_path_isolated_test() {
            local_main_only(VENDOR_COMMIT, false);
        }
    }

    #[test]
    fn bug_3109_k_local_main_leftovers() {
        if !crate::test_env::run_path_isolated_test() {
            local_main_only("", true);
        }
    }

    #[test]
    fn bug_3109_l_unreadable_receipts_open_draft() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let lane = lane(VENDOR_COMMIT, false, "github");
        let dir = crate::lane_job::results_dir(&lane.fx.main, "host-commits");
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::write(&dir, "blocked").unwrap();
        let reason = dir.join("receipt").try_exists().unwrap_err();
        let (result, lines) = with_pr_at_origin(&lane, 77, || run_lane(&lane));
        assert!(
            lane.fx.root.join("attempts").is_file(),
            "{result:?} {lines:?}"
        );
        let notice = format!(
            "The host could not check whether the lane declared the work finished because it could not check .aida/lane-jobs/host-commits ({reason}). Check it before you mark this ready."
        );
        check_prefix(&lane, true, &notice);
        assert!(
            lines.contains(&format!("PR-77 is a draft. {notice}")),
            "{lines:?}"
        );
    }
}

// trace:BUG-3116 | ai:codex
#[test]
fn bug_3116_a_copy_of_the_lock_is_waited_for() {
    use std::process::{Command, Stdio};

    let root = tempfile::tempdir().unwrap();
    let lease = "c0ffee311601";
    let path = crate::lease_path(root.path(), lease).with_extension("no-publish.lock");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lock = publication_lock(root.path(), lease, true).unwrap().unwrap();
    std::thread::scope(|scope| {
        let (release, held) = std::sync::mpsc::channel();
        let mut child = Command::new("/bin/bash")
            .args(["-c", "read -t 60"])
            .stdin(Stdio::piped())
            .stdout(lock.try_clone().unwrap())
            .spawn()
            .unwrap();
        scope.spawn(move || {
            let _ = held.recv();
            child.wait().unwrap();
        });
        drop(lock);
        let publish = || publication_lock(root.path(), lease, false);
        assert!(publish().unwrap_err().to_string().contains("--no-publish"));
        wait_for_free_lock(&path, Some(release));
        assert!(publish().unwrap().is_some());
    });
}
