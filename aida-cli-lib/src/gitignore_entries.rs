// trace:TASK-3428 | ai:codex
use crate::{gitignore_has_discipline_pack_allow_list, has_aida_runtime_deny_pattern, Result};

// ──────────────────────────────────────────────────────────────────────────
// STORY-410: existing-project substrate-drift discovery.
//
// `aida init --with-memories --refresh` (STORY-255) lets a project overlay
// newer scaffolding-pack memories onto its existing dir, preserving user
// edits via body-checksum. But the user has to KNOW the pack is stale to run
// it. `aida memories check` is the discoverability surface: it compares the
// local memory dir against the binary's embedded master pack and reports
// drift, without writing anything. `aida status` surfaces a one-line summary
// when the pack is significantly behind.
// trace:STORY-410 | ai:claude
// ──────────────────────────────────────────────────────────────────────────

// trace:BUG-3141 | ai:codex
fn shared_entries(content: &str) -> String {
    let mut block = String::new();
    for path in [
        ".aida/reserved-paths.toml",
        ".aida/review-rules.toml",
        ".aida/regen-check-map.toml",
    ] {
        if content.lines().any(|line| {
            let line = line.trim();
            let line = line.strip_prefix('!').unwrap_or(line);
            let line = line
                .strip_prefix('/')
                .or_else(|| line.strip_prefix("**/"))
                .unwrap_or(line);
            line == path || Some(line) == path.strip_prefix(".aida/")
        }) {
            continue;
        }
        if block.is_empty() {
            block.push_str(
                "\n# Share project reservations, review rules and regeneration checks.\n\
                 # Review and regeneration read these settings from committed revisions.\n",
            );
        }
        block.push_str(&format!("!{path}\n"));
    }
    block
}

