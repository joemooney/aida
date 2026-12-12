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
    pub gitlinks: BTreeSet<String>,
}

impl RepoPathIndex {
    fn is_under_gitlink(&self, path: &str) -> bool {
        self.gitlinks.iter().any(|g| {
            path == g
                || path
                    .strip_prefix(g.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        })
    }

    fn contains_path(&self, path: &str) -> bool {
        self.tracked_files.contains(path)
            || self.tracked_dirs.contains(path)
            || self.is_under_gitlink(path)
    }
}

fn is_dockerfile(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .starts_with("dockerfile")
}

fn is_path_check_eligible(path: &str) -> bool {
    let lower = Path::new(path)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    [
        ".sh", ".bash", ".zsh", ".ps1", ".cmd", ".bat", ".mk", ".desktop",
    ]
    .iter()
    .any(|e| lower.ends_with(e))
        || matches!(
            lower.as_str(),
            "makefile"
                | "justfile"
                | "taskfile.yml"
                | "taskfile.yaml"
                | "package.json"
                | "cargo.toml"
                | "pyproject.toml"
                | ".gitlab-ci.yml"
        )
        || lower.starts_with("dockerfile")
        || (lower.starts_with("docker-compose")
            && (lower.ends_with(".yml") || lower.ends_with(".yaml")))
        || (path.starts_with(".github/workflows/")
            && (lower.ends_with(".yml") || lower.ends_with(".yaml")))
        || matches!(path, ".vscode/launch.json" | ".vscode/tasks.json")
}

fn is_generated_or_ignored(rel: &str) -> bool {
    rel.split('/').any(|s| IGNORED_SEGS.contains(&s))
}

fn record_parent_dirs_raw(raw_path: &[u8], tracked_dirs: &mut BTreeSet<String>) {
    let mut cur = raw_path;
    while let Some(pos) = cur.iter().rposition(|&b| b == b'/') {
        cur = &cur[..pos];
        if let Ok(dir) = std::str::from_utf8(cur) {
            tracked_dirs.insert(dir.to_owned());
        }
    }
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
    let (mut tracked_files, mut tracked_dirs, mut gitlinks) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for entry in raw.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let (meta, raw_path) = (&entry[..tab], &entry[tab + 1..]);
        if raw_path.is_empty() {
            continue;
        }
        // Record parent directories BEFORE exclusion/UTF-8 filtering so dirs containing
        // only excluded or non-UTF-8 files are not reported absent.
        record_parent_dirs_raw(raw_path, &mut tracked_dirs);
        if meta.starts_with(b"160000 ") {
            if let Ok(path) = std::str::from_utf8(raw_path) {
                gitlinks.insert(path.to_owned());
            }
            continue;
        }
        if classify_raw_path_exclusion(raw_path, excludes).is_some() {
            continue;
        }
        let Ok(path) = std::str::from_utf8(raw_path) else {
            continue;
        };
        tracked_files.insert(path.to_owned());
    }
    Some(RepoPathIndex {
        tracked_files,
        tracked_dirs,
        gitlinks,
    })
}

