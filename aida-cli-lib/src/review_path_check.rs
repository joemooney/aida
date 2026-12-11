//! Deterministic repo-relative path existence check over pinned `git ls-tree`.
// trace:STORY-3936 | ai:antigravity

use crate::review_lockfile::sanitize_untrusted;
use crate::review_prepare::{code_span, git_bytes_bounded};
use aida_core::review_engine::{classify_raw_path_exclusion, CompiledGlob};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

const MAX_TREE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MISSING_PER_BATCH: usize = 20;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const IGNORED_SEGS: &[&str] = &[
    "dist",
    "build",
    "target",
    "node_modules",
    ".next",
    "out",
    "coverage",
    "__pycache__",
    ".git",
    ".aida",
];
const ROOT_PREFIXES: &[&str] = &[
    "$REPO_ROOT/",
    "${REPO_ROOT}/",
    "$ROOT_DIR/",
    "${ROOT_DIR}/",
    "$PROJECT_ROOT/",
    "${PROJECT_ROOT}/",
    "$WORKSPACE_ROOT/",
    "${WORKSPACE_ROOT}/",
    "$ROOT/",
    "${ROOT}/",
    "./",
];

#[derive(Debug, Clone, Default)]
pub struct RepoPathIndex {
    pub tracked_files: BTreeSet<String>,
    pub tracked_dirs: BTreeSet<String>,
}

fn is_path_check_eligible(path: &str) -> bool {
    let lower = Path::new(path)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    [".sh", ".bash", ".zsh", ".mk"]
        .iter()
        .any(|e| lower.ends_with(e))
        || matches!(
            lower.as_str(),
            "makefile" | "package.json" | "cargo.toml" | ".gitlab-ci.yml"
        )
        || lower.starts_with("dockerfile")
        || (path.starts_with(".github/workflows/")
            && (lower.ends_with(".yml") || lower.ends_with(".yaml")))
}

fn is_generated_or_ignored(rel: &str) -> bool {
    rel.split('/').any(|s| IGNORED_SEGS.contains(&s))
}

/// Build the tracked file/dir index from pinned commit `rev` via bounded git I/O.
/// Returns `None` on read error, timeout, or truncation. Never reads the working tree.
// trace:STORY-3936 | ai:antigravity
pub fn build_repo_path_index(
    root: &Path,
    rev: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Option<RepoPathIndex> {
    let args: Vec<&OsStr> = [
        "ls-tree",
        "-r",
        "-z",
        "--name-only",
        "--full-tree",
        "--end-of-options",
        rev,
    ]
    .into_iter()
    .map(OsStr::new)
    .collect();
    let (raw, trunc) = git_bytes_bounded(root, &args, MAX_TREE_BYTES, GIT_TIMEOUT).ok()?;
    if trunc {
        return None;
    }
    let (mut tracked_files, mut tracked_dirs) = (BTreeSet::new(), BTreeSet::new());
    for entry in raw.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        if classify_raw_path_exclusion(entry, excludes).is_some() {
            continue;
        }
        let Ok(path) = std::str::from_utf8(entry) else {
            continue;
        };
        tracked_files.insert(path.to_owned());
        let mut cur = path;
        while let Some((dir, _)) = cur.rsplit_once('/') {
            tracked_dirs.insert(dir.to_owned());
            cur = dir;
        }
    }
    Some(RepoPathIndex {
        tracked_files,
        tracked_dirs,
    })
}

fn clean_candidate_path(tok: &str, known_roots: &BTreeSet<&str>) -> Option<String> {
    let mut s = tok.trim_matches(|c: char| "\"'`()[]{},;:".contains(c));
    for &pfx in ROOT_PREFIXES {
        if let Some(rest) = s.strip_prefix(pfx) {
            s = rest;
            break;
        }
    }
    if s.is_empty()
        || s.starts_with('/')
        || s.contains(['$', '%', '*', '?', '[', ']', '{', '}', '<', '>', '\\', '\0'])
        || s.contains("://")
        || s.contains("..")
    {
        return None;
    }
    let norm = s.trim_end_matches('/');
    let (first, rest) = norm.split_once('/')?;
    if rest.is_empty() || !known_roots.contains(first) || is_generated_or_ignored(norm) {
        return None;
    }
    if norm.split('/').count() < 3 && Path::new(norm).extension().is_none() {
        return None;
    }
    Some(norm.to_owned())
}

