//! Forge-provider abstraction (EPIC-35, slice 1).
//!
//! AIDA's git-canonical *store* is already forge-agnostic — the orphan
//! `aida-store` branch rides whatever `origin` is. The *collaboration
//! lifecycle* (PR/MR open → CI/pipeline wait → review → merge → linkage),
//! however, was hard-wired to GitHub. The 2026-06-14 gap inventory narrowed the
//! honest runtime gap to ~20-25 direct `gh` spawns across ~18 functions. This
//! module introduces the [`Forge`] trait those sites route through so GitLab
//! (Merge Requests + GitLab CI) — and a forge-less `pure-git` mode — become
//! first-class alongside GitHub.
//!
//! Slice 1 (this) lands the trait, the forge-neutral data types, the three
//! providers ([`GitHubForge`], [`GitLabForge`], [`PureGitForge`]), the
//! `[forge]` config section + origin-host auto-detection, and the
//! [`forge_for`] factory. EPIC-35 is marked Completed, but only the abstraction
//! and some routes shipped; the remaining GitLab parity wiring now lives under
//! EPIC-68. The residual direct-`gh` call sites are migrated behind the trait
//! in follow-on commits — GitHub behavior is preserved byte-for-byte (the
//! GitHub provider issues the exact `gh` argv the call sites issue today).
//!
//! Design + verified inventory: `docs/plans/2026-06-04-forge-provider.md`
//! (SPIKE-49, master-approved 2026-06-04) and
//! `docs/plans/2026-06-14-epic35-gh-forge-gap-inventory.md`.
//! trace:EPIC-35 trace:SPIKE-49 trace:TASK-1242 | ai:claude+codex
#![allow(dead_code)] // Providers/trait are wired into call sites in follow-on slice-1 commits.

use crate::forge_observed::Observed;
use crate::process_retry::RetryEtxtbsy;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

// The one commit-keyed CI reader. trace:TASK-1945 | ai:claude
#[path = "forge_commit_ci.rs"]
mod commit_ci;
#[path = "forge_throughput.rs"]
mod throughput;
#[path = "forge_tier_runs.rs"]
pub(crate) mod tier_runs;
pub(crate) use commit_ci::*;

/// One CI job as [`Forge::run_job_report`] reads it; the log is an error
/// string when it could not be read.
// trace:STORY-2897 | ai:claude
#[derive(Debug, Clone)]
pub(crate) struct RunJobReport {
    pub link: String,
    pub failed_steps: Vec<String>,
    pub log: std::result::Result<String, String>,
}

/// A supervised merge-hold deliberately refused a merge.
///
/// Keep this as a typed error so orchestrator callers can distinguish a human
/// gate from a transient forge-tool failure without parsing diagnostic prose.
// trace:BUG-1435 | ai:codex
#[derive(Debug)]
pub(crate) struct MergeHoldRefusal {
    pr: u64,
    reason: String,
    clear_command: String,
    #[cfg(test)]
    detail_override: Option<String>,
}

impl MergeHoldRefusal {
    pub(crate) fn new(pr: u64, reason: &str) -> Self {
        Self {
            pr,
            reason: reason.to_owned(),
            clear_command: format!("aida merge-hold clear {pr}"),
            #[cfg(test)]
            detail_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_detail(
        pr: u64,
        reason: impl Into<String>,
        clear_command: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            pr,
            reason: reason.into(),
            clear_command: clear_command.into(),
            detail_override: Some(detail.into()),
        }
    }
}

impl std::fmt::Display for MergeHoldRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(test)]
        if let Some(detail) = &self.detail_override {
            return f.write_str(detail);
        }
        write!(
            f,
            "refusing to merge PR-{}: supervised merge-hold — {}. A human/advisor must review, then clear the hold (`{}`) before merging.",
            self.pr, self.reason, self.clear_command
        )
    }
}

impl std::error::Error for MergeHoldRefusal {}

/// Which forge backs a project's collaboration lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForgeKind {
    GitHub,
    GitLab,
    /// No forge — the project works direct-to-default-branch; "is it merged?"
    /// is a git-ancestry query and `(SPEC-ID)`-trailer auto-complete drives the
    /// lifecycle. Makes any git remote (incl. a fresh GitLab) usable immediately,
    /// before MR-drain parity lands. The default: matches `resolve_forge_kind`'s
    /// fallback and names no forge CLI when the forge is unknown.
    #[default]
    None,
}

impl ForgeKind {
    /// The CLI binary this forge shells out to — used to template user-facing
    /// hint text ("run `gh run view …`" vs `glab`). Empty for pure-git.
    pub fn cli_name(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "gh",
            ForgeKind::GitLab => "glab",
            ForgeKind::None => "",
        }
    }

    /// User-facing noun for a change request — "PR" (GitHub) / "MR" (GitLab) /
    /// "change" (pure-git). For hint and error prose so a GitLab user reads
    /// "merge the MR" rather than "merge the PR". trace:STORY-508 | ai:claude
    pub fn change_noun(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "PR",
            ForgeKind::GitLab => "MR",
            ForgeKind::None => "change",
        }
    }

    /// A forge-aware CLI hint for a change-request action (`view` / `merge` /
    /// `create` / `checks` / …). GitHub → `gh pr <verb> [args]`, GitLab →
    /// `glab mr <verb> [args]`. Returns `None` for pure-git, which has no forge
    /// CLI — callers supply a git/aida-native alternative for that case.
    ///
    /// `args` is appended verbatim (e.g. `"47 --squash --delete-branch"`); the
    /// hint is directional, so minor per-forge flag differences (glab's
    /// `--remove-source-branch` vs gh's `--delete-branch`) are acceptable —
    /// the load-bearing fix is to stop naming `gh` to a non-GitHub user.
    /// trace:STORY-508 | ai:claude
    pub fn change_cmd_hint(self, verb: &str, args: &str) -> Option<String> {
        let (cli, noun) = match self {
            ForgeKind::GitHub => ("gh", "pr"),
            ForgeKind::GitLab => ("glab", "mr"),
            ForgeKind::None => return None,
        };
        let trimmed = args.trim();
        if trimmed.is_empty() {
            Some(format!("{cli} {noun} {verb}"))
        } else {
            Some(format!("{cli} {noun} {verb} {trimmed}"))
        }
    }

    // STORY-508 / TASK-651: per-forge command vocabulary. Unlike
    // `change_cmd_hint` (a single-verb templater for `pr`/`mr` subcommands),
    // these return the *correct command shape* per forge, since gh and glab
    // diverge by more than the noun: PR-CI status is `gh pr checks` but
    // `glab ci status`; the workflow-run viewer is `gh run view` but `glab ci
    // view`; merge's branch-cleanup flag is gh `--delete-branch` vs glab
    // `--remove-source-branch`. Each returns `None` for pure-git (no forge
    // CLI) — callers supply a git/aida-native phrasing or drop the hint.

    /// Watch a change's CI to completion. `change_id` is a display string so
    /// callers can pass a number (`"47"`) or a placeholder (`"<N>"`).
    /// trace:TASK-651 | ai:claude
    pub fn ci_watch_cmd(self, change_id: &str) -> Option<String> {
        match self {
            ForgeKind::GitHub => Some(format!("gh pr checks {change_id} --watch")),
            // glab CI status is pipeline-scoped, not mr-scoped; `glab ci status`
            // reports the current branch's pipeline.
            ForgeKind::GitLab => Some("glab ci status".to_string()),
            ForgeKind::None => None,
        }
    }

    /// View a CI run / pipeline by id. trace:TASK-651 | ai:claude
    pub fn ci_view_cmd(self, run_id: &str) -> Option<String> {
        match self {
            ForgeKind::GitHub => Some(format!("gh run view {run_id}")),
            ForgeKind::GitLab => Some(format!("glab ci view {run_id}")),
            ForgeKind::None => None,
        }
    }

    /// Merge a change, squashing and deleting the source branch — with each
    /// forge's correct branch-cleanup flag. `change_id` is a display string
    /// (number or `"<N>"` placeholder). trace:TASK-651 | ai:claude
    pub fn merge_cmd(self, change_id: &str) -> Option<String> {
        match self {
            ForgeKind::GitHub => Some(format!("gh pr merge {change_id} --squash --delete-branch")),
            ForgeKind::GitLab => Some(format!(
                "glab mr merge {change_id} --squash --remove-source-branch"
            )),
            ForgeKind::None => None,
        }
    }

    // trace:BUG-3130 | ai:codex
    pub(crate) fn ready_cmd(self, number: u64) -> String {
        match self {
            Self::GitHub => format!("gh pr ready {number}"),
            Self::GitLab => format!("glab mr update {number} --ready"),
            Self::None => format!("mark change {number} ready on the forge"),
        }
    }

    /// Open a new change. trace:TASK-651 | ai:claude
    pub fn create_cmd(self) -> Option<String> {
        match self {
            ForgeKind::GitHub => Some("gh pr create".to_string()),
            ForgeKind::GitLab => Some("glab mr create".to_string()),
            ForgeKind::None => None,
        }
    }

    /// Open a new change from a specific already-pushed source branch, deriving
    /// title/body from that branch's head commit in the shell command itself.
    /// This is for user-facing hints where AIDA knows the branch but is not
    /// opening the change directly. It must not rely on the caller's cwd branch.
    ///
    /// `base` is always spelled out explicitly (`--target-branch` / `--base`)
    /// rather than left for the forge to infer. BUG-1610: a GitLab project
    /// whose default branch became the feature branch itself (remote `main`
    /// never pushed) made an implicit `glab mr create --source-branch
    /// <branch>` silently target that same branch — an MR that can never
    /// merge. Always naming the base here closes that hole at the source.
    // trace:BUG-816 | ai:codex
    // trace:BUG-1610 | ai:claude
    pub fn create_cmd_for_branch(self, branch: &str, base: &str) -> Option<String> {
        let branch = crate::shell_quote(branch);
        let base = crate::shell_quote(base);
        match self {
            ForgeKind::GitHub => Some(format!(
                "gh pr create --head {branch} --base {base} --title \"$(git log -1 --format=%s {branch})\" --body \"$(git log -1 --format=%b {branch})\""
            )),
            ForgeKind::GitLab => Some(format!(
                "glab mr create --source-branch {branch} --target-branch {base} --title \"$(git log -1 --format=%s {branch})\" --description \"$(git log -1 --format=%b {branch})\""
            )),
            ForgeKind::None => None,
        }
    }

    /// Human name + install URL for this forge's CLI, for "tool not on PATH"
    /// errors. `None` for pure-git (no forge CLI is needed at all).
    /// trace:TASK-651 | ai:claude
    /// STORY-780: argv for creating a brand-new hosted repo from an existing
    /// local one (`aida init <DIR> --github`) — the repo-creation analog of
    /// `create_cmd`, kept here so init does not grow a direct `gh` call site.
    /// `--source . --push` pushes the CURRENT branch, so the caller controls
    /// the code-leg/store-leg ordering. GitLab returns None: its native path
    /// is push-to-create, served by `aida init <DIR> --remote <url>`.
    // trace:STORY-780 | ai:claude
    pub fn repo_create_argv(self, name: &str, public: bool) -> Option<Vec<String>> {
        match self {
            ForgeKind::GitHub => Some(
                [
                    "gh",
                    "repo",
                    "create",
                    name,
                    if public { "--public" } else { "--private" },
                    "--source",
                    ".",
                    "--remote",
                    "origin",
                    "--push",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ),
            ForgeKind::GitLab | ForgeKind::None => None,
        }
    }

    pub fn cli_install_hint(self) -> Option<(&'static str, &'static str)> {
        match self {
            ForgeKind::GitHub => Some(("GitHub CLI", "https://cli.github.com")),
            ForgeKind::GitLab => Some(("GitLab CLI (glab)", "https://gitlab.com/gitlab-org/cli")),
            ForgeKind::None => None,
        }
    }

    /// Whether this forge's CLI binary (`gh` / `glab`) is on `PATH`. Pure-git
    /// needs no CLI, so it is trivially "present". This is the load-bearing
    /// detection behind the `aida doctor` / `aida init` forge-CLI status line:
    /// `aida pr auto-queue-review` (and the rest of the PR/CI lifecycle) fails
    /// hard when the needed CLI is absent, so we want to surface it up front
    /// rather than silently at the first `pr` command. trace:TASK-860 | ai:claude
    pub fn cli_on_path(self) -> bool {
        match self.cli_name() {
            "" => true, // pure-git: no CLI required
            name => binary_on_path(name),
        }
    }

    /// View a change by id (display string — number or `"<N>"`).
    /// trace:TASK-651 | ai:claude
    pub fn view_cmd(self, change_id: &str) -> Option<String> {
        match self {
            ForgeKind::GitHub => Some(format!("gh pr view {change_id}")),
            ForgeKind::GitLab => Some(format!("glab mr view {change_id}")),
            ForgeKind::None => None,
        }
    }

    /// The `[forge] provider` config token.
    pub fn config_token(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "github",
            ForgeKind::GitLab => "gitlab",
            ForgeKind::None => "pure-git",
        }
    }

    /// Parse a `[forge] provider` token. Accepts `pure-git`/`none`/`git` for the
    /// forge-less mode; case-insensitive.
    pub fn from_config_token(s: &str) -> Option<ForgeKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "github" | "gh" => Some(ForgeKind::GitHub),
            "gitlab" | "glab" => Some(ForgeKind::GitLab),
            "pure-git" | "puregit" | "none" | "git" => Some(ForgeKind::None),
            _ => None,
        }
    }

    /// Build the forge-CLI argv that explicitly sets the remote repository's
    /// **default branch** to `branch`. Returns the program + its arguments in
    /// argv form (not a shell string) so callers can spawn it without a shell.
    /// `None` for pure-git (no forge API to call).
    ///
    /// `project_ref` is the forge-native project identifier — `owner/repo` for
    /// GitHub (`gh` resolves it from cwd when `None`), and the
    /// `group/subgroup/project` path for GitLab (required: `glab api` cannot
    /// resolve it implicitly the way `gh` does).
    ///
    /// - GitHub: `gh repo edit [project] --default-branch <branch>`
    /// - GitLab: `glab api -X PUT projects/<enc-path> -f default_branch=<branch>`
    ///
    /// trace:TASK-844 | ai:claude
    pub fn set_default_branch_cmd(
        self,
        branch: &str,
        project_ref: Option<&str>,
    ) -> Option<Vec<String>> {
        match self {
            ForgeKind::GitHub => {
                let mut argv = vec!["gh".to_string(), "repo".to_string(), "edit".to_string()];
                if let Some(p) = project_ref {
                    argv.push(p.to_string());
                }
                argv.push("--default-branch".to_string());
                argv.push(branch.to_string());
                Some(argv)
            }
            ForgeKind::GitLab => {
                // `glab api` needs the project id/path; GitLab's REST API takes
                // it URL-encoded ("group%2Fproject"). PUT the project endpoint
                // with default_branch set.
                let path = project_ref?;
                let encoded = gitlab_encode_project_path(path);
                Some(vec![
                    "glab".to_string(),
                    "api".to_string(),
                    "-X".to_string(),
                    "PUT".to_string(),
                    format!("projects/{encoded}"),
                    "-f".to_string(),
                    format!("default_branch={branch}"),
                ])
            }
            ForgeKind::None => None,
        }
    }
}

/// URL-encode a GitLab project path (`group/subgroup/project`) for use as the
/// `:id` segment of a `projects/:id` REST call. GitLab accepts the path with
/// `/` percent-encoded to `%2F`; only `/` needs encoding for well-formed
/// project paths. Kept minimal + pure so the command construction is testable.
/// trace:TASK-844 | ai:claude
fn gitlab_encode_project_path(path: &str) -> String {
    path.trim_matches('/').replace('/', "%2F")
}

/// Extract the forge-native project path (`owner/repo` or
/// `group/subgroup/project`) from an `origin` URL, stripping any trailing
/// `.git`. `None` for an unparseable URL. Pure so the init push-to-create
/// default-branch call can be unit-tested without a live remote.
/// trace:TASK-844 | ai:claude
pub fn project_path_of(origin_url: &str) -> Option<String> {
    let url = origin_url.trim();
    if url.is_empty() {
        return None;
    }
    // Get everything after the host: for scp-like `git@host:owner/repo.git`
    // that's after the first ':'; for `scheme://host/owner/repo.git` it's after
    // the host segment.
    let after_host = if url.contains("://") {
        let after_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
        // drop the authority (host[:port], possibly user@)
        after_scheme.split_once('/').map(|(_, r)| r)?
    } else if let Some((_, rest)) = url.split_once(':') {
        // scp-like: host:owner/repo.git
        rest
    } else {
        return None;
    };
    let path = after_host.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// A change request: a GitHub PR or a GitLab MR. `id` is the forge-native
/// number (PR number / MR iid). `id == 0` is the pure-git sentinel ("the
/// branch *is* the change").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRef {
    pub id: u64,
    pub url: String,
    pub branch: String,
    pub base: String,
    /// Change title, when the lookup carried it (`gh pr view` / `glab mr view`).
    /// `None` for refs built from a number alone (e.g. a merge target).
    /// trace:STORY-516 | ai:claude
    pub title: Option<String>,
}

/// A line comment for a change's diff; `side` is `LEFT` or `RIGHT`.
// trace:STORY-4170 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineComment {
    pub path: String,
    pub line: u32,
    pub side: String,
    pub body: String,
}

/// A posted comment. Ids are strings: forges differ in width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedComment {
    pub id: String,
    pub url: String,
}

/// A comment on a change. Kind is `review_thread`, `issue_comment`, `review_body` or `mr_note`.
// trace:STORY-4170 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeComment {
    pub id: String,
    pub url: String,
    pub author: String,
    pub body: String,
    pub kind: &'static str,
}

/// How an inline post failed once the forge CLI ran. `Rejected`: the forge
/// refused it (HTTP 4xx). `OutcomeUnknown`: it may be posted; do not resend.
// trace:STORY-4170 | ai:claude
#[derive(Debug)]
pub enum InlinePostFailure {
    Rejected(String),
    OutcomeUnknown(String),
}

impl std::fmt::Display for InlinePostFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(e) => write!(f, "the forge rejected the comment: {e}"),
            Self::OutcomeUnknown(e) => write!(f, "the comment may have been posted: {e}"),
        }
    }
}

impl std::error::Error for InlinePostFailure {}

/// STORY-516: the outcome of looking up the open change for a branch — the
/// forge-neutral equivalent of the orchestrator's `PrLookup`. Preserves the
/// BUG-257 distinction the orchestrator's phase-1 verdict depends on:
/// `NoChange` (definitively none) is NOT the same as `Unreachable` (a transient
/// API outage — cannot tell). trace:STORY-516 trace:BUG-257 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeLookup {
    /// An open change exists for the branch.
    Found(ChangeRef),
    /// The forge CLI ran cleanly and reported no open change.
    NoChange,
    /// The forge CLI is not on PATH.
    CliMissing,
    /// The CLI ran but errored (auth / parse / non-transient). Carries stderr.
    CliFailed(String),
    /// The CLI could not reach the forge API — a *transient* network error.
    /// The orchestrator treats this as Inconclusive, not a definitive "none".
    /// Carries the diagnostic. trace:BUG-257 | ai:claude
    Unreachable(String),
}

// trace:BUG-2825 | ai:codex
#[derive(Debug)]
pub(crate) struct OpenChangesUnreachable {
    message: String,
    pub(crate) reason: String,
}

impl std::fmt::Display for OpenChangesUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn open_changes_lookup_error(spec: &str, lookup: ChangeLookup) -> anyhow::Error {
    let message = format!("cannot establish open changes for {spec}: {lookup:?}");
    match lookup {
        ChangeLookup::Unreachable(reason) => {
            anyhow::Error::msg(OpenChangesUnreachable { message, reason })
        }
        _ => anyhow::Error::msg(message),
    }
}

/// STORY-516: adapt the orchestrator's `PrLookup` (main.rs) to the forge-neutral
/// `ChangeLookup`. 1:1 state mapping — preserves the BUG-257 transient
/// (`GhUnreachable` → `Unreachable`) vs definitive (`NoOpenPr` → `NoChange`)
/// distinction the phase-1 verdict depends on. Pure + unit-tested.
/// trace:STORY-516 trace:BUG-257 | ai:claude
fn change_lookup_from_pr_lookup(pl: crate::PrLookup, branch: &str) -> ChangeLookup {
    match pl {
        crate::PrLookup::Found(info) => ChangeLookup::Found(ChangeRef {
            id: info.number,
            url: info.url,
            branch: info.head_branch.unwrap_or_else(|| branch.to_string()),
            base: String::new(),
            title: Some(info.title),
        }),
        crate::PrLookup::NoOpenPr => ChangeLookup::NoChange,
        crate::PrLookup::GhMissing => ChangeLookup::CliMissing,
        crate::PrLookup::GhFailed(s) => ChangeLookup::CliFailed(s),
        crate::PrLookup::GhUnreachable(s) => ChangeLookup::Unreachable(s),
    }
}

/// Keep forge diagnostics visible to callers that render only Display.
// trace:BUG-2494 | ai:codex
pub(crate) fn open_change_error(error: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("could not open a forge change request: {error:#}")
}

// trace:BUG-2494 | ai:codex
fn validate_github_change_title(title: &str) -> Result<()> {
    let length = title.chars().count();
    anyhow::ensure!(
        length <= 256,
        "GitHub pull request title is {length} characters; the limit is 256 characters. Shorten the commit subject before retrying"
    );
    Ok(())
}

/// Inputs to open a new change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenChange {
    pub branch: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeState {
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeStatus {
    pub state: ChangeState,
    /// STORY-2401 / TASK-2794: tri-state. GitHub computes mergeability
    /// lazily and reports `UNKNOWN` until it has; that is `Pending`, never
    /// `false`. Only `Known(false)` may back a refusal.
    // trace:STORY-2401 trace:TASK-2794 | ai:claude
    pub mergeable: crate::forge_observed::Observed<bool>,
    pub review: ReviewDecision,
    pub head_sha: String,
}

impl ReviewDecision {
    /// The gh `reviewDecision` vocabulary for this decision — the string the
    /// pre-migration call sites compared against (`"APPROVED"` / …). Lets a
    /// caller that still speaks the gh token keep its comparisons while the
    /// read itself is forge-routed.
    // trace:TASK-963 | ai:claude
    pub fn gh_token(self) -> &'static str {
        match self {
            ReviewDecision::Approved => "APPROVED",
            ReviewDecision::ChangesRequested => "CHANGES_REQUESTED",
            ReviewDecision::ReviewRequired => "REVIEW_REQUIRED",
            ReviewDecision::None => "",
        }
    }
}

/// STORY-621 Slice 2: the forge-neutral *scalar* metadata of one change — the
/// fields the drain-reconcile and reviewer pre-flight phases read via
/// `gh pr view <N> --json …` today, in one object so all scalar readers share
/// one forge call. Array-shaped reads (commit headlines, reviews) are separate
/// trait methods so callers pay only for what they read; the CI rollup is
/// deliberately excluded (Slice 3 / TASK-962 owns CI).
// trace:TASK-963 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeMetadata {
    pub state: ChangeState,
    pub title: String,
    /// Forge account that created the change. Missing when the forge omits it.
    // trace:TASK-1529 | ai:codex
    pub author: Option<String>,
    /// When the change merged, if the forge exposes it. Used by drain
    /// reconciliation to avoid crediting pre-reopen PRs.
    // trace:BUG-1112 | ai:codex
    pub merged_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Declared base branch (gh `baseRefName` / GitLab `target_branch`).
    pub base_ref: String,
    /// Head branch on the change's repo of origin (gh `headRefName` /
    /// GitLab `source_branch`).
    pub head_ref: String,
    /// Current head SHA (gh `headRefOid` / GitLab `sha`).
    pub head_sha: String,
    pub is_draft: bool,
    /// From a fork (gh `isCrossRepository`; GitLab: `source_project_id` ≠
    /// `target_project_id`).
    pub is_cross_repository: bool,
    /// Forge-native head-repo label when the forge reports one (gh
    /// `headRepository.nameWithOwner`). `None` on GitLab — the MR object names
    /// project *ids*, not paths; used only to make cross-fork refusals concrete.
    pub head_repo: Option<String>,
}

/// STORY-621 Slice 2: a change's review verdict — gh's `reviewDecision` plus
/// the approving reviewer's login, forge-neutral. GitLab derives the decision
/// from the approvals REST endpoint (see `parse_glab_mr_approvals`).
// trace:TASK-963 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeReviews {
    pub decision: ReviewDecision,
    /// Login of the most recent approving reviewer, when resolvable.
    pub approver: Option<String>,
}

/// STORY-1166: has the forge registered any CI check for a change yet? The
/// orchestrator waits on `NotYet` (a freshly pushed PR whose workflows have
/// not started), proceeds on `Registered`, and skips the wait on `NoCi`
/// (pure-git / a project with no pipeline).
// trace:STORY-1166 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckRegistration {
    Registered,
    NotYet,
    NoCi,
}

/// Lives on the floor (the gate matches on it); imported here for the forge's
/// own use, and callers import it from `crate::gate::dispatch_types` directly
/// (TASK-b6b1278890774ef993d2ebc327862470-013).
// trace:TASK-b6b1278890774ef993d2ebc327862470-013 | trace:TASK-b6b1278890774ef993d2ebc327862470-028 | ai:claude
use crate::gate::dispatch_types::CiState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiStatus {
    pub state: CiState,
    pub url: Option<String>,
    pub failing_checks: Vec<String>,
}

/// STORY-516: the outcome of a branch-keyed CI probe — the forge-neutral
/// equivalent of the orchestrator's `CiProbe`. Richer than [`CiStatus`]: it
/// carries the change number each state belongs to and a `NoSignal(reason)`
/// for "couldn't probe" (gh missing / no PR / API blip), distinct from a
/// genuine "no checks configured". trace:STORY-516 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiProbeResult {
    /// Could not probe (no CLI / no change / transient failure). Carries why.
    NoSignal(String),
    /// The change exists but CI has not started (no runs yet).
    NoChecks { change: u64 },
    /// CI is running on the latest commit.
    InProgress { change: u64 },
    /// All checks passed.
    Green { change: u64 },
    /// At least one check failed; `summary` names the failing checks.
    Failed { change: u64, summary: String },
}

/// A branch CI observation together with the commit the forge says that
/// observation belongs to. `head_sha` is the PR/MR head on GitHub and the
/// newest pipeline SHA on GitLab.
// trace:BUG-1819 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CiProbeEvidence {
    pub probe: CiProbeResult,
    pub head_sha: Option<String>,
}

/// STORY-516: adapt the orchestrator's `CiProbe` (main.rs) to the forge-neutral
/// `CiProbeResult` — 1:1, preserving `NoSignal(reason)`. Pure + unit-tested.
/// trace:STORY-516 | ai:claude
fn ci_probe_result_from_ci_probe(p: crate::CiProbe) -> CiProbeResult {
    match p {
        crate::CiProbe::NoSignal(why) => CiProbeResult::NoSignal(why),
        crate::CiProbe::PrNoChecks { pr_number } => CiProbeResult::NoChecks {
            change: pr_number as u64,
        },
        crate::CiProbe::InProgress { pr_number } => CiProbeResult::InProgress {
            change: pr_number as u64,
        },
        crate::CiProbe::Green { pr_number } => CiProbeResult::Green {
            change: pr_number as u64,
        },
        crate::CiProbe::Red {
            pr_number,
            failed_summary,
        } => CiProbeResult::Failed {
            change: pr_number as u64,
            summary: failed_summary,
        },
    }
}

fn github_ci_head_from_json(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body.trim())
        .ok()?
        .get(0)?
        .get("headRefOid")?
        .as_str()
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(str::to_string)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

/// How to merge a change. Carries the cross-cutting concerns the pre-EPIC-35
/// `gh pr merge` call sites already honored — the explicit squash `--subject`
/// (SPEC-410 / TASK-140 trailer preservation) and `--delete-branch` (subject to
/// the BUG-434 stacked-children guard, decided by the caller). trace:STORY-516
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOptions {
    pub method: MergeMethod,
    /// Explicit squash/merge subject. `None` lets the forge default (gh: the PR
    /// title; pure-git: the branch head's subject).
    pub squash_subject: Option<String>,
    /// Explicit squash/merge body. `None` lets the forge build its default (gh:
    /// the branch's commit messages plus auto-derived `Co-authored-by:`
    /// trailers). `aida pr ship` sets this when the default body would carry
    /// a non-allowlisted email (TASK-1330 identity hygiene): passing an
    /// explicit body both strips the offending trailers and suppresses the
    /// forge's auto-derivation. GitHub passes it as `--body`; GitLab sends the
    /// corresponding squash/merge commit message, and pure-git includes it
    /// when creating the commit. Rebase creates no synthetic merge commit.
    // trace:TASK-1330 | ai:claude
    pub squash_body: Option<String>,
    /// Delete the source branch after a successful merge (forge-side).
    pub delete_branch: bool,
    /// Refuse the merge unless the change's head is still this commit — the
    /// head the merge gate verified the approval covers. Closes the race
    /// between the approval-covers-head check and the merge itself: gh passes
    /// it as `--match-head-commit`, GitLab as the merge `sha`, pure-git
    /// compares the local branch head. `None` = no pin (the prior behaviour).
    // trace:TASK-1458 | ai:claude
    pub match_head: Option<String>,
}

impl MergeOptions {
    /// Squash with no explicit subject and no branch delete — the common default.
    pub fn squash() -> Self {
        Self {
            method: MergeMethod::Squash,
            squash_subject: None,
            squash_body: None, // trace:TASK-1330 | ai:claude
            delete_branch: false,
            match_head: None,
        }
    }
}

/// TASK-1458: does the change's `actual` head satisfy a `match_head` pin?
/// Uses the same sha comparison the approval gate uses (prefix match, too
/// short to compare = no), so a pin can only pass where the gate would.
// trace:TASK-1458 | ai:claude
pub(crate) fn head_matches_pin(pin: &str, actual: &str) -> bool {
    crate::awaiting_you::review_relation(Some(pin), Some(actual))
        == crate::awaiting_you::ReviewRelation::Same
}

/// The `gh api` argv for GitHub's update-branch endpoint, pinned to
/// `expected_head` so a head that moved since it was read is refused (422)
/// instead of updated.
// trace:STORY-1887 | ai:claude
pub(crate) fn github_update_branch_argv(id: u64, expected_head: &str) -> Vec<String> {
    github_update_branch_for_repo("{owner}/{repo}", id, expected_head)
}

fn github_update_branch_for_repo(repo: &str, id: u64, expected_head: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        "--method".to_string(),
        "PUT".to_string(),
        format!("repos/{repo}/pulls/{id}/update-branch"),
        "-f".to_string(),
        format!("expected_head_sha={expected_head}"),
    ]
}

/// The `gh` argv that points PR `id` at `base`.
// trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
pub(crate) fn github_retarget_argv(id: u64, base: &str) -> Vec<String> {
    vec![
        "pr".to_string(),
        "edit".to_string(),
        id.to_string(),
        "--base".to_string(),
        base.to_string(),
    ]
}

/// The message of the empty commit `aida pr ship` pushes to a retargeted PR.
pub(crate) const RETRIGGER_CI_COMMIT_MESSAGE: &str =
    "chore(ci): re-run CI after retarget (empty commit by aida pr ship)";

/// The `gh api` argv that creates an empty commit on top of `parent`: same
/// `tree`, one parent. Nothing changes on disk; the commit exists only so the
/// head moves and GitHub fires a `synchronize` run.
// trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
pub(crate) fn github_empty_commit_argv(tree: &str, parent: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        "--method".to_string(),
        "POST".to_string(),
        "repos/{owner}/{repo}/git/commits".to_string(),
        "-f".to_string(),
        format!("message={RETRIGGER_CI_COMMIT_MESSAGE}"),
        "-f".to_string(),
        format!("tree={tree}"),
        "-f".to_string(),
        format!("parents[]={parent}"),
        "--jq".to_string(),
        ".sha".to_string(),
    ]
}

/// The `gh api` argv that fast-forwards `branch` to `sha`. `force=false`
/// makes GitHub refuse when the branch moved since its head was read.
// trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
pub(crate) fn github_fast_forward_ref_argv(branch: &str, sha: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        "--method".to_string(),
        "PATCH".to_string(),
        format!("repos/{{owner}}/{{repo}}/git/refs/heads/{branch}"),
        "-f".to_string(),
        format!("sha={sha}"),
        "-F".to_string(),
        "force=false".to_string(),
    ]
}

/// TASK-1458: the `gh pr merge` argv for `opts`. Squash reuses the
/// SPEC-410-pinned `pr_ship::merge_args`; a `match_head` pin appends
/// `--match-head-commit <sha>` so GitHub itself refuses a head that moved
/// after the merge gate checked it.
// trace:TASK-1458 | ai:claude
pub(crate) fn github_merge_argv(id: u64, opts: &MergeOptions) -> Vec<String> {
    let mut a: Vec<String> = match opts.method {
        MergeMethod::Squash => crate::pr_ship::merge_args(
            id,
            opts.delete_branch,
            opts.squash_subject.as_deref(),
            opts.squash_body.as_deref(), // trace:TASK-1330 | ai:claude
        ),
        other => {
            let mut a: Vec<String> = vec!["pr".into(), "merge".into(), id.to_string()];
            a.push(
                match other {
                    MergeMethod::Merge => "--merge",
                    MergeMethod::Rebase => "--rebase",
                    MergeMethod::Squash => unreachable!("squash handled above"),
                }
                .to_string(),
            );
            if let Some(subject) = &opts.squash_subject {
                a.push("--subject".into());
                a.push(subject.clone());
            }
            // trace:STORY-2733 | ai:codex — merge commits retain mandate audit bodies too.
            if other == MergeMethod::Merge {
                if let Some(body) = &opts.squash_body {
                    a.extend(["--body".into(), body.clone()]);
                }
            }
            if opts.delete_branch {
                a.push("--delete-branch".into());
            }
            a
        }
    };
    if let Some(sha) = opts.match_head.as_deref().map(str::trim) {
        if !sha.is_empty() {
            a.push("--match-head-commit".into());
            a.push(sha.to_string());
        }
    }
    a
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    pub merged: bool,
    pub sha: Option<String>,
    pub method: MergeMethod,
}

/// What a CI query is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiTarget {
    Branch(String),
    Commit(String),
    Change(ChangeRef),
}

/// Filter for `list_changes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeFilter {
    /// Restrict to changes whose base branch is this.
    pub base: Option<String>,
    /// Only open changes when true (default), all states when false.
    pub open_only: bool,
}

/// The forge-provider interface the lifecycle routes through. Each method maps
/// to one of the ~9 operation classes the SPIKE-49 inventory found behind the
/// `gh` call sites. Providers shell out (gh/glab) or use pure git.
pub trait Forge {
    fn kind(&self) -> ForgeKind;

    // trace:STORY-2849 | ai:codex
    /// Optional per-step evidence. Unsupported timing stays unknown, never healthy.
    fn landing_steps(
        &self,
        _change: &ChangeRef,
    ) -> Result<Option<crate::landing_health::StepEvidence>> {
        Ok(None)
    }

    // trace:BUG-2836 | ai:codex
    /// Reuse the guard's check snapshot for step evidence.
    fn landing_steps_with_checks(
        &self,
        change: &ChangeRef,
        _rows: &[crate::ci_gate::CheckRow],
    ) -> Result<Option<crate::landing_health::StepEvidence>> {
        self.landing_steps(change)
    }

    // trace:STORY-2849 | ai:codex
    fn landing_tip(&self, _branch: &str) -> Result<(String, chrono::DateTime<chrono::Utc>)> {
        anyhow::bail!("base tip health observation unavailable")
    }
    fn landing_workflow(&self, _sha: &str, _path: &str) -> Result<String> {
        anyhow::bail!("base workflow observation unavailable")
    }

    /// Health scans must not silently turn a failed listing into an empty backlog.
    fn landing_open_changes(&self) -> Result<Vec<ChangeRef>> {
        anyhow::bail!("open-change health inventory unavailable for this forge")
    }

    /// When each change opened since `since` was created, by number.
    // trace:STORY-3143 | ai:claude
    fn landing_opened_since(
        &self,
        _since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(u64, chrono::DateTime<chrono::Utc>)>> {
        anyhow::bail!("change creation times unavailable for this forge")
    }

    /// Historical requested changes or failed FULL CI runs before landing.
    /// Unsupported providers refuse rather than reporting clean evidence.
    // trace:STORY-2844 | ai:codex
    fn historical_rework(&self, _id: u64, _landed: chrono::DateTime<chrono::Utc>) -> Result<bool> {
        anyhow::bail!("historical throughput rework unavailable for this forge")
    }

    /// CLI binary name for user-facing hint text. Defaults from `kind()`.
    fn cli_name(&self) -> &'static str {
        self.kind().cli_name()
    }

    /// `gh pr create` / `glab mr create` (or push-options) / pure-git no-op.
    fn open_change(&self, req: OpenChange) -> Result<ChangeRef>;

    /// Update only the title of an existing change; unsupported providers refuse.
    // trace:TASK-2891 | ai:codex
    fn set_change_title(&self, _id: u64, _title: &str, _owned_branch: &str) -> Result<()> {
        anyhow::bail!("this forge cannot update a change title")
    }

    /// `gh pr view` for the branch's open change. Returns a [`ChangeLookup`]
    /// (STORY-516) so callers keep the BUG-257 transient-vs-definitive
    /// distinction the orchestrator's phase-1 verdict depends on.
    fn change_for_branch(&self, branch: &str) -> Result<ChangeLookup>;

    /// STORY-516: open change whose body/title references `spec` (the BUG-223
    /// fallback when the branch-keyed lookup misses because the branch was
    /// swapped). GitHub: `gh pr list --search <spec> --state open`.
    fn change_for_spec(&self, spec: &str) -> Result<ChangeLookup>;

    /// Complete open-change evidence for pickup and publication. Providers with
    /// a single-result lookup may retain that behavior; GitHub enumerates all.
    // trace:BUG-2451 | ai:codex
    fn open_changes_for_spec(&self, spec: &str) -> Result<Vec<ChangeRef>> {
        match self.change_for_spec(spec)? {
            ChangeLookup::NoChange => Ok(Vec::new()),
            ChangeLookup::Found(change) => Ok(vec![change]),
            unknown => Err(open_changes_lookup_error(spec, unknown)),
        }
    }

    /// STORY-516: the *merged* change for `branch` (did the branch's PR already
    /// land?). GitHub: `gh pr list --head <branch> --state merged`.
    fn merged_change_for_branch(&self, branch: &str) -> Result<ChangeLookup>;

    /// `gh pr view` status (state + mergeable + review + head sha).
    fn change_status(&self, c: &ChangeRef) -> Result<ChangeStatus>;

    /// Active/recorded/cleared labels for pending merge-hold classification.
    /// Reuse the pinned repository reader; failed reads never mean no hold.
    // trace:BUG-2492 | ai:codex
    fn recorded_hold_labels(
        &self,
        project_root: &Path,
        c: &ChangeRef,
    ) -> Result<(bool, bool, bool)> {
        Ok(
            crate::merge_hold::fetch_pinned_change(project_root, self.kind(), c.id)
                .map_err(anyhow::Error::msg)?
                .map(|change| {
                    (
                        change.hold_label,
                        change.recorded_label,
                        change.cleared_label,
                    )
                })
                .unwrap_or((false, false, false)),
        )
    }

    /// STORY-621 Slice 2: the change's scalar metadata (state / title / refs /
    /// head SHA / draft / cross-repo) in one read — the consolidation point for
    /// the drain-reconcile and reviewer pre-flight `gh pr view --json` sites.
    /// Keyed on the forge-native change number (PR number / MR iid) because
    /// every migrated caller holds only the number.
    ///
    /// `sink` receives BUG-286 transient-retry events (GitHub wraps the `gh`
    /// spawn in `network_retry`, matching the reconcile sites it replaces);
    /// providers that don't retry ignore it. Pure-git errs — it has no forge
    /// object to read, and the callers all fail open.
    // trace:TASK-963 | ai:claude
    fn change_metadata(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeMetadata>;

    /// Title and description used by ship's trailer and completion-marker checks.
    // trace:BUG-2515 | ai:codex
    fn change_title_and_body(&self, _id: u64) -> Result<(String, String)> {
        anyhow::bail!("change title and body unavailable for this forge")
    }

    /// Login of the account authenticated by this forge CLI. Ownership-sensitive
    /// operations must fail closed when this identity cannot be resolved.
    // trace:TASK-1529 | ai:codex
    fn authenticated_user_login(&self) -> Result<String>;

    /// STORY-621 Slice 2: the headline (first line) of each commit on the
    /// change, oldest-first — what the BUG-245/BUG-357 credit reconcile parses
    /// `(SPEC-ID)` trailers out of. Separate from [`Forge::change_metadata`] so
    /// scalar readers don't pay for the commit array.
    // trace:TASK-963 | ai:claude
    fn change_commit_headlines(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<Vec<String>>;

    /// Print a change's diff to stdout using the provider-native CLI.
    // trace:STORY-1164 | ai:codex
    fn diff_change(&self, id: u64) -> Result<()>;

    /// STORY-621 Slice 2: the change's review verdict. GitHub reads
    /// `reviewDecision,latestReviews`; GitLab derives it from the approvals
    /// endpoint (approved → `Approved`, approvals outstanding →
    /// `ReviewRequired`; GitLab's approvals API has no changes-requested state,
    /// so `ChangesRequested` is GitHub-only).
    // trace:TASK-963 | ai:claude
    fn change_reviews(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeReviews>;

    /// `gh run` / `glab ci` / pure-git `CiState::None`.
    fn ci_status(&self, target: CiTarget) -> Result<CiStatus>;

    /// Every CI check on one commit SHA, through the shared commit-keyed
    /// reader. Any CLI, API or parse failure is an `Err`; a forge with no
    /// commit-keyed CI (pure git) always errs, so a caller never reads it as
    /// clean.
    // trace:STORY-1689 | ai:claude
    fn commit_checks(&self, sha: &str) -> Result<CommitChecks> {
        anyhow::bail!("this forge has no commit-keyed CI to read for {sha}")
    }

    fn watch_commit_checks(&self, sha: &str) -> Result<CommitChecks> {
        self.commit_checks(sha)
    }

    fn report_commit_checks(&self, sha: &str, _required: &[String]) -> Result<CommitChecks> {
        self.watch_commit_checks(sha)
    }

    /// Download artifact `name` of CI run `run_id` into `dest`. Forges
    /// without run artifacts always err, so a caller never reads a missing
    /// report as an empty one.
    // trace:STORY-2912 | ai:claude
    fn download_run_artifact(&self, run_id: &str, name: &str, _dest: &Path) -> Result<()> {
        anyhow::bail!("this forge cannot download artifact `{name}` of CI run {run_id}")
    }

    /// The steps of job `job` in CI run `run_id` that did not succeed.
    /// Forges without job steps always err, so a caller never reads an
    /// unknown step list as an empty one.
    // trace:STORY-2912 | ai:claude
    fn run_job_failed_steps(&self, run_id: &str, job: &str) -> Result<Vec<String>> {
        anyhow::bail!("this forge cannot list the steps of job `{job}` in CI run {run_id}")
    }

    fn watch_attempt(
        &self,
        _sha: &str,
        _check: &CommitCheck,
        _attempt: u64,
    ) -> Result<WatchAttempt> {
        anyhow::bail!("this forge cannot verify workflow attempts")
    }

    /// Job `job` of CI run `run_id` (its latest attempt): its link, its
    /// failed steps and its log. Forges without job logs always err.
    // trace:STORY-2897 | ai:claude
    fn run_job_report(
        &self,
        run_id: &str,
        job: &str,
        job_id: u64,
        attempt: u64,
    ) -> Result<RunJobReport> {
        anyhow::bail!(
            "this forge cannot report job `{job}` ({job_id}) of CI run {run_id} attempt {attempt}"
        )
    }

    /// STORY-516: branch-keyed CI probe (PR number + check rollup in one call)
    /// — the forge-neutral form of `probe_ci_state_for_branch`. Returns a
    /// [`CiProbeResult`] preserving the `NoSignal(reason)` "couldn't probe"
    /// state the orchestrator's CI phase relies on. trace:STORY-516 | ai:claude
    fn ci_probe_for_branch(&self, branch: &str) -> Result<CiProbeResult>;

    /// STORY-516: block until the change's CI reaches a terminal state,
    /// **streaming** progress to the terminal (`gh pr checks <id> --watch`).
    /// Returns `Success` / `Failed` once CI settles, or `None` when the forge
    /// has no CI (pure-git) — nothing to wait on. `Err` only when the watch
    /// itself could not be invoked. Stdio is inherited (live progress), so the
    /// verdict is the exit status, not captured output. trace:STORY-516 | ai:claude
    fn watch_ci(&self, change: &ChangeRef) -> Result<CiState>;

    /// STORY-516: block until the branch's workflow-run CI reaches a terminal
    /// state, then report the [`CiProbeResult`]. Streams live (`gh run watch`)
    /// when `interactive` and stdout is a TTY; otherwise quiet-polls. This is
    /// the orchestrator / `--watch-ci` path (distinct from [`watch_ci`]'s
    /// `gh pr checks --watch`). `interactive` is the negation of headless mode.
    /// trace:STORY-516 | ai:claude
    fn stream_ci_for_branch(&self, branch: &str, interactive: bool) -> Result<CiProbeResult>;
    /// STORY-1166: has the forge registered any CI check for `change` yet?
    /// Default: no CI on this forge — the register-wait is skipped.
    // trace:STORY-1166 | ai:claude
    fn checks_registered(&self, _change: &ChangeRef) -> Result<CheckRegistration> {
        Ok(CheckRegistration::NoCi)
    }
    /// STORY-1166: the per-check rows for `change` (BUG-1180's gate-aware
    /// classification reads these). Default: `Err` — the forge exposes no
    /// per-check rows, so callers keep the coarse `watch_ci` verdict.
    // trace:STORY-1166 | ai:claude
    fn check_rows(&self, _change: &ChangeRef) -> Result<Vec<crate::ci_gate::CheckRow>> {
        anyhow::bail!("this forge exposes no per-check CI rows")
    }
    /// STORY-1166: names of the branch-protection-required checks; empty when
    /// the forge has no such concept (GitLab gates on the whole pipeline).
    // trace:STORY-1166 | ai:claude
    fn required_check_names(&self, _change: &ChangeRef) -> Vec<String> {
        Vec::new()
    }
    /// STORY-1166: an opaque snapshot of CI progress for `branch`, fed to the
    /// idle-timeout fingerprint — it only has to CHANGE while CI makes
    /// progress. Default: empty (no progress signal; the absolute ceiling
    /// still bounds the wait).
    // trace:STORY-1166 | ai:claude
    fn ci_progress_snapshot(&self, _branch: &str) -> String {
        String::new()
    }
    /// STORY-1166: does this forge support delegated (check-run tally) review?
    /// Default: no — `[review] mode = delegated` falls back to the standard
    /// reviewer with a visible note, never a silent NoVerdict.
    // trace:STORY-1166 | ai:claude
    fn supports_delegated_review(&self) -> bool {
        false
    }

    /// `gh pr merge` / `glab mr merge` / pure-git git merge.
    ///
    /// Contract (STORY-516): returns `Err` when the merge could not be
    /// performed — the tool exited non-zero or could not be invoked — with the
    /// underlying stderr in the error chain so callers can log it + print a
    /// recovery hint. On `Ok`, the merge landed (`MergeResult::merged` is true).
    ///
    /// `sink` receives retry events for any transient-blip retries (BUG-286):
    /// the `aida pr ship` caller passes a `StderrSink`; the orchestrator passes
    /// a `DualSink` (stderr + drain-state correlation). Providers that don't
    /// retry (GitLab/pure-git today) ignore it. trace:STORY-516 | ai:claude
    fn merge_change(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<MergeResult>;

    /// [`Forge::merge_change`] with `guard` run immediately before EACH
    /// mutating transport call, retries and post-wait attempts included: a
    /// guard error stops the merge before that call is sent. The merge
    /// boundary passes its landing recheck here, so authority, policy or
    /// base that changed during a wait is judged again before the next
    /// attempt (promotion 23 review F1). There is deliberately no default:
    /// a single guard around a merge that retries or waits internally would
    /// let a later attempt go unchecked, so every forge places the guard
    /// inside its own attempt loop (review round 3).
    // trace:STORY-2903 | ai:claude
    fn merge_change_guarded(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
        guard: &mut dyn FnMut() -> Result<()>,
    ) -> Result<MergeResult>;

    // trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:codex
    /// Only a normal invocation's verified train context can enter this path.
    fn merge_train_change(
        &self,
        _c: &ChangeRef,
        _opts: &MergeOptions,
        _sink: &mut dyn crate::network_retry::RetrySink,
        _context: &mut crate::pr_train::VerifiedTrainMerge<'_>,
    ) -> Result<MergeResult> {
        anyhow::bail!("verified train merging is unsupported by this forge")
    }

    /// `gh pr comment` / `glab mr note` / pure-git log-only.
    fn comment(&self, c: &ChangeRef, body: &str) -> Result<()>;

    /// Post one line comment anchored to `head_sha`; once the CLI ran, a
    /// failure carries an [`InlinePostFailure`].
    // trace:STORY-4170 | ai:claude
    fn post_inline_comment(
        &self,
        _c: &ChangeRef,
        _head_sha: &str,
        _comment: &InlineComment,
    ) -> Result<PostedComment> {
        anyhow::bail!("inline comments are unsupported by this forge")
    }

    fn list_change_comments(&self, _c: &ChangeRef) -> Result<Vec<ForgeComment>> {
        anyhow::bail!("comment listing is unsupported by this forge")
    }

    /// The account `post_inline_comment` posts as, on the host it posts on.
    fn comment_author_login(&self) -> Result<String> {
        anyhow::bail!("comment authorship is unsupported by this forge")
    }

    /// `gh pr close` / `glab mr close` / pure-git no-op.
    ///
    /// Retracts a change that should not be published. The orchestrator uses
    /// this when its publication guards refuse AFTER an implementer has
    /// already opened the PR: without it the refusal is advisory, because the
    /// PR it refused to open is sitting open. `reason` is posted on the change
    /// so the closure is self-explaining to whoever finds it.
    // trace:TASK-1289 | ai:claude
    fn close_change(&self, c: &ChangeRef, reason: &str) -> Result<()>;

    /// Merge the base branch into change `id`'s head on the forge (GitHub's
    /// "Update branch"), refused by the forge when the head is no longer
    /// `expected_head`. Only GitHub implements it; every other forge refuses,
    /// so `aida pr ship-batch` stops instead of guessing.
    // trace:STORY-1887 | ai:claude
    fn update_change_branch(&self, id: u64, expected_head: &str) -> Result<()> {
        let _ = (id, expected_head);
        anyhow::bail!(
            "updating a change's branch from its base is not supported on {}",
            self.kind().cli_name()
        )
    }

    /// Point open change `id` at `base` (`gh pr edit --base`). `aida pr ship`
    /// uses it to move PRs stacked on a branch it just merged.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
    fn retarget_change(&self, id: u64, base: &str) -> Result<()> {
        let _ = (id, base);
        anyhow::bail!(
            "retargeting a change is not supported on {}",
            self.kind().cli_name()
        )
    }

    /// Start CI on change `id` by pushing an empty commit to its head. A base
    /// change alone fires no CI run on GitHub (`pull_request` runs on
    /// opened/synchronize/reopened, not on `edited`).
    // trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
    fn retrigger_change_ci(&self, id: u64) -> Result<()> {
        let _ = id;
        anyhow::bail!(
            "re-triggering CI is not supported on {}",
            self.kind().cli_name()
        )
    }

    /// `gh pr ready` / `glab mr update --ready` / pure-git no-op.
    ///
    /// Converts a draft change back to ready-for-review. The orchestrator uses
    /// this when phase 1 reuses an already-open change that is sitting in
    /// draft state: every forge refuses to merge a draft, so a reused draft
    /// would pass CI and review and then stall at the merge with no signal.
    // trace:BUG-1690 | ai:claude
    fn mark_change_ready(&self, c: &ChangeRef) -> Result<()>;

    /// `gh pr checkout` / pure git checkout (mostly forge-agnostic).
    fn checkout_change(&self, c: &ChangeRef) -> Result<()>;

    /// `gh pr list` / `glab mr list` / local branches.
    fn list_changes(&self, filter: ChangeFilter) -> Result<Vec<ChangeRef>>;

    // ── STORY-2401: tri-state reads for decision-making callers ──────────
    //
    // Each `observe_*` read returns an [`Observed`]: `Known` is the only
    // value a caller may decide on. The defaults wrap the `Result` reads
    // (`Err` → `Transient`), so every provider gets them; a provider that
    // can tell "not settled" from "failed" overrides them.

    /// [`Forge::change_status`] as an observation. GitHub overrides it to
    /// classify the `gh` reply (network failure → `Transient`). A definitive
    /// refusal is `Known(Err(reason))`, distinct from a status and from an
    /// unavailable read; it neither proves a conflict nor merits a retry.
    // trace:STORY-2401 | ai:codex
    fn observe_change_status(
        &self,
        c: &ChangeRef,
    ) -> Observed<std::result::Result<ChangeStatus, String>> {
        Observed::from_result(self.change_status(c)).map(Ok)
    }

    /// [`Forge::change_metadata`] as an observation. Definitive provider
    /// refusals are Known(Err), so callers retain work without retrying them.
    // trace:STORY-2401 | ai:claude
    fn observe_change_metadata(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Observed<std::result::Result<ChangeMetadata, String>> {
        Observed::from_result(self.change_metadata(id, sink)).map(Ok)
    }

    /// Independent Git evidence used alongside a repeated metadata snapshot.
    /// Kept as a typed port so in-memory forges can supply scripted evidence.
    // trace:STORY-2401 | ai:codex
    fn observe_change_ground_truth(
        &self,
        root: &Path,
        id: u64,
        meta: &ChangeMetadata,
    ) -> Observed<bool> {
        crate::forge_confirmation::on_base(root, &meta.base_ref, &meta.head_sha, id).and_then(
            |landed| {
                // Check patch equivalence for claimed rebase merges, recovering
                // absent original heads as needed. Open and abandoned changes
                // retain their existing negative checks.
                // trace:BUG-2463 | ai:codex
                if !landed && meta.state == ChangeState::Merged {
                    crate::forge_confirmation::rebase_landed(root, &meta.base_ref, &meta.head_sha)
                } else {
                    Observed::Known(landed)
                }
            },
        )
    }

    /// [`Forge::check_rows`] as an observation. An empty rollup is
    /// `Pending`: the forge has not registered the checks yet (BUG-2401,
    /// BUG-2423), which is not the same as "no failing checks".
    // trace:STORY-2401 | ai:claude
    fn observe_check_rows(&self, change: &ChangeRef) -> Observed<Vec<crate::ci_gate::CheckRow>> {
        match self.check_rows(change) {
            Ok(rows) if rows.is_empty() => Observed::Pending(format!(
                "no CI checks registered on change {} yet",
                change.id
            )),
            Ok(rows) => Observed::Known(rows),
            Err(e) => Observed::Transient(format!("{e:#}")),
        }
    }

    /// [`Forge::change_for_branch`] as an observation. `Unreachable` and a
    /// missing CLI are `Transient`; `Found`, `NoChange` and a definitive
    /// `CliFailed` are settled answers.
    // trace:STORY-2401 | ai:claude
    fn observe_change_for_branch(&self, branch: &str) -> Observed<ChangeLookup> {
        match self.change_for_branch(branch) {
            Ok(ChangeLookup::Unreachable(why)) => Observed::Transient(why),
            Ok(ChangeLookup::CliMissing) => {
                Observed::Transient(format!("`{}` is not installed", self.cli_name()))
            }
            Ok(lookup) => Observed::Known(lookup),
            Err(e) => Observed::Transient(format!("{e:#}")),
        }
    }
}

/// Preserve definitive status refusals as settled errors, rather than retrying
/// them as unavailable evidence. Only successful replies enter the TSV parser.
// trace:STORY-2401 | ai:codex
pub(crate) fn observe_github_change_status(
    out: Option<std::process::Output>,
) -> Observed<std::result::Result<ChangeStatus, String>> {
    use crate::forge_observed::{observe_gh, GhReply};
    observe_gh(out).and_then(|reply| match reply {
        GhReply::Ok(stdout) => parse_github_change_status(&stdout).map(Ok),
        GhReply::Refused(why) => Observed::Known(Err(why)),
    })
}

// ───────────── STORY-2401: gh reads moved out of their callers ─────────────

/// The merge train's required-check policy read (`gh api <endpoint>`),
/// through the train's transient-retry runner. Moved here from pr_train.rs
/// so raw `gh` spawns stay behind forge.rs (STORY-2401 ratchet). This legacy
/// pass-through is reserved for pr_train.rs; the ratchet counts other callers.
// trace:BUG-2401 trace:BUG-2219 trace:STORY-2401 | ai:claude
pub(crate) fn train_gh_api_read(repo: &Path, endpoint: &str) -> Result<std::process::Output> {
    let gh =
        crate::kernel::resolve_gh_binary().ok_or_else(|| anyhow::anyhow!("gh is unavailable"))?;
    crate::pr_train::net_output(repo, &format!("gh api {endpoint}"), || {
        let mut cmd = Command::new(&gh);
        cmd.current_dir(repo)
            .args(["api", endpoint])
            .stdin(std::process::Stdio::null());
        cmd
    })
}

/// The merge train's `gh <args>` in the project root, through the train's
/// transient-retry runner, returning stdout. A non-zero exit errs with the
/// stderr. Moved here from pr_train.rs (STORY-2401 ratchet). This legacy
/// pass-through is reserved for pr_train.rs; the ratchet counts other callers.
// trace:BUG-2214 trace:BUG-2219 trace:STORY-2401 | ai:claude
pub(crate) fn train_gh_stdout(repo: &Path, args: &[&str]) -> Result<String> {
    let out = crate::pr_train::net_output(repo, &format!("gh {}", args.join(" ")), || {
        let mut cmd = Command::new("gh");
        cmd.current_dir(repo)
            .args(args)
            .stdin(std::process::Stdio::null());
        cmd
    })?;
    anyhow::ensure!(
        out.status.success(),
        "`gh {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Read a condition's PR merge state through the shared forge boundary.
/// Missing tools, failed reads and malformed states provide no settled answer.
// trace:STORY-2402 | ai:codex
pub(crate) fn observe_github_pr_merged(root: &Path, number: u64) -> Observed<bool> {
    let Some(gh_bin) = crate::resolve_gh_binary() else {
        return Observed::Transient("gh is unavailable".into());
    };
    observe_github_pr_merged_with_binary(root, &gh_bin, number, std::time::Duration::from_secs(15))
}

// Explicit executable and timeout keep adapter tests independent of global PATH.
// trace:STORY-2402 | ai:codex
pub(crate) fn observe_github_pr_merged_with_binary(
    root: &Path,
    gh_bin: &Path,
    number: u64,
    timeout: std::time::Duration,
) -> Observed<bool> {
    let mut command = Command::new(gh_bin);
    command
        .current_dir(root)
        .args(["pr", "view", &number.to_string(), "--json", "state"]);
    crate::forge_observed::observe_gh_stdout(crate::command_output_with_timeout(command, timeout))
        .and_then(|stdout| {
            let value: serde_json::Value = match serde_json::from_str(&stdout) {
                Ok(value) => value,
                Err(error) => {
                    return Observed::Transient(format!("invalid PR state JSON: {error}"))
                }
            };
            match value.get("state").and_then(serde_json::Value::as_str) {
                Some("MERGED") => Observed::Known(true),
                Some("OPEN" | "CLOSED") => Observed::Known(false),
                _ => Observed::Transient("missing or unrecognised PR state".into()),
            }
        })
}

/// How far `head` is behind `base` on GitHub (the compare API's
/// `behind_by` for `base...head`), bounded by the forge call timeout. Any
/// failure to run or answer is `Transient`, and a reply that is not a count is
/// `Pending`. Moved here from idle_eligible.rs (STORY-2401 ratchet).
// trace:STORY-2336 trace:STORY-2401 | ai:claude
pub(crate) fn github_compare_behind_by(root: &Path, base: &str, head: &str) -> Observed<u64> {
    let Some(gh) = crate::resolve_gh_binary() else {
        return Observed::Transient("gh is unavailable".to_string());
    };
    let mut cmd = Command::new(gh);
    cmd.current_dir(root).args([
        "api",
        &format!("repos/{{owner}}/{{repo}}/compare/{base}...{head}"),
        "--jq",
        ".behind_by",
    ]);
    crate::forge_observed::observe_gh_stdout(crate::command_output_with_timeout(
        cmd,
        crate::FORGE_CLI_CALL_TIMEOUT,
    ))
    .and_then(|s| parse_behind_by(&s))
}

/// Bounded merge-history read for pipeline alarms. Callers validate the
/// updated-order completeness bound before treating this as last-merge evidence.
// trace:TASK-3075 | ai:codex
pub(crate) fn github_recent_merge_rows(root: &Path) -> Observed<String> {
    let Some(gh) = crate::resolve_gh_binary() else {
        return Observed::Transient("gh is unavailable".into());
    };
    let mut cmd = Command::new(gh);
    cmd.current_dir(root).args([
        "pr",
        "list",
        "--state",
        "merged",
        "--search",
        "sort:updated-desc",
        "--limit",
        "100",
        "--json",
        "mergedAt,updatedAt",
    ]);
    crate::forge_observed::observe_gh_stdout(crate::command_output_with_timeout(
        cmd,
        std::time::Duration::from_secs(10),
    ))
}

/// The compare API's `behind_by` field: a count is settled, anything else
/// (an empty or `null` reply) is `Pending`.
// trace:STORY-2401 | ai:claude
pub(crate) fn parse_behind_by(s: &str) -> Observed<u64> {
    match s.trim().parse::<u64>() {
        Ok(n) => Observed::Known(n),
        Err(_) => Observed::Pending(format!("compare reported behind_by {:?}", s.trim())),
    }
}

// ─────────────────────────── detection + factory ───────────────────────────

/// Map a git `origin` remote URL to a forge. `github.com` → GitHub; any host
/// whose label contains `gitlab` (covers `gitlab.com` and self-hosted
/// `gitlab.example.com`) → GitLab; anything else → pure-git. Handles both SSH
/// (`git@host:owner/repo.git`) and HTTPS (`https://host/owner/repo.git`) forms.
/// Pure — the unit of auto-detection. trace:EPIC-35 | ai:claude
pub fn detect_forge_kind(origin_url: &str) -> ForgeKind {
    let host = forge_host_of(origin_url)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if host == "github.com" || host.ends_with(".github.com") {
        ForgeKind::GitHub
    } else if host == "gitlab.com" || host.contains("gitlab") {
        ForgeKind::GitLab
    } else {
        ForgeKind::None
    }
}

/// Extract the host from an SSH or HTTPS git remote URL.
pub(crate) fn forge_host_of(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    // scp-like SSH: [user@]host:path
    if !url.contains("://") {
        if let Some(at) = url.rfind('@') {
            let rest = &url[at + 1..];
            return rest.split(':').next().map(|h| h.to_string());
        }
        // host:path without a user
        if let Some(colon) = url.find(':') {
            // Avoid mistaking a URL scheme — already handled above.
            return Some(url[..colon].to_string());
        }
        return None;
    }
    // scheme://[user@]host[:port]/path
    let after_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority); // drop user[:pass]@
    let host = authority.split(':').next().unwrap_or(authority); // drop :port
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// Read the `[forge] provider` token from `<project>/.aida/config.toml`, if
/// present. Mirrors the hand-rolled section parser used for `[drain]`/`[advisor]`.
pub fn read_forge_config(project_dir: &Path) -> Option<ForgeKind> {
    let config_path = project_dir.join(".aida").join("config.toml");
    let content = std::fs::read_to_string(&config_path).ok()?;
    ForgeKind::from_config_token(forge_provider_token(&content)?)
}

/// The raw `[forge] provider` value in a config file's text, unquoted.
fn forge_provider_token(content: &str) -> Option<&str> {
    let mut in_forge = false;
    for raw in content.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            in_forge = rest.trim_start_matches('[').starts_with("forge");
            continue;
        }
        if !in_forge {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim() == "provider" {
                return Some(val.trim().trim_matches('"'));
            }
        }
    }
    None
}

/// Read-only forge classification for checks that must not guess.
///
/// Same precedence as [`resolve_forge_kind`] — an explicit provider wins,
/// except that an explicit pure-git provider yields to an `origin` naming a
/// supported forge — but it never rewrites the config, and an unreadable
/// config, an unrecognized provider, or a failed `origin` lookup is an
/// error rather than a fallback to pure git. `Ok(ForgeKind::None)` is
/// therefore an affirmative classification: the project has no change
/// requests to look up.
// trace:TASK-1335 | ai:claude
pub fn checked_forge_kind(project_root: &Path) -> Result<ForgeKind, String> {
    match checked_configured_forge_kind(project_root)? {
        Some(kind) if kind != ForgeKind::None => Ok(kind),
        _ => Ok(checked_origin_url(project_root)?
            .map(|url| detect_forge_kind(&url))
            .unwrap_or(ForgeKind::None)),
    }
}

/// Read the configured provider without probing Git.
// trace:STORY-3699 | ai:codex
pub(crate) fn checked_configured_forge_kind(
    project_root: &Path,
) -> Result<Option<ForgeKind>, String> {
    let config_path = project_root.join(".aida").join("config.toml");
    match std::fs::read_to_string(&config_path) {
        Ok(content) => checked_forge_provider(&content)
            .map_err(|why| format!("{why} in {}", config_path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {e}", config_path.display())),
    }
}

/// The configured `[forge] provider`, read as real TOML so every valid
/// spelling (`[forge]` table, dotted `forge.provider`, inline
/// `forge = { provider = … }`) is seen. `Ok(None)` only when the document
/// genuinely sets no provider; a document or value this reader cannot
/// interpret is an error, never "no forge".
// trace:TASK-1335 | ai:claude
fn checked_forge_provider(content: &str) -> Result<Option<ForgeKind>, String> {
    let doc: toml::Table = content
        .parse()
        .map_err(|e: toml::de::Error| format!("unparseable config ({})", e.message()))?;
    let Some(forge) = doc.get("forge") else {
        return Ok(None);
    };
    let forge = forge
        .as_table()
        .ok_or_else(|| "`forge` is not a table".to_string())?;
    let Some(provider) = forge.get("provider") else {
        return Ok(None);
    };
    let token = provider
        .as_str()
        .ok_or_else(|| "`[forge] provider` is not a string".to_string())?;
    ForgeKind::from_config_token(token)
        .map(Some)
        .ok_or_else(|| format!("unrecognized forge provider {token:?}"))
}

/// `origin`'s URL, `Ok(None)` only when the repository has no `origin`.
// trace:TASK-1335 | ai:claude
fn checked_origin_url(project_root: &Path) -> Result<Option<String>, String> {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(project_root)
            .args(args)
            .output()
            .map_err(|e| format!("could not run `git {}`: {e}", args.join(" ")))
            .and_then(|out| {
                if out.status.success() {
                    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                } else {
                    Err(format!(
                        "`git {}` failed: {}",
                        args.join(" "),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ))
                }
            })
    };
    if !git(&["remote"])?
        .lines()
        .any(|name| name.trim() == "origin")
    {
        return Ok(None);
    }
    let url = git(&["remote", "get-url", "origin"])?.trim().to_string();
    if url.is_empty() {
        return Err("`origin` has an empty URL".to_string());
    }
    Ok(Some(url))
}

/// Read-only classification for train status, including a bounded origin read.
// trace:STORY-2823 | ai:codex
pub(crate) fn train_status_forge_kind(
    root: &Path,
    timeout: std::time::Duration,
) -> Result<ForgeKind, String> {
    let mut git = Command::new("git");
    git.current_dir(root).args(["remote", "get-url", "origin"]);
    train_status_forge_kind_with_origin(root, git, timeout)
}

// trace:STORY-2823 | ai:codex
pub(crate) fn train_status_forge_kind_with_origin(
    root: &Path,
    origin: Command,
    timeout: std::time::Duration,
) -> Result<ForgeKind, String> {
    let configured = match std::fs::read_to_string(root.join(".aida/config.toml")) {
        Ok(body) => checked_forge_provider(&body)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("could not read forge config: {e}")),
    };
    if let Some(kind) = configured.filter(|kind| *kind != ForgeKind::None) {
        return Ok(kind);
    }
    let out = crate::command_output_with_timeout(origin, timeout)
        .ok_or_else(|| "origin lookup failed or exceeded the status read budget".to_string())?;
    if !out.status.success() {
        return Err(format!(
            "origin lookup failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(detect_forge_kind(
        String::from_utf8_lossy(&out.stdout).trim(),
    ))
}

/// Rewrite the existing `[forge] provider` line in `.aida/config.toml`.
/// Returns false when the config does not exist or has no provider line.
// trace:BUG-1109 | ai:codex
pub fn write_forge_config_provider(project_dir: &Path, kind: ForgeKind) -> Result<bool> {
    let config_path = project_dir.join(".aida").join("config.toml");
    let content = match std::fs::read_to_string(&config_path) {
        Ok(content) => content,
        Err(_) => return Ok(false),
    };
    let mut in_forge = false;
    let mut changed = false;
    let mut lines = Vec::new();
    for raw in content.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if let Some(rest) = line.strip_prefix('[') {
            in_forge = rest.trim_start_matches('[').starts_with("forge");
        }
        if in_forge {
            if let Some((key, _val)) = line.split_once('=') {
                if key.trim() == "provider" {
                    // trace:BUG-1650 | ai:claude
                    lines.push(format!(
                        "provider = {}",
                        aida_core::toml_quote::toml_string(kind.config_token())
                    ));
                    changed = true;
                    continue;
                }
            }
        }
        lines.push(raw.to_string());
    }
    if changed {
        let trailing_newline = if content.ends_with('\n') { "\n" } else { "" };
        // trace:STORY-1741 | ai:claude
        aida_core::write_config_atomic(
            &config_path,
            format!("{}{}", lines.join("\n"), trailing_newline),
        )
        .with_context(|| format!("could not update {}", config_path.display()))?;
    }
    Ok(changed)
}

/// Is `name` an executable on `PATH`? A small, dependency-free `which` —
/// scans the `PATH` dirs for a file named `name`. Used by [`ForgeKind::cli_on_path`]
/// to detect the forge CLI (`gh` / `glab`). trace:TASK-860 | ai:claude
fn binary_on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
}

/// The forge-CLI status line for `aida doctor` / `aida init`: which forge the
/// project uses and whether its CLI is on `PATH`, with install guidance when it
/// is missing. Returns `(resolved_kind, status_message)`. The message is a
/// single human-facing line that names the CLI, says OK / missing, and (when
/// missing) carries the install URL — so a new user learns up front rather than
/// hitting "gh CLI not on PATH" at the first `pr` command. trace:TASK-860 | ai:claude
pub fn forge_cli_status(project_root: &Path) -> (ForgeKind, String) {
    let kind = resolve_forge_kind(project_root);
    let msg = match kind {
        ForgeKind::None => {
            // Pure-git: no forge CLI is needed at all. But if neither gh nor
            // glab is installed and there is no recognized origin, the operator
            // who later adds a GitHub/GitLab remote will want to know. Keep it
            // honest and low-noise: report pure-git, no nag.
            "forge CLI: none needed (pure-git — merge = git ancestry + (SPEC-ID)-trailer \
             auto-complete)"
                .to_string()
        }
        kind => {
            let cli = kind.cli_name();
            if kind.cli_on_path() {
                format!("forge CLI: {cli} OK")
            } else {
                let url = kind
                    .cli_install_hint()
                    .map(|(_, url)| url)
                    .unwrap_or("https://cli.github.com");
                format!(
                    "forge CLI: {cli} NOT found on PATH — needed for PR/review automation \
                     (install: {url})"
                )
            }
        }
    };
    (kind, msg)
}

/// Read `origin`'s URL via `git remote get-url origin`.
pub fn origin_url(project_root: &Path) -> Option<String> {
    read_origin_url(project_root, str::trim)
}

fn read_origin_url(project_root: &Path, normalize: impl FnOnce(&str) -> &str) -> Option<String> {
    // A scoped read deadline (`train --check --timeout`) bounds the read.
    // trace:TASK-3792 | ai:claude
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(project_root)
        .args(["remote", "get-url", "origin"]);
    let out = crate::forge_lookup::deadline_output(cmd, Command::output).ok()?;
    if !out.status.success() {
        return None;
    }
    let origin = String::from_utf8_lossy(&out.stdout);
    let url = normalize(&origin);
    if url.is_empty() {
        None
    } else {
        Some(url.to_owned())
    }
}

/// Resolve the forge a project uses: explicit `[forge] provider` config wins,
/// except stale pure-git configs are repaired when `origin` now identifies a
/// supported forge; otherwise auto-detect from `origin`'s host; otherwise
/// pure-git.
/// trace:EPIC-35 | ai:claude
// trace:BUG-1109 | ai:codex
pub fn resolve_forge_kind(project_root: &Path) -> ForgeKind {
    if let Some(k) = read_forge_config(project_root) {
        if k == ForgeKind::None {
            if let Some(detected) = origin_url(project_root)
                .map(|u| detect_forge_kind(&u))
                .filter(|detected| *detected != ForgeKind::None)
            {
                match write_forge_config_provider(project_root, detected) {
                    Ok(true) => eprintln!(
                        "notice: updated stale `[forge] provider = \"pure-git\"` to `{}` based on origin",
                        detected.config_token()
                    ),
                    Ok(false) => eprintln!(
                        "warning: `[forge] provider` says pure-git but origin resolves to {}; review automation will use the origin forge",
                        detected.config_token()
                    ),
                    Err(e) => eprintln!(
                        "warning: `[forge] provider` says pure-git but origin resolves to {}; could not update config: {e}",
                        detected.config_token()
                    ),
                }
                return detected;
            }
        }
        return k;
    }
    origin_url(project_root)
        .map(|u| detect_forge_kind(&u))
        .unwrap_or(ForgeKind::None)
}

/// Pure read-only forge resolution (never mutates `.aida/config.toml`).
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
pub(crate) fn resolve_forge_kind_readonly(project_root: &Path) -> ForgeKind {
    if let Some(k) = read_forge_config(project_root) {
        if k == ForgeKind::None {
            if let Some(detected) = origin_url(project_root)
                .map(|u| detect_forge_kind(&u))
                .filter(|detected| *detected != ForgeKind::None)
            {
                return detected;
            }
        }
        return k;
    }
    origin_url(project_root)
        .map(|u| detect_forge_kind(&u))
        .unwrap_or(ForgeKind::None)
}

/// Extract `owner/repo` from a GitHub `origin` remote URL (`https://github.com/o/r(.git)`
/// or `git@github.com:o/r(.git)`), read-only.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
pub(crate) fn origin_github_repo_slug(project_root: &Path) -> Option<String> {
    let url = origin_url(project_root)?;
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))?;
    let mut parts = rest.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if owner.is_empty()
        || repo.is_empty()
        || parts.next().is_some()
        || !owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || !repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

// trace:TASK-3847 | ai:codex
pub(crate) const CORE_BUDGET_CATEGORY: &str = "github-core-budget";

// GitHub reports account totals; the local call log attributes them to pollers.
// trace:BUG-2735 | ai:claude
fn describe_core_budget(body: &[u8]) -> Option<(String, bool)> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let core = value.pointer("/resources/core")?;
    let limit = core["limit"].as_u64()?;
    let remaining = core["remaining"].as_u64()?;
    if limit == 0 || remaining > limit {
        return None;
    }
    let reset = chrono::DateTime::from_timestamp(core["reset"].as_i64()?, 0)?;
    let low = u128::from(remaining) * 5 < u128::from(limit);
    let warning = if low { " WARNING: below 20%." } else { "" };
    let top = crate::forge_calls::describe_top_consumers(chrono::Utc::now().timestamp());
    Some((
        format!("GitHub core REST budget: {remaining}/{limit} remaining, resets {reset}.{warning} {top}"),
        low,
    ))
}

// trace:TASK-3847 | ai:codex
pub(crate) fn github_core_budget(root: &Path) -> Option<(String, bool)> {
    github_core_budget_with_cache(root, true)
}

// trace:STORY-3095 | ai:codex
pub(crate) fn github_core_budget_uncached(root: &Path) -> Option<(String, bool)> {
    github_core_budget_with_cache(root, false)
}

fn github_core_budget_with_cache(root: &Path, cache: bool) -> Option<(String, bool)> {
    use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
    use crate::review_watch::forge::{main_root, Repository};
    use std::time::Duration;

    // Use the same main-repository identity and host pin as land discovery.
    // trace:TASK-3852 | ai:codex
    // trace:TASK-3854 | ai:codex
    crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(5), || {
        let root = main_root(root).ok()?;
        let repo = Repository::load(&root).ok()?;
        repo.github_slug()?;
        let reading = (|| {
            let gh_bin = std::path::absolute(crate::kernel::resolve_gh_binary_for_probe()?).ok()?;
            let mut command = Command::new(gh_bin);
            repo.pin_command(&mut command);
            command
                .current_dir(&root)
                .args(["api", "rate_limit"])
                .stdin(std::process::Stdio::null());
            if cache {
                command.args(["--cache", "60s"]);
            }
            let remaining = crate::forge_lookup::forge_lookup_deadline()?
                .checked_duration_since(std::time::Instant::now())?;
            let BoundedCommandOutput::Completed(out) =
                command_output_with_timeout_capped(command, remaining, 65536)
            else {
                return None;
            };
            if !out.status.success() {
                return None;
            }
            describe_core_budget(&out.stdout)
        })();
        Some(reading.unwrap_or_else(|| {
            (
                format!(
                    "GitHub core REST budget: unknown. {}",
                    crate::forge_calls::describe_top_consumers(chrono::Utc::now().timestamp())
                ),
                false,
            )
        }))
    })
}

#[test]
fn task_3847_cached_rate_limit_report() {
    for (remaining, low) in [(0, true), (999, true), (1000, false), (5000, false)] {
        let fake = serde_json::json!({"resources":{"core":{"remaining":remaining,"limit":5000,"reset":3600}}});
        let (summary, warning) = describe_core_budget(fake.to_string().as_bytes()).unwrap();
        assert_eq!(warning, low);
        assert_eq!(summary.contains("WARNING"), low);
        assert!(summary.contains(&format!("{remaining}/5000")));
        assert!(summary.contains("1970-01-01 01:00:00 UTC"));
        assert!(summary.contains("Top consumers in the last hour: "));
    }
    assert!(describe_core_budget(b"{}").is_none());
}

// A low fake budget names the poller that recorded the most calls this hour.
// trace:BUG-2735 | ai:claude
#[test]
fn bug2735_doctor_budget_names_top_consumers() {
    let log = crate::forge_calls::log_path().unwrap();
    let now = chrono::Utc::now().timestamp();
    for at in [now - 30, now - 20, now - 10, now - 7200] {
        crate::forge_calls::append(&log, at, "bug2735-poller").unwrap();
    }
    let fake = serde_json::json!({"resources":{"core":{"remaining":12,"limit":5000,"reset":3600}}});
    let (summary, low) = describe_core_budget(fake.to_string().as_bytes()).unwrap();
    assert!(low, "{summary}");
    assert!(summary.contains("12/5000 remaining"), "{summary}");
    assert!(summary.contains("bug2735-poller 3"), "{summary}");
}

/// [`resolve_forge_kind`]'s answer for a read-only report: a stale pure-git
/// config still resolves to the origin forge, but the config is not repaired.
// trace:STORY-2824 | ai:claude
pub(crate) fn peek_forge_kind(project_root: &Path) -> ForgeKind {
    let detected = || {
        origin_url(project_root)
            .map(|u| detect_forge_kind(&u))
            .filter(|k| *k != ForgeKind::None)
    };
    match read_forge_config(project_root) {
        Some(ForgeKind::None) => detected().unwrap_or(ForgeKind::None),
        Some(k) => k,
        None => detected().unwrap_or(ForgeKind::None),
    }
}

/// Resolve the forge for operations that must create a real forge change.
///
/// A stale `[forge] provider = "pure-git"` can be inherited into a worktree
/// before the target repo's GitHub/GitLab `origin` is present. Auto-open must
/// recover from that by resolving against the target repository's current
/// origin host before accepting forge-less mode.
// trace:BUG-896 | ai:codex
pub fn resolve_open_change_forge_kind(project_root: &Path) -> ForgeKind {
    if let Some(detected) = origin_url(project_root)
        .map(|u| detect_forge_kind(&u))
        .filter(|k| *k != ForgeKind::None)
    {
        return detected;
    }
    read_forge_config(project_root).unwrap_or(ForgeKind::None)
}

/// The `[forge]` config block to scaffold at `aida init`, with the provider
/// auto-detected from `origin`'s host. Written so a GitLab-origin project is
/// GitLab-aware out of the box and an unknown remote degrades to pure-git —
/// the operator never has to "point" AIDA at a forge. trace:EPIC-35 | ai:claude
pub fn init_forge_config_section(project_root: &Path) -> String {
    let kind = origin_url(project_root)
        .map(|u| detect_forge_kind(&u))
        .unwrap_or(ForgeKind::None);
    format!(
        "\n# trace:EPIC-35 | ai:claude\n\
         # Which forge backs the PR/MR + CI lifecycle. Auto-detected from the\n\
         # origin host at init: github.com -> github, gitlab.* -> gitlab,\n\
         # otherwise pure-git (works direct-to-default-branch; merge = git\n\
         # ancestry + (SPEC-ID)-trailer auto-complete, no forge needed).\n\
         [forge]\n\
         provider = {}\n",
        // trace:BUG-1650 | ai:claude
        aida_core::toml_quote::toml_string(kind.config_token())
    )
}

/// STORY-511: a one-line, human-facing summary of which forge `aida init`
/// auto-detected from `origin`, for printing in the init success output so
/// the operator *sees* the inference rather than having to read
/// `.aida/config.toml`. EPIC-35 slice-5 init-UX polish. Returns the forge
/// kind alongside the message so the caller can tailor follow-up hints
/// (e.g. naming the right CLI to install). trace:STORY-511 | ai:claude
pub fn init_forge_detection_message(project_root: &Path) -> (ForgeKind, String) {
    let url = origin_url(project_root);
    let kind = url
        .as_deref()
        .map(detect_forge_kind)
        .unwrap_or(ForgeKind::None);
    let msg = match kind {
        ForgeKind::GitHub => {
            "Detected forge: GitHub (origin host) — PR + CI lifecycle via `gh`.".to_string()
        }
        ForgeKind::GitLab => {
            "Detected forge: GitLab (origin host) — MR + CI lifecycle via `glab` (install: \
             https://gitlab.com/gitlab-org/cli)."
                .to_string()
        }
        ForgeKind::None if url.is_some() => {
            "Detected forge: none (origin host is neither GitHub nor GitLab) — running pure-git: \
             merge = git ancestry + (SPEC-ID)-trailer auto-complete, no forge CLI needed."
                .to_string()
        }
        ForgeKind::None => "Detected forge: none (no `origin` remote yet) — running pure-git. Set \
             `[forge] provider` in .aida/config.toml or add an origin to enable PR/MR drains."
            .to_string(),
    };
    (kind, msg)
}

/// The forge provider for a project (config → detect → pure-git).
pub fn forge_for(project_root: &Path) -> Box<dyn Forge> {
    forge_for_kind(project_root, resolve_forge_kind(project_root))
}

/// Build a forge provider from a forge kind resolved by the caller.
///
/// Auto-complete resolves the lifecycle forge once from the target project root
/// and threads that value through each phase so config/cwd drift cannot make one
/// phase pure-git while another phase opens a GitHub PR.
// trace:BUG-1037 | ai:codex
pub fn forge_for_kind(project_root: &Path, kind: ForgeKind) -> Box<dyn Forge> {
    match kind {
        ForgeKind::GitHub => Box::new(GitHubForge::new(project_root)),
        ForgeKind::GitLab => Box::new(GitLabForge::new(project_root)),
        ForgeKind::None => Box::new(PureGitForge::new(project_root)),
    }
}

/// Read CI state and its covered head in one provider response. This is used
/// by `--from-pr` reconciliation, where a bare green bit is insufficient: the
/// reviewer must know that the terminal result covers the current PR/MR head.
// trace:BUG-1819 | ai:codex
pub(crate) fn ci_probe_evidence_for_branch(
    project_root: &Path,
    kind: ForgeKind,
    branch: &str,
) -> CiProbeEvidence {
    match kind {
        ForgeKind::GitHub => GitHubForge::new(project_root).ci_probe_evidence(branch),
        ForgeKind::GitLab => GitLabForge::new(project_root).ci_probe_evidence(branch),
        ForgeKind::None => CiProbeEvidence {
            probe: CiProbeResult::NoSignal("no forge CI (pure-git)".to_string()),
            head_sha: None,
        },
    }
}

/// TASK-1421: an injectable forge constructor. The orchestrator driver holds an
/// optional one so a test can hand it a fake forge whose calls it observes; when
/// unset (every production path) the driver falls back to [`forge_for_kind`].
/// Deliberately a plain value on the driver, not an env var or global switch,
/// so no production build carries a way to swap the forge out.
// trace:TASK-1421 | ai:claude
pub type ForgeFactory = std::sync::Arc<dyn Fn(&Path, ForgeKind) -> Box<dyn Forge> + Send + Sync>;

/// The forge provider for opening a real PR/MR/change request.
pub fn forge_for_open_change(project_root: &Path) -> Box<dyn Forge> {
    forge_for_kind(project_root, resolve_open_change_forge_kind(project_root))
}

pub(crate) fn forge_for_landing_health(root: &Path) -> Box<dyn Forge + Sync> {
    match resolve_open_change_forge_kind(root) {
        ForgeKind::GitHub => Box::new(GitHubForge {
            landing_cache: Some(LandingReadCache::default()),
            ..GitHubForge::new(root)
        }),
        ForgeKind::GitLab => Box::new(GitLabForge::new(root)),
        ForgeKind::None => Box::new(PureGitForge::new(root)),
    }
}

// ─────────────────────────── GitHub provider ───────────────────────────

/// GitHub provider — shells out to `gh`, preserving the exact behavior of the
/// pre-EPIC-35 call sites.
/// BUG-1774: the spec keys a merge chokepoint weighs beside `PR-<id>` — the
/// ids the change's branch and title name. These are the same recovery
/// surfaces SPEC-410 squash subjects are derived from, so the gate sees the
/// spec-keyed verdict artifact even when the PR-keyed one was never written.
///
/// BUG-HOME-048: the ids pass the change's trailer coverage, so the
/// chokepoint never weighs a verdict under a foreign bare id.
// trace:BUG-1774 | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-048 | ai:claude
pub(crate) fn corpus_gate_spec_hints(project_root: &Path, c: &ChangeRef) -> Vec<String> {
    // BUG-2702: the branch by convention only. trace:BUG-2702 | ai:claude
    let ids = crate::pr_ship::extract_pr_spec_ids(&c.branch, c.title.as_deref().unwrap_or(""));
    crate::gate::trailer_coverage::covered_gate_ids(project_root, &c.branch, Some(c.id), ids)
}

/// BUG-1774: the live head a provider's merge gate judges the corpus at when
/// no `match_head` pin constrains the merge. `None` — unreadable — fails the
/// gate closed once verdict artifacts exist.
// trace:BUG-1774 | ai:claude
fn merge_gate_live_head(forge: &dyn Forge, c: &ChangeRef) -> Option<String> {
    forge
        .change_status(c)
        .ok()
        .map(|s| s.head_sha.trim().to_string())
        .filter(|s| !s.is_empty())
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:codex
/// Unlike the informational trait accessor, authorization cannot turn a failed
/// required-check read into an empty list.
pub(crate) fn github_required_checks(root: &Path, change: &ChangeRef) -> Result<Vec<String>> {
    // The verified train proof reads this again before each merge attempt.
    // An earlier successful checkpoint cannot cover this nested call.
    // trace:STORY-2401 | ai:codex
    crate::pr_train::before_train_forge_call("GitHub required checks")?;
    let out = Command::new("gh")
        .current_dir(root)
        .args([
            "pr",
            "checks",
            &change.id.to_string(),
            "--required",
            "--json",
            "name,bucket,workflow,link",
        ])
        // trace:TASK-4013 | ai:claude
        .output_at_launch(crate::forge_calls::record)?;
    required_checks_from_output(
        out.status.success(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
}

/// Classify `gh pr checks --required` output. A repository without required
/// status checks makes gh exit non-zero with its literal "no required checks
/// reported" answer: that is a positive empty policy, not a failed read, and
/// the exact-tip judgment still requires every reported check to pass. Any
/// other non-zero exit stays a failed read (fail closed).
// trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:claude
pub(crate) fn required_checks_from_output(
    success: bool,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<String>> {
    if !success {
        // prose-ok: matches gh's literal 'no required checks reported' answer
        anyhow::ensure!(
            stderr
                .to_ascii_lowercase()
                .contains("no required checks reported"),
            "train required-check read failed"
        );
        return Ok(Vec::new());
    }
    let rows =
        crate::ci_gate::parse_check_rows(stdout).context("cannot read train required checks")?;
    Ok(rows.into_iter().map(|r| r.name).collect())
}

/// Ceiling on one `gh` write fed on stdin (a review comment), when no tighter
/// forge deadline is in scope. trace:STORY-3120 | ai:claude
const GH_POST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub struct GitHubForge {
    metadata_repo: Option<String>,
    review_origin: Option<String>,
    landing_cache: Option<LandingReadCache>,
    project_root: PathBuf,
}

// trace:BUG-2836 | ai:codex
#[derive(Default)]
struct LandingReadCache {
    cli: std::sync::OnceLock<Option<PathBuf>>,
    responses: std::sync::Mutex<std::collections::BTreeMap<String, std::process::Output>>,
}

impl GitHubForge {
    fn merge_checked(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
        mut train: Option<&mut crate::pr_train::VerifiedTrainMerge<'_>>,
        mut guard: Option<&mut dyn FnMut() -> Result<()>>,
    ) -> Result<MergeResult> {
        // STORY-516: route the pre-EPIC-35 `aida pr ship` / orchestrator merge
        // through here without changing behaviour. Two things the inline call
        // site did that this must preserve:
        //   1. argv shape — the squash path reuses the SPEC-410-pinned
        //      `pr_ship::merge_args` so the argv stays byte-identical (and there
        //      is one source of truth). Non-squash methods build argv inline.
        //   2. transient-blip resilience — wrap the `gh` call in network_retry
        //      so a momentary GH-API blip retries instead of aborting (BUG-286).
        //      Retry events go to the caller-supplied `sink` (StderrSink for
        //      pr ship; DualSink for the orchestrator).
        // On a non-zero exit we return Err carrying gh's stderr (the merge_change
        // contract), so the caller keeps its activity-log + recovery-hint + bail.
        // trace:STORY-516 trace:BUG-286 | ai:claude
        //
        // BUG-1167: the substrate merge-hold chokepoint. EVERY AIDA merge —
        // `aida pr merge`, the drain's wave/orchestrator phase, an integrator
        // sweep — funnels through here, so a single fail-closed check refuses a
        // supervised PR that any of them (or a stale-binary concurrent merger)
        // would otherwise race the client-side hold to merge. The marker is
        // cleared only by an explicit human/advisor review (`aida merge-hold
        // clear <pr>`). A drain-mode PR is never marked, so its auto-merge is
        // untouched. trace:BUG-1167 | ai:claude
        if let Some(reason) = crate::gate::merge_hold_core::read_hold(&self.project_root, c.id) {
            return Err(MergeHoldRefusal::new(c.id, &reason).into());
        }
        // BUG-1774: the corpus half of the chokepoint — a blocking verdict
        // holds the merge whatever producer wrote the artifact, marker or no
        // marker. The head is resolved lazily (a PR with no verdict artifacts
        // pays no forge read): a pinned merge can only land `match_head`, so
        // that IS the head the corpus is judged at; otherwise the live head.
        // trace:BUG-1774 | ai:claude
        if train.is_none() {
            crate::gate::merge_hold_core::enforce_corpus_gate_before_merge(
                &self.project_root,
                c.id,
                &corpus_gate_spec_hints(&self.project_root, c),
                // TASK-1968: a clean-merge carry-over is proven against the PR's
                // base. trace:TASK-1968 | ai:claude
                Some(c.base.as_str()),
                || {
                    opts.match_head
                        .clone()
                        .or_else(|| merge_gate_live_head(self, c))
                },
            )?;
        }
        let args: Vec<String> = github_merge_argv(c.id, opts);
        let cfg = crate::network_retry::RetryConfig::load(&self.project_root);
        let project_root = self.project_root.clone();
        // Retry sleeps are neither local gate work nor GitHub transport time.
        // trace:BUG-2584 | ai:codex
        let _retry = train
            .as_ref()
            .map(|_| crate::pr_train::timing::phase("merge retry overhead"));
        let out = crate::network_retry::retry_output(
            &format!("gh pr merge {}", c.id),
            &cfg,
            sink,
            None,
            || {
                let _gate = train
                    .as_ref()
                    .map(|_| crate::pr_train::timing::phase("final gate re-check"));
                // trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:codex
                if let Some(context) = train.as_deref_mut() {
                    if let Some(reason) =
                        crate::gate::merge_hold_core::read_hold(&self.project_root, c.id)
                    {
                        return Err(std::io::Error::other(MergeHoldRefusal::new(c.id, &reason)));
                    }
                    context
                        .enforce(self, &self.project_root, c, opts)
                        .map_err(std::io::Error::other)?;
                }
                // The caller's per-attempt guard (the merge boundary's landing
                // recheck), before every attempt. trace:STORY-2903 | ai:claude
                if let Some(guard) = guard.as_deref_mut() {
                    guard().map_err(std::io::Error::other)?;
                }
                crate::pr_train::before_train_forge_call("GitHub merge attempt")
                    .map_err(std::io::Error::other)?;
                if let Some(context) = train.as_deref() {
                    context
                        .check_at_transport(self)
                        .map_err(std::io::Error::other)?;
                }
                let mut cmd = Command::new("gh");
                cmd.current_dir(&project_root)
                    .args(args.iter().map(String::as_str));
                let _phase = train
                    .as_ref()
                    .map(|_| crate::pr_train::timing::phase("forge merge call"));
                // Every refusal is behind us. A failed spawn also counts as a
                // possible merge, so recovery checks it. trace:STORY-3181 | ai:codex
                if let Some(context) = train.as_deref_mut() {
                    context.record_merge_launch();
                }
                // One record per real attempt. trace:TASK-4013 | ai:claude
                cmd.output_at_launch(crate::forge_calls::record)
            },
        )
        .context("could not invoke `gh pr merge`")?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr merge failed for #{}: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(MergeResult {
            merged: true,
            sha: None,
            method: opts.method,
        })
    }

    // trace:TASK-3862 | ai:codex
    pub(crate) fn for_review(root: &Path) -> Result<Self> {
        let origin = origin_url(root).context("refusing to call `gh` unpinned: this project has no `origin` remote to name the forge repo")?;
        let pin = crate::merge_hold::PinnedRepo::from_origin(ForgeKind::GitHub, &origin)
            .with_context(|| format!("refusing to call `gh` unpinned: could not resolve an owner/repo from origin `{origin}`"))?;
        // Pin the public host too, so gh cannot select a different server.
        // trace:BUG-2829 | ai:codex
        let repo = if pin.host_is_alias() {
            pin.path
        } else {
            format!("{}/{}", pin.host, pin.path)
        };
        Ok(Self {
            metadata_repo: Some(repo),
            review_origin: Some(origin),
            ..Self::new(root)
        })
    }

    // trace:STORY-4170 | ai:codex
    pub(crate) fn for_publication(root: &Path) -> Result<Self> {
        let forge = Self::for_review(root)?;
        forge.api_repo()?;
        Ok(forge)
    }

    pub fn new(project_root: &Path) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            metadata_repo: None,
            review_origin: None,
            landing_cache: None,
        }
    }

    /// The pinned host and literal `owner/repo`. It refuses, before any gh
    /// call, a missing pin, a hostless (SSH-alias) one and any other shape,
    /// as gh would fill in a host or `{repo}` itself.
    // trace:STORY-4170 | ai:claude
    fn api_repo(&self) -> Result<(&str, &str)> {
        let pin = (self.metadata_repo.as_deref())
            .context("no pinned pull request repository; refusing to guess one")?;
        // trace:STORY-4170 | ai:codex
        const REMEDY: &str = "set origin to the https URL of the repository";
        static ORIGIN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"\A(?:https://(?:(?:[A-Za-z0-9._~!$&'()*+,;=:-]|%[0-9A-Fa-f]{2})*@)?",
                r"([A-Za-z0-9.-]+)/|git@github\.com:|ssh://git@github\.com/)(.+)\z"
            ))
            .unwrap()
        });
        let origin = self.review_origin.as_deref().context(REMEDY)?;
        let raw = ORIGIN.captures(origin).context(REMEDY)?;
        let raw_host = raw.get(1).map_or("github.com", |host| host.as_str());
        let raw_path = raw[2].strip_suffix(".git").unwrap_or(&raw[2]);
        let ok = |s: &str| {
            !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        match pin.split('/').collect::<Vec<_>>()[..] {
            [host, owner, repo] if host.contains('.') && ok(owner) && ok(repo) => {
                let path = &pin[host.len() + 1..];
                anyhow::ensure!(
                    host.eq_ignore_ascii_case(raw_host) && path == raw_path,
                    "{REMEDY}"
                );
                Ok((host, path))
            }
            _ => anyhow::bail!("`{pin}` is not host/owner/repo; {REMEDY}"),
        }
    }

    fn gh_binary(&self) -> Option<PathBuf> {
        let resolve = || crate::resolve_forge_cli(ForgeKind::GitHub);
        match &self.landing_cache {
            Some(cache) => cache.cli.get_or_init(resolve).clone(),
            None => resolve(),
        }
    }

    // trace:STORY-2849 | ai:codex
    fn landing_gh(&self, args: &[&str]) -> Result<std::process::Output> {
        crate::pr_train::before_train_forge_call("read landing health")?;
        let key = args[args.len() - 1];
        let cache = self.landing_cache.as_ref().filter(|_| {
            args[0] == "api" && (key.contains("/commits/") || key.contains("/contents/"))
        });
        if let Some(out) = cache.and_then(|cache| cache.responses.lock().unwrap().get(key).cloned())
        {
            return Ok(out);
        }
        let gh = self.gh_binary().context("GitHub CLI unavailable")?;
        let mut command = Command::new(gh);
        command.current_dir(&self.project_root).args(args);
        let timeout =
            crate::forge_lookup::remaining_call_budget(std::time::Duration::from_secs(10))?;
        let out = crate::command_output_with_timeout(command, timeout)
            .context("landing health forge read failed or timed out")?;
        if let Some(cache) = cache.filter(|_| out.status.success()) {
            cache
                .responses
                .lock()
                .unwrap()
                .insert(key.into(), out.clone());
        }
        Ok(out)
    }

    fn landing_required_checks(&self, change: &ChangeRef) -> Result<Vec<String>> {
        let required_out = self.landing_gh(&[
            "pr",
            "checks",
            &change.id.to_string(),
            "--required",
            "--json",
            "name",
        ])?;
        anyhow::ensure!(
            matches!(required_out.status.code(), Some(0 | 1 | 8)),
            "gh pr checks --required failed: {}",
            String::from_utf8_lossy(&required_out.stderr)
        );
        crate::landing_health::required_names(&String::from_utf8_lossy(&required_out.stdout))
    }

    // trace:BUG-2692 | ai:codex
    pub(crate) fn landing_run_metadata(&self, repo: &str, run: u64) -> Result<serde_json::Value> {
        let out = self.landing_gh(&["api", &format!("repos/{repo}/actions/runs/{run}")])?;
        anyhow::ensure!(out.status.success(), "workflow metadata unavailable");
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn landing_run_path(&self, run: &str) -> Result<String> {
        let out = self.landing_gh(&[
            "api",
            &format!("repos/{{owner}}/{{repo}}/actions/runs/{run}"),
        ])?;
        anyhow::ensure!(out.status.success(), "workflow metadata unavailable");
        let meta: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        let path = meta["path"].as_str().context("workflow path missing")?;
        let path = path.split('@').next().unwrap_or_default();
        anyhow::ensure!(
            path.starts_with(".github/workflows/") && !path.contains("..") && !path.contains(':'),
            "invalid workflow path"
        );
        Ok(path.into())
    }

    fn landing_run_jobs(&self, run: &str) -> Result<Vec<serde_json::Value>> {
        let out = self.landing_gh(&[
            "api",
            "--paginate",
            "--slurp",
            &format!("repos/{{owner}}/{{repo}}/actions/runs/{run}/jobs?per_page=100"),
        ])?;
        anyhow::ensure!(out.status.success(), "workflow jobs unavailable");
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn gh(&self, args: &[&str]) -> Result<std::process::Output> {
        // trace:STORY-2401 | ai:codex
        crate::pr_train::before_train_forge_call("GitHub command")?;
        let gh = self.gh_binary().ok_or_else(|| {
            anyhow::anyhow!("could not invoke `gh` — is the GitHub CLI installed?")
        })?;
        let mut cmd = Command::new(&gh);
        cmd.env_remove("CLICOLOR_FORCE").env_remove("GH_FORCE_TTY");
        cmd.current_dir(&self.project_root).args(args);
        crate::forge_lookup::deadline_output(cmd, Command::output_retrying_etxtbsy)
            .context("could not invoke `gh` — is the GitHub CLI installed?")
    }

    /// [`Self::gh`] with `input` as its stdin, read from an unlinked temp
    /// file so no writer can block. It runs under the scoped forge deadline,
    /// capped at [`GH_POST_TIMEOUT`], with its process group killed at the
    /// bound: a hung `gh` never blocks the caller.
    // trace:STORY-3120 | ai:claude
    fn gh_stdin(&self, args: &[&str], input: &str) -> Result<std::process::Output> {
        use crate::bounded_process::BoundedCommandOutput as Bounded;
        let (cmd, timeout) = self.gh_stdin_cmd(args, input)?;
        let gh = PathBuf::from(cmd.get_program());
        // The spawn errno (ENOENT, EACCES) stays in the error chain.
        let run = crate::bounded_process::command_output_with_timeout_io(cmd, timeout)
            .with_context(|| format!("could not invoke `gh` at {}", gh.display()))?;
        match run {
            Bounded::Completed(out) => Ok(out),
            Bounded::TimedOut => {
                anyhow::bail!("`gh` timed out after {:.1}s", timeout.as_secs_f32())
            }
            Bounded::SpawnFailed => {
                anyhow::bail!("could not invoke `gh` — is the GitHub CLI installed?")
            }
        }
    }

    /// The `gh` command [`Self::gh_stdin`] runs; an error means it never started.
    // trace:STORY-4170 | ai:claude
    fn gh_stdin_cmd(&self, args: &[&str], input: &str) -> Result<(Command, std::time::Duration)> {
        use std::io::{Seek, Write};
        crate::pr_train::before_train_forge_call("GitHub command")?;
        let gh = crate::resolve_forge_cli(ForgeKind::GitHub).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `gh` — is the GitHub CLI installed?")
        })?;
        let mut body = tempfile::tempfile().context("stage `gh` stdin")?;
        body.write_all(input.as_bytes())
            .and_then(|()| body.rewind())
            .context("stage `gh` stdin")?;
        let timeout = crate::forge_lookup::remaining_call_budget(GH_POST_TIMEOUT)
            .context("forge deadline expired before `gh` ran")?;
        let mut cmd = Command::new(&gh);
        cmd.env_remove("CLICOLOR_FORCE").env_remove("GH_FORCE_TTY");
        cmd.current_dir(&self.project_root).args(args).stdin(body);
        Ok((cmd, timeout))
    }

    // trace:BUG-2492 | ai:codex — retain hold labels for coarse pending classification.
    fn ci_probe_evidence(&self, branch: &str) -> CiProbeEvidence {
        let out = self.gh(&[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "number,headRefOid,statusCheckRollup,labels",
            "--limit",
            "1",
        ]);
        let (probe, head_sha) = match out {
            Ok(out) if out.status.success() => {
                let body = String::from_utf8_lossy(&out.stdout);
                let head = github_ci_head_from_json(&body);
                (
                    ci_probe_result_from_ci_probe(crate::parse_ci_probe(&body)),
                    head,
                )
            }
            Ok(out) => (
                CiProbeResult::NoSignal(format!(
                    "gh pr list failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )),
                None,
            ),
            Err(error) => (CiProbeResult::NoSignal(format!("{error:#}")), None),
        };
        CiProbeEvidence { probe, head_sha }
    }
}

// Resolve a repository-qualified route for interactive GitHub watchers.
fn watcher_repo(root: &Path, gh: &Path) -> Option<String> {
    if let Ok(repo) = aida_core::exec_context::Environment::capture().var("GH_REPO") {
        if !repo.is_empty() {
            return Some(repo.to_owned());
        }
    }
    // Let gh select its base repository and print its URL. With several
    // remotes and no default set, gh's resolution may issue a GraphQL
    // repo-network query; that does not draw on the core REST budget.
    // trace:BUG-2735 | ai:claude
    let mut cmd = Command::new(gh);
    cmd.current_dir(root).args(["browse", "--no-browser"]);
    let out = crate::forge_lookup::deadline_output(cmd, Command::output_retrying_etxtbsy).ok()?;
    let url = std::str::from_utf8(&out.stdout)
        .ok()?
        .trim()
        .strip_prefix("https://")?;
    out.status.success().then(|| url.to_owned())
}

pub(crate) fn watcher_command(root: &Path) -> Option<impl Fn() -> Command + '_> {
    let (gh, repo) =
        crate::forge_lookup::with_forge_lookup_deadline(std::time::Duration::from_secs(5), || {
            let gh = crate::resolve_gh_binary()?;
            let repo = watcher_repo(root, gh.as_ref())?;
            Some((gh, repo))
        })?;
    Some(move || {
        let mut command = Command::new(&gh);
        command.current_dir(root);
        if let [host, _, _] = repo.split('/').collect::<Vec<_>>().as_slice() {
            command.env("GH_HOST", host);
        }
        command.env("GH_REPO", &repo);
        command
    })
}

/// gh caches the authenticated GET across processes for one minute. A missing
/// budget observation preserves the poller's existing forge error handling.
/// Apply only at watcher boundaries so a train can still read exact-head CI.
// trace:BUG-2735 | ai:codex
pub(crate) fn watcher_backoff(
    root: &Path,
    kind: ForgeKind,
    pinned: Option<&crate::review_watch::forge::Repository>,
) -> Option<String> {
    watcher_api_backoff(root, kind, || {
        if let Some(repo) = pinned {
            let mut command = Command::new("gh"); // Repository::discover uses PATH directly.
            repo.pin_command(&mut command);
            Some(command)
        } else {
            Some(watcher_command(root)?())
        }
    })
}

pub(crate) fn main_watch_backoff(root: &Path, kind: ForgeKind) -> Option<String> {
    // Main watch uses gh api on the configured API host.
    watcher_api_backoff(root, kind, || crate::resolve_gh_binary().map(Command::new))
}

// trace:TASK-4350 | ai:codex
pub(crate) fn report_core_budget(root: &Path, kind: ForgeKind) -> Result<Option<(u64, u64)>> {
    if kind != ForgeKind::GitHub {
        return Ok(None);
    }
    crate::forge_lookup::with_forge_lookup_deadline(std::time::Duration::from_secs(5), || {
        let unknown = "GitHub core budget unknown (remaining and limit unavailable)";
        let mut command = forge_read_command(&crate::resolve_gh_binary().context(unknown)?);
        command
            .current_dir(root)
            .args(["api", "rate_limit"])
            .stdin(std::process::Stdio::null());
        let timeout = crate::forge_lookup::remaining_call_budget(std::time::Duration::MAX)
            .context(unknown)?;
        const CAP: u64 = 65_536;
        let crate::BoundedCommandOutput::Completed(out) =
            crate::command_output_with_timeout_capped(command, timeout, CAP)
        else {
            anyhow::bail!("{unknown}");
        };
        anyhow::ensure!(
            out.status.success()
                && out.stdout.len() as u64 <= CAP
                && out.stderr.len() as u64 <= CAP,
            "{unknown}"
        );
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).context(unknown)?;
        let core = &value["resources"]["core"];
        let remaining = core["remaining"].as_u64().context(unknown)?;
        let limit = core["limit"].as_u64().context(unknown)?;
        Ok(Some((remaining, limit)))
    })
}

pub(crate) fn watcher_api_backoff(
    root: &Path,
    kind: ForgeKind,
    prepare: impl FnOnce() -> Option<Command>,
) -> Option<String> {
    let value = watcher_budget(root, kind, prepare)?;
    low_budget(&value, "core")
}

// Only review discovery spends GraphQL here. trace:BUG-3162 | ai:codex
pub(crate) fn review_watch_backoff(
    root: &Path,
    kind: ForgeKind,
    repo: &crate::review_watch::forge::Repository,
) -> Option<String> {
    let value = watcher_budget(root, kind, || {
        let mut command = Command::new("gh");
        repo.pin_command(&mut command);
        Some(command)
    })?;
    low_budget(&value, "core").or_else(|| low_budget(&value, "graphql"))
}

fn watcher_budget(
    root: &Path,
    kind: ForgeKind,
    prepare: impl FnOnce() -> Option<Command>,
) -> Option<serde_json::Value> {
    use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
    if kind != ForgeKind::GitHub {
        return None;
    }
    let out =
        crate::forge_lookup::with_forge_lookup_deadline(std::time::Duration::from_secs(5), || {
            let mut command = prepare()?;
            command
                .current_dir(root)
                .args(["api", "rate_limit", "--cache", "60s"])
                .stdin(std::process::Stdio::null());
            let remaining = crate::forge_lookup::forge_lookup_deadline()?
                .checked_duration_since(std::time::Instant::now())?;
            match command_output_with_timeout_capped(command, remaining, 65536) {
                BoundedCommandOutput::Completed(out) => Some(out),
                _ => None,
            }
        })?;
    crate::review_watch::forge::rate_refusal(&out);
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn low_budget(value: &serde_json::Value, resource: &str) -> Option<String> {
    let budget = value.get("resources")?.get(resource)?;
    let limit = budget.get("limit")?.as_u64()?;
    let remaining = budget.get("remaining")?.as_u64()?;
    (u128::from(remaining) * 5 < u128::from(limit)).then(|| format!(
        "backing off: GitHub {resource} budget {remaining}/{limit} remaining (below 20%); reserving requests for train CI"
    ))
}

// trace:BUG-2690 | ai:codex
fn landing_github_call(
    root: &Path,
    repo: &crate::review_watch::forge::Repository,
    args: &[&str],
) -> Result<std::process::Output> {
    use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
    const CAP: u64 = 4 * 1024 * 1024;
    let mut command = Command::new("gh");
    command
        .args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null());
    repo.pin_command(&mut command);
    let timeout = crate::forge_lookup::remaining_call_budget(std::time::Duration::from_secs(10))?;
    match command_output_with_timeout_capped(command, timeout, CAP) {
        BoundedCommandOutput::Completed(out)
            if out.stdout.len() as u64 <= CAP && out.stderr.len() as u64 <= CAP =>
        {
            Ok(out)
        }
        _ => anyhow::bail!("GitHub request timed out, exceeded its output limit or could not run"),
    }
}

// trace:BUG-2711 | ai:codex
pub(crate) fn landing_ci_args<'a>(
    root: &Path,
    repo: &crate::review_watch::forge::Repository,
    path: &'a str,
) -> Vec<&'a str> {
    const FLAG: &str = "--allow-escape-sequences";
    static SUPPORTS_FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *SUPPORTS_FLAG.get_or_init(|| {
        landing_github_call(root, repo, &["api", "--help"]).is_ok_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .any(|word| word.split(['[', '=']).next() == Some(FLAG))
        })
    }) {
        vec!["api", FLAG, path]
    } else {
        vec!["api", path]
    }
}

pub(crate) fn landing_ci_api(
    root: &Path,
    repo: &crate::review_watch::forge::Repository,
    path: &str,
) -> Result<Vec<u8>> {
    let out = landing_github_call(root, repo, &landing_ci_args(root, repo, path))
        .with_context(|| format!("reading {path}"))?;
    crate::review_watch::forge::rate_refusal(&out); // trace:BUG-3162 | ai:codex
    anyhow::ensure!(
        out.status.success(),
        "GitHub CI evidence unavailable at {path}"
    );
    Ok(out.stdout)
}

pub(crate) fn landing_update_branch(
    root: &Path,
    repo: &crate::review_watch::forge::Repository,
    id: u64,
    head: &str,
    branch: &str,
    base: &str,
) -> Result<()> {
    let slug = repo
        .github_slug()
        .context("update-branch requires GitHub")?;
    let (_, project) = slug.split_once('/').context("GitHub project is unknown")?;
    let path = format!("repos/{project}/pulls/{id}");
    let live: serde_json::Value = serde_json::from_slice(&landing_ci_api(root, repo, &path)?)?;
    validate_landing_update_target(&live, head, branch, base)?;
    crate::pr_head_guard::check(root, &format!("PR-{id}"), id, head)?;
    let argv = github_update_branch_for_repo(project, id, head);
    let argv: Vec<_> = argv.iter().map(String::as_str).collect();
    let out = landing_github_call(root, repo, &argv)?;
    anyhow::ensure!(
        out.status.success(),
        "GitHub could not update PR #{id}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn validate_landing_update_target(
    live: &serde_json::Value,
    head: &str,
    branch: &str,
    base: &str,
) -> Result<()> {
    anyhow::ensure!(
        live["state"] == "open"
            && live["draft"] == false
            && live["head"]["sha"] == head
            && live["head"]["ref"] == branch
            && live["base"]["ref"] == base,
        "the open PR's head or target changed since the landing pass"
    );
    let labels = live["labels"].as_array().context("PR labels are unknown")?;
    for label in labels {
        anyhow::ensure!(
            label["name"].as_str().context("PR label name is unknown")?
                != crate::merge_hold::HOLD_LABEL,
            "the change is held"
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn bug_2690_branch_update_refuses_moved_heads_targets_and_unreadable_holds() {
    let mut live = serde_json::json!({
        "state": "open", "draft": false,
        "head": {"sha": "abc", "ref": "feature"},
        "base": {"ref": "main"},
        "labels": [],
    });
    assert!(validate_landing_update_target(&live, "abc", "feature", "main").is_ok());
    assert!(validate_landing_update_target(&live, "def", "feature", "main").is_err());
    assert!(validate_landing_update_target(&live, "abc", "feature", "integration").is_err());
    live["labels"] = serde_json::json!([{"name": crate::merge_hold::HOLD_LABEL}]);
    assert!(validate_landing_update_target(&live, "abc", "feature", "main").is_err());
    live["labels"] = serde_json::Value::Null;
    assert!(validate_landing_update_target(&live, "abc", "feature", "main").is_err());
}

/// Every open GitHub change with its title, labels and check rollup, in one
/// bounded read. `pin` fixes the host and clears inherited routing, as the
/// caller's pinned discovery does. This is a plain read for the landing
/// reconciler's pass: it is not a train forge call.
// trace:STORY-2768 | ai:claude
pub(crate) fn github_open_changes_detailed(
    root: &Path,
    slug: &str,
    pin: &dyn Fn(&mut Command),
) -> Result<Vec<serde_json::Value>> {
    let mut command = Command::new("gh");
    command
        .args([
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            "1000",
            "--repo",
            slug,
            "--json",
            // `mergeable` names conflicts for landing-drought. trace:STORY-3131 | ai:claude
            // `isCrossRepository` marks forks for stalled-reviews. trace:BUG-2923 | ai:claude
            "number,title,headRefOid,headRefName,baseRefName,isCrossRepository,isDraft,labels,mergeable,statusCheckRollup,updatedAt",
        ])
        .current_dir(root)
        .stdin(std::process::Stdio::null());
    pin(&mut command);
    let timeout = crate::forge_lookup::remaining_call_budget(std::time::Duration::from_secs(60))?;
    let out = crate::command_output_with_timeout(command, timeout)
        .context("the forge listing of open changes failed to run or timed out")?;
    anyhow::ensure!(
        out.status.success(),
        "the forge listing of open changes failed: {}",
        String::from_utf8_lossy(&out.stderr)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    );
    serde_json::from_slice(&out.stdout).context("invalid forge listing")
}

impl GitHubForge {
    // trace:BUG-3162 | ai:codex
    fn read_metadata(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeMetadata> {
        // One superset read for every scalar caller (reconcile's `state`, the
        // reviewer pre-flight's refs/draft/cross-repo, credit's `title`).
        // Resolved via `resolve_gh_binary` (BUG-74/79 PATH-walk + test
        // override) and retry-wrapped (BUG-286) to match the call sites this
        // consolidates.
        let gh = crate::resolve_gh_binary().ok_or_else(|| {
            anyhow::anyhow!("`gh` not on PATH — install from https://cli.github.com/")
        })?;
        let id_str = id.to_string();
        let cfg = crate::network_retry::RetryConfig::load(&self.project_root);
        let label = format!("gh pr view {id} --json metadata");
        let project_root = self.project_root.clone();
        // A scoped read deadline (`train --check --timeout`, whose approval
        // gate reads the base through here) bounds every attempt and the
        // backoff between them. trace:TASK-3792 | ai:claude
        let out = crate::network_retry::retry_output(
            &label,
            &cfg,
            sink,
            crate::forge_lookup::forge_lookup_deadline(),
            || {
                // The final verified-train gate also uses this legacy reader.
                // Checkpoint every attempt, including retries after transport errors.
                // trace:STORY-2401 | ai:codex
                crate::pr_train::before_train_forge_call("GitHub metadata attempt")
                    .map_err(std::io::Error::other)?;
                let mut c = Command::new(&gh);
                c.current_dir(&project_root).args([
                    "pr",
                    "view",
                    &id_str,
                    "--json",
                    "state,title,author,mergedAt,baseRefName,headRefName,headRefOid,isCrossRepository,headRepository,isDraft",
                ]);
                if let Some(repo) = &self.metadata_repo {
                    c.env_remove("GH_REPO").args(["-R", repo]);
                }
                let out = crate::forge_lookup::deadline_output(
                    c,
                    crate::process_retry::command_output_retrying_etxtbsy,
                )?;
                // Stop before the usual transient retry. trace:BUG-3162 | ai:codex
                if crate::review_watch::forge::rate_refusal(&out) {
                    return Err(std::io::Error::other("API rate limit"));
                }
                Ok(out)
            },
        )
        .context("could not invoke `gh pr view`")?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr view failed for #{id}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout)
            .with_context(|| format!("`gh pr view {id}` returned non-JSON output"))?;
        Ok(parse_gh_change_metadata(&json))
    }

    fn commit_checks_for(&self, sha: &str, verify_jobs: bool) -> Result<CommitChecks> {
        // trace:STORY-1689 | ai:claude
        anyhow::ensure!(
            is_full_commit_sha(sha),
            "invalid commit `{sha}` for a CI read: a full 40- or 64-character SHA is required"
        );
        let gh = crate::resolve_forge_cli(ForgeKind::GitHub).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `gh` — is the GitHub CLI installed?")
        })?;
        let mut api =
            |endpoint: &str| commit_ci_api_read(&gh, &self.project_root, endpoint, verify_jobs);
        // `gh api` fills `{owner}/{repo}` from this checkout's repository.
        // trace:BUG-3162 | ai:codex
        if verify_jobs {
            return github_checks_with_attempts("{owner}/{repo}", sha, &mut api, true);
        }
        crate::forge_lookup::look_read(
            |look| &mut look.checks,
            &self.project_root,
            || sha.to_owned(),
            || github_commit_checks("{owner}/{repo}", sha, &mut api),
        )
    }
}

// trace:STORY-4170 | ai:codex
fn gh_response_rejected(stdout: &[u8]) -> bool {
    static STATUS: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
        regex::bytes::Regex::new(r"\AHTTP/[0-9]+(?:\.[0-9]+)? 4[0-9]{2}(?: |\r?\n|\z)").unwrap()
    });
    STATUS.is_match(stdout)
}

impl Forge for GitHubForge {
    // trace:STORY-2849 | ai:codex
    fn landing_tip(&self, branch: &str) -> Result<(String, chrono::DateTime<chrono::Utc>)> {
        let branch = crate::landing_health::path_segment(branch);
        let out =
            self.landing_gh(&["api", &format!("repos/{{owner}}/{{repo}}/commits/{branch}")])?;
        anyhow::ensure!(out.status.success(), "base tip observation failed");
        let value: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        crate::landing_health::parse_tip(&value, false)
    }
    fn landing_workflow(&self, sha: &str, path: &str) -> Result<String> {
        let out = self.landing_gh(&[
            "api",
            "-H",
            "Accept: application/vnd.github.raw+json",
            &format!("repos/{{owner}}/{{repo}}/contents/{path}?ref={sha}"),
        ])?;
        anyhow::ensure!(out.status.success(), "base workflow observation failed");
        Ok(String::from_utf8(out.stdout)?)
    }

    // trace:STORY-3143 | ai:claude
    fn landing_opened_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(u64, chrono::DateTime<chrono::Utc>)>> {
        let search = format!("created:>={}", since.format("%Y-%m-%d"));
        let out = self.landing_gh(&[
            "pr",
            "list",
            "--state",
            "all",
            "--limit",
            "1000",
            "--search",
            &search,
            "--json",
            "number,createdAt",
        ])?;
        anyhow::ensure!(out.status.success(), "PR creation-time listing failed");
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let at = chrono::DateTime::parse_from_rfc3339(r["createdAt"].as_str()?).ok()?;
                Some((r["number"].as_u64()?, at.with_timezone(&chrono::Utc)))
            })
            .collect())
    }

    // trace:STORY-2849 | ai:codex
    fn landing_open_changes(&self) -> Result<Vec<ChangeRef>> {
        let out = self.landing_gh(&[
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            "1000",
            "--json",
            // trace:STORY-3143 | ai:claude
            "number,url,headRefName,baseRefName,title",
        ])?;
        anyhow::ensure!(out.status.success(), "open PR inventory failed");
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)?;
        anyhow::ensure!(
            rows.len() < 1000,
            "open PR inventory exceeds health scan limit"
        );
        rows.iter()
            .map(|v| {
                Ok(ChangeRef {
                    id: v["number"]
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("invalid PR number"))?,
                    url: v["url"].as_str().unwrap_or_default().into(),
                    branch: v["headRefName"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("missing PR branch"))?
                        .into(),
                    base: v["baseRefName"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("missing PR base"))?
                        .into(),
                    title: v["title"].as_str().map(Into::into),
                })
            })
            .collect()
    }

    fn landing_steps(
        &self,
        change: &ChangeRef,
    ) -> Result<Option<crate::landing_health::StepEvidence>> {
        self.landing_steps_with_checks(change, &self.check_rows(change)?)
    }

    fn landing_steps_with_checks(
        &self,
        change: &ChangeRef,
        rows: &[crate::ci_gate::CheckRow],
    ) -> Result<Option<crate::landing_health::StepEvidence>> {
        let mut evidence = crate::landing_health::StepEvidence::default();
        // trace:STORY-2849 | ai:codex — coverage and logs enrich raw step evidence.
        let required = match self.landing_required_checks(change) {
            Ok(names) => names,
            Err(error) => {
                evidence
                    .unknown
                    .push(format!("required-check coverage unavailable: {error:#}"));
                Vec::new()
            }
        };
        let base = if required.is_empty() {
            None
        } else {
            match self.landing_tip(&change.base) {
                Ok((sha, _)) => Some(sha),
                Err(error) => {
                    evidence.unknown.push(format!(
                        "required dependency coverage for base {} unavailable: {error:#}",
                        change.base
                    ));
                    None
                }
            }
        };
        // trace:BUG-2692 | ai:codex
        evidence.replaced_runs = replaced_fast_runs(
            rows.iter()
                .filter_map(|row| Some((row.name.as_str(), row.run_id.as_deref()?))),
            None,
            |run| self.landing_run_metadata("{owner}/{repo}", run),
        );
        let mut seen = std::collections::BTreeSet::new();
        for row in rows {
            let Some(run) = row.run_id.as_deref() else {
                continue;
            };
            if is_replaced_run(&evidence.replaced_runs, Some(run))
                || !run.bytes().all(|b| b.is_ascii_digit())
                || !seen.insert(run)
            {
                continue;
            }
            let pages = match self.landing_run_jobs(run) {
                Ok(pages) => pages,
                Err(error) => {
                    evidence.unknown.push(format!("run {run} jobs: {error:#}"));
                    continue;
                }
            };
            let path = match self.landing_run_path(run) {
                Ok(path) => path,
                Err(error) => {
                    evidence
                        .unknown
                        .push(format!("run {run} workflow: {error:#}"));
                    String::new()
                }
            };
            let mut covered = Vec::new();
            if let Some(base) = base.as_ref().filter(|_| !path.is_empty()) {
                match self.landing_workflow(base, &path).and_then(|body| {
                    crate::landing_health::required_workflow_jobs(&body, &required)
                }) {
                    Ok(names) => covered = names,
                    Err(error) => evidence.unknown.push(format!(
                        "required dependency coverage for {path} at base unavailable: {error:#}"
                    )),
                }
            }
            for page in pages {
                let Some(jobs) = page["jobs"].as_array() else {
                    evidence
                        .unknown
                        .push(format!("run {run}: invalid workflow jobs"));
                    continue;
                };
                for job in jobs {
                    let check = job["name"].as_str().unwrap_or_default();
                    let is_required = required.iter().any(|name| name == check)
                        || covered.iter().any(|name| {
                            crate::landing_health::workflow_job_name_matches(name, check)
                        });
                    let mut parsed =
                        match crate::landing_health::github_steps(job, &path, is_required) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                evidence
                                    .unknown
                                    .push(format!("run {run} / {check}: {error:#}"));
                                continue;
                            }
                        };
                    if parsed.iter().any(|step| step.failed) {
                        // trace:BUG-2866 | ai:codex
                        // gh --log-failed omits cancelled jobs and cancelled steps.
                        let conclusion = job["conclusion"].as_str();
                        let needs_full_log = conclusion == Some("cancelled")
                            || (conclusion == Some("timed_out")
                                && job["steps"].as_array().into_iter().flatten().any(|row| {
                                    row["completed_at"].is_string()
                                        && row["conclusion"].as_str() == Some("cancelled")
                                }));
                        let log = job["id"].as_u64().and_then(|id| {
                            self.landing_gh(&[
                                "run",
                                "view",
                                &run,
                                "--job",
                                &id.to_string(),
                                if needs_full_log {
                                    "--log"
                                } else {
                                    "--log-failed"
                                },
                            ])
                            .ok()
                            .filter(|log| log.status.success())
                        });
                        if let Some(log) = log {
                            let body = String::from_utf8_lossy(&log.stdout);
                            for step in parsed.iter_mut().filter(|step| step.failed) {
                                step.error = crate::landing_health::error_lines(&body, &step.name);
                            }
                        }
                    }
                    evidence.steps.extend(parsed);
                }
            }
        }
        Ok(Some(evidence))
    }

    // trace:STORY-2844 | ai:codex
    fn historical_rework(&self, id: u64, landed: chrono::DateTime<chrono::Utc>) -> Result<bool> {
        let gh = crate::resolve_forge_cli(ForgeKind::GitHub).context("gh is missing")?;
        throughput::historical_rework(id, landed, &mut |endpoint| {
            commit_ci_api(&gh, &self.project_root, endpoint)
        })
    }

    // trace:TASK-1529 | ai:codex
    fn authenticated_user_login(&self) -> Result<String> {
        let out = self.gh(&["api", "user", "--jq", ".login"])?;
        anyhow::ensure!(
            out.status.success(),
            "gh api user failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let login = String::from_utf8_lossy(&out.stdout).trim().to_string();
        anyhow::ensure!(!login.is_empty(), "gh api user returned an empty login");
        Ok(login)
    }

    // trace:STORY-1166 | ai:claude
    // trace:TASK-4013 | ai:codex
    fn checks_registered(&self, change: &ChangeRef) -> Result<CheckRegistration> {
        let pr = change.id.to_string();
        let mut command = Command::new("gh");
        command
            .current_dir(&self.project_root)
            .args(["pr", "checks", &pr]);
        let out = command
            .output_at_launch(crate::forge_calls::record)
            .with_context(|| format!("could not invoke `gh pr checks {pr}`"))?;
        crate::pr_ship::classify_gh_pr_checks_registration(
            change.id,
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
            out.status.success(),
        )
    }
    // trace:STORY-1166 | ai:claude
    fn check_rows(&self, change: &ChangeRef) -> Result<Vec<crate::ci_gate::CheckRow>> {
        let json = gh_pr_checks_json(&self.project_root, change.id, &[])?;
        crate::ci_gate::parse_check_rows(&json)
            .ok_or_else(|| anyhow::anyhow!("could not parse `gh pr checks {} --json`", change.id))
    }
    // trace:STORY-1166 | ai:claude
    fn required_check_names(&self, change: &ChangeRef) -> Vec<String> {
        gh_pr_checks_json(&self.project_root, change.id, &["--required"])
            .ok()
            .and_then(|j| crate::ci_gate::parse_check_rows(&j))
            .map(|rows| rows.into_iter().map(|r| r.name).collect())
            .unwrap_or_default()
    }
    // trace:STORY-1166 | ai:claude
    fn ci_progress_snapshot(&self, branch: &str) -> String {
        crate::ci_rollup_json_for_branch(&self.project_root, branch)
    }

    fn supports_delegated_review(&self) -> bool {
        true
    }
    fn kind(&self) -> ForgeKind {
        ForgeKind::GitHub
    }

    // trace:TASK-2891 | ai:codex
    fn set_change_title(&self, id: u64, title: &str, owned_branch: &str) -> Result<()> {
        // trace:BUG-2633 | ai:codex — the legacy metadata reader defaults
        // absent booleans; publication requires explicit repository evidence.
        let head = self.gh(&[
            "pr",
            "view",
            &id.to_string(),
            "--json",
            "headRefName,isCrossRepository",
        ])?;
        anyhow::ensure!(
            head.status.success(),
            "cannot observe PR head before title edit: {}",
            String::from_utf8_lossy(&head.stderr)
        );
        validate_publication_head(owned_branch, &serde_json::from_slice(&head.stdout)?, false)?;
        let out = self.gh(&["pr", "edit", &id.to_string(), "--title", title])?;
        anyhow::ensure!(
            out.status.success(),
            "could not update change {id} title: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    fn open_change(&self, req: OpenChange) -> Result<ChangeRef> {
        // trace:BUG-2494 | ai:codex
        validate_github_change_title(&req.title)?;
        let mut args = vec![
            "pr".to_string(),
            "create".to_string(),
            "--base".to_string(),
            req.base.clone(),
            "--head".to_string(),
            req.branch.clone(),
            "--title".to_string(),
            req.title.clone(),
            "--body".to_string(),
            req.body.clone(),
        ];
        if req.draft {
            args.push("--draft".to_string());
        }
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.gh(&argv)?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let url = String::from_utf8_lossy(&out.stdout)
            .lines()
            .rev()
            .find(|l| l.contains("/pull/"))
            .unwrap_or("")
            .trim()
            .to_string();
        let id = crate::pr_ship::parse_pr_number_from_create_output(&String::from_utf8_lossy(
            &out.stdout,
        ))
        .unwrap_or(0);
        Ok(ChangeRef {
            id,
            url,
            branch: req.branch,
            base: req.base,
            title: Some(req.title),
        })
    }

    fn change_for_branch(&self, branch: &str) -> Result<ChangeLookup> {
        // STORY-516/STORY-1163: delegate to the battle-tested GitHub-only
        // helper (BUG-74/79 gh resolution, BUG-257 transient classification).
        // The public `detect_open_pr_for_branch` now dispatches through this
        // trait, so GitHub must call the raw helper to avoid a loop while
        // preserving the old argv/output shape. trace:STORY-1163 | ai:codex
        //
        // STORY-516: delegate to the battle-tested `detect_open_pr_for_branch`
        // (BUG-74/79 gh resolution, BUG-257 transient classification) and adapt
        // its `PrLookup` to the forge-neutral `ChangeLookup` — no reimplementation
        // of the classification logic, so the orchestrator's phase-1 contract is
        // preserved exactly. trace:STORY-516 trace:BUG-257 | ai:claude
        Ok(change_lookup_from_pr_lookup(
            crate::detect_open_pr_for_branch_github(&self.project_root, branch),
            branch,
        ))
    }

    fn change_for_spec(&self, spec: &str) -> Result<ChangeLookup> {
        // STORY-516: delegate to detect_open_pr_for_spec (gh pr list --search).
        // The branch label is unknown from a spec search, so pass "". | ai:claude
        Ok(change_lookup_from_pr_lookup(
            crate::detect_open_pr_for_spec_github(&self.project_root, spec),
            "",
        ))
    }

    // trace:BUG-2451 | ai:codex
    fn open_changes_for_spec(&self, spec: &str) -> Result<Vec<ChangeRef>> {
        crate::pr_lookup::all_open_pr_info_for_spec(&self.project_root, spec)
            .map(|rows| {
                rows.into_iter()
                    .map(|pr| ChangeRef {
                        id: pr.number,
                        branch: pr.head_branch.unwrap_or_default(),
                        url: pr.url,
                        base: pr.base_branch.unwrap_or_default(),
                        title: Some(pr.title),
                    })
                    .collect()
            })
            .map_err(|unknown| {
                open_changes_lookup_error(spec, change_lookup_from_pr_lookup(unknown, ""))
            })
    }

    fn merged_change_for_branch(&self, branch: &str) -> Result<ChangeLookup> {
        // STORY-516: delegate to detect_merged_pr_for_branch (gh pr list --state
        // merged). trace:STORY-516 | ai:claude
        Ok(change_lookup_from_pr_lookup(
            crate::detect_merged_pr_for_branch_github(&self.project_root, branch),
            branch,
        ))
    }

    // trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
    fn retarget_change(&self, id: u64, base: &str) -> Result<()> {
        let argv = github_retarget_argv(id, base);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = self.gh(&argv)?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr edit {id} --base {base} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    // trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
    fn retrigger_change_ci(&self, id: u64) -> Result<()> {
        let run = |argv: Vec<String>| -> Result<String> {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            let out = self.gh(&argv)?;
            anyhow::ensure!(
                out.status.success(),
                "gh {} failed: {}",
                argv.first().copied().unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let head = run(vec![
            "pr".into(),
            "view".into(),
            id.to_string(),
            "--json".into(),
            "headRefOid,headRefName,isCrossRepository".into(),
            "--jq".into(),
            "[.headRefOid, .headRefName, .isCrossRepository] | @tsv".into(),
        ])?;
        let mut cols = head.split('\t');
        let (sha, branch, cross) = (
            cols.next().unwrap_or_default(),
            cols.next().unwrap_or_default(),
            cols.next().unwrap_or_default(),
        );
        anyhow::ensure!(
            !sha.is_empty() && !branch.is_empty(),
            "could not read PR #{id}'s head"
        );
        anyhow::ensure!(
            cross != "true",
            "PR #{id}'s branch lives in a fork, which this repository cannot push to"
        );
        // trace:BUG-2618 | ai:codex
        crate::pr_head_guard::check(&self.project_root, &format!("PR-{id}"), id, sha)?;
        let tree = run(vec![
            "api".into(),
            format!("repos/{{owner}}/{{repo}}/git/commits/{sha}"),
            "--jq".into(),
            ".tree.sha".into(),
        ])?;
        anyhow::ensure!(!tree.is_empty(), "could not read the tree of {sha}");
        let commit = run(github_empty_commit_argv(&tree, sha))?;
        anyhow::ensure!(
            !commit.is_empty(),
            "GitHub returned no commit for the empty commit"
        );
        run(github_fast_forward_ref_argv(branch, &commit))?;
        Ok(())
    }

    // trace:STORY-1887 | ai:claude
    fn update_change_branch(&self, id: u64, expected_head: &str) -> Result<()> {
        // trace:BUG-2618 | ai:codex
        crate::pr_head_guard::check(&self.project_root, &format!("PR-{id}"), id, expected_head)?;
        let argv = github_update_branch_argv(id, expected_head);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = self.gh(&argv)?;
        anyhow::ensure!(
            out.status.success(),
            "gh could not update PR #{id}'s branch: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    fn change_status(&self, c: &ChangeRef) -> Result<ChangeStatus> {
        match self.observe_change_status(c) {
            Observed::Known(Ok(status)) => Ok(status),
            Observed::Known(Err(why)) | Observed::Pending(why) | Observed::Transient(why) => {
                anyhow::bail!("gh pr view failed for #{}: {why}", c.id)
            }
        }
    }

    // trace:STORY-2401 | ai:claude
    fn observe_change_status(
        &self,
        c: &ChangeRef,
    ) -> Observed<std::result::Result<ChangeStatus, String>> {
        let id = c.id.to_string();
        observe_github_change_status(
            self.gh(&[
                "pr",
                "view",
                &id,
                "--json",
                "state,mergeable,reviewDecision,headRefOid",
                "-q",
                "[.state, .mergeable, .reviewDecision, .headRefOid] | @tsv",
            ])
            .ok(),
        )
    }

    // trace:TASK-963 | ai:claude
    // trace:STORY-2401 | ai:codex — lifecycle confirmation owns retries.
    fn observe_change_metadata(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Observed<std::result::Result<ChangeMetadata, String>> {
        if let Err(error) = crate::pr_train::before_train_forge_call("GitHub metadata") {
            return Observed::Transient(format!("{error:#}"));
        }
        let Some(gh) = crate::resolve_gh_binary() else {
            return Observed::Transient("gh executable unavailable".into());
        };
        let cfg = crate::network_retry::RetryConfig::load(&self.project_root);
        // trace:BUG-3162 | ai:codex
        let mut read = || {
            observe_metadata_with_retry(id, &cfg, sink, || {
                crate::pr_train::before_train_forge_call("GitHub metadata").ok()?;
                let mut cmd = Command::new(&gh);
                cmd.current_dir(&self.project_root).args([
                "pr", "view", &id.to_string(), "--json",
                "state,title,author,mergedAt,baseRefName,headRefName,headRefOid,isCrossRepository,headRepository,isDraft",
            ]).stdin(std::process::Stdio::null());
                crate::with_forge_lookup_timeout(std::time::Duration::from_secs(15), || {
                    crate::forge_lookup_output(cmd).ok().flatten()
                })
            })
        };
        let result = crate::forge_lookup::look_read(
            |look| &mut look.metadata,
            &self.project_root,
            || id.to_string(),
            || match read() {
                Observed::Known(Ok(meta)) => Ok(meta),
                other => Err(other),
            },
        );
        result.map_or_else(|other| other, |meta| Observed::Known(Ok(meta)))
    }

    // trace:BUG-2515 | ai:codex
    fn change_title_and_body(&self, id: u64) -> Result<(String, String)> {
        let out = self.gh(&["pr", "view", &id.to_string(), "--json", "title,body"])?;
        anyhow::ensure!(
            out.status.success(),
            "{} metadata read failed: {}",
            self.cli_name(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).context("could not parse change title and body")?;
        anyhow::ensure!(json.is_object(), "expected a change object");
        Ok((
            json["title"].as_str().unwrap_or_default().to_string(),
            json["body"].as_str().unwrap_or_default().to_string(),
        ))
    }

    fn change_metadata(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeMetadata> {
        // trace:BUG-3162 | ai:codex
        crate::forge_lookup::look_read(
            |look| &mut look.metadata,
            &self.project_root,
            || match &self.metadata_repo {
                Some(repo) => format!("{repo}#{id}"),
                None => id.to_string(),
            },
            || self.read_metadata(id, sink),
        )
    }

    // trace:TASK-963 | ai:claude
    fn change_commit_headlines(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<Vec<String>> {
        // Same argv shape as the BUG-245 credit read this replaces.
        let gh = crate::resolve_gh_binary().ok_or_else(|| {
            anyhow::anyhow!("`gh` not on PATH — install from https://cli.github.com/")
        })?;
        let id_str = id.to_string();
        let cfg = crate::network_retry::RetryConfig::load(&self.project_root);
        let label = format!("gh pr view {id} --json commits");
        let project_root = self.project_root.clone();
        let out = crate::network_retry::retry_output(&label, &cfg, sink, None, || {
            let mut c = Command::new(&gh);
            c.current_dir(&project_root).args([
                "pr",
                "view",
                &id_str,
                "--json",
                "commits",
                "-q",
                ".commits[].messageHeadline",
            ]);
            c.output_at_launch(crate::forge_calls::record)
        })
        .context("could not invoke `gh pr view`")?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr view failed for #{id}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.to_string())
            .collect())
    }

    fn diff_change(&self, id: u64) -> Result<()> {
        let id_str = id.to_string();
        let out = self.gh(&["pr", "diff", &id_str])?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr diff failed for #{id}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        print!("{}", String::from_utf8_lossy(&out.stdout));
        Ok(())
    }

    // trace:TASK-963 | ai:claude
    fn change_reviews(
        &self,
        id: u64,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeReviews> {
        let gh = crate::resolve_gh_binary().ok_or_else(|| {
            anyhow::anyhow!("`gh` not on PATH — install from https://cli.github.com/")
        })?;
        let id_str = id.to_string();
        let cfg = crate::network_retry::RetryConfig::load(&self.project_root);
        let label = format!("gh pr view {id} --json reviewDecision");
        let project_root = self.project_root.clone();
        let out = crate::network_retry::retry_output(&label, &cfg, sink, None, || {
            let mut c = Command::new(&gh);
            c.current_dir(&project_root).args([
                "pr",
                "view",
                &id_str,
                "--json",
                "reviewDecision,latestReviews",
            ]);
            c.output_at_launch(crate::forge_calls::record)
        })
        .context("could not invoke `gh pr view`")?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr view failed for #{id}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        parse_gh_change_reviews(&String::from_utf8_lossy(&out.stdout))
            .with_context(|| format!("could not parse gh review JSON for #{id}"))
    }

    fn ci_status(&self, target: CiTarget) -> Result<CiStatus> {
        // STORY-1689: a commit's CI is read by its SHA. `gh pr checks <sha>`
        // finds no PR for a squash-merged main commit and so never answered.
        // trace:STORY-1689 | ai:claude
        let r#ref = match target {
            CiTarget::Branch(b) => b,
            CiTarget::Commit(c) => return Ok(ci_status_from_commit_checks(self.commit_checks(&c))),
            CiTarget::Change(c) => c.branch,
        };
        let out = self.gh(&[
            "pr",
            "checks",
            &r#ref,
            "--json",
            "state,name",
            "-q",
            ".[] | [.state, .name] | @tsv",
        ])?;
        if !out.status.success() {
            return Ok(CiStatus {
                state: CiState::None,
                url: None,
                failing_checks: Vec::new(),
            });
        }
        let body = String::from_utf8_lossy(&out.stdout);
        let mut any = false;
        let mut pending = false;
        let mut failing = Vec::new();
        for line in body.lines() {
            any = true;
            let mut f = line.split('\t');
            let st = f.next().unwrap_or("");
            let name = f.next().unwrap_or("").to_string();
            match st {
                "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
                "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED" => {
                    failing.push(name)
                }
                _ => pending = true,
            }
        }
        let state = if !any {
            CiState::None
        } else if !failing.is_empty() {
            CiState::Failed
        } else if pending {
            CiState::Running
        } else {
            CiState::Success
        };
        Ok(CiStatus {
            state,
            url: None,
            failing_checks: failing,
        })
    }

    fn commit_checks(&self, sha: &str) -> Result<CommitChecks> {
        self.commit_checks_for(sha, false)
    }

    fn watch_commit_checks(&self, sha: &str) -> Result<CommitChecks> {
        self.commit_checks_for(sha, true)
    }

    fn report_commit_checks(&self, sha: &str, required: &[String]) -> Result<CommitChecks> {
        let gh = crate::resolve_gh_binary().context("GitHub CLI unavailable")?;
        anyhow::ensure!(is_full_commit_sha(sha), "invalid CI commit {sha}");
        github_checks(
            "{owner}/{repo}",
            sha,
            &mut |endpoint| report_ci_api_read(&gh, &self.project_root, endpoint),
            true,
            required,
        )
    }

    fn watch_attempt(&self, sha: &str, check: &CommitCheck, attempt: u64) -> Result<WatchAttempt> {
        let gh = crate::resolve_forge_cli(ForgeKind::GitHub).context("GitHub CLI unavailable")?;
        github_watch_attempt("{owner}/{repo}", sha, check, attempt, &mut |endpoint| {
            report_ci_api_read(&gh, &self.project_root, endpoint)
        })
    }

    // trace:STORY-2912 | ai:claude
    fn run_job_failed_steps(&self, run_id: &str, job: &str) -> Result<Vec<String>> {
        crate::pr_train::before_train_forge_call("CI job steps read")?;
        let gh = crate::resolve_forge_cli(ForgeKind::GitHub).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `gh` — is the GitHub CLI installed?")
        })?;
        let mut api = |endpoint: &str| commit_ci_api(&gh, &self.project_root, endpoint);
        github_run_job_failed_steps("{owner}/{repo}", run_id, job, &mut api)
    }

    // trace:STORY-2897 | ai:claude
    fn run_job_report(
        &self,
        run_id: &str,
        job: &str,
        job_id: u64,
        attempt: u64,
    ) -> Result<RunJobReport> {
        anyhow::ensure!(
            !run_id.is_empty() && run_id.bytes().all(|b| b.is_ascii_digit()),
            "invalid CI run id `{run_id}`"
        );
        let gh = crate::resolve_forge_cli(ForgeKind::GitHub).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `gh` — is the GitHub CLI installed?")
        })?;
        // Every page, with the listing's completeness checked: the failed job
        // can be past the first hundred.
        let mut api = |endpoint: &str| commit_ci_api(&gh, &self.project_root, endpoint);
        let (link, failed_steps) =
            github_watch_job("{owner}/{repo}", run_id, attempt, job_id, job, &mut api)?;
        // Only the tail is kept while the log streams: the errors are at
        // its end, and a large log never fills this process.
        let log = job_log_tail(&gh, &self.project_root, job_id).map_err(|e| format!("{e:#}"));
        Ok(RunJobReport {
            link,
            failed_steps,
            log,
        })
    }

    // trace:STORY-2912 | ai:claude
    fn download_run_artifact(&self, run_id: &str, name: &str, dest: &Path) -> Result<()> {
        anyhow::ensure!(
            !run_id.is_empty() && run_id.bytes().all(|b| b.is_ascii_digit()),
            "invalid CI run id `{run_id}`"
        );
        anyhow::ensure!(
            !name.is_empty()
                && !name.starts_with('-')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.'),
            "invalid artifact name `{name}`"
        );
        crate::pr_train::before_train_forge_call("CI artifact download")?;
        let gh = crate::resolve_forge_cli(ForgeKind::GitHub).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `gh` — is the GitHub CLI installed?")
        })?;
        let mut command = forge_read_command(&gh);
        command
            .args(["run", "download", run_id, "-n", name, "-D"])
            .arg(dest)
            .current_dir(&self.project_root)
            .stdin(std::process::Stdio::null());
        let out = crate::command_output_with_timeout(command, ARTIFACT_DOWNLOAD_TIMEOUT)
            .with_context(|| format!("`gh run download {run_id} -n {name}` timed out"))?;
        anyhow::ensure!(
            out.status.success(),
            "`gh run download {run_id} -n {name}` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    fn ci_probe_for_branch(&self, branch: &str) -> Result<CiProbeResult> {
        // STORY-1163: `probe_ci_state_for_branch` now dispatches through the
        // Forge trait, so the GitHub provider calls the raw gh probe directly.
        // trace:STORY-1163 | ai:codex
        //
        // STORY-516: delegate to the proven `probe_ci_state_for_branch` (single
        // `gh pr list --json number,headRefOid,statusCheckRollup` call → PR
        // number + covered head + rollup, with the BUG-* NoSignal
        // degradations). No classification reimplementation.
        // trace:STORY-516 trace:BUG-1819 | ai:codex
        Ok(self.ci_probe_evidence(branch).probe)
    }

    // trace:TASK-4013 | ai:codex
    fn watch_ci(&self, change: &ChangeRef) -> Result<CiState> {
        // Stream live progress (inherit stdio) — capturing would swallow the
        // point of `--watch`. CI failures are real (not transient) so there is
        // no retry after launch. trace:STORY-516 | ai:claude
        let mut child = Command::new("gh")
            .current_dir(&self.project_root)
            .args(["pr", "checks", &change.id.to_string(), "--watch"])
            .spawn_retrying_etxtbsy()
            .with_context(|| "could not invoke `gh pr checks --watch`")?;
        crate::forge_calls::record();
        let status = child
            .wait()
            .context("could not invoke `gh pr checks --watch`")?;
        Ok(if status.success() {
            CiState::Success
        } else {
            CiState::Failed
        })
    }

    fn stream_ci_for_branch(&self, branch: &str, interactive: bool) -> Result<CiProbeResult> {
        // STORY-516: delegate to the proven watch_ci_for_context (gh run list +
        // gh run watch streaming, with the quiet-poll fallback + run-id
        // resolution + re-probe). `interactive` maps to "not headless" — the
        // helper takes `no_human_active`, so invert.
        //
        // TASK-1165: this forge already carries the project root, so pass it
        // down — the terminal `CiTerminal` emit must never re-derive a root
        // from the process cwd. trace:STORY-516 trace:TASK-1165 | ai:claude
        Ok(ci_probe_result_from_ci_probe(
            crate::watch_ci_for_context_github(Some(&self.project_root), branch, !interactive),
        ))
    }

    fn merge_change(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<MergeResult> {
        self.merge_checked(c, opts, sink, None, None)
    }

    // trace:STORY-2903 | ai:claude
    fn merge_change_guarded(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
        guard: &mut dyn FnMut() -> Result<()>,
    ) -> Result<MergeResult> {
        self.merge_checked(c, opts, sink, None, Some(guard))
    }

    // trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:codex
    fn merge_train_change(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
        context: &mut crate::pr_train::VerifiedTrainMerge<'_>,
    ) -> Result<MergeResult> {
        self.merge_checked(c, opts, sink, Some(context), None)
    }

    fn comment(&self, c: &ChangeRef, body: &str) -> Result<()> {
        let id = c.id.to_string();
        // The body goes on stdin: a large review in argv fails with E2BIG.
        let mut args = vec!["pr", "comment", &id, "--body-file", "-"];
        // A pinned client posts to the repository it read. trace:STORY-3120 | ai:claude
        args.extend(self.metadata_repo.iter().flat_map(|r| ["-R", r.as_str()]));
        let out = self.gh_stdin(&args, body)?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr comment failed for #{}: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    /// Never retried: a post whose outcome is unknown may be on the change.
    // trace:STORY-4170 | ai:claude
    fn post_inline_comment(
        &self,
        c: &ChangeRef,
        head_sha: &str,
        comment: &InlineComment,
    ) -> Result<PostedComment> {
        use InlinePostFailure::{OutcomeUnknown, Rejected};
        let (host, repo) = self.api_repo()?;
        let path = format!("repos/{repo}/pulls/{}/comments", c.id);
        let mut args = vec!["api", "-X", "POST", path.as_str(), "--input", "-"];
        args.extend(["--include", "--hostname", host]);
        let payload = serde_json::json!({"body": comment.body, "commit_id": head_sha,
            "path": comment.path, "line": comment.line, "side": comment.side});
        let (mut cmd, timeout) = self.gh_stdin_cmd(&args, &payload.to_string())?;
        cmd.env_remove("GH_DEBUG").env_remove("DEBUG"); // keeps the body out of stderr
        let unknown = |why: String| anyhow::Error::new(OutcomeUnknown(why));
        let out = run_inline_post(cmd, timeout, "gh")?;
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() {
            return Err(match gh_response_rejected(&out.stdout) {
                true => Rejected(stderr).into(),
                false => unknown(stderr),
            });
        }
        static HEADER_END: std::sync::LazyLock<regex::bytes::Regex> =
            std::sync::LazyLock::new(|| regex::bytes::Regex::new(r"\r?\n\r?\n").unwrap());
        let separator = HEADER_END
            .find(&out.stdout)
            .ok_or_else(|| unknown("unreadable reply: missing header separator".into()))?;
        let v: serde_json::Value = serde_json::from_slice(&out.stdout[separator.end()..])
            .map_err(|e| unknown(format!("unreadable reply: {e}")))?;
        let id = v["id"].as_u64().map(|n| n.to_string());
        let id = id.ok_or_else(|| unknown("no comment id".into()))?;
        let url = v["html_url"].as_str().unwrap_or_default().into();
        Ok(PostedComment { id, url })
    }

    /// One call per page until an empty page. Page 101 must be empty.
    // trace:STORY-4170 | ai:codex
    fn list_change_comments(&self, c: &ChangeRef) -> Result<Vec<ForgeComment>> {
        let (host, repo) = self.api_repo()?;
        let mut all = Vec::new();
        let id = c.id;
        for (resource, collection, kind) in [
            ("pulls", "comments", "review_thread"),
            ("issues", "comments", "issue_comment"),
            ("pulls", "reviews", "review_body"),
        ] {
            let endpoint = format!("{resource}/{id}/{collection}");
            for page in 1.. {
                let path = format!("repos/{repo}/{endpoint}?per_page=100&page={page}");
                let out = self
                    .gh(&["api", &path, "--hostname", host])
                    .with_context(|| format!("listing {path} failed"))?;
                let stderr = String::from_utf8_lossy(&out.stderr);
                anyhow::ensure!(out.status.success(), "listing {path} failed: {stderr}");
                let items: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)
                    .with_context(|| format!("unreadable listing at {path}"))?;
                if items.is_empty() {
                    break;
                }
                anyhow::ensure!(page <= 100, "more than 100 pages at {path}");
                for v in items {
                    anyhow::ensure!(
                        v["user"].is_null() || v["user"].is_object(),
                        "comment has a non-object user"
                    );
                    let fields = [&v["body"], &v["html_url"], &v["user"]["login"]];
                    anyhow::ensure!(
                        fields.iter().all(|v| v.is_null() || v.is_string()),
                        "comment has a non-text field"
                    );
                    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
                    all.push(ForgeComment {
                        id: v["id"].as_u64().context("comment has no id")?.to_string(),
                        url: text(&v["html_url"]),
                        author: text(&v["user"]["login"]),
                        body: text(&v["body"]),
                        kind,
                    });
                }
            }
        }
        Ok(all)
    }

    // trace:STORY-4170 | ai:codex
    fn comment_author_login(&self) -> Result<String> {
        let out = self.gh(&["api", "user", "--hostname", self.api_repo()?.0])?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(
            out.status.success(),
            "no signed-in account on the pull request's host: {stderr}"
        );
        let reply: serde_json::Value =
            serde_json::from_slice(&out.stdout).context("unreadable account reply")?;
        reply["login"]
            .as_str()
            .map(str::trim)
            .filter(|login| !login.is_empty())
            .map(str::to_owned)
            .context("no signed-in account on the pull request's host")
    }

    // trace:TASK-1289 | ai:claude
    fn close_change(&self, c: &ChangeRef, reason: &str) -> Result<()> {
        // `--comment` posts the reason as part of the close, so the closure and
        // its explanation cannot arrive separately (or not at all).
        let out = self.gh(&["pr", "close", &c.id.to_string(), "--comment", reason])?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr close failed for #{}: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    // trace:BUG-1690 | ai:claude
    fn mark_change_ready(&self, c: &ChangeRef) -> Result<()> {
        let out = self.gh(&["pr", "ready", &c.id.to_string()])?;
        anyhow::ensure!(
            out.status.success(),
            "gh pr ready failed for #{}: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    fn checkout_change(&self, c: &ChangeRef) -> Result<()> {
        let out = self.gh(&["pr", "checkout", &c.id.to_string()])?;
        anyhow::ensure!(out.status.success(), "gh pr checkout failed for #{}", c.id);
        Ok(())
    }

    fn list_changes(&self, filter: ChangeFilter) -> Result<Vec<ChangeRef>> {
        let mut args = vec![
            "pr",
            "list",
            "--json",
            "number,url,headRefName,baseRefName",
            "-q",
            ".[] | [.number, .url, .headRefName, .baseRefName] | @tsv",
        ];
        if let Some(base) = filter.base.as_deref() {
            args.insert(2, "--base");
            args.insert(3, base);
        }
        let out = self.gh(&args)?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        let body = String::from_utf8_lossy(&out.stdout);
        Ok(body
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                let id = f.next()?.parse().ok()?;
                Some(ChangeRef {
                    id,
                    url: f.next().unwrap_or("").to_string(),
                    branch: f.next().unwrap_or("").to_string(),
                    base: f.next().unwrap_or("").to_string(),
                    title: None,
                })
            })
            .collect())
    }
}

// ─────────────────────────── GitLab provider ───────────────────────────

/// GitLab provider — shells out to `glab` (symmetric with GitHub→`gh`), with a
/// REST fallback to be added for gaps. `open_change` uses `glab mr create`
/// (token-free MR creation via push options is proven live in SPIKE-49); slice 3
/// (STORY-509) fills the open→status→merge→comment→list round-trip via `glab`'s
/// `--output json` surface, mapped by the pure parsers below. CI status
/// (`ci_status` / `ci_probe_for_branch` / `watch_ci` / `stream_ci_for_branch`)
/// lands in slice 4 (STORY-510) via `glab api -X GET projects/:id/pipelines`
/// (the TASK-962 fix moved the read off the broken `glab ci list -F json`) /
/// `glab ci status`, mapped by `glab_ci_state_from_status` +
/// `ci_probe_from_glab_pipelines`.
/// trace:STORY-509 trace:STORY-510 | ai:claude
pub struct GitLabForge {
    project_root: PathBuf,
    metadata_repo: Option<crate::merge_hold::PinnedRepo>,
    mr_version: std::sync::Mutex<Option<((u64, String), serde_json::Value)>>,
}

const GLAB_UNREADABLE_HTTP: &str = "glab gave no readable HTTP answer";

// trace:BUG-3018 | ai:codex
enum Pipeline<'a> {
    Empty,
    Pending(String),
    Found(&'a Value),
}

impl GitLabForge {
    fn change_pipeline<'a>(&self, change: &ChangeRef, arr: &'a [Value]) -> Result<Pipeline<'a>> {
        if arr.is_empty() || change.id == 0 {
            return Ok(newest_glab_pipeline(arr).map_or(Pipeline::Empty, Pipeline::Found));
        }
        let head = self.change_status(change)?.head_sha;
        anyhow::ensure!(is_full_commit_sha(&head), "invalid GitLab MR head SHA");
        let matching = arr
            .iter()
            .filter(|p| p["sha"].as_str().unwrap_or("").eq_ignore_ascii_case(&head));
        Ok(newest_glab_pipeline(matching).map_or(Pipeline::Pending(head), Pipeline::Found))
    }

    pub fn new(project_root: &Path) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            metadata_repo: None,
            mr_version: Default::default(),
        }
    }

    /// Reads change metadata only from `origin`'s project, like `GitHubForge::for_review`.
    // trace:BUG-2829 | ai:claude
    pub(crate) fn for_review(root: &Path) -> Result<Self> {
        let pin = crate::merge_hold::resolve_pinned_repo(root, ForgeKind::GitLab)
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            metadata_repo: Some(pin.context("missing origin")?),
            ..Self::new(root)
        })
    }

    /// The host a pinned call names; an SSH alias is no host `glab` could ask.
    // trace:BUG-3164 | ai:claude
    fn pinned_host(&self) -> Option<&str> {
        let pin = self.metadata_repo.as_ref().filter(|p| !p.host_is_alias())?;
        Some(&pin.host)
    }

    /// The one open request of `branch` in the pinned project whose branch lies
    /// there too: a fork may use the same name.
    // trace:BUG-3164 | ai:claude
    pub(crate) fn own_open_request(&self, branch: &str) -> Result<ChangeRef> {
        let pin = self.metadata_repo.as_ref().context("missing pin")?;
        let project = gitlab_encode_project_path(&pin.path);
        let path = format!("projects/{project}/merge_requests");
        let fields = [
            ("source_branch", branch),
            ("state", "opened"),
            ("per_page", "100"),
        ];
        let out = self.glab_api_get(&path, &fields)?;
        let said = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(out.status.success(), "the lookup failed: {}", said.trim());
        let rows: Vec<Value> = serde_json::from_slice(&out.stdout).context("unreadable lookup")?;
        anyhow::ensure!(rows.len() < 100, "too many open requests of `{branch}`");
        let mut own = rows.iter().filter(|row| {
            let (source, target) = (&row["source_project_id"], &row["target_project_id"]);
            row["source_branch"] == branch && source.is_u64() && source == target
        });
        let found = own
            .next()
            .and_then(|row| change_ref_from_glab_mr(row, branch));
        anyhow::ensure!(
            own.next().is_none(),
            "more than one open request of `{branch}` in origin's project"
        );
        found.with_context(|| format!("no open request of `{branch}` in origin's project"))
    }

    /// Resolve the forge and pin GitLab from the same origin read. GitHub uses its own constructor.
    // trace:STORY-4170 | ai:codex
    pub(crate) fn for_publication(root: &Path) -> Result<Option<Self>> {
        const REMEDY: &str = "set origin to the https or ssh URL of the project";
        static ORIGIN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"\A(?:https://(?:(?:[A-Za-z0-9._~!$&'()*+,;=:-]|%[0-9A-Fa-f]{2})*@)?[A-Za-z0-9.-]+/",
                r"|ssh://(?:[A-Za-z0-9._-]+@)?[A-Za-z0-9.-]+(?::[0-9]+)?/",
                r"|(?:[A-Za-z0-9._-]+@)?[A-Za-z0-9.-]+:)",
                r"[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)+\z"
            ))
            .unwrap()
        });
        let origin =
            read_origin_url(root, |url| url.strip_suffix('\n').unwrap_or(url)).unwrap_or_default();
        let kind = read_forge_config(root)
            .filter(|kind| *kind != ForgeKind::None)
            .unwrap_or_else(|| detect_forge_kind(&origin));
        if kind == ForgeKind::GitHub {
            return Ok(None);
        }
        anyhow::ensure!(
            kind == ForgeKind::GitLab && ORIGIN.is_match(&origin) && !origin.ends_with("/.git"),
            "{REMEDY}"
        );
        let pin = crate::merge_hold::PinnedRepo::from_origin(kind, &origin).context(REMEDY)?;
        anyhow::ensure!(
            !pin.host_is_alias() && pin.path.split('/').all(|s| !matches!(s, "." | "..")),
            "{REMEDY}"
        );
        Ok(Some(Self {
            metadata_repo: Some(pin),
            ..Self::new(root)
        }))
    }

    fn glab(&self, args: &[&str]) -> Result<std::process::Output> {
        let glab = crate::resolve_forge_cli(ForgeKind::GitLab).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `glab` — is the GitLab CLI installed?")
        })?;
        Command::new(&glab)
            .current_dir(&self.project_root)
            .args(args)
            .output_retrying_etxtbsy()
            .context("could not invoke `glab` — is the GitLab CLI installed?")
    }

    /// Run `glab api -X GET <path>` with optional `-f key=value` query fields.
    /// BUG-639: glab (1.36.0) has no `--output json` on `mr list`/`mr view`, so
    /// the JSON-read methods go through the REST API, which returns the same
    /// objects the pure parsers below already consume. The `:id` placeholder
    /// resolves the project from the repo remote; `-X GET` makes `-f` fields
    /// query params (without it `glab api` defaults to POST), and glab encodes
    /// each value (so a slashy branch like `feat/x` is safe). The previous
    /// `glab mr list … --output json` argv was never exercised against a real
    /// glab — only the pure parsers were unit-tested — so it shipped broken.
    // trace:BUG-639 | ai:claude
    // trace:BUG-2974 | ai:codex
    fn glab_api_get(&self, path: &str, fields: &[(&str, &str)]) -> Result<std::process::Output> {
        self.glab_get_with_exit(path, fields).map(|(out, _)| out)
    }

    fn glab_get_with_exit(&self, path: &str, fields: &[(&str, &str)]) -> Result<(Output, bool)> {
        self.glab_get(path, fields, |_| {})
    }

    fn glab_get(
        &self,
        path: &str,
        fields: &[(&str, &str)],
        headers: impl FnOnce(&[u8]),
    ) -> Result<(Output, bool)> {
        let mut args: Vec<String> = vec!["api".into(), "-X".into(), "GET".into(), path.into()];
        if let Some(host) = self.pinned_host() {
            args.extend(["--hostname".into(), host.into()]);
        }
        for (k, v) in fields {
            args.push("-f".into());
            args.push(format!("{k}={v}"));
        }
        let glab = crate::resolve_forge_cli(ForgeKind::GitLab).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `glab` — is the GitLab CLI installed?")
        })?;
        // BUG-1594: honor a caller-scoped lookup ceiling (`aida show`); a
        // timeout surfaces as an error the MR mappers already classify as
        // "state unknown". trace:BUG-1594 | ai:claude
        let mut cmd = Command::new(&glab);
        cmd.current_dir(&self.project_root)
            .args(args)
            .arg("--include");
        // Nested pipeline/job reads each need durable train intent.
        // trace:STORY-2401 | ai:codex
        crate::pr_train::before_train_forge_call("read GitLab API")?;
        let mut out = crate::forge_lookup_output(cmd)
            .context("could not invoke `glab` — is the GitLab CLI installed?")?
            .context(crate::FORGE_LOOKUP_TIMED_OUT)?;
        let process_succeeded = out.status.success();
        match read_glab_response(&mut out, headers) {
            Ok(status) if !(200..300).contains(&status) && out.stderr.is_empty() => {
                out.stderr =
                    format!("HTTP {status}{}", gitlab_api_message(&out.stdout)).into_bytes();
            }
            Err(_) => {
                use std::os::unix::process::ExitStatusExt as _;
                if process_succeeded {
                    out.status = std::process::ExitStatus::from_raw(1 << 8);
                }
                out.stdout.clear();
                if !out.stderr.is_empty() && !out.stderr.ends_with(b"\n") {
                    out.stderr.push(b'\n');
                }
                out.stderr
                    .extend_from_slice(GLAB_UNREADABLE_HTTP.as_bytes());
            }
            Ok(_) => {}
        }
        Ok((out, process_succeeded))
    }

    /// POST `payload` to the pinned host. The body goes on stdin, never in argv.
    // trace:STORY-4170 trace:BUG-3164 | ai:claude
    fn glab_post(&self, path: &str, payload: &serde_json::Value) -> Result<(Output, u64)> {
        use std::io::{Seek, Write};
        let glab =
            crate::resolve_forge_cli(ForgeKind::GitLab).context("could not invoke `glab`")?;
        let mut cmd = Command::new(glab);
        cmd.current_dir(&self.project_root)
            .env_remove("DEBUG")
            .env_remove("GLAB_DEBUG");
        cmd.args(["api", "-X", "POST", path, "--input", "-"]);
        cmd.args(["-H", "Content-Type: application/json", "--include"]);
        cmd.args(self.pinned_host().iter().flat_map(|h| ["--hostname", h]));
        let mut body = tempfile::tempfile().context("stage `glab` stdin")?;
        write!(body, "{payload}")
            .and_then(|()| body.rewind())
            .context("stage `glab` stdin")?;
        cmd.stdin(body);
        let timeout = crate::forge_lookup::remaining_call_budget(GH_POST_TIMEOUT)
            .context("forge deadline expired before `glab` ran")?;
        let mut out = run_inline_post(cmd, timeout, "glab")?;
        let status = read_glab_api_response(&mut out).map_err(|_| {
            let said = String::from_utf8_lossy(&out.stderr);
            let why = format!("no confirmation of the GitLab note: {}", said.trim());
            InlinePostFailure::OutcomeUnknown(why.trim_end_matches(": ").into())
        })?;
        Ok((out, status))
    }

    fn glab_api_put(&self, path: &str, fields: &[(&str, &str)]) -> Result<(Output, u64)> {
        let mut args: Vec<String> = vec!["api".into(), "-X".into(), "PUT".into(), path.into()];
        for (k, v) in fields {
            args.push("-f".into());
            args.push(format!("{k}={v}"));
        }
        let glab = crate::resolve_forge_cli(ForgeKind::GitLab).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `glab` — is the GitLab CLI installed?")
        })?;
        args.push("--include".into());
        let mut cmd = Command::new(&glab);
        cmd.current_dir(&self.project_root).args(args);
        let unknown = || format!("GitLab PUT {path} result is unknown");
        let mut out = crate::forge_lookup_output(cmd)
            .with_context(unknown)?
            .with_context(unknown)?;
        let status = read_glab_api_response(&mut out).with_context(unknown)?;
        if !out.status.success() && (!(400..500).contains(&status) || status == 408) {
            let message = gitlab_api_message(&out.stdout);
            anyhow::bail!("{} (HTTP {status}){message}", unknown());
        }
        Ok((out, status))
    }

    /// Best-effort resolve the open MR iid for a branch — used to fill the
    /// `change` number a [`CiProbeResult`] carries. GitLab pipelines are
    /// branch-scoped, so a missing MR (no MR opened yet) is not an error: it
    /// degrades to `0`. trace:STORY-510 | ai:claude
    fn mr_iid_for_branch(&self, branch: &str) -> u64 {
        match self.change_for_branch(branch) {
            Ok(ChangeLookup::Found(c)) => c.id,
            _ => 0,
        }
    }

    fn ci_probe_evidence(&self, branch: &str) -> CiProbeEvidence {
        let change = self.mr_iid_for_branch(branch);
        let out = self.glab_api_get("projects/:id/pipelines", &[("ref", branch)]);
        ci_probe_evidence_from_glab_pipelines(out, change)
    }
}

// trace:STORY-4170 | ai:codex
fn run_inline_post(cmd: Command, timeout: std::time::Duration, cli: &str) -> Result<Output> {
    use crate::bounded_process::BoundedCommandOutput as Bounded;
    let unknown = |why| anyhow::Error::new(InlinePostFailure::OutcomeUnknown(why));
    match crate::bounded_process::command_output_with_timeout_io(cmd, timeout) {
        Ok(Bounded::Completed(out)) => Ok(out),
        Ok(Bounded::TimedOut) => Err(unknown(format!("`{cli}` timed out"))),
        Ok(Bounded::SpawnFailed) => anyhow::bail!("could not invoke `{cli}`"),
        Err(e) if crate::bounded_process::is_post_spawn_error(&e) => Err(unknown(e.to_string())),
        Err(e) => Err(e).with_context(|| format!("could not invoke `{cli}`")),
    }
}

fn gitlab_note_url(pin: &crate::merge_hold::PinnedRepo, iid: u64, id: u64) -> String {
    let (host, path) = (&pin.host, &pin.path);
    format!("https://{host}/{path}/-/merge_requests/{iid}#note_{id}")
}

impl Forge for GitLabForge {
    // trace:STORY-4170 | ai:codex
    fn comment_author_login(&self) -> Result<String> {
        self.authenticated_user_login()
    }

    // trace:STORY-4170 | ai:codex
    fn post_inline_comment(
        &self,
        c: &ChangeRef,
        head: &str,
        comment: &InlineComment,
    ) -> Result<PostedComment> {
        use serde_json::{json, Value};
        use InlinePostFailure::{OutcomeUnknown, Rejected};
        let pin = self.metadata_repo.as_ref().context("missing pin")?;
        let project = gitlab_encode_project_path(&pin.path);
        let endpoint = format!("projects/{project}/merge_requests/{}", c.id);
        let mut cached = self.mr_version.lock().ok().context("poisoned MR cache")?;
        let key = (c.id, head.to_ascii_lowercase());
        if cached.as_ref().map(|(key, _)| key) != Some(&key) {
            let read = |path: String| -> Result<Value> {
                let out = self.glab_api_get(&path, &[])?;
                anyhow::ensure!(out.status.success(), "reading {path} failed");
                Ok(serde_json::from_slice(&out.stdout)?)
            };
            let same_head = |v: &Value| {
                let sha = v["head_commit_sha"].as_str().unwrap_or_default();
                sha.eq_ignore_ascii_case(head)
            };
            let versions = read(format!("{endpoint}/versions?per_page=100"))?;
            let rows = versions.as_array().context("invalid MR versions")?;
            let version = rows
                .iter()
                .find(|v| same_head(v))
                .context("no MR version for the review head")?;
            let id = version["id"].as_u64().context("missing MR version id")?;
            let detail = read(format!("{endpoint}/versions/{id}"))?;
            let valid = |key: &str| detail[key].as_str().is_some_and(is_full_commit_sha);
            anyhow::ensure!(
                same_head(&detail) && valid("base_commit_sha") && valid("start_commit_sha"),
                "invalid MR version commit SHAs"
            );
            let current = self.change_metadata(c.id, &mut crate::network_retry::NoopSink)?;
            anyhow::ensure!(
                current.head_sha.eq_ignore_ascii_case(head),
                "the merge request head moved"
            );
            *cached = Some((key, detail));
        }
        let (_, version) = cached.as_ref().unwrap();
        let rejected = || Rejected("line is outside the MR diff".into());
        let files = version["diffs"].as_array().ok_or_else(rejected)?;
        let file = files
            .iter()
            .find(|f| f["new_path"].as_str() == Some(&comment.path))
            .ok_or_else(rejected)?;
        let diff = file["diff"].as_str().unwrap_or_default();
        let line = Some(comment.line as usize);
        let row = crate::review_diff_rows::parse_unified_diff_rows(diff)
            .into_iter()
            .find(|r| match comment.side.as_str() {
                "LEFT" => r.old_line == line,
                "RIGHT" => r.new_line == line,
                _ => false,
            })
            .ok_or_else(rejected)?;
        let mut position = json!({"position_type":"text", "base_sha":version["base_commit_sha"],
            "start_sha":version["start_commit_sha"], "head_sha":version["head_commit_sha"],
            "old_path":file["old_path"].as_str().context("missing MR diff old path")?,
            "new_path":comment.path});
        for (key, line) in [("old_line", row.old_line), ("new_line", row.new_line)] {
            if let Some(line) = line {
                position[key] = json!(line);
            }
        }
        let payload = json!({"body":comment.body,"position":position});
        drop(cached);
        let unknown = || OutcomeUnknown("no confirmation of the GitLab note".into());
        let (out, status) = self.glab_post(&format!("{endpoint}/discussions"), &payload)?;
        if (400..500).contains(&status) && status != 408 {
            return Err(Rejected(format!("HTTP {status}")).into());
        }
        anyhow::ensure!((200..300).contains(&status), unknown());
        let reply: Value = serde_json::from_slice(&out.stdout).map_err(|_| unknown())?;
        let note = reply["notes"][0]["id"].as_u64().ok_or_else(unknown)?;
        let id = note.to_string();
        let url = gitlab_note_url(pin, c.id, note);
        Ok(PostedComment { id, url })
    }

    // trace:STORY-4170 | ai:codex
    fn list_change_comments(&self, c: &ChangeRef) -> Result<Vec<ForgeComment>> {
        let pin = self.metadata_repo.as_ref().context("missing pin")?;
        let iid = c.id;
        let project = gitlab_encode_project_path(&pin.path);
        let endpoint = format!("projects/{project}/merge_requests/{iid}/notes");
        let mut all = Vec::new();
        for page in 1.. {
            let path = format!("{endpoint}?sort=asc&order_by=created_at&per_page=100&page={page}");
            let mut next = false;
            let (out, _) = self.glab_get(&path, &[], |headers| next = gitlab_next_page(headers))?;
            let error = String::from_utf8_lossy(&out.stderr);
            anyhow::ensure!(out.status.success(), "listing {path} failed: {error}");
            let items: Vec<serde_json::Value> =
                serde_json::from_slice(&out.stdout).context(path.clone())?;
            if items.is_empty() && !next {
                break;
            }
            anyhow::ensure!(page <= 100, "more than 100 pages at {path}");
            for mut v in items {
                if v["system"].as_bool() == Some(true) {
                    continue;
                }
                let author = &v["author"];
                if !(author.is_null() || author.is_object()) {
                    anyhow::bail!("note has a non-object author");
                }
                let text = |field| {
                    serde_json::from_value::<Option<String>>(field).map(Option::unwrap_or_default)
                };
                let id = v["id"].as_u64().context("note has no numeric id")?;
                let kind = match v["type"].as_str() {
                    Some("DiffNote") => "review_thread",
                    _ => "mr_note",
                };
                all.push(ForgeComment {
                    id: id.to_string(),
                    url: gitlab_note_url(pin, iid, id),
                    author: text(author["username"].clone())?,
                    body: text(v["body"].take())?,
                    kind,
                });
            }
        }
        Ok(all)
    }

    // trace:STORY-2849 | ai:codex
    fn landing_tip(&self, branch: &str) -> Result<(String, chrono::DateTime<chrono::Utc>)> {
        let branch = crate::landing_health::path_segment(branch);
        let out = self.glab_api_get(&format!("projects/:id/repository/commits/{branch}"), &[])?;
        anyhow::ensure!(out.status.success(), "base tip observation failed");
        let value: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        crate::landing_health::parse_tip(&value, true)
    }
    fn landing_steps(
        &self,
        change: &ChangeRef,
    ) -> Result<Option<crate::landing_health::StepEvidence>> {
        self.landing_steps_with_checks(change, &self.check_rows(change)?)
    }

    fn landing_steps_with_checks(
        &self,
        _change: &ChangeRef,
        rows: &[crate::ci_gate::CheckRow],
    ) -> Result<Option<crate::landing_health::StepEvidence>> {
        let runs: std::collections::BTreeSet<_> = rows
            .iter()
            .filter_map(|row| row.run_id.as_deref())
            .collect();
        let mut steps = Vec::new();
        for run in runs {
            anyhow::ensure!(
                run.bytes().all(|b| b.is_ascii_digit()),
                "invalid pipeline id"
            );
            for page in 1..=100 {
                let page_value = page.to_string();
                let out = self.glab_api_get(
                    &format!("projects/:id/pipelines/{run}/jobs"),
                    &[("per_page", "100"), ("page", &page_value)],
                )?;
                anyhow::ensure!(out.status.success(), "pipeline jobs unavailable");
                let jobs: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)?;
                let done = jobs.len() < 100;
                for job in jobs {
                    if job["status"].as_str() != Some("failed") {
                        continue;
                    }
                    let Some(end) = job["finished_at"].as_str() else {
                        continue;
                    };
                    let name = job["name"].as_str().context("missing pipeline job name")?;
                    // GitLab exposes a job script as one unit, not individual script timings.
                    let mut step = crate::landing_health::Step {
                        check: name.into(),
                        name: "script".into(),
                        workflow: ".gitlab-ci.yml".into(),
                        completed: chrono::DateTime::parse_from_rfc3339(end)?
                            .with_timezone(&chrono::Utc),
                        seconds: None,
                        failed: true,
                        successful: false,
                        required: true,
                        error: "unknown (job trace unavailable)".into(),
                        aggregate: false,
                    };
                    // trace:BUG-2685 | ai:codex — trace output only enriches job evidence.
                    let trace = job["id"].as_u64().and_then(|id| {
                        crate::forge_lookup::with_forge_lookup_deadline(
                            std::time::Duration::from_secs(10),
                            || self.glab_api_get(&format!("projects/:id/jobs/{id}/trace"), &[]),
                        )
                        .ok()
                        .filter(|out| out.status.success())
                    });
                    if let Some(out) = trace {
                        step.error = crate::landing_health::error_lines(
                            &String::from_utf8_lossy(&out.stdout),
                            "",
                        );
                    }
                    steps.push(step);
                }
                if done {
                    break;
                }
                anyhow::ensure!(page < 100, "pipeline jobs exceed health scan limit");
            }
        }
        Ok(Some(crate::landing_health::StepEvidence {
            steps,
            ..Default::default()
        }))
    }

    // trace:STORY-2849 | ai:codex
    fn landing_open_changes(&self) -> Result<Vec<ChangeRef>> {
        let mut changes = Vec::new();
        for page in 1..=100 {
            let page = page.to_string();
            let out = self.glab_api_get(
                "projects/:id/merge_requests",
                &[("state", "opened"), ("per_page", "100"), ("page", &page)],
            )?;
            anyhow::ensure!(out.status.success(), "open MR inventory failed");
            let rows = parse_glab_mr_list(&String::from_utf8_lossy(&out.stdout))?;
            let done = rows.len() < 100;
            changes.extend(rows);
            if done {
                return Ok(changes);
            }
        }
        anyhow::bail!("open MR inventory exceeds health scan limit")
    }

    // trace:TASK-1529 | ai:codex
    fn authenticated_user_login(&self) -> Result<String> {
        let out = self.glab_api_get("user", &[])?;
        anyhow::ensure!(
            out.status.success(),
            "glab api user failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let user: serde_json::Value =
            serde_json::from_slice(&out.stdout).context("glab api user returned invalid JSON")?;
        let login = user
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        anyhow::ensure!(
            !login.is_empty(),
            "glab api user returned an empty username"
        );
        Ok(login.to_string())
    }

    // trace:STORY-1166 | ai:claude
    fn checks_registered(&self, change: &ChangeRef) -> Result<CheckRegistration> {
        let (out, process_succeeded) =
            self.glab_get_with_exit("projects/:id/pipelines", &[("ref", &change.branch)])?;
        if !out.status.success() {
            if process_succeeded {
                return Ok(CheckRegistration::NotYet);
            }
            anyhow::bail!(
                "`glab api projects/:id/pipelines` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let arr = glab_pipeline_list(Ok(out));
        Ok(match self.change_pipeline(change, &arr)? {
            Pipeline::Found(_) => CheckRegistration::Registered,
            _ => CheckRegistration::NotYet,
        })
    }
    // trace:STORY-1166 | ai:claude
    fn check_rows(&self, change: &ChangeRef) -> Result<Vec<crate::ci_gate::CheckRow>> {
        let out = self.glab_api_get("projects/:id/pipelines", &[("ref", &change.branch)])?;
        if !out.status.success() {
            anyhow::bail!(
                "`glab api projects/:id/pipelines` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let body = String::from_utf8_lossy(&out.stdout);
        let arr: Vec<serde_json::Value> =
            serde_json::from_str(body.trim()).context("could not parse glab pipelines JSON")?;
        let pipeline = match self.change_pipeline(change, &arr)? {
            Pipeline::Found(p) => p,
            Pipeline::Empty => return Ok(Vec::new()),
            Pipeline::Pending(head) => {
                return Ok(vec![crate::ci_gate::CheckRow {
                    name: format!("pipeline for {}", &head[..12]),
                    workflow: "gitlab-ci".into(),
                    bucket: "pending".into(),
                    // No run ID on purpose: `wait_for_ship_ci` reads that.
                    run_id: None,
                    job_id: None,
                }]);
            }
        };
        let id = pipeline
            .get("id")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow::anyhow!("newest GitLab pipeline has no id"))?;
        let workflow = pipeline
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("gitlab-ci")
            .to_string();
        let jobs = self.glab_api_get(&format!("projects/:id/pipelines/{id}/jobs"), &[])?;
        if !jobs.status.success() {
            anyhow::bail!(
                "`glab api projects/:id/pipelines/{id}/jobs` failed: {}",
                String::from_utf8_lossy(&jobs.stderr).trim()
            );
        }
        Ok(check_rows_from_glab_jobs(
            &String::from_utf8_lossy(&jobs.stdout),
            &workflow,
            Some(id),
        ))
    }
    // trace:STORY-1166 | ai:claude
    fn ci_progress_snapshot(&self, branch: &str) -> String {
        let Ok(pipelines) = self.glab_api_get("projects/:id/pipelines", &[("ref", branch)]) else {
            return String::new();
        };
        if !pipelines.status.success() {
            return String::new();
        }
        let pipelines = String::from_utf8_lossy(&pipelines.stdout).to_string();
        let jobs = newest_glab_pipeline_id(&pipelines)
            .and_then(|id| {
                self.glab_api_get(&format!("projects/:id/pipelines/{id}/jobs"), &[])
                    .ok()
            })
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).to_string());
        glab_ci_progress_snapshot(&pipelines, jobs.as_deref())
    }

    fn kind(&self) -> ForgeKind {
        ForgeKind::GitLab
    }

    // trace:TASK-2891 | ai:codex
    fn set_change_title(&self, id: u64, title: &str, owned_branch: &str) -> Result<()> {
        // trace:BUG-2633 | ai:codex
        let head = self.glab(&[
            "api",
            "-X",
            "GET",
            &format!("projects/:id/merge_requests/{id}"),
        ])?;
        anyhow::ensure!(
            head.status.success(),
            "cannot observe MR head before title edit: {}",
            String::from_utf8_lossy(&head.stderr)
        );
        validate_publication_head(owned_branch, &serde_json::from_slice(&head.stdout)?, true)?;
        let out = self.glab(&["mr", "update", &id.to_string(), "--title", title])?;
        anyhow::ensure!(
            out.status.success(),
            "could not update change {id} title: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    fn open_change(&self, req: OpenChange) -> Result<ChangeRef> {
        // SPIKE-49 proved MR creation is achievable token-free via push options.
        // glab is the primary path; slice 3 finalizes the parsing + fallback.
        let mut args = vec![
            "mr",
            "create",
            "--source-branch",
            &req.branch,
            "--target-branch",
            &req.base,
            "--title",
            &req.title,
            "--description",
            &req.body,
            "--yes",
        ];
        // trace:BUG-3109 | ai:codex
        if req.draft {
            args.push("--draft");
        }
        let out = self.glab(&args)?;
        anyhow::ensure!(
            out.status.success(),
            "glab mr create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let url = String::from_utf8_lossy(&out.stdout)
            .lines()
            .rev()
            .find(|l| l.contains("/merge_requests/"))
            .unwrap_or("")
            .trim()
            .to_string();
        let id = url
            .rsplit("/merge_requests/")
            .next()
            .and_then(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .ok()
            })
            .unwrap_or(0);
        Ok(ChangeRef {
            id,
            url,
            branch: req.branch,
            base: req.base,
            title: Some(req.title),
        })
    }

    fn change_for_branch(&self, branch: &str) -> Result<ChangeLookup> {
        // BUG-639: read open MRs for the branch via the REST API
        // (`glab api -X GET projects/:id/merge_requests?source_branch=<b>&state=opened`)
        // — glab 1.36 has no `--output json` on `mr list`. The REST array is the
        // same shape `glab_lookup_from_list_output` already maps, so only the
        // invocation changes. Preserves the BUG-257 transient (CliMissing /
        // Unreachable) vs definitive (NoChange) split the orchestrator's phase-1
        // verdict depends on. trace:STORY-509 trace:BUG-639 | ai:claude
        let out = self.glab_api_get(
            "projects/:id/merge_requests",
            &[("source_branch", branch), ("state", "opened")],
        );
        Ok(glab_lookup_from_list_output(out, branch))
    }

    fn change_for_spec(&self, spec: &str) -> Result<ChangeLookup> {
        // GitLab search omits source_branch. Enumerate open MRs to exhaustion
        // and match title/description/branch locally; any failed page is unknown.
        // trace:BUG-2516 | ai:codex
        for page in 1u64.. {
            let page = page.to_string();
            let out = self.glab_api_get(
                "projects/:id/merge_requests",
                &[("state", "opened"), ("per_page", "100"), ("page", &page)],
            );
            let spec = spec.to_ascii_lowercase();
            match glab_spec_matches_page(out, |title, description, branch| {
                !spec.is_empty()
                    && [title, description, branch]
                        .iter()
                        .any(|text| text.to_ascii_lowercase().contains(&spec))
            }) {
                Ok((count, matches)) if count >= 100 && matches.is_empty() => continue,
                Ok((_, matches)) => {
                    return Ok(matches
                        .into_iter()
                        .next()
                        .map_or(ChangeLookup::NoChange, ChangeLookup::Found))
                }
                Err(unknown) => return Ok(unknown),
            }
        }
        Ok(ChangeLookup::CliFailed(
            "GitLab pagination exhausted".into(),
        ))
    }

    // Rework must identify one exact origin branch across all pages.
    // trace:STORY-2690 | ai:codex
    fn open_changes_for_spec(&self, spec: &str) -> Result<Vec<ChangeRef>> {
        let ids = crate::pr_lookup::pr_spec_association_ids(&self.project_root, spec)?;
        crate::forge_lookup::with_forge_lookup_deadline(std::time::Duration::from_secs(20), || {
            let mut changes = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for page in 1u64.. {
                let page = page.to_string();
                let out = self.glab_api_get(
                    "projects/:id/merge_requests",
                    &[("state", "opened"), ("per_page", "100"), ("page", &page)],
                );
                let (count, matches) = glab_spec_matches_page(out, |title, description, branch| {
                    ids.iter().any(|id| {
                        crate::reconcile_evidence::row_credits_spec(title, description, id)
                            || crate::pr_lookup::branch_name_references_spec(branch, id)
                    })
                })
                .map_err(|unknown| open_changes_lookup_error(spec, unknown))?;
                for change in matches {
                    if seen.insert(change.id) {
                        changes.push(change);
                    }
                }
                if count < 100 {
                    return Ok(changes);
                }
            }
            anyhow::bail!("GitLab pagination exhausted");
        })
    }

    fn merged_change_for_branch(&self, branch: &str) -> Result<ChangeLookup> {
        // STORY-509: did the branch's MR already land? BUG-639: via REST
        // (`…?source_branch=<b>&state=merged`). Same JSON shape +
        // transient-vs-definitive mapping as change_for_branch.
        // trace:STORY-509 trace:BUG-639 | ai:claude
        let out = self.glab_api_get(
            "projects/:id/merge_requests",
            &[("source_branch", branch), ("state", "merged")],
        );
        Ok(glab_lookup_from_list_output(out, branch))
    }

    fn change_status(&self, c: &ChangeRef) -> Result<ChangeStatus> {
        // STORY-509: the single-MR REST object (state / merge_status / approvals
        // / sha) mapped to ChangeStatus via the pure parser. BUG-639: via
        // `glab api -X GET projects/:id/merge_requests/<iid>` — glab 1.36 has no
        // `--output json` on `mr view`. trace:STORY-509 trace:BUG-639 | ai:claude
        let path = format!("projects/:id/merge_requests/{}", c.id);
        let out = self.glab_api_get(&path, &[])?;
        anyhow::ensure!(
            out.status.success(),
            "glab api merge_requests/{} failed: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let body = String::from_utf8_lossy(&out.stdout);
        parse_glab_mr_status(&body)
            .with_context(|| format!("could not parse glab MR JSON for !{}", c.id))
    }

    // trace:TASK-963 | ai:claude
    // trace:STORY-2401 | ai:codex
    fn observe_change_metadata(
        &self,
        id: u64,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Observed<std::result::Result<ChangeMetadata, String>> {
        let result = (|| -> Result<ChangeMetadata> {
            let out = self.glab_api_get(&format!("projects/:id/merge_requests/{id}"), &[])?;
            anyhow::ensure!(out.status.success(), "GitLab metadata unavailable");
            let value: serde_json::Value = serde_json::from_slice(&out.stdout)?;
            anyhow::ensure!(
                matches!(
                    value["state"].as_str(),
                    Some("opened" | "closed" | "merged")
                ),
                "unrecognized GitLab state"
            );
            let m = parse_glab_mr_metadata(&String::from_utf8_lossy(&out.stdout))?;
            anyhow::ensure!(
                is_full_commit_sha(&m.head_sha) && !m.base_ref.is_empty() && !m.head_ref.is_empty(),
                "incomplete GitLab metadata"
            );
            Ok(m)
        })();
        Observed::from_result(result).map(Ok)
    }

    // trace:BUG-2515 | ai:codex
    fn change_title_and_body(&self, id: u64) -> Result<(String, String)> {
        let out = self.glab_api_get(&format!("projects/:id/merge_requests/{id}"), &[])?;
        anyhow::ensure!(
            out.status.success(),
            "{} metadata read failed: {}",
            self.cli_name(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).context("could not parse change title and body")?;
        anyhow::ensure!(json.is_object(), "expected a change object");
        Ok((
            json["title"].as_str().unwrap_or_default().to_string(),
            json["description"].as_str().unwrap_or_default().to_string(),
        ))
    }

    fn change_metadata(
        &self,
        id: u64,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeMetadata> {
        // REST-first per BUG-639 — glab 1.36 has no `--output json` on
        // `mr view`, so the single-MR REST object is the read surface. The
        // sink is ignored: GitLab reads don't retry today (merge_change
        // precedent).
        let project = match &self.metadata_repo {
            Some(pin) => pin.path.replace('/', "%2F"),
            None => ":id".to_string(),
        };
        let path = format!("projects/{project}/merge_requests/{id}");
        let out = self.glab_api_get(&path, &[])?;
        anyhow::ensure!(
            out.status.success(),
            "glab api merge_requests/{id} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        parse_glab_mr_metadata(&String::from_utf8_lossy(&out.stdout))
            .with_context(|| format!("could not parse glab MR JSON for !{id}"))
    }

    // trace:TASK-963 | ai:claude
    fn change_commit_headlines(
        &self,
        id: u64,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<Vec<String>> {
        // GitLab commit objects carry the headline as `title`.
        let path = format!("projects/:id/merge_requests/{id}/commits");
        let out = self.glab_api_get(&path, &[])?;
        anyhow::ensure!(
            out.status.success(),
            "glab api merge_requests/{id}/commits failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        parse_glab_mr_commit_headlines(&String::from_utf8_lossy(&out.stdout))
            .with_context(|| format!("could not parse glab MR commits JSON for !{id}"))
    }

    fn diff_change(&self, id: u64) -> Result<()> {
        let id_str = id.to_string();
        let out = self.glab(&["mr", "diff", &id_str])?;
        anyhow::ensure!(
            out.status.success(),
            "glab mr diff failed for !{id}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        print!("{}", String::from_utf8_lossy(&out.stdout));
        Ok(())
    }

    // trace:TASK-963 | ai:claude
    fn change_reviews(
        &self,
        id: u64,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeReviews> {
        // GitLab has no single `reviewDecision`; the approvals endpoint is the
        // closest equivalent (approved / approvals outstanding).
        let path = format!("projects/:id/merge_requests/{id}/approvals");
        let out = self.glab_api_get(&path, &[])?;
        anyhow::ensure!(
            out.status.success(),
            "glab api merge_requests/{id}/approvals failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        parse_glab_mr_approvals(&String::from_utf8_lossy(&out.stdout))
            .with_context(|| format!("could not parse glab MR approvals JSON for !{id}"))
    }

    fn ci_status(&self, target: CiTarget) -> Result<CiStatus> {
        // STORY-1689: a commit target reads the job statuses on that SHA;
        // `pipelines?ref=` takes only a branch or tag name.
        // trace:STORY-1689 | ai:claude
        let r#ref = match target {
            CiTarget::Branch(b) => b,
            CiTarget::Commit(c) => return Ok(ci_status_from_commit_checks(self.commit_checks(&c))),
            CiTarget::Change(c) if c.id != 0 => {
                let out = self.glab_api_get("projects/:id/pipelines", &[("ref", &c.branch)]);
                return Ok(match self.change_pipeline(&c, &glab_pipeline_list(out))? {
                    Pipeline::Found(p) => pipeline_status(p),
                    Pipeline::Empty => pipeline_status(&Value::Null),
                    Pipeline::Pending(_) => pipeline_status(&json!({"status":"pending"})),
                });
            }
            CiTarget::Change(c) => c.branch,
        };
        let out = self.glab_api_get("projects/:id/pipelines", &[("ref", &r#ref)]);
        Ok(ci_status_from_glab_pipelines(out))
    }

    fn commit_checks(&self, sha: &str) -> Result<CommitChecks> {
        // trace:STORY-1689 | ai:claude
        anyhow::ensure!(
            is_full_commit_sha(sha),
            "invalid commit `{sha}` for a CI read: a full 40- or 64-character SHA is required"
        );
        let glab = crate::resolve_forge_cli(ForgeKind::GitLab).ok_or_else(|| {
            anyhow::anyhow!("could not invoke `glab` — is the GitLab CLI installed?")
        })?;
        let mut api = |endpoint: &str| commit_ci_api(&glab, &self.project_root, endpoint);
        // `glab api` resolves `:id` to this checkout's project.
        gitlab_commit_checks(":id", sha, &mut api)
    }

    fn ci_probe_for_branch(&self, branch: &str) -> Result<CiProbeResult> {
        // STORY-510: branch-keyed pipeline probe for the orchestrator CI-wait.
        // Resolve the MR iid (for the `change` number callers display) best-effort
        // — GitLab pipelines are branch-scoped, so the probe is meaningful even
        // when no MR exists yet (change == 0). Then map the newest pipeline's
        // status to a CiProbeResult. TASK-962: reads via `glab api -X GET
        // projects/:id/pipelines?ref=<branch>` (glab 1.36 has no `-F json` on
        // `ci list`), mirroring the BUG-639 MR-read fix. trace:STORY-510
        // trace:TASK-962 | ai:claude
        Ok(self.ci_probe_evidence(branch).probe)
    }

    fn watch_ci(&self, change: &ChangeRef) -> Result<CiState> {
        // STORY-510: stream the branch's pipeline to a terminal state. `glab ci
        // status -b <branch>` blocks-and-renders the live pipeline; like the gh
        // path we inherit stdio (capturing would defeat the live view) and read
        // the verdict from the exit status. trace:STORY-510 | ai:claude
        let status = Command::new("glab")
            .current_dir(&self.project_root)
            .args(["ci", "status", "-b", &change.branch])
            .status()
            .context("could not invoke `glab ci status`")?;
        Ok(if status.success() {
            CiState::Success
        } else {
            CiState::Failed
        })
    }

    fn stream_ci_for_branch(&self, branch: &str, interactive: bool) -> Result<CiProbeResult> {
        // STORY-510: the orchestrator / `--watch-ci` path. When interactive and a
        // TTY, stream the live pipeline view (`glab ci status -b <branch>`), then
        // re-probe for the structured CiProbeResult the caller consumes. Headless
        // (or non-TTY) skips the stream and just probes — quiet-polls upstream.
        // Mirrors GitHubForge::stream_ci_for_branch's stream-then-report shape.
        // trace:STORY-510 | ai:claude
        if interactive && std::io::IsTerminal::is_terminal(&std::io::stdout()) {
            // Best-effort live view; ignore its exit status — the authoritative
            // verdict is the structured re-probe below.
            let _ = Command::new("glab")
                .current_dir(&self.project_root)
                .args(["ci", "status", "-b", branch])
                .status();
        }
        // TASK-1254 live finding: with nothing streaming (headless, non-TTY, or
        // a `glab ci status` that returned early) this used to hand back the
        // ONE probe above — and the orchestrator reads a lone `InProgress` as
        // "CI never reached a terminal state". The first live headless drain on
        // the GitLab mirror shelved its spec six seconds after opening the MR,
        // while the pipeline was still `pending`. Mirror the GitHub path (which
        // quiet-polls to a verdict) by blocking on the shared, forge-routed
        // idle-window/absolute-ceiling loop until the pipeline is terminal.
        // trace:TASK-1254 | ai:claude
        let probe = self.ci_probe_for_branch(branch)?;
        if !stream_probe_needs_wait(&probe) {
            return Ok(probe);
        }
        Ok(ci_probe_result_from_ci_probe(crate::wait_for_ci_terminal(
            Some(&self.project_root),
            branch,
        )))
    }

    fn merge_change(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<MergeResult> {
        self.merge_change_guarded(c, opts, sink, &mut || Ok(()))
    }

    // trace:STORY-2903 | ai:claude
    fn merge_change_guarded(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        _sink: &mut dyn crate::network_retry::RetrySink,
        guard: &mut dyn FnMut() -> Result<()>,
    ) -> Result<MergeResult> {
        // BUG-1774: the corpus half of the merge chokepoint, same contract as
        // the GitHub provider. trace:BUG-1774 | ai:claude
        crate::gate::merge_hold_core::enforce_corpus_gate_before_merge(
            &self.project_root,
            c.id,
            &corpus_gate_spec_hints(&self.project_root, c),
            // TASK-1968: a clean-merge carry-over is proven against the PR's
            // base. trace:TASK-1968 | ai:claude
            Some(c.base.as_str()),
            || {
                opts.match_head
                    .clone()
                    .or_else(|| merge_gate_live_head(self, c))
            },
        )?;
        // BUG-1232: `glab mr merge` rewrites some GitLab 405/409 responses as a
        // false "not enough privileges" error. Gate on GitLab's authoritative
        // detailed_merge_status, then call the REST merge endpoint directly.
        // Statuses that mean GitLab is still computing or observing CI get a
        // bounded wait-and-reread; all other blockers are returned with the
        // actual status so the drain shelves an actionable reason. Never leak
        // the misleading `glab mr merge` wrapper text. trace:BUG-1232 | ai:codex
        let path = format!("projects/:id/merge_requests/{}", c.id);
        const MAX_GATE_READS: usize = 6;
        let mut rebase_requested = false;
        for attempt in 0..MAX_GATE_READS {
            let view = self.glab_api_get(&path, &[("include_rebase_in_progress", "true")])?;
            anyhow::ensure!(
                view.status.success(),
                "GitLab could not read MR !{} before merge",
                c.id
            );
            let body = String::from_utf8_lossy(&view.stdout);
            let snapshot = parse_gitlab_merge_snapshot(&body)
                .with_context(|| format!("could not read merge status for GitLab MR !{}", c.id))?;
            if snapshot.state == "merged" {
                return Ok(MergeResult {
                    merged: true,
                    sha: None,
                    method: opts.method,
                });
            }
            match classify_gitlab_merge_status(&snapshot.detailed_merge_status) {
                _ if snapshot.rebase_in_progress => {
                    if attempt + 1 == MAX_GATE_READS {
                        anyhow::bail!("GitLab MR !{} is still rebasing", c.id);
                    }
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
                GitLabMergeGate::Ready => {
                    anyhow::ensure!(
                        !snapshot.head_sha.is_empty(),
                        "GitLab MR !{} did not report a head SHA; refusing an unpinned merge",
                        c.id
                    );
                    // TASK-1458: the caller's approved head must still be the
                    // MR head before AIDA asks GitLab to merge (the pinned
                    // `sha` below is the head just read). A requested rebase
                    // moves the head by design, so the pin is checked only
                    // before it. trace:TASK-1458 | ai:claude
                    if let Some(pin) = opts.match_head.as_deref() {
                        if !rebase_requested && !head_matches_pin(pin, &snapshot.head_sha) {
                            anyhow::bail!(
                                "GitLab MR !{} head changed after review ({} is not the approved {}); re-review the new head before merging",
                                c.id,
                                crate::gate::review_verdict::short_sha(&snapshot.head_sha),
                                crate::gate::review_verdict::short_sha(pin)
                            );
                        }
                    }
                    // Rebase is a separate asynchronous GitLab transition.
                    // Complete it before the ordinary merge request rather
                    // than degrading Rebase into Merge. trace:BUG-1232 | ai:codex
                    if matches!(opts.method, MergeMethod::Rebase) && !rebase_requested {
                        let request = gitlab_merge_api_shape(
                            &path,
                            opts,
                            true,
                            &snapshot.head_sha,
                            &snapshot.title,
                        );
                        // The caller's guard immediately before every mutating
                        // call, after each wait (promotion 23 review r3).
                        // trace:STORY-2903 | ai:claude
                        guard()?;
                        let (rebased, status) = self.glab_api_put(&request.path, &[])?;
                        anyhow::ensure!(
                            rebased.status.success(),
                            "GitLab rejected rebase of MR !{} (HTTP {status}){}",
                            c.id,
                            gitlab_api_message(&rebased.stdout)
                        );
                        // trace:BUG-2974 | ai:codex
                        expect_gitlab_put_result(&request.path, status, &rebased.stdout, |body| {
                            body["rebase_in_progress"].as_bool() == Some(true)
                        })?;
                        rebase_requested = true;
                        continue;
                    }
                    let request = gitlab_merge_api_shape(
                        &path,
                        opts,
                        false,
                        &snapshot.head_sha,
                        &snapshot.title,
                    );
                    let fields: Vec<(&str, &str)> = request
                        .fields
                        .iter()
                        .map(|(key, value)| (key.as_str(), value.as_str()))
                        .collect();
                    // trace:STORY-2903 | ai:claude
                    guard()?;
                    let (merged, status) = self.glab_api_put(&request.path, &fields)?;
                    if merged.status.success() {
                        expect_gitlab_put_result(&request.path, status, &merged.stdout, |body| {
                            body["state"].as_str() == Some("merged")
                        })?;
                        return Ok(MergeResult {
                            merged: true,
                            sha: None,
                            method: opts.method,
                        });
                    }
                    if status == 409 || gitlab_merge_response_is_stale_head(&merged.stdout) {
                        anyhow::bail!(
                            "GitLab MR !{} head changed after review; re-review the new head before merging (HTTP {status}){}",
                            c.id,
                            gitlab_api_message(&merged.stdout)
                        );
                    }
                    if gitlab_merge_response_is_retryable(status, &merged.stdout)
                        && attempt + 1 < MAX_GATE_READS
                    {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        continue;
                    }
                    anyhow::bail!(
                        "GitLab rejected merge of MR !{} while detailed_merge_status was `{}` (HTTP {status}){}",
                        c.id,
                        snapshot.detailed_merge_status,
                        gitlab_api_message(&merged.stdout)
                    );
                }
                GitLabMergeGate::Wait if attempt + 1 < MAX_GATE_READS => {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
                GitLabMergeGate::Wait => anyhow::bail!(
                    "GitLab MR !{} is still waiting to merge (detailed_merge_status=`{}`)",
                    c.id,
                    snapshot.detailed_merge_status
                ),
                GitLabMergeGate::Blocked => anyhow::bail!(
                    "GitLab MR !{} cannot merge (detailed_merge_status=`{}`)",
                    c.id,
                    snapshot.detailed_merge_status
                ),
            }
        }
        unreachable!("bounded GitLab merge gate always returns or errors")
    }

    fn comment(&self, c: &ChangeRef, body: &str) -> Result<()> {
        // STORY-509: `glab mr note <iid> --message <body>` posts a comment on the
        // MR — the glab equivalent of `gh pr comment`. trace:STORY-509 | ai:claude
        // A pinned client writes to the project it reads: `glab` alone would
        // choose one, in a fork often the upstream. trace:BUG-3164 | ai:claude
        if let Some(pin) = &self.metadata_repo {
            let project = gitlab_encode_project_path(&pin.path);
            let path = format!("projects/{project}/merge_requests/{}/notes", c.id);
            let (out, status) = self.glab_post(&path, &serde_json::json!({ "body": body }))?;
            let mut why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if why.is_empty() {
                why = gitlab_api_message(&out.stdout);
            }
            // Every other HTTP status than 2xx has made this a failure too.
            anyhow::ensure!(
                out.status.success(),
                "glab note failed for !{} (HTTP {status}): {}",
                c.id,
                why.trim_start_matches(": ")
            );
            return Ok(());
        }
        let out = self.glab(&["mr", "note", &c.id.to_string(), "--message", body])?;
        anyhow::ensure!(
            out.status.success(),
            "glab mr note failed for !{}: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    /// `glab mr close` has no closing-comment flag, so the reason is posted
    /// first and the close follows. A failure to post is not allowed to block
    /// the retraction — an open MR that should not be open is the worse of the
    /// two outcomes — but it is surfaced.
    // trace:TASK-1289 | ai:claude
    fn close_change(&self, c: &ChangeRef, reason: &str) -> Result<()> {
        if let Err(e) = self.comment(c, reason) {
            eprintln!(
                "  warning: could not post the close reason on !{}: {e}",
                c.id
            );
        }
        let out = self.glab(&["mr", "close", &c.id.to_string()])?;
        anyhow::ensure!(
            out.status.success(),
            "glab mr close failed for !{}: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    // trace:BUG-1690 | ai:claude
    fn mark_change_ready(&self, c: &ChangeRef) -> Result<()> {
        let out = self.glab(&["mr", "update", &c.id.to_string(), "--ready"])?;
        anyhow::ensure!(
            out.status.success(),
            "glab mr update --ready failed for !{}: {}",
            c.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    fn checkout_change(&self, c: &ChangeRef) -> Result<()> {
        pure_git_checkout(&self.project_root, &c.branch)
    }

    fn list_changes(&self, filter: ChangeFilter) -> Result<Vec<ChangeRef>> {
        // STORY-509: a JSON array of MRs mapped to ChangeRefs. BUG-639: via REST
        // (`…?state=opened|all[&target_branch=<base>]`) — glab 1.36 has no
        // `--output json` on `mr list`. Failed reads are errors. trace:STORY-509 trace:BUG-639 | ai:claude
        let state = if filter.open_only { "opened" } else { "all" };
        let mut fields: Vec<(&str, &str)> = vec![("state", state)];
        if let Some(base) = filter.base.as_deref() {
            fields.push(("target_branch", base));
        }
        let out = self.glab_api_get("projects/:id/merge_requests", &fields)?;
        anyhow::ensure!(
            out.status.success(),
            "glab API MR list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let body = String::from_utf8_lossy(&out.stdout);
        parse_glab_mr_list(&body)
    }
}

// ─────────────────────────── pure-git provider ───────────────────────────

/// Forge-less provider — no PR/MR concept. "Is it merged?" is a git-ancestry
/// query; the existing `(SPEC-ID)`-trailer auto-complete drives completion. Lets
/// any git remote (a fresh GitLab, a bare server) be usable immediately.
pub struct PureGitForge {
    project_root: PathBuf,
}

impl PureGitForge {
    pub fn new(project_root: &Path) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
        }
    }

    fn default_branch(&self) -> String {
        default_branch_of(&self.project_root)
    }
}

impl Forge for PureGitForge {
    // trace:TASK-1529 | ai:codex
    fn authenticated_user_login(&self) -> Result<String> {
        anyhow::bail!("pure-git has no authenticated forge user")
    }

    fn kind(&self) -> ForgeKind {
        ForgeKind::None
    }

    fn open_change(&self, req: OpenChange) -> Result<ChangeRef> {
        anyhow::bail!(
            "pure-git forge-less mode cannot open a real change request for branch `{}`; add a \
             GitHub/GitLab origin or set `[forge] provider` before auto-open",
            req.branch
        )
    }

    fn change_for_branch(&self, branch: &str) -> Result<ChangeLookup> {
        // Pure-git has no PR concept — the branch itself is the change.
        // trace:STORY-516 | ai:claude
        Ok(ChangeLookup::Found(ChangeRef {
            id: 0,
            url: String::new(),
            branch: branch.to_string(),
            base: self.default_branch(),
            title: None,
        }))
    }

    fn change_for_spec(&self, _spec: &str) -> Result<ChangeLookup> {
        // Pure-git has no searchable PR index. trace:STORY-516
        Ok(ChangeLookup::NoChange)
    }

    fn merged_change_for_branch(&self, _branch: &str) -> Result<ChangeLookup> {
        // Pure-git has no merged-PR concept (no PRs at all) — report NoChange,
        // matching the pre-routing behaviour where this lookup degraded to
        // "no merged PR" without a forge CLI. (A git-ancestry "is it on the
        // default branch?" check is a *different* question callers handle
        // separately; conflating it here regressed resolve_stack_base.)
        // trace:STORY-516 | ai:claude
        Ok(ChangeLookup::NoChange)
    }

    fn change_status(&self, c: &ChangeRef) -> Result<ChangeStatus> {
        // Merged iff the branch tip is an ancestor of the default branch.
        let base = if c.base.is_empty() {
            self.default_branch()
        } else {
            c.base.clone()
        };
        let merged = branch_is_ancestor_of(&self.project_root, &c.branch, &base);
        let head_sha = rev_parse(&self.project_root, &c.branch).unwrap_or_default();
        Ok(ChangeStatus {
            state: if merged {
                ChangeState::Merged
            } else {
                ChangeState::Open
            },
            mergeable: crate::forge_observed::Observed::Known(true),
            review: ReviewDecision::None,
            head_sha,
        })
    }

    // Pure-git has no forge object keyed on a change number (`id == 0` is the
    // "the branch IS the change" sentinel, and a number alone names no branch),
    // so the number-keyed metadata reads err. Every migrated caller fails open
    // — "cannot read" degrades exactly as the pre-routing `gh` failure did in
    // a forge-less repo. trace:TASK-963 | ai:claude
    fn change_metadata(
        &self,
        id: u64,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeMetadata> {
        anyhow::bail!("pure-git has no change metadata to read (change {id})")
    }

    // trace:TASK-963 | ai:claude
    fn change_commit_headlines(
        &self,
        id: u64,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<Vec<String>> {
        anyhow::bail!("pure-git has no change commits to read (change {id})")
    }

    fn diff_change(&self, id: u64) -> Result<()> {
        anyhow::bail!("pure-git has no forge change diff (change {id})")
    }

    // trace:TASK-963 | ai:claude
    fn change_reviews(
        &self,
        id: u64,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<ChangeReviews> {
        anyhow::bail!("pure-git has no change reviews to read (change {id})")
    }

    fn ci_status(&self, _target: CiTarget) -> Result<CiStatus> {
        Ok(CiStatus {
            state: CiState::None,
            url: None,
            failing_checks: Vec::new(),
        })
    }

    fn ci_probe_for_branch(&self, _branch: &str) -> Result<CiProbeResult> {
        // Pure-git has no forge CI — nothing to probe. trace:STORY-516
        Ok(CiProbeResult::NoSignal(
            "no forge CI (pure-git)".to_string(),
        ))
    }

    fn watch_ci(&self, _change: &ChangeRef) -> Result<CiState> {
        // Pure-git has no forge CI — nothing to wait on. trace:STORY-516
        Ok(CiState::None)
    }

    fn stream_ci_for_branch(&self, _branch: &str, _interactive: bool) -> Result<CiProbeResult> {
        // Pure-git has no forge CI — nothing to stream. trace:STORY-516
        Ok(CiProbeResult::NoSignal(
            "no forge CI (pure-git)".to_string(),
        ))
    }

    // A pure-git merge is one local operation with no retry or wait, so the
    // guard runs once, immediately before it. trace:STORY-2903 | ai:claude
    fn merge_change_guarded(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
        guard: &mut dyn FnMut() -> Result<()>,
    ) -> Result<MergeResult> {
        guard()?;
        self.merge_change(c, opts, sink)
    }

    fn merge_change(
        &self,
        c: &ChangeRef,
        opts: &MergeOptions,
        _sink: &mut dyn crate::network_retry::RetrySink,
    ) -> Result<MergeResult> {
        let base = if c.base.is_empty() {
            self.default_branch()
        } else {
            c.base.clone()
        };
        // BUG-1774: the corpus half of the merge chokepoint. Pure-git's change
        // id is 0 ("the branch IS the change"), so the gate reads the
        // spec-keyed artifacts its branch names; the head is the local branch
        // tip. trace:BUG-1774 | ai:claude
        crate::gate::merge_hold_core::enforce_corpus_gate_before_merge(
            &self.project_root,
            c.id,
            &corpus_gate_spec_hints(&self.project_root, c),
            // TASK-1968: the branch merges into `base`; there is no forge to
            // read it from. trace:TASK-1968 | ai:claude
            Some(base.as_str()),
            || {
                opts.match_head
                    .clone()
                    .or_else(|| rev_parse(&self.project_root, &c.branch))
            },
        )?;
        let git = |args: &[&str]| -> std::io::Result<std::process::Output> {
            Command::new("git")
                .arg("-C")
                .arg(&self.project_root)
                .args(args)
                .output()
        };
        // Change branch and base names never reach git as options.
        // trace:BUG-1622 | ai:claude
        crate::git_arg_guard::reject_option_like("change branch", &c.branch)?;
        crate::git_arg_guard::reject_option_like("change base", &base)?;
        // TASK-1458: pure-git has no forge-side head check, so compare the
        // local branch head with the approved pin before touching anything.
        // trace:TASK-1458 | ai:claude
        if let Some(pin) = opts.match_head.as_deref() {
            let head = rev_parse(&self.project_root, &c.branch).unwrap_or_default();
            anyhow::ensure!(
                head_matches_pin(pin, &head),
                "pure-git merge: branch {} head {} is not the approved {}; re-review the new head before merging",
                c.branch,
                if head.is_empty() { "unreadable" } else { crate::gate::review_verdict::short_sha(&head) },
                crate::gate::review_verdict::short_sha(pin)
            );
        }
        // Checkout base, then land the branch onto it.
        anyhow::ensure!(
            git(&["checkout", &base, "--"])?.status.success(),
            "pure-git merge: could not checkout {base}"
        );
        // STORY-516: unified merge_change contract — bail (Err) on the first
        // failing git step rather than returning Ok{merged:false}. trace:STORY-516
        match opts.method {
            MergeMethod::Squash => {
                // `git merge --squash` STAGES the branch's changes WITHOUT
                // committing — a commit must follow, or base is left unchanged
                // with a dirty index (the merge silently no-ops). Commit with
                // the caller's subject (or the branch head's) so the
                // `(SPEC-ID)` trailer survives and trailer-driven auto-complete
                // still fires. trace:STORY-516 | ai:claude
                anyhow::ensure!(
                    git(&[
                        "merge",
                        "--squash",
                        crate::git_arg_guard::END_OF_OPTIONS,
                        &c.branch
                    ])?
                    .status
                    .success(),
                    "pure-git merge: `git merge --squash {}` failed",
                    c.branch
                );
                let subject = opts.squash_subject.clone().unwrap_or_else(|| {
                    branch_head_subject(&self.project_root, &c.branch)
                        .unwrap_or_else(|| format!("Merge {} into {}", c.branch, base))
                });
                // TASK-2115: the squash body (the `aida: no-complete`
                // declaration) is part of the commit on main here too.
                // trace:TASK-1951 trace:TASK-2115 | ai:claude
                let mut commit = vec!["commit", "-m", subject.as_str()];
                if let Some(body) = opts.squash_body.as_deref().filter(|b| !b.trim().is_empty()) {
                    commit.extend(["-m", body]);
                }
                anyhow::ensure!(
                    git(&commit)?.status.success(),
                    "pure-git merge: commit after squash failed"
                );
            }
            // `--no-edit` keeps the default merge message without opening an
            // editor (which would hang a non-interactive ship/drain).
            MergeMethod::Merge => {
                let mut args = vec!["merge", "--no-ff", "--no-edit"];
                let subject;
                // trace:STORY-2733 | ai:codex
                if let Some(body) = opts.squash_body.as_deref() {
                    subject = opts
                        .squash_subject
                        .clone()
                        .unwrap_or_else(|| format!("Merge {} into {}", c.branch, base));
                    args.extend(["-m", &subject, "-m", body]);
                }
                args.extend([crate::git_arg_guard::END_OF_OPTIONS, &c.branch]);
                anyhow::ensure!(
                    git(&args)?.status.success(),
                    "pure-git merge: `git merge --no-ff {}` failed",
                    c.branch
                );
            }
            MergeMethod::Rebase => anyhow::ensure!(
                git(&["rebase", crate::git_arg_guard::END_OF_OPTIONS, &c.branch])?
                    .status
                    .success(),
                "pure-git merge: `git rebase {}` failed",
                c.branch
            ),
        }
        // STORY-516: forge-side branch delete after a successful pure-git merge.
        if opts.delete_branch {
            let _ = git(&[
                "branch",
                "-D",
                crate::git_arg_guard::END_OF_OPTIONS,
                &c.branch,
            ]);
        }
        let sha = rev_parse(&self.project_root, &base);
        Ok(MergeResult {
            merged: true,
            sha,
            method: opts.method,
        })
    }

    fn comment(&self, _c: &ChangeRef, _body: &str) -> Result<()> {
        Ok(()) // pure-git: nowhere to post; callers may log.
    }

    /// Vacuously satisfied, not silently ignored: pure-git never published a
    /// change, so the caller's "no open change remains" postcondition already
    /// holds.
    // trace:TASK-1289 | ai:claude
    fn close_change(&self, _c: &ChangeRef, _reason: &str) -> Result<()> {
        Ok(())
    }

    /// Pure git has no draft concept, so a reused change is never
    /// draft-blocked — vacuously ready.
    // trace:BUG-1690 | ai:claude
    fn mark_change_ready(&self, _c: &ChangeRef) -> Result<()> {
        Ok(())
    }

    fn checkout_change(&self, c: &ChangeRef) -> Result<()> {
        pure_git_checkout(&self.project_root, &c.branch)
    }

    fn list_changes(&self, _filter: ChangeFilter) -> Result<Vec<ChangeRef>> {
        Ok(Vec::new())
    }
}

// ─────────────────────────── glab JSON mapping (STORY-509) ───────────────────────────
//
// These are the *pure* mapping fns the GitLabForge trait methods feed `glab`'s
// `--output json` through. Keeping them separate from the shell-out keeps them
// unit-testable with captured-fixture JSON — no live GitLab needed (glab's
// `--output json` emits the GitLab REST object verbatim, so a fixture is
// faithful). trace:STORY-509 | ai:claude

/// Map a GitLab MR `state` token to the forge-neutral [`ChangeState`].
/// GitLab uses `opened` / `merged` / `closed` / `locked`. trace:STORY-509
fn glab_state_from_str(s: &str) -> ChangeState {
    match s {
        "merged" => ChangeState::Merged,
        "closed" | "locked" => ChangeState::Closed,
        // "opened" and anything unexpected default to Open.
        _ => ChangeState::Open,
    }
}

/// Build a [`ChangeRef`] from one MR JSON object. `branch_hint` supplies the
/// source-branch label when the JSON omits it (it normally carries
/// `source_branch`, so the hint is a fallback). trace:STORY-509 | ai:claude
fn change_ref_from_glab_mr(mr: &serde_json::Value, branch_hint: &str) -> Option<ChangeRef> {
    let id = mr.get("iid").and_then(|v| v.as_u64())?;
    let url = mr
        .get("web_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let branch = mr
        .get("source_branch")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(branch_hint)
        .to_string();
    let base = mr
        .get("target_branch")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = mr
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Some(ChangeRef {
        id,
        url,
        branch,
        base,
        title,
    })
}

/// Map the output of a `glab mr list … --output json` invocation to a
/// [`ChangeLookup`], preserving the BUG-257 transient-vs-definitive distinction
/// the orchestrator's phase-1 verdict depends on:
///   - `glab` not on PATH (invoke error)       → `CliMissing`
///   - non-zero exit, stderr smells transient   → `Unreachable(stderr)`
///   - non-zero exit otherwise                  → `CliFailed(stderr)`
///   - clean exit, empty array                  → `NoChange`
///   - clean exit, ≥1 MR                         → `Found(first)`
///   - clean exit, unparseable JSON             → `CliFailed(parse-error)`
///     trace:STORY-509 trace:BUG-257 | ai:claude
fn glab_lookup_from_list_output(
    out: Result<std::process::Output>,
    branch_hint: &str,
) -> ChangeLookup {
    let out = match out {
        Ok(o) => o,
        // The only Err `glab(...)` produces is "could not invoke glab" — the CLI
        // is not on PATH. Map to the CliMissing arm so callers print the install
        // hint rather than treating it as a definitive "no change". | ai:claude
        // BUG-1594: a scoped-ceiling timeout is not a missing CLI — keep it
        // an honest "unreachable/timed out". trace:BUG-1594 | ai:claude
        Err(e) if e.to_string() == crate::FORGE_LOOKUP_TIMED_OUT => {
            return ChangeLookup::Unreachable(crate::FORGE_LOOKUP_TIMED_OUT.to_string())
        }
        Err(_) => return ChangeLookup::CliMissing,
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if glab_stderr_is_transient(&stderr) {
            return ChangeLookup::Unreachable(stderr);
        }
        return ChangeLookup::CliFailed(stderr);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return ChangeLookup::NoChange;
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Array(arr)) => match arr.first() {
            Some(mr) => match change_ref_from_glab_mr(mr, branch_hint) {
                Some(c) => ChangeLookup::Found(c),
                None => ChangeLookup::CliFailed("glab MR JSON missing `iid`".to_string()),
            },
            None => ChangeLookup::NoChange,
        },
        Ok(_) => ChangeLookup::CliFailed("glab mr list JSON was not an array".to_string()),
        Err(e) => ChangeLookup::CliFailed(format!("could not parse glab mr list JSON: {e}")),
    }
}

/// Enumerate open MR ownership using case-insensitive spec-ID containment in
/// title, description or source_branch (binding advisor ruling PR-3774 round 2).
/// Every row must retain all ownership evidence; only an explicit null description
/// means an empty body. The caller follows full pages before declaring absence.
// trace:BUG-2516 | ai:codex
fn glab_spec_matches_page(
    out: Result<std::process::Output>,
    identifies_spec: impl Fn(&str, &str, &str) -> bool,
) -> std::result::Result<(usize, Vec<ChangeRef>), ChangeLookup> {
    let out = match out {
        Ok(out) if out.status.success() => out,
        other => return Err(glab_lookup_from_list_output(other, "")),
    };
    let rows = match serde_json::from_slice::<serde_json::Value>(&out.stdout) {
        Ok(serde_json::Value::Array(rows)) => rows,
        _ => {
            return Err(ChangeLookup::CliFailed(
                "invalid GitLab search response".into(),
            ))
        }
    };
    let mut matches = Vec::new();
    for row in &rows {
        let field = |name: &str| row.get(name).and_then(|v| v.as_str());
        let description = match row.get("description") {
            Some(serde_json::Value::Null) => Some(""),
            Some(value) => value.as_str(),
            None => None,
        };
        let (Some(_id), Some(title), Some(description), Some(branch)) = (
            row.get("iid").and_then(|v| v.as_u64()).filter(|id| *id > 0),
            field("title"),
            description,
            field("source_branch"),
        ) else {
            return Err(ChangeLookup::CliFailed(
                "GitLab search could not establish open-change evidence: incomplete ownership fields".into(),
            ));
        };
        if field("state").is_some_and(|state| !state.eq_ignore_ascii_case("opened")) {
            continue;
        }
        if identifies_spec(title, description, branch) {
            matches.extend(change_ref_from_glab_mr(row, ""));
        }
    }
    Ok((rows.len(), matches))
}

/// Heuristic: does a `glab` stderr indicate a *transient* network/API outage
/// (→ `Unreachable`, treated as Inconclusive) rather than a definitive failure
/// (auth, not-found)? Mirrors the spirit of the gh-side BUG-257 classification.
/// trace:STORY-509 trace:BUG-257 | ai:claude
fn glab_stderr_is_transient(stderr: &str) -> bool {
    let stderr = stderr.strip_suffix(GLAB_UNREADABLE_HTTP).unwrap_or(stderr);
    // external-prose-classifier: forge::glab_stderr_is_transient
    let stderr = stderr.trim().to_ascii_lowercase();
    let detail = if stderr.starts_with("get ") {
        stderr.split_once(": ").map_or("", |(_, detail)| detail)
    } else {
        stderr.as_str()
    };
    let status = detail
        .strip_prefix("received ")
        .or_else(|| detail.strip_prefix("http "))
        .unwrap_or(detail)
        .split_ascii_whitespace()
        .next()
        .filter(|code| code.len() == 3)
        .and_then(|code| code.parse::<u16>().ok());
    if let Some(status) = status {
        return matches!(status, 502..=504);
    }
    let failure = if detail.starts_with("dial tcp ") || detail.starts_with("dial tcp: ") {
        detail.rsplit(": ").next().unwrap_or(detail)
    } else {
        detail.strip_prefix("net/http: ").unwrap_or(detail)
    };
    aida_core::external_tool_output::GLAB_NETWORK_TRANSIENT.contains(&failure)
        || detail
            .strip_prefix("could not resolve host: ")
            .is_some_and(|host| !host.is_empty() && host.split_ascii_whitespace().count() == 1)
}

#[derive(Debug, PartialEq, Eq)]
enum GitLabMergeGate {
    Ready,
    Wait,
    Blocked,
}

#[derive(Debug, PartialEq, Eq)]
struct GitLabMergeSnapshot {
    state: String,
    detailed_merge_status: String,
    rebase_in_progress: bool,
    head_sha: String,
    /// The MR title: GitLab's own squash subject, kept when AIDA supplies
    /// only a squash body (TASK-2115).
    title: String,
}

#[derive(Debug, PartialEq, Eq)]
struct GitLabMergeApiRequest {
    path: String,
    fields: Vec<(String, String)>,
}

/// Return the exact GitLab mutation shape for each merge method. Rebase is a
/// distinct transition; after it completes, callers request the non-squash
/// merge shape.
// trace:BUG-1232 | ai:codex
fn gitlab_merge_api_shape(
    mr_path: &str,
    opts: &MergeOptions,
    request_rebase: bool,
    reviewed_head_sha: &str,
    mr_title: &str,
) -> GitLabMergeApiRequest {
    if matches!(opts.method, MergeMethod::Rebase) && request_rebase {
        return GitLabMergeApiRequest {
            path: format!("{mr_path}/rebase"),
            fields: Vec::new(),
        };
    }
    let mut fields = vec![
        ("sha".into(), reviewed_head_sha.into()),
        (
            "squash".into(),
            matches!(opts.method, MergeMethod::Squash).to_string(),
        ),
        (
            "should_remove_source_branch".into(),
            opts.delete_branch.to_string(),
        ),
    ];
    // TASK-2115: GitLab's squash message is subject and body in one field,
    // so a squash body (the `aida: no-complete` declaration) rides along
    // with the subject, which falls back to the MR title.
    // trace:TASK-1951 trace:TASK-2115 | ai:claude
    let subject = opts
        .squash_subject
        .as_deref()
        .or_else(|| (!mr_title.trim().is_empty()).then_some(mr_title));
    let message = match (subject, opts.squash_body.as_deref()) {
        (Some(subject), Some(body)) if matches!(opts.method, MergeMethod::Squash) => {
            Some(format!("{subject}\n\n{body}"))
        }
        _ => opts.squash_subject.clone(),
    };
    if let Some(message) = message {
        fields.push(("squash_commit_message".into(), message));
    }
    // A post-rebase `/merge` (squash=false) still creates a merge commit on
    // merge-commit and semi-linear projects, so it carries the audit too.
    // trace:STORY-2733 | ai:codex
    // trace:STORY-2733 | ai:claude
    if matches!(opts.method, MergeMethod::Merge | MergeMethod::Rebase) {
        if let Some(body) = &opts.squash_body {
            fields.push((
                "merge_commit_message".into(),
                format!("{}\n\n{body}", subject.unwrap_or(mr_title)),
            ));
        }
    }
    GitLabMergeApiRequest {
        path: format!("{mr_path}/merge"),
        fields,
    }
}

/// One `gh pr view --json state,mergeable,reviewDecision,headRefOid` TSV line.
// trace:STORY-2401 | ai:claude
pub(crate) fn parse_github_change_status(line: &str) -> Observed<ChangeStatus> {
    // trace:STORY-2401 | ai:codex
    // A successful CLI exit alone cannot establish a settled status.
    let fields: Vec<_> = line.trim_end_matches(['\r', '\n']).split('\t').collect();
    if fields.len() != 4 || fields[3].trim().is_empty() {
        return Observed::Transient("gh pr view returned an incomplete status".into());
    }
    let state = match fields[0] {
        "OPEN" => ChangeState::Open,
        "MERGED" => ChangeState::Merged,
        "CLOSED" => ChangeState::Closed,
        _ => return Observed::Transient("gh pr view returned an unknown state".into()),
    };
    let mergeable = github_mergeable(fields[1]);
    let review = match fields[2] {
        "APPROVED" => ReviewDecision::Approved,
        "CHANGES_REQUESTED" => ReviewDecision::ChangesRequested,
        "REVIEW_REQUIRED" => ReviewDecision::ReviewRequired,
        _ => ReviewDecision::None,
    };
    let head_sha = fields[3].to_string();
    Observed::Known(ChangeStatus {
        state,
        mergeable,
        review,
        head_sha,
    })
}

/// GitHub's `mergeable` field: `MERGEABLE` and `CONFLICTING` are settled;
/// `UNKNOWN` (or an empty field) means GitHub has not computed it yet. That
/// is `Pending`, which TASK-2794 found being read as "not mergeable".
// trace:STORY-2401 trace:TASK-2794 | ai:claude
pub(crate) fn github_mergeable(field: &str) -> crate::forge_observed::Observed<bool> {
    use crate::forge_observed::Observed;
    match field.trim() {
        "MERGEABLE" => Observed::Known(true),
        "CONFLICTING" => Observed::Known(false),
        "" => Observed::Pending("GitHub reported no mergeability".to_string()),
        other => Observed::Pending(format!("GitHub mergeability is {other}")),
    }
}

/// GitLab's mergeability: `detailed_merge_status` (modern) or `merge_status`
/// (legacy). The temporary states [`classify_gitlab_merge_status`] waits on
/// are `Pending`; a missing field is `Pending`; anything else is settled.
// trace:STORY-2401 | ai:claude
fn gitlab_mergeable(
    detailed: Option<&str>,
    legacy: Option<&str>,
) -> crate::forge_observed::Observed<bool> {
    use crate::forge_observed::Observed;
    match (detailed, legacy) {
        (Some(d), _) => match classify_gitlab_merge_status(d) {
            GitLabMergeGate::Ready => Observed::Known(true),
            GitLabMergeGate::Wait => Observed::Pending(format!("GitLab merge status is {d}")),
            GitLabMergeGate::Blocked => Observed::Known(false),
        },
        (None, Some("can_be_merged")) => Observed::Known(true),
        (None, Some("cannot_be_merged" | "cannot_be_merged_recheck")) => Observed::Known(false),
        (None, Some(other)) => Observed::Pending(format!("GitLab merge status is {other}")),
        (None, None) => Observed::Pending("GitLab reported no merge status".to_string()),
    }
}

// GitLab documents these as temporary mergeability states. In particular,
// `ci_must_pass` can briefly remain after the head pipeline turns green; that
// race was the live BUG-1232 failure. Everything unknown fails closed and is
// surfaced verbatim for shelving rather than guessed mergeable.
// trace:BUG-1232 | ai:codex
fn classify_gitlab_merge_status(status: &str) -> GitLabMergeGate {
    match status {
        "mergeable" => GitLabMergeGate::Ready,
        // `unchecked` = GitLab has not computed mergeability yet (a fresh MR):
        // transient like `checking`, never a reason to shelve. trace:BUG-1232 | ai:claude
        "ci_must_pass" | "ci_still_running" | "checking" | "preparing" | "unchecked"
        | "approvals_syncing" => GitLabMergeGate::Wait,
        _ => GitLabMergeGate::Blocked,
    }
}

fn parse_gitlab_merge_snapshot(body: &str) -> Result<GitLabMergeSnapshot> {
    let value: serde_json::Value = serde_json::from_str(body.trim())?;
    Ok(GitLabMergeSnapshot {
        title: value
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        state: value
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        detailed_merge_status: value
            .get("detailed_merge_status")
            .and_then(|v| v.as_str())
            .or_else(|| value.get("merge_status").and_then(|v| v.as_str()))
            .unwrap_or("unknown")
            .to_string(),
        rebase_in_progress: value
            .get("rebase_in_progress")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        head_sha: value
            .get("sha")
            .and_then(|v| v.as_str())
            .or_else(|| {
                value
                    .get("diff_refs")
                    .and_then(|v| v.get("head_sha"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("")
            .to_string(),
    })
}

// trace:BUG-2974 | ai:codex
fn read_glab_api_response(out: &mut Output) -> Result<u64> {
    read_glab_response(out, |_| {})
}

fn gitlab_next_page(headers: &[u8]) -> bool {
    String::from_utf8_lossy(headers).lines().any(|line| {
        let (name, value) = line.split_once(':').unwrap_or_default();
        let next = |part: &str| part.trim_start().starts_with(r#"rel="next""#);
        (name.eq_ignore_ascii_case("x-next-page") && !value.trim().is_empty())
            || (name.eq_ignore_ascii_case("link") && value.split(';').skip(1).any(next))
    })
}

fn read_glab_response(out: &mut Output, headers: impl FnOnce(&[u8])) -> Result<u64> {
    use std::os::unix::process::ExitStatusExt as _;

    let mut lines = out.stdout.split_inclusive(|&byte| byte == b'\n');
    let status_line = lines.next().unwrap_or_default();
    let status_text = String::from_utf8_lossy(status_line);
    let mut fields = status_text.split_ascii_whitespace();
    let status = fields
        .next()
        .filter(|version| matches!(*version, "HTTP/1.0" | "HTTP/1.1" | "HTTP/2.0" | "HTTP/3.0"))
        .and_then(|_| fields.next())
        .filter(|code| code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|code| code.parse::<u64>().ok())
        .filter(|code| (100..600).contains(code))
        .context("glab did not return a readable HTTP status line")?;
    let mut body_start = status_line.len();
    let separated = lines.any(|line| {
        body_start += line.len();
        matches!(line, b"\n" | b"\r\n")
    });
    anyhow::ensure!(separated, "glab did not terminate the HTTP headers");
    headers(&out.stdout[status_line.len()..body_start]);
    out.stdout.drain(..body_start);
    if out.status.success() && !(200..300).contains(&status) {
        out.status = std::process::ExitStatus::from_raw(1 << 8);
    }
    Ok(status)
}

fn expect_gitlab_put_result(
    path: &str,
    status: u64,
    body: &[u8],
    accepted: impl FnOnce(&serde_json::Value) -> bool,
) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    if value.is_object() && accepted(&value) {
        return Ok(());
    }
    let state = value
        .get("state")
        .filter(|state| !state.is_object() && !state.is_array())
        .map_or_else(String::new, |state| format!(" (state {state})"));
    anyhow::bail!("GitLab PUT {path} result is unknown (HTTP {status}){state}")
}

// GitLab rejects the optimistic `sha` merge parameter with 409 when the MR
// head moved after it was inspected. That is a stale review, not a transient
// mergeability race: retrying against a newly read SHA could merge unreviewed
// code. trace:BUG-1232 | ai:codex
fn gitlab_merge_response_is_stale_head(body: &[u8]) -> bool {
    // external-prose-classifier: forge::gitlab_merge_response_is_stale_head
    let Some(response) = parse_gitlab_api_error(body) else {
        return false;
    };
    let tokens = aida_core::external_tool_output::GITLAB_STALE_HEAD_MESSAGES;
    aida_core::external_tool_output::contains_any_case_insensitive(&response.message, &tokens[..2])
        || (response.message.to_ascii_lowercase().contains("sha")
            && aida_core::external_tool_output::contains_any_case_insensitive(
                &response.message,
                &tokens[2..],
            ))
}

fn gitlab_merge_response_is_retryable(status: u64, body: &[u8]) -> bool {
    // external-prose-classifier: forge::gitlab_merge_response_is_retryable
    if aida_core::external_tool_output::GITLAB_RETRYABLE_MERGE_STATUSES.contains(&status) {
        return true;
    }
    let Some(response) = parse_gitlab_api_error(body) else {
        return false;
    };
    aida_core::external_tool_output::contains_any_case_insensitive(
        &response.message,
        aida_core::external_tool_output::GITLAB_RETRYABLE_MERGE_MESSAGES,
    )
}

#[derive(Debug, PartialEq, Eq)]
struct GitLabApiError {
    message: String,
}

/// Parse only documented GitLab REST error fields. `glab` wrapper prose is not
/// part of the API response and must never influence merge authorization.
// trace:BUG-1310 | ai:codex
fn parse_gitlab_api_error(body: &[u8]) -> Option<GitLabApiError> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let message = value
        .get("message")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    Some(GitLabApiError { message })
}

/// Extract only GitLab's JSON message. Arbitrary CLI prose is deliberately
/// discarded because glab's wrapper is the source of BUG-1232's false auth
/// diagnosis.
fn gitlab_api_message(body: &[u8]) -> String {
    parse_gitlab_api_error(body)
        .filter(|response| !response.message.is_empty())
        .map(|response| format!(": {}", response.message))
        .unwrap_or_default()
}

/// Map a `glab mr view <iid> --output json` body to a [`ChangeStatus`]. GitLab
/// review semantics differ from GitHub's single review-decision (approvals are a
/// separate rule-count API), so slice-3 reports `ReviewDecision::None` — the
/// merge round-trip the spec targets keys off state + mergeable, not a review
/// gate. `mergeable` is derived from `detailed_merge_status` (preferred) or the
/// legacy `merge_status`; `head_sha` from `sha`/`diff_refs.head_sha`.
/// trace:STORY-509 | ai:claude
fn parse_glab_mr_status(body: &str) -> Result<ChangeStatus> {
    let v: serde_json::Value =
        serde_json::from_str(body.trim()).context("glab mr view did not return valid JSON")?;
    let state = glab_state_from_str(v.get("state").and_then(|s| s.as_str()).unwrap_or(""));
    // GitLab's modern field is `detailed_merge_status` ("mergeable" when ready);
    // older servers use `merge_status` ("can_be_merged"). Accept either.
    let mergeable = gitlab_mergeable(
        v.get("detailed_merge_status").and_then(|s| s.as_str()),
        v.get("merge_status").and_then(|s| s.as_str()),
    );
    let head_sha = v
        .get("sha")
        .and_then(|s| s.as_str())
        .or_else(|| {
            v.get("diff_refs")
                .and_then(|d| d.get("head_sha"))
                .and_then(|s| s.as_str())
        })
        .unwrap_or("")
        .to_string();
    Ok(ChangeStatus {
        state,
        mergeable,
        review: ReviewDecision::None,
        head_sha,
    })
}

// ─────────────────────── change-metadata parsers (TASK-963) ───────────────────────

// Preserve bounded single reads and emit BUG-286 notices for transport retries.
// Definitive refusals are settled outcomes and never retried.
// trace:STORY-2401 | ai:codex
pub(crate) fn observe_metadata_with_retry(
    id: u64,
    cfg: &crate::network_retry::RetryConfig,
    sink: &mut dyn crate::network_retry::RetrySink,
    mut read: impl FnMut() -> Option<std::process::Output>,
) -> Observed<std::result::Result<ChangeMetadata, String>> {
    for attempt in 1..=cfg.max_attempts.max(1) {
        let reply = crate::forge_observed::observe_gh(read());
        match reply {
            Observed::Known(crate::forge_observed::GhReply::Ok(body)) => {
                return parse_github_metadata_observation(&body).map(Ok)
            }
            Observed::Known(crate::forge_observed::GhReply::Refused(why)) => {
                return Observed::Known(Err(why))
            }
            Observed::Transient(ref why) if attempt < cfg.max_attempts => {
                let delay = cfg
                    .base_delay
                    .saturating_mul(cfg.factor.saturating_pow(attempt - 1));
                if crate::forge_lookup::forge_lookup_deadline().is_some_and(|deadline| {
                    deadline.saturating_duration_since(std::time::Instant::now()) <= delay
                }) {
                    return Observed::Transient(crate::FORGE_LOOKUP_TIMED_OUT.into());
                }
                sink.on_retry(&crate::network_retry::RetryEvent {
                    label: format!("gh pr view {id} --json metadata"),
                    attempt,
                    max: cfg.max_attempts,
                    backoff_ms: delay.as_millis() as u64,
                    stderr_snippet: why.clone(),
                });
                std::thread::sleep(delay);
            }
            Observed::Transient(why) | Observed::Pending(why) => return Observed::Transient(why),
        }
    }
    unreachable!()
}

/// Parse complete, recognized GitHub metadata without inventing defaults.
// trace:STORY-2401 | ai:codex
pub(crate) fn parse_github_metadata_observation(body: &str) -> Observed<ChangeMetadata> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Observed::Transient("metadata read returned malformed JSON".into());
    };
    if !matches!(v["state"].as_str(), Some("OPEN" | "CLOSED" | "MERGED"))
        || !v["headRefOid"].as_str().is_some_and(is_full_commit_sha)
        || !v["baseRefName"].as_str().is_some_and(|s| !s.is_empty())
        || !v["headRefName"].as_str().is_some_and(|s| !s.is_empty())
    {
        return Observed::Transient(
            "metadata read returned incomplete or unrecognized evidence".into(),
        );
    }
    Observed::Known(parse_gh_change_metadata(&v))
}

/// Map a `gh pr view --json state,title,baseRefName,headRefName,headRefOid,
/// isCrossRepository,headRepository,isDraft` object to [`ChangeMetadata`].
/// Lenient — missing fields degrade to empty/false (required-field policy
/// belongs to the caller; the reviewer pre-flight's `PrInfo` adapter enforces
/// non-empty refs, matching `pr_rebase::parse_pr_info`). Pure so the field
/// mapping is unit-testable without spawning `gh`.
// trace:TASK-963 | ai:claude
// trace:STORY-2401 | ai:codex
fn parse_gh_change_metadata(json: &serde_json::Value) -> ChangeMetadata {
    let s = |key: &str| -> String {
        json.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let state = match s("state").as_str() {
        "MERGED" => ChangeState::Merged,
        "CLOSED" => ChangeState::Closed,
        _ => ChangeState::Open,
    };
    // Same headRepository fallback chain as `pr_rebase::parse_pr_info`:
    // nameWithOwner, else owner (string or {login}).
    let head_repo = json
        .get("headRepository")
        .and_then(|hr| hr.get("nameWithOwner").or_else(|| hr.get("owner")))
        .and_then(|v| {
            if let Some(s) = v.as_str() {
                Some(s.to_string())
            } else {
                v.get("login")
                    .and_then(|l| l.as_str())
                    .map(|s| s.to_string())
            }
        });
    ChangeMetadata {
        state,
        title: s("title"),
        author: json
            .get("author")
            .and_then(|a| a.get("login"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        merged_at: json
            .get("mergedAt")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc)),
        base_ref: s("baseRefName"),
        head_ref: s("headRefName"),
        head_sha: s("headRefOid"),
        is_draft: json
            .get("isDraft")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        is_cross_repository: json
            .get("isCrossRepository")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        head_repo,
    }
}

/// Map a `gh pr view --json reviewDecision,latestReviews` body to
/// [`ChangeReviews`]. Delegates to the TASK-250 pure parser (single source of
/// truth for the latest-approver selection) and lifts gh's decision token into
/// the forge-neutral enum. `None` when the body isn't the expected JSON.
// trace:TASK-963 | ai:claude
fn parse_gh_change_reviews(stdout: &str) -> Option<ChangeReviews> {
    let pd = crate::parse_review_decision_json(stdout)?;
    let decision = match pd.decision.as_str() {
        "APPROVED" => ReviewDecision::Approved,
        "CHANGES_REQUESTED" => ReviewDecision::ChangesRequested,
        "REVIEW_REQUIRED" => ReviewDecision::ReviewRequired,
        _ => ReviewDecision::None,
    };
    Some(ChangeReviews {
        decision,
        approver: pd.approver,
    })
}

/// Map a single-MR GitLab REST object to [`ChangeMetadata`]. Field notes:
/// draft is the modern `draft` bool (legacy `work_in_progress` accepted);
/// cross-repo is `source_project_id` ≠ `target_project_id` (both must be
/// present — degrade to false otherwise); GitLab names no head-repo *path* on
/// the MR object, so `head_repo` is `None`.
// trace:TASK-963 | ai:claude
fn parse_glab_mr_metadata(body: &str) -> Result<ChangeMetadata> {
    let v: serde_json::Value =
        serde_json::from_str(body.trim()).context("glab MR read did not return valid JSON")?;
    anyhow::ensure!(v.is_object(), "glab MR JSON was not an object");
    let s = |key: &str| -> String {
        v.get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    let state = glab_state_from_str(v.get("state").and_then(|x| x.as_str()).unwrap_or(""));
    let head_sha = v
        .get("sha")
        .and_then(|x| x.as_str())
        .or_else(|| {
            v.get("diff_refs")
                .and_then(|d| d.get("head_sha"))
                .and_then(|x| x.as_str())
        })
        .unwrap_or("")
        .to_string();
    let is_draft = v
        .get("draft")
        .and_then(|x| x.as_bool())
        .or_else(|| v.get("work_in_progress").and_then(|x| x.as_bool()))
        .unwrap_or(false);
    let is_cross_repository = match (
        v.get("source_project_id").and_then(|x| x.as_u64()),
        v.get("target_project_id").and_then(|x| x.as_u64()),
    ) {
        (Some(src), Some(dst)) => src != dst,
        _ => false,
    };
    Ok(ChangeMetadata {
        state,
        title: s("title"),
        author: v
            .get("author")
            .and_then(|a| a.get("username"))
            .and_then(|x| x.as_str())
            .map(str::to_string),
        merged_at: v
            .get("merged_at")
            .and_then(|x| x.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc)),
        base_ref: s("target_branch"),
        head_ref: s("source_branch"),
        head_sha,
        is_draft,
        is_cross_repository,
        head_repo: None,
    })
}

/// Map a `projects/:id/merge_requests/:iid/commits` REST array to the commit
/// headlines, oldest-last as GitLab returns them (newest first) — callers only
/// scan for `(SPEC-ID)` trailers, so order is not load-bearing. Each commit
/// object carries the headline as `title`.
// trace:TASK-963 | ai:claude
fn parse_glab_mr_commit_headlines(body: &str) -> Result<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(body.trim())
        .context("glab MR commits read did not return valid JSON")?;
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("glab MR commits JSON was not an array"))?;
    Ok(arr
        .iter()
        .filter_map(|c| c.get("title").and_then(|t| t.as_str()))
        .map(|t| t.to_string())
        .collect())
}

/// Map a `projects/:id/merge_requests/:iid/approvals` REST object to
/// [`ChangeReviews`] — the GitLab reviewDecision-from-approvals rule:
///   - `approved == true` (or any `approved_by` entry) → `Approved`, approver =
///     the last approving user's username;
///   - approvals still outstanding (`approvals_left` > 0, or
///     `approvals_required` > 0 when `approvals_left` is absent) → `ReviewRequired`;
///   - otherwise → `None` (no approval rules configured).
/// GitLab's approvals API has no changes-requested state, so
/// `ChangesRequested` never arises here.
// trace:TASK-963 | ai:claude
fn parse_glab_mr_approvals(body: &str) -> Result<ChangeReviews> {
    let v: serde_json::Value = serde_json::from_str(body.trim())
        .context("glab MR approvals read did not return valid JSON")?;
    anyhow::ensure!(v.is_object(), "glab MR approvals JSON was not an object");
    let approver = v
        .get("approved_by")
        .and_then(|a| a.as_array())
        .and_then(|entries| {
            entries
                .iter()
                .filter_map(|e| {
                    e.get("user")
                        .and_then(|u| u.get("username"))
                        .and_then(|s| s.as_str())
                })
                .next_back()
                .map(|s| s.to_string())
        });
    let approved =
        v.get("approved").and_then(|x| x.as_bool()).unwrap_or(false) || approver.is_some();
    let outstanding = v
        .get("approvals_left")
        .and_then(|x| x.as_u64())
        .or_else(|| v.get("approvals_required").and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let decision = if approved {
        ReviewDecision::Approved
    } else if outstanding > 0 {
        ReviewDecision::ReviewRequired
    } else {
        ReviewDecision::None
    };
    Ok(ChangeReviews { decision, approver })
}

// ─────────────────────────── GitLab CI mapping (STORY-510) ───────────────────────────
//
// GitLab CI is *pipeline*-scoped, not MR-scoped: `glab api -X GET
// projects/:id/pipelines?ref=<branch>` (TASK-962 — glab 1.36 has no `-F json`
// on `ci list`/`pipeline list`, so the read moved to the same REST surface
// BUG-639 used for MRs) returns the GitLab REST pipeline objects for a ref. We
// map the newest pipeline's `status` to the forge-neutral CI types, mirroring
// the GitHub-Actions mapping in GitHubForge::ci_status /
// probe_ci_state_for_branch. The status token vocabulary is GitLab's pipeline
// FSM:
//   created / waiting_for_resource / preparing / pending / running / scheduled
//   success / failed / canceled / skipped / manual
// trace:STORY-510 trace:TASK-962 | ai:claude

/// Map a single GitLab pipeline `status` token to the forge-neutral
/// [`CiState`]. In-flight states (created/pending/running/…) → `Running`;
/// `success` → `Success`; `failed`/`canceled` → `Failed` (a canceled pipeline
/// did not pass, so a CI-wait must treat it as a failure); `skipped`/`manual`
/// are non-failing terminal states (nothing to block on) → `Success`; an empty
/// or unknown token → `None` (no signal). trace:STORY-510 | ai:claude
pub(crate) fn glab_ci_state_from_status(status: &str) -> CiState {
    match status {
        "success" => CiState::Success,
        "failed" | "canceled" | "cancelled" => CiState::Failed,
        // Non-failing terminal states — the pipeline reached an end without a
        // failure, so a CI-wait should not block or fail on them.
        "skipped" | "manual" => CiState::Success,
        // Every in-flight / queued state.
        "created" | "waiting_for_resource" | "preparing" | "pending" | "running" | "scheduled" => {
            CiState::Running
        }
        // Empty or an unrecognized token: no usable signal.
        _ => CiState::None,
    }
}

/// Pick the newest pipeline object from a `glab api pipelines` REST array — the one
/// with the highest `id` (GitLab pipeline ids are monotonic; `created_at` is a
/// tie-breaker only when ids are absent). trace:STORY-510 | ai:claude
/// STORY-1166: `gh pr checks <n> [--required] --json name,bucket,workflow`
/// as raw JSON. `gh` exits non-zero when a check failed or is pending but
/// still prints the rows, so the exit status is ignored when stdout is JSON.
// trace:STORY-1166 | ai:claude
pub(crate) fn gh_pr_checks_json(project_root: &Path, pr: u64, extra: &[&str]) -> Result<String> {
    crate::pr_train::before_train_forge_call("GitHub checks")?;
    let mut cmd = Command::new("gh");
    cmd.current_dir(project_root)
        .args(["pr", "checks", &pr.to_string()])
        .args(extra)
        .args(["--json", "name,bucket,workflow,link"]);
    let out = crate::forge_lookup::deadline_output(cmd, Command::output_retrying_etxtbsy)?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.starts_with('[') {
        return Ok(stdout);
    }
    // GitHub may not have registered any checks yet. Preserve that positive
    // empty answer through the shared gh no-checks classifier (one registry,
    // so the detectors cannot drift); transport/authentication failures still
    // return errors.
    // external-prose-classifier: forge::gh_pr_checks_json
    // trace:BUG-2423 | ai:claude
    if extra.is_empty()
        && crate::pr_ship::gh_pr_checks_output_is_unregistered(
            &stdout,
            &String::from_utf8_lossy(&out.stderr),
        )
    {
        return Ok("[]".into());
    }
    anyhow::bail!(
        "`gh pr checks {pr} --json` produced no JSON: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// One bounded read of a GitHub PR's check rows for a status display, killed
/// at `timeout`. An empty list means no checks are registered yet; `Err` says
/// why the rows could not be read. Never use it for a merge decision: it
/// takes no train checkpoint and does not retry.
// trace:STORY-2823 | ai:claude
pub(crate) fn gh_pr_check_rows_bounded(
    project_root: &Path,
    pr: u64,
    timeout: std::time::Duration,
) -> std::result::Result<Vec<crate::ci_gate::CheckRow>, String> {
    let mut cmd = Command::new("gh");
    cmd.current_dir(project_root)
        .args(["pr", "checks", &pr.to_string()])
        .args(["--json", "name,bucket,workflow,link"]);
    let out = crate::command_output_with_timeout(cmd, timeout)
        .ok_or_else(|| format!("gh did not answer within {}s", timeout.as_secs()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if stdout.starts_with('[') {
        return crate::ci_gate::parse_check_rows(&stdout)
            .ok_or_else(|| "could not parse the gh checks output".to_string());
    }
    if crate::pr_ship::gh_pr_checks_output_is_unregistered(&stdout, &stderr) {
        return Ok(Vec::new());
    }
    Err(stderr
        .lines()
        .next()
        .filter(|l| !l.is_empty())
        .unwrap_or("gh pr checks failed")
        .to_string())
}

/// STORY-1166: map GitLab pipeline jobs to the forge-neutral per-check rows.
/// Job status → gh bucket: success→pass, failed→fail, canceled→cancel,
/// skipped/manual→skipping, everything else (created/pending/running/…)→pending.
// trace:STORY-1166 | ai:claude
pub(crate) fn check_rows_from_glab_jobs(
    body: &str,
    workflow: &str,
    pipeline_id: Option<u64>,
) -> Vec<crate::ci_gate::CheckRow> {
    let Ok(serde_json::Value::Array(jobs)) = serde_json::from_str::<serde_json::Value>(body.trim())
    else {
        return Vec::new();
    };
    jobs.iter()
        .map(|j| {
            let status = j.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let bucket = match status {
                "success" => "pass",
                "failed" => "fail",
                "canceled" | "cancelled" => "cancel",
                "skipped" | "manual" => "skipping",
                _ => "pending",
            };
            crate::ci_gate::CheckRow {
                name: j
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                workflow: workflow.to_string(),
                bucket: bucket.to_string(),
                run_id: pipeline_id.map(|id| id.to_string()),
                job_id: None,
            }
        })
        .collect()
}

pub(crate) fn newest_glab_pipeline<'a>(
    arr: impl IntoIterator<Item = &'a Value>,
) -> Option<&'a Value> {
    arr.into_iter().max_by(|a, b| {
        let ai = a.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        let bi = b.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        ai.cmp(&bi).then_with(|| {
            let ad = a.get("created_at").and_then(|v| v.as_str()).unwrap_or("");
            let bd = b.get("created_at").and_then(|v| v.as_str()).unwrap_or("");
            ad.cmp(bd)
        })
    })
}

/// Build the GitLab idle-watch fingerprint from the pipeline list and the
/// newest pipeline's jobs. GitLab updates a running job's `duration` even when
/// its status does not transition, so including the job payload keeps a long
/// single-job pipeline from looking idle. The pipeline-only fallback preserves
/// the previous signal when the jobs endpoint is temporarily unavailable.
// trace:BUG-1224 | ai:codex
pub(crate) fn glab_ci_progress_snapshot(pipelines: &str, jobs: Option<&str>) -> String {
    match jobs {
        Some(jobs) => format!("{pipelines}\n{jobs}"),
        None => pipelines.to_string(),
    }
}

fn newest_glab_pipeline_id(body: &str) -> Option<u64> {
    let arr = serde_json::from_str::<Vec<serde_json::Value>>(body.trim()).ok()?;
    newest_glab_pipeline(&arr)?.get("id")?.as_u64()
}

/// Map a `glab api -X GET projects/:id/pipelines` invocation (TASK-962) to a
/// [`CiStatus`]. A non-success exit or no pipelines degrades to
/// `CiState::None` (no CI / nothing to wait on), mirroring
/// GitHubForge::ci_status's treatment of an empty check set.
/// trace:STORY-510 | ai:claude
/// TASK-1254: after the optional live stream, must the GitLab watch keep
/// blocking? Only an `InProgress` probe does — every other variant is already
/// the terminal verdict (or a no-signal the caller degrades on its own).
/// Pure so the decision is unit-testable without `glab`.
// trace:TASK-1254 | ai:claude
pub(crate) fn stream_probe_needs_wait(probe: &CiProbeResult) -> bool {
    matches!(probe, CiProbeResult::InProgress { .. })
}

/// A full SHA-1 or SHA-256 commit ID. The forge reports every check with
/// the full SHA, so an abbreviated one could never match and would read as
/// "no CI" instead of an error.
// trace:STORY-1689 | ai:claude
pub(crate) fn is_full_commit_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Bound on one commit-keyed CI API call.
// trace:STORY-1689 | ai:claude
pub(crate) const COMMIT_CI_API_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Bound on one CI artifact download (a shard's JUnit reports and log).
// trace:STORY-2912 | ai:claude
const ARTIFACT_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

// trace:TASK-1222 | ai:codex
// Central constructor for read-only forge probes, inventoried separately from
// mutation commands so command-trust audits can identify these call sites.
fn forge_read_command(cli: &Path) -> Command {
    Command::new(cli)
}

/// How much of a job log's end [`Forge::run_job_report`] keeps.
// trace:STORY-2897 | ai:claude
pub(crate) const JOB_LOG_TAIL: usize = 1024 * 1024;

/// The tail of CI job `job_id`'s log, read as [`crate::ci_failures::read_job_log`] reads one.
// trace:BUG-2956 | ai:claude
pub(crate) fn job_log_tail(cli: &Path, root: &Path, job_id: u64) -> Result<String> {
    let endpoint = format!("repos/{{owner}}/{{repo}}/actions/jobs/{job_id}/logs");
    crate::ci_failures::read_job_log(|flag| {
        commit_ci_api_tail(cli, root, flag, &endpoint, JOB_LOG_TAIL)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    })
}

/// `<cli> api -X GET <endpoint>` keeping only the last `keep` bytes of its
/// output as it streams, bounded by the same timeout (and scoped deadline)
/// as [`commit_ci_api`]. A timeout kills the child and is an `Err`.
// trace:STORY-2897 | ai:claude
pub(crate) fn commit_ci_api_tail(
    cli: &Path,
    root: &Path,
    flags: &[&str],
    endpoint: &str,
    keep: usize,
) -> Result<Vec<u8>> {
    use std::io::{Read, Seek};
    crate::pr_train::before_train_forge_call("commit CI API read")?;
    // A file, not a pipe: gh's refusal is read after it exits. trace:BUG-2956 | ai:claude
    let mut stderr = tempfile::tempfile().context("no file for gh's errors")?;
    let mut command = forge_read_command(cli);
    command
        .args(["api", "-X", "GET"])
        .args(flags)
        .arg(endpoint)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(stderr.try_clone()?);
    let timeout = match crate::forge_lookup::forge_lookup_deadline() {
        Some(deadline) => {
            COMMIT_CI_API_TIMEOUT.min(deadline.saturating_duration_since(std::time::Instant::now()))
        }
        None => COMMIT_CI_API_TIMEOUT,
    };
    anyhow::ensure!(
        !timeout.is_zero(),
        "the read deadline passed before `{endpoint}`"
    );
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    let deadline = std::time::Instant::now() + timeout;
    let mut child = command
        .spawn()
        .with_context(|| format!("`{} api {endpoint}` failed to spawn", cli.display()))?;
    // trace:TASK-4013 | ai:codex
    crate::forge_calls::record();
    let mut stdout = child.stdout.take().context("no stdout pipe")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
                Ok(n) => {
                    tail.extend(&chunk[..n]);
                    let excess = tail.len().saturating_sub(keep);
                    tail.drain(..excess);
                }
            }
        }
        let _ = tx.send(Ok(Vec::from(tail)));
    });
    let tail = match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
    {
        Ok(tail) => tail,
        Err(_) => {
            crate::bounded_process::kill_process_group(child.id());
            let _ = child.wait();
            anyhow::bail!("`{} api {endpoint}` timed out", cli.display());
        }
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            crate::bounded_process::kill_process_group(child.id());
            let _ = child.wait();
            anyhow::bail!("child exceeded deadline for {endpoint}");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let tail = tail.context("incomplete job log")?;
    if !status.success() {
        let mut said = String::new();
        stderr.rewind()?;
        let _ = stderr.take(4096).read_to_string(&mut said);
        let said = said.lines().next().unwrap_or_default();
        anyhow::bail!(
            "`{} api {endpoint}` failed ({status}): {said}",
            cli.display()
        );
    }
    Ok(tail)
}

/// Run `<cli> api -X GET <endpoint>` in `root` for the commit-keyed reader;
/// a spawn failure, timeout or non-zero exit is an `Err`.
// trace:STORY-1689 | ai:claude
fn commit_ci_api(cli: &Path, root: &Path, endpoint: &str) -> Result<Vec<u8>> {
    commit_ci_api_read(cli, root, endpoint, false)
}

// trace:TASK-3859 | ai:codex
#[derive(Debug)]
pub(crate) struct WatchAuthenticationFailed;

impl std::fmt::Display for WatchAuthenticationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "GitHub CLI authentication failed while reading commit CI; refresh gh credentials",
        )
    }
}
impl std::error::Error for WatchAuthenticationFailed {}

// trace:TASK-4350 | ai:codex
thread_local! {
    static REPORT_REQUESTS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct ReportRequestLimit(Option<u64>);

pub(crate) fn limit_report_requests(calls: Option<u64>) -> ReportRequestLimit {
    ReportRequestLimit(REPORT_REQUESTS.replace(calls))
}

impl Drop for ReportRequestLimit {
    fn drop(&mut self) {
        REPORT_REQUESTS.set(self.0);
    }
}

// trace:BUG-3144 | ai:codex
pub(crate) fn with_commit_ci_deadline<T>(end: std::time::Instant, read: impl FnOnce() -> T) -> T {
    crate::forge_lookup::with_forge_lookup_deadline_at(Some(end), read)
}

pub(crate) fn commit_ci_api_timeout() -> std::io::Result<std::time::Duration> {
    crate::forge_lookup::remaining_call_budget(COMMIT_CI_API_TIMEOUT)
}

fn report_ci_api_read(cli: &Path, root: &Path, endpoint: &str) -> Result<Vec<u8>> {
    if let Some(left) = REPORT_REQUESTS.get() {
        let left = left
            .checked_sub(1)
            .context("GitHub report request limit reached")?;
        REPORT_REQUESTS.set(Some(left));
    }
    commit_ci_api_read(cli, root, endpoint, true)
}

// trace:BUG-3144 | ai:codex
#[cfg(test)]
thread_local! {
    pub(crate) static API_CLOCK: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

fn commit_ci_api_read(
    cli: &Path,
    root: &Path,
    endpoint: &str,
    watch_github: bool,
) -> Result<Vec<u8>> {
    // The verified train gate reads check-run pages and commit statuses here,
    // independently of the ordinary PR checks runner. Each request needs its
    // own durable checkpoint. Outside an active train this is a no-op.
    // trace:STORY-2401 | ai:codex
    crate::pr_train::before_train_forge_call("commit CI API read")?;
    let mut command = forge_read_command(cli);
    command
        .args(["api", "-X", "GET", endpoint])
        .current_dir(root)
        .stdin(std::process::Stdio::null());
    let timeout = commit_ci_api_timeout()?;
    let out = crate::command_output_with_timeout(command, timeout).with_context(|| {
        format!(
            "`{} api {endpoint}` timed out or failed to spawn",
            cli.display()
        )
    })?;
    #[cfg(test)]
    if let Some(elapsed) = API_CLOCK.get() {
        let cost = std::time::Duration::from_secs(27);
        let spent = cost.min(timeout);
        API_CLOCK.set(Some(elapsed + spent));
        if let Some(end) = crate::forge_lookup::forge_lookup_deadline() {
            crate::forge_lookup::set_forge_lookup_deadline_for_test(end - spent);
        }
        anyhow::ensure!(timeout >= cost, "request timed out");
    }
    if watch_github && !out.status.success() {
        let diagnostic = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        if out.status.code() == Some(4)
            || [
                "http 401",
                "bad credentials",
                "to get started with github cli",
                "gh_token environment variable",
                "authentication required",
            ]
            .iter()
            .any(|marker| diagnostic.contains(marker))
        {
            return Err(WatchAuthenticationFailed.into());
        }
    }
    anyhow::ensure!(
        out.status.success(),
        "`{} api {endpoint}` failed ({}): {}",
        cli.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

/// `ci_status(CiTarget::Commit)`: the commit's checks judged with no
/// required check. A failed read, or a commit with no checks, is
/// `CiState::None` (no signal), never success.
// trace:STORY-1689 | ai:claude
pub(crate) fn ci_status_from_commit_checks(checks: Result<CommitChecks>) -> CiStatus {
    let (state, failing_checks) = match checks.map(|c| judge_commit_checks(&c, &[])) {
        Ok(CommitCi::Green) => (CiState::Success, Vec::new()),
        Ok(CommitCi::Pending(_)) => (CiState::Pending, Vec::new()),
        Ok(CommitCi::Failed(names)) => (CiState::Failed, names),
        Ok(CommitCi::NoChecks | CommitCi::MissingRequired(_)) | Err(_) => {
            (CiState::None, Vec::new())
        }
    };
    CiStatus {
        state,
        url: None,
        failing_checks,
    }
}

// trace:TASK-1424 | ai:claude — pub(crate) so gitlab_mirror_link can reuse this
// mapper for a sha-filtered pipeline query instead of a second implementation.
pub(crate) fn ci_status_from_glab_pipelines(out: Result<std::process::Output>) -> CiStatus {
    let arr = glab_pipeline_list(out);
    pipeline_status(newest_glab_pipeline(&arr).unwrap_or(&Value::Null))
}

fn glab_pipeline_list(out: Result<Output>) -> Vec<Value> {
    match out {
        Ok(o) if o.status.success() => serde_json::from_slice(&o.stdout).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn pipeline_status(pipeline: &Value) -> CiStatus {
    let status = pipeline
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let state = glab_ci_state_from_status(status);
    let url = pipeline
        .get("web_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let failing_checks = if state == CiState::Failed {
        // GitLab's pipeline list does not enumerate failing jobs; name the
        // pipeline status so the orchestrator's failure summary is non-empty.
        vec![format!("pipeline {status}")]
    } else {
        Vec::new()
    };
    CiStatus {
        state,
        url,
        failing_checks,
    }
}

/// Map a `glab api -X GET projects/:id/pipelines` invocation (TASK-962) to a
/// [`CiProbeResult`] — the branch-keyed probe the orchestrator's CI-wait phase consumes.
/// `change` is the resolved MR iid (0 when no MR was found; GitLab pipelines are branch-scoped,
/// so a probe is still meaningful without an MR). Preserves the
/// transient-vs-definitive split: a `glab` invocation error → `NoSignal` (couldn't
/// probe), distinct from "no pipelines" (`NoChecks`). trace:STORY-510 | ai:claude
fn ci_probe_from_glab_pipelines(out: Result<std::process::Output>, change: u64) -> CiProbeResult {
    ci_probe_evidence_from_glab_pipelines(out, change).probe
}

// trace:BUG-1819 | ai:codex
fn ci_probe_evidence_from_glab_pipelines(
    out: Result<std::process::Output>,
    change: u64,
) -> CiProbeEvidence {
    let out = match out {
        // The only Err `glab(...)` produces is "could not invoke glab".
        Err(_) => {
            return CiProbeEvidence {
                probe: CiProbeResult::NoSignal("glab not on PATH".to_string()),
                head_sha: None,
            }
        }
        Ok(o) => o,
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return CiProbeEvidence {
            probe: CiProbeResult::NoSignal(if stderr.is_empty() {
                "glab ci list failed".to_string()
            } else {
                stderr
            }),
            head_sha: None,
        };
    }
    let body = String::from_utf8_lossy(&out.stdout);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return CiProbeEvidence {
            probe: CiProbeResult::NoChecks { change },
            head_sha: None,
        };
    }
    let arr = match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Array(a)) => a,
        Ok(_) => {
            return CiProbeEvidence {
                probe: CiProbeResult::NoSignal("glab ci list JSON was not an array".to_string()),
                head_sha: None,
            };
        }
        Err(e) => {
            return CiProbeEvidence {
                probe: CiProbeResult::NoSignal(format!("could not parse glab ci list JSON: {e}")),
                head_sha: None,
            };
        }
    };
    let pipeline = match newest_glab_pipeline(&arr) {
        Some(p) => p,
        None => {
            return CiProbeEvidence {
                probe: CiProbeResult::NoChecks { change },
                head_sha: None,
            }
        }
    };
    let head_sha = pipeline
        .get("sha")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(str::to_string);
    let status = pipeline
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let probe = match glab_ci_state_from_status(status) {
        CiState::Success => CiProbeResult::Green { change },
        CiState::Failed => CiProbeResult::Failed {
            change,
            summary: format!("GitLab pipeline {status}"),
        },
        CiState::Running | CiState::Pending => CiProbeResult::InProgress { change },
        // An unknown/empty status token gives no usable verdict.
        CiState::None => CiProbeResult::NoChecks { change },
    };
    CiProbeEvidence { probe, head_sha }
}

/// Map a `glab mr list --output json` body to a `Vec<ChangeRef>`. A clean run
/// with non-array JSON or per-row gaps is an error / row-skip respectively (a
/// non-success exit is handled upstream as an empty list, mirroring GitHub).
/// trace:STORY-509 | ai:claude
fn parse_glab_mr_list(body: &str) -> Result<Vec<ChangeRef>> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let v: serde_json::Value =
        serde_json::from_str(trimmed).context("glab mr list did not return valid JSON")?;
    let arr = v.as_array().context("glab mr list JSON was not an array")?;
    Ok(arr
        .iter()
        .filter_map(|mr| change_ref_from_glab_mr(mr, ""))
        .collect())
}

// ─────────────────────────── shared git helpers ───────────────────────────

fn pure_git_checkout(project_root: &Path, branch: &str) -> Result<()> {
    // `checkout` lacks `--end-of-options` on git 2.43: refuse a dash-led
    // name and pin it with `--`. trace:BUG-1622 | ai:claude
    crate::git_arg_guard::reject_option_like("branch", branch)?;
    let out = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["checkout", branch, "--"])
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "git checkout {branch} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn branch_is_ancestor_of(project_root: &Path, branch: &str, base: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(project_root)
        // trace:BUG-1622 | ai:claude
        .args([
            "merge-base",
            "--is-ancestor",
            crate::git_arg_guard::END_OF_OPTIONS,
            branch,
            base,
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// First line (subject) of a ref's HEAD commit message — used to preserve a
/// branch's `(SPEC-ID)`-trailered subject when squash-committing in pure-git
/// mode. trace:STORY-516 | ai:claude
fn branch_head_subject(project_root: &Path, r#ref: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(project_root)
        // trace:BUG-1622 | ai:claude
        .args([
            "log",
            "-1",
            "--format=%s",
            crate::git_arg_guard::END_OF_OPTIONS,
            r#ref,
            "--",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn rev_parse(project_root: &Path, r#ref: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(project_root)
        // trace:BUG-1622 | ai:claude
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            crate::git_arg_guard::END_OF_OPTIONS,
            r#ref,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

// trace:TASK-1795 trace:TASK-1803 | ai:antigravity
fn probe_github_default_branch(project_root: &Path) -> Option<String> {
    if resolve_open_change_forge_kind(project_root) != ForgeKind::GitHub {
        return None;
    }
    let mut cmd = Command::new(crate::kernel::resolve_gh_binary_for_probe()?);
    cmd.current_dir(project_root).args([
        "repo",
        "view",
        "--json",
        "defaultBranchRef",
        "-q",
        ".defaultBranchRef.name",
    ]);
    let timeout = crate::forge_lookup::remaining_call_budget(crate::FORGE_CLI_CALL_TIMEOUT).ok()?;
    let out = crate::command_output_with_timeout(cmd, timeout)?;
    if !out.status.success() {
        return None;
    }
    let name = std::str::from_utf8(&out.stdout).ok()?.trim();
    // Validate the entire response: a first-line parser could silently accept
    // malformed or multi-line evidence and let the guard miss the real default.
    crate::git_arg_guard::is_shell_safe_branch_name(name).then(|| name.to_owned())
}

// trace:TASK-1803 | ai:antigravity
pub(crate) fn parse_ls_remote_symref_head(stdout: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix("ref: ") else {
            continue;
        };
        let (target, symref) = rest.split_once('\t')?;
        if symref.trim() != "HEAD" {
            continue;
        }
        let branch = target.strip_prefix("refs/heads/")?.trim();
        if !crate::git_arg_guard::is_shell_safe_branch_name(branch) {
            return None;
        }
        if found.replace(branch.to_owned()).is_some() {
            return None;
        }
    }
    found
}

/// The ssh command git would use for `project_root`: `GIT_SSH_COMMAND`, then
/// `core.sshCommand`, then `GIT_SSH` (a bare program). None means plain `ssh`.
// trace:TASK-1951 trace:TASK-1663 | ai:claude
fn configured_ssh_command(project_root: &Path) -> Option<String> {
    let non_empty = |value: String| {
        let value = value.trim().to_owned();
        (!value.is_empty()).then_some(value)
    };
    if let Some(command) = std::env::var("GIT_SSH_COMMAND").ok().and_then(non_empty) {
        return Some(command);
    }
    let core = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["config", "--get", "core.sshCommand"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(non_empty);
    core.or_else(|| {
        // GIT_SSH names a program, not a shell command, so quote it.
        std::env::var("GIT_SSH")
            .ok()
            .and_then(non_empty)
            .map(|program| format!("'{}'", program.replace('\'', "'\\''")))
    })
}

/// Append `-o BatchMode=yes` to the operator's ssh command instead of
/// replacing it, so a custom key or wrapper keeps working for the probe.
// trace:TASK-1951 trace:TASK-1663 | ai:claude
pub(crate) fn ssh_command_with_batch_mode(configured: Option<&str>) -> String {
    ssh_command_with_batch_mode_for(configured, None)
}

/// [`ssh_command_with_batch_mode`] for the ssh variant git will pick. PuTTY's
/// plink rejects OpenSSH's `-o`; its batch flag is `-batch`. The `simple`
/// variant takes no options, so nothing is appended. `variant` is an explicit
/// `GIT_SSH_VARIANT` / `ssh.variant`; without one the variant comes from the
/// command's program name, as git decides it.
// trace:TASK-1951 trace:TASK-2100 | ai:claude
pub(crate) fn ssh_command_with_batch_mode_for(
    configured: Option<&str>,
    variant: Option<&str>,
) -> String {
    let command = configured.unwrap_or("ssh");
    let variant = variant
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty() && v != "auto")
        .unwrap_or_else(|| ssh_variant_of(command));
    match variant.as_str() {
        "plink" | "putty" | "tortoiseplink" => format!("{command} -batch"),
        "simple" => command.to_string(),
        _ => format!("{command} -o BatchMode=yes"),
    }
}

/// The batch-mode ssh command for `project_root`'s configuration: what a
/// bounded network git call sets as `GIT_SSH_COMMAND` so an ssh origin that
/// needs a passphrase or host-key answer fails at once instead of stalling on
/// a prompt, while any configured ssh command keeps working.
// trace:TASK-2272 | ai:claude (TASK-2318)
pub(crate) fn batch_mode_ssh_command(project_root: &Path) -> String {
    ssh_command_with_batch_mode_for(
        configured_ssh_command(project_root).as_deref(),
        configured_ssh_variant(project_root).as_deref(),
    )
}

/// The ssh variant git infers from a command's program name.
// trace:TASK-1951 trace:TASK-2100 | ai:claude
fn ssh_variant_of(command: &str) -> String {
    // The first shell word, with POSIX quoting undone (`'op'\''s/plink'`).
    let mut program = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.trim_start().chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => break,
            (None, '\'' | '"') => quote = Some(c),
            (None, '\\') => program.extend(chars.next()),
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => program.extend(chars.next()),
            (_, c) => program.push(c),
        }
    }
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "plink" => "plink".to_string(),
        "tortoiseplink" => "tortoiseplink".to_string(),
        _ => "ssh".to_string(),
    }
}

/// An explicit ssh variant: `GIT_SSH_VARIANT`, else `ssh.variant`.
// trace:TASK-1951 trace:TASK-2100 | ai:claude
fn configured_ssh_variant(project_root: &Path) -> Option<String> {
    std::env::var("GIT_SSH_VARIANT")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            Command::new("git")
                .arg("-C")
                .arg(project_root)
                .args(["config", "--get", "ssh.variant"])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        })
}

/// Local `refs/remotes/origin/HEAD`, the only local default-branch evidence;
/// leftover `origin/main`-style refs are never treated as a default.
// trace:TASK-1951 trace:TASK-1659 | ai:claude
pub(crate) fn local_origin_head_branch(project_root: &Path) -> Option<String> {
    Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args([
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|name| name.trim().strip_prefix("origin/").map(str::to_owned))
        .filter(|name| !name.is_empty())
}

/// Bounded, forge-neutral `git ls-remote --symref origin HEAD` probe.
// trace:TASK-1803 | ai:antigravity
fn probe_origin_head_symref(project_root: &Path) -> Option<String> {
    let remote_url = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    if String::from_utf8_lossy(&remote_url.stdout)
        .trim()
        .is_empty()
    {
        return None;
    }

    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(project_root)
        .env("GIT_TERMINAL_PROMPT", "0")
        // An ssh origin must never prompt for a passphrase or host key.
        // trace:TASK-1803 | ai:claude
        .env("GIT_SSH_COMMAND", batch_mode_ssh_command(project_root))
        .args(["ls-remote", "--symref", "origin", "HEAD"]);
    aida_core::git_ops::configure_remote_credentials(&mut cmd, project_root, "origin"); // trace:BUG-2181 | ai:claude
    let timeout = crate::forge_lookup::remaining_call_budget(crate::FORGE_CLI_CALL_TIMEOUT).ok()?;
    let out = crate::command_output_with_timeout(cmd, timeout)?;
    if !out.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&out.stdout).ok()?;
    parse_ls_remote_symref_head(stdout)
}

/// Bounded, read-only forge evidence. Unknown is distinct from a guessed PR base.
// trace:TASK-1795 trace:TASK-1803 | ai:antigravity
pub(crate) fn probe_default_branch(project_root: &Path) -> Option<String> {
    probe_github_default_branch(project_root).or_else(|| probe_origin_head_symref(project_root))
}

pub(crate) fn default_branch_of(project_root: &Path) -> String {
    // PR base callers retain the conventional-ref/main fallback; authority
    // guards must use probe_default_branch, where unknown never becomes main.
    // trace:BUG-417 trace:TASK-1795 | ai:codex
    // Local origin/HEAD first: the network probe (up to the forge timeout)
    // runs only when there is no local evidence.
    // trace:TASK-1951 trace:TASK-1659 | ai:claude
    local_origin_head_branch(project_root)
        .or_else(|| probe_default_branch(project_root))
        .unwrap_or_else(|| {
            crate::detect_default_branch_ref(project_root)
                .map(|name| name.strip_prefix("origin/").unwrap_or(&name).to_owned())
                .unwrap_or_else(|| "main".to_owned())
        })
}

/// TASK-1421: an in-memory forge for orchestrator tests. Lookups answer from
/// canned values; `close_change` is recorded so a test can assert the
/// publication boundary retracted (or did not retract) a change.
// trace:TASK-1421 | ai:claude
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    type CheckScript = Arc<dyn Fn(&str) -> Result<CommitChecks> + Send + Sync>;

    #[derive(Clone)]
    pub(crate) struct RecordingForge {
        pub(crate) checks: Option<(ForgeKind, CheckScript)>,
        pub(crate) open_for_branch: ChangeLookup,
        pub(crate) open_for_spec: ChangeLookup,
        pub(crate) all_for_spec: Option<Vec<ChangeRef>>,
        pub(crate) spec_lookups: Arc<Mutex<std::collections::VecDeque<ChangeLookup>>>,
        /// Scripted `change_for_branch` answers, served before `open_for_branch`.
        // trace:BUG-2811 | ai:claude
        pub(crate) branch_lookups: Arc<Mutex<std::collections::VecDeque<ChangeLookup>>>,
        pub(crate) merged_for_branch: ChangeLookup,
        pub(crate) author: Option<String>,
        /// What `change_metadata` reports for `is_draft` — scripts the
        /// reused-draft-PR scenario.
        // trace:BUG-1690 | ai:claude
        pub(crate) is_draft: bool,
        /// Scripted state served by `change_metadata` (default `Open`).
        // trace:TASK-1552 | ai:claude
        pub(crate) metadata_state: ChangeState,
        pub(crate) metadata_states: Arc<Mutex<std::collections::VecDeque<ChangeState>>>,
        // trace:STORY-2401 | ai:codex — pin live train reconciliation fixtures.
        pub(crate) metadata_head: String,
        pub(crate) metadata_branch: String,
        pub(crate) metadata_base: String,
        /// An open change already on the base, and its state after `close_change`.
        // trace:BUG-2847 | ai:claude
        pub(crate) landed_open: Option<(u64, ChangeState)>,
        /// When set, `change_metadata` fails with this message — the
        /// unreadable-forge path of the retraction ownership probe.
        // trace:TASK-1552 | ai:claude
        pub(crate) metadata_error: Option<String>,
        /// When set, `close_change` fails with this message after recording
        /// the attempt.
        // trace:TASK-1552 | ai:claude
        pub(crate) close_error: Option<String>,
        /// `(change id, reason)` for every `close_change` call.
        pub(crate) closed: Arc<Mutex<Vec<(u64, String)>>>,
        /// `(change id, body)` for every `comment` call.
        // trace:BUG-1714 | ai:claude
        pub(crate) commented: Arc<Mutex<Vec<(u64, String)>>>,
        /// Change id for every `mark_change_ready` call.
        // trace:BUG-1690 | ai:claude
        pub(crate) readied: Arc<Mutex<Vec<u64>>>,
        /// When set, `open_change` opens a change with this number.
        // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
        pub(crate) opens_as: Option<u64>,
        /// Every `open_change` request.
        // trace:BUG-HOME-038 | ai:claude
        pub(crate) opened: Arc<Mutex<Vec<OpenChange>>>,
        // trace:TASK-2891 | ai:codex
        pub(crate) retitled: Arc<Mutex<Vec<(u64, String)>>>,
        pub(crate) retitle_error: Option<String>,
        /// When set, `merge_change` records each change id here and merges
        /// (after `merge_hold`); unset, it is not scripted and fails.
        // trace:STORY-2905 | ai:claude
        pub(crate) merges: Option<Arc<Mutex<Vec<u64>>>>,
        pub(crate) merge_error: Option<String>,
        pub(crate) merge_hold: std::time::Duration,
        /// `merge_change_guarded` fails this many attempts transiently
        /// first, running `between_attempts` in each retry wait, the way the
        /// GitHub retry loop does.
        // trace:STORY-2903 | ai:claude
        pub(crate) transient_attempts: u32,
        pub(crate) between_attempts: Option<Arc<dyn Fn() + Send + Sync>>,
        /// Every transport attempt `merge_change_guarded` sent.
        pub(crate) attempts: Arc<Mutex<u32>>,
        pub(crate) change_comments: Arc<Mutex<Vec<(u64, ForgeComment)>>>,
        pub(crate) comment_listings: Arc<Mutex<Vec<u64>>>,
        pub(crate) fail_start_line: Option<u32>,
        pub(crate) inline_posts: Arc<Mutex<Vec<(String, InlineComment)>>>,
        pub(crate) reject_line: Option<u32>,
        pub(crate) unknown_line: Option<u32>,
    }

    impl RecordingForge {
        pub(crate) fn new() -> Self {
            Self {
                checks: None,
                open_for_branch: ChangeLookup::NoChange,
                open_for_spec: ChangeLookup::NoChange,
                all_for_spec: None,
                spec_lookups: Arc::default(),
                branch_lookups: Arc::default(),
                merged_for_branch: ChangeLookup::NoChange,
                author: Some("codex-bot".into()),
                is_draft: false,
                metadata_state: ChangeState::Open,
                metadata_states: Arc::default(),
                metadata_head: "abc".into(),
                metadata_branch: "codex/task".into(),
                metadata_base: "main".into(),
                landed_open: None,
                metadata_error: None,
                close_error: None,
                closed: Arc::new(Mutex::new(Vec::new())),
                commented: Arc::new(Mutex::new(Vec::new())),
                readied: Arc::new(Mutex::new(Vec::new())),
                opens_as: None,
                opened: Arc::new(Mutex::new(Vec::new())),
                retitled: Arc::new(Mutex::new(Vec::new())),
                retitle_error: None,
                merges: None,
                merge_error: None,
                merge_hold: std::time::Duration::ZERO,
                transient_attempts: 0,
                between_attempts: None,
                attempts: Arc::new(Mutex::new(0)),
                change_comments: Arc::default(),
                comment_listings: Arc::default(),
                fail_start_line: None,
                inline_posts: Arc::default(),
                reject_line: None,
                unknown_line: None,
            }
        }

        /// A factory handing out clones that share this forge's call log.
        pub(crate) fn factory(&self) -> ForgeFactory {
            let me = self.clone();
            Arc::new(move |_: &Path, _: ForgeKind| Box::new(me.clone()) as Box<dyn Forge>)
        }

        pub(crate) fn closed(&self) -> Vec<(u64, String)> {
            self.closed.lock().unwrap().clone()
        }

        // trace:BUG-1714 | ai:claude
        pub(crate) fn commented(&self) -> Vec<(u64, String)> {
            self.commented.lock().unwrap().clone()
        }

        // trace:BUG-1690 | ai:claude
        pub(crate) fn readied(&self) -> Vec<u64> {
            self.readied.lock().unwrap().clone()
        }
    }

    impl Forge for RecordingForge {
        fn authenticated_user_login(&self) -> Result<String> {
            Ok("codex-bot".to_string())
        }
        fn kind(&self) -> ForgeKind {
            self.checks.as_ref().map_or(ForgeKind::GitHub, |ci| ci.0)
        }
        fn commit_checks(&self, sha: &str) -> Result<CommitChecks> {
            let (_, read) = self.checks.as_ref().context("commit checks not scripted")?;
            read(sha)
        }
        // trace:TASK-2891 | ai:codex
        fn set_change_title(&self, id: u64, title: &str, owned_branch: &str) -> Result<()> {
            if let Some(error) = &self.metadata_error {
                anyhow::bail!("{error}");
            }
            crate::ship_from_seat::require_publication_change(
                owned_branch,
                &self.metadata_branch,
                false,
            )?;
            if let Some(error) = &self.retitle_error {
                anyhow::bail!("{error}");
            }
            self.retitled.lock().unwrap().push((id, title.to_string()));
            Ok(())
        }
        fn open_change(&self, req: OpenChange) -> Result<ChangeRef> {
            self.opened.lock().unwrap().push(req.clone());
            let Some(id) = self.opens_as else {
                anyhow::bail!("RecordingForge: open_change not scripted")
            };
            Ok(ChangeRef {
                id,
                url: format!("https://example.test/pull/{id}"),
                branch: req.branch,
                base: req.base,
                title: Some(req.title),
            })
        }
        fn change_for_branch(&self, _: &str) -> Result<ChangeLookup> {
            let mut lookups = self.branch_lookups.lock().unwrap();
            Ok(lookups
                .pop_front()
                .unwrap_or_else(|| self.open_for_branch.clone()))
        }
        fn change_for_spec(&self, _: &str) -> Result<ChangeLookup> {
            let mut lookups = self.spec_lookups.lock().unwrap();
            Ok(lookups
                .pop_front()
                .unwrap_or_else(|| self.open_for_spec.clone()))
        }
        fn open_changes_for_spec(&self, spec: &str) -> Result<Vec<ChangeRef>> {
            if let Some(rows) = &self.all_for_spec {
                return Ok(rows.clone());
            }
            match self.change_for_spec(spec)? {
                ChangeLookup::NoChange => Ok(vec![]),
                ChangeLookup::Found(change) => Ok(vec![change]),
                unknown => Err(open_changes_lookup_error(spec, unknown)),
            }
        }
        fn merged_change_for_branch(&self, _: &str) -> Result<ChangeLookup> {
            Ok(self.merged_for_branch.clone())
        }
        fn change_status(&self, _: &ChangeRef) -> Result<ChangeStatus> {
            anyhow::bail!("RecordingForge: change_status not scripted")
        }
        // trace:STORY-2401 | ai:codex — this forge has no Git repository;
        // its scripted base truth agrees with its scripted terminal state.
        fn observe_change_ground_truth(
            &self,
            _root: &Path,
            id: u64,
            meta: &ChangeMetadata,
        ) -> Observed<bool> {
            let landed = self.landed_open.is_some_and(|(open, _)| open == id);
            Observed::Known(landed || meta.state == ChangeState::Merged)
        }

        fn change_metadata(
            &self,
            id: u64,
            _: &mut dyn crate::network_retry::RetrySink,
        ) -> Result<ChangeMetadata> {
            if let Some(msg) = &self.metadata_error {
                anyhow::bail!("RecordingForge: {msg}");
            }
            Ok(ChangeMetadata {
                state: match self.landed_open {
                    Some((open, _)) if open == id && self.closed().is_empty() => ChangeState::Open,
                    Some((open, after_close)) if open == id => after_close,
                    _ => {
                        let mut states = self.metadata_states.lock().unwrap();
                        states.pop_front().unwrap_or(self.metadata_state)
                    }
                },
                title: "fake change".into(),
                author: self.author.clone(),
                merged_at: None,
                base_ref: self.metadata_base.clone(),
                head_ref: self.metadata_branch.clone(),
                head_sha: self.metadata_head.clone(),
                is_draft: self.is_draft,
                is_cross_repository: false,
                head_repo: None,
            })
        }
        fn change_commit_headlines(
            &self,
            _: u64,
            _: &mut dyn crate::network_retry::RetrySink,
        ) -> Result<Vec<String>> {
            anyhow::bail!("RecordingForge: change_commit_headlines not scripted")
        }
        fn diff_change(&self, _: u64) -> Result<()> {
            anyhow::bail!("RecordingForge: diff_change not scripted")
        }
        fn change_reviews(
            &self,
            _: u64,
            _: &mut dyn crate::network_retry::RetrySink,
        ) -> Result<ChangeReviews> {
            anyhow::bail!("RecordingForge: change_reviews not scripted")
        }
        fn ci_status(&self, _: CiTarget) -> Result<CiStatus> {
            anyhow::bail!("RecordingForge: ci_status not scripted")
        }
        fn ci_probe_for_branch(&self, _: &str) -> Result<CiProbeResult> {
            anyhow::bail!("RecordingForge: ci_probe_for_branch not scripted")
        }
        fn watch_ci(&self, _: &ChangeRef) -> Result<CiState> {
            anyhow::bail!("RecordingForge: watch_ci not scripted")
        }
        fn stream_ci_for_branch(&self, _: &str, _: bool) -> Result<CiProbeResult> {
            anyhow::bail!("RecordingForge: stream_ci_for_branch not scripted")
        }
        fn merge_change(
            &self,
            c: &ChangeRef,
            o: &MergeOptions,
            _: &mut dyn crate::network_retry::RetrySink,
        ) -> Result<MergeResult> {
            if let Some(error) = &self.merge_error {
                anyhow::bail!("{error}");
            }
            let Some(merges) = &self.merges else {
                anyhow::bail!("RecordingForge: merge_change not scripted")
            };
            merges.lock().unwrap().push(c.id);
            std::thread::sleep(self.merge_hold);
            Ok(MergeResult {
                merged: true,
                sha: None,
                method: o.method,
            })
        }
        // trace:STORY-2903 | ai:claude
        fn merge_change_guarded(
            &self,
            c: &ChangeRef,
            o: &MergeOptions,
            sink: &mut dyn crate::network_retry::RetrySink,
            guard: &mut dyn FnMut() -> Result<()>,
        ) -> Result<MergeResult> {
            let mut failing = self.transient_attempts;
            loop {
                guard()?;
                *self.attempts.lock().unwrap() += 1;
                if failing == 0 {
                    return self.merge_change(c, o, sink);
                }
                failing -= 1;
                if let Some(wait) = &self.between_attempts {
                    wait();
                }
            }
        }
        fn comment(&self, c: &ChangeRef, body: &str) -> Result<()> {
            self.commented
                .lock()
                .unwrap()
                .push((c.id, body.to_string()));
            Ok(())
        }
        // trace:STORY-4170 | ai:codex
        fn post_inline_comment(
            &self,
            c: &ChangeRef,
            head: &str,
            comment: &InlineComment,
        ) -> Result<PostedComment> {
            let line = Some(comment.line);
            anyhow::ensure!(self.fail_start_line != line, "could not start forge CLI");
            if self.reject_line == line {
                return Err(InlinePostFailure::Rejected("line outside the diff".into()).into());
            }
            let mut all = self.change_comments.lock().unwrap();
            let mut posts = self.inline_posts.lock().unwrap();
            posts.push((head.into(), comment.clone()));
            let id = (1000 + all.len()).to_string();
            let url = format!("https://forge.test/c/{id}");
            let stored = ForgeComment {
                id: id.clone(),
                url: url.clone(),
                author: self.comment_author_login()?,
                body: comment.body.clone(),
                kind: "review_thread",
            };
            all.push((c.id, stored));
            if self.unknown_line == line {
                return Err(InlinePostFailure::OutcomeUnknown("connection lost".into()).into());
            }
            Ok(PostedComment { id, url })
        }
        fn list_change_comments(&self, c: &ChangeRef) -> Result<Vec<ForgeComment>> {
            self.comment_listings.lock().unwrap().push(c.id);
            let comments = self.change_comments.lock().unwrap();
            let matching = comments.iter().filter(|(id, _)| *id == c.id);
            Ok(matching.map(|(_, comment)| comment.clone()).collect())
        }
        fn comment_author_login(&self) -> Result<String> {
            Ok("codex-bot".into())
        }
        fn close_change(&self, c: &ChangeRef, reason: &str) -> Result<()> {
            self.closed.lock().unwrap().push((c.id, reason.to_string()));
            if let Some(msg) = &self.close_error {
                anyhow::bail!("RecordingForge: {msg}");
            }
            Ok(())
        }
        // trace:BUG-1690 | ai:claude
        fn mark_change_ready(&self, c: &ChangeRef) -> Result<()> {
            self.readied.lock().unwrap().push(c.id);
            Ok(())
        }
        fn checkout_change(&self, _: &ChangeRef) -> Result<()> {
            anyhow::bail!("RecordingForge: checkout_change not scripted")
        }
        fn list_changes(&self, _: ChangeFilter) -> Result<Vec<ChangeRef>> {
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
#[path = "tests/story_1689_commit_ci_status_tests.rs"]
mod story_1689_commit_ci_status_tests;

#[cfg(test)]
#[path = "tests/forge_tests_inline_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/story_4170_forge_comments_tests.rs"]
mod story_4170_forge_comments_tests;

#[cfg(test)]
#[path = "tests/task_3874_risk_resolver_deadline_tests.rs"]
mod task_3874_risk_resolver_deadline_tests;

// trace:STORY-2640 | ai:codex
/// Preserve the existing PR body, with the marker bound to the forge head.
pub(crate) fn annotate_fast_gate(
    main: &Path,
    pr: u64,
    branch: &str,
    head: &str,
    marker: &str,
) -> Result<()> {
    update_publication_body(main, pr, branch, head, |body| {
        Some(fast_gate_body(body, head, marker))
    })
}

// trace:BUG-2821 | ai:codex
pub(crate) fn update_publication_body(
    main: &Path,
    pr: u64,
    branch: &str,
    head: &str,
    update: impl FnOnce(&str) -> Option<String>,
) -> Result<()> {
    let gitlab = resolve_open_change_forge_kind(main) == ForgeKind::GitLab;
    let endpoint = format!("projects/:id/merge_requests/{pr}");
    // Keep the closed forge selection explicit to the launch-site ratchet.
    let forge_command = || {
        if gitlab {
            std::process::Command::new("glab")
        } else {
            std::process::Command::new("gh")
        }
    };
    let mut get = forge_command();
    get.current_dir(main);
    if gitlab {
        get.args(["api", "-X", "GET", &endpoint]);
    } else {
        get.args([
            "pr",
            "view",
            &pr.to_string(),
            "--json",
            "headRefOid,headRefName,isCrossRepository,body",
        ]);
    }
    let observed = crate::forge_observed::observe_gh_stdout(crate::command_output_with_timeout(
        get,
        std::time::Duration::from_secs(15),
    ));
    let stdout = observed.as_known().with_context(|| {
        format!(
            "fast gate change read refused: {}",
            observed.unsettled_reason().unwrap_or("unknown")
        )
    })?;
    let value: serde_json::Value = serde_json::from_str(stdout)?;
    // trace:BUG-2633 | ai:codex
    validate_publication_head(branch, &value, gitlab)?;
    let actual_head = if gitlab {
        value["sha"]
            .as_str()
            .or_else(|| value["diff_refs"]["head_sha"].as_str())
    } else {
        value["headRefOid"].as_str()
    };
    anyhow::ensure!(
        actual_head == Some(head),
        "change head moved before fast gate annotation"
    );
    let body = value[if gitlab { "description" } else { "body" }]
        .as_str()
        .context("change body unavailable")?;
    let Some(text) = update(body) else {
        return Ok(());
    };
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), &text)?;
    let mut edit = forge_command();
    edit.current_dir(main);
    if gitlab {
        edit.args(["api", "-X", "PUT", &endpoint, "-f"])
            .arg(format!("description={text}"));
    } else {
        edit.args(["pr", "edit", &pr.to_string(), "--body-file"])
            .arg(file.path());
    }
    let out = crate::command_output_with_timeout(edit, std::time::Duration::from_secs(15))
        .context("fast gate change update timed out")?;
    anyhow::ensure!(
        out.status.success(),
        "fast gate change update failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

// Strict evidence for both title repair and body annotation.
// trace:BUG-2633 | ai:codex
fn validate_publication_head(branch: &str, value: &serde_json::Value, gitlab: bool) -> Result<()> {
    let source = value[if gitlab {
        "source_branch"
    } else {
        "headRefName"
    }]
    .as_str()
    .context("change head branch unavailable")?;
    let cross = if gitlab {
        let source = value["source_project_id"]
            .as_u64()
            .context("source project unavailable")?;
        let target = value["target_project_id"]
            .as_u64()
            .context("target project unavailable")?;
        source != target
    } else {
        value["isCrossRepository"]
            .as_bool()
            .context("change repository unavailable")?
    };
    crate::ship_from_seat::require_publication_change(branch, source, cross)
}

// trace:STORY-2640 | ai:codex
fn fast_gate_body(body: &str, head: &str, marker: &str) -> String {
    const BEGIN: &str = "<!-- aida-fast-gate -->";
    const END: &str = "<!-- /aida-fast-gate -->";
    let section = format!("{BEGIN}\nfast_gate={marker} head={head}\n{END}");
    if let Some(start) = body.find(BEGIN) {
        if let Some(end) = body[start..].find(END) {
            let end = start + end + END.len();
            return format!("{}{}{}", &body[..start], section, &body[end..]);
        }
    }
    format!("{body}\n{section}\n")
}

#[cfg(test)]
#[path = "tests/forge_fast_gate_tests_inline_tests.rs"]
mod fast_gate_tests;

/// Read the exact branch incarnation's lifecycle for host GC. All rows must
/// parse, no open PR may coexist, and a closed/merged same-repository row
/// must pin this HEAD. A capped history is unknown, never deletion authority.
// trace:TASK-1222 | ai:codex
pub(crate) fn observe_gc_branch_closed(root: &Path, branch: &str, head: &str) -> Observed<bool> {
    observe_terminal_branch(root, branch, head, false).map(|tip| tip.matched)
}

/// Result of an exact-tip terminal lookup: whether a qualifying row pins the
/// tip, and the PR/MR number of that row when the forge reported one.
// trace:STORY-3059 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminalTip {
    pub(crate) matched: bool,
    pub(crate) number: Option<u64>,
}

// trace:STORY-3059 | ai:codex
pub(crate) fn observe_terminal_branch(
    root: &Path,
    branch: &str,
    head: &str,
    unmerged_only: bool,
) -> Observed<TerminalTip> {
    let kind = resolve_forge_kind(root);
    let Some(binary) = crate::resolve_forge_cli(kind) else {
        return Observed::Transient("forge CLI unavailable".into());
    };
    let mut cmd = forge_read_command(&binary);
    cmd.current_dir(root).stdin(std::process::Stdio::null());
    let reviewer = (!unmerged_only)
        .then(|| gc_reviewer_pr_number(branch))
        .flatten();
    match (kind, reviewer) {
        (ForgeKind::GitHub, Some(number)) => {
            // Reviewer checkouts use a local alias, not the forge head ref.
            cmd.args([
                "pr",
                "view",
                &number.to_string(),
                "--json",
                "number,state,headRefName,headRefOid,isCrossRepository",
            ]);
        }
        (ForgeKind::GitHub, None) => {
            cmd.args([
                "pr",
                "list",
                "--head",
                branch,
                "--state",
                "all",
                "--limit",
                "100",
                "--json",
                "number,state,headRefName,headRefOid,isCrossRepository",
            ]);
        }
        (ForgeKind::GitLab, _) => {
            cmd.args([
                "api",
                "-X",
                "GET",
                "projects/:id/merge_requests",
                "-f",
                &format!("source_branch={branch}"),
                "-f",
                "state=all",
                "-f",
                "per_page=100",
            ]);
        }
        (ForgeKind::None, _) => {
            return Observed::Known(TerminalTip {
                matched: false,
                number: None,
            })
        }
    }
    let Some(out) = crate::command_output_with_timeout(cmd, std::time::Duration::from_secs(15))
    else {
        return Observed::Transient("GC forge lookup timed out".into());
    };
    if !out.status.success() {
        return Observed::Transient(format!(
            "GC forge lookup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let closed = match (kind, reviewer) {
        (ForgeKind::GitHub, Some(number)) => parse_gc_reviewer_pr_closed(&out.stdout, number, head)
            .map(|matched| TerminalTip {
                matched,
                number: Some(number),
            }),
        _ if unmerged_only => parse_terminal_branch(&out.stdout, kind, branch, head, true),
        _ => parse_terminal_branch(&out.stdout, kind, branch, head, false),
    };
    match closed {
        Some(value) => Observed::Known(value),
        None => Observed::Transient("invalid or truncated GC forge history".into()),
    }
}

// trace:TASK-1222 | ai:codex
fn gc_reviewer_pr_number(branch: &str) -> Option<u64> {
    let suffix = branch.strip_prefix("pr-")?;
    let number: u64 = suffix.parse().ok()?;
    (number > 0 && number.to_string() == suffix).then_some(number)
}

// Number lookup alone grants no authority: validate the response identity,
// same-repository lifecycle and exact checked-out HEAD through the usual parser.
// trace:TASK-1222 | ai:codex
fn parse_gc_reviewer_pr_closed(body: &[u8], number: u64, head: &str) -> Option<bool> {
    let row: serde_json::Value = serde_json::from_slice(body).ok()?;
    if row.get("number")?.as_u64()? != number {
        return None;
    }
    let branch = row.get("headRefName")?.as_str()?;
    parse_gc_branch_closed(
        &serde_json::to_vec(&vec![&row]).ok()?,
        ForgeKind::GitHub,
        branch,
        head,
    )
}

// trace:TASK-1222 | ai:codex
fn parse_gc_branch_closed(body: &[u8], kind: ForgeKind, branch: &str, head: &str) -> Option<bool> {
    parse_terminal_branch(body, kind, branch, head, false).map(|tip| tip.matched)
}

// trace:STORY-3059 | ai:codex
fn parse_terminal_branch(
    body: &[u8],
    kind: ForgeKind,
    branch: &str,
    head: &str,
    unmerged_only: bool,
) -> Option<TerminalTip> {
    let rows: Vec<serde_json::Value> = serde_json::from_slice(body).ok()?;
    if rows.len() >= 100 {
        return None;
    }
    let mut found = false;
    let mut number = None;
    let mut open = false;
    for row in rows {
        let state = row.get("state")?.as_str()?;
        let (name, sha, same_repo, closed, is_open) = match kind {
            ForgeKind::GitHub => (
                row.get("headRefName")?.as_str()?,
                row.get("headRefOid")?.as_str()?,
                !row.get("isCrossRepository")?.as_bool()?,
                matches!(state, "MERGED" | "CLOSED"),
                state == "OPEN",
            ),
            ForgeKind::GitLab => (
                row.get("source_branch")?.as_str()?,
                row.get("sha")?.as_str()?,
                row.get("source_project_id")?.as_u64()?
                    == row.get("target_project_id")?.as_u64()?,
                matches!(state, "merged" | "closed"),
                matches!(state, "opened" | "locked"),
            ),
            ForgeKind::None => return None,
        };
        if name != branch || (!closed && !is_open) || (unmerged_only && !is_full_commit_sha(sha)) {
            return None;
        }
        open |= is_open && same_repo;
        let hit = closed
            && same_repo
            && sha.eq_ignore_ascii_case(head)
            && (!unmerged_only || matches!(state, "CLOSED" | "closed"));
        if hit {
            found = true;
            // GitHub reports `number`; GitLab's project-scoped MR id is `iid`.
            // trace:STORY-3059 | ai:claude
            let key = if kind == ForgeKind::GitLab {
                "iid"
            } else {
                "number"
            };
            number = number.or_else(|| row.get(key).and_then(|v| v.as_u64()));
        }
    }
    let matched = found && (unmerged_only || !open);
    Some(TerminalTip {
        matched,
        number: number.filter(|_| matched),
    })
}

#[cfg(test)]
#[path = "tests/forge_task_1222_gc_forge_tests_inline_tests.rs"]
mod task_1222_gc_forge_tests;

/// Closed read surface for flow metrics; never invokes mutation or train retry state.
// trace:STORY-2699 | ai:codex
pub(crate) fn flow_report_read(root: &Path, args: &[&str]) -> Result<serde_json::Value> {
    anyhow::ensure!(
        matches!(args, ["pr", "view", ..] | ["run", "list", ..]),
        "unsupported flow read"
    );
    let gh = crate::resolve_gh_binary().ok_or_else(|| anyhow::anyhow!("gh is unavailable"))?;
    let mut cmd = Command::new(gh);
    cmd.current_dir(root)
        .args(args)
        .stdin(std::process::Stdio::null());
    match crate::forge_observed::observe_gh_stdout(crate::command_output_with_timeout(
        cmd,
        std::time::Duration::from_secs(15),
    )) {
        Observed::Known(body) => Ok(serde_json::from_str(&body)?),
        Observed::Pending(why) | Observed::Transient(why) => {
            anyhow::bail!("flow forge evidence unavailable: {why}")
        }
    }
}

/// One bounded, repository-pinned read for all open PRs. No per-PR forge calls.
// trace:STORY-2688 | ai:codex
pub(crate) fn pr_state_batch(
    root: &Path,
    timeout: std::time::Duration,
) -> Result<Vec<serde_json::Value>> {
    let repo = pr_state_repository(root)?;
    read_pr_batch(root, timeout, "", pr_state_output, Some(repo), false)
}

pub(crate) type BatchOutput = fn(Command, std::time::Duration) -> Result<std::process::Output>;

pub(crate) fn pr_state_output(
    cmd: Command,
    timeout: std::time::Duration,
) -> Result<std::process::Output> {
    crate::command_output_with_timeout(cmd, timeout).context("PR state probe failed or timed out")
}

// trace:BUG-2873 | ai:codex
pub(crate) fn pr_display_origin(root: &Path) -> Option<String> {
    crate::forge_lookup::with_forge_lookup_deadline(std::time::Duration::from_millis(500), || {
        origin_url(root)
    })
}

/// The host and project that `origin` names.
// trace:BUG-2873 | ai:claude
pub(crate) fn origin_repository(url: &str) -> Option<(String, String)> {
    Some((forge_host_of(url)?, project_path_of(url)?))
}

pub(crate) fn read_pr_batch(
    root: &Path,
    timeout: std::time::Duration,
    extra: &str,
    output: BatchOutput,
    repo: Option<(String, String)>,
    allow_at_limit: bool,
) -> Result<Vec<serde_json::Value>> {
    let mut cmd = Command::new("gh");
    cmd.current_dir(root).args(["pr", "list"]);
    if let Some((host, project)) = repo {
        pr_state_pin(&mut cmd, root, &host);
        cmd.args(["--repo", &format!("{host}/{project}")]);
    }
    cmd.args(["--state", "open", "--limit", "1000", "--json",
        &format!("number,url,title,state,headRefOid,headRefName,baseRefOid,baseRefName,mergeable,mergeStateStatus,isDraft,labels,statusCheckRollup{extra}")]);
    let out = output(cmd, timeout)?;
    anyhow::ensure!(
        out.status.success(),
        "PR state forge observation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    anyhow::ensure!(
        out.stdout.len() <= 8 * 1024 * 1024,
        "PR state snapshot too large"
    );
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)?;
    anyhow::ensure!(
        rows.len() < 1000 || (allow_at_limit && rows.len() == 1000),
        "PR state snapshot truncated at 1000 PRs"
    );
    Ok(rows)
}
/// Pin the advisory risk comparison to origin's PR at the reviewed head.
// trace:BUG-2737 | ai:codex
// `url` is origin read through the admitted checkout (TASK-3874), not ambient Git.
pub(crate) fn review_risk_pr_base(root: &Path, url: &str, pr: u64, head: &str) -> Option<String> {
    review_risk_pr_base_within(root, url, pr, head, std::time::Duration::from_secs(15))
}

// One deadline covers finding `gh` (its `--version` probes) and the PR read.
// trace:TASK-3874 | ai:claude
fn review_risk_pr_base_within(
    root: &Path,
    url: &str,
    pr: u64,
    head: &str,
    limit: std::time::Duration,
) -> Option<String> {
    let deadline = std::time::Instant::now() + limit;
    let (host, project) = pr_state_remote(url).ok()?;
    let gh = crate::kernel::resolve_gh_binary_for_probe_before(deadline)?;
    let mut cmd = forge_read_command(&gh);
    pr_state_pin(&mut cmd, root, &host);
    cmd.args([
        "pr",
        "view",
        &pr.to_string(),
        "--repo",
        &format!("{host}/{project}"),
        "--json",
        "headRefOid,baseRefOid",
    ]);
    let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
    let out = crate::command_output_with_timeout(cmd, remaining)?;
    if !out.status.success() {
        return None;
    }
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    if !row["headRefOid"].as_str()?.eq_ignore_ascii_case(head) {
        return None;
    }
    Some(row["baseRefOid"].as_str()?.to_owned())
}

// trace:STORY-2688 | ai:codex
fn pr_state_repository(root: &Path) -> Result<(String, String)> {
    let mut git = Command::new("git");
    git.current_dir(root).args(["remote", "get-url", "origin"]);
    let out = crate::command_output_with_timeout(git, std::time::Duration::from_millis(500))
        .context("repository probe failed or timed out")?;
    anyhow::ensure!(out.status.success(), "cannot resolve PR state repository");
    pr_state_remote(String::from_utf8(out.stdout)?.trim())
}
pub(crate) fn pr_state_remote(remote: &str) -> Result<(String, String)> {
    anyhow::ensure!(detect_forge_kind(remote) == ForgeKind::GitHub,
        "PR state batch collection currently supports GitHub; unsupported forge requires advisor routing");
    Ok((
        forge_host_of(remote).context("missing forge host")?,
        project_path_of(remote).context("missing forge project")?,
    ))
}
fn pr_state_pin(cmd: &mut Command, root: &Path, host: &str) {
    cmd.current_dir(root)
        .stdin(std::process::Stdio::null())
        .env("GH_HOST", host);
    for key in [
        "GH_REPO",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        cmd.env_remove(key);
    }
}
/// Workflow tree OIDs for every pinned head and base in one GraphQL request.
// trace:STORY-2688 | ai:codex
pub(crate) fn pr_state_workflows(
    root: &Path,
    rows: &[serde_json::Value],
    timeout: std::time::Duration,
) -> Result<serde_json::Value> {
    let (host, project) = pr_state_repository(root)?;
    let (owner, name) = project.split_once('/').context("invalid repository path")?;
    let mut fields = String::new();
    for (i, row) in rows.iter().enumerate() {
        let number = row["number"].as_u64().context("missing PR number")?;
        fields.push_str(&format!(" r{i}: pullRequest(number: {number}) {{ baseRef {{ branchProtectionRule {{ requiredStatusCheckContexts }} }} }}"));
        for (suffix, field) in [("h", "headRefOid"), ("b", "baseRefOid")] {
            let sha = row[field].as_str().context("missing pinned SHA")?;
            anyhow::ensure!(
                (40..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid pinned SHA"
            );
            fields.push_str(&format!(
                " p{i}{suffix}: object(expression: \"{sha}:.github/workflows\") {{ oid }}"
            ));
        }
    }
    let query = format!(
        "query {{ repository(owner: {}, name: {}) {{ {fields} }} }}",
        serde_json::to_string(owner)?,
        serde_json::to_string(name)?
    );
    let mut cmd = Command::new("gh");
    pr_state_pin(&mut cmd, root, &host);
    cmd.args([
        "api",
        "graphql",
        "--hostname",
        &host,
        "-f",
        &format!("query={query}"),
    ]);
    let out = crate::command_output_with_timeout(cmd, timeout)
        .context("PR state probe failed or timed out")?;
    anyhow::ensure!(out.status.success(), "workflow batch observation failed");
    let body: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    anyhow::ensure!(
        body.get("errors").is_none(),
        "workflow batch returned GraphQL errors"
    );
    Ok(body["data"]["repository"].clone())
}

// Concrete client for the operator emergency command. Keeping process effects
// here preserves the forge boundary; lifecycle and restoration policy stay in
// pr_emergency_land, whose tests inject a fake client.
// trace:STORY-2732 | ai:codex
pub(crate) mod emergency_land {
    use super::ForgeKind;
    use crate::pr_emergency_land::{wait_for_evidence, EvidenceError, Forge};
    use anyhow::{bail, ensure, Context, Result};
    use serde_json::Value;
    use std::cell::{Cell, RefCell};
    use std::io::{Read, Seek};
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    // trace:TASK-3788 | ai:codex
    pub(crate) fn supported(kind: ForgeKind) -> Result<()> {
        ensure!(
            kind != ForgeKind::None,
            "no forge-side protection to lift; push the fix normally"
        );
        Ok(())
    }
    pub(crate) fn policy(project: &Value) -> Result<Value> {
        let mut saved = serde_json::Map::new();
        for field in [
            "only_allow_merge_if_pipeline_succeeds",
            "allow_merge_on_skipped_pipeline",
            "only_allow_merge_if_all_discussions_are_resolved",
        ] {
            // GitLab documents null for the skipped-pipeline setting. Missing
            // evidence and null in either required boolean still refuse.
            // trace:TASK-3788 | ai:codex
            let value = project
                .get(field)
                .with_context(|| format!("missing merge policy field {field}"))?;
            ensure!(
                value.is_boolean()
                    || (field == "allow_merge_on_skipped_pipeline" && value.is_null()),
                "invalid merge policy field {field}"
            );
            saved.insert(field.into(), value.clone());
        }
        Ok(Value::Object(saved))
    }
    // Normalize only settled, non-conflicting GitLab observations. The CI,
    // approval and discussion gates may still refuse the actual merge.
    // trace:TASK-3788 | ai:codex
    pub(crate) fn gitlab_change(mr: &Value) -> Result<Value> {
        ensure!(
            mr["overflow"] == false,
            "GitLab diff is incomplete or overflow is unknown"
        );
        ensure!(
            mr["sha"].as_str().is_some_and(|s| !s.is_empty())
                && mr["diff_refs"]["head_sha"] == mr["sha"],
            "MR diff does not match its current head"
        );
        let changes = mr["changes"].as_array().context("missing MR changes")?;
        let count = mr["changes_count"]
            .as_str()
            .context("missing MR change count")?
            .parse::<usize>()
            .context("GitLab diff count is incomplete")?;
        ensure!(
            count == changes.len(),
            "GitLab diff count differs from returned changes"
        );
        let mut additions = 0u64;
        let mut deletions = 0u64;
        for change in changes {
            ensure!(
                change["too_large"] != true && change["collapsed"] != true,
                "GitLab diff is truncated"
            );
            for line in change["diff"].as_str().context("missing MR diff")?.lines() {
                if line.starts_with('+') {
                    additions += 1;
                }
                if line.starts_with('-') {
                    deletions += 1;
                }
            }
        }
        let settled = matches!(
            mr["detailed_merge_status"].as_str(),
            Some(
                "mergeable"
                    | "ci_must_pass"
                    | "ci_still_running"
                    | "not_approved"
                    | "discussions_not_resolved"
            )
        );
        let draft = mr
            .get("draft")
            .or_else(|| mr.get("work_in_progress"))
            .context("missing draft state")?;
        ensure!(draft.is_boolean(), "invalid draft state");
        Ok(serde_json::json!({
            "state": if mr["state"] == "opened" { "OPEN" } else { "CLOSED" },
            "baseRefName": mr["target_branch"],
            "mergeable": if settled && mr["has_conflicts"] == false { "MERGEABLE" } else { "UNKNOWN" },
            "mergeStateStatus": "CLEAN", "isDraft": draft,
            "additions": additions, "deletions": deletions, "changedFiles": changes.len(),
            "headRefOid": mr["sha"], "title": mr["title"],
            "required_checks": [{"name":"Pipelines must succeed", "state":mr["head_pipeline"]}]
        }))
    }
    pub(crate) struct Client {
        pub(crate) kind: ForgeKind,
        #[cfg(test)]
        fake: Option<Box<dyn Fn(&[&str]) -> Result<String>>>,
        root: PathBuf,
        forge_cli: PathBuf,
        critical: bool,
        signals: RefCell<crate::forwarded_signals::Forwarding>,
        interrupted: Cell<bool>,
    }
    impl Client {
        pub(crate) fn new(root: PathBuf, kind: ForgeKind) -> Result<Self> {
            supported(kind)?;
            let cli = crate::resolve_forge_cli(kind).context("forge CLI is required")?;
            Self::with_cli(root, kind, cli.into())
        }

        pub(crate) fn with_cli(root: PathBuf, kind: ForgeKind, forge_cli: PathBuf) -> Result<Self> {
            Ok(Self {
                kind,
                #[cfg(test)]
                fake: None,
                root,
                forge_cli,
                critical: false,
                signals: RefCell::new(crate::forwarded_signals::Forwarding::install()?),
                interrupted: Cell::new(false),
            })
        }

        #[cfg(test)]
        pub(crate) fn fake(
            kind: ForgeKind,
            fake: impl Fn(&[&str]) -> Result<String> + 'static,
        ) -> Self {
            Self {
                kind,
                fake: Some(Box::new(fake)),
                root: PathBuf::new(),
                forge_cli: PathBuf::new(),
                critical: false,
                signals: RefCell::new(crate::forwarded_signals::Forwarding::install().unwrap()),
                interrupted: Cell::new(false),
            }
        }

        // trace:TASK-3788 | ai:codex
        pub(crate) fn prepare_gitlab(&mut self, n: u64) -> Result<(Value, String, Value, String)> {
            let project = self.api("GET", "projects/:id")?;
            let path = project["path_with_namespace"]
                .as_str()
                .context("missing GitLab project path")?;
            let scope = format!("projects/{}", crate::pr_emergency_land::encode(path));
            let base = project["default_branch"]
                .as_str()
                .context("missing default branch")?
                .to_owned();
            let mut mr = self.api("GET", &format!("{scope}/merge_requests/{n}"))?;
            let changes = self.api("GET", &format!("{scope}/merge_requests/{n}/changes"))?;
            ensure!(
                changes["sha"] == mr["sha"],
                "MR head changed while reading its diff"
            );
            mr["changes"] = changes["changes"].clone();
            mr["overflow"] = changes["overflow"].clone();
            ensure!(
                changes["changes_count"] == mr["changes_count"],
                "MR diff count changed"
            );
            ensure!(
                mr["target_project_id"] == project["id"] && project["id"].is_u64(),
                "MR targets another project"
            );
            Ok((gitlab_change(&mr)?, scope, policy(&project)?, base))
        }

        fn interrupted(&self) -> bool {
            if self.signals.borrow_mut().take().is_some() {
                self.interrupted.set(true);
            }
            self.interrupted.get()
        }
        /// Files avoid pipe deadlocks; a per-call deadline bounds hung forge children.
        pub(crate) fn command(&self, args: &[&str]) -> Result<String> {
            self.command_with_budget(args, Duration::from_secs(45))
        }
        pub(crate) fn command_with_budget(
            &self,
            args: &[&str],
            budget: Duration,
        ) -> Result<String> {
            #[cfg(test)]
            if let Some(fake) = &self.fake {
                return fake(args);
            }
            let restoring = self.critical
                && args.first() == Some(&"api")
                && (args.get(2) == Some(&"POST")
                    || (self.kind == ForgeKind::GitLab
                        && args.get(2) == Some(&"PUT")
                        && args.last() == Some(&"only_allow_merge_if_pipeline_succeeds=true"))
                    || (self.kind == ForgeKind::GitLab && args.get(2) == Some(&"GET"))
                    || args
                        .last()
                        .is_some_and(|s| s.ends_with("/protection") || s.contains("/pulls/")));
            ensure!(
                restoring || !self.interrupted(),
                "emergency forge call interrupted"
            );
            let mut stdout = tempfile::tempfile()?;
            let mut stderr = tempfile::tempfile()?;
            let mut child = std::process::Command::new(&self.forge_cli)
                .current_dir(&self.root)
                .args(args)
                .process_group(0)
                .stdout(stdout.try_clone()?)
                .stderr(stderr.try_clone()?)
                .spawn()?;
            let deadline = Instant::now() + budget.min(Duration::from_secs(45));
            if self.kind == ForgeKind::GitHub {
                crate::forge_calls::record();
            }
            let status = loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                if (!restoring && self.interrupted()) || Instant::now() >= deadline {
                    crate::forwarded_signals::signal_child_tree(child.id(), &[], libc::SIGKILL);
                    let _ = child.wait();
                    bail!("forge call interrupted or timed out: {}", args.join(" "));
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            ensure!(
                restoring || !self.interrupted(),
                "emergency forge call interrupted"
            );
            stdout.rewind()?;
            stderr.rewind()?;
            let mut output = String::new();
            let mut error = String::new();
            stdout.read_to_string(&mut output)?;
            stderr.read_to_string(&mut error)?;
            ensure!(status.success(), "forge {} failed: {error}", args.join(" "));
            Ok(output)
        }
        // Read actual parents rather than inferring topology from squash mode:
        // GitLab can squash and still create a two-parent merge commit.
        // trace:TASK-3788 | ai:codex
        pub(crate) fn revert_command(&self, scope: &str, sha: &str) -> Result<String> {
            if self.kind != ForgeKind::GitLab {
                return Ok(format!("git revert {sha}"));
            }
            let commit = self.json(&[
                "api",
                "-X",
                "GET",
                &format!("{scope}/repository/commits/{sha}"),
            ])?;
            crate::pr_emergency_land::gitlab_revert_command(&commit, sha)
        }

        pub(crate) fn json(&self, args: &[&str]) -> Result<Value> {
            Ok(serde_json::from_str(&self.command(args)?)?)
        }
    }
    impl Forge for Client {
        fn api(&mut self, method: &str, endpoint: &str) -> Result<Value> {
            if method == "DELETE" && endpoint.ends_with("/enforce_admins") {
                self.critical = true;
            }
            let output = self.command(&["api", "-X", method, endpoint])?;
            if output.trim().is_empty() {
                Ok(Value::Null)
            } else {
                Ok(serde_json::from_str(&output)?)
            }
        }
        // trace:TASK-4274 | ai:codex
        fn live(&mut self, scope: &str, n: u64, deadline: Instant) -> Result<Value, EvidenceError> {
            use std::sync::atomic::Ordering;
            let kind = self.kind;
            let endpoint = if kind == ForgeKind::GitLab {
                format!("{scope}/merge_requests/{n}")
            } else {
                let (repo, _) = scope
                    .split_once("/branches/")
                    .context("missing protection scope")
                    .map_err(EvidenceError::Unreadable)?;
                format!("{repo}/pulls/{n}")
            };
            let parse = move |output: String| -> Result<Value> {
                let change: Value = serde_json::from_str(&output)?;
                let (base, head) = if kind == ForgeKind::GitLab {
                    (&change["target_branch"], &change["sha"])
                } else {
                    (&change["base"]["ref"], &change["head"]["sha"])
                };
                Ok(
                    serde_json::json!({"baseRefName":base, "headRefOid":head, "labels":change["labels"]}),
                )
            };
            let describe =
                |error: anyhow::Error| error.context("cannot read live target, head and labels");
            #[cfg(test)]
            if let Some(fake) = &self.fake {
                return fake(&["api", "-X", "GET", &endpoint])
                    .and_then(parse)
                    .map_err(describe)
                    .map_err(EvidenceError::Unreadable);
            }
            let mut command = std::process::Command::new(&self.forge_cli);
            command
                .current_dir(&self.root)
                .args(["api", "-X", "GET", &endpoint])
                .process_group(0);
            let mut read = move |stop: std::sync::Arc<std::sync::atomic::AtomicBool>| {
                let stdout = tempfile::tempfile()?;
                let stderr = tempfile::tempfile()?;
                command
                    .stdout(stdout.try_clone()?)
                    .stderr(stderr.try_clone()?);
                ensure!(!stop.load(Ordering::Relaxed), "live read stopped");
                let mut child = command.spawn()?;
                crate::forge_calls::record_command(&command);
                let status = (|| loop {
                    ensure!(!stop.load(Ordering::Relaxed), "live read stopped");
                    if let Some(status) = child.try_wait()? {
                        return Ok(status);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                })()
                .inspect_err(|_: &anyhow::Error| {
                    crate::forwarded_signals::signal_child_tree(child.id(), &[], libc::SIGKILL);
                    let _ = child.wait();
                })?;
                let mut file = if status.success() { stdout } else { stderr };
                let mut output = String::new();
                file.rewind()?;
                file.read_to_string(&mut output)?;
                ensure!(status.success(), "forge GET {endpoint} failed: {output}");
                parse(output)
            };
            wait_for_evidence(
                deadline,
                || self.interrupted(),
                move |stop| read(stop).map_err(describe),
            )
        }
        fn interrupted(&self) -> bool {
            Client::interrupted(self)
        }
        fn needs_lift(&self, backup: &Value) -> Result<bool> {
            if self.kind == ForgeKind::GitLab {
                return policy(backup)?["only_allow_merge_if_pipeline_succeeds"]
                    .as_bool()
                    .context("missing pipeline policy");
            }
            backup["enforce_admins"]["enabled"]
                .as_bool()
                .context("missing enforce_admins.enabled in protection backup")
        }
        fn lift(&mut self, scope: &str) -> Result<()> {
            if self.kind == ForgeKind::GitLab {
                self.critical = true;
                self.command(&[
                    "api",
                    "-X",
                    "PUT",
                    scope,
                    "-f",
                    "only_allow_merge_if_pipeline_succeeds=false",
                ])?;
                return Ok(());
            }
            self.api("DELETE", &format!("{scope}/enforce_admins"))?;
            Ok(())
        }
        fn restore_protection(&mut self, scope: &str) -> Result<()> {
            if self.kind == ForgeKind::GitLab {
                self.command(&[
                    "api",
                    "-X",
                    "PUT",
                    scope,
                    "-f",
                    "only_allow_merge_if_pipeline_succeeds=true",
                ])?;
                return Ok(());
            }
            self.api("POST", &format!("{scope}/enforce_admins"))?;
            Ok(())
        }
        fn verify_protection(&mut self, scope: &str, backup: &Value) -> Result<()> {
            use crate::pr_emergency_land::without_urls;
            let after = self.api("GET", scope)?;
            if self.kind == ForgeKind::GitLab {
                ensure!(
                    policy(&after)? == policy(backup)?,
                    "merge policy differs from backup"
                );
                return Ok(());
            }
            ensure!(
                without_urls(after) == without_urls(backup.clone()),
                "protection differs from backup"
            );
            Ok(())
        }
        fn recovery_command(&self, scope: &str, backup: &Value) -> String {
            if self.kind == ForgeKind::GitLab {
                return format!(
                    "glab api -X PUT {scope} -f only_allow_merge_if_pipeline_succeeds={}",
                    backup["only_allow_merge_if_pipeline_succeeds"]
                );
            }
            format!("gh api -X POST {scope}/enforce_admins")
        }
        fn merge_sha(&mut self, scope: &str, n: u64) -> Result<String> {
            if self.kind == ForgeKind::GitLab {
                let info = self.api("GET", &format!("{scope}/merge_requests/{n}"))?;
                return Ok(if info["state"] == "merged" {
                    info["merge_commit_sha"]
                        .as_str()
                        .or_else(|| info["squash_commit_sha"].as_str())
                        .unwrap_or("")
                        .to_owned()
                } else {
                    String::new()
                });
            }
            let repo = scope
                .split("/branches/")
                .next()
                .context("missing protection scope")?;
            let info = self.api("GET", &format!("{repo}/pulls/{n}"))?;
            Ok(if info["merged"] == true {
                info["merge_commit_sha"].as_str().unwrap_or("").to_owned()
            } else {
                String::new()
            })
        }
        fn merge(&mut self, n: u64, title: &str, head: &str) -> Result<()> {
            self.critical = true;
            if self.kind == ForgeKind::GitLab {
                self.command(&[
                    // Use the server merge endpoint directly: glab mr merge's
                    // MRCheckErrors rejects already-armed MRs behind running/red CI.
                    // Server approval and protected-branch checks still apply.
                    // trace:TASK-3788 | ai:codex
                    "api",
                    "-X",
                    "PUT",
                    &format!("projects/:id/merge_requests/{n}/merge"),
                    "-f",
                    "squash=true",
                    "-f",
                    "auto_merge=false",
                    "-f",
                    "merge_when_pipeline_succeeds=false",
                    "-f",
                    &format!("sha={head}"),
                    "-f",
                    &format!("squash_commit_message={title}"),
                ])?;
                return Ok(());
            }
            self.command(&[
                "pr",
                "merge",
                &n.to_string(),
                "--squash",
                "--admin",
                "--subject",
                title,
                "--match-head-commit",
                head,
            ])?;
            Ok(())
        }
    }
}

/// `gh api <args>` from `root`, with an optional JSON body on stdin, for
/// callers that read and write one GitHub resource (`aida land mode`'s
/// branch-protection checks). A non-success exit is an error naming the
/// call and gh's message.
// trace:STORY-2897 | ai:claude
// trace:TASK-4013 | ai:codex
pub(crate) fn gh_api(root: &Path, args: &[&str], input: Option<&str>) -> Result<String> {
    use std::io::Write;
    let mut cmd = std::process::Command::new("gh");
    cmd.current_dir(root)
        .arg("api")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().with_context(|| "could not run `gh`")?;
    crate::forge_calls::record();
    match input {
        Some(body) => child
            .stdin
            .take()
            .context("no stdin for `gh`")?
            .write_all(body.as_bytes())?,
        None => drop(child.stdin.take()),
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        anyhow::bail!(
            "`gh api {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Bounded read port for the throughput guard (`aida land stalls`): check
/// runs, job logs and the base branch's runs. Read-only. A call that does not
/// finish in `timeout`, or exits non-zero, is an error with gh's first line.
// trace:STORY-2906 | ai:claude
pub(crate) fn github_stall_read(
    root: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::result::Result<String, String> {
    let gh = crate::resolve_gh_binary().ok_or("gh is not installed")?;
    let mut command = std::process::Command::new(gh);
    command
        .current_dir(root)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .args(args);
    let timeout = crate::forge_lookup::remaining_call_budget(timeout).map_err(|e| e.to_string())?;
    let out = crate::command_output_with_timeout(command, timeout)
        .ok_or_else(|| format!("gh timed out after {}s or did not start", timeout.as_secs()))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr)
            .lines()
            .next()
            .unwrap_or("gh failed")
            .trim()
            .to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// Bounded read ports for the required-workflow startup monitor. Protection
// callers retain nonzero exits to distinguish absent policy from unreadability.
// trace:STORY-2856 | ai:codex
pub(crate) fn github_startup_api(root: &Path, endpoint: &str) -> Result<std::process::Output> {
    github_startup_output(root, &["api", endpoint])
}
pub(crate) fn github_startup_output(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let prepare = watcher_command(root).context("gh unavailable")?;
    let mut command = prepare();
    command.args(args);
    match crate::command_output_with_timeout_capped(
        command,
        std::time::Duration::from_secs(3),
        2 * 1024 * 1024,
    ) {
        crate::BoundedCommandOutput::Completed(out) => Ok(out),
        _ => anyhow::bail!("startup observation timed out"),
    }
}
