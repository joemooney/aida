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
