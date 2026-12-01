//! `aida init <DIR>` — bootstrap a brand-new project from nothing.
//!
//! AIDA owns the SEQUENCE and its ordering: create the directory, scaffold the
//! language project (delegated to the NATIVE tool — AIDA ships no templates),
//! ensure a git repo with a first commit, run the standard `aida init` inside
//! it, then create/attach the remote and push the code branch and `aida-store`
//! in that order. The ordering is the value: creating the remote first (with a
//! README) leaves divergent history on day one, and pushing the store leg last
//! or never is a silent failure that surfaces as a missing store on the second
//! clone. Each step no-ops when already done, so a failed run is re-runnable.
// trace:STORY-780 | ai:claude

use crate::process_retry::RetryEtxtbsy;
use aida_core::git_ops::RemoteCredentialsExt as _;
use anyhow::{bail, Context, Result};
use colored::Colorize;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// The operator-decided surface: positional DIR, native-tool `--lang`,
/// private-by-default `--github`, bring-your-own `--remote <url>`.
pub(crate) struct BootstrapPlan {
    pub dir: PathBuf,
    pub lang: Option<Lang>,
    pub gitlab_enable_ci: bool,
    pub gitlab_runner_tags: Vec<String>,
    pub github: bool,
    pub public: bool,
    pub remote: Option<String>,
    pub forge: Option<String>,
    pub github_repo: Option<String>,
    /// A GitLab hub (`--gitlab HOST[/GROUP]` or a profile's `mirrors`): the
    /// second hub when GitHub is origin, else origin itself.
    // trace:STORY-1656 | ai:claude
    pub gitlab: Option<crate::gitlab_project_create::GitLabHub>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Lang {
    Rust,
    Python,
    Node,
}

impl Lang {
    pub(crate) fn parse(s: &str) -> Result<Lang> {
        match s.to_ascii_lowercase().as_str() {
            "rust" => Ok(Lang::Rust),
            "python" => Ok(Lang::Python),
            "node" | "javascript" | "js" => Ok(Lang::Node),
            other => bail!(
                "unknown --lang `{other}` — supported: rust (cargo init), python (uv init), node (npm init -y)"
            ),
        }
    }

    /// The native tool this language delegates to. AIDA never ships its own
    /// language templates — the moment it does, it owns keeping them current.
    pub(crate) fn tool(self) -> &'static str {
        match self {
            Lang::Rust => "cargo",
            Lang::Python => "uv",
            Lang::Node => "npm",
        }
    }

    pub(crate) fn scaffold_args(self) -> &'static [&'static str] {
        match self {
            Lang::Rust => &["init"],
            Lang::Python => &["init"],
            Lang::Node => &["init", "-y"],
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Lang::Rust => "https://rustup.rs",
            Lang::Python => "https://docs.astral.sh/uv/getting-started/installation/",
            Lang::Node => "https://nodejs.org",
        }
    }
}

fn tool_on_path(tool: &str) -> bool {
    which_ok(tool)
}

