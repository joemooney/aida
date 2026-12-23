//! BUG-2993: a draft whose recording failed for good is named, and the text
//! says a new review is refused while it is kept.
// trace:BUG-2993 | ai:claude

use super::draft_handoff_refusal;

#[test]
fn a_kept_draft_is_named_and_removing_it_is_said_to_discard_it() {
    let e = anyhow::anyhow!("forge read failed");
    let kept = [std::path::PathBuf::from(
        "/wt/.aida/review-verdicts/draft-1/draft.json",
    )];
    let why = draft_handoff_refusal(&e, &kept, 3);
    assert!(
        why.starts_with("reviewer draft handoff refused: forge read failed"),
        "{why}"
    );
    assert!(
        why.contains("kept at /wt/.aida/review-verdicts/draft-1/draft.json"),
        "{why}"
    );
    assert!(
        why.contains("a new review of PR-3 is refused while it is there"),
        "{why}"
    );
    assert!(
        why.contains("removing its draft folder discards it"),
        "{why}"
    );
    assert_eq!(
        draft_handoff_refusal(&e, &[], 3),
        "reviewer draft handoff refused: forge read failed"
    );
}
