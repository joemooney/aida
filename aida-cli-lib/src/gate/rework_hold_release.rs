//! Narrow, recorded release of nonsensitive Rework-only holds.
//! Shares today's record-time seat/grant check. It does not authenticate
//! same-user JSON against forgery or provide the pending authorship ledger.
//! Hold writes are atomic. Hold placements and the release's second pass,
//! label drop and marker removal serialize on the per-PR hold lock
//! (TASK-1757); see [`release_with`] for the order and why it differs from
//! the human clear.
// trace:STORY-1687 | ai:codex
// mandate-gate
use crate::gate::{review_verdict as rv, seat_authority as sa};
mod mh {
    pub(super) use crate::gate::merge_hold_core::*;
    pub(super) use crate::merge_hold::{
        fetch_pinned_change, resolve_pinned_repo, sync_label, ChangeState, LabelSyncError,
        PinnedChange,
    };
}
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value};
use std::path::Path;

pub(crate) const PRINCIPAL: &str = "auto-released:verdict";

/// The same implementer exclusion used by review record on current main.
pub(crate) fn record_seat_allowed(seat: Option<&str>) -> bool {
    seat != Some("implementer")
}

/// Only the supported record handler stamps the grant, after its authority check.
pub(crate) fn stamp_record_grant(root: &Path, obj: &mut Map<String, Value>) {
    obj.remove("release_grant");
    if let sa::GrantCheck::Valid(grant) = sa::grant_check(root) {
        obj.insert(
            "release_grant".into(),
            serde_json::json!({
                "id": grant.id, "subject": grant.subject, "session_id": grant.session_id,
                "recorded_by": obj.get("recorded_by")
            }),
        );
    }
}

// trace:STORY-1698 | ai:claude — shared with the mandate's excluded classes.
pub(crate) fn sensitive(req: &aida_core::Requirement) -> Option<String> {
    use aida_core::ExecutionMode;
    if matches!(
        req.execution_mode,
        Some(ExecutionMode::Guided | ExecutionMode::Operator)
    ) {
        return Some("guided/operator execution requires a human clear".into());
    }
    if crate::presence::is_keystone_class(
        &req.req_type.to_string(),
        req.tags.iter().map(String::as_str),
    ) {
        return Some("keystone-class spec requires a human clear".into());
    }
    let terms = [
        "sandbox",
        "contained",
        "confinement",
        "security",
        "authority",
        "grant",
        "identity",
        "credential",
        "secret",
    ];
    for text in std::iter::once(&req.title).chain(req.tags.iter()) {
        let text = text.to_ascii_lowercase();
        if let Some(term) = terms.iter().find(|term| text.contains(**term)) {
            return Some(format!(
                "sensitive spec metadata ({term}) requires a human clear"
            ));
        }
    }
    None
}

/// What an eligible approval releases: the verdict reference written into the
/// hold ledger, and the mandate that covered a sensitive spec, when one did.
// trace:STORY-1697 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub verdict: mh::VerdictRef,
    pub mandate: Option<String>,
    pub coverage: Option<crate::gate::review_carryover::CarryOver>,
}

/// The outcome of one auto-release attempt that did not refuse.
// trace:STORY-1697 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    NoHold,
    Released { mandate: Option<String> },
}

impl Outcome {
    pub(crate) fn line(&self, pr: u64) -> String {
        match self {
            Self::NoHold => format!("PR #{pr}: no active local hold"),
            Self::Released { mandate: None } => {
                format!("PR #{pr}: merge-hold auto-released by recorded verdict")
            }
            Self::Released { mandate: Some(id) } => format!(
                "PR #{pr}: merge-hold auto-released by recorded verdict ({})",
                crate::gate::mandate::release_note(id)
            ),
        }
    }
}

/// The round history the arming refusal is read from beyond the verdict's
/// own inline `rounds`: the recordings the writer keeps in the verdict's
/// per-commit archive ([`rv::archived_recordings`]), and where that archive
/// is, for the fail-closed refusal.
// trace:BUG-2186 | ai:claude
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct RetainedHistory {
    pub archived: Vec<Value>,
    pub location: String,
}

impl RetainedHistory {
    /// Read the archive beside the verdict file at `path`.
    // trace:BUG-2186 | ai:claude
    pub(crate) fn beside(path: &Path) -> Result<Self> {
        let location = rv::verdict_archive_dir(path).map_or_else(
            || format!("no per-commit archive for {}", path.display()),
            |dir| dir.display().to_string(),
        );
        let archived = rv::archived_recordings(path)
            .map_err(|why| anyhow::anyhow!("retained verdict history is unreadable: {why}"))?;
        Ok(Self { archived, location })
    }

    /// Every round the gate-ledger projection holds for `key`: the legacy
    /// per-commit archive, read through, then the ledger's own rounds (M1
    /// slice 2: the writer keeps history on the ledger only). Neither source
    /// alone is required.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    pub(crate) fn projected(root: &Path, key: &str) -> Result<Self> {
        let store = crate::gate::ledger::hold::read_root(root);
        let file = rv::verdict_path(&store, key);
        let mut history = Self::beside(&file)?;
        let ledger = crate::gate::ledger::project::verdict_records(root, key);
        if !ledger.is_empty() {
            history.location = format!("{} and the {key} gate ledger", history.location);
            history
                .archived
                .extend(ledger.into_iter().map(Value::Object));
        }
        // trace:STORY-2698 | ai:codex — delivery state is not a refusal round.
        history
            .archived
            .retain(|round| !rv::delivery_pending(round));
        Ok(history)
    }
}

/// Where this build of the writer keeps round history, named in refusals.
// trace:BUG-2186 | ai:claude
fn history_note(history: &RetainedHistory) -> String {
    format!(
        "looked in the verdict's `rounds` and its per-commit archive {} (where aida {} ({}) records each round)",
        history.location,
        env!("CARGO_PKG_VERSION"),
        rv::short_sha(env!("AIDA_BUILD_GIT_SHA"))
    )
}

fn timestamp(value: Option<&Value>, context: &str) -> Result<DateTime<FixedOffset>> {
    let text = value
        .and_then(Value::as_str)
        .context(format!("missing {context} timestamp"))?;
    DateTime::parse_from_rfc3339(text).with_context(|| format!("invalid {context} timestamp"))
}

/// Pure eligibility: callers inject the revalidated recorded reviewer's grant
/// and the mandate lookup. `mandate` is consulted only after every other
/// check passed and only when a covered spec is sensitive; `Ok(id)` lets an
/// active `--include-supervised` mandate cover that spec (STORY-1697).
/// `release_check` is merge-hold clear's release condition for this hold at
/// `head` ([`crate::pr_cmd::ship_refusal_release`]) — the arming evidence
/// when no round history survives (BUG-2216).
#[cfg(test)]
fn eligible(
    hold: &mh::MergeHoldRecord,
    body: &Value,
    history: &RetainedHistory,
    head: &str,
    specs: &[Option<&aida_core::Requirement>],
    authority: &sa::GrantCheck,
    mandate: &dyn Fn() -> Result<String>,
    release_check: &mh::RefusalRelease,
) -> Result<Release> {
    eligible_with_coverage(
        hold,
        body,
        history,
        head,
        specs,
        authority,
        mandate,
        release_check,
        None,
    )
}

