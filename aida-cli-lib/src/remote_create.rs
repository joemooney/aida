//! Guided origin bootstrap — `aida remote create` / `aida remote attach`.
//!
//! When a project has no git `origin`, both legs of `aida push` silently skip
//! ("no origin — will skip"), leaving the operator to manually create the repo
//! on GitHub/GitLab + `git remote add origin` + push. This module smooths that:
//! a guided flow that offers GitHub (via `gh repo create`), personal-GitLab
//! push-to-create over SSH (token-free, no `glab` required), an
//! attempt-then-degrade path for corporate GitLab, and attach-existing.
//!
//! Design split (deliberate, for testability): the *pure* pieces — command
//! construction, URL building, repo-name derivation, host memory, and the
//! non-interactive manual recipe — live as free functions with unit tests.
//! The interactive prompting + process execution is the thin shell around
//! them. The non-interactive path (no TTY) prints the manual recipe and exits
//! cleanly rather than guessing.
//!
//! Honors the EPIC-35 forge abstraction for WHICH forge a remembered host maps
//! to; repo creation is "step 0" before the forge lifecycle takes over.
//!
//! trace:STORY-537 | ai:claude

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A GitLab host AIDA remembers per machine so "your personal GitLab" is a
/// one-key choice rather than a re-typed host. The working SSH route is
/// remembered alongside (personal GitLab is SSH :2222 locally, for example).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHost {
    /// The forge host, e.g. `gitlab.joemooney.com`.
    pub host: String,
    /// A friendly label for the menu, e.g. `personal GitLab`.
    pub label: Option<String>,
    /// Preferred SSH port for push-to-create (None → 22).
    pub ssh_port: Option<u16>,
    /// An `ssh_port` found in `remotes.toml` that is not a valid port
    /// (`"22a"`, `70000`), kept as TOML value text so a save writes it back
    /// unchanged instead of silently dropping it. `None` when absent or valid.
    // trace:BUG-1650 | ai:claude
    pub ssh_port_raw: Option<String>,
}

// ───────────────────────────── pure helpers ─────────────────────────────

/// Derive a default repo name from the project directory's basename.
/// Falls back to `"repo"` for a root/empty path. Pure.
pub fn default_repo_name(project_root: &Path) -> String {
    project_root
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("repo")
        .to_string()
}

/// Build the `gh repo create` argv (after the `gh` binary itself) for creating
/// a repo from the current directory, wiring `origin` and pushing in one shot.
/// `ns_name` may be bare (`myrepo`) or namespaced (`owner/myrepo`). Pure so the
/// exact command shape is unit-testable without invoking `gh`.
/// trace:STORY-537 | ai:claude
pub fn gh_repo_create_args(ns_name: &str, private: bool) -> Vec<String> {
    vec![
        "repo".to_string(),
        "create".to_string(),
        ns_name.to_string(),
        if private { "--private" } else { "--public" }.to_string(),
        "--source".to_string(),
        ".".to_string(),
        "--remote".to_string(),
        "origin".to_string(),
        "--push".to_string(),
    ]
}

/// Build a GitLab SSH push-to-create origin URL. Uses the `ssh://` scheme form
/// when a non-default port is given (scp-like syntax can't carry a port),
/// otherwise the compact scp-like `git@host:ns/name.git`. Pure.
/// trace:STORY-537 | ai:claude
pub fn gitlab_ssh_origin_url(host: &str, port: Option<u16>, namespace: &str, name: &str) -> String {
    let repo = name.trim_end_matches(".git");
    let path = if namespace.is_empty() {
        format!("{repo}.git")
    } else {
        format!("{}/{repo}.git", namespace.trim_matches('/'))
    };
    match port {
        Some(p) if p != 22 => format!("ssh://git@{host}:{p}/{path}"),
        _ => format!("git@{host}:{path}"),
    }
}

/// The manual recipe AIDA prints in a non-interactive context (no TTY) when it
/// finds no origin. It can't prompt, so it hands the operator the exact steps
/// for each forge and exits cleanly (exit 0 — this is guidance, not an error).
/// Pure → snapshot-testable. trace:STORY-537 | ai:claude
pub fn manual_recipe(repo_name: &str, branch: &str) -> String {
    let mut s = String::new();
    s.push_str("No `origin` remote — create or attach one, then push:\n\n");
    s.push_str("  GitHub (gh):\n");
    s.push_str(&format!(
        "    gh repo create {repo_name} --private --source . --remote origin --push\n\n"
    ));
    s.push_str("  GitLab push-to-create (SSH, no glab/token needed):\n");
    s.push_str(&format!(
        "    git remote add origin git@<gitlab-host>:<namespace>/{repo_name}.git\n"
    ));
    s.push_str(&format!("    git push -u origin {branch}\n\n"));
    s.push_str("  Attach an existing repo:\n");
    s.push_str("    aida remote attach <url>\n\n");
    s.push_str("Then `aida push` syncs both the code and the aida-store legs.");
    s
}

/// The clear UI-step + attach instruction printed when an auto-create attempt
/// fails on a forge AIDA can't guarantee (corporate GitLab: push-to-create off,
/// API namespace perms). Never leaves the operator stuck. Pure.
/// trace:STORY-537 | ai:claude
pub fn attach_fallback_hint(host: &str, repo_name: &str) -> String {
    format!(
        "Couldn't auto-create the repo on {host} (push-to-create may be disabled, \
         or you may lack namespace permissions).\n\
         Create it in the GitLab UI:\n  \
         1. Open https://{host}/projects/new and create an empty project named \"{repo_name}\"\n  \
         2. Copy its clone URL, then run:  aida remote attach <url>\n\
         AIDA will wire origin + push both legs."
    )
}

// ───────────────────────────── host memory ─────────────────────────────

/// Path to the machine-global remote-hosts memory file (`~/.aida/remotes.toml`).
/// Returns None when the home dir can't be resolved.
pub fn known_hosts_path() -> Option<PathBuf> {
    crate::home_dir().map(|h| h.join(".aida").join("remotes.toml"))
}

