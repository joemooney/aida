//! STORY-1698: the fire-fighting mandate — a human-minted, time-boxed grant
//! that lets the advisor seat ship held PRs carrying an attested, independent
//! approval while the operator is away.
//!
//! Records live ONLY in the user's AIDA home (`~/.aida/mandates/<uuid>.json`,
//! mode 0600), written after [`crate::seat_authority::require_direct_human`].
//! The git store is never consulted for authority. `.aida/events.jsonl`
//! carries the audit copy (`MandateChanged`).
//!
//! Every load re-validates each record (the [`max_ttl`] cap, no future issue time, the
//! advisor seat and known scope, the operator as principal, a 0600
//! regular file owned by this uid, never a symlink); an invalid record is
//! ignored with a warning and never shadows a valid one. Revocation is
//! monotonic: `aida mandate stop` writes a `<id>.stopped` tombstone that is
//! never removed, and any revocation evidence wins.
//!
//! Trust boundary (the same as session grants): start and stop require a
//! human at an interactive terminal. A same-uid process that forges files in
//! the AIDA home is outside the threat model; the mandate is a liveness
//! mechanism, not a defense against a malicious same-uid agent. Accepted
//! risk: a process that wraps itself in a pseudo-terminal passes the
//! terminal check, exactly as it does for `aida role enter`.
//!
//! Expiry is never cached: every ship decision re-reads the records and
//! compares them against the clock at that instant.
// trace:STORY-1698 | ai:claude
// mandate-gate

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MANDATE_DIR: &str = "mandates";
const EXCLUSION_LEDGER: &str = "exclusions.jsonl";
/// The only scope a mandate can carry today.
pub(crate) const SCOPE_SHIP_HELD: &str = "ship-held";
/// The only seat a mandate covers.
pub(crate) const MANDATE_SEAT: &str = "advisor";
pub(crate) const DEFAULT_TTL: Duration = Duration::hours(8);
/// The default lifetime cap; [`max_ttl`] is the effective one.
pub(crate) const MAX_TTL: Duration = Duration::hours(24);

/// The effective mandate lifetime cap: `[mandate] max_ttl_hours` in the
/// global `~/.aida/config.toml` (default [`MAX_TTL`]), through the seat
/// grant's loader: a project value may only lower it, and it never exceeds
/// the one 168h hard ceiling. Read from disk on every call, never cached.
// trace:STORY-2828 | ai:claude
pub(crate) fn max_ttl() -> super::seat_authority::HourCap {
    // A test pins the cap on its own thread: the process environment is
    // shared with every mandate test running beside it.
    #[cfg(test)]
    if let Some(cap) = TEST_MAX_TTL.with(|c| c.get()) {
        return cap;
    }
    super::seat_authority::resolve_hour_cap_here(
        super::seat_authority::MANDATE_MAX_TTL_KEY,
        MAX_TTL.num_hours() as u32,
    )
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_MAX_TTL: std::cell::Cell<Option<super::seat_authority::HourCap>> =
        const { std::cell::Cell::new(None) };
}

/// `24h (<where the cap was read from, and the key that changes it>)`.
// trace:STORY-2828 | ai:claude
fn cap_text(cap: &super::seat_authority::HourCap) -> String {
    format!(
        "{}h ({})",
        cap.hours,
        cap.origin(super::seat_authority::MANDATE_MAX_TTL_KEY)
    )
}
/// Clock skew tolerated on a record's `issued_at`.
pub(crate) const ISSUE_SKEW: Duration = Duration::minutes(5);
/// The tag that keeps a spec human-only whatever the mandate says.
pub(crate) const OPERATOR_ONLY_TAG: &str = "operator-only";
/// STORY-1700: the `kind` of a drive mandate (ADR-77).
pub(crate) const KIND_DRIVE: &str = "drive";

/// STORY-1700: what a mandate covers beyond its on-disk `scope`. A closed
/// set with no catch-all arm, so an unknown scope string fails
/// deserialization and [`load_valid`] ignores that record (fail closed).
/// STORY-1706: `relay-restart` lets the drive tick restart a crashed relay
/// from its human launch record. A drive record minted before it does not
/// cover it; the operator re-mints.
// trace:STORY-1700 | ai:claude
// trace:STORY-1706 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Scope {
    ShipHeld,
    SketchSignoff,
    Dispatch,
    RelayRestart,
    // trace:TASK-3119 | ai:codex
    RelayParentRenewal,
    /// Change `[review] blocking_tiers` (what counts as a blocking defect).
    /// Explicit only: a drive mandate never implies it.
    // trace:STORY-2913 | ai:claude
    ReviewPolicy,
}

impl Scope {
    pub(crate) const ALL: [Scope; 6] = [
        Scope::ShipHeld,
        Scope::SketchSignoff,
        Scope::Dispatch,
        Scope::RelayRestart,
        Scope::RelayParentRenewal,
        Scope::ReviewPolicy,
    ];

    /// Scopes a drive mandate does not imply: each must be named.
    // trace:STORY-2913 | ai:claude
    pub(crate) fn explicit_only(self) -> bool {
        matches!(self, Scope::RelayParentRenewal | Scope::ReviewPolicy)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ShipHeld => SCOPE_SHIP_HELD,
            Self::SketchSignoff => "sketch-signoff",
            Self::Dispatch => "dispatch",
            Self::RelayRestart => "relay-restart",
            Self::RelayParentRenewal => "relay-parent-renewal",
            Self::ReviewPolicy => "review-policy",
        }
    }

    // trace:STORY-1917 | ai:agy
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        for scope in Self::ALL {
            if scope.as_str() == s {
                return Ok(scope);
            }
        }
        bail!(
            "unknown mandate scope `{s}` (expected one of: {})",
            Self::ALL
                .iter()
                .map(|sc| sc.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// One mandate record.
// trace:STORY-1698 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mandate {
    pub id: String,
    /// The human who minted it at a terminal.
    pub principal: String,
    /// Always [`MANDATE_SEAT`].
    pub seat: String,
    /// Always [`SCOPE_SHIP_HELD`].
    pub scope: String,
    /// Lifts the sensitive spec classes (never operator-only or decide).
    #[serde(default)]
    pub include_supervised: bool,
    /// Human opt-in to ship protected-path PRs. A renewal keeps it unless
    /// the human changes it there (STORY-2771).
    // trace:STORY-2733 | ai:codex
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_gate_paths: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_by: Option<String>,
    /// STORY-1700: scopes beyond `scope`. `scope` stays `ship-held` on disk,
    /// so a STORY-1698 reader still loads a drive record as ship-held.
    // trace:STORY-1700 | ai:claude
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub scopes: BTreeSet<Scope>,
    /// STORY-1700: `Some("drive")` for a drive mandate; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Every in-place renewal (`aida mandate renew`), oldest first: the
    /// lineage of the record's expiry. The id and scopes never change,
    /// so grants that name this mandate's id stay valid across a renewal.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renewals: Vec<Renewal>,
    /// Set when `aida mandate renew` re-minted this record from an expired
    /// one: which mandate, and what the renewal changed.
    // trace:STORY-2771 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revived: Option<Revival>,
    /// Explicit human authorization; legacy and drive mandates never infer it.
    // trace:TASK-3119 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_parent: Option<super::relay_parent::Authorization>,
}

/// Where a revived mandate came from. The receipt is kept apart from
/// `renewals` because that lineage only holds in-place extensions.
// trace:STORY-2771 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Revival {
    /// The expired mandate's id.
    pub from_id: String,
    /// Who revived it and when, the old expiry, the first expiry of this
    /// record, and what the overrides changed.
    pub receipt: Renewal,
}

/// One in-place renewal of a mandate: who extended it, when, and the expiry
/// before and after.
// trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Renewal {
    pub renewed_at: DateTime<Utc>,
    pub renewed_by: String,
    pub previous_expires_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// What the renewal changed besides the expiry, one `name: before ->
    /// after` line each; empty for a plain extension.
    // trace:STORY-2771 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
}

/// What `aida mandate renew` changes besides the expiry. Every field left at
/// its default keeps the renewed mandate's value.
// trace:STORY-2771 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RenewOverrides {
    /// Make it a drive mandate.
    pub drive: bool,
    /// Scopes to add; a renewal never removes one.
    pub add_scopes: BTreeSet<Scope>,
    pub relay_seats: Vec<String>,
    pub include_supervised: Option<bool>,
    pub include_gate_paths: Option<bool>,
    pub reason: Option<String>,
}

impl RenewOverrides {
    /// Apply to `m`, returning one `name: before -> after` line per value
    /// that changed.
    fn apply(&self, m: &mut Mandate) -> Vec<String> {
        let on_off = |on: bool| if on { "on" } else { "off" };
        let scope_list = |m: &Mandate| {
            m.effective_scopes()
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut changes = Vec::new();
        let scopes_before = scope_list(m);
        let newly_drive = self.drive && !m.is_drive();
        if newly_drive {
            m.kind = Some(KIND_DRIVE.to_string());
            changes.push("drive: off -> on".to_string());
        }
        // A plain renewal leaves the stored set alone (an old drive record
        // must not quietly gain a scope added since). A changed set is
        // stored as `mint` stores it: a drive record without the implied
        // ship-held, a ship-held-only one empty.
        if newly_drive || !self.add_scopes.is_empty() {
            let mut scopes = if newly_drive {
                Scope::ALL
                    .into_iter()
                    .filter(|s| !s.explicit_only())
                    .collect()
            } else {
                m.effective_scopes()
            };
            scopes.extend(m.effective_scopes());
            scopes.extend(self.add_scopes.iter().copied());
            if m.is_drive() {
                scopes.remove(&Scope::ShipHeld);
            } else if scopes == BTreeSet::from([Scope::ShipHeld]) {
                scopes.clear();
            }
            m.scopes = scopes;
        }
        let scopes_after = scope_list(m);
        if scopes_after != scopes_before {
            changes.push(format!("scopes: {scopes_before} -> {scopes_after}"));
        }
        if let Some(include) = self
            .include_supervised
            .filter(|v| *v != m.include_supervised)
        {
            changes.push(format!(
                "include-supervised: {} -> {}",
                on_off(m.include_supervised),
                on_off(include)
            ));
            m.include_supervised = include;
        }
        if let Some(include) = self
            .include_gate_paths
            .filter(|v| *v != m.include_gate_paths)
        {
            changes.push(format!(
                "include-gate-paths: {} -> {}",
                on_off(m.include_gate_paths),
                on_off(include)
            ));
            m.include_gate_paths = include;
        }
        if let Some(reason) = self
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty() && Some(*r) != m.reason.as_deref())
        {
            changes.push(format!(
                "reason: {} -> {reason}",
                m.reason.as_deref().unwrap_or("(none)")
            ));
            m.reason = Some(reason.to_string());
        }
        changes
    }
}

