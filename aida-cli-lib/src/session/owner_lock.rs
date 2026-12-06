//! BUG-2761 S1a: the supervisor-held owner lock K, its owner record and the
//! read-only release reader. K is one close-on-exec fd that is never dup'd, so
//! only its supervisor's death or close frees it. Nothing here signals.
// trace:BUG-2761 | ai:claude
#![allow(dead_code)] // The spawn guard and the lease consumers are later slices.

use crate::leases::LeaseOwnerLock;
use aida_core::proc_identity::{local_node_id, observe, DeadReason, ProcIdentity, Verdict};
use serde::{Deserialize, Serialize};
use std::io::{Error, Write};
use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

pub(crate) const OWNER_PROTOCOL: u32 = 1;
pub(crate) const HEARTBEAT_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
const HEARTBEAT_STALE_SECS: i64 = 60;

fn owner_path(main: &Path, lease_id: &str, ext: &str) -> std::io::Result<PathBuf> {
    if lease_id.is_empty()
        || !lease_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error::other(format!("unsafe lease id {lease_id:?}")));
    }
    Ok(main
        .join(".aida/sessions")
        .join(format!("{lease_id}.owner.{ext}")))
}

pub(crate) struct OwnerLock(std::fs::File);
impl OwnerLock {
    /// `Ok(None)` when another open file description holds K. Only the
    /// supervisor passes `create`; the reader never makes the lock file.
    pub(crate) fn try_acquire(
        main: &Path,
        id: &str,
        create: bool,
    ) -> std::io::Result<Option<Self>> {
        let path = owner_path(main, id, "lock")?;
        if let Some(dir) = path.parent().filter(|_| create) {
            std::fs::create_dir_all(dir)?;
        }
        let mut open = std::fs::OpenOptions::new();
        open.read(true).write(create).create(create).mode(0o600);
        let file = open
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // SAFETY: F_GETFD only reads the flags of a descriptor owned here.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        if flags < 0 || flags & libc::FD_CLOEXEC == 0 {
            return Err(Error::other("owner lock fd is not close-on-exec"));
        }
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self(file))),
            Err(e) if aida_core::file_lock::is_lock_contended(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GroupMode {
    Pgid,
    Pidns { inode: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OwnerState {
    Armed,
    Running,
    WorkerExited { status: i32 },
    GroupKilled,
    Released,
    NotSignalled { why: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OwnerRecord {
    pub(crate) protocol: u32,
    pub(crate) lease_id: String,
    pub(crate) generation: String,
    pub(crate) node_id: String,
    pub(crate) supervisor: ProcIdentity,
    pub(crate) worker: Option<ProcIdentity>,
    pub(crate) pgid: Option<u32>,
    pub(crate) group_mode: GroupMode,
    pub(crate) state: OwnerState,
    pub(crate) heartbeat_at: chrono::DateTime<chrono::Utc>,
}

/// The supervisor's handle on `<lease>.owner.json`. Every write happens under
/// one mutex, so the heartbeat thread cannot put an older state over a newer.
#[derive(Clone)]
pub(crate) struct OwnerRecordFile(PathBuf, Arc<Mutex<OwnerRecord>>);
impl OwnerRecordFile {
    pub(crate) fn create(main: &Path, record: OwnerRecord) -> std::io::Result<Self> {
        let path = owner_path(main, &record.lease_id, "json")?;
        let file = Self(path, Arc::new(Mutex::new(record)));
        file.update(|_| {}).map(|()| file)
    }

    /// Apply `change`, stamp the heartbeat, then replace the file atomically
    /// (temp file, fsync, rename).
    pub(crate) fn update(&self, change: impl FnOnce(&mut OwnerRecord)) -> std::io::Result<()> {
        let mut record = self
            .1
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        change(&mut record);
        record.heartbeat_at = chrono::Utc::now();
        let tmp = self
            .0
            .with_extension(format!("json.tmp.{}", std::process::id()));
        let mut open = std::fs::OpenOptions::new();
        let mut staged = open
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        staged.write_all(&serde_json::to_vec(&*record)?)?;
        staged.sync_all()?;
        std::fs::rename(&tmp, &self.0)
    }

    /// Rewrites `heartbeat_at` every `every` until the returned guard drops.
    pub(crate) fn start_heartbeat(&self, every: std::time::Duration) -> Heartbeat {
        let (stop, stopped) = mpsc::channel::<()>();
        let file = self.clone();
        let thread = std::thread::spawn(move || {
            while stopped.recv_timeout(every) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = file.update(|_| {});
            }
        });
        Heartbeat(Some((stop, thread)))
    }
}

pub(crate) struct Heartbeat(Option<(mpsc::Sender<()>, std::thread::JoinHandle<()>)>);
impl Drop for Heartbeat {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.0.take() {
            drop(stop);
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseWhy {
    Reboot,
    Terminal,
    SupervisorCrashed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnerEvidence {
    Released(ReleaseWhy),
    Held(String),
    Unknown(String),
}

/// Whether the lease's supervisor has released its seat. Read-only: it tests K
/// and observes `/proc`, and never signals. Anything it cannot prove is `Unknown`.
pub(crate) fn owner_release_evidence(
    main: &Path,
    lease_id: &str,
    lease: Option<&LeaseOwnerLock>,
) -> OwnerEvidence {
    use OwnerEvidence::{Held, Released, Unknown};
    let Some(lease) = lease.filter(|lease| lease.protocol == OWNER_PROTOCOL) else {
        return Unknown("the lease carries no supported owner lock".into());
    };
    let load = || -> Result<OwnerRecord, String> {
        let path = owner_path(main, lease_id, "json").map_err(|e| e.to_string())?;
        let raw = std::fs::read(path).map_err(|e| format!("cannot read the owner record: {e}"))?;
        let record: OwnerRecord =
            serde_json::from_slice(&raw).map_err(|e| format!("malformed owner record: {e}"))?;
        let ours = record.protocol == OWNER_PROTOCOL
            && record.lease_id == lease_id
            && record.generation == lease.generation;
        ours.then_some(record)
            .ok_or_else(|| "the owner record is from another generation".to_string())
    };
    let record = match load() {
        Ok(record) => record,
        Err(why) => return Unknown(why),
    };
    let same_node = local_node_id().is_some_and(|node| node == record.node_id);
    match observe(&record.supervisor, same_node) {
        Verdict::Dead(DeadReason::Reboot) => return Released(ReleaseWhy::Reboot),
        _ if !same_node => return Unknown("the owner record was written on another node".into()),
        _ => {}
    }
    let _lock = match OwnerLock::try_acquire(main, lease_id, false) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            let stale =
                (chrono::Utc::now() - record.heartbeat_at).num_seconds() > HEARTBEAT_STALE_SECS;
            let note = if stale {
                " (supervisor unresponsive)"
            } else {
                ""
            };
            return Held(format!(
                "supervisor pid {} holds the owner lock{note}",
                record.supervisor.pid
            ));
        }
        Err(e) => return Unknown(format!("cannot test the owner lock: {e}")),
    };
    // K is ours now, so the state read here is the supervisor's last word.
    match load() {
        Err(why) => Unknown(why),
        Ok(record) => match &record.state {
            OwnerState::GroupKilled | OwnerState::Released => Released(ReleaseWhy::Terminal),
            OwnerState::NotSignalled { why } => {
                Unknown(format!("the group was not signalled: {why}"))
            }
            _ => crash_observation(&record),
        },
    }
}

/// The supervisor died mid-run. `Released` only when the worker is dead and no
/// live process is left in its group; the namespace check for a contained
/// worker arrives with that path, so until then it reads `Unknown`.
fn crash_observation(record: &OwnerRecord) -> OwnerEvidence {
    use OwnerEvidence::{Held, Released, Unknown};
    let (Some(worker), Some(pgid), GroupMode::Pgid) =
        (&record.worker, record.pgid, &record.group_mode)
    else {
        return Unknown("the supervisor exited without a verifiable process-group record".into());
    };
    match observe(worker, true) {
        Verdict::Dead(_) => {}
        Verdict::Alive => {
            return Held(format!("worker pid {} outlived its supervisor", worker.pid))
        }
        Verdict::ForeignUnknown(why) => {
            return Unknown(format!("worker identity unreadable: {why:?}"))
        }
    }
    match group_is_empty(pgid) {
        Ok(true) => Released(ReleaseWhy::SupervisorCrashed),
        Ok(false) => Unknown(format!("a process still runs in group {pgid}")),
        Err(why) => Unknown(why),
    }
}

/// No non-zombie process on this host has `pgid` as its process group.
fn group_is_empty(pgid: u32) -> Result<bool, String> {
    for entry in std::fs::read_dir("/proc").map_err(|e| format!("cannot list /proc: {e}"))? {
        let name = entry
            .map_err(|e| format!("cannot list /proc: {e}"))?
            .file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let raw = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(raw) => raw,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
            Err(e) => return Err(format!("cannot read /proc/{pid}/stat: {e}")),
        };
        // After the command name: state, ppid, pgrp.
        let mut fields = raw
            .rsplit_once(')')
            .map(|(_, rest)| rest.split_whitespace())
            .into_iter()
            .flatten();
        let (state, pgrp) = (
            fields.next(),
            fields.nth(1).and_then(|pgrp| pgrp.parse::<u32>().ok()),
        );
        match (state, pgrp) {
            (Some("Z" | "X" | "x"), Some(_)) => {}
            (Some(_), Some(pgrp)) if pgrp != pgid => {}
            (Some(_), Some(_)) => return Ok(false),
            _ => return Err(format!("malformed /proc/{pid}/stat")),
        }
    }
    Ok(true)
}

#[cfg(test)]
#[path = "owner_lock_tests.rs"]
mod tests;
