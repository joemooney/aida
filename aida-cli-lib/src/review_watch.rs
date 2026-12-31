//! Review discovery, dispatch, head-change supersede, and the report-only
//! ship-readiness verdict with its once-only advisor wake.
// trace:TASK-1945 trace:TASK-1993 | ai:codex
use crate::gate::review_publication::{self, admission};
use anyhow::{Context, Result};
use clap::Args;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

// The landing reconciler discovers through the same pinned forge reads.
// trace:STORY-2768 | ai:claude
#[path = "review_watch_forge.rs"]
pub(crate) mod forge;
// Every process signal lives here, behind pidfd identity checks.
// trace:TASK-1945 | ai:claude
#[path = "review_watch_signal.rs"]
mod signal;
// Ship readiness: report only. trace:TASK-1945 | ai:claude
#[path = "review_watch_ready.rs"]
mod ready;
// The project's required checks also gate the live-binary promote.
// trace:STORY-1689 | ai:claude
pub(crate) use ready::required_checks;
// The author's findings mail and the round-cap wake. trace:TASK-1945 | ai:claude
#[path = "review_watch_notice.rs"]
mod notice;
// The watcher's one branch write: updating a stale head whose author is
// gone, else routing it to the advisor. trace:BUG-2426 | ai:claude
#[path = "review_watch_update.rs"]
mod update;
// trace:BUG-2991 | ai:Codex
#[derive(Debug)]
pub(crate) struct LoopWait(pub(crate) &'static str);
impl std::fmt::Display for LoopWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for LoopWait {}
// trace:STORY-2571 | ai:codex
#[path = "review_watch_service.rs"]
pub(crate) mod service;
#[path = "advisor_loop_train.rs"]
mod train;
#[allow(dead_code)] // Shared engine also contains review-watch-only entry points.
#[path = "review_watch_train_service.rs"]
pub(crate) mod train_service;

#[path = "review_watch_pause.rs"]
mod pause;
// trace:BUG-3078 | ai:claude
#[path = "review_watch_refusal.rs"]
mod refusal;
// trace:BUG-2703 | ai:claude
pub(crate) use pause::control_actor;

#[derive(Args, Debug, Clone)]
pub struct ReviewWatchArgs {
    #[command(subcommand)]
    control: Option<pause::Control>,
    /// Discover and dispatch once, then leave admitted reviews running.
    #[arg(long)]
    pub once: bool,
    /// Seconds between discovery passes (default 10).
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=3600), hide_default_value = true)]
    pub interval: u64,
    /// Maximum watcher-launched reviews across instances: 1–8 (config default, otherwise 2).
    // trace:TASK-3472 | ai:codex
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=8))]
    pub max_concurrent: Option<u8>,
    /// Vendor: claude, codex, or agy; omit for ordinary queue-work selection.
    #[arg(long, value_parser = ["claude", "codex", "agy"], hide_possible_values = true)]
    pub vendor: Option<String>,
    /// Operator recovery: forget every recorded attempt for one change
    /// (`PR-N` or `MR-N`) so its current head can be reviewed again, after
    /// confirming no reviewer for it is still running. Refused while any
    /// recorded process for it is alive.
    #[arg(long, value_name = "KEY", conflicts_with = "once")]
    pub release: Option<String>,
    #[arg(long, hide = true)]
    launch_reservation: Option<String>,
}

const LIMIT: u64 = 2 * 1024 * 1024;
/// A service log larger than this is rotated before the next pass opens it.
// trace:BUG-2919 | ai:claude
const LOG_LIMIT: u64 = 1024 * 1024;
const STATE: &str = "state.json";
pub(crate) const WATCH_HEAD: &str = "AIDA_REVIEW_WATCH_HEAD";
const MAX_ENTRIES: usize = 2000;
// Tests shorten the claim retry window so a contention test stays fast.
const CLAIM_DEADLINE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(5)
};
const DIAGNOSTIC_LIMIT: usize = 512;
// trace:TASK-3808 | ai:codex
const DEFAULT_MAX_ROUNDS: usize = 2;
// How long a superseded review has to exit after its terminate request
// before it is killed. Tests shorten it. trace:TASK-1945 | ai:claude
const SUPERSEDE_GRACE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(20)
};
// trace:BUG-2863 | ai:codex
const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);
/// One try's time for the ownership locks, and its wait for the lease-write lock.
const SETTLE_TRY: std::time::Duration = std::time::Duration::from_secs(10);
const SETTLE_LEASE_WAIT: std::time::Duration = std::time::Duration::from_millis(200);
// An admission.lock waiter waits 1 s (50 tries of 20 ms). Leave time for it
// while sharing 600 ms across lookups. The lease-write wait stays at 200 ms.
const LOST_RECEIPT_WAIT: std::time::Duration = std::time::Duration::from_millis(600);
// How often one head's readiness is re-evaluated: each evaluation costs
// several forge reads. Tests evaluate every pass. trace:TASK-1945 | ai:claude
const READY_INTERVAL: chrono::Duration = if cfg!(test) {
    chrono::Duration::zero()
} else {
    chrono::Duration::seconds(120)
};
// How long a review process recorded in another PID namespace (one this
// observer cannot probe) keeps its slot: well past the one-hour bound
// `aida dispatch` puts on a review run, so expiry is evidence it is gone.
// trace:BUG-2425 | ai:claude
const FOREIGN_IDENTITY_TTL: chrono::Duration = chrono::Duration::hours(4);
// Wakes kept per change: current-head ones only, so two at most.
const MAX_WAKES: usize = 8;

/// Marks a failure of the whole watcher state (missing, corrupt, unsafe), the
/// only error that stops a continuous watcher; per-change errors are logged.
// trace:TASK-1993 | ai:claude
#[derive(Debug)]
struct GlobalState;
impl std::fmt::Display for GlobalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("review-watch state is unusable; inspect .aida/review-watch/state.json")
    }
}

fn bounded_diagnostic(text: &str) -> String {
    let mut out: String = text
        .chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .collect();
    if out.len() > DIAGNOSTIC_LIMIT {
        let mut cut = DIAGNOSTIC_LIMIT - 3;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("...");
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Identity {
    // Absent fields are omitted only so a legacy record round-trips
    // unchanged. New captures always stamp both, so state this binary writes
    // does NOT parse under a pre-BUG-2425 binary after `aida dev rollback`
    // (deny_unknown_fields); that break is accepted (single-user substrate,
    // clear the review-watch state by hand if rolling back).
    // trace:BUG-2425 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_namespace: Option<u64>,
    // When the identity was recorded: the backstop for a process this
    // observer cannot probe. trace:BUG-2425 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_at: Option<chrono::DateTime<chrono::Utc>>,
    pid: u32,
    start: String,
    boot: String,
}
/// Process identity equality: the same kernel process, regardless of when it
/// was observed. `recorded_at` is observation metadata (the foreign-namespace
/// backstop clock) and must not make two reads of one process differ.
// trace:BUG-2425 | ai:claude
impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        // trace:TASK-3365 | ai:codex
        match (self.process_identity(), other.process_identity()) {
            (Some(left), Some(right)) => left == right,
            // Preserve exact comparison for legacy round trips, without
            // treating incomplete evidence as a live kernel identity.
            _ => {
                self.pid_namespace == other.pid_namespace
                    && self.pid == other.pid
                    && self.start == other.start
                    && self.boot == other.boot
            }
        }
    }
}
impl Eq for Identity {}
impl Identity {
    fn current() -> Result<Self> {
        // Fail closed: receipts need a verified local procfs coordinate view.
        // Restricted/masked procfs must not mint a partial caller identity.
        // trace:TASK-3365 | ai:codex
        Self::current_from(aida_core::proc_identity::ProcIdentity::capture(
            std::process::id(),
        ))
    }
    fn current_from(
        capture: std::result::Result<aida_core::proc_identity::ProcIdentity, String>,
    ) -> Result<Self> {
        capture.map(Self::from_process_identity).map_err(|why| anyhow::anyhow!(
            "cannot record review-watch caller identity: {why}; retry from a host with a complete, local /proc view; existing reservations remain held"
        ))
    }
    fn child(child: &Child) -> Result<Self> {
        aida_core::proc_identity::ProcIdentity::capture_child(child)
            .map(Self::from_process_identity)
            .map_err(anyhow::Error::msg)
    }
    #[cfg(test)]
    fn of(pid: u32) -> Result<Self> {
        let identity =
            aida_core::proc_identity::ProcIdentity::capture(pid).map_err(anyhow::Error::msg)?;
        Ok(Self::from_process_identity(identity))
    }
    fn from_process_identity(identity: aida_core::proc_identity::ProcIdentity) -> Self {
        Self {
            pid_namespace: Some(identity.pidns_inode),
            recorded_at: Some(chrono::Utc::now()),
            pid: identity.pid,
            start: format!("linux-starttime:{}", identity.starttime),
            boot: identity.boot_id,
        }
    }
    // Keep the strict persisted wire format readable by rollback binaries.
    // Missing legacy evidence is unknown; never recapture a recorded PID.
    // trace:TASK-3365 | ai:codex
    fn process_identity(&self) -> Option<aida_core::proc_identity::ProcIdentity> {
        let ticks = self
            .start
            .strip_prefix("linux-starttime:")?
            .parse::<u64>()
            .ok()?;
        aida_core::proc_identity::ProcIdentity::from_record(
            &aida_core::process_probe::ProcessIdentity {
                pid: self.pid,
                start: format!("linux:{}:{ticks}", self.boot),
            },
            self.pid_namespace,
        )
    }
    fn verdict(&self) -> aida_core::proc_identity::Verdict {
        use aida_core::proc_identity::{observe, UnknownReason, Verdict};
        self.process_identity().map_or(
            Verdict::ForeignUnknown(UnknownReason::MissingIdentity),
            |identity| observe(&identity, true),
        )
    }
    /// Capacity policy is separate from kernel process observation.
    // trace:TASK-3365 | ai:codex
    fn alive(&self) -> bool {
        self.alive_with_verdict(self.verdict())
    }
    // trace:TASK-3367 | ai:codex
    fn alive_with_verdict(&self, verdict: aida_core::proc_identity::Verdict) -> bool {
        use aida_core::proc_identity::Verdict;
        match verdict {
            Verdict::Alive => true,
            Verdict::Dead(_) => false,
            // Every unknown observation uses the reservation backstop, including
            // read failures in an otherwise observable local PID namespace.
            Verdict::ForeignUnknown(_) => {
                self.within_foreign_backstop(chrono::Utc::now(), boot_id().ok().as_deref())
            }
        }
    }
}
impl Identity {
    /// This observer shares the PID namespace the identity was recorded in.
    // trace:BUG-2425 | ai:claude
    fn observable(&self) -> bool {
        aida_core::pid_observer::PidObserver::current().can_observe(self.pid_namespace)
    }
    /// A process in another PID namespace cannot be probed from here, and
    /// that absence proves nothing — but independent evidence still ends it:
    /// a reboot (the boot id changed), or its record outliving
    /// [`FOREIGN_IDENTITY_TTL`]. A legacy record with no `recorded_at` keeps
    /// its reservation until a reboot or an observer in its namespace.
    // trace:BUG-2425 | ai:claude
    fn within_foreign_backstop(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        boot: Option<&str>,
    ) -> bool {
        if boot.is_some_and(|boot| boot != self.boot) {
            return false;
        }
        self.recorded_at
            .is_none_or(|at| now - at <= FOREIGN_IDENTITY_TTL)
    }
}
fn boot_id() -> Result<String> {
    Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .into())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    // Peer ownership is cached until the head changes or operator recovery.
    RemoteHeld,
    Reserved,
    Running,
    Completed,
    Failed,
    // The dispatcher observed queue work exit unsuccessfully. Terminal: it
    // frees capacity. Missing-verdict retries are bounded below.
    // trace:TASK-1993 | ai:claude
    // trace:BUG-2518 | ai:codex
    Exited,
    // A newer head made this review obsolete: its processes are being
    // stopped. Still active, so it keeps its capacity slot, and no new
    // descendant may be recorded. trace:TASK-1945 | ai:claude
    Superseding,
    // Every process of the superseded review is confirmed gone. Terminal.
    Superseded,
}

/// The durable supersede receipt: written before any signal, and each signal
/// is claimed here (under the per-change lock) before it is sent, so two
/// watchers never signal twice.
// trace:TASK-1945 | ai:claude
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Supersede {
    by: String,
    requested_at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    term_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kill_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagnostic: Option<String>,
}

// trace:BUG-2758 | ai:codex
// Persist the counter and deadline together once either carries retry state.
// trace:TASK-3892 | ai:codex
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
struct PickupRetry {
    #[serde(default)]
    pickup_retries: u8,
    #[serde(default)]
    pickup_retry_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl PickupRetry {
    fn unused(&self) -> bool {
        self.pickup_retries == 0 && self.pickup_retry_at.is_none()
    }
}

/// Process exit is confirmed and a completion receipt is owed.
// trace:BUG-2863 | ai:codex
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settle {
    /// Identifies one in-flight try. A result with another nonce is stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
    /// Identity and time of the last try, retained between tries.
    settler: Identity,
    tried_at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_error_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}
impl Settle {
    // A try dated in the future is expired after a clock rollback.
    fn recent(at: chrono::DateTime<chrono::Utc>) -> bool {
        (chrono::Utc::now() - at)
            .to_std()
            .is_ok_and(|age| age < SETTLE_LIMIT)
    }

    fn live(&self) -> bool {
        Self::recent(self.tried_at) && self.settler.alive()
    }

    fn valid(&self) -> bool {
        let nonce = self.nonce.as_deref();
        let error = self.error.as_deref();
        self.settler.pid > 0
            && !self.settler.start.is_empty()
            && !self.settler.boot.is_empty()
            && nonce.is_none_or(|n| uuid::Uuid::parse_str(n).is_ok())
            && error.is_none_or(|e| e.len() <= DIAGNOSTIC_LIMIT)
    }

    // Reporting readers also deserialize directly, without validate_state.
    fn deserialize_checked<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<Self>, D::Error> {
        let settle = Option::<Self>::deserialize(deserializer)?;
        if settle.as_ref().is_some_and(|s| !s.valid()) {
            return Err(serde::de::Error::custom("invalid review-watch settlement"));
        }
        Ok(settle)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Attempt {
    // Pin distributed mode through child launch, even if configuration vanishes.
    // trace:STORY-2492 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission_hub: Option<admission::Hub>,
    // Exact pre-spawn lease; terminal process proof cannot release a replacement.
    // trace:BUG-2498 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_lease: Option<String>,
    head: String,
    token: String,
    vendor: Option<String>,
    phase: Phase,
    identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagnostic: Option<String>,
    // The spawned dispatcher, recorded by the parent so any watcher can see
    // a reservation whose dispatcher exited before claiming it.
    // trace:TASK-1993 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatcher: Option<Identity>,
    // Set just before queue work is spawned; `worker` then records that child.
    // Queue work outlives a killed dispatcher, so a claimed attempt is freed
    // only once both processes are provably gone. trace:TASK-1993 | ai:claude
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    spawning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker: Option<Identity>,
    // Queue work in turn marks `reviewer_spawning` and records the reviewer
    // process that actually carries the review; it can outlive both.
    // trace:TASK-1993 | ai:claude
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reviewer_spawning: bool,
    // One automatic retry for setup exits; a persistent refusal stays visible.
    // trace:BUG-2450 | ai:codex
    #[serde(default)]
    setup_retry: bool,
    // trace:BUG-2720 | ai:codex
    #[serde(flatten, skip_serializing_if = "PickupRetry::unused")]
    pickup: PickupRetry,
    // trace:STORY-2401 | ai:codex
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retryable_fetch: bool,
    // Persist across attempt replacement; three dispatches maximum per head.
    // trace:STORY-2401 | ai:codex
    #[serde(default)]
    fetch_failures: u8,
    // Missing-verdict and WAITING retries share a budget across replacements/restarts.
    // trace:BUG-2518 trace:BUG-2521 | ai:codex
    #[serde(default)]
    no_verdict_attempts: u8,
    #[serde(default)]
    no_verdict_retry_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer: Option<Identity>,
    // The dispatcher's process group (it leads it), recorded by the watcher
    // that spawned it. Absent in older state: no group sweep then.
    // trace:TASK-1945 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pgid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supersede: Option<Supersede>,
    // trace:BUG-2863 | ai:codex
    #[serde(
        default,
        deserialize_with = "Settle::deserialize_checked",
        skip_serializing_if = "Option::is_none"
    )]
    settle: Option<Settle>,
}
impl Attempt {
    // trace:BUG-2863 | ai:codex
    fn settling(&self) -> bool {
        self.settle.as_ref().is_some_and(Settle::live)
    }

    /// Recorded processes, leaf first: reviewer, queue work, dispatcher.
    // trace:TASK-1945 | ai:claude
    fn recorded(&self) -> Vec<&Identity> {
        let mut out: Vec<&Identity> = Vec::new();
        for process in [
            &self.reviewer,
            &self.worker,
            &self.identity,
            &self.dispatcher,
        ]
        .into_iter()
        .flatten()
        {
            if !out.contains(&process) {
                out.push(process);
            }
        }
        out
    }
    /// Queue work and the reviewer it launched are both provably gone, or
    /// were never started. A process marked spawning but never recorded
    /// counts as possibly alive.
    // trace:TASK-1993 | ai:claude
    fn descendants_gone(&self) -> bool {
        let gone = |spawning: bool, process: &Option<Identity>| {
            !spawning || process.as_ref().is_some_and(|p| !p.alive())
        };
        gone(self.spawning, &self.worker) && gone(self.reviewer_spawning, &self.reviewer)
    }
    // No process-bound claim or descendant launch ever started this review.
    // Keep this proof separate from authority to cancel a distributed claim.
    // trace:BUG-2518 | ai:codex
    fn unclaimed_before_spawn(&self) -> bool {
        self.identity.is_none()
            && matches!(self.phase, Phase::Reserved | Phase::Superseding)
            && !self.spawning
            && !self.reviewer_spawning
            && self.worker.is_none()
            && self.reviewer.is_none()
    }
    // Call only after proving the dispatcher exited. Hub cancellation authority
    // is checked separately; local budget accounting depends only on spawn proof.
    // trace:BUG-2518 | ai:codex
    fn unclaimed_exit_phase(&self) -> Phase {
        if self.unclaimed_before_spawn() {
            Phase::Failed
        } else {
            Phase::Exited
        }
    }
    fn unrecorded_descendant(&self) -> bool {
        (self.spawning && self.worker.is_none())
            || (self.reviewer_spawning && self.reviewer.is_none())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Notice {
    message: aida_core::mailbox::Message,
    sent: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Entry {
    attempts: Vec<Attempt>,
    // Never written: retained rounds live in history/<key>.json. Still read
    // (and validated) so an older state file loads, and dropped on the next
    // write. trace:TASK-1955 | ai:claude (TASK-1-414)
    #[serde(default, skip_serializing)]
    historical_keys: BTreeSet<crate::gate::review_verdict::RecordingKey>,
    notices: BTreeMap<String, Notice>,
    // Advisor ready wakes for the current head, keyed `<head>:<kind>`.
    // trace:TASK-1945 | ai:claude
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    wakes: BTreeMap<String, Notice>,
    // Author findings mails for the current head, keyed
    // `<head>:<verdict digest>`. trace:TASK-1945 | ai:claude
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    findings: BTreeMap<String, Notice>,
    // The advisor's round-cap wake for the last configured cap reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cap: Option<Notice>,
    // Absent on legacy receipts, which used the built-in default.
    // trace:TASK-3808 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cap_max_rounds: Option<usize>,
    // The last readiness report, for display only: never authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    readiness: Option<Reported>,
    // The branch update the watcher requested for a stale overlapping head.
    // trace:BUG-2426 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    update: Option<update::BranchUpdate>,
    // Why the current head is parked (skipped and not reviewed), since when:
    // what `aida awaiting` lists. Display only. trace:BUG-2426 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skipped: Option<Reported>,
    // The exact mailbox ID of every notice this entry delivered, saved when
    // its receipt is marked sent and kept after the receipt is replaced, so
    // the notices can be archived when the change closes. A value of another
    // type loads as empty; nesting beyond the JSON reader's limit does not.
    // trace:BUG-2986 | ai:claude
    #[serde(
        default,
        skip_serializing_if = "BTreeSet::is_empty",
        deserialize_with = "readable_ids"
    )]
    sent_ids: BTreeSet<String>,
}
// trace:BUG-2986 | ai:claude
fn readable_ids<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeSet<String>, D::Error> {
    let raw = serde_json::Value::deserialize(d)?;
    let ids = raw.as_array().into_iter().flatten();
    Ok(ids
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect())
}
impl Entry {
    fn is_empty(&self) -> bool {
        self.attempts.is_empty()
            && self.notices.is_empty()
            && self.wakes.is_empty()
            && self.findings.is_empty()
            && self.cap.is_none()
            && self.readiness.is_none()
            && self.update.is_none()
            && self.skipped.is_none()
            // trace:BUG-2986 | ai:claude
            && self.sent_ids.is_empty()
    }
}
/// One readiness report: the head it judged, the verdict line, and when.
// trace:TASK-1945 | ai:claude
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Reported {
    head: String,
    line: String,
    checked_at: chrono::DateTime<chrono::Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    version: u8,
    repository: String,
    // Diagnostic: limit of the last watcher to select under the lock. Each
    // watcher applies its own configured cap; this is not a shared policy.
    // trace:TASK-3735 | ai:codex
    max_concurrent: u8,
    entries: BTreeMap<String, Entry>,
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no pointers and has no preconditions.
    unsafe { libc::geteuid() }
}

/// Pin runtime directories, then open files relative to the pinned handle.
/// In particular a FIFO or symlink can never make a state read block or escape.
struct Directory {
    handle: File,
}
// When enabled, captures successful failures.json writes in this thread.
// trace:STORY-2859 | ai:codex
#[cfg(test)]
thread_local!(static WRITTEN: std::cell::RefCell<Option<Vec<Vec<u8>>>> = const { std::cell::RefCell::new(None) });

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let handle = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = handle.metadata()?;
        anyhow::ensure!(
            meta.is_dir() && meta.uid() == effective_uid() && meta.mode() & 0o022 == 0,
            "unsafe review-watch directory {}",
            path.display()
        );
        Ok(Self { handle })
    }
    // The shared .aida root and canonical history use the repository's ordinary
    // group-writable directory policy. Watch-owned subdirectories stay strict.
    // trace:TASK-1993 | ai:codex
    fn shared(path: &Path) -> Result<Self> {
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        Self::existing(path)?.context("shared review runtime directory disappeared")
    }
    fn existing(path: &Path) -> Result<Option<Self>> {
        let handle = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(handle) => handle,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let meta = handle.metadata()?;
        anyhow::ensure!(
            meta.is_dir() && meta.uid() == effective_uid() && meta.mode() & 0o002 == 0,
            "unsafe review history directory {}",
            path.display()
        );
        Ok(Some(Self { handle }))
    }
    fn path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.handle.as_raw_fd()))
    }
    fn file(&self, name: &str, create: bool) -> Result<File> {
        self.open_file(name, create, false)
    }
    fn open_file(&self, name: &str, create: bool, history: bool) -> Result<File> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(create)
            .create(create)
            .truncate(false);
        self.open_checked(name, history, &mut options)
    }
    /// A service log, opened for append with the same checks as [`Self::file`]
    /// (state files never append). Past [`LOG_LIMIT`] it first becomes
    /// `<name>.1`, replacing an older one; a failed rename keeps the current
    /// file, since a log problem never stops a pass. trace:BUG-2919 | ai:claude
    fn log(&self, name: &str) -> Result<File> {
        let size = self
            .open_file(name, false, false)
            .and_then(|f| Ok(f.metadata()?.len()));
        if size.is_ok_and(|len| len > LOG_LIMIT) {
            let _ = std::fs::rename(
                self.path().join(name),
                self.path().join(format!("{name}.1")),
            );
        }
        self.open_checked(name, false, OpenOptions::new().append(true).create(true))
    }
    fn open_checked(&self, name: &str, history: bool, options: &mut OpenOptions) -> Result<File> {
        let file = options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.path().join(name))
            .with_context(|| format!("open review-watch runtime file {name}"))?;
        let meta = file.metadata()?;
        anyhow::ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && if history {
                    matches!(meta.mode() & 0o777, 0o600 | 0o640 | 0o644 | 0o660 | 0o664)
                } else {
                    meta.mode() & 0o777 == 0o600
                }
                && meta.uid() == effective_uid(),
            "unsafe review-watch file {name}"
        );
        Ok(file)
    }
    fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        self.read_file(name, false)
    }
    fn read_file(&self, name: &str, history: bool) -> Result<Option<Vec<u8>>> {
        let file = match self.open_file(name, false, history) {
            Ok(file) => file,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None)
            }
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 <= LIMIT,
            "review-watch file exceeds size limit"
        );
        Ok(Some(bytes))
    }
    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        anyhow::ensure!(
            bytes.len() as u64 <= LIMIT,
            "review-watch state exceeds size limit"
        );
        let mut temp = tempfile::NamedTempFile::new_in(self.path())?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(self.path().join(name)).map_err(|e| e.error)?;
        self.handle.sync_all()?;
        #[cfg(test)]
        if name == "failures.json" {
            WRITTEN.with_borrow_mut(|writes| {
                if let Some(writes) = writes {
                    writes.push(bytes.to_vec());
                }
            });
        }
        Ok(())
    }
    // trace:BUG-2746 | ai:codex
    fn admission_lock(&self, activity: &str) -> Result<RuntimeLock> {
        self.admission_lock_with(|file| {
            let pid = std::process::id();
            let identity = aida_core::proc_identity::ProcIdentity::capture(pid)
                .map_err(std::io::Error::other)?;
            writeln!(
                file,
                "{pid} {} {} {activity}",
                identity.starttime,
                chrono::Utc::now().timestamp()
            )
        })
    }

    fn admission_lock_with(
        &self,
        record: impl FnOnce(&mut File) -> std::io::Result<()>,
    ) -> Result<RuntimeLock> {
        let mut lock = self.lock("admission.lock")?;
        if lock.0.set_len(0).is_ok() && record(&mut lock.0).is_err() {
            let _ = lock.0.set_len(0);
        }
        Ok(lock)
    }

    fn lock(&self, name: &str) -> Result<RuntimeLock> {
        let file = self.file(name, true)?;
        // Retry brief concurrent transactions; a holder that outlasts the
        // bounded retry window still yields WouldBlock to the caller.
        // trace:TASK-1993 | ai:claude
        let mut attempts = 0;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(RuntimeLock(file, name == "admission.lock")),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && attempts < 50 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e)
                    if name == "admission.lock" && e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    let mut record = String::new();
                    let summary = (&file)
                        .take(256)
                        .read_to_string(&mut record)
                        .ok()
                        .and_then(|_| {
                            let mut fields = record.strip_suffix('\n')?.splitn(4, ' ');
                            let pid = fields.next()?.parse().ok()?;
                            let start: u64 = fields.next()?.parse().ok()?;
                            let at = fields.next()?;
                            let meta = file.metadata().ok()?;
                            let locks = std::fs::read_to_string("/proc/locks").ok()?;
                            let holders = crate::admission_owner::flock_holders(
                                &locks,
                                meta.dev(),
                                meta.ino(),
                            );
                            (holders == [pid]
                                && aida_core::proc_identity::ProcIdentity::capture(pid)
                                    .ok()?
                                    .starttime
                                    == start)
                                .then_some((at, fields.next()?))
                        })
                        .and_then(|(at, activity)| {
                            let age = chrono::Utc::now()
                                .timestamp()
                                .checked_sub(at.parse().ok()?)?;
                            (age >= 0
                                && !activity.is_empty()
                                && !activity.chars().any(char::is_control))
                            .then(|| format!("last recorded activity {activity}, age {age}s"))
                        })
                        .unwrap_or_else(|| "activity and age unknown".into());
                    return Err(e)
                        .with_context(|| format!("review-watch lock busy: {name}; {summary}"));
                }
                Err(e) => return Err(e).with_context(|| format!("review-watch lock busy: {name}")),
            }
        }
    }
}

// Closing one descriptor does not release flock while a forked child retains
// the same open file description. End ownership at the transaction boundary,
// even when a child has not yet exec'd (Rust opens files with CLOEXEC).
// trace:TASK-3809 | ai:codex
pub(crate) struct RuntimeLock(File, bool);
impl Drop for RuntimeLock {
    fn drop(&mut self) {
        if self.1 {
            let _ = self.0.set_len(0);
        }
        if let Err(error) = FileExt::unlock(&self.0) {
            eprintln!("review-watch runtime unlock failed: {error}");
        }
    }
}

