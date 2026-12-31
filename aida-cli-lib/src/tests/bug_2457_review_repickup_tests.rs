//! Next-head reviews must pass the real queue pickup a second time.
// trace:BUG-2457 | ai:codex
use super::tests::fixture;
use aida_core::db::DatabaseBackend as _;

// Keep the maintenance guard visible to the fixture ratchet in this file.
// trace:BUG-2457 | ai:codex
fn git_ok(repo: &std::path::Path, args: &[&str]) -> String {
    let output = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn queue_work(storage: &crate::Storage) -> anyhow::Result<()> {
    queue_work_launch(storage, true)
}

fn queue_work_launch(storage: &crate::Storage, no_launch: bool) -> anyhow::Result<()> {
    queue_work_launch_sync(storage, no_launch, true)
}

fn queue_work_launch_sync(
    storage: &crate::Storage,
    no_launch: bool,
    no_pull: bool,
) -> anyhow::Result<()> {
    queue_work_sync_force(storage, no_launch, no_pull, false)
}

fn queue_work_sync_force(
    storage: &crate::Storage,
    no_launch: bool,
    no_pull: bool,
    force_claim: bool,
) -> anyhow::Result<()> {
    crate::queue_cmd::handle_queue_work(
        storage,
        None,
        crate::test_env::HERMETIC_TEST_USER,
        Some(if no_launch { "PR-2457" } else { "STORY-2457" }),
        None,
        false,
        /* no_launch */ no_launch,
        crate::queue_cmd::QueueWorkRoleInput::direct(Some("reviewer")),
        no_pull,
        None,
        None,
        None,
        false,
        None,
        false,
        false,
        false,
        /* force_claim */ force_claim,
        None,
        false,
        false,
        None,
        "claude",
        false,
        crate::phase_driver::AutonomyMode::Default,
        None,
        false,
        false,
        false,
        (!no_launch).then_some(crate::complexity_calibration::ComplexityLevel::High),
        None,
        (!no_launch).then_some(crate::effort_calibration::EffortBucket::OneDay),
        false,
        false,
        false,
        false,
        None,
        /* over_wip */ false,
        None,
        None,
        false,
    )
}

fn review_story(main: &std::path::Path) -> (crate::Storage, impl Fn(aida_core::RequirementStatus)) {
    // Keep the trusted fixture setting private even under a shared-write
    // runner umask; the allocation reader correctly rejects mode 0664.
    // trace:BUG-2498 | ai:codex
    use std::os::unix::fs::PermissionsExt;
    let store_root = main.join(".aida-store");
    crate::test_env::home_fixture_backend(&store_root).unwrap();
    let common = aida_core::allocation_authority::common_dir(&store_root).unwrap();
    std::fs::set_permissions(
        common.join(aida_core::allocation_authority::CONFIG_FILE),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (storage, status) = super::orphan_reentry_tests::queued_scope(main, "STORY-2457");
    std::fs::write(
        main.join(".aida-store/registry/team.toml"),
        format!(
            "[members]\n\"{}\" = [\"implementer\", \"reviewer\"]\n",
            crate::test_env::HERMETIC_TEST_USER
        ),
    )
    .unwrap();
    let backend = crate::test_env::home_fixture_backend(&main.join(".aida-store")).unwrap();
    let mut store = backend.load().unwrap();
    store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some("STORY-2457"))
        .unwrap()
        .title = "Review PR-2457: next head".into();
    backend.save(&store).unwrap();
    let entry = storage
        .queue_list(crate::test_env::HERMETIC_TEST_USER, false)
        .unwrap()
        .remove(0);
    storage
        .queue_remove(&entry.user_id, &entry.requirement_id)
        .unwrap();
    storage
        .queue_add(aida_core::QueueEntry {
            for_role: Some("reviewer".into()),
            ..entry
        })
        .unwrap();
    (storage, status)
}

#[test]
fn bug_2457_two_heads_through_queue_pickup_preserve_holds_and_refuse_unsafe_trees() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    // Every holder of these fresh private fixtures is in this test's PID
    // namespace. Keep production's automatic-removal guard fail-closed.
    ambient.set_key("AIDA_TRUST_PID_NAMESPACE", "1");
    let gh = fx.root.join("fake-gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\nexit 1\n");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    git_ok(
        &fx.main.join(".aida-store"),
        &["config", "user.email", "test@example.com"],
    );
    git_ok(
        &fx.main.join(".aida-store"),
        &["config", "user.name", "AIDA Test"],
    );
    let (storage, status) = review_story(&fx.main);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    queue_work(&storage).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    let tree = lease.worktree_path.clone();
    let first_head = git_ok(&tree, &["rev-parse", "HEAD"]);

    // An outstanding lease retains the tree, even if the checkout is clean.
    status(aida_core::RequirementStatus::Approved);
    let err = queue_work(&storage).unwrap_err().to_string();
    assert!(err.contains("held by worktree"), "{err}");
    // trace:BUG-2548 | ai:codex — a broken store remote must never be
    // consulted when this local branch already refuses pickup.
    let store_root = fx.main.join(".aida-store");
    git_ok(
        &store_root,
        &["remote", "add", "origin", "/nonexistent/bug-2548-store"],
    );
    let err = queue_work_launch_sync(&storage, true, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("held by worktree"), "{err}");
    git_ok(&store_root, &["remote", "remove", "origin"]);
    std::fs::remove_file(crate::lease_path(&fx.main, &lease.id)).unwrap();

    std::fs::write(tree.join("review-notes"), "keep me").unwrap();
    let err = queue_work(&storage).unwrap_err().to_string();
    assert!(err.contains("held by worktree"), "{err}");
    assert_eq!(
        std::fs::read_to_string(tree.join("review-notes")).unwrap(),
        "keep me"
    );
    std::fs::remove_file(tree.join("review-notes")).unwrap();

    let mut holder = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&tree)
        .spawn()
        .unwrap();
    let result = queue_work(&storage);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(result.unwrap_err().to_string().contains("held by worktree"));
    git_ok(&fx.main, &["worktree", "lock", tree.to_str().unwrap()]);
    assert!(queue_work(&storage)
        .unwrap_err()
        .to_string()
        .contains("held by worktree"));
    git_ok(&fx.main, &["worktree", "unlock", tree.to_str().unwrap()]);

    // A legacy hold must reach the primary ledger before the old tree goes.
    let markers = tree.join(".aida/merge-holds");
    std::fs::create_dir_all(&markers).unwrap();
    std::fs::write(markers.join("PR-9999"), "unrelated hold\n").unwrap();
    assert!(queue_work(&storage)
        .unwrap_err()
        .to_string()
        .contains("held by worktree"));
    assert!(markers.join("PR-9999").exists());
    std::fs::remove_file(markers.join("PR-9999")).unwrap();
    std::fs::write(markers.join("PR-2457"), "needs human review\n").unwrap();
    std::fs::write(fx.main.join("README.md"), "second head\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "second head"]);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    let second_head = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    assert_ne!(first_head, second_head);
    assert!(
        aida_core::worktree_holders::check_worktree_removal(&tree).is_ok(),
        "unexpected holder: {:?}",
        aida_core::worktree_holders::check_worktree_removal(&tree)
    );
    queue_work(&storage).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    assert_eq!(lease.worktree_path, tree);
    assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), second_head);
    assert!(crate::gate::merge_hold_core::read_hold(&fx.main, 2457).is_some());
    assert!(!markers.join("PR-2457").exists());

    // A finished default review with no verdict still tears down. Collect the
    // legacy marker before removal and verify the branch went with the tree.
    // trace:BUG-2684 | ai:codex
    let marker = markers.join("PR-2457");
    std::fs::create_dir_all(&markers).unwrap();
    std::fs::write(&marker, "hold from finished review\n").unwrap();
    assert!(crate::queue_cmd::end_finished_review(
        &fx.main,
        "PR-2457",
        &tree,
        "another-review",
        false,
    )
    .is_empty());
    assert!(tree.exists());
    let ended = crate::queue_cmd::end_finished_review(&fx.main, "PR-2457", &tree, &lease.id, false);
    assert!(ended[0].1.is_ok(), "{ended:?}");
    assert!(!tree.exists());
    assert!(!crate::lease_path(&fx.main, &lease.id).exists());
    assert!(!git_ok(&fx.main, &["branch", "--list", "pr-2457"]).contains("pr-2457"));
    assert_eq!(
        crate::gate::merge_hold_core::read_hold_record(&fx.main, 2457)
            .unwrap()
            .detail,
        "hold from finished review"
    );

    // A former standard placement can remain registered after placement
    // changes. Reclaim it at the real queue entry, even without a lease.
    let legacy_parent = crate::dispatch::worktrees_root(&fx.main);
    std::fs::create_dir_all(&legacy_parent).unwrap();
    let legacy = legacy_parent.join(tree.file_name().unwrap());
    assert_ne!(legacy, tree);
    git_ok(
        &fx.main,
        &[
            "worktree",
            "add",
            "-qb",
            "pr-2457",
            legacy.to_str().unwrap(),
            &second_head,
        ],
    );
    status(aida_core::RequirementStatus::Approved);
    std::fs::write(legacy.join("local-review-fix"), "keep this commit").unwrap();
    git_ok(&legacy, &["add", "local-review-fix"]);
    git_ok(&legacy, &["commit", "-qm", "local reviewer fix"]);
    let error = queue_work(&storage).unwrap_err().to_string();
    assert!(error.contains("unpublished commits"), "{error}");
    assert!(legacy.join("local-review-fix").exists());
    git_ok(&legacy, &["reset", "--hard", &second_head]);
    queue_work(&storage).unwrap();
    assert!(!legacy.exists());
    assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), second_head);
}

