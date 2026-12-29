//! Read-only logical mailbox snapshot across the product worktrees of one
//! repository (STORY-1843 slice B1).
//!
//! Every ordinary reader today composes its own view of "my mail" from one
//! checkout's local `.aida/mailbox/` plus the canonical store mailbox, so a
//! message written in a sibling worktree is invisible from main. This module
//! is the one composition: a typed [`MailboxContext`] that keeps the requested
//! checkout independent of the canonical store root, a bounded inventory of
//! the Git-registered product worktrees of the SAME common Git directory, and
//! a pure-inspection [`logical_snapshot`] that reconciles messages by
//! immutable ID, filters to the resolved audience before anything is
//! projected, and reports per-source coverage and typed errors.
//!
//! The snapshot never writes: no receipts, watermarks, markers or directories
//! are created. An empty `records` list means nothing on its own — callers use
//! [`LogicalSnapshot::caught_up`], which is `None` unless every source was
//! fully observed. Retention of mail from retired worktrees is not
//! established here (signed slice C). Explicit per-ID receipts are read from
//! the sources and from the private receipt anchor under the common Git
//! directory; the post-flush ACK that writes the anchor is
//! `mailbox_lifecycle::ack` (slice B2c).
//!
//! Source-local write paths (digest, archive/retract/delete, migration,
//! lifecycle) keep using the explicit per-source readers in
//! [`crate::mailbox`]; this global view grants no write scope.
// trace:STORY-1843 | ai:claude

use crate::mailbox::{
    message_state_rank, mtime_millis, normalize_message_value, timestamp_is_known,
    written_timestamp, Message, Recipient, MAX_MESSAGE_BYTES,
};
use crate::mailbox_delivery::{
    binding_dir_components, binding_file_name, parse_handover, DeliveryBinding, DeliveryRecord,
    DeliverySidecar, RecipientUuid, DELIVERIES_DIR, DELIVERY_FILE_CAP, HANDOVER_DIR,
};
use crate::mailbox_identity::{classified_identities, IdentityClass, MailIdentityFacts};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Branch the canonical store worktree checks out; never a product source.
const STORE_BRANCH: &str = "refs/heads/aida-store";
/// Upper bound on `git worktree list` output.
const INVENTORY_BYTES: usize = 1024 * 1024;
/// Upper bound on small pointer/watermark/receipt files.
const SMALL_FILE: u64 = 4096;

/// Why a source (or the inventory) could not be fully observed. Codes are
/// safe to show: they never carry message filenames, bodies or recipients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceErrorCode {
    /// The path is not a Git worktree root.
    NotAGitCheckout,
    /// The source belongs to a different common Git directory.
    CommonGitMismatch,
    /// A registered worktree is gone from disk.
    WorktreeMissing,
    /// Git reports the registered worktree as prunable.
    WorktreePrunable,
    /// `git worktree list` failed or was refused.
    InventoryFailed,
    /// More worktrees, inventory bytes or time than the read limits allow.
    InventoryOverBudget,
    /// A symlink, hardlink, FIFO or other non-regular entry.
    UnsafeEntry,
    /// Not owned by the current user, or world-writable.
    OwnershipRefused,
    /// An I/O error other than absence.
    Unreadable,
    /// A message file that does not parse, or carries an unsafe ID.
    CorruptMessage,
    /// The mailbox path is a layout manifest or other non-directory.
    LayoutUnsupported,
    /// Entry, byte or time budget exhausted while reading the source.
    OverBudget,
    /// The source directory was replaced while it was being read.
    SourceChanged,
    /// A watermark or read receipt that does not parse.
    CorruptReceipt,
}

/// The checkout the caller is reading from. Never replaced by main or the
/// store's parent: a pooled checkout without a `.aida-store` alias still
/// reads its own local mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutRoot(PathBuf);

impl CheckoutRoot {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// The canonical store worktree root (its `mailbox/` is the canonical layer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRoot(PathBuf);

impl StoreRoot {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// The canonicalized common Git directory every source must share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCommonGit(PathBuf);

impl VerifiedCommonGit {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// What the context knows about the canonical layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalCoverage {
    /// No store was located for this repository.
    NotConfigured,
    /// A verified store worktree of the same common Git directory.
    Store(StoreRoot),
    /// A store was named but could not be verified; its mail is not read.
    Refused(SourceErrorCode),
}

/// Typed facts a logical read starts from, resolved before any mail is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxContext {
    requested_checkout: CheckoutRoot,
    /// `None` for a local-only context (see [`Self::resolve_or_local`]).
    repository: Option<VerifiedCommonGit>,
    canonical: CanonicalCoverage,
}

impl MailboxContext {
    /// Verify `checkout` (a worktree root) and, independently, the store
    /// root located for it (`None` when no store exists). A store of another
    /// common Git directory is refused, not read.
    pub fn resolve(checkout: &Path, store: Option<&Path>) -> Result<Self, SourceErrorCode> {
        let checkout =
            std::fs::canonicalize(checkout).map_err(|_| SourceErrorCode::NotAGitCheckout)?;
        let repository = common_git_of(&checkout)?;
        let canonical = match store {
            None => CanonicalCoverage::NotConfigured,
            Some(store) => match std::fs::canonicalize(store) {
                Err(_) => CanonicalCoverage::Refused(SourceErrorCode::WorktreeMissing),
                Ok(store) => match common_git_of(&store) {
                    Ok(common) if common == repository => {
                        CanonicalCoverage::Store(StoreRoot(store))
                    }
                    Ok(_) => CanonicalCoverage::Refused(SourceErrorCode::CommonGitMismatch),
                    Err(code) => CanonicalCoverage::Refused(code),
                },
            },
        };
        Ok(Self {
            requested_checkout: CheckoutRoot(checkout),
            repository: Some(VerifiedCommonGit(repository)),
            canonical,
        })
    }

    /// [`Self::resolve`], except that a directory with no `.git` entry in it
    /// or any ancestor (ignoring readable empty real directories) reads its local
    /// mailbox. Such a context has no verified repository: no sibling is
    /// inventoried, no store is read (it could be another repository's), and
    /// every snapshot reports [`SourceErrorCode::NotAGitCheckout`] as its
    /// inventory error, so it is never complete or caught up.
    // trace:STORY-1843 | ai:claude
    pub fn resolve_or_local(
        checkout: &Path,
        store: Option<&Path>,
    ) -> Result<Self, SourceErrorCode> {
        match Self::resolve(checkout, store) {
            Err(SourceErrorCode::NotAGitCheckout) if checkout.is_dir() => {
                let checkout = std::fs::canonicalize(checkout)
                    .map_err(|_| SourceErrorCode::NotAGitCheckout)?;
                // Inside a Git checkout (say a subdirectory of one) is a
                // wrong root, not a local-only project.
                if checkout.ancestors().any(|dir| {
                    let dotgit = dir.join(".git"); // trace:BUG-2893 | ai:codex
                    dotgit.symlink_metadata().is_ok_and(|meta| {
                        let empty = |mut entries: std::fs::ReadDir| entries.next().is_none();
                        !(meta.is_dir() && dotgit.read_dir().is_ok_and(empty))
                    })
                }) {
                    return Err(SourceErrorCode::NotAGitCheckout);
                }
                Ok(Self {
                    requested_checkout: CheckoutRoot(checkout),
                    repository: None,
                    canonical: match store {
                        None => CanonicalCoverage::NotConfigured,
                        Some(_) => CanonicalCoverage::Refused(SourceErrorCode::NotAGitCheckout),
                    },
                })
            }
            other => other,
        }
    }

    pub fn requested_checkout(&self) -> &CheckoutRoot {
        &self.requested_checkout
    }

    /// The verified common Git directory; `None` for a local-only context.
    pub fn repository(&self) -> Option<&VerifiedCommonGit> {
        self.repository.as_ref()
    }

    pub fn canonical(&self) -> &CanonicalCoverage {
        &self.canonical
    }
}

/// Recipient keys a reader is authorized for, classified. Built only from
/// the output of the mailbox identity policy, never from a raw `--agent`
/// argument or an inherited environment value. There is deliberately no
/// public constructor that turns strings into recipient authority:
///
/// ```compile_fail
/// use aida_core::mailbox_logical::ResolvedAudience;
/// let _ = ResolvedAudience::from_identity_policy(vec!["someone".into()], vec![], vec![]);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedAudience {
    own_session: Option<String>,
    // Shared-inbox action assertions require more than an unbound role hint.
    // trace:TASK-3074 | ai:codex
    verified_binding: bool,
    private: Vec<String>,
    human: Vec<String>,
    shared: Vec<String>,
    /// Role keys may have legacy mail from before delivery sidecars existed.
    roles: Vec<String>,
    /// The verified session's recipient UUID (slice D1): the only key a
    /// role-cohort delivery is visible and acknowledged under.
    recipient: Option<RecipientUuid>,
}

impl ResolvedAudience {
    /// `private`: this session's own handle/name; `human`: intentional
    /// people-catalog inboxes; `shared`: role and vendor audiences. Each key
    /// must be a bounded mailbox identity. Crate-private: only the verified
    /// identity path may mint recipient authority.
    pub(crate) fn from_identity_policy(
        private: Vec<String>,
        human: Vec<String>,
        shared: Vec<String>,
    ) -> Result<Self, String> {
        for key in private.iter().chain(&human).chain(&shared) {
            if key.is_empty()
                || key.len() > 128
                || key.chars().any(|c| c.is_control() || c == '/' || c == '\\')
            {
                return Err("audience key is not a bounded mailbox identity".into());
            }
        }
        // Callers of this constructor name roles only; `from_facts` splits
        // the vendor group out.
        Ok(Self {
            own_session: None,
            verified_binding: false,
            private,
            human,
            roles: shared.clone(),
            shared,
            recipient: None,
        })
    }

    /// The audience the mailbox identity policy grants for `facts`. Keys that
    /// are not bounded mailbox identities are dropped, never widened.
    // trace:STORY-1843 | ai:claude
    pub fn from_facts(facts: &MailIdentityFacts) -> Self {
        let bounded = |key: &str| {
            !key.is_empty()
                && key.len() <= 128
                && !key.chars().any(|c| c.is_control() || c == '/' || c == '\\')
        };
        let mut private = Vec::new();
        let mut human = Vec::new();
        let mut personal = None;
        let mut shared = Vec::new();
        for (key, class) in classified_identities(facts) {
            if !bounded(&key) {
                continue;
            }
            if facts.observed_user() == Some(key.as_str()) && class != IdentityClass::Shared {
                // trace:TASK-4015 | ai:claude
                personal = crate::mailbox::person_address(&key).filter(|p| bounded(p));
            }
            if key.starts_with("person:") {
                continue;
            }
            match class {
                IdentityClass::Private => private.push(key),
                IdentityClass::Human => human.push(key),
                IdentityClass::Shared => shared.push(key),
            }
        }
        human.extend(personal);
        let mut audience = Self::from_identity_policy(private, human, shared)
            .expect("every key was checked as a bounded mailbox identity");
        audience.own_session = facts.own_session().map(str::to_string);
        audience.verified_binding = facts.own_handle().is_some();
        audience.recipient = facts.own_recipient().cloned();
        let role = facts
            .role()
            .map(|raw| crate::mailbox_identity::effective_role(Some(raw)).0);
        audience
            .roles
            .retain(|k| role.as_deref().is_some_and(|r| r == k));
        audience
    }

    // trace:TASK-3074 | ai:codex
    pub(crate) fn has_verified_binding(&self) -> bool {
        self.verified_binding
    }

    /// This session's recipient UUID, when its handle reservation names it.
    pub fn recipient(&self) -> Option<&RecipientUuid> {
        self.recipient.as_ref()
    }

    pub fn permits_session_key(&self, key: &str) -> bool {
        permits_session_key(key, self.own_session.as_deref())
    }

    pub fn permits_session_mail(&self, message: &Message) -> bool {
        permits_session_mail(message, self.own_session.as_deref())
    }

    /// `merge_dedup` of two replica sets, keeping an ID only when every
    /// replica of it permits this audience: a session key named by any one
    /// replica binds the message, whichever replica would win the merge.
    // trace:BUG-2839 | ai:claude
    pub fn owned_merge(&self, local: &[Message], canonical: &[Message]) -> Vec<Message> {
        let denied: std::collections::HashSet<&str> = local
            .iter()
            .chain(canonical)
            .filter(|m| !self.permits_session_mail(m))
            .map(|m| m.id.as_str())
            .collect();
        let mut merged = crate::mailbox::merge_dedup(local, canonical);
        merged.retain(|m| !denied.contains(m.id.as_str()));
        merged
    }

    /// Whether `key` is an ACK key this audience holds: one of its keys, or
    /// its recipient UUID's receipt key.
    pub fn holds_key(&self, key: &str) -> bool {
        self.permits_session_key(key)
            && (self.keys().any(|k| k == key)
                || self
                    .recipient
                    .as_ref()
                    .is_some_and(|r| r.receipt_key() == key))
    }

    /// This session's own handle/names (or an unbound user).
    pub fn private_keys(&self) -> &[String] {
        &self.private
    }

    /// Intentional people-catalog inboxes.
    pub fn human_keys(&self) -> &[String] {
        &self.human
    }

    /// Role and agent-type audiences several sessions share.
    pub fn shared_keys(&self) -> &[String] {
        &self.shared
    }

    /// The shared keys that are roles (never a vendor group).
    // trace:STORY-1843 | ai:claude
    pub fn role_keys(&self) -> &[String] {
        &self.roles
    }

    /// Every key, private first.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.private
            .iter()
            .chain(&self.human)
            .chain(&self.shared)
            .map(String::as_str)
            .chain(self.own_session.as_deref())
    }

    /// This audience restricted to the one key spelled `key`
    /// (case-insensitively), or `None` when `key` is not one of its keys: a
    /// selector can only narrow the authority the facts granted.
    pub fn narrowed_to(&self, key: &str) -> Option<Self> {
        if !self.permits_session_key(key) {
            return None;
        }
        let pick = |keys: &[String]| -> Vec<String> {
            keys.iter()
                .filter(|k| k.eq_ignore_ascii_case(key.trim()))
                .take(1)
                .cloned()
                .collect()
        };
        let narrowed = Self {
            own_session: self
                .own_session
                .as_ref()
                .filter(|s| s.as_str() == key)
                .cloned(),
            verified_binding: self.verified_binding,
            private: pick(&self.private),
            human: pick(&self.human),
            shared: pick(&self.shared),
            roles: pick(&self.roles),
            recipient: self.recipient.clone(),
        };
        let any = narrowed.keys().next().is_some();
        any.then_some(narrowed)
    }

    /// Whether a private key of this audience sent `m` (its own sent mail).
    pub fn sent_by_own(&self, m: &Message) -> bool {
        self.private.iter().any(|k| *k == m.from)
    }

    /// Audience keys this message is addressed to: direct or broadcast,
    /// never the key's own sent mail, never a deleted message.
    pub fn matching_keys(&self, m: &Message) -> Vec<&str> {
        PolicySubject::own(self).matching_keys(m)
    }
}

// trace:BUG-2839 | ai:codex
fn permits_session_key(key: &str, own_session: Option<&str>) -> bool {
    !crate::mailbox::is_session_key(key) || own_session == Some(key)
}

fn permits_session_mail(message: &Message, own_session: Option<&str>) -> bool {
    match &message.to {
        Recipient::Agent(key) => permits_session_key(key, own_session),
        Recipient::Broadcast => true,
    }
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-178 | ai:codex
// Private policy input shared by own-reader and diagnostic paths. This type
// cannot be passed to ACK, binding, or any identity constructor.
struct PolicySubject<'a> {
    own_session: Option<&'a str>,
    inspect_all_seat_sidecars: bool,
    private: &'a [String],
    human: &'a [String],
    shared: &'a [String],
    roles: &'a [String],
    recipient: Option<&'a RecipientUuid>,
}
impl<'a> PolicySubject<'a> {
    fn own(a: &'a ResolvedAudience) -> Self {
        Self {
            own_session: a.own_session.as_deref(),
            inspect_all_seat_sidecars: false,
            private: &a.private,
            human: &a.human,
            shared: &a.shared,
            roles: &a.roles,
            recipient: a.recipient(),
        }
    }
    fn keys(&self) -> impl Iterator<Item = &'a str> {
        self.private
            .iter()
            .chain(self.human)
            .chain(self.shared)
            .map(String::as_str)
            .chain(self.own_session)
    }
    fn matching_keys(&self, m: &Message) -> Vec<&'a str> {
        self.keys().filter(|k| m.addressed_to(k)).collect()
    }
    fn sent_by_own(&self, m: &Message) -> bool {
        self.private.contains(&m.from)
    }
    fn role_keys(&self) -> &[String] {
        self.roles
    }
    fn recipient(&self) -> Option<&RecipientUuid> {
        self.recipient
    }
}

/// Read-only diagnostic state, deliberately separate from ACK evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectionState {
    Unread,
    Acknowledged,
    ReadLegacy,
    Pending,
}

/// Minimal routing metadata; contains no payload, delivery record, or ACK basis.
#[derive(Debug)]
pub struct InspectionRecord {
    pub id: String,
    pub to: Recipient,
    pub from: String,
    pub timestamp: i64,
    pub intent: crate::mailbox::Intent,
    pub subject: String,
    pub state: InspectionState,
}

/// Absence is conclusive only when complete and no local unknown IDs remain.
#[derive(Debug)]
pub struct MailInspection {
    pub records: Vec<InspectionRecord>,
    pub unknown_ids: Vec<String>,
    pub complete: bool,
}

