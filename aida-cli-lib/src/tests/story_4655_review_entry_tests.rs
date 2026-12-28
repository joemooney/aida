//! STORY-4655: the review hook files its "Review PR-<n>" entry with the
//! review-entry mark, and the review commands find such an entry by PR-<n>
//! whether it holds a global number or only its local ID.
// trace:STORY-4655 | ai:claude

use super::bug_2404_add_output_identity_tests::{assert_filed_linked_queued, Fixture, Opts, LOCAL};
use super::*;
use aida_core::{QueueEntry, Requirement, RequirementsStore};

#[cfg(unix)]
#[test]
fn story_4655_the_review_hook_files_its_entry_with_the_mark() {
    let fx = Fixture::new(Opts::add(&format!(
        "Added: {LOCAL} - Review PR-42: thing\n"
    )));
    let (outcome, calls) = fx.run();
    assert_filed_linked_queued(&outcome, &calls, LOCAL, "Review PR-42: thing");
    let add = calls.adds()[0];
    assert!(
        add.windows(2)
            .any(|w| w[0] == "--tags" && w[1] == aida_core::models::REVIEW_ENTRY_TAG),
        "{add:?}"
    );
}

/// A queued "Review PR-77" entry with a local ID in the real shape (node
/// part in lower case) and, when `agreed` is given, a global number.
fn seed_entry(root: &std::path::Path, agreed: Option<&str>) -> Requirement {
    let mut entry = Requirement::new("Review PR-77: release(v2)".into(), String::new());
    entry.spec_id = Some("STORY-b6b1278890774ef993d2ebc327862470-7".into());
    entry.agreed_id = agreed.map(Into::into);
    entry.req_type = aida_core::RequirementType::Story;
    entry.status = aida_core::RequirementStatus::Approved;
    entry
        .tags
        .insert(aida_core::models::REVIEW_ENTRY_TAG.into());
    let mut store = RequirementsStore::default();
    store.requirements.push(entry.clone());
    crate::test_env::home_fixture_backend(root)
        .unwrap()
        .save(&store)
        .unwrap();
    entry
}

fn queue_for_reviewer(storage: &Storage, entry: &Requirement) {
    storage
        .queue_add(QueueEntry {
            user_id: "u".into(),
            requirement_id: entry.id,
            position: 1000,
            added_by: "u".into(),
            note: None,
            added_at: chrono::Utc::now(),
            for_role: Some("reviewer".into()),
            for_scope: None,
            for_session: None,
            added_by_machine: None,
            advisor_scope_stamp: None,
        })
        .unwrap();
}

#[test]
fn story_4655_queue_work_pr_finds_the_entry_with_and_without_a_number() {
    for agreed in [None, Some("STORY-3400")] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("aida-store");
        let entry = seed_entry(&root, agreed);
        let storage = Storage::new(&root);
        queue_for_reviewer(&storage, &entry);
        let plan = crate::queue_cmd::resolve_queue_work_plan(
            &storage,
            "u",
            Some("PR-77"),
            None,
            false,
            true,
            false,
            Some("reviewer"),
        )
        .unwrap_or_else(|e| panic!("{agreed:?}: {e:#}"));
        let local = entry.spec_id.clone().unwrap();
        assert_eq!(plan.entries.len(), 1, "{agreed:?}");
        assert_eq!(plan.entries[0].spec_id, local);
        assert_eq!(plan.anchor_display, agreed.map_or(local, str::to_string));
        assert_eq!(plan.review_target, Some((ReviewForge::GitHub, 77)));
    }
}

#[test]
fn story_4655_review_lookups_find_the_entry_with_and_without_a_number() {
    for agreed in [None, Some("STORY-3400")] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("aida-store");
        let entry = seed_entry(&root, agreed);
        let storage = Storage::new(&root);
        queue_for_reviewer(&storage, &entry);
        let lookup =
            crate::pr_lookup::queued_review_story_for_pr(&storage, "u", ReviewForge::GitHub, 77);
        assert!(lookup.is_found(), "{agreed:?}: {lookup:?}");
        let store = storage.load().unwrap();
        let found =
            crate::pr_lookup::canonical_review_story(&store, ReviewForge::GitHub, 77, None, None);
        assert_eq!(found.map(|r| r.id), Some(entry.id), "{agreed:?}");
    }
}
