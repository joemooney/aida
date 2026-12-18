// trace:STORY-4150 | ai:codex
use super::*;

/// Extract non-standard parent/base type names (`extends Foo`, `implements Bar`,
/// Python `class Sub(Base):`) referenced on added lines (`+`) of the batch's diffs.
// trace:STORY-3120 | ai:antigravity
fn extract_added_base_types(
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
) -> Vec<String> {
    const COMMON_BASES: &[&str] = &[
        "Error",
        "Object",
        "Array",
        "Promise",
        "Component",
        "Record",
        "Map",
        "Set",
        "Exception",
        "RuntimeError",
        "ValueError",
        "TypeError",
        "Enum",
        "Protocol",
        "TypedDict",
        "BaseModel",
        "TestCase",
        "Generic",
        "BaseEntity",
        "Model",
        "Service",
        "Controller",
    ];
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_ident = |raw: &str| {
        let ident: String = raw
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if ident.len() >= 4
            && ident.as_bytes()[0].is_ascii_uppercase()
            && !COMMON_BASES.contains(&ident.as_str())
            && seen.insert(ident.clone())
        {
            found.push(ident);
        }
    };
    for file in batch_files {
        let Some(patch) = patches.get(file) else {
            continue;
        };
        for line in patch.lines() {
            let Some(added) = line.strip_prefix('+') else {
                continue;
            };
            if added.starts_with("++") {
                continue;
            }
            for kw in [" extends ", " implements "] {
                if let Some((_, rest)) = added.split_once(kw) {
                    push_ident(rest);
                }
            }
            if let Some(after_class) = added.trim_start().strip_prefix("class ") {
                if let Some((_, inside)) = after_class.split_once('(') {
                    if let Some((bases, _)) = inside.split_once(')') {
                        for part in bases.split(',') {
                            let base = part.trim().rsplit('.').next().unwrap_or("");
                            push_ident(base);
                        }
                    }
                }
            }
        }
    }
    found
}

/// Extract distinctive method calls (`.MethodName(`) appearing on added lines (`+`)
/// of the batch's diffs, ranked with state-mutating / lifecycle verbs first so
/// sibling call-site conventions (preconditions, cleanup, locking) surface automatically.
// trace:STORY-3120 | ai:antigravity
fn extract_added_distinctive_calls(
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
) -> Vec<String> {
    const COMMON_CALLS: &[&str] = &[
        "addEventListener",
        "removeEventListener",
        "querySelector",
        "querySelectorAll",
        "getElementById",
        "createElement",
        "appendChild",
        "removeChild",
        "toLowerCase",
        "toUpperCase",
        "startsWith",
        "endsWith",
        "toISOString",
        "hasOwnProperty",
        "mockResolvedValue",
        "mockReturnValue",
        "mockImplementation",
        "toHaveBeenCalled",
        "toHaveBeenCalledWith",
        "toStrictEqual",
        "setAttribute",
        "getAttribute",
        "preventDefault",
        "stopPropagation",
        "defineProperty",
        "toString",
        "stringify",
        "forEach",
        "indexOf",
        "lastIndexOf",
        "substring",
        "replaceAll",
        "trimStart",
        "trimEnd",
        "padStart",
        "padEnd",
    ];
    const LIFECYCLE_VERBS: &[&str] = &[
        "create", "update", "delete", "upsert", "save", "write", "register", "publish", "commit",
        "sync", "send", "emit", "start", "stop", "init", "load", "fetch", "reveal", "resolve",
        "validate", "verify", "check", "apply", "remove", "close", "open", "acquire", "release",
    ];
    let mut scored: Vec<(u8, std::cmp::Reverse<usize>, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    for file in batch_files {
        let Some(patch) = patches.get(file) else {
            continue;
        };
        for line in patch.lines() {
            let Some(added) = line.strip_prefix('+') else {
                continue;
            };
            if added.starts_with("++") {
                continue;
            }
            let bytes = added.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'.' {
                    let start = i + 1;
                    let mut end = start;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                    {
                        end += 1;
                    }
                    if end < bytes.len() && bytes[end] == b'(' && end > start {
                        let name = &added[start..end];
                        let is_multi_word = name.contains('_')
                            || name.bytes().skip(1).any(|b| b.is_ascii_uppercase());
                        if name.len() >= 10
                            && name.len() <= 48
                            && is_multi_word
                            && !COMMON_CALLS.contains(&name)
                            && seen.insert(name.to_owned())
                        {
                            let lower = name.to_ascii_lowercase();
                            let tier = if LIFECYCLE_VERBS.iter().any(|v| lower.starts_with(v)) {
                                0u8
                            } else {
                                1u8
                            };
                            scored.push((tier, std::cmp::Reverse(name.len()), name.to_owned()));
                        }
                    }
                    i = end;
                } else {
                    i += 1;
                }
            }
        }
    }
    scored.sort();
    scored.into_iter().map(|(_, _, name)| name).collect()
}

