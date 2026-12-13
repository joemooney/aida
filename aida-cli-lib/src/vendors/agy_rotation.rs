//! Antigravity hook payloads for seat rotation.
//!
//! Antigravity names the session `conversationId`, the event `hookEventName`
//! and the transcript `transcriptPath` (camelCase). Rotation reads the
//! snake_case keys Claude and Codex send, so a payload is normalised to them
//! here, and only after the conversation id passed a strict check.
// trace:STORY-HOME-1054 | ai:claude

use serde_json::Value;
use std::path::{Component, Path, PathBuf};

/// Longest conversation id accepted (a UUID is 36).
const MAX_CONVERSATION_ID: usize = 64;

/// Antigravity's per-conversation directory root under `$HOME`.
const BRAIN_DIR: &str = ".gemini/antigravity-cli/brain";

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

/// PURE (no reads): `path` lies under `dir` and names no `.` or `..` step.
fn lexically_under(path: &Path, dir: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && path.starts_with(dir)
}

/// The transcript rotation may read: the payload's `transcriptPath` (else
/// the derived default), only when it lies under `brain/<id>/` of the
/// Antigravity data dir in `home`, also after resolving links when it exists.
fn confined_transcript(payload: &Value, id: &str, home: &Path) -> Result<String, String> {
    let conversation = home.join(BRAIN_DIR).join(id);
    let refused = || {
        "Seat rotation: off for this session: the Antigravity transcript is outside its conversation directory.".to_string()
    };
    let path = match payload.get("transcriptPath") {
        Some(Value::String(given)) => PathBuf::from(given),
        Some(_) => return Err(refused()),
        None => conversation.join(".system_generated/logs/transcript_full.jsonl"),
    };
    if !lexically_under(&path, &conversation) {
        return Err(refused());
    }
    let path = match (path.canonicalize(), conversation.canonicalize()) {
        (Ok(real), Ok(dir)) if real.starts_with(&dir) => real,
        (Ok(_), _) => return Err(refused()),
        // Nothing to read yet: the lexical check stands, the read finds nothing.
        (Err(_), _) => path,
    };
    path.to_str().map(str::to_string).ok_or_else(refused)
}

/// Normalise an Antigravity hook payload to `session_id`, `hook_event_name`
/// and `transcript_path`. `Ok(false)`: not an Antigravity payload, left
/// unchanged. `Err`: the one-line reason this session does not rotate; the
/// payload is left unchanged, so no session key or transcript is used.
pub(crate) fn normalise_hook_payload(
    value: &mut Value,
    home: Option<&Path>,
) -> Result<bool, String> {
    if value.get("session_id").is_some() {
        return Ok(false);
    }
    let Some(raw) = value.get("conversationId").and_then(Value::as_str) else {
        return Ok(false);
    };
    let id = checked_conversation_id(raw)?.to_string();
    let home = home.ok_or_else(|| {
        "Seat rotation: off for this session: no home directory to find the Antigravity transcript.".to_string()
    })?;
    let transcript = confined_transcript(value, &id, home)?;
    let event = value.get("hookEventName").cloned();
    let Some(object) = value.as_object_mut() else {
        return Ok(false);
    };
    object.insert("session_id".into(), Value::String(id));
    if let Some(event) = event.filter(|_| !object.contains_key("hook_event_name")) {
        object.insert("hook_event_name".into(), event);
    }
    object.insert("transcript_path".into(), Value::String(transcript));
    Ok(true)
}

#[cfg(test)]
#[path = "../tests/story_home_1054_agy_rotation_tests.rs"]
mod tests;
