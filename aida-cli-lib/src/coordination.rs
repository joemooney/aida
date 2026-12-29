//! Cross-clone lease registry on the `aida-store` branch (STORY-637, slice 1
//! of the cross-clone coordination design,
//! `docs/plans/2026-06-16-cross-clone-coordination.md`).
//!
//! # The problem (MU-504)
//!
//! Session leases (`.aida/sessions/*.toml`) and the drain/solo locks are
//! **per-clone-local**: two clones sharing one `aida-store` have zero
//! cross-clone coordination. Both can `aida session start --owns FR-1`, both
//! can drain the same shared queue → duplicate PRs, merge races, double-work.
//! Intra-clone coordination already works (`find_scope_lease_conflict`,
//! `drain_lock::decide_lock`); the gap is purely cross-clone visibility.
//!
//! # The registry (substrate-as-bouncer, shared layer)
//!
//! Claim records live on the orphan `aida-store` branch — the existing shared
//! substrate — under a new `coordination/leases/<scope>.toml` tree, one file
//! per leased scope (a spec id or a worktree scope). This is the SAME storage
//! shape as `objects/TYPE/000/SPEC.yaml`: different scopes never git-conflict,
//! and CAS contention only happens on a genuine same-scope race.
//!
//! A claim carries enough to (a) identify the holder and (b) decide liveness:
//! `scope`, `node_id`, `clone_path`, `host`, `pid`, `agent`, `started_at`,
//! `heartbeat_at`, `ttl_secs`, `review_verb`.
//!
//! # The protocol (CAS push-wins, mirrors `git_ops::register_node_full`)
//!
//! On `aida session start --owns <scope>` (and `aida agent new`):
//! 1. `pull_rebase` the store (cheap, coarse event).
//! 2. Read `coordination/leases/<scope>.toml`; run the pure [`decide_claim`].
//! 3. On [`ClaimDecision::Refuse`] → error naming the holder
//!    (host / clone_path / agent / age) unless `--force`.
//! 4. On Acquire/Reclaim → write our claim, commit, push with CAS retry on a
//!    non-ff rejection (bounded).
//!
//! Release ([`release_claim`]) runs on `aida session end`: delete the file,
//! commit, push (best-effort — staleness covers a crash).
//!
//! Implementer admission now checks all canonical-equivalent claim spellings
//! under the CAS lock before this legacy policy. Force and clone equality do
//! not bypass it. New implementer claims record the exact local lease they
//! were minted for; such a claim is replaced only when that exact lease is
//! positively dead on this host. Unbound (legacy) claims retain Unknown.
//! Generation-checked resume/phase handoff is a subsequent BUG-2586 slice.
//! The liveness and force rules below describe the retained reviewer/lock
//! policy. trace:BUG-2586 | ai:codex ai:claude
//!
//! # Liveness (decides "live" vs "reclaimable")
//!
//! A session-lease claim has NO heartbeat: it is written once by a process
//! that exits immediately, so `heartbeat_at` stays equal to `started_at` for
//! the claim's whole life and "heartbeat age" is really claim age (BUG-1765 —
//! the once-planned slice-2 refresh cannot exist without a long-lived driver).
//! Liveness is therefore decided per claim kind:
//!
//! - **Process-backed claims** (drain/solo locks): the holder IS a long-lived
//!   process, so same host + dead pid → reclaim immediately, and their
//!   heartbeat genuinely refreshes (`drain_lock`'s heartbeat thread).
//! - **Session-lease claims, same host:** probed against the holder clone's
//!   OWN local lease table at `clone_path` with the same worktree/live-claude
//!   matrix the local table trusts ([`probe_session_liveness_with`]). A
//!   verified-live (or dormant-but-standing) session keeps its claim alive
//!   indefinitely — TTL age alone never expires it. The probe can only ADD
//!   liveness, never subtract it: when it affirms nothing, the clauses below
//!   decide exactly as they would have (so a peer racing the claim write
//!   cannot insta-reclaim, and a gone holder still ages out).
//! - **Session-lease claims, remote host:** `now - heartbeat_at > ttl_secs`
//!   is stale and reclaimable — the TTL backstop. Nothing short of a real
//!   heartbeat can see a remote peer, and refusing forever would turn one
//!   crashed remote clone into a permanent deadlock; the honest contract is
//!   that a remote session longer than its TTL (30 min) WILL be told it
//!   expired.
//! - **`--force`** short-circuits to acquire (the escape hatch) — handled at
//!   the call site, not in the pure decision fn.
//!
//! # Best-effort / no-store
//!
//! If there is no `origin` remote or the store can't be reached, we do NOT
//! block work: the call site WARNs ("cross-clone coordination unavailable")
//! and falls through to the existing local-only behavior. `session start`
//! must never become brittle on the network.
//!
//! trace:STORY-637 | ai:claude

use crate::gate::canon::{Resolution, Snapshot, NODE_ALIASES_REL, RETIRED_IDS_REL};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Subdir (under the store worktree root) holding one file per leased scope.
const LEASES_SUBDIR: &str = "coordination/leases";

/// Default staleness horizon for a claim whose holder is on a DIFFERENT host
/// (so we can't probe its pid). 30 minutes — matches `drain_lock`'s default,
/// comfortably longer than any single phase, far shorter than a wedged holder
/// a human would want auto-cleared. Heartbeat refresh (slice 2) keeps a live
/// long-running holder above this floor.
pub(crate) const DEFAULT_TTL_SECS: u64 = 1800;

/// Max CAS push attempts before giving up (mirrors `git_ops::MAX_CAS_RETRIES`).
const MAX_CAS_RETRIES: u32 = 5;

/// A cross-clone lease claim, serialized as TOML at
/// `coordination/leases/<sanitized-scope>.toml` on the `aida-store` branch.
/// trace:STORY-637 | ai:claude
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Claim {
    // trace:BUG-2425 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_namespace: Option<u64>,
    // Invocation identity; old records remain readable but cannot authorize launch rollback.
    // trace:BUG-2188 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_id: Option<String>,
    /// Raw scope string (a SPEC-ID like `FR-1`, or a worktree scope).
    pub scope: String,
    /// Which clone/node holds it (from `.aida-store/.aida/node.toml`).
    pub node_id: String,
    /// Absolute path of the holding clone (the project root). Informational +
    /// recovery breadcrumb in the refusal message.
    pub clone_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_is_primary: Option<bool>,
    /// Host the holder runs on. Drives the same-host pid fast path.
    pub host: String,
    /// PID of the process that took the claim (the `session start` shell).
    pub pid: u32,
    /// Kernel process start time paired with `pid`; prevents a recycled PID
    /// from keeping a dead process-backed claim alive.
    // trace:TASK-1284 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start_time: Option<String>,
    /// Agent name/role context, best-effort (informational in the refusal).
    pub agent: String,
    /// RFC3339 UTC when the claim was taken.
    pub started_at: String,
    /// RFC3339 UTC of the last heartbeat. Slice 1 sets this to `started_at`;
    /// slice 2 refreshes it on the drain/session loop tick. The TTL backstop
    /// compares `now - heartbeat_at` against `ttl_secs`.
    pub heartbeat_at: String,
    /// Staleness horizon in seconds for the cross-host TTL backstop.
    pub ttl_secs: u64,
    /// Whether the recorded `pid` is a LONG-LIVED process whose liveness
    /// faithfully tracks the claim (e.g. a drain loop — slice 2). When `true`,
    /// the same-host pid probe is an exact reclaim signal. When `false` (the
    /// slice-1 session-lease case), the `pid` is the EPHEMERAL `aida session
    /// start` shell that exits the instant the lease is written — so its death
    /// says nothing about whether the worktree session is still live. For
    /// session leases the holder is the worktree: on the holder's own host it
    /// is probeable through that clone's local lease table (BUG-1765,
    /// [`probe_session_liveness`]), and the TTL backstop governs whatever the
    /// probe cannot affirm. Defaults to `false` so an old reader / older
    /// binary treats every claim as TTL-governed (never wrongly reclaims via
    /// a dead ephemeral pid).
    // trace:STORY-637 trace:BUG-1765 | ai:claude
    #[serde(default)]
    pub process_backed: bool,
    /// True for advisory PR/MR-review claims (no worktree). Informational —
    /// carried so the record mirrors the local `SessionLease` shape.
    #[serde(default)]
    pub review_verb: bool,
    /// STORY-711 slice 1: the authorizing advisor's session/agent id, mirrors
    /// the same field added to `SessionLeaseLite`. `#[serde(default)]` so an
    /// older claim TOML with no `authorized_by` key still deserializes
    /// (`None`). Slice 1's `aida lock` CLI operates on the LOCAL session
    /// lease, not this cross-clone registry — this field is forward-compat
    /// groundwork only; nothing writes a non-`None` value here yet.
    // trace:STORY-711 | ai:claude
    #[serde(default)]
    pub authorized_by: Option<String>,
    /// The exact local session lease (generation) this implementer claim was
    /// minted for, on `host`. Absent on legacy claims, which stay Unknown and
    /// refuse. Only a bound claim whose own lease is positively dead on this
    /// host may be replaced. trace:BUG-2586 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
}

impl Claim {
    /// Age of the heartbeat in seconds relative to `now`. An unparseable
    /// timestamp returns `None` ("age unknown" → pid-liveness alone decides).
    pub(crate) fn heartbeat_age_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        let hb = DateTime::parse_from_rfc3339(&self.heartbeat_at)
            .ok()?
            .with_timezone(&Utc);
        let secs = now.signed_duration_since(hb).num_seconds();
        Some(secs.max(0) as u64)
    }
}

/// The pure decision: given the claim currently on the store (if any) and the
/// claim we want to write, should we ACQUIRE (no contention), be REFUSED (a
/// live foreign holder), or RECLAIM (a dead/stale foreign holder)?
///
/// Liveness is injected as a closure so the paths are unit-testable without
/// spawning real processes — mirrors `drain_lock::decide_lock`. `--force` is
/// NOT modeled here (the call site short-circuits to acquire), keeping this
/// fn pure and total. trace:STORY-637 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClaimDecision {
    /// No live foreign claim stands in the way — write ours.
    Acquire,
    /// A live, non-stale foreign claim holds the scope — refuse, surfacing it.
    Refuse { holder: Box<Claim> },
    /// A foreign claim exists but is reclaimable (dead pid same-host, or aged
    /// past its TTL) — overwrite it with ours. `stale_reason` is for the note
    /// the call site prints.
    Reclaim { stale_reason: String },
}

/// Decide ACQUIRE / REFUSE / RECLAIM. An absent claim → ACQUIRE. A claim from
/// OUR OWN clone (same `node_id`) → ACQUIRE (re-entrant; we already hold it).
/// A foreign claim is reclaimable when it is `process_backed` and its pid is
/// dead AND on our host, or when its heartbeat is older than its `ttl_secs`;
/// otherwise REFUSE. (Session leases are NOT `process_backed` — the TTL
/// backstop governs them UNLESS `session_live` affirms the holder's session;
/// see [`Claim::process_backed`] and below.)
///
/// `our_host` is this machine's hostname (used to gate the pid fast path —
/// probing a pid only makes sense for a same-host holder). `is_alive` reports
/// whether a pid is currently running on THIS machine.
///
/// BUG-1765: `session_live` is the verified-live probe for a session-lease
/// claim (the real one is [`probe_session_liveness`]; tests inject). It is
/// consulted only for a non-`process_backed` claim, and `true` means the
/// holder's session was POSITIVELY verified live on this host — which REFUSES
/// the acquire even when the claim's heartbeat has aged past its TTL, because
/// nothing ever refreshes a session claim's heartbeat and expiring a live
/// session's claim is how the registry silently stopped coordinating after
/// 30 minutes. `false` means "no affirmative signal" (remote host, holder
/// gone, probe unavailable), NEVER "verified dead" — the remaining clauses
/// then decide exactly as they always have. The probe can only add liveness.
// trace:BUG-1765 | ai:claude
pub(crate) fn decide_claim(
    existing: Option<&Claim>,
    ours: &Claim,
    now: DateTime<Utc>,
    our_host: &str,
    is_alive: impl Fn(u32, Option<&str>) -> bool,
    session_live: impl Fn(&Claim) -> bool,
) -> ClaimDecision {
    let Some(holder) = existing else {
        return ClaimDecision::Acquire;
    };
    // Our own clone already holds it — re-entrant acquire (e.g. a re-run, or
    // the orchestrator re-driving the same spec). The CLONE PATH is the true
    // per-clone discriminator: two clones sharing one store inherit the SAME
    // `node_id` in the store worktree's `.aida/node.toml` (it rides the
    // aida-store branch), so node_id alone can't tell clones apart — but each
    // clone has a distinct project root. Match on the canonicalized clone path,
    // falling back to node_id when a path is missing (older claims).
    // trace:STORY-637 | ai:claude
    let same_clone = if !holder.clone_path.is_empty() && !ours.clone_path.is_empty() {
        holder.clone_path == ours.clone_path
    } else {
        holder.node_id == ours.node_id
    };
    if same_clone {
        return ClaimDecision::Acquire;
    }
    // Same-host fast path: for a PROCESS-BACKED claim (a long-lived holder
    // whose pid faithfully tracks liveness — e.g. a drain loop, slice 2), a
    // dead pid means the holder crashed/exited → reclaim immediately, exactly
    // like drain_lock's pid probe. A session-lease claim is NOT process-backed
    // (its pid is the ephemeral `session start` shell), so its death is
    // meaningless — only the TTL backstop governs it. trace:STORY-637
    let same_host = !holder.host.is_empty() && holder.host == our_host;
    // BUG-2425: a holder pid recorded in another PID namespace cannot be
    // probed from here, so only the pid probe is skipped — a foreign
    // namespace is not evidence of death. The TTL backstop below still
    // governs: heartbeat expiry is independent evidence.
    // trace:BUG-2425 | ai:claude
    let pid_probe = same_host
        && aida_core::pid_observer::PidObserver::current().can_observe(holder.pid_namespace);
    if holder.process_backed && pid_probe && !is_alive(holder.pid, holder.pid_start_time.as_deref())
    {
        return ClaimDecision::Reclaim {
            stale_reason: format!(
                "holder pid {} on {} is not running",
                holder.pid, holder.host
            ),
        };
    }
    // BUG-1765: a session-lease claim whose holding session is POSITIVELY
    // verified live (same-host probe of the holder clone's own lease table)
    // is live, full stop — the TTL backstop below must not expire it, because
    // no heartbeat ever refreshes a session claim. Gated off `process_backed`
    // (a lock's pid probe above is already exact) and evaluated before the
    // TTL so verified liveness outranks aged-out-ness, never the reverse.
    // trace:BUG-1765 | ai:claude
    if !holder.process_backed && session_live(holder) {
        return ClaimDecision::Refuse {
            holder: Box::new(holder.clone()),
        };
    }
    // Universal TTL backstop (portable across hosts): heartbeat aged out.
    let aged_out = holder
        .heartbeat_age_secs(now)
        .map(|age| age > holder.ttl_secs)
        .unwrap_or(false);
    if aged_out {
        return ClaimDecision::Reclaim {
            stale_reason: format!(
                "holder heartbeat is older than its {}s TTL",
                holder.ttl_secs
            ),
        };
    }
    ClaimDecision::Refuse {
        holder: Box::new(holder.clone()),
    }
}

/// BUG-1764: decide whether a recorded claim is STALE for the purpose of
/// *reporting* it. Returns `Some(reason)` when the claim must not be presented
/// as active, `None` when it is presumed live.
///
/// Every reader of [`list_claims`] must route through this. Before BUG-1764
/// none of them applied any expiry predicate at all, so a claim displayed
/// forever once written: `aida session leases` filtered only on `clone_path`,
/// and `aida status --full` / `aida doctor` / `aida team` took the whole list
/// (measured on one host: 211 claims reported as active, the oldest 93 days
/// past its own 1800s TTL).
///
/// # Why this is TTL-first and not a pid check
///
/// A session lease is **not** [`Claim::process_backed`] — its recorded `pid` is
/// the ephemeral `aida session start` shell, which exits the instant the lease
/// is written, so neither its death nor its survival says anything about the
/// session. The TTL/heartbeat age is therefore the governing signal, and the
/// pid probe can only ever ADD staleness. That ordering is what makes a PID
/// collision harmless: BUG-1764 was filed because a lease recording `pid = 2`
/// (`kthreadd`) or `pid = 202` (a live kworker) looked alive forever, and under
/// a TTL-first predicate no pid value can grant life to an aged-out claim.
///
/// Clause order mirrors [`decide_claim`] so display and reclaim never disagree:
/// a claim this function calls stale is one `decide_claim` would reclaim.
///
/// `is_alive` is injected so every clause is unit-testable without spawning a
/// process — the same shape `decide_claim` uses.
///
/// BUG-1765: `session_live` mirrors [`decide_claim`]'s probe — a session-lease
/// claim whose holding session is positively verified live is reported LIVE
/// even past its TTL (the claim's heartbeat is never refreshed, so TTL age is
/// just claim age). `false` means "no affirmative signal", never "dead": the
/// clauses below then decide unchanged.
// trace:BUG-1764 | ai:claude
// trace:BUG-1765 | ai:claude
pub(crate) fn claim_staleness(
    claim: &Claim,
    now: DateTime<Utc>,
    our_host: &str,
    is_alive: impl Fn(u32, Option<&str>) -> bool,
    session_live: impl Fn(&Claim) -> bool,
) -> Option<String> {
    // Clause 0 (BUG-1765) — a verified-live session outranks TTL age, exactly
    // as in `decide_claim`: a claim this clause spares is one `decide_claim`
    // would refuse to reclaim. trace:BUG-1765 | ai:claude
    if !claim.process_backed && session_live(claim) {
        return None;
    }
    // Clause 1 — the universal TTL backstop, portable across hosts and the only
    // signal that applies to a non-process-backed session lease the probe
    // could not affirm.
    if let Some(age) = claim.heartbeat_age_secs(now) {
        if age > claim.ttl_secs {
            return Some(format!(
                "heartbeat {age}s old, past its {}s TTL",
                claim.ttl_secs
            ));
        }
    }
    // Clause 2 — same-HOST pid evaluation. Gated on `process_backed` for the
    // reason above. Note this is keyed on `host`, NOT `clone_path`: a claim from
    // a different clone on THIS machine is fully probeable against the local
    // process table and must not be excused as unreachable just because its
    // path differs (BUG-1764 clause 3 — all eight leases in the filed
    // measurement were `host = "imac"` queried from `imac`).
    // BUG-2425: as in `decide_claim`, a pid from another PID namespace is
    // not probed (its absence here proves nothing); the TTL clause above
    // already applied. trace:BUG-2425 | ai:claude
    let same_host = !claim.host.is_empty()
        && claim.host == our_host
        && aida_core::pid_observer::PidObserver::current().can_observe(claim.pid_namespace);
    if claim.process_backed && same_host && !is_alive(claim.pid, claim.pid_start_time.as_deref()) {
        return Some(format!(
            "holder pid {} on {} is not running",
            claim.pid, claim.host
        ));
    }
    None
}

/// BUG-1764: the STRICT process-identity probe used by [`claim_staleness`].
///
/// Deliberately *not* `aida_core::liveness::process_identity_is_alive`, which
/// returns `true` when the record carries no `pid_start_time` — the documented
/// TASK-1284 degrade that keeps legacy drain/solo lock holders from being
/// reclaimed merely because their record predates process identities. That
/// degrade is right for reclaim (wrongly reclaiming a live drain is far more
/// destructive than printing a stale row) and wrong for reporting, which is
/// what BUG-1764 clause 2 asks for: an unverifiable claim must not be trusted
/// as live.
///
/// | recorded start | live start (matching format) | verdict |
/// |---|---|---|
/// | (pid not alive) | — | dead |
/// | absent | — | **unverifiable → not live** |
/// | present | unreadable / unparseable | **unverifiable → not live** |
/// | present | differs | dead (the PID-collision case) |
/// | present | equal | alive |
///
/// Use for display and for the opt-in `--prune-stale` clear only. Do NOT reuse
/// as a reclaim predicate for the drain/solo locks.
// trace:BUG-1764 | ai:claude
// trace:BUG-2130 | ai:agy
pub(crate) fn strictly_alive(pid: u32, recorded_start: Option<&str>) -> bool {
    strictly_alive_with(
        pid,
        recorded_start,
        crate::process_probe::pid_is_alive,
        aida_core::liveness::process_start_identity_legacy,
        aida_core::liveness::process_start_identity_exact,
    )
}

/// Injectable core of [`strictly_alive`], so the collision case is reproducible
/// in a unit test without root and without a real pid 2.
// trace:BUG-1764 | ai:claude
// trace:BUG-2130 | ai:agy
pub(crate) fn strictly_alive_with(
    pid: u32,
    recorded_start: Option<&str>,
    is_pid_alive: impl FnOnce(u32) -> bool,
    live_start: impl FnOnce(u32) -> Option<String>,
    live_exact_start: impl FnOnce(u32) -> Option<String>,
) -> bool {
    // No recorded identity → nothing to compare → unverifiable, not live.
    let Some(recorded) = recorded_start else {
        return false;
    };
    aida_core::liveness::process_identity_matches_strict_with(
        pid,
        recorded,
        is_pid_alive,
        live_start,
        live_exact_start,
    )
}

/// BUG-1765: the real verified-live probe for a session-lease claim, injected
/// into [`decide_claim`] / [`claim_staleness`] as `session_live`.
///
/// `true` iff the claim's holder is on THIS host and the holder clone's OWN
/// local lease table (`<clone_path>/.aida/sessions/`) holds a lease for the
/// claim's scope whose state is `Live` or `Dormant` under the exact matrix the
/// local table trusts (`lease_state_for`: worktree exists + live claude + age
/// — BUG-1764 clause 3 established a same-host claim is fully probeable).
/// `Dormant` counts as live because the worktree and lease still stand:
/// reclaiming over a paused session's WIP is the duplicate-work race this
/// registry exists to prevent (`--force` remains the escape hatch).
///
/// Everything else — remote host, empty/missing `clone_path`, no matching
/// lease, `Stale` state — is `false`, which means "no affirmative signal",
/// never "verified dead": the callers' remaining clauses (TTL backstop) then
/// decide unchanged. The probe can only ADD liveness, so a peer that races
/// the gap between the cross-clone claim write and the local lease write
/// cannot insta-reclaim a fresh claim.
// trace:BUG-1765 | ai:claude
pub(crate) fn probe_session_liveness(claim: &Claim, our_host: &str) -> bool {
    // Cheap gates first so the process-table scan only runs when the answer
    // could matter.
    if claim.process_backed || claim.clone_path.is_empty() {
        return false;
    }
    if claim.host.is_empty() || claim.host != our_host {
        return false;
    }
    let live_sessions = crate::process_probe::probe_live_claude_sessions();
    probe_session_liveness_with(claim, our_host, &live_sessions, Utc::now())
}

/// Injectable-clock core of [`probe_session_liveness`]: the caller supplies
/// the live-claude session listing (one process-table scan can serve many
/// claims — see [`partition_claims`]) and `now`.
// trace:BUG-1765 | ai:claude
pub(crate) fn probe_session_liveness_with(
    claim: &Claim,
    our_host: &str,
    live_sessions: &[crate::process_probe::LiveSession],
    now: DateTime<Utc>,
) -> bool {
    probe_session_liveness_memo(claim, our_host, live_sessions, now, &LeaseMemo::default())
}

/// One lease-table read per recorded clone path string, read as main reads it (BUG-2989).
type LeaseMemo = std::cell::RefCell<
    std::collections::HashMap<String, std::rc::Rc<Vec<crate::leases::SessionLease>>>,
>;

fn probe_session_liveness_memo(
    claim: &Claim,
    our_host: &str,
    live_sessions: &[crate::process_probe::LiveSession],
    now: DateTime<Utc>,
    memo: &LeaseMemo,
) -> bool {
    if claim.process_backed || claim.clone_path.is_empty() {
        return false;
    }
    if claim.host.is_empty() || claim.host != our_host {
        return false;
    }
    let clone_root = Path::new(&claim.clone_path);
    if !clone_root.is_dir() {
        return false;
    }
    // Freshest lease matching the claim's scope, case-insensitive — the same
    // selection rule the intra-clone conflict guard uses.
    let leases = std::rc::Rc::clone(
        memo.borrow_mut()
            .entry(claim.clone_path.clone())
            .or_insert_with(|| crate::list_leases(clone_root).into()),
    );
    let Some(lease) = crate::find_scope_lease_conflict(&leases, &claim.scope) else {
        return false;
    };
    // A foreign-namespace lease reads `Unknown`: no affirmative signal, so the
    // claim's TTL backstop still decides. trace:BUG-2425 | ai:claude
    matches!(
        crate::lease_state_for(&lease, live_sessions, now),
        aida_core::liveness::LeaseState::Live | aida_core::liveness::LeaseState::Dormant
    )
}

/// BUG-1764: partition claims into (presumed-live, stale-with-reason) using
/// [`claim_staleness`] and the real strict probe. The single entry point for
/// every reporting surface, so a new reader cannot forget the predicate.
///
/// BUG-1765: the session-liveness probe shares ONE process-table scan across
/// the whole claim list, so `aida session leases` / `status` / `doctor` /
/// `team` inherit verified-live reporting at the cost of a single probe.
// trace:BUG-1764 | ai:claude
// trace:BUG-1765 | ai:claude
pub(crate) fn partition_claims(
    claims: Vec<Claim>,
    now: DateTime<Utc>,
    our_host: &str,
) -> (Vec<Claim>, Vec<(Claim, String)>) {
    // Scan the process table once, and only if some claim could need it
    // (a non-process-backed same-host claim with a clone path to probe).
    let needs_probe = claims.iter().any(|c| {
        !c.process_backed && !c.clone_path.is_empty() && !c.host.is_empty() && c.host == our_host
    });
    let live_sessions = if needs_probe {
        crate::process_probe::probe_live_claude_sessions()
    } else {
        Vec::new()
    };
    let memo = LeaseMemo::default();
    let session_live =
        |c: &Claim| probe_session_liveness_memo(c, our_host, &live_sessions, now, &memo);
    let mut live = Vec::new();
    let mut stale = Vec::new();
    for claim in claims {
        match claim_staleness(&claim, now, our_host, strictly_alive, &session_live) {
            Some(reason) => stale.push((claim, reason)),
            None => live.push(claim),
        }
    }
    (live, stale)
}
/// Sanitize a scope into a safe, collision-resistant filename stem. Lowercases,
/// keeps `[a-z0-9._-]`, maps every other byte to `_`. A trailing FNV-1a hash of
/// the ORIGINAL scope guarantees two scopes that sanitize to the same stem
/// (e.g. `FR/1` vs `FR_1`) still get distinct files — the same distinctness
/// guarantee as `worktree_lease::lease_id_from_agent_id`. trace:STORY-637
pub(crate) fn sanitize_scope(scope: &str) -> String {
    let stem: String = scope
        .chars()
        .map(|c| {
            let l = c.to_ascii_lowercase();
            if l.is_ascii_alphanumeric() || matches!(l, '.' | '-' | '_') {
                l
            } else {
                '_'
            }
        })
        .collect();
    let stem = if stem.is_empty() {
        "scope".to_string()
    } else {
        stem
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in scope.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{stem}-{hash:016x}")
}

/// Best-effort store refresh for a coordination write. An unreachable store
/// keeps the local-only path (`Ok`); a store-sync refusal (hypothesis evidence
/// or allocation claims) is the one failure that stops the write and its
/// publish (`Err`).
// trace:BUG-2162 | ai:claude
// trace:BUG-2017 | ai:claude
fn refresh_store(store_root: &Path, branch: &str) -> Result<std::result::Result<String, String>> {
    use aida_core::git_ops as git;
    let refresh = || {
        let tip = git::fetch_rebase_target(store_root, "origin", branch)?;
        git::pull_rebase_fetched(store_root, &tip)?;
        Ok(tip)
    };
    match refresh() {
        Ok(tip) => Ok(Ok(tip)),
        Err(e)
            if aida_core::git_ops::is_sync_refusal(&e)
                || aida_core::git_ops::is_dirty_store_refusal(&e) =>
        {
            Err(e)
        }
        Err(e) => Ok(Err(e.to_string())),
    }
}

/// Host-side admission drains valid deferred lane writes before pulling.
/// The caller holds the store writer lock through the subsequent refresh.
// trace:BUG-2658 | ai:codex
fn commit_pending_admission_writes(store: &Path) -> Result<()> {
    use aida_core::git_ops as git;
    anyhow::ensure!(
        !git::rebase_in_progress(store),
        "store admission refused: rebase already in progress; resolve or abort it before retrying"
    );
    if git::has_changes_checked(store)? {
        anyhow::ensure!(
            !git::store_commit_deferred_to_host(store),
            "store admission requires a host to commit pending lane writes"
        );
        git::validate_pending_store_commit(store)?;
        git::protect_roster_advisors(store)?;
        git::add_all(store, ".")?;
        git::commit(
            store,
            "chore: commit pending lane store writes before admission",
        )
        .context("could not commit pending lane store writes before admission")?;
    }
    Ok(())
}

/// [`refresh_store`] for a void cleanup path: report a refusal and tell the
/// caller to stop.
fn refresh_store_or_stop(store_root: &Path, branch: &str) -> bool {
    match refresh_store(store_root, branch) {
        Ok(_) => false,
        Err(e) => {
            eprintln!("warning: store coordination update skipped: {e:#}");
            true
        }
    }
}

/// Directory under the store worktree holding the lease claims.
fn leases_dir(store_root: &Path) -> PathBuf {
    store_root.join(LEASES_SUBDIR)
}

/// Path of the claim file for `scope` under the store worktree.
pub(crate) fn claim_path(store_root: &Path, scope: &str) -> PathBuf {
    leases_dir(store_root).join(format!("{}.toml", sanitize_scope(scope)))
}

fn claim_identity(snapshot: &Snapshot, label: &str) -> Result<String> {
    match snapshot.resolve_one(label) {
        Resolution::Hit(key) => Ok(key.0.to_string()),
        Resolution::Unknown => Ok(label.trim().to_ascii_uppercase()),
        Resolution::Ambiguous(reason) => anyhow::bail!("claim identity refused: {reason}"),
    }
}

// Strict implementer discovery uses one committed identity snapshot under the
// existing CAS writer lock. Scan legacy spellings too: changing the filename
// alone would let an origin ID bypass an existing friendly-ID reservation.
// trace:BUG-2586 | ai:codex
fn implementer_claims(
    store_root: &Path,
    scope: &str,
    tip: Option<&str>,
    snapshot: &Snapshot,
) -> Result<Vec<(PathBuf, Claim)>> {
    let identity = |label: &str| claim_identity(snapshot, label);
    let wanted = identity(scope)?;
    let mut holders = Vec::new();
    if let Some(tip) = tip {
        // Rebase may preserve local changes. Require the alias inputs to
        // match the fetched tree before resolving its claim scopes.
        // trace:BUG-2868 | ai:codex
        let inputs = |rev| {
            let paths = ["objects", NODE_ALIASES_REL, RETIRED_IDS_REL];
            let args = ["ls-tree", "-z", rev, "--", paths[0], paths[1], paths[2]];
            read_at_tip(store_root, rev, &args)
        };
        if snapshot.head != tip && inputs(&snapshot.head)? != inputs(tip)? {
            return Ok(holders);
        }
        let dir = format!("{LEASES_SUBDIR}/");
        let args = ["ls-tree", "-z", "--name-only", tip, "--", &dir];
        let entries = read_at_tip(store_root, tip, &args)?;
        for rel in std::str::from_utf8(&entries)?.split_terminator('\0') {
            if Path::new(rel).extension().is_some_and(|ext| ext == "toml") {
                let claim = read_claim_at_tip(store_root, tip, rel)?
                    .with_context(|| format!("invalid shared claim {rel} at {tip}"))?;
                if identity(&claim.scope)? == wanted {
                    holders.push((store_root.join(rel), claim));
                }
            }
        }
        return Ok(holders);
    }
    let entries = match std::fs::read_dir(leases_dir(store_root)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        // Unreadable/malformed evidence cannot establish an empty reservation.
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("could not read shared claim {}", path.display()))?;
        let claim: Claim = toml::from_str(&raw)
            .with_context(|| format!("invalid shared claim {}", path.display()))?;
        if identity(&claim.scope)? == wanted {
            holders.push((path, claim));
        }
    }
    Ok(holders)
}

/// Floor on an unbound claim's heartbeat age before it can be released: 24
/// hours, or three claim TTLs when that is longer.
// trace:BUG-2773 | ai:claude
pub(crate) fn unbound_release_floor_secs(holder: &Claim) -> u64 {
    (24 * 3600).max(holder.ttl_secs.saturating_mul(3))
}

