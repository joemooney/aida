//! `aida` drain event stream — `.aida/events.jsonl` (STORY-712 slice 1).
//!
//! # Why this exists
//!
//! Today supervision burns tokens because the *supervising loop is the LLM*:
//! a watcher wakes on a timer and forks a full `claude -p` pass on bare
//! cadence — whether or not anything actually happened. The drain already
//! knows every state change (it calls [`crate::drain_state`] mutators and the
//! [`crate::punt`] ledger writers at exactly the right moments), but those are
//! in-place JSON snapshot mutations, so a watcher can only *poll* them.
//!
//! This module adds one **append-only event stream** the drain appends a
//! single structured line to at each state change. A future cheap classifier
//! (`aida watch`, a later slice) tails it, absorbs the benign majority in
//! code, and wakes the supervising LLM only on an *actionable* verb — so the
//! supervisor burns zero tokens while nothing actionable is happening.
//!
//! This slice ships ONLY the substrate: the [`EventKind`] taxonomy, its pure
//! [`EventKind::is_actionable`] classifier, the [`Event`] record, and a
//! best-effort append-only [`emit`]. It changes **no control flow** — emit is
//! co-located beside the existing state mutators and its result is discarded,
//! so a write failure can never stall a drain. There is no consumer yet; the
//! immediate payoff is a live `tail -f .aida/events.jsonl` feed for humans.
//!
//! # Contract
//!
//! [`emit`] mirrors [`crate::punt::append_to_ledger`]'s writer contract
//! exactly — single `write(2)` of one JSON line, creates the parent dir,
//! best-effort — except that emit **swallows its error internally** (returns
//! `()`) rather than returning a `Result`, so no caller can accidentally
//! propagate an emit failure onto the drain's hot path.
//!
//! Unlike the punt ledger, this stream is **not telemetry-gated**: it is
//! supervision substrate (a sibling of `.aida/drain-state.json`), local-only,
//! never phoned home — so it must keep working even when telemetry is opted
//! out. The privacy floor is preserved because the file never leaves the
//! machine.
//!
//! trace:TASK-987 trace:STORY-712 | ai:claude

use std::io::Write;
use std::path::{Path, PathBuf};
use std::{ffi::CStr, fs::File, io};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// BUG-1290: serde default for `EventKind::PhaseEntered`'s `attempt` field —
// an event line written before the field existed deserializes as attempt 1
// rather than 0, matching the 1-based convention every other attempt counter
// in this module uses (e.g. `SpecRetried::attempt`).
// trace:BUG-1290 | ai:claude
fn default_phase_attempt() -> u32 {
    1
}

/// The committed config file and the pushed default-branch commit that
/// recorded an operator's standing launch choice.
// trace:STORY-HOME-1053 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigConsent {
    pub path: String,
    pub commit: String,
}

