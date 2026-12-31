// trace:TASK-3429 | ai:codex
//! Local layer of the hybrid inter-agent mailbox (STORY-493 slice 2).
//!
//! The fast, immediate layer: one JSON file per message under
//! `.aida/mailbox/`, written atomically. This is the live exchange surface
//! (no commit-per-message latency); the git-canonical durable digest is a
//! later slice that mirrors these into the orphan store for replay/sharing.
//! `.aida/mailbox/` is runtime state under the existing `.aida/*`
//! deny-by-default gitignore — no new ignore line needed.
//!
//! The read/filter/merge logic lives in the pure `aida_core::mailbox` core;
//! this module is only the file I/O around it. trace:STORY-493 trace:TASK-603 | ai:claude

use aida_core::mailbox::{
    mail_dir_builder, message_state_rank, timestamp_is_known, timestamp_is_stamped,
    written_timestamp, Message, MAIL_FILE_MODE,
};
use aida_core::mailbox_lifecycle::CanonicalPermit;
use aida_core::mailbox_logical::{MailboxContext, ReadLimits, ReceiptInspector};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The local mailbox directory: `<project_root>/.aida/mailbox/` (fast layer).
/// Delegates to the shared aida-core helper so the CLI and the REST server
/// agree on the on-disk layout. trace:STORY-650 | ai:claude
pub(crate) fn mailbox_dir(project_root: &Path) -> PathBuf {
    aida_core::mailbox::local_mailbox_dir(project_root)
}

/// Where a checkout's mailbox operations read and write their local layer.
// trace:BUG-B6B1278890774EF993D2EBC327862470-031 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailboxHome {
    /// An ordinary checkout (main or linked worktree): its own `.aida/mailbox`,
    /// which the primary's logical view already reads.
    Checkout(PathBuf),
    /// A verified seat clone: the PRIMARY checkout's `.aida/mailbox`. A clone
    /// is its own repository, so the primary's view (which enumerates `git
    /// worktree list`) never reads the clone's directory; the contained
    /// sandbox grants the seat exactly this shared mailbox instead.
    SeatPrimary(PathBuf),
    /// A seat clone that does not verify: mail stays in the clone, where no
    /// other checkout's inbox sees it until it is synced.
    UnverifiedClone(PathBuf),
}

impl MailboxHome {
    /// The project root whose `.aida/mailbox` this home uses.
    pub fn root(&self) -> &Path {
        match self {
            Self::Checkout(root) | Self::UnverifiedClone(root) => root,
            Self::SeatPrimary(primary) => primary,
        }
    }

    /// The truthful delivery note for a send, `None` when the message is in
    /// a mailbox the primary checkout already reads.
    pub fn send_note(&self) -> Option<String> {
        match self {
            Self::Checkout(_) => None,
            Self::SeatPrimary(primary) => Some(format!(
                "delivered to the primary checkout's mailbox ({})",
                mailbox_dir(primary).display()
            )),
            Self::UnverifiedClone(clone) => Some(format!(
                "warning: delivered only to this seat clone's local mailbox ({}); \
                 no other checkout's inbox sees it yet. Run `aida mailbox sync` \
                 to publish it to the canonical store.",
                mailbox_dir(clone).display()
            )),
        }
    }
}

/// Resolve the mailbox home for `project_root` (the store path's parent).
// trace:BUG-B6B1278890774EF993D2EBC327862470-031 | ai:claude
pub fn mailbox_home(project_root: &Path) -> MailboxHome {
    match crate::seat_clone::main_for(project_root) {
        crate::seat_clone::MainFor::NotAClone => MailboxHome::Checkout(project_root.to_path_buf()),
        crate::seat_clone::MainFor::Verified(primary) => MailboxHome::SeatPrimary(primary),
        crate::seat_clone::MainFor::Unverified(clone) => MailboxHome::UnverifiedClone(clone),
    }
}

/// The canonical mailbox directory in the orphan-store worktree:
/// `<store_root>/mailbox/`. Durable, replayable, shareable across clones — the
/// git-canonical half of the hybrid, digested from the local layer and
/// committed on the orphan branch (separate from `objects/`, so it never
/// touches the spec store or its cache). trace:TASK-605 | ai:claude
pub(crate) fn canonical_dir(store_root: &Path) -> PathBuf {
    store_root.join("mailbox")
}

/// Write one message as an atomically-written JSON file under `dir`, named by
/// id. Append-only: ids are unique, so this never clobbers an existing message.
/// Only the canonical layer is written here, so it takes the publication's
/// admission.
// trace:STORY-1843 | ai:claude
fn write_message_in(dir: &Path, msg: &Message, _admitted: &CanonicalPermit) -> Result<()> {
    aida_core::mailbox::mailbox_dir_guard(dir)?; // trace:STORY-1843 | ai:claude
                                                 // trace:BUG-2921 | ai:claude
    mail_dir_builder()
        .recursive(true)
        .create(dir)
        .with_context(|| format!("creating mailbox dir {}", dir.display()))?;
    let path = dir.join(format!("{}.json", sanitize_id(&msg.id)));
    let json =
        aida_core::mailbox::encode_message_file(msg).context("serializing mailbox message")?;
    aida_core::write_atomic_mode(&path, json.as_bytes(), MAIL_FILE_MODE)
        .with_context(|| format!("writing message {}", path.display()))?;
    Ok(())
}

/// Append a message to the LOCAL layer. Delegates to the shared aida-core
/// writer so the CLI and the REST server share one implementation.
/// trace:STORY-650 | ai:claude
pub(crate) fn write_message(project_root: &Path, msg: &Message) -> Result<()> {
    write_message_with_deliveries(project_root, msg, None)
}

