//! BUG-2888: a PR whose branch or title names its spec by the short node
//! label resolves to that spec: `pr_gate_subject` hands the gate the one
//! canonical ID, literal-first.
// trace:BUG-2888 | ai:claude
use super::*;
use aida_core::node_alias::{install_for_thread, install_for_thread_with_literals, NodeAliasMap};

const HOME: &str = "fedcba9876543210fedcba9876543210";
const OTHER: &str = "0123456789abcdef0123456789abcdef";

fn aliases() -> NodeAliasMap {
    let mut map = NodeAliasMap::default();
    assert!(map.set("HOME", HOME).is_ok());
    assert!(map.set("OTHER", OTHER).is_ok());
    map
}

fn full() -> String {
    format!("TASK-{}-2139", HOME.to_ascii_uppercase())
}

/// The ids `pr_gate_subject` gives the gate for a PR whose forge head is
/// `branch`, with `known` (the title's ids) and no commit trailers.
fn gate_ids(root: &std::path::Path, branch: &str, known: &[String]) -> Vec<String> {
    let subject = crate::ReviewPrSubject {
        head_ref: branch.into(),
        commit_subjects: Vec::new(),
    };
    crate::with_review_pr_subject(subject, || pr_gate_subject(root, 42, known, Some(branch))).0
}

/// AC1: a label branch with a full-form title, and the reverse, give the one
/// canonical ID once.
#[test]
fn a_label_and_its_full_form_are_one_gate_id() {
    let root = tempfile::tempdir().unwrap();
    let _map = install_for_thread(aliases());
    assert_eq!(full(), aliases().expand("TASK-HOME-2139").unwrap());
    let ids = gate_ids(root.path(), "task-home-2139-fix", &[full()]);
    assert_eq!(ids, vec![full()]);
    let branch = format!("task-{}-2139-fix", HOME);
    let ids = gate_ids(root.path(), &branch, &["TASK-HOME-2139".to_string()]);
    assert_eq!(ids, vec![full()]);
}

/// AC2: an excluded spec named only by its label reaches the exclusion check
/// under its canonical ID, which resolves to the stored spec.
#[test]
fn a_label_named_spec_reaches_the_exclusion_check_resolved() {
    let root = tempfile::tempdir().unwrap();
    let _map = install_for_thread(aliases());
    let ids = gate_ids(root.path(), "task-home-2139-fix", &[]);
    assert_eq!(ids, vec![full()]);
    let mut req = aida_core::Requirement::new("excluded".into(), "a long enough body".into());
    req.spec_id = Some(full());
    req.tags.insert("security".into());
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    let specs = crate::gate::mandate_ship::resolve_exclusion_specs(
        Some(&store),
        root.path(),
        &ids,
        Default::default(),
        false,
    );
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].id, full());
    assert!(specs[0].current.is_some(), "the canonical ID resolves");
}

/// AC3: a label no node carries, and a label-shaped ID stored literally, stay
/// exactly as written.
#[test]
fn an_unknown_or_literally_stored_label_stays_as_written() {
    let root = tempfile::tempdir().unwrap();
    let _map = install_for_thread(aliases());
    let ids = gate_ids(root.path(), "task-nope-2139-fix", &[]);
    assert_eq!(ids, vec!["TASK-NOPE-2139".to_string()]);
    let ids = vec!["TASK-NOPE-2139".to_string(), "TASK-2139".to_string()];
    assert_eq!(canonical_spec_ids(ids.clone()), ids);
    drop(_map);
    let _map =
        install_for_thread_with_literals(aliases(), |id| id.eq_ignore_ascii_case("TASK-HOME-2139"));
    let ids = gate_ids(root.path(), "task-home-2139-fix", &[]);
    assert_eq!(ids, vec!["TASK-HOME-2139".to_string()]);
}

/// AC4: a PR named by a label finds the verdict recorded for its canonical
/// spec; a label that maps to a different spec does not.
#[test]
fn a_label_finds_its_own_spec_verdict_and_no_other() {
    let root = tempfile::tempdir().unwrap();
    let _map = install_for_thread(aliases());
    let path = crate::gate::review_verdict::verdict_path(root.path(), &full());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"verdict":"approve","reviewed_sha":"abc123","summary":"ok"}"#,
    )
    .unwrap();
    let candidates = |branch: &str| {
        let ids = gate_ids(root.path(), branch, &[]);
        crate::gate::ship::merge_gate_verdict_candidates(
            &[root.path()],
            crate::gate::ledger::ChangeKey::pr(42),
            &ids,
            None,
        )
    };
    let own = candidates("task-home-2139-fix");
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(own[0].reviewed_sha.as_deref(), Some("abc123"));
    assert!(candidates("task-other-2139-fix").is_empty());
}

/// The author sessions found for a PR on `branch` titled by `known`, with an
/// author whose claim record is scoped `scope` on another branch.
fn author_found(root: &std::path::Path, branch: &str, known: &[String], scope: &str) -> bool {
    let subject = crate::ReviewPrSubject {
        head_ref: branch.into(),
        commit_subjects: Vec::new(),
    };
    let (_, head, _, authorship) =
        crate::with_review_pr_subject(subject, || pr_gate_subject(root, 42, known, Some(branch)));
    let record = crate::gate::review_authority::AuthorshipRecord {
        scope: scope.into(),
        lease_id: "lease-author".into(),
        branch: "an-unrelated-branch".into(),
        tokens: vec!["session:author".into()],
        recorded_at: "2026-12-11T00:00:00Z".into(),
        launch: None,
    };
    let sessions = crate::gate::review_authority::author_sessions(
        &[],
        &[record],
        &authorship,
        head.as_deref(),
        |_| None,
    );
    // The self-approval refusal: an approval whose recorder matches an author
    // session (gate/ship.rs approval_authority_refusal).
    sessions
        .iter()
        .any(|s| s.matches(&["session:author".to_string()]))
}

/// Review finding 1: an author whose lease names the spec by its label is
/// still the author of a PR named by the full form, so their own approval is
/// refused; an author of another node's spec is not.
#[test]
fn a_label_scoped_author_is_refused_self_approval_of_a_full_named_pr() {
    let root = tempfile::tempdir().unwrap();
    let _map = install_for_thread(aliases());
    let full_branch = format!("task-{}-2139-fix", HOME);
    assert!(author_found(
        root.path(),
        &full_branch,
        &[full()],
        "TASK-HOME-2139"
    ));
    assert!(author_found(
        root.path(),
        &full_branch,
        &[],
        "task-home-2139"
    ));
    assert!(!author_found(
        root.path(),
        &full_branch,
        &[],
        "TASK-OTHER-2139"
    ));
}

/// The reverse: an author whose lease names the full form is the author of a
/// PR named by the label, and so is one who typed the label.
#[test]
fn a_full_scoped_author_is_refused_self_approval_of_a_label_named_pr() {
    let root = tempfile::tempdir().unwrap();
    let _map = install_for_thread(aliases());
    assert!(author_found(
        root.path(),
        "task-home-2139-fix",
        &[],
        &full()
    ));
    let title = ["TASK-HOME-2139".to_string()];
    assert!(author_found(
        root.path(),
        "unrelated-head",
        &title,
        "TASK-HOME-2139"
    ));
    assert!(!author_found(
        root.path(),
        "task-other-2139-fix",
        &[],
        &full()
    ));
}
