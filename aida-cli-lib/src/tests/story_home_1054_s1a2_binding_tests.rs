//! STORY-HOME-1054 S1a-2: a supervised Antigravity generation binds its
//! conversation once; the handoff writer and the supervisor read it.
// trace:STORY-4089 | ai:claude

use super::*;
use crate::seat_rotation::{write_handoff_by, HandoffWriter};

const PRE_INVOCATION: &str = include_str!("fixtures/story_home_1054/agy-hook-PreInvocation.json");
const BOUND: &str = "966fe5a3-3e60-4e79-9ab6-77be144878a2";
const OTHER: &str = "0123abcd-0000-4000-8000-000000000000";
const SEAT: &str = "advisor";
// trace:STORY-4089 | ai:codex
const RUN: uuid::Uuid = uuid::Uuid::from_u128(1);
const HANDLE: &str = "agy-advisor-01";

fn hook(generation: Option<u64>) -> HandoffWriter {
    HandoffWriter {
        handle: Some(HANDLE.into()),
        native_session_id: None,
        generation,
        final_: false,
        snapshot_owner: None,
        rotation_run: Some(RUN),
    }
}

fn payload(id: &str) -> String {
    PRE_INVOCATION.replace(BOUND, id)
}

/// The handoff the agy tool shell writes: its id is the binding, only.
fn handoff(root: &Path, generation: u64, spawned_at: DateTime<Utc>) -> RotationDecision {
    let mut writer = hook(Some(generation));
    writer.native_session_id = bound_conversation(root, SEAT, HANDLE, generation, Some(RUN));
    let now = spawned_at + chrono::Duration::minutes(5);
    write_handoff_by(root, SEAT, "carry on", now, &writer).unwrap();
    // The supervisor reads the same binding at decision time.
    let bound = bound_conversation(root, SEAT, HANDLE, generation, Some(RUN));
    let run = GenerationRun {
        seat: SEAT,
        handle: HANDLE,
        native_session_id: bound.as_deref(),
        spawned_at,
    };
    let records = read_handoff_log(root, SEAT);
    let exited = now + chrono::Duration::seconds(1);
    let decision = bound_rotation_decision(&run, exited, &records, &[], &RotationPolicy::default());
    let last = records.last().unwrap();
    assert_eq!(
        last.native_session_id,
        run.native_session_id.map(str::to_string)
    );
    decision
}

#[test]
fn story_home_1054_s1a2_bound_generation_handoff_relaunches() {
    let root = tempfile::tempdir().unwrap();
    bind_hook_conversation(root.path(), SEAT, PRE_INVOCATION, &hook(Some(1))).unwrap();
    assert_eq!(
        bound_conversation(root.path(), SEAT, HANDLE, 1, Some(RUN)).as_deref(),
        Some(BOUND)
    );
    let decision = handoff(root.path(), 1, Utc::now() - chrono::Duration::hours(1));
    assert!(
        matches!(decision, RotationDecision::Relaunch { .. }),
        "{decision:?}"
    );
}

#[test]
fn story_home_1054_s1a2_rebinding_a_generation_is_refused() {
    let root = tempfile::tempdir().unwrap();
    bind_hook_conversation(root.path(), SEAT, PRE_INVOCATION, &hook(Some(1))).unwrap();
    // The same conversation's later hooks are no rebind.
    bind_hook_conversation(root.path(), SEAT, PRE_INVOCATION, &hook(Some(1))).unwrap();
    let refused = bind_hook_conversation(root.path(), SEAT, &payload(OTHER), &hook(Some(1)))
        .unwrap_err()
        .to_string();
    assert!(refused.contains("refused to rebind"), "{refused}");
    assert_eq!(
        bound_conversation(root.path(), SEAT, HANDLE, 1, Some(RUN)).as_deref(),
        Some(BOUND)
    );
}

// trace:STORY-4089 | ai:codex
#[test]
fn story_4089_refusal_rejects_a_symlinked_parent_and_hardlinked_log() {
    let root = tempfile::tempdir().unwrap();
    let foreign = tempfile::tempdir().unwrap();
    bind_hook_conversation(foreign.path(), SEAT, PRE_INVOCATION, &hook(Some(1))).unwrap();
    let path = foreign.path().join(".aida/handoff/advisor");
    let log = path.join("binding-refusals.jsonl");
    std::os::unix::fs::symlink(foreign.path().join(".aida"), root.path().join(".aida")).unwrap();
    let reply = payload(OTHER);
    assert!(bind_hook_conversation(root.path(), SEAT, &reply, &hook(Some(1))).is_err());
    assert!(!log.exists());

    let protected = root.path().join("protected");
    std::fs::write(&protected, "no changes").unwrap();
    std::fs::hard_link(&protected, &log).unwrap();
    let error = bind_hook_conversation(foreign.path(), SEAT, &reply, &hook(Some(1))).unwrap_err();
    // A log failure must retain the rebind refusal as the primary error.
    assert!(error
        .to_string()
        .contains(&format!("to conversation {OTHER}")));
    assert!(format!("{error:#}").contains("singly linked regular file"));
    assert_eq!(std::fs::read_to_string(protected).unwrap(), "no changes");
}

