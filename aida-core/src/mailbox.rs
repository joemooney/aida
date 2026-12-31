//! Inter-agent mailbox — pure message model + inbox/thread/merge logic
//! (P3 slice 1, STORY-493 under SPIKE-45).
//!
//! Agent↔agent peer messaging, distinct from the operator→agent *briefs* and
//! the top-down *directives*. The shipped shape is **hybrid** (operator
//! decision, 2026-05-31): a fast `.aida/mailbox/` local layer for live exchange
//! plus a git-canonical durable digest on the orphan store for replay / audit /
//! cross-clone sharing — the round-2 differentiator vs competitors' ephemeral
//! local mailboxes.
//!
//! This module is **only the pure, side-effect-free core**: the message model
//! and the read-side logic (an agent's inbox, a thread view, and the merge that
//! reconciles the local + canonical layers). The local-file I/O, the orphan
//! store digest, the CLI, and the MCP tools are separate slices — keeping this
//! pure makes it exhaustively unit-testable and decouples the message semantics
//! from the storage mechanics. Messages are **append-only and id-keyed**, so
//! concurrent digests from two agents merge without edit conflicts.
//!
//! trace:STORY-493 (P3) trace:TASK-602 | ai:claude

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Which precedence tier resolved a message's `from` identity at send time
/// (BUG-1533). Mirrors the resolution order the session identity itself
/// uses — a launched agent's stable process name, then the opt-in queue
/// identity, then the session-role persona — falling back to the bare shell
/// user (or "default") only last. Recorded alongside `from` so a reader can
/// tell a real seat apart from the ambiguous fallback instead of inferring
/// it from body prose; the fallback case is the "unknown-seat marker"
/// (acceptance #2) — `from` still carries a usable string, but `from_source`
/// says plainly that it is not a resolved seat identity.
///
/// `Legacy` is the `#[serde(default)]` value for every message written
/// before this field existed — it is NOT a resolution outcome
/// `resolve_sender` ever returns, only what a pre-BUG-1533 record
/// deserializes to. Existing records are left exactly as they are
/// (acceptance #5); this default lets old JSON files load without a guess
/// at which tier they would have resolved through.
// trace:BUG-1533 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SenderSource {
    /// An explicit override (`--from`, or an MCP `from` argument).
    Explicit,
    /// `AIDA_AGENT_NAME` — the launched agent process's stable name.
    AgentName,
    /// `AIDA_USER` — the opt-in session/queue identity (BUG-89).
    AidaUser,
    /// `AIDA_SESSION_ROLE` — the active role persona (e.g. `advisor`).
    SessionRole,
    /// The bare shell user (`USER`/`USERNAME`), or the literal `"default"`
    /// when even that is unset — the ambiguous collapse this bug is about.
    ShellUser,
    /// Written before `from_source` existed; the true source is unknown.
    #[default]
    Legacy,
}

impl SenderSource {
    /// The lowercase token form (matches the serde rename and CLI/MCP output).
    pub fn as_str(&self) -> &'static str {
        match self {
            SenderSource::Explicit => "explicit",
            SenderSource::AgentName => "agent_name",
            SenderSource::AidaUser => "aida_user",
            SenderSource::SessionRole => "session_role",
            SenderSource::ShellUser => "shell_user",
            SenderSource::Legacy => "legacy",
        }
    }

    /// Does this source identify a real, stable seat rather than the
    /// ambiguous shell-user (or pre-field legacy) fallback? Used by display
    /// surfaces to flag the collapse case instead of showing it as if it
    /// were an attributed identity.
    // trace:BUG-1533 | ai:claude
    pub fn is_attributed(&self) -> bool {
        !matches!(self, SenderSource::ShellUser | SenderSource::Legacy)
    }
}

/// Resolve a message's `from` identity at send time (BUG-1533), given the
/// caller's already-read inputs (kept pure/env-free for testability; the CLI
/// wrapper reads the env vars). Precedence, highest first:
///
///   1. `explicit`     — an explicit `--from` / MCP `from` override
///   2. `agent_name`   — `AIDA_AGENT_NAME`, a launched agent's stable name
///   3. `aida_user`    — `AIDA_USER`, the opt-in queue/session identity
///   4. `session_role` — `AIDA_SESSION_ROLE`, the active role persona
///   5. `shell_user`   — the bare shell user, only as a last resort
///
/// Deliberately NOT the BUG-89 queue-identity order (`AIDA_USER` first): a
/// seat that already has `AIDA_AGENT_NAME` set (every properly-launched
/// agent does) gets a stable mail identity WITHOUT touching `AIDA_USER`, so
/// adopting mail attribution never re-keys the queue (acceptance #6). Empty
/// inputs are treated as absent. Returns `"default"` with [`SenderSource::ShellUser`]
/// when nothing at all resolves, matching the pre-existing `current_user_id`
/// last-ditch literal.
// trace:BUG-1533 | ai:claude
pub fn resolve_sender(
    explicit: Option<&str>,
    agent_name: Option<&str>,
    aida_user: Option<&str>,
    session_role: Option<&str>,
    shell_user: Option<&str>,
) -> (String, SenderSource) {
    fn nonempty(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|s| !s.is_empty())
    }
    if let Some(v) = nonempty(explicit) {
        return (v.to_string(), SenderSource::Explicit);
    }
    if let Some(v) = nonempty(agent_name) {
        return (v.to_string(), SenderSource::AgentName);
    }
    if let Some(v) = nonempty(aida_user) {
        return (v.to_string(), SenderSource::AidaUser);
    }
    if let Some(v) = nonempty(session_role) {
        return (v.to_string(), SenderSource::SessionRole);
    }
    if let Some(v) = nonempty(shell_user) {
        return (v.to_string(), SenderSource::ShellUser);
    }
    ("default".to_string(), SenderSource::ShellUser)
}

/// Second-person words that bind to whoever is READING the body.
// trace:BUG-1534 | ai:claude
const SECOND_PERSON: &[&str] = &[
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
    "you're",
    "youre",
    "you've",
    "you'll",
    "you'd",
];

/// The distinct second-person words in `body`, lowercased, in first-seen
/// order. Empty when the body names no reader in the second person.
///
/// BUG-1534 criterion 3: "your point about X" identifies the RECIPIENT, not
/// the author, so a second-person body is only well-attributed when exactly
/// one seat reads it.
// trace:BUG-1534 | ai:claude
pub fn second_person_terms(body: &str) -> Vec<String> {
    let normalized = body.replace(['\u{2019}', '\u{2018}'], "'");
    let mut out: Vec<String> = Vec::new();
    for raw in normalized.split(|c: char| !(c.is_alphanumeric() || c == '\'')) {
        let word = raw.trim_matches('\'').to_lowercase();
        if SECOND_PERSON.contains(&word.as_str()) && !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

/// How far back a send looks for the same body already sent to another
/// recipient. The BUG-1534 instances were milliseconds to one second apart;
/// ten minutes also covers a seat that pastes the same body twice by hand.
// trace:BUG-1534 | ai:claude
pub const MULTICAST_WINDOW_MS: i64 = 10 * 60 * 1000;

fn normalize_body(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Refuse a second-person body that more than one seat will read.
///
/// BUG-1534: a body addressed as "you"/"your" and delivered to two seats
/// credits each reader with the other's claim — the pronoun binds to whoever
/// is reading. A rule ("name the author") failed on its own adopter within
/// forty minutes, so the check is a property of the SEND: it returns the
/// refusal reason when `body` is second person AND either `to` is a
/// broadcast, or `from` already sent the identical body to a DIFFERENT
/// recipient within [`MULTICAST_WINDOW_MS`] of `now_ms`. `None` means the
/// send is fine. Pure (no I/O) so both the CLI and MCP send paths share it.
// trace:BUG-1534 | ai:claude
pub fn second_person_multicast_refusal(
    existing: &[Message],
    from: &str,
    to: &Recipient,
    body: &str,
    now_ms: i64,
) -> Option<String> {
    second_person_refusal_with_visibility(existing, from, to, body, now_ms, |_| true)
}

// trace:STORY-4656 | ai:codex
pub fn second_person_refusal_with_visibility(
    existing: &[Message],
    from: &str,
    to: &Recipient,
    body: &str,
    now_ms: i64,
    visible: impl FnOnce(&Message) -> bool,
) -> Option<String> {
    let terms = second_person_terms(body);
    if terms.is_empty() {
        return None;
    }
    let words = terms
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(", ");
    if matches!(to, Recipient::Broadcast) {
        return Some(format!(
            "this body addresses its reader as {words} and is a broadcast, so every seat \
             reads the claim as addressed to itself"
        ));
    }
    let wanted = normalize_body(body);
    let sibling = existing.iter().find(|m| {
        !m.deleted
            && m.from == from
            && !same_recipient(&m.to, to)
            && (0..=MULTICAST_WINDOW_MS).contains(&(now_ms - m.timestamp))
            && normalize_body(&m.body) == wanted
    })?;
    let other = match &sibling.to {
        _ if !visible(sibling) => "another recipient".to_string(),
        Recipient::Agent(a) => format!("'{a}'"),
        Recipient::Broadcast => "'all'".to_string(),
    };
    Some(format!(
        "this body addresses its reader as {words} and the same body was already sent to \
         {other}, so each reader would take the other's claim as its own"
    ))
}

fn same_recipient(a: &Recipient, b: &Recipient) -> bool {
    match (a, b) {
        (Recipient::Agent(x), Recipient::Agent(y)) => x.trim().eq_ignore_ascii_case(y.trim()),
        (Recipient::Broadcast, Recipient::Broadcast) => true,
        _ => false,
    }
}

/// Render the sender, with the relayed claim's original author when there is
/// one: `via <from>, originally <relayed_from>`. Plain text (callers colour
/// it).
// trace:BUG-1534 | ai:claude
pub fn provenance_label(from: &str, relayed_from: Option<&str>) -> String {
    match relayed_from.map(str::trim).filter(|r| !r.is_empty()) {
        Some(orig) => format!("via {from}, originally {orig}"),
        None => from.to_string(),
    }
}

/// A message recipient: a specific agent, or every agent (broadcast).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "agent", rename_all = "snake_case")]
pub enum Recipient {
    Agent(String),
    Broadcast,
}

/// TASK-1766: whether `id` has the shape of an abbreviated or full git commit
/// SHA (7-40 hex chars with at least one digit), so `@6e5727ce3c` in comment
/// prose is never treated as a mention or recipient. Shape only.
// trace:TASK-1766 | ai:claude
pub fn looks_like_hex_sha(id: &str) -> bool {
    (7..=40).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && id.bytes().any(|b| b.is_ascii_digit())
}

/// BUG-2132: why `id` cannot be a direct-message recipient, or `None` when its
/// shape is acceptable. Rejects the shapes word-split arguments and stray
/// `@` tokens produced (`-include`, `33492`, `BUG-52`, `L4425`): an id that
/// starts with `-` (a flag), a bare number, an upper-case spec ID
/// (`^[A-Z]+-\d+$`), and a source line reference (`^L\d+$`). Agent ids and
/// seat names (`advisor`, `antigravity-implementer-1`,
/// `agy-reviewer-task1522`, `codex#748323`) are unaffected. Shape only; the
/// known-identity warning stays a separate, softer check.
// trace:BUG-2132 | ai:claude
pub fn recipient_id_rejection(id: &str) -> Option<String> {
    let id = id.trim();
    if id.is_empty() {
        return Some("the recipient id is empty".to_string());
    }
    if id.starts_with('-') {
        return Some(format!(
            "'{id}' starts with '-', so it looks like a command-line flag, not an agent id (quote the arguments)"
        ));
    }
    if id.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("'{id}' is a bare number, not an agent id"));
    }
    if let Some((prefix, number)) = id.split_once('-') {
        if !prefix.is_empty()
            && prefix.chars().all(|c| c.is_ascii_uppercase())
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
        {
            return Some(format!(
                "'{id}' is a spec ID, not an agent id — mention the spec in the body instead"
            ));
        }
    }
    if let Some(rest) = id.strip_prefix('L') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(format!(
                "'{id}' is a source line reference, not an agent id"
            ));
        }
    }
    None
}

/// The one canonical person address, `person:<name>` with the name trimmed
/// and lowercased, from `name` written with or without a `person:` prefix
/// (any case). `None` when the name is one [`recipient_id_rejection`]
/// refuses. Every sender and reader of person mail uses this spelling.
// trace:TASK-4015 | ai:claude
pub fn person_address(name: &str) -> Option<String> {
    let name = name.trim();
    let name = match name.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("person:") => &name[7..],
        _ => name,
    };
    let name = name.trim();
    if recipient_id_rejection(name).is_some() {
        return None;
    }
    Some(format!("person:{}", name.to_lowercase()))
}

