// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use super::*;

/// TASK-740: exhaustive parity — `auto_bump_eligible_status` (now delegating
/// to `lifecycle::git_merge_completes`) matches the pre-migration hand-coded
// predicate (BUG-328 + BUG-405) over every status. trace:TASK-740
#[test]
fn auto_bump_eligible_status_parity_with_oracle() {
    use aida_core::models::RequirementStatus as S;
    fn oracle(s: &S) -> bool {
        matches!(
            s,
            S::Approved | S::Planned | S::InProgress | S::Done | S::NeedsAttention
        )
    }
    let all = [
        S::Draft,
        S::Approved,
        S::Planned,
        S::InProgress,
        S::Done,
        S::Completed,
        S::Rejected,
        S::NeedsAttention,
    ];
    for s in &all {
        assert_eq!(
            auto_bump_eligible_status(s),
            oracle(s),
            "parity mismatch at {s}"
        );
    }
}

/// The env-flag opt-out follows the same convention as
/// `auto_merge_gate_enabled`: anything in {false, 0, no, off}
/// (case-insensitive, trimmed) disables; anything else (including
/// unset, empty, "true", "1") leaves the feature on.
#[test]
fn auto_bump_env_flag_respects_opt_out() {
    // TASK-521: route AIDA_AUTO_BUMP mutation through the shared
    // `EnvVarGuard` so parallel tests reading the var don't see
    // torn state, and the prior value is restored on drop (no
    // hand-rolled save/restore). The guard holds ENV_LOCK for the
    // whole test, so `reset` can swap values without releasing it
    // between spellings. trace:TASK-521 | ai:claude
    let mut guard = crate::test_env::EnvVarGuard::unset("AIDA_AUTO_BUMP");

    // Unset → on.
    assert!(auto_bump_enabled());

    // Each "off" spelling → off.
    for off in &["false", "0", "no", "off", "FALSE", "Off", " no "] {
        guard.reset(off);
        assert!(
            !auto_bump_enabled(),
            "AIDA_AUTO_BUMP={:?} should disable",
            off
        );
    }

    // Anything else → on (including the canonical "true" / "1").
    for on in &["true", "1", "", "yes", "anything-else"] {
        guard.reset(on);
        assert!(
            auto_bump_enabled(),
            "AIDA_AUTO_BUMP={:?} should stay on",
            on
        );
    }
}

/// STORY-86: `set_status_from_str("Done")` lands on the canonical
/// variant (not a custom_status fallback), accepts both `"Done"`
/// (display form) and `"done"` (CLI flag form), and clears any prior
/// custom_status. This is the contract `queue done` relies on.
#[test]
fn set_status_from_str_done_lands_canonical() {
    use aida_core::Requirement;

    let mut req = Requirement::new("test".to_string(), "test".to_string());

    // Pre-condition: brand-new req is Draft, no custom_status.
    assert!(matches!(req.status, RequirementStatus::Draft));
    assert!(req.custom_status.is_none());

    // Display form lands on canonical Done.
    req.set_status_from_str("Done");
    assert!(matches!(req.status, RequirementStatus::Done));
    assert!(req.custom_status.is_none());

    // CLI form (lowercase) also lands on canonical Done.
    let mut req2 = Requirement::new("test2".to_string(), "test2".to_string());
    req2.set_status_from_str("done");
    assert!(matches!(req2.status, RequirementStatus::Done));
    assert!(req2.custom_status.is_none());

    // A previously-set custom_status (legacy "done" string that
    // used to fall through before the normalizer recognized it)
    // gets cleared when the canonical match fires.
    let mut req3 = Requirement::new("test3".to_string(), "test3".to_string());
    req3.custom_status = Some("legacy-done".to_string());
    req3.set_status_from_str("done");
    assert!(matches!(req3.status, RequirementStatus::Done));
    assert!(
        req3.custom_status.is_none(),
        "set_status_from_str must clear custom_status when canonical recognized"
    );
}

/// STORY-86: validate_status_input accepts "done" as its own state
/// (separate from "completed"). Used at the CLI boundary by
/// `aida edit --status done` and equivalent paths so typos like
/// "doen" still get rejected.
#[test]
fn validate_status_input_recognizes_done() {
    assert_eq!(validate_status_input("done"), Ok("Done"));
    assert_eq!(validate_status_input("DONE"), Ok("Done"));
    assert_eq!(validate_status_input("Done"), Ok("Done"));
    // "completed" still maps to Completed (not Done — that was the
    // old aliased behavior before STORY-86).
    assert_eq!(validate_status_input("completed"), Ok("Completed"));
    // Typo gets rejected with a list-of-valid-values message that
    // includes "done".
    match validate_status_input("doen") {
        Err(msg) => assert!(
            msg.contains("done"),
            "error message should list `done` as valid: {}",
            msg
        ),
        Ok(_) => panic!("typo should not validate"),
    }
}

/// STORY-332: `validate_status_input` and `parse_status` both recognise
/// the NeedsAttention status across its spelling variants, and the
/// error message lists it so a typo is still rejected helpfully.
#[test]
fn status_parsers_recognize_needs_attention() {
    assert_eq!(
        validate_status_input("needs-attention"),
        Ok("NeedsAttention")
    );
    assert_eq!(
        validate_status_input("Needs Attention"),
        Ok("NeedsAttention")
    );
    assert_eq!(
        validate_status_input("NEEDSATTENTION"),
        Ok("NeedsAttention")
    );
    assert!(
        matches!(
            parse_status("needs-attention"),
            Ok(RequirementStatus::NeedsAttention)
        ),
        "parse_status should accept needs-attention"
    );
    match validate_status_input("needs-attentoin") {
        Err(msg) => assert!(
            msg.contains("needs-attention"),
            "error should list needs-attention: {msg}"
        ),
        Ok(_) => panic!("typo should not validate"),
    }
}

/// STORY-332: a punted spec is not terminal — it resumes — so it must
/// stay out of the terminal-status predicates that drive child-guards
/// and the `aida list` default hide.
#[test]
fn needs_attention_is_not_terminal() {
    assert!(!is_terminal_status(&RequirementStatus::NeedsAttention));
    assert!(!is_terminal_status_str("Needs Attention"));
}

/// STORY-86: `is_terminal_status_str` no longer treats "done" as
/// terminal. The string twin must agree with the enum predicate so
/// `aida list` / `aida history` and the child-guard agree on what
/// "closed work" means.
#[test]
fn is_terminal_status_str_excludes_done() {
    assert!(is_terminal_status_str("Completed"));
    assert!(is_terminal_status_str("Rejected"));
    assert!(is_terminal_status_str("completed"));
    // The whole point of the story: Done is open.
    assert!(!is_terminal_status_str("Done"));
    assert!(!is_terminal_status_str("done"));
    assert!(!is_terminal_status_str("In Progress"));
    assert!(!is_terminal_status_str("Draft"));
}

// ────────────────────────────────────────────────────────────────────
// Integration-style coverage for `auto_bump_done_to_completed`.
//
// Sets up a temp project that has both a code git repo and an
// orphan-store-style YAML backend (we use the plain Storage::new
// path here — simulates `aida init` for purposes of the bump scan).
// Runs the helper against synthetic commits and asserts the
// status / completed_at / completion_sha contract.
// ────────────────────────────────────────────────────────────────────

/// Tiny shell-out helper for the tests below. Returns stdout on
/// success, panics otherwise — these are setup helpers, not the
/// thing under test, so we want failures to be loud.
fn run_git(repo: &std::path::Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git binary on PATH");
    if !out.status.success() {
        panic!(
            "git {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Build a temp project: code repo at `<tmp>/` with a single
/// `main` commit, and a YAML-backed store at
/// `<tmp>/requirements.yaml`. We're testing the auto-bump helper's
/// pure interaction with the `Storage` API (load + write through
/// `update_atomically`), so the YAML backend is enough — the helper
/// doesn't care which backend powers the store.
/// Returns `(temp_dir_guard, project_root, store_path)` where
/// `store_path` is the YAML file path.
fn init_test_project() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_root = tmp.path().to_path_buf();
    let store_path = project_root.join("requirements.yaml");

    // Code repo init + identity (git refuses commits without one)
    // + an initial commit so HEAD resolves and pre_sha is non-empty.
    run_git(&project_root, &["init", "--initial-branch=main", "--quiet"]);
    run_git(&project_root, &["config", "user.email", "test@example.com"]);
    run_git(&project_root, &["config", "user.name", "Test"]);
    std::fs::write(project_root.join("README.md"), "init\n").unwrap();
    run_git(&project_root, &["add", "README.md"]);
    run_git(&project_root, &["commit", "-m", "chore: init"]);

    // Seed an empty store so the first load doesn't have to default.
    let storage = Storage::new(&store_path);
    storage
        .save(&aida_core::RequirementsStore::default())
        .unwrap();

    (tmp, project_root, store_path)
}

/// BUG-1454: one deliverable has landed with the spec trailer while another
/// commit carrying the same trailer remains on an open PR. The first landing
/// must not hide the spec by promoting Done → Completed.
// trace:BUG-1454 | ai:codex
// An ignored test still has to COMPILE, so the cfg(unix) block below is
// required regardless of this attribute; the two fix different halves.
// trace:BUG-1565 | ai:claude
#[cfg_attr(
    windows,
    ignore = "the fake gh is a shebang script; Windows cannot execute it via shebang"
)]
#[test]
fn open_pr_for_same_spec_defers_auto_bump() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-1454", "Done");
    // The CONTROL: same status, same trailer treatment, no open PR. Without it
    // a test that defers everything passes just as well as a correct one.
    seed_spec_at(&store_path, "BUG-1455", "Done");
    run_git(
        &project_root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/aida.git",
        ],
    );

    // F2: the previous fake echoed a fixed row for EVERY invocation, so it
    // answered a query it never read. It could not fail: a lookup that searched
    // the wrong term, or no term, produced exactly the same test result. This
    // one parses `--search`, answers only for BUG-1454, and records every argv
    // so the test can assert what was actually asked.
    // trace:BUG-1454 | ai:claude
    let gh_log = project_root.join("fake-gh.log");
    let fake_gh = project_root.join("fake-gh");
    crate::test_exec::write_executable(
        &fake_gh,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo 'gh version test'; exit 0; fi\n\
             echo \"$@\" >> '{log}'\n\
             search=''\n\
             while [ $# -gt 0 ]; do\n\
             \tif [ \"$1\" = '--search' ]; then search=\"$2\"; fi\n\
             \tshift\n\
             done\n\
             case \"$search\" in\n\
             \tBUG-1454) echo '[{{\"number\":1979,\"title\":\"second deliverable (BUG-1454)\",\"body\":\"\"}}]' ;;\n\
             \t*) echo '[]' ;;\n\
             esac\n",
            log = gh_log.display()
        ),
    );
    // `std::os::unix` does not exist on a Windows target, so an ungated import
    // here is a COMPILE error and takes the whole test binary with it — not a
    // failing test. Verified directly rather than assumed: a file containing
    // only this import compiles for x86_64-unknown-linux-gnu and fails for
    // x86_64-pc-windows-msvc with E0433 "could not find `unix` in `os`".
    // (The workspace-wide `cargo check --target ...` guard cannot answer this
    // question — it dies in ring's build script.)
    // trace:BUG-1565 | ai:claude
    let _gh = crate::test_env::EnvVarGuard::set(
        "AIDA_TEST_GH_BINARY",
        fake_gh.to_string_lossy().as_ref(),
    );

    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    std::fs::write(project_root.join("first.txt"), "first deliverable\n").unwrap();
    run_git(&project_root, &["add", "first.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "fix: first deliverable (BUG-1454)"],
    );
    // the control's deliverable lands the same way
    std::fs::write(project_root.join("control.txt"), "control deliverable\n").unwrap();
    run_git(&project_root, &["add", "control.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "fix: control deliverable (BUG-1455)"],
    );

    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    // BUG-1454 is held back; BUG-1455 is NOT. A guard that defers everything
    // would satisfy the first assertion and fail this one.
    let flipped: Vec<String> = flips.iter().map(|f| f.spec_id.clone()).collect();
    assert!(
        !flipped.contains(&"BUG-1454".to_string()),
        "the spec with an open PR must not complete; flipped: {flipped:?}"
    );
    assert!(
        flipped.contains(&"BUG-1455".to_string()),
        "the spec with NO open PR must still complete, or the guard is just \
         deferring everything; flipped: {flipped:?}"
    );

    // What was actually asked of the forge — proves the lookup is keyed on the
    // spec id rather than returning a constant.
    let log = std::fs::read_to_string(&gh_log).unwrap_or_default();
    assert!(
        log.contains("--search BUG-1454"),
        "the lookup must search for the spec id; gh argv log was:\n{log}"
    );
    assert!(
        log.contains("--search BUG-1455"),
        "every candidate must be looked up, not just the first; log:\n{log}"
    );
    let req = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-1454")
        .unwrap()
        .clone();
    assert_eq!(req.status, RequirementStatus::Done);

    // The wider manual replay sees the already-landed trailer too; the same
    // guard must make a Completed → Done recovery durable.
    handle_db_reconcile_status(&store_path, None, Some("BUG-1454"), false).unwrap();
    let req = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-1454")
        .unwrap()
        .clone();
    assert_eq!(req.status, RequirementStatus::Done);
}

/// An unreadable GitLab query must preserve the candidate, even though its
/// completion trailer is on the default branch.
// trace:BUG-1454 BUG-2516 | ai:codex
#[test]
fn gitlab_unavailable_forge_defers_rather_than_completing() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, project_root, store_path) = init_test_project();
    let bin = project_root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    crate::test_exec::write_executable(
        &bin.join("glab"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo glab-test; exit 0; fi\nexit 1\n",
    );
    let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
    seed_spec_at(&store_path, "BUG-1456", "Done");
    run_git(
        &project_root,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.example.com/example/aida.git",
        ],
    );

    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    std::fs::write(project_root.join("shipped.txt"), "shipped\n").unwrap();
    run_git(&project_root, &["add", "shipped.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "fix: shipped deliverable (BUG-1456)"],
    );

    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    let flipped: Vec<String> = flips.iter().map(|f| f.spec_id.clone()).collect();
    assert!(
        !flipped.contains(&"BUG-1456".to_string()),
        "a forge whose open-PR state cannot be read must preserve, not complete; \
         flipped: {flipped:?}"
    );
    let req = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-1456")
        .unwrap()
        .clone();
    assert_eq!(
        req.status,
        RequirementStatus::Done,
        "hiding unfinished work is worse than leaving shipped work visible"
    );
}

/// Insert a Story spec at the given status with the given spec_id into
/// the store and persist it. Returns the spec_id we used.
fn seed_spec_at(store_path: &std::path::Path, spec_id: &str, status: &str) -> String {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();
    let mut req = aida_core::Requirement::new(format!("test-{}", spec_id), String::new());
    req.spec_id = Some(spec_id.to_string());
    req.set_status_from_str(status);
    store.requirements.push(req);
    storage.save(&store).unwrap();
    spec_id.to_string()
}

/// Like `seed_spec_at`, but sets an explicit `req_type` — used by the
/// BUG-1506 work-type-filter tests, where the default `Requirement::new`
/// type (`Functional`, itself a work type) wouldn't exercise the exclusion.
// trace:BUG-1506 | ai:claude
fn seed_spec_at_typed(
    store_path: &std::path::Path,
    spec_id: &str,
    status: &str,
    req_type: RequirementType,
) -> String {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();
    let mut req = aida_core::Requirement::new(format!("test-{}", spec_id), String::new());
    req.spec_id = Some(spec_id.to_string());
    req.req_type = req_type;
    req.set_status_from_str(status);
    store.requirements.push(req);
    storage.save(&store).unwrap();
    spec_id.to_string()
}

/// Insert a Story spec at status=Done with the given spec_id into
/// the store and persist it. Returns the spec_id we used.
fn seed_done_spec(store_path: &std::path::Path, spec_id: &str) -> String {
    seed_spec_at(store_path, spec_id, "Done")
}

/// TASK-1446: seed a Draft spec carrying a `reopened_at_sha` marker — the
/// same shape a deliberate Done → Draft reopen leaves via the `aida edit`
/// path (see `Command::Edit` in `git_backend_cmd.rs`), set directly so the
/// test doesn't need to drive the full CLI dispatch to produce it.
// trace:TASK-1446 | ai:claude
fn seed_draft_reopened_at(store_path: &std::path::Path, spec_id: &str, reopen_sha: &str) -> String {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();
    let mut req = aida_core::Requirement::new(format!("test-{}", spec_id), String::new());
    req.spec_id = Some(spec_id.to_string());
    req.set_status_from_str("Draft");
    req.implementation_info = Some(aida_core::ImplementationInfo {
        reopened_at_sha: Some(reopen_sha.to_string()),
        ..Default::default()
    });
    store.requirements.push(req);
    storage.save(&store).unwrap();
    spec_id.to_string()
}

fn seed_auto_complete_failure_bug(
    store_path: &std::path::Path,
    bug_id: &str,
    about_spec: &str,
) -> String {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();
    let mut req = aida_core::Requirement::new(
        format!("auto-complete failure: phase 1 (implementer) on {about_spec}"),
        String::new(),
    );
    req.spec_id = Some(bug_id.to_string());
    req.req_type = aida_core::RequirementType::Bug;
    req.set_status_from_str("Draft");
    for tag in ["auto-complete", "failure-1", "auto-drafted", "implementer"] {
        req.tags.insert(tag.to_string());
    }
    store.requirements.push(req);
    storage.save(&store).unwrap();
    bug_id.to_string()
}

fn has_flip(flips: &[AutoBumpFlip], spec_id: &str) -> bool {
    flips.iter().any(|f| f.spec_id == spec_id)
}

/// STORY-86: the helper picks up a `(SPEC-ID)` from a commit subject
/// on the default branch, flips the spec from Done to Completed, and
/// stamps `completed_at` + `completion_sha` on `implementation_info`.
// trace:STORY-86 | ai:claude
#[test]
fn auto_bump_picks_up_subject_refs_on_default_branch() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9001");

    // Pre-snapshot, then create a code commit referencing the spec.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            &format!("feat: land the thing ({})", spec_id),
        ],
    );
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    assert_eq!(flips.len(), 1, "exactly one spec should flip");
    assert_eq!(flips[0].spec_id, spec_id);
    assert_eq!(flips[0].sha, merge_sha);

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "status should be Completed, was {:?}",
        req.status
    );
    let info = req.implementation_info.as_ref().expect("info populated");
    assert_eq!(
        info.completion_sha.as_deref(),
        Some(merge_sha.as_str()),
        "completion_sha should match landing commit"
    );
    assert!(info.completed_at.is_some(), "completed_at should be set");

    let completion_events: Vec<_> = crate::events::read_all(&project_root)
        .into_iter()
        .filter(|event| {
            event.spec.as_deref() == Some(spec_id.as_str())
                && matches!(event.kind, crate::events::EventKind::SpecCompleted { .. })
        })
        .collect();
    assert_eq!(
        completion_events.len(),
        1,
        "one terminal event per flipped spec"
    );
}

// BUG-1529 criterion 5: record a refusal, move the branch past the reviewed
// sha, merge, and assert the spec no longer reports an outstanding refusal.
// trace:BUG-1529 | ai:claude
#[test]
fn auto_bump_closes_the_refusal_verdict_when_reworked_pr_merges() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9002");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();

    // A reviewer refused the work at the pre-rework sha.
    crate::gate::review_verdict::record_verdict(
        &project_root,
        &spec_id,
        Some("request-changes"),
        Some(&pre_sha),
        None,
        Some("blocking defect"),
        &[],
        "reviewer-a",
    )
    .unwrap();
    let before = crate::gate::review_verdict::read_recorded_verdict(&project_root, &spec_id)
        .expect("verdict recorded");
    assert!(
        crate::gate::review_verdict::is_outstanding_refusal(&before, false),
        "a fresh refusal with the spec still open must read as outstanding"
    );

    // The rework lands and the spec's commit references it — the branch has
    // moved past the reviewed sha.
    std::fs::write(project_root.join("fix.txt"), "reworked\n").unwrap();
    run_git(&project_root, &["add", "fix.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("fix: address review ({spec_id})")],
    );
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert_eq!(flips.len(), 1, "the reworked spec should flip Completed");

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(matches!(req.status, RequirementStatus::Completed));

    let closed = crate::gate::review_verdict::read_recorded_verdict(&project_root, &spec_id)
        .expect("verdict still on disk");
    assert!(
        closed.is_closed(),
        "the verdict should be closed once the reworked PR merges"
    );
    assert_eq!(closed.closed_by_merge.as_deref(), Some(merge_sha.as_str()));
    // The refusal itself is preserved, not rewritten to an approval.
    assert_eq!(
        closed.kind,
        crate::gate::review_verdict::VerdictKind::RequestChanges
    );

    // The whole point: a reader asking "does this spec carry an outstanding
    // refusal?" now gets no, using the spec's real (post-merge) status.
    assert!(!crate::gate::review_verdict::is_outstanding_refusal(
        &closed, true
    ));
}

// trace:BUG-1286 | ai:codex
#[test]
fn auto_bump_multi_spec_trailer_emits_one_terminal_event_per_spec() {
    let (_tmp, project_root, store_path) = init_test_project();
    for id in ["BUG-9001", "BUG-9002", "BUG-9003"] {
        seed_done_spec(&store_path, id);
    }
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("cluster.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "cluster.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            "fix: cluster (BUG-9001 BUG-9002 BUG-9003) (#42)",
        ],
    );

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert_eq!(flips.len(), 3);

    let events = crate::events::read_all(&project_root);
    for id in ["BUG-9001", "BUG-9002", "BUG-9003"] {
        let matching: Vec<_> = events
            .iter()
            .filter(|event| {
                event.spec.as_deref() == Some(id)
                    && matches!(
                        event.kind,
                        crate::events::EventKind::SpecCompleted { pr: Some(42), .. }
                    )
            })
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "{id} should have exactly one terminal event"
        );
    }
}

/// TASK-1192: when a spec reaches Completed via the merge auto-bump, stale
/// auto-drafted failure findings about that spec leave the open findings lens
/// automatically, but hand-filed BUGs and failures about other specs stay open.
// trace:TASK-1192 | ai:codex
#[test]
fn auto_bump_rejects_matching_auto_drafted_failure_bug() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "TASK-91192");
    let matching_bug = seed_auto_complete_failure_bug(&store_path, "BUG-911920", &spec_id);
    let other_bug = seed_auto_complete_failure_bug(&store_path, "BUG-911921", "TASK-91193");

    let storage = Storage::new(&store_path);
    let mut store = storage.load().unwrap();
    let mut hand_filed = aida_core::Requirement::new(
        format!("auto-complete failure: phase 1 (implementer) on {spec_id}"),
        "Looks similar, but is missing the auto-drafted marker.".to_string(),
    );
    hand_filed.spec_id = Some("BUG-911922".to_string());
    hand_filed.req_type = aida_core::RequirementType::Bug;
    hand_filed.set_status_from_str("Draft");
    hand_filed.tags.insert("auto-complete".to_string());
    hand_filed.tags.insert("failure-1".to_string());
    store.requirements.push(hand_filed);
    storage.save(&store).unwrap();

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("fix: land work ({spec_id})")],
    );
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert_eq!(flips.len(), 1);

    let after = storage.load().unwrap();
    let shipped = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(matches!(shipped.status, RequirementStatus::Completed));
    let resolved = after.get_requirement_by_spec_id(&matching_bug).unwrap();
    assert!(matches!(resolved.status, RequirementStatus::Rejected));
    assert!(
        resolved
            .comments
            .iter()
            .any(|c| c.content.contains(&merge_sha[..7]) && c.content.contains(&spec_id)),
        "resolved failure finding should name the completing commit and spec"
    );
    assert!(matches!(
        after.get_requirement_by_spec_id(&other_bug).unwrap().status,
        RequirementStatus::Draft
    ));
    assert!(matches!(
        after
            .get_requirement_by_spec_id("BUG-911922")
            .unwrap()
            .status,
        RequirementStatus::Draft
    ));
}

/// BUG-1768: the flip-driven sweep only ever saw the specs a pass flipped
/// itself, so a parent that reached `Completed` by any other route -- a hand
/// `aida edit --status completed`, or any path outside the pass's confirmed set
/// -- orphaned its auto-drafted phase-failure finding in `Draft` forever, where
/// it surfaced as human work in the advisor `groom` bucket. The observed case
/// (BUG-1821 on BUG-1817) was still Draft 20 hours after its parent completed,
/// while two siblings whose parents completed through the auto-bump's own flip
/// were rejected on schedule.
///
/// This pass flips nothing, which is the state the orphan was stranded in; the
/// two controls assert the widened sweep stays inside
/// `is_auto_complete_failure_bug_about`.
// trace:BUG-1768 | ai:claude
#[test]
fn auto_bump_rejects_failure_finding_whose_parent_completed_outside_this_pass() {
    let (_tmp, project_root, store_path) = init_test_project();

    // Completed outright, the shape a non-auto-bump author's flip leaves behind.
    let orphan_parent = seed_spec_at(&store_path, "TASK-91768", "Completed");
    let orphan = seed_auto_complete_failure_bug(&store_path, "BUG-917680", &orphan_parent);

    // Control: a finding whose parent is still open must stay Draft.
    let open_parent = seed_spec_at(&store_path, "TASK-91769", "InProgress");
    let on_open_parent = seed_auto_complete_failure_bug(&store_path, "BUG-917681", &open_parent);

    // Control: same title shape, no `auto-drafted` marker, so the predicate must
    // refuse it even though the spec its title names is Completed.
    let storage = Storage::new(&store_path);
    let mut store = storage.load().unwrap();
    let mut hand_filed = aida_core::Requirement::new(
        format!("auto-complete failure: phase 1 (implementer) on {orphan_parent}"),
        "Looks similar, but is missing the auto-drafted marker.".to_string(),
    );
    hand_filed.spec_id = Some("BUG-917682".to_string());
    hand_filed.req_type = aida_core::RequirementType::Bug;
    hand_filed.set_status_from_str("Draft");
    hand_filed.tags.insert("auto-complete".to_string());
    hand_filed.tags.insert("failure-1".to_string());
    store.requirements.push(hand_filed);
    storage.save(&store).unwrap();

    // No commit lands in this range: the pass has nothing of its own to flip.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert_eq!(flips.len(), 0, "no spec should flip in this pass");

    let after = storage.load().unwrap();
    let resolved = after.get_requirement_by_spec_id(&orphan).unwrap();
    assert!(
        matches!(resolved.status, RequirementStatus::Rejected),
        "orphaned finding should be Rejected, was {:?}",
        resolved.status
    );
    assert!(
        resolved
            .comments
            .iter()
            .any(|c| c.author == "aida-auto-bump"
                && c.content.contains(&orphan_parent)
                && c.content.contains(&orphan)),
        "rejection should carry the aida-auto-bump comment naming parent and finding"
    );

    let still_open = after.get_requirement_by_spec_id(&on_open_parent).unwrap();
    assert!(
        matches!(still_open.status, RequirementStatus::Draft),
        "a finding whose parent is still open must stay Draft, was {:?}",
        still_open.status
    );
    assert!(
        still_open.comments.is_empty(),
        "a finding whose parent is still open must be left un-commented"
    );

    let hand_filed_after = after.get_requirement_by_spec_id("BUG-917682").unwrap();
    assert!(
        matches!(hand_filed_after.status, RequirementStatus::Draft),
        "a BUG without the auto-drafted marker must be untouched, was {:?}",
        hand_filed_after.status
    );
}

/// BUG-477: the merge-driven Done→Completed auto-bump must record the
/// status transition in the per-spec `history:` array (the source-of-truth
/// for spec-state time series), the same way the manual `aida edit --status`
/// path does. Before the fix the bump only assigned `status` and wrote no
/// `HistoryEntry`, so burn-down analytics walking history under-counted the
// most common completion transition. trace:BUG-477
#[test]
fn auto_bump_records_status_transition_in_history() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9477");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            &format!("feat: land the thing ({})", spec_id),
        ],
    );

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert_eq!(flips.len(), 1, "exactly one spec should flip");

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "status should be Completed, was {:?}",
        req.status
    );

    // The transition must land as a structured history row recording the
    // status field change Done → Completed.
    let status_entry = req
        .history
        .iter()
        .find(|h| h.changes.iter().any(|c| c.field_name == "status"))
        .expect("auto-bump must record a status field change in history");
    let change = status_entry
        .changes
        .iter()
        .find(|c| c.field_name == "status")
        .unwrap();
    assert_eq!(
        change.old_value, "Done",
        "history old_value should be the prior status (Done)"
    );
    assert_eq!(
        change.new_value, "Completed",
        "history new_value should be Completed"
    );
}

