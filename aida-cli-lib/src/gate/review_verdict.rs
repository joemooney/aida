//! Review verdicts as first-class, queryable state — the substrate behind the
//! `aida queue done` review gate.
//!
//! # Why this exists
//!
//! A reviewer used to record "changes requested" as PROSE: a comment on the
//! spec (or on a PR) naming the reviewed commit and the blocking defects.
//! Prose is not a gate. A later implementer session merged the exact rejected
//! commit, marked the spec Done, and nothing in the tooling objected — the
//! three blocking defects shipped.
//!
//! The fix is the smallest structure that lets a gate *read* the verdict:
//! per-spec JSON at `.aida/review-verdicts/<SPEC>.json` carrying
//!
//!   - `verdict`   — the verdict word (approved / request-changes / rejected / waiting)
//!   - `reviewed_sha` — the commit the reviewer actually looked at
//!   - `reviewed_branch` / `recorded_at` / `summary` — context for humans
//!   - `findings` — concrete reviewer findings for rework handoff
//!
//! That file already existed (the `/aida-review` skill writes it via
//! `AIDA_REVIEW_VERDICT_FILE`); this module adds the sha + timestamp stamp,
//! a merge-preserving writer, a reader, and the two PURE decisions the gate
//! needs — [`classify_tip_relation`] and [`queue_done_verdict_gate`] — so the
//! whole policy is unit-testable with no git, no filesystem, and no reviewer.
//!
//! This is deliberately NOT a general review subsystem: no threads, no
//! per-file comments, no history. One current verdict per spec, enough to
//! answer "may this spec be marked done?".
// mandate-gate
//
// trace:BUG-775 | ai:claude

use std::path::{Path, PathBuf};

/// Validate and collect an interactive child's original verdict on the protected
/// floor. The caller must arm a refusing disposition before presenting or
/// re-recording it; hold placement and forge labels remain parent orchestration.
// trace:BUG-2522 | ai:codex
pub(crate) fn collect_interactive_review_refusal(
    project_root: &Path,
    pr: u64,
    spec: &str,
    launched_at: std::time::SystemTime,
    checks: &dyn VerdictCollectionChecks,
) -> anyhow::Result<CollectedVerdict> {
    let canonical = verdict_path(project_root, &format!("PR-{pr}"));
    crate::gate::review_verdict::collect_standalone_verdict(
        project_root,
        project_root,
        &canonical,
        &[spec.to_string()],
        launched_at,
        checks,
    )
    .map_err(|why| {
        anyhow::anyhow!("interactive review verdict was not collected for PR-{pr}: {why}")
    })
}

/// The verdict word, normalized from whatever the reviewer/skill wrote.
///
/// BUG-1505: this enum is the CANONICAL verdict vocabulary and
/// [`VerdictKind::parse`] is the ONE normalizing parser every reader and
/// writer routes through. The on-disk corpus carries many spellings of the
/// same two outcomes (`Approved` / `APPROVED` / `approved` / `approve`,
/// `CHANGES REQUESTED` / `RequestChanges` / `request-changes`); they all map
/// here, and every writer persists [`VerdictKind::canonical`] instead of the
/// raw word.
///
/// Normalization is deliberately SHALLOW — case, and the separator between
/// words — and the match is on the WHOLE token. A value that carries
/// qualifying prose around an approval word (`APPROVED pending
/// cross-platform green`, `CONTENT APPROVED — MERGE WITHHELD FOR
/// INDEPENDENCE`) is therefore [`VerdictKind::Unknown`], never Approved: the
/// qualification is exactly what makes it not an approval, and no substring
/// or prefix match is ever performed.
// trace:BUG-1505 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerdictKind {
    /// The review passed — nothing blocks the spec being marked done.
    Approved,
    /// The reviewer asked for changes — blocking until new work lands.
    RequestChanges,
    /// The reviewer rejected the work outright — blocking.
    Rejected,
    /// External dependency; only a fresh review resumes this work.
    // trace:BUG-2500 | ai:codex
    Waiting,
    /// An unrecognised or ambiguous verdict word (including a qualified
    /// approval). NEVER approving (PRIN-5: absent or unreadable evidence is
    /// not good evidence) — every gate that asks "was this approved?" answers
    /// no, and the `queue done` gate refuses outright. The raw word is kept on
    /// [`RecordedVerdict::raw`] so surfaces can show it.
    #[default]
    Unknown,
}

impl VerdictKind {
    /// Normalize a verdict word. Accepts the spellings the `/aida-review`
    /// skill, the orchestrator, and humans actually write. Case-insensitive;
    /// spaces, underscores and hyphens between words are equivalent and may
    /// be absent (`RequestChanges`). Anything else is `Unknown`.
    // trace:BUG-1505 | ai:claude
    pub fn parse(raw: &str) -> VerdictKind {
        let norm: String = raw
            .trim()
            .chars()
            .filter(|c| !matches!(c, ' ' | '_' | '-'))
            .flat_map(char::to_lowercase)
            .collect();
        match norm.as_str() {
            "approved" | "approve" | "lgtm" | "pass" | "passed" | "ok" => VerdictKind::Approved,
            "requestchanges" | "requestedchanges" | "changes" | "changesrequested"
            | "needschanges" | "partial" => VerdictKind::RequestChanges,
            "rejected" | "reject" | "fail" | "failed" | "blocked" => VerdictKind::Rejected,
            "waiting" => VerdictKind::Waiting,
            _ => VerdictKind::Unknown,
        }
    }

    /// The one canonical on-disk spelling for this outcome. `None` for
    /// `Unknown` — an unrecognised word has no canonical form and must not be
    /// silently rewritten into one.
    // trace:BUG-1505 | ai:claude
    pub fn canonical(&self) -> Option<&'static str> {
        match self {
            VerdictKind::Approved => Some("approved"),
            VerdictKind::RequestChanges => Some("request-changes"),
            VerdictKind::Rejected => Some("rejected"),
            VerdictKind::Waiting => Some("waiting"),
            VerdictKind::Unknown => None,
        }
    }

    /// Is this an approval? Only `Approved` — `Unknown` never approves.
    // trace:BUG-1505 | ai:claude
    pub fn approves(&self) -> bool {
        matches!(self, VerdictKind::Approved)
    }

    /// Display label for terminal output.
    pub fn label(&self) -> &'static str {
        match self {
            VerdictKind::Approved => "APPROVED",
            VerdictKind::RequestChanges => "CHANGES REQUESTED",
            VerdictKind::Rejected => "REJECTED",
            VerdictKind::Waiting => "WAITING",
            VerdictKind::Unknown => "UNKNOWN",
        }
    }

    /// Does this verdict block completion? Waiting requires a fresh review.
    /// `Unknown` is not an explicit refusal (it is not reported as one), but
    /// gates must still treat it as not-approving — see [`Self::approves`].
    pub fn blocks_done(&self) -> bool {
        self.requires_changes() || *self == VerdictKind::Waiting
    }

    /// Only substantive refusals authorize implementer rework.
    // trace:BUG-2500 | ai:codex
    pub fn requires_changes(&self) -> bool {
        matches!(self, VerdictKind::RequestChanges | VerdictKind::Rejected)
    }
}

/// Canonicalize a verdict word for persistence: the canonical spelling when
/// the word is recognised, otherwise the trimmed raw word unchanged (an
/// unrecognised word is preserved for a human, never guessed at).
// trace:BUG-1505 | ai:claude
pub fn canonical_verdict_word(raw: &str) -> String {
    VerdictKind::parse(raw)
        .canonical()
        .map(str::to_string)
        .unwrap_or_else(|| raw.trim().to_string())
}

// trace:STORY-2897 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NeedKind {
    Test,
    Artifact,
    Check,
    Actor,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewNeed {
    pub kind: NeedKind,
    pub detail: String,
}

impl std::str::FromStr for ReviewNeed {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        let (kind, detail) = raw.split_once(':').ok_or("--needs requires KIND:DETAIL")?;
        let kind = serde_json::from_value(serde_json::Value::String(kind.into()))
            .map_err(|_| "--needs kind must be test, artifact, check or actor")?;
        let detail = detail.trim();
        if detail.is_empty() {
            return Err("--needs requires a non-empty detail".into());
        }
        Ok(Self {
            kind,
            detail: detail.into(),
        })
    }
}

/// The recorded verdict for one spec — the queryable state the gate reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecordedVerdict {
    /// Normalized verdict.
    pub kind: VerdictKind,
    /// The verdict word exactly as recorded.
    pub raw: String,
    /// The commit the reviewer examined, when recorded.
    pub reviewed_sha: Option<String>,
    /// The branch the reviewer examined, when recorded.
    pub reviewed_branch: Option<String>,
    /// RFC-3339 timestamp of when the verdict was recorded.
    pub recorded_at: Option<String>,
    /// One-line rationale.
    pub summary: Option<String>,
    /// URL of the PR comment carrying the full review, when the reviewer
    /// backfilled it.
    pub comment_url: Option<String>,
    /// Optional richer review body, preserved when a newer reviewer writes it.
    pub review_comment: Option<String>,
    /// Optional structured findings, preserved when a newer reviewer writes it.
    pub findings: Vec<String>,
    /// BUG-1799: True if the findings in this round were inherited verbatim from
    /// the previous round without being explicitly re-recorded.
    // trace:BUG-1799 | ai:antigravity
    pub inherited_findings: bool,
    /// STORY-1391: findings that also appeared in the PREVIOUS round. Empty on
    /// a first round, and empty when every finding is new. Populated by
    /// [`parse_recorded_verdict`] from the retained `rounds`, so every caller
    /// that already reads a verdict gets the signal without a new argument.
    // trace:STORY-1391 | ai:claude
    pub surviving_findings: Vec<String>,
    /// STORY-1419: the seat that recorded this verdict. Already written by
    /// `record_verdict`; it was simply never parsed back, so a consumer wanting
    /// to route a row to the reviewer WHO REFUSED had no way to ask.
    // trace:STORY-1419 | ai:claude
    pub recorded_by: Option<String>,
    /// BUG-1529: the commit that closed this verdict out, when a refused
    /// spec's reworked PR later merged. Distinct from a fresh `verdict`
    /// overwrite — the refusal itself is left intact (audit trail), this
    /// only records that the branch shipped past it. `None` on every file
    /// this repo has never closed, including all pre-BUG-1529 records, so
    /// old files keep reading fine.
    // trace:BUG-1529 | ai:claude
    pub closed_by_merge: Option<String>,
    /// RFC-3339 timestamp of when `closed_by_merge` was recorded.
    // trace:BUG-1529 | ai:claude
    pub closed_at: Option<String>,
    /// BUG-1918: the bound recording identity `aida review record` stamped
    /// onto this verdict — which seat grant / human-at-TTY gate authorized
    /// it, at which commit, from which session. `None` for every verdict not
    /// written through that command (hand-written JSON, older binaries, the
    /// drain's provenance stamp), which `aida pr ship` treats as UNATTESTED.
    // trace:BUG-1918 | ai:claude
    pub attestation: Option<RecorderAttestation>,
}

/// BUG-1918: the JSON key carrying a [`RecorderAttestation`].
// trace:BUG-1918 | ai:claude
pub(crate) const ATTESTATION_KEY: &str = "recorder_attestation";

/// BUG-1918: the bound identity behind a verdict, as `aida review record`
/// established it — never inferred from the free-text `recorded_by` label.
///
/// `sha` is the commit the attestation was made for: a later writer that
/// re-stamps the verdict at a different `reviewed_sha` leaves the attestation
/// pointing at the old commit, so it no longer vouches for the new one.
// trace:BUG-1918 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecorderAttestation {
    /// Reviewer policy: exact-head approval remains valid when false.
    // trace:STORY-2696 | ai:codex
    #[serde(
        default = "carry_eligible_default",
        skip_serializing_if = "std::clone::Clone::clone"
    )]
    pub carry_eligible: bool,
    /// The commit this attestation vouches for.
    pub sha: String,
    /// The seat of the validated session grant that recorded it, if any.
    #[serde(default)]
    pub seat: Option<String>,
    /// The validated grant's id, if any.
    #[serde(default)]
    pub grant_id: Option<String>,
    /// True only when the recorder passed the human-at-TTY floor.
    #[serde(default)]
    pub human_at_tty: bool,
    /// The recording session's identity tokens (`kind:value`, see
    /// `review_authority`): its session ids, its process ancestry, and the
    /// leases it was bound to. These persist across shell calls, so the ship
    /// gate can match them against the spec's author sessions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity: Vec<String>,
    /// The human-review receipt `aida review record` wrote to the user's
    /// AIDA home when the recorder passed the human-at-TTY floor. The ship
    /// gate re-reads it rather than trusting `human_at_tty` on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    /// STORY-1655: true when this approval was a solo-human self-approval
    /// (the global `[review] solo_human_self_approval` key was on, the human
    /// passed the TTY floor and the typed terminal challenge). Omitted when
    /// false, so a default-mode attestation serializes unchanged.
    // trace:STORY-1655 | ai:claude
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub solo_human: bool,
    /// BUG-1934: the recorder's process tokens that satisfied the seat
    /// grant's binding when it recorded. The ship gate requires them to match
    /// the grant's binding again; empty (an older verdict, or no grant) never
    /// verifies a grant attestation. Kept apart from `identity` so the
    /// author-overlap check is unchanged.
    // trace:BUG-1934 | ai:claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grant_binding: Vec<String>,
}

// trace:STORY-2696 | ai:codex
pub(crate) fn carry_eligible_default() -> bool {
    true
}

impl Default for RecorderAttestation {
    fn default() -> Self {
        Self {
            carry_eligible: true,
            sha: String::new(),
            seat: None,
            grant_id: None,
            human_at_tty: false,
            identity: Vec::new(),
            receipt_id: None,
            solo_human: false,
            grant_binding: Vec::new(),
        }
    }
}

/// May a grant for `seat` record an approval? The one list, compared exactly
/// as the grant carries the name; every other name does not approve.
// trace:BUG-3123 | ai:claude
pub(crate) fn approval_seat_allowed(seat: &str) -> bool {
    ["reviewer", "advisor"].contains(&seat)
}

/// Who may record an approval, for refusal texts.
// trace:BUG-3123 | ai:claude
pub(crate) const APPROVAL_SEATS_TEXT: &str =
    "only a reviewer grant, an advisor grant or a person at the terminal can";

/// The seat an approval names, as a refusal text says it.
// trace:BUG-3123 | ai:claude
pub(crate) fn approval_seat_label(seat: Option<&str>) -> String {
    match seat {
        Some(seat) if !seat.trim().is_empty() => format!("a `{seat}` seat"),
        _ => "a session without a seat grant".to_string(),
    }
}

/// The refusal of an approval from a seat that may not approve.
// trace:BUG-3123 | ai:claude
pub(crate) fn approval_seat_refusal(seat: Option<&str>) -> String {
    format!(
        "refused: {} cannot record an approval; request changes or a comment can still be \
         recorded. {APPROVAL_ROUTES}",
        approval_seat_label(seat)
    )
}

/// A refused approval says who may approve and how, behind its own
/// diagnosis; a refusal of any other kind stays as it is.
// trace:BUG-3123 | ai:claude
pub(crate) fn with_approval_routes(kind: VerdictKind, refusal: anyhow::Error) -> anyhow::Error {
    if !kind.approves() {
        return refusal;
    }
    let diagnosis = format!("{refusal:#}");
    anyhow::anyhow!("{}. {APPROVAL_ROUTES}", diagnosis.trim_end_matches('.'))
}

/// Who may record an approval and how, behind every refusal of one.
// trace:BUG-3123 | ai:claude
pub(crate) const APPROVAL_ROUTES: &str = "Only a reviewer grant, an advisor grant or a person \
     at a terminal can record an approval: record it from a session that entered the reviewer \
     or advisor role at a terminal (`aida role enter reviewer`), or run `aida review record` \
     yourself at a terminal.";

/// The seat question and the choice of proof for an approval of a change
/// that has already landed: asked by the rule from before the list, and only by
/// [`review_actionability`] for a record a merge closed. Nothing outside this
/// module can make one.
// trace:BUG-3123 | ai:claude
pub(crate) struct LandedSeatRule(());

impl LandedSeatRule {
    pub(crate) fn authorizes(&self, att: &RecorderAttestation, reviewed_sha: Option<&str>) -> bool {
        att.authorizes_any_seat(reviewed_sha)
    }
}

impl RecorderAttestation {
    /// Does this attestation carry authority for a verdict of `kind` on its
    /// own terms, made for exactly `reviewed_sha`? An approval needs a seat
    /// on the approval list, a verified publication, or a person's receipt;
    /// every other kind needs a seat other than the implementer or a person
    /// at the terminal. Fails closed on every missing piece. (The author
    /// check is not stored here: the ship gate re-runs it against the
    /// recorder identity.)
    // trace:BUG-1918 | ai:claude
    pub(crate) fn authorizes(&self, reviewed_sha: Option<&str>, kind: VerdictKind) -> bool {
        // trace:BUG-3123 | ai:claude
        (!kind.approves() || self.approval_refused_seat().is_none())
            && self.authorizes_any_seat(reviewed_sha)
    }

    // trace:BUG-1918 | ai:claude
    fn authorizes_any_seat(&self, reviewed_sha: Option<&str>) -> bool {
        let Some(reviewed) = reviewed_sha.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let seat_ok = self
            .seat
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("implementer"));
        (seat_ok || self.human_at_tty) && same_reviewed_sha(&self.sha, reviewed)
    }

    /// A publication from another machine: proved only by its signed receipt.
    // trace:BUG-3123 | ai:claude
    fn is_publication(&self) -> bool {
        self.seat.as_deref() == Some("review-publication")
            && self.grant_id.is_none()
            && !self.human_at_tty
            && self
                .receipt_id
                .as_deref()
                .is_some_and(|id| id.starts_with("publication:"))
    }

    /// A person at the terminal whose approval names a receipt; when the seat
    /// is not on the list, only that receipt can give credit.
    // trace:BUG-3123 | ai:claude
    fn person_receipt(&self) -> Option<&str> {
        self.receipt_id
            .as_deref()
            .map(str::trim)
            .filter(|id| self.human_at_tty && !id.is_empty())
    }

    /// `Some(seat)` when an approval under this attestation comes from a seat
    /// that may not approve: not on the list, not a publication, and not a
    /// person's receipt. `None` when it may.
    // trace:BUG-3123 | ai:claude
    pub(crate) fn approval_refused_seat(&self) -> Option<Option<&str>> {
        let on_list = self.seat.as_deref().is_some_and(approval_seat_allowed);
        (!on_list && !self.is_publication() && self.person_receipt().is_none())
            .then_some(self.seat.as_deref())
    }

    /// The key under which the ship gate re-validates this attestation's
    /// authority against durable stores: a person's human-review receipt when
    /// the seat is not on the approval list, else the seat grant (as of the
    /// verdict's `recorded_at`), or else the receipt. `None` when the
    /// attestation names neither, which never verifies.
    // trace:BUG-1918 | ai:claude
    pub(crate) fn authority_key(&self, recorded_at: Option<&str>) -> Option<String> {
        self.authority_key_as(recorded_at, None)
    }

    /// [`Self::authority_key`]; under `landed` the proof is chosen as before
    /// the approval list: the grant whenever one is named.
    // trace:BUG-3123 | ai:claude
    pub(crate) fn authority_key_as(
        &self,
        recorded_at: Option<&str>,
        landed: Option<&LandedSeatRule>,
    ) -> Option<String> {
        // trace:STORY-2696 | ai:codex — a valid sibling cannot lend authority
        // to the same receipt with a tampered policy. Keep legacy true keys.
        let policy = if self.carry_eligible { "" } else { ":no-carry" };
        fn nonempty(v: Option<&str>) -> Option<&str> {
            v.map(str::trim).filter(|s| !s.is_empty())
        }
        // trace:STORY-2492 | ai:codex — a publication is neither a human TTY
        // receipt nor a seat grant. Its exact signed projection revalidates in
        // verified_authority_keys before this key can grant positive credit.
        if self.seat.as_deref() == Some("review-publication")
            && self.grant_id.is_none()
            && !self.human_at_tty
        {
            if let Some(publication) =
                nonempty(self.receipt_id.as_deref()).filter(|id| id.starts_with("publication:"))
            {
                return Some(format!(
                    "{publication}:{}@{}{policy}",
                    self.sha,
                    nonempty(recorded_at)?
                ));
            }
        }
        // trace:BUG-3123 | ai:claude — for a seat off the list only the
        // person's receipt proves the approval, also when a grant is named.
        if landed.is_none() && !self.seat.as_deref().is_some_and(approval_seat_allowed) {
            if let Some(receipt) = self.person_receipt() {
                return Some(format!("receipt:{receipt}:{}{policy}", self.sha.trim()));
            }
        }
        if let (Some(grant), Some(seat)) = (
            nonempty(self.grant_id.as_deref()),
            nonempty(self.seat.as_deref()),
        ) {
            let at = nonempty(recorded_at)?;
            return Some(format!("grant:{grant}:{seat}@{at}{policy}"));
        }
        if self.human_at_tty {
            let receipt = nonempty(self.receipt_id.as_deref())?;
            return Some(format!("receipt:{receipt}:{}{policy}", self.sha.trim()));
        }
        None
    }
}

impl RecordedVerdict {
    /// True once a merge has closed this verdict out — see
    /// `closed_by_merge`. A closed verdict is not a fresh approval; it is
    /// the original verdict PLUS a record that the branch moved on.
    // trace:BUG-1529 | ai:claude
    pub fn is_closed(&self) -> bool {
        self.closed_by_merge.is_some()
    }
}

/// BUG-1529 criterion 3: does this recorded verdict represent a refusal that
/// is still OUTSTANDING — i.e. something a reader building an "outstanding
/// refusals" report should surface?
///
/// Two independent ways a blocking verdict stops being outstanding:
///   - it was explicitly closed by a merge (`closed_by_merge`, set going
///     forward by `close_verdict_on_merge`), or
///   - the caller's own store already shows the spec as `Completed` — the
///     BUG-1529 criterion 4 fallback for the pre-existing corpus this fix
///     cannot retroactively rewrite (this module never touches a live verdict
///     file except at the moment a merge is observed). A Completed spec's
///     work shipped by definition, so a still-`request-changes` record on it
///     is exactly the false positive this bug measured (STORY-1033, STORY-818)
///     and must not read as outstanding regardless of whether it was ever
///     closed.
///
/// `spec_completed` is supplied by the caller (this module deliberately does
/// not depend on `aida_core`'s store/status types, to stay a small, pure,
/// filesystem-only module).
// trace:BUG-1529 | ai:claude
pub fn is_outstanding_refusal(verdict: &RecordedVerdict, spec_completed: bool) -> bool {
    verdict.kind.requires_changes() && !verdict.is_closed() && !spec_completed
}

