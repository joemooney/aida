//! BUG-777: recovering an orphaned lease that blocks `aida queue work`.
//!
//! Before this change, a lease minted by an ALREADY-EXITED session kept
//! owning the scope, and all three escapes the error suggested were bad in
//! that state (`--resume` had no session to re-attach to, `--steal` threatened
//! a worktree the operator could not evaluate, `aida session end` no-op'd
//! non-interactively). These tests pin the replacement contract:
//!
//!   * a lease whose owning process is verifiably gone + a CLEAN worktree is
//!     reclaimable — the one `--force-claim` verb takes it;
//!   * a lease whose owning process is LIVE is never reclaimable;
//!   * a gone-owner lease with a DIRTY worktree refuses and names what is
//!     uncommitted;
//!   * every refusal message states the worktree's clean/dirty state, so
//!     "work there is lost unless committed" is evaluable in place.
//!
//! Liveness is asserted against real pids (a reaped child = verifiably dead;
//! this test process = verifiably alive) and real `git status` readings, with
//! NO absolute timestamps anywhere — lease ages are computed relative to now.
//!
//! trace:BUG-777 | ai:claude
use super::*;
// Keep test-only reader imports in the test file. trace:TASK-3428 | ai:codex
use crate::leases::{auto_release_decision_for_lease, stale_lease_recovery_for_lease};

/// A worktree-backed implementer lease at `worktree`, minted `age_secs` ago
/// (relative to now — never a fixed wall-clock instant, which would rot into
/// a time bomb as staleness thresholds move).
fn lease_at(
    worktree: &std::path::Path,
    age_secs: i64,
    creator_pid: Option<u32>,
    active_pid: Option<u32>,
) -> SessionLease {
    SessionLease {
        holder_record: None,
        pid_namespace: crate::agent_registry::current_pid_namespace(),
        tree_kind: Default::default(),
        id: "019f8357abcd".to_string(),
        scope: "TASK-5".to_string(),
        slug: "task-5".to_string(),
        owner: "u".into(),
        worktree_path: worktree.to_path_buf(),
        branch: "task-5-orphan".into(),
        started_at: chrono::Utc::now() - chrono::Duration::seconds(age_secs),
        hostname: "h".into(),
        role: Some("implementer".into()),
        creator_pid,
        creator_pid_start_time: None,
        active_pid,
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

/// A pid that is verifiably NOT in the process table: spawn a trivial child,
/// wait for it to exit (so it is reaped, not a zombie), and hand back its pid.
/// Falls back to a high unlikely pid if spawning is unavailable.
fn reaped_pid() -> u32 {
    let mut child = match std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return 4_194_303,
    };
    let pid = child.id();
    let _ = child.wait();
    pid
}

/// An initialized git repo with no changes → `git status --porcelain` empty.
fn clean_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["init", "-q"])
        .status();
    assert!(ok.map(|s| s.success()).unwrap_or(false), "git init failed");
    dir
}

fn committed_repo() -> tempfile::TempDir {
    let dir = clean_repo();
    std::fs::write(dir.path().join("README.md"), "seed\n").unwrap();
    for args in [
        vec!["add", "README.md"],
        vec![
            "-c",
            "user.name=AIDA Test",
            "-c",
            "user.email=aida@example.test",
            "commit",
            "-qm",
            "seed",
        ],
    ] {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .status();
        assert!(ok.map(|s| s.success()).unwrap_or(false), "git failed");
    }
    dir
}

fn add_worktree(project_root: &std::path::Path, branch: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("worktree tempdir");
    let path = dir.path().to_path_buf();
    std::fs::remove_dir(&path).unwrap();
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["worktree", "add", "-q", "-b", branch])
        .arg(&path)
        .status();
    assert!(
        ok.map(|s| s.success()).unwrap_or(false),
        "git worktree add failed"
    );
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

/// (a) The canonical BUG-777 state: the owning session exited and left a lease
/// behind over a clean worktree. That must classify as reclaimable, which is
/// exactly what lets `--force-claim` release it and take the scope.
#[test]
fn gone_owner_with_clean_worktree_is_reclaimable() {
    let repo = clean_repo();
    let lease = lease_at(repo.path(), 120, Some(reaped_pid()), None);
    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(
        report.verdict,
        StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: false
        },
        "a dead-owner lease over a clean worktree must be reclaimable"
    );
    assert!(report.dirty.is_empty());
}

