//! BUG-HOME-048: a PR-title trailer completes only a spec the PR covers.
// trace:BUG-B6B1278890774EF993D2EBC327862470-048 | ai:claude
use super::*;
use aida_core::{Relationship, RequirementStatus, RequirementType};

const NODE_138: &str = "TASK-B6B1278890774EF993D2EBC327862470-138";
const NODE_139: &str = "TASK-B6B1278890774EF993D2EBC327862470-139";
const NODE_140: &str = "TASK-B6B1278890774EF993D2EBC327862470-140";
const BRANCH: &str = "task-b6b1278890774ef993d2ebc327862470-138";

fn task(spec_id: &str, status: RequirementStatus) -> Requirement {
    let mut r = Requirement::new(format!("{spec_id} title"), String::new());
    r.spec_id = Some(spec_id.to_string());
    r.req_type = RequirementType::Task;
    r.status = status;
    r
}

/// The PR-3159 shape: the branch claims the node-local TASK-…-138, and the
/// legacy Draft TASK-1-114 answers to the bare agreed id TASK-139.
fn incident_store() -> RequirementsStore {
    let mut legacy = task("TASK-1-114", RequirementStatus::Draft);
    legacy.agreed_id = Some("TASK-139".to_string());
    legacy.title = "aida-doctor ≈ aida-recover consolidation candidate".to_string();
    RequirementsStore {
        requirements: vec![
            task(NODE_138, RequirementStatus::InProgress),
            task(NODE_139, RequirementStatus::Superseded),
            task(NODE_140, RequirementStatus::Approved),
            legacy,
        ],
        ..Default::default()
    }
}

fn rel(rel_type: RelationshipType, target_id: uuid::Uuid) -> Relationship {
    Relationship {
        rel_type,
        target_id,
        created_at: None,
        created_by: None,
    }
}

fn id_of(store: &RequirementsStore, spec_id: &str) -> uuid::Uuid {
    store
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some(spec_id))
        .unwrap()
        .id
}

#[test]
fn the_bare_legacy_trailer_resolves_to_the_legacy_spec() {
    // Guard on the fixture: the hazard only exists when the bare id resolves.
    let store = incident_store();
    let found = store
        .get_requirement_unambiguous("TASK-139")
        .unwrap()
        .unwrap();
    assert_eq!(found.spec_id.as_deref(), Some("TASK-1-114"));
}

/// Acceptance 1–3: a PR claimed for TASK-<node>-138 whose title says
/// `(TASK-139)` refuses the legacy spec, names both ids, and completes the
/// claimed spec instead of the Draft legacy one.
#[test]
fn a_bare_trailer_resolving_outside_the_claim_is_refused_naming_both_ids() {
    let store = incident_store();
    let coverage = TrailerCoverage::for_pr(&store, BRANCH, &[], Some(3159));
    assert!(coverage.is_some(), "the branch claims a spec");
    let trailer = crate::pr_cmd::ship_completion_trailer(
        &store,
        coverage.as_ref(),
        "[AI:claude] fix(ship-from-seat): quarantine cleanup (TASK-139)",
        BRANCH,
        "",
        false,
    );
    assert!(
        !trailer
            .ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case("TASK-139")),
        "the legacy Draft must not be completed: {trailer:?}"
    );
    assert_eq!(trailer.ids, vec![NODE_138.to_string()], "{trailer:?}");
    let note = trailer
        .notes
        .iter()
        .find(|n| n.contains("TASK-139"))
        .unwrap_or_else(|| panic!("a refusal note: {trailer:?}"));
    assert!(note.contains("TASK-1-114"), "names the resolved id: {note}");
    assert!(note.contains("-138"), "names the claimed spec: {note}");
}

#[test]
fn every_bare_trailer_of_the_incident_title_is_refused() {
    let store = incident_store();
    let mut store = store;
    let mut legacy_138 = task("TASK-1-113", RequirementStatus::Done);
    legacy_138.agreed_id = Some("TASK-138".to_string());
    store.requirements.push(legacy_138);
    let coverage = TrailerCoverage::for_pr(&store, BRANCH, &[], None);
    let trailer = crate::pr_cmd::ship_completion_trailer(
        &store,
        coverage.as_ref(),
        "fix(ship-from-seat): x (TASK-138 TASK-139 TASK-140)",
        BRANCH,
        "",
        false,
    );
    assert_eq!(trailer.ids, vec![NODE_138.to_string()], "{trailer:?}");
    assert!(trailer.notes.iter().any(|n| n.contains("TASK-1-113")));
}