/// BUG-1773: a rework hold DERIVED from the verdict corpus, for a PR that has
/// no hold marker of its own.
///
/// `aida awaiting`'s `held_prs` was built from `.aida/merge-holds/PR-<n>` only,
/// and only `handle_review_record` writes those markers. Every other
/// producer of a verdict artifact — the reviewer skill's direct write adopted
/// by `adopt_direct_write`, `stamp_pr_review_verdict`, a hand-edited file —
/// armed nothing, so a `request-changes` recorded at a PR's exact head was
/// invisible to the one view whose job is to surface it (BUG-1705 measured
/// this on PR #2242).
// trace:BUG-1773 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusHold {
    /// The head the refusal was recorded against — the PR's CURRENT head, by
    /// construction.
    pub sha: String,
    /// The verdict word as recorded, or `"conflicting"` for an integrity error.
    pub verdict_raw: String,
    /// Findings recorded against this head, for the row's count.
    pub findings: usize,
    /// Set when the corpus cannot be reconciled at this head (two reviewers
    /// disagreeing at one commit, an unattributed retained round). The hold
    /// stands: that is a state a human must resolve, not one to render silent.
    pub integrity_error: Option<String>,
}

/// Does the verdict corpus hold `current_sha`? `bodies` are the raw artifacts
/// keyed to this PR (`PR-<n>` and the spec); `spec_completed` comes from the
/// caller's store (this module stays filesystem-only by design).
///
/// This is the POSITIVE form — *is there an outstanding refusal AT the current
/// head* — and it is deliberately NOT `local_verdict_blocks_merge`, which is
/// the fail-closed MERGE test (`true` whenever an artifact exists and the head
/// is not cleanly approved, and `true` on an unknown head). Wiring that into a
/// view would list every open PR carrying any stale verdict plus every PR whose
/// head could not be read. A view fails OPEN on an unknown head; the gate fails
/// CLOSED. The two share `reconcile_artifacts_for_sha`, not the policy.
///
/// `reconcile_artifacts_for_sha` does NOT read `closed_by_merge` — it parses raw
/// JSON and never consults it — so the closed-verdict exclusion is applied here
/// explicitly, matching `is_outstanding_refusal`'s two BUG-1529 escapes.
// trace:BUG-1773 | ai:claude
pub fn corpus_hold_at_head(
    bodies: &[String],
    current_sha: Option<&str>,
    spec_completed: bool,
) -> Option<CorpusHold> {
    // A view fails open: an unreadable head is not evidence of a refusal.
    let current_sha = current_sha?;
    // BUG-1529 escape 2: a Completed spec's work shipped by definition.
    if spec_completed {
        return None;
    }
    // BUG-1529 escape 1: a verdict closed out by a merge is the original
    // refusal plus a record that the branch moved on — not an open refusal.
    // An unparseable body is NOT dropped here: it cannot be shown closed, and
    // reconcile below turns it into the integrity error it is.
    let live: Vec<&str> = bodies
        .iter()
        .filter(|body| parse_recorded_verdict(body).is_none_or(|v| !v.is_closed()))
        .map(String::as_str)
        .collect();
    if live.is_empty() {
        return None;
    }
    match reconcile_artifacts_for_sha(live.iter().copied(), current_sha) {
        // A blocker recorded against this exact head. `reconcile` only
        // accumulates recordings whose sha matches, so a verdict left behind at
        // an older head reaches `Ok(None)` below and holds nothing.
        // trace:BUG-2500 | ai:codex — waiting is not a derived Rework hold.
        Ok(Some(kind)) if kind.requires_changes() => {
            let blocking: Vec<RecordedVerdict> = live
                .iter()
                .filter_map(|body| parse_recorded_verdict(body))
                .filter(|v| {
                    v.kind.requires_changes()
                        && v.reviewed_sha
                            .as_deref()
                            .is_some_and(|sha| same_reviewed_sha(sha, current_sha))
                })
                .collect();
            let findings = blocking.iter().map(|v| v.findings.len()).sum();
            let verdict_raw = blocking
                .first()
                .map(|v| v.raw.clone())
                .unwrap_or_else(|| kind.canonical().unwrap_or("request-changes").to_string());
            Some(CorpusHold {
                sha: current_sha.to_string(),
                verdict_raw,
                findings,
                integrity_error: None,
            })
        }
        // Cleanly approved at this head, or nothing recorded against it.
        Ok(_) => None,
        Err(message) => Some(CorpusHold {
            sha: current_sha.to_string(),
            verdict_raw: "conflicting".to_string(),
            findings: 0,
            integrity_error: Some(message),
        }),
    }
}

/// Path of the per-spec verdict file. Spec ids are upper-cased so
/// `bug-775` and `BUG-775` resolve to the same record.
/// Stage `body` in a temp file next to `path`, rename it into place (atomic
/// on the same filesystem — no reader ever observes a half-written file),
/// then read the file back and confirm the bytes landed. BUG-1571: a bare
/// `fs::write` returning `Ok(())` is not proof the artefact is durably on
/// disk under concurrent activity (another writer, a sweep, a racy
/// filesystem) — this makes "written" mean "confirmed present with the
/// staged content", not "the syscall returned". Every writer in this module
/// routes through this one boundary so the guarantee is uniform.
// trace:BUG-1571 | ai:claude
pub(crate) fn write_verdict_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("verdict.json");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = dir.join(format!(".{file_name}.tmp-{}-{nanos}", std::process::id()));
    let staged = (|| -> std::io::Result<()> {
        std::fs::write(&tmp_path, body)?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(e) = staged {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(std::io::Error::new(
            e.kind(),
            format!("could not write {}: {e}", path.display()),
        ));
    }
    // Verify: an honest "written" claim reads the artefact back rather than
    // trusting the write syscall's return value.
    match read_verdict_body(path) {
        Ok(on_disk) if on_disk == body => Ok(()),
        Ok(_) => Err(std::io::Error::other(format!(
            "wrote {} but the content on disk does not match what was staged",
            path.display()
        ))),
        Err(e) => Err(std::io::Error::other(format!(
            "wrote {} but could not read it back to confirm: {e}",
            path.display()
        ))),
    }
}

/// Move the staged file `temp` to `dest` only when `dest` does not exist, so
/// the first publisher wins and a later one gets `AlreadyExists`. The rename
/// never gives `dest` a second link, which the singly-linked rule in
/// [`read_verdict_file_with_hook`] would refuse. When the kernel or
/// filesystem lacks a no-replace rename, the fallback links and then unlinks
/// `temp`, and if that unlink fails it removes `dest` again rather than leave
/// a verdict every reader refuses. On error, `temp` may still exist.
// trace:TASK-1801 | ai:claude
pub(crate) fn publish_verdict_no_replace(temp: &Path, dest: &Path) -> std::io::Result<()> {
    match rename_no_replace(temp, dest) {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP)
            ) =>
        {
            link_then_unlink(temp, dest, |p| std::fs::remove_file(p))
        }
        other => other,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn rename_no_replace(temp: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(temp.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(dest.as_os_str().as_bytes())?;
    // The raw syscall works with every libc, including musl builds.
    // SAFETY: both paths are valid NUL-terminated strings for the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_vendor = "apple")]
pub(crate) fn rename_no_replace(temp: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(temp.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(dest.as_os_str().as_bytes())?;
    // SAFETY: both paths are valid NUL-terminated strings for the call.
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
pub(crate) fn rename_no_replace(_temp: &Path, _dest: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
}

/// The fallback for [`publish_verdict_no_replace`]. `unlink` is a parameter so
/// a test can make it fail. During the hard-link/unlink interval the new
/// destination has nlink=2, so anchored readers transiently refuse it. This
/// fail-closed window exists only on the no-RENAME_NOREPLACE fallback; after
/// successful unlink the destination is singly linked and readable again.
// trace:TASK-1801 | ai:codex
fn link_then_unlink(
    temp: &Path,
    dest: &Path,
    unlink: impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    std::fs::hard_link(temp, dest)?;
    if let Err(e) = unlink(temp) {
        // `dest` is our own link, made just above. Remove it so no reader
        // finds a doubly linked verdict.
        let _ = std::fs::remove_file(dest);
        return Err(std::io::Error::new(
            e.kind(),
            format!("could not finish publishing {}: {e}", dest.display()),
        ));
    }
    Ok(())
}

pub fn verdict_path(project_root: &Path, spec: &str) -> PathBuf {
    project_root
        .join(".aida")
        .join("review-verdicts")
        .join(format!("{}.json", spec.trim().to_ascii_uppercase()))
}

/// Legacy key aliases, per fact, in preference order. BUG-1505: the corpus
/// carries several key shapes for the same fact (47 distinct key sets across
/// the verdict files measured 2026-09-23); the reader tries every observed
/// spelling here, in ONE place, so no consumer hand-rolls its own fallbacks.
/// The first entry of each list is the canonical key every writer emits.
// trace:BUG-1505 | ai:claude
pub(crate) const SHA_KEYS: &[&str] = &["reviewed_sha", "head_sha", "head", "sha"];
pub(crate) const RECORDER_KEYS: &[&str] = &["recorded_by", "reviewer"];
pub(crate) const RECORDED_AT_KEYS: &[&str] = &["recorded_at", "reviewed_at", "date"];
pub(crate) const FINDINGS_KEYS: &[&str] = &["findings", "blocking_findings"];

// trace:STORY-2698 | ai:codex
pub(crate) fn finding_values(
    findings: &[String],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    findings
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            let detail = serde_json::from_str::<serde_json::Value>(s).ok();
            if let Some(detail) = detail.filter(|v| {
                v.is_object()
                    && v.get("text")
                        .and_then(|t| t.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
            }) {
                (detail["text"].clone(), detail)
            } else {
                (s.into(), serde_json::Value::Null)
            }
        })
        .unzip()
}

/// Reapply `effective` to the findings a record carries (the ones a record
/// with no new `--finding` inherits), in place. A stored disposition was
/// decided under the policy in force when it was written; the current policy
/// decides again, so an invalid, unreadable or newly blocking list cannot be
/// bypassed by recording over an earlier deferral. Only entries whose stored
/// metadata is a structured finding object are re-decided; a malformed shape
/// (non-array, length mismatch, non-string text, non-object metadata) is
/// left as stored, where [`disposition_verdict`] already refuses approval.
// trace:STORY-2913 | ai:claude
pub(crate) fn reapply_policy_to_stored_findings(
    obj: &mut JsonObj,
    effective: &crate::gate::kernel_deps::review_blocking::Effective,
) {
    let (Some(texts), Some(metadata)) = (
        obj.get("findings").and_then(|v| v.as_array()).cloned(),
        obj.get("finding_dispositions")
            .and_then(|v| v.as_array())
            .cloned(),
    ) else {
        return;
    };
    if texts.len() != metadata.len() {
        return;
    }
    let decided: Vec<serde_json::Value> = texts
        .iter()
        .zip(metadata)
        .map(|(text, meta)| {
            let (Some(text), true) = (
                text.as_str().filter(|s| !s.trim().is_empty()),
                meta.is_object(),
            ) else {
                return meta;
            };
            // The policy decides on the stored finding text readers show; the
            // metadata keeps its own shape (a `text` member only if it had one).
            let had_text = meta.get("text").is_some();
            let mut detail = meta.clone();
            detail["text"] = text.into();
            let Some(mut out) = crate::gate::kernel_deps::review_blocking::apply_policy(
                effective,
                &[detail.to_string()],
                &[],
            )
            .first()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .filter(serde_json::Value::is_object) else {
                return meta;
            };
            if let (false, Some(o)) = (had_text, out.as_object_mut()) {
                o.remove("text");
            }
            out
        })
        .collect();
    obj.insert("finding_dispositions".into(), decided.into());
}

// trace:STORY-2698 | ai:codex
pub(crate) fn incoming_disposition(verdict: &str, findings: &[String]) -> VerdictKind {
    let (texts, metadata) = finding_values(findings);
    let obj = serde_json::json!({"verdict": verdict, "findings": texts, "finding_dispositions": metadata});
    disposition_verdict(obj.as_object().unwrap())
}

// trace:STORY-2698 | ai:codex
/// Disposition is independent of impact severity. Unknown and legacy evidence blocks.
pub(crate) fn finding_is_deferred(value: &serde_json::Value) -> bool {
    let nonempty = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    };
    nonempty("severity")
        && nonempty("rationale")
        && value
            .get("rationale")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.contains(['\n', '\r']))
        && value.get("disposition").and_then(|v| v.as_str()) == Some("deferred")
}

/// Why the recorder would refuse this draft's approval, or `None` when the
/// draft is consistent. The contract: any unresolved finding means
/// request-changes. An `approved` draft may carry only findings the recorder
/// files as deferred follow-ups, decided by the same policy application and
/// disposition rule the recorder runs (`apply_policy`, then
/// [`incoming_disposition`]). The message names each unresolved finding and
/// only the remedies that work for it.
// trace:BUG-2707 | ai:claude
pub(crate) fn approval_refusal(
    effective: &crate::gate::kernel_deps::review_blocking::Effective,
    verdict: &str,
    findings: &[String],
) -> Option<String> {
    use crate::gate::kernel_deps::review_blocking as rb;
    if VerdictKind::parse(verdict) != VerdictKind::Approved {
        return None;
    }
    let decided = rb::apply_policy(effective, findings, &[]);
    if incoming_disposition(verdict, &decided) == VerdictKind::Approved {
        return None;
    }
    let listed = match &effective.policy {
        rb::Policy::Tiers(set) if !effective.fails_closed() => Some(set),
        _ => None,
    };
    // Each finding the recorder would not file as a deferred follow-up, with
    // why it blocks when a list is in force.
    let mut restructurable = 0usize;
    let unresolved: Vec<String> = decided
        .iter()
        .enumerate()
        .filter_map(|(i, raw)| {
            let (texts, metadata) = finding_values(std::slice::from_ref(raw));
            let detail = metadata.first().filter(|m| m.is_object());
            if detail.is_some_and(finding_is_deferred) {
                return None;
            }
            let text = texts
                .first()
                .and_then(|t| t.as_str())
                .unwrap_or(raw.as_str());
            let mut short: String = text.chars().take(60).collect();
            if text.chars().count() > 60 {
                short.push('…');
            }
            let why = match listed {
                None => String::new(),
                Some(set) => match detail
                    .and_then(|d| rb::blocker(d, set))
                    .unwrap_or(rb::Blocker::Unclassified)
                {
                    rb::Blocker::Always(what) => format!(": always blocking, {what}"),
                    rb::Blocker::Listed(class) => format!(": in blocking class {class}"),
                    rb::Blocker::Unclassified => {
                        restructurable += 1;
                        ": no registry \"blocking_tier\"".to_string()
                    }
                },
            };
            Some(format!("#{} \"{short}\"{why}", i + 1))
        })
        .collect();
    let request_changes = "set \"verdict\" to \"request-changes\" and keep every finding";
    let remedy = if effective.fails_closed() {
        format!(
            "Rewrite the draft: {request_changes}. This project's blocking-class list cannot be \
             read, so every finding blocks and none can be deferred."
        )
    } else if let Some(set) = listed {
        let classes = set.iter().copied().collect::<Vec<_>>().join(", ");
        if restructurable == 0 {
            format!(
                "Rewrite the draft: {request_changes}. Every finding named here stays blocking \
                 however it is written (the project's blocking classes are {classes}; security, \
                 authority-bypass and gate-code test-gap findings always block), so \
                 request-changes is the only remedy."
            )
        } else {
            format!(
                "Rewrite the draft: either (a) {request_changes}, or (b) only for a finding \
                 marked `no registry \"blocking_tier\"` that is truly outside the project's \
                 blocking classes ({classes}): write it as a JSON-object string with \"text\", \
                 \"severity\", \"blocking_tier\" (one of {}) and, when a second class applies, \
                 \"class\"; the recorder sets its disposition and files it as a follow-up task. \
                 A finding marked `always blocking` or `in blocking class` stays blocking \
                 however it is written: with one of those in the draft, request-changes is the \
                 only remedy.",
                rb::registry_names().join(", ")
            )
        }
    } else {
        format!(
            "Rewrite the draft: either (a) {request_changes}, or (b) only for a finding that is \
             acceptable as a follow-up: write it as a JSON-object string with \"text\", \
             \"severity\", \"disposition\":\"deferred\" and a one-line \"rationale\" saying why \
             a follow-up is acceptable; the recorder files it as a follow-up task."
        )
    };
    Some(format!(
        "reviewer draft refused: verdict \"approved\" carries {} unresolved finding{} ({}). Any \
         unresolved finding means request-changes. {remedy} Never drop a finding to make the \
         draft pass.",
        unresolved.len(),
        if unresolved.len() == 1 { "" } else { "s" },
        unresolved.join(", "),
    ))
}

// trace:STORY-2698 | ai:codex
/// A durable delivery barrier, never an act of review refusal.
pub(crate) fn delivery_pending(record: &serde_json::Value) -> bool {
    record.get("sweep_pending").and_then(|v| v.as_bool()) == Some(true)
}

// trace:STORY-2698 | ai:codex
fn same_pending_delivery(pending: &JsonObj, approval: &JsonObj) -> bool {
    if !delivery_pending(&serde_json::Value::Object(pending.clone()))
        || !disposition_verdict(approval).approves()
    {
        return false;
    }
    // Preserve every origin/launch/attestation field in the comparison. Only
    // the delivery barrier and its fail-closed verdict differ from the handoff.
    let clean = |body: &JsonObj| {
        let mut body = body.clone();
        body.remove("sweep_pending");
        body.remove("verdict");
        body
    };
    clean(pending) == clean(approval)
}

// trace:STORY-2698 | ai:codex
pub(crate) fn disposition_verdict(obj: &JsonObj) -> VerdictKind {
    let kind = VerdictKind::parse(obj.get("verdict").and_then(|v| v.as_str()).unwrap_or(""));
    if obj.get("sweep_pending").and_then(|v| v.as_bool()) == Some(true) {
        return VerdictKind::RequestChanges;
    }
    if !matches!(kind, VerdictKind::Approved | VerdictKind::RequestChanges) {
        return kind;
    }
    // trace:STORY-2698 | ai:codex — present aliases must be valid and agree;
    // neither a malformed container nor dangling metadata is a clean review.
    let mut items = None;
    for value in FINDINGS_KEYS.iter().filter_map(|k| obj.get(*k)) {
        let Some(array) = value.as_array() else {
            return VerdictKind::RequestChanges;
        };
        if items.is_some_and(|previous| previous != array) {
            return VerdictKind::RequestChanges;
        }
        items = Some(array);
    }
    let items = items.map(Vec::as_slice).unwrap_or_default();
    let metadata = match obj.get("finding_dispositions") {
        Some(value) => match value.as_array() {
            Some(array) if array.len() == items.len() => Some(array),
            _ => return VerdictKind::RequestChanges,
        },
        None => None,
    };
    if items.is_empty() {
        return kind;
    }
    if items.iter().enumerate().all(|(i, item)| {
        let text = item.as_str().is_some_and(|s| !s.trim().is_empty());
        text && metadata
            .and_then(|m| m.get(i))
            .is_some_and(finding_is_deferred)
    }) && metadata.is_some_and(|m| m.len() == items.len())
    {
        VerdictKind::Approved
    } else {
        VerdictKind::RequestChanges
    }
}

/// Parse a verdict file body. `None` when it is not a JSON object or carries
/// no `verdict` field (an incomplete artifact is not a verdict).
///
/// This is the only supported way to consume a verdict file (BUG-1505): the
/// verdict word goes through [`VerdictKind::parse`], and every legacy key
/// alias ([`SHA_KEYS`], [`RECORDER_KEYS`], [`RECORDED_AT_KEYS`],
/// [`FINDINGS_KEYS`]) is resolved here. A file explicitly marked
/// `unverifiable: true` is read with NO reviewed sha, whatever else it
/// carries — its author has said it cannot be placed against a head.
// trace:BUG-1505 | ai:claude
pub fn parse_recorded_verdict(body: &str) -> Option<RecordedVerdict> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = value.as_object()?;
    let str_field = |k: &str| -> Option<String> {
        obj.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let first_of = |keys: &[&str]| keys.iter().find_map(|k| str_field(k));
    let raw = str_field("verdict")?;
    let findings: Vec<String> = FINDINGS_KEYS
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_array()))
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let reviewed_sha = if is_marked_unverifiable(obj) {
        None
    } else {
        first_of(SHA_KEYS)
    };
    let inherited_findings = obj
        .get("inherited_findings")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Some(RecordedVerdict {
        kind: disposition_verdict(obj),
        raw,
        reviewed_sha,
        reviewed_branch: str_field("reviewed_branch"),
        recorded_by: first_of(RECORDER_KEYS),
        recorded_at: first_of(RECORDED_AT_KEYS),
        closed_by_merge: str_field("closed_by_merge"),
        closed_at: str_field("closed_at"),
        summary: str_field("summary"),
        comment_url: str_field("comment_url"),
        review_comment: str_field("review_comment")
            .or_else(|| str_field("comment_body"))
            .or_else(|| str_field("body")),
        inherited_findings,
        surviving_findings: surviving_against_previous_round(obj, &findings),
        findings,
        // trace:BUG-1918 | ai:claude
        attestation: obj
            .get(ATTESTATION_KEY)
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
    })
}

