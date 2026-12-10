//! Relay end notices (STORY-1843 D2b): the durable outbox.
//!
//! When a relay run ends with mail its sessions never read, the mail stays
//! with the run (never deleted, renamed or acknowledged) and the people who
//! sent it are told. Each notice is one outbox entry keyed by (run UUID,
//! terminal generation, original delivery, destination intent), created
//! with create-new under the handle namespace lock, so a crash or a retry
//! never inserts a second logical notice. One entry goes to the sender and
//! one to the advisor role; a sender who is also an advisor is told once. A
//! delivery that is itself an end notice gets no notice: a bounce is never
//! bounced.
//!
//! Lock order: entries are inserted and marked under the namespace lock;
//! the notice mail itself is written with no lock held, because a mailbox
//! write takes the mailbox Lifecycle lock, which is never taken under the
//! namespace lock. A destination that cannot be resolved now (a dead or
//! unknown sender, no live advisor) stays pending and visible
//! (`aida relay-mail outbox`), and is retried by the next `relay-mail end`,
//! `relay-mail bind` or `aida agent gc`. Ordinary recipient resolution is
//! never weakened to force a notice through.
// trace:STORY-1843 | ai:claude

use super::*;
use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
use aida_core::mailbox_logical::{MailboxContext, ReadLimits, RelayRunDelivery};
use sha2::{Digest, Sha256};

const OUTBOX_DIR: &str = "outbox";
const OUTBOX_SCHEMA: u32 = 1;
const MAX_OUTBOX_ENTRIES: usize = 4096;
const MAX_OUTBOX_ENTRY_BYTES: u64 = 65536;
const ADVISOR_ROLE: &str = "advisor";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DestinationKind {
    Sender,
    Advisor,
}

/// Who a notice goes to. `intent` is stable from insertion on; `recipient`
/// is the sender's recipient UUID when its handle reservation named one at
/// insertion, and a notice is delivered only while that still holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Destination {
    pub(crate) kind: DestinationKind,
    pub(crate) intent: String,
    pub(crate) address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recipient: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "state")]
pub(crate) enum NoticeState {
    Pending {
        attempts: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_error: Option<String>,
    },
    Delivered {
        /// The notice message; `None` when the advisor notice was folded
        /// into the sender's (the sender is the only advisor reader).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        at: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OutboxEntry {
    pub(crate) schema: u32,
    pub(crate) key: String,
    pub(crate) run: String,
    pub(crate) label: String,
    pub(crate) terminal_generation: u64,
    pub(crate) terminal_reason: TerminalReason,
    pub(crate) delivery_id: String,
    pub(crate) message_id: String,
    pub(crate) thread_id: String,
    pub(crate) original_from: String,
    /// The original subject, for the sender's own notice only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) subject: Option<String>,
    pub(crate) destination: Destination,
    pub(crate) inserted_at: DateTime<Utc>,
    pub(crate) state: NoticeState,
}

impl OutboxEntry {
    pub(crate) fn pending(&self) -> bool {
        matches!(self.state, NoticeState::Pending { .. })
    }

