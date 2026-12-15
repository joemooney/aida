//! `aida dev provisional <branch|PR>`: during an outage, run a fail-closed
//! fix as the live binary before it lands. The named head is built and
//! smoke-tested in a fresh detached worktree, then promoted through the
//! ordinary `aida dev build` swap (old pair kept in `live/prev/`) with a
//! PROVISIONAL marker in the promotion record. The marker travels with its
//! generation, so `aida dev rollback` takes it off the live pair.
// trace:STORY-3148 | ai:claude

use anyhow::{bail, ensure, Context, Result};
use std::path::Path;

/// Who ran a provisional promote, of what, and why. Stored in the live
/// pair's `.promoted` record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProvisionalMarker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The full commit SHA that was built and promoted.
    pub head: String,
    pub operator: String,
    pub reason: String,
    /// RFC 3339 time of the promote.
    pub at: String,
    /// Why the operator admitted a change that touches authority code.
    // trace:STORY-3148 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_reason: Option<String>,
}

/// Code that decides approvals, review verdicts, merge holds, mandates or
/// containment. A provisional head that changes any of it is refused without
/// `--override`. An entry ending in `/` covers its whole directory.
// trace:STORY-3148 | ai:claude
pub(crate) const AUTHORITY_PATHS: &[&str] = &[
    "aida-cli-lib/src/gate/", // ship, merge, hold, verdict and seat authority
    ".aida/config.toml",      // gate table, mandate human gates, landing policy
    "aida-cli-lib/src/dev_provisional.rs", // this classifier and the operator-only refusal
    "aida-cli-lib/src/pr_emergency_land.rs", // operator emergency merge; operator_allowed
    "aida-cli-lib/src/role.rs", // effective_role, which every role refusal reads
    "aida-cli-lib/src/admission_owner.rs", // review/train/land admission exclusion (gate floor)
    "aida-cli-lib/src/advisor_code_gate.rs", // advisor no-code-write gate (gate floor)
    "aida-cli-lib/src/team_cmd.rs", // team roles that grant review and approval (gate floor)
    "aida-cli-lib/src/permissions.rs", // RBAC op gating, protected specs and strict mode
    "aida-cli-lib/src/approvals_cmd.rs", // records human approval decisions
    "aida-cli-lib/src/rework_approval_gate.rs", // refuses a round that would void a final approval
    "aida-cli-lib/src/review_gates.rs", // rework verdicts and auto-queued review gates
    "aida-cli-lib/src/review_blocking.rs", // which finding tiers block a review verdict
    "aida-cli-lib/src/review_cmd.rs", // human review of a held spec
    "aida-cli-lib/src/review_implementer_gate.rs", // review admission waits for live work
    "aida-cli-lib/src/merge_hold.rs", // the substrate merge-hold marker
    "aida-cli-lib/src/merge_lock.rs", // the merge-lease that serialises merges
    "aida-cli-lib/src/landing_policy.rs", // the CI gate a landing must pass
    "aida-cli-lib/src/mandate.rs", // mandate grant, revoke and history
    "aida-cli-lib/src/mandate_drive.rs", // drive-mandate tick: what a mandate may ship
    "aida-cli-lib/src/containment/", // lane containment, filesystem and egress
    "aida-cli-lib/src/contained_boundary.rs", // the contained posture's write boundary
    "aida-cli-lib/src/trusted_config.rs", // which project config may run code
    "aida-cli-lib/src/relay_grant.rs", // the seat grant a relay relaunches under
    "aida-cli-lib/src/grant_keyring.rs", // possession of a seat grant's secret
    "aida-cli-lib/src/pr_merge_gate.rs", // what a merge must pass before it lands
    "aida-cli-lib/src/codex_native_sandbox.rs", // the native lane sandbox
    "aida-cli-lib/src/deputy/policy.rs", // which deputy jobs may run, and on a terminal
];

/// The long-running services after a promote: which move to the new binary
/// by themselves and which keep the old one. Nothing is restarted or rebound.
// trace:STORY-3148 | ai:claude
pub(crate) const RESTART_NOTICE: &str = "\
Moves to the new binary by itself, do not stop it:
  - script deputy (`aida deputy shell run`): when it is idle, never during a job.
  - review-watch and auto-train workers: when their current work ends. \
