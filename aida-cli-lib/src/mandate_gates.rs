//! `aida mandate status` display and cache helpers for human gates.
// trace:STORY-1700 trace:STORY-1889 | ai:claude

use crate::gate::mandate_gates::*;
use std::path::Path;

const UNREADABLE: &str = "unreadable (every action gated)";
const DESCRIBE_CACHE: &str = "mandate-gates-cache.json";

/// What a cached description is keyed on: the committed layer's commit and
/// the operator layer's modification time.
fn describe_key(commit: &str) -> Option<String> {
    let home = crate::aida_home_dir()?.join(".aida").join("config.toml");
    let mtime = match std::fs::metadata(&home) {
        Ok(meta) => meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
            .to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "absent".into(),
        Err(_) => return None,
    };
    Some(format!("v2:{commit}:{mtime}"))
}

/// The human gates in force, for display. Cached in
/// `.aida/mandate-gates-cache.json` keyed on [`describe_key`], so the
/// per-turn notice can reuse the description for the pinned commit.
/// An unreadable layer is never cached.
// trace:STORY-1700 | ai:claude
// trace:BUG-2841 | ai:codex
pub(crate) fn describe(main_worktree: Option<&Path>) -> String {
    let Some(root) = main_worktree else {
        return UNREADABLE.into();
    };
    let Ok(commit) = committed_tip(root) else {
        return UNREADABLE.into();
    };
    let key = describe_key(&commit);
    let cache = root.join(".aida").join(DESCRIBE_CACHE);
    if let Some(key) = &key {
        let hit = std::fs::read(&cache)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .filter(|v| v["key"].as_str() == Some(key.as_str()))
            .and_then(|v| v["describe"].as_str().map(str::to_string));
        if let Some(text) = hit {
            return text;
        }
    }
    match human_gates_from_commit(root, &commit) {
        Ok(g) => {
            let text = g.describe();
            if let Some(key) = key {
                let body = serde_json::json!({ "key": key, "describe": text });
                let tmp = cache.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
                if std::fs::write(&tmp, body.to_string()).is_ok() {
                    let _ = std::fs::rename(&tmp, &cache);
                }
            }
            text
        }
        Err(_) => UNREADABLE.into(),
    }
}

/// `aida mandate status --json` `protected_paths`: the effective set with
/// each entry's source, or `{"error": ...}` (then only the floor is known
/// to hold, and every op is gated).
// trace:STORY-1888 | ai:claude
pub(crate) fn protected_paths_json(project_root: &Path) -> serde_json::Value {
    match load_human_gates(project_root) {
        Ok(g) => g.protected.to_json(),
        Err(e) => serde_json::json!({
            "error": format!("{e:#}"),
            "floor": ProtectedPaths::floor().to_json(),
        }),
    }
}

/// The `aida mandate status` block listing the effective protected set.
// trace:STORY-1888 | ai:claude
pub(crate) fn protected_paths_text(project_root: &Path) -> String {
    let (set, note) = match load_human_gates(project_root) {
        Ok(g) => (g.protected, String::new()),
        Err(e) => (
            ProtectedPaths::floor(),
            format!(" (gate config unreadable, built-in floor only: {e:#})"),
        ),
    };
    let mut out = format!("  protected paths{note}:\n");
    for e in set.entries() {
        out.push_str(&format!("    {}  [{}]\n", e.pattern, e.source.as_str()));
    }
    out
}
