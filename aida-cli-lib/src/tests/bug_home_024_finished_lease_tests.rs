//! BUG-HOME-024: finished sessions must not leave leases that block the next
//! review of the same PR.
//!
//!   * a dead lease whose worktree was deleted is released directly, with its
//!     stale git registration cleared, and no store write;
//!   * a live, unrecorded-owner, or still-present-worktree lease is kept;
//!   * a standalone reviewer's finished review (tree, lease, branch) is
//!     reaped once it exits with its verdict collected; one kept at exit
//!     keeps its lease, so the reap reclaims the tree after the merge;
//!   * a review pickup releases a dead gone-tree lease before its conflict
//!     check;
//!   * a session id `aida session leases` prints is accepted by `aida session
//!     end`, and a missing one is reported as a session id, not a branch.
//!
//! trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
use crate::{lease_path, leases_dir, resolve_session_to_end, unique_prefix_len, SessionLease};

fn lease_at(
    id: &str,
    scope: &str,
    worktree: &std::path::Path,
    branch: &str,
    creator_pid: Option<u32>,
) -> SessionLease {
    SessionLease {
        holder_record: None,
        pid_namespace: crate::agent_registry::current_pid_namespace(),
        tree_kind: Default::default(),
        id: id.to_string(),
        scope: scope.to_string(),
        slug: scope.to_lowercase(),
        owner: "u".into(),
        worktree_path: worktree.to_path_buf(),
        branch: branch.into(),
        started_at: chrono::Utc::now() - chrono::Duration::seconds(120),
        hostname: "h".into(),
        role: Some("reviewer".into()),
        creator_pid,
        creator_pid_start_time: None,
        active_pid: None,
        active_pid_start_time: None,
        creator_pid_ns: crate::gate::review_authority::origin_pid_ns(),
        active_pid_ns: crate::gate::review_authority::origin_pid_ns(),
        cargo_target_dir: None,
        parent_project_root: None,
        pr_head_sha: None,
        pr_base_sha: None,
        pr_base_ref: None,
        zen_intent_token: None,
        escalated_to_human: None,
        parent_branch: None,
        parent_branch_sha: None,
        review_verb: false,
        claim_verb: false,
        manual_enter_at: None,
        interrupted_at: None,
        interrupted_reason: None,
        ending_retained_at: None,
        ending_retained_reason: None,
        driver: None,
        child_grant_id: None,
        vendor_session_id: None,
        lane_jobs: None,
    }
}

/// A pid verifiably absent from the process table: a reaped child.
fn reaped_pid() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

fn git(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
    crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git")
}

fn committed_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    assert!(git(dir.path(), &["init", "-q"]).status.success());
    std::fs::write(dir.path().join("README.md"), "seed\n").unwrap();
    assert!(git(dir.path(), &["add", "README.md"]).status.success());
    assert!(git(
        dir.path(),
        &[
            "-c",
            "user.name=AIDA Test",
            "-c",
            "user.email=aida@example.test",
            "commit",
            "-qm",
            "seed",
        ],
    )
    .status
    .success());
    dir
}

fn write_lease(project_root: &std::path::Path, lease: &SessionLease) {
    std::fs::create_dir_all(leases_dir(project_root)).unwrap();
    std::fs::write(
        lease_path(project_root, &lease.id),
        toml::to_string_pretty(lease).unwrap(),
    )
    .unwrap();
}

/// The gone-tree release, judged by the same verdict `aida queue work`
/// computes for a blocking lease.
fn release_gone(project_root: &std::path::Path, lease: &SessionLease) -> bool {
    let recovery = crate::leases::stale_lease_recovery_for_lease(lease).verdict;
    crate::session_reap::release_gone_worktree_lease(project_root, lease, &recovery)
}

/// A linked worktree on `branch`, deleted by hand (git still lists it).
fn deleted_worktree(
    repo: &std::path::Path,
    holder: &std::path::Path,
    branch: &str,
) -> std::path::PathBuf {
    let path = holder.join(format!("wt-{branch}"));
    let added = git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            path.to_str().unwrap(),
        ],
    );
    assert!(added.status.success(), "{added:?}");
    std::fs::remove_dir_all(&path).unwrap();
    path
}

#[test]
fn dead_lease_with_deleted_worktree_is_released_and_its_branch_freed() {
    let repo = committed_repo();
    let holder = tempfile::tempdir().unwrap();
    let path = deleted_worktree(repo.path(), holder.path(), "pr-3106");
    let lease = lease_at(
        "01a189c10000",
        "PR-3106",
        &path,
        "pr-3106",
        Some(reaped_pid()),
    );
    write_lease(repo.path(), &lease);

    assert!(release_gone(repo.path(), &lease));
    assert!(!lease_path(repo.path(), &lease.id).exists());
    // The branch is no longer held by the missing tree, so a new review can
    // check it out again.
    let again = holder.path().join("wt-again");
    let readd = git(
        repo.path(),
        &["worktree", "add", "-q", again.to_str().unwrap(), "pr-3106"],
    );
    assert!(readd.status.success(), "{readd:?}");
}

