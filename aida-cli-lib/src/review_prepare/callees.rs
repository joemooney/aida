// trace:STORY-4150 | ai:codex
use super::*;

/// True when `line` looks like a function/method declaration for `name` (not a call site)
/// across Go, Rust, C#, Java, Kotlin, TypeScript/JavaScript, Python, PHP, and C/C++.
// trace:STORY-3120 | ai:antigravity
fn is_function_definition_line(line: &str, name: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('#')
        || trimmed.starts_with("--")
    {
        return false;
    }
    let needle_paren = format!("{name}(");
    let needle_gen = format!("{name}<");
    let pos = trimmed.find(&needle_paren).or_else(|| {
        trimmed
            .find(&needle_gen)
            .filter(|&p| trimmed[p..].contains('('))
    });
    let Some(pos) = pos else {
        return false;
    };
    let prefix = &trimmed[..pos];
    if let Some(prev) = prefix.as_bytes().last() {
        if prev.is_ascii_alphanumeric() || *prev == b'_' || *prev == b'.' || *prev == b'>' {
            return false;
        }
    }
    if prefix.ends_with("->") || prefix.ends_with("?.") || prefix.ends_with("::") {
        return false;
    }
    const DECL_PREFIXES: &[&str] = &[
        "func ",
        "fn ",
        "pub ",
        "pub(",
        "async ",
        "def ",
        "function ",
        "export ",
        "private ",
        "protected ",
        "public ",
        "internal ",
        "static ",
        "override ",
        "virtual ",
        "abstract ",
        "sealed ",
        "extern ",
        "suspend ",
        "fun ",
        "inline ",
        "constexpr ",
    ];
    if DECL_PREFIXES.iter().any(|kw| trimmed.starts_with(kw)) {
        return true;
    }
    if (trimmed.starts_with("const ") || trimmed.starts_with("let "))
        && (trimmed.contains("=>") || trimmed.contains("= function"))
    {
        return true;
    }
    // Bare method definition inside a class/impl (e.g. TS/JS/C++ `renderShape(x) {`).
    if !trimmed.contains(';')
        && (trimmed.ends_with('{') || trimmed.ends_with(')') || trimmed.ends_with("=>"))
        && !prefix.contains('=')
        && !prefix.contains('(')
        && !prefix.contains('.')
        && !trimmed.starts_with("if ")
        && !trimmed.starts_with("if(")
        && !trimmed.starts_with("for ")
        && !trimmed.starts_with("for(")
        && !trimmed.starts_with("while ")
        && !trimmed.starts_with("while(")
        && !trimmed.starts_with("switch ")
        && !trimmed.starts_with("return ")
        && !trimmed.starts_with("await ")
        && !trimmed.starts_with("throw ")
        && !trimmed.starts_with("new ")
    {
        return true;
    }
    false
}