/// The *interpreted intent* of a message (TASK-782): how the recipient should
/// treat it, an axis **orthogonal** to `urgent` (urgency is "how loud"; intent
/// is "what kind").
///
/// - `Fyi` — purely informational. Surface only; no action is expected.
/// - `Request` — asks the recipient to do or answer something. Actionable.
/// - `Handoff` — transfers a piece of work to the recipient. Actionable.
///
/// Defaults to `Fyi` so messages written before this field existed (and the
/// common informational case) deserialize unchanged — append-only and
/// non-breaking, the same pattern as `urgent`. Mail is **interpreted input,
/// not a command channel**: an actionable intent is a *recommendation* to act,
/// never an authenticated directive — see [`mail_disposition`].
/// trace:TASK-782 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    #[default]
    Fyi,
    Request,
    Handoff,
}

impl Intent {
    /// Parse a CLI/MCP intent token (case-insensitive); `None` if unrecognized.
    pub fn parse(s: &str) -> Option<Intent> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fyi" => Some(Intent::Fyi),
            "request" => Some(Intent::Request),
            "handoff" => Some(Intent::Handoff),
            _ => None,
        }
    }

    /// The lowercase token form (matches the serde rename and CLI input).
    pub fn as_str(&self) -> &'static str {
        match self {
            Intent::Fyi => "fyi",
            Intent::Request => "request",
            Intent::Handoff => "handoff",
        }
    }

    /// Does this intent expect the recipient to act, versus purely inform?
    /// `request` / `handoff` are actionable; `fyi` is not.
    pub fn is_actionable(&self) -> bool {
        matches!(self, Intent::Request | Intent::Handoff)
    }
}

/// Project policy for how an agent treats *actionable* received mail
/// (TASK-782, the act-vs-prompt knob; configured under `[mailbox] act_on_mail`).
/// The safe default is [`ActOnMail::SurfaceAndRecommend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActOnMail {
    /// Interactive sessions: surface the message and recommend an action, but
    /// never auto-act — the human (or the agent at the keyboard) decides.
    #[default]
    SurfaceAndRecommend,
    /// Headless sessions: route actionable mail through the implementer →
    /// advisor → human escalation cascade rather than acting on it blindly.
    EscalatePerCascade,
}

impl ActOnMail {
    /// Parse a config token (case-insensitive, accepts `-` or `_`); `None` if
    /// unrecognized so callers can fall back to the default.
    pub fn parse(s: &str) -> Option<ActOnMail> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "surface-and-recommend" => Some(ActOnMail::SurfaceAndRecommend),
            "escalate-per-cascade" => Some(ActOnMail::EscalatePerCascade),
            _ => None,
        }
    }
}

/// What the read pipeline should do with a received message, given its intent
/// and the project's [`ActOnMail`] policy (TASK-782). This encodes the integrity
/// floor in the type system: the strongest disposition is *escalate* — never
/// "auto-execute blindly". `Fyi` always merely surfaces; an actionable message
/// surfaces-and-recommends in interactive sessions and escalates-per-cascade in
/// headless ones. Bounded-safe auto-action (if any) is the caller's judgment
/// layered on top of this; ambiguous or destructive actions always surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailDisposition {
    /// Inform only — no action expected (every `fyi`).
    Surface,
    /// Surface the message and recommend an action; do not auto-act.
    SurfaceAndRecommend,
    /// Route the actionable message through the escalation cascade.
    EscalatePerCascade,
}

/// Decide a received message's disposition from its `intent` and the project
/// `policy`. Pure and total — the act-vs-prompt seam the read surface calls so
/// the policy is interpreted in exactly one place. trace:TASK-782 | ai:claude
pub fn mail_disposition(intent: Intent, policy: ActOnMail) -> MailDisposition {
    if !intent.is_actionable() {
        return MailDisposition::Surface;
    }
    match policy {
        ActOnMail::SurfaceAndRecommend => MailDisposition::SurfaceAndRecommend,
        ActOnMail::EscalatePerCascade => MailDisposition::EscalatePerCascade,
    }
}

/// One append-only inter-agent message. `id` is a time-ordered unique id
/// (uuid7 / HLC at the write boundary); `timestamp` is an epoch-millis stamp
/// passed in by the writer (kept out of this pure module so it has no clock
/// dependency). `thread_id` groups a conversation; `in_reply_to` chains replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub thread_id: String,
    pub from: String,
    pub to: Recipient,
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    pub body: String,
    /// Optional explicit subject. Older messages derive their display subject
    /// from the first non-empty body line.
    // trace:BUG-1231 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Light urgency flag (STORY-539): `true` marks an out-of-band escalation /
    /// "stop" that should be surfaced (e.g. statusline nag) instead of sitting
    /// unseen in a purely-chronological inbox. Defaults to `false`, so messages
    /// written before this field existed (and the common informational case)
    /// deserialize unchanged — append-only, non-breaking. Deliberately a single
    /// bool, not a priority scheme: this is a lightweight channel.
    /// trace:STORY-539 | ai:claude
    #[serde(default)]
    pub urgent: bool,
    /// Interpreted intent (TASK-782): `fyi` (informational, surface only) vs
    /// `request` / `handoff` (actionable). Defaults to `fyi` for messages
    /// written before this field existed — append-only and non-breaking, the
    /// same pattern as `urgent`. Orthogonal to `urgent`: urgency is "how loud",
    /// intent is "what kind". trace:TASK-782 | ai:claude
    #[serde(default)]
    pub intent: Intent,
    /// Sender/operator withdrawal: visible as a tombstone, body hidden in
    /// normal views. Defaults false for older messages.
    // trace:STORY-583 | ai:codex
    #[serde(default)]
    pub retracted: bool,
    /// Sender/operator delete marker: suppresses the message from mailbox
    /// views and wins during local/canonical merge so sync cannot resurrect it.
    // trace:STORY-583 | ai:codex
    #[serde(default)]
    pub deleted: bool,
    /// Reader/operator archive marker: hide read/stale messages from the
    /// default inbox while preserving them for `--all` / `--archived` audit.
    // trace:TASK-1211 | ai:codex
    #[serde(default)]
    pub archived: bool,
    /// Which precedence tier resolved `from` at send time — see
    /// [`SenderSource`]. Defaults to `Legacy` for messages written before
    /// this field existed, so old records deserialize unchanged (append-only,
    /// non-breaking, same pattern as `urgent`/`intent`) and are never guessed
    /// into looking attributed.
    // trace:BUG-1533 | ai:claude
    #[serde(default)]
    pub from_source: SenderSource,
    /// The sender's active session role (`AIDA_SESSION_ROLE`, normalized),
    /// recorded alongside `from` when a seat's role was actually known at
    /// send time — not a forced default. `None` for messages sent with no
    /// role set, and for every message written before this field existed
    /// (`#[serde(default)]` makes those deserialize unchanged, append-only
    /// and non-breaking, same pattern as `from_source`). BUG-1592's AC2:
    /// BUG-1533 recorded the agent id via `from`/`from_source` but dropped
    /// the role half of "who sent this" — a bare agent id (e.g. an
    /// instance name) doesn't say which seat it was acting as.
    // trace:BUG-1592 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_role: Option<String>,
    /// The named seat the sender held (`AIDA_ROTATION_SEAT`), e.g.
    /// `integration`. A reply without `--to` goes to `seat:<from_seat>`
    /// first, so it reaches whichever session holds the seat after the
    /// sender rotated. Optional and skipped when `None`, like `from_role`.
    // trace:STORY-2745 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_seat: Option<String>,
    /// The sender's verified session address, when available.
    // trace:BUG-2839 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "decode_session_stamp")]
    pub from_session: Option<String>,
    /// The sender's vendor (`claude`, `codex`, ...) recorded at send time,
    /// so views can show it after the sender exits. A malformed value reads
    /// as `None` rather than hiding the message.
    // trace:STORY-2767 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "decode_vendor")]
    pub from_vendor: Option<String>,
    /// The seat whose claim this message RELAYS, when the sender is
    /// reproducing another seat's measurement, finding or argument rather
    /// than reporting its own. `None` means the sender asserts the body as
    /// its own (verified) content. Structured metadata, not prose, so the
    /// original author survives every hop and renders as "via <from>,
    /// originally <relayed_from>". `#[serde(default)]` keeps every older
    /// record deserializing unchanged — they are marked by absence, never
    /// retro-attributed.
    // trace:BUG-1534 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relayed_from: Option<String>,
}

fn decode_session_stamp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let serde_json::Value::String(stamp) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(None);
    };
    let valid = stamp.strip_prefix("session:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    Ok(valid.then_some(stamp))
}

// Only the verified shape is reserved, so a custom role such as `session:ops`
// stays an ordinary address. trace:BUG-2839 | ai:claude
pub fn is_session_key(key: &str) -> bool {
    let key = key.trim();
    key.get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("session:"))
        && key[8..].len() == 64
        && key[8..].bytes().all(|b| b.is_ascii_hexdigit())
}

impl Message {
    /// Is this message visible in `agent`'s inbox? Addressed to it directly or
    /// broadcast — but not its own sent messages (an agent doesn't inbox what
    /// it sent, including its own broadcasts).
    pub(crate) fn addressed_to(&self, agent: &str) -> bool {
        if self.deleted {
            return false;
        }
        if self.from == agent {
            return false;
        }
        match &self.to {
            Recipient::Agent(a) => a == agent,
            Recipient::Broadcast => !agent.starts_with("person:") && !is_session_key(agent),
        }
    }
}

/// An agent's inbox: messages addressed to it (directly or by broadcast),
/// excluding its own sent messages, ordered oldest-first (`timestamp`, then
/// `id` as a stable tiebreaker). trace:P3
pub fn inbox_for<'a>(agent: &str, messages: &'a [Message]) -> Vec<&'a Message> {
    let mut out: Vec<&Message> = messages.iter().filter(|m| m.addressed_to(agent)).collect();
    out.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    out
}

/// BUG-557: the thread a reply joins when sent `--in-reply-to <target>`: the
/// target message's own `thread_id`, or `None` when no message with that id is
/// known among `messages` (a dangling reference — the caller starts a fresh
/// thread and warns). Without this the send path ignored `--in-reply-to` and
/// every reply opened a new thread. trace:BUG-557 | ai:claude
pub fn reply_target_thread(target: &str, messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .find(|m| m.id == target)
        .map(|m| m.thread_id.clone())
}

/// All messages in a thread, ordered oldest-first. The whole conversation
/// (every participant), not filtered by recipient. trace:P3
pub fn thread<'a>(thread_id: &str, messages: &'a [Message]) -> Vec<&'a Message> {
    let mut out: Vec<&Message> = messages
        .iter()
        .filter(|m| m.thread_id == thread_id && !m.deleted)
        .collect();
    out.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Reconcile the two hybrid layers into one deduped view: the union of the
/// git-canonical durable record and the not-yet-digested local messages, keyed
/// by `id` (a message present in both — already digested but still local —
/// appears once). Canonical wins on an id collision (it is the durable record);
/// result is ordered oldest-first. This is the read-side of the hybrid model.
/// trace:P3
pub fn merge_dedup(local: &[Message], canonical: &[Message]) -> Vec<Message> {
    use std::collections::HashMap;
    let mut by_id: HashMap<&str, &Message> = HashMap::new();
    for m in local {
        by_id.insert(m.id.as_str(), m);
    }
    for m in canonical {
        match by_id.get(m.id.as_str()) {
            Some(existing) if message_state_rank(existing) > message_state_rank(m) => {}
            _ => {
                by_id.insert(m.id.as_str(), m);
            }
        }
    }
    let mut out: Vec<Message> = by_id.into_values().cloned().collect();
    out.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    out
}

// trace:STORY-583 | ai:codex
pub fn message_state_rank(m: &Message) -> u8 {
    if m.deleted {
        3
    } else if m.archived {
        2
    } else if m.retracted {
        1
    } else {
        0
    }
}

/// Messages shown by the default `aida mailbox inbox`: unread messages plus a
/// small newest-first tail of already-read, non-archived messages.
// trace:TASK-1211 | ai:codex
pub fn default_inbox_view(
    inbox: Vec<&Message>,
    read_watermark: Option<i64>,
    recent_read_tail: usize,
) -> Vec<&Message> {
    let mark = read_watermark.unwrap_or(i64::MIN);
    default_inbox_view_read_by(inbox, |m| m.timestamp <= mark, recent_read_tail)
}

