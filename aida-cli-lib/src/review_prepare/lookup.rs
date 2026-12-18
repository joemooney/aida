// trace:STORY-4150 | ai:codex
use super::*;

/// Bounded JSON request emitted by the confined Pass-0 lookup call.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Default, Deserialize)]
pub(super) struct Pass0LookupRequest {
    #[serde(default)]
    pub(super) lookup_files: Vec<String>,
    #[serde(default)]
    pub(super) lookup_grep: Vec<String>,
}

/// Prompt prefix for confined, zero-tool Pass-0 cross-file context discovery.
// trace:STORY-3120 | ai:antigravity
const LOOKUP_PROMPT_HEAD: &str = "\
You are preparing read-only cross-file context BEFORE a code review.\n\
Given the diff batch and list of other modified files below, identify up to 4 repository \
files and up to 4 literal code patterns (fixed-string `git grep -F`) from OUTSIDE this \
batch that a reviewer needs to see in order to:\n\
1. Verify parent/base classes, shared types, interfaces, or sibling API usage conventions \
(for example `CreateCredential(`, `class OmniBaseEntity`, or an imported helper), OR\n\
2. Check downstream consumers or fallbacks in other files/batches so valid behavior is not \
misreported as a bug.\n\n\
Rules:\n\
- Request ONLY repository-relative source/config paths or literal identifier/call patterns \
(4-80 chars, no regex).\n\
- Never request secrets, `.env`, keys, lockfiles, or host paths.\n\
- Keep requests minimal and targeted; return empty arrays if the diff is self-contained.\n\
- Reply with ONLY valid JSON in this exact shape:\n\
  {\"lookup_files\": [\"path/to/file.ts\"], \"lookup_grep\": [\"CreateCredential(\", \"class BaseEntity\"]}\n\n";

/// True when a batch contains at least one code/config file that can benefit from
/// cross-file lookup (skips pure Markdown/plaintext documentation batches).
// trace:STORY-3120 | ai:antigravity
pub(super) fn batch_needs_pass0_lookup(files: &[String]) -> bool {
    files.iter().any(|p| {
        let lower = p.to_ascii_lowercase();
        !lower.ends_with(".md")
            && !lower.ends_with(".mdx")
            && !lower.ends_with(".txt")
            && !lower.ends_with(".rst")
    })
}

/// Compact input for Pass-0: keeps diffs and the PR-wide file manifest, strips
/// bulky full-file attachments, and caps the payload so Pass-0 stays fast.
// trace:STORY-3120 | ai:antigravity
pub(super) fn compact_lookup_input(context: &str) -> String {
    const MAX_PASS0_INPUT_BYTES: usize = 24_576;
    let body = context
        .split("### Target File Context:")
        .next()
        .unwrap_or(context);
    let mut out =
        String::with_capacity(LOOKUP_PROMPT_HEAD.len() + body.len().min(MAX_PASS0_INPUT_BYTES));
    out.push_str(LOOKUP_PROMPT_HEAD);
    if body.len() <= MAX_PASS0_INPUT_BYTES {
        out.push_str(body);
    } else {
        let mut end = MAX_PASS0_INPUT_BYTES;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&body[..end]);
        out.push_str("\n... (truncated for Pass-0 lookup)\n");
    }
    out
}

/// What each batch already carries, for Pass-0 dedup and challenger evidence: main's
/// context (cross-batch context off), never an inserted body, so a heading or path
/// quoted inside one is not an attachment. `None` when the feature is off.
// trace:STORY-4198 | ai:claude
pub(super) fn attached_contexts(
    batches: &[ReviewBatch],
    cross_batch: bool,
    mut prompt: impl FnMut(&ReviewBatch, (bool, bool)) -> Result<String>,
) -> Result<Vec<Option<String>>> {
    let base = |b| cross_batch.then(|| prompt(b, (true, false))).transpose();
    batches.iter().map(base).collect()
}

/// Avoid duplicating files or grep blocks already injected deterministically.
// trace:STORY-3120 | ai:antigravity trace:STORY-4198 | ai:claude
pub(super) fn drop_attached_lookups(req: &mut Pass0LookupRequest, attached: &str) {
    let has = |head: &str, s: &str| attached.contains(&format!("### {head} `{s}`"));
    req.lookup_files
        .retain(|f| !has("Imported Reference File", f));
    req.lookup_grep.retain(|q| !has("Grep Match", q));
}

