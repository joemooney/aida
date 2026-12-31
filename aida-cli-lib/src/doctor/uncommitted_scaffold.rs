// trace:TASK-3578 TASK-3979 | ai:codex
use crate::DoctorFinding;
use aida_core::git_ops::host_fetch_git_command;
use aida_core::scaffolding::{shipped_claude_skill_paths, CLAUDE_AIDA_IMPORT};
use anyhow::{ensure, Context, Result};
use std::{collections::BTreeMap, path::Path, process::Output};

pub(crate) const CATEGORY: &str = "uncommitted-scaffold";
pub(super) fn scan(root: &Path) -> Result<Vec<DoctorFinding>> {
    #[rustfmt::skip]
    let mut args = vec![
        "status", "--porcelain=v1", "-z", "--no-renames", "--untracked-files=all", "--",
        ".gitignore", crate::config_commit::CONFIG_REL_PATH, "CLAUDE.md", ".claude/AIDA.md", ".claude/skills/.aida-delivered",
        ":(glob).claude/commands/aida-*.md",
        ".claude/settings.json", ":(glob).claude/hooks/aida-*.sh",
    ];
    let skill_paths: Vec<_> = shipped_claude_skill_paths()
        .map(|path| format!(":(literal){}", path.display()))
        .collect();
    args.extend(skill_paths.iter().map(String::as_str));
    let status = git(root, &args, false)?;
    let mut paths = BTreeMap::new();
    for entry in std::str::from_utf8(&status.stdout)?.split_terminator('\0') {
        let (state, path) = entry
            .split_at_checked(3)
            .context("invalid git status entry")?;
        if matches!(path, ".gitignore" | "CLAUDE.md")
            && !managed_lines_changed(root, path, state == "?? ")?
        {
            continue;
        }
        // A staged deletion can also appear as an untracked file at the same path.
        *paths.entry(path).or_insert(false) |= !matches!(state, "?? " | "A  ");
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut has_escaped_path = false;
    let paths: Vec<_> = paths
        .into_iter()
        .map(|(path, differs)| {
            let display = path.escape_debug().to_string().replace('`', "\\x60");
            has_escaped_path |= display != path;
            let status = if differs {
                "differs from HEAD"
            } else {
                "pending scaffolding"
            };
            format!("{display} ({status})")
        })
        .collect();
    let display_note = if has_escaped_path {
        " Some paths are escaped for display, so no copyable command is provided."
    } else {
        ""
    };
    Ok(vec![DoctorFinding {
        category: CATEGORY.into(),
        id: "primary-checkout".into(),
        summary: "The primary checkout has uncommitted changes to AIDA scaffold paths".into(),
        action: format!(
            "Review these paths in the primary checkout. See docs/getting-started.md for setup guidance.{display_note} {}",
            paths.join(", ")
        ),
        safe_heal: false,
    }])
}

fn managed_lines_changed(root: &Path, path: &str, untracked: bool) -> Result<bool> {
    // Match init's ignore rules, plus the header used with custom store paths.
    // trace:BUG-3141 | ai:codex
    const RULES: &str = concat!(
        r"^(/?\.aida(/\*|-store/?)|!/?\.aida/(config\.toml|project\.toml|aliases\.toml",
        r"|reserved-paths\.toml|review-rules\.toml|regen-check-map\.toml|discipline/(\*\*)?)",
        r"|# AIDA distributed store \(orphan branch worktree\)|/?CLAUDE\.local\.md",
        r"|/?\.claude/(rules/aida-specs/|settings\.local\.json)|/?docs/plans/_draft/",
        r"|/?\.agents/hooks(\.json|/))[[:space:]]*$",
    );
    let import =
        (path == "CLAUDE.md").then(|| format!("^{}\r?$", regex::escape(CLAUDE_AIDA_IMPORT)));
    let changed = |option, paths: &[&str]| -> Result<bool> {
        let mut args = vec!["diff", option, "--quiet", "--no-ext-diff", "--no-textconv"];
        args.extend(["--text", "-G", import.as_deref().unwrap_or(RULES), "--"]);
        args.extend_from_slice(paths);
        Ok(!git(root, &args, true)?.status.success())
    };
    if untracked {
        return Ok(root.join(path).symlink_metadata()?.is_file()
            && changed("--no-index", &["/dev/null", path])?);
    }
    // Compare both sides of the index, even if the working copy matches HEAD.
    Ok(changed("--patch", &[path])? || changed("--cached", &[path])?)
}

fn git(root: &Path, args: &[&str], allow_diff: bool) -> Result<Output> {
    let mut cmd = host_fetch_git_command(root);
    crate::worktree_gc::scrub_inherited_git_env(&mut cmd);
    let output = cmd
        .arg("-C")
        .arg(root)
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args(args)
        .output()?;
    ensure!(
        output.status.success()
            || (allow_diff && output.status.code() == Some(1) && output.stderr.is_empty()),
        "Could not inspect AIDA scaffolding: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}
