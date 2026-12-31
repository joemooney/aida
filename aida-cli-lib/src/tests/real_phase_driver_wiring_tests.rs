// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
#![cfg(test)]

use super::{
    agent_gate_matches_req, branch_commits_ahead_main, build_auto_punt_args,
    build_integrate_rebase_args, build_phase3_auto_rebase_args, decide_shelve_attribution,
    dispatched_branch_head_sha, ensure_implementer_branch_pushed, find_orchestrated_lease,
    head_commit_message, headless_launch_log_evidence, lease_path, list_leases,
    missing_implementer_worktree_push_gate, orchestrated_lease_receipt_path,
    orchestrator_phase_child_env, orchestrator_pr_title_and_body, parse_agent_gates_from_config,
    prepare_orchestrated_lease_receipt, publish_orchestrated_lease_receipt_from_env,
    pushed_branch_commits_ahead_default, read_commits_in_range, resolve_shelve_gate_range,
    try_open_orchestrator_pr_for_no_pr_worktree, verified_phase2_branch,
    watchdog_failure_with_committed_work, AgentGateOnFail, PrCreditMatch, RealPhaseDriver,
    SessionLease, ShelveAttribution, ORCHESTRATED_LEASE_RECEIPT_ENV,
};
use crate::auto_complete::{FailureKind, Phase, PhaseDriver, PhaseFailure, PhaseReconcile};
use crate::test_env::AmbientGuard;
use aida_core::{
    DatabaseBackend, FieldChange, HistoryEntry, Requirement, RequirementStatus, RequirementType,
    RequirementsStore,
};
use chrono::{DateTime, Utc};
use std::{path::Path, process::Command};
use uuid::Uuid;

fn phase2_metadata(head_ref: &str, head_sha: &str) -> crate::forge::ChangeMetadata {
    crate::forge::ChangeMetadata {
        state: crate::forge::ChangeState::Open,
        title: "fix: regression (BUG-1818)".to_string(),
        author: Some("tester".to_string()),
        merged_at: None,
        base_ref: "main".to_string(),
        head_ref: head_ref.to_string(),
        head_sha: head_sha.to_string(),
        is_draft: false,
        is_cross_repository: false,
        head_repo: None,
    }
}

// trace:BUG-1818 | ai:codex
#[test]
fn bug_1818_phase2_binding_uses_the_forge_source_branch_not_the_local_staging_branch() {
    let metadata = phase2_metadata("bug-138", "abc123456789");
    let branch = verified_phase2_branch(
        138,
        "abc123456789",
        &metadata,
        PrCreditMatch::Dispatched,
        "BUG-138",
    )
    .unwrap();
    assert_eq!(branch, "bug-138");
}

// trace:BUG-1818 | ai:codex
#[test]
fn bug_1818_phase2_binding_refuses_an_exact_head_mismatch_with_evidence() {
    let metadata = phase2_metadata("bug-138", "new-head");
    let failure = verified_phase2_branch(
        138,
        "produced-head",
        &metadata,
        PrCreditMatch::Dispatched,
        "BUG-138",
    )
    .unwrap_err();
    assert!(failure.reason.contains("138"));
    assert!(failure.reason.contains("produced-head"));
    assert!(failure.reason.contains("new-head"));

    let prefix_only = phase2_metadata("bug-138", "abcdef0123456789");
    assert!(verified_phase2_branch(
        138,
        "abcdef0",
        &prefix_only,
        PrCreditMatch::Dispatched,
        "BUG-138",
    )
    .is_err());
}

fn git(root: &std::path::Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .current_dir(root)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {} failed to spawn: {e}", args.join(" ")));
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_commit(root: &std::path::Path, file: &str, body: &str, msg: &str) {
    std::fs::write(root.join(file), body).unwrap();
    git(root, &["add", file]);
    git(root, &["commit", "-q", "-m", msg]);
}

fn dt(ts: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(ts)
        .unwrap()
        .with_timezone(&Utc)
}

fn hist_status(ts: &str, old_value: &str, new_value: &str) -> HistoryEntry {
    HistoryEntry {
        session_id: None,
        harness_version: None,
        id: Uuid::now_v7(),
        author: "test".to_string(),
        timestamp: dt(ts),
        changes: vec![FieldChange {
            field_name: "status".to_string(),
            old_value: old_value.to_string(),
            new_value: new_value.to_string(),
        }],
    }
}

fn git_repo_with_origin() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let worktree = tmp.path().join("work");
    std::fs::create_dir_all(&worktree).unwrap();
    git(tmp.path(), &["init", "--bare", "origin.git"]);
    git(&worktree, &["init", "-q"]);
    git(&worktree, &["config", "user.email", "aida@example.invalid"]);
    git(&worktree, &["config", "user.name", "AIDA Test"]);
    git(&worktree, &["checkout", "-q", "-b", "bug-878"]);
    git(
        &worktree,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    (tmp, worktree, remote)
}

/// Mint a session lease + its manifest under `<root>/.aida/sessions/`,
/// exactly as `aida queue work --session-id` would, so lease discovery has
// something real to resolve against. trace:TASK-262 | ai:claude
fn mint_lease(root: &std::path::Path, lease_id: &str, branch: &str, claude_id: Option<&str>) {
    let sessions = root.join(".aida").join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join(format!("{lease_id}.toml")),
        format!(
            "id = \"{lease_id}\"\n\
             scope = \"{branch}\"\n\
             slug = \"{branch}\"\n\
             owner = \"test\"\n\
             worktree_path = \"/tmp/{lease_id}\"\n\
             branch = \"{branch}\"\n\
             started_at = \"2026-09-03T00:00:00Z\"\n\
             hostname = \"test\"\n"
        ),
    )
    .unwrap();
    let manifest = crate::session_manifest::SessionManifest {
        session_id: lease_id.to_string(),
        planned_at: chrono::Utc::now(),
        plan_source: "queue work".to_string(),
        claude_session_id: claude_id.map(str::to_string),
        batch_name: None,
        agent_name: None,
        plan: None,
        seat: None,
        items: vec![],
    };
    crate::session_manifest::save(
        &crate::session_manifest::manifest_path(root, lease_id),
        &manifest,
    )
    .unwrap();
}

fn fixture_lease(root: &std::path::Path, lease_id: &str) -> SessionLease {
    toml::from_str(&std::fs::read_to_string(lease_path(root, lease_id)).unwrap()).unwrap()
}

fn publish_fixture_receipt(
    root: &std::path::Path,
    claude_id: &str,
    lease: &SessionLease,
) -> std::path::PathBuf {
    // NOTE: no outer `env_lock()` here. `EnvVarGuard` below acquires the same
    // non-reentrant ENV_LOCK, so holding it across this whole helper would
    // self-deadlock every caller. Nothing above that guard touches process env
    // -- `prepare_orchestrated_lease_receipt` only writes the tempdir and the
    // child `Command`'s own env -- so the lock is only needed for the window
    // where `publish_orchestrated_lease_receipt_from_env` reads it.
    // trace:TASK-1532 | ai:claude
    let mut child = Command::new("true");
    let receipt = prepare_orchestrated_lease_receipt(&mut child, root, claude_id);
    assert!(receipt.parent().unwrap().is_dir());
    assert!(!receipt.exists(), "preparation must remove a stale receipt");
    let inherited = child
        .get_envs()
        .find_map(|(key, value)| {
            (key == ORCHESTRATED_LEASE_RECEIPT_ENV).then(|| value.unwrap().to_os_string())
        })
        .expect("phase child inherits the receipt path");
    assert_eq!(std::path::PathBuf::from(&inherited), receipt);

    let result = {
        // trace:TASK-1532 | ai:agy
        let _guard = crate::test_env::EnvVarGuard::set(ORCHESTRATED_LEASE_RECEIPT_ENV, &inherited);
        publish_orchestrated_lease_receipt_from_env(Some(claude_id), lease)
    };
    result.unwrap();
    assert!(
        receipt.is_file(),
        "queue-work hook must publish the receipt"
    );
    receipt
}

/// Build a minimal interactive `RealPhaseDriver` rooted at an isolated
/// tempdir. Reads only that tempdir's (absent) `[drain]` config, so it
// never touches the real project. trace:TASK-262 | ai:claude
fn driver(root: &std::path::Path, spec: &str) -> RealPhaseDriver {
    RealPhaseDriver::new(
        root.to_path_buf(),
        spec.to_string(),
        "test-queue".to_string(),
        None,
        false,
        None,
        crate::AutonomyMode::Default,
        "run-token".to_string(),
        false,
        false,
        false,
        false,
        crate::auto_complete::LifecycleSkip::default(),
        crate::auto_complete::AutoCompleteVariant::Full,
    )
}

fn fake_gh(root: &std::path::Path, body: &str) -> std::path::PathBuf {
    let path = root.join("gh");
    crate::test_exec::write_executable(&path, body);
    path
}

#[test]
fn driver_resolves_lifecycle_forge_once_from_target_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida").join("config.toml"),
        "[forge]\nprovider = \"pure-git\"\n",
    )
    .unwrap();

    let driver = driver(root, "BUG-1037");

    // BUG-1109: a stored pure-git provider that contradicts a known-host
    // origin is auto-repaired at resolution, so even the plain resolver
    // reports the corrected kind (the resolve-once property below still holds).
    assert_eq!(
        crate::forge::resolve_forge_kind(root),
        crate::forge::ForgeKind::GitHub
    );
    assert_eq!(
        crate::forge::resolve_open_change_forge_kind(root),
        crate::forge::ForgeKind::GitHub
    );
    assert_eq!(driver.lifecycle_forge, crate::forge::ForgeKind::GitHub);
    assert_eq!(
        driver.lifecycle_forge().kind(),
        crate::forge::ForgeKind::GitHub
    );
}

#[test]
fn reconcile_failure_does_not_credit_stale_merged_pr_after_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );

    let mut req = Requirement::new("reopened bug".to_string(), String::new());
    req.spec_id = Some("BUG-1112".to_string());
    req.status = RequirementStatus::Approved;
    req.history = vec![
        hist_status("2026-09-10T12:00:00Z", "Done", "Completed"),
        hist_status("2026-09-12T12:00:00Z", "Completed", "Approved"),
    ];
    let mut store = RequirementsStore::default();
    store.requirements.push(req);
    crate::test_env::home_fixture_backend(&root.join(".aida-store"))
        .unwrap()
        .save(&store)
        .unwrap();

    let gh = fake_gh(
        root,
        r#"#!/usr/bin/env bash
if [[ "${1:-}" == "pr" && "${2:-}" == "view" && "${3:-}" == "1739" ]]; then
  if [[ "$*" == *"commits"* ]]; then
    printf '[AI:codex] fix(orchestrator): original ship (BUG-1112)\n'
    exit 0
  fi
  cat <<'JSON'
{
  "state": "MERGED",
  "title": "[AI:codex] fix(orchestrator): original ship (BUG-1112)",
  "mergedAt": "2026-09-10T12:30:00Z",
  "baseRefName": "main",
  "headRefName": "bug-1112",
  "headRefOid": "abc123",
  "isCrossRepository": false,
  "headRepository": {"nameWithOwner": "acme/repo"},
  "isDraft": false
}
JSON
  exit 0
fi
exit 1
"#,
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", gh.to_str().unwrap())]);

    let mut driver = driver(root, "BUG-1112");
    driver.pr_number = Some(1739);

    // BUG-1112 acceptance #2: the real phase-1 reconciliation path must not
    // phantom-ship reopened work by reusing the PR that completed the previous
    // lifecycle. The stale PR merged before the latest terminal->open status
    // transition, so phase 1 remains a genuine no-PR failure and the spec can
    // be driven again or shelved as new work.
    // trace:BUG-1112 | ai:codex
    assert_eq!(
        driver.reconcile_failure(
            Phase::Implementer,
            &PhaseFailure::of(FailureKind::NoPr, "phase 1 opened no PR"),
        ),
        PhaseReconcile::GenuineFailure
    );
}

#[test]
fn phase3_auto_rebase_argv_is_pr_rebase_no_smoke() {
    // The reviewer-phase auto-rebase subprocess must run exactly
    // `aida pr rebase <N> --no-smoke` — the `--no-smoke` flag is
    // load-bearing (the orchestrator drives the rebase non-interactively).
    assert_eq!(
        build_phase3_auto_rebase_args(193),
        vec!["pr", "rebase", "193", "--no-smoke"],
    );
}

#[test]
fn integrate_rebase_argv_is_pr_rebase_no_smoke() {
    // STORY-335: `aida queue integrate --rebase` rebases each member's PR
    // branch onto current main via exactly `aida pr rebase <N> --no-smoke`
    // before driving its --from-pr merge. --no-smoke is load-bearing — the
    // subsequent --from-pr drive runs CI, so a local smoke would be wasted.
    assert_eq!(
        build_integrate_rebase_args(641),
        vec!["pr", "rebase", "641", "--no-smoke"],
    );
}

#[test]
fn auto_punt_argv_carries_design_fork_reason_and_lean() {
    // The headless-implementer punt subprocess must run
    // `aida punt <spec> --category design-fork --reason <r> --lean <l>`.
    let args = build_auto_punt_args("TASK-262", "two viable schemas", "schema A");
    assert_eq!(
        args,
        vec![
            "punt",
            "TASK-262",
            "--category",
            "design-fork",
            "--reason",
            "two viable schemas",
            "--lean",
            "schema A",
        ],
    );
    // The reason/lean are passed as discrete argv elements (not shell-
    // joined), so spaces in them can never split into extra args.
    let i = args.iter().position(|a| a == "--reason").unwrap();
    assert_eq!(args[i + 1], "two viable schemas");
}

#[test]
fn phase_child_env_carries_auto_complete_variant() {
    let env = orchestrator_phase_child_env(
        "run-token",
        crate::auto_complete::Phase::Implementer,
        crate::auto_complete::AutoCompleteVariant::ThroughCi,
        "queue-owner",
    );
    assert!(env
        .iter()
        .any(|(k, v)| *k == crate::orchestrator::AUTO_COMPLETE_ENV && v == "1"));
    assert!(env
        .iter()
        .any(|(k, v)| *k == crate::orchestrator::TOKEN_ENV && v == "run-token"));
    assert!(env
        .iter()
        .any(|(k, v)| *k == crate::orchestrator::VARIANT_ENV && v == "through-ci"));
    assert!(env
        .iter()
        .any(|(k, v)| *k == crate::orchestrator::PHASE_ENV && v == "1"));
    assert!(!env.iter().any(|(k, _)| *k == "AIDA_SESSION_ROLE"));
    assert!(env
        .iter()
        .any(|(k, v)| *k == "AIDA_USER" && v == "queue-owner"));
}

#[test]
fn story_2326_reviewer_phase_routes_without_replacing_caller_seat() {
    let env = orchestrator_phase_child_env(
        "run-token",
        crate::auto_complete::Phase::Reviewer,
        crate::auto_complete::AutoCompleteVariant::Full,
        "pipeline-owner",
    );
    // Routing travels as --role reviewer; control_env removes the ambient role
    // and forwards the caller selector for ordinary delegation validation.
    assert!(!env.iter().any(|(k, _)| *k == "AIDA_SESSION_ROLE"));
    // BUG-1038: the reviewer role must not replace the queue identity selected
    // by the parent drain; queue membership reads AIDA_USER.
    assert!(env
        .iter()
        .any(|(k, v)| *k == "AIDA_USER" && v == "pipeline-owner"));
}

#[test]
fn agent_gate_config_parses_dotted_pipeline_gate_tables() {
    let cfg: toml::Value = r#"
[pipeline.gate.security-review]
kind = "agent"
role = "security-reviewer"
applies_to = "tag:security"
on_fail = "warn"

[pipeline.gate.docs-review]
kind = "agent"
role = "docs-reviewer"
applies_to = "type:doc"
"#
    .parse()
    .unwrap();

    let gates = parse_agent_gates_from_config(Some(&cfg));

    assert_eq!(gates.len(), 2);
    let docs = gates
        .iter()
        .find(|gate| gate.name == "docs-review")
        .expect("docs gate");
    assert_eq!(docs.role, "docs-reviewer");
    assert_eq!(docs.on_fail, AgentGateOnFail::Shelve);
    let security = gates
        .iter()
        .find(|gate| gate.name == "security-review")
        .expect("security gate");
    assert_eq!(security.role, "security-reviewer");
    assert_eq!(security.on_fail, AgentGateOnFail::Warn);
}

#[test]
fn agent_gate_selector_matches_type_or_tag_tokens() {
    let cfg: toml::Value = r#"
[pipeline.gate.security-review]
kind = "agent"
role = "security-reviewer"
applies_to = "type:bug, tag:security"
"#
    .parse()
    .unwrap();
    let gate = parse_agent_gates_from_config(Some(&cfg))
        .pop()
        .expect("gate parses");
    let mut req = Requirement::new("secure story".to_string(), String::new());
    req.req_type = RequirementType::Story;

    assert!(!agent_gate_matches_req(&gate, &req));
    req.tags.insert("security".to_string());
    assert!(agent_gate_matches_req(&gate, &req));
    req.tags.clear();
    req.req_type = RequirementType::Bug;
    assert!(agent_gate_matches_req(&gate, &req));
}

#[test]
fn phase2_push_guard_pushes_branch_ahead_of_upstream() {
    let (_tmp, worktree, remote) = git_repo_with_origin();
    write_commit(&worktree, "file.txt", "base\n", "base");
    git(&worktree, &["push", "-q", "-u", "origin", "bug-878"]);
    write_commit(&worktree, "file.txt", "base\nlocal\n", "local work");

    // The implementer committed locally but did not push. Phase 2 must publish
    // that HEAD before it probes CI or tears down the lease/worktree.
    // trace:BUG-878 | ai:codex
    ensure_implementer_branch_pushed(&worktree, "bug-878", true).unwrap();

    let local_head = git(&worktree, &["rev-parse", "HEAD"]);
    let remote_head = git(&remote, &["rev-parse", "bug-878"]);
    assert_eq!(remote_head, local_head);
    assert_eq!(git(&worktree, &["rev-list", "--count", "@{u}..HEAD"]), "0");
}

