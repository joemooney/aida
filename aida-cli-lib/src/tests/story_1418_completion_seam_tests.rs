//! STORY-1418: guard the into-Completed seam (`crate::completion`).
//!
//! Every path that reaches `Completed` must stamp it through the seam so the
//! `SpecCompleted` ship record cannot be forgotten by a new path. These tests
//! scan non-test source across the application crates and fail when a
//! direct Completed assignment appears outside the seam, or when a file stamps
//! Completed through `mark_completed` without also emitting.
//!
//! The needles are split with `concat!` so this file can never match itself.
// trace:STORY-1418 | ai:claude

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn rust_sources(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            // Out-of-line test modules are fixtures, not completion paths.
            if path.file_name().and_then(|n| n.to_str()) == Some("tests") {
                continue;
            }
            rust_sources(&path, files);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            files.push(path);
        }
    }
}

fn scanned_files() -> Vec<(String, String)> {
    let cli_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let core_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../aida-core/src");
    // trace:TASK-3429 | ai:codex — retain coverage of the extracted transport.
    let mcp_src = cli_src.join("../../aida-mcp/src");
    let server_src = cli_src.join("../../aida-server/src");
    let bin_src = cli_src.join("../../aida-cli/src");
    let tui_src = cli_src.join("../../aida-tui/src");
    scanned_files_under(&[
        ("aida-cli-lib", cli_src),
        ("aida-core", core_src),
        ("aida-mcp", mcp_src),
        ("aida-server", server_src),
        ("aida-cli", bin_src),
        ("aida-tui", tui_src),
    ])
}