/// Extract distinctive called function/method identifiers (`fooBar(`, `x.FooBar(`) from source lines.
// trace:STORY-3120 | ai:antigravity
fn extract_called_identifiers<'a>(
    lines: impl Iterator<Item = &'a str>,
    min_len: usize,
    require_multi_word: bool,
) -> Vec<String> {
    const COMMON_CALLEES: &[&str] = &[
        "return",
        "switch",
        "select",
        "sizeof",
        "typeof",
        "string",
        "format",
        "append",
        "delete",
        "assert",
        "expect",
        "println",
        "printf",
        "sprintf",
        "errorf",
        "fprintf",
        "unwrap",
        "toString",
        "toLowerCase",
        "toUpperCase",
        "indexOf",
        "lastIndexOf",
        "forEach",
        "substring",
        "startsWith",
        "endsWith",
        "replaceAll",
        "trimStart",
        "trimEnd",
        "padStart",
        "padEnd",
        "isEmpty",
        "IsNullOrEmpty",
        "IsNullOrWhiteSpace",
        "GetBytes",
        "WriteLine",
        "ReadLine",
        "ToArray",
        "ToList",
        "ToString",
        "ContainsKey",
        "TryGetValue",
        "GetOrDefault",
        "addEventListener",
        "removeEventListener",
        "querySelector",
        "createElement",
        "getElementById",
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "hasOwnProperty",
        "defineProperty",
        "stringify",
        "preventDefault",
        "stopPropagation",
        "toHaveBeenCalled",
        "toHaveBeenCalledWith",
        "toStrictEqual",
        "toEqual",
        "toContain",
        "assertEquals",
        "assertTrue",
        "assertFalse",
        "assertNotNull",
        "unwrap_or",
        "unwrap_or_else",
        "ok_or_else",
        "push_str",
        "starts_with",
        "ends_with",
        "strip_prefix",
        "strip_suffix",
        "to_string",
        "to_owned",
        "as_bytes",
        "is_empty",
        "iter_mut",
        "into_iter",
        "filter_map",
    ];
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for line in lines {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let end = i;
                let followed_by_call = i < bytes.len() && bytes[i] == b'(';
                if followed_by_call && end > start {
                    let name = &line[start..end];
                    let is_multi_word =
                        name.contains('_') || name.bytes().skip(1).any(|b| b.is_ascii_uppercase());
                    if name.len() >= min_len
                        && name.len() <= 56
                        && (!require_multi_word || is_multi_word)
                        && !COMMON_CALLEES.contains(&name)
                        && seen.insert(name.to_owned())
                    {
                        out.push(name.to_owned());
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    out
}

/// For a large file split across multiple patch windows, attach bounded bodies of same-file
/// helpers/methods called from this window whose definitions live outside `part.start..=part.end`.
/// Prevents split-window blindness (for example a lock/unlock in window 1 calling a helper in
/// window 2 that reads shared fields without holding the lock).
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_cross_window_same_file_helpers(
    path: &str,
    part: &PatchWindow,
    full_text: &str,
) -> String {
    const MAX_HELPERS: usize = 12;
    const MAX_HELPER_LINES: usize = 55;
    const MAX_TOTAL_BYTES: usize = 10_240;

    let called = extract_called_identifiers(
        part.body
            .lines()
            .filter_map(|l| l.strip_prefix('+').or_else(|| l.strip_prefix(' '))),
        6,
        true,
    );
    if called.is_empty() {
        return String::new();
    }
    let called_set: BTreeSet<&str> = called.iter().map(String::as_str).collect();
    let all_lines: Vec<&str> = full_text.lines().collect();
    if all_lines.is_empty() {
        return String::new();
    }

    let mut sections: Vec<String> = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let mut total_bytes = 0usize;

    for (idx, line) in all_lines.iter().enumerate() {
        if sections.len() >= MAX_HELPERS || total_bytes >= MAX_TOTAL_BYTES {
            break;
        }
        let line_no = idx + 1;
        if line_no >= part.start && line_no <= part.end {
            continue;
        }
        let matched = called_set
            .iter()
            .copied()
            .find(|name| !seen_names.contains(*name) && is_function_definition_line(line, name));
        let Some(name) = matched else {
            continue;
        };
        seen_names.insert(name.to_owned());

        let base_indent = line.len() - line.trim_start().len();
        let mut snippet = String::new();
        let mut saw_open_brace = false;
        let end_idx = (idx + MAX_HELPER_LINES).min(all_lines.len());
        for (j, body_line) in all_lines[idx..end_idx].iter().enumerate() {
            let cur_no = idx + j + 1;
            snippet.push_str(&format!("L{cur_no}: {body_line}\n"));
            if body_line.contains('{') {
                saw_open_brace = true;
            }
            if j > 0 && saw_open_brace {
                let t = body_line.trim();
                let ind = body_line.len() - body_line.trim_start().len();
                if t == "}" && ind <= base_indent {
                    break;
                }
            }
        }
        let block = format!(
            "### Helper `{name}` in {} (starting line {line_no})\n{}\n",
            code_span(path),
            fenced(&snippet)
        );
        if total_bytes + block.len() > MAX_TOTAL_BYTES {
            let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
            if remaining >= 256 {
                let mut cut = remaining;
                while cut > 0 && !block.is_char_boundary(cut) {
                    cut -= 1;
                }
                sections.push(format!("{}\n... (truncated)\n", &block[..cut]));
            }
            break;
        }
        total_bytes += block.len();
        sections.push(block);
    }

    if sections.is_empty() {
        return String::new();
    }
    format!(
        "## Same-File Helper Definitions Outside This Window (Read-Only Reference)\n\
         The functions/methods below are defined elsewhere in {} and called from this window. \
         Verify lock/unlock discipline, state mutation, and error handling across the call boundary:\n\n{}",
        code_span(path),
        sections.join("\n")
    )
}

/// Safely extract a 1-based line window around `line_no` within `lines`,
/// returning `None` when `line_no` is 0 or lies past `lines.len()` (for example
/// when a `git grep` match falls past a bounded `LOOKUP_BLOB_BYTES_CAP` prefix read).
// trace:BUG-2856 | ai:antigravity
pub(super) fn slice_line_window<'a>(
    lines: &'a [&'a str],
    line_no: usize,
    before: usize,
    after: usize,
) -> Option<(usize, usize, &'a [&'a str])> {
    if lines.is_empty() || line_no == 0 || line_no > lines.len() {
        return None;
    }
    let start = line_no.saturating_sub(before).max(1);
    let end = line_no.saturating_add(after).min(lines.len());
    Some((start, end, &lines[start - 1..end]))
}