impl Mandate {
    /// When the current lifetime began: the latest renewal, else issuance.
    /// The 24h cap applies from here.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
    pub(crate) fn lifetime_start(&self) -> DateTime<Utc> {
        self.renewals
            .last()
            .map_or(self.issued_at, |r| r.renewed_at)
    }

    /// The duration the mandate was originally started with — the default
    /// for `aida mandate renew`.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
    pub(crate) fn original_ttl(&self) -> Duration {
        self.renewals
            .first()
            .map_or(self.expires_at, |r| r.previous_expires_at)
            - self.issued_at
    }

    pub(crate) fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.revoked_at.is_none() && now < self.expires_at
    }

    /// STORY-1700: a drive mandate (ADR-77)?
    // trace:STORY-1700 | ai:claude
    pub(crate) fn is_drive(&self) -> bool {
        self.kind.as_deref() == Some(KIND_DRIVE)
    }

    /// STORY-1700 / STORY-1917: `ShipHeld` is implied only for a legacy/default
    /// mandate with no explicit `scopes` (or a `--drive` mandate); an explicit
    /// `scopes` set on a non-drive mandate is returned verbatim.
    // trace:STORY-1700 | ai:claude
    // trace:STORY-1917 | ai:agy
    pub(crate) fn effective_scopes(&self) -> BTreeSet<Scope> {
        if self.scopes.is_empty() {
            return BTreeSet::from([Scope::ShipHeld]);
        }
        let mut out = self.scopes.clone();
        if self.is_drive() {
            out.insert(Scope::ShipHeld);
        }
        out
    }

    pub(crate) fn covers(&self, scope: Scope) -> bool {
        self.effective_scopes().contains(&scope)
    }
}

/// The mandate situation at one instant.
// trace:STORY-1698 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MandateState {
    /// No valid mandate record exists.
    None,
    Active(Mandate),
    /// The newest mandate ran out.
    Expired(Mandate),
    /// The newest mandate was stopped.
    Stopped(Mandate),
}

/// `~/.aida/mandates`, through the hermetic-aware home lookup.
// trace:STORY-1698 | ai:claude
pub(crate) fn mandate_dir() -> Result<PathBuf> {
    let home = crate::gate::kernel_deps::aida_home_dir()
        .context("cannot locate the user's home directory")?;
    Ok(home.join(".aida").join(MANDATE_DIR))
}

/// Is `path` a regular file (never a symlink), mode 0600, owned by this uid?
/// `Err` says why not.
// trace:STORY-1698 | ai:claude
fn private_file_check(path: &Path) -> std::result::Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                "is a symlink".to_owned()
            } else {
                format!("unreadable: {e}")
            }
        })?;
    opened_private_file_check(&file)
}

/// Write `body` to `path` as a 0600 file, atomically (temp + rename).
// trace:STORY-1698 | ai:claude
pub(crate) fn write_private(path: &Path, body: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("mandate path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("mandate"),
        Uuid::new_v4()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(body)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The `<id>.stopped` tombstone path.
fn tombstone_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.stopped"))
}

/// Revocation evidence for `id`: the tombstone's recorded time and author,
/// or (when present but unreadable) the moment of the read. Any tombstone at
/// all — whatever its mode or content — revokes.
// trace:STORY-1698 | ai:claude
fn tombstone(dir: &Path, id: &str) -> Option<(DateTime<Utc>, Option<String>)> {
    let path = tombstone_path(dir, id);
    std::fs::symlink_metadata(&path).ok()?;
    let parsed = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let at = parsed
        .as_ref()
        .and_then(|v| v.get("stopped_at")?.as_str()?.parse().ok())
        .unwrap_or_else(Utc::now);
    let by = parsed
        .as_ref()
        .and_then(|v| v.get("stopped_by")?.as_str().map(str::to_string));
    Some((at, by))
}

/// Why a parsed record is not a valid mandate for `principal` at `now`.
// trace:STORY-1698 | ai:claude
fn record_problem(
    m: &Mandate,
    stem: &str,
    principal: &str,
    now: DateTime<Utc>,
    cap: &super::seat_authority::HourCap,
) -> Option<String> {
    if m.id != stem {
        return Some("its id does not match its file name".into());
    }
    if m.seat != MANDATE_SEAT {
        return Some(format!("seat `{}` is not the advisor seat", m.seat));
    }
    if m.scope != SCOPE_SHIP_HELD {
        return Some(format!("unknown scope `{}`", m.scope));
    }
    // trace:STORY-1700 | ai:claude
    if let Some(kind) = m.kind.as_deref().filter(|k| *k != KIND_DRIVE) {
        return Some(format!("unknown kind `{kind}`"));
    }
    if m.principal.trim() != principal.trim() || principal.trim().is_empty() {
        return Some(format!(
            "principal `{}` is not the current user",
            m.principal
        ));
    }
    // A renewed record's cap runs from its latest renewal; its lineage must
    // be a chain in time order that ends at the record's expiry.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
    let ttl = m.expires_at - m.lifetime_start();
    // trace:STORY-2828 | ai:claude
    if ttl <= Duration::zero() || ttl > cap.duration() {
        return Some(format!("its lifetime exceeds the {}h cap", cap.hours));
    }
    if m.issued_at > now + ISSUE_SKEW || m.lifetime_start() > now + ISSUE_SKEW {
        return Some("it claims to be issued in the future".into());
    }
    if let Some(why) = renewal_problem(m, cap) {
        return Some(why);
    }
    None
}

/// Why a record's renewal lineage is not coherent: every renewal follows the
/// previous one in time, extends from the expiry the previous one set, and
/// the last one sets the record's expiry.
// trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
fn renewal_problem(m: &Mandate, cap: &super::seat_authority::HourCap) -> Option<String> {
    // trace:STORY-2828 | ai:claude
    let max = cap.duration();
    if m.original_ttl() <= Duration::zero() || m.original_ttl() > max {
        return Some(format!(
            "its original lifetime exceeds the {}h cap",
            cap.hours
        ));
    }
    let mut since = m.issued_at;
    let mut expiry = m.issued_at + m.original_ttl();
    // A revival mints the record: its receipt is dated at issuance, names an
    // expiry already past, and sets the record's first expiry.
    // trace:STORY-2771 | ai:claude
    if let Some(revival) = &m.revived {
        let r = &revival.receipt;
        if r.renewed_at != m.issued_at
            || r.previous_expires_at > r.renewed_at
            || r.expires_at != expiry
        {
            return Some("its revival receipt does not match its issuance".into());
        }
    }
    for r in &m.renewals {
        if r.renewed_at < since || r.previous_expires_at != expiry {
            return Some("its renewal lineage is out of order".into());
        }
        // In-place renewal requires an ACTIVE mandate. Revival uses a fresh
        // ID with empty lineage, so a late entry here cannot be genuine.
        if r.renewed_at >= r.previous_expires_at {
            return Some("its renewal lineage renews an already-expired mandate".into());
        }
        let ttl = r.expires_at - r.renewed_at;
        if ttl <= Duration::zero() || ttl > max {
            return Some(format!("a renewal exceeds the {}h cap", cap.hours));
        }
        since = r.renewed_at;
        expiry = r.expires_at;
    }
    (expiry != m.expires_at).then(|| "its expiry does not match its renewal lineage".into())
}

/// Every mandate record in `dir`, validated: `(valid, warnings)`. Valid
/// records carry any tombstone's revocation; invalid ones are only named in
/// a warning, so they never shadow a valid mandate.
// trace:STORY-1698 | ai:claude
pub(crate) fn load_valid(
    dir: &Path,
    principal: &str,
    now: DateTime<Utc>,
) -> (Vec<Mandate>, Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut valid = Vec::new();
    let mut warnings = Vec::new();
    // One read of the cap per load. trace:STORY-2828 | ai:claude
    let cap = max_ttl();
    for entry in entries.flatten() {
        let path = entry.path();
        let (Some(stem), Some(ext)) = (
            path.file_stem().and_then(|s| s.to_str()),
            path.extension().and_then(|s| s.to_str()),
        ) else {
            continue;
        };
        if ext != "json" || Uuid::parse_str(stem).is_err() {
            continue;
        }
        let name = path.display();
        if let Err(why) = private_file_check(&path) {
            warnings.push(format!("ignoring mandate record {name}: it {why}"));
            continue;
        }
        let mut m: Mandate = match std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("ignoring mandate record {name}: unreadable ({e})"));
                continue;
            }
        };
        if let Some(why) = record_problem(&m, stem, principal, now, &cap) {
            warnings.push(format!("ignoring mandate record {name}: {why}"));
            continue;
        }
        if let Some((at, by)) = tombstone(dir, &m.id) {
            if m.revoked_at.is_none() {
                m.revoked_at = Some(at);
                m.revoked_by = by;
            }
        }
        valid.push(m);
    }
    valid.sort_by_key(|m| m.issued_at);
    (valid, warnings)
}

/// The state at `now`: the newest active mandate if any, else what became
/// of the newest one.
// trace:STORY-1698 | ai:claude
pub(crate) fn state_at(mandates: &[Mandate], now: DateTime<Utc>) -> MandateState {
    if let Some(active) = mandates
        .iter()
        .filter(|m| m.is_active_at(now))
        .max_by_key(|m| m.issued_at)
    {
        return MandateState::Active(active.clone());
    }
    match mandates.iter().max_by_key(|m| m.issued_at) {
        None => MandateState::None,
        Some(m) if m.revoked_at.is_some() => MandateState::Stopped(m.clone()),
        Some(m) => MandateState::Expired(m.clone()),
    }
}