/// [`default_inbox_view`] with read state from `is_read` (a watermark or a
/// per-ID receipt, STORY-1843).
// trace:STORY-1843 | ai:claude
pub fn default_inbox_view_read_by(
    inbox: Vec<&Message>,
    is_read: impl Fn(&Message) -> bool,
    recent_read_tail: usize,
) -> Vec<&Message> {
    let mut unread = Vec::new();
    let mut read = Vec::new();
    for m in inbox {
        if m.archived {
            continue;
        }
        if !is_read(m) {
            unread.push(m);
        } else {
            read.push(m);
        }
    }
    unread.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
    read.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
    read.truncate(recent_read_tail);
    unread.extend(read);
    unread
}

/// Archive candidates for a stale-read sweep. Unread, deleted, and already
/// archived messages are never selected.
// trace:TASK-1211 | ai:codex
pub fn archive_candidates(
    inbox: Vec<&Message>,
    read_watermark: Option<i64>,
    older_than_timestamp: i64,
) -> Vec<&Message> {
    let mark = read_watermark.unwrap_or(i64::MIN);
    let mut out: Vec<&Message> = inbox
        .into_iter()
        .filter(|m| {
            !m.archived && !m.deleted && m.timestamp <= mark && m.timestamp < older_than_timestamp
        })
        .collect();
    out.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    out
}

/// One row of the operator overview (`aida mailbox list`): an agent that has
/// mail waiting, with how much of it is unread / urgent-unread relative to that
/// agent's read-watermark. trace:STORY-539 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMailSummary {
    /// The recipient agent.
    pub agent: String,
    /// Total messages in this agent's inbox (direct + broadcast).
    pub total: usize,
    /// Messages still unread by this recipient.
    pub unread: usize,
    /// Of the unread, how many are flagged urgent.
    pub urgent_unread: usize,
    pub unread_ids: Vec<String>,
    pub urgent_ids: Vec<String>,
    /// Timestamp of the most recent message in the inbox (for sort + display).
    pub latest_ts: i64,
}

/// Count how many of `agent`'s inbox messages are unread — i.e. have a
/// timestamp strictly greater than `read_watermark` (the timestamp of the last
/// message the agent has seen; `None` = never read, so everything is unread).
/// Returns `(unread, urgent_unread)`. trace:STORY-539 | ai:claude
pub fn unread_counts(
    agent: &str,
    messages: &[Message],
    read_watermark: Option<i64>,
) -> (usize, usize) {
    let mark = read_watermark.unwrap_or(i64::MIN);
    let mut unread = 0usize;
    let mut urgent = 0usize;
    for m in inbox_for(agent, messages) {
        if m.archived {
            continue;
        }
        if m.timestamp > mark {
            unread += 1;
            if m.urgent {
                urgent += 1;
            }
        }
    }
    (unread, urgent)
}

/// Read-side latency facts for one mailbox identity. Ages are clamped at zero
/// so clock skew or a future-dated message never produces a negative warning.
// trace:TASK-1271 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MailboxLatency {
    pub unread: usize,
    pub oldest_unread_age_ms: Option<i64>,
}

/// Compute unread count and age of the oldest unread message at `now_ms`.
// trace:TASK-1271 | ai:codex
pub fn mailbox_latency(
    agent: &str,
    messages: &[Message],
    read_watermark: Option<i64>,
    now_ms: i64,
) -> MailboxLatency {
    let mark = read_watermark.unwrap_or(i64::MIN);
    let unread: Vec<&Message> = inbox_for(agent, messages)
        .into_iter()
        .filter(|m| !m.archived && m.timestamp > mark)
        .collect();
    MailboxLatency {
        unread: unread.len(),
        oldest_unread_age_ms: unread
            .iter()
            .map(|m| m.timestamp)
            .min()
            .map(|ts| now_ms.saturating_sub(ts).max(0)),
    }
}

pub fn mailbox_latency_warns(latency: &MailboxLatency, threshold_ms: i64) -> bool {
    latency
        .oldest_unread_age_ms
        .is_some_and(|age| age >= threshold_ms.max(0))
}

/// Build the operator overview across every agent that appears as a recipient.
/// `watermarks` maps an agent id to its read-watermark timestamp (absent = the
/// agent has read nothing). Broadcasts count toward every *known* recipient's
/// inbox, so the agent set is the union of explicit `Agent(..)` recipients and
/// the watermark keys (operators who have read at least once are "known"). The
/// rows are ordered most-recent-activity-first. trace:STORY-539 | ai:claude
pub fn agent_summaries(
    messages: &[Message],
    watermarks: &std::collections::HashMap<String, i64>,
) -> Vec<AgentMailSummary> {
    agent_summaries_for_agents(messages, watermarks, std::iter::empty::<&str>())
}

/// Build the operator overview, seeded with externally-known agents (for
/// example the role registry). Broadcasts are delivered lazily, so a known
/// agent with no materialized inbox still has pending broadcast mail.
// trace:BUG-513 | ai:codex
// trace:TASK-1766 | ai:antigravity
pub fn agent_summaries_for_agents<'a, I>(
    messages: &[Message],
    watermarks: &std::collections::HashMap<String, i64>,
    known_agents: I,
) -> Vec<AgentMailSummary>
where
    I: IntoIterator<Item = &'a str>,
{
    agent_summaries_read_by(messages, watermarks, known_agents, |agent, m| {
        m.timestamp <= watermarks.get(agent).copied().unwrap_or(i64::MIN)
    })
}

/// [`agent_summaries_for_agents`] with read state from `is_read(agent,
/// message)` (a watermark or a per-ID receipt, STORY-1843). `watermarks`
/// only seeds the known-agent set.
// trace:STORY-1843 | ai:claude
pub fn agent_summaries_read_by<'a, I>(
    messages: &[Message],
    watermarks: &std::collections::HashMap<String, i64>,
    known_agents: I,
    is_read: impl Fn(&str, &Message) -> bool,
) -> Vec<AgentMailSummary>
where
    I: IntoIterator<Item = &'a str>,
{
    use std::collections::BTreeSet;
    // Known agents = every explicit direct-recipient + every sender (so an
    // agent that has only ever sent still shows once it receives a broadcast)
    // + every agent with a recorded watermark + externally-known recipients.
    // Archived/deleted messages do not materialize a phantom recipient.
    let mut agents: BTreeSet<String> = BTreeSet::new();
    for m in messages {
        if m.deleted || m.archived {
            continue;
        }
        agents.insert(m.from.clone());
        if let Recipient::Agent(a) = &m.to {
            agents.insert(a.clone());
        }
    }
    for k in watermarks.keys() {
        agents.insert(k.clone());
    }
    for agent in known_agents {
        let trimmed = agent.trim();
        if !trimmed.is_empty() {
            agents.insert(trimmed.to_string());
        }
    }

    let mut out: Vec<AgentMailSummary> = Vec::new();
    for agent in agents {
        let inbox: Vec<&Message> = inbox_for(&agent, messages)
            .into_iter()
            .filter(|m| !m.archived)
            .collect();
        if inbox.is_empty() {
            continue; // only list agents that actually have mail waiting
        }
        let latest_ts = inbox.iter().map(|m| m.timestamp).max().unwrap_or(0);
        // inbox_for orders by timestamp, then ID. trace:STORY-4555 | ai:codex
        let unread_mail = inbox.iter().filter(|m| !is_read(&agent, m));
        let mut unread_ids = Vec::new();
        let mut urgent_ids = Vec::new();
        for m in unread_mail {
            unread_ids.push(m.id.clone());
            if m.urgent {
                urgent_ids.push(m.id.clone());
            }
        }
        out.push(AgentMailSummary {
            agent,
            total: inbox.len(),
            unread: unread_ids.len(),
            urgent_unread: urgent_ids.len(),
            unread_ids,
            urgent_ids,
            latest_ts,
        });
    }
    out.sort_by(|a, b| {
        b.latest_ts
            .cmp(&a.latest_ts)
            .then_with(|| a.agent.cmp(&b.agent))
    });
    out
}

// trace:BUG-679 | ai:claude
/// One dead-letter recipient (`aida mailbox list --stranded` / `aida doctor`):
/// a direct recipient string that has unread mail addressed to it but matches
/// no known role / registered agent — a misaddressed handoff no live identity
/// will ever read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrandedRecipient {
    /// The unrecognized recipient string (as addressed).
    pub recipient: String,
    /// Total non-deleted direct messages addressed to it.
    pub total: usize,
    /// Of those, how many are unread relative to the recipient's watermark.
    pub unread: usize,
    /// Timestamp of the most recent direct message (for sort + display).
    pub latest_ts: i64,
}

/// Dead-letter detection: recipients with UNREAD direct mail that match no
/// known identity. `is_known(recipient)` decides membership — the caller owns
/// the known-identity set (canonical roles + role files + registered agents)
/// and any case-folding. Only explicit `Recipient::Agent(..)` targets are
/// considered — a broadcast reaches everyone, so it can never be "stranded".
/// A recipient is listed only when it has at least one unread direct message,
/// so a fully-read misaddressed thread stops nagging. Ordered
/// most-recent-first. Pure over the mailbox + the known set (no I/O), so the
/// CLI surface and `aida doctor` compose over it without re-deriving the
/// classification.
// trace:BUG-679 | ai:claude
// trace:TASK-1766 | ai:antigravity
pub fn stranded_recipients<F>(
    messages: &[Message],
    watermarks: &std::collections::HashMap<String, i64>,
    is_known: F,
) -> Vec<StrandedRecipient>
where
    F: Fn(&str) -> bool,
{
    stranded_recipients_read_by(messages, is_known, |r, m| {
        m.timestamp <= watermarks.get(r).copied().unwrap_or(i64::MIN)
    })
}

/// [`stranded_recipients`] with read state from `is_read(recipient,
/// message)` (a watermark or a per-ID receipt, STORY-1843).
// trace:STORY-1843 | ai:claude
pub fn stranded_recipients_read_by<F>(
    messages: &[Message],
    is_known: F,
    is_read: impl Fn(&str, &Message) -> bool,
) -> Vec<StrandedRecipient>
where
    F: Fn(&str) -> bool,
{
    use std::collections::BTreeSet;
    // Distinct direct-recipient strings across all live (non-deleted, non-archived) mail.
    let mut recipients: BTreeSet<&str> = BTreeSet::new();
    for m in messages {
        if m.deleted || m.archived {
            continue;
        }
        if let Recipient::Agent(a) = &m.to {
            recipients.insert(a.as_str());
        }
    }
    let mut out: Vec<StrandedRecipient> = Vec::new();
    for r in recipients {
        if is_known(r) {
            continue;
        }
        // Direct messages addressed to this recipient (broadcasts excluded; a
        // recipient's own sends excluded to mirror `inbox_for` semantics).
        let direct: Vec<&Message> = messages
            .iter()
            .filter(|m| {
                !m.deleted
                    && !m.archived
                    && m.from != r
                    && matches!(&m.to, Recipient::Agent(a) if a == r)
            })
            .collect();
        if direct.is_empty() {
            continue;
        }
        let unread = direct.iter().filter(|m| !is_read(r, m)).count();
        if unread == 0 {
            continue; // read (even if by no live reader) — not a live dead-letter
        }
        let latest_ts = direct.iter().map(|m| m.timestamp).max().unwrap_or(0);
        out.push(StrandedRecipient {
            recipient: r.to_string(),
            total: direct.len(),
            unread,
            latest_ts,
        });
    }
    out.sort_by(|a, b| {
        b.latest_ts
            .cmp(&a.latest_ts)
            .then_with(|| a.recipient.cmp(&b.recipient))
    });
    out
}

/// The unread slice of one agent's inbox: messages strictly newer than its
/// read-watermark, oldest-first. `None` watermark = never read, so the whole
/// inbox is unread. Read side of the notice surface — pure so the CLI's
/// `mailbox notice` / `inbox --unread` and any hook compose over it without
/// re-deriving the watermark comparison. trace:STORY-585 | ai:claude
pub fn unread_inbox<'a>(
    agent: &str,
    messages: &'a [Message],
    read_watermark: Option<i64>,
) -> Vec<&'a Message> {
    let mark = read_watermark.unwrap_or(i64::MIN);
    inbox_for(agent, messages)
        .into_iter()
        .filter(|m| !m.archived && m.timestamp > mark)
        .collect()
}