/// Pass-0 jobs within `max` batches and 96 KiB, built as with cross-batch context off.
// trace:STORY-3120 | ai:antigravity trace:STORY-4198 | ai:claude
pub(super) fn pass0_lookup_jobs(
    batches: &[ReviewBatch],
    contexts: &[String],
    (max, cross_batch): (usize, bool),
    mut prompt: impl FnMut(&ReviewBatch, (bool, bool)) -> Result<String>,
) -> Result<Vec<(usize, String)>> {
    let (mut total, mut jobs) = (0usize, Vec::new());
    let eligible =
        |(_, b): &(_, &ReviewBatch)| b.chunk.is_none() && batch_needs_pass0_lookup(&b.files);
    for (i, b) in batches.iter().enumerate().filter(eligible).take(max) {
        let rebuilt = cross_batch.then(|| prompt(b, (true, false))).transpose()?;
        let input = compact_lookup_input(rebuilt.as_ref().unwrap_or(&contexts[i]));
        if total + input.len() > 96 * 1024 {
            break;
        }
        total += input.len();
        jobs.push((i, input));
    }
    Ok(jobs)
}

/// Extract a bounded `Pass0LookupRequest` from raw runner output. Returns an empty
/// request on malformed or non-lookup JSON so Pass-0 always fails open safely.
// trace:STORY-3120 | ai:antigravity
pub(super) fn parse_pass0_lookup_request(raw: &str) -> Pass0LookupRequest {
    let trimmed = raw.trim();
    let candidate = if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end >= start {
                &trimmed[start..=end]
            } else {
                return Pass0LookupRequest::default();
            }
        } else {
            return Pass0LookupRequest::default();
        }
    } else {
        return Pass0LookupRequest::default();
    };
    serde_json::from_str::<Pass0LookupRequest>(candidate).unwrap_or_default()
}

pub(super) fn is_safe_lookup_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('`');
    if trimmed.is_empty()
        || trimmed.len() > 260
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.contains('\0')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return None;
    }
    let norm = trimmed.replace('\\', "/");
    let norm = norm.strip_prefix("./").unwrap_or(&norm);
    if norm.is_empty()
        || Path::new(norm).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        })
    {
        return None;
    }
    Some(norm.to_owned())
}

fn is_valid_lookup_grep(raw: &str) -> Option<&str> {
    let q = raw.trim();
    if q.len() < 4
        || q.len() > 80
        || q.bytes().any(|b| b < 0x20 || b == 0x7f)
        || q.starts_with("--")
    {
        return None;
    }
    let lower = q.to_ascii_lowercase();
    const GENERIC: &[&str] = &[
        "return", "const", "import", "export", "function", "class", "struct", "async", "await",
        "error", "true", "false", "null", "none", "self", "this", "public", "private", "default",
    ];
    if GENERIC.contains(&lower.as_str()) {
        return None;
    }
    Some(q)
}

pub(super) fn is_test_like_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || lower.starts_with("test/")
        || lower.starts_with("tests/")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.rs")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.js")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.js")
}

