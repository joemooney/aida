// trace:TASK-3429 | ai:codex
//! Session-bound role grants. `AIDA_SESSION_ROLE` is retained for display and
//! routing only; authorization comes from a validated local grant record.
// trace:STORY-1473 | ai:codex
// mandate-gate

use aida_core::store_locate::{MissedStore, StoreMiss, StoreOverride};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;
use uuid::Uuid;

pub(crate) const GRANT_ENV: &str = "AIDA_SESSION_GRANT";
/// A grant-file handle a launcher may carry. Named here, beside
/// [`GRANT_ENV`], so the grant env names live in this module alone; the
/// standalone implementer's child scrub reads it.
// trace:STORY-1662 | ai:claude
pub(crate) const GRANT_FILE_ENV: &str = "AIDA_SESSION_GRANT_FILE";
const GRANT_DIR: &str = "session-grants";
/// The largest archived record; a larger one is `Malformed`. At most 64 KiB
/// and one byte are read, the one byte to see that a file is larger.
// trace:STORY-4458 | ai:claude
const MAX_ARCHIVED_RECORD: u64 = 64 * 1024;
const MAX_GRANT_AGE: Duration = Duration::hours(24);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SeatGrant {
    pub id: String,
    /// Person whose roster ceiling authorized this grant.
    pub principal: String,
    /// Queue/process identity bound to this particular session.
    pub subject: String,
    pub session_id: String,
    pub seat: String,
    pub tty_issued_at: DateTime<Utc>,
    pub delegable_seats: Vec<String>,
    pub parent_grant_id: Option<String>,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// BUG-1934: the processes this grant is bound to, as strict
    /// `proc:`/`sid:` `<pid>@<start>` tokens. Only a presenter that runs under
    /// one of them (an ancestor, itself, or its POSIX session leader) may use
    /// the grant. Empty on a record minted before binding, which is refused.
    /// (`session_id` above is the old, never-checked binding; kept so older
    /// records still parse.) SKETCH v2: a `key:<sha256>` token binds the
    /// grant to whoever possesses its secret in a session keyring
    /// ([`crate::grant_keyring`]), which survives a sandbox's PID namespace.
    // trace:BUG-1934 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binding: Vec<String>,
    /// How a direct grant was issued when it was not `aida role enter`:
    /// [`INLINE_ORIGIN`] marks the one-time parent `aida agent new` mints at
    /// a human terminal. This record is the audit trail, as for role enter.
    // trace:STORY-2215 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// STORY-2254: the SHA-256 of the one-use detached launch capability the
    /// gate minted with this child grant ([`issue_detached_launch_child`]).
    /// Cleared, under the record lock, by the one acceptance that binds the
    /// grant to its worker ([`accept_detached_launch_child`]); a record
    /// without it can never be accepted. The capability itself is never
    /// written anywhere: only its digest.
    // trace:STORY-2254 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_capability: Option<String>,
    /// TASK-3820: the deadline a launcher capped this child grant to
    /// ([`cap_launch_child_expiry`], BUG-2486: the lane's credential TTL).
    /// Written in the same locked update as the shortened expiry, so a
    /// mandate renewal can tell a deliberate cap from an extension it missed
    /// on an earlier, partly failed run: it never extends a capped grant.
    // trace:TASK-3820 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_expiry_cap: Option<DateTime<Utc>>,
    /// TASK-3820: positive provenance for [`Self::launch_expiry_cap`]. Set
    /// when the record is minted by a binary whose launcher always records
    /// its credential deadline, so a delegated child without a recorded cap
    /// is known to be uncapped. A record from an earlier binary (or one an
    /// earlier binary rewrote, dropping this member) lacks it: its launcher
    /// may have shortened its expiry without recording why, so a mandate
    /// renewal refuses to extend it rather than infer it was never capped.
    // trace:TASK-3820 | ai:claude
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub launch_cap_recorded: bool,
}

/// Why a mandate renewal cannot extend grant `g`: a delegated child whose
/// record predates recorded launcher deadlines ([`SeatGrant::launch_cap_recorded`])
/// may carry a launcher cap nothing recorded, so it is never extended.
// trace:TASK-3820 | ai:claude
fn unrecorded_launch_cap(g: &SeatGrant) -> Option<String> {
    (g.parent_grant_id.is_some() && !g.launch_cap_recorded).then(|| {
        "it was delegated before launcher deadlines were recorded, so a launcher may have capped it; relaunch it to renew".to_string()
    })
}

/// The [`SeatGrant::origin`] of a parent grant `aida agent new` mints inline.
// trace:STORY-2215 | ai:claude
pub(crate) const INLINE_ORIGIN: &str = "agent-new-inline";
/// The inline parent's default lifetime ceiling; [`inline_parent_max`] is
/// the effective one (`[seat] inline_grant_max_hours`, the seat max).
// trace:STORY-2215 | ai:claude
pub(crate) const INLINE_PARENT_MAX: Duration = Duration::hours(8);

pub(crate) fn grant_dir() -> Result<PathBuf> {
    // BUG-1642 discipline: never resolve the home directly — `crate::gate::kernel_deps::aida_home_dir`
    // honours `$AIDA_HOME` / `$HOME` overrides and is fenced to the hermetic
    // temp home under `cfg(test)`. trace:STORY-1473 | ai:claude
    let home = crate::gate::kernel_deps::aida_home_dir()
        .context("cannot locate the user's home directory")?;
    Ok(home.join(".aida").join(GRANT_DIR))
}

/// `session-grants-archive/`, beside the live grant store: where old records
/// are put away.
// trace:STORY-4458 | ai:claude
pub(crate) fn grant_archive_dir() -> Result<PathBuf> {
    Ok(grant_dir()?.with_file_name("session-grants-archive"))
}

fn grant_path(id: &str) -> Result<PathBuf> {
    if Uuid::parse_str(id).is_err() {
        bail!("invalid session grant handle");
    }
    Ok(grant_dir()?.join(format!("{id}.json")))
}

pub(crate) fn read_grant(id: &str) -> Result<SeatGrant> {
    let path = grant_path(id)?;
    let bytes = std::fs::read(&path).context("session grant is missing or unreadable")?;
    parse_grant(id, &bytes)
}

/// STORY-4458: whether the live store has no entry of that name at all. A
/// link that leads nowhere is an entry.
// trace:STORY-4458 | ai:claude
fn live_absent(id: &str) -> bool {
    grant_path(id).is_ok_and(|p| {
        p.symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    })
}

/// STORY-4458: the archived copy of `id` as evidence, only when the live
/// store has no such entry, and only once the grant has ended (one in its
/// lifetime was moved by hand: an error, as for a missing record).
// trace:STORY-4458 | ai:claude
fn put_away_evidence(id: &str) -> Result<SeatGrant> {
    if !live_absent(id) {
        bail!("session grant is missing or unreadable");
    }
    let grant = archived_record(id).map_err(|r| anyhow::anyhow!("session grant {id}: {r}"))?;
    if check_lifetime(&grant, Utc::now()).is_ok() {
        bail!("session grant {id} was put away before it ended");
    }
    Ok(grant)
}

/// STORY-4458: grant `id` as EVIDENCE OF THE PAST, never as a right of
/// today: whether it authorized something at a recorded instant, whose it
/// was, what it descends from. The live record, else [`put_away_evidence`].
/// A live record that is broken, cannot be read or names another id stays
/// an error and is never replaced by the archived copy. A question about NOW
/// does not come here: it reads the live store only.
// trace:STORY-4458 | ai:claude
pub(crate) fn read_grant_evidence(id: &str) -> Result<SeatGrant> {
    #[cfg(test)]
    GRANT_READS.set(GRANT_READS.get() + 1);
    match std::fs::read(grant_path(id)?) {
        Ok(bytes) => parse_grant(id, &bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => put_away_evidence(id),
        Err(e) => Err(e).context("session grant is missing or unreadable"),
    }
}

fn parse_grant(id: &str, bytes: &[u8]) -> Result<SeatGrant> {
    let grant: SeatGrant = serde_json::from_slice(bytes).context("session grant is malformed")?;
    if grant.id != id {
        bail!("session grant handle does not match its record");
    }
    Ok(grant)
}

fn write_grant(grant: &SeatGrant) -> Result<()> {
    let dir = grant_dir()?;
    std::fs::create_dir_all(&dir)?;
    // Derive the final path from the SAME resolved dir as the staging file:
    // `grant_path` re-resolves the home from the environment, and under the
    // test harness a sibling test may legitimately swap `$AIDA_HOME`/`$HOME`
    // between the two reads — the rename target would then sit in a directory
    // this call never created. trace:STORY-1473 | ai:claude
    if Uuid::parse_str(&grant.id).is_err() {
        bail!("invalid session grant handle");
    }
    let path = dir.join(format!("{}.json", grant.id));
    let bytes = serde_json::to_vec_pretty(grant)?;
    // A per-write staging name: two writers of one grant (a launch stamp and
    // a revoke) must not collide on `create_new`. trace:BUG-1934 | ai:claude
    let tmp = dir.join(format!(".{}.{}.tmp", grant.id, Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?
            .write_all(&bytes)?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// BUG-1934: read-modify-write grant `id` under an exclusive lock on
/// `session-grant-locks/<id>.lock` (beside, never inside, the grant store,
/// whose readers parse every file as a grant), then re-read and confirm `applied` holds, retrying
/// when a concurrent writer replaced the record between our write and the
/// re-read. Every rewrite of an existing record (pid stamps, revocation) goes
/// through here, so a stamp cannot drop a revocation or another stamp.
/// `change` returns `false` when there is nothing to write.
// trace:BUG-1934 | ai:claude
fn update_grant(
    id: &str,
    change: impl FnMut(&mut SeatGrant) -> bool,
    applied: impl Fn(&SeatGrant) -> bool,
) -> Result<bool> {
    update_grant_until(id, None, read_grant, Instant::now, change, applied)
}

// trace:TASK-3884 | ai:codex
fn update_grant_until(
    id: &str,
    deadline: Option<std::time::Instant>,
    read: impl Fn(&str) -> Result<SeatGrant>,
    now: impl Fn() -> Instant,
    mut change: impl FnMut(&mut SeatGrant) -> bool,
    applied: impl Fn(&SeatGrant) -> bool,
) -> Result<bool> {
    use fs2::FileExt;
    const ATTEMPTS: usize = 5;
    let dir = grant_dir()?;
    if Uuid::parse_str(id).is_err() {
        bail!("invalid session grant handle");
    }
    let locks = grant_lock_dir()?;
    std::fs::create_dir_all(&locks)?;
    for _ in 0..ATTEMPTS {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(locks.join(format!("{id}.lock")))
            .context("cannot open the session grant lock")?;
        match deadline {
            Some(end) => crate::gate::kernel_deps::lock_exclusive_until(&lock, end),
            None => lock.lock_exclusive(),
        }
        .context("cannot lock the session grant record")?;
        let mut grant = read(id)?;
        if deadline.is_some_and(|end| now() >= end) {
            return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
        }
        let changed = change(&mut grant);
        if changed {
            write_grant(&grant)?;
        }
        drop(lock);
        if !changed {
            return Ok(false);
        }
        if read_grant(id).is_ok_and(|now| applied(&now)) {
            return Ok(true);
        }
    }
    bail!("session grant {id} kept changing under concurrent writers; the update was not applied")
}

/// The seats whose grant may fold specs.
// trace:BUG-3123 | ai:claude
pub(crate) const FOLD_SEATS: &[&str] = &["advisor", "dispatch"];

/// TASK-3870: run `act` while holding grant `id`'s record lock (the lock
/// revocation takes in [`update_grant`]), only if the re-read grant is
/// unrevoked, unexpired and an advisor or dispatch grant for `expected_seat`.
/// A revocation therefore lands wholly before (refused, `act` never runs) or
/// wholly after `act`. The lock is released when this returns.
// trace:TASK-3870 | ai:claude
pub(crate) fn with_live_grant_locked<T>(
    id: &str,
    expected_seat: &str,
    act: impl FnOnce() -> Result<T>,
) -> Result<T> {
    use fs2::FileExt;
    if Uuid::parse_str(id).is_err() {
        bail!("invalid session grant handle");
    }
    let locks = grant_lock_dir()?;
    std::fs::create_dir_all(&locks)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join(format!("{id}.lock")))
        .context("cannot open the session grant lock")?;
    lock.lock_exclusive()
        .context("cannot lock the session grant record")?;
    let grant = read_grant(id)?;
    let seat = crate::gate::dispatch_deps::canonical_role_name(&grant.seat);
    let expected = crate::gate::dispatch_deps::canonical_role_name(expected_seat);
    if grant.revoked_at.is_some() {
        bail!("session grant was revoked");
    }
    if grant.expires_at <= Utc::now() {
        bail!("session grant has expired");
    }
    if seat != expected || !FOLD_SEATS.contains(&seat.as_str()) {
        bail!("session grant is a {seat} grant, not an advisor or dispatch grant for {expected}");
    }
    let out = act();
    drop(lock);
    out
}

/// An unexpired, unrevoked grant for a seat, with the processes it is bound
/// to and whether each is alive as this process sees it.
// trace:BUG-B6B1278890774EF993D2EBC327862470-151 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldGrant {
    pub id: String,
    pub seat: String,
    pub expires_at: DateTime<Utc>,
    /// `(pid, alive)` per `proc:`/`sid:` binding token.
    pub holders: Vec<(u32, bool)>,
}

#[cfg(test)]
impl HeldGrant {
    /// The first bound process that is alive, if any.
    pub(crate) fn live_holder(&self) -> Option<u32> {
        self.holders
            .iter()
            .find(|(_, alive)| *alive)
            .map(|(p, _)| *p)
    }
}

/// PURE: the pid, pid namespace (`None` = unqualified) and start identity
/// proper of a `proc:`/`sid:` binding token.
// trace:BUG-B6B1278890774EF993D2EBC327862470-151 | ai:claude
// trace:BUG-2419 | ai:claude
pub(crate) fn binding_process(token: &str) -> Option<(u32, Option<&str>, &str)> {
    let rest = token
        .strip_prefix("proc:")
        .or_else(|| token.strip_prefix("sid:"))?;
    let (pid, start) = rest.split_once('@')?;
    let (ns, start) = crate::gate::review_authority::parse_pid_ns_start(start)?;
    Some((pid.parse().ok()?, ns, start))
}

/// Read-only: every unexpired, unrevoked grant in `dir` for `seat`, its
/// bound processes probed with `alive(pid, start)`.
// trace:BUG-B6B1278890774EF993D2EBC327862470-151 | ai:claude
pub(crate) fn held_grants_in(
    dir: &Path,
    seat: &str,
    now: DateTime<Utc>,
    alive: impl Fn(u32, &str) -> bool,
) -> Vec<HeldGrant> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<HeldGrant> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension().and_then(|e| e.to_str()) == Some("json")
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.'))
        })
        .filter_map(|p| std::fs::read(p).ok())
        .filter_map(|bytes| serde_json::from_slice::<SeatGrant>(&bytes).ok())
        .filter(|g| {
            crate::gate::dispatch_deps::canonical_role_name(&g.seat)
                == crate::gate::dispatch_deps::canonical_role_name(seat)
                && g.revoked_at.is_none()
                && g.expires_at > now
        })
        .map(|g| HeldGrant {
            holders: g
                .binding
                .iter()
                .filter_map(|t| binding_process(t))
                // BUG-2419: a pid bound in another pid namespace names some
                // other process here, so it is never probed as alive.
                // trace:BUG-2419 | ai:claude
                .map(|(pid, ns, start)| {
                    let here = ns.is_none_or(|ns| {
                        crate::gate::review_authority::non_host_pid_ns().as_deref() == Some(ns)
                    });
                    (pid, here && alive(pid, start))
                })
                .collect(),
            id: g.id,
            seat: g.seat,
            expires_at: g.expires_at,
        })
        .collect();
    out.sort_by(|a, b| b.expires_at.cmp(&a.expires_at));
    out
}

/// [`held_grants_in`] over this user's grant store, probing each bound
/// process's start identity.
// trace:BUG-B6B1278890774EF993D2EBC327862470-151 | ai:claude
pub(crate) fn held_grants(seat: &str, now: DateTime<Utc>) -> Vec<HeldGrant> {
    let Ok(dir) = grant_dir() else {
        return Vec::new();
    };
    held_grants_in(&dir, seat, now, |pid, start| {
        aida_core::liveness::process_identity_matches_strict(pid, start)
    })
}

/// Whether this process runs in a PID namespace other than the host's, so
/// a host process it probes reads as gone.
// trace:BUG-B6B1278890774EF993D2EBC327862470-151 | ai:claude
pub(crate) fn probes_from_foreign_namespace() -> bool {
    in_foreign_pid_namespace()
}

/// BUG-1934: `session-grant-locks/`, beside the grant store.
// trace:BUG-1934 | ai:claude
fn grant_lock_dir() -> Result<PathBuf> {
    Ok(grant_dir()?
        .parent()
        .context("session grant store has no parent directory")?
        .join("session-grant-locks"))
}

/// BUG-1934 (round 2): remove the lock file of every grant that can no
/// longer be rewritten usefully: revoked, expired, or gone. Best effort; a
/// lock still held by a late writer only costs that writer a retry.
// trace:BUG-1934 | ai:claude
pub(crate) fn sweep_grant_locks(now: DateTime<Utc>) {
    let Ok(entries) = grant_lock_dir().and_then(|d| Ok(std::fs::read_dir(d)?)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".lock"))
        else {
            continue;
        };
        let stale = match read_grant(id) {
            Ok(grant) => grant.revoked_at.is_some() || grant.expires_at <= now,
            Err(_) => true,
        };
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Why the seat check could not reach a team roster. Distinct from a roster
/// that was read and does not list the seat, so a refusal never blames the
/// roster (or suggests `aida team allow-seat`) when it was never consulted.
// trace:BUG-2200 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RosterStoreError {
    /// No `.aida/config.toml` at or above `probed` names an existing store;
    /// `cause` is the resolver's own account of why.
    // trace:TASK-2072, TASK-2055 | ai:claude
    NotDetected { probed: PathBuf, cause: StoreMiss },
    /// The store resolved but holds no `registry/team.toml`.
    NoRoster { store: PathBuf },
}

impl std::fmt::Display for RosterStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotDetected { probed, cause } => {
                write!(f, "no AIDA store was found from `{}`: ", probed.display())?;
                match cause {
                    StoreMiss::NoConfig => {
                        write!(f, "no `.aida/config.toml` exists at or above it")?
                    }
                    StoreMiss::TempRoot { root } => write!(
                        f,
                        "the search stopped at the system temp directory `{}` before finding a `.aida/config.toml`",
                        root.display()
                    )?,
                    // trace:TASK-2169 | ai:claude
                    StoreMiss::StoreMissing {
                        config,
                        stores,
                        main_worktree,
                    } => {
                        write!(
                            f,
                            "`{}` names the store directory {}",
                            config.display(),
                            missed_stores(stores)
                        )?;
                        if !main_worktree.is_empty() {
                            write!(
                                f,
                                "; the main worktree's {} was tried too",
                                missed_stores(main_worktree)
                            )?;
                        }
                    }
                    StoreMiss::NoStorePath { config } => write!(
                        f,
                        "`{}` names no store directory (`store_path`)",
                        config.display()
                    )?,
                }
                // trace:TASK-2170 | ai:claude — a set `AIDA_STORE` is named
                // by the refusal note, never read from the environment here.
                Ok(())
            }
            Self::NoRoster { store } => {
                f.write_str(&no_roster_text(store, "aida team allow-seat <USER> <SEAT>"))
            }
        }
    }
}

fn no_roster_text(store: &Path, command: &str) -> String {
    format!(
        "the AIDA store at `{}` has no team roster (`{}` is missing); an interactive human can create it with `{command}`",
        store.display(),
        roster_path(store).display()
    )
}

/// Each missed store path with why it did not resolve, joined by "or".
// trace:TASK-2169 | ai:claude
fn missed_stores(stores: &[MissedStore]) -> String {
    stores
        .iter()
        .map(|store| {
            let why = if store.exists {
                "exists, but is not a directory"
            } else {
                "does not exist"
            };
            format!("`{}` ({why})", store.path.display())
        })
        .collect::<Vec<_>>()
        .join(" or ")
}

fn roster_path(store: &Path) -> PathBuf {
    store.join("registry").join("team.toml")
}

/// The store whose `registry/team.toml` is the seat authority for
/// `project_root`. Resolves through the same cwd walk-up
/// (`store_locate::locate_distributed_store_from`) the command dispatcher
/// uses to hand `aida team` its store, so the two always read one roster, and
/// a miss carries that walk's own account of why. The roster file itself is
/// the authority: a fresh solo store with no `objects/` yet is still a valid
/// roster source. `AIDA_STORE` is deliberately not honored here — an
/// environment variable must not be able to redirect the seat authority to
/// another roster.
// trace:BUG-2200 | ai:claude
// trace:TASK-2072, TASK-2055 | ai:claude
pub(crate) fn roster_store(project_root: &Path) -> std::result::Result<PathBuf, RosterStoreError> {
    let store =
        aida_core::store_locate::locate_distributed_store_from(project_root).map_err(|cause| {
            RosterStoreError::NotDetected {
                probed: project_root.to_path_buf(),
                cause,
            }
        })?;
    if !roster_path(&store).is_file() {
        return Err(RosterStoreError::NoRoster { store });
    }
    Ok(store)
}

/// Fail-closed: an unreachable store or missing roster never allows a seat.
pub(crate) fn roster_allows(project_root: &Path, principal: &str, seat: &str) -> bool {
    roster_store(project_root).is_ok_and(|store| store_allows(&store, principal, seat))
}

/// Does the roster in an already-resolved `store` list `seat` for `principal`?
// trace:TASK-2072, TASK-1667 | ai:claude
fn store_allows(store: &Path, principal: &str, seat: &str) -> bool {
    aida_core::team::TeamRoster::load(store)
        .seats_for(principal)
        .is_some_and(|seats| {
            seats
                .iter()
                .any(|allowed| aida_core::team::canonical_role(allowed) == seat)
        })
}

/// Why [`roster_check`] refused a seat. `note`, when set, names the
/// `AIDA_STORE` the check did not use: one that resolves to another store
/// than the one checked (`aida team` reads that store's roster instead, so
/// the two can disagree), or a set value that is unusable, with the reason.
// trace:TASK-2072, TASK-1667, TASK-2054 | ai:claude
// trace:TASK-1955 | ai:claude (TASK-2188)
#[derive(Debug)]
pub(crate) enum RosterRefusal {
    /// No roster could be read at all.
    Unreachable {
        why: RosterStoreError,
        note: Option<String>,
        command: String,
    },
    /// The roster at `roster` was read and does not list the seat.
    Denied {
        roster: PathBuf,
        note: Option<String>,
        command: String,
    },
}

impl RosterRefusal {
    /// The refusal for a caller whose own wording of the denial is `denied`
    /// (unused for an unreachable roster, which explains itself).
    pub(crate) fn describe(&self, denied: &str) -> String {
        let (mut msg, note) = match self {
            Self::Unreachable { why, note, command } => match why {
                RosterStoreError::NoRoster { store } => (no_roster_text(store, command), note),
                other => (other.to_string(), note),
            },
            Self::Denied { roster, note, .. } => (
                format!("{denied} by the team roster (`{}`)", roster.display()),
                note,
            ),
        };
        if let Some(note) = note {
            msg.push_str(&format!(" ({note})"));
        }
        if let Self::Denied { command, .. } = self {
            msg.push_str("; an interactive human must update the roster with ");
            msg.push_str(&format!("`{command}`"));
        }
        msg
    }
}

/// The one roster check behind seat issuance and child delegation: resolve
/// the roster store once, then read that store's roster.
// trace:TASK-2072, TASK-1667 | ai:claude
pub(crate) fn roster_check(
    project_root: &Path,
    principal: &str,
    seat: &str,
) -> std::result::Result<PathBuf, RosterRefusal> {
    // trace:TASK-2171 | ai:claude — passed unresolved: only a refusal reads it.
    roster_check_with_override(
        project_root,
        principal,
        seat,
        crate::store_sync::aida_store_setting,
    )
}

/// [`roster_check`] with the `AIDA_STORE` lookup (as
/// `store_sync::aida_store_setting` resolves it) passed in, so a test never
/// mutates the process environment. The lookup runs only on a refusal, so an
/// allowed seat never resolves `AIDA_STORE`.
// trace:TASK-2072, TASK-2054, TASK-1666 | ai:claude
// trace:TASK-2170, TASK-2171 | ai:claude
pub(crate) fn roster_check_with_override(
    project_root: &Path,
    principal: &str,
    seat: &str,
    aida_store: impl FnOnce() -> Option<(String, StoreOverride)>,
) -> std::result::Result<PathBuf, RosterRefusal> {
    let store = match roster_store(project_root) {
        Ok(store) => store,
        Err(why) => {
            let note = match &why {
                RosterStoreError::NoRoster { store } => divergence(store, aida_store),
                RosterStoreError::NotDetected { .. } => aida_store().map(|(raw, setting)| {
                    match setting {
                        StoreOverride::Usable(other) => diverging_note(&other),
                        StoreOverride::Unusable { reason } => format!(
                            "AIDA_STORE is `{raw}`, which is unusable ({reason}); seat checks read the roster from the project's own store, never from an environment override"
                        ),
                    }
                }),
            };
            let command = allow_seat_command(principal, seat);
            return Err(RosterRefusal::Unreachable { why, note, command });
        }
    };
    if store_allows(&store, principal, seat) {
        return Ok(store);
    }
    Err(RosterRefusal::Denied {
        roster: roster_path(&store),
        note: divergence(&store, aida_store),
        command: allow_seat_command(principal, seat),
    })
}