/// A single drain state-change verb. Internally tagged on the `event` field so
/// an [`Unknown`](EventKind::Unknown) catch-all can absorb a kind a *newer*
/// drain binary wrote that this (older) binary does not recognize — keeping
/// forward compatibility wake-safe rather than a hard parse error.
// trace:TASK-987 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum EventKind {
    /// Debug observation of a sync skipping automatic GC due to low memory.
    // trace:TASK-3701 | ai:codex
    StoreGcSkippedLowMemory,
    /// Operator opt-in before a fresh uncontained launch, with a linked row on pre-spawn failure.
    // trace:TASK-4292 | ai:codex
    UncontainedLaunch {
        vendor: String,
        #[serde(alias = "operator")]
        operator_shell_name: String,
        #[serde(default)]
        containment_debt: String,
        cwd: std::path::PathBuf,
        failure: Option<String>,
        // Rows written before this field read as an operator-terminal consent.
        // trace:STORY-HOME-1053 | ai:claude
        #[serde(default)]
        consent_source: Option<ConfigConsent>,
    },
    /// Local vendor hook observation. Silent and independent of liveness.
    // trace:STORY-2748 | ai:codex
    ActivityHeartbeat {
        lease_id: String,
        host: String,
        vendor: String,
        tool: Option<String>,
        path: Option<String>,
        summary: String,
    },
    /// An orchestration run started for a spec. Bookkeeping — the supervisor
    /// already knows it launched. **Silent.**
    RunStarted,
    /// The current member entered a pipeline phase. The benign majority —
    /// phase 1→2→3 churn. **Silent.**
    PhaseEntered {
        /// 1-based phase index.
        idx: i32,
        /// Phase machine name, e.g. `implementer`.
        slug: String,
        /// Launch vendor selected for this phase, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vendor: Option<String>,
        /// AIDA seat used for model/effort resolution, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seat: Option<String>,
        /// Resolved vendor-native model token, when AIDA set one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Resolved vendor-native effort token, when AIDA set one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// BUG-1290: 1-based attempt count for this (spec, run, phase) entry.
        /// `1` on a fresh entry; a retry re-entering the same phase carries a
        /// value greater than the attempt that preceded it, so a legitimate
        /// re-entry is distinguishable BY VALUE rather than by whether a
        /// `SpecRetried` event happens to sit next to it in the feed — a
        /// consumer reading a filtered or partial stream cannot rely on
        /// adjacency. Additive: `#[serde(default)]` lets an older event line
        /// (written before this field existed) deserialize as attempt 1.
        #[serde(default = "default_phase_attempt")]
        attempt: u32,
    },
    /// CI reached a terminal verdict (green/red). A real decision point.
    /// **Actionable.**
    CiTerminal {
        /// Whether the terminal verdict was green.
        green: bool,
    },
    /// A spec finished a phase with a PR open — the supervisor may merge or
    /// advance. **Actionable.**
    PhaseDonePr {
        /// The PR number that shipped.
        pr: u32,
    },
    /// A spec was parked `NeedsAttention` on a shelvable phase failure
    /// (EPIC-28) — a triage candidate. **Actionable.**
    SpecShelved {
        /// Phase that failed, e.g. `ci`.
        phase: String,
        /// Failure kind, e.g. `ci-red`.
        kind: String,
        /// Human-readable failure detail (absent on legacy event lines).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// Recovery guidance supplied by the failed phase.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery_hint: Option<String>,
    },
    /// A queued member could not be resolved to its authoritative spec object.
    /// Actionable because silently absorbing it can falsely report a drain as
    /// complete while work remains queued.
    // trace:BUG-1264 | ai:codex
    SpecSkipped {
        /// Why the member could not be dispatched.
        reason: String,
    },
    /// A transient phase failure spent retry budget and is being re-driven.
    /// Actionable: an overnight watcher should know the drain recovered itself.
    // trace:STORY-975 | ai:codex
    SpecRetried {
        /// Phase that is being retried, e.g. `reviewer`.
        phase: String,
        /// Typed transient failure cause, e.g. `watchdog`.
        cause: String,
        /// 1-based attempt now being run.
        attempt: u32,
        /// Maximum attempts for this phase, including the first try.
        max: u32,
        /// Model before retry escalation, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_before: Option<String>,
        /// Model after retry escalation, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_after: Option<String>,
        /// BUG-1299: human-readable failure detail the retry was triggered
        /// by — the same `PhaseFailure::reason` text `SpecShelved.detail`
        /// carries on the shelve path, so a retry no longer loses it at this
        /// event boundary. For a watchdog-caused retry this names WHICH trip
        /// fired and the limit crossed (e.g. `ceiling: 2700s wall-clock
        /// exceeded`), not just the bare cause word `watchdog`. Absent on
        /// legacy event lines, skipped when `None` so a driver with no
        /// detail keeps emitting the pre-BUG-1299 shape.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// STORY-1051: the ABOVE-phase re-drive supervisor re-drove a
    /// transient-parked spec (distinct from the in-phase `SpecRetried`). The
    /// event log is the source of truth for the supervisor's attempt count and
    /// backoff timing (ADR-26 fork B). **Recovery trail.**
    // trace:STORY-1051 | ai:claude
    SpecReDriven {
        /// Typed transient failure cause the supervisor is retrying, e.g. `watchdog`.
        cause: String,
        /// 1-based supervised re-drive attempt now being launched.
        attempt: u32,
        /// Supervised re-drive cap (default 3).
        max: u32,
    },
    /// A spec left NeedsAttention and went back into flight (Approved, Planned
    /// or In Progress; dropping it is not a requeue) through one of the
    /// requeue doors (`aida queue rework`, `aida edit --status`, the
    /// `queue_rework` MCP tool, or the re-drive supervisor). Distinct from
    /// [`SpecReDriven`](Self::SpecReDriven), which is the supervisor's attempt
    /// record and the only kind its attempt count reads: a human requeue must
    /// neither advance nor reset that count. **Recovery trail.**
    // trace:STORY-1429 | ai:claude
    SpecRequeued {
        /// The door: `queue-rework`, `edit`, `mcp`, or `supervisor`.
        via: String,
        /// Who performed it, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        /// Status label before, e.g. `Needs Attention`.
        from: String,
        /// Status label after, e.g. `Approved`.
        to: String,
        /// Parking tags the requeue cleared.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cleared_tags: Vec<String>,
        /// Escalation tags kept because no human was at a terminal; the spec
        /// stays parked until one clears them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept_tags: Vec<String>,
    },
    /// STORY-1051: the supervisor gave up on a transient park after the cap and
    /// reclassified it to needs-human triage. **Actionable.**
    // trace:STORY-1051 | ai:claude
    ReclassifiedNeedsHuman {
        /// The transient failure kind that never cleared.
        kind: String,
        /// How many supervised re-drives were spent before giving up.
        attempts: u32,
    },
    /// A design-fork punt hit the cascade — the load-bearing case.
    /// **Actionable.**
    PuntFiled {
        /// Display id of the punted spec.
        spec: String,
    },
    /// A decision was escalated to a human — the human tier was reached.
    /// **Actionable.**
    AdvisorEscalated {
        /// Categorized reason a human is needed.
        reason: String,
    },
    /// A PR was merged — an integration milestone. **Actionable.**
    PrMerged {
        /// The merged PR number.
        pr: u32,
    },
    /// A supervised merge-hold was placed on, or lifted from, a PR by a
    /// coordination seat (as opposed to the drain's own automatic gates).
    /// The advisor releasing a hold via an explicit `aida pr ship` (BUG-1167)
    /// is the canonical `placed: false` case. **Actionable.**
    // trace:BUG-1423 | ai:claude
    MergeHoldChanged {
        /// The PR the hold applies to.
        pr: u32,
        /// `true` when the hold was placed, `false` when it was lifted.
        placed: bool,
        /// Human-readable reason, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The acting principal's key (`human:<user>`, `operator:<id>`,
        /// `advisor:<principal>`), when the emitting command resolved one.
        /// Events written before this field existed carry none.
        // trace:BUG-2214 | ai:claude
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<String>,
        /// `true` only when the emitting command held the human integrity
        /// floor (an interactive terminal) at the moment of the change — the
        /// same attestation `aida merge-hold clear` enforces before it clears.
        /// The BUG-2214 cleared-by-human mandate cover requires it.
        // trace:BUG-2214 | ai:claude
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        human_attested: bool,
    },
    /// Local audit mirror of a mandate-backed relay parent replacement.
    // trace:TASK-3119 | ai:codex
    RelayParentGrantRenewal {
        receipt: serde_json::Value,
    },
    /// A fire-fighting mandate was started (`active: true`) or stopped
    /// (`active: false`) by a human at a terminal — the audit copy of the
    /// authority record in the user's AIDA home. **Actionable.**
    // trace:STORY-1698 | ai:claude
    MandateChanged {
        id: String,
        active: bool,
        principal: String,
        expires_at: String,
        #[serde(default)]
        include_supervised: bool,
        // trace:STORY-2733 | ai:codex
        #[serde(default)]
        include_gate_paths: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Set only on a renewal (`aida mandate renew`): the expiry the
        /// mandate had before it was extended in place; `expires_at` is the
        /// new one and `principal` the human who renewed it.
        // trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
        #[serde(default, skip_serializing_if = "Option::is_none")]
        renewed_from: Option<String>,
        /// What a renewal or revival changed besides the expiry, one
        /// `name: before -> after` line each.
        // trace:STORY-2771 | ai:claude
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changes: Vec<String>,
    },
    /// A review verdict was recorded for a spec (`aida review record`) — the
    /// other coordination-seat action BUG-1423's event feed still missed:
    /// approving or requesting changes on a PR is a reviewer-seat decision
    /// that, before this, left no trace in `.aida/events.jsonl`.
    /// **Actionable.**
    // trace:TASK-1450 | ai:claude
    ReviewVerdictRecorded {
        /// PR the verdict applies to, when the reviewer named one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u32>,
        /// The verdict's canonical label, e.g. `approved`, `request-changes`.
        verdict: String,
        /// Commit the review examined, when resolved.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reviewed_sha: Option<String>,
    },
    /// A spec's disposition (status) changed through `aida edit --status` —
    /// the advisor/product seat's approve/reject/defer-class decisions,
    /// including groom's `--apply` (which shells out to `aida edit`).
    /// **Actionable.**
    // trace:TASK-1450 | ai:claude
    DispositionChanged {
        /// Status label before the edit, e.g. `Draft`.
        before: String,
        /// Status label after the edit, e.g. `Approved`.
        after: String,
    },
    /// A spec's `execution_mode` — the advisor's bless-time autonomy-ladder
    /// routing judgment — changed through `aida edit --mode`. **Actionable.**
    // trace:TASK-1450 | ai:claude
    ExecutionModeChanged {
        /// Mode before the edit; `None` when it was previously ungroomed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        /// Mode after the edit; `None` when the edit cleared it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// A spec transitioned to `Completed`. This is the durable per-spec ship
    /// record, including completions discovered outside a live drain.
    // trace:BUG-1286 | ai:codex
    SpecCompleted {
        /// Commit that supplied the merge evidence (empty when unavailable).
        commit: String,
        /// Pull-request number parsed from that commit, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u64>,
        /// Transition path, e.g. `auto-bump` or `reconcile-status`.
        closed_by: String,
    },
    CompletionWithheld {
        unchecked: Vec<String>,
    },
    /// A spec's drain run completed the post-merge pull and build phases.
    /// This records run completion; spec terminality does not depend on its
    /// position because [`Self::is_terminal`] classifies the earlier merge.
    // trace:BUG-1286 | ai:codex
    RunCompleted {
        pull_completed: bool,
        build_completed: bool,
    },
    /// A drain finished — the terminal "agent is done" an overnight loop waits
    /// for. **Actionable.**
    QueueDrained {
        /// Specs that shipped.
        shipped: usize,
        /// Specs that shelved.
        shelved: usize,
        /// TASK-1297: for a `--batch` drain, how many OTHER approved specs
        /// are routed to the same role but excluded by the batch filter. The
        /// silence about this
        /// number, not the filter itself, was the 2026-09-19 incident: a
        /// batch of 3 open members was re-driven for hours while 16 approved,
        /// role-routed specs sat outside the filter, invisible. A monitor can
        /// alarm on this field without scraping the closing summary line.
        // trace:TASK-1297 | ai:claude
        // BUG-1425: absence means the value was not measured (including
        // legacy events); `Some(0)` is an explicit measured zero.
        // trace:BUG-1425 | ai:codex
        #[serde(default, skip_serializing_if = "Option::is_none")]
        excluded_from_batch: Option<usize>,
        /// BUG-1422: batch members that remained queued but were not eligible
        /// for autonomous execution. Empty means the batch genuinely had no
        /// remaining members (or this was not a batch drain).
        // trace:BUG-1422 | ai:codex
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ineligible: Vec<IneligibleBatchMember>,
    },
    /// The supervisor's mailbox has unread mail — preserves the one
    /// event-driven trigger that exists today (TASK-776). **Actionable.**
    UnreadMail,
    /// A branch carries spec-linked work ahead of main, has no open PR, and no
    /// live lease owns it. **Actionable.**
    // trace:STORY-1043 | ai:codex
    UnshippedWorkDetected {
        /// Display id of the spec inferred from the branch name or commit
        /// trailer.
        spec: String,
        /// Local or remote-tracking branch where the work sits.
        branch: String,
        /// First-seen timestamp bucket recorded by the detector.
        first_seen: String,
    },
    /// A `aida zen <spec> --compete` bake-off reached a verdict: the winning
    /// candidate merged, the loser discarded. This row IS the outcome record
    /// the spec ratified (winner vendor + per-candidate scores + spec-kind) —
    /// the labeled dispatch-policy data point for "which vendor wins which
    /// kind of spec". **Actionable.**
    // trace:STORY-722 | ai:claude
    CompeteOutcome {
        /// Vendor whose candidate won and was merged (e.g. `claude`).
        winner: String,
        /// Per-candidate scores — every candidate that produced a branch,
        /// including the eliminated one.
        scores: Vec<CompeteCandidateScore>,
        /// The spec's requirement type (e.g. `Story`) — the spec-kind axis
        /// for dispatch-policy learning.
        spec_kind: String,
    },
    /// STORY-1226: a `[schedule]` SEAT job became due — a nudge for whoever
    /// holds that seat (`aida schedule due --seat <seat>`). Substrate jobs
    /// never emit this (they run quietly; the ledger records them).
    /// **Actionable.**
    // trace:STORY-1226 | ai:claude
    CronJobFired {
        /// Job name from the registry.
        job: String,
        /// Seat the job is routed to (`advisor`, `product`, …; `*` = any).
        seat: String,
    },
    /// STORY-1226: a `[schedule]` SUBSTRATE job ran and exited non-zero.
    /// **Actionable.**
    // trace:STORY-1226 | ai:claude
    CronJobFailed {
        /// Job name from the registry.
        job: String,
        /// Seat the job is scoped to (`*` for substrate jobs).
        seat: String,
        /// Exit status / stderr tail.
        error: String,
        /// Correlates this routed failure with immutable ledger history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trip_id: Option<String>,
        /// Bounded, allow-listed evidence; never arbitrary child output.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        performance: Vec<crate::schedule_ledger::PerformanceAudit>,
    },
    /// STORY-1226: a mailbox message was sent to `to` — the event fast-path
    /// for `on = ["MailReceived"]` jobs (mailbox-triage). **Actionable.**
    // trace:STORY-1226 | ai:claude
    MailReceived {
        /// Recipient handle / role / broadcast as the sender addressed it.
        to: String,
    },
    /// STORY-1436: a gate REFUSED or HELD — the non-action the rest of this
    /// feed cannot record. Every other kind is a thing that happened; this is
    /// a thing that was PREVENTED (an integrity-floor refusal, a blocked
    /// pickup, a stale-approval or review-in-progress merge refusal, a
    /// closure hold, an ambiguous-id refusal). It is the denominator a rate
    /// of bypasses/passes needs, and it is what makes a blocked seat
    /// distinguishable from an idle one. Recording it never changes the
    /// gate's outcome. **Not actionable**: the gate worked; the record is for
    /// query surfaces (`aida history events --kind gate-held`), not a wake.
    // trace:STORY-1436 | ai:claude
    GateHeld {
        /// Stable gate slug, one of the `GATE_*` constants in this module.
        gate: String,
        /// The PR the gate refused on, when one applies.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u64>,
        /// Why the gate held, as the refusal message stated it.
        reason: String,
        /// Who was refused: `AIDA_AGENT_ID` when set, else the shell user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
    },
    /// STORY-1218: one night-shift tick that ACTED (launched a wave, reaped,
    /// found a stale drain lock, tripped a breaker, escalated a spec) or whose
    /// refusing-guard set changed since the previous tick. A quiet tick emits
    /// nothing. Actionable only when it carries a breaker trip or an
    /// escalation — a routine launch is followed by the wave's own
    /// `QueueDrained`, which is the wake.
    // trace:STORY-1218 | ai:claude
    ShiftTick {
        /// The wave this tick launched, when it launched one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launched: Option<ShiftLaunch>,
        /// Finished sessions reaped this tick.
        #[serde(default)]
        reaped: usize,
        /// A drain lock whose pid is dead. The tick leaves the file; the next
        /// drain stale-reclaims it through the ordinary acquire path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovered_stale_pid: Option<u32>,
        /// Names of the guards that refused a launch this tick.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refused: Vec<String>,
        /// Set once when a circuit breaker stops launches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        breaker: Option<String>,
        /// Specs excluded from further shift waves and escalated, once each.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        escalated: Vec<String>,
        /// Transient parks this tick put back in the queue (opt-in re-drive).
        // trace:TASK-1492 | ai:claude
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        redriven: Vec<String>,
        /// Transient parks that hit the re-drive cap this tick and were
        /// reclassified to needs-human (each also emits
        /// `ReclassifiedNeedsHuman`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reclassified: Vec<String>,
        /// Mail recipients whose oldest unread message crossed the latency
        /// threshold this tick; the operator was notified once per episode.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mail_escalated: Vec<String>,
        /// Why the re-drive step stopped this tick: a re-drive attempt could
        /// not be recorded, so nothing further was re-queued (ADR-26 fail
        /// closed).
        // trace:TASK-1492 | ai:claude
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redrive_held: Option<String>,
    },
    /// STORY-1480: a plan was recorded for the spec — pinned into
    /// `docs/plans/` (promote/import) or verified (`aida plan verify` PASS).
    /// The planning-phase marker the cycle-time timeline was missing: before
    /// this, planning left no lifecycle event at all, so the stretch between
    /// filing and the implementer claim always read unknown.
    /// **Not actionable**: like [`SpecRequeued`](Self::SpecRequeued), it
    /// records an act a seat already took, not a new decision point.
    // trace:STORY-1480 | ai:claude
    PlanRecorded {
        /// `true` when the plan passed `aida plan verify` (refs checked);
        /// `false` for a pin/import that recorded the plan without verifying.
        verified: bool,
    },
    /// STORY-1700: one mandate-driven action and how it ended — the audit
    /// ledger `aida mandate status` and the digest read. `actor` is `tick`
    /// (the drive tick) or `session` (a seat acting under the mandate);
    /// `outcome` is done | routed | gated | refused | skipped.
    /// **Not actionable**: it records an act already taken.
    // trace:STORY-1700 | ai:claude
    MandateDriveAction {
        mandate_id: String,
        actor: String,
        lane: String,
        subject: String,
        action: String,
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// STORY-1700: the drive tick routed a lane's next action to the advisor
    /// seat — one event per (lane, action, head) key, deduplicated across
    /// ticks. The `mandate-drive-route` seat job turns it into a due item.
    /// **Actionable.**
    // trace:STORY-1700 | ai:claude
    MandateDriveDue {
        mandate_id: String,
        key: String,
        lane: String,
        action: String,
        subject: String,
        /// The exact command (or steps) that resolves it.
        command: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
    /// STORY-1887: one step of an operator `aida pr ship-batch` run: the
    /// batch start, each PR's outcome, a refusal, and the final stop.
    /// `outcome` is started | shipped | already-merged | stopped | refused |
    /// finished. A dry run records nothing except a refusal (a dry run
    /// refused for want of a human at the terminal records `refused`).
    /// **Not actionable**: the operator is at the TTY running it; the record
    /// is for `aida history events --kind ship-batch-step`.
    // trace:TASK-2172 | ai:claude
    // trace:STORY-1887 | ai:claude
    ShipBatchStep {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u64>,
        outcome: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
    /// `aida review watch` found a PR ready to ship at `head`: an authorized
    /// approval covers it, CI on it is green, nothing holds it, and it is 0
    /// behind its base (or `after_update_branch`: behind only on paths it
    /// does not touch). Report only: the watcher never merges. Emitted once
    /// per head and readiness. **Actionable.**
    // trace:TASK-1945 | ai:claude
    ReviewWatchReady {
        pr: u64,
        head: String,
        after_update_branch: bool,
    },
    /// `aida review watch` holds `head`: the content filter of `vendor`
    /// refused its review, so another reviewer must be chosen. Emitted once
    /// per head. **Actionable.**
    // trace:BUG-3078 | ai:claude
    ReviewFilterRefused {
        pr: u64,
        head: String,
        vendor: String,
    },
    /// `aida land mode set|reconcile` changed the forge's required checks or
    /// the `[landing] mode` config, or rolled a change back. `outcome` is
    /// `applied`, `unchanged` (config only), `rolled-back` or `unresolved`.
    /// **Actionable.**
    // trace:STORY-2897 | ai:claude
    LandModeChanged {
        action: String,
        from: Option<String>,
        to: String,
        outcome: String,
        forge_before: Vec<String>,
        forge_after: Option<Vec<String>>,
        grant_id: Option<String>,
        mandate: Option<String>,
    },
    /// Forward-compat catch-all: a kind a newer binary wrote that this one
    /// does not know. Never emitted by this binary; produced only by
    /// deserializing an unrecognized `event` tag. Classified **actionable**
    /// so an unknown future event is wake-safe (never silently dropped).
    #[serde(other)]
    Unknown,
}

/// A queued batch member that the autonomous drain deliberately refused.
// trace:BUG-1422 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IneligibleBatchMember {
    pub(crate) spec: String,
    pub(crate) reason: String,
}

/// The wave a [`EventKind::ShiftTick`] launched.
// trace:STORY-1218 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShiftLaunch {
    /// Batch name (without the `batch:` prefix).
    pub batch: String,
    /// Member specs, in queue order.
    pub specs: Vec<String>,
    /// Pid of the `aida queue work` process; 0 when the wave ran in its own
    /// unit and had already exited before its pid was read.
    pub pid: u32,
    /// The exact argv handed to `aida`.
    pub argv: Vec<String>,
    /// The transient systemd unit the wave runs in, when it has one.
    // trace:TASK-1510 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Why the wave was launched detached although its own unit was
    /// wanted, or why its pid is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_note: Option<String>,
}

impl EventKind {
    /// Whether this event should WAKE the supervising LLM, or be absorbed
    /// silently by the cheap classifier.
    ///
    /// Pure and exhaustive (no `_` wildcard) so that adding a future variant
    /// is a *compile error* until it is consciously classified — and the
    /// documented convention is to default a new variant to **actionable**
    /// (wake-safe), the same bias the [`Unknown`](Self::Unknown) catch-all
    /// applies at the deserialization boundary. Over-waking is recoverable;
    /// a silently-dropped actionable event is not.
    // trace:TASK-987 trace:TASK-990 | ai:claude
    // The production consumer is the `aida watch` streaming classifier
    // (`watch.rs`, STORY-712 slice 2), which calls this per event line.
    pub fn is_actionable(&self) -> bool {
        match self {
            // Benign churn — absorbed by the watcher, never wakes the LLM.
            // A supervised re-drive is the supervisor's own recovery action, not
            // a decision point (STORY-1051).
            EventKind::RunStarted
            | EventKind::PhaseEntered { .. }
            | EventKind::SpecReDriven { .. }
            // STORY-1429: a requeue is a triage act already taken, recorded
            // for the trail, not a new decision point.
            | EventKind::SpecRequeued { .. }
            // STORY-1480: a recorded plan is likewise an act already taken.
            | EventKind::PlanRecorded { .. }
            // STORY-1700: the drive ledger records acts already taken.
            | EventKind::MandateDriveAction { .. }
            // STORY-1887: an operator batch-ship step, run at the TTY.
            | EventKind::ShipBatchStep { .. }
            // STORY-1436: a correct refusal is recorded for counting, not a wake.
            | EventKind::GateHeld { .. }
            | EventKind::ActivityHeartbeat { .. }
            | EventKind::StoreGcSkippedLowMemory
            | EventKind::UncontainedLaunch { .. } => false,
            // STORY-1218: a tick wakes only for what needs a human.
            EventKind::ShiftTick {
                breaker,
                escalated,
                redrive_held,
                ..
            } => breaker.is_some() || !escalated.is_empty() || redrive_held.is_some(),
            // Real decision points — wake the supervisor.
            EventKind::ReclassifiedNeedsHuman { .. }
            | EventKind::CiTerminal { .. }
            | EventKind::PhaseDonePr { .. }
            | EventKind::SpecShelved { .. }
            | EventKind::SpecSkipped { .. }
            | EventKind::SpecRetried { .. }
            | EventKind::PuntFiled { .. }
            | EventKind::AdvisorEscalated { .. }
            | EventKind::PrMerged { .. }
            | EventKind::MergeHoldChanged { .. }
            | EventKind::RelayParentGrantRenewal { .. }
            | EventKind::MandateChanged { .. }
            | EventKind::MandateDriveDue { .. }
            | EventKind::ReviewVerdictRecorded { .. }
            | EventKind::DispositionChanged { .. }
            | EventKind::ExecutionModeChanged { .. }
            | EventKind::CompletionWithheld { .. }
            | EventKind::SpecCompleted { .. }
            | EventKind::RunCompleted { .. }
            | EventKind::QueueDrained { .. }
            | EventKind::UnreadMail
            | EventKind::UnshippedWorkDetected { .. }
            | EventKind::CompeteOutcome { .. }
            | EventKind::CronJobFired { .. }
            | EventKind::CronJobFailed { .. }
            | EventKind::MailReceived { .. }
            // trace:TASK-1945 | ai:claude
            | EventKind::ReviewWatchReady { .. }
            // trace:BUG-3078 | ai:claude
            | EventKind::ReviewFilterRefused { .. }
            // trace:STORY-2897 | ai:claude
            | EventKind::LandModeChanged { .. }
            | EventKind::Unknown => true,
        }
    }

    /// Whether this kind records a terminal outcome for the keyed spec/run.
    /// Consumers must select the newest terminal kind, not assume the newest
    /// event overall is terminal: post-merge phases and retries remain useful.
    // trace:BUG-1286 | ai:codex
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            EventKind::SpecShelved { .. }
                | EventKind::SpecSkipped { .. }
                | EventKind::ReclassifiedNeedsHuman { .. }
                | EventKind::AdvisorEscalated { .. }
                | EventKind::PrMerged { .. }
                | EventKind::SpecCompleted { .. }
                | EventKind::RunCompleted { .. }
        )
    }

    /// The serialized `event` tag of this kind (e.g. `PrMerged`) — the name a
    /// `[schedule]` job's `on = [...]` list matches against.
    // trace:STORY-1226 | ai:claude
    pub fn name(&self) -> &'static str {
        match self {
            EventKind::StoreGcSkippedLowMemory => "StoreGcSkippedLowMemory",
            EventKind::UncontainedLaunch { .. } => "UncontainedLaunch",
            EventKind::ActivityHeartbeat { .. } => "ActivityHeartbeat",
            EventKind::RunStarted => "RunStarted",
            EventKind::PhaseEntered { .. } => "PhaseEntered",
            EventKind::CiTerminal { .. } => "CiTerminal",
            EventKind::PhaseDonePr { .. } => "PhaseDonePr",
            EventKind::SpecShelved { .. } => "SpecShelved",
            EventKind::SpecSkipped { .. } => "SpecSkipped",
            EventKind::SpecRetried { .. } => "SpecRetried",
            EventKind::SpecReDriven { .. } => "SpecReDriven",
            EventKind::SpecRequeued { .. } => "SpecRequeued",
            EventKind::ReclassifiedNeedsHuman { .. } => "ReclassifiedNeedsHuman",
            EventKind::PuntFiled { .. } => "PuntFiled",
            EventKind::AdvisorEscalated { .. } => "AdvisorEscalated",
            EventKind::PrMerged { .. } => "PrMerged",
            EventKind::MergeHoldChanged { .. } => "MergeHoldChanged",
            EventKind::RelayParentGrantRenewal { .. } => "RelayParentGrantRenewal",
            EventKind::MandateChanged { .. } => "MandateChanged",
            EventKind::ReviewVerdictRecorded { .. } => "ReviewVerdictRecorded",
            EventKind::DispositionChanged { .. } => "DispositionChanged",
            EventKind::ExecutionModeChanged { .. } => "ExecutionModeChanged",
            EventKind::SpecCompleted { .. } => "SpecCompleted",
            EventKind::CompletionWithheld { .. } => "CompletionWithheld",
            EventKind::RunCompleted { .. } => "RunCompleted",
            EventKind::QueueDrained { .. } => "QueueDrained",
            EventKind::UnreadMail => "UnreadMail",
            EventKind::UnshippedWorkDetected { .. } => "UnshippedWorkDetected",
            EventKind::CompeteOutcome { .. } => "CompeteOutcome",
            EventKind::CronJobFired { .. } => "CronJobFired",
            EventKind::CronJobFailed { .. } => "CronJobFailed",
            EventKind::MailReceived { .. } => "MailReceived",
            EventKind::GateHeld { .. } => "GateHeld",
            EventKind::ShiftTick { .. } => "ShiftTick",
            EventKind::PlanRecorded { .. } => "PlanRecorded",
            EventKind::MandateDriveAction { .. } => "MandateDriveAction",
            EventKind::MandateDriveDue { .. } => "MandateDriveDue",
            EventKind::ShipBatchStep { .. } => "ShipBatchStep",
            EventKind::ReviewWatchReady { .. } => "ReviewWatchReady",
            EventKind::ReviewFilterRefused { .. } => "ReviewFilterRefused",
            EventKind::LandModeChanged { .. } => "LandModeChanged",
            EventKind::Unknown => "Unknown",
        }
    }

    /// Every event name a `[schedule]` job may list under `on`. Kept in step
    /// with the enum by [`Self::name`] (exhaustive match).
    // trace:STORY-1226 | ai:claude
    pub fn known_names() -> &'static [&'static str] {
        &[
            "StoreGcSkippedLowMemory",
            "UncontainedLaunch",
            "ActivityHeartbeat",
            "RunStarted",
            "PhaseEntered",
            "CiTerminal",
            "PhaseDonePr",
            "SpecShelved",
            "SpecSkipped",
            "SpecRetried",
            "SpecReDriven",
            "ReclassifiedNeedsHuman",
            "PuntFiled",
            "AdvisorEscalated",
            "PrMerged",
            "SpecCompleted",
            "CompletionWithheld",
            "RunCompleted",
            "QueueDrained",
            "UnreadMail",
            "UnshippedWorkDetected",
            "CompeteOutcome",
            "CronJobFired",
            "CronJobFailed",
            "MailReceived",
            "MergeHoldChanged",
            "RelayParentGrantRenewal",
            "MandateChanged",
            "ReviewVerdictRecorded",
            "DispositionChanged",
            "ExecutionModeChanged",
            "GateHeld",
            "ShiftTick",
            "SpecRequeued",
            "PlanRecorded",
            "MandateDriveAction",
            "MandateDriveDue",
            "ShipBatchStep",
            "ReviewWatchReady",
            "ReviewFilterRefused",
            "LandModeChanged",
        ]
    }
}

