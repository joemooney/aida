//! `aida dev build` and `aida dev rollback`: the single dev-binary pipeline.
//!
//! Build -> smoke test -> promote. The promoted set (`aida`, `aida-porcelain`, `aida-tui`)
//! lives in a directory OUTSIDE `target/` (default
//! `~/.local/share/aida/live/`), so `cargo clean`, a raw `cargo build` or
//! `make build-fast` can never change or remove the binary every session runs.
//! The previous generation is kept in `live/prev/` for a one-step rollback.
//!
//! Every side-effecting step that would touch the real toolchain or host
//! (git probe, live-wave guard, cargo build, `cargo clean`, smoke test, MCP
//! restart, the link confirmation prompt) goes through [`BuildSteps`], so the
//! pipeline is tested with fakes and temp directories; the filesystem moves
//! (promote, rollback, `--clean`, link install) take explicit paths in a
//! [`DevLayout`] and are tested against temp dirs directly.
// trace:STORY-1646 | ai:claude

use crate::cli::DevCleanMode;
use crate::process_retry::RetryEtxtbsy;
use anyhow::{anyhow, bail, Context, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The binaries that make up one live build, promoted and rolled back together.
pub(crate) const LIVE_BINARIES: [&str; 3] = ["aida", "aida-porcelain", "aida-tui"];

/// Cargo profile `aida dev build` compiles (same as `make build-fast`).
const PROFILE: &str = "agent";

/// Remedy appended to every build / smoke-test failure.
const CLEAN_HINT: &str = "if this looks like incremental-cache trouble, retry with \
     `aida dev build --clean` (or `aida dev build --clean=full` to rebuild dependencies too)";

/// Where the pipeline reads builds from and writes the live pair to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DevLayout {
    /// The AIDA checkout being built.
    pub repo: PathBuf,
    /// Cargo's target dir for `repo` (`$CARGO_TARGET_DIR` or `<repo>/target`).
    pub target_dir: PathBuf,
    /// The live directory the PATH links point at.
    pub live_dir: PathBuf,
    /// Where `--install-links` puts the live binary links.
    pub link_dir: PathBuf,
}

impl DevLayout {
    /// Layout for `repo` with the default (or env-overridden) live and link dirs.
    pub(crate) fn for_repo(repo: &Path) -> Result<Self> {
        let target_dir = env_path("CARGO_TARGET_DIR")
            .map(|p| if p.is_absolute() { p } else { repo.join(p) })
            .unwrap_or_else(|| repo.join("target"));
        let layout = Self {
            repo: repo.to_path_buf(),
            target_dir,
            live_dir: default_live_dir()?,
            link_dir: default_link_dir()?,
        };
        layout.check_live_outside_target()?;
        Ok(layout)
    }

    /// Refuse a live dir inside the target dir: `cargo clean` would delete
    /// the live pair, which is the whole point of keeping it separate.
    // trace:STORY-1646 | ai:claude
    pub(crate) fn check_live_outside_target(&self) -> Result<()> {
        let target = canonical_or_self(&self.target_dir);
        let live = canonical_or_self(&self.live_dir);
        if live.starts_with(&target) {
            bail!(
                "the live dir {} is inside cargo's target dir {}, where `cargo clean` would delete \
                 the live binaries. Point AIDA_DEV_LIVE_DIR somewhere outside it (the default is \
                 ~/.local/share/aida/live). Nothing was changed.",
                self.live_dir.display(),
                self.target_dir.display()
            );
        }
        Ok(())
    }

    pub(crate) fn built(&self, name: &str) -> PathBuf {
        self.target_dir.join(PROFILE).join(name)
    }

    pub(crate) fn live(&self, name: &str) -> PathBuf {
        self.live_dir.join(name)
    }

    pub(crate) fn prev_dir(&self) -> PathBuf {
        self.live_dir.join("prev")
    }

    pub(crate) fn prev(&self, name: &str) -> PathBuf {
        self.prev_dir().join(name)
    }

    pub(crate) fn incremental_dir(&self) -> PathBuf {
        self.target_dir.join(PROFILE).join("incremental")
    }

    pub(crate) fn link(&self, name: &str) -> PathBuf {
        self.link_dir.join(name)
    }
}

/// `path` canonicalized; when it does not exist yet, its nearest existing
/// ancestor canonicalized with the remaining components re-appended.
// trace:STORY-1646 | ai:claude
fn canonical_or_self(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = cur.canonicalize() {
            return tail.iter().rev().fold(real, |acc, c| acc.join(c));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `$AIDA_DEV_LIVE_DIR`, else `~/.local/share/aida/live`.
pub(crate) fn default_live_dir() -> Result<PathBuf> {
    if let Some(dir) = env_path("AIDA_DEV_LIVE_DIR") {
        return Ok(dir);
    }
    let home = crate::home_dir()
        .context("cannot locate the home directory for the live dir; set AIDA_DEV_LIVE_DIR")?;
    Ok(home.join(".local").join("share").join("aida").join("live"))
}

/// `$AIDA_DEV_LINK_DIR`, else `~/.local/bin`.
pub(crate) fn default_link_dir() -> Result<PathBuf> {
    if let Some(dir) = env_path("AIDA_DEV_LINK_DIR") {
        return Ok(dir);
    }
    let home = crate::home_dir()
        .context("cannot locate the home directory for the link dir; set AIDA_DEV_LINK_DIR")?;
    Ok(home.join(".local").join("bin"))
}

// ---------------------------------------------------------------------------
// Promotion gate
// ---------------------------------------------------------------------------

/// What git says about the checkout being built.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CheckoutState {
    /// A `git worktree add` checkout rather than the primary one.
    pub is_linked_worktree: bool,
    /// Current branch, `None` when HEAD is detached.
    pub branch: Option<String>,
    /// Paths with tracked modifications (staged or not).
    pub tracked_changes: Vec<String>,
    /// Count of untracked (non-ignored) files.
    pub untracked: usize,
    /// Whether the landing ref (see [`landing_ref`]) exists.
    pub has_upstream: bool,
    /// Commits in HEAD that the landing ref lacks.
    pub ahead: usize,
    /// Commits in the landing ref that HEAD lacks.
    pub behind: usize,
    /// `git rev-parse HEAD`, when readable.
    // trace:STORY-1646 | ai:claude
    pub head: Option<String>,
}

/// Why a build stops after the smoke test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildOnlyReason {
    /// `--no-promote` was passed.
    NoPromote,
    /// Built in a linked worktree that is not on `integration`; such builds
    /// never promote.
    Worktree,
}

/// The promotion decision, made before building and re-checked before promoting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PromotionPlan {
    Promote { warnings: Vec<String> },
    BuildOnly(BuildOnlyReason),
    Refuse { reasons: Vec<String> },
}

/// The integration branch: fast local landing, with `main` as the batched
/// verification checkpoint (STORY-2737). Slice (c) moves this to config.
// trace:STORY-2737 | ai:claude
pub(crate) const INTEGRATION_BRANCH: &str = "integration";

/// The remote-tracking ref a checkout on `branch` is compared with: its own
/// `origin/integration` on the integration branch, otherwise `origin/main`.
// trace:STORY-2737 | ai:claude
pub(crate) fn landing_ref(branch: Option<&str>) -> &'static str {
    match branch {
        Some(INTEGRATION_BRANCH) => "origin/integration",
        _ => "origin/main",
    }
}

/// `[landing] promote_live_binary_from = "green-main"`: the live binary is
/// promoted from `main` only when every check of the CI-gated set is green
/// on the exact HEAD commit. `merge-hold-gate` runs on pull requests only,
/// so it is not required of a `main` commit. The refusal names the newest
/// green first-parent commit, when one is near. `clean-main`
/// never refuses here. `no-new-failures` is decided by
/// [`BuildSteps::no_new_failures`], which compares against the promoted
/// commit; called here, without that commit, it fails closed, never
/// weakening to `clean-main`.
// trace:STORY-2897 | ai:claude
// trace:TASK-HOME-2161 | ai:codex
pub(crate) fn green_main_refusal(
    repo: &Path,
    sha: Option<&str>,
) -> Result<Option<String>, PromotionRefused> {
    let policy =
        crate::landing_policy::load_for_merge(repo).map_err(unreadable_promotion_policy)?;
    match policy.promote_from {
        crate::landing_policy::PromoteFrom::CleanMain => return Ok(None),
        crate::landing_policy::PromoteFrom::NoNewFailures => {
            return Ok(Some(no_new_failures_refusal()))
        }
        crate::landing_policy::PromoteFrom::GreenMain => {}
    }
    let lead = "the green-main promotion policy requires green CI for the live binary";
    // Fail closed: no commit to check is never "green".
    let Some(sha) = sha.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Some(format!(
            "{lead}, and the commit being promoted could not be read, so its CI is unknown; \
             the live binary stays where it is."
        )));
    };
    let required: Vec<&str> = policy
        .ci_gated_checks
        .iter()
        .map(String::as_str)
        .filter(|name| *name != crate::landing_policy::MERGE_HOLD_GATE)
        .collect();
    let forge = crate::forge::forge_for(repo);
    let ci = |sha: &str| {
        forge
            .commit_checks(sha)
            .map(|checks| crate::forge::judge_commit_checks(&checks, &required))
    };
    let Some(state) = green_main_state(sha, ci(sha)) else {
        return Ok(None);
    };
    let parents: Vec<String> = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "rev-list",
            "--first-parent",
            &format!("--max-count={LAST_GREEN_SEARCH}"),
            &format!("{sha}~1"),
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut unreadable = 0usize;
    let mut last_green = None;
    for parent in &parents {
        match ci(parent) {
            Ok(crate::forge::CommitCi::Green) => {
                last_green = Some(parent.clone());
                break;
            }
            Ok(_) => {}
            Err(_) => unreadable += 1,
        }
    }
    Ok(Some(format!(
        "{lead}, and {state}. {}",
        last_green_note(last_green.as_deref(), parents.len(), unreadable)
    )))
}

/// PURE: the refusal under `promote_live_binary_from = "no-new-failures"`
/// when the check is asked without the promoted commit to compare against.
// trace:STORY-2897 | ai:claude
// trace:STORY-2912 | ai:claude
pub(crate) fn no_new_failures_refusal() -> String {
    "`[landing] promote_live_binary_from = \"no-new-failures\"` is set, but this check has no \
     promoted commit to compare the commit's failures with, so nothing is promoted under it; \
     the live binary stays where it is."
        .to_string()
}

/// PURE: why a staged build may not be promoted under green-main: it must
/// report exactly the commit being promoted, built clean.
// trace:STORY-2897 | ai:claude
pub(crate) fn green_main_staged_refusal(staged: Option<&str>, head: &str) -> Option<String> {
    if let Err(why) = check_staged_sha(staged, head) {
        return Some(format!(
            "the staged build is not the commit being promoted: {why}"
        ));
    }
    staged.filter(|s| s.ends_with("+dirty")).map(|s| {
        format!(
            "the staged build ({s}) was built from uncommitted changes, so no CI result covers it"
        )
    })
}

/// How far back the refusal looks for the newest green commit.
const LAST_GREEN_SEARCH: usize = 50;

/// PURE: what the refusal says about the newest green commit before the
/// refused one, keeping "none found" apart from "CI could not be read".
// trace:STORY-2897 | ai:claude
pub(crate) fn last_green_note(
    last_green: Option<&str>,
    searched: usize,
    unreadable: usize,
) -> String {
    match last_green {
        Some(sha) => format!(
            "The newest green commit before it is {}; the live binary stays where it is.",
            &sha[..sha.len().min(12)]
        ),
        None if searched == 0 => {
            "Its history could not be read, so the newest green commit is unknown; the live \
             binary stays where it is."
                .to_string()
        }
        None if unreadable > 0 => format!(
            "No green commit was found among the {searched} before it, and CI could not be read \
             for {unreadable} of them; the live binary stays where it is."
        ),
        None => format!(
            "None of the {searched} commits before it has green CI; the live binary stays where \
             it is."
        ),
    }
}

/// PURE: why `sha`'s CI does not allow promotion (`None` when green).
// trace:STORY-2897 | ai:claude
pub(crate) fn green_main_state(sha: &str, ci: Result<crate::forge::CommitCi>) -> Option<String> {
    use crate::forge::CommitCi;
    let short = &sha[..sha.len().min(12)];
    match ci {
        Ok(CommitCi::Green) => None,
        Ok(CommitCi::Pending(names)) => Some(format!(
            "CI on {short} is still running: {}",
            names.join(", ")
        )),
        Ok(CommitCi::Failed(names)) => Some(format!("CI on {short} failed: {}", names.join(", "))),
        Ok(CommitCi::NoChecks) => Some(format!("there are no CI checks on {short}")),
        Ok(CommitCi::MissingRequired(name)) => {
            Some(format!("required check `{name}` did not pass on {short}"))
        }
        Err(e) => Some(format!("CI on {short} could not be read: {e:#}")),
    }
}

/// Pure promotion gate: on a landing branch (`main` in the primary checkout,
/// or `integration` in any checkout), no tracked modifications, HEAD equal to
/// that branch's `origin/` ref. Untracked files only warn. `--allow-dirty`
/// turns refusals into warnings; it never makes a worktree build promote
/// unless that worktree is on `integration`.
// trace:STORY-2737 | ai:claude
pub(crate) fn plan_promotion(
    state: &CheckoutState,
    no_promote: bool,
    allow_dirty: bool,
) -> PromotionPlan {
    plan_promotion_at(state, no_promote, allow_dirty, None)
}