#[test]
fn phase2_push_guard_pushes_branch_with_no_upstream() {
    let (_tmp, worktree, remote) = git_repo_with_origin();
    write_commit(&worktree, "file.txt", "only local\n", "local root");

    // No upstream is also unpushed work: publish and establish tracking rather
    // than allowing session teardown to discard the only worktree copy.
    // trace:BUG-878 | ai:codex
    ensure_implementer_branch_pushed(&worktree, "bug-878", true).unwrap();

    let local_head = git(&worktree, &["rev-parse", "HEAD"]);
    let remote_head = git(&remote, &["rev-parse", "bug-878"]);
    assert_eq!(remote_head, local_head);
    assert_eq!(git(&worktree, &["rev-list", "--count", "@{u}..HEAD"]), "0");
}

#[test]
fn phase2_push_guard_failure_leaves_worktree_intact_and_ahead() {
    let (_tmp, worktree, _remote) = git_repo_with_origin();
    write_commit(&worktree, "file.txt", "base\n", "base");
    git(&worktree, &["push", "-q", "-u", "origin", "bug-878"]);
    write_commit(&worktree, "file.txt", "base\nlocal\n", "local work");
    git(
        &worktree,
        &[
            "remote",
            "set-url",
            "origin",
            "/definitely/missing/origin.git",
        ],
    );

    // A failed push is a hard phase-2 failure. Because this guard runs before
    // `aida session end`, the worktree and its local commit are still present.
    // trace:BUG-878 | ai:codex
    let err = ensure_implementer_branch_pushed(&worktree, "bug-878", true).unwrap_err();
    assert!(err.reason.contains("could not push implementer branch"));
    assert!(worktree.exists());
    assert_eq!(git(&worktree, &["rev-list", "--count", "@{u}..HEAD"]), "1");
}

// trace:BUG-1823 | ai:codex
#[test]
fn phase2_push_guard_accepts_removed_worktree_when_published_heads_match() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("removed-implementer");
    missing_implementer_worktree_push_gate(&gone, "bug-1823", 2317, Some("abc123"), Some("ABC123"))
        .unwrap();
}

// trace:BUG-1823 | ai:codex
#[test]
fn phase2_push_guard_refuses_removed_worktree_without_remote_evidence() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("removed-implementer");
    let err = missing_implementer_worktree_push_gate(&gone, "bug-1823", 2317, None, Some("abc123"))
        .unwrap_err();
    assert_eq!(err.kind, FailureKind::CiUnavailable);
    assert!(err.reason.contains("origin branch `bug-1823`"));
    assert!(err.reason.contains("could not be verified as published"));
}

// trace:BUG-1823 | ai:codex
#[test]
fn phase2_push_guard_refuses_removed_worktree_when_published_heads_differ() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("removed-implementer");
    let err = missing_implementer_worktree_push_gate(
        &gone,
        "bug-1823",
        2317,
        Some("local-head"),
        Some("pr-head"),
    )
    .unwrap_err();
    assert_eq!(err.kind, FailureKind::CiUnavailable);
    assert!(err.reason.contains("local-head"));
    assert!(err.reason.contains("pr-head"));
}

#[test]
fn orchestrator_pr_body_names_orchestrator_opened_fallback() {
    let (title, body) = orchestrator_pr_title_and_body(
        "[AI:codex] fix(orchestrator): recover missing PR (BUG-893)\n\n\
         Test plan:\n\
         - cargo test -p aida-cli-lib real_phase_driver_wiring_tests\n\
         /merge",
    )
    .unwrap();
    assert!(body.ends_with("\n\\/merge"), "{body}"); // trace:BUG-3151 | ai:claude

    assert_eq!(
        title,
        "[AI:codex] fix(orchestrator): recover missing PR (BUG-893)"
    );
    assert!(
        body.contains("Opened by the AIDA orchestrator"),
        "body should make orchestrator authorship explicit: {body}"
    );
    assert!(
        body.contains("Test plan:"),
        "body should preserve the commit body beneath the orchestrator note: {body}"
    );
}

#[test]
fn phase1_no_pr_recovery_uses_implementer_worktree_branch_state() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let root = tmp.path().join("root");
    let implementer = tmp.path().join("implementer");

    git(tmp.path(), &["init", "--bare", "origin.git"]);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "aida@example.invalid"]);
    git(&root, &["config", "user.name", "AIDA Test"]);
    git(&root, &["checkout", "-q", "-b", "main"]);
    git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&root, "file.txt", "base\n", "base");
    git(&root, &["push", "-q", "-u", "origin", "main"]);

    git(
        tmp.path(),
        &["clone", "-q", remote.to_str().unwrap(), "implementer"],
    );
    git(
        &implementer,
        &["config", "user.email", "aida@example.invalid"],
    );
    git(&implementer, &["config", "user.name", "AIDA Test"]);
    git(
        &implementer,
        &["checkout", "-q", "-b", "bug-893", "origin/main"],
    );
    write_commit(
        &implementer,
        "file.txt",
        "base\nfix\n",
        "[AI:codex] fix(orchestrator): recover missing PR (BUG-893)",
    );

    // The orchestrator's main checkout does not have the implementer branch,
    // so the old root-based BUG-459 fallback could not see recoverable work.
    // The BUG-893 path reads the implementer worktree instead, then pushes it
    // before opening the orchestrator-owned PR. trace:BUG-893 | ai:codex
    assert_eq!(branch_commits_ahead_main(&root, "bug-893"), None);
    assert_eq!(branch_commits_ahead_main(&implementer, "bug-893"), Some(1));
    ensure_implementer_branch_pushed(&implementer, "bug-893", true).unwrap();
    assert_eq!(
        git(&remote, &["rev-parse", "bug-893"]),
        git(&implementer, &["rev-parse", "HEAD"])
    );
}

#[test]
fn watchdog_shelve_names_reviewable_branch_and_commit_count() {
    let (_tmp, worktree, _remote) = git_repo_with_origin();
    git(&worktree, &["branch", "-m", "bug-1450"]);
    write_commit(&worktree, "file.txt", "base\n", "base");
    git(&worktree, &["branch", "main"]);
    git(&worktree, &["push", "-q", "origin", "main"]);
    write_commit(
        &worktree,
        "file.txt",
        "base\nreviewable\n",
        "[AI:codex] fix(orchestrator): preserve watchdog work (BUG-1450)",
    );

    let failure = PhaseFailure::of(
        FailureKind::Watchdog,
        "the implementer phase watchdog stopped the session — ceiling exceeded",
    );
    let enriched = watchdog_failure_with_committed_work(failure, &worktree, "bug-1450");

    assert!(enriched.reason.contains("left 1 committed commit(s)"));
    assert!(enriched.reason.contains("reviewable branch `bug-1450`"));
    assert!(enriched
        .hint_override
        .as_deref()
        .unwrap()
        .contains("open or recover its PR"));
}

#[test]
fn watchdog_shelve_explicitly_distinguishes_no_committed_work() {
    let (_tmp, worktree, _remote) = git_repo_with_origin();
    git(&worktree, &["branch", "-m", "bug-1450"]);
    write_commit(&worktree, "file.txt", "base\n", "base");
    git(&worktree, &["branch", "main"]);
    git(&worktree, &["push", "-q", "origin", "main"]);

    let failure = PhaseFailure::of(
        FailureKind::Watchdog,
        "the implementer phase watchdog stopped the session — ceiling exceeded",
    );
    let enriched = watchdog_failure_with_committed_work(failure, &worktree, "bug-1450");

    assert!(enriched.reason.ends_with("left no committed work"));
}

#[cfg_attr(
    windows,
    ignore = "fake aida/gh harness is a bash script; Windows cannot execute shebang fixtures"
)]
#[test]
fn phase1_nonzero_implementer_exit_with_open_pr_still_proceeds() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let root = tmp.path().join("root");
    let branch = "task-1224";

    git(tmp.path(), &["init", "--bare", "origin.git"]);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "aida@example.invalid"]);
    git(&root, &["config", "user.name", "AIDA Test"]);
    git(&root, &["checkout", "-q", "-b", "main"]);
    git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida").join("config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    write_commit(&root, "README.md", "fixture\n", "chore: init");
    git(&root, &["push", "-q", "-u", "origin", "main"]);
    git(&root, &["checkout", "-q", "-b", branch]);

    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        r#"#!/usr/bin/env bash
set -euo pipefail
session_id=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --session-id)
      session_id="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
if [[ -z "$session_id" ]]; then
  echo "missing --session-id" >&2
  exit 64
fi
branch="${AIDA_FAKE_BRANCH:?}"
worktree="${AIDA_FAKE_WORKTREE:?}"
mkdir -p .aida/sessions .aida/headless-logs
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"fake work done"}]}}\n' > ".aida/headless-logs/${branch}-${session_id}.jsonl"
printf 'implemented\n' > implemented.txt
git add implemented.txt
git -c maintenance.auto=false -c gc.auto=0 commit -q -m "[AI:codex] test(orchestrator): fake implementation (TASK-1224)"
git push -q -u origin HEAD:"$branch"
lease_id="lease-task-1224"
cat > ".aida/sessions/${lease_id}.toml" <<EOF
id = "${lease_id}"
scope = "TASK-1224"
slug = "task-1224"
owner = "codex@example.test"
worktree_path = "${worktree}"
branch = "${branch}"
started_at = "2026-09-13T00:00:00Z"
hostname = "test"
role = "implementer"
EOF
cat > ".aida/sessions/${lease_id}.manifest.toml" <<EOF
session_id = "${lease_id}"
planned_at = "2026-09-13T00:00:00Z"
plan_source = "queue work"
claude_session_id = "${session_id}"
items = []
EOF
exit 1
"#,
    );
    let fake_gh = fake_gh(
        tmp.path(),
        r#"#!/usr/bin/env bash
if [[ "$*" == *"pr list"* && "$*" == *"--head task-1224"* ]]; then
  printf '1813\t[AI:codex] test(orchestrator): fake implementation (TASK-1224)\thttps://github.example.invalid/acme/aida/pull/1813\ttask-1224\n'
  exit 0
fi
if [[ "$*" == *"pr list"* ]]; then
  exit 0
fi
exit 1
"#,
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap()),
        ("AIDA_FAKE_BRANCH", branch),
        ("AIDA_FAKE_WORKTREE", root.to_str().unwrap()),
        ("AIDA_EXIT_POLL_MS", "1"),
        ("AIDA_GH_VERIFY_RETRIES", "0"),
    ]);

    let mut driver = driver(&root, "TASK-1224");
    driver.aida_exe = fake_aida;
    driver.retry_implementer_worktree = Some(root.clone());
    driver.retry_implementer_branch = Some(branch.to_string());
    driver.no_human = Some(crate::auto_complete::NoHumanMode::Both);

    // The fake implementer commits, pushes, "opens" a PR according to gh,
    // then exits 1. The BUG-1140/TASK-1224 contract is that the non-zero
    // status does not win over the substrate: open PR discovery proceeds to
    // the CI/review path instead of returning a tool-exit PhaseFailure.
    // trace:TASK-1224 | ai:codex
    match driver.run_implementer() {
        Ok(crate::auto_complete::ImplementerOutcome::PrOpened) => {}
        other => panic!("expected PrOpened after non-zero implementer exit, got {other:?}"),
    }
    assert_eq!(driver.pr_number, Some(1813));
    assert_eq!(driver.branch.as_deref(), Some(branch));
    assert_eq!(
        git(&remote, &["rev-parse", branch]),
        git(&root, &["rev-parse", "HEAD"])
    );
}

#[test]
fn phase3_no_pr_recovery_uses_pushed_branch_after_worktree_teardown() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let root = tmp.path().join("root");
    let implementer = tmp.path().join("implementer");

    git(tmp.path(), &["init", "--bare", "origin.git"]);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "aida@example.invalid"]);
    git(&root, &["config", "user.name", "AIDA Test"]);
    git(&root, &["checkout", "-q", "-b", "main"]);
    git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&root, "file.txt", "base\n", "base");
    git(&root, &["push", "-q", "-u", "origin", "main"]);

    git(
        tmp.path(),
        &["clone", "-q", remote.to_str().unwrap(), "implementer"],
    );
    git(
        &implementer,
        &["config", "user.email", "aida@example.invalid"],
    );
    git(&implementer, &["config", "user.name", "AIDA Test"]);
    git(
        &implementer,
        &["checkout", "-q", "-b", "bug-895", "origin/main"],
    );
    write_commit(
        &implementer,
        "file.txt",
        "base\nphase3\n",
        "[AI:codex] fix(orchestrator): recover pushed branch PR (BUG-895)",
    );
    ensure_implementer_branch_pushed(&implementer, "bug-895", true).unwrap();

    std::fs::remove_dir_all(&implementer).unwrap();
    git(
        &root,
        &[
            "fetch",
            "-q",
            "origin",
            "bug-895:refs/remotes/origin/bug-895",
        ],
    );

    // Phase 3 no longer has the implementer worktree, so recovery must prove
    // origin/<branch> is ahead from the orchestrator checkout and derive the
    // PR title/body from that pushed head. trace:BUG-895 | ai:codex
    assert_eq!(
        pushed_branch_commits_ahead_default(&root, "bug-895")
            .expect("pushed branch should be comparable"),
        1
    );
    let commit_msg = head_commit_message(&root, "origin/bug-895").unwrap();
    let (title, body) = orchestrator_pr_title_and_body(&commit_msg).unwrap();
    assert_eq!(
        title,
        "[AI:codex] fix(orchestrator): recover pushed branch PR (BUG-895)"
    );
    assert!(body.contains("Opened by the AIDA orchestrator"));
}

#[test]
fn discover_lease_zero_candidates_reports_no_session_started() {
    // Multiplicity 0: no lease ever appeared. The failure message tells the
    // operator the session never started — never lists phantom candidates.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".aida").join("sessions")).unwrap();
    let d = driver(root, "TASK-262");
    let err = d
        .discover_orchestrated_lease("aaaaaaaa-1111-7000-8000-000000000000")
        .unwrap_err();
    assert!(
        err.reason.contains("no session lease appeared"),
        "0-candidate failure should say the session never started; got {:?}",
        err.reason
    );
}

#[test]
fn discover_lease_one_match_resolves_branch_and_worktree() {
    // Multiplicity 1: the orchestrated session's claude id pins exactly one
    // lease; discovery returns its (id, branch, worktree).
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude_id = "bbbbbbbb-2222-7000-8000-000000000000";
    mint_lease(root, "019e9999-cccc", "task-262-branch", Some(claude_id));
    // Cross-check the underlying free fn agrees with the method seam.
    assert_eq!(
        find_orchestrated_lease(root, claude_id),
        Some((
            "019e9999-cccc".to_string(),
            "task-262-branch".to_string(),
            std::path::PathBuf::from("/tmp/019e9999-cccc"),
            None,
        )),
    );
    let d = driver(root, "TASK-262");
    let (lease_id, branch, worktree) = d.discover_orchestrated_lease(claude_id).unwrap();
    assert_eq!(lease_id, "019e9999-cccc");
    assert_eq!(branch, "task-262-branch");
    assert_eq!(worktree, std::path::PathBuf::from("/tmp/019e9999-cccc"));
}

#[test]
fn discover_lease_n_candidates_unmatched_id_ignores_unrelated_leases() {
    // Multiplicity N: several concurrent leases on disk, but the
    // orchestrator's claude id matches none of them. They are not actionable
    // and must not be presented as resume candidates. trace:BUG-1485 | ai:codex
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    mint_lease(
        root,
        "019e1111-aaaa",
        "feature-a",
        Some("11111111-aaaa-7000-8000-000000000000"),
    );
    mint_lease(root, "019e2222-bbbb", "feature-b", None);
    let d = driver(root, "TASK-262");
    let err = d
        .discover_orchestrated_lease("no-such-claude-id")
        .unwrap_err();
    // BUG-1629: no lease and no receipt means nothing started, so the
    // failure must not suggest `--resume`. trace:BUG-1629 | ai:claude
    assert!(
        !err.reason.contains("--resume") && err.reason.contains("nothing to resume"),
        "N-candidate failure must say there is nothing to resume; got {:?}",
        err.reason
    );
    assert!(
        !err.reason.contains("019e1111-aaaa") && !err.reason.contains("019e2222-bbbb"),
        "N-candidate failure should ignore unrelated lease ids; got {:?}",
        err.reason
    );
}

#[test]
fn discover_lease_recovers_start_position_after_live_lease_disappears() {
    // BUG-1445 shape: the child gets only far enough to establish its lease,
    // then its lifecycle removes the live files before waitpid returns.
    // trace:BUG-1485 | ai:codex
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude_id = "cccccccc-3333-7000-8000-000000000000";
    mint_lease(root, "019e3333-start", "bug-1485-start", Some(claude_id));
    let lease = fixture_lease(root, "019e3333-start");
    let receipt_path = orchestrated_lease_receipt_path(root, claude_id);
    std::fs::create_dir_all(receipt_path.parent().unwrap()).unwrap();
    std::fs::write(&receipt_path, "stale").unwrap();
    publish_fixture_receipt(root, claude_id, &lease);
    std::fs::remove_file(lease_path(root, &lease.id)).unwrap();
    std::fs::remove_file(crate::session_manifest::manifest_path(root, &lease.id)).unwrap();

    let recovered = driver(root, "BUG-1485")
        .discover_orchestrated_lease(claude_id)
        .unwrap();
    assert_eq!(recovered.0, "019e3333-start");
    assert_eq!(recovered.1, "bug-1485-start");
}

#[test]
fn discover_lease_recovers_post_push_position_after_live_lease_disappears() {
    // BUG-1442 shape: completed work is pushed, then the live lease disappears
    // before PR recovery. The durable receipt retains the exact branch and
    // worktree needed by the existing open-PR recovery path.
    // trace:BUG-1485 | ai:codex
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude_id = "dddddddd-4444-7000-8000-000000000000";
    let (_tmp, worktree, remote) = git_repo_with_origin();
    write_commit(
        &worktree,
        "finished.txt",
        "done\n",
        "fix: completed implementation",
    );
    ensure_implementer_branch_pushed(&worktree, "bug-878", true).unwrap();
    assert!(
        git(
            remote.parent().unwrap(),
            &[
                "--git-dir",
                remote.to_str().unwrap(),
                "rev-parse",
                "refs/heads/bug-878"
            ]
        )
        .len()
            == 40,
        "fixture must reach the post-push position before lease release"
    );

    mint_lease(root, "019e4444-pushed", "bug-878", Some(claude_id));
    let mut lease = fixture_lease(root, "019e4444-pushed");
    lease.worktree_path = worktree.clone();
    publish_fixture_receipt(root, claude_id, &lease);
    std::fs::remove_file(lease_path(root, &lease.id)).unwrap();
    std::fs::remove_file(crate::session_manifest::manifest_path(root, &lease.id)).unwrap();

    let recovered = driver(root, "BUG-1485")
        .discover_orchestrated_lease(claude_id)
        .unwrap();
    assert_eq!(recovered.1, "bug-878");
    assert_eq!(recovered.2, worktree);
}