/// The note for a usable `AIDA_STORE` that resolves to another store than
/// `store`; an unusable one falls back to the project's store, as `aida team`
/// does too, so it diverges from nothing.
// trace:TASK-2072, TASK-2054 | ai:claude
fn divergence(
    store: &Path,
    aida_store: impl FnOnce() -> Option<(String, StoreOverride)>,
) -> Option<String> {
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    match aida_store()? {
        (_, StoreOverride::Usable(other)) if canonical(store) != canonical(&other) => {
            Some(diverging_note(&other))
        }
        _ => None,
    }
}

fn diverging_note(other: &Path) -> String {
    format!(
        "AIDA_STORE points at `{}`, so `aida team` reads that store's roster; seat checks always read the project's own store",
        other.display()
    )
}

/// Why an exported grant failed validation. The checks and their order are
/// exactly those [`current_grant`] has always applied; this only names which
/// one failed so a refusal can say "expired" instead of "no active role".
// trace:BUG-1983 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrantRejection {
    /// The exported handle is not a grant id.
    BadHandle,
    /// No readable record for the handle.
    Unreadable,
    /// The mandate no longer authorizes a relay replacement grant.
    // trace:TASK-3139 | ai:codex
    MandateRefused,
    /// The record does not parse, or names a different id.
    Malformed,
    Revoked {
        at: DateTime<Utc>,
    },
    Expired {
        at: DateTime<Utc>,
    },
    /// The grant was minted for another identity than this process runs as.
    SubjectMismatch {
        grant_subject: String,
        caller: String,
    },
    // trace:BUG-2520 | ai:codex
    PrincipalMismatch {
        principal: String,
        caller: String,
    },
    /// The team roster no longer allows the principal this seat.
    RosterDenied {
        principal: String,
        seat: String,
    },
    /// The parent grant failed one of the checks above.
    Parent(Box<GrantRejection>),
    /// The parent belongs to another principal than the child.
    ParentPrincipalMismatch,
    /// The parent grant does not delegate the child's seat.
    ParentNotDelegating {
        parent_seat: String,
    },
    /// BUG-1934: the record carries no process binding (minted before
    /// grants were bound), so no presenter can be shown to own it.
    Unbound,
    /// BUG-1934: the grant is bound to other processes than the ones this
    /// process runs under. `bound_to` names them by pid.
    PresenterNotBound {
        bound_to: String,
    },
    /// BUG-1934 (SKETCH v2): this process runs in another PID namespace (an
    /// agent sandbox) than the one the grant's processes live in, and it does
    /// not hold the grant's session key.
    ForeignNamespace {
        bound_to: String,
    },
    /// BUG-1934 (SKETCH v2): the kernel refused the session keyring, so key
    /// possession cannot be shown, and no bound process is an ancestor. Never
    /// a reason to allow.
    KeyringUnavailable {
        bound_to: String,
    },
    /// STORY-4458: the presented record lies only in the grant archive. To
    /// every caller that acts on a reason this is a missing record; only the
    /// text differs. `Some` is why the record itself is refused at the time
    /// of the verdict (revoked or expired), `None` that it would still pass
    /// its lifetime (only a hand-made file can). Never valid.
    // trace:STORY-4458 | ai:claude
    PutAway(Option<Box<GrantRejection>>),
}

/// Where this process's presented subject came from, in
/// [`crate::current_user_id`]'s order. Names the source, never its value.
// trace:TASK-3933 | ai:claude
fn presented_subject_source(env: &aida_core::exec_context::Environment) -> &'static str {
    ["AIDA_USER", "USER", "USERNAME"]
        .into_iter()
        .find(|key| env.var(key).is_ok())
        .unwrap_or("fallback")
}

/// A subject as `kind`, a short SHA-256 fingerprint and its length: enough to
/// compare two subjects (`printf %s <id> | sha256sum`), never the id itself.
fn redacted_subject(subject: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(subject.as_bytes());
    let fingerprint: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    let kind = if subject == "default" {
        "fallback"
    } else {
        "named"
    };
    format!("kind={kind} sha256={fingerprint} len={}", subject.len())
}

impl GrantRejection {
    /// AC1: a probe-safe line naming both subjects of a SubjectMismatch,
    /// expected (the grant's) and presented (this process's), redacted.
    // trace:TASK-3933 | ai:claude
    pub(crate) fn subject_mismatch_evidence(
        &self,
        env: &aida_core::exec_context::Environment,
    ) -> Option<String> {
        let Self::SubjectMismatch {
            grant_subject,
            caller,
        } = self
        else {
            return None;
        };
        Some(format!(
            "subject_mismatch expected=[{}] presented=[{} source={}]",
            redacted_subject(grant_subject),
            redacted_subject(caller),
            presented_subject_source(env)
        ))
    }

    pub(crate) fn expired_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Expired { at } => Some(*at),
            Self::Parent(inner) => inner.expired_at(),
            // A put-away record is a missing one, as on main. trace:STORY-4458 | ai:claude
            Self::PutAway(_) => None,
            _ => None,
        }
    }
}

/// The seat probe's refusal for a rejected grant. A subject mismatch first
/// writes both subjects, redacted, on their own line to `diagnostics`, so the
/// returned exact cause line stays machine-matchable. Debug's discriminant
/// name gives a cause without the record's subject, binding, timestamps or
/// selector values.
// Lives on the gate floor (STORY-1888): it decides the probe's refusal text.
// trace:TASK-3933 | ai:claude
pub(crate) fn seat_probe_refusal(
    reason: &GrantRejection,
    env: &aida_core::exec_context::Environment,
    diagnostics: &mut dyn std::io::Write,
) -> anyhow::Error {
    use std::io::Write as _;
    if let Some(evidence) = reason.subject_mismatch_evidence(env) {
        // Best effort: a closed stderr must not mask the refusal itself.
        let _ = writeln!(diagnostics, "{evidence}");
    }
    let detail = format!("{reason:?}");
    let cause = detail.split([' ', '{', '(']).next().unwrap_or("Rejected");
    anyhow::anyhow!("seat_grant_valid=false cause={cause}")
}

// Keep the verdict alongside the existing launch diagnostic.
// trace:BUG-2653 | ai:codex
#[derive(Debug)]
struct LaunchParentRefused {
    reason: GrantRejection,
    message: String,
}

impl std::fmt::Display for LaunchParentRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LaunchParentRefused {}

impl std::fmt::Display for GrantRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stamp = |at: &DateTime<Utc>| at.format("%Y-%m-%dT%H:%MZ").to_string();
        match self {
            Self::BadHandle => write!(f, "the exported handle is not a grant id"),
            Self::Unreadable => write!(f, "no grant record exists for it on this machine"),
            Self::MandateRefused => write!(f, "its relay renewal mandate ended or no longer authorizes it"),
            Self::Malformed => write!(f, "its record is malformed"),
            Self::Revoked { at } => write!(f, "it was revoked at {}", stamp(at)),
            Self::Expired { at } => write!(f, "it expired at {}", stamp(at)),
            Self::SubjectMismatch {
                grant_subject,
                caller,
            } => write!(
                f,
                "it was issued to `{grant_subject}` but this process runs as `{caller}`"
            ),
            Self::PrincipalMismatch { principal, caller } => write!(
                f,
                "its principal is `{principal}` but this deputy runs as `{caller}`"
            ),
            Self::RosterDenied { principal, seat } => write!(
                f,
                "the team roster no longer allows `{principal}` the `{seat}` seat"
            ),
            Self::Parent(inner) => write!(f, "the grant it was delegated from is invalid: {inner}"),
            Self::ParentPrincipalMismatch => {
                write!(
                    f,
                    "the grant it was delegated from belongs to another principal"
                )
            }
            Self::ParentNotDelegating { parent_seat } => write!(
                f,
                "the `{parent_seat}` grant it was delegated from no longer delegates this seat"
            ),
            // trace:BUG-1934 | ai:claude
            Self::Unbound => write!(
                f,
                "it was issued before grants were bound to the process that holds them, so no process may present it"
            ),
            Self::PresenterNotBound { bound_to } => write!(
                f,
                "it is bound to {bound_to}, and this process does not run under it"
            ),
            Self::ForeignNamespace { bound_to } => write!(
                f,
                "this command runs in a sandboxed process namespace and does not hold the grant's session key (it is bound to {bound_to})"
            ),
            Self::KeyringUnavailable { bound_to } => write!(
                f,
                "the session keyring is unavailable to this process, so it cannot show it holds the grant's key, and it does not run under {bound_to}"
            ),
            // trace:STORY-4458 | ai:claude
            Self::PutAway(Some(reason)) => write!(f, "{reason}"),
            Self::PutAway(None) => write!(
                f,
                "it was put away with the old grants and can no longer be used"
            ),
        }
    }
}

/// The verdict on the grant this process exports through `AIDA_SESSION_GRANT`.
// trace:BUG-1983 | ai:claude
#[derive(Debug, Clone)]
pub(crate) enum GrantCheck {
    /// No grant is exported.
    Absent,
    Valid(SeatGrant),
    /// A grant is exported but fails validation. `seat` is known when the
    /// record could be read.
    Rejected {
        id: String,
        seat: Option<String>,
        reason: GrantRejection,
    },
}

impl GrantCheck {
    pub(crate) fn into_valid(self) -> Option<SeatGrant> {
        match self {
            Self::Valid(grant) => Some(grant),
            _ => None,
        }
    }

    /// One sentence for a refusal, naming the grant by an 8-character prefix
    /// only (never the full handle) and the failed check. `None` unless the
    /// grant was rejected.
    // trace:BUG-1983 | ai:claude
    pub(crate) fn rejection_sentence(&self) -> Option<String> {
        let Self::Rejected { id, seat, reason } = self else {
            return None;
        };
        let prefix: String = id.chars().take(8).collect();
        let seat_label = seat.as_deref().unwrap_or("unknown seat");
        let recovery = match (seat.as_deref(), reason) {
            // BUG-1934 C1 (v2 C6): a binding refusal names how to re-enter
            // for a foreground session and for a background or relay one,
            // and what --bind-pid can still serve. trace:BUG-1934 | ai:claude
            (
                Some(seat),
                GrantRejection::Unbound
                | GrantRejection::PresenterNotBound { .. }
                | GrantRejection::ForeignNamespace { .. }
                | GrantRejection::KeyringUnavailable { .. },
            ) => rebind_recovery(seat),
            (Some(seat), _) => format!("Re-enter it at a terminal: `aida role enter {seat}`"),
            (None, _) => "Re-enter your role at a terminal: `aida role enter <role>`".to_string(),
        };
        Some(format!(
            "Session grant {prefix}… ({seat_label}) was rejected: {reason}. {recovery}"
        ))
    }
}

/// BUG-1934 C1 / v2 C6: how to re-establish a seat after a binding refusal.
// trace:BUG-1934 | ai:claude
pub(crate) fn rebind_recovery(seat: &str) -> String {
    format!(
        "Re-enter it at a terminal with `eval \"$(aida role enter {seat})\"`, then start this session from that same terminal: a foreground agent directly, a background or relay agent by launching it there (`aida agent new` without --bg, or `nohup <agent> &`). A session the agent daemon (`--bg`) or a tmux server starts does not descend from that terminal and never holds the grant's key. `aida role enter {seat} --bind-pid <harness pid>` binds an already-running session, but only for its unsandboxed hooks and MCP server, not its sandboxed tool calls"
    )
}

fn check_lifetime(grant: &SeatGrant, now: DateTime<Utc>) -> Result<(), GrantRejection> {
    if let Some(at) = grant.revoked_at {
        return Err(GrantRejection::Revoked { at });
    }
    if now >= grant.expires_at {
        return Err(GrantRejection::Expired {
            at: grant.expires_at,
        });
    }
    Ok(())
}

fn check_roster(project_root: &Path, grant: &SeatGrant) -> Result<(), GrantRejection> {
    use super::relay_parent::RefusalCode;
    super::relay_parent::validate_origin(project_root, grant, Utc::now()).map_err(|e| {
        match e.code {
            RefusalCode::NoActiveMandate | RefusalCode::MandateOutOfScope => {
                GrantRejection::MandateRefused
            }
            _ => GrantRejection::Unreadable,
        }
    })?;
    check_roster_membership(project_root, grant)
}

fn check_roster_membership(project_root: &Path, grant: &SeatGrant) -> Result<(), GrantRejection> {
    if roster_allows(project_root, &grant.principal, &grant.seat) {
        Ok(())
    } else {
        Err(GrantRejection::RosterDenied {
            principal: grant.principal.clone(),
            seat: grant.seat.clone(),
        })
    }
}

#[cfg(test)]
thread_local! {
    static GRANT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // trace:STORY-4458 | ai:claude
    static ARCHIVE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// STORY-4458: the archived record of `id`. Opened O_NOFOLLOW | O_NONBLOCK
/// (a link or a named pipe never hangs a gate), a regular file by its open
/// handle; at most [`MAX_ARCHIVED_RECORD`] bytes and one byte (the one more
/// read sees that a file is larger, `Malformed`). [`archived_refusal`] turns
/// it into a refusal of a presented grant; [`read_grant_evidence`] reads it
/// as evidence of the past only. No verdict on a presented grant reads it as
/// a record, so no path from here reaches [`GrantCheck::Valid`].
// trace:STORY-4458 | ai:claude
fn archived_record(id: &str) -> Result<SeatGrant, GrantRejection> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(test)]
    ARCHIVE_READS.set(ARCHIVE_READS.get() + 1);
    // Only a lower-case hyphenated uuid names a record the archive can hold.
    if !Uuid::parse_str(id).is_ok_and(|u| u.hyphenated().to_string() == id) {
        return Err(GrantRejection::Unreadable);
    }
    let path = grant_archive_dir()
        .map_err(|_| GrantRejection::Unreadable)?
        .join(&id[..2])
        .join(format!("{id}.json"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()
        .filter(|file| file.metadata().is_ok_and(|m| m.is_file()))
        .ok_or(GrantRejection::Unreadable)?;
    let mut bytes = Vec::new();
    file.take(MAX_ARCHIVED_RECORD + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| GrantRejection::Unreadable)?;
    match serde_json::from_slice::<SeatGrant>(&bytes) {
        Ok(grant) if grant.id == id && bytes.len() as u64 <= MAX_ARCHIVED_RECORD => Ok(grant),
        _ => Err(GrantRejection::Malformed),
    }
}

/// STORY-4458: why a put-away grant is refused at `now`, the time of the
/// verdict: [`GrantRejection::PutAway`] around the reason its live record
/// would give, or around none if it would still pass its lifetime; never a
/// bare `Expired` or `Revoked`. Not in the archive, or odd: `Unreadable` or
/// `Malformed`. Always a refusal.
// trace:STORY-4458 | ai:claude
fn archived_refusal(id: &str, now: DateTime<Utc>) -> GrantRejection {
    match archived_record(id) {
        Ok(grant) => GrantRejection::PutAway(check_lifetime(&grant, now).err().map(Box::new)),
        Err(reason) => reason,
    }
}

/// STORY-4458: the archive is asked only here, on the finished verdict on
/// the PRESENTED grant ([`grant_check_at`], [`grant_check_id`]). Only a
/// refusal naming no seat for `Unreadable`, whose live file does not exist,
/// takes the archive's reason; it stays a refusal naming no seat. A parent's
/// `Unreadable` arrives as `Parent(..)` with a seat and never gets here.
// trace:STORY-4458 | ai:claude
fn with_archive(mut check: GrantCheck, now: DateTime<Utc>) -> GrantCheck {
    if let GrantCheck::Rejected {
        id,
        seat: None,
        reason: reason @ GrantRejection::Unreadable,
    } = &mut check
    {
        if live_absent(id) {
            *reason = archived_refusal(id, now);
        }
    }
    check
}

fn read_grant_checked(id: &str) -> GrantRead {
    read_grant_noting_absence(id).0
}

/// [`read_grant_checked`], and whether the record is ABSENT: the read itself
/// found no such file and no entry has that name. Decided at the read;
/// `Unreadable` alone does not say it, a refused read is one too.
// trace:STORY-4458 | ai:claude
fn read_grant_noting_absence(id: &str) -> (GrantRead, bool) {
    let mut absent = false;
    let answer = read_grant_live(id, &mut absent);
    (answer, absent)
}

fn read_grant_live(id: &str, absent: &mut bool) -> GrantRead {
    #[cfg(test)]
    GRANT_READS.set(GRANT_READS.get() + 1);
    if Uuid::parse_str(id).is_err() {
        return Err(GrantRejection::BadHandle);
    }
    let path = grant_path(id).map_err(|_| GrantRejection::BadHandle)?;
    let bytes = std::fs::read(&path).map_err(|e| {
        *absent = e.kind() == std::io::ErrorKind::NotFound && live_absent(id);
        GrantRejection::Unreadable
    })?;
    let grant: SeatGrant = serde_json::from_slice(&bytes).map_err(|_| GrantRejection::Malformed)?;
    if grant.id != id {
        return Err(GrantRejection::Malformed);
    }
    Ok(grant)
}

// trace:BUG-1983 | ai:claude
pub(crate) fn grant_check(project_root: &Path) -> GrantCheck {
    grant_check_at(project_root, Utc::now())
}

/// Register the CLI's commit-authority resolver with `aida_core::lifecycle`.
// trace:TASK-1737 | ai:antigravity
pub(crate) fn ensure_commit_authority_resolver_registered() {
    aida_core::lifecycle::register_commit_authority_resolver(resolve_commit_authority);
}

/// Resolve the project root that owns a `store_root` (`<project_root>/.aida-store`)
/// without changing the shared `roster_store()` helper or reading process cwd.
// trace:TASK-1737 | ai:antigravity
fn project_root_for_store_root(store_root: &Path) -> PathBuf {
    store_root
        .parent()
        .filter(|parent| crate::detect_distributed_store_from(parent).is_some())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| store_root.to_path_buf())
}

/// Resolve the active authority (`Aida-Authority: grant|orchestrator`) for a
/// store commit rooted at `store_root`, built on [`grant_check`] and
/// [`crate::orchestrator::detect`]. Emits trailers only when the advance is
/// authorized by a validated `advisor` seat grant or a live corroborated
/// orchestrator run; human-at-TTY advances without an advisor grant or with a
/// non-advisor grant emit no authority trailer.
// trace:TASK-1737 | ai:antigravity
pub(crate) fn resolve_commit_authority(
    store_root: &Path,
) -> Option<aida_core::lifecycle::CommitAuthority> {
    use aida_core::lifecycle::CommitAuthority;

    if crate::role::current_role_instance_is_companion() {
        return None;
    }

    let project_root = project_root_for_store_root(store_root);
    if let GrantCheck::Valid(grant) = grant_check(&project_root) {
        let seat = crate::gate::dispatch_deps::canonical_role_name(&grant.seat);
        if seat == "advisor" {
            let grant_prefix: String = grant.id.chars().take(8).collect();
            return Some(CommitAuthority::Grant { seat, grant_prefix });
        }
    }

    let mut candidate_roots = vec![project_root];
    if candidate_roots[0] != store_root {
        candidate_roots.push(store_root.to_path_buf());
    }
    if candidate_roots.iter().any(|root| {
        matches!(
            crate::orchestrator::detect(root),
            crate::orchestrator::OrchestratorContext::Orchestrated
        )
    }) {
        return Some(CommitAuthority::Orchestrator);
    }

    None
}

// Shared clock seam; notices never implement a second authority validator.
// trace:BUG-2014 | ai:codex
pub(crate) fn grant_check_at(project_root: &Path, now: DateTime<Utc>) -> GrantCheck {
    let Some(id) = std::env::var(GRANT_ENV)
        .ok()
        .filter(|id| !id.trim().is_empty())
    else {
        return GrantCheck::Absent;
    };
    // BUG-1934: an env-presented grant must also be bound to this process.
    // trace:BUG-1934 | ai:claude
    let check = with_presenter(
        grant_check_for_at(
            project_root,
            &id,
            &crate::gate::kernel_deps::current_user_id(None),
            now,
        ),
        &presenter_tokens(),
    );
    with_archive(check, now) // trace:STORY-4458 | ai:claude
}

/// [`grant_check_at`] for grant `id` instead of the one this process
/// exports: the script deputy's runner keeps its current grant id in memory
/// (it re-mints it between jobs) and checks it with the same verdict and the
/// same presenter check.
// trace:STORY-2338 | ai:claude
pub(crate) fn grant_check_id(project_root: &Path, id: &str) -> GrantCheck {
    let now = Utc::now();
    let check = with_presenter(
        grant_check_for_at(
            project_root,
            id,
            &crate::gate::kernel_deps::current_user_id(None),
            now,
        ),
        &presenter_tokens(),
    );
    with_archive(check, now) // trace:STORY-4458 | ai:claude
}

