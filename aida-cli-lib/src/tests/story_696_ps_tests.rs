use super::*;

fn ps_lease(id: &str, scope: &str, worktree: std::path::PathBuf) -> SessionLease {
    SessionLease {
        holder_record: None,
        pid_namespace: crate::agent_registry::current_pid_namespace(),
        tree_kind: Default::default(),
        id: id.to_string(),
        scope: scope.to_string(),
        slug: scope.to_ascii_lowercase(),
        owner: "tester".into(),
        worktree_path: worktree,
        branch: scope.to_ascii_lowercase(),
        started_at: chrono::Utc::now(),
        hostname: "h".into(),
        role: Some("implementer".into()),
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

/// A lease whose worktree IS a live claude's cwd classifies Live — that is
/// the row `aida ps` paints as live. We simulate "a live process inside the
/// worktree" with a LiveSession whose cwd is the lease worktree.
#[test]
fn ps_live_lease_classifies_live() {
    let tmp = tempfile::tempdir().unwrap();
    let l = ps_lease("l-live", "STORY-1", tmp.path().to_path_buf());
    let live = vec![process_probe::LiveSession {
        // BUG-2197: another claude's pid, not the test's own: a pid-less lease
        // is never attributed to the inspector. trace:BUG-2197 | ai:claude
        pid: 4_000_123,
        cwd: tmp.path().to_path_buf(),
        jsonl: None,
        stale_cwd: false,
    }];
    assert_eq!(
        lease_state_for(&l, &live, chrono::Utc::now()),
        LeaseState::Live,
        "a lease backed by a live claude in its worktree is Live"
    );
}

/// A lease whose worktree is GONE (the dead-pid / crashed signature)
/// classifies Stale — the row `aida ps` paints STALE and folds behind
/// the footer count unless --all.
#[test]
fn ps_dead_pid_lease_classifies_stale() {
    let l = ps_lease(
        "l-dead",
        "STORY-2",
        std::path::PathBuf::from("/nonexistent/aida-ps-dead"),
    );
    assert_eq!(
        lease_state_for(&l, &[], chrono::Utc::now()),
        LeaseState::Stale,
        "a lease with no live process + missing worktree is STALE"
    );
}

#[test]
fn ps_process_backed_lease_uses_active_pid() {
    let mut l = ps_lease("l-codex", "BUG-741", std::path::PathBuf::from("."));
    l.active_pid = Some(std::process::id());

    let specs = vec![RunningWorkSpec {
        disp: "BUG-741".into(),
        agreed_id: Some("BUG-741".into()),
        spec_id: Some("BUG-741".into()),
        title: "codex liveness".into(),
        in_progress: true,
        orphan_excluded_type: false,
    }];

    let (rows, orphans) = build_running_work(
        &specs,
        &[l],
        &[],
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, LeaseState::Live);
    assert_eq!(rows[0].pid, Some(std::process::id()));
    assert!(orphans.is_empty());
}

#[test]
fn ps_rejects_recycled_active_pid_with_different_start_identity() {
    let mut l = ps_lease("l-recycled", "TASK-1284", std::path::PathBuf::from("."));
    l.active_pid = Some(std::process::id());
    l.active_pid_start_time = Some("1970-01-01T00:00:00+00:00".to_string());

    assert_eq!(
        lease_state_for(&l, &[], chrono::Utc::now()),
        LeaseState::Stale,
        "a live recycled PID must not keep the prior process's lease live"
    );
}

/// BUG-752: an Agent-tool (harness) subagent lease with the parent claude
/// harness pid stamped as `active_pid` classifies Live while that pid is
/// alive — the agent-tool analog of the BUG-741 codex child-pid fix. The
/// worktree probe can never see these workers (they run inside the parent
/// claude process, cwd = project root), so the stamped pid is the liveness
/// signal.
// trace:BUG-752 | ai:claude
#[test]
fn ps_harness_lease_with_stamped_harness_pid_is_live() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join(".claude/worktrees/agent-abc123");
    std::fs::create_dir_all(&wt).unwrap();
    let mut l = ps_lease("l-harness-pid", "TASK-1117", wt);
    l.branch = "task-1117-edit-editor".into();
    l.active_pid = Some(std::process::id());

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &[],
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe {
            dirty: true,
            ahead_of_main: 0,
            last_commit_subject: Some("wip".into()),
            // trace:BUG-1656 | ai:claude
            dirty_newest_mtime_age_secs: None,
            untracked_only: false,
            ..Default::default()
        },
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        LeaseState::Live,
        "a harness lease with a live stamped pid must read live, not dormant"
    );
    assert_eq!(rows[0].pid, Some(std::process::id()));
    let d = rows[0].dispatch.as_ref().unwrap();
    assert_eq!(
        d.state,
        dispatch_health_ps::DispatchState::Moving,
        "alive + dirty is Moving — no salvage hint for a working agent"
    );
    assert!(d.hint.is_none());
}

/// BUG-1681 supersedes TASK-152's expectation for this shape. The fixture is
/// an Agent-tool subagent lease: the placeholder agent type as its recorded
/// role, and the PARENT claude process as its pid (a subagent executes inside
/// that process — BUG-752), whose cwd is the parent project root rather than
/// the isolation worktree. The transcript that pid resolves is therefore the
/// HOST session's, so displaying its role made every fan-out row wear the
/// parent's identity (`advisor` for an advisor-led fan-out). The row now says
/// what it is — a subagent — while the recorded placeholder stays visible as
/// provenance (`lease_role`). A REAL recorded role is still authoritative
/// (`ps_real_lease_role_beats_derived_jsonl_role`), and the per-lease manifest
/// join still outranks the generic label (TASK-153, below).
// trace:TASK-152 trace:BUG-1521 trace:BUG-1681 | ai:claude
#[test]
fn ps_placeholder_lease_role_never_inherits_the_host_transcript_role() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join(".claude/worktrees/agent-abc123");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    let jsonl = tmp.path().join("session.jsonl");

    let mut l = ps_lease("l-role", worktree_lease::HARNESS_WORKTREE_SCOPE, wt.clone());
    l.role = Some("general-purpose".into());
    l.active_pid = Some(std::process::id());

    let live = vec![process_probe::LiveSession {
        pid: std::process::id(),
        cwd: repo,
        jsonl: Some(jsonl.clone()),
        stale_cwd: false,
    }];

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &live,
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |path| (path == jsonl).then(|| "advisor".to_string()),
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid, Some(std::process::id()));
    // trace:BUG-1681 | ai:claude
    assert_eq!(
        rows[0].role.as_deref(),
        Some("subagent"),
        "a subagent row must not borrow the host session's role"
    );
    assert_eq!(rows[0].lease_role.as_deref(), Some("general-purpose"));
}

/// TASK-153: the same role preference must hold when the lease joins to a
/// resumed Claude transcript through the manifest, even if the live `/proc`
/// row no longer carries the JSONL path. This is the long-lived advisor
/// shape: `aida ps` should agree with `aida session conversations` instead
/// of falling back to the harness lease's placeholder `general-purpose`
/// role. Restored after the BUG-1521 PROXY DECISION alongside the sibling
/// TASK-152 test above.
// trace:TASK-153 trace:BUG-1521 | ai:claude
#[test]
fn ps_role_prefers_manifest_jsonl_role_when_live_jsonl_is_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join(".claude/worktrees/agent-abc123");
    std::fs::create_dir_all(&wt).unwrap();

    let mut l = ps_lease(
        "l-role-manifest",
        worktree_lease::HARNESS_WORKTREE_SCOPE,
        wt.clone(),
    );
    l.role = Some("general-purpose".into());
    l.active_pid = Some(std::process::id());

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &[],
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |_| None,
        |lease_id| (lease_id == "l-role-manifest").then(|| "advisor".to_string()),
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid, Some(std::process::id()));
    assert_eq!(rows[0].role.as_deref(), Some("advisor"));
    assert_eq!(rows[0].lease_role.as_deref(), Some("general-purpose"));
}

/// BUG-1521: a lease that carries a REAL recorded role (not the harness
/// placeholder) is authoritative and wins over a DIFFERENT derived jsonl
/// role, even when a live transcript's heuristic text scan suggests
/// otherwise. This is the mechanism the placeholder-only tests above don't
/// cover: an `implementer` lease must never be overridden by an ambiguous
/// `advisor` transcript match.
// trace:BUG-1521 | ai:claude
#[test]
fn ps_real_lease_role_beats_derived_jsonl_role() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join(".claude/worktrees/agent-real-role");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    let jsonl = tmp.path().join("session.jsonl");

    let mut l = ps_lease("l-real-role", worktree_lease::HARNESS_WORKTREE_SCOPE, wt);
    l.role = Some("implementer".into());
    l.active_pid = Some(std::process::id());

    let live = vec![process_probe::LiveSession {
        pid: std::process::id(),
        cwd: repo,
        jsonl: Some(jsonl.clone()),
        stale_cwd: false,
    }];

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &live,
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |path| (path == jsonl).then(|| "advisor".to_string()),
        |lease_id| (lease_id == "l-real-role").then(|| "product".to_string()),
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].role.as_deref(),
        Some("implementer"),
        "a real recorded lease role must win over both derived signals"
    );
    assert_eq!(rows[0].lease_role.as_deref(), Some("implementer"));
}

