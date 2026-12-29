//! Drain-instance lock (BUG-538) — `.aida/drain.lock`.
//!
//! # The problem
//!
//! `aida burndown run` and `aida queue work --auto-complete` both INTEGRATE on
//! `main`: they merge PRs, push, create/remove worktrees, and share the same
//! `target/` build dir. Two of them running against the same repo tree at once
//! double-drive it — two integrators racing git ops, two sets of worktrees,
//! corrupted builds. Nothing prevented it; the "one drain at a time" invariant
//! relied on a human remembering which drains were live.
//!
//! # The lock (substrate-as-bouncer)
//!
//! On launch, every drain entry point acquires a GLOBAL lock — one drain per
//! repo, regardless of which command started it (a `burndown run` and a
//! `queue work --auto-complete` are mutually exclusive against each other, not
//! just against their own kind). The lock is a single JSON file at
//! `.aida/drain.lock` carrying the holder's `pid`, `started_at_utc`, the
//! `command` that launched it, and the `host`. A second launch reads it and:
//!
//! - **live process identity (regardless of age)** → REFUSE with the holder's pid / start / command.
//! - **stale** (process identity probe returns false) → reclaim and proceed.
//! - **`AIDA_DRAIN_FORCE=1`** → bypass the check entirely (the rare intentional
//!   concurrent case, or a known-dead holder whose pid was recycled).
//!
//! Release is RAII: [`DrainGuard`]'s `Drop` removes the file on a clean exit.
//! Drain handlers that terminate via `std::process::exit` skip `Drop`, but that
//! is harmless — their pid is dead the instant they exit, so the next launch
//! stale-reclaims. PID/start-time identity detects recycled PIDs. The shared
//! claim TTL (`AIDA_DRAIN_LOCK_STALE_SECS`, default 1800s) is separate.
//! trace:BUG-1683 | ai:codex
//!
//! # Granularity (out of scope)
//!
//! Per-scope parallel drains on non-overlapping batches are explicitly NOT
//! supported — the lock is global because that matches how drains are run
//! today. Revisit if real demand for concurrent non-overlapping drains appears.
//!
//! trace:BUG-538 | ai:claude

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::process_probe;

/// How often the background heartbeat thread refreshes the shared drain claim.
/// Comfortably under the TTL ([`DEFAULT_STALE_SECS`]) so a long drain phase
/// never lets the claim age out and get reclaimed by another clone.
/// trace:STORY-638 | ai:claude
const HEARTBEAT_INTERVAL_SECS: u64 = 300;

/// File name under `.aida/` holding the live drain's lock. Gitignored by the
/// deny-by-default `.aida/*` rule — pure per-clone runtime state.
const DRAIN_LOCK_FILE: &str = "drain.lock";

/// Env override: any non-empty / truthy value bypasses the concurrency check.
const FORCE_ENV: &str = "AIDA_DRAIN_FORCE";

/// Internal env override: a subprocess delegated by a live drain should observe
/// the parent's lock, not overwrite and release it. User-facing force remains
/// [`FORCE_ENV`]; this is only for child drives launched by AIDA itself.
const BORROW_ENV: &str = "AIDA_DRAIN_BORROW";

/// Env override: shared coordination claim TTL, not local live-holder eviction.
const STALE_SECS_ENV: &str = "AIDA_DRAIN_LOCK_STALE_SECS";

/// Default shared claim TTL; refreshed by the background heartbeat.
const DEFAULT_STALE_SECS: u64 = 1800;

/// Path of the drain lock under `project_root`.
pub(crate) fn drain_lock_path(project_root: &Path) -> PathBuf {
    project_root.join(".aida").join(DRAIN_LOCK_FILE)
}

// BUG-712: DrainGuard::drop removes the local lock (pid-checked), but an
// autonomous drive exits via std::process::exit (30+ sites), which skips Drop —
// leaving .aida/drain.lock on disk recording the now-dead drive pid. Register a
// libc atexit hook once, when a guard is acquired, so the lock is best-effort
// removed on ANY exit path (normal return OR process::exit). Idempotent with
// Drop: on a normal return Drop removes it first and the hook then no-ops (its
// pid-checked read finds nothing); on process::exit only the hook runs. The hook
// touches just the local file — the shared cross-clone claim (STORY-638) is
// covered by its own staleness, and the heartbeat thread dies with the process.
// trace:BUG-712 | ai:claude
static ATEXIT_LOCK_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
// BUG-688: `libc` is a cfg(unix)-only dependency, so the atexit hook (registered
// below via `libc::atexit`) and the state it drives are Unix-only. On Windows
// the `#[cfg(unix)]` gate makes these compile out, so the crate builds there.
// trace:BUG-688 | ai:claude
#[cfg(unix)]
static ATEXIT_REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

#[cfg(unix)]
extern "C" fn drain_lock_atexit() {
    if let Ok(slot) = ATEXIT_LOCK_PATH.lock() {
        if let Some(path) = slot.as_ref() {
            remove_lock_if_ours(path);
        }
    }
}

/// Best-effort remove the lock file ONLY if it still records our pid — the same
/// ownership guard `DrainGuard::drop` applies, so we never delete a lock a
/// different drive reclaimed under a recycled pid. trace:BUG-712 | ai:claude
// BUG-688: on non-Unix the sole non-test caller (`drain_lock_atexit`) is
// cfg(unix)-gated out, so a Windows release build sees this as unused; the
// tests still exercise it on every platform. trace:BUG-688 | ai:claude
#[cfg_attr(not(unix), allow(dead_code))]
fn remove_lock_if_ours(path: &Path) {
    remove_lock_if_pid(path, std::process::id());
}

/// Remove the lock at `path` ONLY if it records `pid`, revoking the child
/// grant it recorded first (TASK-1798): the lock is the grant's only record,
/// so removing it unrevoked would leave an orphaned child's grant live until
/// its parent expires. Every lock-removal path goes through here.
// trace:TASK-1952 | trace:TASK-1798 | ai:claude
fn remove_lock_if_pid(path: &Path, pid: u32) -> bool {
    match read_lock(path) {
        Some(lock) if lock.pid == pid => {
            revoke_reclaimed_child_grant(&lock);
            std::fs::remove_file(path).is_ok()
        }
        _ => false,
    }
}

/// Remove this project's local drain lock if it still records our pid, and
/// say whether it did. The SIGTERM handler's fallback when the guard slot was
/// already empty (a borrowed guard, or a lock written by an older path);
/// the same ownership rule as `DrainGuard::drop` and the atexit hook.
// trace:TASK-1518 | ai:claude
pub(crate) fn release_lock_if_ours(project_root: &Path) -> bool {
    release_lock_if_pid(project_root, std::process::id())
}

