//! BUG-2629: `aida queue rework` spun for minutes on a 658-ledger store.
//! Resolving one spec's rework review must read that spec's ledgers, not
//! every change ledger in the store.
// trace:BUG-2629 | ai:claude

use super::work::{resolve_rework_review, ReworkReviewError};
use crate::gate::ledger::checked::discovery_work_tests::{LOSSY_READ_BYTES, READ_BYTES};
use crate::gate::ledger::{event, ledger_dir, project, store, ChangeKey, GateSpec};
use crate::gate::review_verdict::{self as rv, JsonObj, RecorderAttestation, ATTESTATION_KEY};
use crate::rework_direction::ReviewResult;
use std::path::{Path, PathBuf};

const HEAD: &str = "1111111111111111111111111111111111111111";

fn root() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    (tmp, root)
}

fn uncontained() -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)])
}

fn ts(secs: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(secs)).to_rfc3339()
}

/// A reviewer's recorded verdict, as the ledger's own tests build one.
fn record(verdict: &str, at: &str) -> JsonObj {
    let mut obj = JsonObj::new();
    for (k, v) in [
        ("verdict", verdict),
        ("reviewed_sha", HEAD),
        ("reviewed_branch", "work"),
        ("recorded_by", "reviewer"),
        ("recorded_at", at),
    ] {
        obj.insert(k.to_string(), serde_json::Value::String(v.to_string()));
    }
    let actor = RecorderAttestation {
        sha: HEAD.to_string(),
        seat: Some("reviewer".to_string()),
        grant_id: Some("g-1".to_string()),
        ..Default::default()
    };
    obj.insert(
        ATTESTATION_KEY.to_string(),
        serde_json::to_value(actor).unwrap(),
    );
    obj
}

const TARGET: &str = "BUG-9000";
const TARGET_PR: u64 = 5000;
const OTHER_SPECS: u64 = 600;

fn bytes_read() -> u64 {
    LOSSY_READ_BYTES.with(|n| n.get()) + READ_BYTES.with(|n| n.get())
}

fn reset_bytes() {
    LOSSY_READ_BYTES.with(|n| n.set(0));
    READ_BYTES.with(|n| n.set(0));
}

/// 1200 change ledgers bound to 600 unrelated specs, each holding one
/// review, and one change bound to [`TARGET`] holding its refusal. One
/// unpadded review per ledger keeps the fixture inside the CI test-time
/// budget; the scaling claim needs the ledger count, not their size.
fn fixture(root: &Path) {
    for k in 0..OTHER_SPECS {
        let spec = GateSpec::with_key(&format!("STORY-{}", 100 + k), None);
        for n in [2 * k + 1, 2 * k + 2] {
            store::append_one(
                root,
                event::verdict_event(
                    root,
                    ChangeKey::pr(n),
                    &record("approved", &ts(0)),
                    Some(&spec),
                ),
            )
            .unwrap();
        }
    }
    let spec = GateSpec::with_key(TARGET, None);
    let mut rec = record("request_changes", &ts(5));
    rec.insert(
        "findings".into(),
        serde_json::json!(["the target's own finding"]),
    );
    store::append_one(
        root,
        event::verdict_event(root, ChangeKey::pr(TARGET_PR), &rec, Some(&spec)),
    )
    .unwrap();
}