#[cfg(unix)]
#[test]
fn headless_implementer_empty_launch_retries_and_releases_leases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let stub = root.join("aida-stub");
    crate::test_exec::write_executable(
        &stub,
        r#"#!/usr/bin/env bash
set -eu
if [ "${1:-}" = "session" ] && [ "${2:-}" = "end" ]; then
  lease="${3:-}"
  rm -f ".aida/sessions/${lease}.toml" ".aida/sessions/${lease}.manifest.toml"
  exit 0
fi
spec=""
sid=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "work" ]; then
    spec="$arg"
    prev=""
    continue
  fi
  if [ "$prev" = "--session-id" ]; then
    sid="$arg"
    prev=""
    continue
  fi
  prev="$arg"
done
lease="lease-${sid//-/}"
worktree="$PWD/worktrees/$lease"
mkdir -p .aida/sessions .aida/headless-logs "$worktree"
: > ".aida/headless-logs/bug-826-${sid}.jsonl"
cat > ".aida/sessions/${lease}.toml" <<EOF
id = "$lease"
scope = "$spec"
slug = "bug-826"
owner = "test"
worktree_path = "$worktree"
branch = "bug-826-stub"
started_at = "2026-09-03T00:00:00Z"
hostname = "test"
EOF
cat > ".aida/sessions/${lease}.manifest.toml" <<EOF
session_id = "$lease"
planned_at = "2026-09-03T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
EOF
printf '%s\n' "$sid" >> .aida/attempts
exit 1
"#,
    );

    let mut d = driver(root, "BUG-826");
    d.aida_exe = stub;
    d.no_human = Some(crate::auto_complete::NoHumanMode::Both);
    d.drain_tuning.no_progress = std::time::Duration::ZERO;
    d.drain_tuning.ceiling = std::time::Duration::ZERO;

    let err = d.run_implementer().unwrap_err();
    assert!(
        err.reason.contains("before emitting any output"),
        "final failure should name the empty-log launch death: {}",
        err.reason
    );
    let attempts = std::fs::read_to_string(root.join(".aida/attempts")).unwrap();
    assert_eq!(
        attempts.lines().count(),
        3,
        "the empty-log launch schedule should retry twice before failing"
    );
    assert!(
        list_leases(root).is_empty(),
        "empty launch cleanup must leave no surviving lease"
    );
}

#[cfg(unix)]
#[test]
fn empty_launch_release_removes_the_matching_lease() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let session_id = "bbbbbbbb-2222-7000-8000-000000000000";
    mint_lease(root, "019e3333-empty", "bug-826-branch", Some(session_id));
    std::fs::create_dir_all(root.join(".aida").join("headless-logs")).unwrap();
    std::fs::write(
        root.join(".aida")
            .join("headless-logs")
            .join(format!("bug-826-{session_id}.jsonl")),
        "",
    )
    .unwrap();

    assert_eq!(
        headless_launch_log_evidence(root, session_id),
        Some(super::EmptyLaunchLog::ZeroBytes)
    );
    let mut d = driver(root, "BUG-826");
    let stub = root.join("aida-session-end-stub");
    crate::test_exec::write_executable(
        &stub,
        r#"#!/usr/bin/env bash
set -eu
if [ "${1:-}" = "session" ] && [ "${2:-}" = "end" ]; then
  lease="${3:-}"
  rm -f ".aida/sessions/${lease}.toml" ".aida/sessions/${lease}.manifest.toml"
  exit 0
fi
exit 1
"#,
    );
    d.aida_exe = stub;
    d.release_empty_launch_lease(session_id);
    assert!(
        find_orchestrated_lease(root, session_id).is_none(),
        "released empty launch must not be discoverable as a live lease"
    );
    assert!(
        list_leases(root).is_empty(),
        "released empty launch must not leave a scope-blocking lease"
    );
    // BUG-1716: the parent must FORGET the released lease. Leaving the field
    // set made the TASK-133 compensation read "lease acquired ⇒ work may
    // exist" and skip the pre-bump status restore, stranding the never-started
    // spec NeedsAttention. trace:BUG-1716 | ai:claude
    assert!(
        d.implementer_lease.is_none(),
        "a successfully released empty-launch lease must clear implementer_lease \
         so the TASK-133 compensation can restore the spec's pre-bump status"
    );
    assert!(d.implementer_worktree.is_none());
}

/// BUG-1716 (control): when the auto-release FAILS, the lease fields must stay
/// set — a real lease survives on disk and the BUG-479 restore probe should
/// keep refusing the status restore for it.
// trace:BUG-1716 | ai:claude
#[cfg(unix)]
#[test]
fn failed_empty_launch_release_keeps_the_lease_field() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let session_id = "cccccccc-3333-7000-8000-000000000000";
    mint_lease(root, "019e4444-stuck", "bug-1716-branch", Some(session_id));

    let mut d = driver(root, "BUG-1716");
    let stub = root.join("aida-session-end-fails-stub");
    crate::test_exec::write_executable(&stub, "#!/usr/bin/env bash\nexit 1\n");
    d.aida_exe = stub;
    d.release_empty_launch_lease(session_id);
    assert_eq!(
        d.implementer_lease.as_deref(),
        Some("019e4444-stuck"),
        "a failed auto-release leaves a real lease on disk; the field must say so"
    );
}

/// BUG-1716: a vendor that rejects its own launch (an argv/usage error) exits
/// non-zero WITHOUT ever creating the session log. That must take the same
/// empty-launch lane as BUG-826's zero-byte log — bounded launch retries, the
/// empty lease released, a terminal `LaunchNoOutput` — and must NOT fall
/// through to the work-failure path that classified the TASK-204 incident as
/// `tool-exit`, burned the STORY-975 transient budget (attempt 3/3), and
/// parked the spec NeedsAttention. The stub mimics the real child: it claims
/// a lease, then dies before any log exists.
// trace:BUG-1716 | ai:claude
#[cfg(unix)]
#[test]
fn headless_implementer_missing_log_launch_is_classified_never_started() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let stub = root.join("aida-stub");
    crate::test_exec::write_executable(
        &stub,
        r#"#!/usr/bin/env bash
set -eu
if [ "${1:-}" = "session" ] && [ "${2:-}" = "end" ]; then
  lease="${3:-}"
  rm -f ".aida/sessions/${lease}.toml" ".aida/sessions/${lease}.manifest.toml"
  exit 0
fi
spec=""
sid=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "work" ]; then
    spec="$arg"
    prev=""
    continue
  fi
  if [ "$prev" = "--session-id" ]; then
    sid="$arg"
    prev=""
    continue
  fi
  prev="$arg"
done
lease="lease-${sid//-/}"
worktree="$PWD/worktrees/$lease"
mkdir -p .aida/sessions "$worktree"
cat > ".aida/sessions/${lease}.toml" <<EOF
id = "$lease"
scope = "$spec"
slug = "bug-1716"
owner = "test"
worktree_path = "$worktree"
branch = "bug-1716-stub"
started_at = "2026-09-03T00:00:00Z"
hostname = "test"
EOF
cat > ".aida/sessions/${lease}.manifest.toml" <<EOF
session_id = "$lease"
planned_at = "2026-09-03T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
EOF
printf '%s\n' "$sid" >> .aida/attempts
exit 1
"#,
    );

    let mut d = driver(root, "BUG-1716");
    d.aida_exe = stub;
    d.no_human = Some(crate::auto_complete::NoHumanMode::Both);
    d.drain_tuning.no_progress = std::time::Duration::ZERO;
    d.drain_tuning.ceiling = std::time::Duration::ZERO;

    let err = d.run_implementer().unwrap_err();
    assert_eq!(
        err.kind,
        crate::auto_complete::FailureKind::LaunchNoOutput,
        "a never-created session log is a launch failure, not implementer work \
         that failed: {}",
        err.reason
    );
    assert!(
        err.reason.contains("never started"),
        "the failure must say the agent never started: {}",
        err.reason
    );
    let attempts = std::fs::read_to_string(root.join(".aida/attempts")).unwrap();
    assert_eq!(
        attempts.lines().count(),
        3,
        "the empty-launch schedule retries twice before failing"
    );
    assert!(
        list_leases(root).is_empty(),
        "the never-started launch must leave no surviving lease"
    );
    assert!(
        d.implementer_lease.is_none(),
        "the TASK-133 compensation gate must see no acquired lease, so the spec \
         is restored to its pre-bump status instead of staying NeedsAttention"
    );
}

/// BUG-1716: the session-lease evidence for the missing-log arm, on a real
/// repo. A lease branch ahead of the default branch is real work
/// (`Some(true)` — the failure falls through to substrate verification); a
/// branch at the default tip is a claimed-but-workless lease (`Some(false)`
/// — the TASK-204 empty-launch shape); no lease at all is `None` — the
/// BUG-1629/BUG-1769 lost-child recovery owns that, never this lane.
// trace:BUG-1716 | ai:claude
#[cfg(unix)]
#[test]
fn session_commits_probe_reads_the_lease_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "aida@example.invalid"]);
    git(root, &["config", "user.name", "AIDA Test"]);
    write_commit(root, "base.txt", "base\n", "chore: base");
    git(root, &["branch", "at-default-tip"]);
    git(root, &["checkout", "-q", "-b", "ahead-branch"]);
    write_commit(root, "work.txt", "work\n", "feat: work");
    git(root, &["checkout", "-q", "main"]);

    let ahead_sid = "dddddddd-4444-7000-8000-000000000001";
    let tip_sid = "dddddddd-4444-7000-8000-000000000002";
    mint_lease(root, "019e5555-ahead", "ahead-branch", Some(ahead_sid));
    mint_lease(root, "019e5555-attip", "at-default-tip", Some(tip_sid));

    assert_eq!(
        crate::orchestrated_session_lease_evidence(root, ahead_sid),
        Some(true),
        "a lease branch ahead of the default branch is real work"
    );
    assert_eq!(
        crate::orchestrated_session_lease_evidence(root, tip_sid),
        Some(false),
        "a lease branch at the default tip is a claimed-but-workless lease"
    );
    assert_eq!(
        crate::orchestrated_session_lease_evidence(root, "no-such-session"),
        None,
        "no lease for the session routes to the lost-child recovery, not this lane"
    );
}

/// Build a repo whose `origin` carries BOTH a default branch and a pushed
/// feature branch one commit ahead of it — the exact post-push state phase 2
/// leaves behind before it tears the implementer worktree down.
///
/// `git_repo_with_origin` is not reusable here: it starts directly on
/// `bug-878` with nothing pushed, so there is no origin default ref to
/// measure "ahead" against.
// trace:BUG-1485 | ai:claude
#[cfg(unix)]
fn repo_with_pushed_branch_ahead_of_origin_default(
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(tmp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "aida@example.invalid"]);
    git(&work, &["config", "user.name", "AIDA Test"]);
    git(
        &work,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&work, "base.txt", "base\n", "chore: base");
    git(&work, &["push", "-q", "-u", "origin", "main"]);
    // `default_branch_of` shells out to a hard-coded `gh` first and only then
    // probes origin/HEAD, so the probe has to be able to answer.
    git(&work, &["remote", "set-head", "origin", "main"]);
    git(&work, &["checkout", "-q", "-b", "bug-878"]);
    write_commit(
        &work,
        "finished.txt",
        "done\n",
        "fix: completed implementation (BUG-878)",
    );
    git(&work, &["push", "-q", "-u", "origin", "bug-878"]);
    (tmp, work, remote)
}

/// A `gh` stub that answers `pr create` with a real-shaped URL, so PR recovery
/// can run to COMPLETION instead of stopping at the forge boundary.
#[cfg(unix)]
fn fake_gh_that_opens_pr(dir: &std::path::Path, pr_number: u64) -> std::path::PathBuf {
    let path = dir.join("fake-gh");
    crate::test_exec::write_executable(
        &path,
        format!(
            "#!/usr/bin/env bash\n\
             if [ \"$1\" = \"--version\" ]; then echo 'gh version test'; exit 0; fi\n\
             case \"$*\" in\n\
             \t*\"pr create\"*) echo 'https://github.com/example/aida/pull/{pr_number}'; exit 0 ;;\n\
             \t*\"pr list\"*) exit 0 ;;\n\
             esac\n\
             exit 1\n"
        ),
    );
    path
}

/// BUG-1485 F1: post-push PR recovery must not require the recorded worktree
/// to still exist.
///
/// The previous round recovered the BRANCH from the durable receipt and
/// stopped there. That half was never in dispute. THIS is the disputed half —
/// what recovery does next, when it proceeds against a worktree that is gone.
/// Before the fix, `branch_commits_ahead_main` ran `git -C <missing>`, failed,
/// and `unwrap_or(0)` flattened "could not look" into "looked and found
/// nothing", so recovery returned None and the drain fell through to a generic
/// "run /aida-pr inside the session" failure — against a session that no
/// longer existed.
// trace:BUG-1485 | ai:claude
#[cfg(unix)]
#[test]
fn post_push_pr_recovery_completes_when_the_recorded_worktree_is_gone() {
    let (_tmp, work, _remote) = repo_with_pushed_branch_ahead_of_origin_default();

    // The worktree the lease recorded no longer exists — phase 2 removed it.
    let gone = work.parent().unwrap().join("torn-down-worktree");
    assert!(!gone.exists(), "fixture must model a MISSING worktree");

    // The work itself is safe on origin, which is the whole point: there is
    // something to recover, and the old code could not see it.
    assert_eq!(
        pushed_branch_commits_ahead_default(&work, "bug-878").unwrap(),
        1,
        "fixture must leave origin/bug-878 one commit ahead of origin default"
    );
    assert_eq!(
        branch_commits_ahead_main(&gone, "bug-878"),
        None,
        "the old instrument must be blind here — that blindness IS the defect"
    );

    let fake_gh = fake_gh_that_opens_pr(work.parent().unwrap(), 4242);
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap())]);

    let recovered = try_open_orchestrator_pr_for_no_pr_worktree(
        &work,
        &gone,
        "bug-878",
        crate::forge::ForgeKind::GitHub,
        "BUG-878",
    );

    let (ahead, pr) = recovered.expect(
        "recovery must complete from the pushed branch when the worktree is gone; \
         returning None here is the BUG-1485 failure",
    );
    assert_eq!(ahead, 1, "the recovered ahead-count must come from origin");
    assert_eq!(pr, 4242, "the PR number must come from the forge call");
}

// trace:BUG-2483 | ai:codex
#[cfg(unix)]
#[test]
fn post_push_pr_recovery_accepts_refs_only_drained_slice_without_completion() {
    let (_tmp, work, _remote) = repo_with_pushed_branch_ahead_of_origin_default();
    git(
        &work,
        &[
            "commit",
            "--amend",
            "-m",
            "fix: drained slice (Refs BUG-878)",
        ],
    );
    git(&work, &["push", "-q", "--force", "origin", "bug-878"]);
    assert!(
        crate::trace::ensure_pr_open_spec_attribution(&work, "origin/bug-878", "BUG-878").is_err()
    );
    let gone = work.parent().unwrap().join("torn-down-worktree");
    let fake_gh = fake_gh_that_opens_pr(work.parent().unwrap(), 4242);
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap())]);
    assert_eq!(
        try_open_orchestrator_pr_for_no_pr_worktree(
            &work,
            &gone,
            "bug-878",
            crate::forge::ForgeKind::GitHub,
            "BUG-878"
        ),
        Some((1, 4242))
    );
}

/// The complement, without which the test above is satisfied by a fix that
/// always reports success: when the branch was never pushed there is genuinely
/// nothing to recover, and recovery must still decline rather than invent a PR.
// trace:BUG-1485 | ai:claude
#[cfg(unix)]
#[test]
fn post_push_pr_recovery_declines_when_the_branch_was_never_pushed() {
    let (_tmp, work, _remote) = repo_with_pushed_branch_ahead_of_origin_default();
    let gone = work.parent().unwrap().join("torn-down-worktree");

    let fake_gh = fake_gh_that_opens_pr(work.parent().unwrap(), 4242);
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap())]);

    let recovered = try_open_orchestrator_pr_for_no_pr_worktree(
        &work,
        &gone,
        "branch-that-was-never-pushed",
        crate::forge::ForgeKind::GitHub,
        "BUG-878",
    );
    assert!(
        recovered.is_none(),
        "no pushed branch means nothing to recover; got {recovered:?}"
    );
}

// A `gh` stub that answers `pr list` (the branch-lookup `aida pr ship`
// reuses) with ONE already-open PR for the head, and `pr create` with a
// DIFFERENT PR number. A test asserting the returned PR is the `pr list`
// number, never the `pr create` one, proves adoption happened instead of a
// second PR being opened. trace:TASK-1443 | ai:claude
#[cfg(unix)]
fn fake_gh_with_existing_open_pr(
    dir: &std::path::Path,
    existing_pr: u64,
    branch: &str,
) -> std::path::PathBuf {
    let path = dir.join("fake-gh-existing-pr");
    crate::test_exec::write_executable(
        &path,
        format!(
            "#!/usr/bin/env bash\n\
             if [ \"$1\" = \"--version\" ]; then echo 'gh version test'; exit 0; fi\n\
             case \"$*\" in\n\
             \t*\"pr list\"*) echo -e '{existing_pr}\\ttitle\\thttps://github.com/example/aida/pull/{existing_pr}\\t{branch}'; exit 0 ;;\n\
             \t*\"pr create\"*) echo 'https://github.com/example/aida/pull/9999'; exit 0 ;;\n\
             esac\n\
             exit 1\n"
        ),
    );
    path
}