#[test]
fn lease_whose_owner_is_alive_is_kept_even_with_its_worktree_gone() {
    let repo = committed_repo();
    let holder = tempfile::tempdir().unwrap();
    let path = deleted_worktree(repo.path(), holder.path(), "pr-1");
    let lease = lease_at(
        "01a189c20000",
        "PR-1",
        &path,
        "pr-1",
        Some(std::process::id()),
    );
    write_lease(repo.path(), &lease);

    assert!(!release_gone(repo.path(), &lease));
    assert!(lease_path(repo.path(), &lease.id).exists());
}

#[test]
fn lease_with_no_recorded_owner_is_kept() {
    let repo = committed_repo();
    let holder = tempfile::tempdir().unwrap();
    let path = deleted_worktree(repo.path(), holder.path(), "pr-2");
    let lease = lease_at("01a189c30000", "PR-2", &path, "pr-2", None);
    write_lease(repo.path(), &lease);

    assert!(!release_gone(repo.path(), &lease));
    assert!(lease_path(repo.path(), &lease.id).exists());
}

#[test]
fn sweep_releases_only_dead_leases_whose_worktree_is_gone() {
    let repo = committed_repo();
    let holder = tempfile::tempdir().unwrap();
    let gone = deleted_worktree(repo.path(), holder.path(), "pr-3");
    let present = holder.path().join("present");
    std::fs::create_dir_all(&present).unwrap();
    let dead_gone = lease_at("01a189c40000", "PR-3", &gone, "pr-3", Some(reaped_pid()));
    let dead_present = lease_at("01a189c50000", "PR-4", &present, "pr-4", Some(reaped_pid()));
    let advisory = lease_at(
        "01a189c60000",
        "PR-5",
        std::path::Path::new(""),
        "main",
        Some(reaped_pid()),
    );
    for l in [&dead_gone, &dead_present, &advisory] {
        write_lease(repo.path(), l);
    }

    let released = crate::session_reap::release_gone_worktree_leases(repo.path());
    assert_eq!(
        released,
        vec![("01a189c40000".to_string(), "PR-3".to_string())]
    );
    assert!(lease_path(repo.path(), &dead_present.id).exists());
    assert!(lease_path(repo.path(), &advisory.id).exists());
}

/// The automatic path: the quiet reap the drive tick runs releases a dead
/// gone-tree lease and reports it, without touching a live one.
#[test]
fn quiet_reap_releases_and_reports_a_dead_gone_tree_lease() {
    let repo = committed_repo();
    let holder = tempfile::tempdir().unwrap();
    let gone = deleted_worktree(repo.path(), holder.path(), "pr-6");
    let dead = lease_at("01a189c70000", "PR-6", &gone, "pr-6", Some(reaped_pid()));
    let live_tree = deleted_worktree(repo.path(), holder.path(), "pr-7");
    let live = lease_at(
        "01a189c80000",
        "PR-7",
        &live_tree,
        "pr-7",
        Some(std::process::id()),
    );
    for l in [&dead, &live] {
        write_lease(repo.path(), l);
    }

    let reap = crate::session_reap::reap_quiet_outcomes(repo.path());
    let reported: Vec<&str> = reap.leases.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(reported, vec![dead.id.as_str()], "{:?}", reap.leases);
    assert!(
        reap.leases[0].1.contains("worktree is gone"),
        "{:?}",
        reap.leases
    );
    assert!(!lease_path(repo.path(), &dead.id).exists());
    assert!(lease_path(repo.path(), &live.id).exists());
}

/// A primary checkout plus a clean review worktree `aida-pr-<pr>` on
/// `review/pr-<pr>`, held by a dead reviewer's lease that recorded the tree's
/// HEAD as the PR head. Returns `(tempdir, root, review tree, lease)`.
fn finished_review(
    pr: u32,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    SessionLease,
) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let root = base.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "AIDA Test"],
        &["config", "user.email", "aida@example.test"],
        &["config", "commit.gpgsign", "false"],
    ] {
        assert!(git(&root, args).status.success(), "git {args:?}");
    }
    std::fs::write(root.join("README.md"), "seed\n").unwrap();
    assert!(git(&root, &["add", "README.md"]).status.success());
    assert!(git(&root, &["commit", "-qm", "seed"]).status.success());
    // Like the real clone: per-checkout `.aida/` state is not tracked.
    std::fs::write(root.join(".git/info/exclude"), "/.aida/\n").unwrap();
    let review = base.join(format!("aida-pr-{pr}"));
    let branch = format!("review/pr-{pr}");
    let added = git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            review.to_str().unwrap(),
        ],
    );
    assert!(added.status.success(), "{added:?}");
    let head = String::from_utf8_lossy(&git(&review, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let mut lease = lease_at(
        &format!("01a18a6{pr:05}"),
        &format!("PR-{pr}"),
        &review,
        &branch,
        Some(reaped_pid()),
    );
    lease.review_verb = true;
    lease.pr_head_sha = Some(head);
    write_lease(&root, &lease);
    (tmp, root, review, lease)
}

fn local_branch_exists(root: &std::path::Path, branch: &str) -> bool {
    git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .status
    .success()
}

#[cfg(unix)]
#[test]
fn finished_review_with_a_collected_verdict_is_reaped_at_exit() {
    let (_tmp, root, review, lease) = finished_review(3107);
    // Another review sharing nothing with this one is left alone.
    let other = lease_at(
        "01a18a650000",
        "PR-3105",
        &root.join("aida-pr-3105"),
        "review/pr-3105",
        None,
    );
    write_lease(&root, &other);

    let ended = crate::queue_cmd::end_finished_review(&root, "pr-3107", &review, &lease.id, true);
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0].0, lease.id);
    assert!(ended[0].1.is_ok(), "{ended:?}");
    // Tree, lease, and review branch go together: nothing blocks the next
    // review of the PR, and nothing is left behind for after the merge.
    assert!(!review.exists());
    assert!(!lease_path(&root, &lease.id).exists());
    assert!(!local_branch_exists(&root, "review/pr-3107"));
    assert!(lease_path(&root, &other.id).exists());
    // The TASK-1955 reap has nothing left to do for this review, even with
    // the PR merged.
    let report = crate::session_reap::scan_reapable_with(&root, |_| Some(true));
    assert!(
        report.reapable.iter().all(|r| r.session != lease.id),
        "{report:?}"
    );
}

