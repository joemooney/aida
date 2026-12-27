//! `aida pr train` — the STORY-1690 merge train (signed sketch option (b)).
//!
//! Two PRs that are each green can still break main together: each one's CI
//! ran against a main without the other (#2599/#2597). The train lands a batch
//! of approved PRs only after CI has passed on EXACTLY the commit sequence main
//! will receive:
//!
//! 1. every member passes the member gate — open, not a draft (TASK-1378), on
//!    the default branch, no merge hold, an attested approval covering its
//!    head (with the TASK-1960 carry-over), the verdict corpus clear;
//! 2. [`build_with`] stacks one squash commit per member on main, written with the
//!    subject `aida pr ship` would write, and proves each commit's patch-id
//!    equals the member's approved diff — the attestation carry-over proof. A
//!    member that conflicts, or whose diff changes when stacked, is dropped
//!    with its reason and never auto-resolved;
//! 3. [`drive`] tests the train tip (a `train/*` PR, so CI and the train mode
//!    of merge-hold-gate run unchanged), lands a green train by a rebase merge
//!    pinned to its tip — only while main is still the train's base — and on
//!    a test failure bisects by halves, two sub-trains at a time, with no
//!    same-composition rerun (BUG-2577: every observed test red was
//!    deterministic). A one-member train that is red ejects that member. Only
//!    a red with cancellation or pre-test infrastructure evidence is rerun, once.
//!    Main never receives an untested combination.
// trace:STORY-1690 | ai:claude

#[path = "pr_train_check.rs"]
mod check;
#[path = "pr_train_timing.rs"]
pub(crate) mod timing;
pub(crate) use check::{
    next_actors, pr_train_check_handler, record_untrained_ship, CheckOptions, NextActor,
};
// The deputy's readiness read for waiting train requests. trace:BUG-2952 | ai:claude
pub(crate) use check::{collect_report, Evidence, Row};
#[cfg(test)]
pub(crate) use check::{read_only_checks, set_test_check_rows};
// trace:BUG-2767 | ai:claude
#[path = "pr_train_culprit.rs"]
pub(crate) mod culprit;
#[path = "pr_train_journal.rs"]
mod journal;
// trace:TASK-3963 | ai:claude
#[path = "pr_train_regen.rs"]
pub(crate) mod regen;
pub(crate) use journal::TrainJournalBusy;
/// Holds the train run lock in `dir` until dropped (tests only).
#[cfg(test)]
pub(crate) fn hold_run_lock_for_test(dir: &std::path::Path) -> Result<impl Drop> {
    journal::lock(dir)
}
#[path = "pr_train_overlap.rs"]
mod overlap;
// trace:STORY-2823 | ai:claude
#[path = "pr_train_status.rs"]
mod status;
pub(crate) use status::{
    lock_driver, train_ci_live, train_status, LockEvidence, TrainStatusExit, NO_TRAIN_EXIT_CODE,
    ORPHANED_EXIT_CODE,
};
#[path = "pr_train_promotion.rs"]
pub(crate) mod promotion;
// trace:BUG-2750 | ai:codex
#[path = "pr_train_store_refresh.rs"]
mod store_refresh;
#[path = "pr_train_verified.rs"]
mod verified;
#[cfg(test)]
pub(crate) use verified::read_bodies;
pub(crate) use verified::VerifiedTrainMerge; // trace:BUG-2846 | ai:claude
                                             // trace:TASK-3963 | ai:claude
#[cfg(test)]
pub(crate) use verified::verify_structure;

use crate::ci_gate::{check_name_eq, CheckRow, HOLD_GATE_CHECK};
use crate::forge::ChangeState;
use crate::forge::{tier_runs::TierSelection, CommitChecks};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

// trace:TASK-3789 | ai:codex
fn train_progress(message: std::fmt::Arguments<'_>) -> String {
    format!("  {} {message}", chrono::Local::now().format("%H:%M:%S"))
}

/// One finished phase of the final gate between "train PR is green" and the
/// merge call: what it was, how long it took, and how much of that was
/// whole-store reads. The gate is silent otherwise, and a slow phase cannot
/// be told from a hang.
// trace:BUG-2584 | ai:claude
fn final_gate_phase_line(
    label: &str,
    elapsed: std::time::Duration,
    store_loads: u64,
    store_time: std::time::Duration,
) -> String {
    let store = match store_loads {
        0 => String::new(),
        1 => format!(" (1 store read, {:.1}s)", store_time.as_secs_f64()),
        n => format!(" ({n} store reads, {:.1}s)", store_time.as_secs_f64()),
    };
    train_progress(format_args!(
        "final gate: {label} took {:.1}s{store}",
        elapsed.as_secs_f64()
    ))
}

/// Prints its phase line when dropped, so a phase that leaves early on a
/// refusal still reports how long it ran.
// trace:BUG-2584 | ai:claude
struct FinalGatePhase {
    label: String,
    started: std::time::Instant,
    store: (u64, std::time::Duration),
    /// The phase runs one member gate: name its slow steps too.
    // trace:BUG-2584 | ai:claude
    member_gate: bool,
}

impl FinalGatePhase {
    fn start(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            started: std::time::Instant::now(),
            store: crate::gate::dispatch_deps::store_load_totals(),
            member_gate: false,
        }
    }

    /// A phase that runs one member gate.
    // trace:BUG-2584 | ai:claude
    fn start_member_gate(label: impl Into<String>) -> Self {
        reset_gate_steps();
        let mut phase = Self::start(label);
        phase.member_gate = true;
        phase
    }
}

impl Drop for FinalGatePhase {
    fn drop(&mut self) {
        let (loads, load_time) = crate::gate::dispatch_deps::store_load_totals();
        println!(
            "{}",
            final_gate_phase_line(
                &self.label,
                self.started.elapsed(),
                loads.saturating_sub(self.store.0),
                load_time.saturating_sub(self.store.1),
            )
        );
        if let Some(line) = self
            .member_gate
            .then(|| member_gate_steps_line(&self.label))
            .flatten()
        {
            println!("{line}");
        }
    }
}

/// The slow steps of the member gate that just ran on this thread, as one
/// progress line; `None` when no step took a second.
// trace:BUG-2584 | ai:claude
fn member_gate_steps_line(label: &str) -> Option<String> {
    let slow: Vec<String> = gate_step_times()
        .into_iter()
        .filter(|(_, took)| took.as_secs_f64() >= 1.0)
        .map(|(gate, took)| format!("{gate:?} {:.1}s", took.as_secs_f64()))
        .collect();
    (!slow.is_empty()).then(|| {
        train_progress(format_args!(
            "final gate: {label} slow steps: {}",
            slow.join(", ")
        ))
    })
}

/// Run one final-gate phase and print its line when it ends.
// trace:BUG-2584 | ai:claude
fn final_gate_phase<T>(label: &str, phase: impl FnOnce() -> T) -> T {
    let _phase = FinalGatePhase::start(label);
    phase()
}

/// The forge adapter checkpoints active train intent before nested calls and
/// retry attempts. Outside a journaled train the checkpoint is a no-op.
///
/// Returns the deadline the call must finish by, when a scoped read budget
/// (`aida pr train --check --timeout`) is active. Gate modules reach the
/// budget through this existing checkpoint rather than a new outside path.
// trace:STORY-2401 | ai:codex
// trace:TASK-3792 | ai:claude
pub(crate) fn before_train_forge_call(call: &str) -> Result<Option<std::time::Instant>> {
    journal::before(call)?;
    Ok(crate::forge_lookup::forge_lookup_deadline())
}

/// The train PR body line that names its members, `#N@<head>` comma-joined.
/// merge-hold-gate's train mode reads it.
// trace:STORY-1690 | ai:claude
pub(crate) const MEMBERS_LINE: &str = "aida-train-members:";
/// Branch prefix of a train PR; merge-hold-gate keys its train mode on it.
pub(crate) const BRANCH_PREFIX: &str = "train/";
/// The note a train writes into the base's merge-lease; the BUG-2220 rider
/// gate keys live-lease train detection on it.
// trace:BUG-2220 | ai:claude
pub(crate) const TRAIN_LEASE_NOTE: &str = "aida pr train";
/// Two sub-trains test at once while bisecting.
const PARALLEL_SUB_TRAINS: usize = 2;

/// One PR the train may land: its number, the head its approval covers, and
/// the commit message `aida pr ship` would have given its squash merge.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Member {
    pub pr: u64,
    pub head: String,
    pub subject: String,
    pub body: String,
    /// Audit-only trailer retained across journal recovery; never grants cover.
    // trace:STORY-2733 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_audit: Option<String>,
    /// BUG-2214: the mandate cover under which the land step releases this
    /// member's merge-hold, from the gate's most recent cover check (the
    /// pre-land re-gate refreshes it under the merge lease). `None` = no hold
    /// to release.
    // trace:BUG-2214 | ai:claude
    #[serde(skip)]
    pub release: Option<crate::gate::mandate_ship::MandateCover>,
    /// The live mandate cover that admitted this member's spec policy, kept
    /// apart from `release`: a supervised member with no hold left to release
    /// (a human-cleared one) still lands under this cover. Never journaled —
    /// every gate run, including after journal recovery, re-reads it.
    // trace:STORY-2733 | ai:claude
    #[serde(skip)]
    pub cover: Option<crate::gate::mandate_ship::MandateCover>,
    // trace:STORY-3181 | ai:codex
    #[serde(skip)]
    pub coverage_baseline: Option<verified::CoverageBaseline>,
}

impl Member {
    /// The live mandate cover a protected-path audit lands under: the policy
    /// cover, else the hold-release cover. `None` = no live mandate cover.
    // trace:STORY-2733 | ai:claude
    pub(crate) fn live_cover(&self) -> Option<&crate::gate::mandate_ship::MandateCover> {
        self.cover.as_ref().or(self.release.as_ref())
    }
}

/// The live mandate cover the final train refresh binds a member's audit to:
/// today's fresh gate first, else the cover held since the build. A
/// human-cleared hold leaves no release cover, so the policy cover counts.
// trace:STORY-2733 | ai:claude
pub(crate) fn final_live_cover<'a>(
    fresh: &'a Member,
    built: &'a Member,
) -> Option<&'a crate::gate::mandate_ship::MandateCover> {
    fresh.live_cover().or_else(|| built.live_cover())
}

/// A member left off main, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Ejected {
    pub pr: u64,
    pub reason: String,
}

/// A member's commit in a built train.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Car {
    pub member: Member,
    pub commit: String,
    pub patch_id: String,
    /// The registered outputs this car's patch-id leaves out: the keyed
    /// ledger it row-merged (E2), whose row delta covers it, or the derived
    /// outputs it left to the train's regeneration with the tip's file (E1).
    /// trace:TASK-3966 TASK-3973 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_merged: Vec<String>,
}

/// A train built on `base`: `tip` is `base` plus one commit per car.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Built {
    pub base: String,
    pub tip: String,
    pub cars: Vec<Car>,
    pub dropped: Vec<Ejected>,
    /// The tip's regeneration commit on top of the last car. trace:TASK-3963 | ai:claude
    #[serde(default)]
    pub regen: Option<crate::gate::train_generated::RegenCommit>,
    /// Why the train did not regenerate (journaled with the train and named
    /// in its PR body). trace:TASK-3963 | ai:claude
    #[serde(default)]
    pub regen_refused: Option<String>,
}

impl Built {
    pub(crate) fn members(&self) -> Vec<Member> {
        self.cars.iter().map(|c| c.member.clone()).collect()
    }
}

/// The train PR body line for `cars`.
// trace:STORY-1690 | ai:claude
pub(crate) fn members_line(cars: &[Car]) -> String {
    let list: Vec<String> = cars
        .iter()
        .map(|c| format!("{}@{}", c.member.pr, c.member.head))
        .collect();
    format!("{MEMBERS_LINE} {}", list.join(","))
}

/// The members a train PR body names, in order. `None` when the body has no
/// members line, names no member, or any entry is malformed: the merge-hold
/// gate fails closed on it (the rider gate, `train_rider_refusal`, fails
/// open). It parses exactly as merge-hold-gate.yml's bash does (the binding
/// parser); tests/fixtures/train-members-lines.txt holds the cases both are
/// checked against.
// trace:STORY-1690 | ai:claude
pub(crate) fn parse_members_line(body: &str) -> Option<Vec<(u64, String)>> {
    let rest = body
        .lines()
        .find_map(|l| l.trim_start().strip_prefix(MEMBERS_LINE))?;
    let members: Option<Vec<(u64, String)>> = rest
        // The bash gate turns commas into spaces and word-splits.
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (n, sha) = entry.split_once('@')?;
            let n = n.strip_prefix('#').unwrap_or(n);
            let n_ok =
                !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit());
            let sha_ok = sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit());
            if !(n_ok && sha_ok) {
                return None;
            }
            Some((n.parse().ok()?, sha.to_string()))
        })
        .collect();
    members.filter(|m| !m.is_empty())
}

/// The commit message of a member's car: the squash subject (ending in
/// `(#N)`, so `shipped_pr` linkage finds the PR), the squash body, and a
/// trailer naming the approved head the content came from.
// trace:STORY-1690 | ai:claude
pub(crate) fn car_message(m: &Member) -> String {
    let suffix = format!("(#{})", m.pr);
    let subject = m.subject.trim();
    let subject = if subject.ends_with(&suffix) {
        subject.to_string()
    } else {
        format!("{subject} {suffix}")
    };
    // Keep Member.body intact for admission and merge policy. Only the landed
    // commit's completion trailers are restricted to the PR's claims.
    // trace:BUG-2635 | ai:codex
    let completion_body = crate::trailer_coverage::restrict_body_to_claims(
        &m.body,
        &crate::trailer_coverage::commit_completion_ids(&subject),
    );
    let body = completion_body.trim();
    let mut trailer = format!("Aida-Train-Member: #{} at {}", m.pr, m.head);
    // trace:STORY-2733 | ai:codex
    if let Some(audit) = &m.gate_audit {
        trailer.push_str(&format!("\n{audit}"));
    }
    if body.is_empty() {
        format!("{subject}\n\n{trailer}\n")
    } else {
        format!("{subject}\n\n{body}\n\n{trailer}\n")
    }
}

#[cfg(test)]
pub(crate) fn build(repo: &Path, base: &str, members: &[Member]) -> Result<Built> {
    build_with(repo, base, members, Default::default())
}

/// Build a train on `base` from `members`, in order, in `repo`'s object store
/// (no worktree is touched). For each member: the member's own diff is
/// `merge-base(base, head)..head`; its car is git's merge of that diff onto
/// the train so far, committed with [`car_message`]; and the car's patch-id
/// must equal the member's. A conflict, an empty diff, criss-cross history or
/// a patch-id that changes when stacked drops the member with its reason.
// trace:STORY-1690 | ai:claude
/// A configured ledger can recover a strict ejection through its E2 row merge.
// trace:TASK-3966 | ai:claude
pub(crate) fn build_with(
    repo: &Path,
    base: &str,
    members: &[Member],
    ledger: crate::gate::train_generated::Tolerance,
) -> Result<Built> {
    let base = rev_parse(repo, base).with_context(|| format!("train base `{base}`"))?;
    let mut tip = base.clone();
    let mut cars = Vec::new();
    let mut dropped = Vec::new();
    for m in members {
        let car = add_car_with_ledger(repo, &base, &tip, m, ledger);
        match car {
            Ok(car) => {
                tip = car.commit.clone();
                cars.push(car);
            }
            Err(reason) => dropped.push(Ejected {
                pr: m.pr,
                reason: format!("{reason:#}"),
            }),
        }
    }
    Ok(Built {
        base,
        tip,
        cars,
        dropped,
        regen: None,
        regen_refused: None,
    })
}

fn add_car(repo: &Path, base: &str, tip: &str, m: &Member) -> std::result::Result<Car, String> {
    let head = rev_parse(repo, &m.head).map_err(|_| {
        format!(
            "its approved head {} is not available locally",
            short(&m.head)
        )
    })?;
    let fork = git(repo, &["merge-base", "--all", base, &head]).map_err(|e| e.to_string())?;
    let fork = match fork.split_whitespace().collect::<Vec<_>>().as_slice() {
        [one] => one.to_string(),
        [] => return Err("it shares no history with main".to_string()),
        _ => {
            return Err(
                "its history has more than one merge base with main (criss-cross); \
                 merge main into the PR and re-train"
                    .to_string(),
            )
        }
    };
    let want = crate::gate::review_carryover::patch_id(repo, &fork, &head)
        .map_err(|e| format!("its own diff has no patch-id: {}", e.reason()))?;
    let out = git_raw(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "--merge-base",
            &fork,
            tip,
            &head,
        ],
    )
    .map_err(|e| e.to_string())?;
    let tree = match out.status.code() {
        Some(0) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string(),
        Some(1) => return Err(CONFLICT.to_string()),
        _ => {
            return Err(format!(
                "`git merge-tree --write-tree --merge-base` failed (needs git 2.40 or later): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    if tree.is_empty() {
        return Err("`git merge-tree` printed no tree".to_string());
    }
    let commit = commit_tree(repo, &tree, tip, &car_message(m)).map_err(|e| e.to_string())?;
    let got = crate::gate::review_carryover::patch_id(repo, tip, &commit)
        .map_err(|e| format!("its car has no patch-id: {}", e.reason()))?;
    if got != want {
        return Err(drift(&want, &got));
    }
    Ok(Car {
        member: m.clone(),
        commit,
        patch_id: got,
        row_merged: Vec::new(),
    })
}

const CONFLICT: &str = "it conflicts with main or an earlier member of this train; \
                        merge main into the PR (resolving by hand) and re-train";

fn drift(want: &str, got: &str) -> String {
    format!(
        "{STACKED_DRIFT} on main and the earlier members (patch-id {} \
         approved, {} in the train), so the approval does not cover what would land; \
         merge main into the PR and re-train",
        short(want),
        short(got)
    )
}

// trace:TASK-3653 | ai:codex
// trace:TASK-3724 | ai:codex
fn add_car_with_ledger(
    repo: &Path,
    base: &str,
    tip: &str,
    m: &Member,
    ledger: crate::gate::train_generated::Tolerance,
) -> Result<Car> {
    let why = match add_car(repo, base, tip, m) {
        Ok(car) => return Ok(car),
        Err(why) => why,
    };
    let mut refusal = anyhow::Error::msg(why.clone());
    if let Some(entry) = ledger.ledger {
        match add_ledger_car(repo, base, tip, m, entry) {
            Ok(car) => return Ok(car),
            Err(None) => {}
            Err(Some(error)) if git_timed_out(&error) => return Err(error),
            Err(Some(error)) => {
                refusal = anyhow::anyhow!("{why} (store-writers row merge: {error:#})")
            }
        }
    }
    // trace:TASK-3973 | ai:claude
    add_derived_car(repo, base, tip, m, ledger).map_err(|e| e.unwrap_or(refusal))
}

/// E1: the car of a member that stacking ejected, when its edit to an
/// enabled derived output can be left to the train's regeneration: the car
/// keeps the tip's file there, and its patch-id without those paths must
/// equal the member's. A failure refuses with today's reason for that step;
/// `Err(None)`: not eligible, so the earlier reason stands.
// trace:TASK-3973 | ai:claude
fn add_derived_car(
    repo: &Path,
    base: &str,
    tip: &str,
    m: &Member,
    tolerance: crate::gate::train_generated::Tolerance,
) -> std::result::Result<Car, Option<anyhow::Error>> {
    use crate::gate::review_carryover::{patch_id_excluding, single_merge_base, CarryOverRefusal};
    let refusal = |e: CarryOverRefusal| match e {
        CarryOverRefusal::GitTimedOut => std::io::Error::from(std::io::ErrorKind::TimedOut).into(),
        _ => anyhow::Error::msg(e.reason()),
    };
    let eligibility = |e: anyhow::Error| git_timed_out(&e).then_some(e);
    let head = rev_parse(repo, &m.head).map_err(eligibility)?;
    let fork = single_merge_base(repo, base, &head)
        .map_err(refusal)
        .map_err(eligibility)?;
    let paths = regen::touched_paths(repo, &fork, &head).map_err(eligibility)?;
    let excluded = crate::gate::train_generated::derived_excluded(tolerance, &paths);
    if excluded.is_empty() {
        return Err(None);
    }
    let tree = regen::derived_car_tree(repo, &fork, tip, &head, &excluded)?;
    let commit = commit_tree(repo, &tree, tip, &car_message(m)).map_err(Some)?;
    let want = patch_id_excluding(repo, &fork, &head, &excluded).map_err(refusal)?;
    let got = patch_id_excluding(repo, tip, &commit, &excluded).map_err(refusal)?;
    if got != want {
        return Err(Some(anyhow::Error::msg(drift(&want, &got))));
    }
    Ok(Car {
        member: m.clone(),
        commit,
        patch_id: got,
        row_merged: excluded.iter().map(|p| p.to_string()).collect(),
    })
}

fn git_timed_out(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
}

/// E2: the car of a member that stacking ejected, when its only overlap is
/// the store-writers rows. `Err(None)`: the member is not eligible, so the
/// strict reason stands. trace:TASK-3966 | ai:claude
fn add_ledger_car(
    repo: &Path,
    base: &str,
    tip: &str,
    m: &Member,
    entry: &crate::gate::train_generated::TrainEntry,
) -> std::result::Result<Car, Option<anyhow::Error>> {
    use crate::gate::review_carryover::{patch_id_excluding, single_merge_base, CarryOverRefusal};
    use std::io::ErrorKind::TimedOut;
    let refusal = |e: CarryOverRefusal| match e {
        CarryOverRefusal::GitTimedOut => std::io::Error::from(TimedOut).into(),
        _ => anyhow::Error::msg(e.reason()),
    };
    let eligibility = |e| git_timed_out(&e).then_some(e);
    let head = rev_parse(repo, &m.head).map_err(eligibility)?;
    let fork = single_merge_base(repo, base, &head)
        .map_err(refusal)
        .map_err(eligibility)?;
    let paths = regen::touched_paths(repo, &fork, &head).map_err(eligibility)?;
    if !crate::gate::train_generated::ledger_member(entry, &paths) {
        return Err(None);
    }
    let tree = regen::ledger_car_tree(repo, &fork, tip, &head)?;
    let commit = commit_tree(repo, &tree, tip, &car_message(m))?;
    let exclude = [crate::gate::train_generated::LEDGER];
    let want = patch_id_excluding(repo, &fork, &head, &exclude).map_err(refusal)?;
    let got = patch_id_excluding(repo, tip, &commit, &exclude).map_err(refusal)?;
    if got != want {
        return Err(Some(anyhow::anyhow!(
            "its diff outside the store-writers rows changes too"
        )));
    }
    Ok(Car {
        member: m.clone(),
        commit,
        patch_id: got,
        row_merged: vec![exclude[0].to_string()],
    })
}

/// Reason prefix of a stacked-diff-drift ejection. trace:BUG-2777 | ai:claude
pub(crate) const STACKED_DRIFT: &str = "its diff changes when stacked";

/// BUG-2777: route a member ejected for stacked-diff drift in the same pass,
/// so the next train does not retry the same head. `update` asks the forge to
/// merge main into the branch, pinned to the ejected head; on success
/// `requeue` queues a review of the new head (the review-carryover gate
/// decides whether the old approval carries). On refusal `escalate` files the
/// conflict-repair request. Returns the route, recorded on the hold and printed.
// trace:BUG-2777 | ai:claude
pub(crate) fn route_drift(
    pr: u64,
    head: &str,
    update: impl FnOnce() -> Result<()>,
    requeue: impl FnOnce() -> String,
    escalate: impl FnOnce(&str, &str) -> Result<()>,
) -> String {
    match update() {
        Ok(()) => format!(
            "branch update from {} requested; {}; a re-review is needed if the patch \
             changed; a patch-id-identical approval carries",
            short(head),
            requeue(),
        ),
        Err(e) => {
            let why = format!("{e:#}");
            let route = format!(
                "the branch does not update cleanly ({why}); conflict repair: merge main into \
                 PR #{pr} resolving by hand, or cut a fresh slice, then review the new head"
            );
            let body = format!(
                "PR #{pr} at {head} was ejected by the merge train: {STACKED_DRIFT} on main, so \
                 its approval does not cover what would land. The train will not retry this head. \
                 Route: {route}."
            );
            match escalate(
                &format!("PR #{pr}: stacked-diff drift needs conflict repair"),
                &body,
            ) {
                Ok(()) => format!("{route}; the advisor was asked"),
                Err(e) => format!("{route}; asking the advisor failed ({e:#})"),
            }
        }
    }
}

/// Member-induced drift: `head` already contains `main`, so a branch update is
/// a no-op and the drift came from an earlier member of the train. Returns the
/// head's patch-id vs `main`, which is its own (approved) diff, unchanged.
// trace:BUG-2777 | ai:claude
pub(crate) fn member_induced_drift(repo: &Path, main: &str, head: &str) -> Option<String> {
    let contains = git_raw(repo, &["merge-base", "--is-ancestor", main, head]).ok()?;
    if !contains.status.success() {
        return None;
    }
    crate::gate::review_carryover::patch_id(repo, main, head).ok()
}

/// What routing a drift ejection touches: the train's dispatch authority, the
/// forge branch update, the review queue and the advisor. trace:BUG-2777 | ai:claude
pub(crate) trait DriftRouter {
    /// `Some(patch-id)` when the drift is member-induced ([`member_induced_drift`]).
    fn member_induced(&mut self, head: &str) -> Option<String>;
    /// `Err(why)` once the train no longer holds its dispatch authority.
    fn authority(&mut self) -> std::result::Result<(), String>;
    fn update_branch(&mut self, pr: u64, head: &str) -> Result<()>;
    fn requeue_review(&mut self, pr: u64) -> String;
    fn escalate(&mut self, pr: u64, head: &str, subject: &str, body: &str) -> Result<()>;
}

/// Route and record every stacked-diff-drift ejection, each PR once however
/// many sub-trains ejected it. The forge is touched only under dispatch
/// authority; the hold is a local record and is written either way, so the
/// next train never re-admits the same head. trace:BUG-2777 | ai:claude
pub(crate) fn route_drift_ejections(
    root: &Path,
    ejected: &[Ejected],
    heads: &[(u64, String)],
    router: &mut impl DriftRouter,
    warnings: &mut Vec<String>,
) {
    let mut routed = std::collections::BTreeSet::new();
    for e in ejected
        .iter()
        .filter(|e| e.reason.starts_with(STACKED_DRIFT))
    {
        let Some((_, head)) = heads.iter().find(|(pr, _)| *pr == e.pr) else {
            continue;
        };
        if !routed.insert(e.pr) {
            continue;
        }
        // Not a conflict: no branch update, no re-review, no escalation and
        // no hold, so the next train re-admits the head. trace:BUG-2777 | ai:claude
        if let Some(patch) = router.member_induced(head) {
            println!(
                "  routed #{}: member-induced drift: the branch already contains main and its \
                 own diff (patch-id {}) is unchanged, so its approval carries; re-queued for \
                 the next train, alone or behind the earlier member",
                e.pr,
                short(&patch)
            );
            continue;
        }
        let route = match router.authority() {
            Err(why) => {
                warnings.push(format!("#{} not routed: {why}", e.pr));
                format!(
                    "not routed: {why}; merge main into PR #{} and review the new head",
                    e.pr
                )
            }
            Ok(()) => {
                let cell = std::cell::RefCell::new(&mut *router);
                route_drift(
                    e.pr,
                    head,
                    || cell.borrow_mut().update_branch(e.pr, head),
                    || cell.borrow_mut().requeue_review(e.pr),
                    |subject, body| cell.borrow_mut().escalate(e.pr, head, subject, body),
                )
            }
        };
        println!("  routed #{}: {route}", e.pr);
        if let Err(err) = culprit::record_drift(root, e.pr, head, None, &route) {
            warnings.push(format!(
                "could not record #{}'s stacked-diff drift: {err:#}",
                e.pr
            ));
        }
    }
}

/// The live train's [`DriftRouter`]. trace:BUG-2777 | ai:claude
struct LiveDriftRouter<'p, 'a> {
    ports: &'p mut LiveTrainForge<'a>,
    abort: &'p mut Option<String>,
    /// The main tip the train was built on.
    main: &'p str,
}

impl DriftRouter for LiveDriftRouter<'_, '_> {
    fn member_induced(&mut self, head: &str) -> Option<String> {
        member_induced_drift(&self.ports.main_worktree, self.main, head)
    }

    fn authority(&mut self) -> std::result::Result<(), String> {
        if let Some(why) = self.abort.as_ref() {
            return Err(why.clone());
        }
        self.ports.dispatch_check().map_err(|e| {
            let why = self
                .ports
                .dispatch_abort
                .take()
                .unwrap_or_else(|| format!("{e:#}"));
            *self.abort = Some(why.clone());
            why
        })
    }

    fn update_branch(&mut self, pr: u64, head: &str) -> Result<()> {
        self.ports.forge.update_change_branch(pr, head)
    }

    fn requeue_review(&mut self, pr: u64) -> String {
        match self
            .ports
            .forge
            .change_metadata(pr, &mut crate::network_retry::NoopSink)
        {
            Ok(meta) => {
                crate::try_auto_queue_pr_review(
                    &self.ports.main_worktree,
                    &meta.head_ref,
                    "(train)",
                    crate::AutoQueueOrigin::PrSkill,
                )
                .summary
            }
            Err(e) => {
                format!("review not queued ({e:#}); the review watcher picks the new head up")
            }
        }
    }

    fn escalate(&mut self, pr: u64, head: &str, subject: &str, body: &str) -> Result<()> {
        let thread = format!("train-drift-{pr}-{}", short(head));
        crate::ship_from_seat::advisor_request_on_thread(
            &self.ports.main_worktree,
            subject,
            body,
            Some(&thread),
        )
    }
}

/// A train's CI result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CiVerdict {
    Green,
    /// The train's own CI was left running because an earlier run proves the same tree.
    // trace:STORY-3607 | ai:codex
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "produced by the next slice of STORY-3607")
    )]
    Skipped,
    /// Opening was refused after riders went stale. Requeue survivors without a CI run.
    Rebuild(Vec<Ejected>),
    /// Red on a test or gate failure, with where to look. Never rerun.
    Red(String),
    /// Red with cancellation or pre-test infrastructure evidence only.
    /// The same composition is rerun once. trace:BUG-2577 | ai:claude
    InfraRed(String),
}

/// What landing a green train did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Landing {
    /// Main received the train; the new main tip.
    Landed(String),
    /// Main moved since the train was built: rebuild and retest.
    Stale,
    /// The pre-land recheck refused these members; the rest rebuild.
    Refused(Vec<Ejected>),
}

/// The side effects a train run needs, so [`drive`] is testable without a
/// forge: read main, build, test several trains at once, land one.
pub(crate) trait Rails {
    fn main_tip(&mut self) -> Result<String>;
    fn build(&mut self, base: &str, members: &[Member]) -> Result<Built>;
    /// Test every train; verdicts in the same order.
    fn test(&mut self, trains: &[Built]) -> Result<Vec<CiVerdict>>;
    fn land(&mut self, train: &Built) -> Result<Landing>;
    /// Told once per member that is not landing, after the run.
    fn ejected(&mut self, _e: &Ejected) {}
    /// CI is unavailable: retain the open train for inspection and retry.
    // trace:BUG-2423 | ai:codex
    fn suspend(&mut self, _error: &str) {}
    /// The run stopped on `error`: release whatever is still open.
    fn abort(&mut self, _error: &str) -> bool {
        true
    }
    /// Landing receipts discovered while recovering from an error.
    // trace:STORY-2401 | ai:codex
    fn reconciled_landed(&self) -> Vec<(u64, String)> {
        Vec::new()
    }
    /// Why no further train may start now (an active drain), checked
    /// between waves only, so in-flight CI is never cut short.
    // trace:BUG-2767 | ai:claude
    fn drained(&mut self) -> Option<String> {
        None
    }
    /// The train PR number `train` was tested as, when known.
    fn train_id(&self, _train: &Built) -> Option<u64> {
        None
    }
    /// `pr`'s live head, when a read confirms it; `None` when unknown.
    // trace:TASK-3913 | ai:claude
    fn member_head(&mut self, _pr: u64) -> Option<String> {
        None
    }
}