// trace:STORY-4089 | ai:codex
#[test]
fn story_4089_refusals_preserve_handoffs_and_isolate_torn_rows() {
    let root = tempfile::tempdir().unwrap();
    bind_hook_conversation(root.path(), SEAT, PRE_INVOCATION, &hook(Some(1))).unwrap();
    let dir = root.path().join(".aida/handoff/advisor");
    let mut writer = hook(Some(1));
    writer.native_session_id = Some(BOUND.into());
    let now = Utc::now();
    write_handoff_by(root.path(), SEAT, "first", now, &writer).unwrap();
    let log = dir.join("binding-refusals.jsonl");
    let torn = format!("{{\"message\":\"{}", "x".repeat(1024 * 1024));
    std::fs::write(&log, torn).unwrap();
    bind_hook_conversation(root.path(), SEAT, &payload(OTHER), &writer).unwrap_err();
    let content = std::fs::read_to_string(log).unwrap();
    let row: serde_json::Value = serde_json::from_str(content.lines().last().unwrap()).unwrap();
    assert_eq!(row["event"], "binding-refused");
    assert_eq!(read_handoff_log(root.path(), SEAT).len(), 1);

    // An older CLI might have left a partial refusal in the handoff log.
    let mut handoffs = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("log.jsonl"))
        .unwrap();
    handoffs.write_all(b"{\"event\":\"binding-ref").unwrap();
    write_handoff_by(
        root.path(),
        SEAT,
        "second",
        now + chrono::Duration::minutes(1),
        &writer,
    )
    .unwrap();
    assert_eq!(read_handoff_log(root.path(), SEAT).len(), 2);
}

#[test]
fn story_home_1054_s1a2_no_binding_exits_never_a_timestamp_match() {
    let root = tempfile::tempdir().unwrap();
    // Unsupervised and unsafe hooks bind nothing.
    bind_hook_conversation(root.path(), SEAT, PRE_INVOCATION, &hook(None)).unwrap();
    assert!(bind_hook_conversation(root.path(), SEAT, &payload("../x"), &hook(Some(1))).is_err());
    let spawned_at = Utc::now() - chrono::Duration::hours(1);
    assert_eq!(handoff(root.path(), 1, spawned_at), RotationDecision::Exit);
    // The same records would relaunch on a timestamp match.
    let run = GenerationRun {
        seat: SEAT,
        handle: HANDLE,
        native_session_id: None,
        spawned_at,
    };
    let records = read_handoff_log(root.path(), SEAT);
    let later = spawned_at + chrono::Duration::minutes(10);
    assert!(matches!(
        rotation_decision(&run, later, &records, &[], &RotationPolicy::default()),
        RotationDecision::Relaunch { .. }
    ));
}

#[test]
fn story_home_1054_s1a2_another_generation_cannot_read_or_write_the_binding() {
    let root = tempfile::tempdir().unwrap();
    bind_hook_conversation(root.path(), SEAT, PRE_INVOCATION, &hook(Some(1))).unwrap();
    assert_eq!(
        bound_conversation(root.path(), SEAT, HANDLE, 2, Some(RUN)),
        None
    );
    bind_hook_conversation(root.path(), SEAT, &payload(OTHER), &hook(Some(2))).unwrap();
    assert_eq!(
        bound_conversation(root.path(), SEAT, HANDLE, 1, Some(RUN)).as_deref(),
        Some(BOUND)
    );
    assert_eq!(
        bound_conversation(root.path(), SEAT, HANDLE, 2, Some(RUN)).as_deref(),
        Some(OTHER)
    );
    // The supervisor clears only the generation it is about to spawn.
    clear_binding(root.path(), SEAT, HANDLE, 2, RUN);
    assert_eq!(
        bound_conversation(root.path(), SEAT, HANDLE, 2, Some(RUN)),
        None
    );
    assert!(bound_conversation(root.path(), SEAT, HANDLE, 1, Some(RUN)).is_some());
}