struct Store {
    runtime: Directory,
    dir: Directory,
    repository: String,
    max_rounds: usize,
    // The project root: `runtime`/`dir` paths are `/proc/self/fd` handles.
    // trace:TASK-1955 | ai:claude (TASK-2109)
    root: PathBuf,
}
impl Store {
    fn open(root: &Path, repository: &str) -> Result<Self> {
        let max_rounds = resolve_max_rounds(root)?;
        let runtime = Directory::shared(&root.join(".aida"))?;
        let dir = Directory::open(&runtime.path().join("review-watch"))?;
        Ok(Self {
            runtime,
            dir,
            repository: repository.into(),
            max_rounds,
            root: root.to_path_buf(),
        })
    }
    fn round_cap_reason(&self) -> String {
        format!(
            "{}-round review cap reached; route further work to the advisor",
            self.max_rounds
        )
    }
    fn load(&self) -> Result<State> {
        self.load_unchecked().context(GlobalState)
    }
    fn load_unchecked(&self) -> Result<State> {
        let initialized = self.dir.read("initialized")?.is_some();
        let state = match self.dir.read(STATE)? {
            Some(bytes) => serde_json::from_slice::<State>(&bytes)
                .context("invalid review-watch state; inspect .aida/review-watch/state.json")?,
            None => {
                anyhow::ensure!(!initialized, "review-watch state is missing after initialization; inspect existing reviews before recovery");
                State {
                    version: 1,
                    repository: self.repository.clone(),
                    max_concurrent: 2,
                    entries: BTreeMap::new(),
                }
            }
        };
        validate_state(&state, &self.repository)?;
        Ok(state)
    }
    fn transaction<T>(&self, key: &str, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        parse_key(key)?;
        // Every writer uses this ordering. No forge query, child wait or mail
        // delivery occurs while either lock is held.
        let _global = self
            .dir
            .admission_lock(&format!("review-watch updating {key}"))?;
        let _change = self.dir.lock(&format!("{key}.lock"))?;
        let mut state = self.load()?;
        let initialized = self.dir.read("initialized")?.is_some();
        let before = serde_json::to_vec(&state)?;
        let result = f(&mut state)?;
        // A change seen only to be skipped leaves no durable entry, so state
        // tracks reviewed/notified changes rather than every PR ever polled.
        // trace:TASK-1993 | ai:claude
        state.entries.retain(|_, e| !e.is_empty());
        validate_state(&state, &self.repository)?;
        if before != serde_json::to_vec(&state)? || !initialized {
            self.dir.write(STATE, &serde_json::to_vec_pretty(&state)?)?;
        }
        if !initialized {
            self.dir.file("initialized", true)?.sync_all()?;
            self.dir.handle.sync_all()?;
        }
        Ok(result)
    }
    /// Drop state for changes no longer open and non-draft. Discovery is
    /// complete or refused, so an absent key is closed, merged or draft. Live
    /// or ambiguous attempts are kept: their capacity is never released here.
    /// A re-opened change re-reads canonical history; a repeated notice reuses
    /// its deterministic mailbox ID and is not duplicated.
    // trace:TASK-1993 | ai:claude
    fn prune(&self, open: &BTreeSet<String>) -> Result<usize> {
        self.settle(Some(open))
    }
    /// Reconcile lost dispatchers under the admission lock, against the
    /// state as it is under that lock, and drop nothing: for a watcher that
    /// has yielded admission and so has no fresh list of open changes.
    /// It never judges an entry closed. A set of keys read before the lock
    /// was taken would not do instead: another watcher still finishing a pass
    /// can reserve a new change in between, and that reservation, not yet
    /// claimed by its dispatcher, would be discarded as closed (review round
    /// 4, finding 5).
    // trace:BUG-2703 | ai:claude
    fn reconcile(&self) -> Result<()> {
        self.settle(None).map(|_| ())
    }
    /// `open`: the changes discovery lists as open; entries of any other
    /// change are dropped once nothing of theirs can still be running.
    /// `None` drops no entry.
    fn settle(&self, open: Option<&BTreeSet<String>>) -> Result<usize> {
        // Every writer takes the global lock first, so it alone excludes them.
        let _global = self.dir.admission_lock("review-watch pruning state")?;
        let mut state = self.load()?;
        let bytes = serde_json::to_vec(&state)?;
        self.reconcile_lost_dispatchers(&mut state);
        let before = state.entries.len();
        state.entries.retain(|key, entry| {
            open.is_none_or(|open| open.contains(key))
                || entry.attempts.iter().any(|attempt| {
                    // Closed changes cannot retain local orphan reservations.
                    // Keep live/unknown descendants and distributed claims: a
                    // local discovery result cannot cancel hub authority.
                    // trace:BUG-2640 | ai:codex
                    // Keep an owed receipt and its log even after closure.
                    // trace:BUG-2863 | ai:codex
                    (active(attempt)
                        && (attempt.admission_hub.is_some()
                            || attempt.settle.is_some()
                            || (attempt.phase == Phase::Running && attempt.review_lease.is_some())))
                        || ((active(attempt)
                            || attempt.pgid.is_some()
                            || attempt.unrecorded_descendant())
                            && (!attempt.unclaimed_before_spawn()
                                || attempt.pgid.is_some()
                                || !attempt.recorded().is_empty())
                            && confirm(attempt).is_err())
                })
        });
        let removed = before - state.entries.len();
        if bytes != serde_json::to_vec(&state)? {
            validate_state(&state, &self.repository)?;
            self.dir.write(STATE, &serde_json::to_vec_pretty(&state)?)?;
        }
        self.prune_logs(&state);
        Ok(removed)
    }
    /// Remove dispatcher logs no recorded attempt names any more (its change
    /// closed, or a later head replaced the attempt). The per-change lock
    /// files stay: locks are permanent by design. Callers hold the global
    /// lock, so no dispatcher is being admitted meanwhile.
    // trace:TASK-1955 | ai:claude (TASK-2064)
    fn prune_logs(&self, state: &State) {
        let Ok(Some(logs)) = Directory::existing(&self.dir.path().join("logs")) else {
            return;
        };
        let live: BTreeSet<String> = state
            .entries
            .iter()
            .flat_map(|(key, e)| e.attempts.iter().map(move |a| log_name(key, &a.token)))
            .collect();
        let Ok(entries) = std::fs::read_dir(logs.path()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".log") && !live.contains(&name) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    /// `aida review watch --release KEY`: forget every attempt recorded for
    /// KEY once the operator confirms none is running. Refused while any
    /// recorded dispatcher, queue-work or reviewer process is alive.
    // trace:TASK-1955 | ai:claude (TASK-1-412)
    /// Also every content-filter hold of KEY, attempt or not: the person
    /// means the change. Returns (attempts, holds). trace:BUG-3078 | ai:claude
    fn release(&self, key: &str) -> Result<(usize, usize)> {
        self.transaction(key, |state| {
            let Some(entry) = state.entries.get_mut(key) else {
                return Ok((0, refusal::remove(&self.dir, |k, _| k == key)?));
            };
            let alive = entry.attempts.iter().any(|a| {
                [&a.identity, &a.dispatcher, &a.worker, &a.reviewer]
                    .into_iter()
                    .flatten()
                    .any(Identity::alive)
            });
            anyhow::ensure!(
                !alive,
                "a recorded review process for {key} is still running; let it finish first"
            );
            // trace:BUG-2863 | ai:codex
            anyhow::ensure!(
                !entry.attempts.iter().any(Attempt::settling),
                "the completed review of {key} is still being recorded; retry in a minute, or stop the watcher first"
            );
            let released = entry.attempts.len();
            entry.attempts.clear();
            entry.skipped = None;
            Ok((released, refusal::remove(&self.dir, |k, _| k == key)?))
        })
    }
    /// An attempt whose dispatcher is provably gone (its exact kernel start
    /// identity no longer runs) can never record its own outcome. Lost
    /// reviews share one receipt deadline so callers can hold the global lock.
    // trace:TASK-1993 | ai:claude
    fn reconcile_lost_dispatchers(&self, state: &mut State) {
        let mut receipt_deadline = None;
        for (key, entry) in state.entries.iter_mut() {
            for attempt in entry.attempts.iter_mut() {
                let (process, when) = match (&attempt.phase, &attempt.identity, &attempt.dispatcher)
                {
                    (Phase::Reserved, None, Some(dispatcher)) => {
                        (dispatcher, "before claiming its launch receipt")
                    }
                    // Queue work may outlive its dispatcher: both must be gone,
                    // and an unrecorded child stays ambiguous.
                    // trace:TASK-1993 | ai:claude
                    (Phase::Running, Some(identity), _) if attempt.descendants_gone() => {
                        (identity, "after claiming, without a terminal receipt")
                    }
                    _ => continue,
                };
                if process.alive() || (attempt.pgid.is_some() && confirm(attempt).is_err()) {
                    // A dead leader does not prove its process group exited.
                    // Preserve capacity until descendants are confirmed gone.
                    // trace:BUG-2640 | ai:codex
                    continue;
                }
                let tail = log_tail(self, &log_name(key, &attempt.token));
                let diagnostic = bounded_diagnostic(&format!(
                    "dispatcher {} exited {when}: {}",
                    process.pid,
                    tail.as_deref().unwrap_or("no log output")
                ));
                // A lost supervisor still owes its captured lease completion.
                // Confirm the whole attempt before publishing that evidence.
                // trace:TASK-3777 | ai:codex
                let diagnostic = if attempt.phase == Phase::Running {
                    // trace:BUG-2863 | ai:codex
                    match confirm(attempt).map_err(anyhow::Error::msg).and_then(|()| {
                        let Some(snapshot) = &attempt.review_lease else {
                            return Ok(true);
                        };
                        let until = *receipt_deadline.get_or_insert_with(|| {
                            std::time::Instant::now() + LOST_RECEIPT_WAIT
                        });
                        if std::time::Instant::now() >= until {
                            return Ok(false);
                        }
                        #[cfg(test)]
                        {
                            BEFORE_LOST_RECEIPT.with_borrow_mut(|slot| {
                                if let Some(probe) = slot.as_mut() {
                                    probe();
                                }
                            });
                        }
                        review_ended(&self.root, snapshot, until)
                    }) {
                        Ok(true) => diagnostic,
                        Ok(false) => continue,
                        Err(error) => bounded_diagnostic(&format!(
                            "{diagnostic}; review completion receipt refused; retained checkout requires recovery: {error:#}"
                        )),
                    }
                } else {
                    diagnostic
                };
                // Local recovery can prove no review started. A distributed
                // claim still requires its owner's explicit cancellation.
                // trace:BUG-2518 | ai:codex
                attempt.phase = if attempt.admission_hub.is_none() {
                    attempt.unclaimed_exit_phase()
                } else {
                    Phase::Exited
                };
                attempt.diagnostic = Some(diagnostic);
            }
        }
    }
    /// Blocking review identities this watcher has observed, kept per change
    /// outside state.json so pruning (a draft toggle, close and reopen) can
    /// never forget a consumed round.
    // trace:TASK-1993 | ai:claude
    fn retained(&self, key: &str) -> Result<BTreeSet<crate::gate::review_verdict::RecordingKey>> {
        let dir = Directory::open(&self.dir.path().join("history"))?;
        let Some(bytes) = dir.read(&format!("{key}.json"))? else {
            return Ok(BTreeSet::new());
        };
        // The directory bounds file size on read and write. Keep validating
        // existing keys even if the project lowered its configured cap.
        let keys: BTreeSet<crate::gate::review_verdict::RecordingKey> =
            serde_json::from_slice(&bytes).context("invalid retained review history")?;
        anyhow::ensure!(
            keys.iter().all(valid_recording_key),
            "invalid retained review history"
        );
        Ok(keys)
    }
    fn retain(
        &self,
        key: &str,
        keys: impl Iterator<Item = crate::gate::review_verdict::RecordingKey>,
        preserve_heads: bool,
    ) -> Result<()> {
        let mut retained = self.retained(key)?;
        let before = retained.len();
        // Preserve original heads even when fast policy deduplicates their
        // patch IDs: raising assurance to strict must recover those rounds.
        // trace:STORY-2763 | ai:codex
        for key in keys {
            if !preserve_heads && retained.len() >= self.max_rounds {
                break;
            }
            retained.insert(key);
        }
        if retained.len() != before {
            let dir = Directory::open(&self.dir.path().join("history"))?;
            dir.write(&format!("{key}.json"), &serde_json::to_vec(&retained)?)?;
        }
        Ok(())
    }
    fn history(&self, key: &str) -> Result<History> {
        self.read_history(key, false)
    }
    fn read_history(&self, key: &str, all_rounds: bool) -> Result<History> {
        let mut history = History {
            keys: self.retained(key)?,
            ..History::default()
        };
        // trace:STORY-2492 | ai:codex
        for (body, publication) in review_publication::watcher_history(&self.root, key)? {
            history.add(body.as_bytes(), &publication)?;
            let synced = crate::gate::review_verdict::parse_recorded_verdict(&body)
                .and_then(|v| v.reviewed_sha)
                .context("missing synced review head")?;
            if history.keys.iter().any(|k| {
                k.0.as_deref() == Some(&synced)
                    && !history
                        .files
                        .get(k)
                        .is_some_and(|f| f.contains(&publication))
            }) {
                review_publication::report(format!(
                    "synced review overrides retained local watcher history for {key} at {synced}"
                ));
            }
            history.keys.retain(|k| {
                k.0.as_deref() != Some(synced.as_str())
                    || history
                        .files
                        .get(k)
                        .is_some_and(|f| f.contains(&publication))
            });
            history.synced_heads.insert(synced);
        }
        // The collector may remove its handshake after appending to the shared
        // ledger. Missing local files must not spend another review attempt.
        // Use the strict reader so corrupt evidence cannot look like no review.
        // trace:BUG-2534 | ai:codex
        let ledger_root = crate::gate::ledger::store_root(&self.root)?;
        let change = crate::gate::ledger::ChangeKey::parse(key)
            .context("invalid review history change key")?;
        let events = crate::gate::ledger::checked::read_change_events(
            &ledger_root,
            change,
            &mut crate::gate::ledger::checked::Budget::default(),
        )
        .map_err(|error| anyhow::anyhow!("review history ledger unreadable: {error}"))?;
        for event in events {
            if let Some(record) = event.verdict_record() {
                history.add(
                    &serde_json::to_vec(record)?,
                    &format!(".aida/gate-ledger/{key}.jsonl"),
                )?;
            }
        }
        let Some(dir) = Directory::existing(&self.runtime.path().join("review-verdicts"))? else {
            return Ok(history);
        };
        // GitLab's ordinary standalone collector historically used PR-N too.
        let aliases = if let Some(number) = key.strip_prefix("MR-") {
            vec![key.to_string(), format!("PR-{number}")]
        } else {
            vec![key.to_string()]
        };
        for alias in aliases {
            if let Some(bytes) = dir.read_file(&format!("{alias}.json"), true)? {
                history.add(&bytes, &format!("{alias}.json"))?;
            }
            if !all_rounds && history.blocking() >= self.max_rounds {
                return Ok(history);
            }
            if let Some(archive) = Directory::existing(&dir.path().join(&alias))? {
                let mut names = Vec::new();
                for (index, entry) in std::fs::read_dir(archive.path())?.enumerate() {
                    anyhow::ensure!(index < 1000, "review archive exceeds admission scan limit");
                    let name = entry?
                        .file_name()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("non-UTF8 review archive entry"))?;
                    anyhow::ensure!(
                        names.len() < 1000,
                        "review archive exceeds admission scan limit"
                    );
                    if name.ends_with(".json") {
                        names.push(name);
                    }
                }
                names.sort();
                for name in names {
                    let bytes = archive
                        .read_file(&name, true)?
                        .context("review history disappeared during admission")?;
                    history.add(&bytes, &format!("{alias}/{name}"))?;
                    if !all_rounds && history.blocking() >= self.max_rounds {
                        return Ok(history);
                    }
                }
            }
        }
        Ok(history)
    }
    // trace:STORY-2763 | ai:codex
    fn history_for_head(&self, key: &str, head: &str) -> Result<History> {
        use crate::gate::review_freshness::{self as freshness, Freshness};
        let fast = freshness::for_head(&self.root, head) == Freshness::Fast;
        let mut history = self.read_history(key, fast)?;
        if !fast {
            return Ok(history);
        }
        let Some(base) = crate::trusted_config::local_trusted_default_branch_sha(&self.root) else {
            return Ok(history);
        };
        let mut patches = BTreeMap::new();
        for recording in history.blocking_keys().collect::<Vec<_>>() {
            let Some(sha) = recording.0.as_deref() else {
                continue;
            };
            // Missing old objects preserve the old count; equality is never guessed.
            let Ok(ancestor) =
                crate::gate::review_carryover::single_merge_base(&self.root, &base, sha)
            else {
                continue;
            };
            let Ok(patch) = crate::gate::review_carryover::patch_id(&self.root, &ancestor, sha)
            else {
                continue;
            };
            if let Some(previous) = patches.insert(patch.clone(), sha.to_string()) {
                freshness::record(
                    &self.root,
                    parse_key(key)?,
                    head,
                    Freshness::Fast,
                    "skipped-round",
                    serde_json::json!({"reviewed_sha": sha, "same_patch_as": previous, "patch_id": patch}),
                )?;
                history.skipped.insert(recording);
            }
        }
        Ok(history)
    }

    /// Who a stale-head notice goes to: the AIDA identity the change author's
    /// forge login names (stored spelling), else the advisor. Mailbox
    /// delivery matches the AIDA identity exactly, so a bare forge login
    /// (`joemooney` vs `joe`) reached no inbox and the stale PR stalled.
    /// An aliased login resolves to its canonical identity first: delivery
    /// does not resolve aliases, so mail to the alias spelling is a phantom.
    // trace:TASK-1955 | ai:claude (TASK-1-410) (TASK-2118)
    fn notice_recipient(&self, author: &str) -> String {
        let store = crate::detect_distributed_store_from(&self.root)
            .unwrap_or_else(|| self.root.join(".aida-store"));
        let canonical = aida_core::alias::AliasRegistry::load(&store).resolve(author);
        crate::known_mailbox_recipients(&store)
            .get(&canonical.to_lowercase())
            .cloned()
            .unwrap_or_else(|| "advisor".to_string())
    }
    fn round_for(&self, key: &str, attempt: &Attempt) -> Result<usize> {
        let retained = self.retained(key)?;
        let history = self.history_for_head(key, &attempt.head)?;
        let fast = crate::gate::review_freshness::for_head(&self.root, &attempt.head)
            == crate::gate::review_freshness::Freshness::Fast;
        self.transaction(key, |state| {
            let entry = state
                .entries
                .get_mut(key)
                .context("review reservation disappeared")?;
            anyhow::ensure!(
                entry
                    .attempts
                    .iter()
                    .any(|a| a.token == attempt.token && a.head == attempt.head && admitted(a)),
                "review reservation changed before queue work"
            );
            anyhow::ensure!(
                self.retained(key)? == retained,
                "review history changed before queue work"
            );
            anyhow::ensure!(
                !history.conclusive(&attempt.head),
                "head already has a recorded review; route further work to the advisor"
            );
            let used = history.blocking();
            anyhow::ensure!(
                used < self.max_rounds,
                "{}-round review cap reached outside watcher; route further work to the advisor",
                self.max_rounds
            );
            self.retain(key, history.all_blocking_keys(), fast)?;
            Ok(used + 1)
        })
    }
    /// Record that queue work is being spawned (`None`) or the spawned child's
    /// identity, for the dispatcher that holds this Running receipt.
    // trace:TASK-1993 | ai:claude
    fn record_worker(&self, key: &str, token: &str, worker: Option<Identity>) -> Result<()> {
        let me = Identity::current()?;
        self.transaction(key, |state| {
            let attempt = state
                .entries
                .get_mut(key)
                .and_then(|e| e.attempts.iter_mut().find(|a| a.token == token))
                .context("unknown review-watch reservation")?;
            anyhow::ensure!(
                attempt.phase == Phase::Running && attempt.identity.as_ref() == Some(&me),
                "review-watch receipt changed before queue work"
            );
            attempt.spawning = true;
            if worker.is_some() {
                attempt.worker = worker;
            }
            Ok(())
        })
    }
    /// Called from queue work (the recorded worker) for the active attempt at
    /// `head`: mark the reviewer spawning (`None`) or record its identity.
    // trace:TASK-1993 | ai:claude
    fn record_reviewer(&self, key: &str, head: &str, reviewer: Option<Identity>) -> Result<()> {
        let me = Identity::current()?;
        self.transaction(key, |state| {
            let attempt = state
                .entries
                .get_mut(key)
                .and_then(|e| {
                    e.attempts
                        .iter_mut()
                        .find(|a| a.head == head && a.phase == Phase::Running)
                })
                .context("missing watcher reservation at reviewer spawn")?;
            anyhow::ensure!(
                attempt.spawning && attempt.worker.as_ref().is_none_or(|w| w == &me),
                "review-watch reservation belongs to another queue-work process"
            );
            // The dispatcher may not have recorded this process yet.
            attempt.worker.get_or_insert(me);
            // Capture before spawn while this worker owns the reservation.
            // Missing/ambiguous legacy evidence never authorizes later release.
            // trace:BUG-2498 | ai:codex
            if !attempt.reviewer_spawning {
                let leases: Vec<_> = crate::list_leases(&self.root)
                    .into_iter()
                    .filter(|l| {
                        l.scope.eq_ignore_ascii_case(key)
                            && l.pr_head_sha.as_deref() == Some(head)
                            && crate::pr_lease_takeover::reviewer_target(l).is_some()
                    })
                    .collect();
                if let [lease] = leases.as_slice() {
                    attempt.review_lease = Some(toml::to_string(lease)?);
                }
            }
            attempt.reviewer_spawning = true;
            if reviewer.is_some() {
                attempt.reviewer = reviewer;
            }
            Ok(())
        })
    }
    fn transition(&self, key: &str, token: &str, phase: Phase) -> Result<Attempt> {
        self.transition_with(key, token, phase, None)
    }
    fn transition_with(
        &self,
        key: &str,
        token: &str,
        phase: Phase,
        diagnostic: Option<String>,
    ) -> Result<Attempt> {
        self.transition_classified(key, token, phase, diagnostic, true)
    }
    /// A textual conflict routed to rework in preflight is a deliberate exit,
    /// not a queue setup failure: record it Exited without the setup
    /// conversion, so it spends no retry and is never phase=failed.
    // trace:STORY-2763 | ai:claude
    fn transition_routed(&self, key: &str, token: &str, diagnostic: String) -> Result<Attempt> {
        self.transition_classified(key, token, Phase::Exited, Some(diagnostic), false)
    }
    fn transition_classified(
        &self,
        key: &str,
        token: &str,
        phase: Phase,
        diagnostic: Option<String>,
        setup_conversion: bool,
    ) -> Result<Attempt> {
        let me = Identity::current()?;
        self.transaction(key, |state| {
            let attempt = state
                .entries
                .get_mut(key)
                .and_then(|e| e.attempts.iter_mut().find(|a| a.token == token))
                .context("unknown review-watch reservation; no review started")?;
            // A superseded dispatcher's own outcome never frees the slot: only
            // confirmation that every process is gone does. Keep the reason.
            // trace:TASK-1945 | ai:claude
            if attempt.phase == Phase::Superseding
                && phase != Phase::Running
                && attempt.identity.as_ref() == Some(&me)
            {
                if let Some(d) = diagnostic {
                    attempt.diagnostic = Some(bounded_diagnostic(&d));
                }
                return Ok(attempt.clone());
            }
            if phase == Phase::Running {
                anyhow::ensure!(
                    attempt.phase == Phase::Reserved && attempt.identity.is_none(),
                    "review-watch reservation already claimed; no duplicate review started"
                );
                attempt.identity = Some(me);
            } else {
                anyhow::ensure!(
                    attempt.phase == Phase::Running && attempt.identity.as_ref() == Some(&me),
                    "review-watch completion identity changed"
                );
            }
            // A queue setup failure before reviewer spawn is not a review
            // attempt. Retry this head at most once for a transient lease/setup blocker.
            // An ambiguous or still-live child retains the terminal refusal.
            // trace:BUG-2450 | ai:codex
            // trace:BUG-3135 | ai:codex
            attempt.setup_retry |= diagnostic
                .as_deref()
                .is_some_and(|d| d.contains(REVIEW_STORY_RETRY) || d.contains(REVIEW_STORY_HELD));
            let setup_failed = setup_conversion
                && phase == Phase::Exited
                && (!attempt.setup_retry || attempt.retryable_fetch)
                && !attempt.reviewer_spawning
                && attempt.descendants_gone();
            attempt.phase = if setup_failed { Phase::Failed } else { phase };
            // Terminal history needs no full lease snapshot; keep bounded state
            // proportional to active reviews, rather than every open change.
            // trace:BUG-2498 | ai:codex
            if matches!(
                attempt.phase,
                Phase::Completed | Phase::Exited | Phase::Failed
            ) {
                attempt.review_lease = None;
            }
            // This diagnostic also identifies the setup conversion on the next
            // tick; ordinary Failed transitions remain freely retryable.
            // trace:TASK-3112 | ai:codex
            attempt.diagnostic = diagnostic.map(|d| bounded_diagnostic(&d)).or_else(|| {
                setup_failed.then(|| "queue setup exited without a diagnostic".to_string())
            });
            Ok(attempt.clone())
        })
    }
}

// Durable rounds outside this watcher count too. Deduplicate current/archive
// copies using the verdict writer's recording identity, never a separate policy.
// trace:TASK-1993 | ai:codex
#[derive(Default)]
struct History {
    // Current synced evidence takes precedence over local cache/archives.
    synced_heads: BTreeSet<String>,
    keys: BTreeSet<crate::gate::review_verdict::RecordingKey>,
    // Fast-policy duplicates are retained as evidence, but spend no round.
    skipped: BTreeSet<crate::gate::review_verdict::RecordingKey>,
    // Sources for findings mail: local paths relative to `.aida/review-verdicts/`,
    // or explicit `.aida-store/` publication paths. trace:TASK-1945 | ai:claude
    files: BTreeMap<crate::gate::review_verdict::RecordingKey, Vec<String>>,
}
impl History {
    fn add(&mut self, bytes: &[u8], file: &str) -> Result<()> {
        let mut object = serde_json::from_slice::<serde_json::Value>(bytes)?
            .as_object()
            .cloned()
            .context("review history is not an object")?;
        let rounds = match object.remove("rounds") {
            None => Vec::new(),
            Some(serde_json::Value::Array(rounds)) => rounds,
            Some(_) => anyhow::bail!("invalid retained review rounds"),
        };
        for value in std::iter::once(serde_json::Value::Object(object)).chain(rounds) {
            let object = value
                .as_object()
                .context("invalid historical review round")?;
            // A pending delivery barrier is not a finished review, whether it
            // is the current object or archived inside `rounds`; its delivered
            // twin (or nothing) is what counts as a round.
            // trace:BUG-2534 | ai:claude
            if object.get("sweep_pending").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            anyhow::ensure!(
                object
                    .get("unarchived_rounds")
                    .is_none_or(|v| v.as_u64() == Some(0)),
                "unidentifiable historical rounds require advisor reconciliation"
            );
            let key = crate::gate::review_verdict::recording_key(object);
            anyhow::ensure!(
                valid_recording_key(&key),
                "unidentifiable historical review requires advisor reconciliation"
            );
            if !file.starts_with(".aida-store/")
                && key
                    .0
                    .as_ref()
                    .is_some_and(|h| self.synced_heads.contains(h))
            {
                if self
                    .keys
                    .iter()
                    .any(|synced| synced.0 == key.0 && synced.2 != key.2)
                {
                    review_publication::report(format!(
                        "synced review overrides contradictory local watcher history in {file}"
                    ));
                }
                continue;
            }
            let files = self.files.entry(key.clone()).or_default();
            if !files.iter().any(|f| f == file) {
                files.push(file.to_string());
            }
            self.keys.insert(key);
        }
        Ok(())
    }
    fn contains(&self, head: &str) -> bool {
        self.keys.iter().any(|key| {
            key.0
                .as_deref()
                .is_some_and(|sha| crate::gate::review_verdict::same_reviewed_sha(sha, head))
        })
    }
    // WAITING is provisional; every other recorded outcome consumes the head.
    // trace:BUG-2521 | ai:codex
    fn conclusive(&self, head: &str) -> bool {
        self.keys.iter().any(|key| {
            key.0
                .as_deref()
                .is_some_and(|sha| crate::gate::review_verdict::same_reviewed_sha(sha, head))
                && crate::gate::review_verdict::VerdictKind::parse(&key.2)
                    != crate::gate::review_verdict::VerdictKind::Waiting
        })
    }
    // The ordinary round (queue_cmd::review_round_from_comments) counts the
    // durable findings blocks, which the hand-off writes exactly for
    // verdicts that block done. Approvals never consume a round, so a head
    // approved and then merged with main still gets its re-review at round 1.
    // trace:TASK-1993 | ai:claude
    fn all_blocking_keys(
        &self,
    ) -> impl Iterator<Item = crate::gate::review_verdict::RecordingKey> + '_ {
        self.keys
            .iter()
            .filter(|key| {
                crate::gate::review_verdict::VerdictKind::parse(&key.2).requires_changes()
            })
            .cloned()
    }
    fn blocking_keys(
        &self,
    ) -> impl Iterator<Item = crate::gate::review_verdict::RecordingKey> + '_ {
        self.all_blocking_keys()
            .filter(|key| !self.skipped.contains(key))
    }
    fn blocking(&self) -> usize {
        self.blocking_keys().count()
    }
}

// trace:TASK-1993 | ai:codex
fn valid_recording_key(key: &crate::gate::review_verdict::RecordingKey) -> bool {
    key.0.as_deref().is_some_and(|sha| {
        (7..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
    }) && !key.1.is_empty()
        && crate::gate::review_verdict::VerdictKind::parse(&key.2)
            != crate::gate::review_verdict::VerdictKind::Unknown
}

impl State {
    /// (change, token) of every superseding attempt, least recently tried first.
    // trace:TASK-1945 | ai:claude trace:BUG-2863 | ai:codex
    fn superseding(&self) -> Vec<(String, String)> {
        let mut attempts: Vec<_> = self
            .entries
            .iter()
            .flat_map(|(key, entry)| entry.attempts.iter().map(move |a| (key, a)))
            .filter(|(_, a)| a.phase == Phase::Superseding)
            .collect();
        attempts.sort_by_key(|(_, a)| a.settle.as_ref().map(|s| s.tried_at));
        attempts
            .into_iter()
            .map(|(key, a)| (key.clone(), a.token.clone()))
            .collect()
    }
}

fn validate_state(state: &State, repository: &str) -> Result<()> {
    anyhow::ensure!(
        state.version == 1
            && state.repository == repository
            && (1..=8).contains(&state.max_concurrent)
            // Pruning keeps this to open changes plus live attempts; the
            // forge discovery bound is 1000 rows. trace:TASK-1993 | ai:claude
            && state.entries.len() <= MAX_ENTRIES,
        "unsupported or mismatched review-watch state"
    );
    for (key, entry) in &state.entries {
        parse_key(key)?;
        anyhow::ensure!(
            entry.attempts.len() <= 2
                && entry.notices.len() <= 256
                && entry.historical_keys.len() <= 2
                && entry.historical_keys.iter().all(valid_recording_key),
            "invalid review-watch attempt/notice count"
        );
        let mut heads = BTreeSet::new();
        for attempt in &entry.attempts {
            anyhow::ensure!(
                valid_sha(&attempt.head)
                    && attempt.no_verdict_attempts <= 3
                    && heads.insert(&attempt.head)
                    && uuid::Uuid::parse_str(&attempt.token).is_ok()
                    && attempt
                        .vendor
                        .as_deref()
                        .is_none_or(|v| matches!(v, "claude" | "codex" | "agy")),
                "invalid review-watch launch receipt"
            );
            anyhow::ensure!(
                match attempt.phase {
                    Phase::Reserved => attempt.identity.is_none(),
                    Phase::Running | Phase::Completed => attempt
                        .identity
                        .as_ref()
                        .is_some_and(|i| i.pid > 0 && !i.start.is_empty() && !i.boot.is_empty()),
                    // An unclaimed reservation whose dispatcher died exits
                    // without a receipt identity. trace:TASK-1993 | ai:claude
                    Phase::RemoteHeld | Phase::Failed | Phase::Exited => true,
                    // Either an unclaimed or a claimed review can be
                    // superseded; the receipt is what matters.
                    // trace:TASK-1945 | ai:claude
                    Phase::Superseding | Phase::Superseded =>
                        attempt.supersede.as_ref().is_some_and(|s| valid_sha(&s.by)
                            && s.by != attempt.head
                            && s.diagnostic
                                .as_ref()
                                .is_none_or(|d| d.len() <= DIAGNOSTIC_LIMIT)),
                },
                "invalid review-watch process receipt"
            );
            anyhow::ensure!(
                attempt
                    .diagnostic
                    .as_ref()
                    .is_none_or(|d| d.len() <= DIAGNOSTIC_LIMIT)
                    && attempt
                        .dispatcher
                        .as_ref()
                        .is_none_or(|i| i.pid > 0 && !i.start.is_empty() && !i.boot.is_empty()),
                "invalid review-watch diagnostic or dispatcher"
            );
            // Future slices may settle other phases. trace:BUG-2863 | ai:codex
            anyhow::ensure!(
                attempt.settle.as_ref().is_none_or(Settle::valid),
                "invalid review-watch settlement"
            );
        }
        anyhow::ensure!(
            entry.notices.keys().all(|h| valid_sha(h)),
            "invalid review-watch notice head"
        );
        // trace:TASK-1945 | ai:claude
        anyhow::ensure!(
            entry.wakes.len() <= MAX_WAKES
                && entry
                    .wakes
                    .keys()
                    .all(|k| k.split_once(':').is_some_and(|(head, rest)| {
                        // `<kind>:<approval digest>`; a bare `<kind>` was
                        // recorded before the key named the approval.
                        let (kind, digest) = rest.split_once(':').unwrap_or((rest, ""));
                        valid_sha(head)
                            && matches!(
                                kind,
                                ready::WAKE_READY | ready::WAKE_TRAIN | ready::WAKE_AFTER_UPDATE
                            )
                            && (digest.is_empty() || notice::valid_digest(digest))
                    }))
                && entry
                    .readiness
                    .as_ref()
                    .is_none_or(|r| { valid_sha(&r.head) && r.line.len() <= DIAGNOSTIC_LIMIT }),
            "invalid review-watch readiness record"
        );
        // trace:TASK-1945 | ai:claude
        anyhow::ensure!(
            entry
                .cap_max_rounds
                .is_none_or(|max| max > 0 && entry.cap.is_some())
                && entry.findings.len() <= MAX_WAKES
                && entry.findings.keys().all(|k| k.split_once(':').is_some_and(
                    |(head, digest)| { valid_sha(head) && notice::valid_digest(digest) }
                )),
            "invalid review-watch findings receipt"
        );
        // trace:BUG-2426 | ai:claude
        anyhow::ensure!(
            entry
                .update
                .as_ref()
                .is_none_or(update::BranchUpdate::valid)
                && entry
                    .skipped
                    .as_ref()
                    .is_none_or(|r| valid_sha(&r.head) && r.line.len() <= DIAGNOSTIC_LIMIT),
            "invalid review-watch branch update or skip record"
        );
    }
    Ok(())
}

#[derive(Debug)]
enum Action {
    Dispatch(Attempt),
    Notify(Notice),
    Skip(String),
}

// Pin filesystem generations before Git inventories ownership. Revalidation
// needs only stat: the directories cover membership changes, each HEAD covers
// branch switches, and leases plus their checkout paths cover private clones.
// trace:BUG-2757 | ai:codex
type PathStamp = Option<(u64, u64, i64, i64)>;

fn path_stamp(path: &Path) -> Result<PathStamp> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

struct WorktreeProbe(Vec<(PathBuf, PathStamp)>);

impl WorktreeProbe {
    fn capture(root: &Path, branch: &str) -> Result<Self> {
        let mut paths = Vec::new();
        let mut pin = |path: PathBuf| -> Result<PathStamp> {
            anyhow::ensure!(paths.len() < 4096, "worktree recheck inventory exceeded");
            let stamp = path_stamp(&path)?;
            paths.push((path, stamp));
            Ok(stamp)
        };
        pin(root.join(".git"))?;
        if let Some(gitdir) = aida_core::git_ops::worktree_gitdir_path(root) {
            pin(gitdir.join("commondir"))?;
        }
        let common = crate::internal_cmd::git_common_dir(root)
            .context("cannot locate worktree inventory")?;
        anyhow::ensure!(pin(common.join("HEAD"))?.is_some(), "missing common HEAD");
        for (dir, heads) in [
            (common.join("worktrees"), true),
            (crate::leases_dir(root), false),
        ] {
            if pin(dir.clone())?.is_some() {
                for entry in std::fs::read_dir(dir)? {
                    let path = entry?.path();
                    if heads {
                        pin(path.join("HEAD"))?;
                    } else if path.extension().is_some_and(|e| e == "toml") {
                        pin(path)?;
                    }
                }
            }
        }
        for lease in crate::list_leases(root) {
            if lease.branch == branch && lease.tree_kind == crate::seat_clone::TreeKind::Clone {
                pin(lease.worktree_path)?;
            }
        }
        Ok(Self(paths))
    }

    fn revalidate(&self) -> Result<()> {
        for (path, stamp) in &self.0 {
            anyhow::ensure!(
                path_stamp(path)? == *stamp,
                "worktree ownership changed; retry next pass"
            );
        }
        Ok(())
    }
}

fn story_refusal(line: &str) -> bool {
    line.contains(REVIEW_STORY_RETRY) || line.contains(REVIEW_STORY_HELD)
}

/// The short pass-line reason for a held change: its refusal up to the first
/// clause break. trace:BUG-2776 | ai:claude
fn held_why(reason: &str) -> String {
    // trace:BUG-3135 | ai:codex
    if story_refusal(reason) {
        return reason.to_owned();
    }
    reason
        .split([';', '('])
        .next()
        .unwrap_or(reason)
        .trim()
        .to_string()
}

pub(crate) const REVIEW_STORY_RETRY: &str = "review story handoff failed:";
pub(crate) const REVIEW_STORY_HELD: &str = "review story unavailable:";
/// The pickup-retry refusal at the cap; a capped held tree is surfaced on the
/// retained-checkout doctor finding at once. trace:TASK-3921 | ai:claude
pub(crate) const PICKUP_RETRY_CAP: &str = "pickup retry cap reached";
/// Pickup retries before a capped pickup needs a person. trace:TASK-3883 | ai:claude
const PICKUP_RETRY_LIMIT: u8 = 3;
fn pickup_capped(attempt: &Attempt) -> bool {
    attempt.pickup.pickup_retries >= PICKUP_RETRY_LIMIT
}
/// An exited attempt still waiting on its refused pickup. trace:TASK-3883 | ai:claude
fn waits_on_pickup(a: &Attempt, key: &str) -> bool {
    let branch = key.to_ascii_lowercase();
    a.phase == Phase::Exited
        && !(a.reviewer_spawning || a.retryable_fetch || a.identity.is_none())
        && a.diagnostic.as_deref().is_some_and(|d| {
            held_tree(d, &branch) || d.contains("lock busy") || d.contains(REVIEW_STORY_RETRY)
        })
}

fn held_tree(diagnostic: &str, branch: &str) -> bool {
    diagnostic.contains(&format!("branch `{branch}` is held by worktree "))
        || diagnostic.contains(&format!(
            "branch `{branch}` is held by a contained seat's private clone "
        ))
}

/// Recheck a transient terminal refusal before spending another pickup attempt.
/// None leaves ordinary review, fetch and setup outcomes to their existing policies.
// trace:BUG-2720 | ai:codex
fn pickup_retry(
    store: &Store,
    key: &str,
    attempt: &mut Attempt,
    conclusive: bool,
    tree_probe: Option<&(String, Result<WorktreeProbe>)>,
) -> Option<std::result::Result<(), String>> {
    if conclusive || !waits_on_pickup(attempt, key) {
        return None;
    }
    let diagnostic = attempt.diagnostic.as_deref()?;
    let branch = key.to_ascii_lowercase();
    let held_tree = held_tree(diagnostic, &branch);
    if attempt.unrecorded_descendant()
        || attempt.reviewer.is_some()
        || attempt
            .recorded()
            .iter()
            .any(|p| !matches!(p.verdict(), aida_core::proc_identity::Verdict::Dead(_)))
        || confirm(attempt).is_err()
    {
        return Some(Err(format!("process exit unconfirmed ({diagnostic}); inspect before `aida review watch --release {key}`")));
    }
    if pickup_capped(attempt) {
        return Some(Err(format!(
            "{PICKUP_RETRY_CAP}; inspect before `aida review watch --release {key}`"
        )));
    }
    let now = chrono::Utc::now();
    let delay = chrono::Duration::seconds(60 << attempt.pickup.pickup_retries);
    let deadline = *attempt.pickup.pickup_retry_at.get_or_insert(now + delay);
    if now < deadline {
        let reason = format!("pickup backoff until {deadline} {diagnostic}");
        return Some(Err(reason));
    }
    // The receipt retains the producer's lock name. Only probe known locks
    // relative to this project, never a path supplied by diagnostic text.
    let available = if diagnostic.contains(REVIEW_STORY_RETRY) {
        Ok(())
    } else if held_tree {
        match tree_probe {
            Some((token, result)) if token == &attempt.token => result
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error:#}"))
                .and_then(WorktreeProbe::revalidate),
            _ => return Some(Err("pickup receipt changed; retry next pass".into())),
        }
    } else if diagnostic.contains("handle allocation lock busy; retry after agent gc") {
        crate::agent_handle::lock_namespace_within(&store.root, std::time::Duration::ZERO).map(drop)
    } else {
        // Selection already owns these three locks for this change.
        let name = diagnostic
            .split_once("review-watch lock busy: ")
            .map(|(_, tail)| tail.split([';', ':', '\n']).next().unwrap_or("").trim());
        if name == Some("admission.lock")
            || name == Some(format!("{key}.lock").as_str())
            || name == Some(format!("train-member-{key}.lock").as_str())
        {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "pickup lock availability unknown ({diagnostic})"
            ))
        }
    };
    if let Err(error) = available {
        attempt.pickup.pickup_retry_at = Some(now + delay);
        return Some(Err(error.to_string()));
    }
    Some(Ok(()))
}