/// Parse the `[[gitlab_host]]` array-of-tables from a `remotes.toml` body.
/// Pure over its `&str` input → unit-testable.
/// trace:STORY-537 | ai:claude
///
/// A body that parses as TOML is read through the `toml` crate, so quoted
/// values (a label containing `"` or `#`) come back exactly as
/// [`serialize_known_hosts`] wrote them. `ssh_port` is accepted as an integer
/// or as a numeric string (`"2222"`, which older hand edits used), so the next
/// save does not drop it. A hand-edited file that is not valid TOML falls back
/// to a lenient line scan that strips `"` or `'` quotes.
// trace:BUG-1649 trace:BUG-1650 | ai:claude
pub fn parse_known_hosts(toml_body: &str) -> Vec<KnownHost> {
    if let Ok(table) = toml_body.parse::<toml::Table>() {
        return table
            .get("gitlab_host")
            .and_then(|v| v.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| e.as_table())
                    .filter_map(|t| {
                        let host = t.get("host")?.as_str()?.to_string();
                        let raw_port = t.get("ssh_port");
                        let ssh_port = raw_port.and_then(ssh_port_value);
                        (!host.is_empty()).then(|| KnownHost {
                            host,
                            label: t.get("label").and_then(|v| v.as_str()).map(String::from),
                            ssh_port,
                            ssh_port_raw: raw_port
                                .filter(|_| ssh_port.is_none())
                                .map(|v| v.to_string()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
    }
    let mut hosts = Vec::new();
    let mut cur: Option<KnownHost> = None;
    let flush = |cur: &mut Option<KnownHost>, hosts: &mut Vec<KnownHost>| {
        if let Some(h) = cur.take() {
            if !h.host.is_empty() {
                hosts.push(h);
            }
        }
    };
    for raw in toml_body.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[gitlab_host]]" {
            flush(&mut cur, &mut hosts);
            cur = Some(KnownHost {
                host: String::new(),
                label: None,
                ssh_port: None,
                ssh_port_raw: None,
            });
            continue;
        }
        if line.starts_with('[') {
            // Some other table — stop accumulating into the current host.
            flush(&mut cur, &mut hosts);
            continue;
        }
        if let (Some(entry), Some((key, val))) = (cur.as_mut(), line.split_once('=')) {
            let key = key.trim();
            // trace:BUG-1650 | ai:claude
            let val = val.trim().trim_matches('"').trim_matches('\'');
            match key {
                "host" => entry.host = val.to_string(),
                "label" => entry.label = Some(val.to_string()),
                "ssh_port" => {
                    entry.ssh_port = val.trim().parse::<u16>().ok();
                    entry.ssh_port_raw = entry
                        .ssh_port
                        .is_none()
                        .then(|| aida_core::toml_quote::toml_string(val.trim()));
                }
                _ => {}
            }
        }
    }
    flush(&mut cur, &mut hosts);
    hosts
}

/// `ssh_port` as a TOML integer or a numeric string, when it fits a `u16`.
// trace:BUG-1650 | ai:claude
fn ssh_port_value(v: &toml::Value) -> Option<u16> {
    match v {
        toml::Value::Integer(n) => u16::try_from(*n).ok(),
        toml::Value::String(s) => s.trim().parse::<u16>().ok(),
        _ => None,
    }
}

/// Serialize known hosts back to a `remotes.toml` body. Pure → round-trippable.
/// trace:STORY-537 | ai:claude
pub fn serialize_known_hosts(hosts: &[KnownHost]) -> String {
    let mut s = String::from(
        "# AIDA remembered forge hosts (machine-global).\n\
         # `aida remote create` offers these as one-key choices.\n",
    );
    for h in hosts {
        s.push_str("\n[[gitlab_host]]\n");
        // trace:BUG-1649 | ai:claude
        s.push_str(&format!(
            "host = {}\n",
            aida_core::toml_quote::toml_string(&h.host)
        ));
        if let Some(label) = &h.label {
            s.push_str(&format!(
                "label = {}\n",
                aida_core::toml_quote::toml_string(label)
            ));
        }
        if let Some(port) = h.ssh_port {
            s.push_str(&format!("ssh_port = {port}\n"));
        } else if let Some(raw) = &h.ssh_port_raw {
            // Unparseable port: write the original value text back unchanged.
            // trace:BUG-1650 | ai:claude
            s.push_str(&format!("ssh_port = {raw}\n"));
        }
    }
    s
}

/// Read remembered GitLab hosts from `~/.aida/remotes.toml`. Empty on any error
/// (missing file / unreadable / no home dir) — host memory is a convenience, so
/// absence degrades to "ask the host".
pub fn load_known_hosts() -> Vec<KnownHost> {
    let Some(path) = known_hosts_path() else {
        return Vec::new();
    };
    let Ok(body) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let hosts = parse_known_hosts(&body);
    // trace:BUG-1650 | ai:claude
    for h in &hosts {
        if let Some(raw) = &h.ssh_port_raw {
            eprintln!(
                "warning: {}: ssh_port = {raw} for {} is not a valid port; using 22 and keeping the value as written",
                path.display(),
                h.host
            );
        }
    }
    hosts
}

/// Insert-or-update a host in the remembered set (dedup by host), then persist.
/// Idempotent on a repeat bootstrap of the same host. Returns the path written.
/// trace:STORY-537 | ai:claude
pub fn remember_host(new: KnownHost) -> Result<PathBuf> {
    let path = known_hosts_path().context("cannot resolve home dir for remotes.toml")?;
    let mut hosts = load_known_hosts();
    if let Some(existing) = hosts.iter_mut().find(|h| h.host == new.host) {
        // Update label/port when the new bootstrap learned a working route.
        if new.label.is_some() {
            existing.label = new.label.clone();
        }
        if new.ssh_port.is_some() {
            existing.ssh_port = new.ssh_port;
            existing.ssh_port_raw = None;
        }
    } else {
        hosts.push(new);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(&path, serialize_known_hosts(&hosts))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

// ───────────────────────────── git plumbing ─────────────────────────────

/// Run `git -C <root> remote add origin <url>`, then `git -C <root> push -u
/// origin <branch>`. Returns Ok(()) only when both succeed.
/// trace:STORY-537 | ai:claude
fn add_origin_and_push(project_root: &Path, url: &str, branch: &str) -> Result<()> {
    // trace:TASK-2270 | ai:claude
    let add = aida_core::git_ops::output_healing_config_lock(
        project_root,
        || {
            let mut cmd = Command::new("git");
            cmd.arg("-C").arg(project_root);
            cmd
        },
        &["remote", "add", "origin", url],
    )
    .context("invoking git remote add origin")?;
    if !add.status.success() {
        anyhow::bail!(
            "`git remote add origin {url}` failed: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        );
    }
    aida_core::git_ops::clear_sandbox_config_lock(project_root);
    let mut push = Command::new("git");
    push.arg("-C").arg(project_root);
    // trace:BUG-2119 | ai:claude
    crate::gitlab_project_create::configure_git_remote_credentials(
        &mut push,
        project_root,
        "origin",
        Some(url),
    );
    let push = push
        .args(["push", "-u", "origin", branch])
        .status()
        .context("invoking git push -u origin")?;
    if !push.success() {
        anyhow::bail!("`git push -u origin {branch}` failed");
    }
    aida_core::git_ops::repair_push_upstream(project_root, "origin", Some(branch), branch);
    Ok(())
}

/// True when AIDA is interactive (both stdin and stdout are a TTY). The flow
/// only prompts when interactive; otherwise it prints the manual recipe.
fn is_interactive() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

// trace:TASK-3965 | ai:claude
fn is_on_path(bin: &str) -> bool {
    crate::version_probe_available(bin)
}

fn current_branch(project_root: &Path) -> String {
    Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        })
        .filter(|b| !b.is_empty() && b != "HEAD")
        .unwrap_or_else(|| "main".to_string())
}

fn has_origin(project_root: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["remote", "get-url", "origin"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn origin_url(project_root: &Path) -> String {
    Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn prompt_line(prompt: &str) -> Result<String> {
    use std::io::Write;
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

// ───────────────────────────── command entry points ─────────────────────

/// `aida remote attach <url>` — wire an existing repo's URL as origin and push
/// the code leg. The clean-degradation target for corporate GitLab. The store
/// leg is synced by a follow-up `aida push`; we only own the code leg + origin
/// wiring here so the module stays store-agnostic. trace:STORY-537 | ai:claude
pub fn handle_remote_attach(project_root: &Path, url: &str) -> Result<()> {
    if has_origin(project_root) {
        anyhow::bail!(
            "origin already set — remove it first with `git remote remove origin` if you mean to re-point it"
        );
    }
    let branch = current_branch(project_root);
    add_origin_and_push(project_root, url, &branch)?;
    println!("Attached origin {url} and pushed {branch}.");
    println!("Run `aida push` to sync the aida-store leg too.");
    Ok(())
}

/// `aida remote create` — the guided bootstrap. Non-interactive prints the
/// recipe and exits cleanly; interactive walks the forge menu. The
/// `--attach <url>` / `--github` / `--gitlab <host>` flags pre-select a route
/// so the flow stays scriptable. trace:STORY-537 | ai:claude
pub fn handle_remote_create(
    project_root: &Path,
    attach: Option<&str>,
    github: bool,
    gitlab_host: Option<&str>,
    private: bool,
) -> Result<()> {
    if has_origin(project_root) {
        let url = origin_url(project_root);
        println!("origin already set ({url}). Nothing to do — `aida push` will sync it.");
        return Ok(());
    }

    let repo_name = default_repo_name(project_root);
    let branch = current_branch(project_root);

    // Pre-selected route via flag — works with or without a TTY (scriptable).
    if let Some(url) = attach {
        return handle_remote_attach(project_root, url);
    }
    if github {
        return create_via_github(project_root, &repo_name, private);
    }
    if let Some(host) = gitlab_host {
        return create_via_gitlab_ssh(project_root, host, &repo_name, &branch, private);
    }

    // No pre-selected route and no TTY → print the recipe and exit 0.
    if !is_interactive() {
        println!("{}", manual_recipe(&repo_name, &branch));
        return Ok(());
    }

    interactive_menu(project_root, &repo_name, &branch, private)
}

fn create_via_github(project_root: &Path, repo_name: &str, private: bool) -> Result<()> {
    if !is_on_path("gh") {
        anyhow::bail!(
            "GitHub CLI (`gh`) is not on PATH — install it (https://cli.github.com) or use \
             `aida remote attach <url>` after creating the repo in the GitHub UI."
        );
    }
    let args = gh_repo_create_args(repo_name, private);
    // `gh repo create … --source .` operates on the repo at the current dir.
    let status = Command::new("gh")
        .args(&args)
        .current_dir(project_root)
        .status()
        .context("invoking gh repo create")?;
    if !status.success() {
        anyhow::bail!("`gh repo create` failed — check `gh auth status` and try again");
    }
    println!("Created GitHub repo and pushed code. Run `aida push` to sync the aida-store leg.");
    Ok(())
}

fn create_via_gitlab_ssh(
    project_root: &Path,
    host: &str,
    repo_name: &str,
    branch: &str,
    _private: bool,
) -> Result<()> {
    // Use a remembered SSH port for this host if we have one.
    let known = load_known_hosts();
    let port = known
        .iter()
        .find(|h| h.host == host)
        .and_then(|h| h.ssh_port);

    let namespace = if is_interactive() {
        prompt_line(&format!(
            "GitLab namespace (user/group) on {host} [press Enter for your default]: "
        ))?
    } else {
        String::new()
    };

    let url = gitlab_ssh_origin_url(host, port, &namespace, repo_name);
    println!("Push-to-create on {host} via SSH:");
    println!("  origin = {url}");
    match add_origin_and_push(project_root, &url, branch) {
        Ok(()) => {
            // Remember the host (+ port) for next time.
            let _ = remember_host(KnownHost {
                host: host.to_string(),
                label: None,
                ssh_port: port,
                ssh_port_raw: None,
            });
            println!("Wired origin + pushed {branch}. Run `aida push` to sync the aida-store leg.");
            Ok(())
        }
        Err(e) => {
            // Degrade cleanly — clean up the half-wired origin, show the
            // attach-existing fallback (corporate case).
            let _ = Command::new("git")
                .arg("-C")
                .arg(project_root)
                .args(["remote", "remove", "origin"])
                .status();
            eprintln!("{}", attach_fallback_hint(host, repo_name));
            Err(e.context("push-to-create over SSH failed"))
        }
    }
}

fn interactive_menu(
    project_root: &Path,
    repo_name: &str,
    branch: &str,
    private: bool,
) -> Result<()> {
    println!("No `origin` remote. Where should I create one?\n");
    let known = load_known_hosts();
    let mut idx = 1;
    println!("  {idx}) GitHub (via gh)");
    let github_choice = idx;
    idx += 1;
    let mut host_choices: Vec<(usize, KnownHost)> = Vec::new();
    for h in &known {
        let label = h.label.clone().unwrap_or_else(|| h.host.clone());
        println!("  {idx}) {label} ({})", h.host);
        host_choices.push((idx, h.clone()));
        idx += 1;
    }
    let other_gitlab_choice = idx;
    println!("  {idx}) Other GitLab host (push-to-create over SSH)");
    idx += 1;
    let attach_choice = idx;
    println!("  {idx}) Attach an existing URL (created elsewhere)");

    let answer = prompt_line("\nChoice: ")?;
    let choice: usize = answer.parse().unwrap_or(0);

    if choice == github_choice {
        return create_via_github(project_root, repo_name, private);
    }
    if let Some((_, h)) = host_choices.iter().find(|(n, _)| *n == choice) {
        return create_via_gitlab_ssh(project_root, &h.host, repo_name, branch, private);
    }
    if choice == other_gitlab_choice {
        let host = prompt_line("GitLab host (e.g. gitlab.example.com): ")?;
        if host.is_empty() {
            anyhow::bail!("no host given");
        }
        let port_in = prompt_line("SSH port [Enter for 22]: ")?;
        if !port_in.is_empty() {
            if let Ok(p) = port_in.parse::<u16>() {
                let _ = remember_host(KnownHost {
                    host: host.clone(),
                    label: None,
                    ssh_port: Some(p),
                    ssh_port_raw: None,
                });
            }
        }
        return create_via_gitlab_ssh(project_root, &host, repo_name, branch, private);
    }
    if choice == attach_choice {
        let url = prompt_line("Existing repo URL: ")?;
        if url.is_empty() {
            anyhow::bail!("no URL given");
        }
        return handle_remote_attach(project_root, &url);
    }
    anyhow::bail!("no valid choice — aborting");
}

// ───────────────────────────── remote drift status ──────────────────────

/// Branches that must stay byte-identical across every hub: the code trunk and
/// the orphan requirement store. If these diverge across remotes, the shared
/// substrate has forked.
// trace:TASK-1095 | ai:claude
const DRIFT_BRANCHES: [&str; 2] = ["main", "aida-store"];

/// One remote's standing for a branch: its current head (via `ls-remote`, no
/// object transfer) and how far the local branch is ahead/behind it.
struct RemoteBranchStanding {
    remote: String,
    head: Option<String>,
    ahead_behind: Option<(u32, u32)>,
    /// Commits on this hub's tip that no other hub has — the signature of a
    /// clone pushing to this hub only, bypassing the mirror.
    // trace:TASK-B6B1278890774EF993D2EBC327862470-120 | ai:claude
    only_here: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteBranchDrift {
    InSync,
    Behind(Vec<RemoteBehindHint>),
    Diverged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteBehindHint {
    remote: String,
    commits: u32,
    source_remote: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteReleaseStanding {
    pub(crate) remote: String,
    pub(crate) tag_head: Option<String>,
    pub(crate) gitlab_release_url: Option<String>,
    pub(crate) gitlab_release_exists: Option<bool>,
}

fn classify_remote_branch_drift(standings: &[RemoteBranchStanding]) -> RemoteBranchDrift {
    let present: Vec<&RemoteBranchStanding> =
        standings.iter().filter(|s| s.head.is_some()).collect();
    let absent = standings.len() - present.len();
    if absent > 0 {
        return if present.is_empty() {
            RemoteBranchDrift::InSync
        } else {
            RemoteBranchDrift::Diverged
        };
    }

    let mut heads: Vec<&String> = present.iter().filter_map(|s| s.head.as_ref()).collect();
    heads.sort();
    heads.dedup();
    if heads.len() <= 1 {
        return RemoteBranchDrift::InSync;
    }

    // trace:BUG-836 | ai:codex
    // A mirror that is strictly fast-forwardable from the local/canonical tip is
    // lagging, not divergent. Two-sided local-vs-remote history is still drift.
    let up_to_date: Vec<&RemoteBranchStanding> = present
        .iter()
        .copied()
        .filter(|s| matches!(s.ahead_behind, Some((0, 0))))
        .collect();
    if up_to_date.is_empty() {
        return RemoteBranchDrift::Diverged;
    }
    let source_remote = up_to_date
        .iter()
        .find(|s| s.remote == "origin")
        .or_else(|| up_to_date.first())
        .map(|s| s.remote.clone())
        .unwrap_or_else(|| "origin".to_string());

    let mut hints = Vec::new();
    for s in present {
        match s.ahead_behind {
            Some((ahead, 0)) if ahead > 0 => hints.push(RemoteBehindHint {
                remote: s.remote.clone(),
                commits: ahead,
                source_remote: source_remote.clone(),
            }),
            Some((0, 0)) => {}
            _ => return RemoteBranchDrift::Diverged,
        }
    }

    if hints.is_empty() {
        RemoteBranchDrift::Diverged
    } else {
        RemoteBranchDrift::Behind(hints)
    }
}

fn remote_branch_verdict(drift: &RemoteBranchDrift) -> String {
    match drift {
        RemoteBranchDrift::Diverged => {
            format!("{} DIVERGED", crate::glyph(crate::glyphs::Glyph::Cross))
        }
        RemoteBranchDrift::Behind(hints) => {
            let commits = hints.iter().map(|h| h.commits).max().unwrap_or(0);
            format!(
                "⇡ BEHIND ({commits} commit{})",
                if commits == 1 { "" } else { "s" }
            )
        }
        RemoteBranchDrift::InSync => {
            format!("{} in sync", crate::glyph(crate::glyphs::Glyph::Check))
        }
    }
}

/// Count, per hub, the store commits its tracking ref carries that no other
/// hub's does. Read-only; leaves `only_here` as `None` when a tracking ref is
/// missing (fetch failed) so the hint never guesses.
// trace:TASK-B6B1278890774EF993D2EBC327862470-120 | ai:claude
fn fill_hub_only_commits(
    project_root: &Path,
    branch: &str,
    standings: &mut [RemoteBranchStanding],
) {
    let refs: Vec<String> = standings
        .iter()
        .map(|s| format!("refs/remotes/{}/{branch}", s.remote))
        .collect();
    for (i, s) in standings.iter_mut().enumerate() {
        let mut args = vec!["rev-list", "--count", refs[i].as_str(), "--not"];
        args.extend(
            refs.iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, r)| r.as_str()),
        );
        s.only_here = git_out(project_root, &args).and_then(|o| o.trim().parse().ok());
    }
}

/// When `aida-store` diverged because some hub carries commits no other hub
/// has, name that hub and suggest scheduling the reconcile from a clone that
/// can reach every hub (STORY-HOME-097 automates this).
// trace:TASK-B6B1278890774EF993D2EBC327862470-120 | ai:claude
fn store_bypass_hint_lines(
    branch_reports: &[(String, Vec<RemoteBranchStanding>, RemoteBranchDrift)],
) -> Vec<String> {
    let Some((_, standings, _)) = branch_reports.iter().find(|(branch, _, drift)| {
        branch == STORE_BRANCH && matches!(drift, RemoteBranchDrift::Diverged)
    }) else {
        return Vec::new();
    };
    let hubs: Vec<(&str, u32)> = standings
        .iter()
        .filter_map(|s| match s.only_here {
            Some(n) if n > 0 => Some((s.remote.as_str(), n)),
            _ => None,
        })
        .collect();
    if hubs.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for (hub, n) in &hubs {
        lines.push(format!(
            "{} {hub} has {n} {STORE_BRANCH} commit{} no other hub has: a clone is pushing the",
            crate::glyph(crate::glyphs::Glyph::Warning),
            if *n == 1 { "" } else { "s" }
        ));
        lines.push(format!("  store to {hub} only, bypassing the mirror."));
    }
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    lines.push(
        "  If that clone must not push to every hub, declare its hubs there (`aida remote"
            .to_string(),
    );
    lines.push(
        "  push-hubs <hub>`) and mark one clone that reaches every hub as the bridge:".to_string(),
    );
    lines.push(
        "    aida remote bridge --enable   (reconciles every hub hourly on the schedule tick)"
            .to_string(),
    );
    lines
}

fn remote_status_guidance_lines(
    branch_reports: &[(String, Vec<RemoteBranchStanding>, RemoteBranchDrift)],
    release_tag: Option<&str>,
    release_standings: &[RemoteReleaseStanding],
) -> Vec<String> {
    let any_diverged = branch_reports
        .iter()
        .any(|(_, _, drift)| matches!(drift, RemoteBranchDrift::Diverged));
    let any_behind = branch_reports
        .iter()
        .any(|(_, _, drift)| matches!(drift, RemoteBranchDrift::Behind(_)));

    if any_diverged {
        let mut lines = vec![
            format!(
                "{} remotes disagree on a shared branch. For `aida-store`, run `aida remote reconcile`",
                crate::glyph(crate::glyphs::Glyph::Cross)
            ),
            "  (dry-run plan; add --execute to union-merge and push every hub). For code"
                .to_string(),
            "  branches, merge the divergent tips and push to every remote — never".to_string(),
            "  force-push a shared branch to resolve.".to_string(),
        ];
        lines.extend(store_bypass_hint_lines(branch_reports));
        return lines;
    }

    if any_behind {
        let mut lines = vec![
            "⇡ one or more mirror remotes are behind but fast-forwardable. Push the canonical tip:"
                .to_string(),
        ];
        for (branch, _, drift) in branch_reports {
            if let RemoteBranchDrift::Behind(hints) = drift {
                for h in hints {
                    lines.push(format!(
                        "  git push {} {}/{}:{}",
                        h.remote, h.source_remote, branch, branch
                    ));
                }
            }
        }
        return lines;
    }

    if let Some(tag) = release_tag {
        let missing_tags: Vec<&RemoteReleaseStanding> = release_standings
            .iter()
            .filter(|s| s.tag_head.is_none())
            .collect();
        let missing_releases: Vec<&RemoteReleaseStanding> = release_standings
            .iter()
            .filter(|s| matches!(s.gitlab_release_exists, Some(false)))
            .collect();
        if !missing_tags.is_empty() || !missing_releases.is_empty() {
            let mut lines = vec![format!(
                "{} release drift detected for {tag}.",
                crate::glyph(crate::glyphs::Glyph::Warning)
            )];
            for s in missing_tags {
                lines.push(format!("  git push {} {tag}", s.remote));
            }
            for s in missing_releases {
                lines.push(format!(
                    "  GitLab release missing on {} — rerun the mirrored tag pipeline",
                    s.remote
                ));
            }
            return lines;
        }
    }

    vec![format!(
        "{} all remotes agree on every shared branch and release tag.",
        crate::glyph(crate::glyphs::Glyph::Check)
    )]
}

pub(crate) fn latest_local_release_tag(project_root: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["tag", "--list", "v[0-9]*", "--sort=-v:refname"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// trace:BUG-2119 | ai:antigravity
pub(crate) fn remote_tag_head(project_root: &Path, remote: &str, tag: &str) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(project_root);
    crate::gitlab_project_create::configure_git_remote_credentials(
        &mut cmd,
        project_root,
        remote,
        None,
    );
    let out = cmd
        .args(["ls-remote", "--refs", remote, &format!("refs/tags/{tag}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .map(str::to_string)
}

pub(crate) fn gitlab_release_api_url(remote_url: &str, tag: &str) -> Option<String> {
    let trimmed = remote_url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let (host, path, strip_ssh_port) = if let Some(rest) = trimmed.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        (host, path, false)
    } else {
        let strip_ssh_port = trimmed.starts_with("ssh://");
        let after_scheme = trimmed.split_once("://").map(|(_, r)| r).unwrap_or(trimmed);
        let after_user = after_scheme
            .split_once('@')
            .map(|(_, r)| r)
            .unwrap_or(after_scheme);
        let (host, path) = after_user.split_once('/')?;
        (host, path, strip_ssh_port)
    };
    let host = if strip_ssh_port {
        host.split_once(':').map(|(h, _)| h).unwrap_or(host)
    } else {
        host
    };
    if !host.to_ascii_lowercase().contains("gitlab") {
        return None;
    }
    let encoded_path = path.trim_start_matches('/').replace('/', "%2F");
    Some(format!(
        "https://{host}/api/v4/projects/{encoded_path}/releases/{tag}"
    ))
}

/// `AIDA_GITLAB_TOKEN`, else `GITLAB_TOKEN`, with the variable it came from.
/// Neither is tied to a host, so callers try glab's host-scoped token first.
// trace:BUG-1972 | ai:claude
fn gitlab_release_token_from_env() -> Option<(&'static str, String)> {
    ["AIDA_GITLAB_TOKEN", "GITLAB_TOKEN"]
        .into_iter()
        .find_map(|var| {
            std::env::var(var)
                .ok()
                .map(|token| token.trim().to_string())
                .filter(|token| !token.is_empty())
                .map(|token| (var, token))
        })
}

fn gitlab_host_from_api_url(api_url: &str) -> Option<String> {
    let after_scheme = api_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(api_url);
    after_scheme
        .split('/')
        .next()
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(|host| host.split_once(':').map(|(h, _)| h).unwrap_or(host))
        .map(|host| host.to_ascii_lowercase())
}

fn glab_config_path() -> Option<PathBuf> {
    // trace:TASK-1513 | ai:claude
    // trace:TASK-1553 | ai:codex
    aida_core::home::config_dir().map(|dir| {
        #[cfg(test)]
        crate::test_home::assert_hermetic(&dir);
        dir.join("glab-cli").join("config.yml")
    })
}

fn gitlab_release_token_from_glab_config_for_host(host: &str) -> Option<String> {
    let path = glab_config_path()?;
    let body = std::fs::read_to_string(path).ok()?;
    gitlab_release_token_from_glab_config_body(host, &body)
}

/// The token a glab `config.yml` body stores for `host`. Keys compare
/// case-insensitively with any `:port` and trailing dot dropped, so a key
/// `host:port` matches every port on that host; the first matching key wins.
// trace:BUG-1972 | ai:claude
fn gitlab_release_token_from_glab_config_body(host: &str, body: &str) -> Option<String> {
    let yaml: serde_yaml::Value = serde_yaml::from_str(body).ok()?;
    let host_key = host.to_ascii_lowercase();
    let hosts = yaml.get("hosts")?.as_mapping()?;
    for (key, value) in hosts {
        let Some(config_host) = key.as_str() else {
            continue;
        };
        // A key may carry a port or a trailing dot; the host never does.
        // trace:BUG-1972 | ai:claude
        let config_host = config_host.trim().to_ascii_lowercase();
        let config_host = config_host
            .split_once(':')
            .map_or(config_host.as_str(), |(h, _)| h);
        if config_host.trim_end_matches('.') != host_key.trim_end_matches('.') {
            continue;
        }
        return value
            .get("token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string);
    }
    None
}

/// Where a GitLab token came from.
// trace:BUG-1972 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitlabTokenSource {
    /// The token `glab auth login --hostname <host>` stored for this host.
    GlabHost,
    /// An env var (`AIDA_GITLAB_TOKEN` / `GITLAB_TOKEN`) that names no host.
    Env(&'static str),
}

/// The GitLab token for `host`: the host-scoped token `glab auth login`
/// stored, else `AIDA_GITLAB_TOKEN` / `GITLAB_TOKEN`. The host-scoped token
/// wins so an env token minted for one GitLab (say gitlab.com) is never sent
/// to another host that has its own login; the env token is only a fallback,
/// and [`GitlabTokenSource::Env`] lets the caller say so. Backs the
/// create-if-missing project fallback.
// trace:STORY-1656 | ai:claude
// trace:BUG-1972 | ai:claude
pub(crate) fn gitlab_token_for_host(host: &str) -> Option<(String, GitlabTokenSource)> {
    if let Some(token) = gitlab_release_token_from_glab_config_for_host(&host.to_ascii_lowercase())
    {
        return Some((token, GitlabTokenSource::GlabHost));
    }
    gitlab_release_token_from_env().map(|(var, token)| (token, GitlabTokenSource::Env(var)))
}

/// The token for a GitLab release-API read, by the same host-scoped-first
/// order as [`gitlab_token_for_host`]. A URL with no parsable host can only
/// use the env token. The probe is a silent background read, so the env
/// fallback is not announced here.
// trace:TASK-1223 | ai:codex
// trace:BUG-1972 | ai:claude
fn gitlab_release_token_for_api_url(api_url: &str) -> Option<String> {
    match gitlab_host_from_api_url(api_url) {
        Some(host) => gitlab_token_for_host(&host).map(|(token, _)| token),
        None => gitlab_release_token_from_env().map(|(_, token)| token),
    }
}

fn gitlab_release_body_exists(tag: &str, body: &str) -> Option<bool> {
    // external-prose-classifier: remote_create::gitlab_release_body_exists
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    if let Some(message) = json.get("message").and_then(|v| v.as_str()) {
        let normalized = message.to_ascii_lowercase();
        if normalized.contains("404") || normalized.contains("not found") {
            return Some(false);
        }
    }
    // trace:BUG-1137 | ai:codex
    // GitLab's release endpoint reports uploaded artifacts under `assets.links`
    // when releases are created by `glab release create`; the release object
    // itself, keyed by `tag_name`, is the existence signal.
    let Some(object) = json.as_object() else {
        return None;
    };
    if object
        .get("tag_name")
        .and_then(|v| v.as_str())
        .is_some_and(|release_tag| release_tag == tag)
    {
        return Some(true);
    }
    if object.contains_key("tag_name") {
        return Some(true);
    }
    None
}

// trace:BUG-2004 | ai:antigravity
pub(crate) fn gitlab_release_exists(api_url: &str, tag: &str) -> Option<bool> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "--silent",
        "--show-error",
        "--max-time",
        "10",
        "--write-out",
        "\n%{http_code}",
    ]);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let token = gitlab_release_token_for_api_url(api_url);
    let out = if let Some(token) = token {
        cmd.args(["-H", "@-"]);
        cmd.stdin(std::process::Stdio::piped());
        let mut child = cmd.arg(api_url).spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let header = format!("PRIVATE-TOKEN: {token}\n");
            if stdin.write_all(header.as_bytes()).is_err() {
                drop(stdin);
                let _ = child.wait();
                return None;
            }
            drop(stdin);
        }
        child.wait_with_output().ok()?
    } else {
        cmd.stdin(std::process::Stdio::null());
        cmd.arg(api_url).output().ok()?
    };
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (body, status) = stdout.trim_end().rsplit_once('\n')?;
    let status_code = status.trim().parse::<u16>().ok()?;
    if (200..300).contains(&status_code) {
        Some(gitlab_release_body_exists(tag, body).unwrap_or(true))
    } else if status_code == 404 {
        Some(false)
    } else {
        None
    }
}

pub(crate) fn collect_release_standings(
    project_root: &Path,
    remotes: &[String],
    tag: &str,
) -> Vec<RemoteReleaseStanding> {
    remotes
        .iter()
        .map(|remote| {
            let tag_head = remote_tag_head(project_root, remote, tag);
            let gitlab_release_url = aida_core::git_ops::remote_url(project_root, remote)
                .and_then(|url| gitlab_release_api_url(&url, tag));
            let gitlab_release_exists = gitlab_release_url
                .as_deref()
                .and_then(|url| gitlab_release_exists(url, tag));
            RemoteReleaseStanding {
                remote: remote.clone(),
                tag_head,
                gitlab_release_url,
                gitlab_release_exists,
            }
        })
        .collect()
}

/// `aida remote status` — read-only drift readout across all configured
/// remotes. Best-effort refresh, then compare each remote's tip for the shared
/// branches; exit 2 only when tips genuinely diverge so the command can gate a
/// hook or CI without treating a fast-forwardable mirror lag as reconciliation
/// work. Never writes to a remote.
// trace:TASK-1095 | ai:claude
pub fn handle_remote_status(project_root: &Path, json: bool, no_fetch: bool) -> Result<()> {
    // Remote drift is not the only store-sync hazard: a failed store pull can
    // leave the worktree on a disposable rebase HEAD. trace:BUG-1229 | ai:codex
    let store_path = project_root.join(".aida-store");
    let store_worktree_issue = aida_core::git_ops::store_worktree_issue(&store_path);
    // Compare only real remotes. Skip the `all` fan-out pseudo-remote (a single
    // name with multiple push URLs) — comparing it against its own members is
    // noise, not drift.
    let remotes: Vec<String> = aida_core::git_ops::list_remotes(project_root)
        .into_iter()
        .filter(|r| r != "all")
        .collect();

    if remotes.len() < 2 {
        let msg = format!(
            "Only {} remote(s) configured — nothing to drift against.",
            remotes.len()
        );
        if json {
            println!(
                "{}",
                serde_json::json!({ "remotes": remotes, "branches": [], "diverged": false, "store_worktree_issue": store_worktree_issue, "note": msg })
            );
        } else {
            println!("{msg}");
            if let Some(issue) = store_worktree_issue {
                println!("{} {issue}", crate::glyph(crate::glyphs::Glyph::Warning));
            }
        }
        return Ok(());
    }

    // Best-effort refresh so ahead/behind reflects reality. A fetch failure
    // (offline, corporate-blocked remote) is a warning, not a hard error — we
    // fall back to whatever tracking refs exist. Read-only: fetch never writes
    // to the remote.
    if !no_fetch {
        for r in &remotes {
            for b in &DRIFT_BRANCHES {
                let mut fetch = Command::new("git");
                fetch.arg("-C").arg(project_root);
                // trace:BUG-2119 | ai:claude
                crate::gitlab_project_create::configure_git_remote_credentials(
                    &mut fetch,
                    project_root,
                    r,
                    None,
                );
                let ok = fetch
                    .args(["fetch", "--quiet", r, b])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                if !ok && !json {
                    eprintln!(
                        "  {} could not fetch {r}/{b} — comparing against stale refs",
                        crate::glyph(crate::glyphs::Glyph::Warning)
                    );
                }
            }
        }
    }

    let mut any_diverged = false;
    let mut any_behind = false;
    // (branch, standings, drift) per branch.
    let mut branch_reports: Vec<(String, Vec<RemoteBranchStanding>, RemoteBranchDrift)> =
        Vec::new();

    for b in &DRIFT_BRANCHES {
        let mut standings = Vec::new();
        for r in &remotes {
            let head = remote_branch_head(project_root, r, b);
            let ahead_behind =
                aida_core::git_ops::ahead_behind(project_root, b, &format!("{r}/{b}"));
            standings.push(RemoteBranchStanding {
                remote: r.clone(),
                head,
                ahead_behind,
                only_here: None,
            });
        }
        let drift = classify_remote_branch_drift(&standings);
        if *b == STORE_BRANCH && drift == RemoteBranchDrift::Diverged {
            fill_hub_only_commits(project_root, b, &mut standings);
        }
        match drift {
            RemoteBranchDrift::Diverged => any_diverged = true,
            RemoteBranchDrift::Behind(_) => any_behind = true,
            RemoteBranchDrift::InSync => {}
        }
        branch_reports.push((b.to_string(), standings, drift));
    }
    // trace:STORY-1048 | ai:codex
    let release_tag = latest_local_release_tag(project_root);
    let release_standings = release_tag
        .as_deref()
        .map(|tag| collect_release_standings(project_root, &remotes, tag))
        .unwrap_or_default();
    let release_tag_missing = release_tag
        .as_ref()
        .is_some_and(|_| release_standings.iter().any(|s| s.tag_head.is_none()));
    let gitlab_release_missing = release_standings
        .iter()
        .any(|s| matches!(s.gitlab_release_exists, Some(false)));

    if json {
        let branches: Vec<serde_json::Value> = branch_reports
            .iter()
            .map(|(branch, standings, drift)| {
                let rows: Vec<serde_json::Value> = standings
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "remote": s.remote,
                            "head": s.head,
                            "local_ahead": s.ahead_behind.map(|(a, _)| a),
                            "local_behind": s.ahead_behind.map(|(_, b)| b),
                            "only_on_this_hub": s.only_here,
                        })
                    })
                    .collect();
                let behind: Vec<serde_json::Value> = match drift {
                    RemoteBranchDrift::Behind(hints) => hints
                        .iter()
                        .map(|h| {
                            serde_json::json!({
                                "remote": h.remote,
                                "commits": h.commits,
                                "source_remote": h.source_remote,
                            })
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                serde_json::json!({
                    "branch": branch,
                    "state": match drift {
                        RemoteBranchDrift::InSync => "in_sync",
                        RemoteBranchDrift::Behind(_) => "behind",
                        RemoteBranchDrift::Diverged => "diverged",
                    },
                    "diverged": matches!(drift, RemoteBranchDrift::Diverged),
                    "behind": behind,
                    "remotes": rows
                })
            })
            .collect();
        let release = release_tag.as_ref().map(|tag| {
            let remotes: Vec<serde_json::Value> = release_standings
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "remote": s.remote,
                        "tag_head": s.tag_head,
                        "gitlab_release_url": s.gitlab_release_url,
                        "gitlab_release_exists": s.gitlab_release_exists,
                    })
                })
                .collect();
            serde_json::json!({
                "tag": tag,
                "missing_tag": release_tag_missing,
                "missing_gitlab_release": gitlab_release_missing,
                "remotes": remotes
            })
        });
        println!(
            "{}",
            serde_json::json!({
                "remotes": remotes,
                "branches": branches,
                "release": release,
                "diverged": any_diverged,
                "behind": any_behind,
                "release_drift": release_tag_missing || gitlab_release_missing,
                "store_worktree_issue": store_worktree_issue
            })
        );
    } else {
        println!("Remote sync status  ({})", remotes.join(", "));
        if let Some(issue) = store_worktree_issue {
            println!("{} {issue}", crate::glyph(crate::glyphs::Glyph::Warning));
        }
        for (branch, standings, drift) in &branch_reports {
            let verdict = remote_branch_verdict(drift);
            println!();
            println!("{branch:<16} {verdict}");
            for s in standings {
                // `+ahead / -behind` of local vs this remote (ASCII: no down-arrow
                // glyph in the theme, and +/- reads naturally to git users).
                let ab = match s.ahead_behind {
                    Some((a, b)) => format!("+{a}/-{b}"),
                    None => "?".to_string(),
                };
                let head = s
                    .head
                    .as_deref()
                    .map(|h| h.chars().take(12).collect::<String>())
                    .unwrap_or_else(|| "absent".to_string());
                println!("  {:<12} {:<10} {}", s.remote, ab, head);
            }
        }
        if let Some(tag) = release_tag.as_deref() {
            println!();
            let release_verdict = if release_tag_missing || gitlab_release_missing {
                format!("{} drift", crate::glyph(crate::glyphs::Glyph::Warning))
            } else {
                format!("{} in sync", crate::glyph(crate::glyphs::Glyph::Check))
            };
            println!("{:<16} {release_verdict}", format!("release {tag}"));
            for s in &release_standings {
                let head = s
                    .tag_head
                    .as_deref()
                    .map(|h| h.chars().take(12).collect::<String>())
                    .unwrap_or_else(|| "absent".to_string());
                let release = match s.gitlab_release_exists {
                    Some(true) => "release ok",
                    Some(false) => "release missing",
                    None if s.gitlab_release_url.is_some() => "release unknown",
                    None => "",
                };
                println!("  {:<12} {:<12} {}", s.remote, head, release);
            }
        }
        println!();
        for line in remote_status_guidance_lines(
            &branch_reports,
            release_tag.as_deref(),
            &release_standings,
        ) {
            println!("{line}");
        }
    }

    if any_diverged || release_tag_missing || gitlab_release_missing {
        // Non-zero so a pre-push hook / CI step can gate on this.
        std::process::exit(2);
    }
    Ok(())
}

// ───────────────────────── code-leg mirror fan-out ────────────────────────
//
// `aida remote mirror <name>` + the pre-push hook it installs. The store leg
// already fans out via `[store.sync] mirror_remotes`; the CODE leg is pushed
// by plain git, so a raw `git push origin main` reaches only one hub. The
// hook is a thin POSIX shim calling `aida remote mirror-push` so the fan-out
// logic stays in tested Rust. Native multi-pushurl (`git remote set-url
// --add --push`) is deliberately NOT used: it would fan out the store branch
// too, and while the store is intentionally diverged across hubs that leg is
// non-fast-forward and would break `aida db sync`. The hook skips the store
// branch instead.
// trace:TASK-1097 | ai:claude

/// Marker line the installer looks for to recognize (and refresh) its own
/// pre-push hook without clobbering a user's custom one.
const MIRROR_HOOK_MARKER: &str = "aida remote mirror-push";

/// First line of the generated hook's comment banner. The doctor
/// `mirror-hook-drift` scan recognizes AIDA's own hook by THIS line, not by
/// `MIRROR_HOOK_MARKER`: the installer tells owners of a custom pre-push
/// hook to paste the marker line (`aida remote mirror-push "$1" || true`)
/// into their hook, so the marker also matches hooks AIDA must never offer
/// to rewrite. Embedded in `mirror_pre_push_hook_script` so the generator
/// and the recognizer cannot drift apart.
// trace:BUG-1738 | ai:claude
pub(crate) const MIRROR_HOOK_HEADER: &str =
    "# Mirror fan-out pre-push hook — installed by `aida remote mirror`.";

/// The pre-push hook shim `aida remote mirror` installs. POSIX sh — git runs
/// hooks under /bin/sh. Captures the ref lines git feeds the hook once, runs
/// the TASK-1330 identity hygiene gate over them (fail-closed: a
/// non-allowlisted author/committer/Co-authored-by email refuses the push),
/// then pipes them to the mirror-push plumbing and exits 0 — the mirror leg
/// stays best-effort and can never block the origin push (even when `aida`
/// is not on PATH or an older binary lacks the hidden plumbing subcommand).
// trace:TASK-1330 | ai:claude
pub fn mirror_pre_push_hook_script() -> String {
    format!(
    "#!/bin/sh\n\
     {MIRROR_HOOK_HEADER}\n\
     # Fans each code ref pushed to origin out to every configured mirror hub\n\
     # ([store.sync] mirror_remotes in .aida/config.toml). Best-effort: a\n\
     # mirror failure warns and never blocks the push. Safe to delete;\n\
     # reinstall with `aida remote mirror <name>`.\n\
     unset GIT_DIR GIT_WORK_TREE\n\
     refs=$(cat)\n\
     {identity_gate}\
     # Git runs pre-push for dry-runs but omits the flag from the hook environment.\n\
     git_args=$(ps -p \"$PPID\" -o args= 2>/dev/null) || {{ echo \"mirror-push: could not inspect git arguments; skipped\" >&2; exit 0; }}\n\
     case \" $git_args \" in *\" --dry-run \"*|*\" -n \"*) mirror_dry_run=--dry-run ;; *) mirror_dry_run= ;; esac\n\
     # trace:BUG-1706 | ai:codex\n\
     if command -v aida >/dev/null 2>&1 && aida remote mirror-push --help >/dev/null 2>&1; then\n\
     \u{20} if [ -n \"$mirror_dry_run\" ]; then\n\
     \u{20} \u{20} printf '%s\\n' \"$refs\" | aida remote mirror-push \"$1\" --dry-run || true\n\
     \u{20} else\n\
     \u{20} \u{20} printf '%s\\n' \"$refs\" | aida remote mirror-push \"$1\" || true\n\
     \u{20} fi\n\
     fi\n\
     exit 0\n",
    identity_gate = crate::identity_gate::identity_gate_hook_lines()
    )
}

/// Parse the ref lines git feeds a pre-push hook on stdin
/// (`<local ref> <local sha> <remote ref> <remote sha>` per line) into the
/// refspecs to mirror. Skips the store branch (its fan-out is the store
/// leg's job and is intentionally non-fast-forward across hubs) and ref
/// deletions (a mirror hub keeping a branch is drift to reconcile, not
/// something to propagate silently). Pushes by SHA so each mirror gets
/// the proposed tip; callers must confirm origin accepted it before mirroring. Pure.
pub fn mirror_push_refspecs(ref_lines: &str) -> Vec<String> {
    ref_lines
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let _local_ref = it.next()?;
            let local_sha = it.next()?;
            let remote_ref = it.next()?;
            if remote_ref == format!("refs/heads/{STORE_BRANCH}") {
                return None;
            }
            // A deletion pushes the all-zeros sha.
            if local_sha.chars().all(|c| c == '0') {
                return None;
            }
            Some(format!("{local_sha}:{remote_ref}"))
        })
        .collect()
}

/// `aida remote mirror-push <pushed-remote>` — the hook's plumbing target.
/// Reads the pre-push ref lines from stdin and fans them out.
// trace:BUG-1706 | ai:codex
pub fn handle_remote_mirror_push(
    project_root: &Path,
    pushed_remote: &str,
    dry_run: bool,
) -> Result<()> {
    let mut ref_lines = String::new();
    use std::io::Read;
    std::io::stdin().lock().read_to_string(&mut ref_lines).ok();
    run_mirror_push(project_root, pushed_remote, &ref_lines, dry_run)
}

/// Fan the pushed refs out to every configured mirror hub. Every hub is
/// attempted; the report says what was mirrored or why a hub was skipped.
///
/// BUG-1676: this used to exit 0 silently in every skip case and after every
/// failure, so the hub-drift guard saw the mirror hours behind while the
/// usage log showed `mirror-push` "succeeding" in ~11 ms (those were pushes
/// to the mirror itself, which are no-ops). Now each skip names its reason on
/// stdout, and a mirror push that fails returns an error so the exit code is
/// non-zero. The pre-push hook shim runs this with `|| true`, so the
/// triggering origin push is still never blocked.
// trace:BUG-1676 | ai:claude
pub fn run_mirror_push(
    project_root: &Path,
    pushed_remote: &str,
    ref_lines: &str,
    dry_run: bool,
) -> Result<()> {
    // Only a push to origin fans out — a push to a mirror (including the
    // hook's own nested pushes) is a no-op, which also breaks recursion.
    if pushed_remote != "origin" {
        println!(
            "  mirror-push: push targets `{pushed_remote}`, not origin — nothing to mirror \
             (mirrors follow origin; a forge-side merge is mirrored by `aida pull` / \
             `aida remote mirror-sync`)"
        );
        return Ok(());
    }
    let refspecs = mirror_push_refspecs(ref_lines);
    if refspecs.is_empty() {
        println!(
            "  mirror-push: no code refs in this push — nothing to mirror (the store branch \
             and ref deletions are skipped by design)"
        );
        return Ok(());
    }
    let cfg = crate::read_store_sync_config(project_root).unwrap_or_default();
    let mirrors: Vec<&String> = cfg
        .mirror_remotes
        .iter()
        .filter(|m| *m != "origin")
        .collect();
    if mirrors.is_empty() {
        println!(
            "  mirror-push: no mirror hubs configured ([store.sync] mirror_remotes) — nothing to do"
        );
        return Ok(());
    }
    // A pre-push hook runs BEFORE origin accepts the update. Never publish
    // its proposed SHA unless origin already advertises that exact ref tip.
    // Missing/unreachable origin fails closed; post-push fan-out catches up later.
    // trace:BUG-1803 | ai:codex
    let refspecs: Vec<String> = refspecs
        .into_iter()
        .filter(|refspec| {
            let (sha, remote_ref) = refspec.split_once(':').unwrap();
            let accepted = git_out_remote(
                project_root,
                "origin",
                &["ls-remote", "--refs", "--", "origin", remote_ref],
            )
            .and_then(|out| {
                out.lines().find_map(|line| {
                    let (tip, name) = line.split_once('\t')?;
                    (name == remote_ref).then(|| tip.to_string())
                })
            });
            if accepted.as_deref() == Some(sha) {
                true
            } else {
                println!(
                    "  mirror-push: {remote_ref}@{sha} is not confirmed on origin — skipped; \
                     retry mirroring after origin accepts the push (mirror-sync catches up the default branch; aida push fans out accepted code branches)"
                );
                false
            }
        })
        .collect();
    if refspecs.is_empty() {
        return Ok(());
    }
    let warn = crate::glyph(crate::glyphs::Glyph::Warning);
    let mut failures: Vec<String> = Vec::new();
    // No push-hubs check here: `mirror_push_refspecs` never yields the store
    // branch, so this raw push only ever carries code refs.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    for mirror in mirrors {
        if !aida_core::git_ops::has_remote(project_root, mirror) {
            println!(
                "  mirror-push: mirror `{mirror}` is listed in [store.sync] mirror_remotes but is \
                 not a git remote here — skipped (`aida remote mirror {mirror} --url <url>`)"
            );
            continue;
        }
        let mut command = Command::new("git");
        command.arg("-C").arg(project_root).args([
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "--quiet",
        ]);
        // trace:BUG-2119 | ai:antigravity
        crate::gitlab_project_create::configure_git_remote_credentials(
            &mut command,
            project_root,
            mirror,
            None,
        );
        if dry_run {
            command.arg("--dry-run");
        }
        let out = command
            .arg(crate::git_arg_guard::END_OF_OPTIONS)
            .arg(mirror) // trace:BUG-1622 | ai:claude
            .args(&refspecs)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let action = if dry_run { "would mirror" } else { "mirrored" };
                println!(
                    "  {action} {} ref(s) → {mirror}: {}",
                    refspecs.len(),
                    refspecs
                        .iter()
                        .map(|r| mirror_refspec_label(r))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if dry_run {
                    let preview = String::from_utf8_lossy(&o.stdout);
                    if !preview.trim().is_empty() {
                        print!("{preview}");
                    }
                }
            }
            Ok(o) => {
                let detail = git_push_failure_detail(&String::from_utf8_lossy(&o.stderr));
                eprintln!(
                    "  {warn} mirror `{mirror}` push failed ({detail}); check drift with `aida remote status`"
                );
                failures.push(format!("{mirror}: {detail}"));
            }
            Err(e) => {
                eprintln!("  {warn} mirror `{mirror}` push failed: {e}");
                failures.push(format!("{mirror}: {e}"));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "mirror-push: {} mirror push(es) failed — {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

/// Pin post-push code fan-out to an observed canonical tip, fetching its
/// objects before pushing by SHA. Never reads the local branch.
// trace:BUG-1803 | ai:codex
pub(crate) fn origin_code_refspec(repo: &Path, branch: &str) -> Result<String> {
    let sha = remote_branch_head(repo, "origin", branch)
        .ok_or_else(|| anyhow::anyhow!("origin/{branch} is absent or unreachable"))?;
    let remote_ref = format!("refs/heads/{branch}");
    if git_out_remote(
        repo,
        "origin",
        &["fetch", "--quiet", "--", "origin", &remote_ref],
    )
    .is_none()
    {
        anyhow::bail!("could not fetch origin/{branch}; no code refs mirrored");
    }
    Ok(format!("{sha}:{remote_ref}"))
}

/// `<sha>:refs/heads/<branch>` → `<branch>@<short sha>` for a report line.
// trace:BUG-1676 | ai:claude
fn mirror_refspec_label(refspec: &str) -> String {
    match refspec.split_once(':') {
        Some((sha, target)) => format!(
            "{}@{}",
            target.strip_prefix("refs/heads/").unwrap_or(target),
            sha.chars().take(12).collect::<String>()
        ),
        None => refspec.to_string(),
    }
}

/// Surface git's diagnostic line (a rejected ref, an unreachable repo), not
/// its trailing advice prose.
// trace:BUG-1676 | ai:claude
pub(crate) fn git_push_failure_detail(stderr: &str) -> String {
    stderr
        .lines()
        .find(|l| {
            let l = l.trim_start();
            l.starts_with("fatal:") || l.starts_with("error:") || l.starts_with('!')
        })
        .or_else(|| stderr.lines().rfind(|l| !l.trim().is_empty()))
        .unwrap_or("push failed")
        .trim()
        .to_string()
}

/// BUG-1676: one hub's outcome for one branch in a mirror sync.
// trace:BUG-1676 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorSyncOutcome {
    /// The hub was moved to origin's tip (`from` is the hub's previous tip,
    /// `None` when the hub did not have the branch yet).
    Pushed { from: Option<String>, to: String },
    /// The hub already held origin's tip.
    UpToDate { sha: String },
    /// Origin does not have the branch, so there is nothing to mirror.
    NoSource,
    /// The push failed (unreachable hub, diverged branch, rejected ref).
    Failed(String),
}

/// BUG-1676: one row of a mirror-sync report.
// trace:BUG-1676 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorSyncRow {
    pub mirror: String,
    pub branch: String,
    pub outcome: MirrorSyncOutcome,
}

/// BUG-1676: what a mirror sync did, hub by hub and branch by branch, plus
/// the reasons it did nothing at all.
// trace:BUG-1676 | ai:claude
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MirrorSyncReport {
    pub rows: Vec<MirrorSyncRow>,
    /// Whole-sync/per-hub skip reasons and ignored local-only commits.
    pub skipped: Vec<String>,
}

impl MirrorSyncReport {
    pub fn failures(&self) -> Vec<&MirrorSyncRow> {
        self.rows
            .iter()
            .filter(|r| matches!(r.outcome, MirrorSyncOutcome::Failed(_)))
            .collect()
    }

    /// Plain-text report, one line per row and per skip reason.
    pub fn render(&self) -> String {
        let short = |s: &str| s.chars().take(12).collect::<String>();
        let mut out = String::new();
        for reason in &self.skipped {
            out.push_str(&format!("  mirror-sync: {reason}\n"));
        }
        for r in &self.rows {
            let line = match &r.outcome {
                MirrorSyncOutcome::Pushed { from, to } => format!(
                    "  mirrored {} → {}: {} → {}",
                    r.branch,
                    r.mirror,
                    from.as_deref()
                        .map(short)
                        .unwrap_or_else(|| "(absent)".to_string()),
                    short(to)
                ),
                MirrorSyncOutcome::UpToDate { sha } => {
                    format!("  {} on {} already at {}", r.branch, r.mirror, short(sha))
                }
                MirrorSyncOutcome::NoSource => {
                    format!(
                        "  {} is not on origin — nothing to mirror to {}",
                        r.branch, r.mirror
                    )
                }
                MirrorSyncOutcome::Failed(detail) => {
                    format!("  {} → {} FAILED: {detail}", r.branch, r.mirror)
                }
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "skipped": self.skipped,
            "rows": self.rows.iter().map(|r| {
                let (state, from, to, detail) = match &r.outcome {
                    MirrorSyncOutcome::Pushed { from, to } => ("pushed", from.clone(), Some(to.clone()), None),
                    MirrorSyncOutcome::UpToDate { sha } => ("up-to-date", None, Some(sha.clone()), None),
                    MirrorSyncOutcome::NoSource => ("no-source", None, None, None),
                    MirrorSyncOutcome::Failed(d) => ("failed", None, None, Some(d.clone())),
                };
                serde_json::json!({
                    "mirror": r.mirror,
                    "branch": r.branch,
                    "state": state,
                    "from": from,
                    "to": to,
                    "detail": detail,
                })
            }).collect::<Vec<_>>(),
            "failures": self.failures().len(),
        })
    }
}

/// BUG-1676: the branches every mirror hub must track — the default branch
/// and the spec store. Deduplicated in case they coincide.
// trace:BUG-1676 | ai:claude
fn mirror_sync_branches(project_root: &Path) -> Vec<String> {
    let mut branches = vec![aida_core::git_ops::default_branch_name(project_root)];
    if !branches.iter().any(|b| b == STORE_BRANCH) {
        branches.push(STORE_BRANCH.to_string());
    }
    branches
}

/// BUG-1676: push origin's tip of the default branch and of the spec store to
/// every configured mirror hub, by sha, so each hub holds exactly what origin
/// holds.
///
/// Why this exists: the pre-push hook only mirrors refs pushed FROM this
/// machine TO origin. The default branch advances by forge-side squash merges
/// and is only ever pulled locally, so the hook never sees it; the store
/// branch is pushed to origin by every targeted `aida edit` write, none of
/// which fan out (only `aida db sync --push` does). Both hubs therefore
/// drift for hours between the rare full syncs. This is the one fan-out that
/// follows ORIGIN rather than a local push: `aida pull` runs it best-effort
/// after both legs succeed (drain phase 5, `aida pr ship`, an operator
/// catch-up), and `aida remote mirror-sync` runs it on demand.
///
/// Never force-pushes: a diverged hub is reported as `Failed` with git's
/// diagnostic and left for `aida remote reconcile` (store) or a manual
/// reconcile (code). Runs from `project_root`; the store worktree shares its
/// object database, so fetching origin's store tip here is enough to push it
/// on.
// trace:BUG-1676 | ai:claude
pub fn mirror_sync_hubs(project_root: &Path) -> Result<MirrorSyncReport> {
    use aida_core::git_ops;
    let mut report = MirrorSyncReport::default();
    let cfg = crate::read_store_sync_config(project_root).unwrap_or_default();
    let mirrors: Vec<String> = cfg
        .mirror_remotes
        .iter()
        .filter(|m| m.as_str() != "origin")
        .cloned()
        .collect();
    if mirrors.is_empty() {
        report
            .skipped
            .push("no mirror hubs configured ([store.sync] mirror_remotes) — nothing to do".into());
        return Ok(report);
    }
    // TASK-2356: a failed lookup (host git refuses a seat clone, BUG-2169) is
    // an error, not "no origin". trace:TASK-2356 | ai:claude
    if !git_ops::probe_remote(project_root, "origin")? {
        report.skipped.push(
            "no `origin` remote — mirrors follow origin, so there is nothing to mirror".into(),
        );
        return Ok(report);
    }
    let live_mirrors: Vec<String> = mirrors
        .into_iter()
        .filter(|m| {
            if git_ops::has_remote(project_root, m) {
                true
            } else {
                report.skipped.push(format!(
                    "mirror `{m}` is listed in [store.sync] mirror_remotes but is not a git \
                     remote here — skipped (`aida remote mirror {m} --url <url>`)"
                ));
                false
            }
        })
        .collect();
    if live_mirrors.is_empty() {
        return Ok(report);
    }

    let branches = mirror_sync_branches(project_root);
    // Origin's tips, by ls-remote (no object transfer). All-None means origin
    // is unreachable or empty: report it once and do not mark every hub failed.
    let sources: Vec<(String, Option<String>)> = branches
        .iter()
        .map(|b| (b.clone(), remote_branch_head(project_root, "origin", b)))
        .collect();
    if sources.iter().all(|(_, sha)| sha.is_none()) {
        report.skipped.push(format!(
            "origin is unreachable or has none of {} — nothing to mirror",
            branches.join(", ")
        ));
        return Ok(report);
    }

    // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    let push_hubs = crate::store_local::push_hubs(project_root);
    for (branch, source) in &sources {
        // A clone that does not push the store to origin does not follow
        // origin's store either: its hubs lead origin until the hub bridge
        // unions them, so origin's older tip would only be rejected there.
        if branch == STORE_BRANCH && !push_hubs.allows("origin") {
            report.skipped.push(format!(
                "{STORE_BRANCH}: this clone's push hubs exclude origin — the hub bridge \
                 (`aida remote bridge`) carries the store between hubs"
            ));
            continue;
        }
        let Some(source) = source else {
            for mirror in &live_mirrors {
                report.rows.push(MirrorSyncRow {
                    mirror: mirror.clone(),
                    branch: branch.clone(),
                    outcome: MirrorSyncOutcome::NoSource,
                });
            }
            continue;
        };
        // Make sure origin's tip is in the local object database; a push by
        // sha needs the objects, and the local branch may be behind origin
        // (a forge-side merge) or ahead of it (unpushed work).
        let mut fetch = Command::new("git");
        fetch.arg("-C").arg(project_root);
        // trace:BUG-2119 | ai:claude
        crate::gitlab_project_create::configure_git_remote_credentials(
            &mut fetch,
            project_root,
            "origin",
            None,
        );
        let fetched = fetch
            .args([
                "fetch",
                "--quiet",
                crate::git_arg_guard::END_OF_OPTIONS,
                "origin",
                &format!("refs/heads/{branch}"),
            ]) // trace:BUG-1622 | ai:claude
            .output();
        let fetch_error = match fetched {
            Ok(o) if o.status.success() => None,
            Ok(o) => Some(git_push_failure_detail(&String::from_utf8_lossy(&o.stderr))),
            Err(e) => Some(e.to_string()),
        };
        // Report ignored local-only commits without changing the source of
        // truth: only the observed origin SHA below is ever pushed.
        // trace:BUG-1803 | ai:codex
        if fetch_error.is_none() {
            let local_ref = format!("refs/heads/{branch}");
            if let Some(local) = git_out(project_root, &["rev-parse", "--verify", &local_ref]) {
                let local = local.trim();
                let range = format!("{source}..{local}");
                if let Some(count) = git_out(project_root, &["rev-list", "--count", &range]) {
                    if count.trim().parse::<usize>().unwrap_or(0) > 0 {
                        report.skipped.push(format!(
                            "local {branch}@{local} has {} local-only commit(s) — ignored; mirrors follow origin@{source}",
                            count.trim()
                        ));
                    }
                }
            }
        }
        for mirror in &live_mirrors {
            // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
            if branch == STORE_BRANCH && !push_hubs.allows(mirror) {
                report
                    .skipped
                    .push(format!("{STORE_BRANCH} → {}", push_hubs.refusal(mirror)));
                continue;
            }
            if let Some(err) = &fetch_error {
                report.rows.push(MirrorSyncRow {
                    mirror: mirror.clone(),
                    branch: branch.clone(),
                    outcome: MirrorSyncOutcome::Failed(format!("fetch from origin failed: {err}")),
                });
                continue;
            }
            let current = remote_branch_head(project_root, mirror, branch);
            if current.as_deref() == Some(source.as_str()) {
                report.rows.push(MirrorSyncRow {
                    mirror: mirror.clone(),
                    branch: branch.clone(),
                    outcome: MirrorSyncOutcome::UpToDate {
                        sha: source.clone(),
                    },
                });
                continue;
            }
            let mut push_cmd = Command::new("git");
            push_cmd.arg("-C").arg(project_root);
            // trace:BUG-2119 | ai:antigravity
            crate::gitlab_project_create::configure_git_remote_credentials(
                &mut push_cmd,
                project_root,
                mirror,
                None,
            );
            // Name this exact push for a project's pre-push main guard; the
            // guard re-verifies it via `aida remote mirror-guard-check`.
            // trace:BUG-2015 | ai:claude
            push_cmd.env(
                crate::mirror_guard::MIRROR_SYNC_ATTEST_ENV,
                crate::mirror_guard::mirror_sync_attestation(mirror, source, branch),
            );
            let out = push_cmd
                .args([
                    "push",
                    "--quiet",
                    crate::git_arg_guard::END_OF_OPTIONS,
                    mirror,
                    &format!("{source}:refs/heads/{branch}"),
                ]) // trace:BUG-1622 | ai:claude
                .output();
            let outcome = match out {
                // Verify the hub really moved: a push that "succeeds" without
                // landing is exactly the silent drift this sync exists to end.
                Ok(o) if o.status.success() => {
                    match remote_branch_head(project_root, mirror, branch) {
                        Some(now) if now == *source => MirrorSyncOutcome::Pushed {
                            from: current,
                            to: source.clone(),
                        },
                        other => MirrorSyncOutcome::Failed(format!(
                            "push reported success but the hub is at {}",
                            other.as_deref().unwrap_or("(unreadable)")
                        )),
                    }
                }
                Ok(o) => MirrorSyncOutcome::Failed(git_push_failure_detail(
                    &String::from_utf8_lossy(&o.stderr),
                )),
                Err(e) => MirrorSyncOutcome::Failed(e.to_string()),
            };
            report.rows.push(MirrorSyncRow {
                mirror: mirror.clone(),
                branch: branch.clone(),
                outcome,
            });
        }
    }
    Ok(report)
}

/// `aida remote mirror-sync [--json]`: run [`mirror_sync_hubs`], print the
/// report, and exit non-zero when any hub push failed.
// trace:BUG-1676 | ai:claude
pub fn handle_remote_mirror_sync(project_root: &Path, json: bool) -> Result<()> {
    let report = mirror_sync_hubs(project_root)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    } else {
        print!("{}", report.render());
    }
    let failures = report.failures();
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "mirror-sync: {} hub push(es) failed — {}",
            failures.len(),
            failures
                .iter()
                .map(|r| match &r.outcome {
                    MirrorSyncOutcome::Failed(d) => format!("{} → {}: {d}", r.branch, r.mirror),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

/// Best-effort mirror sync at the end of a successful `aida pull`. Silent on
/// success (a pushed or up-to-date hub prints nothing); a failure prints the
/// report and a hint on stderr. Never changes the pull's exit code.
// trace:BUG-1676 | ai:claude
pub fn mirror_sync_after_pull(project_root: &Path) {
    let warn = crate::glyph(crate::glyphs::Glyph::Warning);
    match mirror_sync_hubs(project_root) {
        Ok(report) => {
            let failures = report.failures();
            if !failures.is_empty() {
                eprint!("{}", report.render());
                eprintln!(
                    "  {warn} {} mirror hub push(es) failed — the mirror is behind origin; see \
                     `aida remote status`, then `aida remote mirror-sync` (or `aida remote \
                     reconcile` for a diverged store)",
                    failures.len()
                );
            }
        }
        Err(e) => eprintln!("  {warn} mirror sync skipped: {e}"),
    }
}

/// Add `name` to `[store.sync] mirror_remotes` in the project's
/// `.aida/config.toml`, preserving every other key, section, and comment.
/// Tolerates (and upgrades) the bare-string shorthand. Returns true when the
/// entry was newly added, false when it was already listed.
fn add_mirror_remote_to_config(project_root: &Path, name: &str) -> Result<bool> {
    use toml_edit::{DocumentMut, Item, Table, Value};
    let path = crate::config_path_for_project(project_root);
    let body = match std::fs::read_to_string(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    let mut doc: DocumentMut = body
        .parse()
        .with_context(|| format!("failed to parse {}", path.display()))?;
    if !doc.contains_key("store") {
        let mut t = Table::new();
        t.set_implicit(true);
        doc.insert("store", Item::Table(t));
    }
    let store = doc["store"]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("[store] is not a table in {}", path.display()))?;
    if !store.contains_key("sync") {
        store.insert("sync", Item::Table(Table::new()));
    }
    let sync = store["sync"]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("[store.sync] is not a table in {}", path.display()))?;

    let mut arr = toml_edit::Array::new();
    match sync.get("mirror_remotes") {
        Some(Item::Value(Value::Array(existing))) => {
            for v in existing {
                if v.as_str() == Some(name) {
                    return Ok(false);
                }
                arr.push_formatted(v.clone());
            }
        }
        // Bare-string shorthand: upgrade to an array, keeping the entry.
        Some(Item::Value(Value::String(s))) => {
            if s.value() == name {
                return Ok(false);
            }
            arr.push(s.value().as_str());
        }
        _ => {}
    }
    arr.push(name);
    sync.insert("mirror_remotes", Item::Value(Value::Array(arr)));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    aida_core::write_atomic(&path, doc.to_string())
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(true)
}

/// Resolve the repo's hooks directory (`git rev-parse --git-path hooks`, so
/// linked worktrees and `core.hooksPath` are honored). Shared by the
/// installer and the doctor `mirror-hook-drift` scan so the hook they write
/// and the hook they inspect are always the same file.
// trace:BUG-1738 | ai:claude
pub(crate) fn repo_hooks_dir(project_root: &Path) -> std::path::PathBuf {
    let rel = git_out(project_root, &["rev-parse", "--git-path", "hooks"])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| ".git/hooks".to_string());
    let p = Path::new(&rel);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        project_root.join(p)
    }
}