/// The same state where the worktree itself was already removed — still
/// reclaimable, and flagged so the message can say there is nothing to lose.
#[test]
fn gone_owner_with_missing_worktree_is_reclaimable() {
    let path = {
        let repo = clean_repo();
        repo.path().to_path_buf()
        // repo dropped here → directory removed
    };
    let lease = lease_at(&path, 120, Some(reaped_pid()), None);
    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(
        report.verdict,
        StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: true
        }
    );
}

/// (b) A lease whose owning process is LIVE is never reclaimable — no
/// recovery flag may reap it, even though its worktree is clean.
#[test]
fn live_owner_is_not_reclaimable_even_with_a_clean_worktree() {
    let repo = clean_repo();
    // This test process is, by construction, alive.
    let lease = lease_at(repo.path(), 120, Some(std::process::id()), None);
    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(
        report.verdict,
        StaleLeaseRecovery::Live,
        "a lease backed by a running process must never be reapable"
    );
}

/// A live `active_pid` pins the lease too — that is the field `aida ps` reads
/// first, so the recovery verdict cannot disagree with the ps table.
#[test]
fn live_active_pid_is_not_reclaimable() {
    let repo = clean_repo();
    let lease = lease_at(
        repo.path(),
        120,
        Some(reaped_pid()),
        Some(std::process::id()),
    );
    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(report.verdict, StaleLeaseRecovery::Live);
}

/// (c) A gone-owner lease whose worktree carries uncommitted work refuses,
/// and the report carries the entries so the refusal can name them.
#[test]
fn gone_owner_with_dirty_worktree_refuses_and_names_the_uncommitted_state() {
    let repo = clean_repo();
    std::fs::write(repo.path().join("wip.rs"), "// unfinished work\n").unwrap();
    let lease = lease_at(repo.path(), 120, Some(reaped_pid()), None);
    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(
        report.verdict,
        StaleLeaseRecovery::StaleDirty { dirty_entries: 1 },
        "uncommitted work must block reclaim, not be silently discarded"
    );
    assert!(
        report.dirty_sample().contains("wip.rs"),
        "the refusal must name what is uncommitted, got: {}",
        report.dirty_sample()
    );
}

/// A lease that recorded no pid at all cannot be PROVEN dead — absence of
/// evidence is not evidence of absence (BUG-752), so it refuses rather than
/// being force-claimable.
#[test]
fn lease_without_any_recorded_pid_is_not_reclaimable() {
    let repo = clean_repo();
    let lease = lease_at(repo.path(), 120, None, None);
    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(report.verdict, StaleLeaseRecovery::UnknownLiveness);
}

/// (d) The clause every blocking message embeds must state the worktree's
/// clean/dirty verdict — the whole point of the fix is that
/// "work there is lost unless committed" becomes evaluable in place.
#[test]
fn worktree_state_phrase_reports_clean_dirty_or_missing() {
    let clean = StaleLeaseRecoveryReport {
        verdict: StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: false,
        },
        dirty: Vec::new(),
        worktree_exists: true,
        in_use: None,

        base_verdict: StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: false,
        },
    };
    assert!(
        clean.worktree_state_phrase().contains("CLEAN"),
        "got: {}",
        clean.worktree_state_phrase()
    );

    let dirty = StaleLeaseRecoveryReport {
        verdict: StaleLeaseRecovery::StaleDirty { dirty_entries: 2 },
        dirty: vec![" M src/a.rs".into(), "?? src/b.rs".into()],
        worktree_exists: true,
        in_use: None,

        base_verdict: StaleLeaseRecovery::StaleDirty { dirty_entries: 2 },
    };
    let phrase = dirty.worktree_state_phrase();
    assert!(phrase.contains("DIRTY"), "got: {phrase}");
    assert!(
        phrase.contains('2'),
        "must count the changes, got: {phrase}"
    );

    let gone = StaleLeaseRecoveryReport {
        verdict: StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: true,
        },
        dirty: Vec::new(),
        worktree_exists: false,
        in_use: None,

        base_verdict: StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: true,
        },
    };
    assert!(
        gone.worktree_state_phrase().contains("GONE"),
        "got: {}",
        gone.worktree_state_phrase()
    );
}

/// The uncommitted-entry rendering is bounded — a worktree with dozens of
/// changes must not paste a wall of text into one error line.
#[test]
fn dirty_sample_is_bounded_and_reports_the_overflow() {
    let report = StaleLeaseRecoveryReport {
        verdict: StaleLeaseRecovery::StaleDirty { dirty_entries: 9 },
        dirty: (0..9).map(|i| format!("?? f{i}.rs")).collect(),
        worktree_exists: true,
        in_use: None,

        base_verdict: StaleLeaseRecovery::StaleDirty { dirty_entries: 9 },
    };
    let sample = report.dirty_sample();
    assert!(sample.contains("f0.rs"));
    assert!(sample.contains("+4 more"), "got: {sample}");
    assert!(!sample.contains("f8.rs"), "got: {sample}");
}