/// BUG-1934 (SKETCH v2): a fresh grant secret: 32 random bytes, hex encoded
/// (the session-key payload). Held in memory and in the keyring only.
// trace:BUG-1934 | ai:claude
pub(crate) fn new_key_secret() -> String {
    let mut hex = String::with_capacity(64);
    for b in Uuid::new_v4()
        .as_bytes()
        .iter()
        .chain(Uuid::new_v4().as_bytes())
    {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// BUG-1934 (SKETCH v2): the `key:<sha256>` binding token for a secret.
// trace:BUG-1934 | ai:claude
pub(crate) fn key_token(secret: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(secret);
    let mut hex = String::with_capacity(64);
    for b in digest.iter() {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("key:{hex}")
}

fn has_key_binding(grant: &SeatGrant) -> bool {
    grant.binding.iter().any(|b| b.starts_with("key:"))
}

/// BUG-1934 (SKETCH v2): the `key:` token this process can show for `grant`:
/// `Some` only when it possesses the grant's session key and the key's
/// digest is in the grant's binding.
// trace:BUG-1934 | ai:claude
pub(crate) fn possession_token(grant: &SeatGrant) -> Option<String> {
    if !has_key_binding(grant) {
        return None;
    }
    match crate::grant_keyring::read(&grant.id) {
        crate::grant_keyring::KeyRead::Held(secret) => {
            let token = key_token(&secret);
            grant.binding.contains(&token).then_some(token)
        }
        _ => None,
    }
}

/// BUG-1934: everything this process presents for `grant`: its process
/// tokens plus, when it holds the grant's session key, the `key:` token.
// trace:BUG-1934 | ai:claude
pub(crate) fn presenter_tokens_for(grant: &SeatGrant) -> Vec<String> {
    let mut out = presenter_tokens();
    out.extend(possession_token(grant));
    out
}

/// BUG-1934 (SKETCH v2): does this process run in a PID namespace other than
/// the host's (an agent sandbox, a container)? Its POSIX session leader is
/// then outside the namespace (`getsid` = 0), or its pid 1 is not the host
/// init. Only picks the refusal sentence; the check fails closed either way.
// trace:BUG-1934 | ai:claude
fn in_foreign_pid_namespace() -> bool {
    #[cfg(test)]
    if let Some(forced) = test_support::FOREIGN_NAMESPACE.with(|f| f.get()) {
        return forced;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getsid(0) only reads the calling process's session id.
        let sid = unsafe { libc::getsid(0) };
        let init = std::fs::read_to_string("/proc/1/comm").unwrap_or_default();
        foreign_namespace_from(sid, init.trim())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Pure core of [`in_foreign_pid_namespace`].
// trace:BUG-1934 | ai:claude
pub(crate) fn foreign_namespace_from(sid: i32, init_comm: &str) -> bool {
    sid == 0 || !matches!(init_comm, "systemd" | "init" | "launchd")
}

/// BUG-1934: the identity tokens of THIS process as a grant presenter: its
/// whole ancestry plus its POSIX session leader.
// trace:BUG-1934 | ai:claude
pub(crate) fn presenter_tokens() -> Vec<String> {
    #[allow(unused_mut)]
    let mut out = presenter_source().presenter_tokens();
    // Under `cfg(test)` the test process presents every in-process check,
    // also beside an injected source. trace:BUG-1934 | ai:claude
    #[cfg(test)]
    if let Some(me) = own_process_token() {
        if !out.contains(&me) {
            out.push(me);
        }
    }
    out
}

/// The identity source behind [`presenter_tokens`] and direct issuance.
/// Under `cfg(test)` a source no test injected falls back to the REAL
/// ancestry: the test process (or a test binary re-exec'd as a child of it)
/// really is the presenter, and the grant fixtures are bound to it. An
/// injected source is used as is.
// trace:BUG-1934 | ai:claude
fn presenter_source() -> crate::gate::review_authority::IdentitySource {
    #[allow(unused_mut)]
    let mut source = crate::gate::review_authority::IdentitySource::live();
    #[cfg(test)]
    if source.chain.is_empty() {
        source.chain = crate::gate::review_authority::live_ancestry();
        source.session_leader = crate::gate::review_authority::live_session_leader();
    }
    source
}

/// `proc:<pid>@<start>` for this very process, when its start identity reads.
// trace:BUG-1934 | ai:claude
fn own_process_token() -> Option<String> {
    pid_binding_token(std::process::id())
}

/// `proc:<pid>@<start>` for live process `pid`; `None` when its start
/// identity cannot be read (a binding without one could never match).
/// BUG-2419: qualified with this process's pid namespace exactly as a
/// presenter qualifies its own tokens, so a grant bound inside a sandbox is
/// presented there; on the host both sides stay unqualified.
// trace:BUG-1934 | ai:claude
// trace:BUG-2419 | ai:claude
fn pid_binding_token(pid: u32) -> Option<String> {
    // Keep the established grant-token wire format; only its observation
    // input changes in this slice. trace:TASK-3366 | ai:codex
    let identity = aida_core::proc_identity::ProcIdentity::capture(pid).ok()?;
    let start = identity.legacy_ticks_start();
    Some(crate::gate::review_authority::author_process_token(
        "proc",
        pid,
        Some(&start),
    ))
}

/// BUG-1934: why `presenter` may not use `grant`, or `None` when it may.
// trace:BUG-1934 | ai:claude
pub(crate) fn presenter_rejection(
    grant: &SeatGrant,
    presenter: &[String],
) -> Option<GrantRejection> {
    if grant.binding.is_empty() {
        return Some(GrantRejection::Unbound);
    }
    if crate::gate::review_authority::binding_overlaps(&grant.binding, presenter) {
        return None;
    }
    Some(GrantRejection::PresenterNotBound {
        bound_to: describe_binding(&grant.binding),
    })
}

/// BUG-1934: the presenter tokens that satisfy `grant`'s binding: what a
/// review attestation and the advisor turn stamp carry to ship time.
// trace:BUG-1934 | ai:claude
pub(crate) fn matched_binding(grant: &SeatGrant, presenter: &[String]) -> Vec<String> {
    presenter
        .iter()
        .filter(|p| {
            grant
                .binding
                .iter()
                .any(|b| crate::gate::review_authority::binding_tokens_match(b, p))
        })
        .cloned()
        .collect()
}

/// Whether `grant` is bound to the live process `pid` (a `proc:` token with
/// that process's start identity). A seat uses it to tell whether a renewed
/// grant covers the relay that named `pid`; a process this one cannot see
/// (another PID namespace, already gone) is not covered.
// trace:BUG-2585 | ai:claude
pub(crate) fn bound_to_process(grant: &SeatGrant, pid: u32) -> bool {
    pid_binding_token(pid).is_some_and(|token| {
        grant.binding.iter().any(|bound| {
            bound.starts_with("proc:")
                && crate::gate::review_authority::binding_tokens_match(bound, &token)
        })
    })
}

/// `process 4242, terminal session 4200` for a refusal or status line.
// trace:BUG-1934 | ai:claude
pub(crate) fn describe_binding(binding: &[String]) -> String {
    let parts: Vec<String> = binding
        .iter()
        .filter_map(|t| {
            let (kind, value) = t.split_once(':')?;
            if kind == "key" {
                return None;
            }
            let pid = value.split('@').next().filter(|p| !p.is_empty())?;
            Some(match kind {
                "sid" => format!("terminal session {pid}"),
                _ => format!("process {pid}"),
            })
        })
        .chain(
            binding
                .iter()
                .any(|t| t.starts_with("key:"))
                .then(|| "the session key of the shell or launcher that holds it".to_string()),
        )
        .collect();
    if parts.is_empty() {
        "no process".to_string()
    } else {
        parts.join(", ")
    }
}

/// BUG-1934 v2: name a `PresenterNotBound` refusal more exactly: the
/// keyring was unavailable for a key-bound grant, or the presenter runs in a
/// foreign PID namespace. It maps a refusal to a refusal only (C5: an
/// unavailable keyring never fails open).
// trace:BUG-1934 | ai:claude
pub(crate) fn classify_refusal(
    reason: GrantRejection,
    key_bound: bool,
    keyring_available: bool,
    foreign_namespace: bool,
) -> GrantRejection {
    match reason {
        GrantRejection::PresenterNotBound { bound_to } if key_bound && !keyring_available => {
            GrantRejection::KeyringUnavailable { bound_to }
        }
        GrantRejection::PresenterNotBound { bound_to } if foreign_namespace => {
            GrantRejection::ForeignNamespace { bound_to }
        }
        other => other,
    }
}

/// Apply the presenter check to an otherwise-valid verdict. `presenter` is
/// this process's process tokens; its `key:` token, when it holds the
/// grant's session key, is added here. A `PresenterNotBound` is named more
/// exactly when the keyring is unavailable or the process is sandboxed.
// trace:BUG-1934 | ai:claude
fn with_presenter(check: GrantCheck, presenter: &[String]) -> GrantCheck {
    let GrantCheck::Valid(grant) = check else {
        return check;
    };
    let mut presenter = presenter.to_vec();
    presenter.extend(possession_token(&grant));
    let rejection = presenter_rejection(&grant, &presenter).map(|reason| {
        classify_refusal(
            reason,
            has_key_binding(&grant),
            crate::grant_keyring::available(),
            in_foreign_pid_namespace(),
        )
    });
    match rejection {
        None => GrantCheck::Valid(grant),
        Some(reason) => GrantCheck::Rejected {
            id: grant.id.clone(),
            seat: Some(grant.seat),
            reason,
        },
    }
}

/// Revalidate a recorded reviewer through the same grant verdict as record time.
// trace:STORY-1687 | ai:codex
pub(crate) fn grant_check_for(project_root: &Path, id: &str, caller: &str) -> GrantCheck {
    grant_check_for_at(project_root, id, caller, Utc::now())
}

// trace:STORY-1687 | ai:codex
// trace:BUG-2014 | ai:codex
fn grant_check_for_at(
    project_root: &Path,
    id: &str,
    caller: &str,
    now: DateTime<Utc>,
) -> GrantCheck {
    grant_check_identity_at(project_root, id, caller, now, false)
}

/// Validate a deputy submitter against the operator principal, retaining the
/// complete grant-chain checks. Peer presentation is checked by the deputy.
// trace:BUG-2520 | ai:codex
pub(crate) fn grant_check_for_principal(
    project_root: &Path,
    id: &str,
    principal: &str,
) -> GrantCheck {
    grant_check_identity_at(project_root, id, principal, Utc::now(), true)
}

/// `Ok` when nothing but an ended lifetime, its own or an ancestor's, can be
/// wrong with grant `id`. Never an authorization: it returns no grant, and a
/// grant that cannot be read is a rejection.
// trace:BUG-2991 | ai:claude
pub(crate) fn ended_only(
    project_root: &Path,
    id: &str,
    caller: &str,
) -> Result<(), GrantRejection> {
    match grant_chain_at(
        project_root,
        id,
        caller,
        Utc::now(),
        false,
        Lifetime::Ignored,
        read_grant_checked,
    ) {
        GrantCheck::Valid(_) => Ok(()),
        GrantCheck::Rejected { reason, .. } => Err(reason),
        GrantCheck::Absent => Err(GrantRejection::Unreadable),
    }
}

// trace:BUG-2520 | ai:codex
fn grant_check_identity_at(
    project_root: &Path,
    id: &str,
    caller: &str,
    now: DateTime<Utc>,
    principal: bool,
) -> GrantCheck {
    grant_chain_at(
        project_root,
        id,
        caller,
        now,
        principal,
        Lifetime::Checked,
        read_grant_checked,
    )
}

/// Only [`ended_only`] may ignore the lifetime.
enum Lifetime {
    Checked,
    Ignored,
}

type GrantRead = Result<SeatGrant, GrantRejection>;

/// The one traversal behind every grant verdict.
fn grant_chain_at(
    project_root: &Path,
    id: &str,
    caller: &str,
    now: DateTime<Utc>,
    principal: bool,
    lifetime: Lifetime,
    mut read: impl FnMut(&str) -> GrantRead,
) -> GrantCheck {
    let check_lifetime = |grant: &SeatGrant| match lifetime {
        Lifetime::Checked => check_lifetime(grant, now),
        Lifetime::Ignored => Ok(()),
    };
    let rejected = |seat: Option<String>, reason| GrantCheck::Rejected {
        id: id.to_string(),
        seat,
        reason,
    };
    let grant = match read(id) {
        Ok(grant) => grant,
        Err(reason) => return rejected(None, reason),
    };
    // Checks run in the order `current_grant` always used: revoked, expired,
    // subject (or deputy principal), roster; then the parent's revoked, expired, principal,
    // roster, delegable.
    let own = check_lifetime(&grant).and_then(|()| {
        if principal && grant.principal != caller {
            Err(GrantRejection::PrincipalMismatch {
                principal: grant.principal.clone(),
                caller: caller.to_string(),
            })
        } else if principal || grant.subject == caller {
            check_roster(project_root, &grant)
        } else {
            Err(GrantRejection::SubjectMismatch {
                grant_subject: grant.subject.clone(),
                caller: caller.to_string(),
            })
        }
    });
    if let Err(reason) = own {
        return rejected(Some(grant.seat), reason);
    }
    // Delegator children can themselves launch workers. Revalidate every ancestor,
    // bounded and cycle-safe, so revoking the shell grant also revokes grandchildren.
    // trace:BUG-2467 | ai:codex
    let mut child = grant.clone();
    let mut seen = std::collections::HashSet::from([grant.id.clone()]);
    while let Some(parent_id) = &child.parent_grant_id {
        if seen.len() >= 64 || !seen.insert(parent_id.clone()) {
            return rejected(
                Some(grant.seat),
                GrantRejection::Parent(Box::new(GrantRejection::Unreadable)),
            );
        }
        let parent = read(parent_id)
            .and_then(|parent| check_lifetime(&parent).map(|()| parent))
            .map_err(|reason| GrantRejection::Parent(Box::new(reason)))
            .and_then(|parent| {
                if parent.principal == child.principal {
                    Ok(parent)
                } else {
                    Err(GrantRejection::ParentPrincipalMismatch)
                }
            })
            .and_then(|parent| {
                check_roster(project_root, &parent)
                    .map(|()| parent)
                    .map_err(|reason| GrantRejection::Parent(Box::new(reason)))
            });
        let parent = match parent {
            Ok(parent) => parent,
            Err(reason) => return rejected(Some(grant.seat), reason),
        };
        if !parent
            .delegable_seats
            .iter()
            .any(|seat| seat == &child.seat)
        {
            return rejected(
                Some(grant.seat),
                GrantRejection::ParentNotDelegating {
                    parent_seat: parent.seat,
                },
            );
        }
        child = parent;
    }
    GrantCheck::Valid(grant)
}

pub(crate) fn current_grant(project_root: &Path) -> Option<SeatGrant> {
    grant_check(project_root).into_valid()
}

// Shared local authority validation for current callers and persisted takeover
// requesters: the same verdict as `grant_check_for_at`, collapsed to Option.
// trace:TASK-1607 | ai:codex
pub(crate) fn validated_grant(
    project_root: &Path,
    id: &str,
    subject: &str,
    now: DateTime<Utc>,
) -> Option<SeatGrant> {
    grant_check_for_at(project_root, id, subject, now).into_valid()
}

pub fn current_seat(project_root: &Path) -> Option<String> {
    current_grant(project_root).map(|grant| grant.seat)
}

/// Raw selector transport for a same-image control child; carries no validation
/// or authority. Preserve even blank/non-Unicode values for the child's gates.
// trace:STORY-2326 | ai:codex
pub(crate) fn current_grant_selector() -> Option<std::ffi::OsString> {
    std::env::var_os(GRANT_ENV)
}

/// The raw grant handle this process exports, when it is set and non-blank,
/// UNVALIDATED. Only for callers that compare the handle or look its record up
/// themselves; every authority decision goes through [`grant_check`].
// trace:TASK-1752 | ai:claude
pub(crate) fn current_grant_id() -> Option<String> {
    std::env::var(GRANT_ENV)
        .ok()
        .filter(|id| !id.trim().is_empty())
}

/// What a display surface (the statusline) should show as the session's
/// role. The `AIDA_SESSION_ROLE` label is only a display/routing hint, so a
/// label naming a seat the session holds no valid grant for must read as
/// ungranted rather than as authority the session doesn't have.
// trace:BUG-1924 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RoleDisplay {
    /// The session holds this seat: a validated grant, or the `implementer`
    /// baseline, which needs no grant.
    Held(String),
    /// The label names this seat, but there is no valid grant for it
    /// (missing, expired, revoked, or minted in another shell).
    Ungranted(String),
    /// Neither a label nor a grant: the implicit `implementer` baseline.
    Default,
}

/// Pure classifier behind [`role_display`]: `grant_seat` is the seat of the
/// validated grant, if any.
// trace:BUG-1924 | ai:claude
pub(crate) fn classify_role_display(label: Option<&str>, grant_seat: Option<&str>) -> RoleDisplay {
    if let Some(seat) = grant_seat.map(str::trim).filter(|s| !s.is_empty()) {
        return RoleDisplay::Held(crate::gate::dispatch_deps::canonical_role_name(seat));
    }
    match label.map(str::trim).filter(|s| !s.is_empty()) {
        None => RoleDisplay::Default,
        Some(label) => {
            let role = crate::gate::dispatch_deps::canonical_role_name(label);
            // The implementer baseline and the lower-privilege stakeholder
            // personas confer nothing a grant would gate, so the label is
            // already the truth for them.
            if is_baseline_seat(&role) {
                RoleDisplay::Held(role)
            } else {
                RoleDisplay::Ungranted(role)
            }
        }
    }
}

/// Resolve the displayed role from the validated grant (local file reads
/// only — cheap enough for the per-prompt statusline), falling back to the
/// label marked ungranted.
// trace:BUG-1924 | ai:claude
pub(crate) fn role_display(project_root: &Path, label: Option<&str>) -> RoleDisplay {
    let seat = current_seat(project_root);
    classify_role_display(label, seat.as_deref())
}

/// A seat grant inside this window is warned about (SessionStart hook,
/// statusline), so expiry never surfaces first as a mid-run refusal.
// trace:TASK-1736 | ai:claude
pub(crate) const EXPIRY_WARN_WITHIN: Duration = Duration::hours(2);

/// When this session's seat grant stops conferring its seat.
// trace:TASK-1736 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantExpiry {
    pub seat: String,
    /// The earlier of the grant's and its parent's expiry: a child grant
    /// dies with its parent.
    pub expires_at: DateTime<Utc>,
}

/// What `AIDA_SESSION_GRANT` resolves to for expiry purposes.
// trace:TASK-1736 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrantLookup {
    /// No grant handle in the environment.
    NoGrant,
    /// A grant for a seat the baseline confers anyway: its expiry costs nothing.
    Baseline,
    /// The handle is set but names no usable record (missing, malformed,
    /// expired, revoked, subject/roster rejected, or its parent is invalid).
    /// A launcher must not treat
    /// this as "nothing to worry about".
    Unresolved(String),
    /// A live record and when it stops conferring its seat.
    Expiry(GrantExpiry),
}

/// Classify the exported grant through the same verdict as authority gates.
/// Informational expired-record display is kept in `session_grant_expiry`.
// trace:TASK-1736 | ai:claude
pub(crate) fn session_grant_lookup() -> GrantLookup {
    // Use the same root resolver and verdict as the authority gates. A missing
    // project fails closed through the roster check, while Absent stays silent.
    // trace:BUG-2011 | ai:codex
    let root = crate::find_project_root().unwrap_or_else(|_| PathBuf::from("."));
    match grant_check(&root) {
        GrantCheck::Absent => GrantLookup::NoGrant,
        GrantCheck::Rejected { reason, .. } => {
            // Keep the existing informational revocation wording; the decision
            // and all other reasons come from the shared typed verdict.
            let reason = match reason {
                GrantRejection::Revoked { .. } => "session grant was revoked".to_string(),
                other @ GrantRejection::Unreadable => {
                    format!("{other} (grant record missing)")
                }
                other => other.to_string(),
            };
            GrantLookup::Unresolved(reason)
        }
        GrantCheck::Valid(grant) => {
            let seat = crate::gate::dispatch_deps::canonical_role_name(&grant.seat);
            let mut expires_at = grant.expires_at;
            if let Some(parent_id) = grant.parent_grant_id.as_deref() {
                match read_grant(parent_id) {
                    Ok(parent) => expires_at = expires_at.min(parent.expires_at),
                    Err(error) => return GrantLookup::Unresolved(error.to_string()),
                }
            }
            GrantLookup::Expiry(GrantExpiry { seat, expires_at })
        }
    }
}

// Informational statusline metadata deliberately includes expired records.
// It conveys no authority and is never consumed by the launch-refusal gate.
// Keeping it separate preserves the existing expired-record warning contract.
// trace:BUG-2011 | ai:codex
fn display_grant_lookup() -> GrantLookup {
    let Some(id) = std::env::var(GRANT_ENV)
        .ok()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
    else {
        return GrantLookup::NoGrant;
    };
    let grant = match read_grant(&id) {
        Ok(grant) => grant,
        Err(err) => return GrantLookup::Unresolved(err.to_string()),
    };
    if grant.revoked_at.is_some() {
        return GrantLookup::Unresolved("session grant was revoked".to_string());
    }
    let seat = crate::gate::dispatch_deps::canonical_role_name(&grant.seat);
    if matches!(seat.as_str(), "implementer" | "guest" | "requester") {
        return GrantLookup::Baseline;
    }
    let mut expires_at = grant.expires_at;
    if let Some(parent_id) = grant.parent_grant_id.as_deref() {
        match read_grant(parent_id) {
            Ok(parent) if parent.revoked_at.is_some() => {
                return GrantLookup::Unresolved(
                    "the grant this session's grant was delegated from was revoked".to_string(),
                )
            }
            Ok(parent) => expires_at = expires_at.min(parent.expires_at),
            Err(err) => {
                return GrantLookup::Unresolved(format!(
                    "the grant this session's grant was delegated from: {err}"
                ))
            }
        }
    }
    GrantLookup::Expiry(GrantExpiry { seat, expires_at })
}

// Informational metadata only, never an authority-bearing grant.
// trace:BUG-2014 | ai:codex
pub(crate) struct NoticeGrant {
    pub id: String,
    pub expiry: GrantExpiry,
}

// Only Valid or typed own/parent Expired verdicts supply notice metadata.
// Expired verdicts contribute captured timestamps/seats. Own expiry uses a
// consistency-checked metadata read only to preserve a parent's earlier expiry.
// trace:BUG-2014 | ai:codex
pub(crate) fn notice_grant(root: &Path, now: DateTime<Utc>) -> Result<Option<NoticeGrant>> {
    notice_grant_from_check(grant_check_at(root, now), read_grant)
}

// Keep the captured verdict and subsequent metadata read independently testable.
// trace:BUG-2014 | ai:codex
fn notice_grant_from_check(
    check: GrantCheck,
    read: impl Fn(&str) -> Result<SeatGrant>,
) -> Result<Option<NoticeGrant>> {
    let (id, seat, expires_at) = match check {
        GrantCheck::Valid(grant) => {
            let mut at = grant.expires_at;
            if let Some(parent) = grant.parent_grant_id.as_deref() {
                at = at.min(read(parent)?.expires_at);
            }
            (grant.id, grant.seat, at)
        }
        GrantCheck::Rejected {
            id,
            seat: Some(seat),
            reason: GrantRejection::Expired { at },
        } => {
            // Own expiry wins the validator's rejection order. If both child
            // and parent expired, display their minimum, retaining only
            // consistent timestamp/seat metadata from the expired record.
            let record = read(&id)?;
            if record.expires_at != at || record.seat != seat {
                return Ok(None);
            }
            let effective = match record.parent_grant_id.as_deref() {
                Some(parent) => at.min(read(parent)?.expires_at),
                None => at,
            };
            (id, seat, effective)
        }
        GrantCheck::Rejected {
            id,
            seat: Some(seat),
            reason: GrantRejection::Parent(inner),
        } => match *inner {
            GrantRejection::Expired { at } => (id, seat, at),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let seat = crate::gate::dispatch_deps::canonical_role_name(&seat);
    if matches!(seat.as_str(), "implementer" | "guest" | "requester") {
        return Ok(None);
    }
    Ok(Some(NoticeGrant {
        id,
        expiry: GrantExpiry { seat, expires_at },
    }))
}

/// The expiry of the grant named by `AIDA_SESSION_GRANT`. `None` when there
/// is no grant, it is unresolvable or revoked, or its seat is one the
/// baseline confers anyway (its expiry costs nothing).
// trace:TASK-1736 | ai:claude
pub(crate) fn session_grant_expiry() -> Option<GrantExpiry> {
    match display_grant_lookup() {
        GrantLookup::Expiry(expiry) => Some(expiry),
        _ => None,
    }
}

/// `1h05m` / `42m` / `under 1m` for a positive span.
// trace:TASK-1736 | ai:claude
pub(crate) fn format_remaining(left: Duration) -> String {
    let mins = left.num_minutes();
    match mins {
        m if m < 1 => "under 1m".to_string(),
        m if m < 60 => format!("{m}m"),
        m => format!("{}h{:02}m", m / 60, m % 60),
    }
}

fn format_expiry_time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn reenter_command(seat: &str) -> String {
    format!("eval \"$(aida role enter {seat})\"")
}

/// Short statusline suffix for a grant inside `within` of expiry:
/// `expires in 42m`, or `grant expired`.
// trace:TASK-1736 | ai:claude
pub(crate) fn expiry_suffix(
    expiry: &GrantExpiry,
    now: DateTime<Utc>,
    within: Duration,
) -> Option<String> {
    let left = expiry.expires_at - now;
    if left >= within {
        None
    } else if left <= Duration::zero() {
        Some("grant expired".to_string())
    } else {
        Some(format!("expires in {}", format_remaining(left)))
    }
}

/// One-line warning for a grant inside `within` of expiry, naming the
/// expiry time and the command that renews it.
// trace:TASK-1736 | ai:claude
pub(crate) fn expiry_warning(
    expiry: &GrantExpiry,
    now: DateTime<Utc>,
    within: Duration,
) -> Option<String> {
    let left = expiry.expires_at - now;
    if left >= within {
        return None;
    }
    let seat = &expiry.seat;
    let at = format_expiry_time(expiry.expires_at);
    let cmd = reenter_command(seat);
    Some(if left <= Duration::zero() {
        format!(
            "The {seat} seat grant expired at {at}. Commands gated on {seat} will refuse until a human re-enters it at a terminal: {cmd}"
        )
    } else {
        format!(
            "The {seat} seat grant expires at {at} (in {}). Commands gated on {seat} will refuse after that. A human renews it at a terminal: {cmd}",
            format_remaining(left)
        )
    })
}

/// The refusal a relay prints instead of launching a session whose grant
/// has less than `within` left.
// trace:TASK-1736 | ai:claude
pub(crate) fn launch_refusal(
    expiry: &GrantExpiry,
    now: DateTime<Utc>,
    within: Duration,
) -> Option<String> {
    let left = expiry.expires_at - now;
    if left >= within {
        return None;
    }
    let seat = &expiry.seat;
    let at = format_expiry_time(expiry.expires_at);
    let state = if left <= Duration::zero() {
        format!("expired at {at}")
    } else {
        format!("expires at {at}, in {}", format_remaining(left))
    };
    Some(format!(
        "Not launching: the {seat} seat grant {state}, and a session needs at least {} left. Re-enter the seat at a terminal, then start again: {}",
        format_remaining(within),
        reenter_command(seat)
    ))
}

/// The refusal a relay prints when `AIDA_SESSION_GRANT` is set but names no
/// usable grant record: launching would only meet refusals mid-run. `label`
/// is the session's role label, used to name the renew command when known.
// trace:TASK-1736 | ai:claude
pub(crate) fn unresolved_launch_refusal(reason: &str, label: Option<&str>) -> String {
    let seat = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| crate::gate::dispatch_deps::canonical_role_name(&s.to_ascii_lowercase()))
        .unwrap_or_else(|| "<seat>".to_string());
    format!(
        "Not launching: this session's seat grant cannot be used ({reason}). Re-enter the seat at a terminal, then start again: {}",
        reenter_command(&seat)
    )
}

pub(crate) fn require_direct_tty() -> Result<()> {
    if !(crate::gate::kernel_deps::authority_stdin_is_terminal()
        && crate::gate::kernel_deps::authority_stderr_is_terminal())
    {
        bail!("role grants require a human at an interactive TTY; run `aida role enter` from your terminal");
    }
    Ok(())
}

pub(crate) fn require_non_agent_session() -> Result<()> {
    if ["AIDA_AGENT_NAME", "AIDA_AGENT_TYPE"].iter().any(|key| {
        std::env::var(key)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    }) {
        bail!("AIDA-managed agent sessions cannot issue direct TTY grants; request a scoped child seat from the launcher");
    }
    Ok(())
}

// Shared by direct seat issuance and operator-only ship explanations.
// trace:TASK-1602 | ai:codex
pub(crate) fn require_direct_human() -> Result<()> {
    require_non_agent_session()?;
    require_direct_tty()?;
    Ok(())
}

/// A human at a real terminal in an interactive shell: no role grant, not
/// headless, not a deputy job, not contained. The operator-terminal check
/// adds its own pid-namespace, principal and ancestry checks on top; the
/// committed-config Antigravity start adds the lane-marker refusal and the
/// live foreground-terminal check of [`standing_consent_context`].
// trace:STORY-HOME-1053 | ai:claude
pub(crate) fn interactive_operator_context(
    env: &aida_core::exec_context::Environment,
) -> Result<()> {
    anyhow::ensure!(
        require_direct_human().is_ok()
            && current_grant_selector().is_none()
            && env.get(GRANT_FILE_ENV).is_none()
            && env.get("AIDA_HEADLESS").unwrap_or_default().is_empty()
            && env.get(super::kernel_deps::DEPUTY_JOB_ENV).is_none()
            && env.get(super::kernel_deps::DEPUTY_SHELL_JOB_ENV).is_none()
            && !super::ledger::contained(),
        "operator consent requires a plain terminal"
    );
    Ok(())
}

/// Where the operator's committed choice may stand in for the question: an
/// interactive operator context that is not a headless lane. The launcher
/// observes the lane marker (any value, empty included) and passes it in;
/// only this check refuses on it, never the per-launch question.
// trace:STORY-4076 | ai:claude
pub(crate) fn standing_consent_context(
    env: &aida_core::exec_context::Environment,
    lane_marked: bool,
) -> Result<()> {
    anyhow::ensure!(
        !lane_marked,
        "a headless lane cannot use the committed choice"
    );
    interactive_operator_context(env)?;
    // The same live foreground evidence the operator question needs; the
    // ancestry check is not added, so a herdr pane still qualifies.
    // trace:STORY-4076 | ai:claude
    foreground_session_leader()
        .map(drop)
        .ok_or_else(|| anyhow::anyhow!("operator consent requires a plain terminal"))
}

/// The session leader, when this process owns the foreground process group
/// of its controlling terminal, in its own session, under a leader above 1.
// trace:TASK-4292 trace:STORY-4076 | ai:claude
fn foreground_session_leader() -> Option<u32> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    #[cfg(test)]
    if let Some((leader, foreground, ..)) = TASK_4292_TERMINAL.get() {
        return (foreground && leader > 1).then_some(leader);
    }
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/tty")
        .ok()?;
    let fd = tty.as_raw_fd();
    // SAFETY: these queries use a live terminal descriptor and the current process.
    let sid = unsafe { libc::getsid(0) };
    let foreground = unsafe { libc::tcgetsid(fd) == sid && libc::tcgetpgrp(fd) == libc::getpgrp() };
    let leader = u32::try_from(sid).unwrap_or_default();
    (foreground && leader > 1).then_some(leader)
}

// trace:TASK-4292 | ai:codex
pub(crate) fn terminal_operator(confirm: Option<&str>) -> Result<String> {
    use super::kernel_deps::observe_parent;
    use super::review_authority::{
        origin_pid_ns, plain_terminal_ancestry_why, INITIAL_PID_NAMESPACE_INODE,
    };
    let env = aida_core::exec_context::Environment::capture();
    let refusal = "operator consent requires a plain terminal";
    let operator = super::kernel_deps::operator_principal_from(&env);
    anyhow::ensure!(
        interactive_operator_context(&env).is_ok()
            && origin_pid_ns().as_deref() == Some(INITIAL_PID_NAMESPACE_INODE)
            && !operator.is_empty(),
        "{refusal}"
    );
    let decide = |pid, leader, foreground, observe: ProcessObserver, answer: TerminalAnswer<'_>| {
        anyhow::ensure!(foreground && leader > 1, "{refusal}");
        // trace:BUG-2953 | ai:claude
        plain_terminal_ancestry_why(pid, leader, observe).map_err(|why| match why {
            Some(program) => anyhow::Error::new(AidaAncestor(program)),
            None => anyhow::anyhow!("{refusal}"),
        })?;
        anyhow::ensure!(
            confirm.is_none_or(|word| answer(word).as_deref() == Some(word)),
            "confirmation must be typed at a terminal"
        );
        Ok(operator.clone())
    };
    #[cfg(test)]
    if let Some((leader, foreground, observe, answer)) = TASK_4292_TERMINAL.get() {
        let answer = |_: &str| answer.map(str::to_owned);
        return decide(4, leader, foreground, observe, &answer);
    }
    let leader = foreground_session_leader().ok_or_else(|| anyhow::anyhow!("{refusal}"))?;
    decide(std::process::id(), leader, true, observe_parent, &|word| {
        read_terminal_confirmation(word, 60_000)
    })
}

fn read_terminal_confirmation(word: &str, timeout_ms: i32) -> Option<String> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let mut options = std::fs::File::options();
    options.read(true).write(true);
    match options.custom_flags(libc::O_NONBLOCK).open("/dev/tty") {
        Ok(tty) => {
            let fd = tty.as_raw_fd();
            use std::io::Read;
            let mut input = &tty;
            let mut bytes = [0; 64];
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd is live and poll points to one initialized descriptor.
            let mut mode = std::mem::MaybeUninit::<libc::termios>::uninit();
            if unsafe { libc::tcgetattr(fd, mode.as_mut_ptr()) } != 0
                || unsafe { mode.assume_init() }.c_lflag & libc::ICANON == 0
                || unsafe { libc::tcflush(fd, libc::TCIFLUSH) } != 0
            {
                return None;
            }
            // trace:STORY-4482 | ai:claude — the word to type alone on its line, as ask_to_type.
            let word = colored::Colorize::bold(word);
            write!(&mut input, "To confirm, type exactly:\n\n    {word}\n\n> ").ok()?;
            if unsafe { libc::poll(&mut poll, 1, timeout_ms) } != 1
                || poll.revents != libc::POLLIN
                || unsafe { libc::tcgetpgrp(fd) != libc::getpgrp() }
            {
                return None;
            }
            let count = input.read(&mut bytes).ok()?;
            std::str::from_utf8(&bytes[..count])
                .ok()?
                .strip_suffix('\n')
                .map(str::to_owned)
        }
        Err(_) => None,
    }
}