/// `unverifiable: true` (bool, or the string `"true"`).
// trace:BUG-1505 | ai:claude
pub(crate) fn is_marked_unverifiable(obj: &JsonObj) -> bool {
    match obj.get("unverifiable") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// STORY-1391: the findings in `current` that also appeared in the most recent
/// archived round. Shared by [`parse_recorded_verdict`] and
/// `findings_surviving_round` (test-only) so the two can never disagree about what
/// "survived" means.
// trace:STORY-1391 | ai:claude
pub(crate) type JsonObj = serde_json::Map<String, serde_json::Value>;

/// The commit a round was taken against. `reviewed_sha` is the current key;
/// `head` is the older one and is still the only provenance on 42 of the
/// verdict files on disk. A round carrying neither is unidentifiable.
fn round_sha(m: &JsonObj) -> Option<String> {
    // trace:BUG-1505 | ai:claude — same alias set as the reader.
    SHA_KEYS.iter().find_map(|k| {
        m.get(*k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

fn round_findings(m: &JsonObj) -> Vec<String> {
    m.get("findings")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

// Shared with watcher admission to count exactly the writer's retained rounds.
// trace:TASK-1993 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct RecordingKey(
    pub Option<String>,
    pub String,
    pub String,
    pub Vec<String>,
    #[serde(default = "carry_eligible_default")] pub bool,
);

// trace:STORY-2696 | ai:codex
pub(crate) fn recording_carry_eligible(m: &JsonObj) -> bool {
    m.get(ATTESTATION_KEY)
        .and_then(|a| a.get("carry_eligible"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Everything about a round that carries review signal. Two rounds with equal
/// keys are semantically identical for immediate re-record idempotence.
/// Historical acts still have distinct identities (including receipts and
/// timestamps), even when their semantic keys match.
pub(crate) fn recording_key(m: &JsonObj) -> RecordingKey {
    let field = |k: &str| {
        m.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    RecordingKey(
        round_sha(m),
        field("recorded_by"),
        // BUG-1505: a re-spelling of the same verdict is the same recording.
        canonical_verdict_word(&field("verdict")),
        // trace:STORY-2698 | ai:codex — changing a disposition is review signal.
        round_findings(m)
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                match m
                    .get("finding_dispositions")
                    .and_then(|v| v.as_array())
                    .and_then(|v| v.get(i))
                    .filter(|v| !v.is_null())
                {
                    Some(detail) => {
                        serde_json::json!({"text":text,"disposition":detail}).to_string()
                    }
                    None => text,
                }
            })
            .collect(),
        recording_carry_eligible(m),
    )
}

// trace:BUG-1490 | ai:claude — widened from private so awaiting_you's
// caller (lib.rs) can apply the same prefix-tolerant sha match a recorded
// verdict already uses elsewhere, instead of re-deriving comparison rules.
pub(crate) fn same_reviewed_sha(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    let common = a.len().min(b.len());
    common >= 7
        && a.bytes().all(|c| c.is_ascii_hexdigit())
        && b.bytes().all(|c| c.is_ascii_hexdigit())
        && (a.eq_ignore_ascii_case(b)
            || (a.len() < b.len() && b[..a.len()].eq_ignore_ascii_case(a))
            || (b.len() < a.len() && a[..b.len()].eq_ignore_ascii_case(b)))
}

/// Explain an irreconcilable pair of independent verdicts at the artifact's
/// current reviewed commit. Historical disagreement at an older commit is an
/// audit trail, not a veto on a later review.
// trace:BUG-1581 trace:TASK-2964 | ai:codex
pub fn verdict_conflict_for_current_sha(body: &str) -> Option<String> {
    let current_sha = parse_recorded_verdict(body)?.reviewed_sha?;
    reconcile_artifacts_for_sha([body], &current_sha).err()
}

/// Preserve each artifact's own history, plus the ledger's explicit ordering
/// of its acts. Keeping these separate avoids inventing an order between
/// otherwise unrelated retained rounds or concealing contradictory histories.
// trace:TASK-2964 | ai:codex
pub(crate) fn bodies_with_ledger_history(
    root: &Path,
    event: &super::ledger::GateEvent,
) -> Result<Vec<String>, String> {
    let events = match super::ledger::ChangeKey::parse(&event.change) {
        Some(change) => super::ledger::project::events(root, change),
        None => super::ledger::store::read_unbound(root, &event.change),
    };
    let current = event
        .verdict_record()
        .ok_or_else(|| "ledger event is not a verdict".to_string())?;
    if events.iter().any(|prior| prior == event)
        && events
            .iter()
            .filter(|prior| prior.seq <= event.seq)
            .filter_map(|prior| prior.verdict_record())
            .all(|record| record == current)
    {
        return Ok(vec![
            serde_json::to_string(current).map_err(|e| e.to_string())?
        ]);
    }
    let mut bodies = vec![serde_json::to_string(current).map_err(|e| e.to_string())?];
    let mut history = Vec::new();
    for prior in events {
        let Some(record) = prior.verdict_record() else {
            continue;
        };
        if prior.seq > event.seq {
            break;
        }
        if prior == *event && history.is_empty() {
            return Ok(bodies);
        }
        // Every projected artifact belongs to the selected act, including
        // its closure state. Historical roots must not resurrect closed holds.
        let mut wrapped = current.clone();
        let mut retained = match record.get("rounds") {
            Some(serde_json::Value::Array(rounds)) => rounds.clone(),
            Some(invalid) => {
                wrapped.insert("rounds".into(), invalid.clone());
                bodies.push(serde_json::to_string(&wrapped).map_err(|e| e.to_string())?);
                Vec::new()
            }
            None => Vec::new(),
        };
        let mut act = record.clone();
        act.remove("rounds");
        act.remove("unarchived_rounds");
        if prior != *event {
            retained.push(serde_json::Value::Object(act));
        }
        wrapped.insert("rounds".into(), serde_json::Value::Array(retained));
        bodies.push(serde_json::to_string(&wrapped).map_err(|e| e.to_string())?);
        let mut snapshot = record.clone();
        snapshot.remove("rounds");
        snapshot.remove("unarchived_rounds");
        if prior == *event {
            snapshot.insert("rounds".into(), serde_json::Value::Array(history));
            bodies.push(serde_json::to_string(&snapshot).map_err(|e| e.to_string())?);
            return Ok(bodies);
        }
        let snapshot = serde_json::Value::Object(snapshot);
        if history.last() != Some(&snapshot) {
            history.push(snapshot);
        }
    }
    Err("review ledger changed during chronology selection".to_string())
}

/// Reconcile review recordings using append evidence, never wall-clock time.
/// Rounds are oldest first and the top-level recording is the latest act.
/// Shared identical recordings connect histories across aliases; unrelated
/// opposing artifacts remain unresolved. Validate all history before reducing.
// trace:BUG-1581 trace:TASK-2964 | ai:codex
pub(crate) fn effective_recordings_for_sha<'a>(
    bodies: impl IntoIterator<Item = &'a str>,
    current_sha: &str,
) -> Result<Vec<JsonObj>, String> {
    let mut at_head: Vec<(VerdictKind, String, JsonObj)> = Vec::new();
    let mut edges = Vec::new();
    let mut chains = Vec::new();
    let mut repeated = Vec::new();
    for body in bodies {
        let value: serde_json::Value = serde_json::from_str(body)
            .map_err(|e| format!("verdict artifact is not valid JSON: {e}"))?;
        let obj = value
            .as_object()
            .ok_or_else(|| "verdict artifact is not a JSON object".to_string())?;
        let mut recordings = Vec::new();
        if let Some(rounds) = obj.get("rounds") {
            let rounds = rounds
                .as_array()
                .ok_or_else(|| "retained `rounds` is not an array".to_string())?;
            for (index, round) in rounds.iter().enumerate() {
                let round = round
                    .as_object()
                    .ok_or_else(|| format!("retained round {} is not a JSON object", index + 1))?;
                recordings.push((round, true));
            }
        }
        recordings.push((obj, false));
        let mut previous = None;
        let mut chain = Vec::new();
        for (recording, retained) in recordings {
            let sha = round_sha(recording).ok_or_else(|| {
                if retained {
                    "retained round has no reviewed_sha/head provenance".to_string()
                } else {
                    "verdict artifact has no reviewed_sha/head provenance".to_string()
                }
            })?;
            let raw = recording
                .get("verdict")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "review recording has no verdict".to_string())?;
            let kind = disposition_verdict(recording);
            if kind == VerdictKind::Unknown {
                return Err(format!("review recording has unrecognised verdict `{raw}`"));
            }
            let reviewer = recording
                .get("recorded_by")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty());
            if retained && reviewer.is_none() {
                return Err("retained round has no recorded_by provenance".to_string());
            }
            if !same_reviewed_sha(&sha, current_sha) {
                continue;
            }
            // Full recording identity avoids conflating repeated acts by the
            // same reviewer. Only the history containers are not act data.
            let mut identity = recording.clone();
            identity.remove("rounds");
            identity.remove("unarchived_rounds");
            let index = match at_head.iter().position(|(_, _, r)| r == &identity) {
                Some(index) => index,
                None => {
                    at_head.push((
                        kind,
                        reviewer.unwrap_or("unknown reviewer").to_string(),
                        identity,
                    ));
                    at_head.len() - 1
                }
            };
            if chain.contains(&index) && !repeated.contains(&index) {
                repeated.push(index);
            }
            chain.push(index);
            if let Some(prev) = previous {
                if prev != index && !edges.contains(&(prev, index)) {
                    edges.push((prev, index));
                }
            }
            previous = Some(index);
        }
        chains.push(chain);
    }
    // Repeated identical acts are distinguishable by append occurrence, not
    // their JSON identity. They cannot supply global identity-only edges;
    // their complete ordered chains establish displacement below instead.
    let edges: Vec<_> = edges
        .into_iter()
        .filter(|(from, to)| !repeated.contains(from) && !repeated.contains(to))
        .collect();
    // A topological walk both detects contradictory append histories and
    // leaves only their latest (sink) recordings in contention.
    let mut incoming = vec![0usize; at_head.len()];
    for &(_, to) in &edges {
        incoming[to] += 1;
    }
    let mut ready: Vec<_> = (0..at_head.len()).filter(|&i| incoming[i] == 0).collect();
    let mut visited = 0;
    while let Some(index) = ready.pop() {
        visited += 1;
        for &(_, to) in edges.iter().filter(|(from, _)| *from == index) {
            incoming[to] -= 1;
            if incoming[to] == 0 {
                ready.push(to);
            }
        }
    }
    if visited != at_head.len() {
        return Err("conflicting review append histories".to_string());
    }
    let is_subsequence = |earlier: &[usize], later: &[usize]| {
        let mut matched = 0;
        for index in later {
            if earlier.get(matched) == Some(index) {
                matched += 1;
            }
        }
        matched == earlier.len()
    };
    let mut effective = Vec::new();
    for chain in &chains {
        let Some(&index) = chain.last() else {
            continue;
        };
        let displaced = edges.iter().any(|(from, _)| *from == index)
            || chains.iter().any(|later| {
                later.last() != Some(&index)
                    && later.len() > chain.len()
                    && is_subsequence(chain, later)
            });
        if !displaced && !effective.contains(&at_head[index].2) {
            effective.push(at_head[index].2.clone());
        }
    }
    if effective.is_empty() && !at_head.is_empty() {
        return Err("conflicting review append histories have no effective recording".to_string());
    }
    Ok(effective)
}

/// Apply the shared append-order selection, preserving each refusal kind.
// trace:TASK-2964 | ai:codex
pub fn reconcile_artifacts_for_sha<'a>(
    bodies: impl IntoIterator<Item = &'a str>,
    current_sha: &str,
) -> Result<Option<VerdictKind>, String> {
    let effective = effective_recordings_for_sha(bodies, current_sha)?;
    let mut approvals = Vec::new();
    let mut blockers = Vec::new();
    let mut rejected = false;
    let mut waiting = false;
    let mut changes = false;
    for recording in effective {
        let kind = disposition_verdict(&recording);
        let reviewer = recording
            .get("recorded_by")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown reviewer")
            .to_string();
        match kind {
            VerdictKind::Approved => approvals.push(reviewer),
            VerdictKind::RequestChanges | VerdictKind::Rejected => {
                rejected |= kind == VerdictKind::Rejected;
                changes = true;
                blockers.push(reviewer);
            }
            VerdictKind::Waiting => {
                waiting = true;
                blockers.push(reviewer);
            }
            VerdictKind::Unknown => unreachable!(),
        }
    }
    approvals.sort();
    approvals.dedup();
    blockers.sort();
    blockers.dedup();
    if approvals
        .iter()
        .any(|approved| blockers.iter().any(|blocked| approved != blocked))
    {
        return Err(format!(
            "conflicting review verdicts at {}: approved by {}; blocked by {}",
            short_sha(current_sha),
            approvals.join(", "),
            blockers.join(", ")
        ));
    }
    if rejected {
        Ok(Some(VerdictKind::Rejected))
    } else if changes {
        Ok(Some(VerdictKind::RequestChanges))
    } else if waiting {
        Ok(Some(VerdictKind::Waiting))
    } else if !approvals.is_empty() {
        Ok(Some(VerdictKind::Approved))
    } else {
        Ok(None)
    }
}

fn surviving_against_previous_round(
    obj: &serde_json::Map<String, serde_json::Value>,
    current: &[String],
) -> Vec<String> {
    if current.is_empty() {
        return Vec::new();
    }
    let rounds: Vec<&JsonObj> = obj
        .get("rounds")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|r| r.as_object()).collect())
        .unwrap_or_default();
    let current_sha = round_sha(obj);
    // A finding SURVIVED only if the implementer pushed new code and it is
    // still there. Two reviewers recording at one head is a collision, not a
    // round, so a predecessor must sit at a DIFFERENT commit — otherwise the
    // second reviewer's overlapping findings would all read as survivors and
    // send someone to rewrite a brief that was fine. An unidentifiable round
    // cannot be established as a different commit, so it is not a predecessor.
    let Some(previous_sha) = rounds
        .iter()
        .rev()
        .filter_map(|r| round_sha(r))
        .find(|sha| Some(sha) != current_sha.as_ref())
    else {
        return Vec::new();
    };
    // Every round at that commit, unioned: a finding either reviewer raised
    // there and that is still open now did survive the round.
    let previous: Vec<String> = rounds
        .iter()
        .filter(|r| round_sha(r).as_deref() == Some(previous_sha.as_str()))
        .flat_map(|r| round_findings(r))
        .collect();
    current
        .iter()
        .filter(|f| previous.iter().any(|p| p == *f))
        .cloned()
        .collect()
}

/// Read the recorded verdict for `spec`, if any.
pub fn read_recorded_verdict(project_root: &Path, spec: &str) -> Option<RecordedVerdict> {
    // Read every source through the same effective-source annotation check.
    // trace:BUG-2525 | ai:codex
    parse_recorded_verdict(&current_verdict(project_root, spec)?.body)
}

/// [`read_recorded_verdict`] as it concerns change `pr` at `head`. A spec key
/// is shared by every change that ships the spec; once `pr` has a verdict of
/// its own on the ledger, the spec key answers with the verdicts recorded
/// for `pr` and not with whichever change was reviewed last.
// trace:BUG-2570 | ai:claude
pub(crate) fn read_recorded_verdict_for_change(
    project_root: &Path,
    key: &str,
    pr: u64,
    head: Option<&str>,
) -> Option<RecordedVerdict> {
    use crate::gate::ledger::{project, ChangeKey};
    if ChangeKey::parse(key).is_some() || !project::change_has_verdict(project_root, pr) {
        return read_recorded_verdict(project_root, key);
    }
    project::newest_verdict_event_for_change(project_root, key, pr, head)
        .and_then(|event| event.verdict_record().and_then(parse_ledger_record))
}

/// A verdict record carried on the gate ledger, parsed like a file body.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn parse_ledger_record(record: &JsonObj) -> Option<RecordedVerdict> {
    parse_recorded_verdict(&serde_json::to_string(record).ok()?)
}

/// Read-through of the legacy files (M1): the ledger answers where the file
/// is missing, older, or the same round (slice 2: the ledger is the only
/// writer, so its copy is the one later events annotate).
///
/// Order uses primary-side time only. A ledger verdict counts as of the
/// earlier of the ledger's own `at` (stamped on append) and the record's
/// `recorded_at`: the `at` bound stops a reviewer's future-dated record from
/// shadowing later verdicts, the `recorded_at` bound stops a late collection
/// from passing off an old round as new. The same round on both sides (equal
/// `recorded_at`) is the ledger's. `path` is the file `legacy` was read from, or the
/// key's current file when there is no legacy record ([`ledger_supersedes`]).
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn newer_of(
    path: &Path,
    legacy: Option<RecordedVerdict>,
    ledger: Option<&crate::gate::ledger::GateEvent>,
) -> Option<RecordedVerdict> {
    match ledger {
        Some(event) if ledger_supersedes(path, legacy.as_ref(), event) => {
            event.verdict_record().and_then(parse_ledger_record)
        }
        _ => legacy,
    }
}

/// [`newer_of`]'s ordering as a predicate: does the ledger verdict `event`
/// answer instead of `file`, the parsed legacy record read from `path`
/// (`None` = the reader holds no record; `path` is then the key's current
/// file)? Every reader that sees both a file and the ledger asks this one
/// question, so the rules hold everywhere (M1 rounds 3 and 8):
/// - a stale file does not hide a newer ledger-only verdict;
/// - a file at `path` that exists but the anchored reader refuses
///   (TASK-1801), or that does not parse, is evidence every gate fails
///   closed on, and the ledger never answers in its place;
/// - a file with no `recorded_at` is dated by its mtime, so a hand-written
///   file newer than the ledger's round is not outranked by it; with no
///   readable mtime either, the file is kept;
/// - the same round on both sides is the ledger's (M1 slice 2): the ledger
///   is the only writer, so its copy is the one later events annotate (a
///   merge close), and the legacy file is the round's import.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 trace:TASK-1801 | ai:claude
pub(crate) fn ledger_supersedes(
    path: &Path,
    file: Option<&RecordedVerdict>,
    event: &crate::gate::ledger::GateEvent,
) -> bool {
    if verdict_file_refused(path) {
        return false;
    }
    let Some(led) = event.verdict_record().and_then(parse_ledger_record) else {
        return false;
    };
    let Some(file) = file else {
        let unparseable = read_verdict_body(path)
            .ok()
            .is_some_and(|body| parse_recorded_verdict(&body).is_none());
        return !unparseable;
    };
    // An annotation may retire only the exact legacy source it observed.
    // Equal timestamps alone cannot retire a subsequently replaced record.
    // trace:BUG-2525 | ai:codex
    if let Some(source) = event
        .verdict_record()
        .and_then(|r| r.get("terminal_wait_source"))
    {
        return read_verdict_body(path)
            .ok()
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
            .as_ref()
            == Some(source);
    }
    if file.recorded_at.is_some() && file.recorded_at == led.recorded_at {
        return true;
    }
    let file_time = rfc3339(file.recorded_at.as_deref()).or_else(|| {
        verdict_file_modified(path)
            .map(|mtime| chrono::DateTime::<chrono::Utc>::from(mtime).fixed_offset())
    });
    match (file_time, ledger_order_time(event)) {
        (Some(f), Some(l)) => l > f,
        _ => false,
    }
}

fn rfc3339(s: Option<&str>) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    s.and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
}

/// When a ledger verdict counts as recorded, in primary-side time only: the
/// earlier of the ledger's own `at` (stamped on append) and the record's
/// `recorded_at`, so neither a future-dated record nor a late collection of
/// an old round can pass as newer than it is.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn ledger_order_time(
    event: &crate::gate::ledger::GateEvent,
) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let recorded = event
        .verdict_record()
        .and_then(|r| r.get("recorded_at"))
        .and_then(|v| v.as_str());
    match (rfc3339(Some(&event.at)), rfc3339(recorded)) {
        (Some(at), Some(recorded)) => Some(at.min(recorded)),
        (at, recorded) => at.or(recorded),
    }
}

/// The body a single-key reader should weigh for `key`: the legacy file's
/// `file_body` unless the ledger (shared by `start`) holds a newer verdict
/// ([`ledger_supersedes`]), or the ledger's record when there is no file. A
/// file that exists but does not parse is kept: it is evidence the reader
/// must fail closed on, and the ledger does not paper over it.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[cfg(test)]
pub(crate) fn current_verdict_body(
    start: &Path,
    key: &str,
    file_body: Option<String>,
) -> Option<String> {
    choose_current(start, key, verdict_path(start, key), file_body).map(|c| c.body)
}

/// The body a single-key reader weighs for the verdict file at `path`
/// (`<root>/.aida/review-verdicts/<KEY>.json`); `None` when neither the file
/// nor the ledger holds a record.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn current_verdict_body_at(path: &Path) -> Option<String> {
    current_verdict_at(path).map(|c| c.body)
}

/// Where the record a reader weighed came from.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VerdictSource {
    /// The legacy verdict file at this path.
    File(PathBuf),
    /// Event `seq` on the change's gate ledger file.
    Ledger { file: PathBuf, seq: u64 },
}

impl VerdictSource {
    /// `path` for a file, `path#seq` for a ledger event.
    pub(crate) fn display(&self) -> String {
        match self {
            Self::File(path) => path.display().to_string(),
            Self::Ledger { file, seq } => format!("{}#{seq}", file.display()),
        }
    }

    pub(crate) fn is_ledger(&self) -> bool {
        matches!(self, Self::Ledger { .. })
    }
}

/// The record a single-key reader weighs ([`current_verdict_at`]'s
/// choice), with where it came from and when it counts as written: the
/// file's mtime, or the ledger event's primary-side order time
/// ([`ledger_order_time`]).
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[derive(Debug, Clone)]
pub(crate) struct CurrentVerdict {
    pub body: String,
    pub source: VerdictSource,
    pub written_at: Option<std::time::SystemTime>,
}

/// The current verdict for `key`, read from `start` (any checkout sharing
/// the ledger): the newer of the legacy file and the ledger.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn current_verdict(start: &Path, key: &str) -> Option<CurrentVerdict> {
    let path = verdict_path(start, key);
    let file_body = read_verdict_body(&path).ok();
    choose_current(start, key, path, file_body)
}

/// A retained record with optional ledger spec and timestamp context.
pub(crate) type HistoricalVerdict = (JsonObj, Option<String>, Option<String>);

/// Observational history union: retained legacy artifacts and checked ledger
/// acts. Consumers deduplicate by recording identity, retaining copied spec types.
/// This does not select a verdict or grant gate authority.
// trace:TASK-3813 | ai:codex
pub(crate) fn verdict_history(
    start: &Path,
    key: &str,
    events: &[super::ledger::GateEvent],
) -> Result<Vec<HistoricalVerdict>, String> {
    verdict_history_with_archive(start, key, events, archived_recordings)
}

/// Observational history for reviewer calibration. Archive budget exhaustion
/// makes the whole history unavailable, even if some records were readable.
// trace:TASK-4230 BUG-2832 | ai:codex
pub(crate) fn bounded_verdict_history(
    start: &Path,
    key: &str,
    events: &[super::ledger::GateEvent],
) -> Result<Vec<HistoricalVerdict>, String> {
    verdict_history_with_archive(start, key, events, bounded_archived_recordings)
}

fn verdict_history_with_archive(
    start: &Path,
    key: &str,
    events: &[super::ledger::GateEvent],
    archive: impl FnOnce(&Path) -> Result<Vec<serde_json::Value>, String>,
) -> Result<Vec<HistoricalVerdict>, String> {
    let path = verdict_path(start, key);
    let mut history = archive(&path)?;
    match read_verdict_body(&path) {
        Ok(body) => history.push(
            serde_json::from_str(&body).map_err(|e| format!("invalid verdict history: {e}"))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let mut records = Vec::new();
    for value in history {
        records.push((
            value
                .as_object()
                .ok_or("invalid verdict history object")?
                .clone(),
            None,
            None,
        ));
    }
    for event in events.iter().filter(|e| !e.is_spec_only()) {
        if let Some(record) = event.verdict_record() {
            records.push((record.clone(), event.spec.clone(), Some(event.at.clone())));
        }
    }
    Ok(records)
}

/// Strict read of the legacy verdict file at `path`: `Ok(None)` only when
/// nothing (not even a dangling link) is there; an unreadable or
/// unparseable file is an error, never absence.
// trace:STORY-2691 | ai:codex
fn checked_legacy_verdict_body(path: &Path) -> std::io::Result<Option<String>> {
    match read_verdict_body(path) {
        Ok(body) if parse_recorded_verdict(&body).is_none() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid verdict {}", path.display()),
        )),
        Ok(body) => Ok(Some(body)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The canonical legacy verdict file for `key` on its own, read strictly.
/// For guards that must weigh the file even where the current projection
/// lets another source outrank it (a protected head refuses if ANY source
/// approves it); readers wanting the current verdict use
/// [`checked_current_verdict`].
// trace:BUG-2618 | ai:claude
pub(crate) fn checked_legacy_verdict(
    start: &Path,
    key: &str,
) -> std::io::Result<Option<RecordedVerdict>> {
    Ok(checked_legacy_verdict_body(&verdict_path(start, key))?
        .and_then(|body| parse_recorded_verdict(&body)))
}

/// Error-aware current projection for gates that must distinguish missing
/// evidence from refused or malformed evidence. Never hide an unsafe legacy
/// artifact behind a ledger verdict.
// trace:STORY-2691 | ai:codex
pub(crate) fn checked_current_verdict(
    start: &Path,
    key: &str,
) -> std::io::Result<Option<RecordedVerdict>> {
    let path = verdict_path(start, key);
    let file_body = checked_legacy_verdict_body(&path)?;
    choose_current(start, key, path, file_body)
        .map(|current| {
            parse_recorded_verdict(&current.body).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid projected verdict")
            })
        })
        .transpose()
}

/// [`current_verdict`] for the verdict file at `path`. Only the canonical
/// layout `<root>/.aida/review-verdicts/<KEY>.json` has a ledger
/// counterpart; any other path (a per-commit archive, a sibling checkout's
/// file) is read as the file alone.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn current_verdict_at(path: &Path) -> Option<CurrentVerdict> {
    let file_body = read_verdict_body(path).ok();
    match canonical_verdict_key(path) {
        Some((root, key)) => choose_current(&root, &key, path.to_path_buf(), file_body),
        None => file_body.map(|body| CurrentVerdict {
            body,
            written_at: verdict_file_modified(path),
            source: VerdictSource::File(path.to_path_buf()),
        }),
    }
}