// trace:BUG-2518 | ai:codex
fn no_verdict_blocker(dir: Option<&Directory>, key: &str, attempt: &Attempt) -> Option<String> {
    // A content-filter refusal holds its head after one attempt.
    // trace:BUG-3078 | ai:claude
    let ended = matches!(attempt.phase, Phase::Completed | Phase::Exited);
    let refused = dir
        .filter(|_| ended)
        .and_then(|d| refusal::find(d, key, &attempt.head));
    if let Some(refused) = refused {
        return Some(refusal::reason(&attempt.head, &refused));
    }
    (attempt.no_verdict_attempts >= 3
        && attempt.no_verdict_retry_at.is_some()
        && matches!(attempt.phase, Phase::Completed | Phase::Exited))
    .then(|| {
        // trace:BUG-3143 | ai:claude
        let left = dir.and_then(|d| std::fs::read_link(d.path()).ok());
        // The last draft is copied only by the next pickup, which does not come.
        let mut places: Vec<String> = left
            .as_deref()
            .and_then(|w| crate::review_draft::left_in_checkout(w.parent()?.parent()?, key))
            .map(|p| format!("; findings nobody recorded, unproven: {}", p.display()))
            .into_iter()
            .collect();
        let left = left.and_then(|w| std::fs::read_dir(w.with_file_name("review-left")).ok());
        let prefix = format!("{key}-{}", attempt.head.get(..12).unwrap_or(&attempt.head));
        places.extend(
            left.into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                .map(|e| format!("; findings nobody recorded, unproven: {}", e.path().display())),
        );
        places.sort();
        let left = places.concat();
        format!(
            "head {} blocked: three review attempts ended without a conclusive verdict ({}); inspect logs and release to retry{left}",
            attempt.head, attempt.diagnostic.as_deref().unwrap_or("no diagnostic")
        )
    })
}

pub(crate) fn valid_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}
fn parse_key(key: &str) -> Result<u64> {
    let number = key
        .strip_prefix("PR-")
        .or_else(|| key.strip_prefix("MR-"))
        .context("invalid review-watch change key")?;
    let id = number
        .parse::<u64>()
        .context("invalid review-watch change number")?;
    anyhow::ensure!(
        id > 0 && id.to_string() == number,
        "invalid review-watch change number"
    );
    Ok(id)
}
/// Holds a capacity slot: admitted, or superseded but not yet confirmed gone.
fn active(attempt: &Attempt) -> bool {
    admitted(attempt) || attempt.phase == Phase::Superseding
}
/// May still start or carry the review of its own head.
// trace:TASK-1945 | ai:claude
fn admitted(attempt: &Attempt) -> bool {
    matches!(attempt.phase, Phase::Reserved | Phase::Running)
}

/// Whether the project's `[review] stale_base` policy keeps a probed head
/// from review: by default an overlapping stale head, under
/// `refuse-on-conflict` only one the base no longer merges into cleanly, and
/// under `warn` none. An unreadable or unknown setting is an error.
// trace:STORY-2821 | ai:claude
fn stale_refused(root: &Path, change: &forge::Change) -> Result<bool> {
    let overlap = change
        .overlap
        .context("base-branch overlap evidence is unknown")?;
    Ok(crate::review_helpers::read_stale_base_policy(root)?.refuses(overlap, change.conflict))
}

/// The stale-head follow-up (`update::follow_up`) for the heads the project's
/// policy refuses, so the watcher never asks the forge to merge the base into
/// a head that policy lets through. Under the default policy every notified
/// head is refused and is settled before the base probe (`probed` false).
/// Under `refuse-on-conflict` only a head the probe found conflicting is, so
/// it is settled after the probe. Under `warn` no head is.
// trace:STORY-2821 | ai:claude
fn stale_follow_up(
    root: &Path,
    store: &Store,
    change: &forge::Change,
    probed: bool,
    live: update::Liveness<'_>,
    updater: update::Updater<'_>,
) -> Result<Option<String>> {
    use crate::pr_rebase::StaleBasePolicy;
    let due = match crate::review_helpers::read_stale_base_policy(root)? {
        StaleBasePolicy::RefuseOnOverlap => !probed,
        StaleBasePolicy::RefuseOnConflict => probed && stale_refused(root, change)?,
        StaleBasePolicy::Warn => false,
    };
    if !due {
        return Ok(None);
    }
    update::follow_up(root, store, change, live, updater)
}

#[cfg(test)]
fn select(
    store: &Store,
    change: &forge::Change,
    vendor: Option<String>,
    max: u8,
) -> Result<Action> {
    select_with_coverage(store, change, vendor, max, || {
        dispatch_carried_approval(store, change)
    })
    .map(|(action, _)| action)
}

// trace:STORY-2694 | ai:codex
fn select_with_coverage(
    store: &Store,
    change: &forge::Change,
    vendor: Option<String>,
    max: u8,
    coverage: impl FnOnce() -> Option<String>,
) -> Result<(Action, Admission)> {
    let forge = if change.gitlab {
        crate::session_start::ReviewForge::GitLab
    } else {
        crate::session_start::ReviewForge::GitHub
    };
    let reclaim = || {
        crate::queue_cmd::reclaim_retained_review_tree(&store.root, forge, change.id, &change.head)
    };
    select_with_probes(store, change, vendor, max, coverage, reclaim, |branch| {
        crate::queue_cmd::preflight_queue_work_branch(&store.root, Some(branch))
    })
}

// trace:BUG-2757 | ai:codex
fn select_with_probes(
    store: &Store,
    change: &forge::Change,
    vendor: Option<String>,
    max: u8,
    coverage: impl FnOnce() -> Option<String>,
    reclaim_tree: impl FnOnce() -> crate::queue_cmd::RetainedReview,
    probe_branch: impl FnOnce(&str) -> Result<()>,
) -> Result<(Action, Admission)> {
    let key = change.key();
    // Resolve remote proof evidence before taking the shared runtime lock.
    // Suppression is review coverage only: readiness still checks CI at H2.
    let carried = coverage();
    // trace:BUG-3162 | ai:codex
    forge::check_rate()?;
    // Whether this head's staleness keeps it from review under the project's
    // `[review] stale_base` policy. trace:STORY-2821 | ai:claude
    let overlap = stale_refused(&store.root, change)?;
    let retained = store.retained(&key)?;
    let history = store.history_for_head(&key, &change.head)?;
    let fast = crate::gate::review_freshness::for_head(&store.root, &change.head)
        == crate::gate::review_freshness::Freshness::Fast;
    let waiting = if history.contains(&change.head) && !history.conclusive(&change.head) {
        review_publication::waiting_retry_at(&store.root, &key, &change.head)?
    } else {
        None
    };
    let recipient = overlap.then(|| store.notice_recipient(&change.author));
    let branch = key.to_ascii_lowercase();
    let loaded = store.load()?;
    let held = loaded
        .entries
        .get(&key)
        .and_then(|entry| entry.attempts.iter().find(|a| a.head == change.head))
        .filter(|a| {
            a.phase == Phase::Exited
                && a.diagnostic
                    .as_deref()
                    .is_some_and(|d| held_tree(d, &branch))
        });
    // Every pass reclaims a clean leftover of an exited reviewer before the
    // ownership snapshot, so a due retry dispatches the moved head in this
    // pass; a kept checkout's reason is classified on every pass, so its
    // block ages. trace:BUG-2776 | ai:claude
    // A paused or capped watcher never ends a checkout: both are read first.
    // trace:TASK-3921 | ai:claude
    let paused = pause::current(store, chrono::Utc::now()).context(GlobalState)?;
    let capped = held.is_some_and(pickup_capped);
    let reclaim = held
        .filter(|_| paused.is_none() && !capped)
        .map(|_| reclaim_tree());
    let reclaimed = reclaim == Some(crate::queue_cmd::RetainedReview::Reclaimed);
    let kept = match reclaim {
        Some(crate::queue_cmd::RetainedReview::Kept(why)) => Some(why),
        _ => None,
    };
    let tree_probe = held
        .filter(|a| {
            !pickup_capped(a)
                && (reclaimed
                    || a.pickup
                        .pickup_retry_at
                        .is_some_and(|at| at <= chrono::Utc::now()))
        })
        .map(|a| {
            let result = WorktreeProbe::capture(&store.root, &branch).and_then(|probe| {
                probe_branch(&branch)?;
                Ok(probe)
            });
            (a.token.clone(), result)
        });
    let mut outcome = Admission::Settled;
    let action = store.transaction(&key, |state| {
        // trace:STORY-2571 | ai:codex
        service::check_controller_locked(&store.root, &store.dir)?;
        // The train takes these locks under this same admission lock.
        // trace:BUG-2650 | ai:codex
        let member = store.dir.file(&format!("train-member-{key}.lock"), true)?;
        if let Err(error) = member.try_lock_exclusive() {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(Action::Skip("change reserved by a merge train".into()));
            }
            return Err(error.into());
        }
        // End ownership even if a concurrent fork retains the descriptor.
        // trace:BUG-2650 | ai:codex
        let _member = RuntimeLock(member, false);
        if let Some(reason) = reviewer_marker_block(store, change) {
            return Ok(Action::Skip(reason));
        }
        store.reconcile_lost_dispatchers(state);
        let total = state.entries.values().flat_map(|e| &e.attempts).filter(|a| active(a)).count();
        // Apply this watcher's limit under the admission lock. Existing reviews
        // count against a changed cap without needing to drain first.
        // trace:BUG-2496 | ai:codex
        state.max_concurrent = max;
        let repository = state.repository.clone();
        let holders = capacity_holders(state);
        let entry = state.entries.entry(key.clone()).or_default();
        if tree_probe.as_ref().is_some_and(|(token, _)| !entry.attempts.iter().any(|a| &a.token == token)) {
            return Ok(Action::Skip("pickup receipt changed; retry next pass".into()));
        }
        // A notice is about one head; once the change moved on it is moot,
        // and keeping one per stale head grew to the 256 cap and then failed
        // every transaction for the change. trace:TASK-1955 | ai:claude (TASK-2064)
        entry.notices.retain(|head, _| *head == change.head);
        // trace:BUG-2426 | ai:claude
        if entry.update.as_ref().is_some_and(|u| u.head != change.head) {
            entry.update = None;
        }
        anyhow::ensure!(store.retained(&key)? == retained, "review history changed; retry next pass");
        store.retain(&key, history.all_blocking_keys(), fast)?;
        if let Some(recipient) = recipient {
            let notice = entry.notices.entry(change.head.clone()).or_insert_with(|| Notice {
                message: stale_message(&repository, &key, change, &recipient), sent: false,
            });
            // A sent receipt is final: never re-validated or re-sent. A pending
            // notice keeps the wording it was recorded with (same deterministic
            // ID), so a retry re-delivers that exact message idempotently; one
            // recorded before notices named the base still matches its
            // template. trace:TASK-1993 | ai:claude
            if notice.sent { return Ok(Action::Skip(update::STALE_NOTIFIED.into())); }
            let recorded = serde_json::to_value(&notice.message)?;
            // A notice recorded before recipients were mapped went to the
            // forge login itself. trace:TASK-1955 | ai:claude (TASK-1-410)
            let matches = |base: Option<&str>, to: &str| -> Result<bool> {
                let mut expected = stale_message_for(&repository, &key, change, base, to);
                expected.timestamp = notice.message.timestamp;
                Ok(serde_json::to_value(&expected)? == recorded)
            };
            // A roster change between recording and sending moves the mapped
            // recipient; the recorded one stays valid (the deterministic ID,
            // body and subject still pin the notice). trace:TASK-1955 | ai:claude (TASK-2109)
            let recorded_to = match &notice.message.to {
                aida_core::mailbox::Recipient::Agent(to) => to.clone(),
                aida_core::mailbox::Recipient::Broadcast => String::new(),
            };
            let mut known = false;
            for to in [recipient.as_str(), change.author.as_str(), recorded_to.as_str()] {
                known = known || matches(Some(&change.base), to)? || matches(None, to)?;
            }
            anyhow::ensure!(known, "notification identity changed; pending message retained");
            return Ok(Action::Notify(notice.clone()));
        }
        let fetch_failures = entry.attempts.iter()
            .filter(|a| a.head == change.head)
            .map(|a| a.fetch_failures.saturating_add(u8::from(a.retryable_fetch)))
            .max().unwrap_or(0);
        if fetch_failures >= 3 {
            outcome = Admission::Skipped("capped");
            return Ok(Action::Skip(format!("fetch unavailable on three dispatches for this head; repair credentials/remote and retry with `aida review watch --release {key}`, or route to the advisor")));
        }
        // A terminal receipt proves process completion, not verdict publication.
        // Preserve setup/fetch policy; retry actual reviews lacking a conclusive verdict.
        // trace:BUG-2518 | ai:codex
        let mut no_verdict_attempts = 0;
        let mut no_verdict_ready = false;
        let mut pickup_retries = 0;
        let mut pickup_retried = false;
        // An exited attempt holds only its own head. Even a surviving reviewer can
        // record only its old head, and the verdict gate checks the reviewed SHA.
        // trace:BUG-2763 | ai:codex
        if let Some(attempt) = entry.attempts.iter_mut().find(|a| a.head == change.head) {
            if history.conclusive(&change.head) {
                attempt.no_verdict_retry_at = None;
            }
            no_verdict_attempts = attempt.no_verdict_attempts;
            pickup_retries = attempt.pickup.pickup_retries;
            // A freed branch has nothing to back off from. trace:TASK-3921 | ai:claude
            if reclaimed {
                attempt.pickup.pickup_retry_at = Some(chrono::Utc::now());
            }
            if let Some(result) = pickup_retry(store, &key, attempt, history.conclusive(&change.head), tree_probe.as_ref()) {
                if let Err(reason) = result {
                    // Name why the pass keeps this change held. trace:BUG-2776 | ai:claude
                    // A capped held tree surfaces too, never a silent hold. trace:TASK-3921 | ai:claude
                    let kept = kept.clone();
                    outcome = Admission::Held { retained: kept.is_some() || capped, why: kept.clone().unwrap_or_else(|| held_why(&reason)) };
                    let kept = kept.map(|why| format!(" (retained checkout kept: {why})")).unwrap_or_default();
                    return Ok(Action::Skip(format!("held by exited attempt: {reason}{kept}")));
                }
                // A reclaim that freed the branch for this pickup resets the
                // cap. trace:TASK-3921 | ai:claude
                pickup_retries = if reclaimed { 0 } else { pickup_retries + 1 };
                pickup_retried = true;
                no_verdict_ready = true;
            } else if matches!(attempt.phase, Phase::Completed | Phase::Exited)
                && !attempt.retryable_fetch && !history.conclusive(&change.head)
                && !(attempt.setup_retry && !attempt.reviewer_spawning)
            {
                no_verdict_attempts = no_verdict_attempts.max(1);
                attempt.no_verdict_attempts = no_verdict_attempts;
                if !attempt.descendants_gone() || attempt.recorded().iter().any(|p| p.alive()) {
                    outcome = Admission::Held { why: "review processes still running".into(), retained: false };
                    return Ok(Action::Skip(format!("unfinished review processes still hold this head; inspect before `aida review watch --release {key}`")));
                }
                // WAITING may depend on evidence other than CI; use a bounded backoff.
                // trace:BUG-2521 | ai:codex
                let retry_at = *attempt.no_verdict_retry_at.get_or_insert_with(||
                    chrono::Utc::now() + chrono::Duration::seconds(
                        if history.contains(&change.head) { review_publication::WAITING_RETRY_SECS }
                        else { 60 * i64::from(no_verdict_attempts) }));
                if let Some(reason) = no_verdict_blocker(Some(&store.dir), &key, attempt) {
                    // trace:BUG-3078 | ai:claude
                    let why = if reason.ends_with(refusal::CHOOSE) { "content filter refused the review" } else { "three reviews without a verdict" };
                    outcome = Admission::Held { why: why.into(), retained: false };
                    return Ok(Action::Skip(reason));
                }
                if chrono::Utc::now() < retry_at {
                    outcome = Admission::Held { why: format!("no-verdict backoff until {retry_at}"), retained: false };
                    return Ok(Action::Skip(format!("review ended without a conclusive verdict; retry after {retry_at}")));
                }
                no_verdict_attempts += 1;
                no_verdict_ready = true;
            } else if !attempt.retryable_fetch && (attempt.phase == Phase::Exited || (attempt.phase == Phase::Failed && attempt.setup_retry && attempt.diagnostic.is_some())) {
                outcome = Admission::Held { why: format!("setup exited: {}", held_why(attempt.diagnostic.as_deref().unwrap_or("no diagnostic"))), retained: false };
                return Ok(Action::Skip(format!("review setup exited without completing ({}); retry with `aida review watch --release {key}`", attempt.diagnostic.as_deref().unwrap_or("no diagnostic"))));
            }
        }
        // A superseded review of this head never finished: it may be reviewed
        // again. trace:TASK-1945 | ai:claude
        if let Some(attempt) = entry.attempts.iter().find(|a| a.head == change.head && !no_verdict_ready && !matches!(a.phase, Phase::Failed | Phase::Superseded)) {
            return Ok(Action::Skip(format!("head already reserved ({:?}); inspect .aida/review-watch/state.json and `aida session leases --all` for unfinished attempts", attempt.phase)));
        }
        if entry.attempts.iter().any(active) {
            // trace:TASK-1945 | ai:claude
            return Ok(Action::Skip(format!("a review of an earlier head still holds this change ({holders}); it is superseded once the change is seen at a new head")));
        }
        if let Some(reason) = &carried { return Ok(Action::Skip(reason.clone())); }
        if history.conclusive(&change.head) { return Ok(Action::Skip("head already has a recorded review".into())); }
        // Also when no attempt of this head is left, for every vendor.
        // trace:BUG-3078 | ai:claude
        if let Some(refused) = refusal::find(&store.dir, &key, &change.head) {
            outcome = Admission::Held { why: "content filter refused the review".into(), retained: false };
            return Ok(Action::Skip(refusal::reason(&change.head, &refused)));
        }
        // A synced WAITING sets one deadline for every watcher, local attempt or not.
        // trace:BUG-2521 | ai:claude
        if history.contains(&change.head) {
            if let Some(retry_at) = waiting {
                if chrono::Utc::now() < retry_at {
                    return Ok(Action::Skip(format!("review ended without a conclusive verdict; retry after {retry_at}")));
                }
            }
        }
        if history.blocking() >= store.max_rounds {
            outcome = Admission::Skipped("capped");
            return Ok(Action::Skip(store.round_cap_reason()));
        }
        if total >= usize::from(max) { return Ok(Action::Skip(format!("global reviewer capacity ({max}) is held by {holders}; a running review frees its slot when it exits, and an ambiguous one (dispatcher lost) stays reserved until an operator confirms it ended: check its log in .aida/review-watch/logs/ and `aida session leases --all`"))); }
        // Launch point: a pause skips only the new reservation; running
        // reviews, notices and reconciliation above are unaffected.
        // trace:BUG-2650 | ai:claude
        if let Some(paused) = &paused { return Ok(Action::Skip(paused.to_string())); }
        // Exited->Failed setup conversions have a claimed dispatcher identity
        // and a diagnostic. Unclaimed cancellations retain diagnostics alone.
        // Preflight and spawn failures preserve the inherited review budget.
        // trace:BUG-2518 | ai:codex
        // trace:TASK-3112 | ai:codex
        let setup_retry = pickup_retried || pickup_retries > 0 || entry.attempts.iter().any(|a| a.head == change.head && a.phase == Phase::Failed && (a.setup_retry || (!a.retryable_fetch && a.identity.is_some() && a.diagnostic.is_some())));
        let attempt = Attempt { pickup: PickupRetry { pickup_retries, pickup_retry_at: None }, no_verdict_attempts, no_verdict_retry_at: None, review_lease: None, admission_hub: None, setup_retry, retryable_fetch: false, fetch_failures, head: change.head.clone(), token: uuid::Uuid::new_v4().to_string(), vendor, phase: Phase::Reserved, identity: None, diagnostic: None, dispatcher: None, spawning: false, worker: None, reviewer_spawning: false, reviewer: None, pgid: None, supersede: None, settle: None };
        // Nothing is active here, so earlier terminal attempts are history only:
        // durable verdicts carry the rounds. trace:TASK-1993 | ai:claude
        entry.attempts.clear();
        entry.attempts.push(attempt.clone());
        Ok(Action::Dispatch(attempt))
    })?;
    Ok((action, outcome))
}

/// The cheap, lock-held admission pre-check run before the forge probe (two
/// fetches, a merge-base and two diffs): `Some(reason)` when this head can
/// neither be dispatched nor needs a stale-head notice — its notice was sent,
/// a review of it is reserved or running, it already has a
/// recorded review, or the change is at the round cap. A merge-base notice
/// asks for a merge *before review*, so a head already reviewed gets none;
/// one whose review exited unfinished is still probed.
// trace:TASK-1955 | ai:claude (TASK-2064, TASK-1-411)
fn probe_unneeded(store: &Store, change: &forge::Change) -> Result<Option<String>> {
    probe_unneeded_with_coverage(store, change, || dispatch_carried_approval(store, change))
}

// Test seam: runs once, right after admission's single marker read, so a test
// can replace the marker between that read and any later (regressed) open.
// trace:BUG-2822 | ai:claude
#[cfg(test)]
thread_local! {
    static AFTER_MARKER_SNAPSHOT: std::cell::Cell<Option<fn(&Path, u64)>> =
        const { std::cell::Cell::new(None) };
}

/// Watch admission requires evidence that a matching marker ended or belongs to the caller.
// trace:TASK-HOME-2091 trace:BUG-2806 | ai:codex
fn blocks_review_dispatch(
    root: &Path,
    pr: u64,
    head: &str,
) -> anyhow::Result<Option<crate::gate::review_marker::Marker>> {
    use crate::gate::review_marker::{covers_head, expired_reason, read_snapshot};
    use aida_core::proc_identity::{observe_legacy_registry, Verdict};
    use anyhow::{bail, ensure};

    // One bounded open: the raw body and parsed marker share a snapshot.
    // trace:BUG-2822 | ai:claude
    let Some((body, m)) = read_snapshot(root, pr).context("cannot read review marker")? else {
        return Ok(None);
    };
    #[cfg(test)]
    if let Some(hook) = AFTER_MARKER_SNAPSHOT.take() {
        hook(root, pr);
    }
    let field = |name: &str| crate::gate::review_marker::single_field(&body, name);
    ensure!(
        field("head_sha")?.unwrap_or_default() == m.head_sha,
        "review marker head changed during admission"
    );
    if !covers_head(&m.head_sha, Some(head)) {
        return Ok(None);
    }
    ensure!(
        field("pid")?.and_then(|pid| pid.parse().ok()) == Some(m.pid) && m.pid <= i32::MAX as u32,
        "invalid holder PID in review marker"
    );
    if m.pid == 0 {
        ensure!(
            m.started_at != 0
                && field("ttl_secs")?.and_then(|ttl| ttl.parse().ok()) == Some(m.ttl_secs)
                && field("started_at")?.and_then(|time| time.parse().ok()) == Some(m.started_at),
            "invalid claim expiry in review marker"
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        return Ok(expired_reason(&m, "", now).is_none().then_some(m));
    }
    ensure!(
        !m.host.is_empty()
            && field("host")? == Some(m.host.as_str())
            && m.host == crate::coordination::hostname(),
        "holder host is unavailable or foreign"
    );
    let namespace = field("pid_namespace")?
        .filter(|ns| !ns.is_empty())
        .map(|ns| ns.parse::<std::num::NonZeroU64>().map(|ns| ns.get()))
        .transpose()
        .context("invalid holder PID namespace in review marker")?;
    let start = field("pid_start")?.filter(|s| !s.is_empty());
    ensure!(
        start == m.pid_start.as_deref(),
        "review marker identity changed during admission"
    );
    match observe_legacy_registry(m.pid, start, namespace) {
        Verdict::Alive => Ok((m.pid != std::process::id()).then_some(m)),
        Verdict::Dead(_) => {
            ensure!(
                crate::gate::kernel_deps::review_ownership_ended(root, &m) != Some(None),
                "review ownership is active or unreadable"
            );
            Ok(None)
        }
        Verdict::ForeignUnknown(reason) => {
            bail!("holder liveness could not be verified ({reason:?})")
        }
    }
}

fn reviewer_marker_block(store: &Store, change: &forge::Change) -> Option<String> {
    let key = change.key();
    let head = &change.head;
    match blocks_review_dispatch(&store.root, change.id, head) {
        Ok(None) => None,
        Ok(Some(_)) => Some(format!("live reviewer already holds {key} at {head}")),
        Err(error) => Some(format!(
            "cannot rule out a live reviewer for {key} at {head}: {error:#}"
        )),
    }
}

/// The one line a refused watch child prints before exiting 0; `holder`
/// is `review-watch reservation KEY`, `pid P` or `marker`.
// trace:BUG-2913 | ai:claude
pub(crate) fn pickup_refusal_line(key: &str, head: &str, holder: &str) -> String {
    let short = Some(head.chars().take(9).collect::<String>()).filter(|s| !s.is_empty());
    let short = short.as_deref().unwrap_or("an unknown head");
    format!("{key} at {short}: a review is already running ({holder}); not launching")
}

/// The single claim a reviewer launch takes at pickup, under the same store
/// transaction `reserve_dispatch` uses for the change: refused (with the line
/// to print) while another review-watch attempt or a live marker holds this
/// head, else the marker is written and held until the returned guard drops.
/// An empty `head` is unknown and matches every head. The review-watch child
/// of the reservation is admitted to its own attempt.
// trace:BUG-2913 | ai:claude
pub(crate) fn claim_review_pickup(root: &Path, pr: u64, head: &str) -> Result<PickupClaim> {
    // An origin review-watch cannot pin has no reservations: the marker alone.
    let Ok(repository) = forge::Repository::load(root) else {
        return claim_marker(root, &format!("PR-{pr}"), pr, head, false);
    };
    let gitlab = repository.identity.starts_with("gitlab:");
    let store = Store::open(root, &repository.identity)?;
    claim_pickup_in(
        &store,
        &format!("{}-{pr}", ["PR", "MR"][usize::from(gitlab)]),
        pr,
        head,
    )
}

type PickupClaim = std::result::Result<crate::gate::review_marker::MarkerGuard, PickupRefusal>;

/// A refused reviewer pickup: the line to print, and whether this start is
/// the watch's own attempt (its last line and exit 0 then stay as before).
// trace:BUG-3078 | ai:claude
#[derive(Debug)]
pub(crate) struct PickupRefusal {
    pub(crate) line: String,
    pub(crate) watch_child: bool,
}

fn claim_pickup_in(store: &Store, key: &str, pr: u64, head: &str) -> Result<PickupClaim> {
    let env = aida_core::exec_context::Environment::capture();
    let matches_head = env
        .var(WATCH_HEAD)
        .is_ok_and(|h| !head.is_empty() && h == head);
    let me = matches_head.then(Identity::current).transpose()?;
    store.transaction(key, |state| {
        let own = |a: &Attempt| {
            me.is_some()
                && a.head == head
                && a.phase == Phase::Running
                && a.spawning
                && a.worker.as_ref().is_none_or(|w| Some(w) == me.as_ref())
        };
        let attempts = state.entries.get(key).map_or(&[][..], |e| &e.attempts);
        let covers = |a: &Attempt| crate::gate::review_marker::covers_head(&a.head, Some(head));
        // A start is the watch's own only when its record holds the attempt:
        // decided once, here, never from the inherited variable alone.
        // trace:BUG-3078 | ai:claude
        let watch_child = attempts.iter().any(own);
        if let Some(a) = attempts.iter().find(|a| active(a) && covers(a) && !own(a)) {
            let mut holder = format!("review-watch reservation {key}");
            if !watch_child {
                if let Some(vendor) = &a.vendor {
                    holder.push_str(&format!(" by {vendor}"));
                }
                if let Some(reviewer) = &a.reviewer {
                    holder.push_str(&format!(" (pid {})", reviewer.pid));
                }
                return Ok(Err(PickupRefusal { line: format!("{holder} holds this review since an unknown time, until the attempt ends. See `aida review watch status`."), watch_child }));
            }
            return Ok(Err(PickupRefusal { line: pickup_refusal_line(key, head, &holder), watch_child }));
        }
        claim_marker(&store.root, key, pr, head, watch_child)
    })
}

/// Refuse while a live marker holds `head`, else write and hold this
/// process's marker. An unreadable marker refuses (fails closed).
fn claim_marker(root: &Path, key: &str, pr: u64, head: &str, child: bool) -> Result<PickupClaim> {
    use crate::gate::review_marker::{hold, Marker};
    let blocked = blocks_review_dispatch(root, pr, head);
    if !matches!(blocked, Ok(None)) {
        let holder = match blocked {
            Ok(Some(m)) if !child && m.started_at != 0 => {
                let mut description = m.describe();
                if m.pid != 0 {
                    description.push_str("; a new start waits until that process ends");
                }
                description
            }
            Err(_) if !child => "a claim that could not be read".to_string(),
            _ if !child => "a claim that has just changed; try again".to_string(),
            Ok(Some(m)) if m.pid != 0 => format!("pid {}", m.pid),
            _ => "marker".to_string(),
        };
        let line = if child {
            pickup_refusal_line(key, head, &holder)
        } else {
            format!("{key}: {holder}. For an abandoned review use `aida review claim --pr {pr} --release`.")
        };
        return Ok(Err(PickupRefusal {
            line,
            watch_child: child,
        }));
    }
    let marker = Marker::for_this_process(pr, Some(head), None, "reviewer pickup");
    Ok(Ok(hold(root, marker)?))
}

/// Fast freshness (synthetic-merge conflict probing, no branch update) applies
/// only to a change based on the protected branch. Integration-track and
/// stacked changes keep the ordinary stale-base handling, never a refusal.
// trace:STORY-2763 | ai:claude
pub(super) fn fast_freshness(root: &Path, change: &forge::Change) -> bool {
    crate::gate::review_freshness::for_head(root, &change.head)
        == crate::gate::review_freshness::Freshness::Fast
        && crate::gate::review_carryover::protected_base(root).is_ok_and(|p| p == change.base)
}

/// Whether a probed head is refused for a textual conflict on a fast change.
/// The project's `[review] stale_base` policy alone decides the refusal
/// (`stale_refused`); fast freshness decides only what the refusal records:
/// implementer rework, since a fast head never has its branch updated.
// trace:STORY-2763 | ai:claude
fn refused_fast_conflict(root: &Path, change: &forge::Change) -> Result<bool> {
    Ok(change.conflict == Some(true)
        && fast_freshness(root, change)
        && stale_refused(root, change)?)
}

// trace:STORY-2694 | ai:codex
fn probe_unneeded_with_coverage(
    store: &Store,
    change: &forge::Change,
    coverage: impl FnOnce() -> Option<String>,
) -> Result<Option<String>> {
    let key = change.key();
    let head = change.head.as_str();
    // A sent notice settles the head only under the default policy; under the
    // others the head is probed, since an overlapping head may be reviewable.
    // trace:STORY-2821 | ai:claude
    let notice_settles = crate::review_helpers::read_stale_base_policy(&store.root)?
        == crate::pr_rebase::StaleBasePolicy::RefuseOnOverlap;
    let recorded = store.transaction(&key, |state| {
        if let Some(reason) = reviewer_marker_block(store, change) {
            return Ok(Some((reason, false)));
        }
        let Some(entry) = state.entries.get(&key) else {
            return Ok(None);
        };
        if notice_settles && entry.notices.get(head).is_some_and(|n| n.sent) {
            return Ok(Some((update::STALE_NOTIFIED.to_string(), false)));
        }
        Ok(entry
            .attempts
            .iter()
            .find(|a| {
                a.head == head
                    && matches!(
                        a.phase,
                        Phase::RemoteHeld | Phase::Reserved | Phase::Running
                    )
            })
            .map(|a| {
                // `admit_change` keys an unresolved remote hold on this exact
                // reason. trace:BUG-2674 | ai:claude
                if a.phase == Phase::RemoteHeld {
                    (REMOTE_HELD_UNRESOLVED.to_string(), true)
                } else {
                    (format!("head already reserved ({:?})", a.phase), false)
                }
            }))
    })?;
    if let Some((reason, false)) = &recorded {
        return Ok(Some(reason.clone()));
    }
    let covered = coverage();
    if let Some(reason) = covered {
        return Ok(Some(reason));
    }
    let history = store.history_for_head(&key, &change.head)?;
    if history.conclusive(head) {
        return Ok(Some("head already has a recorded review".into()));
    }
    if let Some((reason, true)) = recorded {
        return Ok(Some(reason));
    }
    if history.blocking() >= store.max_rounds {
        // A capped head never reaches selection, so preserve its consumed
        // rounds here before returning the skip. trace:TASK-3808 | ai:codex
        let fast = crate::gate::review_freshness::for_head(&store.root, head)
            == crate::gate::review_freshness::Freshness::Fast;
        store.transaction(&key, |_| {
            store.retain(&key, history.all_blocking_keys(), fast)
        })?;
        return Ok(Some(store.round_cap_reason()));
    }
    Ok(None)
}

// trace:STORY-2694 | ai:codex
fn dispatch_carried_approval(store: &Store, change: &forge::Change) -> Option<String> {
    let proof = crate::gate::merge_hold_core::live_carried_approval(
        &[&store.root],
        &store.root,
        change.id,
        &change.head,
        Some(&change.base),
        &[],
        true,
    )
    .ok()?;
    Some(format!("APPROVED at {}, carried to {} (proof base {} at {}); CI at the current head is still required",
        proof.approved_sha, proof.new_head, proof.base_ref, proof.base_tip))
}

// trace:TASK-1993 | ai:claude
fn capacity_holders(state: &State) -> String {
    let holders: Vec<String> = state
        .entries
        .iter()
        .flat_map(|(key, entry)| {
            entry
                .attempts
                .iter()
                .filter(|a| active(a))
                .map(move |a| (key, a))
        })
        .map(|(key, a)| {
            format!(
                "{key} at {} ({:?}, token {}{})",
                &a.head[..12],
                a.phase,
                a.token,
                if a.phase == Phase::Superseding {
                    // trace:TASK-1945 | ai:claude
                    format!("; {}", hold_cause(key, a))
                } else if a.phase == Phase::Running && a.unrecorded_descendant() {
                    // trace:TASK-1993 | ai:claude
                    format!("; ambiguous: its queue-work or reviewer process was never recorded, so it is held until an operator confirms no `queue work {key}` or reviewer process for it remains and then runs `aida review watch --release {key}`")
                } else {
                    String::new()
                }
            )
        })
        .collect();
    holders.join(", ")
}

/// Why a superseding attempt still holds its slot.
// trace:TASK-1945 | ai:claude
fn hold_cause(key: &str, attempt: &Attempt) -> String {
    let receipt = attempt.supersede.as_ref();
    // trace:BUG-2863 | ai:codex
    if let Some(settle) = &attempt.settle {
        return format!(
            "superseded for head {}, its processes are gone and its completion is being recorded: {}",
            receipt.map_or("unknown", |s| s.by.get(..12).unwrap_or(&s.by)),
            settle.error.as_deref().unwrap_or("waiting for its turn or for a lock")
        );
    }
    format!(
        "superseded for head {}, held until its processes are confirmed gone: {}; if this persists, stop them and run `aida review watch --release {key}`",
        receipt.map_or("unknown", |s| s.by.get(..12).unwrap_or(&s.by)),
        receipt
            .and_then(|s| s.diagnostic.as_deref())
            .unwrap_or("waiting for them to exit")
    )
}

// Count only reviews assigned to this exact local process, via the reviewer
// receipt. Dispatcher/worker receipts and skipped changes carry no such assignment.
// trace:BUG-2631 | ai:codex
pub(crate) fn pending_verdict_count(
    root: &Path,
    seat: &crate::agent_registry::AgentRegistryEntry,
) -> Option<usize> {
    use crate::gate::review_verdict::{read_verdict_for_sha, VerdictKind};

    let identity = seat.process_identity()?;
    let state = read_only_state(root)?;
    if state.version != 1 {
        return None;
    }
    Some(
        state
            .entries
            .iter()
            .filter(|(key, entry)| {
                let Some(attempt) = entry.attempts.last() else {
                    return false;
                };
                attempt.phase == Phase::Running
                    && attempt
                        .reviewer
                        .as_ref()
                        .and_then(Identity::process_identity)
                        .as_ref()
                        == Some(&identity)
                    && parse_key(key).is_ok()
                    && valid_sha(&attempt.head)
                    && read_verdict_for_sha(root, key, &attempt.head)
                        .is_none_or(|verdict| verdict.kind == VerdictKind::Waiting)
            })
            .count(),
    )
}

/// Each change whose slot a superseded review still holds, with the cause,
/// read without creating or changing any watcher state (`aida ps`).
// trace:TASK-1945 | ai:claude
pub(crate) fn held_slots(root: &Path) -> Vec<(String, String)> {
    let Some(state) = read_only_state(root) else {
        return Vec::new();
    };
    state
        .entries
        .iter()
        .flat_map(|(key, entry)| {
            entry
                .attempts
                .iter()
                .filter(|a| a.phase == Phase::Superseding)
                .map(move |a| (key.clone(), hold_cause(key, a)))
        })
        .collect()
}

/// Where the watcher stands on a change's latest attempt (landing-drought).
// trace:STORY-3131 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewWatch {
    /// Reserved, running, owned by a peer hub, or being superseded by a
    /// newer head: the review is coming.
    InFlight,
    /// Failed, exited or completed without a verdict: the watcher will not
    /// review this head again until an operator releases it.
    Held,
}

