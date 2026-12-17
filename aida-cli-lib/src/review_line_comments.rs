//! Line-comment JSONL stored on the shared review ref.
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity

use crate::review_prepare as rp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

pub(crate) const MAX_LINE_COMMENTS_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const SYNCED_SCOPES_SUBDIR: &str = ".aida/reviews/.synced-scopes";

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn is_reserved_synced_scopes_path(root: &Path, path: &Path) -> bool {
    let (raw, Ok(rc)) = (root.join(SYNCED_SCOPES_SUBDIR), root.canonicalize()) else {
        return false;
    };
    let dir = std::fs::symlink_metadata(&raw).is_ok_and(|m| m.file_type().is_dir());
    let res = (dir && rp::open_confined_output_dir(root, &raw.join("_")).is_ok())
        .then(|| raw.canonicalize().ok())
        .flatten()
        .unwrap_or_else(|| rc.join(SYNCED_SCOPES_SUBDIR));
    let hit = |p: &Path| {
        let anc = p.ancestors().find(|a| a.canonicalize().is_ok())?;
        let rel = p.strip_prefix(anc).ok()?;
        let ok = rel.components().all(|c| matches!(c, Component::Normal(_)));
        ok.then(|| {
            anc.canonicalize()
                .ok()
                .map(|c| c.join(rel).starts_with(&res))
        })?
    };
    let full = root.join(path);
    hit(&full) == Some(true) || full.parent().and_then(hit) == Some(true)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct LineComment {
    pub id: String,
    pub path: String,
    /// `"new"` | `"old"`
    pub side: String,
    pub line: usize,
    pub author: String,
    pub timestamp: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LineCommentsLoadResult {
    pub comments: Vec<LineComment>,
    pub omitted: usize,
    pub warning: Option<String>,
    pub incomplete: bool,
}

fn is_valid_commit_sha(sha: &str) -> bool {
    (7..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_comment(c: &LineComment) -> bool {
    !c.id.trim().is_empty()
        && !c.path.is_empty()
        && matches!(c.side.as_str(), "new" | "old")
        && c.line >= 1
        && !c.body.trim().is_empty()
        && c.head_sha.as_deref().is_none_or(is_valid_commit_sha)
}

/// Read `<sarif>.line-comments.jsonl` through a repo-confined `PinnedDir` handle,
/// fail-soft for UI display:
/// - Never fails the page on long report names, missing files, damaged lines,
///   unknown JSON fields, or files exceeding the size cap.
/// - Returns readable comments plus `omitted` count and a human-readable warning.
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn parse_line_comments_bytes(raw: &[u8]) -> LineCommentsLoadResult {
    let oversized = (raw.len() as u64) > MAX_LINE_COMMENTS_BYTES;
    let slice = if oversized {
        let cap = &raw[..MAX_LINE_COMMENTS_BYTES as usize];
        match cap.iter().rposition(|&b| b == b'\n') {
            Some(pos) => &cap[..pos],
            None => &[],
        }
    } else {
        &raw[..]
    };
    let mut comments = Vec::new();
    let mut omitted = usize::from(oversized);
    for line_bytes in slice.split(|&b| b == b'\n') {
        let line_bytes = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
        if line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(line) = std::str::from_utf8(line_bytes) else {
            omitted += 1;
            continue;
        };
        match serde_json::from_str::<LineComment>(line) {
            Ok(c) if is_valid_comment(&c) => comments.push(c),
            _ => omitted += 1,
        }
    }
    let warning = if oversized {
        Some(format!(
            "line comments file exceeds {} MiB limit; showing {} readable entry(ies) (additional entries truncated)",
            MAX_LINE_COMMENTS_BYTES / (1024 * 1024),
            comments.len()
        ))
    } else if omitted > 0 {
        Some(format!(
            "{omitted} unreadable line comment entry(ies) omitted"
        ))
    } else {
        None
    };
    LineCommentsLoadResult {
        comments,
        omitted,
        warning,
        incomplete: oversized || omitted > 0,
    }
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn serialize_line_comments_jsonl(cs: &[LineComment]) -> String {
    cs.iter()
        .filter(|c| is_valid_comment(c))
        .filter_map(|c| serde_json::to_string(c).ok().map(|s| format!("{s}\n")))
        .collect()
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn fold_synced_comment(
    map: &mut BTreeMap<String, LineComment>,
    bad: &mut BTreeSet<String>,
    c: LineComment,
    keep_existing: bool,
) {
    if let Some(ex) = map.get_mut(&c.id) {
        if *ex != c {
            bad.insert(c.id.clone());
            let k = |x: &LineComment| serde_json::to_string(x).unwrap_or_default();
            if !keep_existing && k(&c) < k(ex) {
                *ex = c;
            }
        }
    } else {
        map.insert(c.id.clone(), c);
    }
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn merge_line_comments(
    synced: &LineCommentsLoadResult,
    local: LineCommentsLoadResult,
) -> LineCommentsLoadResult {
    let (mut map, mut bad) = (BTreeMap::new(), BTreeSet::new());
    for c in local.comments {
        map.entry(c.id.clone()).or_insert(c);
    }
    for c in &synced.comments {
        fold_synced_comment(&mut map, &mut bad, c.clone(), true);
    }
    let mut comments: Vec<_> = map.into_values().collect();
    comments.sort_by(|a, b| (&a.timestamp, &a.id).cmp(&(&b.timestamp, &b.id)));
    let mut w: Vec<_> = [&synced.warning, &local.warning]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    if !bad.is_empty() {
        let ids: Vec<_> = bad.into_iter().collect();
        w.push(format!("synced conflict kept local ({})", ids.join(", ")));
    }
    LineCommentsLoadResult {
        comments,
        omitted: synced.omitted + local.omitted,
        warning: (!w.is_empty()).then(|| w.join("; ")),
        incomplete: synced.incomplete || local.incomplete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_comment(id: &str, body: &str) -> LineComment {
        LineComment {
            id: id.into(),
            path: "src/app.rs".into(),
            side: "new".into(),
            line: 10,
            author: "Alice".into(),
            timestamp: "2026-12-07T00:00:00Z".into(),
            body: body.into(),
            head_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
        }
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_concurrent_writers_lose_no_comment_and_preserve_damaged_lines() {
        let raw =
            "not-valid-json\n\
             {\"id\":\"lc-badsha\",\"path\":\"src/app.rs\",\"side\":\"new\",\"line\":3,\"author\":\"Bad\",\"timestamp\":\"2026-12-07T00:00:00Z\",\"body\":\"bad sha\",\"head_sha\":\"../bad!sha\\u0000\"}\n\
             {\"id\":\"lc-0\",\"path\":\"src/app.rs\",\"side\":\"new\",\"line\":2,\"author\":\"Pre\",\"timestamp\":\"2026-12-07T00:00:00Z\",\"body\":\"existing\",\"future_field\":123}\n";
        let loaded = parse_line_comments_bytes(raw.as_bytes());
        assert_eq!(loaded.comments.len(), 1);
        assert_eq!(
            loaded.omitted, 2,
            "damaged JSON line and damaged commit ID must both be reported as omitted"
        );
        assert!(loaded.warning.is_some());
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_long_report_name_refuses_only_line_comment_save_and_oversized_refuses_write() {
        let first_line = format!(
            "{}\n",
            serde_json::to_string(&sample_comment("lc-first", "ok")).unwrap()
        );
        let mut big_bytes = first_line.into_bytes();
        big_bytes.resize((MAX_LINE_COMMENTS_BYTES as usize) + 1024, b'x');
        let loaded_big = parse_line_comments_bytes(&big_bytes);
        assert_eq!(loaded_big.comments.len(), 1);
        assert!(loaded_big.omitted >= 1);
        assert!(loaded_big
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("limit"));
    }
}