Check with `aida advisor loops status` and `aida advisor loops train-status`.
Keeps the old binary until you restart it (nothing was restarted):
  - command deputy (`aida deputy`): stop it with Ctrl-C when no job runs, \
then start it again with the same options.
  - relay controllers: stop and launch again.
If a status still shows a stale binary after its work has ended, follow \
\"Review-watch service recovery\" in docs/cli/06-roles-sessions.md; \
that needs a live advisor grant.";

/// Wall-clock and output limits on the target's diff; over either refuses.
const DIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const DIFF_CAP: u64 = 1 << 20;

/// PURE: the changed paths that are, or lie under, an [`AUTHORITY_PATHS`] entry.
pub(crate) fn authority_hits(changed: &[String]) -> Vec<String> {
    let hit = |p: &str| {
        AUTHORITY_PATHS
            .iter()
            .any(|e| p == e.trim_end_matches('/') || (e.ends_with('/') && p.starts_with(e)))
    };
    changed
        .iter()
        // Lowercased: a case-insensitive checkout builds `Gate/` as `gate/`.
        .filter(|p| hit(&p.trim_start_matches("./").to_ascii_lowercase()))
        .cloned()
        .collect()
}

/// PURE: `None` admits. Refuses an empty `--override`, an unreadable diff
/// (override or not), and authority paths without `--override`.
// trace:STORY-3148 | ai:claude
pub(crate) fn diff_class_refusal(
    changed: &Result<Vec<String>>,
    override_reason: Option<&str>,
) -> Option<String> {
    if override_reason.is_some_and(|r| r.trim().is_empty()) {
        return Some(
            "--override must say why this change to authority code may run live. \
             Nothing was changed."
                .into(),
        );
    }
    let hits = match changed {
        Ok(c) => authority_hits(c),
        Err(e) => {
            return Some(format!(
                "the change's diff against main cannot be read ({e:#}), so it cannot be \
                 shown to leave authority code alone. Nothing was changed."
            ))
        }
    };
    (!hits.is_empty() && override_reason.is_none()).then(|| {
        format!(
            "the change touches code that decides approvals, review verdicts, merge holds, \
             mandates or containment: {}. A provisional binary may only make AIDA refuse \
             more; if this change does only that, re-run with --override \"<reason>\" \
             (recorded with the binary). Nothing was changed.",
            hits.join(", ")
        )
    })
}

/// The paths `head` changes since its merge base with `origin/main`. Any
/// git error, a missing merge base, non-UTF-8 output, or a diff over the
/// time or size limit is an error.
pub(crate) fn changed_paths(repo: &Path, head: &str) -> Result<Vec<String>> {
    use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput as B};
    // Full ref: a local branch named `origin/main` must not shadow it.
    let base = git(repo, &["merge-base", "refs/remotes/origin/main", head])
        .context("no merge base with origin/main")?;
    let diff = &[
        "diff",
        "--name-only",
        "--no-renames",
        "--no-relative",
        "-z",
        &base,
        head,
    ];
    match command_output_with_timeout_capped(git_command(repo, diff), DIFF_TIMEOUT, DIFF_CAP) {
        B::Completed(o) if o.status.success() && o.stdout.len() as u64 <= DIFF_CAP => {
            let text = String::from_utf8(o.stdout).context("the diff is not UTF-8")?;
            Ok(text
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect())
        }
        B::Completed(o) => bail!(
            "git diff failed or exceeded {DIFF_CAP} bytes: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        B::TimedOut => bail!("git diff ran over {}s", DIFF_TIMEOUT.as_secs()),
        B::SpawnFailed => bail!("git diff could not start"),
    }
}

/// What `<branch|PR>` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Pr(u64),
    Branch(String),
}

/// Private ref the named head is fetched into.
const PROVISIONAL_REF: &str = "refs/aida/provisional/head";

/// PURE: `None` when an operator may run the provisional promote.
pub(crate) fn operator_refusal(
    operator_present: bool,
    headless: bool,
    lane: bool,
    role: &str,
    reason: &str,
) -> Option<String> {
    if !crate::pr_emergency_land::operator_allowed(operator_present, headless, lane, role) {
        return Some(
            "`aida dev provisional` replaces the binary every session runs, so only an operator \
             may run it: from a terminal or an operator-attributed deputy job. Lanes, headless \
             runs and implementer/reviewer sessions are refused. Nothing was changed."
                .into(),
        );
    }
    reason.trim().is_empty().then(|| {
        "--reason must say why this head runs live before review. Nothing was changed.".into()
    })
}

