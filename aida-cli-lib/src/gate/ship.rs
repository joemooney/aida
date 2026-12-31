//! Ship, hold-release, drive-ownership, and approval gate decisions for `aida pr ship`.
// trace:STORY-1889 | ai:claude
// mandate-gate

/// Why `aida ship` stops in a seat clone it cannot prove it is contained in,
/// and how the host publishes the seat's commit instead. `host_refusal` is
/// host git's own refusal for `clone`.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn seat_clone_refusal(clone: &std::path::Path, host_refusal: &str) -> String {
    format!(
        "{host_refusal} — this is not uncommitted work. Commit inside the seat, then publish \
         from the main checkout with `aida ship --from-seat {}`",
        clone.display()
    )
}

// trace:TASK-1602 | ai:codex
#[derive(Debug, Clone)]
pub(crate) struct ShipDriveBlock {
    pub(crate) reason: ShipMergeBlockReason,
    pub(crate) detail: String,
    pub(crate) timed_out: bool,
}

/// The existing PR-keyed guard, with evidence tied to the owning member.
/// Never attribute the current sibling's session/log to a different PR.
// trace:TASK-1253, TASK-1292, TASK-1602 | ai:codex
pub(crate) fn probe_ship_drive_guard(
    root: &std::path::Path,
    pr: u64,
    cwd_scope: Option<&str>,
    drive_seat: bool,
    allow: bool,
) -> Option<ShipDriveBlock> {
    let lock = match crate::drain_lock::probe_lock(root) {
        crate::drain_lock::LockStatus::Running(lock) => Some(lock),
        _ => None,
    };
    let state = lock
        .as_ref()
        .and_then(|_| crate::drain_state::DrainState::read(root));
    let members = state
        .as_ref()
        .map(|s| {
            s.members
                .iter()
                .filter(|m| m.is_running())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let hold = crate::gate::merge_hold_core::read_hold(root, pr);
    let owners = members
        .iter()
        .filter(|m| {
            m.pr.map(u64::from) == Some(pr)
                || hold.as_ref().is_some_and(|reason| reason.contains(&m.spec))
        })
        .copied()
        .collect::<Vec<_>>();
    let caller =
        drive_seat || cwd_scope.is_some_and(|scope| members.iter().any(|m| m.spec == scope));
    let reason = ship_merge_block_reason(caller, !owners.is_empty(), allow)?;
    let mut detail = String::from("drive seat cannot wait for its own pipeline");
    if let (Some(lock), Some(state)) = (lock, state.as_ref()) {
        detail = format!(
            "live drive PID {} (wave {}); {}",
            lock.pid,
            if lock.wave_id.is_empty() {
                "unknown"
            } else {
                &lock.wave_id
            },
            lock.command
        );
        for member in owners {
            let current = state.current.as_deref() == Some(member.spec.as_str());
            let phase = crate::drain_state::drain_phase_display(&member.state);
            detail.push_str(&format!("; {} phase {phase}", member.spec));
            if current {
                // `current` is rewritten at phase entry independently of
                // `run_uuid`; overlap can leave a sibling's token here.
                // The snapshot cannot corroborate a spec/run association.
                // trace:TASK-1602 | ai:codex
                detail.push_str("; run unavailable (shared run identity is uncorroborated)");
                let activity = state.current_session_id.as_deref().and_then(|session| {
                    let vendor = state
                        .current_vendor
                        .as_deref()
                        .and_then(crate::session::HeadlessVendor::parse)
                        .unwrap_or_else(|| crate::session::resolve_headless_vendor(root));
                    crate::vendor_activity::snapshot(
                        vendor,
                        &crate::vendor_activity::VendorActivityContext::new(root, session),
                    )
                    .last_activity
                });
                if let Some(age) = activity.and_then(|at| at.elapsed().ok()) {
                    detail.push_str(&format!(
                        "; headless activity last written {}s ago",
                        age.as_secs()
                    ));
                } else {
                    detail.push_str("; headless activity unavailable (PID liveness does not establish progress)");
                }
            } else {
                detail.push_str("; member session/activity unavailable (current session belongs to another member)");
            }
        }
    }
    Some(ShipDriveBlock {
        reason,
        detail,
        timed_out: false,
    })
}

/// A bounded ownership wait. Every iteration observes fresh state and reports
/// progress; release continues into the ordinary ship gates. Seats fail closed
/// immediately, including with --wait. The override is handled by the probe.
// trace:TASK-1602 | ai:codex
pub(crate) fn wait_for_drive_release(
    budget: Option<std::time::Duration>,
    interval: std::time::Duration,
    mut probe: impl FnMut() -> Option<ShipDriveBlock>,
    mut progress: impl FnMut(&ShipDriveBlock, f64),
) -> Result<(), ShipDriveBlock> {
    let started = std::time::Instant::now();
    loop {
        let Some(mut block) = probe() else {
            return Ok(());
        };
        if block.reason == ShipMergeBlockReason::DriveSeat {
            return Err(block);
        }
        let Some(budget) = budget else {
            return Err(block);
        };
        let remaining = budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            block.timed_out = true;
            return Err(block);
        }
        progress(&block, remaining.as_secs_f64());
        std::thread::sleep(
            interval
                .min(remaining)
                .min(std::time::Duration::from_secs(60)),
        );
    }
}

// trace:TASK-1606 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum ShipRefusal {
    CiRed = 20,
    CiTimeout = 21,
    NotMergeable = 22,
    Review = 23,
    StaleDefinition = 24,
    MergeHold = 25,
    /// STORY-1690: the head is behind its base (or that could not be
    /// computed) and no CI definition changed.
    // trace:STORY-1690 | ai:claude
    BehindBase = 26,
}

#[derive(Debug)]
pub(crate) struct ShipFailure {
    pub reason: ShipRefusal,
    pub message: String,
}

impl std::fmt::Display for ShipFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(formatter)
    }
}
impl std::error::Error for ShipFailure {}

impl ShipRefusal {
    pub(crate) fn error(self, message: impl std::fmt::Display) -> anyhow::Error {
        ShipFailure {
            reason: self,
            message: message.to_string(),
        }
        .into()
    }
}

/// STORY-1663: rebase merges must always be pinned to a non-empty head SHA
/// (`--match-head-commit <SHA>`) so a concurrent push never rebases unreviewed
/// commits onto the base branch.
// trace:STORY-1663 | ai:antigravity
pub(crate) fn require_rebase_head_pin(
    pr_number: u64,
    method: crate::forge::MergeMethod,
    match_head: Option<&str>,
) -> Result<(), String> {
    if method != crate::forge::MergeMethod::Rebase {
        return Ok(());
    }
    match match_head.map(str::trim).filter(|sha| !sha.is_empty()) {
        Some(_) => Ok(()),
        None => Err(format!(
            "PR-{pr_number}: refusing to rebase-merge without a pinned head commit (`--match-head-commit`); \
             the PR head SHA could not be resolved."
        )),
    }
}

/// STORY-1663: refuse when the PR head moved between preflight/CI and the
/// under-lease merge step (a new commit was pushed after CI or preflight).
// trace:STORY-1663 | ai:antigravity
pub(crate) fn stale_head_after_ci_refusal(
    pr_number: u64,
    pre_ci_head: Option<&str>,
    merge_head: Option<&str>,
) -> Option<String> {
    // TASK-1623: an unreadable head at either point cannot prove CI and
    // review covered the head being merged, so it refuses (fail closed)
    // instead of skipping the check. trace:TASK-1951 trace:TASK-1623 | ai:claude
    fn read(head: Option<&str>) -> Option<&str> {
        head.map(str::trim).filter(|s| !s.is_empty())
    }
    let (Some(pre), Some(post)) = (read(pre_ci_head), read(merge_head)) else {
        let at = if read(pre_ci_head).is_none() {
            "preflight"
        } else {
            "merge"
        };
        return Some(format!(
            "PR-{pr_number}'s head could not be read at {at}, so the merge cannot be \
             pinned to the head CI and review covered — refusing. Re-run \
             `aida pr ship {pr_number}` once the forge answers."
        ));
    };
    if pre.eq_ignore_ascii_case(post) {
        None
    } else {
        Some(format!(
            "PR-{pr_number}'s head moved from `{pre}` to `{post}` after preflight/CI — \
             refusing stale head. Re-run `aida pr ship {pr_number}` after CI and review \
             cover `{post}`."
        ))
    }
}