/// True when `path` has an executable bit (always true off Unix).
// trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
fn hook_is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

/// Install the mirror pre-push shim into the repo's hooks directory.
/// Idempotent: refreshes its own hook in place, never
/// clobbers a custom pre-push hook (prints the one line to add instead).
fn install_mirror_pre_push_hook(project_root: &Path) -> Result<()> {
    let check = crate::glyph(crate::glyphs::Glyph::Check);
    let warn = crate::glyph(crate::glyphs::Glyph::Warning);
    let hooks_dir = repo_hooks_dir(project_root);
    std::fs::create_dir_all(&hooks_dir)
        .with_context(|| format!("failed to create {}", hooks_dir.display()))?;
    let target = hooks_dir.join("pre-push");
    let script = mirror_pre_push_hook_script();

    if target.exists() {
        let existing = std::fs::read_to_string(&target).unwrap_or_default();
        if existing.contains(MIRROR_HOOK_MARKER) {
            // Keep a chained main guard across the refresh.
            // trace:BUG-2015 | ai:claude
            let script = if existing.contains(crate::mirror_guard::GUARD_CHAIN_MARKER) {
                crate::mirror_guard::chain_guard_into(&script)?
            } else {
                script
            };
            // BUG-2009: an AIDA hook is always 0755; git skips it otherwise.
            // Say so when the refresh changes the mode, so a deliberate
            // `chmod -x` is not undone silently.
            // trace:BUG-2009 | ai:claude
            // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
            let was_executable = hook_is_executable(&target);
            if !aida_core::scaffolding::generated_text_matches(&existing, &script) {
                aida_core::git_ops::write_hook_file(&target, script.as_bytes())
                    .with_context(|| format!("failed to refresh {}", target.display()))?;
                println!(
                    "{check} refreshed the pre-push mirror hook at {}",
                    target.display()
                );
            } else {
                aida_core::git_ops::set_hook_mode(&target)
                    .with_context(|| format!("failed to make {} executable", target.display()))?;
                println!("{check} pre-push mirror hook already installed");
            }
            if !was_executable {
                println!(
                    "{check} made the pre-push mirror hook at {} executable (0755): git was \
                     skipping it",
                    target.display()
                );
            }
            return Ok(());
        }
        eprintln!(
            "{warn} a custom pre-push hook already exists at {} — not overwriting.",
            target.display()
        );
        eprintln!("  To enable mirror fan-out, add this line to it:");
        eprintln!("    aida remote mirror-push \"$1\" || true");
        return Ok(());
    }

    // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
    aida_core::git_ops::write_hook_file(&target, script.as_bytes())
        .with_context(|| format!("failed to write {}", target.display()))?;
    println!(
        "{check} installed pre-push mirror hook at {}",
        target.display()
    );
    Ok(())
}

