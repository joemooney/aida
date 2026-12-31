//! BUG-3143: a left review draft is put aside only when its starting program
//! is gone, and its one line names nothing it cannot vouch for.
// trace:BUG-3143 | ai:claude

use super::{save_left, starter_gone};
use crate::gate::review_marker::{marker_path, write, Marker};
use std::path::Path;

const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";

fn marker(change: impl FnOnce(&mut Marker)) -> Marker {
    let mut m = Marker::for_this_process(7, Some(NEW), None, "reviewer pickup");
    change(&mut m);
    m
}

#[cfg(unix)]
#[test]
fn bug_3143_only_a_proven_end_of_the_starter_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert!(starter_gone(root, 7), "no marker");
    let mut ended = std::process::Command::new("sh")
        .args(["-c", "read _"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = aida_core::liveness::process_start_identity(ended.id());
    drop(ended.stdin.take());
    ended.wait().unwrap();
    let kept = [
        marker(|_| {}),
        marker(|m| m.started_at -= 2 * 3600 + 60),
        marker(|m| m.host = "elsewhere.invalid".into()),
        marker(|m| m.pid = 0),
        marker(|m| m.pid_start = None),
    ];
    for m in kept {
        write(root, &m).unwrap();
        assert!(!starter_gone(root, 7), "{m:?}");
    }
    std::fs::write(marker_path(root, 7), b"pid=1\n\xff\xfe").unwrap();
    assert!(!starter_gone(root, 7), "an unreadable marker");
    write(
        root,
        &marker(|m| {
            m.pid = ended.id();
            m.pid_start = start;
            m.head_sha = OLD.into();
        }),
    )
    .unwrap();
    assert!(starter_gone(root, 7), "a dead starter, for another head");
    let body = std::fs::read_to_string(marker_path(root, 7)).unwrap();
    let again = |name: &str| {
        let line = body.lines().find(|l| l.starts_with(&format!("{name}=")));
        line.unwrap().to_string()
    };
    for more in [again("pid"), again("pid_start"), again("host"), "?".into()] {
        std::fs::write(marker_path(root, 7), format!("{body}{more}\n")).unwrap();
        assert!(!starter_gone(root, 7), "{more}");
    }
}

/// A launch folder under `tree` that reviewed `head`, holding `draft`.
fn left(tree: &Path, name: &str, head: &str, draft: &str) {
    let dir = tree.join(".aida/review-verdicts").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let launch = serde_json::json!({"version": 1, "pr": 7, "head": head});
    std::fs::write(dir.join("launch.json"), launch.to_string()).unwrap();
    std::fs::write(dir.join("draft.json"), draft).unwrap();
}

fn draft(head: &str, summary: &str) -> String {
    serde_json::json!({
        "version": 1, "pr": 7, "reviewed_sha": head, "verdict": "request-changes",
        "summary": summary, "findings": ["[P1] a complete finding"],
    })
    .to_string()
}

fn lines(root: &Path) -> Vec<String> {
    crate::events::read_all(root)
        .into_iter()
        .filter_map(|event| match event.kind {
            crate::events::EventKind::ReviewLeft { text } => Some(text),
            _ => None,
        })
        .collect()
}

fn copies(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root.join(".aida/review-left"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn bug_3143_a_draft_of_an_older_head_is_copied_without_a_line() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, tree) = (tmp.path().join("main"), tmp.path().join("tree"));
    left(&tree, "draft-one", OLD, &draft(OLD, "complete"));
    save_left(&root, &tree, "PR-7", NEW).unwrap();
    assert_eq!(copies(&root), ["PR-7-111111111111-draft-one.json"]);
    assert!(lines(&root).is_empty(), "{:?}", lines(&root));
}

#[test]
fn bug_3143_a_launch_name_with_a_line_end_or_an_escape_is_never_printed() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, tree) = (tmp.path().join("main"), tmp.path().join("tree"));
    left(&tree, "draft-a\nb", NEW, &draft(NEW, "first"));
    left(&tree, "draft-x\u{1b}[2J", NEW, &draft(NEW, "second"));
    save_left(&root, &tree, "PR-7", NEW).unwrap();
    assert_eq!(
        copies(&root),
        ["PR-7-222222222222-1.json", "PR-7-222222222222.json"]
    );
    let lines = lines(&root);
    assert_eq!(lines.len(), 2, "{lines:?}");
    for line in lines {
        assert!(!line.contains('\n') && !line.contains('\u{1b}'), "{line:?}");
        assert!(
            line.contains("Its unproven findings, not a verdict"),
            "{line}"
        );
    }
}

#[test]
fn bug_3143_an_unreadable_draft_is_not_called_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, tree) = (tmp.path().join("main"), tmp.path().join("tree"));
    left(&tree, "draft-one", NEW, "{not a draft");
    save_left(&root, &tree, "PR-7", NEW).unwrap();
    let copy = root.join(".aida/review-left/PR-7-222222222222-draft-one.json");
    assert_eq!(
        lines(&root),
        [format!(
            "A review of PR 7 at {NEW} ended without being recorded and left an unreadable draft, not a verdict: {}. A new review starts.",
            copy.display()
        )]
    );
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "{not a draft");
}

#[test]
fn bug_3143_the_same_copy_twice_says_one_line_and_overwrites_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, tree) = (tmp.path().join("main"), tmp.path().join("tree"));
    let dir = root.join(".aida/review-left");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("PR-7-222222222222-draft-one.json"), "other").unwrap();
    left(&tree, "draft-one", NEW, &draft(NEW, "complete"));
    save_left(&root, &tree, "PR-7", NEW).unwrap();
    save_left(&root, &tree, "PR-7", NEW).unwrap();
    assert_eq!(
        copies(&root),
        [
            "PR-7-222222222222-draft-one-1.json",
            "PR-7-222222222222-draft-one.json"
        ]
    );
    let kept = std::fs::read_to_string(dir.join("PR-7-222222222222-draft-one.json"));
    assert_eq!(kept.unwrap(), "other");
    assert_eq!(lines(&root).len(), 1, "{:?}", lines(&root));
}
