// `aida init` command cluster, lifted verbatim out of `main.rs`
// (SPIKE-78 pure-movement extraction). The four init handlers
// (`handle_init_command`, `handle_init_distributed_worktree`,
// `handle_init_post_clone`, `handle_init_distributed_sibling`) plus the
// init-oriented scaffold helpers (`complete_init_scaffolding`, the
// `init_scaffold_*` /`commit_init_scaffolding` family,
// `build_initial_scaffold_requirement`, `enqueue_initial_scaffold_task`)
// live here. The SHARED scaffold machinery — discipline pack
// scaffolds, `.aida` gitignore helpers, and the whole memory-pack +
// frontmatter helper block — stays in `main.rs` because `aida scaffold`,
// `aida memories`, `digest`, and their tests also consume it; this module
// reaches all of it via `crate::`.
// trace:SPIKE-78 | ai:claude

use crate::{
    add_aida_gitignore_entries, attached_store_present, auto_allocate_initial_blocks,
    auto_allocate_initial_blocks_with_scope, branch_exists_anywhere, bypass_confirm, cli, commit,
    config_cmd, config_commit, config_lookup, config_path_for_project, confirm_destructive_reset,
    count_requirements_in_sqlite, count_requirements_in_store, current_user_id,
    decide_init_push_plan, detect_distributed_store, dispatch, ensure_discipline_pack_scaffold,
    ensure_project_manifest_scaffold, first_run, focus, forge, git_init_decision,
    gitlab_project_create, glyph, handle_init_minimal, history, hostname,
    init_autopilot_config_section, init_bootstrap, init_capture_config_section, init_cmd,
    init_contained_config_section, init_intake_config_section, init_store_mirror_config_section,
    init_ultraplan_config_section, init_worktree_config_section, init_worktree_pool_config_section,
    maintenance_schedule, maybe_offer_user_aida_instructions, maybe_prompt_agent_posture,
    maybe_prompt_confirm_bypass, maybe_prompt_init_config, permissions, project_capabilities,
    prompt_yes_no, protocol_cmd, read_project_config_value, refresh_seed_target,
    register_project_in_global_registry, resolve_node_name, run, scaffold_memory_pack,
    scaffold_refresh, scaffold_starter_roles, statusline_project_root, try_attach_store_worktree,
    unattached_distributed_root, unmanaged_nested_projects, write_scaffold_artifact,
    GitInitDecision, InitPushPlan, RefreshSeedTarget,
};

use crate::bounded_process::{probe_version_silent, VersionProbe, VERSION_PROBE_TIMEOUT};
use crate::process_retry::RetryEtxtbsy;
use anyhow::Result;
use colored::Colorize;

// trace:STORY-1728 | ai:claude
#[path = "init_cmd_args.rs"]
pub(crate) mod init_cmd_args;
pub(crate) use init_cmd_args::*;

// trace:STORY-2838 | ai:claude
#[path = "init_allowlist_report.rs"]
mod init_allowlist_report;

use aida_core::{
    determine_requirements_path, merge_agents_md_aida_block, seed_meta_requirements,
    AgentsMdBlockMerge, DatabaseBackend, Requirement, RequirementPriority, RequirementStatus,
    RequirementType, RequirementsStore, ScaffoldConfig, Scaffolder, Storage,
};
use anyhow::Context;
use clap::Parser;
use std::io::IsTerminal;

#[derive(Debug, Clone)]
pub(crate) struct PostInitHookContext {
    pub project_root: std::path::PathBuf,
    pub project_name: String,
    pub lang: String,
    pub remote_url: String,
    pub forge: String,
}

pub(crate) fn init_project_name(explicit: Option<&str>) -> String {
    explicit
        .map(str::to_string)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
        })
        .unwrap_or_default()
}

pub(crate) fn git_origin_url(root: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if url.is_empty() {
        None
    } else {
        Some(url)
    }
}

pub(crate) fn detect_init_forge(preferred: Option<&str>, remote_url: &str) -> String {
    if matches!(preferred, Some("github" | "gitlab")) {
        return preferred.unwrap().to_string();
    }
    let lower = remote_url.to_ascii_lowercase();
    if lower.contains("github.com") {
        "github".to_string()
    } else if lower.contains("gitlab.com") {
        "gitlab".to_string()
    } else {
        "none".to_string()
    }
}

// trace:TASK-1513 | ai:claude
fn user_home_dir() -> Result<std::path::PathBuf> {
    crate::home_dir().ok_or_else(|| anyhow::anyhow!("HOME is unset"))
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.is_file()
        && std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

fn post_init_hooks_dir() -> Result<std::path::PathBuf> {
    Ok(user_home_dir()?.join(".aida/init.d"))
}

// trace:STORY-828 | ai:codex
pub(crate) fn run_post_init_hooks(context: &PostInitHookContext) -> Result<()> {
    let hooks_dir = post_init_hooks_dir()?;
    run_post_init_hooks_from_dir(context, &hooks_dir)
}

fn run_post_init_hooks_from_dir(
    context: &PostInitHookContext,
    hooks_dir: &std::path::Path,
) -> Result<()> {
    if !hooks_dir.is_dir() {
        return Ok(());
    }

    let mut hooks = Vec::new();
    for entry in std::fs::read_dir(&hooks_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("sh") && is_executable_file(&path) {
            hooks.push(path);
        }
    }
    hooks.sort();
    if hooks.is_empty() {
        return Ok(());
    }

    let mut ok = 0usize;
    let mut failed = 0usize;
    for hook in hooks {
        // A newly written executable can transiently return ETXTBSY if a
        // concurrent fork inherited its writable fd. Retry before reporting
        // the hook as failed. trace:BUG-1202 | ai:codex
        let mut command = std::process::Command::new(&hook);
        command
            .current_dir(&context.project_root)
            .env("AIDA_INIT_PROJECT_ROOT", &context.project_root)
            .env("AIDA_INIT_PROJECT_NAME", &context.project_name)
            .env("AIDA_INIT_LANG", &context.lang)
            .env("AIDA_INIT_REMOTE_URL", &context.remote_url)
            .env("AIDA_INIT_FORGE", &context.forge);
        let status = crate::process_retry::command_status_retrying_etxtbsy(&mut command);
        match status {
            Ok(status) if status.success() => ok += 1,
            Ok(status) => {
                failed += 1;
                let code = status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string());
                let name = hook
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("<unknown>");
                eprintln!("post-init hook {name} failed with exit code {code}");
            }
            Err(e) => {
                failed += 1;
                let name = hook
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("<unknown>");
                eprintln!("post-init hook {name} failed to run: {e}");
            }
        }
    }

    println!("post-init hooks: {ok} ok, {failed} failed");
    Ok(())
}

pub(crate) fn handle_init_command(
    no_skills: bool,
    agent: Option<&str>,
    with_mcp: bool,
    no_hooks: bool,
    force: bool,
    verbose: bool,
    _name: Option<&str>,
    footprint: Option<crate::cli::InitFootprint>,
    commit_scaffold: bool,
) -> Result<()> {
    eprintln!(
        "{}: --centralized initializes a SQLite-canonical store, which is deprecated.",
        "warning".yellow().bold()
    );
    eprintln!(
        "         Run `aida init` (without flags) to use the recommended git-canonical store."
    );
    eprintln!();

    let db_path = std::path::PathBuf::from("requirements.db");

    // Check existing state
    if db_path.exists() && !force {
        maybe_repair_codex_hooks_on_reinit(std::path::Path::new("."), agent, no_hooks)?;
        eprintln!(
            "{} AIDA is already initialized in this directory (requirements.db exists).",
            "!".yellow()
        );
        eprintln!("  Use {} to reinitialize.", "--force".bold());
        eprintln!("  To refresh just the scaffolding (CLAUDE.md, .claude/skills/, hooks),");
        eprintln!("  use `aida scaffold apply --force` instead — preserves your store.");
        return Ok(());
    }

    // --force on a populated SQLite store would lose every requirement. Count
    // first; require the user to type "reset" to confirm if non-empty.
    if force && db_path.exists() {
        if let Ok(count) = count_requirements_in_sqlite(&db_path) {
            if count > 0 && !confirm_destructive_reset(count, &db_path)? {
                return Ok(());
            }
        }
    }

    // Create the database
    let storage = Storage::new(db_path.clone());
    let mut store = if db_path.exists() && force {
        storage.load()?
    } else {
        RequirementsStore::default()
    };

    // Seed META requirements
    seed_meta_requirements(&mut store)?;
    storage.save(&store)?;

    // Fresh init leaves docs/plans/ to the first plan-writing surface. A
    // refresh against an existing plan archive can still refresh the template.
    // trace:TASK-1193 | ai:codex
    let plans_dir = std::path::Path::new("docs/plans");
    if plans_dir.exists() {
        ensure_plan_template_scaffold(plans_dir, force)?;
    }

    // Run the shared workflow scaffolding (skills, hooks, mcp, codex).
    let root = std::env::current_dir().unwrap_or_default();
    let footprint = resolve_init_footprint(&root, footprint)?;
    complete_init_scaffolding(
        &root,
        &store,
        agent,
        with_mcp,
        no_skills,
        no_hooks,
        force,
        db_path.clone(),
        "Requirements database (SQLite)",
        verbose,
        footprint,
        // Legacy centralized first-init: commit only when asked.
        // trace:BUG-570 trace:TASK-3952 | ai:claude
        ScaffoldCommit::from_flag(commit_scaffold),
    )
}

/// Write `docs/plans/_TEMPLATE.md` from the embedded `plan-template.md`
/// template. Idempotent: creates `plans_dir`, then skips when the file already
/// exists unless `force` is set.
// trace:TASK-92 TASK-1193 | ai:codex
pub(crate) fn ensure_plan_template_scaffold(
    plans_dir: &std::path::Path,
    force: bool,
) -> Result<()> {
    std::fs::create_dir_all(plans_dir)?;
    let dest = plans_dir.join("_TEMPLATE.md");
    if dest.exists() && !force {
        return Ok(());
    }
    if let Some(content) = aida_core::templates::EMBEDDED_TEMPLATES.get("plan-template.md") {
        std::fs::write(&dest, content)?;
    }
    Ok(())
}

/// The canonical set of top-level paths `aida init` writes as scaffolding.
/// This is the ALLOW-LIST for the init self-commit (TASK-631) — the commit
/// stages exactly these and NEVER a bare `git add .`, so an `aida init` run
/// inside an existing repo with unrelated WIP can't sweep the user's changes
/// into the "chore: scaffold AIDA" commit.
///
/// Out of scope by design: user content, the `.aida-store/` worktree (it's a
/// separate orphan branch with its own commits), `.aida/cache.db` and other
/// runtime state (gitignored by the deny-by-default `.aida/*` rule).
/// `.aida/config.toml` and `.aida/project.toml` are the tracked exceptions
/// under `.aida/`.
// trace:TASK-631 | ai:claude
pub(crate) fn init_scaffold_candidate_paths() -> &'static [&'static str] {
    &[
        ".gitignore",
        ".aida/config.toml",
        // trace:STORY-781 | ai:claude — the manifest is checked in by design.
        ".aida/project.toml",
        ".mcp.json",
        "CLAUDE.md",
        "AGENTS.md",
        ".claude",
        ".codex",
        // trace:TASK-457 | ai:claude
        ".antigravity",
        "docs/plans",
        ".aida/discipline",
        "docs/agents",
        "docs/extending-skills.md",
    ]
}

// trace:STORY-830 | ai:codex
pub(crate) fn init_scaffold_candidate_paths_for_footprint(
    footprint: crate::cli::InitFootprint,
) -> &'static [&'static str] {
    match footprint {
        crate::cli::InitFootprint::Full => init_scaffold_candidate_paths(),
        crate::cli::InitFootprint::Minimal => &[".gitignore", ".aida/config.toml"],
        crate::cli::InitFootprint::MemoryLane => &[
            ".gitignore",
            ".aida/config.toml",
            "CLAUDE.md",
            "AGENTS.md",
            // trace:BUG-1135 | ai:claude — dir-form: Antigravity only sees
            // `.claude/skills/<name>/SKILL.md`, not a flat `<name>.md`.
            ".claude/skills/aida-capture/SKILL.md",
            ".claude/skills/aida-learn/SKILL.md",
            // trace:BUG-1639 | ai:claude
            ".agents/skills/aida-capture/SKILL.md",
            ".agents/skills/aida-learn/SKILL.md",
            ".codex/skills/aida-capture/SKILL.md",
            ".codex/skills/aida-learn/SKILL.md",
            // The per-pack delivered-skills manifests (TASK-1503) belong in
            // the scaffold commit too. trace:BUG-1645 | ai:claude
            ".claude/skills/.aida-delivered",
            ".agents/skills/.aida-delivered",
            ".codex/skills/.aida-delivered",
        ],
    }
}

/// Filter [`init_scaffold_candidate_paths`] to the ones that actually exist
/// on disk under `root`. Pure (modulo filesystem reads) so it can be unit
/// tested against a temp dir. Returns paths relative to `root`, suitable for
/// passing straight to `git add`. Full init also reports its newly created README.
// trace:TASK-631 | ai:claude
fn init_scaffold_commit_paths(
    root: &std::path::Path,
    footprint: crate::cli::InitFootprint,
    created_readme: bool,
) -> Vec<String> {
    let mut paths: Vec<String> = init_scaffold_candidate_paths_for_footprint(footprint)
        .iter()
        .filter(|p| root.join(p).exists())
        .map(|p| p.to_string())
        .collect();
    if footprint == crate::cli::InitFootprint::Full {
        paths.extend(portable_pack_commit_paths(root));
        if created_readme {
            paths.push("README.md".to_string());
        }
    }
    paths
}

/// AIDA's own entries in the shared `.agents/skills/` directory: each skill
/// directory AIDA ships (the portable inventory) and the delivered-skills
/// manifest. Never the whole directory, which may hold other tools' skills,
/// nor a user-authored `aida-*` skill AIDA does not ship.
// trace:BUG-1639 | ai:claude
fn portable_pack_commit_paths(root: &std::path::Path) -> Vec<String> {
    use aida_core::scaffolding::inventory::{portable_skill_inventory, PORTABLE_PACK};
    use aida_core::scaffolding::refresh::DELIVERED_MANIFEST;
    let Ok(entries) = std::fs::read_dir(root.join(PORTABLE_PACK)) else {
        return Vec::new();
    };
    let shipped = portable_skill_inventory(&ScaffoldConfig::default());
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| shipped.contains_key(n) || n == DELIVERED_MANIFEST)
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|n| format!("{PORTABLE_PACK}/{n}"))
        .collect()
}

/// How init treats a commit of the files it wrote to the user's branch.
// trace:TASK-3952 | ai:claude
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScaffoldCommit {
    /// Bootstrap clone of an existing project: never commit, never ask
    /// (BUG-570).
    Suppress,
    /// First-init default: leave the files uncommitted; at a terminal, ask
    /// (default no).
    Ask,
    /// `--commit`: commit without asking.
    Commit,
}

impl ScaffoldCommit {
    fn from_flag(commit: bool) -> Self {
        if commit {
            Self::Commit
        } else {
            Self::Ask
        }
    }
}

/// Decide whether init should commit its scaffolding (`Some(true)`), leave it
/// uncommitted (`Some(false)`), or ask the operator (`None`). Pure so the
/// branch is unit-testable without a real TTY.
///
/// `--commit` always commits. Otherwise an explicit `AIDA_INIT_COMMIT_SCAFFOLD`
/// override wins (`1`/`true`/`yes`/`on` → commit, `0`/`false`/`no`/`off` →
/// never). With neither, a person who can see the question is asked
/// ([`init_can_ask`]) and everything else (CI, scripts, agents, piped) leaves the files uncommitted: init never commits to the
/// user's branch unless asked.
// trace:TASK-631 trace:TASK-3952 | ai:claude
fn should_auto_commit_scaffold(
    commit_requested: bool,
    can_ask: bool,
    env_override: Option<&str>,
) -> Option<bool> {
    if commit_requested {
        return Some(true);
    }
    if let Some(raw) = env_override {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return Some(true),
            "0" | "false" | "no" | "off" => return Some(false),
            _ => {}
        }
    }
    if can_ask {
        None
    } else {
        Some(false)
    }
}

/// Files and lines under `path` (a file, or a directory walked recursively).
/// Symlinks count as one file with no lines and are never followed.
// trace:TASK-3952 | ai:claude
fn count_files_and_lines(path: &std::path::Path) -> (usize, usize) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if meta.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return (0, 0);
        };
        entries.flatten().fold((0, 0), |(f, l), e| {
            let (ef, el) = count_files_and_lines(&e.path());
            (f + ef, l + el)
        })
    } else if meta.is_file() {
        let bytes = std::fs::read(path).unwrap_or_default();
        let mut lines = bytes.iter().filter(|&&b| b == b'\n').count();
        if bytes.last().is_some_and(|&b| b != b'\n') {
            lines += 1;
        }
        (1, lines)
    } else {
        (1, 0)
    }
}

/// One display row per scaffold path, `path  (N files, M lines)`, then a
/// total. AIDA's entries in the shared `.agents/skills/` directory collapse
/// into one row so the listing stays readable.
// trace:TASK-3952 | ai:claude
fn scaffold_summary_rows(root: &std::path::Path, paths: &[String]) -> Vec<String> {
    use aida_core::scaffolding::inventory::PORTABLE_PACK;
    let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let both = |f: usize, l: usize| format!("{}, {}", plural(f, "file"), plural(l, "line"));
    let pack_prefix = format!("{PORTABLE_PACK}/");
    let (mut rows, mut pack, mut total) = (Vec::new(), None::<(usize, usize)>, (0, 0));
    for p in paths {
        let full = root.join(p);
        let (files, lines) = count_files_and_lines(&full);
        total = (total.0 + files, total.1 + lines);
        if p.starts_with(&pack_prefix) {
            let (f, l) = pack.unwrap_or((0, 0));
            pack = Some((f + files, l + lines));
        } else if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
            rows.push(format!("{p}  ({})", both(files, lines)));
        } else {
            rows.push(format!("{p}  ({})", plural(lines, "line")));
        }
    }
    if let Some((f, l)) = pack {
        rows.push(format!("{PORTABLE_PACK}  ({})", both(f, l)));
    }
    rows.push(format!("in all: {}", both(total.0, total.1)));
    rows
}

/// Render the stageable scaffold paths verbatim so the hint stages only the
/// individual shipped skills selected by `portable_pack_commit_paths`.
// trace:TASK-3952 | ai:claude
// trace:TASK-3580 | ai:codex
fn git_add_hint_paths(paths: &[String]) -> String {
    let quote = |e: String| crate::cast_recording::shell_quote(&e);
    let mut words = paths.to_vec();
    words.extend(backup_exclusions(paths).into_iter().map(quote));
    words.join(" ")
}

/// One `:(exclude)` pathspec per posture backup that lies below one of `paths`,
/// so staging a folder such as `.codex` never stages the user's old settings.
// trace:STORY-3315 | ai:claude
fn backup_exclusions(paths: &[String]) -> Vec<String> {
    let below = |b: &String| paths.iter().any(|p| std::path::Path::new(b).starts_with(p));
    let backups = crate::config_cmd::local_posture_backup_paths();
    let spec = |b| format!(":(exclude){b}");
    backups.into_iter().filter(below).map(spec).collect()
}

/// Why the commit must stop: a posture backup staged now that was not staged
/// `before`, or git could not tell (before or after the add).
// trace:STORY-3315 | ai:claude
fn backup_staged_since(root: &std::path::Path, before: Option<&[String]>) -> Option<String> {
    let (Some(before), Some(now)) = (before, staged_backups(root)) else {
        return Some("init could not check for a staged backup of your private settings".into());
    };
    let new = now.into_iter().find(|b| !before.contains(b))?;
    Some(format!("{new} holds your earlier private settings and is staged. Unstage it with `git restore --staged {new}`, then commit the rest"))
}

/// The posture backups that are staged now (index differs from HEAD), or
/// `None` when git cannot tell: that is never "nothing staged".
// trace:STORY-3315 | ai:claude
fn staged_backups(root: &std::path::Path) -> Option<Vec<String>> {
    let backups = crate::config_cmd::local_posture_backup_paths();
    let mut git = aida_core::git_ops::host_git_command(root);
    let diff = ["diff", "--cached", "--name-only", "--"];
    let out = git.args(diff).args(&backups).output().ok();
    let text = String::from_utf8(out.filter(|o| o.status.success())?.stdout).ok()?;
    Some(text.lines().map(String::from).collect())
}

/// The printed `git add -f` for ignored scaffold paths, with the same exclusions.
// trace:STORY-3315 | ai:claude
fn force_add_hint(ignored: &[String]) -> String {
    format!("git add -f {}", git_add_hint_paths(ignored))
}

/// BUG-565: split scaffold paths into `(to_stage, ignored)` by asking git which
/// of them the repo's `.gitignore` covers — `git check-ignore <paths...>` prints
/// exactly the ignored subset (exit 0 = some matched, 1 = none matched, 128 =
/// error). We do NOT pass `--no-index`: a path that is *already tracked* would
/// stage fine via `git add`, so it must not be filtered out; we only want to
/// drop the paths `git add` would actually refuse (untracked + ignored). On any
/// spawn/other error we fail OPEN (treat nothing as ignored) so a check failure
/// never silently drops scaffolding — the subsequent stage will surface it.
// Order within each bucket follows the input. trace:BUG-565 | ai:claude
fn partition_scaffold_paths_by_gitignore(
    root: &std::path::Path,
    paths: &[String],
) -> (Vec<String>, Vec<String>) {
    if paths.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("check-ignore")
        .args(paths)
        .output();
    let ignored: std::collections::HashSet<String> = match output {
        // exit 128 ⇒ git error (e.g. not a repo): fail open, ignore nothing.
        Ok(out) if out.status.code() != Some(128) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => std::collections::HashSet::new(),
    };
    let mut to_stage = Vec::new();
    let mut skipped = Vec::new();
    for p in paths {
        if ignored.contains(p) {
            skipped.push(p.clone());
        } else {
            to_stage.push(p.clone());
        }
    }
    (to_stage, skipped)
}

/// After scaffolding is on disk, commit init's OWN created paths so a fresh
/// clone / session worktree inherits the scaffolding without the operator
/// having to remember the manual `git add . && git commit` step (BUG-445,
/// BUG-433, BUG-73 family). Auto-commits when non-interactive; prompts
/// (default-Y) on a TTY after printing the exact paths it will stage.
///
/// Scoped to [`init_scaffold_commit_paths`] — never `git add .`. Returns
/// `Ok(true)` when a commit was made (so the caller can dedup the onboarding
/// "commit scaffolding" task), `Ok(false)` otherwise. Best-effort: a git
// failure here is a soft note, not a fatal init error. trace:TASK-631 | ai:claude
/// Whether init's own scaffold commit is stranded on the code branch, and what
/// to say about it.
///
/// BUG-789: init pushes the orphan store and reports that push, then makes the
/// `chore: scaffold AIDA` commit on the code branch and does NOT push it. The
/// non-push is a defensible safe default — pushing a user's code branch
/// unprompted, possibly onto a shared trunk, is not init's call. Reporting a
/// push while silently stranding a second commit is not defensible: the
/// reasonable reading of "AIDA initialized ✓" plus "pushed orphan branch" is
/// "everything is pushed", and a second clone taken at that moment gets the
/// store but none of the scaffolding.
///
/// Note the ordering that makes this bite on EVERY path, not just the one that
/// prompted the report: the scaffold commit is created after the push block
/// runs, so even the push-to-create case (which does push the code branch, for
/// unrelated default-branch reasons — BUG-559) still leaves it behind.
///
/// Pure so the wording is testable without a repository.
// trace:BUG-789 | ai:claude
fn unpushed_scaffold_note(
    branch: &str,
    has_origin: bool,
    remote_branch_known: bool,
    ahead: u32,
) -> Option<String> {
    // No remote at all: nothing to push to, so nothing to say.
    if !has_origin {
        return None;
    }
    let tail =
        format!("run `git push -u origin {branch}` so a second clone gets the scaffolding too");
    if !remote_branch_known {
        return Some(format!(
            "`{branch}` has not been pushed yet (the orphan store has) — {tail}."
        ));
    }
    if ahead == 0 {
        return None;
    }
    Some(format!(
        "{ahead} commit{} on `{branch}` {} not pushed, including the scaffolding — {tail}.",
        if ahead == 1 { "" } else { "s" },
        if ahead == 1 { "is" } else { "are" },
    ))
}

/// BUG-794: which agent profiles an init scaffolds — the allow-list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AgentSelection {
    pub claude: bool,
    pub codex: bool,
    pub antigravity: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentSelectionWithSource {
    pub selection: AgentSelection,
    pub path: std::path::PathBuf,
}

impl AgentSelection {
    fn all() -> Self {
        Self {
            claude: true,
            codex: true,
            antigravity: true,
        }
    }

    fn names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.claude {
            names.push("claude");
        }
        if self.codex {
            names.push("codex");
        }
        if self.antigravity {
            names.push("antigravity");
        }
        names
    }

    pub(crate) fn apply_to_scaffold_config(&self, config: &mut ScaffoldConfig, with_mcp: bool) {
        config.generate_claude_md = self.claude;
        config.generate_claude_local_md = self.claude;
        config.generate_commands = self.claude;
        config.generate_skills = self.claude;
        config.generate_claude_code_hooks = self.claude;
        // trace:STORY-1129 | ai:codex
        // CLI-capable agents default to the token-efficient CLI/TOON lane.
        // MCP registration is explicit opt-in via `aida init --with-mcp`.
        config.generate_mcp_json = self.claude && with_mcp;
        // AGENTS.md is the cross-vendor instructions standard — needed by any
        // non-Claude profile, skipped for Claude-only (matching the old arm).
        config.generate_agents_md = self.codex || self.antigravity;
        config.generate_codex_skills = self.codex;
        config.generate_codex_config = self.codex && with_mcp;
        config.generate_antigravity_skills = self.antigravity;
    }
}

/// Parse `--agent`. Accepted forms:
///   - `claude` / `codex` / `antigravity` — that profile only
///   - a comma-list (`claude,codex`) — exactly those profiles
///   - `both` — `claude,codex` exactly. NOT antigravity: the name says two,
///     and the old behavior of quietly including a third agent is the bug.
///   - `all` — every profile; the default, byte-identical to an unflagged init.
/// Pure, so the allow-list semantics are unit-testable.
// trace:BUG-794 | ai:claude
pub(crate) fn parse_agent_selection(agent: &str) -> Result<AgentSelection> {
    let norm = agent.trim().to_ascii_lowercase();
    match norm.as_str() {
        "all" => return Ok(AgentSelection::all()),
        "both" => {
            return Ok(AgentSelection {
                claude: true,
                codex: true,
                antigravity: false,
            })
        }
        _ => {}
    }
    let mut sel = AgentSelection {
        claude: false,
        codex: false,
        antigravity: false,
    };
    for part in norm.split(',') {
        match part.trim() {
            "claude" => sel.claude = true,
            "codex" => sel.codex = true,
            "antigravity" | "agy" => sel.antigravity = true,
            "" => {}
            other => anyhow::bail!(
                "Invalid --agent value '{other}'. Use claude, codex, antigravity, \
                 a comma-list of those, both (= claude,codex), or all."
            ),
        }
    }
    if sel
        == (AgentSelection {
            claude: false,
            codex: false,
            antigravity: false,
        })
    {
        anyhow::bail!(
            "--agent selected no profiles — name at least one of claude, codex, antigravity"
        );
    }
    Ok(sel)
}

// trace:BUG-3053 | ai:codex
// None means both attempts timed out. A failed exit or spawn is final.
pub(crate) fn agent_cli_detected(program: &str, timeout: std::time::Duration) -> Option<bool> {
    retry_version_probe(|| probe_version_silent(program.as_ref(), timeout))
}

fn retry_version_probe(mut probe: impl FnMut() -> VersionProbe) -> Option<bool> {
    let result = match probe() {
        VersionProbe::TimedOut => probe(),
        other => other,
    };
    (!matches!(result, VersionProbe::TimedOut)).then(|| result.banner().is_some())
}

pub(crate) const ANTIGRAVITY_AIDA_MCP_JSON: &str =
    r#"{"name":"aida","command":"aida","args":["mcp-serve"]}"#;
const ANTIGRAVITY_MCP_OFFERED_SENTINEL: &str = ".aida/antigravity-mcp-aida.offered";
const ANTIGRAVITY_MCP_REGISTERED_SENTINEL: &str = ".aida/antigravity-mcp-aida.registered";