#[cfg(unix)]
#[test]
fn review_kept_at_exit_keeps_its_lease_and_is_reaped_after_merge() {
    let (_tmp, root, review, lease) = finished_review(3108);

    // No verdict collected: the recovery text points at the tree.
    let ended = crate::queue_cmd::end_finished_review(&root, "PR-3108", &review, &lease.id, false);
    assert!(ended[0].1.is_err(), "{ended:?}");
    assert!(review.exists());
    assert!(lease_path(&root, &lease.id).exists());

    // The kept lease is the dead-reviewer reap's handle: once the PR is
    // merged, the tree is reclaimed.
    let report = crate::session_reap::scan_reapable_with(&root, |pr| Some(pr == 3108));
    let row = report
        .reapable
        .iter()
        .find(|r| r.session == lease.id)
        .unwrap_or_else(|| panic!("kept review is reapable after merge: {report:?}"));
    let outcome = crate::session_reap::reap_one(&root, &lease, row.branch_tip.as_deref());
    assert!(!review.exists(), "review tree reclaimed: {outcome}");
    assert!(!lease_path(&root, &lease.id).exists());
}

#[cfg(unix)]
#[test]
fn dirty_review_tree_is_never_reaped_at_exit() {
    let (_tmp, root, review, lease) = finished_review(3109);
    std::fs::write(review.join("notes.txt"), "unsaved\n").unwrap();

    let ended = crate::queue_cmd::end_finished_review(&root, "PR-3109", &review, &lease.id, true);
    let why = ended[0].1.as_ref().unwrap_err();
    assert!(why.contains("uncommitted"), "{why}");
    assert!(review.join("notes.txt").exists());
    assert!(lease_path(&root, &lease.id).exists());
}

/// The `aida queue work PR-N --role reviewer` pickup's branch-conflict check
/// (BUG-HOME-034): a dead lease on the PR's source branch whose tree was
/// deleted by hand is released before the check, with no `session end` and
/// so no store write to contend on; a live one still blocks.
#[test]
fn review_pickup_releases_a_dead_gone_tree_lease_before_the_conflict_check() {
    let repo = committed_repo();
    let holder = tempfile::tempdir().unwrap();
    let dead_tree = deleted_worktree(repo.path(), holder.path(), "feature-x");
    let mut dead = lease_at(
        "01a18a700000",
        "BUG-7",
        &dead_tree,
        "feature-x",
        Some(reaped_pid()),
    );
    dead.role = Some("implementer".into());
    let live = lease_at(
        "01a18a710000",
        "BUG-8",
        &holder.path().join("wt-live"),
        "feature-x",
        Some(std::process::id()),
    );
    let elsewhere = lease_at(
        "01a18a720000",
        "BUG-9",
        &holder.path().join("wt-other"),
        "feature-y",
        Some(reaped_pid()),
    );
    for l in [&dead, &live, &elsewhere] {
        write_lease(repo.path(), l);
    }

    let conflicting = crate::session_start::review_branch_conflicts(repo.path(), "feature-x");
    let ids: Vec<&str> = conflicting.iter().map(|l| l.id.as_str()).collect();
    assert_eq!(ids, vec![live.id.as_str()]);
    assert!(!lease_path(repo.path(), &dead.id).exists());
    assert!(lease_path(repo.path(), &live.id).exists());
    assert!(lease_path(repo.path(), &elsewhere.id).exists());
}

