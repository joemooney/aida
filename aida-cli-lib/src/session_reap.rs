//! Session reap — the substrate-state-driven cleanup pass for sessions that
//! have genuinely finished.
//!
//! A scoped implementer session cannot tear down its own worktree (it is the
//! live cwd — `aida session end` correctly refuses), so a headless agent that
//! exits when its work lands leaves an orphaned worktree + lease + branch
//! behind and every spec boundary needs a human. This pass closes that gap for
//! the unambiguous case.
//!
//! # The reapable predicate
//!
//! A session is reapable when ALL of the following hold:
//!   1. its spec is **Done or Completed** — the agent already reported "finished"
//!      through AIDA (`aida queue done`, a merge auto-bump, …);
//!   2. its branch is **merged** — either an ancestor of the default branch or a
//!      forge-reported merged PR (the squash case), with zero unique unmerged
//!      commits;
//!   3. its process has **EXITED** — proven from the lease's recorded pids plus
//!      the live-process probe, not guessed.
//!
//! # The hard boundaries
//!
//! * **No terminal scraping.** Completion is read from substrate state only —
//!   spec status, branch-merged-ness, process liveness. Inferring "done" from
//!   what a terminal printed is the same fragility class as acting on unreliable
//!   session-state signals, one layer up.
//! * **No force-kill.** A session whose process is still ALIVE is left entirely
//!   untouched — its worktree is its cwd, and closing a live interactive agent is
//!   the operator's job, never AIDA's. Detect-and-leave, never terminate.
//! * **Doctor's merged-worktree safety checks are reused verbatim.** The final gate is the
//!   `classify_agent_worktree` predicate used by doctor's merged-agent-worktrees
//!   healer, so dirty worktrees and unique unmerged commits are never removed.
//!
//! Anything that is not provably reapable is SKIPPED with a reason — the pass
//! defaults to preserve.
//
// trace:TASK-1177 | ai:claude

use crate::{
    attributable_live_sessions, forge, inspector_pids, lease_has_durable_owner,
    lease_owner_unknown, worktree,
};
use anyhow::Result;
use colored::Colorize;

use crate::doctor_cmd::{
    branch_content_fully_landed, branch_paths_match_default, classify_agent_worktree,
    AgentWorktreeFacts, AgentWorktreeVerdict,
};
use crate::status_prs::collect_unshipped_work_items_bounded;
use crate::{
    active_worktree_paths, agent_registry, aggregate_session_activity_into_roles, awaiting_you,
    collect_unshipped_work_items, confirm, current_user_id, detect_distributed_store_from,
    detect_merged_pr_for_branch_via_forge, extract_referenced_spec_ids_from_commit,
    extract_spec_ids_from_commit, find_project_root, is_plan_commit_subject, lease_path,
    lease_recorded_owner, leases, list_leases, load_dispenser, mailbox_store,
    main_worktree_root_from, process_probe, resolve_default_branch_ref, run,
    salvage_worktree_patch, session_activity_path, session_manifest, worktree_dirty_entries,
    worktree_is_active, worktree_is_locked, worktree_pool_global_hooks, PrLookup, SessionLease,
};
use aida_core::liveness::{LeaseState, StaleLeaseRecovery};
use aida_core::{RequirementStatus, Storage};
use std::collections::{HashMap, HashSet};
use std::{io::IsTerminal, time::Instant};

/// The reap verdict for one session lease. `Reap` carries the reason the pass
/// judged it finished; `Skip` carries the strongest objection.
// trace:TASK-1177 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReapVerdict {
    /// Spec finished + branch merged + process exited + worktree safe → reap.
    Reap(String),
    /// At least one gate failed → leave everything exactly as it is.
    Skip(String),
}

impl ReapVerdict {
    fn reason(&self) -> &str {
        match self {
            ReapVerdict::Reap(r) | ReapVerdict::Skip(r) => r,
        }
    }
}

/// Pure inputs to the reapable predicate — every probe result gathered once per
/// lease by the scanner. Keeping the predicate pure (no git / store / process
/// probes) makes the whole matrix unit-testable without a repo, a store, or a
/// real process.
// trace:TASK-1177 | ai:claude
#[derive(Debug, Clone)]
pub(crate) struct ReapFacts {
    /// True when the lease's scope resolves to a spec whose status is Done or
    /// Completed. A scope that resolves to no spec (a generic
    /// `harness-worktree` lease, a PR-review scope, …) is NOT finished — the
    /// pass has no completion signal for it and leaves it alone.
    pub spec_finished: bool,
    /// BUG-2206: true for an attested-reviewer lease (scope `PR-N`) whose PR
    /// the forge reports MERGED or CLOSED, and whose review branch holds no
    /// commit past the recorded PR head (TASK-2095). A PR scope has no spec, so this is
    /// its completion signal; the review branch is a local copy of the PR
    /// head, so the merge gate does not apply to it.
    // trace:TASK-1955 | ai:claude (BUG-2206)
    pub review_pr_terminal: bool,
    /// True when the session's process is gone: every recorded pid is absent
    /// from the process table, or a normal worktree lease is Dormant with no
    /// recorded pid and no live agent process sits inside the worktree.
    pub process_exited: bool,
    /// True when `git worktree list --porcelain` reports a `locked` line for the
    /// worktree — operator-protected, never removed.
    pub locked: bool,
    /// True when the session has no worktree, or its worktree's HEAD is
    /// checked out on the lease's branch. A detached HEAD or a different
    /// branch means the merge facts (probed on the lease branch) say nothing
    /// about the commits the worktree actually holds — keep it.
    // trace:BUG-1657 | ai:claude
    pub head_on_branch: bool,
    /// `Some(reason)` when the lease branch is checked out in a registered
    /// worktree other than the lease's own (e.g. the worktree was moved and
    /// the lease path is stale), or the worktree listing cannot be read. The
    /// branch delete would orphan that live checkout — keep the session.
    // trace:BUG-1657 | ai:claude
    pub branch_checked_out_elsewhere: Option<String>,
    /// The worktree-GC safety facts, fed to the very same classifier
    /// doctor's merged-agent-worktrees healer uses for dirty / merged / unique-commit gates.
    pub worktree: AgentWorktreeFacts,
}

/// Should this finished-but-still-live session be NOTIFIED that it is safe to
/// exit? True in exactly the interactive near-miss the NOTIFY slice speaks to:
/// a session that would be reapable *were its process not still running* —
/// clean, unlocked, spec finished, branch merged (the shared classifier's
/// `Removable` verdict) — but whose process is ALIVE, so the reap pass correctly
/// leaves it in place (it owns its worktree as its cwd; AIDA never force-closes
/// it). The message tells the human/agent at that prompt "your spec merged, you
/// are free to exit; the worktree reaps on the next pass once you do."
///
/// Pure over the same pre-gathered facts as [`classify_session_reap`], for the
/// same reason: the whole matrix is unit-testable without a repo or a process.
/// The scan gates this on the session actually holding a worktree (an advisory,
/// worktree-less lease has nothing to exit for).
// trace:FR-284 | ai:claude
pub(crate) fn session_should_notify(facts: &ReapFacts) -> bool {
    !facts.worktree.dirty
        && !facts.locked
        && facts.head_on_branch
        && facts.branch_checked_out_elsewhere.is_none()
        && facts.spec_finished
        // The load-bearing distinction from a reap: the process is STILL ALIVE.
        && !facts.process_exited
        && matches!(
            classify_agent_worktree(&facts.worktree),
            AgentWorktreeVerdict::Removable(_)
        )
}

/// The reapable predicate. Removal requires ALL of: clean worktree, unlocked,
/// process exited, spec finished, and the worktree-GC classifier's own
/// `Removable` verdict (positive merge signal + zero unique unmerged commits).
///
/// The order is deliberate — the reason names the strongest objection:
/// uncommitted work first (costliest to lose), then operator protection, then
/// the liveness boundary (never touch a running session), then the completion
/// signal, then the shared merge/unique-commit gate.
// trace:TASK-1177 | ai:claude
pub(crate) fn classify_session_reap(facts: &ReapFacts) -> ReapVerdict {
    if facts.worktree.dirty {
        return ReapVerdict::Skip("uncommitted changes present — never auto-removed".to_string());
    }
    if facts.locked {
        return ReapVerdict::Skip("worktree is locked — operator-protected".to_string());
    }
    // trace:BUG-1657 | ai:claude
    if !facts.head_on_branch {
        return ReapVerdict::Skip(
            "worktree is not checked out on its session branch (detached or switched) — \
             operator decision"
                .to_string(),
        );
    }
    // trace:BUG-1657 | ai:claude
    if let Some(reason) = &facts.branch_checked_out_elsewhere {
        return ReapVerdict::Skip(reason.clone());
    }
    // HARD BOUNDARY: a live session owns its worktree as its cwd. Leave it
    // running and leave its tree in place — AIDA never force-closes an agent.
    if !facts.process_exited {
        return ReapVerdict::Skip(
            "its process is still running — left untouched (never force-closed)".to_string(),
        );
    }
    // trace:TASK-1955 | ai:claude (BUG-2206)
    if facts.review_pr_terminal {
        return ReapVerdict::Reap("reviewed PR is merged or closed, process exited".to_string());
    }
    if !facts.spec_finished {
        return ReapVerdict::Skip("its spec is not finished (needs Done or Completed)".to_string());
    }
    match classify_agent_worktree(&facts.worktree) {
        AgentWorktreeVerdict::Removable(reason) => {
            ReapVerdict::Reap(format!("spec finished, process exited, {reason}"))
        }
        // trace:BUG-1719 | ai:codex
        AgentWorktreeVerdict::Keep { reason, .. } => ReapVerdict::Skip(reason),
    }
}

/// Has the session that minted this lease genuinely exited?
///
/// Three independent substrate signals must agree, and every one of them is a
/// state read — none of them looks at what a terminal printed:
///   * `owner_gone` — the [`aida_core::liveness::lease_owner_process_gone`]
///     tri-state over the lease's recorded pids. `None` (no pid was ever
///     recorded) normally means liveness is *undeterminable*, except for a
///     Dormant worktree lease where the shared session/status view has already
///     found no live process backing it.
///   * `lease_state` — the same `● live / ⚠ STALE` verdict `aida ps` renders.
///   * `worktree_has_live_process` — a live agent process whose cwd sits in the
///     worktree, even if it holds no lease of its own.
///
/// Pure so the matrix is testable without spawning or killing a process.
// trace:TASK-1177 | ai:claude
pub(crate) fn session_process_exited(
    lease_state: LeaseState,
    owner_gone: Option<bool>,
    worktree_has_live_process: bool,
) -> bool {
    // trace:BUG-2425 | ai:codex
    if lease_state == LeaseState::Unknown {
        return false;
    }
    // BUG-1121: a Dormant normal worktree lease with no recorded pid is the
    // same no-live-process state `aida status <spec>` reports as safe to clear.
    // There is no pid to force-close, so reap may proceed once the worktree and
    // merge gates also pass.
    if lease_state == LeaseState::Dormant && owner_gone.is_none() && !worktree_has_live_process {
        return true;
    }
    owner_gone == Some(true)
        && !matches!(lease_state, LeaseState::Live)
        && !worktree_has_live_process
}

/// What the pass may do with a lease held on a protected checkout or branch.
// trace:BUG-2197 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProtectedLeaseVerdict {
    /// Every recorded pid is provably dead: release the lease file only.
    Release(String),
    /// No pid recorded: unknown owner. Release only on explicit request.
    UnknownOwner(String),
    /// Leave the lease exactly as it is.
    Keep(String),
}

/// Classify a lease on the protected floor. The checkout itself is never a
/// removal target, so the only question is whether the LEASE may go, and the
/// only evidence accepted is the lease's own recorded pids: whoever happens to
/// be running inside the main checkout (including the inspecting process) says
/// nothing about who owns the lease. Pids recorded on another host cannot be
/// probed here, and a worktree-less advisory lease (`aida claim` /
/// `aida review`) keeps its own lifecycle.
// trace:BUG-2197 | ai:claude
pub(crate) fn classify_protected_lease(
    has_worktree: bool,
    same_host: bool,
    owner: aida_core::liveness::RecordedLeaseOwner,
) -> ProtectedLeaseVerdict {
    use aida_core::liveness::RecordedLeaseOwner;
    const FLOOR: &str = "protected checkout/branch — never reaped";
    if !has_worktree {
        return ProtectedLeaseVerdict::Keep(FLOOR.to_string());
    }
    if !same_host {
        return ProtectedLeaseVerdict::Keep(format!(
            "{FLOOR}; lease was taken on another host, its pids cannot be checked here"
        ));
    }
    match owner {
        RecordedLeaseOwner::Dead => ProtectedLeaseVerdict::Release(
            "protected checkout — its recorded agent process is dead; lease released, checkout untouched"
                .to_string(),
        ),
        RecordedLeaseOwner::Unrecorded => ProtectedLeaseVerdict::UnknownOwner(
            "unknown owner — lease records no durable owner pid (neither live nor dead); \
             release with --release-unknown-owner"
                .to_string(),
        ),
        RecordedLeaseOwner::NotProvablyDead => ProtectedLeaseVerdict::Keep(format!(
            "{FLOOR}; a recorded pid is alive or cannot be proven dead"
        )),
    }
}

/// Branches the pass will never delete, whatever else holds. A session lease
/// pointing at one of these is a bookkeeping oddity, not a disposable branch.
const PROTECTED_BRANCHES: &[&str] = &["main", "master", "aida-store", "HEAD"];

/// Is `branch` off-limits for deletion? Matches the protected set by name and
/// treats any ref carrying the store branch name (e.g. a mirror-tracking
/// `gitlab/aida-store`) as protected too.
// trace:TASK-1177 | ai:claude
fn branch_is_protected(branch: &str, default_ref: Option<&str>) -> bool {
    let branch = branch.trim();
    if branch.is_empty() {
        return false;
    }
    if PROTECTED_BRANCHES
        .iter()
        .any(|p| p.eq_ignore_ascii_case(branch))
    {
        return true;
    }
    if branch
        .rsplit('/')
        .next()
        .map(|tail| tail.eq_ignore_ascii_case("aida-store"))
        .unwrap_or(false)
    {
        return true;
    }
    default_ref
        .and_then(|r| r.rsplit('/').next())
        .map(|tail| tail.eq_ignore_ascii_case(branch))
        .unwrap_or(false)
}

/// BUG-2143: the branch the reap reasons about for `lease`. A lease that holds
/// no worktree owns no branch: a claim/review lease that recorded the primary
/// checkout's protected branch (`main`) has nothing on disk to protect, so it
/// is treated as branchless — reapable once its spec is finished and its
/// process is gone — and the reap never touches that protected ref.
// trace:BUG-2143 | ai:claude
pub(crate) fn reap_branch<'a>(lease: &'a SessionLease, default_ref: Option<&str>) -> &'a str {
    let branch = lease.branch.trim();
    if lease.worktree_path.as_os_str().is_empty() && branch_is_protected(branch, default_ref) {
        ""
    } else {
        branch
    }
}