// trace:BUG-2684 | ai:claude
#[test]
fn bug_2684_unrecorded_reviewer_draft_survives_exit_teardown_and_next_pickup() {
    left_review("next");
}

// trace:BUG-3143 | ai:codex
#[test]
fn bug_3143_same_head_watch_retry() {
    left_review("same");
}

#[test]
fn bug_3143_refused_and_retained() {
    left_review("refused");
    left_review("retained");
}

#[test]
fn bug_3143_live_session() {
    left_review("live");
}

#[test]
fn bug_3143_copy_failure() {
    left_review("blocked");
}

#[test]
fn bug_3143_unsafe_draft() {
    for case in ["link", "pipe", "large"] {
        left_review(case);
    }
}

#[test]
fn bug_3143_other_holds() {
    left_review("dirty");
    left_review("commit");
}

// trace:BUG-3143 | ai:claude
#[test]
fn bug_3143_a_killed_starter_is_put_aside_and_one_review_starts() {
    left_review("killed");
}

#[test]
fn bug_3143_a_living_starter_keeps_its_draft() {
    left_review("alive");
}

#[test]
fn bug_3143_a_retained_tree_of_a_living_starter_is_kept() {
    left_review("retained-alive");
}

// The marker of the living starter names a second, dead process last.
// trace:BUG-3143 | ai:claude
#[test]
fn bug_3143_a_marker_with_two_processes_proves_nothing() {
    left_review("alive-twice");
}

#[test]
fn bug_3143_a_retained_tree_with_two_processes_is_kept() {
    left_review("retained-alive-twice");
}

#[test]
fn bug_3143_a_recorded_draft_retires_without_a_copy() {
    left_review("recorded");
}