/// [`current_verdict_at`] for a review launched at `since`: a ledger record
/// written before `since` is a previous round, not this review's answer, and
/// yields `None`. A review clears the verdict file before the reviewer runs,
/// so a file is always this round's; the ledger is never cleared. `None` for
/// `since` applies no bound.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn current_verdict_since(
    path: &Path,
    since: Option<std::time::SystemTime>,
) -> Option<CurrentVerdict> {
    let current = current_verdict_at(path)?;
    let stale = since.is_some_and(|since| current.written_at.is_none_or(|at| at < since));
    if current.source.is_ledger() && stale {
        return None;
    }
    Some(current)
}

/// The root and key of a verdict path in the canonical layout.
pub(crate) fn canonical_verdict_key(path: &Path) -> Option<(PathBuf, String)> {
    let key = path.file_stem()?.to_str()?.to_string();
    let dir = path.parent()?;
    let aida = dir.parent()?;
    if dir.file_name()? != "review-verdicts" || aida.file_name()? != ".aida" {
        return None;
    }
    Some((aida.parent()?.to_path_buf(), key))
}

fn choose_current(
    start: &Path,
    key: &str,
    path: PathBuf,
    file_body: Option<String>,
) -> Option<CurrentVerdict> {
    // trace:STORY-2492 | ai:codex — canonical publications override the local derived view.
    if let Some(remote) = super::review_publication::current(start, &[key]) {
        let local = file_body.as_deref().and_then(parse_recorded_verdict);
        let synced = parse_recorded_verdict(&remote.body);
        if let (Some(local), Some(synced)) = (local, synced) {
            if let Some(report) = super::review_publication::disagreement(key, &local, &synced) {
                super::review_publication::report(report);
            }
        }
        return Some(terminal_wait_overlay(start, key, remote));
    }
    choose_local_current(start, key, path, file_body)
        .map(|current| terminal_wait_overlay(start, key, current))
}

/// Raw local handoff/ledger evidence for reviewer shutdown only. Signed
/// publications and lifecycle overlays omit the child grant or replace the
/// recording, so they cannot establish this launch's completion. Acceptance
/// continues to use the effective verdict readers.
// trace:BUG-2546 | ai:codex
pub(crate) fn local_completion_verdict(start: &Path, key: &str) -> Option<CurrentVerdict> {
    let path = verdict_path(start, key);
    let file_body = read_verdict_body(&path).ok();
    choose_local_current(start, key, path, file_body)
}

fn choose_local_current(
    start: &Path,
    key: &str,
    path: PathBuf,
    file_body: Option<String>,
) -> Option<CurrentVerdict> {
    // A current file that exists but the anchored reader refuses (unreadable,
    // or a linked file or directory) is not evidence, and the ledger must not
    // answer in its place: every gate fails closed on it (TASK-1801).
    // trace:TASK-1801 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    if file_body.is_none() && std::fs::symlink_metadata(&path).is_ok() {
        return None;
    }
    let parsed = file_body.as_deref().map(parse_recorded_verdict);
    let from_file = |body: String| CurrentVerdict {
        body,
        written_at: verdict_file_modified(&path),
        source: VerdictSource::File(path.clone()),
    };
    if matches!(parsed, Some(None)) {
        return file_body.map(from_file);
    }
    let parsed = parsed.flatten();
    // Order the source round against the file before applying its exact closure.
    // trace:BUG-2525 | ai:codex
    let ledger = crate::gate::ledger::project::newest_review_event(start, key)
        .filter(|event| ledger_supersedes(&path, parsed.as_ref(), event))
        .and_then(|event| {
            let body = serde_json::to_string(event.verdict_record()?).ok()?;
            let store = crate::gate::ledger::store_root(start).ok()?;
            Some(CurrentVerdict {
                body,
                written_at: ledger_order_time(&event).map(std::time::SystemTime::from),
                source: VerdictSource::Ledger {
                    file: crate::gate::ledger::project::event_file(&store, &event),
                    seq: event.seq,
                },
            })
        });
    ledger.or_else(|| file_body.map(from_file))
}

/// Read the recorded verdict of ONE requirement known by several labels (its
/// agreed id and its spec id), which callers read off the same requirement.
///
/// BUG-2403: this used to take the first label that answered, so a stale
/// friendly-label record overrode a later canonical one. Every label's
/// current record is now compared ([`crate::gate::review_alias`]) and the
/// newest answers. Ambiguous or refused evidence yields only a blocking
/// candidate, never an approval (fail closed for every `Option` caller).
// trace:BUG-2403 | ai:claude
pub fn read_recorded_verdict_any(project_root: &Path, ids: &[&str]) -> Option<RecordedVerdict> {
    crate::gate::review_alias::select_verdict(project_root, ids).fail_closed()
}

/// Write (or update) the verdict record for `spec`, preserving any fields the
/// reviewer skill already wrote that this call does not set. Returns the path.
/// STORY-1391: move the round currently at the top level into the append-only
/// `rounds` array, before `record_verdict` overwrites it.
///
/// A round is worth keeping only if it actually recorded a verdict; a partial
/// artifact with no `verdict` field is not a round.
///
/// A round is identified by the head it REVIEWED, not by when it was recorded.
/// `record_verdict` stamps `recorded_at` to now on every call, so keying on the
/// timestamp would make every re-record look like a new round — a reviewer
/// correcting its own summary before the head moves would manufacture one, and
/// `findings_surviving_round` would then report its own findings as surviving.
///
/// The head is read from `reviewed_sha` OR the older `head` key. Measured over
/// the 501 verdict files on disk: 40 carry `reviewed_sha`, 42 carry `head`, and
/// 419 carry neither. Keying on `reviewed_sha` alone would cover 8% of them.
///
/// When NEITHER key is present the round is unidentifiable, and this REFUSES to
/// archive rather than archiving blind. Archiving an unidentifiable round makes
/// a re-record its own predecessor, so every finding reads as surviving — and a
/// false survivor sends someone to rewrite a brief that was fine, which is the
/// exact harm this spec exists to prevent. A missed survivor costs one wasted
/// round; a false one corrupts the signal. The asymmetry decides it.
///
/// The unidentifiable case is live rather than historical: the PR-keyed
/// handshake writer still emits verdicts with no reviewed commit recorded.
// trace:BUG-1466 trace:STORY-1391 trace:TASK-1766 | ai:claude
fn archive_current_round(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    incoming: &RecordingKey,
) {
    let Some(verdict) = obj.get("verdict").and_then(|v| v.as_str()) else {
        return;
    };
    if verdict.trim().is_empty() {
        return;
    }
    let mut snapshot = obj.clone();
    snapshot.remove("rounds");
    snapshot.remove("unarchived_rounds");
    // Retain iff something would otherwise be LOST. An immediately repeated
    // unattested semantic recording carries nothing new; anything else does,
    // including a second reviewer at the SAME commit, the collision this spec
    // exists for and the one case an is-it-the-same-head test cannot see.
    let key = recording_key(&snapshot);
    // trace:STORY-2696 | ai:codex — an attested repeat replaces the
    // receipt/timestamp identity even when its review signal is unchanged.
    // Retain the displaced act so stale aliases connect to later policy changes.
    if &key == incoming && !snapshot.contains_key(ATTESTATION_KEY) {
        return;
    }
    if round_sha(obj).is_none() {
        // Unidentifiable round — see the note above. Refusing to push to
        // `rounds` avoids false surviving-finding attribution, while
        // counting the displaced round preserves `record_outcome`'s round
        // number when a commit-identified review replaces a PR-keyed
        // handshake verdict.
        let prev = obj
            .get("unarchived_rounds")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        obj.insert(
            "unarchived_rounds".to_string(),
            serde_json::Value::Number((prev + 1).into()),
        );
        return;
    }
    let mut rounds = obj
        .get("rounds")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    // trace:STORY-2696 | ai:codex — repeated policy toggles can revisit a
    // semantic key while displacing a distinct act. Preserve that act so stale
    // aliases remain connected to the later recording by append evidence.
    if rounds.iter().any(|r| r.as_object() == Some(&snapshot)) {
        return;
    }
    rounds.push(serde_json::Value::Object(snapshot));
    obj.insert("rounds".to_string(), serde_json::Value::Array(rounds));
}

/// STORY-1391: findings in `current` that also appeared in the most recent
/// archived round.
///
/// Deliberately compares the PREVIOUS round only, not every round: a finding
/// that appeared in round 1, was fixed in round 2 and regressed in round 3 is a
/// regression, not a surviving finding, and the two want different responses.
///
/// Matching is exact after trimming. A reviewer that rewords a finding defeats
/// this, which is a known limit and preferable to fuzzy matching that would
/// report unrelated findings as survivors — a false survivor sends someone to
/// rewrite a brief that was fine.
// trace:STORY-1391 | ai:claude
// trace:TASK-1581 | ai:antigravity — test-only body-string projection; the
// production path reads `surviving_findings` from `parse_recorded_verdict`,
// and both share `surviving_against_previous_round`.
#[cfg(test)]
pub fn findings_surviving_round(body: &str) -> Vec<String> {
    let Ok(serde_json::Value::Object(obj)) = serde_json::from_str(body) else {
        return Vec::new();
    };
    let current: Vec<String> = obj
        .get("findings")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    surviving_against_previous_round(&obj, &current)
}

/// Resolve `raw` (full or abbreviated) to the full 40-character commit sha
/// `git` knows it by, or `None` when this repo cannot resolve it (never seen
/// the commit, a deleted/never-fetched branch, or `raw` is not a revision at
/// all). Never panics, never shells out to anything but `git`, and never
/// blocks a caller on a slow or missing repo: `git` failing to run at all is
/// indistinguishable from it saying "no such commit" here, both `None`.
///
/// Shared by the write-boundary normalization in [`record_verdict`]
/// (BUG-1516 criterion 2) and [`backfill_abbreviated_shas`] (criterion 3) —
/// "the two criteria want the same helper," per the spec's own comment
/// thread, so one bug in commit resolution cannot diverge between them.
// trace:BUG-1516 | ai:claude
fn resolve_full_sha(project_root: &Path, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            // trace:BUG-1622 | ai:claude
            crate::gate::kernel_deps::END_OF_OPTIONS,
            &format!("{raw}^{{commit}}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // git rev-parse always emits the full object name for `^{commit}`, but
    // guard the length anyway — treating a partial or malformed answer as
    // "resolved" would be worse than leaving the original string alone.
    if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(sha)
    } else {
        None
    }
}

/// One-time repair for BUG-1516 criterion 3: sweep every verdict file under
/// `.aida/review-verdicts/` and, for each abbreviated `reviewed_sha`, either
/// expand it to the full 40-character sha (when this repo can still resolve
/// the commit) or mark it explicitly unresolvable (when it cannot) — never
/// silently drop the original value either way. A sha that is already full,
/// or a file with no `reviewed_sha` at all, is left untouched.
///
/// Not run automatically anywhere; it is exposed for an operator to invoke
/// deliberately against a real, live corpus — see `aida review normalize-
/// shas`. Deliberately conservative: this NEVER rewrites `.aida/review-
/// verdicts/` files on its own initiative, because those files are live
/// coordination state other seats may be reading and writing concurrently.
// trace:BUG-1516 | ai:claude
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShaBackfillReport {
    /// Files whose abbreviated `reviewed_sha` was expanded to the full sha.
    pub resolved: Vec<String>,
    /// Files whose abbreviated `reviewed_sha` could not be resolved in this
    /// repo — marked `reviewed_sha_unresolvable: true`, original value kept.
    pub unresolvable: Vec<String>,
    /// Files that already carried a full 40-character sha.
    pub already_full: usize,
    /// Files with no `reviewed_sha` at all (nothing for this sweep to do).
    pub skipped_no_sha: usize,
}

pub fn backfill_abbreviated_shas(
    project_root: &Path,
    dry_run: bool,
) -> std::io::Result<ShaBackfillReport> {
    let mut report = ShaBackfillReport::default();
    let dir = project_root.join(".aida").join("review-verdicts");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(report);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(body) = read_verdict_body(&path) else {
            continue;
        };
        let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(&body) else {
            continue;
        };
        let Some(sha) = obj
            .get("reviewed_sha")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            report.skipped_no_sha += 1;
            continue;
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if sha.len() == 40 {
            report.already_full += 1;
            continue;
        }
        match resolve_full_sha(project_root, &sha) {
            Some(full) => {
                obj.insert("reviewed_sha".to_string(), serde_json::Value::String(full));
                obj.remove("reviewed_sha_unresolvable");
                report.resolved.push(name);
            }
            None => {
                obj.insert(
                    "reviewed_sha_unresolvable".to_string(),
                    serde_json::Value::Bool(true),
                );
                report.unresolvable.push(name);
            }
        }
        if !dry_run {
            let body = serde_json::to_string_pretty(&serde_json::Value::Object(obj))
                .unwrap_or_else(|_| "{}".to_string());
            write_verdict_atomic(&path, &format!("{body}\n"))?;
        }
    }
    Ok(report)
}

pub fn record_verdict(
    project_root: &Path,
    spec: &str,
    verdict: Option<&str>,
    reviewed_sha: Option<&str>,
    reviewed_branch: Option<&str>,
    summary: Option<&str>,
    findings: &[String],
    recorded_by: &str,
) -> std::io::Result<PathBuf> {
    let path = verdict_path(project_root, spec);
    record_verdict_at_path(
        project_root,
        &path,
        verdict,
        reviewed_sha,
        reviewed_branch,
        summary,
        findings,
        recorded_by,
    )
}

/// Build the verdict JSON object for `path` without writing it. Split out of
/// [`record_verdict_at_path`] so a caller that must layer extra fields onto
/// the same record (the orchestrator's phase-3 handshake adds `mode`) can do
/// so before the single durable write, instead of writing once and then
/// read-modify-writing the same path again — every extra write to one path
/// is another window for BUG-1571's "reported written, wasn't" failure mode.
// trace:BUG-1571 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_verdict_object(
    project_root: &Path,
    path: &Path,
    verdict: Option<&str>,
    reviewed_sha: Option<&str>,
    reviewed_branch: Option<&str>,
    summary: Option<&str>,
    findings: &[String],
    recorded_by: &str,
) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    build_verdict_object_with_policy(
        project_root,
        path,
        verdict,
        reviewed_sha,
        reviewed_branch,
        summary,
        findings,
        recorded_by,
        None,
    )
}

// trace:BUG-2527 | ai:claude
/// Refusal shown when an explicit `approved` would otherwise be recorded as a
/// different verdict because blocking findings survive this round.
pub(crate) const EXPLICIT_APPROVAL_REFUSAL: &str =
    "cannot record approved: unresolved review findings require request-changes; \
     to clear resolved carried findings, pass --finding \"\"; otherwise replace them \
     with findings carrying explicit non-blocking dispositions";

// trace:STORY-2696 | ai:codex
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_verdict_object_with_policy(
    project_root: &Path,
    path: &Path,
    verdict: Option<&str>,
    reviewed_sha: Option<&str>,
    reviewed_branch: Option<&str>,
    summary: Option<&str>,
    findings: &[String],
    recorded_by: &str,
    carry_eligible: Option<bool>,
) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    build_verdict_object_with_effective(
        project_root,
        path,
        verdict,
        reviewed_sha,
        reviewed_branch,
        summary,
        findings,
        recorded_by,
        carry_eligible,
        &crate::gate::kernel_deps::review_blocking::effective(project_root),
    )
}

/// [`build_verdict_object_with_policy`] under a caller-held policy snapshot,
/// so the recorder's kind/authority routing and the record it writes are
/// decided by one read of the default-branch policy. The snapshot decides
/// both the new findings and any the record inherits.
// trace:STORY-2913 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_verdict_object_with_effective(
    project_root: &Path,
    path: &Path,
    verdict: Option<&str>,
    reviewed_sha: Option<&str>,
    reviewed_branch: Option<&str>,
    summary: Option<&str>,
    findings: &[String],
    recorded_by: &str,
    carry_eligible: Option<bool>,
    effective: &crate::gate::kernel_deps::review_blocking::Effective,
) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    // trace:TASK-3814 | ai:codex
    let policy_findings =
        crate::gate::kernel_deps::review_blocking::apply_policy(effective, findings, &[]);
    let findings = policy_findings.as_slice();
    // trace:BUG-2500 | ai:codex
    if verdict.is_some_and(|v| VerdictKind::parse(v) == VerdictKind::Waiting)
        && (summary.is_none_or(|s| s.trim().is_empty()) || !findings.is_empty())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "waiting requires a dependency/actor/resume summary and no substantive findings",
        ));
    }
    // Fix-day 2026-10-07: newly authored records need actual recorder
    // provenance. Historical missing metadata is never inferred here.
    if recorded_by.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "review recording requires non-empty recorded_by provenance",
        ));
    }
    // M1 slice 2: the record this one builds on is the current one the
    // gates weigh (ledger, legacy file read through), not a file alone.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let mut obj = read_current_verdict_object(path)?;
    // BUG-1516 criterion 2: normalize AT THE WRITE BOUNDARY rather than
    // teaching every comparison site to tolerate an abbreviated sha. One
    // writer (the drain's forge-resolved head) already always writes full;
    // every abbreviated record on disk came from a caller-supplied sha
    // (a human or seat pasting a short `git rev-parse` / `gh` value)
    // passed straight through. Best-effort: a sha this repo cannot resolve
    // (a deleted branch, a sha from a different clone) is kept verbatim
    // rather than dropped — recording a verdict must never fail just
    // because an unrelated git lookup could not run.
    // trace:BUG-1516 | ai:claude
    let reviewed_sha = reviewed_sha
        .map(str::trim)
        .filter(|s| !s.is_empty())
        // Kept verbatim only when it is a commit ID: a value that later
        // reaches `git diff` must never be readable as an option.
        // trace:BUG-1622 | ai:claude
        .and_then(|s| {
            resolve_full_sha(project_root, s)
                .or_else(|| crate::gate::kernel_deps::is_hex_sha(s).then(|| s.to_string()))
        });
    let reviewed_sha = reviewed_sha.as_deref();
    // STORY-1391: a finding that survives a round is evidence about the BRIEF,
    // and nothing could detect it because this function overwrote the prior
    // round in place. Snapshot the round being replaced into `rounds` first, so
    // the comparison is possible at all. Append-only; the current round stays
    // at the top level so every existing reader is untouched.
    // trace:STORY-1391 | ai:claude
    // trace:STORY-2698 | ai:codex
    let (incoming_texts, incoming_metadata) = finding_values(findings);
    let mut incoming = serde_json::json!({
        "reviewed_sha": reviewed_sha, "recorded_by": recorded_by.trim(),
        "verdict": verdict.unwrap_or_default(), "findings": incoming_texts,
        "finding_dispositions": incoming_metadata,
    });
    if findings.is_empty() {
        for key in ["findings", "finding_dispositions"] {
            if let Some(value) = obj.get(key) {
                incoming[key] = value.clone();
            }
        }
        // trace:STORY-2913 | ai:claude — inherited findings are decided by
        // the current policy, never trusted at their stored disposition.
        reapply_policy_to_stored_findings(incoming.as_object_mut().unwrap(), effective);
    }
    if let Some(word) = disposition_verdict(incoming.as_object().unwrap()).canonical() {
        incoming["verdict"] = word.into();
    }
    // Compare incoming policy before archiving the previous attestation.
    incoming[ATTESTATION_KEY] = serde_json::json!({"carry_eligible":
    carry_eligible.unwrap_or_else(|| {
        if verdict.map(str::trim).is_some_and(|word| !word.is_empty()) {
            true
        } else {
            recording_carry_eligible(&obj)
        }
    })});
    let incoming_key = recording_key(incoming.as_object().unwrap());
    archive_current_round(&mut obj, &incoming_key);
    // BUG-1918: a new verdict word is a new act of review; it must not
    // inherit the previous recorder's attestation. Only `aida review record`
    // writes one, after this builder returns. A provenance-only stamp
    // (`verdict == None`) keeps it — the attestation's own `sha` stops it
    // vouching for a different commit.
    // trace:BUG-1918 | ai:claude
    if verdict.map(str::trim).is_some_and(|w| !w.is_empty()) {
        obj.remove(ATTESTATION_KEY);
    }
    // BUG-1529 review fix: a close belongs to the round it closed. A new
    // round of review must not inherit it, or a fresh refusal reads as
    // resolved. trace:BUG-1529 | ai:claude
    // A new round must not inherit a previous recorder's release authority.
    // trace:STORY-1687 | ai:codex
    obj.remove("release_grant");
    obj.remove("closed_by_merge");
    obj.remove("closed_at");
    // A fresh review is not the lifecycle annotation it replaces.
    // trace:BUG-2525 | ai:codex
    obj.remove("terminal_wait_source");
    obj.remove("terminal_wait_key");
    // BUG-1505: every writer persists the canonical spelling, produced by the
    // one shared function rather than by each writer agreeing to be careful.
    // When the caller supplies no verdict (the drain stamping provenance onto
    // a reviewer-written file), the word already on disk is canonicalized in
    // place — that is how `aida drain reviewer` stops persisting whatever
    // spelling the reviewer phase produced. An unrecognised word is kept
    // verbatim: it has no canonical form, and readers treat it as Unknown.
    // trace:BUG-1505 | ai:claude
    let verdict_word = verdict
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            obj.get("verdict")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .map(|w| canonical_verdict_word(&w));
    let mut set = |k: &str, v: Option<&str>| {
        if let Some(v) = v.map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert(k.to_string(), serde_json::Value::String(v.to_string()));
        }
    };
    set("verdict", verdict_word.as_deref());
    set("reviewed_sha", reviewed_sha);
    set("reviewed_branch", reviewed_branch);
    set("summary", summary);
    set("recorded_by", Some(recorded_by));
    set(
        "recorded_at",
        Some(chrono::Utc::now().to_rfc3339().as_str()),
    );
    // trace:STORY-2698 | ai:codex
    let clear_findings = !findings.is_empty() && findings.iter().all(|s| s.trim().is_empty());
    let (findings, metadata) = finding_values(findings);
    if clear_findings {
        for key in [
            "findings",
            "blocking_findings",
            "finding_dispositions",
            "finding_classes",
            "inherited_findings",
        ] {
            obj.remove(key);
        }
    }
    // A fresh reviewer act retries a pending delivery rather than inheriting it.
    if verdict.is_some() {
        obj.remove("sweep_pending");
    }
    if !findings.is_empty() {
        obj.insert("finding_dispositions".into(), metadata.into());
    }
    if verdict_word.as_deref() == Some("waiting") {
        for key in [
            "findings",
            "blocking_findings",
            "finding_classes",
            "finding_dispositions",
            "inherited_findings",
        ] {
            obj.remove(key);
        }
    } else if !findings.is_empty() {
        // trace:STORY-2698 | ai:codex — replaced aliases survive only in rounds.
        obj.remove("blocking_findings");
        obj.insert("findings".to_string(), serde_json::Value::Array(findings));
        // STORY-1417: `finding_classes` is positional against `findings`, so
        // new findings invalidate the old classes. A caller that has classes
        // for these findings re-applies them via
        // `review_classes::apply_finding_classes`.
        // trace:STORY-1417 | ai:claude
        obj.remove("finding_classes");
        obj.remove("inherited_findings");
    } else if obj.contains_key("findings") {
        // trace:BUG-1799 | ai:antigravity
        obj.insert(
            "inherited_findings".to_string(),
            serde_json::Value::Bool(true),
        );
        // trace:STORY-2913 | ai:claude — the retained findings carry the
        // dispositions the current policy gives them, as `incoming` did.
        reapply_policy_to_stored_findings(&mut obj, effective);
    }
    let effective = disposition_verdict(&obj);
    // trace:BUG-2527 | ai:codex
    // An explicit approval must not silently become a refusal when findings
    // (including legacy aliases) survive this round.
    if verdict.is_some_and(|word| VerdictKind::parse(word) == VerdictKind::Approved)
        && effective != VerdictKind::Approved
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            EXPLICIT_APPROVAL_REFUSAL,
        ));
    }
    if matches!(
        effective,
        VerdictKind::Approved | VerdictKind::RequestChanges
    ) {
        obj.insert("verdict".into(), effective.canonical().unwrap().into());
    }
    Ok(obj)
}