#[test]
fn phase_retry_releases_dead_clean_predecessor_lease() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "pr-1700");
    let mut lease = lease_at(worktree.path(), 5, Some(reaped_pid()), None);
    lease.id = "019f906clean".to_string();
    lease.scope = "PR-1700".to_string();
    lease.slug = "pr-1700".to_string();
    lease.branch = "pr-1700".to_string();
    lease.role = Some("reviewer".to_string());
    write_lease(project.path(), &lease);

    release_dead_phase_predecessor_leases(
        project.path(),
        "PR-1700",
        auto_complete::Phase::Reviewer,
    )
    .expect("clean dead predecessor lease should be released");

    assert!(
        !lease_path(project.path(), &lease.id).exists(),
        "lease file should be removed"
    );
}

#[test]
fn phase_retry_dirty_dead_predecessor_parks_with_typed_cause() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "pr-1700-dirty");
    std::fs::write(worktree.path().join("wip.rs"), "// unfinished\n").unwrap();
    let mut lease = lease_at(worktree.path(), 5, Some(reaped_pid()), None);
    lease.id = "019f906dirty".to_string();
    lease.scope = "PR-1700".to_string();
    lease.slug = "pr-1700".to_string();
    lease.branch = "pr-1700-dirty".to_string();
    lease.role = Some("reviewer".to_string());
    write_lease(project.path(), &lease);

    let err = release_dead_phase_predecessor_leases(
        project.path(),
        "PR-1700",
        auto_complete::Phase::Reviewer,
    )
    .expect_err("dirty dead predecessor lease should park the retry");

    assert_eq!(err.kind, auto_complete::FailureKind::CacheLocked);
    assert!(
        err.reason
            .contains(worktree.path().to_string_lossy().as_ref()),
        "reason should name the dirty worktree: {}",
        err.reason
    );
    assert!(
        err.reason.contains("wip.rs"),
        "reason should name dirty entries: {}",
        err.reason
    );
}

#[test]
fn implementer_retry_reclaims_dirty_dead_predecessor_and_preserves_worktree() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "story-993");
    let wip = worktree.path().join("wip.rs");
    std::fs::write(&wip, "// attempt 1 WIP\n").unwrap();
    let mut lease = lease_at(worktree.path(), 5, Some(reaped_pid()), None);
    lease.id = "019f908dirty".to_string();
    lease.scope = "STORY-993".to_string();
    lease.slug = "story-993".to_string();
    lease.branch = "story-993".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    let target = reclaim_implementer_retry_predecessor(project.path(), "STORY-993")
        .expect("dirty dead implementer predecessor should be reclaimable")
        .expect("retry should return the original branch/worktree");

    assert_eq!(target.0, "story-993");
    assert_eq!(target.1, worktree.path());
    assert_eq!(target.2, lease.id);
    assert!(
        wip.exists(),
        "retry reclaim must preserve uncommitted attempt-1 work"
    );
    assert!(
        !lease_path(project.path(), &lease.id).exists(),
        "old lease should be removed so the retry can force-claim the scope"
    );
}

#[test]
fn implementer_retry_reclaims_dead_active_pid_even_when_creator_pid_is_live() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "story-1111");
    let wip = worktree.path().join("wip.rs");
    std::fs::write(&wip, "// attempt 1 WIP\n").unwrap();
    let mut lease = lease_at(
        worktree.path(),
        5,
        Some(std::process::id()),
        Some(reaped_pid()),
    );
    lease.id = "019f911child".to_string();
    lease.scope = "BUG-1111".to_string();
    lease.slug = "bug-1111".to_string();
    lease.branch = "story-1111".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    let target = reclaim_implementer_retry_predecessor(project.path(), "BUG-1111")
        .expect("dead child pid should be reclaimable despite live creator pid")
        .expect("retry should return the original branch/worktree");

    assert_eq!(target.0, "story-1111");
    assert_eq!(target.1, worktree.path());
    assert_eq!(target.2, lease.id);
    assert!(
        wip.exists(),
        "retry reclaim must preserve uncommitted attempt-1 work"
    );
    assert!(
        !lease_path(project.path(), &lease.id).exists(),
        "old lease should be removed so retry re-enters the same dirty worktree"
    );
}