/// BUG-426: a `docs(plans): …` plan commit names the specs it PLANS for
/// in its trailing `(SPEC-ID …)` group, but a plan is pre-implementation
/// — those specs stay Approved. The auto-bump candidate scan must NOT
/// treat a plan commit's trailer as a completion signal (it previously
/// false-completed the umbrella specs `(TASK-136 BUG-420)` off a plan-only
/// commit). A non-plan commit referencing the same spec still completes
// it. trace:BUG-426 | ai:claude
#[test]
fn auto_bump_ignores_plan_commit_trailers() {
    let (_tmp, project_root, store_path) = init_test_project();
    // Two Approved umbrella specs, exactly as TASK-136/BUG-420 were.
    let planned = seed_spec_at(&store_path, "TASK-8801", "Approved");
    let delivered = seed_spec_at(&store_path, "TASK-8802", "Approved");

    // A plan commit naming both specs — must NOT complete either.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("plan.md"), "the plan\n").unwrap();
    run_git(&project_root, &["add", "plan.md"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            &format!(
                "[AI:claude] docs(plans): hardening plan ({} {})",
                planned, delivered
            ),
        ],
    );
    // A real delivery commit for the second spec only.
    std::fs::write(project_root.join("ship.rs"), "fn ship() {}\n").unwrap();
    run_git(&project_root, &["add", "ship.rs"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("fix: ship it ({})", delivered)],
    );
    let ship_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    assert!(
        !has_flip(&flips, &planned),
        "plan-only spec must NOT be completed by a docs(plans) trailer"
    );
    assert!(
        has_flip(&flips, &delivered),
        "the fix-committed spec should still complete"
    );

    let after = storage.load().unwrap();
    assert!(
        matches!(
            after.get_requirement_by_spec_id(&planned).unwrap().status,
            RequirementStatus::Approved
        ),
        "planned-only umbrella stays Approved"
    );
    let shipped = after.get_requirement_by_spec_id(&delivered).unwrap();
    assert!(matches!(shipped.status, RequirementStatus::Completed));
    assert_eq!(
        shipped
            .implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref()),
        Some(ship_sha.as_str()),
        "completion_sha is the fix commit, not the plan commit"
    );
}

/// BUG-426: `is_plan_commit_subject` recognizes plan commits (with or
/// without an `[AI:tool]` prefix) and leaves ordinary docs / delivery
// commits alone. trace:BUG-426 | ai:claude
#[test]
fn is_plan_commit_subject_classifies_plan_commits() {
    assert!(is_plan_commit_subject("docs(plans): a plan (TASK-1)"));
    assert!(is_plan_commit_subject("docs(plan): a plan (TASK-1)"));
    assert!(is_plan_commit_subject(
        "[AI:claude] docs(plans): a plan (TASK-1)"
    ));
    assert!(is_plan_commit_subject(
        "  [AI:claude:med] docs(plans): a plan (TASK-1)"
    ));
    // Not plan commits.
    assert!(!is_plan_commit_subject("docs: update README (TASK-1)"));
    assert!(!is_plan_commit_subject("docs(readme): tweak (TASK-1)"));
    assert!(!is_plan_commit_subject("feat: land the thing (TASK-1)"));
    assert!(!is_plan_commit_subject("fix(plans): real fix (TASK-1)"));
}

/// BUG-405: a spec the drain shelved into NeedsAttention (with a
/// populated FailureReason) whose referencing commit then lands on the
/// default branch graduates to Completed, and the stale FailureReason is
/// cleared so `aida findings list` stops surfacing a "CI is red" finding
// for work that actually shipped. trace:BUG-405 | ai:claude
#[test]
fn auto_bump_completes_needs_attention_spec_and_clears_failure_reason() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_spec_at(&store_path, "TASK-9021", "Needs Attention");

    // Stamp a shelving FailureReason, exactly as the drain does on CI red.
    {
        let storage = Storage::new(store_path.clone());
        let mut store = storage.load().unwrap();
        let r = store
            .requirements
            .iter_mut()
            .find(|r| r.spec_id.as_deref() == Some(spec_id.as_str()))
            .unwrap();
        r.failure_reason = Some(aida_core::FailureReason {
            phase: "ci".to_string(),
            phase_index: 2,
            kind: "ci-red".to_string(),
            detail: format!("CI is red on PR for {}", spec_id),
            recovery_hint: None,
            shelved_by: None,
            shelved_at: chrono::Utc::now(),
        });
        storage.save(&store).unwrap();
    }

    // A later session fixes CI and the PR merges — the spec's commit
    // lands on the default branch.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("fix.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "fix.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            &format!("fix: ship after reshelving ({})", spec_id),
        ],
    );

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    assert!(
        has_flip(&flips, &spec_id),
        "a NeedsAttention spec with a merged commit should flip"
    );

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "status should be Completed, was {:?}",
        req.status
    );
    assert!(
        req.failure_reason.is_none(),
        "stale FailureReason must be cleared once the spec completes"
    );
}

/// BUG-328: direct spec refs at Approved/Planned/InProgress now
/// graduate to Completed when their commit lands on main. Terminal
/// statuses stay untouched. BUG-1506: Draft no longer stays put either —
/// it preserves the un-triaged signal by landing at Done rather than
/// Completed, instead of being stranded forever (`has_flip` still reads
/// false for it: the Completed-flip list `auto_bump_done_to_completed`
/// returns doesn't carry the separate Draft→Done pass).
// trace:BUG-328 | ai:codex trace:BUG-1506 | ai:claude
#[test]
fn auto_bump_eligibility_matrix_for_direct_subject_refs() {
    let cases = [
        ("STORY-9011", "Approved", true, "Completed"),
        ("STORY-9012", "Planned", true, "Completed"),
        ("STORY-9013", "In Progress", true, "Completed"),
        ("STORY-9014", "Done", true, "Completed"),
        ("STORY-9015", "Draft", false, "Done"),
        ("STORY-9016", "Completed", false, "Completed"),
        ("STORY-9017", "Rejected", false, "Rejected"),
    ];
    for (spec_id, status, should_flip, expected_status) in cases {
        let (_tmp, project_root, store_path) = init_test_project();
        seed_spec_at(&store_path, spec_id, status);

        let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
        std::fs::write(project_root.join("file.txt"), format!("land {spec_id}\n")).unwrap();
        run_git(&project_root, &["add", "file.txt"]);
        run_git(
            &project_root,
            &["commit", "-m", &format!("feat: land ({})", spec_id)],
        );

        let storage = Storage::new(store_path.clone());
        let flips =
            auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage)
                .unwrap();
        assert_eq!(
            has_flip(&flips, spec_id),
            should_flip,
            "{status} eligibility mismatch; flips={flips:?}"
        );

        let after = storage.load().unwrap();
        let req = after.get_requirement_by_spec_id(spec_id).unwrap();
        assert_eq!(
            req.status.to_string(),
            expected_status,
            "{} should land at {}, was {:?}",
            status,
            expected_status,
            req.status
        );
        if should_flip {
            assert!(
                req.implementation_info
                    .as_ref()
                    .and_then(|i| i.completed_at)
                    .is_some(),
                "{} should stamp completed_at",
                status
            );
        }
    }
}

/// STORY-86: when current branch ≠ default branch, the helper is a
/// silent no-op — merges to default haven't happened yet, so no
// auto-bump fires. trace:STORY-86 | ai:claude
#[test]
fn auto_bump_skips_when_not_on_default_branch() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9002");

    // Move to a feature branch BEFORE the commit. The helper's
    // default-branch detection should refuse to bump from here.
    run_git(&project_root, &["checkout", "-b", "feature/test"]);
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            &format!("feat: should-not-bump ({})", spec_id),
        ],
    );

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    assert!(
        flips.is_empty(),
        "feature branch should not produce flips: {:?}",
        flips
    );
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Done),
        "spec should still be Done, was {:?}",
        req.status
    );
}

/// STORY-86: helper is idempotent — running it twice on the same
/// merged commit only flips once. The second invocation sees the
/// spec at Completed (not Done) and silently skips.
// trace:STORY-86 | ai:claude
#[test]
fn auto_bump_is_idempotent() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9003");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: land twice ({})", spec_id)],
    );

    let storage = Storage::new(store_path.clone());

    let first =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert_eq!(first.len(), 1, "first call flips once");

    let second =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(second.is_empty(), "second call is a no-op: {:?}", second);
}

/// BUG-410: a spec auto-completed by a commit and then MANUALLY REOPENED
/// (status back to eligible, completion_sha retained as a `--force` reopen
/// leaves it) must NOT be re-completed by the SAME commit on a later pull —
/// that silently overwrites the deliberate reopen. Fails without the
// completion_sha dedup guard. trace:BUG-410 | ai:claude
#[test]
fn auto_bump_does_not_recomplete_reopened_spec_by_same_commit() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9410");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: land ({})", spec_id)],
    );

    let storage = Storage::new(store_path.clone());

    // First pull completes it + stamps completion_sha.
    let first =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(has_flip(&first, &spec_id), "first pull completes it");

    // Manually reopen: status → Approved, completion_sha retained.
    let mut store = storage.load().unwrap();
    let req = store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(spec_id.as_str()))
        .unwrap();
    assert!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref())
            .is_some(),
        "completion_sha was stamped on completion"
    );
    req.set_status_from_str("Approved");
    storage.save(&store).unwrap();

    // A later pull scanning the SAME commit must NOT re-complete it.
    let second =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(
        !has_flip(&second, &spec_id),
        "same-commit re-bump must be skipped: {:?}",
        second
    );
    let reloaded = storage.load().unwrap();
    let still = reloaded
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some(spec_id.as_str()))
        .unwrap();
    assert_eq!(
        still.status,
        aida_core::RequirementStatus::Approved,
        "the deliberate reopen survives the re-pull"
    );
}

/// STORY-86: a commit whose subject does NOT reference any spec in
/// Done leaves the store untouched. Guards against the helper
// over-firing on prose/release commits. trace:STORY-86 | ai:claude
#[test]
fn auto_bump_ignores_unrelated_commits() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9004");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // Commit refs a DIFFERENT spec id that doesn't exist in the
    // store. Helper should produce no flips for our seeded spec.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "chore: unrelated (BUG-9999)"],
    );

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(flips.is_empty());

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Done),
        "unrelated commit should leave the spec at Done"
    );
}

/// Seed a Story-typed review-story at status=Done with the given
/// `Review PR-<n>: <suffix>` title and spec_id. Mirrors
/// `seed_done_spec` but stamps the title that BUG-102's matcher keys
// off of. trace:BUG-102 | ai:claude
fn seed_done_review_story(
    store_path: &std::path::Path,
    spec_id: &str,
    pr_number: u64,
    suffix: &str,
) -> String {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();
    let mut req = aida_core::Requirement::new(
        format!("Review PR-{}: {}", pr_number, suffix),
        String::new(),
    );
    req.spec_id = Some(spec_id.to_string());
    req.req_type = aida_core::RequirementType::Story;
    req.set_status_from_str("Done");
    store.requirements.push(req);
    storage.save(&store).unwrap();
    spec_id.to_string()
}

/// BUG-102: a merge commit with `(#N)` squash-suffix flips any Done
/// review story whose title encodes PR-N — even when that review
/// story's spec ID is NOT in any commit subject. This is the gap
/// before the fix: review stories filed by /aida-pr's auto-queue
// were stuck at Done forever. trace:BUG-102 | ai:claude
#[test]
fn auto_bump_flips_review_story_via_pr_number_match() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id =
        seed_done_review_story(&store_path, "STORY-9101", 42, "EPIC-23 batch X: small wrap");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // Squash-merge subject: subject contains code-spec parens AND the
    // (#N) suffix. The review story's spec ID is intentionally absent
    // from the subject — that's the whole point of the bug.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            "EPIC-23 batch X: small wrap (BUG-9101 TASK-9101) (#42)",
        ],
    );
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    assert!(
        has_flip(&flips, &review_id),
        "review story should flip via PR-number match, got: {:?}",
        flips
    );
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "review story should be Completed, was {:?}",
        req.status
    );
    let info = req.implementation_info.as_ref().expect("info populated");
    // trace:BUG-2597 | ai:codex — review stories retain the completion date too.
    assert!(info.completed_at.is_some());
    assert_eq!(
        info.completion_sha.as_deref(),
        Some(merge_sha.as_str()),
        "completion_sha should match the merge commit"
    );
}

/// BUG-106: seed a Done review story for PR-N that `implements`
/// (covers) the given specs — mirrors what /aida-pr's auto-queue
/// records. Each covered spec is seeded at Done. Returns
// `(review_story_spec_id, covered_spec_ids)`. trace:BUG-106 | ai:claude
fn seed_cluster_pr_review_story(
    store_path: &std::path::Path,
    review_spec_id: &str,
    pr_number: u64,
    covered: &[&str],
) -> (String, Vec<String>) {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();

    let mut covered_ids: Vec<String> = Vec::new();
    let mut covered_uuids: Vec<uuid::Uuid> = Vec::new();
    for spec in covered {
        let mut req = aida_core::Requirement::new(format!("test-{}", spec), String::new());
        req.spec_id = Some(spec.to_string());
        req.set_status_from_str("Done");
        covered_uuids.push(req.id);
        covered_ids.push(spec.to_string());
        store.requirements.push(req);
    }

    let mut review = aida_core::Requirement::new(
        format!(
            "Review PR-{}: cluster of {} specs",
            pr_number,
            covered.len()
        ),
        String::new(),
    );
    review.spec_id = Some(review_spec_id.to_string());
    review.req_type = aida_core::RequirementType::Story;
    review.set_status_from_str("Done");
    for target_id in covered_uuids {
        review.relationships.push(aida_core::Relationship {
            rel_type: aida_core::RelationshipType::Custom("implements".to_string()),
            target_id,
            created_at: None,
            created_by: None,
        });
    }
    store.requirements.push(review);
    storage.save(&store).unwrap();
    (review_spec_id.to_string(), covered_ids)
}

/// BUG-113: seed a `Done` review story for PR-N that `implements` one
/// covered spec, with the covered spec at `covered_status`. Mirrors
/// what /aida-pr's auto-queue records (`## Covers` list + an
/// `implements` relationship per covered spec). When the covered spec
/// is `Completed` it is stamped with a `completion_sha` so the covers
/// chain has a real merge sha to propagate. Returns
// `(review_spec_id, covered_spec_id)`. trace:BUG-113 | ai:claude
fn seed_covers_chain_review_story(
    store_path: &std::path::Path,
    review_spec_id: &str,
    covered_spec_id: &str,
    pr_number: u64,
    covered_status: &str,
) -> (String, String) {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();

    let mut covered =
        aida_core::Requirement::new(format!("test-{}", covered_spec_id), String::new());
    covered.spec_id = Some(covered_spec_id.to_string());
    covered.set_status_from_str(covered_status);
    if matches!(covered.status, RequirementStatus::Completed) {
        let info = covered
            .implementation_info
            .get_or_insert_with(aida_core::ImplementationInfo::default);
        info.completed_at = Some(chrono::Utc::now());
        info.completion_sha = Some("deadbeefcafef00ddeadbeefcafef00ddeadbeef".to_string());
    }
    let covered_uuid = covered.id;
    store.requirements.push(covered);

    let mut review = aida_core::Requirement::new(
        format!("Review PR-{}: covers {}", pr_number, covered_spec_id),
        String::new(),
    );
    review.spec_id = Some(review_spec_id.to_string());
    review.req_type = aida_core::RequirementType::Story;
    review.set_status_from_str("Done");
    review.relationships.push(aida_core::Relationship {
        rel_type: aida_core::RelationshipType::Custom("implements".to_string()),
        target_id: covered_uuid,
        created_at: None,
        created_by: None,
    });
    store.requirements.push(review);
    storage.save(&store).unwrap();
    (review_spec_id.to_string(), covered_spec_id.to_string())
}

/// BUG-113: a review story stranded at `Done` — its PR merged, but the
/// merge commit carried the *covered* spec's `(REQ-ID)` and no `(#N)`
/// suffix, so the BUG-102/BUG-106 `pr_to_sha` linkage never saw it.
/// The covers chain must still graduate the review story in the same
// pass that completes its covered spec. trace:BUG-113 | ai:claude
#[test]
fn auto_bump_flips_review_story_via_covers_chain() {
    let (_tmp, project_root, store_path) = init_test_project();
    let (review_id, covered_id) =
        seed_covers_chain_review_story(&store_path, "STORY-9501", "STORY-9502", 4601, "done");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // Merge commit references the covered spec only — no `(#N)`
    // suffix, so `pr_to_sha` stays empty and the review-story PR
    // linkage cannot fire. The covers chain is the only path that
    // can reach STORY-9501.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            &format!("feat: ship the work ({})", covered_id),
        ],
    );
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    assert!(
        has_flip(&flips, &review_id),
        "review story should flip via the covers chain, got: {:?}",
        flips
    );
    let after = storage.load().unwrap();
    let review = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(review.status, RequirementStatus::Completed),
        "{} should be Completed via the covers chain, was {:?}",
        review_id,
        review.status
    );
    // The covered spec flipped too (the ordinary candidate scan), and
    // the review story inherited that spec's merge commit sha.
    let covered = after.get_requirement_by_spec_id(&covered_id).unwrap();
    assert!(
        matches!(covered.status, RequirementStatus::Completed),
        "covered spec should be Completed, was {:?}",
        covered.status
    );
    assert_eq!(
        review
            .implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref()),
        Some(merge_sha.as_str()),
        "review story completion_sha should be the covered spec's merge commit"
    );
}

/// BUG-113: `aida db reconcile-status --spec STORY-N` on a review
/// story stuck at `Done` — its covered spec is already `Completed`,
/// but the `(#N)` merge commit is outside the replay window so the
/// BUG-102 PR linkage can't fire. The covers chain must still graduate
// the stuck review story. trace:BUG-113 | ai:claude
#[test]
fn reconcile_status_flips_stuck_review_story_via_covers_chain() {
    let (_tmp, _project_root, store_path) = init_test_project();
    let (review_id, _covered_id) =
        seed_covers_chain_review_story(&store_path, "STORY-9913", "STORY-9914", 88, "completed");

    // No commit carries PR-88's `(#88)` suffix — the covers chain is
    // the only path that can reach STORY-9913.
    let r = handle_db_reconcile_status(&store_path, None, Some(&review_id), false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "reconcile-status --spec should flip the stuck review story via \
             the covers chain, was {:?}",
        req.status
    );
    assert_eq!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref()),
        Some("deadbeefcafef00ddeadbeefcafef00ddeadbeef"),
        "review story should inherit the covered spec's merge sha"
    );
}

/// BUG-106: a cluster-mode PR squash-merges with the PR TITLE as the
/// commit subject — the covered specs' IDs never reach main's commit
/// log. Auto-bump must follow the `(#N)` → review-story →
/// `implements` linkage and flip every covered Done spec.
// trace:BUG-106 | ai:claude
#[test]
fn auto_bump_flips_cluster_pr_covered_specs_via_review_story() {
    let (_tmp, project_root, store_path) = init_test_project();
    let (review_id, covered) = seed_cluster_pr_review_story(
        &store_path,
        "STORY-9301",
        77,
        &["TASK-9301", "TASK-9302", "BUG-9303"],
    );

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // Squash-merge subject: PR title + `(#N)` ONLY — no covered
    // spec IDs, exactly as a real cluster-PR squash-merge looks.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            "Cluster drain: polish + fixes (3 specs) (#77)",
        ],
    );
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    // All three covered specs flip — none were in the commit subject.
    for spec in &covered {
        assert!(
            has_flip(&flips, spec),
            "covered spec {} should flip via PR linkage, got: {:?}",
            spec,
            flips
        );
    }
    let after = storage.load().unwrap();
    for spec in &covered {
        let req = after.get_requirement_by_spec_id(spec).unwrap();
        assert!(
            matches!(req.status, RequirementStatus::Completed),
            "{} should be Completed, was {:?}",
            spec,
            req.status
        );
        assert_eq!(
            req.implementation_info
                .as_ref()
                .and_then(|i| i.completion_sha.as_deref()),
            Some(merge_sha.as_str()),
            "{} completion_sha should match the merge commit",
            spec
        );
    }
    // The review story itself also flips (BUG-102 path) — unchanged.
    assert!(
        has_flip(&flips, &review_id),
        "review story should still flip via the BUG-102 path"
    );
}

/// BUG-106: a `(#N)` merge with no review story for PR-N must not
/// crash and must flip nothing — the PR-linkage path finds nothing.
// trace:BUG-106 | ai:claude
#[test]
fn auto_bump_cluster_pr_without_review_story_is_noop() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9401");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    // `(#88)` present but no review story encodes PR-88.
    run_git(&project_root, &["commit", "-m", "Some merge (#88)"]);

    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(
        flips.is_empty(),
        "no review story for PR-88 → nothing flips, got: {:?}",
        flips
    );
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Done),
        "spec stays Done when its PR has no review story"
    );
}

/// TASK-246: seed an In-Progress review story with a
/// `Review PR-<n>: <suffix>` title — the state a reviewer leaves it
// in when requesting fixups. trace:TASK-246 | ai:claude
fn seed_inprogress_review_story(
    store_path: &std::path::Path,
    spec_id: &str,
    pr_number: u64,
    suffix: &str,
) -> String {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();
    let mut req = aida_core::Requirement::new(
        format!("Review PR-{}: {}", pr_number, suffix),
        String::new(),
    );
    req.spec_id = Some(spec_id.to_string());
    req.req_type = aida_core::RequirementType::Story;
    req.set_status_from_str("in-progress");
    store.requirements.push(req);
    storage.save(&store).unwrap();
    spec_id.to_string()
}

/// TASK-246: a review story left at In Progress when the user
/// self-merges the PR (no fresh /aida-review iteration) flips to
/// Completed on the next `aida pull`, with an audit comment.
// trace:TASK-246 | ai:claude
#[test]
fn auto_bump_completes_inprogress_review_story_on_self_merge() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_inprogress_review_story(&store_path, "STORY-9501", 91, "fixup iteration");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "Fixups land (#91)"]);
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "In-Progress review story should auto-complete on merge, was {:?}",
        req.status
    );
    assert_eq!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref()),
        Some(merge_sha.as_str()),
    );
    assert!(
        req.comments
            .iter()
            .any(|c| c.content.contains("without a re-review iteration")),
        "an audit comment should be recorded on the auto-completed story"
    );
}

/// TASK-246: an In-Progress review story whose PR has NOT merged is
/// left untouched — only the `(#N)` merge signal triggers the flip,
/// so an active review iteration is never stomped.
// trace:TASK-246 | ai:claude
#[test]
fn auto_bump_leaves_inprogress_review_story_alone_without_merge() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_inprogress_review_story(&store_path, "STORY-9601", 92, "still reviewing");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // A commit with NO `(#N)` suffix — the PR has not merged.
    std::fs::write(project_root.join("file.txt"), "wip\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "chore: unrelated work"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::InProgress),
        "review story stays In Progress until its PR merges, was {:?}",
        req.status
    );
}

/// BUG-219: seed a review story at an arbitrary status with a
/// `Review PR-<n>: <suffix>` title — the shape /aida-pr's auto-queue
// files. trace:BUG-219 | ai:claude
fn seed_review_story_at(
    store_path: &std::path::Path,
    spec_id: &str,
    pr_number: u64,
    suffix: &str,
    status: &str,
) -> String {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap_or_default();
    let mut req = aida_core::Requirement::new(
        format!("Review PR-{}: {}", pr_number, suffix),
        String::new(),
    );
    req.spec_id = Some(spec_id.to_string());
    req.req_type = aida_core::RequirementType::Story;
    req.set_status_from_str(status);
    store.requirements.push(req);
    storage.save(&store).unwrap();
    spec_id.to_string()
}

/// BUG-219: a review story left at Approved when the user self-merges
/// the PR (no reviewer session was ever spawned) flips to Completed
/// on the next `aida pull`, with an audit comment that names the
// skipped review. trace:BUG-219 | ai:claude
#[test]
fn auto_bump_completes_approved_review_story_on_self_merge() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_review_story_at(&store_path, "STORY-9801", 81, "self-merged", "approved");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "feat: ship work (#81)"]);
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "Approved review story should auto-complete on merge, was {:?}",
        req.status
    );
    assert_eq!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref()),
        Some(merge_sha.as_str()),
    );
    assert!(
        req.comments
            .iter()
            .any(|c| c.content.contains("without a reviewer session")),
        "an audit comment naming the skipped reviewer session should be recorded"
    );
}

/// BUG-219: an Approved review story whose PR has NOT merged is left
/// untouched — only the `(#N)` merge signal triggers the flip, so a
// genuinely-pending review is never stomped. trace:BUG-219 | ai:claude
#[test]
fn auto_bump_leaves_approved_review_story_alone_without_merge() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_review_story_at(&store_path, "STORY-9901", 82, "queued", "approved");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // A commit with NO `(#N)` suffix — the PR has not merged.
    std::fs::write(project_root.join("file.txt"), "wip\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "chore: unrelated work"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Approved),
        "review story stays Approved until its PR merges, was {:?}",
        req.status
    );
}

/// BUG-1560: the stale-review-flip sweep excluded Draft at its candidate
/// selection (`collect_stale_review_story_flips`) and its re-check
/// (`apply_stale_review_flip`) for the same unexamined reason BUG-1543 fixed
/// in the sibling stranded-review-PR sweep. Unlike that sibling, this sweep
/// only ever considers a PR whose merge commit was already found in the
/// local git log (`pr_to_sha`) — a "stale-review-flip" candidate is, by
/// construction, always against a CONFIRMED-merged PR; the "is it still
/// open?" ambiguity belongs entirely to the forge-lookup (stranded) sweep,
/// which is why this sweep needs no forge mock to test. A Draft review
/// story here means the review-story spec's own tracking record never even
/// reached Approved before the code it tracks landed — the same
/// "review lifecycle never finished" fact the Approved/InProgress cases
/// already flip on, just caught one stage earlier. That reasoning
/// transfers directly, so this flips Draft too, decided rather than left
/// excluded by omission.
// trace:BUG-1560 | ai:claude
#[test]
fn auto_bump_completes_draft_review_story_on_self_merge() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_review_story_at(
        &store_path,
        "STORY-9802",
        83,
        "self-merged while draft",
        "draft",
    );

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "feat: ship work (#83)"]);
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "a Draft review story whose PR merged should auto-complete like its \
         Approved/InProgress siblings, was {:?}",
        req.status
    );
    assert_eq!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref()),
        Some(merge_sha.as_str()),
    );
    assert!(
        req.comments
            .iter()
            .any(|c| c.content.contains("without a reviewer session")),
        "an audit comment naming the skipped reviewer session should be recorded"
    );
}

/// BUG-1560 opposite-direction falsifier: a Draft review story whose PR has
/// NOT merged must be left untouched, mirroring
/// `auto_bump_leaves_approved_review_story_alone_without_merge`. Without
/// this, a sweep that flipped Draft unconditionally would satisfy the
/// happy-path test above for the wrong reason — this is the assertion the
/// BUG-1560 spec calls out as the one most people skip.
// trace:BUG-1560 | ai:claude
#[test]
fn auto_bump_leaves_draft_review_story_alone_without_merge() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id =
        seed_review_story_at(&store_path, "STORY-9902", 84, "queued while draft", "draft");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // A commit with NO `(#N)` suffix — the PR has not merged.
    std::fs::write(project_root.join("file.txt"), "wip\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "chore: unrelated work"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Draft),
        "review story stays Draft until its PR merges, was {:?}",
        req.status
    );
}

/// BUG-219 acceptance regression: 4 review stories at Approved (the
/// observed PR-52/53/54/56 case — `--auto-complete` shipped them,
/// the orchestrator failed before spawning a reviewer), all 4 PRs
/// merged, a single `aida pull` flips every one to Completed.
// trace:BUG-219 | ai:claude
#[test]
fn auto_bump_completes_four_approved_review_stories_in_one_pass() {
    let (_tmp, project_root, store_path) = init_test_project();
    let prs: [(u64, &str); 4] = [
        (52, "STORY-9701"),
        (53, "STORY-9702"),
        (54, "STORY-9703"),
        (56, "STORY-9704"),
    ];
    for (pr_n, sid) in prs {
        seed_review_story_at(&store_path, sid, pr_n, "self-merged", "approved");
    }

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // One squash-merge commit per PR landing on the default branch.
    for (pr_n, _) in prs {
        std::fs::write(project_root.join("file.txt"), format!("pr{}\n", pr_n)).unwrap();
        run_git(&project_root, &["add", "file.txt"]);
        run_git(
            &project_root,
            &["commit", "-m", &format!("feat: batch work (#{})", pr_n)],
        );
    }

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    for (pr_n, sid) in prs {
        let req = after.get_requirement_by_spec_id(sid).unwrap();
        assert!(
            matches!(req.status, RequirementStatus::Completed),
            "{} (PR #{}) should auto-complete in the same pass, was {:?}",
            sid,
            pr_n,
            req.status
        );
        assert!(
            req.comments
                .iter()
                .any(|c| c.content.contains("without a reviewer session")),
            "{} should carry the self-merge audit comment",
            sid
        );
    }
}

/// BUG-219: `aida db reconcile-status` — the manual replay tool —
/// also flips an Approved review story whose PR merged, so the
/// safety net covers the same case as the pull-time auto-bump.
// trace:BUG-219 | ai:claude
#[test]
fn reconcile_status_completes_approved_review_story() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_review_story_at(&store_path, "STORY-9951", 71, "self-merged", "approved");

    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "feat: ship work (#71)"]);

    let r = handle_db_reconcile_status(&store_path, None, Some(&review_id), false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "reconcile-status should flip an Approved review story whose PR merged, was {:?}",
        req.status
    );
    assert!(
        req.comments
            .iter()
            .any(|c| c.content.contains("without a reviewer session")),
        "reconcile-status should record the audit comment too"
    );
}