pub(crate) fn antigravity_aida_mcp_add_command() -> String {
    format!("antigravity --add-mcp '{}'", ANTIGRAVITY_AIDA_MCP_JSON)
}

fn antigravity_mcp_sentinel_path(name: &str) -> Option<std::path::PathBuf> {
    Some(crate::aida_home_dir()?.join(name))
}

fn mark_antigravity_mcp_sentinel(name: &str) -> Result<()> {
    let Some(path) = antigravity_mcp_sentinel_path(name) else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, "aida\n")?;
    Ok(())
}

fn antigravity_mcp_sentinel_exists(name: &str) -> bool {
    antigravity_mcp_sentinel_path(name).is_some_and(|p| p.exists())
}

fn json_value_has_aida_mcp(value: &serde_json::Value) -> bool {
    let command_is_aida = |v: &serde_json::Value| {
        v.get("command").and_then(|c| c.as_str()) == Some("aida")
            && v.get("args")
                .and_then(|a| a.as_array())
                .is_some_and(|args| args.iter().any(|arg| arg.as_str() == Some("mcp-serve")))
    };
    if command_is_aida(value) {
        return true;
    }
    if value.get("name").and_then(|n| n.as_str()) == Some("aida") && command_is_aida(value) {
        return true;
    }
    if let Some(server) = value.get("mcpServers").and_then(|m| m.get("aida")) {
        return command_is_aida(server);
    }
    match value {
        serde_json::Value::Array(items) => items.iter().any(json_value_has_aida_mcp),
        serde_json::Value::Object(map) => map.values().any(json_value_has_aida_mcp),
        _ => false,
    }
}

fn antigravity_profile_config_paths() -> Vec<std::path::PathBuf> {
    let Some(home) = crate::aida_home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".config/Antigravity/User/settings.json"),
        home.join(".config/antigravity/settings.json"),
        home.join(".config/antigravity/mcp.json"),
        home.join(".gemini/settings.json"),
        home.join(".gemini/antigravity-cli/settings.json"),
    ]
}

fn antigravity_profile_has_aida_mcp() -> bool {
    antigravity_profile_config_paths().into_iter().any(|path| {
        let Ok(body) = std::fs::read_to_string(path) else {
            return false;
        };
        serde_json::from_str::<serde_json::Value>(&body)
            .map(|value| json_value_has_aida_mcp(&value))
            .unwrap_or(false)
    })
}

pub(crate) fn antigravity_aida_mcp_registered() -> bool {
    match std::env::var("AIDA_TEST_ANTIGRAVITY_MCP_REGISTERED") {
        Ok(v) => return matches!(v.as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => {}
    }
    antigravity_mcp_sentinel_exists(ANTIGRAVITY_MCP_REGISTERED_SENTINEL)
        || antigravity_profile_has_aida_mcp()
}

pub(crate) fn antigravity_binary_detected() -> bool {
    match std::env::var("AIDA_TEST_ANTIGRAVITY_BINARY") {
        Ok(v) => return matches!(v.as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => {}
    }
    agent_cli_detected("antigravity", VERSION_PROBE_TIMEOUT) == Some(true)
}

fn antigravity_mcp_prompt_tty() -> bool {
    if matches!(
        std::env::var("AIDA_TEST_ANTIGRAVITY_MCP_TTY").as_deref(),
        Ok("1" | "true" | "yes" | "on")
    ) {
        return true;
    }
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn antigravity_mcp_prompt_accepts() -> Result<bool> {
    if let Ok(v) = std::env::var("AIDA_TEST_ANTIGRAVITY_MCP_ACCEPT") {
        return Ok(matches!(v.as_str(), "1" | "true" | "yes" | "on"));
    }
    prompt_yes_no("  Register AIDA with Antigravity now? [Y/n] ", true)
}

fn run_antigravity_mcp_add() -> Result<()> {
    if let Ok(path) = std::env::var("AIDA_TEST_ANTIGRAVITY_MCP_ARGV_OUT") {
        std::fs::write(path, antigravity_aida_mcp_add_command())?;
        return Ok(());
    }
    let output = std::process::Command::new("antigravity")
        .args(["--add-mcp", ANTIGRAVITY_AIDA_MCP_JSON])
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        anyhow::bail!("antigravity --add-mcp failed")
    }
}

// trace:STORY-835 | ai:codex
fn maybe_offer_antigravity_mcp_registration() -> Result<()> {
    if !antigravity_binary_detected() || antigravity_aida_mcp_registered() {
        return Ok(());
    }

    let command = antigravity_aida_mcp_add_command();
    if !antigravity_mcp_prompt_tty() {
        println!("  Antigravity MCP not registered; run: {command}");
        return Ok(());
    }
    if antigravity_mcp_sentinel_exists(ANTIGRAVITY_MCP_OFFERED_SENTINEL) {
        return Ok(());
    }

    println!();
    println!("{}", "Machine setup — Antigravity MCP".bold());
    println!("  AIDA can register its MCP server in your Antigravity user profile.");
    println!("  Command: {command}");
    mark_antigravity_mcp_sentinel(ANTIGRAVITY_MCP_OFFERED_SENTINEL)?;
    if antigravity_mcp_prompt_accepts()? {
        match run_antigravity_mcp_add() {
            Ok(()) => {
                mark_antigravity_mcp_sentinel(ANTIGRAVITY_MCP_REGISTERED_SENTINEL)?;
                println!(
                    "  {} Antigravity MCP server configured",
                    crate::glyph(crate::glyphs::Glyph::Check).green()
                );
            }
            Err(e) => {
                println!(
                    "  {} Antigravity MCP registration failed: {e}; run: {command}",
                    "Warning:".yellow()
                );
            }
        }
    } else {
        println!("  Run when ready: {command}");
    }
    Ok(())
}

fn detected_agent_selection() -> AgentSelection {
    detect_agents(VERSION_PROBE_TIMEOUT).0
}

fn detect_agents(
    timeout: std::time::Duration,
) -> (AgentSelection, Vec<(&'static str, &'static str)>) {
    // trace:STORY-807 | ai:codex
    let mut timed_out = Vec::new();
    let mut names = Vec::new();
    for profile in &aida_core::vendors::PROFILES {
        let mut expired = None;
        let found = profile.aliases.iter().any(|alias| {
            let result = agent_cli_detected(alias, timeout);
            if result.is_none() {
                expired = Some(*alias);
            }
            result == Some(true)
        });
        if found {
            names.push(profile.launch_name);
        } else if let Some(program) = expired {
            timed_out.push((program, profile.launch_name));
        }
    }
    if names.is_empty() {
        return (AgentSelection::all(), timed_out);
    }
    let selection = parse_agent_selection(&names.join(",")).expect("registered agent names");
    (selection, timed_out)
}

fn resolve_init_agent_selection_for_root(
    project_root: &std::path::Path,
    agent: Option<&str>,
    timeout: std::time::Duration,
) -> Result<AgentSelection> {
    if let Some(agent) = agent {
        return parse_agent_selection(agent);
    }

    let (mut detected, timed_out) = detect_agents(timeout);
    // trace:BUG-1117 | ai:codex
    // A codex-vendor project must get the discoverable `.agents/skills/`
    // surface even when binary auto-detection would otherwise omit Codex.
    // trace:BUG-1639 | ai:claude
    if aida_core::agents_config::resolve_default_vendor(project_root).as_deref() == Some("codex") {
        detected.codex = true;
    }
    for (program, vendor) in timed_out {
        let mut names = detected.names();
        if names.contains(&vendor) {
            continue;
        }
        names.push(vendor);
        let list = crate::cast_recording::shell_quote(&names.join(","));
        eprintln!("Note: {program} did not answer --version twice within {}s, so {vendor} is left out of the suggested agents. To include it on first setup, run `aida init --agent {list}`. After init, add \"{vendor}\" to [agents] enabled in .aida/config.toml or the overriding .aida/agents.toml.", timeout.as_secs());
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(detected);
    }

    prompt_init_agent_selection(detected, |default| {
        print!("Scaffold agent support for: {default} — Enter to accept, or edit: ");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(line)
    })
}

// Keep the actual interactive selection as a value, rather than rereading
// configuration whose precedence can differ from this invocation's choice.
// trace:BUG-2513 | ai:codex
fn prompt_init_agent_selection(
    detected: AgentSelection,
    read_choice: impl FnOnce(&str) -> Result<String>,
) -> Result<AgentSelection> {
    let line = read_choice(&detected.names().join(","))?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(detected)
    } else {
        parse_agent_selection(trimmed)
    }
}

// trace:STORY-830 | ai:codex
fn parse_init_footprint(raw: &str) -> Option<crate::cli::InitFootprint> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" | "default" | "team" => Some(crate::cli::InitFootprint::Full),
        "minimal" | "min" | "clean" => Some(crate::cli::InitFootprint::Minimal),
        "memory-lane" | "memory_lane" | "memory" | "lane" | "reflex" => {
            Some(crate::cli::InitFootprint::MemoryLane)
        }
        _ => None,
    }
}

// trace:STORY-830 | ai:codex
pub(crate) fn read_init_footprint(
    project_root: &std::path::Path,
) -> Option<crate::cli::InitFootprint> {
    let cfg = read_project_config_value(project_root)?;
    let raw = config_lookup(Some(&cfg), "scaffold", "footprint")?.as_str()?;
    parse_init_footprint(raw)
}

/// May init merge the AIDA block through a symlinked `AGENTS.md` at
/// `full_path`? Only when the link resolves to a regular file inside the
/// project root (e.g. `AGENTS.md -> CLAUDE.md`) that is not a template master
/// under `aida-core/templates/`. Any other symlink is skipped (BUG-718).
// trace:BUG-1645 | ai:claude
pub(crate) fn agents_md_link_merge_allowed(
    root: &std::path::Path,
    full_path: &std::path::Path,
) -> bool {
    let (Ok(target), Ok(root)) = (
        std::fs::canonicalize(full_path),
        std::fs::canonicalize(root),
    ) else {
        return false;
    };
    target.is_file()
        && target.starts_with(&root)
        && !target.starts_with(root.join("aida-core").join("templates"))
}

/// The two reflex skills the memory-lane footprint installs.
// trace:BUG-1645 | ai:claude
pub(crate) const MEMORY_LANE_SKILLS: [&str; 2] = ["aida-capture", "aida-learn"];

/// Does this project look like a memory-lane install made before the
/// footprint was saved (STORY-830)? True when at least one skill pack holds a
/// memory-lane skill, no pack holds any other AIDA skill, no pack's manifest
/// records a non-memory-lane skill (delivered or opted out), and there is no
/// full-install marker (`.claude/AIDA.md`, `.claude/commands/aida-*`).
// trace:BUG-1645 | ai:claude
// trace:TASK-1536 | ai:agy
pub(crate) fn looks_like_memory_lane(project_root: &std::path::Path) -> bool {
    use aida_core::scaffolding::refresh::{read_skill_manifest, skill_present};
    // Only a full install writes `.claude/AIDA.md` or `.claude/commands/aida-*`:
    // a pruned or interrupted full install is not memory-lane.
    if project_root.join(".claude/AIDA.md").exists() {
        return false;
    }
    if let Ok(entries) = std::fs::read_dir(project_root.join(".claude/commands")) {
        if entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("aida-"))
        {
            return false;
        }
    }
    let mut lane_skill_seen = false;
    // trace:BUG-1639 | ai:claude
    for pack in [
        ".claude/skills",
        ".agents/skills",
        ".codex/skills",
        ".antigravity/skills",
    ] {
        let dir = project_root.join(pack);
        if !dir.is_dir() {
            continue;
        }
        match read_skill_manifest(&dir) {
            Ok(None) => {}
            Ok(Some(m)) => {
                // Only a non-memory-lane name (delivered or opted out) shows
                // a full install once tracked this pack; opting out of
                // aida-capture/aida-learn is a memory-lane choice.
                if m.delivered
                    .iter()
                    .chain(&m.opted_out)
                    .any(|n| !MEMORY_LANE_SKILLS.contains(&n.as_str()))
                {
                    return false;
                }
            }
            Err(_) => return false,
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(raw) = file_name.to_str() else {
                continue;
            };
            let name = raw.strip_suffix(".md").unwrap_or(raw);
            if !name.starts_with("aida-") || !skill_present(&dir, name) {
                continue;
            }
            if MEMORY_LANE_SKILLS.contains(&name) {
                lane_skill_seen = true;
            } else {
                return false;
            }
        }
    }
    // trace:TASK-1536 | ai:agy
    // A lane created before saved footprints, with no skills, is recognised
    // as a lane when AGENTS.md has the memory-lane block heading.
    let lane_agents_heading_seen = has_memory_lane_agents_heading(project_root);
    lane_skill_seen || lane_agents_heading_seen
}

/// The project's footprint: the saved `[scaffold] footprint`, else
/// memory-lane when the skill packs hold only the memory-lane skills (a
/// memory-lane project from before the footprint was saved), else `None`.
/// Automatic refresh and doctor use it so such a project is never nudged
/// toward the full skill set.
// trace:BUG-1645 | ai:claude
pub(crate) fn effective_init_footprint(
    project_root: &std::path::Path,
) -> Option<crate::cli::InitFootprint> {
    read_init_footprint(project_root).or_else(|| {
        looks_like_memory_lane(project_root).then_some(crate::cli::InitFootprint::MemoryLane)
    })
}

// trace:STORY-830 | ai:codex
pub(crate) fn write_init_footprint(
    project_root: &std::path::Path,
    footprint: crate::cli::InitFootprint,
) -> Result<()> {
    let value = match footprint {
        crate::cli::InitFootprint::Full => "full",
        crate::cli::InitFootprint::Minimal => "minimal",
        crate::cli::InitFootprint::MemoryLane => "memory-lane",
    };
    crate::config_edit::set_kv(
        &config_path_for_project(project_root),
        "scaffold",
        "footprint",
        toml_edit::Value::from(value),
    )
}

// trace:STORY-830 | ai:codex
pub(crate) fn resolve_init_footprint(
    project_root: &std::path::Path,
    explicit: Option<crate::cli::InitFootprint>,
) -> Result<crate::cli::InitFootprint> {
    if let Some(fp) = explicit {
        return Ok(fp);
    }
    if let Some(fp) = read_init_footprint(project_root) {
        return Ok(fp);
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(crate::cli::InitFootprint::Full);
    }

    println!("Setup style:");
    println!(
        "  [1] Full - team adoption scaffold: agent packs, docs, hooks, MCP config (recommended)"
    );
    println!("  [2] Minimal - clean repo: store + config only");
    println!("  [3] Memory lane - store + reflex capture/learn skills only");
    print!("Choose setup style [1]: ");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let trimmed = line.trim();
    if trimmed == "2" || trimmed.eq_ignore_ascii_case("minimal") {
        Ok(crate::cli::InitFootprint::Minimal)
    } else if trimmed == "3"
        || trimmed.eq_ignore_ascii_case("memory-lane")
        || trimmed.eq_ignore_ascii_case("memory")
    {
        Ok(crate::cli::InitFootprint::MemoryLane)
    } else {
        Ok(crate::cli::InitFootprint::Full)
    }
}

// trace:STORY-830 | ai:codex
fn ensure_minimal_cache(root: &std::path::Path, db_path: &std::path::Path) {
    // trace:TASK-2707 | ai:claude
    let cache_path = aida_core::db::project_cache_path(root);
    if cache_path.exists() {
        return;
    }
    if let Some(dir) = cache_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let source = if db_path.is_absolute() {
        db_path.to_path_buf()
    } else {
        root.join(db_path)
    };
    if let Ok(store) = Storage::new(&source).load() {
        // A derived copy, not a write or import: copy it raw and unstamped.
        // trace:STORY-1674 | ai:claude
        let _ = Storage::new(&cache_path).save_unstamped(&store);
    }
}

// trace:STORY-1093 | ai:codex
fn memory_lane_project_name(store: &RequirementsStore) -> &str {
    if !store.title.is_empty() {
        &store.title
    } else if !store.name.is_empty() {
        &store.name
    } else {
        "Project"
    }
}

/// The heading that marks an AIDA-AUTOGEN block as the memory-lane block
/// (as opposed to the full conventions block).
// trace:BUG-1662 | ai:claude
// trace:TASK-1536 | ai:agy
pub(crate) const MEMORY_LANE_BLOCK_HEADING: &str = "# AIDA Memory Lane";

/// Does AGENTS.md carry the memory-lane block heading?
// trace:TASK-1536 | ai:agy
pub(crate) fn has_memory_lane_agents_heading(project_root: &std::path::Path) -> bool {
    let Ok(content) = std::fs::read_to_string(project_root.join("AGENTS.md")) else {
        return false;
    };
    if let Some(block) = aida_core::scaffolding::extract_aida_block(&content) {
        block
            .lines()
            .any(|l| l.trim_end() == MEMORY_LANE_BLOCK_HEADING)
    } else {
        content
            .lines()
            .any(|l| l.trim_end() == MEMORY_LANE_BLOCK_HEADING)
    }
}

/// The current memory-lane block for a file whose AIDA-AUTOGEN block is a
/// memory-lane block, keeping the storage line it was written with. `None`
/// when the file has no complete AIDA block, or its block is not the
/// memory-lane block (refresh then leaves it alone rather than guess).
// trace:BUG-1662 | ai:claude
pub(crate) fn current_memory_lane_block(existing: &str) -> Option<String> {
    let block = aida_core::scaffolding::extract_aida_block(existing)?;
    if !block
        .lines()
        .any(|l| l.trim_end() == MEMORY_LANE_BLOCK_HEADING)
    {
        return None;
    }
    let label = block
        .lines()
        .find_map(|l| l.strip_prefix("Storage: "))?
        .trim_end();
    Some(memory_lane_guidance_block(label))
}

// trace:STORY-1093 | ai:codex
fn memory_lane_guidance_block(storage_label: &str) -> String {
    format!(
        "<!-- AIDA-AUTOGEN-BEGIN -->\n\
         # AIDA Memory Lane\n\
         \n\
         This project uses AIDA as a lightweight requirements and memory store.\n\
         Requirements live in AIDA, not in a parallel `REQUIREMENTS.md` file.\n\
         \n\
         Storage: {storage_label}\n\
         \n\
         ## Daily Commands\n\
         \n\
         ```bash\n\
         aida list\n\
         aida show <ID>\n\
         aida search \"<query>\"\n\
         aida add --title \"...\" --type task --status draft\n\
         aida comment add <ID> \"note...\"\n\
         aida history\n\
         ```\n\
         \n\
         ## Trace Comments\n\
         \n\
         Link code to requirements with `// trace:<SPEC-ID> | ai:<tool>` near the relevant implementation.\n\
         \n\
         ## Reflex Skills\n\
         \n\
         Use `/aida-capture` to sweep a session for missed requirements.\n\
         Use `/aida-learn` when a rule, lesson, or convention should become durable.\n\
         <!-- AIDA-AUTOGEN-END -->\n"
    )
}

// trace:STORY-1093 | ai:codex
fn memory_lane_claude_md(store: &RequirementsStore, storage_label: &str) -> String {
    format!(
        "# CLAUDE.md\n\
         \n\
         Guidance for Claude Code working in this repository.\n\
         \n\
         ## Project Overview\n\
         \n\
         {}\n\
         \n\
         {}\n",
        memory_lane_project_name(store),
        memory_lane_guidance_block(storage_label)
    )
}

// trace:STORY-1093 | ai:codex
fn memory_lane_agents_md(store: &RequirementsStore, storage_label: &str) -> String {
    format!(
        "# AGENTS.md\n\
         \n\
         Guidance for Codex and MCP-compatible coding agents working in this repository.\n\
         \n\
         ## Project Overview\n\
         \n\
         {}\n\
         \n\
         {}\n",
        memory_lane_project_name(store),
        memory_lane_guidance_block(storage_label)
    )
}

// trace:STORY-1093 | ai:codex
// The header-wrapped bytes the full scaffold writes for this pack, so doctor
// sees a fresh memory-lane skill as matching and refresh can update it.
// trace:BUG-1653 | ai:claude
fn memory_lane_skill_template(pack: &str, name: &str) -> String {
    aida_core::scaffolding::rendered_pack_skill(pack, name)
}

// trace:STORY-1093 | ai:codex
fn write_memory_lane_artifact(
    root: &std::path::Path,
    rel: &str,
    content: &str,
    force: bool,
) -> Result<bool> {
    let path = root.join(rel);
    if path.exists() && !force {
        return Ok(false);
    }
    // Never write through a symlinked file or skill directory, even under
    // --force. trace:BUG-1645 | ai:claude
    if let Some((link, target)) =
        aida_core::scaffolding::symlink_blocking_write(root, std::path::Path::new(rel), &path)
    {
        eprintln!(
            "{} {} is a symlink to {}; not writing {rel} through it ({})",
            crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
            link.strip_prefix(root).unwrap_or(&link).display(),
            target.display(),
            aida_core::scaffolding::SYMLINK_SKIP_REMEDY
        );
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)?;
    Ok(true)
}

/// The skill packs the memory-lane footprint writes its two skills into,
/// based on the project's selected agent profiles.
// trace:TASK-1528 | ai:codex
fn memory_lane_skill_packs(
    root: &std::path::Path,
    include_portable: bool,
    include_legacy_codex: bool,
) -> Vec<&'static str> {
    use aida_core::scaffolding::inventory::{LEGACY_CODEX_PACK, PORTABLE_PACK};
    let mut packs = vec![".claude/skills"];
    if include_portable {
        packs.push(PORTABLE_PACK);
    }
    let legacy_is_real_dir = include_legacy_codex
        && aida_core::scaffolding::symlink_target(&root.join(".codex")).is_none()
        && std::fs::symlink_metadata(root.join(LEGACY_CODEX_PACK))
            .is_ok_and(|m| m.file_type().is_dir());
    if legacy_is_real_dir {
        packs.push(LEGACY_CODEX_PACK);
    }
    packs
}