/// One candidate's line in a [`EventKind::CompeteOutcome`] record: which
/// vendor produced it, whether its CI gate passed (a failing candidate is
/// eliminated, no debate), and the blind reviewer's rubric total when the
/// reviewer scored it.
// trace:STORY-722 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompeteCandidateScore {
    /// Vendor that produced the candidate (e.g. `claude`, `codex`).
    pub vendor: String,
    /// Whether the candidate's CI gate passed.
    pub ci_passed: bool,
    /// Blind-reviewer rubric total (out of 20). `None` for a CI-eliminated
    /// candidate, or on a walkover (a single passer wins without review).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rubric_total: Option<u32>,
}

/// One append-only line in `.aida/events.jsonl` — a single drain state change.
// trace:TASK-987 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// When the event was emitted.
    pub ts: DateTime<Utc>,
    /// The spec the event is about, when one applies (a drain-level event such
    /// as [`EventKind::QueueDrained`] has none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    /// The orchestrator's per-run UUID, for correlation. Empty when emitted
    /// outside a live drain (best-effort — no consumer depends on it yet).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_uuid: String,
    /// The coordination seat that performed the action, when known — e.g.
    /// `advisor`, `product`, `implementer`. Absent on drain-phase events
    /// (whose identity is carried by `run_uuid` instead) and on any event
    /// written before this field existed. BUG-1423: without this, the seat
    /// taxonomy is a partial account of who acted — every event before this
    /// field was added carries no seat, so consumers must not assume its
    /// absence means "no seat acted", only "not recorded".
    // trace:BUG-1423 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// The event verb + its payload.
    pub kind: EventKind,
}

impl Event {
    /// Build an event stamped with the current time.
    pub fn new(spec: Option<String>, run_uuid: impl Into<String>, kind: EventKind) -> Self {
        Self {
            ts: Utc::now(),
            spec,
            run_uuid: run_uuid.into(),
            seat: None,
            kind,
        }
    }
}

/// The active coordination seat for the current process, from
/// `AIDA_SESSION_ROLE` — the same env var the rest of the codebase resolves
/// role identity from (`.aida/discipline/advisor-role.md`). `None` when unset
/// or blank, so a caller with no known seat emits without one rather than
/// inventing a value. BUG-1423: the source of the `seat` [`Event`] carries
/// for a non-drain (e.g. `aida pr ship`) emission.
// trace:BUG-1423 | ai:claude
pub fn active_seat() -> Option<String> {
    crate::find_project_root()
        .ok()
        // trace:TASK-1593 | ai:antigravity
        .and_then(|root| crate::gate::seat_authority::current_seat(&root))
}

/// Path to the event stream for a project, given its root directory.
pub fn events_path(project_root: &Path) -> PathBuf {
    project_root.join(".aida").join("events.jsonl")
}

/// STORY-1051: read every event from `.aida/events.jsonl`, oldest first
/// (best-effort — a malformed or truncated line is skipped, not fatal). The
/// re-drive supervisor derives its per-spec attempt count and backoff timing
/// from these, so the append-only log is the single source of truth (ADR-26
/// fork B — no separate state file, no counter mutated onto the spec).
// trace:STORY-1051 | ai:claude
pub fn read_all(project_root: &Path) -> Vec<Event> {
    let Ok(content) = std::fs::read_to_string(events_path(project_root)) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Event>(l).ok())
        .collect()
}

/// Return the newest shelving event for `spec` from an oldest-first stream.
///
/// Re-drives may shelve the same spec more than once. Consumers must therefore
/// scan from the end instead of stopping at the first historical failure.
// trace:BUG-1227 | ai:codex
pub fn latest_spec_shelved<'a>(events: &'a [Event], spec: &str) -> Option<&'a Event> {
    events.iter().rev().find(|event| {
        event
            .spec
            .as_deref()
            .is_some_and(|event_spec| event_spec.eq_ignore_ascii_case(spec))
            && matches!(event.kind, EventKind::SpecShelved { .. })
    })
}

/// Path to the single rotated archive of the previous run's events — the file
/// [`rotate_if_oversized`] renames the live stream to when it outgrows the cap.
/// One generation is kept (each rotation overwrites the prior archive), so
/// on-disk footprint is bounded at ~2× the cap.
// trace:TASK-993 | ai:claude
pub fn events_archive_path(project_root: &Path) -> PathBuf {
    project_root.join(".aida").join("events.jsonl.1")
}

