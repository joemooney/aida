// trace:STORY-4150 | ai:codex
use super::*;

/// Touched symbols listed per sibling file under "Other Files Modified in This Change".
// trace:STORY-4198 | ai:claude
pub(super) const MAX_TOUCHED_SYMBOLS_LISTED: usize = 6;

/// Up to `max` distinct declared names from a cached patch, in first-seen order: the hunk
/// header's context and `+`/`-` lines that declare a function, type or class. No git calls.
// trace:STORY-4198 | ai:claude
pub(super) fn extract_patch_touched_symbols(patch: &str, max: usize) -> Vec<String> {
    const KEYWORDS: &str = "fn def function func class struct enum trait interface type";
    const MODIFIERS: &str = "pub crate export default async static public private protected \
        abstract final unsafe extern";
    let mut out: Vec<String> = Vec::new();
    for line in patch.lines() {
        if out.len() >= max {
            break;
        }
        let text = if line.starts_with("@@") {
            line.splitn(3, "@@").nth(2).unwrap_or("")
        } else if line.starts_with("+++") || line.starts_with("---") {
            continue;
        } else if let Some(rest) = line.strip_prefix(['+', '-']) {
            rest
        } else {
            continue;
        };
        let text = text.trim_start();
        if ["//", "#", "*", "/*"].iter().any(|c| text.starts_with(c)) {
            continue;
        }
        let tokens: Vec<&str> = text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
            .take(6)
            .collect();
        // The keyword leads the line, after declaration modifiers only: prose never matches.
        let is = |list: &str, t: &str| list.split(' ').any(|k| k == t);
        let Some(i) = tokens.iter().position(|t| !is(MODIFIERS, t)) else {
            continue;
        };
        let (Some(name), true) = (tokens.get(i + 1), is(KEYWORDS, tokens[i])) else {
            continue;
        };
        if !out.iter().any(|seen| seen == name) {
            out.push((*name).to_owned());
        }
    }
    out
}