#[test]
fn a_spec_superseded_into_the_claim_is_covered() {
    let mut store = incident_store();
    let target = id_of(&store, NODE_138);
    let r139 = store
        .requirements
        .iter_mut()
        .find(|r| r.spec_id.as_deref() == Some(NODE_139))
        .unwrap();
    r139.relationships
        .push(rel(RelationshipType::SupersededBy, target));
    let coverage = TrailerCoverage::for_pr(&store, BRANCH, &[], None).unwrap();
    assert_eq!(coverage.refusal(&store, NODE_139), None);
    assert_eq!(coverage.refusal(&store, NODE_138), None);
    assert!(coverage.refusal(&store, NODE_140).is_some());
}

#[test]
fn the_review_story_covers_count() {
    let mut store = incident_store();
    let covered = id_of(&store, NODE_140);
    let mut review = Requirement::new(
        "Review PR-3159: fix(ship-from-seat): x".to_string(),
        String::new(),
    );
    review.spec_id = Some("STORY-B6B1278890774EF993D2EBC327862470-149".to_string());
    review.req_type = RequirementType::Story;
    review.relationships.push(rel(
        RelationshipType::Custom("implements".to_string()),
        covered,
    ));
    store.requirements.push(review);
    let with_pr = TrailerCoverage::for_pr(&store, BRANCH, &[], Some(3159)).unwrap();
    assert_eq!(with_pr.refusal(&store, NODE_140), None);
    let other_pr = TrailerCoverage::for_pr(&store, BRANCH, &[], Some(1)).unwrap();
    assert!(other_pr.refusal(&store, NODE_140).is_some());
}

#[test]
fn a_lease_scope_on_the_branch_is_part_of_the_claim() {
    let store = incident_store();
    let coverage =
        TrailerCoverage::for_pr(&store, "claude/ship-fixups", &[NODE_140.to_string()], None)
            .unwrap();
    assert_eq!(coverage.refusal(&store, NODE_140), None);
    assert!(coverage.refusal(&store, NODE_138).is_some());
}

#[test]
fn an_unclaimed_branch_keeps_the_title_trailer() {
    // No spec in the branch name and no lease: coverage is unknown, so an
    // ordinary hand-named PR still completes what its title names.
    let store = incident_store();
    let coverage = TrailerCoverage::for_pr(&store, "fix-thing", &[], None);
    assert!(coverage.is_none());
    let trailer = crate::pr_cmd::ship_completion_trailer(
        &store,
        coverage.as_ref(),
        &format!("fix: thing ({NODE_140})"),
        "fix-thing",
        "",
        false,
    );
    assert_eq!(trailer.ids, vec![NODE_140.to_string()]);
}

fn git(root: &std::path::Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Acceptance 3 end to end on the squash subject ship hands the forge: the
/// refused bare id never reaches main, so `aida pull` has nothing to
/// complete it with.
#[test]
fn the_squash_subject_drops_the_refused_trailer_and_names_the_claim() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@t.t"]);
    git(root, &["config", "user.name", "t"]);
    std::fs::write(root.join("a"), "1").unwrap();
    git(root, &["add", "a"]);
    git(root, &["commit", "-q", "-m", "chore: initial"]);
    let store_dir = root.join(".aida-store");
    let backend = crate::test_env::home_fixture_backend(&store_dir).unwrap();
    aida_core::DatabaseBackend::save(&backend, &incident_store()).unwrap();

    let title = "[AI:claude] fix(ship-from-seat): quarantine cleanup (TASK-139)";
    let pr = crate::pr_cmd::PrShipMetadata {
        title: title.to_string(),
        body: String::new(),
        number: Some(3159),
    };
    let (subject, trailer) =
        crate::pr_cmd::derive_pr_ship_squash_subject_from_message(root, &pr, BRANCH, title, false)
            .unwrap();
    let subject = subject.expect("the subject is rewritten when a trailer is withheld");
    assert!(!subject.contains("(TASK-139)"), "{subject}");
    assert!(
        subject.to_ascii_uppercase().contains("-138"),
        "the claimed spec carries completion: {subject}"
    );
    assert!(
        trailer.notes.iter().any(|n| n.contains("TASK-1-114")),
        "{trailer:?}"
    );
}