/// `aida remote mirror <name> [--url URL]` — one-command mirror setup: wire
/// the git remote, list it for store-leg fan-out, install the code-leg
/// pre-push hook. Idempotent — safe to re-run.
pub fn handle_remote_mirror(project_root: &Path, name: &str, url: Option<&str>) -> Result<()> {
    use std::io::IsTerminal;
    // A config change is committed (non-TTY / accepted prompt) or announced,
    // never left silently dirty. trace:BUG-1938 | ai:claude
    let mode = crate::config_commit::mode_for_terminal(std::io::stdin().is_terminal());
    run_remote_mirror(project_root, name, url, mode).map(|_| ())
}

/// [`handle_remote_mirror`] with the config-commit decision injected, so
/// tests can drive both the commit and the hint path without a terminal.
// trace:BUG-1938 | ai:claude
pub(crate) fn run_remote_mirror(
    project_root: &Path,
    name: &str,
    url: Option<&str>,
    mode: crate::config_commit::CommitMode,
) -> Result<crate::config_commit::ConfigChangeOutcome> {
    if name == "origin" {
        anyhow::bail!(
            "`origin` is the primary hub — name the extra hub to mirror to (e.g. `aida remote mirror gitlab --url <clone-url>`)"
        );
    }
    let check = crate::glyph(crate::glyphs::Glyph::Check);
    let warn = crate::glyph(crate::glyphs::Glyph::Warning);

    // 1. The git remote itself.
    if aida_core::git_ops::has_remote(project_root, name) {
        let existing = git_out(project_root, &["remote", "get-url", name])
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        println!("{check} remote `{name}` already configured");
        // A re-run with --url (say after `glab auth login`) must still
        // create a missing project, or fan-out is wired to a project that
        // does not exist. Only when the remote already names the same
        // project as --url: a different URL is kept, never probed, so no
        // project is created at a URL the operator did not name. Without
        // --url the re-run stays offline.
        // trace:BUG-1972 | ai:claude
        // An empty `existing` means `git remote get-url` failed: nothing to probe.
        if let Some(u) = url.filter(|_| !existing.is_empty()) {
            if crate::remote_create::same_remote(&existing, u) {
                // The stored URL is left as configured; the probe keeps any
                // embedded token out of argv per invocation.
                // trace:BUG-2119 | ai:antigravity
                // trace:BUG-2119 | ai:claude
                let (_, u_creds) = crate::gitlab_project_create::split_http_url_userinfo(u);
                let probe_url = if u_creds.is_some() { u } else { &existing };
                // trace:BUG-2004 | ai:antigravity
                crate::gitlab_project_create::ensure_gitlab_project_exists(
                    project_root,
                    name,
                    probe_url,
                    false,
                )?;
            } else {
                eprintln!(
                    "{warn} remote `{name}` already points at {} — keeping it and not \
                     checking for a missing project there (re-point with \
                     `git remote set-url {name} <url>`)",
                    crate::gitlab_project_create::redact_url_userinfo(&existing)
                );
            }
        }
    } else {
        let Some(u) = url else {
            anyhow::bail!("remote `{name}` does not exist — pass --url <clone-url> to add it");
        };
        // The URL is stored as given: an embedded token is the operator's
        // only credential for this hub, and dropping it would break every
        // later push. This one `git remote add` carries no more than this
        // aida invocation's own argv already did; every fetch, push and
        // ls-remote keeps it out of `git-remote-http` argv per invocation.
        // trace:BUG-2119 | ai:antigravity
        // trace:BUG-2119 | ai:claude
        let (_, u_creds) = crate::gitlab_project_create::split_http_url_userinfo(u);
        let add = Command::new("git")
            .arg("-C")
            .arg(project_root)
            .args(["remote", "add", name, u])
            .status()
            .context("invoking git remote add")?;
        if !add.success() {
            anyhow::bail!(
                "`git remote add {name} {}` failed",
                crate::gitlab_project_create::redact_url_userinfo(u)
            );
        }
        // trace:BUG-1972 | ai:claude
        println!(
            "{check} added remote `{name}` → {}",
            crate::gitlab_project_create::redact_url_userinfo(u)
        );
        if u_creds.is_some() {
            eprintln!(
                "{warn} the URL for `{name}` embeds a token, now saved in .git/config; aida keeps \
                 it out of process listings, but a git credential helper is safer \
                 (`git remote set-url {name} {}` once the helper holds the token)",
                crate::gitlab_project_create::redact_url_userinfo(u)
            );
        }
        // A GitLab group that refuses push-to-create gets the project made
        // through the API (private), so the first mirror push lands. A
        // missing token leaves the remote wired and exits non-zero with the
        // manual recipe. trace:STORY-1656 | ai:claude
        // trace:BUG-2004 | ai:antigravity
        crate::gitlab_project_create::ensure_gitlab_project_exists(project_root, name, u, false)?;
    }

    // 2. Store-leg fan-out config.
    let config_was_clean = crate::config_commit::config_is_clean(project_root);
    // trace:BUG-2015 | ai:claude
    let prior_config = match config_was_clean {
        Some(true) => PriorConfig::Clean,
        _ if crate::config_commit::config_is_tracked(project_root) => PriorConfig::Edited,
        _ => PriorConfig::Untracked,
    };
    if add_mirror_remote_to_config(project_root, name)? {
        println!(
            "{check} listed `{name}` in [store.sync] mirror_remotes — store pushes now fan out"
        );
    } else {
        println!("{check} `{name}` already listed in [store.sync] mirror_remotes");
    }

    // 3. Code-leg pre-push hook.
    install_mirror_pre_push_hook(project_root)?;

    // 4. Settle the config change. trace:BUG-1938 | ai:claude
    // Never commit onto the default branch: it advances only through a PR,
    // and a repo guarding it could never push the commit. Leave the change
    // in the tree and name the branch route instead.
    // trace:BUG-2015 | ai:claude
    // A `Never` caller (`aida init`) settles the config itself, so the
    // branch route is only printed for a standalone `aida remote mirror`.
    let default_branch = aida_core::git_ops::default_branch_name(project_root);
    let on_default = current_branch(project_root) == default_branch;
    let caller_settles = mode == crate::config_commit::CommitMode::Never;
    let mode = if on_default {
        crate::config_commit::CommitMode::Never
    } else {
        mode
    };
    let outcome = crate::config_commit::finish_config_change(
        project_root,
        config_was_clean,
        mode,
        &format!("[AI:aida] chore(remote): list {name} as a store mirror"),
    );
    if on_default
        && !caller_settles
        && outcome == crate::config_commit::ConfigChangeOutcome::LeftUncommitted
    {
        println!(
            "{}",
            mirror_default_branch_note(name, &default_branch, prior_config)
        );
    }

    println!();
    println!("Every `git push origin …` now mirrors the pushed code refs to `{name}`");
    println!("(best-effort — a mirror failure warns without blocking the push).");
    println!();
    println!("{}", mirror_next_steps(name));
    Ok(outcome)
}

/// The config's state before `aida remote mirror` touched it.
// trace:BUG-2015 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PriorConfig {
    /// Tracked, with no uncommitted change.
    Clean,
    /// Tracked, with the operator's own uncommitted edits.
    Edited,
    /// New or untracked: nothing committed to protect.
    Untracked,
}

/// Printed when `aida remote mirror` left its config change uncommitted
/// because HEAD is the default branch: land it on a branch through a PR.
/// A config that already held other edits gets a warning instead of a
/// commit recipe that would sweep those edits in.
// trace:BUG-2015 | ai:claude
fn mirror_default_branch_note(name: &str, default_branch: &str, prior: PriorConfig) -> String {
    let route = |add: &str| {
        format!(
            "  not committed on `{default_branch}` — the default branch advances only through a PR:\n    \
             git switch -c chore/mirror-{name} && {add}git commit -m \"chore(remote): list {name} as a store mirror\" -- .aida/config.toml\n    \
             git push -u origin HEAD    # then open a PR"
        )
    };
    match prior {
        PriorConfig::Clean => route(""),
        PriorConfig::Untracked => route("git add .aida/config.toml && "),
        PriorConfig::Edited => format!(
            "  not committed on `{default_branch}`: .aida/config.toml already had uncommitted \
             edits before this run — review `git diff .aida/config.toml`, then land only the \
             `{name}` mirror entry on a branch through a PR"
        ),
    }
}

/// The block every `aida remote mirror` run ends with: the first push skips
/// a mirror origin has not confirmed yet, so bring every hub level now and
/// check it.
// trace:BUG-1938 | ai:claude
fn mirror_next_steps(name: &str) -> String {
    format!(
        "Next steps:\n  \
         aida remote mirror-sync    # bring `{name}` level with origin now\n  \
         aida remote status         # confirm every hub is in sync"
    )
}

// ───────────────────────── multi-hub store reconcile ─────────────────────

/// The orphan store branch every hub must agree on.
const STORE_BRANCH: &str = "aida-store";

/// Run git in `repo`, returning stdout on success, None otherwise.
fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    // `repo` is the store for reconcile's merge. trace:BUG-1929 | ai:claude
    let out = aida_core::git_ops::host_git_command(repo)
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