/// PURE: a PR number (`4615` or `#4615`) or a branch name.
pub(crate) fn parse_target(raw: &str) -> Result<Target> {
    let raw = raw.trim();
    let digits = raw.strip_prefix('#').unwrap_or(raw);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Target::Pr(
            digits.parse().context("PR number out of range")?,
        ));
    }
    let bad = raw.is_empty()
        || raw.starts_with('-')
        || raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || ":^~?*[\\".contains(c));
    ensure!(!bad, "`{raw}` is neither a PR number nor a branch name");
    Ok(Target::Branch(raw.to_string()))
}

/// PURE: `None` when `--expect-head` (required for a PR) is exactly the
/// resolved head, so the head cannot move between review and swap.
pub(crate) fn expect_head_refusal(pr: bool, expect: Option<&str>, head: &str) -> Option<String> {
    match expect.map(str::trim) {
        None if !pr => None,
        None => Some("a PR target needs --expect-head <full SHA you reviewed>".into()),
        Some(e) if e.len() == 40 && e.eq_ignore_ascii_case(head.trim()) => None,
        Some(e) => Some(format!("--expect-head {e} is not the resolved head {head}")),
    }
}

/// Checks `--expect-head`, shows the resolved head, then builds and promotes.
pub(crate) fn promote_expected(
    layout: &crate::dev_build::DevLayout,
    marker: &ProvisionalMarker,
    expect: Option<&str>,
    steps: &mut dyn crate::dev_build::BuildSteps,
    out: &mut dyn std::io::Write,
) -> Result<crate::dev_build::BuildOutcome> {
    if let Some(why) = expect_head_refusal(marker.pr.is_some(), expect, &marker.head) {
        bail!("refusing the provisional promote: {why}. Nothing was changed.");
    }
    use std::io::Write as _;
    writeln!(
        out,
        "Resolved head: {} (promoting this commit)",
        marker.head
    )?;
    let opts = crate::dev_build::DevBuildOptions::default();
    crate::dev_build::run_dev_build_with(layout, &opts, Some(marker), steps, out)
}

/// PURE: the line `aida dev status` shows first while live is provisional.
pub(crate) fn status_line(m: &ProvisionalMarker) -> String {
    let what = match (m.pr, m.branch.as_deref()) {
        (Some(pr), Some(b)) => format!("PR #{pr} ({b})"),
        (Some(pr), None) => format!("PR #{pr}"),
        (None, Some(b)) => format!("branch {b}"),
        (None, None) => "an unreviewed head".to_string(),
    };
    // trace:STORY-3148 | ai:claude
    let over = m.override_reason.as_deref().map_or(String::new(), |r| {
        format!(" Authority-code override: {}.", r.trim())
    });
    format!(
        "PROVISIONAL:  live runs {what} at {}, not a landed main; promoted by {} at {}: {}.{over} \
         `aida dev rollback` restores the previous build.",
        &m.head[..m.head.len().min(12)],
        m.operator,
        m.at,
        m.reason.trim()
    )
}

/// The fresh checkout a provisional build of `primary` is made in; its live
/// record names this tree. trace:STORY-3148 | ai:claude
pub(crate) fn provisional_tree(primary: &Path) -> std::path::PathBuf {
    primary.join("target").join("provisional").join("src")
}

fn git_command(repo: &Path, args: &[&str]) -> std::process::Command {
    let mut cmd = aida_core::git_ops::host_git_command(repo);
    cmd.args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::null());
    cmd
}

