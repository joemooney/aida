//! BUG-1690: nothing ever un-drafted a PR, so a reused draft PR passed CI and
//! review and then stalled at the phase-4 merge, which every forge refuses
//! for a draft. Phase 1's adoption point now marks a reused draft ready
//! through the forge seam — except for `review:draft-only` specs, whose draft
//! IS the STORY-529 human-review hold.
//!
//! Hermetic like the TASK-1421 seam tests: an injected RecordingForge, no
//! `gh`/`glab`, no network.
// trace:BUG-1690 | ai:claude

use super::{OpenPrInfo, Phase1PrResolve, RealPhaseDriver, Storage};
use crate::auto_complete::PhaseDriver as _;
use crate::forge::fake::RecordingForge;
use crate::forge::{ChangeLookup, ChangeRef};

fn driver_with(root: &std::path::Path, spec: &str, forge: &RecordingForge) -> RealPhaseDriver {
    let mut driver = RealPhaseDriver::new(
        root.to_path_buf(),
        spec.into(),
        "test".into(),
        None,
        true,
        None,
        crate::AutonomyMode::Default,
        "test-token".into(),
        false,
        false,
        false,
        false,
        crate::auto_complete::LifecycleSkip::none(),
        crate::auto_complete::AutoCompleteVariant::ThroughCi,
    );
    driver.forge_factory = Some(forge.factory());
    driver
}

fn change(id: u64, branch: &str) -> ChangeRef {
    ChangeRef {
        id,
        url: format!("https://example.invalid/pull/{id}"),
        branch: branch.into(),
        base: String::new(),
        title: Some("feat: reused publication".into()),
    }
}

/// BUG-1690 AC2: a retry that reuses a draft PR reaches a mergeable state
/// instead of stalling — phase 1's adoption point marks the draft ready
/// through the forge, before CI/review/merge ever see it. AC1's chosen branch
/// (un-draft the reused PR, per the decision recorded on the spec) is exactly
/// what this witnesses.
#[test]
fn reused_draft_pr_is_marked_ready_at_adoption() {
    // trace:BUG-1690.ac3bca82 | ai:claude
    // trace:BUG-1690.acd399c2 | ai:claude
    let tmp = tempfile::tempdir().unwrap();
    let mut forge = RecordingForge::new();
    forge.open_for_branch = ChangeLookup::Found(change(47, "claude/bug-1690"));
    forge.metadata_head = crate::test_git::commit_fixture(tmp.path());
    forge.is_draft = true;
    let mut driver = driver_with(tmp.path(), "BUG-1690", &forge);

    let Phase1PrResolve::Found(pr) = driver.detect_phase1_pr("claude/bug-1690") else {
        panic!("the scripted open change must resolve as Found")
    };
    driver.undraft_reused_publication(&pr);

    assert_eq!(
        forge.readied(),
        vec![47],
        "the reused draft PR must be marked ready exactly once"
    );
}

/// BUG-1690: a reused PR that is already ready is left alone — the un-draft
/// call is keyed on the forge-reported draft state, not fired unconditionally.
// trace:BUG-1690 | ai:claude
#[test]
fn reused_ready_pr_is_not_touched() {
    let tmp = tempfile::tempdir().unwrap();
    let mut forge = RecordingForge::new();
    forge.open_for_branch = ChangeLookup::Found(change(48, "claude/bug-1690"));
    let mut driver = driver_with(tmp.path(), "BUG-1690", &forge);

    let Phase1PrResolve::Found(pr) = driver.detect_phase1_pr("claude/bug-1690") else {
        panic!("the scripted open change must resolve as Found")
    };
    driver.undraft_reused_publication(&pr);

    assert!(
        forge.readied().is_empty(),
        "a non-draft PR must not be touched: {:?}",
        forge.readied()
    );
}