/// Why `aida pr ship` must leave a PR open for the drive's independent reviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShipMergeBlockReason {
    DriveSeat,
    DriveOwnedPr,
}

/// TASK-1292: whether a reviewer phase is currently live against a given PR
/// number — the pure decision behind `aida pr ship`'s drive-ownership check.
///
/// The 2026-09-18 near-miss: a reviewer phase running under BUG-1236 was
/// live on PR #1948, but the drive's "current spec" bookkeeping pointed at
/// STORY-1221 (shelved). A check that asks "does the drive's current spec
/// own this PR" misses that case entirely; the only question that can't miss
/// it is "is ANY live member — whichever spec it belongs to — phase-bound to
/// THIS PR". That's what this function answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewerLiveness {
    /// A live (`in-phase-*`) member is phase-bound to exactly this PR.
    OnThisPr,
    /// At least one member is live and phase-bound to a PR — just not this
    /// one. Not grounds to block a ship of an unrelated PR.
    Elsewhere,
    /// No live member is phase-bound to any PR (including: no drive at all).
    None,
}

/// `members` is `(is_running, pr)` per drive member. The caller derives
/// liveness through `DrainMember::is_running`, so this guard cannot drift from
/// the state producer's format. `pr` is the member's currently-bound PR
/// (STORY-1033/TASK-1292 binds it live, at phase-entry, not only at the
/// member's terminal outcome).
// trace:TASK-1292 | ai:claude
// trace:BUG-1429 | ai:codex
pub fn reviewer_liveness_for_pr(
    members: impl IntoIterator<Item = (bool, Option<u32>)>,
    pr: u32,
) -> ReviewerLiveness {
    let mut saw_other_live_pr = false;
    for (is_running, member_pr) in members {
        if !is_running {
            continue;
        }
        match member_pr {
            Some(bound) if bound == pr => return ReviewerLiveness::OnThisPr,
            Some(_) => saw_other_live_pr = true,
            None => {}
        }
    }
    if saw_other_live_pr {
        ReviewerLiveness::Elsewhere
    } else {
        ReviewerLiveness::None
    }
}

/// BUG-1566: `aida pr ship` releasing a supervised merge-hold is the SAME
/// integrity floor as `aida merge-hold clear` — a human at an interactive
/// terminal. Without that authority the ship refuses before touching the hold,
/// and points at the human release path. There is no carve-out: dispatch,
/// advisor, reviewer and headless seats all hit this, so the two release
/// paths can never disagree on who may clear a hold. `Some(msg)` = refuse.
// trace:BUG-1566 | ai:claude
pub fn ship_hold_release_refusal(
    hold_present: bool,
    integrity_floor_authority: bool,
    pr: u64,
) -> Option<String> {
    if !hold_present || integrity_floor_authority {
        return None;
    }
    Some(format!(
        "PR-{pr} is under a supervised merge-hold; `aida pr ship` will not release it without \
         a human at an interactive terminal (the same integrity floor as `aida merge-hold clear`). \
         A human must run `aida merge-hold clear {pr}`, then re-run `aida pr ship {pr}`."
    ))
}

/// BUG-1499: the release-step decision. A hold that exists ONLY as the forge
/// label is refused for every caller, a human included: `pr ship` would drop
/// the label with no clearance record, so it is sent to
/// `aida merge-hold clear <PR>` (human floor + recorded clearance). A marker
/// hold falls through to the BUG-1566 floor. `Some(msg)` = refuse.
// trace:BUG-1499 | ai:claude
pub fn ship_hold_release_refusal_for(
    marker_present: bool,
    label_only: bool,
    integrity_floor_authority: bool,
    pr: u64,
) -> Option<String> {
    if !marker_present && label_only {
        return Some(format!(
            "PR-{pr} is held by the `aida:merge-hold` label alone (no marker, no recorded reason); \
             `aida pr ship` will not release it. A human clears it with `aida merge-hold clear {pr}` \
             (which records the clearance), then re-runs `aida pr ship {pr}`."
        ));
    }
    ship_hold_release_refusal(marker_present, integrity_floor_authority, pr)
}

/// BUG-1532: ANY merge-hold marker binds `aida pr ship` — whether or not a
/// drive is live and whatever its reason text says (the old guard honoured a
/// marker only when its prose named a running drive member's spec, so with
/// the lane stopped no hold bound the client side at all).
///
/// The question is "is this command the decision the hold is waiting for?":
///   - no human at a terminal → never (BUG-1566 floor): refuse, before CI
///     is watched, the red gate discounted, or the hold touched;
///   - a human, on a SUPERVISION or DECISION hold → yes: the explicit merge
///     is that decision, so the BUG-1167 release proceeds;
///   - a human, on a REFUSAL hold (typed rework, or an untyped legacy marker
///     — unknown is not permission) → only when a FRESH APPROVED verdict is
///     recorded at the PR's current head (criterion 4, decided by
///     `release_of`, i.e. [`crate::merge_hold::refusal_release`]). A person
///     running a merge is not the reviewer's answer; a new verdict at the
///     head is. Otherwise refuse, naming the verdict on record and its sha —
///     or its missing sha (criterion 11);
///   - a human, on a RECUSAL hold or a malformed marker → no: those are
///     released by an independent reader / a deliberate
///     `aida merge-hold clear <PR>` (recorded).
///
/// `release_of` is called only for a refusal hold with a human present, so
/// the forge head read it needs is never made otherwise.
/// `AIDA_PR_SHIP_ALLOW_IN_DRIVE` does not reach this gate. `None` = proceed.
// trace:BUG-1532 | ai:claude
pub(crate) fn ship_hold_gate(
    hold: Option<&crate::gate::merge_hold_core::MergeHoldRecord>,
    integrity_floor_authority: bool,
    pr: u64,
    release_of: impl FnOnce(
        &crate::gate::merge_hold_core::MergeHoldRecord,
    ) -> crate::gate::merge_hold_core::RefusalRelease,
) -> Option<String> {
    use crate::gate::merge_hold_core::{HoldReasonKind, RefusalRelease};
    let hold = hold?;
    if !integrity_floor_authority {
        return ship_hold_release_refusal(true, false, pr);
    }
    let releasable = !hold.legacy
        && matches!(
            hold.reason_kind,
            HoldReasonKind::Supervision | HoldReasonKind::Decision
        );
    if releasable {
        return None;
    }
    let kind = if hold.legacy {
        "an untyped legacy hold (read as a refusal)".to_string()
    } else {
        format!("a {} hold", hold.reason_kind.as_str())
    };
    if hold.is_refusal() {
        return match release_of(hold) {
            RefusalRelease::Released(_) => None,
            RefusalRelease::Held(why) => Some(format!(
                "PR-{pr} is under {kind}. A reviewer refusal is released only by a fresh APPROVED \
                 verdict recorded at the PR's current head, and {why}. (Marker summary from \
                 placement, not current: {}.) Once that verdict is recorded, re-run \
                 `aida pr ship {pr}`. A human may instead override deliberately with \
                 `aida merge-hold clear {pr}` (recorded).",
                hold.detail.trim()
            )),
        };
    }
    Some(format!(
        "PR-{pr} is under {kind}: {}. `aida pr ship` releases only a supervision or decision \
         hold, or a refusal answered by a fresh approving verdict at the current head — merging \
         is not the decision this one waits for. Once its release condition is met, a human \
         clears it with `aida merge-hold clear {pr}` (recorded), then re-runs `aida pr ship {pr}`.",
        hold.detail.trim()
    ))
}