/// BUG-1560, third site: `aida db reconcile-status`'s own write loop
/// duplicates `apply_stale_review_flip`'s re-check inline (it doesn't call
/// the shared helper) and had the same Draft exclusion. Fixed alongside the
/// other two sites — a widen-one-site-only fix would leave this path a
/// silent no-op exactly the way BUG-1543's review warned against.
// trace:BUG-1560 | ai:claude
#[test]
fn reconcile_status_completes_draft_review_story() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_review_story_at(
        &store_path,
        "STORY-9952",
        72,
        "self-merged while draft",
        "draft",
    );

    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "feat: ship work (#72)"]);

    let r = handle_db_reconcile_status(&store_path, None, Some(&review_id), false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "reconcile-status should flip a Draft review story whose PR merged, was {:?}",
        req.status
    );
    assert!(
        req.comments
            .iter()
            .any(|c| c.content.contains("without a reviewer session")),
        "reconcile-status should record the audit comment too"
    );
}

/// TASK-1-113: the reconcile-status APPLY path must match `agreed_id`,
/// not just `spec_id`. A node-aware spec stores the canonical id
/// (FR-1-042) but is referenced in commit subjects by its agreed id
/// (FR-42). The candidate/dry-run path uses `get_requirement_by_spec_id`
/// (agreed-aware) and reported "would flip"; the apply write-loop matched
/// only `r.spec_id` and silently skipped every agreed≠canonical spec —
// so dry-run and apply diverged. trace:TASK-1-113 | ai:claude
#[test]
fn reconcile_status_flips_node_aware_spec_by_agreed_id() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_done_spec(&store_path, "FR-1-042");
    {
        // Give it an agreed id distinct from its canonical spec_id.
        let storage = Storage::new(store_path.clone());
        let mut store = storage.load().unwrap();
        let r = store
            .requirements
            .iter_mut()
            .find(|r| r.spec_id.as_deref() == Some("FR-1-042"))
            .unwrap();
        r.agreed_id = Some("FR-42".to_string());
        storage.save(&store).unwrap();
    }

    // A commit references the spec by its AGREED id.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "feat: implement thing (FR-42)"],
    );

    let r = handle_db_reconcile_status(&store_path, None, None, false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id("FR-42").unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "reconcile-status must flip a node-aware spec matched by agreed_id \
             (FR-42 → FR-1-042); was {:?}",
        req.status
    );
}

/// BUG-94 acceptance check: `aida db sync --pull` calls
/// `auto_bump_done_to_completed` with `pre_sha = None`. The helper's
/// HEAD~50 fallback range must catch any spec-referencing commit
/// that landed on the code branch (typically from a separate
/// `git pull` the user ran before this command). Verifies the
/// "scan range collapses to empty" claim is fixed/non-reproducible:
/// with the fallback range, the bump still fires.
// trace:BUG-94 | ai:claude
#[test]
fn auto_bump_with_none_pre_sha_uses_head_50_fallback() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9201");

    // Simulate a teammate's merge landing on the default branch.
    // The user has separately `git pull`'d, so the merge is in the
    // local code-branch history. They now run `aida db sync --pull`,
    // which calls auto_bump with pre_sha = None.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            &format!("feat: teammate merge ({})", spec_id),
        ],
    );

    let storage = Storage::new(store_path.clone());
    let flips = auto_bump_done_to_completed(&project_root, &store_path, None, &storage).unwrap();

    assert!(
        has_flip(&flips, &spec_id),
        "BUG-94: HEAD~50 fallback should catch the merge, got: {:?}",
        flips
    );
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "spec should be Completed after fallback-range bump, was {:?}",
        req.status
    );
}

/// BUG-102: when no `(#N)` suffix is present in any subject, review
/// stories stay untouched (no false-positives from PR-numbered titles
/// that happen to match an unrelated number elsewhere in the repo).
// trace:BUG-102 | ai:claude
#[test]
fn auto_bump_leaves_review_story_alone_without_pr_suffix() {
    let (_tmp, project_root, store_path) = init_test_project();
    let review_id = seed_done_review_story(&store_path, "STORY-9102", 99, "nothing should fire");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // Subject has spec parens but no (#N) trailer (e.g. direct push,
    // not a squash-merge). Review story must NOT flip.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "chore: direct push (TASK-1)"],
    );

    let storage = Storage::new(store_path.clone());
    let _ =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&review_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Done),
        "review story should still be Done, was {:?}",
        req.status
    );
}

/// TASK-226: reconcile-status replays the same scan as the pull-time
/// auto-bump but over a wider, user-bounded range. Verifies the
/// recovery path for a spec whose YAML was unreadable at pull time:
/// the merge commit is already on local main (so pull's scan window
/// has moved past it), but reconcile-status still finds and flips it.
// trace:TASK-226 | ai:claude
#[test]
fn reconcile_status_replays_missed_bump() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9601");

    // Land a commit referencing the spec on main. Imagine pull-time
    // auto-bump missed it because the YAML was unreadable.
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: x ({})", spec_id)],
    );

    let r = handle_db_reconcile_status(&store_path, None, None, false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "spec should be Completed after reconcile, was {:?}",
        req.status
    );
    let info = req.implementation_info.as_ref().expect("info populated");
    assert!(info.completed_at.is_some());
    assert!(info.completion_sha.is_some());
    assert!(crate::events::read_all(&project_root).iter().any(|event| {
        event.spec.as_deref() == Some(spec_id.as_str())
            && matches!(
                &event.kind,
                crate::events::EventKind::SpecCompleted { closed_by, .. }
                    if closed_by == "reconcile-status"
            )
    }));
}

/// BUG-418: when a spec's referencing commit IS on the default branch but
/// the spec is already `Completed` (a prior reconcile/pull graduated it),
/// the no-flip message must say "already Completed — nothing to do", NOT
/// the misleading "no commit references it" text that reads as a failed
/// recovery. The store state is correctly untouched either way; this
// guards the OUTPUT, which is the whole of the bug. trace:BUG-418
#[test]
fn reconcile_status_already_completed_says_so_not_no_match() {
    // --spec form: a referencing commit landed, spec already Completed.
    let terminal = vec![("SPIKE-46".to_string(), RequirementStatus::Completed)];
    let msg = reconcile_no_flip_message(Some("SPIKE-46"), &terminal);
    assert!(
        msg.contains("already Completed"),
        "should name the already-Completed state, got: {msg}"
    );
    assert!(
        !msg.contains("no commit"),
        "must NOT claim no commit references it — that's the misleading \
             BUG-418 output. got: {msg}"
    );

    // Full-scan form (no --spec): same disambiguation.
    let msg_all = reconcile_no_flip_message(None, &terminal);
    assert!(
        msg_all.contains("already Completed"),
        "full-scan no-flip should still surface already-Completed, got: {msg_all}"
    );

    // Genuine no-match (nothing terminal, nothing flipped): keep the old
    // guidance so we don't paper over a real "nothing referenced it" case.
    let msg_none = reconcile_no_flip_message(Some("STORY-9999"), &[]);
    assert!(
        msg_none.contains("No eligible flips"),
        "true no-match must keep the no-eligible-flips guidance, got: {msg_none}"
    );
}

/// BUG-418 (end-to-end): drive `handle_db_reconcile_status` against a spec
/// already `Completed` whose merge commit references it; the run must
/// succeed (no error, no state change) — the regression is in the message
// path, exercised by the unit test above. trace:BUG-418
#[test]
fn reconcile_status_completed_spec_with_ref_is_noop_ok() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "SPIKE-9646", "Completed");

    std::fs::write(project_root.join("done.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "done.txt"]);
    run_git(&project_root, &["commit", "-m", "feat: ship (SPIKE-9646)"]);

    let r = handle_db_reconcile_status(&store_path, None, Some("SPIKE-9646"), false);
    assert!(
        r.is_ok(),
        "reconcile of already-Completed spec failed: {:?}",
        r.err()
    );

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id("SPIKE-9646").unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Completed),
        "spec should stay Completed, was {:?}",
        req.status
    );
}

/// BUG-328: `aida db reconcile-status` uses the same expanded direct
/// candidate rules as pull-time auto-bump.
// trace:BUG-328 | ai:codex
#[test]
fn reconcile_status_eligibility_matrix_for_direct_subject_refs() {
    // BUG-1506: Draft no longer stays put — it lands at Done, the mirror
    // image of the already-triaged states landing at Completed. The
    // un-triaged signal (BUG-328) is preserved by NOT jumping straight to
    // Completed, but a landed commit can no longer strand a Draft spec
    // reading as unstarted backlog forever.
    let cases = [
        ("STORY-9611", "Approved", "Completed"),
        ("STORY-9612", "Planned", "Completed"),
        ("STORY-9613", "In Progress", "Completed"),
        ("STORY-9614", "Done", "Completed"),
        ("STORY-9615", "Draft", "Done"),
        ("STORY-9616", "Completed", "Completed"),
        ("STORY-9617", "Rejected", "Rejected"),
    ];
    for (spec_id, status, expected_status) in cases {
        let (_tmp, project_root, store_path) = init_test_project();
        seed_spec_at(&store_path, spec_id, status);

        std::fs::write(project_root.join("file.txt"), format!("land {spec_id}\n")).unwrap();
        run_git(&project_root, &["add", "file.txt"]);
        run_git(
            &project_root,
            &["commit", "-m", &format!("feat: reconcile ({})", spec_id)],
        );

        handle_db_reconcile_status(&store_path, None, Some(spec_id), false).unwrap();

        let storage = Storage::new(store_path.clone());
        let after = storage.load().unwrap();
        let req = after.get_requirement_by_spec_id(spec_id).unwrap();
        assert_eq!(
            req.status.to_string(),
            expected_status,
            "{} should land at {}, was {:?}",
            status,
            expected_status,
            req.status
        );
        if expected_status == "Completed" && status != "Completed" {
            assert!(
                req.implementation_info
                    .as_ref()
                    .and_then(|i| i.completion_sha.as_deref())
                    .is_some(),
                "{} should stamp completion_sha",
                status
            );
        }
    }
}

