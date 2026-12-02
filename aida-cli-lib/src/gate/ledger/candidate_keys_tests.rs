// trace:TASK-3683 | ai:codex
use super::*;

#[test]
fn task_3683_candidate_keys_require_the_marker() {
    let (_tmp, root) = root();
    let _env = uncontained();
    append(&root, ChangeKey::pr(1), "BUG-1", &record("approved", 0));
    std::fs::remove_file(marker_file(&root)).unwrap();
    assert!(store::writer_fenced(&root));
    assert_eq!(project::spec_change_keys(&root, "BUG-1"), None);
}

#[test]
fn task_3683_candidate_keys_use_certified_bindings() {
    let (_tmp, root) = root();
    let _env = uncontained();
    append(&root, ChangeKey::pr(1), "BUG-1", &record("approved", 0));
    assert_eq!(project::spec_change_keys(&root, "BUG-1").unwrap(), ["PR-1"]);
    std::fs::remove_file(store::legacy_lock_file(&root)).unwrap();
    assert_eq!(project::spec_change_keys(&root, "BUG-1"), None);
}

#[test]
fn task_3683_candidate_keys_refuse_malformed_bindings() {
    let (_tmp, root) = root();
    let _env = uncontained();
    let mut verdict = record("changes_requested", 0);
    verdict.insert("mode".into(), serde_json::json!(project::PHASE3_MODE));
    append(&root, ChangeKey::pr(1), "BUG-1", &verdict);
    let label = bindings_dir(&root).join("BUG-1");
    std::fs::remove_dir_all(&label).unwrap();
    std::fs::write(label, "invalid binding directory").unwrap();
    std::fs::remove_file(ledger_dir(&root).join("by-spec/BUG-1.json")).unwrap();
    assert_eq!(marker_state(&root).unwrap(), MarkerState::Complete);
    assert!(store::writer_fenced(&root));
    assert_eq!(project::spec_change_keys(&root, "BUG-1"), None);

    let bound = crate::gate::review_verdict::verdict_keys(&root)
        .into_iter()
        .filter_map(|key| project::newest_verdict_event(&root, &key))
        .find(|event| event.spec.as_deref() == Some("BUG-1"))
        .unwrap();
    assert_eq!(bound.change, "PR-1");
}