// trace:BUG-2524 | ai:codex
pub(crate) use super::kernel_deps::operator_principal;
#[cfg(test)]
use super::kernel_deps::operator_principal_from;

/// The state read from disk now — never cached. `warn` prints the records
/// it ignored to stderr.
// trace:STORY-1698 | ai:claude
pub(crate) fn current_state_reporting(warn: bool) -> MandateState {
    let Ok(dir) = mandate_dir() else {
        return MandateState::None;
    };
    let now = Utc::now();
    let (valid, warnings) = load_valid(&dir, &operator_principal(), now);
    if warn {
        for w in &warnings {
            eprintln!("  warning: {w}");
        }
    }
    state_at(&valid, now)
}

/// [`current_state_reporting`] without warnings (the statusline).
pub(crate) fn current_state() -> MandateState {
    current_state_reporting(false)
}

/// STORY-1700 (R3): is mandate `id` still the newest active mandate at
/// `now`? Re-reads `dir` (stop tombstones included); nothing is cached. The
/// drive tick calls this immediately before every side effect.
// trace:STORY-1700 | ai:claude
pub(crate) fn recheck(
    dir: &Path,
    id: &str,
    principal: &str,
    now: DateTime<Utc>,
) -> std::result::Result<Mandate, MandateRefusal> {
    let (valid, _) = load_valid(dir, principal, now);
    if let MandateState::Active(m) = state_at(&valid, now) {
        if m.id == id {
            return Ok(m);
        }
    }
    match valid.iter().find(|m| m.id == id) {
        Some(m) if m.revoked_at.is_none() && now >= m.expires_at => {
            Err(MandateRefusal::Expired { id: id.into() })
        }
        // Stopped, superseded, or its record vanished: no longer this mandate.
        _ => Err(MandateRefusal::Stopped { id: id.into() }),
    }
}

/// Parse `--ttl`: `<n>h` or `<n>m`, more than zero and at most [`max_ttl`].
// trace:STORY-1698 | ai:claude
pub(crate) fn parse_ttl(raw: &str) -> Result<Duration> {
    parse_duration_flag(raw, "--ttl", |cap| {
        format!(
            "--ttl may be at most {}; extend an active mandate with `aida mandate renew`",
            cap_text(cap)
        )
    })
}

/// Parse `aida mandate renew --for`: the same grammar and [`max_ttl`] cap as
/// `--ttl`, with errors that name `--for` and no "use renew" hint.
// trace:STORY-B6B1278890774EF993D2EBC327862470-166.ac139435 | ai:claude
pub(crate) fn parse_renew_for(raw: &str) -> Result<Duration> {
    parse_duration_flag(raw, "--for", |cap| {
        format!(
            "--for may be at most {}; a renewal runs at most {}h from now",
            cap_text(cap),
            cap.hours
        )
    })
}

fn parse_duration_flag(
    raw: &str,
    flag: &str,
    too_long: impl Fn(&super::seat_authority::HourCap) -> String,
) -> Result<Duration> {
    let raw = raw.trim().to_ascii_lowercase();
    let (digits, unit) = raw.split_at(raw.len().saturating_sub(1));
    let n: i64 = digits
        .parse()
        .with_context(|| format!("invalid {flag} `{raw}`: use hours or minutes, e.g. 8h or 90m"))?;
    let ttl = match unit {
        "h" => Duration::hours(n),
        "m" => Duration::minutes(n),
        _ => bail!("invalid {flag} `{raw}`: use hours or minutes, e.g. 8h or 90m"),
    };
    if ttl <= Duration::zero() {
        bail!("{flag} must be more than zero");
    }
    // trace:STORY-2828 | ai:claude
    let cap = max_ttl();
    if ttl > cap.duration() {
        bail!("{}", too_long(&cap));
    }
    Ok(ttl)
}

/// STORY-1700: `--include-supervised` is ON by default for `--drive`.
// trace:STORY-1700 | ai:claude
pub(crate) fn drive_includes_supervised(drive: bool, include: bool, exclude: bool) -> bool {
    if drive {
        !exclude
    } else {
        include
    }
}

/// `aida mandate start`: mint a mandate with the terminal floor
/// ([`require_mandate_human`]) bound here, in the gate, so no caller can
/// choose a different human check. `include_supervised` / `exclude_supervised`
/// are the raw CLI flags; [`drive_includes_supervised`] decides the default.
// trace:STORY-1889 | ai:claude
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_as_human(
    dir: &Path,
    principal: &str,
    ttl: Duration,
    reason: Option<String>,
    drive: bool,
    include_supervised: bool,
    exclude_supervised: bool,
    include_gate_paths: bool,
    requested_scopes: BTreeSet<Scope>,
    now: DateTime<Utc>,
) -> Result<Mandate> {
    start_as_human_for_relay(
        dir,
        principal,
        ttl,
        reason,
        drive,
        include_supervised,
        exclude_supervised,
        include_gate_paths,
        requested_scopes,
        &[],
        now,
    )
}

pub(crate) fn start_as_human_for_relay(
    dir: &Path,
    principal: &str,
    ttl: Duration,
    reason: Option<String>,
    drive: bool,
    include_supervised: bool,
    exclude_supervised: bool,
    include_gate_paths: bool,
    requested_scopes: BTreeSet<Scope>,
    relay_seats: &[String],
    now: DateTime<Utc>,
) -> Result<Mandate> {
    mint(
        dir,
        &require_mandate_human,
        principal,
        ttl,
        reason,
        drive_includes_supervised(drive, include_supervised, exclude_supervised),
        include_gate_paths,
        drive,
        requested_scopes,
        relay_seats,
        now,
    )
}

/// `aida mandate stop`, with the terminal floor bound here (see
/// [`start_as_human_for_relay`]).
// trace:STORY-1889 | ai:claude
pub(crate) fn stop_as_human(dir: &Path, by: &str, now: DateTime<Utc>) -> Result<Vec<Mandate>> {
    tombstone_all(dir, &require_mandate_human, by, now)
}

/// `aida mandate renew`, with the terminal floor bound here (see
/// [`start_as_human_for_relay`]). `ttl` defaults to the mandate's original
/// duration.
// trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
pub(crate) fn renew_as_human(
    dir: &Path,
    by: &str,
    ttl: Option<Duration>,
    overrides: &RenewOverrides,
    now: DateTime<Utc>,
) -> Result<(Mandate, Renewal, Option<String>)> {
    extend(dir, &require_mandate_human, by, ttl, overrides, now)
}

/// Test seam: [`renew_as_human`] with an injected `human` floor and
/// overrides.
// trace:STORY-2771 | ai:claude
#[cfg(test)]
pub(crate) fn renew_with(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    by: &str,
    ttl: Option<Duration>,
    overrides: &RenewOverrides,
    now: DateTime<Utc>,
) -> Result<(Mandate, Renewal, Option<String>)> {
    extend(dir, human, by, ttl, overrides, now)
}

/// Test seam: [`renew_as_human`] with an injected `human` floor.
// trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
#[cfg(test)]
pub(crate) fn renew(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    by: &str,
    ttl: Option<Duration>,
    now: DateTime<Utc>,
) -> Result<(Mandate, Renewal)> {
    extend(dir, human, by, ttl, &RenewOverrides::default(), now).map(|(m, r, _)| (m, r))
}

/// Test seam: [`renew`] that also returns the id a revival replaced.
// trace:STORY-2346 | ai:claude
#[cfg(test)]
pub(crate) fn renew_reporting_revival(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    by: &str,
    ttl: Option<Duration>,
    now: DateTime<Utc>,
) -> Result<(Mandate, Renewal, Option<String>)> {
    extend(dir, human, by, ttl, &RenewOverrides::default(), now)
}

/// Renew the principal's mandate. The principal is kept, and so are the
/// scopes, supervised flag, protected-path opt-in and reason unless
/// `overrides` names them (STORY-2771); each change is recorded on the
/// [`Renewal`]. The expiry becomes `now + ttl` (default: the original
/// duration, at most [`max_ttl`]).
///
/// - An active mandate is extended in place: same id and issuance, and a
///   [`Renewal`] is appended to its lineage. The third value is `None`.
/// - With none active, the latest expired one is re-minted under a fresh id,
///   `issued_at = now` and an empty lineage (expired grants and the old
///   record are left alone); the returned [`Renewal`] is the receipt stored
///   as the record's [`Revival`], and the third value is the old mandate's
///   id.
///
/// Same floor as [`mint`]. A stop racing this write still wins: its tombstone
/// is never removed and revokes whatever the record says. Private: production
/// binds `human` in [`renew_as_human`].
// trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
fn extend(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    by: &str,
    ttl: Option<Duration>,
    overrides: &RenewOverrides,
    now: DateTime<Utc>,
) -> Result<(Mandate, Renewal, Option<String>)> {
    if let Err(err) = human() {
        bail!("a mandate can only be renewed by a human at an interactive terminal ({err})");
    }
    let _authority_lock = super::relay_parent::authority_lock(dir)?;
    let by = by.trim();
    if by.is_empty() {
        bail!("cannot renew a mandate: the human user identity is unknown");
    }
    // trace:STORY-2346 | ai:codex
    let (mut m, revive) = match state_at(&load_valid(dir, by, now).0, now) {
        MandateState::Active(m) => (m, false),
        MandateState::Expired(m) => (m, true),
        MandateState::None | MandateState::Stopped(_) => {
            bail!("no renewable mandate; run: aida mandate start --ship-held");
        }
    };
    // trace:STORY-2828 | ai:claude
    let cap = max_ttl();
    let ttl = ttl.unwrap_or_else(|| m.original_ttl()).min(cap.duration());
    if ttl <= Duration::zero() {
        bail!(
            "a mandate lasts more than zero and at most {}",
            cap_text(&cap)
        );
    }
    // trace:STORY-2733 | ai:codex
    // trace:STORY-2771 | ai:claude
    let mut changes = overrides.apply(&mut m);
    if (m.relay_parent.is_none() && overrides.add_scopes.contains(&Scope::RelayParentRenewal))
        || !overrides.relay_seats.is_empty()
    {
        anyhow::ensure!(
            m.covers(Scope::RelayParentRenewal),
            "--relay-seat requires --scope relay-parent-renewal"
        );
        let before = m.relay_parent.clone();
        m.relay_parent = Some(super::relay_parent::authorization_for_seats(
            &overrides.relay_seats,
        )?);
        if before != m.relay_parent {
            changes.push(format!(
                "relay parent targets: {:?} -> {:?}",
                before, m.relay_parent
            ));
        }
    }
    let renewal = Renewal {
        renewed_at: now,
        renewed_by: by.to_string(),
        previous_expires_at: m.expires_at,
        expires_at: now + ttl,
        changes,
    };
    m.expires_at = renewal.expires_at;
    let revived_from = if revive {
        // A new identity leaves expired grants and the old audit record alone.
        // trace:STORY-2346 | ai:claude
        let old_id = std::mem::replace(&mut m.id, Uuid::new_v4().to_string());
        m.issued_at = now;
        m.renewals.clear();
        // trace:STORY-2771 | ai:claude
        m.revived = Some(Revival {
            from_id: old_id.clone(),
            receipt: renewal.clone(),
        });
        Some(old_id)
    } else {
        m.renewals.push(renewal.clone());
        None
    };
    write_private(
        &dir.join(format!("{}.json", m.id)),
        &serde_json::to_vec_pretty(&m)?,
    )
    .with_context(|| format!("could not write the renewed mandate {}", m.id))?;
    Ok((m, renewal, revived_from))
}