// trace:STORY-2694 | ai:codex
fn eligible_with_coverage(
    hold: &mh::MergeHoldRecord,
    body: &Value,
    history: &RetainedHistory,
    head: &str,
    specs: &[Option<&aida_core::Requirement>],
    authority: &sa::GrantCheck,
    mandate: &dyn Fn() -> Result<String>,
    release_check: &mh::RefusalRelease,
    coverage: Option<crate::gate::review_carryover::CarryOver>,
) -> Result<Release> {
    ensure!(
        !hold.legacy
            && hold.reason_kind == mh::HoldReasonKind::Rework
            && hold
                .absorbed
                .iter()
                .all(|h| h.reason_kind == mh::HoldReasonKind::Rework),
        "only nonlegacy Rework-only holds can auto-release; composed holds require a human clear"
    );
    ensure!(
        !specs.is_empty(),
        "covered specs are missing; human clear required"
    );
    let mut sensitive_reason = None;
    for req in specs {
        let req = req.context("covered spec is missing or unreadable; human clear required")?;
        // Operator-only and decide-mode specs never release without a human,
        // whatever a mandate says. trace:STORY-1697 | ai:claude
        if let Some(class) = crate::gate::mandate::always_human_class(req) {
            let human = format!("{class} spec always requires a human clear");
            match sensitive(req) {
                Some(reason) => bail!("{reason}; {human}"),
                None => bail!("{human}"),
            }
        }
        if let Some(reason) = sensitive(req) {
            sensitive_reason.get_or_insert(reason);
        }
    }
    // TASK-1757: an approval recorded under another key (the spec instead of
    // the `PR-N` the refusal armed, or the reverse) leaves this one
    // unanswered; say which key the release reads.
    // trace:TASK-1951 trace:TASK-1757 | ai:claude
    let raw = body.get("verdict").and_then(Value::as_str);
    if raw.map(rv::VerdictKind::parse) != Some(rv::VerdictKind::Approved) {
        let key = hold.verdict_ref.as_ref().map_or("?", |r| r.key.as_str());
        bail!(
            "verdict is not APPROVED: the latest verdict recorded under {key} is {}; \
             auto-release reads the key the refusal was recorded under, so record the \
             approval as `aida review record {key}`",
            raw.unwrap_or("missing")
        );
    }
    let sha = body
        .get("reviewed_sha")
        .and_then(Value::as_str)
        .context("approval has no head SHA")?;
    ensure!(
        head.len() == 40
            && crate::gate::kernel_deps::is_hex_sha(head)
            && (sha == head
                // trace:STORY-2696 | ai:codex — cached coverage obeys the recording policy.
                || (body
                    .get("recorder_attestation")
                    .is_none_or(|v| serde_json::from_value::<rv::RecorderAttestation>(v.clone())
                        .is_ok_and(|a| a.carry_eligible))
                    && coverage.as_ref().is_some_and(|proof| proof.pr == hold.pr
                        && proof.approved_sha == sha
                        && proof.new_head == head))),
        "approval is at a stale or unverifiable head"
    );
    let grant = match authority {
        sa::GrantCheck::Valid(grant) => grant,
        sa::GrantCheck::Absent => bail!("approval has no validated reviewer grant"),
        sa::GrantCheck::Rejected { reason, .. } => bail!("reviewer grant rejected: {reason}"),
    };
    ensure!(
        record_seat_allowed(Some(&grant.seat)),
        "recorder is an implementer (author/self-review)"
    );
    let att = body
        .get("release_grant")
        .context("approval lacks record-time grant provenance")?;
    ensure!(
        att.get("id").and_then(Value::as_str) == Some(grant.id.as_str())
            && att.get("subject").and_then(Value::as_str) == Some(grant.subject.as_str())
            && att.get("session_id").and_then(Value::as_str) == Some(grant.session_id.as_str()),
        "recorded reviewer identity does not match its valid grant"
    );
    let reviewer = body
        .get("recorded_by")
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .context("approval has no recording identity")?;
    ensure!(
        att.get("recorded_by").and_then(Value::as_str) == Some(reviewer),
        "recorded reviewer identity changed after review record"
    );
    let approved_at = timestamp(body.get("recorded_at"), "approval")?;
    // BUG-2186: the arming refusal is read from wherever the writer keeps
    // it — inline `rounds` when the current file survived between rounds,
    // else the per-commit archive the reviewer launchers never clear.
    // trace:BUG-2186 | ai:claude
    let rounds = retained_rounds(body)?.iter().chain(&history.archived);
    let mut armed = false;
    for round in rounds {
        if rv::delivery_pending(round) {
            continue;
        }
        let kind = round
            .get("verdict")
            .and_then(Value::as_str)
            .map(rv::VerdictKind::parse)
            .context("ambiguous retained verdict provenance")?;
        ensure!(
            kind != rv::VerdictKind::Unknown,
            "ambiguous retained verdict provenance"
        );
        if kind.requires_changes() {
            let at = timestamp(round.get("recorded_at"), "arming refusal")?;
            ensure!(
                approved_at > at,
                "approval is not strictly newer than the arming refusal"
            );
            armed = true;
        }
    }
    // BUG-2216: a fresh reviewer worktree keeps no round history, which left
    // answered refusal holds armed until a human cleared them (#2885, #2886,
    // #2868). The hold marker itself is the arming evidence; whether this
    // approval answers it is merge-hold clear's own release-condition check,
    // which fails closed (approval at the live head under the hold's key,
    // not outranked by a newer refusal). trace:BUG-2216 | ai:claude
    if !armed {
        match release_check {
            mh::RefusalRelease::Released(_) => {}
            mh::RefusalRelease::Held(why) => bail!(
                "no retained arming round ({}) and the hold's release condition is not met: {why}",
                history_note(history)
            ),
        }
    }
    let key = hold
        .verdict_ref
        .as_ref()
        .context("hold has no arming verdict reference")?
        .key
        .clone();
    // STORY-1697: a sensitive spec still needs a human clear unless an active
    // mandate minted with --include-supervised covers this release.
    // trace:STORY-1697 | ai:claude
    let mandate = match sensitive_reason {
        None => None,
        Some(reason) => Some(mandate().map_err(|why| anyhow::anyhow!("{reason} ({why:#})"))?),
    };
    Ok(Release {
        verdict: mh::VerdictRef::new(&key, Some(hold.pr), Some(sha.into()), Some(reviewer.into())),
        mandate,
        coverage,
    })
}

/// BUG-1918's approval gate at the PR's current head, as the drain merge
/// applies it: the newest open approval carries a re-validated recorder
/// attestation from a session independent of the PR's authors, and it covers
/// `head`. Release refuses on either.
// trace:STORY-1697 | ai:claude
pub(crate) fn approval_attested(
    candidates: &[rv::RecordedVerdict],
    policy: &crate::gate::ship::ShipApprovalPolicy,
    head: &str,
    pr: u64,
) -> Result<()> {
    crate::gate::approval::drain_merge_approval_gate(candidates, policy, Some(head), pr)
        .map_err(|failure| anyhow::anyhow!("{}", failure.reason))
}

// trace:BUG-2718 | ai:codex
fn selected_approval_attested(
    candidates: &[rv::RecordedVerdict],
    selected: Option<&rv::RecordedVerdict>,
    policy: &crate::gate::ship::ShipApprovalPolicy,
    head: &str,
    pr: u64,
) -> Result<()> {
    if let Some(selected) = selected {
        ensure!(
            candidates.contains(selected),
            "change approval is absent from the effective approval evidence"
        );
        approval_attested(std::slice::from_ref(selected), policy, head, pr)?;
    }
    approval_attested(candidates, policy, head, pr)
}