/// The same terminal refusal, naming the AIDA program found in the terminal's
/// process ancestry. A reason for the message only; nothing reads it to decide.
// trace:BUG-2953 | ai:claude
#[derive(Debug)]
pub(crate) struct AidaAncestor(pub(crate) String);

impl std::fmt::Display for AidaAncestor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("operator consent requires a plain terminal")
    }
}

impl std::error::Error for AidaAncestor {}

type ProcessObserver = fn(u32) -> Option<super::kernel_deps::ProcessObservation>;
type TerminalAnswer<'a> = &'a dyn Fn(&str) -> Option<String>;

#[cfg(test)]
type TestOperatorTerminal = (u32, bool, ProcessObserver, Option<&'static str>);
#[cfg(test)]
thread_local! {
    pub(crate) static TASK_4292_TERMINAL: std::cell::Cell<Option<TestOperatorTerminal>> = const { std::cell::Cell::new(None) };
}

// trace:TASK-1787 | ai:antigravity
pub(crate) const DEFAULT_MAX_GRANT_HOURS: u32 = 24;
pub(crate) const HARD_CEILING_GRANT_HOURS: u32 = 168;

/// `[seat] inline_grant_max_hours`: the cap on the one-time parent grant
/// `aida agent new` mints. Absent = [`INLINE_PARENT_MAX`].
// trace:STORY-2828 | ai:claude
pub(crate) const INLINE_GRANT_MAX_KEY: (&str, &str) = ("seat", "inline_grant_max_hours");
/// `[mandate] max_ttl_hours`: the cap on a mandate's lifetime. Absent =
/// `gate::mandate::MAX_TTL`.
// trace:STORY-2828 | ai:claude
pub(crate) const MANDATE_MAX_TTL_KEY: (&str, &str) = ("mandate", "max_ttl_hours");
const MAX_GRANT_KEY: (&str, &str) = ("seat", "max_grant_hours");

/// Where an effective lifetime cap came from.
// trace:STORY-2828 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapSource {
    /// No config names the key: the built-in default.
    Default,
    /// The operator's global config under `~/.aida`.
    Global,
    /// The project's config, which may only lower the cap.
    Project,
}

/// An effective lifetime cap in hours, never above
/// [`HARD_CEILING_GRANT_HOURS`], with the layer that set it.
// trace:STORY-2828 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HourCap {
    pub hours: u32,
    pub source: CapSource,
}

impl HourCap {
    pub(crate) fn duration(&self) -> Duration {
        Duration::hours(self.hours as i64)
    }

    /// For a refusal: where the cap was read from and the key that changes
    /// it, e.g. `[mandate] max_ttl_hours in ~/.aida/config.toml`.
    pub(crate) fn origin(&self, (section, key): (&str, &str)) -> String {
        let ceiling = HARD_CEILING_GRANT_HOURS;
        match self.source {
            CapSource::Default => format!(
                "the default; raise it with [{section}] {key} in ~/.aida/config.toml, up to {ceiling}h"
            ),
            CapSource::Global if self.hours >= ceiling => format!(
                "[{section}] {key} in ~/.aida/config.toml, at the {ceiling}h hard ceiling, which is not configurable"
            ),
            CapSource::Global => format!(
                "[{section}] {key} in ~/.aida/config.toml; raise it there, up to {ceiling}h"
            ),
            CapSource::Project => format!(
                "lowered by [{section}] {key} in this project's .aida/config.toml; a project value can only lower the cap"
            ),
        }
    }
}

/// Parse an hours cap `[section] key` from a config file's contents,
/// clamped to [`HARD_CEILING_GRANT_HOURS`].
// trace:TASK-1787 | ai:antigravity
// trace:STORY-2828 | ai:claude
fn parse_hours_key_from_str(body: &str, (section, key): (&str, &str)) -> Option<u32> {
    let value: toml::Value = match toml::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("Warning: failed to parse config TOML");
            }
            return None;
        }
    };
    let hours_val = value.get(section)?.get(key)?;
    if let Some(i) = hours_val.as_integer() {
        match u32::try_from(i) {
            Ok(val) => Some(std::cmp::min(val, HARD_CEILING_GRANT_HOURS)),
            Err(_) => {
                eprintln!("Warning: [{section}] {key} must be a positive integer, got `{i}`");
                None
            }
        }
    } else {
        eprintln!("Warning: [{section}] {key} must be an integer, got `{hours_val}`");
        None
    }
}

/// The one loader for an hours cap: the global `~/.aida/config.toml` sets
/// it, and the project's `.aida/config.toml` may only lower it.
/// - both set: the lower of the two;
/// - global only: the global value (it may exceed `default`);
/// - project only: the lower of `default` and the project value;
/// - neither: `default`.
///
/// Always clamped to [`HARD_CEILING_GRANT_HOURS`].
// trace:TASK-1787 | ai:antigravity
// trace:STORY-2828 | ai:claude
pub(crate) fn resolve_hour_cap(
    project_root: Option<&Path>,
    key: (&str, &str),
    default: u32,
) -> HourCap {
    resolve_hour_cap_from(
        crate::gate::kernel_deps::aida_home_dir().as_deref(),
        project_root,
        key,
        default,
    )
}

/// Read `<dir>/.aida/config.toml` if present. Shared across `[seat]` and
/// `[mandate]` policy loaders so this module keeps a single config-read site
/// under BUG-1723.
// trace:STORY-2828 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
fn read_config_toml(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(".aida").join("config.toml")).ok()
}

/// [`resolve_hour_cap`] with the user's home named by the caller.
// trace:STORY-2828 | ai:claude
pub(crate) fn resolve_hour_cap_from(
    home: Option<&Path>,
    project_root: Option<&Path>,
    key: (&str, &str),
    default: u32,
) -> HourCap {
    let read = |dir: &Path| {
        let body = read_config_toml(dir)?;
        parse_hours_key_from_str(&body, key)
    };
    let global_val = home.and_then(read);
    let project_val = project_root.and_then(read);
    let (hours, source) = match (global_val, project_val) {
        (Some(g), Some(p)) if p < g => (p, CapSource::Project),
        (Some(g), _) => (g, CapSource::Global),
        (None, Some(p)) if p < default => (p, CapSource::Project),
        (None, _) => (default, CapSource::Default),
    };
    HourCap {
        hours: std::cmp::min(hours, HARD_CEILING_GRANT_HOURS),
        source,
    }
}

/// Effective default delegated seats for `aida role enter <seat>` when neither
/// `--delegate-seat` nor `--no-delegate` is passed, along with the config
/// layer that determined it.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DefaultDelegations {
    pub seats: Vec<String>,
    pub source: CapSource,
}

/// Built-in default delegated seats for a canonical seat when global config
/// does not override `[seat.default_delegations]`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
pub(crate) fn builtin_default_delegations(seat: &str) -> Vec<String> {
    match aida_core::team::canonical_role(seat).as_str() {
        "advisor" => vec![
            "advisor".to_string(),
            "implementer".to_string(),
            "integrator".to_string(),
            "reviewer".to_string(),
        ],
        // Every other seat may start its own kind and nothing else: an
        // author never briefs its own reviewer or merger.
        // trace:STORY-b6b1278890774ef993d2ebc327862470-1118 | ai:claude
        own @ ("product" | "implementer" | "reviewer" | "integrator") => vec![own.to_string()],
        _ => Vec::new(),
    }
}

/// Parse `[seat.default_delegations]` for `seat` from a config TOML string.
/// Returns `Some(vec)` when an entry for `seat` (matched canonically) is
/// present and valid (an empty array `[]` is a valid explicit override), or
/// `None` when absent or malformed.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
fn parse_default_delegations_from_str(body: &str, seat: &str) -> Option<Vec<String>> {
    let value: toml::Value = match toml::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("Warning: failed to parse config TOML");
            }
            return None;
        }
    };
    let table = value.get("seat")?.get("default_delegations")?.as_table()?;
    let target = aida_core::team::canonical_role(seat);
    let (_, entry) = table
        .iter()
        .find(|(k, _)| aida_core::team::canonical_role(k) == target)?;
    let Some(arr) = entry.as_array() else {
        eprintln!(
            "Warning: [seat.default_delegations] {target} must be an array of seat names, got `{entry}`"
        );
        return None;
    };
    let mut seats = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(raw) = item.as_str() else {
            eprintln!(
                "Warning: [seat.default_delegations] {target} entries must be strings, got `{item}`"
            );
            return None;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        seats.push(aida_core::team::canonical_role(trimmed));
    }
    seats.sort();
    seats.dedup();
    Some(seats)
}

/// Resolve `[seat.default_delegations]` for `seat`:
/// - Global `~/.aida/config.toml` overrides the built-in default (may widen or narrow, including `[]`).
/// - Project `.aida/config.toml` may ONLY narrow (intersect) the global/built-in set; extra seats are ignored.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
pub(crate) fn resolve_default_delegations(
    project_root: Option<&Path>,
    seat: &str,
) -> DefaultDelegations {
    resolve_default_delegations_from(
        crate::gate::kernel_deps::aida_home_dir().as_deref(),
        project_root,
        seat,
    )
}

/// [`resolve_default_delegations`] with the user's home named by the caller.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
pub(crate) fn resolve_default_delegations_from(
    home: Option<&Path>,
    project_root: Option<&Path>,
    seat: &str,
) -> DefaultDelegations {
    let read = |dir: &Path| {
        let body = read_config_toml(dir)?;
        parse_default_delegations_from_str(&body, seat)
    };
    let (base, base_source) = match home.and_then(read) {
        Some(global_seats) => (global_seats, CapSource::Global),
        None => (builtin_default_delegations(seat), CapSource::Default),
    };
    if let Some(project_seats) = project_root.and_then(read) {
        let project_set: std::collections::BTreeSet<&str> =
            project_seats.iter().map(String::as_str).collect();
        let narrowed: Vec<String> = base
            .iter()
            .filter(|s| project_set.contains(s.as_str()))
            .cloned()
            .collect();
        if narrowed != base {
            return DefaultDelegations {
                seats: narrowed,
                source: CapSource::Project,
            };
        }
    }
    DefaultDelegations {
        seats: base,
        source: base_source,
    }
}

/// Resolve default delegations for `seat` and intersect them with the invoking
/// user's team roster so seats absent from the roster are cleanly omitted
/// rather than causing `role enter` to fail.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
pub(crate) fn resolve_default_delegations_for_user(
    project_root: &Path,
    seat: &str,
) -> DefaultDelegations {
    let principal = crate::gate::kernel_deps::current_user_id(None);
    resolve_default_delegations_for_user_from(
        crate::gate::kernel_deps::aida_home_dir().as_deref(),
        project_root,
        &principal,
        seat,
    )
}

/// [`resolve_default_delegations_for_user`] with explicit home and principal.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
pub(crate) fn resolve_default_delegations_for_user_from(
    home: Option<&Path>,
    project_root: &Path,
    principal: &str,
    seat: &str,
) -> DefaultDelegations {
    let mut resolved = resolve_default_delegations_from(home, Some(project_root), seat);
    if resolved.seats.is_empty() {
        return resolved;
    }
    let Ok(store) = roster_store(project_root) else {
        // Leave empty so `issue_direct` surfaces the canonical roster error for `seat`.
        resolved.seats.clear();
        return resolved;
    };
    let allowed: std::collections::BTreeSet<String> = aida_core::team::TeamRoster::load(&store)
        .seats_for(principal)
        .unwrap_or_default()
        .into_iter()
        .map(|value| aida_core::team::canonical_role(&value))
        .collect();
    resolved.seats.retain(|s| allowed.contains(s));
    resolved
}

/// [`resolve_hour_cap`] for a caller with no project in hand (a mandate is
/// per user, not per project): the project is the one this command runs in,
/// if any.
// trace:STORY-2828 | ai:claude
pub(crate) fn resolve_hour_cap_here(key: (&str, &str), default: u32) -> HourCap {
    resolve_hour_cap(crate::find_project_root().ok().as_deref(), key, default)
}

/// Resolve the configured maximum grant lifetime in hours:
/// Global `~/.aida/config.toml` and project `.aida/config.toml`.
/// Effective cap = min(global, project) when both are set.
/// The project value alone may only lower the 24h default's ceiling.
// trace:TASK-1787 | ai:antigravity
pub(crate) fn resolve_max_grant_hours(project_root: &Path) -> u32 {
    resolve_hour_cap(Some(project_root), MAX_GRANT_KEY, DEFAULT_MAX_GRANT_HOURS).hours
}

/// The one-time parent grant's lifetime cap: `[seat] inline_grant_max_hours`
/// (default [`INLINE_PARENT_MAX`]), never above the effective
/// `[seat] max_grant_hours`.
// trace:STORY-2828 | ai:claude
pub(crate) fn inline_parent_max(project_root: &Path) -> Duration {
    inline_parent_max_from(
        crate::gate::kernel_deps::aida_home_dir().as_deref(),
        project_root,
    )
}

/// [`inline_parent_max`] with the user's home named by the caller.
// trace:STORY-2828 | ai:claude
fn inline_parent_max_from(home: Option<&Path>, project_root: &Path) -> Duration {
    let root = Some(project_root);
    let knob = resolve_hour_cap_from(
        home,
        root,
        INLINE_GRANT_MAX_KEY,
        INLINE_PARENT_MAX.num_hours() as u32,
    );
    let seat_max = resolve_hour_cap_from(home, root, MAX_GRANT_KEY, DEFAULT_MAX_GRANT_HOURS);
    std::cmp::min(knob.duration(), seat_max.duration())
}

/// Parse and validate `--ttl <dur>` against the configured cap and hard ceiling.
/// Returns `Ok(None)` when `--ttl` is omitted (signalling the 24h default).
// trace:TASK-1787 | ai:antigravity
pub(crate) fn parse_ttl(project_root: &Path, dur_str: Option<&str>) -> Result<Option<Duration>> {
    let Some(dur_str) = dur_str else {
        return Ok(None);
    };
    let dur_str = dur_str.trim();
    if dur_str.is_empty() {
        return Ok(None);
    }
    if !dur_str.chars().any(|c| c.is_ascii_alphabetic()) {
        bail!("--ttl needs a unit, e.g. 72h or 90m");
    }
    let std_dur = crate::drain_caps::parse_duration(dur_str).ok_or_else(|| {
        anyhow::anyhow!("invalid grant TTL `{dur_str}`: expected a duration like 72h, 24h, or 90m")
    })?;
    let dur = Duration::from_std(std_dur)
        .map_err(|e| anyhow::anyhow!("invalid grant TTL `{dur_str}`: {e}"))?;
    if dur <= Duration::zero() {
        bail!("grant TTL must be positive");
    }
    if dur > Duration::hours(HARD_CEILING_GRANT_HOURS as i64) {
        bail!("requested TTL `{dur_str}` exceeds the 168h maximum (not configurable)");
    }
    let configured_cap = resolve_max_grant_hours(project_root);
    if dur > Duration::hours(configured_cap as i64) {
        bail!(
            "requested TTL `{dur_str}` exceeds the configured cap of {configured_cap}h ([seat] max_grant_hours)"
        );
    }
    Ok(Some(dur))
}

/// Format a grant's TTL for display (e.g. `72h`, `24h`, `30m`, `1h30m`).
// trace:TASK-1787 | ai:antigravity
pub(crate) fn format_ttl(ttl: Duration) -> String {
    let total_mins = ttl.num_minutes();
    if total_mins <= 0 {
        return "0m".to_string();
    }
    if total_mins % 60 == 0 {
        format!("{}h", total_mins / 60)
    } else if total_mins < 60 {
        format!("{total_mins}m")
    } else {
        format!("{}h{:02}m", total_mins / 60, total_mins % 60)
    }
}

/// The roster store that authorizes `principal` for `seat`, or the refusal.
/// An unreachable store or missing roster is named as such (with the path
/// probed) before the roster's contents are ever blamed.
// trace:BUG-2200 | ai:claude
// trace:TASK-1953, TASK-2054 | ai:claude — the refusal names the roster file read.
// trace:TASK-2072, TASK-1667 | ai:claude
fn issuance_roster_store(project_root: &Path, principal: &str, seat: &str) -> Result<PathBuf> {
    roster_check(project_root, principal, seat).map_err(|refusal| match refusal {
        unreachable @ RosterRefusal::Unreachable { .. } => anyhow::anyhow!(
            "cannot check seat `{seat}` for `{principal}`: {}",
            unreachable.describe("")
        ),
        denied => anyhow::anyhow!(
            denied.describe(&format!("seat `{seat}` for `{principal}` is not allowed"))
        ),
    })
}

/// The roster command that allows `principal` the `seat`, complete as typed.
// trace:BUG-3027 | ai:claude
fn allow_seat_command(principal: &str, seat: &str) -> String {
    let quote = aida_core::work_binding::shell_quote;
    let (user, seat) = (quote(principal), quote(seat));
    // A name that starts with a dash would be read as an option.
    if principal.starts_with('-') {
        format!("aida team allow-seat -- {user} {seat}")
    } else {
        format!("aida team allow-seat {user} {seat}")
    }
}

/// BUG-1934 (SKETCH v2): a directly issued grant plus, unless it was bound
/// with `--bind-pid`, the one-time secret whose digest its binding carries.
/// The secret is never serialized: the `aida role enter` eval text hands it
/// to `aida role adopt-key`, which puts it in the shell's session keyring.
// trace:BUG-1934 | ai:claude
pub(crate) struct IssuedGrant {
    pub grant: SeatGrant,
    pub key_secret: Option<String>,
}