fn run(mut cmd: std::process::Command, what: &str) -> Result<String> {
    let out = cmd.output().with_context(|| format!("running {what}"))?;
    if !out.status.success() {
        bail!(
            "{what} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    run(git_command(repo, args), &format!("git {}", args.join(" ")))
}

fn operator_label(env: &aida_core::exec_context::Environment) -> String {
    let user = env.var("USER").unwrap_or("unknown").to_string();
    match env.var(crate::gate::kernel_deps::DEPUTY_JOB_ENV) {
        Ok(job) if !job.is_empty() => format!("{user} (deputy job {job})"),
        _ => user,
    }
}

pub(crate) fn handle(
    raw_target: &str,
    reason: &str,
    expect: Option<&str>,
    override_reason: Option<&str>,
) -> Result<()> {
    let env = aida_core::exec_context::Environment::capture();
    if let Some(why) = operator_refusal(
        crate::pr_service::ship_interactive_tty(),
        env.var("AIDA_HEADLESS").unwrap_or("") == "1",
        env.var("AIDA_CONTAINMENT_POSTURE").unwrap_or("") == "native",
        &crate::role::effective_role(),
        reason,
    ) {
        bail!("{why}");
    }
    // trace:STORY-3148 | ai:claude
    if let Some(why) = diff_class_refusal(&Ok(Vec::new()), override_reason) {
        bail!("{why}");
    }
    let target = parse_target(raw_target)?;
    let primary = crate::find_main_worktree_root()?;
    ensure!(
        aida_core::seat_clone_detect::seat_clone_root(&primary).is_none(),
        "`aida dev provisional` runs from the operator checkout, never a lane clone"
    );
    let (src, pr, branch) = match &target {
        Target::Pr(n) => (
            crate::session_start::pr_head_remote_ref(&primary, *n),
            Some(*n),
            crate::pr_lookup::pr_head_branch(&primary, *n),
        ),
        Target::Branch(b) => {
            git(&primary, &["check-ref-format", "--branch", b])?;
            (format!("refs/heads/{b}"), None, Some(b.clone()))
        }
    };
    let refspec = format!("+{src}:{PROVISIONAL_REF}");
    let mut fetch = git_command(&primary, &["fetch", "--no-tags", "origin", &refspec]);
    {
        use aida_core::git_ops::RemoteCredentialsExt as _;
        fetch
            .env("GIT_TERMINAL_PROMPT", "0")
            .remote_credentials(&primary, "origin");
    }
    run(fetch, "git fetch origin")?;
    let head = git(
        &primary,
        &[
            "rev-parse",
            "--verify",
            &format!("{PROVISIONAL_REF}^{{commit}}"),
        ],
    )?;
    // Before any build or promote side effect. trace:STORY-3148 | ai:claude
    if let Some(why) = diff_class_refusal(&changed_paths(&primary, &head), override_reason) {
        bail!("refusing the provisional promote: {why}");
    }
    // Serialise with `aida dev build` and the scheduled promote.
    let _lock = crate::dev_build::try_checkout_build_lock(&primary)?
        .context("build in progress in the primary checkout")?;
    // A fresh checkout of exactly `head`: never a PR checkout's own state.
    let tree = provisional_tree(&primary);
    let base = primary.join("target").join("provisional");
    let tree_arg = tree.display().to_string();
    let _ = git(&primary, &["worktree", "remove", "--force", &tree_arg]);
    if tree.exists() {
        std::fs::remove_dir_all(&tree).with_context(|| format!("clearing {tree_arg}"))?;
    }
    let _ = git(&primary, &["worktree", "prune"]);
    git(&primary, &["worktree", "add", "--detach", &tree_arg, &head])?;
    let layout = crate::dev_build::DevLayout {
        repo: tree.clone(),
        target_dir: base.join("target"),
        live_dir: crate::dev_build::default_live_dir()?,
        link_dir: crate::dev_build::default_link_dir()?,
    };
    layout.check_live_outside_target()?;
    let marker = ProvisionalMarker {
        pr,
        branch,
        head,
        operator: operator_label(&env),
        reason: reason.trim().to_string(),
        at: chrono::Utc::now().to_rfc3339(),
        override_reason: override_reason.map(|r| r.trim().to_string()),
    };
    let steps = &mut crate::dev_build::RealSteps;
    let result = promote_expected(&layout, &marker, expect, steps, &mut std::io::stdout());
    let _ = git(&primary, &["worktree", "remove", "--force", &tree_arg]);
    let outcome = result?;
    println!("{}", status_line(&marker));
    // trace:STORY-3148 | ai:claude
    if outcome == crate::dev_build::BuildOutcome::Promoted {
        println!("{RESTART_NOTICE}");
    }
    Ok(())
}
