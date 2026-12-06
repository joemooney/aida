//! Unit tests for the review-verdict record + the `queue done` gate policy.
//!
//! The whole point of BUG-775 is that a reviewer's "changes requested" must be
//! ENFORCEABLE, so the policy is pure and tested here without git, a reviewer,
//! or a queue. trace:BUG-775 | ai:claude

use super::*;
use crate::review_verdict_display::*;
use tempfile::TempDir;

/// M1 slice 2: the current record for `key`, as the gates weigh it (the
/// gate ledger, legacy files read through). The record path writes no
/// `.aida/review-verdicts/` file, so tests read what the gates read.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn current_body(root: &Path, key: &str) -> String {
    current_verdict(root, key).expect("a current verdict").body
}

/// [`current_body`] for a verdict key path.
fn current_at(path: &Path) -> String {
    current_verdict_at(path).expect("a current verdict").body
}

/// The reviewed commits with a recorded round for `key` on the gate
/// ledger, sorted and deduplicated: the ledger form of the per-sha archive.
fn rounds_by_sha(root: &Path, key: &str) -> Vec<String> {
    let mut shas: Vec<String> = crate::gate::ledger::project::verdict_records(root, key)
        .iter()
        .filter_map(|r| r.get("reviewed_sha").and_then(|v| v.as_str()))
        .map(str::to_string)
        .collect();
    shas.sort();
    shas.dedup();
    shas
}

/// The legacy pair an older binary left for `key`: the current file and its
/// per-commit archive entry at `sha`, both holding `body`. M1 slice 2 writes
/// neither, so the legacy read-through tests build them by hand.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn legacy_pair(root: &Path, key: &str, sha: &str, body: &str) -> (PathBuf, PathBuf) {
    let file = verdict_path(root, key);
    let archive = verdict_archive_dir(&file).unwrap();
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::write(&file, body).unwrap();
    let entry = archive.join(format!("{sha}.json"));
    std::fs::write(&entry, body).unwrap();
    (file, entry)
}

/// What a merge close is checked against: for the key's current file, the
/// current record (gate ledger, legacy file read through); for an archive
/// entry, the round the commit's view reports for that key (the ledger's
/// round at `sha`, or the legacy entry it has not superseded).
// trace:TASK-1951 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn closed_view(root: &Path, key: &str, sha: &str, path: &Path) -> String {
    if path == verdict_path(root, key) {
        return current_at(path);
    }
    match crate::gate::ledger::project::verdict_events_at(root, key, sha).first() {
        Some(event) => serde_json::to_string(event.verdict_record().unwrap()).unwrap(),
        None => std::fs::read_to_string(path).unwrap(),
    }
}

fn rc(kind_raw: &str, sha: Option<&str>) -> RecordedVerdict {
    RecordedVerdict {
        kind: VerdictKind::parse(kind_raw),
        raw: kind_raw.to_string(),
        reviewed_sha: sha.map(str::to_string),
        reviewed_branch: Some("task-5".to_string()),
        recorded_at: Some("2026-07-21T10:00:00Z".to_string()),
        summary: Some("three blocking defects".to_string()),
        comment_url: None,
        review_comment: None,
        findings: Vec::new(),
        inherited_findings: false,
        surviving_findings: Vec::new(),
        recorded_by: None,
        closed_by_merge: None,
        closed_at: None,
        attestation: None,
    }
}

#[test]
fn verdict_words_normalize_to_kinds() {
    for w in ["approved", "APPROVE", "lgtm", "pass"] {
        assert_eq!(VerdictKind::parse(w), VerdictKind::Approved, "{w}");
    }
    for w in [
        "RequestChanges",
        "request_changes",
        "request-changes",
        "changes",
        "partial",
    ] {
        assert_eq!(VerdictKind::parse(w), VerdictKind::RequestChanges, "{w}");
    }
    for w in ["rejected", "reject", "fail"] {
        assert_eq!(VerdictKind::parse(w), VerdictKind::Rejected, "{w}");
    }
    assert_eq!(VerdictKind::parse("mostly fine"), VerdictKind::Unknown);
}

#[test]
fn only_request_changes_and_rejected_block_done() {
    assert!(VerdictKind::RequestChanges.blocks_done());
    assert!(VerdictKind::Rejected.blocks_done());
    assert!(!VerdictKind::Approved.blocks_done());
    assert!(!VerdictKind::Unknown.blocks_done());
}

// The `/aida-review` skill's file shape must keep parsing, plus the new fields.
#[test]
fn parses_verdict_file_with_and_without_the_new_fields() {
    let legacy = r#"{"verdict":"RequestChanges","summary":"three defects"}"#;
    let v = parse_recorded_verdict(legacy).expect("legacy file parses");
    assert_eq!(v.kind, VerdictKind::RequestChanges);
    assert_eq!(v.reviewed_sha, None);

    let stamped = r#"{"verdict":"RequestChanges","summary":"x","reviewed_sha":"e49317ecafe",
                      "reviewed_branch":"task-5","recorded_at":"2026-07-21T10:00:00Z"}"#;
    let v = parse_recorded_verdict(stamped).expect("stamped file parses");
    assert_eq!(v.reviewed_sha.as_deref(), Some("e49317ecafe"));
    assert_eq!(v.reviewed_branch.as_deref(), Some("task-5"));
}

#[test]
fn a_file_without_a_verdict_field_is_not_a_verdict() {
    assert!(parse_recorded_verdict(r#"{"summary":"no verdict here"}"#).is_none());
    assert!(parse_recorded_verdict("not json").is_none());
}

#[test]
fn record_round_trips_and_preserves_unknown_fields() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".aida").join("review-verdicts")).unwrap();
    // A field only the reviewer skill knows about.
    std::fs::write(
        verdict_path(root, "TASK-5"),
        r#"{"verdict":"RequestChanges","comment_url":"https://example/x"}"#,
    )
    .unwrap();

    record_verdict(
        root,
        "task-5",
        Some("request-changes"),
        Some("deadbeefdeadbeefdeadbeef"),
        Some("task-5"),
        Some("three blocking defects"),
        &[
            "BUG-775 gate has no finding details".to_string(),
            "Rework prompt falls back to summary only".to_string(),
        ],
        "test",
    )
    .unwrap();

    let body = current_body(root, "TASK-5");
    assert!(
        body.contains("comment_url"),
        "the reviewer's own fields must survive an update: {body}"
    );
    // Lower-case spec id resolves to the same record.
    let v = read_recorded_verdict(root, "task-5").expect("record reads back");
    assert_eq!(v.kind, VerdictKind::RequestChanges);
    assert_eq!(v.reviewed_sha.as_deref(), Some("deadbeefdeadbeefdeadbeef"));
    assert_eq!(
        v.findings,
        vec![
            "BUG-775 gate has no finding details".to_string(),
            "Rework prompt falls back to summary only".to_string(),
        ]
    );
    assert!(v.recorded_at.is_some(), "a timestamp is always stamped");
}

#[test]
fn read_any_tries_each_id_form() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_verdict(
        root,
        "BUG-775",
        Some("approved"),
        None,
        None,
        None,
        &[],
        "test",
    )
    .unwrap();
    // Agreed-id form misses, spec-id form hits.
    let v = read_recorded_verdict_any(root, &["BUG-9999", "BUG-775"]).expect("found via 2nd id");
    assert_eq!(v.kind, VerdictKind::Approved);
    assert!(read_recorded_verdict_any(root, &["???", ""]).is_none());
}

#[test]
fn record_without_findings_preserves_existing_findings() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".aida").join("review-verdicts")).unwrap();
    std::fs::write(
        verdict_path(root, "TASK-5"),
        r#"{"verdict":"RequestChanges","findings":["keep this finding"]}"#,
    )
    .unwrap();

    record_verdict(
        root,
        "TASK-5",
        Some("request-changes"),
        None,
        None,
        Some("fresh summary"),
        &[],
        "test",
    )
    .unwrap();

    let v = read_recorded_verdict(root, "TASK-5").expect("record reads back");
    assert_eq!(v.findings, vec!["keep this finding".to_string()]);
}

// ---- tip relation ------------------------------------------------------

#[test]
fn tip_relation_classifies_the_four_cases() {
    assert_eq!(
        classify_tip_relation(Some("aaa"), Some("aaa"), Some(true)),
        TipRelation::AtReviewedSha
    );
    assert_eq!(
        classify_tip_relation(Some("aaa"), Some("bbb"), Some(true)),
        TipRelation::AdvancedPast
    );
    assert_eq!(
        classify_tip_relation(Some("aaa"), Some("bbb"), Some(false)),
        TipRelation::Rewritten
    );
    assert_eq!(
        classify_tip_relation(Some("aaa"), Some("bbb"), None),
        TipRelation::Unknown
    );
    // No sha recorded at all → unknowable.
    assert_eq!(
        classify_tip_relation(None, Some("bbb"), Some(true)),
        TipRelation::Unknown
    );
}

// ---- the gate ----------------------------------------------------------

#[test]
fn gate_proceeds_with_no_verdict_or_a_passing_one() {
    assert_eq!(
        queue_done_verdict_gate("TASK-5", None, TipRelation::Unknown),
        VerdictGate::Proceed
    );
    let approved = rc("approved", Some("aaa"));
    assert_eq!(
        queue_done_verdict_gate("TASK-5", Some(&approved), TipRelation::AtReviewedSha),
        VerdictGate::Proceed
    );
}