/// Never prints the secret.
impl std::fmt::Debug for IssuedGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedGrant")
            .field("grant", &self.grant)
            .field(
                "key_secret",
                &self.key_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl std::ops::Deref for IssuedGrant {
    type Target = SeatGrant;
    fn deref(&self) -> &SeatGrant {
        &self.grant
    }
}

// trace:STORY-1473, TASK-1592 | ai:antigravity
// trace:TASK-1787 | ai:antigravity
pub(crate) fn issue_direct(
    project_root: &Path,
    seat: &str,
    delegable_seats: Vec<String>,
    ttl: Option<Duration>,
    bind_pid: Option<u32>,
) -> Result<IssuedGrant> {
    issue_direct_with_probe(
        project_root,
        seat,
        delegable_seats,
        ttl,
        bind_pid,
        probe_bind_target,
    )
}

// Explicit probe injection exercises replacement refusal through the issuance path.
// trace:TASK-3366 | ai:codex
fn issue_direct_with_probe(
    project_root: &Path,
    seat: &str,
    delegable_seats: Vec<String>,
    ttl: Option<Duration>,
    bind_pid: Option<u32>,
    mut probe: impl FnMut(u32) -> Option<BindTarget>,
) -> Result<IssuedGrant> {
    require_direct_human()?;
    // SKETCH v2: a grant for THIS terminal is also bound to a session-key
    // secret where the kernel offers a session keyring (elsewhere it stays
    // process-bound only); `--bind-pid` stays pid-only (Q4).
    // trace:BUG-1934 | ai:claude
    let key_secret = (bind_pid.is_none() && crate::grant_keyring::available()).then(new_key_secret);
    // Round 2: the eval text then carries that secret, so it is only ever
    // written to a pipe the shell eval's, never printed to the terminal.
    // trace:BUG-1934 | ai:claude
    if key_secret.is_some() && crate::gate::kernel_deps::authority_stdout_is_terminal() {
        bail!(
            "`aida role enter` prints shell code holding a one-time secret; run it as `eval \"$(aida role enter {seat})\"` (or through the aida shell helper) so it is never shown on the terminal"
        );
    }
    // BUG-1934: bind before anything is written; an unbindable grant is
    // never minted. trace:BUG-1934 | ai:claude
    let caller = presenter_source();
    let binding_identity = bind_pid
        .map(aida_core::proc_identity::ProcIdentity::capture)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let mut binding = match bind_pid {
        None => direct_issue_binding(&caller)?,
        Some(pid) => vec![check_bind_target(
            pid,
            probe(pid).as_ref(),
            &caller,
            current_uid(),
        )?],
    };
    if let Some(pid) = bind_pid {
        let checked = check_bind_target(pid, probe(pid).as_ref(), &caller, current_uid())?;
        anyhow::ensure!(
            binding == [checked],
            "binding target changed before grant issuance"
        );
    }
    if let Some(identity) = &binding_identity {
        anyhow::ensure!(
            aida_core::proc_identity::observe(identity, true)
                == aida_core::proc_identity::Verdict::Alive,
            "binding target identity changed before grant issuance"
        );
    }
    binding.extend(key_secret.as_deref().map(|k| key_token(k.as_bytes())));
    let grant = mint_direct(
        project_root,
        seat,
        delegable_seats,
        ttl.unwrap_or(MAX_GRANT_AGE),
        binding,
        None,
    )?;
    Ok(IssuedGrant { grant, key_secret })
}

/// The script deputy's time-based grant refresh: the same direct issuance
/// `aida role enter <seat> --delegate-seat …` performs (human-terminal check,
/// roster, delegable subset, record), bound to the shell that started the
/// runner and its terminal session. No session key is minted: nothing is
/// eval'd, and the runner hands the new id to the jobs it starts itself.
// trace:STORY-2338 | ai:claude
pub(crate) fn issue_runner_refresh(
    project_root: &Path,
    seat: &str,
    delegable_seats: Vec<String>,
) -> Result<SeatGrant> {
    require_direct_human()?;
    let binding = direct_issue_binding(&presenter_source())?;
    mint_direct(
        project_root,
        seat,
        delegable_seats,
        MAX_GRANT_AGE,
        binding,
        None,
    )
}

/// The body every direct (human-issued) grant shares, `aida role enter` and
/// the inline `agent new` parent alike: the roster check for `principal` →
/// `seat`, the delegable-subset check, the record shape, and the write.
// trace:STORY-2215 | ai:claude
fn mint_direct(
    project_root: &Path,
    seat: &str,
    delegable_seats: Vec<String>,
    lifetime: Duration,
    binding: Vec<String>,
    origin: Option<&str>,
) -> Result<SeatGrant> {
    // trace:TASK-1594 | ai:claude
    let subject = crate::gate::kernel_deps::current_user_id(None);
    let principal = subject.clone();
    let store = issuance_roster_store(project_root, &principal, seat)?;
    let allowed = aida_core::team::TeamRoster::load(&store)
        .seats_for(&principal)
        .unwrap_or_default()
        .into_iter()
        .map(|value| aida_core::team::canonical_role(&value))
        .collect::<std::collections::BTreeSet<_>>();
    let mut delegable_seats = delegable_seats
        .into_iter()
        .map(|seat| aida_core::team::canonical_role(&seat))
        .collect::<Vec<_>>();
    delegable_seats.sort();
    delegable_seats.dedup();
    if delegable_seats.iter().any(|seat| !allowed.contains(seat)) {
        bail!("delegated seats must all be present in the team roster");
    }
    let now = Utc::now();
    let grant = SeatGrant {
        id: Uuid::new_v4().to_string(),
        subject,
        principal,
        session_id: Uuid::new_v4().to_string(),
        seat: seat.to_string(),
        tty_issued_at: now,
        delegable_seats,
        parent_grant_id: None,
        issued_at: now,
        expires_at: now + lifetime,
        revoked_at: None,
        binding,
        origin: origin.map(str::to_string),
        launch_capability: None,
        launch_expiry_cap: None,
        launch_cap_recorded: true,
    };
    write_grant(&grant)?;
    Ok(grant)
}

/// The id of the inline parent THIS process minted, the only inline parent a
/// new child may be derived from: an inline parent is not re-derivable by any
/// later process (a rework round, a re-derivation), which must prompt the
/// human again. Process memory, so an exec'd worker never inherits it.
// trace:STORY-2215 | ai:claude
static INLINE_PARENT_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// STORY-2215: mint the one-time parent grant `aida agent new` offers a human
/// at a terminal with no grant. Same body as `aida role enter <seat>
/// --delegate-seat <child>` ([`mint_direct`]), except:
/// - no key secret: nothing is eval'd, so the grant never reaches the shell;
/// - bound to this launcher process alone, so no other process in the
///   terminal session (the shell included) can present it;
/// - lifetime [`inline_parent_max`] (8h unless configured); children clamp to it.
///
/// The caller must have proven a human keystroke at this terminal.
// trace:STORY-2215 | ai:claude
pub(crate) fn issue_inline_parent(
    project_root: &Path,
    seat: &str,
    child_seat: &str,
) -> Result<SeatGrant> {
    require_direct_human()?;
    let launcher = own_process_token().context(
        "cannot bind the one-time grant: this launcher's process start identity could not be read",
    )?;
    // trace:STORY-2828 | ai:claude
    let lifetime = inline_parent_max(project_root);
    let grant = mint_direct(
        project_root,
        seat,
        vec![child_seat.to_string()],
        lifetime,
        vec![launcher],
        Some(INLINE_ORIGIN),
    )?;
    if INLINE_PARENT_ID.set(grant.id.clone()).is_err() {
        let _ = revoke_by_id(&grant.id);
        bail!("this launcher already minted a one-time grant");
    }
    Ok(grant)
}

/// Whether [`issue_inline_parent`] could mint a `seat` parent delegating
/// `child_seat` and the child could then be derived: the roster lets this
/// user hold both `seat` (the parent) and `child_seat` (the delegation and
/// the child's own check). Read before the human is asked, so a launch that
/// cannot succeed is never offered.
// trace:STORY-2215 | ai:claude
pub(crate) fn inline_parent_roster_allows(
    project_root: &Path,
    seat: &str,
    child_seat: &str,
) -> bool {
    let principal = crate::gate::kernel_deps::current_user_id(None);
    roster_check(project_root, &principal, seat).is_ok()
        && roster_check(project_root, &principal, child_seat).is_ok()
}

/// Whether a new child may be derived from `parent` in this process: always
/// for an ordinary grant; for an inline parent only in the process that
/// minted it.
// trace:STORY-2215 | ai:claude
pub(crate) fn inline_parent_derivable(parent: &SeatGrant, minted_here: Option<&str>) -> bool {
    parent.origin.as_deref() != Some(INLINE_ORIGIN) || minted_here == Some(parent.id.as_str())
}

/// BUG-1934 (SKETCH v2): `aida role adopt-key <id>`: install grant `id`'s
/// secret (read from stdin by the caller) into a fresh session keyring and
/// hand that keyring to the PARENT process, the shell that eval'd `aida role
/// enter`. Only a secret whose digest the grant's binding carries is
/// accepted, and only for a live grant of this user; the key expires with
/// the grant.
// trace:BUG-1934 | ai:claude
pub(crate) fn adopt_key(id: &str, secret: &str) -> Result<()> {
    let secret = secret.trim();
    let grant = read_grant(id)?;
    if grant.subject != crate::gate::kernel_deps::current_user_id(None) {
        bail!(
            "session grant {} was not issued to this user",
            &id[..8.min(id.len())]
        );
    }
    check_lifetime(&grant, Utc::now())
        .map_err(|why| anyhow::anyhow!("cannot adopt the key: {why}"))?;
    if secret.is_empty() || !grant.binding.contains(&key_token(secret.as_bytes())) {
        bail!(
            "that secret does not belong to session grant {}",
            &id[..8.min(id.len())]
        );
    }
    let ttl = (grant.expires_at - Utc::now())
        .num_seconds()
        .clamp(1, u32::MAX as i64) as u32;
    crate::grant_keyring::install_to_parent(id, secret.as_bytes(), ttl)
}

/// BUG-1934: what `aida role enter` binds a grant to: the shell that ran it
/// (its parent) and that shell's POSIX session leader, so every process in
/// that terminal session (an agent started there, its tool calls) can
/// present it and nothing outside the session can. The shell's start
/// identity must read; a leader without one is left out.
// trace:BUG-1934 | ai:claude
pub(crate) fn direct_issue_binding(
    caller: &crate::gate::review_authority::IdentitySource,
) -> Result<Vec<String>> {
    let token = |kind: &str, p: &crate::gate::review_authority::ProcEntry| {
        p.start
            .as_deref()
            .filter(|s| !s.trim().is_empty() && p.pid > 1)
            // BUG-2419: the presenter's namespace-qualified form.
            // trace:BUG-2419 | ai:claude
            .map(|start| {
                crate::gate::review_authority::author_process_token(kind, p.pid, Some(start))
            })
    };
    let shell = caller
        .chain
        .get(1)
        .and_then(|p| token("proc", p))
        .context(
            "cannot bind the grant: the start identity of the shell running `aida role enter` could not be read, so no grant was issued",
        )?;
    let mut binding = vec![shell];
    if let Some(leader) = caller.session_leader.as_ref().and_then(|p| token("sid", p)) {
        if !binding
            .iter()
            .any(|b| crate::gate::review_authority::binding_tokens_match(b, &leader))
        {
            binding.push(leader);
        }
    }
    Ok(binding)
}

/// BUG-1934: a live process `aida role enter --bind-pid` may bind a grant to.
// trace:BUG-1934 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BindTarget {
    pub entry: crate::gate::review_authority::ProcEntry,
    /// Owning uid, when the platform reports one.
    pub uid: Option<u32>,
}

/// Interactive shells `--bind-pid` accepts besides agent harnesses.
const BIND_SHELLS: &[&str] = &[
    "bash", "zsh", "sh", "dash", "fish", "ksh", "mksh", "tcsh", "csh", "nu", "pwsh",
];

/// BUG-1934: the binding token for `--bind-pid <pid>`, or why it is refused.
/// The target must be a live process of the same user, an agent harness or
/// an interactive shell, with a readable start identity, and neither pid 1
/// nor an ancestor of the caller above the caller's own terminal session
/// (an init, session manager, terminal emulator or multiplexer would bind
/// far more than one session).
// trace:BUG-1934 | ai:claude
pub(crate) fn check_bind_target(
    pid: u32,
    target: Option<&BindTarget>,
    caller: &crate::gate::review_authority::IdentitySource,
    caller_uid: Option<u32>,
) -> Result<String> {
    if pid <= 1 {
        bail!("--bind-pid {pid}: refusing to bind a grant to pid {pid}");
    }
    let Some(target) = target.filter(|t| t.entry.pid == pid) else {
        bail!("--bind-pid {pid}: no running process has that pid");
    };
    if caller_uid.is_none() || target.uid != caller_uid {
        bail!("--bind-pid {pid}: the process does not belong to the user entering the role");
    }
    let name = target.entry.name.trim_start_matches('-');
    let is_shell = BIND_SHELLS.contains(&name);
    if !is_shell
        && !crate::gate::review_authority::is_agent_harness(&target.entry.name, &target.entry.cmd)
    {
        bail!(
            "--bind-pid {pid}: `{}` is neither an agent harness (claude, codex, agy, ...) nor a shell",
            target.entry.name
        );
    }
    if let Some(at) = caller.chain.iter().position(|p| p.pid == pid) {
        let leader_at = caller
            .session_leader
            .as_ref()
            .and_then(|l| caller.chain.iter().position(|p| p.pid == l.pid));
        if leader_at.is_none_or(|leader_at| at > leader_at) {
            bail!(
                "--bind-pid {pid}: the process is above this terminal session in your own process tree; name the agent session's harness pid instead"
            );
        }
    }
    target
        .entry
        .start
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        // BUG-2419: the presenter's namespace-qualified form.
        // trace:BUG-2419 | ai:claude
        .map(|start| crate::gate::review_authority::author_process_token("proc", pid, Some(start)))
        .with_context(|| format!("--bind-pid {pid}: the process start identity could not be read"))
}

/// Live probe behind `--bind-pid`: one single-pid refresh, never a table scan.
// trace:BUG-1934 | ai:claude
fn probe_bind_target(pid: u32) -> Option<BindTarget> {
    // Identity evidence comes from the shared coordinate-verified observer.
    // Keep the existing token transport for presenter compatibility.
    // trace:TASK-3366 | ai:codex
    let identity = aida_core::proc_identity::ProcIdentity::capture(pid).ok()?;
    use sysinfo::{ProcessRefreshKind, System, UpdateKind};
    let spid = sysinfo::Pid::from_u32(pid);
    let mut sys = System::new();
    // trace:STORY-4484 | ai:claude — reads /proc/<pid> only; the plural walks all of /proc.
    sys.refresh_process_specifics(
        spid,
        ProcessRefreshKind::new()
            .with_cmd(UpdateKind::Always)
            .with_user(UpdateKind::Always),
    );
    let proc = sys.process(spid)?;
    #[cfg(unix)]
    let uid = proc.user_id().map(|u| **u);
    #[cfg(not(unix))]
    let uid = None;
    if aida_core::proc_identity::observe(&identity, true)
        != aida_core::proc_identity::Verdict::Alive
    {
        return None;
    }
    Some(BindTarget {
        entry: crate::gate::review_authority::ProcEntry {
            pid,
            name: proc.name().to_string(),
            cmd: proc.cmd().to_vec(),
            start: Some(identity.legacy_ticks_start()),
        },
        uid,
    })
}

fn current_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions and cannot fail.
        Some(unsafe { libc::getuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The `aida role enter` command that re-enters `parent_seat` delegating
/// everything it already delegates plus `requested_seat`, so pasting it widens
/// the grant instead of narrowing it to the one requested seat.
// trace:BUG-B6B1278890774EF993D2EBC327862470-052 | ai:claude
pub(crate) fn widen_delegation_command(
    parent_seat: &str,
    delegable_seats: &[String],
    requested_seat: &str,
) -> String {
    let mut seats: Vec<&str> = Vec::new();
    for seat in delegable_seats
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(requested_seat))
    {
        if !seats.contains(&seat) {
            seats.push(seat);
        }
    }
    let mut command = format!("aida role enter {parent_seat}");
    for seat in seats {
        command.push_str(" --delegate-seat ");
        command.push_str(seat);
    }
    command
}

/// Why a launch cannot use the grant it exports as the parent of a child
/// grant. A presenter refusal usually means the launch outlived the shell
/// that holds the grant: a launch started with `&`, `setsid` or `nohup` from a
/// deputy job (or any shell) that then exits is re-parented away from the
/// grant's process, so only launches still running inside that shell may
/// delegate (BUG-2544).
// trace:BUG-2544 | ai:claude
pub(crate) fn parent_grant_refusal(id: &str, reason: &GrantRejection) -> String {
    let short: String = id.chars().take(8).collect();
    let mut message =
        format!("no valid parent seat grant is active: grant {short} is refused because {reason}");
    if matches!(
        reason,
        GrantRejection::PresenterNotBound { .. } | GrantRejection::KeyringUnavailable { .. }
    ) {
        message.push_str(
            ". A launch started in the background (`&`, `setsid`, `nohup`) loses the grant once \
             the shell that holds it exits, as a deputy job does when its script ends; run each \
             launch in the foreground, one after another, or `wait` for background launches \
             before the script exits",
        );
    }
    message
}

/// For a parent grant refused by the roster, say which roster the check read
/// and what it found. The grant verdict folds an unreachable store, a missing
/// roster and a real denial into one sentence, and a launch repeats the check
/// after setup from the root it then runs in, which can be another tree than
/// the one its preflight read. A second read that allows the seat means the
/// first one raced an update of the store (a sibling launch's store sync).
/// Diagnostic only: the refusal stands either way.
// trace:BUG-2544 | ai:claude
fn parent_roster_refusal_detail(project_root: &Path, reason: &GrantRejection) -> Option<String> {
    let (principal, seat) = match reason {
        GrantRejection::RosterDenied { principal, seat } => (principal, seat),
        GrantRejection::Parent(inner) => match inner.as_ref() {
            GrantRejection::RosterDenied { principal, seat } => (principal, seat),
            _ => return None,
        },
        _ => return None,
    };
    let root = project_root.display();
    Some(match roster_check(project_root, principal, seat) {
        Ok(store) => format!(
            ". Read again from `{root}`, the roster at `{}` allows it, so the first read missed the roster's current content (the store was changing at that moment, as it does while another launch syncs it); run the launch again, or start launches one after another",
            roster_path(&store).display()
        ),
        Err(refusal) => format!(
            ". The roster was looked up from `{root}`: {}",
            refusal.describe(&format!("`{principal}` is not allowed the `{seat}` seat"))
        ),
    })
}

/// Read-only launch preflight; issuance repeats this validation after setup.
// trace:TASK-1337 | ai:codex
pub(crate) fn validate_child_delegation(
    project_root: &Path,
    requested_seat: &str,
) -> Result<SeatGrant> {
    // BUG-2544: name why the parent grant failed instead of a bare refusal.
    // trace:BUG-2544 | ai:claude
    // trace:BUG-2544 | ai:codex
    let parent = match grant_check(project_root) {
        GrantCheck::Valid(parent) => parent,
        GrantCheck::Absent => bail!(
            "no valid parent seat grant is active: {GRANT_ENV} is absent; re-enter your role at a terminal before launching children"
        ),
        GrantCheck::Rejected { id, reason, .. } => {
            let message = format!(
                "{}{}",
                parent_grant_refusal(&id, &reason),
                parent_roster_refusal_detail(project_root, &reason).unwrap_or_default()
            );
            return Err(LaunchParentRefused { reason, message }.into());
        }
    };
    if !parent
        .delegable_seats
        .iter()
        .any(|seat| seat == requested_seat)
    {
        // trace:TASK-1597 | ai:claude
        // trace:BUG-B6B1278890774EF993D2EBC327862470-052 | ai:claude — the
        // hint keeps every seat the grant already delegates.
        bail!(
            "the active `{}` grant does not delegate `{requested_seat}` (re-enter the role to include it: `{}`)",
            parent.seat,
            widen_delegation_command(&parent.seat, &parent.delegable_seats, requested_seat)
        );
    }
    // trace:STORY-2215 | ai:claude
    if !inline_parent_derivable(&parent, INLINE_PARENT_ID.get().map(String::as_str)) {
        bail!(
            "the active grant is a one-time grant another `aida agent new` minted for its own launch; it cannot launch a new child. Run `aida agent new` again at your terminal"
        );
    }
    // trace:BUG-2200 | ai:claude
    // trace:TASK-1953, TASK-2054 | ai:claude — the refusal names the roster file read.
    // trace:TASK-2072, TASK-1667 | ai:claude
    roster_check(project_root, &parent.principal, requested_seat).map_err(
        |refusal| match refusal {
            unreachable @ RosterRefusal::Unreachable { .. } => anyhow::anyhow!(
                "cannot check child seat `{requested_seat}`: {}",
                unreachable.describe("")
            ),
            denied => anyhow::anyhow!(
                "{}",
                denied.describe(&format!(
                    "requested child seat `{requested_seat}` is no longer allowed"
                ))
            ),
        },
    )?;
    Ok(parent)
}

/// A child grant could not be minted: the launcher's grant is missing,
/// expired, or does not delegate the seat. No child was launched with it, so
/// a launcher that already took a lease for that child can release it.
/// Displays exactly as the refusal it wraps.
// trace:TASK-1955 | ai:claude (advisor comment 35)
#[derive(Debug)]
pub(crate) struct ChildGrantRefused(pub(crate) anyhow::Error);

impl std::fmt::Display for ChildGrantRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for ChildGrantRefused {}

impl ChildGrantRefused {
    /// Whether `err`'s chain carries a [`ChildGrantRefused`].
    pub(crate) fn is_in(err: &anyhow::Error) -> bool {
        err.chain().any(|cause| cause.is::<ChildGrantRefused>())
    }

    // trace:BUG-2653 | ai:codex
    pub(crate) fn is_parent_expired(err: &anyhow::Error) -> bool {
        err.chain()
            .filter_map(|cause| cause.downcast_ref::<Self>())
            .filter_map(|refusal| refusal.0.downcast_ref::<LaunchParentRefused>())
            .any(|refusal| refusal.reason.expired_at().is_some())
    }
}

#[cfg(test)]
pub(crate) fn issue_child(
    project_root: &Path,
    requested_seat: &str,
    child_subject: &str,
) -> Result<SeatGrant> {
    issue_child_for(project_root, requested_seat, child_subject, false)
}

/// Resolve an explicit narrowing against the validated parent's authority.
/// Empty input means inherit for delegator seats; worker seats never delegate.
// trace:BUG-2467 | ai:codex
fn child_delegable_seats(
    parent: &SeatGrant,
    requested_seat: &str,
    seats: &[String],
) -> Result<Vec<String>> {
    if !matches!(requested_seat, "advisor" | "integrator") {
        anyhow::ensure!(
            seats.is_empty(),
            "--delegate-seat requires an advisor or integrator child"
        );
        return Ok(Vec::new());
    }
    if seats.is_empty() {
        return Ok(parent.delegable_seats.clone());
    }
    let mut selected = Vec::new();
    for seat in seats {
        let seat = aida_core::team::canonical_role(seat.trim());
        anyhow::ensure!(
            parent.delegable_seats.contains(&seat),
            "the active `{}` grant does not delegate `{seat}` (re-enter the role to include it: `{}`)",
            parent.seat,
            widen_delegation_command(&parent.seat, &parent.delegable_seats, &seat)
        );
        selected.push(seat);
    }
    selected.sort();
    selected.dedup();
    Ok(selected)
}

// trace:BUG-2467 | ai:codex
pub(crate) fn validate_launch_delegable_seats(
    project_root: &Path,
    role: Option<&str>,
    seats: &[String],
) -> Result<()> {
    if seats.is_empty() {
        return Ok(());
    }
    let role = role.context("--delegate-seat requires an advisor or integrator child")?;
    let seat = aida_core::team::canonical_role(role);
    let parent = validate_child_delegation(project_root, &seat)?;
    child_delegable_seats(&parent, &seat, seats)?;
    Ok(())
}

// trace:BUG-2467 | ai:codex
pub(crate) fn issue_launch_child_with_delegation(
    project_root: &Path,
    requested_seat: &str,
    child_subject: &str,
    contained: bool,
    seats: &[String],
) -> Result<SeatGrant> {
    let parent = validate_child_delegation(project_root, requested_seat)
        .map_err(|refusal| anyhow::Error::new(ChildGrantRefused(refusal)))?;
    issue_child_from_with_delegation(parent, requested_seat, child_subject, contained, seats)
}

/// STORY-2254: the one-use authority a detached Codex launch carries from the
/// gate's issuance of its own child grant to the single acceptance that binds
/// that grant to the actual worker process. Not `Clone`: it moves from the
/// dispatcher, over the supervisor's private inherited control channel, into
/// [`accept_detached_launch_child`], which consumes it. A journal, an
/// environment selector, a known grant id or a copied receipt is never this
/// capability: the grant record holds only its digest.
// trace:STORY-2254 | ai:claude
#[derive(Debug)]
pub(crate) struct DetachedLaunchCapability {
    inner: DetachedLaunchTransfer,
    /// `proc:` token of the supervisor that received the capability from its
    /// issuer (set only by [`DetachedLaunchCapability::receive`]).
    supervisor: Option<String>,
}

/// The wire form of a [`DetachedLaunchCapability`], for the ONE transfer over
/// a private inherited descriptor. Never written to a file, env or argv.
// trace:STORY-2254 | ai:claude
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DetachedLaunchTransfer {
    grant_id: String,
    parent_grant_id: String,
    seat: String,
    subject: String,
    project_root: PathBuf,
    attempt: String,
    scope: String,
    /// `proc:` token of the process that minted the grant (the dispatcher).
    issuer: String,
    nonce: String,
}

fn launch_capability_digest(nonce: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(nonce.as_bytes()))
}

impl DetachedLaunchCapability {
    pub(crate) fn grant_id(&self) -> &str {
        &self.inner.grant_id
    }
    pub(crate) fn attempt(&self) -> &str {
        &self.inner.attempt
    }
    /// Hand the capability over for its one transfer. Consumes it.
    pub(crate) fn into_transfer(self) -> DetachedLaunchTransfer {
        self.inner
    }
    /// The supervisor's receipt of the transferred capability. Proves the
    /// first lineage link: the process that sent it (this process's live
    /// parent) is exactly the issuer the grant was minted under. A parent
    /// that already exited (re-parented to init/a subreaper) cannot be
    /// proven, so the launch aborts before any worker can run.
    /// Test-only: the capability as an in-process supervisor holds it after
    /// [`Self::receive`] (whose parent-link proof needs a real dispatcher →
    /// supervisor process pair). Every acceptance check still applies.
    #[cfg(test)]
    pub(crate) fn received_in_process_for_test(transfer: DetachedLaunchTransfer) -> Self {
        Self {
            inner: transfer,
            supervisor: own_process_token(),
        }
    }
    pub(crate) fn receive(transfer: DetachedLaunchTransfer) -> Result<Self> {
        #[cfg(unix)]
        let parent = std::os::unix::process::parent_id();
        #[cfg(not(unix))]
        let parent = 0u32;
        let parent_token = pid_binding_token(parent)
            .context("detached launch: the issuing launcher's start identity could not be read")?;
        anyhow::ensure!(
            parent_token == transfer.issuer,
            "detached launch: this supervisor's parent is not the launcher that issued the grant (it exited or the capability was replayed); no worker was started"
        );
        let me = own_process_token()
            .context("detached launch: this supervisor's start identity could not be read")?;
        Ok(Self {
            inner: transfer,
            supervisor: Some(me),
        })
    }
}

