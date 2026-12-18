//! `aida session hygiene` — the scheduled, model-free cleanup pass.
//!
//! On 2026-11-03 `aida ps` had piled up about 51 stale, 9 orphaned and 28
//! salvageable rows, and the disk reached 99% with 305.7 GiB reclaimable,
//! because session reap, agent gc and worktree reclaim only ran when an
//! advisor swept by hand. This command runs all three in one pass, so the
//! project registers it as an hourly substrate job (`session-hygiene` in
//! `.aida/config.toml`):
//!
//! 1. **Reap** eligible exited sessions. This is the same per-lease reap as
//!    `aida session reap --yes`, via [`session_reap::reap_quiet`]. It
//!    never releases a protected-checkout lease, which is an operator-typed
//!    act (BUG-2197).
//! 2. **Agent gc**: dead-PID registry rows. A row in a pid namespace this
//!    process cannot observe reads unknown, never dead, so it is kept.
//! 3. **Reclaim** worktree `target/` caches idle for at least
//!    `--idle-hours` (default 24), with every `aida worktree reclaim` rail
//!    on: no live lease, no open PR, no main checkout, no store, and no agent
//!    scratch (job `tmp/` and session scratch are not regenerable).
//! 4. **Expire** this host's day-old review claims whose holder is gone (local commit).
//!
//! It never commits, stashes or deletes uncommitted work. A salvageable tree
//! (dead process, dirty worktree) is only *reported*.
//!
//! **Routing.** The run exits 0 and stays silent to the seats unless it has
//! to keep something a seat must act on. Today those are: salvageable work
//! idle for at least `--idle-hours`, a reap refused because mail retention
//! is not activated, an unreadable worktree state, and a reap, gc or delete
//! that failed. Then it exits
//! non-zero and its last stderr line names each item and the act it needs.
//! The scheduler routes that line to the advisor through
//! `session-hygiene-route` (`on = ["CronJobFailed:session-hygiene"]`).
//!
//! **Budget.** The scheduler kills a child at its timeout, and a killed run
//! routes as "did not finish". Everything after the reap runs against
//! [`SOFT_BUDGET`]: the reclaim step is skipped (noted, exit 0) once it is
//! spent, and a reclaim that starts in time checks the deadline before every
//! deletion, deferring the rest to the next hourly run instead of being
//! killed mid-delete.
// trace:STORY-2351 | ai:claude

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{collections::HashSet, ffi::OsString};

use anyhow::Result;

use crate::coordination::review_expiry::expire_review_claims;
use crate::dispatch_health_ps::{self, DispatchState};
use crate::session_reap::{self, clone_cache_name};
use crate::worktree_reclaim::{self, human_bytes, ReclaimOptions};

/// Default idle threshold for reclaiming a cache and for routing
/// salvageable work.
pub(crate) const DEFAULT_IDLE_HOURS: u64 = 24;

/// Once this much wall time is spent, the reclaim step defers to the next run.
/// The scheduler's kill budget for this job is
/// [`crate::maintenance_schedule`]'s hygiene timeout, well above this.
pub(crate) const SOFT_BUDGET: Duration = Duration::from_secs(180);
// trace:BUG-2970 | ai:claude — lock admission and a local commit end before the 300 s kill.
const CLAIM_EXPIRY_START_LIMIT: Duration = Duration::from_secs(240);
const DETECTION_BUDGET: Duration = Duration::from_secs(20);
const PIN_BUDGET: Duration = Duration::from_secs(30);
pub(super) const CURSOR: &str = ".aida/hygiene-reap-cursor";

/// `aida session hygiene` options.
// trace:STORY-2351 | ai:claude
#[derive(Debug, Clone)]
pub(crate) struct HygieneOptions {
    pub dry_run: bool,
    pub idle_hours: u64,
}