/// Extract relative module specifiers (`./foo`, `../bar`, Python `from .foo import ...`)
/// referenced in `source`, resolved relative to `source_path`'s directory.
// trace:STORY-3120 | ai:antigravity
fn extract_relative_import_specs(source: &str) -> Vec<String> {
    let mut specs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_spec = |raw: &str| {
        let s = raw.trim();
        if (s.starts_with("./") || s.starts_with("../"))
            && s.len() <= 160
            && seen.insert(s.to_owned())
        {
            specs.push(s.to_owned());
        }
    };
    for line in source.lines().take(120) {
        let trimmed = line.trim();
        // JS/TS: `import ... from './x'`, `export ... from './x'`, `require('./x')`
        for marker in [" from '", " from \"", "require('", "require(\""] {
            if let Some((_, after)) = trimmed.split_once(marker) {
                let quote = if marker.ends_with('\'') { '\'' } else { '"' };
                if let Some((spec, _)) = after.split_once(quote) {
                    push_spec(spec);
                }
            }
        }
        // Python: `from .sub.mod import X` or `from ..base import Y`
        if let Some(after_from) = trimmed.strip_prefix("from ") {
            if after_from.starts_with('.') {
                if let Some((module_part, _)) = after_from.split_once(" import ") {
                    let dots = module_part.bytes().take_while(|&b| b == b'.').count();
                    let rest = &module_part[dots..];
                    if dots >= 1 && !rest.is_empty() && !rest.contains(' ') {
                        let prefix = if dots == 1 {
                            "./".to_owned()
                        } else {
                            "../".repeat(dots - 1)
                        };
                        let rel = format!("{prefix}{}", rest.replace('.', "/"));
                        push_spec(&rel);
                    }
                }
            }
        }
    }
    specs
}

