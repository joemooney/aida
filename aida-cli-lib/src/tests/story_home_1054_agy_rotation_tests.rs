// Antigravity seat rotation: transcript shape, hook payload normalisation,
// the strict conversation id check and the transcript confinement. Fixtures
// are the S1.0 probe's real output, redacted (spec comment, 2026-12-12 21:25).
// trace:STORY-HOME-1054 | ai:claude
use super::*;
use crate::seat_rotation::{last_context_tokens, transcript_path_from_payload, HandoffWriter};
use serde_json::Value;

const TRANSCRIPT: &str = include_str!("fixtures/story_home_1054/agy-transcript.jsonl");
const STOP: &str = include_str!("fixtures/story_home_1054/agy-hook-Stop.json");
const PRE: &str = include_str!("fixtures/story_home_1054/agy-hook-PreInvocation.json");
const START: &str = include_str!("fixtures/story_home_1054/agy-hook-SessionStart.json");
const ID: &str = "966fe5a3-3e60-4e79-9ab6-77be144878a2";
/// The redacted home the fixtures' paths name.
const FIXTURE_HOME: &str = "/home/user";

fn payload(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap()
}

/// A home holding the fixture transcript where Antigravity writes it.
fn home_with_transcript() -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let logs = home
        .path()
        .join(BRAIN_DIR)
        .join(ID)
        .join(".system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let transcript = logs.join("transcript_full.jsonl");
    std::fs::write(&transcript, TRANSCRIPT).unwrap();
    (home, transcript)
}

/// A payload `normalise_hook_payload` refused stays without the keys
/// rotation reads, so no session key and no transcript is ever used.
fn assert_unused(value: &Value, original: &Value) {
    assert_eq!(value, original);
    assert!(value.get("session_id").is_none());
    assert!(value.get("transcript_path").is_none());
}

#[test]
fn story_home_1054_agy_transcript_context_is_input_plus_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript.jsonl");
    std::fs::write(&path, TRANSCRIPT).unwrap();
    // The latest PLANNER_RESPONSE: input 2432 excludes the 7724 cache reads.
    assert_eq!(last_context_tokens(&path), Some(2432 + 7724));
}

#[test]
fn story_home_1054_agy_stop_payload_normalises() {
    let mut value = payload(STOP);
    let normalised = normalise_hook_payload(&mut value, Some(std::path::Path::new(FIXTURE_HOME)));
    assert_eq!(normalised, Ok(true));
    assert_eq!(value["session_id"], ID);
    assert_eq!(value["hook_event_name"], "Stop");
    assert_eq!(
        value["transcript_path"],
        format!("{FIXTURE_HOME}/.gemini/antigravity-cli/brain/{ID}/.system_generated/logs/transcript_full.jsonl")
    );

    let mut start = payload(START);
    let home = std::path::Path::new(FIXTURE_HOME);
    assert_eq!(normalise_hook_payload(&mut start, Some(home)), Ok(true));
    assert_eq!(
        (&start["session_id"], &start["hook_event_name"]),
        (&Value::from(ID), &Value::from("SessionStart"))
    );

    // End to end: the normalised payload leads to the real transcript's size.
    let (home, transcript) = home_with_transcript();
    let mut value = payload(PRE);
    value["transcriptPath"] = Value::String(transcript.to_string_lossy().into_owned());
    assert_eq!(
        normalise_hook_payload(&mut value, Some(home.path())),
        Ok(true)
    );
    assert_eq!(value["hook_event_name"], "PreInvocation");
    let path = transcript_path_from_payload(&value.to_string()).unwrap();
    assert_eq!(last_context_tokens(&path), Some(10_156));

    // Without transcriptPath the path is derived from the checked id.
    value = payload(PRE);
    value.as_object_mut().unwrap().remove("transcriptPath");
    assert_eq!(
        normalise_hook_payload(&mut value, Some(home.path())),
        Ok(true)
    );
    assert_eq!(
        value["transcript_path"],
        transcript.canonicalize().unwrap().to_str().unwrap()
    );

    // A Claude or Codex payload is left alone.
    let mut claude = serde_json::json!({"session_id": "s", "conversationId": "../x"});
    let original = claude.clone();
    assert_eq!(normalise_hook_payload(&mut claude, None), Ok(false));
    assert_eq!(claude, original);
}

fn refused_ids(ids: &[&str]) {
    let (home, _) = home_with_transcript();
    for id in ids {
        for with_path in [true, false] {
            let mut value = payload(STOP);
            value["conversationId"] = Value::String((*id).into());
            if !with_path {
                value.as_object_mut().unwrap().remove("transcriptPath");
            }
            let original = value.clone();
            let reason = normalise_hook_payload(&mut value, Some(home.path())).unwrap_err();
            // Refused by the id check itself, before any path is built.
            assert!(
                reason.contains("conversation id is not a plain id"),
                "{id}: {reason}"
            );
            assert!(!reason.contains('\n'));
            assert_unused(&value, &original);
        }
    }
    // Nothing rotates: the hook turn records no state for the session.
    let (root, writer) = (tempfile::tempdir().unwrap(), rotation_writer());
    let mut value = payload(PRE);
    value["conversationId"] = Value::String(ids[0].into());
    let _ = normalise_hook_payload(&mut value, Some(home.path()));
    crate::agent_rotation::hook_turn(root.path(), "advisor", &value.to_string(), true, &writer)
        .unwrap();
    assert!(!root.path().join(".aida/handoff/advisor").exists());
}