/// BUG-1532: the merge pin when a refusal hold is released by a fresh
/// verdict. The verdict covers exactly `head_sha`, so the merge is pinned
/// there (overriding the TASK-1448 pin, which is None when the verdict's key
/// is not among its candidates); with no readable head the release is
/// refused. Not verdict-released → the TASK-1448 pin stands unchanged.
// trace:BUG-1532 | ai:claude
pub(crate) fn refusal_release_pin(
    released_by_verdict: bool,
    match_head: Option<String>,
    head_sha: Option<&str>,
    pr: u64,
) -> Result<Option<String>, String> {
    if !released_by_verdict {
        return Ok(match_head);
    }
    match head_sha.map(str::trim).filter(|h| !h.is_empty()) {
        Some(head) => Ok(Some(head.to_string())),
        None => Err(format!(
            "PR-{pr}: the reviewer-refusal hold's release rests on a verdict at the PR head, but \
             the head could not be read to pin the merge to it; the hold stays. Re-run \
             `aida pr ship {pr}`."
        )),
    }
}

/// BUG-710/BUG-716/TASK-1253: a drive seat may not merge any PR, and no caller
/// may merge the live drive's own PR. Merely observing an unrelated live drain
/// is not grounds to block: those merges serialize on the merge lease.
// trace:BUG-710 trace:BUG-716 trace:TASK-1253 | ai:codex
pub fn ship_merge_block_reason(
    caller_is_drive_seat: bool,
    pr_is_drive_owned: bool,
    override_allow: bool,
) -> Option<ShipMergeBlockReason> {
    if override_allow {
        None
    } else if caller_is_drive_seat {
        Some(ShipMergeBlockReason::DriveSeat)
    } else if pr_is_drive_owned {
        Some(ShipMergeBlockReason::DriveOwnedPr)
    } else {
        None
    }
}

/// STORY-529: a spec carrying this tag must NOT be auto-merged by `aida pr
/// ship` — the PR is left a draft for a human to review + merge. Enforces the
/// draft-for-review handoff that briefs alone couldn't (handed-off agents kept
/// self-merging draft-for-review work). trace:STORY-529 | ai:claude
pub const DRAFT_ONLY_TAG: &str = "review:draft-only";

/// True iff any of `tags` marks the spec draft-only (case-insensitive match on
/// [`DRAFT_ONLY_TAG`]). The pure heart of the ship-time draft gate.
/// trace:STORY-529 | ai:claude
pub fn is_draft_only_tagged(tags: &[String]) -> bool {
    tags.iter()
        .any(|t| t.trim().eq_ignore_ascii_case(DRAFT_ONLY_TAG))
}

/// BUG-2413: the execution mode the merge gates read for `req`. A spec with
/// no mode of its own that was superseded into a carrier (a bundled spec
/// shipped by the carrier's PR) gates on the carrier's mode, following the
/// superseded-by chain, so an unset mode left on a bundled spec never forces
/// supervision the carrier's own mode would not. A spec with its own mode, or
/// with no resolvable superseded-by edge, gates on its own mode as before
/// (unset stays supervised, fail safe).
// trace:BUG-2413 | ai:claude
pub(crate) fn gating_execution_mode(
    requirements: &[aida_core::Requirement],
    req: &aida_core::Requirement,
) -> Option<aida_core::ExecutionMode> {
    gating_execution_source(requirements, req).map(|(mode, _)| mode)
}

/// [`gating_execution_mode`] with the spec that sets it: `req` itself, or the
/// carrier on its superseded-by chain (STORY-2884: `aida show` names it).
// trace:BUG-2413 trace:STORY-2884 | ai:claude
pub(crate) fn gating_execution_source<'a>(
    requirements: &'a [aida_core::Requirement],
    req: &'a aida_core::Requirement,
) -> Option<(aida_core::ExecutionMode, &'a aida_core::Requirement)> {
    let mut current = req;
    // Bounded: a superseded-by cycle must not loop the gate.
    for _ in 0..8 {
        if let Some(mode) = current.execution_mode {
            return Some((mode, current));
        }
        let carrier = current
            .relationships
            .iter()
            .find(|r| r.rel_type == aida_core::RelationshipType::SupersededBy)
            .and_then(|r| requirements.iter().find(|c| c.id == r.target_id));
        match carrier {
            Some(c) => current = c,
            None => return None,
        }
    }
    None
}

/// The supervised-merge gate's pure heart. The keystone "Gate + PR, do NOT
/// merge — advisor reviews first" directive used to live only in spec PROSE,
/// which the ship cadence never read — it auto-merged keystone work straight
/// past it. The machine-readable marker is the spec's `execution_mode` (the
/// advisor's bless-time routing, STORY-776): only `drain` licenses an
/// unattended merge. Every other mode — and, fail safe, NO mode at all —
/// holds the merge for an explicit human/advisor.
// trace:BUG-727 | ai:claude
pub fn merge_requires_supervision(mode: Option<aida_core::ExecutionMode>) -> bool {
    mode != Some(aida_core::ExecutionMode::Drain)
}

/// The mode label used in the supervised-merge refusal message — the mode's
/// name, or `unset (supervised)` for a spec that never had one (an unset mode
/// is supervised, fail safe).
// trace:BUG-727 | ai:claude
pub fn supervision_mode_label(mode: Option<aida_core::ExecutionMode>) -> String {
    match mode {
        Some(m) => m.to_string(),
        None => "unset (supervised)".to_string(),
    }
}

/// The `aida pr ship` supervised-merge decision: which of the specs behind the
/// commits about to ship hold the auto-merge, as `(spec-id, mode-label)`
/// pairs. Empty ⇒ the merge may proceed. An interactive human at a TTY IS the
/// explicit human/advisor merge the marker asks for, so the gate never fires
/// there — it fires for non-interactive (automation) callers whose specs carry
/// any `execution_mode` but `drain` (or none at all, the fail-safe).
// trace:BUG-727 | ai:claude
pub fn supervised_merge_holds(
    specs: &[(String, Option<aida_core::ExecutionMode>)],
    interactive_tty: bool,
) -> Vec<(String, String)> {
    if interactive_tty {
        return Vec::new();
    }
    specs
        .iter()
        .filter(|(_, mode)| merge_requires_supervision(*mode))
        .map(|(id, mode)| (id.clone(), supervision_mode_label(*mode)))
        .collect()
}

/// STORY-2884: [`supervised_merge_holds`] over effective modes — the
/// `(spec-id, mode-label)` pairs whose effective mode holds the merge. The
/// label names the effective mode and its source, e.g.
/// `unset (supervised: not defaulted, the change touches ...)`.
// trace:STORY-2884 | ai:claude
pub(crate) fn effective_supervised_merge_holds(
    specs: &[(String, Vec<String>, crate::gate::unset_mode::EffectiveMode)],
    interactive_tty: bool,
) -> Vec<(String, String)> {
    if interactive_tty {
        return Vec::new();
    }
    specs
        .iter()
        .filter(|(_, _, mode)| mode.requires_supervision())
        .map(|(id, _, mode)| (id.clone(), mode.label()))
        .collect()
}

/// Why a merge path refuses a PR whose newest recorded APPROVAL does not
/// provably cover the PR's current head (PRIN-5: an approval that cannot be
/// placed against the head is not evidence the head was reviewed).
///
/// Derived ONLY from `awaiting_you::classify_pr_review` (BUG-1549) — the
/// same classifier the awaiting surface uses — so the merge gate and the
/// "stale approval" row cannot disagree about which approvals are stale.
// trace:TASK-1448 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApprovalHeadRefusal {
    /// Reviewer permits only the exact reviewed head.
    // trace:STORY-2696 | ai:codex
    NoCarry {
        reviewed_sha: String,
        head_sha: String,
    },
    /// The approval was recorded at a commit the head has since moved past.
    Moved {
        reviewed_sha: String,
        head_sha: String,
    },
    /// The approval records no `reviewed_sha`, so it cannot be tied to any
    /// commit. `head_sha` is empty when the head was unreadable too.
    NoReviewedSha {
        head_sha: String,
    },
    /// The PR's current head could not be read, so no approval can be shown
    /// to cover it.
    HeadUnreadable {
        reviewed_sha: String,
    },
    /// Both shas are present but too short to compare with confidence.
    Incomparable {
        reviewed_sha: String,
        head_sha: String,
    },
    // trace:BUG-1802 | ai:antigravity
    Unauthorized {
        recorded_by: String,
    },
}