/// TASK-1443: the orchestrator must not open a second PR for a head that
/// already has an open one (#2042 and #2043 shared a head, 106 seconds
/// apart — two drives raced the same branch). Reuses the BUG-1485
/// pushed-branch-worktree-gone fixture; the `gh` stub answers `pr list`
/// with an existing open PR, and `pr create` with a different number so a
/// regression that skips the adopt-check is caught opening PR #9999
/// instead of returning the existing #2042.
// trace:TASK-1443 | ai:claude
#[cfg(unix)]
#[test]
fn post_push_pr_recovery_adopts_existing_open_pr_instead_of_creating_another() {
    let (_tmp, work, _remote) = repo_with_pushed_branch_ahead_of_origin_default();
    let gone = work.parent().unwrap().join("torn-down-worktree");

    let fake_gh = fake_gh_with_existing_open_pr(work.parent().unwrap(), 2042, "bug-878");
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap())]);

    let recovered = try_open_orchestrator_pr_for_no_pr_worktree(
        &work,
        &gone,
        "bug-878",
        crate::forge::ForgeKind::GitHub,
        "BUG-878",
    );

    let (_ahead, pr) = recovered.expect("an already-open PR must be adopted, not treated as none");
    assert_eq!(
        pr, 2042,
        "must adopt the existing open PR (2042), never call `pr create` for a second one (would be 9999)"
    );
}

/// STORY-080 AC2 (round-3 review finding 3): a PR opened outside aida and
/// adopted by the orchestrator binds the head commit's credited specs'
/// pre-PR verdicts, exactly as a PR aida opens does. Before the fix the
/// adopt path returned before binding, so `newest_verdict(PR-2042)` stayed
/// empty until a verdict was recorded on the PR itself.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[cfg(unix)]
#[test]
fn adopting_an_open_pr_binds_the_specs_pre_pr_verdicts() {
    let (_tmp, work, _remote) = repo_with_pushed_branch_ahead_of_origin_default();
    let gone = work.parent().unwrap().join("torn-down-worktree");

    let fake_gh = fake_gh_with_existing_open_pr(work.parent().unwrap(), 2042, "bug-878");
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_TEST_GH_BINARY", Some(fake_gh.to_str().unwrap())),
        ("AIDA_CONTAINED", None),
    ]);
    let store = crate::gate::ledger::store_root(&work).unwrap();
    let mut early = crate::gate::review_verdict::JsonObj::new();
    for (k, v) in [
        ("verdict", "approved"),
        ("reviewed_sha", "1111111111111111111111111111111111111111"),
        ("recorded_by", "reviewer"),
        ("recorded_at", "2026-10-30T09:00:00Z"),
    ] {
        early.insert(k.to_string(), serde_json::Value::String(v.to_string()));
    }
    crate::gate::review_verdict::write_verdict_object(
        &crate::gate::review_verdict::verdict_path(&store, "BUG-878"),
        &early,
    )
    .unwrap();
    assert_eq!(
        crate::gate::ledger::project::newest_verdict(&work, "PR-2042"),
        None
    );

    let (_ahead, pr) = try_open_orchestrator_pr_for_no_pr_worktree(
        &work,
        &gone,
        "bug-878",
        crate::forge::ForgeKind::GitHub,
        "BUG-878",
    )
    .expect("the open PR is adopted");
    assert_eq!(pr, 2042);
    assert_eq!(
        crate::gate::ledger::project::newest_verdict(&work, "PR-2042"),
        Some(early),
        "the adopted PR answers with the spec's pre-PR verdict"
    );
}

/// TASK-1442 follow-up (containment for BUG-1510): the drain's own PR-open
/// recovery path must refuse to open a PR when the branch's commits are
/// trailered for a DIFFERENT spec than the one this drive is for — the exact
/// shape of the BUG-1510 incident (STORY-1391's drain opened PR #2043 whose
/// commits were all trailered BUG-1420). Reuses the same pushed-branch
/// fixture as the BUG-1485 tests above (worktree gone, work safe on origin,
/// commit trailered `(BUG-878)`); only the expected spec passed to recovery
/// differs. No real `gh` involvement is needed because the guard runs BEFORE
/// the forge is ever called — the fake `gh` stub is still wired so a
/// regression that skips the guard would be caught opening PR #4242 instead
/// of refusing.
// trace:TASK-1442 | ai:claude
#[cfg(unix)]
#[test]
fn post_push_pr_recovery_refuses_when_commit_trailer_names_a_different_spec() {
    let (_tmp, work, _remote) = repo_with_pushed_branch_ahead_of_origin_default();
    let gone = work.parent().unwrap().join("torn-down-worktree");

    let fake_gh = fake_gh_that_opens_pr(work.parent().unwrap(), 4242);
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap())]);

    // The pushed commit is trailered `(BUG-878)` (see the fixture), but this
    // drive claims to be working a DIFFERENT spec — the misattribution.
    let recovered = try_open_orchestrator_pr_for_no_pr_worktree(
        &work,
        &gone,
        "bug-878",
        crate::forge::ForgeKind::GitHub,
        "STORY-1391",
    );
    assert!(
        recovered.is_none(),
        "a branch whose only commit is trailered for a different spec must not get a PR \
         opened under the wrong spec's identity; got {recovered:?}"
    );
}

/// TASK-1444 follow-up: `resolve_shelve_gate_range` must scan the PR's OWN
/// branch, not the caller's current `HEAD`. Reuses the pushed-branch fixture
/// (origin/HEAD set to `main`, branch `bug-878` pushed one commit ahead,
/// trailered `(BUG-878)`), but checks the worktree back out to `main` first —
/// so `HEAD` carries none of that commit. `resolve_gate_range(.., None)`
/// (the pre-TASK-1444 range, `<default>..HEAD`) must come back empty; the
/// branch-aware range must still find the commit on `origin/bug-878`.
// trace:TASK-1444 | ai:claude
#[cfg(unix)] // uses the unix-only `repo_with_pushed_branch_ahead_of_origin_default` fixture
#[test]
fn resolve_shelve_gate_range_uses_the_branch_not_current_head() {
    let (_tmp, work, _remote) = repo_with_pushed_branch_ahead_of_origin_default();
    // The fixture leaves the worktree checked out on `bug-878`; move HEAD
    // back to `main` so it no longer carries the fixture's commit.
    git(&work, &["checkout", "-q", "main"]);

    let head_range = super::resolve_gate_range(&work, None);
    let head_commits = read_commits_in_range(&work, &head_range).unwrap();
    assert!(
        head_commits.is_empty(),
        "HEAD is back on main; the HEAD-based range must not see the branch's commit, got {head_commits:?}"
    );

    let branch_range = resolve_shelve_gate_range(&work, Some("bug-878"))
        .expect("origin/bug-878 was pushed by the fixture and must resolve");
    let branch_commits = read_commits_in_range(&work, &branch_range).unwrap();
    assert!(
        branch_commits
            .iter()
            .any(|(_, subject)| subject.contains("BUG-878")),
        "the branch-aware range must find the pushed branch's own commit, got {branch_commits:?}"
    );

    // No branch to resolve at all → Uncertain territory, never a guess.
    assert!(resolve_shelve_gate_range(&work, None).is_none());
    assert!(resolve_shelve_gate_range(&work, Some("no-such-branch")).is_none());
}

/// TASK-1444 / BUG-1510 end-to-end: when a reviewer verdict's commits are
/// confidently trailered for a DIFFERENT spec than the lease, the shelve
/// must still land on the LEASE spec (never silently flip the other one's
/// status) — with a note on the lease's own `FailureReason` explaining the
/// mismatch. Exercises the real wiring (`RealPhaseDriver::shelve_on_failure`
/// → `resolve_shelve_gate_range` → `decide_shelve_attribution` →
/// `shelve_spec_on_failure`), not just the pure decision function.
// trace:TASK-1444 | ai:claude
#[test]
fn shelve_on_failure_always_shelves_the_lease_spec_with_an_attribution_note() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(tmp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "aida@example.invalid"]);
    git(&work, &["config", "user.name", "AIDA Test"]);
    git(
        &work,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&work, "base.txt", "base\n", "chore: base");
    git(&work, &["push", "-q", "-u", "origin", "main"]);
    git(&work, &["remote", "set-head", "origin", "main"]);
    git(&work, &["checkout", "-q", "-b", "story-1391"]);
    // The PR's own commits are ALL trailered for a different spec — the
    // BUG-1510 incident shape.
    write_commit(
        &work,
        "fix.txt",
        "fix\n",
        "fix(orchestrator): address review findings (BUG-1420)",
    );
    git(&work, &["push", "-q", "-u", "origin", "story-1391"]);
    // Move HEAD off the PR branch so a HEAD-based range (the pre-TASK-1444
    // bug) could not possibly see the right commits by accident.
    git(&work, &["checkout", "-q", "main"]);

    std::fs::create_dir_all(work.join(".aida")).unwrap();
    std::fs::write(
        work.join(".aida").join("config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();

    let mut req = Requirement::new("uses reviewer feedback".to_string(), String::new());
    req.spec_id = Some("STORY-1391".to_string());
    req.status = RequirementStatus::NeedsAttention;
    let mut store = RequirementsStore::default();
    store.requirements.push(req);
    crate::test_env::home_fixture_backend(&work.join(".aida-store"))
        .unwrap()
        .save(&store)
        .unwrap();

    let mut phase_driver = driver(&work, "STORY-1391");
    phase_driver.branch = Some("story-1391".to_string());

    let failure = PhaseFailure::of(
        FailureKind::VerdictRequestChanges,
        "reviewer requested changes",
    );
    // trace:BUG-2736 | ai:codex — triage reopens the spec after shelving's lookup.
    crate::inject_status_write_race(|root| {
        let backend = crate::test_env::home_fixture_backend(root).unwrap();
        let mut req = backend
            .get_requirement_unambiguous("STORY-1391")
            .unwrap()
            .unwrap();
        req.status = RequirementStatus::InProgress;
        backend.update_requirement(&req).unwrap();
    });
    let fr = phase_driver
        .shelve_on_failure(
            "STORY-1391",
            Phase::Reviewer,
            &failure,
            "resolve the reviewer's findings",
        )
        .unwrap()
        .expect("a shelvable InProgress spec must produce a FailureReason");

    assert!(
        fr.detail.contains("BUG-1420") && fr.detail.contains("attribution"),
        "expected the lease's own FailureReason to note the mismatched attribution, got: {}",
        fr.detail
    );

    let reloaded = crate::test_env::home_fixture_backend(&work.join(".aida-store"))
        .unwrap()
        .load()
        .unwrap();
    let lease_req = reloaded
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some("STORY-1391"))
        .expect("lease spec must still be in the store");
    assert_eq!(
        lease_req.status,
        RequirementStatus::NeedsAttention,
        "the shelve must always land on the LEASE spec, never silently skip it"
    );
    // trace:BUG-2736 | ai:codex
    assert!(lease_req.comments.iter().any(|comment| {
        comment.author == aida_core::conflict::ORCHESTRATOR_SHELVE_AUTHOR
            && comment.content
                == "Shelved by leases::shelve_spec_on_failure during reviewer: verdict:request-changes"
    }));
    assert!(lease_req
        .failure_reason
        .as_ref()
        .unwrap()
        .detail
        .contains("BUG-1420"));

    // Sanity check against the pure decision function directly, confirming
    // the wiring and the pure core agree on this shape.
    let range = resolve_shelve_gate_range(&work, Some("story-1391")).unwrap();
    let commits = read_commits_in_range(&work, &range).unwrap();
    assert_eq!(
        decide_shelve_attribution(&commits, "STORY-1391"),
        ShelveAttribution::Reattributed("BUG-1420".to_string())
    );
}

/// BUG-1527: a drain dispatched for one spec must not accept an implementer
/// that swapped to a DIFFERENT spec's branch mid-phase and write Done for
/// the dispatched spec on that other spec's work. The fake `aida` launcher
/// plays the implementer: it records the lease with the ORIGINALLY-dispatched
/// branch (the session-start snapshot `reconcile_orchestrated_branch` reads),
/// but checks the worktree out onto a totally different branch and commits
/// there trailered for a different spec — exactly BUG-1527's incident shape
/// (`bug-1442-work` -> `bug-1485-work`). `run_implementer()` must refuse
/// BEFORE any PR lookup or Done write: no `gh` stub is even wired, so a
/// regression that fell through to the PR-lookup/Done-write path would fail
/// this test by trying (and failing) to spawn `gh`, not just by writing the
/// wrong status.
// trace:BUG-1527 | ai:claude
#[cfg(unix)]
#[test]
fn phase1_refuses_when_implementer_ends_on_another_specs_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let root = tmp.path().join("root");
    let dispatched_branch = "story-9001-work";

    git(tmp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "aida@example.invalid"]);
    git(&root, &["config", "user.name", "AIDA Test"]);
    git(&root, &["checkout", "-q", "-b", "main"]);
    git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&root, "README.md", "fixture\n", "chore: init");
    git(&root, &["push", "-q", "-u", "origin", "main"]);
    git(&root, &["remote", "set-head", "origin", "main"]);
    git(&root, &["checkout", "-q", "-b", dispatched_branch]);

    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        r#"#!/usr/bin/env bash
set -euo pipefail
session_id=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --session-id)
      session_id="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
mkdir -p .aida/sessions .aida/headless-logs
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"fake work done"}]}}\n' > ".aida/headless-logs/${AIDA_FAKE_BRANCH}-${session_id}.jsonl"
# The swap: check out a DIFFERENT branch than the one this phase was
# dispatched for, and commit work trailered for a DIFFERENT spec.
git checkout -q -b "${AIDA_SWAP_BRANCH}"
printf 'swapped\n' > swapped.txt
git add swapped.txt
git -c maintenance.auto=false -c gc.auto=0 commit -q -m "[AI:codex] fix(other): unrelated fix (${AIDA_SWAP_SPEC})"
lease_id="lease-bug-1527"
cat > ".aida/sessions/${lease_id}.toml" <<EOF
id = "${lease_id}"
scope = "STORY-9001"
slug = "story-9001"
owner = "codex@example.test"
worktree_path = "${AIDA_FAKE_WORKTREE}"
branch = "${AIDA_FAKE_BRANCH}"
started_at = "2026-09-23T00:00:00Z"
hostname = "test"
role = "implementer"
EOF
cat > ".aida/sessions/${lease_id}.manifest.toml" <<EOF
session_id = "${lease_id}"
planned_at = "2026-09-23T00:00:00Z"
plan_source = "queue work"
claude_session_id = "${session_id}"
items = []
EOF
exit 0
"#,
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_FAKE_BRANCH", dispatched_branch),
        ("AIDA_SWAP_BRANCH", "bug-9002-work"),
        ("AIDA_SWAP_SPEC", "BUG-9002"),
        ("AIDA_FAKE_WORKTREE", root.to_str().unwrap()),
        ("AIDA_EXIT_POLL_MS", "1"),
        ("AIDA_GH_VERIFY_RETRIES", "0"),
    ]);

    let mut driver = driver(&root, "STORY-9001");
    driver.aida_exe = fake_aida;
    driver.no_human = Some(crate::auto_complete::NoHumanMode::Both);

    let outcome = driver.run_implementer();
    let failure = match outcome {
        Err(f) => f,
        Ok(ok) => {
            panic!("expected the swap to refuse phase 1, got a success outcome instead: {ok:?}")
        }
    };
    assert_eq!(failure.kind, FailureKind::ShippedMismatch);
    assert!(
        failure.reason.contains(dispatched_branch) && failure.reason.contains("bug-9002-work"),
        "expected the failure to name both the dispatched and the swapped-to branch, got: {}",
        failure.reason
    );
    assert!(
        failure.reason.contains("BUG-9002"),
        "expected the failure to name which spec the swapped branch actually credits, got: {}",
        failure.reason
    );

    // The dispatched spec's own branch never moved, and the swapped-to
    // branch's PR was never looked up or touched — `driver.pr_number` stays
    // unset, proving no Done write (which requires a PR) was ever attempted.
    assert_eq!(driver.pr_number, None);
}

/// BUG-2684: a drain's phase-1 child whose lane disk preflight refused below
/// the floor rolled its setup back and exits deferred. The phase reports a
/// `DiskDeferred` failure at once: it is never shelved, never retried as a
/// transient, and never spends the lost-child replacement launch, so the spec
/// stays queued for the next ordinary admission.
// trace:BUG-2684 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2684_phase1_disk_deferral_parks_nothing_and_launches_no_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let root = tmp.path().join("root");
    git(tmp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "aida@example.invalid"]);
    git(&root, &["config", "user.name", "AIDA Test"]);
    git(&root, &["checkout", "-q", "-b", "main"]);
    git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&root, "README.md", "fixture\n", "chore: init");
    git(&root, &["push", "-q", "-u", "origin", "main"]);
    git(&root, &["remote", "set-head", "origin", "main"]);
    git(&root, &["checkout", "-q", "-b", "story-9003-work"]);

    // The child counts its launches, then exits as the deferred pickup does.
    let launches = tmp.path().join("launches");
    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        &format!(
            "#!/usr/bin/env bash\necho launched >> {}\nexit {}\n",
            launches.display(),
            crate::lane_disk_deferral::EXIT_CODE
        ),
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_EXIT_POLL_MS", "1"),
        ("AIDA_GH_VERIFY_RETRIES", "0"),
    ]);
    let mut driver = driver(&root, "STORY-9003");
    driver.aida_exe = fake_aida;
    driver.no_human = Some(crate::auto_complete::NoHumanMode::Both);

    let failure = match driver.run_implementer() {
        Err(f) => f,
        Ok(ok) => panic!("a deferred launch must not succeed: {ok:?}"),
    };
    assert_eq!(
        failure.kind,
        FailureKind::DiskDeferred,
        "{}",
        failure.reason
    );
    assert!(
        failure.reason.contains("STORY-9003 stays queued"),
        "{}",
        failure.reason
    );
    assert_eq!(
        std::fs::read_to_string(&launches).unwrap(),
        "launched\n",
        "no replacement launch is spent on a deferral"
    );
    assert!(
        !FailureKind::DiskDeferred.is_shelvable(),
        "nothing is parked"
    );
    assert!(!crate::auto_complete::is_transient_retry_cause(
        FailureKind::DiskDeferred.cause_slug()
    ));
    assert_eq!(
        driver.reconcile_failure(Phase::Implementer, &failure),
        PhaseReconcile::GenuineFailure
    );
}

