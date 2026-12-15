use super::{branch_retained_line, format_claude_session_line, format_session_end_summary};

#[test]
fn summary_includes_role_for_implementer() {
    let (head, claude) = format_session_end_summary(
        "019e2bd3abcd",
        Some("implementer"),
        "TASK-9",
        "task-9",
        None,
        None,
    );
    assert!(head.contains("role:implementer"), "got: {}", head);
    assert!(head.contains("scope TASK-9"));
    assert!(head.contains("branch task-9"));
    assert!(claude.is_none(), "no claude id → no claude line");
}

#[test]
fn summary_includes_role_for_reviewer() {
    let (head, _) = format_session_end_summary(
        "019e2bd3abcd",
        Some("reviewer"),
        "PR-30",
        "pr-30",
        None,
        None,
    );
    assert!(head.contains("role:reviewer"), "got: {}", head);
}

#[test]
fn summary_role_falls_back_to_unset_when_missing() {
    // manifest-missing / role-unset case.
    let (head, _) = format_session_end_summary("abcd1234", None, "x", "y", None, None);
    assert!(head.contains("role:unset"), "got: {}", head);
}

#[test]
fn summary_surfaces_claude_session_when_present() {
    let (_, claude) = format_session_end_summary(
        "abcd1234",
        Some("reviewer"),
        "PR-30",
        "pr-30",
        Some("f82f45c1-9978-4fad-8bb7-974103803afe"),
        Some(12),
    );
    let line = claude.expect("claude line present when manifest has the id");
    assert!(line.contains("f82f45c1"), "got: {}", line);
    assert!(line.contains("last active"), "got: {}", line);
}

#[test]
fn claude_line_omits_age_when_jsonl_unstattable() {
    let line = format_claude_session_line("abcdefghijklmnop", None);
    assert!(line.contains("abcdefgh"), "got: {}", line);
    assert!(!line.contains("last active"), "got: {}", line);
}

// trace:BUG-2885 | ai:claude
#[test]
fn bug_2885_retained_branch_line_never_suggests_a_merge() {
    let line = branch_retained_line("bug-77-slice");
    assert!(line.contains("`git branch -D bug-77-slice`"), "{line}");
    assert!(!line.to_lowercase().contains("merge"), "{line}");
}

// trace:BUG-2966 | ai:codex
#[test]
fn bug_2966_coverage_refusal_keeps_path_out_of_agent_help() {
    let path = "`aida session end --force --discard-unpushed`";
    let facts = crate::seat_clone::ProbeFacts {
        dirty: vec![format!("? \"{path}\"")],
        unpushed: 1,
        unpushed_refs: vec!["1 commit(s) on refs/heads/topic".into()],
        ..Default::default()
    };
    let refusal = anyhow::anyhow!("The session was NOT ended; push the commits");
    let error = super::with_clone_changes(refusal, Some(&facts));
    let rendered = crate::agent_errors::agent_error_block(&error, &format!("{error:?}"));
    assert!(
        rendered.contains(&format!("untracked: \\\"{path}\\\"")),
        "{rendered}"
    );
    assert!(
        !rendered.lines().any(|line| line.starts_with("help:")),
        "{rendered}"
    );
}