    /// The notice message's ID: derived from the key, so a retried write
    /// replaces the same message rather than adding another.
    fn notice_message_id(&self) -> String {
        let h = &self.key;
        format!(
            "{}-{}-{}-{}-{}",
            &h[0..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..32]
        )
    }
}

fn outbox_key(run: &str, generation: u64, delivery: &str, intent: &str) -> String {
    let digest = Sha256::digest(format!("{run}\n{generation}\n{delivery}\n{intent}").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// A run's outbox: beside its live record, or in the archive once the run
/// is archived (nothing is written there after that).
fn outbox_dir(project_root: &Path, run_id: &str) -> PathBuf {
    let archived = ended_runs_dir(project_root).join(run_id);
    if archived.is_dir() {
        return archived.join(OUTBOX_DIR);
    }
    runs_dir(project_root).join(run_id).join(OUTBOX_DIR)
}

fn entry_path(project_root: &Path, run_id: &str, key: &str) -> PathBuf {
    outbox_dir(project_root, run_id).join(format!("{key}.json"))
}

fn load_entry(path: &Path) -> Result<Option<OutboxEntry>> {
    let Some(body) = agent_handle::read_allocation_text(path, MAX_OUTBOX_ENTRY_BYTES)? else {
        return Ok(None);
    };
    let entry: OutboxEntry = serde_json::from_str(&body).context("invalid relay outbox entry")?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if entry.schema != OUTBOX_SCHEMA || entry.key != stem {
        bail!(
            "relay outbox entry {} does not match its name",
            path.display()
        );
    }
    Ok(Some(entry))
}

/// A run's outbox as read: the entries that parsed, and a report line for
/// each entry that did not. An unreadable entry is skipped, never fatal,
/// and is never taken as delivered.
#[derive(Debug, Default)]
pub(crate) struct OutboxListing {
    pub(crate) entries: Vec<OutboxEntry>,
    pub(crate) unreadable: Vec<String>,
}

/// Every outbox entry of `run_id`, bounded.
// trace:STORY-1843 | ai:claude
pub(crate) fn read_outbox(project_root: &Path, run_id: &str) -> Result<OutboxListing> {
    let entries = match std::fs::read_dir(outbox_dir(project_root, run_id)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(OutboxListing::default()),
        Err(e) => return Err(e).context("reading relay outbox"),
    };
    let mut out = OutboxListing::default();
    for (n, entry) in entries.enumerate() {
        if n >= MAX_OUTBOX_ENTRIES {
            bail!("relay outbox entry budget exceeded for run {run_id}");
        }
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        match load_entry(&path) {
            Ok(Some(e)) => out.entries.push(e),
            Ok(None) => {}
            Err(e) => out.unreadable.push(format!(
                "relay run {run_id}: skipped outbox entry {}: {e:#}",
                path.display()
            )),
        }
    }
    out.entries
        .sort_by(|a, b| (a.inserted_at, &a.key).cmp(&(b.inserted_at, &b.key)));
    Ok(out)
}

/// The readable outbox entries of `run_id`.
#[cfg(test)]
pub(crate) fn list_entries(project_root: &Path, run_id: &str) -> Result<Vec<OutboxEntry>> {
    Ok(read_outbox(project_root, run_id)?.entries)
}

fn write_entry(project_root: &Path, entry: &OutboxEntry) -> Result<()> {
    let body = serde_json::to_string_pretty(entry)?;
    aida_core::write_atomic(
        &entry_path(project_root, &entry.run, &entry.key),
        body.as_bytes(),
    )
    .context("writing relay outbox entry")
}

/// Create `entry` unless its key exists. Exactly-once logical insertion.
fn create_entry(project_root: &Path, entry: &OutboxEntry) -> Result<bool> {
    use std::io::Write;
    let dir = outbox_dir(project_root, &entry.run);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating relay outbox {}", dir.display()))?;
    let path = entry_path(project_root, &entry.run, &entry.key);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e).context("creating relay outbox entry"),
    };
    file.write_all(serde_json::to_string_pretty(entry)?.as_bytes())?;
    file.sync_all()?;
    Ok(true)
}

fn store_root(project_root: &Path) -> PathBuf {
    project_root.join(".aida-store")
}

fn mailbox_context(project_root: &Path) -> Result<MailboxContext> {
    let store = store_root(project_root);
    let store = std::fs::symlink_metadata(&store).is_ok().then_some(store);
    MailboxContext::resolve_or_local(project_root, store.as_deref())
        .map_err(|code| anyhow::anyhow!("cannot read the relay run's mail: {code:?}"))
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct InsertReport {
    pub(crate) inserted: usize,
    /// Undelivered deliveries the snapshot could not fully observe; a later
    /// pass inserts what it missed under the same keys.
    pub(crate) partial: bool,
}

/// The destinations one undelivered delivery is reported to.
fn destinations(project_root: &Path, label: &str, d: &RelayRunDelivery) -> Vec<Destination> {
    let mut out = Vec::new();
    let from = d.from.trim();
    if !from.is_empty() && !from.eq_ignore_ascii_case(label) {
        let recipient = agent_handle::checked_reservation(project_root, from)
            .ok()
            .flatten()
            .and_then(|r| RecipientUuid::parse(&r.recipient_id))
            .map(|r| r.as_str().to_string());
        out.push(Destination {
            kind: DestinationKind::Sender,
            intent: format!("sender:{}", from.to_lowercase()),
            address: from.to_string(),
            recipient,
        });
    }
    if !from.eq_ignore_ascii_case(ADVISOR_ROLE) {
        out.push(Destination {
            kind: DestinationKind::Advisor,
            intent: format!("role:{ADVISOR_ROLE}"),
            address: ADVISOR_ROLE.to_string(),
            recipient: None,
        });
    }
    out
}

/// The notices an ending run owes: each undelivered delivery (never one
/// that is itself a notice) with each of its destinations. Taken with no
/// lock held.
pub(crate) struct NoticePlan {
    items: Vec<(RelayRunDelivery, Destination)>,
    complete: bool,
}

pub(crate) fn plan_end_notices(project_root: &Path, run: &RelayRun) -> Result<NoticePlan> {
    let uuid = RecipientUuid::parse(&run.run_id).context("relay run id is not a recipient UUID")?;
    let ctx = mailbox_context(project_root)?;
    let found = aida_core::mailbox_logical::relay_run_unread_deliveries(
        &ctx,
        &run.label,
        &uuid,
        &ReadLimits::explicit_read(),
    );
    let mut items = Vec::new();
    // With the receipt anchor unreadable, read mail looks unread: nothing
    // is planned until the anchor reads, rather than telling senders that
    // read mail was never read. trace:STORY-1843 | ai:claude
    if found.receipts_unknown {
        return Ok(NoticePlan {
            items,
            complete: false,
        });
    }
    // A delivery that is itself an end notice is never reported back.
    for d in found.unread.into_iter().filter(|d| !d.notice) {
        for destination in destinations(project_root, &run.label, &d) {
            items.push((d.clone(), destination));
        }
    }
    Ok(NoticePlan {
        items,
        complete: found.complete,
    })
}

/// Create the planned entries of ended `run` under the held namespace
/// lock. Keys already present are left as they are.
pub(crate) fn insert_planned(
    project_root: &Path,
    run: &RelayRun,
    plan: &NoticePlan,
    _lock: &agent_handle::NamespaceLock,
) -> Result<usize> {
    let Some(terminal) = &run.terminal else {
        return Ok(0);
    };
    let now = Utc::now();
    let mut inserted = 0;
    for (d, destination) in &plan.items {
        let entry = OutboxEntry {
            schema: OUTBOX_SCHEMA,
            key: outbox_key(
                &run.run_id,
                terminal.generation,
                &d.delivery_id,
                &destination.intent,
            ),
            run: run.run_id.clone(),
            label: run.label.clone(),
            terminal_generation: terminal.generation,
            terminal_reason: terminal.reason,
            delivery_id: d.delivery_id.clone(),
            message_id: d.message_id.clone(),
            thread_id: d.thread_id.clone(),
            original_from: d.from.clone(),
            subject: (destination.kind == DestinationKind::Sender)
                .then(|| d.subject.clone())
                .flatten(),
            destination: destination.clone(),
            inserted_at: now,
            state: NoticeState::Pending {
                attempts: 0,
                last_error: None,
            },
        };
        if create_entry(project_root, &entry)? {
            inserted += 1;
        }
    }
    Ok(inserted)
}

/// Insert the end notices of ended run `run_id` (a catch-up pass after the
/// terminal record). The snapshot is taken with no lock held.
pub(crate) fn insert_end_notices(project_root: &Path, run_id: &str) -> Result<InsertReport> {
    let Some(run) = load_run(project_root, run_id)? else {
        bail!("unknown relay run {run_id}");
    };
    if run.terminal.is_none() {
        return Ok(InsertReport::default());
    }
    let plan = plan_end_notices(project_root, &run)?;
    let mut report = InsertReport {
        inserted: 0,
        partial: !plan.complete,
    };
    if plan.items.is_empty() {
        return Ok(report);
    }
    let lock = agent_handle::lock_namespace(project_root)?;
    report.inserted = insert_planned(project_root, &run, &plan, &lock)?;
    Ok(report)
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct SettleReport {
    pub(crate) inserted: usize,
    /// Ended runs whose undelivered mail could not be fully read; retried.
    pub(crate) partial_runs: usize,
    pub(crate) delivered: usize,
    pub(crate) pending: usize,
    /// Settled runs moved out of the live records.
    pub(crate) archived: usize,
    /// Runs and outbox entries skipped this pass, with why; retried next
    /// pass.
    // trace:STORY-1843 | ai:claude
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) skipped: Vec<String>,
}

/// Maintenance for ended runs: insert any end notice not yet inserted
/// (until one complete pass after the run ended), then deliver every
/// pending notice. Run by `end`, `bind` and `aida agent gc`, never by send.
pub(crate) fn settle_ended_runs(project_root: &Path) -> Result<SettleReport> {
    debug_assert!(!agent_handle::namespace_lock_held());
    let mut report = SettleReport::default();
    for run in list_runs(project_root)?
        .into_iter()
        .filter(|r| r.terminal.is_some() && !r.notices_settled)
    {
        // One run that cannot be settled never stops the others.
        let inserted = match insert_end_notices(project_root, &run.run_id) {
            Ok(inserted) => inserted,
            Err(e) => {
                report
                    .skipped
                    .push(format!("relay run {}: {e:#}", run.run_id));
                continue;
            }
        };
        report.inserted += inserted.inserted;
        if inserted.partial {
            report.partial_runs += 1;
            continue;
        }
        let _lock = agent_handle::lock_namespace(project_root)?;
        if let Some(mut current) = load_run(project_root, &run.run_id)? {
            current.notices_settled = true;
            write_run(project_root, &current)?;
        }
    }
    let delivered = deliver_pending_notices(project_root)?;
    report.delivered = delivered.delivered;
    report.pending = delivered.pending;
    report.skipped.extend(delivered.skipped);
    report.archived = archive_settled_runs(project_root, &mut report.skipped)?;
    Ok(report)
}

/// Whether every notice of `run_id` is known to be delivered. An
/// unreadable entry is not known to be, so its run is not archived.
fn all_delivered(project_root: &Path, run_id: &str, skipped: &mut Vec<String>) -> bool {
    match read_outbox(project_root, run_id) {
        Ok(listing) => {
            let done =
                listing.unreadable.is_empty() && !listing.entries.iter().any(OutboxEntry::pending);
            skipped.extend(listing.unreadable);
            done
        }
        Err(e) => {
            skipped.push(format!("relay run {run_id}: {e:#}"));
            false
        }
    }
}

/// Archive every ended run whose notices are all inserted and delivered,
/// so it stops counting against the live-record budget. A run with a
/// pending or unreadable notice stays live and is retried by the next
/// maintenance pass.
fn archive_settled_runs(project_root: &Path, skipped: &mut Vec<String>) -> Result<usize> {
    let mut archived = 0;
    for run in list_runs(project_root)?
        .into_iter()
        // trace:BUG-2639 | ai:codex
        .filter(|r| r.terminal.is_some() && r.notices_settled && unresolved_fault(r).is_none())
    {
        if !all_delivered(project_root, &run.run_id, skipped) {
            continue;
        }
        let _lock = agent_handle::lock_namespace(project_root)?;
        let Some(current) = load_run(project_root, &run.run_id)? else {
            continue;
        };
        if !(current.terminal.is_some() && current.notices_settled)
            || unresolved_fault(&current).is_some()
            || !all_delivered(project_root, &run.run_id, &mut Vec::new())
        {
            continue;
        }
        archive_run(project_root, &current)?;
        archived += 1;
    }
    Ok(archived)
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct DeliverReport {
    pub(crate) delivered: usize,
    pub(crate) pending: usize,
    pub(crate) skipped: Vec<String>,
}

/// A notice ready to write: the message and its delivery record.
struct Prepared {
    message: aida_core::mailbox::Message,
    sidecar: Option<DeliverySidecar>,
}

#[cfg(test)]
thread_local! {
    /// Whether the namespace lock was held at each notice mail write.
    pub(crate) static LOCK_AT_MAIL_WRITE: std::cell::RefCell<Vec<bool>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Deliver every pending notice of every ended run. Never called with the
/// namespace lock held.
pub(crate) fn deliver_pending_notices(project_root: &Path) -> Result<DeliverReport> {
    let mut report = DeliverReport::default();
    let mut directory = None;
    for run in list_runs(project_root)?
        .into_iter()
        .filter(|r| r.terminal.is_some())
    {
        // An unreadable outbox or entry is reported and skipped; the rest
        // still deliver. trace:STORY-1843 | ai:claude
        let mut entries = match read_outbox(project_root, &run.run_id) {
            Ok(listing) => {
                report.skipped.extend(listing.unreadable);
                listing.entries
            }
            Err(e) => {
                report
                    .skipped
                    .push(format!("relay run {}: {e:#}", run.run_id));
                continue;
            }
        };
        if !entries.iter().any(OutboxEntry::pending) {
            continue;
        }
        let directory = match &mut directory {
            Some(d) => d,
            None => directory.insert(crate::mailbox_resolver::RecipientDirectory::load(
                project_root,
                &store_root(project_root),
            )?),
        };
        // Sender notices first, so an advisor notice sees whether the
        // sender's was delivered this pass.
        let mut order: Vec<usize> = (0..entries.len())
            .filter(|&i| entries[i].pending())
            .collect();
        order.sort_by_key(|&i| entries[i].destination.kind != DestinationKind::Sender);
        for i in order {
            let entry = entries[i].clone();
            let outcome = prepare(project_root, directory, &entry, &entries).and_then(|p| {
                let Some(p) = p else {
                    return Ok(None);
                };
                #[cfg(test)]
                LOCK_AT_MAIL_WRITE
                    .with(|v| v.borrow_mut().push(agent_handle::namespace_lock_held()));
                debug_assert!(!agent_handle::namespace_lock_held());
                crate::mailbox_store::write_message_with_deliveries(
                    project_root,
                    &p.message,
                    p.sidecar.as_ref(),
                )?;
                Ok(Some(p.message.id))
            });
            let _lock = agent_handle::lock_namespace(project_root)?;
            let path = entry_path(project_root, &entry.run, &entry.key);
            let mut current = match load_entry(&path) {
                Ok(Some(current)) => current,
                Ok(None) => continue,
                Err(e) => {
                    report.skipped.push(format!(
                        "relay run {}: skipped outbox entry {}: {e:#}",
                        entry.run,
                        path.display()
                    ));
                    continue;
                }
            };
            if !current.pending() {
                continue;
            }
            match outcome {
                Ok(message_id) => {
                    current.state = NoticeState::Delivered {
                        message_id,
                        at: Utc::now(),
                    };
                    report.delivered += 1;
                }
                Err(e) => {
                    let attempts = match current.state {
                        NoticeState::Pending { attempts, .. } => attempts + 1,
                        NoticeState::Delivered { .. } => unreachable!("checked pending"),
                    };
                    current.state = NoticeState::Pending {
                        attempts,
                        last_error: Some(format!("{e:#}")),
                    };
                    report.pending += 1;
                }
            }
            write_entry(project_root, &current)?;
            entries[i] = current;
        }
    }
    Ok(report)
}

/// The notice mail for `entry`, or `None` when nobody is left to tell (an
/// advisor notice whose only reader already got the sender's notice).
/// Refuses (stays pending) when the destination cannot be resolved now.
fn prepare(
    project_root: &Path,
    directory: &crate::mailbox_resolver::RecipientDirectory,
    entry: &OutboxEntry,
    siblings: &[OutboxEntry],
) -> Result<Option<Prepared>> {
    use aida_core::mailbox::{Intent, Message, Recipient, SenderSource};
    let id = entry.notice_message_id();
    let reason = format!("{:?}", entry.terminal_reason).to_lowercase();
    let (address, sidecar, subject, body, thread_id, in_reply_to) = match entry.destination.kind {
        DestinationKind::Sender => {
            let resolved = directory.resolve(&entry.destination.address)?;
            let sidecar = match &entry.destination.recipient {
                Some(recipient) => {
                    let owner = agent_handle::checked_reservation(project_root, &resolved.address)?
                        .map(|r| r.recipient_id);
                    if owner.as_deref() != Some(recipient.as_str()) {
                        bail!(
                            "the sender's handle `{}` now belongs to another recipient",
                            resolved.address
                        );
                    }
                    let recipient = RecipientUuid::parse(recipient)
                        .context("stored sender recipient is not a UUID")?;
                    Some(DeliverySidecar::notice(&id, &recipient, &entry.delivery_id))
                }
                None => crate::mailbox_resolver::delivery_sidecar(&resolved, &id, now_ms(), false)?
                    .0
                    .map(|s| s.as_notice_of(&entry.delivery_id)),
            };
            let about = entry
                .subject
                .clone()
                .unwrap_or_else(|| format!("message {}", entry.message_id));
            (
                resolved.address,
                sidecar,
                format!("Relay {} ended before reading: {about}", entry.label),
                format!(
                    "Relay run {} ({}) ended ({reason}) without reading your message {}. \
                     The message stays with that run; it was not deleted or acknowledged.",
                    entry.label, entry.run, entry.message_id
                ),
                entry.thread_id.clone(),
                Some(entry.message_id.clone()),
            )
        }
        DestinationKind::Advisor => {
            let resolved = directory.resolve_send(ADVISOR_ROLE, false)?;
            // The sender is told directly; an advisor who sent the message
            // is not told twice, but only once the sender's notice was
            // actually delivered to that recipient. A pending or failed
            // sender notice tells nobody. trace:STORY-1843 | ai:claude
            let told: Vec<&str> = siblings
                .iter()
                .filter(|s| {
                    s.delivery_id == entry.delivery_id
                        && s.destination.kind == DestinationKind::Sender
                        && matches!(
                            s.state,
                            NoticeState::Delivered {
                                message_id: Some(_),
                                ..
                            }
                        )
                })
                .filter_map(|s| s.destination.recipient.as_deref())
                .collect();
            let Some(cohort) = &resolved.cohort else {
                bail!("the advisor role did not resolve to a reader cohort");
            };
            let readers: Vec<RecipientUuid> = cohort
                .readers
                .iter()
                .filter(|r| !told.contains(&r.as_str()))
                .cloned()
                .collect();
            if readers.is_empty() && !cohort.readers.is_empty() {
                return Ok(None);
            }
            if readers.is_empty() {
                bail!("the advisor role has no reader with a recipient UUID");
            }
            (
                resolved.address,
                Some(
                    DeliverySidecar::cohort(&id, &cohort.role, now_ms(), &readers)
                        .as_notice_of(&entry.delivery_id),
                ),
                format!("Relay {} ended with undelivered mail", entry.label),
                format!(
                    "Relay run {} ({}) ended ({reason}) with an unread message from {} ({}). \
                     The message stays with that run.",
                    entry.label, entry.run, entry.original_from, entry.message_id
                ),
                id.clone(),
                None,
            )
        }
    };
    Ok(Some(Prepared {
        message: Message {
            id,
            thread_id,
            from: entry.label.clone(),
            to: Recipient::Agent(address),
            timestamp: now_ms(),
            in_reply_to,
            body,
            subject: Some(subject),
            urgent: false,
            intent: Intent::Fyi,
            retracted: false,
            deleted: false,
            archived: false,
            from_source: SenderSource::Explicit,
            from_role: None,
            from_seat: None,
            from_session: None,
            from_vendor: None,
            relayed_from: None,
        },
        sidecar,
    }))
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}