/// BUG-1506: a spec at Draft whose trailered commit is already on the
/// default branch is detected and lands at Done (not left at Draft, not
/// jumped straight to Completed); one whose trailered commit exists only on
/// an unmerged branch is untouched.
// trace:BUG-1506 | ai:claude
#[test]
fn reconcile_status_lands_draft_at_done_only_when_commit_is_on_default_branch() {
    let (_tmp, project_root, store_path) = init_test_project();
    let landed = "STORY-9701";
    let unmerged = "STORY-9702";
    seed_spec_at(&store_path, landed, "Draft");
    seed_spec_at(&store_path, unmerged, "Draft");

    // `landed`'s trailered commit reaches the default branch.
    std::fs::write(project_root.join("landed.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "landed.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: ship ({})", landed)],
    );

    // `unmerged`'s trailered commit exists only on a side branch that never
    // reaches the default branch — reconcile-status only scans HEAD's log.
    run_git(&project_root, &["checkout", "-b", "side/unmerged"]);
    std::fs::write(project_root.join("unmerged.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "unmerged.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: wip ({})", unmerged)],
    );
    run_git(&project_root, &["checkout", "main"]);

    let r = handle_db_reconcile_status(&store_path, None, None, false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();

    let landed_req = after.get_requirement_by_spec_id(landed).unwrap();
    assert!(
        matches!(landed_req.status, RequirementStatus::Done),
        "{} (commit on default branch) should be detected and land at Done, was {:?}",
        landed,
        landed_req.status
    );

    let unmerged_req = after.get_requirement_by_spec_id(unmerged).unwrap();
    assert!(
        matches!(unmerged_req.status, RequirementStatus::Draft),
        "{} (commit only on an unmerged branch) must stay Draft, was {:?}",
        unmerged,
        unmerged_req.status
    );
}

/// BUG-1506: the Draft→Done landing bump is restricted to WORK types
/// (functional/non-functional/system/user/change-request/bug/story/task/
/// spike). A Draft ADR (`decision`) merely referenced by a trailered commit
/// — e.g. the commit that implements the decision, not the decision record
/// itself — must NOT be silently landed at Done: an ADR has its own
/// proposed/accepted/superseded lifecycle, not a "shipped" one. A Draft
/// `task` referenced the same way DOES land, exercising the positive case
/// with an identical commit shape so the only variable is the type.
// trace:BUG-1506 | ai:claude
#[test]
fn reconcile_status_draft_landing_excludes_non_work_types() {
    let (_tmp, project_root, store_path) = init_test_project();
    let adr = "ADR-9710";
    let task = "TASK-9711";
    seed_spec_at_typed(&store_path, adr, "Draft", RequirementType::Decision);
    seed_spec_at_typed(&store_path, task, "Draft", RequirementType::Task);

    std::fs::write(project_root.join("adr.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "adr.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("docs: record decision ({})", adr)],
    );
    std::fs::write(project_root.join("task.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "task.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: ship ({})", task)],
    );

    let r = handle_db_reconcile_status(&store_path, None, None, false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();

    let adr_req = after.get_requirement_by_spec_id(adr).unwrap();
    assert!(
        matches!(adr_req.status, RequirementStatus::Draft),
        "{} (a Decision/ADR, not a work type) must stay Draft, was {:?}",
        adr,
        adr_req.status
    );

    let task_req = after.get_requirement_by_spec_id(task).unwrap();
    assert!(
        matches!(task_req.status, RequirementStatus::Done),
        "{} (a work type) should land at Done, was {:?}",
        task,
        task_req.status
    );
}

/// TASK-1446: a spec deliberately reopened to Draft after its trailered
/// commit already landed must NOT be flipped right back to Done by a later
/// reconcile/pull replay that still sees the SAME old commit in its scan
/// window (`pre_sha=None`'s `--max-count=N HEAD` can't form an exclusive
/// range, so a wide replay does too). A genuinely NEW commit landing AFTER
/// the reopen is fresh evidence and still lands the spec at Done.
// trace:TASK-1446 | ai:claude
#[test]
fn reconcile_status_reopen_guard_blocks_same_commit_but_not_a_new_one() {
    let (_tmp, project_root, store_path) = init_test_project();
    let stale = "STORY-9720";
    let fresh = "STORY-9721";

    // `stale`: one trailered commit lands, then the spec is reopened to
    // Draft with the reopen marker pinned at that SAME commit.
    std::fs::write(project_root.join("stale.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "stale.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: ship ({})", stale)],
    );
    let stale_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    seed_draft_reopened_at(&store_path, stale, &stale_sha);

    // `fresh`: landed and reopened the same way, but a SECOND, NEWER commit
    // referencing it lands after the reopen.
    std::fs::write(project_root.join("fresh1.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "fresh1.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: ship ({})", fresh)],
    );
    let fresh_reopen_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    seed_draft_reopened_at(&store_path, fresh, &fresh_reopen_sha);
    std::fs::write(project_root.join("fresh2.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "fresh2.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("fix: follow-up ({})", fresh)],
    );

    let r = handle_db_reconcile_status(&store_path, None, None, false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();

    let stale_req = after.get_requirement_by_spec_id(stale).unwrap();
    assert!(
        matches!(stale_req.status, RequirementStatus::Draft),
        "{} (reopened, same commit re-scanned) must stay Draft, was {:?}",
        stale,
        stale_req.status
    );

    let fresh_req = after.get_requirement_by_spec_id(fresh).unwrap();
    assert!(
        matches!(fresh_req.status, RequirementStatus::Done),
        "{} (a genuinely NEW commit landed after the reopen) should land at Done, was {:?}",
        fresh,
        fresh_req.status
    );
}

/// TASK-1446: same reopen guard, exercised through the live pull-time
/// scanner (`auto_bump_done_to_completed`, `pre_sha=None` fallback window)
/// rather than the manual `reconcile-status` replay — the guard lives in the
/// shared `collect_draft_landed_candidates` helper both call, so it must
/// hold on both call sites.
// trace:TASK-1446 | ai:claude
#[test]
fn auto_bump_reopen_guard_holds_with_none_pre_sha() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec = "STORY-9722";

    std::fs::write(project_root.join("landed.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "landed.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: ship ({})", spec)],
    );
    let reopen_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    seed_draft_reopened_at(&store_path, spec, &reopen_sha);

    let storage = Storage::new(&store_path);
    let flips = auto_bump_done_to_completed(&project_root, &store_path, None, &storage).unwrap();
    assert!(
        flips.is_empty(),
        "a reopened Draft must not produce a Completed flip candidate: {flips:?}"
    );
    let req = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id(spec)
        .unwrap()
        .clone();
    assert_eq!(
        req.status,
        RequirementStatus::Draft,
        "the reopened spec must stay Draft on a pre_sha=None replay of the same commit"
    );
}

/// TASK-1446 (BUG-1506 AC3): pure arithmetic for the reconcile-status
/// sweep's "pre-Done specs with a merged trailer" summary count. Draft +
/// stale-review-story flips always count; eligible `flips` only count when
/// their prior status was strictly before Done (Approved/Planned/InProgress)
/// — `Done`/`NeedsAttention` priors are excluded because they aren't
/// "pre-Done".
// trace:TASK-1446 | ai:claude
#[test]
fn count_pre_done_merged_counts_only_strictly_pre_done_priors() {
    let priors = vec![
        RequirementStatus::Approved,
        RequirementStatus::Planned,
        RequirementStatus::InProgress,
        RequirementStatus::Done,
        RequirementStatus::NeedsAttention,
    ];
    // 2 draft_landed + 1 stale_review_flip + 3 pre-Done priors (Done and
    // NeedsAttention excluded) = 6.
    assert_eq!(
        count_pre_done_merged(2, 1, priors.into_iter()),
        6,
        "Done/NeedsAttention priors must not count as pre-Done"
    );
    assert_eq!(
        count_pre_done_merged(0, 0, std::iter::empty()),
        0,
        "nothing pre-Done in the window sums to zero"
    );
}

/// TASK-226: --dry-run reports the planned flips without writing.
// trace:TASK-226 | ai:claude
#[test]
fn reconcile_status_dry_run_does_not_write() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9602");

    std::fs::write(project_root.join("f.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "f.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: y ({})", spec_id)],
    );

    let r = handle_db_reconcile_status(&store_path, None, None, true);
    assert!(r.is_ok(), "dry-run failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(
        matches!(req.status, RequirementStatus::Done),
        "spec should still be Done after dry-run, was {:?}",
        req.status
    );
}

/// TASK-226: --spec narrows the candidate set to a single requirement.
/// Other Done specs (with referencing commits) stay untouched.
// trace:TASK-226 | ai:claude
#[test]
fn reconcile_status_spec_filter_narrows_candidates() {
    let (_tmp, project_root, store_path) = init_test_project();
    let target = seed_done_spec(&store_path, "STORY-9603");
    let bystander = seed_done_spec(&store_path, "STORY-9604");

    // Both specs have referencing commits.
    std::fs::write(project_root.join("a.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "a.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: a ({})", target)],
    );
    std::fs::write(project_root.join("b.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "b.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: b ({})", bystander)],
    );

    // Narrow to just `target` — bystander must NOT flip.
    let r = handle_db_reconcile_status(&store_path, None, Some(&target), false);
    assert!(r.is_ok(), "reconcile failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let target_req = after.get_requirement_by_spec_id(&target).unwrap();
    let bystander_req = after.get_requirement_by_spec_id(&bystander).unwrap();
    assert!(matches!(target_req.status, RequirementStatus::Completed));
    assert!(
        matches!(bystander_req.status, RequirementStatus::Done),
        "bystander should still be Done, was {:?}",
        bystander_req.status
    );
}

/// TASK-226: a spec already at Completed is a no-op (no double-write,
/// no error). This is the idempotency contract — running the
// command twice in a row should be safe. trace:TASK-226 | ai:claude
#[test]
fn reconcile_status_idempotent_on_completed_specs() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "STORY-9605");
    std::fs::write(project_root.join("f.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "f.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", &format!("feat: z ({})", spec_id)],
    );

    // First run flips.
    handle_db_reconcile_status(&store_path, None, None, false).unwrap();
    // Second run should be a clean no-op (the spec is now Completed).
    let r = handle_db_reconcile_status(&store_path, None, None, false);
    assert!(r.is_ok(), "second reconcile failed: {:?}", r.err());

    let storage = Storage::new(store_path.clone());
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert!(matches!(req.status, RequirementStatus::Completed));
}

/// TASK-226: refuses to run on a non-default branch — same guard as
/// the pull-time auto-bump, since the scan window only makes sense
// for default-branch history. trace:TASK-226 | ai:claude
#[test]
fn reconcile_status_refuses_non_default_branch() {
    let (_tmp, project_root, store_path) = init_test_project();
    let _ = seed_done_spec(&store_path, "STORY-9606");
    run_git(&project_root, &["checkout", "-b", "feature/x"]);
    let r = handle_db_reconcile_status(&store_path, None, None, false);
    assert!(r.is_err(), "expected error on feature branch, got Ok");
}

// ────────────────────────────────────────────────────────────────────
// TASK-1161: on a git-canonical store, the auto-bump writes each
// bumped spec as its OWN targeted commit (subject `update SPEC-ID`)
// via the BUG-634 targeted path — no bulk "chore: update N
// requirements" full-store commit.
// ────────────────────────────────────────────────────────────────────

/// Build a temp project whose store is a git-canonical DIRECTORY
/// (its own git repo), mirroring the distributed `.aida-store/`
/// layout, instead of the YAML file the other tests use.
/// Returns `(temp_dir_guard, project_root, store_dir)`.
// trace:TASK-1161 | ai:claude
fn init_git_canonical_test_project() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf)
{
    let tmp = tempfile::TempDir::new().unwrap();
    let project_root = tmp.path().to_path_buf();

    // Code repo init + identity + an initial commit so HEAD resolves.
    run_git(&project_root, &["init", "--initial-branch=main", "--quiet"]);
    run_git(&project_root, &["config", "user.email", "test@example.com"]);
    run_git(&project_root, &["config", "user.name", "Test"]);
    std::fs::write(project_root.join("README.md"), "init\n").unwrap();
    run_git(&project_root, &["add", "README.md"]);
    run_git(&project_root, &["commit", "-m", "chore: init"]);

    // Store dir as its own git repo (the orphan-branch worktree shape).
    let store_dir = project_root.join(".aida-store");
    std::fs::create_dir_all(&store_dir).unwrap();
    run_git(
        &store_dir,
        &["init", "--initial-branch=aida-store", "--quiet"],
    );
    run_git(&store_dir, &["config", "user.email", "test@example.com"]);
    run_git(&store_dir, &["config", "user.name", "Test"]);

    (tmp, project_root, store_dir)
}

// TASK-1161: two Done specs land via commits on the default branch; the
// auto-bump against a git-canonical store must produce one `update SPEC-ID`
// commit per bumped spec in the store repo and NO bulk
// "chore: update N requirements" commit. trace:TASK-1161 | ai:claude
#[test]
fn auto_bump_git_canonical_store_writes_targeted_commits_per_spec() {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();

    // Seed two Done specs straight into the git-canonical store.
    let backend = crate::test_env::home_fixture_backend(&store_dir).unwrap();
    let mut store = aida_core::RequirementsStore::default();
    for spec_id in ["STORY-9701", "STORY-9702"] {
        let mut req = aida_core::Requirement::new(format!("test-{}", spec_id), String::new());
        req.spec_id = Some(spec_id.to_string());
        req.set_status_from_str("Done");
        store.requirements.push(req);
    }
    backend.save(&store).unwrap();
    let seed_head = run_git(&store_dir, &["rev-parse", "HEAD"]);

    // Land one code commit per spec on the default branch.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    for (file, spec_id) in [("a.txt", "STORY-9701"), ("b.txt", "STORY-9702")] {
        std::fs::write(project_root.join(file), "land\n").unwrap();
        run_git(&project_root, &["add", file]);
        run_git(
            &project_root,
            &["commit", "-m", &format!("feat: land ({})", spec_id)],
        );
    }

    let storage = Storage::new(store_dir.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_dir, Some(&pre_sha), &storage).unwrap();
    assert_eq!(flips.len(), 2, "both specs should flip: {:?}", flips);

    // Both flipped to Completed on disk.
    let after = storage.load().unwrap();
    for spec_id in ["STORY-9701", "STORY-9702"] {
        let req = after.get_requirement_by_spec_id(spec_id).unwrap();
        assert!(
            matches!(req.status, RequirementStatus::Completed),
            "{} should be Completed, was {:?}",
            spec_id,
            req.status
        );
    }

    // The store repo gained one targeted commit PER bumped spec — subject
    // `update SPEC-ID` — and no bulk chore commit.
    let new_subjects = run_git(
        &store_dir,
        &["log", "--format=%s", &format!("{}..HEAD", seed_head)],
    );
    let subjects: Vec<&str> = new_subjects.lines().collect();
    assert!(
        subjects.contains(&"update STORY-9701"),
        "expected `update STORY-9701` commit, got: {:?}",
        subjects
    );
    assert!(
        subjects.contains(&"update STORY-9702"),
        "expected `update STORY-9702` commit, got: {:?}",
        subjects
    );
    assert!(
        !subjects.iter().any(|s| s.starts_with("chore: update")),
        "no bulk chore commit expected, got: {:?}",
        subjects
    );
}

// BUG-1506: mirror of `auto_bump_git_canonical_store_writes_targeted_commits_per_spec`
// for the Draft→Done landing bump — same targeted-write contract, plus the
// regression this bug was filed over: a spec added to the git-canonical
// store CONCURRENTLY (a drain follow-up, or `aida add` from another
// session) must survive the write. The old `Storage::update_atomically`
// path loaded the whole store, applied the flip, and saved the ENTIRE
// snapshot back — deleting anything on disk that was missing from that
// snapshot, including a spec added by someone else after the load.
// trace:BUG-1506 | ai:claude
#[test]
fn reconcile_status_draft_landing_git_canonical_store_writes_targeted_commits_and_preserves_concurrent_spec(
) {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();

    // Seed a Draft spec straight into the git-canonical store.
    let backend = crate::test_env::home_fixture_backend(&store_dir).unwrap();
    let mut store = aida_core::RequirementsStore::default();
    let mut req = aida_core::Requirement::new("test-STORY-9720".to_string(), String::new());
    req.spec_id = Some("STORY-9720".to_string());
    req.set_status_from_str("Draft");
    store.requirements.push(req);
    backend.save(&store).unwrap();
    let seed_head = run_git(&store_dir, &["rev-parse", "HEAD"]);

    // Land the trailered commit on the default branch.
    std::fs::write(project_root.join("land.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "land.txt"]);
    run_git(&project_root, &["commit", "-m", "feat: land (STORY-9720)"]);

    // Simulate a concurrent write: a brand-new spec appears in the store
    // that the auto-bump never loaded a full in-memory snapshot of.
    let mut concurrent_req =
        aida_core::Requirement::new("test-STORY-9721".to_string(), String::new());
    concurrent_req.spec_id = Some("STORY-9721".to_string());
    concurrent_req.set_status_from_str("Draft");
    backend.add_requirement(concurrent_req).unwrap();

    let r = handle_db_reconcile_status(&store_dir, None, None, false);
    assert!(r.is_ok(), "reconcile-status failed: {:?}", r.err());

    let storage = Storage::new(store_dir.clone());
    let after = storage.load().unwrap();

    let landed = after.get_requirement_by_spec_id("STORY-9720").unwrap();
    assert!(
        matches!(landed.status, RequirementStatus::Done),
        "STORY-9720 should land at Done, was {:?}",
        landed.status
    );

    // The concurrently-added spec must survive — the whole point of the
    // targeted write.
    let concurrent = after.get_requirement_by_spec_id("STORY-9721");
    assert!(
        concurrent.is_some(),
        "STORY-9721 (added concurrently) must NOT be deleted by the targeted Draft→Done write"
    );
    assert!(matches!(
        concurrent.unwrap().status,
        RequirementStatus::Draft
    ));

    // One targeted `update SPEC-ID` commit, no bulk chore commit.
    let new_subjects = run_git(
        &store_dir,
        &["log", "--format=%s", &format!("{}..HEAD", seed_head)],
    );
    let subjects: Vec<&str> = new_subjects.lines().collect();
    assert!(
        subjects.contains(&"update STORY-9720"),
        "expected `update STORY-9720` commit, got: {:?}",
        subjects
    );
    assert!(
        !subjects.iter().any(|s| s.starts_with("chore: update")),
        "no bulk chore commit expected, got: {:?}",
        subjects
    );
}

/// TASK-1296: writes a fake `gh` binary that answers `gh pr view <N> --json
/// ...` per PR number with the given state (`"MERGED"` / `"CLOSED"` /
/// `"OPEN"`). Used to test the forge fallback that resolves a Review-PR spec
/// whose PR never produced a local merge commit — either because it closed
/// without merging (no merge commit exists at all) or because it merged
/// outside the git-log scan window.
fn write_fake_gh_for_pr_states(
    root: &std::path::Path,
    states: &[(u64, &str)],
) -> std::path::PathBuf {
    // trace:STORY-2401 | ai:codex — real, independent local base evidence.
    // No network: the fake forge and the Git origin are separate ports.
    let merged_head = run_git(root, &["rev-parse", "main"]).trim().to_string();
    let empty_tree = run_git(root, &["mktree"]).trim().to_string();
    let unmerged_head = run_git(
        root,
        &[
            "commit-tree",
            &empty_tree,
            "-p",
            &merged_head,
            "-m",
            "unmerged candidate",
        ],
    )
    .trim()
    .to_string();
    run_git(
        root,
        &["remote", "set-url", "origin", root.to_str().unwrap()],
    );
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    #[cfg(windows)]
    {
        let mut script = String::from("@echo off\r\n");
        for (pr, state) in states {
            let head = if *state == "MERGED" {
                &merged_head
            } else {
                &unmerged_head
            };
            script.push_str(&format!(
                "if \"%3\"==\"{pr}\" (echo {{\"state\": \"{state}\", \"title\": \"t\", \"mergedAt\": null, \"baseRefName\": \"main\", \"headRefName\": \"b\", \"headRefOid\": \"{head}\", \"isCrossRepository\": false, \"headRepository\": null, \"isDraft\": false}}& exit /b 0)\r\n"
            ));
        }
        script.push_str("exit /b 1\r\n");
        let path = root.join("gh.cmd");
        std::fs::write(&path, script).unwrap();
        return path;
    }

    #[cfg(not(windows))]
    {
        let mut script = String::from("#!/usr/bin/env bash\ncase \"${3:-}\" in\n");
        for (pr, state) in states {
            let head = if *state == "MERGED" {
                &merged_head
            } else {
                &unmerged_head
            };
            script.push_str(&format!(
                "  {pr})\n    cat <<JSON\n\
             {{\"state\": \"{state}\", \"title\": \"t\", \"mergedAt\": null, \
             \"baseRefName\": \"main\", \"headRefName\": \"b\", \"headRefOid\": \"{head}\", \
             \"isCrossRepository\": false, \"headRepository\": null, \"isDraft\": false}}\n\
             JSON\n    exit 0\n    ;;\n"
            ));
        }
        script.push_str("  *)\n    exit 1\n    ;;\nesac\n");
        let path = root.join("gh");
        #[cfg(unix)]
        crate::test_exec::write_executable(&path, &script);
        #[cfg(not(unix))]
        std::fs::write(&path, script).unwrap();
        path
    }
}

// trace:BUG-1432 | ai:codex
#[test]
fn story_2401_stranded_review_pr_forge_failure_is_preserved_for_reporting() {
    // The timing artifact for run 42224787380 measured 15.59s here. Exercise
    // every retry without real transport sleeps. trace:STORY-2401 | ai:codex

    let (_tmp, project_root, store_path) = init_test_project();
    run_git(
        &project_root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();
    std::fs::write(
        project_root.join(".aida/config.toml"),
        "[orchestrator]\nretry_base_delay_ms = 0\n",
    )
    .unwrap();
    seed_review_story_at(&store_path, "STORY-1432", 1432, "lookup fails", "approved");
    let missing_gh = project_root.join("missing-gh");
    let _env = crate::test_env::EnvVarsGuard::set(&[(
        "AIDA_TEST_GH_BINARY",
        missing_gh.to_str().unwrap(),
    )]);

    let storage = Storage::new(store_path);
    let before = storage.load().unwrap();
    let (resolutions, failures) = collect_stranded_review_pr_resolutions(
        &before,
        &std::collections::BTreeMap::new(),
        &project_root,
    );

    assert!(resolutions.is_empty());
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].spec_id, "STORY-1432");
    assert_eq!(failures[0].pr_n, 1432);
    assert!(!failures[0].reason.is_empty());
    let warning = stranded_review_pr_lookup_failure_message(&failures).unwrap();
    assert!(warning.contains("skipped 1 spec"), "{warning}");
    assert!(warning.contains("STORY-1432 (PR #1432)"), "{warning}");
    assert!(warning.contains(&failures[0].reason), "{warning}");
    assert!(matches!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("STORY-1432")
            .unwrap()
            .status,
        RequirementStatus::Approved
    ));
}

/// TASK-1296: a "Review PR-N" spec's own PR reaching a terminal state
/// resolves the spec even when the git-log scan finds no evidence for it at
/// all — a PR closed WITHOUT merging never produces a merge commit, so the
/// forge is the only source of truth; a PR that merged outside the scan
/// window is covered the same way. Regression fixture: the six real specs
/// found stranded Approved on 2026-09-19 — STORY-1234 (PR 1952, closed
/// unmerged → Rejected) and STORY-1238/1240/1343/1344/1345 (PRs
/// 1949/1957/1964/1956/1965, all merged → Completed). A review spec whose PR
/// is still open (STORY-9999 here) is left untouched.
// trace:TASK-1296 | ai:claude
#[test]
fn story_2401_auto_bump_resolves_stranded_review_pr_specs_via_confirmed_forge_lookup() {
    let (_tmp, project_root, store_path) = init_test_project();
    // A GitHub origin so `resolve_forge_kind` routes the lookup through `gh`
    // rather than degrading to the network-free pure-git forge.
    run_git(
        &project_root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );

    seed_review_story_at(
        &store_path,
        "STORY-1234",
        1952,
        "closed without merging",
        "approved",
    );
    seed_review_story_at(&store_path, "STORY-1238", 1949, "merged", "approved");
    seed_review_story_at(&store_path, "STORY-1240", 1957, "merged", "in-progress");
    seed_review_story_at(&store_path, "STORY-1343", 1964, "merged", "approved");
    seed_review_story_at(&store_path, "STORY-1344", 1956, "merged", "approved");
    seed_review_story_at(&store_path, "STORY-1345", 1965, "merged", "approved");
    seed_review_story_at(&store_path, "STORY-9999", 1970, "still open", "approved");

    let fake_gh = write_fake_gh_for_pr_states(
        &project_root,
        &[
            (1952, "CLOSED"),
            (1949, "MERGED"),
            (1957, "MERGED"),
            (1964, "MERGED"),
            (1956, "MERGED"),
            (1965, "MERGED"),
            (1970, "OPEN"),
        ],
    );
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap())]);

    // No commit references any of these PRs — the git-log scan alone finds
    // nothing, so this fixture only resolves if the forge fallback runs.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("unrelated.txt"), "noop\n").unwrap();
    run_git(&project_root, &["add", "unrelated.txt"]);
    run_git(&project_root, &["commit", "-m", "chore: unrelated work"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();

    let rejected = after.get_requirement_by_spec_id("STORY-1234").unwrap();
    assert!(
        matches!(rejected.status, RequirementStatus::Rejected),
        "PR closed without merging should reject the review spec, was {:?}",
        rejected.status
    );
    assert!(
        rejected
            .comments
            .iter()
            .any(|c| c.content.contains("1952") && c.content.contains("without merging")),
        "expected an audit comment naming PR #1952, got: {:?}",
        rejected.comments
    );

    for (spec_id, pr) in [
        ("STORY-1238", 1949),
        ("STORY-1240", 1957),
        ("STORY-1343", 1964),
        ("STORY-1344", 1956),
        ("STORY-1345", 1965),
    ] {
        let req = after.get_requirement_by_spec_id(spec_id).unwrap();
        assert!(
            matches!(req.status, RequirementStatus::Completed),
            "{} (PR {}) should auto-complete via the forge fallback, was {:?}",
            spec_id,
            pr,
            req.status
        );
    }

    let still_open = after.get_requirement_by_spec_id("STORY-9999").unwrap();
    assert!(
        matches!(still_open.status, RequirementStatus::Approved),
        "a review spec whose PR is still open must be untouched, was {:?}",
        still_open.status
    );
}

/// BUG-1543: the stranded Review-PR sweep's status filter excluded Draft,
/// so a review story left Draft by a failed queueing step (BUG-1230 records
/// that exact failure shape) was never resolved against its own terminal
/// PR — even though Draft-and-stranded is precisely the case the sweep
/// exists to clean up. Regression fixture: STORY-1362, the single Draft
/// "Review PR-N" spec found stranded against a MERGED PR while its five
/// Approved siblings resolved normally.
///
/// Covers both directions: a Draft review story whose PR is terminal MUST
/// resolve (merged → Completed, closed-unmerged → Rejected), and a Draft
/// review story whose PR is still OPEN must NOT resolve — a sweep that
/// can't tell "terminal" from "open" is exactly as broken as one that
/// skips Draft outright. An Approved case rides along as a non-regression
/// control.
// trace:BUG-1543 | ai:claude
#[test]
fn auto_bump_resolves_draft_stranded_review_pr_specs() {
    let (_tmp, project_root, store_path) = init_test_project();
    run_git(
        &project_root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );

    // STORY-1362 shape: left Draft by a failed queueing step, PR already merged.
    seed_review_story_at(
        &store_path,
        "STORY-1362",
        1986,
        "merged while draft",
        "draft",
    );
    // Draft + closed-without-merging: must reject too, not just merged.
    seed_review_story_at(
        &store_path,
        "STORY-1363",
        1987,
        "closed while draft",
        "draft",
    );
    // Draft + still open: must NOT resolve — the opposite-direction falsifier.
    seed_review_story_at(
        &store_path,
        "STORY-1364",
        1988,
        "still open, draft",
        "draft",
    );
    // Approved control, unchanged behavior from TASK-1296.
    seed_review_story_at(
        &store_path,
        "STORY-1365",
        1989,
        "merged, approved",
        "approved",
    );

    let fake_gh = write_fake_gh_for_pr_states(
        &project_root,
        &[
            (1986, "MERGED"),
            (1987, "CLOSED"),
            (1988, "OPEN"),
            (1989, "MERGED"),
        ],
    );
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap())]);

    // No commit references any of these PRs — only the forge fallback can resolve them.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("unrelated.txt"), "noop\n").unwrap();
    run_git(&project_root, &["add", "unrelated.txt"]);
    run_git(&project_root, &["commit", "-m", "chore: unrelated work"]);

    let storage = Storage::new(store_path.clone());
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();

    let after = storage.load().unwrap();

    let merged_draft = after.get_requirement_by_spec_id("STORY-1362").unwrap();
    assert!(
        matches!(merged_draft.status, RequirementStatus::Completed),
        "a Draft review story against a MERGED PR must auto-complete, was {:?}",
        merged_draft.status
    );

    let closed_draft = after.get_requirement_by_spec_id("STORY-1363").unwrap();
    assert!(
        matches!(closed_draft.status, RequirementStatus::Rejected),
        "a Draft review story against a CLOSED-unmerged PR must auto-reject, was {:?}",
        closed_draft.status
    );

    let open_draft = after.get_requirement_by_spec_id("STORY-1364").unwrap();
    assert!(
        matches!(open_draft.status, RequirementStatus::Draft),
        "a Draft review story against a still-OPEN PR must be left untouched, was {:?}",
        open_draft.status
    );

    let approved_control = after.get_requirement_by_spec_id("STORY-1365").unwrap();
    assert!(
        matches!(approved_control.status, RequirementStatus::Completed),
        "the pre-existing Approved case must keep resolving (no regression), was {:?}",
        approved_control.status
    );
}

/// BUG-1286 F1: `emit_spec_completed` had exactly TWO call sites — auto-bump and
/// reconcile-status — while THREE other paths reached `Completed` and emitted
/// nothing: `aida done`, the queue's completion path, and
/// `aida edit --status completed`. A consumer reading the event stream therefore
/// saw terminality for merge-driven completions only, which is precisely the
/// under-reporting this spec exists to remove.
///
/// This drives the real `handle_done_command` rather than the predicate, because
/// the defect was a MISSING CALL: every predicate involved was already correct.
// trace:BUG-1286 | ai:claude
#[test]
fn aida_done_emits_the_ship_record() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_root = tmp.path().to_path_buf();
    let store = project_root.join(".aida-store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();

    let backend = crate::test_env::home_fixture_cached_backend(
        &store,
        &aida_core::CachedGitBackend::default_cache_path(&store),
    )
    .unwrap();
    let mut req = aida_core::Requirement::new("shipped by hand".into(), String::new());
    req.spec_id = Some("BUG-12860".into());
    req.set_status_from_str("Done");
    use aida_core::db::DatabaseBackend;
    backend.add_requirement(req).unwrap();

    let _role = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    handle_done_command("BUG-12860", &backend, &store).expect("aida done must succeed");

    let emitted = crate::events::read_all(&project_root);
    assert!(
        emitted.iter().any(|event| {
            event.spec.as_deref() == Some("BUG-12860")
                && matches!(
                    &event.kind,
                    crate::events::EventKind::SpecCompleted { closed_by, .. }
                        if closed_by == "done"
                )
        }),
        "`aida done` is an into-Completed transition and must emit SpecCompleted; got {:?}",
        emitted.iter().map(|e| e.kind.name()).collect::<Vec<_>>()
    );
}

/// BUG-1286 F1, THE PATH THAT CANNOT BE UNIT-TESTED, pinned as such.
///
/// `aida queue`'s Close action reaches `Completed` through `advance_dispatch`
/// and now emits the ship record — but the arm is gated on
/// `IsTerminal::is_terminal(stdin)` and falls to `else { false }` otherwise,
/// because STORY-809 made it operator-confirmed and never silent. So in any
/// test, and in every headless run, the close DOES NOT HAPPEN.
///
/// This asserts that property rather than pretending to cover the emission. The
/// emission on that arm is verified by reading, not by execution, and saying so
/// here is the point: a test that drove it would have to defeat the confirmation
/// gate, and a test that silently passed without reaching it would be worse than
/// none.
// trace:BUG-1286 | ai:claude
#[test]
fn queue_close_is_tty_gated_so_the_emission_is_unreachable_headlessly() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_root = tmp.path().to_path_buf();
    let store = project_root.join(".aida-store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();

    let backend = crate::test_env::home_fixture_cached_backend(
        &store,
        &aida_core::CachedGitBackend::default_cache_path(&store),
    )
    .unwrap();
    let mut req = aida_core::Requirement::new("closed via queue".into(), String::new());
    req.spec_id = Some("BUG-12861".into());
    req.set_status_from_str("Done");
    use aida_core::db::DatabaseBackend;
    backend.add_requirement(req).unwrap();
    drop(backend);

    let _role = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    crate::queue_cmd::advance_dispatch(crate::burndown::AdvanceAction::Close, "BUG-12861", &store)
        .expect("the close call itself must not error");

    let after = crate::test_env::home_fixture_cached_backend(
        &store,
        &aida_core::CachedGitBackend::default_cache_path(&store),
    )
    .unwrap();
    let status = after
        .get_requirement_by_spec_id("BUG-12861")
        .unwrap()
        .unwrap()
        .status;
    assert!(
        matches!(status, aida_core::RequirementStatus::Done),
        "without a TTY the operator-confirmed close must NOT fire; status was {status:?}"
    );
    assert!(
        crate::events::read_all(&project_root).is_empty(),
        "and with no transition there must be no ship record"
    );
}

// ── BUG-1996: queue advance Close completion linkage warning ──────────

// trace:BUG-1996 | ai:antigravity
#[test]
fn queue_advance_close_dispatch_without_shipped_commit_warns() {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();

    let backend = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let mut req = aida_core::Requirement::new("unshipped task".into(), String::new());
    req.spec_id = Some("TASK-19961".into());
    req.req_type = aida_core::RequirementType::Task;
    req.set_status_from_str("Done");
    backend.add_requirement(req).unwrap();
    drop(backend);

    let _role = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    crate::shipped_linkage::take_last_warning();

    crate::queue_cmd::advance_dispatch_close("TASK-19961", &store_dir)
        .expect("the close call itself must not error");

    let warning = crate::shipped_linkage::take_last_warning()
        .expect("warn_if_completed_without_shipped_commit must have been called")
        .expect("unshipped code spec must produce a completion linkage warning");
    assert!(
        warning.contains("TASK-19961"),
        "warning must name TASK-19961:\n{warning}"
    );
    assert!(
        warning.contains("no commit referencing it was found on"),
        "warning must describe missing commit on default branch:\n{warning}"
    );

    let after = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let status = after
        .get_requirement_by_spec_id("TASK-19961")
        .unwrap()
        .unwrap()
        .status;
    assert!(matches!(status, aida_core::RequirementStatus::Completed));
}

// trace:BUG-1996 | ai:antigravity
#[test]
fn queue_advance_close_dispatch_opted_out_does_not_warn() {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();

    let backend = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let mut req = aida_core::Requirement::new("no-code task".into(), String::new());
    req.spec_id = Some("TASK-19962".into());
    req.req_type = aida_core::RequirementType::Task;
    req.tags.insert("doctor:no-code".into());
    req.set_status_from_str("Done");
    backend.add_requirement(req).unwrap();
    drop(backend);

    let _role = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    crate::shipped_linkage::take_last_warning();

    crate::queue_cmd::advance_dispatch_close("TASK-19962", &store_dir)
        .expect("the close call itself must not error");

    let warning = crate::shipped_linkage::take_last_warning()
        .expect("warn_if_completed_without_shipped_commit must have been called");
    assert_eq!(
        warning, None,
        "doctor:no-code spec must not emit a warning on close"
    );

    let after = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let status = after
        .get_requirement_by_spec_id("TASK-19962")
        .unwrap()
        .unwrap()
        .status;
    assert!(matches!(status, aida_core::RequirementStatus::Completed));
}

// trace:BUG-1996 | ai:antigravity
#[test]
fn queue_advance_close_dispatch_with_shipped_commit_does_not_warn() {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();

    let backend = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let mut req = aida_core::Requirement::new("shipped task".into(), String::new());
    req.spec_id = Some("TASK-19963".into());
    req.req_type = aida_core::RequirementType::Task;
    req.set_status_from_str("Done");
    backend.add_requirement(req).unwrap();
    drop(backend);

    // Commit on main mentioning TASK-19963
    std::fs::write(project_root.join("work.txt"), "shipped work\n").unwrap();
    run_git(&project_root, &["add", "work.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "feat: shipped work (TASK-19963) (#42)"],
    );

    let _role = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    crate::shipped_linkage::take_last_warning();

    crate::queue_cmd::advance_dispatch_close("TASK-19963", &store_dir)
        .expect("the close call itself must not error");

    let warning = crate::shipped_linkage::take_last_warning()
        .expect("warn_if_completed_without_shipped_commit must have been called");
    assert_eq!(
        warning, None,
        "shipped spec must not emit a warning on close"
    );

    let after = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let status = after
        .get_requirement_by_spec_id("TASK-19963")
        .unwrap()
        .unwrap()
        .status;
    assert!(matches!(status, aida_core::RequirementStatus::Completed));
}

// ── BUG-2597: the close path stamps and preserves completed_at ──────────

/// Reload `spec` from the git-canonical fixture store at `store_dir`.
// trace:BUG-2597 | ai:claude
fn bug2597_reload(store_dir: &std::path::Path, spec: &str) -> aida_core::Requirement {
    use aida_core::db::DatabaseBackend;
    crate::test_env::home_fixture_cached_backend(
        store_dir,
        &aida_core::CachedGitBackend::default_cache_path(store_dir),
    )
    .unwrap()
    .get_requirement_by_spec_id(spec)
    .unwrap()
    .unwrap()
}

/// AC1, close path: `queue advance`'s Close action moves a Done spec into
/// Completed and persists `completed_at` inside the call window, agreeing with
/// the Completed history entry it writes; closing it again leaves the stamp
/// exactly as it was.
// trace:BUG-2597 | ai:claude
#[test]
fn bug2597_queue_close_persists_completed_at_and_a_reclose_preserves_it() {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();
    let backend = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let mut req = aida_core::Requirement::new("close me".into(), String::new());
    req.spec_id = Some("TASK-25971".into());
    req.req_type = aida_core::RequirementType::Task;
    req.tags.insert("doctor:no-code".into());
    req.set_status_from_str("Done");
    backend.add_requirement(req).unwrap();
    drop(backend);
    assert!(
        bug2597_reload(&store_dir, "TASK-25971")
            .implementation_info
            .and_then(|i| i.completed_at)
            .is_none(),
        "a Done spec carries no completion date yet"
    );

    let _role = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    // A second of slack either side: the store may serialise at lower precision.
    let before = chrono::Utc::now() - chrono::Duration::seconds(1);
    crate::queue_cmd::advance_dispatch_close("TASK-25971", &store_dir).unwrap();
    let after = chrono::Utc::now() + chrono::Duration::seconds(1);

    let closed = bug2597_reload(&store_dir, "TASK-25971");
    assert!(matches!(
        closed.status,
        aida_core::RequirementStatus::Completed
    ));
    let stamp = closed
        .implementation_info
        .as_ref()
        .and_then(|i| i.completed_at)
        .expect("the close path must persist completed_at");
    assert!(
        before <= stamp && stamp <= after,
        "{before} <= {stamp} <= {after}"
    );
    let history = aida_core::terminal_timestamps::status_date(&closed, "Completed")
        .expect("the close path records a Completed history entry");
    assert!(
        (history - stamp).num_seconds().abs() < 5,
        "stamp {stamp} and history {history} describe the same transition"
    );
    assert_eq!(
        aida_core::terminal_timestamps::completed_at(&closed),
        Some(stamp)
    );

    // Closing an already-Completed spec is not a new transition.
    crate::queue_cmd::advance_dispatch_close("TASK-25971", &store_dir).unwrap();
    let reclosed = bug2597_reload(&store_dir, "TASK-25971");
    assert!(matches!(
        reclosed.status,
        aida_core::RequirementStatus::Completed
    ));
    assert_eq!(
        reclosed.implementation_info.and_then(|i| i.completed_at),
        Some(stamp),
        "a re-close must preserve the original completion date"
    );
}

/// BUG-1996: `queue advance --yes` leaves a ready-to-close parent open (B1 revert).
/// Only autonomous actions (drain a ready spec, approve a groomed draft) run under `--yes`;
/// Close is operator-confirmed and must never be auto-taken under `--yes`.
// trace:BUG-1996 | ai:antigravity
#[test]
fn queue_advance_yes_leaves_ready_to_close_parent_open() {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();
    std::fs::create_dir_all(project_root.join(".aida")).unwrap();

    let backend = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let mut epic = aida_core::Requirement::new("ready epic".into(), String::new());
    epic.spec_id = Some("EPIC-19960".into());
    epic.req_type = aida_core::RequirementType::Epic;
    epic.set_status_from_str("In Progress");

    let mut child = aida_core::Requirement::new("completed child".into(), String::new());
    child.spec_id = Some("TASK-19964".into());
    child.req_type = aida_core::RequirementType::Task;
    child.set_status_from_str("Completed");
    epic.relationships.push(aida_core::Relationship {
        rel_type: aida_core::RelationshipType::Parent,
        target_id: child.id,
        created_at: None,
        created_by: None,
    });
    child.relationships.push(aida_core::Relationship {
        rel_type: aida_core::RelationshipType::Child,
        target_id: epic.id,
        created_at: None,
        created_by: None,
    });

    backend.add_requirement(epic).unwrap();
    backend.add_requirement(child).unwrap();
    drop(backend);

    let storage = aida_core::Storage::new(&store_dir);
    let _role = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");

    crate::queue_cmd::handle_queue_advance(&storage, Some("EPIC-19960"), /* yes */ true, None)
        .expect("handle_queue_advance should succeed");

    let after = crate::test_env::home_fixture_cached_backend(
        &store_dir,
        &aida_core::CachedGitBackend::default_cache_path(&store_dir),
    )
    .unwrap();
    let status = after
        .get_requirement_by_spec_id("EPIC-19960")
        .unwrap()
        .unwrap()
        .status;
    assert!(
        matches!(status, aida_core::RequirementStatus::InProgress),
        "epic must remain InProgress when advance runs under --yes; status was {status:?}"
    );
}

// Review fix: whole-id matching for the open-PR diagnostic.
// trace:TASK-1446 | ai:claude
#[test]
fn open_pr_id_matching_is_whole_id_only() {
    let ids = vec!["BUG-1".to_string(), "TASK-7".to_string()];
    assert_eq!(count_ids_mentioned("fix(x): thing (BUG-10)", &ids), 0);
    assert_eq!(count_ids_mentioned("XBUG-1 and TASK-77", &ids), 0);
    assert_eq!(count_ids_mentioned("fix(x): thing (bug-1)", &ids), 1);
    assert_eq!(count_ids_mentioned("BUG-1, TASK-7.", &ids), 2);
}

// ── BUG-1551: BlockedBy gates closure, not just pickup ──────────────────

/// Seed `spec_id` at `status` with a `BlockedBy` edge to `blocker_id` (seeded
/// at `blocker_status`).
// trace:BUG-1551 | ai:claude
fn seed_blocked_spec(
    store_path: &std::path::Path,
    spec_id: &str,
    status: &str,
    blocker_id: &str,
    blocker_status: &str,
) {
    seed_spec_at(store_path, blocker_id, blocker_status);
    seed_spec_at(store_path, spec_id, status);
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap();
    let blocker_uuid = store.get_requirement_by_spec_id(blocker_id).unwrap().id;
    let spec = store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(spec_id))
        .unwrap();
    spec.relationships.push(aida_core::Relationship {
        rel_type: aida_core::RelationshipType::BlockedBy,
        target_id: blocker_uuid,
        created_at: None,
        created_by: None,
    });
    storage.save(&store).unwrap();
}

// trace:BUG-1721 | ai:codex
fn add_blocked_by(store_path: &std::path::Path, spec: &str, blocker: &str) {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap();
    let blocker_uuid = store.get_requirement_by_spec_id(blocker).unwrap().id;
    store
        .get_requirement_by_spec_id_mut(spec)
        .unwrap()
        .relationships
        .push(aida_core::Relationship {
            rel_type: aida_core::RelationshipType::BlockedBy,
            target_id: blocker_uuid,
            created_at: None,
            created_by: None,
        });
    storage.save(&store).unwrap();
}

#[test]
fn closure_fixed_point_releases_credited_blocker_chain() {
    let (_tmp, project_root, path) = init_test_project();
    seed_spec_at(&path, "TASK-17210", "Done");
    seed_spec_at(&path, "TASK-17211", "Done");
    add_blocked_by(&path, "TASK-17211", "TASK-17210");
    let store = Storage::new(&path).load().unwrap();
    let mut flips = vec!["TASK-17210", "TASK-17211"]
        .into_iter()
        .map(|id| AutoBumpFlip::new(id.into(), "abcdef123".into(), RequirementStatus::Done))
        .collect();
    assert!(split_closure_held_flips(&store, &mut flips).is_empty());
    assert_eq!(flips.len(), 2);

    // The real reconcile path sees both credits on one commit and closes both
    // specs in that single invocation.
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    std::fs::write(project_root.join("chain.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "."]);
    run_git(
        &project_root,
        &["commit", "-m", "fix: land (TASK-17210 TASK-17211)"],
    );
    let storage = Storage::new(&path);
    auto_bump_done_to_completed(&project_root, &path, Some(&pre_sha), &storage).unwrap();
    let after = storage.load().unwrap();
    for id in ["TASK-17210", "TASK-17211"] {
        assert_eq!(
            after.get_requirement_by_spec_id(id).unwrap().status,
            RequirementStatus::Completed,
            "{id} must complete after the one reconcile"
        );
    }
}

#[test]
fn closure_fixed_point_is_independent_of_flip_order() {
    let (_tmp, _, path) = init_test_project();
    seed_spec_at(&path, "TASK-17212", "Done");
    seed_spec_at(&path, "TASK-17213", "Done");
    add_blocked_by(&path, "TASK-17213", "TASK-17212");
    let store = Storage::new(&path).load().unwrap();
    let mut flips = vec!["TASK-17213", "TASK-17212"]
        .into_iter()
        .map(|id| AutoBumpFlip::new(id.into(), "abcdef123".into(), RequirementStatus::Done))
        .collect();
    assert!(split_closure_held_flips(&store, &mut flips).is_empty());
    assert_eq!(flips.len(), 2);
}

#[test]
fn closure_fixed_point_reports_credited_dependency_cycle() {
    let (_tmp, _, path) = init_test_project();
    seed_spec_at(&path, "TASK-17214", "Done");
    seed_spec_at(&path, "TASK-17215", "Done");
    add_blocked_by(&path, "TASK-17214", "TASK-17215");
    add_blocked_by(&path, "TASK-17215", "TASK-17214");
    let store = Storage::new(&path).load().unwrap();
    let mut flips = vec!["TASK-17214", "TASK-17215"]
        .into_iter()
        .map(|id| AutoBumpFlip::new(id.into(), "abcdef123".into(), RequirementStatus::Done))
        .collect();
    let holds = split_closure_held_flips(&store, &mut flips);
    assert_eq!(holds.len(), 2);
    assert!(holds.iter().all(|h| !h.cycle_members.is_empty()));
    assert!(closure_hold_comment(&holds[0]).contains("dependency cycle"));
}

#[test]
fn closure_fixed_point_preserves_external_blocker_hold() {
    let (_tmp, _, path) = init_test_project();
    seed_blocked_spec(&path, "TASK-17216", "Done", "TASK-17217", "In Progress");
    let store = Storage::new(&path).load().unwrap();
    let mut flips = vec![AutoBumpFlip::new(
        "TASK-17216".into(),
        "abcdef123".into(),
        RequirementStatus::Done,
    )];
    let holds = split_closure_held_flips(&store, &mut flips);
    assert!(flips.is_empty());
    assert_eq!(holds[0].blockers[0].id, "TASK-17217");
    // BUG-1721: an ordinary blocker wait must NOT be reclassified as a cycle —
    // this empty set is what keeps `report_closure_holds` on the pre-fix
    // "completion waits for the blocker" line.
    assert!(holds[0].cycle_members.is_empty());
    assert!(closure_hold_comment(&holds[0]).contains("releases once every blocker"));
}

/// BUG-1721: the pre-fix `retain` KEPT a flip whose spec id does not resolve in
/// the store (there was nothing to hold it on, so it fell through to the write
/// loop, which skips it harmlessly). The fixed-point rewrite must not silently
/// drop it from `flips` — `flips` is also the value `aida pull` reports and
/// files plan followups from.
// trace:BUG-1721 | ai:claude
#[test]
fn closure_fixed_point_keeps_a_flip_whose_spec_is_not_in_the_store() {
    let (_tmp, _, path) = init_test_project();
    seed_spec_at(&path, "TASK-17218", "Done");
    let store = Storage::new(&path).load().unwrap();
    let mut flips = vec![
        AutoBumpFlip::new(
            "TASK-17218".into(),
            "abcdef123".into(),
            RequirementStatus::Done,
        ),
        AutoBumpFlip::new(
            "TASK-99999".into(),
            "abcdef123".into(),
            RequirementStatus::Done,
        ),
    ];
    let holds = split_closure_held_flips(&store, &mut flips);
    assert!(holds.is_empty());
    assert_eq!(
        flips.iter().map(|f| f.spec_id.as_str()).collect::<Vec<_>>(),
        vec!["TASK-17218", "TASK-99999"],
        "a flip for an unknown spec id must survive the split, as it did pre-fix"
    );
}

/// BUG-1721: `ClosureBlocker.id` is the blocker's DISPLAY id (agreed_id wins),
/// while an `AutoBumpFlip` carries whichever form the commit trailer used. A
/// cycle between two agreed-id specs credited by one commit must still be named
/// as a cycle, not reported as an ordinary blocker wait.
// trace:BUG-1721 | ai:claude
#[test]
fn closure_fixed_point_names_a_cycle_when_blockers_carry_agreed_ids() {
    let (_tmp, _, path) = init_test_project();
    seed_spec_at(&path, "TASK-17219", "Done");
    seed_spec_at(&path, "TASK-17220", "Done");
    add_blocked_by(&path, "TASK-17219", "TASK-17220");
    add_blocked_by(&path, "TASK-17220", "TASK-17219");
    {
        let storage = Storage::new(&path);
        let mut store = storage.load().unwrap();
        for (spec, agreed) in [("TASK-17219", "FR-1-219"), ("TASK-17220", "FR-1-220")] {
            store
                .get_requirement_by_spec_id_mut(spec)
                .unwrap()
                .agreed_id = Some(agreed.to_string());
        }
        storage.save(&store).unwrap();
    }
    let store = Storage::new(&path).load().unwrap();
    // The flips still carry the trailer (spec_id) form, not the agreed form.
    let mut flips = vec!["TASK-17219", "TASK-17220"]
        .into_iter()
        .map(|id| AutoBumpFlip::new(id.into(), "abcdef123".into(), RequirementStatus::Done))
        .collect();
    let holds = split_closure_held_flips(&store, &mut flips);
    assert_eq!(holds.len(), 2);
    assert!(
        holds.iter().all(|h| !h.cycle_members.is_empty()),
        "cycle must be recognised across the spec_id/agreed_id form mismatch"
    );
}

/// Land a commit carrying `(spec_id)` and run the live auto-bump over it.
// trace:BUG-1551 | ai:claude
fn land_and_bump(
    project_root: &std::path::Path,
    store_path: &std::path::Path,
    spec_id: &str,
) -> (Vec<AutoBumpFlip>, String) {
    let pre_sha = aida_core::git_ops::head_sha(project_root).unwrap();
    std::fs::write(project_root.join(format!("{spec_id}.txt")), "land\n").unwrap();
    run_git(project_root, &["add", "."]);
    run_git(
        project_root,
        &["commit", "-m", &format!("fix: land ({spec_id})")],
    );
    let merge_sha = run_git(project_root, &["rev-parse", "HEAD"]);
    let storage = Storage::new(store_path);
    let flips =
        auto_bump_done_to_completed(project_root, store_path, Some(&pre_sha), &storage).unwrap();
    (flips, merge_sha)
}

/// BUG-1551 AC2/AC4: a spec already in flight (Done, branch merged) whose
/// BlockedBy predecessor is unresolved does NOT auto-complete on merge. It
/// stays Done, the merge is recorded in a note naming the blocker, and
/// `completion_sha` is left unstamped so the eventual completion isn't
/// refused by the BUG-410 re-bump guard. Re-running is idempotent.
// trace:BUG-1551 | ai:claude
#[test]
fn auto_bump_holds_done_spec_at_done_while_blocker_unresolved() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_blocked_spec(&store_path, "BUG-9551", "Done", "STORY-9552", "In Progress");

    let (flips, merge_sha) = land_and_bump(&project_root, &store_path, "BUG-9551");
    assert!(
        !has_flip(&flips, "BUG-9551"),
        "an unresolved BlockedBy must hold closure; flips: {flips:?}"
    );

    let storage = Storage::new(&store_path);
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-9551").unwrap();
    assert_eq!(req.status, RequirementStatus::Done);
    let notes: Vec<_> = req
        .comments
        .iter()
        .filter(|c| c.content.contains(CLOSURE_HOLD_MARKER))
        .collect();
    assert_eq!(notes.len(), 1, "the merge is recorded, once");
    assert!(
        notes[0].content.contains(&merge_sha),
        "note names the merge"
    );
    assert!(
        notes[0].content.contains("STORY-9552 (InProgress)"),
        "note names the blocker: {}",
        notes[0].content
    );
    assert!(req
        .implementation_info
        .as_ref()
        .and_then(|i| i.completion_sha.as_deref())
        .is_none());
    // `aida why` surfaces the hold.
    let (ids, line) = closure_hold_line(req, &store).expect("why names the hold");
    assert_eq!(ids, vec!["STORY-9552".to_string()]);
    assert!(line.contains("STORY-9552"));

    // Idempotent: the same merge replayed does not stack a second note.
    let mut flips = vec![AutoBumpFlip::new(
        "BUG-9551".into(),
        merge_sha.clone(),
        RequirementStatus::Done,
    )];
    let holds = split_closure_held_flips(&store, &mut flips);
    assert!(flips.is_empty());
    let mut again = req.clone();
    assert!(!apply_closure_hold(
        &mut again,
        &holds[0],
        chrono::Utc::now(),
        &project_root
    ));
}

/// BUG-1551: a pre-Done in-flight spec (InProgress) whose code merged past an
/// unresolved blocker lands at Done — the merge is a fact — not Completed.
// trace:BUG-1551 | ai:claude
#[test]
fn auto_bump_lands_in_progress_spec_at_done_when_blocked() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_blocked_spec(
        &store_path,
        "BUG-9553",
        "In Progress",
        "STORY-9554",
        "Draft",
    );

    let (flips, _) = land_and_bump(&project_root, &store_path, "BUG-9553");
    assert!(!has_flip(&flips, "BUG-9553"));
    let store = Storage::new(&store_path).load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-9553").unwrap();
    assert_eq!(req.status, RequirementStatus::Done);
}

/// BUG-1551: a blocker that reached a terminal status (Completed, Rejected or
/// Superseded) no longer holds closure — the spec completes on merge as before.
// trace:BUG-1551 | ai:claude
#[test]
fn auto_bump_completes_when_blocker_is_terminal() {
    for (i, blocker_status) in ["Completed", "Rejected", "Superseded"].iter().enumerate() {
        let (_tmp, project_root, store_path) = init_test_project();
        let spec = format!("BUG-956{i}");
        let blocker = format!("STORY-957{i}");
        seed_blocked_spec(&store_path, &spec, "Done", &blocker, blocker_status);
        let (flips, _) = land_and_bump(&project_root, &store_path, &spec);
        assert!(
            has_flip(&flips, &spec),
            "a {blocker_status} blocker must not hold closure"
        );
        let store = Storage::new(&store_path).load().unwrap();
        let req = store.get_requirement_by_spec_id(&spec).unwrap();
        assert_eq!(req.status, RequirementStatus::Completed);
        assert!(closure_hold_line(req, &store).is_none());
    }
}

/// BUG-1551: the `db reconcile-status` replay honours the same closure gate —
/// held while the blocker is open, completes once the blocker ships.
// trace:BUG-1551 | ai:claude
#[test]
fn reconcile_status_holds_then_completes_when_blocker_ships() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_blocked_spec(&store_path, "BUG-9580", "Done", "STORY-9581", "Approved");
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "fix: land (BUG-9580)"]);

    handle_db_reconcile_status(&store_path, None, Some("BUG-9580"), false).unwrap();
    let storage = Storage::new(&store_path);
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-9580").unwrap();
    assert_eq!(req.status, RequirementStatus::Done, "held by STORY-9581");
    assert!(req
        .comments
        .iter()
        .any(|c| c.content.contains(CLOSURE_HOLD_MARKER)));

    // The blocker ships; the replay now completes the held spec.
    let mut store = store;
    store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some("STORY-9581"))
        .unwrap()
        .set_status_from_str("Completed");
    storage.save(&store).unwrap();
    handle_db_reconcile_status(&store_path, None, Some("BUG-9580"), false).unwrap();
    let after = storage.load().unwrap();
    assert_eq!(
        after.get_requirement_by_spec_id("BUG-9580").unwrap().status,
        RequirementStatus::Completed
    );
}

/// Mutate one seeded spec in place.
// trace:BUG-1551 | ai:claude
fn mutate_spec(
    store_path: &std::path::Path,
    spec_id: &str,
    f: impl FnOnce(&mut aida_core::Requirement),
) {
    let storage = Storage::new(store_path);
    let mut store = storage.load().unwrap();
    f(store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(spec_id))
        .unwrap());
    storage.save(&store).unwrap();
}