/// Test seam: mint a mandate with an injected `human` floor. Production
/// mints only through [`start_as_human_for_relay`].
// trace:STORY-1698 | ai:claude
#[cfg(test)]
pub(crate) fn start(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    principal: &str,
    ttl: Duration,
    reason: Option<String>,
    include_supervised: bool,
    now: DateTime<Utc>,
) -> Result<Mandate> {
    start_with(
        dir,
        human,
        principal,
        ttl,
        reason,
        include_supervised,
        false,
        now,
    )
}

/// [`start`], optionally as a STORY-1700 drive mandate: `drive` records
/// `kind = "drive"` and every [`Scope`]. Same floor, cap and no-extension
/// rule.
// trace:STORY-1700 | ai:claude
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_with(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    principal: &str,
    ttl: Duration,
    reason: Option<String>,
    include_supervised: bool,
    drive: bool,
    now: DateTime<Utc>,
) -> Result<Mandate> {
    start_with_scopes(
        dir,
        human,
        principal,
        ttl,
        reason,
        include_supervised,
        drive,
        BTreeSet::from([Scope::ShipHeld]),
        now,
    )
}

/// [`start_with`], with explicit [`Scope`]s (e.g. `Scope::ShipHeld`, `Scope::Dispatch`).
// trace:STORY-1917 | ai:agy
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_with_scopes(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    principal: &str,
    ttl: Duration,
    reason: Option<String>,
    include_supervised: bool,
    drive: bool,
    requested_scopes: BTreeSet<Scope>,
    now: DateTime<Utc>,
) -> Result<Mandate> {
    mint(
        dir,
        human,
        principal,
        ttl,
        reason,
        include_supervised,
        false,
        drive,
        requested_scopes,
        &[],
        now,
    )
}

/// Mint a mandate. `human` is the terminal floor and runs before anything
/// is read or written. Refuses while one is active: extend that one with
/// [`renew_as_human`] instead. Private: production binds `human` in
/// [`start_as_human_for_relay`].
// trace:STORY-1698 | ai:claude
#[allow(clippy::too_many_arguments)]
fn mint(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    principal: &str,
    ttl: Duration,
    reason: Option<String>,
    include_supervised: bool,
    include_gate_paths: bool,
    drive: bool,
    requested_scopes: BTreeSet<Scope>,
    relay_seats: &[String],
    now: DateTime<Utc>,
) -> Result<Mandate> {
    if let Err(err) = human() {
        bail!("a mandate can only be started by a human at an interactive terminal ({err})");
    }
    // trace:STORY-2828 | ai:claude
    let cap = max_ttl();
    if ttl <= Duration::zero() || ttl > cap.duration() {
        bail!(
            "a mandate lasts more than zero and at most {}",
            cap_text(&cap)
        );
    }
    let _authority_lock = super::relay_parent::authority_lock(dir)?;
    let principal = principal.trim();
    if principal.is_empty() {
        bail!("cannot start a mandate: the human user identity is unknown");
    }
    if let MandateState::Active(active) = state_at(&load_valid(dir, principal, now).0, now) {
        bail!(
            "mandate {} is already active until {}; extend it with `aida mandate renew`, or stop it with `aida mandate stop` before starting another",
            active.id,
            active.expires_at.to_rfc3339()
        );
    }
    let scopes = if drive {
        let mut s: BTreeSet<Scope> = Scope::ALL
            .into_iter()
            .filter(|s| !s.explicit_only())
            .collect();
        s.extend(requested_scopes.iter().copied());
        s.remove(&Scope::ShipHeld);
        s
    } else if requested_scopes == BTreeSet::from([Scope::ShipHeld]) || requested_scopes.is_empty() {
        BTreeSet::new()
    } else {
        requested_scopes
    };
    let mandate = Mandate {
        id: Uuid::new_v4().to_string(),
        principal: principal.to_string(),
        seat: MANDATE_SEAT.to_string(),
        scope: SCOPE_SHIP_HELD.to_string(),
        include_supervised,
        include_gate_paths,
        reason: reason
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty()),
        issued_at: now,
        expires_at: now + ttl,
        revoked_at: None,
        revoked_by: None,
        scopes: scopes.clone(),
        kind: drive.then(|| KIND_DRIVE.to_string()),
        renewals: Vec::new(),
        relay_parent: scopes
            .contains(&Scope::RelayParentRenewal)
            .then(|| super::relay_parent::authorization_for_seats(relay_seats))
            .transpose()?,
        revived: None,
    };
    write_private(
        &dir.join(format!("{}.json", mandate.id)),
        &serde_json::to_vec_pretty(&mandate)?,
    )?;
    Ok(mandate)
}

/// Test seam: [`stop_as_human`] with an injected `human` floor.
// trace:STORY-1698 | ai:claude
#[cfg(test)]
pub(crate) fn stop(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    by: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Mandate>> {
    tombstone_all(dir, human, by, now)
}

/// Stop mandates now: writes a never-removed `<id>.stopped` tombstone for
/// EVERY record file in `dir` not already tombstoned (valid or not), so no
/// edit to a record can revive it. Same floor as [`mint`]. Returns the
/// valid mandates that were active. Private: production binds `human` in
/// [`stop_as_human`].
// trace:STORY-1698 | ai:claude
fn tombstone_all(
    dir: &Path,
    human: &dyn Fn() -> Result<()>,
    by: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Mandate>> {
    if let Err(err) = human() {
        bail!("a mandate can only be stopped by a human at an interactive terminal ({err})");
    }
    let _authority_lock = super::relay_parent::authority_lock(dir)?;
    let (valid, _) = load_valid(dir, by, now);
    let active: Vec<Mandate> = valid.into_iter().filter(|m| m.is_active_at(now)).collect();
    let ids: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    let stem = p.file_stem()?.to_str()?.to_string();
                    (p.extension()?.to_str()? == "json" && Uuid::parse_str(&stem).is_ok())
                        .then_some(stem)
                })
                .collect()
        })
        .unwrap_or_default();
    for id in ids {
        let path = tombstone_path(dir, &id);
        if std::fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        let body = serde_json::json!({
            "id": id,
            "stopped_at": now.to_rfc3339(),
            "stopped_by": by.trim(),
        });
        write_private(&path, &serde_json::to_vec_pretty(&body)?)
            .with_context(|| format!("could not write the stop tombstone for mandate {id}"))?;
    }
    Ok(active
        .into_iter()
        .map(|mut m| {
            m.revoked_at = Some(now);
            m.revoked_by = Some(by.trim().to_string());
            m
        })
        .collect())
}

// ── Exclusion ledger ────────────────────────────────────────────────────────

/// One append-only exclusion: once a spec is seen in an excluded class, a
/// mandate never covers it again, whatever its history shows later.
// trace:STORY-1698 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Exclusion {
    pub spec: String,
    pub class: String,
    /// Operator-only or decide: never lifted, even by --include-supervised.
    #[serde(default)]
    pub always_human: bool,
    pub first_seen: DateTime<Utc>,
}

/// The ledger by spec: the strongest exclusion seen for each. `Err` when the
/// ledger exists but cannot be trusted to be complete (not a regular file,
/// unreadable, or a malformed line) — the caller refuses.
// trace:STORY-1698 | ai:claude
pub(crate) fn read_exclusions(
    dir: &Path,
) -> std::result::Result<std::collections::BTreeMap<String, Exclusion>, String> {
    let path = dir.join(EXCLUSION_LEDGER);
    // Validate the opened object; neither a symlink swap nor a FIFO may turn
    // this authority read into an unchecked target or a blocking open.
    // trace:TASK-1790 | ai:codex
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    opened_private_file_check(&file).map_err(|why| format!("{} {why}", path.display()))?;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = std::collections::BTreeMap::<String, Exclusion>::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let e: Exclusion = serde_json::from_str(line).map_err(|err| {
            format!(
                "{} line {} is malformed ({err}); fix or remove that line by hand",
                path.display(),
                n + 1
            )
        })?;
        let key = e.spec.to_ascii_uppercase();
        let keep_old = out
            .get(&key)
            .is_some_and(|old| old.always_human || !e.always_human);
        if !keep_old {
            out.insert(key, e);
        }
    }
    Ok(out)
}

// trace:TASK-1790 | ai:codex
fn opened_private_file_check(file: &std::fs::File) -> std::result::Result<(), String> {
    let meta = file.metadata().map_err(|e| format!("unreadable: {e}"))?;
    exclusion_metadata_check(&meta, unsafe { libc::geteuid() })
}