/// STORY-2254: mint the detached worker's OWN child grant and capture the
/// one-use capability for it, in one gate-owned step. The parent is validated
/// exactly as [`crate::launch::issue_launch_child`] validates it (delegation, roster,
/// inline-parent rule) and the grant is minted by the same core: worker seats
/// cannot delegate, expiry bounded by the parent, keyring key installed
/// before the worker exists. `require_key` makes a keyring failure a refusal:
/// a native-sandboxed worker's tool shells can present the grant only by its
/// key, even though native is not AIDA containment.
// trace:STORY-2254 | ai:claude
pub(crate) fn issue_detached_launch_child(
    project_root: &Path,
    requested_seat: &str,
    child_subject: &str,
    require_key: bool,
    attempt: &str,
    scope: &str,
    seats: &[String],
) -> Result<(SeatGrant, DetachedLaunchCapability)> {
    let issuer = own_process_token().context(
        "cannot issue a detached launch grant: this launcher's start identity could not be read",
    )?;
    // trace:BUG-2467 | ai:codex — detached grants honour explicit narrowing.
    let grant = issue_launch_child_with_delegation(
        project_root,
        requested_seat,
        child_subject,
        require_key,
        seats,
    )?;
    if require_key && !has_key_binding(&grant) {
        let _ = revoke_by_id(&grant.id);
        return Err(anyhow::Error::new(ChildGrantRefused(anyhow::anyhow!(
            "cannot launch the detached `{requested_seat}` worker: its grant key could not be put in a session keyring, so its sandboxed tool shells could not present the grant"
        ))));
    }
    let nonce = new_key_secret();
    let digest = launch_capability_digest(&nonce);
    let stamped = update_grant(
        &grant.id,
        |g| {
            if g.launch_capability.as_deref() == Some(digest.as_str()) {
                return false;
            }
            g.launch_capability = Some(digest.clone());
            true
        },
        |g| g.launch_capability.as_deref() == Some(digest.as_str()),
    );
    let parent_grant_id = grant.parent_grant_id.clone().unwrap_or_default();
    if let Err(error) = stamped.and_then(|_| {
        anyhow::ensure!(!parent_grant_id.is_empty(), "child grant has no parent");
        Ok(())
    }) {
        let _ = revoke_by_id(&grant.id);
        return Err(error.context("cannot record the detached launch capability on its grant"));
    }
    let capability = DetachedLaunchCapability {
        inner: DetachedLaunchTransfer {
            grant_id: grant.id.clone(),
            parent_grant_id,
            seat: requested_seat.to_string(),
            subject: child_subject.to_string(),
            project_root: project_root.to_path_buf(),
            attempt: attempt.to_string(),
            scope: scope.to_string(),
            issuer,
            nonce,
        },
        supervisor: None,
    };
    let grant = read_grant(&grant.id)?;
    Ok((grant, capability))
}

/// STORY-2254: the ONE sanctioned binding of a detached launch's own child
/// grant to its actual worker. Consumes the capability. Refuses unless:
/// the capability was received by this very process from its issuer
/// ([`DetachedLaunchCapability::receive`]); the worker is this process's own
/// child with exactly `worker_start` (no PID reuse); the grant is the one
/// issued for this attempt, still carries its unconsumed capability digest
/// and its issuer binding, is unrevoked and unexpired; and the parent grant
/// is unrevoked, unexpired and its principal still holds the seat on the
/// roster. The digest is cleared in the same locked write that adds the
/// worker's binding, so a second acceptance is refused.
// trace:STORY-2254 | ai:claude
pub(crate) fn accept_detached_launch_child(
    capability: DetachedLaunchCapability,
    project_root: &Path,
    worker_pid: u32,
    worker_start: &str,
) -> Result<()> {
    let DetachedLaunchCapability { inner, supervisor } = capability;
    let supervisor =
        supervisor.context("detached launch capability was not received by a supervisor")?;
    anyhow::ensure!(
        own_process_token().as_deref() == Some(supervisor.as_str()),
        "detached launch capability belongs to another supervisor process"
    );
    anyhow::ensure!(
        inner.project_root == project_root,
        "detached launch capability was issued for another project"
    );
    anyhow::ensure!(
        worker_pid != std::process::id() && !worker_start.is_empty(),
        "detached launch: refusing to bind the supervisor itself or a worker without start identity"
    );
    anyhow::ensure!(
        crate::agent_registry::parent_pid_of(worker_pid) == Some(std::process::id()),
        "detached launch: process {worker_pid} is not this supervisor's own child"
    );
    let token = pid_binding_token(worker_pid)
        .context("detached launch: the worker's start identity could not be read")?;
    // Both sides qualified alike: `pid_binding_token` qualifies with this
    // process's pid namespace, so a plain token here would never match
    // inside a non-host namespace.
    // trace:TASK-2799 | ai:claude
    anyhow::ensure!(
        token
            == crate::gate::review_authority::author_process_token(
                "proc",
                worker_pid,
                Some(worker_start)
            ),
        "detached launch: process {worker_pid} is no longer the worker that was spawned (start identity changed)"
    );
    let now = Utc::now();
    let parent = read_grant(&inner.parent_grant_id)
        .context("detached launch: the parent grant is missing or unreadable")?;
    anyhow::ensure!(
        parent.revoked_at.is_none() && parent.expires_at > now,
        "detached launch: the parent grant was revoked or expired"
    );
    roster_check(project_root, &parent.principal, &inner.seat).map_err(|refusal| {
        anyhow::anyhow!(
            "{}",
            refusal.describe(&format!(
                "detached `{}` worker seat is no longer allowed",
                inner.seat
            ))
        )
    })?;
    let digest = launch_capability_digest(&inner.nonce);
    let refusal = std::cell::RefCell::new(None::<String>);
    let applied = update_grant(
        &inner.grant_id,
        |grant| {
            let why = if grant.seat != inner.seat || grant.subject != inner.subject {
                Some("its seat or subject changed")
            } else if grant.parent_grant_id.as_deref() != Some(inner.parent_grant_id.as_str()) {
                Some("it is not a child of the validated parent")
            } else if grant.revoked_at.is_some() || grant.expires_at <= Utc::now() {
                Some("it was revoked or expired")
            } else if grant.launch_capability.as_deref() != Some(digest.as_str()) {
                Some("it was already accepted or was not issued for this launch")
            } else if !grant.binding.iter().any(|b| b == &inner.issuer) {
                Some("it is not bound to its issuing launcher")
            } else {
                None
            };
            if let Some(why) = why {
                *refusal.borrow_mut() = Some(why.to_string());
                return false;
            }
            grant.launch_capability = None;
            if !grant.binding.contains(&token) {
                grant.binding.push(token.clone());
            }
            true
        },
        |grant| grant.launch_capability.is_none() && grant.binding.contains(&token),
    )?;
    if let Some(why) = refusal.into_inner() {
        bail!(
            "detached launch: refusing to bind grant {}: {why}",
            inner.grant_id
        );
    }
    anyhow::ensure!(
        applied,
        "detached launch: the worker binding was not applied"
    );
    Ok(())
}

/// Refuse a contained `seat` launch whose grant key this launcher could not
/// put in a session keyring, BEFORE the launch spends anything (a review, or
/// the reset of the prior round's verdict). Probes with a throwaway key that
/// is invalidated at once; the real issue re-checks the same condition.
// trace:BUG-b6b1278890774ef993d2ebc327862470-045 | ai:claude
pub(crate) fn preflight_sandboxed_child_key(seat: &str) -> Result<()> {
    let probe = format!("probe-{}", Uuid::new_v4());
    match crate::grant_keyring::install(&probe, new_key_secret().as_bytes(), 1) {
        Ok(()) => {
            crate::grant_keyring::invalidate(&probe);
            Ok(())
        }
        // A quota refusal is a child-grant refusal too, so a refused review
        // launch releases its lease. trace:TASK-b6b1278890774ef993d2ebc327862470-144 | ai:claude
        Err(e) if e.quota_exhausted() => Err(key_quota_child_refusal(seat, &e)),
        Err(e) => {
            match sandboxed_child_key_refusal(seat, &e, crate::grant_keyring::available(), true) {
                Some(refusal) => Err(anyhow::Error::new(ChildGrantRefused(anyhow::anyhow!(
                    refusal
                )))),
                None => Ok(()),
            }
        }
    }
}

// Authority core for launch::issue_launch_child and gate-owned capability /
// headless flows. Gate kernels call the core directly, never back up through
// the launch facade; delegation and keyring validation remain identical.
// trace:STORY-2326 | ai:codex
pub(crate) fn issue_child_for(
    project_root: &Path,
    requested_seat: &str,
    child_subject: &str,
    sandboxed: bool,
) -> Result<SeatGrant> {
    // trace:TASK-1955 | ai:claude (advisor comment 35)
    let parent = validate_child_delegation(project_root, requested_seat)
        .map_err(|refusal| anyhow::Error::new(ChildGrantRefused(refusal)))?;
    issue_child_from(parent, requested_seat, child_subject, sandboxed)
}

/// Mint a child of an already-validated `parent`. The env-reading entry
/// points above validate the parent first; this takes it explicitly.
// trace:STORY-2215 | ai:claude
pub(crate) fn issue_child_from(
    parent: SeatGrant,
    requested_seat: &str,
    child_subject: &str,
    sandboxed: bool,
) -> Result<SeatGrant> {
    issue_child_from_with_delegation(parent, requested_seat, child_subject, sandboxed, &[])
}

// trace:BUG-2467 | ai:codex
fn issue_child_from_with_delegation(
    parent: SeatGrant,
    requested_seat: &str,
    child_subject: &str,
    sandboxed: bool,
    seats: &[String],
) -> Result<SeatGrant> {
    let delegable_seats = child_delegable_seats(&parent, requested_seat, seats)
        .map_err(|refusal| anyhow::Error::new(ChildGrantRefused(refusal)))?;
    // BUG-1934: a child grant is bound to the launcher minting it. An exec'd
    // worker keeps this pid and start; a spawned worker descends from it; a
    // detached worker is stamped with [`bind_grant_to_pid`] after spawn.
    // trace:BUG-1934 | ai:claude
    let launcher = own_process_token().context(
        "cannot bind the child grant: this launcher's process start identity could not be read",
    )?;
    let now = Utc::now();
    let id = Uuid::new_v4().to_string();
    // SKETCH v2: the launcher's session keyring holds the child's key before
    // it spawns or execs the worker, so the worker and its sandboxed tool
    // calls inherit it. When the keyring is unavailable the grant keeps only
    // its process binding (a sandboxed worker is then refused, never
    // allowed: C5). trace:BUG-1934 | ai:claude
    let secret = new_key_secret();
    let ttl = (parent.expires_at - now)
        .num_seconds()
        .clamp(1, u32::MAX as i64) as u32;
    let mut binding = vec![launcher];
    match crate::grant_keyring::install(&id, secret.as_bytes(), ttl) {
        Ok(()) => binding.push(key_token(secret.as_bytes())),
        // TASK-2195 (round 3): never discard a keyring failure. Quota
        // exhaustion refuses the launch: a proc-only child could never be
        // presented by a sandboxed worker. Any other failure is named.
        // trace:BUG-1934 | ai:claude
        // No grant is written on this path, so it is a [`ChildGrantRefused`]
        // like the delegation and ELOOP refusals.
        // trace:TASK-b6b1278890774ef993d2ebc327862470-144 | ai:claude
        Err(e) if e.quota_exhausted() => return Err(key_quota_child_refusal(requested_seat, &e)),
        Err(e) => {
            let keyring_available = crate::grant_keyring::available();
            // trace:BUG-b6b1278890774ef993d2ebc327862470-045 | ai:claude
            if let Some(refusal) =
                sandboxed_child_key_refusal(requested_seat, &e, keyring_available, sandboxed)
            {
                return Err(anyhow::Error::new(ChildGrantRefused(anyhow::anyhow!(
                    refusal
                ))));
            }
            if let Some(warning) = proc_only_child_warning(requested_seat, &e, keyring_available) {
                eprintln!("{warning}");
            }
        }
    }
    let grant = SeatGrant {
        id,
        principal: parent.principal,
        subject: child_subject.to_string(),
        session_id: Uuid::new_v4().to_string(),
        seat: requested_seat.to_string(),
        tty_issued_at: parent.tty_issued_at,
        delegable_seats,
        parent_grant_id: Some(parent.id),
        issued_at: now,
        expires_at: parent.expires_at,
        revoked_at: None,
        binding,
        origin: None,
        launch_capability: None,
        launch_expiry_cap: None,
        launch_cap_recorded: true,
    };
    write_grant(&grant)?;
    Ok(grant)
}

/// The warning for a child grant that keeps only its process binding. `None`
/// where the keyring is structurally unavailable (off Linux, or refused by
/// the kernel): every launch there is proc-only, so a per-launch warning is
/// noise (TASK-2212).
// trace:TASK-1955 | ai:claude (TASK-2212)
pub(crate) fn proc_only_child_warning(
    seat: &str,
    err: &crate::grant_keyring::InstallError,
    keyring_available: bool,
) -> Option<String> {
    keyring_available.then(|| {
        format!(
            "Warning: the child `{seat}` grant is bound to this launcher's process only: {err}. A worker whose tool calls run in a sandbox cannot present it"
        )
    })
}

/// Why a sandboxed worker's launch is refused when its child grant could not
/// get a keyring key. `None` when the worker is not sandboxed, or where the
/// keyring is structurally unavailable (off Linux, or refused by the kernel):
/// there every child is proc-only and refusing would block every launch.
// trace:BUG-b6b1278890774ef993d2ebc327862470-045 | ai:claude
pub(crate) fn sandboxed_child_key_refusal(
    seat: &str,
    err: &crate::grant_keyring::InstallError,
    keyring_available: bool,
    sandboxed: bool,
) -> Option<String> {
    (sandboxed && keyring_available).then(|| {
        format!(
            "cannot launch the contained `{seat}` worker: its grant key could not be put in a session keyring ({err}), so its sandboxed tool calls could not present the grant and its verdict would be refused. Launch it from a terminal that entered your role (`eval \"$(aida role enter <role>)\"`) rather than from inside another agent's sandbox"
        )
    })
}

/// TASK-2195: why a child launch is refused when the kernel key quota is
/// exhausted, and how to free it.
// trace:BUG-1934 | ai:claude
pub(crate) fn key_quota_refusal(seat: &str, err: &crate::grant_keyring::InstallError) -> String {
    format!(
        "cannot launch the `{seat}` worker: its grant key does not fit in your kernel key quota ({err}; kernel.keys.maxkeys / kernel.keys.maxbytes). A worker without the key is refused in a sandbox. End stale role sessions and launchers (`eval \"$(aida role end)\"`), or raise the quota (`sudo sysctl kernel.keys.maxkeys=<n> kernel.keys.maxbytes=<n>`), then launch again"
    )
}

/// [`key_quota_refusal`] as a [`ChildGrantRefused`]: no child grant was
/// minted, so a launcher holding a lease for the child can release it.
// trace:TASK-b6b1278890774ef993d2ebc327862470-144 | ai:claude
fn key_quota_child_refusal(seat: &str, err: &crate::grant_keyring::InstallError) -> anyhow::Error {
    anyhow::Error::new(ChildGrantRefused(anyhow::anyhow!(
        "{}",
        key_quota_refusal(seat, err)
    )))
}

/// BUG-2139: the seats that confer nothing a grant gates — the implementer
/// baseline and the lower-privilege stakeholder personas. ONE list, read by
/// both the statusline classification ([`classify_role_display`]) and the
/// headless-child baseline fallback ([`preflight_headless_child`]), so the two
/// can never disagree about which seats are safe to run ungranted.
// trace:BUG-2139 | ai:claude
pub(crate) const BASELINE_SEATS: &[&str] = &["implementer", "guest", "requester"];

/// Whether `seat` (any spelling) is one of [`BASELINE_SEATS`].
// trace:BUG-2139 | ai:claude
pub(crate) fn is_baseline_seat(seat: &str) -> bool {
    let seat = aida_core::team::canonical_role(seat.trim());
    BASELINE_SEATS.contains(&seat.as_str())
}

/// BUG-1934: `--bg` hands the session to the agent's own background daemon,
/// which this launcher never parents and whose pid it never learns, so a seat
/// grant cannot be bound to the session. A baseline seat (implementer, ...)
/// runs ungranted; any other seat is refused before launch rather than
/// started with a grant every gated command would reject.
// STORY-1888: seat-authority gate code, so it lives on the mandate floor.
// trace:BUG-1934 | ai:claude
// trace:STORY-1888 | ai:claude
pub(crate) fn bg_seat_refusal(role: &str) -> Result<()> {
    let seat = crate::gate::dispatch_deps::canonical_role_name(role);
    if is_baseline_seat(&seat) {
        return Ok(());
    }
    anyhow::bail!(
        "`--bg` cannot launch a `{seat}` session: it runs under the agent's background daemon, outside this launcher's process tree, so its seat grant cannot be bound to it. Launch it without `--bg` from a terminal that entered the role (`eval \"$(aida role enter {seat})\"`); `--bind-pid` would serve only its unsandboxed hooks and MCP server, not its tool calls"
    )
}

/// BUG-2139: the authority a fresh headless queue-work child will run with.
/// It never inherits the launcher's grant.
// trace:BUG-2139 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeadlessChildAuthority {
    /// The launcher's grant delegates the seat; a child grant is minted.
    Delegated,
    /// The launcher cannot delegate a BASELINE seat; the child runs with
    /// `AIDA_SESSION_GRANT=""` (baseline authority only). `cause` says why.
    Baseline { cause: String },
}

/// BUG-2139: read-only preflight for a fresh headless child in `seat`. A seat
/// the launcher's grant delegates is [`HeadlessChildAuthority::Delegated`]. A
/// baseline seat it cannot delegate (no grant, or a grant that does not
/// delegate it) falls back to [`HeadlessChildAuthority::Baseline`]. Every other
/// seat (reviewer, advisor, integrator, ...) fails closed.
// trace:BUG-2139 | ai:claude
pub(crate) fn preflight_headless_child(
    project_root: &Path,
    seat: &str,
) -> Result<HeadlessChildAuthority> {
    let seat = aida_core::team::canonical_role(seat.trim());
    match validate_child_delegation(project_root, &seat) {
        Ok(_) => Ok(HeadlessChildAuthority::Delegated),
        Err(cause) if is_baseline_seat(&seat) => Ok(HeadlessChildAuthority::Baseline {
            cause: format!("{cause:#}"),
        }),
        Err(cause) => Err(cause),
    }
}

/// BUG-2139: the grant a fresh headless child was launched with.
// trace:BUG-2139 | ai:claude
#[derive(Debug, Clone)]
pub(crate) enum HeadlessChildGrant {
    /// A child grant minted for this launch (seat = routed role,
    /// `delegable_seats` empty, parent = the launcher's grant).
    Issued(SeatGrant),
    /// No grant: the child runs at baseline authority. `cause` says why the
    /// launcher could not delegate the seat.
    Baseline { cause: String },
}

impl HeadlessChildGrant {
    /// The value the child's `AIDA_SESSION_GRANT` is set to — ALWAYS set,
    /// never inherited: the minted id, or `""` for a baseline child.
    pub(crate) fn env_value(&self) -> &str {
        match self {
            Self::Issued(grant) => &grant.id,
            Self::Baseline { .. } => "",
        }
    }

    /// The minted grant id, if any.
    pub(crate) fn id(&self) -> Option<&str> {
        match self {
            Self::Issued(grant) => Some(&grant.id),
            Self::Baseline { .. } => None,
        }
    }
}

/// BUG-2139: mint the authority for a fresh headless child in `seat`.
/// [`preflight_headless_child`] decides; a delegated seat goes through
/// [`issue_child_for`], which re-validates, so a roster edit or a parent
/// revoked between preflight and launch still fails closed, and a `contained`
/// child whose key the keyring could not hold is refused before it spawns.
// trace:BUG-2139 | ai:claude
// trace:TASK-b6b1278890774ef993d2ebc327862470-144 | ai:claude
pub(crate) fn issue_headless_child(
    project_root: &Path,
    seat: &str,
    child_subject: &str,
    contained: bool,
) -> Result<HeadlessChildGrant> {
    let seat = aida_core::team::canonical_role(seat.trim());
    // trace:TASK-1955 | ai:claude (advisor comment 35)
    let authority = preflight_headless_child(project_root, &seat)
        .map_err(|refusal| anyhow::Error::new(ChildGrantRefused(refusal)))?;
    match authority {
        HeadlessChildAuthority::Delegated => Ok(HeadlessChildGrant::Issued(issue_child_for(
            project_root,
            &seat,
            child_subject,
            contained,
        )?)),
        HeadlessChildAuthority::Baseline { cause } => Ok(HeadlessChildGrant::Baseline { cause }),
    }
}

pub(crate) fn revoke_current() -> Result<bool> {
    let Some(id) = std::env::var(GRANT_ENV).ok() else {
        return Ok(false);
    };
    revoke_by_id(&id)
}

/// Revoke grant `id` now. `Ok(false)` when it does not exist or is already
/// revoked. BUG-2139: a headless child's grant is revoked this way when the
/// child exits and when its lease ends or is reaped.
// trace:BUG-2139 | ai:claude
pub(crate) fn revoke_by_id(id: &str) -> Result<bool> {
    if read_grant(id).is_err() {
        return Ok(false);
    }
    // BUG-1934 v2 C2: a revoked grant's session key is invalidated too,
    // wherever this process can reach it (the role shell re-entering or
    // exiting, a launcher ending its worker). trace:BUG-1934 | ai:claude
    crate::grant_keyring::invalidate(id);
    // BUG-1934: under the record lock, so a concurrent pid stamp cannot
    // write back a pre-revocation copy. trace:BUG-1934 | ai:claude
    let revoked = update_grant(
        id,
        |grant| {
            if grant.revoked_at.is_some() {
                return false;
            }
            grant.revoked_at = Some(Utc::now());
            true
        },
        |grant| grant.revoked_at.is_some(),
    )?;
    // Round 2: the revoked grant's lock (and any expired grant's) is
    // removed. trace:BUG-1934 | ai:claude
    sweep_grant_locks(Utc::now());
    Ok(revoked)
}

/// Only shorten a delegated grant minted by this launcher. Preserve every other
/// field under the existing stamp/revocation lock. Direct session grants stay
/// unchanged: their contained lane is bounded by the effective credential TTL.
// trace:BUG-2486 | ai:codex
pub(crate) fn cap_launch_child_expiry(id: &str, deadline: i64) -> Result<()> {
    let at = DateTime::<Utc>::from_timestamp(deadline, 0).context("invalid child deadline")?;
    anyhow::ensure!(at > Utc::now(), "child grant deadline is already expired");
    let grant = read_grant(id)?;
    // A direct session grant is not owned by this launch. The caller supplies
    // the credential-capped TTL to the lane without changing session authority.
    if grant.parent_grant_id.is_none() {
        return Ok(());
    }
    let launcher = own_process_token().context("launcher identity unavailable")?;
    let eligible = |g: &SeatGrant| {
        g.parent_grant_id.is_some()
            && g.binding.contains(&launcher)
            && g.revoked_at.is_none()
            && g.expires_at > Utc::now()
    };
    // TASK-3820: record the credential deadline on every eligible delegated
    // child under its record lock, even when its expiry is already shorter
    // (an ample credential): a later mandate renewal must never extend it
    // past the deadline. The expiry itself only ever shrinks.
    // trace:TASK-3820 | ai:claude
    let capped = |g: &SeatGrant| g.expires_at <= at && g.launch_expiry_cap.is_some_and(|c| c <= at);
    update_grant(
        id,
        |g| {
            if !eligible(g) || capped(g) {
                return false;
            }
            g.expires_at = g.expires_at.min(at);
            g.launch_expiry_cap = Some(g.launch_expiry_cap.map_or(at, |c| c.min(at)));
            true
        },
        capped,
    )?;
    let current = read_grant(id)?;
    if !eligible(&current) && current.expires_at <= at {
        // Not this launcher's live child, but it cannot outlive the
        // credential either: nothing of this launch's to record.
        return Ok(());
    }
    anyhow::ensure!(
        eligible(&current) && capped(&current),
        "cannot cap ChatGPT child grant: requires this launcher's live delegated grant"
    );
    Ok(())
}

/// BUG-1934 (C4): bind grant `id` to live process `pid` as well: a launcher
/// stamps the worker it detached (setsid, nohup, a new terminal), which no
/// longer descends from the launcher the grant was minted bound to. Locked
/// and re-verified ([`update_grant`]), so concurrent stamps on one grant
/// all land. Fails when `pid`'s start identity cannot be read: the worker
/// then stays unbound and is refused, never silently trusted.
// trace:BUG-1934 | ai:claude
pub(crate) fn bind_grant_to_pid(id: &str, pid: u32) -> Result<()> {
    bind_pid_until(id, pid, None)
}