/// BUG-1551 review: an EPIC blocker is judged by its child rollup, not its
/// stale stored Draft — an epic whose children all Completed releases closure.
// trace:BUG-1551 | ai:claude
#[test]
fn closure_gate_resolves_epic_blocker_via_child_rollup() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_blocked_spec(&store_path, "BUG-9590", "Done", "EPIC-9591", "Draft");
    mutate_spec(&store_path, "EPIC-9591", |r| {
        r.req_type = RequirementType::Epic
    });
    seed_spec_at(&store_path, "TASK-9592", "Completed");
    let store = Storage::new(&store_path).load().unwrap();
    let epic = store.get_requirement_by_spec_id("EPIC-9591").unwrap().id;
    let child = store.get_requirement_by_spec_id("TASK-9592").unwrap().id;
    mutate_spec(&store_path, "EPIC-9591", |r| {
        r.relationships.push(aida_core::Relationship {
            rel_type: aida_core::RelationshipType::Child,
            target_id: child,
            created_at: None,
            created_by: None,
        })
    });
    mutate_spec(&store_path, "TASK-9592", |r| {
        r.relationships.push(aida_core::Relationship {
            rel_type: aida_core::RelationshipType::Parent,
            target_id: epic,
            created_at: None,
            created_by: None,
        })
    });

    let (flips, _) = land_and_bump(&project_root, &store_path, "BUG-9590");
    assert!(
        has_flip(&flips, "BUG-9590"),
        "an epic whose children all Completed must not hold closure (stored Draft is stale)"
    );
}

/// BUG-1551 review: an accepted ADR (Decision at Approved) is closed by the
/// same predicate the open lens uses, so it does not hold closure.
// trace:BUG-1551 | ai:claude
#[test]
fn closure_gate_treats_accepted_adr_blocker_as_resolved() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_blocked_spec(&store_path, "BUG-9593", "Done", "ADR-9594", "Approved");
    mutate_spec(&store_path, "ADR-9594", |r| {
        r.req_type = RequirementType::Decision
    });
    let (flips, _) = land_and_bump(&project_root, &store_path, "BUG-9593");
    assert!(has_flip(&flips, "BUG-9593"), "accepted ADR resolves");
}

/// BUG-1551 review: the next `aida pull` re-checks held specs and completes
/// one whose blocker resolved — even though its merge commit is no longer in
/// the pull's scan window — stamping the ORIGINAL merge sha.
// trace:BUG-1551 | ai:claude
#[test]
fn pull_rechecks_and_completes_held_spec_once_blocker_resolves() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_blocked_spec(&store_path, "BUG-9595", "Done", "STORY-9596", "In Progress");
    let (flips, merge_sha) = land_and_bump(&project_root, &store_path, "BUG-9595");
    assert!(!has_flip(&flips, "BUG-9595"));

    // A pull with nothing new, blocker still open: stays held.
    let storage = Storage::new(&store_path);
    let head = run_git(&project_root, &["rev-parse", "HEAD"]);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&head), &storage).unwrap();
    assert!(!has_flip(&flips, "BUG-9595"));

    mutate_spec(&store_path, "STORY-9596", |r| {
        r.set_status_from_str("Completed")
    });
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&head), &storage).unwrap();
    assert!(has_flip(&flips, "BUG-9595"), "released on the next pull");
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-9595").unwrap();
    assert_eq!(req.status, RequirementStatus::Completed);
    assert_eq!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completion_sha.as_deref()),
        Some(merge_sha.as_str())
    );
}

/// BUG-1551 review: the note's recipe (`reconcile-status --since <sha>^`)
/// reaches a merge older than the default 200-commit replay window.
// trace:BUG-1551 | ai:claude
#[test]
fn reconcile_since_merge_parent_reaches_merge_older_than_200_commits() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_blocked_spec(&store_path, "BUG-9597", "Done", "STORY-9598", "In Progress");
    let (_, merge_sha) = land_and_bump(&project_root, &store_path, "BUG-9597");
    let storage = Storage::new(&store_path);
    let note = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-9597")
        .unwrap()
        .comments
        .iter()
        .find(|c| c.content.contains(CLOSURE_HOLD_MARKER))
        .unwrap()
        .content
        .clone();
    assert!(
        note.contains(&format!("--since {}^", &merge_sha[..7])),
        "{note}"
    );
    assert!(note.contains("cycle"), "{note}");
    for i in 0..201 {
        run_git(
            &project_root,
            &[
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                &format!("chore: filler {i}"),
            ],
        );
    }
    mutate_spec(&store_path, "STORY-9598", |r| {
        r.set_status_from_str("Completed")
    });

    // Default window (200 commits) cannot see the merge.
    handle_db_reconcile_status(&store_path, None, Some("BUG-9597"), false).unwrap();
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-9597")
            .unwrap()
            .status,
        RequirementStatus::Done
    );
    // The recipe's `--since <sha>^` does.
    let since = format!("{}^", &merge_sha[..7]);
    handle_db_reconcile_status(&store_path, Some(&since), Some("BUG-9597"), false).unwrap();
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-9597")
            .unwrap()
            .status,
        RequirementStatus::Completed
    );
}

// ── STORY-1430: auto-completion reads the spec's own declared closure criteria ──

/// STORY-1430 red-first replay of #2033: BUG-1480's fix merged with its
/// `(BUG-1480)` trailer intact would have closed it past STORY-1423's
/// criterion 1, which cannot be met before the fix runs. With the criterion
/// declared in a `## Closure` section, the merge holds it at Done with a note
/// naming WHAT is unmet and WHO resolves it; checking the box releases it on
/// the next pull.
// trace:STORY-1430 | ai:claude
#[test]
fn auto_bump_holds_bug_1480_until_declared_closure_criterion_met() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-1480", "Done");
    mutate_spec(&store_path, "BUG-1480", |r| {
        r.description = "The fix.\n\n## Closure\n\
                         - [ ] STORY-1423 criterion 1: re-measured after the fix runs\n"
            .to_string();
    });

    let (flips, merge_sha) = land_and_bump(&project_root, &store_path, "BUG-1480");
    assert!(
        !has_flip(&flips, "BUG-1480"),
        "an unmet declared criterion must REFUSE completion; flips: {flips:?}"
    );
    let storage = Storage::new(&store_path);
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-1480").unwrap();
    assert_eq!(req.status, RequirementStatus::Done);
    let note = req
        .comments
        .iter()
        .find(|c| c.content.contains(CLOSURE_HOLD_MARKER))
        .expect("the hold is recorded on the spec");
    assert!(note.content.contains(&merge_sha));
    assert!(
        note.content.contains("STORY-1423 criterion 1"),
        "note says WHAT is unmet: {}",
        note.content
    );
    assert!(
        note.content.contains("owner or the advisor"),
        "note says WHO resolves it: {}",
        note.content
    );
    let (_, line) = closure_hold_line(req, &store).expect("`aida why` names the hold");
    assert!(line.contains("STORY-1423 criterion 1"), "{line}");

    // The criterion is met: the next pull releases and completes it.
    mutate_spec(&store_path, "BUG-1480", |r| {
        r.description = r.description.replace("- [ ]", "- [x]");
    });
    let store = storage.load().unwrap();
    let released = collect_released_closure_holds(&store);
    assert!(released.iter().any(|f| f.spec_id == "BUG-1480"));
}

/// STORY-1430 red-first replay of #1999: BUG-1288's headline criterion is
/// unmet at 26s. Declared by the `closure:pending` tag, the merge holds it;
/// removing the tag releases it.
// trace:STORY-1430 | ai:claude
#[test]
fn auto_bump_holds_bug_1288_while_closure_pending_tag_set() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-1288", "In Progress");
    mutate_spec(&store_path, "BUG-1288", |r| {
        r.tags.insert("closure:pending".to_string());
        r.description = "## Acceptance\n- [ ] Validate the release".into();
    });

    let (flips, _) = land_and_bump(&project_root, &store_path, "BUG-1288");
    assert!(!has_flip(&flips, "BUG-1288"));
    let storage = Storage::new(&store_path);
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-1288").unwrap();
    assert_eq!(
        req.status,
        RequirementStatus::Done,
        "merged work lands at Done, not Completed"
    );
    assert!(collect_released_closure_holds(&store).is_empty());

    mutate_spec(&store_path, "BUG-1288", |r| {
        r.tags.remove("closure:pending");
    });
    let store = storage.load().unwrap();
    let released = collect_released_closure_holds(&store);
    let flip = released.iter().find(|f| f.spec_id == "BUG-1288").unwrap();
    let mut req = store
        .get_requirement_by_spec_id("BUG-1288")
        .unwrap()
        .clone();
    assert!(!apply_auto_bump_flip(
        &mut req,
        flip,
        chrono::Utc::now(),
        &project_root
    ));
    assert_eq!(req.status, RequirementStatus::Done);
    assert!(events::read_all(&project_root)
        .iter()
        .any(|event| matches!(event.kind, events::EventKind::CompletionWithheld { .. })));
}

/// STORY-1430 falsify the other direction: a spec with NO declared criterion —
/// even one whose prose says "does not close until" or carries an unchecked
/// box outside Acceptance and Closure — still auto-completes.
// trace:STORY-1430 | ai:claude
#[test]
fn auto_bump_completes_spec_without_declared_criterion() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-9430", "Done");
    mutate_spec(&store_path, "BUG-9430", |r| {
        r.description = "This spec does not close until X.\n\n## Notes\n- [ ] prose item\n\n\
                         ## Closure\n- [x] already met\n"
            .to_string();
    });
    let (flips, _) = land_and_bump(&project_root, &store_path, "BUG-9430");
    assert!(has_flip(&flips, "BUG-9430"));
    let store = Storage::new(&store_path).load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-9430").unwrap();
    assert_eq!(req.status, RequirementStatus::Completed);
    assert!(closure_hold_line(req, &store).is_none());
}

/// STORY-1430: the `db reconcile-status` replay honours the declared-criteria
/// gate too (it shares `split_closure_held_flips`).
// trace:STORY-1430 | ai:claude
#[test]
fn reconcile_status_holds_spec_with_unmet_declared_criterion() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "TASK-9431", "Done");
    mutate_spec(&store_path, "TASK-9431", |r| {
        r.tags.insert("closure:pending".to_string());
    });
    std::fs::write(project_root.join("file.txt"), "land\n").unwrap();
    run_git(&project_root, &["add", "file.txt"]);
    run_git(&project_root, &["commit", "-m", "fix: land (TASK-9431)"]);
    handle_db_reconcile_status(&store_path, None, Some("TASK-9431"), false).unwrap();
    let store = Storage::new(&store_path).load().unwrap();
    assert_eq!(
        store
            .get_requirement_by_spec_id("TASK-9431")
            .unwrap()
            .status,
        RequirementStatus::Done
    );
}

// ── STORY-1385: stretch closure criteria ────────────────────────────────

/// STORY-1385: an unchecked STRETCH criterion does not hold completion — the
/// merge completes the spec — and the shortfall is recorded as debt on the
/// spec automatically. A required unchecked item alongside it still holds.
// trace:STORY-1385 | ai:claude
#[test]
fn auto_bump_completes_with_unmet_stretch_and_records_debt() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "STORY-9385", "Done");
    mutate_spec(&store_path, "STORY-9385", |r| {
        r.description = "Work.\n\n## Closure\n- [x] required, met\n\
                         - [ ] p95 under 1s (stretch)\n### Stretch\n- [ ] zero-copy path\n"
            .to_string();
    });
    let (flips, merge_sha) = land_and_bump(&project_root, &store_path, "STORY-9385");
    assert!(
        has_flip(&flips, "STORY-9385"),
        "unmet stretch must not hold; flips: {flips:?}"
    );
    let store = Storage::new(&store_path).load().unwrap();
    let req = store.get_requirement_by_spec_id("STORY-9385").unwrap();
    assert_eq!(req.status, RequirementStatus::Completed);
    let debt: Vec<_> = req
        .comments
        .iter()
        .filter(|c| c.content.contains(STRETCH_DEBT_MARKER))
        .collect();
    assert_eq!(debt.len(), 1, "exactly one debt note");
    let note = &debt[0].content;
    assert!(
        note.contains("p95 under 1s") && note.contains("zero-copy path"),
        "{note}"
    );
    assert!(!note.contains("(stretch)"), "{note}");
    assert!(note.contains(&merge_sha), "{note}");
    // Idempotent: the same completing commit does not stack a second note.
    assert!(stretch_debt_comment(req, &merge_sha).is_none());
    assert!(!note.contains("required, met"), "{note}");
}

/// STORY-1385: a required unchecked item still holds exactly as before, even
/// when stretch items sit beside it; and a spec whose stretch items are all
/// met completes with no debt note.
// trace:STORY-1385 | ai:claude
#[test]
fn auto_bump_required_still_holds_and_met_stretch_writes_no_debt() {
    let (_tmp, project_root, store_path) = init_test_project();
    // BUG-1618: pin the ambient project root / TTY / session role and hold the
    // env lock, so an inherited AIDA_SESSION_ROLE (or a sibling test swapping
    // AIDA_* env mid-run) cannot change what the bump path sees.
    let _ambient = crate::test_env::AmbientGuard::hermetic(&project_root, None); // trace:BUG-1618 | ai:claude
    seed_spec_at(&store_path, "STORY-9386", "Done");
    mutate_spec(&store_path, "STORY-9386", |r| {
        r.description = "## Closure\n- [ ] required, open\n- [ ] reach (stretch)\n".to_string();
    });
    let (flips, _) = land_and_bump(&project_root, &store_path, "STORY-9386");
    assert!(!has_flip(&flips, "STORY-9386"));
    let store = Storage::new(&store_path).load().unwrap();
    let req = store.get_requirement_by_spec_id("STORY-9386").unwrap();
    assert_eq!(req.status, RequirementStatus::Done);
    let (_, line) = closure_hold_line(req, &store).expect("held");
    assert!(
        line.contains("required, open") && !line.contains("reach"),
        "{line}"
    );

    seed_spec_at(&store_path, "STORY-9387", "Done");
    mutate_spec(&store_path, "STORY-9387", |r| {
        r.description = "## Closure\n- [x] required\n- [x] reach (stretch)\n".to_string();
    });
    let (flips, _) = land_and_bump(&project_root, &store_path, "STORY-9387");
    assert!(has_flip(&flips, "STORY-9387"));
    let store = Storage::new(&store_path).load().unwrap();
    let req = store.get_requirement_by_spec_id("STORY-9387").unwrap();
    assert!(!req
        .comments
        .iter()
        .any(|c| c.content.contains(STRETCH_DEBT_MARKER)));
}

// trace:TASK-1600 | ai:codex
#[test]
fn task_1600_reopen_survives_live_and_reconcile_sweeps_then_accepts_later_commit() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_done_spec(&store_path, "TASK-91600");
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    run_git(
        &project_root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            &format!("fix: first ({spec_id})"),
        ],
    );
    let storage = Storage::new(&store_path);
    assert!(has_flip(
        &auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap(),
        &spec_id
    ));

    // A second completion preserves the first completion_sha (absent-only).
    // Thus BUG-410's equality guard alone misses this most recent merge.
    let mut store = storage.load().unwrap();
    let req = store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(&spec_id))
        .unwrap();
    let prior = req.status.clone();
    req.set_status_from_str("Approved");
    completion::record_reopen(req, &prior, Some(&project_root));
    storage.save(&store).unwrap();
    run_git(
        &project_root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            &format!("fix: second ({spec_id})"),
        ],
    );
    assert!(has_flip(
        &auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap(),
        &spec_id
    ));
    let latest = aida_core::git_ops::head_sha(&project_root).unwrap();

    let mut store = storage.load().unwrap();
    let req = store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(&spec_id))
        .unwrap();
    assert_ne!(
        req.implementation_info
            .as_ref()
            .unwrap()
            .completion_sha
            .as_deref(),
        Some(latest.as_str())
    );
    let prior = req.status.clone();
    req.set_status_from_str("Approved");
    completion::record_reopen(req, &prior, Some(&project_root));
    assert_eq!(
        req.implementation_info
            .as_ref()
            .unwrap()
            .reopened_at_sha
            .as_deref(),
        Some(latest.as_str())
    );
    assert!(req
        .implementation_info
        .as_ref()
        .unwrap()
        .completed_at
        .is_none());
    storage.save(&store).unwrap();

    // Scan the entire window, not just an empty post-reopen range.
    assert!(!has_flip(
        &auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap(),
        &spec_id
    ));
    handle_db_reconcile_status(&store_path, None, Some(&spec_id), true).unwrap();
    handle_db_reconcile_status(&store_path, None, Some(&spec_id), false).unwrap();
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id(&spec_id)
            .unwrap()
            .status,
        RequirementStatus::Approved
    );

    run_git(
        &project_root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            &format!("fix: genuinely later ({spec_id})"),
        ],
    );
    assert!(has_flip(
        &auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap(),
        &spec_id
    ));
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id(&spec_id)
            .unwrap()
            .status,
        RequirementStatus::Completed
    );
}

// trace:TASK-1600 | ai:codex
#[test]
fn task_1600_done_reopen_does_not_reland_at_done_under_closure_hold() {
    let (_tmp, project_root, store_path) = init_test_project();
    let spec_id = seed_spec_at(&store_path, "TASK-91601", "Done");
    run_git(
        &project_root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            &format!("fix: partial ({spec_id})"),
        ],
    );
    let storage = Storage::new(&store_path);
    let mut store = storage.load().unwrap();
    let req = store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(&spec_id))
        .unwrap();
    req.tags.insert("closure:pending".into());
    let prior = req.status.clone();
    req.set_status_from_str("Approved");
    completion::record_reopen(req, &prior, Some(&project_root));
    assert!(req
        .implementation_info
        .as_ref()
        .unwrap()
        .completion_sha
        .is_none());
    storage.save(&store).unwrap();
    assert!(
        auto_bump_done_to_completed(&project_root, &store_path, None, &storage)
            .unwrap()
            .is_empty()
    );
    handle_db_reconcile_status(&store_path, None, Some(&spec_id), false).unwrap();
    let after = storage.load().unwrap();
    let req = after.get_requirement_by_spec_id(&spec_id).unwrap();
    assert_eq!(req.status, RequirementStatus::Approved);
    assert!(req
        .comments
        .iter()
        .all(|c| !c.content.contains(CLOSURE_HOLD_MARKER)));
}

// trace:BUG-2875 | ai:codex
#[test]
fn pull_merge_discarded_reopen_allows_landing_replay() {
    use RequirementStatus::{Approved, Done, InProgress, Rejected};

    let (_tmp, root, _) = init_test_project();
    let commit = ["commit", "--allow-empty", "-m", "fix: land (TASK-91602)"];
    run_git(&root, &commit);
    let landing = run_git(&root, &["rev-parse", "HEAD"]);
    run_git(&root, &["commit", "--allow-empty", "-m", "advance tip"]);
    let mut base = Requirement::new("replay".into(), String::new());
    base.status = Approved;
    for reopened_to in [Rejected, InProgress] {
        let mut local = base.clone();
        aida_core::conflict::set_status_recorded(&mut local, Done, "joe");
        aida_core::conflict::set_status_recorded(&mut local, reopened_to.clone(), "joe");
        completion::record_reopen(&mut local, &Done, Some(&root));
        assert!(auto_bump_evidence_is_stale(&root, &local, &landing));

        let mut upstream = base.clone();
        aida_core::conflict::set_status_recorded(&mut upstream, InProgress, "joe");
        upstream.history.last_mut().unwrap().timestamp =
            local.history.last().unwrap().timestamp + chrono::Duration::seconds(1);
        let mut merged = aida_core::conflict::merge_spec_upstream(&base, &upstream, &local);
        assert_eq!(merged.status, InProgress);
        let pulled_info = merged.implementation_info.clone();
        let flip = AutoBumpFlip::new("TASK-91602".into(), landing.clone(), InProgress);
        let applied = apply_auto_bump_flip(&mut merged, &flip, chrono::Utc::now(), &root);
        assert!(
            applied,
            "discarded reopen to {reopened_to:?} fenced landing replay"
        );
        assert_eq!(pulled_info, None);
    }
}