/// Remove this project's local drain lock if it still records `pid`, and say
/// whether it did. `aida drain stop --now` uses it once the signalled drain
/// has exited, so a lock a successor drain has since taken is never removed.
// trace:TASK-1518 | ai:claude
// trace:TASK-1952 | trace:TASK-1798 | ai:claude
pub(crate) fn release_lock_if_pid(project_root: &Path, pid: u32) -> bool {
    remove_lock_if_pid(&drain_lock_path(project_root), pid)
}

/// Arm the process-exit cleanup for the just-acquired drain lock (BUG-712).
fn register_atexit_cleanup(path: &Path) {
    if let Ok(mut slot) = ATEXIT_LOCK_PATH.lock() {
        *slot = Some(path.to_path_buf());
    }
    // BUG-688: the `libc::atexit` cleanup hook is Unix-only (`libc` is a
    // cfg(unix)-only dep). On Windows the RAII `DrainGuard::drop` still removes
    // the lock on a normal return, and the shared claim's staleness backstop
    // (STORY-638) covers a `process::exit` that skips Drop — so gating this out
    // for Windows loses only the best-effort process::exit cleanup, and keeps
    // the crate compiling cross-platform. trace:BUG-688 | ai:claude
    #[cfg(unix)]
    ATEXIT_REGISTERED.get_or_init(|| {
        // SAFETY: `drain_lock_atexit` is a no-arg extern "C" fn that only locks a
        // process-global Mutex and does best-effort fs — safe to run at exit.
        unsafe {
            libc::atexit(drain_lock_atexit);
        }
    });
}

/// On-disk lock record. Serialized as JSON via [`aida_core::write_atomic`] so a
/// concurrent reader never sees a torn file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DrainLock {
    /// PID of the drain process holding the lock.
    pub(crate) pid: u32,
    /// Kernel process start timestamp, paired with `pid` to
    /// reject recycled PIDs. Missing only on locks written by older binaries.
    // trace:TASK-1284 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pid_start_time: Option<String>,
    /// RFC3339 UTC timestamp of when the lock was taken.
    pub(crate) started_at_utc: String,
    /// The command that launched the drain (e.g. `burndown run --status approved`).
    pub(crate) command: String,
    /// Host the drain runs on — informational, for cross-machine shared clones.
    pub(crate) host: String,
    /// Stable identity for this drain wave, used by rebuild refusal messages.
    // trace:TASK-1285 | ai:codex
    #[serde(default)]
    pub(crate) wave_id: String,
    /// Embedded git SHA and filesystem identity of the binary that launched
    /// the wave. Older lock files remain readable through serde defaults.
    #[serde(default)]
    pub(crate) binary_sha: String,
    #[serde(default)]
    pub(crate) binary_mtime_secs: Option<u64>,
    #[serde(default)]
    pub(crate) binary_path: String,
    /// True when the wave launched on a dev binary that is not the default
    /// branch HEAD (warned, not refused), so an audit can tell a stale-pinned
    /// wave from a fresh one without reconstructing it from build times.
    // trace:STORY-1414 | ai:claude
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) launched_stale: bool,
    // BUG-759: the spec set the drain set out to work (the burndown-blessed
    // ready set). Read-side tooling (`aida drain status`) names it when the
    // launcher holds the lock but writes no per-phase drain-state file. Serde
    // default so a pre-existing lock written by an older binary still parses.
    // trace:BUG-759 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) specs: Vec<String>,
    /// TASK-1798: the grant of the headless `claude -p` child this burndown
    /// launcher is running, if any. The drain holds no session lease, so the
    /// grant lives on the lock: whoever reclaims the lock from a dead holder
    /// revokes it.
    // trace:TASK-1952 | trace:TASK-1798 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) child_grant_id: Option<String>,
}

/// Advisory mutex serialising every local drain-lock write: the grant stamp's
/// read-modify-write and a (possibly forced) acquisition's lock write both run
/// under it, so a takeover landing between the stamp's read and its write is
/// seen (and refused) instead of silently overwritten with our stale record.
/// `flock(2)`-style via fs2, like the session lease-write lock.
// trace:TASK-2272 | ai:claude (TASK-2316)
fn with_drain_lock_write_lock<T>(project_root: &Path, f: impl FnOnce() -> T) -> Result<T> {
    use fs2::FileExt;
    let lock_path = project_root.join(".aida").join(DRAIN_LOCK_WRITE_LOCK);
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| anyhow::anyhow!("opening {}: {e}", lock_path.display()))?;
    lock.lock_exclusive()
        .map_err(|e| anyhow::anyhow!("locking {}: {e}", lock_path.display()))?;
    let out = f();
    let _ = FileExt::unlock(&lock);
    Ok(out)
}

/// The drain-lock write mutex's file name under `.aida/`.
// trace:TASK-2272 | ai:claude (TASK-2316)
const DRAIN_LOCK_WRITE_LOCK: &str = ".drain-lock.write.lock";

/// TASK-1798: record (`Some`) or clear (`None`) the running burndown child's
/// grant on this process's own drain lock. Errors when the lock is missing,
/// unreadable or held by another process, so the caller refuses to launch an
/// unstamped child. The read-modify-write holds the drain-lock write mutex so
/// a concurrent takeover's write serialises with it (TASK-2316).
// trace:TASK-1952 | trace:TASK-1798 | ai:claude
pub(crate) fn stamp_drain_lock_child_grant(
    project_root: &Path,
    grant_id: Option<&str>,
) -> Result<()> {
    let path = drain_lock_path(project_root);
    // trace:TASK-2272 | ai:claude (TASK-2316)
    with_drain_lock_write_lock(project_root, || {
        let mut lock = read_lock(&path)
            .ok_or_else(|| anyhow::anyhow!("no readable drain lock at {}", path.display()))?;
        anyhow::ensure!(
            lock.pid == std::process::id(),
            "the drain lock at {} is held by pid {}, not this launcher",
            path.display(),
            lock.pid
        );
        lock.child_grant_id = grant_id.map(str::to_string);
        let json = serde_json::to_string_pretty(&lock)?;
        aida_core::write_atomic(&path, json)
            .map_err(|e| anyhow::anyhow!("could not write drain lock {}: {e}", path.display()))
    })?
}

/// TASK-1798: revoke the child grant a reclaimed (dead-holder) or removed
/// lock recorded.
// trace:TASK-1952 | trace:TASK-1798 | ai:claude
fn revoke_reclaimed_child_grant(stale: &DrainLock) {
    if let Some(id) = stale.child_grant_id.as_deref().filter(|id| !id.is_empty()) {
        crate::session::revoke_headless_child_grant(id);
    }
}

/// The pure decision: given the lock currently on disk (if any), should a new
/// drain ACQUIRE (write its own, possibly reclaiming a stale one) or be
/// REFUSED? Liveness is injected as a predicate so the three paths
/// (no-lock / live-refuse / stale-reclaim) are unit-testable without spawning
/// real processes — mirrors `triage_lease::live_leases_reaping`.
/// trace:BUG-538 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LockDecision {
    /// Write ours under the existing probe/force policy.
    Acquire,
    /// A live drain holds the lock — refuse, surfacing the holder.
    Refuse(DrainLock),
}