// ============================================================================
// TASK-1449: `RealPhaseDriver::rework_no_op_failure` refuses on unknowns and
// compares against the blocking verdict's reviewed_sha on the DISPATCHED
// branch, rather than failing open. Tests set `rework_guard` /
// `phase_done_pr` directly — `begin_rework_guard`'s arming path is exercised
// elsewhere; these cover the guard's own judgment once armed.
//
// TASK-1449 (post-review hardening): `dispatched_branch_head_sha` reads
// ONLY `origin/<branch>` (fetched first, best effort) — no same-named local
// branch fallback — so the fixture below gives every dispatched branch a
// real bare-repo `origin` and PUSHES to it; a commit that never reaches
// origin is invisible to the guard, exactly as in production (a dispatched
// round's PR lives on origin by definition).
// ============================================================================

/// `main` with one commit, plus a DISPATCHED branch forked from it, both
/// pushed to a real bare-repo `origin` — the shape `rework_no_op_failure`
/// judges. Returns the worktree root.
fn rework_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let bare = tmp.path().join("origin.git");
    let root = tmp.path().join("work");
    std::fs::create_dir_all(&root).unwrap();
    git(tmp.path(), &["init", "--bare", "-q", "origin.git"]);
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.email", "aida@example.invalid"]);
    git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&root, &["config", "user.name", "AIDA Test"]);
    write_commit(&root, "README.md", "root\n", "chore: seed (TASK-0)");
    git(&root, &["push", "-q", "origin", "main"]);
    git(&root, &["checkout", "-q", "-b", "task-1449-work"]);
    git(&root, &["push", "-q", "-u", "origin", "task-1449-work"]);
    (tmp, root)
}

/// Push the dispatched branch's current local HEAD to `origin`, exactly as
/// an implementer's round would — the guard reads only `origin/<branch>`.
fn push_dispatched(root: &std::path::Path) {
    git(root, &["push", "-q", "origin", "task-1449-work"]);
}

#[test]
fn rework_no_op_failure_is_none_when_guard_is_not_armed() {
    // A genuine first-round (non-rework) advance must never trip the guard —
    // it is armed only when a blocking verdict exists.
    let (_tmp, root) = rework_fixture();
    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = None;
    d.phase_done_pr = Some(1);
    assert!(d.rework_no_op_failure().is_none());
}

#[test]
fn rework_no_op_fires_when_dispatched_branch_head_equals_reviewed_sha() {
    let (_tmp, root) = rework_fixture();
    write_commit(&root, "impl.rs", "v1\n", "fix: attempt one (TASK-1449)");
    push_dispatched(&root);
    let head = git(&root, &["rev-parse", "HEAD"]);

    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        Some(head),
        None,
        "outstanding review findings".to_string(),
        3,
    ));
    d.phase_done_pr = Some(77);

    let failure = d
        .rework_no_op_failure()
        .expect("an unmoved dispatched branch must refuse to advance");
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
    assert!(failure.reason.contains("ROUND 3"), "{}", failure.reason);
}

#[test]
fn rework_no_op_fires_when_some_other_head_moved_but_not_the_dispatched_branch() {
    // BUG-1522 AC7 shape: a DIFFERENT branch gains a commit (simulating
    // another PR's head moving) while the DISPATCHED branch sits untouched
    // at the reviewed sha. The guard must still fire.
    let (_tmp, root) = rework_fixture();
    let reviewed_sha = git(&root, &["rev-parse", "HEAD"]);
    git(&root, &["checkout", "-q", "-b", "unrelated-other-pr"]);
    write_commit(&root, "other.rs", "v1\n", "fix: unrelated work (BUG-9998)");
    git(&root, &["checkout", "-q", "task-1449-work"]);

    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        Some(reviewed_sha),
        None,
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(77);

    let failure = d
        .rework_no_op_failure()
        .expect("another branch moving must not excuse the dispatched branch's own no-op");
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
}

#[test]
fn rework_no_op_passes_on_genuine_new_content_on_the_dispatched_branch() {
    let (_tmp, root) = rework_fixture();
    let reviewed_sha = git(&root, &["rev-parse", "HEAD"]);
    write_commit(
        &root,
        "impl.rs",
        "v2 — real fix\n",
        "fix: address findings (TASK-1449)",
    );
    push_dispatched(&root);
    let after = git(&root, &["rev-parse", "HEAD"]);
    assert_ne!(reviewed_sha, after);

    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        Some(reviewed_sha),
        None,
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(77);

    assert!(
        d.rework_no_op_failure().is_none(),
        "genuine new patch-unique content must be allowed to proceed"
    );
}

#[test]
fn rework_no_op_passes_on_sha_less_verdict_with_a_new_commit() {
    // TASK-1449 (rework, common-path regression): ~86% of verdicts carry no
    // reviewed_sha. A missing sha must NOT itself refuse — the guard falls
    // back to the dispatched branch's head captured at ARM TIME, and a real
    // commit pushed since then must be allowed to proceed.
    let (_tmp, root) = rework_fixture();
    let arm_time_head = git(&root, &["rev-parse", "HEAD"]);
    write_commit(
        &root,
        "impl.rs",
        "v2 — real fix\n",
        "fix: address findings (TASK-1449)",
    );
    push_dispatched(&root);

    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        None, // no reviewed_sha on the blocking verdict
        Some(arm_time_head),
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(77);

    assert!(
        d.rework_no_op_failure().is_none(),
        "a sha-less verdict with a genuine new commit must be allowed to proceed"
    );
}

#[test]
fn rework_no_op_fires_on_sha_less_verdict_with_an_unchanged_head() {
    // TASK-1449 (rework, common-path regression): with no reviewed_sha, the
    // arm-time dispatched-branch head is the fallback baseline. When the
    // round produces no commits at all, that baseline still catches the
    // no-op — falling back does not mean "always pass".
    let (_tmp, root) = rework_fixture();
    let arm_time_head = git(&root, &["rev-parse", "HEAD"]);

    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        None, // no reviewed_sha on the blocking verdict
        Some(arm_time_head),
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(77);

    let failure = d
        .rework_no_op_failure()
        .expect("a sha-less verdict with an unchanged head must still fire as a no-op");
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
}

#[test]
fn rework_no_op_refuses_only_when_both_sha_and_arm_time_head_are_missing() {
    // TASK-1449 AC3: refuse (UNKNOWN) ONLY when neither the verdict's
    // reviewed_sha nor the arm-time head could be established — never
    // merely because the sha is missing.
    let (_tmp, root) = rework_fixture();
    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        None,
        None,
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(77);

    let failure = d
        .rework_no_op_failure()
        .expect("with no baseline at all, the guard must refuse rather than silently pass");
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
    assert!(failure.reason.contains("neither"), "{}", failure.reason);
}

#[test]
fn rework_no_op_refuses_when_dispatched_branch_head_is_unreadable() {
    // TASK-1449 AC1: an unreadable head (here: the dispatched branch was
    // never created) is UNKNOWN — refuse, never advance.
    let (_tmp, root) = rework_fixture();
    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "branch-that-does-not-exist".to_string(),
        Some("deadbeef".repeat(5)),
        None,
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(77);

    let failure = d
        .rework_no_op_failure()
        .expect("an unreadable dispatched-branch head must refuse rather than silently pass");
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
    assert!(
        failure.reason.contains("could not be read"),
        "{}",
        failure.reason
    );
}

#[test]
fn rework_no_op_fires_even_when_pr_number_is_none_this_round() {
    // TASK-1449 AC4: the Held/Inconclusive `ImplementerOutcome` arms capture
    // no PR (`phase_done_pr` stays `None`). The old `phase_done_pr !=
    // Some(pr)` gate made the guard unreachable there; the dispatched-branch
    // comparison must not depend on `phase_done_pr` at all.
    let (_tmp, root) = rework_fixture();
    let head = git(&root, &["rev-parse", "HEAD"]);

    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        Some(head),
        None,
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = None; // Held/Inconclusive: no PR captured this round.

    let failure = d
        .rework_no_op_failure()
        .expect("a None phase_done_pr must not disarm the guard");
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
}

// Uses a bash-script fake `gh`, which Windows cannot execute.
// trace:BUG-1556 | ai:claude
#[cfg(unix)]
#[test]
fn rework_no_op_catches_phase_done_pr_bound_to_another_specs_pr() {
    // TASK-1449 AC3 / the BUG-1527 shape: this round's own `phase_done_pr`
    // names a DIFFERENT, real PR whose commits credit another spec entirely.
    // The old `phase_done_pr != Some(pr) => return None` exit treated that
    // mismatch as license to advance. The attribution check must name it,
    // and the dispatched-branch comparison (unaffected by `phase_done_pr`)
    // must still fire regardless.
    let (_tmp, root) = rework_fixture();
    let reviewed_sha = git(&root, &["rev-parse", "HEAD"]);
    // The fixture's `origin` is a local bare repo (for the other tests'
    // real push/fetch); repoint it at a fake GitHub URL so the driver
    // resolves `ForgeKind::GitHub` below.
    git(
        &root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );
    git(&root, &["checkout", "-q", "-b", "other-spec-work"]);
    write_commit(
        &root,
        "other.rs",
        "v1\n",
        "fix(x): unrelated fix (BUG-9999)",
    );
    git(&root, &["checkout", "-q", "task-1449-work"]);

    let gh = fake_gh(
        &root,
        r#"#!/usr/bin/env bash
if [[ "${1:-}" == "pr" && "${2:-}" == "view" && "${3:-}" == "999" ]]; then
  cat <<'JSON'
{
  "state": "OPEN",
  "title": "unrelated fix",
  "mergedAt": null,
  "baseRefName": "main",
  "headRefName": "other-spec-work",
  "headRefOid": "deadbeefcafe",
  "isCrossRepository": false,
  "headRepository": {"nameWithOwner": "acme/repo"},
  "isDraft": false
}
JSON
  exit 0
fi
exit 1
"#,
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", gh.to_str().unwrap())]);

    let mut d = driver(&root, "TASK-1449");
    // The driver already cached its `ForgeKind::GitHub` at construction from
    // the remote URL above (needed for `pr_head_ref_best_effort`'s
    // `gh`-mocked `change_metadata` call); drop the (fake, unreachable)
    // remote now so `rework_no_op_failure`'s best-effort `git fetch origin`
    // fails instantly ("no such remote") instead of touching the network.
    git(&root, &["remote", "remove", "origin"]);
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        Some(reviewed_sha),
        None,
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(999);

    let failure = d
        .rework_no_op_failure()
        .expect("a mismatched, misattributed PR must refuse rather than pass silently");
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
    assert!(
        failure.reason.contains("PR-999") && failure.reason.contains("not attributed"),
        "expected the misattribution to be named explicitly, got: {}",
        failure.reason
    );
}

#[test]
fn rework_no_op_fires_when_arm_time_local_ref_was_stale_before_fetch() {
    // TASK-1449 (post-review hardening): reproduces the exact regression the
    // reviewer flagged. `root`'s local `origin/task-1449-work` tracking ref
    // is STALE at "arm time" — a SECOND clone of the same bare origin pushed
    // a commit `root` never fetched. Without fetching at arm time, the
    // baseline would be the stale local sha W; after the (genuinely no-op)
    // round, the after-read (which DID fetch) sees the real origin head X —
    // and X differs from W with real content, so a naive comparison reads
    // that as "content changed" and wrongly lets a no-op round through, even
    // though X was already on origin before this round ever started.
    //
    // This exercises the SAME low-level capture `begin_rework_guard` uses
    // (`dispatched_branch_head_sha`) directly for the arm-time read, rather
    // than driving `begin_rework_guard` end-to-end: that needs a real
    // forge-side open PR + a recorded blocking verdict, and `PureGitForge`
    // (the only forge a local bare-repo origin resolves to) never finds a
    // change (`change_for_spec` always returns `NoChange`), so a pure-git
    // fixture cannot arm the guard through the public entry point. The
    // capture helper below is the exact function `begin_rework_guard` calls.
    let (_tmp, root) = rework_fixture();

    // A second clone of the SAME origin, simulating a different process /
    // machine that pushed progress `root` hasn't fetched yet.
    let bare = root
        .parent()
        .unwrap()
        .join("origin.git")
        .to_str()
        .unwrap()
        .to_string();
    let other_clone = root.parent().unwrap().join("other-clone");
    git(
        root.parent().unwrap(),
        &["clone", "-q", &bare, "other-clone"],
    );
    git(
        &other_clone,
        &[
            "checkout",
            "-q",
            "-b",
            "task-1449-work",
            "origin/task-1449-work",
        ],
    );
    git(
        &other_clone,
        &["config", "user.email", "aida@example.invalid"],
    );
    git(&other_clone, &["config", "user.name", "AIDA Test"]);
    write_commit(
        &other_clone,
        "impl.rs",
        "v1 — already-reviewed content\n",
        "fix: prior round's real work (TASK-1449)",
    );
    git(&other_clone, &["push", "-q", "origin", "task-1449-work"]);
    let real_origin_head = git(&other_clone, &["rev-parse", "HEAD"]);

    // `root` never re-fetched — its local `origin/task-1449-work` tracking
    // ref is still the stale seed sha (confirm the staleness is real).
    let stale_local_ref = git(&root, &["rev-parse", "origin/task-1449-work"]);
    assert_ne!(
        stale_local_ref, real_origin_head,
        "the fixture must start genuinely stale for this test to mean anything"
    );

    // The fixed arm-time capture: fetches, so it reads the REAL origin head,
    // not the stale cached ref.
    let arm_time_head = dispatched_branch_head_sha(&root, "task-1449-work")
        .expect("origin/task-1449-work must be readable after a fetch");
    assert_eq!(
        arm_time_head, real_origin_head,
        "arm-time capture must fetch before reading, not trust a stale local ref"
    );

    // The round produces NO further commits — origin/task-1449-work stays at
    // `real_origin_head` for the rest of this test.
    let mut d = driver(&root, "TASK-1449");
    d.rework_guard = Some((
        77,
        "task-1449-work".to_string(),
        None, // sha-less verdict — exercises the arm-time-head fallback too
        Some(arm_time_head),
        "outstanding review findings".to_string(),
        2,
    ));
    d.phase_done_pr = Some(77);

    let failure = d.rework_no_op_failure().expect(
        "a stale arm-time local ref must not manufacture a false 'content changed' — \
             the round is a genuine no-op",
    );
    assert_eq!(failure.kind, FailureKind::ReworkNoOp);
}

/// Minimal repo with a local `main` the tests below branch off. No origin
/// remote needed — `resolve_default_branch_ref` falls back to a plain local
/// `main` branch when no `origin/HEAD` is configured.
// trace:TASK-1457 | ai:claude
fn repo_on_default_branch() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "aida@example.invalid"]);
    git(&work, &["config", "user.name", "AIDA Test"]);
    write_commit(&work, "base.txt", "base\n", "chore: base");
    (tmp, work)
}

/// TASK-1457 (BUG-1527 follow-up): `classify_branch_swap_attribution` is the
/// exact function `RealPhaseDriver::run_implementer`'s branch-swap gate
/// calls, so exercising it directly here is exercising the real seam without
/// the heavier fake-`aida`-launcher fixture. Three commit shapes that share
/// a swapped-to branch with the dispatched spec's own trailer must all
/// PROCEED (`Confirmed`) — never read as a swap:
///
///   - a same-spec rename (BUG-223): the only commit still trailers the
///     dispatched spec under its new branch name;
///   - a stacked branch: a predecessor spec's commit sits under this spec's
///     own commit, but the dispatched spec's own trailer is still present;
///   - a both-ids branch: a single commit trailers this spec AND another.
///
/// A fourth shape — a same-spec rename whose commits simply have not been
/// trailered yet — must NOT read as `Confirmed` (nothing credits the
/// dispatched spec) but must ALSO not read as the confident `Reattributed`
/// swap a real different-spec trailer produces: it is `Uncertain`, the
/// PRIN-5 "absent evidence" outcome, asserted here as a control alongside a
/// genuine swap.
// trace:BUG-1527 trace:TASK-1457 | ai:claude
#[test]
fn branch_swap_attribution_classifies_rename_stacked_both_ids_and_uncertain() {
    // Same-spec rename (BUG-223): proceeds.
    let (_tmp, work) = repo_on_default_branch();
    git(&work, &["checkout", "-q", "-b", "renamed-branch"]);
    write_commit(&work, "a.txt", "a\n", "fix(x): rename only (STORY-9001)");
    assert_eq!(
        super::classify_branch_swap_attribution(&work, "renamed-branch", "STORY-9001"),
        ShelveAttribution::Confirmed("STORY-9001".to_string()),
        "a same-spec rename must proceed"
    );

    // Stacked branch: a predecessor spec's commit plus this spec's own —
    // proceeds because this spec's own trailer is present somewhere on it.
    let (_tmp2, work2) = repo_on_default_branch();
    git(&work2, &["checkout", "-q", "-b", "stacked-branch"]);
    write_commit(
        &work2,
        "b.txt",
        "b\n",
        "fix(x): predecessor work (BUG-8999)",
    );
    write_commit(
        &work2,
        "c.txt",
        "c\n",
        "fix(x): this spec's work (STORY-9001)",
    );
    assert_eq!(
        super::classify_branch_swap_attribution(&work2, "stacked-branch", "STORY-9001"),
        ShelveAttribution::Confirmed("STORY-9001".to_string()),
        "a stacked branch carrying this spec's own trailer must proceed"
    );

    // Both-ids branch: a single commit trailers this spec AND another —
    // proceeds, same rule.
    let (_tmp3, work3) = repo_on_default_branch();
    git(&work3, &["checkout", "-q", "-b", "both-ids-branch"]);
    write_commit(
        &work3,
        "d.txt",
        "d\n",
        "fix(x): shared fix (STORY-9001) (BUG-8999)",
    );
    assert_eq!(
        super::classify_branch_swap_attribution(&work3, "both-ids-branch", "STORY-9001"),
        ShelveAttribution::Confirmed("STORY-9001".to_string()),
        "a commit trailering both this spec and another must proceed"
    );

    // Control: a genuine swap — the only commit confidently names a
    // DIFFERENT spec and nothing names this one.
    let (_tmp4, work4) = repo_on_default_branch();
    git(&work4, &["checkout", "-q", "-b", "genuine-swap-branch"]);
    write_commit(&work4, "e.txt", "e\n", "fix(other): unrelated (BUG-9002)");
    assert_eq!(
        super::classify_branch_swap_attribution(&work4, "genuine-swap-branch", "STORY-9001"),
        ShelveAttribution::Reattributed("BUG-9002".to_string()),
        "a trailer confidently naming a different spec is a genuine swap"
    );

    // TASK-1457 item 4: a same-spec rename whose commit carries NO trailer
    // at all — absent evidence, not contrary evidence. Must be `Uncertain`,
    // never `Reattributed` (there is nothing here to swap onto).
    let (_tmp5, work5) = repo_on_default_branch();
    git(
        &work5,
        &["checkout", "-q", "-b", "trailerless-rename-branch"],
    );
    write_commit(
        &work5,
        "f.txt",
        "f\n",
        "chore: continue work under the renamed branch",
    );
    assert_eq!(
        super::classify_branch_swap_attribution(&work5, "trailerless-rename-branch", "STORY-9001"),
        ShelveAttribution::Uncertain("no commit on this PR carries a spec-ID trailer".to_string()),
        "a trailer-less rename is absent evidence, not a confirmed swap"
    );
}