/// The reclaim options the hygiene pass uses. Every rail stays on, and the
/// idle window is the hygiene threshold, so only caches idle at least that
/// long are candidates.
// trace:STORY-2351 | ai:claude
pub(crate) fn reclaim_options(opts: &HygieneOptions) -> ReclaimOptions {
    ReclaimOptions {
        apply: !opts.dry_run,
        min_age_mins: opts.idle_hours.saturating_mul(60),
        target_pct: None,
        include_live: false,
        include_open_prs: false,
        json: false,
        scratch_age_days: crate::scratch_reclaim::DEFAULT_MIN_AGE_DAYS,
        no_scratch: true,
    }
}

/// A salvageable row from `aida ps`: dead process, uncommitted work.
// trace:STORY-2351 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SalvageCandidate {
    pub session: String,
    pub worktree: PathBuf,
    /// Seconds since the session last showed activity: the newest
    /// uncommitted file's mtime, else the newest of the lease file, its
    /// activity log and the worktree root. `None` when none could be read;
    /// the route then makes no idle-time claim. Never the lease's
    /// `started_at`, which is session age, not idle time.
    pub idle_secs: Option<u64>,
    /// The `aida ps` next-command hint for the row.
    pub hint: Option<String>,
}

/// Something the pass kept that a seat must act on.
// trace:STORY-2351 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeepItem {
    pub what: String,
    pub act: String,
}

/// What one hygiene pass did.
// trace:STORY-2351 | ai:claude
#[derive(Debug, Default)]
pub(crate) struct HygieneOutcome {
    /// `(session, outcome)` per lease the reap touched, as `reap_one` words it.
    pub reap: Vec<(String, String)>,
    pub(crate) visited: Option<SessionVisits>,
    pub(crate) pins: Option<(usize, usize, usize)>,
    pub(crate) cache_names: HashSet<OsString>,
    // trace:TASK-3858 | ai:codex
    pub scan_skipped: Vec<crate::session_reap::ReapRow>,
    /// Agent-registry rows removed, or why gc failed.
    pub agent_gc: Option<Result<usize, String>>,
    // trace:BUG-2970 | ai:claude
    pub expired_claims: Option<Result<usize, String>>,
    pub expiry_skipped: bool,
    /// Caches deleted (or, on a dry run, that would be).
    pub reclaimed: Vec<(PathBuf, u64)>,
    pub reclaim_failed: Vec<(PathBuf, String)>,
    /// Caches the reclaim left for the next run because the budget ran out.
    pub reclaim_deferred: usize,
    /// Why reclaim did not run, when it did not.
    pub reclaim_skipped: Option<String>,
    pub salvageable: Vec<SalvageCandidate>,
    /// Probe failures kept separately from salvageable work.
    // trace:BUG-2627 | ai:codex
    pub unknown: Vec<KeepItem>,
}

#[derive(Debug)]
pub(crate) struct SessionVisits {
    count: usize,
    complete: bool,
    reached_end: bool,
    cursor_failed: bool,
}

/// The pure routing decision: what the pass kept that a seat must act on.
/// Anything not listed here is either done or will resolve on its own (a
/// live session reaps once it exits; a fresh salvageable tree may still be
/// recovered by its owner).
// trace:STORY-2351 | ai:claude
pub(crate) fn keep_items(outcome: &HygieneOutcome, idle_hours: u64) -> Vec<KeepItem> {
    let idle_secs = idle_hours.saturating_mul(3600);
    let mut items = outcome.unknown.clone();
    for (session, line) in &outcome.reap {
        if line.contains(aida_core::mailbox_lifecycle::ACTIVATION_COMMAND) {
            items.push(KeepItem {
                what: format!("session {session} kept: mail retention is not activated"),
                act: format!(
                    "run `{}`, then activate retention so the next hygiene run can reap it",
                    aida_core::mailbox_lifecycle::ACTIVATION_COMMAND
                ),
            });
        } else if line.starts_with("failed") {
            items.push(KeepItem {
                what: format!("session {session} reap {line}"),
                act: "inspect it and run `aida session reap` by hand".to_string(),
            });
        }
    }
    if let Some(Err(e)) = &outcome.agent_gc {
        items.push(KeepItem {
            what: format!("agent gc failed: {e}"),
            act: "run `aida agent gc` by hand to see the error".to_string(),
        });
    }
    for (path, err) in &outcome.reclaim_failed {
        items.push(KeepItem {
            what: format!("cache {} could not be deleted: {err}", path.display()),
            act: "check its permissions, then run `aida worktree reclaim --apply`".to_string(),
        });
    }
    for c in &outcome.salvageable {
        // An unknown idle time still routes (the tree is salvageable and
        // nothing shows it alive), but makes no hours claim.
        let idle = match c.idle_secs {
            Some(secs) if secs < idle_secs => continue,
            Some(secs) => format!("untouched for {}h", secs / 3600),
            None => "idle time unknown".to_string(),
        };
        items.push(KeepItem {
            what: format!(
                "salvageable work in {} (session {}) {idle}",
                c.worktree.display(),
                c.session,
            ),
            act: c.hint.clone().unwrap_or_else(|| {
                format!(
                    "inspect it with `git -C {} status`, then commit it on its branch or discard it",
                    c.worktree.display()
                )
            }),
        });
    }
    items
}