fn left_review(case: &str) {
    use crate::events::EventKind;
    use crate::queue_cmd::{reclaim_retained_review_tree, RetainedReview};
    use crate::session_start::ReviewForge;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    let (case, twice) = case
        .strip_suffix("-twice")
        .map_or((case, false), |case| (case, true));
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    ambient.set_key("AIDA_TRUST_PID_NAMESPACE", "1");
    let gh = fx.root.join("fake-gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\nexit 1\n");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let store = fx.main.join(".aida-store");
    git_ok(&store, &["config", "user.email", "test@example.com"]);
    git_ok(&store, &["config", "user.name", "AIDA Test"]);
    let (storage, status) = review_story(&fx.main);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    queue_work(&storage).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    let tree = lease.worktree_path.clone();
    let head = git_ok(&tree, &["rev-parse", "HEAD"]);

    // The launch's real handoff, written in full by the reviewer.
    let launch =
        crate::review_draft::LaunchDraft::prepare_local(&tree, 2457, head.clone()).unwrap();
    let body = serde_json::json!({
        "version": 1,
        "pr": 2457,
        "reviewed_sha": head,
        "verdict": "request-changes",
        "summary": "complete summary of the review",
        "findings": ["[P1] first complete finding", "[P2] second complete finding"],
    })
    .to_string();
    launch.submit(&body).unwrap();
    assert!(launch.read().is_ok());
    assert_eq!(git_ok(&tree, &["status", "--porcelain"]), "");

    if case == "next" {
        // Exit with a failed collection: the tree, lease and draft are kept,
        // and the outcome names the draft for recovery.
        let ended =
            crate::queue_cmd::end_finished_review(&fx.main, "PR-2457", &tree, &lease.id, false);
        let why = ended[0].1.as_ref().unwrap_err();
        assert!(why.contains("unrecorded reviewer draft"), "{why}");
        assert!(why.contains(&launch.path().display().to_string()), "{why}");
        assert_eq!(std::fs::read_to_string(launch.path()).unwrap(), body);
        // Any later reap attempt of this lease refuses the same way.
        let reaped = crate::session_reap::reap_finished_review(&fx.main, &lease);
        assert!(reaped.unwrap_err().contains("unrecorded reviewer draft"));
        assert_eq!(std::fs::read_to_string(launch.path()).unwrap(), body);
    }
    // The launcher has exited: its pinned draft directory is closed.
    let draft = launch.path().to_path_buf();
    drop(launch);
    let dir = fx.main.join(".aida/review-left");
    let parent = draft.parent().unwrap();
    let launch = parent.file_name().unwrap().to_str().unwrap();
    let copy = dir.join(format!("PR-2457-{}-{launch}.json", &head[..12]));
    let notices = || {
        crate::events::read_all(&fx.main)
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::ReviewLeft { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let lease_id = lease.id.clone();
    let lease_file = crate::lease_path(&fx.main, &lease.id);
    if case != "live" && !case.starts_with("retained") {
        fs::remove_file(&lease_file).unwrap();
    }
    let mut expected = body;
    match case {
        "refused" => {
            expected = "rejected by the starter".into();
            fs::write(&draft, &expected).unwrap();
        }
        "blocked" => fs::write(&dir, "blocked").unwrap(),
        "link" => {
            fs::remove_file(&draft).unwrap();
            let target = fx.root.join("target");
            fs::write(&target, &expected).unwrap();
            std::os::unix::fs::symlink(target, &draft).unwrap();
        }
        "pipe" => {
            fs::remove_file(&draft).unwrap();
            rustix::fs::mkfifoat(rustix::fs::CWD, &draft, rustix::fs::Mode::RUSR).unwrap();
        }
        "large" => fs::File::create(&draft).unwrap().set_len(1048577).unwrap(),
        "recorded" => fs::rename(&draft, draft.with_file_name("recorded.json")).unwrap(),
        "dirty" | "commit" => {
            fs::write(tree.join("notes"), "keep").unwrap();
            if case == "commit" {
                git_ok(&tree, &["add", "notes"]);
                git_ok(&tree, &["commit", "-qm", "local"]);
            }
        }
        _ => {}
    }
    if case == "next" || case.starts_with("retained") {
        fs::write(fx.main.join("README.md"), "second head\n").unwrap();
        git_ok(&fx.main, &["commit", "-qam", "second head"]);
        git_ok(
            &fx.main,
            &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
        );
    }
    // trace:BUG-3143 | ai:claude
    // The starter holds the pickup marker, out of the tree, until the test
    // writes to its pipe; its reviewer has ended and nothing is collected.
    let go = fx.root.join("starter-go");
    let mut starter = None;
    if matches!(case, "killed" | "alive" | "retained-alive") {
        use rustix::fs::Mode;
        rustix::fs::mkfifoat(rustix::fs::CWD, &go, Mode::RUSR | Mode::WUSR).unwrap();
        let mut child = waiting_starter(&go, &fx.root);
        let mut marker = crate::gate::review_marker::Marker::for_this_process(
            2457,
            Some(&head),
            None,
            "reviewer pickup",
        );
        marker.pid = child.id();
        marker.pid_start = aida_core::liveness::process_start_identity(child.id());
        crate::gate::review_marker::write(&fx.main, &marker).unwrap();
        if twice {
            // Above the kernel's largest process number.
            let path = crate::gate::review_marker::marker_path(&fx.main, 2457);
            let body = fs::read_to_string(&path).unwrap();
            fs::write(&path, format!("{body}pid=4194305\n")).unwrap();
        }
        if case == "killed" {
            child.kill().unwrap();
            child.wait().unwrap();
        } else {
            starter = Some(child);
        }
    }
    let release = |starter: Option<std::process::Child>| {
        if let Some(mut child) = starter {
            fs::write(&go, "\n").unwrap();
            assert!(child.wait().unwrap().success());
        }
    };
    status(aida_core::RequirementStatus::Approved);
    if case.starts_with("retained") {
        let mut lease = lease;
        lease.pr_head_sha = Some(head.clone());
        lease.active_pid = Some(u32::MAX);
        lease.creator_pid = Some(u32::MAX);
        lease.holder_record = None;
        lease.ending_retained_at = Some(chrono::Utc::now());
        fs::write(&lease_file, toml::to_string(&lease).unwrap()).unwrap();
        crate::ownership::dual::enable_for_test();
        crate::ownership::dual::lease_written(&fx.main, &lease);
        crate::ownership::reader::review_finished(&fx.main, &lease).unwrap();
        let aida = fx.root.join("fake-aida");
        let script = format!(
            "#!/bin/sh\ngit worktree remove --force '{}'\n",
            tree.display()
        );
        crate::test_exec::write_executable(&aida, &script);
        let _aida = crate::kernel::test_aida_exe::set(aida);
        let moved = git_ok(&fx.main, &["rev-parse", "HEAD"]);
        let reclaimed = reclaim_retained_review_tree(&fx.main, ReviewForge::GitHub, 2457, &moved);
        if case == "retained-alive" {
            let RetainedReview::Kept(why) = reclaimed else {
                panic!("{reclaimed:?}");
            };
            assert!(why.contains("unrecorded reviewer draft"), "{why}");
            assert_eq!(fs::read_to_string(&draft).unwrap(), expected);
            assert!(!copy.exists() && notices().is_empty());
            return release(starter);
        }
        assert_eq!(reclaimed, RetainedReview::Reclaimed);
        fs::remove_file(lease_file).unwrap();
    }
    if case == "same" {
        crate::review_watch::bug_3143_retry(&head, || queue_work(&storage));
    } else if matches!(
        case,
        "next" | "refused" | "retained" | "killed" | "recorded"
    ) {
        queue_work(&storage).unwrap();
    } else {
        let error = queue_work(&storage).unwrap_err().to_string();
        if matches!(case, "blocked" | "link" | "pipe" | "large" | "alive") {
            assert!(error.contains("unrecorded reviewer draft"), "{error}");
        }
        assert!(draft.symlink_metadata().is_ok());
        assert!(!copy.exists() && notices().is_empty());
        if case == "alive" {
            // No second reviewer, and the starter still finds its draft whole.
            assert!(crate::list_leases(&fx.main).is_empty());
            assert_eq!(fs::read_to_string(&draft).unwrap(), expected);
            release(starter);
        }
        return;
    }
    if case == "recorded" {
        assert!(!dir.exists() && notices().is_empty());
        assert!(!tree.join(".aida/review-verdicts").exists());
        return;
    }
    assert_eq!(fs::read_to_string(&copy).unwrap(), expected);
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&dir), mode(&copy)), (0o700, 0o600));
    // trace:BUG-3143 | ai:claude
    let left = match case {
        "same" | "killed" => ". Its unproven findings",
        "refused" => " and left an unreadable draft",
        _ => "",
    };
    let line = format!("A review of PR 2457 at {head} ended without being recorded{left}, not a verdict: {}. A new review starts.", copy.display());
    assert_eq!(
        notices(),
        [line]
            .into_iter()
            .filter(|_| !left.is_empty())
            .collect::<Vec<_>>()
    );
    assert!(!draft.exists());
    let new = crate::list_leases(&fx.main).remove(0);
    assert_ne!(new.id, lease_id);
}

/// A process that lives until `go`, a pipe, is written.
// trace:BUG-3143 | ai:claude
#[cfg(unix)]
fn waiting_starter(go: &std::path::Path, cwd: &std::path::Path) -> std::process::Child {
    std::process::Command::new("sh")
        .args(["-c", "read _ < \"$0\"", go.to_str().unwrap()])
        .current_dir(cwd)
        .spawn()
        .unwrap()
}

#[test]
fn bug_3143_approval_is_invisible() {
    let fx = fixture();
    let root = &fx.main;
    let head = git_ok(root, &["rev-parse", "HEAD"]);
    let check = || {
        let mut output = Vec::new();
        crate::review_cmd::ReviewListArgs {
            limit: None,
            all: true,
            json: true,
        }
        .write_list(root, &mut output, &mut Vec::new())
        .unwrap();
        let gate =
            crate::gate::ship::merge_gate_verdict_candidates(&[root], 2457, &[], Some(&head));
        (output, gate.len())
    };
    let before = check();
    let tree = fx.root.join("checkout");
    let draft = tree.join(".aida/review-verdicts/draft-test/draft.json");
    std::fs::create_dir_all(draft.parent().unwrap()).unwrap();
    let approval = serde_json::json!({
        "verdict": "approved", "reviewed_sha": head, "pr": 2457
    });
    std::fs::write(draft, approval.to_string()).unwrap();
    crate::review_draft::save_left(root, &tree, "PR-2457", &head).unwrap();
    assert_eq!(check(), before);
    assert!(root.join(".aida/review-left").is_dir());
}