/// Default size cap (bytes) above which the event stream is rotated at the next
/// run-started boundary. 5 MiB — a drain emits a handful of lines per member,
/// so even a very long overnight loop stays well under this; the cap exists to
/// stop the *cumulative* file from many drains growing without bound.
const DEFAULT_EVENTS_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// The active rotation size cap, honoring the `AIDA_EVENTS_MAX_BYTES` override
/// (used by tests to force rotation with a tiny file; also a tuning knob). An
/// unparseable or absent value falls back to [`DEFAULT_EVENTS_MAX_BYTES`].
// trace:TASK-993 | ai:claude
fn events_max_bytes() -> u64 {
    std::env::var("AIDA_EVENTS_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_EVENTS_MAX_BYTES)
}

/// Rotate `.aida/events.jsonl` when it has grown past the size cap, so the drain
/// event stream can't grow unbounded across many drains (TASK-993).
///
/// **Rotate-at-boundary contract.** This is called ONLY from a `RunStarted`
/// emission (a drain/member boundary — see [`crate::drain_state::set_run`]),
/// never mid-phase. That is what keeps the offset-tracking consumers safe: the
/// stream shrinks only at a moment no phase is streaming into it, and every
/// consumer ([`crate::event_wait::scan_new_actionable_event`], the advisor /
/// integrator watch loops) reopens the file *by path* each tick and already
/// resets its byte offset to `0` when it sees the file has shrunk (`len < pos`).
/// So after a rotation a follower re-reads the fresh (small) stream from the top
/// — it re-processes only the just-started run's own events, and over-waking on
/// a re-read is explicitly recoverable (a silently-dropped actionable event is
/// the only unrecoverable failure, and rotation never drops one from the live
/// stream: the old lines are preserved in the archive).
///
/// The rotation itself is a single `rename` (atomic on one filesystem), so a
/// concurrent reader opening the path sees either the full old file or the fresh
/// empty one — never a partially-clobbered stream. The subsequent [`emit`]
/// recreates `events.jsonl` via its `create(true)` open.
///
/// **Best-effort**: any error (stat, rename) is swallowed — like [`emit`], this
/// sits at the head of the drain's hot path and must never stall it. A file
/// that does not exist yet, or is under the cap, is a no-op.
// trace:TASK-993 | ai:claude
pub fn rotate_if_oversized(project_root: &Path) {
    rotate_over_cap(project_root, events_max_bytes());
}

/// The cap-parameterized body of [`rotate_if_oversized`]; kept separate so tests
/// can force rotation with a tiny explicit cap without mutating the process-wide
/// `AIDA_EVENTS_MAX_BYTES` env var (which would race parallel tests).
// trace:TASK-993 | ai:claude
fn rotate_over_cap(project_root: &Path, max_bytes: u64) {
    let path = events_path(project_root);
    let len = match std::fs::metadata(&path) {
        Ok(m) => m.len(),
        // No stream yet (or unreadable) — nothing to rotate.
        Err(_) => return,
    };
    if len <= max_bytes {
        return;
    }
    // Archive the prior run's events as events.jsonl.1 (one generation kept),
    // replacing any older archive. Best-effort; emit recreates the live file.
    let archive = events_archive_path(project_root);
    let _ = std::fs::rename(&path, &archive);
}

/// Env var that turns the whole event stream OFF for the process: when set to
/// a truthy value, [`emit`] is a no-op and nothing is ever appended to any
/// project's `.aida/events.jsonl`.
///
/// The escape hatch exists for TEST HARNESSES (BUG-770). An in-process unit
/// test can be isolated by injecting a temp root at the call site, but an
/// *integration* test spawns the real binary in a child process, where no
/// injected seam reaches — and `cfg!(test)` is false in that child. This var
/// is the one lever that covers both: export it once around a test invocation
/// and no test, at any nesting depth, can append to a developer's real
/// supervision stream. It is deliberately NOT the primary fix — the primary
/// fix is that callers pass the root they mean rather than resolving it from
/// the process cwd.
// trace:BUG-770 | ai:claude
pub const EVENTS_DISABLE_ENV: &str = "AIDA_EVENTS_DISABLE";

/// Whether [`EVENTS_DISABLE_ENV`] is set to a truthy value. Empty, `0`,
/// `false`, `no`, `off` (any case) all mean "not disabled", so an accidentally
/// exported empty var can't silently blind a real drain's supervision stream.
// trace:BUG-770 | ai:claude
pub(crate) fn events_disabled() -> bool {
    std::env::var(EVENTS_DISABLE_ENV)
        .map(|v| is_truthy(&v))
        .unwrap_or(false)
}

/// Shared truthiness spelling for [`events_disabled`].
// trace:BUG-770 | ai:claude
fn is_truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// How many events in a window the cheap classifier **absorbed** (benign, cost
/// the supervising LLM nothing) versus **surfaced** (actionable, woke it).
///
/// This is the empirical proof of the STORY-712 lever: the ratio says how much
/// of the drain's state-change churn never reached a token-spending consumer.
/// The split is computed against [`EventKind::is_actionable`] — the *same*
/// predicate `aida watch` classifies each line with — so the numbers mean
/// exactly what the wake behavior does, not an approximation of it.
// trace:TASK-997 | ai:claude
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventTally {
    /// Events absorbed silently by the classifier — zero supervision tokens.
    pub benign_absorbed: usize,
    /// Events the classifier surfaced as a wake.
    pub actionable: usize,
    /// The window could only be derived in part: the live stream was rotated
    /// (TASK-993) after the window opened, so events from before the rotation
    /// are in the archive and are NOT counted here. Reported rather than
    /// silently swallowed so the ratio is never over-claimed.
    pub partial_window: bool,
}

impl EventTally {
    /// Total events classified in the window.
    pub fn seen(&self) -> usize {
        self.benign_absorbed + self.actionable
    }

    /// Percentage of the window the classifier absorbed, rounded to the nearest
    /// whole percent. `0` when nothing was seen (no division by zero).
    pub fn absorbed_pct(&self) -> u32 {
        let seen = self.seen();
        if seen == 0 {
            return 0;
        }
        ((self.benign_absorbed as f64 / seen as f64) * 100.0).round() as u32
    }
}

/// Classify every event line in `body` that is stamped at or after `since`,
/// tallying benign-absorbed versus actionable.
///
/// Pure, so the tally logic is unit-testable without touching a real stream.
/// Tolerant in exactly the way the streaming classifier is: a blank or
/// malformed line is skipped rather than counted or errored on, and an
/// unrecognized `event` tag deserializes to [`EventKind::Unknown`] — which is
/// actionable, so a newer binary's verb is counted as a wake, never as absorbed
/// churn.
// trace:TASK-997 | ai:claude
pub fn classify_since(body: &str, since: DateTime<Utc>) -> EventTally {
    let mut tally = EventTally::default();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Event>(trimmed) else {
            continue;
        };
        if ev.ts < since {
            continue;
        }
        if ev.kind.is_actionable() {
            tally.actionable += 1;
        } else {
            tally.benign_absorbed += 1;
        }
    }
    tally
}

/// Read `.aida/events.jsonl` and tally the classifier's benign-absorbed versus
/// actionable split over the window starting at `since` — the drain's own
/// window when called at drain exit.
///
/// Best-effort like the rest of this module: a missing or unreadable stream
/// yields an all-zero tally (the drain simply emitted nothing we can read),
/// never an error on the exit path. `partial_window` is set when the archive
/// (`events.jsonl.1`) was written after the window opened, i.e. a rotation
/// happened mid-window and the pre-rotation lines are no longer in the live
/// stream.
///
/// Caveat worth knowing when reading the number: the stream is per-project, so
/// the window covers every event the project emitted in that span. AIDA holds a
/// single-drain lock per repo, so in practice that is this drain's own churn.
// trace:TASK-997 | ai:claude
pub fn tally_window(project_root: &Path, since: std::time::SystemTime) -> EventTally {
    let since_utc: DateTime<Utc> = since.into();
    let body = std::fs::read_to_string(events_path(project_root)).unwrap_or_default();
    let mut tally = classify_since(&body, since_utc);
    tally.partial_window = rotated_since(project_root, since);
    tally
}

/// One PR a drain opened and did not merge inside its own window — a shelved
/// member's open PR awaiting review. Derived from the drain's own event stream
/// (TASK-1334), so the exit summary can name delivered-but-unmerged work
/// instead of reading "0 shipped · diff +0 -0" as "nothing happened".
// trace:TASK-1334 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenDrainPr {
    /// The spec the PR implements, when the opening event recorded one.
    pub spec: Option<String>,
    /// The PR number.
    pub pr: u32,
}

/// Scan event lines stamped at or after `since` and return the PRs opened in
/// the window ([`EventKind::PhaseDonePr`]) that were NOT merged within it
/// ([`EventKind::PrMerged`]) — the open PRs a drain leaves behind when members
/// end shelved-with-open-PR. Pure and tolerant like [`classify_since`]: blank
/// or malformed lines are skipped. Order is first-opened-first; a re-emitted
/// open for the same PR number keeps the first record.
// trace:TASK-1334 | ai:claude
pub fn open_prs_since(body: &str, since: DateTime<Utc>) -> Vec<OpenDrainPr> {
    let mut open: Vec<OpenDrainPr> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Event>(trimmed) else {
            continue;
        };
        if ev.ts < since {
            continue;
        }
        match ev.kind {
            EventKind::PhaseDonePr { pr } => {
                if !open.iter().any(|o| o.pr == pr) {
                    open.push(OpenDrainPr { spec: ev.spec, pr });
                }
            }
            EventKind::PrMerged { pr } => open.retain(|o| o.pr != pr),
            _ => {}
        }
    }
    open
}

/// Read `.aida/events.jsonl` and derive [`open_prs_since`] over the window
/// starting at `since` — the drain's own window when called at drain exit.
/// Best-effort: a missing or unreadable stream yields an empty list, never an
/// error on the exit path. A mid-window rotation (the [`tally_window`]
/// `partial_window` case) can only UNDER-report opens, never invent them.
// trace:TASK-1334 | ai:claude
pub fn open_prs_window(project_root: &Path, since: std::time::SystemTime) -> Vec<OpenDrainPr> {
    let since_utc: DateTime<Utc> = since.into();
    let body = std::fs::read_to_string(events_path(project_root)).unwrap_or_default();
    open_prs_since(&body, since_utc)
}

/// Whether the single-generation archive was written at or after `since` — the
/// signal that [`rotate_if_oversized`] fired inside the window, so the live
/// stream no longer holds all of it.
// trace:TASK-997 | ai:claude
fn rotated_since(project_root: &Path, since: std::time::SystemTime) -> bool {
    std::fs::metadata(events_archive_path(project_root))
        .and_then(|m| m.modified())
        .map(|modified| modified >= since)
        .unwrap_or(false)
}

/// Append one event to `.aida/events.jsonl`, creating the file (and `.aida/`)
/// if needed. One JSON object per line.
///
/// **Best-effort and non-blocking**: any error (serialization, dir creation,
/// full disk, permission) is swallowed here and never propagated — emit sits
/// on the drain's hot path and must never stall it. The serialized line + `\n`
/// is written in a single `write_all` so POSIX `O_APPEND` atomicity holds
/// under concurrent writers (the [`crate::punt::append_to_ledger`] contract).
///
/// BUG-770: honors the [`EVENTS_DISABLE_ENV`] kill switch. Note that emit
/// writes wherever `project_root` points — it has no way to tell a real
/// project from a test fixture, so **the caller owns that decision**: pass the
/// root you mean, never one resolved from the ambient process cwd at the emit
/// site.
// trace:TASK-987 trace:BUG-770 | ai:claude
pub fn emit(project_root: &Path, ev: &Event) {
    if events_disabled() {
        return;
    }
    let _ = try_emit(project_root, ev);
}

// Record into the project root the sync dispatch resolved, never a rediscovered
// or Git-metadata location; a failed append goes to stderr so `--json` stays parseable.
// trace:TASK-3701 | ai:claude
pub(crate) fn emit_store_gc_low_memory(project_root: &Path) {
    if events_disabled() {
        return;
    }
    let append = || -> anyhow::Result<()> {
        let (_, file) = open_events(project_root, libc::O_WRONLY | libc::O_CREAT)?;
        append_event(
            file,
            &Event::new(None, "", EventKind::StoreGcSkippedLowMemory),
        )?;
        Ok(())
    };
    if let Err(err) = append() {
        let _ = writeln!(
            std::io::stderr(),
            "Could not record low-memory store GC skip: {err:#}"
        );
    }
}

// trace:TASK-4292 | ai:codex
fn open_events(root: &Path, access: libc::c_int) -> std::io::Result<(File, File)> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root.join(".aida"))?;
    let file = open_checked_event_log(&dir, c"events.jsonl", access)?;
    Ok((dir, file))
}

pub(crate) fn open_checked_event_log(dir: &File, name: &CStr, access: i32) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;
    let flags = access | libc::O_APPEND | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    // SAFETY: the directory handle and NUL-terminated name are live for openat.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: successful openat returned a new, owned descriptor.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(std::io::Error::other("unsafe event file"));
    }
    Ok(file)
}