/// [`write_message`] with the message's delivery sidecar (slice D1).
// trace:STORY-1843 | ai:claude
pub fn write_message_with_deliveries(
    project_root: &Path,
    msg: &Message,
    deliveries: Option<&aida_core::mailbox_delivery::DeliverySidecar>,
) -> Result<()> {
    // Include both the actual target and the OS reason even in the CLI's
    // outermost error display, which does not always print anyhow's chain.
    // trace:BUG-2218 | ai:codex
    let path = mailbox_dir(project_root).join(format!("{}.json", sanitize_id(&msg.id)));
    aida_core::mailbox::write_local_message_with_deliveries(project_root, msg, deliveries)
        .map_err(|e| anyhow::anyhow!("writing message {}: {e}", path.display()))
}

/// Read every message under `dir`. Files that fail to parse are skipped (a
/// half-written or hand-mangled file must not sink the whole inbox) — matching
/// how the spec store treats an unreadable object defensively. Empty when the
/// dir is absent.
fn read_messages_in(dir: &Path) -> Result<Vec<Message>> {
    Ok(read_messages_with_failures(dir)?.0)
}

// trace:BUG-3015 | ai:codex
fn read_messages_with_failures(dir: &Path) -> Result<(Vec<Message>, Vec<std::ffi::OsString>)> {
    // trace:BUG-3081 | ai:codex
    let entries = match aida_core::mailbox::mailbox_dir_guard(dir)
        .and_then(|()| std::fs::read_dir(dir))
    {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    let mut unreadable = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
        let message = match std::fs::read(&path) {
            Ok(bytes) => aida_core::mailbox::parse_message_file(&path, &bytes).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => None,
        };
        if let Some(msg) = message {
            out.push(msg);
        } else {
            unreadable.push(entry.file_name());
        }
    }
    Ok((out, unreadable))
}

pub(crate) fn read_messages_for_list(
    project_root: &Path,
    store_root: &Path,
) -> Result<(Vec<Message>, Vec<Message>, usize)> {
    let (local, bad_local) = read_messages_with_failures(&mailbox_dir(project_root))?;
    let (canonical, bad_canonical) = read_messages_with_failures(&canonical_dir(store_root))?;
    let names: HashSet<_> = bad_local.into_iter().chain(bad_canonical).collect();
    Ok((local, canonical, names.len()))
}

/// Every message in the CANONICAL layer, for a write decision: an unreadable
/// directory or file, or a `.json` file that does not parse as a message, is
/// an error. The tolerant [`read_canonical_messages`] (for inbox views) skips
/// those; a digest that skipped one would treat that id as absent and could
/// overwrite a newer canonical state (a tombstone) with a stale local copy.
/// Each message comes with whether its file carried its own time (see
/// [`aida_core::mailbox::timestamp_is_stamped`]).
// trace:TASK-1717 trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
fn read_canonical_messages_strict(store_root: &Path) -> Result<Vec<(Message, bool)>> {
    Ok(read_message_files_strict(&canonical_dir(store_root))?
        .into_iter()
        .map(|(msg, bytes)| {
            let stamped = serde_json::from_slice::<serde_json::Value>(&bytes)
                .is_ok_and(|v| timestamp_is_stamped(written_timestamp(&v)));
            (msg, stamped)
        })
        .collect())
}

/// Every message under `dir` with its raw bytes; an unreadable directory or
/// file, or a `.json` file that does not parse as a message, is an error.
/// Empty when the dir is absent.
// trace:TASK-1717 trace:TASK-3804 | ai:claude
fn read_message_files_strict(dir: &Path) -> Result<Vec<(Message, Vec<u8>)>> {
    aida_core::mailbox::mailbox_dir_guard(dir)?; // trace:STORY-1843 | ai:claude
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading {}", dir.display()))?
            .path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let bytes =
            std::fs::read(&path).with_context(|| format!("reading message {}", path.display()))?;
        let msg = aida_core::mailbox::parse_message_file(&path, &bytes)
            .with_context(|| format!("message {} is not valid", path.display()))?;
        out.push((msg, bytes));
    }
    Ok(out)
}

/// Every message in the LOCAL and CANONICAL layers, for a decision that must
/// not mistake an unreadable or malformed message for an absent one (the
/// once-per-head repair refusal). Any read or parse failure is an error;
/// inbox views keep using the tolerant readers.
// trace:TASK-3804 | ai:claude
pub(crate) fn read_all_messages_strict(project_root: &Path) -> Result<Vec<Message>> {
    let home = mailbox_home(project_root);
    let mut out: Vec<Message> = read_message_files_strict(&mailbox_dir(home.root()))?
        .into_iter()
        .map(|(msg, _)| msg)
        .collect();
    out.extend(
        read_message_files_strict(&canonical_dir(&project_root.join(".aida-store")))?
            .into_iter()
            .map(|(msg, _)| msg),
    );
    Ok(out)
}

/// Read every message in the LOCAL layer.
pub fn read_local_messages(project_root: &Path) -> Result<Vec<Message>> {
    read_messages_in(&mailbox_dir(project_root))
}

/// Read every message in the CANONICAL (orphan-store) layer.
pub fn read_canonical_messages(store_root: &Path) -> Result<Vec<Message>> {
    read_messages_in(&canonical_dir(store_root))
}