/// Split off the members whose live head moved since the parent train was
/// built: a follow-up train never re-tests a superseded head. The dropped
/// member re-enters at its new head through normal admission.
// trace:TASK-3913 | ai:claude
fn drop_superseded(rails: &mut dyn Rails, group: Vec<Member>) -> (Vec<Member>, Vec<Ejected>) {
    let mut kept = Vec::new();
    let mut superseded = Vec::new();
    for m in group {
        match rails.member_head(m.pr) {
            Some(now) if now != m.head => {
                // A pinned member never re-enters this run. trace:BUG-2952 | ai:claude
                let reason = match expect_head_refusal(m.pr, &now) {
                    Some(why) => format!("{SUPERSEDED} {why}"),
                    None => format!(
                        "{SUPERSEDED} head moved {} → {}; not tested here, it re-enters at its new head through normal admission",
                        short(&m.head),
                        short(&now)
                    ),
                };
                eprintln!("  #{} {reason}", m.pr);
                superseded.push(Ejected { pr: m.pr, reason });
            }
            _ => kept.push(m),
        }
    }
    (kept, superseded)
}

/// Reason prefix of a member dropped from a follow-up train. trace:TASK-3913 | ai:claude
const SUPERSEDED: &str = "superseded:";

/// The result of a train run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// (PR, car commit as built) in landing order.
    pub landed: Vec<(u64, String)>,
    pub ejected: Vec<Ejected>,
    /// CI runs spent.
    pub ci_runs: usize,
    /// The error that stopped the run early. CI-unavailable stops retain
    /// in-flight members without ejecting them.
    pub error: Option<String>,
    /// (PR, head, train PR) of each member red alone on top of main.
    // trace:BUG-2767 | ai:claude
    pub culprits: Vec<(u64, String, Option<u64>)>,
}

/// Drive `members` to main through `rails`: build on the current main, test,
/// land green trains while main is still their base, bisect a red train by
/// halves with up to two sub-trains in flight. A test red is never rerun; a
/// red with no test result is rerun once with the same composition. Every
/// member ends landed or ejected with a reason, unless unavailable CI pauses
/// the run with its in-flight members retained.
// trace:STORY-1690 | ai:claude
pub(crate) fn drive(rails: &mut dyn Rails, members: Vec<Member>) -> Result<Outcome> {
    let mut out = Outcome::default();
    // Ordinary forge/git failures clean up the open trains. CI-unavailable
    // failures instead preserve them for inspection and retry.
    if let Err(e) = drive_into(rails, &members, &mut out) {
        let error = format!("{e:#}");
        // Infrastructure failures say nothing about the members' correctness.
        // trace:BUG-2423 | ai:codex
        if e.downcast_ref::<TrainCiUnavailable>().is_some() {
            rails.suspend(&error);
        } else {
            let confirmed = rails.abort(&error);
            if !confirmed {
                rails.suspend(&error);
            }
            for m in members.iter().filter(|_| confirmed) {
                let done = out.landed.iter().any(|(pr, _)| *pr == m.pr)
                    || out.ejected.iter().any(|x| x.pr == m.pr);
                if !done {
                    out.ejected.push(Ejected {
                        pr: m.pr,
                        reason: format!("the train stopped before landing it ({error}); re-train"),
                    });
                }
            }
        }
        // Reconciliation during retirement/abort can prove a landing too.
        // Preserve that positive credit in the ordinary run summary.
        for (pr, commit) in rails.reconciled_landed() {
            if !out.landed.iter().any(|(landed, _)| *landed == pr) {
                out.landed.push((pr, commit));
            }
        }
        if out.ejected.is_empty()
            && members
                .iter()
                .all(|m| out.landed.iter().any(|(pr, _)| *pr == m.pr))
        {
            eprintln!("  train step reported an error ({error}), but reconciliation proved every member landed");
        } else {
            out.error = Some(error);
        }
    }
    for e in &out.ejected {
        rails.ejected(e);
    }
    Ok(out)
}

fn drive_into(rails: &mut dyn Rails, members: &[Member], out: &mut Outcome) -> Result<()> {
    if members.is_empty() {
        return Ok(());
    }
    // (group, has this composition already spent its one infrastructure
    // rerun?) trace:BUG-2577 | ai:claude
    let mut pending: VecDeque<(Vec<Member>, bool)> = VecDeque::from([(members.to_vec(), false)]);
    // A main that keeps moving under the train must not spin it forever.
    let mut waves_left = 4 * members.len() + 8;
    // The first composition was just admitted at its live heads; every later
    // train re-reads them. trace:TASK-3913 | ai:claude
    let mut follow_up = false;
    while !pending.is_empty() {
        // A drain starts no further train, bisect halves included; the
        // waiting members ride a later train. trace:BUG-2767 | ai:claude
        if let Some(why) = rails.drained() {
            for (group, _) in pending.drain(..) {
                out.ejected.extend(group.into_iter().map(|m| Ejected {
                    pr: m.pr,
                    reason: format!("no new train starts while {why}; re-train"),
                }));
            }
            break;
        }
        if waves_left == 0 {
            for (group, _) in pending.drain(..) {
                for m in group {
                    out.ejected.push(Ejected {
                        pr: m.pr,
                        reason: "the train gave up: main kept moving under it; re-train".into(),
                    });
                }
            }
            break;
        }
        waves_left -= 1;
        let take = pending.len().min(PARALLEL_SUB_TRAINS);
        let wave: Vec<(Vec<Member>, bool)> = pending.drain(..take).collect();
        let base = rails.main_tip()?;
        let mut built: Vec<(Built, bool)> = Vec::new();
        for (group, infra_rerun_spent) in wave {
            let (group, superseded) = if follow_up {
                drop_superseded(rails, group)
            } else {
                (group, Vec::new())
            };
            if group.is_empty() {
                out.ejected.extend(superseded);
                continue;
            }
            let mut b = rails.build(&base, &group)?;
            b.dropped.extend(superseded);
            out.ejected.extend(b.dropped.iter().cloned());
            if !b.cars.is_empty() {
                // A build that dropped a member is a new composition.
                let spent = infra_rerun_spent && b.dropped.is_empty();
                built.push((b, spent));
            }
        }
        follow_up = true;
        if built.is_empty() {
            continue;
        }
        let trains: Vec<Built> = built.iter().map(|(b, _)| b.clone()).collect();
        let verdicts = rails.test(&trains)?;
        anyhow::ensure!(
            verdicts.len() == trains.len(),
            "train CI returned {} verdicts for {} trains",
            verdicts.len(),
            trains.len()
        );
        // Requeued groups go back to the FRONT, in their wave order.
        let mut requeue: Vec<(Vec<Member>, bool)> = Vec::new();
        for ((train, infra_rerun_spent), verdict) in built.into_iter().zip(verdicts) {
            out.ci_runs += usize::from(!matches!(verdict, CiVerdict::Rebuild(_)));
            let members = train.members();
            // A red with no test result is rerun once with the same
            // composition; a second one is handled like a test red, so the
            // run still ends. trace:BUG-2577 | ai:claude
            let verdict = match verdict {
                CiVerdict::InfraRed(_) if !infra_rerun_spent => {
                    requeue.push((members, true));
                    continue;
                }
                CiVerdict::InfraRed(detail) => {
                    CiVerdict::Red(format!("no test result after one rerun: {detail}"))
                }
                other => other,
            };
            match verdict {
                CiVerdict::Green | CiVerdict::Skipped | CiVerdict::Rebuild(_) => {
                    match match verdict {
                        CiVerdict::Rebuild(dropped) => Landing::Refused(dropped),
                        _ => rails.land(&train)?,
                    } {
                        Landing::Landed(_) => out
                            .landed
                            .extend(train.cars.iter().map(|c| (c.member.pr, c.commit.clone()))),
                        Landing::Stale => requeue.push((members, infra_rerun_spent)),
                        Landing::Refused(refused) => {
                            let rest: Vec<Member> = members
                                .into_iter()
                                .filter(|m| !refused.iter().any(|e| e.pr == m.pr))
                                .collect();
                            out.ejected.extend(refused);
                            if !rest.is_empty() {
                                requeue.push((rest, false));
                            }
                        }
                    }
                }
                // A test red is never rerun with the same composition: every
                // observed one was deterministic, so the rerun only spent a
                // CI cycle. Unavailable CI is not a verdict and never reaches
                // this arm. trace:BUG-2577 | ai:claude
                CiVerdict::InfraRed(detail) | CiVerdict::Red(detail) => {
                    if members.len() == 1 {
                        // trace:BUG-2767 | ai:claude
                        out.culprits.push((
                            members[0].pr,
                            members[0].head.clone(),
                            rails.train_id(&train),
                        ));
                        out.ejected.push(Ejected {
                            pr: members[0].pr,
                            reason: format!(
                                "CI is red with this PR alone on top of main ({detail})"
                            ),
                        });
                    } else {
                        let mid = members.len() / 2;
                        requeue.push((members[..mid].to_vec(), false));
                        requeue.push((members[mid..].to_vec(), false));
                    }
                }
            }
        }
        for g in requeue.into_iter().rev() {
            pending.push_front(g);
        }
    }
    Ok(())
}

/// TASK-1378: the forge-metadata half of the member gate. A draft never runs
/// Build, so the train refuses it with a reason instead of waiting.
// trace:STORY-1690 trace:TASK-1378 | ai:claude
pub(crate) fn member_metadata_refusal(
    meta: &crate::forge::ChangeMetadata,
    base: &str,
) -> Option<String> {
    use crate::forge::ChangeState;
    match meta.state {
        ChangeState::Open => {}
        ChangeState::Merged => return Some("it is already merged".to_string()),
        ChangeState::Closed => return Some("it is closed".to_string()),
    }
    if meta.is_draft {
        return Some(
            "it is a draft: CI does not run Build on drafts, so the train will not wait on it; \
             mark it ready (`gh pr ready <N>`) and re-train"
                .to_string(),
        );
    }
    if meta.is_cross_repository {
        return Some("it comes from a fork; the train lands same-repo PRs only".to_string());
    }
    if meta.base_ref.trim() != base {
        return Some(format!(
            "it targets `{}`, not the default branch `{base}`",
            meta.base_ref.trim()
        ));
    }
    if meta.head_ref.starts_with(BRANCH_PREFIX) {
        return Some("it is itself a train PR".to_string());
    }
    None
}

/// The forge-label half of the member gate, the same three rules
/// merge-hold-gate applies. BUG-2214: a hold label is deferred to the mandate
/// cover when a typed marker exists under an active mandate
/// (`marker_under_mandate`); a label-only hold (no marker) stays refused —
/// label-only holds are human-only.
// trace:BUG-2214 | ai:claude
// trace:STORY-1690 | ai:claude
pub(crate) fn member_label_refusal(
    c: &crate::merge_hold::PinnedChange,
    marker_under_mandate: bool,
) -> Option<String> {
    if c.hold_label {
        if !marker_under_mandate {
            return Some(
                "it carries an active aida:merge-hold label; the train never releases a hold"
                    .to_string(),
            );
        }
        // A live deferred hold: `recorded` without `cleared` is its normal
        // state; a clearance label beside a live hold is inconsistent.
        if c.cleared_label {
            return Some(
                "it carries aida:merge-hold and aida:merge-hold-cleared together; the label \
                 state is inconsistent"
                    .to_string(),
            );
        }
        return None;
    }
    if c.recorded_label && !c.cleared_label {
        return Some("it was held before and has no recorded clearance".to_string());
    }
    if c.cleared_label && !c.recorded_label {
        return Some("its clearance label has no matching recorded hold".to_string());
    }
    None
}

/// BUG-2214 (advisor's wait-ci condition): may the train treat this red CI as
/// green-pending-release? Only when every non-green check is
/// `merge-hold-gate`, at least one member is admitted for a mandate release,
/// and every member's live forge labels agree with the member gate's rules:
/// the BUG-1693 pair rule holds for all, and a hold label appears only on a
/// member the mandate covers. Unreadable rows or labels fail closed.
// trace:BUG-2214 | ai:claude
pub(crate) fn hold_gate_tolerance(
    rows: &[crate::ci_gate::CheckRow],
    cars: &[Car],
    labels: impl FnMut(u64) -> std::result::Result<Option<crate::merge_hold::PinnedChange>, String>,
) -> bool {
    let hold_gate =
        |name: &str| crate::ci_gate::check_name_eq(name, crate::ci_gate::HOLD_GATE_CHECK);
    if rows
        .iter()
        .any(|r| !hold_gate(&r.name) && !matches!(r.bucket.as_str(), "pass" | "skipping"))
    {
        return false;
    }
    hold_release_admitted(rows, cars, labels)
}

/// The member half of [`hold_gate_tolerance`], without its "every other row
/// is green" half: a non-pass hold gate is explained by admitted held members
/// whose live labels agree with the member gate. The train's readiness poll
/// uses this while lanes still run (the hold gate becomes pending within seconds, long
/// before the lanes settle); readiness still needs every other row to settle
/// green before it reports Green. Unreadable labels fail closed.
// trace:BUG-2401 | ai:claude
pub(crate) fn hold_release_admitted(
    rows: &[crate::ci_gate::CheckRow],
    cars: &[Car],
    mut labels: impl FnMut(u64) -> std::result::Result<Option<crate::merge_hold::PinnedChange>, String>,
) -> bool {
    if !rows.iter().any(|r| {
        crate::ci_gate::check_name_eq(&r.name, crate::ci_gate::HOLD_GATE_CHECK)
            && r.bucket != "pass"
    }) {
        return false;
    }
    if !cars.iter().any(|c| c.member.release.is_some()) {
        return false;
    }
    cars.iter().all(|car| match labels(car.member.pr) {
        Ok(Some(c)) => member_label_refusal(&c, car.member.release.is_some()).is_none(),
        _ => false,
    })
}

/// CI matrix identity from the existing check snapshot. Summary and ancillary
/// jobs (including Release) must never increase the shard denominator.
// trace:TASK-3782 | ai:codex
fn train_ci_is_shard(row: &crate::ci_gate::CheckRow) -> bool {
    row.workflow == "CI" && row.name.starts_with("CI (") && row.name.ends_with(')')
}

/// Cosmetic progress from the same snapshot used for readiness. No forge reads.
/// Shards are the CI workflow's matrix checks; Release and other checks are
/// ancillary and never enter the shard denominator.
// trace:TASK-3782 | ai:codex
fn train_ci_wait_details(rows: &[crate::ci_gate::CheckRow]) -> Vec<String> {
    let runs: std::collections::BTreeSet<_> =
        rows.iter().filter_map(|r| r.run_id.as_deref()).collect();
    runs.into_iter()
        .map(|run| {
            let checks: Vec<_> = rows
                .iter()
                .filter(|r| r.run_id.as_deref() == Some(run))
                .collect();
            let shards: Vec<_> = checks
                .iter()
                .copied()
                .filter(|row| train_ci_is_shard(row))
                .collect();
            let passed = shards.iter().filter(|r| r.bucket == "pass").count();
            let is_ci_run = checks.iter().any(|r| r.workflow == "CI");
            let mut parts = if is_ci_run {
                vec![format!(
                    "run {run}: {passed}/{} shards passed",
                    shards.len()
                )]
            } else {
                vec![format!("run {run}")]
            };
            for row in checks {
                if row.workflow == "CI"
                    && crate::ci_gate::check_name_eq(&row.name, TRAIN_CI_AGGREGATE)
                {
                    parts.push(format!("Build summary: {}", row.bucket));
                } else if train_ci_is_shard(row) {
                    parts.push(format!("{}: {}", row.name, row.bucket));
                } else {
                    parts.push(format!("ancillary {}: {}", row.name, row.bucket));
                }
            }
            if is_ci_run
                && !rows.iter().any(|r| {
                    r.run_id.as_deref() == Some(run)
                        && r.workflow == "CI"
                        && crate::ci_gate::check_name_eq(&r.name, TRAIN_CI_AGGREGATE)
                })
            {
                parts.push("Build summary appears after all shards finish".into());
            }
            parts.join("; ")
        })
        .collect()
}

/// Required presence is checked before any informational or hold exception.
// trace:BUG-2401 | ai:codex
#[derive(Debug, PartialEq, Eq)]
enum TrainCiReadiness {
    // trace:BUG-2423 | ai:codex
    Unregistered,
    Missing(Vec<String>),
    Pending(Vec<String>),
    Red(String),
    /// Red with cancellation or pre-test infrastructure evidence only. trace:BUG-2577 | ai:claude
    InfraRed(String),
    /// Terminal and not a red train: no bisection can turn it green
    /// (a required check the train PR's CI skipped). trace:BUG-2401 | ai:claude
    Refused(String),
    Green,
}

/// The CI workflow's aggregate check: red whenever any lane is red or cancelled.
const TRAIN_CI_AGGREGATE: &str = crate::forge::CI_AGGREGATOR_CHECK;

// trace:BUG-2723 | ai:codex
fn train_runs_at(
    repo: &Path,
    head: &str,
    change: &crate::forge::ChangeRef,
) -> Result<crate::forge::tier_runs::TierSelection> {
    crate::forge::tier_runs::latest_runs_at(head, change.id, &change.base, |path| {
        let endpoint = format!("repos/{{owner}}/{{repo}}/{path}");
        gh_stdout(repo, &["api", &endpoint]).map(String::into_bytes)
    })
    .map_err(|error| {
        if error.is::<TrainCiUnavailable>() {
            error
        } else {
            TrainCiReadError(error).into()
        }
    })
}

fn apply_train_selection(
    rows: &mut Vec<crate::ci_gate::CheckRow>,
    selection: &crate::forge::tier_runs::TierSelection,
) -> Result<()> {
    for row in rows.iter() {
        selection.verify_marker(&row.name, row.run_id.as_deref())?;
    }
    rows.retain(|row| !selection.replaces_raw(row.run_id.as_deref()));
    for run in &selection.selected {
        rows.extend(run.rows()?);
    }
    Ok(())
}

/// Proof requires an exact name from outside the selected ci.yml runs, whose
/// required jobs may still be unregistered. Every case-insensitive match must pass.
// trace:STORY-3607 | ai:codex
#[rustfmt::skip]
fn omittable_train_runs(rows: &[CheckRow], selection: &TierSelection, required: &[impl AsRef<str>]) -> Result<Vec<String>> {
    use crate::forge::tier_runs::{bucket, outcome};
    let ci_ids: Vec<_> = selection.selected.iter()
        .filter(|run| run.path == ".github/workflows/ci.yml")
        .map(|run| run.id.to_string())
        .collect();
    let clean = |name| {
        rows.iter().any(|row| row.name == name && row.bucket == "pass"
            && !row.run_id.as_ref().is_some_and(|id| ci_ids.contains(id)))
            && rows.iter().filter(|row| check_name_eq(&row.name, name)).all(|row| row.bucket == "pass")
    };
    if !clean(HOLD_GATE_CHECK) || !required.iter().all(|name| clean(name.as_ref())) {
        return Ok(Vec::new());
    }
    let mut red = false;
    for job in selection.selected.iter().flat_map(|run| &run.jobs) {
        red |= matches!(bucket(outcome(job)?), "fail" | "cancel");
    }
    Ok(selection.selected.iter()
        .filter(|run| !red && run.path == ".github/workflows/ci.yml" && run.bucket() == "pending")
        .map(|run| run.id.to_string())
        .collect())
}

#[rustfmt::skip]
fn leave_train_ci_running(rows: &mut Vec<CheckRow>, selection: &TierSelection, required: &[String]) -> Result<bool> {
    let ids = omittable_train_runs(rows, selection, required)?;
    rows.retain(|row| !row.run_id.as_ref().is_some_and(|id| ids.contains(id)));
    Ok(!ids.is_empty())
}

#[rustfmt::skip]
fn leave_exact_tip_ci_running(checks: &CommitChecks, selection: &mut TierSelection, required: &[&str]) -> Result<bool> {
    use crate::forge::{latest_per_name, CheckOutcome};
    let mut raw = checks.checks.clone();
    raw.retain(|row| !selection.replaces_raw(row.run_id.as_deref()));
    let mut rows: Vec<_> = latest_per_name(&raw).into_iter().map(|row| CheckRow {
        name: row.name.clone(), workflow: String::new(), run_id: row.run_id.clone(), job_id: row.job_id,
        bucket: match row.outcome {
            CheckOutcome::Passed => "pass",
            CheckOutcome::Skipped => "skipping",
            CheckOutcome::Pending => "pending",
            CheckOutcome::Failed if row.cancelled => "cancel",
            CheckOutcome::Failed => "fail",
        }.into(),
    }).collect();
    for run in &selection.selected {
        rows.extend(run.rows()?);
    }
    let ids = omittable_train_runs(&rows, selection, required)?;
    selection.selected.retain(|run| !ids.contains(&run.id.to_string()));
    Ok(!ids.is_empty())
}

// trace:BUG-2401 | ai:codex
fn train_ci_readiness(
    rows: &[crate::ci_gate::CheckRow],
    required: &[String],
    cfg: &crate::ci_gate::CiGateConfig,
    tolerate_hold: bool,
    mut infrastructure_failure: impl FnMut(&crate::ci_gate::CheckRow) -> Result<Option<String>>,
) -> Result<TrainCiReadiness> {
    let refined = crate::ci_gate::classify_red(rows, required, cfg, tolerate_hold, false);
    // A genuine red remains a red train (bisected or ejected), even
    // while an aggregate has not registered. Missing evidence never promotes it.
    if refined.is_real() {
        // The aggregate mirrors its own run's lanes. An unrelated failed
        // check or any failed test/gate lane still takes the normal red path.
        // trace:BUG-2671 | ai:codex
        let mut infrastructure = Vec::new();
        let mut aggregates = Vec::new();
        for row in &refined.real {
            if row.bucket == "cancel" {
                infrastructure.push((row, format!("{} cancelled", row.name)));
            } else if row.workflow == "CI"
                && crate::ci_gate::check_name_eq(&row.name, TRAIN_CI_AGGREGATE)
            {
                aggregates.push(row);
            } else if let Some(reason) = infrastructure_failure(row)? {
                infrastructure.push((row, reason));
            } else {
                return Ok(train_ci_red(&refined));
            }
        }
        if infrastructure.is_empty()
            || aggregates.iter().any(|aggregate| {
                !infrastructure.iter().any(|(row, _)| {
                    aggregate.run_id.is_some()
                        && train_ci_is_shard(row)
                        && row.run_id == aggregate.run_id
                })
            })
        {
            return Ok(train_ci_red(&refined));
        }
        if refined.has_pending() {
            return Ok(TrainCiReadiness::Pending(refined.pending));
        }
        let reasons = infrastructure
            .into_iter()
            .map(|(_, reason)| reason)
            .collect::<Vec<_>>();
        return Ok(TrainCiReadiness::InfraRed(format!(
            "infrastructure failure before test results: {}",
            reasons.join(", ")
        )));
    }
    Ok(train_ci_nonred_readiness(
        rows,
        required,
        refined,
        tolerate_hold,
    ))
}

// trace:BUG-2723 | ai:codex
fn describe_train_ci_refusal(
    state: &mut TrainCiReadiness,
    rows: &[crate::ci_gate::CheckRow],
    required: &[String],
    cfg: &crate::ci_gate::CiGateConfig,
    admitted: bool,
    selection: &crate::forge::tier_runs::TierSelection,
) {
    let (reason, blocking) = match state {
        TrainCiReadiness::Red(reason) | TrainCiReadiness::InfraRed(reason) => (
            reason,
            crate::ci_gate::classify_red(rows, required, cfg, admitted, false).real,
        ),
        TrainCiReadiness::Refused(reason) => (
            reason,
            rows.iter()
                .filter(|row| {
                    row.bucket == "skipping"
                        && required
                            .iter()
                            .any(|name| crate::ci_gate::check_name_eq(name, &row.name))
                        && !(admitted
                            && crate::ci_gate::check_name_eq(
                                &row.name,
                                crate::ci_gate::HOLD_GATE_CHECK,
                            ))
                })
                .cloned()
                .collect(),
        ),
        TrainCiReadiness::Pending(names) => {
            for run in &selection.selected {
                if run.bucket() == "pending" {
                    names.push(run.detail());
                }
            }
            return;
        }
        _ => return,
    };
    let mut runs = std::collections::BTreeMap::<_, Vec<_>>::new();
    for row in blocking {
        runs.entry((row.run_id, row.bucket))
            .or_default()
            .push(row.name);
    }
    for ((id, bucket), names) in runs {
        let state = if bucket == "cancel" {
            "cancelled"
        } else {
            &bucket
        };
        let detail = selection.describe(id.as_deref(), state);
        reason.push_str(&format!("; {}: {detail}", names.join(", ")));
    }
}

fn train_ci_red(refined: &crate::ci_gate::RedRefinement) -> TrainCiReadiness {
    let names = refined
        .real
        .iter()
        .map(|row| row.name.as_str())
        .collect::<Vec<_>>();
    TrainCiReadiness::Red(format!("failing checks: {}", names.join(", ")))
}

fn train_ci_nonred_readiness(
    rows: &[crate::ci_gate::CheckRow],
    required: &[String],
    refined: crate::ci_gate::RedRefinement,
    tolerate_hold: bool,
) -> TrainCiReadiness {
    // One comparator for every gate: classify_red and the hold tolerance
    // match names case-insensitively too. trace:BUG-2401 | ai:claude
    let same = crate::ci_gate::check_name_eq;
    let is_required = |name: &str| required.iter().any(|r| same(r, name));
    let settled = |row: &crate::ci_gate::CheckRow| {
        matches!(row.bucket.as_str(), "pass" | "fail" | "cancel" | "skipping")
    };
    let missing: Vec<_> = required
        .iter()
        .filter(|name| !rows.iter().any(|r| same(&r.name, name)))
        .cloned()
        .collect();
    if !missing.is_empty() {
        // An aggregate with `needs:` + `always()` registers only after every
        // lane finishes (~15 min). While any observed row still runs, its
        // absence is ordinary pending, never green; the registration bound
        // starts once every observed row has settled. trace:BUG-2401 | ai:claude
        if rows.iter().any(|r| !settled(r)) {
            return TrainCiReadiness::Pending(
                missing
                    .into_iter()
                    .map(|n| {
                        if crate::ci_gate::check_name_eq(&n, TRAIN_CI_AGGREGATE) {
                            "Build summary appears after all shards finish".into()
                        } else {
                            format!("waiting for {n} to register")
                        }
                    })
                    .collect(),
            );
        }
        return TrainCiReadiness::Missing(missing);
    }
    if rows.is_empty() {
        return TrainCiReadiness::Missing(vec!["CI checks".into()]);
    }
    // A skipped required check is settled and never green (GitHub would count
    // it satisfied; the train lands only on a passing one): refuse at once
    // rather than burning the CI ceiling. trace:BUG-2401 | ai:claude
    let skipped: Vec<_> = rows
        .iter()
        .filter(|row| {
            is_required(&row.name)
                && row.bucket == "skipping"
                && !(tolerate_hold && same(&row.name, crate::ci_gate::HOLD_GATE_CHECK))
        })
        .map(|r| r.name.as_str())
        .collect();
    if !skipped.is_empty() {
        return TrainCiReadiness::Refused(format!(
            "required checks were skipped: {}; a train lands only when every required \
             check passes",
            skipped.join(", ")
        ));
    }
    // Required contexts must pass; unknown required rows are not green.
    let pending: Vec<_> = rows
        .iter()
        .filter(|row| {
            is_required(&row.name)
                && !matches!(row.bucket.as_str(), "pass" | "fail" | "cancel")
                && !(tolerate_hold && same(&row.name, crate::ci_gate::HOLD_GATE_CHECK))
        })
        .map(|r| r.name.clone())
        .collect();
    if !pending.is_empty() {
        return TrainCiReadiness::Pending(pending);
    }
    if refined.has_pending() {
        return TrainCiReadiness::Pending(refined.pending);
    }
    if rows.iter().any(|r| {
        !matches!(
            r.bucket.as_str(),
            "pass" | "fail" | "cancel" | "skipping" | "pending"
        )
    }) {
        return TrainCiReadiness::Pending(vec!["unclassified CI state".into()]);
    }
    TrainCiReadiness::Green
}