/// [`plan_promotion`], where `green_commit` names a commit the caller has
/// verified green on `main`'s first-parent line (the scheduled promote and
/// the operator cron). On `main`, HEAD may then sit behind `origin/main` when
/// HEAD is exactly that commit and has nothing `origin/main` lacks, i.e. it
/// is an ancestor of `origin/main`. Every other rule is unchanged.
// trace:BUG-2687 | ai:claude
pub(crate) fn plan_promotion_at(
    state: &CheckoutState,
    no_promote: bool,
    allow_dirty: bool,
    green_commit: Option<&str>,
) -> PromotionPlan {
    if no_promote {
        return PromotionPlan::BuildOnly(BuildOnlyReason::NoPromote);
    }
    let on_integration = state.branch.as_deref() == Some(INTEGRATION_BRANCH);
    if state.is_linked_worktree && !on_integration {
        return PromotionPlan::BuildOnly(BuildOnlyReason::Worktree);
    }
    let upstream = landing_ref(state.branch.as_deref());
    let mut reasons = Vec::new();
    let mut warnings = Vec::new();
    match state.branch.as_deref() {
        Some("main") | Some(INTEGRATION_BRANCH) => {}
        Some(other) => reasons.push(format!(
            "on branch `{other}`, not `main` or `{INTEGRATION_BRANCH}`"
        )),
        None => reasons.push(format!(
            "HEAD is detached, not on `main` or `{INTEGRATION_BRANCH}`"
        )),
    }
    if !state.tracked_changes.is_empty() {
        let shown: Vec<&str> = state
            .tracked_changes
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        let more = state.tracked_changes.len().saturating_sub(shown.len());
        let tail = if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        };
        reasons.push(format!(
            "{} tracked file(s) have uncommitted changes: {}{tail}",
            state.tracked_changes.len(),
            shown.join(", ")
        ));
    }
    if !state.has_upstream {
        reasons.push(format!("there is no `{upstream}` to compare HEAD against"));
    } else if state.ahead > 0 && state.behind > 0 {
        reasons.push(format!(
            "HEAD has diverged from {upstream} ({} ahead, {} behind)",
            state.ahead, state.behind
        ));
    } else if state.behind > 0 {
        if let Some(green) = green_behind_ok(state, green_commit) {
            warnings.push(format!(
                "HEAD is {} commit(s) behind {upstream}; promoting the newest green commit {}",
                state.behind,
                &green[..green.len().min(12)]
            ));
        } else {
            reasons.push(format!(
                "HEAD is {} commit(s) behind {upstream}",
                state.behind
            ));
        }
    } else if state.ahead > 0 {
        reasons.push(format!(
            "HEAD is {} commit(s) ahead of {upstream} (unpushed work)",
            state.ahead
        ));
    }
    if state.untracked > 0 {
        warnings.push(format!(
            "{} untracked file(s) in the checkout (not blocking)",
            state.untracked
        ));
    }
    // A selected green commit is the only commit that may go live, whatever
    // HEAD's distance from origin/main; `--allow-dirty` does not override it.
    // trace:BUG-2687 | ai:claude
    if let Some(why) = green_head_mismatch(state, green_commit) {
        reasons.push(why);
        return PromotionPlan::Refuse { reasons };
    }
    if reasons.is_empty() {
        return PromotionPlan::Promote { warnings };
    }
    if allow_dirty {
        warnings.extend(
            reasons
                .into_iter()
                .map(|r| format!("--allow-dirty: promoting anyway, {r}")),
        );
        return PromotionPlan::Promote { warnings };
    }
    PromotionPlan::Refuse { reasons }
}

/// PURE: the green commit HEAD may promote from while behind `origin/main`:
/// only on `main` (never `integration`), only when HEAD is exactly
/// `green_commit` (full SHA, case-insensitive) and nothing in HEAD is missing
/// from `origin/main`.
// trace:BUG-2687 | ai:claude
fn green_behind_ok<'a>(state: &CheckoutState, green_commit: Option<&'a str>) -> Option<&'a str> {
    let green = green_commit.map(str::trim).filter(|g| !g.is_empty())?;
    let head = state.head.as_deref()?.trim();
    (state.branch.as_deref() == Some("main")
        && state.has_upstream
        && state.ahead == 0
        && crate::git_arg_guard::is_hex_sha(green)
        && green.len() == head.len()
        && head.eq_ignore_ascii_case(green))
    .then_some(green)
}

/// PURE: why HEAD may not be promoted as the selected green commit:
/// `None` when no commit was selected or HEAD is exactly it (full SHA,
/// case-insensitive).
// trace:BUG-2687 | ai:claude
pub(crate) fn green_head_mismatch(
    state: &CheckoutState,
    green_commit: Option<&str>,
) -> Option<String> {
    let green = green_commit?.trim();
    let head = state.head.as_deref().map(str::trim).unwrap_or_default();
    let matches = crate::git_arg_guard::is_hex_sha(green)
        && green.len() >= 40
        && green.len() == head.len()
        && head.eq_ignore_ascii_case(green);
    (!matches).then(|| {
        let head = if head.is_empty() { "unreadable" } else { head };
        format!(
            "HEAD is {head}, not the selected green commit {}; only that commit may be promoted",
            if green.is_empty() { "(empty)" } else { green }
        )
    })
}

/// PURE: the promotion plan of a provisional build: its fresh checkout must be
/// clean and exactly at the marker's full head SHA.
// trace:STORY-3148 | ai:claude
pub(crate) fn provisional_plan(
    state: &CheckoutState,
    marker: &crate::dev_provisional::ProvisionalMarker,
) -> PromotionPlan {
    let mut reasons = Vec::new();
    if !state.tracked_changes.is_empty() {
        reasons.push("the provisional checkout has uncommitted tracked changes".to_string());
    }
    let head = state.head.as_deref().unwrap_or_default().trim();
    let want = marker.head.trim();
    if want.len() < 40
        || !crate::git_arg_guard::is_hex_sha(want)
        || !head.eq_ignore_ascii_case(want)
    {
        reasons.push(format!(
            "HEAD is {}, not the provisional head {want}",
            if head.is_empty() { "unreadable" } else { head }
        ));
    }
    if reasons.is_empty() {
        PromotionPlan::Promote { warnings: vec![] }
    } else {
        PromotionPlan::Refuse { reasons }
    }
}

/// The CI gate of a live promotion under `[landing] promote_live_binary_from`:
/// `Ok(Ok(decision))` allows (the decision is `Some` under
/// `no-new-failures`, kept in the promotion record), `Ok(Err(why))` refuses.
/// A `no-new-failures` decision, allowed or refused, is also recorded as the
/// live dir's last decision for `aida dev status`.
// trace:STORY-2912 | ai:claude
type CiGate = std::result::Result<Option<crate::promotion_failures::Decision>, String>;

fn ci_gate(
    layout: &DevLayout,
    steps: &mut dyn BuildSteps,
    sha: Option<&str>,
    out: &mut dyn Write,
) -> Result<CiGate> {
    if steps.promote_from(&layout.repo)? != crate::landing_policy::PromoteFrom::NoNewFailures {
        return Ok(match steps.green_main_refusal(&layout.repo, sha)? {
            Some(why) => Err(why),
            None => Ok(None),
        });
    }
    let decision = steps.no_new_failures(layout, sha);
    if let Err(e) = crate::promotion_failures::record_last(&layout.live_dir, &decision) {
        writeln!(
            out,
            "warning: could not record the promotion decision: {e:#}"
        )?;
    }
    for line in decision.status_lines() {
        writeln!(out, "CI gate: {line}")?;
    }
    Ok(match decision.refusal() {
        Some(why) if decision.new_failures.is_empty() => return Err(PromotionRefused(why).into()),
        Some(why) => Err(why),
        None => Ok(Some(decision)),
    })
}

fn refusal_message(reasons: &[String]) -> String {
    let mut msg = String::from(
        "refusing to promote: the live binary is only built from a clean `main` or `integration` \
         that matches its `origin/` branch.\n",
    );
    for r in reasons {
        msg.push_str(&format!("  - {r}\n"));
    }
    msg.push_str(
        "Nothing was built and the live binaries are untouched.\n\
         HEAD is compared with your local `origin/` ref; this command does not fetch, \
         so run `git fetch` first if that ref may be stale.\n\
         Options: commit/push or sync with the `origin/` branch and retry; `aida dev build --no-promote` \
         to build and smoke-test only; or `aida dev build --allow-dirty` to promote anyway.",
    );
    msg
}

fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    // trace:BUG-1985 | ai:claude
    let out = aida_core::git_ops::host_git_command(repo)
        .args(args)
        // A hook-exported GIT_DIR would silently redirect `-C`.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn git_path(repo: &Path, arg: &str) -> Option<PathBuf> {
    let raw = PathBuf::from(git_out(repo, &["rev-parse", arg])?);
    let abs = if raw.is_absolute() {
        raw
    } else {
        repo.join(raw)
    };
    abs.canonicalize().ok()
}

/// Read the checkout state from git (local refs only; no fetch).
pub(crate) fn probe_checkout(repo: &Path) -> Result<CheckoutState> {
    let git_dir = git_path(repo, "--git-dir")
        .with_context(|| format!("{} is not a git checkout", repo.display()))?;
    let common_dir = git_path(repo, "--git-common-dir").unwrap_or_else(|| git_dir.clone());
    let branch =
        git_out(repo, &["symbolic-ref", "--short", "-q", "HEAD"]).filter(|b| !b.is_empty());
    let status = git_out(
        repo,
        &["status", "--porcelain=v1", "--untracked-files=normal"],
    )
    .context("`git status` failed")?;
    let mut tracked_changes = Vec::new();
    let mut untracked = 0;
    for line in status.lines().filter(|l| l.len() > 3) {
        if line.starts_with("??") {
            untracked += 1;
        } else if !line.starts_with("!!") {
            tracked_changes.push(line[3..].to_string());
        }
    }
    // trace:STORY-2737 | ai:claude
    let upstream = format!("refs/remotes/{}", landing_ref(branch.as_deref()));
    let has_upstream = git_out(repo, &["rev-parse", "--verify", "-q", &upstream]).is_some();
    let (mut ahead, mut behind) = (0, 0);
    if has_upstream {
        if let Some(counts) = git_out(
            repo,
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("HEAD...{upstream}"),
            ],
        ) {
            let mut it = counts.split_whitespace().map(|n| n.parse().unwrap_or(0));
            ahead = it.next().unwrap_or(0);
            behind = it.next().unwrap_or(0);
        }
    }
    Ok(CheckoutState {
        is_linked_worktree: git_dir != common_dir,
        branch,
        tracked_changes,
        untracked,
        has_upstream,
        ahead,
        behind,
        head: git_out(repo, &["rev-parse", "HEAD"]).filter(|h| !h.is_empty()),
    })
}

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

/// The checkout does not qualify (or stopped qualifying during the build),
/// so nothing was promoted. Typed so the scheduled promote can report it as
/// a refusal, not a failed build.
// trace:STORY-1689 | ai:claude
#[derive(Debug)]
pub(crate) struct PromotionRefused(pub String);

impl std::fmt::Display for PromotionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PromotionRefused {}

fn unreadable_promotion_policy(why: String) -> PromotionRefused {
    PromotionRefused(format!(
        "the project's landing policy cannot be read: {why}. The live binary stays where it is. \
         Use `aida dev build --no-promote` to build without promoting."
    ))
}

/// The side-effecting steps of the pipeline. [`RealSteps`] runs the real
/// toolchain; tests substitute fakes so no unit test runs a cargo build or
/// touches the host's live binaries or MCP servers.
pub(crate) trait BuildSteps {
    fn probe(&mut self, repo: &Path) -> Result<CheckoutState>;
    /// Why the live binary must not be promoted from `repo`'s HEAD on `main`
    /// under `[landing] promote_live_binary_from` (`None` = allowed).
    // trace:STORY-2897 | ai:claude
    fn green_main_refusal(
        &mut self,
        repo: &Path,
        sha: Option<&str>,
    ) -> Result<Option<String>, PromotionRefused> {
        green_main_refusal(repo, sha)
    }
    /// The landing policy whose warnings are shown before the build.
    // trace:TASK-4364 | ai:claude
    fn landing_policy(
        &mut self,
        repo: &Path,
    ) -> Result<crate::landing_policy::LandingPolicy, String> {
        crate::landing_policy::load_for_merge(repo)
    }
    /// `[landing] promote_live_binary_from` for `repo`.
    // trace:STORY-2897 | ai:claude
    fn promote_from(
        &mut self,
        repo: &Path,
    ) -> Result<crate::landing_policy::PromoteFrom, PromotionRefused> {
        crate::landing_policy::load_for_merge(repo)
            .map(|policy| policy.promote_from)
            .map_err(unreadable_promotion_policy)
    }
    /// Under `no-new-failures`: may `candidate` replace the live pair, whose
    /// `.promoted` record names the commit compared against?
    // trace:STORY-2912 | ai:claude
    fn no_new_failures(
        &mut self,
        layout: &DevLayout,
        candidate: Option<&str>,
    ) -> crate::promotion_failures::Decision {
        let promoted = read_promotion_meta(&layout.live_dir).map(|m| m.sha);
        crate::promotion_failures::decide_live(
            &layout.repo,
            &layout.target_dir.join("promotion-evidence"),
            candidate,
            promoted.as_deref(),
        )
    }
    /// Live-wave guard: refuse (or wait, with `after_wave`) when a live drain
    /// wave is pinned to `binary`, which this run would replace.
    fn guard(&mut self, repo: &Path, binary: &Path, after_wave: bool) -> Result<()>;
    /// Where `aida` on `$PATH` currently resolves to, if anywhere.
    fn path_aida(&mut self) -> Option<PathBuf>;
    /// `cargo clean --profile agent`.
    fn clean_full(&mut self, layout: &DevLayout) -> Result<()>;
    /// Incremental `--profile agent` workspace build.
    fn build(&mut self, layout: &DevLayout) -> Result<()>;
    /// Run `aida` (in `repo`); `Err` names what failed. When
    /// promoting these are the staged copies that will be renamed live.
    fn smoke(&mut self, repo: &Path, aida: &Path) -> Result<()>;
    fn smoke_companions(&mut self, _dir: &Path) -> Result<()> {
        Ok(())
    }
    /// The `sha ...` token of `aida --version` (may end in `+dirty`).
    // trace:STORY-1646 | ai:claude
    fn version_sha(&mut self, aida: &Path) -> Option<String>;
    /// Restart MCP servers still running a replaced binary.
    fn restart_mcp(&mut self, layout: &DevLayout) -> Result<()>;
    /// Restart enabled mail-wake services after replacing the live pair.
    // trace:BUG-2424 | ai:codex
    fn restart_mail_wake(&mut self, out: &mut dyn Write) -> Result<()>;
    /// After a promote, re-record an existing mail-retention activation for
    /// the new live build, only when a fresh scan shows every mail writer
    /// running it.
    // trace:BUG-2411 | ai:claude
    fn rerecord_retention(&mut self, layout: &DevLayout) -> RetentionRerecord;
    /// Ask before replacing existing files at the link location.
    fn confirm(&mut self, prompt: &str) -> bool;
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DevBuildOptions {
    pub clean: Option<DevCleanMode>,
    pub no_promote: bool,
    pub allow_dirty: bool,
    pub install_links: bool,
    pub yes: bool,
    pub after_wave: bool,
    pub autopromote_target: Option<String>,
    /// A commit the caller verified green on `main`'s first-parent line:
    /// HEAD may promote from it while behind `origin/main` (see
    /// [`plan_promotion_at`]). trace:BUG-2687 | ai:claude
    pub green_commit: Option<String>,
}

/// What re-recording the mail-retention activation after a promote did.
// trace:BUG-2411 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RetentionRerecord {
    /// No activation was ever recorded here (or there is no mail anchor), so
    /// there is nothing to carry over to the new build.
    NothingRecorded,
    /// The fresh scan passed and the activation now names the new build.
    Recorded,
    /// Not recorded; `why` says what the scan (or the step) found.
    NotRecorded { why: String },
}