/// Every non-test source under each labelled root, keyed `label/relative`.
/// A file reachable only as an out-of-line `#[cfg(test)] mod name;` (or
/// `#[cfg(test)] #[path = "..."] mod name;`) is a test fixture for the same
/// reason an inline `#[cfg(test)] mod { }` block is (TASK-1476), so it is
/// left out — e.g. `aida-core/git_ops/evidence/tests.rs`.
// trace:BUG-2162 | ai:claude
fn scanned_files_under(roots: &[(&str, PathBuf)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (label, root) in roots {
        let mut files = Vec::new();
        rust_sources(root, &mut files);
        let sources: Vec<(PathBuf, String)> = files
            .into_iter()
            .map(|path| {
                let source = std::fs::read_to_string(&path).unwrap();
                (path, source)
            })
            .collect();
        let test_only: std::collections::BTreeSet<PathBuf> = sources
            .iter()
            .flat_map(|(path, source)| cfg_test_module_files(path, source))
            .collect();
        for (path, source) in sources {
            if test_only.contains(&path) {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push((format!("{label}/{rel}"), source));
        }
    }
    out
}

/// The files `source` (at `path`) declares as out-of-line `#[cfg(test)]`
/// modules, resolved the way rustc does: a `#[path]` is relative to the
/// declaring file's directory; otherwise `name.rs` / `name/mod.rs` sits next
/// to a `lib.rs`/`main.rs`/`mod.rs`, or under `<stem>/` for any other file.
/// Both candidate spellings are returned; only the one that exists matters.
// trace:BUG-2162 | ai:claude
fn cfg_test_module_files(path: &Path, source: &str) -> Vec<PathBuf> {
    let source = source.replace("\r\n", "\n");
    let dir = path.parent().unwrap_or(Path::new(""));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let module_dir = if matches!(stem, "lib" | "main" | "mod") {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    };
    let needle = "#[cfg(test)]";
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = source[from..].find(needle) {
        let start = from + rel + needle.len();
        from = start;
        if let Some((path_attr, ident)) = out_of_line_mod_after(&source, start) {
            match path_attr {
                Some(p) => out.push(dir.join(p)),
                None => {
                    out.push(module_dir.join(format!("{ident}.rs")));
                    out.push(module_dir.join(&ident).join("mod.rs"));
                }
            }
        }
    }
    out
}

/// From `start` (just past `#[cfg(test)]`), skip trivia and further
/// attributes (remembering a `#[path = "..."]`), then require `mod <ident>;`.
/// Returns `(path attribute, ident)`, or `None` for anything else — notably
/// an inline `mod x { }`, which `strip_cfg_test_mod_blocks` handles.
fn out_of_line_mod_after(source: &str, start: usize) -> Option<(Option<String>, String)> {
    let mut i = start;
    let mut path_attr = None;
    loop {
        i = skip_trivia(source, i);
        if !source[i..].starts_with('#') {
            break;
        }
        let open = skip_trivia(source, i + 1);
        if !source[open..].starts_with('[') {
            return None;
        }
        let end = matching_bracket_end(source, open)?;
        let body = source[open + 1..end - 1].trim();
        if let Some(value) = body.strip_prefix("path") {
            if let Some(value) = value.trim_start().strip_prefix('=') {
                path_attr = Some(value.trim().trim_matches('"').to_string());
            }
        }
        i = end;
    }
    let rest = source[i..].strip_prefix("mod")?;
    if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    i = skip_trivia(source, i + "mod".len());
    let ident_start = i;
    while source[i..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        i += source[i..].chars().next().unwrap().len_utf8();
    }
    if i == ident_start {
        return None;
    }
    let ident = source[ident_start..i].to_string();
    source[skip_trivia(source, i)..]
        .starts_with(';')
        .then_some((path_attr, ident))
}

/// Direct `... = RequirementStatus::Completed;` assignments and
/// `set_status_from_str("completed")` literals, counted per file. Inline
/// `#[cfg(test)] mod ... { }` blocks are stripped first (STORY-1418's
/// reviewer suggestion, done in TASK-1476): a test fixture that builds a
/// `Completed` record isn't a production path, so it shouldn't force an
/// allowlist bump — and stripping it out, rather than pinning fixture
/// counts, means the allowlist still catches a *new* production write hiding
/// behind a deleted fixture.
// trace:TASK-1476 | ai:claude
fn direct_completed_writes(source: &str) -> usize {
    let source = strip_cfg_test_mod_blocks(source);
    let assign = concat!("RequirementStatus::", "Completed;");
    let setter = concat!("set_status_from_str(\"", "completed\")");
    source.matches(assign).count() + source.to_ascii_lowercase().matches(setter).count()
}

/// Files allowed to write Completed directly, with the exact count. Anything
/// not listed must be zero. Raising a count here needs a reason: a new
/// production path that reaches Completed goes through `crate::completion`
/// instead, so it emits the ship record.
///
/// Inline `#[cfg(test)]` fixtures are stripped before counting (see
/// `strip_cfg_test_mod_blocks`), so this list only carries real production
/// allowances now — no more per-file fixture-count pins to keep in sync by
/// hand every time a test adds another `Completed` fixture.
fn allowed_direct_writes() -> BTreeMap<&'static str, usize> {
    BTreeMap::from([
        // The seam itself.
        ("aida-cli-lib/completion.rs", 1),
        // The pure in-memory setter the seam calls.
        ("aida-core/models.rs", 1),
        // GitHub import creates a record born Completed from a closed issue:
        // not a transition, so no ship record.
        ("aida-cli-lib/tracker_cmd.rs", 1),
        // `aida faq add` files an FAQ born Completed (FAQ is reference, not
        // work): not a transition, so no ship record. trace:STORY-1642 | ai:claude
        // The add handler moved to its registered module. trace:STORY-1728 | ai:claude
        ("aida-cli-lib/requirements_cli.rs", 1),
    ])
}

/// Strip inline `#[cfg(test)] mod ... { ... }` blocks out of `source`,
/// brace-matched and aware of comments/strings/char literals so a brace
/// inside a test's JSON/YAML fixture string doesn't throw off the count.
/// Also normalises `\r\n` to `\n` first so the byte offsets this function
/// computes line up regardless of the source file's line endings.
///
/// Out-of-line `#[cfg(test)] mod name;` declarations have no `{ }` body
/// here, so they pass through untouched; the file they name is dropped from
/// the scan instead (`scanned_files_under`).
// trace:TASK-1476 | ai:claude
fn strip_cfg_test_mod_blocks(source: &str) -> String {
    let source = source.replace("\r\n", "\n");
    let len = source.len();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    while i < len {
        if source[i..].starts_with("#[cfg(test)]") {
            if let Some(brace_at) = mod_block_brace_after(&source, i + "#[cfg(test)]".len()) {
                if let Some(end) = matching_brace_end(&source, brace_at) {
                    i = end;
                    continue;
                }
            }
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// From `start` (just past `#[cfg(test)]`), skip whitespace/comments and any
/// further `#[...]` attributes, then require `mod <ident>` followed by `{`.
/// Returns the index of that `{`, or `None` for anything else in between —
/// notably `mod x;` (an out-of-line module, no body to strip here).
fn mod_block_brace_after(source: &str, start: usize) -> Option<usize> {
    let mut i = start;
    loop {
        i = skip_trivia(source, i);
        if source[i..].starts_with('#') {
            let mut j = skip_trivia(source, i + 1);
            if !source[j..].starts_with('[') {
                return None;
            }
            j = matching_bracket_end(source, j)?;
            i = j;
            continue;
        }
        break;
    }
    let rest = source[i..].strip_prefix("mod")?;
    if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        // e.g. `module`, not the `mod` keyword.
        return None;
    }
    i += "mod".len();
    i = skip_trivia(source, i);
    let ident_start = i;
    while source[i..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        i += source[i..].chars().next().unwrap().len_utf8();
    }
    if i == ident_start {
        return None;
    }
    i = skip_trivia(source, i);
    source[i..].starts_with('{').then_some(i)
}

/// Skip whitespace, `//` line comments, and nested `/* */` block comments.
fn skip_trivia(source: &str, mut i: usize) -> usize {
    loop {
        let rest = &source[i..];
        if let Some(c) = rest.chars().next() {
            if c.is_whitespace() {
                i += c.len_utf8();
                continue;
            }
        }
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(source.len(), |p| i + p);
            continue;
        }
        if rest.starts_with("/*") {
            if let Some(end) = skip_block_comment(source, i) {
                i = end;
                continue;
            }
        }
        break;
    }
    i
}

/// `source[i..]` starts with `/*`; returns the index just past the matching
/// (possibly nested) `*/`, or `None` if it never closes.
fn skip_block_comment(source: &str, i: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut j = i + 2;
    while j < source.len() {
        if source[j..].starts_with("/*") {
            depth += 1;
            j += 2;
        } else if source[j..].starts_with("*/") {
            depth -= 1;
            j += 2;
            if depth == 0 {
                return Some(j);
            }
        } else {
            j += source[j..].chars().next().unwrap().len_utf8();
        }
    }
    None
}

/// `source[open..]` starts with `[`; returns the index just past its
/// matching `]`.
fn matching_bracket_end(source: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut j = open;
    while j < source.len() {
        let c = source[j..].chars().next().unwrap();
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
            _ => {}
        }
        j += c.len_utf8();
    }
    None
}

/// From the index of an opening `{`, find the index just past its matching
/// `}`, skipping braces inside line/block comments, string literals (incl.
/// raw and byte strings), and char literals so they can't desync the count.
fn matching_brace_end(source: &str, open_brace_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open_brace_idx;
    let len = source.len();
    while i < len {
        let rest = &source[i..];
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(len, |p| i + p);
            continue;
        }
        if rest.starts_with("/*") {
            i = skip_block_comment(source, i)?;
            continue;
        }
        if let Some(end) = skip_raw_string(source, i) {
            i = end;
            continue;
        }
        let c = rest.chars().next().unwrap();
        if c == '"' {
            i = skip_normal_string(source, i);
            continue;
        }
        if c == '\'' {
            if let Some(end) = skip_char_literal(source, i) {
                i = end;
                continue;
            }
        }
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    None
}

/// Recognise an optional `b` byte-string prefix plus a raw string
/// (`r"..."`, `r#"..."#`, `r##"..."##`, ...) starting at `source[i..]`.
/// Returns the index just past the closing quote+hashes, or `None` if this
/// isn't a raw string.
fn skip_raw_string(source: &str, i: usize) -> Option<usize> {
    let rest = &source[i..];
    let after_b = rest.strip_prefix('b').unwrap_or(rest);
    let b_len = rest.len() - after_b.len();
    let after_r = after_b.strip_prefix('r')?;
    let mut hashes = 0usize;
    let mut rest2 = after_r;
    let quote_rel = loop {
        let mut chars = rest2.char_indices();
        match chars.next() {
            Some((_, '#')) => {
                hashes += 1;
                rest2 = &rest2[1..];
            }
            Some((_, '"')) => break after_r.len() - rest2.len(),
            _ => return None,
        }
    };
    let content_start = i + b_len + 1 + quote_rel + 1;
    let closer = format!("\"{}", "#".repeat(hashes));
    let content = &source[content_start..];
    let end_rel = content.find(&closer)?;
    Some(content_start + end_rel + closer.len())
}

/// `source[i]` is an opening `"`. Returns the index just past the matching
/// closing `"`, honoring backslash escapes.
fn skip_normal_string(source: &str, i: usize) -> usize {
    let mut j = i + 1;
    let len = source.len();
    while j < len {
        let c = source[j..].chars().next().unwrap();
        if c == '\\' {
            j += c.len_utf8();
            if j < len {
                j += source[j..].chars().next().unwrap().len_utf8();
            }
            continue;
        }
        j += c.len_utf8();
        if c == '"' {
            break;
        }
    }
    j
}

/// Recognise a char literal (`'x'`, `'\n'`, `'\''`, `'\u{7B}'`) starting at
/// `source[i] == '\''`, distinguishing it from a lifetime (`'a`). Returns the
/// index just past the closing `'`, or `None` if this looks like a lifetime.
fn skip_char_literal(source: &str, i: usize) -> Option<usize> {
    let rest = &source[i + 1..];
    let mut chars = rest.char_indices();
    let (first_rel, first) = chars.next()?;
    if first == '\\' {
        let mut j = i + 1 + first_rel + first.len_utf8();
        // Bounded lookahead: real escapes (`\n`, `\'`, `\u{7B}`) close well
        // within this many bytes; a lifetime never contains a `\`.
        for _ in 0..16 {
            match source[j..].chars().next() {
                Some('\'') => return Some(j + 1),
                Some(c) => j += c.len_utf8(),
                None => return None,
            }
        }
        None
    } else {
        let after_first = i + 1 + first_rel + first.len_utf8();
        source[after_first..]
            .starts_with('\'')
            .then_some(after_first + 1)
    }
}

/// TASK-1476: the stripping helper removes an inline `#[cfg(test)] mod` test
/// fixture's `Completed` write, but keeps a production one right next to it
/// — including one hiding after a deleted/renamed fixture that used to sit
/// in the allowlist.
// trace:TASK-1476 | ai:claude
#[test]
fn strip_cfg_test_mod_blocks_drops_fixtures_but_keeps_production_code() {
    let source = r#"
fn ship(req: &mut Requirement) {
    req.status = RequirementStatus::Completed;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_marks_completed() {
        // A brace inside a string must not desync the matcher: { "a": "b" }
        let mut req = Requirement::default();
        req.status = RequirementStatus::Completed;
        assert_eq!(req.status, RequirementStatus::Completed);
    }
}
"#;
    let stripped = strip_cfg_test_mod_blocks(source);
    assert!(
        stripped.contains("req.status = RequirementStatus::Completed;"),
        "production write must survive stripping:\n{stripped}"
    );
    assert!(
        !stripped.contains("mod tests"),
        "the #[cfg(test)] mod block must be gone:\n{stripped}"
    );
    assert_eq!(
        direct_completed_writes(source),
        1,
        "only the production write should count once fixtures are stripped"
    );
}

/// A synthetic source with a new *production* write outside any test module
/// must still be caught — stripping fixtures must never blind the guard to
/// a real regression.
// trace:TASK-1476 | ai:claude
#[test]
fn a_new_production_write_outside_any_cfg_test_block_is_still_counted() {
    let source = r#"
fn sneaky_shortcut(req: &mut Requirement) {
    // Not routed through crate::completion — the guard must still see this.
    req.status = RequirementStatus::Completed;
}
"#;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("lib.rs"), source).unwrap();
    for label in ["aida-mcp", "aida-server"] {
        let files = scanned_files_under(&[(label, tmp.path().to_path_buf())]);
        assert_eq!(files[0].0, format!("{label}/lib.rs"));
        assert_eq!(direct_completed_writes(&files[0].1), 1);
    }
}

/// CRLF line endings must not change the count: `\r\n` is normalised before
/// the brace-matching pass runs.
// trace:TASK-1476 | ai:claude
#[test]
fn strip_cfg_test_mod_blocks_is_crlf_safe() {
    let unix = "fn a() {\n    req.status = RequirementStatus::Completed;\n}\n\n#[cfg(test)]\nmod tests {\n    fn b() {\n        req.status = RequirementStatus::Completed;\n    }\n}\n";
    let crlf = unix.replace('\n', "\r\n");
    assert_eq!(
        direct_completed_writes(unix),
        direct_completed_writes(&crlf)
    );
    assert_eq!(direct_completed_writes(&crlf), 1);
}

/// A nested block comment and a raw string containing an unbalanced brace
/// must not throw off the brace count that finds the end of the test
/// module.
// trace:TASK-1476 | ai:claude
#[test]
fn strip_cfg_test_mod_blocks_handles_nested_comments_and_raw_strings() {
    let source = r##"
fn keep(req: &mut Requirement) {
    req.status = RequirementStatus::Completed;
}

#[cfg(test)]
mod tests {
    /* outer /* nested { */ still a comment */
    #[test]
    fn fixture() {
        let json = r#"{ "status": "completed""#;
        let _ = json;
        req.status = RequirementStatus::Completed;
    }
}
"##;
    assert_eq!(direct_completed_writes(source), 1);
}

/// BUG-2162: a file reachable only as an out-of-line `#[cfg(test)]` module
/// (sibling `<stem>/tests.rs`, `tests.rs` next to `mod.rs`, or a
/// `#[path = "..."]` target) is not scanned, while a production module
/// declared the same way without `#[cfg(test)]` still is and still counts.
// trace:BUG-2162 | ai:claude
#[test]
fn out_of_line_cfg_test_module_files_are_ignored_but_production_still_counts() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().join("src");
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    };
    let completed = concat!("    req.status = RequirementStatus::", "Completed;\n");
    write(
        "lib.rs",
        "mod prod;\nmod gate;\npub mod nested;\n#[cfg(test)]\n#[path = \"lib_fixtures.rs\"]\nmod fixtures;\n",
    );
    write("lib_fixtures.rs", &format!("fn f() {{\n{completed}}}\n"));
    write("prod.rs", &format!("fn ship() {{\n{completed}}}\n"));
    write("gate.rs", "fn g() {}\n#[cfg(test)]\nmod tests;\n");
    write("gate/tests.rs", &format!("fn t() {{\n{completed}}}\n"));
    write(
        "nested/mod.rs",
        "// a comment\r\n#[cfg(test)]\r\nmod tests;\r\n",
    );
    write("nested/tests.rs", &format!("fn t() {{\n{completed}}}\n"));

    let files: BTreeMap<String, String> = scanned_files_under(&[("crate", root)])
        .into_iter()
        .collect();
    let names: Vec<&str> = files.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "crate/gate.rs",
            "crate/lib.rs",
            "crate/nested/mod.rs",
            "crate/prod.rs"
        ],
        "only the cfg(test)-only module files are dropped"
    );
    assert_eq!(direct_completed_writes(&files["crate/prod.rs"]), 1);
}