/// Normalize a relative import specifier against `importer_path`'s parent directory and
/// try common source extensions (including TypeScript NodeNext `.js` -> `.ts`) against
/// git-tracked blobs at `target_rev`.
// trace:STORY-3120 | ai:antigravity
fn resolve_relative_import_at_rev(
    root: &Path,
    target_rev: &str,
    importer_path: &str,
    spec: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Option<(String, String)> {
    let mut parts: Vec<&str> = Path::new(importer_path)
        .parent()
        .and_then(Path::to_str)
        .unwrap_or("")
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join("/");
    let mut candidates: Vec<String> = Vec::new();
    if let Some(stem) = joined
        .strip_suffix(".js")
        .or_else(|| joined.strip_suffix(".mjs"))
        .or_else(|| joined.strip_suffix(".cjs"))
    {
        // TypeScript NodeNext ESM imports use `.js` for `.ts` source files.
        candidates.push(format!("{stem}.ts"));
        candidates.push(format!("{stem}.tsx"));
        candidates.push(joined.clone());
    } else if joined.contains('.') {
        candidates.push(joined.clone());
    } else {
        for ext in [
            ".ts",
            ".tsx",
            ".js",
            ".jsx",
            ".py",
            "/index.ts",
            "/index.js",
            "/__init__.py",
        ] {
            candidates.push(format!("{joined}{ext}"));
        }
    }
    for cand in candidates {
        let Some(safe) = is_safe_lookup_path(&cand) else {
            continue;
        };
        if is_test_like_path(&safe)
            || aida_core::review_engine::classify_raw_path_exclusion(safe.as_bytes(), excludes)
                .is_some()
        {
            continue;
        }
        if let Ok(Some(text)) = read_file_at_revision_bounded(
            root,
            Some(target_rev),
            safe.as_bytes(),
            excludes,
            LOOKUP_BLOB_BYTES_CAP,
        ) {
            if !text.trim().is_empty() {
                return Some((safe, text));
            }
        }
    }
    None
}

/// Extract relative `<ProjectReference Include="..." />` paths from a `.csproj` file,
/// normalizing Windows backslashes to POSIX `/` separators.
// trace:STORY-3120 | ai:antigravity
fn extract_csproj_project_references(source: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen = BTreeSet::new();
    for line in source.lines().take(200) {
        let Some((_, after_tag)) = line.split_once("<ProjectReference") else {
            continue;
        };
        let Some((_, after_inc)) = after_tag.split_once("Include=") else {
            continue;
        };
        let quote = after_inc.chars().next();
        if !matches!(quote, Some('"') | Some('\'')) {
            continue;
        }
        let q = quote.unwrap();
        let Some((raw_path, _)) = after_inc[1..].split_once(q) else {
            continue;
        };
        let norm = raw_path.trim().replace('\\', "/");
        if !norm.is_empty() && norm.len() <= 180 && seen.insert(norm.clone()) {
            refs.push(norm);
        }
    }
    refs
}

/// Deterministic, zero-LLM host-side lookup of cross-batch relative imports (with 1 transitive
/// base-type hop), `.csproj` `<ProjectReference>` targets, parent/base types, and same-directory
/// sibling call sites for distinctive methods added in this batch.
// trace:STORY-3120 | ai:antigravity
pub(super) fn collect_batch_cross_file_conventions(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
    content_cache: &BTreeMap<String, String>,
    excludes: &[(&str, CompiledGlob)],
) -> String {
    const MAX_IMPORT_FILES: usize = 4;
    const MAX_IMPORT_FILE_BYTES: usize = 4_096;
    const MAX_IMPORT_LINES: usize = 80;
    const MAX_BASE_TYPES: usize = 2;
    const MAX_CALL_PATTERNS: usize = 3;
    const MAX_BYTES: usize = 18_432;

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut seen_import_paths: BTreeSet<String> = BTreeSet::new();

    // 1. Resolve relative imports pointing outside this batch (plus 1 transitive base-class hop
    //    so e.g. `service.ts` -> `child.entity.ts` -> `base.entity.ts` is visible in one pass).
    let mut import_candidates: Vec<(u8, String, String)> = Vec::new();
    for file in batch_files {
        if is_test_like_path(file) {
            continue;
        }
        let Some(src) = content_cache.get(file) else {
            continue;
        };
        for spec in extract_relative_import_specs(src) {
            let lower = spec.to_ascii_lowercase();
            let priority = if lower.contains("entity")
                || lower.contains("base")
                || lower.contains("model")
                || lower.contains("schema")
                || lower.contains("service")
            {
                0u8
            } else {
                1u8
            };
            import_candidates.push((priority, file.clone(), spec));
        }
    }
    import_candidates.sort();

    let mut resolved_hop1: Vec<(String, String)> = Vec::new();
    for (_, importer, spec) in import_candidates {
        if resolved_hop1.len() >= MAX_IMPORT_FILES {
            break;
        }
        let Some((path, text)) =
            resolve_relative_import_at_rev(root, target_rev, &importer, &spec, excludes)
        else {
            continue;
        };
        if batch_set.contains(path.as_str()) || !seen_import_paths.insert(path.clone()) {
            continue;
        }
        resolved_hop1.push((path, text));
    }

    let mut resolved_all: Vec<(String, String)> = Vec::new();
    for (path, text) in resolved_hop1 {
        let mut hop2: Vec<(String, String)> = Vec::new();
        if text.contains(" extends ") || text.contains(" implements ") || text.contains("class ") {
            for spec in extract_relative_import_specs(&text) {
                if resolved_all.len() + hop2.len() + 1 >= MAX_IMPORT_FILES + 2 {
                    break;
                }
                let lower = spec.to_ascii_lowercase();
                if !lower.contains("base")
                    && !lower.contains("entity")
                    && !lower.contains("model")
                    && !lower.contains("abstract")
                {
                    continue;
                }
                if let Some((p2, t2)) =
                    resolve_relative_import_at_rev(root, target_rev, &path, &spec, excludes)
                {
                    if !batch_set.contains(p2.as_str()) && seen_import_paths.insert(p2.clone()) {
                        hop2.push((p2, t2));
                    }
                }
            }
        }
        resolved_all.push((path, text));
        resolved_all.extend(hop2);
    }

    // 1b. Resolve C# `.csproj` `<ProjectReference Include="..." />` targets (including from
    //     test projects) so cross-assembly visibility (`public partial class Program`,
    //     `<InternalsVisibleTo>`) is directly observable across batches.
    let batch_mentions_program = batch_files.iter().any(|f| {
        f.ends_with(".cs")
            && content_cache
                .get(f)
                .is_some_and(|body| body.contains("<Program>") || body.contains("typeof(Program)"))
    });
    let mut csproj_importers: Vec<String> = batch_files
        .iter()
        .filter(|f| f.ends_with(".csproj"))
        .cloned()
        .collect();
    if csproj_importers.is_empty() && batch_files.iter().any(|f| f.ends_with(".cs")) {
        for cand in content_cache.keys().filter(|k| k.ends_with(".csproj")) {
            let dir = Path::new(cand)
                .parent()
                .and_then(Path::to_str)
                .unwrap_or("");
            if !dir.is_empty()
                && batch_files
                    .iter()
                    .any(|f| f.ends_with(".cs") && f.starts_with(&format!("{dir}/")))
            {
                csproj_importers.push(cand.clone());
            }
        }
    }
    for csproj in csproj_importers {
        let Some(src) = content_cache.get(&csproj) else {
            continue;
        };
        for ref_spec in extract_csproj_project_references(src) {
            if resolved_all.len() >= MAX_IMPORT_FILES + 2 {
                break;
            }
            let Some((ref_path, ref_text)) =
                resolve_relative_import_at_rev(root, target_rev, &csproj, &ref_spec, excludes)
            else {
                continue;
            };
            if !batch_set.contains(ref_path.as_str()) && seen_import_paths.insert(ref_path.clone())
            {
                resolved_all.push((ref_path.clone(), ref_text));
            }
            if batch_mentions_program && resolved_all.len() < MAX_IMPORT_FILES + 2 {
                if let Some(ref_dir) = Path::new(&ref_path).parent().and_then(Path::to_str) {
                    let prog_rel = if ref_dir.is_empty() {
                        "Program.cs".to_owned()
                    } else {
                        format!("{ref_dir}/Program.cs")
                    };
                    if !batch_set.contains(prog_rel.as_str())
                        && seen_import_paths.insert(prog_rel.clone())
                        && aida_core::review_engine::classify_raw_path_exclusion(
                            prog_rel.as_bytes(),
                            excludes,
                        )
                        .is_none()
                    {
                        if let Ok(Some(prog_text)) = read_file_at_revision_bounded(
                            root,
                            Some(target_rev),
                            prog_rel.as_bytes(),
                            excludes,
                            LOOKUP_BLOB_BYTES_CAP,
                        ) {
                            if !prog_text.trim().is_empty() {
                                resolved_all.push((prog_rel, prog_text));
                            }
                        }
                    }
                }
            }
        }
    }

    for (path, text) in resolved_all {
        if total_bytes >= MAX_BYTES / 2 {
            break;
        }
        let all_lines: Vec<&str> = text.lines().collect();
        let mut snippet = if all_lines.len() <= MAX_IMPORT_LINES {
            all_lines.join("\n")
        } else {
            // Preserve both top declarations/imports and bottom-of-file exports/partial types
            // (e.g. `public partial class Program {}` in C# top-level statement files).
            let head = 45usize;
            let tail = MAX_IMPORT_LINES.saturating_sub(head);
            let omitted = all_lines.len().saturating_sub(head + tail);
            format!(
                "{}\n// ... ({omitted} lines omitted) ...\n{}",
                all_lines[..head].join("\n"),
                all_lines[all_lines.len() - tail..].join("\n")
            )
        };
        if snippet.len() > MAX_IMPORT_FILE_BYTES {
            let half = MAX_IMPORT_FILE_BYTES / 2;
            let mut head_end = half;
            while head_end > 0 && !snippet.is_char_boundary(head_end) {
                head_end -= 1;
            }
            let mut tail_start = snippet.len().saturating_sub(half);
            while tail_start < snippet.len() && !snippet.is_char_boundary(tail_start) {
                tail_start += 1;
            }
            snippet = format!(
                "{}\n// ... (middle truncated) ...\n{}",
                &snippet[..head_end],
                &snippet[tail_start..]
            );
        }
        let block = format!(
            "### Imported Reference File {}\n{}\n",
            code_span(&path),
            fenced(&snippet)
        );
        if total_bytes + block.len() > MAX_BYTES {
            break;
        }
        total_bytes += block.len();
        sections.push(block);
    }

    // 1c. Same-directory unmodified callee definitions (e.g. C# extension methods, Go/Kotlin
    //     package helpers) called by added lines in this batch.
    let same_dir_defs = collect_same_dir_callee_definitions(
        root,
        target_rev,
        batch_files,
        patches,
        content_cache,
        excludes,
        &mut seen_import_paths,
    );
    if !same_dir_defs.is_empty() {
        let remaining = MAX_BYTES.saturating_sub(total_bytes);
        if remaining >= 256 {
            let capped = if same_dir_defs.len() <= remaining {
                same_dir_defs
            } else {
                let mut end = remaining;
                while end > 0 && !same_dir_defs.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}\n... (truncated)\n", &same_dir_defs[..end])
            };
            total_bytes += capped.len();
            sections.push(capped);
        }
    }

    // 2. Grep for base types (`class Foo`) and distinctive sibling method calls (`.Method(`).
    let base_types = extract_added_base_types(batch_files, patches);
    let calls = extract_added_distinctive_calls(batch_files, patches);
    let mut grep_queries: Vec<String> = Vec::new();
    for base in base_types.into_iter().take(MAX_BASE_TYPES) {
        let already_in_imports = sections
            .iter()
            .any(|s| s.contains(&format!("class {base}")));
        if !already_in_imports {
            grep_queries.push(format!("class {base}"));
        }
    }
    for call in calls.into_iter().take(MAX_CALL_PATTERNS) {
        grep_queries.push(format!(".{call}("));
    }

    if !grep_queries.is_empty() {
        let req = Pass0LookupRequest {
            lookup_files: Vec::new(),
            lookup_grep: grep_queries,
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
        "## Cross-File Imports, Base Types & Sibling Call-Site Conventions (Read-Only Reference)\n\
         Compare the added code in this batch against these screened imported types, parent classes, \
         and sibling call sites from elsewhere in the repository (for example required primary keys, \
         delete-before-create rules, locks, or cleanup invariants):\n\n{body}"
    )
}
