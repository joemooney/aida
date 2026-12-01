#[test]
fn acceptance_fences_hide_examples_and_preserve_real_criteria() {
    // trace:TASK-3743 | ai:codex
    for description in [
        "## Acceptance\n~~~text\n- [ ] example\nAcceptance:\n- [ ] fake marker",
        "**Acceptance:**\n   ~~~text\n- [ ] example\n~~~\n- [ ] outside section",
        "````\n```\n~~~~\n## Acceptance\n- [ ] fake heading",
    ] {
        assert!(parse_acceptance_criteria("BUG-1", description).is_empty());
    }
    let description = "   ~~~~text\r\n```\r\n~~~\r\n~~~~ not a closer\r\n## Acceptance\r\n- [ ] example\r\n~~~~~ \t\r\n## Acceptance\r\n```invalid`info\r\n- [ ] real criterion\r\n  ~~~\r\n  - [ ] nested example\r\n  ~~~";
    let criteria = parse_acceptance_criteria("BUG-1", description);
    assert!(matches!(&criteria[..], [criterion] if criterion.text == "real criterion"));
}