// trace:STORY-1093 | ai:codex
pub(crate) fn write_memory_lane_scaffolding(
    root: &std::path::Path,
    store: &RequirementsStore,
    storage_label: &str,
    no_skills: bool,
    force: bool,
) -> Result<(usize, usize)> {
    let mut written = 0usize;
    let mut skipped = 0usize;

    for (rel, content) in [("CLAUDE.md", memory_lane_claude_md(store, storage_label))] {
        if write_memory_lane_artifact(root, rel, &content, force)? {
            written += 1;
        } else {
            skipped += 1;
        }
    }

    // trace:STORY-1093 | ai:codex
    // trace:BUG-1135 | ai:claude — dir-form so Antigravity (which only
    // recognizes `.claude/skills/<name>/SKILL.md`) can see these too.
    if !no_skills {
        // The memory-lane footprint keeps the same per-pack delivered-skills
        // manifest as a full install, so a deleted aida-capture/aida-learn is
        // never resurrected and a later full `aida init` delivers the rest.
        // trace:TASK-1503 | ai:claude
        let names: std::collections::BTreeSet<String> =
            MEMORY_LANE_SKILLS.iter().map(|n| n.to_string()).collect();
        // `.agents/skills` is used only by Codex and Antigravity; legacy
        // `.codex/skills` is kept only for selected Codex projects.
        // trace:TASK-1528 | ai:codex
        let selection = read_enabled_agent_selection(root).unwrap_or_else(AgentSelection::all);
        let include_portable = selection.codex || selection.antigravity;
        for pack in memory_lane_skill_packs(root, include_portable, selection.codex) {
            let mut plan = aida_core::scaffolding::refresh::plan_skill_pack(
                root,
                std::path::Path::new(pack),
                names.clone(),
                aida_core::scaffolding::refresh::ManifestMode::Install,
            );
            // Two skills are not the full pack: never complete a manifest
            // from them, or refresh would treat every other skill as new.
            plan.partial = true;
            if let Some(warning) = &plan.warning {
                eprintln!(
                    "{} {}",
                    crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                    warning
                );
            }
            let mut result = Ok(());
            for name in &names {
                if plan.withheld.contains(name) {
                    skipped += 1;
                    continue;
                }
                let rel = format!("{pack}/{name}/SKILL.md");
                match write_memory_lane_artifact(
                    root,
                    &rel,
                    &memory_lane_skill_template(pack, name),
                    force,
                ) {
                    Ok(true) => written += 1,
                    Ok(false) => skipped += 1,
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            // Record whatever was written, even after a failed write.
            if root.join(pack).is_dir() {
                if let Err(e) = plan.record(root, &std::collections::BTreeSet::new()) {
                    eprintln!(
                        "{} could not record delivered skills in {pack} ({e})",
                        crate::glyph(crate::glyphs::Glyph::Warning).yellow()
                    );
                }
            }
            result?;
        }
    }

    let agents_path = root.join("AGENTS.md");
    let generated_agents = memory_lane_agents_md(store, storage_label);
    if agents_path.exists() && !force {
        let existing = std::fs::read_to_string(&agents_path)?;
        let (merged, _) = merge_agents_md_aida_block(&existing, &generated_agents);
        if aida_core::scaffolding::generated_text_matches(&merged, &existing) {
            skipped += 1;
        } else {
            std::fs::write(&agents_path, merged)?;
            written += 1;
        }
    } else {
        if let Some(parent) = agents_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&agents_path, generated_agents)?;
        written += 1;
    }

    Ok((written, skipped))
}

fn agent_selection_from_file(path: &std::path::Path) -> Option<AgentSelection> {
    let body = std::fs::read_to_string(path).ok()?;
    let cfg: toml::Value = toml::from_str(&body).ok()?;
    let enabled = config_lookup(Some(&cfg), "agents", "enabled")?.as_array()?;
    let mut selection = AgentSelection {
        claude: false,
        codex: false,
        antigravity: false,
    };
    for item in enabled {
        match item.as_str()?.trim().to_ascii_lowercase().as_str() {
            "claude" => selection.claude = true,
            "codex" => selection.codex = true,
            "antigravity" | "agy" => selection.antigravity = true,
            _ => {}
        }
    }
    Some(selection)
}

pub(crate) fn read_enabled_agent_selection_with_source(
    project_root: &std::path::Path,
) -> Option<AgentSelectionWithSource> {
    // trace:BUG-1020 | ai:codex
    for path in [
        Some(project_root.join(".aida/agents.toml")),
        Some(project_root.join(".aida/config.toml")),
        crate::aida_home_dir().map(|h| h.join(".aida/agents.toml")),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(selection) = agent_selection_from_file(&path) {
            return Some(AgentSelectionWithSource { selection, path });
        }
    }
    None
}

pub(crate) fn read_enabled_agent_selection(
    project_root: &std::path::Path,
) -> Option<AgentSelection> {
    read_enabled_agent_selection_with_source(project_root).map(|s| s.selection)
}

/// The scaffold config for commands that act on an existing project
/// (`scaffold apply|upgrade|status|diff|preview` and `aida doctor`): the
/// defaults, except that the Codex / Antigravity skill packs follow the saved
/// agent selection when one exists. Without this a Claude-only project would
/// get AIDA skills written into the shared `.agents/skills/` directory and
/// be told Codex skills are missing. Only these two switches follow the
/// selection here.
// trace:BUG-1639 | ai:claude
pub(crate) fn scaffold_config_for_project(project_root: &std::path::Path) -> ScaffoldConfig {
    let mut config = ScaffoldConfig::default();
    if let Some(selection) = read_enabled_agent_selection(project_root) {
        config.generate_codex_skills = selection.codex;
        config.generate_antigravity_skills = selection.antigravity;
    }
    config
}

pub(crate) fn write_enabled_agent_selection(
    project_root: &std::path::Path,
    selection: AgentSelection,
) -> Result<()> {
    let mut array = toml_edit::Array::new();
    for name in selection.names() {
        array.push(name);
    }
    crate::config_edit::set_kv(
        &config_path_for_project(project_root),
        "agents",
        "enabled",
        toml_edit::Value::Array(array),
    )
}

/// `.aida/config.toml` is untracked and not ignored (a failing git says no).
// trace:BUG-3042 | ai:codex
pub(crate) fn aida_files_never_committed(root: &std::path::Path) -> bool {
    let mut git = aida_core::git_ops::host_git_command(root);
    git.args("ls-files -o --exclude-standard -- .aida/config.toml".split(' '));
    matches!(git.output(), Ok(o) if o.status.success() && !o.stdout.is_empty())
}

fn commit_init_scaffolding(
    root: &std::path::Path,
    footprint: crate::cli::InitFootprint,
    commit_requested: bool,
    created_readme: bool,
    guides_replaced: bool,
) -> Result<bool> {
    use aida_core::git_ops;

    // trace:BUG-3124 | ai:codex
    let mut paths = init_scaffold_commit_paths(root, footprint, created_readme);
    if guides_replaced {
        paths.retain(|p| p != ".aida/discipline");
    }
    if paths.is_empty() {
        return Ok(false);
    }

    let env_override = std::env::var("AIDA_INIT_COMMIT_SCAFFOLD").ok();
    let decision =
        should_auto_commit_scaffold(commit_requested, init_can_ask(), env_override.as_deref());

    // Always say what init wrote before deciding on a commit, so a commit is
    // never a surprise and an uncommitted tree is never a mystery.
    // trace:TASK-3952 | ai:claude
    let branch = git_ops::current_branch(root).unwrap_or_else(|_| "your branch".to_string());
    println!();
    println!("  AIDA wrote these files to your project:");
    for row in scaffold_summary_rows(root, &paths) {
        println!("    {}", row.dimmed());
    }

    let proceed = match decision {
        Some(proceed) => proceed,
        None => prompt_yes_no(&format!("  Commit them to `{branch}` now? [y/N] "), false)
            .unwrap_or(false),
    };

    if !proceed {
        // Name only stageable paths: one gitignored path makes the whole
        // `git add` fail (BUG-565). trace:TASK-3952 | ai:claude
        let (stageable, _) = partition_scaffold_paths_by_gitignore(root, &paths);
        if stageable.is_empty() {
            println!("  They are not committed; your .gitignore covers all of them.");
        } else {
            // One commit instruction, not two: the end-of-init config
            // refresh stays quiet while this hint covers the config.
            // trace:TASK-3664 | ai:claude
            if stageable
                .iter()
                .any(|p| p == crate::config_commit::CONFIG_REL_PATH)
            {
                crate::config_commit::mark_init_scaffold_hint_covers_config();
            }
            println!(
                "  They are not committed. Review them with `git status`, then save them with:\n    git add {} && git commit -m 'chore: scaffold AIDA'\n  (Scripts and CI can run `aida init --commit` instead.)",
                git_add_hint_paths(&stageable),
            );
        }
        return Ok(false);
    }

    // BUG-565: staging used to be a single all-or-nothing `git add` over EVERY
    // scaffold path. Plain `git add` refuses the WHOLE batch (exit 1) the moment
    // one path is gitignored — and `.claude/` is a very common local-only
    // gitignore entry — so init aborted the commit entirely and stranded the
    // onboarding task, while emitting a dimmed "Note:" that read as informational.
    // Respect the user's ignore choice: filter OUT the paths their `.gitignore`
    // covers (rather than force-adding with `-f`), commit the remainder, and
    // surface each skipped path as a real WARNING so they can decide to un-ignore
    // and re-add. trace:BUG-565 | ai:claude
    let (to_stage, ignored) = partition_scaffold_paths_by_gitignore(root, &paths);

    if !ignored.is_empty() {
        eprintln!(
            "  {} skipped {} scaffolding path{} your .gitignore covers (not committed):",
            "Warning:".yellow().bold(),
            ignored.len(),
            if ignored.len() == 1 { "" } else { "s" },
        );
        for p in &ignored {
            eprintln!("    {}", p.yellow());
        }
        eprintln!(
            "  {} un-ignore a path and re-stage it manually with `{}` if you want it tracked.",
            "→".dimmed(),
            force_add_hint(&ignored),
        );
    }

    if to_stage.is_empty() {
        // Everything init created is gitignored — nothing to commit. Honest
        // warning above already told the user which paths and why.
        eprintln!(
            "  {} all AIDA scaffolding paths are gitignored — nothing committed.",
            "Warning:".yellow().bold(),
        );
        return Ok(false);
    }

    let staged_before = staged_backups(root);
    let pathspecs = [to_stage.clone(), backup_exclusions(&to_stage)].concat();
    let path_refs: Vec<&str> = pathspecs.iter().map(|s| s.as_str()).collect();
    if let Err(e) = git_ops::add(root, &path_refs) {
        eprintln!(
            "  {} could not stage scaffolding paths: {}",
            "Warning:".yellow().bold(),
            e
        );
        return Ok(false);
    }
    // A backup staged by this `git add` would put the user's earlier private
    // settings in the commit: refuse, whatever the exclusions did. trace:STORY-3315 | ai:claude
    if let Some(why) = backup_staged_since(root, staged_before.as_deref()) {
        eprintln!("  {} not committed: {why}.", "Warning:".yellow().bold());
        return Ok(false);
    }
    let message = "chore: scaffold AIDA";
    let committed = if guides_replaced {
        // Leave even previously staged guides in the index for review.
        git_ops::commit_paths(root, message, &path_refs).map(|()| true)
    } else {
        git_ops::commit(root, message)
    };
    match committed {
        Ok(true) => {
            // Lets the end-of-init config refresh follow with its own commit
            // instead of leaving the file dirty. trace:BUG-1938 | ai:claude
            crate::config_commit::mark_init_scaffold_committed();
            println!(
                "  {} committed them to `{branch}` as \"chore: scaffold AIDA\"",
                crate::glyph(crate::glyphs::Glyph::Check).green()
            );
            Ok(true)
        }
        // Nothing staged was new (already tracked + unchanged). Not an error.
        Ok(false) => Ok(false),
        Err(e) => {
            eprintln!(
                "  {} could not commit scaffolding: {}",
                "Warning:".yellow().bold(),
                e
            );
            Ok(false)
        }
    }
}

/// The ID `aida add` will issue for this project's first task, predicted
/// without writing anything, so the first-run loop names a real ID instead of
/// a hard-coded `TASK-1`. `None` when the store cannot be read yet, or when
/// `aida add` will dispense from an ID block (claimed at add time, so not
/// predictable here) — the caller then prints a placeholder, never a guess.
// trace:TASK-3956 | ai:claude
pub(crate) fn first_task_id_example(root: &std::path::Path) -> Option<String> {
    let store_path = crate::usage_mcp_helpers::detect_store_path(root)?;
    let policy = aida_core::allocation_authority::effective_policy_for(
        &store_path,
        crate::store_sync::read_id_format_policy(root),
        Some(aida_core::RequirementType::Task.default_prefix()),
    )
    .ok()?;
    if policy.uses_blocks() {
        return None;
    }
    let backend = aida_core::GitBackend::new(&store_path).ok()?;
    let mut template = aida_core::Requirement::new(String::new(), String::new());
    template.req_type = aida_core::RequirementType::Task;
    let id = backend
        .peek_spec_id(&template, 0, &std::collections::HashSet::new())
        .ok()?;
    (!id.is_empty()).then(|| id.to_ascii_uppercase())
}

/// Whether `id` carries a node-local machine part (`TASK-<32 hex>-001`).
// trace:TASK-3956 | ai:claude
fn is_long_local_id(id: &str) -> bool {
    aida_core::id_identity::IdKey::parse(id).is_some_and(|k| k.is_node_local())
}

// trace:TASK-3604 | ai:codex
fn register_codex_mcp(
    list_cmd: std::process::Command,
    add_cmd: std::process::Command,
    timeout: std::time::Duration,
) -> bool {
    use crate::bounded_process::{command_output_with_timeout_io, BoundedCommandOutput};

    let run = |mut cmd: std::process::Command, args: &[&str]| {
        cmd.args(args).stdin(std::process::Stdio::null());
        command_output_with_timeout_io(cmd, timeout)
    };
    let Ok(BoundedCommandOutput::Completed(list)) = run(list_cmd, &["mcp", "list"]) else {
        return false;
    };
    if !list.status.success() || String::from_utf8_lossy(&list.stdout).contains("aida") {
        return false;
    }
    matches!(
        run(add_cmd, &["mcp", "add", "aida", "--", "aida", "mcp-serve"]),
        Ok(BoundedCommandOutput::Completed(add)) if add.status.success()
    )
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod mcp_registration_tests {
    use super::register_codex_mcp;

    #[test]
    // trace:TASK-3604 | ai:codex
    fn sleeping_mcp_commands_are_bounded() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        for slow in ["list", "add"] {
            let program = dir.path().join(slow);
            let log = program.with_extension("log");
            std::fs::write(
                &program,
                format!(
                    r#"#!/bin/sh
[ "$(readlink /proc/self/fd/0)" = /dev/null ] || exit 2
echo "$*" >> "$0.log"
if [ "$2" = "{slow}" ]; then exec sleep 15; fi
"#
                ),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let start = Instant::now();
            assert!(!register_codex_mcp(
                std::process::Command::new(&program),
                std::process::Command::new(&program),
                Duration::from_secs(1)
            ));
            assert!(start.elapsed() < Duration::from_secs(10));
            let expected = if slow == "list" {
                "mcp list\n"
            } else {
                "mcp list\nmcp add aida -- aida mcp-serve\n"
            };
            assert_eq!(std::fs::read_to_string(log).unwrap(), expected);
        }
    }
}

/// Workflow scaffolding shared by all `aida init` modes — builds skills,
/// commands, hooks, MCP integration, etc. Called by both centralized and
/// distributed init paths after their respective storage setup is complete.
// trace:EPIC-1-001 | ai:claude
#[allow(clippy::too_many_arguments)]
fn complete_init_scaffolding(
    root: &std::path::Path,
    store: &RequirementsStore,
    agent: Option<&str>,
    with_mcp: bool,
    no_skills: bool,
    no_hooks: bool,
    force: bool,
    db_path: std::path::PathBuf,
    storage_label: &str,
    verbose: bool,
    footprint: crate::cli::InitFootprint,
    // BUG-570: when true, write the scaffold files but do NOT create a
    // code-branch commit. The bootstrap-clone path (existing AIDA store on
    // origin) passes this so `aida init` on a clone never auto-commits a
    // scaffold dump to the shared default branch — the operator commits
    // deliberately if they want. Genuinely-new first-init passes false and
    // commits its own scaffolding as before. trace:BUG-570 | ai:claude
    // TASK-3952: first-init now leaves its files uncommitted unless asked
    // (`Ask`), and commits only on `--commit` (`Commit`).
    scaffold_commit: ScaffoldCommit,
) -> Result<()> {
    let suppress_scaffold_commit = scaffold_commit == ScaffoldCommit::Suppress;
    let commit_requested = scaffold_commit == ScaffoldCommit::Commit;
    // Only a README absent before full scaffolding can enter its commit.
    // trace:BUG-2820 | ai:codex
    let readme_was_absent = footprint == crate::cli::InitFootprint::Full
        && matches!(
            std::fs::symlink_metadata(root.join("README.md")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        );
    write_init_footprint(root, footprint)?;
    if footprint == crate::cli::InitFootprint::MemoryLane {
        ensure_minimal_cache(root, &db_path);
        let plain_storage_label = if db_path.is_absolute() {
            db_path.display().to_string()
        } else {
            db_path.to_string_lossy().to_string()
        };
        let (written, skipped) =
            write_memory_lane_scaffolding(root, store, &plain_storage_label, no_skills, force)?;
        println!();
        println!(
            "{}",
            format!(
                "AIDA initialized {}",
                crate::glyph(crate::glyphs::Glyph::Check)
            )
            .green()
            .bold()
        );
        println!("  Storage: {}", storage_label.dimmed());
        println!("  Footprint: {}", "memory-lane".dimmed());
        println!(
            "  {} wrote {} memory-lane artifact(s), skipped {} existing artifact(s)",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            written,
            skipped
        );
        let scaffolding_committed = if suppress_scaffold_commit {
            let paths = init_scaffold_commit_paths(root, footprint, false);
            if !paths.is_empty() {
                println!(
                    "  {} wrote memory-lane AIDA setup and left it uncommitted — commit deliberately with `git add {} && git commit` if you want it on this clone's branch.",
                    "Note:".dimmed(),
                    git_add_hint_paths(&paths),
                );
            }
            false
        } else {
            commit_init_scaffolding(root, footprint, commit_requested, false, false)
                .unwrap_or(false)
        };
        if scaffolding_committed {
            use aida_core::git_ops;
            if let Ok(branch) = git_ops::current_branch(root) {
                let has_origin = git_ops::has_remote(root, "origin");
                let remote_ref = format!("origin/{branch}");
                let ab = git_ops::ahead_behind(root, &branch, &remote_ref);
                if let Some(note) = unpushed_scaffold_note(
                    &branch,
                    has_origin,
                    ab.is_some(),
                    ab.map(|(a, _)| a).unwrap_or(0),
                ) {
                    println!("  {} {}", "Note:".yellow().bold(), note);
                }
            }
        }
        first_run::after_init(root);
        return Ok(());
    }
    if footprint == crate::cli::InitFootprint::Minimal {
        ensure_minimal_cache(root, &db_path);
        println!();
        println!(
            "{}",
            format!(
                "AIDA initialized {}",
                crate::glyph(crate::glyphs::Glyph::Check)
            )
            .green()
            .bold()
        );
        println!("  Storage: {}", storage_label.dimmed());
        println!("  Footprint: {}", "minimal".dimmed());
        let scaffolding_committed = if suppress_scaffold_commit {
            let paths = init_scaffold_commit_paths(root, footprint, false);
            if !paths.is_empty() {
                println!(
                    "  {} wrote minimal AIDA setup and left it uncommitted — commit deliberately with `git add {} && git commit` if you want it on this clone's branch.",
                    "Note:".dimmed(),
                    git_add_hint_paths(&paths),
                );
            }
            false
        } else {
            commit_init_scaffolding(root, footprint, commit_requested, false, false)
                .unwrap_or(false)
        };
        if scaffolding_committed {
            use aida_core::git_ops;
            if let Ok(branch) = git_ops::current_branch(root) {
                let has_origin = git_ops::has_remote(root, "origin");
                let remote_ref = format!("origin/{branch}");
                let ab = git_ops::ahead_behind(root, &branch, &remote_ref);
                if let Some(note) = unpushed_scaffold_note(
                    &branch,
                    has_origin,
                    ab.is_some(),
                    ab.map(|(a, _)| a).unwrap_or(0),
                ) {
                    println!("  {} {}", "Note:".yellow().bold(), note);
                }
            }
        }
        first_run::after_init(root);
        return Ok(());
    }
    // BUG-794: `--agent` is a STRICT allow-list. The old subtractive arms
    // leaked: `--agent codex` disabled the Claude surfaces but forgot
    // Antigravity, so a compliance-driven "codex only" init still scaffolded
    // `.antigravity/` — exactly what a policy-restricted environment must not
    // get. Selection is now parsed to a profile set and every agent-facing
    // flag is DERIVED from membership, so an unselected agent cannot leak by
    // omission when the next surface is added.
    let selection = resolve_init_agent_selection_for_root(root, agent, VERSION_PROBE_TIMEOUT)?;
    write_enabled_agent_selection(root, selection)?;
    let mut config = ScaffoldConfig::default();
    selection.apply_to_scaffold_config(&mut config, with_mcp);
    // Captured before `config` moves into the Scaffolder; read at the codex
    // hook-scaffold gate below.
    let codex_profile_selected = selection.codex;
    let antigravity_profile_selected = selection.antigravity;

    if no_skills {
        config.generate_skills = false;
        config.generate_commands = false;
        config.generate_codex_skills = false;
        // --no-skills skips every agent-skill dir consistently, including
        // the portable .agents/skills/. trace:TASK-457 | ai:claude
        config.generate_antigravity_skills = false;
        config.include_aida_req_skill = false;
        config.include_aida_plan_skill = false;
        config.include_aida_implement_skill = false;
        config.include_aida_capture_skill = false;
        config.include_aida_learn_skill = false;
        config.include_aida_docs_skill = false;
        config.include_aida_release_skill = false;
        config.include_aida_evaluate_skill = false;
        config.include_aida_commit_skill = false;
        config.include_aida_sync_skill = false;
        config.include_aida_test_skill = false;
        config.include_aida_review_skill = false;
        config.include_aida_onboard_skill = false;
        config.include_aida_sprint_skill = false;
        config.include_aida_search_skill = false;
        config.include_aida_standup_skill = false;
        config.include_aida_import_plan_skill = false;
    }
    if no_hooks {
        config.generate_git_hooks = false;
        config.generate_claude_code_hooks = false;
        config.include_commit_msg_hook = false;
        config.include_pre_commit_hook = false;
        config.include_validate_commit_hook = false;
        config.include_track_commits_hook = false;
    }

    // Run scaffold
    let config_for_output = config.clone();
    let mut scaffolder = Scaffolder::with_database(root.to_path_buf(), config, db_path.clone());
    let preview = scaffolder.preview(store);
    // Records on every exit, including an early IO error. trace:TASK-1503 | ai:claude
    let skill_recorder = aida_core::scaffolding::SkillDeliveryRecorder::new(root, &preview, true);

    let mut _created_count = 0;
    let mut updated_count = 0;
    let mut skipped_count = 0;

    let mut created_readme = false;
    let mut warned_links = std::collections::BTreeSet::new();
    for artifact in &preview.artifacts {
        let full_path = root.join(&artifact.path);
        let exists = full_path.exists();
        // Never write through a symlink: the file itself (BUG-718) or a
        // user-owned symlinked skill (or skill pack) directory. Stay silent
        // when nothing would have been written anyway (an existing file
        // without --force), so a re-run in a symlinked checkout, or an
        // AGENTS.md -> CLAUDE.md link, prints nothing.
        // trace:BUG-1645 | ai:claude
        // Exception: an AGENTS.md link to a regular file inside the project
        // (e.g. AGENTS.md -> CLAUDE.md) still gets the AIDA block merged into
        // its target, as before.
        let is_agents_md = artifact.path == std::path::Path::new("AGENTS.md");
        let agents_link_merge = is_agents_md && agents_md_link_merge_allowed(root, &full_path);
        if let Some((link, target)) =
            aida_core::scaffolding::symlink_blocking_write(root, &artifact.path, &full_path)
                .filter(|_| !agents_link_merge)
        {
            // AGENTS.md is merged even when it exists, so skipping it is
            // always a lost write worth a warning.
            if (!exists || force || is_agents_md) && warned_links.insert(link.clone()) {
                eprintln!(
                    "{} {} is a symlink to {}; not writing AIDA files through it ({})",
                    crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                    link.strip_prefix(root).unwrap_or(&link).display(),
                    target.display(),
                    aida_core::scaffolding::SYMLINK_SKIP_REMEDY
                );
            }
            skipped_count += 1;
            continue;
        }

        // An in-project AGENTS.md link is always merged, never overwritten
        // (even under --force), so its target keeps its own content.
        if exists && (!force || agents_link_merge) {
            if artifact.path == std::path::Path::new(".git/hooks/pre-commit") {
                let is_managed = if let Ok(content) = std::fs::read_to_string(&full_path) {
                    content.contains("AIDA Generated") || content.contains("Generated by AIDA")
                } else {
                    false
                };
                if is_managed {
                    // It is AIDA-managed, so do NOT skip. We want to update it!
                } else {
                    eprintln!(
                        "{} Warning: .git/hooks/pre-commit exists and contains custom user edits. Skipping. Use --force to overwrite.",
                        crate::glyph(crate::glyphs::Glyph::Warning).yellow()
                    );
                    skipped_count += 1;
                    continue;
                }
            } else if artifact.path == std::path::Path::new("AGENTS.md") {
                if !crate::scaffold_refresh::agents_md_block_enabled(root) {
                    println!(
                        "{} AGENTS.md exists — AIDA block injection disabled by [scaffold] agents_md_block; left untouched",
                        crate::glyph(crate::glyphs::Glyph::Info).cyan()
                    );
                    skipped_count += 1;
                    continue;
                }
                let existing = std::fs::read_to_string(&full_path)?;
                let (merged, action) = merge_agents_md_aida_block(&existing, &artifact.content);
                if aida_core::scaffolding::generated_text_matches(&merged, &existing) {
                    skipped_count += 1;
                    continue;
                }
                std::fs::write(&full_path, merged)?;
                match action {
                    AgentsMdBlockMerge::Added => println!(
                        "{} Added AIDA-AUTOGEN block to existing AGENTS.md",
                        crate::glyph(crate::glyphs::Glyph::Check).green()
                    ),
                    AgentsMdBlockMerge::Refreshed => println!(
                        "{} Refreshed AIDA-AUTOGEN block in existing AGENTS.md",
                        crate::glyph(crate::glyphs::Glyph::Check).green()
                    ),
                }
                updated_count += 1;
                continue;
            } else {
                skipped_count += 1;
                continue;
            }
        }

        // Create parent directories if needed
        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Hooks (and any executable shell-style scripts) need the exec
        // bit; without it git silently ignores commit-msg hooks and the
        // user gets a confusing "hook was ignored" warning on every
        // commit. trace:BUG-21 | ai:claude
        // trace:BUG-2009 | ai:claude
        // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
        if !exists && artifact.path == std::path::Path::new("README.md") {
            use std::io::Write;

            // Create exclusively so a file that arrived during init stays user-owned.
            let mut file = match std::fs::File::create_new(&full_path) {
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    skipped_count += 1;
                    continue;
                }
                result => result.with_context(|| format!("creating {}", full_path.display()))?,
            };
            file.write_all(artifact.content.as_bytes())
                .with_context(|| format!("writing {}", full_path.display()))?;
            created_readme = readme_was_absent;
        } else {
            write_scaffold_artifact(&artifact.path, &full_path, &artifact.content)
                .with_context(|| format!("writing {}", full_path.display()))?;
        }

        if exists {
            updated_count += 1;
        } else {
            _created_count += 1;
        }
    }

    // Record each skill pack's delivered skills so a later init, upgrade or
    // refresh never resurrects one the user deletes. trace:TASK-1503 | ai:claude
    drop(skill_recorder);

    // Scaffold the discipline pack (.aida/discipline/) — generic
    // AIDA-using guidance, written for every init mode. trace:STORY-255 | STORY-443
    // trace:STORY-829 | ai:codex
    let discipline_report = ensure_discipline_pack_scaffold(root, force).unwrap_or_default();

    // AIDA's release process owns its ledger, so init skips scaffolding it.
    // The ecosystem-scan skill and command direct agents to append dated entries
    // to docs/competitive-analysis/ecosystem-watch.md.
    // trace:TASK-3669 | ai:claude
    // trace:TASK-3704 | ai:codex

    // Scaffold the project manifest — the checked-in statement of what this
    // project IS, pre-filled from the directory name, the README lead and
    // `origin`. Left alone if it already exists, so a human's edits survive
    // every re-init and `--refresh`. Failing to write it must never fail an
    // init: a project without a manifest is entirely normal.
    // trace:STORY-781 | ai:claude
    // trace:STORY-2539 | ai:codex — selection and no-hooks semantics remain
    // surface-specific; layout and installation dispatch come from the registry.
    for profile in &aida_core::vendors::PROFILES {
        use aida_core::vendors::HookBackend;
        let selected = match profile.hooks.backend {
            HookBackend::Settings => false, // full scaffolder owns shared settings
            HookBackend::Standalone => codex_profile_selected,
            HookBackend::NamedEntries => antigravity_profile_selected && !no_hooks,
        };
        if selected {
            maybe_scaffold_profile_hooks_on_init(root, force, profile);
        }
    }

    let manifest_written = ensure_project_manifest_scaffold(root, force).unwrap_or(false);
    if manifest_written {
        println!(
            "  {} wrote {} — say what this project is (description, why it exists, liveness)",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            aida_core::project_manifest::MANIFEST_REL_PATH
        );
        // trace:STORY-789 | ai:codex — init offers project identity on a TTY,
        // but non-interactive runs stay completely silent and unblocked.
        if init_can_ask() {
            let storage_path = if db_path.is_absolute() {
                db_path.clone()
            } else {
                root.join(&db_path)
            };
            if let Err(e) = offer_project_identity_checklist(root, &storage_path) {
                eprintln!(
                    "  {} project-identity checklist skipped: {}",
                    "Note:".dimmed(),
                    e
                );
            }
        }
    }

    // Auto-configure Codex MCP if codex is installed and the Codex profile was
    // selected for this project. trace:STORY-807 | ai:codex
    // Global MCP registration requires the same explicit opt-in as project MCP files.
    // trace:BUG-2611 | ai:codex
    if with_mcp && codex_profile_selected {
        let available = agent_cli_detected("codex", VERSION_PROBE_TIMEOUT);
        if available.is_none() {
            eprintln!("Note: Codex did not answer --version twice within 5s. The Codex MCP server was not registered.");
        }
        if available == Some(true)
            && register_codex_mcp(
                std::process::Command::new("codex"),
                std::process::Command::new("codex"),
                crate::bounded_process::VERSION_PROBE_TIMEOUT,
            )
        {
            println!(
                "{} Codex CLI MCP server configured",
                crate::glyph(crate::glyphs::Glyph::Check).green()
            );
        }
    }

    // trace:BUG-2611 | ai:codex
    if with_mcp && antigravity_profile_selected {
        if let Err(e) = maybe_offer_antigravity_mcp_registration() {
            eprintln!(
                "  {} Antigravity MCP setup skipped: {}",
                "Note:".dimmed(),
                e
            );
        }
    }

    // Print post-init message. Brief by default; --verbose for the full
    // file inventory + per-agent hint blocks. trace:BUG-19 | ai:claude
    println!();
    println!(
        "{}",
        format!(
            "AIDA initialized {}",
            crate::glyph(crate::glyphs::Glyph::Check)
        )
        .green()
        .bold()
    );

    if verbose {
        println!();
        println!("  {}:", "Created".bold());
        println!("    {}", storage_label);
        if config_for_output.generate_claude_md {
            println!(
                "    {}{}Claude Code MCP integration",
                ".mcp.json".white().bold(),
                " ".repeat(29)
            );
            println!(
                "    {}{}Project context for AI sessions",
                "CLAUDE.md".white().bold(),
                " ".repeat(29)
            );
        }
        if config_for_output.generate_agents_md {
            println!(
                "    {}{}Project context for Codex-compatible agents",
                "AGENTS.md".white().bold(),
                " ".repeat(29)
            );
        }
        if config_for_output.generate_skills {
            println!(
                "    {}{}Workflow skills",
                ".claude/skills/".white().bold(),
                " ".repeat(23)
            );
        }
        if config_for_output.generate_commands {
            println!(
                "    {}{}Slash commands",
                ".claude/commands/".white().bold(),
                " ".repeat(21)
            );
        }
        // trace:TASK-457 | ai:claude
        // One portable pack serves both vendors. trace:BUG-1639 | ai:claude
        if config_for_output.generate_codex_skills || config_for_output.generate_antigravity_skills
        {
            println!(
                "    {}{}Workflow skills (Codex and Antigravity)",
                ".agents/skills/".white().bold(),
                " ".repeat(23)
            );
        }
        if !no_hooks && config_for_output.generate_claude_code_hooks {
            println!(
                "    {}{}Commit validation hooks",
                ".claude/hooks/".white().bold(),
                " ".repeat(24)
            );
        }
        if !no_hooks && config_for_output.generate_git_hooks {
            println!(
                "    {}{}Git commit-msg hook",
                ".git/hooks/commit-msg".white().bold(),
                " ".repeat(18)
            );
        }
        println!(
            "    {}{}AIDA-using discipline guides",
            ".aida/discipline/".white().bold(),
            " ".repeat(17)
        );
    } else {
        // Brief: one line of storage location + counts.
        println!("  Storage: {}", storage_label.dimmed());
    }

    // The discipline pack is real, but announcing it at minute one is noise
    // for a newcomer — they didn't ask for 21 guides and don't yet know what
    // they're for. Surface the count only under --verbose; the files are
    // on disk either way.
    // trace:BUG-19 | ai:claude
    if verbose {
        // Replaced guides were named one by one. trace:BUG-3124 | ai:claude
        let installed = discipline_report.written - discipline_report.replaced;
        if installed > 0 {
            println!(
                "  {} discipline guide{} scaffolded to {}",
                installed.to_string().green(),
                if installed == 1 { "" } else { "s" },
                ".aida/discipline/".dimmed(),
            );
        }
    }
    if discipline_report.relocated > 0 {
        println!(
            "  {} relocated discipline pack from {} to {}",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            "docs/aida/discipline/".dimmed(),
            ".aida/discipline/".dimmed(),
        );
    }

    if skipped_count > 0 {
        println!(
            "  {} files skipped (already exist, use --force to overwrite)",
            skipped_count.to_string().yellow(),
        );
    }
    if updated_count > 0 {
        println!("  {} files updated", updated_count.to_string().blue(),);
    }

    println!();
    // TASK-732: teach the link bridge, not just the four verbs. The novice's
    // confusion sits between `aida list` and `aida done` — AIDA doesn't build
    // for them; the value is that referencing the id in a commit (or a
    // // trace: comment) makes `aida show` reveal the code wired to the spec.
    // The dim signpost line names that bridge; `aida show` is reframed from
    // "recall why" to the payoff. trace:TASK-732 | ai:claude
    println!(
        "  {} The loop: {} → build → {} → done.",
        crate::glyph(crate::glyphs::Glyph::FlowActive)
            .green()
            .bold(),
        "capture".bold(),
        "link".bold()
    );
    // TASK-3956: show the ID `aida add` will really issue here, not a
    // hard-coded `TASK-1` that a local-only clone never mints.
    // trace:TASK-3956 | ai:claude
    let first_id = first_task_id_example(root);
    let shown_id = first_id.as_deref().unwrap_or("<ID>");
    // Each command stands alone on its line, so the whole line can be pasted;
    // zsh would pass a trailing `# note` on. trace:BUG-3023 | ai:claude
    println!("    {}", "Capture a task:".dimmed());
    println!("    {}", "aida add \"Build login page\"".cyan());
    match &first_id {
        Some(id) => println!(
            "      {} AIDA will give it the ID {}",
            "→".dimmed(),
            id.bold()
        ),
        None => println!(
            "      {} {}",
            "→".dimmed(),
            "aida add prints the new task's ID; use it below".dimmed()
        ),
    }
    if first_id.as_deref().is_some_and(is_long_local_id) {
        println!(
            "        {}",
            "(the long middle part names this copy of the project, so IDs made in different copies never clash)"
                .dimmed()
        );
    }
    println!("    {}", "See what's on your plate:".dimmed());
    println!("    {}", "aida list".cyan());
    println!(
        "    {}",
        format!("… now build it in your editor, and put ({shown_id}) in your commit message …")
            .dimmed()
    );
    // `aida done` asks for the advisor role at a terminal too, so the step is
    // part of the loop. trace:BUG-3023 | ai:claude
    println!(
        "    {}",
        "Finishing a task is the owner's decision. Enter the owner's role for it:".dimmed()
    );
    println!("    {}", crate::role::enter_command("advisor").cyan());
    println!("    {}", "Mark it finished:".dimmed());
    println!("    {}", format!("aida done {shown_id}").cyan());
    // A commit with code is refused in the advisor seat. trace:BUG-3024 | ai:claude
    println!(
        "    {}",
        "Back to building, leave the owner's role:".dimmed()
    );
    println!("    {}", "eval \"$(command aida role end)\"".cyan());
    println!(
        "    {} {}",
        "See your commit linked to the task —".dimmed(),
        "that's the point:".bold()
    );
    println!("    {}", format!("aida show {shown_id}").cyan());

    // TASK-645: surface the role model at the onboarding moment so there is
    // no undefined-role window. The default is read-side (`AIDA_SESSION_ROLE`
    // unset → implementer); init can't set the env var from a subprocess, so
    // it names the default and the switch command rather than entering one.
    // TASK-645 / ADR-2: name the default seat so there's no undefined-role
    // window — but for a newcomer that's one gentle line, not a lecture on the
    // role model. The switch command + the advisor/reviewer seats surface later
    // (`aida role --help`, the discipline pack) once the project grows into them.
    // TASK-3961: the default role needs no action, so a first run does not
    // mention it; `--verbose` keeps the line. trace:TASK-645 trace:TASK-3961 | ai:claude
    if verbose {
        println!();
        println!(
            "  You're set up as the {} (the default) — you can ignore roles until your project grows.",
            "implementer".green().bold()
        );
    }

    if !verbose {
        println!();
        // BUG-38: the prior hint pointed at re-running `aida init
        // --verbose`, but that fails post-init with "already initialized".
        // Steer the user to `aida scaffold status --verbose` instead — it
        // works any time and reports what's actually on disk.
        // trace:BUG-38 | ai:claude
        println!(
            "  {}",
            "(later: `aida scaffold status --verbose` to see every scaffolded file)".dimmed()
        );
    } else if config_for_output.generate_claude_md {
        println!();
        println!("  {}:", "In Claude Code".bold());
        println!(
            "    {}{}Interactive project walkthrough",
            "/aida-onboard".cyan(),
            " ".repeat(15)
        );
        println!(
            "    {}{}Add a requirement",
            "/aida-req".cyan(),
            " ".repeat(19)
        );
        println!(
            "    {}{}See all available skills",
            "/aida-".cyan(),
            " ".repeat(22)
        );
    }
    println!();

    // TASK-865 / STORY-2642: host sandbox and lane readiness are optional on
    // a first run, so init prints one summary line and leaves the per-check
    // list to `aida doctor --lane-host` (bwrap is one of its checks).
    // Informational only — never a prompt, never blocks init.
    // trace:TASK-865 trace:STORY-2642 trace:TASK-3961 | ai:claude
    crate::lane_host::report_summary(root);

    // TASK-860: report the forge CLI (`gh`/`glab`) availability so a new user
    // learns up front whether PR/review automation will work — instead of the
    // "silent until you hit a `pr` command" failure (`aida pr auto-queue-review`
    // fails hard when `gh` is absent). The forge kind is the one already written
    // to `.aida/config.toml` (origin-host auto-detect / explicit override), so we
    // only ever name `glab` to a GitLab project, never nag a GitHub user about
    // it. Informational only — never a prompt, never blocks init.
    // trace:TASK-860 | ai:claude
    {
        let (kind, msg) = crate::forge::forge_cli_status(root);
        let glyph = if kind == crate::forge::ForgeKind::None {
            crate::glyph(crate::glyphs::Glyph::Bullet).dimmed()
        } else if kind.cli_on_path() {
            crate::glyph(crate::glyphs::Glyph::Check).green()
        } else {
            crate::glyph(crate::glyphs::Glyph::Warning).yellow()
        };
        println!("  {} {}", glyph, msg);
        println!();
    }

    // TASK-631: commit init's OWN scaffolding now that every scaffolded path
    // is on disk — auto when non-interactive, prompt default-Y on a TTY,
    // scoped to init-created paths (never `git add .`). This dissolves the
    // onboarding "remember to commit the scaffolding" footgun (BUG-445) and
    // the downstream "fresh clone / session worktree lacks the scaffolding"
    // failure (BUG-433, BUG-73 family). trace:TASK-631 | ai:claude
    //
    // BUG-570: on a bootstrap-clone (existing AIDA store on origin) we suppress
    // this entirely. A clone re-scaffolds regenerable files the upstream tree
    // already carries (and dirs the upstream deliberately tracks as symlinks /
    // doesn't track at all); auto-committing them — silently, when init runs
    // headless with no TTY — produced a divergent "chore: scaffold AIDA" dump
    // that polluted the shared default branch on the next push. Write the files,
    // leave the working tree uncommitted, and tell the operator. The commit is
    // theirs to make deliberately (or opt in with `aida init --commit-scaffold`).
    // trace:BUG-570 | ai:claude
    let scaffolding_committed = if suppress_scaffold_commit {
        let paths = init_scaffold_commit_paths(root, footprint, created_readme);
        if !paths.is_empty() {
            println!(
                "  {} wrote AIDA scaffold files and left them uncommitted — commit deliberately with `git add {} && git commit` if you want them on this clone's branch.",
                "Note:".dimmed(),
                git_add_hint_paths(&paths),
            );
        }
        false
    } else {
        commit_init_scaffolding(
            root,
            footprint,
            commit_requested,
            created_readme,
            discipline_report.replaced > 0,
        )
        .unwrap_or(false)
    };

    // BUG-789: having just made a commit on the code branch, say plainly
    // whether it is pushed. Local refs only — no network on the init path.
    if scaffolding_committed {
        use aida_core::git_ops;
        if let Ok(branch) = git_ops::current_branch(root) {
            let has_origin = git_ops::has_remote(root, "origin");
            let remote_ref = format!("origin/{branch}");
            let ab = git_ops::ahead_behind(root, &branch, &remote_ref);
            if let Some(note) = unpushed_scaffold_note(
                &branch,
                has_origin,
                ab.is_some(),
                ab.map(|(a, _)| a).unwrap_or(0),
            ) {
                println!("  {} {}", "Note:".yellow().bold(), note);
            }
        }
    }

    // trace:TASK-510 | ai:antigravity
    // DEDUP (TASK-631): when init committed the scaffolding itself, skip
    // enqueuing the "Commit AIDA scaffolding" onboarding task — the first
    // user shouldn't be told to do an already-done step.
    //
    // BUG-570: when we deliberately suppressed the commit (bootstrap-clone),
    // also skip the onboarding task — a clone of an already-set-up project
    // shouldn't be nudged to commit a scaffold dump to the shared branch; the
    // uncommitted-files note above already covers the deliberate-commit option.
    //
    // TASK-3952: the same holds when the user chose not to commit (the
    // default): the note already names the git command, and a seeded task
    // would take the user's first ID. Only a requested commit that failed
    // leaves the onboarding task behind. trace:TASK-3952 | ai:claude
    if !scaffolding_committed && commit_requested {
        if let Err(e) = enqueue_initial_scaffold_task(root, &db_path) {
            eprintln!(
                "  {} could not enqueue initial scaffolding task: {}",
                "Note:".dimmed(),
                e
            );
        }
    }

    // STORY-700: kick off the passive first-run hint chain — this prints the
    // "file your first spec" nudge and records that the arc has started, so the
    // subsequent add / queue-done / pull anchors carry it forward. Idempotent:
    // a re-run of init over a started-or-finished arc is a silent no-op.
    // trace:STORY-700 | ai:claude
    first_run::after_init(root);

    Ok(())
}

/// Build the seeded onboarding "Commit AIDA scaffolding" requirement (sans the
/// spec-id-dependent description, which the caller fills once an id is assigned).
///
/// BUG-445: the durable guardrail lives here. A scaffolding-commit task acts on
/// the PRIMARY worktree's uncommitted state (the freshly-scaffolded `.gitignore`,
/// `.aida/config.toml`, `.claude/*`). It must NEVER route through `aida queue
/// work` worktree isolation: a worktree branched off the initial commit lacks
/// the scaffolding entirely, and a bare `git add .` there (no `.gitignore`
/// present) would embed the `.aida-store` gitlink + machine-specific
/// cache/session symlinks into history. Flagging it `human_only` makes the
/// pickability gate (`aida_core::pickability`) refuse it at every queue-work
/// pickup site — head pickup, batch drain, and cluster drain — so it stays
/// primary-worktree-only. The human (or any non-isolated session) marks it done
/// with `aida queue done` after committing in the canonical repo.
// trace:BUG-445 | ai:claude
fn build_initial_scaffold_requirement() -> aida_core::Requirement {
    use aida_core::{Requirement, RequirementPriority, RequirementStatus, RequirementType};

    let mut req = Requirement::new(
        "Commit AIDA scaffolding (initial setup)".to_string(),
        "".to_string(),
    );
    req.req_type = RequirementType::Task;
    req.status = RequirementStatus::Approved;
    req.priority = RequirementPriority::High;
    req.tags.insert("from-aida-init".to_string());
    req.tags.insert("first-task".to_string());
    req.tags.insert("scaffolding".to_string());
    // trace:BUG-445 | ai:claude — primary-worktree-only guardrail (see fn doc).
    req.human_only = true;
    req
}

/// Whether init may ask a question: the answer can be typed and the question
/// can be seen. With output in a file or a pipe a question looks like a hang.
// trace:BUG-3029 | ai:claude
pub(crate) fn init_can_ask() -> bool {
    init_identity_checklist_is_interactive(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    )
}

fn init_identity_checklist_is_interactive(stdin_is_tty: bool, stdout_is_tty: bool) -> bool {
    stdin_is_tty && stdout_is_tty
}

fn offer_project_identity_checklist(
    root: &std::path::Path,
    storage_path: &std::path::Path,
) -> Result<()> {
    println!();
    println!("  {}", "Project identity".bold());
    println!(
        "    {}",
        "Every item is optional; skipped answers stay recorded as NOT RECORDED.".dimmed()
    );

    if prompt_yes_no(
        "  Record the project itch in .aida/project.toml now? [y/N] ",
        false,
    )? {
        let why = prompt_optional_line("  What itch started it? ")?;
        if let Some(why) = why {
            record_manifest_why(root, &why)?;
            println!(
                "  {} recorded `why` in {}",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                aida_core::project_manifest::MANIFEST_REL_PATH
            );
        }
    }

    if prompt_yes_no(
        "  Create a VISION spec for the bet this project is making? [y/N] ",
        false,
    )? {
        let thesis = prompt_optional_line("  What bet is this project making? ")?;
        if let Some(thesis) = thesis {
            let spec_id = create_project_thesis_vision(storage_path, &thesis)?;
            println!(
                "  {} created {} for the project thesis",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                spec_id.cyan()
            );
        }
    }
    Ok(())
}

fn prompt_optional_line(prompt: &str) -> Result<Option<String>> {
    use std::io::Write;
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let answer = input.trim().to_string();
    Ok((!answer.is_empty()).then_some(answer))
}

fn record_manifest_why(root: &std::path::Path, why: &str) -> Result<()> {
    use aida_core::project_manifest as pm;
    let path = root.join(pm::MANIFEST_REL_PATH);
    let mut manifest = match pm::load(root) {
        pm::ManifestState::Present(m) => *m,
        pm::ManifestState::Absent => pm::ProjectManifest::default(),
        pm::ManifestState::Malformed(msg) => anyhow::bail!(msg),
    };
    manifest.project.why = Some(why.trim().to_string());
    let mut text = toml::to_string_pretty(&manifest)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    std::fs::write(path, text)?;
    Ok(())
}

fn create_project_thesis_vision(storage_path: &std::path::Path, thesis: &str) -> Result<String> {
    use aida_core::{
        Requirement, RequirementPriority, RequirementStatus, RequirementType, Storage,
    };

    let storage = Storage::new(storage_path);
    let mut store = storage.load()?;
    let description = format!("What bet is this project making?\n\n{}", thesis.trim());
    let mut req = Requirement::new("Project thesis".to_string(), description);
    req.req_type = RequirementType::Vision;
    req.status = RequirementStatus::Draft;
    req.priority = RequirementPriority::Medium;
    req.tags.insert("project-thesis".to_string());
    req.tags.insert("from-aida-init".to_string());
    store.add_requirement_with_id(req, None, Some("vision"));
    let spec_id = store
        .requirements
        .last()
        .and_then(|r| r.spec_id.clone())
        .unwrap_or_else(|| "VIS-?".to_string());
    storage.save(&store)?;
    Ok(spec_id)
}

// trace:TASK-510 | ai:antigravity
fn enqueue_initial_scaffold_task(root: &std::path::Path, db_path: &std::path::Path) -> Result<()> {
    use aida_core::Storage;

    let resolved_db_path = root.join(db_path);
    let storage = Storage::new(&resolved_db_path);
    let mut store = storage.load()?;

    let already_exists = store
        .requirements
        .iter()
        .any(|r| r.tags.contains("from-aida-init"));

    if already_exists {
        return Ok(());
    }

    let req = build_initial_scaffold_requirement();

    store.add_requirement_with_id(req, None, Some("task"));

    let (requirement_uuid, spec_id_display) = if let Some(last) = store.requirements.last_mut() {
        let spec_id = last.spec_id.as_deref().unwrap_or("TASK-1").to_string();
        last.description = format!(
            "After aida init, the scaffolded files are untracked. Stage only AIDA's own paths (never `git add .` in a repo with unrelated work): git add .gitignore .aida/config.toml .aida/discipline .mcp.json CLAUDE.md AGENTS.md .claude && git commit -m 'chore: scaffold AIDA'. The .gitignore deny-by-default rules (.aida/* + allow-listed project files) keep runtime state out. Run 'aida queue done {}' after the commit lands.",
            spec_id
        );

        println!(
            "  {} onboarding task enqueued: {}",
            "Enqueued".green(),
            spec_id.cyan()
        );
        (last.id, spec_id)
    } else {
        return storage.save(&store);
    };

    storage.save(&store)?;

    // TASK-1-097 (BUG-386 sibling): also push the onboarding task onto the
    // user's implementer queue so 'aida queue work' picks it up + 'aida
    // status' shows it as queue head. Before this, the spec was Approved
    // but invisible to queue surfaces — operator saw "Queue: (empty)" with
    // the onboarding task only in "Recent activity," which is misleading
    // first-impression UX. trace:TASK-1-097 | ai:claude
    let user_id = current_user_id(None);
    let queue_entry = aida_core::QueueEntry {
        user_id: user_id.clone(),
        requirement_id: requirement_uuid,
        // i64::MAX = "append to bottom" sentinel; the git backend resolves
        // to max_position + 1000 (STORY-72). New project, no other queue
        // items, so this lands at the head naturally.
        position: i64::MAX,
        added_by: user_id,
        note: Some(format!(
            "Auto-queued by 'aida init' onboarding task ({})",
            spec_id_display
        )),
        added_at: chrono::Utc::now(),
        for_role: Some("implementer".to_string()),
        for_scope: None,
        for_session: None,
        added_by_machine: None,
        advisor_scope_stamp: None,
    };
    // Best-effort queue_add — the spec exists either way; queue-add failure
    // is a softer error than the substrate write being unrecoverable.
    if let Err(e) = storage.queue_add(queue_entry) {
        eprintln!(
            "  {} could not push onboarding task onto implementer queue: {}",
            "Warning:".yellow(),
            e
        );
    }
    Ok(())
}

// trace:TASK-4422 | ai:codex
pub(crate) const PRODUCT_WAVE_CONDITION: &str =
    "drain.lock_free == true && queue.drain_mode_ready > 0";

pub(crate) fn init_schedule_config_section() -> &'static str {
    static SECTION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let condition = aida_core::toml_quote::toml_string(PRODUCT_WAVE_CONDITION);
        format!(
            r#"
# Per-seat job registry (`aida schedule`, alias `aida cron`). Two job kinds:
#   substrate — `command = "<allow-listed aida subcommand>"`; no LLM; run by
#               `aida schedule tick` (the per-turn hook) or real cron
#               (`aida schedule emit-cron`). Idempotent, quiet when idle.
#   seat      — `prompt = "..."`, `seats = ["advisor"]`; needs the seat's
#               judgment; NEVER executed by the scheduler. It becomes due and
#               is delivered to whoever holds the seat (`aida awaiting
#               --notice`, the pickup prompt, `aida agent new`); the seat
#               reports back with `aida schedule done <job>`.
# Schedules (combine `every` + `on` for event fast path + interval fallback):
#   every = "30m"                       interval heartbeat
#   on    = ["PrMerged", "MailReceived"] events from .aida/events.jsonl
#   when  = "mail.oldest_unread_age > 15m"   predicate; fires once per episode
# Machine-wide jobs go in ~/.aida/schedule.toml (same shape); a project entry
# with the same name wins. Every run is ledgered on the aida-store branch
# (schedule/<job>.yaml). The product/advisor handoff duties are enabled
# defaults; infrastructure examples remain commented. Seat jobs only mark work
# due — they never execute an LLM or mutate product state without the seat.
# trace:STORY-1047 trace:STORY-1226 trace:STORY-1351

[schedule]
min_gap = "60s"

[[schedule.jobs]]
name = "mailbox-triage"
seats = ["advisor"]
every = "30m"
on = ["MailReceived"]
prompt = "Triage the mailbox: read each item, answer bounded requests, and route or escalate the rest."
enabled = true

# trace:BUG-3081 | ai:codex
[[schedule.jobs]]
name = "product-wave-relaunch"
seats = ["product"]
every = "5m"
while = {condition}
prompt = "The drain lock is free and eligible work is queued. Verify the queue head and launch the next product wave."
enabled = true

[[schedule.jobs]]
name = "shelf-triage"
seats = ["advisor"]
on = ["QueueDrained"]
prompt = "Triage newly shelved work from the completed queue run: classify the failure, write a concrete rework brief, and requeue or escalate it."
enabled = true

# STORY-1484 slice C: pick up an orphaned cache refresh request (its worker
# was killed, or its requester exited before spawning one). A silent no-op
# when no request is pending, so an enabled-by-default entry trains nobody to
# ignore it; when the request's worker has crash-looped, the tick reports the
# stand-down instead of spawning a fourth worker.
# trace:TASK-1527 | ai:claude
[[schedule.jobs]]
name = "cache-refresh-tick"
command = "cache refresh --if-requested"
every = "15m"
enabled = true

# Catch up an existing enabled history index; disabled/missing/busy is a no-op.
# trace:STORY-1661 | ai:codex
[[schedule.jobs]]
name = "history-index-tick"
command = "cache refresh --history --if-behind"
every = "15m"
enabled = true

# STORY-1917: execute pending `take` and `impl` dispatch requests outside any
# agent sandbox. `while` gates the 2-minute cadence: the tick runs (and the
# schedule ledger is written) only while a mandate covering `dispatch` is
# active and requests are pending, so with no dispatch mandate it never runs.
# `review`, `flow`, and `train` remain Pending (`waiting for serve`).
# trace:STORY-1917 | ai:agy
[[schedule.jobs]]
name = "dispatch-tick"
command = "dispatch tick"
every = "2m"
while = "mandate.dispatch_active == true && dispatch.pending > 0"
enabled = true

# STORY-2220: the background docs sweep. Daily, and only while the queue is
# idle and the drain lock is free, so it never takes a lane from feature work;
# when the `while` gate is closed the run is skipped, not queued. It reviews
# the docs touched since the last sweep and, in the default report mode, mails
# the findings to the product seat (one mail per run, none when clean).
# `[docs_sweep] mode = "pr"` batches mechanical fixes into one docs-only PR.
# trace:STORY-2220 | ai:claude
[[schedule.jobs]]
name = "docs-sweep"
command = "docs sweep"
every = "1d"
while = "queue.project_work_idle == true && drain.lock_free == true"
enabled = true

# STORY-HOME-128: the mail-backlog guard. Every 30m it looks for unread
# [request]/[handoff] mail older than [doctor.mail_backlog] max_age_mins
# (default 30) addressed to a live agent or a role one holds, and nudges each
# recipient through its wake path: a reminder mail an armed Codex session's
# mail wake delivers, a `mail-backlog-guard-route-<seat>` due job for a Claude
# seat, or a `mail-backlog-guard-route-operator` item in `aida awaiting` when
# there is no wake path. Silent with no backlog; the same message is re-nudged
# at most every renudge_mins (default 60). Enabled: unlike the gates below it
# needs no per-host threshold to be right.
# trace:STORY-HOME-128 | ai:claude
[[schedule.jobs]]
name = "mail-backlog-guard"
command = "doctor check mail-backlog"
every = "30m"
enabled = true

# The performance guard. Scaffolded DISABLED and commented, deliberately: a
# project has nothing to guard until it declares a budget under
# [performance.budgets], and a job that runs against an empty budget list would
# report success forever while measuring nothing.
#
# --fail-on-findings is what makes this a GATE rather than a report. Without it
# `doctor check` exits 0 even when it finds something, so the tick would run
# the check on a cadence and discard the answer. A gating job that has never
# been demonstrated to exit non-zero is not a guard — see the registry note in
# the discipline pack before adding one.
#
# The routing job keys on CronJobFailed, which the tick emits when a SUBSTRATE
# job exits non-zero. That is the chain end to end: --fail-on-findings makes
# the check exit non-zero, the non-zero exit emits CronJobFailed, and the seat
# job turns that event into a due item in `aida awaiting`. The route binds to
# its own guard with `on = ["CronJobFailed:<guard-job>"]`: a bare
# "CronJobFailed" matches EVERY substrate job's failure, so one guard's trip
# would wake every route with that one guard's evidence. The substrate run is
# ledgered at schedule/<job>.yaml independently, so a trip is BOTH durable and
# noticed — either alone reproduces some version of the defect this closes.
#
# [performance.budgets]
# show = 1000
#
# [[schedule.jobs]]
# name = "performance-guard"
# command = "doctor check performance --fail-on-findings"
# every = "6h"
# enabled = false
#
# [[schedule.jobs]]
# name = "performance-guard-route"
# seats = ["advisor"]
# on = ["CronJobFailed:performance-guard"]
# Optional after done, for one named failure only. A success resets the pauses.
# repeat_after = ["1h", "2h", "4h", "8h", "1d"]
# prompt = "A performance budget was breached. Use the routed trip evidence and its matching entry at .aida-store/schedule/performance-guard.yaml to confirm the budget in force, then decide: real regression, or a budget that needs changing deliberately."
# enabled = false

# [[schedule.jobs]]
# name = "session-reap"
# command = "session reap"
# every = "30m"
# enabled = false
#
# [[schedule.jobs]]
# name = "doctor"
# command = "doctor"
# every = "6h"
# enabled = false
#
# [[schedule.jobs]]
# name = "queue-gc"
# command = "queue gc"
# every = "2h"
# enabled = false
#
# [[schedule.jobs]]
# name = "cache-verify"
# command = "cache verify"
# every = "24h"
# enabled = false
#
# [[schedule.jobs]]
# name = "mailbox-latency"
# command = "notify check"
# when = "mail.oldest_unread_age > 15m"
# enabled = false
#
# [[schedule.jobs]]
# name = "groom-drafts"
# seats = ["advisor"]
# every = "1h"
# prompt = "Groom the draft inbox: `aida groom` (propose), then `aida groom --apply`."
# enabled = false
#
# STORY-1367's three first jobs: a job whose whole point is to catch a
# recurring check nobody remembers to run. Same GATING shape as
# performance-guard above — `--fail-on-findings` is what turns a report into a
# job the tick can route; the routing job keys on CronJobFailed the same way.
# All three are commented out here, deliberately, not enabled: unlike the
# product/advisor handoff duties above, none of them is universally correct
# for a downstream project on day one, and the scaffold's rule (see the
# performance-guard comment) is that a gating job ships enabled only where
# it has been demonstrated to trip on something real.
#   - hub-drift is meaningless without a SECOND hub (`[store.sync]
#     mirror_remotes`) — most projects have exactly one, where the check is
#     permanently silent, correctly, but a permanently-silent enabled-by-
#     default job is still noise in `aida schedule list`.
#   - stranded-branches needs a project old enough to have accumulated
#     abandoned worktree branches; noise on a fresh project.
#   - disk-headroom IS universal (every project runs on a filesystem with a
#     floor) and is the strongest default-on candidate of the three, but the
#     floor (`min_free_gib`, default 60) is a per-host number this scaffold
#     cannot know, so it ships commented for the same reason performance-guard
#     does: enabling a threshold nobody has confirmed fits the host is how a
#     guard trains people to ignore it.
# trace:STORY-1367 | ai:claude
#
# [[schedule.jobs]]
# name = "hub-drift-guard"
# command = "doctor check remote-drift --fail-on-findings"
# every = "6h"
# enabled = false
#
# [[schedule.jobs]]
# name = "hub-drift-guard-route"
# seats = ["advisor"]
# on = ["CronJobFailed:hub-drift-guard"]
# prompt = "A tracked branch (main or aida-store) differs across hubs. Use the routed trip evidence and `aida remote status` to reconcile — never force-push a shared branch."
# enabled = false
#
# [[schedule.jobs]]
# name = "stranded-branches-guard"
# command = "doctor check stale-remote-branches --fail-on-findings"
# every = "24h"
# enabled = false
#
# [[schedule.jobs]]
# name = "stranded-branches-guard-route"
# seats = ["advisor"]
# on = ["CronJobFailed:stranded-branches-guard"]
# prompt = "One or more remote branches carry commits with no open PR. Review each: open a PR, or delete by hand — never auto-delete a Keep-flagged branch."
# enabled = false
#
# [doctor.disk_headroom]
# min_free_gib = 60
# # STORY-1916: at or above this used % of the build-cache filesystem, the
# # scheduled guard deletes per-worktree caches (target/worktrees/<name>)
# # idle for emergency_idle_hours, until usage drops below the ceiling minus
# # emergency_margin_pct; each delete is ledgered and the operator notified.
# # 0 turns the emergency tier off.
# emergency_used_pct = 95
# emergency_margin_pct = 5
# emergency_idle_hours = 2
#
# [[schedule.jobs]]
# name = "disk-headroom-guard"
# command = "doctor check disk-headroom --fail-on-findings"
# every = "30m"
# enabled = false
#
# [[schedule.jobs]]
# name = "disk-headroom-guard-route"
# seats = ["advisor"]
# on = ["CronJobFailed:disk-headroom-guard"]
# prompt = "For a disk growth warning, inspect which files or caches are growing. If free space is still below the configured floor after the guard ran `aida worktree reclaim --apply` itself (the routed evidence says how much it freed), remove finished worktrees with `aida session reap`, or raise [doctor.disk_headroom] min_free_gib deliberately. Note `cargo clean` is NOT the reclaim for this: inside a worktree it clears the shared CARGO_TARGET_DIR, which points at the main checkout, so it deletes the live cache and leaves the stale ones."
# enabled = false
#
# Hourly hygiene pass: reaps finished + merged + exited sessions, gcs dead
# agent-registry rows, and deletes worktree caches idle 24h+ (no live lease,
# no open PR, never uncommitted work). Silent when clean; routes only what it
# had to keep, naming the act needed. trace:STORY-2351 | ai:claude
#
# [[schedule.jobs]]
# name = "session-hygiene"
# command = "session hygiene"
# every = "1h"
# enabled = false
#
# [[schedule.jobs]]
# name = "session-hygiene-route"
# seats = ["advisor"]
# on = ["CronJobFailed:session-hygiene"]
# prompt = "The hourly hygiene pass kept something it must not touch on its own. The routed trip evidence names each item and the act it needs. Never force-reap or delete a dirty worktree to clear it."
# enabled = false
#
# Runaway-seat watchdog: trips on a seat woken far too often, spending far
# too fast, fed the same injected prompt over and over, or past its context
# ceiling, and on the project's 24h token spend against a budget. Reads
# Claude Code transcripts and headless logs on disk; zero model tokens.
# Commented out because the daily budget is a per-project number this
# scaffold cannot know. trace:STORY-1462 | ai:claude
#
# [watchdog]
# max_wakes_per_hour = 120
# max_tokens_per_hour = 500000000
# daily_token_budget = 6000000000
# budget_alert_pct = 90
# restart_context_tokens = 0   # off; e.g. 300000 to recommend a restart
# blind_alert_after = 4        # consecutive degraded/unknown runs before a self-alert (~1h at the 15m tick below); 0 = off
#
# [[schedule.jobs]]
# name = "watchdog"
# command = "doctor check runaway-seats --fail-on-findings"
# every = "15m"
# enabled = false
#
# [[schedule.jobs]]
# name = "watchdog-route"
# seats = ["advisor"]
# on = ["CronJobFailed:watchdog"]
# prompt = "A seat tripped the runaway-seat watchdog. Use the routed trip evidence (session, rule, measured value, threshold) to stop the tick or loop that is waking it, or hand off and restart a seat past its context ceiling. Never answer by adding another poll."
# enabled = false
#
"#
        )
    });
    &SECTION
}

