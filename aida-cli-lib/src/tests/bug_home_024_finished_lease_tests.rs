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
        folded: Vec::new(),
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
fn bug_2860_linear_600_leases() {
    use std::path::PathBuf;

    const LEASES: usize = 600;
    let tmp = committed_repo();
    let root = tmp.path();
    let id = |i| format!("lease-{i:03}");
    let other_host = format!("{}-other", crate::coordination::hostname());
    for i in 0..LEASES {
        let tree = match i % 8 {
            3 | 5 => PathBuf::new(),
            0 | 4 | 7 => root.join(format!("triple-{}", i / 8)),
            2 | 6 => root.join(format!("pair-{}", i / 8)),
            _ => root.join(format!("unique-{i}")),
        };
        if !tree.as_os_str().is_empty() {
            std::fs::create_dir_all(&tree).unwrap();
        }
        // Foreign-host protected trees and ownerless branchless leases both
        // produce skips without per-lease Git or forge lookups.
        let mut lease = lease_at(&id(i), "PR-2860", &tree, "main", None);
        lease.hostname = other_host.clone();
        write_lease(root, &lease);
    }

    super::SIBLING_CANDIDATES.with(|count| count.set(0));
    let result = super::reap_quiet_with(
        root,
        None,
        || false,
        |_| true,
        |_, _, _| panic!("protected fixture lease reached teardown"),
        |_| panic!("protected fixture lease reached the forge"),
    );
    assert!(result.reached_end);
    assert_eq!((result.visited, result.reaped), (LEASES, 0));
    let seen: Vec<_> = result.skipped.into_iter().map(|row| row.session).collect();
    let expected: Vec<_> = (0..LEASES)
        .step_by(8)
        .flat_map(|base| [0, 4, 7, 1, 2, 6, 3, 5].map(|offset| id(base + offset)))
        .collect();
    assert_eq!(seen, expected);
    let candidates = super::SIBLING_CANDIDATES.with(std::cell::Cell::get);
    eprintln!("examined {candidates} sibling candidates for {LEASES} leases");
    assert!(
        (LEASES..=3 * LEASES).contains(&candidates),
        "examined {candidates} sibling candidates for {LEASES} leases, expected {LEASES}–{}",
        3 * LEASES,
    );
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

use crate::session_hygiene::{
    apply_bounded, finish_hygiene, reclaim, render_summary, HygieneOptions, CURSOR,
};
use crate::shift::{load_reap_cursor, save_reap_cursor};
use std::time::{Duration, Instant};
use std::{cell::Cell, fs, path::Path};

const PIN: &str = "refs/aida/seats/hygiene-orphan";
const APPLY: HygieneOptions = HygieneOptions {
    dry_run: false,
    idle_hours: 0,
};

fn gone(root: &Path, id: &str) -> std::path::PathBuf {
    write_lease(
        root,
        &lease_at(id, "TASK-999", &root.join(id), id, Some(reaped_pid())),
    );
    lease_path(root, id)
}

fn hygiene_fixture<const N: usize>(ids: [&str; N]) -> (tempfile::TempDir, [std::path::PathBuf; N]) {
    let repo = committed_repo();
    let paths = ids.map(|id| gone(repo.path(), id));
    (repo, paths)
}

fn cache(root: &Path, name: &str) -> std::path::PathBuf {
    let path = root.join("target/worktrees").join(name);
    fs::create_dir_all(&path).unwrap();
    path
}

fn kept_clone(root: &Path, creator_pid: Option<u32>) -> SessionLease {
    let mut lease = lease_at("0", "TASK-999", &root.join("owned"), "c", creator_pid);
    lease.tree_kind = crate::seat_clone::TreeKind::Clone;
    lease
}

fn after_removal(path: &Path) -> impl Fn() -> Instant + '_ {
    let start = Instant::now();
    move || start + Duration::from_secs(if path.exists() { 0 } else { 71 })
}

fn clock_jump(after: usize, seconds: u64) -> impl Fn() -> Instant {
    let (start, calls) = (Instant::now(), Cell::new(0));
    move || {
        let count = calls.replace(calls.get() + 1);
        start + Duration::from_secs(if count < after { 0 } else { seconds })
    }
}

fn pin_exists(root: &Path) -> bool {
    git(root, &["rev-parse", "--verify", PIN]).status.success()
}

#[test]
fn bug_2860_hygiene_releases_pins_after_sessions() {
    let (repo, [lease]) = hygiene_fixture(["a"]);
    let root = repo.path();
    assert!(git(root, &["update-ref", PIN, "HEAD"]).status.success());
    let outcome = apply_bounded(root, after_removal(&lease), |path, next| {
        assert!(pin_exists(root), "pin pass ran before the cursor write");
        save_reap_cursor(path, next)
    });
    assert!(!lease.exists());
    assert!(render_summary(&outcome, false).contains("released 1; 0 left"));
}