#[test]
fn every_id_session_leases_prints_is_accepted_by_session_end() {
    // Two ids sharing an 8-char prefix print at 9 characters.
    let leases = vec![
        lease_at(
            "01a18a648aaa",
            "PR-1",
            std::path::Path::new("wt-a"),
            "pr-1",
            None,
        ),
        lease_at(
            "01a18a64d782",
            "PR-2",
            std::path::Path::new("wt-b"),
            "pr-2",
            None,
        ),
        lease_at(
            "01a18b000000",
            "PR-3",
            std::path::Path::new("wt-c"),
            "pr-3",
            None,
        ),
    ];
    let ids: Vec<&str> = leases.iter().map(|l| l.id.as_str()).collect();
    for l in &leases {
        let shown = &l.id[..unique_prefix_len(&l.id, &ids, 8)];
        let got = resolve_session_to_end(Some(shown), None, None, &leases, false).unwrap();
        assert_eq!(got.id, l.id, "printed id `{shown}`");
    }
}

#[test]
fn missing_session_id_is_reported_as_an_id_not_a_branch() {
    let leases = vec![lease_at(
        "01a18a64d782",
        "PR-2",
        std::path::Path::new("wt-b"),
        "pr-2",
        None,
    )];
    let err = resolve_session_to_end(Some("01a18a648"), None, None, &leases, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("No session with id `01a18a648`"), "{err}");
    assert!(!err.contains("branch"), "{err}");
    assert!(err.contains("aida session leases"), "{err}");

    // A branch-shaped miss keeps the branch error.
    let err = resolve_session_to_end(Some("feature-x"), None, None, &leases, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("No lease found for branch"), "{err}");
}

// trace:BUG-2710 | ai:codex
#[test]
fn bug_2710_deadline_finishes_one_session_before_yield_and_resume() {
    let repo = committed_repo();
    let holder = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for n in 1..=2 {
        let branch = format!("deadline-{n}");
        let tree = deleted_worktree(repo.path(), holder.path(), &branch);
        let lease = lease_at(
            &format!("dead{n}"),
            "PR-6",
            &tree,
            &branch,
            Some(reaped_pid()),
        );
        write_lease(repo.path(), &lease);
        ids.push(lease.id);
    }
    // Model a first session consuming the entire allowance. Advance the
    // clock only once its lease file has actually been released.
    let expired = || !lease_path(repo.path(), &ids[0]).exists();
    let first = super::reap_quiet(repo.path(), None, expired, |_| true);
    assert_eq!((first.visited, first.reaped), (1, 1));
    assert_eq!(first.next_session.as_ref(), Some(&ids[1]));
    assert!(lease_path(repo.path(), &ids[1]).exists());
    let listing = git(repo.path(), &["worktree", "list", "--porcelain"]);
    let listing = String::from_utf8(listing.stdout).unwrap();
    assert!(!listing.contains("refs/heads/deadline-1"));
    assert!(listing.contains("refs/heads/deadline-2"));
    let resume = first.next_session.as_deref();
    let rest = super::reap_quiet(repo.path(), resume, || false, |_| true);
    assert_eq!((rest.visited, rest.reaped, rest.next_session), (1, 1, None));
}

// trace:BUG-2710 | ai:codex
#[test]
fn bug_2710_ample_budget_matches_unbounded_reap_decisions() {
    for budgeted in [false, true] {
        let repo = committed_repo();
        let holder = tempfile::tempdir().unwrap();
        crate::test_env::write_project_config_fixture(
            repo.path(),
            "store_path = \".aida-store\"\n",
        );
        let mut req = aida_core::Requirement::new("finished".into(), String::new());
        req.spec_id = Some("BUG-2710".into());
        req.status = aida_core::RequirementStatus::Completed;
        let mut store = aida_core::RequirementsStore::default();
        store.requirements.push(req);
        let mut unfinished = aida_core::Requirement::new("unfinished".into(), String::new());
        unfinished.spec_id = Some("BUG-2711".into());
        store.requirements.push(unfinished);
        crate::test_env::home_fixture_storage(repo.path().join(".aida-store"))
            .save(&store)
            .unwrap();
        assert!(git(
            repo.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"]
        )
        .status
        .success());
        for id in ["dead1", "dirty2"] {
            let tree = holder.path().join(id);
            let added = git(
                repo.path(),
                &["worktree", "add", "-qb", id, tree.to_str().unwrap()],
            );
            assert!(added.status.success(), "{added:?}");
            let mut lease = lease_at(id, "BUG-2710", &tree, id, Some(reaped_pid()));
            lease.hostname = crate::coordination::hostname();
            write_lease(repo.path(), &lease);
        }
        let mut claim = lease_at(
            "later3",
            "BUG-2711",
            &holder.path().join("dead1"),
            "dead1",
            Some(reaped_pid()),
        );
        claim.claim_verb = true;
        claim.hostname = crate::coordination::hostname();
        write_lease(repo.path(), &claim);
        // A finished claim recorded while the same tree was on another
        // already-merged branch: off-branch at the start of the pass, so it
        // stays put even after dead1's reap removes the checkout.
        assert!(git(repo.path(), &["branch", "other4"]).status.success());
        let mut off = lease_at(
            "other4",
            "BUG-2710",
            &holder.path().join("dead1"),
            "other4",
            Some(reaped_pid()),
        );
        off.claim_verb = true;
        off.hostname = crate::coordination::hostname();
        write_lease(repo.path(), &off);
        let notes = holder.path().join("dirty2/notes");
        std::fs::write(&notes, "unsaved").unwrap();
        if budgeted {
            let progress = super::reap_quiet(repo.path(), None, || false, |_| true);
            assert_eq!(
                (progress.visited, progress.reaped, progress.next_session),
                (4, 1, None)
            );
        } else {
            let outcomes = super::reap_quiet_outcomes(repo.path());
            assert_eq!(outcomes.leases.len(), 1);
            assert_eq!(outcomes.leases[0].0, "dead1");
        }
        assert!(lease_path(repo.path(), "later3").exists());
        assert!(lease_path(repo.path(), "other4").exists());
        assert!(local_branch_exists(repo.path(), "other4"));
        assert!(!lease_path(repo.path(), "dead1").exists());
        assert!(!holder.path().join("dead1").exists());
        assert!(!local_branch_exists(repo.path(), "dead1"));
        assert!(lease_path(repo.path(), "dirty2").exists());
        assert!(local_branch_exists(repo.path(), "dirty2"));
        assert_eq!(std::fs::read_to_string(notes).unwrap(), "unsaved");
    }
}