/// I/O seam shared by automatic recording and explicit retries. A failed audit
/// or mirror write leaves the active marker in place; repeated successful calls
/// are no-ops. The audit flag prevents duplicate comments on a mirror retry.
///
/// TASK-1757 order and locking. Auto-release records the clearance, posts the
/// audit comment, drops the labels, and only then removes the marker: no
/// human is present to retry, so the marker stays armed until the forge
/// agrees. The human `aida merge-hold clear` records the clearance, removes
/// the marker, then drops the labels, because the operator at the terminal
/// sees a label failure and re-runs it. The clearance record, the second
/// validation pass, the label drop and the marker removal run under the hold
/// lock ([`mh::with_hold_lock`]), so a re-arm cannot land between the check and
/// the removal. A second pass that refuses supersedes the clearance it
/// recorded, so it is never read as a release.
///
/// TASK-2285: two auto-releases of one PR can overlap (the record-time
/// release and an `aida merge-hold auto-release` sweep). The clearance is
/// read, compared and written only under the lock, after re-checking that the
/// marker is still armed, so the loser either finds the winner done and
/// changes nothing or refuses busy having written nothing. The marker is
/// removed only while the clearance it answers still exists. No interleaving
/// leaves the marker gone without a clearance, which the tamper check would
/// report as a hand-deletion.
///
/// Trade-off (TASK-2251): the audit comment, the second head validation and
/// the label drop are forge calls made while the per-PR hold lock is held,
/// because moving any of them out would let a re-arm land between the
/// recorded clearance and the marker removal. A slow forge (longer than
/// `HOLD_LOCK_WAIT`) therefore makes a concurrent placement, re-arm or human
/// `aida merge-hold clear` refuse busy. That fails closed: the caller
/// re-runs, and nothing was half-written.
// trace:TASK-1951 trace:TASK-1757 trace:TASK-2285 trace:TASK-2251 | ai:claude
fn release_with(
    root: &Path,
    hold: &mh::MergeHoldRecord,
    release: &Release,
    also: &[mh::VerdictRef],
    mut validate: impl FnMut() -> Result<String>,
    comment: impl Fn(&str) -> Result<()>,
    labels: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let verdict = &release.verdict;
    // The clearance binds the live head; the verdict retains the reviewed head.
    // trace:STORY-2694 | ai:codex
    let target = release
        .coverage
        .as_ref()
        .map(|p| p.new_head.as_str())
        .or(verdict.reviewed_sha.as_deref());
    ensure!(
        Some(validate()?.as_str()) == target,
        "PR head moved before release"
    );
    // Every clearance read and write happens under the lock: an overlapping
    // release either finished first (its clearance stands, the marker is
    // gone) or waits, and a busy refusal has written nothing (TASK-2285).
    // trace:TASK-1951 trace:TASK-2285 | ai:claude
    // M1 slice 2: every step is an event on the PR's gate ledger, appended
    // under the per-PR hold lock. The authorization (with its audit comment)
    // is recorded before the second validation; a refusing second pass
    // appends `release-withdrawn`; the release itself is one `hold-release`
    // event, appended last, so there is no window in which the hold is gone
    // without its clearance (TASK-2285).
    // trace:TASK-1951 trace:TASK-2285 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
    let locked = mh::with_hold_lock(root, hold.pr, || -> Result<()> {
        let state = crate::gate::ledger::hold::state(root, hold.pr);
        if state.open.is_none() {
            bail!("a concurrent release already removed the hold; its clearance stands");
        }
        let also_json = serde_json::to_value(also)?;
        let existing = state.authorized.clone().map(Value::Object);
        let same = existing.as_ref().is_some_and(|v| {
            v.get("cleared_by").and_then(Value::as_str) == Some(PRINCIPAL)
                && v.get("target_head_sha").and_then(Value::as_str) == target
                && v.get("approval_coverage")
                    == release
                        .coverage
                        .as_ref()
                        .map(mh::carried_approval_report)
                        .as_ref()
                && v.get("released_by_verdict") == serde_json::to_value(verdict).ok().as_ref()
                && v.get("also_released_by")
                    .unwrap_or(&Value::Array(Vec::new()))
                    == &also_json
        });
        let posted = same
            && existing
                .as_ref()
                .is_some_and(|v| v.get("audit_comment_posted") == Some(&Value::Bool(true)));
        let mut approved_hold = hold.clone();
        approved_hold.target_head_sha = target.map(str::to_string);
        // trace:STORY-1697 trace:BUG-2123 | ai:claude
        let mut clearance = mh::clearance_for(
            &approved_hold,
            PRINCIPAL,
            Some(verdict.clone()),
            release.mandate.clone(),
        )?;
        if let Some(proof) = &release.coverage {
            clearance.insert(
                "approval_coverage".into(),
                mh::carried_approval_report(proof),
            );
        }
        if !also.is_empty() {
            clearance.insert("also_released_by".into(), also_json.clone());
        }
        let authorize = |posted: bool| -> Result<()> {
            let mut clearance = clearance.clone();
            clearance.insert("audit_comment_posted".into(), Value::Bool(posted));
            crate::gate::ledger::hold::append(
                root,
                hold.pr,
                crate::gate::ledger::EventBody::ReleaseAuthorized { clearance },
                target,
                None,
            )?;
            Ok(())
        };
        // The authorization is recorded before its audit comment is posted,
        // and marked posted after, so a failed comment is retried and a
        // failed record never leaves a comment claiming one.
        if !same {
            authorize(false)?;
        }
        if !posted {
            let specs = match &release.mandate {
                None => "covered specs require no human signoff".to_string(),
                Some(id) => format!(
                    "a sensitive covered spec is {}",
                    crate::gate::mandate::release_note(id)
                ),
            };
            let coverage_note = release.coverage.as_ref().map_or(String::new(), |proof| {
                format!(
                    " APPROVED at {}, carried to {} (proof base {} at {}).",
                    proof.approved_sha, proof.new_head, proof.base_ref, proof.base_tip
                )
            });
            let answered = if also.is_empty() {
                String::new()
            } else {
                format!(
                    " It also answers the absorbed refusals {}.",
                    also.iter()
                        .map(mh::VerdictRef::path)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            comment(&format!("Recorded auto-release authorization: {} by {} at {}. Recorded clearance principal `{PRINCIPAL}`; all hold kinds are Rework and {specs}.{answered}{coverage_note}",
                verdict.path(), verdict.recorded_by.as_deref().unwrap_or_default(), verdict.reviewed_sha.as_deref().unwrap_or_default()))?;
            authorize(true)?;
        }
        clearance.insert("audit_comment_posted".into(), Value::Bool(true));
        let second = validate().and_then(|head| {
            ensure!(
                Some(head.as_str()) == target,
                "PR head moved before release"
            );
            Ok(())
        });
        let now = crate::gate::ledger::hold::state(root, hold.pr);
        if now.open.is_none() {
            // trace:TASK-1951 trace:TASK-2285 | ai:claude
            let why = anyhow::anyhow!(
                "a concurrent release already removed the hold; its clearance stands"
            );
            return Err(match second {
                Err(second) => second.context(why),
                Ok(()) => why,
            });
        }
        if let Err(why) = second {
            // trace:TASK-1951 trace:TASK-1757 | ai:claude
            withdraw_authorization(root, hold.pr, &why, &comment);
            return Err(why);
        }
        ensure!(
            now.authorized.is_some(),
            "the auto-release clearance was withdrawn by a concurrent release; the hold \
             stays armed (re-run `aida merge-hold auto-release`)"
        );
        labels()?;
        crate::gate::ledger::hold::release(root, hold.pr, clearance)?;
        // BUG-2216: the release path's event, as ship's release emits it —
        // who released, and that no human attested. Inside the lock, on the
        // one successful release, so it is emitted exactly once.
        // trace:BUG-2216 | ai:claude
        let mut hold_event = crate::events::Event::new(
            None,
            "",
            crate::events::EventKind::MergeHoldChanged {
                pr: hold.pr as u32,
                placed: false,
                reason: Some(match &release.mandate {
                    Some(id) => format!(
                        "{} — auto-released by recorded verdict {}",
                        crate::gate::mandate::release_note(id),
                        verdict.path()
                    ),
                    None => format!("auto-released by recorded verdict {}", verdict.path()),
                }),
                principal: Some(PRINCIPAL.to_string()),
                human_attested: false,
            },
        );
        hold_event.seat = crate::events::active_seat();
        crate::events::emit(&mh::hold_store_root(root), &hold_event);
        Ok(())
    });
    match locked {
        Ok(released) => released,
        // Busy: nothing was recorded, so there is nothing to withdraw.
        Err(busy) => Err(anyhow::Error::new(busy)),
    }
}

/// TASK-1757: the second validation pass refused after the authorization
/// was recorded. Append `release-withdrawn` (the authorization stays on the
/// ledger for audit and no longer counts) and say so on the PR, best-effort.
// trace:TASK-1951 trace:TASK-1757 trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
fn withdraw_authorization(
    root: &Path,
    pr: u64,
    why: &anyhow::Error,
    comment: &dyn Fn(&str) -> Result<()>,
) {
    if crate::gate::ledger::hold::state(root, pr)
        .authorized
        .is_none()
    {
        return;
    }
    if let Err(e) = crate::gate::ledger::hold::append(
        root,
        pr,
        crate::gate::ledger::EventBody::ReleaseWithdrawn {
            reason: format!("{why:#}"),
        },
        None,
        None,
    ) {
        eprintln!(
            "  warning: could not withdraw PR #{pr}'s auto-release authorization on its gate ledger ({e})"
        );
        return;
    }
    let _ = comment(&format!(
        "Auto-release authorization withdrawn: {why:#}. The hold stays armed; the withdrawn authorization stays on the gate ledger."
    ));
}

// Reads and forge effects are injected; eligibility and both release-time rechecks
// stay in the same path used by production. No test-only authority bypass.
// trace:STORY-1687 | ai:codex
struct AutoReleaseIo<'a> {
    live_head: &'a dyn Fn() -> Result<Option<mh::PinnedChange>>,
    read_hold: &'a dyn Fn() -> Option<mh::MergeHoldRecord>,
    covered_specs: &'a dyn Fn() -> Result<(Vec<String>, aida_core::RequirementsStore)>,
    change_key: Option<(crate::gate::ledger::ChangeKey, &'a Path)>,
    read_body: &'a dyn Fn(&str) -> Result<Value>,
    /// The archived round history beside the arming verdict.
    // trace:BUG-2186 | ai:claude
    read_history: &'a dyn Fn(&str) -> Result<RetainedHistory>,
    read_corpus: &'a dyn Fn(&[String]) -> Result<Vec<(String, String)>>,
    grant_check: &'a dyn Fn(&str, &str) -> sa::GrantCheck,
    /// BUG-1918 attestation + head coverage ([`approval_attested`]).
    // trace:STORY-1697 | ai:claude
    approval_authority: &'a dyn Fn(&str, Option<&rv::RecordedVerdict>) -> Result<()>,
    /// Revalidated durable coverage, reconciled with the live corpus on every pass.
    coverage: &'a dyn Fn(&str) -> Result<Option<crate::gate::review_carryover::CarryOver>>,
    /// The mandate covering a sensitive release, re-read on every call.
    mandate: &'a dyn Fn() -> Result<String>,
    /// BUG-2216: merge-hold clear's release condition for a hold at a head
    /// ([`crate::pr_cmd::ship_refusal_release`]) — the arming evidence when
    /// no round history survives.
    // trace:BUG-2216 | ai:claude
    refusal_release: &'a dyn Fn(&mh::MergeHoldRecord, &str) -> mh::RefusalRelease,
    comment: &'a dyn Fn(&str) -> Result<()>,
    labels: &'a dyn Fn() -> Result<()>,
}

/// BUG-2403: the labels an arming key `key` is read under — every label
/// the committed store snapshot proves for the ONE requirement it names
/// ([`crate::gate::review_alias::snapshot_labels`]). A change key, or a key
/// whose identity cannot be proved (no git-canonical store, dirt, a moving
/// HEAD, ambiguity), is read under its literal label only: unproved labels
/// bridge nothing, and the literal read keeps every existing refusal.
// trace:BUG-2403 | ai:claude
pub(crate) fn arming_labels(root: &Path, key: &str) -> Vec<String> {
    match crate::gate::review_alias::snapshot_labels(root, key) {
        Ok(labels) if labels.len() > 1 => labels,
        _ => vec![key.to_string()],
    }
}

/// `ids` plus every label [`arming_labels`] proves for each, deduplicated
/// case-insensitively, so the verdict corpus a release reconciles holds
/// every label's record of each covered requirement.
// trace:BUG-2403 | ai:claude
pub(crate) fn with_proved_labels(root: &Path, ids: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        for label in std::iter::once(id.clone()).chain(arming_labels(root, &id)) {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&label)) {
                out.push(label);
            }
        }
    }
    out
}