/// Source coverage when there are no verified live inspection subjects.
/// Even an empty recipient directory cannot turn an unreadable source clear.
pub fn inspection_sources_complete(ctx: &MailboxContext, limits: &ReadLimits) -> bool {
    inspect_seat_sidecars(ctx, limits).0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatSidecarIssue {
    pub id: String,
    pub source: PathBuf,
    pub reason: &'static str,
}

/// Inventory missing or unverified seat sidecars without projecting messages or granting ACK access.
/// trace:TASK-3846 | ai:codex
pub fn inspect_seat_sidecars(
    ctx: &MailboxContext,
    limits: &ReadLimits,
) -> (bool, Vec<SeatSidecarIssue>) {
    let policy = PolicySubject {
        own_session: None,
        inspect_all_seat_sidecars: true,
        private: &[],
        human: &[],
        shared: &[],
        roles: &[],
        recipient: None,
    };
    let snapshot = snapshot_for_policy(ctx, &policy, &Query::Inbox, limits).0;
    (snapshot.complete(), snapshot.missing_seat_sidecars)
}

/// Observe delivery eligibility using exactly the own-inbox policy, without
/// constructing the subject's audience or exposing its bodies or ACK plan.
///
/// Direct-mail keys are the handle only, matching what a handled session's
/// own audience grants (`classified_identities` admits no registry id and
/// only the handle as alias). Mail addressed solely to a registry id is in no
/// own inbox, so reporting it would recreate guard/inbox disagreement.
// trace:BUG-b6b1278890774ef993d2ebc327862470-178 | ai:claude
pub fn inspect_mail(
    ctx: &MailboxContext,
    subject: &crate::mailbox_identity::InspectionSubject,
    limits: &ReadLimits,
) -> MailInspection {
    let private = vec![subject.handle.clone()];
    let policy = PolicySubject {
        own_session: None,
        inspect_all_seat_sidecars: false,
        private: &private,
        human: &[],
        shared: &subject.role,
        roles: &subject.role,
        recipient: Some(&subject.recipient),
    };
    let (snapshot, unknown_ids, pending) = snapshot_for_policy(ctx, &policy, &Query::Inbox, limits);
    let complete = snapshot.complete();
    let project = |m: &Message, state| InspectionRecord {
        id: m.id.clone(),
        to: m.to.clone(),
        from: m.from.clone(),
        timestamp: m.timestamp,
        intent: m.intent,
        subject: crate::mailbox::subject_line(m, crate::mailbox::SUBJECT_MAX),
        state,
    };
    let mut records = snapshot
        .records
        .iter()
        .filter(|r| !r.message.archived && !unknown_ids.contains(&r.message.id))
        .map(|r| {
            project(
                &r.message,
                match r.read {
                    ReadEvidence::Unread => InspectionState::Unread,
                    ReadEvidence::Acknowledged { .. } => InspectionState::Acknowledged,
                    ReadEvidence::LegacyWatermark { .. } => InspectionState::ReadLegacy,
                },
            )
        })
        .collect::<Vec<_>>();
    records.extend(pending.iter().map(|m| project(m, InspectionState::Pending)));
    MailInspection {
        records,
        unknown_ids,
        complete,
    }
}

/// What the snapshot is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    /// Every message visible to the audience.
    Inbox,
    /// One message by exact ID.
    ExactId(String),
    /// The visible members of one thread.
    Thread(String),
    /// Every message visible to the audience plus the audience's own sent
    /// mail: the set a message ID, prefix or thread reference resolves
    /// against, so every ID an inbox lists also resolves in the follow-up
    /// verbs.
    Addressable,
}

impl Query {
    /// Whether the audience's own sent mail is part of the answer. An inbox
    /// never lists the reader's own sends; a lookup by ID or thread does.
    fn includes_own_sent(&self) -> bool {
        !matches!(self, Self::Inbox)
    }
}

/// One shared budget for a whole snapshot: the inventory, every source and
/// every receipt lookup draw from the same deadline; `max_entries` counts
/// directory entries across all sources together, unless
/// `max_retained_entries` gives retained keys and generations a count of their
/// own. `max_total_bytes` bounds materialized
/// history. Snapshot discovery uses `max_discovery_bytes`
/// for inventory output, message files and receipts together.
/// [`MailboxContext::resolve`] runs before the budget starts; it is a fixed
/// number of small-file reads (no listing, no git process).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadLimits {
    #[cfg(test)]
    expire_at_retained_checkpoint: Option<usize>,
    pub deadline: Instant,
    pub max_roots: usize,
    pub max_entries: usize,
    /// `None` shares `max_entries`, which leaves a short deadline time for receipts.
    pub max_retained_entries: Option<usize>,
    pub max_retained_probes: usize,
    pub max_message_bytes: u64,
    /// Materialized history, independent of unread discovery.
    pub max_total_bytes: u64,
    /// Aggregate discovery input cap; exhaustion still refuses ACK.
    pub max_discovery_bytes: u64,
    /// Additional bytes reserved for anchored receipt ledgers.
    pub receipt_reserve_bytes: u64,
}

impl ReadLimits {
    /// The bounded foreground profile for an explicit read (2 s). Passive
    /// callers pass their own shorter deadline.
    pub fn explicit_read() -> Self {
        Self::with_deadline(Instant::now() + Duration::from_secs(2))
    }

    pub fn with_deadline(deadline: Instant) -> Self {
        Self {
            #[cfg(test)]
            expire_at_retained_checkpoint: None,
            deadline,
            max_roots: 512,
            // The deadline bounds a short read. A folder with more entries than
            // this counts as not read at all, so none of its mail is shown.
            // trace:BUG-2892 BUG-3047 | ai:claude
            max_entries: 65_536,
            max_retained_entries: None,
            max_retained_probes: 16_384,
            max_message_bytes: MAX_MESSAGE_BYTES,
            max_total_bytes: 32 * 1024 * 1024,
            max_discovery_bytes: 128 * 1024 * 1024,
            receipt_reserve_bytes: 0,
        }
    }
}

/// Where a source lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceKind {
    /// A product worktree's `.aida/mailbox/`.
    Local(PathBuf),
    /// The store worktree's `mailbox/`, read once per snapshot.
    Canonical(PathBuf),
}

/// How one source was observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceStatus {
    /// Fully read; `messages` files parsed.
    Observed { messages: usize },
    /// The source exists but has no mailbox yet (a successful observation).
    Absent,
    /// Could not be fully observed; its mail may be missing from the view.
    Error(SourceErrorCode),
}

/// The pinned mailbox directory a source was read from, and its observation
/// cut. This is current-source identity only, not a retention generation
/// (signed slice C): an ACK plan refuses when the directory was replaced
/// (`dev`/`ino`) or a planned message's bytes changed since the cut; an
/// unrelated arrival (which moves `mtime_ns`) does not refuse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceIdentity {
    pub dev: u64,
    pub ino: u64,
    /// Directory mtime in nanoseconds, taken before the listing.
    pub mtime_ns: i128,
}

// trace:BUG-2892 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadLimit {
    Time,
    Entries,
    Bytes,
    Worktrees,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReport {
    pub kind: SourceKind,
    pub status: SourceStatus,
    pub limit: Option<ReadLimit>,
    /// `Some` when the mailbox directory was pinned and fully read.
    pub identity: Option<SourceIdentity>,
}

/// Where one replica of a record was read: the index into
/// [`LogicalSnapshot::sources`] and the SHA-256 of its raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    pub source: usize,
    pub fingerprint: String,
}

/// Where an explicit per-ID receipt was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOrigin {
    /// A local source's `.read-receipts/` (index into
    /// [`LogicalSnapshot::sources`]).
    Source(usize),
    /// The private receipt ledger under the verified common Git directory
    /// (slice B2c). It outlives every source, so removing a worktree never
    /// resurrects mail acknowledged there. `legacy`: the ACK resolved mail
    /// covered only by a legacy watermark, so its time is when it was
    /// acknowledged, not a read latency (TASK-1271).
    Anchor { legacy: bool },
}

/// Read evidence for one visible record, for the key it is addressed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadEvidence {
    /// An explicit per-ID receipt in a local source or the receipt anchor.
    Acknowledged {
        origin: AckOrigin,
        key: String,
        at: i64,
    },
    /// Covered only by a legacy timestamp watermark in a local source that
    /// physically holds this ID. Compatibility evidence: not proof the ID was
    /// present when the watermark was set, and carries no read time.
    LegacyWatermark { source: usize, key: String },
    /// No evidence of a read.
    Unread,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRecord {
    /// The reconciled message. A retracted record carries normal redaction:
    /// its body and subject are cleared before it leaves the snapshot.
    pub message: Message,
    pub provenance: Vec<Provenance>,
    pub read: ReadEvidence,
    /// Set when the message is a role-cohort delivery owned by this
    /// audience's recipient UUID (slice D1): it is read and acknowledged
    /// under that UUID's receipt key only.
    pub delivered_to: Option<RecipientUuid>,
    /// The delivery record `delivered_to` owns (slice D2b): the original,
    /// a queued delivery bound to it, or a handover.
    pub owned_delivery: Option<DeliveryRecord>,
}

/// A queued role delivery that this audience's reader is eligible to bind
/// (slice D1). Its message stays hidden until the binding exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDelivery {
    pub message_id: String,
    pub delivery_id: String,
}

/// The ACK keys of `record` for `audience`: its recipient UUID's receipt
/// key for a cohort delivery, else the audience keys it is addressed to.
// trace:STORY-1843 | ai:claude
pub fn receipt_keys(audience: &ResolvedAudience, record: &SnapshotRecord) -> Vec<String> {
    match &record.delivered_to {
        Some(uuid) => vec![uuid.receipt_key()],
        None => audience
            .matching_keys(&record.message)
            .into_iter()
            .map(str::to_string)
            .collect(),
    }
}

// ── Relay run inspection (slice D2b) ────────────────────────────────────────

/// The audience of one relay run: its label as the private key and its run
/// UUID as the recipient. Crate-private, like every audience constructor:
/// only the inspections below use it, and they expose counts or the
/// run's own undelivered deliveries, never another reader's view.
// trace:STORY-1843 | ai:claude
fn relay_run_audience(label: &str, run: &RecipientUuid) -> Option<ResolvedAudience> {
    let mut audience =
        ResolvedAudience::from_identity_policy(vec![label.to_string()], Vec::new(), Vec::new())
            .ok()?;
    audience.recipient = Some(run.clone());
    Some(audience)
}

/// Unread mail of one relay run, as counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RelayRunUnread {
    /// Deliveries the run owns (its own, and handovers to it) with no read.
    pub owned: usize,
    /// Mail addressed to the label with no delivery record (written before
    /// relay ownership, or by a writer that bypasses it): readable by
    /// whoever holds the label, so it is never handed over.
    /// A broadcast is not mail to the label.
    pub legacy_label: usize,
    /// Every source and receipt was fully observed.
    pub complete: bool,
}

impl RelayRunUnread {
    /// Whether a caller that cannot choose must refuse: some unread mail,
    /// or a count it cannot trust.
    pub fn any_or_unknown(&self) -> bool {
        !self.complete || self.owned > 0 || self.legacy_label > 0
    }
}

/// One undelivered delivery of a relay run, for its end notices and its
/// handover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayRunDelivery {
    pub message_id: String,
    pub thread_id: String,
    pub delivery_id: String,
    pub from: String,
    pub subject: Option<String>,
    /// This delivery is itself a relay end notice.
    pub notice: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayRunDeliveries {
    pub unread: Vec<RelayRunDelivery>,
    pub legacy_label: usize,
    pub complete: bool,
    /// The receipt anchor could not be read, so mail already read may be
    /// listed in `unread`; `complete` is then false. Nothing may be told
    /// or handed over from such a list.
    // trace:STORY-1843 | ai:claude
    pub receipts_unknown: bool,
}

fn unread_record(record: &SnapshotRecord) -> bool {
    !record.message.archived && !matches!(record.read, ReadEvidence::Acknowledged { .. })
}

/// The undelivered deliveries of relay run `run` (label `label`): the
/// mail its sessions never read. A legacy watermark is not a read here.
// trace:STORY-1843 | ai:claude
pub fn relay_run_unread_deliveries(
    ctx: &MailboxContext,
    label: &str,
    run: &RecipientUuid,
    limits: &ReadLimits,
) -> RelayRunDeliveries {
    let Some(audience) = relay_run_audience(label, run) else {
        return RelayRunDeliveries::default();
    };
    let snapshot = logical_snapshot(ctx, &audience, &Query::Inbox, limits);
    // D1's unsighted rule (ruling 97), not the acknowledgement standard: a
    // missing or prunable sibling worktree never makes the count unknown.
    // An unreadable receipt anchor does: read mail would look unread
    // (advisor ruling on TASK-...-077). trace:STORY-1843 | ai:claude
    let receipts_unknown = snapshot.anchor_error.is_some();
    let mut out = RelayRunDeliveries {
        complete: snapshot.live_sources_observed()
            && !snapshot.retained_inventory_incomplete
            && !receipts_unknown,
        receipts_unknown,
        ..Default::default()
    };
    for record in snapshot.records.iter().filter(|r| unread_record(r)) {
        match &record.owned_delivery {
            Some(delivery) => out.unread.push(RelayRunDelivery {
                message_id: record.message.id.clone(),
                thread_id: record.message.thread_id.clone(),
                delivery_id: delivery.delivery_id.clone(),
                from: record.message.from.clone(),
                subject: record.message.subject.clone(),
                notice: delivery.notice_of.is_some(),
            }),
            // trace:BUG-3016 | ai:codex
            None if matches!(record.message.to, Recipient::Broadcast) => {}
            None => out.legacy_label += 1,
        }
    }
    out
}

/// How much unread mail relay run `run` (label `label`) holds. Counts
/// only: no IDs, senders or bodies.
pub fn relay_run_unread(
    ctx: &MailboxContext,
    label: &str,
    run: &RecipientUuid,
    limits: &ReadLimits,
) -> RelayRunUnread {
    let found = relay_run_unread_deliveries(ctx, label, run, limits);
    RelayRunUnread {
        owned: found.unread.len(),
        legacy_label: found.legacy_label,
        complete: found.complete,
    }
}

/// Retention of mail from retired worktrees. Always unestablished until the
/// retention barrier (signed slice C) exists: a removed worktree's mail is
/// not covered by this snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionCoverage {
    Unestablished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicalSnapshot {
    /// Visible, reconciled records, oldest first.
    pub records: Vec<SnapshotRecord>,
    /// IDs of visible messages whose replicas disagree; never projected.
    pub conflicts: Vec<String>,
    pub sources: Vec<SourceReport>,
    /// Wall-clock epoch millis when the snapshot started.
    pub observed_at_ms: i64,
    pub inventory_error: Option<SourceErrorCode>,
    pub inventory_limit: Option<ReadLimit>,
    pub retained_limit: Option<ReadLimit>,
    pub anchor_limit: Option<ReadLimit>,
    pub canonical: CanonicalCoverage,
    pub retention: RetentionCoverage,
    /// For [`Query::ExactId`]: `Some(false)` only when coverage is complete.
    pub exact_found: Option<bool>,
    /// The receipt anchor could not be read for some key: acknowledgements
    /// recorded there may be missing, so the view is partial.
    pub anchor_error: Option<SourceErrorCode>,
    pub retained_inventory_incomplete: bool,
    /// Failure to open the shared retained inventory, before any per-ID lookup.
    pub retained_open_error: Option<SourceErrorCode>,
    /// Queued role deliveries this reader may bind (slice D1).
    pub pending_deliveries: Vec<PendingDelivery>,
    /// Observed seat messages with missing or unverified sidecars.
    // trace:TASK-3846 | ai:codex
    pub missing_seat_sidecars: Vec<SeatSidecarIssue>,
    /// Records whose delivery or receipt evidence could not be determined.
    /// Readers must not project these as unread or cleared mail. The raw
    /// records remain available for explicit ID resolution; coverage and ACK
    /// eligibility still follow the source errors.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-178 | ai:codex
    pub inspection_unknown_ids: Vec<String>,
    /// History was omitted after complete discovery; unread bodies are retained.
    pub history_truncated: bool,
    pub non_archived_history_truncated: bool,
    // Positive evidence minted only after replica, binding and receipt discovery.
    // trace:BUG-2641 | ai:codex
    ack_complete_ids: HashSet<String>,
}

impl LogicalSnapshot {
    /// Every inventoried source and receipt was observed, and all selected
    /// history was materialized.
    pub fn complete(&self) -> bool {
        !self.history_truncated
            && !self.retained_inventory_incomplete
            && self.inventory_error.is_none()
            && self.anchor_error.is_none()
            && !matches!(self.canonical, CanonicalCoverage::Refused(_))
            && self
                .sources
                .iter()
                .all(|s| !matches!(s.status, SourceStatus::Error(_)))
            && self.conflicts.is_empty()
    }

    /// Records confirmed to have no read evidence (archived and unknown
    /// records excluded). An incomplete receipt read never proves unread.
    // trace:BUG-2449 | ai:codex
    pub fn unread_ids(&self) -> Vec<&str> {
        let unknown: HashSet<&str> = self
            .inspection_unknown_ids
            .iter()
            .map(String::as_str)
            .collect();
        self.records
            .iter()
            .filter(|r| {
                !r.message.archived
                    && r.read == ReadEvidence::Unread
                    && !unknown.contains(r.message.id.as_str())
            })
            .map(|r| r.message.id.as_str())
            .collect()
    }

    /// Records covered only by a legacy watermark (archived records
    /// excluded): neither unread nor acknowledged. An adapter decides how to
    /// render them; it must not count them as read.
    pub fn legacy_watermark_ids(&self) -> Vec<&str> {
        self.ids_where(|read| matches!(read, ReadEvidence::LegacyWatermark { .. }))
    }

    fn ids_where(&self, keep: impl Fn(&ReadEvidence) -> bool) -> Vec<&str> {
        self.records
            .iter()
            .filter(|r| !r.message.archived && keep(&r.read))
            .map(|r| r.message.id.as_str())
            .collect()
    }

    /// `Some(true)` only when coverage is complete and every non-archived
    /// record has an explicit per-ID receipt; `None` when any source is
    /// partial — never "empty means caught up". A legacy watermark alone is
    /// unread-compatible, not proof of a read, so it keeps this `false`:
    /// on a complete snapshot, `Some(false)` holds exactly when
    /// [`Self::unread_ids`] or [`Self::legacy_watermark_ids`] is non-empty.
    // trace:STORY-1843 | ai:claude
    pub fn caught_up(&self) -> Option<bool> {
        self.complete().then(|| {
            self.records
                .iter()
                .all(|r| r.message.archived || matches!(r.read, ReadEvidence::Acknowledged { .. }))
        })
    }