/// BUG-2143: the lease as the reap reasons about it. An ADVISORY lease (`aida
/// claim` / `aida review`) whose recorded path is blank or IS the project root
/// (`aida claim X --worktree .`) owns no tree: it is viewed as worktree-less, so
/// a dead claim on a finished spec is reapable (the lease is ended) and the
/// reap never touches the primary checkout.
// trace:BUG-2143 | ai:claude
pub(crate) fn reap_view(lease: &SessionLease, project_root: &std::path::Path) -> SessionLease {
    let mut view = lease.clone();
    if (view.claim_verb || view.review_verb) && !view.worktree_path.as_os_str().is_empty() {
        let canon = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        if view.worktree_path.to_string_lossy().trim().is_empty()
            || canon(&view.worktree_path) == canon(project_root)
        {
            view.worktree_path = std::path::PathBuf::new();
        }
    }
    view
}

/// One row of the reap report — a session the pass considered, with the verdict
/// it reached and (after execution) what actually happened to it.
// trace:TASK-1177 | ai:claude
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ReapRow {
    /// Lease id (the session id `aida ps` / `aida session leases` print).
    pub session: String,
    /// The lease's scope — normally the spec id.
    pub scope: String,
    /// Worktree path, or empty for an advisory (worktree-less) lease.
    pub worktree: String,
    /// Branch the worktree is on, or empty.
    pub branch: String,
    /// `reap` or `skip`.
    pub verdict: &'static str,
    /// Why.
    pub reason: String,
    /// Whether the lease's scope resolved to a finished spec. Drives the human
    /// report's noise filter: a skipped session whose spec IS finished is a
    /// near-miss worth naming; one whose scope isn't even a finished spec is
    /// just an ordinary in-flight session and is summarized as a count.
    pub spec_finished: bool,
    /// The branch tip commit the merge and content proofs were run against.
    /// The reap deletes the branch only while it still points here.
    // trace:BUG-1657 | ai:claude
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_tip: Option<String>,
    /// What the execution leg did. `None` on a scan-only / dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// STORY-1843 C2: an earlier end of this session was refused to keep its
    /// tree's mail (the lease is stamped `ending_retained_at`). A reap
    /// retries that end; the reason says so.
    // trace:STORY-1843 | ai:claude
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ending_retained: bool,
}

/// One finished-but-live session the pass will NOTIFY (FR-284 NOTIFY slice). A
/// session in this list is also present in `skipped` (its process is alive, so
/// it is not reapable) — this is the subset worth telling "you are free to exit".
// trace:FR-284 | ai:claude
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct NotifyRow {
    /// Lease id (the session id `aida ps` prints).
    pub session: String,
    /// The lease's scope — the finished spec.
    pub scope: String,
    /// Lease owner (git identity captured at session-start), recorded for the
    /// report; the mailbox recipient is resolved at write time.
    pub owner: String,
    /// Worktree the live session sits in.
    pub worktree: String,
    /// Branch the worktree is on.
    pub branch: String,
    /// What the execution leg did — `Some("notified …")` / `Some("already
    /// notified …")`, or `None` on a scan-only / dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// The machine-readable pass result.
// trace:TASK-1177 | ai:claude
#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct ReapReport {
    /// Clone teardown owns these caches for this pass, including when it refuses.
    #[serde(skip)]
    pub clone_cache_names: std::collections::HashSet<std::ffi::OsString>,
    /// Spec-linked branches ahead of main with no open PR and no live lease.
    /// Reported alongside reap state so `aida session reap` never removes or
    /// ignores work that still needs a PR/recovery drive.
    // trace:STORY-1043 | ai:codex
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unshipped_work: Vec<awaiting_you::UnshippedWorkItem>,
    pub reapable: Vec<ReapRow>,
    pub skipped: Vec<ReapRow>,
    /// Finished sessions whose process is still alive — left in place, but told
    /// (once) via a mailbox FYI that their spec merged and they may exit.
    // trace:FR-284 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notifiable: Vec<NotifyRow>,
    /// Leases on a protected checkout (the main checkout, the store tree, a
    /// protected branch) whose recorded pids are all provably dead. Never
    /// reaped: only the lease file is released, the checkout is untouched.
    // trace:BUG-2197 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub releasable: Vec<ReapRow>,
    /// Leases on a protected checkout with no durable owner: unknown owner,
    /// neither live nor dead. Released only with `--release-unknown-owner`.
    // trace:BUG-2197 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_owner: Vec<ReapRow>,
    /// CHAIN slice (TASK-1179): the next queued spec's display id, set only
    /// after the pass actually reaped ≥1 session AND a next spec is queued.
    /// Suggest-only — the operator runs the launch; the reap pass never spawns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_up: Option<String>,
    /// Seat-clone base pins in main that no `clone` lease accounts for. A pin
    /// whose clone directory is gone is released on a real pass; one whose
    /// clone still exists is reported and kept for the operator.
    // trace:TASK-2053 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orphan_pins: Vec<crate::seat_clone::OrphanPin>,
}

/// Resolve every lease's scope to a spec status in ONE store open, so the pass
/// stays cheap even with a dozen leases. Returns an empty map when the project
/// has no distributed store (the legacy centralized layout is out of scope) —
/// with no completion signal available, nothing is finished and nothing reaps.
// trace:TASK-1177 | ai:claude
// Reads each scope from its stored YAML object (`get_requirement_by_spec_id`),
// never from the cache rows, so a reopened spec is never counted finished even
// when the cache is stale. trace:BUG-1670 | ai:claude
pub(crate) fn finished_scopes(
    project_root: &std::path::Path,
    scopes: &[String],
) -> HashSet<String> {
    resolve_scopes(project_root, scopes, true, |status| {
        matches!(
            status,
            RequirementStatus::Done | RequirementStatus::Completed
        )
    })
}

/// [`finished_scopes`] for any status predicate: the upper-cased scopes whose
/// stored spec object has a status `keep` accepts, in ONE store open.
// trace:STORY-1688 | ai:claude
pub(crate) fn scopes_with_status(
    project_root: &std::path::Path,
    scopes: &[String],
    keep: impl Fn(&RequirementStatus) -> bool,
) -> HashSet<String> {
    resolve_scopes(project_root, scopes, false, keep)
}

// `shared`: one store walk, only for session cleanup. trace:BUG-2860 | ai:claude
fn resolve_scopes(
    project_root: &std::path::Path,
    scopes: &[String],
    shared: bool,
    keep: impl Fn(&RequirementStatus) -> bool,
) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(store_path) = detect_distributed_store_from(project_root) else {
        return out;
    };
    let Ok(dispenser) = load_dispenser(&store_path) else {
        return out;
    };
    let Ok(inner) = aida_core::GitBackend::new(&store_path).map(|b| b.with_dispenser(dispenser))
    else {
        return out;
    };
    let cache_path = aida_core::CachedGitBackend::default_cache_path(&store_path);
    let Ok(backend) = aida_core::CachedGitBackend::with_inner(inner, &cache_path) else {
        return out;
    };
    let mut lookup = backend.inner().shared_spec_lookup();
    for scope in scopes {
        if scope.trim().is_empty() {
            continue;
        }
        let found = match shared {
            true => lookup(scope),
            false => aida_core::DatabaseBackend::get_requirement_by_spec_id(&backend, scope),
        };
        if let Ok(Some(req)) = found {
            if keep(&req.status) {
                out.insert(scope.to_ascii_uppercase());
            }
        }
    }
    out
}

// trace:STORY-1043 | ai:codex
fn requirement_summaries(project_root: &std::path::Path) -> Vec<aida_core::RequirementSummary> {
    let Some(store_path) = detect_distributed_store_from(project_root) else {
        return Vec::new();
    };
    let Ok(dispenser) = load_dispenser(&store_path) else {
        return Vec::new();
    };
    let Ok(inner) = aida_core::GitBackend::new(&store_path).map(|b| b.with_dispenser(dispenser))
    else {
        return Vec::new();
    };
    let cache_path = aida_core::CachedGitBackend::default_cache_path(&store_path);
    let Ok(backend) = aida_core::CachedGitBackend::with_inner(inner, &cache_path) else {
        return Vec::new();
    };
    backend
        .list_summaries(&aida_core::ListFilter::default())
        .unwrap_or_default()
}

/// Does `default_ref` carry a landed commit that names `spec` as delivered,
/// since `branch` forked from it? This is the batched-integration merge signal:
/// an integration PR squash-merges several specs' work into one commit whose
/// body lists one line per spec ending in `(SPEC-ID)`, so the spec's own
/// branch is never an ancestor of the default branch and never has a PR of its
/// own. Recognition reuses the merge-time completion parsers (subject trailer
/// plus body-line trailers) rather than a second grammar, and skips plan
/// commits, whose trailer names what a plan is FOR, not what shipped.
///
/// The search is bounded to commits after the branch's merge-base — a landing
/// commit for this branch's work cannot predate the fork. Returns the first
/// such commit — the landing point recency checks use — and `None` (no signal)
/// when there is none or on any git failure. This is a merge SIGNAL only;
/// content safety is proven separately before anything is removed.
// trace:BUG-1657 | ai:claude
// trace:BUG-1718 | ai:codex
// trace:TASK-1581 | ai:antigravity — absorbed the unused bool wrapper.
pub(crate) fn spec_landing_commit(
    project_root: &std::path::Path,
    default_ref: &str,
    branch: &str,
    spec: &str,
) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() || branch.trim().is_empty() {
        return None;
    }
    let run = |args: &[&str]| -> Option<String> {
        std::process::Command::new("git")
            .arg("-C")
            .arg(project_root)
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let Some(merge_base) = run(&[
        "merge-base",
        crate::git_arg_guard::END_OF_OPTIONS,
        default_ref,
        branch,
    ]) else {
        return None;
    };
    let merge_base = merge_base.trim();
    if merge_base.is_empty() {
        return None;
    }
    // `--grep` is a cheap literal pre-filter (it also matches longer ids that
    // share the prefix); the parsers below make the exact decision.
    let Some(log) = run(&[
        "log",
        "--format=%H%x00%B%x00",
        "--fixed-strings",
        "--regexp-ignore-case",
        &format!("--grep={spec}"),
        &format!("{merge_base}..{default_ref}"),
    ]) else {
        return None;
    };
    let mut commits = log.split('\0');
    let mut matches = Vec::new();
    while let (Some(sha), Some(message)) = (commits.next(), commits.next()) {
        let sha = sha.trim();
        let message = message.trim();
        if sha.is_empty()
            || message.is_empty()
            || is_plan_commit_subject(message.lines().next().unwrap_or(""))
        {
            continue;
        }
        if extract_spec_ids_from_commit(message)
            .into_iter()
            .chain(extract_referenced_spec_ids_from_commit(message))
            .any(|id| id.eq_ignore_ascii_case(spec))
        {
            matches.push(sha.to_string());
        }
    }
    // `git log` is newest-first; the landing is the oldest qualifying commit.
    matches.pop()
}

/// Is `worktree`'s HEAD a symbolic ref to `refs/heads/<branch>`? A detached
/// HEAD, another branch, an empty lease branch, or any git failure → `false`.
// trace:BUG-1657 | ai:claude
pub(crate) fn worktree_head_on_branch(worktree: &std::path::Path, branch: &str) -> bool {
    let branch = branch.trim();
    if branch.is_empty() {
        return false;
    }
    std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            String::from_utf8_lossy(&o.stdout).trim() == format!("refs/heads/{branch}")
        })
}

/// Does `git status` fail on a worktree directory that exists? A missing
/// directory is not unreadable (there is nothing left to lose in it).
// trace:BUG-1657 | ai:claude
pub(crate) fn worktree_status_unreadable(worktree: &std::path::Path) -> bool {
    if worktree.as_os_str().is_empty() || !worktree.exists() {
        return false;
    }
    // trace:BUG-1985 | ai:claude
    !aida_core::git_ops::host_git_command(worktree)
        .args(["status", "--porcelain"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The scan's dirty fact, failing closed: uncommitted entries, OR a status
/// that cannot be read on a directory that exists (unknown counts as dirty,
/// because the reap removes the worktree with force).
// trace:BUG-1657 | ai:claude
pub(crate) fn worktree_status_dirty(worktree: &std::path::Path) -> bool {
    worktree_status_unreadable(worktree) || !worktree_dirty_entries(worktree).is_empty()
}

/// Is `branch` checked out in a registered worktree OTHER than `lease_path`
/// whose directory exists? Reads `git worktree list --porcelain`. Returns the
/// keep reason, or `None` when no other live checkout holds the branch. A
/// listing that cannot be read fails closed (a keep reason). Entries whose
/// directories are gone (prunable) do not count — nothing lives there.
// trace:BUG-1657 | ai:claude
pub(crate) fn branch_checked_out_elsewhere(
    project_root: &std::path::Path,
    branch: &str,
    lease_path: &std::path::Path,
) -> Option<String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return None;
    }
    let Some(listing) = std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["worktree", "list", "--porcelain", "-z"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
    else {
        return Some("the worktree listing could not be read — operator decision".to_string());
    };
    let canon = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let lease_canon = (!lease_path.as_os_str().is_empty()).then(|| canon(lease_path));
    let want = format!("branch refs/heads/{branch}");
    let text = String::from_utf8_lossy(&listing.stdout);
    let mut path: Option<std::path::PathBuf> = None;
    // `-z` terminates each attribute with NUL and each entry with an extra NUL.
    for field in text.split('\0') {
        if let Some(p) = field.strip_prefix("worktree ") {
            path = Some(std::path::PathBuf::from(p));
        } else if field == want {
            let Some(p) = path.as_deref() else { continue };
            if p.exists() && lease_canon.as_deref() != Some(canon(p).as_path()) {
                return Some(format!(
                    "branch is checked out in another worktree at {}",
                    p.display()
                ));
            }
        } else if field.is_empty() {
            path = None;
        }
    }
    None
}

/// The scan's `head_on_branch` fact: no worktree, a worktree directory that
/// was removed by hand (no checkout left to be off-branch — the merge and
/// content proofs still gate removal), or a worktree checked out on `branch`.
// trace:BUG-1657 | ai:claude
pub(crate) fn session_head_on_branch(worktree: &std::path::Path, branch: &str) -> bool {
    worktree.as_os_str().is_empty()
        || !worktree.exists()
        || worktree_head_on_branch(worktree, branch)
}

/// Gather the merge facts for one session branch — the probes the shared
/// worktree classifier needs. `worth_probing` is "the spec is finished and the
/// process exited"; the dearer probes (trailer scan, forge lookup, content
/// comparison) only run when they could turn a skip into a reap. `pr_merged`
/// is the forge lookup, injected so fixture tests need no network.
///
/// The merge signals, in order: the branch is an ancestor of the default
/// branch; a landed commit names the spec in a trailer (batched integration);
/// the forge reports a merged PR for the branch. A signal with commits the
/// default branch lacks by ancestry still needs content proof — patch-id
/// equivalence, or every path the branch touched already identical on the
/// default branch.
///
/// A failed ancestry count is UNKNOWN, not zero: no merge signal is probed and
/// the session is kept.
// trace:TASK-1177 | ai:claude
// trace:BUG-1657 | ai:claude
#[cfg(test)]
pub(crate) fn gather_merge_facts(
    project_root: &std::path::Path,
    default_ref: Option<&str>,
    branch: &str,
    spec: &str,
    dirty: bool,
    worth_probing: bool,
    pr_merged: impl FnOnce(&str) -> bool,
) -> AgentWorktreeFacts {
    gather_merge_facts_pinned(
        project_root,
        default_ref,
        branch,
        spec,
        dirty,
        worth_probing,
        pr_merged,
    )
    .0
}

/// Resolve the LOCAL branch `branch` to its tip commit, spelled
/// `refs/heads/<branch>` so a tag or remote ref of the same name can never
/// shadow it. `None` when the branch does not exist or git fails.
// trace:BUG-1657 | ai:claude
pub(crate) fn resolve_local_branch_tip(
    project_root: &std::path::Path,
    branch: &str,
) -> Option<String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return None;
    }
    std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            crate::git_arg_guard::END_OF_OPTIONS,
            &format!("refs/heads/{branch}^{{commit}}"),
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|sha| !sha.is_empty())
}