// Match the exact Actions job linked from the pinned PR check snapshot.
// Match setup step names as reported by Actions for .github/workflows/ci.yml.
// trace:BUG-2671 | ai:codex
fn read_train_infrastructure_failure(
    repo: &Path,
    tip: &str,
    row: &crate::ci_gate::CheckRow,
) -> Result<Option<String>> {
    let Some(job_id) = row
        .job_id
        .filter(|_| train_ci_is_shard(row) && row.bucket == "fail")
    else {
        return Ok(None);
    };
    journal::before("read train CI job steps")?;
    let endpoint = format!("repos/{{owner}}/{{repo}}/actions/jobs/{job_id}");
    let output = crate::forge::train_gh_api_read(repo, &endpoint).map_err(TrainCiReadError)?;
    if !output.status.success() {
        return Err(TrainCiReadError(anyhow::anyhow!(
            "could not read Actions job {job_id}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
        .into());
    }
    let job = serde_json::from_slice(&output.stdout).map_err(|e| TrainCiReadError(e.into()))?;
    Ok(train_infrastructure_failure(row, tip, &job))
}

fn train_infrastructure_failure(
    row: &crate::ci_gate::CheckRow,
    tip: &str,
    job: &serde_json::Value,
) -> Option<String> {
    if job["id"].as_u64()? != row.job_id?
        || job["run_id"].as_u64()?.to_string() != row.run_id.as_deref()?
        || job["name"].as_str()? != row.name
        || job["workflow_name"].as_str()? != row.workflow
        || job["head_sha"].as_str()? != tip
        || job["status"] != "completed"
        || !matches!(job["conclusion"].as_str()?, "failure" | "timed_out")
    {
        return None;
    }
    let mut failures = Vec::new();
    for step in job["steps"].as_array()? {
        let name = step["name"].as_str()?;
        let conclusion = step["conclusion"].as_str()?;
        if step["status"] != "completed" || (name == "Run tests" && conclusion != "skipped") {
            return None;
        }
        match conclusion {
            "success" | "skipped" => {}
            "failure" | "timed_out" | "cancelled"
                if matches!(
                    name,
                    "Set up job"
                        | "Run actions/checkout@v5"
                        | "Install Rust toolchain"
                        | "Pin stable toolchain & verify cargo"
                        | "Prepare Linux dependency cache"
                        | "Restore Linux dependency archives"
                        | "Install Linux dependencies"
                        | "Save Linux dependency archives"
                        | "Install zsh (shell-wrapper test matrix)"
                        | "Verify self-hosted prerequisites"
                        // dell1 setup steps that run before any test.
                        // trace:STORY-2695 | ai:claude
                        | "Adopt host-prepared exact source"
                        | "Cache Rust dependencies"
                        | "Install cargo-nextest"
                        | "Verify self-hosted cargo-nextest location"
                ) =>
            {
                failures.push(name)
            }
            _ => return None,
        }
    }
    (!failures.is_empty()).then(|| format!("{}: {}", row.name, failures.join(", ")))
}

// trace:BUG-2423 | ai:codex
#[derive(Debug)]
struct TrainCiUnavailable(String);
impl std::fmt::Display for TrainCiUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for TrainCiUnavailable {}

/// A genuinely transient CI read failure: a gh/API error, or checks that
/// never registered. Only this marker may pause the train for a retry of the
/// same members; refusals, head/state changes and the missing-required-check
/// bound stay ordinary errors that eject with their reason.
// trace:BUG-2423 | ai:codex
#[derive(Debug)]
struct TrainCiReadError(anyhow::Error);
impl std::fmt::Display for TrainCiReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}
impl std::error::Error for TrainCiReadError {}

const TRAIN_CI_START_SECS: u64 = 180;
const TRAIN_CI_READ_ATTEMPTS: usize = 3;
/// How long transient read failures in a row keep the CI wait alive.
// trace:BUG-2939 | ai:claude
const TRAIN_CI_OUTAGE_SECS: u64 = 900;
/// The longest pause in an outage, and the least time between its lines.
const TRAIN_CI_OUTAGE_STEP_SECS: u64 = 60;

/// A 5xx, timeout or network failure, by the shared classifier. It says
/// nothing about CI: never green, never red.
// trace:BUG-2939 | ai:claude
fn train_read_is_transient(error: &anyhow::Error) -> bool {
    crate::forge_observed::stderr_is_transient(&format!("{error:#}"))
}

// trace:BUG-2939 | ai:claude
fn outage_line_due(printed_at: Option<u64>, now: u64) -> bool {
    printed_at.is_none_or(|at| now.saturating_sub(at) >= TRAIN_CI_OUTAGE_STEP_SECS)
}

/// Seconds between train CI readiness polls.
const TRAIN_CI_POLL_SECS: u64 = 10;
/// How long a required check may stay unregistered once every observed row
/// has settled (the pre-BUG-2401 registration bound).
const TRAIN_CI_REGISTRATION_SECS: u64 = 600;

/// The train's CI wait over injected snapshot/clock/sleep ports. `Missing`
/// is bounded by [`TRAIN_CI_REGISTRATION_SECS`] counted from when it was
/// first seen with every observed row settled (readiness reports an absent
/// aggregate behind running lanes as `Pending`); everything else is bounded
/// by the ordinary CI ceiling (`settle_limit`, 0 = none).
// trace:BUG-2401 | ai:claude
fn wait_train_ci(
    pr: u64,
    settle_limit: u64,
    mut snapshot: impl FnMut() -> Result<TrainCiReadiness>,
    mut elapsed: impl FnMut() -> u64,
    mut sleep: impl FnMut(u64),
) -> Result<CiVerdict> {
    let mut missing_since: Option<u64> = None;
    let mut unregistered_since: Option<u64> = None;
    let mut read_errors = 0;
    // Only a good read ends a run of failed reads. trace:BUG-2939 | ai:claude
    let mut failing_since: Option<u64> = None;
    let mut outage_line_at: Option<u64> = None;
    let mut outage_pause = TRAIN_CI_POLL_SECS;
    loop {
        // Retry the same train, never rebuild/bisect on a failed API read.
        // trace:BUG-2423 | ai:codex
        let state = match snapshot() {
            Ok(state) => {
                read_errors = 0;
                outage_pause = TRAIN_CI_POLL_SECS;
                failing_since = None;
                // Time without a view of CI is not time without CI.
                if outage_line_at.take().is_some() {
                    missing_since = None;
                    unregistered_since = None;
                    let line = format_args!("train PR #{pr} CI reads work again");
                    println!("{}", train_progress(line));
                }
                state
            }
            Err(e) if e.is::<TrainCiReadError>() && train_read_is_transient(&e) => {
                let now = elapsed();
                let failed_for = now.saturating_sub(*failing_since.get_or_insert(now));
                if outage_line_due(outage_line_at, now) {
                    outage_line_at = Some(now);
                    println!("{}", train_progress(format_args!("train PR #{pr} CI read failed ({failed_for}s of at most {TRAIN_CI_OUTAGE_SECS}s): {e:#}")));
                }
                let mut left = TRAIN_CI_OUTAGE_SECS.saturating_sub(failed_for);
                if settle_limit != 0 {
                    left = left.min(settle_limit.saturating_sub(now));
                }
                if left == 0 {
                    return Err(e);
                }
                sleep(outage_pause.min(left));
                outage_pause = (outage_pause * 2).min(TRAIN_CI_OUTAGE_STEP_SECS);
                continue;
            }
            Err(e) if e.downcast_ref::<TrainCiReadError>().is_some() => {
                read_errors += 1;
                failing_since.get_or_insert_with(&mut elapsed);
                println!("{}", train_progress(format_args!("train PR #{pr} CI read failed ({read_errors}/{TRAIN_CI_READ_ATTEMPTS}): {e:#}")));
                if read_errors >= TRAIN_CI_READ_ATTEMPTS
                    || (settle_limit != 0 && elapsed() >= settle_limit)
                {
                    return Err(e);
                }
                sleep(TRAIN_CI_POLL_SECS);
                continue;
            }
            Err(e) => return Err(e),
        };
        let now = elapsed();
        let waiting = match state {
            TrainCiReadiness::Green => return Ok(CiVerdict::Green),
            TrainCiReadiness::Red(why) => return Ok(CiVerdict::Red(why)),
            TrainCiReadiness::InfraRed(why) => return Ok(CiVerdict::InfraRed(why)),
            // trace:BUG-2401 | ai:claude
            TrainCiReadiness::Refused(why) => {
                anyhow::bail!("train PR #{pr} CI refused: {why}")
            }
            waiting => waiting,
        };
        // trace:TASK-3782 | ai:codex
        match &waiting {
            TrainCiReadiness::Pending(names) | TrainCiReadiness::Missing(names) => {
                let display: Vec<_> = names
                    .iter()
                    .map(|name| {
                        if crate::ci_gate::check_name_eq(name, TRAIN_CI_AGGREGATE) {
                            "Build summary appears after all shards finish".to_string()
                        } else {
                            name.clone()
                        }
                    })
                    .collect();
                println!(
                    "{}",
                    train_progress(format_args!(
                        "train PR #{pr} CI waiting: {}",
                        display.join("; ")
                    ))
                )
            }
            _ => println!(
                "{}",
                train_progress(format_args!(
                    "train PR #{pr} CI waiting: checks have not registered"
                ))
            ),
        }
        // An empty row set is normal immediately after opening the PR.
        // trace:BUG-2423 | ai:codex
        if waiting == TrainCiReadiness::Unregistered {
            let since = *unregistered_since.get_or_insert(now);
            if now.saturating_sub(since) >= TRAIN_CI_START_SECS {
                return Err(TrainCiReadError(anyhow::anyhow!(
                    "train PR #{pr}: CI never started within {TRAIN_CI_START_SECS}s"
                ))
                .into());
            }
        } else {
            unregistered_since = None;
        }
        if let TrainCiReadiness::Missing(names) = &waiting {
            let since = *missing_since.get_or_insert(now);
            if now.saturating_sub(since) >= TRAIN_CI_REGISTRATION_SECS {
                return Err(anyhow::anyhow!(
                    "no CI registered within {TRAIN_CI_REGISTRATION_SECS}s for train PR #{pr} after its other checks settled (missing: {})", names.join(", ")
                ));
            }
        } else {
            missing_since = None;
        }
        if settle_limit != 0 && now >= settle_limit {
            return Err(anyhow::anyhow!(
                "train PR #{pr} CI not ready within {settle_limit}s: {waiting:?}"
            ));
        }
        sleep(TRAIN_CI_POLL_SECS);
    }
}

pub(crate) fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

fn git_raw(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(args)
        .stdin(std::process::Stdio::null());
    crate::forge_lookup::deadline_output(cmd, std::process::Command::output)
        .with_context(|| format!("could not run `git {}`", args.first().unwrap_or(&"")))
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = git_raw(repo, args)?;
    anyhow::ensure!(
        out.status.success(),
        "`git {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
}

/// The largest car message passed on argv; Linux caps one argument at 128 KiB.
const ARGV_MESSAGE_MAX: usize = 64 * 1024;

fn commit_tree(repo: &Path, tree: &str, parent: &str, message: &str) -> Result<String> {
    use std::io::Write;
    // On argv the spawn runs under a scoped `--check` deadline like every
    // other git call (the bounded runner has no stdin). `-m` writes the same
    // bytes: git ends it with one newline, and car_message already does.
    // trace:TASK-3964 | ai:claude
    if message.len() <= ARGV_MESSAGE_MAX && !message.contains('\0') {
        return git(repo, &["commit-tree", tree, "-p", parent, "-m", message]);
    }
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["commit-tree", tree, "-p", parent, "-F", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("could not run `git commit-tree`")?;
    child
        .stdin
        .take()
        .context("`git commit-tree` has no stdin")?
        .write_all(message.as_bytes())?;
    let out = child.wait_with_output()?;
    anyhow::ensure!(
        out.status.success(),
        "`git commit-tree` failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Dry-run rails: build in `repo`, test with a local check over a detached
/// checkout of each tip, and "land" by moving a simulated main. Nothing is
/// pushed, opened or merged. `history` records every main the simulation
/// produced, so a caller can show main was never red.
// trace:STORY-1690 | ai:claude
pub(crate) struct LocalRails<'a> {
    pub repo: PathBuf,
    pub main: String,
    pub check: Box<dyn FnMut(&Path) -> std::result::Result<(), String> + 'a>,
    pub history: Vec<String>,
    pub ledger: crate::gate::train_generated::Tolerance,
    pub initial_plan: Option<Built>,
}

impl LocalRails<'_> {
    /// Run the check on a detached checkout of `rev`.
    pub(crate) fn check_rev(&mut self, rev: &str) -> Result<CiVerdict> {
        let dir = tempfile::Builder::new()
            .prefix("aida-train-ci-")
            .tempdir()
            .context("could not create a checkout directory")?;
        let path = dir.path().join("tip");
        let path_s = path.to_string_lossy().to_string();
        git(
            &self.repo,
            &["worktree", "add", "--quiet", "--detach", &path_s, rev],
        )?;
        let result = (self.check)(&path);
        // Retire the checkout's mail first; a refusal keeps it. trace:STORY-1843 | ai:claude
        if let Err(e) =
            crate::mail_retention::remove_worktree(&self.repo, &path, true, "train check")
        {
            eprintln!("warning: kept the train check checkout {path_s}: {e:#}");
        }
        Ok(match result {
            Ok(()) => CiVerdict::Green,
            Err(why) => CiVerdict::Red(format!("local check at {}: {why}", short(rev))),
        })
    }
}

impl Rails for LocalRails<'_> {
    fn main_tip(&mut self) -> Result<String> {
        Ok(self.main.clone())
    }
    fn build(&mut self, base: &str, members: &[Member]) -> Result<Built> {
        // The first wave is the printed plan, including its commit timestamps.
        if let Some(plan) = self.initial_plan.take() {
            return Ok(plan);
        }
        build_with(&self.repo, base, members, self.ledger)
    }
    fn test(&mut self, trains: &[Built]) -> Result<Vec<CiVerdict>> {
        trains.iter().map(|t| self.check_rev(&t.tip)).collect()
    }
    fn land(&mut self, train: &Built) -> Result<Landing> {
        if train.base != self.main {
            return Ok(Landing::Stale);
        }
        self.main = train.tip.clone();
        self.history.push(self.main.clone());
        Ok(Landing::Landed(self.main.clone()))
    }
}

// ─────────────────────────── the live train ────────────────────────────

/// One train network step (origin fetch/push, a `gh` call): run with the
/// shared transient-retry policy — bounded backoff from `RetryConfig::load`
/// (about 3 attempts by default), retry notices on stderr, a non-transient
/// failure (auth, 4xx, conflict) returned at once, and the exhausted or
/// final error naming the step through the caller's `ensure!`.
// trace:BUG-2219 | ai:claude
pub(crate) fn net_output(
    repo: &Path,
    label: &str,
    mut build: impl FnMut() -> std::process::Command,
) -> Result<std::process::Output> {
    let config = crate::network_retry::RetryConfig::load(repo);
    crate::network_retry::retry_output(
        label,
        &config,
        &mut crate::network_retry::StderrSink,
        crate::forge_lookup::forge_lookup_deadline(),
        || {
            journal::before(label).map_err(std::io::Error::other)?;
            crate::forge_lookup::deadline_output(
                build(),
                crate::process_retry::command_output_retrying_etxtbsy,
            )
        },
    )
    .with_context(|| format!("could not run `{label}`"))
}

/// One required-check policy read (`gh api <endpoint>`). The spawn lives
/// behind forge.rs (STORY-2401).
// trace:BUG-2401 trace:BUG-2219 trace:STORY-2401 | ai:claude
fn train_policy_read(repo: &Path, endpoint: &str) -> Result<std::process::Output> {
    journal::before("read train policy")?;
    crate::forge::train_gh_api_read(repo, endpoint)
}

/// `gh` in the project root, returning its stdout. The spawn lives behind
/// forge.rs (STORY-2401).
// trace:BUG-2214 trace:STORY-2401 | ai:claude
fn gh_stdout(repo: &Path, args: &[&str]) -> Result<String> {
    journal::before("train forge command")?;
    crate::forge::train_gh_stdout(repo, args)
}

/// `git` in the main clone with origin's stored credentials kept out of argv
/// (BUG-2181), for the calls that contact origin.
fn origin_git(repo: &Path, args: &[&str]) -> Result<String> {
    // trace:BUG-2219 | ai:claude
    let out = net_output(repo, &format!("git {}", args.join(" ")), || {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(repo).args(args);
        aida_core::git_ops::configure_remote_credentials(&mut cmd, repo, "origin");
        cmd.stdin(std::process::Stdio::null());
        cmd
    })?;
    anyhow::ensure!(
        out.status.success(),
        "`git {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Fetch `base` from origin and return `origin/<base>`'s commit.
fn fetch_base(repo: &Path, base: &str) -> Result<String> {
    origin_git(
        repo,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "origin",
            &format!("+refs/heads/{base}:refs/remotes/origin/{base}"),
        ],
    )?;
    rev_parse(repo, &format!("origin/{base}"))
}

/// The per-member probes the member gate needs, so its order and its
/// fail-closed paths are testable without a forge.
// trace:STORY-1690 | ai:claude
pub(crate) trait MemberChecks {
    fn metadata(&mut self, pr: u64) -> std::result::Result<crate::forge::ChangeMetadata, String>;
    /// BUG-HOME-048: `ids` without those resolving to a spec PR `pr` on
    /// `head_ref` does not cover — the shared gate id filter, so the train
    /// never looks a verdict or spec policy up under a foreign bare id.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-048 | ai:claude
    fn covered_ids(&mut self, pr: u64, head_ref: &str, ids: Vec<String>) -> Vec<String>;
    /// The spec ids the verdict corpus is asked about for this member. Live,
    /// this is the set the merge step asks about, so the two cannot disagree.
    // trace:BUG-2569 | ai:claude
    fn corpus_ids(
        &mut self,
        pr: u64,
        head_ref: &str,
        title: &str,
        _subject: &str,
        _body: &str,
    ) -> std::result::Result<Vec<String>, MemberGateError> {
        Ok(self.covered_ids(
            pr,
            head_ref,
            crate::pr_ship::extract_pr_spec_ids(head_ref, title),
        ))
    }
    /// The local merge-hold marker's reason, if any.
    fn hold_marker(&mut self, pr: u64) -> Option<String>;
    fn labels(
        &mut self,
        pr: u64,
    ) -> std::result::Result<Option<crate::merge_hold::PinnedChange>, String>;
    /// Fetch the head branch, so the approval and the subject read it.
    fn fetch_head(&mut self, head_ref: &str) -> std::result::Result<(), String>;
    /// The head the PR's attested approval is pinned to; `None` if none.
    fn approval_pin(
        &mut self,
        pr: u64,
        head_ref: &str,
        head: &str,
    ) -> std::result::Result<Option<String>, String>;
    // trace:STORY-2401 | ai:codex
    fn checked_approval_pin(
        &mut self,
        pr: u64,
        head_ref: &str,
        head: &str,
    ) -> std::result::Result<Option<String>, MemberGateError> {
        self.approval_pin(pr, head_ref, head)
            .map_err(MemberGateError::Refused)
    }
    fn checked_corpus(
        &mut self,
        pr: u64,
        hints: &[String],
        head: &str,
    ) -> std::result::Result<(), MemberGateError> {
        self.corpus(pr, hints, head)
            .map_err(MemberGateError::Refused)
    }
    /// The root whose STORY-1405 review-in-progress markers ship honours.
    fn marker_root(&self) -> &Path;
    fn corpus(&mut self, pr: u64, hints: &[String], head: &str) -> std::result::Result<(), String>;
    /// The (subject, body) `aida pr ship` would give the squash merge.
    fn message(
        &mut self,
        pr: u64,
        meta: &crate::forge::ChangeMetadata,
        head: &str,
    ) -> std::result::Result<(String, String), String>;
    /// TASK-1602: why a live drive owns this PR (or the caller is a drive
    /// seat); `None` when ship's in-drive ownership gate passes.
    fn drive_block(&mut self, pr: u64) -> Option<String>;
    /// The project root when this member needs a build coverage baseline.
    fn coverage_root(&self) -> Option<&Path> {
        None
    }
    /// The specs the member ships, as ship's STORY-529/BUG-727 gates read them.
    fn spec_records(&mut self, ids: &[String]) -> Vec<crate::pr_cmd::ShipGateSpecRecord>;
    /// STORY-2884: withdraw the project's unset-mode drain default from
    /// `records` when the member's diff at `head` touches a protected gate
    /// path or cannot be read, as ship does.
    // trace:STORY-2884 | ai:claude
    fn withdraw_unset_defaults(
        &mut self,
        records: &mut [crate::pr_cmd::ShipGateSpecRecord],
        head: &str,
    );
    /// BUG-727: a human at an interactive terminal.
    fn interactive_tty(&self) -> bool;
    /// STORY-1698: whether an active mandate covers merging this member;
    /// `Err(None)` when there is no mandate, `Err(Some(why))` when one
    /// refuses. BUG-2214: `Ok` carries the cover so the land step can
    /// release a hold under it.
    // trace:BUG-2214 | ai:claude
    fn mandate_cover(
        &mut self,
        pr: u64,
        ids: &[String],
        head_ref: &str,
        head: &str,
    ) -> std::result::Result<crate::gate::mandate_ship::MandateCover, Option<MemberGateError>>;
    /// BUG-2214: is a fire-fighting mandate active at this instant? Gates
    /// only whether a held member's judgment defers to the cover; the cover
    /// itself re-reads the mandate.
    // trace:BUG-2214 | ai:claude
    fn mandate_active(&self) -> bool;
    // trace:BUG-2666 | ai:codex
    fn rechecking_release(&self) -> bool {
        false
    }
    /// A read-only report (`aida pr train --check`): the gate judges as
    /// usual but must leave no state behind.
    // trace:STORY-2824 | ai:claude
    fn read_only(&self) -> bool {
        false
    }
    /// Where full-tier CI stands on the member's exact head, read by commit.
    /// The default reports an untiered repository, which admits the member.
    // trace:STORY-2809 | ai:claude
    fn full_tier(
        &mut self,
        _head: &str,
    ) -> std::result::Result<crate::full_tier::FullTier, String> {
        Ok(crate::full_tier::FullTier::Untiered)
    }
    /// Whether this gate run admits the member into a train being built:
    /// false for a dry run and for a re-check of an admitted member, which
    /// write nothing to the forge or the activity log.
    // trace:STORY-2809 | ai:claude
    fn admitting(&self) -> bool {
        true
    }
    /// Start a full-tier run on an approved head that has none. `None` when
    /// this gate run must not write to the forge (a dry run, a re-check).
    // trace:STORY-2809 | ai:claude
    fn request_full_tier(&mut self, _pr: u64) -> Option<std::result::Result<bool, String>> {
        None
    }
}

/// The member gate's steps, in the order it runs them. `aida pr train
/// --check` names the first one a PR fails.
// trace:STORY-2824 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Gate {
    PromotionHold,
    /// Open, not a draft, same repository, on the default branch.
    #[default]
    PrState,
    /// Already a member of a live train.
    Riding,
    Drive,
    Hold,
    HoldLabels,
    ReviewClaim,
    Head,
    Approval,
    /// Full-tier CI at the approved head, where the repository tiers its CI.
    FullCi,
    Corpus,
    Message,
    SpecPolicy,
    /// An active mandate decides whether this PR is covered.
    Mandate,
    CulpritHold,
}

thread_local! { static LAST_GATE: std::cell::Cell<Gate> = const { std::cell::Cell::new(Gate::PrState) }; }

/// Note the step the member gate is entering.
// trace:STORY-2824 | ai:claude
fn at_gate(gate: Gate) {
    LAST_GATE.with(|g| g.set(gate));
    GATE_STEPS.with(|s| {
        let mut s = s.borrow_mut();
        let now = std::time::Instant::now();
        if let Some((prev, since)) = s.0.replace((gate, now)) {
            s.1.push((prev, now - since));
        }
    });
}

thread_local! {
    /// The member gate run on this thread: the step it is in, since when,
    /// and how long each finished step took. trace:BUG-2584 | ai:claude
    static GATE_STEPS: std::cell::RefCell<(Option<(Gate, std::time::Instant)>, Vec<(Gate, std::time::Duration)>)> =
        const { std::cell::RefCell::new((None, Vec::new())) };
}

/// Forget the step times of an earlier member gate run on this thread.
// trace:BUG-2584 | ai:claude
fn reset_gate_steps() {
    GATE_STEPS.with(|s| *s.borrow_mut() = (None, Vec::new()));
}

/// How long each step of the last member gate run on this thread took,
/// summed per step, slowest first; the step it ended in counts to now.
// trace:BUG-2584 | ai:claude
pub(crate) fn gate_step_times() -> Vec<(Gate, std::time::Duration)> {
    let mut out: Vec<(Gate, std::time::Duration)> = Vec::new();
    GATE_STEPS.with(|s| {
        let s = s.borrow();
        let open = s.0.map(|(gate, since)| (gate, since.elapsed()));
        for (gate, took) in s.1.iter().copied().chain(open) {
            match out.iter_mut().find(|(g, _)| *g == gate) {
                Some((_, total)) => *total += took,
                None => out.push((gate, took)),
            }
        }
    });
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out
}

// trace:BUG-2813 | ai:codex
fn finish_check_gate(finished: std::time::Instant) -> (Option<Gate>, bool) {
    let deadline = crate::forge_lookup::forge_lookup_deadline().filter(|end| *end <= finished);
    let gate = GATE_STEPS.with(|steps| {
        let mut steps = steps.borrow_mut();
        let (gate, since) = steps.0.take()?;
        steps.1.push((gate, finished - since));
        let deadline = deadline?;
        let mut start = finished;
        steps.1.iter().rev().find_map(|(gate, elapsed)| {
            start -= *elapsed;
            (start <= deadline).then_some(*gate)
        })
    });
    (gate, deadline.is_some())
}

/// The step the member gate on this thread last entered: after a refusal,
/// the one that refused.
// trace:STORY-2824 | ai:claude
pub(crate) fn last_gate() -> Gate {
    LAST_GATE.with(std::cell::Cell::get)
}

// `--skip-full-check` for this invocation's member gates, including the
// re-checks before landing. Scoped to this thread and cleared on unwind, like
// the advisor-loop guard. trace:STORY-2809 | ai:claude
thread_local! { static SKIP_FULL_CHECK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

/// Run `f` with the full-tier admission check overridden when `skip` is set.
// trace:STORY-2809 | ai:claude
pub(crate) fn with_skip_full_check<R>(skip: bool, f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            SKIP_FULL_CHECK.with(|v| v.set(self.0));
        }
    }
    let _reset = Reset(SKIP_FULL_CHECK.with(|v| v.replace(skip)));
    f()
}

// `--expect-head`: the one PR this invocation may train, pinned to one full
// head SHA for the whole run (admission, follow-up trains, the final re-gate).
// trace:BUG-2952 | ai:claude
thread_local! { static EXPECT_HEAD: std::cell::RefCell<Option<(u64, String)>> = const { std::cell::RefCell::new(None) }; }

/// Run `f` with PR `pin.0` pinned to head `pin.1`; `None` pins nothing.
// trace:BUG-2952 | ai:claude
pub(crate) fn with_expect_head<R>(pin: Option<(u64, String)>, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<(u64, String)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            EXPECT_HEAD.with(|v| v.replace(self.0.take()));
        }
    }
    let _reset = Reset(EXPECT_HEAD.with(|v| v.replace(pin)));
    f()
}

/// The refusal for `pr` at `head` when `--expect-head` pinned it elsewhere.
// trace:BUG-2952 | ai:claude
fn expect_head_refusal(pr: u64, head: &str) -> Option<String> {
    EXPECT_HEAD.with_borrow(|pin| match pin {
        Some((pinned, want)) if *pinned == pr && want != head => Some(format!(
            "PR {pr} head is {} but --expect-head named {}; request the train again for the new head",
            short(head),
            short(want)
        )),
        _ => None,
    })
}

/// The full-tier admission step: a member rides only when its exact, approved
/// head carries a green full-tier CI run. A head with no such run is refused
/// naming the run (and one is requested); `--skip-full-check` admits it and
/// records the override in the activity log.
// trace:STORY-2809 | ai:claude
// trace:STORY-2824 | ai:codex
fn full_tier_gate(
    checks: &mut dyn MemberChecks,
    pr: u64,
    head: &str,
) -> std::result::Result<(), MemberGateError> {
    let tier = checks.full_tier(head).map_err(|e| {
        MemberGateError::Unavailable(format!(
            "full-tier CI at its head could not be read ({e}); failing closed"
        ))
    })?;
    let Some(why) = crate::full_tier::admission_refusal(&tier, head) else {
        return Ok(());
    };
    if SKIP_FULL_CHECK.with(std::cell::Cell::get) {
        // A dry run admits nothing, and a re-check repeats an admission that
        // is already on record: neither logs an override.
        if checks.read_only() || !checks.admitting() {
            eprintln!("  ! #{pr}: {why} — passed (--skip-full-check)");
            return Ok(());
        }
        // The override admits only once it is on record.
        crate::pr_service::try_append_ship_activity_line(
            checks.marker_root(),
            &crate::full_tier::skip_event(&chrono::Utc::now().to_rfc3339(), pr, head, &why),
        )
        .map_err(|e| {
            MemberGateError::Refused(format!(
                "{why}; `--skip-full-check` could not record the override in the activity log \
                 ({e}), so the member is not admitted"
            ))
        })?;
        eprintln!("  ! #{pr}: {why} — admitted anyway (--skip-full-check)");
        return Ok(());
    }
    let requested = match tier {
        // trace:TASK-3105 | ai:codex
        crate::full_tier::FullTier::Missing | crate::full_tier::FullTier::Failed { .. }
            if !checks.read_only() =>
        {
            match checks.request_full_tier(pr) {
                Some(Ok(true)) => "; a full-tier run was requested just now",
                Some(Err(e)) => {
                    eprintln!("  ! #{pr}: could not request a full-tier run: {e}");
                    ""
                }
                _ => "",
            }
        }
        _ => "",
    };
    Err(MemberGateError::Refused(format!(
        "{why}{requested} (`--skip-full-check` overrides)"
    )))
}

/// The spec IDs a member ships, read the way ship reads them: its branch and
/// title, the trailing IDs of its squash subject and of each commit subject
/// in its body.
// trace:STORY-1690 | ai:claude
pub(crate) fn member_spec_ids(
    head_ref: &str,
    title: &str,
    subject: &str,
    body: &str,
) -> Vec<String> {
    let mut ids = crate::pr_ship::extract_pr_spec_ids(head_ref, title);
    for line in std::iter::once(subject).chain(body.lines()) {
        ids.extend(member_line_spec_ids(line));
    }
    ids.sort();
    ids.dedup();
    ids
}

/// The IDs one message line names in its trailing groups and Refs groups.
// trace:BUG-2798 | ai:claude
pub(crate) fn member_line_spec_ids(line: &str) -> Vec<String> {
    // Policy reads every constituent claim and reference; only the landed
    // completion body is narrowed to the PR's completing claims.
    // trace:BUG-2635 | ai:codex
    let mut ids = Vec::new();
    crate::pr_lookup::push_paren_spec_ids_from_line(line, &mut ids);
    ids.extend(crate::pr_ship::refs_spec_ids_in_text(line));
    ids
}

/// Every place of a member that names `id`, through the parsers of
/// [`member_spec_ids`]: `branch`, `title`, `subject`, `body line N` (from 1).
/// The first three are named, then `and K more`; empty when none names it.
// trace:BUG-2798 | ai:claude
pub(crate) fn member_spec_id_origin(
    head_ref: &str,
    title: &str,
    subject: &str,
    body: &str,
    id: &str,
) -> String {
    let names = |ids: Vec<String>| ids.iter().any(|s| aida_core::id_identity::same_id(s, id));
    let mut places = Vec::new();
    if names(crate::pr_ship::extract_pr_spec_ids(head_ref, "")) {
        places.push("branch".to_string());
    }
    if names(crate::pr_ship::extract_pr_spec_ids("", title)) {
        places.push("title".to_string());
    }
    if names(member_line_spec_ids(subject)) {
        places.push("subject".to_string());
    }
    for (n, line) in body.lines().enumerate() {
        if names(member_line_spec_ids(line)) {
            places.push(format!("body line {}", n + 1));
        }
    }
    let more = places.len().saturating_sub(3);
    let named = places[..places.len() - more].join(", ");
    if more == 0 {
        named
    } else {
        format!("{named} and {more} more")
    }
}

/// `id`, followed by its origin in parentheses when it has one.
// trace:BUG-2798 | ai:claude
pub(crate) fn placed(id: &str, origin: String) -> String {
    match origin.is_empty() {
        true => id.to_string(),
        false => format!("{id} ({origin})"),
    }
}

/// Ship's spec-policy gates for one member, through ship's own filters:
/// STORY-529 `review:draft-only`, then the BUG-727 supervised-merge gate,
/// which only a human at a terminal or (STORY-1698) an active mandate's
/// cover passes. `Some` is the refusal.
// trace:STORY-1690 trace:STORY-529 trace:BUG-727 trace:STORY-1698 | ai:claude
#[cfg(test)]
pub(crate) fn member_spec_policy_refusal(
    records: Vec<crate::pr_cmd::ShipGateSpecRecord>,
    interactive_tty: bool,
    mandate_cover: impl FnOnce() -> std::result::Result<(), Option<MemberGateError>>,
) -> Option<MemberGateError> {
    member_spec_policy_refusal_at(records, interactive_tty, |_| String::new(), mandate_cover)
}

/// [`member_spec_policy_refusal`], naming each refused ID's `origin`.
// trace:BUG-2798 | ai:claude
pub(crate) fn member_spec_policy_refusal_at(
    records: Vec<crate::pr_cmd::ShipGateSpecRecord>,
    interactive_tty: bool,
    origin: impl Fn(&str) -> String,
    mandate_cover: impl FnOnce() -> std::result::Result<(), Option<MemberGateError>>,
) -> Option<MemberGateError> {
    let named = |id: &str| placed(id, origin(id));
    let draft_only = crate::pr_cmd::draft_only_specs_in(&records);
    if !draft_only.is_empty() {
        let draft_only: Vec<String> = draft_only.iter().map(|id| named(id)).collect();
        return Some(
            format!(
                "{} tagged `{}`: a human reviews and merges it; the train does not",
                draft_only.join(", "),
                crate::gate::ship::DRAFT_ONLY_TAG
            )
            .into(),
        );
    }
    // A human at a terminal needs no mandate; read one only when it matters.
    // A covering mandate is ship's `interactive_tty || mandate_cover.is_ok()`,
    // which passes the supervised gate outright.
    let holds = crate::pr_cmd::supervised_specs_in(records, interactive_tty);
    if holds.is_empty() {
        return None;
    }
    let refusal = mandate_cover().err()?;
    let marked: Vec<String> = holds
        .iter()
        // The origin follows the label, so `<ID> is marked` stays one phrase
        // that readers and checks can find. trace:BUG-2798 | ai:claude
        .map(|(id, label)| match origin(id) {
            o if o.is_empty() => format!("{id} is marked {label}"),
            o => format!("{id} is marked {label} (named in the {o})"),
        })
        .collect();
    let reason = format!(
        "{}: its merge needs a human at a terminal or an active mandate; the train never \
         auto-merges a supervised spec.",
        marked.join(", ")
    );
    Some(match refusal {
        Some(error) => {
            error.map_reason(|why| format!("{reason} The mandate does not cover it: {why}."))
        }
        None => reason.into(),
    })
}

/// The member gate: everything `aida pr ship` checks before it merges a PR,
/// minus the CI wait (the train's own CI replaces it), and with no way to
/// release a hold. `Ok` carries the commit message ship would write.
// trace:STORY-1690 | ai:claude
// Settled policy refusals eject; failed evidence reads retain the train.
// trace:STORY-2401 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemberGateError {
    Refused(String),
    Unavailable(String),
    GateConfigUnreadable(String),
}
impl From<&str> for MemberGateError {
    fn from(why: &str) -> Self {
        Self::Refused(why.to_owned())
    }
}
impl From<String> for MemberGateError {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}
impl MemberGateError {
    fn map_reason(self, f: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Refused(why) => Self::Refused(f(why)),
            Self::Unavailable(why) => Self::Unavailable(f(why)),
            Self::GateConfigUnreadable(why) => Self::GateConfigUnreadable(f(why)),
        }
    }

    fn reason(self) -> String {
        match self {
            Self::Refused(why) | Self::Unavailable(why) | Self::GateConfigUnreadable(why) => why,
        }
    }
}
pub(crate) fn gate_member_with(
    checks: &mut dyn MemberChecks,
    base: &str,
    pr: u64,
) -> std::result::Result<Member, String> {
    typed_gate_member_with(checks, base, pr).map_err(MemberGateError::reason)
}