/// One unread message, flattened for the agent-facing notice: who sent it, a
/// one-line subject (first non-empty body line, truncated), urgency, the
/// interpreted intent (so an agent can tell an FYI from an actionable
/// request/handoff at the notice level, not only after opening the inbox —
/// TASK-790), and the thread id to read the rest. trace:STORY-585 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeItem {
    pub id: String,
    pub from: String,
    pub thread_id: String,
    pub subject: String,
    pub urgent: bool,
    /// Interpreted intent (TASK-782): `fyi` vs `request` / `handoff`. The notice
    /// renderer surfaces only the actionable ones, matching `aida mailbox inbox`.
    // trace:TASK-790 | ai:claude
    pub intent: Intent,
}

/// A capped, identity-scoped unread summary for surfacing into an agent's
/// context (the `mailbox notice` verb the SessionStart / per-turn hook calls).
/// `total` is the full unread count across the resolved identities; `shown`
/// holds at most `cap` items (newest-last, like the inbox); `overflow` is how
/// many were elided so the notice can say "+N more". `urgent` counts urgent
/// unread across all of `total`. Empty (`total == 0`) when nothing is unread,
/// so the caller stays silent. trace:STORY-585 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeSummary {
    pub total: usize,
    pub urgent: usize,
    pub overflow: usize,
    pub shown: Vec<NoticeItem>,
}

impl NoticeSummary {
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Default cap on items rendered in a notice — keep the per-turn context
/// injection bounded; the footer points at `aida mailbox inbox` for the rest.
pub const NOTICE_DEFAULT_CAP: usize = 5;

/// Whether an optional mailbox subject contains visible content.
///
/// Keep this predicate shared across mailbox projections: compact notices and
/// expanded CLI rows render subjects differently, but blank subjects are
/// absent on every surface.
// trace:BUG-1575 | ai:codex
pub fn subject_is_present(subject: &Option<String>) -> bool {
    subject.as_deref().is_some_and(|s| !s.trim().is_empty())
}

/// Subject width for routing/inspection records (mail-backlog findings and
/// the logical mailbox inspection that feeds them).
// trace:TASK-b6b1278890774ef993d2ebc327862470-690 | ai:claude
pub const SUBJECT_MAX: usize = 80;

/// Explicit subject when present and non-blank, otherwise the first non-empty
/// line of `body`, trimmed and truncated to `max` chars (with an ellipsis when
/// cut). A retracted message has no readable body, so it renders as a
/// `[withdrawn]` placeholder.
// trace:STORY-585 trace:BUG-1462 | ai:codex
pub fn subject_line(m: &Message, max: usize) -> String {
    if m.retracted {
        return "[withdrawn]".to_string();
    }
    let first = subject_is_present(&m.subject)
        .then(|| {
            m.subject
                .as_deref()
                .expect("present subject requires Some")
                .trim()
        })
        .or_else(|| m.body.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("");
    let mut chars = first.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// The unread messages visible to the union of `identities`, deduped by id and
/// ordered oldest-first. A message is unread iff its timestamp is past the
/// watermark of *every* identity that can see it (equivalently, past the max),
/// so reading it as ANY of those identities clears it.
///
/// Split out of [`build_notice`] so a caller can count a NARROW scope (e.g. the
/// operator's own handle) and a WIDER one (the shared role / agent-type
/// inboxes the same session also reads) from the same rule and subtract the
/// overlap, instead of re-implementing the watermark fold.
// trace:BUG-767 | ai:claude
pub fn unread_for_identities<'a, 'm, I>(
    identities: I,
    messages: &'m [Message],
    watermarks: &std::collections::HashMap<String, i64>,
) -> Vec<&'m Message>
where
    I: IntoIterator<Item = &'a str>,
{
    use std::collections::HashMap;
    // For each message any identity can see, track the message and the HIGHEST
    // watermark among its viewing identities. Order-independent. A direct
    // message has one viewer (its recipient); a broadcast is viewed by every
    // identity.
    let mut by_id: HashMap<&str, (&Message, i64)> = HashMap::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for id in identities {
        let id = id.trim();
        if id.is_empty() || !seen_ids.insert(id.to_string()) {
            continue;
        }
        let mark = watermarks.get(id).copied().unwrap_or(i64::MIN);
        for m in inbox_for(id, messages) {
            by_id
                .entry(m.id.as_str())
                .and_modify(|(_, wm)| *wm = (*wm).max(mark))
                .or_insert((m, mark));
        }
    }
    let mut unread: Vec<&Message> = by_id
        .into_values()
        .filter(|(m, max_wm)| m.timestamp > *max_wm)
        .map(|(m, _)| m)
        .collect();
    unread.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    unread
}

/// Build the unread notice for the union of `identities` (e.g. the shell user
/// id plus the session role). Messages are deduped by id across identities (a
/// broadcast is in every identity's inbox but counts once), and each identity's
/// own watermark gates its unread set — a message is unread if it is past the
/// watermark of *any* identity that can see it. Ordered oldest-first; `shown`
/// keeps the newest `cap`. trace:STORY-585 | ai:claude
pub fn build_notice<'a, I>(
    identities: I,
    messages: &[Message],
    watermarks: &std::collections::HashMap<String, i64>,
    cap: usize,
) -> NoticeSummary
where
    I: IntoIterator<Item = &'a str>,
{
    let unread = unread_for_identities(identities, messages, watermarks);

    let total = unread.len();
    let urgent = unread.iter().filter(|m| m.urgent).count();
    let overflow = total.saturating_sub(cap);
    let shown = unread
        .iter()
        .skip(overflow) // keep the newest `cap`
        .map(|m| NoticeItem {
            id: m.id.clone(),
            from: m.from.clone(),
            thread_id: m.thread_id.clone(),
            subject: subject_line(m, 60),
            urgent: m.urgent,
            // trace:TASK-790 | ai:claude
            intent: m.intent,
        })
        .collect();
    NoticeSummary {
        total,
        urgent,
        overflow,
        shown,
    }
}

// ── Local mailbox file I/O (the fast `.aida/mailbox/` layer) ─────────────────
//
// The hybrid mailbox's LOCAL layer is one JSON file per message under
// `<project_root>/.aida/mailbox/`. The CLI (`aida-cli::mailbox_store`) and the
// REST server (`aida-web`) are both writers of this layer — e.g. an
// assignment notification fires from `aida assign` AND from
// `PUT /api/v2/requirements/:id/assignee`. `aida-web` has its own copy
// of this crate. Only the on-disk formats are shared, so changes here do
// not automatically reach the web server. trace:STORY-650 | ai:claude

/// The local mailbox directory: `<project_root>/.aida/mailbox/`.
pub fn local_mailbox_dir(project_root: &Path) -> PathBuf {
    project_root.join(".aida").join("mailbox")
}

/// First line of the manifest file that replaces a retired legacy mailbox
/// directory. An old binary's `create_dir_all`/`read_dir` fails on the file;
/// a binary that knows the marker refuses with the upgrade instruction.
// trace:STORY-1843 | ai:claude
pub const MAILBOX_LAYOUT_MANIFEST_MARKER: &str = "# aida-mailbox-layout-manifest";

/// The mailbox layout this build reads and writes.
// trace:STORY-1843 | ai:claude
pub const SUPPORTED_MAILBOX_LAYOUT: u32 = 1;

/// Refuse a mailbox directory path that holds a layout manifest for a newer
/// layout (or any other non-directory), before anything is read or written.
/// Absent and ordinary directories pass.
// trace:STORY-1843 | ai:claude
pub fn mailbox_dir_guard(dir: &Path) -> std::io::Result<()> {
    use std::io::Read as _;
    // Follows symlinks: a mailbox linked to a real directory is ordinary.
    let meta = match std::fs::metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        return Ok(());
    }
    let mut head = String::new();
    if meta.is_file() {
        std::fs::File::open(dir)?
            .take(4096)
            .read_to_string(&mut head)
            .ok();
    }
    if !head.starts_with(MAILBOX_LAYOUT_MANIFEST_MARKER) {
        return Err(std::io::Error::other(format!(
            "mailbox path {} is not a directory",
            dir.display()
        )));
    }
    let layout = head
        .lines()
        .filter_map(|line| line.trim().strip_prefix("layout"))
        .filter_map(|rest| rest.trim().strip_prefix('='))
        .find_map(|v| v.trim().parse::<u32>().ok());
    if layout.is_some_and(|v| v <= SUPPORTED_MAILBOX_LAYOUT) {
        return Err(std::io::Error::other(format!(
            "mailbox path {} holds a layout manifest for a layout this build already uses; \
             the manifest is damaged — restore the mailbox directory from its backup ref",
            dir.display()
        )));
    }
    Err(std::io::Error::other(format!(
        "mailbox at {} was migrated to layout {}; this aida build supports layout {} only \
         and refuses to read or write it. Upgrade aida on this clone first (see \
         \"Mailbox layout upgrade order\" in docs/cli/06-roles-sessions.md)",
        dir.display(),
        layout.map_or_else(|| "(unknown)".to_string(), |v| v.to_string()),
        SUPPORTED_MAILBOX_LAYOUT,
    )))
}

/// Neutralize an id into a safe filename component (path separators, etc.).
/// Mirrors the CLI's `mailbox_store::sanitize_id`. trace:STORY-650 | ai:claude
fn sanitize_id(id: &str) -> String {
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

fn decode_vendor<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(serde_json::Value::deserialize(d)?
        .as_str()
        .map(str::to_owned))
}

pub(crate) const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

/// Encode a mail file, dropping the optional stamp if the file exceeds the read cap.
// trace:BUG-2839 | ai:codex
pub fn encode_message_file(msg: &Message) -> serde_json::Result<String> {
    let json = serde_json::to_string_pretty(msg)?;
    // trace:STORY-2767 | ai:claude
    if json.len() as u64 > MAX_MESSAGE_BYTES && msg.from_vendor.is_some() {
        let compact = serde_json::to_string(msg)?;
        if compact.len() as u64 <= MAX_MESSAGE_BYTES {
            return Ok(compact);
        }
        let mut without_vendor = msg.clone();
        without_vendor.from_vendor = None;
        return encode_message_file(&without_vendor);
    }
    if json.len() as u64 > MAX_MESSAGE_BYTES && msg.from_session.is_some() {
        let mut unstamped = msg.clone();
        unstamped.from_session = None;
        return serde_json::to_string_pretty(&unstamped);
    }
    Ok(json)
}

/// Append one message to the LOCAL layer (`<project_root>/.aida/mailbox/`),
/// written atomically and named by id. Append-only: ids are unique, so this
/// never clobbers an existing message. trace:STORY-650 | ai:claude
pub fn write_local_message(project_root: &Path, msg: &Message) -> std::io::Result<()> {
    write_local_message_with_deliveries(project_root, msg, None)
}

/// Write a local notice while an interactive child owns the terminal.
// trace:TASK-HOME-2146 | ai:codex
pub fn write_local_message_quiet(project_root: &Path, msg: &Message) -> std::io::Result<()> {
    #[cfg(all(unix, feature = "native"))]
    return crate::mailbox_lifecycle::without_local_writer_warnings(|| {
        write_local_message(project_root, msg)
    });
    #[cfg(not(all(unix, feature = "native")))]
    write_local_message(project_root, msg)
}

/// [`write_local_message`] plus the message's delivery sidecar (slice D1),
/// written first under the same admission so the message is never visible
/// without its ownership. A sidecar for another message is refused.
// trace:STORY-1843 | ai:claude
pub fn write_local_message_with_deliveries(
    project_root: &Path,
    msg: &Message,
    deliveries: Option<&crate::mailbox_delivery::DeliverySidecar>,
) -> std::io::Result<()> {
    if deliveries.is_some_and(|d| d.message_id != msg.id) {
        return Err(std::io::Error::other(
            "delivery sidecar names a different message",
        ));
    }
    let dir = local_mailbox_dir(project_root);
    mailbox_dir_guard(&dir)?; // trace:STORY-1843 | ai:claude
    ensure_local_mailbox_dir(project_root)?;
    let path = dir.join(format!("{}.json", sanitize_id(&msg.id)));
    // Every written message carries a real epoch-millis time: a writer that
    // left it unset is stamped now, one that wrote seconds is scaled.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok());
    let timestamp = normalize_timestamp(Some(msg.timestamp), now_ms);
    let stamped;
    let msg = if timestamp == msg.timestamp {
        msg
    } else {
        stamped = Message {
            timestamp,
            ..msg.clone()
        };
        &stamped
    };
    let json = encode_message_file(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    // Admit before writing so a retiring source refuses the write instead of
    // losing it; the permit row is removed once the file is in place. Only a
    // fenced or retired source refuses: an anchor that cannot be established
    // leaves delivery exactly as it was.
    // trace:STORY-1843 | ai:claude
    #[cfg(all(unix, feature = "native"))]
    let coverage = crate::mailbox_lifecycle::cover_local_write(project_root)?;
    if let Some(sidecar) = deliveries {
        crate::mailbox_delivery::write_sidecar(project_root, sidecar)?;
    }
    // trace:BUG-2921 | ai:claude
    crate::write_atomic_mode(&path, json.as_bytes(), MAIL_FILE_MODE)?;
    // The message is written; a row left behind is reaped once this process
    // is proven dead, so a failed release must not report the write failed.
    #[cfg(all(unix, feature = "native"))]
    if let crate::mailbox_lifecycle::AdmissionCoverage::Admitted(permit) = coverage {
        let _ = permit.complete();
    }
    Ok(())
}

/// Mode of every file AIDA writes into a mailbox, whatever the umask: the
/// reader refuses a world-writable file, and only the owner reads mail.
// trace:BUG-2921 | ai:claude
pub const MAIL_FILE_MODE: u32 = 0o600;

/// Builder for a directory that holds mail: mode 0755 at most, which the
/// umask can only tighten. A directory that exists keeps its mode.
// trace:BUG-2921 | ai:claude
pub fn mail_dir_builder() -> std::fs::DirBuilder {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o755);
    builder
}

/// Create the LOCAL mailbox directory if it is absent. Where mail retention
/// runs, a new directory is born with its creation nonce, so a mailbox
/// recreated on a reused inode is a new source.
// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
pub fn ensure_local_mailbox_dir(project_root: &Path) -> std::io::Result<()> {
    let dir = local_mailbox_dir(project_root);
    #[cfg(all(unix, feature = "native"))]
    return crate::mailbox_lifecycle::create_mailbox_dir(&dir);
    #[cfg(not(all(unix, feature = "native")))]
    mail_dir_builder().recursive(true).create(&dir)
}

/// Read every message in the LOCAL layer (`<project_root>/.aida/mailbox/`).
/// Files that fail to parse are skipped defensively — a half-written or
/// hand-mangled file must not sink the whole inbox (mirrors the CLI's
/// private `mailbox_store::read_local_messages`). Symmetric counterpart to
/// [`write_local_message`], exposed here so a caller that doesn't want to
/// shell out to `aida` (the TUI cockpit's mail source, STORY-701) can read
/// the fast layer directly and compose it with the pure [`unread_inbox`].
/// Empty (not an error) when the directory doesn't exist yet.
// trace:STORY-701 | ai:claude
pub fn read_local_messages(project_root: &Path) -> std::io::Result<Vec<Message>> {
    let dir = local_mailbox_dir(project_root);
    mailbox_dir_guard(&dir)?; // trace:STORY-1843 | ai:claude
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if let Ok(msg) = parse_message_file(&path, &bytes) {
            out.push(msg);
        }
    }
    Ok(out)
}

