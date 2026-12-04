// trace:TASK-3720 | ai:codex
#[test]
fn task3720_multiline_hold_renders_one_pass_row() {
    let mut counts = PassCounts::default();
    let (category, reason) = ("held by exited attempts", "PR-7: refused\r\nholder\nretry");
    counts.skipped.insert(category.into(), vec![reason.into()]);
    let report = next_pass_report(None, &counts, &[], Utc::now());
    assert_eq!(report.skipped[category], [reason]);
    let line = pass_log_line(&report);
    assert_eq!(line.lines().count(), 1, "{line}");
    assert!(line.ends_with("1 held by exited attempts (PR-7: refused)"));
}