/// Append AIDA's `.gitignore` entries if any are missing. Returns `true` if a
/// new entry was written (so callers can echo "updated .gitignore"); `false`
/// if everything was already covered or the file had to be created from
/// scratch.
///
/// Writes two blocks:
/// - `<worktree_dir>/` (+ bare symlink form) — the orphan-branch worktree
///   (`.aida-store/` by default). Bare-name pattern needed because session
///   worktrees link to the canonical store. trace:EPIC-21 | ai:claude
/// - `.aida/*` deny-by-default + config allow-list entries — covers every
///   per-clone runtime file under `.aida/` (sessions,
///   roles, cache, session-env, server data, review prompts, future runtime
///   additions) without per-file whack-a-mole, while keeping team-shareable
///   project config tracked. trace:BUG-73 trace:TASK-877 | ai:claude
///
/// Migration: when invoked against a `.gitignore` from an older AIDA scaffold
/// (which listed each runtime path individually), the deny block is appended.
/// Legacy per-file entries become redundant but remain harmless.
pub(crate) fn add_aida_gitignore_entries(
    cwd: &std::path::Path,
    worktree_dir: &str,
) -> Result<bool> {
    use std::io::Write;
    let gitignore_path = cwd.join(".gitignore");
    let store_entry = format!(
        "\n# AIDA distributed store (orphan branch worktree)\n\
         # Bare-name pattern catches session-worktree symlinks back to the\n\
         # canonical store. trace:EPIC-21 | ai:claude\n\
         {0}/\n\
         {0}\n",
        worktree_dir
    );
    let runtime_entry = "\n# AIDA runtime state — deny-by-default. Anything under .aida/ is\n\
         # per-clone runtime state (cache, sessions, roles, env shims, review\n\
         # prompts, server data, etc.) unless explicitly allow-listed below.\n\
         # Adding a new runtime file under .aida/ requires no gitignore change;\n\
         # tracking a new project-config file requires an explicit `!` line.\n\
         # trace:BUG-73 | ai:claude\n\
         .aida/*\n\
         \n\
         # Tracked exceptions: project-level config that lives in the repo.\n\
         !.aida/config.toml\n\
         # Project-level command aliases are shareable across the team.\n\
         # trace:TASK-877 | ai:claude\n\
         !.aida/aliases.toml\n\
         \n\
         # Per-project skill extensions are tracked project assets, not\n\
         # runtime state — they live under .claude/ which is tracked by\n\
         # default. Do not add ignore rules for .claude/skills/local/ or\n\
         # any <skill>.local.md file; the whole team should pick them up on\n\
         # `git pull`. See docs/extending-skills.md. trace:STORY-305 | ai:claude\n";

    // trace:STORY-781 | ai:claude — the project manifest is a TRACKED
    // project-config file under .aida/, so the deny-by-default `.aida/*` rule
    // needs an explicit allow-line or the manifest is silently gitignored and
    // never checked in — which would defeat the entire point of a manifest
    // that travels with the repository.
    //
    // This is deliberately a SEPARATE append rather than another line inside
    // `runtime_entry`: that block is only written when `.aida/*` is absent, so
    // an already-initialized project would never receive a newly-added
    // allow-line. Every existing repo needs this on its next `aida init`.
    let project_manifest_entry =
        "\n# The AIDA project manifest is checked in: it describes what this\n\
         # project IS (description, why it exists, liveness, stage, owner) and\n\
         # is meant to travel with the repository. trace:STORY-781 | ai:claude\n\
         !.aida/project.toml\n";

    let discipline_pack_entry =
        "\n# AIDA-using discipline guides are checked in with the project.\n\
         # trace:STORY-829 | ai:codex\n\
         !.aida/discipline/\n\
         !.aida/discipline/**\n";

    // trace:TASK-572 | ai:claude — CLAUDE.local.md is per-machine,
    // gitignored. Pattern mirrors CLAUDE.md but personal notes are
    // never team-shared. Comment block explains the convention so
    // operators new to the file see why.
    let claude_local_entry = "\n# Personal Claude Code notes — per-machine, never team-shared.\n\
         # CLAUDE.local.md loads alongside CLAUDE.md at session start but\n\
         # stays out of git so reviewer-feedback dumps + personal-habit\n\
         # reminders stay private. See the scaffolded file's own header\n\
         # for usage guidance.\n\
         CLAUDE.local.md\n";

    // trace:SPIKE-31 | ai:claude — `aida rules sync` regenerates path-
    // gated Claude Code rules from the spec graph. Committed copies would
    // thrash across worktrees as specs flip Active/Completed; keep them
    // per-clone.
    let rules_sync_entry = "\n# AIDA path-gated rules generated by `aida rules sync` — per-clone\n\
         # derived state. Hand-authored rules outside this subdir stay\n\
         # tracked. trace:SPIKE-31 | ai:claude\n\
         .claude/rules/aida-specs/\n";

    // trace:TASK-383 | ai:claude — a "planning pass" (a loop of `/aida-plan`
    // over queue items run from main) writes scratch plans to
    // docs/plans/_draft/. Gitignored so they never linger as untracked files
    // that abort a later PR's `git pull --ff-only` when the implementer's plan
    // lands at docs/plans/<same>.md. Promote a draft to docs/plans/ when adopted.
    let plans_draft_entry = "\n# AIDA planning-pass drafts — scratch plans; promote to\n\
         # docs/plans/<name>.md when adopted. Gitignored so they don't conflict\n\
         # with a later PR's landed plan. trace:TASK-383 | ai:claude\n\
         docs/plans/_draft/\n";

    // trace:BUG-484 — .claude/settings.local.json holds the per-user MCP
    // pre-approval (enabledMcpjsonServers: ["aida"]) that init scaffolds so a
    // fresh project trusts its own .mcp.json server. It MUST stay gitignored:
    // a committed pre-approval is the exact clone-attack vector Claude Code
    // guards against. Each clone's `aida init` grants its own local trust.
    let settings_local_entry = "\n# Per-user Claude Code overrides — never team-shared.\n\
         # .claude/settings.local.json holds local MCP trust (the aida server\n\
         # pre-approval) and personal settings. Gitignored so a committed\n\
         # pre-approval can't become a clone-attack vector. trace:BUG-484\n\
         .claude/settings.local.json\n";

    // trace:TASK-1744 | ai:antigravity — `.agents/hooks/` and `.agents/hooks.json`
    // hold Antigravity hook handler copies and wiring generated on `aida init`.
    let agents_hooks_entry =
        "\n# Antigravity hook wiring and handler copies generated by `aida init` —\n\
         # machine-local output repaired from the embedded templates.\n\
         # trace:TASK-1744 | ai:antigravity\n\
         .agents/hooks/\n\
         .agents/hooks.json\n";

    if !gitignore_path.exists() {
        std::fs::write(
            &gitignore_path,
            format!(
                "{}{}{}{}{}{}{}{}{}{}",
                store_entry,
                runtime_entry,
                project_manifest_entry,
                shared_entries(""),
                discipline_pack_entry,
                claude_local_entry,
                rules_sync_entry,
                plans_draft_entry,
                settings_local_entry,
                agents_hooks_entry
            ),
        )?;
        return Ok(false);
    }

    let content = std::fs::read_to_string(&gitignore_path)?;
    let mut wrote = false;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&gitignore_path)?;
    if !content.contains(worktree_dir) {
        file.write_all(store_entry.as_bytes())?;
        wrote = true;
    }
    if !has_aida_runtime_deny_pattern(&content) {
        file.write_all(runtime_entry.as_bytes())?;
        wrote = true;
    }
    // trace:STORY-781 — same idempotency pattern: match the bare path so an
    // operator-added variant doesn't produce a duplicate. Appended even when
    // the runtime block already exists, which is the whole point.
    if !content.lines().any(|line| {
        line.trim()
            .trim_start_matches('!')
            .trim_end_matches('/')
            .ends_with(".aida/project.toml")
    }) {
        file.write_all(project_manifest_entry.as_bytes())?;
        wrote = true;
    }
    let shared = shared_entries(&content);
    if !shared.is_empty() {
        file.write_all(shared.as_bytes())?;
        wrote = true;
    }
    if !gitignore_has_discipline_pack_allow_list(&content) {
        file.write_all(discipline_pack_entry.as_bytes())?;
        wrote = true;
    }
    // trace:TASK-572 | ai:claude — only append if not already covered.
    // Match against the bare filename to detect both this scaffolded
    // form and operator-added entries like `**/CLAUDE.local.md`.
    if !content.lines().any(|line| {
        line.trim()
            .trim_end_matches('/')
            .ends_with("CLAUDE.local.md")
    }) {
        file.write_all(claude_local_entry.as_bytes())?;
        wrote = true;
    }
    // trace:SPIKE-31 | ai:claude — same idempotency pattern as
    // CLAUDE.local.md: scan for the bare path so operator-added globs
    // (e.g. `**/.claude/rules/aida-specs/`) don't trigger a duplicate.
    if !content.lines().any(|line| {
        line.trim()
            .trim_end_matches('/')
            .ends_with(".claude/rules/aida-specs")
    }) {
        file.write_all(rules_sync_entry.as_bytes())?;
        wrote = true;
    }
    // trace:TASK-383 | ai:claude — same idempotency pattern; match the bare
    // path so an operator-added glob doesn't trigger a duplicate.
    if !content.lines().any(|line| {
        line.trim()
            .trim_end_matches('/')
            .ends_with("docs/plans/_draft")
    }) {
        file.write_all(plans_draft_entry.as_bytes())?;
        wrote = true;
    }
    // trace:BUG-484 — same idempotency pattern; match the bare path so an
    // operator-added glob (e.g. `**/settings.local.json`) doesn't duplicate it.
    if !content.lines().any(|line| {
        line.trim()
            .trim_end_matches('/')
            .ends_with("settings.local.json")
    }) {
        file.write_all(settings_local_entry.as_bytes())?;
        wrote = true;
    }
    // trace:TASK-1744 | ai:antigravity
    let has_agents_umbrella = content.lines().any(|line| {
        let trimmed = line.trim().trim_end_matches('/');
        trimmed == ".agents" || trimmed == "/.agents"
    });
    let has_agents_hooks_dir = has_agents_umbrella
        || content
            .lines()
            .any(|line| line.trim().trim_end_matches('/').ends_with(".agents/hooks"));
    let has_agents_hooks_json = has_agents_umbrella
        || content
            .lines()
            .any(|line| line.trim().ends_with(".agents/hooks.json"));
    if !has_agents_hooks_dir && !has_agents_hooks_json {
        file.write_all(agents_hooks_entry.as_bytes())?;
        wrote = true;
    } else if !has_agents_hooks_dir {
        file.write_all(b".agents/hooks/\n")?;
        wrote = true;
    } else if !has_agents_hooks_json {
        file.write_all(b".agents/hooks.json\n")?;
        wrote = true;
    }
    Ok(wrote)
}