// trace:TASK-1600 | ai:codex
#[test]
fn task_1600_reopen_guard_checks_fresh_copy_and_ancestor_evidence() {
    let (_tmp, root, _) = init_test_project();
    let old_sha = aida_core::git_ops::head_sha(&root).unwrap();
    run_git(&root, &["commit", "--allow-empty", "-m", "new tip"]);
    let reopen_sha = aida_core::git_ops::head_sha(&root).unwrap();
    for prior in [RequirementStatus::Done, RequirementStatus::Completed] {
        for target in ["Draft", "Approved", "InProgress", "Done"] {
            if prior == RequirementStatus::Done && target == "Done" {
                continue;
            }
            let mut req = Requirement::new("reopened".into(), String::new());
            req.status = prior.clone();
            req.set_status_from_str(target);
            completion::record_reopen(&mut req, &prior, Some(&root));
            assert_eq!(
                req.implementation_info
                    .as_ref()
                    .unwrap()
                    .reopened_at_sha
                    .as_deref(),
                Some(reopen_sha.as_str())
            );
            assert!(auto_bump_evidence_is_stale(&root, &req, &old_sha));
            assert!(auto_bump_evidence_is_stale(&root, &req, &reopen_sha));
            let flip = AutoBumpFlip::new("TASK-91602".into(), old_sha.clone(), req.status.clone());
            assert!(!apply_auto_bump_flip(
                &mut req,
                &flip,
                chrono::Utc::now(),
                &root
            ));
            assert!(!apply_stale_review_flip(
                &mut req,
                &old_sha,
                2429,
                chrono::Utc::now(),
                &root
            ));
        }
    }
    let mut req = Requirement::new("forward progress".into(), String::new());
    req.status = RequirementStatus::Completed;
    completion::record_reopen(&mut req, &RequirementStatus::Done, Some(&root));
    assert!(req.implementation_info.is_none());
}

// trace:TASK-1600 | ai:codex
#[test]
fn task_1600_cli_status_edit_stamps_reopen_from_completed_and_done() {
    let (_tmp, root, store_path) = init_test_project();
    let storage = Storage::new(&store_path);
    let head = aida_core::git_ops::head_sha(&root).unwrap();
    for prior in ["Completed", "Done"] {
        let id = seed_spec_at(
            &store_path,
            &format!("TASK-{}", if prior == "Done" { 91604 } else { 91603 }),
            prior,
        );
        edit_requirement_cli(
            &storage,
            &id,
            &None,
            &None,
            &Some("Approved".into()),
            &None,
            &None,
            &None,
            &None,
            &None,
            &[],
            &[],
        )
        .unwrap();
        let store = storage.load().unwrap();
        let req = store.get_requirement_by_spec_id(&id).unwrap();
        assert_eq!(req.status, RequirementStatus::Approved);
        assert_eq!(
            req.implementation_info
                .as_ref()
                .unwrap()
                .reopened_at_sha
                .as_deref(),
            Some(head.as_str())
        );
    }
}

// trace:TASK-1600 | ai:codex
#[test]
fn task_1600_reopened_review_and_closure_hold_cannot_override_fresh_copy() {
    let (_tmp, root, store_path) = init_test_project();
    let id = seed_spec_at(&store_path, "TASK-91605", "Done");
    let storage = Storage::new(&store_path);
    let mut store = storage.load().unwrap();
    let req = store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(id.as_str()))
        .unwrap();
    req.tags.insert("closure:pending".into());
    let sha = aida_core::git_ops::head_sha(&root).unwrap();
    let mut flips = vec![AutoBumpFlip::new(id, sha, RequirementStatus::Done)];
    let holds = split_closure_held_flips(&store, &mut flips);
    assert_eq!(holds.len(), 1);
    let mut req = store.requirements[0].clone();
    let prior = req.status.clone();
    req.set_status_from_str("Approved");
    completion::record_reopen(&mut req, &prior, Some(&root));
    assert!(!apply_closure_hold(
        &mut req,
        &holds[0],
        chrono::Utc::now(),
        &root
    ));
    let resolution = StrandedReviewPrResolution {
        spec_id: "TASK-91605".into(),
        pr_n: 2429,
        outcome: StrandedReviewPrOutcome::Merged,
    };
    assert!(!apply_stranded_review_pr_resolution(
        &mut req,
        &resolution,
        chrono::Utc::now(),
        &root
    ));
    assert_eq!(req.status, RequirementStatus::Approved);
    assert!(req.comments.is_empty());
}

// trace:TASK-1338 | ai:codex
#[test]
fn task_1338_legacy_human_reopen_survives_live_and_reconcile_replay() {
    for closure_hold in [false, true] {
        let (_tmp, root, store_path) = init_test_project();
        let spec_id = seed_done_spec(&store_path, "TASK-91338");
        run_git(
            &root,
            &[
                "commit",
                "--allow-empty",
                "-m",
                &format!("fix: old ({spec_id})"),
            ],
        );
        let storage = Storage::new(&store_path);
        let mut store = storage.load().unwrap();
        let r = store
            .requirements
            .iter_mut()
            .find(|r| r.spec_id.as_deref() == Some(&spec_id))
            .unwrap();
        r.set_status_from_str("Approved");
        aida_core::conflict::record_status_transition(r, "joe", &RequirementStatus::Done);
        // Model the historical auto-bump overwriting a deliberate reopen.
        r.set_status_from_str("Done");
        aida_core::conflict::record_status_transition(
            r,
            aida_core::conflict::AUTO_BUMP_AUTHOR,
            &RequirementStatus::Approved,
        );
        r.set_status_from_str("Approved");
        if closure_hold {
            r.tags.insert("closure:pending".into());
        }
        assert!(r
            .implementation_info
            .as_ref()
            .is_none_or(|i| i.reopened_at_sha.is_none()));
        storage.save(&store).unwrap();
        assert!(
            auto_bump_done_to_completed(&root, &store_path, None, &storage)
                .unwrap()
                .is_empty()
        );
        handle_db_reconcile_status(&store_path, None, Some(&spec_id), false).unwrap();
        assert_eq!(
            storage
                .load()
                .unwrap()
                .get_requirement_by_spec_id(&spec_id)
                .unwrap()
                .status,
            RequirementStatus::Approved
        );
        // A later merge remains valid evidence. Set a distinct committer time
        // rather than sleeping or depending on wall-clock second boundaries.
        let future = (chrono::Utc::now() + chrono::Duration::seconds(10)).to_rfc3339();
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(&root)
            .env("GIT_COMMITTER_DATE", &future)
            .args([
                "commit",
                "--allow-empty",
                "-m",
                &format!("fix: new ({spec_id})"),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let flips = auto_bump_done_to_completed(&root, &store_path, None, &storage).unwrap();
        if !closure_hold {
            assert!(has_flip(&flips, &spec_id));
        }
        assert_eq!(
            storage
                .load()
                .unwrap()
                .get_requirement_by_spec_id(&spec_id)
                .unwrap()
                .status,
            if closure_hold {
                RequirementStatus::Done
            } else {
                RequirementStatus::Completed
            }
        );
    }
}

// trace:TASK-1338 | ai:codex
#[test]
fn task_1338_latest_deliberate_status_decides_legacy_fence() {
    let (_tmp, root, _) = init_test_project();
    let sha = run_git(&root, &["rev-parse", "HEAD"]);
    let mut r = Requirement::new("history".into(), String::new());
    r.set_status_from_str("Approved");
    aida_core::conflict::record_status_transition(&mut r, "joe", &RequirementStatus::Completed);
    assert!(auto_bump_evidence_is_stale(&root, &r, &sha));
    r.set_status_from_str("InProgress");
    aida_core::conflict::record_status_transition(&mut r, "joe", &RequirementStatus::Approved);
    assert!(!auto_bump_evidence_is_stale(&root, &r, &sha));
    let mut automated = Requirement::new("automatic".into(), String::new());
    automated.set_status_from_str("Approved");
    aida_core::conflict::record_status_transition(
        &mut automated,
        aida_core::conflict::SUPERVISOR_REQUEUE_AUTHOR,
        &RequirementStatus::Done,
    );
    assert!(!auto_bump_evidence_is_stale(&root, &automated, &sha));
}

/// BUG-1944 (c): a spec still at Approved when its squash-merged
/// `(SPEC-ID) (#N)` subject lands on main is completed by the trailer — it
/// need not have passed through In Progress. The closure hold still applies,
/// and specs outside the delivery pipeline (Draft, Rejected, Superseded) are
/// never completed by a trailer.
// trace:BUG-1944 | ai:claude
#[test]
fn bug_1944_trailer_completes_approved_spec_with_gates_intact() {
    let land = |project_root: &std::path::Path, store_path: &std::path::Path, spec_id: &str| {
        let pre_sha = aida_core::git_ops::head_sha(project_root).unwrap();
        std::fs::write(project_root.join(format!("{spec_id}.txt")), "land\n").unwrap();
        run_git(project_root, &["add", "."]);
        run_git(
            project_root,
            &[
                "commit",
                "-m",
                &format!("[AI:claude] ci(x): ship it ({spec_id}) (#2487)"),
            ],
        );
        let storage = Storage::new(store_path);
        let flips = auto_bump_done_to_completed(project_root, store_path, Some(&pre_sha), &storage)
            .unwrap();
        let req = storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id(spec_id)
            .unwrap()
            .clone();
        (flips, req)
    };

    // Approved → Completed by the trailer alone.
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "TASK-9723", "Approved");
    let (flips, req) = land(&project_root, &store_path, "TASK-9723");
    assert!(has_flip(&flips, "TASK-9723"), "flips={flips:?}");
    assert_eq!(req.status, RequirementStatus::Completed);

    // Approved + closure:pending → held at Done, not Completed.
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "TASK-9724", "Approved");
    mutate_spec(&store_path, "TASK-9724", |r| {
        r.tags.insert("closure:pending".to_string());
    });
    let (flips, req) = land(&project_root, &store_path, "TASK-9724");
    assert!(!has_flip(&flips, "TASK-9724"), "flips={flips:?}");
    assert_eq!(req.status, RequirementStatus::Done);

    // Outside the pipeline: never Completed by a trailer.
    for (spec_id, status) in [
        ("TASK-9725", "Rejected"),
        ("TASK-9726", "Superseded"),
        ("TASK-9727", "Draft"),
    ] {
        let (_tmp, project_root, store_path) = init_test_project();
        seed_spec_at(&store_path, spec_id, status);
        let (flips, req) = land(&project_root, &store_path, spec_id);
        assert!(!has_flip(&flips, spec_id), "{status}: flips={flips:?}");
        assert_ne!(
            req.status,
            RequirementStatus::Completed,
            "{status} must not be completed by a trailer"
        );
    }

    // `aida: no-complete` withholds the trailer at ship time, whatever the
    // spec's status, so nothing reaches the merge scan to complete.
    let trailer = crate::pr_ship::derive_squash_trailer(
        "[AI:claude] fix(x): slice 1 (TASK-9723)",
        "task-9723-work",
        "aida: no-complete",
        false,
        |_| true,
        |_| None,
    );
    assert!(trailer.ids.is_empty(), "{trailer:?}");
}

/// BUG-2134 (the BUG-1994 repro): a Needs Attention spec whose trailered
/// commit merges completes on pull even when `gh pr list --search` returns an
/// open PR that does not name it — #2606 matched BUG-1994 only through a
/// review comment, and that hit used to hold the merge back. A real open PR
/// still holds (the BUG-1454 control below).
// trace:BUG-2134 | ai:claude
#[cfg_attr(
    windows,
    ignore = "the fake gh is a shebang script; Windows cannot execute it via shebang"
)]
#[test]
fn needs_attention_spec_completes_past_an_open_pr_that_does_not_name_it() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-1994", "Needs Attention");
    seed_spec_at(&store_path, "BUG-1454", "Needs Attention");
    run_git(
        &project_root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/aida.git",
        ],
    );
    let fake_gh = project_root.join("fake-gh");
    crate::test_exec::write_executable(
        &fake_gh,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo 'gh version test'; exit 0; fi\n\
         search=''\n\
         while [ $# -gt 0 ]; do\n\
         \tif [ \"$1\" = '--search' ]; then search=\"$2\"; fi\n\
         \tshift\n\
         done\n\
         case \"$search\" in\n\
         \tBUG-1994) echo '[{\"number\":2606,\"title\":\"fix(pr-ship): never None (BUG-1997)\",\"body\":\"\",\"headRefName\":\"bug-1997\"}]' ;;\n\
         \tBUG-1454) echo '[{\"number\":77,\"title\":\"part two (BUG-1454)\",\"body\":\"\",\"headRefName\":\"x\"}]' ;;\n\
         \t*) echo '[]' ;;\n\
         esac\n",
    );
    let _gh = crate::test_env::EnvVarGuard::set(
        "AIDA_TEST_GH_BINARY",
        fake_gh.to_string_lossy().as_ref(),
    );

    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    for (file, id) in [("a.txt", "BUG-1994"), ("b.txt", "BUG-1454")] {
        std::fs::write(project_root.join(file), "x\n").unwrap();
        run_git(&project_root, &["add", file]);
        run_git(
            &project_root,
            &["commit", "-m", &format!("fix: deliverable ({id}) (#12)")],
        );
    }

    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(has_flip(&flips, "BUG-1994"), "flips: {flips:?}");
    assert!(!has_flip(&flips, "BUG-1454"), "flips: {flips:?}");
    let after = storage.load().unwrap();
    assert_eq!(
        after.get_requirement_by_spec_id("BUG-1994").unwrap().status,
        RequirementStatus::Completed
    );
    assert_eq!(
        after.get_requirement_by_spec_id("BUG-1454").unwrap().status,
        RequirementStatus::NeedsAttention,
        "a PR that names the spec still holds it"
    );
}

/// BUG-2134: a merge commit whose body declares a non-completing slice
/// completes nothing, for a Needs Attention spec exactly as for an In Progress
/// one. The control spec, merged the ordinary way, completes in the same pass.
// trace:BUG-2134 | ai:claude
#[test]
fn non_completing_slice_merge_leaves_needs_attention_and_in_progress_open() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "TASK-9101", "Needs Attention");
    seed_spec_at(&store_path, "TASK-9102", "In Progress");
    seed_spec_at(&store_path, "TASK-9103", "Needs Attention");

    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    for (file, id, body) in [
        ("a.txt", "TASK-9101", "Non-completing slice."),
        ("b.txt", "TASK-9102", "aida: no-complete"),
        ("c.txt", "TASK-9103", "Ordinary merge."),
    ] {
        std::fs::write(project_root.join(file), "x\n").unwrap();
        run_git(&project_root, &["add", file]);
        run_git(
            &project_root,
            &[
                "commit",
                "-m",
                &format!("fix: slice ({id}) (#9)"),
                "-m",
                body,
            ],
        );
    }

    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    let after = storage.load().unwrap();
    let status = |id: &str| after.get_requirement_by_spec_id(id).unwrap().status.clone();
    assert!(!has_flip(&flips, "TASK-9101"), "flips: {flips:?}");
    assert!(!has_flip(&flips, "TASK-9102"), "flips: {flips:?}");
    assert_eq!(status("TASK-9101"), RequirementStatus::NeedsAttention);
    assert_eq!(status("TASK-9102"), RequirementStatus::InProgress);
    assert!(has_flip(&flips, "TASK-9103"), "control: flips: {flips:?}");
    assert_eq!(status("TASK-9103"), RequirementStatus::Completed);
}

/// BUG-2134: the marker is read from the body only — a subject is never a
/// declaration — and a mid-prose mention stays descriptive (BUG-1919 rules).
// trace:BUG-2134 | ai:claude
#[test]
fn commit_non_completing_marker_reads_the_body_only() {
    assert!(commit_declares_non_completing(
        "fix: slice (BUG-1) (#2)\n\nnon-completing slice\n"
    ));
    assert!(!commit_declares_non_completing("non-completing slice"));
    assert!(!commit_declares_non_completing(
        "fix: x (BUG-1) (#2)\n\nThis is not a non-completing slice of anything.\n"
    ));
}

/// BUG-2134: the open-PR hold names the status the spec keeps, and a held
/// Needs Attention spec gets the one-time triage prompt.
// trace:BUG-2134 | ai:claude
#[test]
fn open_pr_withheld_message_names_kept_status_and_prompts_triage() {
    let na = open_pr_withheld_message("BUG-1994", &RequirementStatus::NeedsAttention, 2606);
    assert!(
        na.contains("merged work references needs-attention spec BUG-1994: triage it"),
        "{na}"
    );
    assert!(na.contains("#2606"), "{na}");
    let ip = open_pr_withheld_message("BUG-7", &RequirementStatus::InProgress, 3);
    assert!(ip.contains("BUG-7 stays In Progress"), "{ip}");
    let done = open_pr_withheld_message("BUG-8", &RequirementStatus::Done, 4);
    assert!(done.contains("BUG-8 stays Done"), "{done}");
}

/// TASK-1765: a squash merge whose body declares a non-completing slice must
/// not complete the specs its review story covers (BUG-106 path), while an
/// ordinary merge of another covered PR still does.
// trace:TASK-1951 trace:TASK-1765 | ai:claude
#[test]
fn non_completing_merge_does_not_complete_review_story_covered_specs() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_cluster_pr_review_story(&store_path, "STORY-9201", 41, &["TASK-9201"]);
    seed_cluster_pr_review_story(&store_path, "STORY-9202", 42, &["TASK-9202"]);
    seed_cluster_pr_review_story(&store_path, "STORY-9203", 43, &["TASK-9203"]);
    seed_cluster_pr_review_story(&store_path, "STORY-9204", 44, &["TASK-9204"]);

    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    // PR-44 is merged the way `aida pr ship --no-complete` now writes it: the
    // commit bullets plus the appended declaration.
    // trace:TASK-1951 trace:TASK-1765 | ai:claude
    let shipped_body = crate::pr_cmd::non_completing_squash_body("* fix: part one\n\nDetail.");
    assert!(
        shipped_body.ends_with("\n\naida: no-complete"),
        "{shipped_body}"
    );
    for (file, subject, body) in [
        ("a.txt", "fix: cluster (#41)", "Non-completing slice."),
        ("b.txt", "fix: cluster (#42)", "Ordinary merge."),
        (
            "c.txt",
            "fix: cluster (Refs TASK-9203) (#43)",
            "Reference only.",
        ),
        ("d.txt", "fix: cluster (#44)", shipped_body.as_str()),
    ] {
        std::fs::write(project_root.join(file), "x\n").unwrap();
        run_git(&project_root, &["add", file]);
        run_git(&project_root, &["commit", "-m", subject, "-m", body]);
    }

    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    let after = storage.load().unwrap();
    let status = |id: &str| after.get_requirement_by_spec_id(id).unwrap().status.clone();
    assert!(!has_flip(&flips, "TASK-9201"), "flips: {flips:?}");
    assert_eq!(status("TASK-9201"), RequirementStatus::Done);
    assert!(has_flip(&flips, "TASK-9202"), "control: flips: {flips:?}");
    assert_eq!(status("TASK-9202"), RequirementStatus::Completed);
    // A `--no-complete` ship body is non-completing too.
    // trace:TASK-1951 trace:TASK-1765 | ai:claude
    assert!(!has_flip(&flips, "TASK-9204"), "flips: {flips:?}");
    assert_eq!(status("TASK-9204"), RequirementStatus::Done);
    // BUG-2696 D4: a `(Refs X)` landing completes a spec the implementer
    // already marked Done (declared complete for its scope); it no longer
    // strands it at Done. trace:BUG-2696 | ai:claude
    assert!(has_flip(&flips, "TASK-9203"), "flips: {flips:?}");
    assert_eq!(status("TASK-9203"), RequirementStatus::Completed);
}

/// TASK-2114: a squash subject that mixes a `(Refs A)` group with a
/// completion trailer `(B)` completes B but not A, on the covers path too,
/// even though the PR's review story implements both.
// trace:TASK-1951 trace:TASK-2114 | ai:claude
#[test]
fn covers_path_skips_a_refs_id_in_a_mixed_subject() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_cluster_pr_review_story(&store_path, "STORY-9211", 61, &["TASK-9211", "TASK-9212"]);
    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    std::fs::write(project_root.join("m.txt"), "x\n").unwrap();
    run_git(&project_root, &["add", "m.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            "fix: mixed (Refs TASK-9211) (TASK-9212) (#61)",
        ],
    );
    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(!has_flip(&flips, "TASK-9211"), "flips: {flips:?}");
    assert!(has_flip(&flips, "TASK-9212"), "flips: {flips:?}");
}

/// TASK-1765 (1): a merge the open-PR guard withheld is re-checked on every
/// later pull, so the spec completes once the holding PR closes, although
/// the merge commit has left the scan window by then.
// trace:TASK-1951 trace:TASK-1765 | ai:claude
#[test]
fn held_merge_completes_on_a_later_pull_after_the_holder_closes() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-9401", "Done");
    run_git(
        &project_root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/aida.git",
        ],
    );
    let open_flag = project_root.join("holder-open");
    std::fs::write(&open_flag, "").unwrap();
    let fake_gh = project_root.join("fake-gh");
    crate::test_exec::write_executable(
        &fake_gh,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo 'gh version test'; exit 0; fi\n\
             if [ -e '{flag}' ]; then\n\
             \techo '[{{\"number\":1980,\"title\":\"second deliverable (BUG-9401)\",\"body\":\"\"}}]'\n\
             else\n\
             \techo '[]'\n\
             fi\n",
            flag = open_flag.display()
        ),
    );
    let _gh = crate::test_env::EnvVarGuard::set(
        "AIDA_TEST_GH_BINARY",
        fake_gh.to_string_lossy().as_ref(),
    );
    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    std::fs::write(project_root.join("first.txt"), "first\n").unwrap();
    run_git(&project_root, &["add", "first.txt"]);
    run_git(
        &project_root,
        &["commit", "-m", "fix: first deliverable (BUG-9401)"],
    );
    let merge_sha = run_git(&project_root, &["rev-parse", "HEAD"]);

    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(!has_flip(&flips, "BUG-9401"), "held while PR #1980 is open");
    assert_eq!(
        crate::db_reconcile::load_held_completions(&project_root),
        vec![crate::db_reconcile::HeldCompletion {
            spec_id: "BUG-9401".into(),
            sha: merge_sha.clone(),
            open_pr: Some(1980),
            requires_done: Some(false),
            rejected: None,
        }]
    );

    // The holder closes; the next pull's window no longer holds the merge.
    std::fs::remove_file(&open_flag).unwrap();
    let flips = auto_bump_done_to_completed(&project_root, &store_path, Some(&merge_sha), &storage)
        .unwrap();
    assert!(
        has_flip(&flips, "BUG-9401"),
        "retried and completed: {flips:?}"
    );
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-9401")
            .unwrap()
            .status,
        RequirementStatus::Completed
    );
    assert!(crate::db_reconcile::load_held_completions(&project_root).is_empty());
}

/// BUG-2968: a project where Refs landings for `specs` are held by open PR
/// #6001. `close()` closes the holder.
// trace:BUG-2968 | ai:claude
struct HeldRefsFixture {
    _tmp: tempfile::TempDir,
    _gh: crate::test_env::EnvVarGuard,
    project_root: std::path::PathBuf,
    store_path: std::path::PathBuf,
    storage: Storage,
    open_flag: std::path::PathBuf,
    shas: Vec<String>,
}

// trace:BUG-2968 | ai:claude
impl HeldRefsFixture {
    /// Seed each spec In Progress and run `before_landing` on the store.
    fn new(specs: &[&str], before_landing: impl FnOnce(&Storage)) -> Self {
        crate::db_reconcile::HELD_RETRY_AUDIT.with(|log| log.borrow_mut().clear());
        let (tmp, project_root, store_path) = init_test_project();
        for spec in specs {
            seed_spec_at(&store_path, spec, "In Progress");
        }
        let storage = Storage::new(&store_path);
        before_landing(&storage);
        run_git(
            &project_root,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/aida.git",
            ],
        );
        let open_flag = project_root.join("holder-open");
        std::fs::write(&open_flag, "").unwrap();
        let title = specs
            .iter()
            .map(|s| format!("({s})"))
            .collect::<Vec<_>>()
            .join(" ");
        let fake_gh = project_root.join("fake-gh");
        crate::test_exec::write_executable(
            &fake_gh,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--version\" ]; then echo 'gh version test'; exit 0; fi\n\
                 if [ -e '{flag}' ]; then\n\
                 \techo '[{{\"number\":6001,\"title\":\"slice two {title}\",\"body\":\"\"}}]'\n\
                 else\n\
                 \techo '[]'\n\
                 fi\n",
                flag = open_flag.display()
            ),
        );
        let gh = crate::test_env::EnvVarGuard::set(
            "AIDA_TEST_GH_BINARY",
            fake_gh.to_string_lossy().as_ref(),
        );
        let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
        let mut shas = Vec::new();
        for spec in specs {
            let subject = format!("fix: promo (Refs {spec}) (#5968)");
            run_git(&project_root, &["commit", "--allow-empty", "-m", &subject]);
            shas.push(run_git(&project_root, &["rev-parse", "HEAD"]));
        }
        let fixture = Self {
            _tmp: tmp,
            _gh: gh,
            project_root,
            store_path,
            storage,
            open_flag,
            shas,
        };
        // Done before the landing: the first pull holds every landing.
        for spec in specs {
            if fixture.status(spec) != RequirementStatus::Done {
                fixture.set_status(spec, RequirementStatus::Done, "seed", -3600);
            }
        }
        let flips = fixture.pull(Some(&pre_sha));
        assert!(flips.is_empty(), "held while PR #6001 is open: {flips:?}");
        let held = crate::db_reconcile::load_held_completions(&fixture.project_root);
        assert_eq!(held.len(), specs.len(), "{held:?}");
        assert!(held.iter().all(|h| h.requires_done == Some(true)));
        fixture
    }

    fn pull(&self, pre_sha: Option<&str>) -> Vec<AutoBumpFlip> {
        auto_bump_done_to_completed(&self.project_root, &self.store_path, pre_sha, &self.storage)
            .unwrap()
    }

    fn close(&self) {
        std::fs::remove_file(&self.open_flag).unwrap();
    }

    /// Record a move to `to` by `author`, `shift_secs` from now.
    fn set_status(&self, spec: &str, to: RequirementStatus, author: &str, shift_secs: i64) {
        set_status_shifted(&self.storage, spec, to, author, shift_secs);
    }

    fn status(&self, spec: &str) -> RequirementStatus {
        self.storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id(spec)
            .unwrap()
            .status
            .clone()
    }

    fn held(&self) -> Vec<crate::db_reconcile::HeldCompletion> {
        crate::db_reconcile::load_held_completions(&self.project_root)
    }
}

// trace:BUG-2968 | ai:claude
fn set_status_shifted(
    storage: &Storage,
    spec: &str,
    to: RequirementStatus,
    author: &str,
    shift_secs: i64,
) {
    storage
        .update_atomically(|s| {
            let r = s.get_requirement_by_spec_id_mut(spec).unwrap();
            aida_core::conflict::set_status_recorded(r, to.clone(), author);
            let entry = r.history.last_mut().unwrap();
            entry.timestamp += chrono::Duration::seconds(shift_secs);
        })
        .unwrap();
}

/// Every held-retry audit line this thread emitted so far.
// trace:BUG-2968 | ai:claude
fn held_retry_audit() -> Vec<String> {
    crate::db_reconcile::HELD_RETRY_AUDIT.with(|log| log.borrow().clone())
}

/// Assert exactly one audit line, naming `sha` and `reason`.
// trace:BUG-2968 | ai:claude
fn assert_one_audit(spec: &str, sha: &str, reason: &str) {
    let lines = held_retry_audit();
    assert_eq!(lines.len(), 1, "audit lines: {lines:?}");
    let line = &lines[0];
    assert!(line.contains(spec), "{line}");
    assert!(line.contains(&sha[..7]), "names the merge SHA: {line}");
    assert!(line.contains(reason), "reason {reason:?}: {line}");
}

/// BUG-2968 (the BUG-2960 sequence): a Refs landing held by an open PR, then
/// a later lane publish sets Done again, then the PR closes unmerged. The
/// retry must not complete on that later Done. BUG-9682 is the control whose
/// Done predates the landing.
// trace:BUG-2968 | ai:claude
#[test]
fn bug_2968_held_refs_retry_ignores_a_done_set_after_the_hold() {
    let f = HeldRefsFixture::new(&["BUG-9681", "BUG-9682"], |_| {});
    let merge_sha = f.shas.last().unwrap().clone();
    // A later lane publish sets BUG-9681 Done; #6001 then closes unmerged.
    f.set_status("BUG-9681", RequirementStatus::InProgress, "lane", 60);
    f.set_status("BUG-9681", RequirementStatus::Done, "lane", 61);
    f.close();
    let flips = f.pull(Some(&merge_sha));
    assert!(!has_flip(&flips, "BUG-9681"), "flips: {flips:?}");
    assert!(has_flip(&flips, "BUG-9682"), "control: {flips:?}");
    assert_eq!(f.status("BUG-9681"), RequirementStatus::Done);
    assert_eq!(f.status("BUG-9682"), RequirementStatus::Completed);
    assert_one_audit(
        "BUG-9681",
        &f.shas[0],
        "its Done was set after that merge landed",
    );
}

/// BUG-2968 finding 4: the next pull's scan range still CONTAINS the held
/// SHA (the last-50 fallback with no saved scan base), so the Refs scan
/// re-offers it. The held verdict decides it before the spec-ID skip, and
/// keeps deciding it on a later wide rescan, with the audit emitted once.
// trace:BUG-2968 | ai:claude
#[test]
fn bug_2968_held_verdict_survives_scan_replay() {
    let f = HeldRefsFixture::new(&["BUG-9683"], |_| {});
    let held_sha = f.shas[0].clone();
    f.set_status("BUG-9683", RequirementStatus::InProgress, "lane", 60);
    f.set_status("BUG-9683", RequirementStatus::Done, "lane", 61);
    f.close();
    for _replay in 0..2 {
        let flips = f.pull(None);
        assert!(!has_flip(&flips, "BUG-9683"), "flips: {flips:?}");
        assert_eq!(f.status("BUG-9683"), RequirementStatus::Done);
        let held = f.held();
        assert_eq!(held.len(), 1, "verdict kept: {held:?}");
        assert_eq!(held[0].sha, held_sha);
        assert_eq!(
            held[0].rejected.as_deref(),
            Some("its Done was set after that merge landed")
        );
    }
    assert_one_audit(
        "BUG-9683",
        &held_sha,
        "its Done was set after that merge landed",
    );
}