/// TASK-1457 item 4, end to end: exercise the exact same fake-`aida`-launcher
/// seam as `phase1_refuses_when_implementer_ends_on_another_specs_branch`,
/// but the swapped-to branch's commit carries NO spec-ID trailer at all —
/// the legitimate-rename-not-yet-trailered shape. Before this change this
/// reported the same confidently-worded "branch swapped mid-phase ... credits
/// BUG-9002" message a genuine swap gets, which is misleading when nothing
/// was ever established about another spec. The phase must still fail this
/// pass (a PR/Done write under unconfirmed attribution is unsafe either way
/// — PRIN-5), but the wording must say attribution is unknown, not assert a
/// swap that was never confirmed.
// trace:BUG-1527 trace:TASK-1457 | ai:claude
#[cfg(unix)]
#[test]
fn phase1_reports_attribution_unknown_for_a_trailerless_rename_not_a_swap() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let root = tmp.path().join("root");
    let dispatched_branch = "story-9001-work";

    git(tmp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "aida@example.invalid"]);
    git(&root, &["config", "user.name", "AIDA Test"]);
    git(&root, &["checkout", "-q", "-b", "main"]);
    git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&root, "README.md", "fixture\n", "chore: init");
    git(&root, &["push", "-q", "-u", "origin", "main"]);
    git(&root, &["remote", "set-head", "origin", "main"]);
    git(&root, &["checkout", "-q", "-b", dispatched_branch]);

    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        r#"#!/usr/bin/env bash
set -euo pipefail
session_id=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --session-id)
      session_id="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
mkdir -p .aida/sessions .aida/headless-logs
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"fake work done"}]}}\n' > ".aida/headless-logs/${AIDA_FAKE_BRANCH}-${session_id}.jsonl"
# BUG-223 rename with no trailer yet — a legitimate rename, not a swap.
git checkout -q -b "${AIDA_SWAP_BRANCH}"
printf 'renamed\n' > renamed.txt
git add renamed.txt
git -c maintenance.auto=false -c gc.auto=0 commit -q -m "chore: continue work under the renamed branch"
lease_id="lease-task-1457"
cat > ".aida/sessions/${lease_id}.toml" <<EOF
id = "${lease_id}"
scope = "STORY-9001"
slug = "story-9001"
owner = "codex@example.test"
worktree_path = "${AIDA_FAKE_WORKTREE}"
branch = "${AIDA_FAKE_BRANCH}"
started_at = "2026-09-23T00:00:00Z"
hostname = "test"
role = "implementer"
EOF
cat > ".aida/sessions/${lease_id}.manifest.toml" <<EOF
session_id = "${lease_id}"
planned_at = "2026-09-23T00:00:00Z"
plan_source = "queue work"
claude_session_id = "${session_id}"
items = []
EOF
exit 0
"#,
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_FAKE_BRANCH", dispatched_branch),
        ("AIDA_SWAP_BRANCH", "story-9001-work-renamed"),
        ("AIDA_FAKE_WORKTREE", root.to_str().unwrap()),
        ("AIDA_EXIT_POLL_MS", "1"),
        ("AIDA_GH_VERIFY_RETRIES", "0"),
    ]);

    let mut driver = driver(&root, "STORY-9001");
    driver.aida_exe = fake_aida;
    driver.no_human = Some(crate::auto_complete::NoHumanMode::Both);

    let outcome = driver.run_implementer();
    let failure = match outcome {
        Err(f) => f,
        Ok(ok) => {
            panic!(
                "expected the trailer-less rename to still fail phase 1 pending attribution, \
                 got a success outcome instead: {ok:?}"
            )
        }
    };
    assert_eq!(failure.kind, FailureKind::ShippedMismatch);
    assert!(
        !failure.reason.contains("swapped"),
        "a trailer-less rename must not be worded as a confirmed swap, got: {}",
        failure.reason
    );
    assert!(
        failure.reason.contains("attribution unknown"),
        "expected the failure to say attribution is unknown, not assert a swap, got: {}",
        failure.reason
    );
    assert!(
        failure.reason.contains("BUG-223"),
        "expected the failure to name the same-spec-rename possibility, got: {}",
        failure.reason
    );

    // Still no PR lookup or Done write attempted — unconfirmed attribution
    // is unsafe either way (PRIN-5), exactly like the genuine-swap case.
    assert_eq!(driver.pr_number, None);
}

/// TASK-1457 item 3: `ensure_spec_done_after_pr`'s BUG-1527 gate — a PR whose
/// commits confidently credit a DIFFERENT spec must never flip the
/// dispatched spec to Done, even though a PR did open on the branch that was
/// handed to it.
// trace:BUG-1527 trace:TASK-1457 | ai:claude
#[test]
fn ensure_spec_done_after_pr_skips_the_write_when_the_pr_credits_another_spec() {
    let (_tmp, work, store_dir) = fixture_repo_and_store_with_inprogress_spec("STORY-9001");
    git(&work, &["checkout", "-q", "-b", "swap-branch"]);
    write_commit(
        &work,
        "fix.txt",
        "fix\n",
        "fix(other): unrelated (BUG-8888)",
    );

    super::ensure_spec_done_after_pr(&work, &work, "swap-branch", "STORY-9001", 42, true);

    let reloaded = crate::test_env::home_fixture_backend(&store_dir)
        .unwrap()
        .load()
        .unwrap();
    let spec = reloaded
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some("STORY-9001"))
        .expect("spec must still be in the store");
    assert_eq!(
        spec.status,
        RequirementStatus::InProgress,
        "a PR that credits a different spec must never flip THIS spec to Done"
    );
}

/// TASK-1457 item 5: pin the decision that a PR carrying NO commit trailer
/// at all ALSO skips the Done write on this (non-swap) path. The BUG-1527
/// gate on `ensure_spec_done_after_pr` is deliberately coarse — see the doc
/// comment on `ensure_pr_open_spec_attribution` — because this function's
/// only job is a write it must never make on unconfirmed attribution;
/// PRIN-5 forbids treating "no evidence either way" as license to write.
/// The finer three-way split (distinct wording for "unknown" vs "swapped")
/// belongs to the branch-swap seam that reports to a human, not to this
/// silent internal gate.
// trace:BUG-1527 trace:TASK-1457 | ai:claude
#[test]
fn ensure_spec_done_after_pr_skips_the_write_when_the_pr_has_no_trailer_at_all() {
    let (_tmp, work, store_dir) = fixture_repo_and_store_with_inprogress_spec("STORY-9001");
    git(&work, &["checkout", "-q", "-b", "untrailered-branch"]);
    write_commit(&work, "fix.txt", "fix\n", "chore: work, no trailer yet");

    super::ensure_spec_done_after_pr(&work, &work, "untrailered-branch", "STORY-9001", 42, true);

    let reloaded = crate::test_env::home_fixture_backend(&store_dir)
        .unwrap()
        .load()
        .unwrap();
    let spec = reloaded
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some("STORY-9001"))
        .expect("spec must still be in the store");
    assert_eq!(
        spec.status,
        RequirementStatus::InProgress,
        "a PR carrying no trailer at all must not be treated as confirming attribution — \
         the Done write must be skipped (pinned TASK-1457 decision)"
    );
}

/// Shared fixture for the `ensure_spec_done_after_pr` tests: a bare origin +
/// working repo on `main` with a `.aida-store` git-canonical store seeded
/// with one InProgress spec. Callers branch off `main` and add their own
/// commits before calling `ensure_spec_done_after_pr`.
// trace:TASK-1457 | ai:claude
fn fixture_repo_and_store_with_inprogress_spec(
    spec_id: &str,
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("origin.git");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(tmp.path(), &["init", "--bare", "-b", "main", "origin.git"]);
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "aida@example.invalid"]);
    git(&work, &["config", "user.name", "AIDA Test"]);
    git(
        &work,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    write_commit(&work, "base.txt", "base\n", "chore: base");
    git(&work, &["push", "-q", "-u", "origin", "main"]);
    git(&work, &["remote", "set-head", "origin", "main"]);

    std::fs::create_dir_all(work.join(".aida")).unwrap();
    std::fs::write(
        work.join(".aida").join("config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();

    let mut req = Requirement::new("dispatched spec".to_string(), String::new());
    req.spec_id = Some(spec_id.to_string());
    req.status = RequirementStatus::InProgress;
    let mut store = RequirementsStore::default();
    store.requirements.push(req);
    let store_dir = work.join(".aida-store");
    crate::test_env::home_fixture_backend(&store_dir)
        .unwrap()
        .save(&store)
        .unwrap();

    (tmp, work, store_dir)
}

// ── TASK-1458: the REAL drain merge() pins the forge merge to the approved head ──
// trace:TASK-1458 | ai:claude

/// A GitHub-origin repo with two commits, and a fake `gh` that reports the
/// newer one as PR-77's head and records every argv. Returns (tempdir, root,
/// fake-gh path, argv log path, head sha, older sha). BUG-1918: the reviewed
/// commits are real, so the gate can date them.
#[cfg(unix)]
fn t1458_fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    String,
    String,
) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );
    write_commit(&root, "a.txt", "a", "older");
    let older = git(&root, &["rev-parse", "HEAD"]);
    write_commit(&root, "a.txt", "b", "head");
    let head = git(&root, &["rev-parse", "HEAD"]);
    // The merge boundary refreshes the base and the default branch before
    // the merge (STORY-2903), so the origin URL resolves to a local bare
    // clone. trace:STORY-2903 | ai:claude
    let served = tmp.path().join("served.git");
    git(
        tmp.path(),
        &["clone", "-q", "--bare", "repo", served.to_str().unwrap()],
    );
    git(&served, &["branch", "task-1458", "main"]);
    // `insteadOf` rewrites the remote URL the forge is detected from, so
    // the forge is named in config, as in the ship fixtures.
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let config = root.join(".aida/config.toml");
    let existing = std::fs::read_to_string(&config).unwrap_or_default();
    std::fs::write(
        &config,
        format!("store_path = \".aida-store\"\n[orchestrator]\nretry_base_delay_ms = 0\n[forge]\nprovider = \"github\"\n{existing}"),
    )
    .unwrap();
    git(
        &root,
        &[
            "config",
            &format!("url.{}.insteadOf", served.display()),
            "https://github.com/acme/repo.git",
        ],
    );
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = tmp.path().join("gh-calls");
    let gh = fake_gh(
        &bin,
        &format!(
            r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> '{calls}'
if [[ "${{1:-}}" == "--version" ]]; then echo 'gh version test'; exit 0; fi
if [[ "${{1:-}} ${{2:-}}" == "pr view" ]]; then
  if [[ "$*" == *state,mergeable* ]]; then printf 'OPEN\tMERGEABLE\t\t%s\n' '{head}'; exit 0; fi
  if [[ "$*" == *" -q "* ]]; then echo main; exit 0; fi
  if [[ -f .fail-once ]]; then rm .fail-once; echo 'metadata merge conflict' >&2; exit 1; fi
  if [[ -f .merge-sent ]]; then
    [[ -f .aida/land/claims/PR-77.json ]] || touch .retried-admission
    echo 'metadata merge conflict' >&2; exit 1
  fi
  if [[ -f .fail-admission || ( -f .fail-live && -f .aida/land/claims/PR-77.json ) ]]; then
    echo 'fixture base unavailable' >&2; exit 1
  fi
  base=main
  if [[ -f .base ]]; then base=$(cat .base); fi
  printf '{{"state":"OPEN","title":"t (TASK-1458)","baseRefName":"%s","headRefName":"task-1458","headRefOid":"{head}","isCrossRepository":false,"isDraft":false}}\n' "$base"
  exit 0
fi
if [[ "${{1:-}} ${{2:-}}" == "pr checks" ]]; then echo '[{{"name":"Build","bucket":"pass"}}]'; exit 0; fi
if [[ "${{1:-}} ${{2:-}}" == "pr merge" && -f .lose-response ]]; then
  touch .merge-sent; echo 'Connection reset by peer' >&2; exit 1
fi
if [[ "${{1:-}} ${{2:-}}" == "pr merge" && -f .merge-conflict ]]; then
  echo 'is not mergeable: the merge commit cannot be cleanly created' >&2; exit 1
fi
if [[ "${{1:-}} ${{2:-}}" == "pr merge" ]]; then exit 0; fi
echo "unexpected gh call: $*" >&2
exit 2
"#,
            calls = calls.display(),
            head = head,
        ),
    );
    (tmp, root, gh, calls, head, older)
}

/// Run the drain merge for PR-77 with an approval at `reviewed_sha` recorded
/// by an independent reviewer seat (BUG-1918: the drain judges approval
/// authority before it merges).
#[cfg(unix)]
fn t1458_run_merge(
    root: &std::path::Path,
    gh: &std::path::Path,
    reviewed_sha: &str,
) -> Result<(), PhaseFailure> {
    let _env = t1458_approved_env(root, gh, reviewed_sha, "reviewer");
    let mut d = driver(root, "TASK-1458");
    d.pr_number = Some(77);
    d.merge()
}
#[cfg(unix)]
fn t1458_approved_env(root: &Path, gh: &Path, reviewed_sha: &str, seat: &str) -> AmbientGuard {
    let env = aida_core::exec_context::Environment::capture();
    let path = std::env::join_paths(
        std::iter::once(gh.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(env.get("PATH").unwrap_or_default())),
    )
    .unwrap();
    let path = path.to_string_lossy().into_owned();
    let gh = gh.to_string_lossy().into_owned();
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        root,
        seat,
        &[],
        &[
            ("AIDA_TEST_GH_BINARY", Some(gh.as_str())),
            ("PATH", Some(path.as_str())),
            ("AIDA_DEV_REPO", None),
        ],
    );
    let grant = crate::gate::seat_authority::current_grant(root).expect("reviewer seat");
    let verdict = crate::gate::review_verdict::record_verdict(
        root,
        "PR-77",
        Some("approved"),
        Some(reviewed_sha),
        None,
        None,
        &[],
        "test",
    )
    .unwrap();
    // M1 slice 2: the record is on the gate ledger; the re-attested record
    // is appended there as the newest. trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let mut body: serde_json::Value = serde_json::from_str(
        &crate::gate::review_verdict::current_verdict_at(&verdict)
            .expect("the recorded verdict")
            .body,
    )
    .unwrap();
    body[crate::gate::review_verdict::ATTESTATION_KEY] =
        serde_json::to_value(crate::gate::review_verdict::RecorderAttestation {
            sha: reviewed_sha.to_string(),
            seat: Some(grant.seat.clone()),
            grant_id: Some(grant.id.clone()),
            identity: vec!["session:independent-reviewer".into()],
            // BUG-1934: the presenter tokens `review record` stamps; ship
            // refuses an attestation without them. trace:BUG-1934 | ai:claude
            grant_binding: grant.binding.clone(),
            ..Default::default()
        })
        .unwrap();
    crate::gate::ledger::record_verdict_at(&verdict, body.as_object().unwrap(), None).unwrap();
    _env
}

#[cfg(unix)]
fn t1458_merge_argv(calls: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(calls)
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("pr merge"))
        .map(str::to_string)
}

#[cfg(unix)]
#[test]
fn task_1458_drain_merge_passes_the_approved_head_as_match_head_commit() {
    // trace:BUG-1994 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, gh, calls, head, _) = t1458_fixture();
    t1458_run_merge(&root, &gh, &head[..12]).expect("an approval at the head merges");
    let argv = t1458_merge_argv(&calls).expect("gh pr merge was called");
    assert!(
        argv.contains(&format!("--match-head-commit {head}")),
        "the merge must be pinned to the full approved head: {argv}"
    );
}

#[cfg(unix)]
#[test]
fn task_1458_drain_merge_with_a_stale_approval_never_calls_gh_merge() {
    // trace:BUG-1994 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, gh, calls, _, older) = t1458_fixture();
    let failure = t1458_run_merge(&root, &gh, &older).expect_err("a stale approval shelves");
    assert_eq!(failure.kind, FailureKind::StaleApproval);
    assert_eq!(t1458_merge_argv(&calls), None, "no merge attempted");
}

/// STORY-1690: the drain's merge phase refuses a head behind its base, as
/// `aida pr ship` does, and never reaches `gh pr merge`.
// trace:STORY-1690 | ai:claude
#[cfg(unix)]
#[test]
fn story_1690_drain_merge_refuses_a_head_behind_its_base() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    behind_base_drain(crate::forge::ForgeKind::GitHub, "main");
}

// trace:BUG-3046 | ai:codex
#[cfg(unix)]
#[test]
fn bug_3046_gitlab_drain_refuses_without_train_advice() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    behind_base_drain(crate::forge::ForgeKind::GitLab, "main");
}