#[cfg(test)]
#[path = "tests/init_cmd_bug_046_id_width_tests_inline_tests.rs"]
mod bug_046_id_width_tests;

/// STORY-1226: the scaffolded `[schedule]` section must list the default
/// substrate + seat jobs and parse as valid TOML once uncommented.
// trace:STORY-1226 | ai:claude
#[cfg(test)]
#[path = "tests/init_cmd_story_1226_init_schedule_section_tests_inline_tests.rs"]
mod story_1226_init_schedule_section_tests;

#[cfg(test)]
#[path = "tests/init_cmd_task_510_init_scaffold_task_tests_inline_tests.rs"]
mod task_510_init_scaffold_task_tests;

// trace:TASK-631 | ai:claude
#[cfg(test)]
#[path = "tests/init_cmd_task_631_init_self_commit_tests_inline_tests.rs"]
mod task_631_init_self_commit_tests;

// trace:STORY-3315 | ai:claude
#[cfg(test)]
#[path = "tests/init_cmd_story_3315_backup_tests.rs"]
mod story_3315_backup_tests;

/// The `[deployment]` head of a sibling-store `.aida/config.toml`. The
/// store path goes through [`aida_core::toml_quote::toml_string`] so an
/// absolute Windows path or a path containing `"` still yields valid TOML.
// trace:BUG-1649 | ai:claude
pub(crate) fn sibling_store_config_head(store_rel: &str) -> String {
    let store_rel_toml = aida_core::toml_quote::toml_string(store_rel);
    format!(
        "# AIDA distributed mode configuration\n\
         [deployment]\n\
         mode = \"distributed\"\n\
         # STORY-676: a separate store repo at this path (relative to the project\n\
         # root, or absolute); code repos pointing at the same path share a store.\n\
         store_path = {store_rel_toml}\n\
         store_type = \"sibling\"\n\
         \n"
    )
}

