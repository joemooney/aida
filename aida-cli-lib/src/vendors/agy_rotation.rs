//! Which hook relay calls may do seat-rotation work.
//!
//! The relay's vendor comes from the installed hook line (`--client`), never
//! from the payload's shape. An Antigravity payload is camelCase only; any
//! snake_case rotation key or an unsafe `conversationId` means no rotation
//! work for that call.
// trace:STORY-HOME-1054 | ai:claude

use aida_core::vendors::LaunchVendor;
use serde_json::Value;

/// Longest conversation id accepted (a UUID is 36).
const MAX_CONVERSATION_ID: usize = 64;

/// The snake_case keys rotation reads from Claude and Codex payloads.
const SNAKE_ROTATION_KEYS: [&str; 3] = ["session_id", "transcript_path", "hook_event_name"];

/// The vendor named on the installed hook line (`--client`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RelayClient(pub(crate) LaunchVendor);

impl RelayClient {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        LaunchVendor::parse(raw)
            .map(Self)
            .map_err(|e| e.to_string())
    }

    /// Whether the hook line names Antigravity.
    // trace:STORY-4089 | ai:claude
    pub(crate) fn is_agy(self) -> bool {
        self.0 == LaunchVendor::Agy
    }
}

/// PURE: whether an agent type names Antigravity, whose rotation identity
/// is the generation's conversation binding.
// trace:STORY-4089 | ai:claude
pub(crate) fn is_agy(agent_type: &str) -> bool {
    LaunchVendor::parse(agent_type) == Ok(LaunchVendor::Agy)
}

/// PURE: the conversation id, when it is safe as a key and a path component:
/// ASCII hex digits and `-` only, at most 64 bytes.
pub(crate) fn checked_conversation_id(raw: &str) -> Result<&str, String> {
    let plain = !raw.is_empty()
        && raw.len() <= MAX_CONVERSATION_ID
        && raw.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    if plain {
        Ok(raw)
    } else {
        Err("Seat rotation: off for this session: the Antigravity conversation id is not a plain id.".into())
    }
}

/// PURE: whether this relay call may do rotation work. `Ok` keeps the
/// existing rotation path; `Err` is the one-line reason it does none.
pub(crate) fn rotation_gate(client: Option<RelayClient>, payload: &str) -> Result<(), String> {
    let value = serde_json::from_str::<Value>(payload).ok();
    match client.map(|c| c.0) {
        Some(LaunchVendor::Agy) => {
            let refused = |why: &str| format!("Seat rotation: off for this session: {why}.");
            let object = value
                .as_ref()
                .and_then(Value::as_object)
                .ok_or_else(|| refused("the Antigravity hook payload is not a JSON object"))?;
            if SNAKE_ROTATION_KEYS.iter().any(|k| object.contains_key(*k)) {
                return Err(refused("the Antigravity hook payload carries snake_case keys"));
            }
            let raw = object
                .get("conversationId")
                .and_then(Value::as_str)
                .ok_or_else(|| refused("the Antigravity hook payload has no conversation id"))?;
            checked_conversation_id(raw).map(|_| ())
        }
        None if value.as_ref().is_some_and(|v| v.get("conversationId").is_some()) => Err(
            "Seat rotation: off: this project's Antigravity hooks predate vendor identification; re-run aida init --agent antigravity".into(),
        ),
        _ => Ok(()),
    }
}

/// PURE: an installed Stop or Antigravity model-call relay only handles rotation.
// trace:STORY-4089 | ai:codex
pub(crate) fn rotation_only_event(client: Option<RelayClient>, event: Option<&str>) -> bool {
    event == Some("Stop")
        || (client == Some(RelayClient(LaunchVendor::Agy)) && event == Some("PreInvocation"))
}

/// PURE: the refusal line to print. Only a supervised generation (one with
/// `AIDA_ROTATION_GENERATION` set) sees rotation text.
pub(crate) fn refusal_line(gate: &Result<(), String>, supervised: bool) -> Option<&str> {
    gate.as_ref()
        .err()
        .filter(|_| supervised)
        .map(String::as_str)
}

#[cfg(test)]
#[path = "../tests/story_home_1054_s1a1_relay_tests.rs"]
mod tests;