fn bind_pid_until(id: &str, pid: u32, deadline: Option<std::time::Instant>) -> Result<()> {
    let token = pid_binding_token(pid).with_context(|| {
        format!("cannot bind session grant to process {pid}: its start identity could not be read")
    })?;
    bind_token_until(id, &token, deadline)
}

/// TASK-2708: bind a launch child's grant (minted by [`issue_child_for`])
/// to the worker an AIDA containment wrapper started. The wrapper re-parents
/// the vendor under bubblewrap, so the worker named in the containment
/// receipt is no longer the launcher's direct descendant; this is the same
/// post-spawn stamp a detached worker gets ([`bind_grant_to_pid`]), kept in
/// this module so grant binding has one owner. The pid comes only from an
/// accepted receipt: an unaccepted receipt binds nothing and is refused, so a
/// caller cannot bind a grant to a pid it merely asserts. An empty `grant_id`
/// (a launch that holds no child grant) binds nothing.
// trace:TASK-2708 | ai:claude
pub(crate) fn bind_contained_launch_worker(
    grant_id: &str,
    receipt: &crate::gate::kernel_deps::ContainmentReceipt,
) -> Result<()> {
    bind_contained_launch_worker_until(grant_id, receipt, None)
}

/// Apply the caller's absolute lock deadline on every grant update attempt.
pub fn bind_contained_launch_worker_until(
    grant_id: &str,
    receipt: &crate::gate::kernel_deps::ContainmentReceipt,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    anyhow::ensure!(
        receipt.is_accepted(),
        "refusing to bind a session grant to a contained worker: its containment receipt was not accepted"
    );
    // trace:TASK-3225 | ai:codex — baseline compatibility cannot authorize a service.
    anyhow::ensure!(
        !receipt.requires_store_service() || !grant_id.is_empty(),
        "store service requires a nonempty grant binding"
    );
    if grant_id.is_empty() {
        return Ok(());
    }
    bind_pid_until(grant_id, receipt.worker_pid(), deadline)
}

/// Token-level core of [`bind_grant_to_pid`].
// trace:BUG-1934 | ai:claude
#[cfg(test)]
pub(crate) fn bind_grant_token(id: &str, token: &str) -> Result<()> {
    bind_token_until(id, token, None)
}

fn bind_token_until(id: &str, token: &str, deadline: Option<std::time::Instant>) -> Result<()> {
    update_grant_until(
        id,
        deadline,
        read_grant,
        Instant::now,
        |grant| {
            if grant.binding.iter().any(|b| b == token) {
                return false;
            }
            grant.binding.push(token.to_string());
            true
        },
        |grant| grant.binding.iter().any(|b| b == token),
    )?;
    Ok(())
}

/// BUG-1918: did grant `id` authorize seat `seat` at instant `at`? Re-read
/// from the grant store — never trusted from a recorded copy. The grant (and
/// its parent, for a delegated child) must exist, carry exactly that seat,
/// have been issued before `at`, not expired or been revoked by `at`, and the
/// seat must still be allowed by the roster. An implementer seat never
/// authorizes an approval.
///
/// BUG-1934: `presented_by` is what the recorder carried for the grant's
/// binding (an attestation's `grant_binding`, the advisor turn stamp's
/// binding): it must strictly match the grant's own binding, so an unbound
/// grant, or one presented outside its process tree, authorizes nothing.
// trace:BUG-1918 | ai:claude
///
/// Grant and ancestors are read from the live store only, so this also
/// answers "valid now". For an approval on record:
/// [`recorded_approval_authorized`].
// trace:BUG-1934 | ai:claude
pub(crate) fn grant_authorized_at(
    project_root: &Path,
    id: &str,
    seat: &str,
    at: DateTime<Utc>,
    presented_by: &[String],
) -> bool {
    authorized_at(project_root, id, seat, at, presented_by, read_grant)
}

/// STORY-4458: [`grant_authorized_at`] for an approval ON RECORD, at its
/// recorded instant: a grant put away since then is still evidence. Never
/// for a question about now.
// trace:STORY-4458 | ai:claude
pub(crate) fn recorded_approval_authorized(
    project_root: &Path,
    id: &str,
    seat: &str,
    at: DateTime<Utc>,
    presented_by: &[String],
) -> bool {
    authorized_at(
        project_root,
        id,
        seat,
        at,
        presented_by,
        read_grant_evidence,
    )
}

fn authorized_at(
    project_root: &Path,
    id: &str,
    seat: &str,
    at: DateTime<Utc>,
    presented_by: &[String],
    read: fn(&str) -> Result<SeatGrant>,
) -> bool {
    let seat = aida_core::team::canonical_role(seat.trim());
    if seat.is_empty() || seat == "implementer" {
        return false;
    }
    let valid_at = |g: &SeatGrant| {
        g.issued_at <= at
            && at < g.expires_at
            && g.revoked_at.is_none_or(|r| r > at)
            // trace:TASK-3119 | ai:codex — recorded authority uses its recording instant.
            && super::relay_parent::validate_origin(project_root, g, at).is_ok()
    };
    let Ok(grant) = read(id) else {
        return false;
    };
    if aida_core::team::canonical_role(&grant.seat) != seat
        || !crate::gate::review_authority::binding_overlaps(&grant.binding, presented_by)
        || !valid_at(&grant)
        || !roster_allows(project_root, &grant.principal, &seat)
    {
        return false;
    }
    // trace:BUG-2467 | ai:codex — recorded authority also follows the full chain.
    let mut child = grant;
    let mut seen = std::collections::HashSet::from([child.id.clone()]);
    while let Some(parent_id) = &child.parent_grant_id {
        if seen.len() >= 64 || !seen.insert(parent_id.clone()) {
            return false;
        }
        let Ok(parent) = read(parent_id) else {
            return false;
        };
        if !valid_at(&parent)
            || parent.principal != child.principal
            || !parent.delegable_seats.contains(&child.seat)
            || !roster_allows(project_root, &parent.principal, &parent.seat)
        {
            return false;
        }
        child = parent;
    }
    true
}

/// BUG-1934: what `aida role status` reports about the exported grant.
// trace:BUG-1934 | ai:claude
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrantStatusGrant {
    pub id_prefix: String,
    pub seat: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub valid: bool,
    pub binding: Vec<String>,
    pub bound_to: String,
    /// Whether this process may present the grant: `None` when its record
    /// cannot be read.
    pub binding_ok: Option<bool>,
    /// SKETCH v2: how this process satisfies the binding: `key` (it holds
    /// the grant's session key), `proc` (a bound process is an ancestor) or
    /// `none`. `None` when the record cannot be read.
    pub via: Option<&'static str>,
    pub rejection: Option<String>,
}

/// BUG-1934: `aida role status --json`.
// trace:BUG-1934 | ai:claude
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrantStatus {
    pub grant: Option<GrantStatusGrant>,
    /// This session's agent harness: the pid `--bind-pid` should name.
    /// `None` when there is no stable one: no harness above this command, or
    /// the walk ends in a sandbox's PID namespace. TASK-2159: the transient
    /// shell a tool call runs in is never offered.
    // trace:TASK-2159 | ai:claude
    pub harness_pid: Option<u32>,
}

// trace:BUG-1934 | ai:claude
pub(crate) fn grant_status(project_root: &Path) -> GrantStatus {
    let source = crate::gate::review_authority::IdentitySource::live();
    let harness_pid = source.agent_root().map(|p| p.pid).filter(|p| *p > 1);
    let check = grant_check(project_root);
    let grant = current_grant_id().map(|id| {
        let record = read_grant(&id).ok();
        let binding = record
            .as_ref()
            .map(|g| g.binding.clone())
            .unwrap_or_default();
        GrantStatusGrant {
            id_prefix: id.chars().take(8).collect(),
            seat: record.as_ref().map(|g| g.seat.clone()),
            expires_at: record.as_ref().map(|g| g.expires_at),
            valid: matches!(check, GrantCheck::Valid(_)),
            bound_to: describe_binding(&binding),
            binding_ok: record
                .as_ref()
                .map(|g| presenter_rejection(g, &presenter_tokens_for(g)).is_none()),
            via: record.as_ref().map(|g| {
                if possession_token(g).is_some() {
                    "key"
                } else if crate::gate::review_authority::binding_overlaps(
                    &g.binding,
                    &presenter_tokens(),
                ) {
                    "proc"
                } else {
                    "none"
                }
            }),
            binding,
            rejection: check.rejection_sentence(),
        }
    });
    GrantStatus { grant, harness_pid }
}

/// BUG-1934: the `seat-grant` doctor category.
pub(crate) const DOCTOR_CATEGORY: &str = "seat-grant";

/// BUG-1934: a finding when this session exports a grant that is refused,
/// naming the reason (an unbound grant, one presented outside its process
/// tree, ...) instead of leaving a silent "no role". Silent otherwise.
// trace:BUG-1934 | ai:claude
pub(crate) fn doctor_scan(project_root: &Path) -> Vec<crate::DoctorFinding> {
    let mut findings: Vec<crate::DoctorFinding> = ptrace_scope_finding(
        current_grant_id().is_some(),
        std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .ok()
            .as_deref(),
    )
    .into_iter()
    .collect();
    let check = grant_check(project_root);
    let Some(sentence) = check.rejection_sentence() else {
        return findings;
    };
    let GrantCheck::Rejected { id, seat, .. } = &check else {
        return findings;
    };
    let prefix: String = id.chars().take(8).collect();
    findings.push(crate::DoctorFinding {
        category: DOCTOR_CATEGORY.into(),
        id: format!("{DOCTOR_CATEGORY}:{prefix}"),
        summary: sentence,
        action: doctor_action(seat.as_deref()),
        safe_heal: false,
    });
    findings
}

/// BUG-1934 round 3: the doctor action for a refused grant. It steers to the
/// round-2 recovery (re-enter in the terminal that starts the agent), never
/// to `--bind-pid`, which cannot reach a sandboxed session's tool calls.
// trace:BUG-1934 | ai:claude
pub(crate) fn doctor_action(seat: Option<&str>) -> String {
    let seat = seat.unwrap_or("<role>");
    format!(
        "run `eval \"$(aida role enter {seat})\"` in a terminal, then start the agent session from that terminal (`--bind-pid` binds only an already-running session's unsandboxed hooks and MCP server)"
    )
}

/// BUG-1934 (SKETCH v2): with yama `ptrace_scope` 0, any same-user process
/// may ptrace a key holder and read the grant's session key. Warned only
/// while this session holds a grant; scope 1 or higher (or no yama) is silent.
// trace:BUG-1934 | ai:claude
pub(crate) fn ptrace_scope_finding(
    holds_grant: bool,
    ptrace_scope: Option<&str>,
) -> Option<crate::DoctorFinding> {
    (holds_grant && ptrace_scope.map(str::trim) == Some("0")).then(|| crate::DoctorFinding {
        category: DOCTOR_CATEGORY.into(),
        id: format!("{DOCTOR_CATEGORY}:ptrace-scope"),
        summary: "kernel.yama.ptrace_scope is 0: any process of yours can read a seat grant's session key by tracing the shell that holds it".into(),
        action: "set kernel.yama.ptrace_scope to 1 (`sudo sysctl kernel.yama.ptrace_scope=1`, and persist it under /etc/sysctl.d/)".into(),
        safe_heal: false,
    })
}

pub(crate) fn grant_id(grant: &SeatGrant) -> &str {
    &grant.id
}

// trace:STORY-1473 | ai:claude
/// Hermetic grant establishment for tests.
///
/// ADR-66 removes every ambient authority path — `AIDA_SESSION_ROLE`, a bare
/// TTY, and roster-membership-as-seat — so a test that exercises an authorized
/// operation must establish a REAL grant the same way `aida role enter` does:
/// a roster ceiling in the project store plus a validated grant record in the
/// (hermetic) home, exported through `AIDA_SESSION_GRANT`. This writes exactly
/// the records production validates; nothing here is reachable from, or
/// weakens, the production issuance paths (`issue_direct` still requires a
/// controlling TTY).
#[cfg(test)]
#[path = "tests/seat_authority_test_support.rs"]
pub(crate) mod test_support;

// trace:STORY-1473 | ai:claude
#[cfg(test)]
#[path = "tests/seat_authority_tests.rs"]
mod tests;

// trace:BUG-2011 | ai:codex
#[cfg(test)]
#[path = "tests/bug_2011_grant_expiry_verdict_tests.rs"]
mod bug_2011_grant_expiry_verdict_tests;

// trace:TASK-1787 | ai:antigravity
#[cfg(test)]
#[path = "tests/task_1787_grant_ttl_tests.rs"]
mod task_1787_grant_ttl_tests;

// trace:STORY-2828 | ai:claude
#[cfg(test)]
#[path = "tests/story_2828_hour_cap_tests.rs"]
mod story_2828_hour_cap_tests;

// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
#[cfg(test)]
#[path = "tests/story_home_1112_default_delegations_tests.rs"]
mod story_home_1112_default_delegations_tests;

// trace:TASK-1752 | ai:claude
#[cfg(test)]
#[path = "tests/task_1752_grant_env_guard_tests.rs"]
mod task_1752_grant_env_guard_tests;

// trace:BUG-2200 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2200_roster_store_tests.rs"]
mod bug_2200_roster_store_tests;

// trace:BUG-1934 | ai:claude
#[cfg(test)]
#[path = "tests/story_2254_detached_launch_tests.rs"]
mod story_2254_detached_launch_tests;

#[cfg(test)]
#[path = "tests/bug_1934_grant_binding_tests.rs"]
mod bug_1934_grant_binding_tests;

// trace:BUG-1934 | ai:claude
#[cfg(test)]
#[path = "tests/bug_1934_keyring_tests.rs"]
mod bug_1934_keyring_tests;

// trace:TASK-3143 | ai:claude
#[cfg(test)]
#[path = "tests/task_3143_key_retime_tests.rs"]
mod task_3143_key_retime_tests;

// trace:BUG-2209 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2209_roster_leak_tests.rs"]
mod bug_2209_roster_leak_tests;

// trace:STORY-2215 | ai:claude
#[cfg(test)]
#[path = "tests/story_2215_inline_grant_tests.rs"]
mod story_2215_inline_grant_tests;

/// Fixed host service issuance after socket peer attribution. Revalidate the
/// entire advisor chain and narrow the controller to reviewer delegation.
// trace:STORY-2571 | ai:codex
pub(crate) fn issue_review_watch_child(
    project: &Path,
    id: &str,
    subject: &str,
) -> Result<SeatGrant> {
    let parent = validated_grant(project, id, subject, Utc::now())
        .context("review-watch parent authority ended")?;
    anyhow::ensure!(
        parent.seat == "advisor"
            && parent.delegable_seats.iter().any(|s| s == "advisor")
            && parent.delegable_seats.iter().any(|s| s == "reviewer"),
        "review-watch requires advisor and reviewer delegation"
    );
    roster_check(project, &parent.principal, "advisor")
        .map_err(|r| anyhow::anyhow!(r.describe("review-watch controller refused")))?;
    issue_child_from_with_delegation(
        parent,
        "advisor",
        "review-watch-controller",
        false,
        &["reviewer".into()],
    )
}

/// Read-only operator inventory. This report grants no presenter authority.
// trace:TASK-3816 | ai:codex
// mandate-gate

#[derive(Debug, Serialize)]
pub(crate) struct GrantInventory {
    pub grants: Vec<InventoryGrant>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct InventoryGrant {
    pub id: String,
    pub role: String,
    pub subject: String,
    pub parent: Option<String>,
    pub holders: Vec<InventoryHolder>,
    pub expires_at: DateTime<Utc>,
    pub effective_cap_hours: u32,
    pub config_origin: String,
    pub valid: bool,
    pub rejection: Option<String>,
    #[serde(skip)]
    omit_from_text: bool,
}

/// A bound process, qualified by the pid namespace its token was taken in.
/// `pid_ns: None` is the host namespace; any other value names a sandbox's
/// namespace, where the same integer names an unrelated process.
// trace:TASK-3816 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct InventoryHolder {
    pub pid: u32,
    pub pid_ns: Option<String>,
}

impl std::fmt::Display for InventoryHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.pid_ns {
            None => write!(f, "{}@host", self.pid),
            Some(ns) => write!(f, "{}@pidns:{ns}", self.pid),
        }
    }
}

impl GrantInventory {
    /// One line per role and holder: valid grants with the earliest expiry,
    /// refused ones counted per distinct reason. The full list is the JSON.
    // trace:STORY-4456 | ai:claude
    pub(crate) fn text(&self) -> String {
        let mut out = String::from("Session grants by role and holder (read-only):\n");
        let omitted = self.grants.iter().filter(|g| g.omit_from_text).count();
        let mut groups = std::collections::BTreeMap::<(&str, &str), Vec<&InventoryGrant>>::new();
        for g in self.grants.iter().filter(|g| !g.omit_from_text) {
            groups.entry((&g.role, &g.subject)).or_default().push(g);
        }
        for ((role, subject), grants) in &groups {
            out.push_str(&grant_group_line(role, subject, grants));
        }
        if omitted > 0 {
            out.push_str(&format!(
                "  Omitted {omitted} from text. See all with `aida mandate status --json --all`.\n"
            ));
        }
        if !groups.is_empty() {
            out.push_str(
                "  Each grant, with its id, holders and cap: `aida mandate status --json`.\n",
            );
        }
        for diagnostic in &self.diagnostics {
            out.push_str(&format!("  diagnostic: {diagnostic}\n"));
        }
        out
    }
}

impl GrantInventory {
    /// Leaves out the grants the text leaves out, never a valid one, and
    /// returns how many. `diagnostics` stay complete.
    // trace:STORY-4458 | ai:claude
    pub(crate) fn drop_older(&mut self) -> usize {
        let before = self.grants.len();
        self.grants.retain(|g| g.valid || !g.omit_from_text);
        before - self.grants.len()
    }
}

/// One role-and-holder line of [`GrantInventory::text`].
// trace:STORY-4456 | ai:claude
fn grant_group_line(role: &str, subject: &str, grants: &[&InventoryGrant]) -> String {
    let valid = grants.iter().filter(|g| g.valid);
    let mut line = format!(
        "  role={role} holder={subject}: {} valid",
        valid.clone().count()
    );
    if let Some(first) = valid.map(|g| g.expires_at).min() {
        line.push_str(&format!(", earliest expiry {}", first.to_rfc3339()));
    }
    let mut refused = std::collections::BTreeMap::<&str, usize>::new();
    for g in grants.iter().filter(|g| !g.valid) {
        *refused
            .entry(g.rejection.as_deref().unwrap_or("refused"))
            .or_default() += 1;
    }
    if !refused.is_empty() {
        let reasons: Vec<String> = refused.iter().map(|(r, n)| format!("{n} {r}")).collect();
        let total: usize = refused.values().sum();
        line.push_str(&format!("; {total} refused: {}", reasons.join("; ")));
    }
    line + "\n"
}

/// Grants use the role-enter identity domain (AIDA_USER), unlike mandates'
/// OS operator identity. A delegated reader inherits its root principal even
/// when that grant has expired; selecting report rows grants no authority.
/// `root` (the main checkout) audits chains and rosters; `policy_root` is the
/// invoking worktree whose `[seat] max_grant_hours` role enter enforces.
pub(crate) fn operator_grant_inventory(
    root: &Path,
    policy_root: &Path,
    now: DateTime<Utc>,
) -> GrantInventory {
    grant_inventory(root, policy_root, None, now)
}

/// The principal whose grants the operator inventory and renewal cover.
// trace:TASK-3816 | ai:codex
// trace:TASK-3820 | ai:claude — shared by the S2b renewal.
// trace:STORY-4458 | ai:claude — only the name, so a put-away grant counts.
fn inventory_principal(mut read: impl FnMut(&str) -> (GrantRead, bool)) -> String {
    current_grant_id()
        .and_then(|id| match read(&id) {
            (Err(_), true) => put_away_evidence(&id).ok(),
            (answer, _) => answer.ok(),
        })
        .map(|g| g.principal)
        .unwrap_or_else(|| crate::gate::kernel_deps::current_user_id(None))
}

/// Every grant id in the store, sorted.
// trace:TASK-3816 | ai:codex
fn scan_grant_ids() -> Result<Vec<String>> {
    let dir = grant_dir()?;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                ids.push(id.to_string());
            }
        }
    }
    ids.sort();
    Ok(ids)
}

/// The ancestor chain of `g`, nearest parent first, bounded and cycle-safe.
/// Stops at the first parent that cannot be read; `complete` says whether the
/// walk reached a root.
// trace:TASK-3820 | ai:claude
fn ancestors(g: &SeatGrant, mut read: impl FnMut(&str) -> GrantRead) -> (Vec<SeatGrant>, bool) {
    let mut chain = Vec::new();
    let mut at = g.clone();
    let mut seen = std::collections::HashSet::from([g.id.clone()]);
    while let Some(parent) = at.parent_grant_id.clone() {
        if seen.len() >= 64 || !seen.insert(parent.clone()) {
            return (chain, false);
        }
        match read(&parent) {
            Ok(p) => {
                chain.push(p.clone());
                at = p;
            }
            Err(_) => return (chain, false),
        }
    }
    (chain, true)
}

/// Whether `g`'s chain reaches an inline `agent new` root: outside the
/// operator's role-enter coverage.
// trace:TASK-3816 | ai:codex
fn inline_rooted(g: &SeatGrant) -> bool {
    let (chain, complete) = ancestors(g, read_grant_checked);
    complete && chain.last().unwrap_or(g).origin.as_deref() == Some(INLINE_ORIGIN)
}

fn grant_inventory(
    root: &Path,
    policy_root: &Path,
    principal: Option<&str>,
    now: DateTime<Utc>,
) -> GrantInventory {
    // trace:BUG-3035 | ai:codex — one report uses the first read, including failures.
    let mut reads = std::collections::HashMap::new();
    let mut noted = |id: &str| {
        reads
            .entry(id.to_owned())
            .or_insert_with(|| read_grant_noting_absence(id))
            .clone()
    };
    let principal = principal.map_or_else(|| inventory_principal(&mut noted), str::to_owned);
    let mut read = |id: &str| noted(id).0;
    let mut report = GrantInventory {
        grants: Vec::new(),
        diagnostics: Vec::new(),
    };
    let ids = match scan_grant_ids() {
        Ok(ids) => ids,
        Err(e) => {
            report
                .diagnostics
                .push(format!("cannot inventory session grants: {e}"));
            return report;
        }
    };
    // trace:TASK-3816 | ai:claude — the cap role enter enforces here.
    let cap = resolve_hour_cap(Some(policy_root), MAX_GRANT_KEY, DEFAULT_MAX_GRANT_HOURS);
    for id in ids {
        let g = match read(&id) {
            Ok(g) => g,
            Err(e) => {
                report.diagnostics.push(format!("grant {id}: {e}"));
                continue;
            }
        };
        if g.principal != principal {
            continue;
        }
        // Use the shared chain/roster verdict without requiring this reader to
        // possess another terminal's grant. Broken chains remain visible.
        let mut rejection = match grant_chain_at(
            root,
            &id,
            &principal,
            now,
            true,
            Lifetime::Checked,
            &mut read,
        ) {
            GrantCheck::Valid(_) => None,
            GrantCheck::Rejected { reason, .. } => Some(reason.to_string()),
            GrantCheck::Absent => Some("grant absent".into()),
        };
        // trace:STORY-2828 | ai:codex
        let retired = |grant: &SeatGrant| {
            grant.revoked_at.is_some() || now - grant.expires_at > Duration::hours(24)
        };
        let own_retired = retired(&g);
        // Inline agent-new parents are outside the operator role-enter scope.
        let (chain, complete) = ancestors(&g, &mut read);
        if complete && chain.last().unwrap_or(&g).origin.as_deref() == Some(INLINE_ORIGIN) {
            continue;
        }
        let holders = grant_holders(&g);
        if g.binding.is_empty() && rejection.is_none() {
            rejection = Some(GrantRejection::Unbound.to_string());
        }
        report.grants.push(InventoryGrant {
            id,
            role: g.seat,
            subject: g.subject,
            parent: g.parent_grant_id,
            holders,
            expires_at: g.expires_at,
            effective_cap_hours: cap.hours,
            config_origin: cap.origin(MAX_GRANT_KEY),
            valid: rejection.is_none(),
            rejection,
            omit_from_text: complete && (own_retired || chain.iter().any(retired)),
        });
    }
    report
        .grants
        .sort_by(|a, b| a.expires_at.cmp(&b.expires_at).then(a.id.cmp(&b.id)));
    report
}

/// The processes a grant is bound to, namespace-qualified, sorted, unique.
// trace:TASK-3816 | ai:claude
fn grant_holders(g: &SeatGrant) -> Vec<InventoryHolder> {
    let mut holders: Vec<_> = g
        .binding
        .iter()
        .filter_map(|b| binding_process(b))
        .map(|(pid, ns, _)| InventoryHolder {
            pid,
            pid_ns: ns.map(str::to_string),
        })
        .collect();
    holders.sort_unstable();
    holders.dedup();
    holders
}

#[cfg(test)]
#[path = "tests/task_3816_grant_inventory_tests.rs"]
mod task_3816_grant_inventory_tests;