/// Digest the local layer into the canonical layer: write every local message
/// whose id is not already canonical into `<store_root>/mailbox/`. Append-only
/// + id-keyed, so it is idempotent (re-running digests nothing new) and two
///   agents digesting concurrently merge without edit conflict. Returns the count
///   newly written; the CALLER stages + commits the orphan-store change.
///   trace:TASK-605 | ai:claude
#[cfg(test)]
pub(crate) fn digest_local_to_canonical(store_root: &Path, project_root: &Path) -> Result<usize> {
    let permit = aida_core::mailbox_lifecycle::admit_canonical_publication(project_root)?;
    let local = read_local_messages(project_root)?;
    digest_snapshot_to_canonical(store_root, &local, &permit)
}

/// Write the already-read local messages `local` into the canonical layer,
/// comparing each against the canonical copy re-read under the store write
/// lock: a message is written only when it is new or carries a higher state
/// rank (a newer canonical tombstone is never overwritten by stale local
/// state). Takes the store write lock itself (re-entrant), so a direct call
/// cannot write canonical files outside a store-writer transaction; callers
/// that also stage and commit hold the lock across both. `permit` is the
/// publication's admission, taken before the store lock.
// trace:TASK-1717 trace:STORY-1843 | ai:claude
pub(crate) fn digest_snapshot_to_canonical(
    store_root: &Path,
    local: &[Message],
    permit: &CanonicalPermit,
) -> Result<usize> {
    aida_core::db::with_store_write_lock(store_root, || {
        write_snapshot_locked(store_root, local, Some(permit))
    })
}

/// How many canonical files [`digest_snapshot_to_canonical`] would write for
/// `local`, read without the store write lock and writing nothing.
// trace:BUG-3150 | ai:claude
pub(crate) fn snapshot_writes_pending(store_root: &Path, local: &[Message]) -> Result<usize> {
    write_snapshot_locked(store_root, local, None)
}

/// `permit` None counts the writes without making them.
fn write_snapshot_locked(
    store_root: &Path,
    local: &[Message],
    permit: Option<&CanonicalPermit>,
) -> Result<usize> {
    use std::collections::HashMap;
    let canonical_by_id: HashMap<String, (Message, bool)> =
        read_canonical_messages_strict(store_root)?
            .into_iter()
            .map(|(m, stamped)| (m.id.clone(), (m, stamped)))
            .collect();
    let local_by_id: HashMap<&str, &Message> = local.iter().map(|m| (m.id.as_str(), m)).collect();
    let cdir = canonical_dir(store_root);
    let mut written = 0usize;
    for msg in local {
        let should_write = match canonical_by_id.get(&msg.id) {
            None => true,
            Some((canonical, _)) => message_state_rank(msg) > message_state_rank(canonical),
        };
        if !should_write {
            continue;
        }
        permit
            .map(|p| write_message_in(&cdir, msg, p))
            .transpose()?;
        written += 1;
    }
    // A canonical file with no time of its own (or a seconds-scale one) is
    // stamped once, here, rather than dated by its checkout mtime, which
    // changes on every pull: the local copy's time when it has one, else the
    // fallback it was read with. trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
    for (canonical, _) in canonical_by_id.values().filter(|(_, stamped)| !stamped) {
        let superseded = local_by_id
            .get(canonical.id.as_str())
            .is_some_and(|l| message_state_rank(l) > message_state_rank(canonical));
        if superseded {
            continue; // rewritten from the local copy above
        }
        let timestamp = local_by_id
            .get(canonical.id.as_str())
            .map(|l| l.timestamp)
            .filter(|ts| timestamp_is_known(*ts))
            .unwrap_or(canonical.timestamp);
        if !timestamp_is_known(timestamp) {
            continue;
        }
        let stamped = Message {
            timestamp,
            ..canonical.clone()
        };
        permit
            .map(|p| write_message_in(&cdir, &stamped, p))
            .transpose()?;
        written += 1;
    }
    Ok(written)
}

// trace:STORY-583 | ai:codex
pub(crate) fn write_message_marker(project_root: &Path, msg: &Message) -> Result<()> {
    write_message(project_root, msg)
}

/// Per-agent read-watermark directory: `<project_root>/.aida/mailbox/.read/`.
/// One file per agent (`<agent>.txt`) holding the timestamp (epoch millis) of
/// the newest message that agent has seen. Lets the operator overview compute
/// unread counts without mutating the append-only message model. Lives under
/// the existing `.aida/*` deny-by-default gitignore — local runtime state.
/// trace:STORY-539 | ai:claude
fn read_marker_dir(project_root: &Path) -> PathBuf {
    mailbox_dir(project_root).join(".read")
}