/// The operator command that records the activation by hand.
// trace:BUG-2411 | ai:claude
pub(crate) const RETENTION_RECORD_COMMAND: &str = "aida mailbox retention activate";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildOutcome {
    Promoted,
    AlreadyPromoted,
    BuiltOnly(BuildOnlyReason),
}

/// Run build -> smoke -> (promote) for `layout`. A failure at any step before
/// the promote leaves the live directory untouched and returns `Err` naming
/// the step.
pub(crate) fn run_dev_build(
    layout: &DevLayout,
    opts: &DevBuildOptions,
    steps: &mut dyn BuildSteps,
    out: &mut dyn Write,
) -> Result<BuildOutcome> {
    run_dev_build_with(layout, opts, None, steps, out)
}

/// [`run_dev_build`]; with `provisional`, the checkout is a fresh detached
/// worktree of the marker's head, promoted without the landing-branch and CI
/// gates (it has not landed) and recorded with the marker.
// trace:STORY-3148 | ai:claude
pub(crate) fn run_dev_build_with(
    layout: &DevLayout,
    opts: &DevBuildOptions,
    provisional: Option<&crate::dev_provisional::ProvisionalMarker>,
    steps: &mut dyn BuildSteps,
    out: &mut dyn Write,
) -> Result<BuildOutcome> {
    let state = steps.probe(&layout.repo)?;
    // trace:BUG-2687 | ai:claude
    let green = opts.green_commit.as_deref();
    let plan_for = |state: &CheckoutState, no_promote: bool, allow_dirty: bool| match provisional {
        Some(marker) => provisional_plan(state, marker),
        None => plan_promotion_at(state, no_promote, allow_dirty, green),
    };
    let plan = plan_for(&state, opts.no_promote, opts.allow_dirty);
    match &plan {
        // trace:STORY-1689 | ai:claude
        PromotionPlan::Refuse { reasons } if provisional.is_some() => {
            return Err(PromotionRefused(format!(
                "refusing the provisional promote; the live binaries are untouched:\n  - {}",
                reasons.join("\n  - ")
            ))
            .into())
        }
        PromotionPlan::Refuse { reasons } => {
            return Err(PromotionRefused(refusal_message(reasons)).into())
        }
        PromotionPlan::Promote { warnings } => {
            for w in warnings {
                writeln!(out, "warning: {w}")?;
            }
            // Every live promotion (main or integration) answers to
            // `[landing] promote_live_binary_from`; checked now to fail fast,
            // and again for the staged SHA before the swap. trace:STORY-2897 | ai:claude
            match steps.landing_policy(&layout.repo) {
                Ok(policy) => {
                    for w in policy.warnings {
                        writeln!(out, "warning: {w}")?;
                    }
                }
                Err(why) if provisional.is_some() => writeln!(
                    out,
                    "warning: the project's landing policy cannot be read: {}",
                    why.replace(['\r', '\n'], " ")
                )?,
                Err(why) => return Err(unreadable_promotion_policy(why).into()),
            }
            if provisional.is_none() {
                if let Err(why) = ci_gate(layout, steps, state.head.as_deref(), out)? {
                    return Err(PromotionRefused(why).into());
                }
            }
        }
        PromotionPlan::BuildOnly(_) => {}
    }
    let promoting = matches!(plan, PromotionPlan::Promote { .. });
    steps.guard(&layout.repo, &layout.built("aida"), opts.after_wave)?;
    if promoting {
        steps.guard(&layout.repo, &layout.live("aida"), opts.after_wave)?;
    }

    // A PATH binary that still resolves into this target dir is the binary
    // every session runs: cargo overwrites it before any smoke test, and a
    // full clean would delete it outright.
    let mut candidates: Vec<PathBuf> = LIVE_BINARIES.iter().map(|n| layout.link(n)).collect();
    candidates.extend(steps.path_aida());
    let exposed = live_binaries_in_target(layout, &candidates);
    // A full clean also deletes the retired aida-server an old link names; a
    // plain build no longer writes that file. trace:STORY-3962 | ai:claude
    let server_note = live_binaries_in_target(layout, &[layout.link("aida-server")])
        .first()
        .filter(|_| opts.clean == Some(DevCleanMode::Full))
        .map(|(link, real)| {
            format!(
                "\n  {} -> {}\nAIDA no longer builds aida-server, and `--install-links` leaves \
                 this link alone; remove the link if nothing uses it any more.",
                link.display(),
                real.display()
            )
        });
    if let (true, Some(note)) = (exposed.is_empty(), &server_note) {
        bail!("refusing --clean=full: `cargo clean` would delete this link's file:{note} Nothing was changed.");
    }
    if !exposed.is_empty() {
        let list = exposed
            .iter()
            .map(|(link, real)| format!("  {} -> {}", link.display(), real.display()))
            .collect::<Vec<_>>()
            .join("\n");
        if opts.clean == Some(DevCleanMode::Full) {
            bail!(
                "refusing --clean=full: the binary on your PATH lives in this build's target dir, \
                 and `cargo clean` would delete it for every session until the build finishes \
                 (or for good if the build fails):\n{list}\n\
                 Run `aida dev build --install-links` first (from a clean `main` in the primary \
                 checkout) so the PATH points at the live directory, then retry. Nothing was changed.{}",
                server_note.unwrap_or_default()
            );
        }
        writeln!(
            out,
            "warning: the binary on your PATH lives in this build's target dir, so cargo replaces \
             it before the smoke test runs:\n{list}\n\
             Run `aida dev build --install-links` to point the PATH at the live directory instead."
        )?;
    }

    match opts.clean {
        Some(DevCleanMode::Incremental) => {
            let removed = clean_incremental(layout)?;
            writeln!(
                out,
                "--clean: {} {}",
                if removed {
                    "deleted"
                } else {
                    "nothing to delete at"
                },
                layout.incremental_dir().display()
            )?;
        }
        Some(DevCleanMode::Full) => {
            writeln!(out, "--clean=full: cargo clean --profile {PROFILE}")?;
            steps
                .clean_full(layout)
                .map_err(|e| anyhow!("`cargo clean --profile {PROFILE}` failed: {e:#}"))?;
        }
        None => {}
    }

    // The build stamps whatever HEAD is when cargo starts: re-check, right
    // before it, that HEAD is still the selected green commit.
    // trace:BUG-2687 | ai:claude
    if promoting {
        let moved = match green {
            Some(_) => green_head_mismatch(&steps.probe(&layout.repo)?, green),
            None => None,
        };
        if let Some(why) = moved {
            return Err(PromotionRefused(format!(
                "the checkout moved before the build started, so nothing was built or \
                 promoted: {why}"
            ))
            .into());
        }
    }
    steps.build(layout).map_err(|e| {
        anyhow!("build failed: {e:#}\nThe live binaries were not touched.\nHint: {CLEAN_HINT}")
    })?;
    for name in LIVE_BINARIES {
        let built = layout.built(name);
        if !built.is_file() {
            bail!(
                "build finished but {} is missing.\nThe live binaries were not touched.\nHint: {CLEAN_HINT}",
                built.display()
            );
        }
    }
    let smoke_failed = |e: anyhow::Error| {
        anyhow!(
            "smoke test of the new build failed: {e:#}\nThe live binaries were not touched.\nHint: {CLEAN_HINT}"
        )
    };

    let outcome = match plan {
        PromotionPlan::BuildOnly(reason) => {
            steps
                .smoke(&layout.repo, &layout.built("aida"))
                .map_err(smoke_failed)?;
            steps
                .smoke_companions(&layout.target_dir.join(PROFILE))
                .map_err(smoke_failed)?;
            writeln!(out, "Smoke test passed: {}", layout.built("aida").display())?;
            match reason {
                BuildOnlyReason::Worktree => writeln!(
                    out,
                    "Not promoted: this worktree is not on `integration`, and only `integration` \
                     worktree builds replace the live binary.\n\
                     Try this build in your shell: cd {} && aida dev activate auto\n\
                     Or run it directly: {}",
                    layout.repo.display(),
                    layout.built("aida").display()
                )?,
                BuildOnlyReason::NoPromote => writeln!(
                    out,
                    "Not promoted (--no-promote). The build is at {}",
                    layout.built("aida").display()
                )?,
            }
            BuildOutcome::BuiltOnly(reason)
        }
        PromotionPlan::Promote { .. } => {
            // Everything from staging to the final rename happens under the
            // live-dir lock, and the smoke test runs against the staged
            // copies, so the generation that goes live is exactly the one that
            // was tested even if another build rewrites target/ meanwhile.
            // trace:BUG-2628 | ai:codex
            let wait = if opts.autopromote_target.is_some() {
                Duration::from_secs(30)
            } else {
                LIVE_LOCK_WAIT
            };
            let (lock, contended) = acquire_live_lock(layout, wait)?;
            let Some(lock) = lock else {
                let why = live_lock_busy(layout);
                if opts.autopromote_target.is_some() {
                    return Err(PromotionRefused(why).into());
                }
                bail!("{why}");
            };
            for note in recover_live_dir(layout)? {
                writeln!(out, "note: {note}")?;
            }
            if let Some(target) = opts.autopromote_target.as_deref().filter(|_| contended) {
                if read_promotion_meta(&layout.live_dir).is_some_and(|meta| meta.sha == target) {
                    writeln!(out, "{target} already promoted by a concurrent build")?;
                    return Ok(BuildOutcome::AlreadyPromoted);
                }
                return Err(PromotionRefused(format!(
                    "live update finished without promoting {target}; the next tick will retry"
                ))
                .into());
            }
            let incoming = stage_incoming(layout)?;
            let smoked = steps
                .smoke(&layout.repo, &incoming.join("aida"))
                .and_then(|_| steps.smoke_companions(&incoming));
            if let Err(e) = smoked {
                let _ = std::fs::remove_dir_all(&incoming);
                return Err(smoke_failed(e));
            }
            writeln!(
                out,
                "Smoke test passed: {}",
                incoming.join("aida").display()
            )?;
            // The build and smoke test can take minutes; re-check that the
            // checkout still qualifies before replacing the live pair.
            let state = steps.probe(&layout.repo)?;
            // Anything but `Promote` refuses: a linked worktree that left
            // `integration` during the build plans `BuildOnly`, not `Refuse`.
            // trace:STORY-2737 | ai:claude
            let recheck = match plan_for(&state, false, opts.allow_dirty) {
                PromotionPlan::Promote { .. } => None,
                PromotionPlan::Refuse { reasons } => Some(reasons),
                PromotionPlan::BuildOnly(_) => Some(vec![format!(
                    "this linked worktree is no longer on `{INTEGRATION_BRANCH}`; \
                     worktree builds promote only from `{INTEGRATION_BRANCH}`"
                )]),
            };
            if let Some(reasons) = recheck {
                let _ = std::fs::remove_dir_all(&incoming);
                // trace:STORY-1689 | ai:claude
                return Err(PromotionRefused(format!(
                    "the checkout changed during the build, so the new build was not promoted.\n{}",
                    refusal_message(&reasons)
                ))
                .into());
            }
            // trace:STORY-1646 | ai:claude
            let head = state.head.clone().unwrap_or_default();
            // The staged build must be the selected green commit itself, not
            // merely whatever HEAD became. trace:BUG-2687 | ai:claude
            let expected = match (provisional, green) {
                // trace:STORY-3148 | ai:claude
                (Some(m), _) => m.head.trim().to_ascii_lowercase(),
                (None, Some(g)) => g.trim().to_ascii_lowercase(),
                (None, None) => head.clone(),
            };
            if !opts.allow_dirty {
                let staged = steps.version_sha(&incoming.join("aida"));
                if let Err(why) = check_staged_sha(staged.as_deref(), &expected) {
                    let _ = std::fs::remove_dir_all(&incoming);
                    bail!(
                        "the staged build does not match HEAD, so it was not promoted: {why}.\n\
                         The live binaries were not touched. Re-run `aida dev build` (or pass \
                         --allow-dirty to promote it anyway)."
                    );
                }
            }
            // Under a CI-checked policy the staged binary itself must be
            // the clean build of the commit whose CI is checked,
            // `--allow-dirty` or not. trace:STORY-2897 | ai:claude
            // trace:STORY-2912 | ai:claude
            let policy = if provisional.is_some() {
                crate::landing_policy::PromoteFrom::CleanMain
            } else {
                steps.promote_from(&layout.repo).inspect_err(|_| {
                    let _ = std::fs::remove_dir_all(&incoming);
                })?
            };
            // A provisional build must be the clean build of its head too.
            // trace:STORY-3148 | ai:claude
            if policy != crate::landing_policy::PromoteFrom::CleanMain || provisional.is_some() {
                let staged = steps.version_sha(&incoming.join("aida"));
                if let Some(why) = green_main_staged_refusal(staged.as_deref(), &expected) {
                    let _ = std::fs::remove_dir_all(&incoming);
                    let rule = match provisional {
                        Some(_) => "a provisional promote needs the clean build of its head".into(),
                        None => format!(
                            "`--allow-dirty` does not override effective `[landing] \
                             promote_live_binary_from = {}`",
                            aida_core::toml_quote::toml_string(policy.as_str())
                        ),
                    };
                    return Err(PromotionRefused(format!(
                        "{why}; the live binaries were not touched ({rule})"
                    ))
                    .into());
                }
            }
            // The CI decision is pinned to the exact commit being promoted
            // and re-read at the swap: main can move, or its CI change,
            // while the build runs. trace:STORY-2897 | ai:claude
            // A provisional head has not landed: no CI result gates it.
            // trace:STORY-3148 | ai:claude
            let gate = match provisional {
                Some(_) => Ok(Ok(None)),
                None => ci_gate(layout, steps, Some(&head), out),
            };
            let ci_comparison = match gate {
                Ok(Ok(decision)) => decision,
                Ok(Err(why)) => {
                    let _ = std::fs::remove_dir_all(&incoming);
                    let state = if policy == crate::landing_policy::PromoteFrom::NoNewFailures {
                        "has failures the promoted commit does not have"
                    } else {
                        "is not green"
                    };
                    return Err(PromotionRefused(format!(
                        "CI on the commit being promoted {state}, so the new build was not \
                         promoted; the live binaries were not touched.\n{why}"
                    ))
                    .into());
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&incoming);
                    return Err(e);
                }
            };
            let meta = PromotionMeta {
                sha: head,
                allow_dirty: opts.allow_dirty
                    && matches!(
                        plan_promotion_at(&state, false, false, green),
                        PromotionPlan::Refuse { .. }
                    ),
                promoted_at: chrono::Utc::now().to_rfc3339(),
                // trace:STORY-1689 | ai:claude
                repo: Some(canonical_or_self(&layout.repo).display().to_string()),
                // trace:STORY-2912 | ai:claude
                ci_comparison,
                // trace:STORY-3148 | ai:claude
                provisional: provisional.cloned(),
            };
            commit_staged(layout, &meta)?;
            drop(lock);
            writeln!(
                out,
                "Promoted to {} (previous build kept in {}; `aida dev rollback` restores it)",
                layout.live_dir.display(),
                layout.prev_dir().display()
            )?;
            // trace:BUG-2654 | ai:codex
            for warning in crate::stale_binary::warnings(&layout.live("aida")) {
                writeln!(out, "warning: {warning}")?;
            }
            if let Err(e) = steps.restart_mcp(layout) {
                writeln!(
                    out,
                    "warning: could not restart stale MCP servers ({e:#}); they respawn on their next \
                     request, or restart your MCP client"
                )?;
            }
            restart_mail_wake_report(steps, out)?;
            // Ruling C: carry the retention activation over to the new build
            // only when a fresh scan admits it; otherwise name the command.
            // trace:BUG-2411 | ai:claude
            match steps.rerecord_retention(layout) {
                RetentionRerecord::NothingRecorded => {}
                RetentionRerecord::Recorded => writeln!(
                    out,
                    "Mail retention activation re-recorded for the new build: every running \
                     mail writer runs it."
                )?,
                RetentionRerecord::NotRecorded { why } => writeln!(
                    out,
                    "note: mail retention activation was not re-recorded for the new build: {why}.\n\
                     Until it is, ending a session whose mailbox holds mail is refused. Once every \
                     mail writer runs the new build, an operator runs `{RETENTION_RECORD_COMMAND}` \
                     (`{}` lists the writers still on another build).",
                    aida_core::mailbox_lifecycle::ACTIVATION_COMMAND
                )?,
            }
            BuildOutcome::Promoted
        }
        PromotionPlan::Refuse { .. } => unreachable!("refusal returned above"),
    };

    if opts.install_links {
        // trace:STORY-1646 | ai:claude
        install_links(layout, opts.yes, steps, out).map_err(|e| {
            if outcome == BuildOutcome::Promoted {
                anyhow!(
                    "{e:#}\nThe build WAS promoted to {}; only the PATH links were left alone. \
                     Run `aida dev build --install-links --yes` to replace them.",
                    layout.live_dir.display()
                )
            } else {
                e
            }
        })?;
    }
    Ok(outcome)
}