// An unrecognised verdict word must refuse, not silently proceed as though
// it were an approval — the same fail-open shape as a Skipped preflight
// guard funnelling into Open.
// trace:BUG-1507 | ai:claude (PRIN-5: absent is not good evidence)
#[test]
fn gate_refuses_an_unrecognised_verdict_word() {
    let mystery = rc("mostly fine", Some("e49317ecafe0"));
    match queue_done_verdict_gate("TASK-5", Some(&mystery), TipRelation::AtReviewedSha) {
        VerdictGate::Refuse(lines) => {
            let joined = lines.join("\n");
            assert!(joined.contains("unrecognised verdict"), "{joined}");
            assert!(
                joined.contains("mostly fine"),
                "names the raw word: {joined}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn gate_refuses_an_unverifiable_approval() {
    let approved = rc("approved", None);
    match queue_done_verdict_gate("TASK-5", Some(&approved), TipRelation::Unknown) {
        VerdictGate::Refuse(lines) => {
            let joined = lines.join("\n");
            assert!(joined.contains("UNVERIFIABLE"), "{joined}");
            assert!(joined.contains("reviewed_sha"), "{joined}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// THE bug: the branch tip is still the exact commit the reviewer rejected.
#[test]
fn gate_refuses_when_tip_is_still_the_reviewed_commit() {
    let v = rc("RequestChanges", Some("e49317ecafe0"));
    match queue_done_verdict_gate("TASK-5", Some(&v), TipRelation::AtReviewedSha) {
        VerdictGate::Refuse(lines) => {
            let joined = lines.join("\n");
            assert!(joined.contains("refused"), "{joined}");
            assert!(joined.contains("CHANGES REQUESTED"), "{joined}");
            assert!(joined.contains("e49317ecafe0"), "names the sha: {joined}");
            assert!(joined.contains("--force"), "names the override: {joined}");
            assert!(
                joined.contains("three blocking defects"),
                "carries the reviewer's rationale: {joined}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A rejected verdict blocks exactly like request-changes.
#[test]
fn gate_refuses_on_a_rejected_verdict_too() {
    let v = rc("rejected", Some("e49317ecafe0"));
    assert!(matches!(
        queue_done_verdict_gate("TASK-5", Some(&v), TipRelation::AtReviewedSha),
        VerdictGate::Refuse(_)
    ));
}

/// Once real commits land on top of the reviewed one, the gate opens.
#[test]
fn gate_allows_once_the_tip_advances_past_the_reviewed_commit() {
    let v = rc("RequestChanges", Some("e49317ecafe0"));
    assert_eq!(
        queue_done_verdict_gate("TASK-5", Some(&v), TipRelation::AdvancedPast),
        VerdictGate::Proceed
    );
}

/// Unknowable ⇒ refuse. A gate that cannot answer must not wave work through
/// — the silent skip is the defect this fixes.
#[test]
fn gate_refuses_when_advancement_cannot_be_established() {
    let no_sha = rc("RequestChanges", None);
    match queue_done_verdict_gate("TASK-5", Some(&no_sha), TipRelation::Unknown) {
        VerdictGate::Refuse(lines) => {
            let joined = lines.join("\n");
            assert!(joined.contains("could not establish"), "{joined}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Rebased/amended history: allowed, but never silently.
#[test]
fn gate_warns_but_proceeds_when_the_branch_was_rewritten() {
    let v = rc("RequestChanges", Some("e49317ecafe0"));
    match queue_done_verdict_gate("TASK-5", Some(&v), TipRelation::Rewritten) {
        VerdictGate::Warn(lines) => {
            let joined = lines.join("\n");
            assert!(joined.contains("warning:"), "{joined}");
            assert!(joined.contains("e49317ecafe0"), "{joined}");
        }
        other => panic!("expected a warning, got {other:?}"),
    }
}

// STORY-1391: a finding that survives a round is evidence about the BRIEF, and
// nothing could detect it because record_verdict overwrote the prior round in
// place. These cover retention, the survivor comparison, and the two ways the
// comparison could lie.
// trace:STORY-1391 | ai:claude
#[test]
fn recording_a_second_round_archives_the_first_instead_of_destroying_it() {
    let tmp = tempfile::tempdir().unwrap();
    record_verdict(
        tmp.path(),
        "PR-1",
        Some("RequestChanges"),
        Some("aaa1111"),
        Some("b"),
        Some("round one"),
        &["share the marker constant".to_string()],
        "reviewer",
    )
    .unwrap();
    record_verdict(
        tmp.path(),
        "PR-1",
        Some("RequestChanges"),
        Some("bbb2222"),
        Some("b"),
        Some("round two"),
        &["share the marker constant".to_string()],
        "reviewer",
    )
    .unwrap();

    let body = current_body(tmp.path(), "PR-1");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();

    // current round stays at the top level — existing readers untouched
    assert_eq!(v["reviewed_sha"], "bbb2222");
    // the first round survives rather than being overwritten
    let rounds = v["rounds"].as_array().expect("rounds array");
    assert_eq!(rounds.len(), 1, "exactly the round that was replaced");
    assert_eq!(rounds[0]["reviewed_sha"], "aaa1111");
    assert_eq!(rounds[0]["summary"], "round one");
}

// trace:STORY-1391 | ai:claude
#[test]
fn a_finding_repeated_across_rounds_is_reported_as_surviving() {
    let tmp = tempfile::tempdir().unwrap();
    for (sha, findings) in [
        ("aaa1111", vec!["share the marker constant", "add a test"]),
        ("bbb2222", vec!["share the marker constant"]),
    ] {
        record_verdict(
            tmp.path(),
            "PR-2",
            Some("RequestChanges"),
            Some(sha),
            Some("b"),
            None,
            &findings.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "reviewer",
        )
        .unwrap();
    }
    let body = current_body(tmp.path(), "PR-2");
    let survivors = findings_surviving_round(&body);
    assert_eq!(survivors, vec!["share the marker constant".to_string()]);
}

// A NEW finding must not be reported as surviving — a false survivor sends
// someone to rewrite a brief that was fine.
// trace:STORY-1391 | ai:claude
#[test]
fn a_finding_raised_for_the_first_time_is_not_reported_as_surviving() {
    let tmp = tempfile::tempdir().unwrap();
    for (sha, findings) in [
        ("aaa1111", vec!["share the marker constant"]),
        ("bbb2222", vec!["something else entirely"]),
    ] {
        record_verdict(
            tmp.path(),
            "PR-3",
            Some("RequestChanges"),
            Some(sha),
            Some("b"),
            None,
            &findings.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "reviewer",
        )
        .unwrap();
    }
    let body = current_body(tmp.path(), "PR-3");
    assert!(findings_surviving_round(&body).is_empty());
}

// Re-recording the SAME round — a reviewer correcting its own summary before
// the head moves — must not manufacture a round, or every finding would read
// as surviving on the next real round.
// trace:STORY-1391 | ai:claude
#[test]
fn re_recording_the_same_round_does_not_manufacture_a_survivor() {
    let tmp = tempfile::tempdir().unwrap();
    let f = vec!["share the marker constant".to_string()];
    record_verdict(
        tmp.path(),
        "PR-4",
        Some("RequestChanges"),
        Some("aaa1111"),
        Some("b"),
        Some("first wording"),
        &f,
        "reviewer",
    )
    .unwrap();
    let first = current_body(tmp.path(), "PR-4");
    let recorded_at = serde_json::from_str::<serde_json::Value>(&first).unwrap()["recorded_at"]
        .as_str()
        .unwrap()
        .to_string();

    // same sha, same recorded_at => same round
    let path = verdict_path(tmp.path(), "PR-4");
    let mut obj: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&first).unwrap();
    obj.insert("summary".into(), "reworded".into());
    obj.insert("recorded_at".into(), recorded_at.clone().into());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_string_pretty(&obj).unwrap()).unwrap();

    record_verdict(
        tmp.path(),
        "PR-4",
        Some("RequestChanges"),
        Some("aaa1111"),
        Some("b"),
        Some("reworded again"),
        &f,
        "reviewer",
    )
    .unwrap();

    let body = current_at(&path);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rounds = v["rounds"].as_array().map(|a| a.len()).unwrap_or(0);
    // Exact, not `<= 1`: the permissive form admits 1, which is precisely the
    // value the defect produces, so the assertion whose message names the
    // invariant would not have enforced it.
    assert_eq!(
        rounds, 0,
        "re-recording one round must not append a second: got {rounds}"
    );
    assert!(
        findings_surviving_round(&body).is_empty(),
        "one round cannot produce a survivor"
    );
}

// A finding raised in round 1, FIXED in round 2, and reappearing in round 3 is
// a REGRESSION, not a surviving finding — and the two want opposite responses.
// A survivor means "the brief may be unimplementable, supply a mechanism"; a
// regression means "this was done and came undone". Comparing against the
// previous round distinguishes them; comparing against all rounds cannot.
// trace:STORY-1391 | ai:claude
#[test]
fn a_finding_fixed_then_regressed_is_not_reported_as_surviving() {
    let tmp = tempfile::tempdir().unwrap();
    for (sha, findings) in [
        ("aaa1111", vec!["share the marker constant"]),
        ("bbb2222", vec!["unrelated second-round point"]),
        ("ccc3333", vec!["share the marker constant"]),
    ] {
        record_verdict(
            tmp.path(),
            "PR-5",
            Some("RequestChanges"),
            Some(sha),
            Some("b"),
            None,
            &findings.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "reviewer",
        )
        .unwrap();
    }
    let body = current_body(tmp.path(), "PR-5");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["rounds"].as_array().map(|a| a.len()),
        Some(2),
        "two prior rounds retained"
    );
    assert!(
        findings_surviving_round(&body).is_empty(),
        "round 3 repeats round 1, not round 2 — that is a regression, not a survivor"
    );
}

// STORY-1391: 42 of the 501 verdict files on disk record the reviewed commit as
// `head` rather than `reviewed_sha`. Round identity must read both, or it covers
// 8% of the corpus and every legacy round is treated as unidentifiable.
//
// The fixture goes STRAIGHT from the legacy file to a new head. An earlier
// version re-recorded the same head first, which wrote `reviewed_sha` and meant
// the fallback was never exercised — the test passed with the fallback removed.
// trace:STORY-1391 | ai:claude
#[test]
fn the_older_head_key_identifies_a_round_too() {
    let tmp = tempfile::tempdir().unwrap();
    let path = verdict_path(tmp.path(), "PR-8");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // legacy shape: `head`, no `reviewed_sha`
    std::fs::write(
        &path,
        r#"{"verdict":"RequestChanges","head":"aaa1111","findings":["share the marker constant"]}"#,
    )
    .unwrap();

    // a genuinely NEW head, recorded directly against the legacy file
    record_verdict(
        tmp.path(),
        "PR-8",
        Some("RequestChanges"),
        Some("bbb2222"),
        Some("b"),
        None,
        &["share the marker constant".to_string()],
        "reviewer",
    )
    .unwrap();

    let body = current_at(&path);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["rounds"].as_array().map(|a| a.len()),
        Some(1),
        "the head-keyed legacy round is identifiable and must be retained"
    );
    assert_eq!(
        findings_surviving_round(&body),
        vec!["share the marker constant".to_string()],
        "so the repeated finding is reported as surviving"
    );
}

// 419 of 501 files carry NEITHER key, and BUG-1466's handshake writer still
// produces them. An unidentifiable round must not be archived: doing so makes a
// re-record its own predecessor and every finding reads as surviving. A missed
// survivor costs one wasted round; a false one corrupts the signal.
// trace:STORY-1391 trace:BUG-1466 | ai:claude
#[test]
fn an_unidentifiable_round_is_not_archived_and_produces_no_false_survivor() {
    let tmp = tempfile::tempdir().unwrap();
    let path = verdict_path(tmp.path(), "PR-9");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"verdict":"RequestChanges","findings":["share the marker constant"]}"#,
    )
    .unwrap();

    record_verdict(
        tmp.path(),
        "PR-9",
        Some("RequestChanges"),
        None,
        Some("b"),
        None,
        &["share the marker constant".to_string()],
        "reviewer",
    )
    .unwrap();

    let body = std::fs::read_to_string(&path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        v.get("rounds").is_none(),
        "an unidentifiable round must not be archived"
    );
    assert!(
        findings_surviving_round(&body).is_empty(),
        "and must not manufacture a survivor"
    );
}

// THE MOTIVATING INCIDENT (PR #2040): the drain recorded a verdict at one head
// and a second reviewer recorded its own at the SAME head minutes later,
// destroying four findings. Same-head is the shape of a collision by
// construction, so a retention rule keyed on "is the head different?" cannot
// see it. `recorded_by` can.
// trace:STORY-1391 | ai:claude
#[test]
fn a_second_reviewer_at_the_same_head_does_not_destroy_the_first_verdict() {
    let tmp = tempfile::tempdir().unwrap();
    record_verdict(
        tmp.path(),
        "PR-9",
        Some("RequestChanges"),
        Some("a3049c50bf"),
        Some("b"),
        Some("drain verdict"),
        &[
            "unique to the drain".to_string(),
            "shared point".to_string(),
        ],
        "drain",
    )
    .unwrap();
    record_verdict(
        tmp.path(),
        "PR-9",
        Some("RequestChanges"),
        Some("a3049c50bf"),
        Some("b"),
        Some("human verdict"),
        &["shared point".to_string()],
        "claude-reviewer-1",
    )
    .unwrap();

    let body = current_body(tmp.path(), "PR-9");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rounds = v["rounds"].as_array().cloned().unwrap_or_default();
    assert_eq!(rounds.len(), 1, "the overwritten verdict must be retained");
    assert_eq!(rounds[0]["recorded_by"], "drain");
    let kept: Vec<&str> = rounds[0]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert!(
        kept.contains(&"unique to the drain"),
        "the finding unique to the overwritten verdict is the one that was lost: {kept:?}"
    );

    // A collision is NOT a round. `shared point` appears in both verdicts, but
    // no rework happened between them, so reporting it as a survivor would send
    // someone to rewrite a brief that was fine.
    assert!(
        findings_surviving_round(&body).is_empty(),
        "two reviewers at one head must not manufacture survivors"
    );
}

// ── BUG-1516 criteria 2 + 3: normalize + backfill abbreviated shas ─────────

fn git(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
    crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .expect("git runs")
}

fn git_ok(repo: &std::path::Path, args: &[&str]) {
    let out = git(repo, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// THE bug (BUG-1516 criterion 2): a caller-supplied abbreviated sha used to
/// pass straight through to disk unchanged. `record_verdict` must now resolve
/// it to the full 40-character sha at the write boundary, when this repo can.
// trace:BUG-1516 | ai:claude
#[test]
fn record_verdict_expands_a_resolvable_abbreviated_sha_to_full_length() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    git_ok(repo, &["init", "--initial-branch=main", "--quiet"]);
    git_ok(repo, &["commit", "--allow-empty", "-m", "root", "--quiet"]);
    let full = String::from_utf8_lossy(&git(repo, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let short = &full[..10];
    assert_ne!(
        short.len(),
        40,
        "the test input must actually be abbreviated"
    );

    record_verdict(
        repo,
        "TASK-20",
        Some("approved"),
        Some(short),
        Some("main"),
        None,
        &[],
        "test",
    )
    .unwrap();

    let v = read_recorded_verdict(repo, "TASK-20").unwrap();
    assert_eq!(
        v.reviewed_sha.as_deref(),
        Some(full.as_str()),
        "a resolvable abbreviated sha must be expanded to the full 40 characters at write time"
    );
}

/// A sha this repo cannot resolve (never seen the commit) must be kept
/// verbatim rather than dropped or replaced with something invented —
/// "the write must keep the original string," per the spec's own caveat.
// trace:BUG-1516 | ai:claude
#[test]
fn record_verdict_keeps_an_unresolvable_sha_verbatim() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    git_ok(repo, &["init", "--initial-branch=main", "--quiet"]);
    git_ok(repo, &["commit", "--allow-empty", "-m", "root", "--quiet"]);

    record_verdict(
        repo,
        "TASK-21",
        Some("approved"),
        Some("deadbee0"),
        Some("main"),
        None,
        &[],
        "test",
    )
    .unwrap();

    let v = read_recorded_verdict(repo, "TASK-21").unwrap();
    assert_eq!(
        v.reviewed_sha.as_deref(),
        Some("deadbee0"),
        "an unresolvable sha must be preserved, not dropped or invented"
    );
}

/// BUG-1516 criterion 3: the one-time repair sweep expands every resolvable
/// abbreviated `reviewed_sha` on disk and marks the rest unresolvable —
/// distinctly, never silently, and never by inventing a value.
// trace:BUG-1516 | ai:claude
#[test]
fn backfill_resolves_reachable_shas_and_marks_the_rest_unresolvable() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    git_ok(repo, &["init", "--initial-branch=main", "--quiet"]);
    git_ok(repo, &["commit", "--allow-empty", "-m", "root", "--quiet"]);
    let full = String::from_utf8_lossy(&git(repo, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let short = full[..9].to_string();

    let vd = repo.join(".aida").join("review-verdicts");
    std::fs::create_dir_all(&vd).unwrap();
    std::fs::write(
        vd.join("PR-1.json"),
        format!(r#"{{"verdict":"approved","reviewed_sha":"{short}"}}"#),
    )
    .unwrap();
    std::fs::write(
        vd.join("PR-2.json"),
        r#"{"verdict":"approved","reviewed_sha":"0000000dead"}"#,
    )
    .unwrap();
    std::fs::write(
        vd.join("PR-3.json"),
        format!(r#"{{"verdict":"approved","reviewed_sha":"{full}"}}"#),
    )
    .unwrap();
    std::fs::write(
        vd.join("PR-4.json"),
        r#"{"verdict":"request-changes","summary":"no sha here"}"#,
    )
    .unwrap();

    let report = backfill_abbreviated_shas(repo, false).unwrap();
    assert_eq!(report.resolved, vec!["PR-1.json".to_string()]);
    assert_eq!(report.unresolvable, vec!["PR-2.json".to_string()]);
    assert_eq!(report.already_full, 1);
    assert_eq!(report.skipped_no_sha, 1);

    let resolved = read_recorded_verdict(repo, "PR-1").unwrap();
    assert_eq!(resolved.reviewed_sha.as_deref(), Some(full.as_str()));

    let unresolvable_body = std::fs::read_to_string(vd.join("PR-2.json")).unwrap();
    let unresolvable: serde_json::Value = serde_json::from_str(&unresolvable_body).unwrap();
    assert_eq!(unresolvable["reviewed_sha"], "0000000dead");
    assert_eq!(unresolvable["reviewed_sha_unresolvable"], true);
}

/// `--dry-run` must compute the same report without writing anything — the
/// operator can preview a sweep over the real corpus before committing to it.
// trace:BUG-1516 | ai:claude
#[test]
fn backfill_dry_run_reports_without_writing() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    git_ok(repo, &["init", "--initial-branch=main", "--quiet"]);
    git_ok(repo, &["commit", "--allow-empty", "-m", "root", "--quiet"]);
    let full = String::from_utf8_lossy(&git(repo, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let short = full[..9].to_string();

    let vd = repo.join(".aida").join("review-verdicts");
    std::fs::create_dir_all(&vd).unwrap();
    let original = format!(r#"{{"verdict":"approved","reviewed_sha":"{short}"}}"#);
    std::fs::write(vd.join("PR-1.json"), &original).unwrap();

    let report = backfill_abbreviated_shas(repo, true).unwrap();
    assert_eq!(report.resolved, vec!["PR-1.json".to_string()]);

    let untouched = std::fs::read_to_string(vd.join("PR-1.json")).unwrap();
    assert_eq!(
        untouched, original,
        "dry-run must report what it would do without changing the file"
    );
}

// BUG-1581: two independent reviewers can reach opposite conclusions at the
// same commit.  The retained evidence must make that disagreement explicit;
// whichever review happened to be written last must not decide the answer.
// trace:BUG-1581 | ai:codex
#[test]
fn same_sha_opposite_reviewers_conflict_in_either_artifact_order() {
    let approved = serde_json::json!({
        "verdict": "approved",
        "reviewed_sha": "ac772eaca9d389fa762a232156df996023bfdf7a",
        "recorded_by": "reviewer-a"
    });
    let blocked = serde_json::json!({
        "verdict": "request-changes",
        "reviewed_sha": "ac772eaca9",
        "recorded_by": "reviewer-b"
    });

    // Separate artifacts have no shared append evidence: enumeration and
    // timestamp order cannot resolve independent opposition.
    for bodies in [
        [approved.to_string(), blocked.to_string()],
        [blocked.to_string(), approved.to_string()],
    ] {
        let conflict = reconcile_artifacts_for_sha(bodies.iter().map(String::as_str), "ac772eaca9")
            .expect_err("opposite independent artifacts must conflict");
        assert!(conflict.contains("reviewer-a"), "{conflict}");
        assert!(conflict.contains("reviewer-b"), "{conflict}");
    }
}

// trace:BUG-1581 | ai:codex
#[test]
fn stale_opposite_and_non_opposing_current_rounds_are_controls() {
    let stale = serde_json::json!({
        "verdict": "request-changes",
        "reviewed_sha": "1111111111111111111111111111111111111111",
        "recorded_by": "reviewer-b"
    });
    let same_verdict = serde_json::json!({
        "verdict": "approved",
        "reviewed_sha": "222222222",
        "recorded_by": "reviewer-b"
    });
    let current = serde_json::json!({
        "verdict": "approved",
        "reviewed_sha": "2222222222222222222222222222222222222222",
        "recorded_by": "reviewer-a",
        "rounds": [stale, same_verdict]
    });
    assert_eq!(verdict_conflict_for_current_sha(&current.to_string()), None);
}

// trace:BUG-1581 | ai:codex
#[test]
fn explicit_path_writer_preserves_displaced_reviewer_evidence() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".aida/review-verdicts/PR-2066.json");
    record_verdict_at_path(
        tmp.path(),
        &path,
        Some("approved"),
        Some("ac772eaca9"),
        Some("topic"),
        Some("first"),
        &[],
        "reviewer-a",
    )
    .unwrap();
    record_verdict_at_path(
        tmp.path(),
        &path,
        Some("request-changes"),
        Some("ac772eaca9"),
        Some("topic"),
        Some("second"),
        &["real omission".into()],
        "reviewer-b",
    )
    .unwrap();

    let body = current_at(&path);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["rounds"][0]["recorded_by"], "reviewer-a");
    assert_eq!(value["rounds"][0]["verdict"], "approved");
    // The appended refusal supersedes the displaced approval, retaining its audit.
    assert_eq!(verdict_conflict_for_current_sha(&body), None);
    assert_eq!(
        reconcile_artifacts_for_sha([body.as_str()], "ac772eaca9").unwrap(),
        Some(VerdictKind::RequestChanges)
    );
}

// trace:BUG-1508 | ai:claude
#[test]
fn no_verdict_needs_review() {
    assert_eq!(
        review_actionability(
            std::path::Path::new("/nonexistent-bug2398"),
            "TASK-1",
            None,
            TipRelation::Unknown
        ),
        ReviewActionability::NeedsReview
    );
}

// trace:BUG-1508 | ai:claude
#[test]
fn blocking_verdict_at_current_head_is_awaiting_rework() {
    let v = rc("request-changes", Some("aaaa"));
    assert_eq!(
        review_actionability(
            std::path::Path::new("/nonexistent-bug2398"),
            "TASK-1",
            Some(&v),
            TipRelation::AtReviewedSha
        ),
        ReviewActionability::AwaitingRework
    );
}

// trace:BUG-1508 | ai:claude
#[test]
fn unattested_approving_verdict_at_current_head_needs_review() {
    let v = rc("approved", Some("aaaa"));
    assert_eq!(
        review_actionability(
            std::path::Path::new("/nonexistent-bug2398"),
            "TASK-1",
            Some(&v),
            TipRelation::AtReviewedSha
        ),
        ReviewActionability::NeedsReview
    );
}

// trace:BUG-1508 | ai:claude
#[test]
fn head_advanced_past_a_blocking_verdict_needs_review_again() {
    // Criterion 3: once the head moves past what was reviewed, the entry is
    // actionable again -- even though the last word was "changes requested".
    let v = rc("request-changes", Some("aaaa"));
    assert_eq!(
        review_actionability(
            std::path::Path::new("/nonexistent-bug2398"),
            "TASK-1",
            Some(&v),
            TipRelation::AdvancedPast
        ),
        ReviewActionability::NeedsReview
    );
}

// trace:BUG-1508 | ai:claude
#[test]
fn rewritten_branch_needs_review_even_with_a_prior_approval() {
    let v = rc("approved", Some("aaaa"));
    assert_eq!(
        review_actionability(
            std::path::Path::new("/nonexistent-bug2398"),
            "TASK-1",
            Some(&v),
            TipRelation::Rewritten
        ),
        ReviewActionability::NeedsReview
    );
}

// trace:BUG-1508 | ai:claude
#[test]
fn permanently_indeterminate_verdict_is_treated_as_absent() {
    // Criterion 8: a verdict with no reviewed_sha can never be placed against
    // a head. classify_tip_relation already reports this as Unknown, and
    // Unknown must NOT be read as "covers the current head" -- the reassuring
    // reading is exactly the PRIN-5 violation this spec exists to prevent.
    let v = rc("request-changes", None);
    let relation = classify_tip_relation(v.reviewed_sha.as_deref(), Some("bbbb"), None);
    assert_eq!(relation, TipRelation::Unknown);
    assert_eq!(
        review_actionability(
            std::path::Path::new("/nonexistent-bug2398"),
            "TASK-1",
            Some(&v),
            relation
        ),
        ReviewActionability::NeedsReview
    );
}

// ────────────────────────────────────────────────────────────────────
// BUG-1529: closing a refusal's verdict record when its reworked PR merges.
// ────────────────────────────────────────────────────────────────────

#[test]
fn close_verdict_on_merge_stamps_a_blocking_verdict() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_verdict(
        root,
        "STORY-1",
        Some("request-changes"),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        None,
        Some("three blocking defects"),
        &[],
        "reviewer-a",
    )
    .unwrap();

    let closed = close_verdict_on_merge(root, "STORY-1", "cccccccccccc").unwrap();
    assert!(closed, "a blocking verdict must be closeable");

    let v = read_recorded_verdict(root, "STORY-1").expect("verdict still parses");
    assert!(v.is_closed());
    assert_eq!(v.closed_by_merge.as_deref(), Some("cccccccccccc"));
    assert!(v.closed_at.is_some());
    // The refusal itself is untouched -- criterion 2: closing is not a fresh
    // approving review.
    assert_eq!(v.kind, VerdictKind::RequestChanges);
    assert_eq!(v.summary.as_deref(), Some("three blocking defects"));
}

#[test]
fn close_verdict_on_merge_is_a_no_op_for_a_non_blocking_verdict() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_verdict(
        root,
        "STORY-2",
        Some("approved"),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        None,
        None,
        &[],
        "reviewer-a",
    )
    .unwrap();

    assert!(!close_verdict_on_merge(root, "STORY-2", "cccccccccccc").unwrap());
    let v = read_recorded_verdict(root, "STORY-2").unwrap();
    assert!(!v.is_closed());
}

#[test]
fn close_verdict_on_merge_never_overwrites_the_first_closer() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_verdict(
        root,
        "STORY-3",
        Some("request-changes"),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        None,
        None,
        &[],
        "reviewer-a",
    )
    .unwrap();

    assert!(close_verdict_on_merge(root, "STORY-3", "first-sha").unwrap());
    // A second call (e.g. a re-run of the auto-bump scan) must not clobber
    // the original closing reference.
    assert!(!close_verdict_on_merge(root, "STORY-3", "second-sha").unwrap());
    let v = read_recorded_verdict(root, "STORY-3").unwrap();
    assert_eq!(v.closed_by_merge.as_deref(), Some("first-sha"));
}

#[test]
fn close_verdict_on_merge_is_a_no_op_with_no_file_or_empty_ref() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    assert!(!close_verdict_on_merge(root, "STORY-4", "some-sha").unwrap());

    record_verdict(
        root,
        "STORY-5",
        Some("rejected"),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        None,
        None,
        &[],
        "reviewer-a",
    )
    .unwrap();
    assert!(!close_verdict_on_merge(root, "STORY-5", "   ").unwrap());
}

#[test]
fn outstanding_refusal_query_excludes_closed_and_completed_specs() {
    // A live refusal, spec still open: outstanding.
    let live = rc("request-changes", Some("aaaa"));
    assert!(is_outstanding_refusal(&live, false));

    // Same refusal, but the spec is Completed -- criterion 4's fallback for
    // the pre-existing corpus this fix cannot retroactively rewrite.
    assert!(!is_outstanding_refusal(&live, true));

    // A refusal closed by a merge is not outstanding even while the spec
    // status is unknown/open in the caller's view.
    let mut closed = rc("request-changes", Some("aaaa"));
    closed.closed_by_merge = Some("deadbeef".to_string());
    assert!(!is_outstanding_refusal(&closed, false));

    // An approval was never a refusal.
    let approved = rc("approved", Some("aaaa"));
    assert!(!is_outstanding_refusal(&approved, false));
}

// trace:BUG-1529 | ai:claude
#[test]
fn a_closed_verdict_reads_resolved_regardless_of_tip_relation() {
    // The head has necessarily moved past the reviewed sha by the time a
    // merge closes the verdict, so AdvancedPast/Rewritten/Unknown must not
    // reroute a closed record back to NeedsReview / AwaitingRework.
    let mut v = rc("request-changes", Some("aaaa"));
    v.closed_by_merge = Some("deadbeef".to_string());
    for relation in [
        TipRelation::AtReviewedSha,
        TipRelation::AdvancedPast,
        TipRelation::Rewritten,
        TipRelation::Unknown,
    ] {
        assert_eq!(
            review_actionability(
                std::path::Path::new("/nonexistent-bug2398"),
                "TASK-1",
                Some(&v),
                relation
            ),
            ReviewActionability::Resolved,
            "closed verdict should read Resolved at relation {relation:?}"
        );
    }
}

// BUG-1529 review fix: a new round must not inherit the previous round's
// close, and a closed refusal must not suppress a later PR.
// trace:BUG-1529 | ai:claude
#[test]
fn a_fresh_refusal_after_a_close_is_not_closed() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let rc = |sha: &str| {
        record_verdict(
            root,
            "STORY-9",
            Some("request-changes"),
            Some(sha),
            None,
            Some("blocking"),
            &[],
            "reviewer-a",
        )
        .unwrap();
    };
    rc("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert!(close_verdict_on_merge(root, "STORY-9", "cccccccccccc").unwrap());
    assert!(read_recorded_verdict(root, "STORY-9").unwrap().is_closed());
    rc("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let v = read_recorded_verdict(root, "STORY-9").unwrap();
    assert!(!v.is_closed(), "a new round must not inherit the old close");
    assert_eq!(v.kind, VerdictKind::RequestChanges);
}

// trace:BUG-1529 | ai:claude
#[test]
fn a_closed_refusal_does_not_suppress_a_later_pr() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    // Sha-less refusal: were it live, it would be Unverifiable and suppress.
    record_verdict(
        root,
        "STORY-8",
        Some("request-changes"),
        None,
        None,
        Some("blocking"),
        &[],
        "reviewer-a",
    )
    .unwrap();
    let live = read_recorded_verdict(root, "STORY-8").unwrap();
    assert!(
        crate::awaiting_you::classify_pr_review(std::slice::from_ref(&live), Some("dddddddd"))
            .suppressed,
        "control: a live sha-less refusal suppresses"
    );
    assert!(close_verdict_on_merge(root, "STORY-8", "cccccccccccc").unwrap());
    let closed = read_recorded_verdict(root, "STORY-8").unwrap();
    assert!(
        !crate::awaiting_you::classify_pr_review(std::slice::from_ref(&closed), Some("dddddddd"))
            .suppressed,
        "a closed refusal must not suppress a later PR"
    );
}

// BUG-1571: the handshake write must fail LOUDLY, not silently, when the
// artefact cannot actually land. Simulated by pointing the target path at a
// read-only directory: `create_dir_all` on an existing dir is a no-op, so
// the write itself is what trips, exactly like a permissions/quota/disk
// failure in the field would.
// trace:BUG-1571 | ai:claude
#[cfg(unix)]
#[test]
fn pr_keyed_write_reports_failure_honestly_when_the_directory_is_read_only() {
    use std::os::unix::fs::PermissionsExt;
    // Root bypasses directory permissions (CAP_DAC_OVERRIDE), so a read-only
    // directory cannot force the failure this test needs. trace:BUG-1571
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: running as root, directory permissions are not enforced");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".aida/review-verdicts/PR-9001.json");
    // M1 slice 2: the record lands on the gate ledger, so that is the
    // directory that refuses the write.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let locked_dir = tmp.path().join(".aida/gate-ledger");
    std::fs::create_dir_all(&locked_dir).unwrap();

    let mut perms = std::fs::metadata(&locked_dir).unwrap().permissions();
    perms.set_mode(0o555); // read + execute, no write
    std::fs::set_permissions(&locked_dir, perms.clone()).unwrap();

    let result = record_verdict_at_path(
        tmp.path(),
        &path,
        Some("approved"),
        Some("ac772eaca9"),
        Some("topic"),
        Some("looks good"),
        &[],
        "reviewer-a",
    );

    // Restore write access so TempDir can clean itself up on drop.
    crate::test_exec::mark_executable(&locked_dir);

    let err = result
        .expect_err("a write that cannot land must be reported as an error, never as a success");
    let message = err.to_string();
    assert!(
        message.contains("PR-9001.json"),
        "the failure must name the artefact that did not land: {message}"
    );
    assert!(
        !path.exists() && current_verdict_at(&path).is_none(),
        "the artefact must genuinely be absent when the write is reported as failed"
    );
}

// BUG-1571: a caller layering extra fields onto build_verdict_object (the
// orchestrator's phase-3 handshake overlay) and committing with
// write_verdict_object gets the same honest-failure guarantee as the
// single-shot record_verdict_at_path path.
// trace:BUG-1571 | ai:claude
#[cfg(unix)]
#[test]
fn layered_handshake_write_reports_failure_honestly_when_the_directory_is_read_only() {
    use std::os::unix::fs::PermissionsExt;
    // Root bypasses directory permissions (CAP_DAC_OVERRIDE), so a read-only
    // directory cannot force the failure this test needs. trace:BUG-1571
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: running as root, directory permissions are not enforced");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".aida/review-verdicts/PR-9002.json");
    // M1 slice 2: the gate ledger is the directory that refuses the write.
    let locked_dir = tmp.path().join(".aida/gate-ledger");
    std::fs::create_dir_all(&locked_dir).unwrap();

    let obj = build_verdict_object(
        tmp.path(),
        &path,
        Some("approved"),
        Some("ac772eaca9"),
        Some("topic"),
        Some("looks good"),
        &[],
        "reviewer-a",
    )
    .unwrap();

    let mut perms = std::fs::metadata(&locked_dir).unwrap().permissions();
    perms.set_mode(0o555);
    std::fs::set_permissions(&locked_dir, perms.clone()).unwrap();

    let result = write_verdict_object(&path, &obj);

    crate::test_exec::mark_executable(&locked_dir);

    let err = result.expect_err("a failed layered write must surface as an error");
    assert!(
        err.to_string().contains("PR-9002.json"),
        "the failure must name the artefact that did not land: {err}"
    );
    assert!(
        !path.exists() && current_verdict_at(&path).is_none(),
        "the artefact must genuinely be absent"
    );
}

// ── BUG-1539: every round archived by reviewed sha ─────────────────────────
// trace:BUG-1539 | ai:claude
const SHA_R1: &str = "3acf3671fd7a1111111111111111111111111111";
const SHA_R2: &str = "cd21a1dc0a9e2222222222222222222222222222";

fn record_pr(root: &Path, pr: &str, verdict: &str, sha: &str, by: &str, findings: &[String]) {
    let path = verdict_path(root, pr);
    // trace:STORY-2698 | ai:codex — explicitly clear resolved findings.
    let clear = vec![String::new()];
    let findings = if verdict == "approved" && findings.is_empty() {
        &clear
    } else {
        findings
    };
    record_verdict_at_path(
        root,
        &path,
        Some(verdict),
        Some(sha),
        Some("topic"),
        Some("summary"),
        findings,
        by,
    )
    .unwrap();
}

// trace:BUG-1539 | ai:claude
#[test]
fn two_rounds_on_different_shas_keep_both() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_pr(
        root,
        "PR-2049",
        "request-changes",
        SHA_R1,
        "reviewer-a",
        &["round-1 finding".into()],
    );
    record_pr(root, "PR-2049", "approved", SHA_R2, "drain reviewer", &[]);

    assert_eq!(
        rounds_by_sha(root, "PR-2049"),
        vec![SHA_R1.to_string(), SHA_R2.to_string()]
    );
    let r1 = read_verdict_for_sha(root, "PR-2049", SHA_R1).expect("round 1 survives");
    assert_eq!(r1.kind, VerdictKind::RequestChanges);
    assert_eq!(r1.findings, vec!["round-1 finding".to_string()]);
    assert_eq!(r1.recorded_by.as_deref(), Some("reviewer-a"));
    let r2 = read_verdict_for_sha(root, "PR-2049", &SHA_R2[..12]).expect("round 2 by prefix");
    assert_eq!(r2.kind, VerdictKind::Approved);
    // A sha nobody reviewed has no verdict.
    assert!(read_verdict_for_sha(root, "PR-2049", "deadbeefdeadbeef").is_none());
}

// trace:BUG-1539 | ai:claude
#[test]
fn same_sha_recorded_twice_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let f = vec!["one finding".to_string()];
    record_pr(root, "PR-7", "request-changes", SHA_R1, "reviewer-a", &f);
    record_pr(root, "PR-7", "request-changes", SHA_R1, "reviewer-a", &f);

    assert_eq!(rounds_by_sha(root, "PR-7"), vec![SHA_R1.to_string()]);
    // Newest first. A re-record stays its own ledger event (the phase-3
    // handshake counts only records written during the review session); the
    // per-sha view is still one commit, and the newest round there carries no
    // manufactured `rounds`.
    let at_sha = || crate::gate::ledger::project::verdict_events_at(root, "PR-7", SHA_R1);
    let v = serde_json::Value::Object(at_sha()[0].verdict_record().unwrap().clone());
    assert!(
        v.get("rounds").is_none(),
        "an identical re-record must not manufacture a round: {v}"
    );

    // A DIFFERENT reviewer at the same sha is not a duplicate: one commit,
    // two recordings, the first kept in the archive's own rounds.
    record_pr(root, "PR-7", "approved", SHA_R1, "reviewer-b", &[]);
    assert_eq!(rounds_by_sha(root, "PR-7"), vec![SHA_R1.to_string()]);
    let v = serde_json::Value::Object(at_sha()[0].verdict_record().unwrap().clone());
    assert_eq!(v["recorded_by"], "reviewer-b");
    assert_eq!(v["rounds"].as_array().unwrap().len(), 1);
    assert_eq!(v["rounds"][0]["recorded_by"], "reviewer-a");
}

// trace:BUG-1539 | ai:claude
#[test]
fn current_file_readers_are_unchanged_by_the_archive() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_pr(
        root,
        "PR-11",
        "request-changes",
        SHA_R1,
        "reviewer-a",
        &["f".into()],
    );
    record_pr(root, "PR-11", "approved", SHA_R2, "reviewer-b", &[]);

    // The PR-keyed current file still holds the latest round at the top
    // level, with the prior round in `rounds`, exactly as before.
    let current = read_recorded_verdict(root, "PR-11").expect("current file");
    assert_eq!(current.kind, VerdictKind::Approved);
    assert_eq!(current.reviewed_sha.as_deref(), Some(SHA_R2));
    let body = current_body(root, "PR-11");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["rounds"][0]["reviewed_sha"], SHA_R1);

    // M1 slice 2: nothing lands in the legacy directory for `*.json`
    // walkers of it to see; both rounds are on the gate ledger.
    assert!(!root.join(".aida/review-verdicts").exists());
    assert_eq!(
        rounds_by_sha(root, "PR-11"),
        vec![SHA_R1.to_string(), SHA_R2.to_string()]
    );

    // The TASK-1448 merge-gate candidate set is unchanged: one PR-keyed record.
    let cands = crate::gate::ship::merge_gate_verdict_candidates(&[root], 11, &[], None);
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].kind, VerdictKind::Approved);
}

// trace:BUG-1539 | ai:claude
#[test]
fn same_tree_under_a_second_pr_number_finds_the_review() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_pr(root, "PR-2043", "request-changes", SHA_R1, "drain", &[]);
    // PR-2042 carries the identical tree but has no file of its own.
    assert!(read_verdict_for_sha(root, "PR-2042", SHA_R1).is_none());
    let found = verdicts_for_sha(root, SHA_R1);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, VerdictKind::RequestChanges);
}

// trace:BUG-1539 | ai:claude
#[test]
fn a_round_with_no_reviewed_sha_is_not_archived() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let path = verdict_path(root, "PR-5");
    record_verdict_at_path(root, &path, Some("approved"), None, None, None, &[], "x").unwrap();
    assert!(!verdict_archive_dir(&path).unwrap().exists());
}