/// [`gather_merge_facts`], also returning the branch tip commit every probe
/// was run against. The tip is resolved ONCE from `refs/heads/<branch>` and
/// every git probe then uses that commit id, so a same-named tag cannot shadow
/// the branch and the facts describe one fixed commit; the reap later deletes
/// the branch only if it still points there.
// trace:BUG-1657 | ai:claude
pub(crate) fn gather_merge_facts_pinned(
    project_root: &std::path::Path,
    default_ref: Option<&str>,
    branch: &str,
    spec: &str,
    dirty: bool,
    worth_probing: bool,
    pr_merged: impl FnOnce(&str) -> bool,
) -> (AgentWorktreeFacts, Option<String>) {
    let branch = branch.trim();
    let tip = resolve_local_branch_tip(project_root, branch);
    // A lease with no worktree and no branch has nothing on disk that could
    // carry unmerged work, so it counts as merged.
    let mut count_known = true;
    let (ancestor_of_main, unique_unmerged_commits) = match (branch.is_empty(), default_ref, &tip) {
        (true, _, _) => (true, 0),
        (false, Some(default_ref), Some(tip)) => {
            let n = std::process::Command::new("git")
                .arg("-C")
                .arg(project_root)
                .args(["rev-list", "--count", &format!("{default_ref}..{tip}")])
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<u32>()
                        .ok()
                });
            // Fail closed: an unreadable count must never read as "nothing
            // unique". trace:BUG-1657 | ai:claude
            count_known = n.is_some();
            (n == Some(0), n.unwrap_or(u32::MAX))
        }
        // Without a resolvable default ref or branch tip merged-ness cannot be
        // proven, and no signal (not even a forge-merged PR) may make it
        // removable. trace:BUG-1657 | ai:claude
        _ => {
            count_known = false;
            (false, u32::MAX)
        }
    };
    let worth_probing = worth_probing && count_known && !ancestor_of_main && !dirty;
    let probe = match (worth_probing, default_ref, tip.as_deref()) {
        (true, Some(default_ref), Some(tip)) => Some((default_ref, tip)),
        _ => None,
    };
    // BUG-1657: a spec landed through a batched integration PR has no merge
    // of its own branch and no PR of its own; the landing commit on the
    // default branch names it in a trailer instead. Local and cheap, so it
    // runs before (and can spare) the forge lookup.
    let landing_commit = probe
        .and_then(|(default_ref, tip)| spec_landing_commit(project_root, default_ref, tip, spec));
    let spec_trailer_on_main = landing_commit.is_some();
    // Only pay for the forge lookup when the cheap probes were inconclusive
    // (the squash-merge case) AND everything else already points at a reap.
    // The forge is asked by branch NAME; the content proof below still runs
    // against the pinned tip.
    let pr_merged = probe.is_some() && !spec_trailer_on_main && pr_merged(branch);
    // BUG-1287: a squash-merged branch's own commits keep a different SHA
    // from the squash commit forever, so `unique_unmerged_commits` stays
    // positive whether or not anything is unshipped. Only pay for the content
    // probe when it could change the verdict. BUG-1657: a batched squash folds
    // other specs' work into the same commit, so patch-ids never match; the
    // per-path probe proves every file the branch touched is already there.
    let merge_signal = pr_merged || spec_trailer_on_main;
    let content_fully_landed = match probe {
        Some((default_ref, tip)) if merge_signal && unique_unmerged_commits > 0 => {
            branch_content_fully_landed(project_root, default_ref, tip)
                || branch_paths_match_default(project_root, default_ref, tip)
        }
        _ => false,
    };
    (
        AgentWorktreeFacts {
            dirty,
            ancestor_of_main,
            pr_merged,
            unique_unmerged_commits,
            content_fully_landed,
            spec_trailer_on_main,
        },
        tip,
    )
}

/// Gather the facts for every session lease and classify each. Read-only: git
/// ancestry probes, a forge merged-PR lookup for the squash case, a store read,
/// and the process-liveness probe. Nothing is mutated here.
// trace:TASK-1177 | ai:claude
pub(crate) fn scan_reapable(project_root: &std::path::Path) -> ReapReport {
    // trace:TASK-3902 | ai:codex
    scan_reapable_with_events(project_root, false)
}

fn scan_reapable_with_events(
    project_root: &std::path::Path,
    emit_detected_events: bool,
) -> ReapReport {
    let mut report = scan_reapable_leases(project_root);
    let summaries = requirement_summaries(project_root);
    report.unshipped_work =
        collect_unshipped_work_items(project_root, &summaries, false, emit_detected_events);
    report
}

pub(crate) fn detect_unshipped_work(project_root: &std::path::Path, deadline: std::time::Instant) {
    let summaries = requirement_summaries(project_root);
    let (_, scan) = crate::forge_lookup::with_forge_lookup_deadline_at(Some(deadline), || {
        collect_unshipped_work_items_bounded(project_root, &summaries, false, true, Some(deadline))
    });
    if !scan.complete {
        println!(
            "Unshipped-work detection incomplete ({}/{} candidates scanned); continuing cleanup.",
            scan.scanned, scan.candidates
        );
    }
}

// trace:BUG-2626 | ai:codex
fn scan_reapable_leases(project_root: &std::path::Path) -> ReapReport {
    let _confirmation_sweep = crate::forge_confirmation::Sweep::new();
    scan_reapable_with(project_root, |pr| reap_pr_terminal(project_root, pr))
}

/// The reap scan for a preview (`aida gc`): the same classification, but no
/// PR-state lookup (it can fetch) and no detected-work events. Returns the PRs
/// whose state the scan asked for and was not told.
// trace:TASK-4324 | ai:claude
pub(crate) fn scan_reapable_preview(
    project_root: &std::path::Path,
) -> (ReapReport, std::collections::BTreeSet<u32>) {
    let asked = std::cell::RefCell::new(std::collections::BTreeSet::new());
    let mut report = scan_reapable_with(project_root, |pr| {
        asked.borrow_mut().insert(pr);
        None
    });
    let summaries = requirement_summaries(project_root);
    report.unshipped_work = collect_unshipped_work_items(project_root, &summaries, false, false);
    (report, asked.into_inner())
}

fn reap_pr_terminal(project_root: &std::path::Path, pr: u32) -> Option<bool> {
    crate::queue_cmd::review_pr_is_merged_or_closed(
        project_root,
        pr,
        &mut crate::network_retry::NoopSink,
    )
}

/// [`scan_reapable`] with the forge's PR-state lookup injected:
/// `pr_terminal(n)` is `Some(true)` when PR `n` is merged or closed, `None`
/// when unknown (never a reap).
// trace:TASK-1955 | ai:claude (BUG-2206)
pub(crate) fn scan_reapable_with(
    project_root: &std::path::Path,
    pr_terminal: impl Fn(u32) -> Option<bool>,
) -> ReapReport {
    let leases = list_leases(project_root);
    let mut report = ReapReport::default();
    report.orphan_pins = crate::seat_clone::orphan_pins(project_root); // trace:TASK-2053 | ai:claude
    if leases.is_empty() {
        return report;
    }

    let mut scan = lease_scanner(project_root, &leases, pr_terminal);
    for lease in &leases {
        scan(lease, &mut report);
    }
    report.reapable.sort_by(|a, b| a.scope.cmp(&b.scope));
    report.skipped.sort_by(|a, b| a.scope.cmp(&b.scope));
    report.notifiable.sort_by(|a, b| a.scope.cmp(&b.scope));
    report
}

// trace:BUG-2860 | ai:codex
fn clone_path(lease: &SessionLease) -> Option<&std::path::Path> {
    (lease.tree_kind == crate::seat_clone::TreeKind::Clone
        || crate::seat_clone::seat_clone_root(&lease.worktree_path).is_some())
    .then_some(&lease.worktree_path)
}

pub(crate) fn clone_cache_name(lease: &SessionLease) -> Option<std::ffi::OsString> {
    Some(clone_path(lease)?.file_name()?.to_owned())
}

// trace:BUG-2710 | ai:codex
fn lease_scanner<'a>(
    project_root: &'a std::path::Path,
    leases: &[SessionLease],
    pr_terminal: impl Fn(u32) -> Option<bool> + 'a,
) -> impl FnMut(&SessionLease, &mut ReapReport) + 'a {
    let default_ref = resolve_default_branch_ref(project_root);
    let live = process_probe::probe_live_claude_sessions();
    let active = active_worktree_paths(project_root);
    let now = chrono::Utc::now();
    let scopes: Vec<String> = leases.iter().map(|l| l.scope.clone()).collect();
    let finished = finished_scopes(project_root, &scopes);
    let project_canon = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let this_host = crate::coordination::hostname();

    move |lease, report| {
        let lease = &reap_view(lease, project_root);
        let has_worktree = !lease.worktree_path.as_os_str().is_empty();
        // HARD FLOOR: the main checkout and the store worktree are never reap
        // targets, however the rest of the facts read. A lease whose worktree
        // IS the project root (an in-place harness lease) would otherwise put
        // the whole checkout in the blast radius.
        let is_project_or_store_tree = has_worktree
            && (lease
                .worktree_path
                .canonicalize()
                .unwrap_or_else(|_| lease.worktree_path.clone())
                == project_canon
                || lease.branch.trim().eq_ignore_ascii_case("aida-store"));
        // Same floor for the branch: a lease pointing at a protected ref is
        // bookkeeping, not a disposable session branch.
        let branch = reap_branch(lease, default_ref.as_deref());
        let protected_branch = branch_is_protected(branch, default_ref.as_deref());
        if is_project_or_store_tree || protected_branch {
            // trace:BUG-2197 | ai:claude
            let verdict = classify_protected_lease(
                has_worktree,
                lease.hostname == this_host,
                lease_recorded_owner(lease),
            );
            let (verdict_label, reason) = match &verdict {
                ProtectedLeaseVerdict::Release(r) => ("release", r.clone()),
                ProtectedLeaseVerdict::UnknownOwner(r) => ("unknown-owner", r.clone()),
                ProtectedLeaseVerdict::Keep(r) => ("skip", r.clone()),
            };
            let row = ReapRow {
                session: lease.id.clone(),
                scope: lease.scope.clone(),
                worktree: lease.worktree_path.display().to_string(),
                branch: lease.branch.clone(),
                verdict: verdict_label,
                reason: ending_retained_note(lease, reason),
                spec_finished: finished.contains(&lease.scope.to_ascii_uppercase()),
                branch_tip: None,
                outcome: None,
                ending_retained: crate::leases::is_ending_retained(lease),
            };
            match verdict {
                ProtectedLeaseVerdict::Release(_) => report.releasable.push(row),
                ProtectedLeaseVerdict::UnknownOwner(_) => report.unknown_owner.push(row),
                ProtectedLeaseVerdict::Keep(_) => report.skipped.push(row),
            }
            return;
        }

        let spec_finished = finished.contains(&lease.scope.to_ascii_uppercase());

        // TASK-2053: a seat clone is judged from the sandboxed probe and the
        // forge, never from host git in the clone or main's branch refs.
        // Legacy MCP leases may default to Worktree for a physical clone.
        // trace:BUG-2473 | ai:codex
        // trace:TASK-2053 | ai:claude
        if let Some(path) = clone_path(lease) {
            if let Some(name) = path.file_name() {
                report.clone_cache_names.insert(name.to_owned());
            }
            let row = scan_clone_lease(project_root, lease, spec_finished, &live, &active, now);
            match row.verdict {
                "reap" => report.reapable.push(row),
                _ => report.skipped.push(row),
            }
            return;
        }

        // Liveness — the shipped detection, not a second notion. An advisory
        // lease's worktree path is empty, so the in-worktree probe is skipped
        // for it (an empty path would otherwise resolve against the cwd).
        let worktree_has_live_process =
            has_worktree && worktree_is_active(&lease.worktree_path, &active);
        let owner_gone = crate::leases::lease_owner_gone(lease);
        let process_exited = session_process_exited(
            leases::lease_state_for(lease, &live, now),
            owner_gone,
            worktree_has_live_process,
        );

        // Merge facts.
        let dirty = has_worktree && worktree_status_dirty(&lease.worktree_path);
        let (worktree, branch_tip) = gather_merge_facts_pinned(
            project_root,
            default_ref.as_deref(),
            branch,
            &lease.scope,
            dirty,
            spec_finished && process_exited,
            |branch| {
                matches!(
                    detect_merged_pr_for_branch_via_forge(project_root, branch),
                    PrLookup::Found(_)
                )
            },
        );

        // BUG-2206: a dead attested reviewer's PR is asked about only once its
        // process is gone. trace:TASK-1955 | ai:claude (BUG-2206)
        // TASK-2095: and only when the review branch holds nothing past the
        // PR head the review recorded (an unpushed fix-forward would be lost
        // with the branch), so the skipped merge gate loses no commit.
        // trace:TASK-1955 | ai:claude (TASK-2095)
        let review_pr_terminal = crate::gate::review_authority::review_pr_terminal_gate(
            process_exited,
            lease,
            || review_branch_within_pr_head(project_root, branch_tip.as_deref(), lease),
            &pr_terminal,
        );
        if crate::forge_lookup::forge_lookup_deadline().is_some_and(|end| Instant::now() >= end) {
            return;
        }
        let facts = ReapFacts {
            spec_finished,
            review_pr_terminal,
            process_exited,
            locked: has_worktree && worktree_is_locked(project_root, &lease.worktree_path),
            head_on_branch: session_head_on_branch(&lease.worktree_path, branch),
            branch_checked_out_elsewhere: branch_checked_out_elsewhere(
                project_root,
                branch,
                &lease.worktree_path,
            ),
            worktree,
        };

        let verdict = classify_session_reap(&facts);
        let row = ReapRow {
            session: lease.id.clone(),
            scope: lease.scope.clone(),
            worktree: lease.worktree_path.display().to_string(),
            branch: lease.branch.clone(),
            verdict: match verdict {
                ReapVerdict::Reap(_) => "reap",
                ReapVerdict::Skip(_) => "skip",
            },
            reason: ending_retained_note(lease, verdict.reason().to_string()),
            spec_finished: spec_finished || review_pr_terminal,
            branch_tip,
            outcome: None,
            ending_retained: crate::leases::is_ending_retained(lease),
        };
        // FR-284 NOTIFY: a finished + merged session whose process is STILL
        // ALIVE is the interactive near-miss — not reapable (it owns its cwd),
        // but worth telling "your spec merged, safe to exit". Gated on the
        // session actually holding a worktree; an advisory lease has nothing to
        // exit for. This session is also in `skipped` (its verdict is a Skip on
        // the liveness boundary); `notifiable` is the subset we message.
        // trace:FR-284 | ai:claude
        if has_worktree && session_should_notify(&facts) {
            report.notifiable.push(NotifyRow {
                session: lease.id.clone(),
                scope: lease.scope.clone(),
                owner: lease.owner.clone(),
                worktree: lease.worktree_path.display().to_string(),
                branch: lease.branch.clone(),
                outcome: None,
            });
        }

        match verdict {
            ReapVerdict::Reap(_) => report.reapable.push(row),
            ReapVerdict::Skip(_) => report.skipped.push(row),
        }
    }
}