/// Why an unbound (legacy) shared claim stays held here, or `None` when it
/// can be released. Its creator pid is the short-lived `aida session start`
/// process (see [`build_claim`]), so a dead creator is supporting evidence
/// only. Release needs every one of these, and anything that cannot be read
/// retains the claim:
///
/// 1. no lease and no launcher record binds the claim;
/// 2. its heartbeat is older than [`unbound_release_floor_secs`];
/// 3. no session in the holder clone's own registries is on the claim: no
///    session lease for its scope in any state, no lane record naming its
///    claim id, and no unended agent row on its scope. These are read from
///    the registries, never inferred from the process table. A row that only
///    shares the clone path does not count, because the session running the
///    heal is registered in that clone too;
/// 4. the clone is absent, or present with no uncommitted work. Unbound claims
///    name no seat to salvage into, so dirty work retains the claim.
// trace:BUG-2773 | ai:claude
pub(crate) fn unbound_claim_blocker(holder: &Claim, now: DateTime<Utc>) -> Option<String> {
    let describe = |summary: &str, detail: &dyn std::fmt::Display| {
        if holder.checkout_is_primary == Some(false) {
            format!("{summary}: {detail}")
        } else {
            summary.into()
        }
    };
    if holder.lease_id.is_some() {
        return Some("it is bound to a lease".into());
    }
    if holder.process_backed || holder.review_verb {
        return Some("it is a lock or reviewer claim, not an implementer claim".into());
    }
    let host = hostname();
    if holder.host != host {
        return Some(format!(
            "it was recorded on host {}, and only that host can check it",
            holder.host
        ));
    }
    if holder.clone_path.is_empty() {
        return Some("it names no clone".into());
    }
    let Ok(heartbeat) = DateTime::parse_from_rfc3339(&holder.heartbeat_at) else {
        return Some("its heartbeat cannot be read".into());
    };
    let floor = unbound_release_floor_secs(holder);
    let age = now.signed_duration_since(heartbeat).num_seconds();
    if age <= 0 || (age as u64) <= floor {
        return Some(format!(
            "its heartbeat is newer than {} hours",
            floor.div_ceil(3600)
        ));
    }
    if !crate::ownership::reader::local_claim_process_is_dead(
        holder.pid,
        holder.pid_start_time.as_deref(),
        holder.pid_namespace,
    ) {
        return Some("its creator process may still be running".into());
    }
    // A relative or `..`-bearing path would resolve against the healer's cwd,
    // so it is never probed. Every probe below reads the canonical path.
    // trace:BUG-2780 | ai:claude
    let named = Path::new(&holder.clone_path);
    if !named.is_absolute()
        || named.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Some("its clone path is not an absolute, normalized path".into());
    }
    match std::fs::symlink_metadata(named) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("its clone cannot be inspected: {error}")),
        Ok(meta) if !meta.is_dir() => return Some("its clone path is not a directory".into()),
        Ok(_) => {}
    }
    let canonical = match named.canonicalize() {
        Ok(path) => path,
        Err(error) => return Some(format!("its clone path cannot be resolved: {error}")),
    };
    let clone = canonical.as_path();
    match crate::leases::list_leases_strict_all(clone) {
        Err(error) => {
            return Some(describe(
                "its clone's session leases cannot be read",
                &error,
            ))
        }
        Ok(leases) => {
            if let Some(lease) = crate::find_scope_lease_conflict(&leases, &holder.scope) {
                return Some(format!(
                    "its clone still records session lease {} for {}",
                    lease.id, holder.scope
                ));
            }
        }
    }
    // trace:BUG-2780 | ai:claude
    let claim_id = holder
        .claim_id
        .as_deref()
        .filter(|id| !id.trim().is_empty());
    match crate::lane_liveness::lane_record_names_claim(clone, claim_id, &holder.scope) {
        Err(error) => return Some(describe("its clone's lane records cannot be read", &error)),
        Ok(true) => return Some("a lane record in its clone names this claim".into()),
        Ok(false) => {}
    }
    if let Some((_, agent)) = crate::agent_registry::load_active_entries(clone)
        .into_iter()
        .find(|(_, agent)| {
            agent.ended_at.is_none()
                && agent
                    .current_spec
                    .as_deref()
                    .is_some_and(|spec| spec.trim().eq_ignore_ascii_case(holder.scope.trim()))
        })
    {
        return Some(format!(
            "session {} in its clone is registered on {} and has not ended",
            agent.id, holder.scope
        ));
    }
    // trace:BUG-2780 | ai:claude
    match aida_core::git_ops::worktree_dirty_state(clone) {
        aida_core::git_ops::WorktreeDirtyState::Clean => None,
        aida_core::git_ops::WorktreeDirtyState::Dirty => {
            Some("its clone has uncommitted work".into())
        }
        aida_core::git_ops::WorktreeDirtyState::Unknown(cause) => Some(describe(
            "its clone's worktree state cannot be read",
            &cause,
        )),
    }
}

// TTL is only a backstop when BOTH exact local processes are dead. A missing
// lease table is allowed; a missing/mismatched worker record is not.
// trace:BUG-2655 | ai:codex
pub(crate) fn exited_holder_is_dead(holder: &Claim, now: DateTime<Utc>) -> bool {
    // trace:BUG-2773 | ai:claude
    if holder.lease_id.is_none() {
        return unbound_claim_blocker(holder, now).is_none();
    }
    if holder.process_backed
        || holder.review_verb
        || holder.host != hostname()
        || holder.clone_path.is_empty()
        || !crate::ownership::reader::local_claim_process_is_dead(
            holder.pid,
            holder.pid_start_time.as_deref(),
            holder.pid_namespace,
        )
    {
        return false;
    }
    let Ok(heartbeat) = DateTime::parse_from_rfc3339(&holder.heartbeat_at) else {
        return false;
    };
    if now.signed_duration_since(heartbeat).num_seconds() <= 0
        || now.signed_duration_since(heartbeat).num_seconds() as u64 <= holder.ttl_secs
    {
        return false;
    }
    // An older exit stamp cannot override a lease rebound to a live worker.
    let Some(id) = holder.lease_id.as_deref() else {
        return false;
    };
    let lease = match crate::leases::read_exact_lease(Path::new(&holder.clone_path), id) {
        Ok(lease) => lease,
        Err(error) => {
            if holder.checkout_is_primary == Some(false) {
                eprintln!("shared claim retained: cannot read exact lease {id}: {error:#}");
            } else {
                eprintln!("shared claim retained: cannot read exact lease {id}");
            }
            return false;
        }
    };
    if let Some(lease) = lease {
        if !aida_core::pid_observer::PidObserver::current().can_observe(lease.pid_namespace)
            || lease.active_pid.is_some_and(|pid| {
                !crate::ownership::reader::local_claim_process_is_dead(
                    pid,
                    lease.active_pid_start_time.as_deref(),
                    lease.pid_namespace,
                )
            })
        {
            return false;
        }
    } else if crate::lane_liveness::claim_worker_never_recorded(holder) {
        // An admission that failed before its agent spawned leaves no lease
        // and no lane record: there is no worker to wait for. The dead
        // creator and expired heartbeat above are the remaining evidence.
        // trace:BUG-2697 | ai:claude
        return true;
    }
    crate::lane_liveness::claim_worker_has_exited(holder, now)
}

// Never substitute the host checkout for an unknown seat.
// trace:BUG-2655 | ai:codex
fn salvage_exited_claim(holder: &Claim) -> Result<()> {
    let root = Path::new(&holder.clone_path);
    // An unbound claim names no lease and so no seat to salvage. Its release
    // requires a clean or absent clone (`unbound_claim_blocker`), rechecked
    // under the store lock after this call, so no unsaved work is released.
    // trace:BUG-2773 | ai:claude
    let Some(id) = holder.lease_id.as_deref() else {
        return Ok(());
    };
    let tree = match crate::leases::read_exact_lease(root, id)? {
        Some(lease) => lease.worktree_path,
        // No agent ever ran for this generation, so it wrote nothing to
        // salvage. Healing removes only the claim; any seat is kept.
        // trace:BUG-2697 | ai:claude
        None if crate::lane_liveness::claim_worker_never_recorded(holder) => return Ok(()),
        None => crate::lane_liveness::exited_claim_seat(holder)
            .context("cannot establish generation-bound seat; shared claim retained")?,
    };
    // A known seat that is gone has no remaining work; other inspection failures refuse.
    match std::fs::metadata(&tree) {
        Ok(_) => {
            crate::worktree_gc::salvage_worktree_patch_complete(root, &holder.scope, None, &tree)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).context("cannot inspect claim seat; shared claim retained")
        }
    }
    Ok(())
}

// Recheck the complete generation and death evidence under the store lock.
// Salvage precedes deletion; no local lease, worktree or unrelated claim is ended.
// trace:BUG-2655 | ai:codex
pub(crate) fn heal_exited_claim(store_root: &Path, expected: &Claim) -> Result<bool> {
    let branch = aida_core::git_ops::current_branch(store_root)?;
    // trace:BUG-2739 | ai:codex
    eprintln!(
        "Healing shared claim {} (store write lock, refresh and salvage)",
        expected.scope
    );
    let sha =
        aida_core::db::with_store_write_lock_bounded(store_root, || -> Result<Option<String>> {
            if let Err(error) = refresh_store(store_root, &branch)? {
                anyhow::bail!("cannot refresh shared claim: {error}");
            }
            let Some(generation) = &expected.claim_id else {
                return Ok(None);
            };
            if claim_by_generation(store_root, generation)?.as_ref() != Some(expected)
                || !exited_holder_is_dead(expected, Utc::now())
            {
                return Ok(None);
            }
            salvage_exited_claim(expected)?;
            if !exited_holder_is_dead(expected, Utc::now()) {
                return Ok(None);
            }
            if delete_claim_receipt_locked(store_root, expected)? {
                Ok(Some(aida_core::git_ops::head_sha(store_root)?))
            } else {
                Ok(None)
            }
        })
        .map_err(|e| {
            if e.to_string() == "Busy" {
                anyhow::anyhow!(
                    "timed out waiting for store write lock at {}",
                    store_root.display()
                )
            } else {
                e
            }
        })?;
    if let Some(sha) = sha {
        if !aida_core::git_ops::push_exact(store_root, "origin", &sha, &branch)? {
            anyhow::bail!("shared claim released locally; push rejected; run `aida pull`");
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

// Exact-holder death evidence for a bound implementer claim: the claim was
// minted on this host, for this clone, for lease `lease_id`; that exact lease is
// still in this clone's table; and the TASK-1784 probe proves it dead (tree
// gone, owner gone or the caller itself, same host, nothing active on the path).
// Legacy (unbound) claims, other hosts, other clones and a lease that is no
// longer recorded stay Unknown through this predicate. The separate expired,
// exited-worker predicate permits explicit force reclaim without a local lease. trace:BUG-2586 | ai:claude
fn bound_holder_is_dead(holder: &Claim, clone_path: &Path) -> bool {
    let Some(lease_id) = holder.lease_id.as_deref() else {
        return false;
    };
    if holder.host != hostname() || holder.clone_path != canonical_clone_path(clone_path) {
        return false;
    }
    let Some(lease) = crate::leases::read_exact_lease(clone_path, lease_id)
        .ok()
        .flatten()
    else {
        return false;
    };
    let this_host = crate::rel_cards::hostname();
    let (caller_pid, caller_start) = crate::session_start::creator_shell();
    let caller = caller_pid.map(|pid| (pid, caller_start.as_deref()));
    let active = crate::worktree_gc::active_worktree_paths(clone_path);
    let facts = crate::worktree_gc::probe_lease_death_facts(&lease, &this_host, caller, &active);
    crate::worktree_gc::lease_is_dead(&lease, facts)
}

/// The `aida doctor heal stale-leases --id` target for a shared claim, only
/// when that heal would release it here. The single eligibility predicate for
/// the doctor finding, the targeted heal and the admission refusal hint.
// trace:BUG-2773 | ai:claude
pub(crate) fn shared_heal_id(claim: &Claim, now: DateTime<Utc>) -> Option<String> {
    let id = claim.claim_id.as_deref()?;
    exited_holder_is_dead(claim, now).then(|| format!("shared-{id}"))
}

// trace:TASK-DBA5AEFA4A8F4B11AE8F4609AC7DD19A-019 | ai:codex
pub(crate) fn holder_checkout(holder: &Claim) -> String {
    let host = &holder.host;
    let host = if host.trim().is_empty() { "?" } else { host };
    match holder.checkout_is_primary {
        Some(true) => {
            format!("claimed from the primary checkout on {host} (not a seat; never delete it)")
        }
        Some(false) => format!("claimed from a seat on {host}, seat={}", holder.clone_path),
        None => format!("claimed from a checkout on {host} (kind unknown; never delete it)"),
    }
}

fn refusal_claim_location<'a>(holder: &Claim, path: &'a Path) -> std::path::Display<'a> {
    if holder.checkout_is_primary == Some(false) {
        path.display()
    } else {
        // The store itself can live inside the holder's checkout.
        Path::new(path.file_name().unwrap_or_default()).display()
    }
}

// A holder without exact death evidence retains Unknown. Legacy claims carry
// no lease binding at all; bound claims name the lease they were minted for.
// trace:BUG-2586 | ai:codex
pub(crate) fn implementer_next_step(holder: &Claim) -> String {
    next_step_at(holder, Utc::now())
}

fn next_step_at(holder: &Claim, now: DateTime<Utc>) -> String {
    // Prescribe the heal only when the heal path would accept it.
    // trace:BUG-2773 | ai:claude
    match shared_heal_id(holder, now) {
        Some(id) => format!(
            "release this expired exited holder with \
             `aida doctor heal stale-leases --id {id} --yes`"
        ),
        None if holder.host != hostname() => format!(
            "on host {}, heal the holder only if `aida doctor check leases` lists it",
            holder.host
        ),
        None if holder.lease_id.is_none() => format!(
            "the holder is not eligible for `aida doctor heal stale-leases` because {}",
            unbound_claim_blocker(holder, now)
                .unwrap_or_else(|| "its state changed during the check".into())
        ),
        None => heal_wait(holder, now).unwrap_or_else(|| NOT_ELIGIBLE.into()),
    }
}

const NOT_ELIGIBLE: &str = "the holder is not eligible for `aida doctor heal stale-leases` \
                            (it needs an expired heartbeat and a dead creator)";

/// When the heal takes the claim (age above `ttl_secs`), rounded up, while ahead.
// trace:BUG-3000 | ai:claude
fn heal_wait(holder: &Claim, now: DateTime<Utc>) -> Option<String> {
    use chrono::{DurationRound, TimeDelta};
    let heartbeat = DateTime::parse_from_rfc3339(&holder.heartbeat_at).ok()?;
    let ttl = TimeDelta::try_seconds(i64::try_from(holder.ttl_secs).ok()?.checked_add(1)?)?;
    let release = heartbeat.to_utc().checked_add_signed(ttl)?;
    (release > now).then_some(())?;
    let (minute, before) = (TimeDelta::minutes(1), release - TimeDelta::nanoseconds(1));
    let floor = before.duration_trunc(minute).ok()?;
    let shown = floor.checked_add_signed(minute)?;
    let left = shown - now;
    let n = left.num_minutes() + i64::from(left > TimeDelta::minutes(left.num_minutes()));
    let at = shown.with_timezone(&chrono::Local).format("%H:%M");
    Some(format!(
        "{NOT_ELIGIBLE}; its heartbeat expires at {at} (in {} min), run `aida doctor check leases` \
         after that: it lists the claim if it can be released then",
        n.max(1)
    ))
}

fn implementer_refusal(scope: &str, holder: &Claim, path: &Path) -> String {
    let checkout = holder_checkout(holder);
    let next = implementer_next_step(holder);
    format!(
        "implementer admission refused for `{scope}`: holder state Unknown; \
         host={}, worker PID=unknown, lease={}, launcher=unbound, agent={}, {checkout}, \
         invocation={}, creator PID={} (not worker evidence). Shared claim: {}. \
         --force-claim requires positive death evidence for the exact holder. \
         Inspect `aida doctor check leases`; {next}",
        holder.host,
        holder.lease_id.as_deref().unwrap_or("unbound"),
        holder.agent,
        holder.claim_id.as_deref().unwrap_or("legacy-unbound"),
        holder.pid,
        refusal_claim_location(holder, path),
    )
}

// trace:BUG-2845 | ai:codex
fn local_checkout_is_primary(root: &Path) -> Option<bool> {
    if aida_core::seat_clone_detect::seat_clone_root(root).is_some() {
        return Some(false);
    }
    let git = root.join(".git");
    if git.is_dir() {
        return Some(true);
    }
    // Only a linked worktree's metadata proves a seat. A separate Git directory,
    // a submodule or an unreadable pointer stays unknown.
    // trace:BUG-2855 | ai:claude
    let pointer = std::fs::read_to_string(&git).ok()?;
    let target = root.join(
        pointer
            .strip_prefix("gitdir: ")?
            .trim_end_matches(['\n', '\r']),
    );
    let in_worktrees = target.parent()?.file_name()? == "worktrees";
    (in_worktrees && target.join("commondir").is_file()).then_some(false)
}

/// Read + parse a claim file, if present and well-formed. A missing file or a
/// parse error both yield `None` — a corrupt claim must never wedge a lease
/// (treated as "no claim", i.e. reclaimable). trace:STORY-637
pub(crate) fn read_claim(path: &Path) -> Option<Claim> {
    parse_claim(&std::fs::read(path).ok()?)
}

fn parse_claim(raw: &[u8]) -> Option<Claim> {
    toml::from_str(std::str::from_utf8(raw).ok()?).ok()
}

/// Best-effort host name (informational; drives the same-host pid fast path).
///
/// `AIDA_HOST_OVERRIDE` (test hook) takes precedence when set non-empty: it lets
/// the multi-clone harness simulate two DISTINCT hosts on one machine so the
/// cross-host TTL/heartbeat path (where pid liveness is meaningless) can be
/// exercised without a second physical machine. Production never sets it.
/// trace:STORY-642 | ai:claude
pub(crate) fn hostname() -> String {
    if let Ok(h) = std::env::var("AIDA_HOST_OVERRIDE") {
        if !h.is_empty() {
            return h;
        }
    }
    sysinfo::System::host_name().unwrap_or_default()
}

/// Canonicalize a clone path to a stable string for the claim's clone-identity
/// field, so the holder's claim and ours compare equal regardless of symlinks
/// or `.`/`..` segments. Falls back to the lexical path when canonicalize fails
/// (e.g. the path is being created).
pub(crate) fn canonical_clone_path(clone_path: &Path) -> String {
    clone_path
        .canonicalize()
        .unwrap_or_else(|_| clone_path.to_path_buf())
        .display()
        .to_string()
}

/// Resolve this clone's node id. The clone's WORK binding wins (the same
/// rule as `allocation_authority::clone_node_id`). Without one: two clones sharing one store inherit the same
/// `node_id` in the store worktree's `.aida/node.toml` (it rides the branch),
/// so that is NOT a per-clone discriminator — the authoritative per-clone id is
/// the `registry/nodes.toml` entry keyed by `clone_path`. Look that up first,
/// falling back to the store node.toml, then `"1"`. Used only for a human-
/// readable label; clone-identity comparisons key off `clone_path`.
/// trace:STORY-637 | ai:claude
fn node_id_for_clone(store_root: &Path, clone_path: &Path) -> String {
    // The clone's WORK binding lives in its own git common dir, so it is
    // per-clone already and outranks every shared-store guess: a clone whose
    // legacy node was retired must not keep stamping the retired id.
    // trace:BUG-2378 | ai:claude
    // An unreadable binding is not "no binding": the fallbacks below may
    // name a retired node, so say so rather than stamp it silently.
    match aida_core::work_binding::load(store_root) {
        Ok(Some(binding)) => return binding.node_id,
        Ok(None) => {}
        Err(e) => eprintln!(
            "warning: could not read this clone's node binding ({e:#}); \
             the lease names the node from the shared store, which may be a retired node"
        ),
    }
    let canon = canonical_clone_path(clone_path);
    let registry_path = store_root.join("registry").join("nodes.toml");
    if let Ok(registry) = aida_core::NodeRegistry::load(&registry_path) {
        for node in &registry.nodes {
            if let Some(p) = &node.clone_path {
                let np = p
                    .canonicalize()
                    .unwrap_or_else(|_| p.clone())
                    .display()
                    .to_string();
                if np == canon {
                    return node.id.clone();
                }
            }
        }
    }
    let node_config_path = store_root.join(".aida").join("node.toml");
    aida_core::NodeConfig::load(&node_config_path)
        .map(|c| c.node_id)
        .unwrap_or_else(|_| "1".to_string())
}

/// Build the claim we want to write for `scope`. `clone_path` is the project
/// root (the parent of the store worktree); `agent` is best-effort role/agent
/// context for the refusal message.
fn build_claim(
    store_root: &Path,
    scope: &str,
    clone_path: &Path,
    agent: &str,
    review_verb: bool,
) -> Claim {
    let now = Utc::now().to_rfc3339();
    let root = clone_path.canonicalize().ok();
    Claim {
        pid_namespace: crate::agent_registry::current_pid_namespace(),
        claim_id: Some(uuid::Uuid::new_v4().to_string()),
        scope: scope.to_string(),
        node_id: node_id_for_clone(store_root, clone_path),
        clone_path: root.as_deref().unwrap_or(clone_path).display().to_string(),
        checkout_is_primary: root.as_deref().and_then(local_checkout_is_primary),
        host: hostname(),
        pid: std::process::id(),
        pid_start_time: aida_core::liveness::process_start_identity(std::process::id()),
        agent: agent.to_string(),
        started_at: now.clone(),
        // Slice 1: heartbeat == started_at. Slice 2 refreshes periodically.
        heartbeat_at: now,
        ttl_secs: DEFAULT_TTL_SECS,
        // A session lease is worktree-backed, not process-backed: the pid above
        // is the ephemeral `aida session start` shell that exits immediately, so
        // it must NOT drive same-host reclaim. The same-host session probe
        // (BUG-1765), the TTL backstop, an explicit `aida session end` release,
        // or `--force` govern it instead. Drain/solo claims set this `true`.
        // trace:STORY-637
        process_backed: false,
        review_verb,
        // trace:STORY-711 | ai:claude — not wired yet; see the field doc.
        authorized_by: None,
        lease_id: None,
    }
}

/// Outcome of [`acquire_claim_receipted`], so the call site can print the right note.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AcquireOutcome {
    /// Claimed cleanly (no prior claim, or our own clone re-claiming).
    Acquired,
    /// Reclaimed a stale/dead foreign claim. Carries the reason for a note.
    Reclaimed(String),
    /// Cross-clone coordination was unavailable (no remote / store unreachable);
    /// the call site proceeded local-only. Carries a one-line reason to WARN.
    Unavailable(String),
}

/// Acquire a cross-clone lease claim for `scope` on the shared store.
///
/// `store_root` is the `.aida-store` worktree; `clone_path` the project root.
/// `force` short-circuits the decision to acquire (the `--force` / `--force-claim`
/// escape). On a live foreign claim, returns `Err` whose message names the
/// holder (host / clone_path / agent / age) and the recovery paths.
///
/// **Best-effort:** with no `origin` remote, or if the store can't be reached,
/// returns `Ok(AcquireOutcome::Unavailable(..))` rather than erroring — the
/// caller WARNs and proceeds local-only. trace:STORY-637 | ai:claude
// Legacy test entrypoint; production retains the acquisition receipt.
// trace:BUG-2188 | ai:codex
#[cfg(test)]
pub(crate) fn acquire_claim(
    store_root: &Path,
    scope: &str,
    clone_path: &Path,
    agent: &str,
    review_verb: bool,
    force: bool,
) -> Result<AcquireOutcome> {
    acquire_claim_receipted(store_root, scope, clone_path, agent, review_verb, force)
        .map(|(outcome, _)| outcome)
}

// trace:BUG-2188 | ai:codex
pub(crate) fn acquire_claim_receipted(
    store_root: &Path,
    scope: &str,
    clone_path: &Path,
    agent: &str,
    review_verb: bool,
    force: bool,
) -> Result<(AcquireOutcome, Option<Claim>)> {
    acquire_claim_bound(
        store_root,
        scope,
        clone_path,
        agent,
        review_verb,
        force,
        None,
    )
}

/// [`acquire_claim_receipted`] that records the exact local lease id the
/// implementer claim is minted for, so recovery can later prove that exact
/// holder dead. Reviewer claims are never bound. trace:BUG-2586 | ai:claude
pub(crate) fn acquire_claim_bound(
    store_root: &Path,
    scope: &str,
    clone_path: &Path,
    agent: &str,
    review_verb: bool,
    force: bool,
    lease_id: Option<&str>,
) -> Result<(AcquireOutcome, Option<Claim>)> {
    if !store_root.exists() {
        return Ok((
            AcquireOutcome::Unavailable("no .aida-store worktree attached".to_string()),
            None,
        ));
    }
    // A legacy directory-backed store can sit inside the code repository.
    // Git discovery there inherits the CODE origin, not a shared store origin.
    // Do not refresh that repository or treat it as the claim registry.
    // Legacy file-backed stores cannot contain `.git`: probing beneath the
    // file returns ENOTDIR rather than a missing entry. Leave them local-only
    // too, so ordinary lease safety checks still run (including reviewers).
    // Linked store worktrees have their own `.git` file and remain admitted.
    // trace:BUG-2586 | ai:codex
    if !std::fs::metadata(store_root)?.is_dir() || !store_root.join(".git").try_exists()? {
        return Ok((
            AcquireOutcome::Unavailable("no git-canonical store attached".to_string()),
            None,
        ));
    }
    // Cross-clone coordination only matters when clones SHARE a remote store.
    // A solo clone (no origin) has nothing to coordinate against — proceed.
    if !aida_core::git_ops::has_remote(store_root, "origin") {
        return Ok((
            AcquireOutcome::Unavailable("store has no origin remote (solo clone)".to_string()),
            None,
        ));
    }
    let branch =
        aida_core::git_ops::current_branch(store_root).unwrap_or_else(|_| "aida-store".to_string());
    let ours = Claim {
        lease_id: lease_id.filter(|_| !review_verb).map(str::to_string),
        ..build_claim(store_root, scope, clone_path, agent, review_verb)
    };
    let our_host = ours.host.clone();
    let path = claim_path(store_root, scope);
    let mut failed = crate::claim_record::FailedAcquisition {
        root: clone_path,
        store: store_root,
        committed: None,
    };

    for attempt in 0..MAX_CAS_RETRIES {
        let (outcome, committed, written, adopted, commit_sha) =
            aida_core::db::with_store_write_lock(store_root, || {
                // Keep refresh, decision and write under main's shared writer lock.
                // trace:BUG-2188 | ai:codex
                // Lanes defer Git writes to the host. Drain their pending writes
                // before admission refresh, in this same writer transaction so
                // another lane cannot dirty the tree between commit and pull.
                // trace:BUG-2658 | ai:codex
                commit_pending_admission_writes(store_root)?;
                let mut checks = 0;
                let (holders, snapshot) = loop {
                    let tip = match refresh_store(store_root, &branch)? {
                        Ok(tip) => tip,
                        Err(e) => {
                            anyhow::ensure!(checks == 0, "cannot refetch moving origin: {e}");
                            let outcome =
                                AcquireOutcome::Unavailable(format!("store unreachable ({e})"));
                            return Ok((outcome, false, None, false, None));
                        }
                    };
                    if review_verb {
                        break (Vec::new(), None);
                    }
                    let snapshot = Snapshot::of_store(store_root)
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                    let holders = implementer_claims(store_root, scope, None, &snapshot)?;
                    let [(held_path, holder)] = holders.as_slice() else {
                        break (holders, Some(snapshot));
                    };
                    if attempt == 0
                        || *held_path != path
                        || ours.lease_id.is_none()
                        || holder.lease_id != ours.lease_id
                        || holder.claim_id != ours.claim_id
                    {
                        break (holders, Some(snapshot));
                    }
                    // trace:BUG-2868 | ai:codex
                    let own =
                        implementer_claims(store_root, scope, Some(&tip), &snapshot)? == holders;
                    let advertised = aida_core::git_ops::remote_branch_head_sha_checked(
                        store_root, "origin", &branch,
                    )?
                    .context("origin store branch vanished during claim retry")?;
                    if advertised == tip {
                        if !own {
                            break (holders, Some(snapshot));
                        }
                        eprintln!("origin already had this launch's own claim");
                        let outcome = AcquireOutcome::Acquired;
                        return Ok((outcome, false, Some(holder.clone()), false, None));
                    }
                    checks += 1;
                    anyhow::ensure!(checks < 3, "origin kept moving during claim retry");
                };
                // Implementers never bypass admission via force, orchestration,
                // clone equality or TTL alone. Exact local lease death remains
                // sufficient; force also accepts expired claims with a dead
                // creator and an exited exact worker (BUG-2655).
                // Reviewer admission keeps its existing policy.
                // trace:BUG-2586 | ai:codex ai:claude
                let mut replaced: Vec<(PathBuf, Claim)> = Vec::new();
                let mut ended = Vec::new();
                if let Some(snapshot) = snapshot {
                    let wanted = claim_identity(&snapshot, scope)?;
                    let same_spec = |label: &str| {
                        // trace:BUG-2970 | ai:codex
                        let same_id = aida_core::id_identity::same_id(label, scope);
                        match snapshot.resolve_one(label) {
                            Resolution::Hit(key) => Ok(same_id || key.0.to_string() == wanted),
                            Resolution::Ambiguous(reason) => {
                                anyhow::bail!("claim identity refused: {reason}")
                            }
                            Resolution::Unknown => {
                                let label = label.trim().to_ascii_uppercase();
                                // PR-N and MR-N are review scopes. trace:BUG-2970 | ai:claude
                                let is_review_scope =
                                    crate::session_start::parse_review_scope(&label).is_some();
                                let is_spec_id =
                                    crate::pr_lookup::looks_like_canonical_spec_id(&label);
                                Ok(same_id || (is_spec_id && !is_review_scope))
                            }
                        }
                    };
                    for (held_path, holder) in holders {
                        if !bound_holder_is_dead(&holder, clone_path)
                            && !(force && exited_holder_is_dead(&holder, Utc::now()))
                        {
                            let mut mismatch = None;
                            match crate::claim_record::ended_here(
                                clone_path,
                                &holder,
                                same_spec,
                                &mut mismatch,
                            ) {
                                Ok(true) => {
                                    ended.push(holder.lease_id.clone().unwrap_or_default());
                                    replaced.push((held_path, holder));
                                    continue;
                                }
                                result => {
                                    let detail = match result {
                                        Err(error) => {
                                            format!(". Claim record check refused: {error:#}.")
                                        }
                                        _ => mismatch.map_or_else(String::new, |field| {
                                            format!(". Claim record mismatch: {field}.")
                                        }),
                                    };
                                    anyhow::bail!(
                                        "{}{detail}",
                                        implementer_refusal(scope, &holder, &held_path)
                                    );
                                }
                            }
                        }
                        salvage_exited_claim(&holder)?;
                        anyhow::ensure!(
                            bound_holder_is_dead(&holder, clone_path)
                                || (force && exited_holder_is_dead(&holder, Utc::now())),
                            "holder changed during salvage"
                        );
                        replaced.push((held_path, holder));
                    }
                }
                // Step 2: decide against the freshly-pulled claim.
                let existing = read_claim(&path);
                // A same-clone re-claim refreshes started_at/heartbeat/pid/
                // session/agent (the TTL and BUG-1765 liveness probe read
                // them) but keeps the existing claim_id: the claim is adopted,
                // so it never yields a rollback receipt. A replaced dead
                // holder is never adopted: this invocation owns a fresh
                // identity and its rollback receipt. trace:BUG-2586 | ai:claude
                // trace:BUG-2188 | ai:claude
                let adopted_id = existing
                    .as_ref()
                    .filter(|_| replaced.is_empty())
                    .filter(|c| c.clone_path == ours.clone_path)
                    .map(|c| c.claim_id.clone());
                let adopted = adopted_id.is_some();
                let mine = Claim {
                    pid_namespace: crate::agent_registry::current_pid_namespace(),
                    claim_id: adopted_id.unwrap_or_else(|| ours.claim_id.clone()),
                    ..ours.clone()
                };
                // Alias spellings of a replaced holder leave the registry with it.
                // trace:BUG-2586 | ai:claude
                let mut removed_rels = Vec::new();
                for (held_path, _) in replaced.iter().filter(|(p, _)| *p != path) {
                    std::fs::remove_file(held_path).with_context(|| {
                        format!("could not remove dead claim {}", held_path.display())
                    })?;
                    if let Some(name) = held_path.file_name().and_then(|n| n.to_str()) {
                        removed_rels.push(format!("{LEASES_SUBDIR}/{name}"));
                    }
                }
                let outcome_note = if !ended.is_empty() {
                    let mut note = format!(
                        "this clone's session with lease {} has ended",
                        ended.join(", ")
                    );
                    if ended.len() != replaced.len() {
                        note.push_str("; other replaced holders are positively dead");
                    }
                    Some(note)
                } else if !replaced.is_empty() {
                    let leases: Vec<&str> = replaced
                        .iter()
                        .filter_map(|(_, h)| h.lease_id.as_deref())
                        .collect();
                    Some(format!(
                        "the claim's own lease {} is positively dead on this host",
                        leases.join(", ")
                    ))
                } else if force {
                    // --force: skip the decision, but still report what we overrode.
                    existing
                        .as_ref()
                        .filter(|h| h.node_id != ours.node_id)
                        .map(|h| {
                            format!("--force overriding {}'s claim ({})", h.host, h.clone_path)
                        })
                } else {
                    match decide_claim(
                        existing.as_ref(),
                        &ours,
                        Utc::now(),
                        &our_host,
                        crate::process_probe::process_identity_is_alive,
                        // BUG-1765: a same-host holder whose session is verifiably
                        // live keeps its claim past the TTL. trace:BUG-1765 | ai:claude
                        |c: &Claim| probe_session_liveness(c, &our_host),
                    ) {
                        ClaimDecision::Refuse { holder } => {
                            anyhow::bail!("{}", refusal_message(scope, &holder, &path));
                        }
                        ClaimDecision::Acquire => None,
                        ClaimDecision::Reclaim { stale_reason } => Some(stale_reason),
                    }
                };

                // Step 3: write our claim, commit, push. On non-ff → pull + retry.
                std::fs::create_dir_all(leases_dir(store_root)).ok();
                let toml = toml::to_string_pretty(&mine)
                    .map_err(|e| anyhow::anyhow!("could not serialize lease claim: {e}"))?;
                std::fs::write(&path, toml).map_err(|e| {
                    anyhow::anyhow!("could not write lease claim {}: {e}", path.display())
                })?;

                let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(scope));
                let mut staged: Vec<&str> = vec![&rel];
                staged.extend(removed_rels.iter().map(String::as_str));
                aida_core::git_ops::add(store_root, &staged)?;
                let msg = format!(
                    "chore(coordination): claim lease {scope} (node {})",
                    ours.node_id
                );
                // `commit` returns Ok(false) for "nothing to commit" — treat as a
                // successful no-op (our claim already matched what was on disk).
                // Preserve main's error cleanup; a failed commit supplies no receipt.
                let committed = match aida_core::git_ops::commit(store_root, &msg) {
                    Ok(committed) => committed,
                    Err(error) => {
                        let _ = aida_core::git_ops::host_git_command(store_root)
                            .args(["reset", "-q", "HEAD", "--"])
                            .args(&staged)
                            .status();
                        // Restore any removed alias spelling of the dead holder.
                        // trace:BUG-2586 | ai:claude
                        if !removed_rels.is_empty() {
                            let _ = aida_core::git_ops::host_git_command(store_root)
                                .args(["checkout", "-q", "HEAD", "--"])
                                .args(&removed_rels)
                                .status();
                        }
                        return Err(error);
                    }
                };
                if committed || adopted {
                    failed.committed = (!adopted).then(|| mine.clone());
                }
                let outcome = match outcome_note {
                    Some(reason) => AcquireOutcome::Reclaimed(reason),
                    None => AcquireOutcome::Acquired,
                };
                Ok((
                    outcome,
                    committed,
                    Some(mine),
                    adopted,
                    Some(aida_core::git_ops::head_sha(store_root)?),
                ))
            })?;
        let receipt = written.clone().filter(|_| !adopted);
        if !committed {
            failed.committed = None;
            return Ok((outcome, receipt));
        }
        let written = written.context("missing written claim identity")?;

        let committed_sha = commit_sha
            .as_deref()
            .context("missing claim commit identity")?;
        let held = |error| {
            held_claim_message(
                error,
                store_root,
                committed_sha,
                &path,
                &written,
                &format!("lease {scope}"),
            )
        };
        match aida_core::git_ops::push_exact(store_root, "origin", committed_sha, &branch) {
            Ok(true) => {
                failed.committed = None;
                return Ok((outcome, receipt));
            }
            Ok(false) => {
                // Take back the claim before retrying. A refused rollback ends the loop.
                drop_unpushed_claim_commit(store_root, committed_sha, &written).map_err(held)?;
                continue;
            }
            Err(e) => {
                // Push errored for a non-contention reason (network mid-flight).
                // Roll back our commit and proceed local-only rather than wedge:
                // a rollback that cannot complete is reported, never fatal.
                // trace:TASK-1955 | ai:claude (TASK-2069)
                if let Err(rollback) =
                    drop_unpushed_claim_commit(store_root, committed_sha, &written)
                {
                    let kept = held(rollback);
                    eprintln!("warning: the unpushed lease claim commit was kept: {kept:#}");
                }
                failed.committed = None;
                return Ok((
                    AcquireOutcome::Unavailable(format!("could not push lease claim ({e})")),
                    // The remote may have accepted before the connection failed.
                    // Retain the exact identity for later conditional cleanup.
                    receipt,
                ));
            }
        }
    }

    anyhow::bail!(
        "could not claim lease for `{scope}` after {MAX_CAS_RETRIES} attempts — \
         too much contention on the shared lease registry"
    )
}