/// Decide ACQUIRE vs REFUSE. `force` short-circuits to ACQUIRE (the
/// `AIDA_DRAIN_FORCE=1` escape). An absent / unparseable on-disk lock is always
/// ACQUIRE. A present lock is reclaimable (→ ACQUIRE) when forced, when its pid
/// identity probe returns false; otherwise REFUSE regardless of launch age.
/// Existing boolean probe errors and corrupt-record behavior are unchanged.
// trace:BUG-1683 | ai:codex
pub(crate) fn decide_lock(
    existing: Option<DrainLock>,
    force: bool,
    is_alive: impl Fn(u32, Option<&str>) -> bool,
) -> LockDecision {
    if force {
        return LockDecision::Acquire;
    }
    let Some(lock) = existing else {
        return LockDecision::Acquire;
    };
    if !is_alive(lock.pid, lock.pid_start_time.as_deref()) {
        LockDecision::Acquire
    } else {
        LockDecision::Refuse(lock)
    }
}

/// Read + parse the on-disk lock, if present and well-formed. A missing file or
/// a parse error both yield `None` — a corrupt lock must never wedge a drain
/// (it is treated as "no lock", i.e. reclaimable).
fn read_lock(path: &Path) -> Option<DrainLock> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Read the local drain lock and return it only when its recorded PID is alive.
/// Like [`probe_lock`] and acquisition, this ignores launch age.
// trace:TASK-1194 | ai:codex
pub(crate) fn read_pid_live_lock(project_root: &Path) -> Option<DrainLock> {
    let lock = read_lock(&drain_lock_path(project_root))?;
    process_probe::process_identity_is_alive(lock.pid, lock.pid_start_time.as_deref())
        .then_some(lock)
}

/// Resolve the shared claim TTL from `AIDA_DRAIN_LOCK_STALE_SECS`, falling
/// back to [`DEFAULT_STALE_SECS`]. A non-numeric value falls back too.
fn stale_secs() -> u64 {
    std::env::var(STALE_SECS_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_STALE_SECS)
}

/// Is the `AIDA_DRAIN_FORCE` escape set to a truthy value?
fn force_requested() -> bool {
    std::env::var(FORCE_ENV)
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// Is this process an internal child drive borrowing its parent's drain lock?
pub(crate) fn borrow_requested() -> bool {
    std::env::var(BORROW_ENV)
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// Test-only isolation guard for every test that exercises the real
/// `acquire_drain_lock` path.
///
/// TASK-148: `acquire_drain_lock` reads `AIDA_DRAIN_BORROW` / `AIDA_DRAIN_FORCE`
/// from the PROCESS environment, and `borrow_guard_preserves_parent_lock_on_drop`
/// sets both process-wide. Under `--test-threads>1` that leaked into any sibling
/// mid-acquire — a refusal assertion would instead get a `borrowed: true` guard
/// (the flake was `lock_with_specs_is_probe_visible_for_the_guards_whole_lifetime`,
/// reproduced at ~50% on a 16-thread filtered run). Holding this guard clears both
/// keys AND takes the process-global env lock the setters use, so readers and
/// setters are mutually exclusive instead of racing. Prefer this over
/// `--test-threads=1`: it serialises only the env-sensitive tests.
// trace:TASK-148 | ai:claude
#[cfg(test)]
pub(crate) fn test_env_isolation() -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[
        (BORROW_ENV, None),
        (FORCE_ENV, None),
        (STALE_SECS_ENV, None),
    ])
}

/// Acquire the global drain lock for `project_root`, launched as `command`.
///
/// On success returns a [`DrainGuard`] that removes the lock on `Drop`. On a
/// live conflict returns an `Err` whose message names the holder and
/// the recovery paths (wait, remove the file, or `AIDA_DRAIN_FORCE=1`).
///
/// Both drain entry points (`aida burndown run` and `aida queue work
/// --auto-complete`) call this at the top so they are mutually exclusive
/// against each other — see the module docs. trace:BUG-538 | ai:claude
pub(crate) fn acquire_drain_lock(project_root: &Path, command: &str) -> Result<DrainGuard> {
    // trace:BUG-759 | ai:claude — thin wrapper; the specs-aware acquire is the
    // one implementation so the lock-lifetime rules can't fork.
    acquire_drain_lock_with_specs(project_root, command, &[])
}