    /// Whether an explicit ACK may be planned from this snapshot: every
    /// source and the receipt anchor were fully observed and no replicas
    /// disagree. A local-only (non-Git) project, whose one source is all
    /// there is, also qualifies. Incomplete discovery never advances an
    /// acknowledgement: an unread sibling may hold a newer state of a
    /// displayed message. History projection alone does not veto ACK.
    // trace:STORY-1843 | ai:claude
    pub fn ack_eligible(&self) -> bool {
        let local_only = self.inventory_error == Some(SourceErrorCode::NotAGitCheckout);
        (self.inventory_error.is_none() || local_only)
            && self.anchor_error.is_none()
            && self.retained_open_error.is_none()
            && match self.canonical {
                CanonicalCoverage::Refused(SourceErrorCode::NotAGitCheckout) => local_only,
                CanonicalCoverage::Refused(_) => false,
                _ => true,
            }
            && self
                .sources
                .iter()
                .all(|s| !matches!(s.status, SourceStatus::Error(_)))
            && self.conflicts.is_empty()
    }

    /// A displayed record must be one of the records certified by discovery,
    /// with unchanged evidence. History omission alone does not invalidate it.
    // trace:BUG-2641 | ai:codex
    pub(crate) fn record_ack_complete(&self, record: &SnapshotRecord) -> bool {
        self.ack_eligible()
            && self.ack_complete_ids.contains(&record.message.id)
            && self.records.iter().any(|observed| observed == record)
    }

    /// Whether every live source was read: the inventory was complete (a
    /// local-only project's one mailbox qualifies), no present worktree's
    /// read failed, and no replicas disagree. Unlike [`Self::ack_eligible`],
    /// a missing or prunable worktree, another repository's worktree, a
    /// refused canonical store and a receipt-anchor error do not count
    /// (ruling 97, the same sources D1's fail-closed gate ignores).
    // trace:STORY-1843 | ai:claude
    pub fn live_sources_observed(&self) -> bool {
        self.inventory_error
            .is_none_or(|code| code == SourceErrorCode::NotAGitCheckout)
            && self.conflicts.is_empty()
            && self.sources.iter().all(|s| match (&s.kind, &s.status) {
                (SourceKind::Local(_), SourceStatus::Error(code)) => matches!(
                    code,
                    SourceErrorCode::WorktreeMissing
                        | SourceErrorCode::WorktreePrunable
                        | SourceErrorCode::CommonGitMismatch
                ),
                _ => true,
            })
    }
}

/// Take a pure-inspection snapshot for `audience`. Never writes.
pub fn logical_snapshot(
    ctx: &MailboxContext,
    audience: &ResolvedAudience,
    query: &Query,
    limits: &ReadLimits,
) -> LogicalSnapshot {
    snapshot_for_policy(ctx, &PolicySubject::own(audience), query, limits).0
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-178 | ai:codex
fn snapshot_for_policy(
    ctx: &MailboxContext,
    audience: &PolicySubject<'_>,
    query: &Query,
    limits: &ReadLimits,
) -> (LogicalSnapshot, Vec<String>, Vec<Message>) {
    let observed_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    // Discovery validates every possible replica, including history, under its
    // own bounded input allowance. Materialization below spends a separate
    // history budget only after read/ownership evidence has been determined.
    // trace:BUG-2641 | ai:codex
    let discovery_limits = ReadLimits {
        max_total_bytes: limits.max_discovery_bytes,
        ..*limits
    };
    let mut budget = Budget::new(&discovery_limits);
    let (roots, inventory_error) = inventory(ctx, &mut budget);
    let inventory_limit = budget.limit.take();
    let mut sources = Vec::new();
    let mut observed: Vec<Option<ObservedSource>> = Vec::new();
    // A live source whose `.deliveries/` went unread may hold the sidecar of
    // any role message, since a message carries no origin (ruling F2,
    // narrowed): a present worktree whose read failed, one inventory could
    // not resolve (`common_git_of` failed), or any worktree an inventory
    // that could not enumerate them all left out. A missing or prunable
    // worktree's files are gone or retained (the retained lookup covers
    // them), another repository's worktree is not a source, and the
    // canonical store never carries sidecars (F5), so none of those counts.
    // trace:STORY-1843 | ai:claude
    let mut unsighted =
        inventory_error.is_some_and(|code| code != SourceErrorCode::NotAGitCheckout);
    let mut salvaged: Vec<DeliverySidecar> = Vec::new();
    for root in roots {
        let mut limit = None;
        let (path, result) = match root {
            Err((path, code)) => {
                unsighted |= !matches!(
                    code,
                    SourceErrorCode::WorktreeMissing
                        | SourceErrorCode::WorktreePrunable
                        | SourceErrorCode::CommonGitMismatch
                );
                (path, Err(code))
            }
            Ok(path) => {
                let result = read_source(&path, &[".aida", "mailbox"], &mut budget, true);
                limit = budget.limit.take();
                if result.is_err() {
                    match read_source_deliveries(&path, &[".aida", "mailbox"], &mut budget, true) {
                        Ok(sidecars) => salvaged.extend(sidecars),
                        Err(_) => unsighted = true,
                    }
                }
                budget.limit = None; // Salvage does not replace the source failure.
                (path, result)
            }
        };
        let (status, identity, obs) = observation(result);
        sources.push(SourceReport {
            kind: SourceKind::Local(path),
            limit,
            status,
            identity,
        });
        observed.push(obs);
    }
    let local_count = sources.len();
    // The canonical layer is read exactly once, however many worktrees
    // carry a `.aida-store` alias to it.
    if let CanonicalCoverage::Store(store) = &ctx.canonical {
        let (status, identity, obs) =
            observation(read_source(store.path(), &["mailbox"], &mut budget, false));
        sources.push(SourceReport {
            kind: SourceKind::Canonical(store.path().to_path_buf()),
            limit: budget.limit.take(),
            status,
            identity,
        });
        observed.push(obs);
    }
    settle_unstamped_timestamps(&mut observed, local_count);

    let in_query = |id: &str, thread: &str| match query {
        Query::Inbox | Query::Addressable => true,
        Query::ExactId(want) => id == want,
        Query::Thread(want) => thread == want,
    };
    let mut anchor = AnchorEvidence::new(
        ctx.repository.as_ref().map(|r| r.path()),
        limits.receipt_reserve_bytes,
    );
    let (
        delivered,
        pending_deliveries,
        delivery_conflicts,
        mut unknown_ids,
        missing_seat_sidecars,
        retained_inventory_incomplete,
        retained_open_error,
        retained_limit,
    ) = delivery_gates(ctx, &observed, salvaged, unsighted, audience, &mut budget);
    budget.limit = None; // Binding errors affect individual IDs only.
    let (mut records, mut conflicts) = reconcile(
        &observed,
        local_count,
        audience,
        query.includes_own_sent(),
        &delivered,
    );
    conflicts.extend(delivery_conflicts);
    records.retain(|(m, _)| in_query(&m.id, &m.thread_id));
    let conflicts = conflicts
        .into_iter()
        .filter(|(id, threads)| threads.iter().any(|t| in_query(id, t)))
        .map(|(id, _)| id)
        .collect();

    let pending_ids: HashSet<&str> = pending_deliveries
        .iter()
        .map(|p| p.message_id.as_str())
        .collect();
    let pending_gates = delivered
        .iter()
        .filter(|(id, _)| !pending_ids.contains(id.as_str()))
        .map(|(id, gate)| (id.clone(), gate.clone()))
        .collect();
    let (pending_records, _) = if pending_ids.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        reconcile(&observed, local_count, audience, false, &pending_gates)
    };
    let pending_messages = pending_records
        .into_iter()
        .filter(|(m, _)| pending_ids.contains(m.id.as_str()) && !m.archived)
        .map(|(m, _)| m)
        .collect();
    let mut receipts = ReceiptCache::default();
    let mut out_records = Vec::with_capacity(records.len());
    for (mut message, provenance) in records {
        let delivered_to = match delivered.get(&message.id) {
            Some(DeliveryGate::Owned(uuid, _)) if !audience.matching_keys(&message).is_empty() => {
                Some(uuid.clone())
            }
            _ => None,
        };
        let owned_delivery = match (&delivered_to, delivered.get(&message.id)) {
            (Some(_), Some(DeliveryGate::Owned(_, record))) => Some((**record).clone()),
            _ => None,
        };
        let keys: Vec<String> = match &delivered_to {
            Some(uuid) => vec![uuid.receipt_key()],
            None => audience
                .matching_keys(&message)
                .into_iter()
                .map(str::to_string)
                .collect(),
        };
        // Inventory gaps make the view partial and prevent ACK, but do not
        // establish a failed receipt read for independently observed mail.
        // trace:BUG-2449 | ai:codex
        let mut receipt_unknown = false;
        let read = read_evidence(
            &message,
            &keys,
            &provenance,
            &observed,
            local_count,
            &mut sources,
            &mut receipts,
            &mut anchor,
            &mut budget,
            &mut receipt_unknown,
        );
        if receipt_unknown && !matches!(read, ReadEvidence::Acknowledged { .. }) {
            unknown_ids.push(message.id.clone());
        }
        if message.retracted {
            message.body.clear();
            message.subject = None;
        }
        out_records.push(SnapshotRecord {
            message,
            provenance,
            read,
            delivered_to,
            owned_delivery,
        });
    }

    let mut snapshot = LogicalSnapshot {
        records: out_records,
        history_truncated: false,
        non_archived_history_truncated: false,
        ack_complete_ids: HashSet::new(),
        conflicts,
        sources,
        observed_at_ms,
        inventory_error,
        inventory_limit,
        retained_limit,
        anchor_limit: anchor.limit,
        canonical: ctx.canonical.clone(),
        retention: RetentionCoverage::Unestablished,
        exact_found: None,
        anchor_error: anchor.error,
        retained_inventory_incomplete,
        retained_open_error,
        missing_seat_sidecars,
        inspection_unknown_ids: unknown_ids.clone(),
        pending_deliveries: pending_deliveries
            .into_iter()
            .filter(|_| matches!(query, Query::Inbox | Query::Addressable))
            .collect(),
    };
    // Certify before projecting history: no absent payload, unknown receipt,
    // conflicting replica or missing source can acquire this evidence.
    if snapshot.ack_eligible() {
        snapshot.ack_complete_ids = snapshot
            .records
            .iter()
            .filter(|r| !snapshot.inspection_unknown_ids.contains(&r.message.id))
            .map(|r| r.message.id.clone())
            .collect();
    }
    if matches!(query, Query::Inbox | Query::Addressable) {
        let mut history_left = limits.max_total_bytes;
        // Keep the recent read tail ahead of archived history, independently
        // of filesystem/listing order. Unread and legacy-unacknowledged mail
        // never spend this history allowance.
        let mut history: Vec<_> = snapshot
            .records
            .iter()
            .filter(|r| r.message.archived || matches!(r.read, ReadEvidence::Acknowledged { .. }))
            .collect();
        history.sort_by_key(|r| {
            (
                r.message.archived,
                std::cmp::Reverse(r.message.timestamp),
                &r.message.id,
            )
        });
        let mut kept = HashSet::new();
        for record in history {
            let mut message = record.message.clone();
            message.from_session = None;
            let bytes = serde_json::to_vec(&message).map_or(u64::MAX, |b| b.len() as u64);
            if let Some(left) = history_left.checked_sub(bytes) {
                history_left = left;
                kept.insert(record.message.id.clone());
            } else {
                snapshot.history_truncated = true;
                snapshot.non_archived_history_truncated |= !record.message.archived;
            }
        }
        snapshot.records.retain(|r| {
            (!r.message.archived && !matches!(r.read, ReadEvidence::Acknowledged { .. }))
                || kept.contains(&r.message.id)
        });
    }
    if let Query::ExactId(id) = query {
        let found = snapshot.records.iter().any(|r| &r.message.id == id)
            || snapshot.conflicts.iter().any(|c| c == id);
        snapshot.exact_found = (found || snapshot.complete()).then_some(found);
    }
    (snapshot, unknown_ids, pending_messages)
}

/// The outcome of one exact per-ID receipt lookup across every inventoried
/// LOCAL source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptLookup {
    /// Some local source holds a receipt; `at` is its read time (epoch ms).
    Read { at: i64 },
    /// The receipt anchor holds an explicit ACK that resolved a legacy
    /// watermark: read, at an unknown time.
    ReadUntimed,
    /// Every source answered and none holds a receipt.
    NotFound,
    /// At least one source could not answer (a worktree the inventory could
    /// not establish, an unreadable or corrupt receipt, the deadline): a typed
    /// partial, never "no receipt".
    Unknown,
}

/// Exact per-ID read-receipt lookups in every product worktree of a
/// context, for the fleet-wide counters that count every recipient's unread
/// mail (night-shift latency, maintenance predicates, launch context,
/// dead-letter list, operator inspection). It exposes which IDs were read,
/// never message content, so it needs no audience; it is the same receipt
/// evidence [`logical_snapshot`] treats as acknowledgement.
///
/// No receipt directory is ever listed: a lookup opens one receipt name per
/// source (each source's per-key directory is opened once and cached), so
/// its cost is bounded by the inventoried root count and is not charged to
/// a directory-listing budget. Never writes.
pub struct ReceiptInspector {
    /// One slot per inventoried root; `None` for a root the inventory could
    /// not establish (every lookup that would need it is `Unknown`).
    roots: Vec<Option<PathBuf>>,
    inventory_complete: bool,
    deadline: Instant,
    key_dirs: RefCell<HashMap<(usize, String), KeyDir>>,
    /// The verified common Git directory whose receipt anchor is consulted
    /// first; `None` for a local-only context.
    anchor: Option<PathBuf>,
    /// Each key's anchor ledger, read once; `None` when it could not be read
    /// (or the deadline or byte budget ran out first).
    ledgers: RefCell<HashMap<String, Option<ReceiptLedger>>>,
    /// Ledger bytes still allowed: what the inventory left of
    /// `limits.max_total_bytes`, shared by every key's ledger read.
    ledger_bytes_left: Cell<u64>,
    partial: Cell<bool>,
}

/// One source's receipt directory for one key.
enum KeyDir {
    Dir(PinnedDir),
    /// Absent, or an unusable entry (a regular file or symlink where the
    /// directory should be), which can hold no receipt and is skipped.
    Absent,
    /// The directory exists but could not be opened safely.
    Unknown,
}

impl ReceiptInspector {
    /// Inventory `ctx`'s product worktrees. Only the inventory draws from
    /// `limits`' listing budget; `limits.deadline` also bounds every later
    /// lookup.
    // trace:STORY-1843 | ai:claude
    pub fn new(ctx: &MailboxContext, limits: &ReadLimits) -> Self {
        let mut budget = Budget::new(limits);
        let (roots, inventory_error) = inventory(ctx, &mut budget);
        // A local-only context has no siblings to inventory: its one root
        // answers for the whole project.
        let inventory_complete = match inventory_error {
            None => true,
            Some(SourceErrorCode::NotAGitCheckout) => ctx.repository.is_none(),
            Some(_) => false,
        };
        Self {
            roots: roots.into_iter().map(Result::ok).collect(),
            inventory_complete,
            deadline: limits.deadline,
            key_dirs: RefCell::default(),
            anchor: ctx.repository.as_ref().map(|r| r.path().to_path_buf()),
            ledgers: RefCell::default(),
            ledger_bytes_left: Cell::new(budget.bytes_left),
            partial: Cell::new(!inventory_complete),
        }
    }

    /// An inspector for a context that could not be resolved: every lookup
    /// is `Unknown`.
    pub fn unavailable() -> Self {
        Self {
            roots: Vec::new(),
            inventory_complete: false,
            deadline: Instant::now(),
            key_dirs: RefCell::default(),
            anchor: None,
            ledgers: RefCell::default(),
            ledger_bytes_left: Cell::new(0),
            partial: Cell::new(true),
        }
    }

    /// Whether some lookup (or the inventory) could not be answered fully.
    pub fn partial(&self) -> bool {
        self.partial.get()
    }

    /// Look up `key`'s receipt for message `id` in every source. A receipt
    /// anywhere is `Read`; otherwise any source that could not answer makes
    /// it `Unknown` (and the inspector partial).
    // trace:STORY-1843 | ai:claude
    pub fn lookup(&self, key: &str, id: &str) -> ReceiptLookup {
        if !safe_id(id) {
            // Writers never name a receipt after an unsafe ID.
            return ReceiptLookup::NotFound;
        }
        // The receipt anchor first (slice B2c): it outlives every source.
        // An unreadable ledger, or one the deadline or byte budget (signoff
        // 60 #6) left unread, leaves the answer to the local sources, but
        // their silence is then Unknown, never NotFound.
        let mut anchor_unknown = false;
        if let Some(common) = &self.anchor {
            let mut ledgers = self.ledgers.borrow_mut();
            let ledger = ledgers.entry(key.to_string()).or_insert_with(|| {
                if Instant::now() >= self.deadline {
                    return None;
                }
                let (ledger, len) = read_ledger_sized(common, key).ok()?.unwrap_or_default();
                let left = self.ledger_bytes_left.get().checked_sub(len as u64)?;
                self.ledger_bytes_left.set(left);
                Some(ledger)
            });
            match ledger {
                Some(ledger) => {
                    if let Some(at) = ledger.receipts.get(id) {
                        return if ledger.legacy.contains(id) {
                            ReceiptLookup::ReadUntimed
                        } else {
                            ReceiptLookup::Read { at: *at }
                        };
                    }
                }
                None => anchor_unknown = true,
            }
        }
        let key = sanitize_key(key);
        let name = format!("{id}.txt");
        let mut unknown = anchor_unknown || !self.inventory_complete;
        let mut key_dirs = self.key_dirs.borrow_mut();
        for (index, root) in self.roots.iter().enumerate() {
            let Some(root) = root else {
                unknown = true;
                continue;
            };
            if Instant::now() >= self.deadline {
                unknown = true;
                break;
            }
            let dir = key_dirs
                .entry((index, key.clone()))
                .or_insert_with(|| open_key_dir(root, &key));
            let dir = match dir {
                KeyDir::Dir(dir) => dir,
                KeyDir::Absent => continue,
                KeyDir::Unknown => {
                    unknown = true;
                    continue;
                }
            };
            match dir.read_file(OsStr::new(&name), SMALL_FILE) {
                Ok(None) => {}
                Ok(Some(bytes)) => match parse_millis(&bytes) {
                    Ok(at) => return ReceiptLookup::Read { at },
                    Err(_) => unknown = true,
                },
                // An unsafe receipt file (a symlink, or hard-linked) is
                // evidence that could not be read, the same as in
                // `logical_snapshot`: Unknown, never NotFound.
                Err(_) => unknown = true,
            }
        }
        if unknown {
            self.partial.set(true);
            ReceiptLookup::Unknown
        } else {
            ReceiptLookup::NotFound
        }
    }
}

