//! Deterministic repo-relative path existence check over pinned `git ls-tree`.
// trace:STORY-HOME-1013 | ai:antigravity

use crate::review_prepare::git_bytes_bounded;
use aida_core::review_engine::{classify_raw_path_exclusion, CompiledGlob};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

const MAX_TREE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MISSING_PER_BATCH: usize = 20;
const MAX_LAYOUT_DIRS: usize = 40;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub struct RepoPathIndex {
    pub tracked_files: BTreeSet<String>,
    pub tracked_dirs: BTreeSet<String>,
    pub layout_dirs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingPathRef {
    pub source_file: String,
    pub line: usize,
    pub referenced_path: String,
}

fn is_path_check_eligible(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("");
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".sh")
        || lower.ends_with(".bash")
        || lower.ends_with(".zsh")
        || lower.ends_with(".mk")
        || lower == "makefile"
        || lower.starts_with("dockerfile")
        || lower == "package.json"
        || lower == "cargo.toml"
        || (path.starts_with(".github/workflows/")
            && (lower.ends_with(".yml") || lower.ends_with(".yaml")))
}

fn is_generated_or_ignored_prefix(rel: &str) -> bool {
    const GEN: &[&str] = &[
        "dist/",
        "build/",
        "target/",
        "node_modules/",
        ".next/",
        "out/",
        "coverage/",
        "__pycache__/",
        ".git/",
        ".aida/",
    ];
    let segs: Vec<&str> = rel.split('/').collect();
    GEN.iter().any(|p| rel.starts_with(p))
        || segs
            .iter()
            .any(|s| matches!(*s, "dist" | "build" | "node_modules" | "target" | ".next"))
}

pub fn build_repo_path_index(
    root: &Path,
    rev: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Option<RepoPathIndex> {
    let args = [
        OsStr::new("ls-tree"),
        OsStr::new("-r"),
        OsStr::new("-z"),
        OsStr::new("--name-only"),
        OsStr::new("--full-tree"),
        OsStr::new("--end-of-options"),
        OsStr::new(rev),
    ];
    let (raw, trunc) = git_bytes_bounded(root, &args, MAX_TREE_BYTES, GIT_TIMEOUT).ok()?;
    if trunc {
        return None;
    }
    let mut tracked_files = BTreeSet::new();
    let mut tracked_dirs = BTreeSet::new();
    let mut top_and_pkg_dirs = BTreeSet::new();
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
        let mut parts = path.split('/');
        if let Some(d0) = parts.next() {
            if let Some(d1) = parts.next() {
                if parts.next().is_some()
                    && matches!(
                        d0,
                        "packages" | "crates" | "apps" | "services" | "plugins" | "libs" | "tools"
                    )
                {
                    top_and_pkg_dirs.insert(format!("{d0}/{d1}"));
                } else {
                    top_and_pkg_dirs.insert(d0.to_owned());
                }
            }
        }
    }
    let layout_dirs = top_and_pkg_dirs.into_iter().take(MAX_LAYOUT_DIRS).collect();
    Some(RepoPathIndex {
        tracked_files,
        tracked_dirs,
        layout_dirs,
    })
}

fn clean_candidate_path<'a>(tok: &'a str, known_roots: &BTreeSet<&str>) -> Option<String> {
    let mut s = tok.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
        )
    });
    for pfx in [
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
    ] {
        if let Some(rest) = s.strip_prefix(pfx) {
            s = rest;
            break;
        }
    }
    if s.is_empty()
        || s.starts_with('/')
        || s.contains(['$', '*', '?', '{', '}', '<', '>', '\\', '\0'])
        || s.contains("://")
        || s.contains("..")
    {
        return None;
    }
    let norm = s.trim_end_matches('/');
    let (first, rest) = norm.split_once('/')?;
    if rest.is_empty() || !known_roots.contains(first) || is_generated_or_ignored_prefix(norm) {
        return None;
    }
    // Require at least two path components and an explicit file extension or 3+ segments
    // to avoid false positives on prose/MIME types (e.g. `text/plain`).
    let seg_count = norm.split('/').count();
    let has_ext = Path::new(norm).extension().is_some();
    if seg_count < 3 && !has_ext {
        return None;
    }
    Some(norm.to_owned())
}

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
        .filter(|r| {
            matches!(
                *r,
                "packages"
                    | "scripts"
                    | "src"
                    | "apps"
                    | "crates"
                    | "tools"
                    | "cmd"
                    | "internal"
                    | "bin"
                    | "config"
                    | "services"
                    | "plugins"
                    | "libs"
            )
        })
        .collect();
    if known_roots.is_empty() {
        return None;
    }
    let mut missing = Vec::new();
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
                if classify_raw_path_exclusion(cand.as_bytes(), excludes).is_some() {
                    continue;
                }
                if !index.tracked_files.contains(&cand)
                    && !index.tracked_dirs.contains(&cand)
                    && seen.insert((path.as_str(), cand.clone()))
                    && missing.len() < MAX_MISSING_PER_BATCH
                {
                    missing.push(MissingPathRef {
                        source_file: (*path).clone(),
                        line: idx + 1,
                        referenced_path: cand,
                    });
                }
            }
        }
    }
    if missing.is_empty() {
        return None;
    }
    let mut out = String::from(
        "## Repo-Relative Path Existence Check (Read-Only Reference)\n\
         Untrusted script/config references verified against tracked files at the reviewed commit:\n\
         <<<BEGIN_REPO_PATH_CHECK>>>\n",
    );
    for m in &missing {
        let _ = writeln!(
            out,
            "- {}:{} references `{}` — NOT found in tracked repository tree",
            m.source_file, m.line, m.referenced_path
        );
    }
    if !index.layout_dirs.is_empty() {
        let _ = writeln!(
            out,
            "Tracked top-level/package directories: {}",
            index.layout_dirs.join(", ")
        );
    }
    out.push_str("<<<END_REPO_PATH_CHECK>>>\n\n");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn detects_missing_repo_relative_path_in_shell_script_and_lists_real_packages() {
        let d = tempfile::tempdir().unwrap();
        let g = |a: &[&str]| {
            assert!(Command::new("git")
                .current_dir(d.path())
                .args(a)
                .status()
                .unwrap()
                .success());
        };
        g(&["init", "-q"]);
        std::fs::create_dir_all(d.path().join("packages/ao/bin")).unwrap();
        std::fs::create_dir_all(d.path().join("packages/cli/scripts")).unwrap();
        std::fs::write(d.path().join("packages/ao/bin/ao.js"), "console.log(1)\n").unwrap();
        let script = "#!/bin/sh\nnode \"$REPO_ROOT/packages/agent-orchestrator/bin/ao.js\"\nnode \"$REPO_ROOT/packages/ao/bin/ao.js\"\n";
        std::fs::write(d.path().join("packages/cli/scripts/ao-update.sh"), script).unwrap();
        g(&["add", "-A"]);
        g(&[
            "-c",
            "user.email=t@e",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "init",
        ]);
        let idx = build_repo_path_index(d.path(), "HEAD", &[]).unwrap();
        let mut cache = BTreeMap::new();
        cache.insert("packages/cli/scripts/ao-update.sh".into(), script.into());
        let md = format_batch_repo_path_check_markdown(
            &idx,
            &["packages/cli/scripts/ao-update.sh".into()],
            &cache,
            &[],
        )
        .unwrap();
        assert!(md.contains("packages/agent-orchestrator/bin/ao.js"));
        assert!(!md.contains("references `packages/ao/bin/ao.js`"));
        assert!(md.contains("packages/ao"));
    }
}