/// The arming key's current verdict body, selected once across
/// [`arming_labels`]. Ambiguous or refused evidence refuses the release; it
/// never reads as a missing verdict or falls back to an older approval.
/// A missing arming view is returned as JSON null.
// trace:BUG-2403 | ai:claude
// trace:TASK-3889 | ai:codex
pub(crate) fn read_arming_body(root: &Path, project: &Path, key: &str) -> Result<Value> {
    use crate::gate::review_alias::{AliasSelection, Selector};
    let labels = arming_labels(root, key);
    if labels.len() > 1 {
        let ids: Vec<&str> = labels.iter().map(String::as_str).collect();
        return match Selector::new(root).select(&ids) {
            AliasSelection::Selected(s) => Ok(serde_json::from_str(&s.body)?),
            AliasSelection::Absent => {
                for id in ids {
                    let file = rv::checked_legacy_verdict_body(&rv::verdict_path(root, id))?;
                    ensure!(file.is_none(), "arming verdict {id} changed");
                }
                Ok(Value::Null)
            }
            other => bail!(
                "arming verdict {key} cannot be selected across its labels: {}",
                other.unavailable_reason().unwrap_or_default()
            ),
        };
    }
    for path in [root, project] {
        let file = rv::checked_legacy_verdict_body(&rv::verdict_path(path, key))?;
        if let Some(body) = rv::current_verdict_body(path, key, file) {
            return Ok(serde_json::from_str(&body)?);
        }
    }
    Ok(Value::Null)
}

// trace:TASK-3889 | ai:codex
fn arms(round: &Value, reference: &mh::VerdictRef) -> bool {
    let sha = round["reviewed_sha"].as_str().unwrap_or_default();
    let kind = rv::VerdictKind::parse(round["verdict"].as_str().unwrap_or_default());
    kind.requires_changes()
        && rv::same_reviewed_sha(sha, reference.reviewed_sha.as_deref().unwrap_or_default())
        && reference
            .recorded_by
            .as_deref()
            .is_none_or(|by| round["recorded_by"] == by)
}