/// Like [`acquire_drain_lock`], additionally recording the drain's spec set in
/// the lock so `aida drain status` can name what a launcher-held drain (which
/// writes no per-phase drain-state file) is working — pid, started, command
/// AND specs stay probe-visible for the launcher's entire wall-clock.
// trace:BUG-759 | ai:claude
pub(crate) fn acquire_drain_lock_with_specs(
    project_root: &Path,
    command: &str,
    specs: &[String],
) -> Result<DrainGuard> {
    let path = drain_lock_path(project_root);
    let existing = read_lock(&path);

    // BUG-748: internal delegate drives (notably `queue integrate` shelling out
    // to `queue work --auto-complete --from-pr`) run while a parent drain still
    // owns `.aida/drain.lock`. Before this borrow path, those children used
    // AIDA_DRAIN_FORCE=1, overwrote the parent lock with their own pid, and then
    // their atexit cleanup removed it. The parent batch kept running without a
    // live lock, tripping BUG-716's implementer invariant on the next member.
    // A borrowed guard neither writes nor releases the lock; if no live parent
    // lock exists, fall through to the normal acquire/refuse path.
    // trace:BUG-748 | ai:codex
    if borrow_requested() {
        if let LockStatus::Running(lock) =
            classify_lock(existing.clone(), process_probe::process_identity_is_alive)
        {
            return Ok(DrainGuard {
                path,
                pid: lock.pid,
                store_root: None,
                project_root: project_root.to_path_buf(),
                heartbeat: None,
                borrowed: true,
            });
        }
    }

    let forced = force_requested();

    // STORY-638: BEFORE the local lock, consult the SHARED drain claim on the
    // `aida-store` branch so a second CLONE is refused while one holds an active
    // drain (MU-505). The local lock only sees THIS clone's `.aida/drain.lock`.
    // Drain/solo are process-backed, so the shared claim's same-host pid liveness
    // is authoritative; the TTL folds in `AIDA_DRAIN_LOCK_STALE_SECS`. A live
    // cross-clone drain errors here (naming the holder) before we touch the local
    // lock; no remote / unreachable store WARNs and proceeds local-only — a drain
    // must never be brittle on the network. trace:STORY-638 | ai:claude
    let store_root = project_root.join(".aida-store");
    let store_claimed = {
        match crate::coordination::acquire_lock_claim(
            &store_root,
            crate::coordination::LockKind::Drain,
            project_root,
            command,
            stale_secs(),
            forced,
        ) {
            Ok(crate::coordination::LockAcquireOutcome::Acquired) => true,
            Ok(crate::coordination::LockAcquireOutcome::Reclaimed(reason)) => {
                eprintln!(
                    "  {} reclaiming a stale cross-clone drain claim ({reason})",
                    crate::glyphs::get(
                        crate::glyphs::Glyph::InfoAlt,
                        crate::find_project_root().ok().as_deref(),
                    )
                );
                true
            }
            Ok(crate::coordination::LockAcquireOutcome::Unavailable(reason)) => {
                eprintln!(
                    "  {} cross-clone coordination unavailable: {reason}, proceeding",
                    crate::glyphs::get(
                        crate::glyphs::Glyph::Warning,
                        crate::find_project_root().ok().as_deref(),
                    )
                );
                false
            }
            Err(e) => anyhow::bail!("{e:#}"),
        }
    };

    match decide_lock(
        existing.clone(),
        forced,
        process_probe::process_identity_is_alive,
    ) {
        LockDecision::Refuse(holder) => {
            anyhow::bail!(
                "a drain is already running (pid {}, started {}, cmd `{}`{}).\n  \
                 Drives are serialized per repo — to drive several specs at once, use \
                 the `aida burndown` fan-out (one orchestrator over worktree-isolated \
                 subagents) instead of a second drive.\n  \
                 Otherwise wait for it to finish, or — if you're certain it's dead — remove {} \
                 or set AIDA_DRAIN_FORCE=1 to override.",
                holder.pid,
                holder.started_at_utc,
                holder.command,
                if holder.host.is_empty() {
                    String::new()
                } else {
                    format!(", host {}", holder.host)
                },
                path.display(),
            );
        }
        LockDecision::Acquire => {
            // A reclaim (stale lock present) is worth a one-line note so a fast
            // re-run after a crash isn't silently surprising. Forced runs say so
            // too. trace:BUG-538 | ai:claude
            if forced && existing.is_some() {
                // trace:TASK-840 | ai:claude — route the warning marker through the registry.
                let warn = crate::glyphs::get(
                    crate::glyphs::Glyph::Warning,
                    crate::find_project_root().ok().as_deref(),
                );
                eprintln!(
                    "  {warn} AIDA_DRAIN_FORCE=1 — overriding the existing drain lock at {}",
                    path.display()
                );
            } else if let Some(stale) = &existing {
                eprintln!(
                    "  {} reclaiming a stale drain lock (pid {}, started {} — not running)",
                    crate::glyphs::get(
                        crate::glyphs::Glyph::InfoAlt,
                        crate::find_project_root().ok().as_deref(),
                    ),
                    stale.pid,
                    stale.started_at_utc
                );
            }
            // TASK-1798: a dead holder's child grant dies with its lock. A
            // forced takeover of a LIVE holder leaves its grant alone.
            // trace:TASK-1952 | trace:TASK-1798 | ai:claude
            if let Some(stale) = &existing {
                if !process_probe::process_identity_is_alive(
                    stale.pid,
                    stale.pid_start_time.as_deref(),
                ) {
                    revoke_reclaimed_child_grant(stale);
                }
            }

            // Best-effort parent-dir create — the `.aida/` dir normally already
            // exists, but a freshly-attached clone might be racing it.
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let binary_path = crate::resolve_aida_exe();
            let record = DrainLock {
                pid: std::process::id(),
                pid_start_time: process_probe::process_start_identity(std::process::id()),
                started_at_utc: Utc::now().to_rfc3339(),
                command: command.to_string(),
                host: hostname(),
                // trace:TASK-1285 | ai:codex
                wave_id: uuid::Uuid::new_v4().to_string(),
                binary_sha: env!("AIDA_BUILD_GIT_SHA").to_string(),
                binary_mtime_secs: std::fs::metadata(&binary_path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs()),
                binary_path: binary_path
                    .canonicalize()
                    .unwrap_or(binary_path)
                    .display()
                    .to_string(),
                // trace:STORY-1414 | ai:claude
                launched_stale: crate::freshness_gate::launched_stale(),
                // trace:BUG-759 | ai:claude
                specs: specs.to_vec(),
                child_grant_id: None,
            };
            let json = serde_json::to_string_pretty(&record).unwrap_or_else(|_| "{}".to_string());
            // A takeover's write shares the write mutex with the grant
            // stamp's read-modify-write, so neither overwrites the other
            // unseen. trace:TASK-2272 | ai:claude (TASK-2316)
            with_drain_lock_write_lock(project_root, || {
                aida_core::write_atomic(&path, json).map_err(|e| {
                    anyhow::anyhow!("could not write drain lock {}: {e}", path.display())
                })
            })??;
            // STORY-638: when we hold the shared claim, spawn a background
            // heartbeat thread that refreshes `heartbeat_at` periodically so a
            // long drain (a single phase can outlast the TTL) never looks stale
            // to another clone. The thread stops when the guard drops. Threading
            // the guard through `burndown::run`'s deep per-spec loop would be
            // invasive; a lifetime-scoped thread is the low-risk equivalent of
            // "refresh on the loop tick". trace:STORY-638 | ai:claude
            let (store_for_guard, heartbeat) = if store_claimed {
                let stop = Arc::new(AtomicBool::new(false));
                let stop_t = Arc::clone(&stop);
                let store_t = store_root.clone();
                let project_t = project_root.to_path_buf();
                let handle = std::thread::spawn(move || {
                    let step = std::time::Duration::from_secs(1);
                    let mut elapsed = 0u64;
                    while !stop_t.load(Ordering::Relaxed) {
                        std::thread::sleep(step);
                        elapsed += 1;
                        if elapsed >= HEARTBEAT_INTERVAL_SECS {
                            elapsed = 0;
                            crate::coordination::heartbeat_lock_claim(
                                &store_t,
                                crate::coordination::LockKind::Drain,
                                &project_t,
                            );
                        }
                    }
                });
                (Some(store_root), Some(Heartbeat { stop, handle }))
            } else {
                (None, None)
            };
            // BUG-712: arm the process-exit cleanup before `path` is moved into
            // the guard, so the lock is removed even when the drive process::exits.
            register_atexit_cleanup(&path);
            Ok(DrainGuard {
                path,
                pid: record.pid,
                store_root: store_for_guard,
                project_root: project_root.to_path_buf(),
                heartbeat,
                borrowed: false,
            })
        }
    }
}

/// Best-effort host name for the lock record (informational only).
fn hostname() -> String {
    sysinfo::System::host_name().unwrap_or_default()
}

