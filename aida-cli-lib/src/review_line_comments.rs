//! Reserved local paths for files from the shared review ref.
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity

use crate::review_prepare as rp;
use std::path::{Component, Path};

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