/// Deterministically fulfill a `Pass0LookupRequest` on the host using ONLY
/// git-tracked blobs at `target_rev`, strictly screening every requested file and
/// grep match through `classify_raw_path_exclusion` (credentials, substrate,
/// generated/lockfiles, and user excludes) and hard byte caps.
// trace:STORY-3120 | ai:antigravity
pub(super) fn fulfill_pass0_lookup_request(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
    req: &Pass0LookupRequest,
) -> String {
    const MAX_LOOKUP_FILES: usize = 4;
    const MAX_LOOKUP_GREP: usize = 4;
    const MAX_PER_FILE_BYTES: usize = 6_144;
    const MAX_HITS_PER_GREP: usize = 2;
    const MAX_TOTAL_BYTES: usize = 14_336;

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let batch_dirs: BTreeSet<&str> = batch_files
        .iter()
        .filter_map(|p| Path::new(p).parent().and_then(Path::to_str))
        .collect();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;

    // 1. Requested repository-relative files (git-tracked at `target_rev` only).
    for raw_path in req.lookup_files.iter().take(MAX_LOOKUP_FILES) {
        if total_bytes >= MAX_TOTAL_BYTES {
            break;
        }
        let Some(path) = is_safe_lookup_path(raw_path) else {
            continue;
        };
        if batch_set.contains(path.as_str()) || !seen_files.insert(path.clone()) {
            continue;
        }
        if aida_core::review_engine::classify_raw_path_exclusion(path.as_bytes(), excludes)
            .is_some()
        {
            continue;
        }
        let Ok(Some(text)) = read_file_at_revision_bounded(
            root,
            Some(target_rev),
            path.as_bytes(),
            excludes,
            LOOKUP_BLOB_BYTES_CAP,
        ) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
        let cap = MAX_PER_FILE_BYTES.min(remaining);
        if cap < 256 {
            break;
        }
        let snippet = if text.len() <= cap {
            text
        } else {
            let mut end = cap;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}\n... (truncated at {cap} bytes)\n", &text[..end])
        };
        let block = format!(
            "### Requested File: {}\n{}\n",
            code_span(&path),
            fenced(&snippet)
        );
        total_bytes += block.len();
        sections.push(block);
    }

    // 2. Literal fixed-string `git grep -F` lookups against `target_rev` (tracked blobs only).
    let mut seen_greps: BTreeSet<String> = BTreeSet::new();
    for raw_query in req.lookup_grep.iter().take(MAX_LOOKUP_GREP) {
        if total_bytes >= MAX_TOTAL_BYTES {
            break;
        }
        let Some(query) = is_valid_lookup_grep(raw_query) else {
            continue;
        };
        if !seen_greps.insert(query.to_owned()) {
            continue;
        }
        let args: Vec<&OsStr> = vec![
            OsStr::new("grep"),
            OsStr::new("-n"),
            OsStr::new("-z"),
            OsStr::new("-I"),
            OsStr::new("-F"),
            OsStr::new("-m"),
            OsStr::new("3"),
            OsStr::new("-e"),
            OsStr::new(query),
            OsStr::new(target_rev),
        ];
        let Ok((bytes, _)) =
            git_bytes_bounded(root, &args, LOOKUP_GREP_BYTES_CAP, LOOKUP_GIT_TIMEOUT)
        else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let mut candidates: Vec<(bool, bool, String, usize, String)> = Vec::new();
        let mut seen_hit_files: BTreeSet<String> = BTreeSet::new();
        for (path, line_no, matched_line) in parse_screened_grep(&bytes, target_rev, excludes) {
            if batch_set.contains(path)
                || seen_files.contains(path)
                || !seen_hit_files.insert(path.to_owned())
            {
                continue;
            }
            let same_dir = Path::new(path)
                .parent()
                .and_then(Path::to_str)
                .is_some_and(|dir| batch_dirs.contains(dir));
            candidates.push((
                is_test_like_path(path),
                !same_dir,
                path.to_owned(),
                line_no,
                matched_line,
            ));
        }
        // Prefer production source files (and sibling files in the same directory)
        // before test files, then deterministic path order.
        candidates.sort();
        for (_, _, path, line_no, matched_line) in candidates.into_iter().take(MAX_HITS_PER_GREP) {
            if total_bytes >= MAX_TOTAL_BYTES {
                break;
            }
            let Ok(Some((text, truncated))) = read_file_at_revision_bounded_status(
                root,
                Some(target_rev),
                path.as_bytes(),
                excludes,
                LOOKUP_BLOB_BYTES_CAP,
            ) else {
                continue;
            };
            let lines: Vec<&str> = text.lines().collect();
            if lines.is_empty() {
                continue;
            }
            let complete_len = if truncated && !text.ends_with('\n') {
                lines.len().saturating_sub(1)
            } else {
                lines.len()
            };
            let complete_lines = &lines[..complete_len];
            // trace:BUG-2856 | ai:antigravity
            let (start, end, snippet) = if let Some((start, end, window)) =
                slice_line_window(complete_lines, line_no, 16, 10)
            {
                let mut s = String::new();
                for (offset, l) in window.iter().enumerate() {
                    s.push_str(&format!("{:>5}: {l}\n", start + offset));
                }
                (start, end, s)
            } else {
                let preview = truncate_lookup_line_around(&matched_line, 240, Some(query));
                if preview.trim().is_empty() {
                    continue;
                }
                (line_no, line_no, format!("{line_no:>5}: {preview}\n"))
            };
            let block = format!(
                "### Grep Match {} in {} (lines {start}-{end})\n{}\n",
                code_span(query),
                code_span(&path),
                fenced(&snippet)
            );
            if total_bytes + block.len() > MAX_TOTAL_BYTES {
                break;
            }
            total_bytes += block.len();
            sections.push(block);
        }
    }

    if sections.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "## Requested Cross-File Context (Host-Brokered, Read-Only)\n\
         Screened git-tracked repository snippets fetched by AIDA on the host to verify base \
         types, sibling API conventions, and cross-batch consumers:\n\n",
    );
    for section in sections {
        out.push_str(&section);
    }
    out
}