/// The `[deployment]` … `[block_allocation]` head of a worktree-mode
/// `.aida/config.toml`, shared by fresh init and post-clone attach. The
/// store path and branch go through [`aida_core::toml_quote::toml_string`] so a
/// Windows path or a value containing `"` still yields valid TOML.
// trace:BUG-1649 | ai:claude
pub(crate) fn distributed_worktree_config_head(worktree_dir: &str, branch_name: &str) -> String {
    let store_path = aida_core::toml_quote::toml_string(worktree_dir);
    let branch = aida_core::toml_quote::toml_string(branch_name);
    format!(
        "# AIDA distributed mode configuration\n\
         [deployment]\n\
         mode = \"distributed\"\n\
         store_path = {store_path}\n\
         store_type = \"worktree\"\n\
         branch = {branch}\n\
         \n\
         [store.sync]\n\
         # Auto-push store commits after local writes. Values: manual,\n\
         # session-end, per-write, periodic. `periodic` is reserved until\n\
         # aida-worker (EPIC-30) ships.\n\
         auto_push = \"manual\"\n\
         \n\
         # trace:EPIC-1-052 Phase 2 | ai:claude\n\
         # How `aida add` chooses between agreed-id blocks and node-aware ids:\n\
         #   node-aware-only      — never use blocks; always FR-<NODE>-<SEQ>\n\
         #   blocks-then-fallback — try block first; fall through silently (default)\n\
         #   blocks-only          — error if no block is allocated for the type\n\
         #\n\
         # counter_scope (FR-271):\n\
         #   global               — single counter shared across all types (default for new projects)\n\
         #                          → FR-1, BUG-2, EPIC-3, ... ids globally unique by number\n\
         #   per-type             — separate counter per type prefix (legacy default)\n\
         #                          → FR-1, BUG-1, EPIC-1, ... each type starts fresh\n\
         [id_format]\n\
         policy = \"blocks-then-fallback\"\n\
         counter_scope = \"global\"\n\
         \n\
         # trace:TASK-281 | ai:claude\n\
         # Auto-claim a fresh block when aggregate remaining IDs drop below\n\
         # threshold. On by default (threshold 20, size 100). Opt out with:\n\
         #   [block_allocation]\n\
         #   auto_claim = false\n\
         # Per-type override (e.g. larger BUG blocks):\n\
         #   [block_allocation.bug]\n\
         #   auto_claim_threshold = 50\n\
         #   auto_claim_size = 200\n",
    )
}

/// `git push -u origin <branch>` in `dir`, with origin's credentials kept
/// out of argv. The `-u` writes the shared config, so a sandbox placeholder
/// is cleared first and the upstream repaired if the write still failed.
/// Returns whether the push succeeded.
// trace:BUG-2181 trace:TASK-2270 | ai:claude
pub(crate) fn push_set_upstream(dir: &std::path::Path, branch: &str) -> bool {
    aida_core::git_ops::clear_sandbox_config_lock(dir);
    let pushed = aida_core::git_ops::host_remote_git_command(dir, "origin")
        .args(["push", "-u", "origin", branch])
        .output()
        .is_ok_and(|o| o.status.success());
    if pushed {
        aida_core::git_ops::repair_push_upstream(dir, "origin", Some(branch), branch);
    }
    pushed
}