fn unauthorized_completion_veto(name: &str, source: &str) -> bool {
    !matches!(
        name,
        "aida-cli-lib/completion.rs" | "aida-cli-lib/db_reconcile.rs"
    ) && strip_cfg_test_mod_blocks(source)
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|word| word == "completion_veto")
}

#[test]
fn no_direct_completed_write_outside_the_seam() {
    assert!(unauthorized_completion_veto(
        "aida-mcp/lib.rs",
        "completion_veto"
    ));
    let allowed = allowed_direct_writes();
    let mut offenders = Vec::new();
    for (name, source) in scanned_files() {
        if unauthorized_completion_veto(&name, &source) {
            offenders.push(format!("{name}: references completion_veto"));
        }
        let count = direct_completed_writes(&source);
        let expected = allowed.get(name.as_str()).copied().unwrap_or(0);
        if count != expected {
            offenders.push(format!(
                "{name}: {count} direct Completed write(s), expected {expected}"
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "a path reaches Completed outside the into-Completed seam; route it through \
         crate::completion::transition_to_completed (or mark_completed + \
         emit_spec_completed) so it emits the ship record:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn every_file_that_stamps_completed_through_the_seam_also_emits() {
    let stamp = concat!("completion::mark_", "completed(");
    let emit = concat!("emit_spec_", "completed(");
    let mut offenders = Vec::new();
    for (name, source) in scanned_files() {
        if name == "aida-cli-lib/completion.rs" {
            continue;
        }
        if source.contains(stamp) && !source.contains(emit) {
            offenders.push(name);
        }
    }
    assert!(
        offenders.is_empty(),
        "these files stamp Completed via mark_completed but never emit the ship \
         record: {offenders:?}"
    );
}

/// The guard must actually see the seam and the known routed paths; an empty
/// scan (wrong root) would pass vacuously.
#[test]
fn the_scan_sees_the_routed_paths() {
    let files: BTreeMap<String, String> = scanned_files().into_iter().collect();
    let stamp = concat!("completion::mark_", "completed(");
    let transition = concat!("transition_to_", "completed(");
    assert!(
        files["aida-cli-lib/lib.rs"].contains(stamp)
            || files
                .iter()
                .any(|(k, v)| k.starts_with("aida-cli-lib/lib_part") && v.contains(stamp))
            || files["aida-cli-lib/db_reconcile.rs"].contains(stamp)
    );
    // trace:BUG-2914 | ai:claude
    let atomic = concat!("transition_to_", "completed_atomically(");
    assert!(files["aida-cli-lib/punt_done.rs"].contains(atomic));
    // trace:TASK-3426 | ai:codex
    assert!(files["aida-cli-lib/queue_cmd/advance.rs"].contains(transition));
    // trace:STORY-1728 | ai:claude — the edit handler moved to its module.
    assert!(files["aida-cli-lib/requirements_cli.rs"].contains(stamp));
    assert!(files.contains_key("aida-core/models.rs"));
    // trace:TASK-3429 | ai:codex
    assert!(files.contains_key("aida-mcp/mcp.rs"));
    assert!(files.contains_key("aida-mcp/serve.rs"));
}

/// The seam emits exactly once on a real transition and not on a re-set.
#[test]
fn transition_to_completed_emits_only_on_a_real_transition() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".aida")).unwrap();

    let mut req = aida_core::Requirement::new("seam".into(), String::new());
    req.set_status_from_str("Done");
    let mut persisted = 0;
    let into = crate::completion::transition_to_completed(
        &mut req,
        Some(root),
        "TASK-14180",
        "",
        "test",
        crate::completion::Authority::Evidence,
        |r, prior| {
            assert!(matches!(r.status, aida_core::RequirementStatus::Completed));
            // trace:BUG-2597 | ai:codex — queue close persists this seam's stamp.
            assert!(r
                .implementation_info
                .as_ref()
                .and_then(|i| i.completed_at)
                .is_some());
            assert!(matches!(prior, aida_core::RequirementStatus::Done));
            persisted += 1;
            Ok(())
        },
    )
    .unwrap();
    assert!(into);
    assert_eq!(persisted, 1);

    // Re-setting an already-Completed spec is not a transition.
    let again = crate::completion::transition_to_completed(
        &mut req,
        Some(root),
        "TASK-14180",
        "",
        "test",
        crate::completion::Authority::Evidence,
        |_, _| Ok(()),
    )
    .unwrap();
    assert!(!again);

    let completed: Vec<_> = crate::events::read_all(root)
        .into_iter()
        .filter(|e| {
            e.spec.as_deref() == Some("TASK-14180")
                && matches!(e.kind, crate::events::EventKind::SpecCompleted { .. })
        })
        .collect();
    assert_eq!(completed.len(), 1, "exactly one ship record");
}

/// TASK-1477: a manual completion (this unit test drives `mark_completed`
/// directly, which is what `aida edit --status completed`, `aida done`,
/// queue close, and `aida promote` all route through via `transition_to_
/// completed`) stamps `implementation_info.completed_at` when it's absent —
/// before this, only the merge-driven auto-bump paths did, so a manual
/// completion fell back to `modified_at` and a later edit (tag/comment)
/// reordered it under `aida list --sort completed`.
// trace:TASK-1477 | ai:claude
#[test]
fn mark_completed_stamps_completed_at_when_absent() {
    let mut req = aida_core::Requirement::new("seam".into(), String::new());
    req.set_status_from_str("Done");
    assert!(req.implementation_info.is_none());

    crate::completion::mark_completed(&mut req, None, crate::completion::Authority::Evidence)
        .unwrap();

    let stamped = req
        .implementation_info
        .as_ref()
        .and_then(|i| i.completed_at);
    assert!(
        stamped.is_some(),
        "a manual completion should stamp completed_at"
    );
}

/// A `completed_at` already on the requirement — e.g. the auto-bump paths'
/// own `info.completed_at.get_or_insert(now)`, called after `mark_completed`
/// returns — must never be overwritten by this stamp.
// trace:TASK-1477 | ai:claude
#[test]
fn mark_completed_never_overwrites_an_existing_completed_at() {
    let mut req = aida_core::Requirement::new("seam".into(), String::new());
    req.set_status_from_str("Done");
    let earlier = chrono::Utc::now() - chrono::Duration::days(3);
    req.implementation_info = Some(aida_core::ImplementationInfo {
        completed_at: Some(earlier),
        ..Default::default()
    });

    crate::completion::mark_completed(&mut req, None, crate::completion::Authority::Evidence)
        .unwrap();

    assert_eq!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completed_at),
        Some(earlier),
        "an existing completed_at stamp must survive mark_completed"
    );
}