/// The `candidates` (PATH entries) that resolve to a file inside
/// `layout.target_dir`, as `(candidate, resolved)` pairs.
pub(crate) fn live_binaries_in_target(
    layout: &DevLayout,
    candidates: &[PathBuf],
) -> Vec<(PathBuf, PathBuf)> {
    let target = layout
        .target_dir
        .canonicalize()
        .unwrap_or_else(|_| layout.target_dir.clone());
    let mut found: Vec<(PathBuf, PathBuf)> = Vec::new();
    for cand in candidates {
        let Ok(real) = cand.canonicalize() else {
            continue;
        };
        if real.starts_with(&target) && !found.iter().any(|(_, r)| *r == real) {
            found.push((cand.clone(), real));
        }
    }
    found
}

/// `--clean`: delete `target/agent/incremental` only. Returns whether it existed.
pub(crate) fn clean_incremental(layout: &DevLayout) -> Result<bool> {
    let dir = layout.incremental_dir();
    if !dir.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))?;
    Ok(true)
}

/// Supply HEAD as a Cargo fingerprint input, independently of cached Git
/// metadata watches. Keep it stable for warm builds of the same revision.
/// Both build scripts watch this value but obtain their actual stamp from Git.
// trace:BUG-2499 | ai:codex
pub(crate) fn dev_build_command(layout: &DevLayout) -> Command {
    let head = git_out(&layout.repo, &["rev-parse", "--verify", "HEAD"])
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&layout.repo)
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_INCREMENTAL", "1")
        .env("AIDA_DEV_BUILD_HEAD", head)
        .args(["build", "--workspace", "--profile", PROFILE])
        .arg("--target-dir")
        .arg(&layout.target_dir);
    cmd
}

/// The `cargo clean --profile agent` command `--clean=full` runs, scoped to
/// `layout`'s manifest and target dir.
pub(crate) fn full_clean_command(layout: &DevLayout) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&layout.repo)
        .arg("clean")
        .arg("--profile")
        .arg(PROFILE)
        .arg("--manifest-path")
        .arg(layout.repo.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&layout.target_dir);
    cmd
}

// trace:BUG-2135 | ai:antigravity
/// Check if any running `sccache` process has a missing `TMPDIR` and whether
/// an sccache server process is currently alive.
/// Returns `(is_running, missing_tmpdir)`.
pub(crate) fn sccache_server_status() -> (bool, Option<PathBuf>) {
    let proc_dir = std::env::var_os("AIDA_SCCACHE_PROC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc"));
    let pids = std::env::var("AIDA_SCCACHE_PIDS").ok();
    sccache_server_status_in(&proc_dir, pids.as_deref())
}

pub(crate) fn sccache_missing_tmpdir() -> Option<PathBuf> {
    sccache_server_status().1
}

pub(crate) fn sccache_server_status_in(
    proc_dir: &Path,
    pids_env: Option<&str>,
) -> (bool, Option<PathBuf>) {
    if !proc_dir.is_dir() {
        return (false, None);
    }
    let pids: Vec<String> = if let Some(env) = pids_env {
        env.split_whitespace().map(|s| s.to_string()).collect()
    } else {
        let Ok(read_dir) = std::fs::read_dir(proc_dir) else {
            return (false, None);
        };
        read_dir
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.chars().all(|c| c.is_ascii_digit()))
            .collect()
    };

    let mut is_running = false;
    let mut missing_tmpdir = None;

    for pid in pids {
        let pid_dir = proc_dir.join(&pid);
        let comm_path = pid_dir.join("comm");
        if comm_path.is_file() {
            if let Ok(comm) = std::fs::read_to_string(&comm_path) {
                if comm.trim() != "sccache" {
                    continue;
                }
            }
        }
        is_running = true;
        let env_path = pid_dir.join("environ");
        let Ok(raw) = std::fs::read(&env_path) else {
            continue;
        };
        for entry in raw.split(|&b| b == 0) {
            if let Ok(s) = std::str::from_utf8(entry) {
                if let Some(val) = s.strip_prefix("TMPDIR=") {
                    if !val.is_empty() {
                        let path = PathBuf::from(val);
                        if !path.is_dir() {
                            missing_tmpdir = Some(path);
                        }
                    }
                }
            }
        }
    }
    (is_running, missing_tmpdir)
}

pub(crate) fn sccache_missing_tmpdir_in(
    proc_dir: &Path,
    pids_env: Option<&str>,
) -> Option<PathBuf> {
    sccache_server_status_in(proc_dir, pids_env).1
}

// Stream diagnostics without retaining an entire build log. Keep an overlap so
// error markers split between reads still count. Cargo emits these on stderr.
// trace:TASK-2790 | ai:codex
fn stream_cargo_diagnostics(mut input: impl Read, mut output: impl Write) -> std::io::Result<bool> {
    let mut chunk = [0_u8; 8192];
    let mut tail = Vec::new();
    let mut fetch_error = false;
    loop {
        let count = input.read(&mut chunk)?;
        if count == 0 {
            return Ok(fetch_error);
        }
        // Keep draining even when the caller's output sink has gone away.
        let _ = output.write_all(&chunk[..count]);
        let _ = output.flush();
        tail.extend(chunk[..count].iter().map(u8::to_ascii_lowercase));
        fetch_error |= [
            "read-only file system",
            "failed to download",
            "failed to update registry",
        ]
        .iter()
        .any(|marker| {
            tail.windows(marker.len())
                .any(|part| part == marker.as_bytes())
        });
        if tail.len() > 64 {
            tail.drain(..tail.len() - 64);
        }
    }
}

/// Piping stderr hides the terminal from cargo, so it would drop colour and
/// the progress bar. When our own stderr is a terminal, tell cargo children to
/// keep both, unless the caller (or the environment) already chose a value.
/// Cargo's progress `auto` still checks its own stderr, which is our pipe, so
/// the bar needs `always`; cargo rejects `always` without a width, so the
/// progress keys are set only when the terminal width is known.
// trace:TASK-2802 | ai:claude
fn inherit_cargo_tty_env(cmd: &mut Command, parent_tty_width: Option<Option<u16>>) {
    let Some(width) = parent_tty_width else {
        return;
    };
    let width = width.map(|cols| cols.to_string());
    let mut vars = vec![("CARGO_TERM_COLOR", "always")];
    if let Some(width) = width.as_deref() {
        vars.push(("CARGO_TERM_PROGRESS_WHEN", "always"));
        vars.push(("CARGO_TERM_PROGRESS_WIDTH", width));
    }
    for (key, value) in vars {
        let set_on_cmd = cmd.get_envs().any(|(k, _)| k == key);
        if !set_on_cmd && std::env::var_os(key).is_none() {
            cmd.env(key, value);
        }
    }
}

/// The RUSTC_WRAPPER a spawned `cmd` sees: its explicit override when set
/// (a removed override counts as unset), else the inherited process value.
/// trace:TASK-1954 | ai:claude  trace:TASK-1771 | ai:claude
fn rustc_wrapper_for(cmd: &Command) -> Option<String> {
    for (key, value) in cmd.get_envs() {
        if key == "RUSTC_WRAPPER" {
            return value.map(|v| v.to_string_lossy().into_owned());
        }
    }
    std::env::var("RUSTC_WRAPPER").ok()
}

fn run_checked(cmd: &mut Command, what: &str) -> Result<()> {
    use std::io::IsTerminal;
    let tty_width = std::io::stderr()
        .is_terminal()
        .then(|| crossterm::terminal::size().ok().map(|(cols, _)| cols));
    inherit_cargo_tty_env(cmd, tty_width);
    run_checked_in(
        cmd,
        what,
        crate::session::cargo_home_dir(),
        sccache_missing_tmpdir,
    )
}

/// `run_checked` with its host probes injected, so the failure branches can
/// be exercised without a real cargo home or sccache server.
// trace:TASK-2802 | ai:claude
fn run_checked_in(
    cmd: &mut Command,
    what: &str,
    cargo_home: Option<PathBuf>,
    sccache_missing: impl FnOnce() -> Option<PathBuf>,
) -> Result<()> {
    let mut child = cmd
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run {what}"))?;
    let stderr = child.stderr.take().expect("piped stderr");
    let diagnostics =
        std::thread::spawn(move || stream_cargo_diagnostics(stderr, std::io::stderr()));
    // Wait for the child's exit, then for EOF on its stderr. EOF arrives only
    // once every holder of the pipe's write end has closed it, so a grandchild
    // that inherits stderr and outlives the child (a daemon cargo spawns, say)
    // keeps this join blocked until it exits. Long-lived helpers must be
    // started with their stdio detached (an sccache server, say).
    // trace:TASK-2802 | ai:claude
    let status = child.wait();
    let fetch_error = diagnostics
        .join()
        .map_err(|_| anyhow!("diagnostic reader panicked"))??;
    let status = status.with_context(|| format!("could not wait for {what}"))?;
    if !status.success() {
        // The child's own RUSTC_WRAPPER override (the build sets it to "" to
        // opt out of sccache) wins over this process's environment, so the
        // sccache hint never prints for a build that did not use sccache.
        // trace:TASK-1954 | ai:claude  trace:TASK-1771 | ai:claude
        let wrapper = rustc_wrapper_for(cmd);
        let sccache_active = match wrapper {
            Some(ref w) => {
                let trimmed = w.trim();
                !trimmed.is_empty() && trimmed.contains("sccache")
            }
            None => true,
        };
        if sccache_active {
            if let Some(missing) = sccache_missing() {
                bail!(
                    "{what} exited with {status}\n\
                     sccache: error: sccache server temp directory ({}) is missing.\n\
                     hint: restart sccache with: sccache --stop-server; TMPDIR=/tmp sccache --start-server",
                    missing.display()
                );
            }
        }
        // A read-only home alone does not explain ordinary compile/test failures.
        // trace:TASK-2790 | ai:codex
        if fetch_error {
            if let Some(note) = cargo_home
                .as_deref()
                .and_then(crate::session::cargo_home_read_only_note)
            {
                bail!("{what} exited with {status}\nCARGO_HOME is read-only here; {note}");
            }
        }
        bail!("{what} exited with {status}");
    }
    Ok(())
}