/// BUG-1521: when the lease only carries the harness placeholder, the
/// manifest-joined role (TASK-153's stable `claude_session_id` join) wins
/// over the live jsonl scan (TASK-152's ambiguous cwd/text-marker match) —
/// the manifest role is next in the priority chain, ahead of jsonl, not
/// merely a fallback when jsonl is silent.
// trace:BUG-1521 | ai:claude
#[test]
fn ps_placeholder_lease_role_loses_to_manifest_role_over_jsonl_role() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join(".claude/worktrees/agent-placeholder-order");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    let jsonl = tmp.path().join("session.jsonl");

    let mut l = ps_lease(
        "l-placeholder-order",
        worktree_lease::HARNESS_WORKTREE_SCOPE,
        wt,
    );
    l.role = Some(tail_cmd::HARNESS_AGENT_TYPE.into());
    l.active_pid = Some(std::process::id());

    let live = vec![process_probe::LiveSession {
        pid: std::process::id(),
        cwd: repo,
        jsonl: Some(jsonl.clone()),
        stale_cwd: false,
    }];

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &live,
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |path| (path == jsonl).then(|| "advisor".to_string()),
        |lease_id| (lease_id == "l-placeholder-order").then(|| "product".to_string()),
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].role.as_deref(),
        Some("product"),
        "the manifest role must win over the jsonl role once the lease role is only the placeholder"
    );
}

/// BUG-752: a harness lease with NO pid signal at all (legacy lease from a
/// pre-fix binary, or no claude ancestor found at register time) has
/// UNDETERMINABLE liveness — it must classify Unknown, never "dead process,
/// salvageable", even with a dirty worktree. The salvage-commit hint is
/// dangerous mid-drain: it would commit half-done work out from under a live
/// agent and double-dispatch.
// trace:BUG-752 | ai:claude
#[test]
fn ps_harness_lease_without_pid_is_unknown_not_salvageable() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join(".claude/worktrees/agent-def456");
    std::fs::create_dir_all(&wt).unwrap();
    let mut l = ps_lease("l-harness-nopid", "harness-worktree", wt);
    l.branch = "worktree-agent-def456".into();

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &[],
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe {
            dirty: true,
            ahead_of_main: 0,
            last_commit_subject: Some("wip: half-done".into()),
            // trace:BUG-1656 | ai:claude
            dirty_newest_mtime_age_secs: None,
            untracked_only: false,
            ..Default::default()
        },
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    let d = rows[0].dispatch.as_ref().unwrap();
    assert_eq!(
        d.state,
        dispatch_health_ps::DispatchState::Unknown,
        "no pid evidence on a harness lease is unknown, not dead"
    );
    let hint = d
        .hint
        .as_deref()
        .expect("Unknown carries an explanatory hint");
    assert!(hint.contains("liveness unknown"), "{hint}");
    assert!(
        !hint.contains("add -A") && !hint.contains("salvage-commit"),
        "the salvage-commit command must never appear for unknown liveness: {hint}"
    );
}

/// BUG-752 regression guard: a NORMAL (non-harness) session lease with a dead
/// process and a dirty worktree still classifies Salvageable — the unknown
/// carve-out is scoped to harness worktrees only, where the cwd probe is
/// structurally blind.
// trace:BUG-752 | ai:claude
#[test]
fn ps_non_harness_dead_dirty_lease_still_salvageable() {
    let tmp = tempfile::tempdir().unwrap();
    let mut l = ps_lease("l-dead-dirty", "STORY-9", tmp.path().to_path_buf());
    l.branch = "story-9-widget".into();

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &[],
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe {
            dirty: true,
            ahead_of_main: 0,
            last_commit_subject: None,
            // trace:BUG-1656 | ai:claude
            dirty_newest_mtime_age_secs: None,
            untracked_only: false,
            ..Default::default()
        },
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    let d = rows[0].dispatch.as_ref().unwrap();
    assert_eq!(
        d.state,
        dispatch_health_ps::DispatchState::Salvageable,
        "genuinely determined dead + dirty keeps the salvage urgency"
    );
}

/// BUG-752: the pure tri-state pid-liveness matrix and the
/// no-pid-signal-harness predicate.
// trace:BUG-752 | ai:claude
#[test]
fn ps_pid_liveness_tri_state_matrix() {
    // Live lease → demonstrably alive, regardless of the harness flag.
    assert_eq!(ps_pid_liveness(LeaseState::Live, false), Some(true));
    assert_eq!(ps_pid_liveness(LeaseState::Live, true), Some(true));
    // Non-live harness lease with no pid signal → undeterminable.
    assert_eq!(ps_pid_liveness(LeaseState::Dormant, true), None);
    assert_eq!(ps_pid_liveness(LeaseState::Stale, true), None);
    // Non-live ordinary lease → the probe looked and found nothing: dead.
    assert_eq!(ps_pid_liveness(LeaseState::Dormant, false), Some(false));
    assert_eq!(ps_pid_liveness(LeaseState::Stale, false), Some(false));
}

// trace:BUG-752 | ai:claude
#[test]
fn harness_lease_without_pid_signal_predicate() {
    let harness_wt = std::path::PathBuf::from("/x/.claude/worktrees/agent-abc");
    let mut l = ps_lease("l-h", "harness-worktree", harness_wt);
    l.branch = "worktree-agent-abc".into();
    assert!(harness_lease_without_pid_signal(&l));

    // Any recorded pid signal disqualifies — liveness IS determinable.
    let mut with_active = l.clone();
    with_active.active_pid = Some(1234);
    assert!(!harness_lease_without_pid_signal(&with_active));
    let mut with_creator = l.clone();
    with_creator.creator_pid = Some(1234);
    assert!(!harness_lease_without_pid_signal(&with_creator));

    // A non-harness worktree/branch is never in the carve-out.
    let mut ordinary = ps_lease(
        "l-o",
        "STORY-9",
        std::path::PathBuf::from("/x/worktrees/story-9"),
    );
    ordinary.branch = "story-9-widget".into();
    assert!(!harness_lease_without_pid_signal(&ordinary));
}

/// An In-Progress spec with NO spec-scoped lease is orphaned (flag-only):
/// `ps_orphan_verdict(None) == Some(false)`. A live lease means genuinely
/// running (not orphaned → None). A dead/dormant lease is orphaned with a
/// crashed-session marker (`Some(true)`).
#[test]
fn ps_orphan_verdict_matrix() {
    // No lease backing an In-Progress flag → orphaned, flag-only.
    assert_eq!(ps_orphan_verdict(None, false), Some(false));
    // Live lease → genuinely running, not orphaned.
    assert_eq!(ps_orphan_verdict(Some(LeaseState::Live), false), None);
    // Dead lease → orphaned, crashed session.
    assert_eq!(
        ps_orphan_verdict(Some(LeaseState::Stale), false),
        Some(true)
    );
    // Dormant (no live process) → also orphaned: the flag is not
    // liveness-backed.
    assert_eq!(
        ps_orphan_verdict(Some(LeaseState::Dormant), false),
        Some(true)
    );
    // BUG-778: a hand-entered worktree awaiting its agent launch is NOT an
    // orphan at any lease state — the operator is the missing worker.
    // trace:BUG-778 | ai:claude
    assert_eq!(ps_orphan_verdict(Some(LeaseState::Dormant), true), None);
    assert_eq!(ps_orphan_verdict(Some(LeaseState::Stale), true), None);
}

// Rollup / stateless types are excluded from the orphan pass — an
// In-Progress epic (BUG-626 child-rollup) never holds a session, so it
// must NOT read as orphaned; real work-item types still flow through.
// trace:TASK-940 | ai:claude
#[test]
fn ps_orphan_excludes_rollup_types() {
    use aida_core::RequirementType;
    // Rollup / stateless → excluded (would otherwise be all-noise).
    assert!(ps_orphan_excluded_type(&RequirementType::Epic));
    assert!(ps_orphan_excluded_type(&RequirementType::Folder));
    assert!(ps_orphan_excluded_type(&RequirementType::Meta));
    // Real work items → still flagged when orphaned.
    assert!(!ps_orphan_excluded_type(&RequirementType::Task));
    assert!(!ps_orphan_excluded_type(&RequirementType::Story));
    assert!(!ps_orphan_excluded_type(&RequirementType::Bug));
    assert!(!ps_orphan_excluded_type(&RequirementType::Functional));
    assert!(!ps_orphan_excluded_type(&RequirementType::Spike));
}

/// TASK-1072: the cache-fast path decodes the excluded-type set from the
/// cache's Debug-form string ("Epic", …) rather than a parsed enum. This
/// asserts the string form and the enum form agree for EVERY
/// `RequirementType` variant, so switching `aida ps` to the cache summaries
/// can't drift the orphan pass's type exclusion.
// trace:TASK-1072 | ai:claude
#[test]
fn ps_orphan_excluded_type_str_matches_enum_for_all_types() {
    use aida_core::RequirementType::*;
    for t in [
        Functional,
        NonFunctional,
        System,
        User,
        ChangeRequest,
        Bug,
        Epic,
        Story,
        Task,
        Spike,
        Sprint,
        Folder,
        Meta,
        Principle,
        Vision,
        Constraint,
        Decision,
        Term,
        Doc,
    ] {
        // The cache stores `format!("{:?}", req_type)` (STORY-707 projection),
        // so that's the exact string the cache-fast path feeds the _str form.
        let cache_form = format!("{t:?}");
        assert_eq!(
            ps_orphan_excluded_type_str(&cache_form),
            ps_orphan_excluded_type(&t),
            "string / enum orphan-exclusion disagree for {t:?}"
        );
    }
}

fn ps_summary(
    spec_id: Option<&str>,
    agreed_id: Option<&str>,
    title: &str,
    status: &str,
    req_type: &str,
) -> aida_core::RequirementSummary {
    aida_core::RequirementSummary {
        id: uuid::Uuid::new_v4(),
        spec_id: spec_id.map(str::to_string),
        agreed_id: agreed_id.map(str::to_string),
        title: title.to_string(),
        description: String::new(),
        status: status.to_string(),
        priority: "Medium".into(),
        owner: String::new(),
        assignee: None,
        feature: "Uncategorized".into(),
        req_type: req_type.to_string(),
        tags: Vec::new(),
        created_at: String::new(),
        modified_at: String::new(),
        archived: false,
        archived_at: None,
        deferred: false,
        deferred_at: None,
        deferred_until: None,
        deferred_reason: None,
        in_degree: 0,
        out_degree: 0,
        heft: 0,
        blocked: false,
        // trace:TASK-1065 | ai:claude
        has_pending_decision: false,
        execution_mode: None,
        weight: None,
        origin: None,
        completed_at: None, // trace:TASK-1474 | ai:claude
        yaml_path: String::new(),
    }
}

