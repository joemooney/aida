//! Tests of the review-verdict display helpers (STORY-1889, moved from
//! `review_verdict_tests.rs`).
// trace:STORY-1889 | ai:claude
use super::*;
use crate::gate::review_verdict::*;

use tempfile::TempDir;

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
fn parses_review_comment_metadata_for_rework() {
    let body = r#"{
        "verdict":"RequestChanges",
        "summary":"BUG-814 has two issues",
        "comment_url":"https://github.com/o/r/pull/1637#issuecomment-1",
        "findings":["BUG-814 prompt omits review findings", "silent no-change pass-through"]
    }"#;
    let v = parse_recorded_verdict(body).expect("verdict parses");
    assert_eq!(
        v.comment_url.as_deref(),
        Some("https://github.com/o/r/pull/1637#issuecomment-1")
    );
    assert_eq!(v.findings.len(), 2);

    let rendered = rework_findings_comment("BUG-814", "PR #1637", &v).expect("blocking verdict");
    assert!(rendered.contains("REVIEW FINDINGS TO ADDRESS (PR #1637)"));
    assert!(rendered.contains("1. BUG-814 prompt omits review findings"));
    assert!(rendered.contains("2. silent no-change pass-through"));
    assert!(rendered.contains("Review comment: https://github.com/o/r/pull/1637#issuecomment-1"));
    assert!(rendered.contains(
        "Contract: produce at least one commit, or punt explicitly naming the finding you dispute; never pass through silently with no changes."
    ));
}

#[test]
fn notice_line_is_one_readable_line() {
    let v = rc("RequestChanges", Some("e49317ecafe0deadbeef"));
    let line = verdict_notice_line(&v);
    assert!(line.starts_with("CHANGES REQUESTED"), "{line}");
    assert!(line.contains("e49317ecafe0"), "{line}");
    assert!(!line.contains('\n'), "{line}");
}

#[test]
fn notice_flags_a_verdict_without_a_reviewed_sha() {
    let line = verdict_notice_line(&rc("approved", None));
    assert!(line.contains("UNVERIFIABLE"), "{line}");
    assert!(line.contains("missing reviewed_sha"), "{line}");
}

// STORY-1391 criteria 2 and 3: the surviving-finding signal must REACH the
// rework prompt, and its wording is load-bearing. The spec exists because
// escalating firmness on an unimplementable requirement failed three times, so
// the text must say what to DO — establish implementability — and must not read
// as an implementer-performance complaint.
// trace:STORY-1391 | ai:claude
#[test]
fn the_rework_prompt_carries_surviving_findings_and_says_what_to_do() {
    let tmp = tempfile::tempdir().unwrap();
    for (sha, findings) in [
        ("aaa1111", vec!["share the marker constant", "add a test"]),
        ("bbb2222", vec!["share the marker constant"]),
    ] {
        record_verdict(
            tmp.path(),
            "PR-6",
            Some("RequestChanges"),
            Some(sha),
            Some("b"),
            None,
            &findings.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "reviewer",
        )
        .unwrap();
    }
    // M1 slice 2: the record lives on the gate ledger, not a legacy file.
    let body = current_verdict_body(tmp.path(), "PR-6", None).expect("a recorded verdict");
    let verdict = parse_recorded_verdict(&body).expect("verdict parses");

    // criterion 2: parse carries the signal, so every existing caller gets it
    assert_eq!(
        verdict.surviving_findings,
        vec!["share the marker constant".to_string()]
    );

    let prompt = rework_findings_comment("STORY-9", "PR #6", &verdict).expect("blocking verdict");
    assert!(
        prompt.contains("Survived the previous round"),
        "the signal must reach the implementer, not just the struct"
    );
    assert!(
        prompt.contains("share the marker constant"),
        "the surviving finding is named"
    );

    // criterion 3: says what to DO, and does not blame
    assert!(
        prompt.contains("AS WRITTEN"),
        "must direct at implementability, not at effort"
    );
    for blaming in ["again", "still", "failed to", "you did not"] {
        assert!(
            !prompt.to_lowercase().contains(blaming),
            "performance framing `{blaming}` produces the escalating firmness \
             this spec exists to prevent"
        );
    }
}

// A first round must produce no signal at all — a false survivor sends someone
// to rewrite a brief that was fine.
// trace:STORY-1391 | ai:claude
#[test]
fn a_first_round_rework_prompt_carries_no_survival_signal() {
    let tmp = tempfile::tempdir().unwrap();
    record_verdict(
        tmp.path(),
        "PR-7",
        Some("RequestChanges"),
        Some("aaa1111"),
        Some("b"),
        None,
        &["share the marker constant".to_string()],
        "reviewer",
    )
    .unwrap();
    let body = current_verdict_body(tmp.path(), "PR-7", None).expect("a recorded verdict");
    let verdict = parse_recorded_verdict(&body).expect("verdict parses");
    assert!(verdict.surviving_findings.is_empty());
    let prompt = rework_findings_comment("STORY-9", "PR #7", &verdict).expect("blocking verdict");
    assert!(!prompt.contains("Survived the previous round"));
}