// trace:BUG-3113 | ai:claude
pub(crate) fn project_git(root: &std::path::Path) -> Option<std::process::Command> {
    if !root.join(".aida/config.toml").is_file() {
        return None;
    }
    let mut git = aida_core::git_ops::host_fetch_git_command(root);
    crate::worktree_gc::scrub_inherited_git_env(&mut git);
    git.args(["--no-optional-locks", "-c", "core.fsmonitor=false"]);
    (git.get_program() != "sh").then_some(git)
}

/// Git's answer for AIDA's local files: how many it would not ignore, and
/// whether a `!` line of the user decides one of them.
#[derive(PartialEq)]
pub(crate) struct Rule {
    pub(crate) missing: usize,
    pub(crate) exception: bool,
}

pub(crate) fn rule(root: &std::path::Path) -> Option<Rule> {
    use crate::bounded_process::{command_output_with_timeout_detail, BoundedCommandOutput};
    use std::io::{Seek, Write};
    const PATHS: &[u8] =
        b".aida/paused.json\0.aida/agents.toml\0.aida/cache-db/x\0.aida/cache.db\0";
    let mut git = project_git(root)?;
    // Git would open a pipe here and wait for ever; a link it does not follow.
    if std::fs::symlink_metadata(root.join(".gitignore"))
        .is_ok_and(|m| !m.is_file() && !m.is_symlink())
    {
        return Some(Rule {
            missing: 4,
            exception: false,
        });
    }
    let mut paths = tempfile::tempfile().ok()?;
    paths.write_all(PATHS).ok()?;
    paths.rewind().ok()?;
    git.args("check-ignore -v --no-index --non-matching -z --stdin".split(' '))
        .stdin(paths);
    let limit = std::time::Duration::from_secs(10);
    let out = match command_output_with_timeout_detail(git, limit) {
        BoundedCommandOutput::Completed(out) => out,
        BoundedCommandOutput::SpawnFailed => return None,
        BoundedCommandOutput::TimedOut => {
            eprintln!("git did not answer; the rule for .aida was not checked");
            return None;
        }
    };
    let fields: Vec<_> = out.stdout.split(|&b| b == 0).collect();
    // Four records of source, line, pattern and path, then the final NUL.
    if !matches!(out.status.code(), Some(0 | 1)) || fields.len() != 17 {
        return None;
    }
    let patterns = || fields.iter().skip(2).step_by(4).take(4);
    Some(Rule {
        missing: patterns().filter(|p| p.is_empty()).count(),
        exception: patterns().any(|p| p.starts_with(b"!")),
    })
}