/// An unusable entry on the path to a key's receipt directory (a regular
/// file where a directory belongs, or a symlink) cannot hold a receipt and
/// is skipped, never followed. Receipt files themselves are never skipped.
fn skippable(code: SourceErrorCode) -> bool {
    matches!(
        code,
        SourceErrorCode::LayoutUnsupported | SourceErrorCode::UnsafeEntry
    )
}

fn open_key_dir(root: &Path, key: &str) -> KeyDir {
    let Ok(mut dir) = PinnedDir::open_root(root) else {
        return KeyDir::Unknown;
    };
    for component in [".aida", "mailbox", ".read-receipts", key] {
        match dir.child_dir(component) {
            Ok(Some(child)) => dir = child,
            Ok(None) => return KeyDir::Absent,
            Err(code) if skippable(code) => return KeyDir::Absent,
            Err(_) => return KeyDir::Unknown,
        }
    }
    KeyDir::Dir(dir)
}

fn observation(
    result: Result<Option<ObservedSource>, SourceErrorCode>,
) -> (SourceStatus, Option<SourceIdentity>, Option<ObservedSource>) {
    match result {
        Ok(Some(obs)) => (
            SourceStatus::Observed {
                messages: obs.messages.len(),
            },
            Some(obs.identity),
            Some(obs),
        ),
        Ok(None) => (SourceStatus::Absent, None, None),
        Err(code) => (SourceStatus::Error(code), None, None),
    }
}

// ── Budget ───────────────────────────────────────────────────────────────────

struct Budget {
    limit: Option<ReadLimit>,
    deadline: Instant,
    max_roots: usize,
    entries_left: usize,
    retained_entries_left: Option<usize>,
    retained_probes_left: usize,
    #[cfg(test)]
    expire_at_retained_checkpoint: Option<usize>,
    max_message_bytes: u64,
    bytes_left: u64,
}

impl Budget {
    fn new(limits: &ReadLimits) -> Self {
        Self {
            limit: None,
            deadline: limits.deadline,
            max_roots: limits.max_roots,
            entries_left: limits.max_entries,
            retained_entries_left: limits.max_retained_entries,
            retained_probes_left: limits.max_retained_probes,
            #[cfg(test)]
            expire_at_retained_checkpoint: limits.expire_at_retained_checkpoint,
            max_message_bytes: limits.max_message_bytes,
            bytes_left: limits.max_total_bytes,
        }
    }

    fn expired(&mut self) -> bool {
        let expired = Instant::now() >= self.deadline;
        if expired {
            self.limit.get_or_insert(ReadLimit::Time);
        }
        expired
    }

    // trace:TASK-3851 | ai:codex
    fn check_retained_deadline(&mut self) -> Result<(), SourceErrorCode> {
        #[cfg(test)]
        if let Some(left) = self.expire_at_retained_checkpoint.as_mut() {
            if *left == 0 {
                self.deadline = Instant::now();
            } else {
                *left -= 1;
            }
        }
        if self.expired() {
            Err(SourceErrorCode::OverBudget)
        } else {
            Ok(())
        }
    }

    /// List a retained directory from its own count, or else the shared one.
    fn retained_names(&mut self, dir: &PinnedDir) -> Result<Vec<Vec<u8>>, SourceErrorCode> {
        let entries = self
            .retained_entries_left
            .as_mut()
            .unwrap_or(&mut self.entries_left);
        dir.names(self.deadline, entries, &mut self.limit)
    }

    fn names(&mut self, dir: &PinnedDir) -> Result<Vec<Vec<u8>>, SourceErrorCode> {
        dir.names(self.deadline, &mut self.entries_left, &mut self.limit)
    }

    fn file<T>(&mut self, result: Result<T, SourceErrorCode>) -> Result<T, SourceErrorCode> {
        if matches!(result, Err(SourceErrorCode::OverBudget)) {
            self.limit.get_or_insert(ReadLimit::Bytes);
        }
        result
    }

    fn take(&mut self, bytes: usize) -> Result<(), SourceErrorCode> {
        let left = self.bytes_left.checked_sub(bytes as u64);
        self.bytes_left = self.file(left.ok_or(SourceErrorCode::OverBudget))?;
        Ok(())
    }
}

// ── Git identity and inventory ───────────────────────────────────────────────

fn read_small(path: &Path) -> Option<String> {
    let mut s = String::new();
    File::open(path)
        .ok()?
        .take(SMALL_FILE)
        .read_to_string(&mut s)
        .ok()?;
    Some(s.trim().to_string())
}

/// The canonical common Git directory of worktree root `root`, verified from
/// its `.git` pointer and the admin directory's back-pointer. No git process.
fn common_git_of(root: &Path) -> Result<PathBuf, SourceErrorCode> {
    let dotgit = root.join(".git");
    let meta = std::fs::symlink_metadata(&dotgit).map_err(|_| SourceErrorCode::NotAGitCheckout)?;
    if meta.is_dir() {
        return std::fs::canonicalize(&dotgit).map_err(|_| SourceErrorCode::NotAGitCheckout);
    }
    if !meta.is_file() {
        return Err(SourceErrorCode::NotAGitCheckout);
    }
    let pointer = read_small(&dotgit).ok_or(SourceErrorCode::NotAGitCheckout)?;
    let admin = pointer
        .strip_prefix("gitdir:")
        .map(|p| root.join(p.trim()))
        .ok_or(SourceErrorCode::NotAGitCheckout)?;
    let admin = std::fs::canonicalize(admin).map_err(|_| SourceErrorCode::CommonGitMismatch)?;
    // The admin directory must point back at this worktree, so a copied or
    // forged `.git` file cannot borrow another repository's identity.
    let back = read_small(&admin.join("gitdir")).ok_or(SourceErrorCode::CommonGitMismatch)?;
    let back_ok = std::fs::canonicalize(admin.join(&back))
        .ok()
        .zip(std::fs::canonicalize(&dotgit).ok())
        .is_some_and(|(a, b)| a == b);
    if !back_ok {
        return Err(SourceErrorCode::CommonGitMismatch);
    }
    let common = read_small(&admin.join("commondir")).ok_or(SourceErrorCode::CommonGitMismatch)?;
    std::fs::canonicalize(admin.join(common)).map_err(|_| SourceErrorCode::CommonGitMismatch)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct WorktreeRecord {
    path: PathBuf,
    branch: Option<String>,
    bare: bool,
    prunable: bool,
}

/// Parse `git worktree list --porcelain -z`: NUL-terminated fields, records
/// ended by an empty field. A record without a `worktree` line is an error.
fn parse_worktree_porcelain_z(bytes: &[u8]) -> Result<Vec<WorktreeRecord>, SourceErrorCode> {
    let mut out = Vec::new();
    let mut current: Option<WorktreeRecord> = None;
    let mut fields = bytes.split(|b| *b == 0);
    while let Some(field) = fields.next() {
        if field.is_empty() {
            if let Some(rec) = current.take() {
                out.push(rec);
            }
            continue;
        }
        let (key, value) = match field.iter().position(|b| *b == b' ') {
            Some(i) => (&field[..i], &field[i + 1..]),
            None => (field, &field[field.len()..]),
        };
        if key == b"worktree" {
            if current.is_some() {
                return Err(SourceErrorCode::InventoryFailed);
            }
            current = Some(WorktreeRecord {
                path: PathBuf::from(OsStr::from_bytes(value)),
                ..Default::default()
            });
            continue;
        }
        let rec = current.as_mut().ok_or(SourceErrorCode::InventoryFailed)?;
        match key {
            b"branch" => rec.branch = Some(String::from_utf8_lossy(value).into_owned()),
            b"bare" => rec.bare = true,
            b"prunable" => rec.prunable = true,
            _ => {}
        }
    }
    if let Some(rec) = current {
        out.push(rec);
    }
    Ok(out)
}

// trace:STORY-4595 | ai:claude
/// Inherited variables that make git answer for another repository than the
/// one of its folder. GIT_CONFIG_NOSYSTEM and GIT_CONFIG_GLOBAL are not here:
/// the launcher sets them as a protection.
pub const GIT_REPOSITORY_SELECTORS: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_NAMESPACE",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
];

// trace:STORY-4595 | ai:claude
/// The paths of the non-bare work folders of `checkout`'s repository, byte
/// for byte as git names them (not resolved), within the explicit-read limits.
pub fn worktree_paths(checkout: &Path) -> Result<Vec<PathBuf>, SourceErrorCode> {
    let mut budget = Budget::new(&ReadLimits::explicit_read());
    let records = parse_worktree_porcelain_z(&list_worktrees(checkout, &mut budget)?)?;
    Ok(records
        .into_iter()
        .filter(|r| !r.bare)
        .map(|r| r.path)
        .collect())
}

/// Bounded `git worktree list --porcelain -z` from `checkout`, never from a
/// repository an inherited selector names.
fn list_worktrees(checkout: &Path, budget: &mut Budget) -> Result<Vec<u8>, SourceErrorCode> {
    let mut git = crate::git_ops::host_git_command(checkout);
    // trace:STORY-4595 | ai:claude
    for key in GIT_REPOSITORY_SELECTORS {
        git.env_remove(key);
    }
    let mut child = git
        .args(["worktree", "list", "--porcelain", "-z"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|_| SourceErrorCode::InventoryFailed)?;
    let stdout = child
        .stdout
        .take()
        .ok_or(SourceErrorCode::InventoryFailed)?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .take(INVENTORY_BYTES as u64 + 1)
            .read_to_end(&mut buf);
        buf
    });
    loop {
        if budget.expired() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SourceErrorCode::InventoryOverBudget);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader
                    .join()
                    .map_err(|_| SourceErrorCode::InventoryFailed)?;
                if out.len() > INVENTORY_BYTES || budget.take(out.len()).is_err() {
                    budget.limit.get_or_insert(ReadLimit::Bytes);
                    return Err(SourceErrorCode::InventoryOverBudget);
                }
                return if status.success() {
                    Ok(out)
                } else {
                    Err(SourceErrorCode::InventoryFailed)
                };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => return Err(SourceErrorCode::InventoryFailed),
        }
    }
}

type RootEntry = Result<PathBuf, (PathBuf, SourceErrorCode)>;

/// The requested checkout first, then every other registered product
/// worktree of the same common Git directory. The store worktree and bare
/// entries are not product sources; aliases of one directory appear once.
fn inventory(
    ctx: &MailboxContext,
    budget: &mut Budget,
) -> (Vec<RootEntry>, Option<SourceErrorCode>) {
    let requested = ctx.requested_checkout.path().to_path_buf();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    if let Ok(meta) = std::fs::metadata(&requested) {
        seen.insert((meta.dev(), meta.ino()));
    }
    let store = match &ctx.canonical {
        CanonicalCoverage::Store(s) => Some(s.path().to_path_buf()),
        _ => None,
    };
    let mut roots = vec![Ok(requested.clone())];
    let Some(repository) = &ctx.repository else {
        return (roots, Some(SourceErrorCode::NotAGitCheckout));
    };
    let records =
        match list_worktrees(&requested, budget).and_then(|b| parse_worktree_porcelain_z(&b)) {
            Ok(records) => records,
            Err(code) => return (roots, Some(code)),
        };
    let mut inventory_error = None;
    for rec in records {
        if rec.bare || rec.branch.as_deref() == Some(STORE_BRANCH) {
            continue;
        }
        // Only a path that is not there is missing. A present worktree that
        // cannot be resolved (EACCES, ELOOP, ...) and that git does not
        // report prunable is unreadable, so its `.deliveries/` went unread
        // and the F2 gate fails closed (advisor ruling).
        // trace:STORY-1843 | ai:claude
        let (canonical, unresolvable) = match std::fs::canonicalize(&rec.path) {
            Ok(path) => (Some(path), false),
            Err(e) => (None, e.kind() != std::io::ErrorKind::NotFound),
        };
        if canonical.is_some() && canonical == store {
            continue;
        }
        if canonical.as_ref() == Some(&requested) {
            continue;
        }
        if roots.len() >= budget.max_roots {
            budget.limit.get_or_insert(ReadLimit::Worktrees);
            inventory_error = Some(SourceErrorCode::InventoryOverBudget);
            break;
        }
        let Some(path) = canonical else {
            let code = if rec.prunable {
                SourceErrorCode::WorktreePrunable
            } else if unresolvable {
                SourceErrorCode::Unreadable
            } else {
                SourceErrorCode::WorktreeMissing
            };
            roots.push(Err((rec.path, code)));
            continue;
        };
        if rec.prunable {
            roots.push(Err((path, SourceErrorCode::WorktreePrunable)));
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&path) {
            if !seen.insert((meta.dev(), meta.ino())) {
                continue;
            }
        }
        match common_git_of(&path) {
            Ok(common) if common == *repository.path() => roots.push(Ok(path)),
            Ok(_) => roots.push(Err((path, SourceErrorCode::CommonGitMismatch))),
            Err(code) => roots.push(Err((path, code))),
        }
    }
    (roots, inventory_error)
}

// ── Pinned, no-follow, bounded source reads ──────────────────────────────────

/// A directory opened without following symlinks; children are opened
/// relative to its descriptor so a swapped ancestor cannot redirect reads.
struct PinnedDir {
    fd: OwnedFd,
}

fn errno_code(e: &std::io::Error) -> SourceErrorCode {
    match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::EMLINK) => SourceErrorCode::UnsafeEntry,
        Some(libc::ENOTDIR) => SourceErrorCode::LayoutUnsupported,
        Some(libc::EACCES) | Some(libc::EPERM) => SourceErrorCode::OwnershipRefused,
        _ => SourceErrorCode::Unreadable,
    }
}

fn set_errno(value: libc::c_int) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        *libc::__errno_location() = value
    };
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    unsafe {
        *libc::__error() = value
    };
}

/// Classify a NULL from `readdir` by the errno it left: zero is the end of
/// the directory, anything else an incomplete listing (fail closed).
fn readdir_end(errno: Option<i32>) -> Result<(), SourceErrorCode> {
    match errno {
        None | Some(0) => Ok(()),
        Some(_) => Err(SourceErrorCode::Unreadable),
    }
}

fn owned_ok(meta: &std::fs::Metadata) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o002 == 0
}

