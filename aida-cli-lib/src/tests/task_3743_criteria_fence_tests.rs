use crate::criteria::{acceptance_criteria, parse_acceptance_criteria};

#[test]
fn task_3743_criteria_reopened_after_publication_veto_landing() {
    use crate::db_reconcile::{complete_flip_under_lock, AutoBumpFlip};
    use crate::pr_cmd::ship_completion_trailer;
    let (dir, storage) = store_with(vec![spec("BUG-1", RequirementStatus::Done)]);
    let mut store = storage.load().unwrap();
    let flip = AutoBumpFlip::new("BUG-1".into(), "abcdef1".into(), RequirementStatus::Done);
    let now = chrono::Utc::now();
    for (marker, completes) in [('x', true), (' ', false)] {
        store.requirements[0].description = format!("## Acceptance\n- [{marker}] Real criterion\n");
        let trailer = ship_completion_trailer(&store, None, "fix: x (BUG-1)", "BUG-1", "", false);
        assert_eq!(!trailer.ids.is_empty(), completes);
        let landed = complete_flip_under_lock(&mut store.clone(), &flip, now, dir.path());
        assert_eq!(landed, completes);
    }
}

#[test]
fn task_3743_acceptance_fences_hide_examples_and_preserve_real_criteria() {
    // trace:TASK-3743 | ai:codex
    for description in [
        "## Acceptance\n~~~text\n- [ ] example\nAcceptance:\n- [ ] fake marker",
        "**Acceptance:**\n   ~~~text\n- [ ] example\n~~~\n## Notes\n- [ ] outside section",
        "````\n```\n~~~~\n## Acceptance\n- [ ] fake heading",
    ] {
        assert!(parse_acceptance_criteria("BUG-1", description).is_empty());
    }
    for section in ["## Acceptance", "Acceptance:"] {
        let description = format!("{section}\n> ~~~\n> - [ ] example\n> ~~~\n- [ ] real");
        let (criteria, unchecked) = acceptance_criteria(&description);
        assert_eq!(criteria, ["real"]);
        assert!(unchecked);
    }
    let description = "   ~~~~text\r\n```\r\n~~~\r\n~~~~ not a closer\r\n## Acceptance\r\n- [ ] example\r\n~~~~~ \t\r\n## Acceptance\r\n```invalid`info\r\n- [ ] real criterion\r\n  ~~~\r\n  - [ ] nested example\r\n  ~~~";
    let criteria = parse_acceptance_criteria("BUG-1", description);
    assert!(matches!(&criteria[..], [criterion] if criterion.text == "real criterion"));
}

#[test]
fn task_3743_acceptance_controls_publication() {
    // trace:TASK-3743 | ai:codex
    let legacy = "Acceptance:\n\nAC1. Existing criterion\n\n- [ ] Remaining criterion\n";
    let tab = "## Acceptance\n-\t[ ] Real criterion\n";
    let expected = ["AC1. Existing criterion", "Remaining criterion"];
    assert_eq!(acceptance_criteria("Acceptance:\n2) Second outcome").0, ["Second outcome"]);
    assert_eq!(acceptance_criteria(legacy).0, expected);
    assert_eq!(acceptance_criteria(tab).0, ["Real criterion"]);
    for (description, completes) in [
        ("- [ ] real", false),
        ("~~~text\n- [ ] example\n~~~", true),
        ("    ```text\n    - [ ] example\n    ```", true),
        ("> ~~~\n> - [ ] example\n> ~~~\n- [ ] real", false),
        ("- [x] done\n  - [ ] nested", false),
    ]
    .into_iter()
    .map(|(body, completes)| (format!("## Acceptance\n{body}\n"), completes))
    .chain([(legacy.into(), false), (tab.into(), false)])
    {
        let mut req = spec("BUG-1", RequirementStatus::InProgress);
        req.description = description;
        let (_dir, storage) = store_with(vec![req]);
        let mut store = storage.load().unwrap();
        assert_eq!(completes_spec(Some(&store), "BUG-1", false), completes);
        let verdict =
            push_completion_with(&storage, "BUG-1", "fix: x (BUG-1)", "a", || {}).unwrap();
        assert_eq!((verdict.completes, verdict.moved), (completes, completes));
        let done = status(&storage, "BUG-1") == RequirementStatus::Done;
        assert_eq!(done, completes);

        // Exercise the locked refusal independently of the snapshot's checkbox decision.
        let req = &store.requirements[0];
        let (id, evidence) = (req.id, slice_evidence(&store, req));
        assert_eq!(
            done_write_under_lock(&mut store, id, &evidence, |_| true),
            completes
        );
    }
}