/// TASK-1072: the pure summary→projection mapping. Disp id follows the
/// agreed_id → spec_id → uuid precedence, In-Progress candidacy is decoded
/// from the cache status string, and the excluded-type flag from the type
/// string.
// trace:TASK-1072 | ai:claude
#[test]
fn running_work_spec_from_summary_maps_fields() {
    // agreed_id wins the disp slot; InProgress → orphan candidate; Task is
    // not an excluded type.
    let a = running_work_spec_from_summary(ps_summary(
        Some("TASK-7-001"),
        Some("TASK-7"),
        "do the thing",
        "InProgress",
        "Task",
    ));
    assert_eq!(a.disp, "TASK-7");
    assert_eq!(a.agreed_id.as_deref(), Some("TASK-7"));
    assert_eq!(a.spec_id.as_deref(), Some("TASK-7-001"));
    assert_eq!(a.title, "do the thing");
    assert!(a.in_progress);
    assert!(!a.orphan_excluded_type);

    // No agreed_id → spec_id fills disp; Draft is not a candidate.
    let b = running_work_spec_from_summary(ps_summary(
        Some("STORY-9-002"),
        None,
        "later",
        "Draft",
        "Story",
    ));
    assert_eq!(b.disp, "STORY-9-002");
    assert!(!b.in_progress);
    assert!(!b.orphan_excluded_type);

    // An In-Progress epic is an excluded (rollup) type — must NOT surface as
    // an orphan even though its status flag is InProgress.
    let c = running_work_spec_from_summary(ps_summary(
        Some("EPIC-4-001"),
        Some("EPIC-4"),
        "big rollup",
        "InProgress",
        "Epic",
    ));
    assert!(c.in_progress);
    assert!(c.orphan_excluded_type);
}

/// TASK-1072: end-to-end fixture over the pure [`build_running_work`] core,
/// mocking the /proc live-slice + lease state. Asserts the row/orphan output
/// is exactly what the prior full-store path produced: a live lease resolves
/// its scope to a spec display id and is NOT orphaned; an In-Progress spec
/// with no lease surfaces as flag-only; an excluded (epic) type never
/// surfaces. The `live` slice is passed ONCE (the single-probe discipline).
// trace:TASK-1072 | ai:claude
#[test]
fn build_running_work_resolves_specs_and_orphans_on_fixture() {
    let now = chrono::Utc::now();
    let live_dir = tempfile::tempdir().unwrap();

    // Spec index (what the cache summaries would project).
    let specs = vec![
        RunningWorkSpec {
            disp: "TASK-1".into(),
            agreed_id: Some("TASK-1".into()),
            spec_id: Some("TASK-1-001".into()),
            title: "live one".into(),
            in_progress: true,
            orphan_excluded_type: false,
        },
        RunningWorkSpec {
            disp: "STORY-2".into(),
            agreed_id: Some("STORY-2".into()),
            spec_id: Some("STORY-2-001".into()),
            title: "flag-only".into(),
            in_progress: true,
            orphan_excluded_type: false,
        },
        RunningWorkSpec {
            disp: "EPIC-3".into(),
            agreed_id: Some("EPIC-3".into()),
            spec_id: Some("EPIC-3-001".into()),
            title: "rollup".into(),
            in_progress: true,
            orphan_excluded_type: true,
        },
    ];

    // ONE lease, scoped to TASK-1, backed by a live claude in its worktree.
    let leases = vec![ps_lease(
        "sess-live",
        "TASK-1",
        live_dir.path().to_path_buf(),
    )];
    // ONE /proc snapshot, reused for every liveness check (single probe).
    // The synthetic pid stays outside the inspector's ancestry: a fixed pid
    // can collide with a CI runner's and be correctly excluded (BUG-2513).
    // trace:BUG-2618 | ai:claude
    let live_pid = (4242..=u32::MAX)
        .find(|pid| !inspector_pids().contains(pid))
        .unwrap();
    let live = vec![process_probe::LiveSession {
        pid: live_pid,
        cwd: live_dir.path().to_path_buf(),
        jsonl: None,
        stale_cwd: false,
    }];

    // TASK-1090: no-op probe stub — this fixture asserts scope/orphan
    // resolution, not dispatch-health, and must stay filesystem-free.
    // TASK-1143: no-op lock stub — no worktree is locked here.
    let (rows, orphans) = build_running_work(
        &specs,
        &leases,
        &live,
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    // Row: TASK-1's scope resolved to its display id; live pid attached.
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].spec.as_deref(), Some("TASK-1"));
    assert_eq!(rows[0].state, LeaseState::Live);
    assert_eq!(rows[0].pid, Some(live_pid));
    // TASK-1143: no lock probe returned a value → the row is unlocked.
    assert_eq!(rows[0].locked_by, None);

    // Orphans: STORY-2 is In-Progress with no lease → flag-only orphan.
    // TASK-1 is live (not orphaned). EPIC-3 is an excluded rollup type.
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].spec, "STORY-2");
    assert!(!orphans[0].stale_lease, "no lease → flag-only, not crashed");
    assert!(
        !orphans[0].likely_fanout,
        "no live harness lease → not a fan-out"
    );
}

/// TASK-1143: the pure locked-by cell helper — a present lock owner renders
/// as its own value; an absent (or defensively-empty) lock renders blank so
/// the column stays quiet on the unlocked common case.
// trace:TASK-1143 | ai:claude
#[test]
fn ps_locked_by_cell_shows_owner_or_blank() {
    assert_eq!(ps_locked_by_cell(Some("advisor-a")), "advisor-a");
    assert_eq!(ps_locked_by_cell(None), "");
    // Defensive: an empty `authorized_by` is treated as unlocked, matching
    // `verify_worktree_lock`.
    assert_eq!(ps_locked_by_cell(Some("")), "");
}

/// TASK-1143: end-to-end over the pure `build_running_work` core — a locked
/// worktree's row carries the lock owner; an unlocked worktree's row is
/// blank. The lock seam is injected (a stub keyed on the worktree path), so
/// this proves the per-worktree resolution without a real lease dir.
// trace:TASK-1143 | ai:claude
#[test]
fn build_running_work_surfaces_the_worktree_lock_owner() {
    let now = chrono::Utc::now();
    let locked_dir = tempfile::tempdir().unwrap();
    let unlocked_dir = tempfile::tempdir().unwrap();

    let specs = vec![
        RunningWorkSpec {
            disp: "TASK-1".into(),
            agreed_id: Some("TASK-1".into()),
            spec_id: Some("TASK-1-001".into()),
            title: "locked".into(),
            in_progress: true,
            orphan_excluded_type: false,
        },
        RunningWorkSpec {
            disp: "TASK-2".into(),
            agreed_id: Some("TASK-2".into()),
            spec_id: Some("TASK-2-001".into()),
            title: "unlocked".into(),
            in_progress: true,
            orphan_excluded_type: false,
        },
    ];

    // Two live leases: TASK-1 in the locked worktree, TASK-2 in the
    // unlocked one. Both backed by a live claude so neither is stale.
    let leases = vec![
        ps_lease("sess-locked", "TASK-1", locked_dir.path().to_path_buf()),
        ps_lease("sess-unlocked", "TASK-2", unlocked_dir.path().to_path_buf()),
    ];
    let live = vec![
        process_probe::LiveSession {
            pid: 4242,
            cwd: locked_dir.path().to_path_buf(),
            jsonl: None,
            stale_cwd: false,
        },
        process_probe::LiveSession {
            pid: 4343,
            cwd: unlocked_dir.path().to_path_buf(),
            jsonl: None,
            stale_cwd: false,
        },
    ];

    // Lock seam: only the locked worktree resolves to an advisor.
    let locked_path = locked_dir.path().to_path_buf();
    let (rows, _orphans) = build_running_work(
        &specs,
        &leases,
        &live,
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |wt| {
            if wt == locked_path {
                Some("advisor-a".to_string())
            } else {
                None
            }
        },
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    let locked_row = rows
        .iter()
        .find(|r| r.spec.as_deref() == Some("TASK-1"))
        .expect("locked row present");
    let unlocked_row = rows
        .iter()
        .find(|r| r.spec.as_deref() == Some("TASK-2"))
        .expect("unlocked row present");

    assert_eq!(locked_row.locked_by.as_deref(), Some("advisor-a"));
    assert_eq!(
        ps_locked_by_cell(locked_row.locked_by.as_deref()),
        "advisor-a"
    );
    assert_eq!(unlocked_row.locked_by, None);
    assert_eq!(ps_locked_by_cell(unlocked_row.locked_by.as_deref()), "");
}

/// The `--json` row shape: every session row carries the documented keys,
/// and an orphaned spec is emitted under `orphaned` with a `flag-only`
/// liveness. Builds the same JSON the handler emits from in-memory rows.
#[test]
fn ps_json_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let l = ps_lease("session-abc", "STORY-3", tmp.path().to_path_buf());
    let row = serde_json::json!({
        "session_id": l.id,
        "scope": l.scope,
        "spec": Some("STORY-3"),
        "role": l.role,
        // TASK-152: raw lease-role provenance survives even when display role
        // is overridden by the live transcript role.
        "lease_role": Some("implementer"),
        "worktree": l.worktree_path.display().to_string(),
        "branch": l.branch,
        "pid": Some(4242u32),
        "started_at": l.started_at.to_rfc3339(),
        // BUG-763: the backing pid's own start time — null when unresolvable.
        "pid_started_at": Option::<String>::None,
        "elapsed_secs": 90u64,
        "liveness": LeaseState::Live.label(),
        "live": true,
        // TASK-1143: the worktree lock owner — null when unlocked.
        "locked_by": Option::<String>::None,
    });
    for key in [
        "session_id",
        "scope",
        "spec",
        "role",
        "lease_role",
        "worktree",
        "branch",
        "pid",
        "started_at",
        "pid_started_at",
        "elapsed_secs",
        "liveness",
        "live",
        "locked_by",
    ] {
        assert!(row.get(key).is_some(), "session row missing key `{key}`");
    }
    assert_eq!(row["liveness"], "live");

    let orphan = serde_json::json!({
        "spec": "STORY-9",
        "title": "an in-progress spec nobody is working",
        "liveness": "flag-only",
        "live": false,
    });
    assert_eq!(orphan["liveness"], "flag-only");
    assert_eq!(orphan["live"], false);

    let envelope = serde_json::json!({ "sessions": [row], "orphaned": [orphan] });
    assert!(envelope["sessions"].is_array());
    assert!(envelope["orphaned"].is_array());
}