// ── TASK-1460: per-sha archive wired through close, adopt, migrate, gate ──
// trace:TASK-1460 | ai:claude
#[test]
fn close_on_merge_also_closes_the_archived_round() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_pr(
        root,
        "TASK-77",
        "request-changes",
        SHA_R1,
        "reviewer-a",
        &["f".into()],
    );
    assert!(!read_verdict_for_sha(root, "TASK-77", SHA_R1)
        .unwrap()
        .is_closed());
    assert!(close_verdict_on_merge(root, "TASK-77", "abc1234").unwrap());
    let archived = read_verdict_for_sha(root, "TASK-77", SHA_R1).unwrap();
    assert!(archived.is_closed(), "the archived round must read closed");
    assert!(verdicts_for_sha(root, SHA_R1).iter().all(|v| v.is_closed()));
    // Verdict word and findings are untouched by the close.
    assert_eq!(archived.kind, VerdictKind::RequestChanges);
    assert_eq!(archived.findings, vec!["f".to_string()]);
}

// trace:TASK-1460 | ai:claude
#[test]
fn close_on_merge_archives_a_pre_archive_refusal_closed() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let dir = root.join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    // Written before the archive existed; the migration marker is present so
    // nothing else archives it first.
    std::fs::write(dir.join(".archive-migrated"), "0\n").unwrap();
    std::fs::write(
        dir.join("BUG-9.json"),
        format!(r#"{{"verdict":"rejected","reviewed_sha":"{SHA_R1}"}}"#),
    )
    .unwrap();
    assert!(close_verdict_on_merge(root, "BUG-9", "PR-3").unwrap());
    assert!(read_verdict_for_sha(root, "BUG-9", SHA_R1)
        .unwrap()
        .is_closed());
    // M1 slice 2: the closed round is recorded on the gate ledger.
    let closed = crate::gate::ledger::project::verdict_records(root, "BUG-9");
    assert!(
        closed
            .last()
            .and_then(|r| r.get("closed_by_merge"))
            .is_some(),
        "{closed:?}"
    );
}