#[test]
fn bug_2860_hygiene_pin_timeout_leaves_sessions_their_budget() {
    let (repo, [a, b]) = hygiene_fixture(["a", "b"]);
    let root = repo.path();
    assert!(git(root, &["update-ref", PIN, "HEAD"]).status.success());
    let (saved, pin_clock) = (Cell::new(false), clock_jump(1, 31));
    let session_clock = after_removal(&a);
    let now = || {
        if saved.get() {
            pin_clock()
        } else {
            session_clock()
        }
    };
    let outcome = apply_bounded(root, now, |path, next| {
        assert!(save_reap_cursor(path, next));
        saved.set(next == Some("b"));
        true
    });
    assert!(pin_exists(root) && !a.exists() && b.exists());
    assert_eq!(load_reap_cursor(&root.join(CURSOR)).as_deref(), Some("b"));
    assert!(render_summary(&outcome, false).contains("1 left (1 not reached in time)"));
}

#[test]
fn bug_2860_hygiene_resumes_without_touching_shift_cursor() {
    let (repo, [a, b]) = hygiene_fixture(["a", "b"]);
    let root = repo.path();
    let shift = root.join(".aida/shift-reap-cursor");
    fs::write(&shift, b"unchanged\n").unwrap();
    let partial = apply_bounded(root, after_removal(&a), save_reap_cursor);
    assert!(render_summary(&partial, false).contains("the next run continues there"));
    assert!(!a.exists() && b.exists());
    assert_eq!(load_reap_cursor(&root.join(CURSOR)).as_deref(), Some("b"));
    gone(root, "aa");
    let tail = apply_bounded(root, Instant::now, save_reap_cursor);
    assert!(render_summary(&tail, false).contains("the next run starts at the first session"));
    let complete = apply_bounded(root, Instant::now, save_reap_cursor);
    assert!(!render_summary(&complete, false).contains("the next run"));
    assert!(!b.exists());
    assert_eq!(fs::read(shift).unwrap(), b"unchanged\n");
}

#[test]
fn bug_2860_hygiene_cursor_handles_changed_session_ids() {
    let (repo, [a, b, c]) = hygiene_fixture(["a", "b", "c"]);
    let root = repo.path();
    apply_bounded(root, after_removal(&a), save_reap_cursor);
    fs::remove_file(b).unwrap();
    let added = gone(root, "aa");
    apply_bounded(root, Instant::now, save_reap_cursor);
    assert!(added.exists() && !c.exists());
    for cursor in ["z", "bad\n"] {
        let a = gone(root, "a");
        fs::write(root.join(CURSOR), cursor).unwrap();
        apply_bounded(root, Instant::now, save_reap_cursor);
        assert!(!a.exists(), "{cursor:?}");
    }
}

#[test]
fn bug_2860_hygiene_reports_cursor_failure_and_recovers() {
    let (repo, [lease]) = hygiene_fixture(["a"]);
    let root = repo.path();
    let cursor = root.join(CURSOR);
    fs::create_dir(&cursor).unwrap();
    let outcome = apply_bounded(root, Instant::now, save_reap_cursor);
    assert!(!render_summary(&outcome, false).contains("the next run"));
    let err = finish_hygiene(root, &APPLY, Instant::now(), outcome).unwrap_err();
    assert!(err.to_string().contains(cursor.to_str().unwrap()) && lease.exists());
    fs::remove_dir(cursor).unwrap();
    apply_bounded(root, Instant::now, save_reap_cursor);
    assert!(!lease.exists());
}

#[test]
fn bug_2860_hygiene_keeps_caches_until_a_complete_pass() {
    let (repo, [a, _]) = hygiene_fixture(["a", "b"]);
    let root = repo.path();
    write_lease(root, &kept_clone(root, None));
    let owned = cache(root, "owned");
    let orphan = cache(root, "orphan");
    let clocks: [&dyn Fn() -> Instant; 4] = [
        &clock_jump(1, 171),
        &after_removal(&a),
        &Instant::now,
        &Instant::now,
    ];
    let deadline = Instant::now() + Duration::from_secs(10);
    for (round, now) in clocks.into_iter().enumerate() {
        let mut outcome = apply_bounded(root, now, save_reap_cursor);
        reclaim(root, &APPLY, deadline, &mut outcome);
        assert_eq!(orphan.exists(), round < 3);
        assert!(owned.exists());
    }
}

#[test]
fn bug_2860_hygiene_slow_scanner_still_checks_one_session_per_run() {
    let repo = committed_repo();
    let root = repo.path();
    for id in ["a", "b", "c"] {
        write_lease(
            root,
            &lease_at(id, "TASK-999", root, "main", Some(std::process::id())),
        );
    }
    for (id, next) in [("a", Some("b")), ("b", Some("c")), ("c", None)] {
        let outcome = apply_bounded(root, clock_jump(3, 171), save_reap_cursor);
        assert_eq!(outcome.scan_skipped.len(), 1);
        assert_eq!(outcome.scan_skipped[0].session, id);
        assert!(render_summary(&outcome, false).contains("visited 1 session(s)"));
        assert_eq!(load_reap_cursor(&root.join(CURSOR)).as_deref(), next);
    }
}