/// Looks at `.gitignore` without opening it. `Ok(true)`: it is to be created.
pub(crate) fn plan(root: &std::path::Path, rule: &Rule) -> std::result::Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    let (create, what) = match std::fs::symlink_metadata(root.join(".gitignore")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (true, None),
        // trace:BUG-3134 | ai:codex
        Ok(m) if m.is_symlink() => return Err("`.gitignore` is a link and git does not read it; put a regular file in its place, with the line .aida/*".into()),
        Ok(m) if !m.is_file() => (false, Some("is no regular file")),
        Ok(m) if m.nlink() > 1 => (false, Some("has a second name")),
        Ok(_) => (false, None),
        Err(_) => (false, Some("cannot be read")),
    };
    if let Some(what) = what {
        return Err(format!(
            "`.gitignore` {what} and is not written; add the line .aida/* to it by hand"
        ));
    }
    if rule.exception {
        return Err("`.gitignore` is not written: the block would override your \"!\" line for .aida; add the lines .aida/* and !.aida/config.toml by hand above it".into());
    }
    Ok(create)
}

/// What to do about a missing rule, for doctor and a repeated init.
pub(crate) fn missing_advice(root: &std::path::Path) -> Option<String> {
    let rule = rule(root).filter(|r| r.missing > 0)?;
    plan(root, &rule)
        .err()
        .or(Some("Run: aida scaffold apply".into()))
}