/// BUG-1690: the STORY-529 `review:draft-only` draft is a deliberate
/// human-review hold — the drain's merge path never reads that tag, so the
/// draft state is the only thing keeping the PR unmerged. Un-drafting it
/// would let the drain auto-merge straight past the gate. Leave it.
// trace:BUG-1690 | ai:claude
#[test]
fn draft_only_tagged_spec_keeps_its_draft() {
    let tmp = tempfile::tempdir().unwrap();
    // A legacy store in the project root: `load_store_for_lookup` resolves
    // `requirements.yaml` relative to the project root, which keeps this
    // fixture inside the tempdir (the distributed-store walk refuses temp
    // roots by design — BUG-1598).
    let mut req = aida_core::Requirement::new("draft-only reuse".to_string(), String::new());
    req.spec_id = Some("BUG-1690".to_string());
    req.tags
        .insert(crate::gate::ship::DRAFT_ONLY_TAG.to_string());
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    Storage::new(tmp.path().join("requirements.yaml"))
        .save(&store)
        .unwrap();

    let mut forge = RecordingForge::new();
    forge.open_for_branch = ChangeLookup::Found(change(49, "claude/bug-1690"));
    forge.is_draft = true;
    let mut driver = driver_with(tmp.path(), "BUG-1690", &forge);

    let Phase1PrResolve::Found(pr) = driver.detect_phase1_pr("claude/bug-1690") else {
        panic!("the scripted open change must resolve as Found")
    };
    assert!(
        driver.spec_is_draft_only_tagged(),
        "the fixture store must resolve the spec as draft-only tagged"
    );
    driver.undraft_reused_publication(&pr);

    assert!(
        forge.readied().is_empty(),
        "a review:draft-only draft is the human-review hold and must stay a draft: {:?}",
        forge.readied()
    );
}

fn tag_draft_only(root: &std::path::Path, spec: &str) {
    let mut req = aida_core::Requirement::new("draft-only reuse".to_string(), String::new());
    req.spec_id = Some(spec.to_string());
    req.tags
        .insert(crate::gate::ship::DRAFT_ONLY_TAG.to_string());
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    Storage::new(root.join("requirements.yaml"))
        .save(&store)
        .unwrap();
}

fn open_pr(id: u64, branch: &str) -> OpenPrInfo {
    OpenPrInfo {
        base_branch: None,
        number: id,
        title: "reused publication".into(),
        url: format!("https://example.invalid/pull/{id}"),
        head_branch: Some(branch.into()),
    }
}

#[test]
fn phase1_failure_recovery_marks_reused_draft_ready() {
    let tmp = tempfile::tempdir().unwrap();
    let mut forge = RecordingForge::new();
    forge.open_for_spec = ChangeLookup::Found(change(51, "claude/recovery"));
    forge.metadata_head = crate::test_git::commit_fixture(tmp.path());
    forge.is_draft = true;
    let mut driver = driver_with(tmp.path(), "BUG-1791", &forge);
    let failure = crate::auto_complete::PhaseFailure::of(
        crate::auto_complete::FailureKind::NoPr,
        "scripted phase-1 failure",
    );

    assert!(matches!(
        driver.recover_phase1_failure_with_open_pr(&failure),
        Some(crate::auto_complete::Phase::Ci)
    ));
    assert_eq!(forge.readied(), vec![51]);
}

#[test]
fn phase1_failure_recovery_leaves_ready_and_draft_only_prs_unchanged() {
    for draft_only in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        if draft_only {
            tag_draft_only(tmp.path(), "BUG-1791");
        }
        let mut forge = RecordingForge::new();
        forge.open_for_spec = ChangeLookup::Found(change(52, "claude/recovery"));
        forge.is_draft = draft_only;
        let mut driver = driver_with(tmp.path(), "BUG-1791", &forge);
        let failure = crate::auto_complete::PhaseFailure::of(
            crate::auto_complete::FailureKind::NoPr,
            "scripted phase-1 failure",
        );

        assert!(driver
            .recover_phase1_failure_with_open_pr(&failure)
            .is_some());
        assert!(forge.readied().is_empty());
    }
}

#[test]
fn resumed_implementer_adoption_marks_reused_draft_ready() {
    let tmp = tempfile::tempdir().unwrap();
    let mut forge = RecordingForge::new();
    forge.metadata_head = crate::test_git::commit_fixture(tmp.path());
    forge.is_draft = true;
    let mut driver = driver_with(tmp.path(), "BUG-1791", &forge);

    assert!(matches!(
        driver.adopt_resumed_pr(open_pr(53, "claude/resumed")),
        crate::auto_complete::ImplementerOutcome::PrOpened
    ));
    assert_eq!(forge.readied(), vec![53]);
}