/// Safely extract up to `max_lines` 1-based lines starting `before` lines before
/// `line_no` (clamped to line 1), preserving the full `max_lines` window even when
/// `line_no` is near the top of the file. Returns `None` when `line_no` is 0 or
/// lies past `lines.len()`.
// trace:BUG-2856 | ai:antigravity
pub(super) fn slice_line_window_capped<'a>(
    lines: &'a [&'a str],
    line_no: usize,
    before: usize,
    max_lines: usize,
) -> Option<(usize, usize, &'a [&'a str])> {
    if lines.is_empty() || line_no == 0 || line_no > lines.len() || max_lines == 0 {
        return None;
    }
    let start = line_no.saturating_sub(before).max(1);
    let end = start
        .saturating_add(max_lines.saturating_sub(1))
        .min(lines.len());
    Some((start, end, &lines[start - 1..end]))
}

/// Collapse a single `git grep` fallback line to a bounded one-line preview of at
/// most `max_bytes` UTF-8 bytes (including any `...` truncation markers) when the
/// matching line falls past or is cut by the `LOOKUP_BLOB_BYTES_CAP` blob prefix.
/// When `needle` lies past the leading preview window, centers the bounded preview
/// around `needle` so the matched text itself is preserved.
// trace:BUG-2856 | ai:antigravity
pub(super) fn truncate_lookup_line_around(
    raw: &str,
    max_bytes: usize,
    needle: Option<&str>,
) -> String {
    const MARKER: &str = "...";
    let single = raw.trim_end_matches(['\r', '\n']);
    if single.len() <= max_bytes {
        return single.to_owned();
    }
    if max_bytes <= MARKER.len() {
        let mut cut = max_bytes;
        while cut > 0 && !single.is_char_boundary(cut) {
            cut -= 1;
        }
        return single[..cut].to_owned();
    }
    if let Some(n) = needle.filter(|n| !n.is_empty()) {
        if let Some(pos) = single.find(n) {
            let prefix_budget = max_bytes - MARKER.len();
            if pos + n.len() > prefix_budget && max_bytes > MARKER.len() * 2 {
                let inner_budget = max_bytes - MARKER.len() * 2;
                let lead = inner_budget.saturating_sub(n.len()) / 2;
                let mut lo = pos.saturating_sub(lead);
                while lo < single.len() && !single.is_char_boundary(lo) {
                    lo += 1;
                }
                let mut hi = (lo + inner_budget).min(single.len());
                while hi > lo && !single.is_char_boundary(hi) {
                    hi -= 1;
                }
                return if hi == single.len() {
                    format!("{MARKER}{}", &single[lo..hi])
                } else {
                    format!("{MARKER}{}{MARKER}", &single[lo..hi])
                };
            }
        }
    }
    let mut cut = max_bytes - MARKER.len();
    while cut > 0 && !single.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{MARKER}", &single[..cut])
}