// ── S2b: `aida mandate renew` extends covered grants in place ──────────────
// trace:TASK-3820 | ai:claude

/// What `aida mandate renew` did with one grant the inventory lists.
// trace:TASK-3820 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExtensionOutcome {
    /// Extended in place to `expires_at`.
    Extended,
    /// Covered, but left as it was: it already lasts at least as long, or a
    /// launcher capped it below its parent on purpose.
    Kept,
    /// Not covered by this renewal: expired, revoked, under an expired or
    /// revoked root, or managed by a relay's own parent renewal.
    Skipped,
    /// Covered, and could not be extended. Any refusal fails the command.
    Refused,
}

impl ExtensionOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Extended => "extended",
            Self::Kept => "kept",
            Self::Skipped => "skipped",
            Self::Refused => "refused",
        }
    }
}

// trace:TASK-3820 | ai:claude
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrantExtension {
    pub id: String,
    pub role: String,
    pub parent: Option<String>,
    pub holders: Vec<InventoryHolder>,
    pub previous_expires_at: DateTime<Utc>,
    /// The expiry after the renewal (the previous one unless extended).
    pub expires_at: DateTime<Utc>,
    pub outcome: ExtensionOutcome,
    pub reason: Option<String>,
    /// Set when the grant carries a session key this process could not
    /// reach: the key, used by sandboxed presenters, keeps its old expiry.
    pub key_note: Option<String>,
}

// trace:TASK-3820 | ai:claude
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GrantExtensionReport {
    /// The renewed mandate's expiry: no grant is extended past it.
    pub target_expires_at: DateTime<Utc>,
    pub effective_cap_hours: u32,
    pub config_origin: String,
    pub grants: Vec<GrantExtension>,
    pub diagnostics: Vec<String>,
}

impl GrantExtensionReport {
    pub(crate) fn refused(&self) -> Vec<&GrantExtension> {
        self.grants
            .iter()
            .filter(|g| g.outcome == ExtensionOutcome::Refused)
            .collect()
    }

    pub(crate) fn text(&self) -> String {
        let mut out = format!(
            "Session grants (extended up to {}; seat cap {}h, {}):\n",
            self.target_expires_at.to_rfc3339(),
            self.effective_cap_hours,
            self.config_origin
        );
        if self.grants.is_empty() {
            out.push_str("  none found for this operator\n");
        }
        for g in &self.grants {
            out.push_str(&format!(
                "  {} {} role={} holders=[{}] parent={} expires {} -> {}",
                g.outcome.as_str(),
                g.id,
                g.role,
                g.holders
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                g.parent.as_deref().unwrap_or("none"),
                g.previous_expires_at.to_rfc3339(),
                g.expires_at.to_rfc3339(),
            ));
            if let Some(reason) = &g.reason {
                out.push_str(&format!(" ({reason})"));
            }
            out.push('\n');
            if let Some(note) = &g.key_note {
                out.push_str(&format!("    note: {note}\n"));
            }
        }
        for d in &self.diagnostics {
            out.push_str(&format!("  diagnostic: {d}\n"));
        }
        out
    }
}

/// Extend, in place, every live grant rooted in the operator's own
/// `aida role enter` to at most `target` (the renewed mandate's expiry).
/// Runs after the mandate renewal, behind the same direct-human floor.
// trace:TASK-3820 | ai:claude
pub(crate) fn extend_operator_grants_as_human(
    root: &Path,
    policy_root: &Path,
    target: DateTime<Utc>,
) -> Result<GrantExtensionReport> {
    require_direct_human()?;
    extend_grants(
        root,
        policy_root,
        &inventory_principal(read_grant_noting_absence),
        target,
        Utc::now(),
    )
}

/// Test seam: [`extend_grants`] without the direct-human floor.
// trace:TASK-3820 | ai:claude
#[cfg(test)]
pub(crate) fn extend_grants_for_test(
    root: &Path,
    principal: &str,
    target: DateTime<Utc>,
    now: DateTime<Utc>,
) -> GrantExtensionReport {
    extend_grants(root, root, principal, target, now).unwrap()
}

/// The S2b renewal, signed off by the advisor on STORY-2828:
/// - coverage: the principal's grants whose chain reaches a role-enter root
///   (inline `agent new` roots are outside it, as in the inventory);
/// - a root goes to `min(target, now + seat cap)`, a descendant to
///   `min(its parent's new expiry, now + seat cap)`: never past its root,
///   never above the 168h ceiling, never shortened; delegation, binding,
///   subject and id are untouched;
/// - a descendant is extended only while its whole chain validates; an
///   expired or revoked grant (or one under an expired or revoked ancestor)
///   is never revived;
/// - each grant is rewritten under its own record lock, re-checked there, so
///   a concurrent revoke wins; no rollback of grants that succeeded;
/// - relay parent replacements, the predecessors they superseded, and their
///   descendants are left to the relay's own renewal (TASK-3119): extending
///   them here would double-extend the relay's authority.
// trace:TASK-3820 | ai:claude
fn extend_grants(
    root: &Path,
    policy_root: &Path,
    principal: &str,
    target: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<GrantExtensionReport> {
    let cap = resolve_hour_cap(Some(policy_root), MAX_GRANT_KEY, DEFAULT_MAX_GRANT_HOURS);
    let mut report = GrantExtensionReport {
        target_expires_at: target,
        effective_cap_hours: cap.hours,
        config_origin: cap.origin(MAX_GRANT_KEY),
        grants: Vec::new(),
        diagnostics: Vec::new(),
    };
    // Fail closed: a store that cannot be listed extends nothing, loudly.
    let ids = scan_grant_ids().context("cannot list the session grant store")?;
    let ceiling = now + Duration::hours(i64::from(cap.hours.min(HARD_CEILING_GRANT_HOURS)));
    // Candidates in chain order (roots first), so each descendant sees its
    // parent's new expiry.
    let mut candidates = Vec::new();
    for id in ids {
        let g = match read_grant_checked(&id) {
            Ok(g) => g,
            Err(e) => {
                report.diagnostics.push(format!("grant {id}: {e}"));
                continue;
            }
        };
        if g.principal != principal {
            continue;
        }
        if inline_rooted(&g) {
            continue;
        }
        let (chain, complete) = ancestors(&g, read_grant_checked);
        candidates.push((chain.len(), g, chain, complete));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.id.cmp(&b.1.id)));
    // Each processed grant's expiry after this renewal, keyed by id.
    let mut after = std::collections::HashMap::new();
    for (_, g, chain, complete) in candidates {
        let row = extend_one(
            root, principal, &g, &chain, complete, target, ceiling, now, &after,
        );
        after.insert(row.id.clone(), (row.expires_at, row.outcome));
        report.grants.push(row);
    }
    report.grants.sort_by(|a, b| {
        a.previous_expires_at
            .cmp(&b.previous_expires_at)
            .then(a.id.cmp(&b.id))
    });
    Ok(report)
}

/// One grant of [`extend_grants`].
// trace:TASK-3820 | ai:claude
#[allow(clippy::too_many_arguments)]
fn extend_one(
    root: &Path,
    principal: &str,
    g: &SeatGrant,
    chain: &[SeatGrant],
    complete: bool,
    target: DateTime<Utc>,
    ceiling: DateTime<Utc>,
    now: DateTime<Utc>,
    after: &std::collections::HashMap<String, (DateTime<Utc>, ExtensionOutcome)>,
) -> GrantExtension {
    let row = |outcome, expires_at, reason: Option<String>| GrantExtension {
        id: g.id.clone(),
        role: g.seat.clone(),
        parent: g.parent_grant_id.clone(),
        holders: grant_holders(g),
        previous_expires_at: g.expires_at,
        expires_at,
        outcome,
        reason,
        key_note: None,
    };
    let skip = |why: String| row(ExtensionOutcome::Skipped, g.expires_at, Some(why));
    let refuse = |why: String| row(ExtensionOutcome::Refused, g.expires_at, Some(why));
    // Never revive: the grant itself, then any ancestor.
    if let Err(why) = check_lifetime(g, now) {
        return skip(format!("{why}; never revived"));
    }
    for a in chain {
        if let Err(why) = check_lifetime(a, now) {
            return skip(format!("its ancestor {} {why}; never revived", a.id));
        }
    }
    // A relay's parent (and everything under it) belongs to its relay.
    for a in std::iter::once(g).chain(chain.iter()) {
        if super::relay_parent::is_replacement(a) {
            return skip(format!(
                "relay parent replacement {}: its relay renews it (`aida role renew-parent`)",
                a.id
            ));
        }
        match super::relay_parent::superseded_by(&a.id) {
            Ok(None) => {}
            Ok(Some(by)) => {
                return skip(format!(
                    "{} was superseded by relay parent replacement {by}",
                    a.id
                ))
            }
            Err(e) => {
                return refuse(format!(
                    "cannot read relay parent renewal receipts, so a double extension cannot be ruled out: {e}"
                ))
            }
        }
    }
    if !complete {
        return refuse("its chain does not reach a readable root grant".into());
    }
    match grant_check_identity_at(root, &g.id, principal, now, true) {
        GrantCheck::Valid(_) => {}
        GrantCheck::Rejected { reason, .. } => return refuse(reason.to_string()),
        GrantCheck::Absent => return refuse("grant absent".into()),
    }
    if g.binding.is_empty() {
        return refuse(GrantRejection::Unbound.to_string());
    }
    // TASK-3820: never infer "uncapped" from a missing cap on a legacy child.
    // trace:TASK-3820 | ai:claude
    if let Some(why) = unrecorded_launch_cap(g) {
        return refuse(why);
    }
    let new = match chain.first() {
        None => target.min(ceiling),
        Some(parent) => {
            let parent_after = match after.get(&parent.id) {
                Some((_, ExtensionOutcome::Refused)) => {
                    return refuse(format!("its parent {} could not be extended", parent.id))
                }
                Some((at, _)) => *at,
                None => parent.expires_at,
            };
            parent_after.min(target).min(ceiling)
        }
    };
    // A launcher recorded its credential deadline on this child (BUG-2486):
    // the child never outlives it, however far the mandate reaches. The cap
    // is recorded on the grant, so a child merely left behind by an earlier,
    // partly failed renewal still catches up with its parent.
    // trace:TASK-3820 | ai:claude
    let new = g.launch_expiry_cap.map_or(new, |cap| new.min(cap));
    if let Some(cap) = g.launch_expiry_cap.filter(|cap| *cap <= g.expires_at) {
        return row(
            ExtensionOutcome::Kept,
            g.expires_at,
            Some(format!(
                "capped by its launcher at {}; never extended past it",
                cap.to_rfc3339()
            )),
        );
    }
    if new <= g.expires_at {
        return row(
            ExtensionOutcome::Kept,
            g.expires_at,
            Some("already lasts at least as long; never shortened".into()),
        );
    }
    if let Err(e) = before_locked_renewal(&g.id) {
        return refuse(format!("{e:#}"));
    }
    // Everything above read a snapshot. Under the grant's own record lock,
    // and holding every ancestor's record lock too (a revoke or a relay
    // parent renewal takes the same lock), re-validate the whole chain fresh:
    // a revoke, an expiry, a relay supersession or a launcher cap that
    // landed since the scan wins.
    let mut verdict: Option<LockedVerdict> = None;
    let mut held: Vec<std::fs::File> = Vec::new();
    let result = update_grant(
        &g.id,
        |cur| {
            held.clear();
            verdict = None;
            match locked_extension_check(root, principal, g, cur, new, &mut held) {
                Ok(()) => {
                    cur.expires_at = new;
                    true
                }
                Err(v) => {
                    verdict = Some(v);
                    false
                }
            }
        },
        |cur| cur.expires_at == new && cur.revoked_at.is_none(),
    );
    drop(held);
    match (result, verdict) {
        (Err(e), _) => refuse(format!("{e:#}")),
        (Ok(false), Some(LockedVerdict::Refuse(why))) => refuse(why),
        (Ok(false), Some(LockedVerdict::Keep(why))) => row(
            ExtensionOutcome::Kept,
            read_grant(&g.id)
                .map(|c| c.expires_at)
                .unwrap_or(g.expires_at),
            Some(why),
        ),
        (Ok(false), None) => refuse("its record could not be re-checked while renewing".into()),
        (Ok(true), _) => {
            let mut done = row(ExtensionOutcome::Extended, new, None);
            if has_key_binding(g) {
                let secs = (new - Utc::now()).num_seconds().clamp(1, u32::MAX as i64) as u32;
                if !crate::grant_keyring::extend(&g.id, secs) {
                    // trace:TASK-3143 | ai:claude
                    done.key_note = Some(format!(
                        "its session key is held by another process; that seat extends it at its next tool call. A seat that makes no tool call before {} still loses the key: sandboxed tool calls that present it are refused after that, while bound processes keep the grant",
                        g.expires_at.to_rfc3339()
                    ));
                }
            }
            done
        }
    }
}

/// TASK-3143: a seat's tool-call hook moves the timeout of the session key
/// THIS process holds to its grant record's `expires_at`, after a renewal in
/// another terminal moved the record. Only the ordinary full verdict lets it
/// run; the key's timeout is never the authority. Every failure is silent.
/// The caller supplies this thread's keyring id, the grant's notice leaf and
/// the atomic writer (they live outside `gate/`).
// trace:TASK-3143 | ai:claude
pub(crate) fn retime_held_key(
    root: &Path,
    now: DateTime<Utc>,
    ring: Option<i64>,
    leaf_of: &dyn Fn(&str) -> Option<PathBuf>,
    write: &dyn Fn(&Path, &str) -> bool,
) {
    let _ = retime_held_key_inner(root, now, ring, leaf_of, write);
}

// trace:TASK-3143 | ai:claude
fn retime_held_key_inner(
    root: &Path,
    now: DateTime<Utc>,
    ring: Option<i64>,
    leaf_of: &dyn Fn(&str) -> Option<PathBuf>,
    write: &dyn Fn(&Path, &str) -> bool,
) -> Option<()> {
    let id = current_grant_id()?;
    let record = read_grant(&id).ok()?;
    if !has_key_binding(&record) {
        return None;
    }
    // A cache, never evidence: per grant AND per keyring, because two
    // terminals can hold one grant in two keyrings.
    let (ring, leaf) = (ring?, leaf_of(&id)?);
    let cache = leaf.join(format!("key-retimed-{ring}"));
    let handled = std::fs::read_to_string(&cache)
        .ok()
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|at| at.with_timezone(&Utc));
    if handled == Some(record.expires_at) {
        return None;
    }
    let GrantCheck::Valid(grant) = grant_check_at(root, now) else {
        return None;
    };
    if grant.id != id {
        return None;
    }
    possession_token(&grant)?;
    // Whole seconds rounded down; never 0 (no timeout) and never raised.
    let secs = (grant.expires_at - Utc::now())
        .num_seconds()
        .min(u32::MAX as i64);
    if secs <= 0 || !crate::grant_keyring::extend(&id, secs as u32) {
        return None;
    }
    let deadline = grant.expires_at.to_rfc3339();
    let _ = std::fs::create_dir_all(&leaf);
    let _ = write(&cache, &deadline);
    let line = serde_json::json!({
        "at": Utc::now().to_rfc3339(), "grant": id, "seat": grant.seat,
        "previous_expires_at": handled.map(|at| at.to_rfc3339()), "expires_at": deadline,
    });
    use std::io::Write;
    let mut audit = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(leaf.join("key-extensions.jsonl"))
        .ok()?;
    let _ = writeln!(audit, "{line}");
    Some(())
}

/// Why the locked re-check did not extend a grant.
// trace:TASK-3820 | ai:claude
enum LockedVerdict {
    Refuse(String),
    Keep(String),
}

/// How long the renewal waits for an ancestor's record lock before it
/// refuses the descendant rather than hang behind a stalled writer.
// trace:TASK-3820 | ai:claude
const ANCESTOR_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Take grant `id`'s record lock (the one [`update_grant`], a revoke and a
/// relay parent renewal take), waiting at most [`ANCESTOR_LOCK_WAIT`].
// trace:TASK-3820 | ai:claude
fn lock_grant_record_bounded(id: &str) -> Result<std::fs::File> {
    use fs2::FileExt;
    use std::os::unix::fs::OpenOptionsExt;
    Uuid::parse_str(id)?;
    let dir = grant_lock_dir()?;
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(format!("{id}.lock")))?;
    let deadline = std::time::Instant::now() + ANCESTOR_LOCK_WAIT;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(e).context("its record lock stayed busy"),
        }
    }
}

/// The locked half of [`extend_one`]: `cur` is grant `g` as read under its
/// record lock. Locks every ancestor (descendant before ancestor, the one
/// order every renewal uses) into `held`, then re-validates the grant and
/// its whole chain as they are now: lifetime, principal, roster and
/// delegation ([`grant_check_identity_at`]), relay replacement and
/// supersession of every link, the parent still lasting until `new`, and no
/// launcher cap or shortening since the scan.
// trace:TASK-3820 | ai:claude
fn locked_extension_check(
    root: &Path,
    principal: &str,
    g: &SeatGrant,
    cur: &SeatGrant,
    new: DateTime<Utc>,
    held: &mut Vec<std::fs::File>,
) -> Result<(), LockedVerdict> {
    use LockedVerdict::{Keep, Refuse};
    let at = Utc::now();
    if let Err(why) = check_lifetime(cur, at) {
        return Err(Refuse(format!(
            "{why} while renewing; a concurrent change wins"
        )));
    }
    // An earlier binary may have rewritten the record since the scan,
    // dropping its cap provenance.
    // trace:TASK-3820 | ai:claude
    if let Some(why) = unrecorded_launch_cap(cur) {
        return Err(Refuse(why));
    }
    // A credential deadline recorded since the scan (or below `new`) holds.
    // trace:TASK-3820 | ai:claude
    if let Some(cap) = cur.launch_expiry_cap.filter(|cap| *cap < new) {
        return Err(Keep(format!(
            "capped by its launcher at {} while renewing; never extended past it",
            cap.to_rfc3339()
        )));
    }
    if cur.expires_at < g.expires_at {
        return Err(Refuse(format!(
            "its expiry was shortened to {} while renewing; the shorter expiry stands",
            cur.expires_at.to_rfc3339()
        )));
    }
    if cur.expires_at >= new {
        return Err(Keep(
            "already lasts at least as long; never shortened".into(),
        ));
    }
    if cur.parent_grant_id != g.parent_grant_id
        || cur.delegable_seats != g.delegable_seats
        || cur.seat != g.seat
        || cur.principal != g.principal
        || cur.origin != g.origin
    {
        return Err(Refuse("its record changed while renewing".into()));
    }
    // Lock, then read, each ancestor: what is read can no longer be revoked
    // or superseded until the write lands.
    let mut chain = Vec::new();
    let mut next = cur.parent_grant_id.clone();
    let mut seen = std::collections::HashSet::from([cur.id.clone()]);
    while let Some(pid) = next {
        if seen.len() >= 64 || !seen.insert(pid.clone()) {
            return Err(Refuse(
                "its chain does not reach a readable root grant".into(),
            ));
        }
        match lock_grant_record_bounded(&pid) {
            Ok(lock) => held.push(lock),
            Err(e) => {
                return Err(Refuse(format!(
                    "cannot lock its ancestor {pid} while renewing: {e:#}"
                )))
            }
        }
        let p = read_grant_checked(&pid)
            .map_err(|why| Refuse(format!("its ancestor {pid} is {why} while renewing")))?;
        next = p.parent_grant_id.clone();
        chain.push(p);
    }
    for a in std::iter::once(cur).chain(chain.iter()) {
        if super::relay_parent::is_replacement(a) {
            return Err(Refuse(format!(
                "{} became a relay parent replacement while renewing",
                a.id
            )));
        }
        match super::relay_parent::superseded_by(&a.id) {
            Ok(None) => {}
            Ok(Some(by)) => {
                return Err(Refuse(format!(
                    "{} was superseded by relay parent replacement {by} while renewing",
                    a.id
                )))
            }
            Err(e) => {
                return Err(Refuse(format!(
                    "cannot read relay parent renewal receipts: {e}"
                )))
            }
        }
    }
    // The ancestor lock waits and receipt reads above take time: judge the
    // grant and its whole chain at a fresh instant, so a grant that expired
    // while waiting is never revived. trace:TASK-3820 | ai:claude
    let at = Utc::now();
    match grant_check_identity_at(root, &cur.id, principal, at, true) {
        GrantCheck::Valid(_) => {}
        GrantCheck::Rejected { reason, .. } => {
            return Err(Refuse(format!("{reason} while renewing")))
        }
        GrantCheck::Absent => return Err(Refuse("grant absent while renewing".into())),
    }
    if let Some(parent) = chain.first() {
        if parent.expires_at < new {
            return Err(Refuse(format!(
                "its parent {} was not extended to {} while renewing",
                parent.id,
                new.to_rfc3339()
            )));
        }
    }
    if chain.last().unwrap_or(cur).origin.as_deref() == Some(INLINE_ORIGIN) {
        return Err(Refuse(
            "its chain reaches an inline `agent new` root while renewing".into(),
        ));
    }
    // Last, immediately before the write: every link still live now.
    let at = Utc::now();
    for a in std::iter::once(cur).chain(chain.iter()) {
        if let Err(why) = check_lifetime(a, at) {
            let whose = if a.id == cur.id {
                String::new()
            } else {
                format!("its ancestor {} ", a.id)
            };
            return Err(Refuse(format!(
                "{whose}{why} while renewing; never revived"
            )));
        }
    }
    Ok(())
}

/// Test seam: runs just before the locked re-check, so a test can land a
/// concurrent revoke, cap or relay supersession, or fail the write.
// trace:TASK-3820 | ai:claude
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_LOCKED_RENEWAL: std::cell::RefCell<Option<Box<dyn FnMut(&str) -> Result<()>>>> =
        const { std::cell::RefCell::new(None) };
}

// trace:TASK-3820 | ai:claude
#[cfg(test)]
fn before_locked_renewal(id: &str) -> Result<()> {
    let hook = BEFORE_LOCKED_RENEWAL.with(|h| h.borrow_mut().take());
    let Some(mut hook) = hook else {
        return Ok(());
    };
    let out = hook(id);
    BEFORE_LOCKED_RENEWAL.with(|h| *h.borrow_mut() = Some(hook));
    out
}

#[cfg(not(test))]
fn before_locked_renewal(_id: &str) -> Result<()> {
    Ok(())
}

#[cfg(test)]
#[path = "tests/task_3820_grant_renewal_tests.rs"]
pub(crate) mod task_3820_grant_renewal_tests;

// trace:STORY-4458 | ai:claude
#[cfg(test)]
#[path = "tests/story_4458_archive_lookup_tests.rs"]
mod story_4458_archive_lookup_tests;

// trace:STORY-4458 | ai:claude
#[cfg(test)]
#[path = "tests/story_4458_evidence_tests.rs"]
mod story_4458_evidence_tests;

// trace:TASK-3119 | ai:codex
pub(crate) fn renewable_parent(
    root: &Path,
    id: &str,
    rotation: Duration,
) -> Result<SeatGrant, super::relay_parent::Refusal> {
    use super::relay_parent::RefusalCode::*;
    let mut old =
        read_grant_checked(id).map_err(|e| InvalidParent.caused_by(anyhow::Error::msg(e)))?;
    if old.parent_grant_id.is_some() || old.revoked_at.is_some() || old.launch_capability.is_some()
    {
        return Err(InvalidParent.refuse());
    }
    if old.subject != super::kernel_deps::current_user_id(None)
        || old.principal != super::mandate::operator_principal()
    {
        return Err(IdentityMismatch.refuse());
    }
    super::relay_parent::validate_origin(root, &old, Utc::now())?;
    check_roster_membership(root, &old)
        .map_err(|e| InvalidParent.caused_by(anyhow::Error::msg(e)))?;
    let matched = matched_binding(&old, &presenter_tokens());
    // Carry only live process bindings the requesting relay presents. A copied
    // key token would refer to the old grant's keyring entry, not the new ID.
    old.binding = matched
        .into_iter()
        .filter(|b| !b.starts_with("key:"))
        .collect();
    if old.binding.is_empty() {
        return Err(PresenterNotBound.refuse());
    }
    if old.expires_at - Utc::now() >= rotation {
        return Err(ParentNotExpiring.refuse());
    }
    Ok(old)
}
// trace:TASK-3119 | ai:codex
pub(crate) fn persist_replacement(grant: &SeatGrant) -> Result<()> {
    write_grant(grant)
}
// trace:TASK-3119 | ai:codex
pub(crate) fn lock_parent(id: &str) -> Result<std::fs::File, super::relay_parent::Refusal> {
    use super::relay_parent::RefusalCode::{AuthorityBusy, InvalidParent};
    use fs2::FileExt;
    use std::os::unix::fs::OpenOptionsExt;
    Uuid::parse_str(id).map_err(|e| InvalidParent.caused_by(e))?;
    let dir = grant_lock_dir().map_err(|e| AuthorityBusy.caused_by(e))?;
    std::fs::create_dir_all(&dir).map_err(|e| AuthorityBusy.caused_by(e))?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(format!("{id}.lock")))
        .map_err(|e| AuthorityBusy.caused_by(e))?;
    file.try_lock_exclusive()
        .map_err(|e| AuthorityBusy.caused_by(e))?;
    Ok(file)
}