// trace:BUG-2469 | ai:codex
// trace:BUG-2469.acec8dd7 | ai:codex
// trace:BUG-2469.ac5829b2 | ai:codex
// trace:BUG-2469.ac77bc7f | ai:codex
// Canonical spellings also serve criteria reports after ID promotion.
// trace:BUG-b6b1278890774ef993d2ebc327862470-235.acec8dd7 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-235.ac5829b2 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-235.ac77bc7f | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-900 | ai:codex
#[test]
fn bug_2469_bug_2966_dead_review_reclaimed_only_when_new_head_covers_recorded_and_actual_heads() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    ambient.set_key("AIDA_TRUST_PID_NAMESPACE", "1");
    let gh = fx.root.join("fake-gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\nexit 1\n");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    git_ok(
        &fx.main.join(".aida-store"),
        &["config", "user.email", "test@example.com"],
    );
    git_ok(
        &fx.main.join(".aida-store"),
        &["config", "user.name", "AIDA Test"],
    );
    let (storage, status) = review_story(&fx.main);
    // The reviewed commits exist only under the forge ref, never refs/remotes.
    std::fs::write(fx.main.join("README.md"), "first PR head\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "first PR head"]);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    queue_work(&storage).unwrap();
    let mut lease = crate::list_leases(&fx.main).remove(0);
    let tree = lease.worktree_path.clone();
    let first_head = git_ok(&tree, &["rev-parse", "HEAD"]);
    lease.pr_head_sha = Some(first_head.clone());
    lease.active_pid = Some(u32::MAX);
    lease.creator_pid = Some(u32::MAX);
    lease.active_pid_start_time = None;
    lease.creator_pid_start_time = None;
    lease.pid_namespace = crate::agent_registry::current_pid_namespace();
    let lease_file = crate::lease_path(&fx.main, &lease.id);
    // Reclaim reads ownership, not the legacy PID fields. Keep the fixture's
    // authoritative review record in the same state as each simulated owner.
    // trace:STORY-2325 | ai:codex
    let save = |l: &crate::SessionLease| {
        use crate::ownership::{Ownership, Phase, Witness, WitnessKind, WorkKey};
        let at = chrono::Utc::now()
            - chrono::Duration::days(if l.active_pid == Some(u32::MAX) { 2 } else { 0 });
        let key = WorkKey::Review {
            change: crate::ownership::dual::change(2457),
            head: first_head.clone(),
        };
        let mut holder = crate::ownership::dual::holder_for_lease(
            l,
            &crate::ownership::dual::WriterFacts::here(),
            at,
        );
        holder.witnesses = l
            .active_pid
            .map(|_| Witness {
                admission: None,
                kind: WitnessKind::Heartbeat { at, every_secs: 10 },
                recorded_at: at,
            })
            .into_iter()
            .collect();
        crate::ownership::store::OwnershipStore::for_project(&fx.main)
            .unwrap()
            .unwrap()
            .update(
                &key,
                "fixture",
                crate::ownership::store::Expect::Any,
                |_| {
                    Some((
                        Ownership {
                            key: key.clone(),
                            generation: 0,
                            phase: Phase::Reviewing {
                                head: first_head.clone(),
                            },
                            holder: Some(holder),
                        },
                        None,
                    ))
                },
            )
            .unwrap();
        std::fs::write(&lease_file, toml::to_string(l).unwrap()).unwrap();
    };
    let assert_retained_refusal = |reason: &str| {
        let before = std::fs::read(&lease_file).unwrap();
        let head = git_ok(&tree, &["rev-parse", "HEAD"]);
        let err = queue_work(&storage).unwrap_err().to_string();
        assert!(err.contains("held by worktree"), "{err}");
        assert!(err.contains("was not reclaimed"), "{err}");
        assert!(err.contains(reason), "{err}");
        assert_eq!(std::fs::read(&lease_file).unwrap(), before);
        assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
    };
    std::fs::write(&lease_file, toml::to_string(&lease).unwrap()).unwrap();
    assert!(lease.review_verb && !lease.claim_verb);
    assert!(
        crate::seat_clone::remote_missing_commits(&fx.main, &tree, false, &lease.branch).unwrap()
            > 0
    );
    let fetch_head = std::fs::read(fx.main.join(".git/FETCH_HEAD")).unwrap();
    crate::session_end::guard_remote_commits(&fx.main, &lease, false).unwrap();
    assert_eq!(
        std::fs::read(fx.main.join(".git/FETCH_HEAD")).unwrap(),
        fetch_head
    );
    assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), first_head);
    // No admitted ownership record: branch takeover retains the seat even
    // though the independent remote-coverage guard can prove its commits safe.
    // trace:STORY-2325 | ai:codex
    assert!(matches!(
        crate::pr_lease_takeover::check_pr_lease(&fx.main, &lease, "missing-source-branch"),
        crate::pr_lease_takeover::PrLeaseCheck::NotProvable(_)
    ));
    save(&lease);
    assert!(matches!(
        crate::ownership::reader::lease_owner(&fx.main, &lease),
        crate::ownership::OwnerVerdict::Dead { .. }
    ));
    let mut implementer = lease.clone();
    implementer.review_verb = false;
    assert!(crate::session_end::guard_remote_commits(&fx.main, &implementer, false).is_err());
    implementer.review_verb = true;
    implementer.claim_verb = true;
    assert!(crate::session_end::guard_remote_commits(&fx.main, &implementer, false).is_err());

    std::fs::write(fx.main.join("README.md"), "next PR head\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "next PR head"]);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    let next_head = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    status(aida_core::RequirementStatus::Approved);

    // Live and unknown owners keep the tree and lease.
    lease.active_pid = Some(std::process::id());
    save(&lease);
    assert!(matches!(
        crate::ownership::reader::lease_owner(&fx.main, &lease),
        crate::ownership::OwnerVerdict::Alive { .. }
    ));
    assert!(queue_work(&storage).is_err());
    lease.active_pid = None;
    lease.creator_pid = None;
    lease.holder_record = None;
    save(&lease);
    assert!(matches!(
        crate::ownership::reader::lease_owner(&fx.main, &lease),
        crate::ownership::OwnerVerdict::Unknown { .. }
    ));
    assert!(queue_work(&storage).is_err());
    lease.active_pid = Some(u32::MAX);
    lease.creator_pid = Some(u32::MAX);
    save(&lease);

    std::fs::write(tree.join("pending"), "keep me").unwrap();
    assert!(queue_work(&storage).is_err());
    assert!(lease_file.exists());
    std::fs::remove_file(tree.join("pending")).unwrap();
    git_ok(&fx.main, &["worktree", "lock", tree.to_str().unwrap()]);
    assert!(queue_work(&storage).is_err());
    git_ok(&fx.main, &["worktree", "unlock", tree.to_str().unwrap()]);
    let mut holder = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&tree)
        .spawn()
        .unwrap();
    let result = queue_work(&storage);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(result.is_err());

    // Force-pushed unrelated heads, missing refs, missing metadata, and
    // review-local commits cannot authorize automatic retirement.
    git_ok(
        &fx.main,
        &[
            "push",
            "-q",
            "--force",
            "origin",
            "origin/main:refs/pull/2457/head",
        ],
    );
    assert_retained_refusal("recorded review head is not covered");
    assert!(crate::session_end::guard_remote_commits(&fx.main, &lease, false).is_err());
    git_ok(&fx.main, &["push", "-q", "origin", ":refs/pull/2457/head"]);
    assert_retained_refusal("cannot fetch review head");
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    lease.pr_head_sha = None;
    save(&lease);
    // Without a head the review key cannot be resolved: retain as Unknown
    // before attempting the dead-review coverage checks.
    let before = std::fs::read(&lease_file).unwrap();
    assert!(matches!(
        crate::ownership::reader::lease_owner(&fx.main, &lease),
        crate::ownership::OwnerVerdict::Unknown { .. }
    ));
    assert!(queue_work(&storage)
        .unwrap_err()
        .to_string()
        .contains("held by worktree"));
    assert_eq!(std::fs::read(&lease_file).unwrap(), before);
    lease.pr_head_sha = Some(first_head.clone());
    save(&lease);
    std::fs::write(tree.join("local"), "unpublished review fix").unwrap();
    git_ok(&tree, &["add", "local"]);
    git_ok(&tree, &["commit", "-qm", "review local commit"]);
    assert_retained_refusal("review checkout has unpublished commits");
    // trace:BUG-2966 | ai:codex
    let unpublished = git_ok(&tree, &["rev-parse", "HEAD"]);
    let error = crate::session_end::guard_remote_commits(&fx.main, &lease, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("holds 1 commit(s)"), "{error}");
    assert!(error.contains(&unpublished), "{error}");
    assert!(!error.contains(&first_head), "{error}");
    git_ok(
        &tree,
        &["reset", "--hard", lease.pr_head_sha.as_deref().unwrap()],
    );
    assert!(lease_file.exists());
    lease.claim_verb = true;
    save(&lease);
    assert!(queue_work(&storage).is_err());
    lease.claim_verb = false;
    save(&lease);
    let mut duplicate = lease.clone();
    duplicate.id = "duplicate-review".into();
    let duplicate_file = crate::lease_path(&fx.main, &duplicate.id);
    std::fs::write(&duplicate_file, toml::to_string(&duplicate).unwrap()).unwrap();
    assert!(queue_work(&storage).is_err());
    assert!(lease_file.exists() && duplicate_file.exists());
    std::fs::remove_file(duplicate_file).unwrap();
    // Production's stalled state: Reviewing, exact session, no witnesses.
    // Neither an empty witness list nor an unrelated Closed record proves exit.
    // trace:BUG-2498 | ai:codex
    crate::ownership::dual::enable_for_test();
    crate::ownership::dual::lease_released(&fx.main, &lease.id, "review completed");
    assert!(matches!(
        crate::ownership::reader::lease_owner(&fx.main, &lease),
        crate::ownership::OwnerVerdict::Unknown { .. }
    ));
    assert!(!crate::ownership::reader::review_lease_ended(
        &fx.main, &lease
    ));
    assert!(crate::ownership::reader::journal_reclaim(&fx.main, &lease).is_err());
    lease.active_pid = None;
    lease.creator_pid = None;
    save(&lease);
    let record = crate::ownership::reader::lease_record(&fx.main, &lease)
        .unwrap()
        .unwrap();
    assert!(matches!(
        record.phase,
        crate::ownership::Phase::Reviewing { .. }
    ));
    assert!(record.holder.unwrap().witnesses.is_empty());
    assert!(!crate::ownership::reader::review_lease_ended(
        &fx.main, &lease
    ));
    // Observed production state: clean, pushed, witness-less, no verdict.
    // The real supervisor exit path must still record completion.
    // trace:BUG-2498 | ai:codex
    std::fs::write(tree.join("pending"), "keep incomplete review notes").unwrap();
    let ended = crate::queue_cmd::end_finished_review(&fx.main, "PR-2457", &tree, &lease.id, false);
    assert!(ended[0].1.is_err());
    std::fs::remove_file(tree.join("pending")).unwrap();
    assert!(crate::ownership::reader::review_lease_ended(
        &fx.main, &lease
    ));
    // A mail-retention refusal may stamp the lease after completion; it must
    // preserve the binding while retaining all worker identity checks.
    let mut retained = lease.clone();
    retained.ending_retained_at = Some(chrono::Utc::now());
    retained.ending_retained_reason = Some("unread mail".into());
    std::fs::write(&lease_file, toml::to_string(&retained).unwrap()).unwrap();
    assert!(crate::ownership::reader::review_lease_ended(
        &fx.main, &retained
    ));
    save(&lease);
    // Contained writers refuse before touching host ownership evidence.
    // trace:TASK-3777 | ai:codex
    let before = crate::ownership::reader::lease_record(&fx.main, &lease)
        .unwrap()
        .unwrap();
    ambient.set_key("AIDA_CONTAINED", "1");
    assert!(crate::ownership::reader::review_finished(&fx.main, &lease)
        .unwrap_err()
        .to_string()
        .contains("contained seat"));
    ambient.unset_key("AIDA_CONTAINED");
    let after = crate::ownership::reader::lease_record(&fx.main, &lease)
        .unwrap()
        .unwrap();
    assert_eq!(after.generation, before.generation);
    std::fs::write(tree.join("pending"), "keep completed review notes").unwrap();
    let ended = crate::queue_cmd::end_finished_review(&fx.main, "PR-2457", &tree, &lease.id, true);
    assert!(ended[0].1.is_err());
    assert!(crate::ownership::reader::review_lease_ended(
        &fx.main, &lease
    ));
    assert!(queue_work(&storage).is_err());
    assert!(lease_file.exists());
    std::fs::remove_file(tree.join("pending")).unwrap();
    let mut holder = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&tree)
        .spawn()
        .unwrap();
    let result = queue_work(&storage);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(result.is_err());
    std::fs::write(tree.join("local"), "unpublished completed review fix").unwrap();
    git_ok(&tree, &["add", "local"]);
    git_ok(&tree, &["commit", "-qm", "completed review local commit"]);
    assert_retained_refusal("review checkout has unpublished commits");
    git_ok(&tree, &["reset", "--hard", &first_head]);
    let markers = tree.join(".aida/merge-holds");
    std::fs::create_dir_all(&markers).unwrap();
    std::fs::write(markers.join("PR-2457"), "review crashed with hold\n").unwrap();
    save(&lease); // the watcher sees the original witness-less Reviewing state
    std::fs::write(tree.join("pending"), "retain until supervisor finishes").unwrap();
    crate::review_watch::bug2498_review_worktree_release_allows_one_watch_setup_retry(
        &next_head,
        || queue_work(&storage),
        || {
            // Use the real supervisor completion path, not dual::lease_released.
            let ended =
                crate::queue_cmd::end_finished_review(&fx.main, "PR-2457", &tree, &lease.id, true);
            assert!(ended[0].1.is_err()); // dirty work is still retained
            assert!(lease_file.exists());
            assert!(crate::ownership::reader::review_lease_ended(
                &fx.main, &lease
            ));
            let mut replacement = lease.clone();
            replacement.id = "later-same-head-review".into();
            assert!(!crate::ownership::reader::review_lease_ended(
                &fx.main,
                &replacement
            ));
            replacement = lease.clone();
            replacement.active_pid = Some(std::process::id());
            assert!(!crate::ownership::reader::review_lease_ended(
                &fx.main,
                &replacement
            ));
            // Legacy recorded workers need a positive dead identity; a PID
            // without its start identity cannot borrow completion authority.
            // trace:TASK-3777 | ai:codex
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let pid = child.id();
            let start = crate::process_probe::process_start_identity(pid).unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            replacement = lease.clone();
            replacement.holder_record = None;
            replacement.active_pid = Some(pid);
            replacement.active_pid_start_time = Some(start);
            save(&replacement);
            crate::ownership::reader::review_finished(&fx.main, &replacement).unwrap();
            assert!(crate::ownership::reader::review_lease_ended(
                &fx.main,
                &replacement
            ));
            replacement.active_pid = Some(std::process::id());
            replacement.active_pid_start_time = None;
            save(&replacement);
            crate::ownership::reader::review_finished(&fx.main, &replacement).unwrap();
            assert!(!crate::ownership::reader::review_lease_ended(
                &fx.main,
                &replacement
            ));
            replacement = lease.clone();
            replacement.active_pid = Some(std::process::id());
            // Even an otherwise matching receipt cannot override a recorded
            // live worker outside the review cwd.
            replacement.active_pid_start_time =
                crate::process_probe::process_start_identity(std::process::id());
            save(&replacement);
            crate::ownership::reader::review_finished(&fx.main, &replacement).unwrap();
            assert!(!crate::ownership::reader::review_lease_ended(
                &fx.main,
                &replacement
            ));
            save(&lease);
            // Superseding killed the supervisor before verdict collection.
            // Its watcher proves all recorded processes gone and closes the
            // captured lease before the failed next-head pickup retries.
            // trace:BUG-2498 | ai:codex
            crate::review_watch::bug2498_confirm_superseded(&fx.main, &lease);
            std::fs::remove_file(tree.join("pending")).unwrap();
        },
    );
    assert!(crate::gate::merge_hold_core::read_hold(&fx.main, 2457).is_some());
    assert!(!lease_file.exists());
    let new_lease = crate::list_leases(&fx.main).remove(0);
    assert_ne!(new_lease.id, lease.id);
    assert_eq!(new_lease.worktree_path, tree);
    assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), next_head);
    assert!(git_ok(&fx.main, &["for-each-ref", "refs/aida/review-coverage"]).is_empty());
}