/// TASK-1477 follow-up (review finding on the first commit): reopening a
/// Completed spec (e.g. `aida edit --status draft`, `aida queue rework`)
/// must clear the stale `completed_at` — otherwise `mark_completed`'s
/// absent-only stamp on the *next* completion is a no-op, the first
/// completion's date survives forever, and `aida list --sort completed`
/// misorders the spec after a reopen + re-complete cycle.
// trace:TASK-1477 | ai:claude
#[test]
fn reopen_then_recomplete_gets_a_fresh_completed_at() {
    let mut req = aida_core::Requirement::new("seam".into(), String::new());
    req.set_status_from_str("Done");

    // First completion.
    crate::completion::mark_completed(&mut req, None, crate::completion::Authority::Evidence)
        .unwrap();
    let first_stamp = req
        .implementation_info
        .as_ref()
        .and_then(|i| i.completed_at)
        .expect("first completion stamps completed_at");

    // Reopen: every call site captures the prior status BEFORE mutating,
    // exactly like git_backend_cmd.rs / queue_cmd/done.rs / mcp.rs do.
    let prior = req.status.clone();
    req.set_status_from_str("Draft");
    crate::completion::clear_completed_at_on_reopen(&mut req, &prior);
    assert!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completed_at)
            .is_none(),
        "reopen must clear the stale completed_at"
    );

    // Second completion, strictly later than the first.
    std::thread::sleep(std::time::Duration::from_millis(5));
    crate::completion::mark_completed(&mut req, None, crate::completion::Authority::Evidence)
        .unwrap();
    let second_stamp = req
        .implementation_info
        .as_ref()
        .and_then(|i| i.completed_at)
        .expect("re-completion stamps completed_at");

    assert!(
        second_stamp > first_stamp,
        "re-completion must stamp a fresh, later completed_at (first={first_stamp:?}, \
         second={second_stamp:?})"
    );
}