/// TASK-1448: does the newest recorded APPROVAL among `candidates` cover
/// `head`? `None` = the merge may proceed on this gate: either the newest
/// approval was recorded at the head, or there is no approval at all (a PR
/// merged without delegated review is governed by the other ship gates, not
/// this one). `Some` = refuse.
///
/// Only approvals are classified: a refusal is a different question with a
/// different gate (TASK-1169 / the orchestrator's own reviewer phase), and
/// letting a refusal shadow the approval here would let a stale approval
/// merge whenever a refusal also exists.
// trace:TASK-1448 | ai:claude
pub(crate) fn approval_head_refusal(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
    head: Option<&str>,
) -> Option<ApprovalHeadRefusal> {
    use crate::awaiting_you::{classify_pr_review, PrReviewRow};
    let approvals = open_approvals(candidates);
    let head_sha = head.map(str::trim).unwrap_or("").to_string();
    let decision = classify_pr_review(&approvals, head);

    if let Some(newest) = newest_approval(&approvals) {
        if newest
            .recorded_by
            .as_deref()
            .unwrap_or("")
            .contains("implementer seat")
        {
            return Some(ApprovalHeadRefusal::Unauthorized {
                recorded_by: newest.recorded_by.clone().unwrap_or_default(),
            });
        }
    }

    let row = decision.row?;
    let reviewed_sha = match &row {
        PrReviewRow::Stale { reviewed_sha }
        | PrReviewRow::Unverifiable { reviewed_sha }
        | PrReviewRow::Blocked { reviewed_sha, .. }
        | PrReviewRow::ReworkReady { reviewed_sha, .. } => reviewed_sha.trim().to_string(),
    };
    Some(match row {
        PrReviewRow::Stale { .. }
            if newest_approval(&approvals)
                .and_then(|v| v.attestation.as_ref())
                .is_some_and(|a| !a.carry_eligible) =>
        {
            ApprovalHeadRefusal::NoCarry {
                reviewed_sha,
                head_sha,
            }
        }
        PrReviewRow::Stale { .. } => ApprovalHeadRefusal::Moved {
            reviewed_sha,
            head_sha,
        },
        // Every other row fails closed. Only `Unverifiable` is reachable from
        // an approvals-only candidate set; the rest are listed so a future
        // classifier change cannot silently turn into "merge".
        _ if reviewed_sha.is_empty() => ApprovalHeadRefusal::NoReviewedSha { head_sha },
        _ if head_sha.is_empty() => ApprovalHeadRefusal::HeadUnreadable { reviewed_sha },
        _ => ApprovalHeadRefusal::Incomparable {
            reviewed_sha,
            head_sha,
        },
    })
}

/// BUG-1918: the newest of `approvals` by PARSED `recorded_at` (RFC 3339,
/// any offset). A string comparison misorders offsets (`…T01:00:00-07:00` is
/// later than `…T05:00:00Z`); an unreadable timestamp sorts oldest.
// trace:BUG-1918 | ai:claude
pub(crate) fn newest_approval(
    approvals: &[crate::gate::review_verdict::RecordedVerdict],
) -> Option<&crate::gate::review_verdict::RecordedVerdict> {
    approvals.iter().max_by_key(|a| {
        a.recorded_at
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t.trim()).ok())
            .map(|t| t.with_timezone(&chrono::Utc))
    })
}

/// TASK-1458: the approvals a merge gate weighs — every APPROVED verdict not
/// yet closed by a merge. A closed approval belongs to a PR that already
/// landed (BUG-1529 treats closed refusals the same way), so it is history,
/// not evidence about this PR's head.
// trace:TASK-1458 | ai:claude
fn open_approvals(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
) -> Vec<crate::gate::review_verdict::RecordedVerdict> {
    candidates
        .iter()
        .filter(|v| v.kind.approves() && !v.is_closed())
        .cloned()
        .collect()
}

/// TASK-1458: the commit a merge must be pinned to (`MergeOptions.match_head`)
/// once the approval gate has passed. `Some` only when an open approval
/// exists AND the newest one covers `head` — then the pin is that approved
/// commit, spelled as the longer of the reviewed and head shas (the forge
/// wants a full sha). `None` when there is no approval to pin to, when the
/// head is unknown, or when the gate would refuse.
// trace:TASK-1458 | ai:claude
pub(crate) fn approved_match_head(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
    head: Option<&str>,
) -> Option<String> {
    let head = head.map(str::trim).filter(|h| !h.is_empty())?;
    let approvals = open_approvals(candidates);
    if approvals.is_empty() || approval_head_refusal(candidates, Some(head)).is_some() {
        return None;
    }
    let reviewed = approvals
        .iter()
        .filter_map(|v| v.reviewed_sha.as_deref().map(str::trim))
        .filter(|sha| crate::forge::head_matches_pin(sha, head))
        .max_by_key(|sha| sha.len())
        .unwrap_or(head);
    Some(if reviewed.len() > head.len() {
        reviewed.to_string()
    } else {
        head.to_string()
    })
}

// ── BUG-1918: approval-authority gate ──────────────────────────────────────

/// BUG-1918: one session bound to authoring the specs a PR ships — an
/// authoring lease scoped to one of them or working on the PR's branch, live
/// or durably recorded when it was taken. Identity is a set of tokens (see
/// `review_authority`), never a label.
// trace:BUG-1918 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct AuthorSession {
    /// Human-readable origin, for diagnostics only.
    pub label: String,
    pub tokens: Vec<String>,
}

impl AuthorSession {
    /// Does `identity` (a recorder's tokens) name this session?
    // trace:BUG-1918 | ai:claude
    pub(crate) fn matches(&self, identity: &[String]) -> bool {
        crate::gate::review_authority::identities_overlap(&self.tokens, identity)
    }
}

/// BUG-1918: what `aida pr ship` requires of the approval it merges on, beyond
/// covering the head (TASK-1448).
// trace:BUG-1918 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ShipApprovalPolicy {
    /// Sessions bound to authoring the shipped specs.
    pub author_sessions: Vec<AuthorSession>,
    /// Authority keys (`RecorderAttestation::authority_key`) whose seat grant
    /// or human-review receipt re-validated against its durable store, each
    /// mapped to the recorder identity the author check uses (the receipt's
    /// copy for a human approval). An attestation whose key is absent is
    /// treated as unattested, whatever its stored booleans say.
    pub verified_authority: std::collections::BTreeMap<String, Vec<String>>,
    /// Committer date of the commit the newest approval REVIEWED (its
    /// `reviewed_sha`). An approval recorded before that commit existed
    /// cannot have reviewed it (a backdated `recorded_at`); `None`
    /// (unreadable) refuses. Deliberately not the head's date: an honest
    /// approval of an older commit must still reach the head-coverage gate
    /// and its `--override-stale-approval` (TASK-1458).
    pub reviewed_committed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Identity tokens of the session running the merge. Only a shipper that
    /// is anchored and is not an author may use `--override-stale-approval`
    /// ([`stale_override_refusal`]).
    pub shipper: Vec<String>,
    /// STORY-1655: solo-human self-approval is in force for this project at
    /// ship time — the global key re-read now, and never for the AIDA
    /// repository. Off by default.
    pub solo_human: bool,
    /// STORY-1655: authority keys of solo approvals whose receipt re-validated
    /// and itself records a solo approval (`verified_solo_keys`).
    pub verified_solo: std::collections::BTreeSet<String>,
}

/// BUG-1918: why the shipping session may NOT use `--override-stale-approval`
/// — `None` when it may. The override ships commits no approval covered, so
/// the session invoking it is the only check on them: it must name itself
/// (an identity anchor) and must not be one of the work's authors. An author
/// would otherwise ship its own unreviewed commits on top of an older
/// independent approval.
// trace:BUG-1918 | ai:claude
pub(crate) fn stale_override_refusal(policy: &ShipApprovalPolicy) -> Option<String> {
    if !crate::gate::review_authority::has_identity_anchor(&policy.shipper) {
        return Some(
            "this session has no identity AIDA can bind the override to (no agent session id \
             and no process ancestry)"
                .to_string(),
        );
    }
    if let Some(author) = policy
        .author_sessions
        .iter()
        .find(|a| a.matches(&policy.shipper))
    {
        return Some(format!(
            "this session authored the work ({}), so it cannot override a stale approval of \
             it — get a fresh approval of the head from an independent reviewer",
            author.label
        ));
    }
    None
}