#[test]
fn resumed_implementer_adoption_leaves_ready_and_draft_only_prs_unchanged() {
    for draft_only in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        if draft_only {
            tag_draft_only(tmp.path(), "BUG-1791");
        }
        let mut forge = RecordingForge::new();
        forge.is_draft = draft_only;
        let mut driver = driver_with(tmp.path(), "BUG-1791", &forge);

        assert!(matches!(
            driver.adopt_resumed_pr(open_pr(54, "claude/resumed")),
            crate::auto_complete::ImplementerOutcome::PrOpened
        ));
        assert!(forge.readied().is_empty());
    }
}

// trace:BUG-3130 | ai:codex
use super::bug_1629_phase1_recovery_tests::{driver, git_project, lease_stub};
use crate::auto_complete::{FailureKind, ImplementerOutcome, PhaseFailure};
use std::fs;
use std::path::Path;

fn head(root: &Path) -> String {
    crate::ship_from_seat::git_text(root, &["rev-parse", "HEAD"]).unwrap()
}

fn receipt(root: &Path, head: &str) {
    let dir = crate::lane_job::results_dir(root, "host-commits");
    fs::create_dir_all(&dir).unwrap();
    aida_core::fs_atomic::write_atomic(&dir.join(head), b"leftovers\n").unwrap();
}

fn draft(head: &str) -> RecordingForge {
    let mut forge = RecordingForge::new();
    forge.open_for_branch = ChangeLookup::Found(change(77, "main"));
    forge.open_for_spec = forge.open_for_branch.clone();
    forge.metadata_head = head.into();
    forge.is_draft = true;
    forge
}

fn held(outcome: ImplementerOutcome) {
    let ImplementerOutcome::Held { draft, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(draft, Some(77));
}

fn ready(d: &mut RealPhaseDriver, forge: &RecordingForge) {
    assert_eq!(
        d.adopt_resumed_pr(open_pr(77, "main")),
        ImplementerOutcome::PrOpened
    );
    assert_eq!(forge.readied(), [77]);
}

#[test]
fn bug_3130_a_callers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = git_project(&tmp);
    let head = head(&root);
    let forge = draft(&head);
    let mut d = driver(&root, "BUG-3130", lease_stub(&root));
    d.forge_factory = Some(forge.factory());
    d.lifecycle_skip.no_preflight = true;
    receipt(&root, &head);
    held(d.run_implementer().unwrap());
    let outcome = d.resolve_phase1_finished_without_lease("finished", None);
    held(outcome.unwrap());
    held(d.adopt_resumed_pr(open_pr(77, "main")));
    let failure = PhaseFailure::of(FailureKind::NoPr, "phase 1 failed");
    assert!(d.recover_phase1_failure_with_open_pr(&failure).is_none());
    assert!(forge.readied().is_empty());
}

#[test]
fn bug_3130_b_earlier_receipt() {
    use crate::seat_clone::seat_publish_tests::{seat_with_publication_pending, test_commit};
    let fx = crate::seat_clone::publication_fixture();
    let tree = seat_with_publication_pending(&fx, "lane", "lease", "lane");
    let result = crate::ship_from_seat::post_exit_commit(
        &fx.main,
        &tree,
        "BUG-1",
        "lease",
        true,
        &test_commit,
    );
    let crate::ship_from_seat::PostExitCommit::Committed(head) = result else {
        panic!("{result:?}");
    };
    crate::test_git::submodule::git(&fx.main, &["fetch", tree.to_str().unwrap(), "lane"]);
    let forge = draft(&head);
    let mut d = driver_with(&fx.main, "BUG-3130", &forge);
    ready(&mut d, &forge);
}

#[test]
fn bug_3130_b_new_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let head = crate::test_git::commit_fixture(root);
    let forge = draft(&head);
    let mut first = driver_with(root, "BUG-3130", &forge);
    receipt(root, &head);
    let mut second = driver_with(root, "BUG-3130", &forge);
    held(first.adopt_resumed_pr(open_pr(77, "main")));
    assert!(forge.readied().is_empty());
    ready(&mut second, &forge);
    fs::remove_file(crate::lane_job::results_dir(root, "host-commits").join(&head)).unwrap();
    let forge = draft(&head);
    let mut next = driver_with(root, "BUG-3130", &forge);
    receipt(root, &head);
    held(next.adopt_resumed_pr(open_pr(77, "main")));
}