// trace:TASK-1460 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[test]
fn a_direct_skill_write_is_adopted_into_the_archive_and_the_gate_ledger() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let path = verdict_path(root, "PR-40");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = format!(
        r#"{{"verdict":"Approved","summary":"ok","mode":"orchestrator-phase-3","reviewed_sha":"{SHA_R2}"}}"#
    );
    std::fs::write(&path, &body).unwrap();
    adopt_direct_write(&path).unwrap();
    adopt_direct_write(&path).unwrap(); // idempotent
    assert_eq!(rounds_by_sha(root, "PR-40"), vec![SHA_R2.to_string()]);
    let on_ledger = crate::gate::ledger::project::verdict_events_at(root, "PR-40", SHA_R2);
    assert_eq!(
        on_ledger.len(),
        1,
        "one verdict event, however often adopted"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        body,
        "the current file is left as the skill wrote it"
    );
    assert_eq!(
        verdict_file_for_sha(root, "PR-40", SHA_R2).as_deref(),
        Some(path.as_path()),
        "the current file answers first when it is at the sha"
    );

    // No reviewed commit → unidentifiable → not archived, not adopted.
    let bare = verdict_path(root, "PR-41");
    std::fs::write(&bare, r#"{"verdict":"Approved"}"#).unwrap();
    adopt_direct_write(&bare).unwrap();
    assert!(!verdict_archive_dir(&bare).unwrap().exists());
    assert!(crate::gate::ledger::project::newest_verdict(root, "PR-41").is_none());
}

