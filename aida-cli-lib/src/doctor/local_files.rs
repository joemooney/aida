// trace:BUG-3113 | ai:codex
use crate::gitignore_entries::{check_ignore, probe_result, project_git, Rule, PROBE};
use crate::DoctorFinding;
use std::{io::Write, path::Path};

pub(super) const CATEGORY: &str = "local-files";

pub(super) fn scan(root: &Path) -> Option<DoctorFinding> {
    let index = project_git(root)?
        .args(["ls-files", "-z", "--", ".aida"])
        .output()
        .ok()?;
    if !index.status.success() {
        return None;
    }
    // Batch the probe with the index, draining output while feeding large indexes.
    let mut child = check_ignore(root)?;
    let mut stdin = child.stdin.take()?;
    let tracked = &index.stdout;
    let output = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            write!(stdin, "{PROBE}\0")?;
            stdin.write_all(tracked)
        });
        let output = child.wait_with_output().ok()?;
        writer.join().ok()?.ok()?;
        Some(output)
    })?;
    let (rule, records) = probe_result(root, &output)?;
    let covered = matches!(rule, Rule::Covered);
    let mut fields = records.split(|&b| b == 0);
    let ignored = std::iter::from_fn(|| {
        let pattern = fields.nth(2)?;
        Some((pattern, fields.next()?))
    })
    .filter_map(|(pattern, path)| {
        (!pattern.is_empty() && !pattern.starts_with(b"!")).then_some(path)
    });
    let mut files = ignored
        .filter(|_| covered)
        .chain(tracked.split(|&b| b == 0).filter(|p| {
            !covered
                && (p.starts_with(b".aida/cache-db/")
                    || matches!(
                        *p,
                        b".aida/agents.toml"
                            | b".aida/capabilities.local.toml"
                            | b".aida/paused.json"
                    ))
        }))
        .peekable();
    let mut actions = Vec::new();
    match rule {
        Rule::Missing => actions.push("Run: aida scaffold apply".to_string()),
        Rule::TakenBack(reason) => actions.push(reason),
        Rule::Covered => {}
    }
    if let Some(first) = files.peek() {
        let action = match std::str::from_utf8(first) {
            Ok(name) if !name.chars().any(char::is_control) => {
                // Shell quoting alone leaves Git pathspec wildcards active.
                let pathspec = if name.contains(['*', '?', '[', '\\']) {
                    format!(":(literal){name}")
                } else {
                    name.to_string()
                };
                let quoted = crate::cast_recording::shell_quote(&pathspec);
                format!("Run: git rm --cached -- {quoted} (the file stays on disk)")
            }
            _ => "Take the named files out of Git and keep them on disk".into(),
        };
        actions.push(action);
    }
    let names: Vec<_> = files
        .by_ref()
        .take(5)
        .map(|p| String::from_utf8_lossy(p).escape_debug().to_string())
        .collect();
    if covered && names.is_empty() {
        return None;
    }
    let mut summary = if covered {
        "Git tracks AIDA's local files"
    } else {
        ".gitignore does not cover AIDA's local files"
    }
    .to_string();
    if !names.is_empty() {
        summary.push_str(&format!(" (tracked: {})", names.join(", ")));
        let rest = files.count();
        if rest > 0 {
            summary.push_str(&format!(" and {rest} more"));
        }
    }
    Some(DoctorFinding {
        category: CATEGORY.into(),
        id: "primary-checkout".into(),
        summary,
        action: actions.join(". "),
        safe_heal: false,
    })
}
