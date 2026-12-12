use super::*;

fn lease_for(scope: &str) -> SessionLease {
    SessionLease {
        holder_record: None,
        pid_namespace: crate::agent_registry::current_pid_namespace(),
        tree_kind: Default::default(),
        id: "019ebug574xyz".to_string(),
        scope: scope.to_string(),
        slug: scope.to_ascii_lowercase(),
        owner: "tester".to_string(),
        worktree_path: std::path::PathBuf::from("/tmp/aida-bug574"),
        branch: scope.to_ascii_lowercase(),
        started_at: chrono::Utc::now(),
        hostname: "host".to_string(),
        role: Some("implementer".to_string()),
        creator_pid: None,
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

/// Re-running `aida session start <scope>` when THIS clone already holds a
/// lease for that scope is benign idempotent re-entry. The handler resolves
/// the existing lease via this pure predicate and exits 0 (reporting it)
/// rather than bailing — that decision is what these assertions pin.
// trace:BUG-574 | ai:claude
#[test]
fn existing_lease_for_scope_recognizes_reentry() {
    let leases = vec![lease_for("STORY-574"), lease_for("TASK-100")];

    // Exact match → re-entry recognized.
    let found = existing_lease_for_scope(&leases, "STORY-574");
    assert!(
        found.is_some(),
        "an existing lease for the scope must be recognized so re-entry exits 0"
    );
    assert_eq!(found.unwrap().scope, "STORY-574");

    // Case-insensitive on the raw scope (mirrors the old guard).
    assert!(
        existing_lease_for_scope(&leases, "story-574").is_some(),
        "scope match is case-insensitive"
    );
}

/// A scope with NO existing lease must NOT be treated as re-entry — the
/// handler proceeds to actually create the worktree/lease, and a genuine
// failure there stays non-zero. trace:BUG-574 | ai:claude
#[test]
fn existing_lease_for_scope_none_when_unleased() {
    let leases = vec![lease_for("TASK-100")];
    assert!(
        existing_lease_for_scope(&leases, "STORY-574").is_none(),
        "an unleased scope is a fresh start, not re-entry"
    );
    // Empty registry: also no re-entry.
    assert!(existing_lease_for_scope(&[], "ANYTHING-1").is_none());
}

/// BUG-2143: a worktree-less lease for the scope (an `aida claim` lease) is
/// NOT re-entry — `session start` must go on to create the worktree instead of
/// reporting `cd ` with a blank path.
// trace:BUG-2143 | ai:claude
#[test]
fn existing_lease_for_scope_skips_worktreeless_claim() {
    let mut claim = lease_for("BUG-2143");
    claim.worktree_path = std::path::PathBuf::new();
    claim.claim_verb = true;
    let leases = vec![claim.clone()];
    assert!(
        existing_lease_for_scope(&leases, "BUG-2143").is_none(),
        "a claim lease holds no worktree to re-enter"
    );
    let mut held = lease_for("BUG-2143");
    held.id = "held".into();
    let leases = vec![claim, held];
    assert_eq!(
        existing_lease_for_scope(&leases, "BUG-2143").map(|l| l.id.as_str()),
        Some("held"),
        "the lease that holds a worktree is the one re-entered"
    );
}