// trace:BUG-3050 | ai:codex
#[cfg(unix)]
#[test]
fn bug_3050_drain_hints_use_the_admitted_base() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    behind_base_drain(crate::forge::ForgeKind::GitHub, "integration/x");
    behind_base_drain(crate::forge::ForgeKind::GitLab, "integration/x");
}

#[cfg(unix)]
#[test]
fn bug_3050_reviewer_hint_uses_the_preflight_base() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (tmp, root, gh, _, head, _) = t1458_fixture();
    std::fs::write(root.join(".base"), "integration/x").unwrap();
    git(
        &tmp.path().join("served.git"),
        &["branch", "integration/x", "main"],
    );
    git(
        &tmp.path().join("served.git"),
        &["update-ref", "refs/pull/77/head", &head],
    );
    let mut store = RequirementsStore::default();
    let mut req = Requirement::new("Review fixture".into(), String::new());
    req.spec_id = Some("TASK-1458".into());
    store.requirements.push(req);
    crate::test_env::home_fixture_backend(&root.join(".aida-store"))
        .unwrap()
        .save(&store)
        .unwrap();
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_TEST_GH_BINARY", gh.to_str().unwrap()),
        ("AIDA_EXIT_POLL_MS", "1"),
    ]);
    let mut d = driver(&root, "TASK-1458");
    d.pr_number = Some(77);
    d.branch = Some("task-1458".into());
    d.ci_terminal_sha = Some(head);
    d.aida_exe = tmp.path().join("aida");
    crate::test_exec::write_executable(&d.aida_exe, "#!/bin/sh\nexit 0\n");
    let failure = d
        .run_reviewer()
        .expect_err("the fixture records no verdict");
    assert_eq!(failure.kind, FailureKind::NoVerdict, "{failure:?}");
    let hint = crate::auto_complete::recovery_hint(
        Phase::Reviewer,
        FailureKind::ReviewerWrote,
        &d.hint_context(),
    );
    assert!(
        hint.contains("git log origin/integration/x..origin/task-1458"),
        "{hint}"
    );
}

#[cfg(unix)]
fn behind_base_drain(forge: crate::forge::ForgeKind, base: &str) {
    let (tmp, root, gh, calls, head, _) = t1458_fixture();
    std::fs::write(root.join(".base"), base).unwrap();
    if forge == crate::forge::ForgeKind::GitLab {
        let config = root.join(".aida/config.toml");
        let old = std::fs::read_to_string(&config).unwrap();
        std::fs::write(config, old.replace("github", forge.config_token())).unwrap();
        crate::test_exec::write_executable(
            &gh.with_file_name("glab"),
            format!(
                r#"#!/bin/sh
case "$*" in
  --version) echo glab ;;
  *merge_requests/77*)
    printf 'HTTP/2.0 200 OK\n\n'
    echo '{{"iid":77,"state":"opened","title":"fixture","source_branch":"task-1458","target_branch":"{base}","sha":"{head}"}}' ;;
  *) exit 1 ;;
esac
"#
            ),
        );
    }
    // origin: a local bare repo where the base has moved past the PR head.
    git(&root, &["branch", "task-1458", &head]);
    write_commit(&root, "guard.txt", "a whole-repo guard", "base moves on");
    if base != "main" {
        git(&root, &["branch", base]);
    }
    let origin = tmp.path().join("origin.git");
    git(
        &root,
        &["clone", "--quiet", "--bare", ".", &origin.to_string_lossy()],
    );
    git(
        &root,
        &["remote", "set-url", "origin", &origin.to_string_lossy()],
    );
    let env = aida_core::exec_context::Environment::capture();
    let path = std::env::join_paths(
        std::iter::once(gh.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(env.get("PATH").unwrap_or_default())),
    )
    .unwrap();
    let path = path.to_string_lossy().into_owned();
    let gh_bin = gh.to_string_lossy().into_owned();
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &root,
        "reviewer",
        &[],
        &[
            ("AIDA_TEST_GH_BINARY", Some(gh_bin.as_str())),
            ("PATH", Some(path.as_str())),
        ],
    );
    let mut d = driver(&root, "TASK-1458");
    d.pr_number = Some(77);
    d.branch = Some("task-1458".into());
    assert_eq!(d.lifecycle_forge, forge);
    let failure = d.merge().expect_err("a behind head must not merge");
    assert_eq!(failure.kind, FailureKind::BehindBase, "{}", failure.reason);
    assert!(
        failure.reason.contains(&format!("behind {base}")),
        "{}",
        failure.reason
    );
    let hint = crate::auto_complete::recovery_hint(Phase::Merge, failure.kind, &d.hint_context());
    if forge == crate::forge::ForgeKind::GitHub {
        assert_eq!(
            hint,
            format!(
                "PR-77 is approved and green, but its head is behind {base}, so the drain will \
                     not merge it. Land it through the merge train, which tests it on the current \
                     {base} first: `aida pr train 77`."
            )
        );
        assert!(
            failure.reason.contains("aida pr train 77"),
            "{}",
            failure.reason
        );
    } else {
        assert_eq!(hint, format!("PR-77 is behind {base}. Merge {base} into the branch, wait for green, and ship again."));
        assert!(!failure.reason.contains("pr train"), "{}", failure.reason);
        assert!(failure.reason.contains(&format!(
            "Merge {base} into the branch, wait for green, and ship again."
        )));
    }
    assert_eq!(t1458_merge_argv(&calls), None, "no merge attempted");
}

/// BUG-2180: a contained reviewer's request-changes shelve cannot commit
/// (the sandbox denies the store's git directory), so it was left for the
/// host — and the launcher that waited on the reviewer never committed it,
/// leaving the spec YAML dirty until the mandate's fail-closed store snapshot
/// refused every ship. The launcher now commits the child's store writes.
/// Unix-only: containment is emulated by making the store's git directory
/// read-only for the reviewer's write.
// trace:BUG-2180 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2180_reviewer_request_changes_leaves_store_worktree_clean() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "aida@example.invalid"]);
    git(&work, &["config", "user.name", "AIDA Test"]);
    write_commit(&work, "base.txt", "base\n", "chore: base");
    std::fs::create_dir_all(work.join(".aida")).unwrap();
    std::fs::write(
        work.join(".aida").join("config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let store_root = work.join(".aida-store");
    std::fs::create_dir_all(&store_root).unwrap();
    git(&store_root, &["init", "-q", "-b", "aida-store"]);
    git(
        &store_root,
        &["config", "user.email", "aida@example.invalid"],
    );
    git(&store_root, &["config", "user.name", "AIDA Test"]);
    // The production store ignores its per-clone `.aida/` state.
    write_commit(&store_root, ".gitignore", ".aida/\n", "fixture");
    let mut req = Requirement::new("reviewed".to_string(), String::new());
    req.spec_id = Some("TASK-9".to_string());
    req.status = RequirementStatus::InProgress;
    let mut store = RequirementsStore::default();
    store.requirements.push(req);
    crate::test_env::home_fixture_backend(&store_root)
        .unwrap()
        .save(&store)
        .unwrap();
    let porcelain = || {
        git(
            &store_root,
            &["status", "--porcelain", "--untracked-files=all"],
        )
    };
    assert_eq!(porcelain(), "", "fixture store starts clean");
    let head_before = git(&store_root, &["rev-parse", "HEAD"]);

    let baseline = crate::child_store_commit::StoreBaseline::capture(&store_root);
    // The contained reviewer: store files writable, git history not.
    let git_dirs = [store_root.join(".git"), store_root.join(".git/objects")];
    let host_modes: Vec<_> = git_dirs
        .iter()
        .map(|dir| std::fs::metadata(dir).unwrap().permissions())
        .collect();
    for dir in &git_dirs {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let mut d = driver(&work, "TASK-9");
    let failure = PhaseFailure::of(
        FailureKind::VerdictRequestChanges,
        "reviewer requested changes",
    );
    let shelved = d.shelve_on_failure("TASK-9", Phase::Reviewer, &failure, "fix the findings");
    for (dir, mode) in git_dirs.iter().zip(host_modes) {
        std::fs::set_permissions(dir, mode).unwrap();
    }
    shelved.unwrap().expect("an InProgress spec shelves");
    assert_eq!(
        git(&store_root, &["rev-parse", "HEAD"]),
        head_before,
        "the contained shelve cannot commit"
    );
    assert!(
        porcelain().contains("TASK-9.yaml"),
        "the shelve is written and left for the host: {}",
        porcelain()
    );
    assert!(crate::gate::mandate_traces::store_snapshot(&store_root).is_err());

    // The host launcher, after the reviewer exits.
    let committed =
        crate::child_store_commit::commit_child_store_writes(&work, &baseline, "reviewer");
    assert!(
        committed.iter().any(|p| p.ends_with("TASK-9.yaml")),
        "the shelved spec is committed: {committed:?}"
    );
    assert_eq!(
        porcelain(),
        "",
        "reviewer request-changes left the store dirty"
    );
    assert!(crate::gate::mandate_traces::store_snapshot(&store_root).is_ok());
    let reloaded = crate::test_env::home_fixture_backend(&store_root)
        .unwrap()
        .load()
        .unwrap();
    let spec = reloaded
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some("TASK-9"))
        .unwrap();
    assert_eq!(spec.status, RequirementStatus::NeedsAttention);
    assert_eq!(spec.failure_reason.as_ref().unwrap().phase, "reviewer");
}

/// A project whose distributed store has a committed lease file, for the
/// BUG-2185 launcher wiring tests. `extra_config` is appended to
/// `.aida/config.toml`. Returns `(work, store_root)`.
// trace:BUG-2185 | ai:claude
fn bug_2185_project_with_store(
    tmp: &std::path::Path,
    extra_config: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let work = tmp.join("work");
    std::fs::create_dir_all(work.join(".aida")).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "aida@example.invalid"]);
    git(&work, &["config", "user.name", "AIDA Test"]);
    write_commit(&work, "base.txt", "base\n", "chore: base");
    std::fs::write(
        work.join(".aida/config.toml"),
        format!("store_path = \".aida-store\"\n{extra_config}"),
    )
    .unwrap();
    let store_root = work.join(".aida-store");
    std::fs::create_dir_all(store_root.join("coordination/leases")).unwrap();
    git(&store_root, &["init", "-q", "-b", "aida-store"]);
    git(
        &store_root,
        &["config", "user.email", "aida@example.invalid"],
    );
    git(&store_root, &["config", "user.name", "AIDA Test"]);
    write_commit(&store_root, ".gitignore", ".aida/\n", "fixture");
    write_commit(
        &store_root,
        "coordination/leases/held.toml",
        "id = \"held\"\n",
        "fixture",
    );
    (work, store_root)
}

/// The store writes a BUG-2185 child makes: a lease release (a deletion,
/// which has no modification time) and a new object.
// trace:BUG-2185 | ai:claude
// trace:BUG-2490 | ai:codex — committed fixtures use valid requirement YAML.
fn bug_2185_child_store_writes(store_root: &std::path::Path) -> String {
    format!(
        "rm '{s}/coordination/leases/held.toml'\nmkdir -p '{s}/objects'\nprintf '%s' '{object}' > '{s}/objects/new.yaml'\n",
        s = store_root.display(),
        object = serde_yaml::to_string(&aida_core::Requirement::new("child".into(), String::new())).unwrap().replace("'", "'\"'\"'")
    )
}

/// Both child writes are committed together, and nothing of theirs is left
/// dirty. (Host dirt from before the launch, such as the seat registry the
/// standalone launcher writes, is not the child's and stays.)
fn bug_2185_assert_store_committed(store_root: &std::path::Path) {
    bug_2185_assert_store_committed_by(store_root, "reviewer");
}

/// [`bug_2185_assert_store_committed`] for the launcher of `child`'s phase.
// trace:TASK-1955 | ai:claude (TASK-1929)
fn bug_2185_assert_store_committed_by(store_root: &std::path::Path, child: &str) {
    let status = git(
        store_root,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    assert!(
        !status.contains("coordination/leases/held.toml") && !status.contains("objects/new.yaml"),
        "the launcher left the child's store writes uncommitted:\n{status}"
    );
    let head = git(
        store_root,
        &["show", "--name-status", "--format=%s", "HEAD"],
    );
    assert!(
        head.starts_with(&format!("{child}: commit 2 store changes"))
            && head.contains("D\tcoordination/leases/held.toml")
            && head.contains("A\tobjects/new.yaml"),
        "the deletion and the new object are one launcher commit:\n{head}"
    );
}

/// The phase driver's real reviewer entry point commits the child's store
/// writes, a deletion included, on the error exit a missing verdict takes.
/// Fails if `run_reviewer` stops arming the commit.
// trace:BUG-2185 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2185_phase_driver_reviewer_commits_child_store_writes_on_its_error_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let (work, store_root) = bug_2185_project_with_store(tmp.path(), "");
    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        format!(
            "#!/bin/sh\n{}exit 0\n",
            bug_2185_child_store_writes(&store_root)
        ),
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_EXIT_POLL_MS", "1"),
        ("AIDA_GH_VERIFY_RETRIES", "0"),
    ]);
    let mut d = driver(&work, "TASK-9");
    assert_eq!(d.lifecycle_forge, crate::forge::ForgeKind::None);
    d.aida_exe = fake_aida;
    d.pr_number = Some(7);

    let failure = d
        .run_reviewer()
        .expect_err("the fake reviewer records no verdict");
    assert_eq!(failure.kind, FailureKind::NoVerdict, "{failure:?}");
    bug_2185_assert_store_committed(&store_root);
}

/// A phase whose child leaves a process behind: the sweep of its group writes
/// into the main checkout's log, opened by the driver itself.
// trace:BUG-3054 | ai:claude
#[cfg(target_os = "linux")]
fn bug_3054_sweep_leaves_a_line(phase: impl FnOnce(&mut RealPhaseDriver)) {
    let tmp = tempfile::tempdir().unwrap();
    let (work, _store) = bug_2185_project_with_store(tmp.path(), "");
    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        "#!/bin/sh\nsleep 60 >/dev/null 2>&1 &\nexit 1\n",
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_EXIT_POLL_MS", "1"),
        ("AIDA_GH_VERIFY_RETRIES", "0"),
    ]);
    let mut d = driver(&work, "TASK-9");
    d.aida_exe = fake_aida;
    d.no_human = Some(crate::auto_complete::NoHumanMode::Both);
    d.drain_tuning.no_progress = std::time::Duration::ZERO;
    d.drain_tuning.ceiling = std::time::Duration::ZERO;
    d.pr_number = Some(7);
    phase(&mut d);
    let log = std::fs::read_to_string(work.join(".aida/signals.log")).unwrap();
    let sweep = |l: &str| l.contains(" 15 -") && l.contains(" exit-group ");
    assert!(log.lines().any(sweep), "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3054_implementer_sweep_is_logged() {
    if !crate::test_env::run_path_isolated_test() {
        bug_3054_sweep_leaves_a_line(|d| drop(d.run_implementer().unwrap_err()));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3054_reviewer_sweep_is_logged() {
    if !crate::test_env::run_path_isolated_test() {
        bug_3054_sweep_leaves_a_line(|d| drop(d.run_reviewer().unwrap_err()));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3054_agent_gate_sweep_is_logged() {
    if !crate::test_env::run_path_isolated_test() {
        let gate = crate::AgentGateConfig {
            name: "docs".into(),
            role: "reviewer".into(),
            applies_to: String::new(),
            on_fail: crate::AgentGateOnFail::Shelve,
        };
        bug_3054_sweep_leaves_a_line(|d| drop(d.run_one_agent_gate(7, &gate).unwrap_err()));
    }
}

/// From a linked worktree, with a git whose `worktree list` hangs: the gate
/// still starts at once, and the main checkout has the log. The watchdog is
/// asked only while the child runs, so nothing may wait before its start.
// trace:BUG-3054 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_3054_hanging_git_holds_up_no_launch() {
    if !crate::test_env::run_path_isolated_test() {
        bug_3054_gate_starts_at_once(false);
    }
}

/// With a pipe as the worktree's `.git` it starts too, and writes no log.
// trace:BUG-3054 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_3054_git_pipe_holds_up_no_launch() {
    if !crate::test_env::run_path_isolated_test() {
        bug_3054_gate_starts_at_once(true);
    }
}

#[cfg(target_os = "linux")]
fn bug_3054_gate_starts_at_once(pipe: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let (work, _store) = bug_2185_project_with_store(tmp.path(), "");
    let linked = tmp.path().join("linked");
    let path = linked.to_str().unwrap();
    git(&work, &["worktree", "add", "-q", "-b", "linked", path]);
    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        "#!/bin/sh\nsleep 60 >/dev/null 2>&1 &\nexit 1\n",
    );
    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    crate::test_exec::write_executable(
        &bin.join("git"),
        "#!/bin/sh\ncase \"$*\" in *'worktree list'*) exec sleep 40;; esac\nPATH=\"${PATH#*:}\" exec git \"$@\"\n",
    );
    let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
    let mut d = driver(&linked, "TASK-9");
    d.aida_exe = fake_aida;
    d.no_human = Some(crate::auto_complete::NoHumanMode::Both);
    d.drain_tuning.no_progress = std::time::Duration::ZERO;
    d.drain_tuning.ceiling = std::time::Duration::ZERO;
    let gate = crate::AgentGateConfig {
        name: "docs".into(),
        role: "reviewer".into(),
        applies_to: String::new(),
        on_fail: crate::AgentGateOnFail::Shelve,
    };
    if pipe {
        let entry = linked.join(".git");
        std::fs::remove_file(&entry).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&entry).status();
        assert!(made.unwrap().success());
        // Lets a waiting reader go, so that a failure ends this test.
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(35));
            std::fs::write(entry, "")
        });
    }
    let start = std::time::Instant::now();
    let failure = d.run_one_agent_gate(7, &gate).unwrap_err();
    assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    assert!(format!("{failure:?}").contains("exited 1"), "{failure:?}");
    assert!(!linked.join(".aida/signals.log").exists());
    if pipe {
        assert!(!work.join(".aida/signals.log").exists());
        return;
    }
    let log = std::fs::read_to_string(work.join(".aida/signals.log")).unwrap();
    assert!(log.contains(" exit-group "), "{log}");
}