#[test]
fn bug_1505_audit_classifies_every_observed_spelling() {
    for (raw, kind) in OBSERVED_SPELLINGS {
        let body = serde_json::json!({
            "verdict": raw, "summary": "s",
            "reviewed_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "recorded_by": "t",
        })
        .to_string();
        let (got_raw, got_kind, issues) = audit_verdict_body(&body);
        assert_eq!(got_raw, *raw);
        assert_eq!(got_kind, *kind);
        let canonical = kind.canonical() == Some(*raw);
        assert_eq!(issues.is_empty(), canonical, "{raw}: {issues:?}");
        if *kind == VerdictKind::Unknown {
            assert!(issues.iter().any(|i| i.contains("UNKNOWN")), "{issues:?}");
        }
    }
}

#[test]
fn bug_1505_audit_flags_legacy_keys_and_missing_sha_without_rewriting() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let legacy = r#"{"verdict":"Approved","summary":"s","reviewer":"x"}"#;
    let canonical =
        r#"{"verdict":"approved","summary":"s","reviewed_sha":"aaaaaaa","recorded_by":"t"}"#;
    std::fs::write(dir.join("PR-1.json"), legacy).unwrap();
    std::fs::write(dir.join("PR-2.json"), canonical).unwrap();
    let rows = audit_verdict_dir(tmp.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file, "PR-1.json");
    let joined = rows[0].issues.join("\n");
    assert!(joined.contains("not canonical"), "{joined}");
    assert!(joined.contains("legacy key `reviewer`"), "{joined}");
    assert!(joined.contains("no reviewed sha"), "{joined}");
    // Report-only: the file is byte-identical afterwards.
    assert_eq!(
        std::fs::read_to_string(dir.join("PR-1.json")).unwrap(),
        legacy
    );
}

/// BUG-2633: the incident verdict, a promotion review carrying two specs'
/// findings, as the BUG-2531 lane's rework pointer resolved it.
// trace:BUG-2633 | ai:claude
fn promotion_verdict(findings: &[&str]) -> RecordedVerdict {
    let mut v = rc("CHANGES REQUESTED", Some("935002c0aaaa"));
    v.reviewed_branch = Some("promote/integration-15".to_string());
    v.comment_url = Some("https://github.com/o/r/pull/4128#issuecomment-9".to_string());
    v.summary = Some("promotion 15 completion claims are wrong".to_string());
    v.findings = findings.iter().map(|f| f.to_string()).collect();
    v.surviving_findings = v.findings.clone();
    v
}

fn scoped_brief(tmp: &TempDir, v: &RecordedVerdict, files: &[&str]) -> String {
    let labels = vec!["BUG-2531".to_string()];
    let mut scope = lane_scope(tmp.path(), "PR-4128", &labels, v).expect("a promotion is foreign");
    scope.files.extend(files.iter().map(|f| f.to_string()));
    rework_findings_comment_scoped("BUG-2531", "PR #4128", v, Some(&scope)).expect("blocking")
}

fn assert_brief(brief: &str, has: &[&str], lacks: &[&str]) {
    for text in has {
        assert!(brief.contains(text), "{text:?} missing: {brief}");
    }
    for text in lacks {
        assert!(!brief.contains(text), "{text:?} leaked: {brief}");
    }
}

// trace:BUG-2633 | ai:claude
#[test]
fn bug_2633_promotion_verdict_brief_keeps_only_the_lanes_findings() {
    let tmp = TempDir::new().unwrap();
    let v = promotion_verdict(&[
        "bug-2531: the lease check reads a stale index",
        "BUG-2530: completion claim lacks a test",
        "BUG-25311 and vendor/src/lease.rs:9 are someone else's",
        "src/lease.rs:40 unwraps a missing lease",
    ]);
    let brief = scoped_brief(&tmp, &v, &["src/lease.rs"]);
    let has = [
        "REVIEW FINDINGS TO ADDRESS (BUG-2531):\nVerdict:",
        "\n1. bug-2531: the lease check reads a stale index",
        "\n2. src/lease.rs:40 unwraps a missing lease",
        "\n- src/lease.rs:40 unwraps a missing lease",
        "Work target: BUG-2531's own branch and pull request",
    ];
    let lacks = ["BUG-2530", "BUG-25311", "4128", "935002c", "promote/"];
    assert_brief(&brief, &has, &lacks);
}

// trace:BUG-2633 | ai:claude
#[test]
fn bug_2633_unattributable_promotion_findings_give_the_explicit_none_message() {
    let tmp = TempDir::new().unwrap();
    // Neither the findings nor the fallback summary cite the lane's spec.
    for findings in [&["BUG-2530: completion claim lacks a test"][..], &[]] {
        let brief = scoped_brief(&tmp, &promotion_verdict(findings), &[]);
        let has = [
            "Findings: none attributable to BUG-2531.",
            "Contract: no change is required by this brief",
        ];
        let lacks = [
            "BUG-2530",
            "4128",
            "completion claim",
            "at least one commit",
        ];
        assert_brief(&brief, &has, &lacks);
    }
}

