//! `aida mandate status` display and cache helpers for human gates.
// trace:STORY-1700 trace:STORY-1889 | ai:claude

use crate::gate::mandate_gates::*;
use std::path::Path;

const UNREADABLE: &str = "unreadable (every action gated)";
const DESCRIBE_CACHE: &str = "mandate-gates-cache.json";

// trace:BUG-2841 | ai:codex
fn display_oid(root: &Path) -> Option<String> {
    use std::{fs, io::ErrorKind};
    let dot_git = root.join(".git");
    let git_dir = match fs::read_to_string(&dot_git) {
        Ok(pointer) => {
            let path = pointer.strip_prefix("gitdir: ")?;
            root.join(path.trim_end_matches(['\r', '\n']))
        }
        Err(_) => dot_git,
    };
    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(path) => git_dir.join(path.trim_end_matches('\n')),
        Err(e) if e.kind() == ErrorKind::NotFound => git_dir,
        Err(_) => return None,
    };
    let oid = |raw: &[u8]| {
        (matches!(raw.len(), 40 | 64) && raw.iter().all(u8::is_ascii_hexdigit))
            .then(|| String::from_utf8_lossy(raw).to_ascii_lowercase())
    };
    match aida_core::seat_clone_detect::read_regular_file_result(&common.join(COMMITTED_REF)) {
        Ok(raw) => return oid(raw.trim_end_matches('\n').as_bytes()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let suffix = format!(" {COMMITTED_REF}");
    fs::read(common.join("packed-refs"))
        .ok()?
        .split(|&byte| byte == b'\n')
        .find_map(|line| oid(line.strip_suffix(suffix.as_bytes())?))
}

fn operator_stamp() -> Option<String> {
    let home = crate::aida_home_dir()?.join(".aida").join("config.toml");
    Some(match std::fs::metadata(&home) {
        Ok(meta) => meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
            .to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "absent".into(),
        Err(_) => return None,
    })
}

/// The human gates in force, for display. Cached in
/// `.aida/mandate-gates-cache.json` keyed on the commit and operator mtime, so the
/// per-turn notice can reuse the description for the pinned commit.
/// An unreadable layer is never cached.
// trace:STORY-1700 | ai:claude
// trace:BUG-2841 | ai:codex
pub(crate) fn describe(main_worktree: Option<&Path>) -> String {
    let Some(root) = main_worktree else {
        return UNREADABLE.into();
    };
    let cache = root.join(".aida").join(DESCRIBE_CACHE);
    let stamp = operator_stamp();
    let key_for = |oid: &str| stamp.as_ref().map(|mtime| format!("v3:{oid}:{mtime}"));
    if let Some(key) = display_oid(root).and_then(|oid| key_for(&oid)) {
        let hit = std::fs::read(&cache)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .filter(|v| v["key"].as_str() == Some(key.as_str()))
            .and_then(|v| v["describe"].as_str().map(str::to_string));
        if let Some(text) = hit {
            return text;
        }
    }
    let Ok(commit) = committed_tip(root) else {
        return UNREADABLE.into();
    };
    let key = key_for(&commit.commit);
    match human_gates_from_commit(root, commit) {
        Ok(g) => {
            let text = g.describe();
            if let Some(key) = key.filter(|_| g.named_ref.is_none()) {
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
pub(crate) fn protected_paths_json(project_root: &Path, out: &mut serde_json::Value) {
    out["protected_paths"] = match load_human_gates(project_root) {
        Ok(g) => {
            out["committed_gates_ref"] = g.named_ref.as_deref().unwrap_or("origin/main").into();
            g.protected.to_json()
        }
        Err(e) => serde_json::json!({
            "error": format!("{e:#}"),
            "floor": ProtectedPaths::floor().to_json(),
        }),
    };
}

/// The `aida mandate status` block listing the effective protected set.
// trace:STORY-1888 | ai:claude
pub(crate) fn protected_paths_text(gates: &anyhow::Result<HumanGates>) -> String {
    let (set, note) = match gates {
        Ok(g) => (&g.protected, g.committed_ref_note()),
        Err(e) => (
            ProtectedPaths::floor_ref(),
            format!(" (gate config unreadable, built-in floor only: {e:#})"),
        ),
    };
    let mut out = format!("  protected paths{note}:\n");
    for e in set.entries() {
        out.push_str(&format!("    {}  [{}]\n", e.pattern, e.source.as_str()));
    }
    out
}