/// Read one agent's read-watermark (epoch millis of newest seen message), or
/// `None` if the agent has never read its inbox.
pub(crate) fn read_watermark(project_root: &Path, agent: &str) -> Option<i64> {
    let path = read_marker_dir(project_root).join(format!("{}.txt", sanitize_id(agent)));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

/// Set one agent's read-watermark to `ts` (epoch millis). Monotonic: never
/// lowers an existing watermark, so re-reading an older view doesn't "un-read"
/// newer messages. trace:STORY-539 | ai:claude
pub(crate) fn set_watermark(project_root: &Path, agent: &str, ts: i64) -> Result<()> {
    let dir = read_marker_dir(project_root);
    // trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
    aida_core::mailbox::ensure_local_mailbox_dir(project_root).with_context(|| {
        format!(
            "creating mailbox dir {}",
            mailbox_dir(project_root).display()
        )
    })?;
    // trace:BUG-2921 | ai:claude
    mail_dir_builder()
        .recursive(true)
        .create(&dir)
        .with_context(|| format!("creating read-marker dir {}", dir.display()))?;
    let path = dir.join(format!("{}.txt", sanitize_id(agent)));
    let current = read_watermark(project_root, agent).unwrap_or(i64::MIN);
    if ts <= current {
        return Ok(());
    }
    aida_core::write_atomic_mode(&path, ts.to_string().as_bytes(), MAIL_FILE_MODE)
        .with_context(|| format!("writing read-marker {}", path.display()))?;
    let seen_path = read_marker_dir(project_root).join(format!("{}.seen", sanitize_id(agent)));
    aida_core::write_atomic_mode(
        &seen_path,
        chrono::Utc::now().timestamp_millis().to_string().as_bytes(),
        MAIL_FILE_MODE,
    )
    .with_context(|| format!("writing read timestamp {}", seen_path.display()))?;
    Ok(())
}

/// Wall-clock time when this identity last advanced its read watermark.
// trace:TASK-1271 | ai:codex
pub(crate) fn read_last_seen(project_root: &Path, agent: &str) -> Option<i64> {
    let path = read_marker_dir(project_root).join(format!("{}.seen", sanitize_id(agent)));
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Record per-message acknowledgement times so read-latency history is exact.
// trace:TASK-1271 | ai:codex
pub(crate) fn record_seen(project_root: &Path, agent: &str, message_ids: &[&str]) -> Result<()> {
    let dir = mailbox_dir(project_root)
        .join(".read-receipts")
        .join(sanitize_id(agent));
    aida_core::mailbox::ensure_local_mailbox_dir(project_root)?; // trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
    mail_dir_builder().recursive(true).create(&dir)?; // trace:BUG-2921 | ai:claude
    let now = chrono::Utc::now().timestamp_millis().to_string();
    for id in message_ids {
        let path = dir.join(format!("{}.txt", sanitize_id(id)));
        if !path.exists() {
            aida_core::write_atomic_mode(&path, now.as_bytes(), MAIL_FILE_MODE)?;
        }
    }
    Ok(())
}

pub(crate) fn read_receipts(
    project_root: &Path,
    agent: &str,
) -> std::collections::HashMap<String, i64> {
    let dir = mailbox_dir(project_root)
        .join(".read-receipts")
        .join(sanitize_id(agent));
    let mut out = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(ts) = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .trim()
            .parse()
        {
            out.insert(id.to_string(), ts);
        }
    }
    out
}

/// Unread mail for one recipient: how many, and the oldest one's timestamp
/// (epoch millis).
// trace:TASK-1492 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecipientUnread {
    pub(crate) count: i64,
    pub(crate) oldest_ts: i64,
}

/// What an inspection prints when its [`ReadEvidence`] is partial.
pub(crate) const PARTIAL_EVIDENCE_NOTE: &str =
    "partial read evidence: some read receipts could not be inspected, so unread counts may include mail already read";
const SHORT_READ: fn() -> ReadLimits = ReadLimits::explicit_read;

// trace:BUG-2986 | ai:codex
fn receipt_root_limit(soft: Option<libc::rlim_t>) -> usize {
    // One open directory per folder per recipient (2,048 × 512 = 1,048,576).
    soft.filter(|&limit| limit >= 1_048_576)
        .map_or(512, |_| 2_048)
}

/// Read evidence for the fleet-wide counters that count every recipient's
/// mail (night-shift latency, maintenance predicates, launch context, the
/// dead-letter list, operator inspection): a message is read when it is at
/// or below the recipient's legacy watermark in this checkout, or when any
/// product worktree holds a per-ID receipt for it (the receipt evidence of
/// the logical snapshot, which is all an inbox read writes since STORY-1843
/// B2b). Receipts are looked up per (recipient, message ID), only for mail
/// the watermark leaves unread; a lookup that cannot be answered counts the
/// message unread and makes the evidence [`partial`](Self::partial).
// trace:STORY-1843 | ai:claude
pub struct ReadEvidence {
    pub(crate) watermarks: std::collections::HashMap<String, i64>,
    receipts: aida_core::mailbox_logical::ReceiptInspector,
    watermarks_unreadable: bool,
    #[cfg(test)]
    limits: fn() -> ReadLimits,
}

impl ReadEvidence {
    /// Watermarks from `project_root`; receipts from every product worktree
    /// of its repository. A missing watermark directory is empty; an
    /// unreadable one is an error.
    // trace:BUG-2986 | ai:codex
    pub fn load(project_root: &Path) -> Result<Self> {
        Ok(Self::load_with(
            project_root,
            read_all_watermarks(project_root)?,
        ))
    }

    /// [`load`](Self::load) with watermarks the caller already read.
    // trace:STORY-4595 | ai:claude
    pub(crate) fn load_with(project_root: &Path, watermarks: HashMap<String, i64>) -> Self {
        let limits = || {
            // SAFETY: rlimit has integer fields, and getrlimit writes into it.
            let soft = unsafe {
                let mut limit = std::mem::zeroed::<libc::rlimit>();
                (libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0).then_some(limit.rlim_cur)
            };
            let mut limits = crate::mailbox_view::explicit_limits();
            limits.max_roots = receipt_root_limit(soft);
            limits
        };
        Self::with_watermarks(project_root, watermarks, false, limits)
    }

    /// Read with the short profile, propagating watermark errors.
    pub fn load_short(root: &Path) -> Result<Self> {
        let marks = read_all_watermarks(root)?;
        Ok(Self::with_watermarks(root, marks, false, SHORT_READ))
    }

    /// [`load`](Self::load) for unattended counters, failing closed: an
    /// unreadable watermark directory counts every message without a receipt
    /// as unread and marks the evidence partial, never as zero unread.
    pub(crate) fn load_fail_closed(project_root: &Path) -> Self {
        match read_all_watermarks(project_root) {
            Ok(watermarks) => Self::with_watermarks(project_root, watermarks, false, SHORT_READ),
            Err(_) => Self::with_watermarks(project_root, Default::default(), true, SHORT_READ),
        }
    }

