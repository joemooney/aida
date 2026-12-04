use super::{req_for_test, resolve_rework_findings, rework_as, story_1429_fixture};
use aida_core::RequirementStatus;

// trace:TASK-3688 | ai:codex
#[test]
fn task_3688_queue_rework_refuses_other_track_before_reading_gate_ledger() {
    use crate::gate::ledger::checked::discovery_work_tests::{
        DIRECTORY_ENTRIES, LOSSY_READ_BYTES, READ_BYTES,
    };
    use crate::gate::ledger::project::KEY_DIRECTORY_SCANS;
    use crate::gate::ledger::{event, store, ChangeKey, GateSpec};
    use crate::gate::review_verdict::verdict_keys;
    let id = "BUG-26901";
    let mut req = req_for_test(id, RequirementStatus::Approved);
    req.tags.insert("track:integration".into());
    let (tmp, storage) = story_1429_fixture(vec![req]);
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        tmp.path(),
        "advisor",
        &[],
        &[("AIDA_TRACK", Some("main")), ("AIDA_CONTAINED", None)],
    );
    let root = tmp.path();
    let record = serde_json::json!({"verdict": "RequestChanges", "summary": "Retry with a fix"});
    let spec = GateSpec::with_key(id, None);
    let change = ChangeKey::pr(26901);
    let verdict = event::verdict_event(root, change, record.as_object().unwrap(), Some(&spec));
    store::append_one(root, verdict).unwrap();

    READ_BYTES.with(|n| n.set(0));
    LOSSY_READ_BYTES.with(|n| n.set(0));
    DIRECTORY_ENTRIES.with(|n| n.set(0));
    KEY_DIRECTORY_SCANS.with(|n| n.set(0));
    let err = rework_as(&storage, id, Some("retry"), false).unwrap_err();
    assert!(err.to_string().contains("reason=other-track:"), "{err:#}");
    let bytes_read = || READ_BYTES.with(|n| n.get()) + LOSSY_READ_BYTES.with(|n| n.get());
    assert_eq!(bytes_read(), 0);
    let directory_scans = || KEY_DIRECTORY_SCANS.with(|n| n.get());
    assert_eq!(directory_scans(), 0, "rework enumerated ledger directories");
    assert_eq!(DIRECTORY_ENTRIES.with(|n| n.get()), 0);
    // Listing verdict keys discovers the fixture without reading its payload.
    assert!(verdict_keys(root).contains(&change.as_key()));
    assert!(
        directory_scans() > 0,
        "key discovery did not scan the ledger"
    );
    assert_eq!(bytes_read(), 0);
    // The same review lookup reads the fixture when called directly.
    let _ = resolve_rework_findings(root, id, id, None);
    assert!(bytes_read() > 0, "review lookup did not read the fixture");
}