/// BUG-669: persist a session lease to `.aida/sessions/<id>.toml`.
fn persist_lease(root: &std::path::Path, lease: &SessionLease) {
    std::fs::create_dir_all(leases_dir(root)).unwrap();
    std::fs::write(
        lease_path(root, &lease.id),
        toml::to_string_pretty(lease).unwrap(),
    )
    .unwrap();
}

/// BUG-669: a recycled pool worktree must NOT inherit the prior occupant's
/// lease. `clear_worktree_session_leases` drops the stale lease pointing at
/// the reused tree so the new session's fresh lease (the NEW spec) is the
/// only one `aida ps` resolves for that path.
#[test]
fn pool_reuse_clears_prior_occupant_lease() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // The recycled worktree dir must exist so canonicalize() agrees on both
    // sides of the path comparison.
    let wt = root.join("pool-wt-0");
    std::fs::create_dir_all(&wt).unwrap();
    let wt_canon = wt.canonicalize().unwrap();

    // Prior occupant: a TASK-0439 lease pointing at the pooled tree.
    persist_lease(root, &ps_lease("sess-old", "TASK-0439", wt_canon.clone()));

    // Acquire-time reset removes exactly the one stale lease.
    assert_eq!(
        clear_worktree_session_leases(root, &wt),
        1,
        "the prior occupant's lease must be cleared on reuse"
    );
    assert!(
        list_leases(root).is_empty(),
        "no lease should survive the reset"
    );

    // The new session stamps its OWN lease for the same tree (ADR-7).
    persist_lease(root, &ps_lease("sess-new", "ADR-7", wt_canon));
    let scopes: Vec<String> = list_leases(root).into_iter().map(|l| l.scope).collect();
    assert_eq!(
        scopes,
        vec!["ADR-7".to_string()],
        "the reused tree must report the NEW spec, not the inherited one: {scopes:?}"
    );
}

/// BUG-669: the reset only touches leases pointing at the acquired tree — a
/// concurrent sibling session in a DIFFERENT worktree is untouched.
#[test]
fn pool_reuse_leaves_other_worktree_leases_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mine = root.join("pool-wt-0");
    let other = root.join("pool-wt-1");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&other).unwrap();

    persist_lease(
        root,
        &ps_lease("sess-old", "TASK-0439", mine.canonicalize().unwrap()),
    );
    persist_lease(
        root,
        &ps_lease("sess-sib", "STORY-1", other.canonicalize().unwrap()),
    );

    assert_eq!(clear_worktree_session_leases(root, &mine), 1);
    let scopes: Vec<String> = list_leases(root).into_iter().map(|l| l.scope).collect();
    assert_eq!(
        scopes,
        vec!["STORY-1".to_string()],
        "only the acquired tree's lease is reset; the sibling survives"
    );
}

/// Pool reuse revokes only the acquired tree's stamped child grant, before
/// removing the lease that stores its handle. Sibling and parent survive.
// trace:TASK-1789 | ai:codex
#[test]
fn pool_reuse_revokes_only_the_prior_occupants_child_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(root, "advisor", &["implementer"]);
    let parent = std::env::var(crate::gate::seat_authority::GRANT_ENV).unwrap();
    let subject = crate::test_env::HERMETIC_TEST_USER;
    let mint_child = || {
        let crate::gate::seat_authority::HeadlessChildGrant::Issued(child) =
            crate::gate::seat_authority::issue_headless_child(root, "implementer", subject, false)
                .unwrap()
        else {
            panic!("fixture must mint a delegated child");
        };
        child.id
    };
    let mine = mint_child();
    let sibling = mint_child();
    for (id, grant, tree) in [
        ("old", Some(mine.as_str()), "pool-0"),
        ("plain", None, "pool-0"),
        ("sibling", Some(sibling.as_str()), "pool-1"),
    ] {
        let wt = root.join(tree);
        std::fs::create_dir_all(&wt).unwrap();
        let mut lease = ps_lease(id, "TASK-1789", wt.canonicalize().unwrap());
        lease.child_grant_id = grant.map(str::to_owned);
        persist_lease(root, &lease);
    }
    let valid = |id: &str| {
        matches!(
            crate::gate::seat_authority::grant_check_for(root, id, subject),
            crate::gate::seat_authority::GrantCheck::Valid(_)
        )
    };
    assert!(valid(&mine) && valid(&sibling) && valid(&parent));
    assert_eq!(clear_worktree_session_leases(root, &root.join("pool-0")), 2);
    assert!(!lease_path(root, "old").exists());
    assert!(!lease_path(root, "plain").exists());
    assert!(crate::gate::seat_authority::read_grant(&mine)
        .unwrap()
        .revoked_at
        .is_some());
    assert!(
        !valid(&mine),
        "the old child must lose authority on pool reuse"
    );
    assert!(valid(&sibling) && valid(&parent));
    assert!(lease_path(root, "sibling").exists());
    assert_eq!(clear_worktree_session_leases(root, &root.join("pool-0")), 0);
}

/// BUG-763: the started cell — time-of-day for a lease started today,
/// date-qualified for anything older, so a June birth can't read as this
/// morning next to a 500h elapsed. Pure over already-localized values (fixed
/// dates are fine: no clock or TTL is involved).
// trace:BUG-763 | ai:claude
#[test]
fn ps_started_cell_dates_non_today_rows() {
    let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 19).unwrap();

    // Started today → time-of-day only, as before.
    let this_morning = today.and_hms_opt(11, 55, 0).unwrap();
    assert_eq!(ps_started_cell(this_morning, today), "11:55");

    // A lease older than 24h is never "today" — its date must show.
    let june = chrono::NaiveDate::from_ymd_opt(2026, 6, 26)
        .unwrap()
        .and_hms_opt(11, 55, 0)
        .unwrap();
    assert_eq!(ps_started_cell(june, today), "Jun-26 11:55");

    // Even yesterday (possibly <24h ago) is date-qualified — a bare
    // "23:50" next to today's rows would read as the future.
    let yesterday = chrono::NaiveDate::from_ymd_opt(2026, 7, 18)
        .unwrap()
        .and_hms_opt(23, 50, 0)
        .unwrap();
    assert_eq!(ps_started_cell(yesterday, today), "Jul-18 23:50");

    // Year boundary: last year's date still renders month-day (the elapsed
    // column carries the magnitude).
    let last_year = chrono::NaiveDate::from_ymd_opt(2025, 12, 31)
        .unwrap()
        .and_hms_opt(9, 0, 0)
        .unwrap();
    assert_eq!(ps_started_cell(last_year, today), "Dec-31 09:00");
}

/// BUG-763: the adopted marker — `Some` (both ages named) when the live pid
/// postdates the lease by more than the slack; `None` for the ordinary
/// same-session case, a missing pid start time, or start-up jitter within
/// slack. Times computed relative to now, never hardcoded.
// trace:BUG-763 | ai:claude
#[test]
fn ps_adopted_note_names_both_ages() {
    let now = chrono::Utc::now();
    let lease_born = now - chrono::Duration::hours(559);
    let pid_up = now - chrono::Duration::hours(2);

    let note = ps_adopted_note(lease_born, Some(pid_up), now)
        .expect("pid postdating the lease by weeks must be marked adopted");
    assert!(note.contains("adopted"), "{note}");
    assert!(note.contains("559h"), "lease age must be named: {note}");
    assert!(note.contains("2h"), "pid age must be named: {note}");

    // Same-session start-up ordering (pid moments after — or before — the
    // lease) is NOT adoption.
    let jitter_after = lease_born + chrono::Duration::seconds(30);
    assert_eq!(ps_adopted_note(lease_born, Some(jitter_after), now), None);
    let before = lease_born - chrono::Duration::seconds(30);
    assert_eq!(ps_adopted_note(lease_born, Some(before), now), None);

    // No pid start time resolvable → no marker (never guess).
    assert_eq!(ps_adopted_note(lease_born, None, now), None);
}

/// BUG-763: the pid-start seam end-to-end over the pure `build_running_work`
/// core — a row whose live pid resolves a start time carries it, so the
/// renderer can compare lease-age vs process-age; a row with no live pid
/// carries none.
// trace:BUG-763 | ai:claude
#[test]
fn build_running_work_carries_pid_start_time() {
    let now = chrono::Utc::now();
    let pid_started = now - chrono::Duration::hours(2);

    // A process-backed lease born long before its current pid (the adopted
    // persistent-lease shape).
    let mut adopted = ps_lease("l-adopted", "BUG-763", std::path::PathBuf::from("."));
    adopted.started_at = now - chrono::Duration::hours(559);
    adopted.active_pid = Some(std::process::id());

    let (rows, _) = build_running_work(
        &[],
        &[adopted],
        &[],
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| Some(pid_started),
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid_started_at, Some(pid_started));
    assert!(
        ps_adopted_note(rows[0].lease.started_at, rows[0].pid_started_at, now).is_some(),
        "a 559h-old lease with a 2h-old pid must carry the adopted note"
    );

    // No live pid → the probe is never consulted, no start time attached.
    let dead = ps_lease(
        "l-dead",
        "STORY-1",
        std::path::PathBuf::from("/nonexistent/aida-ps-pid-start"),
    );
    let (rows, _) = build_running_work(
        &[],
        &[dead],
        &[],
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| Some(pid_started),
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid, None);
    assert_eq!(rows[0].pid_started_at, None);
}