/// BUG-1918: why `aida pr ship` refuses on approval AUTHORITY. Distinct from
/// [`ApprovalHeadRefusal`]: `--override-stale-approval` overrides only a
/// head-coverage refusal, never one of these.
// trace:BUG-1918 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApprovalAuthorityRefusal {
    /// No open approval at all. There is no opt-out: every merge path needs
    /// an attested, non-author approval.
    NoApproval,
    /// The newest approval carries no bound, verifiable recorder identity —
    /// `reason` says which part failed.
    Unattested { recorded_by: String, reason: String },
    /// The newest approval was recorded by a session bound to authoring the
    /// shipped specs — a self-approval.
    AuthorSession { recorded_by: String },
}

/// Clock skew tolerated between a verdict's `recorded_at` and this host.
const RECORDED_AT_SKEW_SECS: i64 = 300;

/// BUG-1918: does the newest open approval among `candidates` carry the
/// authority of a non-author seat? `None` = proceed on this gate. Fails
/// closed: no approval refuses (no tag opts out), and an approval whose
/// recorder cannot be bound to an authorized, non-author, anchored identity
/// refuses whatever its `recorded_by` text says.
// trace:BUG-1918 | ai:claude
pub(crate) fn approval_authority_refusal(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
    policy: &ShipApprovalPolicy,
) -> Option<ApprovalAuthorityRefusal> {
    approval_authority_refusal_as(candidates, policy, None)
}

/// [`approval_authority_refusal`], with the seat asked by `landed` when it is
/// given: only `review_actionability` can make one, for a record a merge
/// closed. Every other check is the same.
// trace:BUG-3123 | ai:claude
pub(crate) fn approval_authority_refusal_as(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
    policy: &ShipApprovalPolicy,
    landed: Option<&crate::gate::review_verdict::LandedSeatRule>,
) -> Option<ApprovalAuthorityRefusal> {
    let approvals = open_approvals(candidates);
    let Some(newest) = newest_approval(&approvals) else {
        return Some(ApprovalAuthorityRefusal::NoApproval);
    };
    let recorded_by = newest.recorded_by.clone().unwrap_or_default();
    let unattested = |reason: &str| {
        Some(ApprovalAuthorityRefusal::Unattested {
            recorded_by: recorded_by.clone(),
            reason: reason.to_string(),
        })
    };
    let Some(attestation) = newest.attestation.as_ref() else {
        return unattested("it was not recorded through `aida review record`");
    };
    // STORY-1655: a verified solo-human self-approval is exempt from the
    // author check ONLY; every other authority check below still applies.
    // trace:STORY-1655 | ai:claude
    let solo = solo_self_approval(newest, policy);
    if !solo
        && policy
            .author_sessions
            .iter()
            .any(|s| s.matches(&attestation.identity))
    {
        return Some(ApprovalAuthorityRefusal::AuthorSession { recorded_by });
    }
    let Some(identity) = attestation
        .authority_key_as(newest.recorded_at.as_deref(), landed)
        .and_then(|k| policy.verified_authority.get(&k))
    else {
        return unattested("its seat grant or human-review receipt did not re-validate");
    };
    if !crate::gate::review_authority::has_identity_anchor(identity)
        || !crate::gate::review_authority::has_identity_anchor(&attestation.identity)
    {
        return unattested("it names no recorder identity anchored to a session or process");
    }
    if !solo && policy.author_sessions.iter().any(|s| s.matches(identity)) {
        return Some(ApprovalAuthorityRefusal::AuthorSession { recorded_by });
    }
    // trace:BUG-3123 | ai:claude
    let authorized = match landed {
        Some(rule) => rule.authorizes(attestation, newest.reviewed_sha.as_deref()),
        None => attestation.authorizes(newest.reviewed_sha.as_deref(), newest.kind),
    };
    if !authorized {
        let refused = landed
            .is_none()
            .then(|| attestation.approval_refused_seat());
        return unattested(&match refused.flatten() {
            Some(seat) => format!(
                "the approval was recorded by {}; {} record an approval",
                crate::gate::review_verdict::approval_seat_label(seat),
                crate::gate::review_verdict::APPROVAL_SEATS_TEXT
            ),
            None => "it was not made by a reviewer grant, an advisor grant or a person at the \
                     terminal for this commit"
                .to_string(),
        });
    }
    let Some(recorded_at) = newest
        .recorded_at
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t.trim()).ok())
        .map(|t| t.with_timezone(&chrono::Utc))
    else {
        return unattested("its recording time is missing or unreadable");
    };
    let Some(reviewed_at) = policy.reviewed_committed_at else {
        return unattested("the reviewed commit's date could not be read (fetch the PR head)");
    };
    if recorded_at < reviewed_at {
        return unattested("it is dated before the commit it claims to approve");
    }
    if recorded_at > chrono::Utc::now() + chrono::Duration::seconds(RECORDED_AT_SKEW_SECS) {
        return unattested("it is dated in the future");
    }
    None
}

/// STORY-1655: is `approval` a solo-human self-approval the ship gate may
/// honour? The mode must be in force now, the attestation must say solo and
/// human-at-TTY, and its receipt must have re-validated as a solo receipt.
// trace:STORY-1655 | ai:claude
pub(crate) fn solo_self_approval(
    approval: &crate::gate::review_verdict::RecordedVerdict,
    policy: &ShipApprovalPolicy,
) -> bool {
    let Some(att) = approval.attestation.as_ref() else {
        return false;
    };
    policy.solo_human
        && att.solo_human
        && att.human_at_tty
        && att
            .authority_key(approval.recorded_at.as_deref())
            .is_some_and(|k| k.starts_with("receipt:") && policy.verified_solo.contains(&k))
}

/// STORY-1655: the line `aida pr ship` prints when the approval it merges on
/// is a solo-human self-approval; `None` otherwise.
// trace:STORY-1655 | ai:claude
pub(crate) fn solo_approval_notice(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
    policy: &ShipApprovalPolicy,
) -> Option<String> {
    let approvals = open_approvals(candidates);
    let newest = newest_approval(&approvals)?;
    solo_self_approval(newest, policy).then(|| {
        format!(
            "approval: solo-human self-approval by `{}` (review.solo_human_self_approval is on)",
            newest
                .recorded_by
                .as_deref()
                .unwrap_or("a human at a terminal")
        )
    })
}

/// BUG-1918: the refusal text for an [`ApprovalAuthorityRefusal`].
// trace:BUG-1918 | ai:claude
pub(crate) fn approval_authority_refusal_message(
    pr: u64,
    refusal: &ApprovalAuthorityRefusal,
) -> String {
    let who = |r: &str| {
        if r.trim().is_empty() {
            "an unknown recorder".to_string()
        } else {
            format!("`{r}`")
        }
    };
    match refusal {
        ApprovalAuthorityRefusal::NoApproval => format!(
            "PR-{pr} has no approval recorded at its head. An independent reviewer or a human \
             at a terminal must record one (`aida review record <SPEC> --pr {pr} --verdict \
             approved`) from a session other than the one that implemented it."
        ),
        ApprovalAuthorityRefusal::Unattested {
            recorded_by,
            reason,
        } => format!(
            "PR-{pr}'s approval (recorded by {}) carries no verified reviewer identity for this \
             commit: {reason}. Re-record it with `aida review record` from a reviewer seat, or as \
             a human at a terminal, from a session other than the one that implemented it.",
            who(recorded_by)
        ),
        ApprovalAuthorityRefusal::AuthorSession { recorded_by } => format!(
            "PR-{pr}'s approval (recorded by {}) came from the session that implemented it — an \
             implementer cannot approve its own work. An independent reviewer must record the \
             approval.",
            who(recorded_by)
        ),
    }
}

