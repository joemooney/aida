//! Live binary locations, version labels and promotion records.
// trace:STORY-3962 | ai:codex

use crate::process_retry::RetryEtxtbsy;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(crate) fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `$AIDA_DEV_LIVE_DIR`, else `~/.local/share/aida/live`.
pub(crate) fn default_live_dir() -> Result<PathBuf> {
    if let Some(dir) = env_path("AIDA_DEV_LIVE_DIR") {
        return Ok(dir);
    }
    let home = crate::home_dir()
        .context("cannot locate the home directory for the live dir; set AIDA_DEV_LIVE_DIR")?;
    Ok(home.join(".local").join("share").join("aida").join("live"))
}

/// `$AIDA_DEV_LINK_DIR`, else `~/.local/bin`.
pub(crate) fn default_link_dir() -> Result<PathBuf> {
    if let Some(dir) = env_path("AIDA_DEV_LINK_DIR") {
        return Ok(dir);
    }
    let home = crate::home_dir()
        .context("cannot locate the home directory for the link dir; set AIDA_DEV_LINK_DIR")?;
    Ok(home.join(".local").join("bin"))
}

/// Name of the promotion record kept beside each live pair (and in `prev/`).
// trace:STORY-1646 | ai:claude
pub(crate) const PROMOTED_FILE: &str = ".promoted";

/// Who ran a provisional promote, of what, and why. Stored in the live
/// pair's `.promoted` record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProvisionalMarker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The full commit SHA that was built and promoted.
    pub head: String,
    pub operator: String,
    pub reason: String,
    /// RFC 3339 time of the promote.
    pub at: String,
    /// Why the operator admitted a change that touches authority code.
    // trace:STORY-3148 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_reason: Option<String>,
}

/// What `commit_staged` records about a promotion. The banner's `+dirty`
/// stamp describes tracked changes at build time. This record tells
/// `aida dev status` whether the promotion used a gate override.
// trace:TASK-3898 | ai:codex
// trace:STORY-1646 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PromotionMeta {
    /// `git rev-parse HEAD` at promotion.
    pub sha: String,
    /// `--allow-dirty` overrode a gate refusal for this promotion.
    pub allow_dirty: bool,
    /// RFC 3339 promotion time.
    pub promoted_at: String,
    /// The canonical checkout this pair was built from. A scheduled
    /// `--if-main-green` run acts only from this checkout. Absent in a
    /// record written before STORY-1689.
    // trace:STORY-1689 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The `no-new-failures` comparison that allowed this promotion (absent
    /// under other policies and in older records).
    // trace:STORY-2912 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_comparison: Option<crate::promotion_failures::Decision>,
    /// Set by `aida dev provisional`: this pair runs an unlanded head. It
    /// moves with the pair, so a rollback takes it off live.
    // trace:STORY-3148 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional: Option<ProvisionalMarker>,
}

/// Read a `.promoted` record from `dir` (the live dir or `prev/`).
// trace:STORY-1646 | ai:claude
pub(crate) fn read_promotion_meta(dir: &Path) -> Option<PromotionMeta> {
    let raw = std::fs::read_to_string(dir.join(PROMOTED_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// The `sha ...` token of a `--version` banner, keeping a `+dirty` suffix.
pub(crate) fn banner_sha_token(banner: &str) -> Option<String> {
    let idx = banner.find("sha ")?;
    let tok: String = banner[idx + 4..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '+')
        .collect();
    (!tok.is_empty()).then_some(tok)
}

pub(crate) fn binary_sha_label(bin: &Path) -> Option<String> {
    if !bin.is_file() {
        return None;
    }
    let out = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output_retrying_etxtbsy()
        .ok()?;
    banner_sha_token(&String::from_utf8_lossy(&out.stdout))
}