/// BUG-2403: the record-time `release_grant` receipt `overlay` may carry over
/// from `origin`, the already-built, trusted record of the SAME act of review
/// (`aida review record`'s own object, or the drain stamp's base record).
/// `Some` only when `origin` holds a receipt and both records name the same
/// full reviewed head, recorder, recording time, verdict and recorder
/// attestation, all present, and the receipt names that recorder. A changed
/// head, a different recorder or any missing value yields `None`: the receipt
/// is never filled, re-stamped or carried to a new review.
// trace:BUG-2403 | ai:claude
pub(crate) fn same_origin_receipt(
    origin: &JsonObj,
    overlay: &JsonObj,
) -> Option<serde_json::Value> {
    let receipt = origin.get("release_grant").filter(|g| g.is_object())?;
    let same =
        |k: &str| origin.get(k).is_some_and(|v| !v.is_null()) && origin.get(k) == overlay.get(k);
    let full_head = origin
        .get("reviewed_sha")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.len() == 40 && crate::gate::kernel_deps::is_hex_sha(s));
    let bound = [
        "reviewed_sha",
        "recorded_by",
        "recorded_at",
        "verdict",
        ATTESTATION_KEY,
    ]
    .iter()
    .all(|k| same(*k));
    let recorder = receipt
        .get("recorded_by")
        .is_some_and(|r| Some(r) == overlay.get("recorded_by"));
    (full_head && bound && recorder).then(|| receipt.clone())
}

/// Record a verdict at an explicitly anchored artifact path. The orchestrator
/// uses this for `PR-N.json`; sharing this boundary with spec-keyed records is
/// what prevents the authoritative handshake from silently clobbering another
/// reviewer's evidence. Builds the object via [`build_verdict_object`] and
/// performs exactly one durable, verified write (BUG-1571) — a caller that
/// needs to add fields on top of the same record should call
/// `build_verdict_object` + `write_verdict_object` directly rather than
/// writing here and then again, which is the double-write BUG-1571 removed.
// trace:BUG-1581 | ai:codex
// trace:BUG-1571 | ai:claude
#[allow(clippy::too_many_arguments)]
pub fn record_verdict_at_path(
    project_root: &Path,
    path: &Path,
    verdict: Option<&str>,
    reviewed_sha: Option<&str>,
    reviewed_branch: Option<&str>,
    summary: Option<&str>,
    findings: &[String],
    recorded_by: &str,
) -> std::io::Result<PathBuf> {
    let obj = build_verdict_object(
        project_root,
        path,
        verdict,
        reviewed_sha,
        reviewed_branch,
        summary,
        findings,
        recorded_by,
    )?;
    write_verdict_object(path, &obj)?;
    Ok(path.to_path_buf())
}

/// Serialize `obj` and durably write it to `path` (BUG-1571: atomic
/// rename + read-back verification via [`write_verdict_atomic`]). Public so
/// a caller that folds extra fields onto a [`build_verdict_object`] result
/// (the orchestrator's phase-3 handshake) still writes through the one
/// verified boundary instead of a bare `fs::write`.
// trace:BUG-1571 | ai:claude
pub(crate) fn write_verdict_object(
    path: &Path,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> std::io::Result<()> {
    write_verdict_object_for_spec(path, obj, None)
}

/// [`write_verdict_object`], naming the spec the verdict concerns so the
/// gate ledger can index a PR-keyed record by it.
///
/// M1 slice 2: the gate ledger is the only store. An uncontained write at a
/// canonical verdict path appends a `verdict` event
/// ([`crate::gate::ledger::record_verdict_at`]) and writes no
/// `.aida/review-verdicts/` file or per-commit archive: the ledger keeps every
/// round. A contained seat cannot write the ledger, so its record is handed
/// off as a file inside its own seat clone, where only the launcher that
/// started it collects it ([`collect_standalone_verdict`]). A path outside
/// the canonical layout is a hand-off file too.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn write_verdict_object_for_spec(
    path: &Path,
    obj: &serde_json::Map<String, serde_json::Value>,
    spec: Option<&str>,
) -> std::io::Result<()> {
    let contained = crate::gate::ledger::contained();
    if contained || canonical_verdict_key(path).is_none() {
        return hand_off_verdict_file(path, obj);
    }
    refuse_unsafe_legacy_history(path, round_sha(obj).as_deref())?;
    let mut obj = obj.clone();
    carry_unarchived_rounds(path, &mut obj);
    // trace:STORY-2324 | ai:claude — E2: the spec label is resolved once, here.
    let spec = spec.and_then(|s| {
        let (root, _) = canonical_verdict_key(path)?;
        Some(crate::gate::ledger::GateSpec::resolve(&root, s))
    });
    crate::gate::ledger::record_verdict_at(path, &obj, spec.as_ref()).map(|_| ())
}

/// TASK-1766: a later recording at the same commit keeps the displaced
/// shaless-round count the ledger's earlier round there carried, even when
/// the record it was built on (a legacy file rewritten by an older writer)
/// lost it. Never lowers a count.
// trace:TASK-1766 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn carry_unarchived_rounds(path: &Path, obj: &mut JsonObj) {
    let (Some((root, key)), Some(sha)) = (canonical_verdict_key(path), round_sha(obj)) else {
        return;
    };
    let count = |o: &JsonObj| o.get("unarchived_rounds").and_then(|v| v.as_u64());
    let prior = crate::gate::ledger::project::verdict_events_at(&root, &key, &sha)
        .iter()
        .filter_map(|e| e.verdict_record().and_then(count))
        .max();
    if let Some(n) = prior.max(count(obj)) {
        obj.insert("unarchived_rounds".to_string(), n.into());
    }
}

/// TASK-1801, kept on the gate ledger: a record at `path` fails closed when
/// the legacy history it would sit beside cannot be read safely. A linked
/// verdict directory, or a per-commit archive entry for `sha` that the
/// anchored reader refuses, is history the projection cannot read, so a new
/// round recorded over it is refused rather than accepted as the whole story.
// trace:TASK-1801 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn refuse_unsafe_legacy_history(path: &Path, sha: Option<&str>) -> std::io::Result<()> {
    let refused = |e: std::io::Error| {
        std::io::Error::new(
            e.kind(),
            format!(
                "refusing to overwrite {}: the existing verdict could not be read safely: {e}",
                path.display()
            ),
        )
    };
    let linked = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if let Some(dir) = path.parent() {
        if linked(dir) || dir.parent().is_some_and(linked) {
            return Err(refused(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is reached through a symlink", dir.display()),
            )));
        }
    }
    let (Some(sha), Some(archive)) = (sha, verdict_archive_dir(path)) else {
        return Ok(());
    };
    if linked(&archive) {
        return Err(refused(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is a symlink", archive.display()),
        )));
    }
    let entry = archive.join(format!("{}.json", sha.trim().to_ascii_lowercase()));
    if std::fs::symlink_metadata(&entry).is_ok() {
        read_verdict_body(&entry).map_err(refused)?;
    }
    Ok(())
}

/// A contained seat's verdict, written (atomically, read back, BUG-1571) as a
/// file in its own seat clone for the launcher to collect. Never the shared
/// store: the launcher appends what it collects to the gate ledger.
// trace:BUG-2149 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn hand_off_verdict_file(
    path: &Path,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_string_pretty(&serde_json::Value::Object(obj.clone()))
        .unwrap_or_else(|_| "{}".to_string());
    write_verdict_atomic(path, &format!("{body}\n"))
}

/// BUG-1539: the directory holding every archived round of the verdict file
/// at `path` — `.aida/review-verdicts/PR-<N>.json` archives into
/// `.aida/review-verdicts/PR-<N>/`, one `<reviewed_sha>.json` per commit
/// reviewed. A directory carries no `.json` extension, so every reader that
/// walks `.aida/review-verdicts/` for `*.json` files is untouched by it.
// trace:BUG-1539 | ai:claude
pub fn verdict_archive_dir(path: &Path) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() {
        return None;
    }
    Some(path.parent()?.join(stem))
}

/// The record a new recording at `path` builds on: the current verdict for
/// its key (ledger, or the legacy file read through). A missing record is
/// empty. A present file the anchored reader refuses (linked, too large, or
/// reached through a linked directory) is an error, so a writer fails closed
/// instead of replacing history it could not read. Unparseable content is
/// treated as empty, as before.
// trace:TASK-1801 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn read_current_verdict_object(path: &Path) -> std::io::Result<JsonObj> {
    if verdict_file_refused(path) {
        let e = read_verdict_body(path)
            .err()
            .unwrap_or_else(|| std::io::Error::other("refused"));
        return Err(std::io::Error::new(
            e.kind(),
            format!(
                "refusing to overwrite {}: the existing verdict could not be read safely: {e}",
                path.display()
            ),
        ));
    }
    let contained = crate::gate::ledger::contained();
    let body = if contained {
        read_verdict_body(path).ok()
    } else {
        current_verdict_at(path).map(|c| c.body)
    };
    Ok(body
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default())
}

/// BUG-2186: every recording [`archive_round_by_sha`] kept for the verdict
/// file at `path` — each `<stem>/<sha>.json` round plus the `rounds` it
/// retained, in file-name order. The reviewer launchers clear the current
/// file before each run, so its inline `rounds` restart every round; this
/// archive is where the writer keeps a change's refusal history. A missing
/// archive is empty; an unreadable or malformed one is an error, never a
/// silently shorter history.
// trace:BUG-2186 | ai:claude
pub(crate) fn archived_recordings(path: &Path) -> Result<Vec<serde_json::Value>, String> {
    read_archived_recordings(path, usize::MAX, u64::MAX)
}

// trace:TASK-4230 | ai:codex
fn bounded_archived_recordings(path: &Path) -> Result<Vec<serde_json::Value>, String> {
    read_archived_recordings(path, 1000, 8 * MAX_COLLECTED_VERDICT_BYTES)
}

fn read_archived_recordings(
    path: &Path,
    max_entries: usize,
    mut remaining_bytes: u64,
) -> Result<Vec<serde_json::Value>, String> {
    let Some(dir) = verdict_archive_dir(path) else {
        return Ok(Vec::new());
    };
    // Anchor even an empty archive before enumeration. Otherwise an empty
    // symlinked directory can silently erase the refusal history. Enumerate
    // the held directory descriptor rather than rediscovering its path.
    // trace:TASK-1801 | ai:codex
    let anchor = match open_verdict_directory(&dir) {
        Ok(anchor) => anchor,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("could not read {}: {e}", dir.display())),
    };
    let mut names = list_verdict_directory(&anchor, max_entries)
        .map_err(|e| format!("could not read {}: {e}", dir.display()))?;
    names.retain(|name| Path::new(name).extension().is_some_and(|ext| ext == "json"));
    names.sort();
    let mut recordings = Vec::new();
    for name in names {
        let file = dir.join(&name);
        let limit = MAX_COLLECTED_VERDICT_BYTES.min(remaining_bytes);
        let text = open_bounded_verdict_entry(&anchor, &name, limit)
            .and_then(|(handle, _)| read_bounded_verdict_body(handle, limit))
            .map_err(|e| format!("could not read {}: {e}", file.display()))?;
        remaining_bytes -= text.len() as u64;
        let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(&text) else {
            return Err(format!("{} is not a JSON object", file.display()));
        };
        let rounds = match obj.remove("rounds") {
            None => Vec::new(),
            Some(serde_json::Value::Array(rounds)) => rounds,
            Some(_) => return Err(format!("`rounds` in {} is not an array", file.display())),
        };
        recordings.push(serde_json::Value::Object(obj));
        recordings.extend(rounds);
    }
    Ok(recordings)
}

/// BUG-1539: the verdict recorded under `key` (a `PR-<N>` or spec id) for the
/// commit `sha`, whichever round it was. The current file answers first when
/// it was taken at `sha`; otherwise the per-sha archive does. Prefix-tolerant
/// the same way every other sha comparison here is ([`same_reviewed_sha`]).
// trace:BUG-1539 | ai:claude
// trace:TASK-1460 | ai:claude
pub fn read_verdict_for_sha(project_root: &Path, key: &str, sha: &str) -> Option<RecordedVerdict> {
    let file = verdict_file_for_sha(project_root, key, sha);
    let legacy = file
        .as_ref()
        .and_then(|path| read_verdict_body(path).ok())
        .and_then(|b| parse_recorded_verdict(&b));
    // A refused current file yields no file above and keeps the ledger out
    // too: `ledger_supersedes` is asked about the key's current file.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let path = file.unwrap_or_else(|| verdict_path(project_root, key));
    let ledger = crate::gate::ledger::project::verdict_events_at(project_root, key, sha);
    newer_of(&path, legacy, ledger.first())
}

/// TASK-1460: the FILE holding the verdict recorded under `key` for commit
/// `sha` — the current file when it was taken at `sha`, else the newest
/// matching archive file. The phase-3 handshake needs the file (its reader
/// checks conflicts, escalation and freshness on the artifact itself), not
/// just the parsed verdict.
// trace:TASK-1460 | ai:claude
pub fn verdict_file_for_sha(project_root: &Path, key: &str, sha: &str) -> Option<PathBuf> {
    let path = verdict_path(project_root, key);
    // TASK-1801: a current file that exists but the anchored reader refuses
    // (linked file or directory) is not evidence, and it must not let an
    // archived round answer for the key either. Same rule as the merge gate.
    // trace:TASK-1801 | ai:claude
    if verdict_file_refused(&path) {
        return None;
    }
    let current_at_sha = read_verdict_body(&path)
        .ok()
        .and_then(|b| parse_recorded_verdict(&b))
        .and_then(|v| v.reviewed_sha)
        .is_some_and(|r| same_reviewed_sha(&r, sha));
    if current_at_sha {
        return Some(path);
    }
    archived_verdict_file_for_sha(&path, sha)
}

/// Does a verdict file exist at `path` that the anchored reader refuses (a
/// linked file or directory, TASK-1801)? Such a file is not evidence, and no
/// other record (an archived round, the ledger) may answer in its place.
// trace:TASK-1801 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn verdict_file_refused(path: &Path) -> bool {
    read_verdict_body(path).is_err() && std::fs::symlink_metadata(path).is_ok()
}

/// BUG-2403: the legacy verdict file at `path`, read for a cross-label
/// selection through the same anchored handle as every other reader: `Ok(None)`
/// only when nothing exists at `path`; the body and that handle's mtime when
/// it is readable; `Err` when something exists but is refused (linked,
/// non-regular) or cannot be read — never silently absent, so a refused file
/// can never hide a newer refusal behind another label's older approval.
// trace:BUG-2403 | ai:claude
pub(crate) fn checked_verdict_file(
    path: &Path,
) -> Result<Option<(String, Option<std::time::SystemTime>)>, String> {
    match read_verdict_file(path) {
        Ok((body, meta)) => Ok(Some((body, meta.modified().ok()))),
        Err(_) if std::fs::symlink_metadata(path).is_err() => Ok(None),
        Err(e) => Err(format!(
            "the verdict file {} exists but was refused ({e})",
            path.display()
        )),
    }
}

/// TASK-2137: for a refused verdict file (see [`verdict_file_refused`]),
/// whether it was modified at or after `since`. `None` when the file is not
/// refused. A refused file with no readable mtime (a link) counts as stale.
// trace:TASK-2137 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn refused_verdict_file_fresh_since(
    path: &Path,
    since: std::time::SystemTime,
) -> Option<bool> {
    verdict_file_refused(path)
        .then(|| verdict_file_modified(path).is_some_and(|mtime| mtime >= since))
}

/// TASK-1460: the archived round of the verdict file at `path` for commit
/// `sha` (never the current file itself), newest recording first when more
/// than one archive file matches a short sha.
// trace:TASK-1460 | ai:claude
pub fn archived_verdict_file_for_sha(path: &Path, sha: &str) -> Option<PathBuf> {
    archived_files_in_dir(&verdict_archive_dir(path)?, sha)
        .into_iter()
        .next()
        .map(|(p, _)| p)
}

/// BUG-1539: every archived verdict for commit `sha` under ANY key — the
/// answer for a duplicate or re-opened PR over the same tree, which has no
/// file of its own. One entry per archive file (per key), so one review
/// seen through two PR numbers reads as that review under each reference,
/// newest recording first.
///
/// M1 slice 2: the gate ledger's rounds at `sha` count first, one per key
/// (the change, or the spec a record credits), newest recording. A legacy
/// archive answers for a key the ledger has no round at `sha` for. A key
/// whose current verdict file the anchored reader refuses keeps the ledger
/// out, as at every other reader (TASK-1801).
// trace:BUG-1539 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub fn verdicts_for_sha(project_root: &Path, sha: &str) -> Vec<RecordedVerdict> {
    verdicts_for_shas(project_root, [sha])
        .remove(sha)
        .unwrap_or_default()
}

// trace:BUG-3147 | ai:codex
pub(crate) fn verdicts_for_shas<'a>(
    project_root: &Path,
    commits: impl IntoIterator<Item = &'a str>,
) -> std::collections::BTreeMap<&'a str, Vec<RecordedVerdict>> {
    let mut answers: std::collections::BTreeMap<_, _> =
        commits.into_iter().map(|sha| (sha, Vec::new())).collect();
    if answers.is_empty() {
        return answers;
    }
    // A key keeps its newest event in the ledger's own order (append time,
    // then seq), not the order the ledger files are walked in: one spec's
    // records can sit on several changes' files.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let mut events = crate::gate::ledger::project::all_verdict_events(project_root);
    events.sort_by(|a, b| {
        rfc3339(Some(&a.at))
            .cmp(&rfc3339(Some(&b.at)))
            .then(a.seq.cmp(&b.seq))
    });
    for (sha, answer) in &mut answers {
        *answer = verdicts_at_commit(project_root, sha, &events);
    }
    answers
}

// trace:BUG-3147 | ai:codex
fn verdicts_at_commit(
    project_root: &Path,
    sha: &str,
    events: &[crate::gate::ledger::GateEvent],
) -> Vec<RecordedVerdict> {
    let mut ledger: std::collections::BTreeMap<String, RecordedVerdict> = Default::default();
    for event in events {
        if !event
            .head
            .as_deref()
            .is_some_and(|head| same_reviewed_sha(head, sha))
        {
            continue;
        }
        let key = event
            .spec
            .clone()
            .unwrap_or_else(|| event.change.clone())
            .to_ascii_uppercase();
        if verdict_file_refused(&verdict_path(project_root, &key)) {
            continue;
        }
        let parsed = event
            .verdict_record()
            .and_then(|r| serde_json::to_string(r).ok())
            .and_then(|b| parse_recorded_verdict(&b));
        if let Some(v) = parsed {
            ledger.insert(key, v);
        }
    }
    let dir = project_root.join(".aida").join("review-verdicts");
    let legacy = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|d| {
            d.file_name()
                .and_then(|n| n.to_str())
                .is_none_or(|n| !ledger.contains_key(&n.to_ascii_uppercase()))
        })
        .flat_map(|d| archived_in_dir(&d, sha))
        .collect::<Vec<_>>();
    let mut out: Vec<RecordedVerdict> = ledger.into_values().chain(legacy).collect();
    out.sort_by(|a, b| b.recorded_at.cmp(&a.recorded_at));
    out
}

fn archived_in_dir(dir: &Path, sha: &str) -> Vec<RecordedVerdict> {
    archived_files_in_dir(dir, sha)
        .into_iter()
        .map(|(_, v)| v)
        .collect()
}

fn archived_files_in_dir(dir: &Path, sha: &str) -> Vec<(PathBuf, RecordedVerdict)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, RecordedVerdict)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| same_reviewed_sha(stem, sha))
        })
        .filter_map(|p| {
            let v = parse_recorded_verdict(&read_verdict_body(&p).ok()?)?;
            Some((p, v))
        })
        .collect();
    out.sort_by(|a, b| b.1.recorded_at.cmp(&a.1.recorded_at));
    out
}

/// TASK-1460: archive a verdict file that was written OUTSIDE the record
/// path — the `/aida-review` skill writes `AIDA_REVIEW_VERDICT_FILE` with a
/// shell heredoc — so its round lands on the gate ledger exactly as a
/// recorded one would. The file is the skill's hand-off and is left
/// byte-for-byte as written. A file with no verdict or no reviewed commit is
/// unidentifiable and is not adopted (the same refusal the record path
/// makes). Idempotent. A contained reviewer never reaches this: its verdict
/// arrives by collection, which writes the ledger only.
// trace:TASK-1460 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub fn adopt_direct_write(path: &Path) -> std::io::Result<()> {
    let Some(obj) = read_verdict_body(path)
        .ok()
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
    else {
        return Ok(());
    };
    let identified = round_sha(&obj).is_some()
        && obj
            .get("verdict")
            .and_then(|v| v.as_str())
            .is_some_and(|v| !v.trim().is_empty());
    if identified {
        crate::gate::ledger::adopt_verdict_file(path, &obj)?;
    }
    Ok(())
}

/// BUG-2149: what [`collect_standalone_verdict`] found and where it put it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedVerdict {
    /// The verdict now on the change's gate ledger.
    pub verdict: RecordedVerdict,
    /// Spec ids (upper-case) the collected verdict was recorded for.
    pub spec_records: Vec<String>,
    /// True when the verdict came from the reviewer's worktree rather than
    /// a file it wrote in place in the launcher checkout.
    pub collected_from_worktree: bool,
}