// A failed acquisition may precede the local session or lock guard.
// Undo the local claim commit only after saving edits and checking its contents.
// trace:BUG-3085 | ai:codex
fn held_claim_message(
    error: anyhow::Error,
    store: &Path,
    sha: &str,
    path: &Path,
    expected: &Claim,
    scope: &str,
) -> anyhow::Error {
    // Bounded and without waiting: a pipe in its place must not hold up the error.
    let raw = crate::gate::dispatch_io::read_bounded_regular_file(path, 64 * 1024, false);
    if raw.ok().and_then(|raw| parse_claim(&raw)).as_ref() != Some(expected) {
        return error;
    }
    let root = aida_core::work_binding::shell_quote(&store.to_string_lossy());
    error.context(format!("the local store still shows {scope} as held. Save your edits and check the commit, then run `git -C {root} revert --no-edit {sha}` to undo it"))
}

// Drop this acquisition's own unpushed claim commit after a rejected or
// failed push. `push_exact` runs outside the store write lock, so another
// writer in this clone may have committed on top meanwhile: then our commit
// is rebased out from under the newer HEAD (TASK-1981's rule), keeping the
// peer's commit. The strict identity check still applies when HEAD is ours.
// trace:TASK-1955 | ai:claude (TASK-2069)
// The HEAD read and the rollback it selects run under one (re-entrant) store
// write lock, so no writer can commit between the decision and the reset.
// trace:TASK-1955 | ai:claude (TASK-2069, PR-2809 r1)
fn drop_unpushed_claim_commit(store_root: &Path, claim_sha: &str, expected: &Claim) -> Result<()> {
    aida_core::db::with_store_write_lock(store_root, || {
        if aida_core::git_ops::head_sha(store_root)? == claim_sha {
            return rollback_claim_commit(store_root, claim_sha, expected);
        }
        aida_core::git_ops::rollback_commit_if_head_matches(store_root, claim_sha)?;
        // `Ok(false)` also covers "nothing removed": the claim commit was
        // rewritten by a peer's rebase (no longer an ancestor), or the replay
        // conflicted and was aborted. Verify the claim really left the store.
        // trace:TASK-1955 | ai:claude (TASK-2101)
        anyhow::ensure!(
            read_claim(&claim_path(store_root, &expected.scope)).as_ref() != Some(expected),
            "the unpushed claim commit {} for {} was not dropped (a rebase rewrote it, or \
             removing it conflicted with a later commit); the claim is still in the local \
             store. Inspect `aida session leases --all` and the store history",
            &claim_sha[..claim_sha.len().min(10)],
            expected.scope
        );
        Ok(())
    })
}

// Drop only the exact clean commit this acquisition just made. A concurrent
// local writer or changed claim requires recovery, never a blanket HEAD~1 reset.
// trace:BUG-2188 | ai:codex
fn rollback_claim_commit(store_root: &Path, expected_head: &str, expected: &Claim) -> Result<()> {
    aida_core::db::with_store_write_lock(store_root, || {
        let path = claim_path(store_root, &expected.scope);
        let rel = path.strip_prefix(store_root)?;
        anyhow::ensure!(aida_core::git_ops::head_sha(store_root)? == expected_head
            && read_claim(&path).as_ref() == Some(expected),
            "claim rollback identity changed at {}; inspect `aida session leases --all` and the store history", rel.display());
        if aida_core::git_ops::has_changes_checked(store_root)? {
            let root = aida_core::work_binding::shell_quote(&store_root.to_string_lossy());
            return Err(aida_core::git_ops::DirtyStoreRefusal(format!(
                "claim rollback stopped because the store has other uncommitted changes; `git -C {root} status` shows them. They and local commit {} are both still there. The claim file is {}",
                &expected_head[..10], rel.display()
            )).into());
        }
        aida_core::git_ops::rollback_commit_if_head_matches(store_root, expected_head)?;
        Ok(())
    })
}

/// Compare-and-delete only this invocation's persisted identity. Legacy and
/// adopted claims never produce a rollback receipt.
// trace:BUG-2188 | ai:codex
pub(crate) fn release_claim_receipt(store_root: &Path, expected: &Claim) -> Result<bool> {
    let branch = aida_core::git_ops::current_branch(store_root)?;
    let committed_sha = aida_core::db::with_store_write_lock(store_root, || {
        if let Err(error) = refresh_store(store_root, &branch)? {
            anyhow::bail!("cannot refresh claim before rollback: {error}");
        }
        if delete_claim_receipt_locked(store_root, expected)? {
            Ok(Some(aida_core::git_ops::head_sha(store_root)?))
        } else {
            Ok(None)
        }
    })?;
    if let Some(sha) = committed_sha {
        if !aida_core::git_ops::push_exact(store_root, "origin", &sha, &branch)? {
            anyhow::bail!("claim rollback committed locally; push rejected; run `aida pull` and inspect the shared claim");
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

// trace:BUG-2188 | ai:codex
fn delete_claim_receipt_locked(store_root: &Path, expected: &Claim) -> Result<bool> {
    let path = claim_path(store_root, &expected.scope);
    let Some(current) = read_claim(&path) else {
        return Ok(false);
    };
    if expected.claim_id.is_none() || current.claim_id != expected.claim_id || current != *expected
    {
        return Ok(false);
    }
    std::fs::remove_file(&path)?;
    let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(&expected.scope));
    aida_core::git_ops::add(store_root, &[&rel])?;
    aida_core::git_ops::commit(
        store_root,
        &format!("chore(coordination): rollback lease {}", expected.scope),
    )?;
    Ok(true)
}

/// Compose the refusal message naming the holder, mirroring `drain_lock`'s.
fn refusal_message(scope: &str, holder: &Claim, path: &Path) -> String {
    let age = DateTime::parse_from_rfc3339(&holder.started_at)
        .ok()
        .map(|t| {
            let secs = Utc::now()
                .signed_duration_since(t.with_timezone(&Utc))
                .num_seconds()
                .max(0);
            format!("{secs}s ago")
        })
        .unwrap_or_else(|| holder.started_at.clone());
    let agent = if holder.agent.is_empty() {
        String::new()
    } else {
        format!(", agent `{}`", holder.agent)
    };
    format!(
        "`{scope}` is already leased ({}{agent}, started {age}).\n  \
         The holder is actively working it — wait for it to finish, or pass --force to \
         override (you are then responsible for avoiding double-work).\n  \
         Shared claim: {}",
        holder_checkout(holder),
        refusal_claim_location(holder, path),
    )
}

// trace:BUG-2868 | ai:codex
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReleaseClaimOutcome {
    NoNotice,
    OtherLease,
    OtherClone,
}

/// Release a cross-clone lease claim for `scope`: delete the file, commit, push.
///
/// Best-effort by design — staleness (pid / TTL) guarantees a crashed holder's
/// claim is always eventually reclaimable, so a failed release never deadlocks.
/// Checks the clone and ending lease before deleting a bound claim.
pub(crate) fn release_claim(
    store_root: &Path,
    scope: &str,
    clone_path: &Path,
    lease_id: &str,
) -> ReleaseClaimOutcome {
    use ReleaseClaimOutcome::*;
    if !store_root.exists() || !aida_core::git_ops::has_remote(store_root, "origin") {
        return NoNotice;
    }
    let path = claim_path(store_root, scope);
    let our_clone = canonical_clone_path(clone_path);
    match read_claim(&path) {
        Some(claim) if !claim.clone_path.is_empty() && claim.clone_path != our_clone => {
            return OtherClone;
        }
        None if !path.exists() => return NoNotice,
        _ => {}
    }
    let mut outcome = NoNotice;
    let mut may_release = || match read_claim(&path) {
        Some(claim) if claim.lease_id.as_deref().is_some_and(|id| id != lease_id) => {
            outcome = OtherLease;
            false
        }
        Some(claim)
            if claim.clone_path == our_clone
                || (claim.lease_id.is_none() && claim.clone_path.is_empty()) =>
        {
            true
        }
        Some(_) => {
            outcome = OtherClone;
            false
        }
        None => path.exists(),
    };
    let branch =
        aida_core::git_ops::current_branch(store_root).unwrap_or_else(|_| "aida-store".to_string());
    // trace:TASK-1930 | ai:agy
    let committed_sha =
        aida_core::db::with_store_write_lock(store_root, || -> Result<Option<String>> {
            // Best-effort pull so the delete applies on top of the latest store.
            if refresh_store_or_stop(store_root, &branch) {
                return Ok(None);
            }
            // Re-check ownership after refresh_store so a successor's claim pulled
            // from origin is not deleted.
            if !may_release() {
                return Ok(None);
            }
            if std::fs::remove_file(&path).is_err() && path.exists() {
                return Ok(None);
            }
            let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(scope));
            if aida_core::git_ops::add(store_root, &[&rel]).is_err() {
                return Ok(None);
            }
            let msg = format!("chore(coordination): release lease {scope}");
            let committed = aida_core::git_ops::commit(store_root, &msg).unwrap_or(false);
            Ok(committed
                .then(|| aida_core::git_ops::head_sha(store_root))
                .transpose()?)
        })
        .ok()
        .flatten();
    // Push only when there was actually something to commit; "nothing to
    // commit" (claim already gone) or a commit error is a quiet no-op.
    if let Some(sha) = committed_sha {
        let _ = aida_core::git_ops::push_exact(store_root, "origin", &sha, &branch);
    }
    outcome
}

#[cfg(test)]
thread_local! {
    static AFTER_PRUNE_SALVAGE: std::cell::Cell<Option<Box<dyn FnOnce(&Claim)>>> = const { std::cell::Cell::new(None) };
    static AFTER_PRUNE_FETCH: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static AFTER_PRUNE_REFRESH: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static AFTER_PRUNE_PROBE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

/// The store checkout a release works on. The fetch and each later step run
/// in separate lock sections, so another writer may switch it in between.
// trace:BUG-2902 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoreCheckout {
    branch: String,
    head: String,
}

fn store_checkout(store: &Path) -> Result<StoreCheckout> {
    Ok(StoreCheckout {
        branch: aida_core::git_ops::current_branch(store)?,
        head: aida_core::git_ops::head_sha(store)?,
    })
}

/// Call under the store write lock, before changing the store.
// trace:BUG-2902 | ai:claude
fn ensure_same_checkout(store: &Path, expected: &StoreCheckout) -> Result<()> {
    anyhow::ensure!(
        store_checkout(store)? == *expected,
        "the store checkout changed while the claim was checked (another writer switched it); \
         nothing was removed; run the command again"
    );
    Ok(())
}

/// What [`release_stale_foreign_claim`] did with a stale claim.
// trace:BUG-2902 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StaleClaim {
    /// This hub accepted the removal: origin, or a redirect's first hub.
    Released(String),
    /// A reviewer claim origin doesn't have, removed in this store only.
    RemovedHere,
    /// An implementer claim origin doesn't have. It stays.
    KeptHere,
    /// Already gone, or no longer the claim that was listed.
    Changed,
}

/// Release a selected stale foreign claim after refreshing and matching every
/// recorded field. Implementers also require death proof before and after
/// salvage.
///
/// [`release_claim`] cannot do this: it deliberately refuses a claim whose
/// `clone_path` is not ours, so "a successor reclaimed it" never gets stomped.
// trace:BUG-1764 | ai:claude
// trace:BUG-2902 | ai:codex
pub(crate) fn release_stale_foreign_claim(
    store_root: &Path,
    expected: &Claim,
) -> Result<StaleClaim> {
    use aida_core::git_ops::{self as git, PushOutcome};
    if !store_root.exists() || !git::probe_remote(store_root, "origin")? {
        return Ok(StaleClaim::Changed);
    }
    let scope = &expected.scope;
    let path = claim_path(store_root, scope);
    let before = store_checkout(store_root)?;
    let branch = before.branch.clone();
    let refresh_error = |error: anyhow::Error| {
        if git::is_sync_refusal(&error) || git::is_dirty_store_refusal(&error) {
            error
        } else {
            anyhow::anyhow!("cannot refresh shared claim: {error:#}")
        }
    };
    // trace:TASK-1930 | ai:agy
    let tip = git::fetch_store_tip(store_root, "origin", &branch).map_err(refresh_error)?;
    #[cfg(test)]
    if let Some(after_fetch) = AFTER_PRUNE_FETCH.take() {
        after_fetch();
    }
    let Some(refreshed) = aida_core::db::with_store_write_lock(store_root, || {
        ensure_same_checkout(store_root, &before)?;
        git::pull_rebase_fetched(store_root, &tip)?;
        (read_claim(&path).as_ref() == Some(expected))
            .then(|| store_checkout(store_root))
            .transpose()
    })
    .map_err(refresh_error)?
    else {
        return Ok(StaleClaim::Changed);
    };
    #[cfg(test)]
    if let Some(after_refresh) = AFTER_PRUNE_REFRESH.take() {
        after_refresh();
    }
    // A2b: a fresh read must still find it stale. trace:BUG-2989 | ai:claude
    if probe_session_liveness(expected, &hostname()) {
        return Ok(StaleClaim::Changed);
    }
    #[cfg(test)]
    if let Some(after_probe) = AFTER_PRUNE_PROBE.take() {
        after_probe();
    }
    let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(scope));
    if claim_entry_at_tip(store_root, &tip, &rel)?.is_empty() {
        if !expected.review_verb {
            return Ok(StaleClaim::KeptHere);
        }
        return remove_local_only_claim(store_root, &path, &rel, expected, &refreshed);
    }
    if read_claim_at_tip(store_root, &tip, &rel)?.as_ref() != Some(expected) {
        return Ok(StaleClaim::Changed);
    }
    if !expected.review_verb {
        if !exited_holder_is_dead(expected, Utc::now()) {
            return Ok(StaleClaim::Changed);
        }
        salvage_exited_claim(expected)?;
        #[cfg(test)]
        if let Some(after_salvage) = AFTER_PRUNE_SALVAGE.take() {
            after_salvage(expected);
        }
    }
    let msg = format!("chore(coordination): release stale lease {scope} (BUG-2902)");
    let commit = git::commit_without_path(store_root, &tip, &rel, &msg)?;
    if !expected.review_verb && !exited_holder_is_dead(expected, Utc::now()) {
        return Ok(StaleClaim::Changed);
    }
    // trace:BUG-2902 | ai:claude
    let hub = git::store_pull_remote(store_root, "origin", &branch);
    if expected.review_verb && reviewer_still_live(expected)? {
        return Ok(StaleClaim::Changed);
    }
    match git::push_exact_outcome(store_root, "origin", &commit, &branch) {
        Ok(PushOutcome::Pushed) => Ok(StaleClaim::Released(hub)),
        other => Err(unreleased_claim_error(other)),
    }
}

/// The error for a removal push that was not confirmed. "May have been
/// released" only when git started a push that gave no clear answer.
// trace:BUG-2902 | ai:claude
fn unreleased_claim_error(outcome: Result<aida_core::git_ops::PushOutcome>) -> anyhow::Error {
    use aida_core::git_ops::{self as git, PushFailure, PushOutcome};
    let (refused, started, reason) = match outcome {
        Ok(PushOutcome::Pushed) => unreachable!("a pushed removal is released"),
        Ok(PushOutcome::Failed { kind, stderr }) => (
            matches!(
                kind,
                PushFailure::NonFastForward
                    | PushFailure::RemoteDeclined
                    | PushFailure::ProtectedRef
                    | PushFailure::PermissionDenied
            ),
            true,
            stderr,
        ),
        Err(error) => (
            git::is_store_push_refusal(&error),
            git::push_was_started(&error),
            format!("{error:#}"),
        ),
    };
    if refused {
        anyhow::anyhow!("the claim was not released ({reason}); run the command again")
    } else if started {
        anyhow::anyhow!("no clear answer from origin ({reason}); the claim may have been released; run the command again")
    } else {
        anyhow::anyhow!("no push was started ({reason}); the claim remains and nothing was pushed; run the command again")
    }
}

/// Remove a reviewer claim that only this store's own commits contain. The
/// removal is one local commit of this path; nothing is pushed.
// trace:BUG-2902 | ai:claude
fn remove_local_only_claim(
    store_root: &Path,
    path: &Path,
    rel: &str,
    expected: &Claim,
    checkout: &StoreCheckout,
) -> Result<StaleClaim> {
    remove_local_only_claim_with(store_root, path, rel, expected, checkout, |msg| {
        aida_core::git_ops::commit_paths(store_root, msg, &[rel])
    })
}

/// [`remove_local_only_claim`] with the commit step injected, so a test can
/// install a successor claim while the commit fails.
// trace:BUG-2902 | ai:claude
fn remove_local_only_claim_with(
    store_root: &Path,
    path: &Path,
    rel: &str,
    expected: &Claim,
    checkout: &StoreCheckout,
    commit: impl FnOnce(&str) -> Result<()>,
) -> Result<StaleClaim> {
    aida_core::db::with_store_write_lock(store_root, || {
        ensure_same_checkout(store_root, checkout)?;
        if read_claim(path).as_ref() != Some(expected) || claim_has_pending_change(store_root, rel)?
        {
            return Ok(StaleClaim::Changed);
        }
        anyhow::ensure!(
            read_claim_at_tip(store_root, "HEAD", rel)?.as_ref() == Some(expected),
            "the claim is not committed in this store as listed; nothing was removed"
        );
        let bytes = std::fs::read(path)?;
        let mode = std::fs::metadata(path)?.permissions();
        if reviewer_still_live(expected)? {
            return Ok(StaleClaim::Changed);
        }
        std::fs::remove_file(path)?;
        let msg = format!(
            "chore(coordination): remove unpublished stale lease {} (BUG-2902)",
            expected.scope
        );
        if let Err(error) = commit(&msg) {
            put_claim_back(path, &bytes, mode)?;
            return Err(error.context("the claim was not removed"));
        }
        Ok(StaleClaim::RemovedHere)
    })
}

// trace:BUG-2989 | ai:codex
fn reviewer_still_live(claim: &Claim) -> Result<bool> {
    let host = hostname();
    let local = !host.is_empty() && claim.host == host;
    if local && !claim.process_backed && !claim.clone_path.is_empty() {
        let root = Path::new(&claim.clone_path);
        crate::leases::list_leases_strict(root, &[&claim.scope]).map_err(|why| {
            anyhow::anyhow!("the claim was not removed because its sessions cannot be read: {why}")
        })?;
    }
    Ok(probe_session_liveness(claim, &host))
}

/// Recreate the removed claim file only if nothing took its place: a claim
/// written there while the commit ran is a successor and is never overwritten.
// trace:BUG-2902 | ai:claude
fn put_claim_back(path: &Path, bytes: &[u8], mode: std::fs::Permissions) -> Result<()> {
    use std::io::Write;
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!(
            "a new claim was written at {} meanwhile; it was kept and the old one was not put back",
            path.display()
        ),
        Err(error) => return Err(error).context("cannot put the claim file back"),
    };
    file.write_all(bytes)
        .and_then(|()| file.set_permissions(mode))
        .context("cannot put the claim file back")
}

/// True when the index or the worktree holds a change of `rel` that HEAD does
/// not, such as a replacement another writer staged; it must not be lost.
// trace:BUG-2902 | ai:claude
fn claim_has_pending_change(store: &Path, rel: &str) -> Result<bool> {
    let cached = [
        "--literal-pathspecs",
        "diff-index",
        "--quiet",
        "--cached",
        "HEAD",
        "--",
        rel,
    ];
    let files = ["--literal-pathspecs", "diff-files", "--quiet", "--", rel];
    for args in [&cached[..], &files[..]] {
        let status = aida_core::git_ops::host_fetch_git_command(store)
            .args(args)
            .status()?;
        match status.code() {
            Some(0) => {}
            Some(1) => return Ok(true),
            _ => anyhow::bail!("cannot compare the claim with HEAD; nothing was removed"),
        }
    }
    Ok(false)
}

fn read_at_tip(store: &Path, tip: &str, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = aida_core::git_ops::host_fetch_git_command(store);
    let out = command.args(args).output()?;
    anyhow::ensure!(
        out.status.success(),
        "cannot read shared claim at {tip}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

/// The tree entry of `rel`; empty proves that `tip` has no such file.
fn claim_entry_at_tip(store: &Path, tip: &str, rel: &str) -> Result<Vec<u8>> {
    let args = ["--literal-pathspecs", "ls-tree", "-z", tip, "--", rel];
    read_at_tip(store, tip, &args)
}

fn read_claim_at_tip(store: &Path, tip: &str, rel: &str) -> Result<Option<Claim>> {
    let entry = claim_entry_at_tip(store, tip, rel)?;
    if !entry.starts_with(b"100644 blob ") && !entry.starts_with(b"100755 blob ") {
        return Ok(None);
    }
    let object = format!("{tip}:{rel}");
    let blob = read_at_tip(store, tip, &["cat-file", "blob", &object])?;
    Ok(parse_claim(&blob))
}

/// List the cross-clone lease claims currently recorded on the store. Returns
/// an empty vec when the registry tree doesn't exist (no claims yet).
/// Surfaced by `aida session leases`. trace:STORY-637 | ai:claude
pub(crate) fn list_claims(store_root: &Path) -> Vec<Claim> {
    let dir = leases_dir(store_root);
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("toml") {
                if let Some(claim) = read_claim(&path) {
                    out.push(claim);
                }
            }
        }
    }
    out.sort_by(|a, b| a.scope.cmp(&b.scope));
    out
}

// trace:BUG-2739 | ai:codex
pub(crate) fn claim_by_generation(store_root: &Path, generation: &str) -> Result<Option<Claim>> {
    let entries = match std::fs::read_dir(leases_dir(store_root)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut claim = None;
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let raw = aida_core::seat_clone_detect::read_regular_file_result(&path)
            .with_context(|| format!("cannot read shared claim {}", path.display()))?;
        let receipt: Claim = toml::from_str(&raw)
            .with_context(|| format!("invalid shared claim {}", path.display()))?;
        let canonical = claim_path(store_root, &receipt.scope);
        anyhow::ensure!(path == canonical, "shared claim scope mismatch at {path:?}");
        if receipt.claim_id.as_deref() == Some(generation) {
            anyhow::ensure!(
                claim.is_none(),
                "ambiguous shared claim ID shared-{generation}"
            );
            claim = Some(receipt);
        }
    }
    Ok(claim)
}

/// List the per-repo process-lock claims (drain + solo) currently recorded on
/// the store. Returns the live `Claim` records — empty when neither lock is
/// held. Surfaced alongside the lease claims by the `aida status` cross-clone
/// coordination view (STORY-640). trace:STORY-640 | ai:claude
pub(crate) fn list_lock_claims(store_root: &Path) -> Vec<Claim> {
    let mut out = Vec::new();
    for kind in [LockKind::Drain, LockKind::Solo] {
        if let Some(claim) = read_claim(&lock_claim_path(store_root, kind)) {
            out.push(claim);
        }
    }
    out
}

// =========================================================================
// Process-backed per-repo coordination locks (STORY-638, slice 2).
//
// The drain (`burndown run` / `queue work --auto-complete` / `queue integrate`)
// and the solo loop (`aida solo run`) are SINGLE-DRIVER per repo: they merge to
// the default branch, fan out worktrees, and share `target/`. Intra-clone this
// is enforced by `.aida/drain.lock` / `.aida/solo.lock`; cross-clone those files
// are invisible. These promote the claim to `coordination/<kind>.lock.toml` on
// the shared `aida-store` branch so a second CLONE is refused while one holds it.
//
// Unlike session leases (slice 1), drain/solo claims ARE process-backed: the
// holding process lives for the whole drain/solo, so SAME-HOST pid liveness is
// the authoritative reclaim signal (a dead pid → reclaim now), with the TTL /
// heartbeat as the cross-host / pid-recycle backstop. The TTL folds in the old
// `AIDA_DRAIN_LOCK_STALE_SECS` age-backstop semantics. The drain/solo loops
// refresh `heartbeat_at` on each tick so a long drain never looks stale.
// trace:STORY-638 | ai:claude
// =========================================================================

/// Subdir (under the store worktree root) holding the per-repo process locks.
const LOCKS_SUBDIR: &str = "coordination";

/// Which per-repo process lock — drives the file name + the human label.
/// trace:STORY-638 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockKind {
    /// `coordination/drain.lock.toml` — one active drain across all clones.
    Drain,
    /// `coordination/solo.lock.toml` — one active solo loop across all clones.
    Solo,
}

impl LockKind {
    /// File stem on disk (`drain.lock.toml` / `solo.lock.toml`).
    fn file_name(self) -> &'static str {
        match self {
            LockKind::Drain => "drain.lock.toml",
            LockKind::Solo => "solo.lock.toml",
        }
    }

    /// Human label for refusal / commit messages.
    fn label(self) -> &'static str {
        match self {
            LockKind::Drain => "drain",
            LockKind::Solo => "solo loop",
        }
    }
}

/// Path of the shared process-lock claim file under the store worktree.
pub(crate) fn lock_claim_path(store_root: &Path, kind: LockKind) -> PathBuf {
    store_root.join(LOCKS_SUBDIR).join(kind.file_name())
}

/// Build the process-backed claim we want to write for `kind`. `command` is the
/// launching command (e.g. `burndown run --status approved`), carried in the
/// `agent` field so a refusal can name what is running. `ttl_secs` folds in the
/// drain's age-backstop horizon. trace:STORY-638 | ai:claude
fn build_lock_claim(
    store_root: &Path,
    kind: LockKind,
    clone_path: &Path,
    command: &str,
    ttl_secs: u64,
) -> Claim {
    let now = Utc::now().to_rfc3339();
    Claim {
        pid_namespace: crate::agent_registry::current_pid_namespace(),
        claim_id: None,
        scope: kind.label().to_string(),
        node_id: node_id_for_clone(store_root, clone_path),
        clone_path: canonical_clone_path(clone_path),
        checkout_is_primary: None,
        host: hostname(),
        pid: std::process::id(),
        pid_start_time: aida_core::liveness::process_start_identity(std::process::id()),
        agent: command.to_string(),
        started_at: now.clone(),
        heartbeat_at: now,
        ttl_secs,
        // Drain/solo ARE process-backed: the pid is the long-lived loop, so a
        // dead pid on our host is an exact reclaim signal. trace:STORY-638
        process_backed: true,
        review_verb: false,
        // trace:STORY-711 | ai:claude — not wired yet; see the field doc.
        authorized_by: None,
        lease_id: None,
    }
}

/// Outcome of [`acquire_lock_claim`] — mirrors [`AcquireOutcome`] but typed for
/// the process-lock path so the call site can print the right note.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LockAcquireOutcome {
    /// Claimed cleanly (no prior claim, or our own clone re-claiming).
    Acquired,
    /// Reclaimed a stale/dead foreign claim. Carries the reason for a note.
    Reclaimed(String),
    /// Cross-clone coordination unavailable (no remote / store unreachable);
    /// the call site WARNs and proceeds local-only. Carries a one-line reason.
    Unavailable(String),
}

/// Acquire the shared per-repo process lock for `kind` on the store.
///
/// `store_root` is the `.aida-store` worktree; `clone_path` the project root;
/// `command` the launching command; `ttl_secs` the staleness horizon (the drain
/// folds in `AIDA_DRAIN_LOCK_STALE_SECS`). `force` short-circuits the decision
/// (the `AIDA_DRAIN_FORCE=1` / `--force` escape).
///
/// On a live foreign claim, returns `Err` whose message names the holder. On no
/// remote / unreachable store, returns `Ok(Unavailable(..))` — the caller WARNs
/// and proceeds local-only (a drain must never be brittle on the network).
/// trace:STORY-638 | ai:claude
pub(crate) fn acquire_lock_claim(
    store_root: &Path,
    kind: LockKind,
    clone_path: &Path,
    command: &str,
    ttl_secs: u64,
    force: bool,
) -> Result<LockAcquireOutcome> {
    if !store_root.exists() {
        return Ok(LockAcquireOutcome::Unavailable(
            "no .aida-store worktree attached".to_string(),
        ));
    }
    if !aida_core::git_ops::has_remote(store_root, "origin") {
        return Ok(LockAcquireOutcome::Unavailable(
            "store has no origin remote (solo clone)".to_string(),
        ));
    }
    let branch =
        aida_core::git_ops::current_branch(store_root).unwrap_or_else(|_| "aida-store".to_string());
    let ours = build_lock_claim(store_root, kind, clone_path, command, ttl_secs);
    let our_host = ours.host.clone();
    let path = lock_claim_path(store_root, kind);
    let rel = format!("{LOCKS_SUBDIR}/{}", kind.file_name());

    for _attempt in 0..MAX_CAS_RETRIES {
        // trace:TASK-1930 | ai:agy
        enum LockClaimStep {
            Unavailable(String),
            Refused(String),
            Ready {
                outcome_note: Option<String>,
                committed_sha: Option<String>,
            },
        }
        let step =
            aida_core::db::with_store_write_lock(store_root, || -> Result<LockClaimStep> {
                if let Err(e) = refresh_store(store_root, &branch)? {
                    return Ok(LockClaimStep::Unavailable(format!(
                        "store unreachable ({e})"
                    )));
                }

                let existing = read_claim(&path);
                let outcome_note = if force {
                    existing
                        .as_ref()
                        .filter(|h| h.clone_path.is_empty() || h.clone_path != ours.clone_path)
                        .map(|h| {
                            format!(
                                "--force overriding {}'s {} ({})",
                                h.host,
                                kind.label(),
                                h.clone_path
                            )
                        })
                } else {
                    match decide_claim(
                        existing.as_ref(),
                        &ours,
                        Utc::now(),
                        &our_host,
                        crate::process_probe::process_identity_is_alive,
                        // A lock claim is process-backed (the pid probe above is the
                        // exact signal); there is no session to probe. A session
                        // claim can never legitimately sit at a LOCK path, so grant
                        // it no liveness either. trace:BUG-1765 | ai:claude
                        |_: &Claim| false,
                    ) {
                        ClaimDecision::Refuse { holder } => {
                            return Ok(LockClaimStep::Refused(lock_refusal_message(
                                kind, &holder, &path,
                            )));
                        }
                        ClaimDecision::Acquire => None,
                        ClaimDecision::Reclaim { stale_reason } => Some(stale_reason),
                    }
                };

                std::fs::create_dir_all(store_root.join(LOCKS_SUBDIR)).ok();
                let toml = toml::to_string_pretty(&ours).map_err(|e| {
                    anyhow::anyhow!("could not serialize {} claim: {e}", kind.label())
                })?;
                std::fs::write(&path, toml).map_err(|e| {
                    anyhow::anyhow!(
                        "could not write {} claim {}: {e}",
                        kind.label(),
                        path.display()
                    )
                })?;

                aida_core::git_ops::add(store_root, &[&rel])?;
                let msg = format!(
                    "chore(coordination): claim {} lock (node {})",
                    kind.label(),
                    ours.node_id
                );
                // trace:TASK-1930 | ai:agy
                let committed = match aida_core::git_ops::commit(store_root, &msg) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = aida_core::git_ops::host_git_command(store_root)
                            .args(["reset", "-q", "HEAD", "--", &rel])
                            .status();
                        return Err(e);
                    }
                };
                let committed_sha = if committed {
                    Some(aida_core::git_ops::head_sha(store_root)?)
                } else {
                    None
                };
                Ok(LockClaimStep::Ready {
                    outcome_note,
                    committed_sha,
                })
            })?;

        let (outcome_note, committed_sha) = match step {
            LockClaimStep::Unavailable(msg) => return Ok(LockAcquireOutcome::Unavailable(msg)),
            LockClaimStep::Refused(msg) => anyhow::bail!("{msg}"),
            LockClaimStep::Ready {
                outcome_note,
                committed_sha: None,
            } => {
                return Ok(match outcome_note {
                    Some(reason) => LockAcquireOutcome::Reclaimed(reason),
                    None => LockAcquireOutcome::Acquired,
                });
            }
            LockClaimStep::Ready {
                outcome_note,
                committed_sha: Some(sha),
            } => (outcome_note, sha),
        };

        let held = |error, cause: String| {
            let scope = format!("{} lock", kind.label());
            held_claim_message(error, store_root, &committed_sha, &path, &ours, &scope)
                .context(cause)
        };
        match aida_core::git_ops::push_exact(store_root, "origin", &committed_sha, &branch) {
            Ok(true) => {
                return Ok(match outcome_note {
                    Some(reason) => LockAcquireOutcome::Reclaimed(reason),
                    None => LockAcquireOutcome::Acquired,
                });
            }
            Ok(false) => {
                // A failed rollback leaves our claim commit in an unclean
                // store: stop, never retry. trace:BUG-2194 | ai:claude
                aida_core::git_ops::rollback_commit_if_head_matches(store_root, &committed_sha)
                    .map_err(|error| {
                        let cause = "claim push was rejected and its rollback failed";
                        held(error, format!("{} {cause}", kind.label()))
                    })?;
                continue;
            }
            Err(e) => {
                // Unavailable means "proceed local-only"; that is only true
                // once our unpushed claim commit is really gone.
                // trace:BUG-2194 | ai:claude
                aida_core::git_ops::rollback_commit_if_head_matches(store_root, &committed_sha)
                    .map_err(|error| {
                        let label = kind.label();
                        held(
                            error,
                            format!("could not push {label} claim ({e}) and its rollback failed"),
                        )
                    })?;
                return Ok(LockAcquireOutcome::Unavailable(format!(
                    "could not push {} claim ({e})",
                    kind.label()
                )));
            }
        }
    }

    anyhow::bail!(
        "could not claim the {} lock after {MAX_CAS_RETRIES} attempts — \
         too much contention on the shared coordination registry",
        kind.label()
    )
}