fn openat(dir: Option<&OwnedFd>, name: &OsStr, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    let c = CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let base = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    let fd = unsafe {
        libc::openat(
            base,
            c.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

impl PinnedDir {
    /// Open the source root itself. The root path is canonicalized (no
    /// symlink components); everything below it is opened relative to the
    /// pinned descriptor, no-follow.
    fn open_root(path: &Path) -> Result<Self, SourceErrorCode> {
        let fd = openat(None, path.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY)
            .map_err(|e| errno_code(&e))?;
        Ok(Self { fd })
    }

    /// `Ok(None)` when `name` does not exist.
    fn child_dir(&self, name: &str) -> Result<Option<PinnedDir>, SourceErrorCode> {
        match openat(
            Some(&self.fd),
            OsStr::new(name),
            libc::O_RDONLY | libc::O_DIRECTORY,
        ) {
            Ok(fd) => {
                let dir = PinnedDir { fd };
                if !owned_ok(&dir.metadata()?) {
                    return Err(SourceErrorCode::OwnershipRefused);
                }
                Ok(Some(dir))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            // Linux reports a symlink opened O_DIRECTORY|O_NOFOLLOW as
            // ENOTDIR, not ELOOP; a symlink is unsafe, not a layout file.
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) && self.is_symlink(name) => {
                Err(SourceErrorCode::UnsafeEntry)
            }
            Err(e) => Err(errno_code(&e)),
        }
    }

    fn is_symlink(&self, name: &str) -> bool {
        let Ok(c) = CString::new(name) else {
            return false;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        rc == 0 && st.st_mode & libc::S_IFMT == libc::S_IFLNK
    }

    fn metadata(&self) -> Result<std::fs::Metadata, SourceErrorCode> {
        let dup = self
            .fd
            .try_clone()
            .map_err(|_| SourceErrorCode::Unreadable)?;
        File::from(dup)
            .metadata()
            .map_err(|_| SourceErrorCode::Unreadable)
    }

    /// Make the exact canonical bytes used for retirement durable. Atomic
    /// publication alone does not fsync either the file or its directory.
    // trace:TASK-3420 | ai:codex
    fn sync_verified_message(
        &self,
        name: &OsStr,
        expected: &ObservedMessage,
        budget: &mut Budget,
    ) -> Result<(), SourceErrorCode> {
        let fd = openat(Some(&self.fd), name, libc::O_RDONLY).map_err(|e| errno_code(&e))?;
        let mut file = File::from(fd);
        let meta = file.metadata().map_err(|_| SourceErrorCode::Unreadable)?;
        if !meta.is_file() || meta.nlink() != 1 || !owned_ok(&meta) {
            return Err(SourceErrorCode::UnsafeEntry);
        }
        if budget.expired() || meta.len() > budget.max_message_bytes {
            return Err(SourceErrorCode::OverBudget);
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(budget.max_message_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| SourceErrorCode::Unreadable)?;
        let matches = fingerprint(&bytes) == expected.fingerprint;
        let stamp = matches && expected.message.from_session.is_some();
        budget.take(bytes.len() - usize::from(stamp) * SESSION_STAMP_BYTES)?;
        if !matches {
            return Err(SourceErrorCode::SourceChanged);
        }
        file.sync_all().map_err(|_| SourceErrorCode::Unreadable)?;
        File::from(
            self.fd
                .try_clone()
                .map_err(|_| SourceErrorCode::Unreadable)?,
        )
        .sync_all()
        .map_err(|_| SourceErrorCode::Unreadable)
    }

    /// Read regular file `name` (owned, single link, at most `limit` bytes).
    /// `Ok(None)` when it does not exist.
    fn read_file(&self, name: &OsStr, limit: u64) -> Result<Option<Vec<u8>>, SourceErrorCode> {
        Ok(self.read_file_meta(name, limit)?.map(|(bytes, _)| bytes))
    }

    /// [`Self::read_file`] with the metadata of the file that was read.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
    fn read_file_meta(
        &self,
        name: &OsStr,
        limit: u64,
    ) -> Result<Option<(Vec<u8>, std::fs::Metadata)>, SourceErrorCode> {
        self.read_entry(name, limit, false)
    }

    /// [`Self::read_file_meta`] for a read a [`Watch`] judges: a file of
    /// ours removed while it was open (zero links) is `Ok(None)`, gone.
    // trace:STORY-4595 | ai:claude
    fn read_watched(
        &self,
        name: &OsStr,
        limit: u64,
    ) -> Result<Option<(Vec<u8>, std::fs::Metadata)>, SourceErrorCode> {
        self.read_entry(name, limit, true)
    }

    fn read_entry(
        &self,
        name: &OsStr,
        limit: u64,
        watched: bool,
    ) -> Result<Option<(Vec<u8>, std::fs::Metadata)>, SourceErrorCode> {
        let fd = match openat(Some(&self.fd), name, libc::O_RDONLY) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(errno_code(&e)),
        };
        let mut file = File::from(fd);
        #[cfg(any(test, feature = "mailbox-test-support"))]
        read_hook::fire_opened(&file);
        let meta = file.metadata().map_err(|_| SourceErrorCode::Unreadable)?;
        if watched && meta.is_file() && meta.nlink() == 0 && owned_ok(&meta) {
            return Ok(None);
        }
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(SourceErrorCode::UnsafeEntry);
        }
        if !owned_ok(&meta) {
            return Err(SourceErrorCode::OwnershipRefused);
        }
        if meta.len() > limit {
            return Err(SourceErrorCode::OverBudget);
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| SourceErrorCode::Unreadable)?;
        if bytes.len() as u64 > limit {
            return Err(SourceErrorCode::OverBudget);
        }
        Ok(Some((bytes, meta)))
    }

    /// Entry names charged to the caller's allowance. A listing cut short by
    /// an I/O error is never "complete".
    fn names(
        &self,
        deadline: Instant,
        entries: &mut usize,
        limit: &mut Option<ReadLimit>,
    ) -> Result<Vec<Vec<u8>>, SourceErrorCode> {
        let dup = self
            .fd
            .try_clone()
            .map_err(|_| SourceErrorCode::Unreadable)?;
        let raw = std::os::fd::IntoRawFd::into_raw_fd(dup);
        let dirp = unsafe { libc::fdopendir(raw) };
        if dirp.is_null() {
            unsafe { libc::close(raw) };
            return Err(SourceErrorCode::Unreadable);
        }
        // Rewind: the duplicate shares the original's offset.
        unsafe { libc::rewinddir(dirp) };
        let mut out = Vec::new();
        let result = loop {
            if Instant::now() >= deadline {
                limit.get_or_insert(ReadLimit::Time);
                break Err(SourceErrorCode::OverBudget);
            }
            // readdir signals both end-of-directory and failure with NULL;
            // only a cleared errno tells them apart.
            set_errno(0);
            let entry = unsafe { libc::readdir(dirp) };
            if entry.is_null() {
                break readdir_end(std::io::Error::last_os_error().raw_os_error());
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                let Some(left) = entries.checked_sub(1) else {
                    limit.get_or_insert(ReadLimit::Entries);
                    break Err(SourceErrorCode::OverBudget);
                };
                *entries = left;
                out.push(name.to_vec());
            }
        };
        unsafe { libc::closedir(dirp) };
        result.map(|()| out)
    }
}

struct ObservedMessage {
    source: PathBuf,
    message: Message,
    fingerprint: String,
    recorded: Recorded,
    /// The file carried its own time; `false` when the timestamp is a
    /// fallback (the file's mtime) that replicas need not agree on.
    stamped: bool,
}

struct ObservedSource {
    mailbox: PinnedDir,
    identity: SourceIdentity,
    messages: Vec<ObservedMessage>,
    /// Delivery sidecars (slice D1).
    deliveries: Vec<DeliverySidecar>,
    /// Handover deliveries (slice D2b).
    handovers: Vec<DeliveryRecord>,
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Mirror of the writers' filename mapping for identities.
fn sanitize_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn fingerprint(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Project mailbox-list reads from original seat deliveries and their ACKs.
// trace:BUG-2986 | ai:codex
pub fn seat_list_reads(
    ctx: &MailboxContext,
    seats: BTreeMap<&str, &str>,
    limits: &ReadLimits,
) -> (HashSet<String>, bool) {
    use ReceiptLookup::{Read, ReadUntimed};
    let receipts = ReceiptInspector::new(ctx, limits);
    let mut budget = Budget::new(limits);
    let mut read = HashSet::new();
    let mut partial = receipts.partial() || receipts.roots.iter().any(Option::is_none);
    let mut live: HashMap<String, Vec<DeliverySidecar>> = HashMap::new();
    for path in receipts.roots.iter().flatten() {
        if budget.expired() || budget.limit.is_some() {
            break;
        }
        let Ok(sidecars) = read_source_deliveries(path, &[".aida", "mailbox"], &mut budget, true)
        else {
            partial = true;
            continue;
        };
        for s in sidecars {
            if seats.contains_key(s.message_id.as_str()) {
                live.entry(s.message_id.clone()).or_default().push(s);
            }
        }
    }
    let retained = ctx
        .repository
        .as_ref()
        .filter(|_| budget.limit.is_none() && seats.keys().any(|id| !live.contains_key(*id)))
        .and_then(|r| {
            RetainedDeliveries::open(r.path(), &mut budget)
                .inspect_err(|_| partial = true)
                .ok()
        });
    // Only a complete listing can rule out a retained record.
    // trace:BUG-2986 STORY-4555 | ai:codex
    let named = (retained.as_ref()).and_then(|r| {
        r.ids(exact_stem, &mut budget)
            .inspect_err(|_| partial = true)
            .ok()
    });
    // trace:BUG-2986 | ai:codex
    let ordered = [true, false].into_iter().flat_map(|explicit| {
        seats
            .iter()
            .filter(move |(_, to)| to.starts_with("seat:") == explicit)
    });
    for (&id, &seat) in ordered.filter(|(id, _)| safe_id(id)) {
        if budget.expired() {
            break;
        }
        let replicas = live
            .remove(id)
            .or_else(|| {
                if named.as_ref().is_some_and(|n| !n.contains(id)) {
                    return None;
                }
                retained
                    .as_ref()?
                    .lookup(id, &mut budget)
                    .inspect_err(|_| partial = true)
                    .ok()
            })
            .unwrap_or_default();
        if replicas.is_empty() {
            partial |= seat.starts_with("seat:");
            continue;
        }
        if replicas.iter().any(|s| s != &replicas[0]) {
            partial = true;
            continue;
        }
        for d in &replicas[0].deliveries {
            let Some(c) = &d.cohort else { continue };
            if c.role != seat || d.notice_of.is_some() || d.run_uuid.is_some() {
                continue;
            }
            let owner = match (&d.recipient_uuid, d.queued_for_role) {
                (Some(uuid), false) if c.reader_uuids.contains(uuid) => Some(uuid.clone()),
                (None, true) => read_binding(ctx, &d.delivery_id, &mut budget)
                    .inspect_err(|_| partial = true)
                    .ok()
                    .flatten(),
                _ => None,
            };
            let ack = owner.map(|uuid| receipts.lookup(&uuid.receipt_key(), id));
            if matches!(ack, Some(Read { .. } | ReadUntimed)) {
                read.insert(id.to_owned());
                break;
            }
        }
    }
    partial |= budget.limit.is_some();
    (read, partial || receipts.partial() || budget.expired())
}

/// The sidecars of a source whose full read failed: its `.deliveries/`
/// read on its own, no-follow and budgeted. An absent mailbox or
/// `.deliveries/` holds none. `Err`: they could not be read (ruling F2).
// trace:STORY-1843 | ai:claude
fn read_source_deliveries(
    root: &Path,
    components: &[&str],
    budget: &mut Budget,
    lenient: bool,
) -> Result<Vec<DeliverySidecar>, SourceErrorCode> {
    let mailbox = root.join(components.iter().collect::<PathBuf>());
    let watch = Watch::new(&mailbox, lenient);
    let mut dir = PinnedDir::open_root(root)?;
    for component in components.iter().copied().chain([DELIVERIES_DIR]) {
        match dir.child_dir(component)? {
            Some(child) => dir = child,
            None => return Ok(Vec::new()),
        }
    }
    read_sidecars(&dir, budget, &watch)
}

// The per-file and entry caps bound the extra physical input to one stamp per entry.
// trace:BUG-2839 | ai:codex
const SESSION_STAMP_BYTES: usize = 94;

/// Read every top-level `*.json` message under `root/<components…>`.
/// `Ok(None)` when the mailbox directory (or an ancestor) does not exist.
/// `lenient`: a live local source, whose listed file that is gone is left
/// out when a deletion of old mail was seen beside it ([`Watch`]).
fn read_source(
    root: &Path,
    components: &[&str],
    budget: &mut Budget,
    lenient: bool,
) -> Result<Option<ObservedSource>, SourceErrorCode> {
    let mailbox_path = root.join(components.iter().collect::<PathBuf>());
    // Looked at before the first listing. trace:STORY-4595 | ai:claude
    let watch = Watch::new(&mailbox_path, lenient);
    let mut dir = PinnedDir::open_root(root)?;
    for component in components {
        match dir.child_dir(component)? {
            Some(child) => dir = child,
            None => return Ok(None),
        }
    }
    let meta = dir.metadata()?;
    let identity = SourceIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
    };
    let (mut messages, mut names) = (Vec::new(), Vec::new());
    let listed = budget.names(&dir)?;
    watch.fire("listed");
    for name in listed {
        if !name.ends_with(b".json") || name.starts_with(b".") {
            continue;
        }
        if budget.expired() {
            return Err(SourceErrorCode::OverBudget);
        }
        let Some((bytes, meta)) =
            budget.file(dir.read_watched(OsStr::from_bytes(&name), budget.max_message_bytes))?
        else {
            // Listed but gone: the source changed under the read, unless a
            // deletion was seen. trace:STORY-4595 | ai:claude
            watch.gone()?;
            continue;
        };
        // Invalid JSON becomes null and fails envelope decoding below, after charging.
        let mut value = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
        let recorded = Recorded::of(&value);
        // An unstamped or seconds-scale time is normalized like every other
        // reader's, the unstamped one dated by this replica's mtime until
        // reconciliation settles it across replicas.
        // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
        let stamped = written_timestamp(&value).is_some_and(|ts| ts > 0);
        normalize_message_value(&mut value, || mtime_millis(&meta));
        let decoded = serde_json::from_value::<Message>(value)
            .ok()
            .filter(|m| safe_id(&m.id));
        let stamp = decoded.as_ref().is_some_and(|m| m.from_session.is_some());
        budget.take(bytes.len() - usize::from(stamp) * SESSION_STAMP_BYTES)?;
        let message = decoded.ok_or(SourceErrorCode::CorruptMessage)?;
        messages.push(ObservedMessage {
            source: mailbox_path.join(OsStr::from_bytes(&name)),
            fingerprint: fingerprint(&bytes),
            message,
            recorded,
            stamped,
        });
        names.push(name);
    }
    watch.fire("read");
    let mut handovers = Vec::new();
    let mut deliveries = match dir.child_dir(DELIVERIES_DIR)? {
        Some(sidecars) => {
            // trace:STORY-1843 | ai:claude
            if let Some(handover) = sidecars.child_dir(HANDOVER_DIR)? {
                for name in budget.names(&handover)? {
                    if !name.ends_with(b".json") || name.starts_with(b".") {
                        continue;
                    }
                    if budget.expired() {
                        return Err(SourceErrorCode::OverBudget);
                    }
                    let read = handover.read_watched(OsStr::from_bytes(&name), DELIVERY_FILE_CAP);
                    let Some(bytes) = budget.file(read.map(|r| r.map(|(b, _)| b)))? else {
                        // trace:STORY-4595 | ai:claude
                        watch.gone()?;
                        continue;
                    };
                    budget.take(bytes.len())?;
                    let name =
                        std::str::from_utf8(&name).map_err(|_| SourceErrorCode::CorruptMessage)?;
                    handovers.push(
                        parse_handover(&bytes, name)
                            .map_err(|_| SourceErrorCode::CorruptMessage)?,
                    );
                }
            }
            read_sidecars(&sidecars, budget, &watch)?
        }
        None => Vec::new(),
    };
    // trace:STORY-4595 | ai:claude
    watch.drop_deleted(&dir, &names, &mut messages, &mut deliveries, &mut handovers)?;
    // Recheck that the path still names the directory that was read.
    let mut again = PinnedDir::open_root(root)?;
    for component in components {
        again = again
            .child_dir(component)?
            .ok_or(SourceErrorCode::SourceChanged)?;
    }
    if again.metadata().map(|m| (m.dev(), m.ino()))? != (identity.dev, identity.ino) {
        return Err(SourceErrorCode::SourceChanged);
    }
    Ok(Some(ObservedSource {
        mailbox: dir,
        identity,
        messages,
        deliveries,
        handovers,
    }))
}

// ── A deletion of old mail beside a live source ─────────────────────────────

/// The folder beside a local mailbox (`.aida/mailbox-purge/`) where
/// `aida mailbox purge --delete` keeps one folder per run. Once made it is
/// never removed, so its mtime tells a reader that a run began or ended.
// trace:STORY-4595 | ai:claude
pub const PURGE_WORK_DIR: &str = "mailbox-purge";

/// `20261228T101010Z-0123abcd`, as the archive step names an archive.
// trace:STORY-4595 | ai:claude
pub fn archive_name(n: &str) -> bool {
    let b = n.as_bytes();
    let digits = b.len() == 25 && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit);
    let hex = b
        .get(17..)
        .is_some_and(|h| h.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
    digits && hex && (b[8], b[15], b[16]) == (b'T', b'Z', b'-')
}

/// Whether `path` in the work folder is the folder of one run: a real
/// folder, no link, with the name of an archive. `Err`: no look was possible.
// trace:STORY-4595 | ai:claude
pub fn purge_run(path: &Path) -> std::io::Result<bool> {
    let named = path.file_name().and_then(OsStr::to_str);
    if !named.is_some_and(archive_name) {
        return Ok(false);
    }
    Ok(path.symlink_metadata()?.is_dir())
}

/// Identity and mtime of the work folder; `None` when it does not exist.
type Look = Option<(u64, u64, i64, i64)>;

/// Any error but ENOENT, or something that is no folder, is no answer.
fn look(parent: &Path) -> Result<Look, SourceErrorCode> {
    match std::fs::symlink_metadata(parent) {
        Ok(m) if m.is_dir() => Ok(Some((m.dev(), m.ino(), m.mtime(), m.mtime_nsec()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(SourceErrorCode::SourceChanged),
    }
}

/// What one read of a source saw of deletions beside it. Strict: every
/// listed file that is gone is [`SourceErrorCode::SourceChanged`].
// trace:STORY-4595 | ai:claude
struct Watch {
    #[cfg_attr(not(any(test, feature = "mailbox-test-support")), allow(dead_code))]
    mailbox: PathBuf,
    /// Lenient: the work folder and how it looked before the first listing.
    deletion: Option<(PathBuf, Result<Look, SourceErrorCode>)>,
}

impl Watch {
    fn new(mailbox: &Path, lenient: bool) -> Self {
        let deletion = lenient.then(|| {
            let parent = mailbox.with_file_name(PURGE_WORK_DIR);
            let before = look(&parent);
            (parent, before)
        });
        Watch {
            mailbox: mailbox.to_path_buf(),
            deletion,
        }
    }

    /// A deletion was seen: a run folder is there now, or the work folder
    /// differs from the look before the listing.
    fn seen(&self) -> Result<bool, SourceErrorCode> {
        let Some((parent, before)) = &self.deletion else {
            return Ok(false);
        };
        let (now, before) = (look(parent)?, (*before)?);
        if now != before {
            return Ok(true);
        }
        if now.is_none() {
            return Ok(false);
        }
        // Only a run folder is a sign; one gone when looked at just ended.
        let runs = std::fs::read_dir(parent).map_err(|_| SourceErrorCode::SourceChanged)?;
        for entry in runs {
            let entry = entry.map_err(|_| SourceErrorCode::SourceChanged)?;
            match purge_run(&entry.path()) {
                Ok(false) => (),
                Ok(true) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(_) => return Err(SourceErrorCode::SourceChanged),
            }
        }
        Ok(false)
    }

    /// A listed file is gone: left out only when a deletion was seen.
    fn gone(&self) -> Result<(), SourceErrorCode> {
        match self.seen()? {
            true => Ok(()),
            false => Err(SourceErrorCode::SourceChanged),
        }
    }

    /// After a seen deletion, the mails read that are gone now are left out
    /// with their records: a mail is removed before its records, so one that
    /// is still there has them all.
    fn drop_deleted(
        &self,
        dir: &PinnedDir,
        names: &[Vec<u8>],
        messages: &mut Vec<ObservedMessage>,
        deliveries: &mut Vec<DeliverySidecar>,
        handovers: &mut Vec<DeliveryRecord>,
    ) -> Result<(), SourceErrorCode> {
        if !self.seen()? {
            return Ok(());
        }
        let mut gone = HashSet::new();
        let mut kept = Vec::new();
        for (name, observed) in names.iter().zip(std::mem::take(messages)) {
            match dir.absent(OsStr::from_bytes(name))? {
                true => drop(gone.insert(observed.message.id.clone())),
                false => kept.push(observed),
            }
        }
        *messages = kept;
        deliveries.retain(|d| !gone.contains(&d.message_id));
        handovers.retain(|h| !gone.contains(&h.message_id));
        Ok(())
    }

    fn fire(&self, _stage: &str) {
        #[cfg(any(test, feature = "mailbox-test-support"))]
        read_hook::fire(&self.mailbox, _stage);
    }
}

impl PinnedDir {
    /// Only ENOENT is absent; any other error is no answer.
    fn absent(&self, name: &OsStr) -> Result<bool, SourceErrorCode> {
        let c = CString::new(name.as_bytes()).map_err(|_| SourceErrorCode::Unreadable)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let flags = libc::AT_SYMLINK_NOFOLLOW;
        let rc = unsafe { libc::fstatat(self.fd.as_raw_fd(), c.as_ptr(), &mut st, flags) };
        match (rc, std::io::Error::last_os_error().raw_os_error()) {
            (0, _) => Ok(false),
            (_, Some(libc::ENOENT)) => Ok(true),
            _ => Err(SourceErrorCode::Unreadable),
        }
    }
}

/// Test builds only: a change that runs once when a read of one mailbox
/// folder reaches a stage ("listed", "read", "records"), on any thread.
// trace:STORY-4595 | ai:claude
#[cfg(any(test, feature = "mailbox-test-support"))]
#[doc(hidden)]
pub mod read_hook {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    type Change = Box<dyn FnOnce() + Send>;
    static HOOKS: Mutex<Vec<(PathBuf, &'static str, Change)>> = Mutex::new(Vec::new());

    fn hooks() -> std::sync::MutexGuard<'static, Vec<(PathBuf, &'static str, Change)>> {
        HOOKS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `change` runs at `stage` of the next read of `mailbox`.
    pub fn at(mailbox: &Path, stage: &'static str, change: impl FnOnce() + Send + 'static) {
        let path = mailbox.canonicalize().unwrap_or_else(|_| mailbox.into());
        hooks().push((path, stage, Box::new(change)));
    }

    /// Every change for `mailbox` that did not run is dropped.
    pub fn clear(mailbox: &Path) {
        let path = mailbox.canonicalize().unwrap_or_else(|_| mailbox.into());
        hooks().retain(|(p, _, _)| *p != path);
    }

    type Opened = Vec<((u64, u64), Change)>;
    static OPENED: Mutex<Opened> = Mutex::new(Vec::new());

    fn opened() -> std::sync::MutexGuard<'static, Opened> {
        OPENED.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `change` runs once when a read has opened the file `path` is now,
    /// before it looks at its metadata. trace:STORY-4595 | ai:claude
    pub fn at_opened(path: &Path, change: impl FnOnce() + Send + 'static) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).unwrap();
        opened().push(((m.dev(), m.ino()), Box::new(change)));
    }

    pub(super) fn fire_opened(file: &std::fs::File) {
        use std::os::unix::fs::MetadataExt;
        let due = {
            let mut all = opened();
            if all.is_empty() {
                return;
            }
            let Ok(m) = file.metadata() else { return };
            let at = all.iter().position(|(id, _)| *id == (m.dev(), m.ino()));
            at.map(|i| all.remove(i).1)
        };
        if let Some(change) = due {
            change();
        }
    }

    pub(super) fn fire(mailbox: &Path, stage: &str) {
        let due = {
            let mut all = hooks();
            if all.is_empty() {
                return;
            }
            let path = mailbox.canonicalize().unwrap_or_else(|_| mailbox.into());
            let at = all.iter().position(|(p, s, _)| *p == path && *s == stage);
            at.map(|i| all.remove(i).2)
        };
        if let Some(change) = due {
            change();
        }
    }
}

// ── Naming refused entries ──────────────────────────────────────────────────

/// Why the reader refuses an entry with [`SourceErrorCode::OwnershipRefused`].
// trace:BUG-2921 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Owned by `uid`, while this process runs as `own`.
    OtherOwner {
        uid: u32,
        own: u32,
    },
    WorldWritable,
    NoAccess,
}

#[derive(Debug)]
pub struct RefusedEntry {
    pub root: PathBuf,
    /// Relative to the source `root`.
    pub path: PathBuf,
    pub directory: bool,
    pub refusal: Refusal,
}

/// What [`refused_entries`] found: at most three entries, how many `more`,
/// and whether a limit cut the search short.
#[derive(Debug, Default)]
pub struct RefusedEntries {
    pub first: Vec<RefusedEntry>,
    pub more: usize,
    pub stopped_early: bool,
    seen: HashSet<PathBuf>,
}

/// The entries that made [`read_source`] or [`read_evidence`] refuse a source
/// for owner or mode. Read-only, for display: it visits the same entries,
/// no-follow, judges with [`owned_ok`], stops at `limits` or after a second.
// trace:BUG-2921 | ai:claude
pub fn refused_entries(
    snapshot: &LogicalSnapshot,
    audience: &ResolvedAudience,
    limits: &ReadLimits,
) -> RefusedEntries {
    use ReadEvidence::Acknowledged;
    let mut budget = Budget::new(limits);
    budget.deadline = limits.deadline.min(Instant::now() + Duration::from_secs(1));
    let mut found = RefusedEntries::default();
    for (index, source) in snapshot.sources.iter().enumerate() {
        let (root, mailbox, local) = match &source.kind {
            SourceKind::Local(root) => (root, ".aida/mailbox", true),
            SourceKind::Canonical(root) => (root, "mailbox", false),
        };
        if source.status == SourceStatus::Error(SourceErrorCode::OwnershipRefused) {
            found.stopped_early |= found.search(root, mailbox, &mut budget).is_none();
            // The reader asks the anchor first and stops at the first receipt.
            let asked = snapshot.records.iter().filter(|r| match r.read {
                Acknowledged { origin, .. } => matches!(origin, AckOrigin::Source(n) if index <= n),
                _ => local,
            });
            for record in asked.take_while(|_| !budget.expired()) {
                for key in receipt_keys(audience, record) {
                    let (key, id) = (sanitize_key(&key), &record.message.id);
                    found.open_file(root, &format!("{mailbox}/.read-receipts/{key}/{id}.txt"));
                    found.open_file(root, &format!("{mailbox}/.read/{key}.txt"));
                }
            }
            found.stopped_early |= budget.expired();
        }
    }
    found
}

impl RefusedEntries {
    fn search(&mut self, root: &Path, mailbox: &str, budget: &mut Budget) -> Option<()> {
        let mut path = PathBuf::new();
        let mut next = self.open(None, root, &path, true);
        let mut components = mailbox.split('/').chain([DELIVERIES_DIR, HANDOVER_DIR]);
        while let Some(dir) = next {
            if path.starts_with(mailbox) {
                for name in budget.names(&dir).ok()? {
                    if budget.expired() {
                        return None;
                    }
                    if name.ends_with(b".json") && !name.starts_with(b".") {
                        let file = path.join(OsStr::from_bytes(&name));
                        self.open(Some(&dir), root, &file, false);
                    }
                }
            }
            next = components.next().and_then(|component| {
                path.push(component);
                self.open(Some(&dir), root, &path, true)
            });
        }
        Some(())
    }

    /// Open the `.txt` file and each directory on the way to it.
    fn open_file(&mut self, root: &Path, file: &str) {
        let mut path = PathBuf::new();
        let mut entry = self.open(None, root, &path, true);
        for name in file.split('/') {
            path.push(name);
            entry = entry.and_then(|d| self.open(Some(&d), root, &path, !name.ends_with(".txt")));
        }
    }

    /// Open `path` (the root itself without a `parent`) as the reader does,
    /// or record why the reader refuses it.
    fn open(
        &mut self,
        parent: Option<&PinnedDir>,
        root: &Path,
        path: &Path,
        directory: bool,
    ) -> Option<PinnedDir> {
        let name = path.file_name().unwrap_or(root.as_os_str());
        let flags = libc::O_RDONLY | if directory { libc::O_DIRECTORY } else { 0 };
        // A directory without search permission opens, but no entry of it does.
        let opened = openat(parent.map(|d| &d.fd), name, flags).and_then(|fd| {
            if directory {
                openat(Some(&fd), OsStr::new("."), flags)?;
            }
            Ok(PinnedDir { fd })
        });
        let (meta, refusal) = match opened {
            Ok(entry) => {
                let meta = entry.metadata().ok()?;
                // The reader never judges the root's owner, and refuses a
                // special or linked file as unsafe before it judges that.
                let judged = directory || (meta.is_file() && meta.nlink() == 1);
                if parent.is_none() || !judged || owned_ok(&meta) {
                    return Some(entry);
                }
                (meta, Refusal::WorldWritable)
            }
            // It cannot be opened, so only its path can tell the owner.
            Err(e) if errno_code(&e) == SourceErrorCode::OwnershipRefused => {
                let meta = std::fs::symlink_metadata(root.join(path)).ok();
                (meta.filter(|m| !m.is_symlink())?, Refusal::NoAccess)
            }
            Err(_) => return None,
        };
        let new = self.seen.insert(root.join(path));
        if !new || self.first.len() == 3 {
            self.more += usize::from(new);
            return None;
        }
        let (uid, own) = (meta.uid(), unsafe { libc::geteuid() });
        let other = (uid != own).then_some(Refusal::OtherOwner { uid, own });
        self.first.push(RefusedEntry {
            root: root.to_path_buf(),
            path: path.to_path_buf(),
            directory,
            refusal: other.unwrap_or(refusal),
        });
        None
    }
}

// ── Delivery ownership (slice D1) ───────────────────────────────────────────

/// How a message with a delivery sidecar relates to this audience.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeliveryGate {
    /// This audience's recipient owns a delivery of it: the record it owns.
    Owned(RecipientUuid, Box<DeliveryRecord>),
    /// Not owned here: a cohort this reader is not in, a queued delivery
    /// bound to someone else, or one this reader may still bind.
    NotOwned,
}

/// Sidecars by message ID, the gate for every message the audience is
/// addressed to, the queued deliveries this reader may bind, and the IDs
/// whose sidecar replicas disagree (never projected).
///
/// A role message with no live sidecar is looked up by ID in the retained
/// copies of retired sources, so a replica elsewhere keeps its cohort gate
/// after the sending worktree is retired. Faults stay local to their
/// message: a retained sidecar or a queued delivery's binding that cannot be
/// read or parsed hides that one message (its ownership is unknown) and
/// offers nothing to bind. An over-budget lookup also marks the retained
/// inventory incomplete. Unrelated observed deliveries remain eligible for
/// ACK. Failure to open the retained inventory vetoes ACK for the snapshot
/// via AckError::Partial and leaves receipt-anchor evidence separate.
// trace:TASK-3861 | ai:codex
///
/// `salvaged`: the sidecars of live sources whose message read failed but
/// whose `.deliveries/` was read on its own.
///
/// Fail closed (ruling F2): when `unsighted` (a live source's `.deliveries/`
/// was not read, so the snapshot is already partial), a
/// role message with no sidecar found anywhere has unknown ownership and is
/// hidden from every reader of this snapshot, never served as legacy role
/// mail. Direct seat mail always requires a sidecar, even after a complete
/// search. Vendor-group mail never carries a sidecar and is never gated.
// trace:STORY-1843 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-178 | ai:codex
fn delivery_gates(
    ctx: &MailboxContext,
    observed: &[Option<ObservedSource>],
    salvaged: Vec<DeliverySidecar>,
    unsighted: bool,
    audience: &PolicySubject<'_>,
    budget: &mut Budget,
) -> (
    HashMap<String, DeliveryGate>,
    Vec<PendingDelivery>,
    Conflicts,
    Vec<String>,
    Vec<SeatSidecarIssue>,
    bool,
    Option<SourceErrorCode>,
    Option<ReadLimit>,
) {
    let mut sidecars: BTreeMap<String, Vec<DeliverySidecar>> = BTreeMap::new();
    let mut handovers: HashMap<&str, Vec<&DeliveryRecord>> = HashMap::new();
    let mut threads: HashMap<&str, BTreeSet<String>> = HashMap::new();
    let mut addressed: HashSet<&str> = HashSet::new();
    let mut delivery_addressed = BTreeSet::new();
    let mut seat_addressed = HashMap::new();
    let mut deleted = HashSet::new();
    for sidecar in salvaged {
        sidecars
            .entry(sidecar.message_id.clone())
            .or_default()
            .push(sidecar);
    }
    for source in observed.iter().flatten() {
        for sidecar in &source.deliveries {
            sidecars
                .entry(sidecar.message_id.clone())
                .or_default()
                .push(sidecar.clone());
        }
        for record in &source.handovers {
            handovers
                .entry(&record.message_id)
                .or_default()
                .push(record);
        }
        for m in &source.messages {
            threads
                .entry(&m.message.id)
                .or_default()
                .insert(m.message.thread_id.clone());
            if m.message.deleted {
                deleted.insert(m.message.id.as_str());
            }
            let undeleted = Message {
                deleted: false,
                ..m.message.clone()
            };
            let keys = audience.matching_keys(&undeleted);
            if !keys.is_empty() {
                addressed.insert(&m.message.id);
            }
            // Seat sends always write delivery records. Match the actual envelope
            // so a broadcast reaching a seat keeps its ordinary shared visibility.
            // trace:STORY-2767 | ai:codex
            if (!keys.is_empty() || audience.inspect_all_seat_sidecars)
                && matches!(&m.message.to, Recipient::Agent(to) if to.starts_with("seat:"))
            {
                seat_addressed
                    .entry(m.message.id.as_str())
                    .or_insert(&m.source);
                delivery_addressed.insert(m.message.id.as_str());
            } else if keys
                .iter()
                .any(|k| audience.role_keys().iter().any(|s| s == k))
            {
                delivery_addressed.insert(m.message.id.as_str());
            }
        }
    }
    let mut unknown_ids = BTreeSet::new();
    let mut gates = HashMap::new();
    let wanted: Vec<&str> = delivery_addressed
        .into_iter()
        .filter(|id| !sidecars.contains_key(*id))
        .collect();
    // trace:TASK-3851 | ai:codex
    let mut retained_inventory_incomplete = false;
    let mut retained_open_error = None;
    let mut unexamined = HashSet::new();
    if let (false, Some(common)) = (wanted.is_empty(), &ctx.repository) {
        match RetainedDeliveries::open(common.path(), budget) {
            Ok(retained) => {
                // Only a complete listing, read in time, can rule out a retained record.
                // When it fails, the lookups below report their own limit.
                // trace:BUG-3032 | ai:claude
                let limit = budget.limit;
                let named = retained
                    .ids(record_stem, budget)
                    .and_then(|named| budget.check_retained_deadline().map(|()| named))
                    .map(lower_case_names)
                    .unwrap_or_else(|_| {
                        budget.limit = limit;
                        None
                    });
                for id in wanted.iter().copied() {
                    if !may_be_retained(named.as_ref(), id) {
                        continue;
                    }
                    match retained.lookup(id, budget) {
                        Ok(found) if !found.is_empty() => {
                            sidecars.insert(id.to_string(), found);
                        }
                        Ok(_) => {}
                        Err(code) => {
                            if code == SourceErrorCode::OverBudget {
                                retained_inventory_incomplete = true;
                                unexamined.insert(id);
                            }
                            unknown_ids.insert(id.to_string());
                            gates.insert(id.to_string(), DeliveryGate::NotOwned);
                        }
                    }
                }
            }
            Err(code) => {
                retained_open_error = Some(code);
                retained_inventory_incomplete = true;
                for &id in &wanted {
                    if code == SourceErrorCode::OverBudget {
                        unexamined.insert(id);
                    }
                    unknown_ids.insert(id.to_string());
                    gates.insert(id.to_string(), DeliveryGate::NotOwned);
                }
            }
        }
    }
    let retained_limit = budget.limit.take();
    let mut missing_seat_sidecars = Vec::new();
    for id in wanted {
        if (unsighted || seat_addressed.contains_key(id)) && !sidecars.contains_key(id) {
            // Retained lookup failures and unread sources are unknown, not confirmed absences.
            // trace:TASK-3846 | ai:codex
            if let Some(&source) = seat_addressed.get(id).filter(|_| !deleted.contains(id)) {
                let reason = if unexamined.contains(id) {
                    "UNEXAMINED"
                } else if unsighted || unknown_ids.contains(id) {
                    "UNVERIFIED"
                } else {
                    "delivery sidecar missing"
                };
                missing_seat_sidecars.push(SeatSidecarIssue {
                    id: id.to_owned(),
                    source: source.clone(),
                    reason,
                });
            }
            unknown_ids.insert(id.to_string());
            gates.insert(id.to_string(), DeliveryGate::NotOwned);
        }
    }
    let mut pending = Vec::new();
    let mut conflicts = Vec::new();
    for (id, replicas) in &sidecars {
        let id = id.as_str();
        if replicas.iter().any(|r| *r != replicas[0]) {
            gates.insert(id.to_string(), DeliveryGate::NotOwned);
            if addressed.contains(id) {
                conflicts.push((id.to_string(), threads.remove(id).unwrap_or_default()));
            }
            continue;
        }
        let sidecar = &replicas[0];
        if !addressed.contains(id) {
            gates.insert(id.to_string(), DeliveryGate::NotOwned);
            continue;
        }
        let mut bindings = HashMap::new();
        let mut unknown = false;
        for delivery_id in sidecar.queued_ids() {
            match read_binding(ctx, delivery_id, budget) {
                Ok(bound) => {
                    bindings.insert(delivery_id.to_string(), bound);
                }
                Err(_) => unknown = true,
            }
        }
        if unknown {
            unknown_ids.insert(id.to_string());
        }
        let handed = valid_handovers(sidecar, handovers.get(id).map(Vec::as_slice));
        let owned = audience
            .recipient()
            .and_then(|own| owned_record(sidecar, &handed, own, &bindings));
        let gate = match audience.recipient() {
            Some(own) if owned.is_some() => {
                DeliveryGate::Owned(own.clone(), Box::new(owned.expect("checked")))
            }
            // trace:BUG-3049 | ai:codex
            Some(_) if !unknown && !deleted.contains(id) => {
                pending.extend(
                    sidecar
                        .queued_ids()
                        .filter(|d| bindings.get(*d).is_some_and(Option::is_none))
                        .map(|d| PendingDelivery {
                            message_id: id.to_string(),
                            delivery_id: d.to_string(),
                        }),
                );
                DeliveryGate::NotOwned
            }
            _ => DeliveryGate::NotOwned,
        };
        gates.insert(id.to_string(), gate);
    }
    (
        gates,
        pending,
        conflicts,
        unknown_ids.into_iter().collect(),
        missing_seat_sidecars,
        retained_inventory_incomplete,
        retained_open_error,
        retained_limit,
    )
}

/// Where retired sources' mailboxes are kept, below the common Git dir:
/// `retained/<source-key>/<generation>/data/` mirrors the mailbox.
const RETAINED_PATH: [&str; 3] = ["aida", "mail-lifecycle", "retained"];

/// The `.deliveries/` directories of the retained copies of retired
/// sources, pinned once per snapshot (one directory per retired
/// generation that holds sidecars), then looked up by exact message ID:
/// no sidecar is read unless the view holds a message it names.
// trace:STORY-1843 | ai:claude
struct RetainedDeliveries {
    dirs: Vec<PinnedDir>,
}

#[cfg(test)]
thread_local!(static FAIL_RETAINED_LISTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

impl RetainedDeliveries {
    fn open(common: &Path, budget: &mut Budget) -> Result<Self, SourceErrorCode> {
        let result = Self::open_generations(common, budget);
        budget.check_retained_deadline()?;
        result
    }

    fn open_generations(common: &Path, budget: &mut Budget) -> Result<Self, SourceErrorCode> {
        let mut dir = PinnedDir::open_root(common)?;
        for component in RETAINED_PATH {
            match dir.child_dir(component)? {
                Some(child) => dir = child,
                None => return Ok(Self { dirs: Vec::new() }),
            }
        }
        let mut dirs = Vec::new();
        for key in budget.retained_names(&dir)? {
            let Some(key_dir) = dir.child_dir(&String::from_utf8_lossy(&key))? else {
                continue;
            };
            for generation in budget.retained_names(&key_dir)? {
                budget.check_retained_deadline()?;
                let Some(gen_dir) = key_dir.child_dir(&String::from_utf8_lossy(&generation))?
                else {
                    continue;
                };
                if let Some(sidecars) = gen_dir
                    .child_dir("data")?
                    .map(|data| data.child_dir(DELIVERIES_DIR))
                    .transpose()?
                    .flatten()
                {
                    dirs.push(sidecars);
                }
            }
        }
        Ok(Self { dirs })
    }

    /// The message IDs with a retained sidecar: each folder listed once.
    /// `stem` decides which file names count.
    // trace:BUG-2986 BUG-3032 | ai:claude
    fn ids(
        &self,
        stem: fn(&[u8]) -> Option<&[u8]>,
        budget: &mut Budget,
    ) -> Result<HashSet<String>, SourceErrorCode> {
        #[cfg(test)]
        if FAIL_RETAINED_LISTING.get() {
            return Err(SourceErrorCode::Unreadable);
        }
        let mut ids = HashSet::new();
        for dir in &self.dirs {
            let names = budget.retained_names(dir)?;
            let stems = names.iter().filter_map(|name| stem(name));
            ids.extend(stems.map(|stem| String::from_utf8_lossy(stem).into_owned()));
        }
        Ok(ids)
    }

    /// Every retained sidecar for message `id`. `Err` when one exists but
    /// cannot be read or parsed: that message's ownership is unknown.
    fn lookup(
        &self,
        id: &str,
        budget: &mut Budget,
    ) -> Result<Vec<DeliverySidecar>, SourceErrorCode> {
        let result = self.probe_generations(id, budget);
        budget.check_retained_deadline()?;
        result
    }

    fn probe_generations(
        &self,
        id: &str,
        budget: &mut Budget,
    ) -> Result<Vec<DeliverySidecar>, SourceErrorCode> {
        if budget.expired() || budget.retained_probes_left == 0 {
            budget.limit.get_or_insert(ReadLimit::Entries);
            return Err(SourceErrorCode::OverBudget);
        }
        let name = format!("{id}.json");
        let mut out = Vec::new();
        if self.dirs.is_empty() {
            budget.retained_probes_left -= 1;
        }
        for dir in &self.dirs {
            if budget.expired() {
                return Err(SourceErrorCode::OverBudget);
            }
            budget.retained_probes_left =
                budget.retained_probes_left.checked_sub(1).ok_or_else(|| {
                    budget.limit.get_or_insert(ReadLimit::Entries);
                    SourceErrorCode::OverBudget
                })?;
            let bytes = budget.file(dir.read_file(OsStr::new(&name), DELIVERY_FILE_CAP))?;
            let Some(bytes) = bytes else { continue };
            budget.take(bytes.len())?;
            out.push(
                DeliverySidecar::parse(&bytes, id).map_err(|_| SourceErrorCode::CorruptMessage)?,
            );
        }
        Ok(out)
    }
}

/// Parse every `<message-id>.json` sidecar in a `.deliveries/` directory.
fn read_sidecars(
    sidecars: &PinnedDir,
    budget: &mut Budget,
    watch: &Watch,
) -> Result<Vec<DeliverySidecar>, SourceErrorCode> {
    let mut out = Vec::new();
    let listed = budget.names(sidecars)?;
    watch.fire("records");
    for name in listed {
        let Some(stem) = name
            .strip_suffix(b".json")
            .filter(|_| !name.starts_with(b"."))
        else {
            continue;
        };
        if budget.expired() {
            return Err(SourceErrorCode::OverBudget);
        }
        let read = sidecars.read_watched(OsStr::from_bytes(&name), DELIVERY_FILE_CAP);
        let Some(bytes) = budget.file(read.map(|r| r.map(|(b, _)| b)))? else {
            // trace:STORY-4595 | ai:claude
            watch.gone()?;
            continue;
        };
        budget.take(bytes.len())?;
        let stem = std::str::from_utf8(stem).map_err(|_| SourceErrorCode::CorruptMessage)?;
        out.push(
            DeliverySidecar::parse(&bytes, stem).map_err(|_| SourceErrorCode::CorruptMessage)?,
        );
    }
    Ok(out)
}

/// The message ID of a file ending in exactly `.json`: a further name could
/// use up the last lookup of `aida mailbox list`.
// trace:BUG-3032 | ai:claude
fn exact_stem(name: &[u8]) -> Option<&[u8]> {
    name.strip_suffix(b".json")
}

/// The message ID a record file is named after. The ending counts in any
/// case, as a folder that ignores case would find it.
// trace:BUG-3032 | ai:claude
fn record_stem(name: &[u8]) -> Option<&[u8]> {
    let (stem, ending) = name.split_at_checked(name.len().checked_sub(5)?)?;
    ending.eq_ignore_ascii_case(b".json").then_some(stem)
}

/// The listed names in lower case, or `None` when they cannot rule anything
/// out: a folder that ignores case may match a non-ASCII name in other ways.
// trace:BUG-3032 | ai:claude
fn lower_case_names(names: HashSet<String>) -> Option<HashSet<String>> {
    let ascii = names.iter().all(|name| name.is_ascii());
    ascii.then(|| names.iter().map(|n| n.to_ascii_lowercase()).collect())
}

/// Whether message `id` still needs a lookup after the listing.
// trace:BUG-3032 | ai:claude
fn may_be_retained(names: Option<&HashSet<String>>, id: &str) -> bool {
    names.is_none_or(|names| !id.is_ascii() || names.contains(&id.to_ascii_lowercase()))
}

/// The handovers of `sidecar`'s message whose chain reaches one of its
/// original deliveries. A handover naming any other delivery owns nothing.
// trace:STORY-1843 | ai:claude
fn valid_handovers<'a>(
    sidecar: &DeliverySidecar,
    found: Option<&[&'a DeliveryRecord]>,
) -> Vec<&'a DeliveryRecord> {
    let mut known: HashSet<&str> = sidecar
        .deliveries
        .iter()
        .map(|d| d.delivery_id.as_str())
        .collect();
    let mut pending: Vec<&DeliveryRecord> = found.unwrap_or_default().to_vec();
    pending.sort_by(|a, b| a.delivery_id.cmp(&b.delivery_id));
    pending.dedup_by(|a, b| a == b);
    let mut valid = Vec::new();
    // Each pass admits handovers of already-known deliveries, so a chain
    // (old run -> new run -> newer run) resolves in order.
    loop {
        let before = valid.len();
        pending.retain(|h| {
            let reaches = h.handover_of.as_deref().is_some_and(|o| known.contains(o));
            if reaches {
                valid.push(*h);
            }
            !reaches
        });
        if valid.len() == before {
            break;
        }
        for h in &valid[before..] {
            known.insert(h.delivery_id.as_str());
        }
    }
    valid
}

/// The delivery record of `sidecar`'s message that `own` owns: an original
/// delivery, a queued delivery bound to it, or a valid handover.
fn owned_record(
    sidecar: &DeliverySidecar,
    handed: &[&DeliveryRecord],
    own: &RecipientUuid,
    bindings: &HashMap<String, Option<RecipientUuid>>,
) -> Option<DeliveryRecord> {
    sidecar
        .deliveries
        .iter()
        .find(|d| match (&d.recipient_uuid, d.queued_for_role) {
            (Some(r), _) => r == own,
            (None, true) => bindings.get(&d.delivery_id).cloned().flatten().as_ref() == Some(own),
            (None, false) => false,
        })
        .or_else(|| {
            handed
                .iter()
                .copied()
                .find(|h| h.recipient_uuid.as_ref() == Some(own))
        })
        .cloned()
}

/// The recipient a queued delivery is bound to, read no-follow and bounded
/// from the private anchor (or a local-only project's mailbox).
fn read_binding(
    ctx: &MailboxContext,
    delivery_id: &str,
    budget: &mut Budget,
) -> Result<Option<RecipientUuid>, SourceErrorCode> {
    if budget.expired() {
        return Err(SourceErrorCode::OverBudget);
    }
    let (root, components) = match &ctx.repository {
        Some(common) => (common.path(), binding_dir_components(true)),
        None => (ctx.requested_checkout.path(), binding_dir_components(false)),
    };
    let mut dir = PinnedDir::open_root(root)?;
    for component in components {
        match dir.child_dir(component)? {
            Some(child) => dir = child,
            None => return Ok(None),
        }
    }
    let name = binding_file_name(delivery_id);
    match dir.read_file(OsStr::new(&name), DELIVERY_FILE_CAP)? {
        None => Ok(None),
        Some(bytes) => {
            budget.take(bytes.len())?;
            DeliveryBinding::parse(&bytes, delivery_id)
                .map(|b| Some(b.recipient_uuid))
                .map_err(|_| SourceErrorCode::CorruptReceipt)
        }
    }
}

// ── Reconciliation ───────────────────────────────────────────────────────────

/// Retirement requires readable canonical messages and durable UUID ACKs for
/// every local original or handover delivery. Canonical digest copies carry
/// messages only, so retiring unacked sidecars would lose delivery ownership.
/// Use the same bounded, no-follow readers as an inbox snapshot. This runs
/// after fencing and outside Lifecycle/Store; the final admission scan runs
/// under Lifecycle afterwards.
// trace:TASK-3420 | ai:codex
pub(crate) fn retirement_message_state(common: &Path, mailbox: &Path) -> Result<(), String> {
    let check = || -> Result<(), SourceErrorCode> {
        let mut budget = Budget::new(&ReadLimits::explicit_read());
        let Some(local) = read_source(mailbox, &[], &mut budget, false)? else {
            return Ok(());
        };
        let ctx = MailboxContext {
            requested_checkout: CheckoutRoot(mailbox.to_path_buf()),
            repository: Some(VerifiedCommonGit(common.to_path_buf())),
            canonical: CanonicalCoverage::NotConfigured,
        };
        // Any unacked local delivery keeps the source alive, including private
        // relay handles that cannot recover ownership from retained sidecars.
        // Queued deliveries must first have a durable recipient binding.
        // trace:TASK-3420 | ai:codex
        for delivery in local
            .deliveries
            .iter()
            .flat_map(|sidecar| &sidecar.deliveries)
            .chain(&local.handovers)
        {
            if budget.expired() {
                return Err(SourceErrorCode::OverBudget);
            }
            let recipient = match &delivery.recipient_uuid {
                Some(recipient) => recipient.clone(),
                None if delivery.queued_for_role => {
                    read_binding(&ctx, &delivery.delivery_id, &mut budget)?
                        .ok_or(SourceErrorCode::SourceChanged)?
                }
                None => return Err(SourceErrorCode::CorruptReceipt),
            };
            let (ledger, size) = read_ledger_sized(common, &recipient.receipt_key())?
                .ok_or(SourceErrorCode::SourceChanged)?;
            budget.take(size)?;
            if !ledger.receipts.contains_key(&delivery.message_id) {
                return Err(SourceErrorCode::SourceChanged);
            }
        }
        if local.messages.is_empty() {
            return Ok(());
        }
        let worktrees = parse_worktree_porcelain_z(&list_worktrees(common, &mut budget)?)?;
        let stores: Vec<_> = worktrees
            .iter()
            .filter(|w| w.branch.as_deref() == Some(STORE_BRANCH) && !w.bare)
            .collect();
        if stores.len() != 1 || common_git_of(&stores[0].path)? != common {
            return Err(SourceErrorCode::WorktreeMissing);
        }
        let canonical = read_source(&stores[0].path, &["mailbox"], &mut budget, false)?
            .ok_or(SourceErrorCode::WorktreeMissing)?;
        let mut canonical_by_id = HashMap::new();
        for observed in &canonical.messages {
            if canonical_by_id
                .insert(&observed.message.id, observed)
                .is_some()
            {
                return Err(SourceErrorCode::CorruptMessage);
            }
        }
        for observed in &local.messages {
            let preserved = canonical_by_id
                .get(&observed.message.id)
                .ok_or(SourceErrorCode::CorruptMessage)?;
            let mut canonical_message = preserved.message.clone();
            canonical_message.from_session = observed.message.from_session.clone();
            if canonical_message != observed.message {
                return Err(SourceErrorCode::CorruptMessage);
            }
            canonical.mailbox.sync_verified_message(
                OsStr::new(&format!("{}.json", observed.message.id)),
                preserved,
                &mut budget,
            )?;
        }
        // Persist creation of the canonical mailbox directory as well.
        let store = PinnedDir::open_root(&stores[0].path)?;
        File::from(store.fd)
            .sync_all()
            .map_err(|_| SourceErrorCode::Unreadable)?;
        Ok(())
    };
    check().map_err(|code| {
        format!("queued/undelivered mail, delivery acknowledgement or canonical preservation not verified ({code:?}); deliver queued mail, acknowledge all local deliveries and digest messages to the canonical store before retrying")
    })
}

/// Fields that never change across state markers; replicas must agree.
fn audience_tuple(m: &Message) -> (&str, &str, &Recipient, i64, Option<&str>) {
    (
        &m.thread_id,
        &m.from,
        &m.to,
        m.timestamp,
        m.in_reply_to.as_deref(),
    )
}

/// The immutable payload and marker state; equal-rank replicas must agree.
type Payload<'a> = (
    (&'a str, &'a str, &'a Recipient, i64, Option<&'a str>),
    &'a str,
    (bool, bool, bool),
);

fn payload(m: &Message) -> Payload<'_> {
    (
        audience_tuple(m),
        &m.body,
        (m.retracted, m.archived, m.deleted),
    )
}

/// The optional, writer-enriched metadata keys, in [`Recorded`] order.
const METADATA_KEYS: [&str; 7] = [
    "subject",
    "urgent",
    "intent",
    "from_source",
    "from_role",
    "relayed_from",
    // trace:STORY-2745 | ai:claude
    "from_seat",
];

/// Which [`METADATA_KEYS`] a replica's file actually carried (non-null).
/// An older writer omits them and they read back as the default, so only
/// the raw key tells an omitted field from an explicitly written default.
// trace:STORY-1843 | ai:claude
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Recorded([bool; METADATA_KEYS.len()]);

impl Recorded {
    fn of(value: &serde_json::Value) -> Self {
        Self(METADATA_KEYS.map(|key| value.get(key).is_some_and(|v| !v.is_null())))
    }
}

/// Fill one optional, writer-enriched field from another replica. A field
/// the other replica did not record is never a disagreement; two different
/// recorded values — including an explicit default against a non-default —
/// are a contradiction (`false`).
fn fill<T: PartialEq + Clone>(
    into: &mut T,
    into_recorded: &mut bool,
    other: &T,
    other_recorded: bool,
) -> bool {
    if !other_recorded || (*into_recorded && into == other) {
        true
    } else if !*into_recorded {
        *into = other.clone();
        *into_recorded = true;
        true
    } else {
        false
    }
}

/// Merge the optional metadata of `other` into `into` (the superset of what
/// the replicas recorded). Payload fields are compared separately.
fn merge_metadata(
    into: &mut Message,
    into_recorded: &mut Recorded,
    other: &Message,
    other_recorded: Recorded,
) -> bool {
    let [subject, urgent, intent, from_source, from_role, relayed_from, from_seat] =
        &mut into_recorded.0;
    let o = other_recorded.0;
    // Vendor is display metadata. A disagreement must not hide the message.
    // trace:STORY-2767 | ai:claude
    if into.from_vendor.is_none() {
        into.from_vendor.clone_from(&other.from_vendor);
    }
    fill(&mut into.subject, subject, &other.subject, o[0])
        & fill(&mut into.urgent, urgent, &other.urgent, o[1])
        & fill(&mut into.intent, intent, &other.intent, o[2])
        & fill(&mut into.from_source, from_source, &other.from_source, o[3])
        & fill(&mut into.from_role, from_role, &other.from_role, o[4])
        & fill(
            &mut into.relayed_from,
            relayed_from,
            &other.relayed_from,
            o[5],
        )
        & fill(&mut into.from_seat, from_seat, &other.from_seat, o[6])
}

/// Give every replica of a message whose file carried no time one shared
/// timestamp, so the mtime fallback (which differs per replica, and in a git
/// checkout changes on every pull) is never an audience disagreement: the
/// time a stamped replica recorded, the canonical one first, else the
/// earliest fallback. A sync persists that stamp into the canonical copy.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
fn settle_unstamped_timestamps(observed: &mut [Option<ObservedSource>], local_count: usize) {
    let mut settled: HashMap<String, (bool, i64)> = HashMap::new();
    let mut unstamped = false;
    for (index, source) in observed.iter().enumerate() {
        for m in source.iter().flat_map(|s| &s.messages) {
            unstamped |= !m.stamped;
            // Rank: a canonical stamp, then any stamp, then the earliest
            // fallback.
            let candidate = (m.stamped, m.message.timestamp);
            let better = |held: &(bool, i64)| match (candidate.0, held.0) {
                (true, false) => true,
                (true, true) => index >= local_count,
                (false, false) => {
                    timestamp_is_known(candidate.1)
                        && (!timestamp_is_known(held.1) || candidate.1 < held.1)
                }
                (false, true) => false,
            };
            settled
                .entry(m.message.id.clone())
                .and_modify(|held| {
                    if better(held) {
                        *held = candidate;
                    }
                })
                .or_insert(candidate);
        }
    }
    if !unstamped {
        return;
    }
    for source in observed.iter_mut().flatten() {
        for m in source.messages.iter_mut().filter(|m| !m.stamped) {
            if let Some((_, ts)) = settled.get(&m.message.id) {
                m.message.timestamp = *ts;
            }
        }
    }
}

/// IDs of conflicting records, each with the thread IDs its replicas claim
/// (so a query can scope them).
type Conflicts = Vec<(String, BTreeSet<String>)>;

/// Reconcile all observed replicas by immutable ID, then filter to the
/// audience. The highest state rank wins (a delete marker suppresses every
/// replica). Equal-rank replicas must share the immutable payload; optional
/// writer-enriched metadata merges to the superset, starting from the
/// canonical copy. Replicas that disagree on audience, on payload at equal
/// rank, or on a recorded metadata value are a conflict: no replica is
/// chosen. Only IDs visible to the audience are reported.
fn reconcile(
    observed: &[Option<ObservedSource>],
    local_count: usize,
    audience: &PolicySubject<'_>,
    include_own_sent: bool,
    delivered: &HashMap<String, DeliveryGate>,
) -> (Vec<(Message, Vec<Provenance>)>, Conflicts) {
    let owned = |m: &Message| {
        delivered
            .get(&m.id)
            .is_none_or(|gate| matches!(gate, DeliveryGate::Owned(..)))
    };
    let reaches = |m: &Message| {
        permits_session_mail(m, audience.own_session)
            && ((!audience.matching_keys(m).is_empty() && owned(m))
                || (include_own_sent && audience.sent_by_own(m)))
    };
    let mut by_id: BTreeMap<&str, Vec<(usize, &ObservedMessage)>> = BTreeMap::new();
    for (index, source) in observed.iter().enumerate() {
        for m in source.iter().flat_map(|s| &s.messages) {
            by_id
                .entry(m.message.id.as_str())
                .or_default()
                .push((index, m));
        }
    }
    let mut records = Vec::new();
    let mut conflicts = Vec::new();
    for (id, replicas) in by_id {
        let visible = replicas.iter().any(|(_, m)| reaches(&m.message))
            || replicas.iter().any(|(_, m)| {
                // A delete marker hides the message, but its audience is the
                // original one; check visibility on the undeleted shape.
                m.message.deleted
                    && reaches(&Message {
                        deleted: false,
                        ..m.message.clone()
                    })
            });
        if !visible {
            continue;
        }
        let first = audience_tuple(&replicas[0].1.message);
        let audience_conflict = replicas
            .iter()
            .any(|(_, m)| audience_tuple(&m.message) != first);
        let top_rank = replicas
            .iter()
            .map(|(_, m)| message_state_rank(&m.message))
            .max()
            .unwrap_or(0);
        let top: Vec<_> = replicas
            .iter()
            .filter(|(_, m)| message_state_rank(&m.message) == top_rank)
            .collect();
        let winner = top
            .iter()
            .find(|(source, _)| *source >= local_count)
            .unwrap_or(&top[0]);
        let mut message = winner.1.message.clone();
        let mut recorded = winner.1.recorded;
        let payload_conflict = top
            .iter()
            .any(|(_, m)| payload(&m.message) != payload(&message));
        let metadata_conflict = !top.iter().fold(true, |ok, (_, m)| {
            merge_metadata(&mut message, &mut recorded, &m.message, m.recorded) & ok
        });
        if audience_conflict || payload_conflict || metadata_conflict {
            let threads = replicas
                .iter()
                .map(|(_, m)| m.message.thread_id.clone())
                .collect();
            conflicts.push((id.to_string(), threads));
            continue;
        }
        if message.deleted || !reaches(&message) {
            continue;
        }
        let mut stamps = replicas
            .iter()
            .filter_map(|(_, m)| m.message.from_session.as_ref());
        message.from_session = stamps
            .next()
            .filter(|first| stamps.all(|s| s == *first))
            .cloned();
        // A retraction is monotone: a higher-rank replica elsewhere (say the
        // recipient archived its copy in main while the sender retracted in a
        // sibling) must not resurrect the retracted body.
        // trace:STORY-1843 | ai:claude
        if replicas.iter().any(|(_, m)| m.message.retracted) {
            message.retracted = true;
        }
        let provenance = replicas
            .iter()
            .map(|(source, m)| Provenance {
                source: *source,
                fingerprint: m.fingerprint.clone(),
            })
            .collect();
        records.push((message, provenance));
    }
    records.sort_by(|a, b| {
        a.0.timestamp
            .cmp(&b.0.timestamp)
            .then_with(|| a.0.id.cmp(&b.0.id))
    });
    (records, conflicts)
}

// ── Read evidence ────────────────────────────────────────────────────────────

/// One local source's receipt directory and watermark for one key, opened
/// once per snapshot however many records are looked up against it.
struct KeyEvidence {
    receipts: Option<PinnedDir>,
    watermark: Option<i64>,
}

#[derive(Default)]
struct ReceiptCache {
    by_source_key: HashMap<(usize, String), Result<KeyEvidence, SourceErrorCode>>,
}

fn key_evidence(
    mailbox: &PinnedDir,
    key: &str,
    budget: &mut Budget,
) -> Result<KeyEvidence, SourceErrorCode> {
    let receipts = match mailbox.child_dir(".read-receipts")? {
        Some(dir) => dir.child_dir(&sanitize_key(key))?,
        None => None,
    };
    Ok(KeyEvidence {
        receipts,
        watermark: watermark(mailbox, key, budget)?,
    })
}

/// Exact per-ID lookups only (no receipt directory scan). The receipt
/// anchor acknowledges a message only when EVERY key it is addressed to
/// holds its receipt there: one key's ledger alone is a partly published
/// ACK (each key's ledger has its own rename), so the message is shown again
/// and the next ACK plans the missing keys. An explicit receipt in any LOCAL
/// source for a key the message is addressed to is acknowledgement. A LOCAL watermark counts only for IDs physically present
/// in that same source, and only as legacy compatibility evidence.
/// Unreadable receipt evidence, or a deadline reached mid-lookup, marks that
/// source as errored.
#[allow(clippy::too_many_arguments)]
// trace:BUG-b6b1278890774ef993d2ebc327862470-178 | ai:codex
fn read_evidence(
    message: &Message,
    keys: &[String],
    provenance: &[Provenance],
    observed: &[Option<ObservedSource>],
    local_count: usize,
    sources: &mut [SourceReport],
    cache: &mut ReceiptCache,
    anchor: &mut AnchorEvidence,
    budget: &mut Budget,
    unknown: &mut bool,
) -> ReadEvidence {
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut anchored = None;
    let mut every_key = !keys.is_empty();
    for key in &keys {
        match anchor.lookup(key, &message.id, budget) {
            Some(hit) => {
                anchored.get_or_insert((*key, hit));
            }
            None => every_key = false,
        }
    }
    *unknown |= keys.iter().any(|key| anchor.failed_keys.contains(*key));
    if let (true, Some((key, (at, legacy)))) = (every_key, anchored) {
        return ReadEvidence::Acknowledged {
            origin: AckOrigin::Anchor { legacy },
            key: key.to_string(),
            at,
        };
    }
    let holders: BTreeSet<usize> = provenance.iter().map(|p| p.source).collect();
    let mut legacy = None;
    for (index, source) in observed.iter().enumerate().take(local_count) {
        // Missing/prunable worktrees and foreign repositories are not live
        // receipt sources (ruling 97). A message-row failure, however, does
        // not imply that this source's receipts are unreadable.
        // trace:BUG-2449 | ai:codex
        if source.is_none()
            && matches!(
                sources[index].status,
                SourceStatus::Absent
                    | SourceStatus::Error(
                        SourceErrorCode::WorktreeMissing
                            | SourceErrorCode::WorktreePrunable
                            | SourceErrorCode::CommonGitMismatch
                    )
            )
        {
            continue;
        }
        for key in &keys {
            if budget.expired() {
                *unknown = true;
                if source.is_some() {
                    sources[index].status = SourceStatus::Error(SourceErrorCode::OverBudget);
                    sources[index].limit.get_or_insert(ReadLimit::Time);
                }
                return legacy.unwrap_or(ReadEvidence::Unread);
            }
            let evidence = cache
                .by_source_key
                .entry((index, key.to_string()))
                .or_insert_with(|| {
                    if let Some(source) = source {
                        return key_evidence(&source.mailbox, key, budget);
                    }
                    let SourceKind::Local(root) = &sources[index].kind else {
                        unreachable!("only local sources hold compatibility receipts");
                    };
                    let root = PinnedDir::open_root(root)?;
                    let mailbox = match root.child_dir(".aida")? {
                        Some(dir) => dir.child_dir("mailbox")?,
                        None => None,
                    };
                    match mailbox {
                        Some(dir) => key_evidence(&dir, key, budget),
                        None => Ok(KeyEvidence {
                            receipts: None,
                            watermark: None,
                        }),
                    }
                });
            let evidence = match evidence {
                Ok(evidence) => evidence,
                Err(code) => {
                    *unknown = true;
                    if source.is_some() {
                        sources[index].status = SourceStatus::Error(*code);
                        sources[index].limit =
                            (*code == SourceErrorCode::OverBudget).then_some(ReadLimit::Bytes);
                    }
                    continue;
                }
            };
            if let Some(dir) = &evidence.receipts {
                match receipt_at(dir, &message.id, budget) {
                    Ok(Some(at)) => {
                        return ReadEvidence::Acknowledged {
                            origin: AckOrigin::Source(index),
                            key: key.to_string(),
                            at,
                        }
                    }
                    Ok(None) => {}
                    Err(code) => {
                        *unknown = true;
                        if source.is_some() {
                            sources[index].status = SourceStatus::Error(code);
                            sources[index].limit =
                                (code == SourceErrorCode::OverBudget).then_some(ReadLimit::Bytes);
                        }
                    }
                }
            }
            if legacy.is_none()
                && holders.contains(&index)
                && evidence
                    .watermark
                    .is_some_and(|mark| message.timestamp <= mark)
            {
                legacy = Some(ReadEvidence::LegacyWatermark {
                    source: index,
                    key: key.to_string(),
                });
            }
        }
    }
    legacy.unwrap_or(ReadEvidence::Unread)
}

fn parse_millis(bytes: &[u8]) -> Result<i64, SourceErrorCode> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .ok_or(SourceErrorCode::CorruptReceipt)
}

fn receipt_at(
    receipts: &PinnedDir,
    id: &str,
    budget: &mut Budget,
) -> Result<Option<i64>, SourceErrorCode> {
    let name = format!("{id}.txt");
    match receipts.read_file(OsStr::new(&name), SMALL_FILE)? {
        None => Ok(None),
        Some(bytes) => {
            budget.take(bytes.len())?;
            parse_millis(&bytes).map(Some)
        }
    }
}

fn watermark(
    mailbox: &PinnedDir,
    key: &str,
    budget: &mut Budget,
) -> Result<Option<i64>, SourceErrorCode> {
    let Some(dir) = mailbox.child_dir(".read")? else {
        return Ok(None);
    };
    let name = format!("{}.txt", sanitize_key(key));
    match dir.read_file(OsStr::new(&name), SMALL_FILE)? {
        None => Ok(None),
        Some(bytes) => {
            budget.take(bytes.len())?;
            parse_millis(&bytes).map(Some)
        }
    }
}

// ── The receipt anchor ──────────────────────────────────────────────────────

/// Where the receipt ledgers live, below the verified common Git directory:
/// inside the mail-lifecycle anchor, so they share its ownership, mode and
/// no-follow rules and outlive every worktree.
pub const RECEIPT_ANCHOR_PATH: [&str; 3] = ["aida", "mail-lifecycle", "receipts"];
/// Byte cap on one key's ledger.
pub const RECEIPT_LEDGER_CAP: u64 = 4 << 20;
/// Entry cap on one key's ledger. A full ledger refuses new receipts; it is
/// never pruned to make room (signoff 60 #5).
pub const RECEIPT_LEDGER_MAX_ENTRIES: usize = 32_768;
/// Ledger schema version.
pub const RECEIPT_LEDGER_SCHEMA: u32 = 1;

/// One recipient key's explicit per-ID receipts: message ID to the epoch
/// millis of the ACK that recorded it. Written only by the post-flush ACK
/// (`mailbox_lifecycle::ack`), under Lifecycle then Receipt.
// trace:STORY-1843 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReceiptLedger {
    pub schema: u32,
    pub key: String,
    pub receipts: BTreeMap<String, i64>,
    /// IDs in `receipts` whose ACK resolved a legacy watermark: acknowledged,
    /// but their real read time is unknown.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub legacy: BTreeSet<String>,
}

impl ReceiptLedger {
    /// Parse and validate a ledger read for `key`: the schema, the key it
    /// names, the entry cap and every ID's shape.
    pub fn parse(bytes: &[u8], key: &str) -> Result<Self, SourceErrorCode> {
        let ledger: Self =
            serde_json::from_slice(bytes).map_err(|_| SourceErrorCode::CorruptReceipt)?;
        if ledger.schema != RECEIPT_LEDGER_SCHEMA
            || ledger.key != key
            || ledger.receipts.len() > RECEIPT_LEDGER_MAX_ENTRIES
            || !ledger.receipts.keys().all(|id| safe_id(id))
            || !ledger
                .legacy
                .iter()
                .all(|id| ledger.receipts.contains_key(id))
        {
            return Err(SourceErrorCode::CorruptReceipt);
        }
        Ok(ledger)
    }
}

/// The ledger file name for `key`: a digest, so no identity spelling can
/// collide with another or escape the directory.
pub fn receipt_ledger_name(key: &str) -> String {
    format!("{}.json", fingerprint(key.as_bytes()))
}

/// Read `key`'s ledger under `common`, no-follow and bounded. `Ok(None)`
/// when no ledger (or no anchor) exists yet.
// trace:STORY-1843 | ai:claude
pub fn read_receipt_ledger(
    common: &Path,
    key: &str,
) -> Result<Option<ReceiptLedger>, SourceErrorCode> {
    Ok(read_ledger_sized(common, key)?.map(|(ledger, _)| ledger))
}

/// [`read_receipt_ledger`] plus the ledger's size in bytes.
fn read_ledger_sized(
    common: &Path,
    key: &str,
) -> Result<Option<(ReceiptLedger, usize)>, SourceErrorCode> {
    let mut dir = PinnedDir::open_root(common)?;
    for component in RECEIPT_ANCHOR_PATH {
        match dir.child_dir(component)? {
            Some(child) => dir = child,
            None => return Ok(None),
        }
    }
    let name = receipt_ledger_name(key);
    match dir.read_file(OsStr::new(&name), RECEIPT_LEDGER_CAP)? {
        None => Ok(None),
        Some(bytes) => ReceiptLedger::parse(&bytes, key).map(|l| Some((l, bytes.len()))),
    }
}

/// The receipt anchor as one snapshot sees it: each key's ledger read once.
struct AnchorEvidence {
    common: Option<PathBuf>,
    reserve_left: u64,
    ledgers: HashMap<String, Option<ReceiptLedger>>,
    failed_keys: HashSet<String>,
    error: Option<SourceErrorCode>,
    limit: Option<ReadLimit>,
}

impl AnchorEvidence {
    fn new(common: Option<&Path>, reserve_left: u64) -> Self {
        Self {
            common: common.map(Path::to_path_buf),
            reserve_left,
            ledgers: HashMap::new(),
            failed_keys: HashSet::new(),
            error: None,
            limit: None,
        }
    }

    /// `key`'s anchored receipt for `id` and whether it resolved a legacy
    /// watermark. A ledger that cannot be read records the error (the
    /// snapshot is then partial) and answers `None`.
    fn lookup(&mut self, key: &str, id: &str, budget: &mut Budget) -> Option<(i64, bool)> {
        let common = self.common.as_deref()?;
        if !self.ledgers.contains_key(key) {
            budget.limit = None;
            let read = if budget.expired() {
                Err(SourceErrorCode::OverBudget)
            } else {
                let ledger = budget.file(read_ledger_sized(common, key));
                ledger.and_then(|read| {
                    // trace:BUG-2892 | ai:codex
                    let len = read.as_ref().map_or(0, |(_, len)| *len);
                    let reserved = self.reserve_left.min(len as u64);
                    budget.take(len - reserved as usize)?;
                    self.reserve_left -= reserved;
                    Ok(read.map(|(ledger, _)| ledger))
                })
            };
            let limit = budget.limit.take();
            let ledger = read.unwrap_or_else(|code| {
                self.failed_keys.insert(key.to_string());
                if self.error.is_none() {
                    self.limit = limit;
                }
                self.error.get_or_insert(code);
                None
            });
            self.ledgers.insert(key.to_string(), ledger);
        }
        let ledger = self.ledgers.get(key)?.as_ref()?;
        let at = *ledger.receipts.get(id)?;
        Some((at, ledger.legacy.contains(id)))
    }
}

/// Re-read one replica for an ACK commit: the fingerprint of message `id`'s
/// file under `root/<components…>` and the identity of the directory that
/// holds it. `Ok(None)` when the file (or the directory) is gone. Read-only,
/// no-follow and bounded, like every snapshot read.
// trace:STORY-1843 | ai:claude
pub fn replica_fingerprint(
    root: &Path,
    components: &[&str],
    id: &str,
) -> Result<Option<(String, u64, u64)>, SourceErrorCode> {
    if !safe_id(id) {
        return Err(SourceErrorCode::CorruptMessage);
    }
    let mut dir = PinnedDir::open_root(root)?;
    for component in components {
        match dir.child_dir(component)? {
            Some(child) => dir = child,
            None => return Ok(None),
        }
    }
    let meta = dir.metadata()?;
    let name = format!("{id}.json");
    Ok(dir
        .read_file(OsStr::new(&name), MAX_MESSAGE_BYTES)?
        .map(|bytes| (fingerprint(&bytes), meta.dev(), meta.ino())))
}

#[cfg(test)]
#[path = "mailbox_logical_tests.rs"]
mod tests;

// trace:STORY-1843 | ai:claude
#[cfg(test)]
#[path = "mailbox_relay_handover_tests.rs"]
mod relay_handover_tests;