// trace:BUG-2530 | ai:codex
#[test]
fn bug2530_concluded_pickup_preserves_checkout_queue_and_calibration() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    ambient.set_key("AIDA_TRUST_PID_NAMESPACE", "1");
    let gh = fx.root.join("fake-gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\nexit 1\n");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let (storage, status) = review_story(&fx.main);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    queue_work(&storage).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    let tree = lease.worktree_path;
    std::fs::remove_file(crate::lease_path(&fx.main, &lease.id)).unwrap();
    status(aida_core::RequirementStatus::Approved);
    let user = crate::test_env::HERMETIC_TEST_USER;
    for row in storage.queue_list(user, false).unwrap() {
        storage.queue_remove(user, &row.requirement_id).unwrap();
    }
    let before = serde_json::to_value(storage.load().unwrap()).unwrap();
    let sha = git_ok(&tree, &["rev-parse", "HEAD"]);
    ambient.set_key("AIDA_TEST_PR_HEAD_SHA", &sha);
    let grant = crate::gate::seat_authority::test_support::mint_grant_for(
        &fx.main,
        user,
        "advisor",
        &["reviewer"],
    );
    ambient.set_key(crate::gate::seat_authority::GRANT_ENV, grant);
    let path = crate::gate::review_verdict::verdict_path(&fx.main, "PR-2457");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let calibration = fx.main.join(".aida/complexity-calibration");
    let effort = fx.main.join(".aida/effort-calibration");
    // Remove setup's calibration so any attempted pickup write is visible.
    for dir in [&calibration, &effort] {
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
    let identity = vec!["session:independent-reviewer".to_owned()];
    let receipt =
        crate::gate::review_authority::write_human_receipt(&sha, "PR-2457", &identity, false, true)
            .unwrap();
    let branch_before = git_ok(&fx.main, &["show-ref"]);
    let checkout_before = git_ok(&tree, &["status", "--porcelain"]);
    // The pull child publishes evidence absent from the pre-pull view. This
    // proves admission sees the synchronized verdict before touching resources.
    let incoming = fx.root.join("incoming-verdict.json");
    let pulled = fx.root.join("pull-observed");
    let fake = fx.root.join("pull-aida");
    crate::test_exec::write_executable(&fake, format!(
        "#!/bin/sh\n[ \"$*\" = 'db sync --pull' ] || exit 42\ncp '{}' '{}' || exit 43\ntouch '{}'\n",
        incoming.display(), path.display(), pulled.display(),
    ));
    let _exe = crate::kernel::test_aida_exe::set(fake);
    for kind in ["request-changes", "rejected", "approved"] {
        std::fs::write(
            &incoming,
            serde_json::json!({
                "verdict":kind, "reviewed_sha":sha,
                "recorded_at":chrono::Utc::now().to_rfc3339(),
                "recorder_attestation": {
                    "sha":sha, "human_at_tty":true, "receipt_id":receipt, "identity":identity
                }
            })
            .to_string(),
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&pulled);
        let error = queue_work_launch_sync(&storage, false, false).unwrap_err();
        assert!(pulled.exists(), "required pull must precede refusal");
        assert!(
            error
                .to_string()
                .contains("duplicate review is unnecessary"),
            "{kind}: {error:#}"
        );
        assert!(tree.join(".git").exists());
        assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), sha);
        assert_eq!(git_ok(&tree, &["status", "--porcelain"]), checkout_before);
        assert_eq!(git_ok(&fx.main, &["show-ref"]), branch_before);
        assert!(crate::list_leases(&fx.main).is_empty());
        assert!(storage.queue_list(user, false).unwrap().is_empty());
        assert_eq!(
            serde_json::to_value(storage.load().unwrap()).unwrap(),
            before
        );
        assert!(!calibration.exists() && !effort.exists());
    }
}