/// STORY-1218 (A10): read-only view of the shared per-repo process lock for
/// a launcher that must not start a drain while ANOTHER clone holds one.
/// Reads the local `.aida-store` checkout only (no pull, no write) and applies
/// the same [`decide_claim`] rules the acquire path uses: our own clone's
/// claim is not foreign, a dead same-host pid or an aged-out heartbeat is not
/// live. Returns the live foreign holder, if any.
// trace:STORY-1218 | ai:claude
pub(crate) fn live_foreign_lock_claim(
    store_root: &Path,
    kind: LockKind,
    clone_path: &Path,
    now: DateTime<Utc>,
    is_alive: impl Fn(u32, Option<&str>) -> bool,
) -> Option<Claim> {
    let holder = read_claim(&lock_claim_path(store_root, kind))?;
    let ours = Claim {
        pid_namespace: crate::agent_registry::current_pid_namespace(),
        claim_id: None,
        scope: kind.label().to_string(),
        node_id: String::new(),
        clone_path: canonical_clone_path(clone_path),
        checkout_is_primary: None,
        host: hostname(),
        pid: std::process::id(),
        pid_start_time: None,
        agent: String::new(),
        started_at: now.to_rfc3339(),
        heartbeat_at: now.to_rfc3339(),
        ttl_secs: 0,
        process_backed: true,
        review_verb: false,
        authorized_by: None,
        lease_id: None,
    };
    let our_host = ours.host.clone();
    // Lock claims are process-backed — no session to probe (BUG-1765).
    match decide_claim(Some(&holder), &ours, now, &our_host, is_alive, |_| false) {
        ClaimDecision::Refuse { holder } => Some(*holder),
        ClaimDecision::Acquire | ClaimDecision::Reclaim { .. } => None,
    }
}

/// Compose the refusal message naming the holder of a process lock.
fn lock_refusal_message(kind: LockKind, holder: &Claim, path: &Path) -> String {
    let age = DateTime::parse_from_rfc3339(&holder.started_at)
        .ok()
        .map(|t| {
            let secs = Utc::now()
                .signed_duration_since(t.with_timezone(&Utc))
                .num_seconds()
                .max(0);
            format!("{secs}s ago")
        })
        .unwrap_or_else(|| holder.started_at.clone());
    let cmd = if holder.agent.is_empty() {
        String::new()
    } else {
        format!(", cmd `{}`", holder.agent)
    };
    format!(
        "a {} is already running ({}; pid {}{cmd}, started {age}).\n  \
         Wait for it to finish, or — if you're certain it's dead — pass --force \
         / set AIDA_DRAIN_FORCE=1 to override (you are then responsible for \
         avoiding double-drive).\n  Shared claim: {}",
        kind.label(),
        holder_checkout(holder),
        holder.pid,
        refusal_claim_location(holder, path),
    )
}

/// Refresh `heartbeat_at` on OUR process-lock claim so a long-running drain/solo
/// never ages past its TTL. Best-effort and CHEAP-ish (one pull + commit + push
/// per tick): only rewrites when the on-disk claim is still ours. A successor
/// that reclaimed it (different clone_path) is left intact — we no longer hold
/// the lock. trace:STORY-638 | ai:claude
pub(crate) fn heartbeat_lock_claim(store_root: &Path, kind: LockKind, clone_path: &Path) {
    if !store_root.exists() || !aida_core::git_ops::has_remote(store_root, "origin") {
        return;
    }
    let branch =
        aida_core::git_ops::current_branch(store_root).unwrap_or_else(|_| "aida-store".to_string());
    // trace:TASK-1930 | ai:agy
    let committed_sha =
        aida_core::db::with_store_write_lock(store_root, || -> Result<Option<String>> {
            if refresh_store_or_stop(store_root, &branch) {
                return Ok(None);
            }
            let path = lock_claim_path(store_root, kind);
            let our_clone = canonical_clone_path(clone_path);
            let Some(mut claim) = read_claim(&path) else {
                return Ok(None);
            };
            if !claim.clone_path.is_empty() && claim.clone_path != our_clone {
                // A successor reclaimed it — we don't own it anymore; don't stomp.
                return Ok(None);
            }
            claim.heartbeat_at = Utc::now().to_rfc3339();
            let Ok(toml) = toml::to_string_pretty(&claim) else {
                return Ok(None);
            };
            if std::fs::write(&path, toml).is_err() {
                return Ok(None);
            }
            let rel = format!("{LOCKS_SUBDIR}/{}", kind.file_name());
            if aida_core::git_ops::add(store_root, &[&rel]).is_err() {
                return Ok(None);
            }
            let msg = format!("chore(coordination): heartbeat {} lock", kind.label());
            let committed = aida_core::git_ops::commit(store_root, &msg).unwrap_or(false);
            Ok(committed
                .then(|| aida_core::git_ops::head_sha(store_root))
                .transpose()?)
        })
        .ok()
        .flatten();
    if let Some(sha) = committed_sha {
        let _ = aida_core::git_ops::push_exact(store_root, "origin", &sha, &branch);
    }
}