#[test]
fn implementer_retry_live_predecessor_is_typed_lease_conflict() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "story-993-live");
    let mut lease = lease_at(worktree.path(), 5, Some(std::process::id()), None);
    lease.id = "019f908live".to_string();
    lease.scope = "STORY-993".to_string();
    lease.slug = "story-993".to_string();
    lease.branch = "story-993-live".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    let err = reclaim_implementer_retry_predecessor_with(
        project.path(),
        "STORY-993",
        0,
        std::time::Duration::ZERO,
        |lease| stale_lease_recovery_for_lease(lease),
        |_| {},
    )
    .expect_err("live predecessor must not be reclaimed");

    assert_eq!(err.kind, auto_complete::FailureKind::LeaseConflict);
    assert!(err.reason.contains(&lease.id[..8]), "{}", err.reason);
    assert!(
        err.reason
            .contains(worktree.path().to_string_lossy().as_ref()),
        "{}",
        err.reason
    );
    assert!(
        lease_path(project.path(), &lease.id).exists(),
        "live lease must remain in place"
    );
}

#[test]
fn implementer_retry_reprobes_live_predecessor_then_reclaims_after_death() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "story-993-racy-death");
    let mut lease = lease_at(worktree.path(), 5, Some(std::process::id()), None);
    lease.id = "019f908race".to_string();
    lease.scope = "STORY-993".to_string();
    lease.slug = "story-993".to_string();
    lease.branch = "story-993-racy-death".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    let mut verdicts = vec![
        StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: false,
        },
        StaleLeaseRecovery::Live,
    ];
    let mut sleeps = Vec::new();
    let target = reclaim_implementer_retry_predecessor_with(
        project.path(),
        "STORY-993",
        3,
        std::time::Duration::from_millis(7),
        |_| {
            let verdict = verdicts.pop().expect("expected a scripted verdict");
            StaleLeaseRecoveryReport {
                base_verdict: verdict.clone(),
                verdict,
                dirty: Vec::new(),
                worktree_exists: true,
                in_use: None,
            }
        },
        |delay| sleeps.push(delay),
    )
    .expect("retry should reclaim after the predecessor dies inside the grace window")
    .expect("retry should return the predecessor branch/worktree");

    assert_eq!(target.0, "story-993-racy-death");
    assert_eq!(target.1, worktree.path());
    assert_eq!(target.2, lease.id);
    assert_eq!(sleeps, vec![std::time::Duration::from_millis(7)]);
    assert!(
        !lease_path(project.path(), &lease.id).exists(),
        "old lease should be removed after the later dead-owner verdict"
    );
}

#[test]
fn implementer_retry_refuses_when_predecessor_stays_live_after_reprobes() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "story-993-still-live");
    let mut lease = lease_at(worktree.path(), 5, Some(std::process::id()), None);
    lease.id = "019f908still".to_string();
    lease.scope = "STORY-993".to_string();
    lease.slug = "story-993".to_string();
    lease.branch = "story-993-still-live".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    let mut sleeps = Vec::new();
    let err = reclaim_implementer_retry_predecessor_with(
        project.path(),
        "STORY-993",
        2,
        std::time::Duration::from_millis(11),
        |_| StaleLeaseRecoveryReport {
            verdict: StaleLeaseRecovery::Live,
            dirty: Vec::new(),
            worktree_exists: true,
            in_use: None,

            base_verdict: StaleLeaseRecovery::Live,
        },
        |delay| sleeps.push(delay),
    )
    .expect_err("a genuinely live predecessor must still block the retry");

    assert_eq!(err.kind, auto_complete::FailureKind::LeaseConflict);
    assert!(err.reason.contains("2 liveness re-probe"), "{}", err.reason);
    assert_eq!(
        sleeps,
        vec![
            std::time::Duration::from_millis(11),
            std::time::Duration::from_millis(11)
        ]
    );
    assert!(
        lease_path(project.path(), &lease.id).exists(),
        "live lease must remain in place"
    );
}

// ============================================================================
// BUG-1285: a drain restart cannot reclaim its own previous run's orphaned
// lease, and a correct refusal must not burn a transient retry.
// ============================================================================