fn rotation_writer() -> HandoffWriter {
    HandoffWriter {
        handle: Some("antigravity-advisor-1".into()),
        native_session_id: None,
        generation: Some(1),
        final_: false,
        snapshot_owner: None,
    }
}

#[test]
fn story_home_1054_conversation_id_with_dotdot_refused() {
    refused_ids(&["..", "../../etc", "966fe5a3-..-x", ""]);
    assert_eq!(checked_conversation_id(ID), Ok(ID));
    assert!(checked_conversation_id(&"a".repeat(65)).is_err());
}

#[test]
fn story_home_1054_conversation_id_with_separator_refused() {
    refused_ids(&["a/b", "/etc", "966fe5a3\\x", "966fe5a3 x", "96%2f"]);
}

#[test]
fn story_home_1054_conversation_id_checked_hook_turn_arms_rotation() {
    let (home, transcript) = home_with_transcript();
    let root = tempfile::tempdir().unwrap();
    let mut value = payload(PRE);
    value["transcriptPath"] = Value::String(transcript.to_string_lossy().into_owned());
    assert_eq!(
        normalise_hook_payload(&mut value, Some(home.path())),
        Ok(true)
    );
    crate::agent_rotation::hook_turn(
        root.path(),
        "advisor",
        &value.to_string(),
        true,
        &rotation_writer(),
    )
    .unwrap();
    let state = root
        .path()
        .join(".aida/handoff/advisor/.rotation-antigravity-advisor-1-1.json");
    let state: Value = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    assert_eq!(state["session"], ID);
}

#[test]
fn story_home_1054_transcript_outside_brain_dir_not_read() {
    let (home, transcript) = home_with_transcript();
    let brain = home.path().join(BRAIN_DIR);
    let outside = home.path().join("outside.jsonl");
    std::fs::write(&outside, TRANSCRIPT).unwrap();
    let other = brain.join("0000-1111/.system_generated/logs");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("transcript_full.jsonl"), TRANSCRIPT).unwrap();
    let linked = brain.join(ID).join("linked.jsonl");
    std::os::unix::fs::symlink(&outside, &linked).unwrap();
    for path in [
        Value::String(outside.to_string_lossy().into_owned()),
        Value::String(
            other
                .join("transcript_full.jsonl")
                .to_string_lossy()
                .into_owned(),
        ),
        Value::String(format!("{}/{ID}/../0000-1111/x.jsonl", brain.display())),
        // A sibling whose name merely starts with the id.
        Value::String(format!("{}/{ID}0/x.jsonl", brain.display())),
        Value::String(format!("{ID}/.system_generated/logs/transcript_full.jsonl")),
        Value::String(linked.to_string_lossy().into_owned()),
        Value::String("/etc/passwd".into()),
        Value::from(7),
    ] {
        let mut value = payload(STOP);
        value["transcriptPath"] = path.clone();
        let original = value.clone();
        let reason = normalise_hook_payload(&mut value, Some(home.path())).unwrap_err();
        assert!(
            reason.contains("outside its conversation directory"),
            "{path}: {reason}"
        );
        assert_unused(&value, &original);
        assert_eq!(transcript_path_from_payload(&value.to_string()), None);
    }
    // No home: nothing is derived or read.
    let mut value = payload(STOP);
    let original = value.clone();
    assert!(normalise_hook_payload(&mut value, None).is_err());
    assert_unused(&value, &original);
    // The conversation's own transcript is read.
    let mut value = payload(STOP);
    value["transcriptPath"] = Value::String(transcript.to_string_lossy().into_owned());
    assert_eq!(
        normalise_hook_payload(&mut value, Some(home.path())),
        Ok(true)
    );
}

#[test]
fn story_home_1054_rotate_not_in_agy_ignore_table() {
    use aida_core::vendors::LaunchVendor;
    let options = crate::agent_launch::AgentNewOptions {
        rotate: true,
        model: Some("m".into()),
        permission_mode: Some("p".into()),
        ..Default::default()
    };
    let ignored = crate::vendors::ignored_flags(LaunchVendor::Agy, &options);
    assert!(!ignored.contains(&"--rotate"), "{ignored:?}");
    assert_eq!(ignored, ["--permission-mode", "--model"]);
    assert_eq!(
        crate::vendors::ignored_flags(LaunchVendor::Codex, &options),
        ["--permission-mode"]
    );
    assert!(crate::vendors::ignored_flags(LaunchVendor::Claude, &options).is_empty());
    for vendor in [LaunchVendor::Claude, LaunchVendor::Codex, LaunchVendor::Agy] {
        assert!(crate::agent_rotation::rotation_supported(vendor.as_str()));
    }
    assert!(!crate::agent_rotation::rotation_supported("gemini"));
}