/// TASK-1458: the reviewed and head shas a refusal names, for the durable
/// `--override-stale-approval` record. Empty string = that sha was missing.
// trace:TASK-1458 | ai:claude
pub(crate) fn approval_head_refusal_shas(refusal: &ApprovalHeadRefusal) -> (String, String) {
    match refusal {
        ApprovalHeadRefusal::NoCarry {
            reviewed_sha,
            head_sha,
        }
        | ApprovalHeadRefusal::Moved {
            reviewed_sha,
            head_sha,
        }
        | ApprovalHeadRefusal::Incomparable {
            reviewed_sha,
            head_sha,
        } => (reviewed_sha.clone(), head_sha.clone()),
        ApprovalHeadRefusal::NoReviewedSha { head_sha } => (String::new(), head_sha.clone()),
        ApprovalHeadRefusal::HeadUnreadable { reviewed_sha } => {
            (reviewed_sha.clone(), String::new())
        }
        ApprovalHeadRefusal::Unauthorized { .. } => (String::new(), String::new()),
    }
}

/// TASK-1458: the `.aida/advisor-activity.jsonl` line that durably records an
/// `aida pr ship --override-stale-approval` — which PR, the approval's
/// reviewed sha, the head it was overridden onto, and why the gate refused.
/// Written BEFORE the merge, so the override is on record even when the
/// merge then fails.
// trace:TASK-1458 | ai:claude
pub(crate) fn format_stale_approval_override_event(
    now_iso: &str,
    pr_number: u64,
    refusal: &ApprovalHeadRefusal,
) -> String {
    let (reviewed_sha, head_sha) = approval_head_refusal_shas(refusal);
    serde_json::json!({
        "ts": now_iso,
        "command": "aida pr ship",
        "step": "pr-merge-override-stale-approval",
        "status": "overridden",
        "pr": pr_number,
        "reviewed_sha": reviewed_sha,
        "head_sha": head_sha,
        "detail": approval_head_refusal_message(pr_number, refusal),
    })
    .to_string()
}

/// TASK-1448: the refusal text both merge paths print. Names both shas (or
/// says which is missing) and says what to do: re-review the current head.
// trace:TASK-1448 | ai:claude
pub(crate) fn approval_head_refusal_message(pr: u64, refusal: &ApprovalHeadRefusal) -> String {
    let short = |s: &str| crate::gate::review_verdict::short_sha(s).to_string();
    let why = match refusal {
        ApprovalHeadRefusal::NoCarry { reviewed_sha, head_sha } => format!(
            "the reviewer marked the approval at {} as not carry-eligible; fresh review of head {} is required",
            short(reviewed_sha), short(head_sha)
        ),
        ApprovalHeadRefusal::Moved {
            reviewed_sha,
            head_sha,
        } => format!(
            "its approval was recorded at {} but the PR head is now {} — the new commits were never reviewed",
            short(reviewed_sha),
            short(head_sha)
        ),
        ApprovalHeadRefusal::NoReviewedSha { head_sha } => format!(
            "its approval records no reviewed commit, so it cannot be shown to cover the PR head ({})",
            if head_sha.is_empty() {
                "unreadable".to_string()
            } else {
                short(head_sha)
            }
        ),
        ApprovalHeadRefusal::HeadUnreadable { reviewed_sha } => format!(
            "its approval was recorded at {} but the PR's current head could not be read, so the \
             approval cannot be shown to cover it",
            short(reviewed_sha)
        ),
        ApprovalHeadRefusal::Incomparable {
            reviewed_sha,
            head_sha,
        } => format!(
            "its approval sha {} cannot be compared with the PR head {} (too short to tell)",
            reviewed_sha, head_sha
        ),
        ApprovalHeadRefusal::Unauthorized { recorded_by } => format!(
            "its approval was recorded by an unauthorized seat: {recorded_by} (self-review is prohibited)"
        ),
    };
    format!(
        "PR-{pr} was not merged: {why}. Re-review the current head — e.g. \
         `aida queue work PR-{pr} --role reviewer`, or `aida review record <SPEC> --verdict approved \
         --sha <head>` after reviewing it — then merge again."
    )
}

/// TASK-1448: every recorded verdict a merge gate must weigh for `pr` —
/// the PR-keyed record plus the spec-keyed record for each id in `spec_ids`,
/// read under each of `roots` (the calling worktree and the main clone can
/// both hold `.aida/review-verdicts/`). A file seen under two roots is read
/// once. Unreadable/absent files contribute nothing.
///
/// TASK-1460: when the PR `head` is known, a key whose current file was
/// recorded at some OTHER commit also contributes its archived verdict for
/// `head` (BUG-1539's per-sha archive), so a later round at a different sha
/// cannot hide the review of the commit about to merge. The current file is
/// still read first and always counts — the archive only adds evidence.
// trace:TASK-1448 | ai:claude
// trace:TASK-1460 | ai:claude
pub(crate) fn merge_gate_verdict_candidates(
    roots: &[&std::path::Path],
    change: impl Into<crate::gate::ledger::ChangeKey>,
    spec_ids: &[String],
    head: Option<&str>,
) -> Vec<crate::gate::review_verdict::RecordedVerdict> {
    let change = change.into();
    let pr = change.number;
    // trace:STORY-2492 | ai:codex — a synced refusal excludes local/archive approval fallback.
    let change_key = change.as_key();
    let remote_keys: Vec<&str> = std::iter::once(change_key.as_str())
        .chain(spec_ids.iter().map(String::as_str))
        .collect();
    // An unknown head must not filter out every publication (an empty
    // expected head matches none): fall back to the branch-resolved head.
    let known_head = head.map(str::trim).filter(|h| !h.is_empty());
    for root in roots {
        let synced = match known_head {
            Some(h) => super::review_publication::current_at_head(root, &remote_keys, h),
            None => super::review_publication::current(root, &remote_keys),
        };
        if let Some(remote) = synced {
            return crate::gate::review_verdict::parse_recorded_verdict(&remote.body)
                .into_iter()
                .collect();
        }
    }
    let head = head.map(str::trim).filter(|h| !h.is_empty());
    let mut keys: Vec<String> = vec![change_key.clone()];
    for id in spec_ids {
        let id = id.trim().to_ascii_uppercase();
        if !id.is_empty() && !keys.contains(&id) {
            keys.push(id);
        }
    }
    // BUG-2570: a spec's file holds one verdict, the last one written, for
    // whichever change that was. Once this change has a verdict of its own on
    // the ledger, a spec key answers from the ledger alone, with this
    // change's events (and another change's only at this head).
    // trace:BUG-2570 | ai:claude
    let own_verdict = roots.iter().any(|root| {
        pr > 0 && crate::gate::ledger::project::newest_verdict_event(root, &change_key).is_some()
    });
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    let mut out = Vec::new();
    for root in roots {
        for key in &keys {
            let path = crate::gate::review_verdict::verdict_path(root, key);
            let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.contains(&canon) {
                continue;
            }
            seen.push(canon);
            let ledger_only = own_verdict && *key != change_key;
            // TASK-1801: a current artefact that exists but the anchored
            // reader refuses (linked file or directory) is not evidence, and
            // it must not let an archived round answer for the key either.
            // trace:TASK-1801 | ai:claude
            let body = if ledger_only {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            } else {
                crate::gate::review_verdict::read_verdict_body(&path)
            };
            let file_exists = !ledger_only && std::fs::symlink_metadata(&path).is_ok();
            if body.is_err() && file_exists {
                continue;
            }
            // M1: a verdict collected from a contained reviewer is on the
            // change's gate ledger only. The ledger's newest record for the
            // key is the current one when there is no file or it is newer
            // than the file (round 3: a file must not hide a newer
            // ledger-only verdict). Counted once per ledger; a file the
            // ledger has already outranked adds nothing.
            // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
            let file = match body {
                Ok(body) => crate::gate::review_verdict::parse_recorded_verdict(&body),
                Err(_) => None,
            };
            let ledger_applies = file.is_some() || !file_exists;
            let ledger = ledger_applies.then_some(()).and_then(|()| {
                let store = crate::gate::ledger::store_root(root).ok()?;
                let event = crate::gate::ledger::project::newest_verdict_event_for_change(
                    &store, key, change, head,
                )?;
                Some((store.join(".aida").join("gate-ledger").join(key), event))
            });
            let current = match ledger {
                Some((seen_key, event))
                    if crate::gate::review_verdict::ledger_supersedes(
                        &path,
                        file.as_ref(),
                        &event,
                    ) =>
                {
                    if seen.contains(&seen_key) {
                        None
                    } else {
                        seen.push(seen_key);
                        event
                            .verdict_record()
                            .and_then(crate::gate::review_verdict::parse_ledger_record)
                    }
                }
                _ => file,
            };
            let current_at_head = match (&current, head) {
                (Some(v), Some(h)) => v
                    .reviewed_sha
                    .as_deref()
                    .is_some_and(|r| crate::gate::review_verdict::same_reviewed_sha(r, h)),
                _ => false,
            };
            if let Some(v) = current {
                out.push(v);
            }
            if let (false, Some(h)) = (current_at_head, head) {
                if let Some(archived) =
                    crate::gate::review_verdict::read_verdict_for_sha(root, key, h)
                {
                    out.push(archived);
                }
            }
        }
    }
    out
}