/// BUG-769: the elapsed column value. An ADOPTED lease (live pid younger than
/// the lease record) reports the PROCESS's uptime — the 583h-lease/3m-process
/// row must read 3m, not 583h, so the headline number stops contradicting the
/// BUG-763 annotation under it. Every non-adopted shape (pid born with the
/// lease, start-up jitter either way, no resolvable pid start) still reports
/// lease age. Times are relative to now, never hardcoded.
// trace:BUG-769 | ai:claude
#[test]
fn ps_elapsed_secs_reports_process_uptime_for_adopted_lease() {
    let now = chrono::Utc::now();
    let lease_born = now - chrono::Duration::hours(583);
    let lease_age = 583 * 3600;

    // Adopted: the pid is 3m old, the lease 583h → the column shows 3m.
    let pid_up = now - chrono::Duration::minutes(3);
    let elapsed = ps_elapsed_secs(lease_born, Some(pid_up), now);
    assert_eq!(
        elapsed, 180,
        "an adopted row's elapsed must be the process uptime, not the {lease_age}s lease age"
    );
    assert_eq!(humanize_duration_secs(elapsed), "3m 0s");

    // ...and the lease age is still on screen, in the annotation.
    let note = ps_adopted_note(lease_born, Some(pid_up), now).expect("adopted note present");
    assert!(note.contains("583h"), "lease age must survive in {note}");

    // Non-adopted, same session: pid born with the lease → lease age, unchanged.
    let same_session = lease_born + chrono::Duration::seconds(2);
    assert_eq!(
        ps_elapsed_secs(lease_born, Some(same_session), now),
        lease_age,
        "a pid born with its lease must not change the elapsed column"
    );

    // Start-up jitter inside the slack (either direction) is not adoption.
    let jitter = lease_born + chrono::Duration::seconds(PS_ADOPTED_SLACK_SECS - 1);
    assert_eq!(ps_elapsed_secs(lease_born, Some(jitter), now), lease_age);
    let before = lease_born - chrono::Duration::minutes(10);
    assert_eq!(ps_elapsed_secs(lease_born, Some(before), now), lease_age);

    // No resolvable pid start time → lease age (never guess).
    assert_eq!(ps_elapsed_secs(lease_born, None, now), lease_age);
}

/// BUG-769 end-to-end over the pure `build_running_work` core: the adopted row
/// carries process uptime in `elapsed_secs` (the value both the table column
/// and `--json` print), while a same-session row is untouched.
// trace:BUG-769 | ai:claude
#[test]
fn build_running_work_elapsed_is_process_uptime_when_adopted() {
    let now = chrono::Utc::now();
    let lease_born = now - chrono::Duration::hours(583);

    // Adopted: a 583h-old persistent lease re-stamped with a 3m-old pid.
    let mut adopted = ps_lease("l-adopted", "BUG-769", std::path::PathBuf::from("."));
    adopted.started_at = lease_born;
    adopted.active_pid = Some(std::process::id());

    let (rows, _) = build_running_work(
        &[],
        &[adopted.clone()],
        &[],
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| Some(now - chrono::Duration::minutes(3)),
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].elapsed_secs, 180,
        "adopted row must report the pid's 3m uptime, not the 583h lease age"
    );

    // Non-adopted: the SAME lease whose pid started with it → lease age.
    let (rows, _) = build_running_work(
        &[],
        &[adopted],
        &[],
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| Some(lease_born),
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].elapsed_secs,
        583 * 3600,
        "a non-adopted row's elapsed column is unchanged (lease age)"
    );
}

/// TASK-1064: the three-way orphan framing. A flag-only spec (no spec-scoped
/// lease) while a fan-out is live → "likely worked by a fan-out". A crashed
/// (stale) spec-scoped lease is a genuine orphan regardless of any fan-out.
/// No fan-out → still a genuine orphan.
#[test]
fn ps_orphan_likely_fanout_matrix() {
    // flag-only (stale_lease=false) + fan-out live → reframe as fan-out work.
    assert!(ps_orphan_likely_fanout(false, true));
    // flag-only + NO fan-out → genuine orphan.
    assert!(!ps_orphan_likely_fanout(false, false));
    // crashed spec-scoped lease (stale) → genuine orphan even with a fan-out.
    assert!(!ps_orphan_likely_fanout(true, true));
    assert!(!ps_orphan_likely_fanout(true, false));
}

/// TASK-1064: a LIVE generic `harness-worktree` lease (an advisor Agent-tool
/// fan-out) is detected as an active fan-out; a spec-scoped lease (even live)
/// is NOT — only the generic non-spec-linked harness scope counts.
///
/// BUG-1681 renamed the predicate `live_fanout_harness_lease` (bool) to
/// `ps_live_fanout_leases`, which returns the matching leases instead of
/// collapsing them to "some fan-out is alive somewhere". TASK-1064's selection
/// rule is unchanged and still pinned here; the returned IDENTITY is asserted
/// too, because that is what lets attribution be matched per spec rather than
/// applied to every flag-only row (see `bug_1681_ps_reporting_tests`).
// trace:TASK-1064 trace:BUG-1681 | ai:claude
#[test]
fn live_fanout_harness_lease_detects_generic_harness_only() {
    let tmp = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now();

    // A live generic harness lease → fan-out active.
    let harness = ps_lease(
        "sess-fanout",
        worktree_lease::HARNESS_WORKTREE_SCOPE,
        tmp.path().to_path_buf(),
    );
    // BUG-1740: the live process backing the lease must be a WORKER, not the
    // reporting session — a fixture pinned to `std::process::id()` asserted
    // exactly the self-corroboration this predicate now refuses.
    // trace:BUG-1740 | ai:claude
    let live = vec![process_probe::LiveSession {
        // A pid that is not in this process's ancestor chain: a real worker.
        pid: 424_242,
        cwd: tmp.path().to_path_buf(),
        jsonl: None,
        stale_cwd: false,
    }];
    let caller = [std::process::id()];
    // The returned leases borrow the slice, so it must outlive the call.
    let harness_leases = [harness.clone()];
    let found = ps_live_fanout_leases(&harness_leases, &live, now, &caller);
    assert_eq!(
        found.len(),
        1,
        "a live harness-worktree lease must read as an active fan-out"
    );
    // trace:BUG-1681 | ai:claude — the lease itself, not merely a count.
    assert_eq!(found[0].id, harness.id);

    // A live SPEC-scoped lease is not a fan-out (it backs its own spec).
    let spec_lease = ps_lease("sess-spec", "STORY-7", tmp.path().to_path_buf());
    assert!(
        ps_live_fanout_leases(&[spec_lease], &live, now, &caller).is_empty(),
        "a spec-scoped lease is not a generic fan-out lease"
    );

    // A DEAD harness lease (worktree gone, no live process) is not active.
    let dead_harness = ps_lease(
        "sess-dead",
        worktree_lease::HARNESS_WORKTREE_SCOPE,
        std::path::PathBuf::from("/nonexistent/aida-fanout-dead"),
    );
    assert!(
        ps_live_fanout_leases(&[dead_harness], &[], now, &caller).is_empty(),
        "a dead harness lease is not an active fan-out"
    );
}

/// TASK-1168: the `aida ps` spec + role columns auto-size to their widest cell
/// instead of pre-truncating to a fixed ~13 visible chars. The regression this
/// pins: `harness-worktree` (16) and `general-purpose` (15) are SHORT, bounded
/// identifiers — they must render whole, not as `harness-workt…` /
/// `general-p…`.
// trace:TASK-1168 | ai:claude
#[test]
fn ps_columns_auto_size_short_identifiers_untruncated() {
    // The old fixed role width (10) ellipsized every one of these.
    let roles = vec![
        "implementer".to_string(),
        "general-purpose".to_string(),
        "harness-worktree".to_string(),
    ];
    let role_w = ps_column_width(&roles, PS_ROLE_MIN_WIDTH, PS_ROLE_MAX_WIDTH);
    assert_eq!(role_w, "harness-worktree".len());
    for role in &roles {
        let (cell, rest) = ps_wrap_cell(role, role_w);
        assert_eq!(&cell, role, "role must render whole, not ellipsized");
        assert!(rest.is_none(), "a closed-set role never needs a wrap line");
        assert!(!cell.contains('…'), "no ellipsis on a bounded identifier");
    }

    // Spec cells: ordinary SPEC-IDs keep the historical floor width, and a
    // `harness-worktree` scope in the spec column renders whole too.
    let specs = vec!["TASK-1168".to_string(), "harness-worktree".to_string()];
    let spec_w = ps_column_width(&specs, PS_SPEC_MIN_WIDTH, PS_SPEC_MAX_WIDTH);
    assert_eq!(spec_w, "harness-worktree".len());
    let (cell, rest) = ps_wrap_cell("harness-worktree", spec_w);
    assert_eq!(cell, "harness-worktree");
    assert!(rest.is_none());

    // A table of only short ids never narrows below the historical width, so
    // the common case looks exactly as before.
    let short = vec!["BUG-7".to_string()];
    assert_eq!(
        ps_column_width(&short, PS_SPEC_MIN_WIDTH, PS_SPEC_MAX_WIDTH),
        PS_SPEC_MIN_WIDTH
    );
    // …and an empty table falls back to the floor rather than collapsing.
    let none: Vec<String> = Vec::new();
    assert_eq!(
        ps_column_width(&none, PS_ROLE_MIN_WIDTH, PS_ROLE_MAX_WIDTH),
        PS_ROLE_MIN_WIDTH
    );
}