/// (a) The exact incident shape: a fresh drain launch's very first phase-1
/// attempt (not an in-run retry) finds a predecessor lease its own previous,
/// now-dead run left on this same scope. `release_dead_phase_predecessor_leases`
/// — the same identity-aware reclaim `run_implementer` now calls before
/// spawning — must release a dead/clean predecessor even for `Phase::Implementer`,
/// exactly as it already does for `Phase::Reviewer`.
// trace:BUG-1285 | ai:claude
#[test]
fn fresh_implementer_launch_reclaims_dead_clean_predecessor_lease() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "task-168");
    let mut lease = lease_at(worktree.path(), 5, Some(reaped_pid()), None);
    lease.id = "019fb1285clean".to_string();
    lease.scope = "TASK-168".to_string();
    lease.slug = "task-168".to_string();
    lease.branch = "task-168".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    release_dead_phase_predecessor_leases(
        project.path(),
        "TASK-168",
        auto_complete::Phase::Implementer,
    )
    .expect("a provably-dead predecessor lease must not block a fresh claim");

    assert!(
        !lease_path(project.path(), &lease.id).exists(),
        "the dead predecessor lease should be released, not just tolerated"
    );
}

/// (b) When the dead-owner lease's worktree is dirty, the fresh launch still
/// refuses (uncommitted work is never silently discarded) — but as a typed,
/// shelvable failure naming the worktree, not a phantom "could not match the
/// orchestrated session" message.
// trace:BUG-1285 | ai:claude
#[test]
fn fresh_implementer_launch_refuses_dirty_dead_predecessor_with_typed_cause() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "task-168-dirty");
    std::fs::write(worktree.path().join("wip.rs"), "// unfinished\n").unwrap();
    let mut lease = lease_at(worktree.path(), 5, Some(reaped_pid()), None);
    lease.id = "019fb1285dirty".to_string();
    lease.scope = "TASK-168".to_string();
    lease.slug = "task-168".to_string();
    lease.branch = "task-168-dirty".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    let err = release_dead_phase_predecessor_leases(
        project.path(),
        "TASK-168",
        auto_complete::Phase::Implementer,
    )
    .expect_err("a dirty dead predecessor must refuse, not silently discard work");

    assert_eq!(err.kind, auto_complete::FailureKind::CacheLocked);
    assert!(err.reason.contains("wip.rs"), "{}", err.reason);
}

/// (b) Diagnostic: a same-scope lease whose holder is verifiably DEAD is
/// named — id, scope, and "dead" — not folded into a bare id list. Classified
/// as `LeaseConflict`, which [`auto_complete::is_transient_retry_cause`] does
/// NOT recognize, so this refusal does not spend a transient retry.
// trace:BUG-1285 | ai:claude
#[test]
fn scope_conflict_failure_names_dead_holder_and_does_not_spend_a_retry() {
    let repo = clean_repo();
    let mut lease = lease_at(repo.path(), 30, Some(reaped_pid()), None);
    lease.id = "019fb1285ded0".to_string();
    lease.scope = "TASK-168".to_string();
    write_lease(repo.path(), &lease);

    let failure = scope_conflict_lease_failure(repo.path(), "TASK-168")
        .expect("a same-scope lease on disk must be diagnosed, not ignored");

    assert_eq!(failure.kind, auto_complete::FailureKind::LeaseConflict);
    assert!(
        !auto_complete::is_transient_retry_cause(failure.kind.cause_slug()),
        "a correct lease-conflict refusal must not consume the transient retry \
         budget — cause_slug was {:?}",
        failure.kind.cause_slug()
    );
    assert!(
        failure.reason.contains(&lease.id[..8]),
        "message should name the holding lease: {}",
        failure.reason
    );
    assert!(
        failure.reason.contains("TASK-168"),
        "message should name the scope: {}",
        failure.reason
    );
    assert!(
        failure.reason.contains("is dead"),
        "message should state the holder's liveness: {}",
        failure.reason
    );
    assert!(
        failure.reason.contains("--force-claim") && failure.reason.contains("--resume"),
        "message should name both recovery paths: {}",
        failure.reason
    );
}

/// A same-scope lease whose holder is LIVE is named as alive, not dead — the
/// message must reflect the true liveness signal, not assume death just
/// because a conflict exists.
// trace:BUG-1285 | ai:claude
#[test]
fn scope_conflict_failure_names_live_holder() {
    let repo = clean_repo();
    let mut lease = lease_at(repo.path(), 30, Some(std::process::id()), None);
    lease.id = "019fb1285live0".to_string();
    lease.scope = "TASK-168".to_string();
    write_lease(repo.path(), &lease);

    let failure = scope_conflict_lease_failure(repo.path(), "TASK-168")
        .expect("a same-scope lease on disk must be diagnosed");

    assert_eq!(failure.kind, auto_complete::FailureKind::LeaseConflict);
    assert!(
        failure.reason.contains("is alive"),
        "a live holder must be reported as alive, not dead: {}",
        failure.reason
    );
}