#[allow(clippy::too_many_arguments)]
/// Returns true only for ordinary re-init of an existing distributed checkout.
pub(crate) fn handle_init_distributed_worktree(
    force: bool,
    no_skills: bool,
    agent: Option<&str>,
    with_mcp: bool,
    no_hooks: bool,
    verbose: bool,
    name: Option<&str>,
    git_init: bool,
    // BUG-570: forwarded to the bootstrap-clone path so `--commit-scaffold`
    // can opt into a deliberate scaffold commit on a clone. trace:BUG-570
    commit_scaffold: bool,
    // STORY-652: friendly node name for the auto-acquire at init time. None →
    // computed default (`<host>-<user>-<seq>`); at a TTY we prompt with the
    // default pre-filled. trace:STORY-652
    node_name: Option<&str>,
    footprint: Option<crate::cli::InitFootprint>,
) -> Result<bool> {
    use aida_core::git_ops;

    let cwd = std::env::current_dir()?;
    let aida_dir = cwd.join(".aida");
    let worktree_dir = ".aida-store";
    let branch_name = "aida-store";
    let explicit_footprint = footprint;

    // STORY-552: complete the onboarding funnel at the FRONT. A new user in a
    // fresh folder who hasn't run `git init` shouldn't have to learn the recipe
    // and re-run init — that blocked first state is confusing. At a TTY, offer
    // to `git init` here; with --git-init, do it non-interactively. Otherwise
    // keep the clean bail+recipe (don't silently git-init in scripts — that's a
    // surprising side effect). The orphan-store machinery's "ensure at least one
    // commit" step below then creates HEAD if the freshly-init'd repo is empty,
    // and the BUG-446 workspace guard still runs AFTER this. trace:STORY-552 | ai:claude
    if !git_ops::is_git_repo(&cwd) {
        let at_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let do_init = match git_init_decision(git_init, at_tty) {
            GitInitDecision::Yes => true,
            GitInitDecision::Bail => false,
            GitInitDecision::Prompt => prompt_yes_no(
                "No git repository here — initialize one with `git init`? [Y/n] ",
                true,
            )
            .unwrap_or(false),
        };

        if do_init {
            git_ops::init(&cwd)?;
            println!("  {} a git repository here", "Created".green());
        } else {
            anyhow::bail!(
                "Not a git repository. Run 'git init' first (or pass --git-init), or use --sibling for a separate repo."
            );
        }
    }

    // An adopted clone takes its settings and guidance from the shared
    // plane, so init must not write `.aida/config.toml`, `.gitignore` or
    // scaffolding: a config written here before the first projection would
    // be kept as a local file and keep the plane's settings out for good.
    // trace:STORY-1741 | ai:claude
    // The adopted check runs before the footprint is resolved, so an
    // adopted clone is never asked the Setup style question whose answer
    // handle_init_adopted would ignore. trace:TASK-b6b1278890774ef993d2ebc327862470-036 | ai:claude
    let Some(footprint) = distributed_init_footprint(&cwd, footprint, resolve_init_footprint)?
    else {
        return handle_init_adopted(&cwd, worktree_dir, branch_name, node_name).map(|()| false);
    };

    // BUG-446: refuse to initialize over a workspace-of-projects. A fresh
    // `aida init` (no `.aida/config.toml` yet) whose directory contains nested,
    // non-submodule git repos would capture the whole tree as untracked entries
    // (nested repos becoming gitlinks) and root the orphan store at the
    // workspace level — every `aida` command from a future project subdirectory
    // would then climb UP to this workspace-wide store. Gate on not-yet-init'd
    // so re-running in a set-up project (handled below) keeps its own message;
    // bypass with --force. trace:BUG-446 | ai:claude
    // Offer the existing positional bootstrap for a new child project.
    // trace:STORY-2700 | ai:codex
    if !force && !aida_dir.join("config.toml").exists() {
        let nested = unmanaged_nested_projects(&cwd);
        if !nested.is_empty() {
            let preview = nested
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let more = if nested.len() > 5 {
                format!(", … (+{} more)", nested.len() - 5)
            } else {
                String::new()
            };
            anyhow::bail!(
                "This directory looks like a workspace of projects, not a single project: \
                 it contains {} child {} ({}{}).\n\n\
                 `aida init` here would capture the entire tree and root the requirement \
                 store at the workspace level — every `aida` command from a project \
                 subdirectory would then operate on this workspace-wide store, and every \
                 child would inherit this scaffold's CLAUDE.md via ancestor lookup.\n\n\
                 Create a new project subdirectory with `aida init my-project --git-init`, \
                 or run `aida init` inside an existing project directory instead, \
                 or pass --force to initialize here anyway.",
                nested.len(),
                if nested.len() == 1 {
                    "project (git repo or AIDA project)"
                } else {
                    "projects (git repos or AIDA projects)"
                },
                preview,
                more,
            );
        }
    }

    // Post-clone detection (EPIC-1-052 Phase 4): if origin already has the
    // aida-store branch and the local worktree is missing, the user just
    // cloned an existing AIDA project. Bootstrap as a clone — fetch the
    // orphan, set up the worktree, run scaffolding, prompt for node id.
    // This wins over the "already initialized" check below because some
    // projects (notably AIDA itself) track .aida/config.toml in main.
    // trace:EPIC-1-052 Phase 4 | ai:claude
    let worktree_present = cwd.join(worktree_dir).exists();
    if !force && !worktree_present && git_ops::remote_branch_exists(&cwd, "origin", branch_name) {
        return handle_init_post_clone(
            &cwd,
            worktree_dir,
            branch_name,
            no_skills,
            agent,
            with_mcp,
            no_hooks,
            verbose,
            commit_scaffold,
            node_name,
            Some(footprint),
        )
        .map(|()| false);
    }

    // Check if already initialized
    if aida_dir.join("config.toml").exists() && !force {
        // TASK-623: don't dead-end at "already initialized" when the store is
        // attached but this clone never acquired its own node id. That happens
        // when a read command auto-attached the worktree (TASK-621) and the
        // user then runs `aida init` to finish setup — or when a clone's
        // node-id step soft-failed (BUG-429). Route back through the post-clone
        // bootstrap, which is idempotent for the already-done parts (worktree
        // present → no-op, scaffolding force=false → skips existing) and runs
        // the node-id setup. Reliable now that node.toml is strictly per-clone
        // (BUG-430): a missing `.aida-store/.aida/node.toml` means no id yet.
        // trace:TASK-623 | ai:claude
        let node_configured = aida_core::work_binding::load(&cwd.join(worktree_dir))?.is_some()
            || cwd
                .join(worktree_dir)
                .join(".aida")
                .join("node.toml")
                .exists();
        if worktree_present
            && !node_configured
            && git_ops::remote_branch_exists(&cwd, "origin", branch_name)
        {
            eprintln!(
                "{} store is attached but this clone has no node id yet — finishing setup.",
                "Note:".dimmed()
            );
            return handle_init_post_clone(
                &cwd,
                worktree_dir,
                branch_name,
                no_skills,
                agent,
                with_mcp,
                no_hooks,
                verbose,
                commit_scaffold,
                node_name,
                Some(footprint),
            )
            .map(|()| false);
        }
        if explicit_footprint == Some(crate::cli::InitFootprint::Full)
            && read_init_footprint(&cwd) == Some(crate::cli::InitFootprint::Minimal)
        {
            println!(
                "{} Expanding AIDA from minimal to full scaffold...",
                "Note:".dimmed()
            );
            let store_path = cwd.join(worktree_dir);
            let backend = aida_core::GitBackend::new(&store_path)?;
            let store = backend
                .load()
                .unwrap_or_else(|_| aida_core::models::RequirementsStore::new());
            // Minimal→full expansion follows the same lazy rule as fresh
            // init: docs/plans/ appears on first plan use, and only an
            // already-existing archive gains a missing template.
            // trace:TASK-1193 | ai:claude
            let plans_dir = cwd.join("docs/plans");
            if plans_dir.exists() {
                ensure_plan_template_scaffold(&plans_dir, force)?;
            }
            let storage_label = format!(
                "{}{}your specs live here (git-tracked, synced with your code)",
                worktree_dir.white().bold(),
                " ".repeat(20),
            );
            complete_init_scaffolding(
                &cwd,
                &store,
                agent,
                with_mcp,
                no_skills,
                no_hooks,
                false,
                std::path::PathBuf::from(worktree_dir),
                &storage_label,
                verbose,
                crate::cli::InitFootprint::Full,
                // trace:TASK-3952 | ai:claude
                ScaffoldCommit::from_flag(commit_scaffold),
            )?;
            return Ok(false);
        }
        maybe_repair_codex_hooks_on_reinit(&cwd, agent, no_hooks)?;
        // trace:BUG-3113 | ai:codex
        crate::gitignore_entries::hint_missing_rule(&cwd);
        eprintln!(
            "{} AIDA distributed mode is already initialized (.aida/config.toml exists).",
            "!".yellow()
        );
        // BUG-3042: a second run says so and commits nothing. trace:BUG-3042 | ai:claude
        if aida_files_never_committed(&cwd) {
            eprintln!("  AIDA's files were never committed; see git status.");
            if commit_scaffold {
                eprintln!("  --commit does not apply to a second run.");
            }
        }
        eprintln!("  Use {} to reinitialize.", "--force".bold());
        eprintln!("  To refresh just the scaffolding (CLAUDE.md, .claude/skills/, hooks),");
        eprintln!("  use `aida scaffold apply --force` instead — preserves your store.");
        return Ok(true);
    }

    // --force on a populated store would silently wipe N requirements and reseed
    // an empty store with just META prompts. Surface that loudly: count what
    // would be lost and require the user to type "reset" to acknowledge.
    if force {
        let existing_store = cwd.join(worktree_dir);
        if let Some(count) = count_requirements_in_store(&existing_store) {
            if count > 0 && !confirm_destructive_reset(count, &existing_store)? {
                return Ok(false);
            }
        }
    }

    println!("{}", "Setting up AIDA in this project…".bold());
    println!();

    // Ensure there's at least one commit on main (worktree requires it)
    let has_commits = git_ops::head_sha(&cwd).is_ok();
    if !has_commits {
        // Create an initial commit so worktree can be added
        std::fs::write(cwd.join(".gitkeep"), "")?;
        git_ops::add(&cwd, &[".gitkeep"])?;

        let git_name =
            git_ops::git_config_get("user.name").unwrap_or_else(|_| "AIDA User".to_string());
        let git_email =
            git_ops::git_config_get("user.email").unwrap_or_else(|_| "aida@localhost".to_string());
        git_ops::configure_user(&cwd, &git_name, &git_email)?;
        git_ops::commit(&cwd, "chore: initial commit")?;
    }

    // Create orphan branch + worktree
    let store_path = git_ops::create_store_worktree(&cwd, worktree_dir, branch_name)?;
    // Setup-detail (orphan branch / node id / forge) is plumbing a newcomer
    // doesn't need to see — surface it only under --verbose. trace:TASK-725
    if verbose {
        println!(
            "  {} orphan branch '{}' with worktree at {}",
            "Created".green(),
            branch_name,
            worktree_dir
        );
    }

    // Configure git user in worktree
    let git_name = git_ops::git_config_get("user.name").unwrap_or_else(|_| "AIDA User".to_string());
    let git_email =
        git_ops::git_config_get("user.email").unwrap_or_else(|_| "aida@localhost".to_string());
    git_ops::configure_user(&store_path, &git_name, &git_email)?;

    // Initialize the git backend
    // trace:BUG-2017 | ai:codex — bind the WORK provider before meta seeding.
    aida_core::work_binding::bootstrap(&store_path)?;
    let backend = aida_core::GitBackend::new(&store_path)?;
    let mut store = backend.load()?;
    // Project name: explicit --name wins; otherwise default to the cwd
    // basename ("/home/joe/projects/tzconv" → "tzconv"). trace:BUG-25
    let project_name = name
        .map(|s| s.to_string())
        .or_else(|| {
            cwd.file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    if !project_name.is_empty() {
        store.name = project_name.clone();
        store.title = project_name;
    }
    seed_meta_requirements(&mut store)?;
    backend.save(&store)?;
    if verbose {
        println!(
            "  {} {}",
            "Created".green(),
            format!("{}/metadata.yaml", worktree_dir).white().bold()
        );
    }

    // STORY-1540: seed the initializer into the new store's team roster if at a direct human TTY.
    let mut roster_seeded = false;
    let mut seeded_user = String::new();
    if crate::gate::seat_authority::require_direct_human().is_ok() {
        let current_user = crate::current_user_id(None);
        seeded_user = current_user.clone();
        std::fs::create_dir_all(store_path.join("registry")).ok();
        // Seed default seats
        for seat in &[
            "advisor",
            "implementer",
            "product",
            "reviewer",
            "integrator",
        ] {
            let _ = crate::team::allow_seat_cas(&store_path, &current_user, seat);
        }
        roster_seeded = true;
    }

    // Create initial commit on the orphan branch
    git_ops::add(&store_path, &["metadata.yaml"])?;
    std::fs::create_dir_all(store_path.join("objects"))?;
    std::fs::write(store_path.join("objects/.gitkeep"), "")?;
    git_ops::add(&store_path, &["objects/.gitkeep"])?;
    git_ops::add(&store_path, &["objects"])?;
    // The store's tracked runtime and staging ignores, the set `aida doctor`
    // heals older stores to: without them the agreed-ID dispense lock
    // (`registry/blocks.lock`) a block claim leaves behind dirties the store
    // and `aida remote reconcile --execute` refuses it (SPIKE-708 Q4).
    // trace:STORY-B6B1278890774EF993D2EBC327862470-329 | ai:claude
    crate::doctor_cmd::ensure_store_tracked_runtime_gitignore(&store_path)?;
    git_ops::add(&store_path, &[".gitignore"])?;
    if roster_seeded {
        let _ = git_ops::add(&store_path, &["registry"]);
        println!(
            "  {} Seeded {} into the team roster with default seats",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            seeded_user.bold()
        );
        println!("    (manage seats later with `aida team`)");
    }
    git_ops::commit(&store_path, "chore: initialize AIDA distributed store")?;

    // Auto-push to origin/<branch_name> if origin exists, so subsequent
    // node-acquire / db-sync work without a manual `git push -u`. Skipped
    // silently when there's no origin (single-machine projects) or when
    // the push fails (offline, auth, etc.) — failure isn't fatal here.
    // trace:BUG-23 trace:TASK-b6b1278890774ef993d2ebc327862470-256 | ai:claude
    //
    // BUG-559 root-cause prevention (TASK-844): the orphan-store push below is
    // the FIRST push to a fresh origin. A forge that adopts the first-pushed
    // branch as its default (GitLab's push-to-create) would therefore make the
    // orphan `aida-store` the project default — breaking fresh-clone checkout
    // (the clone checks out the internal YAML store as code). Prevent that two
    // ways, both gated on the origin being EMPTY (a real push-to-create) so we
    // never change behavior for an existing repo:
    //   (a) push the CODE branch (main/master) FIRST, before the orphan store,
    //       so the forge adopts main as default. Guardrail: only when the code
    //       branch exists and has commits (it always does here — init creates an
    //       initial commit above — but the pure `decide_init_push_plan` keeps the
    //       conservative-fallback contract explicit and testable).
    //   (b) after the first real push, explicitly set the remote default branch
    //       to the code branch via the forge API (`gh repo edit` / `glab api`),
    //       belt-and-suspenders for forges/CLIs that don't honor push order.
    // GitHub already defaults to main via repo-create, so (a) is harmless there;
    // (b) is a no-op reassert. Live end-to-end verification against GitHub +
    // GitLab is a manual maintainer step. trace:TASK-844 trace:BUG-559 | ai:claude
    if git_ops::has_remote(&cwd, "origin") {
        // The code branch is the main-repo's current branch (orphan-worktree
        // creation didn't switch it). Push-to-create = origin has no heads yet.
        let code_branch = git_ops::current_branch(&cwd).ok();
        let origin_empty = git_ops::remote_has_no_heads(&cwd, "origin");
        // Init guarantees the code branch carries at least an initial commit by
        // this point, so HEAD resolves; the pure decider still encodes the
        // "must have commits" guardrail explicitly. trace:TASK-844
        let code_branch_has_commits = git_ops::head_sha(&cwd).is_ok();
        let plan = decide_init_push_plan(code_branch.as_deref(), code_branch_has_commits);

        // (a) On an empty origin, push the code branch first so the forge adopts
        //     it as default rather than the orphan store.
        if origin_empty {
            if let InitPushPlan::CodeBranchFirst(cb) = &plan {
                // trace:TASK-2270 | ai:claude
                if push_set_upstream(&cwd, cb) {
                    println!("  {} pushed code branch to origin/{}", "Done".green(), cb);
                } else {
                    eprintln!(
                        "  {} could not push code branch to origin/{} \
                         (run `git push -u origin {}` later)",
                        "Note:".dimmed(),
                        cb,
                        cb
                    );
                }
            }
        }

        // The orphan-store push (unchanged behavior).
        // trace:TASK-2270 | ai:claude
        if push_set_upstream(&store_path, branch_name) {
            println!(
                "  {} pushed orphan branch to origin/{}",
                "Done".green(),
                branch_name
            );
        } else {
            eprintln!(
                "  {} could not push orphan branch to origin/{} \
                 (run `git -C {} push -u origin {}` later)",
                "Note:".dimmed(),
                branch_name,
                worktree_dir,
                branch_name
            );
        }

        // (b) Explicitly assert the forge default branch = the code branch, so
        //     even a forge/CLI that ignores push order ends up correct. Only on
        //     a push-to-create (empty origin) and only when we know the code
        //     branch; best-effort (a missing forge CLI / auth just no-ops).
        if origin_empty {
            if let InitPushPlan::CodeBranchFirst(cb) = &plan {
                let kind = crate::forge::resolve_forge_kind(&cwd);
                let project_ref = crate::forge::origin_url(&cwd)
                    .as_deref()
                    .and_then(crate::forge::project_path_of);
                if let Some(argv) = kind.set_default_branch_cmd(cb, project_ref.as_deref()) {
                    if let Some((prog, args)) = argv.split_first() {
                        let out = std::process::Command::new(prog)
                            .args(args)
                            .output_retrying_etxtbsy();
                        if let Ok(o) = out {
                            if o.status.success() {
                                println!("  {} set forge default branch to {}", "Done".green(), cb);
                            }
                        }
                    }
                }
            }
        }
    }

    // Auto-acquire a node id for this clone so nodes.toml has the entry
    // from day one (instead of relying on the implicit-node-1 fallback).
    // Runs whether or not origin exists: when there's no remote, the
    // registration commit lives on the local orphan branch and gets
    // uploaded by the next `aida push`. Without this the solo user can't
    // get their preferred node id (e.g. JM from prefs) without first
    // adding a remote — exactly the kind of friction kernel should hide.
    // trace:EPIC-9 Story 1, BUG-40 | ai:claude
    let has_origin = git_ops::has_remote(&cwd, "origin");
    // WORK has an opaque binding; never capture legacy host/user identity.
    // trace:BUG-2017 | ai:codex
    if aida_core::allocation_authority::resolve(&store_path)?.authoritative {
        let hn = hostname();
        // Prefer email from `git config user.email`; fall back to
        // `~/.aida/preferences.toml`. trace:STORY-44 | ai:claude
        let prefs = aida_core::UserPreferences::load().unwrap_or_default();
        let email = git_ops::git_config_get("user.email")
            .ok()
            .or_else(|| prefs.email.clone());

        // STORY-44: try the preferred id first; on collision the kernel's
        // suggest_free_node_id helper picks the next free `<pref><N>` and
        // we auto-accept (init is non-interactive and the alternative is a
        // bad first impression). Without a preference, fall back to the
        // pre-EPIC-9 sequential numeric path.
        let requested_id: Option<String> = match prefs.preferred_node_id.as_deref() {
            Some(pref) => match git_ops::suggest_free_node_id(&store_path, pref) {
                Ok(git_ops::NodeIdProbe::Free) => Some(pref.to_string()),
                Ok(git_ops::NodeIdProbe::Taken { suggested }) => {
                    println!(
                        "  {} preferred node id '{}' is already taken — using '{}' instead",
                        "Note:".dimmed(),
                        pref,
                        suggested
                    );
                    Some(suggested)
                }
                Err(_) => None,
            },
            None => None,
        };

        // STORY-652: capture the owner $USER string + resolve the friendly
        // node name. The seq used for the default-name preview is the
        // requested id when known, else the registry's predicted next id; if
        // the user accepts the default we pass None so core stamps the name
        // with the actually-assigned id. trace:STORY-652 | ai:claude
        let owner_user = current_user_id(None);
        let predicted_seq = requested_id.clone().unwrap_or_else(|| {
            aida_core::node::NodeRegistry::load(&store_path.join("registry").join("nodes.toml"))
                .map(|r| r.next_node_id())
                .unwrap_or_else(|_| "1".to_string())
        });
        let resolved_name = resolve_node_name(node_name, &hn, &owner_user, &predicted_seq)?;
        let default_name = aida_core::node::default_node_name(&hn, &owner_user, &predicted_seq);
        let identity = git_ops::NodeIdentity {
            name: if resolved_name == default_name {
                None
            } else {
                Some(resolved_name)
            },
            user: Some(owner_user.clone()),
        };
        match git_ops::register_node_full_identity(
            &store_path,
            requested_id,
            1,
            &hn,
            email.clone(),
            identity,
        ) {
            Ok(new_id) => {
                let suffix = if has_origin {
                    ""
                } else {
                    " (local; will sync on next `aida push`)"
                };
                if verbose {
                    println!(
                        "  {} acquired node id {} (hostname={}, email={}){}",
                        crate::glyph(crate::glyphs::Glyph::Check).green(),
                        new_id,
                        hn,
                        email.as_deref().unwrap_or("-"),
                        suffix
                    );
                }
                // FR-271: at init time, force the new-project default
                // (Global) explicitly. Reading config.toml here would
                // return PerType because we haven't written the config
                // yet (it's written further down in the init flow).
                if let Ok(blocks) = auto_allocate_initial_blocks_with_scope(
                    &store_path,
                    &new_id,
                    &hn,
                    email.as_deref(),
                    aida_core::IdCounterScope::Global,
                ) {
                    if !blocks.is_empty() && verbose {
                        println!(
                            "  {} auto-allocated {} initial block{}",
                            crate::glyph(crate::glyphs::Glyph::Check).green(),
                            blocks.len(),
                            if blocks.len() == 1 { "" } else { "s" }
                        );
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "  {} could not auto-acquire node id: {}. Run `aida node acquire` later.",
                    "Note:".dimmed(),
                    e
                );
            }
        }
    }

    // Add .aida-store and runtime shims to .gitignore on main branch.
    // trace:BUG-71 | ai:claude
    add_aida_gitignore_entries(&cwd, worktree_dir)?;

    // Create .aida/config.toml
    std::fs::create_dir_all(&aida_dir)?;
    // trace:BUG-1649 | ai:claude
    let config_content = distributed_worktree_config_head(worktree_dir, branch_name);
    // EPIC-35: scaffold the [forge] section with the auto-detected provider.
    let config_content = config_content + &forge::init_forge_config_section(&cwd);
    // TASK-304: scaffold the [ultraplan] cadence block (mode = on-demand).
    let config_content = config_content + init_ultraplan_config_section();
    // Commented [intake] example block (defaults are safe; discoverability only).
    // trace:TASK-760 | ai:claude
    let config_content = config_content + init_intake_config_section();
    // Commented [autopilot] authority-map block — the bounded-authority envelope
    // that composes with the [intake] policy above. trace:TASK-1021 | ai:claude
    let config_content = config_content + init_autopilot_config_section();
    // BUG-899: default-on recursive submodule initialization for AIDA-created worktrees.
    let config_content = config_content + init_worktree_config_section();
    // STORY-714/TASK-985: warm-pool ON by default (escape hatches documented).
    let config_content = config_content + init_worktree_pool_config_section();
    // STORY-1047: discoverable native maintenance scheduler examples, all
    // disabled/commented so fresh projects stay silent.
    let config_content = config_content + init_schedule_config_section();
    // STORY-760: commented [store.sync] mirror_remotes fan-out stub.
    let config_content = config_content + init_store_mirror_config_section();
    // TASK-1522: commented [capture] intent-capture floor stub.
    let config_content = config_content + init_capture_config_section();
    // trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
    let config_content = config_content + &init_contained_config_section();
    // STORY-1467: repo-fact capabilities (class, CI) land in the scaffold
    // commit, so the end-of-init refresh leaves the tracked config clean.
    // trace:STORY-1467 | ai:claude
    let config_content =
        crate::project_capabilities::with_init_config_section(&cwd, config_content);
    // trace:STORY-1741 | ai:claude
    aida_core::write_config_atomic(&aida_dir.join("config.toml"), &config_content)?;

    // STORY-511: surface the auto-detected forge so the operator sees the
    // inference instead of having to read .aida/config.toml. EPIC-35 init UX.
    if verbose {
        let (_, msg) = forge::init_forge_detection_message(&cwd);
        println!(
            "  {} {}",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            msg
        );
    }

    // Fresh init leaves docs/plans/ to the first plan-writing surface
    // (TASK-1193); an existing plan archive may still gain a missing
    // template (skip-if-exists, never overwrites), and the minimal
    // footprint (STORY-830) never touches docs/ at all.
    // trace:TASK-1193 | ai:codex
    let plans_dir = cwd.join("docs/plans");
    if footprint == crate::cli::InitFootprint::Full && plans_dir.exists() {
        ensure_plan_template_scaffold(&plans_dir, force)?;
    }

    // Run the shared workflow scaffolding (skills, hooks, mcp, codex).
    let storage_label = format!(
        "{}{}your specs live here (git-tracked, synced with your code)",
        worktree_dir.white().bold(),
        " ".repeat(20),
    );
    complete_init_scaffolding(
        &cwd,
        &store,
        agent,
        with_mcp,
        no_skills,
        no_hooks,
        force,
        std::path::PathBuf::from(worktree_dir),
        &storage_label,
        verbose,
        footprint,
        // Genuinely-new first-init: commit only when asked (`--commit`), else
        // leave the files uncommitted. trace:BUG-570 trace:TASK-3952 | ai:claude
        ScaffoldCommit::from_flag(commit_scaffold),
    )?;

    // Sharing + teammate onboarding are real, but premature for a solo
    // newcomer with no remote yet — surface them under --verbose (and they're
    // re-surfaced contextually when there IS an origin). trace:TASK-725
    if verbose {
        println!();
        println!("  {}:", "Push code + store together".bold());
        println!(
            "    {}                        push your branch and the spec store in one go",
            "aida push".cyan()
        );
        println!();
        println!("  {}:", "Onboard a teammate".bold());
        println!("    {}    they clone normally", "git clone <repo>".cyan());
        println!(
            "    {}            then `aida init` attaches the shared specs automatically",
            "aida init".cyan()
        );
    }
    println!();

    // STORY-763/BUG-1095: on a codex-first machine (the uniform `[agents] vendor`
    // knob resolves to codex), also write the legacy Codex prompt-body set.
    // Current Codex interactive sessions use `.agents/skills/` via `/skills`
    // or `$aida-*`; the prompt-body pack remains useful for direct launches
    // and refresh/drift checks. Idempotent and conservative (skip-existing),
    // best-effort — a failure here must not fail init. trace:BUG-1095 | ai:codex
    if footprint == crate::cli::InitFootprint::Full {
        maybe_scaffold_codex_prompts_on_init(std::path::Path::new("."));
    }

    Ok(false)
}

// trace:STORY-2539 | ai:codex
fn maybe_scaffold_profile_hooks_on_init(
    root: &std::path::Path,
    force: bool,
    profile: &aida_core::vendors::VendorProfile,
) {
    match aida_core::scaffolding::codex_hooks::scaffold_hooks(root, force, profile.hooks) {
        Ok(outcome) => {
            if let Some(warning) = outcome.warning {
                eprintln!("  {} {warning}", "Warning:".yellow());
            }
            if !outcome.written.is_empty() {
                println!(
                    "  {} wrote {} hook wiring ({} file(s), {})",
                    crate::glyph(crate::glyphs::Glyph::Check).green(),
                    profile.launch_name,
                    outcome.written.len(),
                    profile.hooks.wiring
                );
            }
        }
        Err(error) => eprintln!(
            "  {} {} hook scaffold skipped ({error})",
            "Warning:".yellow(),
            profile.launch_name
        ),
    }
}

/// TASK-1181: scaffold the Codex hook wiring (`.codex/hooks.json` plus the
/// handlers under `.codex/hooks/`).
///
/// Written whenever the project carries Codex scaffolding at all, not only on a
/// codex-resolved machine: a repo is shared, and the teammate who clones it on
/// a Codex box should find the hooks already wired rather than having to know
/// to run a scaffold verb. Idempotent, so an edited wiring survives.
///
/// Best-effort — a project without hooks is not broken, so this warns rather
/// than failing init.
// trace:TASK-1181 | ai:claude
fn maybe_scaffold_codex_hooks_on_init(project_root: &std::path::Path, force: bool) {
    match aida_core::scaffolding::codex_hooks::scaffold_codex_hooks(project_root, force) {
        Ok(outcome) if outcome.warning.is_some() => {
            eprintln!("  {} {}", "Warning:".yellow(), outcome.warning.unwrap());
        }
        Ok(outcome) if !outcome.written.is_empty() => {
            println!(
                "  {} wrote Codex hook wiring ({} file(s) under .codex/) — the awaiting notice, \
                 guardrails and session context now fire in Codex sessions too",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                outcome.written.len(),
            );
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!(
                "  {} Codex hook scaffold skipped ({e}) — hooks stay Claude-only for now",
                "Warning:".yellow()
            );
        }
    }
}

// trace:TASK-1744 | ai:antigravity
fn maybe_scaffold_antigravity_hooks_on_init(project_root: &std::path::Path, force: bool) {
    match aida_core::scaffolding::codex_hooks::scaffold_antigravity_hooks(project_root, force) {
        Ok(outcome) if outcome.warning.is_some() => {
            if let Some(w) = outcome.warning {
                eprintln!("  {} {w}", "Warning:".yellow());
            }
        }
        Ok(outcome) if !outcome.written.is_empty() => {
            println!(
                "  {} wrote Antigravity hook wiring ({} file(s) under .agents/) — mid-session grant expiry notices now fire in Antigravity sessions too",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                outcome.written.len(),
            );
        }
        Ok(outcome) if !outcome.skipped_existing.is_empty() => {
            println!(
                "  {} Antigravity hook wiring already present ({} file(s) skipped; use --force to overwrite)",
                crate::glyph(crate::glyphs::Glyph::Bullet).dimmed(),
                outcome.skipped_existing.len(),
            );
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!(
                "  {} Antigravity hook scaffold skipped ({e})",
                "Warning:".yellow()
            );
        }
    }
}

/// Repair the ignored, machine-local Codex hook handlers when `aida init` is
/// re-run in an existing project. The normal already-initialized guard returns
/// before full scaffolding, but a tracked/retained `.codex/hooks.json` can
/// outlive the ignored handler copies and otherwise leave every hook failing
/// with exit 127. Existing files remain untouched because this always uses the
/// idempotent, non-force scaffolder.
// trace:BUG-1587 | ai:codex
fn maybe_repair_codex_hooks_on_reinit(
    project_root: &std::path::Path,
    agent: Option<&str>,
    no_hooks: bool,
) -> Result<()> {
    if no_hooks {
        return Ok(());
    }

    // trace:STORY-2539 | ai:codex — reuse registry identity for the existing
    // backend-specific repair policies, retaining the configured launch spelling.
    let backend_name = |backend| {
        aida_core::vendors::PROFILES
            .iter()
            .find(|profile| profile.hooks.backend == backend)
            .map(|profile| profile.launch_name)
    };
    let codex_selected = match agent {
        Some(agent) => parse_agent_selection(agent)?.codex,
        None => {
            read_enabled_agent_selection(project_root).is_some_and(|selection| selection.codex)
                || aida_core::agents_config::resolve_default_vendor(project_root).as_deref()
                    == backend_name(aida_core::vendors::HookBackend::Standalone)
                || project_root
                    .join(aida_core::vendors::hooks::CODEX_LAYOUT.wiring)
                    .is_file()
        }
    };
    if codex_selected {
        maybe_scaffold_codex_hooks_on_init(project_root, false);
    }
    // trace:TASK-1744 | ai:antigravity
    let antigravity_selected = match agent {
        Some(agent) => parse_agent_selection(agent)?.antigravity,
        None => {
            if project_root
                .join(aida_core::vendors::hooks::AGY_LAYOUT.wiring)
                .exists()
            {
                aida_core::scaffolding::codex_hooks::antigravity_hooks_wired(project_root)
            } else {
                read_enabled_agent_selection(project_root)
                    .is_some_and(|selection| selection.antigravity)
                    || aida_core::agents_config::resolve_default_vendor(project_root).as_deref()
                        == backend_name(aida_core::vendors::HookBackend::NamedEntries)
            }
        }
    };
    if antigravity_selected {
        maybe_scaffold_antigravity_hooks_on_init(project_root, false);
    }
    Ok(())
}

/// STORY-763/BUG-1095: init-time hook — when the resolved default vendor is
/// codex, write the legacy Codex prompt bodies to ~/.codex/prompts
/// (skip-existing, never forced). Quiet no-op for claude-default machines.
/// Best-effort: warns instead of failing init.
fn maybe_scaffold_codex_prompts_on_init(project_root: &std::path::Path) {
    if aida_core::agents_config::resolve_default_vendor(project_root).as_deref() != Some("codex") {
        return;
    }
    let Some(dest) = crate::home_dir().map(|h| h.join(".codex").join("prompts")) else {
        return;
    };
    match aida_core::scaffolding::codex_prompts::scaffold_codex_prompts(&dest, false) {
        Ok(outcome) if !outcome.written.is_empty() => {
            println!(
                "  {} codex-first machine: wrote {} Codex prompt body file(s) to {} (interactive Codex uses /skills or $aida-*)",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                outcome.written.len(),
                dest.display()
            );
        }
        Ok(_) => {} // everything already present — quiet.
        Err(e) => {
            eprintln!(
                "  {} codex prompt scaffold skipped ({e}) — run `aida scaffold codex-prompts` by hand",
                "Warning:".yellow()
            );
        }
    }
}

/// Refuse an `aida init` mode that writes product files (`--sibling`,
/// `--minimal`, `--centralized`) in an adopted clone; only the default
/// route knows how to set an adopted clone up without them.
// trace:STORY-1741 | ai:claude
pub(crate) fn refuse_init_mode_in_adopted_clone(cwd: &std::path::Path, flag: &str) -> Result<()> {
    if adopted_init_route(cwd)? {
        anyhow::bail!(
            "This clone is adopted from a shared AIDA plane, so `aida init {flag}` would \
             write product files; refused. Run `aida init` without {flag}; a sibling plane \
             is named in the adoption locator."
        );
    }
    Ok(())
}

/// Whether `aida init` in `cwd` must take the adopted-clone bootstrap.
/// Refuses when the clone shows adoption evidence but its plane cannot be
/// read: writing product files is never the fallback.
// trace:STORY-1741 | ai:claude
fn adopted_init_route(cwd: &std::path::Path) -> Result<bool> {
    use aida_core::adoption_projection::{adoption_state, AdoptionState};
    match adoption_state(cwd) {
        AdoptionState::NotAdopted => Ok(false),
        AdoptionState::Adopted => Ok(true),
        AdoptionState::Unknown(error) => anyhow::bail!(
            "This clone looks adopted from a shared AIDA plane, but the plane could not be \
             read ({error}). Fix the adoption locator or the aida-store refs, then run \
             `aida init` again; nothing was written."
        ),
    }
}

/// The footprint a distributed init uses, or `None` for an adopted clone,
/// which takes its settings from the plane. `resolve` (which may prompt at
/// a TTY) is only called for a clone that is not adopted.
// trace:TASK-b6b1278890774ef993d2ebc327862470-036 | ai:claude
fn distributed_init_footprint(
    cwd: &std::path::Path,
    explicit: Option<crate::cli::InitFootprint>,
    resolve: impl FnOnce(
        &std::path::Path,
        Option<crate::cli::InitFootprint>,
    ) -> Result<crate::cli::InitFootprint>,
) -> Result<Option<crate::cli::InitFootprint>> {
    if adopted_init_route(cwd)? {
        return Ok(None);
    }
    resolve(cwd, explicit).map(Some)
}

/// `aida init` in an adopted clone: attach the store worktree when the
/// clone has an aida-store branch, keep it ignored through
/// `.git/info/exclude`, project the plane before anything else can create
/// `.aida/config.toml`, then set up the node identity. Writes no tracked
/// or trackable product file: no config, `.gitignore` or scaffolding.
// trace:STORY-1741 | ai:claude
fn handle_init_adopted(
    cwd: &std::path::Path,
    worktree_dir: &str,
    branch_name: &str,
    node_name: Option<&str>,
) -> Result<()> {
    use aida_core::git_ops;

    println!(
        "{} This clone is adopted from a shared AIDA plane; setting it up without product files...",
        "".cyan().bold()
    );
    git_ops::ensure_aida_runtime_excluded(cwd)?;
    let attached = cwd.join(worktree_dir);
    let store_path = if attached.exists() || git_ops::local_branch_exists(cwd, branch_name) {
        Some(git_ops::create_store_worktree(
            cwd,
            worktree_dir,
            branch_name,
        )?)
    } else if git_ops::remote_branch_exists(cwd, "origin", branch_name) {
        Some(crate::store_sync::try_attach_store_worktree(cwd)?)
    } else {
        None
    };
    if let Some(store) = &store_path {
        let git_name =
            git_ops::git_config_get("user.name").unwrap_or_else(|_| "AIDA User".to_string());
        let git_email =
            git_ops::git_config_get("user.email").unwrap_or_else(|_| "aida@localhost".to_string());
        git_ops::configure_user(store, &git_name, &git_email)?;
        println!("  {} store worktree at {}", "Done".green(), worktree_dir);
    }

    project_adopted_clone(cwd)?;

    let Some(store_path) = store_path else {
        println!(
            "  {} no aida-store branch in this clone, so no requirement store was attached",
            "Note:".dimmed()
        );
        return Ok(());
    };
    let work_binding = aida_core::work_binding::bootstrap(&store_path)?;
    finish_clone_node_setup(&store_path, work_binding, node_name)?;
    // Node setup commits to the store branch, which is the conventional
    // plane, so project the revision it left. trace:STORY-1741 | ai:claude
    project_adopted_clone(cwd)
}

/// Refresh the adopted clone's projection and report it; a kept local
/// config is named, since it keeps the plane's settings out.
// trace:STORY-1741 | ai:claude
fn project_adopted_clone(cwd: &std::path::Path) -> Result<()> {
    let Some(outcome) = aida_core::adoption_projection::sync(cwd)? else {
        anyhow::bail!("The adoption plane disappeared during init; run `aida init` again");
    };
    if outcome.written {
        println!(
            "  {} projected adoption plane revision {}",
            "Done".green(),
            outcome.commit
        );
    }
    if let Some(kept) = outcome.config_kept {
        eprintln!("  {} {}.", "Note:".yellow().bold(), kept.note());
    }
    Ok(())
}

/// Bootstrap an AIDA clone: the user just `git clone`d a repo whose origin
/// already has the `aida-store` orphan branch, and they're running `aida init`
/// to set the project up locally. We fetch the orphan, attach a worktree,
/// run scaffolding, and prompt for node-id acquisition.
// trace:EPIC-1-052 Phase 4 | ai:claude
#[allow(clippy::too_many_arguments)]
fn handle_init_post_clone(
    cwd: &std::path::Path,
    worktree_dir: &str,
    branch_name: &str,
    no_skills: bool,
    agent: Option<&str>,
    with_mcp: bool,
    no_hooks: bool,
    verbose: bool,
    // BUG-570: opt-in `--commit-scaffold` to deliberately commit the locally
    // written scaffold files on a clone. Default false → leave them uncommitted
    // so a clone never pushes a scaffold dump to the shared default branch.
    // trace:BUG-570 | ai:claude
    commit_scaffold: bool,
    // STORY-652: friendly node name for the clone's node acquisition. None →
    // computed default; prompted at a TTY. trace:STORY-652
    node_name: Option<&str>,
    footprint: Option<crate::cli::InitFootprint>,
) -> Result<()> {
    use aida_core::git_ops;

    println!(
        "{} Detected existing AIDA store on origin/{} — bootstrapping clone...",
        "".cyan().bold(),
        branch_name
    );
    let footprint = resolve_init_footprint(cwd, footprint)?;

    // Fetch + create local tracking branch for the orphan — UNLESS the
    // worktree is already attached. A read command may have auto-attached it
    // (TASK-621), which already created the local `aida-store` branch and
    // checked it out; re-fetching `branch:branch` into a checked-out branch
    // errors ("refusing to fetch into branch ... checked out"), and
    // create_store_worktree would no-op anyway. So when `aida init` is
    // re-run on an auto-attached clone to finish node-id setup (TASK-623),
    // skip straight past the worktree steps. trace:TASK-623 | ai:claude
    let store_path = if cwd.join(worktree_dir).exists() {
        cwd.join(worktree_dir)
    } else {
        git_ops::fetch_branch_into_local(cwd, "origin", branch_name)?;
        println!(
            "  {} fetched origin/{} into local {}",
            "Done".green(),
            branch_name,
            branch_name
        );
        let sp = git_ops::create_store_worktree(cwd, worktree_dir, branch_name)?;
        println!(
            "  {} worktree at {} → {}",
            "Done".green(),
            worktree_dir,
            branch_name
        );
        sp
    };

    // Configure git user in the worktree (so future commits attribute correctly)
    let git_name = git_ops::git_config_get("user.name").unwrap_or_else(|_| "AIDA User".to_string());
    let git_email =
        git_ops::git_config_get("user.email").unwrap_or_else(|_| "aida@localhost".to_string());
    git_ops::configure_user(&store_path, &git_name, &git_email)?;

    // Add .aida-store/ and runtime shims to root .gitignore (idempotent).
    // trace:BUG-71 | ai:claude
    if add_aida_gitignore_entries(cwd, worktree_dir)? {
        println!(
            "  {} updated {}",
            "Done".green(),
            ".gitignore".white().bold()
        );
    }

    // Write .aida/config.toml — same contents as a fresh init
    let aida_dir = cwd.join(".aida");
    std::fs::create_dir_all(&aida_dir)?;
    // trace:BUG-1649 | ai:claude
    let config_content = distributed_worktree_config_head(worktree_dir, branch_name);
    // EPIC-35: scaffold the [forge] section with the auto-detected provider.
    let config_content = config_content + &forge::init_forge_config_section(cwd);
    // TASK-304: scaffold the [ultraplan] cadence block (mode = on-demand).
    let config_content = config_content + init_ultraplan_config_section();
    // Commented [intake] example block (defaults are safe; discoverability only).
    // trace:TASK-760 | ai:claude
    let config_content = config_content + init_intake_config_section();
    // Commented [autopilot] authority-map block — the bounded-authority envelope
    // that composes with the [intake] policy above. trace:TASK-1021 | ai:claude
    let config_content = config_content + init_autopilot_config_section();
    // BUG-899: default-on recursive submodule initialization for AIDA-created worktrees.
    let config_content = config_content + init_worktree_config_section();
    // STORY-714/TASK-985: warm-pool ON by default (escape hatches documented).
    let config_content = config_content + init_worktree_pool_config_section();
    // STORY-1047: discoverable native maintenance scheduler examples, all
    // disabled/commented so fresh projects stay silent.
    let config_content = config_content + init_schedule_config_section();
    // STORY-760: commented [store.sync] mirror_remotes fan-out stub.
    let config_content = config_content + init_store_mirror_config_section();
    // TASK-1522: commented [capture] intent-capture floor stub.
    let config_content = config_content + init_capture_config_section();
    // trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
    let config_content = config_content + &init_contained_config_section();
    // STORY-1467: repo-fact capabilities (class, CI) land in the scaffold
    // commit, so the end-of-init refresh leaves the tracked config clean.
    // trace:STORY-1467 | ai:claude
    let config_content = crate::project_capabilities::with_init_config_section(cwd, config_content);
    // trace:STORY-1741 | ai:claude
    aida_core::write_config_atomic(&aida_dir.join("config.toml"), &config_content)?;
    println!(
        "  {} {}",
        "Done".green(),
        ".aida/config.toml".white().bold()
    );
    // STORY-511: surface the auto-detected forge (EPIC-35 init UX).
    {
        let (_, msg) = forge::init_forge_detection_message(cwd);
        println!("  {} {}", "Done".green(), msg);
    }

    // Post-clone attach preserves an existing plan archive, but does not
    // create one until a plan-writing command needs it; the minimal
    // footprint (STORY-830) never touches docs/ at all.
    // trace:TASK-1193 | ai:codex
    let plans_dir = cwd.join("docs/plans");
    if footprint == crate::cli::InitFootprint::Full && plans_dir.exists() {
        ensure_plan_template_scaffold(&plans_dir, false)?;
    }

    // Run scaffolding (CLAUDE.md, .claude/, hooks, etc.)
    // Load the store via GitBackend just for scaffolding metadata.
    // trace:BUG-2017 | ai:codex — attach/migrate before any scaffold writer.
    let work_binding = aida_core::work_binding::bootstrap(&store_path)?;
    let backend = aida_core::GitBackend::new(&store_path)?;
    let store = backend.load()?;
    let storage_label = format!(
        "{}{}your specs live here (git-tracked, synced with your code)",
        worktree_dir.white().bold(),
        " ".repeat(20),
    );
    complete_init_scaffolding(
        cwd,
        &store,
        agent,
        with_mcp,
        no_skills,
        no_hooks,
        false, // force
        std::path::PathBuf::from(worktree_dir),
        &storage_label,
        verbose,
        footprint,
        // BUG-570: bootstrap-clone → suppress the scaffold commit by default.
        // Only `--commit` opts into a deliberate code-branch commit.
        // trace:BUG-570 | ai:claude
        if commit_scaffold {
            ScaffoldCommit::Commit
        } else {
            ScaffoldCommit::Suppress
        },
    )?;

    finish_clone_node_setup(&store_path, work_binding, node_name)
}

/// The node-identity tail of a clone bootstrap: a WORK binding needs no
/// node id; otherwise offer to acquire one and claim the first ID blocks.
/// Writes only the store, never the product tree.
// trace:EPIC-1-052 Phase 4 trace:STORY-1741 | ai:claude
fn finish_clone_node_setup(
    store_path: &std::path::Path,
    work_binding: Option<aida_core::work_binding::WorkBinding>,
    node_name: Option<&str>,
) -> Result<()> {
    use aida_core::git_ops;

    // trace:BUG-2017 | ai:codex
    if let Some(binding) = work_binding {
        println!(
            "Work node {} ready (node-local allocation).",
            binding.node_id
        );
        return Ok(());
    }

    // Prompt the user to acquire a node id. Auto-allocate happens inside
    // `aida node acquire` per Phase 3; we just wire up the same code path.
    println!();
    println!("{}", "Node identity setup".cyan().bold());
    println!("  This clone needs a unique node id to issue requirement IDs without colliding");
    // Without a person who sees the question, take its default.
    // trace:BUG-3029 | ai:claude
    let acquire_now = if init_can_ask() {
        println!("  with other clones. Acquire one now? (Recommended.)");
        prompt_yes_no("Acquire a node id for this clone? [Y/n] ", true)?
    } else {
        println!("  with other clones. Acquiring one now.");
        true
    };
    if !acquire_now {
        println!();
        println!(
            "  {} You can run {} later — until then, this clone will share node id 1's namespace.",
            "Note:".yellow().bold(),
            "aida node acquire".cyan()
        );
        return Ok(());
    }

    let hn = hostname();
    // Prefer email from `git config user.email`; fall back to user prefs.
    // trace:STORY-44 | ai:claude
    let prefs = aida_core::UserPreferences::load().unwrap_or_default();
    let email = git_ops::git_config_get("user.email")
        .ok()
        .or_else(|| prefs.email.clone());
    let requested_id: Option<String> = match prefs.preferred_node_id.as_deref() {
        Some(pref) => match git_ops::suggest_free_node_id(&store_path, pref) {
            Ok(git_ops::NodeIdProbe::Free) => Some(pref.to_string()),
            Ok(git_ops::NodeIdProbe::Taken { suggested }) => {
                // Leading newline because this often fires immediately after
                // the user types `y` to the "Acquire? [Y/n] " prompt — without
                // it the Note butts up against the prompt's trailing space.
                println!(
                    "\n  {} preferred node id '{}' is taken — using '{}' instead",
                    "Note:".dimmed(),
                    pref,
                    suggested
                );
                Some(suggested)
            }
            Err(_) => None,
        },
        None => None,
    };
    let id_label = match &requested_id {
        Some(id) => format!("id={}", id),
        None => "next available id".to_string(),
    };
    println!();
    println!(
        "Acquiring node ({}; hostname={}, email={})...",
        id_label,
        hn,
        email.as_deref().unwrap_or("-")
    );
    // STORY-652: owner $USER + friendly node name. trace:STORY-652
    let owner_user = current_user_id(None);
    let predicted_seq = requested_id.clone().unwrap_or_else(|| {
        aida_core::node::NodeRegistry::load(&store_path.join("registry").join("nodes.toml"))
            .map(|r| r.next_node_id())
            .unwrap_or_else(|_| "1".to_string())
    });
    let resolved_name = resolve_node_name(node_name, &hn, &owner_user, &predicted_seq)?;
    let default_name = aida_core::node::default_node_name(&hn, &owner_user, &predicted_seq);
    let identity = git_ops::NodeIdentity {
        name: if resolved_name == default_name {
            None
        } else {
            Some(resolved_name)
        },
        user: Some(owner_user.clone()),
    };
    let new_id = match git_ops::register_node_full_identity(
        &store_path,
        requested_id,
        1, // user_id placeholder — see Phase 1 commit message
        &hn,
        email.clone(),
        identity,
    ) {
        Ok(id) => {
            println!(
                "  {} Acquired node id {} for this clone.",
                "".green().bold(),
                id
            );
            id
        }
        // BUG-429: by here the store worktree is already attached + scaffolded
        // and the onboarding task is enqueued — only node-id acquisition
        // failed (transient registry contention, or an unreachable/rejecting
        // remote). Don't abort the whole clone-init as a hard error with a
        // bare "Error:" that reads as "nothing worked": the clone is usable
        // for reads right now, and only collision-free ID issuance for WRITES
        // needs the node id. Warn, point at the retry, and return Ok —
        // consistent with the auto-acquire path's soft-handling above.
        // trace:BUG-429 | ai:claude
        Err(e) => {
            eprintln!();
            eprintln!(
                "  {} Store attached, but node-id acquisition failed: {}",
                "Warning:".yellow().bold(),
                e
            );
            eprintln!(
                "  The clone is ready to read (list / show / findings / queue). Before issuing"
            );
            eprintln!(
                "  new IDs (`aida add`), run `{}` to claim a collision-free node id.",
                "aida node acquire".cyan()
            );
            eprintln!();
            eprintln!(
                "{} AIDA clone bootstrap complete (node-id pending).",
                "".green().bold()
            );
            return Ok(());
        }
    };

    // Auto-allocate initial blocks for the common types (Phase 3).
    // trace:FR-1-073 | ai:claude
    match auto_allocate_initial_blocks(&store_path, &new_id, &hn, email.as_deref()) {
        Ok(blocks) if !blocks.is_empty() => {
            println!(
                "  Auto-allocated {} block{}: {}",
                blocks.len(),
                if blocks.len() == 1 { "" } else { "s" },
                blocks.join(", ")
            );
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!(
                "  {} Could not auto-allocate initial blocks: {}. \
                 Run `aida db block claim --type <T> --size 100` per type to retry.",
                "Warning:".yellow().bold(),
                e
            );
        }
    }

    println!();
    println!("{} AIDA clone bootstrap complete.", "".green().bold());
    Ok(())
}

/// Initialize distributed mode using a sibling repo.
/// For multi-repo workspaces where multiple code repos share one store.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_init_distributed_sibling(
    registry_remote: Option<&str>,
    force: bool,
    attach: bool,
    store_path_arg: Option<&str>,
    no_skills: bool,
    agent: Option<&str>,
    with_mcp: bool,
    no_hooks: bool,
    verbose: bool,
    name: Option<&str>,
    footprint: Option<crate::cli::InitFootprint>,
    commit_scaffold: bool,
) -> Result<()> {
    use aida_core::git_ops;

    let cwd = std::env::current_dir()?;
    // Sibling init writes `.aida/config.toml` and scaffolding; an adopted
    // clone names a sibling plane in its adoption locator instead.
    // trace:STORY-1741 | ai:claude
    let flag = if store_path_arg.is_some() {
        "--store-path"
    } else {
        "--sibling"
    };
    refuse_init_mode_in_adopted_clone(&cwd, flag)?;
    let aida_dir = cwd.join(".aida");
    let footprint = resolve_init_footprint(&cwd, footprint)?;
    // BUG-608/STORY-676: the store is a separate repo at an explicit relative (or
    // absolute) path. `--sibling` defaults it to `../aida-store` — a TRUE SIBLING
    // of the code repo (not nested: a nested store can't be reached by a second
    // repo). `store_rel` is what lands in config.toml (resolved relative to the
    // project root, == cwd here); `store_dir` is its absolute form for git ops.
    // trace:BUG-608 trace:STORY-676 | ai:claude
    let store_rel = store_path_arg.unwrap_or("../aida-store");
    let store_dir = {
        let p = std::path::Path::new(store_rel);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };

    // Check if already initialized. Sibling mode writes `.aida/config.toml`;
    // it has never created `.aida/node.toml`, so checking the latter sent a
    // normal re-init into the populated-store refusal before the Codex hook
    // repair could run. trace:BUG-1587 | ai:codex
    if sibling_init_marker_exists(&cwd) && !force {
        maybe_repair_codex_hooks_on_reinit(&cwd, agent, no_hooks)?;
        // trace:BUG-3113 | ai:codex
        crate::gitignore_entries::hint_missing_rule(&cwd);
        eprintln!(
            "{} AIDA distributed mode is already initialized (.aida/config.toml exists).",
            "!".yellow()
        );
        eprintln!("  Use {} to reinitialize.", "--force".bold());
        eprintln!("  To refresh just the scaffolding (CLAUDE.md, .claude/skills/, hooks),");
        eprintln!("  use `aida scaffold apply --force` instead — preserves your store.");
        return Ok(());
    }

    // --force on a populated store would silently wipe N requirements. Same
    // guard as the worktree path: count + require typed confirmation.
    if force {
        if let Some(count) = count_requirements_in_store(&store_dir) {
            if count > 0 && !confirm_destructive_reset(count, &store_dir)? {
                return Ok(());
            }
        }
    }

    // BUG-610 / STORY-674: decide create-vs-attach-vs-refuse for an existing
    // populated store. The fresh-init path below re-seeds META and
    // `backend.save()`s a new store, which DELETES whatever was there (silent
    // data loss, verified: a second repo's init wiped the first's spec).
    //   --force   → deliberate wipe (guarded above)
    //   --attach  → JOIN the existing shared store (multi-repo): config + cache
    //               only, store untouched. The shared dispenser serializes id
    //               allocation across repos, so no separate node id is needed.
    //   neither   → refuse rather than destroy.
    // trace:BUG-610 trace:STORY-674 | ai:claude
    let existing_count = count_requirements_in_store(&store_dir).unwrap_or(0);
    let mut force = force;
    let mut attaching = attach && existing_count > 0 && !force;
    if existing_count > 0 && !force && !attach {
        let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if interactive {
            // STORY-675: a store already exists at the target path — instead of a
            // flat refusal, OFFER to join it (the multi-repo case is the common
            // one). Join routes through the STORY-674 attach path; "create new"
            // requires the same typed confirmation as --force. trace:STORY-675
            eprintln!(
                "{} A store already exists at {} with {} requirement(s).",
                "!".yellow(),
                store_dir.display(),
                existing_count
            );
            eprintln!("  Almost certainly a shared store another repo created. What now?");
            eprintln!(
                "  {} [{}] Join it — attach this repo to the existing store (recommended)",
                crate::glyph(crate::glyphs::Glyph::Bullet),
                "j".green().bold()
            );
            eprintln!(
                "  {} [{}] Create new — WIPE and re-initialize ({} requirement(s) lost)",
                crate::glyph(crate::glyphs::Glyph::Bullet),
                "c".red().bold(),
                existing_count
            );
            eprintln!(
                "  {} [{}] Abort (default)",
                crate::glyph(crate::glyphs::Glyph::Bullet),
                "a".bold()
            );
            eprint!("  Choose [j/c/a]: ");
            use std::io::Write;
            let _ = std::io::stderr().flush();
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            match input.trim().to_lowercase().as_str() {
                "j" | "join" => attaching = true,
                "c" | "create" | "new" => {
                    if !confirm_destructive_reset(existing_count, &store_dir)? {
                        return Ok(());
                    }
                    force = true;
                }
                _ => {
                    eprintln!("Aborted.");
                    return Ok(());
                }
            }
        } else {
            // Non-TTY: never silently overwrite. Refuse with the actionable
            // flags (BUG-610) and abort (non-zero exit, no post-setup).
            eprintln!(
                "{} A store already exists at {} with {} requirement(s).",
                "!".yellow(),
                store_dir.display(),
                existing_count
            );
            eprintln!("  Re-initializing would DELETE them — this is almost certainly a shared");
            eprintln!("  sibling store another repo created. Refusing to overwrite it.");
            eprintln!(
                "  {} To ATTACH this repo to the existing store (multi-repo): re-run with {}.",
                crate::glyph(crate::glyphs::Glyph::Bullet),
                "--attach".bold()
            );
            eprintln!(
                "  {} To WIPE and re-initialize the store: re-run with {}.",
                crate::glyph(crate::glyphs::Glyph::Bullet),
                "--force".bold()
            );
            anyhow::bail!(
                "refused to re-initialize the existing store at {} (pass --attach to join, or --force to wipe)",
                store_dir.display()
            );
        }
    }

    if attaching {
        println!(
            "{}",
            format!("Attaching to existing store at {} ...", store_dir.display()).bold()
        );
        println!();
    } else {
        println!("{}", "Initializing AIDA in distributed mode...".bold());
        println!();

        // Create the local git-backed store directory
        if !store_dir.exists() {
            std::fs::create_dir_all(&store_dir)?;
        }

        // Initialize git repo if not already
        if !git_ops::is_git_repo(&store_dir) {
            git_ops::init(&store_dir)?;
            println!(
                "  {} git repository in {}",
                "Created".green(),
                format!("{store_rel}/").white().bold()
            );
        }
    }

    // STORY-674: attach must NOT touch the shared store. It builds only a
    // minimal in-memory store (project name → scaffolding/CLAUDE.md title) and
    // skips the whole store-write path (configure/remote/seed/save/commit/
    // register). Create builds+seeds+saves a fresh store. Both yield `store`
    // for the shared scaffolding below. trace:STORY-674 | ai:claude
    let store = if attaching {
        // trace:BUG-2017 | ai:codex — clone-local runtime binding only; no shared object write.
        aida_core::work_binding::bootstrap(&store_dir)?;
        let mut s = aida_core::models::RequirementsStore::new();
        let pn = name.map(|s| s.to_string()).or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
        });
        if let Some(pn) = pn {
            if !pn.is_empty() {
                s.name = pn.clone();
                s.title = pn;
            }
        }
        s
    } else {
        // Configure git user from global git config or defaults
        let git_name =
            git_ops::git_config_get("user.name").unwrap_or_else(|_| "AIDA User".to_string());
        let git_email =
            git_ops::git_config_get("user.email").unwrap_or_else(|_| "aida@localhost".to_string());
        git_ops::configure_user(&store_dir, &git_name, &git_email)?;

        // Add remote if specified
        if let Some(remote) = registry_remote {
            // Check if remote already exists
            let has_remote = aida_core::git_ops::host_git_command(&store_dir)
                .args(["remote", "get-url", "origin"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);

            if !has_remote {
                aida_core::git_ops::host_git_command(&store_dir)
                    .args(["remote", "add", "origin", remote])
                    .output()?;
                println!("  {} remote: {}", "Added".green(), remote.white().bold());
            }
        }

        // Initialize the git backend (creates objects/ and metadata.yaml)
        // trace:BUG-2017 | ai:codex — separate store Git identity exists now.
        aida_core::work_binding::bootstrap(&store_dir)?;
        let backend = aida_core::GitBackend::new(&store_dir)?;
        let mut store = backend.load()?;
        // Project name from --name or cwd basename. trace:BUG-25 | ai:claude
        let project_name = name
            .map(|s| s.to_string())
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            })
            .unwrap_or_default();
        if !project_name.is_empty() {
            store.name = project_name.clone();
            store.title = project_name;
        }
        seed_meta_requirements(&mut store)?;
        backend.save(&store)?;
        println!(
            "  {} {}",
            "Created".green(),
            format!("{store_rel}/metadata.yaml").white().bold()
        );
        println!(
            "  {} {}",
            "Created".green(),
            format!("{store_rel}/objects/").white().bold()
        );

        // trace:TASK-1981 | ai:codex — stage, commit and capture one locked snapshot.
        let (branch, initial_sha) = commit_initial_store(&store_dir)?;

        // If we have a remote, push the initial commit and register the node.
        if registry_remote.is_some() {
            match publish_initial_store_snapshot(&store_dir, &branch, &initial_sha)? {
                InitialStorePublication::Pushed => {
                    println!("  {} initial commit to remote", "Pushed".green())
                }
                InitialStorePublication::Rebased => {
                    println!("  {} with remote and pushed", "Synced".green())
                }
                InitialStorePublication::Deferred(e) => {
                    eprintln!("  {} Failed to push to remote: {}", "Warning:".yellow(), e);
                    eprintln!(
                        "  You can push later with: cd {} && git push -u origin {}",
                        store_rel, branch
                    );
                }
            }

            // WORK bootstrap already bound an opaque node without global claims.
            // trace:BUG-2017 | ai:codex
            if aida_core::allocation_authority::resolve(&store_dir)?.authoritative {
                // Register this node
                let hostname = hostname::get()
                    .map(|h| h.to_string_lossy().to_string())
                    .unwrap_or_else(|_| "unknown".to_string());

                match git_ops::register_node(&store_dir, 1, &hostname) {
                    Ok(node_id) => {
                        println!(
                            "  {} node {} ({})",
                            "Registered".green(),
                            node_id.to_string().white().bold(),
                            hostname
                        );
                    }
                    Err(e) => {
                        eprintln!("  {} Node registration failed: {}", "Warning:".yellow(), e);
                        eprintln!("  You can register later when the remote is available.");
                    }
                }
            }
        } else {
            println!();
            println!("  {} No --registry-remote specified.", "Note:".yellow());
            println!("  The store is local-only until you add a remote:");
            println!("    cd {store_rel} && git remote add origin <url>");
            println!("    aida init --distributed --registry-remote <url>");
        }
        store
    };

    // Keep project runtime state out of the code repo for sibling stores too.
    // The sibling store itself usually lives outside this repo, but the
    // standard AIDA deny block is still the tracked project footprint.
    // trace:STORY-830 | ai:codex
    add_aida_gitignore_entries(&cwd, ".aida-store")?;

    // Create .aida/ config in the project root (not the store)
    std::fs::create_dir_all(&aida_dir)?;
    // trace:BUG-1649 | ai:claude
    let config_content = sibling_store_config_head(store_rel)
        + "[store.sync]\n\
         # Auto-push store commits after local writes. Values: manual,\n\
         # session-end, per-write, periodic. `periodic` is reserved until\n\
         # aida-worker (EPIC-30) ships.\n\
         auto_push = \"manual\"\n\
         \n\
         # trace:EPIC-1-052 Phase 2 | ai:claude\n\
         # How `aida add` chooses between agreed-id blocks and node-aware ids:\n\
         #   node-aware-only      — never use blocks; always FR-<NODE>-<SEQ>\n\
         #   blocks-then-fallback — try block first; fall through silently (default)\n\
         #   blocks-only          — error if no block is allocated for the type\n\
         [id_format]\n\
         policy = \"blocks-then-fallback\"\n\
         \n\
         # trace:TASK-281 | ai:claude\n\
         # Auto-claim a fresh block when aggregate remaining IDs drop below\n\
         # threshold. On by default (threshold 20, size 100). Opt out with:\n\
         #   [block_allocation]\n\
         #   auto_claim = false\n\
         # Per-type override (e.g. larger BUG blocks):\n\
         #   [block_allocation.bug]\n\
         #   auto_claim_threshold = 50\n\
         #   auto_claim_size = 200\n";
    // TASK-304: scaffold the [ultraplan] cadence block (mode = on-demand).
    let config_content = config_content.to_string() + init_ultraplan_config_section();
    // Commented [intake] example block (defaults are safe; discoverability only).
    // trace:TASK-760 | ai:claude
    let config_content = config_content + init_intake_config_section();
    // Commented [autopilot] authority-map block — the bounded-authority envelope
    // that composes with the [intake] policy above. trace:TASK-1021 | ai:claude
    let config_content = config_content + init_autopilot_config_section();
    // BUG-899: default-on recursive submodule initialization for AIDA-created worktrees.
    let config_content = config_content + init_worktree_config_section();
    // STORY-714/TASK-985: warm-pool ON by default (escape hatches documented).
    let config_content = config_content + init_worktree_pool_config_section();
    // STORY-1047: discoverable native maintenance scheduler examples, all
    // disabled/commented so fresh projects stay silent.
    let config_content = config_content + init_schedule_config_section();
    // STORY-760: commented [store.sync] mirror_remotes fan-out stub.
    let config_content = config_content + init_store_mirror_config_section();
    // TASK-1522: commented [capture] intent-capture floor stub.
    let config_content = config_content + init_capture_config_section();
    // trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
    let config_content = config_content + &init_contained_config_section();
    // STORY-1467: repo-fact capabilities (class, CI) land in the scaffold
    // commit, so the end-of-init refresh leaves the tracked config clean.
    // trace:STORY-1467 | ai:claude
    let config_content =
        crate::project_capabilities::with_init_config_section(&cwd, config_content);
    // trace:STORY-1741 | ai:claude
    aida_core::write_config_atomic(&aida_dir.join("config.toml"), &config_content)?;

    // Fresh init leaves docs/plans/ to the first plan-writing surface
    // (TASK-1193); an existing plan archive may still gain a missing
    // template (skip-if-exists, never overwrites), and the minimal
    // footprint (STORY-830) never touches docs/ at all.
    // trace:TASK-1193 | ai:codex
    let plans_dir = cwd.join("docs/plans");
    if footprint == crate::cli::InitFootprint::Full && plans_dir.exists() {
        ensure_plan_template_scaffold(&plans_dir, force)?;
    }

    // Run the shared workflow scaffolding (skills, hooks, mcp, codex).
    let storage_label = format!(
        "{}{}Git-canonical store (separate store repo at {})",
        format!("{store_rel}/").white().bold(),
        " ".repeat(20),
        store_rel
    );
    complete_init_scaffolding(
        &cwd,
        &store,
        agent,
        with_mcp,
        no_skills,
        no_hooks,
        force,
        std::path::PathBuf::from(store_rel),
        &storage_label,
        verbose,
        footprint,
        // Genuinely-new sibling first-init: commit only when asked.
        // trace:BUG-570 trace:TASK-3952 | ai:claude
        ScaffoldCommit::from_flag(commit_scaffold),
    )?;

    println!();
    if attaching {
        // trace:STORY-674 | ai:claude
        println!(
            "  {} Attached to existing store at {} ({} requirement(s)). Run {} to see them.",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            store_dir.display(),
            existing_count,
            "aida list".cyan()
        );
    } else {
        println!("  {}:", "Push code + store together".bold());
        println!(
            "    {}                        push your branch and the orphan store in one go",
            "aida push".cyan()
        );
    }
    println!();

    Ok(())
}