    fn with_watermarks(
        project_root: &Path,
        watermarks: std::collections::HashMap<String, i64>,
        watermarks_unreadable: bool,
        limits: fn() -> ReadLimits,
    ) -> Self {
        let store = project_root.join(".aida-store");
        let store = std::fs::symlink_metadata(&store).is_ok().then_some(store);
        let receipts = match MailboxContext::resolve_or_local(project_root, store.as_deref()) {
            Ok(ctx) => ReceiptInspector::new(&ctx, &limits()),
            Err(_) => ReceiptInspector::unavailable(),
        };
        Self {
            watermarks,
            receipts,
            watermarks_unreadable,
            #[cfg(test)]
            limits,
        }
    }

    /// Whether some read evidence could not be established: the watermarks
    /// were unreadable, or a receipt lookup could not be answered. Partial
    /// evidence only ever over-counts unread mail.
    pub fn partial(&self) -> bool {
        self.watermarks_unreadable || self.receipts.partial()
    }

    /// When `key` read `msg` according to a per-ID receipt in any product
    /// worktree; `None` when no receipt was found (or one could not be read).
    pub(crate) fn receipt_at(&self, key: &str, msg: &Message) -> Option<i64> {
        match self.receipts.lookup(key, &msg.id) {
            aida_core::mailbox_logical::ReceiptLookup::Read { at } => Some(at),
            _ => None,
        }
    }

    /// Whether `key` has a receipt for `msg` in any product worktree or the
    /// receipt anchor (an anchored ACK of legacy mail carries no read time).
    pub(crate) fn receipted(&self, key: &str, msg: &Message) -> bool {
        matches!(
            self.receipts.lookup(key, &msg.id),
            aida_core::mailbox_logical::ReceiptLookup::Read { .. }
                | aida_core::mailbox_logical::ReceiptLookup::ReadUntimed
        )
    }

    fn watermarked(&self, key: &str, msg: &Message) -> bool {
        self.watermarks
            .get(key)
            .is_some_and(|mark| msg.timestamp <= *mark)
    }

    /// Whether `key` has read `msg`: legacy watermark, else receipt.
    pub fn read_by(&self, key: &str, msg: &Message) -> bool {
        self.watermarked(key, msg) || self.receipted(key, msg)
    }

    pub(crate) fn list_read_by(&self, key: &str, m: &Message, reads: &HashSet<String>) -> bool {
        if matches!(&m.to, aida_core::mailbox::Recipient::Agent(to) if to.starts_with("seat:")) {
            return reads.contains(&m.id);
        }
        reads.contains(&m.id) || self.read_by(key, m)
    }

    /// Add to `reads` the mail to a handle that a recipient of that handle
    /// (current or earlier, live or retired record) has a receipt for. True
    /// when a handle record could not be read.
    // trace:BUG-2986 | ai:claude
    pub(crate) fn add_handle_reads(
        &self,
        root: &Path,
        mail: &[Message],
        reads: &mut HashSet<String>,
    ) -> bool {
        use aida_core::mailbox_delivery::RecipientUuid;
        let mut partial = false;
        let mut keys: HashMap<&str, Vec<String>> = HashMap::new();
        for m in mail.iter().filter(|m| !m.deleted && !m.archived) {
            let aida_core::mailbox::Recipient::Agent(to) = &m.to else {
                continue;
            };
            let keys = keys.entry(to).or_insert_with(|| {
                if crate::agent_handle::handle_spelling_rejection(to).is_some() {
                    return Vec::new();
                }
                let record = crate::agent_handle::checked_reservation(root, to);
                partial |= record.is_err();
                let ids = record.ok().flatten().into_iter();
                ids.flat_map(|r| r.previous_recipients.into_iter().chain([r.recipient_id]))
                    .filter_map(|id| Some(RecipientUuid::parse(&id)?.receipt_key()))
                    .collect()
            });
            if keys.iter().any(|key| self.receipted(key, m)) {
                reads.insert(m.id.clone());
            }
        }
        partial
    }

    /// `messages` without the ones `key` holds a receipt for, so a
    /// watermark-only core helper sees receipt reads as read. Mail the
    /// watermark already covers needs no lookup.
    pub(crate) fn without_receipted_for(&self, key: &str, messages: &[Message]) -> Vec<Message> {
        messages
            .iter()
            .filter(|m| self.watermarked(key, m) || !self.receipted(key, m))
            .cloned()
            .collect()
    }
}

// trace:BUG-2986 | ai:codex
pub(crate) fn seat_reads(
    root: &Path,
    store: &Path,
    mail: &[Message],
    roles: &HashSet<String>,
) -> (HashSet<String>, bool) {
    use aida_core::mailbox::Recipient;
    use aida_core::mailbox_logical::{seat_list_reads, MailboxContext};
    let visible = mail.iter().filter(|m| !m.deleted && !m.archived);
    let candidates = visible.filter_map(|m| match &m.to {
        Recipient::Agent(to) if to.starts_with("seat:") || roles.contains(&crate::mail_key(to)) => {
            Some((m.id.as_str(), to.as_str()))
        }
        _ => None,
    });
    let seats: BTreeMap<_, _> = candidates.collect();
    if seats.is_empty() {
        return Default::default();
    }
    let home = mailbox_home(root);
    let limits = crate::mailbox_view::explicit_limits();
    MailboxContext::resolve_or_local(home.root(), Some(store))
        .map(|ctx| seat_list_reads(&ctx, seats, &limits))
        .unwrap_or((Default::default(), true))
}

