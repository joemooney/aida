// trace:TASK-4438 | ai:codex
use std::path::Path;

/// Scan `src_dir` for direct `set_current_dir(` calls in test code whose
/// enclosing function does not call `run_path_isolated_test()`, or calls it
/// inverted (`if !run_path_isolated_test() { return; }`).
///
/// Limitation: only literal `set_current_dir(` calls in test modules/files are
/// inspected; indirect cwd mutation through production code
/// (`queue_cmd/work.rs::handle_queue_work`,
/// `session_start.rs:2516`, ...) is not detected.
// trace:TASK-1970 | ai:antigravity
pub fn scan_unisolated_set_current_dir_in_dir(src_dir: &Path) -> Vec<String> {
    let mut offenders = Vec::new();
    let mut stack = vec![src_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "rs") {
                let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if file_name == "test_env.rs" {
                    continue;
                }
                let is_test_file = p.components().any(|c| c.as_os_str() == "tests");
                let content = match std::fs::read_to_string(&p) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if is_test_file {
                    scan_block_for_unisolated_cwd(&p, &content, 1, &mut offenders);
                } else {
                    let mut idx = 0;
                    while idx < content.len() {
                        let rest = &content[idx..];
                        let pos = match rest.find("#[cfg(") {
                            Some(p) => idx + p,
                            None => break,
                        };
                        let bracket_close = match content[pos..].find(']') {
                            Some(b) => pos + b,
                            None => {
                                idx = pos + "#[cfg(".len();
                                continue;
                            }
                        };
                        let attr = &content[pos..=bracket_close];
                        if !attr.contains("test") {
                            idx = bracket_close + 1;
                            continue;
                        }
                        let after_cfg = bracket_close + 1;
                        if let Some(brace_at) = find_mod_block_brace(&content, after_cfg) {
                            if let Some(end_brace) = find_matching_brace(&content, brace_at) {
                                let block = &content[brace_at..end_brace];
                                let start_line = content[..brace_at].matches('\n').count() + 1;
                                scan_block_for_unisolated_cwd(
                                    &p,
                                    block,
                                    start_line,
                                    &mut offenders,
                                );
                                idx = end_brace;
                                continue;
                            }
                        }
                        idx = after_cfg;
                    }
                }
            }
        }
    }
    offenders
}