pub(super) fn truncate_str(s: &str, max_chars: usize) -> String {
    let clean = s.trim().replace('\n', " ");
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let mut out: String = clean.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Slice up to `max_lines` (`<= 4096` bytes) of an untouched external caller or callee symbol,
/// screening the path through `is_credential_path` and `classify_path_exclusion` and reading
/// through revision-pinned `read_file_at_revision` (`open_confined` in workspace mode).
// trace:STORY-3120 | ai:antigravity
pub(super) fn slice_external_symbol_body(
    project_root: &Path,
    target_rev: Option<&str>,
    rel_path: &[u8],
    excludes: &[(&str, CompiledGlob)],
    start_line: usize,
    end_line: usize,
    max_lines: usize,
) -> Option<String> {
    const MAX_SLICE_BYTES: usize = 5120;
    // `rel_path` is raw CodeGraph text: encode it so the screened and the
    // opened name are the same bytes. trace:TASK-3869 | ai:claude
    let text =
        read_review_source(project_root, target_rev, &encode_path(rel_path), excludes).ok()??;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() || start_line == 0 || start_line > lines.len() {
        return None;
    }
    let s_idx = start_line - 1;
    let e_idx = end_line.max(start_line).min(lines.len()) - 1;
    let take_count = (e_idx - s_idx + 1).min(max_lines);
    let mut snippet = lines[s_idx..s_idx + take_count].join("\n");
    if e_idx - s_idx + 1 > max_lines {
        snippet.push_str("\n// ... (truncated)");
    }
    if snippet.len() > MAX_SLICE_BYTES {
        let cut = (0..=MAX_SLICE_BYTES)
            .rev()
            .find(|&i| snippet.is_char_boundary(i))
            .unwrap_or(0);
        snippet.truncate(cut);
    }
    if snippet.trim().is_empty() {
        None
    } else {
        Some(snippet)
    }
}

/// Discover and read up to 2 nearest package/dependency manifests (`<= 16 KB` each)
/// for a batch of reviewed files, screening each candidate path through `is_credential_path`
/// and `classify_path_exclusion` and reading via `read_file_at_revision`.
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_batch_dependency_manifests(
    project_root: &Path,
    target_rev: Option<&str>,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(String, String)> {
    const MANIFEST_NAMES: &[&str] = &[
        "pyproject.toml",
        "requirements.txt",
        "package.json",
        "Cargo.toml",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ];
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut candidate_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    candidate_dirs.insert(PathBuf::new());
    for file in batch_files {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            candidate_dirs.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }

    let mut manifests = Vec::new();
    let mut seen_paths = BTreeSet::new();
    for dir in candidate_dirs {
        for &name in MANIFEST_NAMES {
            let rel = if dir.as_os_str().is_empty() {
                name.to_string()
            } else {
                format!("{}/{name}", dir.to_string_lossy())
            };
            if batch_set.contains(rel.as_str()) || !seen_paths.insert(rel.clone()) {
                continue;
            }
            if let Ok(Some(text)) = read_review_source(project_root, target_rev, &rel, excludes) {
                if text.len() <= 16_384 && !text.trim().is_empty() {
                    manifests.push((rel, text));
                }
            }
            if manifests.len() >= 2 {
                return manifests;
            }
        }
    }
    manifests
}

/// Discover lightweight repository coding/security guidelines (`AGENTS.md`, `CLAUDE.md`,
/// `.github/copilot-instructions.md`) nearest to the batch files (deepest directory first),
/// reading strictly from `trusted_base_rev` (never from the untrusted PR head or working tree).
/// When a file exceeds 6 KB, extract the security, validation, testing, and key conventions sections.
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_batch_repo_guidelines(
    project_root: &Path,
    trusted_base_rev: Option<&str>,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(String, String)> {
    const GUIDELINE_NAMES: &[&str] = &["AGENTS.md", "CLAUDE.md", ".github/copilot-instructions.md"];
    let Some(base_rev) = trusted_base_rev else {
        // Fail closed when no trusted base revision exists: never read untrusted checkout guidance.
        return Vec::new();
    };
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut dir_set: BTreeSet<PathBuf> = BTreeSet::new();
    dir_set.insert(PathBuf::new());
    for file in batch_files {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            dir_set.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }
    // Nearest-directory lookup: deepest directory first, then deterministic path order.
    let mut candidate_dirs: Vec<PathBuf> = dir_set.into_iter().collect();
    candidate_dirs.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });

    let mut guidelines = Vec::new();
    let mut seen_paths = BTreeSet::new();
    for dir in candidate_dirs {
        for &name in GUIDELINE_NAMES {
            let rel = if dir.as_os_str().is_empty() {
                name.to_string()
            } else {
                format!("{}/{name}", dir.to_string_lossy().replace('\\', "/"))
            };
            if batch_set.contains(rel.as_str())
                || !seen_paths.insert(rel.clone())
                || aida_core::review_engine::is_credential_path(&rel)
                || aida_core::review_engine::classify_path_exclusion(&rel, excludes).is_some()
            {
                continue;
            }
            if let Ok(Some(text)) = read_file_at_revision_bounded(
                project_root,
                Some(base_rev),
                rel.as_bytes(),
                excludes,
                32_768,
            ) {
                if !text.trim().is_empty() {
                    let excerpt = extract_guideline_invariants(&text);
                    if !excerpt.trim().is_empty() {
                        guidelines.push((rel, excerpt));
                    }
                }
            }
            if !guidelines.is_empty() {
                return guidelines;
            }
        }
    }
    guidelines
}

/// Extract high-signal security, validation, convention, and testing sections from a
/// repository `AGENTS.md` / `CLAUDE.md` file, capped to 6 KB.
// trace:STORY-3120 | ai:antigravity
pub(super) fn extract_guideline_invariants(text: &str) -> String {
    const MAX_EXCERPT_BYTES: usize = 6_144;
    if text.len() <= MAX_EXCERPT_BYTES {
        return text.to_string();
    }
    let priority_keywords = [
        "security",
        "convention",
        "validation",
        "testing",
        "error",
        "rule",
        "invariant",
        "guideline",
        "quality",
    ];
    let mut sections: Vec<(bool, String)> = Vec::new();
    let mut current_header = String::new();
    let mut current_body = String::new();
    for line in text.lines() {
        if line.starts_with("## ") || line.starts_with("### ") {
            if !current_header.is_empty() || !current_body.trim().is_empty() {
                let lower = current_header.to_ascii_lowercase();
                let is_priority = priority_keywords.iter().any(|k| lower.contains(k));
                sections.push((
                    is_priority,
                    format!("{current_header}\n{}", current_body.trim_end()),
                ));
            }
            current_header = line.to_string();
            current_body.clear();
        } else {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }
    if !current_header.is_empty() || !current_body.trim().is_empty() {
        let lower = current_header.to_ascii_lowercase();
        let is_priority = priority_keywords.iter().any(|k| lower.contains(k));
        sections.push((
            is_priority,
            format!("{current_header}\n{}", current_body.trim_end()),
        ));
    }
    let mut out = String::new();
    for (prio, sec) in sections.iter().filter(|(p, _)| *p) {
        let _ = prio;
        if out.len() + sec.len() + 2 <= MAX_EXCERPT_BYTES {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(sec);
        }
    }
    for (prio, sec) in sections.iter().filter(|(p, _)| !*p) {
        let _ = prio;
        if out.len() + sec.len() + 2 <= MAX_EXCERPT_BYTES {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(sec);
        }
    }
    if out.is_empty() {
        text.chars().take(MAX_EXCERPT_BYTES).collect()
    } else {
        out
    }
}

/// When a batch modifies or adds test files (`*test*`, `*spec*`), discover sibling test
/// runner index / entrypoint files (such as `tests/index.ts`, `tests/index.js`, or
/// `scripts/test.ts`) so the reviewer can detect unregistered test modules.
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_batch_test_entrypoints(
    project_root: &Path,
    target_rev: Option<&str>,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(String, String)> {
    let has_test_file = batch_files.iter().any(|f| {
        let lower = f.to_ascii_lowercase();
        lower.contains("test") || lower.contains("spec")
    });
    if !has_test_file {
        return Vec::new();
    }
    const TEST_ENTRYPOINT_SUFFIXES: &[&str] = &[
        "tests/index.ts",
        "tests/index.js",
        "test/index.ts",
        "test/index.js",
        "__tests__/index.ts",
        "scripts/test.ts",
        "scripts/test.js",
    ];
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut candidate_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    candidate_dirs.insert(PathBuf::new());
    for file in batch_files {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            candidate_dirs.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }

    let mut entrypoints = Vec::new();
    let mut seen_paths = BTreeSet::new();
    for dir in candidate_dirs {
        for &suffix in TEST_ENTRYPOINT_SUFFIXES {
            let rel = if dir.as_os_str().is_empty() {
                suffix.to_string()
            } else {
                format!("{}/{suffix}", dir.to_string_lossy().replace('\\', "/"))
            };
            if batch_set.contains(rel.as_str())
                || !seen_paths.insert(rel.clone())
                || aida_core::review_engine::is_credential_path(&rel)
                || aida_core::review_engine::classify_path_exclusion(&rel, excludes).is_some()
            {
                continue;
            }
            if let Ok(Some(text)) =
                read_file_at_revision(project_root, target_rev, rel.as_bytes(), excludes)
            {
                if text.len() <= 12_288 && !text.trim().is_empty() {
                    entrypoints.push((rel, text));
                }
            }
            if entrypoints.len() >= 2 {
                return entrypoints;
            }
        }
    }
    entrypoints
}

/// Extract HTTP route/endpoint path prefixes from `batch_diff_prompt` (e.g. `"/admin/audit/"`
/// or `"/api/v1/"`) and attach up to 3 matching 30-line handler/caller slices from other
/// changed files in `content_cache` outside `batch_files`.
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_cross_batch_route_matches(
    batch_diff_prompt: &str,
    batch_files: &[String],
    content_cache: &BTreeMap<String, String>,
) -> Vec<(String, String, usize, String)> {
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    if content_cache.len() <= batch_set.len() {
        return Vec::new();
    }
    let mut routes = BTreeSet::new();
    for line in batch_diff_prompt.lines() {
        if !line.starts_with('+') && !line.starts_with('-') {
            continue;
        }
        for delim in ['"', '\'', '`'] {
            let mut rest = line;
            while let Some(idx) = rest.find(delim) {
                let after = &rest[idx + 1..];
                let Some(end) = after.find(delim) else { break };
                let token = &after[..end];
                if token.starts_with('/')
                    && !token.starts_with("//")
                    && token.len() >= 6
                    && token.len() <= 80
                    && token[1..].contains('/')
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "/_-.:{}$".contains(c))
                {
                    let prefix = token
                        .split(['{', '$', ':'])
                        .next()
                        .unwrap_or(token)
                        .trim_end_matches('/');
                    if prefix.len() >= 6 && prefix[1..].contains('/') {
                        routes.insert(prefix.to_string());
                    }
                }
                rest = &after[end + 1..];
            }
        }
    }
    if routes.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (other_path, other_body) in content_cache {
        if batch_set.contains(other_path.as_str()) {
            continue;
        }
        let lines: Vec<&str> = other_body.lines().collect();
        for route in &routes {
            if let Some(hit_idx) = lines.iter().position(|l| l.contains(route.as_str())) {
                let start = hit_idx.saturating_sub(5);
                let end = (hit_idx + 25).min(lines.len());
                let snippet = lines[start..end].join("\n");
                matches.push((route.clone(), other_path.clone(), start + 1, snippet));
                if matches.len() >= 3 {
                    return matches;
                }
            }
        }
    }
    matches
}