/// AC1: review resolution takes under 10 seconds on the synthetic fixture.
/// AC3: with 1200 unrelated ledgers, bytes read stay bounded by the target
/// ledger's size and a fixed overhead.
/// AC2 requires a separate test of the rework command's other-track refusal
/// before ledger discovery. This test calls review resolution directly.
// trace:TASK-b6b1278890774ef993d2ebc327862470-1723 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-393.ac56b111 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-393.ac915e51 | ai:claude
#[test]
fn bug_2629_rework_review_reads_only_the_specs_ledgers() {
    let (_tmp, root) = root();
    let _env = uncontained();
    let started = std::time::Instant::now();
    fixture(&root);
    eprintln!("BUG-2629: fixture built in {:?}", started.elapsed());
    let store_bytes: u64 = std::fs::read_dir(ledger_dir(&root))
        .unwrap()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum();
    let target_bytes = std::fs::metadata(store::ledger_file(&root, ChangeKey::pr(TARGET_PR)))
        .unwrap()
        .len();
    reset_bytes();
    let started = std::time::Instant::now();
    let block = crate::queue_cmd::rework_findings_block_for_spec(&root, TARGET, TARGET);
    let elapsed = started.elapsed();
    let read = bytes_read();
    eprintln!(
        "BUG-2629: {read} bytes read of a {store_bytes}-byte store (target ledger {target_bytes}) in {elapsed:?}"
    );
    let block = block.expect("the target's refusal is the rework's findings");
    assert!(block.contains("the target's own finding"), "{block}");
    assert!(
        read <= 64 * target_bytes + 64 * 1024,
        "rework review read {read} bytes of a {store_bytes}-byte store for one spec"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "rework review took {elapsed:?}"
    );

    // The pre-fix hot loop: the binding test over every key in the store.
    // It accepts exactly the target's change, which the candidate listing
    // names, and costs a read of the whole store.
    let labels = vec![TARGET.to_string()];
    reset_bytes();
    let started = std::time::Instant::now();
    let bound: Vec<String> = crate::gate::review_verdict::verdict_keys(&root)
        .into_iter()
        .filter(|key| crate::queue_cmd::change_verdict_bound_to(&root, key, &labels))
        .collect();
    eprintln!(
        "BUG-2629: store-wide binding test read {} bytes in {:?}",
        bytes_read(),
        started.elapsed()
    );
    assert_eq!(bound, [format!("PR-{TARGET_PR}")]);
    assert!(bytes_read() >= store_bytes / 2);
    let candidates = project::spec_change_keys(&root, TARGET).unwrap();
    assert!(
        bound.iter().all(|key| candidates.contains(key)),
        "{candidates:?}"
    );
}