/// Lower and upper bounds of an epoch-SECONDS value that a writer put in the
/// epoch-millis `timestamp` field: 2001-09-09 .. 5138 in seconds, which as
/// millis would be 1970-01-12 .. 1973-03-03 — no real message is from then.
/// Small values (tests use 1, 10, 42) stay as written.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
const SECONDS_SCALE: std::ops::Range<i64> = 1_000_000_000..100_000_000_000;

/// Epoch millis for a message timestamp as written: a seconds-scale value is
/// scaled to millis, a missing one (`None`, or not positive) takes
/// `fallback_ms`, and with no fallback stays `0` — the "unknown time" that
/// [`timestamp_is_known`] reports and renderers show as such, never the epoch.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
pub fn normalize_timestamp(ts: Option<i64>, fallback_ms: Option<i64>) -> i64 {
    match ts {
        Some(ts) if SECONDS_SCALE.contains(&ts) => ts * 1000,
        Some(ts) if ts > 0 => ts,
        _ => fallback_ms.filter(|ms| *ms > 0).unwrap_or(0),
    }
}

/// Whether a (normalized) message timestamp names a real time. A message whose
/// time could not be recovered carries `0` and renders as "unknown time".
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
pub fn timestamp_is_known(ts: i64) -> bool {
    ts > 0
}

/// Parse one message file. A `timestamp` that is missing or `null` falls back
/// to the file's mtime, and a seconds-scale one is read as seconds, so a
/// message a writer failed to stamp neither drops out of the inbox nor sorts
/// and renders as 1970.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
pub fn parse_message_file(path: &Path, bytes: &[u8]) -> serde_json::Result<Message> {
    let mut value: serde_json::Value = serde_json::from_slice(bytes)?;
    normalize_message_value(&mut value, || {
        std::fs::metadata(path).ok().and_then(|m| mtime_millis(&m))
    });
    serde_json::from_value(value)
}