/// `aida queue work --role reviewer`'s real launcher, `run_standalone_reviewer`,
/// commits the child's store writes on its error exit (no verdict recorded).
/// Fails if the launcher stops arming the commit.
// trace:BUG-2185 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2185_standalone_reviewer_commits_child_store_writes_on_its_error_exit() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    let (work, store_root) =
        bug_2185_project_with_store(tmp.path(), "[agents]\nenabled = [\"codex\"]\n");
    let mock = tmp.path().join("mock-agent.sh");
    crate::test_exec::write_executable(
        &mock,
        crate::test_exec::codex_probe_script(format!(
            "#!/bin/sh\n{}exit 0\n",
            bug_2185_child_store_writes(&store_root)
        )),
    );
    let mut env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HEADLESS_VENDOR", None),
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("HOME", Some(home.to_str().unwrap())),
        ("AIDA_AGENT_CMD", Some(mock.to_str().unwrap())),
        (crate::gate::seat_authority::GRANT_ENV, None),
    ]);
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &work,
        &crate::current_user_id(None),
        "advisor",
        &["reviewer"],
    );
    env.set_key(crate::gate::seat_authority::GRANT_ENV, &grant_id);
    crate::session::set_headless_vendor_override(None);
    let launch_vendor = crate::session::resolve_enabled_headless_vendor(&work).unwrap();
    let worktree = tmp.path().join("reviewer-worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    std::env::set_current_dir(&work).unwrap();

    let result = crate::queue_cmd::run_standalone_reviewer(
        &work,
        59,
        crate::session_misc::QueueWorkLaunch::Fresh(
            "019e0000-0000-7000-8000-0000000021850".to_string(),
        ),
        "/aida-review --pr 59",
        None,
        "STORY-59",
        "review/story-59",
        "reviewer",
        &worktree,
        false,
        true,
        &tmp.path().join("verdict.json"),
        false,
        launch_vendor,
        crate::seat_clone::launcher_main().as_deref(),
        None,
        &mut None,
    );
    let e = result.expect_err("the mock records no verdict");
    assert!(
        e.downcast_ref::<crate::queue_cmd::NoReviewVerdict>()
            .is_some(),
        "the launch must fail only for the missing verdict: {e:#}"
    );
    bug_2185_assert_store_committed(&store_root);
    crate::session::set_headless_vendor_override(None);
}

/// TASK-1929: the phase driver's real implementer entry point commits the
/// implementer child's store writes (a deletion included) as the launcher's
/// own `implementer:` commit. The BUG-2140 sweep only runs for a contained
/// drive, so this fails if `run_implementer` stops arming the commit.
// trace:TASK-1955 | ai:claude (TASK-1929)
#[cfg(unix)]
#[test]
fn bug_2185_phase_driver_implementer_commits_child_store_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let (work, store_root) = bug_2185_project_with_store(tmp.path(), "");
    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        format!(
            "#!/bin/sh\n{}exit 1\n",
            bug_2185_child_store_writes(&store_root)
        ),
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_EXIT_POLL_MS", "1")]);
    let mut d = driver(&work, "TASK-9");
    d.aida_exe = fake_aida;
    d.drain_tuning.no_progress = std::time::Duration::ZERO;
    d.drain_tuning.ceiling = std::time::Duration::ZERO;

    // The fake child exits 1 without a lease: the launch-refused exit is the
    // path that must still commit the child's store writes.
    // trace:TASK-1955 | ai:claude (TASK-2074)
    let failure = d
        .run_implementer()
        .expect_err("the fake implementer starts no session");
    assert_eq!(failure.kind, FailureKind::LaunchRefused, "{failure:?}");
    bug_2185_assert_store_committed_by(&store_root, "implementer");
}

/// A refused best-effort store commit must preserve the implementer watchdog
/// classification so the orchestrator can shelve the stopped phase.
// trace:TASK-1954 trace:TASK-1625 | ai:codex
#[cfg(unix)]
#[test]
fn task_1625_implementer_watchdog_survives_store_commit_refusal() {
    let tmp = tempfile::tempdir().unwrap();
    let (work, store_root) =
        bug_2185_project_with_store(tmp.path(), "[forge]\nprovider = \"github\"\n");
    // Confirm the unpublished branch is absent, rather than exercising the
    // driver's eventually-consistent PR lookup retry path.
    git(tmp.path(), &["init", "--bare", "-q", "origin.git"]);
    git(
        &work,
        &[
            "remote",
            "add",
            "origin",
            tmp.path().join("origin.git").to_str().unwrap(),
        ],
    );
    git(&work, &["checkout", "-q", "-b", "task-1625"]);
    // The hardened host commit refuses an embedded repository, even if the
    // store otherwise has nothing pending. Prove the refusal below first.
    let plant = store_root.join("objects/evil/.git");
    std::fs::create_dir_all(&plant).unwrap();
    std::fs::write(plant.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let fake_aida = tmp.path().join("aida");
    crate::test_exec::write_executable(
        &fake_aida,
        r#"#!/usr/bin/env bash
set -eu
sid=""; prev=""
for arg in "$@"; do
  if [ "$prev" = "--session-id" ]; then sid="$arg"; fi
  prev="$arg"
done
mkdir -p .aida/sessions
cat > ".aida/sessions/${sid}.toml" <<EOF
id = "$sid"
scope = "TASK-1625"
slug = "task-1625"
owner = "test"
worktree_path = "$PWD"
branch = "task-1625"
started_at = "2026-09-03T00:00:00Z"
hostname = "test"
EOF
cat > ".aida/sessions/${sid}.manifest.toml" <<EOF
session_id = "$sid"
planned_at = "2026-09-03T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
EOF
exec sleep 120
"#,
    );
    // `gh -q` projects an empty PR list to empty output, not raw JSON.
    let gh = fake_gh(tmp.path(), "#!/bin/sh\nexit 0\n");
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", gh.to_str().unwrap())]);
    let mut d = driver(&work, "TASK-1625");
    d.aida_exe = fake_aida;
    d.retry_implementer_worktree = Some(work.clone());
    d.retry_implementer_branch = Some("task-1625".to_string());
    d.contained = true;
    d.no_human = Some(crate::auto_complete::NoHumanMode::Both);
    d.drain_tuning.no_progress = std::time::Duration::ZERO;
    d.drain_tuning.ceiling = std::time::Duration::from_secs(1);
    d.exit_cfg.poll = std::time::Duration::from_millis(10);
    d.exit_cfg.grace = std::time::Duration::from_millis(10);

    let refused = d
        .commit_contained_child_store_changes("implementer phase")
        .unwrap_err();
    assert_eq!(refused.kind, FailureKind::Internal);
    assert!(
        refused.reason.contains("embedded git repository"),
        "{refused:?}"
    );
    let failure = d.run_implementer().unwrap_err();
    assert_eq!(failure.kind, FailureKind::Watchdog, "{failure:?}");
    assert!(
        failure.reason.contains("implementer phase watchdog"),
        "{failure:?}"
    );
}

// trace:STORY-2326 | ai:codex
#[test]
fn story_2326_auto_punt_uses_phase_driver_control_fixture() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = crate::test_env::AmbientGuard::hermetic(root, None);
    let mut driver = driver(root, "STORY-2326");
    driver.no_human = Some(crate::auto_complete::NoHumanMode::Both);
    let fake = root.join("aida-fixture");
    crate::test_exec::write_executable(&fake, "#!/bin/sh\nprintf '%s\n' \"$@\" > punt-args\n");
    driver.aida_exe = fake;
    let logs = root.join(".aida/headless-logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("implementer-session.jsonl"), r#"{"type":"result","subtype":"success","is_error":false,"result":"Which path do you want me to take? My recommendation is B."}"#).unwrap();
    assert!(driver.auto_punt_text_question(root, "session").is_some());
    let args = std::fs::read_to_string(root.join("punt-args")).unwrap();
    assert!(
        args.starts_with("punt\nSTORY-2326\n--category\ndesign-fork\n"),
        "{args}"
    );
    driver.aida_exe = root.join("missing-control");
    assert!(driver.auto_punt_text_question(root, "session").is_none());
}

/// STORY-2903 round 2 (finding 1): a review-gated drain on a hosted forge
/// skips the CI wait yet still binds the review to the PR's exact head, so
/// the real driver passes from its CI phase into the review entry checks
/// (which refused this state before), marked as a CI skip.
// trace:STORY-2903 | ai:claude
#[cfg(unix)]
#[test]
fn a_review_gated_drain_skips_ci_and_still_enters_review_at_the_exact_head() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, gh, _calls, head, _) = t1458_fixture();
    // The default branch's policy: review-gated.
    let config = root.join(".aida/config.toml");
    let existing = std::fs::read_to_string(&config).unwrap_or_default();
    std::fs::write(
        &config,
        format!("{existing}[landing]\nmode = \"review-gated\"\n"),
    )
    .unwrap();
    git(&root, &["add", ".aida/config.toml"]);
    git(&root, &["commit", "-q", "-m", "review-gated"]);
    let inherited = aida_core::exec_context::Environment::capture()
        .get("PATH")
        .map(|p| p.to_os_string())
        .unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(gh.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &root,
        "implementer",
        &[],
        &[
            ("AIDA_TEST_GH_BINARY", Some(gh.to_str().unwrap())),
            ("PATH", Some(path.to_str().unwrap())),
        ],
    );
    let mut d = driver(&root, "TASK-1458");
    d.phase_done_pr = Some(77);
    d.phase_done_head = Some(head.clone());
    d.branch = Some("task-1458".into());
    d.finish_ci()
        .expect("the CI phase passes without waiting for CI");
    assert_eq!(
        d.ci_skipped,
        Some(crate::phase_driver_trait::CI_SKIPPED_REVIEW_GATED)
    );
    assert_eq!(d.ci_terminal_sha.as_deref(), Some(head.as_str()));
    assert!(
        d.landing_entry
            .as_ref()
            .is_some_and(|e| !e.policy.waits_for_ci()),
        "the merge will run under the snapshot that skipped CI"
    );
    d.verify_ci_for_review()
        .expect("the review entry check passes at the bound head");
}

// trace:TASK-4264 | ai:codex
#[test]
fn task_4264_drain_checks_tool_then_reads_admitted_base() {
    use crate::auto_complete::{orchestrate_with_resume, AutoCompleteVariant, EscalateMode};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, gh, calls, head, _) = t1458_fixture();
    let mut d = driver(&root, "TASK-1458");
    d.pr_number = Some(77);
    d.branch = Some("task-1458".into());
    d.phase_done_head = Some(head.clone());
    {
        let _env = crate::test_env::EnvVarsGuard::apply(&[("PATH", Some(""))]);
        let result = orchestrate_with_resume(
            &mut d,
            "TASK-1458",
            AutoCompleteVariant::Full,
            true,
            EscalateMode::Blocks,
            Default::default(),
            true,
            Phase::Merge,
        );
        assert_eq!(result.failure.unwrap().kind, FailureKind::MissingTool);
        assert!(result.shelved_reason.is_none());
    }
    for fault in [".fail-admission", ".fail-live"] {
        std::fs::write(root.join(fault), "").unwrap();
        let failure = t1458_run_merge(&root, &gh, &head).unwrap_err();
        assert_eq!(failure.kind, FailureKind::Failed, "{fault}");
        assert!(
            failure
                .reason
                .contains("No merge request was sent. Try again."),
            "{fault}: {failure:?}"
        );
        assert_eq!(t1458_merge_argv(&calls), None, "{fault}");
        std::fs::remove_file(root.join(fault)).unwrap();
    }
}

// trace:TASK-4264 | ai:codex
#[test]
fn task_4264_drain_phase_retries_and_rebases_only_transport_conflicts() {
    use crate::auto_complete::{orchestrate_with_resume, AutoCompleteVariant, EscalateMode};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (fault, requests, rebases) in [
        (".fail-once", 1, 0),
        (".lose-response", 1, 0),
        (".merge-conflict", 2, 1),
    ] {
        let (_tmp, root, gh, calls, head, _) = t1458_fixture();
        let mut req = Requirement::new("drain member".into(), String::new());
        req.spec_id = Some("TASK-1458".into());
        req.execution_mode = Some(aida_core::ExecutionMode::Drain);
        crate::test_env::home_fixture_backend(&root.join(".aida-store"))
            .unwrap()
            .add_requirement(req)
            .unwrap();
        let _env = t1458_approved_env(&root, &gh, &head, "reviewer");
        let mut d = driver(&root, "TASK-1458");
        d.pr_number = Some(77);
        d.branch = Some("task-1458".into());
        d.phase_done_head = Some(head);
        d.drain_tuning.retry_transient = 1;
        d.drain_tuning.ci_auto_fix = 1;
        d.aida_exe = root.join("aida-fixture");
        crate::test_exec::write_executable(
            &d.aida_exe,
            "#!/bin/sh\n[ \"$1 $2\" = 'pr rebase' ] || { echo '[]'; exit 0; }\necho \"$*\" >> rebase-calls\nrm -f .merge-conflict\n",
        );
        std::fs::write(root.join(fault), "").unwrap();
        let result = orchestrate_with_resume(
            &mut d,
            "TASK-1458",
            AutoCompleteVariant::ThroughMerge,
            true,
            EscalateMode::Blocks,
            Default::default(),
            true,
            Phase::Merge,
        );
        assert_eq!(d.auto_rebase_events.len(), rebases, "{fault}: {result:?}");
        let log = std::fs::read_to_string(root.join("rebase-calls")).unwrap_or_default();
        assert_eq!(log.lines().count(), rebases, "{fault}: {log}");
        let log = std::fs::read_to_string(calls).unwrap();
        assert_eq!(log.matches("pr merge ").count(), requests, "{fault}: {log}");
        if fault == ".lose-response" {
            assert!(root.join(".retried-admission").exists(), "{log}");
            let reason = result.failure.unwrap().reason;
            let advice = "may have gone out. Check whether the change landed";
            assert!(reason.contains(advice), "{reason}");
            assert!(!reason.contains("No merge request was sent"), "{reason}");
        } else {
            assert_eq!(result.exit_code, 0, "{fault}: {result:?}");
        }
    }
}

// trace:TASK-4264 | ai:codex
#[test]
fn task_4264_burndown_skips_only_before_a_request() {
    use crate::burndown::{render_integration_report, ResidualPr, ResidualWork};
    use crate::burndown_run::integrate_wave_prs;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for fault in [".fail-admission", ".fail-live", ".lose-response"] {
        let (_tmp, root, gh, calls, old_head, _) = t1458_fixture();
        let config = ".aida/config.toml";
        let body = std::fs::read_to_string(root.join(config)).unwrap();
        let policy = format!("{body}[landing]\nmode = \"review-gated\"\n");
        write_commit(&root, config, &policy, "wave policy");
        let branch_ref = "HEAD:refs/heads/task-1458";
        git(&root, &["push", "origin", "main", branch_ref]);
        let head = git(&root, &["rev-parse", "HEAD"]);
        let script = std::fs::read_to_string(&gh).unwrap();
        std::fs::write(&gh, script.replace(&old_head, &head)).unwrap();
        let store = root.join(".aida-store");
        let mut req = Requirement::new("wave member".into(), String::new());
        req.spec_id = Some("TASK-1458".into());
        req.status = RequirementStatus::Done;
        req.execution_mode = Some(aida_core::ExecutionMode::Drain);
        crate::test_env::home_fixture_backend(&store)
            .unwrap()
            .add_requirement(req)
            .unwrap();
        std::fs::write(root.join(".aida/review-authorship.jsonl"), "").unwrap();
        let _env = t1458_approved_env(&root, &gh, &head, "advisor");
        let _pull = crate::test_aida_exe::set("/bin/true".into());
        let wave = ResidualWork {
            unmerged_prs: vec![ResidualPr {
                number: 77,
                spec: "TASK-1458".into(),
                branch: "task-1458".into(),
                title: "t".into(),
            }],
            unstarted: vec![],
        };
        std::fs::write(root.join(fault), "").unwrap();
        let before = git(&store, &["rev-parse", "HEAD"]);
        let report = render_integration_report(&integrate_wave_prs(&root, &wave));
        if fault == ".lose-response" {
            assert!(t1458_merge_argv(&calls).is_some());
            assert!(report.contains("1 parked, 0 skipped"), "{report}");
            assert_ne!(git(&store, &["rev-parse", "HEAD"]), before);
        } else {
            assert!(
                report.contains("0 parked, 1 skipped") && report.contains("will be tried again"),
                "{fault}: {report}"
            );
            assert_eq!(git(&store, &["rev-parse", "HEAD"]), before);
            assert_eq!(t1458_merge_argv(&calls), None);
            std::fs::remove_file(root.join(fault)).unwrap();
            assert!(integrate_wave_prs(&root, &wave)[0].succeeded);
            assert!(t1458_merge_argv(&calls).is_some());
        }
    }
}

// trace:TASK-4264 | ai:codex
#[test]
fn task_4264_release_stops_when_base_is_unavailable() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::upgrade_release::handle_release;
    let cwd = std::env::current_dir().unwrap();
    for (fault, value) in [
        (".fail-admission", ""),
        (".fail-live", ""),
        (".lose-response", ""),
        (".base", ""),
        (".base", "  "),
    ] {
        let (_tmp, root, gh, calls, head, _) = t1458_fixture();
        std::fs::write(root.join(fault), value).unwrap();
        let _env = t1458_approved_env(&root, &gh, &head, "reviewer");
        std::env::set_current_dir(&root).unwrap();
        let result = handle_release(false, false, false, false, Some(77), false);
        std::env::set_current_dir(&cwd).unwrap();
        let error = result.unwrap_err().to_string();
        assert!(error.starts_with("Could not read the base"), "{error}");
        assert!(!error.contains("manually"), "{error}");
        if fault == ".base" {
            assert!(error.contains("base was empty"), "{value:?}: {error}");
        }
        let sent = fault == ".lose-response";
        assert_eq!(error.contains("may have landed"), sent, "{fault}: {error}");
        assert_eq!(error.contains("Try again."), !sent, "{fault}: {error}");
        assert_eq!(t1458_merge_argv(&calls).is_some(), sent);
        let calls = std::fs::read_to_string(calls).unwrap();
        assert_eq!(
            calls.contains("pr checks"),
            matches!(fault, ".fail-live" | ".lose-response")
        );
    }
}