/// The one line the scheduler routes: the child's last stderr line.
// trace:STORY-2351 | ai:claude
pub(crate) fn route_line(items: &[KeepItem]) -> String {
    let body = items
        .iter()
        .map(|i| format!("{} — {}", i.what, i.act))
        .collect::<Vec<_>>()
        .join("; ")
        // Keep multiline paths and probe errors inside the routed line. trace:BUG-2860 | ai:codex
        .replace(['\r', '\n'], " ");
    format!(
        "session hygiene kept {} item(s) that need the advisor: {body}",
        items.len()
    )
}

/// The human summary printed on stdout.
// trace:STORY-2351 | ai:claude
pub(crate) fn render_summary(outcome: &HygieneOutcome, dry_run: bool) -> String {
    let mut out = String::new();
    let verb = if dry_run { "would reap" } else { "reaped" };
    let reaped = outcome
        .reap
        .iter()
        .filter(|(_, l)| l.starts_with("reaped"))
        .count();
    out.push_str(&format!("reap      : {verb} {reaped} session(s)\n"));
    for (session, line) in &outcome.reap {
        if !line.starts_with("reaped") {
            out.push_str(&format!("  {session}  {line}\n"));
        }
    }
    for row in &outcome.scan_skipped {
        out.push_str(&format!("  {}  skipped — {}\n", row.session, row.reason));
    }
    if let Some(visited) = &outcome.visited {
        out.push_str(&format!("  visited {} session(s)", visited.count));
        if !visited.complete && !visited.cursor_failed {
            out.push_str(if visited.reached_end {
                "; the next run starts at the first session"
            } else {
                "; the next run continues there"
            });
        }
        out.push('\n');
    }
    if let Some((released, left, unreached)) = outcome.pins {
        out.push_str(&format!(
            "pins      : released {released}; {left} left ({unreached} not reached in time)\n"
        ));
    }
    match &outcome.agent_gc {
        Some(Ok(n)) => out.push_str(&format!(
            "agent gc  : {} {n} dead registry row(s)\n",
            if dry_run { "would remove" } else { "removed" }
        )),
        Some(Err(e)) => out.push_str(&format!("agent gc  : FAILED — {e}\n")),
        None => out.push_str("agent gc  : not run\n"),
    }
    // trace:BUG-2970 | ai:claude
    let claims = match &outcome.expired_claims {
        _ if outcome.expiry_skipped => "skipped — no time left in this run".into(),
        Some(Ok(n)) if *n > 0 && dry_run => {
            format!("{n} candidate review claim(s) (at most 500 removed per run)")
        }
        Some(Ok(n)) if *n > 0 => format!("removed {n} expired review claim(s) in the local store; the next store sync publishes it"),
        Some(Err(e)) => format!("kept, the next run tries again: {}", e.replace('\n', " ")),
        _ => String::new(),
    };
    if !claims.is_empty() {
        out.push_str(&format!("claims    : {claims}\n"));
    }
    if let Some(why) = &outcome.reclaim_skipped {
        out.push_str(&format!("reclaim   : skipped — {why}\n"));
    } else {
        let bytes: u64 = outcome.reclaimed.iter().map(|(_, b)| b).sum();
        out.push_str(&format!(
            "reclaim   : {} {} across {} idle cache(s)\n",
            if dry_run { "would free" } else { "freed" },
            human_bytes(bytes),
            outcome.reclaimed.len()
        ));
        if outcome.reclaim_deferred > 0 {
            out.push_str(&format!(
                "  deferred {} cache(s) to the next run: the {}s budget was spent\n",
                outcome.reclaim_deferred,
                SOFT_BUDGET.as_secs()
            ));
        }
        for (path, err) in &outcome.reclaim_failed {
            out.push_str(&format!("  FAILED {}  — {err}\n", path.display()));
        }
    }
    out.push_str(&format!(
        "salvage   : {} salvageable tree(s) left untouched\n",
        outcome.salvageable.len()
    ));
    out
}