/// Does the review branch hold nothing the reap would lose? True when its
/// tip is the recorded PR head or behind it, or when every commit on it is
/// already on `origin` (a fix-forward the reviewer pushed to the PR, or a
/// lease that recorded no PR head). An unpushed local commit keeps it.
// trace:TASK-1955 | ai:claude (TASK-2095, TASK-2108)
fn review_branch_within_pr_head(
    project_root: &std::path::Path,
    branch_tip: Option<&str>,
    lease: &SessionLease,
) -> bool {
    let Some(tip) = branch_tip else {
        return false;
    };
    let within_recorded = lease.pr_head_sha.as_deref().is_some_and(|pr_head| {
        aida_core::git_ops::is_ancestor(project_root, tip, pr_head).unwrap_or(false)
    });
    within_recorded || commits_outside_origin(project_root, tip) == Some(0)
}

/// How many commits reachable from `tip` are on no `origin` remote-tracking
/// ref; `None` when git cannot say (never read as zero).
// trace:TASK-1955 | ai:claude (TASK-2108)
fn commits_outside_origin(project_root: &std::path::Path, tip: &str) -> Option<u64> {
    let out = aida_core::git_ops::host_git_command(project_root)
        .args(["rev-list", "--count", tip, "--not", "--remotes=origin"])
        .output()
        .ok()?;
    out.status.success().then_some(())?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Execute the reap for ONE session: remove the worktree, delete the lease (and
/// its activity log / manifest companions), then delete the now-unused local
/// branch. Returns the human-readable outcome.
///
/// Re-checks dirtiness immediately before removal — anything that appeared since
/// the scan is salvaged to a patch and the worktree is left in place. The
/// removal itself goes through the shared teardown (pre-destroy cargo-clean hook
/// + worktree-pool deregistration) that the worktree-GC heal uses.
// trace:TASK-1177 | ai:claude
pub(crate) fn reap_one(
    project_root: &std::path::Path,
    lease: &SessionLease,
    checked_tip: Option<&str>,
) -> String {
    let store = project_root.join(".aida-store");
    let claim = review_claim_before_reap(project_root, &store, lease);
    let outcome = reap_one_with_clear_hooks(project_root, lease, checked_tip, || {}, || {});
    if let Some(claim) = claim.filter(|_| outcome.starts_with("reaped")) {
        if let Err(e) = crate::coordination::release_claim_receipt(&store, &claim) {
            eprintln!("Warning: claim release failed for {}: {e}", lease.scope);
        }
    }
    outcome
}

// trace:BUG-2970 | ai:codex
fn review_claim_before_reap(
    project_root: &std::path::Path,
    store: &std::path::Path,
    lease: &SessionLease,
) -> Option<crate::coordination::Claim> {
    use crate::coordination::{canonical_clone_path, claim_path, hostname, read_claim};

    if !lease.review_verb || !store.is_dir() || !aida_core::git_ops::has_remote(store, "origin") {
        return None;
    }
    let claim = read_claim(&claim_path(store, &lease.scope))?;
    let started_at = chrono::DateTime::parse_from_rfc3339(&claim.started_at).ok()?;
    // Review start writes the claim before the lease. Another review of the
    // same PR rewrites started_at, so a later timestamp identifies a successor.
    if !claim.review_verb
        || claim.scope != lease.scope
        || claim.host.is_empty()
        || claim.claim_id.is_none()
        || claim.host != hostname()
        || claim.clone_path != canonical_clone_path(project_root)
        || started_at > lease.started_at
    {
        return None;
    }
    let others = leases::list_leases_strict_all(project_root).ok()?;
    (!others
        .iter()
        .any(|other| other.id != lease.id && other.scope.eq_ignore_ascii_case(&lease.scope)))
    .then_some(claim)
}

// trace:BUG-1694 | ai:claude
fn reap_one_with_clear_hooks(
    project_root: &std::path::Path,
    lease: &SessionLease,
    checked_tip: Option<&str>,
    before_missing_worktree_clear: impl FnOnce(),
    after_final_registration_check: impl FnOnce(),
) -> String {
    let lease = &reap_view(lease, project_root);
    // Legacy clone detection must match the scan's sandboxed dispatch.
    // trace:BUG-2473 | ai:codex
    // trace:TASK-2053 | ai:claude
    if lease.tree_kind == crate::seat_clone::TreeKind::Clone
        || crate::seat_clone::seat_clone_root(&lease.worktree_path).is_some()
    {
        return reap_one_clone(project_root, lease, checked_tip);
    }
    let has_worktree = !lease.worktree_path.as_os_str().is_empty();
    let branch = reap_branch(lease, resolve_default_branch_ref(project_root).as_deref());

    // The scan proved a specific commit shipped. If the branch moved since
    // (or its tip was never pinned), those proofs say nothing about the new
    // commits — leave everything in place. trace:BUG-1657 | ai:claude
    if !branch.is_empty() && !branch_still_at(project_root, branch, checked_tip) {
        return format!("skipped — branch `{branch}` moved since the scan");
    }
    // The branch delete below does not refuse a branch checked out in another
    // worktree (e.g. the session's worktree was moved and the lease path is
    // stale), so re-check the live listing. trace:BUG-1657 | ai:claude
    if let Some(reason) = branch_checked_out_elsewhere(project_root, branch, &lease.worktree_path) {
        return format!("skipped — {reason}");
    }
    let worktree_missing = has_worktree && !lease.worktree_path.exists();

    if has_worktree && lease.worktree_path.exists() {
        // An unreadable status is not "clean": the teardown below forces
        // removal, so keep a tree whose contents cannot be checked.
        // trace:BUG-1657 | ai:claude
        if worktree_status_unreadable(&lease.worktree_path) {
            return "skipped — worktree status could not be read".to_string();
        }
        // Never destroy work that appeared between scan and reap.
        if !worktree_dirty_entries(&lease.worktree_path).is_empty() {
            let salvage =
                salvage_worktree_patch(project_root, &lease.scope, None, &lease.worktree_path)
                    .ok()
                    .flatten();
            return format!(
                "skipped — worktree became dirty since the scan{}",
                salvage
                    .map(|p| format!(" (salvage patch: {})", p.display()))
                    .unwrap_or_default()
            );
        }
        // BUG-2176: a legacy marker a pre-ledger reviewer left in its review
        // worktree is collected onto the gate ledger before the tree goes, or
        // the tree is kept. trace:TASK-1955 | ai:claude (BUG-2206)
        // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
        if let Some(pr) = crate::gate::review_authority::review_lease_pr(lease) {
            // An unrecorded reviewer draft lives only in this gitignored
            // tree; removing the tree would delete its findings.
            // trace:BUG-2684 | ai:claude
            if let Some(why) = crate::review_draft::unconsumed_draft_retention(&lease.worktree_path)
            {
                return format!("skipped — {why}");
            }
            match crate::merge_hold::preserve_review_worktree_holds(
                project_root,
                &lease.worktree_path,
                pr,
                lease.started_at.into(),
            ) {
                Ok(true) => {}
                Ok(false) => return format!("skipped — review tree still contains merge-hold markers for inspection (PR-{pr})"),
                Err(e) => return format!("skipped — could not preserve the PR-{pr} merge-hold marker ({e})"),
            }
        }
        if let Err(e) = aida_core::worktree_pool_destroy::teardown_worktree_path(
            project_root,
            &lease.worktree_path,
            &worktree_pool_global_hooks("pre_destroy"),
        ) {
            // A live process inside the tree keeps the whole session: lease,
            // worktree, and branch. trace:BUG-1947 | ai:claude
            if let Some(in_use) = e.downcast_ref::<aida_core::worktree_holders::WorktreeInUse>() {
                return format!("skipped — worktree {}", in_use.summary());
            }
            // Its mail could not be retired: the session is kept, ending-
            // retained, with its grant revoked. trace:STORY-1843 | ai:claude
            if let Some(refusal) =
                e.downcast_ref::<aida_core::mailbox_lifecycle::guard::RetentionRefusal>()
            {
                crate::mail_retention::keep_ending_retained(
                    &crate::lease_path(project_root, &lease.id),
                    refusal,
                );
                return format!(
                    "skipped — {}",
                    crate::mail_retention::refusal_lines(refusal).join("; ")
                );
            }
            return format!(
                "failed — could not remove worktree {}",
                lease.worktree_path.display()
            );
        }
    }

    release_lease_files(project_root, &lease.id);

    // Branch cleanup. The protected-ref floor is re-asserted here so the
    // destructive call can never be reached by a future caller that skipped
    // the scan's guard.
    if branch.is_empty()
        || branch_is_protected(branch, resolve_default_branch_ref(project_root).as_deref())
    {
        return "reaped — lease released".to_string();
    }
    // A worktree directory removed by hand leaves a prunable registration
    // behind; clear it so no dangling entry still names the deleted branch.
    // Scope removal to this lease path rather than a repo-wide prune so
    // another session's temporarily unavailable worktree keeps its registration.
    // trace:BUG-1657 trace:TASK-1543 | ai:antigravity
    if worktree_missing {
        // A decline is reported even when the path vanished again by the time
        // we return: the claim saw it occupied (or could not prove otherwise),
        // so the registration was kept. trace:BUG-1694 | ai:claude
        if clear_missing_worktree_registration(
            project_root,
            &lease.worktree_path,
            checked_tip,
            before_missing_worktree_clear,
            after_final_registration_check,
        ) == RegistrationClearOutcome::Declined
        {
            return "reaped — lease released (worktree path reappeared or safe removal of its \
                    registered index could not be confirmed; registration kept)"
                .to_string();
        }
    }
    if delete_branch_at(project_root, branch, checked_tip) {
        format!("reaped — worktree removed, lease released, branch `{branch}` deleted")
    } else {
        format!("reaped — worktree removed, lease released (branch `{branch}` kept: gone or moved)")
    }
}

/// The reap verdict for a seat clone, pure over the probe and the gates.
/// The cheap gates run first (liveness, then completion), so a live or
/// unfinished seat is never probed: a probe is two sandboxed git runs, and
/// every reap scan, interactive or from the drive loop and night shift,
/// visits every clone lease. Then the probe, in [`classify_session_reap`]'s
/// order (unreadable or uncommitted state, the branch, work origin lacks),
/// and last the merge signal (a merged PR on the forge: the clone's branch
/// is never in main).
// trace:TASK-2053 | ai:claude
pub(crate) fn classify_clone_reap(
    probe: impl FnOnce() -> crate::seat_clone::Probe,
    branch: &str,
    process_exited: bool,
    spec_finished: bool,
    merged: impl FnOnce() -> bool,
) -> ReapVerdict {
    if !process_exited {
        return ReapVerdict::Skip(
            "its process is still running — left untouched (never force-closed)".to_string(),
        );
    }
    if !spec_finished {
        return ReapVerdict::Skip("its spec is not finished (needs Done or Completed)".to_string());
    }
    let facts = match probe() {
        crate::seat_clone::Probe::Unknown(why) => {
            return ReapVerdict::Skip(format!("seat clone state could not be read ({why}) — kept"))
        }
        crate::seat_clone::Probe::HasSubmodules(reason) => return ReapVerdict::Skip(reason),
        crate::seat_clone::Probe::Known(facts) => facts,
    };
    if !facts.dirty.is_empty() {
        return ReapVerdict::Skip("uncommitted changes present — never auto-removed".to_string());
    }
    if facts.branch.as_deref() != Some(branch) {
        return ReapVerdict::Skip(
            "seat clone is not checked out on its session branch — operator decision".to_string(),
        );
    }
    if facts.unpushed > 0 {
        // trace:TASK-3858 | ai:codex
        return ReapVerdict::Skip(format!(
            "seat clone holds {} commit(s) origin does not have ({})",
            facts.unpushed,
            facts.unpushed_refs.join("; ") // trace:BUG-2224 | ai:claude
        ));
    }
    if !merged() {
        return ReapVerdict::Skip(format!("no merged PR found for `{branch}`"));
    }
    ReapVerdict::Reap(
        "spec finished, process exited, PR merged, nothing beyond origin in the seat clone"
            .to_string(),
    )
}

/// Legacy MCP leases have no branch. Read it inside the clone sandbox before
/// querying shipped heads; an unreadable or detached HEAD never grants cleanup.
// trace:BUG-2473 | ai:codex
fn clone_reap_branch(
    project_root: &std::path::Path,
    lease: &SessionLease,
) -> anyhow::Result<String> {
    if !lease.branch.trim().is_empty() {
        return Ok(lease.branch.clone());
    }
    let snapshot = crate::seat_clone::dispatch_snapshot(project_root, &lease.worktree_path)?;
    let branch =
        std::str::from_utf8(snapshot.split(|b| *b == 0).next().unwrap_or_default())?.trim();
    anyhow::ensure!(!branch.is_empty(), "seat clone has no session branch");
    anyhow::ensure!(
        !branch_is_protected(branch, resolve_default_branch_ref(project_root).as_deref()),
        "seat clone session branch is protected"
    );
    Ok(branch.to_owned())
}

/// Scan one `clone` lease. The row's `branch_tip` is the HEAD the probe saw;
/// [`reap_one_clone`] removes the clone only while HEAD is still there.
// trace:TASK-2053 | ai:claude
pub(crate) fn scan_clone_lease(
    project_root: &std::path::Path,
    lease: &SessionLease,
    spec_finished: bool,
    live: &[process_probe::LiveSession],
    active: &std::collections::HashSet<std::path::PathBuf>,
    now: chrono::DateTime<chrono::Utc>,
) -> ReapRow {
    let owner_gone = crate::leases::lease_owner_gone(lease);
    let process_exited = session_process_exited(
        leases::lease_state_for(lease, live, now),
        owner_gone,
        worktree_is_active(&lease.worktree_path, active),
    );
    // Preserve the cheap liveness/completion gates before any clone probe.
    // trace:BUG-2473 | ai:codex
    let resolved_branch = if process_exited && spec_finished {
        clone_reap_branch(project_root, lease)
    } else {
        Ok(lease.branch.clone())
    };
    let branch = resolved_branch.as_deref().unwrap_or(&lease.branch);
    let mut branch_tip = None;
    let mut checked_merge = false;
    let mut verdict = classify_clone_reap(
        || {
            if let Err(error) = &resolved_branch {
                return crate::seat_clone::Probe::Unknown(format!("{error:#}"));
            }
            // TASK-2110: a squash-merged PR's head counts as shipped.
            // trace:TASK-2110 | ai:claude
            let shipped = crate::seat_clone::merged_pr_heads(project_root, branch);
            let probe = crate::seat_clone::probe_observing_origin(
                project_root,
                &lease.worktree_path,
                &shipped,
            );
            if let crate::seat_clone::Probe::Known(facts) = &probe {
                branch_tip = facts.head.clone();
            }
            probe
        },
        branch,
        process_exited,
        spec_finished,
        || {
            checked_merge = true;
            matches!(
                detect_merged_pr_for_branch_via_forge(project_root, branch),
                PrLookup::Found(_)
            )
        },
    );
    // A closed PR at this tip takes precedence over a historical merge on the same branch.
    // trace:STORY-3059 | ai:codex
    if checked_merge {
        if let Some(reason) = clone_history_veto(project_root, lease, branch, branch_tip.as_deref())
        {
            verdict = ReapVerdict::Skip(reason);
        }
    }
    ReapRow {
        session: lease.id.clone(),
        scope: lease.scope.clone(),
        worktree: lease.worktree_path.display().to_string(),
        branch: branch.to_owned(),
        verdict: match verdict {
            ReapVerdict::Reap(_) => "reap",
            ReapVerdict::Skip(_) => "skip",
        },
        reason: ending_retained_note(lease, verdict.reason().to_string()),
        spec_finished,
        branch_tip,
        outcome: None,
        ending_retained: crate::leases::is_ending_retained(lease),
    }
}

/// The closed-unmerged exact-tip veto, shared by the scan and the reap.
/// `published` is claimed only when a live, bounded origin read shows the
/// branch at this tip; local tracking refs never establish it.
// trace:STORY-3059 | ai:claude
fn clone_history_veto(
    root: &std::path::Path,
    lease: &SessionLease,
    branch: &str,
    tip: Option<&str>,
) -> Option<String> {
    use crate::forge_observed::Observed;
    let unknown = || Some(format!("could not verify PR history for `{branch}` — kept"));
    let Some(sha) = tip else { return unknown() };
    match crate::forge::observe_terminal_branch(root, branch, sha, true) {
        Observed::Known(tip) if tip.matched => {
            let publication = if crate::seat_clone::origin_branch_at(root, branch, sha) {
                "published"
            } else {
                "publication unverified"
            };
            // Name the closed change so the operator can salvage it directly.
            // trace:STORY-3059 | ai:claude
            let change = match tip.number {
                Some(n) => format!("PR #{n} closed unmerged"),
                None => "closed PR".to_owned(),
            };
            Some(format!("{change} on branch `{branch}` ({publication}) is recoverable; manual recovery: see BUG-2755 / `aida session show {}`", lease.id))
        }
        Observed::Known(_) => None,
        _ => unknown(),
    }
}

/// STORY-1843 C2: lead a reap row's reason with the refused end, so an
/// ending-retained session never reads as ordinary in-flight work.
// trace:STORY-1843 | ai:claude
pub(crate) fn ending_retained_note(lease: &SessionLease, reason: String) -> String {
    if !crate::leases::is_ending_retained(lease) {
        return reason;
    }
    format!(
        "ending-retained (an earlier end was refused: {}); {reason}",
        lease
            .ending_retained_reason
            .as_deref()
            .unwrap_or("its mail could not be retained")
    )
}

/// Reap ONE seat clone: [`crate::seat_clone::destroy`] re-probes it, keeps it
/// (with a salvage patch) if work appeared or HEAD moved since the scan, and
/// otherwise removes the clone, its cargo target directory and its base pin.
/// The lease goes only once the clone is gone.
// trace:TASK-2053 | ai:claude
pub(crate) fn reap_one_clone(
    project_root: &std::path::Path,
    lease: &SessionLease,
    checked_tip: Option<&str>,
) -> String {
    let Some(tip) = checked_tip else {
        return "skipped — the scan recorded no HEAD for the seat clone".to_string();
    };
    // Resolve legacy empty branches again at the destructive boundary.
    // trace:BUG-2473 | ai:codex
    let branch = match clone_reap_branch(project_root, lease) {
        Ok(branch) => branch,
        Err(error) => return format!("skipped — seat clone branch could not be read ({error:#})"),
    };
    // trace:TASK-2110 | ai:claude
    let shipped = crate::seat_clone::merged_pr_heads(project_root, &branch);
    // Re-observe exact-tip PR history at the destructive boundary: a PR can
    // close unmerged at an unchanged SHA after the scan. Closed or unknown
    // history preserves the seat before mail retirement or clone removal.
    // trace:STORY-3059 | ai:claude
    if let Some(reason) = clone_history_veto(project_root, lease, &branch, Some(tip)) {
        return format!("skipped — {reason}");
    }
    // The clone's mail is retired first: a refusal keeps the session,
    // ending-retained with its grant revoked, as the worktree path does.
    // trace:STORY-1843 | ai:claude
    let retirement = match crate::mail_retention::retire_tree(
        project_root,
        &lease.worktree_path,
        true,
        "reap",
    ) {
        Ok(retirement) => retirement,
        Err(refusal) => {
            crate::mail_retention::keep_ending_retained(
                &crate::lease_path(project_root, &lease.id),
                &refusal,
            );
            return format!(
                "skipped — {}",
                crate::mail_retention::refusal_lines(&refusal).join("; ")
            );
        }
    };
    match crate::seat_clone::destroy_retained(
        project_root,
        &lease.worktree_path,
        crate::seat_clone::DestroyMode::KeepUnshipped,
        Some(tip),
        &shipped,
        retirement,
    ) {
        Ok(crate::seat_clone::Destroyed::Removed { .. }) => {
            release_lease_files(project_root, &lease.id);
            "reaped — seat clone removed, base pin released, lease released".to_string()
        }
        Ok(crate::seat_clone::Destroyed::Kept {
            reason,
            salvage,
            retention,
        }) => {
            // A retention refusal takes the recovery-ownership ending.
            // trace:STORY-1843 | ai:claude
            if let Some(refusal) = &retention {
                crate::mail_retention::keep_ending_retained(
                    &crate::lease_path(project_root, &lease.id),
                    refusal,
                );
            }
            format!(
                "skipped — seat clone kept: {reason}{}",
                salvage
                    .map(|p| format!(" (salvage patch: {})", p.display()))
                    .unwrap_or_default()
            )
        }
        Err(error) => format!("failed — {error:#}"),
    }
}

/// Release every orphan pin whose clone directory is gone; record the outcome
/// on each row. Returns how many were released.
// trace:TASK-2053 | ai:claude
pub(crate) fn release_orphan_pins(
    project_root: &std::path::Path,
    pins: &[crate::seat_clone::OrphanPin],
) -> Vec<String> {
    pins.iter()
        .map(|orphan| {
            if orphan.clone_exists {
                format!(
                    "kept {} — its clone {} exists with no lease; `aida worktree dismiss {}` \
                     removes it",
                    orphan.pin,
                    orphan.clone.display(),
                    orphan.clone.display()
                )
            } else {
                match crate::seat_clone::release_orphan_pin(project_root, orphan) {
                    Ok(true) => format!("released {} (its clone is gone)", orphan.pin),
                    Ok(false) => format!(
                        "kept {} — its clone or lease reappeared since the scan",
                        orphan.pin
                    ),
                    Err(error) => format!("could not release {}: {error:#}", orphan.pin),
                }
            }
        })
        .collect()
}

/// BUG-2197: release ONE protected-checkout lease. Re-reads the lease from disk
/// and re-proves the verdict immediately before deleting, so a lease that was
/// re-stamped with a live pid since the scan is kept. Only the lease and its
/// companion files go; no worktree, branch, or checkout file is touched.
// trace:BUG-2197 | ai:claude
pub(crate) fn release_protected_lease(
    project_root: &std::path::Path,
    lease_id: &str,
    allow_unknown_owner: bool,
) -> String {
    let Some(lease) = list_leases(project_root)
        .into_iter()
        .find(|l| l.id == lease_id)
    else {
        return "skipped — lease already gone".to_string();
    };
    let lease = reap_view(&lease, project_root);
    let verdict = classify_protected_lease(
        !lease.worktree_path.as_os_str().is_empty(),
        lease.hostname == crate::coordination::hostname(),
        lease_recorded_owner(&lease),
    );
    match verdict {
        ProtectedLeaseVerdict::Release(_) => {
            release_lease_files(project_root, &lease.id);
            "released — recorded agent process dead; checkout untouched".to_string()
        }
        ProtectedLeaseVerdict::UnknownOwner(_) if allow_unknown_owner => {
            release_lease_files(project_root, &lease.id);
            "released — unknown owner (no durable pid); checkout untouched".to_string()
        }
        ProtectedLeaseVerdict::UnknownOwner(r) | ProtectedLeaseVerdict::Keep(r) => {
            format!("kept — {r}")
        }
    }
}

/// Delete a lease and its companions (activity log, manifest, headless child
/// grant). Reuses the same aggregation-then-delete ordering `aida session end`
/// uses so the session's activity is folded into the project's role activity
/// before its log goes away. Touches no worktree and no branch.
// trace:TASK-1784 | ai:claude
pub(crate) fn release_lease_files(project_root: &std::path::Path, lease_id: &str) {
    crate::session_reap::release_lease_files_with_reason(
        project_root,
        lease_id,
        "lease reaped",
        false,
    );
}

pub(crate) fn release_lease_files_with_reason(
    project_root: &std::path::Path,
    lease_id: &str,
    reason: &str,
    clone_unreadable: bool,
) {
    aggregate_session_activity_into_roles(project_root, lease_id);
    // BUG-2139: a reaped lease takes its headless child's grant with it.
    // trace:BUG-2139 | ai:claude
    crate::session::revoke_lease_child_grant(&lease_path(project_root, lease_id));
    let removal = std::fs::remove_file(lease_path(project_root, lease_id));
    // trace:BUG-2651 | ai:codex
    // trace:BUG-2828 | ai:claude
    crate::seat_target_overlay::after_lease_removal(
        project_root,
        lease_id,
        &removal,
        clone_unreadable,
    );
    // trace:TASK-2902 | ai:codex
    crate::native_publication::release(project_root, lease_id);
    // trace:STORY-2325 | ai:claude
    crate::ownership::dual::lease_released(project_root, lease_id, reason);
    let activity = session_activity_path(project_root, lease_id);
    if activity.exists() {
        let _ = std::fs::remove_file(&activity);
    }
    let manifest = session_manifest::manifest_path(project_root, lease_id);
    if manifest.exists() {
        let _ = std::fs::remove_file(&manifest);
    }
}

/// May a lease whose tree is gone be released with no further checks? Only
/// when it records an absolute tree path that no longer exists and its own
/// recorded owner process is provably dead: there is no tree left to be dirty
/// and nobody left to be working in it. An advisory lease (no tree) or an
/// owner that is alive or unrecorded keeps its lease.
// trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
fn gone_worktree_lease_releasable(lease: &SessionLease, recovery: &StaleLeaseRecovery) -> bool {
    let path = &lease.worktree_path;
    !path.as_os_str().is_empty()
        && path.is_absolute()
        && !path.exists()
        && *recovery
            == StaleLeaseRecovery::ReclaimableClean {
                worktree_missing: true,
            }
}

/// End a dead lease whose tree was deleted out from under it: clear git's
/// stale registration for the missing path (so its branch can be checked out
/// again) and delete the lease files. Unlike `aida session end`, this needs
/// no dirty-tree check and writes nothing to the store, so it cannot fail on
/// store lock contention. `recovery` is the caller's stale-lease verdict for
/// `lease`. Returns `false`, changing nothing, when the lease is not provably
/// dead with its tree gone, or the registration could not be cleared safely.
// trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
pub(crate) fn release_gone_worktree_lease(
    project_root: &std::path::Path,
    lease: &SessionLease,
    recovery: &StaleLeaseRecovery,
) -> bool {
    if !gone_worktree_lease_releasable(lease, recovery) {
        return false;
    }
    if clear_missing_worktree_registration(project_root, &lease.worktree_path, None, || {}, || {})
        == RegistrationClearOutcome::Declined
    {
        return false;
    }
    release_lease_files(project_root, &lease.id);
    true
}

/// Release each of `leases` that is dead with its tree gone, judging them all
/// from ONE process-table scan (taken only when some tree is gone). Returns
/// `(released, kept)`.
// trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
pub(crate) fn release_gone_worktree_leases_among(
    project_root: &std::path::Path,
    leases: Vec<SessionLease>,
) -> (Vec<SessionLease>, Vec<SessionLease>) {
    leases
        .into_iter()
        .partition(gone_tree_releaser(project_root))
}

// trace:BUG-2710 | ai:codex
fn gone_tree_releaser(project_root: &std::path::Path) -> impl FnMut(&SessionLease) -> bool + '_ {
    let mut live = None;
    move |lease| {
        !lease.worktree_path.as_os_str().is_empty()
            && !lease.worktree_path.exists()
            && release_gone_worktree_lease(
                project_root,
                lease,
                &crate::leases::stale_lease_recovery_for_lease_with(
                    lease,
                    live.get_or_insert_with(process_probe::probe_live_claude_sessions),
                )
                .verdict,
            )
    }
}

/// Release every dead lease in `project_root` whose tree is gone, returning
/// `(lease id, scope)` for each one released.
// trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
pub(crate) fn release_gone_worktree_leases(
    project_root: &std::path::Path,
) -> Vec<(String, String)> {
    release_gone_worktree_leases_among(project_root, list_leases(project_root))
        .0
        .into_iter()
        .map(|l| (l.id, l.scope))
        .collect()
}

/// Reap an eligible standalone review after its reviewer exits:
/// the review tree, its lease, and its local review branch go
/// together, through the same [`reap_one`] the post-merge reap uses. A tree
/// that is dirty, unreadable, in use, or whose branch holds a commit neither
/// the PR head nor `origin` has is kept WITH its lease, so the dead-reviewer
/// reap still finds it once the PR is merged or closed. Returns the reap
/// outcome when the review was reaped, `Err(why kept)` otherwise.
// trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
pub(crate) fn reap_finished_review(
    project_root: &std::path::Path,
    lease: &SessionLease,
) -> std::result::Result<String, String> {
    let lease = &reap_view(lease, project_root);
    if crate::gate::review_authority::review_lease_pr(lease).is_none() {
        return Err("not a PR review session".to_string());
    }
    if lease.worktree_path.as_os_str().is_empty() || !lease.worktree_path.exists() {
        return Err("its review tree is not on disk".to_string());
    }
    if worktree_is_locked(project_root, &lease.worktree_path) {
        return Err("its review tree is locked".to_string());
    }
    // trace:BUG-2684 | ai:claude
    if let Some(why) = crate::review_draft::unconsumed_draft_retention(&lease.worktree_path) {
        return Err(why);
    }
    if worktree_status_dirty(&lease.worktree_path) {
        return Err("its review tree has uncommitted changes".to_string());
    }
    let branch = reap_branch(lease, resolve_default_branch_ref(project_root).as_deref());
    let Some(tip) = resolve_local_branch_tip(project_root, branch) else {
        return Err(format!(
            "its review branch `{branch}` could not be resolved"
        ));
    };
    // Pickup may have fetched the review ref successfully while the
    // forge metadata command failed, leaving no head SHA on the lease.
    // Reconfirm the remote head before treating such a branch as disposable.
    // trace:BUG-2684 | ai:codex
    let fetched_head;
    let review_head = if review_branch_within_pr_head(project_root, Some(&tip), lease) {
        lease.pr_head_sha.as_deref()
    } else if let Some((forge, n)) = crate::pr_lease_takeover::reviewer_target(lease) {
        fetched_head = crate::pr_lease_takeover::fetch_review_head(project_root, forge, n)
            .map_err(|error| format!("could not confirm the review branch on origin: {error:#}"))?;
        if !aida_core::git_ops::is_ancestor(project_root, &tip, &fetched_head).unwrap_or(false) {
            return Err(format!(
                "its review branch `{branch}` holds commits the PR does not"
            ));
        }
        Some(fetched_head.as_str())
    } else {
        return Err(format!(
            "its review branch `{branch}` holds commits the PR does not"
        ));
    };
    if lease.tree_kind == crate::seat_clone::TreeKind::Worktree
        && crate::seat_clone::seat_clone_root(&lease.worktree_path).is_none()
    {
        // Also check the checkout's actual HEAD. It may be detached or switched
        // away from the lease branch, which by itself cannot cover those commits.
        // trace:BUG-2684 | ai:codex
        match crate::seat_clone::remote_missing_commits_with_review_head(
            project_root,
            &lease.worktree_path,
            false,
            branch,
            review_head,
        ) {
            Ok(0) => {}
            Ok(_) => return Err("its review checkout holds unpublished commits".to_string()),
            Err(error) => {
                return Err(format!(
                    "its review checkout could not be verified: {error:#}"
                ))
            }
        }
    }
    let outcome = reap_one(project_root, lease, Some(&tip));
    if outcome.starts_with("reaped") {
        Ok(outcome)
    } else {
        Err(outcome)
    }
}

pub(crate) use aida_core::worktree_registration::{
    inspect_missing_registration, RegistrationClearOutcome,
};

// Clear only the administrative registration for an absent lease path. Never
// ask Git to remove a worktree here: the path can reappear after the early scan.
//
// An exists() check cannot close the window between itself and the removal
// (TASK-1543 left that residue open). Instead the path is CLAIMED with an
// atomic `mkdir`: every cooperating creator — a restore (`mv`/untar) or
// `git worktree add` — must materialize this same path, so either the claim
// wins and nothing can reappear while the admin dir is removed, or the claim
// loses (EEXIST, or any other error) and we decline. The claim deliberately
// uses the byte-identical path value the `gitdir` identity match uses, so the
// two cannot diverge; a relative lease path is declined outright rather than
// resolved against a process cwd. trace:BUG-1694 | ai:claude
pub(crate) fn clear_missing_worktree_registration(
    project_root: &std::path::Path,
    worktree_path: &std::path::Path,
    pinned_tip: Option<&str>,
    before_clear: impl FnOnce(),
    after_final_check: impl FnOnce(),
) -> RegistrationClearOutcome {
    inspect_missing_registration(
        project_root,
        worktree_path,
        pinned_tip,
        false,
        false,
        before_clear,
        after_final_check,
    )
}

/// Does local branch `branch` still point at `tip`? `None` (never pinned) or
/// any git failure → `false`.
// trace:BUG-1657 | ai:claude
pub(crate) fn branch_still_at(
    project_root: &std::path::Path,
    branch: &str,
    tip: Option<&str>,
) -> bool {
    match tip {
        Some(tip) => resolve_local_branch_tip(project_root, branch).as_deref() == Some(tip),
        None => false,
    }
}

/// Delete `refs/heads/<branch>` only if it still points at `tip`:
/// `git update-ref -d <ref> <old>` refuses when the ref moved, so a commit
/// added after the scan can never be lost. A squash-merged branch is not
/// "merged" to `git branch -d`, which is why this is not `-d`; the scan
/// already proved the pinned commit shipped. Returns whether it was deleted.
///
/// Unlike `git branch -D`, `update-ref -d` does NOT refuse a branch that is
/// checked out in another worktree. Callers must guard with
/// [`branch_checked_out_elsewhere`] first (`reap_one` does).
// trace:BUG-1657 | ai:claude
pub(crate) fn delete_branch_at(
    project_root: &std::path::Path,
    branch: &str,
    tip: Option<&str>,
) -> bool {
    let (branch, Some(tip)) = (branch.trim(), tip) else {
        return false;
    };
    if branch.is_empty() || tip.is_empty() {
        return false;
    }
    std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args([
            "update-ref",
            "-d",
            crate::git_arg_guard::END_OF_OPTIONS,
            &format!("refs/heads/{branch}"),
            tip,
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The once-per-session sentinel for the FR-284 NOTIFY slice. A file per lease
/// under `.aida/session-notices/` (runtime per-clone state, gitignored by the
/// deny-by-default `.aida/*` rule — no new allow-list entry needed) records that
/// the "safe to exit" FYI was already sent, so the notice fires once rather than
/// on every merge / every reap pass. Its content is the spec id it was sent for,
/// so the rare case of a worktree lease reused for a *different* spec re-notifies.
// trace:FR-284 | ai:claude
fn session_notice_path(project_root: &std::path::Path, lease_id: &str) -> std::path::PathBuf {
    // Lease ids are 12-char hex, but neutralize path separators defensively so a
    // crafted id can never escape the notices dir.
    let safe: String = lease_id
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '.' {
                '_'
            } else {
                c
            }
        })
        .collect();
    project_root
        .join(".aida")
        .join("session-notices")
        .join(safe)
}

/// FR-284 NOTIFY: tell each finished-but-still-live session, once, that its spec
/// merged and it is safe to exit. Delivery is a mailbox FYI (intent = `fyi`,
/// "surface only, no action") addressed to the operator handle — the same
/// `current_user_id` the per-turn `aida awaiting` notice reads its OWN inbox as,
/// so the message lands in the live session's headline on its next prompt turn
/// (ADR-23). Idempotent via the per-session sentinel: a session already notified
/// for this spec is skipped. Best-effort — a mailbox write failure degrades to a
/// skip, never bubbling up to fail a reap pass or a landed PR.
///
/// Records the outcome on each row and returns the count actually sent this
/// pass (a fresh notice, not an already-sent one). Never touches the live
/// process: this is detect-and-NOTIFY, the same boundary the reap holds.
// trace:FR-284 | ai:claude
fn notify_finished_live_sessions(project_root: &std::path::Path, rows: &mut [NotifyRow]) -> usize {
    if rows.is_empty() {
        return 0;
    }
    // The recipient the target session's `aida awaiting` headline reads as. In
    // the common single-operator, same-machine case the reaper and the target
    // share this handle; cross-user sessions on one host (rare) would route to
    // the reaper's inbox instead — an acceptable, non-destructive miss.
    let recipient = current_user_id(None);
    let mut sent = 0usize;
    for row in rows.iter_mut() {
        let sentinel = session_notice_path(project_root, &row.session);
        // Already notified for THIS spec? Leave it — the notice fires once.
        if std::fs::read_to_string(&sentinel)
            .map(|prev| prev.trim() == row.scope.trim())
            .unwrap_or(false)
        {
            row.outcome = Some(format!("already notified — spec {}", row.scope));
            continue;
        }
        let now = chrono::Utc::now().timestamp_millis();
        let id = uuid::Uuid::new_v4().to_string();
        let body = format!(
            "Spec {spec} has merged and its branch is finished — you are free to exit this \
             session whenever you like. Its worktree ({wt}) will be reaped automatically once \
             your process exits (the post-merge pass, or `aida session reap`). Nothing here \
             needs you; this is an FYI, no action required.",
            spec = row.scope,
            wt = row.worktree,
        );
        let msg = aida_core::mailbox::Message {
            subject: None,
            id: id.clone(),
            thread_id: id,
            from: "aida-session-reap".to_string(),
            to: aida_core::mailbox::Recipient::Agent(recipient.clone()),
            timestamp: now,
            in_reply_to: None,
            body,
            urgent: false,
            intent: aida_core::mailbox::Intent::Fyi,
            retracted: false,
            deleted: false,
            archived: false,
            // A fixed system identity, not an ambiguous env fallback.
            // trace:BUG-1533 | ai:claude
            from_source: aida_core::mailbox::SenderSource::Explicit,
            from_role: None,
            from_seat: None,
            from_session: None,
            from_vendor: None,
            relayed_from: None,
        };
        if let Err(e) = mailbox_store::write_message(project_root, &msg) {
            row.outcome = Some(format!("notify failed — {e}"));
            continue;
        }
        // Drop the sentinel only after the message landed, so a write failure
        // retries next pass rather than silently swallowing the notice.
        if let Some(parent) = sentinel.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&sentinel, row.scope.trim());
        row.outcome = Some(format!(
            "notified {} — spec {} safe to exit",
            recipient, row.scope
        ));
        sent += 1;
    }
    sent
}

/// Options for one reap pass.
// trace:TASK-1177 | ai:claude
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReapOptions {
    /// Report only — nothing is touched.
    pub dry_run: bool,
    /// Skip the confirmation prompt.
    pub yes: bool,
    /// Emit the machine-readable report instead of the human one.
    pub json: bool,
    /// Print nothing when there is nothing to reap (for the post-merge hook,
    /// which should stay quiet on the common no-op).
    pub quiet_when_empty: bool,
    /// Also release protected-checkout leases that record no durable pid.
    // trace:BUG-2197 | ai:claude
    pub release_unknown_owner: bool,
    /// Run the protected-checkout release lane at all. Off for the
    /// post-merge pass inside `aida pr ship`: a lease is released only from an
    /// operator-typed `aida session reap`.
    // trace:BUG-2197 | ai:claude
    pub release_protected: bool,
}

// CHAIN slice (FR-284 child, per ADR-24): after a reap actually removes a
// finished session, SUGGEST the next-spec handoff — the exact command(s) the
// operator would run to launch the next queued spec in a fresh worktree. The
// first increment is detect-and-SUGGEST only: the reap pass never auto-spawns a
// process. Auto-launch behind a `--chain` flag and a config-gated
// off/suggest/launch policy are later increments once the suggest form is
// proven. This mirrors the parent FR-284's "detect-and-notify, never terminate"
// philosophy on the launch side: detect-and-suggest, never auto-launch.
// trace:TASK-1179 | ai:claude

/// Format the "Next up" handoff block naming the exact launch commands for
/// `next_spec` in a fresh worktree. Pure so the suggest-block emission is
/// unit-testable without a queue or a process. The spec id IS the operand the
/// operator must type, so it is intentionally part of this command hint (like
/// `aida queue next` / `aida ps`), not opaque noise.
// trace:TASK-1179 | ai:claude
// trace:BUG-2396 | ai:claude — the agent launch follows `vendor`.
pub(crate) fn format_next_up_suggestion(
    next_spec: &str,
    vendor: crate::session::HeadlessVendor,
) -> String {
    format!(
        "\nNext up: {spec} is queued. Launch it in a fresh worktree:\n    \
         aida worktree enter {spec}          # take the lease + cd into a ready worktree, or\n    \
         {agent}   # launch an agent on it\n  \
         (suggestion only — no session was started.)",
        spec = next_spec,
        agent = crate::vendor_hints::agent_new_cmd(vendor, &format!("--spec {next_spec}"), false),
    )
}

/// Decide the handoff suggestion after a reap pass. Suggest-only (ADR-24):
/// returns the "Next up" block ONLY when the pass actually reaped ≥1 session
/// AND a next spec is queued — otherwise `None`, so nothing extra is printed.
/// Pure so all three cases (emit / nothing-reaped / empty-queue) are testable
/// without a store or a live process.
// trace:TASK-1179 | ai:claude
pub(crate) fn next_up_suggestion(
    reaped_count: usize,
    next_spec: Option<&str>,
    vendor: crate::session::HeadlessVendor,
) -> Option<String> {
    match (reaped_count, next_spec) {
        // Nothing was reaped, or the queue holds no next spec → no handoff.
        (0, _) | (_, None) => None,
        (_, Some(spec)) => Some(format_next_up_suggestion(spec, vendor)),
    }
}

/// Resolve the next queued spec the operator would launch after a reap — the
/// drivable head of the (active role's) queue in the same pickup order
/// `aida queue next` uses. Reuses the existing head resolver rather than
/// reinventing it; returns `None` on any read failure or an empty/undrivable
/// queue (a suggestion is best-effort and must never fail the reap pass).
// trace:TASK-1179 | ai:claude
fn resolve_next_queued_spec(project_root: &std::path::Path) -> Option<String> {
    let storage = Storage::new(project_root.join(".aida-store"));
    let user_id = current_user_id(None);
    let candidates =
        crate::queue_cmd::auto_complete_head_candidates(&storage, &user_id, None).ok()?;
    crate::queue_cmd::pick_auto_complete_head(&candidates)
        .ok()
        .map(|(spec, _skipped)| spec)
}

/// `aida session reap` — the supervisor pass. Scans every session lease,
/// reports the verdict for each, and reaps the ones the predicate proved
/// finished. Never prompts when there is nothing to confirm; without `--yes`
/// outside a TTY it reports and stops rather than blocking on a prompt nobody
/// can answer.
// trace:TASK-1177 | ai:claude
pub(crate) fn run_session_reap(opts: ReapOptions) -> Result<()> {
    let project_root = main_worktree_root_from(&find_project_root()?);
    // trace:TASK-1184 | ai:codex
    if !opts.dry_run {
        let _ = agent_registry::gc_dead_agents(&project_root, false, None);
    }
    let mut report = scan_reapable_with_events(&project_root, !opts.dry_run);

    if report.reapable.is_empty()
        && report.skipped.is_empty()
        && report.unshipped_work.is_empty()
        && report.releasable.is_empty()
        && report.unknown_owner.is_empty()
        && report.orphan_pins.is_empty()
    {
        if opts.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else if !opts.quiet_when_empty {
            println!("No session leases found — nothing to reap.");
        }
        return Ok(());
    }

    // trace:STORY-1043 | ai:codex
    if !opts.json && !report.unshipped_work.is_empty() && !opts.quiet_when_empty {
        println!("Unshipped work detected ({}):", report.unshipped_work.len());
        // trace:TASK-1305 | ai:claude — this surface also renders `recovery`,
        // so it shares awaiting_you's helper rather than reading the field
        // straight (see TASK-1305 note on UnshippedWorkItem::recovery).
        for row in &report.unshipped_work {
            println!(
                "  {} {} on `{}` — {} commit{} ahead, age {} — `{}`",
                "recover".yellow(),
                row.spec_id.cyan(),
                row.branch,
                row.commits_ahead,
                if row.commits_ahead == 1 { "" } else { "s" },
                row.age,
                awaiting_you::unshipped_work_recovery_hint(row).cyan()
            );
        }
    }

    // FR-284 NOTIFY: before any reap decision, tell each finished-but-still-live
    // session (once) that its spec merged and it is safe to exit. Non-destructive
    // and best-effort, so it runs on every real pass regardless of --yes / TTY;
    // --dry-run only reports what WOULD be sent. This is detect-and-notify — the
    // live process is never touched. trace:FR-284 | ai:claude
    let notified = if opts.dry_run {
        0
    } else {
        notify_finished_live_sessions(&project_root, &mut report.notifiable)
    };

    // The post-merge hook asks for silence on the common no-op, so a pass that
    // found nothing to reap prints nothing at all for it.
    let stay_silent = opts.quiet_when_empty && report.reapable.is_empty();

    // A freshly-sent notice is a real action worth a line even under
    // `quiet_when_empty`; an already-notified session stays quiet there to avoid
    // repeating on every merge. On --dry-run the notify preview rides the same
    // verbose gate as the rest of the report.
    if !opts.json && !report.notifiable.is_empty() {
        if opts.dry_run {
            if !stay_silent {
                println!(
                    "Would notify {} finished-but-live session(s) they are safe to exit:",
                    report.notifiable.len()
                );
                for row in &report.notifiable {
                    println!(
                        "  {} {} — spec merged, safe to exit",
                        "notify".cyan(),
                        row.scope.cyan()
                    );
                }
            }
        } else if notified > 0 || !opts.quiet_when_empty {
            for row in &report.notifiable {
                let Some(outcome) = &row.outcome else {
                    continue;
                };
                let fresh = outcome.starts_with("notified");
                if fresh || !opts.quiet_when_empty {
                    let marker = if fresh {
                        crate::glyph(crate::glyphs::Glyph::Mailbox)
                            .green()
                            .to_string()
                    } else {
                        "·".dimmed().to_string()
                    };
                    println!("  {marker} {} — {outcome}", row.scope.cyan());
                }
            }
        }
    }
    if !opts.json && !stay_silent {
        // Only the NEAR-MISSES are named: a session whose spec is finished but
        // that something else held back is worth a line. An ordinary in-flight
        // session is not news, so it is summarized as a count.
        let (near_miss, routine): (Vec<&ReapRow>, Vec<&ReapRow>) =
            report.skipped.iter().partition(|r| r.spec_finished);
        if !near_miss.is_empty() {
            println!("Left in place ({}):", near_miss.len());
            for row in &near_miss {
                println!(
                    "  {} {} — {}",
                    "keep".yellow(),
                    row.scope.cyan(),
                    row.reason
                );
            }
        }
        if !routine.is_empty() {
            println!(
                "  {}",
                format!(
                    "({} session(s) whose spec is not finished — not shown)",
                    routine.len()
                )
                .dimmed()
            );
        }
        println!("{}", reapable_summary(report.reapable.len()));
        for row in &report.reapable {
            println!("  {} {} — {}", "reap".cyan(), row.scope.cyan(), row.reason);
        }
    }

    // trace:BUG-2197 | ai:claude
    release_protected_leases(&project_root, &mut report, &opts)?;

    // TASK-2053: a pin whose clone is gone protects nothing; release it on a
    // real pass. A pin whose clone still exists is only reported.
    // trace:TASK-2053 | ai:claude
    if !report.orphan_pins.is_empty() && !opts.json {
        if opts.dry_run {
            for orphan in &report.orphan_pins {
                println!(
                    "  {} orphan seat-clone pin {}{}",
                    "pin".cyan(),
                    orphan.pin,
                    if orphan.clone_exists {
                        " (its clone exists with no lease — kept)"
                    } else {
                        " (its clone is gone — would be released)"
                    }
                );
            }
        } else {
            for line in release_orphan_pins(&project_root, &report.orphan_pins) {
                println!("  {} {line}", "pin".cyan());
            }
        }
    } else if !report.orphan_pins.is_empty() && !opts.dry_run {
        release_orphan_pins(&project_root, &report.orphan_pins);
    }

    if report.reapable.is_empty() {
        if opts.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        return Ok(());
    }

    if opts.dry_run {
        if opts.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!("\n--dry-run: nothing was reaped.");
        }
        return Ok(());
    }

    if !opts.yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            if opts.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("\nRe-run with --yes to reap them.");
            }
            return Ok(());
        }
        use std::io::Write;
        eprint!(
            "\nReap the {} finished session(s)? [y/N] ",
            report.reapable.len()
        );
        std::io::stderr().flush()?;
        let mut ans = String::new();
        std::io::stdin().read_line(&mut ans)?;
        if !matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted — nothing reaped.");
            return Ok(());
        }
    }

    // Re-read the leases so we act on the on-disk record, not the scan copy.
    let leases = list_leases(&project_root);
    for row in &mut report.reapable {
        let Some(lease) = leases.iter().find(|l| l.id == row.session) else {
            row.outcome = Some("skipped — lease already gone".to_string());
            continue;
        };
        let outcome = reap_one(&project_root, lease, row.branch_tip.as_deref());
        if !opts.json {
            let marker = if outcome.starts_with("reaped") {
                crate::glyph(crate::glyphs::Glyph::Check)
                    .green()
                    .to_string()
            } else {
                "skip".yellow().to_string()
            };
            println!("  {marker} {} — {outcome}", row.scope.cyan());
        }
        row.outcome = Some(outcome);
    }

    // CHAIN slice (TASK-1179): a reap actually finished a session, so the next
    // spec boundary is open. If there is a next queued spec, SUGGEST the launch
    // — never spawn it. Counts only rows that genuinely reaped (a lease that
    // vanished mid-pass, or a worktree that turned dirty, did not).
    let reaped_count = report
        .reapable
        .iter()
        .filter(|r| {
            r.outcome
                .as_deref()
                .map(|o| o.starts_with("reaped"))
                .unwrap_or(false)
        })
        .count();
    let next_spec = if reaped_count >= 1 {
        resolve_next_queued_spec(&project_root)
    } else {
        None
    };
    if let Some(block) = next_up_suggestion(
        reaped_count,
        next_spec.as_deref(),
        crate::vendor_hints::hint_vendor(&project_root),
    ) {
        report.next_up = next_spec;
        if !opts.json {
            println!("{block}");
        }
    }

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    let _ = crate::notify::passive_check(&project_root);
    Ok(())
}