/// A git project whose root holds one commit and a store with the incident
/// specs (legacy YAML, which `load_store_for_lookup` reads at the root);
/// returns it and the head sha.
fn incident_project(store: &RequirementsStore) -> (tempfile::TempDir, String) {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".aida")).unwrap();
    crate::Storage::new(root.path().join("requirements.yaml"))
        .save(store)
        .unwrap();
    let head = crate::test_git::commit_fixture(root.path());
    (root, head)
}

/// `aida review record <spec> --verdict approved --pr 3159` from an
/// independent reviewer, the forge reporting PR-3159's head as [`BRANCH`].
fn record_approval(
    root: &std::path::Path,
    head: &str,
    spec: &str,
    title: Option<&str>,
) -> anyhow::Result<()> {
    let root_str = root.to_str().unwrap();
    let _pinned = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_PROJECT_ROOT", Some(root_str)),
        ("AIDA_DRIVE_ROOT", Some(root_str)),
        ("AIDA_REVIEW_VERDICT_FILE", None),
        ("AIDA_FROM_PR_HEAD_SHA", None),
        (crate::gate::seat_authority::GRANT_ENV, None),
    ]);
    let subject = crate::ReviewPrSubject {
        head_ref: BRANCH.into(),
        commit_subjects: vec![],
    };
    let reviewer = crate::gate::review_authority::IdentitySource {
        session_ids: vec!["independent-reviewer".into()],
        ..Default::default()
    };
    crate::with_review_pr_subject_and_title(subject, title, || {
        crate::gate::review_authority::with_identity_source(reviewer, || {
            crate::handle_review_record_fixture_at(
                root.to_path_buf(),
                spec,
                "approved",
                Some(head),
                Some(BRANCH),
                Some("looks right"),
                &[],
                &[],
                Some(3159),
            )
        })
    })
}

/// Acceptance 3, the incident case: a PR claimed for TASK-<node>-138 whose
/// title says `(TASK-139)`, with legacy TASK-139 in the store. `review
/// record TASK-139 --pr 3159` refuses naming both ids, records nothing, and
/// the ship gate neither demands nor accepts an approval under TASK-139 — so
/// nothing completes the legacy spec.
#[test]
fn review_record_refuses_an_approval_under_a_foreign_bare_id() {
    let (root, head) = incident_project(&incident_store());
    let title = "[AI:claude] fix(ship-from-seat): quarantine cleanup (TASK-139)";
    let err = format!(
        "{:#}",
        record_approval(root.path(), &head, "TASK-139", Some(title))
            .expect_err("an approval under an uncovered spec must be refused")
    );
    assert!(err.starts_with("refused:"), "{err}");
    assert!(err.contains("`TASK-139`"), "names the trailer id: {err}");
    assert!(err.contains("TASK-1-114"), "names the resolved spec: {err}");
    assert!(err.contains("-138"), "names the claimed spec: {err}");
    assert!(err.contains("nothing was recorded"), "{err}");
    assert!(
        crate::gate::review_verdict::read_recorded_verdict(root.path(), "TASK-139").is_none(),
        "no verdict may be written"
    );
    assert!(!crate::gate::review_verdict::verdict_path(root.path(), "TASK-139").exists());
    assert!(crate::gate::review_verdict::read_recorded_verdict(root.path(), "PR-3159").is_none());

    // The ship approval gate drops the foreign id from the ids it looks
    // verdicts up under, so no approval under TASK-139 can satisfy it.
    let ids = crate::pr_cmd::ship_gate_known_ids(root.path(), BRANCH, Some(title), Some(3159));
    assert!(
        !ids.iter().any(|id| id.eq_ignore_ascii_case("TASK-139")),
        "{ids:?}"
    );
    assert!(
        ids.iter().any(|id| id.ends_with("-138")),
        "the claimed spec stays: {ids:?}"
    );
}

/// The covered spec still records: the check refuses only what PR N does
/// not cover.
#[test]
fn review_record_accepts_the_claimed_spec() {
    let (root, head) = incident_project(&incident_store());
    record_approval(root.path(), &head, NODE_138, None).expect("the claimed spec records");
    assert!(crate::gate::review_verdict::read_recorded_verdict(root.path(), NODE_138).is_some());
}