// trace:BUG-2548 | ai:codex
#[test]
fn bug2548_force_claim_preserves_clone_on_failed_pull_and_refreshed_refusals() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use super::bug_2455_force_claim_clone_tests::{dead_pid, set_owner};
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    ambient.set_key("AIDA_TRUST_PID_NAMESPACE", "1");
    ambient.set_key("AIDA_HEADLESS", "1");
    let bin = fx.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
case "$*" in
  *'--json headRefName -q'*) echo feature-2457 ;;
  *) echo '{"title":"fix (STORY-2457)","headRefName":"feature-2457","headRefOid":"abc","baseRefName":"main","baseRefOid":"def"}' ;;
esac
"#,
    );
    let environment = aida_core::exec_context::Environment::capture();
    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(
        environment.get("PATH").unwrap_or_default(),
    ));
    ambient.set_key("PATH", std::env::join_paths(paths).unwrap());
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let (storage, _) = review_story(&fx.main);
    let clone = super::s4_host_git_tests::leased_clone_on(&fx, "2548", "2548c1", "pr-2457");
    git_ok(
        &clone,
        &[
            "push",
            fx.origin.to_str().unwrap(),
            "HEAD:refs/heads/pr-2457",
        ],
    );
    git_ok(
        &clone,
        &[
            "push",
            fx.origin.to_str().unwrap(),
            "HEAD:refs/pull/2457/head",
        ],
    );
    set_owner(&fx.main, Some(dead_pid()));
    let lease = crate::list_leases(&fx.main).remove(0);
    let lease_path = crate::lease_path(&fx.main, &lease.id);
    let lease_before = std::fs::read(&lease_path).unwrap();
    let sha = git_ok(&clone, &["rev-parse", "HEAD"]);
    // Remote coverage inspection may refresh tracking refs; local branches and
    // the clone's retention pin must survive every admission refusal unchanged.
    let refs_before = git_ok(
        &fx.main,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads",
            "refs/aida/seats",
        ],
    );
    let store_before = serde_json::to_value(storage.load().unwrap()).unwrap();
    let queue_before = serde_json::to_value(
        storage
            .queue_list(crate::test_env::HERMETIC_TEST_USER, false)
            .unwrap(),
    )
    .unwrap();
    ambient.set_key("AIDA_TEST_PR_HEAD_SHA", &sha);
    let grant = crate::gate::seat_authority::test_support::mint_grant_for(
        &fx.main,
        crate::test_env::HERMETIC_TEST_USER,
        "advisor",
        &["reviewer"],
    );
    ambient.set_key(crate::gate::seat_authority::GRANT_ENV, grant);
    let incoming = fx.root.join("incoming");
    let target_file = fx.root.join("sync-target");
    let pulled = fx.root.join("pulled");
    let fake = fx.root.join("pull-aida");
    crate::test_exec::write_executable(&fake, format!(
        "#!/bin/sh\n[ \"$*\" = 'db sync --pull' ] || exit 42\ntouch '{}'\n[ -f '{}' ] || exit 44\ncp '{}' \"$(cat '{}')\"\n",
        pulled.display(), incoming.display(), incoming.display(), target_file.display(),
    ));
    let _exe = crate::kernel::test_aida_exe::set(fake);
    let verdict = crate::gate::review_verdict::verdict_path(&fx.main, "PR-2457");
    std::fs::create_dir_all(verdict.parent().unwrap()).unwrap();
    let claim = crate::coordination::claim_path(&fx.main.join(".aida-store"), "STORY-2457");
    std::fs::create_dir_all(claim.parent().unwrap()).unwrap();
    for mode in ["failed", "conclusive", "deferred"] {
        let _ = std::fs::remove_file(&incoming);
        let _ = std::fs::remove_file(&verdict);
        let _ = std::fs::remove_file(&claim);
        let _ = std::fs::remove_file(&pulled);
        if mode == "conclusive" {
            let identity = vec!["session:independent-reviewer".to_owned()];
            let receipt = crate::gate::review_authority::write_human_receipt(
                &sha, "PR-2457", &identity, false, true,
            )
            .unwrap();
            std::fs::write(&incoming, serde_json::json!({
                "verdict":"approved", "reviewed_sha":sha,
                "recorded_at":chrono::Utc::now().to_rfc3339(),
                "recorder_attestation":{"sha":sha,"human_at_tty":true,"receipt_id":receipt,"identity":identity}
            }).to_string()).unwrap();
            std::fs::write(&target_file, verdict.to_str().unwrap()).unwrap();
        } else if mode == "deferred" {
            let now = chrono::Utc::now().to_rfc3339();
            let holder: crate::coordination::Claim = serde_json::from_value(serde_json::json!({
                "scope":"STORY-2457","node_id":"remote-node","claim_id":"remote-implementer",
                "clone_path":"/remote","host":"remote-fixture-host","pid":1,"agent":"implementer",
                "started_at":now,"heartbeat_at":now,"ttl_secs":3600
            }))
            .unwrap();
            std::fs::write(&incoming, toml::to_string(&holder).unwrap()).unwrap();
            std::fs::write(&target_file, claim.to_str().unwrap()).unwrap();
        }
        let err = queue_work_sync_force(&storage, false, false, true).unwrap_err();
        let expected = match mode {
            "failed" => "pre-pickup pull failed",
            "conclusive" => "duplicate review is unnecessary",
            _ => "deferred: implementer lane live",
        };
        assert!(pulled.exists(), "{mode}: pull was never reached: {err:#}");
        assert!(err.to_string().contains(expected), "{mode}: {err:#}");
        assert!(clone.join(".git").exists());
        assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), sha);
        assert_eq!(std::fs::read(&lease_path).unwrap(), lease_before);
        assert_eq!(
            git_ok(
                &fx.main,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/heads",
                    "refs/aida/seats"
                ]
            ),
            refs_before
        );
        assert_eq!(
            serde_json::to_value(storage.load().unwrap()).unwrap(),
            store_before
        );
        assert_eq!(
            serde_json::to_value(
                storage
                    .queue_list(crate::test_env::HERMETIC_TEST_USER, false)
                    .unwrap()
            )
            .unwrap(),
            queue_before
        );
    }
    // Positive control: the same eligible clone is reclaimed after all gates pass.
    std::fs::remove_file(&claim).unwrap();
    queue_work_sync_force(&storage, true, true, true).unwrap();
    assert!(!clone.exists());
    assert!(!lease_path.exists());
}