/// The lines of an ignore file that decide what is appended to it, each once,
/// and whether the file ends with a newline. The file is read in pieces; every
/// other line passes by, however long it is and however many there are.
// trace:BUG-3141 | ai:claude
fn named_lines(file: &mut std::fs::File) -> std::io::Result<(String, bool)> {
    use std::io::Read;
    const LONGEST: usize = 256;
    let all = shared_entries("");
    let mut names = std::collections::BTreeSet::new();
    let (mut line, mut long, mut last) = (Vec::new(), false, b'\n');
    let mut keep = |line: &mut Vec<u8>, long: &mut bool| {
        let text = std::str::from_utf8(line).unwrap_or_default().trim();
        if !std::mem::take(long)
            && (has_aida_runtime_deny_pattern(text)
                || text.ends_with(".toml") && shared_entries(text) != all)
        {
            names.insert(text.to_owned());
        }
        line.clear();
    };
    let mut piece = [0; 8192];
    loop {
        let n = file.read(&mut piece)?;
        if n == 0 {
            break;
        }
        for byte in &piece[..n] {
            let blank = byte.is_ascii_whitespace();
            if *byte == b'\n' {
                keep(&mut line, &mut long);
            } else if line.len() < LONGEST && !(line.is_empty() && blank) {
                line.push(*byte);
            } else if !blank {
                long = true;
            }
        }
        last = piece[n - 1];
    }
    keep(&mut line, &mut long);
    let names = names.into_iter().collect::<Vec<_>>().join("\n");
    Ok((names, last == b'\n'))
}

/// Appends the first init's file, without the lines of a shared file that the
/// existing text already names. An existing file is never read whole, and a link
/// or a second name found after opening is not written.
pub(crate) fn append_rule(root: &std::path::Path, create: bool) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let scratch = tempfile::tempdir()?;
    add_aida_gitignore_entries(scratch.path(), ".aida-store").map_err(std::io::Error::other)?;
    let block = std::fs::read_to_string(scratch.path().join(".gitignore"))?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(create)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".gitignore"))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(std::io::Error::other("it changed when opened"));
    }
    // trace:BUG-3141 | ai:claude
    let (names, ended) = named_lines(&mut file)?;
    if !ended {
        file.write_all(b"\n")?;
    }
    let shared = shared_entries(&names);
    file.write_all(block.replace(&shared_entries(""), &shared).as_bytes())
}

// trace:BUG-3141 | ai:codex
pub(crate) fn reinit_gitignore(root: &std::path::Path) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = root.join(".gitignore");
    let mut block = shared_entries("");
    let mut update = || -> std::io::Result<()> {
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && m.nlink() == 1 => {}
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => return Ok(()),
        }
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(&path)?;
        let old = reader.metadata()?;
        if !old.is_file() || old.nlink() != 1 {
            return Err(std::io::Error::other("file changed when opened"));
        }
        let (content, _) = named_lines(&mut reader)?;
        if has_aida_runtime_deny_pattern(&content) {
            block = shared_entries(&content);
            if !block.is_empty() {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .custom_flags(flags)
                    .open(&path)?;
                let m = file.metadata()?;
                if m.dev() != old.dev() || m.ino() != old.ino() || m.nlink() != 1 {
                    return Err(std::io::Error::other("file changed before append"));
                }
                file.write_all(block.as_bytes())?;
                println!("  Done updated .gitignore");
            }
        }
        Ok(())
    };
    if let Err(e) = update() {
        let lines = block
            .lines()
            .filter(|l| l.starts_with('!'))
            .collect::<Vec<_>>();
        eprintln!(
            ".gitignore: {e}. Add missing lines by hand: {}",
            lines.join(" ")
        );
    } else if let Some(advice) = missing_advice(root) {
        eprintln!(".gitignore lacks the rule for .aida. {advice}");
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/bug_3113.rs"]
mod tests;