/// BUG-2968 finding 5: a Done with no recorded transition (legacy or
/// imported) is no proof it existed when the held merge landed.
// trace:BUG-2968 | ai:claude
#[test]
fn bug_2968_historyless_done_does_not_complete_a_held_refs_retry() {
    let f = HeldRefsFixture::new(&["BUG-9684"], |storage| {
        storage
            .update_atomically(|s| {
                let r = s.get_requirement_by_spec_id_mut("BUG-9684").unwrap();
                r.set_status_from_str("Done");
                r.history.clear();
            })
            .unwrap();
    });
    f.close();
    let flips = f.pull(Some(&f.shas[0]));
    assert!(!has_flip(&flips, "BUG-9684"), "flips: {flips:?}");
    assert_eq!(f.status("BUG-9684"), RequirementStatus::Done);
    assert_one_audit(
        "BUG-9684",
        &f.shas[0],
        "its Done has no recorded transition",
    );
}

/// Record an auto-bump Done on `spec` written by merge processing for
/// `merge_sha` (the Draft → Done landing writer, with its note).
// trace:BUG-2968 | ai:claude
fn auto_bump_done_for_merge(storage: &Storage, spec: &str, merge_sha: &str) {
    set_status_shifted(storage, spec, RequirementStatus::Draft, "lane", 0);
    storage
        .update_atomically(|s| {
            let r = s.get_requirement_by_spec_id_mut(spec).unwrap();
            crate::db_reconcile::apply_draft_landed_flip(r, merge_sha, chrono::Utc::now());
        })
        .unwrap();
}

/// BUG-2968 finding 5: an auto-bump Done that merge processing wrote for
/// ANOTHER merge is not the held merge's evidence.
// trace:BUG-2968 | ai:claude
#[test]
fn bug_2968_other_merge_auto_bump_done_does_not_complete_a_held_refs_retry() {
    let f = HeldRefsFixture::new(&["BUG-9685"], |_| {});
    auto_bump_done_for_merge(&f.storage, "BUG-9685", &"e".repeat(40));
    f.close();
    let flips = f.pull(Some(&f.shas[0]));
    assert!(!has_flip(&flips, "BUG-9685"), "flips: {flips:?}");
    assert_eq!(f.status("BUG-9685"), RequirementStatus::Done);
    assert_one_audit(
        "BUG-9685",
        &f.shas[0],
        "its Done was written by merge processing for a different merge",
    );
}

/// BUG-2968 finding 5 control: an auto-bump Done that merge processing wrote
/// for exactly the held SHA completes the retry.
// trace:BUG-2968 | ai:claude
#[test]
fn bug_2968_same_sha_auto_bump_done_completes_a_held_refs_retry() {
    let f = HeldRefsFixture::new(&["BUG-9686"], |_| {});
    auto_bump_done_for_merge(&f.storage, "BUG-9686", &f.shas[0]);
    f.close();
    let flips = f.pull(Some(&f.shas[0]));
    assert!(has_flip(&flips, "BUG-9686"), "flips: {flips:?}");
    assert_eq!(f.status("BUG-9686"), RequirementStatus::Completed);
    assert!(held_retry_audit().is_empty(), "{:?}", held_retry_audit());
    assert!(f.held().is_empty());
}

/// BUG-2968 finding 6 / review finding 2: when the merge's landing time
/// cannot be read, the audit reports the lookup failure (not a Done after
/// the landing) and the retry stays eligible; the next pull completes it.
// trace:BUG-2968 | ai:claude
#[test]
fn bug_2968_unavailable_merge_time_keeps_the_held_retry() {
    let f = HeldRefsFixture::new(&["BUG-9687"], |_| {});
    f.close();
    crate::db_reconcile::FAIL_HELD_MERGE_TIME_LOOKUP.with(|c| c.set(true));
    let flips = f.pull(Some(&f.shas[0]));
    crate::db_reconcile::FAIL_HELD_MERGE_TIME_LOOKUP.with(|c| c.set(false));
    assert!(!has_flip(&flips, "BUG-9687"), "flips: {flips:?}");
    assert_eq!(f.status("BUG-9687"), RequirementStatus::Done);
    assert_one_audit(
        "BUG-9687",
        &f.shas[0],
        "could not read when that merge landed",
    );
    assert!(
        !held_retry_audit()[0].contains("set after"),
        "{:?}",
        held_retry_audit()
    );
    let held = f.held();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].rejected, None, "not a verdict: {held:?}");

    let flips = f.pull(Some(&f.shas[0]));
    assert!(has_flip(&flips, "BUG-9687"), "revalidated: {flips:?}");
    assert_eq!(f.status("BUG-9687"), RequirementStatus::Completed);
    assert!(f.held().is_empty());
}

/// TASK-1618: the slice-subject exclusion applies to rebased slice commits
/// only. A squash merge (`(#N)` subject) of a module extraction or of the
/// final `[N/N]` slice completes its trailer spec; an unfinished `[k/N]`
/// squash and a rebased slice commit still do not.
// trace:TASK-1951 trace:TASK-1618 | ai:claude
#[test]
fn slice_subject_exclusion_is_scoped_to_rebased_commits() {
    let (_tmp, project_root, store_path) = init_test_project();
    for id in ["TASK-9301", "TASK-9302", "TASK-9303", "TASK-9304"] {
        seed_spec_at(&store_path, id, "Done");
    }
    let pre_sha = run_git(&project_root, &["rev-parse", "HEAD"]);
    for (file, subject) in [
        (
            "a.txt",
            "refactor(cli-lib): extract foo.rs (TASK-9301) (#51)",
        ),
        ("b.txt", "[3/3] feat: last slice (TASK-9302) (#52)"),
        ("c.txt", "[1/3] feat: first slice (TASK-9303) (#53)"),
        ("d.txt", "refactor(cli-lib): extract bar.rs (TASK-9304)"),
    ] {
        std::fs::write(project_root.join(file), "x\n").unwrap();
        run_git(&project_root, &["add", file]);
        run_git(&project_root, &["commit", "-m", subject]);
    }

    let storage = Storage::new(&store_path);
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(has_flip(&flips, "TASK-9301"), "flips: {flips:?}");
    assert!(has_flip(&flips, "TASK-9302"), "flips: {flips:?}");
    assert!(!has_flip(&flips, "TASK-9303"), "flips: {flips:?}");
    assert!(!has_flip(&flips, "TASK-9304"), "flips: {flips:?}");
}

// Fake GitLab search deliberately excludes source_branch, as the REST API does.
// trace:BUG-2516 | ai:codex
fn bug_2516_write_glab(bin: &std::path::Path, rows: &[serde_json::Value]) {
    bug_2516_write_glab_pages(bin, rows, false);
}

// trace:BUG-2516 | ai:codex
fn bug_2516_write_glab_pages(bin: &std::path::Path, rows: &[serde_json::Value], fail_second: bool) {
    let rows = serde_json::to_string(rows).unwrap();
    let fail_second = if fail_second { "True" } else { "False" };
    crate::test_exec::write_executable(
        &bin.join("glab"),
        format!(
            r#"#!/usr/bin/python3
import json, sys
from pathlib import Path
if sys.argv[1:] == ['--version']:
    print('glab-test')
    sys.exit(0)
if 'state=opened' not in sys.argv or 'per_page=100' not in sys.argv:
    sys.exit(1)
rows = json.loads('{rows}')
for arg in sys.argv[1:]:
    if arg.startswith('search='):
        term = arg.split('=', 1)[1].lower()
        rows = [r for r in rows if term in (r.get('title', '') + ' ' + (r.get('description') or '')).lower()]
page = int(next(arg.split('=', 1)[1] for arg in sys.argv if arg.startswith('page=')))
with Path(__file__).with_suffix('.pages').open('a') as log:
    print(page, file=log)
if page == 2 and {fail_second}:
    print('second page failed', file=sys.stderr)
    sys.exit(1)
print(json.dumps(rows[(page - 1) * 100:page * 100]))
"#
        ),
    );
}

// trace:BUG-2516 | ai:codex
#[test]
fn bug_2516_gitlab_pull_completion_trailers() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, store_path) = init_test_project();
    let remote = root.join("remote.git");
    run_git(
        &root,
        &[
            "clone",
            "--bare",
            root.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    run_git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"gitlab\"\n",
    )
    .unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    bug_2516_write_glab(&bin, &{
        let mut rows = vec![
            serde_json::json!({
                "iid": 2, "title": "unrelated", "description": "",
                "source_branch": "other", "state": "opened"
            });
            99
        ];
        rows.push(serde_json::json!({
            "iid": 3, "title": "follow-up", "description": "",
            "source_branch": "fix/bug-2518-rework", "state": "opened"
        }));
        rows
    });
    let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
    seed_spec_at(&store_path, "BUG-2516", "InProgress");
    seed_spec_at(&store_path, "BUG-2517", "InProgress");
    seed_spec_at(&store_path, "BUG-2518", "InProgress");
    let pre = run_git(&root, &["rev-parse", "HEAD"]);
    run_git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "fix: completing squash (BUG-2516, BUG-2518)",
        ],
    );
    let completing_sha = run_git(&root, &["rev-parse", "HEAD"]);
    run_git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "fix: partial squash (Refs BUG-2517)",
        ],
    );
    let storage = Storage::new(&store_path);
    run_git(&root, &["push", "origin", "main"]);
    run_git(&root, &["reset", "--hard", &pre]);
    crate::store_push_pull::handle_pull_command(&store_path, false, false, true, true, false)
        .unwrap();
    let store = storage.load().unwrap();
    let completed = store.get_requirement_by_spec_id("BUG-2516").unwrap();
    assert_eq!(completed.status, RequirementStatus::Completed);
    assert_eq!(
        completed
            .implementation_info
            .as_ref()
            .unwrap()
            .completion_sha
            .as_deref(),
        Some(completing_sha.as_str())
    );
    assert_eq!(
        store.get_requirement_by_spec_id("BUG-2517").unwrap().status,
        // trace:BUG-2549 | ai:codex — the Refs slice leaves unheld work retryable.
        RequirementStatus::Approved
    );
    assert_eq!(
        store.get_requirement_by_spec_id("BUG-2518").unwrap().status,
        RequirementStatus::InProgress,
        "branch-only open MR must prevent completion after pull"
    );
}

// trace:BUG-2516 | ai:codex
#[test]
fn bug_2516_gitlab_open_or_unreadable_changes_preserve() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, _store_path) = init_test_project();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"gitlab\"\n",
    )
    .unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
    for response in [
        "exit 1",
        "printf ''",
        "echo garbage",
        "echo '{}'",
        "echo '[{}]'",
        "echo '[{\"iid\":0}]'",
    ] {
        crate::test_exec::write_executable(&bin.join("glab"), format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo glab-test; exit 0; fi\n{response}\n"));
        assert_eq!(
            specs_with_open_prs(&root, ["BUG-2516".into()]),
            None,
            "{response}"
        );
    }
    crate::test_exec::write_executable(
        &bin.join("glab"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo glab-test; exit 0; fi\necho '[{\"iid\":2,\"title\":\"another deliverable (BUG-2516)\",\"description\":null,\"source_branch\":\"other\"}]'\n",
    );
    assert_eq!(
        specs_with_open_prs(&root, ["BUG-2516".into()]),
        Some(std::collections::BTreeMap::from([("BUG-2516".into(), 2)]))
    );
}

// trace:BUG-2516 | ai:codex
#[test]
fn bug_2516_gitlab_search_contains_spec_across_whole_page() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, _store_path) = init_test_project();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"gitlab\"\n",
    )
    .unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
    let miss = serde_json::json!({
        "iid": 2, "title": "follow-up from TASK-999",
        "description": "follow-up from TASK-999", "source_branch": "task-999",
        "state": "opened"
    });
    let check = |rows: Vec<serde_json::Value>, expected| {
        bug_2516_write_glab(&bin, &rows);
        assert_eq!(specs_with_open_prs(&root, ["BUG-2516".into()]), expected);
    };
    check(vec![miss.clone()], Some(std::collections::BTreeMap::new()));
    for (title, description, branch) in [
        ("follow-up for bUg-2516", "", "follow-up"),
        ("fix (TASK-999)", "follow-up for bug-2516", "other"),
        ("fix (TASK-999)", "", "prefixbug-2516suffix"),
    ] {
        check(
            vec![
                miss.clone(),
                serde_json::json!({
                    "iid": 3, "title": title, "description": description,
                    "source_branch": branch, "state": "opened"
                }),
            ],
            Some(std::collections::BTreeMap::from([("BUG-2516".into(), 3)])),
        );
    }
    // Missing or malformed evidence must preserve status, even after a match.
    for field in ["description", "source_branch"] {
        for invalid in [
            None,
            Some(serde_json::json!(42)),
            Some(serde_json::json!({})),
            Some(serde_json::Value::Null),
        ] {
            if field == "description" && invalid == Some(serde_json::Value::Null) {
                continue;
            }
            let mut incomplete = miss.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            if let Some(value) = invalid {
                incomplete[field] = value;
            }
            check(vec![incomplete.clone()], None);
            check(
                vec![
                    serde_json::json!({
                        "iid": 3, "title": "BUG-2516", "description": "",
                        "source_branch": "other", "state": "opened"
                    }),
                    incomplete,
                ],
                None,
            );
        }
    }
    let mut null_description = miss.clone();
    null_description["description"] = serde_json::Value::Null;
    check(
        vec![null_description.clone()],
        Some(std::collections::BTreeMap::new()),
    );
    null_description["source_branch"] = serde_json::json!("BUG-2516");
    check(
        vec![null_description],
        Some(std::collections::BTreeMap::from([("BUG-2516".into(), 2)])),
    );
    // A full nonmatching page needs the empty second page to establish clear.
    check(
        vec![miss.clone(); 100],
        Some(std::collections::BTreeMap::new()),
    );
    let mut rows = vec![miss; 100];
    rows.push(serde_json::json!({
        "iid": 3, "title": "follow-up", "description": "",
        "source_branch": "fix/bug-2516-rework", "state": "opened"
    }));
    check(
        rows.clone(),
        Some(std::collections::BTreeMap::from([("BUG-2516".into(), 3)])),
    );
    bug_2516_write_glab_pages(&bin, &rows, true);
    assert_eq!(specs_with_open_prs(&root, ["BUG-2516".into()]), None);
}

// trace:BUG-2516 | ai:codex
#[test]
fn bug_2516_gitlab_pagination_requires_readable_final_page() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, _store_path) = init_test_project();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
    let rows: Vec<_> = (1..=100)
        .map(|iid| {
            serde_json::json!({
                "iid": iid, "title": "unrelated", "description": "",
                "source_branch": format!("task-{iid}"), "state": "opened"
            })
        })
        .collect();
    use crate::forge::{ChangeLookup, Forge, GitLabForge};
    let provider = GitLabForge::new(&root);
    let log = bin.join("glab.pages");
    let assert_pages = || {
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "1\n2\n");
        std::fs::remove_file(&log).unwrap();
    };
    bug_2516_write_glab(&bin, &rows);
    assert!(matches!(
        provider.change_for_spec("BUG-2516").unwrap(),
        ChangeLookup::NoChange
    ));
    assert_pages();

    let mut owning = rows.clone();
    owning.push(serde_json::json!({
        "iid": 101, "title": "unrelated", "description": "",
        "source_branch": "fix/bug-2516-rework", "state": "opened"
    }));
    bug_2516_write_glab(&bin, &owning);
    assert!(
        matches!(provider.change_for_spec("BUG-2516").unwrap(), ChangeLookup::Found(change) if change.id == 101)
    );
    assert_pages();

    bug_2516_write_glab_pages(&bin, &rows, true);
    assert!(matches!(
        provider.change_for_spec("BUG-2516").unwrap(),
        ChangeLookup::CliFailed(_)
    ));
    assert_pages();

    // Exit success with a truncated page is still unknown, never absence.
    let script = std::fs::read_to_string(bin.join("glab")).unwrap().replace(
        "print('second page failed', file=sys.stderr)\n    sys.exit(1)",
        "print('[{')\n    sys.exit(0)",
    );
    crate::test_exec::write_executable(&bin.join("glab"), script);
    assert!(matches!(
        provider.change_for_spec("BUG-2516").unwrap(),
        ChangeLookup::CliFailed(_)
    ));
    assert_pages();
}

// trace:BUG-2593 | ai:codex
#[test]
fn db_reconcile_unrelated_101_commit_pr_allows_completion() {
    db_reconcile_refs_observation_case("truncated");
}

// trace:BUG-2593 | ai:codex
#[test]
fn db_reconcile_failed_graphql_uses_rest_completion_evidence() {
    db_reconcile_refs_observation_case("graphql-failed");
}

// trace:BUG-2593 | ai:codex
#[test]
fn db_reconcile_malformed_graphql_uses_rest_completion_evidence() {
    db_reconcile_refs_observation_case("graphql-malformed");
}

// trace:BUG-2593 | ai:codex
#[test]
fn db_reconcile_graphql_errors_use_rest_completion_evidence() {
    db_reconcile_refs_observation_case("graphql-errors");
}

// trace:BUG-2593 | ai:codex
#[test]
fn db_reconcile_unknown_refs_preserves_ordinary_completion() {
    db_reconcile_refs_observation_case("all-failed");
}

fn db_reconcile_refs_observation_case(mode: &str) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root, _) = init_test_project();
    run_git(
        &root,
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );
    let store_path = root.join(".aida-store");
    std::fs::create_dir_all(store_path.join("objects")).unwrap();
    run_git(
        &store_path,
        &["init", "--initial-branch=aida-store", "--quiet"],
    );
    run_git(&store_path, &["config", "user.email", "test@example.com"]);
    run_git(&store_path, &["config", "user.name", "Test"]);
    std::fs::write(store_path.join("objects/.keep"), "").unwrap();
    run_git(&store_path, &["add", "-A"]);
    run_git(&store_path, &["commit", "-qm", "init store"]);
    let node = aida_core::work_binding::bootstrap(&store_path)
        .unwrap()
        .unwrap()
        .node_id;
    let partial = format!("BUG-{node}-001");
    let completing = format!("BUG-{node}-002");
    seed_spec_at(&store_path, &partial, "InProgress");
    seed_spec_at(&store_path, &completing, "Done");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/usr/bin/python3
import json, sys
args = sys.argv[1:]
head = format(101, '040x')
if args == ['--version']:
    print('gh version 2.0.0')
elif args[:2] == ['pr', 'list']:
    if '-q' in args:
        print('7\tunrelated\thttps://github.com/o/r/pull/7\tother')
    else:
        print(json.dumps([{'number':7,'title':'unrelated','body':'','headRefName':'other','state':'OPEN'}]))
elif 'graphql' in args:
    print(json.dumps({'data':{'repository':{'p7':{'headRefOid':head,'commits':{'totalCount':101,'nodes':[]}}}}}))
elif any('/pulls/7/commits?' in a for a in args):
    page = 2 if any('page=2' in a for a in args) else 1
    print(json.dumps([{'sha':format(n,'040x'),'commit':{'message':'unrelated work'}} for n in (range(1,101) if page == 1 else [101])]))
elif any(a.endswith('/pulls/7') for a in args):
    print(json.dumps({'commits':101,'head':{'sha':head}}))
else:
    print('unexpected request: '+repr(args), file=sys.stderr)
    sys.exit(1)
"#,
    );
    let script = std::fs::read_to_string(&gh).unwrap();
    let script = if mode == "graphql-malformed" {
        script.replace(
            "elif 'graphql' in args:\n",
            "elif 'graphql' in args:\n    print('invalid JSON')\n    sys.exit(0)\n",
        )
    } else if mode == "graphql-errors" {
        script.replace("elif 'graphql' in args:\n", "elif 'graphql' in args:\n    print(json.dumps({'errors':[{'message':'quota exhausted'}]}))\n    sys.exit(0)\n")
    } else if mode != "truncated" {
        script.replace(
            "elif 'graphql' in args:\n",
            "elif 'graphql' in args:\n    sys.exit(1)\n",
        )
    } else {
        script
    };
    let script = if mode == "all-failed" {
        script.replace("    page = 2", "    sys.exit(1)\n    page = 2")
    } else {
        script
    };
    crate::test_exec::write_executable(&gh, &script);
    let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
    run_git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            &format!("fix: partial (Refs {partial})"),
        ],
    );
    run_git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            &format!("fix: complete ({completing})"),
        ],
    );
    let snapshot = Storage::new(&store_path).load().unwrap();
    let observation =
        crate::pr_lookup::reference_specs_with_open_prs(&root, &[partial.clone()], &snapshot);
    if mode == "all-failed" {
        assert!(observation.is_err());
    } else {
        assert!(observation.unwrap().is_empty());
    }
    crate::store_push_pull::run_deferred_code_reconcile(&root, &store_path, None, true, false);
    let store = Storage::new(&store_path).load().unwrap();
    assert_eq!(
        store
            .get_requirement_by_spec_id(&completing)
            .unwrap()
            .status,
        RequirementStatus::Completed
    );
    assert_eq!(
        store.get_requirement_by_spec_id(&partial).unwrap().status,
        if mode == "all-failed" {
            RequirementStatus::InProgress
        } else {
            RequirementStatus::Approved
        }
    );
    // Completion itself changes the store HEAD. The following idle scan
    // checkpoints that settled snapshot rather than claiming it was swept.
    crate::store_push_pull::run_deferred_code_reconcile(&root, &store_path, None, true, false);
    assert_eq!(
        crate::store_pull_coalesce::reconcile_is_current(&root, &store_path),
        mode != "all-failed"
    );
}

// trace:BUG-2635 | ai:codex
#[test]
fn bug_2635_in_progress_auto_completion_records_round_warning() {
    let (_tmp, root, _) = init_test_project();
    let mut req = Requirement::new("active round".into(), String::new());
    req.status = RequirementStatus::InProgress;
    let sha = aida_core::git_ops::head_sha(&root).unwrap();
    let flip = AutoBumpFlip::new("BUG-2635".into(), sha, req.status.clone());
    assert!(apply_auto_bump_flip(
        &mut req,
        &flip,
        chrono::Utc::now(),
        &root
    ));
    assert!(req
        .comments
        .iter()
        .any(|c| c.content.contains("Auto-completion warning:")));
}

fn land(project_root: &std::path::Path, file: &str, subject: &str) {
    std::fs::write(project_root.join(file), subject).unwrap();
    run_git(project_root, &["add", file]);
    run_git(project_root, &["commit", "-m", subject]);
}

fn status_of(storage: &Storage, id: &str) -> RequirementStatus {
    storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id(id)
        .unwrap()
        .status
        .clone()
}

/// BUG-2696 AC2: a Done spec completes when its commit lands, whether the
/// trailer is `(SPEC)` or `(Refs SPEC)`.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_done_spec_completes_on_completing_and_refs_landings() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_done_spec(&store_path, "BUG-9101");
    seed_done_spec(&store_path, "BUG-9102");
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    land(&project_root, "a.txt", "fix: whole fix (BUG-9101) (#71)");
    land(
        &project_root,
        "b.txt",
        "fix: whole fix (Refs BUG-9102) (#72)",
    );
    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    let mut ids: Vec<_> = flips.iter().map(|f| f.spec_id.clone()).collect();
    ids.sort();
    assert_eq!(ids, ["BUG-9101", "BUG-9102"]);
    for id in ["BUG-9101", "BUG-9102"] {
        assert_eq!(
            status_of(&storage, id),
            RequirementStatus::Completed,
            "{id}"
        );
    }
}

/// BUG-2696 AC3: a Refs landing on a spec that is not Done leaves it open and
/// records one visible note per landing, however often the scan replays.
/// A numbered non-final slice never completes even a Done spec.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_refs_landing_on_open_spec_stays_open_with_one_note() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-9103", "Approved");
    seed_done_spec(&store_path, "BUG-9104");
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    land(
        &project_root,
        "c.txt",
        "fix: first slice (Refs BUG-9103) (#73)",
    );
    land(
        &project_root,
        "d.txt",
        "[1/3] fix: slice one (Refs BUG-9104)",
    );
    let storage = Storage::new(store_path.clone());
    for scan_base in [Some(pre_sha.as_str()), None] {
        let flips =
            auto_bump_done_to_completed(&project_root, &store_path, scan_base, &storage).unwrap();
        assert!(flips.is_empty(), "{flips:?}");
    }
    assert_eq!(status_of(&storage, "BUG-9103"), RequirementStatus::Approved);
    assert_eq!(status_of(&storage, "BUG-9104"), RequirementStatus::Done);
    let store = storage.load().unwrap();
    let notes: Vec<_> = store
        .get_requirement_by_spec_id("BUG-9103")
        .unwrap()
        .comments
        .iter()
        .filter(|c| c.content.contains(crate::db_reconcile::REFS_LANDING_MARKER))
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].content.contains("stays open"));
}

/// BUG-2696 AC6 (regression): a spec with a recorded slice plan whose first
/// slice lands stays open. The completing-looking push is partial because a
/// child slice is outstanding, so it never sets Done, and the landing that
/// follows leaves the spec open.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_sliced_spec_first_slice_landing_stays_open() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "STORY-9105", "In Progress");
    seed_spec_at(&store_path, "TASK-9106", "Approved");
    let storage = Storage::new(store_path.clone());
    storage
        .update_atomically(|s| {
            let child = s.get_requirement_by_spec_id("TASK-9106").unwrap().id;
            s.get_requirement_by_spec_id_mut("STORY-9105")
                .unwrap()
                .relationships
                .push(aida_core::Relationship {
                    rel_type: aida_core::RelationshipType::Parent,
                    target_id: child,
                    created_at: None,
                    created_by: None,
                });
        })
        .unwrap();
    let store = storage.load().unwrap();
    assert!(!crate::publication_completion::completes_spec(
        Some(&store),
        "STORY-9105",
        false
    ));
    assert!(!crate::publication_completion::mark_done_after_push_in(
        &storage,
        "STORY-9105",
        "feat: slice one (STORY-9105)",
        "abc"
    )
    .unwrap());
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    land(
        &project_root,
        "e.txt",
        "feat: slice one (Refs STORY-9105) (#75)",
    );
    auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    let after = status_of(&storage, "STORY-9105");
    assert!(
        !matches!(
            after,
            RequirementStatus::Done | RequirementStatus::Completed
        ),
        "{after:?}"
    );
}

/// BUG-2696 round 7 (finding 1, AC6): a committed seat slice titled as a
/// completion, `feat: slice one (STORY-…)`, lands on a parent whose child
/// slice is still outstanding. The host's push verdict is partial, so the
/// spec is not Done; and the landing — a bare subject trailer, and the same
/// completion trailer retained in a squash body — never completes it either.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_committed_completing_slice_with_open_child_never_completes_at_landing() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "STORY-9107", "In Progress");
    seed_spec_at(&store_path, "TASK-9108", "Approved");
    let storage = Storage::new(store_path.clone());
    link_parent(&storage, "STORY-9107", "TASK-9108");
    let subject = "feat: slice one (STORY-9107)";
    let verdict = crate::publication_completion::push_completion_with(
        &storage,
        "STORY-9107",
        subject,
        "abc",
        || {},
    )
    .unwrap();
    assert!(!verdict.completes, "{verdict:?}");
    let store = storage.load().unwrap();
    assert_eq!(
        crate::ship_from_seat::aligned_title(
            Some(&store),
            subject,
            "STORY-9107",
            subject,
            verdict.completes
        )
        .as_deref(),
        Some("feat: slice one (Refs STORY-9107)")
    );
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    // Even if a completing subject reached main (title not yet retitled),
    // and a squash body retains the completion trailer:
    land(&project_root, "h.txt", "feat: slice one (STORY-9107) (#77)");
    std::fs::write(project_root.join("i.txt"), "i").unwrap();
    run_git(&project_root, &["add", "i.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            "feat: slice one (Refs STORY-9107) (#78)",
            "-m",
            "* feat: slice one (STORY-9107)",
        ],
    );
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(flips.iter().all(|f| f.spec_id != "STORY-9107"), "{flips:?}");
    // (Reference recovery may return the In Progress spec to Approved.)
    let after = status_of(&storage, "STORY-9107");
    assert!(
        !matches!(
            after,
            RequirementStatus::Done | RequirementStatus::Completed
        ),
        "{after:?}"
    );
    // Once the child is terminal, a completing landing completes again.
    mutate_spec(&store_path, "TASK-9108", |r| {
        r.status = RequirementStatus::Completed
    });
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(flips.iter().any(|f| f.spec_id == "STORY-9107"), "{flips:?}");
}