/// Release OUR per-repo process lock claim: delete the file, commit, push.
/// Best-effort (staleness covers a crash). Only deletes a claim recorded by OUR
/// clone (matched by `clone_path`). trace:STORY-638 | ai:claude
pub(crate) fn release_lock_claim(store_root: &Path, kind: LockKind, clone_path: &Path) {
    if !store_root.exists() || !aida_core::git_ops::has_remote(store_root, "origin") {
        return;
    }
    let path = lock_claim_path(store_root, kind);
    let our_clone = canonical_clone_path(clone_path);
    if let Some(existing) = read_claim(&path) {
        if !existing.clone_path.is_empty() && existing.clone_path != our_clone {
            return;
        }
    } else if !path.exists() {
        return;
    }
    let branch =
        aida_core::git_ops::current_branch(store_root).unwrap_or_else(|_| "aida-store".to_string());
    // trace:TASK-1930 | ai:agy
    let committed_sha =
        aida_core::db::with_store_write_lock(store_root, || -> Result<Option<String>> {
            if refresh_store_or_stop(store_root, &branch) {
                return Ok(None);
            }
            if let Some(existing) = read_claim(&path) {
                if !existing.clone_path.is_empty() && existing.clone_path != our_clone {
                    return Ok(None);
                }
            } else if !path.exists() {
                return Ok(None);
            }
            if std::fs::remove_file(&path).is_err() && path.exists() {
                return Ok(None);
            }
            let rel = format!("{LOCKS_SUBDIR}/{}", kind.file_name());
            if aida_core::git_ops::add(store_root, &[&rel]).is_err() {
                return Ok(None);
            }
            let msg = format!("chore(coordination): release {} lock", kind.label());
            let committed = aida_core::git_ops::commit(store_root, &msg).unwrap_or(false);
            Ok(committed
                .then(|| aida_core::git_ops::head_sha(store_root))
                .transpose()?)
        })
        .ok()
        .flatten();
    if let Some(sha) = committed_sha {
        let _ = aida_core::git_ops::push_exact(store_root, "origin", &sha, &branch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:BUG-2586 | ai:codex
    fn bug2586_store(root: &Path) -> PathBuf {
        let store = root.join("store");
        let remote = root.join("origin.git");
        let out = crate::test_git::git_command()
            .args(["init", "--bare"])
            .arg(&remote)
            .output()
            .unwrap();
        assert!(out.status.success());
        aida_core::git_ops::init(&store).unwrap();
        aida_core::git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
        let mut req = aida_core::Requirement::new("admission".into(), "fixture".into());
        req.spec_id = Some("BUG-node-1".into());
        req.agreed_id = Some("BUG-2586".into());
        let object = store.join("objects/BUG/000/BUG-node-1.yaml");
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(object, serde_yaml::to_string(&req).unwrap()).unwrap();
        aida_core::git_ops::add(&store, &["objects"]).unwrap();
        aida_core::git_ops::commit(&store, "fixture").unwrap();
        let out = crate::test_git::git_command()
            .current_dir(&store)
            .args(["remote", "add", "origin"])
            .arg(&remote)
            .output()
            .unwrap();
        assert!(out.status.success());
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        store
    }

    use aida_core::git_ops as git;

    fn bug_2902_fixture() -> (tempfile::TempDir, PathBuf, Claim) {
        let dir = tempfile::tempdir().unwrap();
        git::init(dir.path()).unwrap();
        let (store, holder) = bug2655_fixture(dir.path());
        (dir, store, holder)
    }

    fn bug_2902_git(root: &Path, args: &[&str]) -> Vec<u8> {
        let mut command = crate::test_git::git_command();
        let out = command.current_dir(root).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        out.stdout
    }

    fn bug_2902_seed(store: &Path, holder: &Claim) -> Vec<u8> {
        let path = claim_path(store, &holder.scope);
        let bytes = toml::to_string(holder).unwrap().into_bytes();
        std::fs::write(path, &bytes).unwrap();
        bug_2902_git(store, &["add", LEASES_SUBDIR]);
        bug_2902_git(store, &["commit", "-m", "fixture claim"]);
        bug_2902_git(store, &["push", "origin", "HEAD"]);
        bytes
    }

    fn bug_2902_origin_tip(root: &Path, store: &Path) -> String {
        let branch = git::current_branch(store).unwrap();
        let bytes = bug_2902_git(&root.join("origin.git"), &["rev-parse", &branch]);
        String::from_utf8(bytes).unwrap().trim().into()
    }

    fn bug_2902_check_origin_then_pull(root: &Path, store: &Path, scopes: &[&str]) {
        let tip = bug_2902_origin_tip(root, store);
        let origin = root.join("origin.git");
        for scope in scopes {
            let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(scope));
            assert!(bug_2902_git(&origin, &["ls-tree", &tip, "--", &rel]).is_empty());
        }
        let branch = git::current_branch(store).unwrap();
        git::pull_rebase(store, "origin", &branch).unwrap();
        assert_eq!(git::head_sha(store).unwrap(), tip);
    }

    fn bug_2902_prune(root: &Path, yes: bool) -> (bool, String) {
        std::fs::write(root.join(".aida/bug_2902_prune_test"), [u8::from(yes)]).unwrap();
        let output = std::process::Command::new(crate::test_exec::current_test_runner())
            .args(["bug_2902_prune_child", "--nocapture"])
            .current_dir(root)
            .output()
            .unwrap();
        let report = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        println!("{report}");
        (output.status.success(), report)
    }

    #[test]
    fn bug_2902_prune_child() {
        if let Ok(yes) = std::fs::read(".aida/bug_2902_prune_test") {
            crate::leases::session_leases_prune_stale(yes == [1]).unwrap();
        }
    }

    #[test]
    fn bug_2902_foreign_implementer_is_kept() {
        let (dir, store, mut holder) = bug_2902_fixture();
        let root = dir.path();
        holder.host = "another-lane-host".into();
        holder.heartbeat_at = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        let bytes = bug_2902_seed(&store, &holder);
        let tip = bug_2902_origin_tip(root, &store);
        let (ok, report) = bug_2902_prune(root, false);
        assert!(ok, "{report}");
        assert!(report.contains("age alone") && report.contains("another-lane-host"));
        assert!(!report.contains("No stale leases") && !report.contains(&holder.clone_path));
        let path = claim_path(&store, &holder.scope);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(bug_2902_origin_tip(root, &store), tip);
    }

    fn bug_2902_rebind(holder: &Claim) {
        let root = Path::new(&holder.clone_path);
        let path = crate::leases::lease_path(root, "old-lease");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pid = std::process::id();
        let lease = serde_json::json!({
            "id": "old-lease", "scope": holder.scope, "slug": "bug", "owner": "test",
            "worktree_path": root, "branch": "main", "started_at": Utc::now(),
            "hostname": hostname(), "active_pid": pid,
            "active_pid_start_time": crate::process_probe::process_start_identity(pid),
            "pid_namespace": crate::agent_registry::current_pid_namespace()
        });
        let lease: crate::leases::SessionLease = serde_json::from_value(lease).unwrap();
        std::fs::write(path, toml::to_string(&lease).unwrap()).unwrap();
        assert!(!exited_holder_is_dead(holder, Utc::now()));
    }

    fn bug_2902_check_rebound_claim(prepare: impl FnOnce(&Claim), expect_salvage: bool) {
        let (dir, store, holder) = bug_2902_fixture();
        let root = Path::new(&holder.clone_path);
        std::fs::write(root.join("source"), "prune salvage proof\n").unwrap();
        assert!(exited_holder_is_dead(&holder, Utc::now()));
        let path = claim_path(&store, &holder.scope);
        let bytes = std::fs::read(&path).unwrap();
        let head = git::head_sha(&store).unwrap();
        let tip = bug_2902_origin_tip(dir.path(), &store);

        prepare(&holder);
        assert_eq!(
            bug_2902_release(&store, &holder),
            StaleClaim::Changed,
            "prune released a rebound claim"
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(git::head_sha(&store).unwrap(), head);
        assert_eq!(bug_2902_origin_tip(dir.path(), &store), tip);
        let saved = match std::fs::read_dir(root.join(".aida/salvage")) {
            Ok(mut entries) => entries.any(|entry| {
                let path = entry.unwrap().path();
                path.extension().is_some_and(|ext| ext == "patch")
                    && std::fs::read_to_string(path)
                        .unwrap()
                        .lines()
                        .any(|line| line == "+prune salvage proof")
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("cannot inspect salvage: {error}"),
        };
        assert_eq!(saved, expect_salvage, "unexpected salvage patch state");
    }

    #[test]
    fn bug_2902_rebound_before_locked_check_keeps_claim() {
        bug_2902_check_rebound_claim(bug_2902_rebind, false);
    }

    #[test]
    fn bug_2902_rebound_during_salvage_keeps_claim() {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let hook_calls = calls.clone();
        bug_2902_check_rebound_claim(
            |_| {
                AFTER_PRUNE_SALVAGE.set(Some(Box::new(move |holder| {
                    hook_calls.set(hook_calls.get() + 1);
                    bug_2902_rebind(holder);
                })));
            },
            true,
        );
        assert_eq!(calls.get(), 1);
    }

    fn bug_2902_release(store: &Path, claim: &Claim) -> StaleClaim {
        release_stale_foreign_claim(store, claim).unwrap()
    }

    fn bug_2902_hook(root: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let hook = root.join("origin.git/hooks/pre-receive");
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        hook
    }

    #[test]
    fn bug_2902_rejected_push_preserves_store_and_retries() {
        let (dir, store, holder) = bug_2902_fixture();
        let path = claim_path(&store, &holder.scope);
        let root = dir.path();
        let bytes = std::fs::read(&path).unwrap();
        let tip = git::head_sha(&store).unwrap();
        let hook = bug_2902_hook(root, "#!/bin/sh\nexit 1\n");
        let (ok, report) = bug_2902_prune(root, true);
        assert!(!ok && report.contains("Released 0 of 1"), "{report}");
        assert!(report.contains("run the command again"), "{report}");
        assert!(!report.contains("next aida pull"), "{report}");
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(git::head_sha(&store).unwrap(), tip);
        assert_eq!(bug_2902_origin_tip(root, &store), tip);
        std::fs::remove_file(hook).unwrap();
        let (ok, report) = bug_2902_prune(root, true);
        assert!(ok && report.contains("Released 1 of 1"), "{report}");
        assert!(report.contains("next aida pull"), "{report}");
        bug_2902_check_origin_then_pull(root, &store, &[&holder.scope]);
        assert!(list_claims(&store).is_empty());
    }

    /// The holder's seat has unsaved work and salvage cannot write it (a
    /// regular file stands at `.aida/salvage`): prune fails and releases
    /// nothing, locally or on origin.
    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_failed_salvage_releases_nothing() {
        let (dir, store, holder) = bug_2902_fixture();
        let root = dir.path();
        let seat = Path::new(&holder.clone_path);
        std::fs::write(seat.join("source"), "unsaved work\n").unwrap();
        std::fs::create_dir_all(seat.join(".aida")).unwrap();
        std::fs::write(seat.join(".aida/salvage"), "not a folder\n").unwrap();
        assert!(exited_holder_is_dead(&holder, Utc::now()));
        let path = claim_path(&store, &holder.scope);
        let bytes = std::fs::read(&path).unwrap();
        let head = git::head_sha(&store).unwrap();
        let tip = bug_2902_origin_tip(root, &store);
        let (ok, report) = bug_2902_prune(root, true);
        assert!(!ok && report.contains("Released 0 of 1"), "{report}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(git::head_sha(&store).unwrap(), head);
        assert_eq!(bug_2902_origin_tip(root, &store), tip);
        assert_eq!(
            std::fs::read_to_string(seat.join("source")).unwrap(),
            "unsaved work\n"
        );
    }

    /// A peer commit on origin, so the release's rebase has work to do.
    fn bug_2902_advance_origin(root: &Path, store: &Path) -> String {
        let branch = git::current_branch(store).unwrap();
        let peer = root.join("peer");
        bug_2902_git(root, &["clone", "-q", "-b", &branch, "origin.git", "peer"]);
        git::configure_user(&peer, "Test", "test@example.com").unwrap();
        bug_2902_local_commit(&peer, "peer-file");
        bug_2902_git(&peer, &["push", "-q", "origin", "HEAD"]);
        git::head_sha(&peer).unwrap()
    }

    /// Another writer switches the store's branch while the release fetches:
    /// nothing is rebased, released or pushed, also when origin moved on.
    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_checkout_switched_during_fetch_releases_nothing() {
        let (dir, store, holder) = bug_2902_fixture();
        let path = claim_path(&store, &holder.scope);
        let bytes = std::fs::read(&path).unwrap();
        let head = git::head_sha(&store).unwrap();
        let tip = bug_2902_advance_origin(dir.path(), &store);
        assert_ne!(tip, head);
        let switched = store.clone();
        AFTER_PRUNE_FETCH.set(Some(Box::new(move || {
            bug_2902_git(&switched, &["checkout", "-q", "-b", "other-writer"]);
        })));
        let branch = git::current_branch(&store).unwrap();
        let error = release_stale_foreign_claim(&store, &holder).unwrap_err();
        assert!(
            format!("{error:#}").contains("store checkout changed"),
            "{error:#}"
        );
        // The rebase would have moved the switched-to branch onto origin's tip.
        assert_eq!(git::current_branch(&store).unwrap(), "other-writer");
        assert_eq!(git::head_sha(&store).unwrap(), head);
        bug_2902_git(&store, &["checkout", "-q", &branch]);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(git::head_sha(&store).unwrap(), head);
        assert_eq!(bug_2902_origin_tip(dir.path(), &store), tip);
    }

    /// Another writer commits on the store's branch while the release fetches:
    /// the same branch at another HEAD refuses too, and the commit stays.
    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_commit_during_fetch_releases_nothing() {
        let (dir, store, holder) = bug_2902_fixture();
        let path = claim_path(&store, &holder.scope);
        let bytes = std::fs::read(&path).unwrap();
        let tip = bug_2902_origin_tip(dir.path(), &store);
        let writer = store.clone();
        AFTER_PRUNE_FETCH.set(Some(Box::new(move || {
            bug_2902_local_commit(&writer, "writer-file");
        })));
        let error = release_stale_foreign_claim(&store, &holder).unwrap_err();
        assert!(
            format!("{error:#}").contains("store checkout changed"),
            "{error:#}"
        );
        assert_eq!(
            bug_2902_git(&store, &["log", "-1", "--format=%s"]),
            b"writer-file\n"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(bug_2902_origin_tip(dir.path(), &store), tip);
    }

    /// Another writer commits on the store's branch between the refresh and the
    /// local-only removal: the claim stays and the writer's commit is HEAD.
    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_commit_before_local_removal_removes_nothing() {
        let (dir, store, holder) = bug_2902_fixture();
        let (review, path, rel) = bug_2902_unpublished_review(&store, &holder);
        let before = bug_2902_claim_state(dir.path(), &store, &path, &rel);
        let writer = store.clone();
        AFTER_PRUNE_REFRESH.set(Some(Box::new(move || {
            bug_2902_local_commit(&writer, "writer-file");
        })));
        let error = release_stale_foreign_claim(&store, &review).unwrap_err();
        assert!(
            format!("{error:#}").contains("store checkout changed"),
            "{error:#}"
        );
        let after = bug_2902_claim_state(dir.path(), &store, &path, &rel);
        assert_eq!(
            bug_2902_git(&store, &["log", "-1", "--format=%s"]),
            b"writer-file\n"
        );
        assert_eq!(
            (&after.0, after.1, &after.2),
            (&before.0, before.1, &before.2)
        );
        assert_eq!(after.4, before.4);
    }

    /// Another writer switches the store's branch between the refresh and the
    /// local-only removal: the claim is not removed and nothing is committed.
    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_checkout_switched_before_local_removal_removes_nothing() {
        let (dir, store, holder) = bug_2902_fixture();
        let (review, path, rel) = bug_2902_unpublished_review(&store, &holder);
        let before = bug_2902_claim_state(dir.path(), &store, &path, &rel);
        let switched = store.clone();
        AFTER_PRUNE_REFRESH.set(Some(Box::new(move || {
            bug_2902_git(&switched, &["checkout", "-q", "-b", "other-writer"]);
        })));
        let branch = git::current_branch(&store).unwrap();
        let error = release_stale_foreign_claim(&store, &review).unwrap_err();
        assert!(
            format!("{error:#}").contains("store checkout changed"),
            "{error:#}"
        );
        assert_eq!(git::current_branch(&store).unwrap(), "other-writer");
        bug_2902_git(&store, &["checkout", "-q", &branch]);
        assert_eq!(
            bug_2902_claim_state(dir.path(), &store, &path, &rel),
            before
        );
        assert_eq!(
            bug_2902_git(&store, &["rev-parse", "other-writer"]),
            bug_2902_git(&store, &["rev-parse", &branch])
        );
    }

    #[test]
    fn bug_2902_rejected_push_leaves_everything_local_unchanged() {
        let (dir, store, holder) = bug_2902_fixture();
        bug_2902_local_commit(&store, "offline");
        let file = "objects/BUG/000/BUG-node-1.yaml";
        bug_2902_git(&store, &["update-index", "--assume-unchanged", file]);
        std::fs::write(store.join(file), b"pending").unwrap();
        bug_2902_hook(dir.path(), "#!/bin/sh\nexit 1\n");
        let claim = bug_2902_origin_claim(dir.path(), &store, &holder.scope);
        let before = bug_2902_snapshot_after_refresh(&store, || {});
        let error = release_stale_foreign_claim(&store, &holder).unwrap_err();
        assert!(error.to_string().contains("not released"), "{error:#}");
        assert_eq!(&bug_2902_store_snapshot(&store), before.get().unwrap());
        assert_eq!(
            bug_2902_origin_claim(dir.path(), &store, &holder.scope),
            claim
        );
    }

    #[test]
    fn bug_2902_live_creator_legacy_claim_and_foreign_reviewer() {
        let (dir, store, mut holder) = bug_2902_fixture();
        let root = dir.path();
        holder.pid = std::process::id();
        holder.pid_start_time = crate::process_probe::process_start_identity(holder.pid);
        bug_2902_seed(&store, &holder);
        let mut legacy = session_claim("old-node", &hostname(), u32::MAX, &holder.heartbeat_at);
        legacy.clone_path = root.join("absent").display().to_string();
        bug_2902_seed(&store, &legacy);
        legacy.scope = "REVIEW-1".into();
        legacy.host = "review-host".into();
        legacy.review_verb = true;
        bug_2902_seed(&store, &legacy);
        let (ok, report) = bug_2902_prune(root, true);
        assert!(ok && report.contains("Released 2 of 2"), "{report}");
        assert!(report.contains("Kept stale implementer"), "{report}");
        bug_2902_check_origin_then_pull(root, &store, &["FR-1", "REVIEW-1"]);
        assert_eq!(list_claims(&store), vec![holder]);
    }

    #[test]
    fn bug_2902_refresh_refuses_unreachable_origin_and_skips_changed_claim() {
        let (dir, store, holder) = bug_2902_fixture();
        let before = git::head_sha(&store).unwrap();
        let path = claim_path(&store, &holder.scope);
        let bytes = std::fs::read(&path).unwrap();
        let remote = dir.path().join("origin.git");
        let offline = dir.path().join("offline.git");
        std::fs::rename(&remote, &offline).unwrap();
        let error = release_stale_foreign_claim(&store, &holder).unwrap_err();
        assert!(error.to_string().contains("refresh"), "{error:#}");
        assert_eq!(git::head_sha(&store).unwrap(), before);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        std::fs::rename(offline, remote).unwrap();
        let mut changed = holder.clone();
        changed.agent = "replacement".into();
        bug_2902_seed(&store, &changed);
        bug_2902_git(&store, &["reset", "--hard", &before]);
        assert_eq!(bug_2902_release(&store, &holder), StaleClaim::Changed);
        assert_eq!(list_claims(&store), vec![changed]);
    }

    type StoreFiles = std::collections::BTreeMap<PathBuf, Vec<u8>>;
    type StoreSnapshot = (String, Vec<u8>, Vec<u8>, StoreFiles);

    pub(super) fn bug_2902_store_snapshot(store: &Path) -> StoreSnapshot {
        fn files(dir: &Path, out: &mut StoreFiles) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() == ".git" {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    files(&entry.path(), out);
                } else {
                    out.insert(entry.path(), std::fs::read(entry.path()).unwrap());
                }
            }
        }
        let mut checkout = StoreFiles::new();
        files(store, &mut checkout);
        (
            git::head_sha(store).unwrap(),
            bug_2902_git(store, &["for-each-ref", "refs/heads/"]),
            bug_2902_git(store, &["ls-files", "-s", "-v"]),
            checkout,
        )
    }

    fn bug_2902_origin_claim(root: &Path, store: &Path, scope: &str) -> Vec<u8> {
        let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(scope));
        let tip = bug_2902_origin_tip(root, store);
        bug_2902_git(&root.join("origin.git"), &["show", &format!("{tip}:{rel}")])
    }

    fn bug_2902_local_commit(store: &Path, file: &str) {
        std::fs::write(store.join(file), file).unwrap();
        bug_2902_git(store, &["add", "--", file]);
        bug_2902_git(store, &["commit", "-m", file]);
    }

    fn bug_2902_snapshot_after_refresh(
        store: &Path,
        after_snapshot: impl FnOnce() + 'static,
    ) -> std::rc::Rc<std::cell::OnceCell<StoreSnapshot>> {
        let snapshot = std::rc::Rc::new(std::cell::OnceCell::new());
        let capture = snapshot.clone();
        let store = store.to_path_buf();
        AFTER_PRUNE_SALVAGE.set(Some(Box::new(move |_| {
            capture.set(bug_2902_store_snapshot(&store)).unwrap();
            after_snapshot();
        })));
        snapshot
    }

    #[test]
    fn bug_2902_dirty_store_refuses_before_removal() {
        let (dir, store, holder) = bug_2902_fixture();
        let root = dir.path();
        let claim = bug_2902_origin_claim(root, &store, &holder.scope);
        let tip = bug_2902_origin_tip(root, &store);
        std::fs::write(store.join("objects/BUG/000/BUG-node-1.yaml"), b"pending").unwrap();
        let before = bug_2902_store_snapshot(&store);
        let error = release_stale_foreign_claim(&store, &holder).unwrap_err();
        assert!(git::is_dirty_store_refusal(&error), "{error:#}");
        let (ok, report) = bug_2902_prune(root, true);
        assert!(!ok && report.contains("Released 0 of 1"), "{report}");
        let mut after = bug_2902_store_snapshot(&store);
        after.3.retain(|path, _| before.3.contains_key(path));
        assert_eq!(after, before);
        assert_eq!(bug_2902_origin_tip(root, &store), tip);
        assert_eq!(bug_2902_origin_claim(root, &store, &holder.scope), claim);
    }

    #[test]
    fn bug_2902_accepted_push_publishes_only_removal_and_rebases_local_commit() {
        let (dir, store, holder) = bug_2902_fixture();
        let root = dir.path();
        let peer = root.join("peer");
        let branch = git::current_branch(&store).unwrap();
        bug_2902_git(root, &["clone", "-b", &branch, "origin.git", "peer"]);
        git::configure_user(&peer, "Test", "test@example.com").unwrap();
        bug_2902_local_commit(&peer, "peer-file");
        bug_2902_git(&peer, &["push", "origin", "HEAD"]);
        let parent = git::head_sha(&peer).unwrap();
        bug_2902_local_commit(&store, "offline");
        let before = bug_2902_snapshot_after_refresh(&store, || {});
        assert_eq!(
            bug_2902_release(&store, &holder),
            StaleClaim::Released("origin".into())
        );
        let tip = bug_2902_origin_tip(root, &store);
        let origin = root.join("origin.git");
        let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(&holder.scope));
        let commit = bug_2902_git(&origin, &["show", "--format=%P", "--name-status", &tip]);
        assert_eq!(commit, format!("{parent}\n\nD\t{rel}\n").as_bytes());
        assert_eq!(&bug_2902_store_snapshot(&store), before.get().unwrap());
        assert!(claim_path(&store, &holder.scope).exists());
        git::pull_rebase(&store, "origin", &branch).unwrap();
        assert!(!claim_path(&store, &holder.scope).exists());
        let local = bug_2902_git(&store, &["log", "-1", "--format=%P%n%s"]);
        assert_eq!(local, format!("{tip}\noffline\n").as_bytes());
    }

    #[test]
    fn bug_2902_unpushed_claim_change_is_preserved() {
        let (dir, store, holder) = bug_2902_fixture();
        let root = dir.path();
        let tip = bug_2902_origin_tip(root, &store);
        let claim = bug_2902_origin_claim(root, &store, &holder.scope);
        let mut changed = holder.clone();
        changed.agent = "offline".into();
        let path = claim_path(&store, &holder.scope);
        std::fs::write(path, toml::to_string(&changed).unwrap()).unwrap();
        bug_2902_git(&store, &["commit", "-am", "change claim offline"]);
        assert_eq!(bug_2902_release(&store, &holder), StaleClaim::Changed);
        assert_eq!(bug_2902_origin_tip(root, &store), tip);
        assert_eq!(bug_2902_origin_claim(root, &store, &holder.scope), claim);
        assert_eq!(list_claims(&store), vec![changed]);
    }

    #[test]
    fn bug_2902_concurrent_remote_commit_is_preserved_and_retry_releases() {
        let (dir, store, holder) = bug_2902_fixture();
        let root = dir.path();
        let peer = root.join("peer");
        let branch = git::current_branch(&store).unwrap();
        bug_2902_git(root, &["clone", "-b", &branch, "origin.git", "peer"]);
        git::configure_user(&peer, "Test", "test@example.com").unwrap();
        bug_2902_local_commit(&peer, "peer-file");
        let peer_head = git::head_sha(&peer).unwrap();
        let before = bug_2902_snapshot_after_refresh(&store, move || {
            bug_2902_git(&peer, &["push", "origin", "HEAD"]);
        });
        let error = release_stale_foreign_claim(&store, &holder).unwrap_err();
        assert!(error.to_string().contains("not released"), "{error:#}");
        assert_eq!(bug_2902_origin_tip(root, &store), peer_head);
        assert_eq!(&bug_2902_store_snapshot(&store), before.get().unwrap());
        assert_eq!(
            bug_2902_release(&store, &holder),
            StaleClaim::Released("origin".into())
        );
        assert!(claim_path(&store, &holder.scope).exists());
        let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(&holder.scope));
        assert!(read_claim_at_tip(&root.join("origin.git"), &branch, &rel)
            .unwrap()
            .is_none());
    }

    #[test]
    fn bug_2902_lost_push_response_leaves_store_unchanged() {
        let (dir, store, holder) = bug_2902_fixture();
        let root = dir.path();
        let script = bug_2902_hook(root, "#!/bin/sh\nkill -KILL \"$PPID\"\n");
        std::fs::rename(script, root.join("origin.git/hooks/post-receive")).unwrap();
        let before = bug_2902_snapshot_after_refresh(&store, || {});
        let error = release_stale_foreign_claim(&store, &holder).unwrap_err();
        assert!(
            error.to_string().contains("may have been released"),
            "{error:#}"
        );
        assert_ne!(bug_2902_origin_tip(root, &store), before.get().unwrap().0);
        assert_eq!(&bug_2902_store_snapshot(&store), before.get().unwrap());
        assert_eq!(bug_2902_release(&store, &holder), StaleClaim::Changed);
    }

    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_unconfirmed_push_says_whether_a_push_was_started() {
        let (_dir, store, _holder) = bug_2902_fixture();
        let branch = git::current_branch(&store).unwrap();
        let not_started = git::push_exact_outcome(&store, "origin", "", &branch);
        let message = unreleased_claim_error(not_started).to_string();
        assert!(
            message.contains("claim remains and nothing was pushed"),
            "{message}"
        );
        assert!(!message.contains("may have been released"), "{message}");
        let started = Ok(git::PushOutcome::Failed {
            kind: git::PushFailure::Other,
            stderr: "connection reset".into(),
        });
        let message = unreleased_claim_error(started).to_string();
        assert!(message.contains("may have been released"), "{message}");
        assert!(!message.contains("nothing was pushed"), "{message}");
    }

    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_claims_missing_on_origin_reviewer_removed_here_implementer_kept() {
        let (dir, store, holder) = bug_2902_fixture();
        let root = dir.path();
        let branch = git::current_branch(&store).unwrap();
        let back = format!("+HEAD~1:refs/heads/{branch}");
        bug_2902_git(&store, &["push", "origin", &back]);
        let tip = bug_2902_origin_tip(root, &store);
        let mut review = holder.clone();
        review.scope = "REVIEW-3".into();
        review.host = "review-host".into();
        review.review_verb = true;
        let path = claim_path(&store, &review.scope);
        std::fs::write(&path, toml::to_string(&review).unwrap()).unwrap();
        bug_2902_git(&store, &["add", LEASES_SUBDIR]);
        bug_2902_git(&store, &["commit", "-m", "unpublished review claim"]);
        bug_2902_local_commit(&store, "offline");

        let (ok, report) = bug_2902_prune(root, true);
        assert!(ok && report.contains("Released 0 of 2"), "{report}");
        assert!(report.contains("removed REVIEW-3 here"), "{report}");
        assert!(report.contains("kept cross-clone BUG-2586"), "{report}");
        assert!(!path.exists());
        let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(&review.scope));
        let commit = bug_2902_git(&store, &["show", "--format=", "--name-status", "HEAD"]);
        assert_eq!(commit, format!("D\t{rel}\n").as_bytes());
        assert!(!git::has_tracked_changes_checked(&store).unwrap());

        let (ok, report) = bug_2902_prune(root, true);
        assert!(ok && !report.contains("REVIEW-3"), "{report}");
        git::pull_rebase(&store, "origin", &branch).unwrap();
        assert_eq!(list_claims(&store), vec![holder]);
        assert!(store.join("offline").exists());
        assert_eq!(bug_2902_origin_tip(root, &store), tip);

        // A replacement another writer staged (worktree back at HEAD) survives.
        std::fs::write(&path, toml::to_string(&review).unwrap()).unwrap();
        bug_2902_git(&store, &["add", LEASES_SUBDIR]);
        bug_2902_git(&store, &["commit", "-m", "review claim again"]);
        let head = bug_2902_git(&store, &["rev-parse", "HEAD"]);
        let mut newer = review.clone();
        newer.heartbeat_at = "2001-01-01T00:00:00Z".into();
        std::fs::write(&path, toml::to_string(&newer).unwrap()).unwrap();
        bug_2902_git(&store, &["add", &rel]);
        std::fs::write(&path, toml::to_string(&review).unwrap()).unwrap();
        let outcome = remove_local_only_claim(
            &store,
            &path,
            &rel,
            &review,
            &store_checkout(&store).unwrap(),
        )
        .unwrap();
        assert_eq!(outcome, StaleClaim::Changed);
        let staged = bug_2902_git(&store, &["show", &format!(":{rel}")]);
        assert_eq!(parse_claim(&staged), Some(newer));
        assert_eq!(read_claim(&path), Some(review));
        assert_eq!(bug_2902_git(&store, &["rev-parse", "HEAD"]), head);
    }

    /// A reviewer claim that only this store's own commits contain.
    fn bug_2902_unpublished_review(store: &Path, holder: &Claim) -> (Claim, PathBuf, String) {
        let mut review = holder.clone();
        review.scope = "REVIEW-4".into();
        review.host = "review-host".into();
        review.review_verb = true;
        let path = claim_path(store, &review.scope);
        std::fs::write(&path, toml::to_string(&review).unwrap()).unwrap();
        bug_2902_git(store, &["add", LEASES_SUBDIR]);
        bug_2902_git(store, &["commit", "-m", "unpublished review claim"]);
        let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(&review.scope));
        (review, path, rel)
    }

    type Bug2902ClaimState = (Vec<u8>, u32, Vec<u8>, Vec<u8>, String);

    /// Bytes, mode, index entry, HEAD and origin tip: what a refused removal keeps.
    fn bug_2902_claim_state(
        root: &Path,
        store: &Path,
        path: &Path,
        rel: &str,
    ) -> Bug2902ClaimState {
        use std::os::unix::fs::PermissionsExt;
        (
            std::fs::read(path).unwrap(),
            std::fs::metadata(path).unwrap().permissions().mode(),
            bug_2902_git(store, &["ls-files", "-s", "--", rel]),
            bug_2902_git(store, &["rev-parse", "HEAD"]),
            bug_2902_origin_tip(root, store),
        )
    }

    fn bug_2902_git_dir(store: &Path) -> PathBuf {
        let out = bug_2902_git(store, &["rev-parse", "--absolute-git-dir"]);
        PathBuf::from(String::from_utf8(out).unwrap().trim())
    }

    // trace:BUG-2902 | ai:claude
    // The commit fails through the injected step, not a read-only objects dir
    // (a runner can still write there). The chmod changes the ctime, so once
    // a second has passed since the commit, `diff-files` reports the claim
    // stat-dirty and the removal stops early as Changed. Refreshing the index
    // keeps the claim clean.
    // trace:BUG-2958 | ai:claude
    #[test]
    fn bug_2902_local_removal_refused_commit_keeps_claim_exactly() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store, holder) = bug_2902_fixture();
        let (review, path, rel) = bug_2902_unpublished_review(&store, &holder);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        bug_2902_git(&store, &["update-index", "-q", "--refresh"]);
        let before = bug_2902_claim_state(dir.path(), &store, &path, &rel);
        let mut committed = false;
        let result = remove_local_only_claim_with(
            &store,
            &path,
            &rel,
            &review,
            &store_checkout(&store).unwrap(),
            |_msg| {
                committed = true;
                assert!(!path.exists(), "the claim is removed before the commit");
                anyhow::bail!("commit refused")
            },
        );
        assert!(committed, "the removal reached its commit step: {result:?}");
        let error = result.unwrap_err();
        assert!(
            format!("{error:#}").contains("the claim was not removed"),
            "{error:#}"
        );
        assert_eq!(
            bug_2902_claim_state(dir.path(), &store, &path, &rel),
            before
        );
    }

    /// A claim another writer installs while the removal's commit fails is a
    /// successor: the rollback keeps it and does not write the old claim over it.
    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_local_removal_rollback_keeps_a_successor_claim() {
        let (_dir, store, holder) = bug_2902_fixture();
        let (review, path, rel) = bug_2902_unpublished_review(&store, &holder);
        let head = bug_2902_git(&store, &["rev-parse", "HEAD"]);
        let mut successor = review.clone();
        successor.host = "successor-host".into();
        successor.heartbeat_at = "2001-01-01T00:00:00Z".into();
        let error = remove_local_only_claim_with(
            &store,
            &path,
            &rel,
            &review,
            &store_checkout(&store).unwrap(),
            |_msg| {
                assert!(!path.exists(), "the claim is removed before the commit");
                std::fs::write(&path, toml::to_string(&successor).unwrap()).unwrap();
                anyhow::bail!("commit failed")
            },
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("a new claim was written"),
            "{error:#}"
        );
        assert_eq!(read_claim(&path), Some(successor));
        assert_eq!(bug_2902_git(&store, &["rev-parse", "HEAD"]), head);
    }

    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_local_removal_mode_only_change_removes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store, holder) = bug_2902_fixture();
        let (review, path, rel) = bug_2902_unpublished_review(&store, &holder);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = bug_2902_claim_state(dir.path(), &store, &path, &rel);
        let outcome = remove_local_only_claim(
            &store,
            &path,
            &rel,
            &review,
            &store_checkout(&store).unwrap(),
        )
        .unwrap();
        assert_eq!(outcome, StaleClaim::Changed);
        assert_eq!(
            bug_2902_claim_state(dir.path(), &store, &path, &rel),
            before
        );
    }

    // trace:BUG-2902 | ai:claude
    #[test]
    fn bug_2902_local_removal_failed_comparison_removes_nothing() {
        let (dir, store, holder) = bug_2902_fixture();
        let (review, path, rel) = bug_2902_unpublished_review(&store, &holder);
        let before = bug_2902_claim_state(dir.path(), &store, &path, &rel);
        let index = bug_2902_git_dir(&store).join("index");
        let index_bytes = std::fs::read(&index).unwrap();
        std::fs::write(&index, "not an index").unwrap();
        let error = remove_local_only_claim(
            &store,
            &path,
            &rel,
            &review,
            &store_checkout(&store).unwrap(),
        )
        .unwrap_err();
        std::fs::write(&index, index_bytes).unwrap();
        assert!(
            format!("{error:#}").contains("cannot compare the claim with HEAD"),
            "{error:#}"
        );
        assert_eq!(
            bug_2902_claim_state(dir.path(), &store, &path, &rel),
            before
        );
    }

    #[test]
    fn bug_2902_prune_continues_after_error() {
        let (dir, store, mut other) = bug_2902_fixture();
        let stem = sanitize_scope(&other.scope);
        other.scope = "REVIEW-2".into();
        other.host = "review-host".into();
        other.review_verb = true;
        bug_2902_seed(&store, &other);
        bug_2902_hook(dir.path(), &format!("#!/bin/sh\nread old new ref\ngit cat-file -e \"$new:{LEASES_SUBDIR}/{stem}.toml\"\n"));
        let (ok, report) = bug_2902_prune(dir.path(), true);
        assert!(!ok && report.contains("Released 1 of 2"), "{report}");
        bug_2902_check_origin_then_pull(dir.path(), &store, &[&other.scope]);
        let scopes: Vec<_> = list_claims(&store).into_iter().map(|c| c.scope).collect();
        assert_eq!(scopes, ["BUG-2586"]);
    }

    // trace:BUG-2655 | ai:codex
    fn bug2655_fixture(root: &Path) -> (PathBuf, Claim) {
        let old_store = bug2586_store(root);
        let store = root.join(".aida-store");
        std::fs::rename(old_store, &store).unwrap();
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        std::fs::write(
            root.join(".aida/config.toml"),
            "store_path = \".aida-store\"\n",
        )
        .unwrap();
        let code = root.join("code");
        aida_core::git_ops::init(&code).unwrap();
        aida_core::git_ops::configure_user(&code, "Test", "test@example.com").unwrap();
        std::fs::write(code.join(".gitignore"), ".aida/\n").unwrap();
        std::fs::write(code.join("source"), "original\n").unwrap();
        aida_core::git_ops::add(&code, &[".gitignore", "source"]).unwrap();
        aida_core::git_ops::commit(&code, "seed code").unwrap();
        let mut holder = session_claim("old-node", &hostname(), u32::MAX, "2000-01-01T00:00:00Z");
        holder.scope = "BUG-2586".into();
        holder.started_at = holder.heartbeat_at.clone();
        holder.clone_path = canonical_clone_path(&code);
        holder.claim_id = Some("dead-generation".into());
        holder.lease_id = Some("old-lease".into());
        let record = serde_json::json!({
            "lease_id": "old-lease", "spec": "BUG-2586", "vendor": "codex",
            "pid": u32::MAX, "log_path": "unused", "claim": holder, "seat_path": code,
            "started_at": "2000-01-01T00:00:01Z", "exited_at": "2000-01-01T00:00:02Z"
        });
        std::fs::create_dir_all(code.join(".aida/lanes")).unwrap();
        std::fs::write(
            code.join(".aida/lanes/headless-old-lease.json"),
            record.to_string(),
        )
        .unwrap();
        let path = claim_path(&store, &holder.scope);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, toml::to_string(&holder).unwrap()).unwrap();
        aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
        aida_core::git_ops::commit(&store, "expired exited holder").unwrap();
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        (store, holder)
    }

    #[test]
    // trace:BUG-2739 | ai:codex
    fn bug2739_targeted_shared_heal_reports_held_store_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2655_fixture(dir.path());
        let id = format!("shared-{}", holder.claim_id.as_deref().unwrap());
        let finding = crate::doctor_root::targeted_stale_finding(dir.path(), &id)
            .unwrap()
            .expect("eligible shared claim without a local lease");
        assert_eq!(finding.0.id, id);
        assert!(
            crate::doctor_root::targeted_stale_finding(dir.path(), "shared-other")
                .unwrap()
                .is_none()
        );
        std::fs::create_dir_all(store.join(".aida")).unwrap();
        let lock = std::fs::File::create(aida_core::db::store_write_lock_path(&store)).unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let error = heal_exited_claim(&store, &holder).unwrap_err().to_string();
        assert!(
            error.contains("timed out waiting for store write lock"),
            "{error}"
        );
        assert_eq!(
            read_claim(&claim_path(&store, &holder.scope)).as_ref(),
            Some(&holder)
        );
        drop(lock);
        use aida_core::git_ops as git;
        let mut duplicate = holder.clone();
        duplicate.scope = "other-scope".into();
        std::fs::write(
            claim_path(&store, &duplicate.scope),
            toml::to_string(&duplicate).unwrap(),
        )
        .unwrap();
        assert!(crate::doctor_root::targeted_stale_finding(dir.path(), &id)
            .unwrap_err()
            .to_string()
            .contains("ambiguous shared claim ID"));
        git::add(&store, &[LEASES_SUBDIR]).unwrap();
        git::commit(&store, "duplicate generation at origin").unwrap();
        let branch = git::current_branch(&store).unwrap();
        assert!(git::push(&store, "origin", &branch).unwrap());
        let tip = git::head_sha(&store).unwrap();
        assert!(git::rollback_commit_if_head_matches(&store, &tip).unwrap());
        let generation = holder.claim_id.as_deref().unwrap();
        let unique = claim_by_generation(&store, generation).unwrap();
        assert_eq!(unique.as_ref(), Some(&holder));
        let error = heal_exited_claim(&store, &holder).unwrap_err().to_string();
        assert!(error.contains("ambiguous shared claim ID"), "{error}");
        let selected = claim_path(&store, &holder.scope);
        assert_eq!(read_claim(&selected).as_ref(), Some(&holder));
        let other = claim_path(&store, &duplicate.scope);
        assert_eq!(read_claim(&other), Some(duplicate));
        std::fs::write(other, "invalid toml").unwrap();
        assert!(claim_by_generation(&store, generation).is_err());
    }

    #[test]
    // trace:BUG-2868 | ai:codex
    fn bug2868_release_keeps_a_successor_and_removes_own_or_unbound_claim() {
        use aida_core::git_ops as git;
        use ReleaseClaimOutcome::*;
        let dir = tempfile::tempdir().unwrap();
        let (store, mut holder) = bug2655_fixture(dir.path());
        let path = claim_path(&store, &holder.scope);
        let root = PathBuf::from(&holder.clone_path);
        let release = |id| release_claim(&store, "BUG-2586", &root, id);
        assert_eq!(release("older-lease"), OtherLease);
        assert_eq!(read_claim(&path), Some(holder.clone()));
        assert_eq!(release("old-lease"), NoNotice);
        assert!(!path.exists());
        holder.lease_id = None;
        for clone_path in [holder.clone_path.clone(), String::new()] {
            holder.clone_path = clone_path;
            std::fs::write(&path, toml::to_string(&holder).unwrap()).unwrap();
            git::add(&store, &[LEASES_SUBDIR]).unwrap();
            git::commit(&store, "legacy holder").unwrap();
            assert_eq!(release("old-lease"), NoNotice);
            assert!(!path.exists());
        }
        std::fs::write(&path, "invalid claim").unwrap();
        git::add(&store, &[LEASES_SUBDIR]).unwrap();
        git::commit(&store, "broken claim").unwrap();
        let branch = git::current_branch(&store).unwrap();
        assert!(git::push(&store, "origin", &branch).unwrap());
        let broken = git::head_sha(&store).unwrap();
        release("old-lease");
        assert!(!path.exists());
        assert_ne!(git::head_sha(&store).unwrap(), broken);
        assert_eq!(
            git::remote_branch_head_sha(&store, "origin", &branch).unwrap(),
            git::head_sha(&store).unwrap()
        );
    }

    #[test]
    // trace:BUG-2868 | ai:codex
    fn bug2868_origin_successor_survives_release() {
        bug2868_release_with_origin_successor(true, "old-lease");
    }

    #[test]
    // trace:BUG-2868 | ai:codex
    fn bug2868_ending_origin_successor_releases_its_claim() {
        bug2868_release_with_origin_successor(false, "another-lease");
    }

    fn bug2868_release_with_origin_successor(broken_local: bool, ending_lease: &str) {
        use aida_core::git_ops as git;
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2655_fixture(dir.path());
        let root = Path::new(&holder.clone_path);
        let path = claim_path(&store, &holder.scope);
        if broken_local {
            std::fs::write(&path, "invalid claim").unwrap();
            git::add(&store, &[LEASES_SUBDIR]).unwrap();
            git::commit(&store, "broken claim").unwrap();
        }
        let mut successor = holder.clone();
        successor.lease_id = Some("another-lease".into());
        successor.claim_id = Some("successor".into());
        std::fs::write(&path, toml::to_string(&successor).unwrap()).unwrap();
        git::add(&store, &[LEASES_SUBDIR]).unwrap();
        git::commit(&store, "successor").unwrap();
        let tip = git::head_sha(&store).unwrap();
        assert!(git::rollback_commit_if_head_matches(&store, &tip).unwrap());
        let branch = git::current_branch(&store).unwrap();
        assert!(git::push_exact(&store, "origin", &tip, &branch).unwrap());
        assert_eq!(read_claim(&path), (!broken_local).then_some(holder.clone()));
        let outcome = release_claim(&store, &holder.scope, root, ending_lease);
        let head = git::head_sha(&store).unwrap();
        if ending_lease == "old-lease" {
            assert_eq!(outcome, ReleaseClaimOutcome::OtherLease);
            assert_eq!(head, tip);
            assert_eq!(read_claim(&path), Some(successor));
        } else {
            assert_eq!(outcome, ReleaseClaimOutcome::NoNotice);
            assert!(!path.exists());
            assert_ne!(head, tip);
            let origin_head = git::remote_branch_head_sha(&store, "origin", &branch).unwrap();
            assert_eq!(origin_head, head);
        }
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_force_reclaims_expired_exited_holder_without_local_lease() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2655_fixture(dir.path());
        assert!(exited_holder_is_dead(&holder, Utc::now()));
        assert!(acquire_claim_bound(
            &store,
            "BUG-2586",
            dir.path(),
            "codex",
            false,
            false,
            Some("new-lease")
        )
        .is_err());
        let (_, receipt) = acquire_claim_bound(
            &store,
            "BUG-2586",
            dir.path(),
            "codex",
            false,
            true,
            Some("new-lease"),
        )
        .unwrap();
        let successor = receipt.unwrap();
        assert_ne!(successor.claim_id, holder.claim_id);
        assert!(!heal_exited_claim(&store, &holder).unwrap());
        assert_eq!(read_claim(&claim_path(&store, "BUG-2586")), Some(successor));
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_force_refuses_fresh_or_live_creator_preserving_claim() {
        for fresh in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (store, mut holder) = bug2655_fixture(dir.path());
            if fresh {
                holder.heartbeat_at = Utc::now().to_rfc3339();
            } else {
                holder.pid = std::process::id();
                holder.pid_start_time = crate::process_probe::process_start_identity(holder.pid);
            }
            std::fs::write(
                claim_path(&store, &holder.scope),
                toml::to_string(&holder).unwrap(),
            )
            .unwrap();
            aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
            aida_core::git_ops::commit(&store, "holder still protected").unwrap();
            let branch = aida_core::git_ops::current_branch(&store).unwrap();
            assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
            let error = acquire_claim_bound(
                &store,
                &holder.scope,
                dir.path(),
                "codex",
                false,
                true,
                Some("new-lease"),
            )
            .unwrap_err()
            .to_string();
            // A refusal never prescribes a heal the heal path would refuse.
            // trace:BUG-2773 | ai:claude
            assert!(!error.contains("doctor heal stale-leases --id"), "{error}");
            assert!(error.contains("not eligible for"), "{error}");
            assert_eq!(read_claim(&claim_path(&store, &holder.scope)), Some(holder));
        }
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_death_requires_expiry_dead_creator_exact_exited_worker_and_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, holder) = bug2655_fixture(dir.path());
        let mut changed = holder.clone();
        changed.heartbeat_at = Utc::now().to_rfc3339();
        assert!(!exited_holder_is_dead(&changed, Utc::now()));
        changed = holder.clone();
        changed.pid = std::process::id();
        changed.pid_start_time = crate::process_probe::process_start_identity(changed.pid);
        assert!(!exited_holder_is_dead(&changed, Utc::now()));
        changed = holder.clone();
        changed.pid_namespace = Some(crate::agent_registry::current_pid_namespace().unwrap() ^ 1);
        assert!(!exited_holder_is_dead(&changed, Utc::now()));
        changed = holder.clone();
        changed.host = "other-host".into();
        assert!(!exited_holder_is_dead(&changed, Utc::now()));
        let path = Path::new(&holder.clone_path).join(".aida/lanes/headless-old-lease.json");
        let original = std::fs::read_to_string(&path).unwrap();
        let mut record: serde_json::Value = serde_json::from_str(&original).unwrap();
        record["exited_at"] = serde_json::Value::Null;
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(!exited_holder_is_dead(&holder, Utc::now()));
        record = serde_json::from_str(&original).unwrap();
        record["pid"] = std::process::id().into();
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(!exited_holder_is_dead(&holder, Utc::now()));
        record = serde_json::from_str(&original).unwrap();
        record["lease_id"] = "successor".into();
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(!exited_holder_is_dead(&holder, Utc::now()));
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_process_death_requires_absence_or_same_boot_reuse() {
        let pid = std::process::id();
        let start = aida_core::process_probe::ProbeSource::system()
            .capture(pid)
            .unwrap()
            .start;
        let (boot, ticks) = aida_core::process_probe::parse_start_identity(&start).unwrap();
        let namespace = crate::agent_registry::current_pid_namespace();
        let dead = |start: &str| {
            crate::ownership::reader::local_claim_process_is_dead(pid, Some(start), namespace)
        };
        assert!(!dead(&start));
        assert!(dead(&format!("linux:{boot}:{}", ticks + 1)));
        let other_boot = if boot == "00000000-0000-0000-0000-000000000000" {
            "11111111-1111-1111-1111-111111111111"
        } else {
            "00000000-0000-0000-0000-000000000000"
        };
        assert!(!dead(&format!("linux:{other_boot}:{}", ticks + 1)));
        assert!(!dead(&format!("linux-starttime:{}", ticks + 1)));
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_force_preserves_dirty_seat_before_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2655_fixture(dir.path());
        let root = Path::new(&holder.clone_path);
        std::fs::write(root.join("source"), "force salvage\n").unwrap();
        acquire_claim_bound(
            &store,
            &holder.scope,
            dir.path(),
            "codex",
            false,
            true,
            Some("new-lease"),
        )
        .unwrap();
        assert_ne!(
            read_claim(&claim_path(&store, &holder.scope)),
            Some(holder.clone())
        );
        fn saved(path: &Path) -> bool {
            std::fs::read_dir(path).unwrap().flatten().any(|entry| {
                if entry.path().is_dir() {
                    saved(&entry.path())
                } else {
                    std::fs::read_to_string(entry.path())
                        .is_ok_and(|s| s.contains("+force salvage"))
                }
            })
        }
        assert!(saved(&root.join(".aida")));
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_unknown_rebound_lease_refuses_force_and_heal() {
        for unreadable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (store, holder) = bug2655_fixture(dir.path());
            let root = Path::new(&holder.clone_path);
            let path = crate::leases::lease_path(root, "old-lease");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            // The old exited record remains, but the lease has rebound to us.
            let lease = serde_json::json!({
                "id": "old-lease", "scope": holder.scope, "slug": "bug", "owner": "test",
                "worktree_path": root, "branch": "main", "started_at": Utc::now(),
                "hostname": hostname(), "active_pid": std::process::id(),
                "active_pid_start_time": crate::process_probe::process_start_identity(std::process::id()),
                "pid_namespace": crate::agent_registry::current_pid_namespace()
            });
            let lease: crate::leases::SessionLease = serde_json::from_value(lease).unwrap();
            std::fs::write(&path, toml::to_string(&lease).unwrap()).unwrap();
            assert!(!exited_holder_is_dead(&holder, Utc::now()));
            if unreadable {
                // A directory deterministically fails read_to_string even under root.
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, "not valid TOML [").unwrap();
            }
            assert!(!exited_holder_is_dead(&holder, Utc::now()));
            assert!(!heal_exited_claim(&store, &holder).unwrap());
            assert!(acquire_claim_bound(
                &store,
                &holder.scope,
                dir.path(),
                "codex",
                false,
                true,
                Some("new-lease")
            )
            .is_err());
            assert_eq!(read_claim(&claim_path(&store, &holder.scope)), Some(holder));
        }
    }

    #[test]
    // trace:TASK-dba5aefa4a8f4b11ae8f4609ac7dd19a-019 | ai:codex
    fn task_019_malformed_bound_lease_stderr_hides_nonseat_checkout() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        if crate::test_env::is_path_isolated_process() {
            let root = std::env::current_dir().unwrap();
            let (_, mut holder) = bug2655_fixture(&root);
            let lease = crate::leases::lease_path(Path::new(&holder.clone_path), "old-lease");
            std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
            // An unterminated string makes the parser quote the path in its error.
            std::fs::write(lease, format!("worktree_path = \"{}\n", holder.clone_path)).unwrap();
            for kind in [Some(true), None, Some(false)] {
                holder.checkout_is_primary = kind;
                eprintln!("holder kind: {kind:?}");
                assert!(!exited_holder_is_dead(&holder, Utc::now()), "{kind:?}");
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let stderr_file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        let mut child = Command::new(crate::aida_bin::current_executable_path().unwrap())
            .current_dir(dir.path())
            .env("TMPDIR", dir.path())
            .env("AIDA_TEST_PATH_CHILD", name)
            .args(["--exact", "--nocapture", "--test-threads=1", name])
            .stdout(Stdio::null())
            .stderr(stderr_file.reopen().unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("malformed bound lease test child timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let stderr = std::fs::read_to_string(stderr_file.path()).unwrap();
        assert!(status.success(), "{stderr}");
        let checkout = canonical_clone_path(&dir.path().join("code"));
        let message = "shared claim retained: cannot read exact lease old-lease";
        let diagnostics: Vec<_> = stderr.split("holder kind: ").skip(1).collect();
        assert_eq!(diagnostics.len(), 3, "{stderr}");
        for (kind, detail) in [("primary", diagnostics[0]), ("unknown", diagnostics[1])] {
            assert!(
                !detail.contains(&checkout),
                "{kind} holder exposed its checkout: {detail}"
            );
            assert!(
                detail.lines().any(|line| line == message),
                "{kind} holder did not emit the redacted lease warning: {detail}"
            );
        }
        assert!(diagnostics[2].contains(&format!("{message}: ")), "{stderr}");
        assert!(diagnostics[2].contains(&checkout), "{stderr}");
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_missing_seat_evidence_retains_claim() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2655_fixture(dir.path());
        let path = Path::new(&holder.clone_path).join(".aida/lanes/headless-old-lease.json");
        let mut record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        record.as_object_mut().unwrap().remove("seat_path");
        std::fs::write(path, record.to_string()).unwrap();
        assert!(heal_exited_claim(&store, &holder).is_err());
        assert!(acquire_claim_bound(
            &store,
            &holder.scope,
            dir.path(),
            "codex",
            false,
            true,
            Some("new-lease")
        )
        .is_err());
        assert_eq!(read_claim(&claim_path(&store, &holder.scope)), Some(holder));
    }

    #[test]
    // trace:BUG-2655 | ai:codex
    fn bug2655_doctor_lists_and_heals_only_exact_shared_claim_with_dirty_salvage() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2655_fixture(dir.path());
        let root = Path::new(&holder.clone_path);
        let seat = dir.path().join("sibling-seat");
        let out = crate::test_git::git_command()
            .current_dir(root)
            .args(["worktree", "add", "-b", "dirty-seat"])
            .arg(&seat)
            .output()
            .unwrap();
        assert!(out.status.success());
        let record_path = root.join(".aida/lanes/headless-old-lease.json");
        let mut record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
        record["seat_path"] = serde_json::to_value(&seat).unwrap();
        std::fs::write(record_path, record.to_string()).unwrap();
        std::fs::write(seat.join("source"), "dirty work\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("source")).unwrap(),
            "original\n"
        );
        let findings = crate::doctor_root::collect_doctor_findings_at(
            dir.path(),
            &aida_core::RequirementsStore::default(),
            Some("leases"),
            Path::new("/proc"),
            None,
        )
        .unwrap();
        let id = format!("shared-{}", holder.claim_id.as_deref().unwrap());
        let finding = findings
            .iter()
            .find(|f| f.id == id)
            .expect("shared claim listed without local lease");
        assert!(finding.action.contains(&format!("--id {id}")));
        // An unrelated generation remains untouched.
        let mut other = holder.clone();
        other.scope = "TASK-unrelated".into();
        other.claim_id = Some("other-generation".into());
        std::fs::write(
            claim_path(&store, &other.scope),
            toml::to_string(&other).unwrap(),
        )
        .unwrap();
        aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
        aida_core::git_ops::commit(&store, "unrelated claim").unwrap();
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        assert!(heal_exited_claim(&store, &holder).unwrap());
        assert!(!claim_path(&store, &holder.scope).exists());
        assert_eq!(read_claim(&claim_path(&store, &other.scope)), Some(other));
        assert_eq!(
            std::fs::read_to_string(seat.join("source")).unwrap(),
            "dirty work\n"
        );
        let patches = Path::new(&holder.clone_path).join(".aida");
        fn contains_patch(path: &Path) -> bool {
            std::fs::read_dir(path).unwrap().flatten().any(|e| {
                if e.path().is_dir() {
                    contains_patch(&e.path())
                } else {
                    std::fs::read_to_string(e.path()).is_ok_and(|s| s.contains("+dirty work"))
                }
            })
        }
        assert!(
            contains_patch(&patches),
            "dirty work saved before claim release"
        );
    }

    // The 01a1f4f93790 record shape: an implementer admission that failed
    // before its agent spawned. Bound claim, process_backed = false, TTL 1800,
    // heartbeat long expired, creator pid gone, recorded on this host, and NO
    // local lease and NO lane record for its lease id.
    // trace:BUG-2697 | ai:claude
    fn bug2697_never_spawned_fixture(root: &Path) -> (PathBuf, Claim) {
        let (store, mut holder) = bug2655_fixture(root);
        let clone = PathBuf::from(&holder.clone_path);
        std::fs::remove_file(clone.join(".aida/lanes/headless-old-lease.json")).unwrap();
        holder.claim_id = Some("f750a6d1-0000-4000-8000-000000000000".into());
        holder.lease_id = Some("01a1f4f93790".into());
        holder.agent = "implementer".into();
        assert!(!holder.process_backed);
        assert_eq!(holder.ttl_secs, DEFAULT_TTL_SECS);
        std::fs::write(
            claim_path(&store, &holder.scope),
            toml::to_string(&holder).unwrap(),
        )
        .unwrap();
        aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
        aida_core::git_ops::commit(&store, "abandoned admission claim").unwrap();
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        (store, holder)
    }

    #[test]
    // trace:BUG-2697 | ai:claude
    fn bug2697_doctor_reports_and_heals_a_claim_whose_admission_never_spawned() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2697_never_spawned_fixture(dir.path());
        assert!(exited_holder_is_dead(&holder, Utc::now()));
        let findings = crate::doctor_root::collect_doctor_findings_at(
            dir.path(),
            &aida_core::RequirementsStore::default(),
            Some("leases"),
            Path::new("/proc"),
            None,
        )
        .unwrap();
        let id = format!("shared-{}", holder.claim_id.as_deref().unwrap());
        let finding = findings
            .iter()
            .find(|f| f.id == id)
            .expect("an abandoned admission claim is reported");
        assert!(finding.safe_heal);
        assert!(finding.action.contains(&format!("--id {id} --yes")));
        assert!(heal_exited_claim(&store, &holder).unwrap());
        assert!(!claim_path(&store, &holder.scope).exists());
    }

    #[test]
    // trace:BUG-2697 | ai:claude
    fn bug2697_force_claim_replaces_a_claim_whose_admission_never_spawned() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2697_never_spawned_fixture(dir.path());
        // Without --force-claim admission still refuses, naming the heal.
        let error = acquire_claim_bound(
            &store,
            &holder.scope,
            dir.path(),
            "claude",
            false,
            false,
            Some("new-lease"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("holder state Unknown"), "{error}");
        let (_, receipt) = acquire_claim_bound(
            &store,
            &holder.scope,
            dir.path(),
            "claude",
            false,
            true,
            Some("new-lease"),
        )
        .unwrap();
        assert_eq!(
            read_claim(&claim_path(&store, &holder.scope)),
            Some(receipt.unwrap())
        );
    }

    // The dell1 claim: lease=unbound, launcher=unbound, a dead creator with a
    // legacy start identity, heartbeat 2026-11-15, recorded on this host for
    // a clone present here. Admission names the heal; check lists it; the
    // targeted heal releases it. trace:BUG-2773 | ai:claude
    #[test]
    fn bug2773_unbound_claim_with_dead_creator_is_listed_and_healed() {
        let dir = tempfile::tempdir().unwrap();
        let (store, mut holder) = bug2697_never_spawned_fixture(dir.path());
        holder.claim_id = Some("7e3e3d5a-f42d-4ada-bf2a-49674c0b976e".into());
        holder.lease_id = None;
        holder.pid_start_time = Some("linux-starttime:6708816".into());
        holder.started_at = "2026-11-15T14:40:00Z".into();
        holder.heartbeat_at = "2026-11-15T14:47:00Z".into();
        std::fs::write(
            claim_path(&store, &holder.scope),
            toml::to_string(&holder).unwrap(),
        )
        .unwrap();
        aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
        aida_core::git_ops::commit(&store, "unbound claim").unwrap();
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        let id = "shared-7e3e3d5a-f42d-4ada-bf2a-49674c0b976e";
        assert_eq!(shared_heal_id(&holder, Utc::now()).as_deref(), Some(id));
        let error = acquire_claim_bound(
            &store,
            &holder.scope,
            dir.path(),
            "claude",
            false,
            false,
            Some("new-lease"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("lease=unbound, launcher=unbound"), "{error}");
        assert!(
            error.contains(&format!("aida doctor heal stale-leases --id {id} --yes")),
            "{error}"
        );
        let findings = crate::doctor_root::collect_doctor_findings_at(
            dir.path(),
            &aida_core::RequirementsStore::default(),
            Some("leases"),
            Path::new("/proc"),
            None,
        )
        .unwrap();
        let finding = findings.iter().find(|f| f.id == id).expect("listed");
        assert!(finding.safe_heal);
        let (targeted, _) = crate::doctor_root::targeted_stale_finding(dir.path(), id)
            .unwrap()
            .expect("the prescribed heal accepts it");
        assert_eq!(targeted.action, finding.action);
        assert!(heal_exited_claim(&store, &holder).unwrap());
        assert!(!claim_path(&store, &holder.scope).exists());
    }

    // trace:BUG-3000 | ai:claude
    #[test]
    fn bug_3000_refusal_says_when_the_claim_expires() {
        let dir = tempfile::tempdir().unwrap();
        let (_, dead) = bug2697_never_spawned_fixture(dir.path());
        let at = |t: &str| format!("2026-11-15T{t}Z").parse::<DateTime<Utc>>().unwrap();
        let hm = |t: &str| format!("{}", at(t).with_timezone(&chrono::Local).format("%H:%M"));
        let back = |t: &str| (at(t) - chrono::TimeDelta::seconds(1801)).to_rfc3339();
        let (id, mut h) = (dead.claim_id.clone().unwrap(), dead.clone());
        h.process_backed = true;
        let marker = "gen; echo MARKER; #".to_string();
        let mut live = dead.clone();
        live.pid = std::process::id();
        live.pid_start_time = crate::process_probe::process_start_identity(live.pid);
        assert!(!exited_holder_is_dead(&live, at("19:30:00")));
        for (release, now, id, want) in [
            ("19:29:11", "19:00:20", Some(&id), Some(("19:30:00", 30))),
            (
                "19:29:11",
                "19:00:59.500",
                Some(&id),
                Some(("19:30:00", 30)),
            ),
            ("19:00:06", "19:00:00", Some(&id), Some(("19:01:00", 1))),
            ("19:00:06", "19:00:00", None, Some(("19:01:00", 1))),
            ("19:00:06", "19:00:00", Some(&marker), Some(("19:01:00", 1))),
            ("19:29:11", "19:29:11", Some(&id), None),
            ("19:29:11", "19:30:00", Some(&id), None),
        ] {
            (h.heartbeat_at, h.claim_id) = (back(release), id.cloned());
            let want = want.map_or(NOT_ELIGIBLE.into(), |(t, n)| format!("{NOT_ELIGIBLE}; its heartbeat expires at {} (in {n} min), run `aida doctor check leases` after that: it lists the claim if it can be released then", hm(t)));
            assert_eq!(next_step_at(&h, at(now)), want, "{release} {now}");
            live.heartbeat_at = h.heartbeat_at.clone();
            assert_eq!(next_step_at(&live, at(now)), want, "live {release} {now}");
        }
        h.heartbeat_at = "?".into();
        assert_eq!(next_step_at(&h, at("19:00:00")), NOT_ELIGIBLE);
        (h.heartbeat_at, h.ttl_secs) = (back("19:29:11"), u64::MAX);
        assert_eq!(next_step_at(&h, at("19:00:00")), NOT_ELIGIBLE);
        let mut h = dead;
        h.heartbeat_at = back("19:25:11");
        assert!(next_step_at(&h, at("19:00:00")).contains(&format!("at {} (", hm("19:26:00"))));
        assert!(next_step_at(&h, at("19:26:00")).starts_with("release this expired exited holder"));
        h.lease_id = None;
        let unbound = next_step_at(&h, at("19:00:00"));
        assert!(unbound.starts_with(&NOT_ELIGIBLE[..62]) && unbound.contains("because"));
        h.host = "elsewhere".into();
        assert!(next_step_at(&h, at("19:00:00")).starts_with("on host elsewhere, heal"));
    }

    // An unbound claim is retained, with the reason named, whenever any
    // release condition fails: a heartbeat inside the 24-hour floor, a
    // session lease for its scope in its clone (here a dormant one: worktree
    // present, nobody running), a lane record naming its claim id, an
    // unended agent row on its scope, or uncommitted work in its clone. A
    // retained claim is not listed, not healed and not force-reclaimed.
    // trace:BUG-2773 | ai:claude
    #[test]
    fn bug2773_unbound_claim_is_retained_unless_every_release_condition_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (store, mut holder) = bug2697_never_spawned_fixture(dir.path());
        holder.claim_id = Some("5b0c1d2e-0000-4000-8000-000000002773".into());
        holder.lease_id = None;
        holder.heartbeat_at = "2026-11-15T14:47:00Z".into();
        holder.started_at = holder.heartbeat_at.clone();
        let clone = PathBuf::from(&holder.clone_path);
        let publish = |claim: &Claim| {
            std::fs::write(
                claim_path(&store, &claim.scope),
                toml::to_string(claim).unwrap(),
            )
            .unwrap();
            aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
            aida_core::git_ops::commit(&store, "unbound claim").unwrap();
            let branch = aida_core::git_ops::current_branch(&store).unwrap();
            assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        };
        let heal_id = format!("shared-{}", holder.claim_id.as_deref().unwrap());
        // Every probe of the four surfaces: the predicate, the doctor listing,
        // the targeted heal and the implementer force-claim admission.
        let assert_retained = |claim: &Claim, why: &str| {
            assert_eq!(shared_heal_id(claim, Utc::now()), None, "{why}");
            let reason = unbound_claim_blocker(claim, Utc::now()).expect(why);
            assert!(reason.contains(why), "{reason}");
            let findings = crate::doctor_root::collect_doctor_findings_at(
                dir.path(),
                &aida_core::RequirementsStore::default(),
                Some("leases"),
                Path::new("/proc"),
                None,
            )
            .unwrap();
            assert!(findings.iter().all(|f| f.id != heal_id), "{why}");
            assert!(!heal_exited_claim(&store, claim).unwrap(), "{why}");
            let error = acquire_claim_bound(
                &store,
                &claim.scope,
                dir.path(),
                "claude",
                false,
                true,
                Some("new-lease"),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(&format!("because {reason}")), "{error}");
            assert!(!error.contains(&claim.clone_path), "{error}");
            assert_eq!(
                read_claim(&claim_path(&store, &claim.scope)).as_ref(),
                Some(claim)
            );
        };

        // A fresh heartbeat: past its 30-minute TTL, inside the 24-hour floor.
        let mut fresh = holder.clone();
        fresh.heartbeat_at = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        fresh.started_at = fresh.heartbeat_at.clone();
        publish(&fresh);
        assert_retained(&fresh, "heartbeat is newer than 24 hours");
        publish(&holder);

        // A dormant session lease for the scope in the holder clone.
        let sessions = clone.join(".aida/sessions");
        let worktree = dir.path().join("paused-worktree");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let lease_file = sessions.join("c0ffee002773.toml");
        std::fs::write(
            &lease_file,
            format!(
                "id = \"c0ffee002773\"\nscope = {}\nslug = \"s\"\nowner = \"o\"\n\
                 worktree_path = {}\nbranch = \"b\"\nstarted_at = {}\nhostname = {}\n",
                aida_core::toml_quote::toml_string(&holder.scope.to_ascii_lowercase()),
                aida_core::toml_quote::toml_string(&worktree.display().to_string()),
                aida_core::toml_quote::toml_string(&Utc::now().to_rfc3339()),
                aida_core::toml_quote::toml_string(&holder.host)
            ),
        )
        .unwrap();
        assert_retained(&holder, "still records session lease c0ffee002773");
        std::fs::write(&lease_file, "[").unwrap();
        assert_retained(&holder, "session leases cannot be read");
        std::fs::remove_file(&lease_file).unwrap();

        // A lane record that captured this claim generation.
        let record = clone.join(".aida/lanes/headless-c0ffee002773.json");
        std::fs::write(
            &record,
            serde_json::json!({
                "lease_id": "c0ffee002773", "spec": holder.scope, "vendor": "claude",
                "pid": u32::MAX, "log_path": "unused", "claim": holder,
                "started_at": "2026-11-15T14:47:01Z"
            })
            .to_string(),
        )
        .unwrap();
        assert_retained(&holder, "a lane record in its clone names this claim");
        std::fs::write(&record, "[").unwrap();
        assert_retained(&holder, "lane records cannot be read");
        std::fs::remove_file(&record).unwrap();

        // An unended agent registry row on the scope.
        let agents = clone.join(".aida/agents");
        std::fs::create_dir_all(&agents).unwrap();
        let row = agents.join("claude-4242.toml");
        std::fs::write(
            &row,
            format!(
                "id = \"claude-4242\"\nagent_type = \"claude\"\npid = 4242\n\
                 started_at = \"2026-11-15T14:40:00Z\"\nlast_active_at = \"2026-11-15T14:40:00Z\"\n\
                 current_spec = {}\nworktree_path = {}\nsource = \"session-start\"\n",
                aida_core::toml_quote::toml_string(&holder.scope),
                aida_core::toml_quote::toml_string(&clone.display().to_string()),
            ),
        )
        .unwrap();
        assert_retained(&holder, "session claude-4242 in its clone is registered on");
        std::fs::remove_file(&row).unwrap();

        // Uncommitted work in the holder clone.
        std::fs::write(clone.join("source"), "unsaved edit\n").unwrap();
        assert_retained(&holder, "its clone has uncommitted work");
        std::fs::write(clone.join("source"), "original\n").unwrap();

        // With every condition met the same claim is releasable.
        assert!(unbound_claim_blocker(&holder, Utc::now()).is_none());
        assert!(heal_exited_claim(&store, &holder).unwrap());
        assert!(!claim_path(&store, &holder.scope).exists());
    }

    // An unbound claim whose clone state cannot be read is retained with the
    // cause; a relative or non-root clone path is never probed; a legacy claim
    // with no claim id is retained by a lane record on its scope, and its
    // absent-clone release stays safe because lane records live in the clone.
    // trace:BUG-2780 | ai:claude
    #[test]
    fn bug2780_unbound_release_fails_closed_on_unreadable_state_and_legacy_claims() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, mut holder) = bug2697_never_spawned_fixture(dir.path());
        holder.claim_id = Some("5b0c1d2e-0000-4000-8000-000000002780".into());
        holder.checkout_is_primary = Some(false);
        holder.lease_id = None;
        holder.heartbeat_at = "2026-11-15T14:47:00Z".into();
        holder.started_at = holder.heartbeat_at.clone();
        let clone = PathBuf::from(&holder.clone_path);
        let blocker = |claim: &Claim| unbound_claim_blocker(claim, Utc::now());
        assert_eq!(blocker(&holder), None, "the positive baseline releases");

        // A git failure (corrupt index) reads as unknown, never clean.
        let index = clone.join(".git/index");
        let saved = std::fs::read(&index).unwrap();
        std::fs::write(&index, b"not an index").unwrap();
        let reason = blocker(&holder).expect("a corrupt index retains the claim");
        assert!(reason.contains("worktree state cannot be read"), "{reason}");
        assert!(reason.contains("git "), "the cause is named: {reason}");
        let mut legacy = holder.clone();
        legacy.checkout_is_primary = None;
        let summary = reason.split_once(':').unwrap().0;
        assert_eq!(blocker(&legacy).as_deref(), Some(summary));
        std::fs::write(&index, saved).unwrap();
        assert_eq!(blocker(&holder), None);

        // A directory inside another repository is not its own worktree.
        let nested = clone.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let mut inner = holder.clone();
        inner.clone_path = nested.display().to_string();
        let reason = blocker(&inner).expect("a non-root clone retains the claim");
        assert!(reason.contains("not a git worktree root"), "{reason}");

        // Relative and `..`-bearing paths are refused before any probe.
        for path in ["code", &format!("{}/../code", clone.display())] {
            let mut relative = holder.clone();
            relative.clone_path = path.to_string();
            let reason = blocker(&relative).expect(path);
            assert!(
                reason.contains("not an absolute, normalized path"),
                "{reason}"
            );
        }

        // A legacy claim (no claim id) is still retained by a lane record on
        // its scope, whether captured by spec or by the recorded claim.
        legacy.claim_id = None;
        assert_eq!(blocker(&legacy), None);
        let record = clone.join(".aida/lanes/headless-c0ffee002780.json");
        std::fs::write(
            &record,
            serde_json::json!({
                "lease_id": "c0ffee002780", "spec": legacy.scope.to_ascii_lowercase(),
                "vendor": "claude", "pid": u32::MAX, "log_path": "unused",
                "started_at": "2026-11-15T14:47:01Z"
            })
            .to_string(),
        )
        .unwrap();
        let reason = blocker(&legacy).expect("a legacy claim's lane record retains it");
        assert!(
            reason.contains("a lane record in its clone names this claim"),
            "{reason}"
        );
        let mut empty_id = legacy.clone();
        empty_id.claim_id = Some("  ".into());
        assert!(
            blocker(&empty_id).is_some(),
            "a blank claim id is legacy too"
        );
        // A generation-bound claim needs a record that captured its generation.
        assert_eq!(blocker(&holder), None);

        // With the clone gone there are no registries left to name it.
        std::fs::remove_dir_all(&clone).unwrap();
        assert_eq!(blocker(&legacy), None);
    }

    // A holder recorded on another host names that host in the refusal and
    // never prescribes a heal command. trace:BUG-2773 | ai:claude
    #[test]
    fn bug2773_other_host_refusal_hint_names_the_holder_host() {
        let host = format!("{}-foreign", hostname());
        let mut holder = session_claim("node", &host, u32::MAX, "2026-11-15T14:47:00Z");
        holder.claim_id = Some("other-host-generation".into());
        holder.lease_id = None;
        let hint = implementer_refusal("BUG-2773", &holder, Path::new("/store/claim.toml"));
        assert!(
            hint.contains(&format!(
                "on host {host}, heal the holder only if `aida doctor check leases` lists it"
            )),
            "{hint}"
        );
        assert!(!hint.contains("doctor heal stale-leases --id"), "{hint}");
    }

    #[test]
    // trace:BUG-2845 | ai:codex
    fn bug2845_refusal_labels_primary_and_advises_against_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("project checkout");
        std::fs::create_dir_all(primary.join(".git")).unwrap();
        let holder = build_claim(temp.path(), "BUG-2845", &primary, "implementer", false);
        let claim = primary.join(".aida-store/coordination/leases/BUG-2845.toml");
        let refusal = implementer_refusal("BUG-2845", &holder, &claim);
        let host = &holder.host;
        let expected =
            format!("claimed from the primary checkout on {host} (not a seat; never delete it)");
        assert!(refusal.contains(&expected), "{refusal}");
        assert!(!refusal.contains(&holder.clone_path), "{refusal}");
        assert!(!refusal.contains("--prune-stale"), "{refusal}");
        assert!(!refusal.contains("seat="), "{refusal}");
    }

    #[test]
    // trace:BUG-2845 | ai:codex
    fn bug2845_refusal_labels_worktree_and_private_clone_as_seats() {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("project checkout");
        std::fs::create_dir(&primary).unwrap();
        crate::test_git::commit_fixture(&primary);
        let worktree = temp.path().join("linked worktree");
        let out = crate::test_git::git_command()
            .current_dir(&primary)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let private = temp.path().join("aida-seat-private");
        std::fs::create_dir_all(private.join(".git")).unwrap();
        // trace:BUG-2855 | ai:claude
        let relative = temp.path().join("relative worktree");
        std::fs::create_dir(&relative).unwrap();
        let admin = std::fs::read_dir(primary.join(".git/worktrees")).unwrap();
        let admin = admin.map(|e| e.unwrap().file_name()).next().unwrap();
        let pointer = format!(
            "gitdir: ../project checkout/.git/worktrees/{}\n",
            admin.display()
        );
        std::fs::write(relative.join(".git"), pointer).unwrap();
        let claim = temp.path().join("claim.toml");
        for seat in [worktree, relative, private] {
            let holder = build_claim(temp.path(), "BUG-2845", &seat, "implementer", false);
            let refusal = implementer_refusal("BUG-2845", &holder, &claim);
            assert!(
                refusal.contains(&format!("seat={},", seat.display())),
                "{refusal}"
            );
            assert!(
                !refusal.contains("primary=") && !refusal.contains("never delete"),
                "{refusal}"
            );
        }
    }

    #[test]
    // trace:BUG-2855 | ai:claude
    fn bug2855_separate_git_dir_or_malformed_pointer_is_kind_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout");
        let assert_unknown = |case: &str| {
            let holder = build_claim(temp.path(), "BUG-2855", &checkout, "implementer", false);
            let refusal = implementer_refusal("BUG-2855", &holder, &checkout.join("claim.toml"));
            assert!(
                refusal.contains("kind unknown; never delete it")
                    && !refusal.contains("seat=")
                    && !refusal.contains(&holder.clone_path),
                "{case}: {refusal}"
            );
        };
        std::fs::create_dir(temp.path().join("worktrees")).unwrap();
        for metadata in ["metadata", "worktrees/metadata"] {
            let _ = std::fs::remove_dir_all(&checkout);
            let out = crate::test_git::git_command()
                .args(["init", "--separate-git-dir"])
                .args([&temp.path().join(metadata), &checkout])
                .output()
                .unwrap();
            assert!(out.status.success() && checkout.join(".git").is_file());
            assert_unknown(metadata);
        }
        for pointer in ["", "gitdir: ", "not a pointer\n"] {
            std::fs::write(checkout.join(".git"), pointer).unwrap();
            assert_unknown(pointer);
        }
    }

    #[test]
    // trace:BUG-2845 | ai:codex
    fn bug2845_foreign_holder_uses_only_recorded_checkout_kind() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        let mut holder = session_claim("node", &format!("{}-foreign", hostname()), 1, "");
        let absent = temp.path().join("absent");
        for (path, kind, expected) in [
            (absent, Some(true), "the primary checkout"),
            (temp.path().to_path_buf(), Some(false), "a seat"),
            (temp.path().to_path_buf(), None, "a checkout"),
        ] {
            holder.clone_path = path.display().to_string();
            holder.checkout_is_primary = kind;
            let mut blank = holder.clone();
            blank.host = " ".into();
            assert!(holder_checkout(&blank).contains(" on ?"));
            let recorded = toml::from_str(&toml::to_string(&holder).unwrap()).unwrap();
            let claim = path.join("claim.toml");
            for refusal in [
                implementer_refusal("BUG-2845", &recorded, &claim),
                refusal_message("BUG-2845", &recorded, &claim),
                lock_refusal_message(LockKind::Drain, &recorded, &claim),
            ] {
                assert!(refusal.contains(&format!("claimed from {expected} on {}", holder.host)));
                assert_eq!(refusal.contains(&holder.clone_path), kind == Some(false));
                assert_eq!(refusal.contains("kind unknown"), kind.is_none());
                assert_eq!(refusal.contains("never delete"), kind != Some(false));
            }
        }
    }

    #[test]
    // trace:BUG-2697 | ai:claude
    fn bug2697_failed_start_without_rollback_releases_only_its_own_claim() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = bug2655_fixture(dir.path());
        let (_, receipt) = acquire_claim_bound(
            &store,
            "TASK-2697",
            dir.path(),
            "implementer",
            false,
            false,
            Some("unleased"),
        )
        .unwrap();
        let claim = receipt.expect("a fresh claim has a receipt");
        assert!(claim_path(&store, "TASK-2697").exists());
        // A start that wrote its lease disarms the guard: the claim stays.
        {
            let mut guard =
                crate::session_start::UnleasedClaimRelease::new(dir.path(), "TASK-2697");
            guard.claim = Some(claim.clone());
            guard.claim = None;
        }
        assert_eq!(
            read_claim(&claim_path(&store, "TASK-2697")),
            Some(claim.clone())
        );
        // A claim another invocation replaced is never deleted.
        let mut other = claim.clone();
        other.claim_id = Some("someone-else".into());
        {
            let mut guard =
                crate::session_start::UnleasedClaimRelease::new(dir.path(), "TASK-2697");
            guard.claim = Some(other);
        }
        assert_eq!(
            read_claim(&claim_path(&store, "TASK-2697")),
            Some(claim.clone())
        );
        // A start that failed before its lease releases exactly its claim,
        // on the shared store's origin too.
        {
            let mut guard =
                crate::session_start::UnleasedClaimRelease::new(dir.path(), "TASK-2697");
            guard.claim = Some(claim);
        }
        assert!(!claim_path(&store, "TASK-2697").exists());
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(crate::test_git::git_command()
            .current_dir(&store)
            .args(["fetch", "-q", "origin"])
            .status()
            .unwrap()
            .success());
        let out = crate::test_git::git_command()
            .current_dir(&store)
            .args(["ls-tree", "-r", "--name-only", &format!("origin/{branch}")])
            .output()
            .unwrap();
        assert!(out.status.success());
        let listed = String::from_utf8_lossy(&out.stdout);
        assert!(
            !listed.contains(&sanitize_scope("TASK-2697")),
            "released on origin: {listed}"
        );
    }

    #[test]
    // trace:BUG-2697 | ai:claude
    fn bug2697_never_spawned_heal_refuses_without_complete_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let (store, holder) = bug2697_never_spawned_fixture(dir.path());
        let clone = PathBuf::from(&holder.clone_path);
        let refused = |changed: &Claim| !exited_holder_is_dead(changed, Utc::now());
        // Heartbeat still inside its TTL.
        let mut changed = holder.clone();
        changed.heartbeat_at = Utc::now().to_rfc3339();
        assert!(refused(&changed));
        // Creator still running.
        changed = holder.clone();
        changed.pid = std::process::id();
        changed.pid_start_time = crate::process_probe::process_start_identity(changed.pid);
        assert!(refused(&changed));
        // Creator in a PID namespace this process cannot observe.
        changed = holder.clone();
        changed.pid_namespace = Some(crate::agent_registry::current_pid_namespace().unwrap() ^ 1);
        assert!(refused(&changed));
        // Another host, a process-backed lock, a reviewer claim.
        changed = holder.clone();
        changed.host = "other-host".into();
        assert!(refused(&changed));
        changed = holder.clone();
        changed.process_backed = true;
        assert!(refused(&changed));
        changed = holder.clone();
        changed.review_verb = true;
        assert!(refused(&changed));
        // A bound claim whose clone is not present here proves nothing. An
        // unbound claim names no seat or lease to wait for, so an absent clone
        // with an old heartbeat is releasable (BUG-2773 ruling condition 4).
        // trace:BUG-2773 | ai:claude
        changed = holder.clone();
        changed.clone_path = dir.path().join("absent-clone").display().to_string();
        assert!(refused(&changed));
        changed.lease_id = None;
        assert!(!refused(&changed));
        // A lane record means a worker was spawned: its exit is required.
        let record = clone.join(".aida/lanes/headless-01a1f4f93790.json");
        std::fs::write(
            &record,
            serde_json::json!({
                "lease_id": "01a1f4f93790", "spec": holder.scope, "vendor": "claude",
                "pid": u32::MAX, "log_path": "unused", "claim": holder,
                "started_at": "2000-01-01T00:00:01Z"
            })
            .to_string(),
        )
        .unwrap();
        assert!(refused(&holder));
        std::fs::remove_file(&record).unwrap();
        // A local lease for the claim's lease id means a session stands.
        let sessions = clone.join(".aida/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("01a1f4f93790.toml"),
            format!(
                "id = \"01a1f4f93790\"\nscope = {}\nslug = \"s\"\nowner = \"o\"\n\
                 worktree_path = {}\nbranch = \"b\"\n\
                 started_at = \"2000-01-01T00:00:00Z\"\nhostname = {}\n",
                aida_core::toml_quote::toml_string(&holder.scope),
                aida_core::toml_quote::toml_string(&clone.display().to_string()),
                aida_core::toml_quote::toml_string(&holder.host)
            ),
        )
        .unwrap();
        assert!(crate::leases::read_exact_lease(&clone, "01a1f4f93790")
            .unwrap()
            .is_some());
        assert!(refused(&holder));
        assert!(!heal_exited_claim(&store, &holder).unwrap());
        assert_eq!(read_claim(&claim_path(&store, &holder.scope)), Some(holder));
    }

    #[test]
    // trace:BUG-2658 | ai:codex
    fn bug2658_admission_commits_concurrent_lane_comment() {
        use aida_core::{git_ops as git, Comment, Requirement};
        let dir = tempfile::tempdir().unwrap();
        let store = bug2586_store(dir.path());
        let writer_store = store.clone();
        // A running lane writes with the shared writer lock but cannot commit.
        std::thread::spawn(move || {
            aida_core::db::with_store_write_lock(&writer_store, || {
                let path = writer_store.join("objects/BUG/000/BUG-node-1.yaml");
                let mut req: Requirement =
                    serde_yaml::from_str(&std::fs::read_to_string(&path)?).unwrap();
                req.comments
                    .push(Comment::new("lane".into(), "pending comment".into()));
                std::fs::write(path, serde_yaml::to_string(&req)?)?;
                Ok(())
            })
            .unwrap();
        })
        .join()
        .unwrap();
        assert!(git::has_changes_checked(&store).unwrap());
        let (outcome, _) =
            acquire_claim_receipted(&store, "BUG-2586", dir.path(), "implementer", false, false)
                .unwrap();
        assert!(matches!(outcome, AcquireOutcome::Acquired), "{outcome:?}");
        assert!(!git::has_changes_checked(&store).unwrap());
        let text = git::host_git_command(&store)
            .args(["show", "HEAD:objects/BUG/000/BUG-node-1.yaml"])
            .output()
            .unwrap();
        assert!(text.status.success());
        let req: Requirement = serde_yaml::from_slice(&text.stdout).unwrap();
        assert_eq!(req.comments[0].content, "pending comment");
    }

    #[test]
    // trace:BUG-2658 | ai:codex
    fn bug2658_admission_preserves_invalid_lane_write() {
        use aida_core::git_ops as git;
        let dir = tempfile::tempdir().unwrap();
        let store = bug2586_store(dir.path());
        let head = git::head_sha(&store).unwrap();
        let path = store.join("objects/BUG/000/BUG-node-1.yaml");
        std::fs::write(&path, "invalid: [").unwrap();
        assert!(acquire_claim_receipted(
            &store,
            "BUG-2586",
            dir.path(),
            "implementer",
            false,
            false,
        )
        .is_err());
        assert_eq!(git::head_sha(&store).unwrap(), head);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "invalid: [");
        assert!(git::has_changes_checked(&store).unwrap());
    }

    #[test]
    // trace:BUG-2586 | ai:codex
    fn bug2586_directory_store_does_not_inherit_code_origin() {
        let dir = tempfile::tempdir().unwrap();
        let repo = bug2586_store(dir.path());
        let store = repo.join(".aida-store");
        std::fs::create_dir(&store).unwrap();
        let head = aida_core::git_ops::head_sha(&repo).unwrap();
        for force in [false, true] {
            let (outcome, receipt) =
                acquire_claim_receipted(&store, "BUG-2586", &repo, "implementer", false, force)
                    .unwrap();
            assert!(matches!(outcome, AcquireOutcome::Unavailable(_)));
            assert!(receipt.is_none());
        }
        assert!(!leases_dir(&store).exists());
        assert_eq!(aida_core::git_ops::head_sha(&repo).unwrap(), head);
    }

    #[test]
    // trace:BUG-2586 | ai:codex
    fn bug2586_file_store_leaves_lease_checks_available() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(".aida-store");
        let original = "{\"requirements\": []}";
        std::fs::write(&store, original).unwrap();
        for review in [false, true] {
            for force in [false, true] {
                let (outcome, receipt) =
                    acquire_claim_receipted(&store, "BUG-2586", dir.path(), "agent", review, force)
                        .unwrap();
                assert!(matches!(outcome, AcquireOutcome::Unavailable(_)));
                assert!(receipt.is_none());
                assert_eq!(std::fs::read_to_string(&store).unwrap(), original);
            }
        }
    }

    #[test]
    fn bug2586_same_clone_force_and_alias_refuse_preserving_winner() {
        let dir = tempfile::tempdir().unwrap();
        let store = bug2586_store(dir.path());
        let (_, receipt) =
            acquire_claim_receipted(&store, "BUG-2586", dir.path(), "codex", false, true).unwrap();
        let winner = receipt.unwrap();
        let before = std::fs::read(claim_path(&store, "BUG-2586")).unwrap();
        for label in ["BUG-2586", "BUG-node-1"] {
            for force in [false, true] {
                let err =
                    acquire_claim_receipted(&store, label, dir.path(), "claude", false, force)
                        .unwrap_err()
                        .to_string();
                for detail in [
                    "Unknown",
                    "host=",
                    "worker PID=unknown",
                    "lease=unbound",
                    "launcher=unbound",
                    "agent=codex",
                ] {
                    assert!(err.contains(detail), "{err}");
                }
            }
        }
        assert_eq!(
            std::fs::read(claim_path(&store, "BUG-2586")).unwrap(),
            before
        );
        let mut loser = winner.clone();
        loser.claim_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(!release_claim_receipt(&store, &loser).unwrap());
        assert_eq!(read_claim(&claim_path(&store, "BUG-2586")), Some(winner));
    }

    #[test]
    fn bug2586_two_force_contenders_share_one_remote_winner() {
        let dir = tempfile::tempdir().unwrap();
        let store_a = bug2586_store(dir.path());
        let store_b = dir.path().join("peer-store");
        let out = crate::test_git::git_command()
            .arg("clone")
            .arg(dir.path().join("origin.git"))
            .arg(&store_b)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        aida_core::git_ops::configure_user(&store_b, "Peer", "peer@example.com").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let launches: Vec<_> = [store_a, store_b]
            .into_iter()
            .enumerate()
            .map(|(i, store)| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    acquire_claim(
                        &store,
                        if i == 0 { "BUG-2586" } else { "BUG-node-1" },
                        &store,
                        if i == 0 { "codex" } else { "claude" },
                        false,
                        true,
                    )
                })
            })
            .collect();
        let results: Vec<_> = launches
            .into_iter()
            .map(|job| job.join().unwrap())
            .collect();
        assert_eq!(
            results.iter().filter(|result| result.is_ok()).count(),
            1,
            "{results:?}"
        );
        let error = results
            .into_iter()
            .find_map(Result::err)
            .unwrap()
            .to_string();
        assert!(error.contains("implementer admission refused"), "{error}");
    }

    #[test]
    fn bug2586_old_remote_and_dead_creator_remain_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let store = bug2586_store(dir.path());
        let mut holder = session_claim("foreign", "remote", u32::MAX, "2000-01-01T00:00:00Z");
        holder.scope = "BUG-node-1".into();
        let path = claim_path(&store, &holder.scope);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, toml::to_string(&holder).unwrap()).unwrap();
        aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
        aida_core::git_ops::commit(&store, "legacy holder").unwrap();
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        let err = acquire_claim(&store, "BUG-2586", dir.path(), "codex", false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("host=remote"), "{err}");
        assert_eq!(read_claim(&path), Some(holder));
    }

    // A bound claim records its exact lease. Without positive death evidence
    // for that exact lease (here: no such lease in this clone's table), the
    // holder stays Unknown even under force, and the refusal names the lease.
    // trace:BUG-2586 | ai:claude
    #[test]
    fn bug2586_bound_claim_without_dead_lease_refuses_and_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = bug2586_store(dir.path());
        let (_, receipt) = acquire_claim_bound(
            &store,
            "BUG-2586",
            dir.path(),
            "codex",
            false,
            false,
            Some("0123456789ab"),
        )
        .unwrap();
        let winner = receipt.unwrap();
        assert_eq!(winner.lease_id.as_deref(), Some("0123456789ab"));
        for force in [false, true] {
            let err = acquire_claim_bound(
                &store,
                "BUG-node-1",
                dir.path(),
                "claude",
                false,
                force,
                Some("ba9876543210"),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("lease=0123456789ab"), "{err}");
        }
        assert_eq!(read_claim(&claim_path(&store, "BUG-2586")), Some(winner));
        // Reviewer claims are never bound.
        let (_, review) = acquire_claim_bound(
            &store,
            "PR-1",
            dir.path(),
            "reviewer",
            true,
            false,
            Some("0123456789ab"),
        )
        .unwrap();
        assert_eq!(review.and_then(|c| c.lease_id), None);
    }

    #[test]
    fn bug2586_malformed_claim_refuses_before_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = bug2586_store(dir.path());
        let path = claim_path(&store, "BUG-2586");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "broken = [").unwrap();
        aida_core::git_ops::add(&store, &[LEASES_SUBDIR]).unwrap();
        aida_core::git_ops::commit(&store, "broken evidence").unwrap();
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        let err = acquire_claim(&store, "BUG-2586", dir.path(), "codex", false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid shared claim"), "{err}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "broken = [");
    }

    #[test]
    fn bug_2868_s2_rejected_push_already_on_origin_is_own_claim() {
        if let Some(output) = crate::test_env::run_path_isolated_test_output() {
            let notice = "origin already had this launch's own claim";
            assert_eq!(
                String::from_utf8_lossy(&output.stderr)
                    .matches(notice)
                    .count(),
                1
            );
            return;
        }
        for (mode, edit) in [
            ("own", ""),
            ("foreign", "s/^claim_id = .*/claim_id = \"foreign\"/"),
            ("unbound", "/^lease_id = /d"),
        ] {
            bug_2868_s2_retry(mode, edit);
        }
    }

    #[test]
    fn bug_2868_s2_peer_commit_between_fetch_and_check_keeps_own_claim() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        bug_2868_s2_retry("peer", "");
    }

    #[test]
    // trace:BUG-2868 | ai:codex
    fn bug_2868_s2_retry_refuses_three_consecutive_moves() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (done, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            bug_2868_s2_retry("moving", "");
            done.send(()).unwrap();
        });
        wait.recv_timeout(std::time::Duration::from_secs(20))
            .expect("moving-origin acquisition must finish within 20 seconds");
        worker.join().unwrap();
    }

    fn bug_2868_s2_retry(mode: &str, edit: &str) {
        let (dir, store, _) = bug_2902_fixture();
        let scope = "BUG-2868";
        let rel = format!("{LEASES_SUBDIR}/{}.toml", sanitize_scope(scope));
        let script = r#"#!/bin/sh
set -eu
g=/usr/bin/git
case " $* " in
    *" ls-remote "*" origin "*)
        if [ -f .git/fixture-ref ]; then
            ref=$(cat .git/fixture-ref)
            tip=$("$g" -C ../origin.git rev-parse "$ref")
            if [ '{mode}' = moving ]; then
                tree=$("$g" -C ../origin.git rev-parse "$tip^{tree}")
                printf 'check\n' >> .git/fixture-checks
            else
                rm .git/fixture-ref
                blob=$(printf 'peer update\n' | "$g" -C ../origin.git hash-object -w --stdin)
                tree=$({ "$g" -C ../origin.git ls-tree "$tip"; printf '100644 blob %s\tpeer-update\n' "$blob"; } | "$g" -C ../origin.git mktree)
            fi
            commit=$("$g" -C ../origin.git -c maintenance.auto=false -c gc.auto=0 -c user.name=Peer -c user.email=peer@example.test commit-tree "$tree" -p "$tip" -m "Peer update")
            "$g" -C ../origin.git update-ref "$ref" "$commit" "$tip"
        fi
        exec "$g" "$@" ;;
    *" push --end-of-options origin "*) ;;
    *) exec "$g" "$@" ;;