/// Each (change key, head, state) by its latest attempt, read without
/// changing watcher state. A superseded attempt confirmed gone is omitted:
/// the change's new head is merely waiting for capacity.
// trace:STORY-3131 | ai:claude
pub(crate) fn review_heads(root: &Path) -> Vec<(String, String, ReviewWatch)> {
    read_only_state(root).map_or_else(Vec::new, |state| latest_watch(&state))
}

fn latest_watch(state: &State) -> Vec<(String, String, ReviewWatch)> {
    state
        .entries
        .iter()
        .filter_map(|(key, entry)| {
            let attempt = entry.attempts.last()?;
            let watch = match attempt.phase {
                Phase::RemoteHeld | Phase::Reserved | Phase::Running | Phase::Superseding => {
                    ReviewWatch::InFlight
                }
                Phase::Failed | Phase::Exited | Phase::Completed => ReviewWatch::Held,
                Phase::Superseded => return None,
            };
            Some((key.clone(), attempt.head.clone(), watch))
        })
        .collect()
}

/// The watcher state of the project `root` belongs to, read without creating
/// or changing anything; `None` when there is none or it is unreadable.
// trace:TASK-1945 | ai:claude
fn read_only_state(root: &Path) -> Option<State> {
    let root = forge::main_root(root).unwrap_or_else(|_| root.to_path_buf());
    let runtime = Directory::existing(&root.join(".aida")).ok()??;
    let dir = Directory::existing(&runtime.path().join("review-watch")).ok()??;
    serde_json::from_slice::<State>(&dir.read(STATE).ok()??).ok()
}

/// Supersede the change's active attempt at an obsolete head. `Some(cause)`
/// while that attempt still holds the change: no head of it is admitted
/// until every recorded process is confirmed gone. `reread` is one
/// authoritative forge read of the head, taken with no lock held before the
/// intent is written. Signals are claimed under the per-change lock and sent
/// outside it; the watcher never blocks on an exit.
// trace:TASK-1945 | ai:claude
fn supersede(
    store: &Store,
    change: &forge::Change,
    reread: impl FnOnce() -> Result<String>,
) -> Result<Option<String>> {
    let key = change.key();
    let head = change.head.as_str();
    // A supersede in progress is driven to the end even if the change has
    // moved back to that attempt's head.
    let found = store.transaction(&key, |state| {
        Ok(state.entries.get(&key).and_then(|e| {
            e.attempts
                .iter()
                .find(|a| active(a) && (a.head != head || a.phase == Phase::Superseding))
                .map(|a| (a.token.clone(), a.phase.clone()))
        }))
    })?;
    let Some((token, phase)) = found else {
        return Ok(None);
    };
    if phase != Phase::Superseding {
        match reread() {
            Ok(current) if current == head => {}
            Ok(_) => {
                return Ok(Some(
                    "head moved again before the earlier review could be superseded; retrying next pass".into(),
                ))
            }
            Err(error) => {
                return Ok(Some(format!(
                    "head re-read refused; the earlier review is not superseded: {error:#}"
                )))
            }
        }
        let phase = store.transaction(&key, |state| {
            let Some(a) = attempt_mut(state, &key, &token) else {
                return Ok(None);
            };
            if admitted(a) && a.head != head {
                a.phase = Phase::Superseding;
                a.supersede = Some(Supersede {
                    by: head.to_string(),
                    requested_at: chrono::Utc::now(),
                    term_at: None,
                    kill_at: None,
                    diagnostic: None,
                });
            }
            Ok(Some(a.phase.clone()))
        })?;
        if phase != Some(Phase::Superseding) {
            // It ended on its own meanwhile.
            return Ok(None);
        }
        eprintln!("{key}: superseding the review of an earlier head for {head}");
    }
    advance(store, &key, &token)
}

/// One step of a superseding attempt: confirm it gone, or claim and send its
/// next signal. `Some(cause)` while it still holds its slot.
// trace:TASK-1945 | ai:claude
fn advance(store: &Store, key: &str, token: &str) -> Result<Option<String>> {
    let key = key.to_string();
    let mut owed = None;
    // Confirm, or claim the next signal; never signal under the lock.
    let claim = store.transaction(&key, |state| {
        let Some(a) = attempt_mut(state, &key, token).filter(|a| a.phase == Phase::Superseding)
        else {
            return Ok(None);
        };
        let cause = match confirm(a) {
            Ok(()) => {
                // Process exit frees watcher capacity even when best-effort
                // ownership evidence cannot be recorded. Pickup still requires
                // a valid receipt before retiring the retained checkout.
                // trace:BUG-2498 | ai:codex
                if a.review_lease.is_some() {
                    owed = claim_settlement(a)?;
                } else {
                    a.phase = Phase::Superseded;
                }
                return Ok(None);
            }
            Err(cause) => cause,
        };
        let receipt = a
            .supersede
            .as_mut()
            .context("superseding attempt has no receipt")?;
        let now = chrono::Utc::now();
        let elapsed = |at: chrono::DateTime<chrono::Utc>| {
            (now - at).to_std().unwrap_or_default() >= SUPERSEDE_GRACE
        };
        let killed = receipt.kill_at.is_some_and(elapsed);
        let signal = match (receipt.term_at, receipt.kill_at) {
            (None, _) => {
                receipt.term_at = Some(now);
                Some(signal::Signal::Term)
            }
            (Some(term), None) if elapsed(term) => {
                receipt.kill_at = Some(now);
                Some(signal::Signal::Kill)
            }
            _ => None,
        };
        Ok(Some((signal, cause, killed, a.clone())))
    })?;
    if let Some((nonce, snapshot)) = owed {
        settle_receipt(store, &key, token, &nonce, &snapshot)?;
    }
    let Some((signal, cause, killed, attempt)) = claim else {
        return still_held(store, &key, token);
    };
    // Every holding pass rebuilds the cause from the processes running now,
    // so it never names one that has since exited.
    let anchor = attempt.dispatcher.as_ref().or(attempt.identity.as_ref());
    let held = signal::signal_attempt(&attempt.recorded(), attempt.pgid, anchor, signal);
    let mut diagnostic = std::iter::once(cause)
        .chain(held)
        .collect::<Vec<_>>()
        .join("; ");
    if killed {
        diagnostic.push_str(" after SIGKILL and its grace");
    }
    let diagnostic = bounded_diagnostic(&diagnostic);
    store.transaction(&key, |state| {
        if let Some(receipt) = attempt_mut(state, &key, token)
            .filter(|a| a.phase == Phase::Superseding)
            .and_then(|a| a.supersede.as_mut())
        {
            receipt.diagnostic = Some(diagnostic.clone());
        }
        Ok(())
    })?;
    still_held(store, &key, token)
}

fn still_held(store: &Store, key: &str, token: &str) -> Result<Option<String>> {
    let state = store.load()?;
    Ok(state
        .entries
        .get(key)
        .and_then(|e| e.attempts.iter().find(|a| a.token == token))
        .filter(|a| a.phase == Phase::Superseding)
        .map(|a| hold_cause(key, a)))
}

/// Under admission.lock, after `confirm`: record that this process now tries to
/// publish the receipt. Returns the nonce and the lease snapshot, or `None` when
/// another live settler is at it.
// trace:BUG-2863 | ai:codex
fn claim_settlement(a: &mut Attempt) -> Result<Option<(String, String)>> {
    let settler = Identity::current()?;
    // One process settles one receipt at a time, so an open try of its own is
    // a try whose result could not be recorded.
    let busy = |s: &Settle| s.nonce.is_some() && s.settler != settler && s.live();
    if a.settle.as_ref().is_some_and(busy) {
        return Ok(None);
    }
    let nonce = uuid::Uuid::new_v4().to_string();
    let (first_error_at, error) = a
        .settle
        .take()
        .map_or((None, None), |s| (s.first_error_at, s.error));
    a.settle = Some(Settle {
        nonce: Some(nonce.clone()),
        settler,
        tried_at: chrono::Utc::now(),
        first_error_at,
        error,
    });
    Ok(a.review_lease.clone().map(|snapshot| (nonce, snapshot)))
}

/// Publish or adopt the owed receipt with admission.lock free, then record the
/// result in a short second hold. A result changes nothing unless the attempt
/// still waits for exactly this try.
// trace:BUG-2863 | ai:codex
fn settle_receipt(
    store: &Store,
    key: &str,
    token: &str,
    nonce: &str,
    snapshot: &str,
) -> Result<()> {
    let ended = review_ended(
        &store.root,
        snapshot,
        std::time::Instant::now() + SETTLE_TRY,
    );
    #[cfg(test)]
    if let Some(seam) = BEFORE_SETTLE_RESULT.with(|s| s.borrow_mut().take()) {
        seam();
    }
    let refused = store.transaction(key, |state| {
        let Some(a) = attempt_mut(state, key, token).filter(|a| {
            a.phase == Phase::Superseding && a.review_lease.as_deref() == Some(snapshot)
        }) else {
            return Ok(None);
        };
        let Some(settle) = a
            .settle
            .as_mut()
            .filter(|s| s.nonce.as_deref() == Some(nonce))
        else {
            return Ok(None);
        };
        settle.nonce = None;
        let refused = match &ended {
            Ok(true) => None,
            Ok(false) => return Ok(None),
            Err(error) => Some(bounded_diagnostic(&format!(
                "review completion receipt refused; retained checkout requires recovery: {error:#}"
            ))),
        };
        if refused.is_some() {
            // A first error dated in the future starts again after a clock rollback.
            let now = chrono::Utc::now();
            let first = settle.first_error_at.filter(|at| *at <= now).unwrap_or(now);
            settle.first_error_at = Some(first);
            settle.error = refused.clone();
            if Settle::recent(first) {
                return Ok(None);
            }
            a.diagnostic = refused.clone();
        }
        a.review_lease = None;
        a.settle = None;
        a.phase = Phase::Superseded;
        Ok(refused)
    })?;
    if let Some(diagnostic) = refused {
        eprintln!("{key}: {diagnostic}");
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static BEFORE_SETTLE_RESULT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_LOST_RECEIPT: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
    static FAIL_ENDED_PROBE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the captured review lease has ended, publishing its receipt if it is
/// still owed. `false` means a lock or `until` ran out. With admission.lock
/// held, use the short shared reconciliation deadline. The answer frees a slot
/// and permits no cleanup.
// trace:BUG-2863 | ai:codex
fn review_ended(root: &Path, snapshot: &str, until: std::time::Instant) -> Result<bool> {
    let lease: crate::SessionLease = toml::from_str(snapshot)?;
    let ended = || crate::ownership::reader::review_lease_ended_until(root, &lease, Some(until));
    #[cfg(test)]
    let ended = || {
        if FAIL_ENDED_PROBE.with(|fail| fail.replace(false)) {
            anyhow::bail!("transient ended lookup failure");
        }
        ended()
    };
    if !crate::lease_path(root, &lease.id).try_exists()? || ended().unwrap_or(false) {
        return Ok(true);
    }
    let outcome = crate::ownership::reader::review_finished_until(
        root,
        &lease,
        Some(std::time::Instant::now() + SETTLE_LEASE_WAIT),
        Some(until),
    )?;
    Ok(outcome != crate::ownership::reader::ReceiptOutcome::Deferred)
}

fn attempt_mut<'a>(state: &'a mut State, key: &str, token: &str) -> Option<&'a mut Attempt> {
    state
        .entries
        .get_mut(key)
        .and_then(|e| e.attempts.iter_mut().find(|a| a.token == token))
}

/// Every process of a superseded attempt is provably gone: each recorded
/// identity, every member of its recorded group, and any process that was
/// being spawned but never recorded.
// trace:TASK-1945 | ai:claude
fn confirm(attempt: &Attempt) -> std::result::Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err(signal::UNSUPPORTED.into());
    }
    if let Some(process) = attempt.recorded().into_iter().find(|p| p.alive()) {
        return Err(format!("recorded process {} is still running", process.pid));
    }
    // BUG-2425: a group led from another PID namespace cannot be scanned
    // here; with every recorded process past its backstop (checked above),
    // the group is gone with its namespace. trace:BUG-2425 | ai:claude
    let anchor = attempt.dispatcher.as_ref().or(attempt.identity.as_ref());
    if anchor.is_some_and(|a| !a.observable()) {
        return Ok(());
    }
    let unrecorded = attempt.unrecorded_descendant()
        || (attempt.identity.is_none() && attempt.dispatcher.is_none());
    match attempt.pgid {
        Some(pgid) => {
            if let Some(pid) = signal::group_members(pgid)?.first() {
                return Err(format!(
                    "process {pid} in the review's process group {pgid} is still running"
                ));
            }
        }
        None if unrecorded => {
            return Err("a review process was being spawned but never recorded, and no process group was recorded to prove it gone".into())
        }
        None => {}
    }
    Ok(())
}

fn stale_message(
    repository: &str,
    key: &str,
    change: &forge::Change,
    to: &str,
) -> aida_core::mailbox::Message {
    stale_message_for(repository, key, change, Some(&change.base), to)
}

/// The stale-head notice naming the change's own base. `None` renders the
/// original default-branch wording, accepted only for a pending notice
/// recorded before the base was named. The ID never depends on the wording.
// trace:TASK-1993 | ai:claude
fn stale_message_for(
    repository: &str,
    key: &str,
    change: &forge::Change,
    base: Option<&str>,
    to: &str,
) -> aida_core::mailbox::Message {
    use aida_core::mailbox::{Intent, Message, Recipient, SenderSource};
    let (behind, merge) = match base {
        Some(base) => (
            format!("is behind its base branch `{base}`"),
            format!("Merge `{base}`"),
        ),
        None => (
            "is behind the default branch".into(),
            "Merge the default branch".into(),
        ),
    };
    let subject = match base {
        Some(base) => format!("{key}: merge `{base}` before review"),
        None => format!("{key}: merge the default branch before review"),
    };
    let id = format!(
        "review-watch-{:x}",
        Sha256::digest(format!("{repository}\0{key}\0{}\0stale", change.head))
    );
    Message { id: id.clone(), thread_id: id, from: "review-watch".into(), to: Recipient::Agent(to.to_string()),
        timestamp: chrono::Utc::now().timestamp_millis(), in_reply_to: None, // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
        body: format!("{key} at {} {behind} with overlapping paths. {merge} into the branch and push before review. The watcher did not update the branch.", change.head),
        subject: Some(subject), urgent: false, intent: Intent::Request,
        retracted: false, deleted: false, archived: false, from_source: SenderSource::Explicit,
        from_role: None, from_seat: None, from_session: None, from_vendor: None, relayed_from: None }
}

/// A deterministic mailbox ID and no-clobber publication close the
/// delivery-before-sent-receipt crash window without overwriting reader state.
fn deliver(root: &Path, notice: &Notice) -> Result<()> {
    let runtime = Directory::shared(&root.join(".aida"))?;
    let mailbox = Directory::shared(&runtime.path().join("mailbox"))?;
    let name = format!("{}.json", notice.message.id);
    let mut temp = tempfile::NamedTempFile::new_in(mailbox.path())?;
    temp.write_all(&serde_json::to_vec_pretty(&notice.message)?)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(mailbox.path().join(&name)) {
        Ok(_) => {
            mailbox.handle.sync_all()?;
            Ok(())
        }
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let bytes = mailbox
                .read_file(&name, true)?
                .context("notification disappeared during retry")?;
            let old: aida_core::mailbox::Message = serde_json::from_slice(&bytes)?;
            anyhow::ensure!(
                old.id == notice.message.id
                    && old.thread_id == notice.message.thread_id
                    && old.from == notice.message.from
                    && old.to == notice.message.to
                    && old.body == notice.message.body
                    && old.subject == notice.message.subject,
                "notification ID collision; existing message retained"
            );
            Ok(())
        }
        Err(e) => Err(e.error.into()),
    }
}

fn queue_args(key: &str, vendor: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "queue".into(),
        "work".into(),
        key.into(),
        "--role".into(),
        "reviewer".into(),
        "--no-human".into(),
        "--fresh".into(),
    ];
    if let Some(vendor) = vendor {
        args.extend(["--vendor".into(), vendor.into()]);
    }
    args
}

/// The track a reviewer launcher must run to take a PR on `base`: the
/// integration track for an integration-base PR, otherwise none (the watch's own).
/// Same rule as `land::track_of`, which takes a whole landing row.
// trace:BUG-2946 | ai:claude
fn track_for_base(base: &str) -> Option<&'static str> {
    (base == crate::land::INTEGRATION_BRANCH).then_some(crate::land::INTEGRATION_BRANCH)
}

/// Run the reviewer child under its PR's own track, so `queue work` on an
/// integration-track spec is not refused as a main-track launch.
// trace:BUG-2946 | ai:claude
fn set_reviewer_track(command: &mut Command, base: &str) {
    if let Some(track) = track_for_base(base) {
        command.env("AIDA_TRACK", track);
    }
}

// Clear inherited orchestration/gate context so queue work must take its
// ordinary standalone attested path in the same pinned repository.
// trace:TASK-1993 | ai:codex
pub(crate) fn watch_command(repo: &forge::Repository, root: &Path, program: &Path) -> Command {
    let mut command = Command::new(program);
    command.current_dir(root).stdin(Stdio::null());
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| {
            key.starts_with("AIDA_REVIEW_")
                || key.starts_with("AIDA_FROM_PR_")
                || key.starts_with("AIDA_AGENT_GATE_")
        }) {
            command.env_remove(key);
        }
    }
    command
        .env_remove("AIDA_GRADED_REVIEW_CONTEXT")
        .env_remove("AIDA_SESSION_PURPOSE")
        .env_remove("AIDA_CARGO_NO_SLOT");
    repo.pin_command(&mut command);
    command
}

// Kept separate from executable resolution so process-level fixtures exercise
// the production receipt/preflight/queue command boundary without an LLM.
// trace:TASK-1993 | ai:codex
fn child_with_program(
    root: &Path,
    repo: &forge::Repository,
    reservation: &str,
    program: &Path,
) -> Result<()> {
    let (key, token) = reservation
        .split_once(':')
        .context("invalid launch reservation")?;
    let id = parse_key(key)?;
    let store = Store::open(root, &repo.identity)?;
    let round = std::cell::Cell::new(0);
    let base = std::cell::RefCell::new(String::new());
    execute_reservation(
        &store,
        key,
        token,
        |attempt| {
            admission::require_pinned(root, &attempt.admission_hub)?;
            let checked = (|| {
                // An outage may have been recorded since the watcher reserved this review.
                // trace:STORY-3134 | ai:codex
                if let Some(vendor) = attempt.vendor.as_deref() {
                    crate::vendor_outage::refuse_launch(root, vendor)?;
                }
                let mut current = repo.change(root, id)?;
                let base_tip = repo.probe(root, &mut current)?;
                if current.head == attempt.head && refused_fast_conflict(root, &current)? {
                    crate::review_launch::route_rework(root, id, &current.head, &base_tip)?;
                    return Err(crate::gate::review_freshness::NeedsRework.into());
                }
                anyhow::ensure!(
                    current.head == attempt.head
                        && current.key() == key
                        && !stale_refused(root, &current)?,
                    "head changed before review dispatch"
                );
                round.set(store.round_for(key, attempt)?);
                // The spawn sets the reviewer's track from this base.
                // trace:BUG-2946 | ai:claude
                base.replace(current.base.clone());
                // A pause recorded after admission still stops this launch.
                // trace:BUG-2650 | ai:claude
                pause::check_launch(&store)
            })();
            if let Err(error) = checked {
                if let Err(cancel) = admission::transition(
                    root,
                    key,
                    &attempt.head,
                    token,
                    admission::State::Cancelled,
                    format!("pre-spawn preflight failed: {error:#}"),
                ) {
                    eprintln!("{key}: hub claim retained: {cancel:#}");
                }
                return Err(error);
            }
            // The local receipt is process-bound; the hub token is consumed
            // exactly once before any queue-work/reviewer process is started.
            // trace:STORY-2492 | ai:codex
            admission::transition(
                root,
                key,
                &attempt.head,
                token,
                admission::State::Running,
                format!(
                    "dispatcher {}:{}:{} passed exact-head preflight",
                    boot_id()?,
                    std::process::id(),
                    Identity::current()?.start
                ),
            )?;
            Ok(())
        },
        |attempt| {
            let mut cmd = watch_command(repo, root, program);
            cmd.args(queue_args(key, attempt.vendor.as_deref()))
                .env(WATCH_HEAD, &attempt.head)
                .env("AIDA_REVIEW_ROUND", round.get().to_string());
            // trace:BUG-2946 | ai:claude
            set_reviewer_track(&mut cmd, &base.borrow());
            // Mark spawning first, then record the child: a crash between the
            // two leaves the attempt held as ambiguous, never freed.
            // trace:TASK-1993 | ai:claude
            retry_busy(|| store.record_worker(key, token, None))?;
            let mut child = crate::process_retry::RetryEtxtbsy::spawn_retrying_etxtbsy(&mut cmd)?;
            match Identity::child(&child) {
                Ok(worker) => {
                    if let Err(error) = retry_busy(|| store.record_worker(key, token, Some(worker.clone()))) {
                        eprintln!("{key}: could not record the queue-work child; the attempt stays held as ambiguous: {error:#}");
                    }
                }
                Err(error) => eprintln!("{key}: queue-work child identity unavailable; the attempt stays held as ambiguous: {error:#}"),
            }
            let status = child.wait()?;
            // An observed queue exit alone cannot prove an unrecorded reviewer
            // stopped. Ambiguous descendants retain the distributed claim.
            // trace:STORY-2492 | ai:codex
            finish_admission(root, &store, key, token, &attempt.head, status)?;
            if !status.success() {
                // trace:TASK-1993 | ai:claude
                let log = log_name(key, token);
                let reason = log_tail(&store, &log).unwrap_or_default();
                anyhow::bail!("queue work exited {status}: {reason} (full log: .aida/review-watch/logs/{log})");
            }
            Ok(())
        },
    )
}

// A failed terminal publication is surfaced and the hub claim remains held.
// trace:STORY-2492 | ai:codex
fn finish_admission(
    root: &Path,
    store: &Store,
    key: &str,
    token: &str,
    head: &str,
    status: std::process::ExitStatus,
) -> Result<()> {
    let current = store.load()?;
    let finished = current
        .entries
        .get(key)
        .and_then(|e| e.attempts.iter().find(|a| a.token == token))
        .context("review attempt disappeared at exit")?;
    if !finished.unrecorded_descendant()
        && [&finished.worker, &finished.reviewer]
            .into_iter()
            .flatten()
            .all(|p| p.observable() && !p.alive())
    {
        // Require pre-spawn proof before giving back the attempt. trace:STORY-3134 | ai:codex
        let outage = status.code() == Some(crate::vendor_outage::LAUNCH_REFUSED_EXIT_CODE)
            && finished.worker.is_some()
            && !(finished.reviewer_spawning || finished.reviewer.is_some());
        let inconclusive = !outage
            && admission::Hub::load(root)?.is_some()
            && !review_publication::watcher_history(root, key)?
                .iter()
                .any(|(body, _)| {
                    crate::gate::review_verdict::parse_recorded_verdict(body).is_some_and(|v| {
                        v.reviewed_sha.as_deref() == Some(head)
                            && v.kind != crate::gate::review_verdict::VerdictKind::Waiting
                    })
                });
        admission::transition(root, key, head, token, admission::State::Terminal,
            format!("{}owner observed queue exit {status}; all recorded worker/reviewer identities stopped",
                if outage { admission::PRE_REVIEWER_OUTAGE }
                else if inconclusive {
                    if store.history(key)?.contains(head) { admission::INCONCLUSIVE }
                    else { admission::NO_VERDICT }
                } else { admission::VERDICT }))?;
        if outage {
            let reason =
                log_tail(store, &log_name(key, token)).unwrap_or_else(|| status.to_string());
            return Err(crate::vendor_outage::LaunchRefused(reason).into());
        }
    }
    Ok(())
}

fn execute_reservation(
    store: &Store,
    key: &str,
    token: &str,
    preflight: impl FnOnce(&Attempt) -> Result<()>,
    work: impl FnOnce(&Attempt) -> Result<()>,
) -> Result<()> {
    // No work begins before the durable, process-bound receipt. If this
    // dispatcher dies before a terminal receipt, the attempt stays Running
    // until a watcher proves the receipt's process identity is gone.
    let attempt = retry_busy(|| store.transition(key, token, Phase::Running))?;
    if let Err(error) = preflight(&attempt) {
        // No queue-work process was started, so this reservation can retry
        // without consuming a review round or claiming reviewer completion.
        // trace:STORY-2763 | ai:codex
        if error.is::<crate::gate::review_freshness::NeedsRework>() {
            retry_busy(|| store.transition_routed(key, token, error.to_string()))?;
            return Ok(());
        }
        retry_busy(|| store.transition(key, token, Phase::Failed))?;
        if error.is::<pause::Paused>() {
            eprintln!("{key}: {error}");
            return Ok(());
        }
        return Err(error);
    }
    if let Err(error) = work(&attempt) {
        if error.is::<crate::vendor_outage::LaunchRefused>() {
            retry_busy(|| store.transition(key, token, Phase::Failed))?;
            return Err(error);
        }
        // The exit was observed in-process, so it is not ambiguous: record it
        // terminally with its reason. Only a lost dispatcher stays Running.
        // trace:TASK-1993 | ai:claude
        retry_busy(|| store.transition_with(key, token, Phase::Exited, Some(format!("{error:#}"))))
            .with_context(|| format!("{error:#}"))?;
        return Err(error);
    }
    retry_busy(|| store.transition(key, token, Phase::Completed))?;
    Ok(())
}

/// Retry a state transition through lock contention for the claim deadline:
/// terminal receipts get the same patience as the claim, so a finished review
/// is not left Running by a briefly busy lock.
// trace:TASK-1993 | ai:claude
fn retry_busy<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let deadline = std::time::Instant::now() + CLAIM_DEADLINE;
    loop {
        match f() {
            Err(e) if is_busy(&e) && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            result => return result,
        }
    }
}

/// The name of one attempt's dispatcher log under `.aida/review-watch/logs/`.
// trace:STORY-3291 | ai:claude
fn log_name(key: &str, token: &str) -> String {
    format!("{key}-{token}.log")
}

/// The last non-empty line of a dispatcher log: queue work's refusal reason.
// trace:TASK-1993 | ai:claude
// trace:BUG-3135 | ai:codex
fn log_tail(store: &Store, name: &str) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let logs = Directory::existing(&store.dir.path().join("logs")).ok()??;
    let mut file = logs.file(name, false).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .map(str::trim)
        .rfind(|line| story_refusal(line))
        .or_else(|| text.lines().map(str::trim).rfind(|line| !line.is_empty()))
        .map(bounded_diagnostic)
}

const REVIEWER_POLICY: &str = "Review-watch policy: do not run Cargo or local test/build commands. Inspect source and existing CI evidence; record the ordinary attested verdict. Never merge or update the branch.";

/// Called at the ordinary standalone-review launch boundary: outside a watch
/// launch, `None`; inside one, the prompt with the watch policy appended,
/// after revalidating head, overlap and reservation. The context restricts
/// the head and prompt; it supplies no seat or verdict authority.
// trace:TASK-1993 | ai:claude
pub(crate) fn reviewer_launch_prompt(root: &Path, id: u64, prompt: &str) -> Result<Option<String>> {
    Ok(reviewer_launch_context(root, id)?.then(|| format!("{prompt}\n\n{REVIEWER_POLICY}")))
}

pub(crate) fn reviewer_launch_context(root: &Path, id: u64) -> Result<bool> {
    let Some(head) = std::env::var_os(WATCH_HEAD) else {
        return Ok(false);
    };
    let head = head.to_str().context("invalid review-watch head context")?;
    anyhow::ensure!(valid_sha(head), "invalid review-watch head context");
    // Queue work revalidates before its verdict reset and the reviewer launch
    // asks again: the second call reuses the first's revalidated launch
    // instead of repeating the forge query, fetch and round transaction.
    // trace:TASK-1955 | ai:claude (TASK-1-415)
    let revalidated = LAUNCH.with(|launch| {
        launch.borrow().as_ref().is_some_and(|(r, _, key, h)| {
            r == root && h == head && parse_key(key).is_ok_and(|n| n == id)
        })
    });
    if revalidated {
        return Ok(true);
    }
    let repository = forge::Repository::load(root)?;
    let mut current = repository.change(root, id)?;
    let probed = repository.probe(root, &mut current);
    if let Err(error) = &probed {
        if error.downcast_ref::<forge::FetchUnavailable>().is_some() {
            let store = Store::open(root, &repository.identity)?;
            let me = Identity::current()?;
            store.transaction(&current.key(), |state| {
                let attempt = state
                    .entries
                    .get_mut(&current.key())
                    .and_then(|entry| {
                        entry
                            .attempts
                            .iter_mut()
                            .find(|a| admitted(a) && a.head == head)
                    })
                    .context("fetch retry reservation disappeared")?;
                anyhow::ensure!(
                    attempt.worker.as_ref() == Some(&me) && !attempt.reviewer_spawning,
                    "fetch retry worker identity changed"
                );
                attempt.retryable_fetch = true;
                Ok(())
            })?;
        }
    }
    let base_tip = probed?;
    if current.head == head && refused_fast_conflict(root, &current)? {
        crate::review_launch::route_rework(root, id, head, &base_tip)?;
        return Err(crate::gate::review_freshness::NeedsRework.into());
    }
    anyhow::ensure!(
        current.head == head && !stale_refused(root, &current)?,
        "review-watch head changed before reviewer launch; no review started"
    );
    let store = Store::open(root, &repository.identity)?;
    let key = current.key();
    let state = store.load()?;
    let attempt = state
        .entries
        .get(&key)
        .and_then(|entry| {
            entry
                .attempts
                .iter()
                .find(|a| admitted(a) && a.head == head)
        })
        .context("missing watcher reservation at reviewer launch")?;
    store.round_for(&key, attempt)?;
    LAUNCH.with(|launch| {
        *launch.borrow_mut() = Some((
            root.to_path_buf(),
            repository.identity.clone(),
            key,
            head.to_string(),
        ))
    });
    Ok(true)
}