/// BUG-2197: the protected-checkout release lane of `aida session reap`. Lists
/// releasable and unknown-owner leases, then (unless `--dry-run`, and behind
/// the same `--yes` / TTY confirmation as the reap) releases the dead-owner
/// ones, plus the unknown-owner ones when `--release-unknown-owner` is set.
/// Never runs when `release_protected` is off (the `aida pr ship` pass).
// trace:BUG-2197 | ai:claude
fn release_protected_leases(
    project_root: &std::path::Path,
    report: &mut ReapReport,
    opts: &ReapOptions,
) -> Result<()> {
    release_protected_leases_with(
        project_root,
        report,
        opts,
        &mut std::io::stdout(),
        |count| {
            if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                return Ok(None);
            }
            use std::io::Write;
            eprint!("\nRelease the {count} lease(s)? Only lease files are removed. [y/N] ");
            std::io::stderr().flush()?;
            let mut ans = String::new();
            std::io::stdin().read_line(&mut ans)?;
            Ok(Some(matches!(
                ans.trim().to_ascii_lowercase().as_str(),
                "y" | "yes"
            )))
        },
    )
}

/// The release lane with its output sink and its confirmation injected.
/// `confirm(count)` answers `None` when no one can be asked (stdin is not a
/// TTY), else the operator's yes/no. It is consulted only without `--yes`.
// trace:BUG-2197 | ai:claude
pub(crate) fn release_protected_leases_with(
    project_root: &std::path::Path,
    report: &mut ReapReport,
    opts: &ReapOptions,
    out: &mut dyn std::io::Write,
    confirm: impl FnOnce(usize) -> Result<Option<bool>>,
) -> Result<()> {
    if !opts.release_protected || (report.releasable.is_empty() && report.unknown_owner.is_empty())
    {
        return Ok(());
    }
    if !opts.json {
        for row in &report.releasable {
            writeln!(
                out,
                "  {} {} {} — {}",
                "release".cyan(),
                short_id(&row.session),
                row.scope.cyan(),
                row.reason
            )?;
        }
        // A quiet pass names only what it will act on.
        let unknown_rows: &[ReapRow] = if opts.quiet_when_empty && !opts.release_unknown_owner {
            &[]
        } else {
            &report.unknown_owner
        };
        for row in unknown_rows {
            writeln!(
                out,
                "  {} {} {} — {}",
                "unknown".yellow(),
                short_id(&row.session),
                row.scope.cyan(),
                row.reason
            )?;
        }
    }
    let mut targets: Vec<&mut ReapRow> = report.releasable.iter_mut().collect();
    if opts.release_unknown_owner {
        targets.extend(report.unknown_owner.iter_mut());
    }
    if targets.is_empty() {
        return Ok(());
    }
    if opts.dry_run {
        if !opts.json {
            writeln!(out, "--dry-run: no lease was released.")?;
        }
        return Ok(());
    }
    if !opts.yes {
        match confirm(targets.len())? {
            None => {
                if !opts.json {
                    writeln!(out, "\nRe-run with --yes to release them.")?;
                }
                return Ok(());
            }
            Some(false) => {
                if !opts.json {
                    writeln!(out, "Aborted — nothing released.")?;
                }
                return Ok(());
            }
            Some(true) => {}
        }
    }
    for row in targets {
        let outcome =
            release_protected_lease(project_root, &row.session, opts.release_unknown_owner);
        if !opts.json {
            writeln!(
                out,
                "  {} {} — {outcome}",
                short_id(&row.session),
                row.scope.cyan()
            )?;
        }
        row.outcome = Some(outcome);
    }
    Ok(())
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(8)]
}

