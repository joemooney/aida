// trace:BUG-3134 | ai:codex
use crate::bounded_process::{command_output_with_timeout_io, BoundedCommandOutput};
use crate::cast_recording::shell_quote;
use crate::gitignore_entries::{append_rule, project_git};
use crate::DoctorFinding;
use anyhow::{bail, ensure, Context, Result};
use std::io::{Seek, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub(super) const CATEGORY: &str = "tracked-local-files";

pub(super) fn scan(checkout: &Path, main: &Path) -> Vec<DoctorFinding> {
    // Doctor resolves the Git root. Preserve a nested project's prefix in the primary checkout.
    // The search ends at that root, however deep the current folder is.
    let cwd = std::env::current_dir().unwrap_or_default();
    let project = cwd
        .ancestors()
        .take_while(|dir| dir.starts_with(checkout))
        .find(|dir| project_git(dir).is_some());
    let prefix = project.and_then(|dir| dir.strip_prefix(checkout).ok());
    let prefix = prefix.unwrap_or(Path::new(""));
    let root = main.join(prefix);
    let Some(git) = project_git(&root) else {
        return vec![];
    };
    match tracked(&root, git) {
        Ok(files) => files
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .chunks(20)
            .enumerate()
            .map(|(i, names)| row(&root, i, names))
            .collect(),
        Err(error) => vec![DoctorFinding {
            category: CATEGORY.into(),
            id: "tracked-check".into(),
            summary: format!("Tracked local files could not be checked: {error}"),
            action: "Check Git and retry".into(),
            safe_heal: false,
        }],
    }
}

fn run(git: Command, ignore: bool) -> Result<Vec<u8>> {
    let out = match command_output_with_timeout_io(git, Duration::from_secs(10))? {
        BoundedCommandOutput::Completed(out) => out,
        BoundedCommandOutput::TimedOut => bail!("git timed out"),
        BoundedCommandOutput::SpawnFailed => bail!("could not start git"),
    };
    ensure!(
        out.status.success() || (ignore && out.status.code() == Some(1)),
        "git {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim().escape_debug()
    );
    Ok(out.stdout)
}

fn tracked(root: &Path, mut git: Command) -> Result<Vec<u8>> {
    git.args(["ls-files", "-z", "--", ".aida"]);
    let index = run(git, false)?;
    if index.is_empty() {
        return Ok(vec![]);
    }
    let scratch = tempfile::tempdir_in("/tmp")?;
    let isolated = || -> Result<Command> {
        let mut git = project_git(root).context("project unavailable")?;
        git.current_dir(scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "core.excludesFile=/dev/null"]);
        Ok(git)
    };
    let mut init = isolated()?;
    init.args(["init", "--template="]);
    run(init, false)?;
    append_rule(scratch.path(), true)?;
    let candidates = matches(isolated()?, &index, true)?;
    if candidates.is_empty() {
        return Ok(vec![]);
    }
    matches(
        project_git(root).context("project unavailable")?,
        &candidates,
        false,
    )
}

fn matches(mut git: Command, names: &[u8], own: bool) -> Result<Vec<u8>> {
    // As in the rule probe, a file lets Git read and write at once even for a large index.
    let mut input = tempfile::tempfile_in("/tmp")?;
    input.write_all(names)?;
    input.rewind()?;
    git.args([
        "check-ignore",
        "--no-index",
        "-v",
        "--non-matching",
        "-z",
        "--stdin",
    ])
    .stdin(input);
    let output = run(git, true)?;
    let fields: Vec<_> = output.split(|&b| b == 0).collect();
    ensure!(
        fields.last() == Some(&b"".as_slice()),
        "invalid git check-ignore answer"
    );
    let mut records = fields[..fields.len() - 1].chunks_exact(4);
    let mut result = Vec::new();
    for path in names.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        let record = records
            .next()
            .context("incomplete git check-ignore answer")?;
        ensure!(record[3] == path, "unexpected git check-ignore path");
        let pattern = record[2];
        if !pattern.starts_with(b"!") && (!own || !pattern.is_empty()) {
            result.extend_from_slice(path);
            result.push(0);
        }
    }
    ensure!(
        records.next().is_none() && records.remainder().is_empty(),
        "invalid git check-ignore answer"
    );
    Ok(result)
}

fn row(root: &Path, i: usize, names: &[&[u8]]) -> DoctorFinding {
    let mut display = Vec::new();
    let mut arguments = Vec::new();
    let mut manual = Vec::new();
    for &bytes in names {
        match std::str::from_utf8(bytes) {
            Ok(path) if !path.chars().any(char::is_control) => {
                arguments.push(shell_quote(&format!(":(literal){path}")));
                display.push(path.escape_debug().to_string());
            }
            other => {
                let text = match other {
                    Ok(path) => path.escape_debug().to_string(),
                    Err(_) => bytes.escape_ascii().to_string(),
                };
                manual.push(text.clone());
                display.push(text);
            }
        }
    }
    let root = root
        .to_str()
        .filter(|path| !path.chars().any(char::is_control));
    let mut action = String::new();
    match root {
        Some(root) if !arguments.is_empty() => {
            action = format!(
                "Run: git -C {} rm --cached -- {} (the files stay on disk). If Git refuses because a file has other staged content, commit or unstage that file, then run aida doctor again.",
                shell_quote(root),
                arguments.join(" ")
            );
        }
        Some(_) => {}
        None => manual.push("the checkout path".into()),
    }
    if !manual.is_empty() {
        action = format!(
            "{action} Take these files out of Git by hand (the files stay on disk). Control characters or non-UTF-8 in: {}",
            manual.join(", ")
        );
    }
    let action = action.trim_start().to_string();
    DoctorFinding {
        category: CATEGORY.into(),
        id: format!("tracked-{}", i + 1),
        summary: format!(
            "Git tracks files under .aida that belong to this computer only: {}",
            display.join(", ")
        ),
        action,
        safe_heal: false,
    }
}