fn typed_gate_member_with(
    checks: &mut dyn MemberChecks,
    base: &str,
    pr: u64,
) -> std::result::Result<Member, MemberGateError> {
    // trace:BUG-2584 | ai:codex
    let _discovery = crate::gate::ledger::checked::DiscoveryScope::enter();
    reset_gate_steps();
    at_gate(Gate::PrState);
    let meta = checks.metadata(pr).map_err(MemberGateError::Unavailable)?;
    if let Some(why) = member_metadata_refusal(&meta, base) {
        return Err(why.into());
    }
    let head = meta.head_sha.trim().to_string();
    let head_ref = meta.head_ref.trim().to_string();
    if head.is_empty() || head_ref.is_empty() {
        return Err(MemberGateError::Unavailable(
            "its head could not be read from the forge; failing closed".to_string(),
        ));
    }
    // trace:BUG-2952 | ai:claude
    if let Some(why) = expect_head_refusal(pr, &head) {
        return Err(MemberGateError::Refused(why));
    }
    // Apply at the typed gate too: recovery and pre-land confirmations use it
    // directly. Compare the authoritative evidence with this metadata snapshot.
    // trace:STORY-2691 | ai:codex
    let automatic = ADVISOR_LOOP.with(std::cell::Cell::get);
    if automatic {
        let observed = crate::review_watch::advisor_train_eligible(checks.marker_root(), pr)?;
        if observed != head {
            return Err(MemberGateError::Unavailable(
                "head moved during automatic train admission".into(),
            ));
        }
    }
    // TASK-1602: ship's in-drive ownership gate. trace:STORY-1690 | ai:claude
    at_gate(Gate::Drive);
    if let Some(detail) = checks.drive_block(pr) {
        return Err(MemberGateError::Refused(format!(
            "a live drive owns it ({detail}); its independent reviewer gates the merge"
        )));
    }
    // BUG-2214 (Q2 ruling): with no active mandate a held member refuses
    // byte-identically to before; under one, the judgment defers to the
    // mandate cover below, where the ids and the head exist.
    // trace:BUG-2214 | ai:claude
    at_gate(Gate::Hold);
    let held = checks.hold_marker(pr);
    if let Some(reason) = &held {
        // A hold may have appeared since automatic readiness last read it.
        // trace:STORY-3181 | ai:codex
        if automatic {
            return Err(MemberGateError::Refused(format!(
                "it is under a merge hold ({}); the automatic train only admits unheld members",
                reason.trim()
            )));
        }
        if !checks.mandate_active() {
            return Err(MemberGateError::Refused(format!(
                "it is under a merge hold ({}); the train never releases a hold",
                reason.trim()
            )));
        }
    }
    at_gate(Gate::HoldLabels);
    match checks.labels(pr) {
        Ok(Some(c)) => {
            if let Some(why) = member_label_refusal(&c, held.is_some()) {
                return Err(why.into());
            }
        }
        Ok(None) => {}
        Err(e) => {
            return Err(MemberGateError::Unavailable(format!(
                "its labels could not be read ({e}); failing closed"
            )))
        }
    }
    // STORY-1405: a reviewer's claim on this head blocks the train exactly
    // as it blocks ship; the head is known, so the marker cannot be skipped.
    at_gate(Gate::ReviewClaim);
    // A read-only report leaves an expired marker in place.
    // trace:STORY-2824 | ai:claude
    let claim = if checks.read_only() {
        crate::gate::review_marker::merge_gate_peek(checks.marker_root(), pr, || Some(head.clone()))
    } else {
        crate::gate::review_marker::merge_gate(checks.marker_root(), pr, || Some(head.clone()))
    };
    if let crate::gate::review_marker::MergeGate::UnderReview(m) = claim {
        return Err(crate::gate::review_marker::refusal_message(&m).into());
    }
    at_gate(Gate::Head);
    checks.fetch_head(&head_ref).map_err(|e| {
        MemberGateError::Unavailable(format!("its head could not be fetched ({e})"))
    })?;
    at_gate(Gate::Approval);
    let pin = match checks.checked_approval_pin(pr, &head_ref, &head) {
        Ok(Some(pin)) => pin,
        Ok(None) => return Err("no approval is recorded for it".to_string().into()),
        Err(why) => return Err(why),
    };
    if !crate::forge::head_matches_pin(&pin, &head) {
        return Err(MemberGateError::Refused(format!(
            "its approval is pinned to {}, not its head {}",
            short(&pin),
            short(&head)
        )));
    }
    // The full-tier CI rule for an approved head belongs here, after the
    // approval and before the corpus, so a report names it as its own step.
    // trace:STORY-2824 | ai:claude
    at_gate(Gate::FullCi);
    // Only an approved head is asked for (or granted) a full-tier run.
    // trace:STORY-2809 | ai:claude
    full_tier_gate(checks, pr, &head)?;
    // BUG-HOME-048: both id lists pass the PR's trailer coverage.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-048 | ai:claude
    // Compose the message before checking every spec it names, as the
    // merge step will. Preserve each gate's reporting boundary.
    // trace:BUG-2569 trace:STORY-2824 | ai:codex
    at_gate(Gate::Message);
    let (subject, body) = checks
        .message(pr, &meta, &head)
        .map_err(MemberGateError::Unavailable)?;
    at_gate(Gate::Corpus);
    let hints = checks.corpus_ids(pr, &head_ref, &meta.title, &subject, &body)?;
    checks.checked_corpus(pr, &hints, &head)?;
    at_gate(Gate::SpecPolicy);
    // STORY-529, BUG-727, STORY-1698: the spec-policy gates ship applies
    // before it merges. trace:STORY-1690 | ai:claude
    let ids = checks.covered_ids(
        pr,
        &head_ref,
        member_spec_ids(&head_ref, &meta.title, &subject, &body),
    );
    let (mut records, coverage_baseline) = match checks.coverage_root() {
        Some(root) => {
            let store = crate::pr_lookup::load_review_story_inventory(root)
                .map_err(|e| MemberGateError::Unavailable(format!("car #{pr} coverage: {e:#}")))?;
            let specs = verified::covered_specs_in(
                root,
                &store,
                pr,
                &head_ref,
                &meta.title,
                &subject,
                &body,
            )
            .map_err(|e| MemberGateError::Refused(format!("car #{pr} coverage: {e:#}")))?;
            let baseline = verified::CoverageBaseline {
                branch: head_ref.clone(),
                title: meta.title.clone(),
                specs: specs
                    .iter()
                    .map(|(_, req)| (req.id, req.friendly_id()))
                    .collect(),
            };
            (
                crate::pr_service::ship_gate_spec_records_of(&store, root, specs),
                Some(baseline),
            )
        }
        None => (checks.spec_records(&ids), None),
    };
    let tty = checks.interactive_tty();
    if !tty {
        // trace:STORY-2884 | ai:claude
        checks.withdraw_unset_defaults(&mut records, &head);
    }
    // BUG-2214: the cover is read at most once per gate run — the supervised
    // gate and the hold release share it. trace:BUG-2214 | ai:claude
    let mut cover_slot: Option<
        std::result::Result<crate::gate::mandate_ship::MandateCover, Option<MemberGateError>>,
    > = None;
    let origin = |id: &str| member_spec_id_origin(&head_ref, &meta.title, &subject, &body, id);
    if let Some(why) = member_spec_policy_refusal_at(records, tty, origin, || {
        let cover = checks.mandate_cover(pr, &ids, &head_ref, &head);
        let outcome = cover.as_ref().map(|_| ()).map_err(Clone::clone);
        cover_slot = Some(cover);
        outcome
    }) {
        return Err(why);
    }
    // BUG-2214: a held member is admitted exactly when ship's mandate cover
    // would release its hold; the release itself happens at land time, under
    // the merge lease, through ship's own release sequence.
    // trace:BUG-2214 | ai:claude
    // Persist audit evidence separately from the live, non-serialized cover.
    // trace:STORY-2733 | ai:codex
    // trace:BUG-2666 | ai:codex
    if checks.rechecking_release() {
        if held.is_some() {
            return Err("a hold appeared after the train released its covered hold"
                .to_string()
                .into());
        }
        if cover_slot.is_none() {
            let cover = checks
                .mandate_cover(pr, &ids, &head_ref, &head)
                .map_err(|why| {
                    why.unwrap_or_else(|| {
                        MemberGateError::Refused("the release mandate is no longer active".into())
                    })
                })?;
            cover_slot = Some(Ok(cover));
        }
    }
    let policy_cover = cover_slot.as_ref().and_then(|c| c.as_ref().ok()).cloned();
    let gate_audit = policy_cover.as_ref().and_then(|c| c.gate_audit());
    let release = match &held {
        None => None,
        Some(reason) => {
            at_gate(Gate::Hold);
            let cover = match cover_slot {
                Some(cover) => cover,
                None => checks.mandate_cover(pr, &ids, &head_ref, &head),
            };
            match cover {
                Ok(cover) => Some(cover),
                Err(why) => {
                    let reason = format!(
                        "it is under a merge hold ({}); the mandate does not release it",
                        reason.trim()
                    );
                    return Err(match why {
                        Some(error) => error.map_reason(|why| format!("{reason} — {why}")),
                        None => reason.into(),
                    });
                }
            }
        }
    };
    let gate_audit = release.as_ref().and_then(|c| c.gate_audit()).or(gate_audit);
    // trace:STORY-2733 | ai:claude
    let cover = policy_cover.or_else(|| release.clone());
    Ok(Member {
        gate_audit,
        pr,
        head,
        subject,
        body,
        release,
        cover,
        coverage_baseline,
    })
}

/// Limit the automatic mandate lane to named drive specs and unprotected paths.
// trace:STORY-3181 | ai:codex
fn drive_lane_refusal(
    ids: &[String],
    store: Option<&aida_core::RequirementsStore>,
    gate_match: Option<&crate::gate::mandate_gates::GateMatch>,
) -> std::result::Result<(), MemberGateError> {
    let refuse = drive_refusal;
    if ids.is_empty() {
        return Err(refuse("the PR ships no specs".to_string()));
    }
    let store = store.ok_or_else(|| {
        MemberGateError::Unavailable(
            "the spec store could not be read to check each spec's mode; failing closed".into(),
        )
    })?;
    let mut specs = Vec::new();
    for id in ids {
        let req = store
            .get_requirement_unambiguous(id)
            .map_err(|error| refuse(error.to_string()))?
            .ok_or_else(|| refuse(format!("{id} is not in the spec store")))?;
        specs.push(req);
    }
    drive_specs_refusal(store, &specs, gate_match)
}

fn drive_refusal(cause: String) -> MemberGateError {
    MemberGateError::Refused(format!(
        "the automatic train lands only drive specs under a mandate ({cause}); a human ships it"
    ))
}

/// [`drive_lane_refusal`] over specs the caller has already resolved.
// trace:STORY-3181 | ai:codex
fn drive_specs_refusal(
    store: &aida_core::RequirementsStore,
    specs: &[&aida_core::Requirement],
    gate_match: Option<&crate::gate::mandate_gates::GateMatch>,
) -> std::result::Result<(), MemberGateError> {
    use aida_core::ExecutionMode;

    let refuse = drive_refusal;
    for &req in specs {
        let mode = crate::gate::ship::gating_execution_mode(&store.requirements, req);
        if mode != Some(ExecutionMode::Drive) {
            let label = mode.map_or_else(|| "unset (supervised)".to_string(), |m| m.to_string());
            return Err(refuse(format!("{} is {label}", req.friendly_id())));
        }
    }
    if let Some(hit) = gate_match {
        return Err(refuse(format!(
            "it changes the protected path {}",
            hit.path
        )));
    }
    Ok(())
}

/// [`MemberChecks`] against the project's forge, store and main clone.
// trace:STORY-1690 | ai:claude
pub(crate) struct LiveChecks<'a> {
    pub project_root: &'a Path,
    pub main_worktree: &'a Path,
    pub forge: &'a dyn crate::forge::Forge,
    pub base: &'a str,
    /// The PR was named on the command line, not swept in by `--all-ready`.
    pub named: bool,
    /// `aida pr train --check`: judge, and write nothing — no gate ledger
    /// answer, no held-gate event, no hold mirror, no activity line.
    // trace:STORY-2824 | ai:claude
    pub read_only: bool,
    actor_probe: Option<check::ActorProbe>,
    /// This gate run admits the member into a train being built (not a dry
    /// run, not a re-check): it may ask the forge to start a missing
    /// full-tier run and log a `--skip-full-check` override.
    // trace:STORY-2809 | ai:claude
    pub request_full: bool,
    /// `aida pr train --dry-run`: a refusing mandate cover is reported, not
    /// logged as a ship attempt under the mandate.
    pub dry_run: bool,
    pub released_member: Option<&'a Member>,
}

/// Who recorded the refusal a hold on `pr` stands on and what it asks for,
/// appended to the hold's reason; empty for a hold without a verdict.
// trace:TASK-3923 | ai:claude
fn refusal_note(root: &Path, pr: u64) -> String {
    let hold = crate::gate::merge_hold_core::read_hold_record(root, pr);
    let Some(arming) = hold.and_then(|hold| hold.verdict_ref) else {
        return String::new();
    };
    let head = arming.reviewed_sha.as_deref();
    // A later verdict under the same key is not the one that armed the hold.
    let ask =
        crate::gate::review_verdict::read_recorded_verdict_for_change(root, &arming.key, pr, head)
            .filter(|v| v.kind.requires_changes() && v.recorded_by == arming.recorded_by)
            .and_then(|v| v.findings.into_iter().next().or(v.summary))
            .unwrap_or_else(|| "see the recorded verdict".into());
    let ask = ask.split_whitespace().collect::<Vec<_>>().join(" ");
    let ask: String = ask.chars().take(300).collect();
    let by = arming.recorded_by.as_deref().unwrap_or("an unnamed seat");
    format!(", recorded by {by}: {ask}")
}

impl LiveChecks<'_> {
    /// Log a refusing mandate cover as a `refused` ship row under the active
    /// mandate. A dry run ships nothing, so its own output is the only record.
    // trace:BUG-2948 | ai:claude
    pub(crate) fn record_ship_refused(&self, pr: u64, message: &str) {
        if !self.dry_run {
            crate::mandate_drive::ship_refused(self.main_worktree, pr, message);
        }
    }
}

impl MemberChecks for LiveChecks<'_> {
    fn metadata(&mut self, pr: u64) -> std::result::Result<crate::forge::ChangeMetadata, String> {
        // Load the node labels before any check looks a spec up: `aida advisor
        // loops` (the auto-train) returns before any dispatcher loads them.
        // trace:BUG-2920 | ai:claude
        if let Some(s) = aida_core::store_locate::detect_distributed_store_from(self.project_root) {
            aida_core::node_alias::install_from_store(&s);
        }
        match self
            .forge
            .observe_change_metadata(pr, &mut crate::network_retry::NoopSink)
        {
            crate::forge_observed::Observed::Known(Ok(meta)) => {
                if let Some(probe) = &mut self.actor_probe {
                    probe.head = Some(meta.head_sha.clone());
                }
                Ok(meta)
            }
            crate::forge_observed::Observed::Known(Err(why))
            | crate::forge_observed::Observed::Pending(why)
            | crate::forge_observed::Observed::Transient(why) => {
                Err(format!("its metadata could not be read ({why})"))
            }
        }
    }
    fn covered_ids(&mut self, pr: u64, head_ref: &str, ids: Vec<String>) -> Vec<String> {
        // trace:BUG-2920 | ai:claude
        let ids = verified::agreed_source_ids(self.project_root, ids);
        crate::gate::trailer_coverage::covered_gate_ids(self.project_root, head_ref, Some(pr), ids)
    }
    // The branch and title ids as before, plus everything the merge step
    // will ask about. A member whose ids the merge step cannot derive is
    // refused here: it would board and stop the train at the merge step.
    // trace:BUG-2569 trace:BUG-2920 | ai:claude
    fn corpus_ids(
        &mut self,
        pr: u64,
        head_ref: &str,
        title: &str,
        subject: &str,
        body: &str,
    ) -> std::result::Result<Vec<String>, MemberGateError> {
        let merge_step =
            verified::merge_step_spec_ids(self.project_root, pr, head_ref, title, subject, body)
                .map_err(|e| {
                    let why = format!("its source specs could not be resolved ({e:#})");
                    match crate::load_store_for_lookup(self.project_root) {
                        None => MemberGateError::Unavailable(why),
                        Some(_) => MemberGateError::Refused(why),
                    }
                })?;
        let mut ids = self.covered_ids(
            pr,
            head_ref,
            crate::pr_ship::extract_pr_spec_ids(head_ref, title),
        );
        for id in merge_step {
            if !ids.iter().any(|have| have.eq_ignore_ascii_case(&id)) {
                ids.push(id);
            }
        }
        Ok(ids)
    }
    fn hold_marker(&mut self, pr: u64) -> Option<String> {
        crate::gate::merge_hold_core::read_hold(self.main_worktree, pr)
            .map(|reason| reason + &refusal_note(self.main_worktree, pr))
    }
    fn labels(
        &mut self,
        pr: u64,
    ) -> std::result::Result<Option<crate::merge_hold::PinnedChange>, String> {
        // Nested gate reads need their own durable intent, even when the
        // preceding metadata read checkpoint succeeded. trace:STORY-2401 | ai:codex
        journal::before("read member labels").map_err(|e| format!("{e:#}"))?;
        let labels =
            crate::merge_hold::fetch_pinned_change(self.project_root, self.forge.kind(), pr)
                .map_err(|e| e.to_string())?;
        if let Some(probe) = &mut self.actor_probe {
            let Some(change) = labels.as_ref().filter(|change| {
                change.is_open() && change.head_sha.is_some() && change.head_sha == probe.head
            }) else {
                return Err("PR head or lifecycle changed during next-actor observation".into());
            };
            probe.human_clearance_label =
                !change.cleared_label && (change.hold_label || change.recorded_label);
        }
        Ok(labels)
    }
    fn fetch_head(&mut self, head_ref: &str) -> std::result::Result<(), String> {
        origin_git(
            self.main_worktree,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "origin",
                &format!("+refs/heads/{head_ref}:refs/remotes/origin/{head_ref}"),
            ],
        )
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
    }
    fn approval_pin(
        &mut self,
        pr: u64,
        head_ref: &str,
        head: &str,
    ) -> std::result::Result<Option<String>, String> {
        // trace:STORY-2824 | ai:claude
        if self.read_only {
            return self
                .checked_approval_pin(pr, head_ref, head)
                .map_err(MemberGateError::reason);
        }
        crate::gate::approval::merge_path_approval_gate(
            self.project_root,
            pr,
            &[],
            Some(head_ref),
            Some(head),
        )
    }
    // trace:STORY-2401 | ai:codex
    fn checked_approval_pin(
        &mut self,
        pr: u64,
        head_ref: &str,
        head: &str,
    ) -> std::result::Result<Option<String>, MemberGateError> {
        // trace:STORY-2824 | ai:claude
        // Reuse the caller's forge so reports never repair forge configuration
        // and the approval orchestrator needs no new outside paths.
        // trace:STORY-2824 | ai:codex
        let observed = if self.read_only {
            crate::gate::approval::peek_merge_path_approval_gate(
                self.project_root,
                pr,
                &[],
                Some(head_ref),
                Some(head),
                &|| {
                    self.forge
                        .observe_change_metadata(pr, &mut crate::network_retry::NoopSink)
                        .map(|result| result.map(|metadata| metadata.base_ref))
                },
            )
        } else {
            crate::gate::approval::observe_merge_path_approval_gate(
                self.project_root,
                pr,
                &[],
                Some(head_ref),
                Some(head),
            )
        };
        match observed {
            crate::forge_observed::Observed::Known(result) => {
                result.map_err(MemberGateError::Refused)
            }
            crate::forge_observed::Observed::Pending(why)
            | crate::forge_observed::Observed::Transient(why) => {
                Err(MemberGateError::Unavailable(why))
            }
        }
    }
    fn checked_corpus(
        &mut self,
        pr: u64,
        hints: &[String],
        head: &str,
    ) -> std::result::Result<(), MemberGateError> {
        let decision = crate::gate::merge_hold_core::corpus_gate_decision(
            self.project_root,
            pr,
            hints,
            Some(self.base),
            || Some(head.to_string()),
            !self.read_only,
        )
        .map_err(|e| MemberGateError::Unavailable(format!("{e:#}")))?;
        // A read-only report states the refusal without arming its mirrors.
        // trace:STORY-2824 | ai:claude
        if self.read_only {
            return match decision {
                crate::gate::merge_hold_core::CorpusMergeGate::Clear => Ok(()),
                crate::gate::merge_hold_core::CorpusMergeGate::Refuse { message, .. } => {
                    Err(MemberGateError::Refused(message))
                }
            };
        }
        crate::gate::merge_hold_core::enforce_corpus_decision(self.project_root, pr, decision)
            .map_err(|e| MemberGateError::Refused(format!("{e:#}")))
    }
    fn marker_root(&self) -> &Path {
        self.main_worktree
    }
    fn corpus(&mut self, pr: u64, hints: &[String], head: &str) -> std::result::Result<(), String> {
        // trace:STORY-2824 | ai:claude
        if self.read_only {
            return self
                .checked_corpus(pr, hints, head)
                .map_err(MemberGateError::reason);
        }
        crate::gate::merge_hold_core::enforce_corpus_gate_before_merge(
            self.project_root,
            pr,
            hints,
            Some(self.base),
            || Some(head.to_string()),
        )
        .map_err(|e| format!("{e:#}"))
    }
    fn message(
        &mut self,
        pr: u64,
        meta: &crate::forge::ChangeMetadata,
        head: &str,
    ) -> std::result::Result<(String, String), String> {
        let ship_meta = if self.forge.kind() == crate::forge::ForgeKind::GitHub {
            // trace:STORY-2401 | ai:codex
            journal::before("read member title and body").map_err(|e| format!("{e:#}"))?;
            // trace:STORY-2824 | ai:codex
            let (title, body) = self
                .forge
                .change_title_and_body(pr)
                .map_err(|e| format!("its title and body could not be read ({e:#})"))?;
            crate::pr_cmd::PrShipMetadata {
                title,
                body,
                number: Some(pr),
            }
        } else {
            crate::pr_cmd::PrShipMetadata {
                title: meta.title.clone(),
                body: String::new(),
                number: Some(pr),
            }
        };
        let subject = member_subject_at_head(
            self.project_root,
            self.main_worktree,
            &ship_meta,
            meta.head_ref.trim(),
            head,
        )?;
        let body = member_body(self.project_root, self.base, head, &ship_meta.body)?;
        Ok((subject, body))
    }
    fn drive_block(&mut self, pr: u64) -> Option<String> {
        crate::pr_cmd::probe_ship_drive_block(self.main_worktree, pr).map(|b| b.detail)
    }
    fn coverage_root(&self) -> Option<&Path> {
        (ADVISOR_LOOP.get()
            && crate::landing_policy::load(self.main_worktree).auto_train_supervised_under_mandate)
            .then_some(self.project_root)
    }
    fn spec_records(&mut self, ids: &[String]) -> Vec<crate::pr_cmd::ShipGateSpecRecord> {
        crate::pr_cmd::ship_gate_spec_records_for_ids(self.project_root, ids.to_vec())
    }
    // trace:STORY-2884 | ai:claude
    fn withdraw_unset_defaults(
        &mut self,
        records: &mut [crate::pr_cmd::ShipGateSpecRecord],
        head: &str,
    ) {
        let (root, base) = (self.main_worktree, self.base);
        crate::pr_cmd::withdraw_unset_defaults(records, || {
            crate::gate::unset_mode::changed_paths(root, &format!("origin/{base}"), head)
        });
    }
    fn interactive_tty(&self) -> bool {
        // trace:STORY-3181 | ai:codex
        !ADVISOR_LOOP.with(std::cell::Cell::get)
            && self.actor_probe.is_none()
            && tty_consents(crate::pr_cmd::ship_interactive_tty(), self.named)
    }
    fn mandate_cover(
        &mut self,
        pr: u64,
        ids: &[String],
        head_ref: &str,
        head: &str,
    ) -> std::result::Result<crate::gate::mandate_ship::MandateCover, Option<MemberGateError>> {
        use crate::gate::mandate_traces::{self as traces, EvidenceScope};

        // Pin the collector's canonical store across collection and the mode read.
        // trace:STORY-3181 | ai:codex
        let unavailable = || {
            Some(MemberGateError::Unavailable(
                "spec store unreadable or changed during mandate collection".into(),
            ))
        };
        let pin = if ADVISOR_LOOP.with(std::cell::Cell::get) {
            let policy = crate::landing_policy::load(self.main_worktree);
            if let Some(why) = policy.auto_train_supervised_refusal() {
                at_gate(Gate::Mandate);
                return Err(Some(why.into()));
            }
            if !self.mandate_active() {
                return Err(None);
            }
            let root = crate::store_sync::detect_distributed_store_from(self.project_root)
                .and_then(|path| path.canonicalize().ok())
                .ok_or_else(unavailable)?;
            let snapshot =
                traces::store_snapshot_for_collection(&root).map_err(|_| unavailable())?;
            Some((root, snapshot))
        } else {
            None
        };
        let project_root = self.project_root;
        let check_paths = |cover: crate::gate::mandate_ship::MandateCover| {
            if let Some((root, before)) = &pin {
                if !cover.issued_supervised
                    || !crate::gate::mandate_ship::mandate_cover_still_active(&cover)
                {
                    return Err(None);
                }
                let (store, source) =
                    crate::gate::dispatch_deps::load_store_for_lookup_with_path(project_root)
                        .ok_or_else(unavailable)?;
                let after =
                    traces::store_snapshot_for_collection(root).map_err(|_| unavailable())?;
                if !source.distributed
                    || source.real_path.ok().as_ref() != Some(root)
                    || !traces::store_snapshot_stable(
                        root,
                        before,
                        &after,
                        &EvidenceScope::strict(),
                    )
                {
                    return Err(unavailable());
                }
                drive_lane_refusal(ids, Some(&store), cover.gate_match.as_ref()).map_err(Some)?;
            }
            Ok(cover)
        };
        // trace:STORY-2824 | ai:claude
        if self.read_only {
            if !self.mandate_active() {
                return Err(None);
            }
            at_gate(Gate::Mandate);
            // trace:TASK-3115 | ai:codex
            return crate::gate::mandate_ship::preview_ship_cover(
                self.project_root,
                self.main_worktree,
                self.main_worktree,
                pr,
                ids,
                head_ref,
                head,
            )
            .map_err(|refusal| {
                use crate::gate::mandate::MandateRefusal::*;
                let message = refusal.message(pr);
                let error = match &refusal {
                    GateConfigUnreadable(_) => MemberGateError::GateConfigUnreadable(message),
                    TraceEvidenceUnreadable(_)
                    | LabelsUnreadable(_)
                    | LedgerUnreadable(_)
                    | HistoryUnreadable { .. }
                    | SpecsUnresolved(_)
                    | ChangedPathsUnresolved => MemberGateError::Unavailable(message),
                    _ => MemberGateError::Refused(message),
                };
                if let Some(probe) = &mut self.actor_probe {
                    probe.mandate_refusal = Some(refusal);
                }
                Some(error)
            })
            .and_then(check_paths);
        }
        if let Some(member) = self.released_member {
            if member.pr != pr || member.head != head {
                return Err(Some(
                    "train member identity changed after hold release".into(),
                ));
            }
            let cover = member
                .release
                .as_ref()
                .ok_or_else(|| Some("missing train release coverage".into()))?;
            return crate::gate::mandate_ship::recheck_train_release(
                self.project_root,
                self.main_worktree,
                pr,
                head,
                cover,
                ids,
                head_ref,
            )
            .map_err(|r| Some(r.message(pr).into()))
            .and_then(check_paths);
        }
        let hold_root = crate::pr_cmd::pr_ship_hold_root(self.project_root);
        crate::gate::mandate_ship::mandate_ship_cover_for_ship(
            self.project_root,
            self.main_worktree,
            &hold_root,
            pr,
            ids,
            Some(head_ref),
            || Some(head.to_string()),
            false,
        )
        .map_err(|r| match r {
            crate::gate::mandate::MandateRefusal::NoMandate => None,
            r => {
                // BUG-2214: parity with ship's mandate_refusal_note — a
                // refusing cover is recorded, whichever surface asked.
                // trace:BUG-2214 | ai:claude
                let message = r.message(pr);
                crate::events::record_gate_held(
                    &hold_root,
                    crate::events::GATE_MANDATE_SHIP,
                    None,
                    Some(pr),
                    &message,
                );
                self.record_ship_refused(pr, &message);
                Some(message.into())
            }
        })
        .and_then(check_paths)
    }
    fn rechecking_release(&self) -> bool {
        self.released_member.is_some()
    }

    fn mandate_active(&self) -> bool {
        matches!(
            crate::gate::mandate::current_state(),
            crate::gate::mandate::MandateState::Active(_)
        )
    }
    // trace:STORY-2824 | ai:claude
    fn read_only(&self) -> bool {
        self.read_only
    }
    // trace:STORY-2809 | ai:claude
    // trace:STORY-2809 | ai:codex
    fn full_tier(&mut self, head: &str) -> std::result::Result<crate::full_tier::FullTier, String> {
        let tiered = crate::full_tier::repo_is_tiered(self.project_root)
            .map_err(|e| format!("workflow discovery: {e}"))?;
        self.forge
            .commit_checks(head)
            .map(|checks| crate::full_tier::judge(&checks, tiered))
            .map_err(|e| format!("{e:#}"))
    }
    // trace:STORY-2809 | ai:claude
    fn admitting(&self) -> bool {
        self.request_full
    }
    // trace:STORY-2809 | ai:claude
    fn request_full_tier(&mut self, pr: u64) -> Option<std::result::Result<bool, String>> {
        self.request_full.then(|| {
            crate::full_tier::request_full_ci(
                self.project_root,
                pr,
                crate::full_tier::FORGE_TIMEOUT,
            )
        })
    }
}

/// The car subject for a member, read at its gated, approved head sha (the
/// gate fetched it into `repo`). A same-named local branch in the merge
/// seat's checkout may be stale, so the branch is never consulted for the
/// commit message.
// trace:TASK-2272 | ai:claude
pub(crate) fn member_subject_at_head(
    project_root: &Path,
    repo: &Path,
    ship_meta: &crate::pr_cmd::PrShipMetadata,
    head_ref: &str,
    head: &str,
) -> std::result::Result<String, String> {
    let head_msg = git(repo, &["log", "-1", "--format=%B", head, "--"]).map_err(|e| {
        format!(
            "its approved head {} could not be read ({e:#})",
            short(head)
        )
    })?;
    let (subject, _trailer) = crate::pr_cmd::derive_pr_ship_squash_subject_from_message(
        project_root,
        ship_meta,
        head_ref,
        &head_msg,
        false,
    )
    .map_err(|e| format!("its squash subject could not be derived ({e:#})"))?;
    Ok(member_squash_subject(subject, &head_msg, &ship_meta.title))
}

/// The squash subject a member's car carries. Ship's derivation returns
/// `None` when its subject equals the branch head commit's own derived
/// subject, and ship then lets the forge use that commit subject. The train
/// does the same, so the car keeps the commit's `(SPEC-ID)` and `aida pull`
/// completes the spec. The PR title is the last resort.
// trace:STORY-1690 | ai:claude
pub(crate) fn member_squash_subject(
    derived: Option<String>,
    head_commit_message: &str,
    title: &str,
) -> String {
    if let Some(subject) = derived.filter(|s| !s.trim().is_empty()) {
        return subject;
    }
    let from_commit = crate::pr_ship::derive_pr_title_from_commit(head_commit_message);
    if from_commit.trim().is_empty() {
        title.trim().to_string()
    } else {
        from_commit
    }
}