/// (identity-aware, not a bare pid check) A lease recording a pid that is
/// CURRENTLY alive but whose recorded kernel start time does NOT match that
/// pid's actual start time — the pid-recycling hazard TASK-1284 exists to
/// catch — must still classify as dead. A bare `kill(pid, 0)`-style check
/// would get this wrong.
// trace:BUG-1285 trace:TASK-1284 | ai:claude
#[test]
fn scope_conflict_failure_is_identity_aware_not_a_bare_pid_check() {
    let repo = clean_repo();
    let mut lease = lease_at(repo.path(), 30, Some(std::process::id()), None);
    lease.id = "019fb1285recy0".to_string();
    lease.scope = "TASK-168".to_string();
    // A recorded start time that cannot possibly match this live process's
    // real kernel start time — simulates the pid having been recycled since
    // the lease was minted.
    lease.creator_pid_start_time = Some("1999-01-01T00:00:00+00:00".to_string());
    write_lease(repo.path(), &lease);

    let failure = scope_conflict_lease_failure(repo.path(), "TASK-168")
        .expect("a same-scope lease on disk must be diagnosed");

    assert!(
        failure.reason.contains("is dead"),
        "a mismatched start-time must be treated as a different (dead) process \
         despite the pid matching a currently-live process: {}",
        failure.reason
    );
}

/// Missing start-time data (a legacy lease, or a platform that cannot report
/// one) degrades to the plain pid-only check rather than refusing to answer.
// trace:BUG-1285 trace:TASK-1284 | ai:claude
#[test]
fn scope_conflict_failure_degrades_to_pid_only_when_start_time_missing() {
    let repo = clean_repo();
    let mut lease = lease_at(repo.path(), 30, Some(std::process::id()), None);
    lease.id = "019fb1285legacy".to_string();
    lease.scope = "TASK-168".to_string();
    lease.creator_pid_start_time = None;
    write_lease(repo.path(), &lease);

    let failure = scope_conflict_lease_failure(repo.path(), "TASK-168")
        .expect("a same-scope lease on disk must be diagnosed");

    assert!(
        failure.reason.contains("is alive"),
        "with no recorded start time, a live pid alone must read alive: {}",
        failure.reason
    );
}

/// No lease on disk holds the target scope — the diagnostic must not
/// fabricate a conflict, leaving the caller's existing bare-id-list message
/// standing.
// trace:BUG-1285 | ai:claude
#[test]
fn scope_conflict_failure_is_none_when_no_lease_holds_the_scope() {
    let repo = clean_repo();
    let mut lease = lease_at(repo.path(), 30, Some(reaped_pid()), None);
    lease.id = "019fb1285other".to_string();
    lease.scope = "OTHER-SPEC".to_string();
    write_lease(repo.path(), &lease);

    assert!(
        scope_conflict_lease_failure(repo.path(), "TASK-168").is_none(),
        "an unrelated-scope lease on disk must not be reported as a conflict"
    );
}

/// Kills the child on drop so a failed assertion never leaks a `sleep`.
struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// BUG-1947: a lease whose recorded owner is dead, over a clean worktree, is
/// the textbook "dormant / reclaimable" case. But if a live process is still
/// using that worktree (a build left running, a sibling agent), every
/// automatic release path must treat the lease as occupied: neither
/// classifier may call it dormant or recoverable, the shared cleanup must keep
/// the lease AND the tree, and a sweep loop must stop rather than spin.
/// Killing the process makes the very same lease reclaimable again.
// trace:BUG-1947 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_1947_a_worktree_a_live_process_uses_is_never_auto_released() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "bug-1947-held");
    let mut lease = lease_at(worktree.path(), 3600, Some(reaped_pid()), None);
    lease.id = "019f1947held".to_string();
    lease.scope = "PR-1947".to_string();
    lease.slug = "pr-1947".to_string();
    lease.branch = "bug-1947-held".to_string();
    write_lease(project.path(), &lease);
    let lease_file = lease_path(project.path(), &lease.id);
    // Same knobs as crash-resume: release regardless of the mtime clock, so
    // only the process check can keep the lease live.
    let mut cfg = orchestrator::OrchestratorConfig::default();
    cfg.auto_release_dormant_leases = true;
    cfg.stale_lease_threshold_minutes = 0;

    let child = KillOnDrop(
        std::process::Command::new("sleep")
            .arg("600")
            .current_dir(worktree.path())
            .spawn()
            .expect("spawn sleep"),
    );
    let pid = child.0.id();

    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(report.verdict, StaleLeaseRecovery::Live);
    let phrase = report.worktree_state_phrase();
    assert!(phrase.contains(&format!("pid {pid}")), "{phrase}");
    assert_eq!(
        auto_release_decision_for_lease(project.path(), &lease, &cfg),
        orchestrator::AutoReleaseDecision::Live,
    );

    assert!(!force_cleanup_lease(project.path(), &lease));
    assert!(lease_file.exists(), "the lease must still occupy the scope");
    assert!(worktree.path().exists(), "the worktree must survive");

    // Sweep loops terminate (no 16-iteration spin) and keep everything.
    release_dead_leases_for_resume(project.path(), "PR-1947");
    release_dead_phase_predecessor_leases(
        project.path(),
        "PR-1947",
        auto_complete::Phase::Reviewer,
    )
    .expect("a live predecessor is left for the conflict path, not an error");
    assert!(lease_file.exists() && worktree.path().exists());

    drop(child);
    assert_eq!(
        stale_lease_recovery_for_lease(&lease).verdict,
        StaleLeaseRecovery::ReclaimableClean {
            worktree_missing: false
        },
        "once the process is gone the same lease is reclaimable"
    );
    release_dead_phase_predecessor_leases(
        project.path(),
        "PR-1947",
        auto_complete::Phase::Reviewer,
    )
    .expect("dead, clean, unheld predecessor is released");
    assert!(!lease_file.exists());
}