#[test]
fn bug_2860_hygiene_slow_save_for_a_gone_worktree_still_moves_on() {
    let (repo, [a, b]) = hygiene_fixture(["a", "b"]);
    for next in [Some("b"), None] {
        let (start, spent) = (Instant::now(), Cell::new(0));
        let now = || start + Duration::from_secs(spent.get());
        apply_bounded(repo.path(), now, |path, id| {
            spent.set(171);
            save_reap_cursor(path, id)
        });
        assert!(a.exists() && b.exists(), "removed after the time was up");
        assert_eq!(load_reap_cursor(&repo.path().join(CURSOR)).as_deref(), next);
    }
    // An MCP claim that goes away during the save is left alone.
    let claim = crate::mcp_claim::mcp_claim_path(&leases_dir(repo.path()), "TASK-999");
    fs::rename(&a, &claim).unwrap();
    let outcome = apply_bounded(repo.path(), Instant::now, |path, id| {
        let _ = fs::remove_file(&claim);
        save_reap_cursor(path, id)
    });
    assert!(outcome.reap.iter().all(|row| row.0 == "b"), "{outcome:?}");
}

#[test]
fn bug_2860_hygiene_checks_mcp_claim_and_refuses_replacements() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = crate::seat_clone::publication_fixture();
    let root = &fx.main;
    let clone = fx
        .root
        .join(format!("{}hygiene", crate::seat_clone::CLONE_DIR_PREFIX));
    crate::seat_clone::create(root, &clone, "feat", "origin/main").unwrap();
    crate::test_env::write_project_config_fixture(
        root,
        "store_path = \".aida-store\"\n\n[forge]\nprovider = \"github\"\n",
    );
    let mut req = aida_core::Requirement::new("finished".into(), String::new());
    req.spec_id = Some("BUG-2860".into());
    req.status = aida_core::RequirementStatus::Completed;
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    crate::test_env::home_fixture_storage(root.join(".aida-store"))
        .save(&store)
        .unwrap();
    crate::test_exec::write_executable(
        &fx.root.join("gh"),
        r#"#!/bin/sh
case " $* " in
  *" --state merged "*" -q "*) printf '5485\tmerged\thttps://example.invalid/5485\tfeat\n';;
  *" --state all "*) echo '[]';;
esac
"#,
    );
    let _path = crate::test_env::EnvVarGuard::prepend_path(&fx.root);
    let mut lease = lease_at("a2860", "BUG-2860", &clone, "feat", None);
    lease.active_pid = Some(reaped_pid());
    lease.tree_kind = crate::seat_clone::TreeKind::Clone;
    let path = crate::mcp_claim::mcp_claim_path(&leases_dir(root), &lease.scope);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = toml::to_string(&lease).unwrap();
    lease.id = "different".into();
    let replacement = toml::to_string(&lease).unwrap();
    fs::write(&path, &original).unwrap();
    assert_eq!(super::reap_quiet(root, None, || false, |_| true).reaped, 0);
    for before_read in [true, false] {
        let (calls, now) = (Cell::new(0), Instant::now());
        let replace = || fs::write(&path, &replacement).unwrap();
        let outcome = apply_bounded(
            root,
            || {
                if before_read && calls.replace(calls.get() + 1) == 1 {
                    replace();
                }
                now
            },
            |cursor, next| {
                if !before_read && next == Some("a2860") {
                    replace();
                }
                save_reap_cursor(cursor, next)
            },
        );
        assert!(outcome.reap.is_empty() && clone.exists(), "{outcome:?}");
        let stored = fs::read_to_string(&path).unwrap();
        assert_eq!(stored, replacement, "{outcome:?}");
        fs::write(&path, &original).unwrap();
    }
    let outcome = apply_bounded(root, Instant::now, save_reap_cursor);
    assert!(!clone.exists(), "{outcome:?}");
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

#[test]
fn bug_2860_hygiene_rechecks_late_and_damaged_leases_before_reclaim() {
    let (repo, _) = hygiene_fixture(["a"]);
    let root = repo.path();
    let path = lease_path(root, "0");
    let valid = toml::to_string(&kept_clone(root, Some(reaped_pid()))).unwrap();
    let observed = [valid.as_str(), "["].map(|body| {
        let owned = cache(root, "owned");
        let orphan = cache(root, "orphan");
        let mut outcome = apply_bounded(root, Instant::now, |cursor, next| {
            if next.is_none() {
                fs::write(&path, body).unwrap();
            }
            save_reap_cursor(cursor, next)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        reclaim(root, &APPLY, deadline, &mut outcome);
        let named_damage = render_summary(&outcome, false).contains("0.toml");
        (owned.is_dir(), orphan.is_dir(), named_damage)
    });
    assert_eq!(observed, [(true, false, false), (true, true, true)]);
}