/// [`git_out`] for a command that contacts `remote`, with any HTTP token kept
/// out of `git-remote-http` argv.
// trace:BUG-2119 | ai:claude
fn git_out_remote(repo: &Path, remote: &str, args: &[&str]) -> Option<String> {
    let mut cmd = aida_core::git_ops::host_git_command(repo);
    crate::gitlab_project_create::configure_git_remote_credentials(&mut cmd, repo, remote, None);
    let out = cmd.args(args).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

/// [`git_ops::remote_branch_head_sha`] with `remote`'s HTTP token kept out of
/// `git-remote-http` argv.
// trace:BUG-2119 | ai:claude
pub(crate) fn remote_branch_head(repo: &Path, remote: &str, branch: &str) -> Option<String> {
    let mut cmd = aida_core::git_ops::host_git_command(repo);
    cmd.env("AIDA_STORE_WRITE_GUARD", env!("CARGO_PKG_VERSION"));
    crate::gitlab_project_create::configure_git_remote_credentials(&mut cmd, repo, remote, None);
    let out = cmd
        .args([
            "ls-remote",
            "--end-of-options",
            remote,
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .map(str::to_string)
}

/// One hub's standing for the store branch during a reconcile.
struct HubStanding {
    remote: String,
    /// The hub's `aida-store` tip (ls-remote), None when absent/unreachable.
    sha: Option<String>,
    /// Human classification relative to the local store tip.
    state: &'static str,
}

/// Extract email-shaped tokens from a text blob. Pure — used to surface
/// identity-bearing registry content a reconcile would newly publish, so the
/// operator consents explicitly (--yes) instead of a hub-only email silently
/// reaching every hub.
// trace:BUG-714 | ai:claude
pub fn emails_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split(|c: char| c.is_whitespace() || "\"'`,;()<>[]{}".contains(c)) {
        let token = raw.trim_matches('.');
        let Some(at) = token.find('@') else { continue };
        let (local, rest) = token.split_at(at);
        let domain = &rest[1..];
        let domain_ok = domain.contains('.')
            && domain
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
        if !local.is_empty() && domain_ok {
            out.push(token.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// `aida remote reconcile` — heal a multi-hub diverged `aida-store` (the
/// pull-and-union counterpart of the mirror push fan-out). Fetches every
/// hub's store tip, union-merges the diverged frontier in the store worktree
/// (a merge commit both tips parent, so every hub fast-forwards — never a
/// rebase of published history, never a force-push), verifies the union
/// (registry ranges disjoint, no spec lost), gates it behind the identity
/// scrub, and pushes it to every hub. Dry-run by default: prints the plan and
/// exits 2 when the hubs disagree; `--execute` performs it.
// trace:BUG-714 | ai:claude
pub fn handle_remote_reconcile(
    project_root: &Path,
    execute: bool,
    json: bool,
    yes: bool,
) -> Result<()> {
    reconcile_with_push(
        project_root,
        execute,
        json,
        yes,
        &mut |store, remote, sha| {
            aida_core::git_ops::push_exact_to_remote(store, remote, sha, STORE_BRANCH)
        },
    )
}

/// Reconcile passes allowed when a concurrent writer wins a push race.
// trace:BUG-2759 | ai:claude
const RECONCILE_ATTEMPTS: usize = 2;

type StorePush<'a> = dyn FnMut(&Path, &str, &str) -> Result<aida_core::git_ops::PushOutcome> + 'a;

/// How one reconcile pass ended.
enum ReconcilePass {
    Done,
    /// These hubs rejected the union as non-fast-forward: re-fetch and retry.
    Raced(Vec<String>),
}

/// Run reconcile passes, re-fetching and re-unioning after a concurrent-push
/// race, at most [`RECONCILE_ATTEMPTS`] times. `push` is the store push (a
/// seam so a test can stage a real concurrent writer).
// trace:BUG-2759 | ai:claude
fn reconcile_with_push(
    project_root: &Path,
    execute: bool,
    json: bool,
    yes: bool,
    push: &mut StorePush<'_>,
) -> Result<()> {
    for attempt in 1..=RECONCILE_ATTEMPTS {
        let last = attempt == RECONCILE_ATTEMPTS;
        if let ReconcilePass::Raced(hubs) =
            reconcile_pass(project_root, execute, json, yes, push, last)?
        {
            eprintln!(
                "  {} {}: rejected by a concurrent push — re-fetching and re-running the union (attempt {} of {RECONCILE_ATTEMPTS})",
                crate::glyph(crate::glyphs::Glyph::Warning),
                hubs.join(", "),
                attempt + 1
            );
            continue;
        }
        break;
    }
    Ok(())
}

fn reconcile_pass(
    project_root: &Path,
    execute: bool,
    json: bool,
    yes: bool,
    push: &mut StorePush<'_>,
    last_attempt: bool,
) -> Result<ReconcilePass> {
    use aida_core::git_ops;

    let store_dir = project_root.join(".aida-store");
    if !git_ops::is_git_repo(&store_dir) {
        anyhow::bail!(
            "no store worktree at {} — run a store-reading command (e.g. `aida list`) to attach it, then retry",
            store_dir.display()
        );
    }

    let remotes: Vec<String> = git_ops::list_remotes(project_root)
        .into_iter()
        .filter(|r| r != "all")
        .collect();
    if remotes.is_empty() {
        anyhow::bail!("no git remotes configured — nothing to reconcile");
    }

    let fetch = |r: &str, present: bool| -> Result<()> {
        if present {
            let mut fetch = aida_core::git_ops::host_git_command(&store_dir);
            // trace:BUG-2119 | ai:claude
            crate::gitlab_project_create::configure_git_remote_credentials(
                &mut fetch, &store_dir, r, None,
            );
            fetch.args(["fetch", "--quiet", r, &format!("refs/heads/{STORE_BRANCH}")]);
            if execute {
                let out = crate::kernel::command_output_with_timeout(
                    fetch,
                    std::time::Duration::from_secs(60),
                )
                .with_context(|| format!("store fetch from {r} failed to start or timed out"))?;
                eprint!("{}", String::from_utf8_lossy(&out.stderr));
            } else {
                let _ = fetch.status();
            }
        }
        Ok(())
    };

    // Fetch every hub's store tip (refs via ls-remote for truth, objects via
    // fetch so ancestry checks and the merge can see them). A hub that is
    // unreachable or lacks the branch reports sha=None.
    let local = if execute {
        String::new()
    } else {
        git_ops::head_sha(&store_dir)?
    };
    let mut hubs: Vec<HubStanding> = Vec::new();
    for r in &remotes {
        let sha = remote_branch_head(project_root, r, STORE_BRANCH);
        if !execute {
            fetch(r, sha.is_some())?;
        }
        let state = match &sha {
            None => "absent",
            Some(s) if *s == local => "in sync with local",
            Some(s) if git_ops::is_ancestor(&store_dir, s, &local).unwrap_or(false) => {
                "behind local"
            }
            Some(s) if git_ops::is_ancestor(&store_dir, &local, s).unwrap_or(false) => {
                "ahead of local"
            }
            Some(_) => "diverged from local",
        };
        hubs.push(HubStanding {
            remote: r.clone(),
            sha,
            state,
        });
    }

    // The frontier: tips not contained in any other tip. One frontier tip →
    // no merge needed (only fast-forwards / pushes); more → union merge.
    let mut tips: Vec<String> = vec![local.clone()];
    for h in hubs.iter().filter(|_| !execute) {
        if let Some(s) = &h.sha {
            if !tips.contains(s) {
                tips.push(s.clone());
            }
        }
    }
    let frontier: Vec<String> = tips
        .iter()
        .filter(|t| {
            !tips.iter().any(|other| {
                *t != other && git_ops::is_ancestor(&store_dir, t, other).unwrap_or(false)
            })
        })
        .cloned()
        .collect();

    let needs_merge = frontier.len() > 1;
    let union_candidate = if needs_merge {
        None
    } else {
        frontier.first().cloned()
    };
    // A hub outside this clone's push hubs is read (its commits join the
    // union) but never pushed to. trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    let push_hubs = crate::store_local::push_hubs(project_root);
    let mut push_order: Vec<_> = hubs.iter().collect();
    if push_hubs.allows("origin") {
        push_order.sort_by_key(|h| h.remote != "origin");
    }
    let hubs_needing_push: Vec<_> = push_order
        .iter()
        .filter(|h| push_hubs.allows(&h.remote))
        .filter(|h| match (&h.sha, &union_candidate) {
            (Some(s), Some(u)) => s != u,
            // Diverged frontier: every hub gets the (future) union.
            (Some(_), None) => true,
            // Absent branch on the hub: push creates it.
            (None, _) => true,
        })
        .collect();
    let local_needs_ff = union_candidate.as_ref().is_some_and(|u| *u != local);
    let needs_action = needs_merge || !hubs_needing_push.is_empty() || local_needs_ff;

    let short = |s: &str| s.chars().take(12).collect::<String>();

    if !execute {
        if json {
            let hub_rows: Vec<serde_json::Value> = hubs
                .iter()
                .map(|h| {
                    serde_json::json!({
                        "remote": h.remote,
                        "sha": h.sha,
                        "state": h.state,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({
                    "branch": STORE_BRANCH,
                    "local": local,
                    "hubs": hub_rows,
                    "diverged": needs_merge,
                    "needs_action": needs_action,
                    "plan": {
                        "union_merge": needs_merge,
                        "push_to": hubs_needing_push.iter().map(|h| h.remote.clone()).collect::<Vec<_>>(),
                        "fast_forward_local": local_needs_ff,
                    },
                    "executed": false,
                })
            );
        } else {
            println!("Store reconcile plan  ({STORE_BRANCH})");
            println!();
            println!("  local        {}", short(&local));
            for h in &hubs {
                let sha = h
                    .sha
                    .as_deref()
                    .map(short)
                    .unwrap_or_else(|| "absent".into());
                println!("  {:<12} {:<14} {}", h.remote, sha, h.state);
            }
            println!();
            if !needs_action {
                println!(
                    "{} every hub already agrees on {STORE_BRANCH} — nothing to reconcile.",
                    crate::glyph(crate::glyphs::Glyph::Check)
                );
                return Ok(ReconcilePass::Done);
            }
            if needs_merge {
                println!(
                    "  1. union-merge {} diverged tip(s) in the store worktree",
                    frontier.len()
                );
                println!(
                    "     (spec objects, oplog, and id-block/node registries merge structurally)"
                );
            } else if local_needs_ff {
                println!(
                    "  1. fast-forward the local store to {}",
                    short(union_candidate.as_deref().unwrap_or(""))
                );
            }
            if !hubs_needing_push.is_empty() {
                println!(
                    "  {}. push the result to: {}",
                    if needs_merge || local_needs_ff { 2 } else { 1 },
                    hubs_needing_push
                        .iter()
                        .map(|h| h.remote.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            println!();
            println!("Dry run — nothing changed. Re-run with --execute to perform it.");
        }
        if needs_action {
            // Non-zero so scripts (and the mirror-push warning path) can gate.
            std::process::exit(2);
        }
        return Ok(ReconcilePass::Done);
    }

    // ── execute ──
    // trace:TASK-1717 | ai:claude — discovery above ran without the store
    // write lock. Check for an interrupted merge before fetching under the
    // lock. The remaining work uses the current head: the dirty check, the preimage,
    // the frontier and the decision whether anything needs doing (a local
    // commit made after discovery counts), every fast-forward or union merge,
    // the validation, and the rollback of any failure after the first merge.
    // The pushes run after release and name the union commit.
    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-018 | ai:codex
    let reconciled = aida_core::db::with_store_write_lock(&store_dir, || {
        for hub in &hubs {
            fetch(&hub.remote, hub.sha.is_some())?;
        }
        if git_ops::has_changes_checked(&store_dir)? {
            anyhow::bail!(
                "the store worktree at {} has uncommitted changes — commit or clean them first",
                store_dir.display()
            );
        }
        let pre = git_ops::head_sha(&store_dir)?;
        let mut tips: Vec<String> = vec![pre.clone()];
        for h in &hubs {
            if let Some(s) = &h.sha {
                if !tips.contains(s) {
                    tips.push(s.clone());
                }
            }
        }
        let frontier: Vec<String> = tips
            .iter()
            .filter(|t| {
                !tips.iter().any(|other| {
                    *t != other && git_ops::is_ancestor(&store_dir, t, other).unwrap_or(false)
                })
            })
            .cloned()
            .collect();
        let target = if frontier.len() > 1 {
            None
        } else {
            frontier.first().cloned()
        };
        let hub_behind = hubs.iter().any(|h| match (&h.sha, &target) {
            (Some(s), Some(u)) => s != u,
            _ => true,
        });
        let local_behind = target.as_ref().is_some_and(|u| *u != pre);
        // trace:BUG-2017 | ai:claude — the complete pinned candidate set
        // passes the allocation claims check once, before the topology no-op
        // and before the first merge: a conflict on the last candidate stops
        // reconcile with nothing merged, reset or pushed.
        aida_core::allocation_conflicts::refuse_conflicts(&store_dir, Some(&pre), &tips[1..])?;
        if frontier.len() <= 1 && !hub_behind && !local_behind {
            return Ok(None);
        }
        let mut merge_notes: Vec<String> = Vec::new();
        match merge_and_validate(
            &store_dir,
            project_root,
            &hubs,
            &tips,
            &frontier,
            yes,
            &mut merge_notes,
        ) {
            Ok(union) => Ok(Some((union, frontier, merge_notes))),
            // trace:BUG-2162 | ai:claude — the evidence gate never resets: it
            // refused before its own Git step, or stopped after Git with the
            // pinned and resulting commits named for explicit recovery. An
            // allocation refusal (BUG-2017) always stops before its Git step.
            // trace:BUG-2017 | ai:claude
            Err(e) if aida_core::git_ops::is_sync_refusal(&e) => {
                Err(evidence_stop(&store_dir, &pre, e))
            }
            Err(e) => Err(rollback_to_preimage(&store_dir, &pre, e)),
        }
    })
    // Render the full chain for the CLI after refusal classification and recovery.
    // trace:BUG-2759 | ai:codex
    .map_err(|err| one_line_cause_chain(&err))?;
    let Some((union, frontier, merge_notes)) = reconciled else {
        println!(
            "{} every hub already agrees on {STORE_BRANCH} — nothing to reconcile.",
            crate::glyph(crate::glyphs::Glyph::Check)
        );
        return Ok(ReconcilePass::Done);
    };

    // Push the pinned union by fast-forward. When origin is a push hub, it
    // must already have the union or accept it before mirrors receive it.
    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016 | ai:codex
    let warn = crate::glyph(crate::glyphs::Glyph::Warning);
    let mut origin_blocked = false;
    let mut skipped_due_to_origin = Vec::new();
    let mut push_failures: Vec<String> = Vec::new();
    let mut pushed: Vec<String> = Vec::new();
    let mut not_push_hubs: Vec<String> = Vec::new();
    let mut raced: Vec<String> = Vec::new();
    for h in push_order {
        if h.sha.as_deref() == Some(union.as_str()) {
            continue;
        }
        // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
        if !push_hubs.allows(&h.remote) {
            not_push_hubs.push(h.remote.clone());
            continue;
        }
        if origin_blocked {
            skipped_due_to_origin.push(h.remote.as_str());
            continue;
        }
        // Only a non-fast-forward is a race worth a re-union; a declined,
        // protected or unreachable push keeps git's own reason.
        // trace:BUG-2759 | ai:claude
        match push(&store_dir, &h.remote, &union) {
            Ok(git_ops::PushOutcome::Pushed) => pushed.push(h.remote.clone()),
            Ok(git_ops::PushOutcome::Failed {
                kind: git_ops::PushFailure::NonFastForward,
                ..
            }) => raced.push(h.remote.clone()),
            Ok(git_ops::PushOutcome::Failed { stderr, .. }) => push_failures.push(format!(
                "{}: push failed: {}",
                h.remote,
                one_line_cause_chain(&anyhow::anyhow!(stderr))
            )),
            Err(e) => push_failures.push(format!("{}: {}", h.remote, one_line_cause_chain(&e))),
        }
        if h.remote == "origin" && (!raced.is_empty() || !push_failures.is_empty()) {
            origin_blocked = true;
        }
    }
    let skipped_note = (!skipped_due_to_origin.is_empty()).then(|| {
        format!(
            "skipped because origin failed: {}",
            skipped_due_to_origin.join(", ")
        )
    });
    // Failures that are not a lost race (unreachable, declined, protected).
    // trace:BUG-2759 | ai:claude
    let unreachable = push_failures.len();
    if !raced.is_empty() {
        if !last_attempt {
            if let Some(note) = skipped_note {
                eprintln!("  {warn} {note}");
            }
            return Ok(ReconcilePass::Raced(raced));
        }
        for r in raced {
            push_failures.push(format!(
                "{r}: rejected — a concurrent push moved it again after {RECONCILE_ATTEMPTS} reconcile attempts; re-run reconcile"
            ));
        }
    }

    if json {
        println!(
            "{}",
            serde_json::json!({
                "branch": STORE_BRANCH,
                "union": union,
                "merged_tips": frontier,
                "merge_notes": merge_notes,
                "pushed": pushed,
                "not_push_hubs": not_push_hubs,
                "skipped_due_to_origin": skipped_due_to_origin,
                "push_failures": push_failures,
                "executed": true,
            })
        );
    } else {
        println!(
            "{} reconciled {STORE_BRANCH}: union {}",
            crate::glyph(crate::glyphs::Glyph::Check),
            short(&union)
        );
        for note in &merge_notes {
            println!("    {note}");
        }
        for r in &pushed {
            println!("  pushed → {r}");
        }
        for r in &not_push_hubs {
            println!(
                "  skipped {r} (not one of this clone's push hubs; the hub bridge carries it)"
            );
        }
        if let Some(note) = &skipped_note {
            println!("  {note}");
        }
        for f in &push_failures {
            eprintln!("  {warn} {f}");
        }
    }
    if !push_failures.is_empty() {
        // Name each hub and its cause on the one line agent mode keeps; only
        // an unreachable hub warrants "once they are reachable".
        // trace:BUG-2759 | ai:claude
        anyhow::bail!(
            "the union is committed locally but {} hub push(es) failed: {}{} — re-run `aida remote reconcile --execute`{}",
            push_failures.len(),
            push_failures.join(" | "),
            skipped_note.map_or_else(String::new, |note| format!("; {note}")),
            if unreachable > 0 {
                " once they are reachable"
            } else {
                ""
            }
        );
    }
    Ok(ReconcilePass::Done)
}

fn short(s: &str) -> String {
    s.chars().take(12).collect()
}

/// Flatten `err`'s whole cause chain, and any multi-line cause (git stderr),
/// onto ONE line joined by " | ". Agent output mode (redirected stdout, cron)
/// keeps only an error's first line, so a multi-line chain would lose the
/// root cause there.
// trace:BUG-2759 | ai:claude
fn one_line_cause_chain(err: &anyhow::Error) -> anyhow::Error {
    let parts: Vec<String> = err
        .chain()
        .flat_map(|cause| {
            cause
                .to_string()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    anyhow::anyhow!(parts.join(" | "))
}

/// Merge every frontier tip into the store HEAD, then validate the union.
/// Runs under the caller's store write lock; any error leaves the rollback to
/// the caller. Returns the union commit.
// trace:TASK-1717 | ai:claude
fn merge_and_validate(
    store_dir: &Path,
    project_root: &Path,
    hubs: &[HubStanding],
    tips: &[String],
    frontier: &[String],
    yes: bool,
    merge_notes: &mut Vec<String>,
) -> Result<String> {
    use aida_core::git_ops;
    // Merge every frontier tip not already contained in HEAD. Fast-forward
    // when possible; otherwise the structural union merge.
    for tip in frontier {
        let head = git_ops::head_sha(store_dir)?;
        if *tip == head || git_ops::is_ancestor(store_dir, tip, &head).unwrap_or(false) {
            continue;
        }
        if git_ops::is_ancestor(store_dir, &head, tip).unwrap_or(false) {
            // trace:BUG-2162 | ai:claude
            git_ops::fast_forward_store(store_dir, tip)
                .map_err(|e| e.context(format!("fast-forward to {} failed", short(tip))))?;
            continue;
        }
        match git_ops::merge_union_auto(
            store_dir,
            tip,
            "reconcile multi-hub aida-store (union merge)",
        ) {
            Ok(aida_core::git_ops::StorePullOutcome::Clean) => {}
            Ok(aida_core::git_ops::StorePullOutcome::AutoMerged { notes }) => {
                merge_notes.extend(notes)
            }
            Err(e) => {
                return Err(e.context(format!("union merge of {} failed", short(tip))));
            }
        }
    }
    let union = git_ops::head_sha(store_dir)?;

    // Verify: no spec present on any tip may be lost by the union.
    // trace:TASK-1717 | ai:claude — a tree that cannot be listed fails
    // the check; it is never read as "no objects".
    let ls_objects = |rev: &str| -> Result<std::collections::BTreeSet<String>> {
        let out = git_out(
            store_dir,
            &["ls-tree", "-r", "--name-only", rev, "--", "objects/"],
        )
        .ok_or_else(|| anyhow::anyhow!("cannot list the objects of {}", short(rev)))?;
        Ok(out.lines().map(str::to_string).collect())
    };
    let union_objects = ls_objects(&union)?;
    let tip_objects: Vec<(&String, std::collections::BTreeSet<String>)> = tips
        .iter()
        .map(|t| ls_objects(t).map(|o| (t, o)))
        .collect::<Result<_>>()?;
    for (tip, objects) in &tip_objects {
        // A path a descendant tip already dropped is history, not a loss of
        // the merge: a hub behind a store whose agreed-ID backfill renamed a
        // legacy spec still holds the old path, and its fast-forward must
        // not read the rename as a lost spec. Any path no descendant removed
        // that the union lacks is still refused.
        // trace:BUG-2378 | ai:claude
        let dropped_later = |path: &String| {
            tip_objects.iter().any(|(other, other_objects)| {
                other != tip
                    && !other_objects.contains(path)
                    && git_ops::is_ancestor(store_dir, tip, other).unwrap_or(false)
            })
        };
        let lost: Vec<String> = objects
            .difference(&union_objects)
            .filter(|p| !dropped_later(p))
            .cloned()
            .collect();
        if !lost.is_empty() {
            anyhow::bail!(
            "union would lose {} spec file(s) present on {} (e.g. {}) — refusing; reconcile manually",
            lost.len(),
            short(tip),
            lost[0]
        );
        }
    }

    // Verify: the unioned block registry must stay collision-free even when
    // the merge itself was textually clean.
    let blocks_path = store_dir.join("registry").join("blocks.yaml");
    if blocks_path.exists() {
        let registry = aida_core::node::BlockRegistry::load(&blocks_path)?;
        let collisions = registry.overlapping_ranges();
        if !collisions.is_empty() {
            anyhow::bail!(
            "unioned block registry has range collision(s): {} — refusing to publish; resolve the allocation conflict first",
            collisions.join("; ")
        );
        }
    }

    // Scrub guard (same contract as the canonical store write path): never
    // publish hub-only content that the identity redaction would have caught.
    // (1) this machine's raw identity must not appear in anything newly
    // published; (2) email-bearing registry lines new to some hub need
    // explicit consent (--yes).
    let mut newly_published = String::new();
    // Email -> the hubs it would be new to. An added registry line whose email
    // the receiving hub's registry already carries publishes nothing new.
    // trace:BUG-2759 | ai:claude
    let mut new_registry_emails: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for h in hubs {
        let mut hub_registry = String::new();
        let mut hub_has = std::collections::BTreeSet::new();
        match &h.sha {
            Some(s) if *s == union => continue,
            Some(s) => {
                if let Some(diff) = git_out(store_dir, &["diff", &format!("{s}..{union}")]) {
                    for line in diff.lines() {
                        if line.starts_with('+') && !line.starts_with("+++") {
                            newly_published.push_str(line);
                            newly_published.push('\n');
                        }
                    }
                }
                if let Some(diff) = git_out(
                    store_dir,
                    &["diff", &format!("{s}..{union}"), "--", "registry/"],
                ) {
                    for line in diff.lines() {
                        if line.starts_with('+') && !line.starts_with("+++") {
                            // Without the `+`, a line opening with an email
                            // tokenizes as the hub's own copy does.
                            hub_registry.push_str(&line[1..]);
                            hub_registry.push('\n');
                        }
                    }
                }
                // What the hub already publishes. Unreadable (or no match)
                // counts as nothing, so the gate fails closed.
                if let Some(present) = git_out(
                    store_dir,
                    &["grep", "-h", "-I", "-e", "@", s, "--", "registry/"],
                ) {
                    hub_has.extend(emails_in(&present));
                }
            }
            None => {
                // A hub without the branch receives everything — treat the
                // identity-bearing registry files as newly published.
                for f in ["registry/nodes.toml", "registry/blocks.yaml", "oplog.yaml"] {
                    if let Ok(text) = std::fs::read_to_string(store_dir.join(f)) {
                        newly_published.push_str(&text);
                        hub_registry.push_str(&text);
                    }
                }
            }
        }
        for e in emails_in(&hub_registry) {
            if !hub_has.contains(&e) {
                new_registry_emails
                    .entry(e)
                    .or_default()
                    .push(h.remote.clone());
            }
        }
    }
    let (pub_host, pub_email) = git_ops::public_identity();
    let raw_host = crate::hostname();
    let raw_email = crate::git_config_value(project_root, "user.email");
    let leaks = git_ops::detect_identity_leaks(
        &newly_published,
        (!raw_host.is_empty()).then_some(raw_host.as_str()),
        raw_email.as_deref(),
        pub_host.as_deref(),
        pub_email.as_deref(),
    );
    if !leaks.is_empty() {
        anyhow::bail!(
        "reconcile would publish this machine's raw identity to another hub — {} — scrub it first (`aida store scrub-preview`, docs/internal/security/); nothing was pushed",
        leaks.join("; ")
    );
    }
    let suspicious: Vec<String> = new_registry_emails
        .into_iter()
        .filter(|(e, _)| e != aida_core::git_ops::REDACTED_EMAIL_PLACEHOLDER)
        .filter(|(e, _)| pub_email.as_deref() != Some(e.as_str()))
        .map(|(e, new_to)| format!("{e} (new to {})", new_to.join(", ")))
        .collect();
    if !suspicious.is_empty() && !yes {
        anyhow::bail!(
        "reconcile would publish registry content carrying email(s) a hub does not have yet: {} — re-run with --yes to consent, or scrub first (docs/internal/security/); nothing was pushed",
        suspicious.join(", ")
    );
    }

    Ok(union)
}

/// A store-sync refusal (hypothesis evidence or allocation claims) stops
/// reconcile WITHOUT the preimage rollback: every merge already finished
/// passed the same gates, and a
/// stop after Git keeps its state for explicit recovery, as for any other
/// store sync. Says where the store is, and that nothing was pushed or reset.
// trace:BUG-2162 | ai:claude
fn evidence_stop(store_dir: &Path, pre: &str, err: anyhow::Error) -> anyhow::Error {
    let at = match aida_core::git_ops::head_sha(store_dir) {
        Ok(head) if head == pre => format!("the local store is still at {}", short(pre)),
        Ok(head) => format!(
            "the local store is at {} (it was at {}); merges that already passed the evidence check are kept",
            short(&head),
            short(pre)
        ),
        Err(e) => format!("the store HEAD could not be read ({e}); inspect {}", store_dir.display()),
    };
    err.context(format!(
        "reconcile stopped at the store sync check; nothing was pushed or reset; {at}"
    ))
}

/// Undo an invocation's own partial reconcile: reset the store to the
/// preimage captured under the same store write lock, then say what is TRUE
/// afterwards. The original error stays the cause; a failed or incomplete
/// rollback is reported, never presented as "unchanged".
// trace:TASK-1717 | ai:claude
fn rollback_to_preimage(store_dir: &Path, pre: &str, err: anyhow::Error) -> anyhow::Error {
    use aida_core::git_ops;
    let reset = aida_core::git_ops::host_git_command(store_dir)
        .args(git_ops::transaction_git_config())
        .args(["reset", "--hard", pre])
        .output();
    let state = match reset {
        Ok(out) if out.status.success() => match git_ops::head_sha(store_dir) {
            Ok(head) if head == pre && matches!(git_ops::has_changes_checked(store_dir), Ok(false)) => {
                format!("the local store is back at {}", short(pre))
            }
            Ok(head) => format!(
                "rollback ran but the local store (at {}, expected {}) is not verifiably clean; inspect {}",
                short(&head),
                short(pre),
                store_dir.display()
            ),
            Err(e) => format!(
                "rollback ran but HEAD could not be read ({e}); inspect {}",
                store_dir.display()
            ),
        },
        Ok(out) => format!(
            "rollback to {} FAILED ({}); the local store may be partially merged — inspect {}",
            short(pre),
            String::from_utf8_lossy(&out.stderr).trim(),
            store_dir.display()
        ),
        Err(e) => format!(
            "rollback to {} could not run ({e}); the local store may be partially merged — inspect {}",
            short(pre),
            store_dir.display()
        ),
    };
    err.context(format!("reconcile refused; nothing was pushed; {state}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_repo_name_uses_basename() {
        assert_eq!(
            default_repo_name(Path::new("/home/joe/ai/aida")),
            "aida".to_string()
        );
        assert_eq!(
            default_repo_name(Path::new("/tmp/my-project")),
            "my-project".to_string()
        );
    }

    #[test]
    fn default_repo_name_falls_back_for_root() {
        assert_eq!(default_repo_name(Path::new("/")), "repo".to_string());
    }

    #[test]
    fn gh_create_args_private_and_public() {
        let priv_args = gh_repo_create_args("owner/repo", true);
        assert_eq!(
            priv_args,
            vec![
                "repo",
                "create",
                "owner/repo",
                "--private",
                "--source",
                ".",
                "--remote",
                "origin",
                "--push"
            ]
        );
        let pub_args = gh_repo_create_args("repo", false);
        assert!(pub_args.contains(&"--public".to_string()));
        assert!(!pub_args.contains(&"--private".to_string()));
        // Always wires origin + pushes in one shot.
        assert!(pub_args.contains(&"--remote".to_string()));
        assert!(pub_args.contains(&"origin".to_string()));
        assert!(pub_args.contains(&"--push".to_string()));
    }

    #[test]
    fn gitlab_url_default_port_is_scp_like() {
        assert_eq!(
            gitlab_ssh_origin_url("gitlab.com", None, "joe", "aida"),
            "git@gitlab.com:joe/aida.git"
        );
        assert_eq!(
            gitlab_ssh_origin_url("gitlab.com", Some(22), "joe", "aida"),
            "git@gitlab.com:joe/aida.git"
        );
    }

    #[test]
    fn gitlab_url_nonstandard_port_uses_ssh_scheme() {
        assert_eq!(
            gitlab_ssh_origin_url("gitlab.joemooney.com", Some(2222), "joe", "aida"),
            "ssh://git@gitlab.joemooney.com:2222/joe/aida.git"
        );
    }

    #[test]
    fn gitlab_url_strips_redundant_dot_git_and_namespace_slashes() {
        assert_eq!(
            gitlab_ssh_origin_url("h", None, "/grp/", "repo.git"),
            "git@h:grp/repo.git"
        );
    }

    #[test]
    fn gitlab_url_empty_namespace_omits_path_segment() {
        assert_eq!(
            gitlab_ssh_origin_url("h", None, "", "repo"),
            "git@h:repo.git"
        );
    }

    #[test]
    fn manual_recipe_names_all_three_routes() {
        let r = manual_recipe("myrepo", "main");
        assert!(r.contains("gh repo create myrepo"));
        assert!(r.contains("git@<gitlab-host>"));
        assert!(r.contains("aida remote attach"));
        assert!(r.contains("git push -u origin main"));
    }

    #[test]
    fn attach_fallback_hint_points_at_ui_and_attach() {
        let h = attach_fallback_hint("gitlab.corp.com", "myrepo");
        assert!(h.contains("gitlab.corp.com"));
        assert!(h.contains("aida remote attach"));
        assert!(h.contains("projects/new"));
    }

    fn standing(
        remote: &str,
        head: &str,
        ahead_behind: Option<(u32, u32)>,
    ) -> RemoteBranchStanding {
        RemoteBranchStanding {
            remote: remote.to_string(),
            head: Some(head.to_string()),
            ahead_behind,
            only_here: None,
        }
    }

    #[test]
    fn remote_branch_drift_classifies_fast_forward_lag_as_behind() {
        let drift = classify_remote_branch_drift(&[
            standing("origin", SHA_A, Some((0, 0))),
            standing(
                "gitlab",
                "2222222222222222222222222222222222222222",
                Some((164, 0)),
            ),
        ]);

        assert_eq!(
            drift,
            RemoteBranchDrift::Behind(vec![RemoteBehindHint {
                remote: "gitlab".to_string(),
                commits: 164,
                source_remote: "origin".to_string(),
            }])
        );
    }

    #[test]
    fn remote_branch_behind_renders_push_hint_not_divergence_guidance() {
        let drift = RemoteBranchDrift::Behind(vec![RemoteBehindHint {
            remote: "gitlab".to_string(),
            commits: 164,
            source_remote: "origin".to_string(),
        }]);
        let verdict = remote_branch_verdict(&drift);
        let guidance =
            remote_status_guidance_lines(&[("main".to_string(), Vec::new(), drift)], None, &[])
                .join("\n");

        assert!(verdict.contains("BEHIND (164 commits)"), "{verdict}");
        assert!(
            guidance.contains("git push gitlab origin/main:main"),
            "{guidance}"
        );
        assert!(!guidance.contains("remote reconcile"), "{guidance}");
        assert!(!guidance.contains("DIVERGED"), "{guidance}");
    }

    #[test]
    fn remote_branch_drift_keeps_two_sided_history_diverged() {
        let drift = classify_remote_branch_drift(&[
            standing("origin", SHA_A, Some((0, 0))),
            standing(
                "gitlab",
                "3333333333333333333333333333333333333333",
                Some((2, 1)),
            ),
        ]);

        assert_eq!(drift, RemoteBranchDrift::Diverged);
    }

    #[test]
    fn remote_branch_diverged_keeps_reconcile_guidance() {
        let guidance = remote_status_guidance_lines(
            &[("main".to_string(), Vec::new(), RemoteBranchDrift::Diverged)],
            None,
            &[],
        )
        .join("\n");

        assert!(guidance.contains("remote reconcile"), "{guidance}");
        assert!(guidance.contains("merge the divergent tips"), "{guidance}");
    }

    #[test]
    fn diverged_store_names_the_bypass_hub_and_suggests_scheduled_reconcile() {
        let mut gitlab = standing("gitlab", SHA_A, Some((0, 121)));
        gitlab.only_here = Some(121);
        let mut origin = standing(
            "origin",
            "3333333333333333333333333333333333333333",
            Some((0, 0)),
        );
        origin.only_here = Some(0);
        let guidance = remote_status_guidance_lines(
            &[(
                "aida-store".to_string(),
                vec![origin, gitlab],
                RemoteBranchDrift::Diverged,
            )],
            None,
            &[],
        )
        .join("\n");

        assert!(
            guidance.contains("gitlab has 121 aida-store commits no other hub has"),
            "{guidance}"
        );
        assert!(guidance.contains("store to gitlab only"), "{guidance}");
        assert!(!guidance.contains("origin has"), "{guidance}");
        // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
        assert!(
            guidance.contains("aida remote bridge --enable"),
            "{guidance}"
        );
        assert!(guidance.contains("aida remote"), "{guidance}");
        assert!(guidance.contains("push-hubs <hub>"), "{guidance}");
    }

    #[test]
    fn diverged_store_without_hub_only_commits_adds_no_bypass_hint() {
        let guidance = remote_status_guidance_lines(
            &[(
                "aida-store".to_string(),
                vec![standing("origin", SHA_A, Some((0, 0)))],
                RemoteBranchDrift::Diverged,
            )],
            None,
            &[],
        )
        .join("\n");

        assert!(!guidance.contains("bypassing the mirror"), "{guidance}");
        assert!(!guidance.contains("remote bridge"), "{guidance}");
    }

    #[test]
    fn gitlab_release_api_url_handles_ssh_and_https_remotes() {
        assert_eq!(
            gitlab_release_api_url("git@gitlab.joemooney.com:joemooney/aida.git", "v1.2.3")
                .as_deref(),
            Some("https://gitlab.joemooney.com/api/v4/projects/joemooney%2Faida/releases/v1.2.3")
        );
        assert_eq!(
            gitlab_release_api_url("https://gitlab.joemooney.com/joemooney/aida.git", "v1.2.3")
                .as_deref(),
            Some("https://gitlab.joemooney.com/api/v4/projects/joemooney%2Faida/releases/v1.2.3")
        );
        assert_eq!(
            gitlab_release_api_url("ssh://git@gitlab.joemooney.com:2222/ai/aida.git", "v1.2.3")
                .as_deref(),
            Some("https://gitlab.joemooney.com/api/v4/projects/ai%2Faida/releases/v1.2.3")
        );
        assert!(gitlab_release_api_url("git@github.com:joemooney/aida.git", "v1.2.3").is_none());
    }

    #[test]
    fn gitlab_release_body_counts_asset_links_release_as_present() {
        let body = r#"{
            "name": "v0.15.0",
            "tag_name": "v0.15.0",
            "assets": {
                "count": 4,
                "links": [
                    {"name": "aida-linux-x86_64", "url": "https://gitlab.example.com/o/r/-/releases/v0.15.0/downloads/aida"}
                ]
            }
        }"#;

        assert_eq!(gitlab_release_body_exists("v0.15.0", body), Some(true));
    }

    #[test]
    fn gitlab_release_body_reports_not_found_message_as_missing() {
        let body = r#"{"message":"404 Release Not Found"}"#;

        assert_eq!(gitlab_release_body_exists("v0.15.0", body), Some(false));
    }

    #[test]
    fn gitlab_release_token_reads_matching_glab_host_config() {
        let body = r#"
hosts:
  gitlab.com:
    token: public-token
  gitlab.joemooney.com:
    token: private-token
"#;

        assert_eq!(
            gitlab_release_token_from_glab_config_body("gitlab.joemooney.com", body).as_deref(),
            Some("private-token")
        );
        assert_eq!(
            gitlab_release_token_from_glab_config_body("GITLAB.JOEMOONEY.COM", body).as_deref(),
            Some("private-token")
        );
    }

    #[test]
    fn gitlab_release_token_ignores_wrong_or_blank_glab_config_entries() {
        let body = r#"
hosts:
  gitlab.joemooney.com:
    token: "   "
  gitlab.example.com:
    token: example-token
"#;

        assert_eq!(
            gitlab_release_token_from_glab_config_body("gitlab.joemooney.com", body),
            None
        );
        assert_eq!(
            gitlab_release_token_from_glab_config_body("missing.example.com", body),
            None
        );
    }

    // trace:BUG-1972 | ai:claude
    #[test]
    fn glab_config_host_key_matches_through_port_and_trailing_dot() {
        let body = "hosts:\n  gitlab.corp.example:8443:\n    token: with-port\n  other.example.:\n    token: with-dot\n";
        assert_eq!(
            gitlab_release_token_from_glab_config_body("gitlab.corp.example", body).as_deref(),
            Some("with-port")
        );
        assert_eq!(
            gitlab_release_token_from_glab_config_body("other.example", body).as_deref(),
            Some("with-dot")
        );
    }

    /// Point the config dir at a temp home and write a glab config there
    /// holding one token per `(host, token)`.
    // trace:BUG-1972 | ai:claude
    fn glab_login_fixture(
        hosts: &[(&str, &str)],
        env: &[(&'static str, Option<&str>)],
    ) -> (tempfile::TempDir, crate::test_env::EnvVarsGuard) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().display().to_string();
        let xdg = tmp.path().join(".config").display().to_string();
        let mut vars: Vec<(&'static str, Option<&str>)> = vec![
            ("HOME", Some(home.as_str())),
            ("XDG_CONFIG_HOME", Some(xdg.as_str())),
        ];
        vars.extend_from_slice(env);
        let guard = crate::test_env::EnvVarsGuard::apply(&vars);
        let mut body = String::from("hosts:\n");
        for (host, token) in hosts {
            body.push_str(&format!("  {host}:\n    token: {token}\n"));
        }
        let path = glab_config_path().expect("config dir under the temp home");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        (tmp, guard)
    }

    /// The env tokens are only a fallback: with no glab login for the host,
    /// `AIDA_GITLAB_TOKEN` beats `GITLAB_TOKEN` and the source says Env.
    // trace:BUG-1972 | ai:claude
    // trace:TASK-1748 | ai:antigravity
    #[test]
    fn gitlab_token_falls_back_to_env_without_a_glab_login_for_the_host() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (_tmp, _env) = glab_login_fixture(
            &[("gitlab.com", "glab-gitlab-com")],
            &[
                ("AIDA_GITLAB_TOKEN", Some("env-token")),
                ("GITLAB_TOKEN", Some("secondary-token")),
            ],
        );

        assert_eq!(
            gitlab_release_token_for_api_url(
                "https://gitlab.joemooney.com/api/v4/projects/ai%2Faida/releases/v0.15.0"
            )
            .as_deref(),
            Some("env-token")
        );
        assert_eq!(
            gitlab_token_for_host("gitlab.joemooney.com"),
            Some((
                "env-token".to_string(),
                GitlabTokenSource::Env("AIDA_GITLAB_TOKEN")
            ))
        );
    }

    /// BUG-1972: with an env token AND a glab login for a different host
    /// present, each host gets its own glab token, never the env one.
    // trace:BUG-1972 | ai:claude
    // trace:TASK-1748 | ai:antigravity
    #[test]
    fn gitlab_token_prefers_the_host_scoped_glab_login_over_env() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (_tmp, _env) = glab_login_fixture(
            &[
                ("gitlab.com", "glab-gitlab-com"),
                ("gitlab.joemooney.com", "glab-self-hosted"),
            ],
            &[
                ("AIDA_GITLAB_TOKEN", None),
                ("GITLAB_TOKEN", Some("env-gitlab-com-token")),
            ],
        );

        assert_eq!(
            gitlab_token_for_host("GITLAB.joemooney.com"),
            Some(("glab-self-hosted".to_string(), GitlabTokenSource::GlabHost))
        );
        assert_eq!(
            gitlab_token_for_host("gitlab.com"),
            Some(("glab-gitlab-com".to_string(), GitlabTokenSource::GlabHost))
        );
        assert_eq!(
            gitlab_release_token_for_api_url(
                "https://gitlab.joemooney.com:8443/api/v4/projects/ai%2Faida/releases/v0.15.0"
            )
            .as_deref(),
            Some("glab-self-hosted")
        );
        assert_eq!(
            gitlab_token_for_host("gitlab.example.test"),
            Some((
                "env-gitlab-com-token".to_string(),
                GitlabTokenSource::Env("GITLAB_TOKEN")
            )),
            "a host with no glab login still falls back to the env token"
        );
    }

    #[test]
    fn gitlab_release_token_extracts_host_from_api_url() {
        assert_eq!(
            gitlab_host_from_api_url(
                "https://gitlab.joemooney.com/api/v4/projects/ai%2Faida/releases/v0.15.0"
            )
            .as_deref(),
            Some("gitlab.joemooney.com")
        );
        assert_eq!(
            gitlab_host_from_api_url(
                "https://gitlab.joemooney.com:8443/api/v4/projects/ai%2Faida/releases/v0.15.0"
            )
            .as_deref(),
            Some("gitlab.joemooney.com")
        );
    }

    #[test]
    fn release_drift_guidance_mentions_missing_tags_and_gitlab_release() {
        let standings = vec![
            RemoteReleaseStanding {
                remote: "origin".to_string(),
                tag_head: Some(SHA_A.to_string()),
                gitlab_release_url: None,
                gitlab_release_exists: None,
            },
            RemoteReleaseStanding {
                remote: "gitlab".to_string(),
                tag_head: None,
                gitlab_release_url: Some(
                    "https://gitlab.example.com/api/v4/projects/o%2Fr/releases/v1.2.3".to_string(),
                ),
                gitlab_release_exists: Some(false),
            },
        ];
        let guidance = remote_status_guidance_lines(&[], Some("v1.2.3"), &standings).join("\n");

        assert!(guidance.contains("git push gitlab v1.2.3"), "{guidance}");
        assert!(
            guidance.contains("GitLab release missing on gitlab"),
            "{guidance}"
        );
    }

    #[test]
    fn known_hosts_round_trip() {
        let hosts = vec![
            KnownHost {
                host: "gitlab.joemooney.com".to_string(),
                label: Some("personal GitLab".to_string()),
                ssh_port: Some(2222),
                ssh_port_raw: None,
            },
            KnownHost {
                host: "gitlab.corp.com".to_string(),
                label: None,
                ssh_port: None,
                ssh_port_raw: None,
            },
        ];
        let body = serialize_known_hosts(&hosts);
        let parsed = parse_known_hosts(&body);
        assert_eq!(parsed, hosts);
    }

    // trace:BUG-1649 | ai:claude
    #[test]
    fn bug_1649_known_hosts_quote_and_backslash_round_trip() {
        let hosts = vec![KnownHost {
            host: "gitlab.example.com".to_string(),
            label: Some("Joe's \"work\" # GitLab C:\\Users\\RUNNER~1\\x".to_string()),
            ssh_port: Some(2222),
            ssh_port_raw: None,
        }];
        let body = serialize_known_hosts(&hosts);
        let parsed: toml::Table = toml::from_str(&body).expect("valid TOML");
        let entry = parsed["gitlab_host"].as_array().unwrap()[0]
            .as_table()
            .unwrap();
        assert_eq!(entry["label"].as_str(), hosts[0].label.as_deref());
        assert_eq!(parse_known_hosts(&body), hosts);
        // Ordinary values keep the historical basic-string rendering.
        let plain = serialize_known_hosts(&[KnownHost {
            host: "gitlab.corp.com".to_string(),
            label: Some("corp".to_string()),
            ssh_port: None,
            ssh_port_raw: None,
        }]);
        assert!(plain.contains("host = \"gitlab.corp.com\"\nlabel = \"corp\"\n"));
    }

    // trace:BUG-1650 | ai:claude
    #[test]
    fn bug_1650_string_ssh_port_survives_parse_and_resave() {
        let body = "[[gitlab_host]]\nhost = \"gitlab.example.com\"\nssh_port = \"2222\"\n";
        let parsed = parse_known_hosts(body);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].ssh_port, Some(2222));
        // The next save writes the port back (as an integer) instead of dropping it.
        let resaved = serialize_known_hosts(&parsed);
        assert_eq!(parse_known_hosts(&resaved), parsed);
        let table: toml::Table = toml::from_str(&resaved).unwrap();
        assert_eq!(
            table["gitlab_host"].as_array().unwrap()[0]["ssh_port"].as_integer(),
            Some(2222)
        );
    }

    // Review finding 5: an invalid ssh_port is not used, but it is not
    // dropped either — the next save writes it back exactly as found.
    // trace:BUG-1650 | ai:claude
    #[test]
    fn bug_1650_invalid_ssh_port_round_trips_unchanged() {
        for bad in ["\"22a\"", "\"70000\"", "70000", "\"ssh\"", "true", "-1"] {
            let body = format!("[[gitlab_host]]\nhost = \"h\"\nssh_port = {bad}\n");
            let parsed = parse_known_hosts(&body);
            assert_eq!(parsed[0].ssh_port, None, "{bad}");
            assert_eq!(parsed[0].ssh_port_raw.as_deref(), Some(bad), "{bad}");
            let resaved = serialize_known_hosts(&parsed);
            assert!(
                resaved.contains(&format!("\nssh_port = {bad}\n")),
                "{resaved}"
            );
            assert_eq!(parse_known_hosts(&resaved), parsed, "{bad}");
        }
        // The line fallback keeps it too (as a quoted string).
        let body = "not valid toml\n[[gitlab_host]]\nhost = h\nssh_port = 22a\n";
        let parsed = parse_known_hosts(body);
        assert_eq!(parsed[0].ssh_port, None);
        assert_eq!(parsed[0].ssh_port_raw.as_deref(), Some("\"22a\""));
        assert!(serialize_known_hosts(&parsed).contains("\nssh_port = \"22a\"\n"));
        // A valid port is never shadowed by a raw value.
        let ok = parse_known_hosts("[[gitlab_host]]\nhost = \"h\"\nssh_port = 2222\n");
        assert_eq!(
            (ok[0].ssh_port, ok[0].ssh_port_raw.as_deref()),
            (Some(2222), None)
        );
    }

    // trace:BUG-1650 | ai:claude
    #[test]
    fn bug_1650_line_fallback_strips_single_quotes() {
        // `not valid toml` forces the line-scan fallback.
        let body = "not valid toml\n[[gitlab_host]]\nhost = 'gitlab.example.com'\nlabel = 'work'\nssh_port = '2222'\n";
        assert!(body.parse::<toml::Table>().is_err());
        let parsed = parse_known_hosts(body);
        assert_eq!(
            parsed,
            vec![KnownHost {
                host: "gitlab.example.com".to_string(),
                label: Some("work".to_string()),
                ssh_port: Some(2222),
                ssh_port_raw: None,
            }]
        );
    }

    #[test]
    fn parse_known_hosts_ignores_other_tables_and_comments() {
        let body = "\
# a comment
[[gitlab_host]]
host = \"gitlab.example.com\"  # inline comment
ssh_port = 2222

[other_table]
host = \"should.not.count\"
";
        let parsed = parse_known_hosts(body);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].host, "gitlab.example.com");
        assert_eq!(parsed[0].ssh_port, Some(2222));
        assert_eq!(parsed[0].label, None);
    }

    #[test]
    fn parse_known_hosts_empty_body_is_empty() {
        assert!(parse_known_hosts("").is_empty());
        assert!(parse_known_hosts("# just a comment\n").is_empty());
    }

    // trace:BUG-714 | ai:claude
    #[test]
    fn emails_in_finds_registry_style_emails() {
        let text = "+email = \"jane.doe@corp.example.com\"\n+owner = \"joe\"\n";
        assert_eq!(emails_in(text), vec!["jane.doe@corp.example.com"]);
    }

    // trace:BUG-714 | ai:claude
    #[test]
    fn emails_in_dedupes_and_ignores_non_emails() {
        let text = "a@b.example a@b.example not-an-email @nodomain host@ trailing.dot@x.y.";
        assert_eq!(emails_in(text), vec!["a@b.example", "trailing.dot@x.y"]);
    }

    // trace:BUG-714 | ai:claude
    #[test]
    fn emails_in_empty_text_is_empty() {
        assert!(emails_in("").is_empty());
        assert!(emails_in("registry:\n  blocks: []\n").is_empty());
    }

    // ───────────────────── code-leg mirror fan-out (TASK-1097) ─────────────

    const SHA_A: &str = "1111111111111111111111111111111111111111";
    const ZEROS: &str = "0000000000000000000000000000000000000000";

    /// Run git in `repo`, panicking (with stderr) on failure. Test helper.
    fn git(repo: &Path, args: &[&str]) {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Init a git repo with one commit on `main`, returning its HEAD sha.
    fn init_repo_with_commit(root: &Path) -> String {
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("file.txt"), "hello\n").unwrap();
        git(root, &["add", "file.txt"]);
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        git_out(root, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn mirror_refspecs_skip_store_branch_and_deletions() {
        let lines = format!(
            "refs/heads/main {SHA_A} refs/heads/main {ZEROS}\n\
             refs/heads/aida-store {SHA_A} refs/heads/aida-store {ZEROS}\n\
             (delete) {ZEROS} refs/heads/old-branch {SHA_A}\n\
             refs/tags/v1 {SHA_A} refs/tags/v1 {ZEROS}\n"
        );
        assert_eq!(
            mirror_push_refspecs(&lines),
            vec![
                format!("{SHA_A}:refs/heads/main"),
                format!("{SHA_A}:refs/tags/v1"),
            ]
        );
        assert!(mirror_push_refspecs("").is_empty());
        assert!(mirror_push_refspecs("garbage line\n").is_empty());
    }

    #[test]
    fn mirror_hook_script_is_a_posix_best_effort_shim() {
        let s = mirror_pre_push_hook_script();
        assert!(s.starts_with("#!/bin/sh\n"), "hook must run under /bin/sh");
        assert!(
            s.contains(MIRROR_HOOK_MARKER),
            "installer must recognize its own hook"
        );
        assert!(
            s.contains("|| true"),
            "a mirror failure must never fail the hook"
        );
        assert!(
            s.trim_end().ends_with("exit 0"),
            "the mirror leg must never block the push"
        );
        assert!(s.contains("--dry-run") && s.contains(" -n "));
        // TASK-1330: the identity hygiene gate runs first and, unlike the
        // best-effort mirror leg, IS allowed to refuse the push (fail-closed).
        // trace:TASK-1330 | ai:claude
        assert!(
            s.contains("aida identity check-push \"$1\" || exit 1"),
            "identity gate violations must refuse the push"
        );
        assert!(
            s.contains("refs=$(cat)"),
            "stdin must be captured once and fed to both consumers"
        );
    }

    // This integration seam executes a POSIX `/bin/sh` hook; native Windows
    // runners do not provide `/bin/sh`. The script remains covered on Windows
    // by `mirror_hook_script_is_a_posix_best_effort_shim` above.
    // trace:BUG-1777 | ai:codex
    #[cfg(unix)]
    #[test]
    fn mirror_hook_forwards_dry_run_spellings_as_preview_only() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = tmp.path().join("calls");
        let fake_aida = bin.join("aida");
        // trace:BUG-1725 | ai:claude
        crate::test_exec::write_executable(
            &fake_aida,
            format!(
                "#!/bin/sh\nif [ \"$3\" = --help ]; then exit 0; fi\nprintf '%s\\n' \"$*\" >> '{}'\n",
                log.display()
            ),
        );
        let fake_ps = bin.join("ps");
        crate::test_exec::write_executable(
            &fake_ps,
            "#!/bin/sh\nprintf '%s\\n' \"$AIDA_TEST_PARENT_ARGS\"\n",
        );
        let hook = tmp.path().join("pre-push");
        crate::test_exec::write_executable(&hook, mirror_pre_push_hook_script());

        for args in ["git push --dry-run origin main", "git push origin main -n"] {
            let status = Command::new("/bin/sh")
                .arg(&hook)
                .arg("origin")
                .env("PATH", &bin)
                .env("AIDA_TEST_PARENT_ARGS", args)
                .stdin(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let status = Command::new("/bin/sh")
            .arg(&hook)
            .arg("origin")
            .env("PATH", &bin)
            .env("AIDA_TEST_PARENT_ARGS", "git push origin main")
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        let calls = std::fs::read_to_string(log).unwrap();
        let calls: Vec<_> = calls.lines().collect();
        // TASK-1330: the identity gate runs over the same captured ref lines
        // before each mirror fan-out. trace:TASK-1330 | ai:claude
        assert_eq!(
            calls,
            [
                "identity check-push origin",
                "remote mirror-push origin --dry-run",
                "identity check-push origin",
                "remote mirror-push origin --dry-run",
                "identity check-push origin",
                "remote mirror-push origin"
            ]
        );
    }

    #[test]
    fn mirror_push_dry_run_does_not_update_mirror_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sha = init_repo_with_commit(&project);
        git(tmp.path(), &["init", "-q", "--bare", "origin.git"]);
        git(
            &project,
            &[
                "remote",
                "add",
                "origin",
                tmp.path().join("origin.git").to_str().unwrap(),
            ],
        );
        git(&project, &["push", "-q", "origin", "main"]);
        let mirror = tmp.path().join("mirror.git");
        git(tmp.path(), &["init", "-q", "--bare", "mirror.git"]);
        git(
            &project,
            &["remote", "add", "mirror", mirror.to_str().unwrap()],
        );
        std::fs::create_dir_all(project.join(".aida")).unwrap();
        std::fs::write(
            project.join(".aida/config.toml"),
            "[store.sync]\nmirror_remotes = [\"mirror\"]\n",
        )
        .unwrap();
        let lines = format!("refs/heads/main {sha} refs/heads/main {ZEROS}\n");

        run_mirror_push(&project, "origin", &lines, true).unwrap();
        assert!(git_out(&mirror, &["rev-parse", "refs/heads/main"]).is_none());
    }

    #[test]
    fn add_mirror_remote_to_config_is_idempotent_and_preserves_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join(".aida");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg = cfg_dir.join("config.toml");
        std::fs::write(&cfg, "# keep me\n[node]\nid = \"1\"\n").unwrap();

        assert!(add_mirror_remote_to_config(tmp.path(), "gitlab").unwrap());
        assert!(!add_mirror_remote_to_config(tmp.path(), "gitlab").unwrap());
        assert!(add_mirror_remote_to_config(tmp.path(), "backup").unwrap());

        let body = std::fs::read_to_string(&cfg).unwrap();
        assert!(body.contains("# keep me"), "comments preserved: {body}");
        assert!(
            body.contains("id = \"1\""),
            "unrelated keys preserved: {body}"
        );
        let parsed = crate::read_store_sync_config(tmp.path()).unwrap();
        assert_eq!(
            parsed.mirror_remotes,
            vec!["gitlab".to_string(), "backup".to_string()]
        );
    }

    #[test]
    fn add_mirror_remote_upgrades_bare_string_shorthand() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join(".aida");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "[store.sync]\nmirror_remotes = \"gitlab\"\n",
        )
        .unwrap();
        assert!(!add_mirror_remote_to_config(tmp.path(), "gitlab").unwrap());
        assert!(add_mirror_remote_to_config(tmp.path(), "backup").unwrap());
        let parsed = crate::read_store_sync_config(tmp.path()).unwrap();
        assert_eq!(
            parsed.mirror_remotes,
            vec!["gitlab".to_string(), "backup".to_string()]
        );
    }

    #[test]
    fn run_mirror_push_is_a_noop_for_non_origin_pushes() {
        let tmp = tempfile::tempdir().unwrap();
        // Not even a git repo — must still be Ok and touch nothing.
        run_mirror_push(
            tmp.path(),
            "gitlab",
            "refs/heads/main x refs/heads/main y\n",
            false,
        )
        .unwrap();
    }

    // A code push to origin lands on the mirror hub; a dead mirror is
    // reported as a failure (non-zero) without stopping the other hubs; the
    // store branch is not touched. Local file remotes only — no network.
    #[test]
    fn run_mirror_push_fans_out_and_survives_dead_mirror() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sha = init_repo_with_commit(&project);
        git(tmp.path(), &["init", "-q", "--bare", "origin.git"]);
        git(
            &project,
            &[
                "remote",
                "add",
                "origin",
                tmp.path().join("origin.git").to_str().unwrap(),
            ],
        );
        git(&project, &["push", "-q", "origin", "main"]);

        let mirror = tmp.path().join("mirror.git");
        git(tmp.path(), &["init", "-q", "--bare", "mirror.git"]);
        git(
            &project,
            &["remote", "add", "mirror", mirror.to_str().unwrap()],
        );
        let dead = tmp.path().join("does-not-exist.git");
        git(&project, &["remote", "add", "dead", dead.to_str().unwrap()]);

        let cfg_dir = project.join(".aida");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "[store.sync]\nmirror_remotes = [\"dead\", \"mirror\", \"unconfigured\"]\n",
        )
        .unwrap();

        let lines = format!(
            "refs/heads/main {sha} refs/heads/main {ZEROS}\n\
             refs/heads/aida-store {sha} refs/heads/aida-store {ZEROS}\n"
        );
        // BUG-1676: every hub is still attempted (main lands on the live
        // mirror below), the unconfigured hub is a reported skip, and the
        // dead hub's failure now surfaces as a non-zero exit instead of a
        // silent 0.
        let err = run_mirror_push(&project, "origin", &lines, false).unwrap_err();
        assert!(
            err.to_string().contains("1 mirror push(es) failed")
                && err.to_string().contains("dead"),
            "the dead mirror must be reported as a failure: {err}"
        );

        let mirrored =
            git_out(&mirror, &["rev-parse", "refs/heads/main"]).map(|s| s.trim().to_string());
        assert_eq!(
            mirrored.as_deref(),
            Some(sha.as_str()),
            "main must land on the mirror"
        );
        assert!(
            git_out(&mirror, &["rev-parse", "--verify", "refs/heads/aida-store"]).is_none(),
            "the store branch must NOT be mirrored by the code hook"
        );
    }

    /// Commit `name` with `content` in `repo`'s current branch. Test helper.
    // trace:BUG-1676 | ai:claude
    fn commit_file(repo: &Path, name: &str, content: &str, msg: &str) -> String {
        std::fs::write(repo.join(name), content).unwrap();
        git(repo, &["add", name]);
        git(
            repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "-m",
                msg,
            ],
        );
        git_out(repo, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }

    fn tip(repo: &Path, branch: &str) -> Option<String> {
        git_out(
            repo,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )
        .map(|s| s.trim().to_string())
    }

    /// BUG-1676 fixture: a project clone with an `origin` bare hub and a
    /// `mirror` bare hub, `main` and an orphan `aida-store` both pushed to
    /// origin, and `[store.sync] mirror_remotes = ["mirror"]`. Returns
    /// (project, origin, mirror).
    // trace:BUG-1676 | ai:claude
    fn two_hub_fixture(tmp: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let project = tmp.join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);
        git(tmp, &["init", "-q", "--bare", "origin.git"]);
        git(tmp, &["init", "-q", "--bare", "mirror.git"]);
        let origin = tmp.join("origin.git");
        let mirror = tmp.join("mirror.git");
        git(
            &project,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(
            &project,
            &["remote", "add", "mirror", mirror.to_str().unwrap()],
        );
        git(&project, &["push", "-q", "origin", "main"]);
        // A clone's origin/HEAD, which the main guard check resolves.
        // trace:TASK-2163 | ai:claude
        git(&project, &["remote", "set-head", "origin", "main"]);
        // The spec store: an orphan branch, pushed to origin only (the way
        // every targeted `aida edit` write pushes it).
        git(&project, &["checkout", "-q", "--orphan", STORE_BRANCH]);
        git(&project, &["rm", "-rfq", "--cached", "."]);
        std::fs::remove_file(project.join("file.txt")).unwrap();
        commit_file(&project, "objects.yaml", "specs: []\n", "store init");
        git(&project, &["push", "-q", "origin", STORE_BRANCH]);
        git(&project, &["checkout", "-q", "main"]);
        let cfg_dir = project.join(".aida");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "[store.sync]\nmirror_remotes = [\"mirror\"]\n",
        )
        .unwrap();
        (project, origin, mirror)
    }

    /// Advance `branch` on origin from a second clone — the shape of a
    /// forge-side squash merge (main) or another clone's store push
    /// (aida-store): the project's local branch never pushes it.
    // trace:BUG-1676 | ai:claude
    fn advance_on_origin(tmp: &Path, origin: &Path, branch: &str, name: &str) -> String {
        let other = tmp.join(format!("other-{branch}"));
        git(
            tmp,
            &[
                "clone",
                "-q",
                "--branch",
                branch,
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        let sha = commit_file(&other, name, "changed\n", &format!("advance {branch}"));
        git(&other, &["push", "-q", "origin", branch]);
        sha
    }

    /// Declare `project`'s push hubs in the store-local layer under `home`
    /// (the test's AIDA_HOME).
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    fn declare_push_hubs(home: &Path, project: &Path, hubs: &[&str]) {
        let hubs: Vec<String> = hubs.iter().map(|h| h.to_string()).collect();
        crate::store_local::write_push_hubs(
            &home
                .join(".aida")
                .join(crate::store_local::LOCAL_LAYER_FILE),
            &crate::store_local::clone_key(project),
            Some(&hubs),
        )
        .unwrap();
    }

    // mirror-sync on a clone whose push hubs exclude origin skips the store
    // branch (origin's older tip would be rejected on its hubs), still
    // mirrors main, and leaves origin's store ref unchanged.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097.acb959c8 | ai:claude
    #[test]
    fn story_097_mirror_sync_skips_the_store_when_push_hubs_exclude_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, origin, mirror) = two_hub_fixture(tmp.path());
        declare_push_hubs(home.path(), &project, &["mirror"]);
        let main_sha = advance_on_origin(tmp.path(), &origin, "main", "merged.txt");
        let store_sha = advance_on_origin(tmp.path(), &origin, STORE_BRANCH, "spec.yaml");

        let report = mirror_sync_hubs(&project).unwrap();
        assert!(
            report.skipped.iter().any(|s| s.starts_with(STORE_BRANCH)),
            "{report:?}"
        );
        assert_eq!(tip(&mirror, "main").as_deref(), Some(main_sha.as_str()));
        assert!(tip(&mirror, STORE_BRANCH).is_none(), "store not mirrored");
        assert_eq!(
            tip(&origin, STORE_BRANCH).as_deref(),
            Some(store_sha.as_str())
        );

        // push_hubs = [origin]: the mirror is excluded, so the store is not
        // pushed there either.
        declare_push_hubs(home.path(), &project, &["origin"]);
        let report = mirror_sync_hubs(&project).unwrap();
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.contains("not one of this clone's push hubs")),
            "{report:?}"
        );
        assert!(tip(&mirror, STORE_BRANCH).is_none());
    }

    // trace:BUG-2759 | ai:codex
    #[test]
    fn reconcile_refusal_displays_merge_validation_cause() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, _, _) = two_hub_fixture(tmp.path());
        std::fs::write(project.join(".git/info/exclude"), ".aida-store/\n.aida/\n").unwrap();
        git(
            &project,
            &["worktree", "add", "-q", ".aida-store", STORE_BRANCH],
        );
        let store = project.join(".aida-store");
        std::fs::create_dir_all(store.join("registry")).unwrap();
        let contact = "other@example.invalid";
        commit_file(&store, "registry/contact.txt", contact, "contact");
        declare_push_hubs(home.path(), &project, &["mirror"]);

        let output = handle_remote_reconcile(&project, true, false, false)
            .unwrap_err()
            .to_string();
        assert!(
            output.contains("reconcile refused; nothing was pushed"),
            "{output}"
        );
        assert!(
            output.contains("reconcile would publish registry content"),
            "{output}"
        );
        assert!(output.contains(contact), "{output}");
    }

    /// A store worktree on the two-hub fixture, both hubs declared push hubs.
    // trace:BUG-2759 | ai:claude
    fn reconcile_store(tmp: &Path, home: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let (project, origin, mirror) = two_hub_fixture(tmp);
        std::fs::write(project.join(".git/info/exclude"), ".aida-store/\n.aida/\n").unwrap();
        git(
            &project,
            &["worktree", "add", "-q", ".aida-store", STORE_BRANCH],
        );
        declare_push_hubs(home, &project, &["origin", "mirror"]);
        let store = project.join(".aida-store");
        (project, origin, mirror, store)
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-018 | ai:codex
    #[test]
    fn reconcile_refuses_before_fetch_and_recovers_a_supported_conflict() {
        use aida_core::{db::store_write_lock_contended_for, exec_context::Environment};
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        if let Some(project) = Environment::capture().get("BUG_2887_DRY_RUN_PROJECT") {
            handle_remote_reconcile(Path::new(project), false, true, false).unwrap();
            return;
        }
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use aida_core::git_ops;
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut env = crate::test_env::EnvVarsGuard::snapshot(&["AIDA_HOME", "PATH"]);
        env.set_key("AIDA_HOME", home.path());
        let (project, origin, mirror, store) = reconcile_store(tmp.path(), home.path());
        let ledger = "schedule/job.yaml";
        let newer = "last_run: 2026-12-07T12:00:00Z\n";
        std::fs::create_dir(store.join("schedule")).unwrap();
        commit_file(&store, ledger, "last_run: 2026-12-07T10:00:00Z\n", "base");
        git(&store, &["checkout", "-qb", "incoming"]);
        commit_file(&store, ledger, newer, "incoming");
        git(&store, &["push", "-q", "origin", "incoming:aida-store"]);
        git(&store, &["checkout", "-q", STORE_BRANCH]);
        let ours = commit_file(&store, ledger, "last_run: 2026-12-07T11:00:00Z\n", "local");
        git(
            &store,
            &["update-ref", "refs/remotes/origin/aida-store", &ours],
        );
        git(&store, &["fetch", "-q", "origin", "main"]);
        git_ops::configure_user(&store, "Test", "test@example.invalid").unwrap();
        git(&store, &["checkout", "-q", "--detach"]);
        let failed = |args: &[&str]| assert!(git_out(&store, args).is_none(), "{args:?}");
        failed(&["merge", "--no-commit", "incoming"]);
        let gitdir = git_ops::worktree_gitdir_path(&store).unwrap();
        let read = |path: PathBuf| std::fs::read(path).unwrap();
        let snapshot = || {
            (
                ["HEAD", "index", "FETCH_HEAD", "MERGE_HEAD"].map(|name| read(gitdir.join(name))),
                git_out(&store, &["show-ref"]).unwrap(),
                git_out(&store, &["ls-files", "-co", "--exclude-standard"]).unwrap(),
                [ledger, "objects.yaml"].map(|name| read(store.join(name))),
            )
        };
        let before = snapshot();
        let err = handle_remote_reconcile(&project, true, false, false).unwrap_err();
        assert!(err.to_string().contains("Nothing was written"));
        assert_eq!(snapshot(), before);
        let err = git_ops::ensure_store_write_safe(&store)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("merge is in progress") && !err.contains("--abort"),
            "{err}"
        );
        let dry_run = || {
            let test = std::thread::current();
            let out = Command::new("/proc/self/exe")
                .args(["--exact", test.name().unwrap(), "--nocapture"])
                .env("BUG_2887_DRY_RUN_PROJECT", &project)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(2), "{out:?}");
            let stdout = String::from_utf8(out.stdout).unwrap();
            serde_json::from_str::<serde_json::Value>(&stdout[stdout.find('{').unwrap()..]).unwrap()
        };
        let interrupted_plan = dry_run();
        assert_eq!(interrupted_plan["diverged"], true);
        git(&store, &["merge", "--abort"]);
        assert_eq!(dry_run(), interrupted_plan);
        git(&store, &["checkout", "-q", STORE_BRANCH]);
        failed(&["rebase", "incoming"]);
        let err = git_ops::ensure_store_write_safe(&store)
            .unwrap_err()
            .to_string();
        assert_eq!(err, format!("refusing AIDA store write: store worktree detached / rebase in progress. Run `git -C {} rebase --continue` to finish recovery or `git -C {} rebase --abort`, then retry the AIDA command", store.display(), store.display()));
        git(&store, &["rebase", "--abort"]);
        let fifo = tmp.path().join("release-merge");
        let fifo_status = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(fifo_status.unwrap().success());
        let mut fifo_options = std::fs::File::options();
        fifo_options.read(true).write(true);
        let mut release = fifo_options.open(&fifo).unwrap();
        // Store Git pins its own hooks. Pause immediately before Git commits the resolved merge.
        let wrapper = tmp.path().join("git");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \"$*\" in *' commit --no-edit') timeout 30 head -n 1 < '{}' || exit $?;; esac\nexec /usr/bin/git \"$@\"\n",
                fifo.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut path = tmp.path().as_os_str().to_owned();
        path.push(":");
        path.push(Environment::capture().get("PATH").unwrap_or_default());
        env.set_key("PATH", path);
        let wait_for = |ready: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !ready() {
                assert!(Instant::now() < deadline, "merge or contention timeout");
                std::thread::yield_now();
            }
        };
        let reconcile = || handle_remote_reconcile(&project, true, false, false);
        std::thread::scope(|scope| {
            let first = scope.spawn(reconcile);
            wait_for(&|| gitdir.join("MERGE_HEAD").is_file());
            let before = store_write_lock_contended_for(&store);
            let second = scope.spawn(reconcile);
            wait_for(&|| store_write_lock_contended_for(&store) > before);
            let findings = crate::doctor_root::collect_doctor_findings(
                &project,
                &Default::default(),
                Some("store-worktree"),
            )
            .unwrap();
            assert!(findings.is_empty(), "{findings:?}");
            assert!(!second.is_finished());
            writeln!(release, "continue").unwrap();
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
        });
        let landed = git_ops::head_sha(&store).unwrap();
        assert_eq!(tip(&origin, STORE_BRANCH).unwrap(), landed);
        assert_eq!(tip(&mirror, STORE_BRANCH).unwrap(), landed);
        assert_eq!(read(store.join(ledger)), newer.trim_end().as_bytes());
    }

    // The consent gate flags only emails a receiving hub lacks: one already on
    // every hub passes; a new one is still refused, named with its hubs.
    // trace:BUG-2759 | ai:claude
    #[test]
    fn bug_2759_consent_gate_skips_emails_every_hub_already_has() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, origin, mirror, store) = reconcile_store(tmp.path(), home.path());
        let known = "operator@example.invalid";
        std::fs::create_dir_all(store.join("registry")).unwrap();
        commit_file(
            &store,
            "registry/contact.txt",
            &format!("{known}\n"),
            "known",
        );
        git(&store, &["push", "-q", "origin", STORE_BRANCH]);
        git(&store, &["push", "-q", "mirror", STORE_BRANCH]);

        let fresh = "newcomer@example.invalid";
        commit_file(
            &store,
            "registry/team.txt",
            &format!("{known}\nowner {fresh}\n"),
            "new contact",
        );
        let err = handle_remote_reconcile(&project, true, false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("{fresh} (new to ")), "{err}");
        assert!(err.contains("origin") && err.contains("mirror"), "{err}");
        assert!(!err.contains(known), "{err}");
        assert!(!err.contains("one hub only"), "{err}");

        let scrubbed = commit_file(&store, "registry/team.txt", &format!("{known}\n"), "scrub");
        handle_remote_reconcile(&project, true, false, false).unwrap();
        assert_eq!(
            tip(&origin, STORE_BRANCH).as_deref(),
            Some(scrubbed.as_str())
        );
        assert_eq!(
            tip(&mirror, STORE_BRANCH).as_deref(),
            Some(scrubbed.as_str())
        );
    }

    // A second writer pushes to origin between reconcile's union and its push
    // (a real non-fast-forward race); reconcile re-fetches, re-unions and
    // lands both writes on every hub in its one retry.
    // trace:BUG-2759 | ai:claude
    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.acced531 trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.Tests | ai:codex
    #[test]
    fn bug_2759_reconcile_retries_once_after_a_concurrent_push() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, origin, mirror, store) = reconcile_store(tmp.path(), home.path());
        let ours = commit_file(&store, "spec.yaml", "id: X\n", "local store write");
        let other = tmp.path().join("other-writer");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--branch",
                STORE_BRANCH,
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        let theirs = commit_file(&other, "theirs.yaml", "id: Y\n", "concurrent write");

        let mut attempted = Vec::new();
        let mut push = |repo: &Path, remote: &str, sha: &str| {
            if remote == "origin" && attempted.is_empty() {
                git(&other, &["push", "-q", "origin", STORE_BRANCH]);
            }
            attempted.push(remote.to_owned());
            aida_core::git_ops::push_exact_outcome(repo, remote, sha, STORE_BRANCH)
        };
        reconcile_with_push(&project, true, true, false, &mut push).unwrap();
        assert_eq!(attempted, ["origin", "origin", "mirror"]);
        let landed = tip(&origin, STORE_BRANCH).unwrap();
        assert_eq!(tip(&mirror, STORE_BRANCH).as_deref(), Some(landed.as_str()));
        for write in [&ours, &theirs] {
            assert!(
                aida_core::git_ops::is_ancestor(&origin, write, &landed).unwrap(),
                "{write} missing from {landed}"
            );
        }
    }

    // A concurrent writer wins origin on every pass: reconcile stops after
    // RECONCILE_ATTEMPTS passes and its error names origin and the race cause,
    // without the misleading "once they are reachable".
    // trace:BUG-2759 | ai:claude
    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.ac75e2b1 trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.acced531 | ai:codex
    #[test]
    fn bug_2759_reconcile_reports_the_race_after_its_bounded_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, origin, mirror, store) = reconcile_store(tmp.path(), home.path());
        git(&store, &["push", "-q", "mirror", STORE_BRANCH]);
        let mirror_before = tip(&mirror, STORE_BRANCH).unwrap();
        commit_file(&store, "spec.yaml", "id: X\n", "local store write");
        let other = tmp.path().join("other-writer");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--branch",
                STORE_BRANCH,
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );

        let mut origin_pushes = 0;
        let mut push = |repo: &Path, remote: &str, sha: &str| {
            if remote == "origin" {
                origin_pushes += 1;
                let file = format!("theirs-{origin_pushes}.yaml");
                commit_file(&other, &file, "id: Y\n", "concurrent write");
                git(&other, &["push", "-q", "origin", STORE_BRANCH]);
            }
            aida_core::git_ops::push_exact_outcome(repo, remote, sha, STORE_BRANCH)
        };
        let err = reconcile_with_push(&project, true, true, false, &mut push)
            .unwrap_err()
            .to_string();
        assert_eq!(origin_pushes, RECONCILE_ATTEMPTS, "{err}");
        assert_eq!(tip(&mirror, STORE_BRANCH), Some(mirror_before));
        assert!(err.contains("1 hub push(es) failed"), "{err}");
        assert!(
            err.contains(&format!(
                "origin: rejected — a concurrent push moved it again after {RECONCILE_ATTEMPTS} reconcile attempts"
            )),
            "{err}"
        );
        assert!(!err.contains("once they are reachable"), "{err}");
        assert!(
            err.contains("skipped because origin failed: mirror"),
            "{err}"
        );
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.ac75e2b1 trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.Tests | ai:codex
    #[test]
    fn reconcile_reports_origin_failure_and_plans_origin_first() {
        use aida_core::exec_context::Environment;
        const CHILD: &str = "RECONCILE_ORIGIN_PLAN_TEST_CHILD";
        let Some(root) = Environment::capture().get(CHILD).map(PathBuf::from) else {
            let root = tempfile::tempdir().unwrap();
            let output = Command::new("/proc/self/exe")
                .args([
                    "--exact",
                    "remote_create::tests::reconcile_reports_origin_failure_and_plans_origin_first",
                    "--nocapture",
                ])
                .env(CHILD, root.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{stdout}\n{stderr}");
            let report: serde_json::Value = stdout
                .lines()
                .find_map(|line| serde_json::from_str(line).ok())
                .unwrap();
            assert_eq!(
                report["skipped_due_to_origin"],
                serde_json::json!(["mirror"])
            );
            assert_eq!(report["push_failures"].as_array().unwrap().len(), 1);
            assert!(stdout.contains("skipped because origin failed: mirror"));
            assert!(stdout.contains("push the result to: origin, mirror"));
            return;
        };

        let home = root.join("home");
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);
        let (project, origin, mirror, store) = reconcile_store(&root, &home);
        git(&store, &["push", "-q", "mirror", STORE_BRANCH]);
        let before = tip(&mirror, STORE_BRANCH);
        commit_file(&store, "spec.yaml", "id: X\n", "local store write");
        git(
            &origin,
            &["config", "receive.hideRefs", "refs/heads/aida-store"],
        );
        for json in [true, false] {
            let result = handle_remote_reconcile(&project, true, json, false);
            assert_eq!(tip(&mirror, STORE_BRANCH), before);
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("skipped because origin failed: mirror"),
                "{err}"
            );
            assert!(err.contains("1 hub push(es) failed"), "{err}");
            if json {
                assert!(err.contains("deny updating a hidden ref"), "{err}");
                std::fs::remove_dir_all(&origin).unwrap();
            } else {
                assert!(err.contains("appear to be a git repository"), "{err}");
            }
        }
        handle_remote_reconcile(&project, false, false, false).unwrap();
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.ac75e2b1 trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.Tests | ai:codex
    #[test]
    fn reconcile_origin_failure_leaves_the_mirror_unchanged() {
        use aida_core::git_ops::{self, PushFailure, PushOutcome};

        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, origin, mirror, store) = reconcile_store(tmp.path(), home.path());
        git(&store, &["push", "-q", "mirror", STORE_BRANCH]);
        let before = tip(&origin, STORE_BRANCH);
        commit_file(&store, "spec.yaml", "id: X\n", "local store write");

        for origin_error in [false, true] {
            let mut attempted = Vec::new();
            let mut push = |repo: &Path, remote: &str, sha: &str| {
                attempted.push(remote.to_owned());
                match (remote, origin_error) {
                    ("origin", true) => anyhow::bail!("connection refused"),
                    ("origin", false) => Ok(PushOutcome::Failed {
                        kind: PushFailure::Unreachable,
                        stderr: "connection refused".into(),
                    }),
                    _ => git_ops::push_exact_outcome(repo, remote, sha, STORE_BRANCH),
                }
            };
            let err = reconcile_with_push(&project, true, true, false, &mut push)
                .unwrap_err()
                .to_string();
            assert_eq!(tip(&mirror, STORE_BRANCH), before);
            assert_eq!(attempted, ["origin"]);
            assert!(
                err.contains("origin:") && err.contains("connection refused"),
                "{err}"
            );
            assert!(
                err.contains("skipped because origin failed: mirror"),
                "{err}"
            );
            assert!(err.contains("1 hub push(es) failed"), "{err}");
        }
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016 | ai:codex
    #[test]
    fn reconcile_origin_push_refuses_a_policy_redirect() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, origin, mirror, store) = reconcile_store(tmp.path(), home.path());
        crate::store_local::install_store_push_gate();
        let origin_before = tip(&origin, STORE_BRANCH);
        commit_file(&store, "spec.yaml", "id: X\n", "local store write");
        let mut push = |repo: &Path, remote: &str, sha: &str| {
            assert_eq!(remote, "origin");
            declare_push_hubs(home.path(), &project, &["mirror"]);
            aida_core::git_ops::push_exact_to_remote(repo, remote, sha, STORE_BRANCH)
        };
        let err = reconcile_with_push(&project, true, true, false, &mut push)
            .unwrap_err()
            .to_string();
        assert!(err.contains("push hubs exclude `origin`"), "{err}");
        assert!(
            err.contains("skipped because origin failed: mirror"),
            "{err}"
        );
        assert_eq!(tip(&origin, STORE_BRANCH), origin_before);
        assert_eq!(tip(&mirror, STORE_BRANCH), None);
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.ac75e2b1 trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.ac68014f trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.Tests | ai:codex
    #[test]
    fn reconcile_push_order_and_exact_union() {
        for (origin_name, already_has_union, expected_order) in [
            ("origin", false, &["origin", "mirror"][..]),
            ("origin", true, &["mirror"][..]),
            ("upstream", false, &["mirror", "upstream"][..]),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
            let (project, origin, mirror, store) = reconcile_store(tmp.path(), home.path());
            let union = commit_file(&store, "spec.yaml", "id: X\n", "local store write");
            if already_has_union {
                git(&store, &["push", "-q", "origin", STORE_BRANCH]);
            }
            if origin_name != "origin" {
                git(&project, &["remote", "rename", "origin", origin_name]);
                declare_push_hubs(home.path(), &project, &[origin_name, "mirror"]);
            }
            assert_eq!(
                aida_core::git_ops::list_remotes(&project),
                ["mirror", origin_name]
            );
            let mut attempted = Vec::new();
            let mut push = |repo: &Path, remote: &str, sha: &str| {
                attempted.push(remote.to_owned());
                assert_eq!(sha, union);
                aida_core::git_ops::push_exact_to_remote(repo, remote, sha, STORE_BRANCH)
            };
            reconcile_with_push(&project, true, true, false, &mut push).unwrap();
            assert_eq!(attempted, expected_order);
            assert_eq!(tip(&origin, STORE_BRANCH).as_deref(), Some(union.as_str()));
            assert_eq!(tip(&mirror, STORE_BRANCH).as_deref(), Some(union.as_str()));
        }
    }

    // An unreachable hub's error names the hub and git's cause, and keeps the
    // "once they are reachable" advice.
    // trace:BUG-2759 | ai:claude
    #[test]
    fn bug_2759_unreachable_hub_error_names_hub_and_cause() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, _origin, _mirror, store) = reconcile_store(tmp.path(), home.path());
        commit_file(&store, "spec.yaml", "id: X\n", "local store write");
        let mut push = |repo: &Path, remote: &str, sha: &str| {
            if remote == "mirror" {
                anyhow::bail!("ssh: connect to host mirror: Connection refused");
            }
            aida_core::git_ops::push_exact_outcome(repo, remote, sha, STORE_BRANCH)
        };
        let err = reconcile_with_push(&project, true, true, false, &mut push)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("mirror: ssh: connect to host mirror: Connection refused"),
            "{err}"
        );
        assert!(err.contains("once they are reachable"), "{err}");
    }

    // Agent output mode (redirected stdout) keeps only an error's first line:
    // the flattened chain still carries every cause, multi-line git text too.
    // trace:BUG-2759 | ai:claude
    #[test]
    fn bug_2759_agent_error_block_keeps_every_cause() {
        let err = anyhow::anyhow!("CONFLICT in registry/blocks.yaml\nAutomatic merge failed")
            .context("union merge of abc123 failed")
            .context("reconcile refused; nothing was pushed");
        let flat = one_line_cause_chain(&err);
        let block = crate::agent_errors::agent_error_block(&flat, &format!("{flat:?}"));
        for part in [
            "reconcile refused",
            "union merge of abc123 failed",
            "CONFLICT in registry/blocks.yaml",
            "Automatic merge failed",
        ] {
            assert!(block.contains(part), "{part} missing: {block}");
        }
    }

    // reconcile on a clone whose push hubs are [mirror] reads origin but
    // pushes the union to the mirror only.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097.acb959c8 | ai:claude
    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.ac68014f trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016.Tests | ai:codex
    #[test]
    fn story_097_reconcile_pushes_only_to_the_declared_hubs() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (project, origin, mirror) = two_hub_fixture(tmp.path());
        let origin_store = tip(&origin, STORE_BRANCH).unwrap();
        std::fs::write(project.join(".git/info/exclude"), ".aida-store/\n.aida/\n").unwrap();
        git(
            &project,
            &["worktree", "add", "-q", ".aida-store", STORE_BRANCH],
        );
        let store = project.join(".aida-store");
        let local = commit_file(&store, "spec.yaml", "id: X\n", "local store write");
        declare_push_hubs(home.path(), &project, &["mirror"]);

        handle_remote_reconcile(&project, true, true, false).unwrap();
        assert_eq!(tip(&mirror, STORE_BRANCH).as_deref(), Some(local.as_str()));
        assert_eq!(
            tip(&origin, STORE_BRANCH).as_deref(),
            Some(origin_store.as_str()),
            "origin is read, never pushed"
        );
    }

    // BUG-1676 acceptance 3: after a merge that only origin saw, both `main`
    // and `aida-store` reach the mirror hub; a second sync is a no-op.
    #[test]
    fn bug_1676_mirror_sync_pushes_main_and_store_to_the_mirror_after_a_forge_side_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let (project, origin, mirror) = two_hub_fixture(tmp.path());
        let main_sha = advance_on_origin(tmp.path(), &origin, "main", "merged.txt");
        let store_sha = advance_on_origin(tmp.path(), &origin, STORE_BRANCH, "spec.yaml");
        assert_ne!(
            tip(&project, "main").as_deref(),
            Some(main_sha.as_str()),
            "precondition: the local main is behind origin (forge-side merge)"
        );
        assert!(
            tip(&mirror, "main").is_none(),
            "precondition: the mirror is empty"
        );

        // trace:TASK-1581 | ai:antigravity — test-local count of pushed rows.
        let pushed = |r: &MirrorSyncReport| {
            r.rows
                .iter()
                .filter(|row| matches!(row.outcome, MirrorSyncOutcome::Pushed { .. }))
                .count()
        };
        let report = mirror_sync_hubs(&project).unwrap();
        assert!(report.skipped.is_empty(), "nothing skipped: {report:?}");
        assert!(report.failures().is_empty(), "no failures: {report:?}");
        assert_eq!(
            pushed(&report),
            2,
            "main and the store both pushed: {report:?}"
        );
        assert_eq!(tip(&mirror, "main").as_deref(), Some(main_sha.as_str()));
        assert_eq!(
            tip(&mirror, STORE_BRANCH).as_deref(),
            Some(store_sha.as_str())
        );
        assert_eq!(tip(&origin, "main"), tip(&mirror, "main"));
        assert_eq!(tip(&origin, STORE_BRANCH), tip(&mirror, STORE_BRANCH));

        // Idempotent: the second run reports both hubs up to date.
        let again = mirror_sync_hubs(&project).unwrap();
        assert_eq!(pushed(&again), 0, "{again:?}");
        assert!(again.failures().is_empty());
        assert!(
            again
                .rows
                .iter()
                .all(|r| matches!(r.outcome, MirrorSyncOutcome::UpToDate { .. })),
            "{again:?}"
        );
        let rendered = again.render();
        assert!(rendered.contains("main on mirror already at"), "{rendered}");
        assert!(
            rendered.contains("aida-store on mirror already at"),
            "{rendered}"
        );
    }

    // trace:BUG-1803 | ai:codex
    #[test]
    fn bug_1803_hook_fails_closed_without_origin_confirmation() {
        let tmp = tempfile::tempdir().unwrap();
        let (project, _origin, mirror) = two_hub_fixture(tmp.path());
        let sha = tip(&project, "main").unwrap();
        // New branches and tags have not yet been accepted by origin.
        let pending = format!(
            "refs/heads/feature {sha} refs/heads/feature {ZEROS}\n\
             refs/tags/v1 {sha} refs/tags/v1 {ZEROS}\n"
        );
        run_mirror_push(&project, "origin", &pending, false).unwrap();
        assert!(tip(&mirror, "feature").is_none());
        assert!(git_out(&mirror, &["rev-parse", "--verify", "refs/tags/v1"]).is_none());
        // Confirmed tags still fan out by the exact advertised object SHA.
        git(
            &project,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "tag",
                "-a",
                "v1",
                "-m",
                "release",
            ],
        );
        git(&project, &["push", "-q", "origin", "refs/tags/v1"]);
        let tag = git_out(&project, &["rev-parse", "refs/tags/v1"]).unwrap();
        let confirmed = format!("refs/tags/v1 {} refs/tags/v1 {ZEROS}\n", tag.trim());
        run_mirror_push(&project, "origin", &confirmed, false).unwrap();
        assert_eq!(git_out(&mirror, &["rev-parse", "refs/tags/v1"]), Some(tag));
        let lines = format!("refs/heads/main {sha} refs/heads/main {ZEROS}\n");
        git(
            &project,
            &[
                "remote",
                "set-url",
                "origin",
                tmp.path().join("missing.git").to_str().unwrap(),
            ],
        );
        run_mirror_push(&project, "origin", &lines, false).unwrap();
        assert!(tip(&mirror, "main").is_none());
        git(&project, &["remote", "remove", "origin"]);
        run_mirror_push(&project, "origin", &lines, false).unwrap();
        assert!(tip(&mirror, "main").is_none());
    }

    // trace:BUG-1803 | ai:codex
    #[test]
    fn bug_1803_rejected_origin_push_never_reaches_mirror() {
        let tmp = tempfile::tempdir().unwrap();
        let (project, origin, mirror) = two_hub_fixture(tmp.path());
        mirror_sync_hubs(&project).unwrap();
        let accepted = tip(&origin, "main").unwrap();
        let rejected = commit_file(&project, "rejected.txt", "local only\n", "rejected commit");
        // Model the pre-push hook, which sees the proposed tip before the
        // protected canonical hub rejects it.
        let lines = format!("refs/heads/main {rejected} refs/heads/main {accepted}\n");
        run_mirror_push(&project, "origin", &lines, false).unwrap();
        assert_eq!(tip(&mirror, "main"), Some(accepted.clone()));
        std::fs::write(origin.join("hooks/pre-receive"), "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                origin.join("hooks/pre-receive"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        #[cfg(unix)]
        assert!(git_out(&project, &["push", "origin", "main"]).is_none());
        crate::fan_out_mirror_push(&project, "main", &project);
        assert_eq!(tip(&mirror, "main"), Some(accepted.clone()));
        let report = mirror_sync_hubs(&project).unwrap();
        assert!(report.failures().is_empty(), "{report:?}");
        assert_eq!(tip(&origin, "main"), Some(accepted.clone()));
        assert_eq!(tip(&mirror, "main"), Some(accepted));
        assert_eq!(tip(&project, "main"), Some(rejected.clone()));
        assert!(report.render().contains(&rejected), "{report:?}");
        assert!(
            report.render().contains("1 local-only commit(s)"),
            "{report:?}"
        );
        assert!(report.to_json()["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains(&rejected)));
    }

    // BUG-1676 acceptance 2: a dead hub is a reported failure and a non-zero
    // exit from `aida remote mirror-sync`; the live hub is still synced; a
    // listed-but-missing remote is a named skip, not a failure.
    #[test]
    fn bug_1676_mirror_sync_reports_failures_and_skips_and_exits_non_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let (project, origin, mirror) = two_hub_fixture(tmp.path());
        let dead = tmp.path().join("does-not-exist.git");
        git(&project, &["remote", "add", "dead", dead.to_str().unwrap()]);
        std::fs::write(
            project.join(".aida").join("config.toml"),
            "[store.sync]\nmirror_remotes = [\"dead\", \"mirror\", \"unconfigured\"]\n",
        )
        .unwrap();
        let main_sha = advance_on_origin(tmp.path(), &origin, "main", "merged.txt");

        let report = mirror_sync_hubs(&project).unwrap();
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert!(report.skipped[0].contains("unconfigured"), "{report:?}");
        let failures = report.failures();
        assert_eq!(
            failures.len(),
            2,
            "main and store both fail on the dead hub: {report:?}"
        );
        assert!(failures.iter().all(|r| r.mirror == "dead"));
        assert_eq!(tip(&mirror, "main").as_deref(), Some(main_sha.as_str()));
        assert!(report.render().contains("FAILED"), "{}", report.render());

        let err = handle_remote_mirror_sync(&project, false).unwrap_err();
        assert!(err.to_string().contains("2 hub push(es) failed"), "{err}");
        // JSON shape carries the same facts.
        let json = report.to_json();
        assert_eq!(json["failures"], 2);
        assert_eq!(json["rows"].as_array().unwrap().len(), 4);
    }

    // BUG-1676: a hub whose branch has diverged from origin is never
    // force-pushed — the sync reports it as a failure (non-zero) and leaves
    // the hub exactly where it was, while the branch that only needs a
    // fast-forward still lands.
    #[test]
    fn bug_1676_mirror_sync_never_force_pushes_a_diverged_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let (project, origin, mirror) = two_hub_fixture(tmp.path());
        // Seed the mirror with origin's main, then give it a commit origin
        // does not have, then advance origin separately: the hub diverged.
        git(&project, &["push", "-q", "mirror", "main"]);
        let hub_only = tmp.path().join("hub-only");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--branch",
                "main",
                mirror.to_str().unwrap(),
                hub_only.to_str().unwrap(),
            ],
        );
        let diverged_sha = commit_file(&hub_only, "hub.txt", "hub only\n", "hub-only commit");
        git(&hub_only, &["push", "-q", "origin", "main"]);
        let origin_main = advance_on_origin(tmp.path(), &origin, "main", "merged.txt");
        assert_ne!(origin_main, diverged_sha);

        let report = mirror_sync_hubs(&project).unwrap();
        let failures = report.failures();
        assert_eq!(failures.len(), 1, "only main diverged: {report:?}");
        assert_eq!(failures[0].branch, "main");
        assert_eq!(
            tip(&mirror, "main").as_deref(),
            Some(diverged_sha.as_str()),
            "the diverged hub must be left untouched"
        );
        assert_eq!(
            tip(&mirror, STORE_BRANCH),
            tip(&origin, STORE_BRANCH),
            "the store still fast-forwards onto the hub"
        );
        assert!(handle_remote_mirror_sync(&project, false).is_err());
        assert_eq!(tip(&mirror, "main").as_deref(), Some(diverged_sha.as_str()));
    }

    // BUG-1676: nothing configured / no origin are whole-sync skips with a
    // reason, never failures.
    #[test]
    fn bug_1676_mirror_sync_names_why_it_did_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);
        let report = mirror_sync_hubs(&project).unwrap();
        assert!(report.rows.is_empty());
        assert!(
            report.skipped[0].contains("no mirror hubs configured"),
            "{report:?}"
        );

        let cfg_dir = project.join(".aida");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "[store.sync]\nmirror_remotes = [\"mirror\"]\n",
        )
        .unwrap();
        git(
            &project,
            &[
                "remote",
                "add",
                "mirror",
                tmp.path().join("m.git").to_str().unwrap(),
            ],
        );
        let report = mirror_sync_hubs(&project).unwrap();
        assert!(report.rows.is_empty());
        assert!(
            report.skipped[0].contains("no `origin` remote"),
            "{report:?}"
        );
        assert!(handle_remote_mirror_sync(&project, true).is_ok());
    }

    // BUG-1676 acceptance 2 for the hook plumbing: each skip names its reason
    // on stdout and a non-origin push is a no-op that says so.
    #[test]
    fn bug_1676_run_mirror_push_names_every_skip_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sha = init_repo_with_commit(&project);
        // No mirrors configured at all → Ok, nothing pushed.
        let lines = format!("refs/heads/main {sha} refs/heads/main {ZEROS}\n");
        run_mirror_push(&project, "origin", &lines, false).unwrap();
        // Only the store branch in the push → Ok, nothing to mirror.
        let store_only = format!("refs/heads/aida-store {sha} refs/heads/aida-store {ZEROS}\n");
        run_mirror_push(&project, "origin", &store_only, false).unwrap();
        // A push to the mirror itself → Ok (recursion guard).
        run_mirror_push(&project, "mirror", &lines, false).unwrap();
    }

    // One-command setup is idempotent: remote wired, config listed, hook
    // installed — and a second run changes nothing.
    #[test]
    fn handle_remote_mirror_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);
        git(tmp.path(), &["init", "-q", "--bare", "hub.git"]);
        let url = tmp.path().join("hub.git").display().to_string();

        handle_remote_mirror(&project, "mirror", Some(&url)).unwrap();
        handle_remote_mirror(&project, "mirror", Some(&url)).unwrap();
        // Re-run without --url: the remote already exists.
        handle_remote_mirror(&project, "mirror", None).unwrap();

        assert!(aida_core::git_ops::has_remote(&project, "mirror"));
        let cfg = crate::read_store_sync_config(&project).unwrap();
        assert_eq!(cfg.mirror_remotes, vec!["mirror".to_string()]);
        let hook = project.join(".git").join("hooks").join("pre-push");
        let body = std::fs::read_to_string(&hook).unwrap();
        assert!(body.contains(MIRROR_HOOK_MARKER));
        assert!(
            body.contains("aida remote mirror-push --help >/dev/null 2>&1"),
            "hook must quietly skip older aida binaries without mirror-push"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&hook).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0, "hook must be executable");
        }
    }

    #[test]
    fn mirror_hook_ignores_crlf_but_repairs_real_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);
        let hook = project.join(".git/hooks/pre-push");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();

        let script = mirror_pre_push_hook_script();
        let crlf = script.replace('\n', "\r\n");
        std::fs::write(&hook, &crlf).unwrap();
        install_mirror_pre_push_hook(&project).unwrap();
        assert_eq!(
            std::fs::read_to_string(&hook).unwrap(),
            crlf,
            "newline-only conversion must not rewrite the managed hook"
        );

        let drifted = crlf.replace("mirror-push", "mirror-push-broken");
        std::fs::write(&hook, drifted).unwrap();
        install_mirror_pre_push_hook(&project).unwrap();
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), script);
    }

    // A current mirror hook without the executable bit (git skips it) is
    // made 0755 in place, content untouched, and no staged file is left.
    // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
    #[cfg(unix)]
    #[test]
    fn mirror_hook_refresh_restores_a_cleared_exec_bit() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);
        let hooks = project.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-push");

        install_mirror_pre_push_hook(&project).unwrap();
        let installed = std::fs::read_to_string(&hook).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!hook_is_executable(&hook));

        install_mirror_pre_push_hook(&project).unwrap();
        let mode = std::fs::metadata(&hook).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), installed);
        let leftovers: Vec<_> = std::fs::read_dir(&hooks)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("aida-write"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    // A custom pre-push hook is never clobbered; setup still succeeds.
    #[test]
    fn handle_remote_mirror_preserves_custom_pre_push_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);
        let hook = project.join(".git").join("hooks").join("pre-push");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\necho custom\n").unwrap();
        git(tmp.path(), &["init", "-q", "--bare", "hub.git"]);
        let url = tmp.path().join("hub.git").display().to_string();

        handle_remote_mirror(&project, "mirror", Some(&url)).unwrap();

        assert_eq!(
            std::fs::read_to_string(&hook).unwrap(),
            "#!/bin/sh\necho custom\n",
            "a custom pre-push hook must not be overwritten"
        );
    }

    // Guard rails: mirroring origin to itself is refused; a missing remote
    // without --url is an actionable error.
    #[test]
    fn handle_remote_mirror_rejects_origin_and_requires_url_for_new_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);

        assert!(handle_remote_mirror(&project, "origin", None).is_err());
        let err = handle_remote_mirror(&project, "mirror", None).unwrap_err();
        assert!(
            err.to_string().contains("--url"),
            "error must point at --url: {err}"
        );
    }

    /// A repo with a local identity and a committed `.aida/config.toml`.
    // trace:BUG-1938 | ai:claude
    fn repo_with_committed_config(project: &Path) {
        init_repo_with_commit(project);
        git(project, &["config", "user.name", "Test"]);
        git(project, &["config", "user.email", "test@example.invalid"]);
        git(project, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(project.join(".aida")).unwrap();
        std::fs::write(project.join(".aida/config.toml"), "[store]\n").unwrap();
        git(project, &["add", ".aida/config.toml"]);
        git(project, &["commit", "-q", "-m", "add config"]);
    }

    // The mirror's config edit is never silent: declined/never-commit runs
    // print the "config changed; commit it" hint and leave HEAD alone.
    // trace:BUG-1938 | ai:claude
    #[test]
    fn handle_remote_mirror_reports_config_change() {
        use crate::config_commit::{config_change_hint, CommitMode, ConfigChangeOutcome};
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        repo_with_committed_config(&project);
        git(tmp.path(), &["init", "-q", "--bare", "hub.git"]);
        let url = tmp.path().join("hub.git").display().to_string();
        let head = git_out(&project, &["rev-parse", "HEAD"]).unwrap();

        let outcome = run_remote_mirror(&project, "mirror", Some(&url), CommitMode::Never).unwrap();

        assert_eq!(outcome, ConfigChangeOutcome::LeftUncommitted);
        assert_eq!(git_out(&project, &["rev-parse", "HEAD"]).unwrap(), head);
        let hint = config_change_hint();
        assert!(
            hint.contains("config changed: .aida/config.toml")
                && hint.contains("commit it with: git add .aida/config.toml && git commit"),
            "hint must name the file and the commit command: {hint}"
        );
        let next = mirror_next_steps("mirror");
        assert!(next.contains("aida remote mirror-sync"), "{next}");
        assert!(next.contains("aida remote status"), "{next}");
    }

    // Non-interactive: the config edit lands as its own chore commit and
    // the file is clean afterwards.
    // trace:BUG-1938 | ai:claude
    #[test]
    fn handle_remote_mirror_commits_config_change_when_clean() {
        use crate::config_commit::{config_is_clean, CommitMode, ConfigChangeOutcome};
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        repo_with_committed_config(&project);
        // Off the default branch: BUG-2015 never commits onto main.
        git(&project, &["checkout", "-q", "-b", "chore/mirror"]);
        git(tmp.path(), &["init", "-q", "--bare", "hub.git"]);
        let url = tmp.path().join("hub.git").display().to_string();

        let outcome = run_remote_mirror(&project, "mirror", Some(&url), CommitMode::Auto).unwrap();

        assert_eq!(outcome, ConfigChangeOutcome::Committed);
        assert_eq!(config_is_clean(&project), Some(true));
        assert_eq!(
            git_out(&project, &["log", "-1", "--format=%s"])
                .unwrap()
                .trim(),
            "[AI:aida] chore(remote): list mirror as a store mirror"
        );
        // Re-running changes nothing and commits nothing.
        let head = git_out(&project, &["rev-parse", "HEAD"]).unwrap();
        let again = run_remote_mirror(&project, "mirror", None, CommitMode::Auto).unwrap();
        assert_eq!(again, ConfigChangeOutcome::Unchanged);
        assert_eq!(git_out(&project, &["rev-parse", "HEAD"]).unwrap(), head);
    }

    // Pre-existing edits to the config are never swept into an automated
    // commit, even non-interactively.
    // trace:BUG-1938 | ai:claude
    #[test]
    fn handle_remote_mirror_never_commits_a_dirty_config() {
        use crate::config_commit::{CommitMode, ConfigChangeOutcome};
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        repo_with_committed_config(&project);
        std::fs::write(
            project.join(".aida/config.toml"),
            "# operator wip\n[store]\n",
        )
        .unwrap();
        git(tmp.path(), &["init", "-q", "--bare", "hub.git"]);
        let url = tmp.path().join("hub.git").display().to_string();
        let head = git_out(&project, &["rev-parse", "HEAD"]).unwrap();

        let outcome = run_remote_mirror(&project, "mirror", Some(&url), CommitMode::Auto).unwrap();

        assert_eq!(outcome, ConfigChangeOutcome::LeftUncommitted);
        assert_eq!(git_out(&project, &["rev-parse", "HEAD"]).unwrap(), head);
        let body = std::fs::read_to_string(project.join(".aida/config.toml")).unwrap();
        assert!(body.contains("# operator wip") && body.contains("mirror"));
    }

    // BUG-2015 (b): on the default branch the mirror's config edit is left in
    // the tree with the branch route, never committed onto main — even
    // non-interactively with a clean config.
    // trace:BUG-2015.ac204075 | ai:claude
    #[test]
    fn bug_2015_remote_mirror_never_commits_onto_the_default_branch() {
        use crate::config_commit::{CommitMode, ConfigChangeOutcome};
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        repo_with_committed_config(&project);
        git(tmp.path(), &["init", "-q", "--bare", "hub.git"]);
        let url = tmp.path().join("hub.git").display().to_string();
        let head = git_out(&project, &["rev-parse", "HEAD"]).unwrap();

        let outcome = run_remote_mirror(&project, "mirror", Some(&url), CommitMode::Auto).unwrap();

        assert_eq!(outcome, ConfigChangeOutcome::LeftUncommitted);
        assert_eq!(git_out(&project, &["rev-parse", "HEAD"]).unwrap(), head);
        let body = std::fs::read_to_string(project.join(".aida/config.toml")).unwrap();
        assert!(body.contains("mirror"), "{body}");
        let note = mirror_default_branch_note("mirror", "main", PriorConfig::Clean);
        assert!(note.contains("git switch -c chore/mirror-mirror"), "{note}");
        assert!(note.contains("open a PR"), "{note}");
    }

    // A config that was already dirty gets a warning, never a commit recipe
    // that would sweep the operator's other edits into the mirror commit;
    // `aida init` (a `Never` caller on main) settles the config itself and
    // never commits either.
    // trace:BUG-2015.ac204075 | ai:claude
    #[test]
    fn bug_2015_dirty_config_on_main_warns_and_init_never_commits() {
        use crate::config_commit::{CommitMode, ConfigChangeOutcome};
        let note = mirror_default_branch_note("mirror", "main", PriorConfig::Edited);
        assert!(note.contains("already had uncommitted edits"), "{note}");
        assert!(!note.contains("git commit"), "{note}");
        // A new or untracked config is not "edited": it gets the route, with
        // the `git add` it needs.
        let note = mirror_default_branch_note("mirror", "main", PriorConfig::Untracked);
        assert!(!note.contains("already had"), "{note}");
        assert!(
            note.contains("git add .aida/config.toml && git commit"),
            "{note}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        repo_with_committed_config(&project);
        git(tmp.path(), &["init", "-q", "--bare", "hub.git"]);
        let url = tmp.path().join("hub.git").display().to_string();
        let head = git_out(&project, &["rev-parse", "HEAD"]).unwrap();
        let outcome = run_remote_mirror(&project, "mirror", Some(&url), CommitMode::Never).unwrap();
        assert_eq!(outcome, ConfigChangeOutcome::LeftUncommitted);
        assert_eq!(git_out(&project, &["rev-parse", "HEAD"]).unwrap(), head);
    }

    /// BUG-2015: install a pre-push hook in `project` that records each
    /// push's remote, attestation and ref lines (tab-separated) and allows
    /// it. Returns the log path.
    // trace:BUG-2015 | ai:claude
    fn record_pushes(project: &Path) -> PathBuf {
        let log = project.join(".git").join("push-log");
        crate::test_exec::write_executable(
            &project.join(".git").join("hooks").join("pre-push"),
            format!(
                "#!/bin/sh\nrefs=$(cat)\nprintf '%s\\t%s\\t%s\\n' \"$1\" \"$AIDA_MIRROR_SYNC_ATTEST\" \"$refs\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        log
    }

    // BUG-2015 (a): mirror-sync's push of origin's main tip carries an
    // attestation that the guard check accepts, so a main guard consulting
    // `aida remote mirror-guard-check` lets the mirror catch up.
    // trace:BUG-2015.ac6fb370 | ai:claude
    #[test]
    fn bug_2015_mirror_sync_push_of_origin_tip_passes_the_guard_check() {
        use crate::mirror_guard::check_mirror_sync_push;
        let tmp = tempfile::tempdir().unwrap();
        let (project, origin, mirror) = two_hub_fixture(tmp.path());
        let main_sha = advance_on_origin(tmp.path(), &origin, "main", "merged.txt");
        let log = record_pushes(&project);

        let report = mirror_sync_hubs(&project).unwrap();
        assert!(report.failures().is_empty(), "{report:?}");
        assert_eq!(tip(&mirror, "main"), Some(main_sha.clone()));

        let body = std::fs::read_to_string(&log).unwrap();
        let (remote, attest, refs) = body
            .lines()
            .map(|l| {
                let mut it = l.splitn(3, '\t');
                (it.next().unwrap(), it.next().unwrap(), it.next().unwrap())
            })
            .find(|(_, _, refs)| refs.contains(" refs/heads/main "))
            .unwrap_or_else(|| panic!("no main push recorded: {body}"));
        assert_eq!(remote, "mirror");
        assert_eq!(attest, format!("mirror {main_sha} refs/heads/main"));
        assert_eq!(
            check_mirror_sync_push(&project, remote, refs, Some(attest)),
            Ok(())
        );
    }

    // BUG-2015 refusals: the allowance never covers a sha that is not
    // origin's tip (a local-only main commit), a push to origin, an
    // unattested push, an unregistered remote, or a deletion.
    // trace:BUG-2015.ac6fb370 | ai:claude
    #[test]
    fn bug_2015_guard_check_refuses_everything_but_an_attested_origin_tip() {
        use crate::mirror_guard::{check_mirror_sync_push, mirror_sync_attestation};
        let tmp = tempfile::tempdir().unwrap();
        let (project, _origin, _mirror) = two_hub_fixture(tmp.path());
        let origin_tip = git_out(&project, &["rev-parse", "refs/remotes/origin/main"])
            .unwrap()
            .trim()
            .to_string();
        let local_only = commit_file(&project, "local.txt", "local only\n", "local-only commit");
        let line = |sha: &str| format!("refs/heads/main {sha} refs/heads/main {ZEROS}\n");
        let attest = |remote: &str, sha: &str| mirror_sync_attestation(remote, sha, "main");

        // The allowed shape, as the control.
        let ok = attest("mirror", &origin_tip);
        assert_eq!(
            check_mirror_sync_push(&project, "mirror", &line(&origin_tip), Some(&ok)),
            Ok(())
        );
        // A local-only main commit to the mirror, even with a forged attestation.
        let forged = attest("mirror", &local_only);
        let err = check_mirror_sync_push(&project, "mirror", &line(&local_only), Some(&forged))
            .unwrap_err();
        assert!(err.contains("not origin/main's tip"), "{err}");
        // A direct push to origin's main, attested or not.
        let err = check_mirror_sync_push(
            &project,
            "origin",
            &line(&origin_tip),
            Some(&attest("origin", &origin_tip)),
        )
        .unwrap_err();
        assert!(err.contains("origin"), "{err}");
        // No attestation: a hand push of origin's tip is still the guard's call.
        let err = check_mirror_sync_push(&project, "mirror", &line(&origin_tip), None).unwrap_err();
        assert!(err.contains("not attested"), "{err}");
        // An attestation for another remote does not transfer.
        git(
            &project,
            &[
                "remote",
                "add",
                "stray",
                tmp.path().join("origin.git").to_str().unwrap(),
            ],
        );
        let err = check_mirror_sync_push(
            &project,
            "stray",
            &line(&origin_tip),
            Some(&attest("stray", &origin_tip)),
        )
        .unwrap_err();
        assert!(err.contains("not a registered mirror"), "{err}");
        // Deleting main on the mirror.
        let deletion = format!("(delete) {ZEROS} refs/heads/main {origin_tip}\n");
        let err = check_mirror_sync_push(&project, "mirror", &deletion, Some(&ok)).unwrap_err();
        assert!(err.contains("deleting"), "{err}");
        // A push with no default-branch ref has nothing to allow.
        let feature = format!("refs/heads/f {origin_tip} refs/heads/f {ZEROS}\n");
        assert!(check_mirror_sync_push(&project, "mirror", &feature, Some(&ok)).is_err());
    }

    /// TASK-2163: a repo whose origin default branch is `release/x`.
    // trace:TASK-2163 | ai:claude
    fn release_x_default_fixture(tmp: &Path) -> PathBuf {
        let project = tmp.join("project");
        std::fs::create_dir_all(&project).unwrap();
        init_repo_with_commit(&project);
        git(
            &project,
            &["update-ref", "refs/remotes/origin/release/x", "HEAD"],
        );
        git(
            &project,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/release/x",
            ],
        );
        project
    }

    // TASK-2163: with origin's default branch `release/x`, the guard check
    // protects the same ref the main guard flags (refs/heads/release/x, not
    // refs/heads/x), and with origin/HEAD unset it refuses like the guard
    // instead of judging a guessed `main`.
    // trace:TASK-2163 | ai:claude
    #[test]
    fn task_2163_guard_check_protects_a_slash_containing_default_branch() {
        use crate::mirror_guard::check_mirror_sync_push;
        let tmp = tempfile::tempdir().unwrap();
        let project = release_x_default_fixture(tmp.path());
        let head = git_out(&project, &["rev-parse", "HEAD"]).unwrap();
        let head = head.trim();
        let push = format!("refs/heads/release/x {head} refs/heads/release/x {ZEROS}\n");
        let err = check_mirror_sync_push(&project, "origin", &push, None).unwrap_err();
        assert!(err.contains("never a mirror sync"), "{err}");
        let short = format!("refs/heads/x {head} refs/heads/x {ZEROS}\n");
        let err = check_mirror_sync_push(&project, "origin", &short, None).unwrap_err();
        assert!(err.contains("no push to refs/heads/release/x"), "{err}");

        git(
            &project,
            &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
        );
        let main = format!("refs/heads/main {head} refs/heads/main {ZEROS}\n");
        let err = check_mirror_sync_push(&project, "mirror", &main, None).unwrap_err();
        assert!(err.contains("origin/HEAD"), "{err}");
    }

    // TASK-2163: the shell guard flags the same `release/x` ref.
    // trace:TASK-2163 | ai:claude
    #[cfg(unix)]
    #[test]
    fn task_2163_shell_guard_refuses_a_push_to_a_slash_containing_default_branch() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let project = release_x_default_fixture(tmp.path());
        let guard = tmp.path().join("guard.sh");
        std::fs::write(&guard, crate::mirror_guard::main_guard_hook_script()).unwrap();
        let run = |line: &str| {
            let mut child = std::process::Command::new("sh")
                .arg(&guard)
                .arg("origin")
                .current_dir(&project)
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(line.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        let out = run(&format!(
            "refs/heads/release/x {ZEROS} refs/heads/release/x {ZEROS}\n"
        ));
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("release/x"));
        let out = run(&format!("refs/heads/x {ZEROS} refs/heads/x {ZEROS}\n"));
        assert!(out.status.success());
    }

    // TASK-2164: --install-guard --force refuses a pre-push hook whose
    // shebang is not a POSIX-family shell (the chain block is sh), leaving it
    // untouched; sh-family shebangs, including via env, still chain.
    // trace:TASK-2164 | ai:claude
    #[test]
    fn task_2164_force_install_guard_refuses_a_non_sh_shebang() {
        use crate::mirror_guard::{install_main_guard, GUARD_CHAIN_MARKER};
        for shebang in [
            "#!/usr/bin/env python3",
            "#!/usr/bin/node",
            "#!/usr/bin/env -S node --x",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let project = tmp.path().join("project");
            std::fs::create_dir_all(&project).unwrap();
            init_repo_with_commit(&project);
            let hook = project.join(".git/hooks/pre-push");
            let body = format!("{shebang}\nprint('hi')\n");
            std::fs::write(&hook, &body).unwrap();
            let err = install_main_guard(&project, true).unwrap_err().to_string();
            assert!(err.contains("not a shell script"), "{shebang}: {err}");
            assert_eq!(std::fs::read_to_string(&hook).unwrap(), body);
        }
        for shebang in [
            "#!/bin/sh",
            "#!/bin/bash -e",
            "#!/usr/bin/env zsh",
            "#!/bin/dash",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let project = tmp.path().join("project");
            std::fs::create_dir_all(&project).unwrap();
            init_repo_with_commit(&project);
            let hook = project.join(".git/hooks/pre-push");
            std::fs::write(&hook, format!("{shebang}\necho hi\n")).unwrap();
            install_main_guard(&project, true).unwrap();
            let chained = std::fs::read_to_string(&hook).unwrap();
            assert!(chained.starts_with(shebang), "{chained}");
            assert!(chained.contains(GUARD_CHAIN_MARKER), "{chained}");
        }
    }
}

/// Whether two clone URLs name the same repository.
///
/// The same repo is written `https://host/o/n.git`, `git@host:o/n.git` and
/// `ssh://git@host/o/n` — comparing raw strings would report drift on every
/// project whose manifest was written from one form and whose remote uses
/// another. Reduced to `host/owner/name`.
// trace:STORY-781 | ai:claude
pub(crate) fn same_remote(a: &str, b: &str) -> bool {
    fn key(url: &str) -> String {
        let u = url.trim().trim_end_matches('/');
        let u = u.strip_suffix(".git").unwrap_or(u);
        // scp-style: git@host:owner/name
        if let Some(rest) = u.split_once('@').map(|(_, r)| r) {
            if let Some((host, path)) = rest.split_once(':') {
                if !path.starts_with("//") {
                    return format!("{}/{}", host.to_lowercase(), path.trim_start_matches('/'));
                }
            }
        }
        let after_scheme = u.split_once("://").map(|(_, r)| r).unwrap_or(u);
        let after_user = after_scheme
            .split_once('@')
            .map(|(_, r)| r)
            .unwrap_or(after_scheme);
        match after_user.split_once('/') {
            Some((host, path)) => format!("{}/{}", host.to_lowercase(), path),
            None => after_user.to_lowercase(),
        }
    }
    key(a) == key(b)
}