/// BUG-2164: An open PR with an APPROVED review decision.
// trace:BUG-2164 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenApprovedPr {
    pub(crate) number: u64,
    pub(crate) title: String,
}

/// BUG-2164: Parse open PRs with an APPROVED review decision from `gh pr list --json ...` stdout.
// trace:BUG-2164 | ai:antigravity
pub(crate) fn parse_open_approved_prs_json(json: &str) -> Vec<OpenApprovedPr> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter(|item| {
            item.get("reviewDecision")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("APPROVED"))
                .unwrap_or(false)
        })
        .filter_map(|item| {
            let number = item.get("number").and_then(|v| v.as_u64())?;
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            Some(OpenApprovedPr { number, title })
        })
        .collect()
}

// trace:TASK-1795 trace:TASK-1803 | ai:antigravity
fn append_open_approved_prs(base: &str, approved: &[OpenApprovedPr]) -> String {
    if approved.is_empty() {
        base.to_string()
    } else {
        let mut msg = format!("{base}\n\nOpen approved PRs:");
        // trace:TASK-1795 | ai:codex
        for pr in approved {
            if pr.title.is_empty() {
                msg.push_str(&format!("\n  aida pr ship {}", pr.number));
            } else {
                msg.push_str(&format!("\n  aida pr ship {} — {}", pr.number, pr.title));
            }
        }
        msg
    }
}

/// BUG-2164: Format the refusal message when `aida pr ship` is invoked on the default branch without a PR number.
// trace:BUG-2164 trace:TASK-1795 | ai:antigravity
pub(crate) fn format_default_branch_ship_refusal(approved: &[OpenApprovedPr]) -> String {
    let base = "aida pr ship: on the default branch; pass a PR number (e.g. aida pr ship 8)";
    append_open_approved_prs(base, approved)
}

/// TASK-1803: Format the refusal message when `aida pr ship` is invoked without a PR number
/// and the default branch could not be determined.
// trace:TASK-1803 | ai:antigravity
pub(crate) fn format_unknown_default_branch_ship_refusal(approved: &[OpenApprovedPr]) -> String {
    let base = "aida pr ship: the default branch could not be determined; run `git remote set-head origin --auto` or pass a PR number (e.g. aida pr ship 8)";
    append_open_approved_prs(base, approved)
}

#[cfg(test)]
#[path = "tests/pr_ship_gate_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/bug_1918_approval_authority_tests.rs"]
mod bug_1918_approval_authority_tests;

#[cfg(test)]
#[path = "tests/bug_2570_shared_spec_verdict_tests.rs"]
mod bug_2570_shared_spec_verdict_tests;

/// `Some(refusal)` when the project's merges are performed by the advisor
/// (`[landing] merger = "advisor"`, read by the caller) and this caller is
/// neither the advisor seat (resolved from a validated grant) nor holds the
/// integrity-floor authority (the operator at a terminal). Authorship
/// separation and every other gate apply whatever this returns.
// trace:STORY-2897 | ai:claude
pub(crate) fn advisor_merge_refusal(
    advisor_only: bool,
    grant_seat: Option<&str>,
    floor_authority: bool,
    subject: &str,
) -> Option<String> {
    if !advisor_only || floor_authority || grant_seat == Some("advisor") {
        return None;
    }
    Some(format!(
        "{subject} is not merged here: this project's landing policy has the advisor perform \
         its merges, and this session's seat is {}. Report it as ready to the advisor instead.",
        grant_seat.map_or("not a granted seat".to_string(), |s| format!("`{s}`"))
    ))
}

// trace:STORY-2897 | ai:claude
#[cfg(test)]
mod story2897_advisor_merge_tests {
    use super::advisor_merge_refusal;

    #[test]
    fn only_the_advisor_or_the_operator_merges_when_the_advisor_is_the_merger() {
        assert_eq!(
            advisor_merge_refusal(false, Some("implementer"), false, "PR-7"),
            None
        );
        assert_eq!(
            advisor_merge_refusal(true, Some("advisor"), false, "PR-7"),
            None
        );
        assert_eq!(
            advisor_merge_refusal(true, None, true, "PR-7"),
            None,
            "operator at a terminal"
        );
        for seat in [Some("implementer"), Some("product"), Some("reviewer"), None] {
            let refusal = advisor_merge_refusal(true, seat, false, "PR-7").expect("refused");
            assert!(refusal.contains("PR-7 is not merged here"), "{refusal}");
            assert!(refusal.contains("has the advisor perform"), "{refusal}");
        }
    }
}

/// `Some(refusal)` when this session may not perform the merge: the
/// advisor-merger rule ([`advisor_merge_refusal`]), then, whenever the
/// advisor merges and the operator's floor authority does not hold, the
/// author rule C2 ([`shipper_author_refusal`]) over `authors` (resolved only
/// when it is needed). One decision for the merge boundary and for `aida
/// land run`'s choice to ship.
///
/// Order (promotion 23 review r4, a TOCTOU): `authors` is a slow read (the
/// forge's change metadata and the authorship ledger), so the seat grant
/// and the floor authority are read AGAIN after it, and that last read
/// decides: a grant revoked or expired during the lookup refuses. The first
/// read only fails fast.
// trace:STORY-2903 | ai:claude
pub(crate) fn merge_authority_refusal(
    advisor_merges: bool,
    grant_seat: &dyn Fn() -> Option<String>,
    floor_authority: &dyn Fn() -> bool,
    authors: impl FnOnce() -> Result<ShipApprovalPolicy, String>,
    subject: &str,
) -> Option<String> {
    if !advisor_merges {
        return None;
    }
    let floor_first = floor_authority();
    if let Some(why) = advisor_merge_refusal(true, grant_seat().as_deref(), floor_first, subject) {
        return Some(why);
    }
    if !floor_first {
        // Authors that cannot be established refuse: never "no authors"
        // (promotion 23 review F2). trace:STORY-2903 | ai:claude
        let author_refusal = match authors() {
            Ok(policy) => shipper_author_refusal(&policy, subject),
            Err(why) => Some(format!(
                "{subject} is not merged here: its authors cannot be established ({why})"
            )),
        };
        if author_refusal.is_some() {
            return author_refusal;
        }
    }
    // LAST, after every slow read: the authority as it is now.
    let floor_last = floor_authority();
    if let Some(why) = floor_lapse_refusal(floor_first, floor_last, subject) {
        return Some(why);
    }
    advisor_merge_refusal(true, grant_seat().as_deref(), floor_last, subject)
}

/// `Some(refusal)` when the integrity-floor authority (the operator at a
/// terminal, or a deputy job its TTY policy authorized) held when a ship
/// began has lapsed by the merge: a deputy marker can expire or be revoked
/// while the ship waits on CI or a hold. The waits were passed on that
/// authority (it skips the mandate and releases holds), so no other
/// authority stands in for it and the merge is refused.
// trace:STORY-2897 | ai:claude
pub(crate) fn floor_lapse_refusal(
    floor_at_entry: bool,
    floor_now: bool,
    subject: &str,
) -> Option<String> {
    (floor_at_entry && !floor_now).then(|| {
        format!(
            "{subject} is not merged here: the operator authority this ship started under \
             (a terminal, or a deputy job authorized a terminal) has lapsed while it waited; \
             run the ship again from an authorized terminal"
        )
    })
}

// trace:STORY-2897 | ai:claude
#[cfg(test)]
mod story2897_floor_lapse_tests {
    use super::floor_lapse_refusal;