// trace:TASK-1981 | ai:codex
fn commit_initial_store(store_dir: &std::path::Path) -> Result<(String, String)> {
    use aida_core::git_ops;
    aida_core::db::with_store_write_lock(store_dir, || {
        // Resolve the publish target before committing, so a detached store
        // fails closed with nothing written. trace:TASK-1981 | ai:claude
        let branch = git_ops::attached_branch(store_dir)?;
        git_ops::add(store_dir, &["metadata.yaml"])?;
        std::fs::create_dir_all(store_dir.join("objects"))?;
        // Create a .gitkeep so objects/ is tracked
        std::fs::write(store_dir.join("objects/.gitkeep"), "")?;
        git_ops::add(store_dir, &["objects/.gitkeep"])?;

        // Create .gitignore for node-local files.
        // The staging-file ignores come from `fs_atomic`, which owns the
        // staging name, so a lock-free `git add -A .` (db sync, auto-push) can
        // never stage one. They live in the STORE's tracked `.gitignore`, never
        // the project's `info/exclude`: a store attached as a linked worktree
        // shares the project's exclude file, so an ignore written there would
        // hide the user's own files too. Existing stores are TASK-1547.
        // trace:BUG-1677 | ai:claude
        let gitignore_content = format!(
            "# Node-local state (not shared)\n.aida/\n*.lock\n{}",
            aida_core::fs_atomic::store_staging_ignore_block()
        );
        std::fs::write(store_dir.join(".gitignore"), &gitignore_content)?;
        git_ops::add(store_dir, &[".gitignore"])?;

        git_ops::commit(store_dir, "chore: initialize AIDA distributed store")?;

        Ok((branch, git_ops::head_sha(store_dir)?))
    })
}

// An initial remote failure retains init's offline warning path. Once a
// rejected publication starts a rebase, every retry failure propagates.
// trace:TASK-1981 | ai:codex
enum InitialStorePublication {
    Pushed,
    Rebased,
    Deferred(anyhow::Error),
}

// Capture each snapshot
// under the lock; publish after unlocking so hooks/network never hold it.
// trace:TASK-1981 | ai:codex
fn rebase_initial_store_snapshot(store: &std::path::Path, branch: &str) -> Result<String> {
    aida_core::db::with_store_write_lock(store, || {
        // trace:BUG-2490 | ai:codex — preserve pending changes during publication retry.
        aida_core::git_ops::pull_rebase_store_retry(store, "origin", branch)?;
        aida_core::git_ops::head_sha(store)
    })
}

// trace:TASK-1981 | ai:codex
fn publish_initial_store_snapshot(
    store_dir: &std::path::Path,
    branch: &str,
    sha: &str,
) -> Result<InitialStorePublication> {
    use aida_core::git_ops::{self, PushFailure, PushOutcome};
    let initial = match git_ops::push_exact_outcome(store_dir, "origin", sha, branch) {
        Ok(outcome) => outcome,
        Err(e) if git_ops::is_sync_refusal(&e) => return Err(e),
        Err(e) => return Ok(InitialStorePublication::Deferred(e)),
    };
    match initial {
        PushOutcome::Pushed => Ok(InitialStorePublication::Pushed),
        PushOutcome::Failed {
            kind: PushFailure::NonFastForward,
            ..
        } => {
            let retry_sha = rebase_initial_store_snapshot(store_dir, branch)?;
            match git_ops::push_exact_outcome(store_dir, "origin", &retry_sha, branch)? {
                PushOutcome::Pushed => Ok(InitialStorePublication::Rebased),
                PushOutcome::Failed { kind, stderr } => {
                    anyhow::bail!("initial store push failed after rebase ({kind:?}): {stderr}")
                }
            }
        }
        PushOutcome::Failed { kind, stderr } => Ok(InitialStorePublication::Deferred(
            anyhow::anyhow!("initial store push failed ({kind:?}): {stderr}"),
        )),
    }
}

fn sibling_init_marker_exists(project_root: &std::path::Path) -> bool {
    project_root.join(".aida/config.toml").is_file()
}

#[cfg(test)]
#[path = "tests/init_cmd_task_1503_memory_lane_manifest_tests_inline_tests.rs"]
mod task_1503_memory_lane_manifest_tests;

// trace:BUG-1649 | ai:claude
#[cfg(test)]
#[path = "tests/init_cmd_bug_1649_init_config_toml_tests_inline_tests.rs"]
mod bug_1649_init_config_toml_tests;

// trace:BUG-1645 | ai:claude
#[cfg(all(test, unix))]
#[path = "tests/init_cmd_bug_1645_agents_md_link_tests_inline_tests.rs"]
mod bug_1645_agents_md_link_tests;

#[cfg(test)]
#[path = "tests/init_cmd_bug_1653_memory_lane_header_tests_inline_tests.rs"]
mod bug_1653_memory_lane_header_tests;

#[cfg(test)]
#[path = "tests/init_cmd_init_roster_tests_inline_tests.rs"]
mod init_roster_tests;

#[cfg(test)]
#[path = "tests/init_cmd_story_1674_minimal_cache_tests_inline_tests.rs"]
mod story_1674_minimal_cache_tests;

/// Initialize AIDA in the current project
#[derive(clap::Parser, Debug)]
#[clap(name = "init")]
#[clap(group(
    clap::ArgGroup::new("init_remote")
        .args(["github", "remote", "forge"])
        .multiple(false)
))]
#[clap(group(
    clap::ArgGroup::new("init_visibility_target")
        .args(["github", "forge", "gitlab"])
        .multiple(true)
))]
pub(crate) struct InitArgs {
    /// Skip generating agent skills and commands (.claude/* and .agents/skills/aida-*)
    // trace:TASK-457 | ai:claude
    #[clap(long)]
    pub no_skills: bool,

    /// Opt into scaffolding AIDA MCP registrations for Claude/Codex.
    ///
    /// The token-efficient CLI/TOON surface is the default for
    /// CLI-capable agents; MCP remains available as the typed surface for
    /// MCP-native clients and explicit opt-ins.
    // trace:STORY-1129 | ai:codex
    #[clap(long)]
    pub with_mcp: bool,

    /// Agent profiles to scaffold — a STRICT allow-list: only the named
    /// agents' surfaces are written. Accepts `claude`, `codex`,
    /// `antigravity`, a comma-list (`claude,codex`), `both`
    /// (= claude,codex exactly — no antigravity), or `all` (every
    /// profile). Omit to use PATH detection.
    // trace:BUG-794 | ai:claude
    #[clap(long)]
    pub agent: Option<String>,

    /// Skip generating commit validation hooks
    #[clap(long)]
    pub no_hooks: bool,

    /// Skip machine-global post-init hooks from ~/.aida/init.d/*.sh.
    // trace:STORY-828 | ai:codex
    #[clap(long)]
    pub no_post_hooks: bool,

    /// Skip bootstrapping the default global role set (implementer, product,
    /// advisor, reviewer, integrator) into ~/.aida/roles/. By default
    /// `aida init` scaffolds them so a fresh machine is ready out of the box.
    // trace:TASK-638 TASK-1200 | ai:claude,codex
    #[clap(long)]
    pub no_roles: bool,

    /// Skip the first-machine-setup prompt for the agent permission
    /// posture (~/.aida/agents.toml). By default, the first `aida init` on
    /// a machine asks how `aida agent new` should handle permissions and
    /// records the choice globally. Non-interactive init never prompts.
    // trace:TASK-698 | ai:claude
    #[clap(long)]
    pub no_agent_config: bool,

    /// Skip the TTY offer to install the scheduler-tick crontab entry
    /// (`aida schedule tick`, every 15m). Without this flag, a TTY init
    /// still only offers — the default answer is no — and a
    /// non-interactive init never prompts or installs anything either
    /// way. Use this to suppress the offer itself, e.g. in a scripted
    /// session run at a TTY.
    // trace:STORY-1463 | ai:claude
    #[clap(long)]
    pub no_schedule: bool,

    /// Overwrite existing files if already initialized
    #[clap(long)]
    pub force: bool,

    /// Project footprint for git-canonical init. `minimal` writes only the
    /// store, .aida/config.toml, .aida/cache.db, and AIDA .gitignore block;
    /// `memory-lane` adds only reflex guidance plus aida-capture/aida-learn.
    // trace:STORY-830 | ai:codex
    // trace:STORY-1093 | ai:codex
    #[clap(long, value_enum, value_name = "full|minimal|memory-lane")]
    pub footprint: Option<crate::cli::InitFootprint>,

    /// Markdown-only first run: scaffold just a `specs/` folder + a runnable
    /// `aida why` demo — no orphan branch, cache, MCP, skills, or roles. The
    /// 60-second magic with zero machine; add full `aida init` later.
    // trace:STORY-757 | ai:claude
    #[clap(long)]
    pub minimal: bool,

    /// Bootstrap a BRAND-NEW project: create DIR, optionally scaffold it
    /// (--lang), git init + first commit, run the standard init inside it,
    /// then (with --github or --remote) create the remote and push the
    /// code branch and aida-store in the order that never leaves divergent
    /// history. Omit DIR to initialize in place, exactly as before.
    // trace:STORY-780 | ai:claude
    #[clap(value_name = "DIR")]
    pub dir: Option<String>,

    /// Language scaffold for a new DIR, delegated to the native tool:
    /// rust (cargo init), python (uv init), or node (npm init -y).
    // trace:STORY-780 | ai:claude
    #[clap(long, value_name = "LANG", requires = "dir")]
    pub lang: Option<String>,

    /// Create the GitHub repo for a new DIR (PRIVATE by default) and push
    /// both legs. Needs an authenticated `gh`.
    // trace:STORY-780 | ai:claude
    #[clap(long, requires = "dir")]
    pub github: bool,

    /// Make the --github repo public instead of private.
    // trace:STORY-780 | ai:claude
    // trace:STORY-823 | ai:codex
    #[clap(long, requires_all = ["dir", "init_visibility_target"])]
    pub public: bool,

    /// Bring-your-own remote URL for a new DIR: set origin and push both
    /// legs. Covers GitLab and any host with push-to-create.
    // trace:STORY-780 | ai:claude
    #[clap(long, value_name = "URL", requires = "dir")]
    pub remote: Option<String>,