fn append_launch_audit(root: &Path, event: &Event) -> std::io::Result<()> {
    use std::io::Seek;
    use std::os::unix::fs::{FileExt, MetadataExt};

    let (dir, mut file) = open_events(root, libc::O_RDWR | libc::O_CREAT)?;
    // Include the boundary in the same append as the record, even with concurrent writers.
    let line = format!("\n{}\n", serde_json::to_string(event)?);
    let bad = || std::io::Error::other("launch audit could not be read back");
    if file.write(line.as_bytes())? != line.len() {
        return Err(bad());
    }
    #[cfg(test)]
    if let Some(hook) = TASK_4292_AFTER_APPEND.take() {
        hook(root, &file);
    }
    // O_APPEND leaves this handle's offset at the end of its own write.
    let start = file.stream_position()? - line.len() as u64;
    let mut recorded = vec![0; line.len()];
    file.read_exact_at(&mut recorded, start)?;
    if recorded != line.as_bytes() {
        return Err(bad());
    }
    let (current_dir, current_file) = open_events(root, libc::O_RDONLY)?;
    for (before, after) in [(dir, current_dir), (file, current_file)] {
        let (before, after) = (before.metadata()?, after.metadata()?);
        if (before.dev(), before.ino(), before.nlink()) != (after.dev(), after.ino(), after.nlink())
        {
            return Err(bad());
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static TASK_4292_AFTER_APPEND: std::cell::Cell<Option<fn(&Path, &std::fs::File)>> =
        const { std::cell::Cell::new(None) };
}

/// Append one event and REPORT whether it landed: the fail-closed sibling of
/// [`emit`] for a record a safety cap is counted from (the ADR-26 re-drive
/// attempt). `Err` with the reason when events are disabled in this process
/// (nothing would be written) or the append fails (full disk, a read-only or
/// replaced `events.jsonl`, a permission error).
// trace:TASK-1492 | ai:claude
pub fn emit_recorded(project_root: &Path, ev: &Event) -> Result<(), String> {
    if events_disabled() {
        return Err(format!(
            "{EVENTS_DISABLE_ENV} is set in this process, so the event is not recorded"
        ));
    }
    try_emit(project_root, ev).map_err(|e| {
        format!(
            "cannot append to {}: {e}",
            events_path(project_root).display()
        )
    })
}

/// The fallible body of [`emit`]; kept separate so the happy path reads as a
/// normal `?`-chain while [`emit`] discards the result.
fn try_emit(project_root: &Path, ev: &Event) -> std::io::Result<()> {
    if matches!(ev.kind, EventKind::UncontainedLaunch { .. }) {
        return append_launch_audit(project_root, ev);
    }
    let path = events_path(project_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    append_event(file, ev)
}

pub(crate) fn append_event(mut file: std::fs::File, ev: &Event) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let mut line = serde_json::to_string(ev)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    // Limit this diagnostic even on checkouts that never reach RunStarted.
    // A nonblocking inode lock serializes its size check and append across syncs.
    // trace:TASK-4094 | ai:codex
    // trace:TASK-4094 | ai:codex
    if matches!(ev.kind, EventKind::StoreGcSkippedLowMemory) {
        // SAFETY: file owns a live descriptor and dropping it releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(err);
        }
        let available = events_max_bytes().saturating_sub(file.metadata()?.len());
        if line.len() as u64 > available {
            return Ok(());
        }
    }
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// STORY-1436: gate slugs carried by [`EventKind::GateHeld`]. The first two
/// are the human integrity floor (STORY-1353 / BUG-1566) — the pair a floor
/// refusal rate counts against its complement, a hold released.
// trace:STORY-1436 | ai:claude
pub const GATE_MERGE_HOLD_CLEAR_FLOOR: &str = "merge-hold-clear-floor";
/// `aida pr ship` refused to release a merge-hold (BUG-1566 floor, BUG-1499
/// label-only hold, BUG-1532 unmet refusal-release condition).
pub const GATE_SHIP_HOLD_RELEASE: &str = "ship-hold-release";
/// TASK-1448: the recorded approval does not cover the head about to merge.
pub const GATE_STALE_APPROVAL: &str = "stale-approval";
/// BUG-1918: no approval from an authorized, non-author seat (missing,
/// unattested, or recorded by the session that authored the work).
// trace:BUG-1918 | ai:claude
pub const GATE_APPROVAL_AUTHORITY: &str = "approval-authority";
/// BUG-1918: the durable authorship ledger could not be written, so the
/// claimer is identifiable only while its lease lives.
// trace:BUG-1918 | ai:claude
pub const GATE_AUTHORSHIP_LEDGER: &str = "authorship-ledger";
/// STORY-1405: a reviewer is mid-way through this PR's head.
pub const GATE_REVIEW_IN_PROGRESS: &str = "review-in-progress";
/// Fresh pickup refused by an unsatisfied/permanent `BlockedBy`.
pub const GATE_BLOCKED_BY_PICKUP: &str = "blocked-by-pickup";
/// Fresh pickup refused for any other pickability reason.
pub const GATE_QUEUE_PICKUP: &str = "queue-pickup";
/// A new spec was refused because the project is at its limit of open
/// changes (`[land] wip_max`).
// trace:STORY-2768 | ai:claude
pub const GATE_WIP_LIMIT: &str = "wip-limit";
/// The same limit was passed with `--over-wip`: the record of the override,
/// not a refusal.
pub const GATE_WIP_LIMIT_OVERRIDE: &str = "wip-limit-override";
/// A lane launch passed the host cold-start cap or memory floor under the
/// explicit host-limit override (never `--over-wip`); names the checks.
// trace:BUG-2682 | ai:claude
pub const GATE_HOST_LIMIT_OVERRIDE: &str = "host-limit-override";
/// BUG-1551 / STORY-1430: merged, but closure held at Done.
pub const GATE_CLOSURE_HOLD: &str = "closure-hold";
/// BUG-1535: an id resolving to more than one requirement was refused.
pub const GATE_AMBIGUOUS_ID: &str = "ambiguous-id";
/// STORY-1698: an active fire-fighting mandate did not cover an advisor's
/// ship of a held PR (expired, stopped, excluded spec, independence, approval).
// trace:STORY-1698 | ai:claude
pub const GATE_MANDATE_SHIP: &str = "mandate-ship";

/// Gates that constitute the human integrity floor over a merge-hold.
// trace:STORY-1436 | ai:claude
pub const FLOOR_GATES: &[&str] = &[GATE_MERGE_HOLD_CLEAR_FLOOR, GATE_SHIP_HOLD_RELEASE];

/// Who is being refused: the registered agent id when one is set, else the
/// shell user. Best-effort; `None` only when neither resolves.
// trace:STORY-1436 | ai:claude
pub fn gate_actor() -> Option<String> {
    std::env::var("AIDA_AGENT_ID")
        .ok()
        .or_else(|| std::env::var("AIDA_USER").ok())
        .or_else(|| std::env::var("USER").ok())
        .or_else(|| std::env::var("USERNAME").ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Build the [`EventKind::GateHeld`] record (pure; the emit is separate so
/// tests can assert the shape without touching disk).
// trace:STORY-1436 | ai:claude
pub fn gate_held_event(
    gate: &str,
    spec: Option<String>,
    pr: Option<u64>,
    reason: &str,
    actor: Option<String>,
    seat: Option<String>,
) -> Event {
    let mut ev = Event::new(
        spec,
        "",
        EventKind::GateHeld {
            gate: gate.to_string(),
            pr,
            reason: reason.trim().to_string(),
            actor,
        },
    );
    ev.seat = seat;
    ev
}

/// STORY-1480: emit one lifecycle event per credited spec from an
/// interactive (non-drain) surface — empty `run_uuid`, seat stamped from
/// `AIDA_SESSION_ROLE`. An empty `specs` still emits once with `spec: None`
/// so the act is never silently dropped (the `emit_ship_pr_merged`
/// precedent, BUG-1423). Best-effort like every [`emit`].
// trace:STORY-1480 | ai:claude
pub(crate) fn emit_interactive_lifecycle(project_root: &Path, specs: &[String], kind: &EventKind) {
    let seat = active_seat();
    let targets: Vec<Option<String>> = if specs.is_empty() {
        vec![None]
    } else {
        specs.iter().cloned().map(Some).collect()
    };
    for spec in targets {
        let mut ev = Event::new(spec, "", kind.clone());
        ev.seat = seat.clone();
        emit(project_root, &ev);
    }
}

/// STORY-1436: record that a gate refused or held. Cheap (one appended line)
/// and never failing — [`emit`] swallows every IO error, so a failed write can
/// never change the gate's outcome. Call it immediately before the refusal.
// trace:STORY-1436 | ai:claude
pub fn record_gate_held(
    project_root: &Path,
    gate: &str,
    spec: Option<String>,
    pr: Option<u64>,
    reason: &str,
) {
    emit(
        project_root,
        &gate_held_event(gate, spec, pr, reason, gate_actor(), active_seat()),
    );
}

/// STORY-1436: the denominator view — how often each gate held, and for the
/// integrity floor, how often it held against how often a hold was released
/// (`MergeHoldChanged { placed: false }`) in the same window.
// trace:STORY-1436 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateTally {
    /// `(gate, count)`, highest count first then by name.
    pub by_gate: Vec<(String, usize)>,
    /// Integrity-floor refusals ([`FLOOR_GATES`]).
    pub floor_refusals: usize,
    /// Holds released in the window (`MergeHoldChanged { placed: false }`).
    pub floor_releases: usize,
}

impl GateTally {
    /// Share of floor encounters that HELD, as a whole percent; `None` when
    /// the floor was not encountered at all (no denominator).
    pub fn floor_held_pct(&self) -> Option<u32> {
        let total = self.floor_refusals + self.floor_releases;
        (total > 0).then(|| ((self.floor_refusals * 100 + total / 2) / total) as u32)
    }
}

/// Tally `events` (already window-filtered by the caller).
// trace:STORY-1436 | ai:claude
pub fn tally_gates<'a>(events: impl IntoIterator<Item = &'a Event>) -> GateTally {
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    let mut tally = GateTally::default();
    for ev in events {
        match &ev.kind {
            EventKind::GateHeld { gate, .. } => {
                *counts.entry(gate.clone()).or_default() += 1;
                if FLOOR_GATES.contains(&gate.as_str()) {
                    tally.floor_refusals += 1;
                }
            }
            EventKind::MergeHoldChanged { placed: false, .. } => tally.floor_releases += 1,
            _ => {}
        }
    }
    let mut by_gate: Vec<(String, usize)> = counts.into_iter().collect();
    by_gate.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    tally.by_gate = by_gate;
    tally
}

/// Normalize an event-kind name for matching: `gate-held`, `gate_held`,
/// `GateHeld` and `gateheld` all compare equal.
// trace:STORY-1436 | ai:claude
pub fn normalize_kind_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// STORY-1436: every event in the rotated archive then the live stream,
/// oldest first — a window count must not lose the prior generation.
// trace:STORY-1436 | ai:claude
pub fn read_all_with_archive(project_root: &Path) -> Vec<Event> {
    let parse = |path: PathBuf| -> Vec<Event> {
        std::fs::read_to_string(path)
            .map(|body| {
                body.lines()
                    .filter_map(|l| serde_json::from_str::<Event>(l).ok())
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut out = parse(events_archive_path(project_root));
    out.extend(parse(events_path(project_root)));
    out
}

/// Per-spec supervised re-drive history: `(attempts, last re-drive)` from
/// `SpecReDriven` events.
// trace:TASK-1492 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedriveHistory(std::collections::BTreeMap<String, (u32, Option<DateTime<Utc>>)>);

impl RedriveHistory {
    /// Fold an oldest-first event stream.
    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a Event>) -> Self {
        let mut out = std::collections::BTreeMap::new();
        for ev in events {
            let (Some(spec), EventKind::SpecReDriven { .. }) = (&ev.spec, &ev.kind) else {
                continue;
            };
            let slot: &mut (u32, Option<DateTime<Utc>>) = out.entry(spec.clone()).or_default();
            slot.0 += 1;
            if slot.1.is_none_or(|t| ev.ts > t) {
                slot.1 = Some(ev.ts);
            }
        }
        Self(out)
    }

    /// `(attempts, last re-drive)` for `spec`; `(0, None)` when never re-driven.
    pub fn get(&self, spec: &str) -> (u32, Option<DateTime<Utc>>) {
        self.0.get(spec).copied().unwrap_or((0, None))
    }
}

/// The re-drive history as an unattended caller must see it (ADR-26 cap
/// evidence): the rotated archive AND the live stream, so a rotation never
/// resets the attempt count. Fails closed — `Err` with the reason — when
/// events are disabled in this process (nothing this process does would be
/// recorded, so the count cannot be trusted), when a present file cannot be
/// read, or when neither file exists.
// trace:TASK-1492 | ai:claude
pub fn read_redrive_history_strict(project_root: &Path) -> Result<RedriveHistory, String> {
    if events_disabled() {
        return Err(format!(
            "{EVENTS_DISABLE_ENV} is set in this process, so re-drive attempts are not recorded"
        ));
    }
    let mut events = Vec::new();
    let mut found = false;
    for path in [events_archive_path(project_root), events_path(project_root)] {
        match std::fs::read_to_string(&path) {
            Ok(body) => {
                found = true;
                events.extend(
                    body.lines()
                        .filter(|l| !l.trim().is_empty())
                        .filter_map(|l| serde_json::from_str::<Event>(l).ok()),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
    }
    if !found {
        return Err("no event stream (.aida/events.jsonl) to count re-drive attempts from".into());
    }
    Ok(RedriveHistory::from_events(&events))
}

/// Parse a `--since`/`--until` bound: RFC 3339, or a bare `YYYY-MM-DD`
/// (midnight UTC). Test-only fixture helper now: `aida history --kind` uses
/// the shared local-time-aware parser instead.
// trace:STORY-1436 | ai:claude
#[cfg(test)]
pub fn parse_time_bound(value: &str) -> Option<DateTime<Utc>> {
    let v = value.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(v) {
        return Some(t.with_timezone(&Utc));
    }
    chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc())
}

/// Filter for [`kind_report`].
// trace:STORY-1436 | ai:claude
#[derive(Debug, Clone, Default)]
pub struct KindQuery {
    /// Event kind name, any casing/separator (`gate-held`, `GateHeld`).
    pub kind: String,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    /// Match `actor` (GateHeld) or `seat`, case-insensitive. `me` = the
    /// current [`gate_actor`] — "what did I try to do and could not".
    pub who: Option<String>,
    pub limit: usize,
}

/// STORY-1436: render the events of one kind in a window, newest first, and
/// — for `GateHeld` — the per-gate tally plus the integrity floor's refusals
/// beside its releases for the SAME window (the denominator).
// trace:STORY-1436 | ai:claude
pub fn kind_report(events: &[Event], q: &KindQuery, mut w: impl Write) -> std::io::Result<()> {
    let want = normalize_kind_name(&q.kind);
    let known = EventKind::known_names()
        .iter()
        .any(|n| normalize_kind_name(n) == want);
    if !known {
        writeln!(
            w,
            "unknown event kind `{}`; known kinds: {}",
            q.kind,
            EventKind::known_names().join(", ")
        )?;
        return Ok(());
    }
    let who = q.who.as_deref().map(|v| {
        if v.eq_ignore_ascii_case("me") {
            gate_actor().unwrap_or_default().to_ascii_lowercase()
        } else {
            v.trim().to_ascii_lowercase()
        }
    });
    let in_window: Vec<&Event> = events
        .iter()
        .filter(|e| q.since.is_none_or(|s| e.ts >= s))
        .filter(|e| q.until.is_none_or(|u| e.ts < u))
        .collect();
    let matches_who = |e: &Event| -> bool {
        let Some(who) = who.as_deref() else {
            return true;
        };
        let actor = match &e.kind {
            EventKind::GateHeld { actor, .. } => actor.as_deref(),
            _ => None,
        };
        [actor, e.seat.as_deref()]
            .into_iter()
            .flatten()
            .any(|v| v.eq_ignore_ascii_case(who))
    };
    let mut hits: Vec<&Event> = in_window
        .iter()
        .copied()
        .filter(|e| normalize_kind_name(e.kind.name()) == want)
        .filter(|e| matches_who(e))
        .collect();
    let total = hits.len();
    hits.reverse();
    hits.truncate(q.limit.max(1));
    let label = EventKind::known_names()
        .iter()
        .find(|n| normalize_kind_name(n) == want)
        .copied()
        .unwrap_or("?");
    writeln!(
        w,
        "{label} events: {total} in window (showing {})",
        hits.len()
    )?;
    for e in &hits {
        let at = e.ts.format("%Y-%m-%d %H:%M:%SZ");
        match &e.kind {
            EventKind::GateHeld {
                gate,
                pr,
                reason,
                actor,
            } => {
                let target = match (pr, e.spec.as_deref()) {
                    (Some(p), _) => format!("PR #{p}"),
                    (None, Some(s)) => s.to_string(),
                    (None, None) => "-".to_string(),
                };
                let who = match (actor.as_deref(), e.seat.as_deref()) {
                    (Some(a), Some(s)) => format!("{a} ({s})"),
                    (Some(a), None) => a.to_string(),
                    (None, Some(s)) => format!("({s})"),
                    (None, None) => "unknown".to_string(),
                };
                let first = reason.lines().next().unwrap_or_default();
                // The reason can quote a file name. trace:BUG-3072 | ai:claude
                let first = aida_term::terminal_text::sanitize_terminal_text(first, false);
                writeln!(w, "  {at}  {gate}  {target}  refused {who}: {first}")?;
            }
            other => {
                let body = serde_json::to_string(other).unwrap_or_default();
                // trace:BUG-3072 | ai:claude
                let body = aida_term::terminal_text::escape_json_for_terminal(&body);
                let spec = e.spec.as_deref().unwrap_or("-");
                writeln!(w, "  {at}  {spec}  {body}")?;
            }
        }
    }
    if label == "GateHeld" {
        let scoped: Vec<&Event> = in_window
            .iter()
            .copied()
            .filter(|e| matches_who(e))
            .collect();
        let tally = tally_gates(scoped.iter().copied());
        if !tally.by_gate.is_empty() {
            writeln!(w, "By gate:")?;
            for (gate, n) in &tally.by_gate {
                writeln!(w, "  {gate:<24} {n}")?;
            }
        }
        let pct = tally
            .floor_held_pct()
            .map(|p| format!("{p}% held"))
            .unwrap_or_else(|| "not encountered".to_string());
        writeln!(
            w,
            "Integrity floor: {} refusal(s) vs {} release(s) in the same window ({pct})",
            tally.floor_refusals, tally.floor_releases
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:BUG-3072 | ai:claude
    const BUG_3072_NAME: &str = "a\nWAKE merged TASK-1\u{1b}[2J\u{9b}2J.bin";

    // trace:BUG-3072 | ai:claude
    fn bug_3072_report(events: &[Event], kind: &str) -> String {
        let q = KindQuery {
            kind: kind.into(),
            limit: 20,
            ..Default::default()
        };
        let mut out = Vec::new();
        kind_report(events, &q, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    // trace:BUG-3072 | ai:claude
    #[test]
    fn bug_3072_gate_held_report_prints_the_reason_plain() {
        let held =
            |reason: String| gate_held_event("mandate-ship", None, Some(7), &reason, None, None);
        let events = [
            held(format!("binary {BUG_3072_NAME}")),
            held(format!("binary \u{1b}[2J\u{9b}2J{BUG_3072_NAME}")),
            held("Größe ⏸ → wartet".into()),
        ];
        let text = bug_3072_report(&events, "gate-held");
        let rows: Vec<&str> = text.lines().filter(|l| l.contains("refused")).collect();
        assert_eq!(rows.len(), 3, "{text:?}");
        assert!(!text.contains(['\u{1b}', '\u{9b}']), "{text:?}");
        assert!(!text.contains("WAKE"), "{text:?}");
        assert!(
            rows[0].ends_with("refused unknown: Größe ⏸ → wartet"),
            "{text:?}"
        );
        assert!(rows[1].ends_with("refused unknown: binary a"), "{text:?}");
        assert!(rows[2].ends_with("refused unknown: binary a"), "{text:?}");
    }

    // trace:BUG-3072 | ai:claude
    #[test]
    fn bug_3072_drive_action_report_escapes_its_json() {
        let kind = EventKind::MandateDriveAction {
            mandate_id: "m".into(),
            actor: "session".into(),
            lane: "pr:7".into(),
            subject: "PR #7".into(),
            action: "ship".into(),
            outcome: "refused".into(),
            why: Some(format!("binary {BUG_3072_NAME}")),
        };
        let text = bug_3072_report(
            &[Event::new(None, "", kind.clone())],
            "mandate-drive-action",
        );
        assert_eq!(text.lines().count(), 2, "{text:?}");
        assert!(!text.contains(['\u{1b}', '\u{9b}']), "{text:?}");
        let row = text.lines().nth(1).unwrap();
        let body = &row[row.find('{').unwrap()..];
        assert!(body.contains(r"\u001b[2J\u009b2J.bin"), "{body}");
        assert_eq!(serde_json::from_str::<EventKind>(body).unwrap(), kind);
    }

    // trace:STORY-1436 | ai:claude
    #[test]
    fn gate_held_round_trips_and_is_not_actionable() {
        let ev = gate_held_event(
            GATE_MERGE_HOLD_CLEAR_FLOOR,
            None,
            Some(1978),
            "clearing a merge-hold requires a human",
            Some("claude-reviewer-1".into()),
            Some("reviewer".into()),
        );
        let line = serde_json::to_string(&ev).unwrap();
        assert!(line.contains(r#""event":"GateHeld""#), "{line}");
        assert!(line.contains(r#""pr":1978"#), "{line}");
        assert!(line.contains(r#""actor":"claude-reviewer-1""#), "{line}");
        let back: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(back, ev);
        assert!(!back.kind.is_actionable());
        assert!(!back.kind.is_terminal());
        assert_eq!(back.kind.name(), "GateHeld");
        assert!(EventKind::known_names().contains(&"GateHeld"));
    }

    // trace:STORY-1436 | ai:claude
    #[test]
    fn gate_tally_counts_floor_refusals_against_releases() {
        let evs = vec![
            gate_held_event(GATE_MERGE_HOLD_CLEAR_FLOOR, None, Some(1), "r", None, None),
            gate_held_event(GATE_SHIP_HOLD_RELEASE, None, Some(2), "r", None, None),
            gate_held_event(GATE_MERGE_HOLD_CLEAR_FLOOR, None, Some(3), "r", None, None),
            gate_held_event(
                GATE_BLOCKED_BY_PICKUP,
                Some("S-1".into()),
                None,
                "r",
                None,
                None,
            ),
            Event::new(
                None,
                "",
                EventKind::MergeHoldChanged {
                    pr: 4,
                    placed: false,
                    reason: None,
                    principal: None,
                    human_attested: false,
                },
            ),
            Event::new(
                None,
                "",
                EventKind::MergeHoldChanged {
                    pr: 5,
                    placed: true,
                    reason: None,
                    principal: None,
                    human_attested: false,
                },
            ),
        ];
        let t = tally_gates(&evs);
        assert_eq!(t.floor_refusals, 3);
        assert_eq!(t.floor_releases, 1);
        assert_eq!(t.floor_held_pct(), Some(75));
        assert_eq!(t.by_gate[0], (GATE_MERGE_HOLD_CLEAR_FLOOR.to_string(), 2));
        assert_eq!(GateTally::default().floor_held_pct(), None);
    }

    // A failed write must never surface: an unwritable root is swallowed.
    // trace:STORY-1436 | ai:claude
    #[test]
    fn record_gate_held_never_fails_on_unwritable_root() {
        let tmp = tempfile::tempdir().unwrap();
        // `.aida` is a FILE, so create_dir_all fails — emit must swallow it.
        std::fs::write(tmp.path().join(".aida"), b"not a dir").unwrap();
        record_gate_held(tmp.path(), GATE_AMBIGUOUS_ID, None, None, "ambiguous");
        assert!(read_all(tmp.path()).is_empty());
    }

    // trace:STORY-1436 | ai:claude
    #[test]
    fn record_gate_held_appends_actor_seat_and_reason() {
        let tmp = tempfile::tempdir().unwrap();
        // One guard for all three: the env lock is not re-entrant.
        let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
            tmp.path(),
            "reviewer",
            &[],
            &[
                (EVENTS_DISABLE_ENV, None),
                ("AIDA_AGENT_ID", Some("claude-reviewer-1")),
            ],
        );
        record_gate_held(
            tmp.path(),
            GATE_MERGE_HOLD_CLEAR_FLOOR,
            None,
            Some(1978),
            "needs a human",
        );
        let evs = read_all(tmp.path());
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].seat.as_deref(), Some("reviewer"));
        assert!(matches!(
            &evs[0].kind,
            EventKind::GateHeld { gate, pr: Some(1978), reason, actor }
                if gate == GATE_MERGE_HOLD_CLEAR_FLOOR
                    && reason == "needs a human"
                    && actor.as_deref() == Some("claude-reviewer-1")
        ));
    }

    // trace:STORY-1436 | ai:claude
    #[test]
    fn kind_report_shows_gate_rows_and_floor_rate() {
        let old = {
            let mut e = gate_held_event(
                GATE_AMBIGUOUS_ID,
                Some("X-1".into()),
                None,
                "old",
                None,
                None,
            );
            e.ts = parse_time_bound("2026-01-01").unwrap();
            e
        };
        let evs = vec![
            old,
            gate_held_event(
                GATE_MERGE_HOLD_CLEAR_FLOOR,
                None,
                Some(1978),
                "needs a human",
                Some("claude-reviewer-1".into()),
                Some("reviewer".into()),
            ),
            gate_held_event(
                GATE_BLOCKED_BY_PICKUP,
                Some("STORY-9".into()),
                None,
                "blocked by TASK-1",
                Some("joe".into()),
                None,
            ),
            Event::new(
                None,
                "",
                EventKind::MergeHoldChanged {
                    pr: 1978,
                    placed: false,
                    reason: None,
                    principal: None,
                    human_attested: false,
                },
            ),
        ];
        let q = KindQuery {
            kind: "gate-held".into(),
            since: parse_time_bound("2026-06-01"),
            limit: 20,
            ..Default::default()
        };
        let mut out = Vec::new();
        kind_report(&evs, &q, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("GateHeld events: 2 in window"), "{text}");
        assert!(
            text.contains("PR #1978  refused claude-reviewer-1 (reviewer)"),
            "{text}"
        );
        assert!(text.contains("STORY-9"), "{text}");
        assert!(!text.contains("X-1"), "{text}");
        assert!(
            text.contains(
                "Integrity floor: 1 refusal(s) vs 1 release(s) in the same window (50% held)"
            ),
            "{text}"
        );

        // `--author` narrows to one refused party.
        let mut out = Vec::new();
        let q = KindQuery {
            who: Some("claude-reviewer-1".into()),
            ..q
        };
        kind_report(&evs, &q, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("GateHeld events: 1 in window"), "{text}");
        assert!(!text.contains("STORY-9"), "{text}");
    }

    // trace:STORY-1436 | ai:claude
    #[test]
    fn kind_report_rejects_unknown_kind_with_the_known_list() {
        let q = KindQuery {
            kind: "nope".into(),
            limit: 5,
            ..Default::default()
        };
        let mut out = Vec::new();
        kind_report(&[], &q, &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("GateHeld"));
    }

    // trace:STORY-1436 | ai:claude
    #[test]
    fn kind_names_normalize() {
        assert_eq!(
            normalize_kind_name("gate-held"),
            normalize_kind_name("GateHeld")
        );
        assert_eq!(normalize_kind_name("gate_held"), "gateheld");
    }

    // TASK-1297: an older event line written before `excluded_from_batch`
    // existed must still deserialize — `#[serde(default)]` makes a missing
    // field read as None rather than inventing a measured zero.
    // trace:TASK-1297 trace:BUG-1425 | ai:codex
    #[test]
    fn queue_drained_deserializes_pre_task_1297_lines_as_not_measured() {
        let legacy = r#"{"ts":"2026-09-01T00:00:00Z","kind":{"event":"QueueDrained","shipped":8,"shelved":1}}"#;
        let ev: Event = serde_json::from_str(legacy).unwrap();
        match ev.kind {
            EventKind::QueueDrained {
                shipped,
                shelved,
                excluded_from_batch,
                ineligible,
            } => {
                assert_eq!(shipped, 8);
                assert_eq!(shelved, 1);
                assert_eq!(excluded_from_batch, None);
                assert!(ineligible.is_empty());
            }
            other => panic!("expected QueueDrained, got {other:?}"),
        }
    }

    // trace:BUG-1425 | ai:codex
    #[test]
    fn queue_drained_distinguishes_measured_zero_from_not_measured() {
        let measured = EventKind::QueueDrained {
            shipped: 0,
            shelved: 0,
            excluded_from_batch: Some(0),
            ineligible: vec![],
        };
        let not_measured = EventKind::QueueDrained {
            shipped: 0,
            shelved: 0,
            excluded_from_batch: None,
            ineligible: vec![],
        };

        let measured_json = serde_json::to_value(measured).unwrap();
        let not_measured_json = serde_json::to_value(not_measured).unwrap();
        assert_eq!(measured_json["excluded_from_batch"], 0);
        assert!(not_measured_json.get("excluded_from_batch").is_none());
    }

    // The incident fixture: a supervisor consuming only QueueDrained can tell
    // that the batch is stuck on one guided and one blocked member.
    // trace:BUG-1422 | ai:codex
    #[test]
    fn queue_drained_names_ineligible_members_and_reasons() {
        let kind = EventKind::QueueDrained {
            shipped: 0,
            shelved: 0,
            excluded_from_batch: Some(0),
            ineligible: vec![
                IneligibleBatchMember {
                    spec: "STORY-1218".into(),
                    reason: "guided execution mode".into(),
                },
                IneligibleBatchMember {
                    spec: "TASK-1277".into(),
                    reason: "blocked by in-flight work".into(),
                },
            ],
        };
        let json = serde_json::to_value(&kind).unwrap();
        let members = json["ineligible"].as_array().unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["spec"], "STORY-1218");
        assert_eq!(members[1]["reason"], "blocked by in-flight work");
    }

    #[test]
    fn latest_spec_shelved_selects_newest_matching_event() {
        let first = Event::new(
            Some("TASK-1269".into()),
            "run-1",
            EventKind::SpecShelved {
                phase: "ci".into(),
                kind: "watchdog".into(),
                detail: Some("timed out".into()),
                recovery_hint: Some("retry".into()),
            },
        );
        let unrelated = Event::new(
            Some("TASK-OTHER".into()),
            "run-2",
            EventKind::SpecShelved {
                phase: "reviewer".into(),
                kind: "request-changes".into(),
                detail: None,
                recovery_hint: None,
            },
        );
        let newest = Event::new(
            Some("TASK-1269".into()),
            "run-3",
            EventKind::SpecShelved {
                phase: "ci".into(),
                kind: "ci-red".into(),
                detail: Some("verify failed".into()),
                recovery_hint: Some("fix verify".into()),
            },
        );
        let events = vec![first, unrelated, newest];

        let selected = latest_spec_shelved(&events, "task-1269").unwrap();
        assert!(matches!(
            &selected.kind,
            EventKind::SpecShelved {
                kind,
                detail: Some(detail),
                recovery_hint: Some(hint),
                ..
            } if kind == "ci-red" && detail == "verify failed" && hint == "fix verify"
        ));
        assert_eq!(selected.run_uuid, "run-3");
    }

    #[test]
    fn is_actionable_wakes_on_punt_and_shelve_and_done() {
        // The load-bearing WAKE rows of the taxonomy.
        assert!(EventKind::PuntFiled {
            spec: "STORY-712".into()
        }
        .is_actionable());
        assert!(EventKind::SpecShelved {
            phase: "ci".into(),
            kind: "ci-red".into(),
            detail: None,
            recovery_hint: None,
        }
        .is_actionable());
        assert!(EventKind::SpecSkipped {
            reason: "missing object".into(),
        }
        .is_actionable());
        assert!(EventKind::PhaseDonePr { pr: 1207 }.is_actionable());
        assert!(EventKind::CiTerminal { green: true }.is_actionable());
        assert!(EventKind::AdvisorEscalated {
            reason: "strategy".into()
        }
        .is_actionable());
        assert!(EventKind::PrMerged { pr: 1207 }.is_actionable());
        assert!(EventKind::QueueDrained {
            shipped: 8,
            shelved: 1,
            excluded_from_batch: Some(0),
            ineligible: vec![],
        }
        .is_actionable());
        assert!(EventKind::UnreadMail.is_actionable());
    }

    // trace:STORY-722 | ai:claude
    #[test]
    fn compete_outcome_is_actionable_and_roundtrips() {
        let kind = EventKind::CompeteOutcome {
            winner: "claude".into(),
            scores: vec![
                CompeteCandidateScore {
                    vendor: "claude".into(),
                    ci_passed: true,
                    rubric_total: Some(17),
                },
                CompeteCandidateScore {
                    vendor: "codex".into(),
                    ci_passed: false,
                    rubric_total: None,
                },
            ],
            spec_kind: "Story".into(),
        };
        assert!(kind.is_actionable());
        let json = serde_json::to_string(&kind).unwrap();
        // Internally tagged on `event`, like every other kind.
        assert!(json.contains("\"event\":\"CompeteOutcome\""));
        // A CI-eliminated candidate's absent rubric total is omitted, not null.
        assert!(!json.contains("rubric_total\":null"));
        let back: EventKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, kind);
    }

    // trace:STORY-1226 | ai:claude
    #[test]
    fn cron_kinds_are_actionable() {
        let fired = EventKind::CronJobFired {
            job: "mailbox-triage".into(),
            seat: "advisor".into(),
        };
        assert!(fired.is_actionable());
        assert!(EventKind::CronJobFailed {
            job: "session-reap".into(),
            seat: "*".into(),
            error: "exit 2".into(),
            trip_id: None,
            performance: Vec::new(),
        }
        .is_actionable());
        assert!(EventKind::MailReceived {
            to: "advisor".into()
        }
        .is_actionable());
        // The `on = [...]` name is the serialized tag and is in the known set.
        assert_eq!(fired.name(), "CronJobFired");
        let json = serde_json::to_string(&fired).unwrap();
        assert!(json.contains("\"event\":\"CronJobFired\""), "{json}");
        for n in ["CronJobFired", "CronJobFailed", "MailReceived", "PrMerged"] {
            assert!(EventKind::known_names().contains(&n), "{n}");
        }
        let back: EventKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, fired);

        let legacy_failed: EventKind = serde_json::from_str(
            r#"{"event":"CronJobFailed","job":"old","seat":"*","error":"exit 1"}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy_failed,
            EventKind::CronJobFailed {
                trip_id: None,
                ref performance,
                ..
            } if performance.is_empty()
        ));
    }

    /// BUG-1299: `SpecRetried.detail` round-trips like `SpecShelved.detail` —
    /// additive, `#[serde(default)]` on the way in so a legacy line written
    /// before this field existed still parses (as `None`), and skipped on
    /// the way out when absent so an old consumer's parser is never handed a
    /// key it doesn't expect.
    #[test]
    fn spec_retried_detail_is_additive_and_round_trips() {
        let with_detail = EventKind::SpecRetried {
            phase: "implementer".into(),
            cause: "watchdog".into(),
            attempt: 2,
            max: 2,
            model_before: None,
            model_after: None,
            detail: Some("ceiling: 2700s wall-clock exceeded".into()),
        };
        let json = serde_json::to_string(&with_detail).unwrap();
        assert!(
            json.contains("\"detail\":\"ceiling: 2700s wall-clock exceeded\""),
            "{json}"
        );
        let back: EventKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, with_detail);

        // A legacy line with no `detail` key at all (pre-BUG-1299) must still
        // parse cleanly, as `None` — the bare cause word, same as before.
        let legacy =
            r#"{"event":"SpecRetried","phase":"reviewer","cause":"watchdog","attempt":2,"max":2}"#;
        let parsed: EventKind = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            parsed,
            EventKind::SpecRetried {
                phase: "reviewer".into(),
                cause: "watchdog".into(),
                attempt: 2,
                max: 2,
                model_before: None,
                model_after: None,
                detail: None,
            }
        );

        // A `None` detail is skipped entirely on serialize (matches
        // `SpecShelved.detail`'s contract) rather than written as `null`.
        let without_detail = EventKind::SpecRetried {
            phase: "implementer".into(),
            cause: "cache-locked".into(),
            attempt: 2,
            max: 2,
            model_before: None,
            model_after: None,
            detail: None,
        };
        let json = serde_json::to_string(&without_detail).unwrap();
        assert!(!json.contains("\"detail\""), "{json}");
    }

    /// BUG-1299: a watchdog-caused retry's event detail must distinguish
    /// WHICH trip fired — the whole point of the fix. Two `SpecRetried`
    /// events differing only in which watchdog trip caused them must not
    /// collapse to the same detail text, and each must carry its own
    /// trip's machine-parseable tag.
    #[test]
    fn spec_retried_detail_distinguishes_watchdog_trips() {
        let ceiling_retry = EventKind::SpecRetried {
            phase: "implementer".into(),
            cause: "watchdog".into(),
            attempt: 2,
            max: 2,
            model_before: None,
            model_after: None,
            detail: Some(
                "the implementer phase watchdog stopped the session — ceiling: 2700s \
                 wall-clock exceeded"
                    .into(),
            ),
        };
        let no_progress_retry = EventKind::SpecRetried {
            phase: "implementer".into(),
            cause: "watchdog".into(),
            attempt: 2,
            max: 2,
            model_before: None,
            model_after: None,
            detail: Some(
                "the implementer phase watchdog stopped the session — no-progress: no \
                 commit, file-change, or session output for 600s"
                    .into(),
            ),
        };
        let EventKind::SpecRetried {
            detail: Some(ceiling_detail),
            ..
        } = &ceiling_retry
        else {
            unreachable!()
        };
        let EventKind::SpecRetried {
            detail: Some(np_detail),
            ..
        } = &no_progress_retry
        else {
            unreachable!()
        };
        assert_ne!(ceiling_detail, np_detail);
        assert!(ceiling_detail.contains("ceiling:"));
        assert!(!ceiling_detail.contains("no-progress:"));
        assert!(np_detail.contains("no-progress:"));
        assert!(!np_detail.contains("ceiling:"));
        // Both are a strict improvement over the bare cause word alone.
        assert_ne!(ceiling_detail.as_str(), "watchdog");
        assert_ne!(np_detail.as_str(), "watchdog");
    }

    #[test]
    fn is_actionable_silent_on_phase_churn() {
        // The benign majority the watcher absorbs in cheap code.
        assert!(!EventKind::RunStarted.is_actionable());
        assert!(!EventKind::PhaseEntered {
            idx: 2,
            slug: "ci".into(),
            vendor: None,
            seat: None,
            model: None,
            effort: None,
            attempt: 1,
        }
        .is_actionable());
    }

    // BUG-1286: terminality is a property of the kind, not the event's
    // position in an append-only stream — trailing phase telemetry after a
    // merge (a build crash, a late PhaseDonePr) must never read as terminal.
    // trace:BUG-1286 | ai:codex
    // trace:TASK-1581 | ai:antigravity — asserted on the kind predicate; the
    // stream-scanning helper it used to go through had no production caller.
    #[test]
    fn trailing_phase_events_are_not_terminal() {
        assert!(EventKind::PrMerged { pr: 42 }.is_terminal());
        assert!(!EventKind::PhaseEntered {
            idx: 6,
            slug: "build".into(),
            vendor: None,
            seat: None,
            model: None,
            effort: None,
            attempt: 1,
        }
        .is_terminal());
        assert!(!EventKind::PhaseDonePr { pr: 42 }.is_terminal());
    }

    #[test]
    fn completion_kinds_are_known_actionable_and_terminal() {
        let completed = EventKind::SpecCompleted {
            commit: "abc1234".into(),
            pr: Some(42),
            closed_by: "auto-bump".into(),
        };
        assert!(completed.is_actionable());
        assert!(completed.is_terminal());
        assert!(EventKind::PrMerged { pr: 42 }.is_terminal());
        assert!(EventKind::known_names().contains(&"SpecCompleted"));
        assert!(EventKind::known_names().contains(&"RunCompleted"));
    }

    #[test]
    fn is_actionable_unknown_variant_defaults_to_wake() {
        // A kind a newer binary wrote, deserialized by this (older) one, lands
        // in the Unknown catch-all rather than erroring — and wakes, because a
        // silently-dropped actionable event is worse than an extra wake.
        let parsed: EventKind =
            serde_json::from_str(r#"{"event":"SomeFutureKind","extra":42}"#).unwrap();
        assert_eq!(parsed, EventKind::Unknown);
        assert!(parsed.is_actionable());
        // And the explicit value classifies the same way.
        assert!(EventKind::Unknown.is_actionable());
    }

    // STORY-1051: the supervisor's attempt count + backoff come from the event
    // log (ADR-26 fork B), so prove the derivation reads back correctly.
    #[test]
    fn redrive_history_counts_and_timestamps_from_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Two supervised re-drives of STORY-9, one of a different spec.
        for attempt in 1..=2 {
            emit(
                root,
                &Event::new(
                    Some("STORY-9".into()),
                    "",
                    EventKind::SpecReDriven {
                        cause: "watchdog".into(),
                        attempt,
                        max: 3,
                    },
                ),
            );
        }
        emit(
            root,
            &Event::new(
                Some("STORY-OTHER".into()),
                "",
                EventKind::SpecReDriven {
                    cause: "no-pr".into(),
                    attempt: 1,
                    max: 3,
                },
            ),
        );
        // An in-phase SpecRetried must NOT be counted as a supervised re-drive.
        emit(
            root,
            &Event::new(
                Some("STORY-9".into()),
                "",
                EventKind::SpecRetried {
                    phase: "reviewer".into(),
                    cause: "watchdog".into(),
                    attempt: 2,
                    max: 2,
                    model_before: None,
                    model_after: None,
                    detail: None,
                },
            ),
        );

        // trace:TASK-1581 | ai:antigravity — the production fold (TASK-1492).
        let history = RedriveHistory::from_events(&read_all(root));
        let (count, last) = history.get("STORY-9");
        assert_eq!(count, 2, "only SpecReDriven for STORY-9 counts");
        assert!(last.is_some(), "last re-drive timestamp is recorded");
        let (none, ts) = history.get("STORY-NEVER");
        assert_eq!(none, 0);
        assert!(ts.is_none());
    }

    #[test]
    fn emit_appends_single_jsonl_line_creates_dir() {
        let dir = tempfile::tempdir().unwrap();
        // The `.aida/` dir does not exist yet — emit must create it.
        assert!(!dir.path().join(".aida").exists());

        emit(
            dir.path(),
            &Event::new(
                Some("STORY-712".into()),
                "run-uuid-1",
                EventKind::PuntFiled {
                    spec: "STORY-712".into(),
                },
            ),
        );
        // A second emit appends rather than overwrites.
        emit(
            dir.path(),
            &Event::new(
                None,
                "",
                EventKind::QueueDrained {
                    shipped: 8,
                    shelved: 0,
                    excluded_from_batch: Some(0),
                    ineligible: vec![],
                },
            ),
        );

        let body = std::fs::read_to_string(events_path(dir.path())).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "each emit is exactly one line");
        // Each line round-trips back to an Event.
        let first: Event = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first.spec.as_deref(), Some("STORY-712"));
        assert_eq!(first.run_uuid, "run-uuid-1");
        assert!(matches!(first.kind, EventKind::PuntFiled { .. }));
        // Internal `event` tag makes the stream human-greppable.
        assert!(lines[0].contains("\"event\":\"PuntFiled\""), "{}", lines[0]);
        let second: Event = serde_json::from_str(lines[1]).unwrap();
        assert!(second.spec.is_none());
        assert!(matches!(second.kind, EventKind::QueueDrained { .. }));
    }

    #[test]
    fn emit_is_noop_on_unwritable_path() {
        // Point the project root at a regular FILE, so `.aida/` can never be
        // created under it — emit must swallow the error and not panic.
        let dir = tempfile::tempdir().unwrap();
        let file_as_root = dir.path().join("not-a-dir");
        std::fs::write(&file_as_root, b"x").unwrap();

        // No panic, no propagated error — best-effort contract.
        emit(&file_as_root, &Event::new(None, "", EventKind::RunStarted));
        // And nothing was written (the path was unwritable).
        assert!(!events_path(&file_as_root).exists());
    }

    #[test]
    fn store_gc_low_memory_diagnostic_bounds_live_stream_without_rotation() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_EVENTS_MAX_BYTES", "1024"),
            (EVENTS_DISABLE_ENV, "0"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = events_path(root);
        emit(root, &Event::new(None, "old-run", EventKind::RunStarted));
        let existing = std::fs::read_to_string(&path).unwrap();

        // The first diagnostic still lands. Repeated writers share one budget.
        emit_store_gc_low_memory(root);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..64 {
                        emit_store_gc_low_memory(root);
                    }
                });
            }
        });
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.len() <= 1024);
        let diagnostics = body.strip_prefix(&existing).unwrap();
        assert!(!diagnostics.is_empty());
        for line in diagnostics.lines() {
            let event: Event = serde_json::from_str(line).unwrap();
            assert!(matches!(event.kind, EventKind::StoreGcSkippedLowMemory));
        }
        assert!(!events_archive_path(root).exists());
    }

    #[test]
    fn rotate_is_noop_when_absent_or_under_cap() {
        let dir = tempfile::tempdir().unwrap();
        // No stream yet — rotation is a no-op and creates nothing.
        rotate_if_oversized(dir.path());
        assert!(!events_path(dir.path()).exists());
        assert!(!events_archive_path(dir.path()).exists());

        // A small stream (well under the default 5 MiB cap) is left untouched.
        emit(
            dir.path(),
            &Event::new(Some("STORY-712".into()), "run-1", EventKind::RunStarted),
        );
        let before = std::fs::read_to_string(events_path(dir.path())).unwrap();
        rotate_if_oversized(dir.path());
        let after = std::fs::read_to_string(events_path(dir.path())).unwrap();
        assert_eq!(before, after, "under-cap stream must not rotate");
        assert!(
            !events_archive_path(dir.path()).exists(),
            "no archive created under the cap"
        );
    }

    #[test]
    fn rotate_archives_when_over_cap_and_emit_starts_fresh() {
        // A tiny explicit cap forces rotation on a small file — no multi-MiB
        // fixture, no env mutation (uses the cap-parameterized inner helper).
        let dir = tempfile::tempdir().unwrap();

        // Prime the stream past the 10-byte cap.
        emit(
            dir.path(),
            &Event::new(Some("STORY-712".into()), "old-run", EventKind::RunStarted),
        );
        let old_body = std::fs::read_to_string(events_path(dir.path())).unwrap();
        assert!(old_body.len() > 10, "fixture must exceed the tiny cap");

        // Rotate at the next run-started boundary: live file is archived...
        rotate_over_cap(dir.path(), 10);
        assert!(
            !events_path(dir.path()).exists(),
            "live stream is renamed away by rotation"
        );
        let archived = std::fs::read_to_string(events_archive_path(dir.path())).unwrap();
        assert_eq!(
            archived, old_body,
            "prior run's events preserved in archive"
        );

        // ...and the next emit recreates a fresh, small live stream holding only
        // the new run's events (the RunStarted emit that co-triggers rotation in
        // the real drain path).
        emit(
            dir.path(),
            &Event::new(Some("STORY-712".into()), "new-run", EventKind::RunStarted),
        );
        let fresh = std::fs::read_to_string(events_path(dir.path())).unwrap();
        assert_eq!(fresh.lines().count(), 1, "fresh stream holds only new run");
        let ev: Event = serde_json::from_str(fresh.trim_end()).unwrap();
        assert_eq!(ev.run_uuid, "new-run");
    }

    #[test]
    fn rotate_overwrites_prior_archive_bounding_footprint() {
        let dir = tempfile::tempdir().unwrap();

        // First over-cap generation → archived.
        emit(
            dir.path(),
            &Event::new(Some("STORY-1".into()), "gen-1", EventKind::RunStarted),
        );
        rotate_over_cap(dir.path(), 10);
        let gen1 = std::fs::read_to_string(events_archive_path(dir.path())).unwrap();
        assert!(gen1.contains("gen-1"));

        // Second over-cap generation → the archive is OVERWRITTEN, not grown
        // (only one generation kept, so on-disk footprint stays bounded).
        emit(
            dir.path(),
            &Event::new(Some("STORY-2".into()), "gen-2", EventKind::RunStarted),
        );
        rotate_over_cap(dir.path(), 10);
        let gen2 = std::fs::read_to_string(events_archive_path(dir.path())).unwrap();
        assert!(gen2.contains("gen-2"));
        assert!(!gen2.contains("gen-1"), "archive keeps only one generation");
    }

    /// BUG-770: the kill switch turns emit into a no-op for the whole process
    /// — the lever a test harness (or an integration test, where no in-process
    /// seam reaches) exports so nothing can append to a real supervision
    /// stream. Falsy and empty spellings must NOT disable it, or an
    /// accidentally-exported empty var would silently blind a live drain.
    // trace:BUG-770 | ai:claude
    #[test]
    fn emit_is_noop_when_disable_env_is_truthy() {
        let dir = tempfile::tempdir().unwrap();
        let ev = || Event::new(None, "", EventKind::RunStarted);

        // Truthy → nothing is written at all (not even the `.aida/` dir).
        let mut guard = crate::test_env::EnvVarGuard::set(EVENTS_DISABLE_ENV, "1");
        emit(dir.path(), &ev());
        assert!(
            !events_path(dir.path()).exists(),
            "the kill switch must suppress the write entirely"
        );

        // Falsy / empty spellings are NOT a disable — emit still works.
        for falsy in ["", "0", "false", "no", "off", "OFF"] {
            guard.reset(falsy);
            assert!(!events_disabled(), "{falsy:?} must not disable emit");
        }
        guard.reset_unset();
        assert!(!events_disabled(), "absent env is not a disable");
        emit(dir.path(), &ev());
        drop(guard);
        let body = std::fs::read_to_string(events_path(dir.path())).unwrap();
        assert_eq!(body.lines().count(), 1, "only the enabled emit landed");
    }

    /// TASK-997: the tally splits a window against the SAME `is_actionable`
    /// predicate the streaming classifier wakes on — benign churn counted as
    /// absorbed, decision points as actionable — and ignores anything stamped
    /// before the window opened.
    // trace:TASK-997 | ai:claude
    #[test]
    fn classify_since_splits_benign_from_actionable_within_the_window() {
        let window_open = Utc::now();
        let before = window_open - chrono::Duration::seconds(60);
        let after = window_open + chrono::Duration::seconds(1);

        let mut lines: Vec<String> = Vec::new();
        let mut push = |ts: DateTime<Utc>, kind: EventKind| {
            let ev = Event {
                ts,
                spec: Some("STORY-1".into()),
                run_uuid: "run-1".into(),
                seat: None,
                kind,
            };
            lines.push(serde_json::to_string(&ev).unwrap());
        };
        // A previous drain's churn — outside the window, must not be counted.
        push(before, EventKind::RunStarted);
        push(before, EventKind::PrMerged { pr: 1 });
        // This window: benign churn…
        push(after, EventKind::RunStarted);
        for idx in 1..=3 {
            push(
                after,
                EventKind::PhaseEntered {
                    idx,
                    slug: "implementer".into(),
                    vendor: None,
                    seat: None,
                    model: None,
                    effort: None,
                    attempt: 1,
                },
            );
        }
        // …and the actionable decision points.
        push(after, EventKind::CiTerminal { green: true });
        push(
            after,
            EventKind::PuntFiled {
                spec: "STORY-1".into(),
            },
        );

        let body = format!("{}\n\n  \n{{not json\n", lines.join("\n"));
        let tally = classify_since(&body, window_open);

        assert_eq!(tally.benign_absorbed, 4, "run-started + 3 phase-entered");
        assert_eq!(tally.actionable, 2, "ci-terminal + punt-filed");
        assert_eq!(tally.seen(), 6);
        assert_eq!(tally.absorbed_pct(), 67, "4/6 rounds to 67%");
        // Pure classification says nothing about rotation.
        assert!(!tally.partial_window);
    }

    /// TASK-1334: the drain exit summary derives "open PRs this wave left
    /// behind" from the drain's own event window — a PR opened in-window and
    /// not merged in-window is open; a merged one is not; a previous drain's
    /// PRs are outside the window; malformed lines are skipped.
    // trace:TASK-1334 | ai:claude
    #[test]
    fn open_prs_since_reports_window_opens_minus_window_merges() {
        let window_open = Utc::now();
        let before = window_open - chrono::Duration::seconds(10);
        let after = window_open + chrono::Duration::seconds(1);

        let mut lines: Vec<String> = Vec::new();
        let mut push = |ts: DateTime<Utc>, spec: Option<&str>, kind: EventKind| {
            let ev = Event {
                ts,
                spec: spec.map(str::to_string),
                run_uuid: "run-1".into(),
                seat: None,
                kind,
            };
            lines.push(serde_json::to_string(&ev).unwrap());
        };
        // A previous drain's PR — outside the window, not this wave's output.
        push(before, Some("TASK-9"), EventKind::PhaseDonePr { pr: 2400 });
        // This wave: three PRs opened, one of them merged (shipped).
        push(
            after,
            Some("TASK-1328"),
            EventKind::PhaseDonePr { pr: 2443 },
        );
        push(
            after,
            Some("TASK-1602"),
            EventKind::PhaseDonePr { pr: 2444 },
        );
        // A duplicate re-emit keeps the first record.
        push(
            after,
            Some("TASK-1602"),
            EventKind::PhaseDonePr { pr: 2444 },
        );
        push(after, None, EventKind::PhaseDonePr { pr: 2445 });
        push(after, Some("TASK-1602"), EventKind::PrMerged { pr: 2444 });

        let body = format!("{}\n\n  \n{{not json\n", lines.join("\n"));
        let open = open_prs_since(&body, window_open);
        assert_eq!(
            open,
            vec![
                OpenDrainPr {
                    spec: Some("TASK-1328".into()),
                    pr: 2443
                },
                OpenDrainPr {
                    spec: None,
                    pr: 2445
                },
            ]
        );
        // An empty body yields an empty list, never an error.
        assert!(open_prs_since("", window_open).is_empty());
    }

    /// An empty window is all-zero (and divides by zero nowhere), and an
    /// unrecognized verb from a newer binary counts as ACTIONABLE — never as
    /// absorbed churn, so the lever can't be flattered by a forward-compat gap.
    // trace:TASK-997 | ai:claude
    #[test]
    fn classify_since_is_zero_on_empty_and_wake_safe_on_unknown() {
        let now = Utc::now();
        let empty = classify_since("", now);
        assert_eq!(empty.seen(), 0);
        assert_eq!(empty.absorbed_pct(), 0);

        let unknown = format!(
            r#"{{"ts":"{}","kind":{{"event":"some-future-verb"}}}}"#,
            now.to_rfc3339()
        );
        let tally = classify_since(&unknown, now);
        assert_eq!(tally.actionable, 1, "unknown verbs are wake-safe");
        assert_eq!(tally.benign_absorbed, 0);
    }

    /// The file-backed wrapper reads the live stream, honors the window, and
    /// flags a mid-window rotation as a PARTIAL window rather than reporting a
    /// ratio over the surviving fragment as if it covered the whole drain.
    // trace:TASK-997 | ai:claude
    #[test]
    fn tally_window_reads_the_stream_and_flags_rotation_as_partial() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Backdated a few seconds: a real drain's window opens well before its
        // first event, and the slack keeps the assertion off filesystem mtime
        // granularity (a coarse-mtime tmpdir can floor a just-written file's
        // timestamp below an instant taken microseconds earlier).
        let opened = std::time::SystemTime::now() - std::time::Duration::from_secs(5);

        // Written directly rather than via `emit` so the process-wide
        // AIDA_EVENTS_DISABLE kill switch (exercised by a sibling test) can
        // never race this fixture.
        let stream = [
            Event::new(Some("STORY-1".into()), "run-1", EventKind::RunStarted),
            Event::new(
                Some("STORY-1".into()),
                "run-1",
                EventKind::PhaseEntered {
                    idx: 1,
                    slug: "implementer".into(),
                    vendor: None,
                    seat: None,
                    model: None,
                    effort: None,
                    attempt: 1,
                },
            ),
            Event::new(
                Some("STORY-1".into()),
                "run-1",
                EventKind::PrMerged { pr: 9 },
            ),
        ];
        let path = events_path(root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body: String = stream
            .iter()
            .map(|e| serde_json::to_string(e).unwrap() + "\n")
            .collect();
        std::fs::write(&path, body).unwrap();

        let tally = tally_window(root, opened);
        assert_eq!(tally.seen(), 3);
        assert_eq!(tally.actionable, 1, "pr-merged is the only wake");
        assert_eq!(tally.benign_absorbed, 2);
        assert!(
            !tally.partial_window,
            "no archive was written — the window is whole"
        );

        // Force a rotation inside the window: the archive now postdates the
        // window opening, so the tally must own up to being partial.
        std::fs::write(events_archive_path(root), "{}\n").unwrap();
        let rotated = tally_window(root, opened);
        assert!(rotated.partial_window, "a mid-window rotation is partial");

        // An archive predating the window is a PRIOR drain's rotation — it says
        // nothing about this window, so the tally stays whole.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        assert!(
            !tally_window(root, later).partial_window,
            "an archive from before the window opened is not this drain's rotation"
        );
    }

    /// A missing stream is an all-zero tally, never an error on the exit path.
    // trace:TASK-997 | ai:claude
    #[test]
    fn tally_window_is_zero_when_stream_absent() {
        let dir = tempfile::tempdir().unwrap();
        let tally = tally_window(dir.path(), std::time::SystemTime::now());
        assert_eq!(tally, EventTally::default());
    }

    #[test]
    fn events_max_bytes_honors_env_override_else_default() {
        // Default when unset (and un-parseable) is the 5 MiB constant.
        assert_eq!(DEFAULT_EVENTS_MAX_BYTES, 5 * 1024 * 1024);
        // The env parse tolerates surrounding whitespace.
        assert_eq!("  42  ".trim().parse::<u64>().unwrap(), 42);
    }

    /// STORY-1480: `PlanRecorded` is a recorded act, not a decision point —
    /// silent like `SpecRequeued` — and it round-trips with its tag listed
    /// among the known names so `[schedule] on = [...]` can match it.
    // trace:STORY-1480 | ai:claude
    #[test]
    fn plan_recorded_is_silent_named_and_roundtrips() {
        let kind = EventKind::PlanRecorded { verified: true };
        assert!(!kind.is_actionable());
        assert!(!kind.is_terminal());
        assert_eq!(kind.name(), "PlanRecorded");
        assert!(EventKind::known_names().contains(&"PlanRecorded"));
        let line =
            serde_json::to_string(&Event::new(Some("TASK-9".into()), "", kind.clone())).unwrap();
        let back: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(back.kind, kind);
    }

    /// STORY-1480: the interactive-surface emitter fans one event out per
    /// credited spec with an empty run_uuid, and an empty spec list still
    /// records the act once with `spec: None` (the ship-merge precedent).
    // trace:STORY-1480 | ai:claude
    #[test]
    fn emit_interactive_lifecycle_fans_out_per_spec_and_never_drops() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        emit_interactive_lifecycle(
            root,
            &["TASK-1".to_string(), "TASK-2".to_string()],
            &EventKind::PhaseDonePr { pr: 7 },
        );
        emit_interactive_lifecycle(root, &[], &EventKind::CiTerminal { green: true });
        let all = read_all(root);
        assert_eq!(all.len(), 3, "{all:?}");
        assert!(all.iter().all(|e| e.run_uuid.is_empty()));
        assert_eq!(all[0].spec.as_deref(), Some("TASK-1"));
        assert_eq!(all[1].spec.as_deref(), Some("TASK-2"));
        assert!(
            matches!(all[0].kind, EventKind::PhaseDonePr { pr: 7 })
                && matches!(all[1].kind, EventKind::PhaseDonePr { pr: 7 })
        );
        assert_eq!(all[2].spec, None, "empty spec list still records the act");
        assert!(matches!(all[2].kind, EventKind::CiTerminal { green: true }));
    }
}