/// Acceptance 2, rebase/merge: the branch commits land verbatim and the
/// pull-side auto-bump completes their trailers, so ship refuses a rebase
/// whose branch commit carries an uncovered trailer, naming both ids.
#[test]
fn a_rebase_with_an_uncovered_branch_commit_trailer_is_refused() {
    let store = incident_store();
    let coverage = TrailerCoverage::for_pr(&store, BRANCH, &[], Some(3159));
    let refusal = branch_commit_refusal(
        &store,
        coverage.as_ref(),
        3159,
        &[
            format!("fix(ship-from-seat): first slice ({NODE_138})"),
            "fix(ship-from-seat): quarantine cleanup (TASK-139)\n\nbody".to_string(),
        ],
    )
    .expect("an uncovered branch-commit trailer refuses the rebase");
    assert!(refusal.contains("`TASK-139`"), "{refusal}");
    assert!(refusal.contains("TASK-1-114"), "{refusal}");
    assert!(refusal.contains("-138"), "{refusal}");

    assert_eq!(
        branch_commit_refusal(
            &store,
            coverage.as_ref(),
            3159,
            &[format!("fix: covered ({NODE_138})")],
        ),
        None
    );
}

/// The pull-side auto-bump's view of `body` landed as the squash commit of
/// PR-3159: every spec id it would complete.
fn pull_completes(body: &str) -> Vec<String> {
    let message = format!("[AI:claude] fix(ship-from-seat): quarantine cleanup (#3159)\n\n{body}");
    // The scan's own extractors, as db_reconcile runs them on a `(#N)` subject.
    let subject = message.lines().next().unwrap();
    let is_ref = crate::db_reconcile::refs_completion_filter(subject, &message);
    let raw: Vec<String> = crate::pr_lookup::extract_referenced_spec_ids_from_commit(&message)
        .into_iter()
        .filter(|id| !is_ref.body(id))
        .collect();
    assert_eq!(
        raw,
        crate::trailer_coverage::commit_completion_ids(&message),
        "the mirror agrees with the scan"
    );
    raw
}

/// The incident branch commit, as the identity gate / forge default body
/// lists it.
const INCIDENT_SQUASH_BODY: &str = "* [AI:claude] fix(ship-from-seat): quarantine cleanup \
                                    (TASK-139)\n\n* chore: notes\n";

/// Ruling item 1, the squash hole: a squash ship of a branch whose commit
/// ends `(TASK-139)` hands the forge an explicit body the pull-time scan
/// completes nothing from.
#[test]
fn a_squash_ship_body_carries_no_uncovered_trailer_to_main() {
    assert_eq!(
        pull_completes(INCIDENT_SQUASH_BODY),
        vec!["TASK-139".to_string()],
        "guard: the forge's own body would complete the legacy spec"
    );
    let store = incident_store();
    let body = ship_trailer_check(
        Ok(store.clone()),
        |s| TrailerCoverage::for_pr(s, BRANCH, &[], Some(3159)),
        crate::forge::MergeMethod::Squash,
        3159,
        || unreachable!("a squash lands no branch commit verbatim"),
        || Ok(INCIDENT_SQUASH_BODY.to_string()),
    )
    .unwrap()
    .expect("every squash ship passes an explicit body");
    assert_eq!(pull_completes(&body), Vec::<String>::new(), "{body}");
    assert!(
        body.contains("(Refs TASK-139)"),
        "kept as a reference: {body}"
    );
    assert!(body.contains("* chore: notes"), "{body}");
}

/// A covered trailer on the same line keeps its completion; a `(#N)` group
/// stays in place.
#[test]
fn neutralizing_keeps_the_covered_trailers() {
    let store = incident_store();
    let coverage = TrailerCoverage::for_pr(&store, BRANCH, &[], Some(3159)).unwrap();
    let (body, notes) = coverage.neutralize_body(
        &store,
        &format!("* fix: a (TASK-139, {NODE_138}) (#12)\n* fix: b ({NODE_138})\n* fix: c (scope)"),
    );
    assert_eq!(
        body,
        format!(
            "* fix: a (Refs TASK-139) ({NODE_138}) (#12)\n* fix: b ({NODE_138})\n* fix: c (scope)"
        )
    );
    assert_eq!(pull_completes(&body), vec![NODE_138.to_string()]);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("TASK-1-114"), "{notes:?}");
}