/// A no-op reopen guard: clearing must only fire when the PRIOR status was
/// actually Completed — a status edit that never touched Completed (e.g.
/// Draft -> Approved) must not disturb an unrelated completed_at some other
/// field-mangling left behind.
// trace:TASK-1477 | ai:claude
#[test]
fn clear_completed_at_on_reopen_is_a_noop_when_prior_was_not_completed() {
    let mut req = aida_core::Requirement::new("seam".into(), String::new());
    req.set_status_from_str("Draft");
    let stamp = chrono::Utc::now();
    req.implementation_info = Some(aida_core::ImplementationInfo {
        completed_at: Some(stamp),
        ..Default::default()
    });

    let prior = req.status.clone();
    req.set_status_from_str("Approved");
    crate::completion::clear_completed_at_on_reopen(&mut req, &prior);

    assert_eq!(
        req.implementation_info
            .as_ref()
            .and_then(|i| i.completed_at),
        Some(stamp),
        "a non-Completed-prior edit must not clear an unrelated completed_at"
    );
}

/// A failed persist must not emit.
#[test]
fn a_failed_persist_does_not_emit() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let mut req = aida_core::Requirement::new("seam".into(), String::new());
    req.set_status_from_str("Done");
    let result = crate::completion::transition_to_completed(
        &mut req,
        Some(root),
        "TASK-14181",
        "",
        "test",
        crate::completion::Authority::Evidence,
        |_, _| Err(anyhow::anyhow!("write failed")),
    );
    assert!(result.is_err());
    assert!(crate::events::read_all(root)
        .iter()
        .all(|e| e.spec.as_deref() != Some("TASK-14181")));
}