/// Hard-link `from` to `to` (cheap, same inode), falling back to a copy.
fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    if std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)
        .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    Ok(())
}

fn fresh_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir).with_context(|| format!("clearing {}", dir.display()))?;
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Exclusive lock on `<live>/.lock`, held across staging, the smoke test,
/// prev rotation and the final renames (and across a rollback). A second
/// promote or rollback refuses instead of interleaving with this one.
pub(crate) fn lock_live_dir(layout: &DevLayout) -> Result<std::fs::File> {
    acquire_live_lock(layout, LIVE_LOCK_WAIT)?
        .0
        .with_context(|| live_lock_busy(layout))
}

const LIVE_LOCK_WAIT: Duration = Duration::from_millis(500);

fn live_lock_busy(layout: &DevLayout) -> String {
    format!(
        "another `aida dev build` or `aida dev rollback` is updating {} right now; \
         retry when it finishes. Nothing was changed.",
        layout.live_dir.display()
    )
}

fn acquire_live_lock(layout: &DevLayout, wait: Duration) -> Result<(Option<std::fs::File>, bool)> {
    use fs2::FileExt;
    let live = &layout.live_dir;
    std::fs::create_dir_all(live).with_context(|| format!("creating {}", live.display()))?;
    let path = live.join(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // trace:STORY-1646 | ai:claude
    // Retry briefly: a child forked by this process (any thread) shares the
    // lock's file description until it execs, which reads as "held" for a
    // few microseconds even though no other promote is running.
    let deadline = Instant::now() + wait;
    let mut contended = false;
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok((Some(file), contended)),
            Err(e) if e.kind() == fs2::lock_contended_error().kind() => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok((None, true));
                }
                contended = true;
                std::thread::sleep(remaining.min(Duration::from_millis(20)));
            }
            Err(e) => return Err(e).with_context(|| format!("locking {}", path.display())),
        }
    }
}

/// Finish or undo whatever an interrupted promote or rollback left behind.
/// Must run under [`lock_live_dir`]. Returns a note per repair made.
///
/// Repaired: a promote that died between moving `prev/` aside and moving
/// the new `prev/` in (the old `prev/` is restored); a rollback that died
/// mid-swap (the parked live binary is moved into `prev/`); leftover staging
/// dirs. Not repairable here: a crash between the two per-binary renames
/// leaves a mixed live pair (new `aida`, old `aida-porcelain` or the reverse);
/// re-run `aida dev build` to fix that. A rollback that crashes between its
/// two binary swaps leaves a mixed pair the same way, and its `.promoted`
/// records follow `aida`. Running `aida dev rollback` again only swaps that
/// mixed pair with the equally mixed `prev/`; `aida dev build` is the fix.
/// If an old-format rollback crashed after the first binary swap while live had no
/// record, there is no `.rollback/.promoted`, so prev's record stays beside
/// the wrong pair.
pub(crate) fn recover_live_dir(layout: &DevLayout) -> Result<Vec<String>> {
    recover_live_dir_with_steps(layout, &mut |_| Ok(()))
}

/// [`recover_live_dir`] with a crash-injection hook: `step` is called with a
/// name after each durable normalization move (`"marker"`, `"parked_prev"`,
/// `"parked_live"`), and an `Err` from it aborts recovery right there, as a
/// crash would. Tests use it to prove a second recovery converges.
// trace:TASK-1364 | ai:claude
pub(crate) fn recover_live_dir_with_steps(
    layout: &DevLayout,
    step: &mut dyn FnMut(&'static str) -> Result<()>,
) -> Result<Vec<String>> {
    let live = &layout.live_dir;
    let mut notes = Vec::new();
    finish_generation_swap(layout)?;
    let prev_old = live.join(".prev-old");
    if prev_old.exists() {
        if layout.prev_dir().exists() {
            std::fs::remove_dir_all(&prev_old)?;
        } else {
            std::fs::rename(&prev_old, layout.prev_dir())?;
            notes.push(format!(
                "restored {} after an interrupted promote",
                layout.prev_dir().display()
            ));
        }
    }
    let swap = live.join(".rollback");
    if swap.exists() {
        // trace:STORY-1646 | ai:claude
        // trace:BUG-1959 | ai:claude
        // trace:BUG-1999 | ai:antigravity
        // In STORY-1646 an older binary parked the live record directly at
        // `.rollback/.promoted` without writing `.swapping` or parking prev's
        // record. Normalize it into the current layout: write the marker, park
        // prev's record when live has none, and move `.rollback/.promoted` last.
        // The load-bearing order is only that the marker exists before
        // `.rollback/.promoted` moves; parking prev's record may come before
        // or after the marker. trace:TASK-1366 | ai:claude
        let old_promoted = swap.join(PROMOTED_FILE);
        let had_old_promoted = old_promoted.is_file();
        if had_old_promoted {
            std::fs::File::create(swap.join(ROLLBACK_MARKER))?;
            step("marker")?;
            if !layout.live_dir.join(PROMOTED_FILE).exists() {
                move_record(
                    &layout.prev_dir().join(PROMOTED_FILE),
                    &swap.join(PARKED_PREV_RECORD),
                )?;
                step("parked_prev")?;
            }
            move_record(&old_promoted, &swap.join(PARKED_LIVE_RECORD))?;
            step("parked_live")?;
        }
        // A binary counts as swapped once its prev slot has moved live, or,
        // after parking finished, once its parked copy has moved on into
        // `prev/`. The `.swapping` marker notes that parking completed before
        // any binary swaps began (or was normalized from an older format above).
        // Both `.promoted` records were parked before the marker, so settling
        // them (forward when swapped, back otherwise) only ever moves files
        // out of `.rollback/` and is a no-op once done.
        let marked = swap.join(ROLLBACK_MARKER).exists();
        let swapped = !layout.prev("aida").exists() || (marked && !swap.join("aida").is_file());
        settle_records(layout, &swap, swapped, &mut |_| Ok(()))?;
        // A legacy pair parks its retired aida-server too; never lose it.
        // trace:STORY-3962 | ai:claude
        for name in LIVE_BINARIES.into_iter().chain(["aida-server"]) {
            let parked = swap.join(name);
            if parked.is_file() && !layout.prev(name).exists() {
                std::fs::create_dir_all(layout.prev_dir())?;
                std::fs::rename(&parked, layout.prev(name))?;
                notes.push(format!(
                    "finished an interrupted rollback of {}",
                    layout.live(name).display()
                ));
            }
        }
        // Marker first: a partly deleted `.rollback/` must never look like
        // "parking finished, binaries gone".
        let marker = swap.join(ROLLBACK_MARKER);
        if marker.exists() {
            std::fs::remove_file(&marker)?;
        }
        std::fs::remove_dir_all(&swap)?;
    }
    for leftover in [".prev-new", ".incoming"] {
        let dir = live.join(leftover);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
    }
    Ok(notes)
}

/// Copy the built pair into `<live>/.incoming` (same filesystem as the live
/// pair, so the final rename is atomic) and return that dir. Run under
/// [`lock_live_dir`].
pub(crate) fn stage_incoming(layout: &DevLayout) -> Result<PathBuf> {
    let incoming = layout.live_dir.join(".incoming");
    fresh_dir(&incoming)?;
    for name in LIVE_BINARIES {
        std::fs::copy(layout.built(name), incoming.join(name)).with_context(|| {
            format!(
                "staging {} into {}",
                layout.built(name).display(),
                incoming.display()
            )
        })?;
    }
    std::os::unix::fs::symlink("aida-porcelain", incoming.join("aida-flow"))?;
    std::fs::write(
        incoming.join(INVENTORY),
        serde_json::to_vec(GENERATION_NAMES)?,
    )?;
    Ok(incoming)
}

// trace:STORY-2704 | ai:codex
const INVENTORY: &str = ".inventory.json";
const GENERATION_NAMES: &[&str] = &["aida", "aida-porcelain", "aida-flow", "aida-tui"];

fn generation_inventory(dir: &Path) -> Result<Vec<String>> {
    let path = dir.join(INVENTORY);
    if path.exists() {
        let mut names: Vec<String> = serde_json::from_slice(&std::fs::read(path)?)?;
        // Keep the legacy companion for rollback and recovery of pre-porcelain pairs.
        // trace:STORY-3962 | ai:codex
        if names.iter().any(|n| n == "aida-porcelain") {
            names.retain(|name| name != "aida-server");
        }
        anyhow::ensure!(
            names
                .iter()
                .all(|n| n == "aida-server" || GENERATION_NAMES.contains(&n.as_str())),
            "invalid generation inventory"
        );
        anyhow::ensure!(
            names.iter().all(|n| dir.join(n).symlink_metadata().is_ok()),
            "generation inventory member missing"
        );
        return Ok(names);
    }
    // Legacy generations predate the inventory. Capture their actual members,
    // including lexical aliases, rather than borrowing the current binary set.
    let legacy = (!dir.join("aida-porcelain").exists()).then_some(&"aida-server");
    Ok(GENERATION_NAMES
        .iter()
        .chain(legacy)
        .filter(|n| dir.join(n).symlink_metadata().is_ok())
        .map(|n| (*n).to_string())
        .collect())
}

fn copy_member(from: &Path, to: &Path) -> Result<()> {
    if let Ok(target) = std::fs::read_link(from) {
        std::os::unix::fs::symlink(target, to)?;
    } else {
        link_or_copy(from, to)?;
    }
    Ok(())
}

/// A durable pair of complete generation snapshots makes recovery replayable,
/// including removals and aliases. Sources remain until every destination settles.
fn finish_generation_swap(layout: &DevLayout) -> Result<()> {
    let swap = layout.live_dir.join(".generation-swap");
    if !swap.exists() {
        return Ok(());
    }
    if swap.join("ready").exists() {
        for (source, destination) in [
            (swap.join("prev"), layout.live_dir.clone()),
            (swap.join("live"), layout.prev_dir()),
        ] {
            std::fs::create_dir_all(&destination)?;
            let names = generation_inventory(&source)?;
            let legacy = names
                .iter()
                .any(|n| n == "aida-server")
                .then_some("aida-server");
            for name in GENERATION_NAMES
                .iter()
                .copied()
                .chain(legacy)
                .chain([PROMOTED_FILE, INVENTORY])
            {
                let to = destination.join(name);
                if source.join(name).symlink_metadata().is_ok() {
                    let tmp = destination.join(format!(".restore-{name}"));
                    let _ = std::fs::remove_file(&tmp);
                    copy_member(&source.join(name), &tmp)?;
                    std::fs::rename(tmp, to)?;
                } else if to.symlink_metadata().is_ok() {
                    std::fs::remove_file(to)?;
                }
            }
            anyhow::ensure!(
                names
                    .iter()
                    .all(|n| destination.join(n).symlink_metadata().is_ok()),
                "incomplete generation restore"
            );
        }
    }
    // Remove the replay marker before deleting either immutable snapshot.
    let ready = swap.join("ready");
    if ready.exists() {
        std::fs::remove_file(ready)?;
    }
    std::fs::remove_dir_all(swap)?;
    Ok(())
}

fn snapshot_generation(source: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    let names = generation_inventory(source)?;
    for name in names.iter().map(String::as_str).chain([PROMOTED_FILE]) {
        if source.join(name).symlink_metadata().is_ok() {
            copy_member(&source.join(name), &destination.join(name))?;
        }
    }
    std::fs::write(destination.join(INVENTORY), serde_json::to_vec(&names)?)?;
    Ok(())
}

/// Marker `rollback` writes into `.rollback/` once the live pair and both
/// records are parked, before the first binary swap.
// trace:BUG-1959 | ai:claude
pub(crate) const ROLLBACK_MARKER: &str = ".swapping";

/// Where `rollback` parks the live pair's and `prev/`'s `.promoted` records
/// inside `.rollback/` before the marker goes down.
// trace:BUG-1959 | ai:claude
pub(crate) const PARKED_LIVE_RECORD: &str = "live.promoted";
// trace:BUG-1959 | ai:claude
pub(crate) const PARKED_PREV_RECORD: &str = "prev.promoted";

/// Name of the promotion record kept beside each live pair (and in `prev/`).
// trace:STORY-1646 | ai:claude
pub(crate) const PROMOTED_FILE: &str = ".promoted";

/// What `commit_staged` records about a promotion. The banner's `+dirty`
/// stamp describes tracked changes at build time. This record tells
/// `aida dev status` whether the promotion used a gate override.
// trace:TASK-3898 | ai:codex
// trace:STORY-1646 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PromotionMeta {
    /// `git rev-parse HEAD` at promotion.
    pub sha: String,
    /// `--allow-dirty` overrode a gate refusal for this promotion.
    pub allow_dirty: bool,
    /// RFC 3339 promotion time.
    pub promoted_at: String,
    /// The canonical checkout this pair was built from. A scheduled
    /// `--if-main-green` run acts only from this checkout. Absent in a
    /// record written before STORY-1689.
    // trace:STORY-1689 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The `no-new-failures` comparison that allowed this promotion (absent
    /// under other policies and in older records).
    // trace:STORY-2912 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_comparison: Option<crate::promotion_failures::Decision>,
    /// Set by `aida dev provisional`: this pair runs an unlanded head. It
    /// moves with the pair, so a rollback takes it off live.
    // trace:STORY-3148 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional: Option<crate::dev_provisional::ProvisionalMarker>,
}