/// An unclaimed branch has no coverage, so the body is passed unchanged —
/// but still explicitly, never left to the forge.
#[test]
fn an_unclaimed_squash_still_passes_an_explicit_body() {
    let body = ship_trailer_check(
        Ok(incident_store()),
        |s| TrailerCoverage::for_pr(s, "fix-thing", &[], None),
        crate::forge::MergeMethod::Squash,
        1,
        || unreachable!(),
        || Ok(INCIDENT_SQUASH_BODY.to_string()),
    )
    .unwrap();
    assert_eq!(body.as_deref(), Some(INCIDENT_SQUASH_BODY));
}

/// Ruling item 2: the check fails closed on an unreadable store or commit
/// range, and a rebase with an uncovered branch commit is refused.
#[test]
fn the_ship_trailer_check_fails_closed() {
    use crate::forge::MergeMethod;
    let coverage = |s: &RequirementsStore| TrailerCoverage::for_pr(s, BRANCH, &[], Some(3159));
    for method in [MergeMethod::Squash, MergeMethod::Rebase, MergeMethod::Merge] {
        let err = ship_trailer_check(
            Err(anyhow::anyhow!("corrupt store")),
            coverage,
            method,
            3159,
            || Ok(vec![]),
            || Ok(String::new()),
        )
        .expect_err("an unreadable store refuses");
        assert!(
            format!("{err:#}").contains("store could not be read"),
            "{err:#}"
        );
    }
    for method in [MergeMethod::Rebase, MergeMethod::Merge] {
        let err = ship_trailer_check(
            Ok(incident_store()),
            coverage,
            method,
            3159,
            || Err(anyhow::anyhow!("bad range")),
            || unreachable!(),
        )
        .expect_err("an unreadable range refuses");
        assert!(
            format!("{err:#}").contains("branch commits could not be read"),
            "{err:#}"
        );
        let err = ship_trailer_check(
            Ok(incident_store()),
            coverage,
            method,
            3159,
            || Ok(vec!["fix: x (TASK-139)".to_string()]),
            || unreachable!(),
        )
        .expect_err("an uncovered branch commit refuses");
        assert!(format!("{err:#}").contains("TASK-1-114"), "{err:#}");
        assert_eq!(
            ship_trailer_check(
                Ok(incident_store()),
                coverage,
                method,
                3159,
                || Ok(vec![format!("fix: x ({NODE_138})")]),
                || unreachable!(),
            )
            .unwrap(),
            None
        );
    }
    let err = ship_trailer_check(
        Ok(incident_store()),
        coverage,
        MergeMethod::Squash,
        3159,
        || unreachable!(),
        || Err(anyhow::anyhow!("uninspectable branch")),
    )
    .expect_err("an unreadable squash body refuses");
    assert!(format!("{err:#}").contains("uninspectable"), "{err:#}");
}

/// `branch_commit_messages` reads full messages and fails on a bad range.
#[test]
fn branch_commit_messages_reads_full_messages_and_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@t.t"]);
    git(root, &["config", "user.name", "t"]);
    git(
        root,
        &["commit", "-q", "--allow-empty", "-m", "chore: base"],
    );
    git(
        root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "fix: one (TASK-139)\n\nwhy",
        ],
    );
    git(root, &["commit", "-q", "--allow-empty", "-m", "fix: two"]);
    let messages = crate::trailer_coverage::branch_commit_messages(root, "HEAD~2", "HEAD").unwrap();
    assert_eq!(messages, vec!["fix: one (TASK-139)\n\nwhy", "fix: two"]);
    assert!(crate::trailer_coverage::branch_commit_messages(root, "nope", "HEAD").is_err());
}

/// Ruling item 2: `aida pr ship` calls the trailer check for every merge
/// method, before the merge, and hands its body to the forge.
#[test]
fn pr_ship_runs_the_trailer_check_before_the_merge() {
    let src = include_str!("../../pr_cmd/mod.rs");
    let start = src
        .find(concat!(
            "pub(crate) fn pr_ship_",
            "with_method_and_dispatch_ctx("
        ))
        .expect("the ship function");
    let body = &src[start..];
    let check = body
        .find(concat!("trailer_coverage::ship_", "trailer_check("))
        .expect("pr ship calls the trailer check");
    let call = &body[check..];
    let args_end = call.find(")?;").expect("the check's result is propagated");
    assert!(
        call[..args_end].contains("\n            merge_method,\n"),
        "the check sees every merge method"
    );
    let handed = body
        .find("squash_body: sanitized_squash_body")
        .expect("the body reaches the merge options");
    let merge = body
        .find(concat!("landing_merge::", "land("))
        .expect("the merge");
    assert!(check < handed && handed < merge);
    // No merge-method condition wraps the check: it sits in the same block
    // as the merge options the forge receives.
    let indent = |at: usize| {
        let line = &body[body[..at].rfind('\n').map_or(0, |i| i + 1)..];
        line.len() - line.trim_start().len()
    };
    let opts = body
        .find("let mut merge_opts = crate::forge::MergeOptions {")
        .expect("the merge options");
    assert_eq!(
        indent(check),
        indent(opts),
        "the check is not gated on the merge method"
    );
}