// The revalidated watch launch this queue-work process serves, if any. The
// launch check and the reviewer spawn run on the same thread.
// trace:TASK-1993 | ai:claude
type Launch = (PathBuf, String, String, String);
thread_local! {
    static LAUNCH: std::cell::RefCell<Option<Launch>> = const { std::cell::RefCell::new(None) };
    // TASK-2807: agent processes this thread actually spawned, so a pickup
    // launch tells "the spawn failed" (rolled back) from "an agent ran".
    // trace:TASK-2807 | ai:claude
    static SPAWNED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// TASK-2807: how many agent processes this thread has spawned through
/// [`reviewer_status_on_spawn`]. Bumped only once `spawn` returned a child.
// trace:TASK-2807 | ai:claude
pub(crate) fn agent_spawn_count() -> u64 {
    SPAWNED.with(std::cell::Cell::get)
}

fn note_agent_spawned() {
    SPAWNED.with(|n| n.set(n.get() + 1));
}

/// Run the reviewer process queue work launches. Inside a watch launch, mark
/// it spawning, spawn it, and record its identity before waiting: it carries
/// the review and can outlive queue work and the dispatcher. Outside one,
/// this is the ordinary blocking run.
// trace:TASK-1993 | ai:claude
pub(crate) fn reviewer_status(cmd: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    reviewer_status_on_spawn(cmd, |_| {})
}

// trace:STORY-1843 | ai:codex
pub(crate) fn reviewer_status_on_spawn(
    cmd: &mut Command,
    on_spawn: impl FnOnce(u32),
) -> std::io::Result<std::process::ExitStatus> {
    use crate::process_retry::RetryEtxtbsy;
    // trace:BUG-2546 | ai:codex
    if let Some(grant) = cmd
        .get_envs()
        .find_map(|(key, value)| {
            (key == aida_core::launch_policy::GRANT_ENV)
                .then_some(value)
                .flatten()
        })
        .and_then(|v| v.to_str())
    {
        crate::reviewer_completion::bind_grant(grant);
    }
    let launch = LAUNCH.with(|launch| launch.borrow().clone());
    let Some((root, identity, key, head)) = launch else {
        let mut child = cmd.spawn_retrying_etxtbsy()?;
        note_agent_spawned();
        on_spawn(child.id());
        return crate::reviewer_completion::wait(&mut child);
    };
    let store = Store::open(&root, &identity).map_err(std::io::Error::other)?;
    retry_busy(|| store.record_reviewer(&key, &head, None)).map_err(std::io::Error::other)?;
    let mut child = cmd.spawn_retrying_etxtbsy()?;
    note_agent_spawned();
    on_spawn(child.id());
    match Identity::child(&child) {
        Ok(reviewer) => {
            if let Err(error) =
                retry_busy(|| store.record_reviewer(&key, &head, Some(reviewer.clone())))
            {
                eprintln!("{key}: could not record the reviewer process; the attempt stays held as ambiguous: {error:#}");
            }
        }
        Err(error) => eprintln!(
            "{key}: reviewer identity unavailable; the attempt stays held as ambiguous: {error:#}"
        ),
    }
    crate::reviewer_completion::wait(&mut child)
}

/// After a watch launch's reviewer ended: record a content-filter refusal
/// its own headless `log` ends with. Outside a watch launch nothing is read
/// or written; a failed write is reported and changes nothing else.
// trace:BUG-3078 | ai:claude
pub(crate) fn note_filter_refusal(vendor: &str, log: &Path) {
    let Some((root, identity, key, head)) = LAUNCH.with(|l| l.borrow().clone()) else {
        return;
    };
    if !crate::vendors::usage_limit::refused_by_filter(vendor, log) {
        return;
    }
    let recorded = Store::open(&root, &identity)
        .and_then(|store| refusal::record(&store.dir, &key, &head, vendor));
    if let Err(error) = recorded {
        eprintln!("{key}: could not record the content-filter refusal of this head: {error:#}");
    }
}

// trace:TASK-3808 | ai:codex
fn read_review_project_config(root: &Path) -> Result<toml::Table> {
    let path = root.join(".aida/config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub(crate) fn resolve_max_rounds(root: &Path) -> Result<usize> {
    let config = read_review_project_config(root)?;
    let Some(review) = config.get("review") else {
        return Ok(DEFAULT_MAX_ROUNDS);
    };
    let review = review.as_table().context("`[review]` must be a table")?;
    let Some(value) = review.get("max_rounds") else {
        return Ok(DEFAULT_MAX_ROUNDS);
    };
    value
        .as_integer()
        .and_then(|max| usize::try_from(max).ok())
        .filter(|&max| max > 0)
        .context("`[review] max_rounds` must be a positive integer")
}

// trace:TASK-3472 | ai:codex
fn resolve_max_concurrent(root: &Path, flag: Option<u8>) -> Result<u8> {
    if let Some(max) = flag {
        anyhow::ensure!((1..=8).contains(&max), "review concurrency must be 1..=8");
        return Ok(max);
    }
    let config = read_review_project_config(root)?;
    let Some(value) = config
        .get("review_watch")
        .and_then(|s| s.get("max_concurrent"))
    else {
        return Ok(2);
    };
    let max = value
        .as_integer()
        .filter(|max| (1..=8).contains(max))
        .context("`[review_watch] max_concurrent` must be an integer in 1..=8")?;
    Ok(max as u8)
}

pub(crate) fn run(args: &ReviewWatchArgs) -> Result<()> {
    crate::forge_calls::set_caller("review-watch"); // trace:BUG-2735 | ai:claude
    run_with_program(args, &std::env::current_dir()?, None).map(|_| ())
}

// The executable seam replaces only the model/CLI process in end-to-end tests;
// discovery, admission, exact-head preflight and receipts remain production code.
// trace:STORY-2492.ac540936 | ai:codex
pub(crate) fn run_with_program(
    args: &ReviewWatchArgs,
    start: &Path,
    program: Option<&Path>,
) -> Result<Vec<Child>> {
    let root = forge::main_root(start)?;
    let repo = forge::Repository::load(&root)?;
    if let Some(control) = &args.control {
        anyhow::ensure!(
            !args.once
                && args.interval == 10
                && args.max_concurrent.is_none()
                && args.vendor.is_none()
                && args.release.is_none()
                && args.launch_reservation.is_none(),
            "review-watch controls cannot be combined with watcher options"
        );
        return pause::run(&Store::open(&root, &repo.identity)?, control).map(|()| Vec::new());
    }
    crate::gate::seat_authority::validate_child_delegation(&root, "reviewer")?;
    if let Some(reservation) = args.launch_reservation.as_deref() {
        let program = program
            .map(Path::to_path_buf)
            .unwrap_or_else(crate::aida_exe_path);
        return child_with_program(&root, &repo, reservation, &program).map(|_| Vec::new());
    }
    let store = Store::open(&root, &repo.identity)?;
    // trace:TASK-1955 | ai:claude (TASK-1-412)
    if let Some(key) = args.release.as_deref() {
        admission::require_released(&root, key)?;
        let (released, holds) = store.release(key)?;
        println!("{key}: released {released} recorded review attempt(s) and {holds} content-filter hold(s); its current head can be reviewed again.");
        return Ok(Vec::new());
    }
    // trace:BUG-3078 | ai:claude
    if let Err(error) = refusal::remove(&store.dir, |_, path| refusal::too_old(path)) {
        eprintln!("review-watch: old content-filter holds not removed: {error:#}");
    }
    // The shared claim is held per pass, not for the watcher's lifetime: a
    // waiting land/ship or a drain makes the watcher give it up at the next
    // pass boundary (never mid-dispatch), and no pass runs without it.
    // trace:STORY-2857 | ai:codex
    // trace:BUG-2703 | ai:claude
    let mut admission = None;
    if let Some(reason) = hold_admission(&root, &mut admission, args.once)? {
        eprintln!("review-watch: waiting for admission: {reason}");
    }
    // Resolve once per watcher, before discovery or admission.
    // trace:TASK-3472 | ai:codex
    let mut resolved = args.clone();
    resolved.max_concurrent = Some(resolve_max_concurrent(&root, args.max_concurrent)?);
    let args = &resolved;
    // trace:TASK-1955 | ai:claude (TASK-1-413)
    // Only under the claim, as before, and once: a watcher that starts
    // yielded sweeps the first time it takes its claim.
    // trace:BUG-2703 | ai:claude
    let mut swept = false;
    sweep_on_first_claim(&root, admission.is_some(), &mut swept);
    let mut children = Vec::<Dispatcher>::new();
    let mut reported_trains = BTreeSet::new();
    loop {
        service::check_controller(&root)?;
        for outcome in reap_dispatchers(&store, &mut children) {
            service::controller_dispatch(&root, outcome.as_deref(), outcome.is_none())?;
        }
        // trace:BUG-2703 | ai:claude
        if let Some(reason) = hold_admission(&root, &mut admission, args.once)? {
            // Yielding stops discovery and launches only. Settlement keeps
            // running, so prior attempts (a claimed superseding review whose
            // processes have exited, a lost dispatcher) become quiescent and
            // the waiting land/ship can get in. trace:BUG-2703 | ai:claude
            settle_while_yielded(&store)?;
            let (counts, errors) = service::admission_pass(reason);
            service::record_pass(&root, &counts, &errors);
            idle_yielding(&root, &store, args.interval, &mut admission)?;
            continue;
        }
        // Synchronization, discovery and every per-change forge read run
        // without the claim; it is retaken only for each dispatch decision.
        // trace:BUG-2765 | ai:claude
        let mut claim = PassClaim::new(&root, &mut admission);
        sweep_on_first_claim(&root, claim.claim.is_some(), &mut swept);
        claim.release("pass setup");
        // trace:STORY-2492 | ai:codex
        if !sync_pass(&root, args.once)? {
            idle_yielding(&root, &store, args.interval, &mut admission)?;
            continue;
        }
        // trace:BUG-3162 | ai:codex
        let _rate = forge::RateScope::enter();
        let changes = match observe_pass_input(&root, "discovery", repo.discover_for_watch(&root)) {
            Ok(changes) => changes,
            // trace:TASK-3888 | ai:codex
            Err(error) if error.is::<forge::WatchThrottle>() => {
                service::record_pass(
                    &root,
                    &service::PassCounts {
                        stopped: Some(error.to_string()),
                        ..Default::default()
                    },
                    &[],
                );
                if args.once {
                    return Err(error);
                }
                idle_yielding(
                    &root,
                    &store,
                    throttle_delay(args.interval, &error),
                    &mut admission,
                )?;
                continue;
            }
            Err(error) if !args.once => {
                eprintln!("review-watch discovery refused: {error:#}");
                // A worker that never gets past discovery still reports it.
                // trace:BUG-2674 | ai:claude
                service::record_pass(
                    &root,
                    &service::PassCounts::default(),
                    &[format!("discovery refused: {error:#}")],
                );
                idle_yielding(&root, &store, args.interval, &mut admission)?;
                continue;
            }
            Err(error) => return Err(error),
        };
        claim.observed = std::time::Instant::now();
        let open: BTreeSet<String> = changes.iter().map(forge::Change::key).collect();
        match store.prune(&open) {
            Ok(_) => {}
            Err(error) if is_busy(&error) => eprintln!("review-watch prune deferred: busy"),
            Err(error) => return Err(error),
        }
        // A change that closed or went draft mid-supersede is no longer
        // discovered; its superseding attempt still has to finish.
        // trace:TASK-1945 | ai:claude
        for (key, token) in store.load()?.superseding() {
            if open.contains(&key) {
                continue;
            }
            match advance(&store, &key, &token) {
                Ok(Some(cause)) => eprintln!("{key}: {cause}"),
                Ok(None) => {}
                Err(error) if is_busy(&error) => eprintln!("{key}: watcher admission is busy"),
                Err(error) if stops_watcher(&error) => return Err(error),
                Err(error) => eprintln!("{key}: refused: {error:#}"),
            }
        }
        // One lazy classification per pass, rather than one /proc scan per PR.
        // trace:BUG-2442 | ai:codex
        let authors = update::AuthorLiveness::default();
        let reviewable = reviewable_changes(changes, &mut reported_trains);
        // trace:BUG-2674 | ai:claude
        let mut pass = service::PassCounts {
            changes: reviewable.len(),
            ..Default::default()
        };
        let mut watched = Watched::default();
        let result = watch_pass(
            &store,
            &mut claim,
            reviewable,
            &mut pass,
            &mut watched,
            |change, claim| {
                // A pass can contain many bounded forge probes. Reap between
                // changes as well as between passes so finished children do not
                // sit as zombies throughout a large discovery batch.
                // trace:BUG-2640 | ai:codex
                for outcome in reap_dispatchers(&store, &mut children) {
                    service::controller_dispatch(&root, outcome.as_deref(), outcome.is_none())?;
                }
                admit_change(
                    &root,
                    &repo,
                    &store,
                    args,
                    &mut children,
                    &authors,
                    change,
                    program,
                    Some(claim),
                    chrono::Utc::now(),
                )
            },
        );
        // Every pass leaves a timestamped report, including one stopped by a
        // whole-watcher failure, so status can tell an idle healthy watcher
        // from one that refuses work or no longer completes passes.
        // trace:BUG-2674 | ai:claude
        if let Err(error) = finish_watch_pass(&root, pass, watched, result) {
            if args.once || !error.is::<forge::WatchThrottle>() {
                return Err(error);
            }
            idle_yielding(
                &root,
                &store,
                throttle_delay(args.interval, &error),
                &mut admission,
            )?;
            continue;
        }
        // Synchronous setup/spawn errors are dispatch failures too: an idle
        // discovery pass must not clear them before a dispatch succeeds.
        // trace:STORY-2691 | ai:codex
        service::controller_pass(&root, None)?;
        if args.once {
            return Ok(children.into_iter().map(|d| d.child).collect());
        }
        // Idle holds the claim as before: it yields within a second of any
        // waiting land, ship or drain. trace:BUG-2765 | ai:claude
        hold_admission(&root, &mut admission, false)?;
        idle_yielding(&root, &store, args.interval, &mut admission)?;
    }
}

const ADMISSION_PURPOSE: &str = "legacy review-watch";

/// Projects whose worker loops a test has asked to stop (test builds only):
/// the loops' controller check fails there, as for a withdrawn controller.
// trace:BUG-2703 | ai:claude
#[cfg(test)]
static TEST_STOPPED_LOOPS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn test_loop_stopped(root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    TEST_STOPPED_LOOPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&root)
}

#[cfg(test)]
pub(crate) fn stop_test_loops(root: &Path) {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    TEST_STOPPED_LOOPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(root);
}

/// Settlement-only reconciliation for a watcher that has yielded admission:
/// no discovery, no forge read, no reservation and no launch. No entry is
/// dropped (this watcher has no list of open changes to judge by); lost
/// dispatchers are reconciled and every superseding attempt is advanced
/// (confirmed gone and cleared, or signalled on its schedule), exactly as a
/// normal pass would.
// trace:BUG-2703 | ai:claude
fn settle_while_yielded(store: &Store) -> Result<()> {
    match store.reconcile() {
        Ok(()) => {}
        Err(error) if is_busy(&error) => eprintln!("review-watch settlement deferred: busy"),
        Err(error) => return Err(error),
    }
    for (key, token) in store.load()?.superseding() {
        match advance(store, &key, &token) {
            Ok(Some(cause)) => eprintln!("{key}: {cause}"),
            Ok(None) => {}
            Err(error) if is_busy(&error) => eprintln!("{key}: watcher admission is busy"),
            Err(error) if stops_watcher(&error) => return Err(error),
            Err(error) => eprintln!("{key}: refused: {error:#}"),
        }
    }
    Ok(())
}

/// Remove leaked probe refs once per watcher, the first time it holds its
/// claim (at startup, or at the first pass after it started yielded).
/// Returns how many were removed.
// trace:BUG-2703 | ai:claude
fn sweep_on_first_claim(root: &Path, held: bool, swept: &mut bool) -> usize {
    if !held || *swept {
        return 0;
    }
    *swept = true;
    let removed = forge::sweep_probe_refs(root);
    if removed > 0 {
        eprintln!("review-watch: removed {removed} leaked probe ref(s)");
    }
    removed
}

/// At a pass boundary: give up the shared claim when a land/ship is waiting
/// or the loops are drained, and otherwise retake it. `Ok(Some(reason))`
/// means this pass must not run. A one-shot watcher refuses instead.
// trace:BUG-2703 | ai:claude
fn hold_admission(
    root: &Path,
    admission: &mut Option<crate::admission_owner::Claim>,
    once: bool,
) -> Result<Option<crate::admission_owner::YieldReason>> {
    if let Some(reason) = crate::admission_owner::yield_reason(root, ADMISSION_PURPOSE) {
        if admission.take().is_some() {
            eprintln!("review-watch: admission yielded: {reason}");
        }
        anyhow::ensure!(!once, "review-watch admission yielded: {reason}");
        return Ok(Some(reason));
    }
    if admission.is_none() {
        match crate::admission_owner::acquire(root, ADMISSION_PURPOSE, true) {
            Ok(claim) => *admission = Some(claim),
            Err(error)
                if !once
                    && error
                        .downcast_ref::<crate::admission_owner::AdmissionBusy>()
                        .is_some() =>
            {
                return Ok(Some(crate::admission_owner::YieldReason::Failure(format!(
                    "{error:#}"
                ))));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// A claim held longer than this within a pass is logged with its phase.
// trace:BUG-2765 | ai:claude
const HOLD_WARN: std::time::Duration = std::time::Duration::from_secs(30);
/// A forge snapshot older than this is re-read, without the claim, before
/// a dispatch decision rests on it.
const SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// The watcher's shared claim within one pass. Forge reads (synchronization,
/// discovery, each change's head re-read, base probe and readiness report)
/// run without it; it is retaken only for a dispatch decision and released
/// after, so a slow forge never keeps a land, ship or train waiting.
// trace:BUG-2765 | ai:claude
struct PassClaim<'a> {
    root: &'a Path,
    claim: &'a mut Option<crate::admission_owner::Claim>,
    since: Option<std::time::Instant>,
    /// When the pass's discovery snapshot was read.
    observed: std::time::Instant,
}

impl<'a> PassClaim<'a> {
    fn new(root: &'a Path, claim: &'a mut Option<crate::admission_owner::Claim>) -> Self {
        let now = std::time::Instant::now();
        let since = claim.is_some().then_some(now);
        Self {
            root,
            claim,
            since,
            observed: now,
        }
    }

    /// Take the claim unless held. `Some(reason)` when admission yielded to a
    /// waiting land, ship or drain: the caller defers, never fails, so a
    /// `--once` pass yields mid-pass instead of erroring.
    // trace:BUG-2765 | ai:claude
    fn acquire(&mut self) -> Result<Option<String>> {
        if self.claim.is_none() {
            if let Some(reason) = hold_admission(self.root, self.claim, false)? {
                return Ok(Some(format!(
                    "admission yielded: {reason}; retrying next pass"
                )));
            }
            self.since = Some(std::time::Instant::now());
        }
        Ok(None)
    }

    /// Give the claim up. A hold longer than [`HOLD_WARN`] is logged naming
    /// `phase`, and returned.
    fn release(&mut self, phase: &str) -> Option<String> {
        let since = self.since.take();
        self.claim.take()?;
        let held = since?.elapsed();
        (held > HOLD_WARN).then(|| {
            let warning = format!(
                "review-watch: admission held {}s during {phase} (warning bound {}s)",
                held.as_secs(),
                HOLD_WARN.as_secs()
            );
            eprintln!("{warning}");
            warning
        })
    }

    /// Take the claim for a decision on `change`. Under it, recheck that the
    /// snapshot is current; a stale one is re-read with the claim released,
    /// then the claim is retaken. `Some(reason)` means decide nothing now.
    fn decide(
        &mut self,
        change: &forge::Change,
        reread: impl FnOnce() -> Result<forge::Change>,
    ) -> Result<Option<String>> {
        let mut reread = Some(reread);
        let mut observed = self.observed;
        loop {
            if let Some(reason) = self.acquire()? {
                return Ok(Some(reason));
            }
            if observed.elapsed() <= SNAPSHOT_TTL {
                return Ok(None);
            }
            let Some(reread) = reread.take() else {
                return Ok(Some("forge snapshot went stale; retrying next pass".into()));
            };
            self.release(&format!("staleness recheck for {}", change.key()));
            match reread() {
                Ok(current) if current.head == change.head && current.base == change.base => {
                    observed = std::time::Instant::now();
                }
                Ok(_) => {
                    return Ok(Some(
                        "change moved during the forge scan; retrying next pass".into(),
                    ))
                }
                Err(error) => {
                    return Ok(Some(format!(
                        "forge re-read refused: {error:#}; retrying next pass"
                    )))
                }
            }
        }
    }
}

/// One pass over the discovered changes. `admit` reads the forge without
/// the claim and takes it through [`PassClaim::decide`]; the claim is given
/// up after every change.
// trace:BUG-2765 | ai:claude
fn watch_pass(
    store: &Store,
    claim: &mut PassClaim<'_>,
    changes: Vec<forge::Change>,
    pass: &mut service::PassCounts,
    watched: &mut Watched,
    mut admit: impl FnMut(forge::Change, &mut PassClaim<'_>) -> Result<Admission>,
) -> Result<()> {
    watch_changes_into(store, changes, watched, |change| {
        let key = change.key();
        let result = admit(change.clone(), claim);
        claim.release(&format!("dispatch decision for {key}"));
        let result = match result {
            Ok(Admission::Admitted) => {
                pass.dispatched += 1;
                Ok(())
            }
            Ok(Admission::Unadmitted(cause)) => {
                pass.unadmitted.push(service::Unadmitted {
                    key,
                    head: change.head.clone(),
                    cause,
                });
                Ok(())
            }
            Ok(Admission::Held { why, retained }) => {
                // trace:BUG-2776 | ai:claude
                if retained {
                    pass.retained.push(service::Unadmitted {
                        key: key.clone(),
                        head: change.head.clone(),
                        cause: why.clone(),
                    });
                }
                pass.skipped
                    .entry("held by exited attempts".into())
                    .or_default()
                    .push(format!("{key}: {why}"));
                Ok(())
            }
            Ok(outcome) => {
                let category = match outcome {
                    Admission::Skipped(category) => category,
                    _ => "skipped",
                };
                pass.skipped
                    .entry(category.to_string())
                    .or_default()
                    .push(key);
                Ok(())
            }
            Err(error) => Err(error),
        };
        forge::check_rate()?;
        observe_dispatch_result(claim.root, result)
    })
}

/// How often an idle watcher settles prior attempts, whatever its discovery
/// interval: well inside the default 180-second bound of a waiting ship.
// trace:BUG-2703 | ai:claude
const SETTLEMENT_CADENCE_SECS: u64 = 5;

// trace:BUG-3162 | ai:codex
fn throttle_delay(interval: u64, error: &anyhow::Error) -> u64 {
    if !service::reporting() {
        eprintln!("review-watch: {error}");
    }
    if forge::check_rate().is_err() {
        60
    } else {
        interval
    }
}

#[cfg(test)]
thread_local! {
    static TEST_IDLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Idle between passes, releasing the shared claim within a second of a
/// waiting land/ship or a drain. No review is launched while idle, and
/// nothing is discovered. Settlement does not wait for the next pass: it
/// runs as soon as the claim is given up and then every
/// [`SETTLEMENT_CADENCE_SECS`], claim or no claim, so with a long
/// `--interval` a review whose processes exit during the sleep becomes
/// quiescent within seconds and a waiting land/ship gets in (review round 4,
/// AC ac6ca3ea).
// trace:BUG-2703 | ai:claude
fn idle_yielding(
    root: &Path,
    store: &Store,
    seconds: u64,
    admission: &mut Option<crate::admission_owner::Claim>,
) -> Result<()> {
    #[cfg(test)]
    if TEST_IDLE.get() {
        anyhow::bail!("idle {seconds}");
    }
    for slice in 1..=seconds {
        service::idle(root, 1)?;
        let mut yielded = false;
        if admission.is_some() {
            if let Some(reason) = crate::admission_owner::yield_reason(root, ADMISSION_PURPOSE) {
                admission.take();
                yielded = true;
                eprintln!("review-watch: admission yielded: {reason}");
            }
        }
        // Not after the last slice: the pass that follows settles anyway.
        if yielded || (slice < seconds && slice % SETTLEMENT_CADENCE_SECS == 0) {
            settle_while_yielded(store)?;
        }
    }
    Ok(())
}

// Count every synchronous dispatch refusal as it occurs, including several
// failures in one pass and a fatal refusal that stops the pass early.
// trace:STORY-2691 | ai:codex
fn observe_dispatch_result(root: &Path, result: Result<()>) -> Result<()> {
    if let Err(error) = &result {
        // Promotion stops the pass without changing the dispatch episode.
        // trace:BUG-2645 | ai:codex
        if !is_busy(error) && !error.is::<service::ImageSuperseded>() && !error.is::<LoopWait>() {
            service::controller_dispatch(root, Some(&format!("{error:#}")), false)?;
        }
    }
    result
}

// Confirm outcomes by reaping our own children; reservations alone are not success.
// trace:STORY-2691 | ai:codex
fn reap_dispatchers(store: &Store, children: &mut Vec<Dispatcher>) -> Vec<Option<String>> {
    let mut outcomes = Vec::new();
    children.retain_mut(|d| match d.child.try_wait() {
        Ok(Some(status)) => {
            // Match the durable receipt by both change and attempt token. A
            // superseded attempt may already be terminal by the time we reap.
            // Unreadable evidence cannot excuse an unexpected child failure.
            let cancelled = store.load().ok().is_some_and(|state| {
                state.entries.get(&d.key).is_some_and(|entry| {
                    entry
                        .attempts
                        .iter()
                        .any(|attempt| attempt.token == d.token && attempt.supersede.is_some())
                })
            });
            if !cancelled {
                outcomes.push(
                    (!status.success()).then(|| format!("{}: dispatcher exited {status}", d.key)),
                );
            }
            if let Err(error) = mark_unclaimed_exit(store, &d.key, &d.token, &status.to_string()) {
                eprintln!("{}: could not record dispatcher exit: {error:#}", d.key);
            }
            false
        }
        _ => true,
    });
    outcomes
}

// Train members were reviewed at their own heads. Exclude the landing PR
// before probes, stale-author updates, reservations or reviewer spawning.
// Keep diagnostics once per change for this watcher, across polling passes.
// trace:BUG-2472 | ai:codex
fn reviewable_changes(
    changes: Vec<forge::Change>,
    reported_trains: &mut BTreeSet<String>,
) -> Vec<forge::Change> {
    changes
        .into_iter()
        .filter(|change| {
            if change
                .head_branch
                .as_deref()
                .is_some_and(|branch| branch.starts_with(crate::pr_train::BRANCH_PREFIX))
            {
                let key = change.key();
                if reported_trains.insert(key.clone()) {
                    eprintln!("{key}: train PR: not reviewed");
                }
                false
            } else {
                true
            }
        })
        .collect()
}

// A transient synchronization refusal skips only this pass. `--once` retains
// its nonzero contract; continuous mode will try again after the interval.
// trace:STORY-b6b1278890774ef993d2ebc327862470-418.ac8cff0f | ai:codex
fn observe_pass_input<T>(root: &Path, label: &str, result: Result<T>) -> Result<T> {
    if let Err(error) = &result {
        if !is_busy(error) && !error.is::<forge::WatchThrottle>() {
            service::controller_pass(root, Some(&format!("{label}: {error:#}")))?;
        }
    }
    result
}

fn sync_pass(root: &Path, once: bool) -> Result<bool> {
    match observe_pass_input(root, "synchronization", admission::sync(root)) {
        Ok(()) => Ok(true),
        Err(error) if once => Err(error),
        Err(error) => {
            eprintln!("review-watch synchronization refused for this pass: {error:#}");
            // trace:BUG-2674 | ai:claude
            service::record_pass(
                root,
                &service::PassCounts::default(),
                &[format!("synchronization refused: {error:#}")],
            );
            Ok(false)
        }
    }
}
#[cfg(test)]
pub(crate) fn fixture_sync_pass(root: &Path, once: bool) -> Result<bool> {
    sync_pass(root, once)
}

/// What one pass's change loop could not settle: every refused change as
/// `KEY: reason`, and how many changes found watcher admission busy.
// trace:BUG-2674 | ai:claude
#[derive(Debug, Default)]
pub(crate) struct Watched {
    pub(crate) refused: Vec<String>,
    pub(crate) busy: usize,
}

// trace:TASK-3157 | ai:codex
fn finish_watch_pass(
    root: &Path,
    mut pass: service::PassCounts,
    watched: Watched,
    result: Result<()>,
) -> Result<()> {
    if let Err(error) = &result {
        if error.is::<service::ImageSuperseded>() {
            return result;
        }
        pass.stopped = Some(format!("{error:#}"));
    }
    pass.busy = watched.busy;
    service::record_pass(root, &pass, &watched.refused);
    result
}

#[cfg(test)]
fn watch_changes(
    store: &Store,
    changes: Vec<forge::Change>,
    watch: impl FnMut(forge::Change) -> Result<()>,
) -> Result<Watched> {
    let mut watched = Watched::default();
    watch_changes_into(store, changes, &mut watched, watch)?;
    Ok(watched)
}

/// Record per-change refusals and continue processing. On a whole-watcher
/// stop, the caller retains all observations made before the error.
// trace:BUG-2471 | ai:codex
// trace:BUG-2674 | ai:claude
// trace:TASK-3157 | ai:codex
fn watch_changes_into(
    store: &Store,
    changes: Vec<forge::Change>,
    watched: &mut Watched,
    mut watch: impl FnMut(forge::Change) -> Result<()>,
) -> Result<()> {
    for change in changes {
        let key = change.key();
        match watch(change.clone()) {
            Ok(()) => {}
            Err(error) if error.is::<forge::WatchThrottle>() => return Err(error),
            Err(error) if is_busy(&error) => {
                watched.busy += 1;
                eprintln!("{key}: watcher admission is busy")
            }
            // Whole-watcher failure (unusable state, controller authority
            // ended or superseded). Name it as a watcher stop: it is not a
            // refusal of this one change. trace:BUG-2674 | ai:claude
            Err(error) if stops_watcher(&error) => {
                return Err(error.context(format!(
                    "review-watch pass stopped while processing {key}; the watcher cannot continue"
                )))
            }
            Err(error) => {
                let reason = format!("refused: {error:#}");
                eprintln!("{key}: {reason}");
                watched.refused.push(format!("{key}: {reason}"));
                // Diagnostic contention or per-change I/O must not stop the pass.
                // Preserve only the whole-state failures tagged by store.load().
                match retry_busy(|| record_skip(store, &change, Some(&reason))) {
                    Ok(()) => {}
                    Err(error) if is_busy(&error) => {
                        eprintln!("{key}: could not record refusal: watcher admission is busy")
                    }
                    Err(error) if stops_watcher(&error) => return Err(error),
                    Err(error) => eprintln!("{key}: could not record refusal: {error:#}"),
                }
            }
        }
    }
    Ok(())
}

/// Only whole-state failure stops the watcher; one change's refusal must not
/// stall every other change.
// trace:BUG-2471 | ai:codex
fn stops_watcher(error: &anyhow::Error) -> bool {
    error.downcast_ref::<GlobalState>().is_some()
}

struct Dispatcher {
    child: Child,
    key: String,
    token: String,
}

/// An observed dispatcher exit before it claimed its receipt (a refused grant,
/// an unusable store, a claim that timed out) can never start a review.
// trace:TASK-1993 | ai:claude
fn mark_unclaimed_exit(store: &Store, key: &str, token: &str, status: &str) -> Result<()> {
    let tail = log_tail(store, &log_name(key, token));
    let cancelled = store.transaction(key, |state| {
        let Some(a) = state
            .entries
            .get_mut(key)
            .and_then(|e| e.attempts.iter_mut().find(|a| a.token == token))
            .filter(|a| a.identity.is_none())
        else {
            return Ok(None);
        };
        // Only the parent observing its Child exit may publish a hub
        // cancellation. Local pre-spawn failure proof needs no hub authority.
        // Background PID/age reconciliation never cancels hub claims.
        // trace:STORY-2492 trace:BUG-2518 | ai:codex
        let pre_spawn_failure = a.unclaimed_before_spawn();
        let can_cancel = pre_spawn_failure && a.admission_hub.is_some();
        let diagnostic = bounded_diagnostic(&format!(
            "dispatcher exited {status} before claiming its launch receipt: {}",
            tail.as_deref().unwrap_or("no log output")
        ));
        match a.phase {
            Phase::Reserved => {
                // A proven pre-claim cancellation never started a review. Keep
                // its inherited budget, just like a dispatcher spawn failure.
                // trace:BUG-2518 | ai:codex
                a.phase = a.unclaimed_exit_phase();
                a.diagnostic = Some(diagnostic);
            }
            Phase::Superseding => {
                a.phase = Phase::Superseded;
                a.diagnostic = Some(diagnostic);
            }
            _ => {}
        }
        Ok(can_cancel.then(|| a.clone()))
    })?;
    if let Some(a) = cancelled {
        admission::require_pinned(&store.root, &a.admission_hub)?;
        admission::transition(&store.root, key, &a.head, token, admission::State::Cancelled,
            format!("owner reaped dispatcher exit {status} before any process-bound claim or worker spawn"))?;
    }
    Ok(())
}

/// The dispatcher for this reservation could not be spawned, so nothing of
/// it runs.
// trace:TASK-1993 | ai:claude
fn mark_spawn_failed(store: &Store, key: &str, token: &str) -> Result<()> {
    store.transaction(key, |state| {
        let a = attempt_mut(state, key, token).context("launch reservation disappeared")?;
        anyhow::ensure!(a.identity.is_none(), "launch reservation already claimed");
        a.phase = match a.phase {
            Phase::Reserved => Phase::Failed,
            // Superseded before the spawn failed: nothing was started.
            // trace:TASK-1945 | ai:claude (TASK-2150)
            Phase::Superseding => Phase::Superseded,
            _ => anyhow::bail!("launch reservation already claimed"),
        };
        Ok(())
    })
}

fn is_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|e| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
    })
}

/// How one change ended in a pass. `Unadmitted` is a head that local state
/// found eligible for review but that the admission hub holds for another
/// node, with no recorded verdict or carried approval yet; it carries the
/// cause. The pass report keeps each such head across passes, so a hold that
/// never resolves is reported by PR.
// trace:BUG-2674 | ai:claude
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    /// Settled for now: reviewed, reserved locally, waiting on capacity, an
    /// author, a gate or a backoff.
    Settled,
    Admitted,
    Unadmitted(String),
    Skipped(&'static str),
    /// Held by an exited attempt, with why (dirty, live pid N, merge-hold,
    /// lock, backoff, ...); `retained` when a leftover review checkout was
    /// found and kept. trace:BUG-2776 | ai:claude
    Held {
        why: String,
        retained: bool,
    },
}

/// The skip reason `probe_unneeded` gives a head the admission hub refused
/// earlier, once neither a recorded verdict nor a carried approval covers it.
// trace:BUG-2674 | ai:claude
const REMOTE_HELD_UNRESOLVED: &str = "head already reserved (RemoteHeld)";
const HUB_HELD_CAUSE: &str =
    "held at the admission hub by another node; no recorded verdict for this head";

/// The admission outcome of a `probe_unneeded` skip: an unresolved remote
/// hold is unadmitted work, not a settled head.
// trace:BUG-2674 | ai:claude
fn skipped_admission(store: &Store, reason: &str) -> Admission {
    if reason == REMOTE_HELD_UNRESOLVED {
        Admission::Unadmitted(HUB_HELD_CAUSE.into())
    } else if reason == store.round_cap_reason() {
        Admission::Skipped("capped")
    } else {
        Admission::Settled
    }
}

// The pass loop uses `admit_change`; tests drive one change through this.
// trace:TASK-1993 | ai:claude
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn watch_change(
    root: &Path,
    repo: &forge::Repository,
    store: &Store,
    args: &ReviewWatchArgs,
    children: &mut Vec<Dispatcher>,
    authors: &update::AuthorLiveness,
    change: forge::Change,
    program: Option<&Path>,
) -> Result<()> {
    admit_change(
        root,
        repo,
        store,
        args,
        children,
        authors,
        change,
        program,
        None,
        chrono::Utc::now(),
    )
    .map(|_| ())
}

/// Marks the stale-head notice at `head` sent and saves its ID, in one
/// transaction.
// trace:BUG-2986 | ai:claude
fn mark_notice_sent(store: &Store, key: &str, head: &str, id: &str) -> Result<()> {
    store.transaction(key, |state| {
        let entry = state.entries.get_mut(key);
        let entry = entry.context("notification receipt disappeared")?;
        let pending = entry.notices.get_mut(head);
        let pending = pending.context("notification receipt disappeared")?;
        anyhow::ensure!(pending.message.id == id, "notification receipt changed");
        pending.sent = true;
        entry.sent_ids.insert(id.to_owned());
        Ok(())
    })
}

/// What the newest relevant CI run at a reviewed head says.
// trace:BUG-2766 | ai:claude
#[derive(Debug, PartialEq)]
enum HeadCi {
    FastSettled,
    FastPending,
    Full { pending: bool },
}

// trace:TASK-3877 | ai:codex
// trace:BUG-2766 | ai:claude
fn reviewed_fast_settled(
    root: &Path,
    repo: &forge::Repository,
    change: &forge::Change,
) -> Result<HeadCi> {
    use crate::forge::tier_runs::{list, outcome};
    let slug = repo.github_slug().context("GitHub repository is unknown")?;
    let (_, project) = slug.split_once('/').context("GitHub project is unknown")?;
    let mut api =
        |path: &str| crate::forge::landing_ci_api(root, repo, &format!("repos/{project}/{path}"));
    let path = format!(
        "actions/workflows/ci.yml/runs?event=pull_request&head_sha={}",
        change.head
    );
    let mut owned = std::collections::BTreeMap::new();
    for run in list(&path, "workflow_runs", &mut api)? {
        anyhow::ensure!(
            run["head_sha"] == change.head && run["event"] == "pull_request",
            "unexpected CI run"
        );
        let owners = run["pull_requests"]
            .as_array()
            .context("missing CI owners")?;
        let [owner] = owners.as_slice() else {
            return Ok(HeadCi::FastPending);
        };
        if owner["number"] == change.id && owner["base"]["ref"] == change.base {
            let number = run["run_number"]
                .as_u64()
                .context("missing CI run number")?;
            anyhow::ensure!(
                owned.insert(number, run).is_none(),
                "duplicate CI run number"
            );
        }
    }
    for run in owned.into_values().rev() {
        let pending = crate::forge::tier_runs::bucket(outcome(&run)?) == "pending";
        let id = run["id"].as_u64().context("missing CI run ID")?;
        let attempt = run["run_attempt"].as_u64().context("missing CI attempt")?;
        let path = format!("actions/runs/{id}/attempts/{attempt}/jobs");
        let jobs = list(&path, "jobs", &mut api)?;
        let named = |name: &str| jobs.iter().any(|job| job["name"] == name);
        // A label event that leaves the tier alone reruns nothing; its
        // skipping rows say nothing about FAST at this head.
        if jobs.iter().any(|job| {
            job["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("label event"))
        }) {
            continue;
        }
        // A cancelled FULL run is left to request_full_ci_with to re-apply.
        if named("ci-tier: full") && run["conclusion"] != "cancelled" {
            return Ok(HeadCi::Full { pending });
        }
        if pending {
            return Ok(HeadCi::FastPending);
        }
        if named("ci-tier: fast") {
            return Ok(HeadCi::FastSettled);
        }
    }
    Ok(HeadCi::FastPending)
}

/// The newest attested, open spec-keyed approval at each reviewed head.
/// `aida review record <SPEC>` without `--pr` writes only the spec key; the
/// exact head SHA identifies the PR it approved. Unattested approvals are
/// kept so the pass reports them instead of omitting the PR.
// trace:BUG-2764 | ai:claude
// trace:BUG-2766 | ai:claude
fn spec_approvals_by_head(root: &Path, keys: Vec<String>) -> BTreeMap<String, String> {
    use crate::gate::review_verdict::read_recorded_verdict;
    let mut by_head = BTreeMap::new();
    for key in keys {
        if crate::gate::ledger::ChangeKey::parse(&key).is_some() {
            continue;
        }
        #[cfg(test)]
        BUG3106_READ.with(|read| read.borrow_mut().push(key.clone()));
        let Some(v) = read_recorded_verdict(root, &key) else {
            continue;
        };
        if let Some(head) = v.reviewed_sha.as_deref() {
            if v.kind.approves() && !v.is_closed() {
                let at = recorded_time(&v);
                // trace:BUG-2766 | ai:codex
                let rank = (v.attestation.as_ref().is_some_and(|a| a.sha == head), at);
                let slot = by_head
                    .entry(head.to_string())
                    .or_insert((key.clone(), rank));
                if rank > slot.1 {
                    *slot = (key, rank);
                }
            }
        }
    }
    by_head
        .into_iter()
        .map(|(head, (key, _))| (head, key))
        .collect()
}

/// The `verdict_keys` whose files hold one of `heads`; all, said on `err`, on a refusal.
// trace:BUG-3106 | ai:claude
pub(crate) fn approval_keys(root: &Path, heads: &[&str], err: &mut dyn Write) -> Vec<String> {
    let keys = crate::gate::review_verdict::verdict_keys(root);
    #[cfg(test)]
    if BUG3106_FULL.get() {
        return keys;
    }
    crate::gate::ledger::project::head_keys(root, heads, &keys).unwrap_or_else(|why| {
        let _ = writeln!(err, "full spec read: {why}");
        keys
    })
}

#[cfg(test)]
thread_local! {
    /// The spec keys a pass read, in order.
    // trace:BUG-3106 | ai:claude
    static BUG3106_READ: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Set: the pass reads every spec, as the full read.
    static BUG3106_FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// trace:BUG-2766 | ai:claude
fn recorded_time(
    v: &crate::gate::review_verdict::RecordedVerdict,
) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(v.recorded_at.as_deref()?).ok()
}

/// The promotion pass. Writes one line per approved PR it considered to
/// `out` (promoted, or skipped with its reason) and every failure, per-PR or
/// pass-level, to `err` before returning an error: schedule.log keeps only
/// stderr, and agent output mode prints the final error on stdout.
// trace:BUG-2764 | ai:claude
pub(crate) fn promote_approved_heads(
    root: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let (lines, failures) = match promotion_pass(root, err) {
        Ok(pass) => pass,
        Err(error) => {
            let _ = writeln!(err, "promotion pass failed: {error:#}");
            return Err(error);
        }
    };
    // A closed stdout must not hide the failures below.
    for line in &lines {
        let _ = writeln!(out, "{line}");
    }
    for failure in &failures {
        let _ = writeln!(err, "{failure}");
    }
    anyhow::ensure!(
        failures.is_empty(),
        "{} approved PR(s) could not be promoted",
        failures.len()
    );
    Ok(())
}

/// Both recorders persist the PR and attested SHA in the verdict; a consumed
/// intent is remembered while GitHub registers the FULL run. Returns the
/// per-PR outcome lines and the per-PR failures.
// trace:BUG-2729 | ai:codex
// trace:BUG-2764 | ai:claude
// trace:BUG-3107 | ai:codex
// trace:BUG-3106 | ai:claude
fn promotion_pass(root: &Path, err: &mut dyn Write) -> Result<(Vec<String>, Vec<String>)> {
    use crate::full_tier::{active_full_ci, bounded, promotion_api, request_full_ci_with};
    use crate::gate::review_verdict::read_recorded_verdict;
    let runtime = Directory::shared(&root.join(".aida")).context("open .aida")?;
    let receipts = Directory::open(&runtime.path().join("full-ci-requests"))
        .context("open .aida/full-ci-requests")?;
    let _pass = match receipts.lock("promotion.lock") {
        Ok(lock) => lock,
        // Two passes that meet are ordinary, not a failed job.
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::WouldBlock) =>
        {
            let line = "pass skipped (another promotion pass is running; retried next tick)";
            return Ok((vec![line.into()], Vec::new()));
        }
        Err(e) => return Err(e.context("lock the promotion pass")),
    };
    let repo = forge::Repository::load(root).context("load the forge repository")?;
    // trace:BUG-2766 | ai:codex
    let (changes, cut) = repo
        .discover_with(root, |change, row| {
            let train = change
                .head_branch
                .as_deref()
                .is_some_and(|b| b.starts_with("train/"))
                || row["title"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("[train]"));
            Ok((change, train))
        })
        .context("discover open pull requests")?;
    anyhow::ensure!(!cut, "forge discovery ran out of time");
    let considered = changes.iter().filter(|(c, train)| !c.gitlab && !train);
    let heads: Vec<&str> = considered.map(|(c, _)| c.head.as_str()).collect();
    let spec_approvals = std::cell::OnceCell::new();
    let active = std::cell::OnceCell::new();
    let mut ready = Vec::new();
    let mut blocked = None;
    // Keep the receipt locks and output order until all candidates have been read.
    let mut preflight = |change: &forge::Change, index: usize| -> Result<Option<String>> {
        let pr = change.id;
        let key = change.key();
        let receipt = format!("{key}.full-ci");
        // A busy individual receipt only skips this PR.
        let _lock = match receipts.lock(&format!("{receipt}.lock")) {
            Ok(lock) => lock,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::WouldBlock) =>
            {
                return Ok(Some(format!(
                    "{key}: skipped (busy: {receipt}.lock is held; retried next tick)"
                )));
            }
            Err(e) => return Err(e),
        };
        let own = read_recorded_verdict(root, &key);
        let spec = spec_approvals
            .get_or_init(|| spec_approvals_by_head(root, approval_keys(root, &heads, err)))
            .get(&change.head)
            .and_then(|spec: &String| Some((read_recorded_verdict(root, spec)?, spec.clone())));
        // A PR's own approval for its current head wins. A refusal there
        // wins too, unless a spec-keyed approval at exactly this head was
        // recorded after it (an advisor override). Without an own verdict at
        // the head, a spec-keyed approval at the head counts.
        let (v, source) = match (own, spec) {
            (Some(o), spec) if o.reviewed_sha.as_deref() == Some(change.head.as_str()) => {
                match spec {
                    Some(s)
                        if !o.kind.approves()
                            && recorded_time(&s.0).is_some_and(|t| {
                                recorded_time(&o).is_some_and(|own_t| t > own_t)
                            }) =>
                    {
                        s
                    }
                    _ => (o, key.clone()),
                }
            }
            (_, Some(s)) => s,
            (Some(o), None) => (o, key.clone()),
            (None, None) => return Ok(None),
        };
        let Some(head) = v.reviewed_sha.clone() else {
            return Ok(None);
        };
        let head = head.as_str();
        if !v.kind.approves() || v.is_closed() {
            return Ok(None);
        }
        let short = head.get(..12).unwrap_or(head);
        let suffix = format!("[{source} @ {short}]");
        let skipped = |reason: &str| Ok(Some(format!("{key}: skipped ({reason}) {suffix}")));
        if v.attestation.as_ref().is_none_or(|a| a.sha != head) {
            return skipped("approval carries no recorder attestation for its head");
        }
        // Legacy SHA-only receipts lack base evidence and are retried once.
        let identity = format!("{head}\n{}", change.base);
        if receipts.read(&receipt)?.as_deref() == Some(identity.as_bytes()) {
            return skipped("ci:full already requested for this head");
        }
        // Discovery can precede publication of a verdict for a newer head.
        // Consuming that verdict against the old snapshot loses its request.
        let current = repo.change(root, pr)?;
        if current.head != change.head || current.base != change.base {
            return skipped("head or base moved since discovery; retried next tick");
        }
        if head != change.head {
            receipts.write(&receipt, identity.as_bytes())?;
            return skipped("approval is for a superseded head; discarded");
        }
        match reviewed_fast_settled(root, &repo, change)? {
            HeadCi::FastSettled => {}
            HeadCi::FastPending => return skipped("FAST CI at this head has not finished"),
            HeadCi::Full { pending: true } => {
                return skipped("ci:full already applied: FULL run at this head is in progress")
            }
            HeadCi::Full { pending: false } => {
                return skipped("ci:full already applied: FULL run at this head has finished")
            }
        }
        let slug = repo.github_slug().context("GitHub repository is unknown")?;
        let read = |path: &str| promotion_api(root, &slug, path);
        let mut api = |path: &str| read(path)?.context("missing GitHub resource");
        match active.get_or_init(|| active_full_ci(&changes, &mut api)) {
            Ok(Some(other)) => return skipped(&format!("full CI already running for PR-{other}")),
            Err(e) => {
                return skipped(blocked.insert(format!("cannot read active full CI runs: {e:#}")))
            }
            Ok(None) => {}
        }
        let absent = "no merge commit for this head yet or a conflict";
        let parent = (|| -> Result<Option<String>> {
            let Some(bytes) = read(&format!("commits/pull/{pr}/merge"))? else {
                return Ok(Some(absent.into()));
            };
            let merge: serde_json::Value = serde_json::from_slice(&bytes)?;
            let sha = |v: &serde_json::Value| -> Result<String> {
                let sha = v["sha"].as_str().context("missing SHA")?;
                anyhow::ensure!(valid_sha(sha), "invalid SHA");
                Ok(sha.into())
            };
            let base = sha(&merge["parents"][0])?;
            if sha(&merge["parents"][1])? != head {
                return Ok(Some(absent.into()));
            }
            let branch = &change.base;
            let path = format!("commits/{}", crate::pr_emergency_land::encode(branch));
            let tip = sha(&serde_json::from_slice(&api(&path)?)?)?;
            let (old, current) = (&base[..12], &tip[..12]);
            Ok((base != tip)
                .then(|| format!("merge commit is on old {branch} {old}, {branch} is {current}")))
        })();
        match parent {
            Ok(Some(reason)) => return skipped(&reason),
            Err(e) => {
                return skipped(blocked.insert(format!("cannot read merge commit parent: {e:#}")))
            }
            Ok(None) => {}
        }
        ready.push((index, change.clone(), suffix, identity, _lock));
        Ok(Some(String::new()))
    };
    let (mut lines, mut failures) = (Vec::new(), Vec::new());
    for (change, train) in &changes {
        if change.gitlab || *train {
            continue;
        }
        match preflight(change, lines.len()) {
            Ok(line) => lines.extend(line),
            Err(error) => failures.push(format!("{}: failed: {error:#}", change.key())),
        }
    }
    if !failures.is_empty() {
        blocked = Some("promotion pass stopped by an unreadable PR".into());
    }
    if !ready.is_empty() && blocked.is_none() {
        for (change, _) in &changes {
            let receipt = format!("{}.full-ci", change.key());
            let identity = format!("{}\n{}", change.head, change.base);
            if receipts.read(&receipt)?.as_deref() != Some(identity.as_bytes()) {
                continue;
            }
            let file = receipts.file(&receipt, false)?;
            // A young request holds the place, whatever is listed: an older
            // run at this head cannot be told from the one just asked for.
            if file.metadata()?.modified()?.elapsed()?.as_secs() < 300 {
                blocked = Some(format!("full CI already running for {}", change.key()));
                break;
            }
        }
    }
    for (index, change, suffix, identity, _lock) in ready {
        let (pr, key, head) = (change.id, change.key(), &change.head);
        let skipped = |reason: &str| format!("{key}: skipped ({reason}) {suffix}");
        if let Some(reason) = &blocked {
            lines[index] = skipped(reason);
            continue;
        }
        let edited = request_full_ci_with(root, pr, bounded, |root, cli, args| {
            let current = repo.change(root, pr).map_err(|e| e.to_string())?;
            if current.head != *head || current.base != change.base {
                return Err(format!("{key} moved from reviewed head {head}"));
            }
            bounded(root, cli, args)
        });
        lines[index] = match edited {
            Ok(false) => skipped("label left unchanged: a FULL run exists or a check is running"),
            Ok(true) => {
                blocked = Some(format!("full CI already running for {key}"));
                let current = repo.change(root, pr)?;
                if current.head == *head && current.base == change.base {
                    receipts.write(&format!("{key}.full-ci"), identity.as_bytes())?;
                }
                format!("{key}: promoted (ci:full requested) {suffix}")
            }
            Err(error) => {
                let reason =
                    format!("full CI request outcome unknown for {key}; place held: {error}");
                failures.push(reason.clone());
                blocked = Some(reason.clone());
                skipped(&reason)
            }
        };
    }
    Ok((lines, failures))
}

/// Runs a promotion pass, capturing (result, stdout lines, stderr text).
#[cfg(test)]
fn promote_captured(root: &Path) -> (Result<()>, Vec<String>, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = promote_approved_heads(root, &mut out, &mut err);
    let out = String::from_utf8(out).unwrap();
    let lines = out.lines().map(str::to_owned).collect();
    (result, lines, String::from_utf8(err).unwrap())
}

#[cfg(test)]
pub(crate) fn test_apply_recorded_full_ci(root: &Path, pr: u64, head: &str, record: impl FnOnce()) {
    install_full_ci_stub(root, pr, head);
    let write = |name, value: &str| std::fs::write(root.join(name), value).unwrap();
    write("state", "absent");
    record();
    assert!(!root.join("edits").exists());
    let replacement = "a".repeat(40);
    write("old", &replacement);
    for state in [
        "stale",
        "absent",
        "queued",
        "newer",
        "in_progress",
        "foreign",
        "retargeted",
        "missing",
        "moved",
        "done",
        "again",
    ] {
        let completed = matches!(state, "done" | "again");
        write("state", if completed { "completed" } else { state });
        write("current", head);
        let result = promote_captured(root).0;
        assert_eq!(
            result.is_err(),
            matches!(state, "missing" | "moved"),
            "{state}: {result:?}"
        );
        assert_eq!(root.join("edits").exists(), completed);
    }
    let edits = std::fs::read_to_string(root.join("edits")).unwrap();
    let expected = format!("pr edit {pr} -R o/r --add-label ci:full");
    assert_eq!(edits.trim(), expected);
    write("base", "release");
    promote_captured(root).0.unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("edits")).unwrap(),
        format!("{expected}\n{expected}\n")
    );
}