/// Whether the train's PRs were named on its command line: every one is,
/// unless `--all-ready` swept them in. Feeds [`tty_consents`].
// trace:TASK-2272 | ai:claude
pub(crate) fn prs_named_on_command_line(opts: &TrainOptions) -> bool {
    !opts.all_ready
}

/// BUG-727: in ship, a human at a terminal consents to the merge because
/// they typed that PR's number. The train extends that consent only to the
/// PRs named on its command line; a PR swept in by `--all-ready` needs a
/// mandate's cover for a supervised spec.
// trace:STORY-1690 trace:BUG-727 | ai:claude
pub(crate) fn tty_consents(interactive_tty: bool, named: bool) -> bool {
    interactive_tty && named
}

// Recovery settles riders before admission, including an invocation whose only
// candidates were just recovered. It must not schedule those members again.
// trace:STORY-2401 | ai:codex
fn automatic_idle(all_ready: bool, candidates: &[u64]) -> bool {
    all_ready && candidates.is_empty() && ADVISOR_LOOP.with(std::cell::Cell::get)
}

/// The PR set retained journals must match to resume (BUG-2547), or `None`
/// when the automatic train backed off and recovery is skipped outright.
// trace:BUG-2735 | ai:claude
pub(crate) fn recovery_request(backed_off: bool, candidates: &[u64]) -> Option<&[u64]> {
    (!backed_off).then_some(candidates)
}

// Recovery can close the last open rider before discovery. Report those
// outcomes even though this automatic pass has no new train to run.
// trace:STORY-2691 | ai:codex
fn report_automatic_idle(
    all_ready: bool,
    candidates: &[u64],
    recovered: &Outcome,
    mut output: impl std::io::Write,
) -> Result<bool> {
    if !automatic_idle(all_ready, candidates) {
        return Ok(false);
    }
    for (pr, commit) in &recovered.landed {
        writeln!(output, "  landed #{pr} ({})", short(commit))?;
    }
    for e in &recovered.ejected {
        writeln!(output, "  ejected #{}: {}", e.pr, e.reason)?;
    }
    Ok(true)
}

fn filter_recovered_candidates(candidates: &mut Vec<u64>, recovered: &Outcome) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    candidates.retain(|n| seen.insert(*n));
    let had_candidates = !candidates.is_empty();
    candidates.retain(|n| {
        !recovered.landed.iter().any(|(pr, _)| pr == n)
            && !recovered.ejected.iter().any(|e| e.pr == *n)
    });
    anyhow::ensure!(
        had_candidates || !recovered.landed.is_empty() || !recovered.ejected.is_empty(),
        "no PRs to train: name them (`aida pr train 12 13`) or pass --all-ready"
    );
    Ok(())
}

/// BUG-2220: why `pr` already rides a live train, or `None`. `open_trains`
/// are the open `train/*` PRs as `(number, parsed members line)`;
/// `leased_trains` are the train PRs named by live train merge-leases that
/// are not already in the open list, with their members. A members line that
/// does not parse names nobody: the gate cannot tell who rides that train,
/// and blocking every candidate on one malformed body would stop all trains.
// trace:BUG-2220 | ai:claude
pub(crate) fn train_rider_refusal(
    pr: u64,
    open_trains: &[(u64, Option<Vec<(u64, String)>>)],
    leased_trains: &[(u64, Option<Vec<(u64, String)>>)],
) -> Option<String> {
    let rides = |members: &Option<Vec<(u64, String)>>| {
        members
            .as_ref()
            .is_some_and(|m| m.iter().any(|(n, _)| *n == pr))
    };
    if let Some((train, _)) = open_trains.iter().find(|(_, m)| rides(m)) {
        return Some(format!(
            "it is already riding live train PR #{train}; a PR rides one train at a time"
        ));
    }
    if let Some((train, _)) = leased_trains.iter().find(|(_, m)| rides(m)) {
        return Some(format!(
            "it is already riding train PR #{train}, whose merge lease is still held; \
             a PR rides one train at a time"
        ));
    }
    None
}

/// A missing listing retains a rider; confirmed terminal forge evidence can
/// repair a stale ride even when legacy trains have no ownership record.
// trace:STORY-2325 | ai:codex
fn ownership_rider_refusal(
    root: &Path,
    pr: u64,
    dry_run: bool,
    forge: &dyn crate::forge::Forge,
) -> Result<Option<String>> {
    ownership_rider_refusal_with(root, pr, dry_run, train_closed(root, forge))
}

/// Whether the forge confirms a train PR closed or merged.
fn train_closed<'a>(
    root: &'a Path,
    forge: &'a dyn crate::forge::Forge,
) -> impl FnOnce(u64) -> bool + 'a {
    move |train| {
        let terminal = |m: &crate::forge::ChangeMetadata| {
            matches!(
                m.state,
                crate::forge::ChangeState::Closed | crate::forge::ChangeState::Merged
            )
        };
        matches!(crate::forge_confirmation::metadata_for(root, forge, train,
            &mut crate::network_retry::NoopSink, terminal),
            crate::forge_observed::Observed::Known(m) if terminal(&m))
    }
}

type Riders = [(u64, Option<Vec<(u64, String)>>)];

/// The member predicate a train pass applies, and the auto-train pre-scan
/// with it (read-only), so the two cannot disagree: a PR already riding a
/// train refuses, then the member gate (under the advisor loop it also
/// applies the automatic approval rule), then a culprit hold.
// trace:TASK-3917 | ai:claude
fn admit_member(
    checks: &mut dyn MemberChecks,
    main_worktree: &Path,
    base: &str,
    pr: u64,
    opts: &TrainOptions<'_>,
    (open, leased): (&Riders, &Riders),
    closed: impl FnOnce(u64) -> bool,
) -> Result<std::result::Result<Member, MemberGateError>> {
    let rider = ownership_rider_refusal_with(main_worktree, pr, opts.dry_run, closed)?
        .or_else(|| train_rider_refusal(pr, open, leased));
    if let Some(reason) = rider {
        return Ok(Err(MemberGateError::Refused(reason)));
    }
    let member = match typed_gate_member_with(checks, base, pr) {
        Ok(member) => member,
        Err(error) => return Ok(Err(error)),
    };
    // trace:BUG-2767 | ai:claude
    Ok(match culprit_admission(main_worktree, opts, &member)? {
        Some(reason) => Err(MemberGateError::Refused(reason)),
        None => Ok(member),
    })
}

// trace:BUG-2537 | ai:codex
fn ownership_rider_refusal_with(
    root: &Path,
    pr: u64,
    dry_run: bool,
    closed: impl FnOnce(u64) -> bool,
) -> Result<Option<String>> {
    let key = crate::ownership::WorkKey::Change {
        change: crate::ownership::dual::change(pr),
    };
    let Some(record) = crate::ownership::reader::load(root, &key)? else {
        return Ok(None);
    };
    let crate::ownership::Phase::Training { train } = record.phase else {
        return Ok(None);
    };
    let train_key = crate::ownership::WorkKey::Train {
        train: train.clone(),
    };
    if crate::ownership::reader::ended(root, &train_key)?.is_some() {
        return Ok(None);
    }
    if closed(train.n) {
        if !dry_run {
            crate::ownership::dual::train_retired(
                root,
                train.n,
                &[pr],
                &format!("train #{} closed", train.n),
            )?;
        }
        return Ok(None);
    }
    Ok(Some(format!(
        "it is already riding train PR #{}; its ownership is live or unknown",
        train.n
    )))
}

/// The train PR body line naming the process that opened the train:
/// `aida-train-owner: host=<host> pid=<pid> start=<kernel start identity>
/// pidns=<pid namespace inode> boot=<boot id>`. A later train reads it to
/// tell a live train from one whose process died.
// trace:BUG-2412 | ai:claude
#[cfg(test)]
pub(crate) const OWNER_LINE: &str = "aida-train-owner:";

/// The process that opened a train PR, as its body records it.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrainOwner {
    pub host: String,
    pub pid: u32,
    /// Kernel start identity, so a recycled pid reads dead. `None` when the
    /// platform could not report one.
    pub start: Option<String>,
    /// PID namespace inode the pid was recorded in: a pid only means
    /// something in its own namespace (each sandboxed Bash call gets a fresh
    /// one). `None` when the platform could not report one.
    pub pid_ns: Option<String>,
    /// Boot id at record time: a pid from an earlier boot means nothing now.
    pub boot: Option<String>,
}

/// The owner line for this process.
// trace:BUG-2412 | ai:claude
#[cfg(test)]
pub(crate) fn owner_line_for_self() -> String {
    let pid = std::process::id();
    owner_line(&TrainOwner {
        host: crate::coordination::hostname(),
        pid,
        start: aida_core::liveness::process_start_identity(pid),
        pid_ns: aida_core::local_pid_ns(),
        boot: aida_core::local_boot_id(),
    })
}

/// The owner line for `owner`.
// trace:BUG-2412 | ai:claude
#[cfg(test)]
pub(crate) fn owner_line(owner: &TrainOwner) -> String {
    format!(
        "{OWNER_LINE} host={} pid={} start={} pidns={} boot={}",
        owner.host,
        owner.pid,
        owner.start.as_deref().unwrap_or_default(),
        owner.pid_ns.as_deref().unwrap_or_default(),
        owner.boot.as_deref().unwrap_or_default(),
    )
}

/// The owner a train PR body records, or `None` when it has no well-formed
/// owner line (a train opened before BUG-2412, or a hand-edited body).
// trace:BUG-2412 | ai:claude
#[cfg(test)]
pub(crate) fn parse_owner_line(body: &str) -> Option<TrainOwner> {
    let rest = body
        .lines()
        .find_map(|l| l.trim_start().strip_prefix(OWNER_LINE))?;
    let (mut host, mut pid, mut start, mut pid_ns, mut boot) = (None, None, None, None, None);
    let present = |v: &str| Some(v.to_string()).filter(|v| !v.is_empty());
    for field in rest.split_whitespace() {
        match field.split_once('=')? {
            ("host", v) if !v.is_empty() => host = Some(v.to_string()),
            ("pid", v) => pid = v.parse::<u32>().ok().filter(|p| *p != 0),
            ("start", v) => start = present(v),
            ("pidns", v) => pid_ns = present(v),
            ("boot", v) => boot = present(v),
            _ => {}
        }
    }
    Some(TrainOwner {
        host: host?,
        pid: pid?,
        start,
        pid_ns,
        boot,
    })
}

/// BUG-2412: whether an open train PR is abandoned — its body names an owner
/// this process can see (same host, same boot, same PID namespace) whose
/// process is gone or whose pid now belongs to another process. Any owner
/// whose liveness cannot be read here is never judged abandoned and keeps
/// blocking its riders: no owner line, another host, a missing or different
/// boot id, or a missing, foreign or unresolvable PID namespace (a pid probed
/// across namespaces names an unrelated process, or none).
// trace:BUG-2412 | ai:claude
#[cfg(test)]
pub(crate) fn train_abandoned(
    body: &str,
    our_host: &str,
    alive: impl Fn(u32, Option<&str>) -> bool,
) -> Option<TrainOwner> {
    let owner = parse_owner_line(body)?;
    if owner.host != our_host || owner.pid_ns.is_none() || owner.boot.is_none() {
        return None;
    }
    // Reuse the cache lock's same-boot / same-namespace test: a recorded
    // identity that differs from ours, or ours unresolvable, hides the pid.
    let pid = aida_core::CacheLockInfo {
        pid: owner.pid,
        boot_id: owner.boot.clone(),
        pid_ns: owner.pid_ns.clone(),
        ..Default::default()
    }
    .visible_pid()?;
    (!alive(pid, owner.start.as_deref())).then_some(owner)
}

/// The live trains a second train must not double-carry: every open
/// `train/*` PR with its parsed members line, and every train PR named by a
/// live train merge-lease and not already open (its PR can close mid-land
/// while the lease is still held, so its members are read by number). A
/// closed train PR with no live lease, or a lease whose holder is dead or
/// TTL-expired, is stale and appears in neither list. BUG-2412: an open train
/// PR whose recorded owner is dead ([`train_abandoned`]) is not live either;
/// it is returned in the third list for the caller to close — unless a live
/// train merge-lease still names it, in which case it stays open and blocking.
// trace:BUG-2220 trace:BUG-2412 | ai:claude
#[allow(clippy::type_complexity)]
fn live_trains(
    main_worktree: &Path,
) -> Result<(
    Vec<(u64, Option<Vec<(u64, String)>>)>,
    Vec<(u64, Option<Vec<(u64, String)>>)>,
    Vec<(u64, String, crate::ownership::Ownership)>,
)> {
    #[derive(serde::Deserialize)]
    struct Row {
        number: u64,
        #[serde(rename = "headRefName")]
        head_ref: String,
        body: String,
    }
    let raw = gh_stdout(
        main_worktree,
        &[
            "pr",
            "list",
            "--state",
            "open",
            // High enough that a busy repo's open PRs never hide a live
            // train from the rider gate (PR-2900 round 1).
            "--limit",
            "1000",
            "--json",
            "number,headRefName,body",
        ],
    )?;
    let rows: Vec<Row> = serde_json::from_str(&raw).context("could not parse `gh pr list` JSON")?;
    let leases: Vec<crate::merge_lock::Holder> = crate::merge_lock::live_status(main_worktree)
        .into_iter()
        .map(|(_, holder)| holder)
        .filter(|holder| holder.note == TRAIN_LEASE_NOTE && holder.pr.is_some())
        .collect();
    let mut open: Vec<(u64, Option<Vec<(u64, String)>>)> = Vec::new();
    let mut abandoned: Vec<(u64, String, crate::ownership::Ownership)> = Vec::new();
    for r in rows
        .into_iter()
        .filter(|r| r.head_ref.starts_with(BRANCH_PREFIX))
    {
        let key = crate::ownership::WorkKey::Train {
            train: crate::ownership::dual::change(r.number),
        };
        let record = crate::ownership::reader::load(main_worktree, &key).unwrap_or_else(|error| {
            // Unreadable evidence retains this train; other trains remain observable.
            // trace:STORY-2325 | ai:codex
            eprintln!("ownership: retaining train PR-{}: {error:#}", r.number);
            None
        });
        let ended = record.as_ref().is_some_and(|rec| {
            matches!(rec.phase, crate::ownership::Phase::Closed { .. })
                || matches!(
                    crate::ownership::reader::owner(rec),
                    crate::ownership::OwnerVerdict::Dead { .. }
                )
        });
        if ended && !leases.iter().any(|h| h.pr == Some(r.number)) {
            abandoned.push((r.number, r.head_ref, record.unwrap()));
        } else {
            open.push((r.number, parse_members_line(&r.body)));
        }
    }
    let mut leased: Vec<(u64, Option<Vec<(u64, String)>>)> = Vec::new();
    for holder in leases {
        let Some(train) = holder.pr else { continue };
        if open.iter().any(|(n, _)| *n == train) || leased.iter().any(|(n, _)| *n == train) {
            continue;
        }
        // An unreadable body names nobody (the rider gate fails open, as for
        // a malformed members line), but say so rather than pass silently.
        // trace:TASK-1865 | ai:claude
        let body = gh_stdout(
            main_worktree,
            &[
                "pr",
                "view",
                &train.to_string(),
                "--json",
                "body",
                "--jq",
                ".body",
            ],
        )
        .unwrap_or_else(|e| {
            eprintln!(
                "  warning: could not read leased train PR #{train}'s members; \
                 not checking whether this PR already rides it: {e:#}"
            );
            String::new()
        });
        leased.push((train, parse_members_line(&body)));
    }
    Ok((open, leased, abandoned))
}

/// Why an abandoned train PR is closed, as its closing comment says.
// trace:BUG-2412 | ai:claude
#[cfg(test)]
pub(crate) fn abandoned_train_note(owner: &TrainOwner) -> String {
    format!(
        "Closed by a later `aida pr train`: the train that opened this PR (pid {} on {}) \
         is no longer running, so the PR is abandoned. Its members ride the next train.",
        owner.pid, owner.host
    )
}

/// Close abandoned train PR `train` and delete its branch; a dry run only
/// says it would. Unconfirmed cleanup stops admission: the abandoned PR
/// must not be treated as retired while it may still carry these members.
// trace:BUG-2412 | ai:claude
fn close_abandoned_train(
    main_worktree: &Path,
    train: u64,
    branch: &str,
    owner: &crate::ownership::Ownership,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        println!("{}", train_progress(format_args!("train PR #{train} is abandoned (ownership generation {} ended); a real run closes it",
            owner.generation
        )));
        return Ok(());
    }
    // trace:STORY-2401 | ai:codex — a listing is not cleanup authority.
    let forge = crate::forge::forge_for(main_worktree);
    let observed = crate::forge_confirmation::metadata_for(
        main_worktree,
        forge.as_ref(),
        train,
        &mut crate::network_retry::NoopSink,
        |m| m.state == crate::forge::ChangeState::Open,
    );
    if !matches!(observed, crate::forge_observed::Observed::Known(ref m)
        if m.state == crate::forge::ChangeState::Open && m.head_ref == branch)
    {
        anyhow::bail!("train PR #{train} cleanup unconfirmed; PR, branch and members retained; inspect before retrying");
    }
    // Re-read the authoritative generation immediately before cleanup. Forge
    // body edits supply no process evidence. Unknown observations retain it.
    // trace:STORY-2325 | ai:codex
    let current = crate::ownership::reader::load(main_worktree, &owner.key)?;
    if current.as_ref() != Some(owner)
        || crate::ownership::reader::ended(main_worktree, &owner.key)?.is_none()
    {
        anyhow::bail!(
            "train PR #{train} owner changed or is unconfirmed; cleanup and new admission deferred"
        );
    }
    let note = "Closed by a later `aida pr train`: its ownership record proves the train ended. Its members ride the next train.";
    match gh_stdout(
        main_worktree,
        &["pr", "close", &train.to_string(), "--comment", &note],
    ) {
        Ok(_) => println!(
            "  closed abandoned train PR #{train} (ownership generation {} ended)",
            owner.generation
        ),
        Err(e) => {
            return Err(e.context(format!(
                "abandoned train PR #{train} closure is unconfirmed; branch and members retained"
            )));
        }
    }
    // A close command alone is not terminal evidence for releasing riders.
    // trace:BUG-2537 | ai:codex
    let closed = crate::forge_confirmation::metadata_for(
        main_worktree,
        forge.as_ref(),
        train,
        &mut crate::network_retry::NoopSink,
        |_| true,
    );
    anyhow::ensure!(
        matches!(closed, crate::forge_observed::Observed::Known(ref m)
        if m.state == crate::forge::ChangeState::Closed && m.head_ref == branch),
        "abandoned train closure unconfirmed; ownership retained"
    );
    crate::ownership::dual::train_retired(main_worktree, train, &[], "abandoned train closed")?;
    let _ = origin_git(
        main_worktree,
        &["push", "--quiet", "origin", "--delete", branch],
    );
    Ok(())
}

/// The member gate, live.
// trace:STORY-1690 | ai:claude
pub(crate) fn gate_member(
    project_root: &Path,
    main_worktree: &Path,
    forge: &dyn crate::forge::Forge,
    base: &str,
    pr: u64,
    named: bool,
) -> std::result::Result<Member, String> {
    gate_member_with(
        &mut LiveChecks {
            project_root,
            main_worktree,
            forge,
            base,
            named,
            read_only: false,
            actor_probe: None,
            request_full: false,
            dry_run: false,
            released_member: None,
        },
        base,
        pr,
    )
}

/// The squash body ship would write: the commit messages (identity-sanitized
/// when the project allowlists emails), carrying every constituent trailer
/// for admission and merge policy, or the PR's non-completing marker.
// trace:BUG-2635 | ai:codex
pub(crate) fn member_body(
    project_root: &Path,
    base: &str,
    head: &str,
    pr_body: &str,
) -> std::result::Result<String, String> {
    let allowlist =
        crate::identity_gate::read_allowed_emails(project_root).map_err(|e| format!("{e:#}"))?;
    let body = match crate::identity_gate::squash_coauthor_body_override(
        project_root,
        base,
        head,
        &allowlist,
    )
    .map_err(|e| format!("{e:#}"))?
    {
        Some((body, _)) => body,
        None => crate::identity_gate::squash_commit_messages_body(project_root, base, head)
            .map_err(|e| format!("{e:#}"))?,
    };
    Ok(
        if crate::pr_ship::pr_body_declares_non_completing(pr_body) {
            crate::pr_cmd::non_completing_squash_body(&body)
        } else {
            body
        },
    )
}

/// The train PR's body: what it is, its cars, and the members line the
/// merge-hold gate reads.
// trace:STORY-1690 | ai:claude
pub(crate) fn train_pr_body(train: &Built) -> String {
    let mut s = format!(
        "Merge train built by `aida pr train`: `{}` plus one squash commit per member PR. \
         Each commit's patch-id equals its member's approved diff. Do not merge this PR by \
         hand: `aida pr train` rebase-merges it, pinned to this head, once CI is green and \
         main has not moved.\n\n| PR | approved head | commit | patch-id |\n|---|---|---|---|\n",
        short(&train.base)
    );
    for c in &train.cars {
        s.push_str(&format!(
            "| #{} | {} | {} | {} |\n",
            c.member.pr,
            short(&c.member.head),
            short(&c.commit),
            short(&c.patch_id)
        ));
    }
    s.push('\n');
    // trace:TASK-3913 | ai:claude
    for d in train
        .dropped
        .iter()
        .filter(|d| d.reason.starts_with(SUPERSEDED))
    {
        s.push_str(&format!("Not in this train: #{} {}\n\n", d.pr, d.reason));
    }
    if let Some(regen) = &train.regen {
        s.push_str(&crate::gate::train_generated::pr_body_block(regen));
        s.push('\n');
    }
    if let Some(why) = &train.regen_refused {
        // A code span: generator output never renders as markup or a mention.
        let why = why.replace('`', "'");
        s.push_str(&format!("aida-train-regeneration-refused: `{why}`\n\n"));
    }
    s.push_str(&members_line(&train.cars));
    s.push('\n');
    s
}

/// BUG-2433: marks a train merge error raised by (or after) an issued forge
/// merge call, the only kind that can hide a merge that took effect. Errors
/// without it (pre-merge refusals) are never re-read.
// trace:BUG-2433 | ai:claude
#[derive(Debug)]
pub(crate) struct ForgeMergeCallFailed;

impl std::fmt::Display for ForgeMergeCallFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the forge merge call failed")
    }
}

/// BUG-2433: did this merge error come from an issued forge merge call?
// trace:BUG-2433 | ai:claude
pub(crate) fn is_forge_merge_call_error(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ForgeMergeCallFailed>().is_some()
}

/// BUG-2433: what the re-reads after a failed merge call prove.
// trace:BUG-2433 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MergeErrorVerdict {
    /// The train landed at its tested tip: the forge says merged there, or
    /// the forge never answered and main carries the tip's tree.
    Landed,
    /// Confirmed not landed: ordinary cleanup is permitted.
    #[default]
    NotLanded,
    /// The forge still reports the PR open, yet main carries the tip's
    /// tree. Fail closed: not landed; the advisor reconciles it.
    OpenButOnMain,
    /// The forge or Git evidence cannot confirm a negative. Preserve the train.
    Unconfirmed,
}

/// BUG-2433: what a train PR's (state, head) says after its merge call
/// errored. `Some(true)` = merged at the pinned `tip`; `Some(false)` = it
/// will not land (closed, or merged at another head); `None` = not yet
/// known (still open, or unreadable), so read again.
// trace:BUG-2433 | ai:claude
pub(crate) fn merged_at_tip(
    meta: Option<(&crate::forge::ChangeState, &str)>,
    tip: &str,
) -> Option<bool> {
    match meta? {
        (crate::forge::ChangeState::Merged, head) => Some(head == tip),
        (crate::forge::ChangeState::Closed, _) => Some(false),
        (crate::forge::ChangeState::Open, _) => None,
    }
}

/// BUG-2433: main carries the train's tested tree: it moved off the tested
/// base, and its tree equals the tip's (a rebase merge rewrites the commits
/// but lands the tested tree). An unreadable tree proves nothing.
// trace:BUG-2433 | ai:claude
pub(crate) fn main_carries_tip(
    main: &str,
    base: &str,
    main_tree: Option<&str>,
    tip_tree: Option<&str>,
) -> bool {
    main != base && main_tree.is_some() && main_tree == tip_tree
}

/// BUG-2433: judge a failed merge call from up to `reads` forge reads
/// (`read(attempt)`; `None` = unreadable or transient) and, only when the
/// forge gave no definite answer, main's tree (`on_main`). A definite forge
/// answer (merged or closed) wins. Fail closed: main's tree counts as proof
/// only when EVERY read was unreadable. A forge that answered open is never
/// overridden by main; open-but-on-main is a contradiction, not a landing.
// trace:BUG-2433 | ai:claude
pub(crate) fn judge_merge_error(
    reads: u32,
    tip: &str,
    mut read: impl FnMut(u32) -> Option<(crate::forge::ChangeState, String)>,
    on_main: impl FnOnce() -> bool,
) -> MergeErrorVerdict {
    let mut forge_answered_open = false;
    for attempt in 0..reads {
        let meta = read(attempt);
        match merged_at_tip(meta.as_ref().map(|(s, h)| (s, h.as_str())), tip) {
            Some(true) => return MergeErrorVerdict::Landed,
            Some(false) => return MergeErrorVerdict::NotLanded,
            None => forge_answered_open |= meta.is_some(),
        }
    }
    match (forge_answered_open, on_main()) {
        (false, true) => MergeErrorVerdict::Landed,
        (true, true) => MergeErrorVerdict::OpenButOnMain,
        (_, false) => MergeErrorVerdict::NotLanded,
    }
}

// trace:BUG-2834 | ai:codex
#[derive(Debug)]
struct ObsoleteTrain(Vec<Ejected>);
impl std::fmt::Display for ObsoleteTrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("train composition changed before opening")
    }
}

/// The side effects the live train needs, so [`ForgeRails`]' test and land
/// logic is testable against a fake forge.
// trace:STORY-1690 | ai:claude
pub(crate) trait TrainForge {
    fn member_state(&self, _pr: u64) -> Result<ChangeState> {
        anyhow::bail!("member state unavailable")
    }
    fn closed_riders(&self, train: &Built) -> Result<Vec<Ejected>> {
        let mut dropped = Vec::new();
        for car in &train.cars {
            let pr = car.member.pr;
            let reason = match self.member_state(pr).map_err(|error| {
                TrainCiUnavailable(format!(
                    "train PR creation deferred: member #{pr}: {error:#}"
                ))
            })? {
                ChangeState::Open => continue,
                ChangeState::Merged => "already merged".into(),
                ChangeState::Closed => "already closed".into(),
            };
            println!("  #{pr}: {reason}; omitting from train");
            dropped.push(Ejected { pr, reason });
        }
        Ok(dropped)
    }
    /// Fetch the base and return its tip.
    fn fetch_main(&mut self) -> Result<String>;
    /// Take the base's merge lease for train PR `train_pr`; it is held until
    /// the guard drops. `Err` says who holds it.
    fn lease(&mut self, train_pr: u64) -> std::result::Result<Box<dyn std::any::Any>, String>;
    /// Build a train on `base` in the main clone's object store.
    fn build(&mut self, base: &str, members: &[Member]) -> Result<Built>;
    /// The member gate for `pr`, live.
    fn gate(&mut self, pr: u64) -> std::result::Result<Member, String>;
    // trace:STORY-2401 | ai:codex
    fn observe_gate(
        &mut self,
        pr: u64,
    ) -> crate::forge_observed::Observed<std::result::Result<Member, String>> {
        crate::forge_observed::Observed::Known(self.gate(pr))
    }
    fn confirmation_backoff(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    // trace:STORY-2401 | ai:codex
    fn confirm_member_head(&mut self, _pr: u64, _head: &str) -> bool {
        false
    }
    /// `pr`'s live head from a confirmed read; `None` when unknown.
    // trace:TASK-3913 | ai:claude
    fn member_head(&mut self, _pr: u64) -> Option<String> {
        None
    }
    /// The reads of the train-CI trial record; the train never sees their answer.
    // trace:STORY-3607 | ai:claude
    fn trial_api(&self) -> check::TrialApi {
        Box::new(|_, _| anyhow::bail!("no forge reads for the train-CI trial"))
    }
    /// Push `train`'s tip to `branch` and open its train PR.
    fn open(&mut self, train: &Built, branch: &str) -> Result<crate::forge::ChangeRef>;
    /// BUG-2214: `train` lets the live wait tolerate a merge-hold-gate blocker
    /// that is fully explained by admitted held members the mandate covers.
    fn wait_ci(&mut self, change: &crate::forge::ChangeRef, train: &Built) -> Result<CiVerdict>;
    // trace:STORY-2401 | ai:codex
    fn confirm_ci_refusal(&mut self, _change: &crate::forge::ChangeRef, _train: &Built) -> bool {
        false
    }
    /// One bounded CI recheck, not a second full CI wait.
    // trace:STORY-2401 | ai:codex
    fn observe_ci(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
    ) -> crate::forge_observed::Observed<CiVerdict> {
        crate::forge_observed::Observed::from_result(self.wait_ci(change, train))
    }
    /// BUG-2214: release `member`'s merge-hold under its mandate cover,
    /// through ship's own release sequence, returning the cleared record for
    /// a re-arm. The default fails closed: a runner that cannot release
    /// ejects the member.
    // trace:BUG-2214 | ai:claude
    fn release_hold(
        &mut self,
        member: &Member,
    ) -> std::result::Result<crate::gate::merge_hold_core::MergeHoldRecord, String> {
        Err(format!(
            "PR-{}: this train runner cannot release a merge-hold",
            member.pr
        ))
    }
    /// BUG-2214: put `record`'s hold back after a failure between its release
    /// and the merge; the returned text describes the outcome for the
    /// ejection reason.
    // trace:BUG-2214 | ai:claude
    fn rearm_hold(&mut self, record: &crate::gate::merge_hold_core::MergeHoldRecord) -> String {
        format!(
            " PR-{}'s released hold was NOT re-armed (this runner cannot); a human must re-place it.",
            record.pr
        )
    }
    /// BUG-2214: after member releases, re-run the train PR's merge-hold-gate
    /// (a body edit re-runs it) and wait for green, re-checking that every
    /// mandate in `covers` is still active. The default fails closed.
    // trace:BUG-2214 | ai:claude
    fn hold_gate_green_after_release(
        &mut self,
        _change: &crate::forge::ChangeRef,
        _covers: &[String],
    ) -> Result<bool> {
        Ok(false)
    }
    /// Close a train PR that will not merge, and delete its branch.
    fn retire(&mut self, change: &crate::forge::ChangeRef, why: &str);
    // Checked variants retain compatibility with injected ports. Production
    // refuses to advance a journal after an unsuccessful mutation.
    // trace:STORY-2401 | ai:codex
    // `members_merged`: every rider already landed, so the first read takes an
    // OPEN train without the Git comparison. trace:BUG-2847 | ai:claude
    fn retire_checked(
        &mut self,
        change: &crate::forge::ChangeRef,
        _train: &Built,
        why: &str,
        _members_merged: bool,
    ) -> Result<()> {
        self.retire(change, why);
        Ok(())
    }
    fn recover_change(
        &mut self,
        _entry: &journal::Entry,
        _members_merged: bool,
    ) -> Result<(crate::forge::ChangeRef, crate::forge::ChangeState)> {
        anyhow::bail!("this train port cannot recover a journal")
    }
    fn member_landed_checked(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        car: &Car,
        sha: Option<&str>,
    ) -> Result<()> {
        self.member_landed(change, train, car, sha);
        Ok(())
    }
    /// No destructive cleanup on a single negative or an unavailable read.
    // trace:STORY-2401 | ai:codex
    fn confirm_not_landed(
        &mut self,
        _change: &crate::forge::ChangeRef,
        _train: &Built,
    ) -> crate::forge_observed::Confirmed {
        crate::forge_observed::Confirmed::Unconfirmed
    }
    /// Rebase-merge the train PR, pinned to `tip`.
    fn merge(&mut self, change: &crate::forge::ChangeRef, tip: &str) -> Result<()>;
    // trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:codex
    fn merge_verified(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        _lease: &dyn std::any::Any,
    ) -> Result<()> {
        self.merge(change, &train.tip)
    }
    /// BUG-2433: the forge merge call errored; did the forge merge `change`
    /// at `train`'s tested tip anyway? A transient API error can arrive after
    /// the merge took effect. `NotLanded` (the default) when it cannot tell,
    /// so an unproven merge still stops the run.
    // trace:BUG-2433 | ai:claude
    fn merged_despite_error(
        &mut self,
        _change: &crate::forge::ChangeRef,
        _train: &Built,
    ) -> MergeErrorVerdict {
        MergeErrorVerdict::NotLanded
    }

    /// The commits main received for `cars` between `base` and `main`.
    fn landed(&mut self, base: &str, main: &str, cars: &[Car]) -> Vec<Option<String>>;
    /// The first parent of `commit`.
    fn parent(&mut self, commit: &str) -> Option<String>;
    /// Close a landed member with a pointer and record its bookkeeping.
    fn member_landed(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        car: &Car,
        sha: Option<&str>,
    );
    fn comment(&mut self, pr: u64, note: &str);
    /// STORY-1917 Q2: why a dispatch-originated run lost its authority, once
    /// any port's check failed. The String-returning ports cannot carry the
    /// typed error, so the rails ask here instead of parsing reasons.
    // trace:STORY-1917 trace:TASK-2344 | ai:claude
    fn dispatch_abort(&self) -> Option<&str> {
        None
    }
}

/// [`TrainForge`] through the project's forge and main clone.
// trace:STORY-1690 | ai:claude
pub(crate) struct LiveTrainForge<'a> {
    pub project_root: PathBuf,
    pub main_worktree: PathBuf,
    pub base: String,
    pub forge: &'a dyn crate::forge::Forge,
    /// Members were named on the command line (not `--all-ready`).
    pub named: bool,
    pub dispatch_ctx: Option<&'a crate::gate::dispatch_auth::DispatchExecutionContext>,
    /// The first failed dispatch authority check of this run.
    pub dispatch_abort: Option<String>,
}