/// A change whose binding and by-spec hint were deleted, leaving the
/// bindings directory behind (the deletion's marker), is still found: the
/// candidate listing falls back to a full read of the store.
// trace:BUG-2629 | ai:claude
#[test]
fn bug_2629_lost_binding_still_names_the_change() {
    let (_tmp, root) = root();
    let _env = uncontained();
    let spec = GateSpec::with_key(TARGET, None);
    let rec = record("request_changes", &ts(1));
    store::append_one(
        &root,
        event::verdict_event(&root, ChangeKey::pr(TARGET_PR), &rec, Some(&spec)),
    )
    .unwrap();
    let bindings = ledger_dir(&root).join("bindings").join(TARGET);
    {
        for entry in std::fs::read_dir(&bindings).unwrap().flatten() {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    let hint = ledger_dir(&root)
        .join("by-spec")
        .join(format!("{TARGET}.json"));
    assert!(hint.is_file() && bindings.is_dir());
    std::fs::remove_file(hint).unwrap();
    let candidates = project::spec_change_keys(&root, TARGET).unwrap();
    assert!(
        candidates.contains(&format!("PR-{TARGET_PR}")),
        "{candidates:?}"
    );
}

// trace:TASK-3683 | ai:codex
#[test]
fn task_3683_rework_finds_pr_when_candidate_discovery_refuses() {
    let (_tmp, root) = root();
    let _env = uncontained();
    let spec = GateSpec::with_key(TARGET, None);
    let mut rec = record("request_changes", &ts(0));
    rec.insert("mode".into(), project::PHASE3_MODE.into());
    let event = event::verdict_event(&root, ChangeKey::pr(1), &rec, Some(&spec));
    store::append_one(&root, event).unwrap();
    assert_eq!(project::spec_change_keys(&root, TARGET).unwrap(), ["PR-1"]);
    let bindings = ledger_dir(&root).join("bindings").join(TARGET);
    std::fs::remove_dir_all(&bindings).unwrap();
    std::fs::write(bindings, "invalid binding directory").unwrap();
    std::fs::remove_file(ledger_dir(&root).join(format!("by-spec/{TARGET}.json"))).unwrap();
    assert_eq!(project::spec_change_keys(&root, TARGET), None);
    let review = crate::queue_cmd::resolve_rework_review(&root, TARGET, TARGET, None).unwrap();
    assert!(review.findings().is_some_and(|s| s.contains("(PR #1)")));
}

fn append_rework_review(root: &Path, change: ChangeKey, record: &JsonObj) {
    let spec = GateSpec::with_key(TARGET, None);
    store::append_one(
        root,
        event::verdict_event(root, change, record, Some(&spec)),
    )
    .unwrap();
}

fn break_ownership_discovery(root: &Path) {
    std::fs::remove_file(ledger_dir(root).join(crate::gate::ledger::bindings::MARKER_FILE))
        .unwrap();
    assert_eq!(project::spec_change_keys(root, TARGET), None);
}

// trace:BUG-2646 | ai:codex
#[test]
fn bug_2646_rework_refuses_wait_beside_unverified_approval() {
    rework_refuses_wait_beside_unverified_approval(false);
}

// trace:BUG-2646 | ai:codex
#[test]
fn bug_2646_rework_refuses_bound_wait_without_index() {
    rework_refuses_wait_beside_unverified_approval(true);
}

fn rework_refuses_wait_beside_unverified_approval(remove_hint: bool) {
    let (_tmp, root) = root();
    let _env = uncontained();
    let change = ChangeKey::pr(TARGET_PR);
    let wait = record("waiting", &ts(0));
    append_rework_review(&root, change, &wait);
    let mut approval = record("approved", &ts(1));
    append_rework_review(&root, change, &approval);
    approval.insert("mode".into(), project::PHASE3_MODE.into());
    append_rework_review(&root, ChangeKey::pr(TARGET_PR + 1), &approval);
    let current = project::newest_verdict_event(&root, &change.as_key()).unwrap();
    assert_eq!(current.verdict_record(), Some(&wait));

    break_ownership_discovery(&root);
    if remove_hint {
        std::fs::remove_file(ledger_dir(&root).join(format!("by-spec/{TARGET}.json"))).unwrap();
    }
    let result = resolve_rework_review(&root, TARGET, "BUG-9001", None);
    assert!(matches!(result.unwrap_err(), ReworkReviewError::Waiting(_)));
}

// trace:BUG-2646 | ai:codex
#[test]
fn bug_2646_rework_does_not_revive_closed_ledger_wait() {
    let (_tmp, root) = root();
    let _env = uncontained();
    let change = ChangeKey::pr(TARGET_PR);
    let key = change.as_key();
    append_rework_review(&root, change, &record("waiting", &ts(0)));
    let source = rv::current_verdict(&root, &key).unwrap();
    assert!(rv::close_terminal_wait(&root, &key, change, &source).unwrap());
    let closed = rv::current_verdict(&root, &key).unwrap();
    assert!(rv::parse_recorded_verdict(&closed.body)
        .unwrap()
        .is_closed());

    break_ownership_discovery(&root);
    let result = resolve_rework_review(&root, TARGET, "BUG-9001", None);
    assert_eq!(result.unwrap(), ReviewResult::Unavailable);
}

// trace:BUG-2646 | ai:codex
#[test]
fn bug_2646_rework_does_not_revive_wait_closed_on_degraded_duplicate() {
    let (_tmp, root) = root();
    let _env = uncontained();
    let change = ChangeKey::pr(TARGET_PR);
    let key = change.as_key();
    let mut wait = record("waiting", &ts(0));
    wait.insert("release_grant".into(), serde_json::json!({}));
    append_rework_review(&root, change, &wait);
    wait.remove("release_grant");
    wait.insert("mode".into(), project::PHASE3_MODE.into());
    append_rework_review(&root, change, &wait);

    break_ownership_discovery(&root);
    let source = rv::current_verdict(&root, &key).unwrap();
    assert_eq!(serde_json::from_str::<JsonObj>(&source.body).unwrap(), wait);
    assert!(rv::close_terminal_wait(&root, &key, change, &source).unwrap());
    let closed = rv::current_verdict(&root, &key).unwrap();
    assert!(rv::parse_recorded_verdict(&closed.body)
        .unwrap()
        .is_closed());
    let result = resolve_rework_review(&root, TARGET, "BUG-9001", None);
    assert_eq!(result.unwrap(), ReviewResult::Unavailable);
}