/// BUG-1947: the implementer phase-1 retry only drops the dead predecessor's
/// lease RECORD and relaunches into the very same worktree; nothing is removed
/// or reset. So a process attempt 1 left running there (an orphaned
/// `cargo test`) must not turn the retry into a lease conflict. The in-use
/// override still makes the report's `verdict` Live for destructive paths;
/// the retry judges the predecessor by `base_verdict`.
// trace:BUG-1947 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_1947_implementer_retry_reclaims_a_dead_predecessor_despite_an_orphaned_process() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "story-1947-orphan");
    std::fs::write(worktree.path().join("attempt1.rs"), "// wip\n").unwrap();
    let mut lease = lease_at(worktree.path(), 3600, Some(reaped_pid()), None);
    lease.id = "019f1947orph".to_string();
    lease.scope = "STORY-1947".to_string();
    lease.slug = "story-1947".to_string();
    lease.branch = "story-1947-orphan".to_string();
    lease.role = Some("implementer".to_string());
    write_lease(project.path(), &lease);

    let orphan = KillOnDrop(
        std::process::Command::new("sleep")
            .arg("600")
            .current_dir(worktree.path())
            .spawn()
            .expect("spawn sleep"),
    );

    let report = stale_lease_recovery_for_lease(&lease);
    assert_eq!(report.verdict, StaleLeaseRecovery::Live, "destructive view");
    assert!(
        matches!(report.base_verdict, StaleLeaseRecovery::StaleDirty { .. }),
        "owner-liveness view: {:?}",
        report.base_verdict
    );

    let mut sleeps = Vec::new();
    let target = reclaim_implementer_retry_predecessor_with(
        project.path(),
        "STORY-1947",
        2,
        std::time::Duration::from_millis(1),
        stale_lease_recovery_for_lease,
        |delay| sleeps.push(delay),
    )
    .expect("an orphaned process must not block the record-only reclaim")
    .expect("retry should return the predecessor branch/worktree");

    assert_eq!(target.0, "story-1947-orphan");
    assert_eq!(target.1, worktree.path());
    assert!(sleeps.is_empty(), "no liveness re-probe was needed");
    assert!(!lease_path(project.path(), &lease.id).exists());
    assert!(
        worktree.path().join("attempt1.rs").exists(),
        "attempt-1 work is reused in place, never reset"
    );
    drop(orphan);
}