/// Acceptance 2, `--final-slice`: the rebase completion ids come from the same
/// coverage-filtered trailer, so the final slice completes the claimed spec
/// and never the legacy one.
#[test]
fn a_final_slice_rebase_completes_only_the_covered_spec() {
    let store = incident_store();
    let coverage = TrailerCoverage::for_pr(&store, BRANCH, &[], Some(3159));
    let trailer = crate::pr_cmd::ship_completion_trailer_for_method(
        &store,
        coverage.as_ref(),
        crate::forge::MergeMethod::Rebase,
        true,
        "[3/3] fix(ship-from-seat): quarantine cleanup (TASK-139)",
        BRANCH,
        "",
        false,
    );
    assert!(
        !trailer
            .ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case("TASK-139")),
        "{trailer:?}"
    );
    assert!(trailer.notes.iter().any(|n| n.contains("TASK-1-114")));
}

// trace:BUG-2826 | ai:claude
#[test]
fn bug_2826_the_title_trailer_wins_over_the_branch_name() {
    use crate::gate::review_verdict::{read_recorded_verdict, VerdictKind};

    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _transport = crate::review_pr_transport_fixture();
    let mut store = incident_store();
    store.requirements[0].agreed_id = Some("TASK-500".into());
    store.requirements[2].agreed_id = Some("TASK-500".into());
    let branch_id = id_of(&store, NODE_138);
    store.requirements[2]
        .relationships
        .push(rel(RelationshipType::Supersedes, branch_id));
    let (root, head) = incident_project(&store);
    let title = format!("[AI:claude] feat(x): slice ({NODE_140})");
    git(
        root.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/test/repo.git",
        ],
    );
    let gh = root.path().join("gh");
    let metadata = serde_json::json!({
        "url": "https://github.com/test/repo/pull/3159",
        "state": "OPEN", "labels": [],
        "baseRefName": "main", "headRefName": BRANCH, "headRefOid": head, "title": title,
    });
    crate::test_exec::write_executable(&gh, format!("#!/bin/sh\nprintf '%s\\n' '{metadata}'\n"));
    let path = format!("{}:/usr/bin:/bin", root.path().display());
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root.path(),
        None,
        &[
            ("PATH", Some(&path)),
            ("AIDA_TEST_GH_BINARY", Some(gh.to_str().unwrap())),
            ("AIDA_PROJECT_ROOT", root.path().to_str()),
            ("AIDA_DRIVE_ROOT", root.path().to_str()),
            ("AIDA_REVIEW_VERDICT_FILE", None),
            ("AIDA_FROM_PR_HEAD_SHA", None),
        ],
    );
    let title_ids = [NODE_140.into()];
    let check = |spec| review_record_check(&store, BRANCH, &[], &title_ids, 3159, spec);
    let note = check(NODE_140)
        .expect("recorded")
        .expect("mismatch reported");
    assert!(note.contains(NODE_140) && note.contains(NODE_138), "{note}");
    let record = |spec| {
        let reviewer = crate::gate::review_authority::IdentitySource {
            session_ids: vec!["independent-reviewer".into()],
            ..Default::default()
        };
        crate::gate::review_authority::with_identity_source(reviewer, || {
            crate::handle_review_record_at(
                root.path().to_path_buf(),
                spec,
                "approved",
                Some(&head),
                Some(BRANCH),
                Some("looks right"),
                &[],
                &[],
                Some(3159),
            )
        })
    };
    let err = record(NODE_138).unwrap_err().to_string();
    assert!(err.starts_with("refused:"), "{err}");
    for id in [NODE_140, NODE_138] {
        assert!(err.contains(&format!("{id} (TASK-500)")), "{err}");
    }
    assert!(!crate::gate::review_verdict::verdict_path(root.path(), NODE_138).exists());
    assert!(read_recorded_verdict(root.path(), "PR-3159").is_none());
    record(NODE_140).expect("the title spec records");
    let verdict = read_recorded_verdict(root.path(), NODE_140).expect("the title spec gets credit");
    assert_eq!(verdict.kind, VerdictKind::Approved);
    assert_eq!(verdict.reviewed_sha.as_deref(), Some(head.as_str()));
    assert!(read_recorded_verdict(root.path(), NODE_138).is_none());
    let scopes = [NODE_139.to_string()];
    assert_eq!(
        review_record_check(&store, BRANCH, &scopes, &[NODE_138.into()], 3159, NODE_138),
        Ok(None)
    );
    let branch = format!("{BRANCH}/{}", NODE_140.to_ascii_lowercase());
    let reversed = [NODE_140.into(), NODE_138.into()];
    assert_eq!(
        review_record_check(&store, &branch, &scopes, &reversed, 3159, NODE_138),
        Ok(None)
    );
}