// trace:BUG-2667 | ai:codex
#[test]
fn session_reap_defers_slow_terminal_evidence() {
    use std::time::{Duration, Instant};
    let (_tmp, root, tree, lease) = finished_review(2667);
    let id = Some(lease.id.as_str());
    let skipped = super::reap_quiet(&root, id, || true, |_| true);
    assert!(skipped.reaped == 0 && skipped.sub_phases.is_empty());
    assert_eq!(skipped.next_session.as_deref(), id);
    let deadline = Instant::now() + Duration::from_secs(4);
    let called = std::cell::Cell::new(false);
    let slow = |_| {
        called.set(true);
        let mut cmd = std::process::Command::new("/bin/sleep");
        cmd.arg("30");
        assert!(matches!(
            crate::forge_lookup::forge_lookup_output(cmd),
            Ok(None)
        ));
        None
    };
    let expired = || Instant::now() >= deadline;
    let deferred = crate::forge_lookup::with_forge_lookup_deadline_at(Some(deadline), || {
        super::reap_quiet_with(&root, id, expired, |_| true, super::reap_one, slow)
    });
    assert!(called.get() && Instant::now() < deadline + Duration::from_secs(3));
    assert_eq!(deferred.next_session, None);
    assert_eq!(deferred.reaped, 0);
    assert!(tree.exists() && lease_path(&root, &lease.id).exists());
    let terminal = |_| Some(true);
    let resumed = super::reap_quiet_with(&root, id, || false, |_| true, super::reap_one, terminal);
    let names: Vec<_> = resumed.sub_phases.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, ["gc", "list", "classify", "teardown", "orphan-pins"]);
    assert_eq!((resumed.reaped, resumed.next_session), (1, None));
}

// trace:BUG-2860 | ai:codex
#[test]
fn bug_2860_reloads_cursor_after_interruption() {
    use crate::shift::{load_reap_cursor, save_reap_cursor, state_path, REAP_CURSOR_FILE};
    use std::panic::{catch_unwind, panic_any, AssertUnwindSafe};
    let (_tmp, root, _, a) = finished_review(2860);
    let mut b = a.clone();
    b.id = "b2860".into();
    b.scope = "PR-2861".into();
    write_lease(&root, &b);
    let path = state_path(&root);
    let state = br#"{"reap_next_session":"legacy"}"#;
    std::fs::write(&path, state).unwrap();
    assert!(crate::shift::load_state(&path).unwrap().breaker.is_none());
    let path = path.with_file_name(REAP_CURSOR_FILE);
    let save = |next: Option<&str>| save_reap_cursor(&path, next);
    for (stop, cursor) in [
        (0, None),
        (2860, Some(&b.id)),
        (2861, None),
        (1, Some(&a.id)),
        (2860, Some(&b.id)),
    ] {
        let loaded = load_reap_cursor(&path);
        let first = std::cell::Cell::new(true);
        let expired = || {
            if stop == 0 && !first.replace(false) {
                panic_any(0_u32);
            }
            false
        };
        let classify = |pr| if stop != 1 { panic_any(pr) } else { Some(true) };
        let teardown = |_: &std::path::Path, l: &SessionLease, _: Option<&str>| {
            panic_any(if l.id == a.id { 1_u32 } else { 2 })
        };
        let resume = loaded.as_deref();
        let run = || super::reap_quiet_with(&root, resume, expired, save, teardown, classify);
        let result = catch_unwind(AssertUnwindSafe(run));
        assert_eq!(result.unwrap_err().downcast_ref::<u32>(), Some(&stop));
        assert_eq!(load_reap_cursor(&path), cursor.cloned());
    }

    let mut a = a;
    a.worktree_path = root.clone();
    write_lease(&root, &a);
    let classify = |pr| Some(pr == 2861);
    let teardown = super::reap_one;
    let expired = || !lease_path(&root, &b.id).exists();
    let result = super::reap_quiet_with(&root, None, expired, save, teardown, classify);
    assert_eq!(result.reaped, 1);
    assert_eq!(std::fs::read(state_path(&root)).unwrap(), state);
    let loaded = load_reap_cursor(&path);
    let cursor = loaded.as_deref();
    let result = super::reap_quiet_with(&root, cursor, || false, save, teardown, classify);
    assert_eq!((loaded, result.visited), (None, 1));
}