/// BUG-1930: phase 1 exited cleanly (result event seen, child reaped), but
/// `aida queue work` minted the lease in-process, so its `creator_pid` is the
/// still-running orchestrator and a claude launch recorded no `active_pid`.
/// The retry must reclaim on the first probe instead of re-probing a "live"
/// owner until it gives up with a lease conflict.
// trace:BUG-1930 | ai:claude
#[test]
fn implementer_retry_reclaims_clean_exit_predecessor_on_first_probe() {
    let project = committed_repo();
    let worktree = add_worktree(project.path(), "bug-1930-clean-exit");
    let mut lease = lease_at(worktree.path(), 5, Some(std::process::id()), None);
    lease.id = "019f930clean".to_string();
    lease.scope = "BUG-1930".to_string();
    lease.slug = "bug-1930".to_string();
    lease.branch = "bug-1930-clean-exit".to_string();
    lease.role = Some("implementer".to_string());
    lease.creator_pid_start_time = process_probe::process_start_identity(std::process::id());
    write_lease(project.path(), &lease);

    let mut sleeps = Vec::new();
    let target = reclaim_implementer_retry_predecessor_with(
        project.path(),
        "BUG-1930",
        3,
        std::time::Duration::from_millis(7),
        |lease| implementer_retry_predecessor_recovery(lease, std::process::id()),
        |delay| sleeps.push(delay),
    )
    .expect("a cleanly exited predecessor must not be a lease conflict")
    .expect("retry should return the predecessor branch/worktree");

    assert_eq!(target.0, "bug-1930-clean-exit");
    assert_eq!(target.1, worktree.path());
    assert!(
        sleeps.is_empty(),
        "reclaimed only after re-probes: {sleeps:?}"
    );
    assert!(
        !lease_path(project.path(), &lease.id).exists(),
        "old lease should be removed so the retry can force-claim the scope"
    );
}

/// BUG-1930: the clean-exit shortcut only covers a lease this orchestrator
/// minted with no recorded vendor child. Another creator, a recorded
/// `active_pid`, or a recycled pid (start time differs) keeps the normal
/// liveness verdict.
// trace:BUG-1930 | ai:claude
#[test]
fn returned_phase_child_shortcut_is_narrow() {
    let dir = tempfile::tempdir().unwrap();
    let me = std::process::id();
    let own = lease_at(dir.path(), 5, Some(me), None);
    assert!(lease_minted_by_returned_phase_child(&own, me, Some("t0")));

    let other = lease_at(dir.path(), 5, Some(me + 1), None);
    assert!(!lease_minted_by_returned_phase_child(
        &other,
        me,
        Some("t0")
    ));

    let with_child = lease_at(dir.path(), 5, Some(me), Some(me + 1));
    assert!(!lease_minted_by_returned_phase_child(
        &with_child,
        me,
        Some("t0")
    ));

    let mut recycled = lease_at(dir.path(), 5, Some(me), None);
    recycled.creator_pid_start_time = Some("t-old".to_string());
    assert!(!lease_minted_by_returned_phase_child(
        &recycled,
        me,
        Some("t0")
    ));
    recycled.creator_pid_start_time = Some("t0".to_string());
    assert!(lease_minted_by_returned_phase_child(
        &recycled,
        me,
        Some("t0")
    ));
}

// trace:STORY-2537 trace:BUG-2458 | ai:codex
#[test]
fn refused_legacy_capture_keeps_dead_owner_recovery_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lease = lease_at(tmp.path(), 0, Some(reaped_pid()), None);
    lease.review_verb = true;
    lease.worktree_path = Default::default();
    lease.holder_record = Some(
        serde_json::to_string(&aida_core::proc_identity::HolderRecord::refused(
            aida_core::proc_identity::HolderRefusal::EvidenceUnavailable(
                "target has no cooperative handoff".into(),
            ),
        ))
        .unwrap(),
    );
    assert_eq!(
        crate::leases::lease_state_for(&lease, &[], chrono::Utc::now()),
        aida_core::liveness::LeaseState::Stale
    );
    assert_eq!(crate::leases::lease_owner_gone(&lease), Some(true));
    assert!(matches!(
        crate::leases::auto_release_decision_for_lease(
            tmp.path(),
            &lease,
            &crate::orchestrator::OrchestratorConfig::default()
        ),
        crate::orchestrator::AutoReleaseDecision::SafelyDormant { .. }
    ));
}

// trace:STORY-2537 trace:BUG-2458 | ai:codex
#[test]
fn foreign_refused_holder_keeps_heartbeat_backstop() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lease = lease_at(tmp.path(), 25 * 3600, Some(std::process::id()), None);
    lease.pid_namespace = Some(1234);
    lease.review_verb = true;
    lease.worktree_path = Default::default();
    lease.holder_record = Some(
        serde_json::to_string(&aida_core::proc_identity::HolderRecord::refused(
            aida_core::proc_identity::HolderRefusal::Subreaper,
        ))
        .unwrap(),
    );
    assert_eq!(
        crate::leases::lease_state_for(&lease, &[], chrono::Utc::now()),
        aida_core::liveness::LeaseState::Stale
    );
    assert_eq!(crate::leases::lease_owner_gone(&lease), Some(true));
    lease.started_at = chrono::Utc::now();
    assert_eq!(crate::leases::lease_owner_gone(&lease), None);
}