// trace:TASK-1790 | ai:codex
fn exclusion_metadata_check(meta: &std::fs::Metadata, uid: u32) -> std::result::Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if !meta.is_file() {
        return Err("is not a regular file".into());
    }
    exclusion_mode_check(meta.mode())?;
    if meta.uid() != uid {
        return Err(format!("is owned by uid {}, not {uid}", meta.uid()));
    }
    Ok(())
}

// trace:STORY-2695 | ai:codex
fn exclusion_mode_check(mode: u32) -> std::result::Result<(), String> {
    let mode = mode & 0o7777;
    if mode != 0o600 {
        return Err(format!("has mode {mode:o}, not 600"));
    }
    Ok(())
}

/// Append each `(spec, class, always_human)` not already covered by an equal
/// or stronger ledger entry. Mode 0600; never follows a symlink.
// trace:STORY-1698 | ai:claude
pub(crate) fn record_exclusions(
    dir: &Path,
    seen: &[(String, String, bool)],
    now: DateTime<Utc>,
) -> Result<()> {
    use std::io::Write;
    // A read failure may hide sticky exclusions. Never append through it.
    let existing = read_exclusions(dir).map_err(anyhow::Error::msg)?;
    let mut lines = String::new();
    let mut added = std::collections::BTreeSet::new();
    for (spec, class, always_human) in seen {
        let key = spec.to_ascii_uppercase();
        let covered = existing
            .get(&key)
            .is_some_and(|e| e.always_human || !always_human);
        if covered || !added.insert((key.clone(), *always_human)) {
            continue;
        }
        let entry = Exclusion {
            spec: key,
            class: class.clone(),
            always_human: *always_human,
            first_seen: now,
        };
        lines.push_str(&serde_json::to_string(&entry)?);
        lines.push('\n');
    }
    if lines.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(dir.join(EXCLUSION_LEDGER))?;
    opened_private_file_check(&file).map_err(anyhow::Error::msg)?;
    file.write_all(lines.as_bytes())?;
    Ok(())
}

/// The exclusion a requirement version carries: `(class, always_human)`.
// trace:STORY-1698 | ai:claude
pub(crate) fn exclusion_of(req: &aida_core::Requirement) -> Option<(String, bool)> {
    if let Some(class) = always_human_class(req) {
        return Some((class, true));
    }
    excluded_class(req).map(|why| (why, false))
}

/// Record every exclusion any of `versions` of `spec` carries in the ledger
/// under `dir`. Best-effort: a ledger write failure is warned about, and the
/// git-history check still applies.
// trace:STORY-1698 | ai:claude
pub(crate) fn note_exclusions<'a>(
    dir: &Path,
    spec: &str,
    versions: impl IntoIterator<Item = &'a aida_core::Requirement>,
) {
    let seen: Vec<(String, String, bool)> = versions
        .into_iter()
        .filter_map(exclusion_of)
        .map(|(class, always)| (spec.to_string(), class, always))
        .collect();
    if let Err(err) = record_exclusions(dir, &seen, Utc::now()) {
        eprintln!("  warning: could not record a mandate exclusion for {spec}: {err:#}");
    }
}

// ── Ship decision ───────────────────────────────────────────────────────────

/// What the ship decision knows about one spec the PR ships.
// trace:STORY-1698 | ai:claude
// trace:TASK-1800 | ai:antigravity
#[derive(Debug, Clone)]
pub(crate) struct ShipSpec {
    pub id: String,
    /// Additional ID keys (e.g., an agreed_id alias when `id` is the canonical
    /// spec_id, or vice versa) to consult in the append-only exclusion ledger.
    pub aliases: Vec<String>,
    /// True when this spec was named by the PR/branch/title (fails closed when
    /// absent from the store). False when it was only discovered via a trace
    /// comment in a touched file.
    pub named: bool,
    /// True when the spec's git linkage shows a merged commit on the default
    /// branch (`main`). Used by [`trace_exclusion_expired`] so an agent
    /// cannot expire a trace-derived always-human exclusion merely by
    /// editing the spec's status to `Completed` without a shipped commit.
    // trace:TASK-2314 | ai:agy
    pub shipped: bool,
    /// The spec as the store holds it now; `None` when the store has no such
    /// spec currently.
    pub current: Option<aida_core::Requirement>,
    /// Every earlier version of the spec found in the store's git history
    /// (plus what its recorded field changes say it once was). `Err` = the
    /// history could not be read, which refuses (fails closed): exclusion is
    /// sticky, so a version we cannot see may be the one that excludes it.
    /// `Ok(empty)` means the store git history is readable and holds no version
    /// of this object on any ref.
    pub history: std::result::Result<Vec<aida_core::Requirement>, String>,
}

/// Every version of a requirement its own `history:` field changes describe:
/// for each recorded change to `tags`, `execution_mode`, `title` or `type`,
/// one pseudo-version carrying the OLD value and one carrying the NEW value
/// (on top of `req`), so a tag removed by a recorded edit is still seen.
// trace:STORY-1698 | ai:claude
pub(crate) fn field_change_versions(req: &aida_core::Requirement) -> Vec<aida_core::Requirement> {
    let mut out = Vec::new();
    for change in req.history.iter().flat_map(|h| h.changes.iter()) {
        for value in [&change.old_value, &change.new_value] {
            let mut v = req.clone();
            match change.field_name.trim().to_ascii_lowercase().as_str() {
                "tags" | "tag" => {
                    v.tags = value
                        .split([',', ' '])
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                "execution_mode" | "mode" => match value.parse::<aida_core::ExecutionMode>() {
                    Ok(mode) => v.execution_mode = Some(mode),
                    Err(_) => continue,
                },
                "title" => v.title = value.clone(),
                "type" | "req_type" => {
                    match serde_yaml::from_str::<aida_core::RequirementType>(value) {
                        Ok(t) => v.req_type = t,
                        Err(_) => continue,
                    }
                }
                _ => continue,
            }
            out.push(v);
        }
    }
    out
}

/// Everything the mandate ship decision weighs, gathered by the caller.
// trace:STORY-1698 | ai:claude
pub(crate) struct ShipCheck<'a> {
    pub state: &'a MandateState,
    pub now: DateTime<Utc>,
    /// `(seat, principal)` of the caller's VALIDATED seat grant.
    pub grant: Option<(&'a str, &'a str)>,
    pub specs: &'a [ShipSpec],
    /// Did the forge confirm what the PR ships?
    pub specs_resolved: bool,
    pub candidates: &'a [crate::gate::review_verdict::RecordedVerdict],
    pub policy: &'a crate::gate::ship::ShipApprovalPolicy,
    pub head: Option<&'a str>,
    pub override_stale_approval: bool,
    /// The append-only exclusion ledger; `Err` = untrustworthy (refuses).
    pub ledger: &'a std::result::Result<std::collections::BTreeMap<String, Exclusion>, String>,
    /// The PR's merge-hold as the release step will see it.
    pub hold: &'a HoldFacts,
    /// STORY-1700 (R1): every path the PR changes at the head it ships;
    /// `None` = they could not be resolved (refuses). Read only by
    /// [`ship_decision`].
    // trace:STORY-1700 | ai:claude
    pub changed_paths: Option<&'a [String]>,
    /// STORY-1888: the effective protected set (floor plus both config
    /// layers; the floor alone when the layers are unreadable).
    pub protected: &'a crate::gate::mandate_gates::ProtectedPaths,
    /// STORY-1700: why `ship` is a human gate right now (listed in
    /// `[mandate.human_gates]`, or the gate config is unreadable); `None` =
    /// not gated. Read by [`ship_decision`] and [`rework_release_decision`].
    pub ship_gate: Option<String>,
    /// STORY-1700: why `hold-clear` is a human gate right now; `None` = not
    /// gated. Read by [`rework_release_decision`].
    pub hold_clear_gate: Option<String>,
    /// TASK-1960: the attested-approval carry-over for a moved head, proven
    /// by the caller (`mandate_ship::mandate_carry_over_at_site`): `Ok(head)` =
    /// proven for that head, `Err(reason)` = the proof failed, `None` = not
    /// attempted.
    pub carry_over: Option<std::result::Result<String, String>>,
    /// BUG-3101: for each rework hold in the checked hold (absorbed ones
    /// too), its `verdict_ref` and the verdicts under that key now (the
    /// newest and the one at the head, from every root). Read by [`hold_cover`].
    pub rework_verdicts: &'a [ReworkVerdict], // trace:BUG-3101 | ai:claude
}

/// BUG-3101: a rework hold's `verdict_ref` and what is recorded under its key now.
// trace:BUG-3101 | ai:claude
#[derive(Debug, Clone)]
pub(crate) struct ReworkVerdict {
    /// The hold's reference to the verdict that placed it.
    pub verdict_ref: crate::gate::merge_hold_core::VerdictRef,
    /// The verdicts read under its key: the newest and the one at the head,
    /// from every root.
    pub found: Vec<crate::gate::review_verdict::RecordedVerdict>,
    /// In some root the current verdict file under the key is there (or its
    /// state can not be told) and can not be read.
    pub unreadable: bool,
}

/// BUG-3101: why a rework hold's own verdict still refuses `head`: under its
/// recorded key an open non-approval stands at `head` or names no commit, a
/// record is there but can not be read, nothing could be read, the hold names
/// `head` and no verdict at `head` was read, or the head is unknown. An
/// approval filed under another name does not lift it.
// trace:BUG-3101 | ai:claude
fn rework_refusal(verdicts: &[ReworkVerdict], head: Option<&str>) -> Option<MandateRefusal> {
    use crate::gate::review_verdict::{same_reviewed_sha, short_sha};
    let head = head.map(str::trim).filter(|h| !h.is_empty());
    let why = |v: &ReworkVerdict| {
        let placed = v.verdict_ref.reviewed_sha.as_deref().map(str::trim);
        let placed = placed.filter(|s| !s.is_empty());
        let at_head = |h: &str| {
            v.found.iter().any(|f| {
                let sha = f.reviewed_sha.as_deref().map(str::trim).unwrap_or_default();
                !sha.is_empty() && same_reviewed_sha(sha, h)
            })
        };
        match head {
            None => Some("can not be checked: the head to land is not known".into()),
            Some(_) if v.unreadable || v.found.is_empty() => Some(format!(
                "could not be read or is not there (it was placed for commit {} by {})",
                short_sha(placed.unwrap_or("unknown")),
                v.verdict_ref
                    .recorded_by
                    .as_deref()
                    .unwrap_or("an unknown reviewer")
            )),
            Some(h) if placed.is_some_and(|p| same_reviewed_sha(p, h)) && !at_head(h) => {
                Some(format!(
                    "was placed for commit {}, the head to land, and no verdict at that commit \
                     could be read",
                    short_sha(h)
                ))
            }
            Some(h) => v.found.iter().find_map(|f| refuses_head(f, h)),
        }
    };
    let (key, why) = verdicts
        .iter()
        .find_map(|v| Some((v.verdict_ref.key.clone(), why(v)?)))?;
    Some(MandateRefusal::ReworkUnanswered { key, why })
}