/// BUG-2696 round 7 (finding 1, A2): the declaration passes on the unlocked
/// snapshot, but a child slice is added before the locked Done write. The
/// verdict is partial (title → Refs), the spec is not Done, and the landing
/// of the completing commit does not complete the parent.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_lock_time_graph_change_publication_then_landing_stays_open() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "STORY-9109", "In Progress");
    seed_spec_at(&store_path, "TASK-9110", "Approved");
    let storage = Storage::new(store_path.clone());
    let subject = "feat: whole thing (STORY-9109)";
    let verdict = crate::publication_completion::push_completion_with(
        &storage,
        "STORY-9109",
        subject,
        "abc",
        || link_parent(&storage, "STORY-9109", "TASK-9110"),
    )
    .unwrap();
    assert!(!verdict.completes && !verdict.moved, "{verdict:?}");
    let store = storage.load().unwrap();
    assert_eq!(
        crate::ship_from_seat::aligned_title(
            Some(&store),
            subject,
            "STORY-9109",
            subject,
            verdict.completes
        )
        .as_deref(),
        Some("feat: whole thing (Refs STORY-9109)")
    );
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    land(
        &project_root,
        "j.txt",
        "feat: whole thing (STORY-9109) (#79)",
    );
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(flips.iter().all(|f| f.spec_id != "STORY-9109"), "{flips:?}");
    let after = status_of(&storage, "STORY-9109");
    assert!(
        !matches!(
            after,
            RequirementStatus::Done | RequirementStatus::Completed
        ),
        "{after:?}"
    );
}

/// BUG-2696 round 7 (finding 2, AC3): a refused Refs-landing note write
/// leaves the scan incomplete (no checkpoint, the pending scan base stays),
/// and the retry with unchanged inputs writes exactly one durable note.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_refused_refs_note_write_keeps_the_scan_retryable() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-9113", "Approved");
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    land(
        &project_root,
        "k.txt",
        "fix: first slice (Refs BUG-9113) (#80)",
    );
    let storage = Storage::new(store_path.clone());
    struct Refuse;
    impl Drop for Refuse {
        fn drop(&mut self) {
            crate::db_reconcile::REFUSE_REFS_NOTE_WRITE.with(|r| r.set(false));
        }
    }
    {
        let _refuse = Refuse;
        crate::db_reconcile::REFUSE_REFS_NOTE_WRITE.with(|r| r.set(true));
        for scan_base in [Some(pre_sha.as_str()), None] {
            let (flips, scanned) = crate::db_reconcile::auto_bump_done_to_completed_with(
                &project_root,
                &store_path,
                scan_base,
                &storage,
                true,
            )
            .unwrap();
            assert!(flips.is_empty(), "{flips:?}");
            assert!(
                !scanned,
                "a refused note write must not checkpoint the scan"
            );
        }
        assert_eq!(refs_notes(&storage, "BUG-9113"), 0);
    }
    for _ in 0..2 {
        let (_, scanned) = crate::db_reconcile::auto_bump_done_to_completed_with(
            &project_root,
            &store_path,
            Some(&pre_sha),
            &storage,
            true,
        )
        .unwrap();
        assert!(scanned);
    }
    assert_eq!(refs_notes(&storage, "BUG-9113"), 1);
    assert_eq!(status_of(&storage, "BUG-9113"), RequirementStatus::Approved);
}

fn link_parent(storage: &Storage, parent: &str, child: &str) {
    storage
        .update_atomically(|s| {
            let child = s.get_requirement_by_spec_id(child).unwrap().id;
            s.get_requirement_by_spec_id_mut(parent)
                .unwrap()
                .relationships
                .push(aida_core::Relationship {
                    rel_type: aida_core::RelationshipType::Parent,
                    target_id: child,
                    created_at: None,
                    created_by: None,
                });
        })
        .unwrap();
}

fn refs_notes(storage: &Storage, id: &str) -> usize {
    storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id(id)
        .unwrap()
        .comments
        .iter()
        .filter(|c| c.content.contains(crate::db_reconcile::REFS_LANDING_MARKER))
        .count()
}

/// BUG-2696 F5 (AC3): notification is independent of completion
/// eligibility. A numbered non-final slice and a commit carrying the explicit
/// non-completing marker both leave an open (Approved) spec open AND noted.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_f5_numbered_slices_and_no_complete_markers_are_noted() {
    let (_tmp, project_root, store_path) = init_test_project();
    seed_spec_at(&store_path, "BUG-9111", "Approved");
    seed_spec_at(&store_path, "BUG-9112", "Approved");
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    land(
        &project_root,
        "f.txt",
        "[1/3] fix: slice one (Refs BUG-9111)",
    );
    std::fs::write(project_root.join("g.txt"), "g").unwrap();
    run_git(&project_root, &["add", "g.txt"]);
    run_git(
        &project_root,
        &[
            "commit",
            "-m",
            "fix: groundwork (Refs BUG-9112) (#76)",
            "-m",
            "aida: no-complete",
        ],
    );
    let storage = Storage::new(store_path.clone());
    let flips =
        auto_bump_done_to_completed(&project_root, &store_path, Some(&pre_sha), &storage).unwrap();
    assert!(flips.is_empty(), "{flips:?}");
    for id in ["BUG-9111", "BUG-9112"] {
        assert_eq!(status_of(&storage, id), RequirementStatus::Approved, "{id}");
        assert_eq!(
            refs_notes(&storage, id),
            1,
            "{id} must carry one triage note"
        );
    }
}

/// BUG-2696 F6 (AC5): a landing completion whose shared-store push is
/// rejected stays owed. The scan reports it unconfirmed (no checkpoint), a
/// later scan with nothing new to write retries the push, and once the remote
/// accepts it another host sees the spec Completed.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_f6_rejected_store_push_is_retried_until_confirmed() {
    let (tmp, project_root, _yaml) = init_test_project();
    let remote = tmp.path().join("store-origin.git");
    run_git(
        tmp.path(),
        &["init", "--bare", "--quiet", "store-origin.git"],
    );
    let store = tmp.path().join("shared-store");
    std::fs::create_dir_all(&store).unwrap();
    let storage = crate::test_env::home_fixture_storage(&store);
    aida_core::git_ops::configure_user(&store, "fixture", "fixture@localhost").unwrap();
    let mut req = aida_core::Requirement::new("landing".into(), String::new());
    req.spec_id = Some("BUG-9121".into());
    req.req_type = RequirementType::Bug;
    req.status = RequirementStatus::Done;
    storage
        .update_atomically(|s| s.requirements.push(req.clone()))
        .unwrap();
    run_git(&store, &["add", "-A"]);
    if !run_git(&store, &["status", "--porcelain"]).is_empty() {
        run_git(&store, &["commit", "-qm", "seed BUG-9121"]);
    }
    run_git(
        &store,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let branch = run_git(&store, &["symbolic-ref", "--short", "HEAD"]);
    run_git(&store, &["push", "--quiet", "origin", &branch]);
    // The shared remote rejects every push for now.
    let hook = remote.join("hooks/pre-receive");
    crate::test_exec::write_executable(&hook, "#!/bin/sh\nexit 1\n");

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    land(&project_root, "h.txt", "fix: whole fix (BUG-9121) (#81)");
    let (flips, scanned) = crate::db_reconcile::auto_bump_done_to_completed_with(
        &project_root,
        &store,
        Some(&pre_sha),
        &storage,
        true,
    )
    .unwrap();
    assert_eq!(flips.len(), 1, "{flips:?}");
    assert!(!scanned, "an unconfirmed push must not checkpoint the scan");
    assert_eq!(
        status_of(&storage, "BUG-9121"),
        RequirementStatus::Completed
    );
    // What another host fetches: the spec's object on the shared remote,
    // located in the remote's own tree.
    let on_remote = || {
        let tree = run_git(
            &remote,
            &[
                "ls-tree",
                "-r",
                "--name-only",
                &format!("refs/heads/{branch}"),
            ],
        );
        let object = tree
            .lines()
            .find(|path| path.to_ascii_lowercase().contains("9121"))
            .unwrap_or_else(|| panic!("no BUG-9121 object on the remote:\n{tree}"))
            .to_string();
        run_git(&remote, &["show", &format!("refs/heads/{branch}:{object}")])
    };
    let remote_head = || run_git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]);
    assert_ne!(
        remote_head(),
        aida_core::git_ops::head_sha(&store).unwrap(),
        "the rejected push must leave the remote behind"
    );

    // Still rejected: a rescan writes nothing new but still owes the push.
    let (_, scanned) = crate::db_reconcile::auto_bump_done_to_completed_with(
        &project_root,
        &store,
        Some(&pre_sha),
        &storage,
        true,
    )
    .unwrap();
    assert!(!scanned);

    // The remote recovers: the next scan (HEAD unchanged, nothing to flip)
    // retries, confirms the push and checkpoints again.
    std::fs::remove_file(&hook).unwrap();
    let (flips, scanned) = crate::db_reconcile::auto_bump_done_to_completed_with(
        &project_root,
        &store,
        Some(&pre_sha),
        &storage,
        true,
    )
    .unwrap();
    assert!(flips.is_empty(), "{flips:?}");
    assert!(scanned, "a confirmed push checkpoints the scan");
    assert_eq!(remote_head(), aida_core::git_ops::head_sha(&store).unwrap());
    assert!(on_remote().contains("Completed"), "{}", on_remote());
    // Nothing owed any more: the Done write path's retry is a no-op.
    crate::publication_completion::propagate_store_writes(&store, "test").unwrap();
}

/// A git-canonical store at `<tmp>/shared-store` holding `seed` (id, status),
/// committed and pushed to a bare `origin`. Returns (remote, store, storage,
/// branch).
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
fn bug_2696_shared_store(
    tmp: &std::path::Path,
    seed: &[(&str, RequirementStatus)],
) -> (std::path::PathBuf, std::path::PathBuf, Storage, String) {
    let remote = tmp.join("store-origin.git");
    run_git(tmp, &["init", "--bare", "--quiet", "store-origin.git"]);
    let store = tmp.join("shared-store");
    std::fs::create_dir_all(&store).unwrap();
    // The store is its own repository. Without this, git discovery from the
    // store reaches the enclosing project repo, so the store's config, status
    // and pushes are really the project's.
    run_git(&store, &["init", "--quiet"]);
    let storage = crate::test_env::home_fixture_storage(&store);
    aida_core::git_ops::configure_user(&store, "fixture", "fixture@localhost").unwrap();
    for (id, status) in seed {
        let mut req = aida_core::Requirement::new(format!("{id} spec"), String::new());
        req.spec_id = Some((*id).into());
        req.req_type = RequirementType::Bug;
        req.status = status.clone();
        storage
            .update_atomically(|s| s.requirements.push(req.clone()))
            .unwrap();
    }
    bug_2696_commit_all(&store, "seed");
    run_git(
        &store,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let branch = run_git(&store, &["symbolic-ref", "--short", "HEAD"]);
    run_git(&store, &["push", "--quiet", "origin", &branch]);
    (remote, store, storage, branch)
}

#[cfg(unix)]
fn bug_2696_commit_all(store: &std::path::Path, msg: &str) {
    run_git(store, &["add", "-A"]);
    if !run_git(store, &["status", "--porcelain"]).is_empty() {
        run_git(store, &["commit", "-qm", msg]);
    }
}

#[cfg(unix)]
fn bug_2696_set_status(storage: &Storage, id: &str, status: RequirementStatus) {
    storage
        .update_atomically(|s| {
            aida_core::conflict::set_status_recorded(
                s.get_requirement_by_spec_id_mut(id).unwrap(),
                status,
                "fixture",
            );
        })
        .unwrap();
}

/// BUG-2696 round 3, finding 2: overlapping publications. Writer A commits
/// H1 and starts its push; writer B commits H2 and its push is rejected; A's
/// older push of H1 then succeeds. Nothing is recorded that A's success could
/// clear: the store is still ahead of its remote, so a retry that writes
/// nothing publishes H2.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_older_push_success_does_not_hide_newer_failed_write() {
    let tmp = tempfile::tempdir().unwrap();
    let (remote, store, storage, branch) = bug_2696_shared_store(
        tmp.path(),
        &[
            ("BUG-9131", RequirementStatus::Done),
            ("BUG-9132", RequirementStatus::Done),
        ],
    );
    let remote_head = || run_git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]);
    let publish = |reason| crate::publication_completion::propagate_store_writes(&store, reason);
    assert!(!crate::publication_completion::store_owes_shared_push(
        &store
    ));

    // Writer A: H1, its push in flight.
    bug_2696_set_status(&storage, "BUG-9131", RequirementStatus::Completed);
    bug_2696_commit_all(&store, "H1");
    let h1 = aida_core::git_ops::head_sha(&store).unwrap();
    // Writer B: H2, its push rejected.
    bug_2696_set_status(&storage, "BUG-9132", RequirementStatus::Completed);
    bug_2696_commit_all(&store, "H2");
    let h2 = aida_core::git_ops::head_sha(&store).unwrap();
    assert_ne!(h1, h2);
    let hook = remote.join("hooks/pre-receive");
    crate::test_exec::write_executable(&hook, "#!/bin/sh\nexit 1\n");
    assert!(publish("writer B").is_err(), "B's push is unconfirmed");
    std::fs::remove_file(&hook).unwrap();
    // Writer A's older push of H1 now completes.
    run_git(
        &store,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("{h1}:refs/heads/{branch}"),
        ],
    );
    assert_eq!(remote_head(), h1);
    assert!(
        crate::publication_completion::store_owes_shared_push(&store),
        "H2 is still owed after the older push succeeded"
    );

    // A later implementer push that writes nothing (a Refs subject) still
    // publishes H2.
    assert!(!crate::publication_completion::mark_done_after_push_in(
        &storage,
        "BUG-9131",
        "fix: slice (Refs BUG-9131)",
        "abc",
    )
    .unwrap());
    assert_eq!(remote_head(), h2, "the no-write retry published H2");
    assert!(!crate::publication_completion::store_owes_shared_push(
        &store
    ));
    publish("idle").unwrap();
}

/// BUG-2696 round 3, finding 3: a status write is committed and the process
/// exits before any push (or before recording anything about it). A
/// restarted landing scan with nothing new to land finds the store ahead of
/// its remote, withholds its checkpoint while the remote rejects, and
/// checkpoints only once the remote holds the status.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_status_committed_before_a_crash_is_published_on_restart() {
    let (tmp, project_root, _yaml) = init_test_project();
    let (remote, store, storage, branch) =
        bug_2696_shared_store(tmp.path(), &[("BUG-9133", RequirementStatus::InProgress)]);
    let remote_head = || run_git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]);
    let synced = remote_head();
    // The Done write lands locally; the process dies before its push.
    bug_2696_set_status(&storage, "BUG-9133", RequirementStatus::Done);
    assert!(crate::publication_completion::store_owes_shared_push(
        &store
    ));

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    let scan = || {
        crate::db_reconcile::auto_bump_done_to_completed_with(
            &project_root,
            &store,
            Some(&pre_sha),
            &storage,
            true,
        )
        .unwrap()
    };
    let hook = remote.join("hooks/pre-receive");
    crate::test_exec::write_executable(&hook, "#!/bin/sh\nexit 1\n");
    let (flips, scanned) = scan();
    assert!(flips.is_empty(), "{flips:?}");
    assert!(!scanned, "the remote lacks the status: no checkpoint");
    assert_eq!(remote_head(), synced);

    std::fs::remove_file(&hook).unwrap();
    let (flips, scanned) = scan();
    assert!(flips.is_empty(), "{flips:?}");
    assert!(scanned, "a confirmed push checkpoints the scan");
    assert_eq!(remote_head(), aida_core::git_ops::head_sha(&store).unwrap());
    let tree = run_git(
        &remote,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("refs/heads/{branch}"),
        ],
    );
    let object = tree
        .lines()
        .find(|p| p.contains("9133"))
        .unwrap_or_else(|| panic!("no BUG-9133 object on the remote:\n{tree}"))
        .to_string();
    let shown = run_git(&remote, &["show", &format!("refs/heads/{branch}:{object}")]);
    assert!(shown.contains("Done"), "{shown}");
}

/// BUG-2696 round 4, finding 2: a repository or remote probe that cannot
/// answer is never read as "local-only, nothing owed". A status commit the
/// remote lacks stays owed while the store's git config is unreadable, both
/// before the push and in the recheck after a failed push, and no landing
/// scan checkpoints until the status reaches the remote.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_r4_failing_store_probe_never_reports_propagation() {
    let (tmp, project_root, _yaml) = init_test_project();
    let (remote, store, storage, branch) =
        bug_2696_shared_store(tmp.path(), &[("BUG-9134", RequirementStatus::InProgress)]);
    let remote_head = || run_git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]);
    let synced = remote_head();
    bug_2696_set_status(&storage, "BUG-9134", RequirementStatus::Done);
    bug_2696_commit_all(&store, "unpushed status");
    let config = std::path::PathBuf::from(run_git(&store, &["rev-parse", "--git-path", "config"]));
    let config = if config.is_absolute() {
        config
    } else {
        store.join(config)
    };
    let good = std::fs::read(&config).unwrap();
    let corrupt = || std::fs::write(&config, "[core\n").unwrap();
    let restore = || std::fs::write(&config, &good).unwrap();
    let publish = || crate::publication_completion::propagate_store_writes(&store, "test");
    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();

    // The probes cannot answer: owed, the push is unconfirmed, and the push
    // helper does not report local-only success.
    corrupt();
    assert!(crate::publication_completion::store_has_shared_remote(&store).is_err());
    assert!(crate::publication_completion::store_owes_shared_push(
        &store
    ));
    assert!(crate::store_push_pull::push_store_confirmed(&store, "test").is_err());
    assert!(publish().is_err(), "an unanswered probe is not propagation");
    let scan = || {
        crate::db_reconcile::auto_bump_done_to_completed_with(
            &project_root,
            &store,
            Some(&pre_sha),
            &storage,
            true,
        )
    };
    assert!(
        !matches!(scan(), Ok((_, true))),
        "no checkpoint while the probe fails"
    );
    restore();
    assert_eq!(remote_head(), synced);

    // The post-push-error recheck: the remote rejects the push and, before
    // the recheck, the store's config becomes unreadable.
    let hook = remote.join("hooks/pre-receive");
    crate::test_exec::write_executable(
        &hook,
        &format!(
            "#!/bin/sh\nprintf '[core\\n' > '{}'\nexit 1\n",
            config.display()
        ),
    );
    assert!(
        publish().is_err(),
        "a failed push rechecked blind is still owed"
    );
    std::fs::remove_file(&hook).unwrap();
    restore();
    assert_eq!(remote_head(), synced);

    // Readable again: the next scan publishes the status and checkpoints.
    let (_, scanned) = scan().unwrap();
    assert!(scanned, "a confirmed push checkpoints the scan");
    assert_eq!(remote_head(), aida_core::git_ops::head_sha(&store).unwrap());
    assert!(
        !crate::publication_completion::store_owes_shared_push(&store),
        "store still owes a push: status={:?} ahead={:?}",
        run_git(&store, &["status", "--porcelain"]),
        run_git(
            &store,
            &[
                "rev-list",
                "--count",
                &format!("refs/remotes/origin/{branch}..HEAD")
            ]
        ),
    );
}

/// What a [`bug_2696_canonical_landing_race`] hook does to the store between
/// the landing scan and the locked completion write.
// trace:BUG-2696 | ai:claude
#[derive(Clone, Copy)]
enum Bug2696LandingRace {
    /// Nothing: the graph is unchanged.
    None,
    /// The Completed child is reopened.
    ReopenChild,
    /// A new, open child slice is added under the parent.
    AddOpenChild,
    /// A Refs candidate loses its Done status before the write.
    ReopenRefsParent,
}

/// BUG-2696 round 8: a Git-canonical store holding a Done parent with one
/// Completed child; a completing `(PARENT)` commit lands, and `race` runs at
/// the seam between the scan and the write. Returns whether the seam ran and
/// the parent's status afterwards.
// trace:BUG-2696 | ai:claude
fn bug_2696_canonical_landing_race(race: Bug2696LandingRace) -> (bool, RequirementStatus) {
    use aida_core::db::DatabaseBackend;

    let (_tmp, project_root, store_dir) = init_git_canonical_test_project();
    let backend = crate::test_env::home_fixture_backend(&store_dir).unwrap();
    let mut parent = aida_core::Requirement::new("parent".into(), String::new());
    parent.spec_id = Some("STORY-9801".into());
    parent.status = RequirementStatus::Done;
    let mut child = aida_core::Requirement::new("child".into(), String::new());
    child.spec_id = Some("TASK-9802".into());
    child.status = RequirementStatus::Completed;
    parent.relationships.push(aida_core::Relationship {
        rel_type: aida_core::RelationshipType::Parent,
        target_id: child.id,
        created_at: None,
        created_by: None,
    });
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(parent);
    store.requirements.push(child);
    backend.save(&store).unwrap();
    drop(backend);

    let pre_sha = aida_core::git_ops::head_sha(&project_root).unwrap();
    let subject = match race {
        Bug2696LandingRace::ReopenRefsParent => "feat: slice (Refs STORY-9801)",
        _ => "feat: last slice (STORY-9801)",
    };
    land(&project_root, "p.txt", subject);

    let ran = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = ran.clone();
    crate::inject_status_write_race(move |store_root| {
        seen.set(true);
        let backend = crate::test_env::home_fixture_backend(store_root).unwrap();
        backend
            .update_atomically(|s| match race {
                Bug2696LandingRace::None => {}
                Bug2696LandingRace::ReopenRefsParent => {
                    s.get_requirement_by_spec_id_mut("STORY-9801")
                        .unwrap()
                        .status = RequirementStatus::InProgress;
                }
                Bug2696LandingRace::ReopenChild => {
                    s.get_requirement_by_spec_id_mut("TASK-9802")
                        .unwrap()
                        .status = RequirementStatus::Approved;
                }
                Bug2696LandingRace::AddOpenChild => {
                    let mut late = aida_core::Requirement::new("late".into(), String::new());
                    late.spec_id = Some("TASK-9803".into());
                    late.status = RequirementStatus::Approved;
                    let late_id = late.id;
                    s.requirements.push(late);
                    s.get_requirement_by_spec_id_mut("STORY-9801")
                        .unwrap()
                        .relationships
                        .push(aida_core::Relationship {
                            rel_type: aida_core::RelationshipType::Parent,
                            target_id: late_id,
                            created_at: None,
                            created_by: None,
                        });
                }
            })
            .unwrap();
    });
    let storage = Storage::new(store_dir.clone());
    auto_bump_done_to_completed(&project_root, &store_dir, Some(&pre_sha), &storage).unwrap();
    (ran.get(), status_of(&storage, "STORY-9801"))
}

/// BUG-2696 round 8 (A2): on the Git-canonical landing path, a child
/// reopened after the scan saw it Completed keeps the parent open.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_canonical_landing_child_reopened_after_scan_keeps_parent_open() {
    let (ran, status) = bug_2696_canonical_landing_race(Bug2696LandingRace::ReopenChild);
    assert!(ran, "the scan-to-write seam must run on the canonical path");
    assert_eq!(status, RequirementStatus::Done);
}

/// BUG-2696 round 8 (A2): on the Git-canonical landing path, a slice added
/// under the parent after the scan keeps the parent open.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_canonical_landing_slice_added_after_scan_keeps_parent_open() {
    let (ran, status) = bug_2696_canonical_landing_race(Bug2696LandingRace::AddOpenChild);
    assert!(ran, "the scan-to-write seam must run on the canonical path");
    assert_eq!(status, RequirementStatus::Done);
}

/// BUG-2696 round 8: the positive control — with the graph unchanged between
/// scan and write, the completing landing completes the parent.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_canonical_landing_unchanged_graph_completes_parent() {
    let (ran, status) = bug_2696_canonical_landing_race(Bug2696LandingRace::None);
    assert!(ran, "the scan-to-write seam must run on the canonical path");
    assert_eq!(status, RequirementStatus::Completed);
}

// trace:TASK-b6b1278890774ef993d2ebc327862470-1763 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-557.AC1 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-557.AC2 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-557.AC3 | ai:codex
#[test]
fn bug_2797_held_refs_retry_preserves_active_and_recovered_status() {
    let (_tmp, root, store_path) = init_test_project();
    let spec = "STORY-3131";
    seed_spec_at(&store_path, spec, "In Progress");
    run_git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/aida.git",
        ],
    );
    let gh = root.join("fake-gh");
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gh version test'; elif [ \"$1\" != pr ]; then exit 1; fi\n",
    );
    let _gh = crate::test_env::EnvVarGuard::set("AIDA_TEST_GH_BINARY", gh.to_str().unwrap());
    let base = run_git(&root, &["rev-parse", "HEAD"]);
    land(
        &root,
        "slice",
        "test(scheduler): timeout alerts (Refs STORY-3131) (#4896)",
    );
    let sha = run_git(&root, &["rev-parse", "HEAD"]);
    let held = crate::db_reconcile::held_completions_path(&root);
    let veto = crate::punt::hold_signal_path(&root, spec);
    std::fs::create_dir_all(veto.parent().unwrap()).unwrap();
    std::fs::write(&veto, "").unwrap();
    std::fs::create_dir_all(held.parent().unwrap()).unwrap();
    let storage = Storage::new(&store_path);
    for expected in [RequirementStatus::InProgress, RequirementStatus::Approved] {
        // A pre-upgrade retry loses the fact that Done was its only authority.
        std::fs::write(
            &held,
            serde_json::json!([{"spec_id": spec, "sha": sha}]).to_string(),
        )
        .unwrap();
        let flips = auto_bump_done_to_completed(&root, &store_path, Some(&base), &storage).unwrap();
        assert!(flips.is_empty());
        assert_eq!(status_of(&storage, spec), expected);
        if expected == RequirementStatus::InProgress {
            std::fs::remove_file(&veto).unwrap();
        }
    }
    let req = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id(spec)
        .unwrap()
        .clone();
    assert!(req
        .comments
        .iter()
        .any(|c| c.content.contains("returned to Approved")));
    auto_bump_done_to_completed(&root, &store_path, Some(&sha), &storage).unwrap();
    assert_eq!(status_of(&storage, spec), RequirementStatus::Approved);
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-557.AC1 | ai:codex
#[test]
fn bug_2797_refs_requires_done_at_the_locked_write() {
    let (ran, status) = bug_2696_canonical_landing_race(Bug2696LandingRace::ReopenRefsParent);
    assert!(ran);
    assert_eq!(status, RequirementStatus::InProgress);
}

// trace:TASK-HOME-2092 trace:TASK-3743 | ai:codex
#[test]
fn completion_seam_withholds_and_audits_override() {
    use aida_core::db::DatabaseBackend;
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stdout.contains("TASK-2092: completion withheld"));
        assert!(!stdout.contains("would flip"));
        let notice = "TASK-2092: completion withheld, 1 acceptance criterion is unchecked. Check them off, or run \"aida edit TASK-2092 --status completed\" yourself in a plain terminal outside any agent session, with no AIDA grant set, and type the spec ID when asked.";
        assert_eq!(stderr.matches(notice).count(), 4, "{stderr}");
        return;
    }
    let (_tmp, root, store_path) = init_git_canonical_test_project();
    let backend =
        crate::test_env::home_fixture_cached_backend(&store_path, &root.join("cache")).unwrap();
    let mut req = Requirement::new(
        "Test".into(),
        "## Acceptance\n- [ ] Measure the result after this ships".into(),
    );
    req.spec_id = Some("TASK-2092".into());
    req.status = RequirementStatus::Done;
    assert!(completion::completion_veto(&req).is_none());
    req.description.push_str("\n- [ ] Finish validation");
    backend.add_requirement(req).unwrap();
    use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER};
    let mut env = AmbientGuard::hermetic_with_seat(&root, "operator", &[]);
    env.set_terminal(true);
    env.set_key("AIDA_AGENT_NAME", HERMETIC_TEST_USER);
    let before = run_git(&store_path, &["rev-parse", "HEAD"]);
    run_git(
        &root,
        &["commit", "--allow-empty", "-m", "fix: landed (TASK-2092)"],
    );
    let edit = &crate::requirements_cli::EDIT;
    let matches = (edit.command)().get_matches_from(["edit", "TASK-2092", "--status", "completed"]);
    let crate::cmdkit::Handler::Store(run) = edit.run else {
        unreachable!()
    };
    let ctx = crate::cmdkit::DispatchCtx {
        globals: None,
        store: Some(crate::cmdkit::StoreCtx::Git {
            store_path: &store_path,
            backend: &backend,
        }),
    };
    handle_db_reconcile_status(&store_path, None, None, true).unwrap();
    assert!(crate::events::read_all(&root).is_empty());
    for _ in 0..2 {
        run(&matches, &ctx).map(|_| ()).unwrap_err();
        assert_eq!(
            backend
                .get_requirement_by_spec_id("TASK-2092")
                .unwrap()
                .unwrap()
                .status,
            RequirementStatus::Done
        );
        handle_db_reconcile_status(&store_path, None, None, false).unwrap();
        assert_eq!(run_git(&store_path, &["rev-parse", "HEAD"]), before);
        assert_eq!(crate::events::read_all(&root).len(), 1);
    }
    let store = backend.load().unwrap();
    assert_eq!(completion::awaiting(&root, &store), ["TASK-2092"]);
    assert_eq!(store.requirements[0].status, RequirementStatus::Done);
    env.unset_key("AIDA_AGENT_NAME");
    env.unset_key(crate::gate::seat_authority::GRANT_ENV);
    env.set_key("USER", HERMETIC_TEST_USER);
    completion::bug_2914_typed_completion_tests::person_types(Some("TASK-2092"));
    run(&matches, &ctx).unwrap();
    let req = backend
        .get_requirement_by_spec_id("TASK-2092")
        .unwrap()
        .unwrap();
    assert_eq!(req.status, RequirementStatus::Completed);
    assert!(req
        .history
        .iter()
        .any(|entry| entry.author == HERMETIC_TEST_USER
            && entry.changes.iter().any(
                |c| c.field_name == "completion_override" && c.new_value == "Finish validation"
            )));
}