esac
for destination do :; done
sha=${destination%%:*}
ref=${destination#*:}
if [ -n '{edit}' ]; then
    export GIT_INDEX_FILE="$PWD/.git/fixture-index"
    "$g" read-tree "$sha"
    blob=$("$g" show "$sha:{rel}" | sed '{edit}' | "$g" hash-object -w --stdin)
    "$g" update-index --cacheinfo "100644,$blob,{rel}"
    sha=$("$g" commit-tree "$("$g" write-tree)" -p "$sha^" -m fixture)
fi
"$g" push origin "$sha:$ref"
case '{mode}' in peer|moving) printf '%s\n' "$ref" > .git/fixture-ref ;; esac
echo 'rejected (fixture)' >&2
exit 1
"#
        .replace("{edit}", edit)
        .replace("{rel}", &rel)
        .replace("{mode}", mode);
        let root = dir.path();
        crate::test_exec::write_executable(&root.join("git"), script);
        let _env = crate::test_env::EnvVarGuard::prepend_path(root);
        let result =
            acquire_claim_bound(&store, scope, root, "test", false, false, Some("new-lease"));
        let current = read_claim(&claim_path(&store, scope)).unwrap();
        if matches!(mode, "own" | "peer") {
            assert_eq!(result.unwrap(), (AcquireOutcome::Acquired, Some(current)));
        } else {
            let error = result.unwrap_err().to_string();
            let diagnostic = if mode == "moving" {
                "origin kept moving during claim retry"
            } else {
                "implementer admission refused"
            };
            assert!(error.contains(diagnostic), "{error}");
            assert_eq!(current.lease_id.is_some(), mode != "unbound");
        }
        if mode == "moving" {
            let checks = std::fs::read_to_string(store.join(".git/fixture-checks")).unwrap();
            assert_eq!(checks.lines().count(), 3);
        }
        assert_eq!(store.join("peer-update").exists(), mode == "peer");
    }

    // trace:BUG-2501 | ai:codex
    #[test]
    fn dirty_store_refuses_claim_and_preserves_release() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let remote = dir.path().join("remote.git");
        let git = |root: &Path, args: &[&str]| {
            let out = crate::test_git::git_command()
                .arg("-C")
                .arg(root)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        git(dir.path(), &["init", "--bare", remote.to_str().unwrap()]);
        aida_core::git_ops::init(&store).unwrap();
        aida_core::git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
        std::fs::write(store.join("seed"), "seed").unwrap();
        aida_core::git_ops::add(&store, &["seed"]).unwrap();
        aida_core::git_ops::commit(&store, "seed").unwrap();
        git(
            &store,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let branch = aida_core::git_ops::current_branch(&store).unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
        assert!(matches!(
            acquire_lock_claim(&store, LockKind::Solo, dir.path(), "test", 1800, false).unwrap(),
            LockAcquireOutcome::Acquired
        ));
        assert!(matches!(
            acquire_claim(&store, "TASK-2501", dir.path(), "test", false, false).unwrap(),
            AcquireOutcome::Acquired
        ));
        let lease = claim_path(&store, "TASK-2501");
        let lease_before = std::fs::read(&lease).unwrap();
        let claim = lock_claim_path(&store, LockKind::Solo);
        let before = std::fs::read(&claim).unwrap();
        let head = aida_core::git_ops::head_sha(&store).unwrap();
        std::fs::write(store.join("seed"), "pending").unwrap();
        let err = acquire_lock_claim(&store, LockKind::Drain, dir.path(), "test", 1800, false)
            .unwrap_err();
        assert!(aida_core::git_ops::is_dirty_store_refusal(&err), "{err:#}");
        assert!(!lock_claim_path(&store, LockKind::Drain).exists());
        release_lock_claim(&store, LockKind::Solo, dir.path());
        assert_eq!(std::fs::read(&claim).unwrap(), before);
        release_claim(&store, "TASK-2501", dir.path(), "ending-lease");
        let err = release_stale_foreign_claim(&store, &read_claim(&lease).unwrap()).unwrap_err();
        assert!(aida_core::git_ops::is_dirty_store_refusal(&err), "{err:#}");
        assert_eq!(std::fs::read(&lease).unwrap(), lease_before);
        assert_eq!(aida_core::git_ops::head_sha(&store).unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(store.join("seed")).unwrap(),
            "pending"
        );
        let err = aida_core::git_ops::suggest_free_node_id(&store, "NEW").unwrap_err();
        assert!(aida_core::git_ops::is_dirty_store_refusal(&err), "{err:#}");
    }

    /// A PROCESS-BACKED foreign claim (slice-2 drain/solo shape): its pid
    /// faithfully tracks liveness, so the same-host pid probe is exact.
    fn claim(node_id: &str, host: &str, pid: u32, heartbeat_at: &str) -> Claim {
        Claim {
            pid_namespace: crate::agent_registry::current_pid_namespace(),
            claim_id: None,
            scope: "FR-1".to_string(),
            node_id: node_id.to_string(),
            clone_path: "/home/joe/ai/aida-b".to_string(),
            checkout_is_primary: None,
            host: host.to_string(),
            pid,
            pid_start_time: Some("2026-06-16T11:59:00+00:00".to_string()),
            agent: "codex-implementer-1".to_string(),
            started_at: heartbeat_at.to_string(),
            heartbeat_at: heartbeat_at.to_string(),
            ttl_secs: 1800,
            process_backed: true,
            review_verb: false,
            authorized_by: None,
            lease_id: None,
        }
    }

    /// A SESSION-LEASE foreign claim (slice-1 shape): NOT process-backed, so a
    /// dead pid must NOT trigger reclaim — only the TTL backstop governs it.
    fn session_claim(node_id: &str, host: &str, pid: u32, heartbeat_at: &str) -> Claim {
        Claim {
            pid_namespace: crate::agent_registry::current_pid_namespace(),
            process_backed: false,
            ..claim(node_id, host, pid, heartbeat_at)
        }
    }

    fn ours(node_id: &str, host: &str) -> Claim {
        Claim {
            pid_namespace: crate::agent_registry::current_pid_namespace(),
            claim_id: None,
            scope: "FR-1".to_string(),
            node_id: node_id.to_string(),
            clone_path: "/home/joe/ai/aida-a".to_string(),
            checkout_is_primary: None,
            host: host.to_string(),
            pid: 1234,
            pid_start_time: Some("2026-06-16T11:59:00+00:00".to_string()),
            agent: "claude".to_string(),
            started_at: "2026-06-16T12:00:00Z".to_string(),
            heartbeat_at: "2026-06-16T12:00:00Z".to_string(),
            ttl_secs: 1800,
            process_backed: false,
            review_verb: false,
            authorized_by: None,
            lease_id: None,
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-06-16T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    // ── decide_claim table (mirrors drain_lock's 15-test pattern) ──

    #[test]
    fn no_claim_acquires() {
        let d = decide_claim(
            None,
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        assert_eq!(d, ClaimDecision::Acquire);
    }

    #[test]
    fn own_clone_reacquires_reentrant() {
        // existing claim has the SAME clone_path as ours → re-entrant acquire,
        // even though its pid is alive and heartbeat is fresh. (Two clones
        // sharing a store inherit the same node_id, so clone_path — not node_id
        // — is the per-clone discriminator.)
        let mut existing = claim("2", "imac", 4242, "2026-06-16T11:59:30Z");
        existing.clone_path = "/home/joe/ai/aida-a".to_string(); // same as ours()
        let d = decide_claim(
            Some(&existing),
            &ours("2", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        assert_eq!(d, ClaimDecision::Acquire);
    }

    #[test]
    fn same_node_id_but_different_clone_path_is_foreign() {
        // The MU-504 root cause: two clones sharing one store have the SAME
        // node_id (it rides the aida-store branch) but DISTINCT clone paths.
        // A fresh foreign session lease must still REFUSE despite matching
        // node ids. trace:STORY-637
        let existing = claim("1", "imac", 4242, "2026-06-16T11:59:30Z"); // clone aida-b
        let mine = ours("1", "imac"); // clone aida-a, same node_id "1"
        let d = decide_claim(
            Some(&existing),
            &mine,
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Refuse { .. }), "got {d:?}");
    }

    #[test]
    fn dead_pid_same_host_reclaims() {
        // PROCESS-BACKED foreign clone, same host, pid dead → reclaim
        // immediately (fast path), even though heartbeat is fresh.
        let existing = claim("2", "imac", 4242, "2026-06-16T11:59:50Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    #[test]
    fn session_lease_dead_pid_same_host_does_not_reclaim() {
        // THE MU-504 BUG: a session lease is NOT process-backed — its pid is
        // the ephemeral `aida session start` shell that has already exited. A
        // dead pid must therefore NOT reclaim a fresh-heartbeat session lease;
        // it stays REFUSED until its TTL or an explicit release. trace:STORY-637
        let existing = session_claim("2", "imac", 4242, "2026-06-16T11:59:50Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Refuse { .. }), "got {d:?}");
    }

    #[test]
    fn session_lease_stale_ttl_still_reclaims() {
        // A session lease is still reclaimable once its heartbeat ages past the
        // TTL — the crash backstop that prevents a permanent deadlock.
        let existing = session_claim("2", "imac", 4242, "2026-06-16T11:00:00Z"); // 3600s
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    #[test]
    fn live_heartbeat_refuses() {
        // foreign clone, pid alive (or cross-host), heartbeat within TTL → refuse.
        let existing = claim("2", "imac", 4242, "2026-06-16T11:59:00Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        match d {
            ClaimDecision::Refuse { holder } => assert_eq!(holder.node_id, "2"),
            other => panic!("expected Refuse, got {other:?}"),
        }
    }

    #[test]
    fn stale_ttl_reclaims() {
        // foreign clone, heartbeat older than ttl_secs (1800) → reclaim,
        // even with pid reported alive (covers cross-host where pid is meaningless).
        let existing = claim("2", "imac", 4242, "2026-06-16T11:00:00Z"); // 3600s old
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    #[test]
    fn cross_host_live_pid_does_not_take_fast_path() {
        // foreign clone on a DIFFERENT host: pid liveness is meaningless (the
        // pid is on another machine), so a dead-pid probe must NOT reclaim a
        // claim whose heartbeat is still fresh → refuse.
        let existing = claim("2", "otherhost", 4242, "2026-06-16T11:59:00Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Refuse { .. }), "got {d:?}");
    }

    #[test]
    fn cross_host_stale_heartbeat_reclaims() {
        // foreign clone on another host whose heartbeat aged out → reclaim
        // via the universal TTL backstop (no pid probe needed).
        let existing = claim("2", "otherhost", 4242, "2026-06-16T11:00:00Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    #[test]
    fn unparseable_heartbeat_falls_back_to_pid_liveness_same_host() {
        // age unknown → same-host pid decides. Alive → refuse; dead → reclaim.
        let existing = claim("2", "imac", 4242, "not-a-timestamp");
        let alive = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        assert!(
            matches!(alive, ClaimDecision::Refuse { .. }),
            "got {alive:?}"
        );
        let dead = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(
            matches!(dead, ClaimDecision::Reclaim { .. }),
            "got {dead:?}"
        );
    }

    #[test]
    fn heartbeat_age_clamps_future_to_zero() {
        let c = claim("2", "imac", 1, "2026-06-16T13:00:00Z"); // 1h future
        assert_eq!(c.heartbeat_age_secs(now()), Some(0));
    }

    // ── sanitize_scope ──

    #[test]
    fn sanitize_scope_is_filesystem_safe() {
        let s = sanitize_scope("FR-1");
        assert!(s.starts_with("fr-1-"), "got {s}");
        assert!(s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')));
    }

    #[test]
    fn sanitize_scope_distinct_for_collidable_inputs() {
        // `FR/1` and `FR_1` both sanitize to the same stem but the hash suffix
        // keeps them distinct (no cross-clone lease aliasing).
        let a = sanitize_scope("FR/1");
        let b = sanitize_scope("FR_1");
        assert!(a.starts_with("fr_1-"));
        assert!(b.starts_with("fr_1-"));
        assert_ne!(a, b);
    }

    #[test]
    fn sanitize_scope_is_deterministic() {
        assert_eq!(sanitize_scope("TASK-688"), sanitize_scope("TASK-688"));
    }

    #[test]
    fn sanitize_scope_empty_falls_back() {
        let s = sanitize_scope("///");
        assert!(s.starts_with("___-"), "got {s}");
    }

    // ── acquire/release best-effort no-store paths (real fs) ──

    #[test]
    fn acquire_is_unavailable_without_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join(".aida-store");
        let out = acquire_claim(&missing, "FR-1", dir.path(), "claude", false, false).unwrap();
        assert!(matches!(out, AcquireOutcome::Unavailable(_)), "got {out:?}");
    }

    #[test]
    fn acquire_is_unavailable_without_origin_remote() {
        // A real git repo with no `origin` remote → solo clone → unavailable
        // (proceeds local-only, never blocks).
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&store)
            .output()
            .unwrap();
        let out = acquire_claim(&store, "FR-1", dir.path(), "claude", false, false).unwrap();
        assert!(matches!(out, AcquireOutcome::Unavailable(_)), "got {out:?}");
    }

    #[test]
    fn list_claims_empty_when_no_registry() {
        let dir = tempfile::tempdir().unwrap();
        assert!(list_claims(dir.path()).is_empty());
    }

    #[test]
    fn claim_round_trips_through_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = claim_path(dir.path(), "FR-1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let c = claim("2", "imac", 99, "2026-06-16T12:00:00Z");
        std::fs::write(&path, toml::to_string_pretty(&c).unwrap()).unwrap();
        let back = read_claim(&path).expect("a parseable claim");
        assert_eq!(back, c);
        let listed = list_claims(dir.path());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].node_id, "2");
    }

    // trace:STORY-711 | ai:claude
    #[test]
    fn claim_authorized_by_round_trips_through_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = claim_path(dir.path(), "FR-1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut c = claim("2", "imac", 99, "2026-06-16T12:00:00Z");
        c.authorized_by = Some("advisor-abc".to_string());
        std::fs::write(&path, toml::to_string_pretty(&c).unwrap()).unwrap();
        let back = read_claim(&path).expect("a parseable claim");
        assert_eq!(back, c);
        assert_eq!(back.authorized_by.as_deref(), Some("advisor-abc"));
    }

    // trace:STORY-711 | ai:claude
    #[test]
    fn claim_authorized_by_defaults_to_none_for_old_toml_without_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = claim_path(dir.path(), "FR-1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Old claim shape, no `authorized_by` key at all.
        std::fs::write(
            &path,
            r#"
scope = "FR-1"
node_id = "2"
clone_path = "/home/joe/ai/aida-b"
host = "imac"
pid = 99
agent = "codex-implementer-1"
started_at = "2026-06-16T12:00:00Z"
heartbeat_at = "2026-06-16T12:00:00Z"
ttl_secs = 1800
"#,
        )
        .unwrap();
        let back = read_claim(&path).expect("a parseable claim");
        assert_eq!(back.authorized_by, None);
    }

    // ── process-lock (drain/solo) decision table (STORY-638) ──
    //
    // Drain/solo claims ARE process-backed, so `decide_claim` is exercised here
    // exactly as it governs the shared drain/solo lock: a fresh foreign claim is
    // built via `build_lock_claim` (process_backed = true) and decided.

    /// A foreign process-lock claim on `host`/`pid`, heartbeat now-ish.
    fn lock_claim(host: &str, pid: u32, heartbeat_at: &str) -> Claim {
        Claim {
            pid_namespace: crate::agent_registry::current_pid_namespace(),
            claim_id: None,
            scope: "drain".to_string(),
            node_id: "2".to_string(),
            clone_path: "/home/joe/ai/aida-b".to_string(),
            checkout_is_primary: None,
            host: host.to_string(),
            pid,
            pid_start_time: Some("2026-06-16T11:59:00+00:00".to_string()),
            agent: "burndown run".to_string(),
            started_at: heartbeat_at.to_string(),
            heartbeat_at: heartbeat_at.to_string(),
            ttl_secs: 1800,
            process_backed: true,
            review_verb: false,
            authorized_by: None,
            lease_id: None,
        }
    }

    #[test]
    fn drain_dead_pid_same_host_reclaims_immediately() {
        // The slice-2 fast path: a drain holder whose pid is dead on OUR host
        // → reclaim now (the process IS the drain), even with a fresh heartbeat.
        let existing = lock_claim("imac", 4242, "2026-06-16T11:59:55Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    #[test]
    fn drain_live_pid_same_host_refuses() {
        // A live drain in another clone, same host → refuse.
        let existing = lock_claim("imac", 4242, "2026-06-16T11:59:30Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Refuse { .. }), "got {d:?}");
    }

    #[test]
    fn drain_same_pid_different_start_time_reclaims() {
        let existing = lock_claim("imac", 4242, "2026-06-16T11:59:30Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |pid, start| pid == 4242 && start == Some("different-start"),
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    #[test]
    fn drain_stale_ttl_reclaims_even_when_pid_alive() {
        // Heartbeat aged past the TTL (pid-recycle / cross-host backstop) →
        // reclaim even with the pid reported alive.
        let existing = lock_claim("imac", 4242, "2026-06-16T11:00:00Z"); // 3600s
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    #[test]
    fn drain_cross_host_live_within_ttl_refuses() {
        // A drain holder on a DIFFERENT host within TTL: pid probe is meaningless
        // → refuse (no fast-path reclaim of a remote live drain).
        let existing = lock_claim("otherhost", 4242, "2026-06-16T11:59:00Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Refuse { .. }), "got {d:?}");
    }

    #[test]
    fn build_lock_claim_is_process_backed_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let c = build_lock_claim(
            dir.path(),
            LockKind::Drain,
            dir.path(),
            "burndown run --status approved",
            1800,
        );
        assert!(c.process_backed, "drain/solo claims must be process-backed");
        assert_eq!(c.scope, "drain");
        assert_eq!(c.agent, "burndown run --status approved");
        assert_eq!(c.pid, std::process::id());
    }

    #[test]
    fn lock_claim_path_names_per_kind() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            lock_claim_path(dir.path(), LockKind::Drain).ends_with("coordination/drain.lock.toml")
        );
        assert!(
            lock_claim_path(dir.path(), LockKind::Solo).ends_with("coordination/solo.lock.toml")
        );
    }

    #[test]
    fn acquire_lock_is_unavailable_without_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join(".aida-store");
        let out = acquire_lock_claim(
            &missing,
            LockKind::Drain,
            dir.path(),
            "burndown run",
            1800,
            false,
        )
        .unwrap();
        assert!(
            matches!(out, LockAcquireOutcome::Unavailable(_)),
            "got {out:?}"
        );
    }

    #[test]
    fn acquire_lock_is_unavailable_without_origin_remote() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&store)
            .output()
            .unwrap();
        let out = acquire_lock_claim(&store, LockKind::Solo, dir.path(), "solo run", 1800, false)
            .unwrap();
        assert!(
            matches!(out, LockAcquireOutcome::Unavailable(_)),
            "got {out:?}"
        );
    }

    // ── BUG-1764: the reporting-staleness predicate ────────────────────────
    //
    // Before BUG-1764 NO reader of `list_claims` applied an expiry predicate:
    // `print_cross_clone_leases` filtered only on `clone_path`, and
    // `print_status_coordination_section` (`aida status --full`, `aida doctor`)
    // and `team::build_team_view` took the whole list. Measured on the
    // reporter's host: 211 claims reported active, oldest 8_078_324s against
    // its own 1800s TTL.
    //
    // Liveness is injected, so the PID-collision case the spec specifies —
    // `pid = 2` (`kthreadd`) with a `pid_start_time` later than boot — is
    // reproducible without root and without a real pid 2.
    // trace:BUG-1764 | ai:claude

    /// A NON-process-backed foreign claim: the session-lease shape, whose
    /// recorded pid is the ephemeral `aida session start` shell.
    fn lease_claim(host: &str, pid: u32, heartbeat_at: &str) -> Claim {
        Claim {
            pid_namespace: crate::agent_registry::current_pid_namespace(),
            claim_id: None,
            scope: "BUG-1817".to_string(),
            node_id: "4".to_string(),
            clone_path: "/home/joe.mooney/ai/aida".to_string(),
            checkout_is_primary: None,
            host: host.to_string(),
            pid,
            pid_start_time: Some("2026-10-01T22:05:10+00:00".to_string()),
            agent: "implementer".to_string(),
            started_at: heartbeat_at.to_string(),
            heartbeat_at: heartbeat_at.to_string(),
            ttl_secs: 1800,
            process_backed: false,
            review_verb: false,
            authorized_by: None,
            lease_id: None,
        }
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    /// Clause 1 — an aged-out claim is stale; a fresh one is not. This is the
    /// clause that catches every lease in the filed measurement, and the
    /// reproduction that survived the operator's hand-clear: BUG-1817 on host
    /// `spock`, age 26055s against its own `ttl_secs = 1800`.
    #[test]
    fn bug_1764_ttl_expiry_is_applied_to_a_foreign_lease() {
        let c = lease_claim("spock", 1134977, "2026-10-01T22:05:14+00:00");
        // 26055s later — 14x past the 1800s TTL the claim itself carries.
        let reason = claim_staleness(
            &c,
            at("2026-10-02T05:19:29+00:00"),
            "imac",
            |_, _| true,
            |_| false,
        )
        .expect("a lease 26055s past its 1800s TTL must read stale");
        assert!(
            reason.contains("1800s TTL"),
            "reason should name the TTL it breached, got {reason:?}"
        );
        // Fresh: 60s old, well inside the TTL → presumed live.
        assert_eq!(
            claim_staleness(
                &c,
                at("2026-10-01T22:06:14+00:00"),
                "imac",
                |_, _| true,
                |_| false
            ),
            None,
            "a lease inside its TTL must stay visible"
        );
    }

    /// Clause 2 — a LIVE pid must never rescue an aged-out claim. This is the
    /// structural fix for the filed defect: `pr-2256` recorded `pid = 2`
    /// (`kthreadd`) and `bug-1692` recorded `pid = 202` (a live kworker), and
    /// any predicate that asked only "does this pid exist" saw them as live
    /// forever. `is_alive` says yes to everything here and the claim is still
    /// stale, because the TTL is evaluated first and independently.
    #[test]
    fn bug_1764_a_live_pid_cannot_rescue_an_aged_out_claim() {
        for pid in [2u32, 202] {
            let c = lease_claim("imac", pid, "2026-09-28T12:26:18+00:00");
            assert!(
                claim_staleness(
                    &c,
                    at("2026-10-01T22:00:00+00:00"),
                    "imac",
                    |_, _| true,
                    |_| false
                )
                .is_some(),
                "pid {pid} colliding with a live kernel thread must not keep an \
                 aged-out lease alive"
            );
        }
    }

    /// Clause 2 — the strict identity probe. A recorded start time that
    /// disagrees with the kernel's means the PID was recycled: the filed
    /// leases recorded Sep 28 while pid 2 and pid 202 actually started Sep 4
    /// at boot.
    #[test]
    fn bug_1764_strict_probe_rejects_a_recycled_pid() {
        let boot = |_| Some("2026-09-04T00:00:00+00:00".to_string());
        let exact = |_| Some("linux-starttime:42".to_string());
        // Recorded Sep 28, kernel says Sep 4 → mismatch → dead.
        assert!(
            !strictly_alive_with(2, Some("2026-09-28T12:26:18+00:00"), |_| true, boot, exact),
            "a recorded start time that differs from the kernel's must read dead"
        );
        // Recorded == actual → alive.
        assert!(
            strictly_alive_with(2, Some("2026-09-04T00:00:00+00:00"), |_| true, boot, exact),
            "a matching start time must read alive"
        );
        // Exact tick record matches exact probe without relying on legacy btime.
        assert!(
            strictly_alive_with(2, Some("linux-starttime:42"), |_| true, |_| None, exact),
            "an exact tick identity must read alive against the exact probe"
        );
        // Pid not alive at all → dead, regardless of the recorded identity.
        assert!(
            !strictly_alive_with(2, Some("2026-09-04T00:00:00+00:00"), |_| false, boot, exact),
            "a dead pid must read dead"
        );
    }

    /// Clause 2 — a claim with NO `pid_start_time` is UNVERIFIABLE, not live.
    /// Three of the eight filed leases (`bug-1692`, `task-1500`, `task-1531`)
    /// carry no `pid_start_time` at all, and `bug-1692` is the case where both
    /// defects land together: no recorded identity AND a live colliding kernel
    /// thread. This is deliberately the OPPOSITE of
    /// `aida_core::liveness::process_identity_is_alive`, which returns `true`
    /// on a missing record (the TASK-1284 reclaim degrade) — see
    /// `strictly_alive`'s doc comment for why reporting must not inherit it.
    #[test]
    fn bug_1764_absent_pid_start_time_is_unverifiable_not_live() {
        assert!(
            !strictly_alive_with(
                202,
                None,
                |_| true,
                |_| Some("2026-09-04T00:00:00+00:00".to_string()),
                |_| Some("linux-starttime:42".to_string()),
            ),
            "no recorded pid_start_time must read NOT live, even for a live pid"
        );
        // And a kernel that cannot report a start time is equally unverifiable.
        assert!(
            !strictly_alive_with(
                202,
                Some("2026-09-28T00:00:00+00:00"),
                |_| true,
                |_| None,
                |_| None,
            ),
            "an unreadable kernel start time must read NOT live"
        );
        // Guard the contrast with the reclaim predicate we deliberately did
        // NOT change: it still trusts a missing record, and must keep doing so.
        assert!(
            aida_core::liveness::process_identity_is_alive(std::process::id(), None),
            "the drain/solo reclaim degrade must be left intact"
        );
    }

    /// Clause 3 — a claim whose `host` is ours is evaluated against the LOCAL
    /// process table even though its `clone_path` differs. All eight leases in
    /// the filed measurement were `host = "imac"` queried from `imac`, yet were
    /// filed as unreachable "cross-clone" purely because the path differed.
    #[test]
    fn bug_1764_same_host_different_clone_is_evaluated_locally() {
        let mut c = lease_claim("imac", 2, "2026-10-01T22:00:00+00:00");
        c.process_backed = true; // a drain/solo claim: pid liveness is exact
        assert_ne!(
            c.clone_path, "/home/joe/ai/aida",
            "fixture is a foreign clone"
        );
        // Inside its TTL, so clause 1 cannot be what decides this. Same host +
        // a dead pid → stale via the local process table.
        let reason = claim_staleness(
            &c,
            at("2026-10-01T22:10:00+00:00"),
            "imac",
            |_, _| false,
            |_| false,
        )
        .expect("same-host claim with a dead pid must read stale");
        assert!(
            reason.contains("not running"),
            "reason should name the pid probe, got {reason:?}"
        );
        // The SAME claim on a different host is not locally probeable, so the
        // pid verdict must not be applied to it.
        let remote = lease_claim("spock", 2, "2026-10-01T22:00:00+00:00");
        assert_eq!(
            claim_staleness(
                &remote,
                at("2026-10-01T22:10:00+00:00"),
                "imac",
                |_, _| false,
                |_| false
            ),
            None,
            "a foreign-HOST claim inside its TTL must not be judged by our pid table"
        );
    }

    /// A non-process-backed session lease must NOT be called stale merely
    /// because its ephemeral `session start` shell has exited — that pid dies
    /// immediately by design. Only the TTL governs it. Guards against the
    /// obvious over-correction while fixing this bug.
    #[test]
    fn bug_1764_ephemeral_session_pid_death_is_not_staleness() {
        let c = lease_claim("imac", 1134977, "2026-10-01T22:00:00+00:00");
        assert!(!c.process_backed);
        assert_eq!(
            claim_staleness(
                &c,
                at("2026-10-01T22:10:00+00:00"),
                "imac",
                |_, _| false,
                |_| false
            ),
            None,
            "a session lease must survive the death of its launching shell"
        );
    }

    /// Each distinct recorded clone path string is read once, an alias apart from
    /// its target, so every claim sees what main's per-claim read sees.
    // trace:BUG-2989 | ai:claude
    #[test]
    fn bug_2989_partition_reads_each_recorded_path_once() {
        let fixture = tempfile::tempdir().unwrap();
        let clone = fixture.path().join("clone");
        let alias = fixture.path().join("alias");
        std::fs::create_dir_all(crate::leases::leases_dir(&clone)).unwrap();
        std::os::unix::fs::symlink(&clone, &alias).unwrap();
        let claims = [&clone, &alias, &clone].map(|root| {
            let mut claim = lease_claim("local", 1, "2026-10-01T22:00:00Z");
            claim.clone_path = root.display().to_string();
            claim
        });
        crate::leases::LEASE_TABLE_READS.set(0);
        partition_claims(claims.into(), at("2026-10-01T23:00:00Z"), "local");
        assert_eq!(crate::leases::LEASE_TABLE_READS.replace(0), 2);
    }

    fn bug_2989_lease(root: &Path, scope: &str) {
        let (dir, wt) = (crate::leases::leases_dir(root), root.join("wt"));
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let lease: crate::SessionLease = serde_json::from_value(serde_json::json!({
            "id": "feedbeef0002", "scope": scope, "slug": "s", "owner": "t", "branch": "b",
            "hostname": "h", "worktree_path": wt, "started_at": Utc::now().to_rfc3339(),
            "pid_namespace": crate::agent_registry::current_pid_namespace() }))
        .unwrap();
        let text = toml::to_string(&lease).unwrap();
        std::fs::write(dir.join("feedbeef0002.toml"), text).unwrap();
    }

    /// A2: verdicts and reasons equal a fresh read per claim, beside a malformed
    /// and an unreadable record.
    #[test]
    fn bug_2989_partition_matches_a_fresh_read_per_claim() {
        let fixture = tempfile::tempdir().unwrap();
        let clone = fixture.path().join("clone");
        bug_2989_lease(&clone, "BUG-9999");
        let dir = crate::leases::leases_dir(&clone);
        std::fs::write(dir.join("bad.toml"), "scope = [").unwrap();
        std::fs::write(dir.join("locked.toml"), "").unwrap();
        let locked = std::os::unix::fs::PermissionsExt::from_mode(0);
        std::fs::set_permissions(dir.join("locked.toml"), locked).unwrap();
        let mut claims = vec![lease_claim("local", 1, "2026-10-01T22:00:00Z"); 2];
        for (claim, scope) in claims.iter_mut().zip(["BUG-9999", "X-1"]) {
            (claim.clone_path, claim.scope) = (clone.display().to_string(), scope.into());
        }
        let now = Utc::now();
        let probe = |c: &Claim| probe_session_liveness(c, "local");
        let fresh = |c: &Claim| claim_staleness(c, now, "local", strictly_alive, probe);
        let want: Vec<_> = claims.iter().map(|c| (c.scope.clone(), fresh(c))).collect();
        assert!(want[0].1.is_none() && want[1].1.is_some(), "{want:?}");
        let (live, stale) = partition_claims(claims, now, "local");
        let mut got: Vec<_> = live.into_iter().map(|c| (c.scope, None)).collect();
        got.extend(stale.into_iter().map(|(c, r)| (c.scope, Some(r))));
        assert_eq!(got, want);
    }

    /// A2b: a lease written after the listing, before the removal, keeps a
    /// reviewer claim: the prune re-reads its sessions directory first.
    #[test]
    fn bug_2989_a_live_reviewer_is_not_pruned() {
        let (_dir, store, mut review) = bug_2902_fixture();
        (review.scope, review.review_verb) = ("REVIEW-9".into(), true);
        let path = claim_path(&store, &review.scope);
        std::fs::write(&path, toml::to_string(&review).unwrap()).unwrap();
        bug_2902_git(&store, &["add", LEASES_SUBDIR]);
        bug_2902_git(&store, &["commit", "-m", "review claim"]);
        let code = PathBuf::from(&review.clone_path);
        AFTER_PRUNE_REFRESH.set(Some(Box::new(move || bug_2989_lease(&code, "REVIEW-9"))));
        let outcome = release_stale_foreign_claim(&store, &review).unwrap();
        assert!(matches!(outcome, StaleClaim::Changed) && path.exists());
    }

    fn bug_2989_second_look(published: bool, inject: fn(&Path, &str)) -> Result<StaleClaim> {
        let (dir, store, mut review) = bug_2902_fixture();
        (review.scope, review.review_verb) = ("REVIEW-9".into(), true);
        let path = claim_path(&store, &review.scope);
        if published {
            bug_2902_seed(&store, &review);
        } else {
            std::fs::write(&path, toml::to_string(&review).unwrap()).unwrap();
            bug_2902_git(&store, &["add", LEASES_SUBDIR]);
            bug_2902_git(&store, &["commit", "-m", "review claim"]);
        }
        let rel = path.strip_prefix(&store).unwrap().to_str().unwrap();
        let before = bug_2902_claim_state(dir.path(), &store, &path, rel);
        let code = PathBuf::from(&review.clone_path);
        AFTER_PRUNE_PROBE.set(Some(Box::new(move || inject(&code, "REVIEW-9"))));
        let result = release_stale_foreign_claim(&store, &review);
        assert!(path.is_file());
        let after = bug_2902_claim_state(dir.path(), &store, &path, rel);
        assert_eq!(after, before);
        result
    }

    #[test]
    fn bug_2989_second_look_local() {
        let outcome = bug_2989_second_look(false, bug_2989_lease).unwrap();
        assert_eq!(outcome, StaleClaim::Changed);
    }

    #[test]
    fn bug_2989_second_look_published() {
        let outcome = bug_2989_second_look(true, bug_2989_lease).unwrap();
        assert_eq!(outcome, StaleClaim::Changed);
    }

    #[test]
    fn bug_2989_second_look_unreadable() {
        let error = bug_2989_second_look(false, |root, scope| {
            let dir = crate::leases::leases_dir(root);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("broken.toml"), format!("scope = \"{scope}\"\n[")).unwrap();
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("claim was not removed") && error.contains("does not parse"));
    }

    /// `partition_claims` is the single entry point every reporting surface
    /// uses, so a new reader cannot forget the predicate. Asserts the split
    /// keeps the live claim and reports the reason for the dead one.
    #[test]
    fn bug_1764_partition_splits_live_from_stale() {
        let fresh = lease_claim("spock", 1, "2026-10-01T22:05:00+00:00");
        let mut aged = lease_claim("spock", 2, "2026-09-01T00:00:00+00:00");
        aged.scope = "ADR-7".to_string();
        let (live, stale) = partition_claims(
            vec![fresh.clone(), aged.clone()],
            at("2026-10-01T22:06:00+00:00"),
            "imac",
        );
        assert_eq!(live.len(), 1, "the fresh claim must survive");
        assert_eq!(live[0].scope, "BUG-1817");
        assert_eq!(stale.len(), 1, "the aged claim must be reported stale");
        assert_eq!(stale[0].0.scope, "ADR-7");
        assert!(stale[0].1.contains("TTL"), "got {:?}", stale[0].1);
    }

    // ── BUG-1765: a verified-live session outranks TTL age ────────────────
    //
    // A session-lease claim's heartbeat is never refreshed (its writer exits
    // immediately), so before BUG-1765 every session claim read reclaimable
    // 1800s after `session start` — while its session was still working —
    // and a peer clone was told to RECLAIM the scope, the exact duplicate-
    // work race the registry exists to prevent. The injected `session_live`
    // probe can only ADD liveness: `true` is a positive same-host
    // verification, `false` is "no signal" and leaves every older clause
    // deciding unchanged.
    // trace:BUG-1765 | ai:claude

    /// AC2: a session-lease claim whose holding session is verified live must
    /// not yield `Reclaim` purely because `ttl_secs` elapsed.
    #[test]
    fn bug_1765_live_session_claim_past_ttl_is_refused_not_reclaimed() {
        // 3600s old against a 1800s TTL — aged out, but verified live.
        let existing = session_claim("2", "imac", 4242, "2026-06-16T11:00:00Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| true,
        );
        assert!(matches!(d, ClaimDecision::Refuse { .. }), "got {d:?}");
    }

    /// AC3 (the adjacent half): with NO affirmative probe signal the TTL
    /// backstop still reclaims the same aged claim — a gone holder cannot
    /// deadlock the scope. Differs from AC2's fixture only in the probe's
    /// answer, so the pair witnesses exactly what the probe changes.
    #[test]
    fn bug_1765_unaffirmed_session_claim_past_ttl_still_reclaims() {
        let existing = session_claim("2", "imac", 4242, "2026-06-16T11:00:00Z");
        let d = decide_claim(
            Some(&existing),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| false,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    /// The probe is gated OFF process-backed claims: a drain/solo lock is
    /// governed by its own exact pid probe and TTL, and even a (buggy) probe
    /// answering `true` must not rescue it.
    #[test]
    fn bug_1765_probe_cannot_rescue_a_process_backed_claim() {
        // Dead pid, fresh heartbeat → reclaim, probe ignored.
        let dead = lock_claim("imac", 4242, "2026-06-16T11:59:55Z");
        let d = decide_claim(
            Some(&dead),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| false,
            |_| true,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
        // Live pid, aged-out heartbeat → reclaim, probe still ignored.
        let aged = lock_claim("imac", 4242, "2026-06-16T11:00:00Z");
        let d = decide_claim(
            Some(&aged),
            &ours("1", "imac"),
            now(),
            "imac",
            |_, _| true,
            |_| true,
        );
        assert!(matches!(d, ClaimDecision::Reclaim { .. }), "got {d:?}");
    }

    /// AC4's predicate: `claim_staleness` mirrors `decide_claim`, so every
    /// reporting surface behind `partition_claims` (`aida session leases`,
    /// `status`, `doctor`, `team`) shows a verified-live cross-clone session
    /// as live past its TTL, and an unaffirmed one as stale.
    #[test]
    fn bug_1765_staleness_mirrors_decide_for_a_live_session_past_ttl() {
        let c = lease_claim("imac", 1134977, "2026-10-01T22:05:14+00:00");
        let aged = at("2026-10-02T05:19:29+00:00"); // 26055s past the 1800s TTL
        assert_eq!(
            claim_staleness(&c, aged, "imac", |_, _| false, |_| true),
            None,
            "a verified-live session's claim must be reported live past its TTL"
        );
        assert!(
            claim_staleness(&c, aged, "imac", |_, _| false, |_| false).is_some(),
            "with no probe signal the TTL verdict is unchanged"
        );
    }

    /// Plumbing: the real probe reads the holder clone's OWN local lease
    /// table and affirms a standing (here: Dormant — worktree exists, no live
    /// claude, young) lease for the claim's scope, case-insensitively; it
    /// affirms nothing for a remote host, a different scope, a deleted clone,
    /// a process-backed claim, or a deleted worktree.
    #[test]
    fn bug_1765_probe_reads_the_holder_clones_local_lease_table() {
        let dir = tempfile::tempdir().unwrap();
        let clone_root = dir.path();
        let sessions = clone_root.join(".aida").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let worktree = clone_root.join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let started = Utc::now().to_rfc3339();
        // Serialize the lease through the toml crate so the worktree path is
        // escaped correctly on every platform (a raw format! into a TOML
        // basic string would corrupt Windows backslashes).
        let mut lease = toml::map::Map::new();
        // This fixture models a local, observable lease.
        // trace:BUG-2425 | ai:codex
        lease.insert(
            "pid_namespace".into(),
            toml::Value::Integer(crate::agent_registry::current_pid_namespace().unwrap() as i64),
        );
        for (k, v) in [
            ("id", "feedbeef0001"),
            ("scope", "BUG-9999"),
            ("slug", "bug-9999"),
            ("owner", "test"),
            ("branch", "bug-9999"),
            ("hostname", "testhost"),
        ] {
            lease.insert(k.to_string(), toml::Value::String(v.to_string()));
        }
        lease.insert(
            "worktree_path".to_string(),
            toml::Value::String(worktree.display().to_string()),
        );
        lease.insert(
            "started_at".to_string(),
            toml::Value::String(started.clone()),
        );
        std::fs::write(
            sessions.join("feedbeef0001.toml"),
            toml::to_string(&toml::Value::Table(lease)).unwrap(),
        )
        .unwrap();
        let mut c = lease_claim("imac", 1, &started);
        c.scope = "bug-9999".to_string(); // matches "BUG-9999" case-insensitively
        c.clone_path = clone_root.display().to_string();
        let now_t = Utc::now();
        assert!(
            probe_session_liveness_with(&c, "imac", &[], now_t),
            "a standing lease for the scope must affirm the claim"
        );
        assert!(
            !probe_session_liveness_with(&c, "otherhost", &[], now_t),
            "a remote host is never affirmed"
        );
        let mut other_scope = c.clone();
        other_scope.scope = "BUG-0000".to_string();
        assert!(
            !probe_session_liveness_with(&other_scope, "imac", &[], now_t),
            "a scope with no lease in the holder clone is not affirmed"
        );
        let mut gone_clone = c.clone();
        gone_clone.clone_path = clone_root.join("nope").display().to_string();
        assert!(
            !probe_session_liveness_with(&gone_clone, "imac", &[], now_t),
            "a deleted clone is not affirmed"
        );
        let mut locked = c.clone();
        locked.process_backed = true;
        assert!(
            !probe_session_liveness_with(&locked, "imac", &[], now_t),
            "the probe never applies to a process-backed claim"
        );
        // Reap the worktree: the lease now classifies Stale → no affirmation,
        // so the TTL backstop reclaims a genuinely gone same-host holder.
        std::fs::remove_dir(&worktree).unwrap();
        assert!(
            !probe_session_liveness_with(&c, "imac", &[], now_t),
            "a deleted worktree must not be affirmed"
        );
    }

    // trace:TASK-1930 | ai:agy
    #[test]
    fn task_1930_release_claim_rechecks_ownership_after_pull_rebase() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        let clone_a_store = dir.path().join("clone_a_store");
        let clone_b_store = dir.path().join("clone_b_store");
        let clone_a_root = dir.path().join("clone_a");
        let clone_b_root = dir.path().join("clone_b");
        std::fs::create_dir_all(&clone_a_root).unwrap();
        std::fs::create_dir_all(&clone_b_root).unwrap();

        let status = std::process::Command::new("git")
            .args(["init", "--bare", origin.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());

        aida_core::git_ops::init(&clone_a_store).unwrap();
        aida_core::git_ops::configure_user(&clone_a_store, "Test", "test@example.com").unwrap();
        let status = std::process::Command::new("git")
            .current_dir(&clone_a_store)
            .args(["remote", "add", "origin", origin.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::write(clone_a_store.join("README.md"), "seed\n").unwrap();
        aida_core::git_ops::add(&clone_a_store, &["README.md"]).unwrap();
        aida_core::git_ops::commit(&clone_a_store, "seed").unwrap();
        let branch = aida_core::git_ops::current_branch(&clone_a_store).unwrap();
        assert!(aida_core::git_ops::push(&clone_a_store, "origin", &branch).unwrap());

        let status = std::process::Command::new("git")
            .args([
                "clone",
                origin.to_str().unwrap(),
                clone_b_store.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        aida_core::git_ops::configure_user(&clone_b_store, "Test", "test@example.com").unwrap();

        // Clone A acquires the claim first.
        let out_a = acquire_claim(
            &clone_a_store,
            "TASK-1930",
            &clone_a_root,
            "claude",
            false,
            false,
        )
        .unwrap();
        assert_eq!(out_a, AcquireOutcome::Acquired);

        // A reviewer keeps the legacy force policy (BUG-2586 leaves reviewer
        // coexistence unchanged). Clone B pushes to origin while Clone A's local
        // store still has Clone A's own claim on disk.
        let out_b = acquire_claim(
            &clone_b_store,
            "TASK-1930",
            &clone_b_root,
            "claude",
            true,
            true,
        )
        .unwrap();
        assert!(matches!(
            out_b,
            AcquireOutcome::Acquired | AcquireOutcome::Reclaimed(_)
        ));

        // Clone A now calls release_claim: before pull_rebase its local disk
        // says clone_a_root owns the claim, but after pull_rebase origin's tip
        // says clone_b_root owns it. release_claim must NOT delete Clone B's claim.
        release_claim(&clone_a_store, "TASK-1930", &clone_a_root, "ending-lease");

        let surviving = read_claim(&claim_path(&clone_a_store, "TASK-1930"))
            .expect("Clone B's claim must survive Clone A's release_claim after pull_rebase");
        assert_eq!(surviving.clone_path, canonical_clone_path(&clone_b_root));
    }

    // trace:TASK-1930 | ai:agy
    #[test]
    fn task_1930_acquire_claim_and_lock_claim_fail_closed_on_unsafe_store_and_local_write_errors() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        let store_root = dir.path().join("store");
        let clone_root = dir.path().join("clone");
        std::fs::create_dir_all(&clone_root).unwrap();

        let status = std::process::Command::new("git")
            .args(["init", "--bare", origin.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());

        aida_core::git_ops::init(&store_root).unwrap();
        aida_core::git_ops::configure_user(&store_root, "Test", "test@example.com").unwrap();
        let status = std::process::Command::new("git")
            .current_dir(&store_root)
            .args(["remote", "add", "origin", origin.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::write(store_root.join("README.md"), "seed\n").unwrap();
        aida_core::git_ops::add(&store_root, &["README.md"]).unwrap();
        aida_core::git_ops::commit(&store_root, "seed").unwrap();
        let branch = aida_core::git_ops::current_branch(&store_root).unwrap();
        assert!(aida_core::git_ops::push(&store_root, "origin", &branch).unwrap());

        // 1. Unsafe store (rebase in progress): ensure_store_write_safe fails inside
        // with_store_write_lock and MUST propagate as Err (fail-closed), never Ok(Unavailable).
        let rebase_dir = store_root.join(".git").join("rebase-merge");
        std::fs::create_dir_all(&rebase_dir).unwrap();
        let unsafe_claim = acquire_claim(
            &store_root,
            "TASK-1930",
            &clone_root,
            "claude",
            false,
            false,
        );
        assert!(
            unsafe_claim.is_err(),
            "acquire_claim must fail closed on an unsafe (mid-rebase) store, got {unsafe_claim:?}"
        );
        let unsafe_lock = acquire_lock_claim(
            &store_root,
            LockKind::Drain,
            &clone_root,
            "aida queue drain",
            60,
            false,
        );
        assert!(
            unsafe_lock.is_err(),
            "acquire_lock_claim must fail closed on an unsafe (mid-rebase) store, got {unsafe_lock:?}"
        );
        std::fs::remove_dir_all(&rebase_dir).unwrap();

        // 2. Local claim-file write failure (after refresh_store succeeds) MUST
        // propagate as Err, never Ok(Unavailable).
        let lease_file_as_dir = claim_path(&store_root, "TASK-1930");
        std::fs::create_dir_all(&lease_file_as_dir).unwrap();
        let claim_write_err = acquire_claim(
            &store_root,
            "TASK-1930",
            &clone_root,
            "claude",
            false,
            false,
        );
        assert!(
            claim_write_err.is_err(),
            "acquire_claim must propagate claim-file write failure as Err, got {claim_write_err:?}"
        );
        std::fs::remove_dir_all(&lease_file_as_dir).unwrap();

        let lock_file_as_dir = lock_claim_path(&store_root, LockKind::Drain);
        std::fs::create_dir_all(&lock_file_as_dir).unwrap();
        let lock_write_err = acquire_lock_claim(
            &store_root,
            LockKind::Drain,
            &clone_root,
            "aida queue drain",
            60,
            false,
        );
        assert!(
            lock_write_err.is_err(),
            "acquire_lock_claim must propagate claim-file write failure as Err, got {lock_write_err:?}"
        );
        std::fs::remove_dir_all(&lock_file_as_dir).unwrap();

        // 3. Local git commit error (after refresh_store and git add succeed, via a
        // ref lock `.git/refs/heads/<branch>.lock`) MUST propagate as Err and must
        // not roll back pre-existing HEAD.
        let head_before = aida_core::git_ops::head_sha(&store_root).unwrap();
        let branch_lock = store_root
            .join(".git")
            .join("refs")
            .join("heads")
            .join(format!("{branch}.lock"));
        std::fs::write(&branch_lock, "locked").unwrap();

        let claim_res = acquire_claim(
            &store_root,
            "TASK-1930",
            &clone_root,
            "claude",
            false,
            false,
        );
        assert!(
            claim_res.is_err(),
            "acquire_claim must propagate git commit failure as Err, got {claim_res:?}"
        );
        let lock_res = acquire_lock_claim(
            &store_root,
            LockKind::Drain,
            &clone_root,
            "aida queue drain",
            60,
            false,
        );
        assert!(
            lock_res.is_err(),
            "acquire_lock_claim must propagate git commit failure as Err, got {lock_res:?}"
        );
        std::fs::remove_file(&branch_lock).unwrap();
        assert_eq!(
            aida_core::git_ops::head_sha(&store_root).unwrap(),
            head_before,
            "failed local claim commit must not roll back pre-existing HEAD"
        );
    }

    // trace:TASK-1930 | ai:agy
    #[test]
    fn task_1930_coordination_claim_and_release_wait_for_store_write_lock_barrier() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        let store_root = dir.path().join("store");
        let clone_root = dir.path().join("clone");
        std::fs::create_dir_all(&clone_root).unwrap();

        assert!(std::process::Command::new("git")
            .args(["init", "--bare", origin.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        aida_core::git_ops::init(&store_root).unwrap();
        aida_core::git_ops::configure_user(&store_root, "Test", "test@example.com").unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&store_root)
            .args(["remote", "add", "origin", origin.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        std::fs::write(store_root.join("README.md"), "seed\n").unwrap();
        aida_core::git_ops::add(&store_root, &["README.md"]).unwrap();
        aida_core::git_ops::commit(&store_root, "seed").unwrap();
        let branch = aida_core::git_ops::current_branch(&store_root).unwrap();
        assert!(aida_core::git_ops::push(&store_root, "origin", &branch).unwrap());

        let initial_head = aida_core::git_ops::head_sha(&store_root).unwrap();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let store_holder = store_root.clone();
        let holder = std::thread::spawn(move || {
            aida_core::db::with_store_write_lock(&store_holder, || -> Result<()> {
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        });
        locked_rx.recv().unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let store_writer = store_root.clone();
        let clone_writer = clone_root.clone();
        let writer = std::thread::spawn(move || {
            let outcome = acquire_claim(
                &store_writer,
                "TASK-1930",
                &clone_writer,
                "claude",
                false,
                false,
            )
            .unwrap();
            done_tx.send(outcome).unwrap();
        });

        let wait_start = Instant::now();
        while aida_core::db::store_write_lock_contended_for(&store_root) == 0 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(10),
                "timed out waiting for acquire_claim to contend on store_write_lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            done_rx.try_recv().is_err(),
            "acquire_claim must not complete while store_write_lock is held"
        );
        assert_eq!(
            aida_core::git_ops::head_sha(&store_root).unwrap(),
            initial_head,
            "HEAD must not advance while store_write_lock is held"
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            AcquireOutcome::Acquired
        );
        writer.join().unwrap();
    }
}

#[cfg(test)]
#[path = "tests/bug_2162_evidence_refusal_tests.rs"]
mod bug_2162_evidence_refusal_tests;

// trace:BUG-2017 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2017_allocation_refusal_tests.rs"]
mod bug_2017_allocation_refusal_tests;

// trace:BUG-2378 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2378_lease_stamp_tests.rs"]
mod bug_2378_lease_stamp_tests;

// trace:BUG-2188 | ai:codex
#[cfg(test)]
mod bug2188_claim_rollback_tests {
    use super::*;
    #[test]
    fn bug2188_acquisition_receipt_adoption_and_conditional_release() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let hub = temp.path().join("hub.git");
        let root = temp.path().join("project");
        let store = root.join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        let run = |cwd: &Path, args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(
            temp.path(),
            &["init", "-q", "--bare", hub.to_str().unwrap()],
        );
        run(&store, &["init", "-q", "-b", "aida-store"]);
        run(&store, &["config", "user.name", "fixture"]);
        run(&store, &["config", "user.email", "fixture@test"]);
        run(&store, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        run(&store, &["remote", "add", "origin", hub.to_str().unwrap()]);
        run(&store, &["push", "-q", "-u", "origin", "aida-store"]);
        let (_, receipt) =
            acquire_claim_receipted(&store, "TASK-1", &root, "implementer", false, false).unwrap();
        let expected = receipt.expect("fresh acquisition has an invocation receipt");
        assert!(expected.claim_id.is_some());
        // A second implementer is no longer implicit same-clone adoption.
        // trace:BUG-2586 | ai:codex
        let error = acquire_claim_receipted(&store, "TASK-1", &root, "implementer", false, false)
            .unwrap_err();
        assert!(error.to_string().contains("implementer admission refused"));
        let mut successor = expected.clone();
        successor.claim_id = Some(uuid::Uuid::new_v4().to_string());
        aida_core::db::with_store_write_lock(&store, || {
            std::fs::write(claim_path(&store, "TASK-1"), toml::to_string(&successor)?)?;
            let rel = format!("coordination/leases/{}.toml", sanitize_scope("TASK-1"));
            aida_core::git_ops::add(&store, &[&rel])?;
            aida_core::git_ops::commit(&store, "successor")?;
            Ok(())
        })
        .unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", "aida-store").unwrap());
        assert!(!release_claim_receipt(&store, &expected).unwrap());
        assert_eq!(
            read_claim(&claim_path(&store, "TASK-1")).unwrap(),
            successor
        );
        let (_, receipt) =
            acquire_claim_receipted(&store, "TASK-2", &root, "implementer", false, false).unwrap();
        assert!(release_claim_receipt(&store, &receipt.unwrap()).unwrap());
        assert!(!claim_path(&store, "TASK-2").exists());
    }

    // Review round 1: a same-clone re-claim must rewrite the claim's
    // freshness/identity metadata (TTL and liveness read it) while keeping
    // the claim_id and granting no rollback authority.
    // trace:BUG-2188.ac41d009 | ai:claude
    #[test]
    fn bug2188_same_clone_reacquire_refreshes_metadata_without_receipt() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let hub = temp.path().join("hub.git");
        let root = temp.path().join("project");
        let store = root.join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        let run = |cwd: &Path, args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(
            temp.path(),
            &["init", "-q", "--bare", hub.to_str().unwrap()],
        );
        run(&store, &["init", "-q", "-b", "aida-store"]);
        run(&store, &["config", "user.name", "fixture"]);
        run(&store, &["config", "user.email", "fixture@test"]);
        run(&store, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        run(&store, &["remote", "add", "origin", hub.to_str().unwrap()]);
        run(&store, &["push", "-q", "-u", "origin", "aida-store"]);
        let (_, receipt) =
            acquire_claim_receipted(&store, "TASK-1", &root, "implementer", false, false).unwrap();
        let first = receipt.expect("fresh acquisition has an invocation receipt");
        // Age the stored claim as an earlier session's would be.
        let mut aged = first.clone();
        aged.started_at = "2026-01-01T00:00:00+00:00".into();
        aged.heartbeat_at = aged.started_at.clone();
        aged.pid = 1;
        aida_core::db::with_store_write_lock(&store, || {
            std::fs::write(claim_path(&store, "TASK-1"), toml::to_string(&aged)?)?;
            let rel = format!("coordination/leases/{}.toml", sanitize_scope("TASK-1"));
            aida_core::git_ops::add(&store, &[&rel])?;
            aida_core::git_ops::commit(&store, "aged")?;
            Ok(())
        })
        .unwrap();
        assert!(aida_core::git_ops::push(&store, "origin", "aida-store").unwrap());

        let (outcome, adopted) =
            acquire_claim_receipted(&store, "TASK-1", &root, "reviewer", true, false).unwrap();
        assert_eq!(outcome, AcquireOutcome::Acquired);
        assert!(adopted.is_none(), "same-clone adoption owns no rollback");
        let refreshed = read_claim(&claim_path(&store, "TASK-1")).unwrap();
        assert_eq!(refreshed.claim_id, first.claim_id, "claim_id is kept");
        assert_ne!(refreshed.started_at, aged.started_at);
        assert_ne!(refreshed.heartbeat_at, aged.heartbeat_at);
        assert_eq!(refreshed.pid, std::process::id());
        assert_eq!(refreshed.agent, "reviewer");
        assert!(refreshed.review_verb);
        // The refresh reached the shared store, not just the local file.
        run(&store, &["fetch", "-q", "origin"]);
        let remote = crate::test_git::git_command()
            .current_dir(&store)
            .args(["rev-parse", "HEAD", "origin/aida-store"])
            .output()
            .unwrap();
        let shas = String::from_utf8_lossy(&remote.stdout);
        let mut lines = shas.lines();
        assert_eq!(lines.next(), lines.next());
        // The refreshed claim now belongs to the re-claiming session: the
        // first invocation's receipt no longer authorizes deleting it.
        assert!(!release_claim_receipt(&store, &first).unwrap());
        assert!(claim_path(&store, "TASK-1").exists());
    }

    /// TASK-2069: a writer that committed on top of our unpushed claim
    /// commit (push runs outside the lock) no longer fails the CAS retry:
    /// our commit is dropped and the peer's commit kept.
    // trace:TASK-1955 | ai:claude (TASK-2069)
    #[test]
    fn unpushed_claim_commit_is_dropped_under_a_newer_local_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        let run = |args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(store)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q", "-b", "aida-store"]);
        run(&["config", "user.name", "fixture"]);
        run(&["config", "user.email", "fixture@test"]);
        run(&["commit", "-q", "--allow-empty", "-m", "seed"]);
        std::fs::create_dir_all(leases_dir(store)).unwrap();
        let claim = build_claim(store, "TASK-1", store, "implementer", false);
        std::fs::write(
            claim_path(store, "TASK-1"),
            toml::to_string(&claim).unwrap(),
        )
        .unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "claim"]);
        let claim_sha = aida_core::git_ops::head_sha(store).unwrap();
        std::fs::write(store.join("peer.txt"), "peer\n").unwrap();
        run(&["add", "peer.txt"]);
        run(&["commit", "-q", "-m", "peer"]);

        drop_unpushed_claim_commit(store, &claim_sha, &claim).unwrap();
        assert!(
            !claim_path(store, "TASK-1").exists(),
            "our claim commit is gone"
        );
        assert!(store.join("peer.txt").exists(), "the peer's commit is kept");
        let log = crate::test_git::git_command()
            .current_dir(store)
            .args(["log", "--format=%s"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout), "peer\nseed\n");
    }

    /// TASK-2101: when the rollback removed nothing (the claim commit was
    /// rewritten, so it is no longer an ancestor of HEAD), the drop reports
    /// failure instead of success, and the claim is left in place.
    // trace:TASK-1955 | ai:claude (TASK-2101)
    #[test]
    fn unpushed_claim_commit_drop_fails_when_nothing_was_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        let run = |args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(store)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q", "-b", "aida-store"]);
        run(&["config", "user.name", "fixture"]);
        run(&["config", "user.email", "fixture@test"]);
        run(&["commit", "-q", "--allow-empty", "-m", "seed"]);
        std::fs::create_dir_all(leases_dir(store)).unwrap();
        let claim = build_claim(store, "TASK-1", store, "implementer", false);
        std::fs::write(
            claim_path(store, "TASK-1"),
            toml::to_string(&claim).unwrap(),
        )
        .unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "claim"]);
        let claim_sha = aida_core::git_ops::head_sha(store).unwrap();
        // A peer's pull --rebase rewrote the claim commit under a new sha.
        run(&["commit", "-q", "--amend", "-m", "claim (rebased)"]);
        std::fs::write(store.join("peer.txt"), "peer\n").unwrap();
        run(&["add", "peer.txt"]);
        run(&["commit", "-q", "-m", "peer"]);

        let err =
            drop_unpushed_claim_commit(store, &claim_sha, &claim).expect_err("nothing was dropped");
        assert!(err.to_string().contains("was not dropped"), "{err}");
        assert!(claim_path(store, "TASK-1").exists(), "the claim stays");
    }

    #[test]
    fn bug2188_successor_claim_survives_exact_rollback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(leases_dir(dir.path())).unwrap();
        let expected = build_claim(dir.path(), "TASK-1", dir.path(), "implementer", false);
        let mut successor = expected.clone();
        successor.claim_id = Some(uuid::Uuid::new_v4().to_string());
        let path = claim_path(dir.path(), "TASK-1");
        let body = toml::to_string(&successor).unwrap();
        std::fs::write(&path, &body).unwrap();
        assert!(!delete_claim_receipt_locked(dir.path(), &expected).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        let mut legacy = expected;
        legacy.claim_id = None;
        std::fs::write(&path, toml::to_string(&legacy).unwrap()).unwrap();
        assert!(!delete_claim_receipt_locked(dir.path(), &legacy).unwrap());
    }
}

#[cfg(test)]
mod bug_2425_tests {
    use super::*;

    fn foreign_claim(heartbeat_at: &str) -> (Claim, Claim) {
        let mut holder = build_claim(
            Path::new("/absent/store"),
            "BUG-2425",
            Path::new("/holder"),
            "test",
            false,
        );
        holder.host = "test-host".into();
        holder.pid_namespace =
            Some(crate::agent_registry::current_pid_namespace().unwrap_or(0) ^ 1);
        holder.heartbeat_at = heartbeat_at.into();
        let mut ours = holder.clone();
        ours.clone_path = "/other-clone".into();
        (holder, ours)
    }

    // A foreign pid namespace is not evidence of death: within its TTL the
    // claim stands and its pid is never probed.
    // trace:BUG-2425 | ai:claude
    #[test]
    fn foreign_namespace_claim_within_ttl_is_held_without_a_pid_probe() {
        let now = Utc::now();
        let (mut holder, ours) = foreign_claim(&now.to_rfc3339());
        for process_backed in [false, true] {
            holder.process_backed = process_backed;
            let probe = |_: u32, _: Option<&str>| -> bool { panic!("foreign pid probe") };
            assert_eq!(
                claim_staleness(&holder, now, "test-host", probe, |_| false),
                None
            );
            assert!(matches!(
                decide_claim(Some(&holder), &ours, now, "test-host", probe, |_| false),
                ClaimDecision::Refuse { .. }
            ));
        }
    }

    // Heartbeat/TTL expiry is independent evidence and still reclaims a
    // foreign-namespace claim (advisor ruling, PR #3298 round 2).
    // trace:BUG-2425 | ai:claude
    #[test]
    fn foreign_namespace_claim_past_ttl_is_reclaimed() {
        let now = Utc::now();
        let (mut holder, ours) = foreign_claim("2020-01-01T00:00:00Z");
        for process_backed in [false, true] {
            holder.process_backed = process_backed;
            let probe = |_: u32, _: Option<&str>| -> bool { panic!("foreign pid probe") };
            let stale = claim_staleness(&holder, now, "test-host", probe, |_| false);
            assert!(stale.is_some_and(|r| r.contains("TTL")));
            assert!(matches!(
                decide_claim(Some(&holder), &ours, now, "test-host", probe, |_| false),
                ClaimDecision::Reclaim { .. }
            ));
        }
    }
}