fn extract_line_candidates<'a>(path: &str, line: &'a str) -> Vec<&'a str> {
    let mut raw_tokens: Vec<&'a str> = line.split_whitespace().collect();
    // Skip Dockerfile COPY/ADD destination (container path, not a repo path).
    if is_dockerfile(path) {
        if let Some(first) = raw_tokens.first() {
            let cmd = first.to_ascii_uppercase();
            if (cmd == "COPY" || cmd == "ADD")
                && raw_tokens.get(1).is_some_and(|t| !t.starts_with('['))
            {
                let non_flag_positions: Vec<usize> = raw_tokens
                    .iter()
                    .enumerate()
                    .skip(1)
                    .filter(|(_, t)| !t.starts_with("--"))
                    .map(|(i, _)| i)
                    .collect();
                if non_flag_positions.len() >= 2 {
                    if let Some(&dest_idx) = non_flag_positions.last() {
                        raw_tokens.remove(dest_idx);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for tok in raw_tokens {
        for piece in tok.split(['|', ',', ';']) {
            if piece.is_empty() || piece.contains("://") {
                continue;
            }
            // Handle key=path forms (--config=scripts/x.toml, FOO=scripts/x.sh).
            let val = match piece.find('=') {
                Some(eq) => &piece[eq + 1..],
                None => piece,
            };
            // Handle Docker volume mounts (scripts/a.sh:/app/a.sh) while skipping
            // ambiguous colon forms (host:path, image:tag).
            let cleaned = val.trim_matches(|c: char| "\"'`()[]{},;:".contains(c));
            if let Some((left, right)) = cleaned.split_once(':') {
                if right.starts_with('/') {
                    out.push(left);
                }
                continue;
            }
            if !cleaned.is_empty() {
                out.push(cleaned);
            }
        }
    }
    out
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
    if eligible.is_empty() || (index.tracked_files.is_empty() && index.gitlinks.is_empty()) {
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
        let src_dir = path.rsplit_once('/').map(|(d, _)| d);
        for (idx, line) in body.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            for tok in extract_line_candidates(path, line) {
                let Some(cand) = clean_candidate_path(tok, &known_roots) else {
                    continue;
                };
                let rel_present = src_dir.is_some_and(|dir| {
                    let joined = format!("{dir}/{cand}");
                    classify_raw_path_exclusion(joined.as_bytes(), excludes).is_some()
                        || index.contains_path(&joined)
                });
                if classify_raw_path_exclusion(cand.as_bytes(), excludes).is_some()
                    || index.contains_path(&cand)
                    || rel_present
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
         The following repo-relative paths referenced by changed scripts/configs were NOT found in the reviewed commit's git tree. Verify each reference: if the file executes, invokes, loads, or copies that path at runtime/build time (and it is not generated during build), report a concrete defect (typically `high`) on the referencing file:\n\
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
        assert!(
            md.contains("`scripts/run.sh`:4 references `scripts/missing.sh`"),
            "{md}"
        );
        assert!(md.contains("`scripts/worktree_only.sh`"), "{md}");
        assert!(!md.contains("scripts/ok.sh") && !md.contains("https://"));
        assert!(!md.contains("*.sh") && !md.contains("$VAR") && !md.contains("up.sh"));
        assert!(!md.contains("target/debug"));
        assert!(md.contains("4 more missing path(s) omitted"), "{md}");
        assert!(md.contains("`scripts/extra_0_@admin.sh`"), "{md}");
        assert!(build_repo_path_index(d.path(), "nonexistent-rev", &[]).is_none());
        let cfg: aida_core::review_engine::ProjectReviewRulesConfig =
            toml::from_str("repo_path_check = false\n").unwrap();
        assert_eq!(cfg.repo_path_check, Some(false));
        let def_cfg: aida_core::review_engine::ProjectReviewRulesConfig =
            toml::from_str("").unwrap();
        assert_eq!(def_cfg.repo_path_check, None);
        for f in [
            "Makefile",
            "package.json",
            ".gitlab-ci.yml",
            ".github/workflows/ci.yml",
        ] {
            assert!(is_path_check_eligible(f), "{f}");
        }
        // Verify Advisor's deferred parser/index fixes:
        // 1) relative-to-file-dir, 2) excluded-only parent dirs & gitlinks, 3) joined/key=path/COPY dest.
        let mut idx2 = idx;
        idx2.tracked_files.insert("crates/foo/src/main.rs".into());
        idx2.tracked_dirs.insert("src".into());
        idx2.tracked_dirs.insert("scripts/vendor".into());
        idx2.gitlinks.insert("submod".into());
        idx2.tracked_dirs.insert("submod".into());
        let cache2 = BTreeMap::from([
            ("crates/foo/Cargo.toml".into(), "path = \"src/main.rs\"\n".into()),
            (
                "scripts/forms.sh".into(),
                "docker run -v scripts/ok.sh:/app/ok.sh\nscripts/ok.sh|tee\n\
                 [\"scripts/ok.sh\",\"scripts/missing_arr.sh\"]\ncp -r scripts/vendor /dest\n\
                 sh submod/inside.sh\nrun --config=scripts/missing_cfg.toml FOO=scripts/missing_env.sh\n"
                    .into(),
            ),
            ("Dockerfile".into(), "COPY scripts/ok.sh ./scripts/container_dest.sh\n".into()),
        ]);
        let files2 = vec![
            "crates/foo/Cargo.toml".into(),
            "scripts/forms.sh".into(),
            "Dockerfile".into(),
        ];
        let md2 = format_batch_repo_path_check_markdown(&idx2, &files2, &cache2, &[]).unwrap();
        for want in [
            "`scripts/missing_arr.sh`",
            "`scripts/missing_cfg.toml`",
            "`scripts/missing_env.sh`",
        ] {
            assert!(md2.contains(want), "{want}: {md2}");
        }
        for skip in [
            "src/main.rs",
            "scripts/ok.sh",
            "scripts/vendor",
            "submod/inside.sh",
            "container_dest.sh",
        ] {
            assert!(!md2.contains(skip), "{skip}: {md2}");
        }
    }
}
