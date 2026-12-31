//! Keep core independent of the developer command modules.
// trace:STORY-3962 | ai:codex

use regex::Regex;
use std::fs;
use std::path::Path;

const ALLOWED: &[(&str, &str)] = &[
    ("aida-cli-lib/src/lib.rs", "mod dev_build;"),
    ("aida-cli-lib/src/lib.rs", "mod dev_autopromote;"),
    ("aida-cli-lib/src/lib.rs", "mod dev_cmd;"),
    ("aida-cli-lib/src/lib.rs", "mod dev_fresh;"),
    ("aida-cli-lib/src/lib.rs", "mod dev_provisional;"),
    (
        "aida-cli-lib/src/command_registry.rs",
        "&crate::dev_cmd::DEV,",
    ),
    (
        "aida-cli-lib/src/cli.rs",
        "pub(crate) use crate::dev_cmd::dev_cmd_args::{DevCleanMode, DevCommand};",
    ),
];

// trace:TASK-4424 | ai:codex
const DEV: &[&str] = &["cmd", "build", "autopromote", "fresh", "provisional"];

fn module_lines(source: &str) -> Vec<(usize, &str, &str)> {
    let pattern =
        Regex::new(r"^(?:#\[.*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(dev_\w+)\s*[;{]").unwrap();
    source
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let line = line.trim();
            let name = pattern.captures(line)?.get(1)?.as_str();
            Some((i + 1, line, name))
        })
        .collect()
}

struct Scanner {
    names: Regex,
    imports: Regex,
    trailing_tests: Regex,
}

impl Scanner {
    fn new() -> Self {
        Self {
            names: Regex::new(&format!(r"\bdev_({})\b", DEV.join("|"))).unwrap(),
            imports: Regex::new(r"\buse\s+[^;]*;").unwrap(),
            trailing_tests: Regex::new(r"(?m)^#\[cfg\(test\)\]\s*mod tests\s*\{").unwrap(),
        }
    }

    fn hits<'a>(&self, source: &'a str) -> Vec<(usize, &'a str)> {
        let mut lines = source.lines().collect::<Vec<_>>();
        // A nonterminal test module (e.g. graph_cmd.rs) can precede production code.
        if let Some(block) = self.trailing_tests.find_iter(source).last() {
            let start = source[..block.start()].lines().count();
            if lines[start..].iter().filter(|line| **line == "}").count() == 1
                && source.trim_end().ends_with("\n}")
            {
                lines.truncate(start);
            }
        }
        // Preserve line numbers while scanning each complete use tree, including
        // nested braces and aliases on lines of their own.
        let text = lines
            .iter()
            .map(|line| {
                if line.trim_start().starts_with("//") {
                    ""
                } else {
                    *line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let imports = self.imports.find_iter(&text).collect::<Vec<_>>();
        let mut hits = Vec::new();
        for name in self.names.find_iter(&text) {
            let before = text[..name.start()].trim_end();
            let after = text[name.end()..].trim_start();
            let in_use = imports
                .iter()
                .any(|item| item.range().contains(&name.start()));
            if after.starts_with("::")
                || before.ends_with("crate::")
                || before.ends_with("super::")
                || (in_use && (before.ends_with("self::") || before.ends_with(['{', ','])))
            {
                let index = text[..name.start()].matches('\n').count();
                hits.push((index + 1, lines[index].trim()));
            }
        }
        hits
    }
}

fn scan_dir(
    root: &Path,
    dir: &Path,
    scanner: &Scanner,
    allowed: &mut Vec<(&str, &str)>,
    errors: &mut Vec<String>,
) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let relative = path.strip_prefix(root).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name == "tests" || (name.starts_with("dev_") && relative.starts_with("aida-cli-lib/src"))
        {
            continue;
        }
        if path.is_dir() {
            scan_dir(root, &path, scanner, allowed, errors);
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            let source = fs::read_to_string(&path).unwrap();
            let file = relative.to_str().unwrap();
            let mut hits = scanner.hits(&source);
            if file == "aida-cli-lib/src/lib.rs" {
                for (number, line, module) in module_lines(&source) {
                    if DEV.contains(&&module[4..]) {
                        hits.push((number, line));
                    } else {
                        errors.push(format!("{file}:{number}: unknown module {module}"));
                    }
                }
            }
            for (number, line) in hits {
                if let Some(index) = allowed.iter().position(|pair| *pair == (file, line)) {
                    allowed.remove(index);
                } else {
                    errors.push(format!("{file}:{number}: {line}"));
                }
            }
        }
    }
}

// trace:STORY-3962 | ai:codex
#[test]
fn story_3962_d3_core_names_no_dev_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let scanner = Scanner::new();
    let mut allowed = ALLOWED.to_vec();
    let mut errors = Vec::new();
    for dir in [
        "aida-cli-lib/src",
        "aida-core/src",
        "aida-cli/src",
        "aida-term/src",
        "aida-cmdkit/src",
    ] {
        scan_dir(root, &root.join(dir), &scanner, &mut allowed, &mut errors);
    }
    for (file, line) in allowed {
        errors.push(format!("{file}: missing allowed line: {line}"));
    }
    errors.sort();
    assert!(
        errors.is_empty(),
        "Route new uses through live_binary, binary_freshness, shell_wrapper or checkout_env, or through a command.\n{}",
        errors.join("\n")
    );
}

// trace:STORY-3962 | ai:codex
#[test]
fn story_3962_d3_scanner_reads_use_statements() {
    let scanner = Scanner::new();
    for (source, number) in [
        ("use crate::{\n    advisor_loops,\n    dev_build,\n};", 3),
        ("use crate::{dev_cmd as d, role};", 1),
        ("use crate::{a::{b, dev_fresh::check}};", 1),
        ("pub(crate) use crate::dev_provisional::X;", 1),
        ("let x = crate::dev_autopromote::f();", 1),
        ("pub use self::{a::{\n    dev_cmd as d,\n}};", 2),
        ("use self::dev_fresh as fresh;", 1),
        ("use crate::{\n    a::{b,\n    dev_provisional,\n}};", 3),
    ] {
        assert_eq!(
            scanner.hits(source),
            [(number, source.lines().nth(number - 1).unwrap().trim())],
            "{source}"
        );
    }
    for source in [
        "let dev_build = 1;",
        "fn dev_build_ok() {}",
        "// crate::dev_cmd::DEV",
        r#""src/dev_build.rs""#,
    ] {
        assert!(scanner.hits(source).is_empty(), "{source}");
    }
}

// trace:TASK-4424 | ai:codex
#[test]
fn task_4424_unknown_modules_in_lib() {
    let source = "mod dev_extra;\npub mod dev_extra;\npub(crate) mod dev_extra;\npub(in crate::a) mod dev_extra {\n#[cfg(test)] mod dev_extra;\n// mod dev_extra;\nmod device;\nmod my_dev_extra;";
    let expected: Vec<_> = source
        .lines()
        .take(5)
        .enumerate()
        .map(|(i, line)| (i + 1, line, "dev_extra"))
        .collect();
    assert_eq!(module_lines(source), expected);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("aida-cli-lib/src");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("lib.rs"), source).unwrap();
    let mut errors = Vec::new();
    scan_dir(tmp.path(), &dir, &Scanner::new(), &mut vec![], &mut errors);
    assert_eq!(
        errors,
        (1..=5)
            .map(|i| format!("aida-cli-lib/src/lib.rs:{i}: unknown module dev_extra"))
            .collect::<Vec<_>>()
    );
}