impl LiveTrainForge<'_> {
    // A journal persists intent, never a previous terminal's consent: consent
    // comes only from the current invocation. Recovery resumes only a journal
    // whose member set is exactly the PRs explicitly named now (BUG-2547), so
    // current TTY authority over that exact, named set consents for its
    // recovered supervised members without a mandate. An `--all-ready` sweep
    // and a non-TTY recovery never consent (a supervised member then needs a
    // mandate cover), and a PR named for a different train never resumes it.
    // trace:STORY-2401 | ai:codex
    // trace:BUG-2556 | ai:claude
    fn for_recovery(mut self, opts: &TrainOptions) -> Self {
        self.named = prs_named_on_command_line(opts);
        self
    }

    /// Re-check the dispatch request's authority (a no-op for an ordinary
    /// train), remembering the first failure for [`TrainForge::dispatch_abort`].
    // trace:STORY-1917 trace:TASK-2344 | ai:claude
    pub(crate) fn dispatch_check(&mut self) -> Result<()> {
        crate::gate::dispatch_auth::checkpoint(self.dispatch_ctx, "pr train").inspect_err(|e| {
            if self.dispatch_abort.is_none() {
                self.dispatch_abort = Some(format!("{e:#}"));
            }
        })
    }

    // trace:BUG-2401 | ai:codex
    fn train_ci_snapshot(
        &mut self,
        change: &crate::forge::ChangeRef,
        tip: &str,
        cars: &[Car],
    ) -> Result<TrainCiReadiness> {
        self.train_ci_snapshot_at(change, tip, cars, None, None)
    }

    /// The base's fresh required-check policy (protection + effective rules).
    // trace:BUG-2401 | ai:claude
    fn train_policy(&self, base: &str) -> Result<Vec<String>> {
        crate::status_prs::train_required_status_checks(base, |endpoint| {
            train_policy_read(&self.project_root, endpoint)
        })
    }

    /// The GitHub CI wait over injected clock/sleep ports. Policy is read once
    /// per wait, on the first poll that can read it; the merge step's final
    /// recheck reads it fresh under the lease.
    // trace:BUG-2401 trace:BUG-2939 | ai:claude
    fn wait_github_ci(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        elapsed: impl FnMut() -> u64,
        sleep: impl FnMut(u64),
    ) -> Result<CiVerdict> {
        let settle_limit = crate::ci_idle_timeout::ci_absolute_ceiling_secs(&self.project_root);
        let mut policy: Option<Vec<String>> = None;
        // trace:STORY-3607 | ai:codex
        let root = self.main_worktree.clone();
        use check::train_ci_display as display;
        let read = || display::skip_identical(&root, train, change, Box::new(train_policy_read));
        let mut reuse = read();
        let mut omitted = false;
        let snapshot = || {
            if policy.is_none() {
                // A revoked authority ends the wait during a policy outage too.
                self.dispatch_check()?;
                policy = Some(self.train_policy(&change.base).map_err(|e| {
                    if !e.is::<TrainCiUnavailable>() && train_read_is_transient(&e) {
                        TrainCiReadError(e).into()
                    } else {
                        e
                    }
                })?);
            }
            let (tip, cars, policy) = (&*train.tip, &train.cars[..], policy.as_deref());
            let mut snapshot = |omitted: Option<&mut bool>| {
                self.train_ci_snapshot_at(change, tip, cars, policy, omitted)
            };
            omitted = false;
            let state = snapshot(matches!(reuse, Some(Ok(_))).then_some(&mut omitted))?;
            if omitted {
                // The rows are read again after the proof, so a job that failed
                // meanwhile still counts.
                omitted = false;
                let fresh = display::refresh(&mut reuse, read);
                return snapshot(fresh.then_some(&mut omitted));
            }
            Ok(state)
        };
        let verdict = wait_train_ci(change.id, settle_limit, snapshot, elapsed, sleep)?;
        if let (true, CiVerdict::Green, Some(Ok(proof))) = (omitted, &verdict, reuse) {
            println!(
                "train PR #{} does not wait for CI: run {} attempt {} tested {}",
                change.id,
                proof["run_id"],
                proof["attempt"],
                proof["tested_merge"].as_str().unwrap_or_default()
            );
            return Ok(CiVerdict::Skipped);
        }
        Ok(verdict)
    }

    /// A snapshot judged against `policy` when given (the CI wait reads the
    /// policy once, not on every poll), else against a fresh policy read.
    // trace:BUG-2401 | ai:claude
    fn train_ci_snapshot_at(
        &mut self,
        change: &crate::forge::ChangeRef,
        tip: &str,
        cars: &[Car],
        policy: Option<&[String]>,
        omitted: Option<&mut bool>,
    ) -> Result<TrainCiReadiness> {
        let root = self.project_root.clone();
        let kind = self.forge.kind();
        self.train_ci_snapshot_with(change, tip, cars, policy, omitted, |pr| {
            journal::before("read member labels").map_err(|e| e.to_string())?;
            crate::merge_hold::fetch_pinned_change(&root, kind, pr).map_err(|e| e.to_string())
        })
    }

    /// [`Self::train_ci_snapshot`] with the live member-label read injected
    /// (tests stand in a pinned label read; production passes the forge's).
    // trace:BUG-2401 | ai:claude
    fn train_ci_snapshot_with(
        &mut self,
        change: &crate::forge::ChangeRef,
        tip: &str,
        cars: &[Car],
        policy: Option<&[String]>,
        omitted: Option<&mut bool>,
        labels: impl FnMut(u64) -> std::result::Result<Option<crate::merge_hold::PinnedChange>, String>,
    ) -> Result<TrainCiReadiness> {
        self.dispatch_check()?;
        // Bracket the policy/row reads: rows from a different head or base
        // cannot promote the built train, including after hold release.
        let assert_head = || -> Result<()> {
            journal::before("read train head")?;
            let body = gh_stdout(
                &self.project_root,
                &[
                    "pr",
                    "view",
                    &change.id.to_string(),
                    "--json",
                    "headRefOid,baseRefName,state",
                ],
            )
            // A failed read is transient; a changed head/base/state is not.
            // trace:BUG-2423 | ai:claude
            .map_err(TrainCiReadError)?;
            let value: serde_json::Value =
                serde_json::from_str(&body).map_err(|e| TrainCiReadError(e.into()))?;
            anyhow::ensure!(
                value["headRefOid"].as_str() == Some(tip)
                    && value["baseRefName"].as_str() == Some(change.base.as_str())
                    && value["state"] == "OPEN",
                "train PR #{} head/base/state changed during CI readiness",
                change.id
            );
            Ok(())
        };
        assert_head()?;
        let fresh;
        let required = match policy {
            Some(policy) => policy,
            None => {
                fresh = self.train_policy(&change.base)?;
                fresh.as_slice()
            }
        };
        // trace:BUG-2423 | ai:codex
        journal::before("read CI rows")?;
        let mut rows = self.forge.check_rows(change).map_err(TrainCiReadError)?;
        let selection = train_runs_at(&self.project_root, tip, change)?;
        apply_train_selection(&mut rows, &selection).map_err(TrainCiReadError)?;
        if rows.is_empty() {
            assert_head()?;
            self.dispatch_check()?;
            return Ok(TrainCiReadiness::Unregistered);
        }
        let cfg = crate::ci_gate::read_ci_gate_config(&self.project_root);
        // Only the existing, live member-label proof may tolerate a hold. The
        // hold gate becomes pending seconds after the train opens, while lanes still
        // run: admission is decided from the members' live labels alone, and
        // readiness still waits for every other row to settle green before
        // Green (BUG-2214's tolerance, decided once the others settle).
        // trace:BUG-2401 | ai:claude
        let admitted = hold_release_admitted(&rows, cars, labels);
        if let Some(omitted) = omitted {
            *omitted = leave_train_ci_running(&mut rows, &selection, required)?;
        }
        let mut state = train_ci_readiness(&rows, required, &cfg, admitted, |row| {
            read_train_infrastructure_failure(&self.project_root, tip, row)
        })?;
        describe_train_ci_refusal(&mut state, &rows, required, &cfg, admitted, &selection);
        // Detail is informational and cannot replace the pinned readiness proof.
        // trace:TASK-3782 | ai:codex
        if matches!(
            state,
            TrainCiReadiness::Pending(_) | TrainCiReadiness::Missing(_)
        ) {
            for detail in train_ci_wait_details(&rows) {
                println!(
                    "{}",
                    train_progress(format_args!("train PR #{} CI waiting: {detail}", change.id))
                );
            }
        }
        assert_head()?;
        self.dispatch_check()?;
        if state == TrainCiReadiness::Green {
            let completed = selection
                .selected
                .iter()
                .flat_map(|run| &run.jobs)
                .filter(|job| {
                    job["name"]
                        .as_str()
                        .is_some_and(|n| crate::ci_gate::check_name_eq(n, TRAIN_CI_AGGREGATE))
                        && job["conclusion"] == "success"
                })
                .filter_map(|job| {
                    job["completed_at"]
                        .as_str()?
                        .parse::<chrono::DateTime<chrono::Utc>>()
                        .ok()
                })
                .max();
            timing::BUILD_END.set(completed);
        }
        Ok(state)
    }

    fn record_member_landed(&self, change: &crate::forge::ChangeRef, car: &Car, sha: Option<&str>) {
        if let Some(cover) = car
            .member
            .live_cover()
            .filter(|cover| cover.supervised_by_mode)
        {
            crate::mandate_drive::emit_session_ship(
                &self.main_worktree,
                &cover.id,
                car.member.pr,
                crate::gate::dispatch_types::Outcome::Done,
                cover.ship_audit(),
            );
        }
        let specs = crate::pr_ship::extract_trailing_spec_ids_from_subject(&car.member.subject);
        crate::pr_cmd::emit_ship_pr_merged(&self.main_worktree, car.member.pr as u32, &specs);
        crate::pr_service::append_ship_activity_line(
            &self.main_worktree,
            &serde_json::json!({
                "ts": chrono::Utc::now().to_rfc3339(),
                "command": "aida pr train",
                "event": "train_member_landed",
                "pr": car.member.pr,
                "train_pr": change.id,
                "approved_head": car.member.head,
                "patch_id": car.patch_id,
                "landed": sha,
            })
            .to_string(),
        );
    }

    fn member_ref(&self, pr: u64) -> crate::forge::ChangeRef {
        crate::forge::ChangeRef {
            id: pr,
            url: String::new(),
            branch: String::new(),
            base: self.base.clone(),
            title: None,
        }
    }
}

impl TrainForge for LiveTrainForge<'_> {
    // trace:STORY-3607 | ai:claude
    fn trial_api(&self) -> check::TrialApi {
        Box::new(train_policy_read)
    }
    fn member_state(&self, pr: u64) -> Result<ChangeState> {
        self.forge
            .change_metadata(pr, &mut crate::network_retry::NoopSink)
            .map(|m| m.state)
    }
    fn fetch_main(&mut self) -> Result<String> {
        self.dispatch_check()?;
        fetch_base(&self.main_worktree, &self.base)
    }

    fn lease(&mut self, train_pr: u64) -> std::result::Result<Box<dyn std::any::Any>, String> {
        crate::merge_lock::acquire(
            &self.main_worktree,
            &self.base,
            Some(train_pr),
            TRAIN_LEASE_NOTE,
            crate::merge_lock::DEFAULT_WAIT,
        )
        .map(|lease| Box::new(lease) as Box<dyn std::any::Any>)
        .map_err(|e| format!("{e:#}"))
    }

    fn build(&mut self, base: &str, members: &[Member]) -> Result<Built> {
        self.dispatch_check()?;
        // trace:BUG-2538 | ai:codex
        let ledger = regen::ledger_gate(&self.project_root); // trace:TASK-3966 | ai:claude
        let mut accepted = Vec::new();
        let mut dropped = Vec::new();
        for member in members {
            accepted.push(member.clone());
            let candidate = build_with(&self.main_worktree, base, &accepted, ledger)?;
            if let Err(error) = verified::preflight(self, &candidate, "train/preflight") {
                if error.downcast_ref::<verified::EvidenceTooLarge>().is_none() {
                    return Err(error);
                }
                accepted.pop();
                dropped.push(Ejected {
                    pr: member.pr,
                    reason: error.to_string(),
                });
            }
        }
        let mut train = build_with(&self.main_worktree, base, &accepted, ledger)?;
        train.dropped.extend(dropped);
        let (repo, root) = (&self.main_worktree, &self.project_root);
        // trace:TASK-3973 | ai:claude
        regen::regenerate_or_rebuild(repo, train, ledger, |t| regen::regenerate(repo, root, t))
    }

    fn gate(&mut self, pr: u64) -> std::result::Result<Member, String> {
        self.dispatch_check().map_err(|e| format!("{e:#}"))?;
        gate_member(
            &self.project_root,
            &self.main_worktree,
            self.forge,
            &self.base,
            pr,
            self.named,
        )
    }

    // trace:STORY-2401 | ai:codex
    fn observe_gate(
        &mut self,
        pr: u64,
    ) -> crate::forge_observed::Observed<std::result::Result<Member, String>> {
        if let Err(error) = journal::before("read member gate") {
            return crate::forge_observed::Observed::Transient(format!("{error:#}"));
        }
        use crate::forge_observed::Observed;
        if let Err(e) = self.dispatch_check() {
            return Observed::Transient(format!("{e:#}"));
        }
        match typed_gate_member_with(
            &mut LiveChecks {
                project_root: &self.project_root,
                main_worktree: &self.main_worktree,
                forge: self.forge,
                base: &self.base,
                named: self.named,
                read_only: false,
                actor_probe: None,
                request_full: false,
                dry_run: false,
                released_member: None,
            },
            &self.base,
            pr,
        ) {
            Ok(member) => Observed::Known(Ok(member)),
            Err(MemberGateError::Refused(why)) => Observed::Known(Err(why)),
            Err(error) => Observed::Transient(error.reason()),
        }
    }
    fn confirmation_backoff(&self) -> std::time::Duration {
        crate::forge_confirmation::pause()
    }

    // trace:STORY-2401 | ai:codex
    fn confirm_member_head(&mut self, pr: u64, head: &str) -> bool {
        matches!(crate::forge_confirmation::metadata(
            &self.main_worktree, self.forge, pr, &mut crate::network_retry::NoopSink,
        ), crate::forge_observed::Observed::Known(m) if m.head_sha == head)
    }

    // trace:TASK-3913 | ai:claude
    fn member_head(&mut self, pr: u64) -> Option<String> {
        match crate::forge_confirmation::metadata(
            &self.main_worktree,
            self.forge,
            pr,
            &mut crate::network_retry::NoopSink,
        ) {
            crate::forge_observed::Observed::Known(m) => Some(m.head_sha),
            _ => None,
        }
    }

    fn open(&mut self, train: &Built, branch: &str) -> Result<crate::forge::ChangeRef> {
        self.dispatch_check()?;
        // trace:BUG-2538 | ai:codex — refresh the budget before any publication.
        verified::preflight(self, train, branch)?;
        origin_git(
            &self.main_worktree,
            &[
                "push",
                "--quiet",
                "origin",
                &format!("{}:refs/heads/{branch}", train.tip),
            ],
        )?;
        let prs: Vec<String> = train
            .cars
            .iter()
            .map(|c| format!("#{}", c.member.pr))
            .collect();
        // STORY-080 AC2: the cars' specs bind their pre-PR verdicts to the
        // train change. trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
        let specs: Vec<String> = train
            .cars
            .iter()
            .flat_map(|c| crate::pr_ship::extract_trailing_spec_ids_from_subject(&c.member.subject))
            .collect();
        journal::before("open train PR")?;
        let (forge, worktree, base) = (self.forge, self.main_worktree.clone(), self.base.clone());
        // trace:BUG-2847 | ai:codex
        let mut check_riders = || {
            let dropped = self.closed_riders(train)?;
            self.dispatch_check()?;
            if !dropped.is_empty() {
                let lease = format!("--force-with-lease=refs/heads/{branch}:{}", train.tip);
                let args = ["push", &lease, "origin", "--delete", branch];
                origin_git(&self.main_worktree, &args).map_err(|e| {
                    TrainCiUnavailable(format!("could not prune unopened branch: {e:#}"))
                })?;
                return Err(anyhow::Error::msg(ObsoleteTrain(dropped)));
            }
            Ok(())
        };
        check_riders()?;
        crate::gate::ledger::open_change_bound_with_riders(
            forge,
            &worktree,
            crate::forge::OpenChange {
                branch: branch.to_string(),
                base,
                title: format!("[train] land {}", prs.join(", ")),
                // Ownership lives in the local record, never in forge prose.
                // trace:STORY-2325 | ai:codex
                body: train_pr_body(train),
                draft: false,
            },
            &specs,
            &train.cars.iter().map(|c| c.member.pr).collect::<Vec<_>>(),
            &mut check_riders,
            // The number is durable before the binding calls reach the forge,
            // so a killed driver leaves `train PR #N open`. trace:BUG-2789 | ai:claude
            &mut |change| journal::opened(change.id),
        )
        .inspect(|change| {
            // Dual-write: each rider's change record names the train. // trace:STORY-2325 | ai:claude
            let riders: Vec<u64> = train.cars.iter().map(|c| c.member.pr).collect();
            crate::ownership::dual::train_opened(&self.main_worktree, change.id, &riders);
        })
    }

    fn wait_ci(&mut self, change: &crate::forge::ChangeRef, train: &Built) -> Result<CiVerdict> {
        use crate::forge::CheckRegistration;
        use crate::gate::dispatch_types::CiState;
        self.dispatch_check()?;
        // trace:BUG-2401 | ai:codex
        if self.forge.kind() == crate::forge::ForgeKind::GitHub {
            let started = std::time::Instant::now();
            return self.wait_github_ci(
                change,
                train,
                || started.elapsed().as_secs(),
                |secs| std::thread::sleep(std::time::Duration::from_secs(secs)),
            );
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        loop {
            // A prior response may have arrived after intent storage failed.
            // trace:STORY-2401 | ai:codex
            journal::before("read CI registration")?;
            // trace:BUG-2423 | ai:claude
            match self
                .forge
                .checks_registered(change)
                .map_err(TrainCiReadError)?
            {
                CheckRegistration::Registered => break,
                CheckRegistration::NoCi => anyhow::bail!(
                    "the forge reports no CI for train PR #{}; a train lands only on a green CI",
                    change.id
                ),
                CheckRegistration::NotYet if std::time::Instant::now() >= deadline => {
                    return Err(TrainCiReadError(anyhow::anyhow!(
                        "no CI registered within 600s for train PR #{}",
                        change.id
                    ))
                    .into());
                }
                CheckRegistration::NotYet => std::thread::sleep(std::time::Duration::from_secs(10)),
            }
        }
        journal::before("watch CI")?;
        let ci_state = self.forge.watch_ci(change).map_err(TrainCiReadError)?;
        self.dispatch_check()?;
        Ok(match ci_state {
            CiState::Success => CiVerdict::Green,
            other => {
                // BUG-2214: ship tolerates a merge-hold-gate blocker while the
                // hold it will release is still armed (BUG-1180); the train
                // does the same for admitted held members, re-verifying every
                // member's live labels. trace:BUG-2214 | ai:claude
                // Refuse persistence errors before the best-effort tolerance
                // fallback can turn them into an ordinary red CI verdict.
                // trace:STORY-2401 | ai:codex
                journal::before("read post-watch CI rows")?;
                let rows = self.forge.check_rows(change).map_err(TrainCiReadError)?;
                let tolerated = hold_gate_tolerance(&rows, &train.cars, |pr| {
                    crate::merge_hold::fetch_pinned_change(
                        &self.project_root,
                        self.forge.kind(),
                        pr,
                    )
                    .map_err(|e| e.to_string())
                });
                if tolerated {
                    println!(
                        "{}",
                        train_progress(format_args!(
                            "train PR #{} is green except `{}` — explained by mandate-covered \
                         member holds; the land step releases them",
                            change.id,
                            crate::ci_gate::HOLD_GATE_CHECK
                        ))
                    );
                    CiVerdict::Green
                } else {
                    CiVerdict::Red(format!(
                        "train PR #{} CI {other:?}: {}",
                        change.id, change.url
                    ))
                }
            }
        })
    }

    fn retire(&mut self, change: &crate::forge::ChangeRef, why: &str) {
        if let Err(e) = self.forge.close_change(change, why) {
            eprintln!("  warning: could not close train PR #{}: {e:#}", change.id);
            return;
        }
        // trace:BUG-2537 | ai:codex
        let closed = crate::forge_confirmation::metadata_for(
            &self.main_worktree,
            self.forge,
            change.id,
            &mut crate::network_retry::NoopSink,
            |_| true,
        );
        if !matches!(closed, crate::forge_observed::Observed::Known(ref m)
            if m.state == crate::forge::ChangeState::Closed && m.head_ref == change.branch)
        {
            eprintln!(
                "  warning: train PR #{} closure unconfirmed; ownership retained",
                change.id
            );
            return;
        }
        if let Err(e) =
            crate::ownership::dual::train_retired(&self.main_worktree, change.id, &[], why)
        {
            eprintln!(
                "  warning: could not release train PR #{} riders: {e:#}",
                change.id
            );
            return;
        }
        let _ = origin_git(
            &self.main_worktree,
            &["push", "--quiet", "origin", "--delete", &change.branch],
        );
    }

    fn retire_checked(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        why: &str,
        members_merged: bool,
    ) -> Result<()> {
        journal::before("read retirement state")?;
        let meta = crate::forge_confirmation::metadata_for(
            &self.main_worktree,
            self.forge,
            change.id,
            &mut crate::network_retry::NoopSink,
            // trace:BUG-2847 | ai:claude
            |m| !members_merged || m.state != ChangeState::Open,
        );
        let crate::forge_observed::Observed::Known(meta) = meta else {
            anyhow::bail!("train retirement state unavailable")
        };
        anyhow::ensure!(
            meta.head_sha == train.tip
                && meta.head_ref == change.branch
                && meta.base_ref == change.base,
            "train identity changed"
        );
        match meta.state {
            crate::forge::ChangeState::Open => {
                self.dispatch_check()?;
                journal::before("close retired train")?;
                self.forge.close_change(change, why)?;
            }
            crate::forge::ChangeState::Closed => {}
            _ => anyhow::bail!("train landed during retirement; reconcile before retrying"),
        }
        // Confirm the close before branch cleanup, including the close/receipt
        // crash window. A successful close command alone is not confirmation.
        // trace:STORY-2401 | ai:codex
        journal::before("confirm retired train closed")?;
        let closed = crate::forge_confirmation::metadata_for(
            &self.main_worktree,
            self.forge,
            change.id,
            &mut crate::network_retry::NoopSink,
            |_| true,
        );
        anyhow::ensure!(
            matches!(closed, crate::forge_observed::Observed::Known(ref m)
                if m.state == crate::forge::ChangeState::Closed
                    && m.head_sha == train.tip
                    && m.head_ref == change.branch
                    && m.base_ref == change.base),
            "retired train closure unavailable or identity changed"
        );
        // Release before branch deletion, which can fail after the PR closed.
        // trace:BUG-2537 | ai:codex
        let riders: Vec<_> = train.cars.iter().map(|car| car.member.pr).collect();
        crate::ownership::dual::train_retired(&self.main_worktree, change.id, &riders, why)?;
        let reference = format!("refs/heads/{}", change.branch);
        journal::before("read retired train branch")?;
        if origin_git(
            &self.main_worktree,
            &["ls-remote", "--refs", "origin", &reference],
        )?
        .is_empty()
        {
            // A previous deletion may have completed before its receipt.
            return Ok(());
        }
        journal::before("delete retired train branch")?;
        // The explicit expected tip never borrows a tracking ref. A branch
        // moved by another actor survives, even after confirmed PR closure.
        origin_git(
            &self.main_worktree,
            &[
                "push",
                "--quiet",
                &format!("--force-with-lease={reference}:{}", train.tip),
                "origin",
                &format!(":{reference}"),
            ],
        )?;
        Ok(())
    }

    fn recover_change(
        &mut self,
        entry: &journal::Entry,
        members_merged: bool,
    ) -> Result<(crate::forge::ChangeRef, crate::forge::ChangeState)> {
        let id = if let Some(id) = entry.change_id {
            id
        } else {
            // The create call may have succeeded before its number was saved.
            // Search all states by exact branch, then confirm the exact number.
            #[derive(serde::Deserialize)]
            struct Row {
                number: u64,
            }
            journal::before("find journaled train")?;
            let raw = gh_stdout(
                &self.main_worktree,
                &[
                    "pr",
                    "list",
                    "--state",
                    "all",
                    "--head",
                    &entry.branch,
                    "--limit",
                    "1000",
                    "--json",
                    "number",
                ],
            )?;
            let mut rows: Vec<Row> = serde_json::from_str(&raw)?;
            if rows.is_empty() {
                crate::forge_confirmation::backoff();
                let raw = gh_stdout(
                    &self.main_worktree,
                    &[
                        "pr",
                        "list",
                        "--state",
                        "all",
                        "--head",
                        &entry.branch,
                        "--limit",
                        "1000",
                        "--json",
                        "number",
                    ],
                )?;
                rows = serde_json::from_str(&raw)?;
                if rows.is_empty() {
                    journal::before("resume unopened train")?;
                    return self
                        .open(&entry.train, &entry.branch)
                        .map(|change| (change, crate::forge::ChangeState::Open));
                }
            }
            anyhow::ensure!(rows.len() == 1, "journaled branch `{}` has no unique forge change; retain journal and inspect before retrying", entry.branch);
            rows[0].number
        };
        let change = crate::forge::ChangeRef {
            id,
            url: String::new(),
            branch: entry.branch.clone(),
            base: self.base.clone(),
            title: None,
        };
        journal::before("confirm journaled train metadata")?;
        let meta = crate::forge_confirmation::metadata_for(
            &self.main_worktree,
            self.forge,
            change.id,
            &mut crate::network_retry::NoopSink,
            // trace:BUG-2847 | ai:claude
            |m| !members_merged || m.state != ChangeState::Open,
        );
        let crate::forge_observed::Observed::Known(meta) = meta else {
            anyhow::bail!("journaled train metadata unconfirmed; members retained")
        };
        anyhow::ensure!(
            meta.head_sha == entry.train.tip
                && meta.head_ref == entry.branch
                && meta.base_ref == self.base,
            "journaled train head/base changed; members retained"
        );
        Ok((change, meta.state))
    }

    fn member_landed_checked(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        car: &Car,
        sha: Option<&str>,
    ) -> Result<()> {
        journal::before("confirm landed member state")?;
        let meta = crate::forge_confirmation::metadata_for(
            &self.main_worktree,
            self.forge,
            car.member.pr,
            &mut crate::network_retry::NoopSink,
            |m| m.state != crate::forge::ChangeState::Open,
        );
        let crate::forge_observed::Observed::Known(meta) = meta else {
            anyhow::bail!("landed member state unconfirmed; journal retained")
        };
        anyhow::ensure!(
            meta.head_sha == car.member.head && meta.base_ref == change.base,
            "landed member head/base changed; retain journal for inspection"
        );
        if meta.state == crate::forge::ChangeState::Open {
            journal::before("close landed member")?;
            let note = format!(
                "Landed on `{}` as {} by merge train #{} (rebase-merged at {}). The approved head {} carried over: its patch-id {} is the landed commit's.",
                change.base, sha.unwrap_or("(commit not found by subject)"), change.id,
                short(&train.tip), short(&car.member.head), short(&car.patch_id),
            );
            self.forge
                .close_change(&self.member_ref(car.member.pr), &note)?;
            // The close succeeded. The ordinary callback now only writes local
            // completion evidence; a crash before this point is recovered from
            // the member's closed state without issuing another close.
        }
        self.record_member_landed(change, car, sha);
        Ok(())
    }

    fn merge_verified(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        lease: &dyn std::any::Any,
    ) -> Result<()> {
        verified::merge(self, change, train, lease)
    }

    // trace:STORY-2401 | ai:codex
    fn confirm_ci_refusal(&mut self, change: &crate::forge::ChangeRef, train: &Built) -> bool {
        let Ok(TrainCiReadiness::Refused(first)) =
            self.train_ci_snapshot(change, &train.tip, &train.cars)
        else {
            return false;
        };
        crate::forge_confirmation::backoff();
        matches!(self.train_ci_snapshot(change, &train.tip, &train.cars), Ok(TrainCiReadiness::Refused(second)) if second == first)
    }

    // trace:STORY-2401 | ai:codex
    fn observe_ci(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
    ) -> crate::forge_observed::Observed<CiVerdict> {
        crate::forge_observed::Observed::from_result(self.train_ci_snapshot(
            change,
            &train.tip,
            &train.cars,
        ))
        .and_then(|state| match state {
            TrainCiReadiness::Green => crate::forge_observed::Observed::Known(CiVerdict::Green),
            TrainCiReadiness::Red(why) => {
                crate::forge_observed::Observed::Known(CiVerdict::Red(why))
            }
            TrainCiReadiness::InfraRed(why) => {
                crate::forge_observed::Observed::Known(CiVerdict::InfraRed(why))
            }
            other => crate::forge_observed::Observed::Pending(format!(
                "CI negative not confirmed: {other:?}"
            )),
        })
    }

    // trace:STORY-2401 | ai:codex
    fn confirm_not_landed(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
    ) -> crate::forge_observed::Confirmed {
        let forge = self.forge;
        let root = self.main_worktree.clone();
        crate::forge_observed::confirm_negative(
            3,
            || {
                if let Err(error) = journal::before("confirm pinned train") {
                    return crate::forge_observed::Observed::Transient(format!("{error:#}"));
                }
                forge
                    .observe_change_metadata(change.id, &mut crate::network_retry::NoopSink)
                    .and_then(|value| {
                        let m = match value {
                            Ok(m) => m,
                            Err(why) => return crate::forge_observed::Observed::Pending(why),
                        };
                        if m.head_sha != train.tip || m.base_ref != self.base {
                            return crate::forge_observed::Observed::Pending(
                                "train head/base changed".into(),
                            );
                        }
                        crate::forge_observed::Observed::Known(
                            m.state == crate::forge::ChangeState::Merged,
                        )
                    })
            },
            || crate::forge_confirmation::on_base(&root, &change.base, &train.tip, change.id),
            crate::forge_confirmation::backoff,
        )
    }

    // trace:BUG-2433 | ai:claude
    fn merged_despite_error(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
    ) -> MergeErrorVerdict {
        match self.confirm_not_landed(change, train) {
            crate::forge_observed::Confirmed::Positive => MergeErrorVerdict::Landed,
            crate::forge_observed::Confirmed::Negative => MergeErrorVerdict::NotLanded,
            crate::forge_observed::Confirmed::Unconfirmed => MergeErrorVerdict::Unconfirmed,
        }
    }

    fn merge(&mut self, change: &crate::forge::ChangeRef, tip: &str) -> Result<()> {
        let admitted_base =
            crate::gate::ci_freshness::target_branch(&self.project_root, &change.base);
        self.dispatch_check()?;
        // trace:BUG-2401 | ai:codex — fresh policy, rows and head under the
        // merge lease; no member-hold tolerance survives to the merge call.
        if self.forge.kind() == crate::forge::ForgeKind::GitHub {
            let state = self.train_ci_snapshot(change, tip, &[])?;
            anyhow::ensure!(
                state == TrainCiReadiness::Green,
                "train PR #{} final CI recheck refused: {state:?}",
                change.id
            );
        }
        let opts = crate::forge::MergeOptions {
            method: crate::forge::MergeMethod::Rebase,
            squash_subject: None,
            squash_body: None,
            delete_branch: true,
            match_head: Some(tip.to_string()),
        };
        journal::before("merge train")?;
        // The one merge boundary, which rechecks the train change before
        // every attempt under the landing captured now (promotion 23 review
        // F1); the live train's own path is `merge_verified`, whose context
        // also re-judges every car. trace:STORY-2903 trace:STORY-2905 | ai:claude
        let entry = crate::gate::landing_merge::Entry::capture(&self.main_worktree);

        let attempt = crate::gate::landing_merge::Attempt::new(
            crate::gate::landing_merge::Caller::Train,
            &entry,
            change,
            admitted_base,
            &[],
            &opts,
            &crate::pr_train::pr_head_pin_journals,
        );
        crate::gate::landing_merge::land(
            self.forge,
            &self.main_worktree,
            &attempt,
            &mut crate::network_retry::StderrSink,
        )
        .map(|_| ())
        .map_err(crate::gate::landing_merge::MergeError::into_anyhow)
    }

    fn landed(&mut self, base: &str, main: &str, cars: &[Car]) -> Vec<Option<String>> {
        landed_commits(&self.main_worktree, base, main, cars)
    }

    fn parent(&mut self, commit: &str) -> Option<String> {
        rev_parse(&self.main_worktree, &format!("{commit}^1")).ok()
    }

    // trace:BUG-2214 | ai:claude
    fn release_hold(
        &mut self,
        member: &Member,
    ) -> std::result::Result<crate::gate::merge_hold_core::MergeHoldRecord, String> {
        self.dispatch_check().map_err(|e| format!("{e:#}"))?;
        let Some(cover) = member.release.as_ref() else {
            return Err("no mandate cover was recorded for its hold".into());
        };
        let hold_root = crate::pr_cmd::pr_ship_hold_root(&self.project_root);
        let record = crate::gate::merge_hold_core::read_hold_record(&hold_root, member.pr)
            .ok_or_else(|| {
                "its merge-hold marker vanished between the gate and the release; failing closed"
                    .to_string()
            })?;
        // STORY-1698 parity: the mandate is re-read from disk immediately
        // before the release that precedes the merge.
        if !crate::gate::mandate_ship::mandate_cover_still_active(cover) {
            return Err(format!(
                "mandate {} is no longer active or was narrowed by a renewal",
                cover.id
            ));
        }
        if cover.checked_hold.as_deref() != Some(&record)
            || cover.checked_head.as_deref() != Some(member.head.as_str())
        {
            return Err("its merge-hold changed after the mandate decision".into());
        }
        let change = crate::forge::ChangeRef {
            id: member.pr,
            url: String::new(),
            branch: String::new(),
            base: self.base.clone(),
            title: None,
        };
        crate::gate::mandate_ship::release_hold_under_mandate(
            &hold_root,
            &change,
            cover,
            &record,
            None,
            Some(&member.head),
            "released by `aida pr train` under the mandate",
            Some(&member.head),
        )
        .map_err(|error| format!("could not release the covered hold: {error}"))?;
        Ok(record)
    }

    // trace:BUG-2214 | ai:claude
    fn rearm_hold(&mut self, record: &crate::gate::merge_hold_core::MergeHoldRecord) -> String {
        crate::gate::mandate_ship::rearm_after_mandate_failure(
            &crate::pr_cmd::pr_ship_hold_root(&self.project_root),
            Some(record),
            record.pr,
        )
    }

    // trace:BUG-2214 | ai:claude
    fn hold_gate_green_after_release(
        &mut self,
        change: &crate::forge::ChangeRef,
        covers: &[String],
    ) -> Result<bool> {
        // Q3 ruling: a member's label change does not re-run the TRAIN PR's
        // merge-hold-gate; a body edit does. One idempotent marker line,
        // replaced rather than stacked, keeps the members line intact.
        const MARKER: &str = "aida-train-gate-refresh:";
        let body = gh_stdout(
            &self.project_root,
            &[
                "pr",
                "view",
                &change.id.to_string(),
                "--json",
                "body",
                "-q",
                ".body",
            ],
        )?;
        let mut kept: Vec<&str> = body
            .lines()
            .filter(|l| !l.trim_start().starts_with(MARKER))
            .collect();
        let refresh = format!("{MARKER} {}", chrono::Utc::now().to_rfc3339());
        kept.push(&refresh);
        let new_body = kept.join("\n");
        gh_stdout(
            &self.project_root,
            &["pr", "edit", &change.id.to_string(), "--body", &new_body],
        )?;
        // Ship's BUG-1180 bounded wait, applied to the train PR.
        let green = crate::ci_gate::wait_hold_gate_green(
            self.forge,
            change,
            std::time::Duration::from_secs(180),
            std::time::Duration::from_secs(10),
        )?;
        self.dispatch_check()?;
        Ok(green
            && covers
                .iter()
                .all(|id| crate::gate::mandate_ship::mandate_still_active(id)))
    }

    fn member_landed(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        car: &Car,
        sha: Option<&str>,
    ) {
        if let Err(error) = self.member_landed_checked(change, train, car, sha) {
            eprintln!("  warning: landed member cleanup incomplete: {error:#}");
        }
    }

    fn comment(&mut self, pr: u64, note: &str) {
        if let Err(err) = journal::before("comment") {
            eprintln!("  warning: {err:#}");
            return;
        }
        if let Err(err) = self.forge.comment(&self.member_ref(pr), note) {
            eprintln!("  warning: could not comment on PR #{pr}: {err:#}");
        }
    }

    fn dispatch_abort(&self) -> Option<&str> {
        self.dispatch_abort.as_deref()
    }
}