/// BUG-3101: does this one verdict, still open and not an approval, stand
/// at `head` or name no commit? A verdict on another commit does not.
// trace:BUG-3101 | ai:claude
fn refuses_head(f: &crate::gate::review_verdict::RecordedVerdict, head: &str) -> Option<String> {
    use crate::gate::review_verdict::{same_reviewed_sha, short_sha};
    if f.kind.approves() || f.is_closed() {
        return None;
    }
    let sha = f.reviewed_sha.as_deref().map(str::trim).unwrap_or_default();
    let at = match (sha.is_empty(), same_reviewed_sha(sha, head)) {
        (true, _) => "and names no commit".to_string(),
        (false, true) => format!("at commit {}, the head to land", short_sha(sha)),
        (false, false) => return None,
    };
    let by = f.recorded_by.as_deref().unwrap_or("an unknown reviewer");
    Some(format!(
        "still says {} {at} (recorded by {by})",
        f.kind.label()
    ))
}

/// STORY-1700 (R1): the gate checks every mandate path runs before hold
/// cover. Protected paths require the human-minted include_gate_paths opt-in;
/// unresolved files always refuse. No PR ships or releases
/// while one of `gates` (a human gate in force) names why.
// trace:STORY-1700 | ai:claude
fn gate_checks(
    c: &ShipCheck<'_>,
    gates: &[&Option<String>],
) -> std::result::Result<(), MandateRefusal> {
    let paths = c
        .changed_paths
        .ok_or(MandateRefusal::ChangedPathsUnresolved)?;
    // trace:STORY-1888 | ai:claude
    if let Some(hit) = crate::gate::mandate_gates::touches_gates(paths, c.protected) {
        // trace:STORY-2733 | ai:codex
        if !matches!(c.state, MandateState::Active(m) if m.include_gate_paths) {
            return Err(MandateRefusal::TouchesGates(hit));
        }
    }
    if let Some(why) = gates.iter().find_map(|g| g.as_ref()) {
        return Err(MandateRefusal::HumanGated { why: why.clone() });
    }
    Ok(())
}

/// STORY-1698: the merge-hold a mandate would release. A mandate only ever
/// releases a typed marker of a releasable kind.
// trace:STORY-1698 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HoldFacts {
    /// No marker at all.
    None,
    /// A pinned, unheld PR whose named specs require supervision by mode.
    SupervisedByMode,
    /// AIDA recorded placing a hold whose marker vanished without a clearance.
    MarkerMissing,
    /// BUG-2214: no marker because a human already cleared the hold, proven by
    /// three independent corroborations (the local clearance record, a
    /// TTY-attested human release event newer than the last placement, and the
    /// forge's label state). The mandate has nothing left to release; the
    /// cover treats the PR as held-and-released rather than never held.
    // trace:BUG-2214 | ai:claude
    ClearedByHuman,
    Marker {
        kind: crate::gate::merge_hold_core::HoldReasonKind,
        legacy: bool,
    },
}

impl HoldFacts {
    pub(crate) fn of(
        record: Option<&crate::gate::merge_hold_core::MergeHoldRecord>,
        reason: Option<&str>,
    ) -> Self {
        match record {
            Some(r) => Self::Marker {
                kind: r.reason_kind,
                legacy: r.legacy,
            },
            None if reason == Some(crate::gate::merge_hold_core::MARKER_MISSING_REASON) => {
                Self::MarkerMissing
            }
            None => Self::None,
        }
    }
}

/// Why a mandate does not cover this ship.
// trace:STORY-1698 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MandateRefusal {
    NoMandate,
    Expired {
        id: String,
    },
    Stopped {
        id: String,
    },
    NotAdvisor {
        seat: Option<String>,
    },
    PrincipalMismatch {
        mandate: String,
        grant: String,
    },
    OverrideStale,
    SpecsUnresolved(Option<String>), // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-020 | ai:codex
    // trace:TASK-1790 | ai:codex
    TraceEvidenceUnreadable(String),
    // `source`: where the spec came from. trace:BUG-2947 | ai:claude
    AlwaysHuman {
        spec: String,
        class: String,
        source: String,
    },
    LedgerUnreadable(String),
    LabelsUnreadable(String),
    NoHoldMarker,
    MarkerMissing,
    HoldNotReleasable {
        kind: String,
    },
    HistoryUnreadable {
        spec: String,
        why: String,
    },
    Excluded {
        spec: String,
        why: String,
    },
    ShipperUnanchored,
    AdvisorAuthored {
        author: String,
    },
    ApproverIsShipper,
    Approval(String),
    StaleApproval(String),
    SupervisedNotIncluded {
        id: String,
    }, // trace:STORY-1697 | ai:claude
    // trace:STORY-1700 | ai:claude
    ChangedPathsUnresolved,
    TouchesGates(crate::gate::mandate_gates::GateMatch), // trace:STORY-1888 | ai:claude
    HumanGated {
        why: String,
    },
    GateConfigUnreadable(String), // trace:TASK-3871 | ai:codex
    SoloSelfApproval,
    // trace:STORY-1917 | ai:agy
    ScopeNotCovered {
        id: String,
        scope: &'static str,
    },
    // trace:BUG-3101 | ai:claude
    ReworkUnanswered {
        key: String,
        why: String,
    },
}

impl MandateRefusal {
    pub(crate) fn message(&self, pr: u64) -> String {
        let why = match self {
            Self::NoMandate => "no mandate is active".to_string(),
            Self::Expired { id } => format!("mandate {id} has expired"),
            Self::Stopped { id } => format!("mandate {id} was stopped"),
            Self::NotAdvisor { seat } => format!(
                "a mandate covers only the advisor seat (this session holds {})",
                seat.as_deref().unwrap_or("no validated seat grant")
            ),
            Self::PrincipalMismatch { mandate, grant } => format!(
                "the mandate was minted by `{mandate}`, but this advisor seat belongs to `{grant}`"
            ),
            Self::OverrideStale => {
                "`--override-stale-approval` is never honoured under a mandate".to_string()
            }
            Self::SpecsUnresolved(Some(id)) => {
                // trace:BUG-2727 | ai:codex
                format!("Unresolved spec ID {id}. Use full ID in branch name or PR title. The local store may be behind: run `aida pull` and retry")
            }
            Self::SpecsUnresolved(None) => {
                "what the PR ships could not be resolved to specs in the store".to_string()
            }
            Self::TraceEvidenceUnreadable(why) => format!(
                "the PR's mandate exclusion evidence could not be read ({why})"
            ),
            Self::HistoryUnreadable { spec, why } => format!(
                "{spec}'s store history could not be read ({why}), so it is treated as excluded"
            ),
            Self::AlwaysHuman {
                spec,
                class,
                source,
            } => {
                format!("{spec} is {class} ({source}); it always needs a human merge")
            }
            Self::LedgerUnreadable(why) => {
                format!("the mandate exclusion ledger cannot be trusted: {why}")
            }
            Self::NoHoldMarker => {
                "the PR has no typed merge-hold marker or mandate coverage for its execution mode; a human can ship it".to_string()
            }
            Self::LabelsUnreadable(why) => format!("could not read pinned labels for #{pr} ({why})"),
            Self::MarkerMissing => format!(
                "the PR's merge-hold marker is missing without a recorded clearance ({}); a human must run `aida merge-hold clear`",
                crate::gate::merge_hold_core::MARKER_MISSING_REASON
            ),
            Self::HoldNotReleasable { kind } => {
                format!("a {kind} hold is never released under a mandate; a human must clear it")
            }
            Self::Excluded { spec, why } => format!(
                "{spec} is in an excluded class ({why}); the mandate was not minted with --include-supervised"
            ),
            Self::ShipperUnanchored => {
                "this session has no identity AIDA can check against the PR's authors".to_string()
            }
            Self::AdvisorAuthored { author } => {
                format!("this session authored the PR ({author}); it cannot ship it under a mandate")
            }
            Self::ApproverIsShipper => {
                "the approval was recorded by this shipping session; it must come from an independent reviewer or a human".to_string()
            }
            Self::Approval(m) | Self::StaleApproval(m) => m.clone(),
            Self::SupervisedNotIncluded { id } => format!(
                "mandate {id} was not minted with --include-supervised, so it does not cover sensitive specs"
            ),
            Self::ChangedPathsUnresolved => {
                "the files the PR changes could not be resolved, so it may touch the mandate's own gates".to_string()
            }
            Self::TouchesGates(hit) => format!(
                "it changes {}, part of the mandate and its human gates; a human must merge it",
                hit.describe()
            ),
            Self::HumanGated { why } => format!("shipping is a human gate ({why})"),
            Self::GateConfigUnreadable(why) => format!("gate config unreadable: {why}"),
            Self::SoloSelfApproval => "the approval is a solo-human self-approval, not an independent review; a human must ship it".to_string(),
            Self::ScopeNotCovered { id, scope } => {
                format!("mandate {id} does not cover `{scope}`")
            }
            // trace:BUG-3101 | ai:claude
            Self::ReworkUnanswered { key, why } => format!(
                "the review {key} that placed the rework hold {why}, record \
                 .aida/review-verdicts/{key}.json; an approval filed under another name does not \
                 lift it. Next: the side that refused reviews this head again, or a person at a \
                 terminal runs `aida merge-hold clear {pr}` (recorded) and then `aida pr ship {pr}`"
            ),
        };
        format!("PR-{pr}: the fire-fighting mandate does not cover this ship: {why}")
    }
}