#[cfg(test)]
thread_local! {
    static SIBLING_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// trace:BUG-2860 | ai:codex
pub(crate) enum ReapCursor<'a> {
    Shift(Option<&'a str>),
    Hygiene(Option<&'a str>, &'a dyn Fn() -> Instant),
}

impl<'a> From<Option<&'a str>> for ReapCursor<'a> {
    fn from(id: Option<&'a str>) -> Self {
        Self::Shift(id)
    }
}

/// STORY-1218: the night-shift tick's reap — the same scan and the same
/// per-lease reap as `aida session reap --yes`, returning the reaped count and
/// printing nothing. A live process is never touched (the predicate requires
/// an exited process); the worktree-gc predicate is unchanged.
// trace:STORY-1218 | ai:claude
// trace:BUG-2710 | ai:codex
// trace:BUG-2667 | ai:codex
pub(crate) fn reap_quiet<'a>(
    project_root: &std::path::Path,
    resume: impl Into<ReapCursor<'a>>,
    expired: impl Fn() -> bool,
    checkpoint: impl FnMut(Option<&str>) -> bool,
) -> ReapProgress {
    reap_quiet_with(project_root, resume, expired, checkpoint, reap_one, |pr| {
        reap_pr_terminal(project_root, pr)
    })
}

fn reap_quiet_with<'a>(
    project_root: &std::path::Path,
    resume: impl Into<ReapCursor<'a>>,
    expired: impl Fn() -> bool,
    mut checkpoint: impl FnMut(Option<&str>) -> bool,
    teardown: impl Fn(&std::path::Path, &SessionLease, Option<&str>) -> String,
    pr_terminal: impl Fn(u32) -> Option<bool>,
) -> ReapProgress {
    let (resume, hygiene_clock) = match resume.into() {
        ReapCursor::Shift(id) => (id, None),
        ReapCursor::Hygiene(id, now) => (id, Some(now)),
    };
    // trace:BUG-2860 | ai:codex
    let ceiling = hygiene_clock.map(|now| now() + std::time::Duration::from_secs(170));
    let deadline = std::cell::Cell::new(None);
    let start_budget = || {
        if let (Some(now), Some(ceiling)) = (hygiene_clock, ceiling) {
            deadline.set(Some(
                ceiling.min(now() + std::time::Duration::from_secs(70)),
            ));
        }
    };
    let expired = || match (hygiene_clock, deadline.get()) {
        (Some(now), Some(end)) => now() >= end,
        _ => expired(),
    };
    let mut progress = ReapProgress {
        next_session: resume.map(str::to_owned),
        ..Default::default()
    };
    if expired() {
        return progress;
    }
    let _sweep = crate::forge_confirmation::Sweep::new();
    let started = Instant::now();
    progress.agent_gc = Some(
        agent_registry::gc_dead_agents(project_root, false, None)
            .map(|r| r.removed_count())
            .map_err(|e| format!("{e:#}")),
    );
    progress.finish("gc", started);
    if expired() {
        return progress;
    }
    let started = Instant::now();
    let mut leases = list_leases(project_root);
    leases.sort_by(|a, b| a.id.cmp(&b.id));
    let start = resume.map_or(0, |id| leases.partition_point(|l| l.id.as_str() < id));
    let start = if hygiene_clock.is_some() && start == leases.len() {
        0
    } else {
        start
    };
    progress.started_at_first = start == 0;
    let protect_caches = hygiene_clock.is_some() && progress.started_at_first;
    let read = |listed: &SessionLease, progress: &mut ReapProgress| {
        let lease = match leases::read_exact_lease(project_root, &listed.id).ok()? {
            Some(lease) => lease,
            None if hygiene_clock.is_some() && !listed.scope.contains('/') => {
                let path = crate::mcp_claim::mcp_claim_path(
                    &leases::leases_dir(project_root),
                    &listed.scope,
                );
                let raw = aida_core::seat_clone_detect::read_regular_file(&path)?;
                let lease: SessionLease = toml::from_str(&raw).ok()?;
                (lease.id == listed.id).then_some(lease)?
            }
            None => return None,
        };
        if protect_caches {
            progress.observed_leases.push(lease.clone());
        }
        Some(lease)
    };
    let mut scan = None;
    // The unbounded pass checks for gone trees before any session teardown.
    // A sibling lease must still pass classification if we remove its tree.
    let initially_missing: HashSet<_> = leases[start..]
        .iter()
        .take_while(|_| !expired())
        .map(|lease| &lease.worktree_path)
        .filter(|path| !path.as_os_str().is_empty() && matches!(path.try_exists(), Ok(false)))
        .collect();
    // Index only the resumed suffix, in visit order. A session file and an MCP
    // claim can list the same ID, even with different worktree paths.
    // trace:BUG-2860 | ai:codex
    let mut siblings_by_id: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut siblings_by_tree: HashMap<&std::path::Path, Vec<usize>> = HashMap::new();
    for (index, lease) in leases.iter().enumerate().skip(start) {
        #[cfg(test)]
        SIBLING_CANDIDATES.with(|count| count.set(count.get() + 1));
        siblings_by_id.entry(&lease.id).or_default().push(index);
        if !lease.worktree_path.as_os_str().is_empty() {
            siblings_by_tree
                .entry(&lease.worktree_path)
                .or_default()
                .push(index);
        }
    }
    progress.finish("list", started);
    let mut release_gone = gone_tree_releaser(project_root);
    // Every lease on one worktree is classified together, before any of them
    // is torn down: reaping one must not make a sibling look on-branch (its
    // checkout gone) and so reapable. A later sibling waits for the next pass.
    let mut classified: HashSet<String> = HashSet::new();
    let mut reapable: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let (expired, pr_terminal) = (&expired, &pr_terminal);
    let mut admit = |next: Option<&str>, progress: &mut ReapProgress, first_check: bool| {
        if (!first_check && expired()) || !checkpoint(next) {
            return None;
        }
        progress.next_session = next.map(str::to_owned);
        (first_check || !expired()).then_some(())
    };
    let visit = |listed: &SessionLease, progress: &mut ReapProgress| {
        let first = hygiene_clock.is_some() && progress.visited == 0;
        if expired() && !first {
            return None;
        }
        if deadline.get().is_none() {
            start_budget();
        }
        let Some(mut lease) = read(listed, progress) else {
            return Some(false);
        };
        if !expired() && initially_missing.contains(&lease.worktree_path) {
            admit(Some(&lease.id), progress, first)?;
            // The save takes time, and the claim can change. trace:BUG-2860 | ai:claude
            if hygiene_clock.is_some() {
                let Some(current) = read(listed, progress) else {
                    return Some(false);
                };
                lease = current;
            }
            if (hygiene_clock.is_none() || !expired())
                && progress.time("teardown", || release_gone(&lease))
            {
                let outcome = "reaped — its worktree is gone, owner exited";
                progress.outcomes.push((lease.id, outcome.into()));
                return Some(true);
            }
        }
        if !first && expired() {
            return None;
        }
        if !classified.contains(&lease.id) {
            let started = Instant::now();
            let classify = scan.get_or_insert_with(|| {
                let classify = crate::forge_lookup::with_forge_lookup_deadline_at(ceiling, || {
                    lease_scanner(project_root, &leases, move |pr| {
                        (!expired()).then(|| pr_terminal(pr)).flatten()
                    })
                });
                start_budget();
                classify
            });
            // Only the first listed group gets the full pass budget.
            // trace:BUG-2860 | ai:codex
            let next = if listed.id == leases[start].id {
                leases.get(start + 1).map(|l| l.id.as_str())
            } else {
                Some(listed.id.as_str())
            };
            let mut by_id = siblings_by_id[listed.id.as_str()].as_slice();
            let mut by_tree = siblings_by_tree
                .get(listed.worktree_path.as_path())
                .map_or(&[][..], Vec::as_slice);
            // Merge the two ordered lists, yielding a row matching both only once.
            let siblings = std::iter::from_fn(|| {
                let index = by_id.first().into_iter().chain(by_tree.first()).min()?;
                if by_id.first() == Some(index) {
                    by_id = &by_id[1..];
                }
                if by_tree.first() == Some(index) {
                    by_tree = &by_tree[1..];
                }
                Some(&leases[*index])
            });
            let mut report = ReapReport::default();
            for sibling in siblings {
                #[cfg(test)]
                SIBLING_CANDIDATES.with(|count| count.set(count.get() + 1));
                let first_check = first && sibling.id == listed.id;
                if !first_check && expired() {
                    break;
                }
                if classified.insert(sibling.id.clone()) {
                    if let Some(current) = read(sibling, progress) {
                        admit(next, progress, first_check)?;
                        crate::forge_lookup::with_forge_lookup_deadline_at(deadline.get(), || {
                            classify(&current, &mut report)
                        });
                        if expired() {
                            break;
                        }
                    }
                }
            }
            if protect_caches {
                progress.clone_cache_names.extend(report.clone_cache_names);
            }
            progress.skipped.extend(report.skipped);
            reapable.extend(
                report
                    .reapable
                    .into_iter()
                    .map(|r| (r.session, r.branch_tip)),
            );
            progress.finish("classify", started);
        }
        if expired() {
            // Even after an overlong setup, count the first check. An expired
            // pass never starts a teardown on the strength of that check.
            return first.then_some(false);
        }
        let Some(tip) = reapable.remove(&lease.id) else {
            return Some(false);
        };
        progress.next_session = Some(listed.id.clone());
        if hygiene_clock.is_some() {
            admit(Some(&lease.id), progress, false)?;
        }
        let Some(current) = read(listed, progress) else {
            return Some(false);
        };
        if hygiene_clock.is_none() {
            admit(Some(&current.id), progress, false)?;
        } else if expired() {
            return first.then_some(false);
        }
        let outcome = progress.time("teardown", || {
            crate::forge_lookup::with_forge_lookup_deadline_at(deadline.get(), || {
                teardown(project_root, &current, tip.as_deref())
            })
        });
        let reaped = outcome.starts_with("reaped");
        progress.outcomes.push((current.id, outcome));
        Some(reaped)
    };
    visit_sessions(&leases[start..], &mut progress, visit);
    let visited = &leases[start..start + progress.visited];
    let was_visited = |id: &str| visited.binary_search_by(|l| l.id.as_str().cmp(id)).is_ok();
    progress.skipped.retain(|row| was_visited(&row.session));
    if progress.reached_end && protect_caches {
        progress.observed_leases.extend(leases);
    }
    if progress.next_session.is_none() && hygiene_clock.is_none() && checkpoint(None) && !expired()
    {
        let started = Instant::now();
        for pin in crate::seat_clone::orphan_pins(project_root)
            .iter()
            .take_while(|_| !expired())
        {
            release_orphan_pins(project_root, std::slice::from_ref(pin));
        }
        progress.finish("orphan-pins", started);
    }
    progress
}