// trace:TASK-1970 | ai:antigravity
fn is_fn_item_start(trimmed: &str) -> bool {
    let mut s = trimmed.trim_start();
    if let Some(after_pub) = s.strip_prefix("pub") {
        let trimmed_after = after_pub.trim_start();
        if let Some(in_parens) = trimmed_after.strip_prefix('(') {
            let Some(close_idx) = in_parens.find(')') else {
                return false;
            };
            s = in_parens[close_idx + 1..].trim_start();
        } else if after_pub.starts_with(char::is_whitespace) {
            s = trimmed_after;
        } else {
            return false;
        }
    }
    loop {
        let mut progressed = false;
        for kw in ["const", "async", "unsafe"] {
            if let Some(rest) = s.strip_prefix(kw) {
                if rest.starts_with(char::is_whitespace) {
                    s = rest.trim_start();
                    progressed = true;
                }
            }
        }
        if let Some(rest) = s.strip_prefix("extern") {
            let rest_trimmed = rest.trim_start();
            if let Some(after_quote) = rest_trimmed.strip_prefix('"') {
                if let Some(end_quote) = after_quote.find('"') {
                    s = after_quote[end_quote + 1..].trim_start();
                    progressed = true;
                }
            } else if rest.starts_with(char::is_whitespace) {
                s = rest_trimmed;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    s.starts_with("fn ") || s.starts_with("fn\t") || s.starts_with("fn<")
}

const ISOLATED_GUARD_CALLS: [&str; 5] = [
    "run_path_isolated_test()",
    "run_path_isolated_test_output()",
    "run_path_isolated_test_in_scratch()",
    "run_path_isolated_bwrap_fixture_test()",
    "run_pid_isolated_test()",
];

/// `if !<guard>() { return ...`: the guards are true in the parent, so this
/// leaves the isolated child and runs the body in the shared test process.
/// `lines` starts at the line with `call`.
// trace:BUG-2842 | ai:claude
fn is_inverted_guard(lines: &[&str], call: &str) -> bool {
    let Some((before, after)) = lines[0].split_once(call) else {
        return false;
    };
    let path_start = before.trim_end_matches(|c: char| c.is_alphanumeric() || "_:".contains(c));
    let negated = path_start
        .trim_end()
        .strip_suffix('!')
        .is_some_and(|s| s.split_whitespace().next_back() == Some("if"));
    if !negated {
        return false;
    }
    let code = std::iter::once(after)
        .chain(lines[1..].iter().copied())
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    code.split_once('{')
        .and_then(|(_, body)| body.trim_start().strip_prefix("return"))
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
}

// trace:TASK-1970 | ai:antigravity
pub(crate) fn scan_block_for_unisolated_cwd(
    path: &Path,
    block: &str,
    start_line: usize,
    offenders: &mut Vec<String>,
) {
    let lines: Vec<&str> = block.lines().collect();
    let mut current_fn_has_isolated_guard = false;
    for (j, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
            continue;
        }
        if trimmed.starts_with("#[test]") || is_fn_item_start(trimmed) {
            current_fn_has_isolated_guard = false;
        }
        // trace:TASK-2270 | ai:claude
        if ISOLATED_GUARD_CALLS
            .iter()
            .any(|call| line.contains(call) && !is_inverted_guard(&lines[j..], call))
        {
            current_fn_has_isolated_guard = true;
        }
        if line.contains("set_current_dir(") && !current_fn_has_isolated_guard {
            offenders.push(format!(
                "{}:{}: {}",
                path.display(),
                start_line + j,
                line.trim()
            ));
        }
    }
}

/// Scan `src_dir` for raw `env::set_var` / `env::remove_var` in test code.
pub fn scan_raw_env_writes_in_dir(src_dir: &Path) -> Vec<String> {
    let mut offenders = Vec::new();
    let mut stack = vec![src_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "rs") {
                let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if file_name == "test_env.rs" || file_name == "test_home.rs" {
                    continue;
                }
                let is_test_file = p.components().any(|c| c.as_os_str() == "tests");
                let content = match std::fs::read_to_string(&p) {
                    Ok(c) => c,
                    Err(_) => continue,
                };

                let lines: Vec<&str> = content.lines().collect();
                if is_test_file {
                    for (i, line) in lines.iter().enumerate() {
                        let trimmed = line.trim_start();
                        if trimmed.starts_with("//")
                            || trimmed.starts_with("*")
                            || trimmed.starts_with("/*")
                        {
                            continue;
                        }
                        if line.contains("allow-raw-env-write:") {
                            continue;
                        }
                        if line.contains("env::set_var(") || line.contains("env::remove_var(") {
                            offenders.push(format!("{}:{}: {}", p.display(), i + 1, line.trim()));
                        }
                    }
                } else {
                    // Scan #[cfg(...test...)] mod blocks
                    let mut idx = 0;
                    while idx < content.len() {
                        let rest = &content[idx..];
                        let pos = match rest.find("#[cfg(") {
                            Some(p) => idx + p,
                            None => break,
                        };
                        let bracket_close = match content[pos..].find(']') {
                            Some(b) => pos + b,
                            None => {
                                idx = pos + "#[cfg(".len();
                                continue;
                            }
                        };
                        let attr = &content[pos..=bracket_close];
                        if !attr.contains("test") {
                            idx = bracket_close + 1;
                            continue;
                        }
                        let after_cfg = bracket_close + 1;
                        if let Some(brace_at) = find_mod_block_brace(&content, after_cfg) {
                            if let Some(end_brace) = find_matching_brace(&content, brace_at) {
                                let block = &content[brace_at..end_brace];
                                let start_line = content[..brace_at].matches('\n').count() + 1;
                                for (j, line) in block.lines().enumerate() {
                                    let trimmed = line.trim_start();
                                    if trimmed.starts_with("//")
                                        || trimmed.starts_with("*")
                                        || trimmed.starts_with("/*")
                                    {
                                        continue;
                                    }
                                    if line.contains("allow-raw-env-write:") {
                                        continue;
                                    }
                                    if line.contains("env::set_var(")
                                        || line.contains("env::remove_var(")
                                    {
                                        offenders.push(format!(
                                            "{}:{}: {}",
                                            p.display(),
                                            start_line + j,
                                            line.trim()
                                        ));
                                    }
                                }
                                idx = end_brace;
                                continue;
                            }
                        }
                        idx = after_cfg;
                    }
                }
            }
        }
    }

    offenders
}

fn find_mod_block_brace(source: &str, start: usize) -> Option<usize> {
    let mut i = start;
    let len = source.len();
    while i < len {
        let rest = &source[i..];
        if let Some(c) = rest.chars().next() {
            if c.is_whitespace() {
                i += c.len_utf8();
                continue;
            }
        }
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(len, |p| i + p);
            continue;
        }
        if rest.starts_with("/*") {
            if let Some(p) = rest.find("*/") {
                i += p + 2;
                continue;
            } else {
                return None;
            }
        }
        if rest.starts_with('#') {
            if let Some(bracket_open) = rest.find('[') {
                if let Some(bracket_close) = rest[bracket_open..].find(']') {
                    i += bracket_open + bracket_close + 1;
                    continue;
                }
            }
            return None;
        }
        if rest.starts_with("mod ") || rest.starts_with("mod\t") || rest.starts_with("mod\n") {
            let semi = rest.find(';');
            let brace = rest.find('{');
            match (semi, brace) {
                (Some(s), Some(b)) if b < s => return Some(i + b),
                (None, Some(b)) => return Some(i + b),
                _ => return None,
            }
        }
        break;
    }
    None
}

fn find_matching_brace(source: &str, open_brace: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open_brace;
    let len = source.len();

    while i < len {
        let rest = &source[i..];
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(len, |p| i + p);
            continue;
        }
        if rest.starts_with("/*") {
            if let Some(p) = rest.find("*/") {
                i += p + 2;
                continue;
            } else {
                return None;
            }
        }
        if rest.starts_with('"') {
            i += 1;
            while i < len {
                if source.as_bytes()[i] == b'\\' {
                    i += 2;
                } else if source.as_bytes()[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if rest.starts_with('\'') {
            i += 1;
            while i < len {
                if source.as_bytes()[i] == b'\\' {
                    i += 2;
                } else if source.as_bytes()[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let c = rest.chars().next().unwrap();
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += c.len_utf8();
    }
    None
}