#[cfg(test)]
pub(super) fn truncate_lookup_line(raw: &str, max_bytes: usize) -> String {
    truncate_lookup_line_around(raw, max_bytes, None)
}

/// Parse `git grep -n -z <rev>` records (`<rev>:<path>\0<line>\0<text>\n`) whose path may be
/// shown. A path can contain `:` or a newline, so its NUL is read before any other separator,
/// and the exact path git printed is screened. Parsing stops at a malformed or cut-off record.
// trace:BUG-2856 | ai:claude
pub(super) fn parse_screened_grep<'a>(
    mut bytes: &'a [u8],
    target_rev: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(&'a str, usize, String)> {
    let prefix = format!("{target_rev}:");
    let mut hits = Vec::new();
    while let Some(record) = bytes.strip_prefix(prefix.as_bytes()) {
        let mut fields = record.splitn(3, |&b| b == 0);
        let (Some(path), Some(line_no), Some(rest)) = (fields.next(), fields.next(), fields.next())
        else {
            break;
        };
        let line_no = std::str::from_utf8(line_no)
            .ok()
            .and_then(|n| n.parse().ok());
        let (Some(line_no), Some(end)) = (line_no, rest.iter().position(|&b| b == b'\n')) else {
            break;
        };
        bytes = &rest[end + 1..];
        if raw_review_path_excluded(path, excludes) {
            continue;
        }
        if let Ok(path) = std::str::from_utf8(path) {
            let text = String::from_utf8_lossy(&rest[..end]).into_owned();
            hits.push((path, line_no, text));
        }
    }
    hits
}