/// AC2: an approval recorded under a spec key (`aida review record <SPEC>`
/// without `--pr`) is promoted in both orders: recorded after FAST settled
/// (the next tick adds ci:full) and recorded while FAST runs (no edit, then
/// the first tick after FAST completes adds it). AC3: each tick reports one
/// line naming the PR and its outcome.
// trace:BUG-2764 | ai:claude
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug2764_spec_keyed_approval_promotes_in_both_orders() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for approve_first in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let path = format!("{}:/usr/bin:/bin", root.display());
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("HOME", Some(home.to_str().unwrap())),
            ("AIDA_HOME", Some(home.to_str().unwrap())),
            ("AIDA_PROJECT_ROOT", Some(root.to_str().unwrap())),
            ("AIDA_DRIVE_ROOT", Some(root.to_str().unwrap())),
            ("PATH", Some(path.as_str())),
        ]);
        let head = crate::test_git::commit_fixture(&root);
        install_full_ci_stub(&root, 61, &head);
        let write = |name: &str, value: &str| std::fs::write(root.join(name), value).unwrap();
        write("current", &head);
        let approve = || {
            let dir = root.join(".aida/review-verdicts");
            std::fs::create_dir_all(&dir).unwrap();
            let body = serde_json::json!({"verdict":"approved","reviewed_sha":head,
                "summary":"approved by hand","recorder_attestation":{"sha":head}});
            std::fs::write(dir.join("BUG-1.json"), body.to_string()).unwrap();
        };
        let tick = || {
            let (result, lines, _) = promote_captured(&root);
            result.unwrap();
            assert_eq!(lines.len(), 1, "{lines:?}");
            lines[0].clone()
        };
        let edits = || std::fs::read_to_string(root.join("edits")).unwrap_or_default();
        if approve_first {
            write("state", "in_progress");
            approve();
            let line = tick();
            assert!(line.starts_with("PR-61: skipped (FAST CI"), "{line}");
            assert!(line.contains("[BUG-1 @"), "{line}");
            assert_eq!(edits(), "");
            write("state", "completed");
        } else {
            write("state", "completed");
            // No approval yet: nothing considered, nothing edited.
            let (result, lines, _) = promote_captured(&root);
            result.unwrap();
            assert!(lines.is_empty(), "{lines:?}");
            approve();
        }
        let line = tick();
        assert!(line.starts_with("PR-61: promoted"), "{line}");
        assert_eq!(edits().trim(), "pr edit 61 -R o/r --add-label ci:full");
        // The receipt stops a second request for the same head.
        let line = tick();
        assert!(line.contains("already requested"), "{line}");
        assert_eq!(edits().lines().count(), 1);
    }
}

/// AC3 failure path: a PR whose promotion fails is reported on stderr while
/// the other PR's line still reaches stdout, and the pass fails; a failed
/// discovery leaves its reason on stderr too.
// trace:BUG-2764 | ai:claude
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug2764_promotion_failures_reach_stderr() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("HOME", Some(home.to_str().unwrap())),
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("AIDA_PROJECT_ROOT", Some(root.to_str().unwrap())),
        ("AIDA_DRIVE_ROOT", Some(root.to_str().unwrap())),
        ("PATH", Some(path.as_str())),
    ]);
    let head = crate::test_git::commit_fixture(&root);
    forge::git(
        &root,
        &["remote", "add", "origin", "git@github.com:o/r.git"],
    )
    .unwrap();
    let change = |pr: u64| {
        serde_json::json!({"state":"OPEN","isDraft":false,"number":pr,"headRefOid":head,
            "baseRefName":"main","author":{"login":"alice"}})
    };
    let script = format!(
        "#!/bin/sh\n[ -f fail-list ] && exit 1\ncase \"$*\" in\n  *\"pr list\"*) echo '[{},{}]';;\n  *) exit 1;;\nesac\n",
        change(71),
        change(72)
    );
    crate::test_exec::write_executable(&root.join("gh"), script);
    let dir = root.join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let verdict = |name: &str, attested: bool| {
        let mut body = serde_json::json!({"verdict":"approved","reviewed_sha":head,"summary":"ok"});
        if attested {
            body["recorder_attestation"] = serde_json::json!({"sha": head});
        }
        std::fs::write(dir.join(name), body.to_string()).unwrap();
    };
    // PR-71 is skipped before any forge call; PR-72's `pr view` fails.
    verdict("PR-71.json", false);
    verdict("PR-72.json", true);
    let (result, lines, err) = promote_captured(&root);
    assert!(result.is_err(), "{lines:?}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("PR-71: skipped (approval carries no recorder"),
        "{lines:?}"
    );
    assert!(err.starts_with("PR-72: failed: "), "{err}");
    assert!(err.contains("forge discovery failed"), "{err}");
    // A pass-level failure (discovery) also leaves its reason on stderr.
    std::fs::write(root.join("fail-list"), "").unwrap();
    let (result, lines, err) = promote_captured(&root);
    assert!(result.is_err() && lines.is_empty(), "{lines:?}");
    assert!(
        err.starts_with("promotion pass failed: discover open pull requests: "),
        "{err}"
    );
}

/// A git project under `tmp` with gh resolved from its root; returns the
/// root, its head commit and the env guard.
// trace:BUG-2766 | ai:claude
#[cfg(test)]
fn promotion_fixture(tmp: &Path) -> (PathBuf, String, crate::test_env::EnvVarsGuard) {
    let root = tmp.join("project");
    let home = tmp.join("home");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let path = format!("{}:/usr/bin:/bin", root.display());
    let guard = crate::test_env::EnvVarsGuard::apply(&[
        ("HOME", Some(home.to_str().unwrap())),
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("AIDA_PROJECT_ROOT", Some(root.to_str().unwrap())),
        ("AIDA_DRIVE_ROOT", Some(root.to_str().unwrap())),
        ("PATH", Some(path.as_str())),
    ]);
    let head = crate::test_git::commit_fixture(&root);
    (root, head, guard)
}

#[cfg(test)]
fn write_verdict(root: &Path, key: &str, body: serde_json::Value) {
    let dir = root.join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{key}.json")), body.to_string()).unwrap();
}

/// AC1: an advisor override (a spec-keyed approval at the head, recorded
/// after the PR's own request-changes there) is promoted; an approval older
/// than the refusal is not.
// trace:BUG-2766 | ai:claude
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug2766_override_approval_after_refusal_promotes() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for override_newer in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let (root, head, _env) = promotion_fixture(tmp.path());
        install_full_ci_stub(&root, 81, &head);
        std::fs::write(root.join("state"), "completed").unwrap();
        std::fs::write(root.join("current"), &head).unwrap();
        let attested = serde_json::json!({"sha": head});
        write_verdict(
            &root,
            "PR-81",
            serde_json::json!({"verdict":"request-changes",
            "reviewed_sha":head,"recorded_at":"2026-11-25T23:00:00Z","recorder_attestation":attested}),
        );
        // A newer unattested sibling must not hide the attested decision.
        write_verdict(
            &root,
            "STORY-2",
            serde_json::json!({"verdict":"approved","reviewed_sha":head,
                "recorded_at":"2026-11-26T00:00:00Z"}),
        );
        let at = if override_newer {
            "2026-11-25T23:10:00Z"
        } else {
            "2026-11-25T22:50:00Z"
        };
        write_verdict(
            &root,
            "STORY-1",
            serde_json::json!({"verdict":"approved",
            "reviewed_sha":head,"recorded_at":at,"recorder_attestation":attested}),
        );
        let (result, lines, err) = promote_captured(&root);
        result.unwrap();
        let edits = std::fs::read_to_string(root.join("edits")).unwrap_or_default();
        if override_newer {
            assert_eq!(lines.len(), 1, "{lines:?} {err}");
            assert!(lines[0].starts_with("PR-81: promoted"), "{lines:?}");
            assert!(lines[0].contains("[STORY-1 @"), "{lines:?}");
            assert_eq!(edits.trim(), "pr edit 81 -R o/r --add-label ci:full");
        } else {
            assert!(lines.is_empty(), "{lines:?}");
            assert_eq!(edits, "");
        }
    }
}

/// AC2: a running label-event run is ignored (FAST is judged from the real
/// fast run, so the PR is promoted), and a FULL run at the head is reported
/// as such instead of "FAST CI at this head has not finished".
// trace:BUG-2766 | ai:claude
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug2766_label_event_runs_and_full_runs() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (root, head, _env) = promotion_fixture(tmp.path());
    install_full_ci_stub(&root, 61, &head);
    std::fs::write(root.join("current"), &head).unwrap();
    write_verdict(
        &root,
        "PR-61",
        serde_json::json!({"verdict":"approved",
        "reviewed_sha":head,"recorder_attestation":{"sha":head}}),
    );
    let tick = |state: &str| {
        std::fs::write(root.join("state"), state).unwrap();
        let (result, lines, err) = promote_captured(&root);
        result.unwrap();
        assert_eq!(lines.len(), 1, "{state}: {lines:?} {err}");
        lines[0].clone()
    };
    let line = tick("full");
    assert!(
        line.starts_with(
            "PR-61: skipped (ci:full already applied: FULL run at this head is in progress)"
        ),
        "{line}"
    );
    assert!(!root.join("edits").exists());
    assert!(tick("full_done").contains("FULL run at this head has finished"));
    assert!(!root.join("edits").exists());
    let line = tick("label");
    assert!(line.starts_with("PR-61: promoted"), "{line}");
}

/// AC3: train PRs are never considered, and a held per-PR receipt lock is
/// reported as "skipped (busy ...)" without failing the pass.
// trace:BUG-2766 | ai:claude
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug2766_train_prs_skipped_and_busy_lock() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (root, head, _env) = promotion_fixture(tmp.path());
    forge::git(
        &root,
        &["remote", "add", "origin", "git@github.com:o/r.git"],
    )
    .unwrap();
    let change = |pr: u64, branch: &str| {
        serde_json::json!({"state":"OPEN","isDraft":false,"number":pr,"headRefOid":head,
            "headRefName":branch,"title":if pr == 93 { "[train] batch" } else { "fix" },"baseRefName":"main","author":{"login":"alice"}})
    };
    // Any forge call past discovery fails, so considering PR-91 would fail.
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n  *\"pr list\"*) echo '[{},{},{}]';;\n  *) exit 1;;\nesac\n",
        change(93, "batch"),
        change(91, "train/p40"),
        change(92, "feat")
    );
    crate::test_exec::write_executable(&root.join("gh"), script);
    write_verdict(
        &root,
        "PR-91",
        serde_json::json!({"verdict":"approved",
        "reviewed_sha":head,"recorder_attestation":{"sha":head}}),
    );
    write_verdict(
        &root,
        "PR-92",
        serde_json::json!({"verdict":"approved","reviewed_sha":head}),
    );
    write_verdict(
        &root,
        "PR-93",
        serde_json::json!({"verdict":"approved","reviewed_sha":head}),
    );
    let (result, lines, err) = promote_captured(&root);
    result.unwrap();
    assert_eq!(lines.len(), 1, "{lines:?} {err}");
    assert!(
        lines[0].starts_with("PR-92: skipped (approval carries no recorder"),
        "{lines:?}"
    );
    let runtime = Directory::shared(&root.join(".aida")).unwrap();
    let receipts = Directory::open(&runtime.path().join("full-ci-requests")).unwrap();
    let _held = receipts.lock("PR-92.full-ci.lock").unwrap();
    let (result, lines, err) = promote_captured(&root);
    result.unwrap();
    assert_eq!(lines.len(), 1, "{lines:?} {err}");
    assert!(lines[0].starts_with("PR-92: skipped (busy: "), "{lines:?}");
    assert_eq!(err, "");
}

// trace:BUG-3107 | ai:codex
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_one_promotion_per_pass() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let lines = bug3107_tick("idle", 1);
    assert!(lines[0].starts_with("PR-61: promoted"), "{lines:?}");
    assert!(
        lines[1].contains("skipped (full CI already running for PR-61)"),
        "{lines:?}"
    );
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_old_main() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let lines = bug3107_tick("old", 0);
    for line in lines {
        assert!(
            line.contains(
                "skipped (merge commit is on old main aaaaaaaaaaaa, main is bbbbbbbbbbbb)"
            ),
            "{line}"
        );
    }
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_slot_released() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for state in ["OPEN", "MERGED", "CLOSED"] {
        let tmp = tempfile::tempdir().unwrap();
        let (root, _env) = bug3107_fixture(tmp.path(), "queued");
        let lines = bug3107_pass(&root, 0);
        assert!(
            lines[0].contains("full CI already running for PR-62"),
            "{lines:?}"
        );
        if state == "OPEN" {
            std::fs::write(root.join("scenario"), "completed").unwrap();
        } else {
            let path = root.join("second");
            let mut pr: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            pr["state"] = state.into();
            std::fs::write(path, pr.to_string()).unwrap();
        }
        let next = bug3107_pass(&root, 1);
        assert!(next[0].starts_with("PR-61: promoted"), "{next:?}");
    }
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_draft_releases_slot() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (root, _env) = bug3107_fixture(tmp.path(), "queued");
    bug3107_pass(&root, 0);
    let path = root.join("second");
    let mut pr: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    pr["isDraft"] = true.into();
    std::fs::write(path, pr.to_string()).unwrap();
    let lines = bug3107_pass(&root, 1);
    assert!(lines[0].starts_with("PR-61: promoted"), "{lines:?}");
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_unreadable_evidence() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (case, reason) in [
        ("runs", "cannot read active full CI runs"),
        ("parent", "cannot read merge commit parent"),
        ("bad-runs", "cannot read active full CI runs"),
        ("bad-parent", "cannot read merge commit parent"),
        ("base-error", "cannot read merge commit parent"),
        ("bad-base", "cannot read merge commit parent"),
        ("bad-owner", "cannot read active full CI runs"),
        ("bad-repo", "cannot read active full CI runs"),
        ("bad-head", "cannot read active full CI runs"),
        ("bad-sha", "cannot read active full CI runs"),
        ("bad-named-sha", "cannot read active full CI runs"),
    ] {
        let lines = bug3107_tick(case, 0);
        for line in lines {
            assert!(line.contains(&format!("skipped ({reason}: ")), "{line}");
            if !case.starts_with("bad-") {
                assert!(line.contains("unavailable"), "{line}");
            }
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
fn bug3107_tick(case: &str, count: usize) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let (root, _env) = bug3107_fixture(tmp.path(), case);
    bug3107_pass(&root, count)
}

#[cfg(test)]
#[cfg(unix)]
fn bug3107_fixture(tmp: &Path, case: &str) -> (PathBuf, crate::test_env::EnvVarsGuard) {
    let (root, head, env) = promotion_fixture(tmp);
    install_full_ci_stub(&root, 61, &head);
    let write = |name: &str, value: &str| std::fs::write(root.join(name), value).unwrap();
    write("state", "completed");
    write("current", &head);
    write("scenario", case);
    let second = "c".repeat(40);
    write(
        "second",
        &serde_json::json!({"state":"OPEN","isDraft":false,"number":62,
        "headRefOid":second,"headRefName":"topic","baseRefName":"main","author":{"login":"alice"}})
        .to_string(),
    );
    for (pr, sha) in [(61, &head), (62, &second)] {
        write_verdict(
            &root,
            &format!("PR-{pr}"),
            serde_json::json!({"verdict":"approved",
            "reviewed_sha":sha,"recorder_attestation":{"sha":sha}}),
        );
    }
    (root, env)
}

#[cfg(test)]
#[cfg(unix)]
fn bug3107_pass(root: &Path, count: usize) -> Vec<String> {
    let (result, lines, err) = promote_captured(root);
    assert!(result.is_ok(), "{err}");
    let edits = std::fs::read_to_string(root.join("edits")).unwrap_or_default();
    assert_eq!(edits.lines().count(), count, "{lines:?} {edits}");
    lines
}

// trace:BUG-3107 | ai:codex
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_run_owners() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for case in ["fork", "multi", "in_progress"] {
        let lines = bug3107_tick(case, 0);
        assert!(
            lines[0].contains("full CI already running for PR-62"),
            "{case} {lines:?}"
        );
    }
    for case in ["other-repo", "multi-closed", "reused"] {
        let lines = bug3107_tick(case, 1);
        assert!(lines[0].starts_with("PR-61: promoted"), "{case} {lines:?}");
    }
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_own_base() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (case, branch) in [
        ("fresh", "integration"),
        ("slash", "release/next"),
        ("stale-base", "integration"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (root, _env) = bug3107_fixture(tmp.path(), case);
        std::fs::write(root.join("base"), branch).unwrap();
        let lines = bug3107_pass(&root, 1);
        if case == "stale-base" {
            assert!(lines[0].contains("skipped (merge commit is on old integration bbbbbbbbbbbb, integration is aaaaaaaaaaaa)"), "{lines:?}");
            assert!(lines[1].starts_with("PR-62: promoted"), "{lines:?}");
        } else {
            assert!(lines[0].starts_with("PR-61: promoted"), "{lines:?}");
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_later_read_failure() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let lines = bug3107_tick("later", 0);
    for line in lines {
        assert!(
            line.contains("cannot read merge commit parent") && line.contains("unavailable"),
            "{line}"
        );
    }
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_conflicting_first() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for case in ["404", "422", "wrong-head"] {
        let lines = bug3107_tick(case, 1);
        assert!(
            lines[0].contains("no merge commit for this head yet or a conflict"),
            "{case} {lines:?}"
        );
        assert!(lines[1].starts_with("PR-62: promoted"), "{case} {lines:?}");
    }
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_ambiguous_edit() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (root, _env) = bug3107_fixture(tmp.path(), "timeout");
    let (result, lines, err) = promote_captured(&root);
    assert!(result.is_err() && err.contains("timed out"), "{err}");
    assert!(
        lines[1].contains("outcome unknown for PR-61; place held"),
        "{lines:?}"
    );
    let edits = std::fs::read_to_string(root.join("edits")).unwrap();
    assert_eq!(edits.lines().count(), 1, "{edits}");
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_delayed_listing() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (root, _env) = bug3107_fixture(tmp.path(), "idle");
    bug3107_pass(&root, 1);
    let receipt = std::fs::File::open(root.join(".aida/full-ci-requests/PR-61.full-ci")).unwrap();
    for (minutes, count) in [(2, 1), (6, 2)] {
        let age = std::time::Duration::from_secs(minutes * 60);
        receipt
            .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now() - age))
            .unwrap();
        let lines = bug3107_pass(&root, count);
        assert!(
            lines[1].contains(if minutes == 2 {
                "full CI already running for PR-61"
            } else {
                "PR-62: promoted"
            }),
            "{lines:?}"
        );
    }
}

// trace:BUG-3107 | ai:claude
#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_young_request_holds_whatever_is_listed() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (root, _env) = bug3107_fixture(tmp.path(), "idle");
    bug3107_pass(&root, 1);
    let receipt = std::fs::File::open(root.join(".aida/full-ci-requests/PR-61.full-ci")).unwrap();
    // A newer full run at PR-61's head is listed and has ended this way.
    for scenario in ["cancelled", "success"] {
        std::fs::write(root.join("scenario"), scenario).unwrap();
        for seconds in [120, 240] {
            let age = std::time::Duration::from_secs(seconds);
            receipt
                .set_times(
                    std::fs::FileTimes::new().set_modified(std::time::SystemTime::now() - age),
                )
                .unwrap();
            let lines = bug3107_pass(&root, 1);
            assert!(
                lines[1].contains("full CI already running for PR-61"),
                "{scenario} {seconds} {lines:?}"
            );
        }
    }
    let age = std::time::Duration::from_secs(301);
    receipt
        .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now() - age))
        .unwrap();
    std::fs::write(root.join("scenario"), "cancelled").unwrap();
    let lines = bug3107_pass(&root, 2);
    assert!(lines[1].contains("PR-62: promoted"), "{lines:?}");
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn bug3107_overlapping_passes() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (root, _env) = bug3107_fixture(tmp.path(), "overlap");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| bug3107_pass(&root, 1));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !root.join("editing").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (result, lines, err) = promote_captured(&root);
        std::fs::write(root.join("resume"), "").unwrap();
        first.join().unwrap();
        assert!(result.is_ok() && err.is_empty(), "{err}");
        assert!(
            lines.len() == 1 && lines[0].contains("another promotion pass is running"),
            "{lines:?}"
        );
    });
}

