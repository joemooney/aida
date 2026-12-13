//! STORY-HOME-1054 S1a-1: the rotation relay takes its vendor from the hook
//! line and refuses mixed or malformed Antigravity payloads.
// trace:STORY-HOME-1054 | ai:claude

use super::{
    checked_conversation_id, refusal_line, rotation_gate, rotation_only_event, RelayClient,
};
use aida_core::vendors::LaunchVendor;
use serde_json::{json, Value};

const SESSION_START: &str = include_str!("fixtures/story_home_1054/agy-hook-SessionStart.json");
const PRE_INVOCATION: &str = include_str!("fixtures/story_home_1054/agy-hook-PreInvocation.json");
const STOP: &str = include_str!("fixtures/story_home_1054/agy-hook-Stop.json");
const AGY: Option<RelayClient> = Some(RelayClient(LaunchVendor::Agy));

fn with(fixture: &str, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> String {
    let mut value: Value = serde_json::from_str(fixture).unwrap();
    edit(value.as_object_mut().unwrap());
    value.to_string()
}

#[test]
fn story_home_1054_s1a1_real_agy_payloads_pass_on_client_agy() {
    for fixture in [SESSION_START, PRE_INVOCATION, STOP] {
        assert_eq!(rotation_gate(AGY, fixture), Ok(()));
    }
}

#[test]
fn story_home_1054_s1a1_mixed_payload_on_client_agy_does_no_rotation_work() {
    for key in ["session_id", "transcript_path", "hook_event_name"] {
        let mixed = with(PRE_INVOCATION, |o| {
            o.insert(key.into(), json!("966fe5a3-3e60-4e79-9ab6-77be144878a2"));
        });
        let refused = rotation_gate(AGY, &mixed).unwrap_err();
        assert!(refused.contains("snake_case"), "{key}: {refused}");
    }
}

#[test]
fn story_home_1054_s1a1_snake_only_payload_on_client_agy_does_no_rotation_work() {
    let claude_shaped = json!({
        "session_id": "966fe5a3-3e60-4e79-9ab6-77be144878a2",
        "transcript_path": "/home/user/.claude/projects/p/s.jsonl",
        "hook_event_name": "UserPromptSubmit",
    })
    .to_string();
    assert!(rotation_gate(AGY, &claude_shaped).is_err());
}

#[test]
fn story_home_1054_s1a1_bad_conversation_id_on_client_agy_does_no_rotation_work() {
    for bad in [
        json!("../../etc"),
        json!("a/b"),
        json!(""),
        json!("a".repeat(65)),
        json!(7),
    ] {
        let payload = with(STOP, |o| {
            o.insert("conversationId".into(), bad.clone());
        });
        assert!(rotation_gate(AGY, &payload).is_err(), "{bad}");
    }
    let missing = with(STOP, |o| {
        o.remove("conversationId");
    });
    assert!(rotation_gate(AGY, &missing).is_err());
    for not_object in ["", "not json", "[]"] {
        assert!(rotation_gate(AGY, not_object).is_err(), "{not_object:?}");
    }
    assert!(checked_conversation_id("966fe5a3-3e60-4e79-9ab6-77be144878a2").is_ok());
    assert!(checked_conversation_id(&"a".repeat(65)).is_err());
}

#[test]
fn story_home_1054_s1a1_agy_payload_without_client_is_an_old_install() {
    let mixed = with(SESSION_START, |o| {
        o.insert("session_id".into(), json!("s"));
    });
    for payload in [SESSION_START, PRE_INVOCATION, STOP, mixed.as_str()] {
        let gate = rotation_gate(None, payload);
        let line = gate.as_ref().unwrap_err();
        assert!(line.starts_with("Seat rotation: off: "), "{line}");
        assert!(!line.contains('\n'), "one line: {line}");
        assert!(line.contains("aida init --agent antigravity"), "{line}");
        assert_eq!(refusal_line(&gate, true), Some(line.as_str()));
        assert_eq!(refusal_line(&gate, false), None);
    }
}

#[test]
fn story_home_1054_s1a1_unsupervised_agy_sessions_get_no_rotation_text() {
    let bad_id = with(PRE_INVOCATION, |o| {
        o.insert("conversationId".into(), json!("../x"));
    });
    for (client, payload) in [
        (AGY, SESSION_START),
        (AGY, PRE_INVOCATION),
        (AGY, STOP),
        (AGY, bad_id.as_str()),
        (None, SESSION_START),
        (None, PRE_INVOCATION),
    ] {
        assert_eq!(refusal_line(&rotation_gate(client, payload), false), None);
    }
}

#[test]
fn story_home_1054_s1a1_claude_and_codex_relays_keep_their_path() {
    let claude = json!({
        "session_id": "abc",
        "transcript_path": "/home/user/.claude/projects/p/abc.jsonl",
        "hook_event_name": "UserPromptSubmit",
    })
    .to_string();
    let codex = json!({
        "session_id": "019a-codex",
        "transcript_path": "/home/user/.codex/sessions/rollout.jsonl",
        "hook_event_name": "Stop",
    })
    .to_string();
    for client in [
        None,
        Some(RelayClient(LaunchVendor::Claude)),
        Some(RelayClient(LaunchVendor::Codex)),
    ] {
        for payload in [claude.as_str(), codex.as_str(), "", "not json"] {
            let gate = rotation_gate(client, payload);
            assert_eq!(gate, Ok(()), "{client:?} {payload}");
            assert_eq!(refusal_line(&gate, true), None);
        }
    }
}

#[test]
fn story_home_1054_s1a1_client_flag_parses_vendor_and_needs_notice() {
    use clap::Parser;
    let args =
        crate::AwaitingArgs::try_parse_from(["awaiting", "--notice", "--client", "agy"]).unwrap();
    assert_eq!(args.client, AGY);
    let args = crate::AwaitingArgs::try_parse_from(["awaiting", "--notice"]).unwrap();
    assert_eq!(args.client, None);
    assert!(crate::AwaitingArgs::try_parse_from(["awaiting", "--client", "agy"]).is_err());
    assert!(
        crate::AwaitingArgs::try_parse_from(["awaiting", "--notice", "--client", "nope"]).is_err()
    );
}

#[test]
fn story_home_1054_s1a1_only_the_agy_line_takes_the_rotation_only_branch() {
    assert!(rotation_only_event(AGY, Some("PreInvocation")));
    assert!(!rotation_only_event(AGY, Some("SessionStart")));
    for client in [
        None,
        Some(RelayClient(LaunchVendor::Claude)),
        Some(RelayClient(LaunchVendor::Codex)),
    ] {
        assert!(!rotation_only_event(client, Some("PreInvocation")));
    }
}