// trace:BUG-2548 | ai:codex
#[test]
fn bug2548_source_lease_refuses_before_broken_store_remote_without_mutation() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    ambient.set_key("AIDA_HEADLESS", "1");
    let bin = fx.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
case "$*" in
  *'--json headRefName -q'*) echo feature-2457 ;;
  *) echo '{"title":"fix (STORY-2457)","headRefName":"feature-2457","headRefOid":"abc","baseRefName":"main","baseRefOid":"def","state":"OPEN","isDraft":false}' ;;
esac
"#,
    );
    let environment = aida_core::exec_context::Environment::capture();
    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(
        environment.get("PATH").unwrap_or_default(),
    ));
    ambient.set_key("PATH", std::env::join_paths(paths).unwrap());
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let (storage, _) = review_story(&fx.main);
    git_ok(
        &fx.main.join(".aida-store"),
        &[
            "remote",
            "add",
            "origin",
            "/nonexistent/bug-2548-source-lease-store",
        ],
    );
    let pulled = fx.root.join("source-store-pull-observed");
    let fake = fx.root.join("pull-aida");
    crate::test_exec::write_executable(&fake, format!(
        "#!/bin/sh\n[ \"$*\" = 'db sync --pull' ] || exit 42\ntouch '{}'\nexec git -C '{}' ls-remote origin\n",
        pulled.display(), fx.main.join(".aida-store").display(),
    ));
    let _exe = crate::kernel::test_aida_exe::set(fake);
    let path = crate::lease_path(&fx.main, "2548source");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let pid = std::process::id();
    let mut lease: crate::SessionLease = serde_json::from_value(serde_json::json!({
        "id":"2548source","scope":uuid::Uuid::new_v4().to_string(),"slug":"holder","owner":"fixture",
        "branch":"feature-2457","worktree_path":fx.main,"started_at":chrono::Utc::now(),
        "hostname":crate::coordination::hostname(),"role":"reviewer","active_pid":pid,
        "active_pid_start_time":crate::process_probe::process_start_identity(pid),
        "pid_namespace":crate::agent_registry::current_pid_namespace(),
        "holder_record":serde_json::to_string(&aida_core::proc_identity::HolderRecord::capture(pid)).unwrap()
    })).unwrap();
    let before_store = serde_json::to_value(storage.load().unwrap()).unwrap();
    let before_refs = git_ok(&fx.main, &["show-ref"]);
    for live in [true, false] {
        if !live {
            // A foreign namespace with no durable owner cannot establish death.
            lease.pid_namespace = Some(1);
            lease.active_pid = None;
            lease.active_pid_start_time = None;
            lease.holder_record = None;
        }
        std::fs::write(&path, toml::to_string(&lease).unwrap()).unwrap();
        assert!(crate::ownership::reader::lease_retained(&fx.main, &lease));
        let before = std::fs::read(&path).unwrap();
        let err = queue_work_launch_sync(&storage, true, false).unwrap_err();
        assert!(
            !pulled.exists(),
            "conflicting source lease must precede store access"
        );
        assert!(
            err.to_string().contains("before store pull"),
            "live={live}: {err:#}"
        );
        assert!(err.to_string().contains("feature-2457"), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(git_ok(&fx.main, &["show-ref"]), before_refs);
        assert_eq!(
            serde_json::to_value(storage.load().unwrap()).unwrap(),
            before_store
        );
        assert!(
            !crate::session_start::pickup_worktree_path(&fx.main, "pr-2457")
                .unwrap()
                .exists()
        );
    }
    // Explicit, credited implementer coexistence still passes preflight: the
    // broken remote is reached, proving the admission check is not overbroad.
    lease.role = Some("implementer".into());
    lease.pid_namespace = crate::agent_registry::current_pid_namespace();
    lease.active_pid = Some(pid);
    lease.active_pid_start_time = crate::process_probe::process_start_identity(pid);
    lease.holder_record =
        Some(serde_json::to_string(&aida_core::proc_identity::HolderRecord::capture(pid)).unwrap());
    std::fs::write(&path, toml::to_string(&lease).unwrap()).unwrap();
    let grant = crate::gate::seat_authority::test_support::mint_grant_for(
        &fx.main,
        crate::test_env::HERMETIC_TEST_USER,
        "advisor",
        &["reviewer"],
    );
    ambient.set_key(crate::gate::seat_authority::GRANT_ENV, grant);
    let err = queue_work_launch_sync(&storage, false, false).unwrap_err();
    assert!(
        err.to_string().contains("pre-pickup pull failed"),
        "{err:#}"
    );
    assert!(
        pulled.exists(),
        "coexistence must allow the store preflight"
    );
    assert!(path.exists());
}