/// Deterministic same-directory lookup for unmodified helper/extension definitions
/// called by added lines in this batch (for example C# extension methods like
/// `HexToBytes` in `StringExtensions.cs`, Go package helpers, or Kotlin/Java package
/// utilities). Reads strictly from git-tracked blobs at `target_rev` screened by
/// `classify_raw_path_exclusion`.
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_same_dir_callee_definitions(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
    content_cache: &BTreeMap<String, String>,
    excludes: &[(&str, CompiledGlob)],
    seen_paths: &mut BTreeSet<String>,
) -> String {
    const MAX_CALLEE_CANDIDATES: usize = 40;
    const MAX_MATCHED_FILES: usize = 3;
    const MAX_FILE_FULL_LINES: usize = 80;
    const MAX_SNIPPET_LINES: usize = 60;
    const MAX_TOTAL_BYTES: usize = 5_120;

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let dirs: Vec<String> = batch_files
        .iter()
        .filter(|p| !is_test_like_path(p))
        .filter_map(|p| Path::new(p).parent().and_then(Path::to_str))
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(4)
        .collect();
    if dirs.is_empty() {
        return String::new();
    }

    let added_lines: Vec<&str> = batch_files
        .iter()
        .filter(|p| !is_test_like_path(p))
        .filter_map(|p| patches.get(p))
        .flat_map(|patch| {
            patch
                .lines()
                .filter_map(|l| l.strip_prefix('+').filter(|rest| !rest.starts_with("++")))
        })
        .collect();
    if added_lines.is_empty() {
        return String::new();
    }

    let mut candidates = extract_called_identifiers(added_lines.into_iter(), 7, true);
    // Drop identifiers already defined inside one of this batch's own files.
    candidates.retain(|name| {
        !batch_files.iter().any(|p| {
            content_cache
                .get(p)
                .is_some_and(|body| body.lines().any(|l| is_function_definition_line(l, name)))
        })
    });
    let candidates: Vec<String> = candidates.into_iter().take(MAX_CALLEE_CANDIDATES).collect();
    if candidates.is_empty() {
        return String::new();
    }

    let mut patterns: Vec<String> = Vec::with_capacity(candidates.len());
    for name in &candidates {
        patterns.push(format!("{name}("));
    }
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("grep"),
        OsStr::new("-n"),
        OsStr::new("-z"),
        OsStr::new("-I"),
        OsStr::new("-F"),
        OsStr::new("-m"),
        OsStr::new("3"),
    ];
    for pat in &patterns {
        args.push(OsStr::new("-e"));
        args.push(OsStr::new(pat));
    }
    args.push(OsStr::new(target_rev));
    args.push(OsStr::new("--"));
    for d in &dirs {
        args.push(OsStr::new(d));
    }
    let Ok((bytes, _)) = git_bytes_bounded(root, &args, LOOKUP_GREP_BYTES_CAP, LOOKUP_GIT_TIMEOUT)
    else {
        return String::new();
    };
    let mut matched_defs: Vec<(String, usize, String, String)> = Vec::new();
    let mut matched_file_set: BTreeSet<String> = BTreeSet::new();
    for (path, line_no, text) in parse_screened_grep(&bytes, target_rev, excludes) {
        if matched_defs.len() >= MAX_MATCHED_FILES {
            break;
        }
        // Skip a path that normalizing would turn into a different one.
        let Some(path) = is_safe_lookup_path(path).filter(|safe| safe == path) else {
            continue;
        };
        if batch_set.contains(path.as_str())
            || is_test_like_path(&path)
            || seen_paths.contains(&path)
            || matched_file_set.contains(&path)
        {
            continue;
        }
        let Some(matched_name) = candidates
            .iter()
            .find(|name| is_function_definition_line(&text, name))
        else {
            continue;
        };
        matched_file_set.insert(path.clone());
        matched_defs.push((path, line_no, matched_name.clone(), text));
    }

    if matched_defs.is_empty() {
        return String::new();
    }

    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    for (path, line_no, name, matched_line) in matched_defs {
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
        if text.trim().is_empty() {
            continue;
        }
        seen_paths.insert(path.clone());
        let all_lines: Vec<&str> = text.lines().collect();
        let complete_len = if truncated && !text.ends_with('\n') {
            all_lines.len().saturating_sub(1)
        } else {
            all_lines.len()
        };
        let complete_lines = &all_lines[..complete_len];
        // trace:BUG-2856 | ai:antigravity
        let snippet = if !truncated
            && all_lines.len() <= MAX_FILE_FULL_LINES
            && line_no > 0
            && line_no <= all_lines.len()
        {
            all_lines
                .iter()
                .enumerate()
                .map(|(i, l)| format!("L{}: {l}", i + 1))
                .collect::<Vec<_>>()
                .join("\n")
        } else if let Some((start, _, window)) =
            slice_line_window_capped(complete_lines, line_no, 5, MAX_SNIPPET_LINES)
        {
            window
                .iter()
                .enumerate()
                .map(|(i, l)| format!("L{}: {l}", start + i))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            let preview = truncate_lookup_line_around(&matched_line, 240, Some(&name));
            if preview.trim().is_empty() {
                continue;
            }
            format!("L{line_no}: {preview}")
        };
        let block = format!(
            "### Same-Package Callee `{name}` in {} (line {line_no})\n{}\n",
            code_span(&path),
            fenced(&snippet)
        );
        if total_bytes + block.len() > MAX_TOTAL_BYTES {
            let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
            if remaining >= 256 {
                let mut cut = remaining;
                while cut > 0 && !block.is_char_boundary(cut) {
                    cut -= 1;
                }
                sections.push(format!("{}\n... (truncated)\n", &block[..cut]));
            }
            break;
        }
        total_bytes += block.len();
        sections.push(block);
    }

    sections.join("\n")
}