    /// Use a named machine-global forge profile from ~/.aida/forges.toml.
    // trace:STORY-823 | ai:codex
    #[clap(long, value_name = "NAME", requires = "dir")]
    pub forge: Option<String>,

    /// Also create the project on this GitLab host and group
    /// (HOST or HOST/GROUP; PRIVATE unless --public) and publish both
    /// legs there. With --github it becomes a mirror hub; alone it is
    /// origin. When the group refuses push-to-create, the project is
    /// created through the GitLab API (needs a `glab` login for the
    /// host, else GITLAB_TOKEN).
    // trace:STORY-1656 | ai:claude
    #[clap(
        long,
        value_name = "HOST[/GROUP]",
        requires = "dir",
        conflicts_with = "remote"
    )]
    pub gitlab: Option<String>,

    /// Explicitly consent to enabling disabled GitLab project CI/CD.
    // trace:STORY-2701 | ai:codex
    #[clap(long, requires = "gitlab")]
    pub gitlab_enable_ci: bool,

    /// Runner tags for the generated GitLab pipeline (comma-separated).
    #[clap(long, requires = "gitlab", value_delimiter = ',')]
    pub gitlab_runner_tags: Vec<String>,

    /// (deprecated, accepted for backwards compat) Initialize in
    /// distributed mode. Distributed is now the default, so this
    /// flag is a no-op. Use `--centralized` to opt out.
    // trace:EPIC-1-001 | ai:claude
    // trace:TASK-487 | ai:claude
    #[clap(long, hide = true)]
    pub distributed: bool,

    /// Initialize in legacy centralized mode (SQLite-canonical, single
    /// requirements.db). Deprecated — git-canonical is now the default.
    #[clap(long)]
    pub centralized: bool,

    /// Use a sibling repo instead of an orphan branch for the store.
    /// Recommended for multi-repo workspaces where multiple code repos
    /// share one store. Implies distributed mode.
    #[clap(long)]
    pub sibling: bool,

    /// Attach this repo to an EXISTING sibling store (multi-repo) instead of
    /// creating a new one. Writes the local config + rebuilds the cache and
    /// never touches the store's contents — the shared dispenser serializes
    /// id allocation across repos, so no separate node id is needed.
    // trace:STORY-674 | ai:claude
    #[clap(long, visible_alias = "join")]
    pub attach: bool,

    /// Explicit store location for distributed mode — a separate store repo
    /// at PATH (relative to this repo, or absolute). Several code repos that
    /// point at the SAME path share one store. `--sibling` is sugar for
    /// `--store-path ../aida-store`. Combine with `--attach` to join an
    /// existing store at PATH.
    // trace:STORY-676 | ai:claude
    #[clap(long, value_name = "PATH")]
    pub store_path: Option<String>,

    /// Git remote URL for the shared aida registry (used with --sibling).
    /// Example: git@github.com:org/aida-registry.git
    #[clap(long)]
    pub registry_remote: Option<String>,

    /// Verbose output — list every file scaffolded. Default is a brief
    /// summary suitable for first-run UX.
    // trace:BUG-19 | ai:claude
    #[clap(long, short = 'v')]
    pub verbose: bool,

    /// Project name. Stored in the store's metadata and used as the
    /// title in scaffolded CLAUDE.md / `aida status` output. Defaults
    /// to the current working directory's basename when omitted, so a
    /// fresh init in `~/projects/tzconv/` lands `name = "tzconv"`.
    // trace:BUG-25 | ai:claude
    #[clap(long)]
    pub name: Option<String>,

    /// Also write the starter memory pack — generic AIDA-using
    /// discipline as Claude Code project memories. Opt-in; off by
    /// default so first-time projects start with an empty memory dir.
    // trace:STORY-255 | ai:claude
    #[clap(long)]
    pub with_memories: bool,

    /// Refresh every installed pack — starter memories, agent skills and
    /// commands, and the Codex custom prompts: overlay updated versions
    /// of the files you have not edited, leaving your own edits intact.
    /// Implies --with-memories. No --force needed, and nothing you wrote
    /// is overwritten.
    // trace:STORY-255 trace:TASK-1170 | ai:claude
    #[clap(long)]
    pub refresh: bool,

    /// Scope the starter memory pack to a subsystem. Memory files
    /// carrying a `subsystem:` frontmatter tag load only when their
    /// value matches; untagged memories are universal and always load.
    /// Omit to load the full pack.
    // trace:STORY-362 | ai:claude
    #[clap(long, value_name = "SUBSYSTEM")]
    pub focus: Option<String>,

    /// Run `git init` automatically when the current directory is not yet
    /// a git repository, instead of bailing. At a TTY this is offered
    /// interactively; in scripts pass this flag to opt into creating the
    /// repo (otherwise non-interactive init keeps the safe bail).
    // trace:STORY-552 | ai:claude
    #[clap(long)]
    pub git_init: bool,

    /// Commit the files init writes to your current branch, as
    /// "chore: scaffold AIDA". By default init lists what it wrote and leaves
    /// it uncommitted for you to review; at a terminal it asks first (default
    /// no). Scripts and CI that rely on init's commit must pass --commit.
    /// `--commit-scaffold` is the older spelling.
    // trace:BUG-570 trace:TASK-3952 | ai:claude
    #[clap(long = "commit", alias = "commit-scaffold")]
    pub commit_scaffold: bool,

    /// Friendly name for this node, recorded alongside the node id in the
    /// shared roster (`aida team`). Defaults to `<host>-<user>-<seq>` (e.g.
    /// `imac-joe-1`). At a TTY with no flag you are prompted with the
    /// default pre-filled; non-interactive init uses the default silently.
    // trace:STORY-652 | ai:claude
    #[clap(long, value_name = "NAME")]
    pub node_name: Option<String>,

    /// Zero-pad the number in new spec IDs to N digits (TASK-0001 with 4),
    /// for legacy and node-local IDs alike. IDs that differ only by leading
    /// zeros are the same ID, so changing this later renames nothing.
    /// Written to `[ids]` in .aida/config.toml.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
    #[clap(long, value_name = "N", value_parser = clap::value_parser!(u8).range(0..=12))]
    pub id_width: Option<u8>,

    /// Report the sandbox allowlist and permission entries init would set
    /// for each enabled agent (from `--agent` or PATH detection), using the
    /// forge hosts your git remotes name. Writes nothing unless you pass
    /// `--write` or confirm when asked.
    // trace:STORY-2838 | ai:claude
    #[clap(long)]
    pub report_allowlists: bool,

    /// With `--report-allowlists`, add the reported entries to each file
    /// after showing them. Additive: entries already there are kept, and a
    /// second run changes nothing. Without it, an interactive run asks first.
    // trace:STORY-2838 | ai:claude
    #[clap(long, requires = "report_allowlists")]
    pub write: bool,
}

/// Record `[ids] seq_width` and/or `node_seq_width` in
/// `<root>/.aida/config.toml` (`aida init --id-width N` sets both, `aida
/// config digits N` the legacy one), keeping the rest of the file (comments
/// included) intact. `None` leaves that key as it is.
// trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
pub(crate) fn write_ids_widths(
    root: &std::path::Path,
    seq_width: Option<u8>,
    node_seq_width: Option<u8>,
) -> anyhow::Result<()> {
    let path = root.join(".aida/config.toml");
    let body = std::fs::read_to_string(&path).unwrap_or_default();
    let mut doc = body
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| anyhow::anyhow!("{} is malformed: {e}", path.display()))?;
    if !doc.contains_table("ids") {
        doc["ids"] = toml_edit::table();
    }
    if let Some(width) = seq_width {
        doc["ids"]["seq_width"] = toml_edit::value(i64::from(width));
    }
    if let Some(width) = node_seq_width {
        doc["ids"]["node_seq_width"] = toml_edit::value(i64::from(width));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, doc.to_string())?;
    Ok(())
}

// Handle init before path resolution (no DB exists yet)
fn run_init(matches: &clap::ArgMatches, ctx: &crate::cmdkit::DispatchCtx) -> anyhow::Result<()> {
    let args = <InitArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let InitArgs {
        no_skills,
        with_mcp,
        agent,
        no_hooks,
        no_post_hooks,
        no_roles,
        no_agent_config,
        no_schedule,
        force,
        footprint,
        distributed: _,
        centralized,
        sibling,
        attach,
        store_path,
        registry_remote,
        verbose,
        name,
        with_memories,
        refresh,
        focus,
        git_init,
        commit_scaffold,
        node_name,
        minimal,
        dir,
        lang,
        github,
        public,
        remote,
        forge,
        gitlab,
        gitlab_enable_ci,
        gitlab_runner_tags,
        id_width,
        report_allowlists,
        write,
    } = &args;
    // Read-only report; short-circuits before any init path writes.
    // trace:STORY-2838 | ai:claude
    if *report_allowlists {
        let json = ctx.globals.and_then(|g| g.format) == Some(crate::cmdkit::OutputFormat::Json);
        // `aida init DIR` reports on DIR (not yet created → no remotes).
        let root = match dir {
            Some(d) => std::path::PathBuf::from(d),
            None => std::env::current_dir()?,
        };
        return init_allowlist_report::run_report_allowlists(&root, agent.as_deref(), json, *write);
    }
    // STORY-757: the markdown-only first run — scaffold just a `specs/`
    // folder + a runnable `aida why` demo, none of the orphan-branch / cache
    // / MCP / skills / roles machine. Proves the 60-second magic needs no
    // setup. Short-circuits before every heavy init path. trace:STORY-757
    if *minimal {
        refuse_init_mode_in_adopted_clone(&std::env::current_dir()?, "--minimal")?;
        handle_init_minimal(*force)?;
        return Ok(());
    }
    // trace:BUG-3146 | ai:codex
    let root = std::path::Path::new(dir.as_deref().unwrap_or("."));
    for path in [".gitignore", ".aida/.gitignore"] {
        if let Ok(metadata) = root.join(path).metadata() {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let kind = metadata.file_type();
            // Agent sandboxes put the null device where an ignore file is
            // missing; it reads as empty at once, for aida and for git.
            let null = || std::fs::metadata("/dev/null").is_ok_and(|n| n.rdev() == metadata.rdev());
            if kind.is_file() || kind.is_dir() || (kind.is_char_device() && null()) {
                continue;
            }
            let description = if kind.is_fifo() {
                "a pipe"
            } else if kind.is_socket() {
                "a socket"
            } else {
                "a device"
            };
            anyhow::bail!(
                "{path} is {description}, not a file. aida init and git both read it. Nothing was changed."
            );
        }
    }
    // STORY-780: `aida init <DIR>` bootstraps a brand-new project. The
    // pre-steps (mkdir → native-tool scaffold → git init → first commit)
    // run from the caller's cwd, then cwd moves INTO the new dir so the
    // entire standard init below runs there unchanged; the remote/push
    // post-steps run at the end of this block, after the store branch
    // exists. trace:STORY-780 | ai:claude
    let bootstrap: Option<init_bootstrap::BootstrapPlan> = match dir {
        Some(d) => {
            let mut plan = init_bootstrap::BootstrapPlan {
                dir: std::path::PathBuf::from(d),
                lang: lang
                    .as_deref()
                    .map(init_bootstrap::Lang::parse)
                    .transpose()?,
                github: *github,
                public: *public,
                remote: remote.clone(),
                forge: forge.clone(),
                github_repo: None,
                gitlab_enable_ci: *gitlab_enable_ci,
                gitlab_runner_tags: gitlab_runner_tags.clone(),
                // trace:STORY-1656 | ai:claude
                gitlab: gitlab
                    .as_deref()
                    .map(gitlab_project_create::GitLabHub::parse)
                    .transpose()?,
            };
            init_bootstrap::resolve_forge_profile(&mut plan)?;
            init_bootstrap::preflight(&plan)?;
            init_bootstrap::create_and_scaffold(&plan)?;
            std::env::set_current_dir(&plan.dir)
                .with_context(|| format!("could not enter {}", plan.dir.display()))?;
            Some(plan)
        }
        None => None,
    };
    // Resolve the interactive choice once, then pass that exact allow-list to
    // storage/scaffolding and the native-consent gate. Saved enabled settings
    // and the default launch vendor must not replace the operator's choice.
    // trace:BUG-2513 | ai:codex
    let init_root = std::env::current_dir()?;
    // Adoption owns its setup choices, including before the first projection.
    // Route it before either local prompt or any local/global scaffolding.
    // trace:BUG-2513 | ai:codex
    if adopted_init_route(&init_root)? {
        if *centralized {
            refuse_init_mode_in_adopted_clone(&init_root, "--centralized")?;
        }
        if *sibling || store_path.is_some() {
            refuse_init_mode_in_adopted_clone(&init_root, "--sibling/--store-path")?;
        }
        self::handle_init_distributed_worktree(
            *force,
            *no_skills,
            agent.as_deref(),
            *with_mcp,
            *no_hooks,
            *verbose,
            name.as_deref(),
            *git_init,
            *commit_scaffold,
            node_name.as_deref(),
            *footprint,
        )?;
        print_gate_branch_note(&init_root);
        return Ok(());
    }
    let init_footprint = self::resolve_init_footprint(&init_root, *footprint)?;
    let init_selection = if init_footprint == cli::InitFootprint::Full {
        Some(resolve_init_agent_selection_for_root(
            &init_root,
            agent.as_deref(),
            VERSION_PROBE_TIMEOUT,
        )?)
    } else {
        None
    };
    // Ordinary re-init can commit an explicitly accepted policy. Clone bootstrap
    // still follows its scaffold commit decision. trace:BUG-2752 | ai:codex
    let mut initialized = false;
    // Centralized and sibling re-init also return before full setup. trace:BUG-3124 | ai:codex
    let existing = !*force
        && if *centralized {
            init_root.join("requirements.db").exists()
        } else {
            (*sibling || store_path.is_some()) && sibling_init_marker_exists(&init_root)
        };
    let resolved_agent = init_selection.map(|selection| selection.names().join(","));
    let agent = resolved_agent.as_deref().or(agent.as_deref());
    // Default: distributed (git-canonical) mode per EPIC-1-001.
    // --sibling implies distributed-sibling. --centralized opts into
    // the deprecated SQLite-canonical path.
    // trace:EPIC-1-001 | ai:claude
    if *centralized {
        refuse_init_mode_in_adopted_clone(&std::env::current_dir()?, "--centralized")?;
        self::handle_init_command(
            *no_skills,
            agent.as_deref(),
            *with_mcp,
            *no_hooks,
            *force,
            *verbose,
            name.as_deref(),
            Some(init_footprint),
            *commit_scaffold,
        )?;
    } else if *sibling || store_path.is_some() {
        // STORY-676: --store-path implies the sibling storage model at an
        // explicit path; --sibling is sugar for --store-path ../aida-store.
        self::handle_init_distributed_sibling(
            registry_remote.as_deref(),
            *force,
            *attach,
            store_path.as_deref(),
            *no_skills,
            agent.as_deref(),
            *with_mcp,
            *no_hooks,
            *verbose,
            name.as_deref(),
            Some(init_footprint),
            *commit_scaffold,
        )?;
    } else {
        initialized = self::handle_init_distributed_worktree(
            *force,
            *no_skills,
            agent.as_deref(),
            *with_mcp,
            *no_hooks,
            *verbose,
            name.as_deref(),
            *git_init,
            *commit_scaffold,
            node_name.as_deref(),
            Some(init_footprint),
        )?;
    }
    // Ordinary re-init bypasses complete_init_scaffolding. trace:BUG-3124 | ai:codex
    let reinit = initialized || existing;
    if reinit
        && !*refresh
        && init_footprint == cli::InitFootprint::Full
        && !scaffold_refresh::is_memory_lane(&init_root)
    {
        let _ = ensure_discipline_pack_scaffold(&init_root, false);
    }
    // Settle an explicit native opt-in while the scaffold commit is still
    // clean, before unrelated setup prompts can edit the same config.
    // trace:BUG-2752 | ai:codex
    if !*no_agent_config
        && init_selection.is_some_and(|selection| selection.codex)
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
    {
        if let Err(error) = config_cmd::setup_init_native_policy(&init_root, initialized) {
            eprintln!("  Native sandbox opt-in skipped: {error}");
        }
    }
    // TASK-638: bootstrap the default GLOBAL role set so a fresh machine is
    // ready out of the box — consistent with how init already scaffolds
    // skills / hooks / discipline-pack. Idempotent + non-destructive
    // (existing roles preserved). The write lands in GLOBAL ~/.aida/roles/
    // from a project-scoped command, so report it explicitly. Non-fatal:
    // a hiccup writing global state must not abort an otherwise-successful
    // init. trace:TASK-638 | ai:claude
    // A projected (adopted) clone was never asked the Setup style question;
    // don't ask it here either. trace:TASK-b6b1278890774ef993d2ebc327862470-036 | ai:claude
    if !*no_roles && init_footprint == cli::InitFootprint::Full {
        // TASK-3961: the role set installs quietly; `--verbose` reports it.
        // trace:TASK-3961 | ai:claude
        match scaffold_starter_roles(&statusline_project_root()) {
            Ok(_) if !*verbose => {}
            Ok((created, skipped)) => {
                println!(
                    "  {} global roles installed: implementer, product, advisor, reviewer, integrator",
                    crate::glyph(crate::glyphs::Glyph::Check).green()
                );
                if created.is_empty() {
                    println!(
                        "  {} starter global roles already present at ~/.aida/roles/ ({} role(s))",
                        "Note:".dimmed(),
                        skipped.len()
                    );
                } else {
                    println!(
                        "  {} scaffolded {} starter global role(s) at ~/.aida/roles/: {}",
                        "+".green(),
                        created.len(),
                        created.join(", ")
                    );
                }
            }
            Err(e) => {
                eprintln!("  {} starter roles skipped: {}", "Note:".dimmed(), e);
            }
        }
    }
    // TASK-698 / TASK-1233: first-machine setup plus existing-project
    // posture repair. The first-machine prompt writes GLOBAL ~/.aida/ and,
    // for contained, the matching ~/.codex/config.toml sandbox table. A
    // re-init over existing config never re-prompts unless the read-only
    // posture report already flags an incoherent state, and even then only
    // at a TTY. Non-interactive / --no-agent-config init writes nothing.
    // trace:TASK-698 trace:TASK-1233 | ai:codex
    if !*no_agent_config && init_footprint == cli::InitFootprint::Full {
        if let Err(e) = maybe_prompt_agent_posture() {
            eprintln!(
                "  {} agent permission posture skipped: {}",
                "Note:".dimmed(),
                e
            );
        }
        if let Err(e) = config_cmd::maybe_offer_permission_posture_fix(
            &statusline_project_root(),
            init_selection.is_none_or(|selection| selection.codex),
        ) {
            eprintln!(
                "  {} agent permission posture check skipped: {}",
                "Note:".dimmed(),
                e
            );
        }
        if let Err(e) = maybe_prompt_confirm_bypass() {
            eprintln!(
                "  {} bypass confirmation setting skipped: {}",
                "Note:".dimmed(),
                e
            );
        }
    }
    // trace:TASK-3961 | ai:claude — a setting the user never chose: verbose only.
    if *verbose && init_footprint == cli::InitFootprint::Full {
        let setting = bypass_confirm::load(&statusline_project_root());
        println!(
            "  Agent bypass confirmation: {} ({})",
            if setting.on { "on" } else { "off" },
            setting.source
        );
    }
    // STORY-1463: a registered `[schedule]` job only ever runs when
    // something invokes `aida schedule tick`; nothing does that by
    // default. At a TTY, offer to install the crontab entry that drives
    // it (default: no — writing to the operator's crontab is a real
    // side effect). Non-interactive init and --no-schedule never prompt
    // and never install anything. trace:STORY-1463 | ai:claude
    if !*no_schedule && init_footprint == cli::InitFootprint::Full {
        maintenance_schedule::maybe_offer_tick_install(&statusline_project_root());
    }
    // STORY-831: minimal-footprint projects intentionally do not commit
    // agent instruction files, so the machine-global awareness snippet is
    // the path that lets a fresh agent notice AIDA. Keep every other
    // first-machine global setup full-only, but offer this idempotent
    // snippet for both full and minimal TTY init. Non-interactive init and
    // a declined prompt leave user files untouched.
    if let Err(e) = maybe_offer_user_aida_instructions() {
        eprintln!(
            "  {} user AIDA instructions skipped: {}",
            "Note:".dimmed(),
            e
        );
    }
    // Starter memory pack — opt-in, orthogonal to storage mode. Failure
    // is non-fatal: it writes outside the project root, so a hiccup
    // there must not abort an otherwise-successful init. trace:STORY-255
    if (*with_memories || *refresh) && init_footprint == cli::InitFootprint::Full {
        // STORY-362: --focus <subsystem> scopes the pack to universal
        // (untagged) memories plus those whose `subsystem:` frontmatter
        // matches. trace:STORY-362 | ai:claude
        if let Err(e) = scaffold_memory_pack(*refresh, focus.as_deref()) {
            eprintln!("  {} starter memory pack skipped: {}", "Note:".dimmed(), e);
        }
    }
    // TASK-1170: --refresh is not memory-pack-only any more. The same
    // edit-preserving overlay now converges every installed agent pack
    // (Claude skills/commands, Codex skills, Antigravity skills, and the
    // machine-global Codex custom prompts) onto this binary's templates,
    // so a template fix reaches a non-Claude agent without --force.
    if *refresh && init_footprint == cli::InitFootprint::Full {
        let packs =
            scaffold_refresh::refresh_agent_packs(&statusline_project_root(), None, reinit)?;
        scaffold_refresh::print_refresh_summary(&packs);
        // BUG-014: the contained egress allowlist and reviewer allow entries
        // reach an existing project on refresh, not only on scaffold upgrade.
        // trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
        crate::ensure_contained_reviewer_config(&statusline_project_root())?;
        // Seed into THIS project's store: the distributed store first, then
        // a local legacy store. Never the registry's ambient default, which
        // could be an unrelated project's database. trace:BUG-1603 | ai:claude
        // A distributed project whose store isn't attached here must not
        // fall through to a stale `requirements.db` in the cwd either: try
        // to attach the store, and otherwise skip seeding. trace:TASK-1486 | ai:claude
        let cwd = std::env::current_dir()?;
        let target = refresh_seed_target(
            detect_distributed_store(),
            unattached_distributed_root(&cwd).is_some(),
            || determine_requirements_path(None),
        );
        let target = match target {
            RefreshSeedTarget::DistributedUnattached => {
                match unattached_distributed_root(&cwd) {
                    // BUG-433 shape: the store is already physically
                    // attached at `<root>/.aida-store` (no fetch/attach
                    // needed) — use it directly, matching the main
                    // resolver's `store_path_opt` computation.
                    // trace:TASK-1487 | ai:claude
                    Some(ref root) if attached_store_present(root) => {
                        RefreshSeedTarget::Store(root.join(".aida-store"))
                    }
                    Some(root) if branch_exists_anywhere(&root, "aida-store") => {
                        match try_attach_store_worktree(&root) {
                            Ok(store_path) => {
                                eprintln!(
                                    "  {} attached the AIDA store worktree from \
                                     `aida-store`",
                                    "Note:".dimmed()
                                );
                                RefreshSeedTarget::Store(store_path)
                            }
                            // Auto-attach failed (offline, diverged/locked
                            // branch, git too old, …) — print the cause,
                            // as the main resolver does for the same
                            // failure, instead of silently dropping it.
                            // trace:TASK-1487 | ai:claude
                            Err(e) => {
                                eprintln!(
                                    "  {} couldn't auto-attach the store worktree: {}",
                                    "Note:".dimmed(),
                                    e
                                );
                                RefreshSeedTarget::DistributedUnattached
                            }
                        }
                    }
                    _ => RefreshSeedTarget::DistributedUnattached,
                }
            }
            other => other,
        };
        match target {
            RefreshSeedTarget::Store(store_path) => {
                let storage = Storage::new(store_path);
                let seeded = protocol_cmd::seed_missing_protocols(&storage)?;
                if seeded > 0 {
                    println!("  {} seeded {seeded} missing type protocol(s)", "+".green());
                }
            }
            RefreshSeedTarget::DistributedUnattached => eprintln!(
                "  {} type protocols not seeded: this is a distributed AIDA project, but \
                 its store isn't attached in this working copy (no `.aida-store/` \
                 worktree). A local legacy requirements store here was left untouched.",
                "Note:".dimmed()
            ),
            RefreshSeedTarget::NoStore => eprintln!(
                "  {} type protocols not seeded: no requirements store found here",
                "Note:".dimmed()
            ),
        }
    }
    // trace:TASK-859 | ai:claude
    if init_footprint == cli::InitFootprint::Full {
        if let Err(e) = maybe_prompt_init_config(&statusline_project_root()) {
            eprintln!("  {} config prompts skipped: {}", "Note:".dimmed(), e);
        }
    }
    // BUG-1938: the steps below may rewrite the committed config
    // (provider refresh, capabilities); snapshot its state first.
    let cfg_root = statusline_project_root();
    let cfg_was_clean = config_commit::config_is_clean(&cfg_root);
    // STORY-780: remote + ordered pushes, only for a bootstrap init and
    // only now that the store branch exists. trace:STORY-780 | ai:claude
    if let Some(plan) = &bootstrap {
        init_bootstrap::finish_remote(plan)?;
    }
    // STORY-1467: classify forge / CI / local-only capabilities now that
    // any bootstrap remote exists, record them under
    // `[project.capabilities]`, and print them so forge-dependent features
    // degrade explicitly. Best-effort. trace:STORY-1467 | ai:claude
    project_capabilities::record_and_report(&statusline_project_root());
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
    if let Some(width) = id_width {
        write_ids_widths(&statusline_project_root(), Some(*width), Some(*width))?;
        println!("  Spec IDs: numbers padded to {width} digit(s) ([ids] in .aida/config.toml)");
    }
    // trace:BUG-1938 | ai:claude
    config_commit::finish_init_refresh(&cfg_root, cfg_was_clean);
    // Register the initialized project in the machine-global project
    // registry after bootstrap remote setup, so `repo` reflects the final
    // origin URL when one was configured. Best-effort because this writes
    // outside the project root. trace:STORY-827 | ai:codex
    if init_footprint == cli::InitFootprint::Full {
        if let Err(e) = register_project_in_global_registry(&statusline_project_root()) {
            eprintln!("  {} project registry skipped: {}", "Note:".dimmed(), e);
        }
    }
    // STORY-828: machine-global personal hooks run only after the whole
    // init lifecycle has succeeded, including bootstrap remote setup and
    // the best-effort global project registry write.
    if !*no_post_hooks && init_footprint == cli::InitFootprint::Full {
        let project_root = statusline_project_root();
        let remote_url = self::git_origin_url(&project_root).unwrap_or_default();
        let preferred_forge = bootstrap.as_ref().and_then(|plan| {
            if plan.github {
                Some("github")
            } else if plan.forge.is_some() && plan.remote.is_some() {
                Some("gitlab")
            } else {
                None
            }
        });
        let forge = self::detect_init_forge(preferred_forge, &remote_url);
        let context = init_cmd::PostInitHookContext {
            project_root,
            project_name: self::init_project_name(name.as_deref()),
            lang: lang.clone().unwrap_or_default(),
            remote_url,
            forge,
        };
        if let Err(e) = self::run_post_init_hooks(&context) {
            eprintln!("  {} post-init hooks skipped: {}", "Note:".dimmed(), e);
        }
    }
    print_gate_branch_note(&init_root);
    return Ok(());
}

// trace:TASK-HOME-2195 | ai:codex
fn print_gate_branch_note(root: &std::path::Path) {
    if let Some(note) = crate::gate::mandate_gates::missing_gate_branch_note(root) {
        eprintln!("  {} {note}", "Note:".dimmed());
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static INIT: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "init",
    help_after: "report",
    command: <InitArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run_init),
};

#[cfg(test)]
#[path = "tests/init_cmd_task_1981_publication_tests_inline_tests.rs"]
mod task_1981_publication_tests;

#[cfg(test)]
#[path = "tests/init_cmd_task_036_adopted_init_footprint_tests_inline_tests.rs"]
mod task_036_adopted_init_footprint_tests;

#[cfg(test)]
#[path = "tests/init_cmd_bug_2513_run_init_tests_inline_tests.rs"]
mod bug_2513_run_init_tests;

#[cfg(test)]
#[path = "tests/init_cmd_bug_2611_mcp_opt_in_tests.rs"]
mod bug_2611_mcp_opt_in_tests;

#[cfg(all(test, unix))]
#[path = "tests/bug_3053_init_probes.rs"]
mod bug_3053_init_probes;