/// Salvageable rows from the same classifier `aida ps` uses.
// trace:STORY-2351 | ai:claude
pub(crate) fn salvage_candidates(
    project_root: &Path,
    unknown: &mut Vec<KeepItem>,
) -> Vec<SalvageCandidate> {
    let (rows, _orphans) = crate::gather_running_work(project_root);
    rows.into_iter()
        .filter_map(|row| {
            let dispatch = row.dispatch.as_ref()?;
            if !matches!(
                dispatch.state,
                DispatchState::Salvageable | DispatchState::Unknown
            ) {
                return None;
            }
            let probe =
                dispatch_health_ps::probe_worktree_from(project_root, &row.lease.worktree_path);
            // The tree may have been cleaned since the row was gathered.
            // Unknown state is not evidence for a salvage notification.
            // trace:BUG-2473 | ai:codex
            if let Some(item) = unknown_probe_item(&row.lease.id, &row.lease.worktree_path, &probe)
            {
                unknown.push(item);
                return None;
            }
            if dispatch.state != DispatchState::Salvageable || !probe.dirty {
                return None;
            }
            let idle_secs = probe.dirty_newest_mtime_age_secs.or_else(|| {
                dispatch_health_ps::newest_mtime_age_secs(
                    &activity_paths(project_root, &row.lease.id, &row.lease.worktree_path),
                    std::time::SystemTime::now(),
                )
            });
            Some(SalvageCandidate {
                session: row.lease.id.chars().take(8).collect(),
                worktree: row.lease.worktree_path.clone(),
                idle_secs,
                hint: dispatch.hint.clone(),
            })
        })
        .collect()
}

// Keep failed inspection distinct from evidence of work, including when a
// second probe fails after the row was classified. Never recommend a commit.
// trace:BUG-2627 | ai:codex
pub(crate) fn unknown_probe_item(
    session: &str,
    worktree: &Path,
    probe: &dispatch_health_ps::WorktreeGitProbe,
) -> Option<KeepItem> {
    let why = probe.error.as_ref()?;
    Some(KeepItem {
        what: format!(
            "session {} in {}: dirty state unknown: {why}",
            session.chars().take(8).collect::<String>(),
            worktree.display()
        ),
        act: "restore probe access, then retry `aida session hygiene` before cleanup".into(),
    })
}

/// The idle-time fallback when no dirty path could be stat'd: the files a
/// live session touches (its lease, its activity log) and the worktree root,
/// whose mtime moves when a top-level entry is created or removed.
// trace:STORY-2351 | ai:claude
pub(crate) fn activity_paths(project_root: &Path, lease_id: &str, worktree: &Path) -> Vec<PathBuf> {
    vec![
        crate::leases::lease_path(project_root, lease_id),
        crate::leases::session_activity_path(project_root, lease_id),
        worktree.to_path_buf(),
    ]
}