// trace:TASK-1460 | ai:claude
#[test]
fn merge_gate_candidates_include_the_archived_verdict_at_head() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    record_pr(root, "PR-20", "approved", SHA_R1, "reviewer-a", &[]);
    // A later round at a different commit replaces the current file.
    record_pr(root, "PR-20", "request-changes", SHA_R2, "reviewer-b", &[]);

    let without_head = crate::gate::ship::merge_gate_verdict_candidates(&[root], 20, &[], None);
    assert_eq!(without_head.len(), 1);
    let at_head = crate::gate::ship::merge_gate_verdict_candidates(&[root], 20, &[], Some(SHA_R1));
    assert_eq!(at_head.len(), 2);
    assert!(at_head
        .iter()
        .any(|v| v.kind == VerdictKind::Approved && v.reviewed_sha.as_deref() == Some(SHA_R1)));
    // The approval covers the head, so the TASK-1448 gate passes.
    assert_eq!(
        crate::gate::ship::approval_head_refusal(&at_head, Some(SHA_R1)),
        None
    );
    // When the current file is already at head nothing is duplicated.
    let current_head =
        crate::gate::ship::merge_gate_verdict_candidates(&[root], 20, &[], Some(SHA_R2));
    assert_eq!(current_head.len(), 1);
}

// ---------------------------------------------------------------------------
// BUG-1505: one canonical verdict vocabulary + one normalizing parser.
// trace:BUG-1505 | ai:claude
// ---------------------------------------------------------------------------

/// Every verdict spelling observed in `.aida/review-verdicts/` (surveyed
/// 2026-09-23, 666 files), with the kind the canonical parser must read it as.
const OBSERVED_SPELLINGS: &[(&str, VerdictKind)] = &[
    ("Approved", VerdictKind::Approved),
    ("APPROVED", VerdictKind::Approved),
    ("approved", VerdictKind::Approved),
    ("approve", VerdictKind::Approved),
    ("Approve", VerdictKind::Approved),
    ("CHANGES REQUESTED", VerdictKind::RequestChanges),
    ("RequestChanges", VerdictKind::RequestChanges),
    ("request-changes", VerdictKind::RequestChanges),
    // The two qualified values: both contain APPROVED, neither is an approval.
    (
        "APPROVED pending cross-platform green",
        VerdictKind::Unknown,
    ),
    (
        "CONTENT APPROVED — MERGE WITHHELD FOR INDEPENDENCE",
        VerdictKind::Unknown,
    ),
];

#[test]
fn bug_1505_every_observed_spelling_maps_to_its_canonical_kind() {
    for (raw, want) in OBSERVED_SPELLINGS {
        assert_eq!(VerdictKind::parse(raw), *want, "{raw}");
    }
}

#[test]
fn bug_1505_qualified_approvals_never_approve_anywhere() {
    for raw in [
        "APPROVED pending cross-platform green",
        "CONTENT APPROVED — MERGE WITHHELD FOR INDEPENDENCE",
        "approved, but",
        "not approved",
        "",
    ] {
        let kind = VerdictKind::parse(raw);
        assert_eq!(kind, VerdictKind::Unknown, "{raw}");
        assert!(!kind.approves(), "{raw}");
        assert_eq!(kind.canonical(), None, "{raw}");
        // The orchestrator's and the summary's readers agree.
        assert_eq!(crate::auto_complete::Verdict::parse(raw), None, "{raw}");
    }
}

#[test]
fn bug_1505_canonical_spellings_round_trip() {
    for kind in [
        VerdictKind::Approved,
        VerdictKind::RequestChanges,
        VerdictKind::Rejected,
    ] {
        let c = kind.canonical().unwrap();
        assert_eq!(VerdictKind::parse(c), kind);
        assert_eq!(canonical_verdict_word(c), c);
    }
    assert_eq!(
        canonical_verdict_word("CHANGES REQUESTED"),
        "request-changes"
    );
    assert_eq!(canonical_verdict_word(" APPROVED "), "approved");
    // An unknown word is preserved verbatim, never guessed into a canonical one.
    assert_eq!(
        canonical_verdict_word("APPROVED pending cross-platform green"),
        "APPROVED pending cross-platform green"
    );
}

#[test]
fn bug_1505_queue_done_gate_refuses_a_qualified_approval_at_the_head() {
    let v = rc(
        "CONTENT APPROVED — MERGE WITHHELD FOR INDEPENDENCE",
        Some("3ae8f937"),
    );
    assert!(matches!(
        queue_done_verdict_gate("PR-1979", Some(&v), TipRelation::AtReviewedSha),
        VerdictGate::Refuse(_)
    ));
}

#[test]
fn bug_1505_reader_resolves_legacy_key_aliases() {
    let legacy = r#"{"verdict":"APPROVED","summary":"s","head":"c87ac9e4",
                     "reviewer":"claude advisor","date":"2026-09-19",
                     "blocking_findings":["f1"]}"#;
    let v = parse_recorded_verdict(legacy).unwrap();
    // trace:STORY-2698 | ai:codex — unclassified legacy findings block.
    assert_eq!(v.kind, VerdictKind::RequestChanges);
    assert_eq!(v.reviewed_sha.as_deref(), Some("c87ac9e4"));
    assert_eq!(v.recorded_by.as_deref(), Some("claude advisor"));
    assert_eq!(v.recorded_at.as_deref(), Some("2026-09-19"));
    assert_eq!(v.findings, vec!["f1".to_string()]);

    let head_sha = r#"{"verdict":"approved","summary":"s","head_sha":"abcdef1234"}"#;
    assert_eq!(
        parse_recorded_verdict(head_sha)
            .unwrap()
            .reviewed_sha
            .as_deref(),
        Some("abcdef1234")
    );
    // The canonical key wins over an alias.
    let both =
        r#"{"verdict":"approved","summary":"s","reviewed_sha":"aaaaaaa1","head":"bbbbbbb2"}"#;
    assert_eq!(
        parse_recorded_verdict(both)
            .unwrap()
            .reviewed_sha
            .as_deref(),
        Some("aaaaaaa1")
    );
}

#[test]
fn bug_1505_unverifiable_marker_drops_the_sha_and_the_gate_refuses() {
    let body = r#"{"verdict":"APPROVED","summary":"s","unverifiable":true,
                   "unverifiable_reason":"legacy","head":"c87ac9e4"}"#;
    let v = parse_recorded_verdict(body).unwrap();
    assert_eq!(v.reviewed_sha, None);
    assert!(matches!(
        queue_done_verdict_gate("PR-1976", Some(&v), TipRelation::Unknown),
        VerdictGate::Refuse(_)
    ));
}

#[test]
fn bug_1505_writer_persists_the_canonical_spelling() {
    let tmp = TempDir::new().unwrap();
    for (raw, want) in [
        ("APPROVED", "approved"),
        ("CHANGES REQUESTED", "request-changes"),
        ("RequestChanges", "request-changes"),
        ("Rejected", "rejected"),
    ] {
        let path = record_verdict(
            tmp.path(),
            "TASK-9",
            Some(raw),
            None,
            None,
            Some("s"),
            &[],
            "test",
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&current_at(&path)).unwrap();
        assert_eq!(v["verdict"], want, "{raw}");
    }
}

#[test]
fn bug_1505_verdictless_stamp_canonicalizes_the_word_on_disk() {
    // The drain reviewer stamps provenance with no verdict of its own; the
    // reviewer-written spelling must still land canonical.
    let tmp = TempDir::new().unwrap();
    let path = verdict_path(tmp.path(), "PR-7");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"{"verdict":"CHANGES REQUESTED","summary":"s"}"#).unwrap();
    record_verdict(tmp.path(), "PR-7", None, None, None, None, &[], "drain").unwrap();
    let v: serde_json::Value = serde_json::from_str(&current_at(&path)).unwrap();
    assert_eq!(v["verdict"], "request-changes");

    // An unknown word is left verbatim for a human.
    let odd = r#"{"verdict":"APPROVED pending cross-platform green","summary":"s"}"#;
    let odd_path = verdict_path(tmp.path(), "PR-8");
    std::fs::write(&odd_path, odd).unwrap();
    record_verdict(tmp.path(), "PR-8", None, None, None, None, &[], "drain").unwrap();
    let v: serde_json::Value = serde_json::from_str(&current_at(&odd_path)).unwrap();
    assert_eq!(v["verdict"], "APPROVED pending cross-platform green");
}

// Fix-day 2026-10-07: PR-2435's raw writer omitted round provenance.
#[test]
fn fix_day_recorded_rounds_keep_actual_recorder_and_timestamp() {
    let tmp = TempDir::new().unwrap();
    let path = verdict_path(tmp.path(), "PR-2435");
    let old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let new = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    for (sha, recorder) in [(old, "first reviewer"), (new, "second reviewer")] {
        record_verdict_at_path(
            tmp.path(),
            &path,
            Some("approved"),
            Some(sha),
            None,
            Some("review complete"),
            &[],
            recorder,
        )
        .unwrap();
    }
    let body = current_at(&path);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    for (round, recorder) in [
        (&value, "second reviewer"),
        (&value["rounds"][0], "first reviewer"),
    ] {
        assert_eq!(round["recorded_by"], recorder);
        assert!(
            chrono::DateTime::parse_from_rfc3339(round["recorded_at"].as_str().unwrap()).is_ok()
        );
    }
    assert_eq!(
        reconcile_artifacts_for_sha([body.as_str()], new).unwrap(),
        Some(VerdictKind::Approved)
    );
    // Existing missing metadata must still block, never be inferred.
    let mut corrupt = value.clone();
    corrupt["rounds"][0]
        .as_object_mut()
        .unwrap()
        .remove("recorded_by");
    assert!(
        reconcile_artifacts_for_sha([corrupt.to_string().as_str()], new)
            .unwrap_err()
            .contains("retained round has no recorded_by")
    );
}

#[test]
fn fix_day_empty_recorder_fails_before_writing_or_archiving() {
    let tmp = TempDir::new().unwrap();
    let path = verdict_path(tmp.path(), "PR-2435");
    record_verdict_at_path(
        tmp.path(),
        &path,
        Some("approved"),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        None,
        None,
        &[],
        "actual reviewer",
    )
    .unwrap();
    // M1 slice 2: the record is a gate-ledger event; the ledger file is
    // what a failed recording must leave untouched.
    let ledger = crate::gate::ledger::store::ledger_file(
        tmp.path(),
        crate::gate::ledger::ChangeKey::pr(2435),
    );
    let before = std::fs::read(&ledger).unwrap();
    let error = record_verdict_at_path(
        tmp.path(),
        &path,
        Some("approved"),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        None,
        None,
        &[],
        "  ",
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(std::fs::read(&ledger).unwrap(), before);
    assert!(!path.exists());
}

#[test]
fn fix_day_review_template_uses_provenance_writer_for_verdicts() {
    let template = include_str!("../../../../aida-core/templates/skills/aida-review.md");
    assert!(template.contains("aida review record <SPEC-ID> --pr <N>"));
    assert!(!template.contains("cat > \"$AIDA_REVIEW_VERDICT_FILE\""));
    assert!(template.contains("recorded_by") && template.contains("recorded_at"));
}

// BUG-2136: drive one record call the way `aida review record` does — snapshot
// the file, build, judge the outcome, write — and return the outcome line.
// trace:BUG-2136 | ai:claude
fn record_and_describe(root: &Path, verdict: &str, sha: &str, findings: &[String]) -> String {
    let path = verdict_path(root, "BUG-77");
    // M1 slice 2: the snapshot is the current record (the gate ledger).
    let before = current_verdict_at(&path)
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c.body).ok())
        .and_then(|v| v.as_object().cloned());
    let obj = build_verdict_object(
        root,
        &path,
        Some(verdict),
        Some(sha),
        None,
        None,
        findings,
        "claude-reviewer-1",
    )
    .unwrap();
    let outcome = record_outcome(before.as_ref(), &obj);
    write_verdict_object(&path, &obj).unwrap();
    record_outcome_line(
        &outcome,
        VerdictKind::parse(verdict).label(),
        "BUG-77",
        obj.get("reviewed_sha").and_then(|v| v.as_str()),
    )
}

#[test]
fn a_fresh_approval_at_a_new_head_reports_a_new_round() {
    let dir = TempDir::new().unwrap();
    let sha1 = "1111111111111111111111111111111111111111";
    let sha2 = "2222222222222222222222222222222222222222";
    let first = record_and_describe(dir.path(), "request-changes", sha1, &["bug".into()]);
    assert_eq!(
        first,
        format!(
            "recorded {} for BUG-77 at 111111111111 (round 1)",
            VerdictKind::RequestChanges.label()
        )
    );
    // The BUG-2136 scenario: an approval after a merge from main, at a new head.
    // trace:BUG-2527 | ai:codex — resolved findings must be cleared explicitly.
    let second = record_and_describe(dir.path(), "approved", sha2, &[String::new()]);
    assert_eq!(
        second,
        format!(
            "recorded {} for BUG-77 at 222222222222 (round 2)",
            VerdictKind::Approved.label()
        )
    );
    assert!(!second.contains("unchanged"), "{second}");
}

#[test]
fn an_identical_re_recording_reports_unchanged() {
    let dir = TempDir::new().unwrap();
    let sha = "3333333333333333333333333333333333333333";
    let first = record_and_describe(dir.path(), "approved", sha, &[]);
    assert!(first.starts_with("recorded "), "{first}");
    let again = record_and_describe(dir.path(), "approved", sha, &[]);
    assert_eq!(
        again,
        format!(
            "unchanged: identical {} already recorded at 333333333333",
            VerdictKind::Approved.label()
        )
    );
    // A different verdict at the SAME head is a new round, not "unchanged".
    let changed = record_and_describe(dir.path(), "request-changes", sha, &["x".into()]);
    assert!(changed.ends_with("(round 2)"), "{changed}");
}