// trace:BUG-2860 | ai:codex
#[test]
fn bug_2860_restarts_from_listed_group_checkpoint() {
    use crate::shift::{load_reap_cursor, save_reap_cursor, state_path, REAP_CURSOR_FILE};
    use std::cell::{Cell, RefCell};
    let (_tmp, root, _, a) = finished_review(2860);
    for (id, pr, branch) in [("b", 2861, "bd"), ("c", 2862, "c"), ("d", 2863, "bd")] {
        let tree = root.join(branch);
        if !tree.exists() {
            let args = ["worktree", "add", "-qb", branch, branch];
            assert!(git(&root, &args).status.success());
        }
        let mut lease = a.clone();
        lease.id = id.into();
        lease.scope = format!("PR-{pr}");
        lease.branch = branch.into();
        lease.worktree_path = tree;
        write_lease(&root, &lease);
    }
    let path = state_path(&root);
    let path = path.with_file_name(REAP_CURSOR_FILE);
    assert!(save_reap_cursor(&path, Some(&a.id)));
    for (budget, calls, cursor, phases) in [
        (-1_i32, &[][..], Some(a.id.as_str()), 2),
        (5, &[2860, 2861, 2863][..], Some("b"), 3),
        (2, &[2861, 2863][..], Some("c"), 3),
        (2, &[2862, 2863][..], Some("d"), 4),
        (1, &[][..], None, 2),
    ] {
        let loaded = load_reap_cursor(&path);
        let remaining = Cell::new(budget.abs());
        let seen = RefCell::new(Vec::new());
        let save = |next: Option<&str>| {
            if budget < 0 {
                return save_reap_cursor(&path.join("blocked"), next);
            }
            assert!(save_reap_cursor(&path, next));
            remaining.set(if budget == 1 { 0 } else { remaining.get() });
            true
        };
        let teardown = |_: &std::path::Path, lease: &SessionLease, _: Option<&str>| {
            assert_eq!(lease.id, "c");
            "reaped".into()
        };
        let classify = |pr| {
            seen.borrow_mut().push(pr);
            remaining.set(remaining.get() - if pr == 2860 { 3 } else { 1 });
            Some(pr == 2862)
        };
        let deadline = || remaining.get() <= 0;
        let resume = loaded.as_deref();
        let result = super::reap_quiet_with(&root, resume, deadline, save, teardown, classify);
        assert_eq!(result.sub_phases.len(), phases);
        assert_eq!(seen.into_inner(), calls);
        assert_eq!(result.reaped, usize::from(calls.contains(&2862)));
        assert_eq!(result.next_session.as_deref(), cursor);
        assert_eq!(
            load_reap_cursor(&path),
            result.next_session,
            "cursor persisted with budget {budget}"
        );
    }
}

#[test]
fn bug_2860_review_drafts_skip_forge_and_are_rechecked_at_teardown() {
    use super::{reap_one, reap_quiet_with, scan_reapable_with};
    use crate::session_hygiene::{keep_items, HygieneOutcome};
    use std::fs;
    let (_tmp, root, tree, mut lease) = finished_review(28603);
    let verdicts = tree.join(".aida/review-verdicts");
    let draft = verdicts.join("draft-test/draft.json");
    fs::create_dir_all(draft.parent().unwrap()).unwrap();
    fs::write(&draft, "{}").unwrap();
    let no_forge = |_| panic!("unexpected forge call");
    let skip = || scan_reapable_with(&root, no_forge).skipped.remove(0).reason;
    assert!(skip().contains("unrecorded reviewer draft"));
    fs::rename(&draft, draft.with_file_name("recorded.json")).unwrap();
    fs::write(verdicts.join("draft-unreadable"), "").unwrap();
    assert!(skip().contains("could not be inspected"));
    fs::remove_file(verdicts.join("draft-unreadable")).unwrap();
    let failed = reap_quiet_with(
        &root,
        None,
        || false,
        |_| true,
        |_, _, _| "failed — test removal".into(),
        |pr| Some(pr == 28603),
    );
    let outcome = HygieneOutcome {
        reap: failed.outcomes,
        ..Default::default()
    };
    assert!(keep_items(&outcome, 24)[0].what.contains("test removal"));
    fs::write(draft, "{}").unwrap();
    let kept = reap_one(&root, &lease, lease.pr_head_sha.as_deref());
    assert!(kept.contains("unrecorded reviewer draft"));
    assert!(tree.is_dir());
    lease.creator_pid = Some(std::process::id());
    write_lease(&root, &lease);
    assert!(skip().contains("process is still running"));
}

