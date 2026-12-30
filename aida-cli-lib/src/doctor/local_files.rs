// trace:BUG-3113 | ai:codex
use crate::gitignore_entries::{project_git, PROBE};
use crate::DoctorFinding;
use std::{io::Write, path::Path, process::Stdio};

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
    let mut child = project_git(root)?
        .args(["check-ignore", "--no-index", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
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
    if !matches!(output.status.code(), Some(0 | 1)) {
        return None;
    }
    let covered = output.stdout.strip_prefix(format!("{PROBE}\0").as_bytes());
    let paths = covered.unwrap_or(tracked);
    let mut files = paths.split(|&b| b == 0).filter(|p| {
        !p.is_empty()
            && (covered.is_some()
                || p.starts_with(b".aida/cache-db/")
                || matches!(
                    *p,
                    b".aida/agents.toml" | b".aida/capabilities.local.toml" | b".aida/paused.json"
                ))
    });
    let names: Vec<_> = files
        .by_ref()
        .take(5)
        .map(|p| String::from_utf8_lossy(p).escape_debug().to_string())
        .collect();
    if covered.is_some() && names.is_empty() {
        return None;
    }
    let mut summary = if covered.is_some() {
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
        action: "Run: aida scaffold apply".into(),
        safe_heal: false,
    })
}