// trace:TASK-3889 | ai:codex
pub(super) fn live_spec_approval(
    root: &Path,
    project: &Path,
    key: &str,
    head: &str,
) -> Option<(Value, rv::RecordedVerdict)> {
    let current = rv::current_verdict_at_head(root, key, head)
        .or_else(|| rv::current_verdict_at_head(project, key, head))?;
    let selected = rv::parse_recorded_verdict(&current.body)?;
    (selected.reviewed_sha.as_deref() == Some(head) && selected.kind.approves())
        .then_some((serde_json::from_str(&current.body).ok()?, selected))
}

// trace:BUG-2718 | ai:codex
fn retained_rounds(body: &Value) -> Result<&[Value]> {
    match body.get("rounds") {
        None => Ok(&[]),
        Some(rounds) => Ok(rounds
            .as_array()
            .context("retained `rounds` is not an array")?
            .as_slice()),
    }
}

#[derive(Debug)]
struct ChangeLedgerRead;
impl std::fmt::Display for ChangeLedgerRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot read change ledger")
    }
}

/// [`change_approval`]'s outcome: an approval at another head is `Stale`, so
/// a refusal can name it. trace:TASK-3889 | ai:claude
#[derive(Debug)]
pub(super) enum ChangeApproval {
    Absent,
    Stale(String),
    Live(Value, rv::RecordedVerdict),
}

/// Match a change-only ledger approval to the effective change verdict and the
/// pinned head. A verdict indexed for a sibling spec cannot answer this refusal.
// trace:BUG-2718 | ai:codex
pub(super) fn change_approval(
    root: &Path,
    change: crate::gate::ledger::ChangeKey,
    head: &str,
    allowed_specs: &[String],
) -> Result<ChangeApproval> {
    use crate::gate::ledger::{checked, store_root};
    let events = checked::read_change_events(
        &store_root(root).context(ChangeLedgerRead)?,
        change,
        &mut Default::default(),
    )
    .map_err(|why| anyhow::anyhow!(why.to_string()))
    .context(ChangeLedgerRead)?;
    let key = change.as_key();
    let events = crate::gate::ledger::project::change_verdict_events(events, &key);
    let Some(event) = crate::gate::ledger::project::newest_of(events) else {
        return Ok(ChangeApproval::Absent);
    };
    let record = event.verdict_record().expect("selected a verdict");
    if event
        .spec
        .as_ref()
        .is_some_and(|spec| !allowed_specs.iter().any(|id| id.eq_ignore_ascii_case(spec)))
        || record
            .get("verdict")
            .and_then(Value::as_str)
            .map(rv::VerdictKind::parse)
            != Some(rv::VerdictKind::Approved)
    {
        return Ok(ChangeApproval::Absent);
    }
    let reviewed = record.get("reviewed_sha").and_then(Value::as_str);
    if event.head.as_deref() != Some(head) || reviewed != Some(head) {
        let stale = reviewed.or(event.head.as_deref());
        return Ok(ChangeApproval::Stale(
            stale.unwrap_or("an unknown head").into(),
        ));
    }
    // The publication at the live head, not at this node's branch tip, is
    // the one the merge gate's candidates hold. trace:TASK-3889 | ai:claude
    let current = rv::current_verdict_at_head(root, &key, head)
        .with_context(|| format!("cannot read approval under {key}"))?;
    let body: Value = serde_json::from_str(&current.body)?;
    let selected = rv::parse_recorded_verdict(&current.body).context("invalid change approval")?;
    let local = Value::Object(record.clone());
    let origin = rv::parse_ledger_record(record).context("invalid local approval")?;
    ensure!(
        !rv::delivery_pending(&local)
            && !origin.is_closed()
            && !rv::delivery_pending(&body)
            && !selected.is_closed(),
        "approval under {key} is closed or pending"
    );
    if body != local {
        ensure!(
            crate::gate::review_publication::matches_local_recorder(
                root, change, &selected, &origin
            )? && selected.raw == origin.raw
                && selected.reviewed_sha == origin.reviewed_sha
                && selected.recorded_at.is_some()
                && selected.recorded_at == origin.recorded_at
                && selected.recorded_by == origin.recorded_by
                && selected.reviewed_branch == origin.reviewed_branch
                && selected.summary == origin.summary
                && selected.findings == origin.findings
                && body.get("finding_dispositions") == local.get("finding_dispositions")
                && crate::gate::review_approval::independent_approval_authorized(
                    root,
                    &[],
                    origin.reviewed_branch.as_deref(),
                    &origin
                ),
            "effective approval under {key} does not match its authorized local origin"
        );
    }
    Ok(ChangeApproval::Live(local, selected))
}

/// The retained round history of every label in [`arming_labels`], so each
/// arming refusal recorded under any label of the requirement stays in the
/// history the approval must be strictly newer than.
// trace:BUG-2403 | ai:claude
pub(crate) fn read_arming_history(root: &Path, key: &str) -> Result<RetainedHistory> {
    let labels = arming_labels(root, key);
    let mut history = RetainedHistory::projected(root, &labels[0])?;
    for label in &labels[1..] {
        let more = RetainedHistory::projected(root, label)?;
        history.location = format!("{}; {}", history.location, more.location);
        history.archived.extend(more.archived);
    }
    Ok(history)
}

pub(crate) fn auto_release(project: &Path, pr: u64) -> Result<Outcome> {
    let unread = std::cell::Cell::new(false);
    match crate::gate::rework_hold_release::with_live_io(
        project,
        pr,
        false,
        &unread,
        |root, hold, io| auto_release_steps(root, hold, io, false),
    )? {
        None => Ok(Outcome::NoHold),
        Some(Judged::Done(outcome)) => Ok(outcome),
        Some(Judged::Eligible(_)) => bail!("auto-release stopped before releasing"),
    }
}

/// What [`auto_release`] would decide for `pr`'s hold at its live head,
/// without releasing anything.
// trace:STORY-2768 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseCondition {
    NoHold,
    /// Every eligibility check passes and no mandate is needed.
    Met,
    /// Every other check passes; a covered spec is sensitive, so the release
    /// also needs this active mandate's cover. That cover is NOT judged
    /// here: only the release consults it.
    PendingCover(String),
    /// The release would refuse, and why.
    Unmet(String),
    /// The forge or the store could not be read.
    Unknown(String),
}

/// The read-only half of [`auto_release`]: its own first eligibility pass
/// (legacy and composed holds, absorbed reasons, covered-spec resolution,
/// always-human and sensitive classes, the reviewer's grant, an attested
/// approval at the live head, the arming refusal's order), stopped before
/// the release. It records no carry-over proof, prints no forge retries and
/// never consults the mandate through the ship cover (which writes the
/// exclusion ledger): for a sensitive spec it reads the mandate state only
/// and answers [`ReleaseCondition::PendingCover`]. A caller that acts calls
/// [`auto_release`], which decides everything again.
// trace:STORY-2768 | ai:claude
pub(crate) fn release_condition(project: &Path, pr: u64) -> ReleaseCondition {
    let unread = std::cell::Cell::new(false);
    let judged = crate::gate::rework_hold_release::with_live_io(
        project,
        pr,
        true,
        &unread,
        |root, hold, io| auto_release_steps(root, hold, io, true),
    );
    condition_of(judged, unread.get())
}