#[test]
fn bug_2860_hygiene_resumes_and_protects_caches_after_yielding() {
    use crate::session_hygiene::{apply_bounded, finish_hygiene, HygieneOptions};
    use crate::shift::load_reap_cursor;
    use std::{fs, time::Instant};
    let (_tmp, root, first_tree, first) = finished_review(28604);
    fs::remove_dir_all(first_tree).unwrap();
    let mut later = first.clone();
    later.id = "later".into();
    later.worktree_path = root.join("missing-clone");
    later.tree_kind = crate::seat_clone::TreeKind::Clone;
    write_lease(&root, &later);
    let cursor = root.join(HYGIENE_CURSOR);
    let owned = root.join("target/worktrees/missing-clone");
    let orphan = owned.with_file_name("orphan");
    for cache in [&owned, &orphan] {
        fs::create_dir_all(cache).unwrap();
    }
    let opts = HygieneOptions {
        dry_run: false,
        idle_hours: 0,
    };
    let expired = || !lease_path(&root, &first.id).exists();
    let started = Instant::now();
    let run = || {
        let (_, report) = apply_bounded(&root, expired);
        finish_hygiene(root.clone(), &opts, started, Default::default(), report)
    };
    run().unwrap();
    assert_eq!(load_reap_cursor(&cursor), Some(later.id.clone()));
    assert!(owned.is_dir() && !orphan.exists());
    fs::write(lease_path(&root, "damaged"), "invalid = [").unwrap();
    fs::create_dir(&orphan).unwrap();
    run().unwrap();
    assert!(orphan.is_dir());
    write_lease(&root, &first);
    let (quiet, _) = apply_bounded(&root, || false);
    assert_eq!(quiet.leases[0].0, later.id);
    assert!(lease_path(&root, &first.id).exists());
}

use crate::session_hygiene::{apply_bounded, finish_hygiene, HygieneOptions, HygieneOutcome};
use std::path::{Path, PathBuf};
use std::{fs, time::Instant};

const HYGIENE_CURSOR: &str = ".aida/hygiene-reap-cursor";
const APPLY_NOW: HygieneOptions = HygieneOptions {
    dry_run: false,
    idle_hours: 0,
};

fn idle_cache(root: &Path, name: &str) -> PathBuf {
    let cache = root.join("target/worktrees").join(name);
    fs::create_dir_all(&cache).unwrap();
    cache
}

fn finish_test_hygiene(root: &Path, report: super::ReapReport) -> anyhow::Result<HygieneOutcome> {
    let (root, now) = (root.to_path_buf(), Instant::now());
    finish_hygiene(root, &APPLY_NOW, now, Default::default(), report)
}

#[test]
fn bug_2860_hygiene_preserves_concurrent_shift_checkpoint() {
    let (_tmp, root, tree, lease) = finished_review(28605);
    fs::remove_dir_all(tree).unwrap();
    let mut later = lease.clone();
    later.id = "later".into();
    write_lease(&root, &later);
    let shift = root.join(".aida/shift-reap-cursor");
    fs::write(&shift, "0").unwrap();
    let first = lease_path(&root, &lease.id);
    apply_bounded(&root, || {
        if first.exists() {
            return false;
        }
        fs::write(&shift, "new-shift").unwrap();
        true
    });
    let cursor = root.join(HYGIENE_CURSOR);
    assert_eq!(fs::read(&shift).unwrap(), b"new-shift");
    assert_eq!(fs::read(&cursor).unwrap(), b"later");

    apply_bounded(&root, || false);
    assert_eq!(fs::read(&shift).unwrap(), b"new-shift");
    assert!(fs::read(cursor).unwrap().is_empty());
}

#[test]
fn bug_2860_hygiene_reports_checkpoint_refusal_and_recovers() {
    assert_checkpoint_refusal(false);
}

#[test]
fn bug_2860_hygiene_reports_transient_checkpoint_refusal() {
    assert_checkpoint_refusal(true);
}