// trace:TASK-1801 | ai:codex
#[test]
fn task1801_verdict_readers_reject_linked_files_and_directories() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let body = format!(r#"{{"verdict":"approved","reviewed_sha":"{sha}"}}"#);
    let (file, _) = legacy_pair(tmp.path(), "STORY-77", sha, &body);
    assert!(read_recorded_verdict(tmp.path(), "STORY-77").is_some());
    assert!(read_verdict_for_sha(tmp.path(), "STORY-77", sha).is_some());
    assert_eq!(verdicts_for_sha(tmp.path(), sha).len(), 1);

    // Both current and archive files reject extra hard links.
    let archive = archived_verdict_file_for_sha(&file, sha).unwrap();
    std::fs::hard_link(&archive, tmp.path().join("archive-link")).unwrap();
    std::fs::hard_link(&file, tmp.path().join("current-link")).unwrap();
    assert!(fresh_candidate(&file, std::time::UNIX_EPOCH).is_none());
    assert!(read_recorded_verdict(tmp.path(), "STORY-77").is_none());
    assert!(read_verdict_for_sha(tmp.path(), "STORY-77", sha).is_none());
    assert!(verdicts_for_sha(tmp.path(), sha).is_empty());
    std::fs::remove_file(tmp.path().join("archive-link")).unwrap();
    std::fs::remove_file(tmp.path().join("current-link")).unwrap();

    // A linked archive directory cannot redirect archive reads.
    let archive_dir = archive.parent().unwrap();
    let moved_archive = tmp.path().join("moved-archive");
    std::fs::rename(archive_dir, &moved_archive).unwrap();
    symlink(&moved_archive, archive_dir).unwrap();
    assert!(verdicts_for_sha(tmp.path(), sha).is_empty());
    std::fs::remove_file(archive_dir).unwrap();
    std::fs::rename(&moved_archive, archive_dir).unwrap();

    // A linked top-level verdict directory rejects current and archive reads.
    let moved = tmp.path().join("moved-verdicts");
    std::fs::rename(&dir, &moved).unwrap();
    symlink(&moved, &dir).unwrap();
    assert!(fresh_candidate(&file, std::time::UNIX_EPOCH).is_none());
    assert!(read_recorded_verdict(tmp.path(), "STORY-77").is_none());
    assert!(read_verdict_for_sha(tmp.path(), "STORY-77", sha).is_none());
    assert!(verdicts_for_sha(tmp.path(), sha).is_empty());
    assert!(list_active_verdicts(tmp.path()).is_empty());

    // An archive named review-verdicts must not mask the symlinked root.
    // Directory discovery sees it, but file opens must still anchor at .aida.
    let disguised = moved.join("review-verdicts");
    std::fs::create_dir(&disguised).unwrap();
    std::fs::write(disguised.join(format!("{sha}.json")), &body).unwrap();
    assert!(verdicts_for_sha(tmp.path(), sha).is_empty());
}

// trace:TASK-1801 | ai:codex
#[test]
fn task1801_replacing_validated_verdict_with_fifo_reads_open_inode() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert!(crate::test_env::is_path_isolated_process());
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if matches!(
            wait.recv_timeout(std::time::Duration::from_secs(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            eprintln!("verdict replacement test blocked on FIFO");
            std::process::exit(124);
        }
    });
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("STORY-77.json");
    let body = r#"{"verdict":"request-changes","summary":"original inode"}"#;
    std::fs::write(&path, body).unwrap();
    let result = read_verdict_file_with_hook(&path, || {
        std::fs::rename(&path, dir.join("original")).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    })
    .unwrap();
    assert_eq!(
        result.0, body,
        "read the validated inode after path replacement"
    );
    assert!(fresh_candidate(&path, std::time::UNIX_EPOCH).is_none());
    // Public adoption/read helpers also accept a bare relative filename.
    // This exact-test child owns its cwd, independently of the parent suite.
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(&dir).unwrap();
    assert_eq!(read_verdict_body("original").unwrap(), body);
    std::env::set_current_dir(cwd).unwrap();
    drop(done);
    watchdog.join().unwrap();
}

// trace:TASK-1801 | ai:codex
#[test]
fn task1801_bounded_reader_rejects_final_symlinks_and_oversize() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("verdict.json");
    let target = tmp.path().join("target.json");
    std::fs::write(&target, r#"{"verdict":"approved"}"#).unwrap();
    symlink(&target, &file).unwrap();
    assert!(read_verdict_body(&file).is_err());
    std::fs::remove_file(&file).unwrap();
    let f = std::fs::File::create(&file).unwrap();
    f.set_len(MAX_COLLECTED_VERDICT_BYTES + 1).unwrap();
    assert!(read_verdict_body(&file).is_err());
}

/// The merge/ship-authoritative readers outside this module share the anchored
/// reader: a hard-linked verdict or a symlinked `.aida/review-verdicts` is no
/// evidence at the ship chokepoint and no verdict at the phase-3/4 handshake.
// trace:TASK-1801 | ai:claude
#[test]
fn task1801_ship_and_phase_gates_refuse_linked_verdicts() {
    use crate::auto_complete::{ReviewerOutcome, Verdict};
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    // The verdict as an older binary left it: the legacy pair, read through.
    let (path, _) = legacy_pair(
        root,
        "PR-30",
        SHA_R1,
        &format!(
            r#"{{"verdict":"approved","reviewed_sha":"{SHA_R1}","recorded_by":"reviewer","recorded_at":"2026-10-29T00:00:00Z"}}"#
        ),
    );
    let dir = root.join(".aida/review-verdicts");
    let gates_accept = || {
        let cands =
            crate::gate::ship::merge_gate_verdict_candidates(&[root], 30, &[], Some(SHA_R1));
        let pin = crate::gate::ship::approved_match_head(&cands, Some(SHA_R1));
        let ship = crate::gate::merge_hold_core::enforce_corpus_gate_before_merge(
            root,
            30,
            &[],
            Some("main"),
            || Some(SHA_R1.to_string()),
        );
        let phase4 = crate::phase_gates::read_verdict_file_for_head(&path, Some(SHA_R1));
        (cands.len(), pin, ship, phase4)
    };

    // Baseline: the plain file is approved evidence everywhere.
    let (n, pin, ship, phase4) = gates_accept();
    assert_eq!(n, 1);
    assert!(pin.is_some());
    assert!(ship.is_ok(), "{ship:?}");
    assert!(matches!(
        phase4,
        Ok(ReviewerOutcome::Verdict(Verdict::Approved))
    ));

    let refused = |label: &str| {
        let (n, pin, ship, phase4) = gates_accept();
        assert_eq!(n, 0, "{label}: no merge-gate candidate");
        assert!(pin.is_none(), "{label}: no approved head pin");
        let why = format!("{:#}", ship.expect_err(label));
        assert!(why.contains("fails closed"), "{label}: {why}");
        assert!(phase4.is_err(), "{label}: phase 4 has no verdict");
        assert!(
            crate::phase_gates::spec_verdict_fallback_for_phase3(
                root,
                "PR-30",
                std::time::UNIX_EPOCH,
                Some(SHA_R1)
            )
            .is_ok_and(|o| o.is_none()),
            "{label}: phase-3 fallback sees no fresh verdict"
        );
    };

    // A second hard link to the current verdict.
    let link = root.join("verdict-link");
    std::fs::hard_link(&path, &link).unwrap();
    refused("hard link");
    std::fs::remove_file(&link).unwrap();
    assert_eq!(gates_accept().0, 1);

    // The whole verdict directory redirected through a symlink.
    let moved = root.join("moved-verdicts");
    std::fs::rename(&dir, &moved).unwrap();
    symlink(&moved, &dir).unwrap();
    refused("symlinked directory");
}

// TASK-1801: publication never gives the canonical file a second link. The
// first publisher wins, a second gets AlreadyExists and leaves it untouched.
// trace:TASK-1801 | ai:claude
#[test]
fn task1801_no_replace_publication_keeps_one_link_and_first_writer() {
    use std::os::unix::fs::MetadataExt;
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("PR-1.json");
    let first = tmp.path().join(".first");
    let second = tmp.path().join(".second");
    std::fs::write(&first, r#"{"verdict":"approved"}"#).unwrap();
    std::fs::write(&second, r#"{"verdict":"request-changes"}"#).unwrap();

    publish_verdict_no_replace(&first, &dest).unwrap();
    assert!(!first.exists(), "the staged file is moved, not linked");
    assert_eq!(std::fs::metadata(&dest).unwrap().nlink(), 1);
    assert!(read_verdict_body(&dest).is_ok());

    let err = publish_verdict_no_replace(&second, &dest).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(
        read_verdict_body(&dest).unwrap(),
        r#"{"verdict":"approved"}"#
    );
    assert_eq!(std::fs::metadata(&dest).unwrap().nlink(), 1);
}

// TASK-1801: when the fallback cannot unlink its staged file, it must not
// leave a doubly linked verdict that every reader would refuse forever.
// trace:TASK-1801 | ai:claude
#[test]
fn task1801_failed_fallback_publication_leaves_no_refused_verdict() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("PR-1.json");
    let temp = tmp.path().join(".staged");
    std::fs::write(&temp, r#"{"verdict":"approved"}"#).unwrap();

    let err = link_then_unlink(&temp, &dest, |_| {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    })
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(
        std::fs::symlink_metadata(&dest).is_err(),
        "no canonical file may remain after a failed publication"
    );

    // The working fallback ends singly linked and readable.
    link_then_unlink(&temp, &dest, |p| std::fs::remove_file(p)).unwrap();
    assert!(read_verdict_body(&dest).is_ok());
}

// trace:TASK-1766 | ai:antigravity
#[test]
fn pr_keyed_shaless_round_deduplicates_when_identical_and_counts_as_prior_round_when_replaced() {
    let dir = TempDir::new().unwrap();
    let path = verdict_path(dir.path(), "PR-99");

    // Round 1: PR-keyed handshake write with no reviewed_sha/head.
    let first_obj = build_verdict_object(
        dir.path(),
        &path,
        Some("request-changes"),
        None,
        None,
        None,
        &["finding 1".to_string()],
        "claude-reviewer-1",
    )
    .unwrap();
    assert_eq!(
        record_outcome(None, &first_obj),
        RecordOutcome::Recorded { round: 1 }
    );
    write_verdict_object(&path, &first_obj).unwrap();

    // Re-recording the exact same shaless round is Unchanged.
    let repeat_obj = build_verdict_object(
        dir.path(),
        &path,
        Some("request-changes"),
        None,
        None,
        None,
        &["finding 1".to_string()],
        "claude-reviewer-1",
    )
    .unwrap();
    assert_eq!(
        record_outcome(Some(&first_obj), &repeat_obj),
        RecordOutcome::Unchanged
    );

    // Replacing the shaless round with a commit-identified round reports round 2
    // without pushing the shaless round into `rounds` (avoiding false survivors).
    let sha = "4444444444444444444444444444444444444444";
    let second_obj = build_verdict_object(
        dir.path(),
        &path,
        Some("request-changes"),
        Some(sha),
        None,
        None,
        &["finding 1".to_string()],
        "claude-reviewer-1",
    )
    .unwrap();
    assert_eq!(
        record_outcome(Some(&first_obj), &second_obj),
        RecordOutcome::Recorded { round: 2 }
    );
    assert!(
        second_obj.get("rounds").is_none(),
        "unidentifiable round must still not enter `rounds`"
    );
    assert!(
        findings_surviving_round(&serde_json::Value::Object(second_obj).to_string()).is_empty(),
        "no false surviving-finding attribution from displaced shaless round"
    );
}

// F5: the per-sha archive keeps the displaced shaless-round count.
// trace:TASK-1766 | ai:claude
#[test]
fn per_sha_archive_carries_unarchived_rounds() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let path = verdict_path(root, "PR-77");
    record_verdict_at_path(
        root,
        &path,
        Some("request-changes"),
        None,
        None,
        None,
        &["a".into()],
        "x",
    )
    .unwrap();
    record_verdict_at_path(
        root,
        &path,
        Some("approved"),
        Some(SHA_R1),
        None,
        None,
        &[String::new()],
        "y",
    )
    .unwrap();
    // M1 slice 2: the ledger's round at the sha is the per-sha record.
    let at_sha = || {
        serde_json::Value::Object(
            crate::gate::ledger::project::verdict_events_at(root, "PR-77", SHA_R1)[0]
                .verdict_record()
                .unwrap()
                .clone(),
        )
    };
    let obj = at_sha();
    assert_eq!(
        obj.get("unarchived_rounds").and_then(|v| v.as_u64()),
        Some(1)
    );

    // A later recording at the same sha whose current file has lost the count
    // (rewritten by a writer that predates it) does not erase it from the archive.
    let mut current: serde_json::Value = serde_json::from_str(&current_at(&path)).unwrap();
    current.as_object_mut().unwrap().remove("unarchived_rounds");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, current.to_string()).unwrap();
    record_verdict_at_path(
        root,
        &path,
        Some("approved"),
        Some(SHA_R1),
        None,
        None,
        &[],
        "z",
    )
    .unwrap();
    let obj = at_sha();
    assert_eq!(
        obj.get("unarchived_rounds").and_then(|v| v.as_u64()),
        Some(1)
    );
}