// trace:BUG-2633 | ai:claude
#[test]
fn bug_2633_single_spec_verdict_brief_is_unchanged() {
    let tmp = TempDir::new().unwrap();
    let labels = vec!["BUG-2531".to_string()];
    let mut own = promotion_verdict(&["rename the helper", "BUG-2530 needs a test"]);
    own.reviewed_branch = Some("bug-2531-lease-check".to_string());
    assert!(lane_scope(tmp.path(), "PR-4100", &labels, &own).is_none());
    // A review recorded under the spec's own label is never filtered.
    let promoted = promotion_verdict(&["rename the helper"]);
    assert!(lane_scope(tmp.path(), "BUG-2531", &labels, &promoted).is_none());
    let brief = rework_findings_comment("BUG-2531", "PR #4100", &own).unwrap();
    let has = [
        "REVIEW FINDINGS TO ADDRESS (PR #4100):\nVerdict:",
        "Reviewed commit: 935002c",
        "Review comment: https://github.com/o/r/pull/4128#issuecomment-9",
        "\n1. rename the helper\n2. BUG-2530 needs a test",
        "\n- BUG-2530 needs a test",
        "Contract: produce at least one commit",
    ];
    assert_brief(&brief, &has, &["Work target"]);
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let mut cmd = std::process::Command::new("git");
    let out = cmd.current_dir(dir).args(id).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &std::path::Path, file: &str, subject: &str) {
    std::fs::write(dir.join(file), subject).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "--no-gpg-sign", "-m", subject]);
}

// Finding 2: a verdict with no branch is the lane's own only when a ref at
// the reviewed commit confirms it; a promotion ref or no evidence scopes it.
// trace:BUG-2633 | ai:claude
#[test]
fn bug_2633_branchless_verdict_is_scoped_unless_its_head_is_confirmed() {
    let tmp = TempDir::new().unwrap();
    let labels = vec!["BUG-2531".to_string()];
    let mut v = promotion_verdict(&["rename the helper"]);
    v.reviewed_branch = None;
    let scoped = |v: &RecordedVerdict| lane_scope(tmp.path(), "PR-4128", &labels, v).is_some();
    assert!(scoped(&v), "no repository confirms the head");
    git(tmp.path(), &["init", "-q", "-b", "bug-2531-work"]);
    commit(tmp.path(), "lease.rs", "fix lease (BUG-2531)");
    v.reviewed_sha = Some(git(tmp.path(), &["rev-parse", "HEAD"]));
    assert!(
        !scoped(&v),
        "the lane's own branch is at the reviewed commit"
    );
    git(tmp.path(), &["branch", "promote/integration-15"]);
    assert!(scoped(&v), "a promotion head is at the reviewed commit");
    v.reviewed_branch = Some("refs/remotes/origin/promote/integration-15".to_string());
    assert!(
        scoped(&v),
        "a remote-tracking promotion branch is a promotion"
    );
}

// Finding 3: a finding that sends the lane to a pull request, or that mixes
// another spec's instruction, is withheld even though it cites the spec.
// trace:BUG-2633 | ai:claude
#[test]
fn bug_2633_promotion_targeted_and_mixed_findings_are_withheld() {
    let tmp = TempDir::new().unwrap();
    let v = promotion_verdict(&[
        "BUG-2531 was incorrectly credited. Correct the completion list in PR #4128's body",
        "Fix BUG-2531's lease check and add the test BUG-2530 lacks",
        "BUG-2531: edit the promotion's changelog entry",
        "BUG-2531: the lease check reads a stale index",
    ]);
    let brief = scoped_brief(&tmp, &v, &[]);
    let has = [
        "\n1. BUG-2531: the lease check reads a stale index",
        "\nWithheld: 3 finding(s)",
    ];
    let lacks = ["4128", "BUG-2530", "completion list", "changelog", "\n2. "];
    assert_brief(&brief, &has, &lacks);
}

// Finding 4: only files of single-spec commits the reviewed head contains are
// the lane's, and a path is cited exactly.
// trace:BUG-2633 | ai:claude
#[test]
fn bug_2633_file_attribution_is_the_lanes_reviewed_contribution() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "promote/integration-15"]);
    commit(dir, "lease.rs", "fix lease (BUG-2531)");
    commit(dir, "squash.rs", "squash two specs (BUG-2531, BUG-2530)");
    let mut v = promotion_verdict(&[
        "lease.rs.bak:1 is a stray backup",
        "Lease.rs:2 differs only in case",
        "squash.rs:3 belongs to the squash",
        "promotion.rs:4 is on another ref",
        "lease.rs:40 unwraps a missing lease",
    ]);
    v.reviewed_sha = Some(git(dir, &["rev-parse", "HEAD"]));
    git(dir, &["checkout", "-q", "-b", "elsewhere"]);
    commit(dir, "promotion.rs", "mentions the spec (BUG-2531)");
    let brief = scoped_brief(&tmp, &v, &[]);
    let has = [
        "\n1. lease.rs:40 unwraps a missing lease",
        "\nWithheld: 4 finding(s)",
    ];
    assert_brief(
        &brief,
        &has,
        &[".bak", "Lease.rs", "squash", "promotion.rs", "\n2. "],
    );
}