/// The live BUG-2776 shape: the PR moved past a clean leftover review
/// checkout whose reviewer lease is ending-retained. Review-watch's reclaim
/// keeps it while dirty, process-held, merge-held or still owned, and ends
/// it (after collecting this PR's hold marker) once none of those apply.
// trace:BUG-2776 | ai:claude
#[test]
fn bug_2776_review_watch_reclaims_only_a_clean_exited_leftover_on_a_moved_head() {
    use crate::queue_cmd::{reclaim_retained_review_tree_with, RetainedReview};
    use crate::session_start::ReviewForge;
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    ambient.set_key("AIDA_TRUST_PID_NAMESPACE", "1");
    let gh = fx.root.join("fake-gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\nexit 1\n");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let store_root = fx.main.join(".aida-store");
    git_ok(&store_root, &["config", "user.email", "test@example.com"]);
    git_ok(&store_root, &["config", "user.name", "AIDA Test"]);
    let (storage, _status) = review_story(&fx.main);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    queue_work(&storage).unwrap();
    let mut lease = crate::list_leases(&fx.main).remove(0);
    let tree = lease.worktree_path.clone();
    let first_head = git_ok(&tree, &["rev-parse", "HEAD"]);
    std::fs::write(fx.main.join("README.md"), "moved PR head\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "moved PR head"]);
    let pr_head = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    let ended = std::cell::RefCell::new(Vec::<String>::new());
    let reclaim = |head: &str| {
        reclaim_retained_review_tree_with(&fx.main, ReviewForge::GitHub, 2457, head, |l| {
            ended.borrow_mut().push(l.id.clone());
            git_ok(
                &fx.main,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    l.worktree_path.to_str().unwrap(),
                ],
            );
            std::fs::remove_file(crate::lease_path(&fx.main, &l.id))?;
            Ok(())
        })
    };
    let kept = |head: &str| match reclaim(head) {
        RetainedReview::Kept(why) => why,
        other => panic!("checkout was not kept: {other:?}"),
    };
    // A lease neither stale nor ending-retained still owns the checkout.
    assert!(kept(&pr_head).starts_with(&format!("lease {}", lease.id)));
    // An ending-retained lease whose owner is still live keeps it too.
    lease.pr_head_sha = Some(first_head.clone());
    lease.ending_retained_at = Some(chrono::Utc::now());
    lease.active_pid = Some(std::process::id());
    lease.active_pid_start_time = None;
    lease.holder_record = None;
    lease.pid_namespace = crate::agent_registry::current_pid_namespace();
    std::fs::write(
        crate::lease_path(&fx.main, &lease.id),
        toml::to_string(&lease).unwrap(),
    )
    .unwrap();
    assert_eq!(
        crate::ownership::reader::current_lease_state(&lease),
        crate::LeaseState::Live
    );
    assert!(kept(&pr_head).starts_with(&format!("lease {} live", lease.id)));
    // The reviewer exited.
    lease.active_pid = Some(u32::MAX);
    lease.creator_pid = Some(u32::MAX);
    lease.active_pid_start_time = None;
    lease.creator_pid_start_time = None;
    std::fs::write(
        crate::lease_path(&fx.main, &lease.id),
        toml::to_string(&lease).unwrap(),
    )
    .unwrap();
    // The PR has not moved: nothing to reclaim for.
    assert_eq!(kept(&first_head), "checkout is at the current head");
    // Dirty.
    std::fs::write(tree.join("review-notes"), "keep me").unwrap();
    assert_eq!(kept(&pr_head), "dirty");
    std::fs::remove_file(tree.join("review-notes")).unwrap();
    // A live process in the checkout.
    let mut holder = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&tree)
        .spawn()
        .unwrap();
    let why = kept(&pr_head);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(why, format!("live pid {}", holder.id()));
    // Locked.
    git_ok(&fx.main, &["worktree", "lock", tree.to_str().unwrap()]);
    assert_eq!(kept(&pr_head), "lock");
    git_ok(&fx.main, &["worktree", "unlock", tree.to_str().unwrap()]);
    // A merge-hold marker that cannot be collected keeps the tree.
    let markers = tree.join(".aida/merge-holds");
    std::fs::create_dir_all(&markers).unwrap();
    std::fs::write(markers.join("PR-9999"), "unrelated hold\n").unwrap();
    assert_eq!(kept(&pr_head), "merge-hold");
    assert!(markers.join("PR-9999").exists());
    assert!(ended.borrow().is_empty());
    std::fs::remove_file(markers.join("PR-9999")).unwrap();
    // The exact shape: this PR's marker is collected first, then the lease ends.
    std::fs::write(markers.join("PR-2457"), "needs human review\n").unwrap();
    // trace:TASK-3921 | ai:claude
    assert_eq!(reclaim(&pr_head), RetainedReview::Reclaimed);
    assert_eq!(*ended.borrow(), [lease.id.clone()]);
    assert!(crate::gate::merge_hold_core::read_hold(&fx.main, 2457).is_some());
    assert!(!tree.exists());
    assert_eq!(reclaim(&pr_head), RetainedReview::Free);
}

/// The real reclaim shells out to `aida session end <lease> --yes --skip-ci`;
/// a refusal keeps the checkout and names the cause, so nothing dispatches.
/// The fake is installed through the `aida_exe_path` seam the reclaim
/// resolves `aida` with (it never consults PATH). No network.
// trace:TASK-3921 | ai:claude
#[test]
fn task_3921_real_reclaim_runs_session_end_and_keeps_the_tree_on_refusal() {
    use crate::queue_cmd::{reclaim_retained_review_tree, RetainedReview};
    use crate::session_start::ReviewForge;
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "reviewer", &[]);
    ambient.set_key("AIDA_TRUST_PID_NAMESPACE", "1");
    let gh = fx.root.join("fake-gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\nexit 1\n");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["init", "-q", ".aida-store"]);
    let store_root = fx.main.join(".aida-store");
    git_ok(&store_root, &["config", "user.email", "test@example.com"]);
    git_ok(&store_root, &["config", "user.name", "AIDA Test"]);
    let (storage, _status) = review_story(&fx.main);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", "HEAD:refs/pull/2457/head"],
    );
    queue_work(&storage).unwrap();
    let mut lease = crate::list_leases(&fx.main).remove(0);
    let tree = lease.worktree_path.clone();
    // The reviewer exited at the head it recorded; the PR moved on.
    lease.pr_head_sha = Some(git_ok(&tree, &["rev-parse", "HEAD"]));
    lease.ending_retained_at = Some(chrono::Utc::now());
    lease.active_pid = Some(u32::MAX);
    lease.creator_pid = Some(u32::MAX);
    lease.active_pid_start_time = None;
    lease.creator_pid_start_time = None;
    lease.holder_record = None;
    let lease_file = crate::lease_path(&fx.main, &lease.id);
    std::fs::write(&lease_file, toml::to_string(&lease).unwrap()).unwrap();
    std::fs::write(fx.main.join("README.md"), "moved PR head\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "moved PR head"]);
    let pr_head = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    let argv = fx.root.join("aida-argv");
    let aida = fx.root.join("fake-aida");
    crate::test_exec::write_executable(
        &aida,
        &format!(
            "#!/bin/sh\nprintf '%s ' \"$@\" > '{}'\necho 'seat busy: lease in use' >&2\nexit 3\n",
            argv.display()
        ),
    );
    let _aida = crate::kernel::test_aida_exe::set(aida);
    let result = reclaim_retained_review_tree(&fx.main, ReviewForge::GitHub, 2457, &pr_head);
    assert_eq!(
        std::fs::read_to_string(&argv).unwrap().trim_end(),
        format!("session end {} --yes --skip-ci", lease.id)
    );
    assert_eq!(
        result,
        RetainedReview::Kept(
            "reclaim check failed: session end refused: seat busy: lease in use".into()
        )
    );
    assert!(tree.exists() && lease_file.exists());
}