/// Liveness-corroborated read of the drain lock for read-side tooling
/// (`aida burndown status`, TASK-806). Mirrors [`crate::drain_state::probe`]:
/// the on-disk lock is classified against a PID-liveness probe so callers can
/// tell a live drain from a crashed one without re-implementing the read.
/// trace:TASK-806 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LockStatus {
    /// No lock file — no drain is (or recently was) running.
    None,
    /// The lock is present and its `pid` is alive — a drain is running.
    Running(DrainLock),
    /// The lock is present but its `pid` is dead — a drain crashed or exited
    /// without releasing it. The next `burndown run` / `queue work
    /// --auto-complete` stale-reclaims it.
    Stale(DrainLock),
}

/// Read `.aida/drain.lock` and corroborate the recorded `pid` against a
/// liveness probe. A missing or corrupt lock is [`LockStatus::None`] — the same
/// fail-safe `read_lock` applies on the acquire path. trace:TASK-806 | ai:claude
pub(crate) fn probe_lock(project_root: &Path) -> LockStatus {
    classify_lock(
        read_lock(&drain_lock_path(project_root)),
        process_probe::process_identity_is_alive,
    )
}

/// Pure classifier: split from [`probe_lock`] so the three paths
/// (none / running / stale) are unit-testable without a real lock or pid.
/// trace:TASK-806 | ai:claude
fn classify_lock(
    existing: Option<DrainLock>,
    is_alive: impl Fn(u32, Option<&str>) -> bool,
) -> LockStatus {
    match existing {
        None => LockStatus::None,
        Some(lock) => {
            if is_alive(lock.pid, lock.pid_start_time.as_deref()) {
                LockStatus::Running(lock)
            } else {
                LockStatus::Stale(lock)
            }
        }
    }
}

/// BUG-716 invariant: an orchestrated implementer must run under a LIVE drain
/// lock. The `aida pr ship` self-merge gate keys on `probe_lock == Running` to
/// tell a drive from a plain session; if a drive ever spawned an implementer
/// WITHOUT the lock, that gate would silently stop firing and the reviewer
/// bypass (BUG-716) would reopen. A `Running` lock satisfies the invariant;
/// `None` / `Stale` (a crashed drive's leftover, BUG-712) do not. Pure so the
/// invariant is unit-testable, and asserted at the single orchestrated
/// implementer chokepoint (`RealPhaseDriver::run_implementer`) so a future
/// spawn path that drops the lock trips loudly in dev/CI instead of at a user.
// trace:BUG-716 | ai:claude
pub(crate) fn drive_lock_invariant_holds(status: &LockStatus) -> bool {
    matches!(status, LockStatus::Running(_))
}