/// STORY-1698: the sensitive spec classes a mandate excludes unless minted
/// with `--include-supervised`: STORY-1687's classes plus containment,
/// review-authority and merge-authority.
// trace:STORY-1698 | ai:claude
pub(crate) fn excluded_class(req: &aida_core::Requirement) -> Option<String> {
    if let Some(why) = crate::gate::rework_hold_release::sensitive(req) {
        return Some(why);
    }
    let terms = ["containment", "review-authority", "merge-authority"];
    std::iter::once(&req.title)
        .chain(req.tags.iter())
        .find_map(|text| {
            let text = text.to_ascii_lowercase();
            terms
                .iter()
                .find(|term| text.contains(**term))
                .map(|term| format!("sensitive spec metadata ({term})"))
        })
}

/// STORY-1698: always-human specs — `execution_mode` operator or decide, or
/// the `operator-only` tag. Never covered, whatever the mandate's flags.
/// `Some(class)` names which.
// trace:STORY-1698 | ai:claude
pub(crate) fn always_human_class(req: &aida_core::Requirement) -> Option<String> {
    match req.execution_mode {
        Some(aida_core::ExecutionMode::Operator) => return Some("operator-only".into()),
        Some(aida_core::ExecutionMode::Decide) => return Some("decide-mode".into()),
        _ => {}
    }
    req.tags
        .iter()
        .any(|t| t.trim().eq_ignore_ascii_case(OPERATOR_ONLY_TAG))
        .then(|| "operator-only".into())
}

/// TASK-2168 / TASK-2314 / BUG-2947: a trace-derived `operator-only` or
/// `decide-mode` exclusion stops applying ONLY once the traced spec's current
/// status is `Completed` AND its linkage shows a merged commit on the default branch (`shipped`). `Rejected`
/// or `Superseded`, `Completed` with no shipped commit, exclusions named
/// directly on the PR's specs, and unreadable current status (`current: None`)
/// keep the exclusion (fail closed).
// trace:TASK-2168 trace:TASK-2314 | ai:agy
// trace:BUG-2947 | ai:claude
pub(crate) fn trace_exclusion_expired(spec: &ShipSpec) -> bool {
    !spec.named
        && spec.shipped
        && spec
            .current
            .as_ref()
            .is_some_and(|req| matches!(req.status, aida_core::RequirementStatus::Completed))
}

/// BUG-2947: the always-human classes [`trace_exclusion_expired`] lets expire.
// trace:BUG-2947 | ai:claude
fn trace_expirable_class(class: &str) -> bool {
    matches!(class, "operator-only" | "decide-mode")
}

/// BUG-2947: where a spec came from, for the `AlwaysHuman` message. The
/// trace collection keeps no file:line, and named IDs keep no title/body/commit
/// split, so this is the coarse source.
// trace:BUG-2947 | ai:claude
pub(crate) fn spec_source(named: bool) -> String {
    if named {
        "named by the PR".into()
    } else {
        "reached through a trace comment in the changed code".into()
    }
}

// trace:TASK-2168 | ai:agy
fn excluded_class_for(req: &aida_core::Requirement, ignore_operator_mode: bool) -> Option<String> {
    if ignore_operator_mode && req.execution_mode == Some(aida_core::ExecutionMode::Operator) {
        let mut without_operator = req.clone();
        without_operator.execution_mode = None;
        return excluded_class(&without_operator);
    }
    excluded_class(req)
}

/// STORY-1698: does an active mandate cover this ship? `Ok(mandate id)` =
/// the advisor may release the hold and merge; `Err` = it may not. Pure:
/// every input is gathered by the caller, at the instant of the decision.
// trace:STORY-1698 | ai:claude
pub(crate) fn ship_decision(c: &ShipCheck<'_>) -> std::result::Result<String, MandateRefusal> {
    // STORY-1700 (R1): checked before hold cover, on every mandate ship
    // path. trace:STORY-1700 | ai:claude
    gate_checks(c, &[&c.ship_gate])?;
    let mandate = hold_cover(c)?;
    let shipper = &c.policy.shipper;
    if !crate::gate::review_authority::has_identity_anchor(shipper) {
        return Err(MandateRefusal::ShipperUnanchored);
    }
    if let Some(author) = c.policy.author_sessions.iter().find(|a| a.matches(shipper)) {
        return Err(MandateRefusal::AdvisorAuthored {
            author: author.label.clone(),
        });
    }
    if let Some(refusal) = crate::gate::ship::approval_authority_refusal(c.candidates, c.policy) {
        return Err(MandateRefusal::Approval(
            crate::gate::ship::approval_authority_refusal_message(0, &refusal),
        ));
    }
    approver_is_not_shipper(c)?;
    if let Some(refusal) = crate::gate::ship::approval_head_refusal(c.candidates, c.head) {
        // TASK-1960: a head moved only by clean merges of the protected base
        // keeps its approval here exactly as it does at the merge gate.
        // trace:TASK-1960 | ai:claude
        let carried = match (&refusal, &c.carry_over) {
            (crate::gate::ship::ApprovalHeadRefusal::Moved { head_sha, .. }, Some(Ok(proven))) => {
                !head_sha.trim().is_empty() && proven.eq_ignore_ascii_case(head_sha.trim())
            }
            _ => false,
        };
        if !carried {
            let mut message = crate::gate::ship::approval_head_refusal_message(0, &refusal);
            if let Some(Err(why)) = &c.carry_over {
                message = format!("{message} The approval did not carry over: {why}.");
            }
            return Err(MandateRefusal::StaleApproval(message));
        }
    }
    Ok(mandate.id.clone())
}

/// The two-person rule: the newest open approval was not recorded by — and
/// its re-validated authority does not resolve to — the session acting under
/// the mandate. Shared by [`ship_decision`] and [`rework_release_decision`]:
/// an advisor never ships, nor releases a hold, on its own approval.
// trace:STORY-1698 | ai:claude
// trace:STORY-1697 | ai:claude
fn approver_is_not_shipper(c: &ShipCheck<'_>) -> std::result::Result<(), MandateRefusal> {
    let shipper = &c.policy.shipper;
    let approvals: Vec<_> = c
        .candidates
        .iter()
        .filter(|v| v.kind.approves() && !v.is_closed())
        .cloned()
        .collect();
    let Some(newest) = crate::gate::ship::newest_approval(&approvals) else {
        return Ok(());
    };
    // STORY-1700: a STORY-1655 solo-human SELF-approval is not the
    // independent review a mandate needs: it may clear the author check for
    // a human shipping by hand, never a mandate ship or release.
    // trace:STORY-1700 | ai:claude
    if crate::gate::ship::solo_self_approval(newest, c.policy) {
        return Err(MandateRefusal::SoloSelfApproval);
    }
    let recorder = newest
        .attestation
        .as_ref()
        .map(|a| a.identity.clone())
        .unwrap_or_default();
    let verified = newest
        .attestation
        .as_ref()
        .and_then(|a| a.authority_key(newest.recorded_at.as_deref()))
        .and_then(|k| c.policy.verified_authority.get(&k).cloned())
        .unwrap_or_default();
    if crate::gate::review_authority::identities_overlap(shipper, &recorder)
        || crate::gate::review_authority::identities_overlap(shipper, &verified)
    {
        return Err(MandateRefusal::ApproverIsShipper);
    }
    Ok(())
}

/// STORY-1697: may an active mandate release a REWORK hold on a sensitive
/// spec when its advisor records an approval? The same mandate, seat, hold
/// and sticky spec-class checks as [`ship_decision`], restricted to a typed
/// rework hold and to a mandate minted with `--include-supervised`.
/// Operator-only and decide-mode specs are never covered, and the session
/// releasing must not be the approval's recorder (the same two-person rule
/// as [`ship_decision`]). The approval's own authority is judged by the
/// caller (`rework_hold_release`), which also owns the head check — this
/// releases a hold, it does not merge.
// trace:STORY-1697 | ai:claude
pub(crate) fn rework_release_decision(
    c: &ShipCheck<'_>,
) -> std::result::Result<String, MandateRefusal> {
    match c.hold {
        HoldFacts::Marker {
            kind: crate::gate::merge_hold_core::HoldReasonKind::Rework,
            legacy: false,
        } => {}
        HoldFacts::Marker { kind, legacy } => {
            return Err(MandateRefusal::HoldNotReleasable {
                kind: format!(
                    "{}{} (an approval releases only a typed rework hold)",
                    if *legacy { "untyped legacy " } else { "" },
                    kind.as_str()
                ),
            })
        }
        HoldFacts::None | HoldFacts::SupervisedByMode => return Err(MandateRefusal::NoHoldMarker),
        HoldFacts::MarkerMissing => return Err(MandateRefusal::MarkerMissing),
        // BUG-2214: an approval releases a live rework hold; a hold a human
        // already cleared leaves nothing for this path to release.
        // trace:BUG-2214 | ai:claude
        HoldFacts::ClearedByHuman => return Err(MandateRefusal::NoHoldMarker),
    }
    // STORY-1700 (R1): a released rework hold lets the PR ship, so the
    // release takes the same gate checks as a mandate ship, plus hold-clear.
    // trace:STORY-1700 | ai:claude
    gate_checks(c, &[&c.ship_gate, &c.hold_clear_gate])?;
    let mandate = hold_cover(c)?;
    if !mandate.include_supervised {
        return Err(MandateRefusal::SupervisedNotIncluded {
            id: mandate.id.clone(),
        });
    }
    // STORY-1698's two-person rule holds for a release too: the advisor that
    // recorded the approval cannot be the one its mandate releases the hold
    // for. An unanchored releasing session cannot be told apart from the
    // approver, so it is refused. trace:STORY-1697 | ai:claude
    if !crate::gate::review_authority::has_identity_anchor(&c.policy.shipper) {
        return Err(MandateRefusal::ShipperUnanchored);
    }
    approver_is_not_shipper(c)?;
    Ok(mandate.id.clone())
}