/// TASK-1168: a pathologically long scope is bounded by the column ceiling and
/// WRAPS onto a continuation line — every character survives, and the break
/// prefers a separator so a hyphenated identifier doesn't split mid-word.
// trace:TASK-1168 | ai:claude
#[test]
fn ps_over_wide_cell_wraps_instead_of_ellipsizing() {
    let long = "harness-worktree-fanout-subagent-0042";
    let cells = vec![long.to_string()];
    // The ceiling bounds the column so one row can't blow out the table.
    let w = ps_column_width(&cells, PS_SPEC_MIN_WIDTH, PS_SPEC_MAX_WIDTH);
    assert_eq!(w, PS_SPEC_MAX_WIDTH);

    let (head, rest) = ps_wrap_cell(long, w);
    let rest = rest.expect("an over-wide cell wraps onto a continuation line");
    assert!(!head.contains('…'), "wrap, not ellipsis");
    assert_eq!(format!("{head}{rest}"), long, "no characters are lost");
    assert!(head.chars().count() <= w, "the head fits the column");
    // Broke after a separator, not mid-word.
    assert!(
        head.ends_with('-'),
        "expected a segment-boundary break: {head}"
    );

    // No separator inside the column → hard split, still lossless.
    let unbroken = "aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let (head, rest) = ps_wrap_cell(unbroken, 10);
    let rest = rest.expect("still wraps");
    assert_eq!(head.chars().count(), 10);
    assert_eq!(format!("{head}{rest}"), unbroken);

    // Multi-byte content wraps on CHAR boundaries (never panics mid-codepoint).
    let wide = "スペック-アイディー-とても長い";
    let (head, rest) = ps_wrap_cell(wide, 6);
    let rest = rest.expect("wraps");
    assert_eq!(format!("{head}{rest}"), wide);
}

// ── BUG-778: a hand-entered worktree is not a crashed agent ──────────────

/// The reported false positive, end to end. `aida worktree enter <SPEC>` takes
/// the implementer lease and launches NO agent; for the seconds before the
/// operator starts one, `aida ps` painted the row "stalled … process dead" AND
/// listed the spec under "Orphaned In-Progress specs" with the hint
/// `aida queue work <SPEC>` — which would have dispatched a second session onto
/// a spec being worked by hand. It must read as awaiting-agent, carry no
/// re-dispatch hint, and not appear as an orphan.
// trace:BUG-778 | ai:claude
#[test]
fn ps_freshly_hand_entered_spec_reads_awaiting_agent_not_orphaned() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("task-1169");
    std::fs::create_dir_all(&wt).unwrap();
    let now = chrono::Utc::now();
    let mut l = ps_lease("l-entered", "TASK-1169", wt);
    l.branch = "task-1169-launcher".into();
    // 30 seconds ago — exactly the reported window.
    l.manual_enter_at = Some(now - chrono::Duration::seconds(30));

    let specs = vec![RunningWorkSpec {
        disp: "TASK-1169".into(),
        agreed_id: Some("TASK-1169".into()),
        spec_id: Some("TASK-1169".into()),
        title: "launcher-owned integration waits".into(),
        in_progress: true,
        orphan_excluded_type: false,
    }];

    let (rows, orphans) = build_running_work(
        &specs,
        &[l],
        &[],
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    let d = rows[0].dispatch.as_ref().unwrap();
    assert_eq!(
        d.state,
        dispatch_health_ps::DispatchState::AwaitingAgent,
        "a worktree entered by hand 30s ago is awaiting its agent, not dead"
    );
    let hint = d.hint.as_deref().expect("awaiting-agent explains itself");
    assert!(hint.contains("entered by hand"), "{hint}");
    assert!(!hint.contains("process dead"), "{hint}");
    assert!(!hint.contains("dead process"), "{hint}");
    assert!(
        !hint.contains("aida queue work"),
        "the re-dispatch hint would race the operator: {hint}"
    );
    assert!(
        orphans.is_empty(),
        "a hand-entered spec must not be listed as orphaned: {:?}",
        orphans.iter().map(|o| &o.spec).collect::<Vec<_>>()
    );
}

/// The grace window is bounded, and it is scoped to hand-entered leases only:
/// past the window the entered worktree ages into STALLED, and an
/// orchestrator-spawned lease whose agent genuinely died still flags
/// immediately with its unchanged resume hint.
// trace:BUG-778 | ai:claude
#[test]
fn ps_dead_agent_lease_still_flags_stalled_after_the_grace_window() {
    let tmp = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now();
    let grace = dispatch_health_ps::DEFAULT_AWAITING_AGENT_GRACE_SECS as i64;

    // (a) hand-entered, but nothing ever launched — past the window.
    let wt_a = tmp.path().join("story-9");
    std::fs::create_dir_all(&wt_a).unwrap();
    let mut entered = ps_lease("l-entered-old", "STORY-9", wt_a);
    entered.branch = "story-9-widget".into();
    entered.started_at = now - chrono::Duration::seconds(grace + 60);
    entered.manual_enter_at = Some(now - chrono::Duration::seconds(grace + 60));

    // (b) orchestrator-spawned lease, agent dead, no hand-enter stamp.
    let wt_b = tmp.path().join("story-10");
    std::fs::create_dir_all(&wt_b).unwrap();
    let mut spawned = ps_lease("l-spawned", "STORY-10", wt_b);
    spawned.branch = "story-10-widget".into();
    spawned.started_at = now - chrono::Duration::seconds(grace + 60);

    let specs = vec![
        RunningWorkSpec {
            disp: "STORY-9".into(),
            agreed_id: Some("STORY-9".into()),
            spec_id: Some("STORY-9".into()),
            title: "hand-entered, never launched".into(),
            in_progress: true,
            orphan_excluded_type: false,
        },
        RunningWorkSpec {
            disp: "STORY-10".into(),
            agreed_id: Some("STORY-10".into()),
            spec_id: Some("STORY-10".into()),
            title: "agent died".into(),
            in_progress: true,
            orphan_excluded_type: false,
        },
    ];

    let (rows, orphans) = build_running_work(
        &specs,
        &[entered, spawned],
        &[],
        now,
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    let entered_row = rows.iter().find(|r| r.lease.id == "l-entered-old").unwrap();
    let entered_dispatch = entered_row.dispatch.as_ref().unwrap();
    assert_eq!(
        entered_dispatch.state,
        dispatch_health_ps::DispatchState::Stalled,
        "the grace window expires — an entered worktree nobody worked still surfaces"
    );
    // …but even then it never gets the racing re-dispatch verb.
    let entered_hint = entered_dispatch.hint.as_deref().unwrap();
    assert!(!entered_hint.contains("aida queue work"), "{entered_hint}");

    let spawned_row = rows.iter().find(|r| r.lease.id == "l-spawned").unwrap();
    let spawned_dispatch = spawned_row.dispatch.as_ref().unwrap();
    assert_eq!(
        spawned_dispatch.state,
        dispatch_health_ps::DispatchState::Stalled,
        "a genuinely dead agent lease is unchanged by the hand-enter carve-out"
    );
    let spawned_hint = spawned_dispatch.hint.as_deref().unwrap();
    assert!(
        spawned_hint.contains("aida queue work STORY-10"),
        "the ordinary resume hint survives: {spawned_hint}"
    );

    // Both are orphans again once the hand-enter grace lapses.
    let orphaned: Vec<&str> = orphans.iter().map(|o| o.spec.as_str()).collect();
    assert!(orphaned.contains(&"STORY-9"), "{orphaned:?}");
    assert!(orphaned.contains(&"STORY-10"), "{orphaned:?}");
}

/// The pure provenance read: seconds since the hand-over, `None` for an
/// orchestrator-spawned lease, clamped at 0 under clock skew.
// trace:BUG-778 | ai:claude
#[test]
fn ps_manual_enter_secs_reads_the_handover_stamp() {
    let now = chrono::Utc::now();
    let l = ps_lease("l", "STORY-1", std::path::PathBuf::from("/x"));
    assert_eq!(ps_manual_enter_secs(&l, now), None);

    let mut entered = l.clone();
    entered.manual_enter_at = Some(now - chrono::Duration::seconds(45));
    assert_eq!(ps_manual_enter_secs(&entered, now), Some(45));

    // A future stamp (clock skew across hosts) clamps to "just handed over".
    let mut skewed = l.clone();
    skewed.manual_enter_at = Some(now + chrono::Duration::seconds(90));
    assert_eq!(ps_manual_enter_secs(&skewed, now), Some(0));
}

/// The writer `aida worktree enter|add` calls: the stamp must survive the TOML
/// round-trip back into `SessionLease`, and — because it patches a single key
/// rather than reserializing the struct — must preserve lease keys this crate's
/// model doesn't carry (STORY-711 writes `authorized_by` the same way).
// trace:BUG-778 | ai:claude
#[test]
fn mark_lease_manual_enter_round_trips_and_preserves_foreign_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(leases_dir(root)).unwrap();
    let lease = ps_lease("l-stamp", "STORY-3", root.join("wt"));
    let path = lease_path(root, &lease.id);
    let mut body = toml::to_string_pretty(&lease).unwrap();
    // A key `SessionLease` does not model — the round-trip hazard.
    body.push_str("\nauthorized_by = \"advisor-a\"\n");
    std::fs::write(&path, body).unwrap();

    mark_lease_manual_enter(root, &lease.id).expect("stamping a real lease succeeds");

    let back: SessionLease = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let stamped = back
        .manual_enter_at
        .expect("the hand-over stamp survives the round-trip");
    assert!(
        ps_manual_enter_secs(&back, chrono::Utc::now()).unwrap() < 60,
        "the stamp reads as fresh: {stamped}"
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("authorized_by"),
        "a foreign key must not be dropped by the patch"
    );

    // Re-entering refreshes rather than duplicating.
    mark_lease_manual_enter(root, &lease.id).expect("re-enter is idempotent");
    let again: SessionLease = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(again.manual_enter_at.unwrap() >= stamped);
}