/// BUG-3106: the approved-heads pass reads only the specs whose files hold
/// the head of an open change, and every approval of the full read stays.
// trace:BUG-3106 | ai:claude
#[cfg(test)]
#[cfg(unix)]
mod bug3106_tests {
    use super::*;
    use crate::gate::ledger::store::PARSED;
    use crate::gate::ledger::{record_verdict_at, ChangeKey};
    use crate::gate::review_verdict::{read_recorded_verdict, verdict_keys, verdict_path};
    use serde_json::json;

    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    /// Record a verdict as `aida review record` does: under a change key,
    /// bound to `spec`; under a spec key without a change, on its own ledger.
    fn record(root: &Path, key: &str, spec: &str, verdict: &str, head: &str, day: &str) {
        let at = format!("2026-{day}T00:00:00Z");
        let body = json!({"verdict":verdict,"reviewed_sha":head,"recorded_at":at,
            "recorder_attestation":{"sha":head}});
        let spec = crate::gate::canon::GateSpec::with_key(spec, None);
        let path = verdict_path(root, key);
        record_verdict_at(&path, body.as_object().unwrap(), Some(&spec)).unwrap();
    }

    /// One store with every odd case. PR-61 (head H) and PR-62 (head C) have
    /// no verdict of their own; PR-62's title names STORY-7, which has none.
    /// At H: BUG-8 only on its spec ledger (no change: a commit names it),
    /// STORY-10 under closed PR-900, STORY-11 in an old file, and STORY-13,
    /// newest, under PR-903 with its index lost: no read lists it, as on
    /// main. At C: STORY-9 under PR-62 with its binding lost, index left.
    /// `old` specs approved at another head on closed changes and in files.
    fn store(tmp: &Path, old: usize) -> (PathBuf, String, crate::test_env::EnvVarsGuard) {
        let (root, env) = bug3107_fixture(tmp, "idle");
        let head = std::fs::read_to_string(root.join("current")).unwrap();
        for pr in ["PR-61", "PR-62"] {
            std::fs::remove_file(root.join(format!(".aida/review-verdicts/{pr}.json"))).unwrap();
        }
        let second = root.join("second");
        let mut pr: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&second).unwrap()).unwrap();
        pr["title"] = "fix (Refs STORY-7)".into();
        std::fs::write(second, pr.to_string()).unwrap();
        let e = "e".repeat(40);
        for n in 0..old {
            let (change, spec) = (format!("PR-{}", 1000 + n), format!("STORY-{}", 100 + n));
            record(&root, &change, &spec, "approved", &e, "01-01");
            write_verdict(&root, &spec, json!({"verdict":"approved","reviewed_sha":e}));
        }
        for (key, spec, sha, day) in [
            ("BUG-8", "BUG-8", head.as_str(), "02-01"),
            ("PR-900", "STORY-10", &head, "02-02"),
            ("PR-903", "STORY-13", &head, "02-04"),
            ("PR-62", "STORY-9", C, "02-01"),
        ] {
            record(&root, key, spec, "approved", sha, day);
        }
        let ledger = root.join(".aida/gate-ledger");
        std::fs::remove_file(ledger.join("by-spec/STORY-13.json")).unwrap();
        std::fs::remove_file(ledger.join("bindings/STORY-9/PR-62")).unwrap();
        let body = json!({"verdict":"approved","reviewed_sha":head,
            "recorded_at":"2026-02-03T00:00:00Z","recorder_attestation":{"sha":head}});
        write_verdict(&root, "STORY-11", body);
        (root, head, env)
    }

    /// The (spec key, head) approvals the pass can use from `keys`.
    fn approving(root: &Path, keys: &[String], heads: &[&str]) -> BTreeSet<(String, String)> {
        let spec_keys = keys.iter().filter(|k| ChangeKey::parse(k).is_none());
        let approval = |key: &String| {
            let v = read_recorded_verdict(root, key)?;
            let head = v
                .reviewed_sha
                .clone()
                .filter(|h| heads.contains(&h.as_str()))?;
            (v.kind.approves() && !v.is_closed()).then(|| (key.clone(), head))
        };
        spec_keys.filter_map(approval).collect()
    }

    fn pairs(head: &str, specs: &[&str]) -> BTreeSet<(String, String)> {
        let at = |spec: &str| if spec == "STORY-9" { C } else { head };
        specs
            .iter()
            .map(|s| (s.to_string(), at(s).to_string()))
            .collect()
    }

    const FOUND: [&str; 4] = ["BUG-8", "STORY-10", "STORY-11", "STORY-9"];

    /// The approvals at the open heads of the map from `keys`.
    fn at_heads(root: &Path, keys: Vec<String>, heads: &[&str]) -> Vec<(String, String)> {
        let map = spec_approvals_by_head(root, keys).into_iter();
        map.filter(|(h, _)| heads.contains(&h.as_str())).collect()
    }

    /// One pass on a tree from `build`, one on a second such tree forced to
    /// the full read: the same approvals, map, result and lines. Gives the
    /// searched keys, the first pass's stderr and its lines.
    fn against_full(
        build: impl Fn(&Path) -> (PathBuf, String, crate::test_env::EnvVarsGuard),
    ) -> (Vec<String>, String, Vec<String>) {
        use std::os::unix::fs::PermissionsExt;
        let mut runs = Vec::new();
        for full in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (root, head, _env) = build(tmp.path());
            let heads = [head.as_str(), C];
            let keys = approval_keys(&root, &heads, &mut Vec::new());
            let all = verdict_keys(&root);
            assert_eq!(
                approving(&root, &keys, &heads),
                approving(&root, &all, &heads)
            );
            assert_eq!(
                at_heads(&root, keys.clone(), &heads),
                at_heads(&root, all, &heads)
            );
            BUG3106_FULL.set(full);
            let (result, lines, err) = promote_captured(&root);
            BUG3106_FULL.set(false);
            for dir in ["gate-ledger", "gate-ledger/by-spec", "review-verdicts"] {
                let dir = root.join(".aida").join(dir);
                let _ = std::fs::set_permissions(dir, PermissionsExt::from_mode(0o755));
            }
            let lines = lines.iter().map(|l| l.replace(&head[..12], "H")).collect();
            runs.push((keys, err, lines, result.is_ok()));
        }
        assert_eq!((&runs[0].2, runs[0].3), (&runs[1].2, runs[1].3), "{runs:?}");
        let (keys, err, lines, _) = runs.swap_remove(0);
        (keys, err, lines)
    }

    /// Each copy of `head` in the files below `dir`, with its first letter
    /// digit written as a JSON escape (`\u0038` ends in the plain `8`).
    fn escape(dir: &Path, head: &str) {
        let at = head.find(|c: char| c.is_ascii_alphabetic()).unwrap();
        let (before, after) = (&head[..at], &head[at + 1..]);
        let escaped = format!("{before}\\u{:04x}{after}", head.as_bytes()[at]);
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                escape(&path, head);
            } else if let Ok(body) = std::fs::read_to_string(&path) {
                std::fs::write(&path, body.replace(head, &escaped)).unwrap();
            }
        }
    }

    /// In place of an old verdict file: a link to a pipe outside, a second
    /// hard link, a file above 1 MiB. The guarded reader refuses each, so the
    /// key is kept; nothing past the guard opens the pipe; no full read.
    #[test]
    fn bug3106_refused_old_files_keep_their_key() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for case in ["link", "hard", "large"] {
            let (keys, err, lines) = against_full(|tmp| {
                let (root, head, env) = store(tmp, 0);
                let e = "e".repeat(40);
                record(&root, "STORY-11", "STORY-11", "approved", &e, "01-01");
                let (old, outside) = (verdict_path(&root, "STORY-11"), tmp.join("outside"));
                let _ = std::fs::remove_file(&old);
                let body = json!({"verdict":"approved","reviewed_sha":e}).to_string();
                match case {
                    "link" => {
                        let path = std::ffi::CString::new(outside.to_str().unwrap()).unwrap();
                        // SAFETY: a NUL-terminated path; mkfifo keeps no pointer.
                        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                        std::os::unix::fs::symlink(&outside, &old).unwrap();
                    }
                    "hard" => {
                        std::fs::write(&outside, body).unwrap();
                        std::fs::hard_link(&outside, &old).unwrap();
                    }
                    _ => std::fs::write(&old, body + &" ".repeat(1 << 20)).unwrap(),
                }
                (root, head, env)
            });
            assert!(keys.contains(&"STORY-11".into()), "{case}: {keys:?}");
            assert!(!err.contains("full spec read"), "{case}: {err}");
            assert!(lines[0].starts_with("PR-61: promoted"), "{case}: {lines:?}");
        }
    }

    /// The reviewer's case: the head written with one escaped digit, in
    /// `reviewed_sha` and the attestation, and nowhere in plain form: in an
    /// old file, a spec ledger, a change ledger. The pass promotes as the
    /// full read does.
    #[test]
    fn bug3106_escaped_heads_are_found() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        // serde_json, the parser of every reader here, takes only the small `u`.
        assert_eq!(serde_json::from_str::<String>(r#""\u0061""#).unwrap(), "a");
        assert!(serde_json::from_str::<String>(r#""\U0061""#).is_err());
        for (place, key) in [("old", "BUG-1"), ("spec", "BUG-8"), ("change", "STORY-10")] {
            let (keys, err, lines) = against_full(|tmp| {
                let (root, env) = bug3107_fixture(tmp, "idle");
                let head = std::fs::read_to_string(root.join("current")).unwrap();
                for pr in ["PR-61", "PR-62"] {
                    let own = format!(".aida/review-verdicts/{pr}.json");
                    std::fs::remove_file(root.join(own)).unwrap();
                }
                match place {
                    "old" => write_verdict(
                        &root,
                        "BUG-1",
                        json!({"verdict":"approved",
                        "reviewed_sha":head,"recorder_attestation":{"sha":head}}),
                    ),
                    "spec" => record(&root, "BUG-8", "BUG-8", "approved", &head, "02-01"),
                    _ => record(&root, "PR-900", "STORY-10", "approved", &head, "02-01"),
                }
                for dir in ["review-verdicts", "gate-ledger"] {
                    escape(&root.join(".aida").join(dir), &head);
                }
                (root, head, env)
            });
            assert!(keys.contains(&key.into()), "{place}: {keys:?}");
            assert!(!err.contains("full spec read"), "{place}: {err}");
            let promoted = "PR-61: promoted (ci:full requested)";
            assert!(lines[0].starts_with(promoted), "{place}: {lines:?} {err}");
        }
    }

    /// A folder that is there and can not be listed, by-spec, the change
    /// ledgers' own or the old verdict files', with no old spec file left:
    /// the full read, said in one line that names the folder.
    fn unlisted(folder: &str) {
        use std::os::unix::fs::PermissionsExt;
        let (keys, err, _) = against_full(|tmp| {
            let (root, head, env) = store(tmp, 0);
            std::fs::remove_file(verdict_path(&root, "STORY-11")).unwrap();
            let dir = root.join(".aida").join(folder);
            std::fs::set_permissions(dir, PermissionsExt::from_mode(0o300)).unwrap();
            (root, head, env)
        });
        let notes: Vec<&str> = err
            .lines()
            .filter(|l| l.contains("full spec read"))
            .collect();
        assert!(
            matches!(notes[..], [n] if n.contains(folder)),
            "{folder}: {err}"
        );
        let changes = keys.iter().all(|k| ChangeKey::parse(k).is_some());
        assert!(changes || !folder.ends_with("by-spec"), "{keys:?}");
    }

    /// Whether this process only started the test in one of its own, or is
    /// root, whom no permission refuses.
    fn isolated_or_root() -> bool {
        // SAFETY: geteuid takes no pointers and has no preconditions.
        crate::test_env::run_path_isolated_test() || unsafe { libc::geteuid() } == 0
    }

    #[test]
    fn bug3106_unlisted_by_spec_folder_reads_every_spec() {
        if !isolated_or_root() {
            unlisted("gate-ledger/by-spec");
        }
    }

    #[test]
    fn bug3106_unlisted_ledgers_folder_reads_every_spec() {
        if !isolated_or_root() {
            unlisted("gate-ledger");
        }
    }

    #[test]
    fn bug3106_unlisted_old_files_folder_reads_every_spec() {
        if !isolated_or_root() {
            unlisted("review-verdicts");
        }
    }

    /// THE MAIN TEST: the new selection keeps every approval of the full
    /// read, the map at the open heads is the same, and a pass prints the
    /// same lines as a pass that reads every spec.
    #[test]
    fn bug3106_every_approval_of_the_full_read_stays() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let mut runs = Vec::new();
        for full in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (root, head, _env) = store(tmp.path(), 0);
            let heads = [head.as_str(), C];
            let mut err = Vec::new();
            let keys = approval_keys(&root, &heads, &mut err);
            let all = verdict_keys(&root);
            let found = approving(&root, &keys, &heads);
            assert_eq!(found, approving(&root, &all, &heads));
            assert_eq!(found, pairs(&head, &FOUND));
            assert!(err.is_empty());
            assert_eq!(at_heads(&root, keys, &heads), at_heads(&root, all, &heads));
            BUG3106_FULL.set(full);
            let (result, lines, err) = promote_captured(&root);
            BUG3106_FULL.set(false);
            assert!(result.is_ok(), "{err}");
            assert!(!err.contains("full spec read: "), "{err}");
            runs.push(lines.join("\n").replace(&head[..12], "H"));
        }
        assert_eq!(runs[0], runs[1]);
        let promoted = "PR-61: promoted (ci:full requested) [STORY-11 @ H]\nPR-62: skipped";
        assert!(runs[0].starts_with(promoted), "{runs:?}");
    }

    /// The same from a linked worktree without a ledger folder of its own:
    /// the shared store is searched.
    #[test]
    fn bug3106_linked_worktree_searches_the_shared_store() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let (root, head, _env) = store(tmp.path(), 0);
        let linked = tmp.path().join("linked");
        let mut git = crate::test_git::git_command();
        git.current_dir(&root)
            .args(["worktree", "add", "-q", "--detach"]);
        assert!(git.arg(&linked).status().unwrap().success());
        assert!(!linked.join(".aida/gate-ledger").exists());
        for name in ["state", "scenario", "second", "current"] {
            std::os::unix::fs::symlink(root.join(name), linked.join(name)).unwrap();
        }
        let heads = [head.as_str(), C];
        let keys = approval_keys(&linked, &heads, &mut Vec::new());
        let found = approving(&linked, &keys, &heads);
        assert_eq!(found, approving(&linked, &verdict_keys(&linked), &heads));
        // The old file lives in the primary checkout only, as on main.
        assert_eq!(found, pairs(&head, &["BUG-8", "STORY-10", "STORY-9"]));
        let (result, lines, err) = promote_captured(&linked);
        assert!(result.is_ok(), "{err}");
        let promoted = "PR-61: promoted (ci:full requested) [STORY-10 @";
        assert!(lines[0].starts_with(promoted), "{lines:?} {err}");
    }

    /// A spec approved at an open head and refused later at that head in
    /// another file is not promoted: the read of the spec is the full one.
    #[test]
    fn bug3106_later_refusal_in_another_file_wins() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let (root, _env) = bug3107_fixture(tmp.path(), "idle");
        let head = std::fs::read_to_string(root.join("current")).unwrap();
        std::fs::remove_file(root.join(".aida/review-verdicts/PR-61.json")).unwrap();
        record(&root, "PR-901", "STORY-12", "approved", &head, "02-01");
        record(
            &root,
            "PR-902",
            "STORY-12",
            "request-changes",
            &head,
            "02-01",
        );
        let heads = [head.as_str(), C];
        let keys = approval_keys(&root, &heads, &mut Vec::new());
        assert!(approving(&root, &keys, &heads).is_empty());
        let (result, lines, err) = promote_captured(&root);
        assert!(result.is_ok(), "{err}");
        assert!(!lines.iter().any(|l| l.starts_with("PR-61")), "{lines:?}");
    }

    /// Many old specs and two open changes: exactly the specs whose files
    /// hold an open head are read, and the ledger files parsed are those that
    /// hold an open head and those the reads of the found specs need. The
    /// strict reader (`ledger/checked.rs`), which reads every change ledger
    /// for a spec whose binding is lost, is not part of that record.
    #[test]
    fn bug3106_only_specs_found_at_open_heads_are_read() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let (root, head, _env) = store(tmp.path(), 12);
        BUG3106_READ.take();
        PARSED.take();
        let keys = approval_keys(&root, &[head.as_str(), C], &mut Vec::new());
        spec_approvals_by_head(&root, keys);
        assert_eq!(BUG3106_READ.take(), FOUND);
        let parsed = ["BUG-8.jsonl", "PR-62.jsonl", "PR-900.jsonl", "PR-903.jsonl"];
        assert_eq!(PARSED.take(), parsed.map(String::from).into());
    }

    /// An unreadable ledger, an unreadable folder and a broken ledger that
    /// holds a head: every spec is read, said in one line.
    #[test]
    fn bug3106_unreadable_sources_read_every_spec() {
        use std::os::unix::fs::PermissionsExt;
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let torn = [("PR-900.jsonl", 0o755), ("by-spec/BUG-8.jsonl", 0o755)];
        for (case, mode) in [("PR-62.jsonl", 0), ("by-spec", 0)].into_iter().chain(torn) {
            let tmp = tempfile::tempdir().unwrap();
            let (root, head, _env) = store(tmp.path(), 0);
            let target = root.join(".aida/gate-ledger").join(case);
            if mode != 0 {
                let mut torn = OpenOptions::new().append(true).open(&target).unwrap();
                writeln!(torn, "{{\"torn\": \"{head}").unwrap();
            }
            let set = |mode| std::fs::set_permissions(&target, PermissionsExt::from_mode(mode));
            set(mode).unwrap();
            if mode == 0 && (std::fs::read(&target).is_ok() || std::fs::read_dir(&target).is_ok()) {
                set(0o755).unwrap();
                eprintln!("SKIP {case}: permissions do not refuse this user");
                continue;
            }
            let mut err = Vec::new();
            let keys = approval_keys(&root, &[head.as_str(), C], &mut err);
            assert_eq!(keys, verdict_keys(&root), "{case}");
            let (_, _, pass_err) = promote_captured(&root);
            set(0o755).unwrap();
            for err in [String::from_utf8(err).unwrap(), pass_err] {
                let note = |l: &&str| l.starts_with("full spec read: ");
                let notes: Vec<&str> = err.lines().filter(note).collect();
                assert!(
                    matches!(notes[..], [n] if n.contains(case)),
                    "{case}: {err}"
                );
            }
        }
    }

    /// THE DOOR: `aida review --promote-approved-heads`, parsed by the
    /// command's own parser, runs one pass that reads only the found specs.
    #[test]
    fn bug3106_door_one_pass_from_the_command() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let (root, _head, _env) = store(tmp.path(), 12);
        let matches = <crate::review_cmd::ReviewArgs as clap::CommandFactory>::command()
            .try_get_matches_from(["review", "--promote-approved-heads"])
            .unwrap();
        assert!(matches.get_flag("promote_approved_heads"));
        BUG3106_READ.take();
        let (result, lines, err) = promote_captured(&root);
        assert!(result.is_ok(), "{err}");
        assert_eq!(BUG3106_READ.take(), FOUND);
        let promoted = "PR-61: promoted (ci:full requested) [STORY-11 @";
        assert!(lines[0].starts_with(promoted), "{lines:?}");
    }
}

#[cfg(test)]
fn install_full_ci_stub(root: &Path, pr: u64, head: &str) {
    use serde_json::json;
    let change = json!({"state":"OPEN","isDraft":false,"number":pr,"headRefOid":head,"headRefName":"first","baseRefName":"main","author":{"login":"alice"}});
    let marker = json!({"name":"ci-tier: fast","head_sha":head,"status":"completed","conclusion":"success","details_url":"https://github.com/o/r/actions/runs/1/job/2"});
    let label = json!({"name":"label event (CI tier unchanged)","head_sha":head,"status":"completed","conclusion":"skipped","details_url":"https://github.com/o/r/actions/runs/2/job/3"});
    let script = format!(
        r#"#!/bin/sh
state=$(cat state)
base=$(cat base 2>/dev/null || echo main)
scenario=$(cat scenario 2>/dev/null)
main={main}
parent=$main
case "$scenario" in old|fresh|slash) parent={old};; esac
owners='[{{"number":62}}]'
repo=7
run_head={second}
case "$scenario" in
  reused) owners='[]'; run_head={old};;
  bad-head) owners='[]'; run_head=;;
  bad-sha) owners='[]'; run_head=bad;;
  bad-named-sha) run_head=bad;;
  fork|other-repo) owners='[]';;
  multi) owners='[{{"number":63}},{{"number":62}}]';;
  multi-closed) owners='[{{"number":63}},{{"number":64}}]';;
  bad-owner) owners='[{{"number":62}},{{"number":"63"}}]';;
  bad-repo) owners='[]'; repo=null;;