fn assert_checkpoint_refusal(transient: bool) {
    use crate::session_hygiene::apply_bounded_with;
    let (_tmp, root, tree, lease) = finished_review(28606);
    fs::remove_dir_all(tree).unwrap();
    let path = root.join(HYGIENE_CURSOR);
    fs::create_dir(&path).unwrap();
    fs::create_dir(root.join(".aida/shift-reap-cursor")).unwrap();
    let orphan = idle_cache(&root, "orphan");
    let write = |cursor: &Path, next: Option<&str>| {
        let result = crate::shift::write_reap_cursor(cursor, next);
        if transient && result.is_err() {
            fs::remove_dir(cursor).unwrap();
        }
        result
    };
    let (_, report) = apply_bounded_with(&root, || false, write);
    let error = finish_test_hygiene(&root, report).unwrap_err().to_string();
    for expected in [
        path.to_str().unwrap(),
        "Is a directory",
        "aida session hygiene",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    let lease_file = lease_path(&root, &lease.id);
    assert!(lease_file.exists() && !orphan.exists());
    if transient {
        assert_eq!(fs::read_to_string(&path).unwrap(), lease.id);
    } else {
        fs::remove_dir(path).unwrap();
    }
    let (_, report) = apply_bounded(&root, || false);
    finish_test_hygiene(&root, report).unwrap();
    assert!(!lease_file.exists());
}

#[test]
fn bug_2860_hygiene_protects_late_clone_caches() {
    let kept = [
        late_clone_cache_kept(true, false),
        late_clone_cache_kept(true, true),
        late_clone_cache_kept(false, false),
    ];
    assert_eq!(kept, [true; 3], "during scan, only in scan, after scan");
}

fn late_clone_cache_kept(during_scan: bool, disappear: bool) -> bool {
    use std::cell::Cell;
    let (_tmp, root, tree, mut lease) = finished_review(28607);
    fs::remove_file(lease_path(&root, &lease.id)).unwrap();
    let clone = tree.with_file_name("private-clone");
    let args = ["clone", "-q", ".", clone.to_str().unwrap()];
    assert!(git(&root, &args).status.success());
    lease.worktree_path = clone;
    lease.tree_kind = crate::seat_clone::TreeKind::Clone;
    let owned = idle_cache(&root, "private-clone");
    let orphan = idle_cache(&root, "orphan");
    let listed = Cell::new(false);
    let (_, report) = apply_bounded(&root, || {
        if during_scan && !listed.replace(true) {
            write_lease(&root, &lease);
        }
        false
    });
    if during_scan {
        assert!(report.skipped.iter().any(|row| row.session == lease.id));
    } else {
        write_lease(&root, &lease);
    }
    if disappear {
        fs::remove_file(lease_path(&root, &lease.id)).unwrap();
    }
    finish_test_hygiene(&root, report).unwrap();
    assert!(!orphan.exists());
    owned.is_dir()
}

#[test]
fn bug_2860_hygiene_refuses_reclaim_after_lease_corruption() {
    use crate::session_hygiene::render_summary;
    let (_tmp, root, _, _) = finished_review(28608);
    let orphan = idle_cache(&root, "orphan");
    let (_, report) = apply_bounded(&root, || false);
    fs::write(lease_path(&root, "damaged"), "invalid = [").unwrap();
    let outcome = finish_test_hygiene(&root, report).unwrap();
    assert!(orphan.is_dir());
    let summary = render_summary(&outcome, false);
    assert!(summary.contains("skipped") && summary.contains("damaged"));
}

#[test]
fn bug_2860_reap_renders_kept_draft_without_forge() {
    let (_tmp, root, tree, mut lease) = finished_review(28609);
    let draft = tree.join(".aida/review-verdicts/draft-test/draft.json");
    fs::create_dir_all(draft.parent().unwrap()).unwrap();
    fs::write(&draft, "{}").unwrap();
    let review = lease.scope.clone();
    lease.id = "other".into();
    lease.scope = "TASK-999999".into();
    lease.review_verb = false;
    write_lease(&root, &lease);
    let report = super::scan_reapable_with(&root, |_| panic!("unexpected forge call"));
    assert!(report.reapable.is_empty() && report.skipped.len() == 2);
    assert!(report.skipped.iter().all(|row| !row.spec_finished));
    let output = super::render_kept(&report, false);
    let path = draft.to_str().unwrap();
    assert!(output.contains("Left in place (1)") && output.contains(&review));
    assert!(output.contains(path) && output.contains("record it"));
    assert!(output.contains("(1 session(s)") && !output.contains(&lease.scope));
    assert!(super::render_kept(&report, true).is_empty());
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json.as_object().unwrap().len(), 2);
}

#[test]
fn bug_2860_hygiene_lists_salvage_before_reclaim() {
    use crate::session_hygiene::finish_hygiene_with;
    let (tmp, root, tree, mut lease) = finished_review(28610);
    lease.review_verb = false;
    lease.scope = "TASK-999999".into();
    write_lease(&root, &lease);
    let dirty = tree.join("unsaved.txt");
    let epoch = std::time::SystemTime::UNIX_EPOCH;
    let file = fs::File::create(&dirty).unwrap();
    file.set_modified(epoch).unwrap();
    let orphan = idle_cache(&root, "orphan");
    let (_, report) = apply_bounded(&root, || false);
    let remove = |path: &Path| {
        assert_eq!(path, orphan);
        fs::rename(&dirty, tmp.path().join("saved"))?;
        fs::remove_dir_all(path)
    };
    let (opts, now, outcome) = (&APPLY_NOW, Instant::now(), Default::default());
    let result = finish_hygiene_with(root, opts, now, outcome, report, remove);
    assert!(!orphan.exists() && !dirty.exists());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("salvageable work") && error.contains(&lease.id[..8]));
}

#[test]
fn bug_2860_resumed_night_shift_looks_up_no_cache_names() {
    let (_tmp, root, _, mut lease) = finished_review(28611);
    lease.tree_kind = crate::seat_clone::TreeKind::Clone;
    for id in ["earlier", "later"] {
        lease.id = id.into();
        write_lease(&root, &lease);
    }
    let shift = super::reap_quiet(&root, Some("later"), || false, |_| true);
    assert!(shift.visited > 0 && !shift.skipped.is_empty());
    assert!(shift.clone_cache_names.is_empty());
}