/// BUG-1521: the last link in the priority chain — a lease stuck on the
/// harness placeholder, with NEITHER a manifest role NOR a jsonl role
/// available, falls back to the placeholder itself rather than leaving the
/// row roleless. Replaces the former
/// `ps_role_and_identity_agree_between_default_and_all_views`, which
/// compared a `build_running_work` row against itself (the default-view and
/// `--all` "views" were both slices of the identical `rows` Vec, so the
/// assertion was tautological and never exercised the two views' actual
/// separate rendering code paths) — this test instead exercises the real
/// resolution order directly, completing the chain the
/// TASK-152/TASK-153/`ps_real_lease_role_beats_derived_jsonl_role`/
/// `ps_placeholder_lease_role_loses_to_manifest_role_over_jsonl_role` tests
/// each cover one link of.
/// BUG-1681 changes the LABEL this last resort shows, not the invariant the
/// test defends. BUG-1521's invariant is twofold — the row is never left
/// roleless, and the recorded placeholder survives as provenance — and both
/// still hold below. What changes is that the displayed role is now the
/// generic `subagent` rather than the harness's internal placeholder
/// (`general-purpose`), because this lease shape IS an Agent-tool subagent and
/// BUG-1681 acceptance #3 asks the row to say so. The placeholder is still
/// readable in `lease_role`, so nothing is lost.
// trace:BUG-1521 trace:BUG-1681 | ai:claude
#[test]
fn ps_placeholder_lease_role_is_the_last_resort_when_nothing_else_resolves() {
    let tmp = tempfile::tempdir().unwrap();
    let mut l = ps_lease("l-agree-live", "TASK-1", tmp.path().to_path_buf());
    l.role = Some(tail_cmd::HARNESS_AGENT_TYPE.into());
    l.active_pid = Some(std::process::id());

    let live = vec![process_probe::LiveSession {
        pid: std::process::id(),
        cwd: tmp.path().to_path_buf(),
        jsonl: None,
        stale_cwd: false,
    }];

    let (rows, _) = build_running_work(
        &[],
        &[l],
        &live,
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    // BUG-1521's invariant: the row is NOT left roleless when nothing else
    // resolves. trace:BUG-1521 | ai:claude
    assert!(
        rows[0].role.is_some(),
        "the row must not be left roleless when no other signal resolves"
    );
    // BUG-1681: and what it falls back to names the row's own kind rather than
    // the harness's internal placeholder. trace:BUG-1681 | ai:claude
    assert_eq!(
        rows[0].role.as_deref(),
        Some("subagent"),
        "the generic subagent label is the last resort, not the internal placeholder"
    );
    // The placeholder survives as provenance either way. trace:BUG-1521 | ai:claude
    assert_eq!(
        rows[0].lease_role.as_deref(),
        Some(tail_cmd::HARNESS_AGENT_TYPE)
    );
}

/// BUG-1521 acceptance #4: a regression guard for the reported failure mode —
/// the CALLING shell's own role bleeding onto a DIFFERENT listed session's
/// row (observed as `aida ps` showing the caller's `AIDA_SESSION_ROLE` for a
/// session that wasn't the caller's). Simulated here by a `role_probe` that
/// returns a role foreign to the lease (standing in for an ambiguous
/// cwd/transcript match that picked up some OTHER live session's text) — the
/// listed session must keep the role from its OWN record, not the probe's.
/// Uses a REAL recorded role (`implementer`), not the harness placeholder:
/// under the BUG-1521 priority order the placeholder itself falls through to
/// the derived signals (see `ps_placeholder_lease_role_loses_to_manifest_role_over_jsonl_role`),
/// so only a real role is a valid fixture for "must never be overridden by a
/// foreign probe match".
// trace:BUG-1521 | ai:claude
#[test]
fn ps_listed_session_keeps_its_own_role_not_a_foreign_probe_match() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join(".claude/worktrees/agent-foreign");
    std::fs::create_dir_all(&wt).unwrap();
    let jsonl = tmp.path().join("someone-elses-session.jsonl");

    let mut l = ps_lease(
        "l-not-caller",
        worktree_lease::HARNESS_WORKTREE_SCOPE,
        wt.clone(),
    );
    l.role = Some("implementer".into());
    l.active_pid = Some(std::process::id());

    let live = vec![process_probe::LiveSession {
        pid: std::process::id(),
        cwd: wt,
        jsonl: Some(jsonl.clone()),
        stale_cwd: false,
    }];

    // The probe stands in for a text scan that (wrongly) resolved to the
    // CALLING shell's own role, e.g. because the caller's own live session
    // shares this lease's worktree path.
    let (rows, _) = build_running_work(
        &[],
        &[l],
        &live,
        chrono::Utc::now(),
        |_| dispatch_health_ps::WorktreeGitProbe::default(),
        |_| None,
        |_| None,
        |path| (path == jsonl).then(|| "product".to_string()),
        |_| None,
        |_| MailIdentityStatus::Unknown,
        |_, _| SeatActivity::Unknown,
    );

    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].role.as_deref(),
        Some("implementer"),
        "the listed session must keep its own recorded role, not the caller's/foreign one"
    );
    assert_ne!(
        rows[0].role.as_deref(),
        Some("product"),
        "a foreign/caller role must never be attributed to this session's row"
    );
}

// ============================================================================
// BUG-1553: seat activity — working / long tool call / suspended / unknown,
// distinct rendering. No state asserts "blocked on your approval" — that
// needs a recorded Notification-hook marker (follow-up task); see the
// 2026-09-23 strict-review PROXY DECISION.
// ============================================================================

mod bug_1553_seat_activity {
    use super::*;

    // trace:BUG-1553 | ai:claude
    #[test]
    fn pending_tool_use_with_no_result_past_threshold_reads_long_tool_call() {
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::seconds(LONG_TOOL_CALL_THRESHOLD_SECS + 30);
        let tail = vec![format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash"}}]}}}}"#,
            old.to_rfc3339()
        )];
        let activity = classify_seat_activity(Some(&tail), false, now);
        match activity {
            SeatActivity::LongToolCall { tool, secs } => {
                assert_eq!(tool, Some("Bash".to_string()));
                assert!(secs >= LONG_TOOL_CALL_THRESHOLD_SECS);
            }
            other => panic!("expected LongToolCall, got {other:?}"),
        }
    }

    // trace:BUG-1553 | ai:claude
    #[test]
    fn resolved_tool_call_reads_working_even_when_old() {
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::seconds(LONG_TOOL_CALL_THRESHOLD_SECS + 30);
        let tail = vec![
            format!(
                r#"{{"type":"assistant","timestamp":"{}","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash"}}]}}}}"#,
                old.to_rfc3339()
            ),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}"#
                .to_string(),
        ];
        let activity = classify_seat_activity(Some(&tail), false, now);
        assert_eq!(activity, SeatActivity::Working);
    }

    // trace:BUG-1553 | ai:claude
    #[test]
    fn pending_tool_use_within_threshold_reads_working_not_long_tool_call() {
        let now = chrono::Utc::now();
        let recent = now - chrono::Duration::seconds(5);
        let tail = vec![format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash"}}]}}}}"#,
            recent.to_rfc3339()
        )];
        let activity = classify_seat_activity(Some(&tail), false, now);
        assert_eq!(activity, SeatActivity::Working);
    }

    // trace:BUG-1553 | ai:claude
    #[test]
    fn no_readable_tail_reads_unknown_never_working() {
        let now = chrono::Utc::now();
        let activity = classify_seat_activity(None, false, now);
        assert_eq!(activity, SeatActivity::Unknown);
    }

    // trace:BUG-1553 | ai:claude
    #[test]
    fn stopped_process_reads_suspended_regardless_of_transcript() {
        let now = chrono::Utc::now();
        // No pending tool at all in the tail — the stopped-process signal
        // alone must still trip Suspended.
        let tail: Vec<String> = vec![];
        let activity = classify_seat_activity(Some(&tail), true, now);
        assert_eq!(activity, SeatActivity::Suspended);
    }

    // trace:BUG-1553 | ai:claude
    #[test]
    fn tail_starting_mid_utf8_character_still_parses() {
        // Simulate the 64KB seek landing mid-character: build a file where
        // the byte at `start = len - max_bytes` falls INSIDE a multi-byte
        // UTF-8 sequence ("€" = 0xE2 0x82 0xAC), so the seeked-to tail opens
        // on a dangling continuation byte. `read_to_end` + `from_utf8_lossy`
        // must tolerate this (replacing the stray bytes) rather than
        // failing the whole read the way `read_to_string` would.
        let now = chrono::Utc::now();
        let json_line = format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash"}}]}}}}"#,
            now.to_rfc3339()
        );
        let prefix = b"padding before the multi-byte char";
        let euro = "€".as_bytes(); // 0xE2 0x82 0xAC — 3 bytes
        let mut full = Vec::new();
        full.extend_from_slice(prefix);
        full.extend_from_slice(euro);
        full.push(b'\n');
        full.extend_from_slice(json_line.as_bytes());
        full.push(b'\n');
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), &full).unwrap();

        // Seek to one byte INTO the euro sequence — a genuine mid-character
        // split, not byte 0.
        let start = prefix.len() + 1;
        let max_bytes = (full.len() - start) as u64;
        let lines = read_transcript_tail(tmp.path(), max_bytes);
        assert!(lines.is_some(), "a mid-character tail must still parse");
        let lines = lines.unwrap();
        assert!(
            lines.iter().any(|l| l.contains("tool_use")),
            "the well-formed trailing line must survive lossy decoding: {lines:?}"
        );
    }

    // trace:BUG-1553 | ai:claude
    #[test]
    fn the_four_states_plus_none_render_differently_in_build_running_work() {
        let tmp = tempfile::tempdir().unwrap();

        let mut working = ps_lease("l-working", "STORY-1", tmp.path().join("w"));
        working.active_pid = Some(std::process::id());
        let mut long_call = ps_lease("l-long-call", "STORY-2", tmp.path().join("b"));
        long_call.active_pid = Some(std::process::id());
        let mut suspended = ps_lease("l-suspended", "STORY-4", tmp.path().join("s"));
        suspended.active_pid = Some(std::process::id());
        let mut unknown = ps_lease("l-unknown", "STORY-3", tmp.path().join("u"));
        unknown.active_pid = Some(std::process::id());

        let live: Vec<process_probe::LiveSession> = vec![];

        let (rows, _) = build_running_work(
            &[],
            &[working, long_call, suspended, unknown],
            &live,
            chrono::Utc::now(),
            |_| dispatch_health_ps::WorktreeGitProbe::default(),
            |_| None,
            |_| None,
            |_| None,
            |_| None,
            |_| MailIdentityStatus::Unknown,
            |l: &SessionLease, _pid: u32| match l.id.as_str() {
                "l-working" => SeatActivity::Working,
                "l-long-call" => SeatActivity::LongToolCall {
                    tool: Some("Bash".to_string()),
                    secs: 300,
                },
                "l-suspended" => SeatActivity::Suspended,
                _ => SeatActivity::Unknown,
            },
        );

        assert_eq!(rows.len(), 4);
        let get = |id: &str| rows.iter().find(|r| r.lease.id == id).unwrap();
        assert_eq!(get("l-working").activity, Some(SeatActivity::Working));
        assert_eq!(
            get("l-long-call").activity,
            Some(SeatActivity::LongToolCall {
                tool: Some("Bash".to_string()),
                secs: 300,
            })
        );
        assert_eq!(get("l-suspended").activity, Some(SeatActivity::Suspended));
        assert_eq!(get("l-unknown").activity, Some(SeatActivity::Unknown));

        // Four DISTINCT non-None values — none collapses into another.
        let all: std::collections::HashSet<_> =
            rows.iter().map(|r| format!("{:?}", r.activity)).collect();
        assert_eq!(all.len(), 4, "all four activity states must be distinct");
    }

    // trace:BUG-1553 | ai:claude
    #[test]
    fn dormant_or_stale_rows_have_no_activity_verdict() {
        // No live pid at all → nothing to classify, activity stays None —
        // distinct from Unknown (which means "tried to check, couldn't").
        let l = ps_lease(
            "l-dead",
            "STORY-4",
            std::path::PathBuf::from("/nonexistent"),
        );
        let live: Vec<process_probe::LiveSession> = vec![];
        let (rows, _) = build_running_work(
            &[],
            &[l],
            &live,
            chrono::Utc::now(),
            |_| dispatch_health_ps::WorktreeGitProbe::default(),
            |_| None,
            |_| None,
            |_| None,
            |_| None,
            |_| MailIdentityStatus::Unknown,
            |_, _| SeatActivity::Working,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, LeaseState::Stale);
        assert_eq!(rows[0].activity, None);
    }
}