// trace:BUG-2826 | ai:codex
#[test]
fn bug_2826_qualified_title_adds_only_its_own_outside_credit() {
    use crate::gate::review_verdict::{read_recorded_verdict, VerdictKind};

    let mut store = incident_store();
    store.requirements[2].agreed_id = Some("TASK-500".into());
    let title_id = id_of(&store, NODE_140);
    store.requirements[1]
        .relationships
        .push(rel(RelationshipType::SupersededBy, title_id));
    let fallback = TrailerCoverage::for_pr(&store, BRANCH, &[], Some(3159)).unwrap();
    assert!(fallback.uncovered(&store, NODE_140).is_some());
    assert!(fallback.uncovered(&store, NODE_139).is_some());

    let (root, head) = incident_project(&store);
    let title = format!("feat(x): slice ({NODE_140})");
    let record = |spec| record_approval(root.path(), &head, spec, Some(&title));
    let err = record(NODE_139)
        .expect_err("a spec related only to the title claim must be refused")
        .to_string();
    assert!(err.contains("nothing was recorded"), "{err}");
    assert!(read_recorded_verdict(root.path(), NODE_139).is_none());
    assert!(read_recorded_verdict(root.path(), "PR-3159").is_none());

    let ledger = root.path().join(".aida/review-authorship.jsonl");
    let author = serde_json::json!({
        "scope": NODE_140, "lease_id": "prior-author", "branch": "other-branch",
        "tokens": ["session:independent-reviewer"], "recorded_at": "2026-12-05T00:00:00Z",
    });
    std::fs::write(&ledger, format!("{author}\n")).unwrap();
    let err = record("TASK-500").expect_err("the title spec's author cannot approve it");
    assert!(
        err.to_string().contains("cannot approve its own work"),
        "{err:#}"
    );
    for key in ["TASK-500", NODE_140, "PR-3159"] {
        assert!(!crate::gate::review_verdict::verdict_path(root.path(), key).exists());
    }
    std::fs::remove_file(ledger).unwrap();

    record(NODE_140).expect("the qualified title spec records outside branch coverage");
    let verdict = read_recorded_verdict(root.path(), NODE_140).expect("the title spec gets credit");
    assert_eq!(verdict.kind, VerdictKind::Approved);
    assert_eq!(verdict.reviewed_sha.as_deref(), Some(head.as_str()));
}

// trace:BUG-2826 | ai:claude
#[test]
fn bug_2826_the_branch_decides_without_a_title_trailer() {
    let store = incident_store();
    let scopes = [NODE_139.to_string()];
    let refs = format!("feat(x): slice (Refs {NODE_140})");
    let repeated = format!("{refs} ({})", NODE_140.to_ascii_lowercase());
    for title in [
        None,
        Some("feat(x): no trailer"),
        Some(&refs),
        Some(&repeated),
    ] {
        let ids = parse::title_completion_ids(title.unwrap_or_default());
        let check = |spec| review_record_check(&store, BRANCH, &scopes, &ids, 3159, spec);
        assert_eq!(check(NODE_138), Ok(None), "{title:?}");
        assert_eq!(check(NODE_139), Ok(None), "{title:?}");
        assert!(check(NODE_140).unwrap_err().contains(NODE_138), "{title:?}");
    }
}
