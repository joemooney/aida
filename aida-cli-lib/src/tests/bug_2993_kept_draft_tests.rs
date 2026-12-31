//! BUG-2993: a draft whose recording failed for good is named, and the text
//! says the next review puts it aside by itself.
// trace:BUG-2993 | ai:claude

use super::draft_handoff_refusal;

#[test]
fn a_kept_draft_is_named_and_is_put_aside_by_the_next_review() {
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
    // trace:BUG-3143 | ai:claude
    assert!(
        why.contains("the next review of PR-3 puts it aside by itself"),
        "{why}"
    );
    assert!(
        !why.contains("remov") && !why.contains("refused while"),
        "{why}"
    );
    assert_eq!(
        draft_handoff_refusal(&e, &[], 3),
        "reviewer draft handoff refused: forge read failed"
    );
}