/// Deterministic post-Finder host lookup for Pass-2 Challenger: extracts distinctive
/// backticked patterns/identifiers, non-backticked high-severity symbols, relative paths,
/// and cross-batch modified sibling files referenced in Pass-1's candidate findings so
/// Challenger can verify cross-batch claims instead of dismissing unseen layers.
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_challenger_evidence_for_findings(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
    content_cache: &BTreeMap<String, String>,
    rows: &[RawReviewFinding],
    existing_context: &str,
) -> String {
    const MAX_BYTES: usize = 10_240;
    const MAX_CACHE_SIBLINGS: usize = 2;
    const MAX_CACHE_FILE_BYTES: usize = 4_096;
    const STOP_WORDS: &[&str] = &[
        "about", "after", "before", "because", "between", "batch", "change", "check", "class",
        "could", "default", "error", "existing", "field", "first", "function", "guard", "handle",
        "index", "input", "issue", "method", "module", "other", "output", "request", "response",
        "result", "return", "should", "state", "struct", "their", "there", "using", "value",
        "where", "which", "while", "without", "would",
    ];

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes: usize = 0;

    // 1. Cross-batch modified sibling files from `content_cache` whose file stem appears
    //    as a word in a candidate finding's message (e.g. "encryption layer" -> `encryption.rs`).
    let mut message_words: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        for word in row
            .message
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        {
            let lower = word.to_ascii_lowercase();
            if lower.len() >= 5 && !STOP_WORDS.contains(&lower.as_str()) {
                message_words.insert(lower);
            }
        }
    }
    if !message_words.is_empty() && !content_cache.is_empty() {
        let mut matched_paths: Vec<(bool, String)> = Vec::new();
        for path in content_cache.keys() {
            if batch_set.contains(path.as_str())
                || is_test_like_path(path)
                || existing_context.contains(&format!("### Imported Reference File `{path}`"))
                || existing_context.contains(&format!("### Target File Context: `{path}`"))
                || aida_core::review_engine::classify_raw_path_exclusion(path.as_bytes(), excludes)
                    .is_some()
            {
                continue;
            }
            let stem = Path::new(path)
                .file_stem()
                .and_then(OsStr::to_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if stem.len() >= 5
                && !STOP_WORDS.contains(&stem.as_str())
                && message_words.contains(&stem)
            {
                let same_prefix = batch_files.iter().any(|b| {
                    let b_top = b.split('/').next().unwrap_or("");
                    let p_top = path.split('/').next().unwrap_or("");
                    !b_top.is_empty() && b_top == p_top
                });
                matched_paths.push((!same_prefix, path.clone()));
            }
        }
        matched_paths.sort();
        for (_, path) in matched_paths.into_iter().take(MAX_CACHE_SIBLINGS) {
            let Some(body) = content_cache.get(&path) else {
                continue;
            };
            if body.trim().is_empty() {
                continue;
            }
            let snippet = if body.len() <= MAX_CACHE_FILE_BYTES {
                body.clone()
            } else {
                let half = MAX_CACHE_FILE_BYTES / 2;
                let mut head_end = half;
                while head_end > 0 && !body.is_char_boundary(head_end) {
                    head_end -= 1;
                }
                let mut tail_start = body.len().saturating_sub(half);
                while tail_start < body.len() && !body.is_char_boundary(tail_start) {
                    tail_start += 1;
                }
                format!(
                    "{}\n// ... (middle truncated) ...\n{}",
                    &body[..head_end],
                    &body[tail_start..]
                )
            };
            let block = format!(
                "### Cross-Batch Modified File {}\n{}\n",
                code_span(&path),
                fenced(&snippet)
            );
            if total_bytes + block.len() <= MAX_BYTES {
                total_bytes += block.len();
                sections.push(block);
            }
        }
    }

    // 2. Backticked paths, query suffixes (`*.svg?raw`), and distinctive symbols (plus
    //    unbackticked CamelCase/snake_case symbols on `high`/`critical` findings).
    let mut lookup_files = Vec::new();
    let mut lookup_grep = Vec::new();
    let mut seen_files = BTreeSet::new();
    let mut seen_greps = BTreeSet::new();

    for row in rows {
        let text = &row.message;
        let mut rest = text.as_str();
        while let Some((_, after_open)) = rest.split_once('`') {
            let Some((span, after_close)) = after_open.split_once('`') else {
                break;
            };
            rest = after_close;
            let token = span.trim();
            if token.len() < 4 || token.len() > 80 {
                continue;
            }
            if token.contains('/') && !token.contains('*') && !token.contains(' ') {
                if let Some(safe) = is_safe_lookup_path(token) {
                    if !existing_context.contains(&safe) && seen_files.insert(safe.clone()) {
                        lookup_files.push(safe);
                    }
                }
            } else if let Some(idx) = token.find('?') {
                // Resource query suffixes like `*.svg?raw` -> grep `?raw`
                let suffix = &token[idx..];
                if suffix.len() >= 4
                    && suffix.len() <= 24
                    && !suffix.contains(' ')
                    && seen_greps.insert(suffix.to_owned())
                {
                    lookup_grep.push(suffix.to_owned());
                }
            } else if is_valid_lookup_grep(token).is_some()
                && !token.contains(' ')
                && !token.contains('*')
                && (token.contains('_') || token.bytes().skip(1).any(|b| b.is_ascii_uppercase()))
                && token.len() >= 8
                && !existing_context.contains(&format!("### Grep Match `{token}`"))
                && seen_greps.insert(token.to_owned())
            {
                lookup_grep.push(token.to_owned());
            }
        }
        if matches!(
            row.severity.to_ascii_lowercase().as_str(),
            "high" | "critical"
        ) {
            for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                if word.len() >= 10
                    && word.len() <= 48
                    && (word.contains('_')
                        || (word.as_bytes()[0].is_ascii_alphabetic()
                            && word.bytes().skip(1).any(|b| b.is_ascii_uppercase())))
                    && is_valid_lookup_grep(word).is_some()
                    && !existing_context.contains(&format!("### Grep Match `{word}`"))
                    && seen_greps.insert(word.to_owned())
                {
                    lookup_grep.push(word.to_owned());
                }
            }
        }
    }

    if !lookup_files.is_empty() || !lookup_grep.is_empty() {
        let req = Pass0LookupRequest {
            lookup_files,
            lookup_grep,
        };
        let fetched = fulfill_pass0_lookup_request(root, target_rev, batch_files, excludes, &req);
        if !fetched.is_empty() {
            let body = fetched
                .split_once("\n\n")
                .map(|(_, rest)| rest)
                .unwrap_or(&fetched);
            let remaining = MAX_BYTES.saturating_sub(total_bytes);
            if remaining >= 256 {
                let capped = if body.len() <= remaining {
                    body.to_owned()
                } else {
                    let mut end = remaining;
                    while end > 0 && !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}\n... (truncated)\n", &body[..end])
                };
                sections.push(capped);
            }
        }
    }

    if sections.is_empty() {
        return String::new();
    }
    let body = sections.join("\n");
    format!(
        "\n## Host-Fetched Cross-File Verification Evidence (Read-Only)\n\
         Verify whether these screened cross-batch files and consumer/fallback snippets confirm \
         or refute the candidate findings above:\n\n{body}"
    )
}