/// A file's mtime in epoch millis.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
pub fn mtime_millis(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

/// The `timestamp` a message file carries as written (`None` when absent,
/// `null`, or not an integer).
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
pub fn written_timestamp(value: &serde_json::Value) -> Option<i64> {
    value.get("timestamp").and_then(serde_json::Value::as_i64)
}

/// Whether a written timestamp is already a real epoch-millis time, so the
/// file needs no stamp: absent, non-positive, and seconds-scale values do.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
pub fn timestamp_is_stamped(written: Option<i64>) -> bool {
    written.is_some_and(|ts| ts > 0 && !SECONDS_SCALE.contains(&ts))
}

/// Normalize the `timestamp` of a parsed message value in place (see
/// [`normalize_timestamp`]); `fallback_ms` is consulted only when the
/// message carries no time. The one normalizer every message reader uses.
// trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
pub fn normalize_message_value(
    value: &mut serde_json::Value,
    fallback_ms: impl FnOnce() -> Option<i64>,
) {
    let written = written_timestamp(value);
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let fallback = if written.is_some_and(|ts| ts > 0) {
        None
    } else {
        fallback_ms()
    };
    obj.insert(
        "timestamp".into(),
        normalize_timestamp(written, fallback).into(),
    );
}

/// Read one agent's LOCAL read-watermark (epoch millis of the newest message
/// it has seen), or `None` if it has never read. Mirrors the path convention
/// the CLI's private `mailbox_store::read_watermark` uses
/// (`<project_root>/.aida/mailbox/.read/<sanitized-agent>.txt`); exposed here
/// so a direct-fs reader (the TUI cockpit, STORY-701) can compute
/// [`unread_inbox`] without shelling out to `aida`. Read-only — never
/// advances the watermark.
// trace:STORY-701 | ai:claude
pub fn read_local_watermark(project_root: &Path, agent: &str) -> Option<i64> {
    let path = local_mailbox_dir(project_root)
        .join(".read")
        .join(format!("{}.txt", sanitize_id(agent)));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:BUG-2132 | ai:claude
    #[test]
    fn recipient_id_rejection_refuses_junk_shapes() {
        for junk in [
            "-include", "--to", "33492", "BUG-52", "EPIC-20", "SPEC-7", "L4425", "L4448", "",
        ] {
            assert!(
                recipient_id_rejection(junk).is_some(),
                "'{junk}' must be refused"
            );
        }
    }

    // trace:BUG-2132 | ai:claude
    #[test]
    fn recipient_id_rejection_keeps_agent_ids_and_seats() {
        for ok in [
            "advisor",
            "integrator",
            "implementer",
            "agy-reviewer-task1522",
            "antigravity-implementer-1",
            "implementer-1",
            "codex#748323",
            "joe.mooney",
            "fixer-2136",
            "L",
            "Lisa",
        ] {
            assert_eq!(recipient_id_rejection(ok), None, "'{ok}' must be accepted");
        }
    }

    // trace:BUG-1575 | ai:codex
    #[test]
    fn subject_presence_rejects_empty_and_whitespace_only_values() {
        assert!(!subject_is_present(&None));
        assert!(!subject_is_present(&Some(String::new())));
        assert!(!subject_is_present(&Some("   \t".into())));
        assert!(subject_is_present(&Some(" subject ".into())));
    }

    fn msg(id: &str, thread: &str, from: &str, to: Recipient, ts: i64) -> Message {
        Message {
            subject: None,
            id: id.to_string(),
            thread_id: thread.to_string(),
            from: from.to_string(),
            to,
            timestamp: ts,
            in_reply_to: None,
            body: format!("body-{id}"),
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
        }
    }

    fn urgent_msg(id: &str, thread: &str, from: &str, to: Recipient, ts: i64) -> Message {
        Message {
            urgent: true,
            ..msg(id, thread, from, to, ts)
        }
    }

    /// BUG-557: a reply `--in-reply-to <orig>` resolves to the original's
    /// thread (so the exchange chains), and a dangling reference resolves to
    /// `None` so the caller can start a fresh thread.
    #[test]
    fn reply_target_thread_resolves_original_thread_or_none() {
        let msgs = vec![
            msg(
                "orig",
                "thread-A",
                "alice",
                Recipient::Agent("bob".into()),
                10,
            ),
            msg(
                "other",
                "thread-B",
                "carol",
                Recipient::Agent("bob".into()),
                20,
            ),
        ];
        // Reply to "orig" joins its thread, not a new one.
        assert_eq!(
            reply_target_thread("orig", &msgs),
            Some("thread-A".to_string())
        );
        // A reply to a message in another thread joins THAT thread.
        assert_eq!(
            reply_target_thread("other", &msgs),
            Some("thread-B".to_string())
        );
        // Dangling --in-reply-to → None (caller starts a fresh thread + warns).
        assert_eq!(reply_target_thread("does-not-exist", &msgs), None);
    }

    #[test]
    fn inbox_for_returns_direct_and_broadcast_excluding_own() {
        let msgs = vec![
            msg("1", "t", "codex", Recipient::Agent("claude".into()), 10),
            msg("2", "t", "agy", Recipient::Broadcast, 20),
            msg("3", "t", "claude", Recipient::Agent("codex".into()), 30), // claude sent
            msg("4", "t", "claude", Recipient::Broadcast, 40),             // claude's own broadcast
            msg("5", "t", "codex", Recipient::Agent("agy".into()), 50),    // to someone else
        ];
        let ids: Vec<&str> = inbox_for("claude", &msgs)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["1", "2"],
            "direct-to-claude + broadcast, not own-sent, not to-others"
        );
    }

    #[test]
    fn inbox_is_ordered_oldest_first() {
        let msgs = vec![
            msg("b", "t", "x", Recipient::Broadcast, 200),
            msg("a", "t", "x", Recipient::Broadcast, 100),
        ];
        let ids: Vec<&str> = inbox_for("claude", &msgs)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[test]
    fn thread_returns_whole_conversation_ordered() {
        let msgs = vec![
            msg("3", "T1", "claude", Recipient::Agent("codex".into()), 30),
            msg("1", "T1", "codex", Recipient::Agent("claude".into()), 10),
            msg("9", "T2", "agy", Recipient::Broadcast, 5), // other thread
            msg("2", "T1", "claude", Recipient::Agent("codex".into()), 20),
        ];
        let ids: Vec<&str> = thread("T1", &msgs).iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["1", "2", "3"],
            "T1 only, oldest-first; T2 excluded"
        );
    }

    #[test]
    fn broadcast_appears_in_every_inbox() {
        let msgs = vec![msg("1", "t", "codex", Recipient::Broadcast, 10)];
        for agent in ["claude", "agy", "antigravity"] {
            assert_eq!(
                inbox_for(agent, &msgs).len(),
                1,
                "{agent} should see the broadcast"
            );
        }
        // ...but not the sender.
        assert_eq!(inbox_for("codex", &msgs).len(), 0);
    }

    #[test]
    fn merge_dedup_unions_by_id_no_double_count() {
        let shared = msg("1", "t", "codex", Recipient::Broadcast, 10);
        let local = vec![
            shared.clone(),
            msg("2", "t", "agy", Recipient::Broadcast, 20), // local-only (not yet digested)
        ];
        let canonical = vec![
            shared,                                           // same id in both
            msg("0", "t", "claude", Recipient::Broadcast, 5), // canonical-only history
        ];
        let merged = merge_dedup(&local, &canonical);
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["0", "1", "2"],
            "union by id, deduped, oldest-first"
        );
    }

    // trace:STORY-643 | ai:claude
    #[test]
    fn merge_dedup_surfaces_a_canonical_message_addressed_to_an_identity() {
        // The auto-sync receive side: a foreign message exists ONLY in the
        // canonical layer (another clone published it; we pulled it down). With
        // an empty local layer, merge_dedup + inbox_for must still surface it to
        // its addressee — this is what makes a pulled message visible without a
        // manual digest. A broadcast must likewise reach a clone that never sent
        // or received locally.
        let local: Vec<Message> = Vec::new();
        let canonical = vec![
            msg("direct", "t", "alice", Recipient::Agent("bob".into()), 10),
            msg("bcast", "t", "alice", Recipient::Broadcast, 20),
        ];
        let merged = merge_dedup(&local, &canonical);
        let bob_inbox: Vec<&str> = inbox_for("bob", &merged)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(
            bob_inbox,
            vec!["direct", "bcast"],
            "canonical-only direct + broadcast reach bob after a pull"
        );
        // A third clone (never the recipient of the direct) still sees the broadcast.
        let carol_inbox: Vec<&str> = inbox_for("carol", &merged)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(carol_inbox, vec!["bcast"], "broadcast reaches carol too");
    }

    #[test]
    fn recipient_serde_roundtrips() {
        for r in [Recipient::Agent("claude".into()), Recipient::Broadcast] {
            let s = serde_json::to_string(&r).unwrap();
            let back: Recipient = serde_json::from_str(&s).unwrap();
            assert_eq!(r, back);
        }
    }

    #[test]
    fn message_without_urgent_field_deserializes_as_not_urgent() {
        // A message JSON written before the urgent field existed (no `urgent`
        // key) must round-trip as not-urgent — append-only, non-breaking.
        let legacy = r#"{
            "id":"m1","thread_id":"t","from":"codex",
            "to":{"kind":"broadcast"},"timestamp":10,"body":"hi"
        }"#;
        let m: Message = serde_json::from_str(legacy).unwrap();
        assert!(!m.urgent, "absent urgent field defaults to false");
        assert!(!m.retracted, "absent retracted field defaults to false");
        assert!(!m.deleted, "absent deleted field defaults to false");
        assert!(!m.archived, "absent archived field defaults to false");
        assert_eq!(m.intent, Intent::Fyi, "absent intent field defaults to fyi");
    }

    // trace:TASK-782 | ai:claude
    #[test]
    fn intent_parses_and_round_trips_through_snake_case() {
        assert_eq!(Intent::parse("fyi"), Some(Intent::Fyi));
        assert_eq!(Intent::parse("REQUEST"), Some(Intent::Request));
        assert_eq!(Intent::parse(" Handoff "), Some(Intent::Handoff));
        assert_eq!(Intent::parse("nope"), None);
        for i in [Intent::Fyi, Intent::Request, Intent::Handoff] {
            let s = serde_json::to_string(&i).unwrap();
            assert_eq!(s, format!("\"{}\"", i.as_str()));
            assert_eq!(serde_json::from_str::<Intent>(&s).unwrap(), i);
            assert_eq!(Intent::parse(i.as_str()), Some(i));
        }
        assert!(!Intent::Fyi.is_actionable());
        assert!(Intent::Request.is_actionable());
        assert!(Intent::Handoff.is_actionable());
    }

    // trace:TASK-782 | ai:claude
    #[test]
    fn mail_disposition_keeps_integrity_floor_fyi_never_acts() {
        // FYI only ever surfaces, regardless of policy.
        for policy in [
            ActOnMail::SurfaceAndRecommend,
            ActOnMail::EscalatePerCascade,
        ] {
            assert_eq!(
                mail_disposition(Intent::Fyi, policy),
                MailDisposition::Surface
            );
        }
        // Actionable mail follows the policy; the strongest disposition is
        // escalate — never blind auto-execution.
        assert_eq!(
            mail_disposition(Intent::Request, ActOnMail::SurfaceAndRecommend),
            MailDisposition::SurfaceAndRecommend
        );
        assert_eq!(
            mail_disposition(Intent::Handoff, ActOnMail::EscalatePerCascade),
            MailDisposition::EscalatePerCascade
        );
    }

    // trace:TASK-782 | ai:claude
    #[test]
    fn act_on_mail_parses_and_defaults_safe() {
        assert_eq!(ActOnMail::default(), ActOnMail::SurfaceAndRecommend);
        assert_eq!(
            ActOnMail::parse("surface-and-recommend"),
            Some(ActOnMail::SurfaceAndRecommend)
        );
        assert_eq!(
            ActOnMail::parse("escalate_per_cascade"),
            Some(ActOnMail::EscalatePerCascade)
        );
        assert_eq!(ActOnMail::parse("bogus"), None);
    }

    // trace:STORY-583 | ai:codex
    #[test]
    fn merge_dedup_tombstone_and_delete_markers_win_over_regular_message() {
        let original = msg("1", "t", "codex", Recipient::Agent("claude".into()), 10);
        let retracted = Message {
            retracted: true,
            body: String::new(),
            ..original.clone()
        };
        let deleted = Message {
            deleted: true,
            body: String::new(),
            ..original.clone()
        };
        let archived = Message {
            archived: true,
            body: String::new(),
            ..original.clone()
        };

        let merged = merge_dedup(
            std::slice::from_ref(&retracted),
            std::slice::from_ref(&original),
        );
        assert!(merged[0].retracted);
        assert!(!merged[0].deleted);

        let merged = merge_dedup(
            std::slice::from_ref(&original),
            std::slice::from_ref(&archived),
        );
        assert!(merged[0].archived);

        let merged = merge_dedup(
            std::slice::from_ref(&original),
            std::slice::from_ref(&deleted),
        );
        assert!(merged[0].deleted);
        assert!(inbox_for("claude", &merged).is_empty());
        assert!(thread("t", &merged).is_empty());
    }

    // trace:TASK-1211 | ai:codex
    #[test]
    fn default_inbox_view_shows_unread_plus_recent_read_tail_newest_first() {
        let mut msgs = vec![
            msg("r1", "t", "codex", Recipient::Agent("claude".into()), 10),
            msg("r2", "t", "codex", Recipient::Agent("claude".into()), 20),
            msg("r3", "t", "codex", Recipient::Agent("claude".into()), 30),
            msg("u1", "t", "codex", Recipient::Agent("claude".into()), 40),
            msg("u2", "t", "codex", Recipient::Agent("claude".into()), 50),
        ];
        msgs[1].archived = true;

        let shown = default_inbox_view(inbox_for("claude", &msgs), Some(30), 2);
        let ids: Vec<&str> = shown.iter().map(|m| m.id.as_str()).collect();

        assert_eq!(ids, vec!["u2", "u1", "r3", "r1"]);
    }

    // trace:TASK-1211 | ai:codex
    #[test]
    fn archive_candidates_include_only_old_read_live_messages() {
        let mut msgs = vec![
            msg(
                "old-read",
                "t",
                "codex",
                Recipient::Agent("claude".into()),
                10,
            ),
            msg(
                "recent-read",
                "t",
                "codex",
                Recipient::Agent("claude".into()),
                25,
            ),
            msg(
                "unread",
                "t",
                "codex",
                Recipient::Agent("claude".into()),
                40,
            ),
            msg(
                "archived",
                "t",
                "codex",
                Recipient::Agent("claude".into()),
                5,
            ),
        ];
        msgs[3].archived = true;

        let candidates = archive_candidates(inbox_for("claude", &msgs), Some(30), 20);
        let ids: Vec<&str> = candidates.iter().map(|m| m.id.as_str()).collect();

        assert_eq!(ids, vec!["old-read"]);
    }

    #[test]
    fn unread_counts_splits_unread_and_urgent_by_watermark() {
        let msgs = vec![
            msg("1", "t", "codex", Recipient::Agent("claude".into()), 10),
            urgent_msg("2", "t", "agy", Recipient::Broadcast, 20),
            msg("3", "t", "codex", Recipient::Agent("claude".into()), 30),
        ];
        // Read up to ts=10: messages 2 (urgent) and 3 are unread.
        let (unread, urgent) = unread_counts("claude", &msgs, Some(10));
        assert_eq!((unread, urgent), (2, 1));
        // Never read: all three unread, one urgent.
        let (unread, urgent) = unread_counts("claude", &msgs, None);
        assert_eq!((unread, urgent), (3, 1));
        // Caught up: nothing unread.
        let (unread, urgent) = unread_counts("claude", &msgs, Some(30));
        assert_eq!((unread, urgent), (0, 0));
    }

    #[test]
    fn latency_uses_oldest_unread_and_threshold() {
        let msgs = vec![
            msg("old", "t", "a", Recipient::Agent("claude".into()), 1_000),
            msg("new", "t", "a", Recipient::Agent("claude".into()), 4_000),
        ];
        let latency = mailbox_latency("claude", &msgs, Some(500), 10_000);
        assert_eq!(latency.unread, 2);
        assert_eq!(latency.oldest_unread_age_ms, Some(9_000));
        assert!(mailbox_latency_warns(&latency, 9_000));
        assert!(!mailbox_latency_warns(&latency, 9_001));
        let quiet = mailbox_latency("claude", &msgs, Some(4_000), 10_000);
        assert_eq!(quiet.oldest_unread_age_ms, None);
        assert!(!mailbox_latency_warns(&quiet, 0));
    }

    #[test]
    fn agent_summaries_lists_agents_with_mail_ordered_by_recency() {
        let msgs = vec![
            msg("1", "t", "codex", Recipient::Agent("claude".into()), 10),
            urgent_msg("2", "t", "claude", Recipient::Agent("codex".into()), 50),
            msg("3", "t", "agy", Recipient::Broadcast, 30),
        ];
        let mut wm = std::collections::HashMap::new();
        wm.insert("claude".to_string(), 10i64); // claude read msg 1 but not the broadcast
        let rows = agent_summaries(&msgs, &wm);
        // codex (latest 50) first, then claude (broadcast at 30), then agy
        // (only inbox is... agy sent the broadcast so excludes own; agy has no
        // inbox → not listed).
        let agents: Vec<&str> = rows.iter().map(|r| r.agent.as_str()).collect();
        assert_eq!(agents, vec!["codex", "claude"]);

        let codex = &rows[0];
        assert_eq!(codex.agent, "codex");
        assert_eq!(codex.total, 2); // broadcast(30) + direct urgent(50)
        assert_eq!(codex.unread, 2); // no watermark for codex
        assert_eq!(codex.urgent_unread, 1);

        let claude = &rows[1];
        assert_eq!(claude.total, 2); // direct(10) + broadcast(30)
        assert_eq!(claude.unread, 1); // only the broadcast(30) is past the wm(10)
        assert_eq!(claude.urgent_unread, 0);
    }

    #[test]
    fn agent_summaries_skips_agents_with_empty_inbox() {
        // An agent that has only sent (no inbound) is not listed.
        let msgs = vec![msg(
            "1",
            "t",
            "codex",
            Recipient::Agent("claude".into()),
            10,
        )];
        let wm = std::collections::HashMap::new();
        let rows = agent_summaries(&msgs, &wm);
        let agents: Vec<&str> = rows.iter().map(|r| r.agent.as_str()).collect();
        assert_eq!(agents, vec!["claude"], "only the recipient is listed");
    }

    // trace:BUG-513 | ai:codex
    #[test]
    fn agent_summaries_for_agents_lists_broadcasts_for_unmaterialized_known_inboxes() {
        let msgs = vec![msg("1", "t", "codex", Recipient::Broadcast, 10)];
        let wm = std::collections::HashMap::new();
        let rows = agent_summaries_for_agents(&msgs, &wm, ["advisor"]);
        let agents: Vec<&str> = rows.iter().map(|r| r.agent.as_str()).collect();

        assert_eq!(agents, vec!["advisor"]);
        assert_eq!(rows[0].total, 1);
        assert_eq!(rows[0].unread, 1);
    }

    // ── BUG-679: dead-letter detection ───────────────────────────────────

    #[test]
    fn stranded_recipients_flags_only_unknown_unread_direct_recipients() {
        let msgs = vec![
            // Unknown recipient with unread direct mail → stranded.
            msg("1", "t1", "advisor", Recipient::Agent("bob".into()), 10),
            msg("2", "t2", "advisor", Recipient::Agent("bob".into()), 20),
            // Known recipient with unread direct mail → NOT stranded.
            msg(
                "3",
                "t3",
                "advisor",
                Recipient::Agent("implementer".into()),
                30,
            ),
            // Broadcast → never stranded (reaches everyone).
            msg("4", "t4", "advisor", Recipient::Broadcast, 40),
        ];
        let wm = std::collections::HashMap::new();
        let known: std::collections::HashSet<&str> =
            ["advisor", "implementer", "reviewer", "integrator"]
                .into_iter()
                .collect();
        let rows = stranded_recipients(&msgs, &wm, |r| known.contains(r));
        let names: Vec<&str> = rows.iter().map(|s| s.recipient.as_str()).collect();
        assert_eq!(names, vec!["bob"], "only the unknown recipient is stranded");
        assert_eq!(rows[0].total, 2);
        assert_eq!(rows[0].unread, 2);
        assert_eq!(rows[0].latest_ts, 20);
    }

    #[test]
    fn stranded_recipients_excludes_fully_read_and_deleted_mail() {
        let msgs = vec![
            msg("1", "t1", "advisor", Recipient::Agent("ghost".into()), 10),
            msg("2", "t2", "advisor", Recipient::Agent("ghost".into()), 20),
            Message {
                deleted: true,
                ..msg("3", "t3", "advisor", Recipient::Agent("gone".into()), 30)
            },
        ];
        // ghost has read everything (watermark past its newest) → not stranded.
        let mut wm = std::collections::HashMap::new();
        wm.insert("ghost".to_string(), 20i64);
        let none_known = |_: &str| false;
        let rows = stranded_recipients(&msgs, &wm, none_known);
        assert!(
            rows.is_empty(),
            "fully-read + deleted-only recipients are not stranded, got {rows:?}"
        );
    }

    // ── STORY-585: the notice/read half ──────────────────────────────────

    #[test]
    fn unread_inbox_filters_strictly_past_the_watermark() {
        let msgs = vec![
            msg("a", "t", "codex", Recipient::Agent("claude".into()), 10),
            msg("b", "t", "agy", Recipient::Broadcast, 20),
            msg("c", "t", "codex", Recipient::Agent("claude".into()), 30),
        ];
        // Read up to ts=20 → only c (30) is unread; b (20) is NOT (strictly >).
        let unread: Vec<&str> = unread_inbox("claude", &msgs, Some(20))
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(unread, vec!["c"]);
        // Never read → everything, oldest-first.
        let all: Vec<&str> = unread_inbox("claude", &msgs, None)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(all, vec!["a", "b", "c"]);
    }

    #[test]
    fn build_notice_counts_urgent_and_caps_with_overflow() {
        let msgs = vec![
            msg("1", "t", "x", Recipient::Agent("claude".into()), 10),
            urgent_msg("2", "t", "x", Recipient::Agent("claude".into()), 20),
            msg("3", "t", "x", Recipient::Agent("claude".into()), 30),
            msg("4", "t", "x", Recipient::Agent("claude".into()), 40),
        ];
        let wm = std::collections::HashMap::new();
        let n = build_notice(["claude"], &msgs, &wm, 2);
        assert_eq!(n.total, 4);
        assert_eq!(n.urgent, 1);
        assert_eq!(n.overflow, 2);
        // Keeps the NEWEST 2.
        let shown: Vec<&str> = n.shown.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(shown, vec!["3", "4"]);
    }

    #[test]
    fn build_notice_dedups_broadcast_across_identities_and_uses_max_watermark() {
        // A broadcast both identities see; joe has read it, advisor has not.
        // Reading as EITHER clears it → not unread (past the max watermark).
        let msgs = vec![msg("b", "t", "codex", Recipient::Broadcast, 50)];
        let mut wm = std::collections::HashMap::new();
        wm.insert("joe".to_string(), 99i64); // joe read past it
        wm.insert("advisor".to_string(), 10i64); // advisor has not
        let n = build_notice(["joe", "advisor"], &msgs, &wm, 5);
        assert!(
            n.is_empty(),
            "a broadcast read by any identity is not unread"
        );

        // Neither has read it → unread once (deduped), not twice.
        let wm2 = std::collections::HashMap::new();
        let n2 = build_notice(["joe", "advisor"], &msgs, &wm2, 5);
        assert_eq!(n2.total, 1);
    }

    #[test]
    fn build_notice_surfaces_role_addressed_mail_invisible_to_the_shell_user() {
        // A `--to advisor` handoff: shell user "joe" never sees it, but the
        // session is the advisor — the notice must surface it (the STORY-569
        // handoff case). trace:STORY-585
        let msgs = vec![msg(
            "h",
            "t",
            "implementer",
            Recipient::Agent("advisor".into()),
            10,
        )];
        let wm = std::collections::HashMap::new();
        let joe_only = build_notice(["joe"], &msgs, &wm, 5);
        assert!(joe_only.is_empty(), "not in the shell user's inbox");
        let with_role = build_notice(["joe", "advisor"], &msgs, &wm, 5);
        assert_eq!(with_role.total, 1);
        assert_eq!(with_role.shown[0].from, "implementer");
    }

    #[test]
    fn build_notice_subject_is_first_nonempty_body_line_truncated() {
        let mut m = msg("1", "t", "x", Recipient::Broadcast, 10);
        m.body = "\n  PR ready for review on STORY-585 — please look at the diff and the resolved-design block\nsecond line".to_string();
        let wm = std::collections::HashMap::new();
        let n = build_notice(["claude"], &[m], &wm, 5);
        let subj = &n.shown[0].subject;
        assert!(subj.starts_with("PR ready for review"));
        assert!(subj.ends_with('…'), "long subject is truncated: {subj}");
        assert!(!subj.contains('\n'));
    }

    // trace:BUG-1231 | ai:codex
    #[test]
    fn build_notice_prefers_explicit_subject_over_body_first_line() {
        let mut m = msg("1", "t", "codex", Recipient::Agent("claude".into()), 10);
        m.subject = Some("Explicit subject".into());
        m.body = "different first body line\nmore".into();
        let n = build_notice(["claude"], &[m], &std::collections::HashMap::new(), 5);
        assert_eq!(n.shown[0].subject, "Explicit subject");
    }

    // ── STORY-701: direct-fs local reads (no `aida` shell-out) ────────────

    // STORY-1843: a retired legacy mailbox path holds a manifest file. The
    // pre-manifest writer sequence fails on it, the guarded writer refuses
    // with the upgrade instruction, and neither writes anything.
    // trace:STORY-1843 | ai:claude
    #[test]
    fn layout_manifest_refuses_legacy_writers_and_readers_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let aida = root.join(".aida");
        std::fs::create_dir_all(&aida).unwrap();
        let manifest = local_mailbox_dir(root);
        let body = format!(
            "{MAILBOX_LAYOUT_MANIFEST_MARKER}\nlayout = 2\narchived = \".aida/mailbox.v1\"\n"
        );
        std::fs::write(&manifest, &body).unwrap();
        let listing = || {
            let mut names: Vec<_> = std::fs::read_dir(&aida)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let before = listing();

        // What an unguarded (older) build does before writing a message.
        assert!(std::fs::create_dir_all(&manifest).is_err());
        assert!(std::fs::read_dir(&manifest).is_err());

        let msg = msg("m1", "t1", "codex", Recipient::Agent("claude".into()), 10);
        let error = write_local_message(root, &msg).unwrap_err().to_string();
        assert!(error.contains("migrated to layout 2"), "{error}");
        assert!(error.contains("Upgrade aida"), "{error}");
        let error = read_local_messages(root).unwrap_err().to_string();
        assert!(error.contains("migrated to layout 2"), "{error}");

        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), body);
        assert_eq!(listing(), before);
    }

    // trace:STORY-1843 | ai:claude
    #[test]
    fn mailbox_dir_guard_passes_absent_and_real_dirs_and_refuses_stray_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mailbox");
        assert!(mailbox_dir_guard(&dir).is_ok());
        std::fs::create_dir(&dir).unwrap();
        assert!(mailbox_dir_guard(&dir).is_ok());
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(&dir, &linked).unwrap();
        assert!(
            mailbox_dir_guard(&linked).is_ok(),
            "symlink to a dir passes"
        );
        let stray = tmp.path().join("stray");
        std::fs::write(&stray, "not a manifest").unwrap();
        let error = mailbox_dir_guard(&stray).unwrap_err().to_string();
        assert!(error.contains("is not a directory"), "{error}");
        let damaged = tmp.path().join("damaged");
        std::fs::write(
            &damaged,
            format!("{MAILBOX_LAYOUT_MANIFEST_MARKER}\nlayout = 1\n"),
        )
        .unwrap();
        let error = mailbox_dir_guard(&damaged).unwrap_err().to_string();
        assert!(error.contains("damaged"), "{error}");
        let to_manifest = tmp.path().join("to-manifest");
        let manifest = tmp.path().join("manifest");
        std::fs::write(
            &manifest,
            format!("{MAILBOX_LAYOUT_MANIFEST_MARKER}\nlayout = 2\n"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&manifest, &to_manifest).unwrap();
        let error = mailbox_dir_guard(&to_manifest).unwrap_err().to_string();
        assert!(error.contains("migrated to layout 2"), "{error}");
    }

    #[test]
    fn read_local_messages_roundtrips_written_messages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_local_message(
            root,
            &msg("m1", "t1", "codex", Recipient::Agent("claude".into()), 10),
        )
        .unwrap();
        write_local_message(root, &msg("m2", "t2", "agy", Recipient::Broadcast, 20)).unwrap();
        let mut ids: Vec<String> = read_local_messages(root)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["m1".to_string(), "m2".to_string()]);
    }

    /// A message with no timestamp (absent or `null`) is still read, dated by
    /// its file mtime rather than the epoch; a seconds-scale one (the
    /// review-watch writer's old unit) reads as that time, not 1970-01-21.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
    #[test]
    fn read_local_messages_dates_unstamped_and_seconds_scale_messages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_local_message(
            root,
            &msg(
                "anchor",
                "t",
                "codex",
                Recipient::Agent("claude".into()),
                10,
            ),
        )
        .unwrap();
        let mailbox_dir = local_mailbox_dir(root);
        let mut json =
            serde_json::to_value(msg("x", "t", "a", Recipient::Agent("b".into()), 1)).unwrap();
        for (id, ts) in [
            ("absent", None),
            ("null", Some(serde_json::Value::Null)),
            ("seconds", Some(1_793_050_232.into())),
        ] {
            let obj = json.as_object_mut().unwrap();
            obj.insert("id".into(), id.into());
            match ts {
                Some(ts) => obj.insert("timestamp".into(), ts),
                None => obj.remove("timestamp"),
            };
            std::fs::write(
                mailbox_dir.join(format!("{id}.json")),
                serde_json::to_vec(&json).unwrap(),
            )
            .unwrap();
        }
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            - 60_000;
        let msgs = read_local_messages(root).unwrap();
        let ts = |id: &str| msgs.iter().find(|m| m.id == id).unwrap().timestamp;
        assert_eq!(msgs.len(), 4, "no unstamped message drops out");
        assert!(
            ts("absent") >= before,
            "absent timestamp falls back to mtime"
        );
        assert!(ts("null") >= before, "null timestamp falls back to mtime");
        assert_eq!(ts("seconds"), 1_793_050_232_000);
        assert_eq!(ts("anchor"), 10, "small test stamps stay as written");
    }

    /// Writers always stamp: an unset timestamp is filled at write time and
    /// a seconds-scale one is written as millis.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
    #[test]
    fn write_local_message_stamps_unset_and_seconds_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let to = || Recipient::Agent("b".into());
        write_local_message(root, &msg("unset", "t", "a", to(), 0)).unwrap();
        write_local_message(root, &msg("seconds", "t", "a", to(), 1_793_050_232)).unwrap();
        let raw = |id: &str| -> serde_json::Value {
            let path = local_mailbox_dir(root).join(format!("{id}.json"));
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        assert!(raw("unset")["timestamp"].as_i64().unwrap() > 1_700_000_000_000);
        assert_eq!(raw("seconds")["timestamp"], 1_793_050_232_000_i64);
    }

    #[test]
    fn normalize_timestamp_leaves_unknown_without_fallback() {
        assert_eq!(normalize_timestamp(None, None), 0);
        assert!(!timestamp_is_known(normalize_timestamp(Some(-5), None)));
        assert_eq!(normalize_timestamp(None, Some(7)), 7);
        assert_eq!(
            normalize_timestamp(Some(1_793_050_232_000), Some(7)),
            1_793_050_232_000
        );
    }

    #[test]
    fn read_local_messages_empty_when_dir_absent() {
        let dir = tempfile::tempdir().unwrap();
        // Never written to — the `.aida/mailbox/` dir doesn't exist yet.
        assert!(read_local_messages(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn read_local_messages_skips_unparseable_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_local_message(
            root,
            &msg("good", "t", "codex", Recipient::Agent("claude".into()), 10),
        )
        .unwrap();
        let mailbox_dir = local_mailbox_dir(root);
        std::fs::write(mailbox_dir.join("garbage.json"), b"not json").unwrap();
        std::fs::write(mailbox_dir.join("ignored.txt"), b"not even json ext").unwrap();
        let msgs = read_local_messages(root).unwrap();
        assert_eq!(
            msgs.len(),
            1,
            "the unparseable + non-.json files are skipped"
        );
        assert_eq!(msgs[0].id, "good");
    }

    #[test]
    fn read_local_watermark_roundtrips_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            read_local_watermark(root, "claude"),
            None,
            "never read → None"
        );
        let marker_dir = local_mailbox_dir(root).join(".read");
        std::fs::create_dir_all(&marker_dir).unwrap();
        std::fs::write(marker_dir.join("claude.txt"), b"12345").unwrap();
        assert_eq!(read_local_watermark(root, "claude"), Some(12345));
    }

    #[test]
    fn read_local_watermark_sanitizes_the_agent_id_for_the_filename() {
        // Mirrors sanitize_id: path separators / odd chars fold to '_'.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let marker_dir = local_mailbox_dir(root).join(".read");
        std::fs::create_dir_all(&marker_dir).unwrap();
        std::fs::write(marker_dir.join("weird_agent.txt"), b"99").unwrap();
        assert_eq!(read_local_watermark(root, "weird/agent"), Some(99));
    }

    // ── BUG-1533: mail sender identity resolution ───────────────────────────

    #[test]
    fn resolve_sender_prefers_explicit_over_every_env_tier() {
        let (from, source) = resolve_sender(
            Some("explicit-name"),
            Some("agent-name"),
            Some("aida-user"),
            Some("advisor"),
            Some("joe"),
        );
        assert_eq!(from, "explicit-name");
        assert_eq!(source, SenderSource::Explicit);
    }

    #[test]
    fn resolve_sender_prefers_agent_name_over_aida_user_and_role() {
        // BUG-1533 acceptance #6: a launched agent already carries
        // AIDA_AGENT_NAME, so it gets a stable mail identity without ever
        // needing to set AIDA_USER (which would re-key the BUG-89 queue).
        let (from, source) = resolve_sender(
            None,
            Some("claude-product-1"),
            Some("joe"),
            Some("advisor"),
            Some("joe"),
        );
        assert_eq!(from, "claude-product-1");
        assert_eq!(source, SenderSource::AgentName);
    }

    #[test]
    fn resolve_sender_prefers_aida_user_over_session_role() {
        let (from, source) =
            resolve_sender(None, None, Some("joe.mooney"), Some("advisor"), Some("joe"));
        assert_eq!(from, "joe.mooney");
        assert_eq!(source, SenderSource::AidaUser);
    }

    #[test]
    fn resolve_sender_falls_back_to_session_role_before_shell_user() {
        let (from, source) = resolve_sender(None, None, None, Some("advisor"), Some("joe"));
        assert_eq!(from, "advisor");
        assert_eq!(source, SenderSource::SessionRole);
    }

    #[test]
    fn resolve_sender_falls_back_to_shell_user_only_last_and_flags_it() {
        // The exact BUG-1533 collapse case: no agent name, no AIDA_USER, no
        // role — only the shell user is left, and it must be flagged, not
        // silently treated as an attributed seat.
        let (from, source) = resolve_sender(None, None, None, None, Some("joe"));
        assert_eq!(from, "joe");
        assert_eq!(source, SenderSource::ShellUser);
        assert!(!source.is_attributed());
    }

    #[test]
    fn resolve_sender_uses_default_literal_when_nothing_resolves() {
        let (from, source) = resolve_sender(None, None, None, None, None);
        assert_eq!(from, "default");
        assert_eq!(source, SenderSource::ShellUser);
    }

    #[test]
    fn resolve_sender_treats_blank_env_values_as_absent() {
        // A set-but-empty env var must not win over a lower, real tier.
        let (from, source) =
            resolve_sender(Some(""), Some("  "), None, Some("advisor"), Some("joe"));
        assert_eq!(from, "advisor");
        assert_eq!(source, SenderSource::SessionRole);
    }

    #[test]
    fn two_seats_sharing_a_shell_user_produce_distinguishable_envelopes() {
        // BUG-1533 acceptance #4: two seats sending from the same shell user
        // (both USER=joe) must be distinguishable in the envelope once each
        // carries its own stable identity source.
        let (product_from, product_source) =
            resolve_sender(None, Some("claude-product-1"), None, None, Some("joe"));
        let (advisor_from, advisor_source) =
            resolve_sender(None, None, None, Some("advisor"), Some("joe"));
        assert_ne!(product_from, advisor_from);
        assert_eq!(product_source, SenderSource::AgentName);
        assert_eq!(advisor_source, SenderSource::SessionRole);
    }

    #[test]
    fn one_seat_resolves_to_one_envelope_identity_across_a_session() {
        // BUG-1533 acceptance #4 addendum: the SAME seat's env (fixed
        // AIDA_AGENT_NAME across every send in the session) must resolve to
        // the SAME envelope identity every time — no split across `from`
        // strings the way the advisor's mail split across `joe` and
        // `advisor` before this fix.
        let seat_env = (
            None,
            Some("claude-advisor-1"),
            Some("joe"),
            Some("advisor"),
            Some("joe"),
        );
        let first = resolve_sender(seat_env.0, seat_env.1, seat_env.2, seat_env.3, seat_env.4);
        let second = resolve_sender(seat_env.0, seat_env.1, seat_env.2, seat_env.3, seat_env.4);
        assert_eq!(first, second);
    }

    #[test]
    fn legacy_message_without_from_source_field_deserializes_as_legacy() {
        // Acceptance #5: existing records are left as they are — a message
        // JSON written before this field existed must not be guessed into
        // looking attributed on read.
        let json = serde_json::json!({
            "id": "m1",
            "thread_id": "m1",
            "from": "joe",
            "to": {"kind": "broadcast"},
            "timestamp": 10,
            "body": "hi",
        });
        let m: Message = serde_json::from_value(json).unwrap();
        assert_eq!(m.from_source, SenderSource::Legacy);
        assert!(!m.from_source.is_attributed());
        // trace:BUG-1592 | ai:claude — `from_role` is append-only too: a
        // pre-existing record with no such field must deserialize to `None`,
        // not a guessed role.
        assert_eq!(m.from_role, None);
    }

    // trace:STORY-2767 | ai:claude
    #[test]
    fn story_2767_vendor_keeps_sender_source_contract_and_fits_read_cap() {
        let token: SenderSource = serde_json::from_str("\"agent_name\"").unwrap();
        assert_eq!(token, SenderSource::AgentName);
        let old = r#"{"id":"m","thread_id":"m","from":"a","to":{"kind":"broadcast"},
            "timestamp":1,"body":"hi","from_source":"agent_name"}"#;
        let m: Message = serde_json::from_str(old).unwrap();
        assert_eq!(
            (m.from_source, m.from_vendor),
            (SenderSource::AgentName, None)
        );
        let mut m = msg("m", "m", "a", Recipient::Broadcast, 1);
        m.from_session = Some(format!("session:{}", "a".repeat(64)));
        let pretty = serde_json::to_string_pretty(&m).unwrap().len() as u64;
        m.body = "x".repeat((MAX_MESSAGE_BYTES - pretty - 10) as usize);
        m.from_vendor = Some("codex".into());
        let file = encode_message_file(&m).unwrap();
        assert!(file.len() as u64 <= MAX_MESSAGE_BYTES);
        let back: Message = serde_json::from_str(&file).unwrap();
        assert_eq!(back.from_vendor.as_deref(), Some("codex"));
        assert_eq!(back.from_session, m.from_session);
    }

    // trace:BUG-1592 | ai:claude
    #[test]
    fn from_role_round_trips_and_is_omitted_when_absent() {
        let mut m = msg(
            "m1",
            "m1",
            "claude-impl-7",
            Recipient::Agent("bob".into()),
            10,
        );
        m.from_role = Some("advisor".to_string());
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["from_role"], serde_json::json!("advisor"));
        let back: Message = serde_json::from_value(json).unwrap();
        assert_eq!(back.from_role.as_deref(), Some("advisor"));

        // `None` is omitted entirely (not serialized as `null`), matching
        // `from_source`'s established append-only shape.
        m.from_role = None;
        let json = serde_json::to_value(&m).unwrap();
        assert!(
            json.get("from_role").is_none(),
            "from_role must be OMITTED when absent, not written as null: {json:?}"
        );
    }

    // ---- BUG-1534: relayed-claim provenance + second-person multicast ----

    fn body_msg(from: &str, to: Recipient, ts: i64, body: &str) -> Message {
        let mut m = msg(&format!("m{ts}"), "t", from, to, ts);
        m.body = body.to_string();
        m
    }

    #[test]
    fn second_person_terms_detects_reader_pronouns_only() {
        // trace:BUG-1534 | ai:claude
        assert_eq!(
            second_person_terms("YOUR tally is right and you\u{2019}re correct"),
            vec!["your".to_string(), "you're".to_string()]
        );
        assert!(second_person_terms("claude-reviewer-1's tally is right; young yoke").is_empty());
    }

    #[test]
    fn second_person_body_sent_to_a_second_recipient_is_refused() {
        // trace:BUG-1534 | ai:claude — instance 3: same body, 336 ms apart.
        let body = "YOUR TALLY IS RIGHT";
        let prior = vec![body_msg(
            "claude-product-1",
            Recipient::Agent("claude-reviewer-1".into()),
            1_789_968_757_820,
            body,
        )];
        let reason = second_person_multicast_refusal(
            &prior,
            "claude-product-1",
            &Recipient::Agent("advisor".into()),
            "  YOUR TALLY\nIS RIGHT ",
            1_789_968_758_156,
        )
        .expect("second recipient of a second-person body must be refused");
        assert!(reason.contains("claude-reviewer-1"), "{reason}");
    }

    #[test]
    fn multicast_guard_allows_named_attribution_single_recipient_and_other_senders() {
        // trace:BUG-1534 | ai:claude
        let now = 1_000_000;
        let prior = vec![body_msg(
            "a",
            Recipient::Agent("b".into()),
            now - 10,
            "your tally",
        )];
        // Same recipient again (a resend) is not a multicast.
        assert!(second_person_multicast_refusal(
            &prior,
            "a",
            &Recipient::Agent("B".into()),
            "your tally",
            now
        )
        .is_none());
        // A different sender's identical body is not this sender's multicast.
        assert!(second_person_multicast_refusal(
            &prior,
            "z",
            &Recipient::Agent("c".into()),
            "your tally",
            now
        )
        .is_none());
        // The attributed form passes to a second recipient.
        let named = vec![body_msg(
            "a",
            Recipient::Agent("b".into()),
            now - 10,
            "b's tally is right",
        )];
        assert!(second_person_multicast_refusal(
            &named,
            "a",
            &Recipient::Agent("c".into()),
            "b's tally is right",
            now
        )
        .is_none());
        // Outside the window the earlier send no longer counts.
        let old = vec![body_msg(
            "a",
            Recipient::Agent("b".into()),
            now - MULTICAST_WINDOW_MS - 1,
            "your tally",
        )];
        assert!(second_person_multicast_refusal(
            &old,
            "a",
            &Recipient::Agent("c".into()),
            "your tally",
            now
        )
        .is_none());
    }

    #[test]
    fn second_person_broadcast_is_refused() {
        // trace:BUG-1534 | ai:claude
        assert!(second_person_multicast_refusal(
            &[],
            "a",
            &Recipient::Broadcast,
            "your c9 is right",
            1
        )
        .is_some());
        assert!(second_person_multicast_refusal(
            &[],
            "a",
            &Recipient::Broadcast,
            "reviewer's c9 is right",
            1
        )
        .is_none());
    }

    #[test]
    fn relayed_from_round_trips_and_legacy_records_stay_unmarked() {
        // trace:BUG-1534 | ai:claude
        let mut m = msg(
            "r1",
            "t",
            "claude-product-1",
            Recipient::Agent("advisor".into()),
            1,
        );
        m.relayed_from = Some("claude-reviewer-1".into());
        let json = serde_json::to_string(&m).unwrap();
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back.relayed_from.as_deref(), Some("claude-reviewer-1"));
        assert_eq!(
            provenance_label(&back.from, back.relayed_from.as_deref()),
            "via claude-product-1, originally claude-reviewer-1"
        );
        // A record written before the field existed is NOT retro-attributed.
        let legacy = json.replace(",\"relayed_from\":\"claude-reviewer-1\"", "");
        assert!(!legacy.contains("relayed_from"));
        let old: Message = serde_json::from_str(&legacy).unwrap();
        assert_eq!(old.relayed_from, None);
        assert_eq!(provenance_label(&old.from, None), "claude-product-1");
    }
}