/// A judge-only run as a [`ReleaseCondition`]; `unread` says a forge or
/// store read failed, which makes an error "could not look", not a refusal.
// trace:STORY-2768 | ai:claude
fn condition_of(judged: Result<Option<Judged>>, unread: bool) -> ReleaseCondition {
    match judged {
        Ok(None) => ReleaseCondition::NoHold,
        Ok(Some(Judged::Eligible(releases))) => {
            match releases.into_iter().find_map(|release| release.mandate) {
                Some(mandate) => ReleaseCondition::PendingCover(mandate),
                None => ReleaseCondition::Met,
            }
        }
        Ok(Some(Judged::Done(_))) => {
            ReleaseCondition::Unknown("the read-only check ran a release step".into())
        }
        Err(error) if unread || error.is::<ChangeLedgerRead>() => {
            ReleaseCondition::Unknown(format!("{error:#}"))
        }
        Err(error) => ReleaseCondition::Unmet(format!("{error:#}")),
    }
}

/// The mandate a read-only check names for a sensitive release: the active
/// one, when it covers held ships and lifts the supervised classes. Reads
/// the mandate records and nothing else.
// trace:STORY-2768 | ai:claude
fn mandate_named_read_only() -> Result<String> {
    use crate::gate::mandate::{MandateState, Scope};
    match crate::gate::mandate::current_state() {
        MandateState::Active(m) if m.covers(Scope::ShipHeld) && m.include_supervised => Ok(m.id),
        MandateState::Active(m) => bail!(
            "mandate {} does not cover held ships of supervised specs",
            m.id
        ),
        _ => bail!("no mandate is active"),
    }
}