/// Read a `.promoted` record from `dir` (the live dir or `prev/`).
// trace:STORY-1646 | ai:claude
pub(crate) fn read_promotion_meta(dir: &Path) -> Option<PromotionMeta> {
    let raw = std::fs::read_to_string(dir.join(PROMOTED_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// `Ok` when the staged banner's sha (minus `+dirty`) is a prefix of `head`.
// trace:STORY-1646 | ai:claude
pub(crate) fn check_staged_sha(
    staged: Option<&str>,
    head: &str,
) -> std::result::Result<(), String> {
    let Some(staged) = staged else {
        return Err("could not read a sha from the staged `aida --version`".into());
    };
    if head.is_empty() {
        return Err("could not read HEAD with `git rev-parse HEAD`".into());
    }
    let sha = staged.trim_end_matches("+dirty");
    if sha.len() < 7 || !head.starts_with(sha) {
        return Err(format!(
            "the staged `aida --version` reports sha {staged}, but HEAD is {head}"
        ));
    }
    Ok(())
}

/// Rotate the live pair into `live/prev/` and rename the staged pair live.
/// Each binary is replaced with a single `rename`, so `live/aida` never
/// disappears; the outgoing pair is hard-linked into a fresh `prev/` first.
/// Run under [`lock_live_dir`] after [`stage_incoming`].
pub(crate) fn commit_staged(layout: &DevLayout, meta: &PromotionMeta) -> Result<()> {
    let live = &layout.live_dir;
    let incoming = live.join(".incoming");
    // An `aida-tui` that no live generation lists (an inventory without it,
    // or no `aida` beside it) must be our own program before it is
    // replaced; nothing is written until then.
    // trace:STORY-3962 | ai:claude
    let tui = layout.live("aida-tui");
    let listed = layout.live("aida").is_file()
        && generation_inventory(live).is_ok_and(|names| names.iter().any(|n| n == "aida-tui"));
    if tui.symlink_metadata().is_ok() && !listed {
        crate::upgrade_cmd::ensure_own_tui(&tui)?;
    }
    // trace:STORY-1646 | ai:claude
    let record = serde_json::to_string_pretty(meta)?;
    std::fs::write(incoming.join(PROMOTED_FILE), record)
        .with_context(|| format!("writing {}", incoming.join(PROMOTED_FILE).display()))?;
    if LIVE_BINARIES.iter().any(|n| layout.live(n).is_file()) {
        let prev_new = live.join(".prev-new");
        fresh_dir(&prev_new)?;
        snapshot_generation(live, &prev_new)?;
        let prev_old = live.join(".prev-old");
        if prev_old.exists() {
            std::fs::remove_dir_all(&prev_old)?;
        }
        if layout.prev_dir().exists() {
            std::fs::rename(layout.prev_dir(), &prev_old)?;
        }
        std::fs::rename(&prev_new, layout.prev_dir())?;
        let _ = std::fs::remove_dir_all(&prev_old);
    }
    for name in LIVE_BINARIES {
        std::fs::rename(incoming.join(name), layout.live(name))
            .with_context(|| format!("promoting {}", layout.live(name).display()))?;
    }
    std::fs::rename(incoming.join("aida-flow"), live.join("aida-flow"))?;
    std::fs::rename(incoming.join(INVENTORY), live.join(INVENTORY))?;
    std::fs::rename(incoming.join(PROMOTED_FILE), live.join(PROMOTED_FILE))
        .with_context(|| format!("writing {}", live.join(PROMOTED_FILE).display()))?;
    let _ = std::fs::remove_dir(&incoming);
    Ok(())
}

/// Move a `.promoted` record when it is still at `from` (else a no-op).
// trace:BUG-1959 | ai:claude
fn move_record(from: &Path, to: &Path) -> Result<()> {
    if from.is_file() {
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::rename(from, to)
            .with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
    }
    Ok(())
}

/// Put the two parked `.promoted` records in place: swapped when the
/// binaries were swapped (each record follows its pair), back where they
/// came from otherwise. Every source is in `swap`, so re-running after a
/// crash is a no-op for the moves already made.
// trace:BUG-1959 | ai:claude
fn settle_records(
    layout: &DevLayout,
    swap: &Path,
    swapped: bool,
    step: &mut dyn FnMut(&'static str) -> Result<()>,
) -> Result<()> {
    let (to_live, to_prev) = if swapped {
        (PARKED_PREV_RECORD, PARKED_LIVE_RECORD)
    } else {
        (PARKED_LIVE_RECORD, PARKED_PREV_RECORD)
    };
    move_record(&swap.join(to_live), &layout.live_dir.join(PROMOTED_FILE))?;
    step("settled-live-record")?;
    move_record(&swap.join(to_prev), &layout.prev_dir().join(PROMOTED_FILE))?;
    step("settled-prev-record")
}

/// `aida dev rollback`: swap `live/prev/` and the live pair, under the
/// live-dir lock. Checks every precondition before changing anything, so "no
/// previous build" is a clean no-op error. Running it twice rolls forward.
/// Returns notes about any interrupted-state repairs.
pub(crate) fn rollback(layout: &DevLayout) -> Result<Vec<String>> {
    rollback_with_steps(layout, &mut |_| Ok(()))
}

/// [`rollback`], calling `step` after every on-disk change so tests can
/// inspect each intermediate state or stop there (an `Err` simulates a
/// crash at that point).
// trace:BUG-1959 | ai:claude
pub(crate) fn rollback_with_steps(
    layout: &DevLayout,
    step: &mut dyn FnMut(&'static str) -> Result<()>,
) -> Result<Vec<String>> {
    let _lock = lock_live_dir(layout)?;
    let notes = recover_live_dir(layout)?;
    let live_names = generation_inventory(&layout.live_dir)?;
    let prev_names = generation_inventory(&layout.prev_dir())?;
    anyhow::ensure!(
        [&live_names, &prev_names].iter().all(|names| {
            names.iter().any(|n| n == "aida")
                && names
                    .iter()
                    .any(|n| n == "aida-porcelain" || n == "aida-server")
        }),
        "no previous build or complete live build; nothing was changed"
    );
    let rolled_away = read_promotion_meta(&layout.live_dir).map(|m| m.sha);
    // Retain the existing interruption fixtures for identical legacy pairs.
    // Membership changes and all inventoried generations use complete snapshots.
    if live_names != prev_names
        || live_names.iter().any(|n| n == "aida-flow")
        || layout.live_dir.join(INVENTORY).exists()
        || layout.prev_dir().join(INVENTORY).exists()
    {
        let swap = layout.live_dir.join(".generation-swap");
        snapshot_generation(&layout.live_dir, &swap.join("live"))?;
        snapshot_generation(&layout.prev_dir(), &swap.join("prev"))?;
        std::fs::write(swap.join("ready"), b"")?;
        step("generation-ready")?;
        finish_generation_swap(layout)?;
    } else {
        let rollback_names: Vec<_> = live_names.iter().map(String::as_str).collect();
        // Park the live pair and both records, mark parking done, then per
        // binary prev -> live and the parked copy -> prev, then settle the
        // records. [`recover_live_dir`] finishes or undoes a crash at any step.
        let swap = layout.live_dir.join(".rollback");
        fresh_dir(&swap)?;
        step("fresh")?;
        for &name in &rollback_names {
            link_or_copy(&layout.live(name), &swap.join(name))?;
            step("parked-binary")?;
        }
        // trace:STORY-1646 | ai:claude
        // trace:BUG-1959 | ai:claude
        move_record(
            &layout.live_dir.join(PROMOTED_FILE),
            &swap.join(PARKED_LIVE_RECORD),
        )?;
        step("parked-live-record")?;
        move_record(
            &layout.prev_dir().join(PROMOTED_FILE),
            &swap.join(PARKED_PREV_RECORD),
        )?;
        step("parked-prev-record")?;
        // Parking is complete; from here a parked binary missing from `.rollback/`
        // means it was swapped into `prev/` (see [`recover_live_dir`]).
        std::fs::write(swap.join(ROLLBACK_MARKER), b"")?;
        step("marked")?;
        for &name in &rollback_names {
            std::fs::rename(layout.prev(name), layout.live(name))
                .with_context(|| format!("restoring {}", layout.live(name).display()))?;
            step("restored-binary")?;
            std::fs::rename(swap.join(name), layout.prev(name))?;
            step("swapped-binary")?;
        }
        settle_records(layout, &swap, true, step)?;
        std::fs::remove_file(swap.join(ROLLBACK_MARKER))?;
        step("unmarked")?;
        let _ = std::fs::remove_dir(&swap);
    }
    let mut notes = notes;
    // The scheduled autopromote must not rebuild what was just rolled away.
    // trace:TASK-2272 | ai:claude
    if let Some(sha) = rolled_away.filter(|s| !s.is_empty()) {
        let why = match crate::dev_autopromote::pin_rolled_back(&layout.live_dir, &sha) {
            Ok(None) => None,
            Ok(Some(why)) => Some(why),
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(why) = why {
            notes.push(format!(
                "could not pin {sha} against the scheduled autopromote ({why}); \
                 disable the dev-autopromote job until main moves"
            ));
        }
    }
    Ok(notes)
}

// ---------------------------------------------------------------------------
// PATH links
// ---------------------------------------------------------------------------

/// What `--install-links` will do at one link path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkAction {
    Create,
    AlreadyCorrect,
    /// Something else is there; `existing` describes it for the user.
    Replace {
        existing: String,
        regular_file: bool,
    },
    /// A directory (or unreadable entry); never replaced.
    Blocked {
        why: String,
    },
}

pub(crate) fn plan_link(link: &Path, target: &Path) -> LinkAction {
    let Ok(meta) = std::fs::symlink_metadata(link) else {
        return LinkAction::Create;
    };
    if meta.file_type().is_symlink() {
        return match std::fs::read_link(link) {
            Ok(cur) if cur == target => LinkAction::AlreadyCorrect,
            Ok(cur) => LinkAction::Replace {
                existing: format!("a symlink to {}", cur.display()),
                regular_file: false,
            },
            Err(e) => LinkAction::Blocked {
                why: format!("cannot read the symlink: {e}"),
            },
        };
    }
    if meta.is_dir() {
        return LinkAction::Blocked {
            why: "it is a directory".to_string(),
        };
    }
    LinkAction::Replace {
        existing: format!("a regular file (kept as {})", backup_path(link).display()),
        regular_file: true,
    }
}

/// Where a replaced regular file at `link` is kept: `<name>.pre-live`, or
/// `<name>.pre-live.<unix-secs>[.<n>]` when that name is taken. An existing
/// backup is never overwritten.
pub(crate) fn backup_path(link: &Path) -> PathBuf {
    let name = link.file_name().unwrap_or_default().to_string_lossy();
    let plain = link.with_file_name(format!("{name}.pre-live"));
    if std::fs::symlink_metadata(&plain).is_err() {
        return plain;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut n = 0u32;
    loop {
        let cand = if n == 0 {
            link.with_file_name(format!("{name}.pre-live.{secs}"))
        } else {
            link.with_file_name(format!("{name}.pre-live.{secs}.{n}"))
        };
        if std::fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
        n += 1;
    }
}

/// Point the links in `<link_dir>` at the live binaries. Anything already
/// there is listed first and replaced only with `yes` or a confirmation;
/// regular files are kept as `<name>.pre-live`.
pub(crate) fn install_links(
    layout: &DevLayout,
    yes: bool,
    steps: &mut dyn BuildSteps,
    out: &mut dyn Write,
) -> Result<()> {
    for name in LIVE_BINARIES {
        if !layout.live(name).is_file() {
            bail!(
                "nothing to link: {} does not exist yet. Run `aida dev build` in the primary checkout \
                 (on a clean main) first, or add --install-links to that run.",
                layout.live(name).display()
            );
        }
    }
    let plans: Vec<(&str, LinkAction)> = LIVE_BINARIES
        .iter()
        .copied()
        .chain(std::iter::once("aida-flow"))
        .map(|n| {
            (
                n,
                plan_link(
                    &layout.link(n),
                    &if n == "aida-flow" {
                        PathBuf::from("aida-porcelain")
                    } else {
                        layout.live(n)
                    },
                ),
            )
        })
        .collect();
    for (name, action) in &plans {
        if let LinkAction::Blocked { why } = action {
            bail!(
                "cannot link {}: {why}. Nothing was changed.",
                layout.link(name).display()
            );
        }
    }
    let replacing: Vec<String> = plans
        .iter()
        .filter_map(|(name, a)| match a {
            LinkAction::Replace { existing, .. } => {
                Some(format!("  {}: {existing}", layout.link(name).display()))
            }
            _ => None,
        })
        .collect();
    if !replacing.is_empty() {
        writeln!(out, "--install-links will replace:")?;
        for line in &replacing {
            writeln!(out, "{line}")?;
        }
        if !yes && !steps.confirm("Replace these with links to the live directory?") {
            bail!("links left unchanged; re-run with --yes to replace them");
        }
    }
    std::fs::create_dir_all(&layout.link_dir)
        .with_context(|| format!("creating {}", layout.link_dir.display()))?;
    for (name, action) in &plans {
        let link = layout.link(name);
        let target = if *name == "aida-flow" {
            PathBuf::from("aida-porcelain")
        } else {
            layout.live(name)
        };
        match action {
            LinkAction::AlreadyCorrect => {
                writeln!(
                    out,
                    "{} already points at {}",
                    link.display(),
                    target.display()
                )?;
                continue;
            }
            LinkAction::Replace {
                regular_file: true, ..
            } => {
                let backup = backup_path(&link);
                link_or_copy(&link, &backup)?;
                writeln!(
                    out,
                    "kept the old {} as {}",
                    link.display(),
                    backup.display()
                )?;
            }
            _ => {}
        }
        // Create beside the destination, then rename over it, so the PATH
        // entry is never missing.
        let tmp = layout.link_dir.join(format!(".{name}.live-link"));
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(&target, &tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        std::fs::rename(&tmp, &link).with_context(|| format!("installing {}", link.display()))?;
        writeln!(out, "{} -> {}", link.display(), target.display())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Real steps
// ---------------------------------------------------------------------------

/// Run `cmd` with a deadline, capturing stdout/stderr on reader threads so a
/// chatty child cannot fill a pipe and stall.
fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<(bool, String, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_retrying_etxtbsy()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let out = out_t.join().unwrap_or_default();
    let err = err_t.join().unwrap_or_default();
    match status {
        Some(s) => Ok((s.success(), out, err)),
        None => bail!("timed out after {}s", timeout.as_secs()),
    }
}

/// Ask the new live `aida` for the source build it names (its read-only
/// retention report), then re-record the activation for it in this process,
/// judged against the new binary. The scan runs here, not in the new binary,
/// because the new binary would count this still-running older `aida` as a
/// writer of another build and always refuse.
// trace:BUG-2411 | ai:claude
#[cfg(unix)]
fn rerecord_retention_real(layout: &DevLayout) -> Result<RetentionRerecord> {
    use aida_core::mailbox_lifecycle::activation;
    let aida = layout.live("aida");
    let (ok, stdout, stderr) = run_with_timeout(
        Command::new(&aida)
            .args(["mailbox", "retention", "activate", "--dry-run", "--json"])
            .current_dir(&layout.repo),
        Duration::from_secs(120),
    )
    .context("the new build's retention report did not finish")?;
    if !ok {
        bail!(
            "the new build's retention report failed: {}",
            stderr.trim().lines().last().unwrap_or("no output")
        );
    }
    let report: serde_json::Value = serde_json::from_str(stdout.trim())
        .context("the new build's retention report was not JSON")?;
    let Some(source) = report.get("this_build").and_then(|v| v.as_str()) else {
        bail!("the new build names no exact source (it was built from uncommitted changes)");
    };
    let Some(report) = activation::rerecord_for_promoted_build(&layout.repo, &aida, source)
        .map_err(|e| anyhow!("{e}"))?
    else {
        return Ok(RetentionRerecord::NothingRecorded);
    };
    if report.recorded {
        return Ok(RetentionRerecord::Recorded);
    }
    Ok(RetentionRerecord::NotRecorded {
        why: rerecord_refusal(&report),
    })
}

#[cfg(not(unix))]
fn rerecord_retention_real(_layout: &DevLayout) -> Result<RetentionRerecord> {
    Ok(RetentionRerecord::NothingRecorded)
}

/// Why a fresh scan did not admit the new build: the incomplete scan, or the
/// first few writers still running something else.
// trace:BUG-2411 | ai:claude
#[cfg(unix)]
fn rerecord_refusal(report: &aida_core::mailbox_lifecycle::activation::ActivationReport) -> String {
    use aida_core::mailbox_lifecycle::activation::HostVerdict;
    if let Some(why) = &report.scan_incomplete {
        return format!("the process scan was incomplete ({why})");
    }
    let others: Vec<String> = report
        .hosts
        .iter()
        .filter_map(|h| match &h.verdict {
            HostVerdict::Unverified { why } => Some(format!("pid {} {} ({why})", h.pid, h.exe)),
            HostVerdict::Admitting => None,
        })
        .collect();
    if others.is_empty() {
        return "the new build could not be identified".into();
    }
    let more = others.len().saturating_sub(3);
    let mut why = format!(
        "other mail writers are running: {}",
        others[..others.len().min(3)].join("; ")
    );
    if more > 0 {
        why.push_str(&format!(" and {more} more"));
    }
    why
}

/// One smoke check: run, require exit 0 and a stdout predicate.
fn smoke_check(
    label: &str,
    cmd: &mut Command,
    timeout: Duration,
    stdout_ok: impl Fn(&str) -> bool,
) -> Result<()> {
    let (ok, out, err) = run_with_timeout(cmd, timeout).with_context(|| format!("`{label}`"))?;
    if !ok {
        let detail = err
            .lines()
            .chain(out.lines())
            .take(8)
            .collect::<Vec<_>>()
            .join("\n  ");
        bail!("`{label}` exited non-zero:\n  {detail}");
    }
    if !stdout_ok(&out) {
        bail!("`{label}` printed unexpected output: {}", out.trim());
    }
    Ok(())
}

/// A smoke-test [`Command`] for `bin`, with the git env vars a hook may
/// export removed: a stray GIT_DIR would point the read-only check at
/// another repo.
// trace:STORY-1646 | ai:claude
// trace:BUG-1959 | ai:claude
pub(crate) fn smoke_command(bin: &Path) -> Command {
    let mut c = Command::new(bin);
    c.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    c
}

/// The production [`BuildSteps`].
pub(crate) struct RealSteps;

impl BuildSteps for RealSteps {
    fn smoke_companions(&mut self, dir: &Path) -> Result<()> {
        smoke_check(
            "aida-tui --version",
            smoke_command(&dir.join("aida-tui")).arg("--version"),
            Duration::from_secs(15),
            |o| o.starts_with("aida-tui "),
        )?;
        let binary = &dir.join("aida-porcelain");
        smoke_check(
            "aida-porcelain --version",
            smoke_command(binary).arg("--version"),
            Duration::from_secs(15),
            |o| o.starts_with("aida-porcelain "),
        )?;
        smoke_check(
            "aida-porcelain flow --help",
            smoke_command(binary).args(["flow", "--help"]),
            Duration::from_secs(15),
            |o| o.contains("report"),
        )?;
        let mut alias = smoke_command(binary);
        use std::os::unix::process::CommandExt;
        alias.arg0("aida-flow").args(["report", "--help"]);
        smoke_check(
            "aida-flow report --help",
            &mut alias,
            Duration::from_secs(15),
            |o| o.contains("--since"),
        )
    }

    fn probe(&mut self, repo: &Path) -> Result<CheckoutState> {
        probe_checkout(repo)
    }

    fn guard(&mut self, repo: &Path, binary: &Path, after_wave: bool) -> Result<()> {
        crate::dev_cmd::guard_binary_change(repo, binary, after_wave)
    }

    fn path_aida(&mut self) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("aida"))
            .find(|cand| cand.is_file())
    }

    fn clean_full(&mut self, layout: &DevLayout) -> Result<()> {
        run_checked(&mut full_clean_command(layout), "cargo clean")
    }

    fn build(&mut self, layout: &DevLayout) -> Result<()> {
        // Parity with `make build-fast`: best-effort hook install, then the
        // incremental agent-profile build with sccache disabled (BUG-1684).
        let hooks = layout.repo.join("scripts/install-agent-skill-hooks.sh");
        if hooks.is_file() {
            let _ = Command::new("bash")
                .arg(&hooks)
                .arg("--best-effort")
                .current_dir(&layout.repo)
                .status();
        }
        run_checked(
            &mut dev_build_command(layout),
            "cargo build --workspace --profile agent",
        )
    }

    fn smoke(&mut self, repo: &Path, aida: &Path) -> Result<()> {
        let cmd = smoke_command;
        smoke_check(
            "aida --version",
            cmd(aida).arg("--version"),
            Duration::from_secs(60),
            |o| o.starts_with("aida ") && o.contains("sha "),
        )?;
        smoke_check(
            "aida list --limit 1",
            cmd(aida).args(["list", "--limit", "1"]).current_dir(repo),
            Duration::from_secs(300),
            |_| true,
        )
    }

    fn version_sha(&mut self, aida: &Path) -> Option<String> {
        binary_sha_label(aida)
    }

    fn restart_mcp(&mut self, layout: &DevLayout) -> Result<()> {
        let script = layout.repo.join("scripts/restart-mcp-servers.sh");
        if !script.is_file() {
            bail!("{} not found", script.display());
        }
        run_checked(
            Command::new("bash")
                .arg(&script)
                .arg(layout.live("aida"))
                .current_dir(&layout.repo),
            "scripts/restart-mcp-servers.sh",
        )
    }

    fn restart_mail_wake(&mut self, out: &mut dyn Write) -> Result<()> {
        crate::mailbox_wake_run::restart_enabled_services(out)
    }

    fn rerecord_retention(&mut self, layout: &DevLayout) -> RetentionRerecord {
        rerecord_retention_real(layout).unwrap_or_else(|e| RetentionRerecord::NotRecorded {
            why: format!("{e:#}"),
        })
    }

    fn confirm(&mut self, prompt: &str) -> bool {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            eprintln!("stdin is not a terminal, so not replacing without --yes");
            return false;
        }
        eprint!("{prompt} [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim(), "y" | "Y" | "yes" | "YES" | "Yes")
    }
}

/// Locate the checkout `aida dev build` should build: the enclosing AIDA
/// checkout of the cwd first (so a worktree builds itself even when
/// `$AIDA_DEV_REPO` names the main checkout), then `$AIDA_DEV_REPO` — or,
/// when that names a removed worktree, `$AIDA_DEV_HOME_REPO`.
// trace:TASK-2251 | ai:claude
pub(crate) fn resolve_build_repo() -> Result<PathBuf> {
    resolve_build_repo_from(&std::env::current_dir()?)
}

/// [`resolve_build_repo`] from an explicit cwd.
// trace:TASK-2272 | ai:claude
pub(crate) fn resolve_build_repo_from(cwd: &Path) -> Result<PathBuf> {
    if let Some(found) = cwd.ancestors().find(|p| crate::is_aida_repo(p)) {
        return Ok(found.canonicalize()?);
    }
    if let Some(repo) = crate::dev_cmd::env_dev_repo() {
        if crate::is_aida_repo(&repo) {
            return Ok(repo.canonicalize()?);
        }
    }
    bail!(
        "`aida dev build` must run inside an AIDA checkout (or with $AIDA_DEV_REPO pointing at one)"
    )
}

// Shared with scripts/aida-autobuild.sh. Lock the existing Git directory so
// a build in a native clone can acquire it with read-only Git metadata.
// trace:TASK-3812 | ai:codex
fn checkout_build_lock_path(repo: &Path) -> PathBuf {
    repo.join(".git")
}

pub(crate) fn try_checkout_build_lock(repo: &Path) -> Result<Option<std::fs::File>> {
    use fs2::FileExt;

    let path = checkout_build_lock_path(repo);
    let file = std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    anyhow::ensure!(
        file.metadata()?.is_dir(),
        "{} is not a directory",
        path.display()
    );
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(e) if e.kind() == fs2::lock_contended_error().kind() => Ok(None),
        Err(e) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

/// Cron already holds the checkout lock through fast-forward and verification.
/// Check the inherited open file description instead of opening a competing one.
fn verify_cron_build_lock(repo: &Path, fd: std::os::fd::RawFd) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let expected = std::fs::metadata(checkout_build_lock_path(repo))?;
    let inherited = std::fs::metadata(format!("/proc/self/fd/{fd}"))?;
    anyhow::ensure!(
        expected.is_dir() && (expected.dev(), expected.ino()) == (inherited.dev(), inherited.ino()),
        "cron build lock descriptor does not name this checkout's lock"
    );
    // SAFETY: flock and fcntl take an integer fd and report invalid fds as errors.
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == -1 {
        return Err(std::io::Error::last_os_error()).context("locking inherited cron build fd");
    }
    // Do not leave the descriptor open in cargo or restarted services.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error())
            .context("setting close-on-exec on cron build fd");
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn checkout_build_lock_cron_descriptor_must_match_and_hold_the_lock() {
    use std::os::fd::AsRawFd;

    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    let held = try_checkout_build_lock(repo.path()).unwrap().unwrap();
    let same_path = std::fs::File::open(checkout_build_lock_path(repo.path())).unwrap();
    let unrelated = tempfile::tempfile().unwrap();

    assert!(verify_cron_build_lock(repo.path(), unrelated.as_raw_fd()).is_err());
    assert!(verify_cron_build_lock(repo.path(), same_path.as_raw_fd()).is_err());
    verify_cron_build_lock(repo.path(), held.as_raw_fd()).unwrap();
    assert!(try_checkout_build_lock(repo.path()).unwrap().is_none());
    drop(held);
    assert!(try_checkout_build_lock(repo.path()).unwrap().is_some());
}

pub(crate) fn handle_dev_build(opts: &DevBuildOptions) -> Result<()> {
    let repo = resolve_build_repo()?;
    let layout = DevLayout::for_repo(&repo)?;
    let env = aida_core::exec_context::Environment::capture();
    let mut opts = opts.clone();
    let _build_lock = if env.get("AIDA_AUTOBUILD_LOCK_FD") == Some(std::ffi::OsStr::new("9")) {
        verify_cron_build_lock(&repo, 9).context("verifying inherited checkout build lock")?;
        // The operator cron names the newest green commit it fast-forwarded
        // to; honoured only with its verified lock. trace:BUG-2687 | ai:claude
        opts.green_commit = cron_green_commit(env.get(AUTOBUILD_TARGET_ENV))?;
        None
    } else if repo.join(".git").is_dir() {
        let lock = try_checkout_build_lock(&repo)?;
        Some(lock.context("build in progress in this checkout")?)
    } else {
        // Cron and dev-autopromote only update the primary checkout.
        None
    };
    let mut stdout = std::io::stdout();
    run_dev_build(&layout, &opts, &mut RealSteps, &mut stdout)?;
    Ok(())
}

/// The operator cron's (`scripts/aida-autobuild.sh`) newest green commit.
// trace:BUG-2687 | ai:claude
pub(crate) const AUTOBUILD_TARGET_ENV: &str = "AIDA_AUTOBUILD_TARGET";

/// PURE: the cron's green commit, when set: a full commit SHA or an error.
// trace:BUG-2687 | ai:claude
pub(crate) fn cron_green_commit(raw: Option<&std::ffi::OsStr>) -> Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let sha = raw.to_str().unwrap_or_default().trim();
    if sha.len() != 40 || !crate::git_arg_guard::is_hex_sha(sha) {
        bail!("{AUTOBUILD_TARGET_ENV} must be a full 40-character commit SHA");
    }
    Ok(Some(sha.to_ascii_lowercase()))
}

/// `aida dev rollback` with the live-wave guard: refuses (or waits, with
/// `after_wave`) while a live drain wave is pinned to the live binary,
/// unless `force`.
pub(crate) fn run_dev_rollback(
    layout: &DevLayout,
    after_wave: bool,
    force: bool,
    steps: &mut dyn BuildSteps,
    out: &mut dyn Write,
) -> Result<()> {
    if force {
        writeln!(out, "--force: skipping the live-wave guard")?;
    } else {
        steps
            .guard(&layout.repo, &layout.live("aida"), after_wave)
            .map_err(|e| anyhow!("{e:#}\n(or `aida dev rollback --force` to swap anyway)"))?;
    }
    // trace:STORY-3148 | ai:claude
    let was_provisional =
        read_promotion_meta(&layout.live_dir).is_some_and(|m| m.provisional.is_some());
    for note in rollback(layout)? {
        writeln!(out, "note: {note}")?;
    }
    match read_promotion_meta(&layout.live_dir).and_then(|m| m.provisional) {
        Some(m) => writeln!(out, "{}", crate::dev_provisional::status_line(&m))?,
        None if was_provisional => writeln!(
            out,
            "PROVISIONAL marker cleared: live is no longer the provisional build."
        )?,
        None => {}
    }
    writeln!(
        out,
        "Rolled back: {} now holds the previous build ({}); run `aida dev rollback` again to undo.",
        layout.live_dir.display(),
        binary_sha_label(&layout.live("aida")).unwrap_or_else(|| "unknown sha".into())
    )?;
    if let Err(e) = steps.restart_mcp(layout) {
        writeln!(
            out,
            "warning: could not restart stale MCP servers ({e:#}); restart your MCP clients \
             (or their `aida mcp-serve` processes) to pick up the restored build"
        )?;
    }
    restart_mail_wake_report(steps, out)?;
    Ok(())
}

pub(crate) fn handle_dev_rollback(after_wave: bool, force: bool) -> Result<()> {
    let live_dir = default_live_dir()?;
    let repo = resolve_build_repo().ok();
    let layout = DevLayout {
        repo: repo.unwrap_or_else(|| live_dir.clone()),
        target_dir: PathBuf::new(),
        live_dir,
        link_dir: default_link_dir()?,
    };
    let mut stdout = std::io::stdout();
    run_dev_rollback(&layout, after_wave, force, &mut RealSteps, &mut stdout)
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

/// The `sha ...` token of a `--version` banner, keeping a `+dirty` suffix.
pub(crate) fn banner_sha_token(banner: &str) -> Option<String> {
    let idx = banner.find("sha ")?;
    let tok: String = banner[idx + 4..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '+')
        .collect();
    (!tok.is_empty()).then_some(tok)
}

pub(crate) fn binary_sha_label(bin: &Path) -> Option<String> {
    if !bin.is_file() {
        return None;
    }
    let out = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output_retrying_etxtbsy()
        .ok()?;
    banner_sha_token(&String::from_utf8_lossy(&out.stdout))
}

/// Pure: what `aida dev status` should flag about the live / prev / built SHAs.
///
/// A live `.promoted` record decides whether to warn about an `--allow-dirty`
/// promotion. Without that record, the banner can only report build-time dirt.
pub(crate) fn live_status_notes(
    live: Option<&str>,
    live_meta: Option<&PromotionMeta>,
    prev: Option<&str>,
    built: Option<&str>,
) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(live) = live else {
        notes.push(
            "no live binary yet: run `aida dev build --install-links` in the primary checkout"
                .to_string(),
        );
        return notes;
    };
    // trace:STORY-1646 | ai:claude
    match live_meta {
        Some(meta) if meta.allow_dirty => notes.push(format!(
            "the live binary was promoted with --allow-dirty from a dirty checkout ({live}, HEAD {})",
            meta_sha(meta)
        )),
        Some(_) => {}
        None if live.ends_with("+dirty") => notes.push(format!(
            "the live binary was built from a dirty checkout ({live})"
        )),
        None => {}
    }
    if let Some(built) = built {
        if built != live {
            notes.push(format!(
                "the latest build ({built}) is not the live one ({live}); `aida dev build` promotes it"
            ));
        }
    }
    if prev.is_some_and(|p| p == live) {
        notes.push("the previous build has the same SHA as the live one".to_string());
    }
    notes
}

/// The recorded HEAD sha, or `unknown` when the record has none (an
/// `--allow-dirty` promotion where `git rev-parse HEAD` failed).
// trace:BUG-1959 | ai:claude
fn meta_sha(meta: &PromotionMeta) -> &str {
    let sha = meta.sha.trim();
    if sha.is_empty() {
        "unknown"
    } else {
        sha
    }
}

/// The `Promoted:` line of `aida dev status`.
// trace:STORY-1646 | ai:claude
// trace:BUG-1959 | ai:claude
pub(crate) fn promoted_line(meta: &PromotionMeta) -> String {
    format!(
        "Promoted:     HEAD {} at {}{}",
        meta_sha(meta),
        meta.promoted_at,
        if meta.allow_dirty {
            " (--allow-dirty)"
        } else {
            ""
        }
    )
}

/// The no-new-failures lines of `aida dev status`: the comparison that
/// allowed the live promotion, and the last decision when it is a different
/// one (a refusal, or a later candidate).
// trace:STORY-2912 | ai:claude
pub(crate) fn ci_decision_lines(
    live_meta: Option<&PromotionMeta>,
    last: Option<&crate::promotion_failures::Decision>,
) -> Vec<String> {
    let live = live_meta.and_then(|m| m.ci_comparison.as_ref());
    let mut lines = Vec::new();
    if let Some(d) = live {
        let mut status = d.status_lines().into_iter();
        if let Some(first) = status.next() {
            lines.push(format!("CI gate:      {first}"));
        }
        lines.extend(status.map(|l| format!("              {l}")));
    }
    if let Some(d) = last.filter(|d| live != Some(*d)) {
        let mut status = d.status_lines().into_iter();
        if let Some(first) = status.next() {
            lines.push(format!("Last check:   {first} at {}", d.decided_at));
        }
        lines.extend(status.map(|l| format!("              {l}")));
        if !d.allowed() {
            lines.push(format!("  ! last promotion refused: {}", d.reason));
        }
    }
    lines
}

/// The live-binary block of `aida dev status`.
/// PURE: `live is N commits behind main; newest green = X`, from the local
/// `origin/main` and the last scheduled scan. `None` when the distance is
/// unknown. trace:BUG-2687 | ai:claude
pub(crate) fn behind_main_line(
    behind: Option<usize>,
    scan: Option<&crate::dev_autopromote::GreenScan>,
) -> Option<String> {
    let n = behind?;
    if n == 0 {
        return Some("Behind main:  live is at main (origin/main)".to_string());
    }
    let short = |s: &str| s[..s.len().min(12)].to_string();
    let green = match scan {
        None => "unknown (no scheduled check recorded)".to_string(),
        Some(scan) => format!(
            "{} (checked {} at origin/main {})",
            scan.newest_green
                .as_deref()
                .map(short)
                .unwrap_or_else(|| "none newer than live".to_string()),
            scan.at,
            short(&scan.tip)
        ),
    };
    Some(format!(
        "Behind main:  live is {n} commit{} behind main; newest green = {green}",
        if n == 1 { "" } else { "s" }
    ))
}

pub(crate) fn print_live_status() {
    let Ok(live_dir) = default_live_dir() else {
        return;
    };
    let mut layout_err = None;
    let layout = match resolve_build_repo() {
        Ok(repo) => DevLayout::for_repo(&repo)
            .map_err(|e| layout_err = Some(format!("{e:#}")))
            .ok(),
        Err(_) => None,
    };
    // Outside an AIDA checkout, only report when a live dir exists.
    if layout.is_none() && !live_dir.exists() {
        return;
    }
    let live = binary_sha_label(&live_dir.join("aida"));
    let prev = binary_sha_label(&live_dir.join("prev").join("aida"));
    let built = layout
        .as_ref()
        .and_then(|l| binary_sha_label(&l.built("aida")));
    let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "(none)".to_string());
    // trace:STORY-1646 | ai:claude
    let live_meta = read_promotion_meta(&live_dir);
    // First and loud: live runs an unlanded head. trace:STORY-3148 | ai:claude
    if let Some(m) = live_meta.as_ref().and_then(|m| m.provisional.as_ref()) {
        use colored::Colorize;
        println!("{}", crate::dev_provisional::status_line(m).red().bold());
    }
    println!("Live binary:  {} ({})", show(&live), live_dir.display());
    if let Some(meta) = &live_meta {
        println!("{}", promoted_line(meta));
    }
    // trace:STORY-2912 | ai:claude
    for line in ci_decision_lines(
        live_meta.as_ref(),
        crate::promotion_failures::read_last(&live_dir).as_ref(),
    ) {
        println!("{line}");
    }
    // trace:BUG-2687 | ai:claude
    if let (Some(l), Some(meta)) = (&layout, &live_meta) {
        let behind = crate::git_arg_guard::is_hex_sha(&meta.sha)
            .then(|| {
                git_out(
                    &l.repo,
                    &[
                        "rev-list",
                        "--count",
                        &format!("{}..refs/remotes/origin/main", meta.sha),
                        "--",
                    ],
                )
            })
            .flatten()
            .and_then(|n| n.trim().parse().ok());
        let scan = crate::dev_autopromote::read_scan(&live_dir);
        if let Some(line) = behind_main_line(behind, scan.as_ref()) {
            println!("{line}");
        }
    }
    println!("Previous:     {}", show(&prev));
    if let Some(l) = &layout {
        println!(
            "Latest built: {} ({})",
            show(&built),
            l.built("aida").display()
        );
    }
    if let Some(e) = &layout_err {
        println!("  ! {e}");
    }
    for note in live_status_notes(
        live.as_deref(),
        live_meta.as_ref(),
        prev.as_deref(),
        built.as_deref(),
    ) {
        println!("  ! {note}");
    }
    if live.is_some() {
        if let Ok(link_dir) = default_link_dir() {
            let link = link_dir.join("aida");
            if !matches!(
                plan_link(&link, &live_dir.join("aida")),
                LinkAction::AlreadyCorrect
            ) {
                println!(
                    "  ! {} does not point at the live binary: run `aida dev build --install-links`",
                    link.display()
                );
            }
        }
    }
}

// trace:BUG-2424 | ai:codex
fn restart_mail_wake_report(steps: &mut dyn BuildSteps, out: &mut dyn Write) -> Result<()> {
    if let Err(error) = steps.restart_mail_wake(out) {
        writeln!(out, "warning: live binaries were swapped, but mail-wake service discovery failed ({error:#}); inspect `systemctl --user list-unit-files 'aida-mail-wake-*.service'` and restart enabled units")?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/dev_build_tests.rs"]
mod dev_build_tests;

// trace:STORY-2897 | ai:claude
#[cfg(test)]
mod story2897_green_main_tests {
    use super::green_main_state;
    use crate::forge::CommitCi;

    #[test]
    fn only_a_green_commit_allows_promotion() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(green_main_state(sha, Ok(CommitCi::Green)), None);
        for (ci, needle) in [
            (
                Ok(CommitCi::Failed(vec!["Build (ubuntu-latest)".into()])),
                "failed: Build",
            ),
            (
                Ok(CommitCi::Pending(vec!["CI (lib-0)".into()])),
                "still running",
            ),
            (Ok(CommitCi::NoChecks), "no CI checks"),
            (
                Ok(CommitCi::MissingRequired("Build (ubuntu-latest)".into())),
                "did not pass",
            ),
            (Err(anyhow::anyhow!("gh offline")), "could not be read"),
        ] {
            let why = green_main_state(sha, ci).expect("refused");
            assert!(
                why.contains(needle) && why.contains("0123456789ab"),
                "{why}"
            );
        }
    }

    #[test]
    fn green_main_promotes_only_the_clean_build_of_the_checked_commit() {
        use super::green_main_staged_refusal;
        let head = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(green_main_staged_refusal(Some("0123456789ab"), head), None);
        assert!(green_main_staged_refusal(Some("0123456789ab+dirty"), head)
            .unwrap()
            .contains("uncommitted changes"));
        assert!(green_main_staged_refusal(Some("fedcba987654"), head)
            .unwrap()
            .contains("not the commit being promoted"));
        assert!(green_main_staged_refusal(None, head).is_some());
    }

    #[test]
    fn the_last_green_note_keeps_none_apart_from_unreadable() {
        use super::last_green_note;
        assert!(last_green_note(Some("0123456789abcdef"), 3, 0).contains("is 0123456789ab"));
        assert!(last_green_note(None, 0, 0).contains("could not be read"));
        assert!(last_green_note(None, 50, 2).contains("CI could not be read for 2"));
        assert!(last_green_note(None, 50, 0).contains("None of the 50"));
    }

    #[test]
    fn the_default_clean_main_policy_never_refuses() {
        let dir = tempfile::tempdir().unwrap();
        crate::test_git::commit_fixture(dir.path());
        assert_eq!(super::green_main_refusal(dir.path(), None).unwrap(), None);
    }

    /// `no-new-failures` is a known value whose comparison is not built
    /// yet: it refuses the promotion (even of a named commit) instead of
    /// resolving to `clean-main`, which would promote with no CI guard.
    #[test]
    fn no_new_failures_refuses_rather_than_weakening_to_clean_main() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "T"]);
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            dir.path().join(".aida/config.toml"),
            "[landing]\npromote_live_binary_from = \"no-new-failures\"\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "policy"]);
        let head = git(&["rev-parse", "HEAD"]);
        let why = super::green_main_refusal(dir.path(), Some(&head))
            .unwrap()
            .expect("no-new-failures must refuse, not promote as clean-main");
        assert!(why.contains("no promoted commit"), "{why}");
        assert!(why.contains("stays where it is"), "{why}");
    }
}