// trace:TASK-1801 | ai:codex
#[test]
fn task1801_retained_history_rejects_linked_archive_entries_and_directories() {
    use crate::gate::rework_hold_release::RetainedHistory;
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let body = format!(r#"{{"verdict":"request-changes","reviewed_sha":"{sha}"}}"#);
    let (file, _) = legacy_pair(tmp.path(), "STORY-77", sha, &body);
    let _ = &dir;
    assert_eq!(RetainedHistory::beside(&file).unwrap().archived.len(), 1);
    let archive = archived_verdict_file_for_sha(&file, sha).unwrap();
    let link = tmp.path().join("archive-link");
    std::fs::hard_link(&archive, &link).unwrap();
    assert!(RetainedHistory::beside(&file).is_err());
    std::fs::remove_file(&link).unwrap();
    assert_eq!(RetainedHistory::beside(&file).unwrap().archived.len(), 1);
    let moved = tmp.path().join("moved-archive");
    let archive_dir = archive.parent().unwrap();
    std::fs::rename(archive_dir, &moved).unwrap();
    symlink(&moved, archive_dir).unwrap();
    assert!(RetainedHistory::beside(&file).is_err());
    // An empty symlink target must refuse too, rather than appear as no history.
    std::fs::remove_file(moved.join(archive.file_name().unwrap())).unwrap();
    assert!(RetainedHistory::beside(&file).is_err());
    std::fs::remove_file(archive_dir).unwrap();
    std::fs::rename(&moved, archive_dir).unwrap();
    assert!(RetainedHistory::beside(&file).unwrap().archived.is_empty());
}

// TASK-1801 (PR-2712 review F1): recording at a commit whose archive entry the
// anchored reader refuses must fail closed. Before the fix the refused entry
// read as empty, the record rewrote it without its earlier rounds, and
// RetainedHistory then accepted the shorter history.
// trace:TASK-1801 | ai:claude
#[test]
fn task1801_record_refuses_to_rewrite_a_refused_archive_entry() {
    use crate::gate::rework_hold_release::RetainedHistory;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("PR-77.json");
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let record = |summary: &str, by: &str| {
        record_verdict_at_path(
            tmp.path(),
            &file,
            Some("request-changes"),
            Some(sha),
            None,
            Some(summary),
            &[],
            by,
        )
    };
    // The first two refusals as an older binary recorded them: the second
    // at the top level, the first in its `rounds`, current and archived.
    let older = format!(
        r#"{{"verdict":"request-changes","reviewed_sha":"{sha}","summary":"second refusal","recorded_by":"reviewer-b","recorded_at":"2026-10-29T00:00:02Z","rounds":[{{"verdict":"request-changes","reviewed_sha":"{sha}","summary":"first refusal","recorded_by":"reviewer-a","recorded_at":"2026-10-29T00:00:01Z"}}]}}"#
    );
    legacy_pair(tmp.path(), "PR-77", sha, &older);
    let _ = &record;
    let archive = archived_verdict_file_for_sha(&file, sha).unwrap();
    let archive_before = std::fs::read(&archive).unwrap();
    let current_before = std::fs::read(&file).unwrap();
    let link = tmp.path().join("archive-link");
    std::fs::hard_link(&archive, &link).unwrap();

    let err = record("third refusal", "reviewer-c").unwrap_err();
    assert!(err.to_string().contains("refusing to overwrite"), "{err}");
    assert_eq!(std::fs::read(&archive).unwrap(), archive_before);
    assert_eq!(std::fs::read(&file).unwrap(), current_before);

    std::fs::remove_file(&link).unwrap();
    record("third refusal", "reviewer-c").unwrap();
    // M1 slice 2: the retained history is the legacy archive plus the
    // gate ledger's rounds.
    let history = RetainedHistory::projected(tmp.path(), "PR-77").unwrap();
    assert_eq!(history.archived.len(), 3, "{:?}", history.archived);
}

// TASK-1801 (PR-2712 review F1): a current verdict the anchored reader refuses
// (hard-linked or oversized) is not overwritten, so its inline rounds survive.
// trace:TASK-1801 | ai:claude
#[test]
fn task1801_record_refuses_to_rewrite_a_refused_current_verdict() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("PR-78.json");
    let record = || {
        record_verdict_at_path(
            tmp.path(),
            &file,
            Some("approved"),
            None,
            None,
            None,
            &[],
            "reviewer-b",
        )
    };
    let held = r#"{"verdict":"request-changes","recorded_by":"reviewer-a","rounds":[{"verdict":"request-changes","recorded_by":"reviewer-0"}]}"#;
    std::fs::write(&file, held).unwrap();
    let link = tmp.path().join("current-link");
    std::fs::hard_link(&file, &link).unwrap();
    assert!(record().is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), held);
    std::fs::remove_file(&link).unwrap();

    let oversized = format!(
        r#"{{"verdict":"request-changes","pad":"{}"}}"#,
        "x".repeat(1024 * 1024 + 1)
    );
    std::fs::write(&file, &oversized).unwrap();
    assert!(record().is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), oversized);
}

// TASK-1801 (PR-2712 review F1): through a symlinked review-verdicts directory
// the record fails before writing anything into the link target.
// trace:TASK-1801 | ai:claude
#[test]
fn task1801_record_through_linked_verdict_dir_writes_nothing() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    symlink(&target, tmp.path().join(".aida/review-verdicts")).unwrap();
    let file = tmp.path().join(".aida/review-verdicts/PR-79.json");
    let result = record_verdict_at_path(
        tmp.path(),
        &file,
        Some("approved"),
        Some("0123456789abcdef0123456789abcdef01234567"),
        None,
        None,
        &[],
        "reviewer-a",
    );
    assert!(result.is_err());
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
}

// trace:TASK-4230 | ai:codex
#[test]
fn task_4230_calibration_archive_refuses_aggregate_overflow() {
    let padded = format!("{{}}{}", " ".repeat((1 << 20) - 2));
    for (limit, extension, body) in [(8, ".json", padded.as_str()), (1000, "", "")] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().with_extension("json");
        for index in 0..=limit {
            std::fs::write(root.path().join(format!("{index}{extension}")), body).unwrap();
            assert_eq!(bounded_archived_recordings(&path).is_ok(), index < limit);
        }
    }
}

// TASK-1801 (PR-2712 review F2): archive enumeration reads the held directory
// descriptor without /proc, and lists every entry exactly once.
// trace:TASK-1801 | ai:claude
#[test]
fn task1801_archived_recordings_enumerates_every_entry_once() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("PR-80.json");
    // Five archived rounds as an older binary left them (M1 slice 2 writes
    // no archive; this is the legacy enumeration the read-through relies on).
    for n in 0..5 {
        let sha = format!("{n}123456789abcdef0123456789abcdef01234567");
        legacy_pair(
            tmp.path(),
            "PR-80",
            &sha,
            &format!(
                r#"{{"verdict":"request-changes","reviewed_sha":"{sha}","recorded_by":"reviewer-a"}}"#
            ),
        );
    }
    assert_eq!(archived_recordings(&file).unwrap().len(), 5);
}

// TASK-1671: a refused archive entry fails the merge close before anything
// is written, so a re-run (once the entry is readable) closes both files.
// trace:TASK-1951 trace:TASK-1671 | ai:claude
#[test]
fn task_1951_merge_close_writes_nothing_when_the_archive_entry_is_refused() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let (file, archive) = legacy_pair(
        root,
        "STORY-9",
        sha,
        &format!(
            r#"{{"verdict":"request-changes","reviewed_sha":"{sha}","summary":"blocking","recorded_by":"reviewer-a","recorded_at":"2026-10-29T00:00:00Z"}}"#
        ),
    );
    let current_before = std::fs::read(&file).unwrap();
    let link = tmp.path().join("archive-link");
    std::fs::hard_link(&archive, &link).unwrap();

    close_verdict_on_merge(root, "STORY-9", "cccccccccccc").unwrap_err();
    assert_eq!(
        std::fs::read(&file).unwrap(),
        current_before,
        "the current file stays open when the archive is refused"
    );

    std::fs::remove_file(&link).unwrap();
    assert!(close_verdict_on_merge(root, "STORY-9", "cccccccccccc").unwrap());
    let closed = |path: &std::path::Path| {
        let v: serde_json::Value =
            serde_json::from_str(&closed_view(root, "STORY-9", sha, path)).unwrap();
        v["closed_by_merge"] == "cccccccccccc"
    };
    assert!(closed(&file));
    assert!(closed(&archive), "the re-run closes the archive too");
}

// TASK-2135: the archive write failed after the current file was closed.
// A re-run sees the current file closed and closes the still-open archive
// entry at that commit instead of returning `already closed`.
// trace:TASK-1951 trace:TASK-2135 | ai:claude
#[test]
fn task_1951_merge_close_rerun_closes_an_archive_left_open() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let open = format!(
        r#"{{"verdict":"request-changes","reviewed_sha":"{sha}","summary":"blocking","recorded_by":"reviewer-a","recorded_at":"2026-10-29T00:00:00Z"}}"#
    );
    let (file, archive) = legacy_pair(root, "STORY-10", sha, &open);
    // Model the I/O failure an older binary hit: it closed the current
    // file at `dddddddddddd` and failed to close the archive entry.
    let mut closed_current: serde_json::Value = serde_json::from_str(&open).unwrap();
    closed_current["closed_by_merge"] = "dddddddddddd".into();
    closed_current["closed_at"] = "2026-10-29T00:00:01Z".into();
    std::fs::write(&file, closed_current.to_string()).unwrap();
    let closed = |path: &std::path::Path| {
        let v: serde_json::Value =
            serde_json::from_str(&closed_view(root, "STORY-10", sha, path)).unwrap();
        v["closed_by_merge"] == "dddddddddddd"
    };
    assert!(closed(&file) && !closed(&archive));

    assert!(close_verdict_on_merge(root, "STORY-10", "eeeeeeeeeeee").unwrap());
    assert!(
        closed(&archive),
        "the re-run closes the archive with the recorded merge"
    );
    assert!(!close_verdict_on_merge(root, "STORY-10", "eeeeeeeeeeee").unwrap());
}

// TASK-1814(3): the mtime probe validates the handle without reading the
// body, so a body that is not UTF-8 still has an mtime, while a linked file
// still has none.
// trace:TASK-1951 trace:TASK-1814 | ai:claude
#[test]
fn task_1951_verdict_mtime_reads_metadata_only() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("PR-5.json");
    std::fs::write(&file, [0xff_u8, 0xfe, 0x00]).unwrap();
    assert!(read_verdict_body(&file).is_err());
    assert!(verdict_file_modified(&file).is_some());
    std::fs::hard_link(&file, tmp.path().join("other-link")).unwrap();
    assert!(verdict_file_modified(&file).is_none());
}

// Every consumer follows append order, including skew whose stamp has already
// elapsed, sub-five-minute skew, missing dates and terminal rejection kinds.
// trace:TASK-2964 | ai:codex
#[test]
fn task2964_chronology_agrees_across_verdict_surfaces() {
    use crate::auto_complete::{ReviewerOutcome, Verdict};
    const HEAD: &str = "ac772eaca9d389fa762a232156df996023bfdf7a";
    let tmp = TempDir::new().unwrap();
    let path = verdict_path(tmp.path(), "PR-2964");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let round = |word: &str, reviewer: &str, at: &str| {
        serde_json::json!({"verdict": word, "reviewed_sha": HEAD,
            "recorded_by": reviewer, "recorded_at": at})
    };
    let t1 = "2026-01-01T12:01:00Z";
    for other_at in [
        "2026-01-01T12:03:00Z",
        "2099-01-01T00:00:00Z",
        "invalid",
        "",
    ] {
        for (word, expected) in [
            ("approved", Verdict::Approved),
            ("request-changes", Verdict::RequestChanges),
            ("rejected", Verdict::Rejected),
        ] {
            for retained_word in ["approved", "request-changes", "rejected"] {
                let mut body = round(word, "reviewer-c", t1);
                body["rounds"] = serde_json::json!([
                    round("approved", "reviewer-a", other_at),
                    round(retained_word, "reviewer-b", other_at)
                ]);
                let body = body.to_string();
                let kind = VerdictKind::parse(word);
                assert_eq!(
                    reconcile_artifacts_for_sha([body.as_str()], HEAD).unwrap(),
                    Some(kind)
                );
                assert_eq!(verdict_conflict_for_current_sha(&body), None);
                assert_eq!(
                    crate::phase_gates::outcome_of_verdict_body(&body).unwrap(),
                    ReviewerOutcome::Verdict(expected)
                );
                std::fs::write(&path, &body).unwrap();
                assert_eq!(
                    crate::phase_gates::read_verdict_file_for_head_since(&path, Some(HEAD), None)
                        .unwrap(),
                    ReviewerOutcome::Verdict(expected)
                );
                // No durable grant in this fixture: positive authority is
                // covered by the real-recorder matrix in bug_2398 tests.
                assert!(!crate::human::pr_has_approved_verdict(tmp.path(), 2964));
                assert_eq!(
                    corpus_hold_at_head(&[body], Some(HEAD), false).is_some(),
                    kind.blocks_done()
                );
            }
        }
    }
    // Retained rounds are themselves append-ordered when the top-level act
    // names another head. A skewed older approval never beats the later act.
    let approval = round("approved", "reviewer-a", "2099-01-01T00:00:00Z");
    let refusal = round("rejected", "reviewer-b", t1);
    let mut later = round("approved", "reviewer-c", t1);
    later["reviewed_sha"] = serde_json::json!("1111111111111111111111111111111111111111");
    for (rounds, expected) in [
        (
            serde_json::json!([approval, refusal]),
            VerdictKind::Rejected,
        ),
        (
            serde_json::json!([refusal, approval]),
            VerdictKind::Approved,
        ),
    ] {
        later["rounds"] = rounds;
        assert_eq!(
            reconcile_artifacts_for_sha([later.to_string().as_str()], HEAD).unwrap(),
            Some(expected)
        );
    }
    // Without append evidence, cross-artifact clock ordering is unresolved
    // forever, including after the formerly future timestamp has elapsed.
    for at in ["2026-01-01T12:03:00Z", "2099-01-01T00:00:00Z"] {
        let approval = round("approved", "reviewer-a", at);
        let refusal = round("request-changes", "reviewer-b", t1);
        let mut resolved = round("approved", "reviewer-c", t1);
        resolved["rounds"] = serde_json::json!([approval, refusal]);
        for bodies in [
            [approval.to_string(), refusal.to_string()],
            [refusal.to_string(), approval.to_string()],
        ] {
            assert!(reconcile_artifacts_for_sha(bodies.iter().map(String::as_str), HEAD).is_err());
            assert!(corpus_hold_at_head(&bodies, Some(HEAD), false).is_some());
            let mut joined = bodies.to_vec();
            joined.push(resolved.to_string());
            assert_eq!(
                reconcile_artifacts_for_sha(joined.iter().map(String::as_str), HEAD).unwrap(),
                Some(VerdictKind::Approved)
            );
        }
        // Contradictory histories cannot silently erase a refusal.
        let mut reversed = refusal.clone();
        reversed["rounds"] = serde_json::json!([round("approved", "reviewer-c", t1)]);
        assert!(reconcile_artifacts_for_sha(
            [resolved.to_string().as_str(), reversed.to_string().as_str()],
            HEAD
        )
        .is_err());
    }
}