/// BUG-2149: one verdict file the reviewer wrote during this run.
#[derive(Debug, Clone)]
pub struct VerdictCandidate {
    /// Where it was found.
    pub path: PathBuf,
    /// The raw JSON body.
    pub body: String,
    /// The parsed JSON object.
    pub obj: serde_json::Map<String, serde_json::Value>,
    /// The parsed verdict.
    pub verdict: RecordedVerdict,
    modified: std::time::SystemTime,
}

impl VerdictCandidate {
    /// Every grant this file names as its recorder: the bound
    /// `recorder_attestation.grant_id` and the `release_grant.id` stamp.
    /// Each one must be this launch's reviewer grant.
    pub fn recording_grant_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        let named = [
            self.obj
                .get(ATTESTATION_KEY)
                .and_then(|a| a.get("grant_id"))
                .and_then(|v| v.as_str()),
            self.obj
                .get("release_grant")
                .and_then(|g| g.get("id"))
                .and_then(|v| v.as_str()),
        ];
        for id in named.into_iter().flatten() {
            let id = id.trim();
            if !id.is_empty() && !ids.iter().any(|i| i == id) {
                ids.push(id.to_string());
            }
        }
        ids
    }
}

/// BUG-2149: the largest verdict file the collector will read. A verdict is
/// a few KiB; anything larger is not one.
const MAX_COLLECTED_VERDICT_BYTES: u64 = 1024 * 1024;

/// Open the verdict directory itself without following links, then descend
/// through archive directories relative to held descriptors. Project-root and
/// .aida resolution retain their existing behavior; the verdict subtree cannot
/// redirect a read through a link or a directory replacement.
// trace:TASK-1801 | ai:codex
pub(crate) fn open_verdict_directory(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let root = path
        .ancestors()
        .filter(|p| {
            p.file_name().is_some_and(|n| n == "review-verdicts")
                && p.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == ".aida")
        })
        .last()
        .unwrap_or(path);
    let mut dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)?;
    for component in path
        .strip_prefix(root)
        .map_err(std::io::Error::other)?
        .components()
    {
        let std::path::Component::Normal(name) = component else {
            return Err(std::io::Error::other("invalid verdict directory component"));
        };
        dir = open_verdict_entry(&dir, name, libc::O_DIRECTORY)?;
    }
    Ok(dir)
}

/// The entry names in the held directory `dir`, read with `fdopendir` on a
/// duplicate of its descriptor. Needs no `/proc`, so it works on macOS and in
/// sandboxes without one.
// trace:TASK-1801 | ai:claude
pub(crate) fn list_verdict_directory(
    dir: &std::fs::File,
    max_entries: usize,
) -> std::io::Result<Vec<std::ffi::OsString>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: dup returns a new descriptor or -1. fdopendir takes ownership
    // of it on success, and closedir releases it; on failure we close it.
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let dirp = unsafe { libc::fdopendir(fd) };
    if dirp.is_null() {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    // The duplicate shares the original's offset; start from the beginning.
    unsafe { libc::rewinddir(dirp) };
    let mut names = Vec::new();
    let result = loop {
        set_errno_zero();
        // SAFETY: dirp is a valid open DIR*; the entry is copied before the
        // next readdir call can reuse it.
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            let e = std::io::Error::last_os_error();
            break match e.raw_os_error() {
                Some(0) | None => Ok(()),
                Some(_) => Err(e),
            };
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        let name = std::ffi::OsStr::from_bytes(name.to_bytes());
        if name != "." && name != ".." {
            if names.len() == max_entries {
                break Err(std::io::Error::other("verdict archive exceeds entry limit"));
            }
            names.push(name.to_os_string());
        }
    };
    unsafe { libc::closedir(dirp) };
    result.map(|()| names)
}

// The verdict directory reader needs this thread's errno; there is no
// portable way to clear it, so a target without an arm below must not build
// a reader that could report a stale errno as a readdir error.
// trace:TASK-1951 trace:TASK-1669 | ai:claude
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
compile_error!("review_verdict::set_errno_zero needs an errno arm for this target");

/// readdir reports end-of-directory and errors both as NULL; only errno,
/// cleared beforehand, tells them apart.
fn set_errno_zero() {
    // SAFETY: each returns this thread's errno location.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        *libc::__errno_location() = 0
    };
    #[cfg(target_vendor = "apple")]
    unsafe {
        *libc::__error() = 0
    };
}

// trace:TASK-1801 | ai:codex
pub(crate) fn open_verdict_entry(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
    flags: libc::c_int,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes())?;
    // SAFETY: parent stays open across openat; name is NUL-terminated. The
    // returned descriptor is owned exactly once by File, including on errors.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | flags,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// The one way to read a verdict artefact: every merge/ship-authoritative
/// reader outside this module goes through it too, so a linked verdict
/// directory or a hard-linked file is refused everywhere, not just here.
// trace:TASK-1801 | ai:codex
// trace:TASK-1801 | ai:claude
pub(crate) fn read_verdict_body(path: impl AsRef<Path>) -> std::io::Result<String> {
    read_verdict_file(path.as_ref()).map(|(body, _)| body)
}

/// Read one basename through the directory handle used to list it.
// trace:TASK-4274 | ai:codex
pub(crate) fn read_verdict_entry(
    dir: &std::fs::File,
    name: &std::ffi::OsStr,
) -> std::io::Result<String> {
    if Path::new(name).file_name() != Some(name) {
        return Err(std::io::Error::other("invalid verdict entry name"));
    }
    let (file, _) = open_bounded_verdict_entry(dir, name, MAX_COLLECTED_VERDICT_BYTES)?;
    read_bounded_verdict_body(file, MAX_COLLECTED_VERDICT_BYTES)
}

/// Modification time of a verdict artefact, from the same anchored handle the
/// body is read through. A linked file or directory has no trustworthy mtime.
// trace:TASK-1801 | ai:claude
// The body is never read: the validated handle's metadata is enough.
// trace:TASK-1951 trace:TASK-1814 | ai:claude
pub(crate) fn verdict_file_modified(path: impl AsRef<Path>) -> Option<std::time::SystemTime> {
    open_verdict_handle(path.as_ref()).ok()?.1.modified().ok()
}

fn read_verdict_file(path: &Path) -> std::io::Result<(String, std::fs::Metadata)> {
    read_verdict_file_with_hook(path, || {})
}

/// The hook permits a deterministic replacement between validation and read in
/// tests. Both operations must use the same descriptor even after that swap.
// trace:TASK-1801 | ai:codex
fn read_verdict_file_with_hook(
    path: &Path,
    after_validation: impl FnOnce(),
) -> std::io::Result<(String, std::fs::Metadata)> {
    let (file, meta) = open_verdict_handle(path)?;
    after_validation();
    Ok((
        read_bounded_verdict_body(file, MAX_COLLECTED_VERDICT_BYTES)?,
        meta,
    ))
}

fn read_bounded_verdict_body(file: std::fs::File, limit: u64) -> std::io::Result<String> {
    use std::io::Read;
    let mut body = String::new();
    file.take(limit + 1).read_to_string(&mut body)?;
    if body.len() as u64 > limit {
        return Err(std::io::Error::other("verdict exceeds size limit"));
    }
    Ok(body)
}

/// The anchored, validated handle every verdict read starts from: opened
/// through the verdict directory without following links, and refused
/// unless it is a bounded, singly linked regular file.
// trace:TASK-1801 | ai:codex
// trace:TASK-1951 trace:TASK-1814 | ai:claude
fn open_verdict_handle(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    let parent = open_verdict_directory(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("missing verdict name"))?;
    open_bounded_verdict_entry(&parent, name, MAX_COLLECTED_VERDICT_BYTES)
}

fn open_bounded_verdict_entry(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
    limit: u64,
) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    use std::os::unix::fs::MetadataExt;
    let file = open_verdict_entry(parent, name, 0)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > limit {
        return Err(std::io::Error::other(
            "verdict must be a bounded, singly linked regular file",
        ));
    }
    Ok((file, meta))
}

/// BUG-2149: a verdict file modified at or after `since` (the reviewer's
/// start), read as a candidate. A pre-existing file is never a candidate,
/// and neither is anything but a regular file of bounded size — a symlink to
/// a FIFO or device must not be able to hang or flood the launcher.
fn fresh_candidate(path: &Path, since: std::time::SystemTime) -> Option<VerdictCandidate> {
    let (body, meta) = read_verdict_file(path).ok()?;
    let modified = meta.modified().ok()?;
    if modified < since {
        return None;
    }
    let obj = serde_json::from_str::<serde_json::Value>(&body)
        .ok()?
        .as_object()
        .cloned()?;
    let verdict = parse_recorded_verdict(&body).unwrap_or_default();
    Some(VerdictCandidate {
        path: path.to_path_buf(),
        body,
        obj,
        verdict,
        modified,
    })
}

/// The newest ledger verdict for `canonical`'s change, read from
/// `launcher_root`, when the ledger recorded it at or after `since` (primary-
/// side time, [`ledger_order_time`]): an uncontained reviewer's record of
/// this run. An older ledger round is never a candidate.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn fresh_ledger_candidate(
    launcher_root: &Path,
    canonical: &Path,
    since: std::time::SystemTime,
) -> Option<VerdictCandidate> {
    let (_, key) = canonical_verdict_key(canonical)?;
    let event = crate::gate::ledger::project::newest_verdict_event(launcher_root, &key)?;
    let modified: std::time::SystemTime = ledger_order_time(&event)?.into();
    if modified < since {
        return None;
    }
    let obj = event.verdict_record()?.clone();
    let body = serde_json::to_string_pretty(&obj).ok()?;
    let verdict = parse_recorded_verdict(&body).unwrap_or_default();
    let file = crate::gate::ledger::store_root(launcher_root)
        .map(|root| crate::gate::ledger::project::event_file(&root, &event))
        .unwrap_or_else(|_| canonical.to_path_buf());
    Some(VerdictCandidate {
        path: PathBuf::from(format!("{}#{}", file.display(), event.seq)),
        body,
        obj,
        verdict,
        modified,
    })
}

/// BUG-2149: the checks a collected verdict must pass, supplied by the caller
/// (they need the forge and the seat-grant store, which this filesystem-only
/// module does not touch).
pub trait VerdictCollectionChecks {
    /// Schema, PR number and reviewed commit. `Err(reason)` on any mismatch.
    fn check_record(&self, candidate: &VerdictCandidate) -> Result<(), String>;
    /// `Ok` only when `grant_id` is the child reviewer grant of this run —
    /// never the launcher's own grant or the implementer's.
    fn check_identity(&self, grant_id: &str) -> Result<(), String>;
}

/// BUG-2149: make a standalone reviewer's verdict visible from the LAUNCHER
/// checkout, where `aida review verdict` and `aida pr ship` read.
///
/// A contained reviewer may only write inside its review worktree, so
/// `aida review record` there lands `<worktree>/.aida/review-verdicts/<SPEC>.json`
/// (and possibly `PR-N.json`), and the launcher's `canonical` file never appears.
/// After the reviewer exits, the launcher collects from the files written
/// AFTER `since` (the reviewer's start) in the worktree and the launcher:
///
/// - every candidate must pass [`VerdictCollectionChecks::check_record`];
/// - a candidate stamped with a recording grant must pass
///   [`VerdictCollectionChecks::check_identity`], and at least one must;
/// - an unstamped candidate (the PR-keyed handshake) must agree with the
///   identity-checked source on verdict and reviewed commit.
///
/// Any mismatch collects nothing and returns `Err(reason)`. On success the
/// newest identity-checked record, and one record for each of `spec_ids`
/// (the specs the PR credits, and no others), are appended to the change's
/// gate ledger from this — the uncontained launcher's — side (M1). Nothing
/// is written to the legacy verdict files, and the ledger already holding a
/// record (the reviewer wrote it in place) appends nothing new.
///
/// This is the only route from a contained seat to the ledger, and it is
/// origin-authenticated: the launcher reads the exact worktree it launched,
/// the record must be for the launched PR at its current head, and its
/// recording grant must be that launch's own child grant, valid now.
// trace:BUG-2149 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
/// The normal recorder already wrote all pinned spec labels. Verify its own
/// canonical result; do not import sidecar JSON over that validated record.
/// Legacy import remains a separate path when no structured draft was written.
/// trace:BUG-2564 | ai:codex
pub(crate) fn verify_recorded_draft(
    root: &Path,
    canonical: &Path,
    specs: &[String],
    since: std::time::SystemTime,
    checks: &dyn VerdictCollectionChecks,
) -> Result<CollectedVerdict, String> {
    let source = fresh_ledger_candidate(root, canonical, since)
        .ok_or_else(|| "parent recorded no canonical draft result".to_string())?;
    checks.check_record(&source)?;
    let grants = source.recording_grant_ids();
    if grants.is_empty() || delivery_pending(&serde_json::Value::Object(source.obj.clone())) {
        return Err("parent draft recording lacks authority or remains pending".into());
    }
    for grant in grants {
        checks.check_identity(&grant)?;
    }
    Ok(CollectedVerdict {
        verdict: source.verdict,
        spec_records: specs.to_vec(),
        collected_from_worktree: true,
    })
}

/// The facts of a reviewer's handoff draft that the legacy-conflict check
/// compares. The gate owns this view so the decision does not reach outside
/// `gate/` for the draft type (STORY-1888 floor ratchet).
// trace:BUG-2564 | ai:claude
pub(crate) struct DraftFacts<'a> {
    pub(crate) pr: u64,
    pub(crate) verdict: &'a str,
    pub(crate) reviewed_sha: &'a str,
    pub(crate) findings: &'a [String],
    pub(crate) needs: &'a [ReviewNeed],
}

/// This launch's handoff identity: its draft launch stamp and the reviewer
/// grant it records under.
// trace:BUG-2564 | ai:claude
pub(crate) struct OwnHandoff<'a> {
    pub(crate) launch: &'a str,
    pub(crate) grant: &'a str,
}

impl OwnHandoff<'_> {
    /// A record is this launch's own only when its `reviewer_draft.launch`
    /// stamp names this launch AND every grant it was recorded under is this
    /// launch's reviewer grant. Seat or vendor alone never qualifies.
    // trace:BUG-2564 | ai:claude
    fn recorded(&self, c: &VerdictCandidate) -> bool {
        let stamped = c
            .obj
            .get("reviewer_draft")
            .and_then(|v| v.get("launch"))
            .and_then(|v| v.as_str())
            == Some(self.launch);
        let grants = c.recording_grant_ids();
        stamped && !grants.is_empty() && grants.iter().all(|g| g == self.grant)
    }
}

/// Compare a draft with a recorded verdict in one normalized form: finding
/// texts and dispositions as the builder stores them, and the verdict as the
/// disposition it denotes. A delivery-pending barrier denotes the approval it
/// is delivering (only approvals with findings are delivered in two phases).
// trace:BUG-2564 | ai:claude
fn draft_matches_record(draft: &DraftFacts<'_>, obj: &JsonObj) -> bool {
    let (texts, metadata) = finding_values(draft.findings);
    let recorded_kind = if delivery_pending(&serde_json::Value::Object(obj.clone())) {
        VerdictKind::Approved
    } else {
        disposition_verdict(obj)
    };
    let recorded_meta = obj
        .get("finding_dispositions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_else(|| vec![serde_json::Value::Null; texts.len()]);
    incoming_disposition(draft.verdict, draft.findings) == recorded_kind
        && obj.get("reviewed_sha").and_then(|v| v.as_str()) == Some(draft.reviewed_sha)
        && obj
            .get("findings")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
            == texts
        && obj.get("needs").map_or(draft.needs.is_empty(), |value| {
            *value == serde_json::json!(draft.needs)
        })
        && recorded_meta == metadata
}

/// A same-launch replay of a delivery-pending barrier delivers the
/// reviewer's verdict, never the barrier: the barrier is restored to the
/// record it stands for (its `sweep_pending` removed, its verdict the
/// draft's canonical approval), every other field kept, so the normal
/// writer re-runs the two-phase delivery and completes the approval. The
/// barrier must carry exactly the draft's head, finding texts and
/// dispositions; anything else refuses. A record that is not a barrier is
/// returned unchanged.
// trace:BUG-2564 | ai:claude
pub(crate) fn restore_pending_handoff(
    record: &JsonObj,
    draft: &DraftFacts<'_>,
) -> Result<JsonObj, String> {
    if !delivery_pending(&serde_json::Value::Object(record.clone())) {
        return Ok(record.clone());
    }
    let intended = incoming_disposition(draft.verdict, draft.findings);
    if !intended.approves() {
        return Err("a delivery-pending record can only stand for an approval".into());
    }
    if !draft_matches_record(draft, record) {
        return Err(
            "the delivery-pending record does not match this launch's draft; refusing replay"
                .into(),
        );
    }
    let mut restored = record.clone();
    restored.remove("sweep_pending");
    restored.insert(
        "verdict".into(),
        intended.canonical().unwrap_or("approved").into(),
    );
    Ok(restored)
}

/// Re-decide a same-launch replay record under the recorder's held policy
/// snapshot. A completed record was decided under the policy in force when it
/// was first written; replaying it must not resurrect that decision. Its
/// stored findings are re-decided, and the result must be the disposition the
/// recorder already routed (`kind`) — otherwise the replay refuses, so the
/// record, the handshake and the hold routing always describe one verdict.
/// On success the verdict word is the routed kind's canonical spelling.
// trace:STORY-2913 | ai:claude
pub(crate) fn redecide_replay_record(
    record: JsonObj,
    effective: &crate::gate::kernel_deps::review_blocking::Effective,
    kind: VerdictKind,
) -> Result<JsonObj, String> {
    let mut record = record;
    reapply_policy_to_stored_findings(&mut record, effective);
    let redecided = disposition_verdict(&record);
    if redecided != kind {
        return Err(format!(
            "refused: the recorded review this launch is replaying reads as {} under the \
             current blocking policy, but this draft routes as {}; nothing was recorded",
            redecided.label(),
            kind.label()
        ));
    }
    if let Some(word) = kind.canonical() {
        record.insert("verdict".into(), word.into());
    }
    Ok(record)
}

/// A draft cannot override evidence left by the legacy record route. Validate
/// all fresh sources before the record handler mutates the canonical ledger.
/// trace:BUG-2564 | ai:codex
pub(crate) fn check_draft_legacy_conflicts(
    launcher: &Path,
    worktree: &Path,
    canonical: &Path,
    specs: &[String],
    since: std::time::SystemTime,
    draft: &DraftFacts<'_>,
    own: Option<&OwnHandoff<'_>>,
    checks: &dyn VerdictCollectionChecks,
) -> anyhow::Result<()> {
    let mut paths = vec![canonical.to_path_buf()];
    for root in [launcher, worktree] {
        paths.push(verdict_path(root, &format!("PR-{}", draft.pr)));
        paths.extend(specs.iter().map(|s| verdict_path(root, s)));
    }
    let dir = worktree.join(".aida/review-verdicts");
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries {
                let path = entry?.path();
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if path.extension().is_some_and(|e| e == "json")
                    && !stem.starts_with('.')
                    && (!(stem.starts_with("PR-") || stem.starts_with("MR-"))
                        || path.file_name() == canonical.file_name())
                {
                    paths.push(path);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    paths.sort();
    paths.dedup();
    for path in paths {
        let candidate = match read_verdict_file(&path) {
            Ok((_, meta)) if meta.modified()? < since => None,
            Ok(_) => Some(fresh_candidate(&path, since).ok_or_else(|| {
                anyhow::anyhow!("malformed legacy verdict at {}", path.display())
            })?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        }
        .or_else(|| fresh_ledger_candidate(launcher, &path, since));
        if let Some(c) = candidate {
            // This launch's own earlier handoff (a retry after a failed
            // delivery) is replay evidence, owned by the replay check, never
            // a legacy source. Both its launch stamp and its recording grant
            // must be this launch's. trace:BUG-2564 | ai:claude
            if own.is_some_and(|own| own.recorded(&c)) {
                continue;
            }
            checks.check_record(&c).map_err(anyhow::Error::msg)?;
            for id in c.recording_grant_ids() {
                checks.check_identity(&id).map_err(anyhow::Error::msg)?;
            }
            anyhow::ensure!(
                draft_matches_record(draft, &c.obj),
                "legacy verdict conflicts with this launch's draft"
            );
        }
    }
    Ok(())
}

pub fn collect_standalone_verdict(
    launcher_root: &Path,
    worktree: &Path,
    canonical: &Path,
    spec_ids: &[String],
    since: std::time::SystemTime,
    checks: &dyn VerdictCollectionChecks,
) -> Result<CollectedVerdict, String> {
    let launcher_dir = launcher_root.join(".aida").join("review-verdicts");
    let worktree_dir = worktree.join(".aida").join("review-verdicts");
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let separate = canon(&launcher_dir) != canon(&worktree_dir);
    let canonical_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let is_change_key = |stem: &str| {
        let up = stem.to_ascii_uppercase();
        up.starts_with("PR-") || up.starts_with("MR-")
    };
    let spec_ids: Vec<String> = spec_ids
        .iter()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty() && !is_change_key(s))
        .collect();

    // Candidates: worktree files of this run, then the launcher's own.
    let mut worktree_specs: Vec<VerdictCandidate> = Vec::new();
    let mut candidates: Vec<VerdictCandidate> = Vec::new();
    if separate {
        if let Ok(rd) = std::fs::read_dir(&worktree_dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
                    continue;
                };
                let Some(stem) = name.strip_suffix(".json") else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                if is_change_key(stem) && name != canonical_name {
                    continue;
                }
                let Some(c) = fresh_candidate(&path, since) else {
                    continue;
                };
                if !is_change_key(stem) {
                    worktree_specs.push(c.clone());
                }
                candidates.push(c);
            }
        }
    }
    let canonical_in_place = fresh_candidate(canonical, since);
    candidates.extend(canonical_in_place.clone());
    for id in &spec_ids {
        let path = verdict_path(launcher_root, id);
        // Interactive spec review anchors its native child's record by spec,
        // so its original grant-bound evidence can be ledger-only too.
        // trace:BUG-2522 | ai:codex
        candidates.extend(
            fresh_candidate(&path, since)
                .or_else(|| fresh_ledger_candidate(launcher_root, &path, since)),
        );
    }
    // An uncontained reviewer's `aida review record` writes the ledger, not a
    // file: its record for this change, appended after the reviewer started,
    // is a candidate under the same checks.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let from_ledger = if canonical_in_place.is_none() {
        fresh_ledger_candidate(launcher_root, canonical, since)
    } else {
        None
    };
    candidates.extend(from_ledger.clone());
    if candidates.is_empty() {
        return Err(
            "the reviewer wrote no verdict file after it started, and recorded none on the ledger"
                .to_string(),
        );
    }

    for c in &candidates {
        checks
            .check_record(c)
            .map_err(|why| format!("{}: {why}", c.path.display()))?;
        for grant in c.recording_grant_ids() {
            checks
                .check_identity(&grant)
                .map_err(|why| format!("{}: {why}", c.path.display()))?;
        }
    }
    let source = candidates
        .iter()
        .filter(|c| !c.recording_grant_ids().is_empty())
        .filter(|c| !delivery_pending(&serde_json::Value::Object(c.obj.clone())))
        .max_by_key(|c| c.modified)
        .cloned()
        .ok_or_else(|| {
            "no verdict file carries the reviewer's recording grant, so its author cannot be \
             verified"
                .to_string()
        })?;
    for c in &candidates {
        let same_sha = match (&c.verdict.reviewed_sha, &source.verdict.reviewed_sha) {
            (Some(a), Some(b)) => same_reviewed_sha(a, b),
            _ => false,
        };
        if !same_sha
            || (c.verdict.kind != source.verdict.kind
                && !same_pending_delivery(&c.obj, &source.obj))
        {
            return Err(format!(
                "{} disagrees with {} on the verdict or the reviewed commit",
                c.path.display(),
                source.path.display()
            ));
        }
    }

    let change = crate::gate::ledger::legacy::change_of_verdict_path(canonical)
        .map(|(_, change)| change)
        .ok_or_else(|| format!("{} does not name a change", canonical.display()))?;
    // trace:STORY-2324 | ai:claude — E2: each credited label resolved once.
    let spec_bodies: Vec<(crate::gate::ledger::GateSpec, JsonObj)> = spec_ids
        .iter()
        .map(|id| {
            let body = worktree_specs
                .iter()
                .find(|c| {
                    c.path
                        .file_stem()
                        .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(id))
                })
                .map_or_else(|| source.obj.clone(), |c| c.obj.clone());
            (
                crate::gate::ledger::GateSpec::resolve(launcher_root, id),
                body,
            )
        })
        .collect();
    crate::gate::ledger::record_collected_verdict(launcher_root, change, &source.obj, &spec_bodies)
        .map_err(|e| {
            format!(
                "could not record the verdict on the {} gate ledger: {e}",
                change.as_key()
            )
        })?;
    // The seat's hand-off files are collected: none stays in the worktree.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let worktree_files: Vec<&PathBuf> = candidates
        .iter()
        .map(|c| &c.path)
        .filter(|p| separate && p.parent() == Some(worktree_dir.as_path()))
        .collect();
    for path in &worktree_files {
        if let Err(err) = std::fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "  warning: collected {} but could not remove it from the review worktree: {err}",
                    path.display()
                );
            }
        }
    }
    let collected_from_worktree = canonical_in_place.is_none() && from_ledger.is_none();
    let spec_records = spec_ids;

    Ok(CollectedVerdict {
        verdict: source.verdict,
        spec_records,
        collected_from_worktree,
    })
}