/// PURE: per agent recipient, the unread messages in an already-merged
/// (`merge_dedup`) mailbox, measured against each recipient's read
/// watermark and receipts. Deleted, retracted and archived messages never
/// count; mail to a non-agent recipient is not per-seat mail.
// trace:TASK-1492 trace:STORY-1843 | ai:claude
pub(crate) fn unread_by_recipient(
    merged: &[Message],
    evidence: &ReadEvidence,
) -> std::collections::BTreeMap<String, RecipientUnread> {
    let mut out: std::collections::BTreeMap<String, RecipientUnread> = Default::default();
    for m in merged {
        if m.deleted || m.retracted || m.archived {
            continue;
        }
        let aida_core::mailbox::Recipient::Agent(to) = &m.to else {
            continue;
        };
        if m.timestamp <= evidence.watermarks.get(to).copied().unwrap_or(0)
            || evidence.receipted(to, m)
        {
            continue;
        }
        let slot = out.entry(to.clone()).or_insert(RecipientUnread {
            count: 0,
            oldest_ts: m.timestamp,
        });
        slot.count += 1;
        slot.oldest_ts = slot.oldest_ts.min(m.timestamp);
    }
    out
}

/// Per recipient, the unread mail read the same way the `when` predicate
/// snapshot reads it (local + canonical layers through `merge_dedup`, then
/// [`ReadEvidence`]). Unlike the snapshot, a read failure is an error: an
/// unattended escalation must not mistake an unreadable mailbox for an empty
/// one. Receipts are looked up per message ID; a lookup a worktree could not
/// answer only leaves that read uncounted, as the watermark-only read did.
// trace:TASK-1492 trace:STORY-1843 | ai:claude
pub(crate) fn oldest_unread_by_recipient(
    project_root: &Path,
    store_root: &Path,
) -> Result<std::collections::BTreeMap<String, RecipientUnread>> {
    let local = read_local_messages(project_root)?;
    let canonical = read_canonical_messages(store_root)?;
    let merged = aida_core::mailbox::merge_dedup(&local, &canonical);
    let evidence = ReadEvidence::load_short(project_root)?;
    Ok(unread_by_recipient(&merged, &evidence))
}

/// Read every recorded read-watermark, keyed by agent id. Absent dir → empty.
pub(crate) fn read_all_watermarks(
    project_root: &Path,
) -> Result<std::collections::HashMap<String, i64>> {
    let dir = read_marker_dir(project_root);
    let mut out = std::collections::HashMap::new();
    if !dir.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(ts) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
        {
            out.insert(stem.to_string(), ts);
        }
    }
    Ok(out)
}