/// The reclaim step, in-process, worktree caches only, stopping between
/// deletions once `deadline` passes.
// trace:STORY-2351 | ai:claude
pub(super) fn reclaim(
    project_root: &Path,
    opts: &HygieneOptions,
    deadline: Instant,
    outcome: &mut HygieneOutcome,
) {
    if outcome.visited.as_ref().is_some_and(|v| !v.complete) {
        outcome.reclaim_skipped = Some("kept caches until all sessions are visited".into());
        return;
    }
    let ropts = reclaim_options(opts);
    let survey = match worktree_reclaim::survey_from_env(project_root, &ropts) {
        Ok(s) => s,
        Err(e) => {
            outcome.reclaim_skipped = Some(format!("could not survey caches: {e:#}"));
            return;
        }
    };
    let mut plan = worktree_reclaim::plan(&survey);
    if !opts.dry_run {
        let dir = crate::leases::leases_dir(project_root);
        let fresh = match dir.join(".").try_exists() {
            Ok(true) => crate::leases::list_leases_strict_all(project_root),
            Ok(false) => Ok(Vec::new()),
            Err(error) => Err(format!("could not inspect {}: {error}", dir.display())),
        };
        match fresh {
            Ok(leases) => outcome
                .cache_names
                .extend(leases.iter().filter_map(clone_cache_name)),
            Err(error) => {
                outcome.reclaim_skipped = Some(error);
                return;
            }
        }
    }
    // Private clones do not appear in git worktree list. A retained lease
    // still owns its shared cargo cache even after the owner process exits.
    // trace:STORY-3059 | ai:codex
    if let Some(root) = &survey.cache_root {
        plan.reclaim.retain(|entry| {
            entry.target.parent() != Some(root)
                || !entry
                    .target
                    .file_name()
                    .is_some_and(|name| outcome.cache_names.contains(name))
        });
    }
    if opts.dry_run {
        outcome.reclaimed = plan
            .reclaim
            .iter()
            .map(|r| (r.target.clone(), r.bytes))
            .collect();
        return;
    }
    match worktree_reclaim::apply_until(&plan, deadline, |p| std::fs::remove_dir_all(p)) {
        Ok(done) => {
            outcome.reclaimed = done.deleted;
            outcome.reclaim_failed = done.failed;
            outcome.reclaim_deferred = done.deferred.len();
        }
        Err(e) => outcome
            .reclaim_failed
            .push((plan.main_root.clone(), format!("{e:#}"))),
    }
}

/// `aida session hygiene`.
// trace:STORY-2351 | ai:claude
pub(crate) fn run(opts: &HygieneOptions) -> Result<()> {
    let started = Instant::now();
    let project_root = crate::main_worktree_root_from(&crate::find_project_root()?);
    let mut outcome = HygieneOutcome::default();

    let report = if opts.dry_run {
        outcome.agent_gc = Some(
            crate::agent_registry::gc_dead_agents(&project_root, true, None)
                .map(|r| r.removed_count())
                .map_err(|e| format!("{e:#}")),
        );
        let mut report = crate::session_reap::scan_reapable(&project_root);
        outcome.reap = report
            .reapable
            .drain(..)
            .map(|row| (row.session, format!("reaped (dry run) — {}", row.reason)))
            .collect();
        report
    } else {
        let outcome = apply_with_detection(&project_root, started + DETECTION_BUDGET);
        return finish_hygiene(&project_root, opts, started, outcome);
    };
    outcome.scan_skipped = report.skipped;
    outcome.cache_names = report.clone_cache_names;
    finish_hygiene(&project_root, opts, started, outcome)
}

pub(super) fn finish_hygiene(
    root: &Path,
    opts: &HygieneOptions,
    started: Instant,
    mut outcome: HygieneOutcome,
) -> Result<()> {
    outcome.salvageable = salvage_candidates(root, &mut outcome.unknown);
    after_reap(
        started,
        &mut outcome,
        |deadline, outcome| reclaim(root, opts, deadline, outcome),
        || expire_review_claims(&root.join(".aida-store"), chrono::Utc::now(), opts.dry_run),
    );
    print!("{}", render_summary(&outcome, opts.dry_run));
    let items = keep_items(&outcome, opts.idle_hours);
    if items.is_empty() {
        return Ok(());
    }
    for item in &items {
        println!("KEEP  {} — {}", item.what, item.act);
    }
    // The scheduler routes the child's last stderr line; the error is it.
    anyhow::bail!("{}", route_line(&items))
}