/// BUG-1529 criterion 1: close a spec's outstanding refusal out when its
/// reworked work merges. Called from the same place
/// `auto_bump_done_to_completed_with` (and its stranded/stale-review siblings
/// in `lib.rs`) already detect a Done→Completed transition, so this reuses
/// their merge-detection rather than re-deriving it.
///
/// Deliberately narrow:
///   - a no-op (`Ok(false)`) when there is no verdict file, when the recorded
///     verdict is not blocking (nothing to close — an approval was never a
///     refusal), or when it is already closed (first closing sha wins; this
///     never overwrites `closed_by_merge`, so an idempotent re-run of the
///     auto-bump scan can't spuriously rewrite the record).
///   - never touches `verdict`, `summary`, `findings`, or `rounds` — closing
///     is an ANNOTATION on the refusal, not a new review. Criterion 2: a
///     closed refusal must stay distinguishable from a fresh approving
///     review, and overwriting the verdict word would erase that distinction
///     (and the audit trail STORY-1391 exists to keep).
///
/// `merge_ref` is normally the merge/landing commit sha; when the landing
/// commit is unknown (e.g. the stranded-review-PR path, which only has a PR
/// number from the forge) callers pass a `PR-<n>` marker instead — either way
/// it is a human-readable pointer to WHAT closed the refusal, and an empty
/// string is refused rather than silently recorded as a closer with no
/// evidence.
// trace:BUG-1529 | ai:claude
pub fn close_verdict_on_merge(
    project_root: &Path,
    spec: &str,
    merge_ref: &str,
) -> std::io::Result<bool> {
    close_verdict_on_merge_for_change(project_root, spec, merge_ref, None)
}

// A historical batch closes on its own change, never the spec's newest batch.
// trace:BUG-2525 | ai:codex
fn close_verdict_on_merge_for_change(
    project_root: &Path,
    spec: &str,
    merge_ref: &str,
    change: Option<crate::gate::ledger::ChangeKey>,
) -> std::io::Result<bool> {
    let merge_ref = merge_ref.trim();
    if merge_ref.is_empty() {
        return Ok(false);
    }
    // M1 slice 2: the close is an annotated copy of the current record,
    // appended to the gate ledger; the ledger keeps the open round before it,
    // and no legacy file or archive entry is rewritten.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let path = verdict_path(project_root, spec);
    let Some(current) = current_verdict_at(&path) else {
        return Ok(false);
    };
    let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(&current.body) else {
        return Ok(false);
    };
    if !disposition_verdict(&obj).blocks_done() {
        return Ok(false);
    }
    let already_closed = obj
        .get("closed_by_merge")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if already_closed {
        return close_legacy_archive_left_open(project_root, spec, &path, &obj);
    }
    obj.insert(
        "closed_by_merge".to_string(),
        serde_json::Value::String(merge_ref.to_string()),
    );
    obj.insert(
        "closed_at".to_string(),
        serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
    );
    refuse_unsafe_legacy_history(&path, round_sha(&obj).as_deref())?;
    if let Some(change) = change.filter(|_| crate::gate::ledger::ChangeKey::parse(spec).is_none()) {
        let binding = crate::gate::ledger::GateSpec::resolve(project_root, spec);
        crate::gate::ledger::record_verdict_at(
            &verdict_path(project_root, &change.as_key()),
            &obj,
            Some(&binding),
        )?;
    } else {
        crate::gate::ledger::record_verdict_at(&path, &obj, None)?;
    }
    Ok(true)
}

// A terminal annotation is scoped to one exact source, never a new review.
// trace:BUG-2525 | ai:codex
pub(crate) fn close_terminal_wait(
    root: &Path,
    key: &str,
    change: crate::gate::ledger::ChangeKey,
    expected: &CurrentVerdict,
) -> std::io::Result<bool> {
    use crate::gate::ledger::{self, store};
    if ledger::contained() {
        return Err(std::io::Error::other(
            "a contained seat cannot close gate reviews",
        ));
    }
    let store_root = ledger::store_root(root)?;
    store::with_exclusive(&store_root, || {
        let Some(current) = current_verdict(root, key) else {
            return Ok(false);
        };
        if current.body != expected.body
            || current.source != expected.source
            || current.written_at != expected.written_at
            || !parse_recorded_verdict(&current.body)
                .is_some_and(|v| v.kind == VerdictKind::Waiting && !v.is_closed())
        {
            return Ok(false);
        }
        let mut obj: JsonObj =
            serde_json::from_str(&current.body).map_err(std::io::Error::other)?;
        refuse_unsafe_legacy_history(&verdict_path(root, key), round_sha(&obj).as_deref())?;
        let source = serde_json::Value::Object(obj.clone());
        obj.insert("terminal_wait_key".into(), key.into());
        obj.insert("terminal_wait_source".into(), source);
        obj.insert("closed_by_merge".into(), change.as_key().into());
        obj.insert("closed_at".into(), chrono::Utc::now().to_rfc3339().into());
        let spec = ledger::ChangeKey::parse(key)
            .is_none()
            .then(|| ledger::GateSpec::resolve(root, key));
        // This local lifecycle annotation must not be published as a new signed review.
        store::append_one(
            &store_root,
            ledger::event::verdict_event(&store_root, change, &obj, spec.as_ref()),
        )?;
        Ok(true)
    })
}

// Apply the local annotation to its exact effective source, even when the
// raw ledger holds an independent round. Signed publications stay immutable;
// a different effective round automatically invalidates the annotation.
// trace:BUG-2525 | ai:codex
pub(crate) fn terminal_wait_overlay(
    start: &Path,
    key: &str,
    mut current: CurrentVerdict,
) -> CurrentVerdict {
    if !parse_recorded_verdict(&current.body)
        .is_some_and(|v| v.kind == VerdictKind::Waiting && !v.is_closed())
    {
        return current;
    }
    if let Some(record) = crate::gate::ledger::project::terminal_wait_annotation(start, key) {
        if let Some(body) = terminal_wait_overlay_body(key, &current.body, &record) {
            current.body = body;
        }
    }
    current
}

// Also used by the bounded alias reader with its already-checked events.
// trace:BUG-2525 | ai:codex
pub(crate) fn terminal_wait_overlay_body(
    key: &str,
    body: &str,
    record: &JsonObj,
) -> Option<String> {
    if !parse_recorded_verdict(body)
        .is_some_and(|v| v.kind == VerdictKind::Waiting && !v.is_closed())
    {
        return None;
    }
    let source = serde_json::from_str::<serde_json::Value>(body).ok();
    if record.get("terminal_wait_key").and_then(|v| v.as_str()) == Some(key)
        && record.get("terminal_wait_source") == source.as_ref()
    {
        serde_json::to_string(record).ok()
    } else {
        None
    }
}

/// TASK-2135 on the gate ledger: an older binary closed the current file and
/// then failed to close the per-commit archive entry at the same commit, so
/// the commit's view still reports the refusal open. The re-run records the
/// closed round at that commit on the ledger (which supersedes the legacy
/// entry for the key), with the merge the current record already names. A
/// commit the ledger has already closed is left alone.
// trace:TASK-1951 trace:TASK-2135 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn close_legacy_archive_left_open(
    project_root: &Path,
    spec: &str,
    path: &Path,
    current: &JsonObj,
) -> std::io::Result<bool> {
    let Some(sha) = round_sha(current) else {
        return Ok(false);
    };
    let is_closed = |o: &JsonObj| {
        o.get("closed_by_merge")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    };
    let ledger_closed = crate::gate::ledger::project::verdict_events_at(project_root, spec, &sha)
        .iter()
        .any(|e| e.verdict_record().is_some_and(is_closed));
    if ledger_closed {
        return Ok(false);
    }
    refuse_unsafe_legacy_history(path, Some(&sha))?;
    let Some(archived) = archived_verdict_file_for_sha(path, &sha)
        .and_then(|p| read_verdict_body(&p).ok())
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
    else {
        return Ok(false);
    };
    if is_closed(&archived) {
        return Ok(false);
    }
    let mut closed = archived;
    for key in ["closed_by_merge", "closed_at"] {
        if let Some(v) = current.get(key) {
            closed.insert(key.to_string(), v.clone());
        }
    }
    crate::gate::ledger::record_verdict_at(path, &closed, None)?;
    Ok(true)
}

/// Where the branch tip sits relative to the commit the verdict named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipRelation {
    /// The tip IS the reviewed commit — no new work since the review.
    AtReviewedSha,
    /// The reviewed commit is an ancestor of a different tip — new commits
    /// landed after the review.
    AdvancedPast,
    /// The tip differs but the reviewed commit is not in its history — the
    /// branch was amended / rebased / force-pushed since the review.
    Rewritten,
    /// Could not be established: no sha recorded, the tip is unreadable, or
    /// the reviewed sha is not an object in this repo.
    Unknown,
}

/// Pure classifier. `reviewed_sha` / `tip_sha` must already be full,
/// repo-resolved object names (the caller expands them with `git rev-parse`);
/// `reviewed_is_ancestor_of_tip` is `git merge-base --is-ancestor`'s answer,
/// `None` when that probe itself failed.
pub fn classify_tip_relation(
    reviewed_sha: Option<&str>,
    tip_sha: Option<&str>,
    reviewed_is_ancestor_of_tip: Option<bool>,
) -> TipRelation {
    let (Some(reviewed), Some(tip)) = (reviewed_sha, tip_sha) else {
        return TipRelation::Unknown;
    };
    if reviewed.eq_ignore_ascii_case(tip) {
        return TipRelation::AtReviewedSha;
    }
    match reviewed_is_ancestor_of_tip {
        Some(true) => TipRelation::AdvancedPast,
        Some(false) => TipRelation::Rewritten,
        None => TipRelation::Unknown,
    }
}

/// Whether a routed reviewer-queue entry is actionable BY THE REVIEWER, or
/// whether it already has a verdict covering the current head and the real
/// next step lies elsewhere. BUG-1508: a routed entry that doesn't say this
/// reads as review-to-do even when four out of five are really rework, so a
/// queue that "reads five-deep" can in fact have one real review outstanding.
// trace:BUG-1508 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewActionability {
    /// No verdict exists that provably covers the current head: no verdict
    /// at all, a verdict whose sha differs from the head (advanced or
    /// rewritten), OR a verdict that can never be placed against a head
    /// (no `reviewed_sha` recorded) — criterion 8 treats that last case as
    /// ABSENT rather than reassuring, per PRIN-5. Actionable to the reviewer.
    NeedsReview,
    /// A blocking verdict (request-changes / rejected) covers the EXACT
    /// current head. The spec still needs attention — criterion 2 — but the
    /// attention is rework by the implementer, not a fresh review.
    AwaitingRework,
    /// External evidence is pending; resume with a fresh review.
    Waiting,
    /// A non-blocking verdict (approved) covers the exact current head.
    /// Nothing further is owed to the reviewer role for this head.
    Resolved,
}

impl ReviewActionability {
    /// Stable machine-readable token (used for `--json` output and the
    /// queue-list annotation). Never a user-facing sentence.
    // trace:BUG-1508 | ai:claude
    pub fn as_str(&self) -> &'static str {
        match self {
            ReviewActionability::NeedsReview => "needs-review",
            ReviewActionability::AwaitingRework => "awaiting-rework",
            ReviewActionability::Waiting => "waiting",
            ReviewActionability::Resolved => "resolved",
        }
    }
}

/// Classify a routed reviewer entry's actionability from its recorded
/// verdict and where the current head sits relative to it (criterion 1).
///
/// Deliberately re-derived from live inputs every call rather than cached:
/// when the head later moves, `relation` stops being `AtReviewedSha` on the
/// very next read and the entry reappears as `NeedsReview` with no special
/// handling required — criterion 3.
///
/// `TipRelation::Unknown` already covers both "no `reviewed_sha` was ever
/// recorded" (criterion 8's permanently-indeterminate population — 409 of
/// 543 verdict files corpus-wide) and "the ancestry probe itself failed" —
/// both fold into `NeedsReview` here, the fail-closed, PRIN-5-consistent
/// answer: absent evidence is never read as good evidence.
// trace:BUG-1508 | ai:claude
pub fn review_actionability(
    project_root: &Path,
    key: &str,
    verdict: Option<&RecordedVerdict>,
    relation: TipRelation,
) -> ReviewActionability {
    let Some(v) = verdict else {
        return ReviewActionability::NeedsReview;
    };
    // Closure and parsed approval labels cannot confer review authority.
    // Keep closed refusal lifecycle handling below, without laundering an
    // unattested approval through that shortcut.
    // trace:BUG-2398 | ai:codex
    if !v.kind.blocks_done() {
        // For a completed approval, validate the original review independently
        // of its lifecycle close. The close itself supplies no authority.
        let mut approval = v.clone();
        approval.closed_by_merge = None;
        approval.closed_at = None;
        // trace:BUG-3123 | ai:claude — a landed change is not judged again:
        // for a record a merge closed, the seat and the proof follow the old
        // rule.
        let landed = v.is_closed().then_some(LandedSeatRule(()));
        if !crate::gate::review_approval::independent_approval_authorized_as(
            project_root,
            &[key.to_string()],
            v.reviewed_branch.as_deref(),
            &approval,
            landed,
        ) {
            return ReviewActionability::NeedsReview;
        }
    }
    // BUG-1529: a refusal that was closed out by a merge is not something the
    // reviewer role still owes rework on — the branch that would have
    // answered it already shipped. Checked ahead of the sha relation so a
    // closed record reads Resolved even though the head has since moved past
    // the reviewed sha (it always has, by the time a merge closes it).
    if v.is_closed() {
        return ReviewActionability::Resolved;
    }
    if relation != TipRelation::AtReviewedSha {
        return ReviewActionability::NeedsReview;
    }
    // trace:BUG-2500 | ai:codex — a moved head needs ordinary review.
    if v.kind == VerdictKind::Waiting {
        ReviewActionability::Waiting
    } else if v.kind.blocks_done() {
        ReviewActionability::AwaitingRework
    } else {
        ReviewActionability::Resolved
    }
}

/// The gate's decision. `Refuse` lines are printed and the command exits
/// non-zero; `Warn` lines are printed and the command continues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictGate {
    /// No blocking verdict, or the branch clearly moved past it.
    Proceed,
    /// Proceed, but say something first.
    Warn(Vec<String>),
    /// Stop: the last word on this spec was "changes requested" and there is
    /// no evidence the branch answered it.
    Refuse(Vec<String>),
}

/// Pure policy: may `queue done` proceed given the recorded verdict and where
/// the branch tip sits relative to it?
///
/// - no verdict, or a non-blocking one → proceed
/// - blocking verdict, tip advanced past the reviewed sha → proceed
/// - blocking verdict, branch rewritten since the review → proceed, loudly
/// - blocking verdict, tip still at the reviewed sha → REFUSE
/// - blocking verdict, relation unknown (no sha recorded / unreadable tip)
///   → REFUSE. A gate that cannot establish the answer must not wave the
///   work through; that silent-skip is exactly how rejected code shipped.
pub fn queue_done_verdict_gate(
    display_id: &str,
    verdict: Option<&RecordedVerdict>,
    relation: TipRelation,
) -> VerdictGate {
    let Some(v) = verdict else {
        return VerdictGate::Proceed;
    };
    if v.is_closed() && v.kind == VerdictKind::Waiting {
        return VerdictGate::Proceed;
    }
    // trace:BUG-2500 | ai:codex
    if v.kind == VerdictKind::Waiting {
        return VerdictGate::Refuse(vec![
            format!("{display_id}: WAITING — {}", v.summary.as_deref().unwrap_or("external evidence required")),
            "Resume with a fresh recorded review at the current head; CI green or an advanced head alone does not clear waiting.".to_string(),
        ]);
    }
    // An approval without a commit is not authorization for any particular
    // head. Fail closed for every verdict kind, including APPROVED: otherwise
    // a legacy hand-written file silently bypasses the post-review SHA guard.
    // trace:BUG-1467 | ai:codex
    if v.reviewed_sha.is_none() {
        return VerdictGate::Refuse(vec![
            format!(
                "error: aida queue done refused (exit 1) — the last review of {display_id} is UNVERIFIABLE because it records no reviewed_sha, so this check could not establish which head it covered."
            ),
            summary_line(v),
            format!(
                "Record a fresh verdict against the current head: `aida review record {display_id} --verdict approved --summary \"<why>\"`."
            ),
        ]
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect());
    }
    // An unrecognised verdict word is not evidence of approval. `handle_review_record`
    // already refuses to WRITE one (`VerdictKind::Unknown` bails before the file is
    // written), but an older/hand-edited file can still carry a word `parse` does not
    // recognise, and falling through the way `blocks_done() == false` handles a real
    // Approved verdict would silently treat "could not classify" as "passed" — the same
    // shape as the preflight Skipped-funnels-to-Open defect. Refuse and say why instead.
    // trace:BUG-1507 | ai:claude (PRIN-5: absent is not good evidence)
    if v.kind == VerdictKind::Unknown {
        return VerdictGate::Refuse(
            vec![
                format!(
                    "error: aida queue done refused (exit 1) — the last review of {display_id} \
                     recorded an unrecognised verdict word `{}`, so this check cannot determine \
                     whether the review passed or blocked.",
                    v.raw
                ),
                summary_line(v),
                "A review gate that cannot classify the verdict must not wave work through. \
                 Record a fresh, recognised verdict against the current head: `aida review \
                 record` accepts approved, request-changes, rejected, or waiting."
                    .to_string(),
            ]
            .into_iter()
            .filter(|l| !l.is_empty())
            .collect(),
        );
    }
    if !v.kind.blocks_done() {
        return non_blocking_verdict_gate(display_id, v, relation);
    }
    let when = v
        .recorded_at
        .as_deref()
        .map(|t| format!(" recorded {t}"))
        .unwrap_or_default();
    let named_sha = v
        .reviewed_sha
        .as_deref()
        .map(|s| short_sha(s).to_string())
        .unwrap_or_else(|| "an unrecorded commit".to_string());
    let override_line = format!(
        "Override (only when you know the review was answered another way): \
         `aida queue done {display_id} --force` — it prints the verdict it is overriding."
    );
    let clear_line = format!(
        "Or clear the verdict after a fresh look: \
         `aida review record {display_id} --verdict approved --summary \"<why>\"`."
    );
    match relation {
        TipRelation::AdvancedPast => VerdictGate::Proceed,
        TipRelation::Rewritten => VerdictGate::Warn(vec![format!(
            "warning: the last review of {display_id} was {}{} against {}, and that commit is no \
             longer in the branch's history (amended / rebased / force-pushed). Proceeding — \
             confirm the review's findings were actually addressed.",
            v.kind.label(),
            when,
            named_sha
        )]),
        TipRelation::AtReviewedSha => VerdictGate::Refuse(vec![
            format!(
                "error: aida queue done refused (exit 1) — the last review of {display_id} was {}{} \
                 against {}, and the branch tip is still that exact commit.",
                v.kind.label(),
                when,
                named_sha
            ),
            summary_line(v),
            "Nothing has changed since the review, so marking this done would ship the reviewed \
             code unchanged. Address the review, commit, then re-run."
                .to_string(),
            override_line,
            clear_line,
        ]
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect()),
        TipRelation::Unknown => VerdictGate::Refuse(vec![
            format!(
                "error: aida queue done refused (exit 1) — the last review of {display_id} was {}{}, \
                 and this check could not establish whether the branch has moved past {} since.",
                v.kind.label(),
                when,
                named_sha
            ),
            summary_line(v),
            "A review gate that cannot answer must not wave work through. Re-review the current \
             branch, or record the commit the review covered."
                .to_string(),
            override_line,
            clear_line,
        ]
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect()),
    }
}

/// BUG-1466 / BUG-1538: the non-blocking (typically APPROVED) side of the
/// gate. Reaching here already means `v.reviewed_sha` is `Some` — the
/// no-provenance case is refused above, for every kind. What was still
/// missing is this: an approval carries a specific commit, and if the branch
/// has since moved past it with commits the review never saw, treating that
/// as an unqualified "proceed" is the exact PRIN-5 failure this pair of specs
/// names — absent evidence (a review of code that no longer exists) reads as
/// good evidence (an approval of the code about to ship).
///
/// `AdvancedPast` and `Rewritten` WARN rather than refuse: unlike a blocking
/// verdict (where new commits are presumed to be the fix), new commits after
/// an APPROVAL were never reviewed at all, so the honest response is to say
/// so loudly and let the human confirm — not to silently bless them, and not
/// to hard-refuse ordinary post-approval churn (a merge commit, a rebase)
/// that this check cannot itself judge as safe or not. `Unknown` still
/// refuses: a gate that cannot establish the relationship must not answer
/// confidently in either direction.
// trace:BUG-1466 | ai:claude
// trace:BUG-1538 | ai:claude
fn non_blocking_verdict_gate(
    display_id: &str,
    v: &RecordedVerdict,
    relation: TipRelation,
) -> VerdictGate {
    let named_sha = v
        .reviewed_sha
        .as_deref()
        .map(|s| short_sha(s).to_string())
        .unwrap_or_else(|| "an unrecorded commit".to_string());
    match relation {
        TipRelation::AtReviewedSha => VerdictGate::Proceed,
        TipRelation::AdvancedPast => VerdictGate::Warn(vec![format!(
            "warning: {display_id} was {} against {named_sha}, and new commits have landed on \
             the branch since — they were not covered by that review. Confirm they don't need a \
             fresh look before treating this as reviewed.",
            v.kind.label()
        )]),
        TipRelation::Rewritten => VerdictGate::Warn(vec![format!(
            "warning: {display_id} was {} against {named_sha}, and that commit is no longer in \
             the branch's history (amended / rebased / force-pushed) — the approval may not cover \
             the code about to ship.",
            v.kind.label()
        )]),
        TipRelation::Unknown => VerdictGate::Refuse(
            vec![
            format!(
                "error: aida queue done refused (exit 1) — {display_id} was {} against \
                 {named_sha}, and this check could not establish whether the branch has moved \
                 past it since.",
                v.kind.label()
            ),
            summary_line(v),
            "A review gate that cannot answer must not wave work through. Re-review the current \
             branch, or record a fresh verdict against the current head."
                .to_string(),
            format!("Override: `aida queue done {display_id} --force`."),
        ]
            .into_iter()
            .filter(|l| !l.is_empty())
            .collect(),
        ),
    }
}