/// The typed error a train returns when its dispatch request lost authority.
// trace:STORY-1917 trace:TASK-2344 | ai:claude
fn dispatch_aborted(why: &str) -> anyhow::Error {
    anyhow::Error::new(crate::gate::dispatch_auth::DispatchAuthorityAbortedError(
        why.to_string(),
    ))
}

/// The rails that push, open, test and merge through a [`TrainForge`].
// trace:STORY-1690 | ai:claude
pub(crate) struct ForgeRails<'a> {
    pub ports: &'a mut dyn TrainForge,
    pub stamp: String,
    pub opened: Vec<(String, crate::forge::ChangeRef)>,
    pub count: usize,
    /// Landed (member PR, commit on main).
    pub landed_on_main: Vec<(u64, String)>,
    /// Problems found after a merge, for the run's summary.
    pub warnings: Vec<String>,
    /// Train PRs opened and neither retired nor merged yet.
    live: Vec<crate::forge::ChangeRef>,
    // trace:STORY-2401 | ai:codex
    built: std::collections::HashMap<u64, Built>,
    reconciled: std::collections::HashSet<u64>,
    green_times: std::collections::HashMap<
        u64,
        (
            chrono::DateTime<chrono::Utc>,
            Option<chrono::DateTime<chrono::Utc>>,
        ),
    >,
    journal_dir: Option<PathBuf>,
    _journal_scope: Option<journal::Scope>,
}

impl<'a> ForgeRails<'a> {
    pub(crate) fn new(ports: &'a mut dyn TrainForge, stamp: String) -> Self {
        ForgeRails {
            ports,
            stamp,
            opened: Vec::new(),
            count: 0,
            landed_on_main: Vec::new(),
            warnings: Vec::new(),
            live: Vec::new(),
            built: std::collections::HashMap::new(),
            reconciled: std::collections::HashSet::new(),
            green_times: Default::default(),
            journal_dir: None,
            _journal_scope: None,
        }
    }

    // trace:STORY-2401 | ai:codex
    fn retire(&mut self, change: &crate::forge::ChangeRef, why: &str) -> Result<()> {
        let train = self
            .built
            .get(&change.id)
            .cloned()
            .ok_or_else(|| TrainCiUnavailable("missing pinned train evidence".into()))?;
        self.intent(
            change,
            &train,
            Some(journal::Step::Retire { why: why.into() }),
        )?;
        journal::before("confirm retirement")?;
        match self.ports.confirm_not_landed(change, &train) {
            crate::forge_observed::Confirmed::Negative => {
                journal::before("retire")?;
                self.ports
                    .retire_checked(change, &train, why, false)
                    .map_err(|e| TrainCiUnavailable(format!("retirement incomplete: {e:#}")))?;
                self.intent(change, &train, Some(journal::Step::Done))?;
                self.live.retain(|c| c.id != change.id);
                Ok(())
            }
            crate::forge_observed::Confirmed::Positive => {
                self.finish_landed(change, &train)?;
                Err(TrainCiUnavailable(
                    "train landed during reconciliation; stop and refresh members".into(),
                )
                .into())
            }
            crate::forge_observed::Confirmed::Unconfirmed => Err(TrainCiUnavailable(format!(
                "train PR #{} cleanup is unconfirmed; members retained",
                change.id
            ))
            .into()),
        }
    }

    /// Retire on a dispatch-authority abort without masking the typed abort:
    /// an unconfirmed cleanup leaves the train PR open (members retained) and
    /// is reported as a warning. trace:STORY-2401 | ai:claude
    fn retire_on_abort(&mut self, change: &crate::forge::ChangeRef, why: &str) {
        if let Err(e) = self.retire(change, why) {
            self.warn(format!("{e:#}"));
        }
    }

    fn change_for(&self, tip: &str) -> Result<crate::forge::ChangeRef> {
        self.opened
            .iter()
            .rev()
            .find(|(t, _)| t == tip)
            .map(|(_, c)| c.clone())
            .with_context(|| format!("no train PR is open for {}", short(tip)))
    }

    // trace:STORY-2401 | ai:codex
    fn finish_landed(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
    ) -> Result<Landing> {
        let _confirmation = timing::phase("record landed merge");
        self.intent(change, train, Some(journal::Step::Members))?;
        timing::LandingClock::recorded(self.journal_dir.as_deref());
        journal::before("fetch landed base")?;
        let main = match self.ports.fetch_main() {
            Ok(main) => main,
            // The merge landed; only the dispatch re-check before the fetch
            // failed, so say that rather than blame main.
            // trace:STORY-1917 | ai:claude
            Err(e) if crate::gate::dispatch_auth::is_dispatch_authority_aborted(&e) => {
                self.warn(format!(
                    "train PR #{} merged, then its dispatch request lost authority ({e:#}), \
                     so main was not re-read; check its commits on main by hand",
                    change.id
                ));
                train.tip.clone()
            }
            Err(e) => {
                self.warn(format!(
                    "train PR #{} merged, but main could not be read after it ({e:#}); \
                     check its commits on main by hand",
                    change.id
                ));
                train.tip.clone()
            }
        };
        let landed = self.ports.landed(&train.base, &main, &train.cars);
        // The first car must sit directly on the base the train was tested
        // on; anything else means another commit slipped in underneath.
        let first_parent = landed
            .first()
            .and_then(|sha| sha.as_deref())
            .and_then(|sha| self.ports.parent(sha));
        if first_parent.as_deref() != Some(train.base.as_str()) {
            self.warn(format!(
                "train PR #{} landed, but its first commit's parent is {}, not the tested \
                 base {}: main received a combination CI never ran. Check main's CI now.",
                change.id,
                first_parent.as_deref().map(short).unwrap_or("unknown"),
                short(&train.base)
            ));
        }
        for (car, sha) in train.cars.iter().zip(&landed) {
            self.intent(change, train, None)?;
            if !journal::member_done(car.member.pr) {
                journal::before("close landed member")?;
                self.ports
                    .member_landed_checked(change, train, car, sha.as_deref())
                    .map_err(|e| {
                        TrainCiUnavailable(format!("landed member cleanup incomplete: {e:#}"))
                    })?;
                journal::complete_member(car.member.pr)?;
            }
            self.landed_on_main
                .push((car.member.pr, sha.clone().unwrap_or_default()));
        }
        self.intent(change, train, Some(journal::Step::Done))?;
        self.live.retain(|c| c.id != change.id);
        Ok(Landing::Landed(main))
    }
    fn warn(&mut self, line: String) {
        eprintln!("  warning: {line}");
        self.warnings.push(line);
    }

    /// BUG-2214: re-arm every hold released during a landing that then
    /// failed; the returned text (empty when nothing was released) appends to
    /// the ejection reason or warning that caused it.
    // trace:BUG-2214 | ai:claude
    fn rearm_released(
        &mut self,
        released: &[crate::gate::merge_hold_core::MergeHoldRecord],
    ) -> String {
        released
            .iter()
            .map(|record| self.ports.rearm_hold(record))
            .collect()
    }
}

impl Rails for ForgeRails<'_> {
    fn main_tip(&mut self) -> Result<String> {
        self.ports.fetch_main().map_err(|e| {
            TrainCiUnavailable(format!(
                "train base could not be read: {e:#}; members retained"
            ))
            .into()
        })
    }

    fn build(&mut self, base: &str, members: &[Member]) -> Result<Built> {
        self.ports.build(base, members)
    }

    // trace:TASK-3913 | ai:claude
    fn member_head(&mut self, pr: u64) -> Option<String> {
        self.ports.member_head(pr)
    }

    fn test(&mut self, trains: &[Built]) -> Result<Vec<CiVerdict>> {
        let mut changes = Vec::new();
        for t in trains {
            if let Ok(change) = self.change_for(&t.tip) {
                if self.live.iter().any(|live| live.id == change.id) {
                    changes.push(Ok(change));
                    continue;
                }
            }
            self.count += 1;
            let branch = format!("{BRANCH_PREFIX}{}-{}", self.stamp, self.count);
            if let Some(dir) = &self.journal_dir {
                journal::activate(dir, journal::Entry::new(t.clone(), branch.clone()))?;
            }
            journal::before("open train")?;
            let change = match self.ports.open(t, &branch) {
                Ok(change) => change,
                Err(error) => match error.downcast::<ObsoleteTrain>() {
                    Ok(ObsoleteTrain(dropped)) => {
                        journal::skip_open()?;
                        changes.push(Err(dropped));
                        continue;
                    }
                    Err(error) if error.is::<TrainCiUnavailable>() => return Err(error),
                    Err(error) => return Err(TrainCiUnavailable(format!(
                        "train opening result is unconfirmed for `{branch}`: {error:#}; journal retained for retry"
                    )).into()),
                },
            };
            self.intent(&change, t, Some(journal::Step::Ci))?;
            if let Some(dir) = &self.journal_dir {
                // Information only: returns (), never joined. trace:STORY-3607 | ai:claude
                check::record_train_start(dir, t, &change, self.ports.trial_api());
            }
            self.live.push(change.clone());
            self.built.insert(change.id, t.clone());
            self.opened.push((t.tip.clone(), change.clone()));
            println!(
                "{}",
                train_progress(format_args!(
                    "train PR #{} opened ({branch} at {})",
                    change.id,
                    short(&t.tip)
                ))
            );
            changes.push(Ok(change));
        }
        // Every train's CI runs at once; wait for each in turn.
        let mut verdicts = Vec::new();
        for (change, train) in changes.into_iter().zip(trains) {
            let change = match change {
                Ok(ref change) => change,
                Err(dropped) => {
                    verdicts.push(CiVerdict::Rebuild(dropped));
                    continue;
                }
            };
            self.intent(change, train, Some(journal::Step::Ci))?;
            journal::before("wait for CI")?;
            // trace:STORY-2401 | ai:codex — a failed read never proves a
            // red train. Reconcile a possible landing, otherwise preserve it.
            timing::BUILD_END.set(None);
            let mut v = match self.ports.wait_ci(change, train) {
                Ok(v) => v,
                // A revoked dispatch authority is not a CI refusal to confirm:
                // surface the typed abort untouched. trace:STORY-2401 | ai:claude
                Err(e) if crate::gate::dispatch_auth::is_dispatch_authority_aborted(&e) => {
                    return Err(e)
                }
                Err(e) if e.downcast_ref::<TrainCiReadError>().is_some() => {
                    match self.ports.confirm_not_landed(change, train) {
                        crate::forge_observed::Confirmed::Positive => {
                            self.reconciled.insert(change.id);
                            CiVerdict::Green
                        }
                        _ => {
                            return Err(TrainCiUnavailable(format!(
                                "train PR #{} CI unavailable: {e:#}; members retained",
                                change.id
                            ))
                            .into())
                        }
                    }
                }
                Err(e) => {
                    // Retire/abort additionally requires the independent
                    // not-landed gate; unavailable refusals suspend here.
                    if e.downcast_ref::<TrainCiUnavailable>().is_some()
                        || !self.ports.confirm_ci_refusal(change, train)
                    {
                        return Err(TrainCiUnavailable(format!(
                            "train PR #{} CI refusal is unconfirmed: {e:#}",
                            change.id
                        ))
                        .into());
                    }
                    return Err(e);
                }
            };
            // trace:STORY-2401 | ai:codex — confirm the CI negative itself,
            // then retirement independently proves the pinned tip did not land.
            if matches!(v, CiVerdict::Red(_) | CiVerdict::InfraRed(_)) {
                std::thread::sleep(self.ports.confirmation_backoff());
                v = match self.ports.observe_ci(change, train) {
                    crate::forge_observed::Observed::Known(verdict) => verdict,
                    crate::forge_observed::Observed::Pending(why)
                    | crate::forge_observed::Observed::Transient(why) => {
                        return Err(TrainCiUnavailable(format!(
                            "train PR #{} red CI could not be confirmed: {why}",
                            change.id
                        ))
                        .into())
                    }
                };
            }
            if let Some(dir) = &self.journal_dir {
                let result = match &v {
                    CiVerdict::Red(_) => "red",
                    CiVerdict::InfraRed(_) => "infra-red",
                    CiVerdict::Skipped => "skipped",
                    CiVerdict::Green if !self.reconciled.contains(&change.id) => "green",
                    _ => "unknown",
                }; // trace:STORY-3607 | ai:claude
                check::record_train_result(dir, train, result);
            }
            if let CiVerdict::Red(why) = &v {
                println!(
                    "{}",
                    train_progress(format_args!("train PR #{} is red: {why}", change.id))
                );
                self.retire(
                    change,
                    &format!("Train CI red ({why}); the train bisects, or ejects a lone member."),
                )?;
            } else if let CiVerdict::InfraRed(why) = &v {
                // trace:BUG-2577 | ai:claude
                println!(
                    "{}",
                    train_progress(format_args!(
                        "train PR #{} ended without a test result: {why}",
                        change.id
                    ))
                );
                self.retire(
                    change,
                    &format!(
                        "Train CI ended without a test result ({why}). If this is the first \
                         such result for these members, they are retested once; if they were \
                         already retested, the train bisects, or ejects a lone member."
                    ),
                )?;
            } else if !matches!(v, CiVerdict::Skipped) {
                self.green_times
                    .insert(change.id, (chrono::Utc::now(), timing::BUILD_END.take()));
                println!(
                    "{}",
                    train_progress(format_args!("train PR #{} is green", change.id))
                );
            }
            verdicts.push(v);
        }
        Ok(verdicts)
    }

    fn land(&mut self, train: &Built) -> Result<Landing> {
        // Share the validated inventory across re-gate, proof and retries.
        // Every read still checks file identities; writes invalidate reuse.
        // trace:BUG-2584 | ai:codex
        let _discovery = crate::gate::ledger::checked::DiscoveryScope::enter();
        let change = self.change_for(&train.tip)?;
        let _clock = self
            .green_times
            .remove(&change.id)
            .map(|(green, build)| timing::LandingClock::start(change.id, green, build));
        self.intent(&change, train, Some(journal::Step::Gate))?;
        if self.reconciled.remove(&change.id) {
            return self.finish_landed(&change, train);
        }
        // Another merger holding the lease is about to move main: rebuild on
        // it rather than abort the run with open train PRs and no summary.
        let gate_started = std::time::Instant::now();
        let _lease = match self.ports.lease(change.id) {
            Ok(lease) => lease,
            Err(holder) => {
                println!("  the merge lease is held ({holder}); the train rebuilds");
                self.retire(
                    &change,
                    "Another merger holds the merge lease; the train rebuilds.",
                )?;
                return Ok(Landing::Stale);
            }
        };
        if final_gate_phase("fetch main", || self.ports.fetch_main())? != train.base {
            self.retire(
                &change,
                "Main moved after this train was built; the train rebuilds.",
            )?;
            return Ok(Landing::Stale);
        }
        // Re-gate every member right before the merge: a hold, a new push or
        // a withdrawn approval since the build ejects that member. BUG-2214:
        // the fresh gate re-runs the mandate cover under the lease, so a
        // lapsed mandate is rechecked here with its hold intact. Settled
        // refusals eject; unavailable secondary reads suspend the train.
        // trace:BUG-2214 | ai:claude
        let mut refused = Vec::new();
        let mut fresh: Vec<Member> = Vec::new();
        for car in &train.cars {
            let pr = car.member.pr;
            let gate = {
                let _phase = FinalGatePhase::start_member_gate(format!("re-gate member #{pr}"));
                let first = self.ports.observe_gate(pr);
                if matches!(&first, crate::forge_observed::Observed::Known(Ok(m)) if m.head == car.member.head)
                {
                    first
                } else {
                    let backoff = self.ports.confirmation_backoff();
                    let mut first = Some(first);
                    crate::forge_observed::confirm_snapshot(
                        || first.take().unwrap_or_else(|| self.ports.observe_gate(pr)),
                        |_| crate::forge_observed::Observed::Known(true),
                        || std::thread::sleep(backoff),
                    )
                }
            };
            match gate {
                crate::forge_observed::Observed::Known(Ok(m)) if m.head == car.member.head => {
                    // The audit is already baked into the tested car commit.
                    // Refreshing only the live cover cannot update that commit.
                    // trace:STORY-2733 | ai:codex
                    if m.gate_audit != car.member.gate_audit {
                        refused.push(Ejected {
                            pr,
                            reason: "its protected-path mandate audit changed after the train was built; re-train with fresh coverage".into(),
                        });
                    } else {
                        fresh.push(m)
                    }
                }
                crate::forge_observed::Observed::Known(Ok(m)) => {
                    if !self.ports.confirm_member_head(pr, &m.head) {
                        return Err(TrainCiUnavailable(format!(
                            "member PR #{pr} head change is unconfirmed"
                        ))
                        .into());
                    }
                    refused.push(Ejected {
                        pr,
                        reason: format!(
                            "its head moved from {} to {} after the train was built; re-train",
                            short(&car.member.head),
                            short(&m.head)
                        ),
                    });
                }
                crate::forge_observed::Observed::Known(Err(why)) => {
                    refused.push(Ejected { pr, reason: why })
                }
                crate::forge_observed::Observed::Pending(why)
                | crate::forge_observed::Observed::Transient(why) => {
                    return Err(TrainCiUnavailable(format!(
                        "member PR #{pr} gate could not be confirmed ({why}); members retained"
                    ))
                    .into());
                }
            }
        }

        if !refused.is_empty() {
            journal::rejected(&refused)?;
            self.retire(
                &change,
                "A member failed its pre-land recheck; the train rebuilds.",
            )?;
            return Ok(Landing::Refused(refused));
        }
        // BUG-2214: release each admitted held member exactly as ship would —
        // under the lease, after the fresh cover — then the train PR's
        // merge-hold-gate must re-run green before the merge. Any failure
        // after a release re-arms every released hold. trace:BUG-2214 | ai:claude
        let mut released: Vec<crate::gate::merge_hold_core::MergeHoldRecord> = Vec::new();
        for member in fresh.iter().filter(|m| m.release.is_some()) {
            let pr = member.pr;
            match final_gate_phase(&format!("release hold on member #{pr}"), || {
                self.ports.release_hold(member)
            }) {
                Ok(record) => released.push(record),
                Err(why) => {
                    let rearm = self.rearm_released(&released);
                    if self.ports.dispatch_abort().is_some() {
                        self.retire_on_abort(
                            &change,
                            "Dispatch authority was revoked during hold release; the train aborts.",
                        );
                        if !rearm.is_empty() {
                            self.warn(format!("{why}.{rearm}"));
                        }
                        return Err(dispatch_aborted(&format!("{why}{rearm}")));
                    }
                    self.retire(
                        &change,
                        "A member's merge-hold was not released; the train rebuilds.",
                    )?;
                    return Ok(Landing::Refused(vec![Ejected {
                        pr: member.pr,
                        reason: format!("its merge-hold was not released ({why}); re-train{rearm}"),
                    }]));
                }
            }
        }
        if !released.is_empty() {
            let covers: Vec<String> = fresh
                .iter()
                .filter_map(|m| m.release.as_ref().map(|c| c.id.clone()))
                .collect();
            match final_gate_phase("wait for the train hold gate", || {
                self.ports.hold_gate_green_after_release(&change, &covers)
            }) {
                Ok(true) => {}
                Err(e) if crate::gate::dispatch_auth::is_dispatch_authority_aborted(&e) => {
                    let rearm = self.rearm_released(&released);
                    self.retire_on_abort(
                        &change,
                        "Dispatch authority was revoked during the hold-gate wait; the train aborts.",
                    );
                    if !rearm.is_empty() {
                        self.warn(format!("{e:#}.{rearm}"));
                    }
                    return Err(e);
                }
                outcome => {
                    let why = match outcome {
                        Ok(_) => "the train PR's merge-hold-gate did not re-run green in time, \
                                  or the mandate lapsed"
                            .to_string(),
                        Err(e) => {
                            format!("the train PR's merge-hold-gate could not be read ({e:#})")
                        }
                    };
                    let rearm = self.rearm_released(&released);
                    self.retire(
                        &change,
                        &format!(
                            "{why}; the released member holds are re-armed; the train rebuilds."
                        ),
                    )?;
                    self.warn(format!("{why}.{rearm}"));
                    return Ok(Landing::Stale);
                }
            }
        }
        // The re-gate took several forge round trips, and a merge that does
        // not take the lease (the web UI, a raw `gh pr merge`) could have
        // moved main meanwhile; strict is off, so the forge would rebase the
        // train onto an untested main. Look again right before merging.
        let main = final_gate_phase("fetch main again", || self.ports.fetch_main());
        if main.as_ref().is_err() || main.as_ref().is_ok_and(|head| head != &train.base) {
            let rearm = self.rearm_released(&released);
            if !rearm.is_empty() {
                let why = match &main {
                    Ok(_) => "main moved after the hold release".to_string(),
                    Err(error) => {
                        format!("main could not be read after the hold release ({error:#})")
                    }
                };
                self.warn(format!("{why}.{rearm}"));
            }
            main?;
            self.retire(
                &change,
                "Main moved while the train was re-checked; the train rebuilds.",
            )?;
            return Ok(Landing::Stale);
        }
        // Keep the exact under-lease release covers through the final gate
        // and retries, including after the markers have been released.
        // trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:codex
        let mut checked = train.clone();
        for (car, member) in checked.cars.iter_mut().zip(&fresh) {
            car.member.release = member.release.clone();
            car.member.cover = member.cover.clone();
        }
        let merged = final_gate_phase("verify and merge", || {
            self.intent(&change, train, Some(journal::Step::Merge))?;
            journal::before("merge verified train")?;
            self.ports
                .merge_verified(&change, &checked, _lease.as_ref())
        });
        println!(
            "{}",
            train_progress(format_args!(
                "final gate: {:.1}s from the merge lease to the end of the merge call",
                gate_started.elapsed().as_secs_f64()
            ))
        );
        if let Err(e) = merged.with_context(|| format!("train PR #{} was not merged", change.id)) {
            // BUG-2433: an error from the forge merge call itself may have
            // come after the merge took effect (GitHub answered a GraphQL
            // error but rebase-merged the train). Re-read before deciding: a
            // merged train takes the landed path, so its members close with
            // pointers instead of being ejected. A pre-merge refusal never
            // reached the forge, so it surfaces at once.
            // trace:BUG-2433 | ai:claude
            let verdict = if is_forge_merge_call_error(&e) {
                let _phase = timing::phase("forge confirmation");
                self.ports.merged_despite_error(&change, &checked)
            } else {
                MergeErrorVerdict::NotLanded
            };
            if verdict == MergeErrorVerdict::Landed {
                self.warn(format!(
                    "the merge call for train PR #{} reported an error ({e:#}), but the forge \
                     merged it at the tested head; the train landed",
                    change.id
                ));
            } else {
                // trace:BUG-2214 | ai:claude
                let rearm = self.rearm_released(&released);
                if !rearm.is_empty() {
                    self.warn(format!("the merge failed after the hold release.{rearm}"));
                }
                if matches!(
                    verdict,
                    MergeErrorVerdict::OpenButOnMain | MergeErrorVerdict::Unconfirmed
                ) {
                    return Err(TrainCiUnavailable(format!(
                        "merge result unconfirmed ({e:#}); the forge still reports train PR #{} open, yet main carries its \
                         tested tree: the two disagree, so the train is not counted as \
                         landed and its members stay open for the advisor to reconcile",
                        change.id
                    )).into());
                }
                if self.journal_dir.is_some() && is_forge_merge_call_error(&e) {
                    return Err(TrainCiUnavailable(format!(
                        "merge call failed; resume from journal: {e:#}"
                    ))
                    .into());
                }
                return Err(e);
            }
        }
        self.finish_landed(&change, &checked)
    }

    // trace:BUG-2767 | ai:claude
    fn drained(&mut self) -> Option<String> {
        if !ADVISOR_LOOP.with(std::cell::Cell::get) {
            return None;
        }
        let root = self.journal_dir.as_deref()?.parent()?.parent()?;
        match crate::admission_drain::active(root) {
            Ok(drain) => drain.map(|d| d.to_string()),
            Err(e) => Some(format!("the drain record is unreadable ({e:#})")),
        }
    }

    fn train_id(&self, train: &Built) -> Option<u64> {
        let found = self.opened.iter().rev().find(|(tip, _)| *tip == train.tip);
        found.map(|(_, change)| change.id)
    }

    fn ejected(&mut self, e: &Ejected) {
        self.ports.comment(
            e.pr,
            &format!("Not landed by the merge train: {}.", e.reason),
        );
    }

    // trace:BUG-2423 | ai:codex
    fn suspend(&mut self, error: &str) {
        for change in self.live.clone() {
            self.ports.comment(change.id, &format!("Train paused: {error}. Members remain eligible; inspect this train before retrying."));
            self.warn(format!(
                "train PR #{} left open for inspection: {}",
                change.id, change.url
            ));
        }
    }

    // trace:STORY-2401 | ai:codex
    fn reconciled_landed(&self) -> Vec<(u64, String)> {
        self.landed_on_main
            .iter()
            .filter_map(|(pr, _)| {
                self.opened.iter().rev().find_map(|(_, change)| {
                    self.built
                        .get(&change.id)?
                        .cars
                        .iter()
                        .find(|car| car.member.pr == *pr)
                        .map(|car| (*pr, car.commit.clone()))
                })
            })
            .collect()
    }

    // trace:STORY-2401 | ai:codex
    fn abort(&mut self, error: &str) -> bool {
        // Preflight every live train before any cleanup. One unconfirmed
        // train preserves all still-pending members and open PRs.
        for change in self.live.clone() {
            let Some(train) = self.built.get(&change.id).cloned() else {
                return false;
            };
            if self
                .intent(&change, &train, None)
                .and_then(|_| journal::before("confirm abort"))
                .is_err()
            {
                return false;
            }
            match self.ports.confirm_not_landed(&change, &train) {
                crate::forge_observed::Confirmed::Negative => {}
                crate::forge_observed::Confirmed::Positive => {
                    let _ = self.finish_landed(&change, &train);
                    return false;
                }
                crate::forge_observed::Confirmed::Unconfirmed => return false,
            }
        }
        for change in self.live.clone() {
            if self
                .retire(
                    &change,
                    &format!("The train run stopped ({error}); re-train the members."),
                )
                .is_err()
            {
                return false;
            }
        }
        true
    }
}