/// STORY-1698: the half of [`ship_decision`] that judges the mandate, the
/// seat, the hold and the specs — everything but the shipping session and
/// its approval. Shared with [`rework_release_decision`] (STORY-1697).
// trace:STORY-1698 | ai:claude
// trace:TASK-1800 | ai:antigravity
fn hold_cover<'a>(c: &ShipCheck<'a>) -> std::result::Result<&'a Mandate, MandateRefusal> {
    let mandate = match c.state {
        MandateState::None => return Err(MandateRefusal::NoMandate),
        MandateState::Expired(m) => return Err(MandateRefusal::Expired { id: m.id.clone() }),
        MandateState::Stopped(m) => return Err(MandateRefusal::Stopped { id: m.id.clone() }),
        MandateState::Active(m) => m,
    };
    if mandate.revoked_at.is_some() {
        return Err(MandateRefusal::Stopped {
            id: mandate.id.clone(),
        });
    }
    if c.now >= mandate.expires_at {
        return Err(MandateRefusal::Expired {
            id: mandate.id.clone(),
        });
    }
    if !mandate.covers(Scope::ShipHeld) {
        return Err(MandateRefusal::ScopeNotCovered {
            id: mandate.id.clone(),
            scope: SCOPE_SHIP_HELD,
        });
    }
    match c.grant {
        Some((seat, principal)) if seat == MANDATE_SEAT => {
            if principal.trim() != mandate.principal {
                return Err(MandateRefusal::PrincipalMismatch {
                    mandate: mandate.principal.clone(),
                    grant: principal.to_string(),
                });
            }
        }
        other => {
            return Err(MandateRefusal::NotAdvisor {
                seat: other.map(|(s, _)| s.to_string()),
            })
        }
    }
    if c.override_stale_approval {
        return Err(MandateRefusal::OverrideStale);
    }
    // A mandate releases only a typed marker of a releasable kind.
    // trace:STORY-1698 | ai:claude
    match c.hold {
        // trace:BUG-2663 | ai:codex
        HoldFacts::SupervisedByMode => {
            if !mandate.include_supervised {
                return Err(MandateRefusal::SupervisedNotIncluded {
                    id: mandate.id.clone(),
                });
            }
        }
        HoldFacts::None => return Err(MandateRefusal::NoHoldMarker),
        HoldFacts::MarkerMissing => return Err(MandateRefusal::MarkerMissing),
        // BUG-2214: a hold a human already cleared (triply corroborated by the
        // caller) leaves nothing to release; every other check — sticky
        // exclusions, always-human classes, approval at head, the two-person
        // rules — still runs below and in `ship_decision`.
        // trace:BUG-2214 | ai:claude
        HoldFacts::ClearedByHuman => {}
        HoldFacts::Marker { legacy: true, .. } => {
            return Err(MandateRefusal::HoldNotReleasable {
                kind: "untyped legacy".into(),
            })
        }
        HoldFacts::Marker { kind, .. } => {
            use crate::gate::merge_hold_core::HoldReasonKind as K;
            if !matches!(kind, K::Supervision | K::Decision | K::Rework) {
                return Err(MandateRefusal::HoldNotReleasable {
                    kind: kind.as_str().to_string(),
                });
            }
        }
    }
    // BUG-3101: the kind alone never releases a rework hold; its own verdict,
    // read again now, must no longer refuse the head. trace:BUG-3101 | ai:claude
    if let Some(refusal) = rework_refusal(c.rework_verdicts, c.head) {
        return Err(refusal);
    }
    if !c.specs_resolved || !c.specs.iter().any(|s| s.named) {
        return Err(MandateRefusal::SpecsUnresolved(None));
    }
    let ledger = c
        .ledger
        .as_ref()
        .map_err(|why| MandateRefusal::LedgerUnreadable(why.clone()))?;
    // Exclusion is STICKY: a spec is judged by every version it ever had —
    // now, in the store's git history, and in its recorded field changes —
    // so stripping a tag never lifts it. Unreadable history refuses.
    // TASK-1800: a trace-derived ID (never a named ID) with no current version,
    // no store-history version on any ref, and no ledger entry is a dangling
    // reference and is dropped. Any history version (deleted spec) is still
    // judged by that history; named IDs keep fail-closed behaviour.
    // trace:STORY-1698 | ai:claude
    // trace:TASK-1800 | ai:antigravity
    for spec in c.specs {
        judge_exclusion_spec(spec, ledger, mandate.include_supervised)?;
    }
    Ok(mandate)
}

/// One exclusion subject under the per-spec rules [`hold_cover`] applies to
/// every spec: fail closed on a missing named spec or unreadable history, the
/// ledger first, then every version; a dangling trace-derived ID passes.
/// Shared with the TASK-1800 replay (TASK-2067).
// trace:STORY-1698 | ai:claude
// trace:TASK-1800 | ai:antigravity
// trace:TASK-2067 | ai:claude
pub(crate) fn judge_exclusion_spec(
    spec: &ShipSpec,
    ledger: &std::collections::BTreeMap<String, Exclusion>,
    include_supervised: bool,
) -> std::result::Result<(), MandateRefusal> {
    let id = &spec.id;
    if spec.named && spec.current.is_none() {
        return Err(MandateRefusal::SpecsUnresolved(Some(id.clone())));
    }
    let history = match &spec.history {
        Ok(history) => history,
        Err(why) => {
            return Err(MandateRefusal::HistoryUnreadable {
                spec: id.clone(),
                why: why.clone(),
            })
        }
    };
    if spec.named && history.is_empty() {
        return Err(MandateRefusal::HistoryUnreadable {
            spec: id.clone(),
            why: format!("no version of {id} in the store's history"),
        });
    }
    // The ledger is the first source: once seen excluded, always excluded.
    // Consult both the ID and any recorded aliases.
    // TASK-2168 / TASK-2314 / BUG-2947: a trace-derived operator-only or
    // decide-mode exclusion expires only once the traced spec is Completed
    // AND shipped on the default branch (fail closed when current status is
    // unreadable or unshipped).
    // trace:TASK-2168 trace:TASK-2314 | ai:agy
    // trace:BUG-2947 | ai:claude
    let trace_expired = trace_exclusion_expired(spec);
    let mut excluded: Option<String> = None;
    for key in std::iter::once(id).chain(spec.aliases.iter()) {
        if let Some(entry) = ledger.get(&key.to_ascii_uppercase()) {
            if entry.always_human {
                if !(trace_expired && trace_expirable_class(&entry.class)) {
                    return Err(MandateRefusal::AlwaysHuman {
                        spec: id.clone(),
                        class: entry.class.clone(),
                        source: spec_source(spec.named),
                    });
                }
            } else if excluded.is_none() {
                excluded = Some(format!(
                    "{}, recorded {}",
                    entry.class,
                    entry.first_seen.to_rfc3339()
                ));
            }
        }
    }
    if !spec.named && spec.current.is_none() && history.is_empty() && excluded.is_none() {
        // Dangling trace-derived reference: no current version, no store
        // history on any ref, and no exclusion ledger entry.
        return Ok(());
    }
    let current_changes = spec
        .current
        .as_ref()
        .map(field_change_versions)
        .unwrap_or_default();
    let versions = spec
        .current
        .iter()
        .chain(current_changes.iter())
        .chain(history.iter());
    for (i, version) in versions.enumerate() {
        if let Some(class) = always_human_class(version) {
            if !(trace_expired && trace_expirable_class(&class)) {
                return Err(MandateRefusal::AlwaysHuman {
                    spec: id.clone(),
                    class,
                    source: spec_source(spec.named),
                });
            }
        }
        if excluded.is_none() {
            excluded = excluded_class_for(version, trace_expired).map(|why| {
                if i == 0 && spec.current.is_some() {
                    why
                } else {
                    format!("{why}, in an earlier version")
                }
            });
        }
    }
    if let (Some(why), false) = (excluded, include_supervised) {
        return Err(MandateRefusal::Excluded {
            spec: id.clone(),
            why,
        });
    }
    Ok(())
}

// ── Ledger ──────────────────────────────────────────────────────────────────

/// The words every mandate-authorized release carries, in the hold ledger and
/// on the PR.
// trace:STORY-1698 | ai:claude
pub(crate) fn release_note(mandate_id: &str) -> String {
    format!("released under mandate {mandate_id} by advisor")
}

// Preserve the shared direct-human authority check, while giving mandate
// callers a relevant recovery command instead of role-grant wording.
// trace:TASK-1790 | ai:codex
pub(crate) fn require_mandate_human() -> Result<()> {
    crate::gate::seat_authority::require_direct_human()
        .map_err(|_| anyhow::anyhow!("{MANDATE_HUMAN_REFUSAL}"))
}

/// The refusal of every operator command of `aida mandate`.
// trace:STORY-4458 | ai:claude
pub(crate) const MANDATE_HUMAN_REFUSAL: &str = "mandates require a direct human session at an interactive TTY; run `aida mandate start`, `aida mandate renew` or `aida mandate stop` from your terminal";

#[cfg(test)]
#[path = "tests/story_1698_mandate_tests.rs"]
mod story_1698_mandate_tests;
#[cfg(test)]
pub(crate) use story_1698_mandate_tests::with_unreadable_mandate_config; // trace:TASK-3871 | ai:codex

// trace:BUG-3101 | ai:claude
#[cfg(test)]
#[path = "tests/bug_3101_hold_verdict_tests.rs"]
mod bug_3101_hold_verdict_tests;

#[cfg(test)]
#[path = "tests/story_b6b_166_mandate_renew_tests.rs"]
mod story_b6b_166_mandate_renew_tests;
// trace:STORY-2771 | ai:claude
#[cfg(test)]
#[path = "tests/story_2771_mandate_renew_overrides_tests.rs"]
mod story_2771_mandate_renew_overrides_tests;
// trace:STORY-2828 | ai:claude
#[cfg(test)]
#[path = "tests/story_2828_mandate_cap_tests.rs"]
mod story_2828_mandate_cap_tests;