esac
if [ "$scenario" = other-repo ]; then repo=8; fi
if [ -f second ] && grep -qE 'MERGED|CLOSED' second; then owners='[]'; fi
case "$*" in
  *"pr list"*) if [ -f second ]; then printf '[%s,%s]\n' "$(echo '{change}' | sed "s|main|$base|")" "$(cat second)"; exit; fi
    if [ "$state" = stale ]; then echo '[{change}]' | sed "s/{head}/$(cat old)/"; else echo '[{change}]' | sed "s|main|$base|"; fi;;
  *"pr view 62"*"headRefOid"*) cat second;;
  *"pr view 62"*statusCheckRollup*) echo '{{"labels":[],"statusCheckRollup":[]}}';;
  *pulls/62) echo '{{"number":62,"draft":false,"state":"open","head":{{"ref":"topic","sha":"{second}","repo":{{"id":7}}}}}}';;
  *commits/integration|*commits/release%2Fnext) echo '{{"sha":"{old}"}}';;
  *commits/release) echo '{{"sha":"'$main'"}}';;
  *commits/main*) case "$scenario" in base-error) echo unavailable >&2; exit 1;; bad-base) echo '{{"sha":null}}'; exit;; esac
    echo '{{"sha":"'$main'"}}';;
  *commits/pull/*/merge*) case "$scenario" in parent) echo unavailable >&2; exit 1;; bad-parent) echo '{{"parents":[]}}'; exit;; esac
    sha={head}; case "$*" in
      *pull/62/*) sha={second}; if [ "$scenario" = later ]; then echo unavailable >&2; exit 1; fi
        if [ "$scenario" != old ]; then parent=$main; fi;;
      *) case "$scenario" in
        404|422) echo "gh: Not Found (HTTP $scenario)" >&2; exit 1;;
        wrong-head) sha={second};; esac;;
    esac
    echo '{{"parents":[{{"sha":"'$parent'"}},{{"sha":"'$sha'"}}]}}';;
  *workflows/ci.yml/runs*status=*) case "$scenario" in runs) echo unavailable >&2; exit 1;; bad-runs) echo '{{}}'; exit;; esac
    case "$scenario:$*" in
      queued:*status=queued*|in_progress:*status=in_progress*|completed:*status=queued*|fork:*status=queued*|reused:*status=queued*|bad-head:*status=queued*|bad-sha:*status=queued*|bad-named-sha:*status=queued*|other-repo:*status=queued*|multi*:*status=queued*|bad-owner:*status=queued*|bad-repo:*status=queued*)
        status=queued; case "$scenario" in in_progress|completed) status=$scenario;; esac
        echo '{{"total_count":1,"workflow_runs":[{{"id":3,"run_attempt":1,"status":"'$status'","event":"pull_request","head_sha":"'$run_head'","head_branch":"topic","head_repository":{{"id":'$repo'}},"pull_requests":'$owners'}}]}}';;
    *) echo '{{"total_count":0,"workflow_runs":[]}}';; esac;;
  *runs/[34]/attempts/1/jobs*) tier=full; if [ "$scenario" = bad-named-sha ]; then tier=fast; fi
    echo '{{"total_count":1,"jobs":[{{"name":"ci-tier: '$tier'"}}]}}';;
  *workflows/ci.yml/runs*head_sha={second}*) echo '{{"total_count":1,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":1,"head_sha":"{second}","event":"pull_request","pull_requests":[{{"number":62,"base":{{"ref":"main"}}}}],"status":"completed","conclusion":"success"}}]}}';;
  *url,state,headRefOid,labels*) echo '{{"url":"https://github.com/o/r/pull/{pr}","state":"OPEN","headRefOid":"{head}","labels":[]}}';;
  *statusCheckRollup*) if [ "$state" = moved ]; then cp old current; fi; case "$state" in completed|newer|label) labels='[]';; *) labels='[{{"name":"ci:full"}}]';; esac; printf '{{"labels":%s,"statusCheckRollup":[]}}' "$labels";;
  *"pr view"*) echo '{change}' | sed "s/{head}/$(cat current)/;s|main|$base|";;
  *runs/1/attempts/1/jobs*) case "$state" in absent) echo '{{"total_count":0,"jobs":[]}}';; full|full_done) echo '{{"total_count":1,"jobs":[{marker}]}}' | sed 's/ci-tier: fast/ci-tier: full/';; *) echo '{{"total_count":1,"jobs":[{marker}]}}';; esac;;
  *runs/2/attempts/1/jobs*) if [ "$state" = label ]; then echo '{{"total_count":1,"jobs":[{label}]}}'; else echo '{{"total_count":0,"jobs":[]}}'; fi;;
  *workflows/ci.yml/runs*) owner={pr}; conclusion=null; extra=; count=1
    case "$state" in foreign) owner=$((owner+1));; retargeted) base=other;; newer|label) status=queued; [ "$state" = label ] && status=in_progress; extra=',{{"id":2,"run_number":2,"run_attempt":1,"head_sha":"{head}","event":"pull_request","pull_requests":[{{"number":{pr},"base":{{"ref":"main"}}}}],"status":"'$status'","conclusion":null}}'; count=2;; esac
    case "$state" in absent|newer|label|foreign|retargeted|completed|moved|full_done) state=completed; conclusion='"success"';; missing) state=completed;; full) state=in_progress;; esac
    if [ "$scenario" = cancelled ] || [ "$scenario" = success ]; then
      extra=',{{"id":4,"run_number":2,"run_attempt":1,"head_sha":"{head}","event":"pull_request","pull_requests":[{{"number":{pr},"base":{{"ref":"main"}}}}],"status":"completed","conclusion":"'$scenario'"}}'; count=2
    fi
    printf '{{"total_count":%s,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":1,"head_sha":"{head}","event":"pull_request","pull_requests":[{{"number":%s,"base":{{"ref":"%s"}}}}],"status":"%s","conclusion":%s}}%s]}}' "$count" "$owner" "$base" "$state" "$conclusion" "$extra";;
  *status\?*) echo '{{"sha":"{head}","total_count":0,"statuses":[]}}';;
  *"pr edit"*) echo "$*" >> edits
    case "$scenario" in
      timeout) echo "timed out after request" >&2; exit 1;;
      overlap) case "$*" in *"pr edit 61"*) touch editing; while [ ! -f resume ]; do sleep 0.02; done;; esac;;
    esac;;
  *) exit 1;;
esac"#,
        main = "b".repeat(40),
        old = "a".repeat(40),
        second = "c".repeat(40),
    );
    crate::test_exec::write_executable(&root.join("gh"), script);
    forge::git(root, &["remote", "add", "origin", "git@github.com:o/r.git"]).unwrap();
}

// trace:TASK-1993 | ai:claude
// trace:BUG-2674 | ai:claude
#[allow(clippy::too_many_arguments)]
fn admit_change(
    root: &Path,
    repo: &forge::Repository,
    store: &Store,
    args: &ReviewWatchArgs,
    children: &mut Vec<Dispatcher>,
    authors: &update::AuthorLiveness,
    mut change: forge::Change,
    program: Option<&Path>,
    claim: Option<&mut PassClaim<'_>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Admission> {
    service::check_controller(root)?;
    service::validate_controller_delegation(root)?;
    let key = change.key();
    // An obsolete head is superseded before anything else, whether or not
    // the new head is stale or overlapping. trace:TASK-1945 | ai:claude
    let superseded = supersede(store, &change, || Ok(repo.change(root, change.id)?.head))?;
    forge::check_rate()?;
    if let Some(reason) = superseded {
        eprintln!("{key}: {reason}");
        return Ok(Admission::Settled);
    }
    // Resolve the same vendor as queue work and pin it in the reservation.
    // This refusal takes no review reservation and consumes no retry budget.
    // trace:STORY-3134 | ai:codex
    let vendor = match &args.vendor {
        Some(vendor) => vendor.clone(),
        // While the resolved vendor is out, a configured fallback reviews,
        // unless it implemented this PR. trace:STORY-3134 | ai:claude
        None => match crate::vendor_outage::review_vendor(
            root,
            crate::session::resolve_enabled_headless_vendor(root)?.as_str(),
            &change.head,
            now,
            &|body| crate::vendor_outage::mail_operator(root, body),
        )? {
            Ok(vendor) => vendor,
            Err(reason) => {
                eprintln!("{key}: {reason}");
                record_skip(store, &change, Some(&reason))?;
                return Ok(Admission::Skipped("vendor outage"));
            }
        },
    };
    if let Err(error) = crate::vendor_outage::refuse_launch_at(root, &vendor, now) {
        let reason = error.to_string();
        eprintln!("{key}: {reason}");
        record_skip(store, &change, Some(&reason))?;
        return Ok(Admission::Skipped("vendor outage"));
    }
    // trace:STORY-2705 | ai:codex
    // trace:BUG-3162 | ai:codex
    let deferred = match (&change.title, &change.head_branch) {
        (Some(title), Some(branch)) if !title.is_empty() && !branch.is_empty() => {
            crate::review_implementer_gate::deferred_with_metadata(root, || {
                Ok((title.clone(), branch.clone()))
            })
        }
        _ => crate::review_implementer_gate::deferred(root, change.id, change.gitlab),
    };
    if let Some(reason) = deferred? {
        eprintln!("{key}: {reason}");
        record_skip(store, &change, Some(&reason))?;
        return Ok(Admission::Settled);
    }
    // trace:STORY-2640 | ai:codex — reserve before the seat can open its PR.
    if let Some(branch) = change.head_branch.as_deref() {
        if crate::lane_fast_gate::blocks_review(root, branch)? {
            let reason = "host fast gate or its single repair round is pending";
            eprintln!("{key}: {reason}");
            // Replace a former live-lane diagnostic after that lease ends.
            // trace:STORY-2705 | ai:codex
            record_skip(store, &change, Some(reason))?;
            return Ok(Admission::Settled);
        }
    }
    // Fast reviews need no branch update. Probe a synthetic merge and route
    // actual textual conflicts before reserving a reviewer or spending a round.
    // trace:STORY-2763 | ai:codex
    let live = ready::Live { root, repo };
    let fast = fast_freshness(root, &change);
    if fast {
        // Preserve the existing active-review and exact-head reservation
        // fences before any rework routing or remote base probe.
        if let Some(reason) = probe_unneeded(store, &change)? {
            eprintln!("{key}: {reason}");
            record_skip(store, &change, Some(&reason))?;
            return report(root, store, &change, &ready::Live { root, repo })
                .map(|_| skipped_admission(store, &reason));
        }
        // A routed head is re-probed: a moved base may have resolved its
        // conflict, which retires the receipt. trace:BUG-2566 | ai:claude
        // trace:BUG-3162 | ai:codex
        forge::check_rate()?;
        if crate::gate::review_freshness::rework_receipt(root, change.id, &change.head)?.is_some() {
            let (id, head) = (change.id, change.head.clone());
            if crate::review_launch::reprobe_rework(
                root,
                id,
                &head,
                &mut change,
                // Path syntax: the same base probe, not a new process decision.
                |c| forge::Repository::probe(repo, root, c).context("base evidence refused"),
                |c| refused_fast_conflict(root, c),
            )? {
                if let Err(error) = report(root, store, &change, &live) {
                    if !error.is::<forge::WatchThrottle>() {
                        eprintln!("{key}: conflict report failed: {error:#}");
                    }
                }
                record_skip(
                    store,
                    &change,
                    Some("textual conflict routed to implementer rework"),
                )?;
                return Ok(Admission::Settled);
            }
        }
        // The shared base probe below supplies the synthetic-merge evidence.
        // A fast change skips the branch update, so a conflict is still
        // routed before any reviewer reservation.
    }
    // A notified stale head whose author is gone gets its branch updated, or
    // is routed to the advisor, instead of waiting forever.
    // trace:BUG-2426 | ai:claude
    // Which heads this covers follows the project's `[review] stale_base`
    // policy (see `stale_follow_up`), fast freshness or not.
    // trace:STORY-2821 | ai:claude
    // Its branch update is a forge write, so the follow-up runs under the
    // claim, given up before the report reads the forge. trace:BUG-2765 | ai:claude
    let claim = std::cell::RefCell::new(claim);
    let follow_up = |change: &forge::Change, probed: bool| -> Result<Option<Admission>> {
        let mut held = claim.borrow_mut();
        let yielded = held.as_deref_mut().map(PassClaim::acquire).transpose()?;
        if let Some(reason) = yielded.flatten() {
            eprintln!("{key}: {reason}");
            return Ok(Some(Admission::Skipped("deferred")));
        }
        let reason = stale_follow_up(
            root,
            store,
            change,
            probed,
            &|c| authors.author_live(root, c),
            &|c| update::forge_update(root, repo, c),
        );
        if let Some(held) = held.as_deref_mut() {
            held.release(&format!("stale follow-up for {key}"));
        }
        let Some(reason) = reason? else {
            return Ok(None);
        };
        record_skip(store, change, Some(&reason))?;
        // trace:BUG-3162 | ai:codex
        forge::check_rate()?;
        eprintln!("{key}: {reason}");
        report(root, store, change, &live).map(|_| Some(Admission::Settled))
    };
    if let Some(admission) = follow_up(&change, false)? {
        return Ok(admission);
    }
    // trace:TASK-1955 | ai:claude (TASK-2064, TASK-1-411)
    if let Some(reason) = probe_unneeded(store, &change)? {
        eprintln!("{key}: {reason}");
        record_skip(store, &change, Some(&reason))?;
        return report(root, store, &change, &live).map(|_| skipped_admission(store, &reason));
    }
    // trace:BUG-3162 | ai:codex
    forge::check_rate()?;
    let base_tip = repo
        .probe(root, &mut change)
        .context("base evidence refused")?;
    // trace:STORY-2763 | ai:claude — a fast head the policy refuses for a
    // textual conflict is routed to implementer rework instead of being
    // notified or having its branch updated.
    if refused_fast_conflict(root, &change)? {
        if let Err(error) = report(root, store, &change, &live) {
            if !error.is::<forge::WatchThrottle>() {
                eprintln!("{key}: conflict report failed: {error:#}");
            }
        }
        crate::review_launch::route_rework(root, change.id, &change.head, &base_tip)?;
        record_skip(
            store,
            &change,
            Some("textual conflict routed to implementer rework"),
        )?;
        return Ok(Admission::Settled);
    }
    if let Some(admission) = follow_up(&change, true)? {
        return Ok(admission);
    }
    crate::gate::seat_authority::validate_child_delegation(root, "reviewer")?;
    // Every forge read above ran without the claim; only the decision, the
    // reservation and the launch below run under it. trace:BUG-2765 | ai:claude
    let mut claim = claim.into_inner();
    if let Some(claim) = claim.as_deref_mut() {
        let id = change.id;
        let deferred = claim.decide(&change, || repo.change(root, id))?;
        forge::check_rate()?;
        if let Some(reason) = deferred {
            eprintln!("{key}: {reason}");
            return Ok(Admission::Skipped("deferred"));
        }
    }
    let (action, outcome) = select_with_coverage(
        store,
        &change,
        Some(vendor),
        args.max_concurrent
            .context("unresolved review concurrency")?,
        || dispatch_carried_approval(store, &change),
    )?;
    record_skip(
        store,
        &change,
        match &action {
            Action::Skip(reason) => Some(reason.as_str()),
            _ => None,
        },
    )?;
    // Only a launch needs the claim past the decision: the readiness report
    // below reads the forge. trace:BUG-2765 | ai:claude
    if !matches!(action, Action::Dispatch(_)) {
        if let Some(claim) = claim {
            claim.release(&format!("dispatch decision for {key}"));
        }
    }
    match action {
        Action::Skip(reason) => {
            eprintln!("{key}: {reason}");
            report(root, store, &change, &live)?;
            return Ok(outcome);
        }
        Action::Notify(notice) => {
            deliver(root, &notice)?;
            mark_notice_sent(store, &key, &change.head, &notice.message.id)?;
            eprintln!(
                "{key}: merge-base notice delivered to {}",
                match &notice.message.to {
                    aida_core::mailbox::Recipient::Agent(to) => to.as_str(),
                    aida_core::mailbox::Recipient::Broadcast => "everyone",
                }
            );
            report(root, store, &change, &live)?;
        }
        Action::Dispatch(mut attempt) => {
            // Reserve at the sole authority before spawning even the dispatcher.
            // A refused/uncertain claim never authorizes a child.
            // trace:STORY-2492 | ai:codex
            if !reserve_dispatch(root, store, &key, &mut attempt)? {
                eprintln!("{key}: head/change already reserved or reviewed at admission hub");
                return Ok(Admission::Unadmitted(HUB_HELD_CAUSE.into()));
            }
            use std::os::unix::process::CommandExt;
            let spawned = (|| {
                let logs = Directory::open(&store.dir.path().join("logs"))?;
                let log = logs.file(&log_name(&key, &attempt.token), true)?;
                let program = program
                    .map(Path::to_path_buf)
                    .unwrap_or_else(crate::aida_exe_path);
                let mut command = watch_command(repo, root, &program);
                command
                    .args([
                        "review",
                        "watch",
                        "--launch-reservation",
                        &format!("{key}:{}", attempt.token),
                    ])
                    .stdout(Stdio::from(log.try_clone()?))
                    .stderr(Stdio::from(log))
                    .process_group(0);
                Ok::<_, anyhow::Error>(crate::process_retry::RetryEtxtbsy::spawn_retrying_etxtbsy(
                    &mut command,
                )?)
            })();
            match spawned {
                Ok(mut child) => {
                    // trace:TASK-1993 | ai:claude
                    // Capture before try_wait can reap a fast-exiting dispatcher.
                    // trace:TASK-3365 | ai:codex
                    let identity = Identity::child(&child).ok();
                    let exited = child.try_wait().ok().flatten();
                    let pid = child.id();
                    let token = attempt.token.clone();
                    children.push(Dispatcher {
                        child,
                        key: key.clone(),
                        token: token.clone(),
                    });
                    match exited {
                        Some(status) => {
                            mark_unclaimed_exit(store, &key, &token, &status.to_string())?
                        }
                        None => store.transaction(&key, |state| {
                            let Some(a) = state
                                .entries
                                .get_mut(&key)
                                .and_then(|e| e.attempts.iter_mut().find(|a| a.token == token))
                            else {
                                return Ok(());
                            };
                            // A reservation superseded before this record
                            // still needs its dispatcher pinned.
                            // trace:TASK-1945 | ai:claude
                            if matches!(a.phase, Phase::Reserved | Phase::Superseding)
                                && a.identity.is_none()
                            {
                                a.dispatcher = identity;
                            }
                            // The dispatcher may have claimed first; the group
                            // it leads is still the one spawned here.
                            if active(a)
                                && a.pgid.is_none()
                                && a.identity.as_ref().is_none_or(|i| i.pid == pid)
                            {
                                a.pgid = Some(pid);
                            }
                            Ok(())
                        })?,
                    }
                    eprintln!("{key}: review admitted for {}", change.head);
                    return Ok(Admission::Admitted);
                }
                Err(error) => {
                    cancel_spawn_failure(root, store, &key, &attempt, &error.to_string())?;
                    return Err(error).context("could not spawn review dispatcher");
                }
            }
        }
    }
    Ok(Admission::Settled)
}

// A hub failure must not prevent recording a proven local pre-spawn failure.
// trace:STORY-2492 | ai:codex
fn cancel_spawn_failure(
    root: &Path,
    store: &Store,
    key: &str,
    attempt: &Attempt,
    error: &str,
) -> Result<()> {
    // Free local capacity first, even if the cancellation loses connectivity.
    retry_busy(|| mark_spawn_failed(store, key, &attempt.token))?;
    if let Err(cancel) = admission::transition(
        root,
        key,
        &attempt.head,
        &attempt.token,
        admission::State::Cancelled,
        format!("dispatcher spawn failed before creating any process: {error}"),
    ) {
        eprintln!("{key}: hub claim retained; operator recovery required: {cancel:#}");
    }
    Ok(())
}

// One boundary for local process/capacity receipts and distributed admission.
// trace:STORY-2492 | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-871 | ai:codex
fn reserve_dispatch(root: &Path, store: &Store, key: &str, attempt: &mut Attempt) -> Result<bool> {
    let result = (|| {
        attempt.admission_hub = admission::Hub::load(root)?;
        if let Some(hub) = &attempt.admission_hub {
            hub.validate_repository(&store.repository)?;
        }
        store.transaction(key, |state| {
            let local = attempt_mut(state, key, &attempt.token)
                .context("reservation disappeared before hub admission")?;
            local.admission_hub = attempt.admission_hub.clone();
            Ok(())
        })?;
        admission::reserve(root, key, &attempt.head, &attempt.token)
    })();
    match result {
        Ok(true) => Ok(true),
        Ok(false) => {
            store.transaction(key, |state| {
                let local =
                    attempt_mut(state, key, &attempt.token).context("reservation disappeared")?;
                local.phase = Phase::RemoteHeld;
                Ok(())
            })?;
            Ok(false)
        }
        Err(error) => {
            mark_spawn_failed(store, key, &attempt.token).with_context(|| {
                format!("admission failed: {error:#}; local cleanup also failed")
            })?;
            Err(error)
        }
    }
}

/// Whether a skip reason parks the head: it is not reviewed and nothing in
/// flight will review it. A head already reviewed or under review, one
/// waiting only for a free reviewer slot, or one whose earlier head's review
/// is still being superseded, is not parked.
// trace:BUG-2426 | ai:claude
// trace:TASK-2813 | ai:claude
fn parks(reason: &str) -> bool {
    ![
        "head already has a recorded review",
        "head already reserved",
        "global reviewer capacity",
        "a review of an earlier head still holds this change",
        // A pickup claim now marks every running reviewer. trace:BUG-2913 | ai:claude
        "live reviewer already holds",
    ]
    .iter()
    .any(|p| reason.starts_with(p))
}

/// Record (or clear) why the current head is parked, for `aida awaiting`.
/// The record keeps its first-seen time while the head stays parked, even
/// as the reason changes (notified, update requested, routed), so `since`
/// is since-parked; a steady skip writes no state.
// trace:BUG-2426 | ai:claude
// trace:TASK-2813 | ai:claude
fn record_skip(store: &Store, change: &forge::Change, reason: Option<&str>) -> Result<()> {
    let key = change.key();
    let line = reason.filter(|r| parks(r)).map(bounded_diagnostic);
    store.transaction(&key, |state| {
        let current = state.entries.get(&key).and_then(|e| e.skipped.as_ref());
        let same = match (current, line.as_deref()) {
            (Some(r), Some(line)) => r.head == change.head && r.line == line,
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(());
        }
        let since = current
            .filter(|r| r.head == change.head)
            .map_or_else(chrono::Utc::now, |r| r.checked_at);
        let entry = state.entries.entry(key.clone()).or_default();
        entry.skipped = line.map(|line| Reported {
            head: change.head.clone(),
            line,
            checked_at: since,
        });
        Ok(())
    })
}

/// Every change whose current head the watcher is parking, as `(change,
/// head, reason, since)`, read without creating or changing any watcher
/// state (`aida awaiting`).
// trace:BUG-2426 | ai:claude
pub(crate) fn skipped_changes(
    root: &Path,
) -> Vec<(String, String, String, chrono::DateTime<chrono::Utc>)> {
    let Some(state) = read_only_state(root) else {
        return Vec::new();
    };
    state
        .entries
        .into_iter()
        .filter_map(|(key, entry)| {
            let r = entry.skipped?;
            Some((key, r.head, r.line, r.checked_at))
        })
        .collect()
}

/// Report a reviewed change's ship readiness, at most once per
/// [`READY_INTERVAL`] per head, and wake the advisor once when it is ready.
/// Report only: nothing here merges, pushes or updates a branch. A change
/// with a review still active, or with no recorded verdict, is not judged.
// trace:TASK-1945 | ai:claude
fn report(
    root: &Path,
    store: &Store,
    change: &forge::Change,
    evidence: &dyn ready::Evidence,
) -> Result<()> {
    // A failed carry-over read may still leave a local skip to record.
    // trace:BUG-3162 | ai:codex
    forge::check_rate()?;
    let key = change.key();
    let state = store.load()?;
    let entry = state.entries.get(&key);
    if entry.is_some_and(|e| e.attempts.iter().any(active)) {
        return Ok(());
    }
    let recent =
        entry.is_some_and(|e| throttled(e, &change.head, chrono::Utc::now(), READY_INTERVAL));
    let history = store.history_for_head(&key, &change.head);
    if let Ok(history) = &history {
        if history.keys.is_empty() {
            return Ok(());
        }
        // Not throttled: a failed delivery is retried on the next pass, and
        // never stops the readiness report.
        // trace:TASK-4022 | ai:codex
        let blocked = entry
            .and_then(|e| e.skipped.as_ref())
            .is_some_and(|r| r.head == change.head);
        // trace:BUG-3162 | ai:codex
        let sent = {
            let _subject = crate::WatchSubject::enter(change);
            notice::send(root, store, change, history, evidence, blocked)
        };
        if let Err(error) = sent {
            eprintln!("{key}: review notice not delivered; retried next pass: {error:#}");
        }
        forge::check_rate()?;
    }
    if recent {
        return Ok(());
    }
    // An unreadable verdict history is reported, never read as clean.
    let (readiness, approval) = match history {
        Ok(_) => {
            let _subject = crate::WatchSubject::enter(change);
            ready::evaluate(change, evidence)
        }
        Err(error) => (
            ready::Readiness::NotReady(format!("verdict history unreadable: {error:#}")),
            None,
        ),
    };
    let mut line = readiness.line(change);
    if let Some(info) = approval.as_ref().and_then(|a| a.ci_info.as_deref()) {
        line.push_str(&format!("; {info}"));
    }
    let line = bounded_diagnostic(&line);
    eprintln!("{key} at {}: {line}", &change.head[..12]);
    let wake = store.transaction(&key, |state| {
        let repository = state.repository.clone();
        let entry = state.entries.entry(key.clone()).or_default();
        entry.readiness = Some(Reported {
            head: change.head.clone(),
            line: line.clone(),
            checked_at: chrono::Utc::now(),
        });
        let prefix = format!("{}:", change.head);
        let current = match (readiness.wake(), approval.as_ref()) {
            (Some(kind), Some(approval)) => Some((
                format!("{prefix}{kind}:{}", notice::digest(&approval.identity)),
                approval,
            )),
            _ => None,
        };
        prune_wakes(
            &mut entry.wakes,
            &prefix,
            current.as_ref().map(|(k, _)| k.as_str()),
        );
        let Some((wake_key, approval)) = current else {
            return Ok(None);
        };
        // A pending wake keeps the message it was recorded with, so a retry
        // re-delivers it under the same ID. The key names the approval, as
        // the message ID does: a new approval of the head is a new wake.
        // trace:TASK-1945 | ai:claude (TASK-2200)
        let wake = entry.wakes.entry(wake_key).or_insert_with(|| Notice {
            message: ready::wake_message(&repository, change, &readiness, approval),
            sent: false,
        });
        Ok((!wake.sent).then(|| wake.clone()))
    })?;
    // trace:BUG-3162 | ai:codex
    forge::check_rate()?;
    let Some(wake) = wake else {
        return Ok(());
    };
    deliver(root, &wake)?;
    let event = crate::events::Event::new(
        None,
        "",
        crate::events::EventKind::ReviewWatchReady {
            pr: change.id,
            head: change.head.clone(),
            after_update_branch: matches!(
                readiness,
                ready::Readiness::ReadyAfterUpdateBranch { .. }
            ),
        },
    );
    crate::events::emit_recorded(root, &event).map_err(|e| anyhow::anyhow!(e))?;
    store.transaction(&key, |state| {
        let entry = state.entries.get_mut(&key);
        let entry = entry.context("ready wake receipt disappeared")?;
        let pending = entry
            .wakes
            .values_mut()
            .find(|w| w.message.id == wake.message.id);
        pending.context("ready wake receipt disappeared")?.sent = true;
        entry.sent_ids.insert(wake.message.id.clone()); // trace:BUG-2986 | ai:claude
        Ok(())
    })?;
    eprintln!("{key}: ready wake delivered to the advisor");
    Ok(())
}

/// Keep only the wakes for the current head (`prefix` is `<head>:`), and of
/// those drop every unsent one but `current`: a pending wake whose readiness
/// kind or approval has since changed is never redelivered, and left in place
/// it would disable [`throttled`] for the head on every pass.
// trace:TASK-2238 | ai:claude
fn prune_wakes(wakes: &mut BTreeMap<String, Notice>, prefix: &str, current: Option<&str>) {
    wakes.retain(|k, w| k.starts_with(prefix) && (w.sent || Some(k.as_str()) == current));
}

/// Whether `head` was judged within `interval`, so this pass skips it. A
/// wake for the head still pending delivery is never throttled: its retry
/// runs on the next pass, not an interval later.
// trace:TASK-1945 | ai:claude (TASK-2204)
fn throttled(
    entry: &Entry,
    head: &str,
    now: chrono::DateTime<chrono::Utc>,
    interval: chrono::Duration,
) -> bool {
    let pending = entry
        .wakes
        .iter()
        .any(|(k, w)| !w.sent && k.split_once(':').is_some_and(|(h, _)| h == head));
    !pending
        && entry
            .readiness
            .as_ref()
            .is_some_and(|r| r.head == head && now - r.checked_at < interval)
}

/// Each change's last readiness report, `(change, "at <head>: <line>
/// (checked <when>)")`, read without creating or changing any watcher state
/// (`aida ps`).
// trace:TASK-1945 | ai:claude
pub(crate) fn readiness_reports(root: &Path) -> Vec<(String, String)> {
    let Some(state) = read_only_state(root) else {
        return Vec::new();
    };
    state
        .entries
        .iter()
        .filter_map(|(key, entry)| {
            let r = entry.readiness.as_ref()?;
            Some((
                key.clone(),
                format!(
                    "at {}: {} (checked {})",
                    &r.head[..12],
                    r.line,
                    r.checked_at.format("%Y-%m-%d %H:%M UTC")
                ),
            ))
        })
        .collect()
}

#[cfg(test)]
#[path = "tests/task_1993_review_watch_tests.rs"]
mod tests;

// Exercise watch dispatch against the real consecutive-head pickup fixture.
// trace:BUG-2498 | ai:codex
#[cfg(test)]
pub(crate) use tests::{
    bug2498_confirm_superseded, bug2498_review_worktree_release_allows_one_watch_setup_retry,
    bug2521_assert_peer_waiting_backoff, bug_3135_check_log, bug_3143_retry,
};

// Real process fixtures: Linux only. trace:TASK-1945 | ai:claude
#[cfg(all(test, target_os = "linux"))]
#[path = "tests/task_1945_review_watch_supersede_tests.rs"]
mod supersede_tests;

#[cfg(test)]
#[path = "tests/task_1945_review_watch_ready_tests.rs"]
mod ready_tests;

#[cfg(test)]
#[path = "tests/task_1945_review_watch_notice_tests.rs"]
mod notice_tests;

#[cfg(test)]
#[path = "tests/bug_2426_review_watch_update_tests.rs"]
mod update_tests;

#[cfg(test)]
#[path = "tests/story_2821_stale_base_policy_tests.rs"]
mod stale_policy_tests;

// Exercise the real history/admission precheck from the two-clone publication
// fixture without exposing watcher runtime internals to production callers.
// trace:STORY-2492 | ai:codex
#[cfg(test)]
pub(crate) fn synced_history_precheck(root: &Path, id: u64, head: &str) -> Result<Option<String>> {
    let repo = forge::Repository::load(root);
    let identity = repo
        .map(|r| r.identity)
        .unwrap_or_else(|_| "fixture".into());
    let store = Store::open(root, &identity)?;
    probe_unneeded(
        &store,
        &forge::Change {
            id,
            head: head.into(),
            base: "main".into(),
            author: "fixture-author".into(),
            gitlab: false,
            overlap: None,
            conflict: None,
            behind: None,
            head_branch: None,
            title: None,
        },
    )
}

#[cfg(test)]
pub(crate) use admission_fixture::{assert_failed_admission, fixture_admit_dispatch};

#[cfg(test)]
mod admission_fixture {
    use super::*;

    // The real selection/reserve boundary with a harmless fixture dispatcher.
    // trace:STORY-2492 | ai:codex
    #[cfg(test)]
    pub(crate) fn fixture_admit_dispatch(
        root: &Path,
        head: &str,
        program: &Path,
        marker: &Path,
    ) -> Result<bool> {
        let store = Store::open(root, "github:github.com/fixture/review")?;
        let change = forge::Change {
            id: 7,
            head: head.into(),
            base: "main".into(),
            author: "fixture-author".into(),
            gitlab: false,
            overlap: Some(false),
            conflict: None,
            behind: Some(0),
            head_branch: None,
            title: None,
        };
        let Action::Dispatch(mut attempt) = select(&store, &change, None, 2)? else {
            return Ok(false);
        };
        if !reserve_dispatch(root, &store, "PR-7", &mut attempt)? {
            return Ok(false);
        }
        anyhow::ensure!(
            Command::new(program).arg(marker).status()?.success(),
            "fixture dispatcher failed"
        );
        Ok(true)
    }

    // trace:TASK-3196 | ai:codex
    pub(crate) fn assert_failed_admission(root: &Path, head: &str) {
        let store = Store::open(root, "github:github.com/fixture/review").unwrap();
        let state = store.load().unwrap();
        let attempt = state.entries["PR-7"].attempts.last().unwrap();
        assert_eq!(attempt.head, head);
        assert_eq!(attempt.phase, Phase::Failed);
    }
}

// Test entry point into the same exit/cancellation functions used by children.
// trace:TASK-3196 | ai:codex
#[cfg(test)]
pub(crate) fn fixture_admission_exit(
    root: &Path,
    ambiguous: bool,
    unclaimed: bool,
    before_exit: impl FnOnce(),
) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    let vendor = crate::session::HeadlessVendor::Codex.as_str();
    let store = Store::open(root, "github:github.com/fixture/review")?;
    let change = forge::Change {
        id: 7,
        head: "a".repeat(40),
        base: "main".into(),
        author: "fixture-author".into(),
        gitlab: false,
        overlap: Some(false),
        conflict: None,
        behind: Some(0),
        head_branch: None,
        title: None,
    };
    let Action::Dispatch(mut attempt) = select(&store, &change, None, 2)? else {
        anyhow::bail!("fixture not selected");
    };
    anyhow::ensure!(
        reserve_dispatch(root, &store, "PR-7", &mut attempt)?,
        "fixture not admitted"
    );
    if unclaimed {
        before_exit();
        return mark_unclaimed_exit(&store, "PR-7", &attempt.token, "fixture pre-claim exit");
    }
    execute_reservation(
        &store,
        "PR-7",
        &attempt.token,
        |_| {
            crate::vendor_outage::refuse_launch(root, vendor)?;
            admission::transition(
                root,
                "PR-7",
                &attempt.head,
                &attempt.token,
                admission::State::Running,
                "fixture exact-head preflight".into(),
            )
        },
        |_| {
            before_exit();
            let code = crate::vendor_outage::refuse_launch(root, vendor)
                .map_or_else(|e| crate::exit_code_for_error(&e), |()| 0);
            let mut child = Command::new("sleep").arg("0.05").spawn()?;
            let identity = Identity::child(&child)?;
            store.record_worker("PR-7", &attempt.token, Some(identity))?;
            child.wait()?;
            if ambiguous {
                // Reproduce a lost queue-work receipt after it began reviewer
                // spawn: the dispatcher cannot attest that descendant stopped.
                store.transaction("PR-7", |state| {
                    attempt_mut(state, "PR-7", &attempt.token)
                        .unwrap()
                        .reviewer_spawning = true;
                    Ok(())
                })?;
            }
            finish_admission(
                root,
                &store,
                "PR-7",
                &attempt.token,
                &attempt.head,
                std::process::ExitStatus::from_raw(code << 8), // Modeled queue worker exit.
            )
        },
    )
}

#[cfg(test)]
// trace:BUG-2518 | ai:codex
pub(crate) fn fixture_admission_retry(root: &Path, exhausted: bool) -> Result<()> {
    fixture_admission_retry_cancel(root, exhausted, None, || {})
}

#[cfg(test)]
// trace:BUG-2518 | ai:codex
pub(crate) fn fixture_admission_retry_cancel(
    root: &Path,
    exhausted: bool,
    cancellation: Option<u8>,
    before_exit: impl FnOnce(),
) -> Result<()> {
    let store = Store::open(root, "github:github.com/fixture/review")?;
    let change = forge::Change {
        id: 7,
        head: "a".repeat(40),
        base: "main".into(),
        author: "fixture-author".into(),
        gitlab: false,
        overlap: Some(false),
        conflict: None,
        behind: Some(0),
        head_branch: None,
        title: None,
    };
    // The fixture's dispatcher ran in this test process; model its observed exit.
    store.transaction("PR-7", |state| {
        let attempt = &mut state.entries.get_mut("PR-7").unwrap().attempts[0];
        let mut stopped = Identity::current()?;
        stopped.boot = "previous-boot".into();
        attempt.identity = Some(stopped);
        Ok(())
    })?;
    let Action::Skip(reason) = select(&store, &change, None, 2)? else {
        anyhow::bail!("retry must be delayed or exhausted");
    };
    if exhausted {
        anyhow::ensure!(reason.contains("three review attempts"), "{reason}");
        anyhow::ensure!(service::retry_blockers(&store.root, &store.dir)?.len() == 1);
    } else {
        anyhow::ensure!(reason.contains("retry after"), "{reason}");
        store.transaction("PR-7", |state| {
            state.entries.get_mut("PR-7").unwrap().attempts[0].no_verdict_retry_at =
                Some(chrono::Utc::now() - chrono::Duration::seconds(1));
            Ok(())
        })?;
        if let Some(mode) = cancellation {
            // Cancel two consecutive fresh Retry claims before starting work.
            for _ in 0..2 {
                let mut attempt = match select(&store, &change, None, 2)? {
                    Action::Dispatch(attempt) => attempt,
                    Action::Skip(reason) => {
                        anyhow::bail!("cancelled retry not selectable ({mode}): {reason}")
                    }
                    _ => anyhow::bail!("cancelled retry unexpectedly requested a notification"),
                };
                anyhow::ensure!(reserve_dispatch(root, &store, "PR-7", &mut attempt)?);
                let inherited = attempt.no_verdict_attempts;
                match mode {
                    0 => cancel_spawn_failure(
                        root,
                        &store,
                        "PR-7",
                        &attempt,
                        "fixture missing executable",
                    )?,
                    2 => mark_unclaimed_exit(
                        &store,
                        "PR-7",
                        &attempt.token,
                        "fixture refused grant",
                    )?,
                    _ => {
                        let result = execute_reservation(
                            &store,
                            "PR-7",
                            &attempt.token,
                            |_| {
                                admission::transition(
                                    root,
                                    "PR-7",
                                    &attempt.head,
                                    &attempt.token,
                                    admission::State::Cancelled,
                                    "pre-spawn preflight failed: fixture".into(),
                                )?;
                                anyhow::bail!("fixture preflight refused")
                            },
                            |_| panic!("cancelled preflight must never spawn"),
                        );
                        anyhow::ensure!(result.is_err());
                    }
                }
                store.transaction("PR-7", |state| {
                    let cancelled = attempt_mut(state, "PR-7", &attempt.token).unwrap();
                    anyhow::ensure!(cancelled.phase == Phase::Failed);
                    anyhow::ensure!(cancelled.no_verdict_attempts == inherited);
                    Ok(())
                })?;
            }
        }
        fixture_admission_exit(root, false, false, before_exit)?;
    }
    Ok(())
}

#[cfg(test)]
// trace:TASK-3196 | ai:codex
pub(crate) fn fixture_admission_spawn_failure(
    root: &Path,
    before_cancel: impl FnOnce(),
) -> Result<()> {
    let store = Store::open(root, "github:github.com/fixture/review")?;
    let change = forge::Change {
        id: 7,
        head: "a".repeat(40),
        base: "main".into(),
        author: "fixture-author".into(),
        gitlab: false,
        overlap: Some(false),
        conflict: None,
        behind: Some(0),
        head_branch: None,
        title: None,
    };
    let Action::Dispatch(mut attempt) = select(&store, &change, None, 2)? else {
        anyhow::bail!("fixture not selected");
    };
    anyhow::ensure!(
        reserve_dispatch(root, &store, "PR-7", &mut attempt)?,
        "fixture not admitted"
    );
    before_cancel();
    cancel_spawn_failure(root, &store, "PR-7", &attempt, "fixture executable missing")?;
    let state = store.load()?;
    anyhow::ensure!(
        state.entries["PR-7"].attempts[0].phase == Phase::Failed,
        "local capacity leaked after hub cancellation error"
    );
    Ok(())
}

// Automatic trains require authoritative approval coverage of the current
// head, including proved fast-policy carry-over. The ordinary member gate
// still checks all publication gates.
// trace:STORY-2691 | ai:codex
pub(crate) fn advisor_train_eligible(
    root: &Path,
    pr: u64,
) -> std::result::Result<String, crate::pr_train::MemberGateError> {
    let unavailable =
        |e: anyhow::Error| crate::pr_train::MemberGateError::Unavailable(format!("{e:#}"));
    let repo = forge::Repository::load(root).map_err(unavailable)?;
    let change = repo.change(root, pr).map_err(unavailable)?;
    train::eligible(&change, &ready::Live { root, repo: &repo })?;
    Ok(change.head)
}

/// Read the existing receipt store without acquiring a writer lock or creating it.
// trace:STORY-2688 | ai:codex
pub(crate) struct PrStateSnapshot(
    Option<State>,
    Vec<crate::agent_registry::AgentRegistryEntry>,
    Option<Directory>, // trace:BUG-3078 | ai:claude
);
pub(crate) fn pr_state_snapshot(root: &Path) -> Result<PrStateSnapshot> {
    let Some(runtime) = Directory::existing(&root.join(".aida"))? else {
        return Ok(PrStateSnapshot(None, Vec::new(), None));
    };
    let Some(dir) = Directory::existing(&runtime.path().join("review-watch"))? else {
        return Ok(PrStateSnapshot(None, Vec::new(), None));
    };
    let Some(bytes) = dir.read(STATE)? else {
        return Ok(PrStateSnapshot(None, Vec::new(), None));
    };
    let state: State = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(state.version == 1, "unsupported review-watch state version");
    Ok(PrStateSnapshot(
        Some(state),
        crate::agent_registry::load_live_identity_entries(root),
        Some(dir),
    ))
}
// trace:STORY-2688 | ai:codex
pub(crate) fn apply_pr_state_snapshot(
    snapshot: &PrStateSnapshot,
    facts: &mut crate::pr_state::PrFacts,
) {
    let Some(entry) = snapshot
        .0
        .as_ref()
        .and_then(|s| s.entries.get(&format!("PR-{}", facts.number)))
    else {
        return;
    };
    for attempt in &entry.attempts {
        if active(attempt)
            || attempt.phase == Phase::RemoteHeld
            || (!attempt.descendants_gone() || attempt.recorded().iter().any(|p| p.alive()))
        {
            // Resolve only complete process identities to a concrete registry owner.
            let ids: std::collections::BTreeSet<_> = snapshot
                .1
                .iter()
                .filter(|entry| {
                    attempt.recorded().iter().any(|p| {
                        p.process_identity().is_some()
                            && p.process_identity() == entry.process_identity()
                    })
                })
                .map(|entry| entry.id.clone())
                .collect();
            facts.observe_operation(if ids.len() == 1 {
                ids.into_iter().next()
            } else {
                None
            });
        }
        if attempt.head == facts.head {
            facts.attempts = attempt.no_verdict_attempts;
            let key = format!("PR-{}", facts.number);
            facts.retry_exhausted =
                no_verdict_blocker(snapshot.2.as_ref(), &key, attempt).is_some();
            facts.retry_backoff = attempt
                .no_verdict_retry_at
                .is_some_and(|at| chrono::Utc::now() < at);
            if matches!(attempt.phase, Phase::Completed | Phase::Exited)
                && attempt.no_verdict_retry_at.is_none()
            {
                facts.attempts = facts.attempts.max(1);
                facts.retry_backoff = true; // watcher must establish the durable backoff first
            }
            // A later same-head attempt or verdict wins. trace:TASK-3883 | ai:claude
            if pickup_capped(attempt) && waits_on_pickup(attempt, &format!("PR-{}", facts.number)) {
                facts.retry_exhausted = true;
                facts.retry_backoff = false;
            }
        }
    }
}

// A transition cannot abandon a legacy dispatcher/reviewer reservation.
// trace:STORY-2857 | ai:codex
pub(crate) fn admission_quiescent(root: &Path) -> Result<()> {
    let Some(dir) = Directory::existing(&root.join(".aida/review-watch"))? else {
        return Ok(());
    };
    // Running or unproven reviews are a typed busy refusal, so a bounded
    // land/ship wait retries until they settle; other errors still refuse.
    // trace:BUG-2703 | ai:claude
    let busy = |why: String| -> anyhow::Error { crate::admission_owner::AdmissionBusy(why).into() };
    let _lock = match dir.admission_lock("review-watch checking active reviews") {
        Ok(lock) => lock,
        Err(error) if is_busy(&error) => {
            return Err(busy("review-watch admission lock is busy".into()))
        }
        Err(error) => return Err(error),
    };
    match dir.read(STATE)? {
        Some(body) => {
            let state: State = serde_json::from_slice(&body)?;
            validate_state(&state, &state.repository)?;
            // Each refusal names its change and any process still alive: once
            // the loop workers have yielded, a running review is the only
            // thing a land or ship is waiting for (review round 4, finding 2).
            // trace:BUG-2703 | ai:claude
            for (key, attempt) in state
                .entries
                .iter()
                .flat_map(|(key, e)| e.attempts.iter().map(move |a| (key, a)))
            {
                if active(attempt) {
                    let alive: Vec<String> = attempt
                        .recorded()
                        .into_iter()
                        .filter(|process| process.alive())
                        .map(|process| format!("PID {}", process.pid))
                        .collect();
                    return Err(busy(format!(
                        "prior review attempts are not quiescent: the review of {key} is {} ({}); inspect review watch and release settled attempts",
                        match attempt.phase {
                            Phase::Reserved => "reserved and not yet running",
                            Phase::Superseding => "being superseded",
                            _ => "running",
                        },
                        if alive.is_empty() {
                            "no live process recorded".to_string()
                        } else {
                            alive.join(", ")
                        }
                    )));
                }
                // Terminal phase alone does not attest descendant exit. A failed
                // pre-spawn attempt needs no process proof; all other attempts
                // use the same identities/group proof as explicit release.
                // trace:STORY-2857 | ai:codex
                if !attempt.recorded().is_empty()
                    || attempt.unrecorded_descendant()
                    || attempt.pgid.is_some()
                {
                    confirm(attempt).map_err(|why| {
                        busy(format!(
                            "prior review attempt for {key} is not quiescent: {why}"
                        ))
                    })?;
                }
            }
        }
        None => anyhow::ensure!(
            dir.read("initialized")?.is_none(),
            "review-watch state missing; quiescence unknown"
        ),
    }
    Ok(())
}

// Retain per-member exclusion without holding the global admission lock over
// forge I/O or CI waits. Selection and reservations share the locked snapshot.
// trace:BUG-2650 | ai:codex
pub(crate) fn train_members(root: &Path, members: &[u64]) -> Result<Vec<RuntimeLock>> {
    Ok(select_train_members(root, members, false)?.0)
}

// All-ready trains eject review conflicts while retaining locks for every
// admitted candidate before truncation. Invalid shared evidence still refuses.
// trace:BUG-2650 | ai:codex
pub(crate) fn select_train_members(
    root: &Path,
    members: &[u64],
    all_ready: bool,
) -> Result<(Vec<RuntimeLock>, Vec<crate::pr_train::Ejected>)> {
    let runtime = Directory::shared(&root.join(".aida"))?;
    let dir = Directory::open(&runtime.path().join("review-watch"))?;
    let _global = dir.admission_lock("train selecting members")?;
    let state = match dir.read(STATE)? {
        Some(body) => {
            let state: State = serde_json::from_slice(&body)?;
            validate_state(&state, &state.repository)?;
            Some(state)
        }
        None => {
            anyhow::ensure!(
                dir.read("initialized")?.is_none(),
                "review-watch state missing; member quiescence unknown"
            );
            None
        }
    };
    let mut locks = Vec::new();
    let mut ejected = Vec::new();
    for id in members {
        let lock = dir.lock(&format!("train-member-PR-{id}.lock"))?;
        let eligible = (|| -> Result<()> {
            if let Some(entry) = state
                .as_ref()
                .and_then(|s| s.entries.get(&format!("PR-{id}")))
            {
                for attempt in &entry.attempts {
                    anyhow::ensure!(
                        !active(attempt) && attempt.phase != Phase::RemoteHeld,
                        "PR #{id} review reservation active"
                    );
                    if !attempt.recorded().is_empty()
                        || attempt.unrecorded_descendant()
                        || attempt.pgid.is_some()
                    {
                        confirm(attempt).map_err(|why| {
                            anyhow::anyhow!("PR #{id} reviewer exit unconfirmed: {why}")
                        })?;
                    }
                }
            }
            Ok(())
        })();
        match eligible {
            Ok(()) => locks.push(lock),
            Err(error) if all_ready => ejected.push(crate::pr_train::Ejected {
                pr: *id,
                reason: error.to_string(),
            }),
            Err(error) => return Err(error),
        }
    }
    Ok((locks, ejected))
}