#[cfg(unix)]
fn which_ok(tool: &str) -> bool {
    std::process::Command::new("which")
        .arg(tool)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn which_ok(tool: &str) -> bool {
    std::process::Command::new("where")
        .arg(tool)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Everything that can refuse must refuse BEFORE the first mkdir, so a failed
/// pre-flight leaves the filesystem untouched.
pub(crate) fn preflight(plan: &BootstrapPlan) -> Result<()> {
    if plan.public && !plan.github && plan.forge.is_none() && plan.gitlab.is_none() {
        bail!("--public only applies with --github, --gitlab or --forge");
    }
    if !tool_on_path("git") {
        bail!("git is required to bootstrap a project and was not found on PATH");
    }
    if let Some(lang) = plan.lang {
        if !tool_on_path(lang.tool()) {
            bail!(
                "--lang needs `{}` on PATH and it was not found — install it first: {}",
                lang.tool(),
                lang.install_hint()
            );
        }
    }
    if plan.github && !tool_on_path("gh") {
        bail!("--github needs the `gh` CLI on PATH — install it first: https://cli.github.com");
    }
    if plan.dir.exists() {
        let non_empty = std::fs::read_dir(&plan.dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
        let is_git = plan.dir.join(".git").exists();
        if non_empty && !is_git {
            bail!(
                "{} exists, is not empty, and is not a git repository — refusing to scaffold over it. \
                 Pick a new directory, or `git init` there yourself if it really is your project.",
                plan.dir.display()
            );
        }
    }
    Ok(())
}

pub(crate) fn resolve_forge_profile(plan: &mut BootstrapPlan) -> Result<()> {
    let Some(profiles) = crate::forge_profiles::load_profiles()? else {
        if let Some(name) = &plan.forge {
            bail!("--forge `{name}` requested but ~/.aida/forges.toml does not exist");
        }
        return Ok(());
    };

    let selected = if let Some(name) = &plan.forge {
        Some(name.clone())
    } else if plan.github || plan.remote.is_some() || plan.gitlab.is_some() {
        None
    } else if std::env::var("AIDA_HEADLESS").ok().as_deref() == Some("1") {
        profiles.defaults.profile.clone()
    } else if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        prompt_for_forge_profile(&profiles)?
    } else {
        profiles.defaults.profile.clone()
    };

    let Some(name) = selected else {
        return Ok(());
    };
    let profile = profiles.require(&name)?;
    let repo = repo_name(&plan.dir);
    match profile.kind {
        crate::forge_profiles::ForgeProfileKind::GitHub => {
            plan.github = true;
            plan.github_repo = Some(profile.github_repo_name(&repo));
            if !plan.public {
                plan.public = profile.is_public();
            }
        }
        crate::forge_profiles::ForgeProfileKind::GitLab => {
            if plan.gitlab.is_some() {
                bail!(
                    "--forge `{name}` is a GitLab profile; drop --gitlab or name a GitHub profile"
                );
            }
            plan.remote = Some(profile.gitlab_remote_url(&repo)?);
        }
    }
    // A profile listing a mirror creates the repo on that forge too.
    // trace:STORY-1656 | ai:claude
    for mirror in &profile.mirrors {
        let hub = profiles.require(mirror)?;
        if hub.kind != crate::forge_profiles::ForgeProfileKind::GitLab
            || profile.kind != crate::forge_profiles::ForgeProfileKind::GitHub
        {
            bail!(
                "profile `{name}` mirrors `{mirror}`: only a GitHub profile mirroring a GitLab profile is supported"
            );
        }
        if plan.gitlab.is_some() {
            bail!(
                "profile `{name}` lists more than one mirror hub; only one GitLab hub is supported"
            );
        }
        plan.gitlab = Some(hub.gitlab_hub());
    }
    Ok(())
}

fn prompt_for_forge_profile(
    profiles: &crate::forge_profiles::ForgeProfiles,
) -> Result<Option<String>> {
    if profiles.profile.is_empty() {
        return Ok(None);
    }
    let mut options = profiles.names();
    options.push("local only (push later)".to_string());
    let default_index = profiles
        .defaults
        .profile
        .as_deref()
        .and_then(|name| options.iter().position(|o| o == name))
        .unwrap_or(options.len() - 1);
    let selected = crate::prompt_select::select("Remote forge", options)
        .with_starting_cursor(default_index)
        .prompt()
        .context("reading forge profile selection")?;
    if selected == "local only (push later)" {
        Ok(None)
    } else {
        Ok(Some(selected))
    }
}

fn repo_name(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "project".to_string())
}

fn run_in(dir: &Path, program: &str, args: &[&str]) -> Result<()> {
    let status = std::process::Command::new(program)
        .args(args)
        .current_dir(dir)
        .status_retrying_etxtbsy()
        .with_context(|| format!("could not launch `{program}`"))?;
    if !status.success() {
        bail!("`{program} {}` failed in {}", args.join(" "), dir.display());
    }
    Ok(())
}

/// `git <args>` in `dir`, a push to `remote`, with the remote's stored
/// credentials kept out of argv.
// trace:BUG-2181 | ai:claude
fn git_push_in(dir: &Path, remote: &str, args: &[&str]) -> Result<()> {
    // A `push -u` records the upstream in the shared config; clear a sandbox
    // placeholder first and repair the upstream if the write still failed.
    // trace:TASK-2270 | ai:claude
    let upstream_branch = args.contains(&"-u").then(|| args.last().copied()).flatten();
    if upstream_branch.is_some() {
        aida_core::git_ops::clear_sandbox_config_lock(dir);
    }
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .remote_credentials(dir, remote)
        .status_retrying_etxtbsy()
        .context("could not launch `git`")?;
    if !status.success() {
        // Every argument is shell-quoted so a pasted retry treats a branch
        // name as data. trace:STORY-2838 | ai:claude
        let quoted: Vec<String> = args
            .iter()
            .map(|a| aida_core::work_binding::shell_quote(a))
            .collect();
        bail!(
            "Push failed. Retry with `git -C {} {}`",
            quoted_dir(dir),
            quoted.join(" ")
        );
    }
    if let Some(branch) = upstream_branch {
        aida_core::git_ops::repair_push_upstream(dir, remote, Some(branch), branch);
    }
    Ok(())
}

fn git_head_exists(dir: &Path) -> bool {
    std::process::Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Steps 1–4: mkdir → language scaffold → ensure git repo → first commit.
/// Each step no-ops when its outcome already holds, so re-running after a
/// mid-sequence failure resumes instead of erroring.
pub(crate) fn create_and_scaffold(plan: &BootstrapPlan) -> Result<()> {
    let dir = &plan.dir;
    if !dir.exists() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
        println!("  {} created {}", "+".green(), dir.display());
    }
    let dir_empty = std::fs::read_dir(dir)
        .map(|mut d| d.next().is_none())
        .unwrap_or(true);
    if let Some(lang) = plan.lang {
        // Only scaffold into an empty dir — a resumed run (or a pre-existing
        // repo) keeps whatever the first pass produced.
        if dir_empty {
            run_in(dir, lang.tool(), lang.scaffold_args())?;
            println!(
                "  {} scaffolded with `{} {}`",
                "+".green(),
                lang.tool(),
                lang.scaffold_args().join(" ")
            );
        } else {
            println!(
                "  {} directory not empty — skipping `{} {}`",
                "Note:".dimmed(),
                lang.tool(),
                lang.scaffold_args().join(" ")
            );
        }
    }
    // trace:STORY-2701 | ai:codex
    if plan.gitlab.is_some() {
        crate::gitlab_project_create::scaffold_ci(dir, plan.lang, &plan.gitlab_runner_tags)?;
    }
    if !dir.join(".git").exists() {
        run_in(dir, "git", &["init"])?;
        println!("  {} git repository initialized", "+".green());
    }
    if !git_head_exists(dir) {
        // A first commit must exist before `aida init` runs (the store
        // worktree machinery needs a born HEAD). Scaffolded files are the
        // commit when present; otherwise an empty commit keeps AIDA from
        // owning any content it didn't write.
        run_in(dir, "git", &["add", "-A"])?;
        let has_staged = !std::process::Command::new("git")
            .args(["diff", "--cached", "--quiet"])
            .current_dir(dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(true);
        if has_staged {
            run_in(
                dir,
                "git",
                &["commit", "-m", "chore: initial project scaffold"],
            )?;
        } else {
            run_in(
                dir,
                "git",
                &["commit", "--allow-empty", "-m", "chore: repository created"],
            )?;
        }
        println!("  {} first commit created", "+".green());
    }
    Ok(())
}

fn current_branch(dir: &Path) -> Result<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dir)
        .output()
        .context("could not read the current branch")?;
    if !out.status.success() {
        bail!("could not read the current branch in {}", dir.display());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn origin_exists(dir: &Path) -> bool {
    aida_core::git_ops::host_git_command(dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Steps 6–8, run AFTER the standard init created the `aida-store` branch:
/// create/attach the remote, push the code branch, push the store branch —
/// in that order, every time. cwd is already the project dir here.
pub(crate) fn finish_remote(plan: &BootstrapPlan) -> Result<()> {
    let dir = std::env::current_dir().context("no current dir")?;
    let Some(hubs) = publish_remotes(plan, &dir)? else {
        let branch = current_branch(&dir)?;
        println!();
        println!(
            "  {} local-only project — when you add a remote, push BOTH legs:",
            "Note:".dimmed()
        );
        let quoted = aida_core::work_binding::shell_quote(&branch); // trace:STORY-2838 | ai:claude
        let at = quoted_dir(&dir);
        println!("      git -C {at} push -u origin {quoted}");
        println!("      git -C {at} push -u origin aida-store");
        emit_enter_dir(&plan.dir);
        return Ok(());
    };
    // Every hub already agrees (publish_remotes verified it); show the
    // standard drift readout so the operator sees the same view later
    // `aida remote status` gives. trace:STORY-1656 | ai:claude
    if hubs.len() >= 2 {
        println!();
        println!("  {} aida remote status", "$".dimmed());
        if let Err(e) = crate::remote_create::handle_remote_status(&dir, false, true) {
            eprintln!("  {} remote status unavailable: {e}", "Note:".dimmed());
        }
    }
    println!();
    println!("  {} project ready:", "✓".green().bold());
    emit_enter_dir(&plan.dir);
    Ok(())
}

/// Create/attach every requested hub and publish to each: the code branch to
/// every hub first, then `aida-store` to every hub (the TASK-844 order), then
/// verify each hub's tips equal local. Returns the hub remote names, or None
/// for a local-only project. A GitLab hub whose push-to-create is refused is
/// created through the API; with no token the error carries the manual
/// recipe and an already-created GitHub repo is reported, never rolled back.
// trace:STORY-780 | ai:claude
// trace:STORY-1656 | ai:claude
pub(crate) fn publish_remotes(plan: &BootstrapPlan, dir: &Path) -> Result<Option<Vec<String>>> {
    let branch = current_branch(dir)?;
    let name = repo_name(&plan.dir);
    let repo_arg = plan.github_repo.as_deref().unwrap_or(&name).to_string();
    let mut hubs: Vec<String> = Vec::new();

    if plan.github {
        if origin_exists(dir) {
            println!(
                "  {} origin already configured — skipping repo creation",
                "Note:".dimmed()
            );
            git_push_in(dir, "origin", &["push", "-u", "origin", &branch])?;
        } else {
            let argv = crate::forge::ForgeKind::GitHub
                .repo_create_argv(&repo_arg, plan.public)
                .expect("github forge always yields a create argv");
            let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let at = quoted_dir(dir);
            run_in(dir, argv_refs[0], &argv_refs[1..]).with_context(|| {
                if origin_exists(dir) {
                    origin_retry_hint(&crate::store_local::push_hubs(dir), &at, &branch)
                } else {
                    format!("Retry remote setup with `cd {at} && aida remote create`")
                }
            })?;
            println!(
                "  {} created {} GitHub repo `{}` and pushed `{}`",
                "+".green(),
                if plan.public { "public" } else { "private" },
                repo_arg,
                branch
            );
        }
        hubs.push("origin".to_string());
    } else if let Some(url) = &plan.remote {
        if !origin_exists(dir) {
            run_in(dir, "git", &["remote", "add", "origin", url])?;
        }
        // Works for hosts with push-to-create (GitLab): the first push
        // creates the project.
        git_push_in(dir, "origin", &["push", "-u", "origin", &branch])?;
        println!("  {} pushed `{}` to {}", "+".green(), branch, url);
        hubs.push("origin".to_string());
    }

    // The GitLab hub: origin when it is the only forge, else a mirror hub.
    // trace:STORY-1656 | ai:claude
    let mut gitlab_mirror: Option<String> = None;
    if let Some(hub) = &plan.gitlab {
        let remote = if hubs.is_empty() {
            "origin".to_string()
        } else {
            crate::gitlab_project_create::GITLAB_HUB_REMOTE.to_string()
        };
        let url = match aida_core::git_ops::remote_url(dir, &remote) {
            Some(existing) => existing,
            None => {
                let url = hub.remote_url(&name);
                run_in(
                    dir,
                    "git",
                    &["remote", "add", remote.as_str(), url.as_str()],
                )?;
                url
            }
        };
        if let Err(e) = crate::gitlab_project_create::push_with_create_fallback(
            dir,
            &remote,
            &url,
            &branch,
            remote == "origin",
            plan.public,
        ) {
            if plan.github {
                eprintln!(
                    "  {} the GitHub repo `{repo_arg}` was created and `{branch}` pushed — it is left in place; \
                     re-run once the GitLab project exists",
                    "Note:".dimmed()
                );
            }
            return Err(e);
        }
        println!("  {} pushed `{}` to {}", "+".green(), branch, url);
        // CI diagnostics must not roll back an already published project.
        // trace:STORY-2701 | ai:codex
        if let Err(error) = crate::gitlab_project_create::check_project_ci(
            &url,
            plan.gitlab_enable_ci,
            &plan.gitlab_runner_tags,
        ) {
            eprintln!("GitLab CI/CD setup incomplete: {error:#}. Ask a project/group administrator to review CI/CD policy and runner access; no organizational restrictions were changed.");
        }
        if remote != "origin" {
            gitlab_mirror = Some(remote.clone());
        }
        hubs.push(remote);
    }

    if hubs.is_empty() {
        return Ok(None);
    }

    // Bootstrap runs the standard `aida init` before a hosted remote may exist,
    // so the scaffolded config can briefly say pure-git. Once `origin` is real,
    // refresh the provider from the remote host before drains/reviewers see it.
    // trace:BUG-1109 | ai:codex
    if let Some(detected) = crate::forge::origin_url(dir)
        .map(|u| crate::forge::detect_forge_kind(&u))
        .filter(|kind| *kind != crate::forge::ForgeKind::None)
    {
        if crate::forge::write_forge_config_provider(dir, detected).unwrap_or(false) {
            println!(
                "  {} refreshed forge provider to {}",
                "+".green(),
                detected.config_token()
            );
        }
    }

    // The store leg, always last and never skipped when a remote exists —
    // to every hub this clone may push the store to, after the code branch
    // reached every hub. trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    let policy = crate::store_local::push_hubs(dir);
    let (store_hubs, excluded) = store_leg_hubs(&policy, &hubs);
    for hub in &excluded {
        println!(
            "  {} aida-store → {}",
            "Note:".dimmed(),
            policy.refusal(hub)
        );
    }
    for hub in &store_hubs {
        if hub == "origin" {
            git_push_in(dir, "origin", &["push", "-u", "origin", "aida-store"])?;
        } else {
            git_push_in(dir, hub, &["push", hub.as_str(), "aida-store"])?;
        }
    }
    if !store_hubs.is_empty() {
        println!(
            "  {} pushed `aida-store` (the requirements store) to {}",
            "+".green(),
            store_hubs.join(", ")
        );
    }

    // Wire the second hub as a mirror (store fan-out + code-leg hook). The
    // config change is left for init's own end-of-run refresh to settle.
    // trace:STORY-1656 | ai:claude
    if let Some(mirror) = &gitlab_mirror {
        crate::remote_create::run_remote_mirror(
            dir,
            mirror,
            None,
            crate::config_commit::CommitMode::Never,
        )
        .with_context(|| format!("Retry mirror setup with `aida remote mirror {mirror}`"))?;
    }

    let mut disagreements =
        crate::gitlab_project_create::hub_disagreements(dir, &hubs, &[branch.as_str()]);
    disagreements.extend(crate::gitlab_project_create::hub_disagreements(
        dir,
        &store_hubs,
        &["aida-store"],
    ));
    if !disagreements.is_empty() {
        bail!(
            "the hubs do not agree after publishing:\n  {}\nRun `aida remote status` for the full picture.",
            disagreements.join("\n  ")
        );
    }
    println!(
        "  {} every hub ({}) agrees on `{}` and `aida-store`",
        "+".green(),
        hubs.join(", "),
        branch
    );
    Ok(Some(hubs))
}

// Origin attached but the push failed: resume the code leg and, when the
// store push policy allows origin, the store leg. trace:STORY-2838 | ai:claude
fn origin_retry_hint(policy: &crate::store_local::PushHubs, at: &str, branch: &str) -> String {
    let store = if policy.allows("origin") {
        format!(" && git -C {at} push -u origin aida-store")
    } else {
        String::new()
    };
    let branch = aida_core::work_binding::shell_quote(branch); // trace:STORY-2838 | ai:claude
    format!("Retry with `git -C {at} push -u origin {branch}{store}`")
}

// Pasteable retries name the absolute project dir. trace:STORY-2838 | ai:claude
fn quoted_dir(dir: &Path) -> String {
    let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    aida_core::work_binding::shell_quote(&abs.to_string_lossy())
}

/// Split the bootstrap's `hubs` into the ones the store leg pushes to and
/// the ones this clone's push hubs exclude, keeping the order.
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
fn store_leg_hubs(
    policy: &crate::store_local::PushHubs,
    hubs: &[String],
) -> (Vec<String>, Vec<String>) {
    hubs.iter().cloned().partition(|h| policy.allows(h))
}

#[cfg(test)]
mod store_leg_tests {
    use super::{origin_retry_hint, quoted_dir, store_leg_hubs};
    use crate::store_local::PushHubs;

    // A partial `--github` create (origin attached, push failed) resumes
    // both publication legs under the store push policy.
    // trace:STORY-2838 | ai:claude
    #[test]
    fn init_origin_retry_hint_resumes_code_and_store_legs() {
        let dir = "/srv/proj";
        let hint = origin_retry_hint(&PushHubs::Unrestricted, dir, "main");
        assert!(
            hint.contains("git -C /srv/proj push -u origin main"),
            "{hint}"
        );
        assert!(
            hint.contains("git -C /srv/proj push -u origin aida-store"),
            "{hint}"
        );
        let hint = origin_retry_hint(&PushHubs::Only(vec!["gitlab".into()]), dir, "main");
        assert!(
            hint.contains("git -C /srv/proj push -u origin main"),
            "{hint}"
        );
        assert!(!hint.contains("aida-store"), "{hint}");
    }

    // Every pasteable retry names the absolute project dir, shell-quoted, so
    // it never pushes whatever repo the caller's shell sits in.
    // trace:STORY-2838 | ai:claude
    #[test]
    fn init_retry_hints_pin_the_absolute_project_dir() {
        let holder = tempfile::tempdir().unwrap();
        let abs = holder.path().join("my proj");
        let quoted = format!("'{}'", abs.display());
        assert_eq!(quoted_dir(&abs), quoted);
        let hint = origin_retry_hint(&PushHubs::Unrestricted, &quoted_dir(&abs), "main");
        assert!(
            hint.contains(&format!("git -C {quoted} push -u origin main")),
            "{hint}"
        );
    }

    // A valid branch carrying shell syntax appears only single-quoted in
    // the pasteable retry. trace:STORY-2838 | ai:claude
    #[test]
    fn init_origin_retry_hint_shell_quotes_the_branch() {
        let branch = "x$(id);y|z`w";
        let hint = origin_retry_hint(&PushHubs::Unrestricted, "/srv/proj", branch);
        let quoted = aida_core::work_binding::shell_quote(branch);
        assert!(quoted.starts_with('\''), "{quoted}");
        assert!(hint.contains(&format!("origin {quoted} &&")), "{hint}");
        assert!(!hint.contains(&format!("origin {branch}")), "{hint}");
    }

    // trace:STORY-B6B1278890774EF993D2EBC327862470-097.acb959c8 | ai:claude
    #[test]
    fn bootstrap_store_leg_skips_hubs_the_clone_excludes() {
        let hubs = vec!["origin".to_string(), "gitlab".to_string()];
        let (pushed, skipped) = store_leg_hubs(&PushHubs::Only(vec!["gitlab".into()]), &hubs);
        assert_eq!(pushed, vec!["gitlab".to_string()]);
        assert_eq!(skipped, vec!["origin".to_string()]);
        let (pushed, skipped) = store_leg_hubs(&PushHubs::Unrestricted, &hubs);
        assert_eq!(pushed, hubs);
        assert!(skipped.is_empty());
        let (pushed, skipped) = store_leg_hubs(&PushHubs::Unreadable("bad".into()), &hubs);
        assert!(
            pushed.is_empty(),
            "an unreadable layer pushes the store nowhere"
        );
        assert_eq!(skipped, hubs);
    }
}

/// How the final `cd` into the new project reaches the calling shell.
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EnterDirChannel {
    /// The wrapper handed us a private file: write the marked block there and
    /// leave stdout alone (the wrapper did not capture it).
    File(PathBuf),
    /// A wrapper that still captures stdout and slices the marked block out of
    /// it (the pre-file-channel `init-cd` contract).
    StdoutMarkers,
    /// No capable wrapper: print a copy-paste hint, never markers.
    Hint,
}

/// Pure channel choice. The side-channel file wins whenever the wrapper named
/// one, because that wrapper left stdout attached to the terminal and will
/// NOT be looking for markers there; the stdout block is only for a wrapper
/// that advertises `init-cd` and therefore still captures.
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
pub(crate) fn enter_dir_channel(
    side_channel: Option<&std::ffi::OsStr>,
    wrapper: Option<&str>,
) -> EnterDirChannel {
    match side_channel.filter(|p| !p.is_empty()) {
        Some(path) => EnterDirChannel::File(PathBuf::from(path)),
        None if crate::shell_eval::marker_has_cap(wrapper, crate::shell_eval::INIT_CD_CAP) => {
            EnterDirChannel::StdoutMarkers
        }
        None => EnterDirChannel::Hint,
    }
}

/// Hand the calling shell a `cd` into the new project. Three channels, chosen
/// by [`enter_dir_channel`]: the wrapper's side-channel file (stdout stays the
/// terminal, so prompts and progress rendered live), the marked stdout block
/// for a wrapper that still captures stdout, or a plain copy-paste hint. A
/// wrapper that speaks only the legacy verbs never sees markers from init, so
/// nothing is ever printed as comment noise.
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
fn emit_enter_dir(plan_dir: &Path) {
    let abs = std::env::current_dir().unwrap_or_else(|_| plan_dir.to_path_buf());
    let wrapper = std::env::var("AIDA_SHELL_WRAPPER").ok();
    // Captured (and removed from the env) at process entry, so the children
    // init spawned never saw it. trace:BUG-1960 | ai:claude
    let side_channel = crate::shell_eval::init_cd_file();
    // Eval'd by the wrapper: quote the path. trace:BUG-1624 | ai:claude
    let payload = format!(
        "cd '{}'",
        crate::sh_single_quote(&abs.display().to_string())
    );
    match enter_dir_channel(side_channel, wrapper.as_deref()) {
        EnterDirChannel::File(path) => {
            match crate::shell_eval::write_init_cd_file(&path, &payload) {
                Ok(()) => println!("      entering {}", plan_dir.display()),
                // An unwritten file evals nothing, so fall back to the hint
                // rather than leaving the operator with a silent no-op.
                Err(_) => println!("      cd {}", plan_dir.display()),
            }
        }
        EnterDirChannel::StdoutMarkers => {
            let _eval = crate::shell_eval::EvalBlock::open_with(true);
            println!("{payload}");
        }
        EnterDirChannel::Hint => println!("      cd {}", plan_dir.display()),
    }
}

#[cfg(all(test, unix))]
mod config_lock_push_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = crate::test_git::git_command()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A bootstrap `push -u` under the sandbox placeholder still leaves the
    /// branch tracking the pushed branch, even one that tracked `origin/main`.
    // trace:TASK-2270 | ai:claude
    #[test]
    fn push_u_under_the_config_lock_placeholder_sets_the_upstream() {
        let root = tempfile::tempdir().unwrap();
        git_ok(root.path(), &["init", "-q", "--bare", "remote.git"]);
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git_ok(&work, &["init", "-q", "-b", "main"]);
        git_ok(&work, &["config", "user.email", "t@example.invalid"]);
        git_ok(&work, &["config", "user.name", "t"]);
        git_ok(&work, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git_ok(&work, &["remote", "add", "origin", "../remote.git"]);
        git_ok(&work, &["push", "-q", "origin", "main"]);
        git_ok(
            &work,
            &["checkout", "-q", "--track", "-b", "feat", "origin/main"],
        );
        let lock = work.join(".git/config.lock");
        std::fs::write(&lock, b"").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o444)).unwrap();
        let push = [
            &aida_core::git_ops::NO_AUTO_MAINTENANCE[..],
            &["push", "-q", "-u", "origin", "feat"],
        ]
        .concat();
        git_push_in(&work, "origin", &push).unwrap();
        assert_eq!(
            git_ok(&work, &["rev-parse", "--abbrev-ref", "feat@{upstream}"]),
            "origin/feat"
        );
        assert!(!lock.exists());
    }
}