    #[test]
    fn a_floor_authority_lapsed_before_the_merge_refuses_it() {
        assert_eq!(floor_lapse_refusal(false, false, "PR-7"), None);
        assert_eq!(floor_lapse_refusal(true, true, "PR-7"), None);
        assert_eq!(floor_lapse_refusal(false, true, "PR-7"), None);
        let why = floor_lapse_refusal(true, false, "PR-7").expect("lapsed");
        assert!(
            why.contains("PR-7 is not merged here") && why.contains("lapsed"),
            "{why}"
        );
    }
}

/// `Some(refusal)` when the session running the merge authored the change
/// (a session bound to authoring its specs, merge resolutions included, as
/// the stale-override check resolves them): under either `[landing]
/// merger` value a merge is performed by someone who authored none of the
/// change (advisor condition C2). The operator at a terminal is the
/// explicit exception the caller grants.
// trace:STORY-2897 | ai:claude
pub(crate) fn shipper_author_refusal(policy: &ShipApprovalPolicy, subject: &str) -> Option<String> {
    let author = policy
        .author_sessions
        .iter()
        .find(|a| a.matches(&policy.shipper))?;
    Some(format!(
        "{subject} is not merged here: this session authored the change ({}), and a merge \
         is performed by someone who authored none of it",
        author.label
    ))
}

// trace:STORY-2897 | ai:claude
#[cfg(test)]
mod story2897_shipper_author_tests {
    use super::{shipper_author_refusal, AuthorSession, ShipApprovalPolicy};

    #[test]
    fn an_author_session_never_merges_its_own_change() {
        let author = AuthorSession {
            label: "implementer lease on bug-1".into(),
            tokens: vec!["session:author".into()],
        };
        let resolver = AuthorSession {
            label: "merge resolution commit".into(),
            tokens: vec!["session:resolver".into()],
        };
        for (shipper, refused) in [
            ("session:author", Some("implementer lease on bug-1")),
            ("session:resolver", Some("merge resolution commit")),
            ("session:advisor", None),
        ] {
            let policy = ShipApprovalPolicy {
                author_sessions: vec![author.clone(), resolver.clone()],
                shipper: vec![shipper.into()],
                ..ShipApprovalPolicy::default()
            };
            let got = shipper_author_refusal(&policy, "PR-7");
            match refused {
                Some(label) => {
                    let why = got.expect("refused");
                    assert!(
                        why.contains(label) && why.contains("PR-7 is not merged here"),
                        "{why}"
                    );
                }
                None => assert_eq!(got, None),
            }
        }
    }
}

/// `Some(refusal)` when this caller may not change the landing mode or the
/// forge's required checks (`aida land mode set|reconcile`). It changes
/// branch protection, so it needs the integrity-floor authority (the operator
/// at a terminal), or the advisor seat resolved from a validated grant whose
/// principal is the one who minted the active mandate that includes
/// protected paths (`mandate_principal`; `None` when there is no such
/// mandate). An advisor grant of another roster principal does not borrow
/// that mandate, as in the mandate's own hold release.
// trace:STORY-2897 | ai:claude
pub(crate) fn landing_mode_change_refusal(
    floor_authority: bool,
    mandate_principal: Option<&str>,
    grant: Option<(&str, &str)>,
) -> Option<String> {
    if floor_authority {
        return None;
    }
    let lead = "changing the landing mode changes the forge's branch protection, so it needs \
                the operator at a terminal, or the advisor seat under an active mandate that \
                includes protected paths";
    let Some(mandate_principal) = mandate_principal else {
        return Some(format!("{lead}; this session has no such mandate"));
    };
    match grant {
        Some((seat, principal)) if seat == crate::gate::mandate::MANDATE_SEAT => {
            (principal.trim() != mandate_principal.trim()).then(|| {
                format!(
                    "{lead}; the active mandate was minted by `{mandate_principal}`, but this \
                     session's advisor grant belongs to `{}`",
                    principal.trim()
                )
            })
        }
        Some((seat, _)) => Some(format!("{lead}; this session has the `{seat}` seat")),
        None => Some(format!("{lead}; this session has no granted seat")),
    }
}

// trace:STORY-2897 | ai:claude
#[cfg(test)]
mod story2897_landing_mode_authority_tests {
    use super::landing_mode_change_refusal;

    #[test]
    fn only_the_operator_or_the_mandates_own_advisor_changes_the_landing_mode() {
        assert_eq!(
            landing_mode_change_refusal(true, None, None),
            None,
            "operator"
        );
        assert_eq!(
            landing_mode_change_refusal(false, Some("joe"), Some(("advisor", "joe"))),
            None
        );
        for (mandate, grant, needle) in [
            (None, Some(("advisor", "joe")), "no such mandate"),
            (
                Some("joe"),
                Some(("implementer", "joe")),
                "the `implementer` seat",
            ),
            (Some("joe"), None, "no granted seat"),
            (None, None, "no such mandate"),
            // Another roster principal's advisor grant does not borrow the
            // operator's mandate.
            (
                Some("joe"),
                Some(("advisor", "pat")),
                "minted by `joe`, but this session's advisor grant belongs to `pat`",
            ),
        ] {
            let why = landing_mode_change_refusal(false, mandate, grant).expect("refused");
            assert!(why.contains(needle), "{why}");
        }
    }
}

// trace:STORY-2903 | ai:claude
#[cfg(test)]
mod story2903_merge_authority_tests {
    use super::{merge_authority_refusal, AuthorSession, ShipApprovalPolicy};

    fn seat(name: &'static str) -> impl Fn() -> Option<String> {
        move || Some(name.to_string())
    }

    /// Promotion 23 review r4 (TOCTOU): the seat grant is revoked while the
    /// authors are being read (the slow forge/ledger lookup). The authority
    /// is read again after it, so the merge is refused; with the grant held
    /// throughout, it merges.
    // trace:STORY-2903 | ai:claude
    #[test]
    fn a_grant_revoked_during_the_author_lookup_refuses_the_merge() {
        for revoke in [true, false] {
            let granted = std::cell::Cell::new(true);
            let seat = || granted.get().then(|| "advisor".to_string());
            let why = merge_authority_refusal(
                true,
                &seat,
                &|| false,
                || {
                    if revoke {
                        granted.set(false);
                    }
                    Ok(authored_by("session:advisor"))
                },
                "PR-7",
            );
            if revoke {
                let why = why.expect("a grant revoked mid-lookup refuses");
                assert!(why.contains("has the advisor perform"), "{why}");
            } else {
                assert_eq!(why, None, "a grant held throughout merges");
            }
        }
    }

    fn authored_by(shipper: &str) -> ShipApprovalPolicy {
        ShipApprovalPolicy {
            author_sessions: vec![AuthorSession {
                label: "implementer lease on story-1".into(),
                tokens: vec!["session:author".into()],
            }],
            shipper: vec![shipper.into()],
            ..ShipApprovalPolicy::default()
        }
    }

    #[test]
    fn the_advisor_merges_only_a_change_it_authored_none_of() {
        // Not the advisor: refused before authorship is even resolved.
        let why = merge_authority_refusal(
            true,
            &seat("implementer"),
            &|| false,
            || panic!("authors are not resolved for a non-advisor"),
            "PR-7",
        )
        .expect("refused");
        assert!(why.contains("has the advisor perform"), "{why}");
        // The advisor, as the change's author: refused (C2).
        let why = merge_authority_refusal(
            true,
            &seat("advisor"),
            &|| false,
            || Ok(authored_by("session:author")),
            "PR-7",
        )
        .expect("refused");
        assert!(why.contains("this session authored the change"), "{why}");
        // The advisor, authoring none of it: merges.
        assert_eq!(
            merge_authority_refusal(
                true,
                &seat("advisor"),
                &|| false,
                || Ok(authored_by("session:advisor")),
                "PR-7"
            ),
            None
        );
        // The operator at a terminal, and a project where any non-author
        // merges: no author resolution needed.
        assert_eq!(
            merge_authority_refusal(true, &|| None, &|| true, || panic!("floor"), "PR-7"),
            None
        );
        assert_eq!(
            merge_authority_refusal(
                false,
                &seat("implementer"),
                &|| false,
                || panic!("off"),
                "PR-7"
            ),
            None
        );
    }
}