/// Keep a message id safe as a filename component (ids are uuid/HLC strings, but
/// be defensive against path separators / traversal in a hand-set id).
// trace:STORY-1843 | ai:codex
pub(crate) fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aida_core::mailbox::{inbox_for, Recipient};
    use tempfile::tempdir;

    fn msg(id: &str, from: &str, to: Recipient, ts: i64) -> Message {
        Message {
            subject: None,
            id: id.to_string(),
            thread_id: "t1".to_string(),
            from: from.to_string(),
            to,
            timestamp: ts,
            in_reply_to: None,
            body: format!("body-{id}"),
            urgent: false,
            intent: aida_core::mailbox::Intent::Fyi,
            retracted: false,
            deleted: false,
            archived: false,
            from_source: aida_core::mailbox::SenderSource::Explicit,
            from_role: None,
            from_seat: None,
            from_session: None,
            from_vendor: None,
            relayed_from: None,
        }
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-018 | ai:codex
    #[test]
    fn store_sync_refuses_interrupted_merge_before_writing() {
        use aida_core::allocation_authority::{write_mode, AllocationRole};
        use aida_core::db::{with_store_write_lock, DatabaseBackend, GitBackend};
        use aida_core::{git_ops, Requirement, RequirementStatus};
        let req = || Requirement::new("keep this spec".into(), String::new());
        for conflict in [false, true] {
            let root = tempdir().unwrap();
            let store = root.path().join(".aida-store");
            let git = |repo: &Path, args: &[&str]| {
                let out = crate::test_git::git_command()
                    .current_dir(repo)
                    .args(args)
                    .output()
                    .unwrap();
                let expected = i32::from(args.contains(&"--no-commit") && conflict);
                assert_eq!(out.status.code(), Some(expected), "{out:?}");
                String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
            };
            crate::test_git::commit_fixture(root.path());
            git_ops::configure_user(root.path(), "Test", "test@example.com").unwrap();
            git_ops::create_store_worktree(root.path(), ".aida-store", "aida-store").unwrap();
            write_mode(root.path(), AllocationRole::Root, None).unwrap();
            let backend = GitBackend::new(&store).unwrap();
            let original = backend.add_requirement(req()).unwrap();
            let ledger = "schedule/job.yaml";
            std::fs::create_dir(store.join("schedule")).unwrap();
            let write = |path, value| std::fs::write(store.join(path), value).unwrap();
            let read = |path: &str| std::fs::read(store.join(path)).unwrap();
            write("schedule/modified", "base");
            git(&store, &["add", "schedule/modified"]);
            git(&store, &["commit", "-qm", "base"]);
            git(&store, &["checkout", "-qb", "incoming"]);
            write(ledger, "last_run: 2026-12-06T12:00:00Z\n");
            git(&store, &["add", ledger]);
            git(&store, &["commit", "-qm", "incoming"]);
            git(&store, &["checkout", "-q", "aida-store"]);
            let local = if conflict { ledger } else { "local" };
            write(local, "last_run: 2026-12-06T11:00:00Z\n");
            git(&store, &["add", local]);
            git(&store, &["commit", "-qm", "local"]);
            git(&store, &["tag", "MERGE_HEAD"]);
            let gitdir = git_ops::worktree_gitdir_path(&store).unwrap();
            let marker = gitdir.join("MERGE_HEAD");
            std::fs::create_dir(&marker).unwrap();
            assert!(with_store_write_lock(&store, || Ok(())).is_err());
            std::fs::remove_dir(&marker).unwrap();
            with_store_write_lock(&store, || {
                git(&store, &["merge", "--no-commit", "incoming"]);
                with_store_write_lock(&store, || Ok(()))
            })
            .unwrap();
            write("schedule/modified", "unstaged");
            write("staged", "staged change");
            write("untracked", "untracked change");
            git(&store, &["add", "staged"]);
            write_message(root.path(), &msg("m", "s", Recipient::Broadcast, 10)).unwrap();
            let snapshot = || {
                let files = git(&store, &["ls-files", "-co", "--exclude-standard"]);
                (
                    git(&store, &["rev-parse", "HEAD"]),
                    std::fs::read(gitdir.join("index")).unwrap(),
                    std::fs::read(&marker).unwrap(),
                    files.lines().map(read).collect::<Vec<_>>(),
                    files,
                )
            };
            let before = snapshot();
            let mut edited = original.clone();
            edited.status = RequirementStatus::Completed;
            for error in [
                backend.add_requirement(req()).unwrap_err(),
                backend.update_requirement(&edited).unwrap_err(),
                backend.queue_clear("sender", false).unwrap_err(),
                digest_local_to_canonical(&store, root.path()).unwrap_err(),
                git_ops::commit_pending_store_changes_on_host(&store).unwrap_err(),
            ] {
                let expected = format!("Refusing AIDA store write. Nothing was written. An earlier store merge was interrupted. Save uncommitted store files first (aborting can discard staged changes), then run `git -C {} merge --abort`. With a clean store worktree, run `aida remote reconcile --execute`.", store.display());
                assert_eq!(error.to_string(), expected);
            }
            assert_eq!(snapshot(), before);
            assert_eq!(backend.list_requirements(false).unwrap().len(), 1);
            git(&store, &["merge", "--abort"]);
            assert_eq!(read("schedule/modified"), b"unstaged");
            assert_eq!(read("untracked"), b"untracked change");
            assert!(!store.join("staged").exists());
            git(&store, &["restore", "schedule/modified"]);
            std::fs::remove_file(store.join("untracked")).unwrap();
            git_ops::merge_union_auto(&store, "incoming", "reconcile").unwrap();
            backend.add_requirement(req()).unwrap();
            assert!(backend.get_requirement(&original.id).unwrap().is_some());
        }
    }

    #[test]
    fn write_then_read_roundtrips_all_messages() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_message(
            root,
            &msg("m1", "codex", Recipient::Agent("claude".into()), 10),
        )
        .unwrap();
        write_message(root, &msg("m2", "agy", Recipient::Broadcast, 20)).unwrap();

        let all = read_local_messages(root).unwrap();
        assert_eq!(all.len(), 2);
        // The pure core composes over what we read back.
        let inbox: Vec<&str> = inbox_for("claude", &all)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(
            inbox,
            vec!["m1", "m2"],
            "direct + broadcast land in claude's inbox"
        );
    }

    // trace:BUG-2218 | ai:codex
    #[cfg(unix)]
    #[test]
    fn bug_2218_read_only_mailbox_names_path_and_reason() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let mailbox = mailbox_dir(dir.path());
        std::fs::create_dir_all(&mailbox).unwrap();
        std::fs::set_permissions(&mailbox, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = write_message(
            dir.path(),
            &msg("refused", "sender", Recipient::Broadcast, 1),
        );
        std::fs::set_permissions(&mailbox, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Root can write mode-0555 directories; exercise this under an ordinary uid.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(&mailbox.join("refused.json").display().to_string()),
            "{error}"
        );
        assert!(error.contains("Permission denied"), "{error}");
        assert!(read_local_messages(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn read_is_empty_when_no_mailbox_dir() {
        let dir = tempdir().unwrap();
        assert!(read_local_messages(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn unparseable_file_is_skipped_not_fatal() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_message(root, &msg("good", "x", Recipient::Broadcast, 1)).unwrap();
        std::fs::write(mailbox_dir(root).join("junk.json"), b"{not valid json").unwrap();
        let all = read_local_messages(root).unwrap();
        assert_eq!(all.len(), 1, "the good message survives a junk neighbor");
        assert_eq!(all[0].id, "good");
    }

    #[test]
    fn sanitize_id_neutralizes_path_separators() {
        assert_eq!(sanitize_id("../../etc/passwd"), "______etc_passwd");
        assert_eq!(sanitize_id("0193-abc_DEF"), "0193-abc_DEF");
    }

    #[test]
    fn digest_writes_new_messages_to_canonical_and_is_idempotent() {
        // trace:TASK-605 | ai:claude — local and canonical are separate dirs.
        let proj = tempdir().unwrap();
        let store = tempdir().unwrap();
        write_message(proj.path(), &msg("a", "codex", Recipient::Broadcast, 10)).unwrap();
        write_message(proj.path(), &msg("b", "agy", Recipient::Broadcast, 20)).unwrap();

        // First digest writes both into the canonical layer.
        let n = digest_local_to_canonical(store.path(), proj.path()).unwrap();
        assert_eq!(n, 2);
        let canon = read_canonical_messages(store.path()).unwrap();
        assert_eq!(canon.len(), 2);
        assert!(canon.iter().any(|m| m.id == "a") && canon.iter().any(|m| m.id == "b"));

        // Re-digesting writes nothing new (idempotent, id-keyed).
        assert_eq!(
            digest_local_to_canonical(store.path(), proj.path()).unwrap(),
            0
        );

        // A new local message digests incrementally.
        write_message(proj.path(), &msg("c", "claude", Recipient::Broadcast, 30)).unwrap();
        assert_eq!(
            digest_local_to_canonical(store.path(), proj.path()).unwrap(),
            1
        );
        assert_eq!(read_canonical_messages(store.path()).unwrap().len(), 3);
    }

    /// A canonical message with no time of its own is stamped once at sync,
    /// from its local copy when there is one, so its date stops following
    /// the checkout mtime; a second sync has nothing left to stamp.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
    #[test]
    fn bug_032_sync_stamps_unstamped_canonical_mail_once() {
        let proj = tempdir().unwrap();
        let store = tempdir().unwrap();
        let cdir = canonical_dir(store.path());
        std::fs::create_dir_all(&cdir).unwrap();
        let put_unstamped = |m: &Message| {
            let mut value = serde_json::to_value(m).unwrap();
            value.as_object_mut().unwrap().remove("timestamp");
            std::fs::write(
                cdir.join(format!("{}.json", m.id)),
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
        };
        let to = || Recipient::Agent("claude".into());
        put_unstamped(&msg("bare", "codex", to(), 0));
        let twin = msg("twin", "codex", to(), 1_793_000_000_000);
        put_unstamped(&twin);
        write_message(proj.path(), &twin).unwrap();

        assert_eq!(
            digest_local_to_canonical(store.path(), proj.path()).unwrap(),
            2
        );
        let raw = |id: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(cdir.join(format!("{id}.json"))).unwrap())
                .unwrap()
        };
        assert!(raw("bare")["timestamp"].as_i64().unwrap() > 1_700_000_000_000);
        assert_eq!(raw("twin")["timestamp"], 1_793_000_000_000_i64);
        assert_eq!(
            digest_local_to_canonical(store.path(), proj.path()).unwrap(),
            0,
            "stamped once"
        );
    }

    // trace:STORY-583 | ai:codex
    #[test]
    fn digest_writes_delete_marker_for_already_synced_message() {
        let proj = tempdir().unwrap();
        let store = tempdir().unwrap();
        let original = msg("a", "codex", Recipient::Broadcast, 10);
        write_message(proj.path(), &original).unwrap();
        assert_eq!(
            digest_local_to_canonical(store.path(), proj.path()).unwrap(),
            1
        );

        let marker = Message {
            deleted: true,
            body: String::new(),
            ..original
        };
        write_message_marker(proj.path(), &marker).unwrap();
        assert_eq!(
            digest_local_to_canonical(store.path(), proj.path()).unwrap(),
            1
        );

        let canon = read_canonical_messages(store.path()).unwrap();
        assert_eq!(canon.len(), 1);
        assert!(canon[0].deleted);
    }

    #[test]
    fn watermark_roundtrips_and_is_monotonic() {
        // trace:STORY-539 | ai:claude
        let dir = tempdir().unwrap();
        let root = dir.path();
        assert_eq!(read_watermark(root, "claude"), None, "never read → None");
        set_watermark(root, "claude", 50).unwrap();
        assert_eq!(read_watermark(root, "claude"), Some(50));
        // A lower value never lowers the watermark.
        set_watermark(root, "claude", 10).unwrap();
        assert_eq!(read_watermark(root, "claude"), Some(50));
        // A higher value advances it.
        set_watermark(root, "claude", 99).unwrap();
        assert_eq!(read_watermark(root, "claude"), Some(99));
    }

    #[test]
    fn read_all_watermarks_collects_every_agent() {
        // trace:STORY-539 | ai:claude
        let dir = tempdir().unwrap();
        let root = dir.path();
        assert!(read_all_watermarks(root).unwrap().is_empty());
        set_watermark(root, "claude", 10).unwrap();
        set_watermark(root, "codex", 20).unwrap();
        let all = read_all_watermarks(root).unwrap();
        assert_eq!(all.get("claude"), Some(&10));
        assert_eq!(all.get("codex"), Some(&20));
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn read_markers_do_not_leak_into_message_reads() {
        // The `.read/` subdir must not be parsed as messages.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_message(root, &msg("m1", "codex", Recipient::Broadcast, 10)).unwrap();
        set_watermark(root, "claude", 10).unwrap();
        let all = read_local_messages(root).unwrap();
        assert_eq!(all.len(), 1, "read-markers are not messages");
    }

    #[test]
    fn bug_2986_receipt_load_limits() {
        let dir = tempdir().unwrap();
        let explicit = (ReadEvidence::load(dir.path()).unwrap().limits)();
        let short = (ReadEvidence::load_short(dir.path()).unwrap().limits)();
        let unattended = (ReadEvidence::load_fail_closed(dir.path()).limits)();
        assert_eq!(explicit.max_entries, 65_536);
        assert_eq!(short.max_entries, 65_536);
        assert_eq!(unattended.max_roots, 512);
        assert_eq!(receipt_root_limit(Some(1_048_575)), 512);
        assert_eq!(receipt_root_limit(Some(1_048_576)), 2_048);
        assert_eq!(receipt_root_limit(None), 512);
    }

    #[test]
    fn bug_2986_list_uses_holder_receipts_for_seat_rows() {
        let dir = tempdir().unwrap();
        let evidence = ReadEvidence::load(dir.path()).unwrap();
        let msg = msg("m", "sender", Recipient::Agent("seat:s".into()), 10);
        assert!(evidence.list_read_by("seat:s", &msg, &["m".into()].into()));
    }
}