// trace:TASK-2964 | ai:codex
#[test]
fn task2964_ledger_sequence_survives_future_and_elapsed_recording_stamps() {
    use crate::gate::ledger;
    const HEAD: &str = "ac772eaca9d389fa762a232156df996023bfdf7a";
    for skew_at in ["2026-01-01T12:03:00Z", "2099-01-01T00:00:00Z"] {
        let tmp = TempDir::new().unwrap();
        let path = verdict_path(tmp.path(), "PR-2964");
        let mut bodies = Vec::new();
        for (word, reviewer, at, expected) in [
            ("approved", "reviewer-a", skew_at, VerdictKind::Approved),
            (
                "request-changes",
                "reviewer-b",
                "2026-01-01T12:01:00Z",
                VerdictKind::RequestChanges,
            ),
            (
                "approved",
                "reviewer-c",
                "2026-01-01T12:02:00Z",
                VerdictKind::Approved,
            ),
        ] {
            let record = serde_json::json!({"verdict": word, "reviewed_sha": HEAD,
                "recorded_by": reviewer, "recorded_at": at});
            ledger::record_verdict_at(&path, record.as_object().unwrap(), None).unwrap();
            let event = ledger::project::newest_verdict_event(tmp.path(), "PR-2964").unwrap();
            let projected = bodies_with_ledger_history(tmp.path(), &event).unwrap();
            let body = projected.last().unwrap().clone();
            bodies.extend(projected);
            assert_eq!(
                reconcile_artifacts_for_sha(bodies.iter().map(String::as_str), HEAD).unwrap(),
                Some(expected)
            );
            let collected =
                crate::gate::merge_hold_core::corpus_gate_bodies(&[tmp.path()], 2964, &[]).unwrap();
            assert_eq!(
                reconcile_artifacts_for_sha(collected.iter().map(|(_, b)| b.as_str()), HEAD)
                    .unwrap(),
                Some(expected)
            );
            assert_eq!(verdict_conflict_for_current_sha(&body), None);
            assert_eq!(
                crate::phase_gates::outcome_of_verdict_body(&body).unwrap(),
                crate::auto_complete::ReviewerOutcome::Verdict(
                    crate::auto_complete::Verdict::parse(word).unwrap()
                )
            );
        }
        let refusal = serde_json::json!({"verdict":"request-changes", "reviewed_sha":HEAD,
            "recorded_by":"reviewer-d", "recorded_at":"2026-01-01T12:04:00Z"});
        ledger::record_verdict_at(&path, refusal.as_object().unwrap(), None).unwrap();
        assert!(close_verdict_on_merge(tmp.path(), "PR-2964", "merged").unwrap());
        let closed =
            crate::gate::merge_hold_core::corpus_gate_bodies(&[tmp.path()], 2964, &[]).unwrap();
        let closed: Vec<_> = closed.into_iter().map(|(_, body)| body).collect();
        assert!(
            corpus_hold_at_head(&closed, Some(HEAD), false).is_none(),
            "projected history must not resurrect a merged refusal"
        );
    }
}

// trace:TASK-2964 | ai:codex
#[test]
fn task2964_ledger_projection_cannot_hide_conflicting_retained_order() {
    use crate::gate::ledger;
    const HEAD: &str = "ac772eaca9d389fa762a232156df996023bfdf7a";
    let tmp = TempDir::new().unwrap();
    let path = verdict_path(tmp.path(), "PR-2964");
    let approval =
        serde_json::json!({"verdict":"approved", "reviewed_sha":HEAD, "recorded_by":"a"});
    let refusal =
        serde_json::json!({"verdict":"request-changes", "reviewed_sha":HEAD, "recorded_by":"b"});
    let conflicting = serde_json::json!({"verdict":"approved", "reviewed_sha":HEAD,
        "recorded_by":"c", "rounds":[refusal, approval]});
    for record in [&approval, &refusal, &conflicting] {
        ledger::record_verdict_at(&path, record.as_object().unwrap(), None).unwrap();
    }
    let collected =
        crate::gate::merge_hold_core::corpus_gate_bodies(&[tmp.path()], 2964, &[]).unwrap();
    assert!(reconcile_artifacts_for_sha(collected.iter().map(|(_, b)| b.as_str()), HEAD).is_err());
}

// A ledger can append a byte-identical act again after an intervening refusal.
// Its occurrence, rather than JSON identity or timestamp, determines its order.
// trace:TASK-2964 | ai:codex
#[test]
fn task2964_repeated_identical_act_keeps_its_append_occurrence() {
    const HEAD: &str = "ac772eaca9d389fa762a232156df996023bfdf7a";
    let approval = serde_json::json!({"verdict":"approved", "reviewed_sha":HEAD,
        "recorded_by":"a", "recorded_at":"2099-01-01T00:00:00Z"});
    let refusal = serde_json::json!({"verdict":"request-changes", "reviewed_sha":HEAD,
        "recorded_by":"b", "recorded_at":"2026-01-01T00:00:00Z"});
    let mut old = refusal.clone();
    old["rounds"] = serde_json::json!([approval]);
    let mut current = approval.clone();
    current["rounds"] = serde_json::json!([approval, refusal]);
    let mut later = refusal.clone();
    later["rounds"] = serde_json::json!([approval, refusal, approval]);
    let mut bodies = vec![approval.to_string(), old.to_string(), current.to_string()];
    assert_eq!(
        reconcile_artifacts_for_sha(bodies.iter().map(String::as_str), HEAD).unwrap(),
        Some(VerdictKind::Approved)
    );
    bodies.push(later.to_string());
    assert_eq!(
        reconcile_artifacts_for_sha(bodies.iter().map(String::as_str), HEAD).unwrap(),
        Some(VerdictKind::RequestChanges)
    );
}

// trace:TASK-2964 | ai:codex
#[test]
fn task2964_uncertain_repeated_order_cannot_erase_all_evidence() {
    const HEAD: &str = "ac772eaca9d389fa762a232156df996023bfdf7a";
    let act = |who: &str| serde_json::json!({"verdict":"request-changes", "reviewed_sha":HEAD, "recorded_by":who});
    let (a, b, c, d, e) = (act("a"), act("b"), act("c"), act("d"), act("e"));
    let mut first = c.clone();
    first["rounds"] = serde_json::json!([a, b, a]);
    let mut second = e.clone();
    second["rounds"] = serde_json::json!([c, d, a]);
    let mut third = c.clone();
    third["rounds"] = serde_json::json!([e]);
    let bodies = [first.to_string(), second.to_string(), third.to_string()];
    assert!(reconcile_artifacts_for_sha(bodies.iter().map(String::as_str), HEAD).is_err());
    assert!(corpus_hold_at_head(&bodies, Some(HEAD), false).is_some());
}

// trace:STORY-2696 | ai:codex
#[test]
fn story_2696_policy_changes_retain_spec_and_pr_rounds() {
    for id in ["STORY-2696", "PR-99"] {
        for previous_policy in [None, Some(true), Some(false)] {
            let dir = TempDir::new().unwrap();
            let path = verdict_path(dir.path(), id);
            let sha = "4444444444444444444444444444444444444444";
            let mut before = build_verdict_object(
                dir.path(),
                &path,
                Some("approved"),
                Some(sha),
                None,
                None,
                &[],
                "reviewer",
            )
            .unwrap();
            if let Some(policy) = previous_policy {
                before.insert(
                    ATTESTATION_KEY.into(),
                    serde_json::json!({"sha":sha,
                    "carry_eligible":policy}),
                );
            }
            write_verdict_object(&path, &before).unwrap();
            let incoming_policy = !previous_policy.unwrap_or(true);
            let mut after = build_verdict_object_with_policy(
                dir.path(),
                &path,
                Some("approved"),
                Some(sha),
                None,
                None,
                &[],
                "reviewer",
                Some(incoming_policy),
            )
            .unwrap();
            after.insert(
                ATTESTATION_KEY.into(),
                serde_json::json!({"sha":sha,
                "carry_eligible":incoming_policy}),
            );
            assert_eq!(after["rounds"].as_array().unwrap().len(), 1);
            assert_eq!(
                after["rounds"][0],
                serde_json::Value::Object(before.clone())
            );
            assert_eq!(
                record_outcome(Some(&before), &after),
                RecordOutcome::Recorded { round: 2 }
            );
            write_verdict_object(&path, &after).unwrap();
            let mut repeat = build_verdict_object_with_policy(
                dir.path(),
                &path,
                Some("approved"),
                Some(sha),
                None,
                None,
                &[],
                "reviewer",
                Some(incoming_policy),
            )
            .unwrap();
            repeat.insert(ATTESTATION_KEY.into(), after[ATTESTATION_KEY].clone());
            assert_eq!(repeat["rounds"].as_array().unwrap().len(), 2);
            assert_eq!(
                record_outcome(Some(&after), &repeat),
                RecordOutcome::Unchanged
            );
        }
    }
}

// trace:STORY-2696 | ai:codex
#[test]
fn story_2696_legacy_watcher_recording_key_defaults_eligible() {
    let key: RecordingKey = serde_json::from_value(serde_json::json!([
        "4444444444444444444444444444444444444444",
        "reviewer",
        "approved",
        []
    ]))
    .unwrap();
    assert!(key.4);
    let value = serde_json::to_value(&key).unwrap();
    assert_eq!(value[4], true);
}

// trace:STORY-2696 | ai:codex
#[test]
fn story_2696_four_policy_toggles_preserve_distinct_acts() {
    for id in ["STORY-2696", "PR-99"] {
        let dir = TempDir::new().unwrap();
        let path = verdict_path(dir.path(), id);
        let sha = "4444444444444444444444444444444444444444";
        let mut acts = Vec::new();
        for (index, eligible) in [false, true, false, true].into_iter().enumerate() {
            let mut current = build_verdict_object_with_policy(
                dir.path(),
                &path,
                Some("approved"),
                Some(sha),
                None,
                None,
                &[],
                "reviewer",
                Some(eligible),
            )
            .unwrap();
            current.insert(
                "recorded_at".into(),
                format!("2026-11-10T00:00:0{index}Z").into(),
            );
            current.insert(
                ATTESTATION_KEY.into(),
                serde_json::json!({
                    "sha":sha, "seat":"reviewer", "carry_eligible":eligible,
                    "receipt_id":format!("receipt-{index}")
                }),
            );
            let rounds = current
                .get("rounds")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            assert_eq!(rounds, acts, "{id}: displaced acts at toggle {index}");
            write_verdict_object(&path, &current).unwrap();
            let mut repeat = build_verdict_object_with_policy(
                dir.path(),
                &path,
                Some("approved"),
                Some(sha),
                None,
                None,
                &[],
                "reviewer",
                Some(eligible),
            )
            .unwrap();
            repeat.insert(ATTESTATION_KEY.into(), current[ATTESTATION_KEY].clone());
            assert_eq!(repeat["rounds"].as_array().unwrap().len(), index + 1);
            assert_eq!(
                record_outcome(Some(&current), &repeat),
                RecordOutcome::Unchanged
            );
            current.remove("rounds");
            acts.push(serde_json::Value::Object(current));
        }
    }
}

// BUG-2540: rework resolved every key in the store (thousands, each costing
// git subprocesses) and then kept the few bound to its spec. The scoped
// reader resolves only the keys it is handed, in key order, and the full
// listing is the scoped reader over every key.
// trace:BUG-2540 | ai:claude
#[test]
fn bug2540_active_verdicts_for_resolves_only_requested_keys() {
    let tmp = TempDir::new().unwrap();
    let body = |verdict: &str| {
        serde_json::json!({"verdict": verdict, "reviewed_sha": "a".repeat(40)}).to_string()
    };
    for (key, verdict) in [
        ("STORY-1", "approved"),
        ("STORY-2", "request-changes"),
        ("PR-5", "request-changes"),
    ] {
        let path = verdict_path(tmp.path(), key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_verdict_atomic(&path, &body(verdict)).unwrap();
    }
    let scoped = active_verdicts_for(tmp.path(), ["STORY-2".to_string(), "PR-5".to_string()]);
    let keys: Vec<&str> = scoped.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["PR-5", "STORY-2"]);
    assert!(scoped.iter().all(|(_, v)| v.kind.requires_changes()));
    assert!(active_verdicts_for(tmp.path(), ["STORY-404".to_string()]).is_empty());
    let all = list_active_verdicts(tmp.path());
    assert_eq!(all.len(), 3);
    assert_eq!(
        all,
        active_verdicts_for(tmp.path(), verdict_keys(tmp.path()))
    );
}