/// Run `f` with the production I/O for `pr`'s hold; `Ok(None)` when no hold
/// is recorded. `read_only` swaps every input that would leave state behind
/// for one that only reads. `unread` is set when a forge or store read
/// failed, so the caller can tell "could not look" from a refusal.
// trace:STORY-2768 | ai:claude
fn with_live_io<T>(
    project: &Path,
    pr: u64,
    read_only: bool,
    unread: &std::cell::Cell<bool>,
    f: impl FnOnce(&Path, &mh::MergeHoldRecord, AutoReleaseIo<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let root = crate::main_worktree_root_from(project);
    let Some(hold) = mh::read_hold_record(&root, pr) else {
        return Ok(None);
    };
    let noted = |error: anyhow::Error| {
        unread.set(true);
        error
    };
    let kind = crate::forge::resolve_open_change_forge_kind(&root);
    let pin = mh::resolve_pinned_repo(&root, kind)
        .map_err(anyhow::Error::msg)
        .and_then(|pin| pin.context("no forge repository for auto-release"))
        .map_err(noted)?;
    let live_head = || {
        mh::fetch_pinned_change(&root, kind, pr)
            .map_err(anyhow::Error::msg)
            .map_err(noted)
    };
    let known_ids: Vec<String> = hold
        .spec
        .iter()
        .filter(|spec| crate::gate::ledger::ChangeKey::parse(spec).is_none())
        .cloned()
        .collect();
    let change = crate::gate::ledger::ChangeKey::parse(&format!("{}-{pr}", kind.change_noun()))
        .context("unsupported change forge")?;
    f(
        &root,
        &hold,
        AutoReleaseIo {
            change_key: Some((change, project)),
            live_head: &live_head,
            read_hold: &|| mh::read_hold_record(&root, pr),
            covered_specs: &|| {
                let forge = crate::forge::forge_for_kind(&root, kind);
                // A status read prints no retry notices.
                let (headlines, metadata) = if read_only {
                    let mut quiet = crate::network_retry::NoopSink;
                    (
                        forge.change_commit_headlines(pr, &mut quiet),
                        forge.change_metadata(pr, &mut quiet),
                    )
                } else {
                    let mut loud = crate::network_retry::StderrSink;
                    (
                        forge.change_commit_headlines(pr, &mut loud),
                        forge.change_metadata(pr, &mut loud),
                    )
                };
                let headlines = headlines.map_err(noted)?;
                let title = metadata.map_err(noted)?.title;
                // BUG-2403: each covered spec's proved labels join the corpus.
                // trace:BUG-2403 | ai:claude
                let ids = with_proved_labels(&root, covered_spec_ids(&headlines, &title, &hold));
                let store = crate::pr_lookup::load_review_story_inventory(&root)
                    .context("covered spec store is unreadable; human clear required")
                    .map_err(noted)?;
                Ok((ids, store))
            },
            // M1 slice 2: the arming verdict and its round history are read
            // through the gate-ledger projection (legacy files read through
            // it), from the shared store root, never from a verdict file.
            // trace:TASK-1801 trace:BUG-2186 | ai:claude
            // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
            // BUG-2403: a spec key is read across every label the store
            // snapshot proves for it, on each pass (so a refusal or remap
            // between passes changes the answer and refuses the release).
            // trace:BUG-2403 | ai:claude
            read_body: &|key| read_arming_body(&root, project, key),
            read_history: &|key| read_arming_history(&root, key),
            read_corpus: &|ids| {
                mh::corpus_gate_bodies(&[project, &root], change, ids).map_err(anyhow::Error::msg)
            },
            grant_check: &|id, subject| sa::grant_check_for(&root, id, subject),
            // trace:STORY-1697 | ai:claude
            approval_authority: &|head, selected| {
                let (candidates, policy) = crate::gate::approval::merge_approval_inputs(
                    &[project, root.as_path()],
                    &root,
                    change,
                    &known_ids,
                    None,
                    Some(head),
                );
                selected_approval_attested(&candidates, selected, &policy, head, pr)
            },
            coverage: &|head| {
                let (candidates, policy) = crate::gate::approval::merge_approval_inputs(
                    &[project, root.as_path()],
                    &root,
                    change,
                    &known_ids,
                    None,
                    Some(head),
                );
                if approval_attested(&candidates, &policy, head, pr).is_ok() {
                    return Ok(None);
                }
                mh::live_carried_approval(
                    &[project, root.as_path()],
                    &root,
                    change,
                    head,
                    None,
                    &known_ids,
                    !read_only,
                )
                .map(Some)
                .map_err(anyhow::Error::msg)
            },
            mandate: &|| {
                if read_only {
                    return mandate_named_read_only();
                }
                // TASK-2323: the BUG-2214 evidence fetch needs the head
                // BRANCH; with `None` here the rework-release path never
                // fetched, and a forge-moved head failed the exclusion diff.
                // trace:BUG-2214 | ai:claude
                let head_branch = crate::forge::forge_for_kind(&root, kind)
                    .change_metadata(pr, &mut crate::network_retry::NoopSink)
                    .ok()
                    .map(|m| m.head_ref.trim().to_string())
                    .filter(|r: &String| !r.is_empty());
                crate::gate::mandate_ship::mandate_ship_cover(
                    project,
                    &root,
                    &root,
                    pr,
                    &known_ids,
                    head_branch.as_deref(),
                    || open_change_head(live_head().ok().flatten()).ok(),
                    false,
                    crate::gate::mandate::rework_release_decision,
                    // It ignores the carry-over. trace:TASK-1968 | ai:claude
                    false,
                    None,
                )
                .map(|cover| cover.id)
                .map_err(|refusal| anyhow::anyhow!("{}", refusal.message(pr)))
            },
            // Verdicts are read under the calling worktree first, then the
            // main root — the same roots the verdict file lookup uses.
            // trace:BUG-2216 | ai:claude
            refusal_release: &|record, head| {
                crate::pr_cmd::ship_refusal_release(
                    &[project, root.as_path()],
                    record,
                    Some(head),
                    !read_only,
                )
            },
            comment: &|body| {
                let (cli, args) = match kind {
                    crate::forge::ForgeKind::GitHub => ("gh", vec!["pr", "comment"]),
                    crate::forge::ForgeKind::GitLab => ("glab", vec!["mr", "note"]),
                    _ => bail!("no forge audit comment support"),
                };
                let output = std::process::Command::new(cli)
                    .current_dir(&root)
                    .args(args)
                    .arg(pr.to_string())
                    .arg("-R")
                    .arg(pin.repo_arg())
                    .arg(if kind == crate::forge::ForgeKind::GitHub {
                        "--body"
                    } else {
                        "--message"
                    })
                    .arg(body)
                    .output()?;
                ensure!(
                    output.status.success(),
                    "audit comment failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(())
            },
            labels: &|| {
                mh::sync_label(&root, pr, false).map_err(|e| auto_release_label_failure(pr, &e))
            },
        },
    )
    .map(Some)
}

/// The auto-release label step failed. The marker is still armed (labels run
/// before the marker is removed), so the retry is the auto-release itself,
/// not `aida merge-hold clear`.
// trace:TASK-1951 | ai:claude
fn auto_release_label_failure(pr: u64, err: &mh::LabelSyncError) -> anyhow::Error {
    anyhow::anyhow!(
        "release labels failed: {err}; the hold stays armed — re-run `aida merge-hold auto-release {pr}` when the forge is reachable"
    )
}

/// BUG-2123: the specs an auto-release must resolve and judge: every commit
/// headline's and the PR title's trailing ids, the hold's own spec, and the
/// spec of every hold it absorbed. A spec named in only one of those places
/// is still covered.
// trace:TASK-1951 trace:BUG-2123 | ai:claude
fn covered_spec_ids(headlines: &[String], title: &str, hold: &mh::MergeHoldRecord) -> Vec<String> {
    let mut ids: Vec<String> = headlines
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(title))
        .flat_map(crate::pr_ship::extract_trailing_spec_ids_from_subject)
        .collect();
    ids.extend(
        hold.spec
            .iter()
            .chain(hold.absorbed.iter().filter_map(|a| a.spec.as_ref()))
            .filter(|spec| crate::gate::ledger::ChangeKey::parse(spec).is_none())
            .cloned(),
    );
    ids.sort();
    ids.dedup();
    ids
}

/// BUG-2123: every refusal the hold stands on: its own verdict, then each
/// absorbed Rework hold's. Auto-release must find each one answered. An
/// absorbed Rework hold with no verdict reference cannot be answered, so it
/// needs a human clear.
// trace:TASK-1951 trace:BUG-2123 | ai:claude
fn arming_refs(hold: &mh::MergeHoldRecord) -> Result<Vec<mh::VerdictRef>> {
    let mut refs = vec![hold
        .verdict_ref
        .clone()
        .context("hold has no arming verdict reference")?];
    for absorbed in hold
        .absorbed
        .iter()
        .filter(|a| a.reason_kind == mh::HoldReasonKind::Rework)
    {
        let r = absorbed.verdict_ref.clone().with_context(|| {
            format!(
                "an absorbed rework hold ({}) has no verdict reference; human clear required",
                absorbed.detail
            )
        })?;
        if !refs.iter().any(|known| known.key == r.key) {
            refs.push(r);
        }
    }
    Ok(refs)
}

// Keep forge-response validation inside the shared production/test path too.
// trace:STORY-1687 | ai:codex
fn open_change_head(change: Option<mh::PinnedChange>) -> Result<String> {
    let change = change.context("no forge change for auto-release")?;
    ensure!(change.state == mh::ChangeState::Open, "change is not open");
    change.head_sha.context("current head could not be read")
}

fn auto_release_with(
    root: &Path,
    hold: &mh::MergeHoldRecord,
    io: AutoReleaseIo<'_>,
) -> Result<Outcome> {
    match auto_release_steps(root, hold, io, false)? {
        Judged::Done(outcome) => Ok(outcome),
        Judged::Eligible(_) => bail!("auto-release stopped before releasing"),
    }
}

/// How far [`auto_release_steps`] went.
// trace:STORY-2768 | ai:claude
enum Judged {
    /// `judge_only`: every arming refusal is answered; nothing was released.
    Eligible(Vec<Release>),
    Done(Outcome),
}

/// The auto-release: the first eligibility pass, then (unless `judge_only`)
/// the release with its two re-validation passes.
fn auto_release_steps(
    root: &Path,
    hold: &mh::MergeHoldRecord,
    io: AutoReleaseIo<'_>,
    judge_only: bool,
) -> Result<Judged> {
    let head = open_change_head((io.live_head)()?)?;
    let refs = arming_refs(hold)?;
    let check = |hold: &mh::MergeHoldRecord,
                 body: &Value,
                 selected: Option<&rv::RecordedVerdict>,
                 history: &RetainedHistory,
                 ids: &[String],
                 store: &aida_core::RequirementsStore|
     -> Result<Release> {
        // Display/origin IDs can collide across distinct canonical requirements.
        // Refuse ambiguity at eligibility and at both release-time rechecks.
        // trace:STORY-1687 | ai:codex
        // Resolve exactly as `aida show` does — canonical, agreed and
        // node-local friendly label (`STORY-HOME-332`) — keeping the
        // exactly-one strictness. The caller (merge-hold / review-record CLI)
        // installs the node-alias map first. trace:BUG-2422 | ai:claude
        let specs: Vec<_> = ids
            .iter()
            .map(|id| {
                let found = match store.resolve_unambiguous_index(id) {
                    Ok(Some(i)) => Ok(&store.requirements[i]),
                    Ok(None) => Err(0),
                    Err(ambiguous) => Err(ambiguous.candidates.len()),
                };
                match found {
                    Ok(req) => Ok(Some(req)),
                    Err(count) => bail!(
                        "covered spec is missing or ambiguous: {id} resolves to {count} requirements; exactly one required; human clear required"
                    ),
                }
            })
            .collect::<Result<_>>()?;
        let att = body
            .get("release_grant")
            .context("approval lacks record-time grant provenance")?;
        let id = att
            .get("id")
            .and_then(Value::as_str)
            .context("approval lacks reviewer grant id")?;
        let subject = att
            .get("subject")
            .and_then(Value::as_str)
            .context("approval lacks reviewer subject")?;
        // The approval's own authority is judged before `eligible` can
        // consult the mandate: the mandate lookup reads the mandate records
        // and writes the exclusion ledger, so nothing an unattested approval
        // triggers reaches it. trace:STORY-1697 | ai:claude
        let coverage = (io.coverage)(&head)?;
        (io.approval_authority)(
            coverage
                .as_ref()
                .map_or(head.as_str(), |p| p.approved_sha.as_str()),
            selected,
        )?;
        eligible_with_coverage(
            hold,
            body,
            history,
            &head,
            &specs,
            &(io.grant_check)(id, subject),
            io.mandate,
            // trace:BUG-2216 | ai:claude
            &(io.refusal_release)(hold, &head),
            coverage,
        )
    };
    // BUG-2123: every arming refusal must be answered at this head. Each is
    // judged against the hold as if it alone armed it, so its Release names
    // its own verdict. trace:TASK-1951 trace:BUG-2123 | ai:claude
    let check_all = |ids: &[String],
                     store: &aida_core::RequirementsStore|
     -> Result<Vec<Release>> {
        refs.iter()
            .map(|r| {
                let mut armed = hold.clone();
                armed.verdict_ref = Some(r.clone());
                // trace:BUG-2718 | ai:codex
                let judged = (|| -> Result<Release> {
                    let body = (io.read_body)(&r.key)?;
                    let history = (io.read_history)(&r.key)?;
                    let published = body
                        .pointer("/recorder_attestation/receipt_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with("publication:"));
                    ensure!(
                        !body.is_null() || history.archived.iter().any(|round| arms(round, r)),
                        "arming verdict {} is missing",
                        r.key
                    );
                    let pr_key = crate::gate::ledger::ChangeKey::parse(&r.key).is_some();
                    let mut stale: Option<String> = None;
                    let mut live: Vec<(String, Value, Option<rv::RecordedVerdict>)> = Vec::new();
                    // The live-head lookup is unconditional: nothing read from a
                    // local ref or the hold's own body may skip it; eligibility
                    // still requires the arming refusal. A pending delivery barrier
                    // keeps the hold (fail closed). trace:TASK-3889 | ai:claude
                    let barrier = rv::delivery_pending(&body);
                    if let Some((change, _)) = io.change_key.filter(|_| !barrier) {
                        // A signed projection may represent the very same spec-bound act.
                        // In the cross-key case only a change-only event may answer.
                        let allowed_specs = match (published, pr_key) {
                            (false, _) => Vec::new(),
                            (true, true) => ids.to_vec(),
                            (true, false) => arming_labels(root, &r.key),
                        };
                        let found = change_approval(root, change, &head, &allowed_specs)?;
                        if let ChangeApproval::Stale(sha) = &found {
                            let sha: String = sha.chars().take(12).collect();
                            stale = Some(format!(
                                "refusal under {}; the approval under {} is at stale head {sha}",
                                r.key,
                                change.as_key()
                            ));
                        }
                        if let ChangeApproval::Live(approval, selected) = found {
                            if published && body["reviewed_sha"].as_str() == Some(head.as_str()) {
                                ensure!(
                                    rv::parse_recorded_verdict(&body.to_string()).as_ref()
                                        == Some(&selected),
                                    "conflicting published review under {}",
                                    r.key
                                );
                            }
                            live.push((change.as_key(), approval, Some(selected)));
                        }
                    }
                    // A PR-key refusal: each covered spec key's approval at the live
                    // head answers it before the wrong-head fallback. trace:TASK-3889 | ai:claude
                    if pr_key && !barrier {
                        live.extend(ids.iter().filter_map(|id| {
                            let project = io.change_key.map_or(root, |(_, project)| project);
                            let (body, selected) = live_spec_approval(root, project, id, &head)?;
                            Some((id.clone(), body, Some(selected)))
                        }));
                    }
                    let mut answered = history.clone();
                    answered.archived.extend_from_slice(retained_rounds(&body)?);
                    let current_round = (!body.is_null()).then(|| body.clone());
                    answered.archived.extend(current_round);
                    let mut miss: Option<anyhow::Error> = None;
                    for (key, approval, selected) in live {
                        match check(&armed, &approval, selected.as_ref(), &answered, ids, store) {
                            Ok(mut release) => {
                                release.verdict.key = key;
                                return Ok(release);
                            }
                            Err(e) => {
                                // Keep the refusal visible in Display. trace:TASK-3889 | ai:codex
                                miss.get_or_insert(e);
                            }
                        }
                    }
                    match (
                        check(&armed, &body, None, &history, ids, store),
                        miss,
                        stale,
                    ) {
                        (Ok(release), _, _) => Ok(release),
                        (Err(_), Some(e), _) => Err(e),
                        (Err(e), None, Some(why)) => Err(e.context(why)),
                        (Err(e), None, None) => Err(e),
                    }
                })();
                match judged {
                    Ok(release) => Ok(release),
                    Err(e) if refs.len() > 1 => Err(e.context(format!(
                        "the refusal on {} at {} is not answered",
                        r.key,
                        r.reviewed_sha
                            .as_deref()
                            .map_or("an unknown head", |s| &s[..s.len().min(8)])
                    ))),
                    Err(e) => Err(e),
                }
            })
            .collect()
    };
    let (ids, store) = (io.covered_specs)()?;
    let releases = check_all(&ids, &store)?;
    // trace:STORY-2768 | ai:claude
    if judge_only {
        return Ok(Judged::Eligible(releases));
    }
    let release = releases[0].clone();
    let also: Vec<mh::VerdictRef> = releases[1..].iter().map(|r| r.verdict.clone()).collect();
    let released = release_with(
        root,
        hold,
        &release,
        &also,
        || {
            let current_head = open_change_head((io.live_head)()?)?;
            ensure!(
                (io.read_hold)().as_ref() == Some(hold),
                "hold changed before release"
            );
            // Metadata and execution mode can tighten after initial eligibility.
            // Re-resolve every covered spec on both release-time validation passes.
            // trace:STORY-1687 | ai:codex
            let (ids, store) = (io.covered_specs)()?;
            ensure!(
                check_all(&ids, &store)? == releases,
                "approval changed before release (or its covering mandate did)"
            );
            let bodies = (io.read_corpus)(&ids)?;
            ensure!(
                matches!(
                    mh::corpus_merge_gate_carrying(hold.pr, &bodies, Some(&head), &|refusal| {
                        let crate::gate::ship::ApprovalHeadRefusal::Moved {
                            reviewed_sha,
                            head_sha,
                        } = refusal
                        else {
                            return None;
                        };
                        releases
                            .iter()
                            .filter_map(|r| r.coverage.as_ref())
                            .find(|p| &p.approved_sha == reviewed_sha && &p.new_head == head_sha)
                            .cloned()
                            .map(Ok)
                    }),
                    mh::CorpusMergeGate::Clear
                ),
                "verdict corpus still refuses this head"
            );
            Ok(current_head)
        },
        io.comment,
        io.labels,
    );
    // A release a mandate covered is a mandate-driven action: ledger it,
    // released or refused. trace:TASK-1915 | ai:claude
    if let Some(id) = &release.mandate {
        let (outcome, why) = match &released {
            Ok(()) => (
                crate::gate::dispatch_types::Outcome::Done,
                format!(
                    "rework hold released on the approval {}",
                    release.verdict.path()
                ),
            ),
            Err(e) => (
                crate::gate::dispatch_types::Outcome::Refused,
                format!("rework hold release failed: {e:#}"),
            ),
        };
        crate::gate::dispatch_deps::emit_action(
            root,
            id,
            "session",
            &crate::gate::dispatch_types::ActionRow::new(
                &format!("pr:{}", hold.pr),
                &format!("PR #{}", hold.pr),
                "release-rework-hold",
                outcome,
                Some(why),
            ),
        );
    }
    released?;
    Ok(Judged::Done(Outcome::Released {
        mandate: release.mandate,
    }))
}

/// A release-condition check that never answers, for fixtures whose arming
/// evidence is retained rounds — the fallback must stay unconsulted there.
// trace:BUG-2216 | ai:claude
#[cfg(test)]
pub(crate) fn held_check() -> mh::RefusalRelease {
    mh::RefusalRelease::Held("no release-condition check in this fixture".into())
}

#[cfg(test)]
#[path = "tests/story_1687_rework_release_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/story_2768_release_condition_tests.rs"]
mod story_2768_release_condition_tests;

#[cfg(test)]
#[path = "tests/story_1697_attested_release_tests.rs"]
mod story_1697_tests;

#[cfg(test)]
#[path = "tests/bug_2186_archived_history_release_tests.rs"]
mod bug_2186_tests;

#[cfg(test)]
#[path = "tests/bug_2123_composed_rework_release_tests.rs"]
mod bug_2123_tests;

#[cfg(test)]
#[path = "tests/bug_2403_alias_release_tests.rs"]
mod bug_2403_alias_release_tests;