/// The verdict's one-line rationale, rendered for a refusal block. Empty when
/// none was recorded (the caller filters empties out).
fn summary_line(v: &RecordedVerdict) -> String {
    v.summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("Reviewer said: {s}"))
        .unwrap_or_default()
}

/// BUG-2136: what one `aida review record` call did to the verdict record,
/// stated explicitly so the caller never has to infer it from the
/// informational "previously on record" block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordOutcome {
    /// A new recording landed; `round` counts it together with every
    /// retained earlier round (1 on a first recording).
    Recorded { round: usize },
    /// The record already held a byte-equivalent recording (same commit,
    /// recorder, verdict and findings); nothing new was added.
    Unchanged,
}

/// BUG-2136: compare the record as it stood before the write (`before`, `None`
/// when there was no file) with the object about to be written (`after`).
/// Uses [`recording_key`] to report review signal changes. Retained attested
/// displacement identities do not turn a semantic repeat into a new outcome.
// trace:BUG-2136 trace:TASK-1766 | ai:claude
pub(crate) fn record_outcome(before: Option<&JsonObj>, after: &JsonObj) -> RecordOutcome {
    let identical = before.is_some_and(|prev| {
        prev.get("verdict")
            .and_then(|v| v.as_str())
            .is_some_and(|v| !v.trim().is_empty())
            && recording_key(prev) == recording_key(after)
    });
    if identical {
        return RecordOutcome::Unchanged;
    }
    let retained = after
        .get("rounds")
        .and_then(|v| v.as_array())
        .map_or(0, Vec::len);
    let unarchived = after
        .get("unarchived_rounds")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    RecordOutcome::Recorded {
        round: retained + unarchived + 1,
    }
}

/// First 12 chars of a sha (or the whole string when shorter) — enough to
/// identify a commit in a message without wrapping the line.
pub fn short_sha(sha: &str) -> &str {
    let s = sha.trim();
    if s.len() > 12 {
        &s[..12]
    } else {
        s
    }
}

/// How many review rounds `key` has: the per-commit archive's recordings
/// and the gate ledger's verdict records (M1: a collected round is on the
/// ledger only), a round recorded in both places counted once.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn recorded_round_count(project_root: &Path, key: &str) -> usize {
    let identity = |v: &serde_json::Value| {
        let field = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        (
            field("reviewed_sha"),
            field("recorded_at"),
            field("verdict"),
        )
    };
    let mut seen = std::collections::HashSet::new();
    archived_recordings(&verdict_path(project_root, key))
        .unwrap_or_default()
        .iter()
        .map(identity)
        .chain(
            crate::gate::ledger::project::verdict_records(project_root, key)
                .into_iter()
                .map(|r| identity(&serde_json::Value::Object(r))),
        )
        .filter(|id| seen.insert(id.clone()))
        .count()
}

/// Every key's current verdict (`aida review list`): each legacy file's key
/// and each key the gate ledger holds, read through [`current_verdict`] so a
/// ledger-only verdict is listed and a stale file does not hide a newer one.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub fn list_active_verdicts(project_root: &Path) -> Vec<(String, RecordedVerdict)> {
    active_verdicts_for(project_root, verdict_keys(project_root))
}

/// [`list_active_verdicts`] restricted to `keys`, sorted by key. Resolving a
/// key spawns git subprocesses, so a caller that wants a few keys filters
/// [`verdict_keys`] first instead of resolving every key and discarding most.
// trace:BUG-2540 | ai:claude
pub fn active_verdicts_for(
    project_root: &Path,
    keys: impl IntoIterator<Item = String>,
) -> Vec<(String, RecordedVerdict)> {
    // One gate-ledger discovery for the whole listing, re-validated before
    // each reuse; every key's events are still read fresh.
    // trace:BUG-2543 | ai:claude
    let _discovery = super::ledger::checked::DiscoveryScope::enter();
    let mut out: Vec<(String, RecordedVerdict)> = keys
        .into_iter()
        .filter_map(|key| {
            let verdict = parse_recorded_verdict(&current_verdict(project_root, &key)?.body)?;
            Some((key, verdict))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Every key with a verdict: the stems of the top-level legacy files under
/// `.aida/review-verdicts/` unioned with the keys the gate ledger holds.
/// Directory-scanning readers walk this instead of the directory.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn verdict_keys(project_root: &Path) -> Vec<String> {
    let dir = verdict_path(project_root, "x")
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let file_keys = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("json"))
        .filter_map(|p| Some(p.file_stem()?.to_str()?.to_string()))
        .collect();
    let mut keys = crate::gate::ledger::project::keys_with_ledger(project_root, file_keys);
    keys.extend(super::review_publication::recorded_change_keys(
        project_root,
    ));
    keys.sort();
    keys.dedup();
    keys
}

// STORY-1889: moved from `queue_cmd.rs`.
/// Resolve the review-verdict gate for a spec about to be marked done.
///
/// Reads the recorded verdict (under either id form the caller holds), then —
/// only when that verdict actually blocks — asks git where the branch tip sits
/// relative to the commit the review examined. Returns the decision plus the
/// verdict it was based on, so the caller can name it when `--force`
/// overrides. All policy lives in the pure `review_verdict` functions; this is
/// just the wiring.
// trace:BUG-775 | ai:claude
pub(crate) fn evaluate_review_verdict_gate(
    project_root: &std::path::Path,
    display_id: &str,
    spec_id: &str,
) -> (VerdictGate, Option<RecordedVerdict>) {
    // The verdict may have been recorded in the PRIMARY checkout (where a
    // reviewer runs) while `queue done` runs in an implementer worktree.
    // `.aida/` is per-checkout runtime state, so look in both; the reviewed
    // sha itself resolves either way because worktrees share the object
    // store. trace:BUG-775 | ai:claude
    let primary_root = crate::main_worktree_root_from(project_root);
    // BUG-2403: one selection across both labels; evidence that cannot be
    // selected (ambiguous or refused) and carries no refusal stops the gate
    // instead of reading as "no verdict".
    // trace:BUG-2403 | ai:claude
    let select =
        |root: &Path| crate::gate::review_alias::select_verdict(root, &[display_id, spec_id]);
    let mut selection = select(project_root);
    if matches!(selection, crate::gate::review_alias::AliasSelection::Absent)
        && primary_root != project_root
    {
        selection = select(&primary_root);
    }
    let unavailable = selection.unavailable_reason().map(str::to_string);
    let Some(verdict) = selection.fail_closed() else {
        return match unavailable {
            Some(reason) => (
                VerdictGate::Refuse(vec![format!(
                    "{display_id}'s review verdict cannot be selected: {reason}"
                )]),
                None,
            ),
            None => (VerdictGate::Proceed, None),
        };
    };
    // BUG-1466 / BUG-1538: this used to return early here for every verdict
    // that does not block_done() — which includes APPROVED, the consequential
    // direction. That made `queue_done_verdict_gate`'s own `reviewed_sha ==
    // None` refusal (added for BUG-1467) unreachable from the ONE call site
    // `aida queue done` actually uses, and it meant an approval recorded
    // against an earlier commit cleared the gate identically to a fresh one:
    // relation was never even computed for a non-blocking verdict. The pure
    // gate function now makes this decision for every verdict kind; this
    // wiring must always ask it rather than pre-empting it.
    // trace:BUG-1466 | ai:claude
    // trace:BUG-1538 | ai:claude
    let branch = crate::gate::kernel_deps::current_branch_at(project_root);
    let relation = crate::gate::kernel_deps::verdict_tip_relation(
        project_root,
        branch.as_deref(),
        verdict.reviewed_sha.as_deref(),
    );
    let gate = queue_done_verdict_gate(display_id, Some(&verdict), relation);
    (gate, Some(verdict))
}

#[cfg(test)]
#[path = "tests/review_verdict_tests.rs"]
mod review_verdict_tests;

#[cfg(test)]
#[path = "tests/bug_2403_same_origin_receipt_tests.rs"]
mod bug_2403_same_origin_receipt_tests;

// trace:STORY-2698 | ai:codex
#[cfg(test)]
mod story_2698_tests {
    use super::*;

    #[test]
    fn story_2698_malformed_containers_and_dangling_metadata_fail_closed() {
        for evidence in [
            serde_json::json!({"findings":"unresolved bug"}),
            serde_json::json!({"blocking_findings":"unresolved bug"}),
            serde_json::json!({"findings":null}),
            serde_json::json!({"blocking_findings":{}}),
            serde_json::json!({"findings":[],"blocking_findings":false}),
            serde_json::json!({"findings":[],"blocking_findings":["hidden bug"]}),
            serde_json::json!({"findings":[],"finding_dispositions":[{"severity":"minor","disposition":"deferred","rationale":"later"}]}),
            serde_json::json!({"finding_dispositions":[null]}),
            serde_json::json!({"findings":[],"finding_dispositions":null}),
            serde_json::json!({"findings":[],"finding_dispositions":{}}),
            serde_json::json!({"findings":[null],"finding_dispositions":[null]}),
        ] {
            let mut obj = evidence.as_object().unwrap().clone();
            obj.insert("verdict".into(), "approved".into());
            assert_eq!(
                parse_recorded_verdict(&serde_json::Value::Object(obj).to_string())
                    .unwrap()
                    .kind,
                VerdictKind::RequestChanges,
                "{evidence}"
            );
        }
        for evidence in [
            serde_json::json!({}),
            serde_json::json!({"findings":[]}),
            serde_json::json!({"blocking_findings":[]}),
            serde_json::json!({"finding_dispositions":[]}),
            serde_json::json!({"findings":[],"finding_dispositions":[]}),
        ] {
            for word in ["approved", "request-changes"] {
                let mut obj = evidence.as_object().unwrap().clone();
                obj.insert("verdict".into(), word.into());
                assert_eq!(disposition_verdict(&obj), VerdictKind::parse(word));
            }
        }
    }

    fn record(metadata: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"verdict":"approved", "findings":["a small real bug"],
            "finding_dispositions":metadata})
    }

    #[test]
    fn story_2698_disposition_is_independent_of_severity_and_fails_closed() {
        for severity in ["cosmetic", "minor", "major"] {
            let detail = serde_json::json!({"severity":severity, "disposition":"deferred", "rationale":"follow-up is acceptable"});
            let obj = record(serde_json::json!([detail]));
            assert!(parse_recorded_verdict(&obj.to_string())
                .unwrap()
                .kind
                .approves());
        }
        for detail in [
            serde_json::Value::Null,
            serde_json::json!({"severity":"minor"}),
            serde_json::json!({"severity":"minor", "disposition":"blocking"}),
            serde_json::json!({"severity":"minor", "disposition":"deferred", "rationale":" "}),
            serde_json::json!({"disposition":"deferred", "rationale":"later"}),
            serde_json::json!({"severity":"minor", "disposition":"typo", "rationale":"later"}),
        ] {
            let obj = record(serde_json::json!([detail]));
            assert_eq!(
                parse_recorded_verdict(&obj.to_string()).unwrap().kind,
                VerdictKind::RequestChanges
            );
        }
        for metadata in [
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!([null, null]),
        ] {
            assert_eq!(
                disposition_verdict(record(metadata).as_object().unwrap()),
                VerdictKind::RequestChanges
            );
        }
    }

    #[test]
    fn story_2698_pending_and_mixed_findings_never_approve() {
        let mut obj = record(
            serde_json::json!([{"severity":"minor","disposition":"deferred","rationale":"later"}]),
        );
        obj["sweep_pending"] = true.into();
        assert_eq!(
            disposition_verdict(obj.as_object().unwrap()),
            VerdictKind::RequestChanges
        );
        obj.as_object_mut().unwrap().remove("sweep_pending");
        obj["findings"]
            .as_array_mut()
            .unwrap()
            .push("blocker".into());
        assert_eq!(
            disposition_verdict(obj.as_object().unwrap()),
            VerdictKind::RequestChanges
        );
    }

    #[test]
    fn story_2698_structured_cli_preserves_text_and_normalizes_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("verdict.json");
        let findings = vec![serde_json::json!({"text":"small bug", "severity":"minor", "disposition":"deferred", "rationale":"bounded follow-up"}).to_string()];
        let obj = build_verdict_object(
            tmp.path(),
            &path,
            Some("request-changes"),
            None,
            None,
            None,
            &findings,
            "reviewer",
        )
        .unwrap();
        assert_eq!(obj["verdict"], "approved");
        assert_eq!(obj["findings"], serde_json::json!(["small bug"]));
        assert_eq!(obj["finding_dispositions"][0]["severity"], "minor");
        assert!(incoming_disposition("request-changes", &findings).approves());
        assert_eq!(
            incoming_disposition("approved", &["legacy cosmetic".into()]),
            VerdictKind::RequestChanges
        );
    }
    // trace:STORY-2698 | ai:codex
    #[test]
    fn pending_delivery_reconciliation_requires_same_origin() {
        let approval = serde_json::json!({"verdict":"approved", "release_grant":{"id":"launch-a"}, "recorded_by":"reviewer", "recorded_at":"2026-11-10T00:00:00Z"});
        let mut pending = approval.clone();
        pending["verdict"] = "request-changes".into();
        pending["sweep_pending"] = true.into();
        assert!(same_pending_delivery(
            pending.as_object().unwrap(),
            approval.as_object().unwrap()
        ));
        pending["release_grant"]["id"] = "launch-b".into();
        assert!(!same_pending_delivery(
            pending.as_object().unwrap(),
            approval.as_object().unwrap()
        ));
        pending.as_object_mut().unwrap().remove("sweep_pending");
        assert!(!same_pending_delivery(
            pending.as_object().unwrap(),
            approval.as_object().unwrap()
        ));
    }

    // trace:STORY-2698 | ai:codex
    #[test]
    fn legacy_alias_replacement_agrees_with_preflight() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("verdict.json");
        std::fs::write(&path, r#"{"verdict":"request-changes","blocking_findings":["old bug"],"reviewed_sha":"1111111111111111111111111111111111111111","recorded_by":"reviewer"}"#).unwrap();
        let findings = vec![serde_json::json!({"text":"follow-up", "severity":"minor", "disposition":"deferred", "rationale":"safe later"}).to_string()];
        let obj = build_verdict_object(
            tmp.path(),
            &path,
            Some("approved"),
            None,
            None,
            None,
            &findings,
            "reviewer",
        )
        .unwrap();
        assert!(!obj.contains_key("blocking_findings"));
        assert_eq!(obj["rounds"][0]["blocking_findings"][0], "old bug");
        assert_eq!(
            parse_recorded_verdict(&serde_json::Value::Object(obj).to_string())
                .unwrap()
                .kind,
            VerdictKind::Approved
        );
        assert_eq!(
            incoming_disposition("approved", &findings),
            VerdictKind::Approved
        );
    }

    // trace:BUG-2527 | ai:codex
    #[test]
    fn explicit_approval_refuses_legacy_and_new_blocking_findings() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("verdict.json");
        for key in ["findings", "blocking_findings"] {
            let prior = serde_json::json!({
                "verdict": "request-changes", key: ["unresolved bug"],
                "recorded_by": "reviewer",
            });
            std::fs::write(&path, prior.to_string()).unwrap();
            for findings in [vec![], vec!["new blocking bug".to_string()]] {
                let err = build_verdict_object(
                    tmp.path(),
                    &path,
                    Some("APPROVED"),
                    None,
                    None,
                    None,
                    &findings,
                    "reviewer",
                )
                .unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
                assert!(err.to_string().contains("--finding \"\""));
                let refusal = build_verdict_object(
                    tmp.path(),
                    &path,
                    Some("request-changes"),
                    None,
                    None,
                    None,
                    &findings,
                    "reviewer",
                )
                .unwrap();
                assert_eq!(refusal["verdict"], "request-changes");
            }
        }
    }

    // trace:BUG-2527 | ai:codex
    #[test]
    fn explicit_approval_refuses_carried_findings_until_explicitly_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("verdict.json");
        std::fs::write(&path, r#"{"verdict":"request-changes","findings":["fixed bug"],"reviewed_sha":"1111111111111111111111111111111111111111","recorded_by":"reviewer"}"#).unwrap();
        let inherited = build_verdict_object(
            tmp.path(),
            &path,
            Some("approved"),
            None,
            None,
            None,
            &[],
            "reviewer",
        )
        .unwrap_err();
        assert_eq!(inherited.kind(), std::io::ErrorKind::InvalidInput);
        assert!(inherited.to_string().contains("unresolved review findings"));
        assert!(inherited.to_string().contains("--finding \"\""));
        let unchanged: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(unchanged["verdict"], "request-changes");
        assert!(unchanged.get("rounds").is_none());
        let cleared = build_verdict_object(
            tmp.path(),
            &path,
            Some("approved"),
            None,
            None,
            None,
            &[String::new()],
            "reviewer",
        )
        .unwrap();
        assert_eq!(cleared["verdict"], "approved");
        assert!(!cleared.contains_key("findings"));
        assert_eq!(cleared["rounds"][0]["findings"][0], "fixed bug");
    }
}

// trace:BUG-2564 | ai:claude
#[cfg(test)]
mod bug2564_own_handoff_tests {
    use super::*;

    fn candidate(obj: serde_json::Value) -> VerdictCandidate {
        let body = obj.to_string();
        VerdictCandidate {
            path: PathBuf::from("PR-59.json"),
            verdict: parse_recorded_verdict(&body).unwrap_or_default(),
            obj: obj.as_object().unwrap().clone(),
            body,
            modified: std::time::SystemTime::now(),
        }
    }

    #[test]
    fn own_handoff_needs_both_launch_stamp_and_grant() {
        let own = OwnHandoff {
            launch: "draft-a",
            grant: "g-1",
        };
        let rec = |launch: &str, grant: &str| {
            candidate(serde_json::json!({"verdict":"approved",
                "reviewer_draft":{"launch":launch},
                "recorder_attestation":{"grant_id":grant},
                "release_grant":{"id":grant}}))
        };
        assert!(own.recorded(&rec("draft-a", "g-1")));
        assert!(
            !own.recorded(&rec("draft-b", "g-1")),
            "same grant, other launch"
        );
        assert!(
            !own.recorded(&rec("draft-a", "g-2")),
            "same launch stamp, other grant"
        );
        let unstamped = candidate(serde_json::json!({"verdict":"approved",
            "recorder_attestation":{"grant_id":"g-1"}}));
        assert!(
            !own.recorded(&unstamped),
            "seat or grant alone never qualifies"
        );
        let no_grant = candidate(serde_json::json!({"verdict":"approved",
            "reviewer_draft":{"launch":"draft-a"}}));
        assert!(!own.recorded(&no_grant));
    }

    /// A record whose needs differ from the draft's is not this draft's
    /// replay, and a legacy record with no `needs` key matches only a draft
    /// with no needs. trace:STORY-2897 | ai:claude
    #[test]
    fn story_2897_draft_matches_record_compares_needs() {
        const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
        fn draft(needs: &[ReviewNeed]) -> DraftFacts<'_> {
            DraftFacts {
                pr: 59,
                verdict: "waiting",
                reviewed_sha: HEAD,
                findings: &[],
                needs,
            }
        }
        let head = HEAD;
        let needs: &[ReviewNeed] = &["test:foo::bar".parse().unwrap()];
        let other: &[ReviewNeed] = &["artifact:dist/aida".parse().unwrap()];
        let record = |needs: Option<serde_json::Value>| {
            let mut value =
                serde_json::json!({"verdict":"waiting","reviewed_sha":head,"findings":[]});
            if let Some(needs) = needs {
                value["needs"] = needs;
            }
            value.as_object().unwrap().clone()
        };
        let recorded = record(Some(serde_json::json!(needs)));
        assert!(draft_matches_record(&draft(needs), &recorded));
        assert!(
            !draft_matches_record(&draft(other), &recorded),
            "different needs"
        );
        assert!(
            !draft_matches_record(&draft(&[]), &recorded),
            "draft without needs"
        );
        let legacy = record(None);
        assert!(draft_matches_record(&draft(&[]), &legacy));
        assert!(
            !draft_matches_record(&draft(needs), &legacy),
            "legacy has no needs"
        );
        assert!(draft_matches_record(
            &draft(&[]),
            &record(Some(serde_json::json!([])))
        ));
    }

    #[test]
    fn restore_refuses_a_barrier_that_does_not_match_the_draft() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let finding = serde_json::json!({"text":"P3","severity":"minor",
            "disposition":"deferred","rationale":"later"})
        .to_string();
        let findings = vec![finding];
        let draft = DraftFacts {
            pr: 59,
            verdict: "approved",
            reviewed_sha: head,
            findings: &findings,
            needs: &[],
        };
        let barrier = serde_json::json!({"verdict":"request-changes","sweep_pending":true,
            "reviewed_sha":head,"findings":["P3"],
            "finding_dispositions":[{"text":"P3","severity":"minor","disposition":"deferred","rationale":"later"}]});
        let restored = restore_pending_handoff(barrier.as_object().unwrap(), &draft).unwrap();
        assert_eq!(
            restored.get("verdict"),
            Some(&serde_json::json!("approved"))
        );
        assert!(restored.get("sweep_pending").is_none());
        let mut moved = barrier.clone();
        moved["reviewed_sha"] = "f".repeat(40).into();
        assert!(restore_pending_handoff(moved.as_object().unwrap(), &draft).is_err());
        let mut other = barrier.clone();
        other["findings"] = serde_json::json!(["different"]);
        assert!(restore_pending_handoff(other.as_object().unwrap(), &draft).is_err());
        // Deferred-only findings make even "request-changes" an approval;
        // a rejection never is.
        let refusal = DraftFacts {
            verdict: "rejected",
            ..draft
        };
        assert!(restore_pending_handoff(barrier.as_object().unwrap(), &refusal).is_err());
        let plain = serde_json::json!({"verdict":"approved","reviewed_sha":head});
        assert_eq!(
            restore_pending_handoff(plain.as_object().unwrap(), &draft).unwrap(),
            plain.as_object().unwrap().clone()
        );
    }
}