/// Reclaim first, then claim expiry if it can still start. trace:BUG-2970 | ai:claude
pub(crate) fn after_reap(
    started: Instant,
    outcome: &mut HygieneOutcome,
    reclaim: impl FnOnce(Instant, &mut HygieneOutcome),
    expire: impl FnOnce() -> Result<usize>,
) {
    if started.elapsed() >= SOFT_BUDGET && outcome.visited.as_ref().is_none_or(|v| v.complete) {
        outcome.reclaim_skipped = Some(format!(
            "the {}s budget was spent on reap; deferred to the next run",
            SOFT_BUDGET.as_secs()
        ));
    } else {
        reclaim(started + SOFT_BUDGET, outcome);
    }
    outcome.expiry_skipped = started.elapsed() >= CLAIM_EXPIRY_START_LIMIT;
    if !outcome.expiry_skipped {
        outcome.expired_claims = Some(expire().map_err(|e| format!("{e:#}")));
    }
}

// trace:TASK-3902 | ai:codex
pub(crate) fn apply_with_detection(project_root: &Path, deadline: Instant) -> HygieneOutcome {
    if Instant::now() >= deadline {
        println!("Unshipped-work detection skipped (deadline elapsed); continuing cleanup.");
    } else {
        crate::session_reap::detect_unshipped_work(project_root, deadline);
    }
    apply_bounded(project_root, Instant::now, crate::shift::save_reap_cursor)
}

// trace:BUG-2860 | ai:codex
pub(super) fn apply_bounded(
    root: &Path,
    now: impl Fn() -> Instant,
    mut write: impl FnMut(&Path, Option<&str>) -> bool,
) -> HygieneOutcome {
    let path = root.join(CURSOR);
    let id = crate::shift::load_reap_cursor(&path)
        .filter(|id| id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let cursor = session_reap::ReapCursor::Hygiene(id.as_deref(), &now);
    let mut failed = false;
    let mut save = |next: Option<&str>| {
        let written = write(&path, next);
        failed |= !written;
        written
    };
    let progress = session_reap::reap_quiet(root, cursor, || false, &mut save);
    save(progress.next_session.as_deref());
    let complete = progress.started_at_first && progress.reached_end && !failed;
    let pin_deadline = now() + PIN_BUDGET;
    let pins = crate::seat_clone::orphan_pins(root);
    let (mut attempted, mut released) = (0, 0);
    for pin in pins.iter().take_while(|_| now() < pin_deadline) {
        attempted += 1;
        let lines = session_reap::release_orphan_pins(root, std::slice::from_ref(pin));
        released += usize::from(lines[0].starts_with("released "));
    }
    let mut cache_names = progress.clone_cache_names;
    if complete {
        cache_names.extend(progress.observed_leases.iter().filter_map(clone_cache_name));
    }
    let failure = failed.then(|| KeepItem {
        what: format!("session reap could not write cursor {}", path.display()),
        act: "make sure .aida is writable and has free space, remove anything at the cursor path if it is not a regular file, then run `aida session hygiene` again".into(),
    });
    HygieneOutcome {
        cache_names,
        agent_gc: progress.agent_gc,
        reap: progress.outcomes,
        scan_skipped: progress.skipped,
        visited: Some(SessionVisits {
            count: progress.visited,
            complete,
            reached_end: progress.reached_end,
            cursor_failed: failed,
        }),
        pins: (!pins.is_empty()).then_some((
            released,
            pins.len() - released,
            pins.len() - attempted,
        )),
        unknown: failure.into_iter().collect(),
        ..Default::default()
    }
}

#[cfg(test)]
#[path = "tests/story_2351_session_hygiene_tests.rs"]
mod story_2351_session_hygiene_tests;