#[derive(Default, Debug)]
pub(crate) struct ReapProgress {
    pub visited: usize,
    pub reaped: usize,
    pub next_session: Option<String>,
    pub started_at_first: bool,
    pub reached_end: bool,
    pub agent_gc: Option<Result<usize, String>>,
    pub outcomes: Vec<(String, String)>,
    pub skipped: Vec<ReapRow>,
    pub clone_cache_names: HashSet<std::ffi::OsString>,
    pub observed_leases: Vec<SessionLease>,
    pub(crate) sub_phases: Vec<(&'static str, std::time::Duration)>,
}

impl ReapProgress {
    fn finish(&mut self, phase: &'static str, started: Instant) {
        if let Some((_, elapsed)) = self.sub_phases.iter_mut().find(|(name, _)| *name == phase) {
            *elapsed += started.elapsed();
        } else {
            self.sub_phases.push((phase, started.elapsed()));
        }
    }

    fn time<T>(&mut self, phase: &'static str, action: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let result = action();
        self.finish(phase, started);
        result
    }
}

fn visit_sessions(
    leases: &[SessionLease],
    progress: &mut ReapProgress,
    mut visit: impl FnMut(&SessionLease, &mut ReapProgress) -> Option<bool>,
) {
    for lease in leases {
        progress.next_session = Some(lease.id.clone());
        let Some(reaped) = visit(lease, progress) else {
            return;
        };
        progress.reaped += usize::from(reaped);
        progress.visited += 1;
    }
    progress.next_session = None;
    progress.reached_end = true;
}

/// What one quiet reap did: the agent-registry GC (removed count, or why it
/// failed) and every reapable lease's `(session, outcome)` line — `reaped
/// …`, `skipped …` or `failed …`, exactly as `reap_one` reports it.
// trace:TASK-1915 | ai:claude
#[derive(Debug)]
pub(crate) struct QuietReap {
    pub(crate) agent_gc: Result<usize, String>,
    pub(crate) leases: Vec<(String, String)>,
}

/// [`reap_quiet`] with every outcome kept, so the drive tick can ledger
/// what the reap did beyond releasing leases (TASK-1915 F4).
// trace:TASK-1915 | ai:claude
pub(crate) fn reap_quiet_outcomes(project_root: &std::path::Path) -> QuietReap {
    reap_quiet_with_report(project_root).0
}

// trace:TASK-3858 | ai:codex
pub(crate) fn reap_quiet_with_report(project_root: &std::path::Path) -> (QuietReap, ReapReport) {
    let agent_gc = agent_registry::gc_dead_agents(project_root, false, None)
        .map(|r| r.removed_count())
        .map_err(|e| format!("{e:#}"));
    // A dead lease whose tree was deleted by hand has nothing left to check;
    // release it before the scan so a clone pin it held reads as orphaned.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
    let gone: Vec<(String, String)> = release_gone_worktree_leases(project_root)
        .into_iter()
        .map(|(id, _)| {
            (
                id,
                "reaped — its worktree is gone, owner exited".to_string(),
            )
        })
        .collect();
    let report = scan_reapable_leases(project_root);
    release_orphan_pins(project_root, &report.orphan_pins); // trace:TASK-2053 | ai:claude
    if report.reapable.is_empty() {
        return (
            QuietReap {
                agent_gc,
                leases: gone,
            },
            report,
        );
    }
    let leases = list_leases(project_root);
    let leases = gone
        .into_iter()
        .chain(
            report
                .reapable
                .iter()
                .filter_map(|row| {
                    leases
                        .iter()
                        .find(|l| l.id == row.session)
                        .map(|lease| (lease, row.branch_tip.as_deref()))
                })
                .map(|(lease, tip)| (lease.id.clone(), reap_one(project_root, lease, tip))),
        )
        .collect();
    (QuietReap { agent_gc, leases }, report)
}

// trace:TASK-3902 | ai:codex
fn reapable_summary(count: usize) -> String {
    match count {
        0 => "No session is reapable.".to_owned(),
        1 => "1 session is reapable:".to_owned(),
        _ => format!("{count} sessions are reapable:"),
    }
}

// trace:TASK-3902 | ai:codex
#[cfg(test)]
#[test]
fn task_3902_reap_summary_defers_to_each_sessions_reason() {
    assert_eq!(reapable_summary(0), "No session is reapable.");
    assert_eq!(reapable_summary(1), "1 session is reapable:");
    assert_eq!(reapable_summary(2), "2 sessions are reapable:");
}

// The reapable-predicate matrix + the process-exited derivation.
// trace:TASK-1177 | ai:claude
#[cfg(test)]
#[path = "tests/task_1177_session_reap_tests.rs"]
mod task_1177_session_reap_tests;

// The NOTIFY predicate matrix (finished-but-still-live → safe-to-exit notice).
// trace:FR-284 | ai:claude
#[cfg(test)]
#[path = "tests/fr_284_session_notify_tests.rs"]
mod fr_284_session_notify_tests;

// The CHAIN-slice suggest-block emission + no-op cases.
// trace:TASK-1179 | ai:claude
#[cfg(test)]
#[path = "tests/task_1179_chain_suggest_tests.rs"]
mod task_1179_chain_suggest_tests;

// Batched-integration merge signal, against fixture git repos.
// trace:BUG-1657 | ai:claude
#[cfg(test)]
#[path = "tests/bug_1657_batched_reap_tests.rs"]
mod bug_1657_batched_reap_tests;

#[cfg(test)]
#[path = "tests/bug_2970_review_claim_tests.rs"]
mod bug_2970_review_claim_tests;

// Reap polish: scoped missing worktree removal and porcelain -z lock detection.
// trace:TASK-1543 | ai:antigravity
#[cfg(test)]
#[path = "tests/task_1543_reap_polish_tests.rs"]
mod task_1543_reap_polish_tests;

// Registration clear claims the worktree path atomically (fail closed).
// trace:BUG-1694 | ai:claude
#[cfg(test)]
#[path = "tests/bug_1694_registration_clear_claim_tests.rs"]
mod bug_1694_registration_clear_claim_tests;

// Protected-checkout lease release + no-pid owner attribution.
// trace:BUG-2197 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2197_dead_lease_release_tests.rs"]
mod bug_2197_dead_lease_release_tests;

// Finished sessions' leases: gone-worktree release, reviewer-exit release,
// and session-id round trip. trace:BUG-b6b1278890774ef993d2ebc327862470-024 | ai:claude
#[cfg(test)]
#[path = "tests/bug_home_024_finished_lease_tests.rs"]
mod bug_home_024_finished_lease_tests;