#[test]
fn bug_3130_c_first_parent() {
    let tmp = crate::test_git::submodule::repo();
    let root = tmp.path();
    crate::test_git::submodule::git(root, &["checkout", "-qb", "lane"]);
    crate::test_git::submodule::git(root, &["commit", "--allow-empty", "-qm", "host"]);
    let host = head(root);
    crate::test_git::add_filler_commits(root, 1);
    crate::test_git::submodule::git(root, &["merge", "--no-ff", "-qm", "merge main", "main"]);
    let merge = head(root);
    crate::test_git::submodule::git(root, &["commit", "--allow-empty", "-qm", "lane"]);
    let lane = head(root);
    let forge = draft(&merge);
    let mut d = driver_with(root, "BUG-3130", &forge);
    receipt(root, &host);
    held(d.adopt_resumed_pr(open_pr(77, "lane")));
    assert!(forge.readied().is_empty());
    let forge = draft(&lane);
    d.forge_factory = Some(forge.factory());
    ready(&mut d, &forge);
}

#[test]
fn bug_3130_d_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let head = crate::test_git::commit_fixture(tmp.path());
    for tip in [head, "0".repeat(40)] {
        let forge = draft(&tip);
        let mut d = driver_with(tmp.path(), "BUG-3130", &forge);
        assert!(d.undraft_reused_publication(&open_pr(77, "main")).is_none());
        assert_eq!(forge.readied(), [77]);
    }
}

#[test]
fn bug_3130_e_bad_folder() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        assert!(String::from_utf8_lossy(&out.stderr).contains("Cannot check host-commits"));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let head = crate::test_git::commit_fixture(tmp.path());
    let forge = draft(&head);
    let dir = crate::lane_job::results_dir(tmp.path(), "host-commits");
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    fs::write(&dir, b"file").unwrap();
    let mut d = driver_with(tmp.path(), "BUG-3130", &forge);
    fs::remove_file(&dir).unwrap();
    held(d.adopt_resumed_pr(open_pr(77, "main")));
    let mut d = driver_with(tmp.path(), "BUG-3130", &forge);
    fs::write(dir, b"file").unwrap();
    held(d.adopt_resumed_pr(open_pr(77, "main")));
    assert!(forge.readied().is_empty());
}

#[test]
fn bug_3130_f_draft_only() {
    let tmp = tempfile::tempdir().unwrap();
    let head = crate::test_git::commit_fixture(tmp.path());
    tag_draft_only(tmp.path(), "BUG-3130");
    let forge = draft(&head);
    let mut d = driver_with(tmp.path(), "BUG-3130", &forge);
    for with_receipt in [false, true] {
        if with_receipt {
            receipt(tmp.path(), &head);
        }
        assert_eq!(
            d.adopt_resumed_pr(open_pr(77, "main")),
            ImplementerOutcome::PrOpened
        );
        assert!(forge.readied().is_empty());
    }
}

// trace:BUG-3130 | ai:codex
#[test]
fn bug_3130_e_failed_log() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        assert!(String::from_utf8_lossy(&out.stderr).contains("git log failed"));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let head = crate::test_git::commit_fixture(root);
    let forge = draft(&head);
    let mut d = driver_with(root, "BUG-3130", &forge);
    receipt(root, &head);
    crate::test_git::submodule::git(root, &["config", "log.showSignature", "invalid"]);
    held(d.adopt_resumed_pr(open_pr(77, "main")));
    assert!(forge.readied().is_empty());
}

#[test]
fn bug_3130_f_recovery_command() {
    use crate::forge::ForgeKind::{GitHub, GitLab};
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let text = String::from_utf8(out.stderr).unwrap();
        for ready in ["gh pr ready 77", "glab mr update 77 --ready"] {
            assert!(
                text.contains(&format!(
                    "PR-77 stays a draft for manual review. Read it, then `{ready}`."
                )),
                "{text}"
            );
        }
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let head = crate::test_git::commit_fixture(root);
    let failure = PhaseFailure::of(FailureKind::NoPr, "phase 1 failed");
    for kind in [GitHub, GitLab] {
        let mut forge = draft(&head);
        forge.checks = Some((kind, std::sync::Arc::new(|_| unreachable!())));
        let mut d = driver_with(root, "BUG-3130", &forge);
        receipt(root, &head);
        assert!(d.recover_phase1_failure_with_open_pr(&failure).is_none());
        assert!(forge.readied().is_empty());
        fs::remove_file(crate::lane_job::results_dir(root, "host-commits").join(&head)).unwrap();
    }
}