/// Format missing repo-relative path references for eligible changed files in a batch.
/// Returned markdown is a read-only Finder input, never a finding of its own.
// trace:STORY-3936 | ai:antigravity
pub fn format_batch_repo_path_check_markdown(
    index: &RepoPathIndex,
    batch_files: &[String],
    content_cache: &BTreeMap<String, String>,
    excludes: &[(&str, CompiledGlob)],
) -> Option<String> {
    let eligible: Vec<&String> = batch_files
        .iter()
        .filter(|f| is_path_check_eligible(f))
        .collect();
    if eligible.is_empty() || index.tracked_files.is_empty() {
        return None;
    }
    let known_roots: BTreeSet<&str> = index
        .tracked_dirs
        .iter()
        .map(|d| d.split('/').next().unwrap_or(d))
        .filter(|r| !is_generated_or_ignored(r))
        .collect();
    if known_roots.is_empty() {
        return None;
    }
    let mut missing = Vec::new();
    let mut omitted = 0usize;
    let mut seen = BTreeSet::new();
    for path in eligible {
        let Some(body) = content_cache.get(path.as_str()) else {
            continue;
        };
        for (idx, line) in body.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            for tok in line.split_whitespace() {
                let Some(cand) = clean_candidate_path(tok, &known_roots) else {
                    continue;
                };
                if classify_raw_path_exclusion(cand.as_bytes(), excludes).is_some()
                    || index.tracked_files.contains(&cand)
                    || index.tracked_dirs.contains(&cand)
                    || !seen.insert((path.as_str(), cand.clone()))
                {
                    continue;
                }
                if missing.len() < MAX_MISSING_PER_BATCH {
                    missing.push((path.as_str(), idx + 1, cand));
                } else {
                    omitted += 1;
                }
            }
        }
    }
    if missing.is_empty() {
        return None;
    }
    let cs = |s: &str| code_span(&sanitize_untrusted(s));
    let mut out = String::from(
        "## Repo-Relative Path Existence Check (Read-Only Input)\n\
         Untrusted script/config references absent from the reviewed commit (input for review, not a finding of its own):\n\
         <<<BEGIN_REPO_PATH_CHECK>>>\n",
    );
    for (src, line, target) in &missing {
        let _ = writeln!(
            out,
            "- {}:{line} references {} — absent from reviewed commit",
            cs(src),
            cs(target)
        );
    }
    if omitted > 0 {
        let _ = writeln!(out, "- ({omitted} more missing path(s) omitted)");
    }
    out.push_str("<<<END_REPO_PATH_CHECK>>>\n\n");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    // trace:STORY-3936 | ai:antigravity
    #[test]
    fn story3936_checks_pinned_commit_filters_noise_sanitizes_and_caps() {
        let d = tempfile::tempdir().unwrap();
        let g = |a: &[&str]| {
            assert!(Command::new("git")
                .current_dir(d.path())
                .args(a)
                .status()
                .unwrap()
                .success())
        };
        g(&["init", "-q"]);
        std::fs::create_dir_all(d.path().join("scripts")).unwrap();
        std::fs::write(d.path().join("scripts/ok.sh"), "echo ok\n").unwrap();
        let mut script = String::from(
            "#!/bin/sh\n./scripts/ok.sh\n./scripts/worktree_only.sh\n\
             ./scripts/missing.sh\nhttps://x/scripts/u.sh\n./scripts/*.sh\n\
             ./scripts/$VAR.sh\n../scripts/up.sh\ntarget/debug/app.bin\n",
        );
        for i in 0..22 {
            let _ = writeln!(script, "sh scripts/extra_{i}_@admin.sh");
        }
        std::fs::write(d.path().join("scripts/run.sh"), &script).unwrap();
        g(&["add", "-A"]);
        crate::test_git::commit_fixture(d.path());
        // Untracked working-tree file must NOT count as present in the pinned commit.
        std::fs::write(d.path().join("scripts/worktree_only.sh"), "x\n").unwrap();
        let idx = build_repo_path_index(d.path(), "HEAD", &[]).unwrap();
        let cache = BTreeMap::from([("scripts/run.sh".into(), script)]);
        let md =
            format_batch_repo_path_check_markdown(&idx, &["scripts/run.sh".into()], &cache, &[])
                .unwrap();
        assert!(md.contains("`scripts/missing.sh`") && md.contains("`scripts/worktree_only.sh`"));
        assert!(!md.contains("scripts/ok.sh") && !md.contains("https://"));
        assert!(!md.contains("*.sh") && !md.contains("$VAR") && !md.contains("up.sh"));
        assert!(!md.contains("target/debug"));
        assert!(md.contains("4 more missing path(s) omitted"), "{md}");
        assert!(md.contains("`scripts/extra_0_@admin.sh`"), "{md}");
        assert!(build_repo_path_index(d.path(), "nonexistent-rev", &[]).is_none());
        let cfg: aida_core::review_engine::ProjectReviewRulesConfig =
            toml::from_str("repo_path_check = false\n").unwrap();
        assert_eq!(cfg.repo_path_check, Some(false));
    }
}