/// The commits a landed train became on main, matched to its cars by
/// subject (a rebase merge may rewrite them). `None` for a car not found.
fn landed_commits(repo: &Path, base: &str, main: &str, cars: &[Car]) -> Vec<Option<String>> {
    let log = git(
        repo,
        &[
            "log",
            "--reverse",
            "--format=%H%x09%s",
            &format!("{base}..{main}"),
        ],
    )
    .unwrap_or_default();
    let rows: Vec<(&str, &str)> = log.lines().filter_map(|l| l.split_once('\t')).collect();
    cars.iter()
        .map(|c| {
            let subject = car_message(&c.member);
            let subject = subject.lines().next().unwrap_or("");
            rows.iter()
                .find(|(_, s)| *s == subject)
                .map(|(h, _)| h.to_string())
        })
        .collect()
}

/// `aida pr train` options.
// trace:STORY-1690 | ai:claude
pub(crate) struct TrainOptions<'a> {
    pub prs: &'a [u64],
    pub all_ready: bool,
    pub dry_run: bool,
    pub local_ci: Option<&'a str>,
    pub max: usize,
    pub no_pull: bool,
}

/// A local CI command as a [`LocalRails`] check.
fn shell_check(cmd: &str) -> impl FnMut(&Path) -> std::result::Result<(), String> + '_ {
    move |dir: &Path| {
        let (shell, flag) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };
        let status = std::process::Command::new(shell)
            .args([flag, cmd])
            .current_dir(dir)
            .status()
            .map_err(|e| format!("could not run `{cmd}`: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("`{cmd}` exited {status}"))
        }
    }
}

// trace:BUG-3046 | ai:codex
pub(crate) fn suggest_train(root: &Path, kind: crate::forge::ForgeKind) -> bool {
    // Best-effort discovery also returns None on error. Keep the old advice then.
    let known = (kind != crate::forge::ForgeKind::None)
        .then_some(kind)
        .or_else(|| crate::forge::checked_forge_kind(root).ok());
    known.is_none_or(|k| forge_refusal(k).is_none())
}

/// Why `aida pr train` refuses forge `kind`, if it does. GitLab's merge-hold
/// gate template has no train mode, so a train MR's server-side gate would
/// check only its own labels, never its members'.
// trace:STORY-1690 | ai:claude
pub(crate) fn forge_refusal(kind: crate::forge::ForgeKind) -> Option<String> {
    use crate::forge::ForgeKind;
    match kind {
        ForgeKind::GitHub => None,
        ForgeKind::GitLab => Some(
            "`aida pr train` supports GitHub only for now: the GitLab merge-hold gate has no \
             train mode, so a train MR's gate could not check its members' holds. Ship GitLab \
             MRs one at a time with `aida pr ship N`."
                .to_string(),
        ),
        ForgeKind::None => Some(
            "`aida pr train` needs a forge (GitHub): a train is tested by CI on a train PR"
                .to_string(),
        ),
    }
}

/// An explicit `aida pr train N...` naming more PRs than `--max` would leave
/// some never attempted, so it is refused up front. `--all-ready` instead
/// leaves the rest for the next train.
// trace:STORY-1690 | ai:claude
pub(crate) fn explicit_over_max_refusal(
    named: usize,
    max: usize,
    all_ready: bool,
) -> Option<String> {
    let max = max.max(1);
    (!all_ready && named > max).then(|| {
        format!(
            "{named} PRs named but --max is {max}: name at most {max}, or raise --max to {named}"
        )
    })
}

/// Keep the first `max` (at least one) of the ordered `members` for this
/// train and return the rest, in order, to wait for the next one.
// trace:TASK-3912 | ai:claude
pub(crate) fn split_bounded_train<T>(members: &mut Vec<T>, max: usize) -> Vec<T> {
    members.split_off(max.max(1).min(members.len()))
}

/// Put `members` in the order the train stacks them on `main`: the fewest
/// files disturbed in the rest first ([`overlap::order`]). `--check` stacks in
/// the same order. trace:STORY-2693 | ai:codex
// trace:TASK-3964 | ai:claude
fn sort_for_stacking(repo: &Path, main: &str, members: &mut [Member]) -> Result<()> {
    let mut files = std::collections::BTreeMap::new();
    for member in members.iter() {
        let range = format!("{main}...{}", member.head);
        let args = ["diff", "--no-renames", "--name-only", "-z", &range, "--"];
        let changed = git_raw(repo, &args)?;
        anyhow::ensure!(
            changed.status.success(),
            "could not read changed files for PR #{}: {}",
            member.pr,
            String::from_utf8_lossy(&changed.stderr)
        );
        let paths = changed.stdout.split(|b| *b == 0).filter(|p| !p.is_empty());
        files.insert(member.pr, paths.map(<[u8]>::to_vec).collect());
    }
    let order = overlap::order(&files);
    members.sort_by_key(|m| order.iter().position(|pr| *pr == m.pr).unwrap());
    Ok(())
}

// Unit tests exercise the actual deadline through the CLI handler.
// trace:BUG-2796 | ai:codex
const POST_LANDING_PULL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(test) { 6 } else { 600 });

/// `aida pr train`.
// trace:STORY-1690 | ai:claude
pub(crate) fn pr_train_handler(opts: &TrainOptions<'_>) -> Result<()> {
    pr_train_handler_with_dispatch_ctx(opts, None)
}

// trace:STORY-1917 | ai:agy
pub(crate) fn pr_train_handler_with_dispatch_ctx(
    opts: &TrainOptions<'_>,
    dispatch_ctx: Option<&crate::gate::dispatch_auth::DispatchExecutionContext>,
) -> Result<()> {
    crate::gate::dispatch_auth::checkpoint(dispatch_ctx, "pr train")?;
    // Flow tests stand in for the rest of the train here, after the real
    // entry check, so a context dropped on the way in still fails them.
    #[cfg(test)]
    if let Some(ctx) = dispatch_ctx {
        let maybe_res = crate::dispatch::dispatch_flow::TEST_FLOW_TRAIN_HOOK
            .with(|cell| cell.borrow_mut().as_mut().map(|hook| hook(opts.prs, ctx)));
        if let Some(res) = maybe_res {
            return res;
        }
    }
    // STORY-1662: a standalone implementer stops at an open PR; the train is
    // a merge path like any other. trace:STORY-1690 | ai:claude
    crate::standalone_implementer::refuse_under_marker("pr train")?;
    let project_root = crate::find_project_root()?;
    let main_worktree = crate::main_worktree_root_from(&project_root);
    crate::landing_preflight::require(&project_root)?;
    crate::landing_preflight::require(&main_worktree)?;
    // A train merges: where the advisor performs merges (review-gated mode),
    // anyone else is refused before a train is built; the merge boundary
    // judges it again for every car. trace:STORY-2905 | ai:claude
    if !opts.dry_run {
        // Fail closed: a landing policy that cannot be read or parsed is
        // never taken as the ci-gated default here.
        let policy = crate::landing_policy::load_checked(&main_worktree).map_err(|why| {
            crate::gate::ship::ShipRefusal::Review.error(format!(
                "this train is not run: the landing policy cannot be established ({why})"
            ))
        })?;
        if let Some(why) = crate::gate::ship::advisor_merge_refusal(
            policy.advisor_merges(),
            crate::gate::seat_authority::current_seat(&main_worktree).as_deref(),
            crate::gate::role_authority::has_integrity_floor_authority(),
            "this train",
        ) {
            return Err(crate::gate::ship::ShipRefusal::Review.error(why));
        }
    }
    // trace:STORY-2857 | ai:codex
    let admission = if opts.dry_run {
        None
    } else {
        // A manual train waits a bounded time for the auto-train to yield.
        // trace:BUG-2703 | ai:claude
        crate::admission_owner::manual_train_admission(
            &main_worktree,
            ADVISOR_LOOP.with(std::cell::Cell::get),
            opts.prs, // trace:BUG-2771 | ai:claude
        )?
    };
    let kind = crate::forge::resolve_forge_kind(&project_root);
    if let Some(why) = forge_refusal(kind) {
        anyhow::bail!(why);
    }
    // trace:BUG-2750 | ai:codex
    if !opts.dry_run {
        store_refresh::pre_pass(&main_worktree);
    }
    let forge = crate::forge::forge_for(&project_root);
    let base = crate::gate::review_carryover::protected_base(&main_worktree)
        .map_err(|e| anyhow::anyhow!("could not read origin's default branch: {}", e.reason()))?;
    let journal_dir = main_worktree.join(".aida/train");
    // Resolve the requested set before journal recovery. trace:BUG-2547 | ai:codex
    let backoff = if opts.all_ready && ADVISOR_LOOP.with(std::cell::Cell::get) {
        crate::forge::watcher_backoff(&project_root, kind, None)
    } else {
        None
    };
    let mut candidates: Vec<u64> = if let Some(reason) = &backoff {
        eprintln!("auto-train: skipping candidate discovery: {reason}");
        Vec::new()
    } else if opts.all_ready {
        let mut ids: Vec<u64> = forge
            .list_changes(crate::forge::ChangeFilter {
                base: Some(base.clone()),
                open_only: true,
            })?
            .into_iter()
            .filter(|c| !c.branch.starts_with(BRANCH_PREFIX))
            .map(|c| c.id)
            .collect();
        ids.sort_unstable();
        ids
    } else {
        opts.prs.to_vec()
    };
    // A low-budget back-off never widens recovery: it skips it, so no stale
    // journal resumes and no forge call is spent. trace:BUG-2735 | ai:claude
    let requested = recovery_request(backoff.is_some(), &candidates);
    let recovered = if opts.dry_run || !journal::recovery_needed(&journal_dir)? {
        Outcome::default()
    } else if let Some(requested) = requested {
        // Recovery mutates the journal; discovery and eligibility never hold it.
        let _recovery_lock = journal::lock(&journal_dir)?;
        // Recovery may publish the retained train before fresh selection.
        // trace:BUG-2650 | ai:codex
        let recovery_members: Vec<u64> = journal::entries(&journal_dir)?
            .into_iter()
            .filter(|entry| entry.step != journal::Step::Done && entry.matches(requested))
            .flat_map(|entry| entry.train.cars.into_iter().map(|car| car.member.pr))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let _recovery_reviews =
            crate::review_watch::train_members(&main_worktree, &recovery_members)?;
        // The retained train's cars are claimed for it again before anything
        // resumes; a car another hand holds refuses the recovery.
        // trace:STORY-2905 | ai:claude
        let _recovery_claims =
            crate::gate::merge_claim::claim_all(&main_worktree, &recovery_members).map_err(
                |why| {
                    crate::gate::ship::ShipRefusal::Review
                        .error(format!("the retained train is not resumed: {why}"))
                },
            )?;
        let mut ports = LiveTrainForge {
            project_root: project_root.clone(),
            main_worktree: main_worktree.clone(),
            base: base.clone(),
            forge: forge.as_ref(),
            named: false,
            dispatch_ctx,
            dispatch_abort: None,
        }
        .for_recovery(opts);
        ForgeRails::new(&mut ports, uuid::Uuid::new_v4().to_string())
            .with_journal(&journal_dir)
            .resume_for(Some(requested))?
    } else {
        Outcome::default()
    };
    if report_automatic_idle(
        opts.all_ready,
        &candidates,
        &recovered,
        std::io::stdout().lock(),
    )? {
        return Ok(());
    }
    filter_recovered_candidates(&mut candidates, &recovered)?;
    if let Some(why) = explicit_over_max_refusal(candidates.len(), opts.max, opts.all_ready) {
        anyhow::bail!(why);
    }
    println!(
        "merge train onto `{base}`: gating {} PR(s){}",
        candidates.len(),
        if opts.dry_run { " (dry run)" } else { "" }
    );
    // BUG-2220: the merge lease serializes landings but never stopped a
    // second train from carrying a PR already riding a live one — wasted CI
    // and a confused "who landed it". Read the live trains once and refuse
    // such candidates, naming the other train. trace:BUG-2220 | ai:claude
    let (open_trains, leased_trains, abandoned) = live_trains(&main_worktree)?;
    // BUG-2412: a train PR whose owning process died (a killed or timed-out
    // `aida pr train`) would otherwise block its riders forever. Close it so
    // its members ride this train. trace:BUG-2412 | ai:claude
    for (train, branch, owner) in &abandoned {
        close_abandoned_train(&main_worktree, *train, branch, owner, opts.dry_run)?;
    }
    let holds = if ADVISOR_LOOP.with(std::cell::Cell::get) {
        promotion::enabled_store(&main_worktree)?
    } else {
        None
    };
    let mut members = Vec::new();
    let mut refused = Vec::new();
    for pr in promotion::automatic_candidates(holds.as_deref(), candidates, std::io::stderr()) {
        let pr = pr?;
        crate::gate::dispatch_auth::checkpoint(dispatch_ctx, "pr train")?;
        // The fixture records which candidates reach the member checks.
        #[cfg(test)]
        if TEST_PROMOTION_ADMISSION
            .with_borrow_mut(|prs| prs.as_mut().map(|prs| prs.push(pr)))
            .is_some()
        {
            continue;
        }
        let mut checks = LiveChecks {
            project_root: &project_root,
            main_worktree: &main_worktree,
            forge: forge.as_ref(),
            base: &base,
            named: prs_named_on_command_line(opts),
            read_only: false,
            actor_probe: None,
            request_full: !opts.dry_run,
            dry_run: opts.dry_run,
            released_member: None,
        };
        // trace:TASK-3917 | ai:claude
        match admit_member(
            &mut checks,
            &main_worktree,
            &base,
            pr,
            opts,
            (&open_trains, &leased_trains),
            train_closed(&main_worktree, forge.as_ref()),
        )? {
            Ok(m) => {
                println!("  ✓ #{pr} ready at {}: {}", short(&m.head), m.subject);
                members.push(m);
            }
            Err(MemberGateError::Unavailable(reason))
                if ADVISOR_LOOP.with(std::cell::Cell::get) =>
            {
                anyhow::bail!("PR #{pr} admission evidence unavailable: {reason}");
            }
            Err(error) => {
                let reason = error.reason();
                println!("  ✗ #{pr} not eligible: {reason}");
                refused.push(Ejected { pr, reason });
            }
        }
    }
    // Lock candidates before truncation so blocked members cannot consume a
    // bounded train's slots. The locks prevent reservations through publication.
    // trace:BUG-2650 | ai:codex
    let mut review_ejected = Vec::new();
    let mut member_reviews = if opts.dry_run || members.is_empty() {
        Vec::new()
    } else {
        let (locks, ejected) = crate::review_watch::select_train_members(
            &main_worktree,
            &members.iter().map(|m| m.pr).collect::<Vec<_>>(),
            opts.all_ready,
        )?;
        for member in &ejected {
            println!("  ✗ #{} ejected: {}", member.pr, member.reason);
        }
        members.retain(|m| !ejected.iter().any(|e| e.pr == m.pr));
        review_ejected = ejected;
        members.iter().map(|m| m.pr).zip(locks).collect::<Vec<_>>()
    };
    // Gate all candidates before choosing a bounded train: waiting approved
    // PRs must contribute to the overlap cost. trace:STORY-2693 | ai:codex
    let main = fetch_base(&main_worktree, &base)?;
    sort_for_stacking(&main_worktree, &main, &mut members)?;
    let waiting: Vec<u64> = split_bounded_train(&mut members, opts.max)
        .iter()
        .map(|m| m.pr)
        .collect();
    member_reviews.retain(|(pr, _)| members.iter().any(|m| m.pr == *pr));
    if !waiting.is_empty() {
        let list: Vec<String> = waiting.iter().map(|p| format!("#{p}")).collect();
        println!(
            "  {} PR(s) wait for the next train (--max {}): {}",
            waiting.len(),
            opts.max,
            list.join(", ")
        );
    }
    // trace:STORY-2857 | ai:codex
    let journal_lock = if opts.dry_run || members.is_empty() {
        None
    } else {
        Some(journal::lock(&journal_dir)?)
    };
    let mut warnings = Vec::new();
    let mut dispatch_abort: Option<String> = None;
    // Cars another merge hand holds stay off this train (STORY-2905).
    let mut claim_ejected: Vec<Ejected> = Vec::new();
    let mut outcome = if opts.dry_run {
        // trace:TASK-3653 | ai:codex
        let ledger = regen::ledger_gate(&project_root);
        let built = build_with(&main_worktree, &main, &members, ledger)?;
        println!(
            "\nplan: {} car(s) on {} → train tip {}",
            built.cars.len(),
            short(&built.base),
            short(&built.tip)
        );
        for c in &built.cars {
            println!(
                "  #{} {} patch-id {} — {}",
                c.member.pr,
                short(&c.commit),
                short(&c.patch_id),
                c.member.subject
            );
        }
        for d in &built.dropped {
            println!("  dropped #{}: {}", d.pr, d.reason);
        }
        let Some(cmd) = opts.local_ci else {
            println!("\ndry run: nothing pushed, opened or merged.");
            return Ok(());
        };
        println!("\nsimulating with the local check `{cmd}` (nothing leaves this clone):");
        let mut rails = LocalRails {
            repo: main_worktree.clone(),
            main,
            ledger,
            initial_plan: Some(built),
            check: Box::new(shell_check(cmd)),
            history: Vec::new(),
        };
        drive(&mut rails, members)?
    } else {
        let mut ports = LiveTrainForge {
            project_root: project_root.clone(),
            main_worktree: main_worktree.clone(),
            base: base.clone(),
            forge: forge.as_ref(),
            named: prs_named_on_command_line(opts),
            dispatch_ctx,
            dispatch_abort: None,
        };
        // One merge hand per PR: the train claims each car it boards and
        // holds the claims until it returns; a car another hand holds (a
        // ship or drain merging it now) is not boarded. trace:STORY-2905 | ai:claude
        let (car_claims, members, refused) =
            crate::gate::merge_claim::board(&main_worktree, members, |m: &Member| {
                (m.pr, m.head.clone())
            });
        claim_ejected.extend(
            refused
                .into_iter()
                .map(|(pr, reason)| Ejected { pr, reason }),
        );
        let heads: Vec<(u64, String)> = members.iter().map(|m| (m.pr, m.head.clone())).collect();
        let mut rails = ForgeRails::new(&mut ports, uuid::Uuid::new_v4().to_string())
            .with_journal(&journal_dir);
        let outcome = drive(&mut rails, members)?;
        drop(car_claims);
        warnings = std::mem::take(&mut rails.warnings);
        dispatch_abort = ports.dispatch_abort.take();
        // Routed after the rails release the forge ports. trace:BUG-2777 | ai:claude
        let mut router = LiveDriftRouter {
            ports: &mut ports,
            abort: &mut dispatch_abort,
            main: &main,
        };
        route_drift_ejections(
            &main_worktree,
            &outcome.ejected,
            &heads,
            &mut router,
            &mut warnings,
        );
        outcome
    };
    // trace:BUG-2767 | ai:claude
    if !opts.dry_run {
        for (pr, head, train) in outcome.culprits.iter().chain(&recovered.culprits) {
            if let Err(e) = culprit::record(&main_worktree, *pr, head, *train) {
                warnings.push(format!("could not record #{pr} as a train culprit: {e:#}"));
            }
        }
    }
    drop(member_reviews);
    drop(admission);
    drop(journal_lock);
    outcome.ejected.extend(review_ejected);
    outcome.ejected.extend(claim_ejected);
    outcome.landed.extend(recovered.landed);
    outcome.ejected.extend(recovered.ejected);
    outcome.ci_runs += recovered.ci_runs;
    println!(
        "\n{} landed, {} ejected, {} CI run(s){}",
        outcome.landed.len(),
        outcome.ejected.len(),
        outcome.ci_runs,
        if opts.dry_run { " (simulated)" } else { "" }
    );
    for (pr, commit) in &outcome.landed {
        println!("  landed #{pr} ({})", short(commit));
    }
    for e in &outcome.ejected {
        println!("  ejected #{}: {}", e.pr, e.reason);
    }
    for w in &warnings {
        println!("  warning: {w}");
    }
    if !opts.dry_run && !outcome.landed.is_empty() {
        complete_landed_specs(&main_worktree, &outcome.landed);
    }
    if !opts.dry_run && !outcome.landed.is_empty() && !opts.no_pull {
        let mut pull = std::process::Command::new(crate::pr_cmd::pr_ship_post_merge_aida_exe());
        pull.arg("pull").current_dir(&main_worktree);
        crate::landing_preflight::prepare_pull(&mut pull);
        if let Err(error) = journal::post_landing_pull(pull, POST_LANDING_PULL_TIMEOUT) {
            eprintln!("  warning: post-landing pull: {error:#}; run `aida pull` by hand");
        }
    }
    if let Some(error) = &outcome.error {
        println!("  the train stopped early: {error}");
    }
    // trace:STORY-1917 trace:TASK-2344 | ai:claude
    if let Some(why) = dispatch_abort {
        return Err(dispatch_aborted(&why));
    }
    // A paused train must also fail under --all-ready.
    // trace:BUG-2423 | ai:codex
    if let Some(error) = &outcome.error {
        anyhow::bail!("the train stopped early: {error}");
    }
    let not_landed = refused.len() + outcome.ejected.len();
    if not_landed > 0 && !opts.all_ready {
        let reasons: Vec<String> = refused
            .iter()
            .chain(outcome.ejected.iter())
            .map(|e| format!("#{}: {}", e.pr, e.reason))
            .collect();
        anyhow::bail!(
            "{not_landed} PR(s) were not landed ({})",
            reasons.join("; ")
        );
    }
    Ok(())
}

/// STORY-3006: complete the landed commits' trailer specs at merge, through
/// the scanner `aida pull` runs; the advisor-loop train never pulls. A failure
/// warns, and the next `aida pull` scans the same commits.
// trace:STORY-3006 | ai:claude
pub(crate) fn complete_landed_specs(main_worktree: &Path, landed: &[(u64, String)]) {
    if !crate::db_reconcile::auto_bump_enabled() {
        return;
    }
    let shas: Vec<String> = landed.iter().map(|(_, sha)| sha.clone()).collect();
    let store_path = main_worktree.join(".aida-store");
    let storage = crate::Storage::new(&store_path);
    match crate::db_reconcile::complete_landed_commits(main_worktree, &store_path, &storage, &shas)
    {
        Ok((flips, _)) => {
            for flip in &flips {
                println!(
                    "  completed {} at merge ({})",
                    flip.spec_id,
                    short(&flip.sha)
                );
            }
        }
        Err(e) => eprintln!(
            "  warning: could not complete the landed specs ({e:#}); the next `aida pull` will"
        ),
    }
}

/// A culprit hold refuses a swept-in PR at the head that was red; naming the
/// PR on the command line is the operator's recorded clearance.
// trace:BUG-2767 | ai:claude
fn culprit_admission(root: &Path, opts: &TrainOptions, m: &Member) -> Result<Option<String>> {
    // Naming a drifted head does not clear it: print the route. trace:BUG-2777 | ai:claude
    if let Some(why) = culprit::drift_hold(root, m.pr, &m.head) {
        return Ok(Some(why));
    }
    if !prs_named_on_command_line(opts) {
        return Ok(culprit::hold(root, m.pr, &m.head));
    }
    if opts.dry_run {
        return Ok(None);
    }
    let by = format!(
        "{} (named on `aida pr train`)",
        crate::kernel::current_user_id(None)
    );
    if culprit::clear(root, m.pr, &m.head, &by)? {
        println!(
            "  #{} culprit hold cleared at {} by {by}",
            m.pr,
            short(&m.head)
        );
    }
    Ok(None)
}

#[cfg(test)]
#[path = "tests/story_1690_train_tests.rs"]
mod tests;

// trace:STORY-3006 | ai:claude
#[cfg(test)]
#[path = "tests/story_3006_complete_at_merge_tests.rs"]
mod story_3006_complete_at_merge_tests;

// Automatic services use a stricter member contract than explicit trains:
// authoritative approval coverage and no mandate hold release. Protected fast
// policy may prove carry-over; strict policy requires an exact-head approval.
// The guard is scoped to this thread and cleared even on error/unwind.
// trace:STORY-2691 | ai:codex
thread_local! { static ADVISOR_LOOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
#[cfg(test)]
thread_local! { static TEST_PROMOTION_ADMISSION: std::cell::RefCell<Option<Vec<u64>>> = const { std::cell::RefCell::new(None) }; }
pub(crate) fn advisor_train_handler() -> Result<()> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ADVISOR_LOOP.with(|v| v.set(false));
        }
    }
    ADVISOR_LOOP.with(|v| v.set(true));
    let _reset = Reset;
    // `[landing] max_prs_per_train` bounds the automatic train only; an
    // explicit `aida pr train` keeps its own --max. trace:TASK-3912 | ai:claude
    let main_worktree = crate::main_worktree_root_from(&crate::find_project_root()?);
    let max = crate::landing_policy::load_reporting(&main_worktree).auto_train_max();
    pr_train_handler(&TrainOptions {
        prs: &[],
        all_ready: true,
        dry_run: false,
        local_ci: None,
        max,
        no_pull: true,
    })
}

// trace:STORY-2688 | ai:codex
pub(crate) fn pr_state_members(root: &Path) -> Result<Vec<u64>> {
    journal::pr_state_members(&root.join(".aida/train"))
}

pub(crate) fn display_journals(root: &Path) -> (Vec<journal::Entry>, bool) {
    journal::peek_display(&root.join(".aida/train"))
}

// trace:BUG-2547 | ai:codex
pub(crate) fn abandon_journal(name: &str) -> Result<()> {
    let root = crate::find_project_root()?;
    let main = crate::main_worktree_root_from(&root);
    journal::abandon(&main.join(".aida/train"), name)
}

/// `aida pr train --sweep [--dry-run]`.
// trace:BUG-2789 | ai:claude
pub(crate) fn sweep_journals(dry_run: bool) -> Result<()> {
    let root = crate::find_project_root()?;
    let main = crate::main_worktree_root_from(&root);
    let forge = crate::forge::forge_for(&root);
    let swept = journal::sweep(&main.join(".aida/train"), dry_run, &|pr| {
        match crate::forge_confirmation::metadata_for(
            &main,
            forge.as_ref(),
            pr,
            &mut crate::network_retry::NoopSink,
            |_| false,
        ) {
            crate::forge_observed::Observed::Known(m) => Some(m.state),
            _ => None,
        }
    })?;
    if swept.is_empty() {
        println!("No train journal to retire.");
    } else if dry_run {
        println!(
            "Dry run: rerun without --dry-run to retire {} journal(s).",
            swept.len()
        );
    }
    Ok(())
}

// trace:BUG-2618 | ai:codex
pub(crate) fn pr_head_pins(root: &Path, pr: u64) -> Result<Vec<String>> {
    Ok(pr_head_pin_journals(root, pr)?
        .into_iter()
        .map(|(train, _)| train)
        .collect())
}

/// [`pr_head_pins`] with each pinning train's journal file name, the name
/// `aida pr train --abandon` takes to release it.
// trace:STORY-2905 | ai:claude
pub(crate) fn pr_head_pin_journals(root: &Path, pr: u64) -> Result<Vec<(String, String)>> {
    let mut pins = Vec::new();
    for (path, entry) in journal::peek(&root.join(".aida/train"))? {
        if entry.train.cars.iter().any(|c| c.member.pr == pr)
            && !entry.completed_members.contains(&pr)
            && !entry.rejected.iter().any(|r| r.pr == pr)
        {
            let train = match entry.change_id {
                Some(id) => format!("{} (PR #{id})", entry.branch),
                None => entry.branch.clone(),
            };
            let file = path.file_name().map_or_else(
                || path.display().to_string(),
                |f| f.to_string_lossy().into_owned(),
            );
            pins.push((train, file));
        }
    }
    Ok(pins)
}

// trace:STORY-2857 | ai:codex
pub(crate) fn admission_train_running(root: &Path) -> Result<bool> {
    journal::lock_held(&root.join(".aida/train"))
}

/// Whether a journaled train awaits recovery: the auto-train's unclaimed
/// pre-scan must then run its pass. trace:BUG-2769 | ai:claude
pub(crate) fn automatic_recovery_needed(root: &Path) -> Result<bool> {
    journal::recovery_needed(&root.join(".aida/train"))
}

/// The auto-train pre-scan's judge: [`admit_member`] exactly as the
/// automatic pass applies it, read-only (no ledger answer, no ownership
/// write, no culprit clearance). Loading it reads the live trains once.
// trace:TASK-3917 | ai:claude
pub(crate) struct AutomaticPrescan {
    project_root: PathBuf,
    main_worktree: PathBuf,
    base: String,
    forge: Box<dyn crate::forge::Forge>,
    open: Vec<(u64, Option<Vec<(u64, String)>>)>,
    leased: Vec<(u64, Option<Vec<(u64, String)>>)>,
    /// Abandoned trains the pass would close, freeing their riders.
    pub abandoned: bool,
}
impl AutomaticPrescan {
    /// `None` where no automatic train runs: the forge is not supported.
    pub(crate) fn load(project_root: &Path) -> Result<Option<Self>> {
        if forge_refusal(crate::forge::resolve_forge_kind(project_root)).is_some() {
            return Ok(None);
        }
        let main_worktree = crate::main_worktree_root_from(project_root);
        let base = crate::gate::review_carryover::protected_base(&main_worktree).map_err(|e| {
            anyhow::anyhow!("could not read origin's default branch: {}", e.reason())
        })?;
        let (open, leased, abandoned) = live_trains(&main_worktree)?;
        Ok(Some(Self {
            forge: crate::forge::forge_for(project_root),
            project_root: project_root.to_path_buf(),
            main_worktree,
            base,
            open,
            leased,
            abandoned: !abandoned.is_empty(),
        }))
    }

    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    pub(crate) fn admits(&self, pr: u64) -> std::result::Result<(), MemberGateError> {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                ADVISOR_LOOP.with(|v| v.set(self.0));
            }
        }
        let _restore = Restore(ADVISOR_LOOP.with(|v| v.replace(true)));
        let opts = TrainOptions {
            prs: &[],
            all_ready: true,
            dry_run: true,
            local_ci: None,
            max: 10,
            no_pull: true,
        };
        let mut checks = LiveChecks {
            project_root: &self.project_root,
            main_worktree: &self.main_worktree,
            forge: self.forge.as_ref(),
            base: &self.base,
            named: false,
            read_only: true,
            actor_probe: None,
            request_full: false,
            dry_run: false,
            released_member: None,
        };
        admit_member(
            &mut checks,
            &self.main_worktree,
            &self.base,
            pr,
            &opts,
            (&self.open, &self.leased),
            train_closed(&self.main_worktree, self.forge.as_ref()),
        )
        .map_err(|e| MemberGateError::Unavailable(format!("{e:#}")))?
        .map(|_| ())
    }
}

// trace:STORY-2905 | ai:claude
#[cfg(test)]
#[path = "tests/story_2905_train_pin_claim_tests.rs"]
mod story_2905_train_pin_claim_tests;

// BUG-2745: the train's mandate cover reads a verdict auto-release as a
// recorded clearance. trace:BUG-2745 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2745_verdict_release_tests.rs"]
mod bug_2745_verdict_release_tests;

// trace:STORY-3181 | ai:codex
#[cfg(test)]
#[path = "tests/story_3181_drive_lane_tests.rs"]
mod story_3181_drive_lane_tests;