// trace:BUG-2425 | ai:codex
#[test]
fn bug_2425_foreign_pidns_is_unknown_and_cannot_be_reaped() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lease = ps_lease("foreign", "BUG-2425", tmp.path().to_path_buf());
    lease.started_at = chrono::Utc::now();
    lease.pid_namespace = Some(agent_registry::current_pid_namespace().unwrap_or(0) ^ 1);
    lease.active_pid = Some(u32::MAX - 1);
    lease.active_pid_start_time = Some("linux-starttime:1".into());
    assert!(
        lease_is_live(&[], chrono::Utc::now())(&lease),
        "foreign leases must block automatic conflict release"
    );
    assert!(
        requeue_lease_liveness(&lease, &std::cell::OnceCell::new(), chrono::Utc::now()).is_err()
    );
    let specs = vec![RunningWorkSpec {
        disp: "BUG-2425".into(),
        agreed_id: Some("BUG-2425".into()),
        spec_id: None,
        title: "foreign session".into(),
        in_progress: true,
        orphan_excluded_type: false,
    }];
    let (rows, orphans) = build_running_work(
        &specs,
        std::slice::from_ref(&lease),
        &[],
        chrono::Utc::now(),
        |_| panic!("foreign rows must not be classified stalled or salvageable"),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| panic!("foreign PIDs must not be inspected for mail identity"),
        |_, _| panic!("foreign PIDs must not be inspected for activity"),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state.label(), "unknown (foreign pidns)");
    let warning = ps_liveness_warning(&rows).unwrap();
    assert!(warning.starts_with("partial, running in pid namespace "));
    assert!(warning.contains("1 leases from host namespace"));
    assert!(warning.contains(&lease.pid_namespace.unwrap().to_string()));
    assert!(warning.ends_with("run outside the sandbox"));
    assert_eq!(ps_liveness_warning(&[]), None);
    assert_ne!(rows[0].state, LeaseState::Stale); // never stale_hidden
    assert_eq!(rows[0].pid, None);
    assert!(orphans.is_empty());
    assert_eq!(crate::leases::lease_owner_gone(&lease), None);
    assert!(!session_reap::session_process_exited(
        rows[0].state,
        crate::leases::lease_owner_gone(&lease),
        false
    ));
    assert_eq!(
        lease_recorded_owner(&lease),
        aida_core::liveness::RecordedLeaseOwner::NotProvablyDead
    );
    assert_eq!(
        aida_core::liveness::classify_stale_lease_recovery(rows[0].state, Some(true), false, 0),
        aida_core::liveness::StaleLeaseRecovery::UnknownLiveness
    );
}

// Advisor ruling (PR #3298 round 2): a foreign namespace skips only the pid
// probe. Past the 24h age backstop the lease is Stale, its owner counts as
// gone, and reap / stale-lease recovery may proceed on their other gates.
// trace:BUG-2425 | ai:claude
#[test]
fn bug_2425_foreign_pidns_lease_past_its_backstop_is_reapable() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lease = ps_lease("foreign-old", "BUG-2425", tmp.path().to_path_buf());
    lease.pid_namespace = Some(agent_registry::current_pid_namespace().unwrap_or(0) ^ 1);
    lease.active_pid = Some(u32::MAX - 1);
    lease.active_pid_start_time = Some("linux-starttime:1".into());
    lease.started_at = chrono::Utc::now() - chrono::Duration::hours(25);
    let now = chrono::Utc::now();
    assert_eq!(lease_state_for(&lease, &[], now), LeaseState::Stale);
    assert!(!lease_is_live(&[], now)(&lease));
    assert_eq!(crate::leases::lease_owner_gone(&lease), Some(true));
    assert!(session_reap::session_process_exited(
        lease_state_for(&lease, &[], now),
        crate::leases::lease_owner_gone(&lease),
        false
    ));
    // A live process seen in the worktree still keeps it.
    assert!(!session_reap::session_process_exited(
        LeaseState::Stale,
        Some(true),
        true
    ));
}

// Advisor ruling (PR #3298 round 4): the foreign-namespace backstop ages a
// lease from its heartbeat (lease-file mtime), not from started_at, so a
// live long-running foreign session is not judged gone.
// trace:BUG-2425 | ai:claude
#[test]
fn bug_2425_foreign_pidns_lease_with_fresh_heartbeat_is_not_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lease = ps_lease("foreign-live", "BUG-2425", tmp.path().to_path_buf());
    lease.pid_namespace = Some(agent_registry::current_pid_namespace().unwrap_or(0) ^ 1);
    lease.active_pid = Some(u32::MAX - 1);
    lease.active_pid_start_time = Some("linux-starttime:1".into());
    lease.started_at = chrono::Utc::now() - chrono::Duration::hours(48);
    lease.parent_project_root = Some(tmp.path().to_path_buf());
    // No lease file yet: the heartbeat falls back to started_at.
    assert_eq!(crate::leases::lease_owner_gone(&lease), Some(true));
    // A freshly written lease file is a heartbeat.
    let path = crate::leases::lease_path(tmp.path(), &lease.id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, toml::to_string(&lease).unwrap()).unwrap();
    assert!(crate::leases::lease_heartbeat(&lease) > lease.started_at);
    assert_eq!(crate::leases::lease_owner_gone(&lease), None);
    // Round 5: ps and spec liveness share that clock — the 48h-old,
    // heartbeating lease is Unknown, never Stale / stale-hidden / orphaned.
    let now = chrono::Utc::now();
    assert_eq!(lease_state_for(&lease, &[], now), LeaseState::Unknown);
    let specs = vec![RunningWorkSpec {
        disp: "BUG-2425".into(),
        agreed_id: Some("BUG-2425".into()),
        spec_id: None,
        title: "foreign session".into(),
        in_progress: true,
        orphan_excluded_type: false,
    }];
    let (rows, orphans) = build_running_work(
        &specs,
        std::slice::from_ref(&lease),
        &[],
        now,
        |_| panic!("foreign rows must not be classified stalled or salvageable"),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| panic!("foreign PIDs must not be inspected for mail identity"),
        |_, _| panic!("foreign PIDs must not be inspected for activity"),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, LeaseState::Unknown);
    assert!(orphans.is_empty());
}

// trace:BUG-2425 | ai:codex
#[test]
fn bug_2425_foreign_pid_collision_cannot_borrow_local_process() {
    let mut lease = ps_lease("collision", "BUG-2425", std::path::PathBuf::from("."));
    lease.started_at = chrono::Utc::now();
    lease.pid_namespace = Some(agent_registry::current_pid_namespace().unwrap_or(0) ^ 1);
    lease.active_pid = Some(std::process::id());
    assert_eq!(
        lease_state_for(&lease, &[], chrono::Utc::now()),
        LeaseState::Unknown
    );
    lease.pid_namespace = agent_registry::current_pid_namespace();
    assert_eq!(
        lease_state_for(&lease, &[], chrono::Utc::now()),
        LeaseState::Live
    );
}