/// RAII handle: while held, this process owns the global drain lock. `Drop`
/// removes the lock file — but ONLY if it still records THIS process's pid, so
/// a guard that outlives a stale-reclaim by a successor never deletes the
/// successor's live lock. trace:BUG-538 | ai:claude
/// Background heartbeat thread handle for the shared drain claim (STORY-638).
/// Its `stop` flag is flipped on guard drop so the thread exits promptly.
#[derive(Debug)]
struct Heartbeat {
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

#[derive(Debug)]
pub(crate) struct DrainGuard {
    path: PathBuf,
    pid: u32,
    /// Set when we hold the SHARED cross-clone drain claim on the store (STORY-638).
    /// `None` when cross-clone coordination was unavailable (local-only). The
    /// project root is kept separately so a moved cwd doesn't break release.
    /// trace:STORY-638 | ai:claude
    store_root: Option<PathBuf>,
    project_root: PathBuf,
    /// Background thread refreshing the shared claim's heartbeat. `None` when
    /// local-only. trace:STORY-638 | ai:claude
    heartbeat: Option<Heartbeat>,
    /// BUG-748: internal child drives can borrow a parent drain lock. Borrowed
    /// guards are read-only handles and must never release local/shared state.
    borrowed: bool,
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        if self.borrowed {
            return;
        }
        // Stop the heartbeat thread before releasing, so it can't re-write the
        // claim after we delete it. trace:STORY-638 | ai:claude
        if let Some(hb) = self.heartbeat.take() {
            hb.stop.store(true, Ordering::Relaxed);
            let _ = hb.handle.join();
        }
        // Release the shared cross-clone claim (best-effort; staleness covers a
        // crash). trace:STORY-638 | ai:claude
        if let Some(store_root) = &self.store_root {
            crate::coordination::release_lock_claim(
                store_root,
                crate::coordination::LockKind::Drain,
                &self.project_root,
            );
        }
        // Only remove the local file if it's still ours. A different drain may
        // have reclaimed it (e.g. our pid was wrongly judged stale); deleting its
        // lock would reopen the double-drive hole.
        // trace:TASK-1952 | trace:TASK-1798 | ai:claude
        remove_lock_if_pid(&self.path, self.pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(pid: u32, started_at_utc: &str) -> DrainLock {
        DrainLock {
            pid,
            pid_start_time: Some("1970-01-01T00:01:40+00:00".to_string()),
            started_at_utc: started_at_utc.to_string(),
            command: "queue work --auto-complete".to_string(),
            host: "testhost".to_string(),
            wave_id: String::new(),
            binary_sha: String::new(),
            binary_mtime_secs: None,
            binary_path: String::new(),
            launched_stale: false,
            specs: Vec::new(),
            child_grant_id: None,
        }
    }

    #[test]
    fn atexit_removes_our_lock_but_preserves_a_foreign_one() {
        // BUG-712: the process-exit hook must clean up OUR leftover lock, but
        // never delete a lock a different (live) drive holds — the same pid guard
        // Drop applies. This is the safety property the atexit path relies on.
        let tmp = tempfile::tempdir().unwrap();
        // Ours (current pid) → removed.
        let mine = tmp.path().join("mine.lock");
        std::fs::write(
            &mine,
            serde_json::to_string(&lock(std::process::id(), "2026-01-01T00:00:00Z")).unwrap(),
        )
        .unwrap();
        remove_lock_if_ours(&mine);
        assert!(!mine.exists(), "our own lock should be removed on exit");
        // Foreign (different pid) → preserved.
        let theirs = tmp.path().join("theirs.lock");
        std::fs::write(
            &theirs,
            serde_json::to_string(&lock(
                std::process::id().wrapping_add(1),
                "2026-01-01T00:00:00Z",
            ))
            .unwrap(),
        )
        .unwrap();
        remove_lock_if_ours(&theirs);
        assert!(
            theirs.exists(),
            "a foreign drive's lock must NOT be removed"
        );
    }

    #[test]
    fn drive_lock_invariant_holds_only_for_a_running_lock() {
        // BUG-716: the pr-ship self-merge gate depends on a LIVE (Running) drain
        // lock being present whenever an orchestrated implementer runs. Only
        // Running satisfies the invariant — a missing lock (plain session) and a
        // Stale lock (crashed drive's leftover, BUG-712) must NOT, or the gate
        // would falsely believe it is outside a drive and allow the self-merge.
        assert!(drive_lock_invariant_holds(&LockStatus::Running(lock(
            1234,
            "2026-06-14T12:00:00Z"
        ))));
        assert!(!drive_lock_invariant_holds(&LockStatus::None));
        assert!(!drive_lock_invariant_holds(&LockStatus::Stale(lock(
            1234,
            "2026-06-14T12:00:00Z"
        ))));
    }

    #[test]
    fn no_existing_lock_acquires() {
        let d = decide_lock(None, false, |_, _| true);
        assert_eq!(d, LockDecision::Acquire);
    }

    #[test]
    fn live_fresh_lock_refuses() {
        // started 60s ago, pid alive → refuse.
        let l = lock(4242, "2026-06-14T11:59:00Z");
        let d = decide_lock(Some(l.clone()), false, |_, _| true);
        assert_eq!(d, LockDecision::Refuse(l));
    }

    #[test]
    fn dead_pid_lock_reclaims() {
        // pid dead → reclaim even though it's fresh.
        let l = lock(4242, "2026-06-14T11:59:30Z");
        let d = decide_lock(Some(l.clone()), false, |pid, start| {
            assert_eq!(pid, l.pid);
            assert_eq!(start, l.pid_start_time.as_deref());
            false
        });
        assert_eq!(d, LockDecision::Acquire);
    }

    // trace:BUG-1683 | ai:codex
    #[test]
    fn live_two_hour_identity_lock_refuses() {
        let l = lock(4242, "2026-06-14T10:00:00Z");
        let d = decide_lock(Some(l.clone()), false, |pid, start| {
            assert_eq!(pid, 4242);
            assert_eq!(start, l.pid_start_time.as_deref());
            true
        });
        assert_eq!(d, LockDecision::Refuse(l));
    }

    #[test]
    fn recycled_pid_lock_reclaims_even_when_fresh() {
        let l = lock(4242, &Utc::now().to_rfc3339());
        assert_eq!(
            decide_lock(Some(l.clone()), false, |pid, start| {
                assert_eq!(pid, l.pid);
                assert_eq!(start, l.pid_start_time.as_deref());
                false
            }),
            LockDecision::Acquire
        );
    }

    #[test]
    fn force_overrides_a_live_fresh_lock() {
        let l = lock(4242, "2026-06-14T11:59:00Z");
        let d = decide_lock(Some(l), true, |_, _| true);
        assert_eq!(d, LockDecision::Acquire);
    }

    #[test]
    fn unparseable_timestamp_falls_back_to_pid_liveness() {
        // age unknown → only pid liveness decides. Alive → refuse.
        let l = lock(4242, "not-a-timestamp");
        let alive = decide_lock(Some(l.clone()), false, |_, _| true);
        assert_eq!(alive, LockDecision::Refuse(l));
        // Dead → reclaim.
        let l2 = lock(4242, "not-a-timestamp");
        let dead = decide_lock(Some(l2), false, |_, _| false);
        assert_eq!(dead, LockDecision::Acquire);
    }

    // trace:BUG-1683 | ai:codex
    #[test]
    fn live_lock_refuses_with_zero_stale_override() {
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            (BORROW_ENV, None),
            (FORCE_ENV, None),
            (STALE_SECS_ENV, Some("0")),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = drain_lock_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for started in [
            (Utc::now() - chrono::Duration::hours(2)).to_rfc3339(),
            "invalid".into(),
            "2999-01-01T00:00:00Z".into(),
        ] {
            for identity in [
                process_probe::process_start_identity(std::process::id()),
                None,
            ] {
                let mut holder = lock(std::process::id(), &started);
                holder.pid_start_time = identity;
                let bytes = serde_json::to_vec(&holder).unwrap();
                std::fs::write(&path, &bytes).unwrap();
                assert!(acquire_drain_lock(dir.path(), "contender")
                    .unwrap_err()
                    .to_string()
                    .contains("a drain is already running"));
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
        }
    }

    // ── acquire_drain_lock / DrainGuard round-trip (real fs + real pid) ──

    #[test]
    fn acquire_writes_lock_and_guard_drop_removes_it() {
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = drain_lock_path(root);
        {
            let _guard = acquire_drain_lock(root, "burndown run (test)").unwrap();
            assert!(path.exists(), "lock file should exist while held");
            let on_disk = read_lock(&path).expect("a parseable lock");
            assert_eq!(on_disk.pid, std::process::id());
            assert_eq!(on_disk.command, "burndown run (test)");
            // trace:TASK-1285 | ai:codex
            assert!(!on_disk.wave_id.is_empty());
            assert!(!on_disk.binary_sha.is_empty());
            assert!(on_disk.binary_mtime_secs.is_some());
            assert!(!on_disk.binary_path.is_empty());
        }
        // Guard dropped → file removed (it still recorded our pid).
        assert!(
            !path.exists(),
            "lock file should be gone after the guard drops"
        );
    }

    #[test]
    fn second_acquire_refuses_while_our_live_pid_holds_it() {
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _held = acquire_drain_lock(root, "first drain").unwrap();
        // A second acquire sees a fresh lock recording THIS (alive) pid → refuse.
        let err = acquire_drain_lock(root, "second drain")
            .expect_err("a live lock must refuse the second drain");
        let msg = err.to_string();
        assert!(msg.contains("a drain is already running"), "msg was: {msg}");
        assert!(
            msg.contains("AIDA_DRAIN_FORCE"),
            "msg should name the override: {msg}"
        );
    }

    #[test]
    fn acquire_reclaims_a_dead_pid_lock() {
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = drain_lock_path(root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A lock recording a pid that is not alive, written "just now".
        let dead = DrainLock {
            pid: 999_999_999,
            pid_start_time: Some("1970-01-01T00:00:01+00:00".to_string()),
            started_at_utc: Utc::now().to_rfc3339(),
            command: "crashed drain".to_string(),
            host: "ghost".to_string(),
            wave_id: String::new(),
            binary_sha: String::new(),
            binary_mtime_secs: None,
            binary_path: String::new(),
            launched_stale: false,
            specs: Vec::new(),
            child_grant_id: None,
        };
        std::fs::write(&path, serde_json::to_string(&dead).unwrap()).unwrap();
        // Reclaim succeeds and rewrites the file with OUR pid.
        let _guard = acquire_drain_lock(root, "fresh drain").unwrap();
        assert_eq!(read_lock(&path).unwrap().pid, std::process::id());
    }

    // trace:BUG-1683 | ai:codex
    #[test]
    fn acquire_reclaims_a_live_pid_with_confirmed_identity_mismatch() {
        let _env = test_env_isolation();
        let Some(actual) = process_probe::process_start_identity(std::process::id()) else {
            return; // Platform cannot expose start identity; liveness unit tests cover the contract.
        };
        let dir = tempfile::tempdir().unwrap();
        let path = drain_lock_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut recycled = lock(std::process::id(), &Utc::now().to_rfc3339());
        assert_ne!(recycled.pid_start_time.as_deref(), Some(actual.as_str()));
        recycled.command = "recycled holder".into();
        std::fs::write(&path, serde_json::to_vec(&recycled).unwrap()).unwrap();
        let _guard = acquire_drain_lock(dir.path(), "replacement").unwrap();
        let replacement = read_lock(&path).unwrap();
        assert_eq!(replacement.command, "replacement");
        assert_eq!(replacement.pid_start_time, Some(actual));
    }

    /// TASK-1798: the burndown child grant is recorded on this launcher's own
    /// lock (never on another holder's), and reclaiming a dead holder's lock
    /// revokes the grant it recorded.
    // trace:TASK-1952 | trace:TASK-1798 | ai:claude
    #[test]
    fn task_1798_reclaiming_a_dead_lock_revokes_its_child_grant() {
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = drain_lock_path(root);
        let subject = "task-1798-drain-user";
        let grant = crate::gate::seat_authority::test_support::mint_grant_for(
            root,
            subject,
            "implementer",
            &[],
        );
        let valid = |g: &str| {
            matches!(
                crate::gate::seat_authority::grant_check_for(root, g, subject),
                crate::gate::seat_authority::GrantCheck::Valid(_)
            )
        };

        let guard = acquire_drain_lock(root, "ours").unwrap();
        stamp_drain_lock_child_grant(root, Some(&grant)).unwrap();
        assert_eq!(
            read_lock(&path).unwrap().child_grant_id.as_deref(),
            Some(grant.as_str())
        );
        stamp_drain_lock_child_grant(root, None).unwrap();
        assert_eq!(read_lock(&path).unwrap().child_grant_id, None);
        drop(guard);
        assert!(
            stamp_drain_lock_child_grant(root, Some(&grant)).is_err(),
            "no lock: nothing to stamp, so the launch refuses"
        );

        // A dead holder that recorded a live child grant.
        let mut dead = lock(u32::MAX - 7, &Utc::now().to_rfc3339());
        dead.pid_start_time = Some("1970-01-01T00:00:01+00:00".to_string());
        dead.child_grant_id = Some(grant.clone());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(&dead).unwrap()).unwrap();
        assert!(
            stamp_drain_lock_child_grant(root, Some(&grant)).is_err(),
            "another holder's lock is never stamped"
        );
        assert!(valid(&grant));
        let _reclaimed = acquire_drain_lock(root, "successor").unwrap();
        assert!(
            !valid(&grant),
            "the reclaim revoked the dead holder's child grant"
        );
        assert_eq!(read_lock(&path).unwrap().child_grant_id, None);
    }

    /// TASK-1798: every path that removes our own lock (guard drop, the
    /// atexit hook, the SIGTERM fallback) revokes the child grant it recorded
    /// first, so removal never erases the grant's only record unrevoked.
    // trace:TASK-1952 | trace:TASK-1798 | ai:claude
    #[test]
    fn task_1798_removing_our_lock_revokes_its_child_grant() {
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = drain_lock_path(root);
        let subject = "task-1798-drain-remove";
        let valid = |g: &str| {
            matches!(
                crate::gate::seat_authority::grant_check_for(root, g, subject),
                crate::gate::seat_authority::GrantCheck::Valid(_)
            )
        };
        let mint = || {
            crate::gate::seat_authority::test_support::mint_grant_for(
                root,
                subject,
                "implementer",
                &[],
            )
        };

        // DrainGuard::drop.
        let grant = mint();
        let guard = acquire_drain_lock(root, "ours").unwrap();
        stamp_drain_lock_child_grant(root, Some(&grant)).unwrap();
        drop(guard);
        assert!(!path.exists());
        assert!(!valid(&grant), "the guard drop revoked the recorded grant");

        // The atexit hook's removal.
        let grant = mint();
        let guard = acquire_drain_lock(root, "ours").unwrap();
        stamp_drain_lock_child_grant(root, Some(&grant)).unwrap();
        remove_lock_if_ours(&path);
        assert!(!path.exists());
        assert!(
            !valid(&grant),
            "the atexit removal revoked the recorded grant"
        );
        drop(guard);

        // The SIGTERM fallback (`release_lock_if_ours`).
        let grant = mint();
        let guard = acquire_drain_lock(root, "ours").unwrap();
        stamp_drain_lock_child_grant(root, Some(&grant)).unwrap();
        assert!(release_lock_if_ours(root));
        assert!(
            !valid(&grant),
            "the SIGTERM release revoked the recorded grant"
        );
        drop(guard);

        // Another holder's lock: neither removed nor revoked.
        let grant = mint();
        let mut other = lock(
            std::process::id().wrapping_add(4242),
            &Utc::now().to_rfc3339(),
        );
        other.child_grant_id = Some(grant.clone());
        std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();
        remove_lock_if_ours(&path);
        assert!(!release_lock_if_ours(root));
        assert!(path.exists());
        assert!(valid(&grant), "another holder's grant is never revoked");
    }

    /// TASK-2316: the grant stamp's read-modify-write holds the drain-lock
    /// write mutex (shared with acquisition's lock write), so a concurrent
    /// takeover mid-write and the stamp serialise instead of interleaving.
    // trace:TASK-2272 | ai:claude (TASK-2316)
    #[test]
    fn task_2316_stamp_blocks_on_the_drain_lock_write_mutex() {
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _guard = acquire_drain_lock(root, "ours").unwrap();

        // Hold the write mutex, standing in for a takeover between the
        // stamp's read and its write.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let holder_root = root.to_path_buf();
        let holder = std::thread::spawn(move || {
            with_drain_lock_write_lock(&holder_root, || {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        });
        held_rx.recv().unwrap();

        let stamp_root = root.to_path_buf();
        let stamper = std::thread::spawn(move || {
            stamp_drain_lock_child_grant(&stamp_root, Some("task-2316-grant")).unwrap();
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !stamper.is_finished(),
            "the stamp must wait for the write mutex, not interleave"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        stamper.join().unwrap();
        assert_eq!(
            read_lock(&drain_lock_path(root))
                .unwrap()
                .child_grant_id
                .as_deref(),
            Some("task-2316-grant")
        );
    }

    #[test]
    fn guard_drop_leaves_a_successor_lock_intact() {
        // If our guard's file was reclaimed by another drain (different pid),
        // Drop must NOT delete the successor's live lock.
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = drain_lock_path(root);
        let guard = acquire_drain_lock(root, "ours").unwrap();
        // Simulate a successor stomping the file with a different pid.
        let successor = DrainLock {
            pid: std::process::id().wrapping_add(1),
            pid_start_time: Some("1970-01-01T00:00:01+00:00".to_string()),
            started_at_utc: Utc::now().to_rfc3339(),
            command: "successor".to_string(),
            host: "h".to_string(),
            wave_id: String::new(),
            binary_sha: String::new(),
            binary_mtime_secs: None,
            binary_path: String::new(),
            launched_stale: false,
            specs: Vec::new(),
            child_grant_id: None,
        };
        std::fs::write(&path, serde_json::to_string(&successor).unwrap()).unwrap();
        drop(guard);
        // The successor's lock survives our Drop.
        let on_disk = read_lock(&path).expect("successor lock should remain");
        assert_eq!(on_disk.command, "successor");
    }

    #[test]
    fn old_live_parent_borrow_preserves_lock_on_drop() {
        // BUG-748: a nested internal drive must be able to run under a parent
        // drain without overwriting the parent's lock or releasing it when the
        // child exits. This is the batch/integrator failure mode that left the
        // next orchestrated implementer without a live lock.
        let _env = crate::test_env::EnvVarsGuard::set(&[
            (BORROW_ENV, "1"),
            (FORCE_ENV, "1"),
            (STALE_SECS_ENV, "0"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = drain_lock_path(root);
        let parent = acquire_drain_lock(root, "parent batch drain").unwrap();
        // trace:BUG-1683 | ai:codex
        let mut parent_lock = read_lock(&path).expect("parent lock exists");
        parent_lock.started_at_utc = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        let bytes = serde_json::to_vec(&parent_lock).unwrap();
        std::fs::write(&path, &bytes).unwrap();

        let borrowed = acquire_drain_lock(root, "internal child drive").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            read_lock(&path).expect("borrowed child must not rewrite lock"),
            parent_lock
        );
        drop(borrowed);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            read_lock(&path).expect("borrowed child must not release lock"),
            parent_lock
        );

        drop(parent);
        assert!(
            !path.exists(),
            "owning parent guard still releases the lock"
        );
    }

    #[test]
    fn borrow_without_live_parent_falls_back_to_normal_acquire() {
        // A leaked AIDA_DRAIN_BORROW must not bypass the lock if there is no
        // live parent to borrow; the command becomes the owner as usual.
        // TASK-148: also CLEAR the force escape — a leaked `AIDA_DRAIN_FORCE`
        // would reach the same "owns the lock" outcome for the wrong reason.
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            (BORROW_ENV, Some("1")),
            (FORCE_ENV, None),
            (STALE_SECS_ENV, None),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = drain_lock_path(root);
        let guard = acquire_drain_lock(root, "standalone drain").unwrap();
        let on_disk = read_lock(&path).expect("standalone borrow fallback owns lock");
        assert_eq!(on_disk.command, "standalone drain");
        drop(guard);
        assert!(!path.exists(), "fallback owner releases normally");
    }

    // ── probe_lock / classify_lock (read-side, TASK-806) ──

    #[test]
    fn classify_lock_none_when_no_file() {
        assert_eq!(classify_lock(None, |_, _| true), LockStatus::None);
    }

    #[test]
    fn classify_lock_running_when_pid_alive() {
        let l = lock(4242, "2026-06-14T11:59:00Z");
        assert_eq!(
            classify_lock(Some(l.clone()), |_, _| true),
            LockStatus::Running(l)
        );
    }

    #[test]
    fn classify_lock_stale_when_pid_dead() {
        let l = lock(4242, "2026-06-14T11:59:00Z");
        assert_eq!(
            classify_lock(Some(l.clone()), |_, _| false),
            LockStatus::Stale(l)
        );
    }

    #[test]
    fn classify_lock_stale_when_pid_was_recycled() {
        let l = lock(4242, "2026-06-14T11:59:00Z");
        assert_eq!(
            classify_lock(Some(l.clone()), |pid, start| {
                pid == 4242 && start == Some("different-start")
            }),
            LockStatus::Stale(l)
        );
    }

    #[test]
    fn probe_lock_reads_a_just_written_lock() {
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A live lock recording OUR pid round-trips through probe_lock as Running.
        let _guard = acquire_drain_lock(root, "burndown run --status approved").unwrap();
        match probe_lock(root) {
            LockStatus::Running(l) => {
                assert_eq!(l.pid, std::process::id());
                assert_eq!(l.command, "burndown run --status approved");
            }
            other => panic!("expected Running, got {other:?}"),
        }
    }

    #[test]
    fn probe_lock_none_on_empty_root() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(probe_lock(dir.path()), LockStatus::None);
    }

    // ── BUG-759: lock lifetime == launcher lifetime, probe-visible spec set ──

    // Regression (BUG-759): the launcher-held lock must be probe-visible as a
    // live drain — pid, started, command, spec set — for the ENTIRE time the
    // guard is held, and gone the moment it drops. This is the read-side
    // contract `aida drain status` relies on to never print "No drain in
    // progress" while a `burndown run` launcher is alive.
    #[test]
    fn lock_with_specs_is_probe_visible_for_the_guards_whole_lifetime() {
        // trace:TASK-148 | ai:claude — the second-acquire refusal below reads the
        // borrow/force env, which a sibling test sets process-wide; without this
        // guard the two race and the refusal assertion flakes.
        let _env = test_env_isolation();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let specs = vec!["BUG-101".to_string(), "TASK-202".to_string()];
        {
            let _guard =
                acquire_drain_lock_with_specs(root, "burndown run (status=approved)", &specs)
                    .unwrap();
            match probe_lock(root) {
                LockStatus::Running(l) => {
                    assert_eq!(l.pid, std::process::id());
                    assert_eq!(l.command, "burndown run (status=approved)");
                    assert_eq!(l.specs, specs, "the blessed spec set must be probe-visible");
                }
                other => panic!("expected Running while the guard is held, got {other:?}"),
            }
            // A second drain launched during the window is refused (the lock is
            // coextensive with the launcher, so this holds for its whole run).
            let err = acquire_drain_lock(root, "second burndown run")
                .expect_err("a live launcher-held lock must refuse a second drain");
            assert!(err.to_string().contains("a drain is already running"));
        }
        // Guard dropped (launcher exited) → the lock is gone, probe reads None.
        assert_eq!(probe_lock(root), LockStatus::None);
    }

    // BUG-759: a lock written by an older binary (no `specs` field) still
    // parses — the field defaults to empty so a mid-upgrade drain stays
    // observable and reclaimable.
    #[test]
    fn pre_specs_lock_json_parses_with_empty_spec_set() {
        let body = r#"{
          "pid": 4242,
          "started_at_utc": "2026-06-14T11:59:00Z",
          "command": "burndown run (status=approved)",
          "host": "h"
        }"#;
        let parsed: DrainLock = serde_json::from_str(body).unwrap();
        assert!(parsed.specs.is_empty());
        assert_eq!(parsed.pid, 4242);
    }
}
