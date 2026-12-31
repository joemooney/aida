//! Ship readiness: a report-only verdict per reviewed change and a once-only
//! advisor wake. It reads the same evidence `aida pr ship` checks and never
//! acts on it: no merge, push or branch update happens here.
// trace:TASK-1945 | ai:claude
use super::*;

/// Wakes of one kind for a head reach the advisor once.
pub(super) const WAKE_READY: &str = "ready";
pub(super) const WAKE_TRAIN: &str = "ready-for-train";
pub(super) const WAKE_AFTER_UPDATE: &str = "ready-after-update-branch";

/// A change's readiness to ship. Recomputed on every evaluation from the
/// forge, the verdicts and the holds; stored only for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Readiness {
    Ready,
    ReadyForTrain,
    /// Behind its base only on paths it does not touch: ready once the
    /// branch is updated, which the watcher never does itself.
    ReadyAfterUpdateBranch {
        behind: u64,
    },
    NotReady(String),
}

impl Readiness {
    pub(super) fn line(&self, change: &forge::Change) -> String {
        match self {
            Readiness::ReadyForTrain => "ready for the train".into(),
            Readiness::Ready => "ready".into(),
            Readiness::ReadyAfterUpdateBranch { behind } => format!(
                "ready after its branch is updated ({behind} commit(s) behind `{}`, no overlapping paths): {}",
                change.base,
                update_command(change)
            ),
            Readiness::NotReady(reason) => format!("not ready: {reason}"),
        }
    }
    pub(super) fn wake(&self) -> Option<&'static str> {
        match self {
            Readiness::ReadyForTrain => Some(WAKE_TRAIN),
            Readiness::Ready => Some(WAKE_READY),
            Readiness::ReadyAfterUpdateBranch { .. } => Some(WAKE_AFTER_UPDATE),
            Readiness::NotReady(_) => None,
        }
    }
}

/// How to bring the branch up to date with a merge of its base: a rebase
/// rewrites the change's own commits, and the TASK-1960 carry-over refuses
/// that, so the advice never names one.
// trace:TASK-1945 | ai:claude (TASK-2202)
pub(super) fn update_command(change: &forge::Change) -> String {
    if change.gitlab {
        format!(
            "a merge of `{base}` into the source branch (`git merge origin/{base}` there, then a push)",
            base = change.base
        )
    } else {
        format!("`gh pr update-branch {}`", change.id)
    }
}

/// The approval a ready change ships on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Approval {
    /// The commit the approval reviewed.
    pub reviewed: String,
    /// Who recorded it and when: with the head and CI commit, it keys the
    /// wake, so a new approval of the same head is a new wake.
    pub identity: String,
    /// Informational CI line for a review-gated readiness wake.
    pub ci_info: Option<String>,
    /// The TASK-1960 carry-over that extends it to the head, when it moved.
    pub carried: Option<String>,
}

/// Every input readiness reads, behind one seam so tests inject snapshots.
/// Each read fails closed: an error is reported as not ready, never clean.
pub(super) trait Evidence {
    /// An authorized, non-author approval covering the head (a clean base
    /// merge may carry it over), and a verdict corpus that does not refuse
    /// the head. `Err` names the refusal.
    fn approval(&self, change: &forge::Change) -> std::result::Result<Approval, String>;
    /// The approval gate alone, without the verdict-corpus gate: whether a
    /// non-author approval covers the head (directly or carried over). The
    /// round-cap wake asks this, since a capped change's earlier blocking
    /// rounds can keep the corpus refusing a head that was reviewed.
    // trace:TASK-2238 | ai:claude
    fn train_approval(
        &self,
        change: &forge::Change,
    ) -> std::result::Result<Approval, crate::pr_train::MemberGateError> {
        self.approval(change)
            .map_err(crate::pr_train::MemberGateError::Refused)
    }
    fn approval_only(&self, change: &forge::Change) -> std::result::Result<Approval, String> {
        self.approval(change)
    }
    /// A live review marker covering the head, described.
    fn under_review(&self, change: &forge::Change) -> Option<String>;
    /// Any merge hold (marker or label, of any kind), described. An
    /// unreadable hold is `Err`.
    fn hold(&self, change: &forge::Change) -> Result<Option<String>>;
    /// Every CI check on `sha`.
    fn ci(&self, sha: &str) -> Result<crate::forge::CommitChecks>;
    /// The checks that must be present and green beyond "every check
    /// passed": the project's configured ones. An unreadable setting is `Err`.
    fn required_checks(&self) -> Result<Vec<String>>;
    fn landing_mode(&self) -> crate::landing_policy::LandingPolicy {
        Default::default()
    }
    fn red_main_episode(&self) -> Option<(String, Vec<String>)> {
        None
    }
    /// Commits behind the base, and whether the base's changes overlap the
    /// change's paths.
    fn base(&self, change: &forge::Change) -> Result<(u64, bool, Option<bool>)>;
    /// Whether policy permits an overlapping stale head with a verified clean merge.
    // trace:TASK-3108 | ai:codex
    fn clean_stale_overlap(&self, _change: &forge::Change) -> Result<bool> {
        Ok(false)
    }
    // trace:BUG-2725 | ai:codex
    fn clean_merge_train(&self) -> bool {
        false
    }
    fn latest_ci_run(&self, _head: &str) -> Result<(String, String, u64)> {
        anyhow::bail!("CI workflow identity unavailable")
    }
    /// The change's head, re-read from the forge.
    fn head(&self, change: &forge::Change) -> Result<String>;
}

/// The readiness verdict, and the approval it relies on when ready. The
/// cheap local reads run first; the first refusal ends the evaluation.
pub(super) fn evaluate(
    change: &forge::Change,
    evidence: &dyn Evidence,
) -> (Readiness, Option<Approval>) {
    let not = |reason: String| (Readiness::NotReady(reason), None);
    if let Some(review) = evidence.under_review(change) {
        return not(format!("under review ({review})"));
    }
    match evidence.hold(change) {
        Ok(Some(hold)) => return not(format!("held: {hold}")),
        Ok(None) => {}
        Err(error) => return not(format!("merge-hold evidence unreadable: {error:#}")),
    }
    let (behind, overlap, conflict) = match evidence.base(change) {
        Ok(base) => base,
        Err(error) => return not(format!("base evidence unknown: {error:#}")),
    };
    // trace:TASK-3108 | ai:codex
    let clean_policy =
        behind > 0 && !change.gitlab && change.base == "main" && evidence.clean_merge_train();
    let clean_stale_overlap = if clean_policy {
        match conflict {
            Some(false) => true,
            Some(true) => return not("merge-tree reports a conflict with the base".into()),
            None => return not("base merge evidence unknown".into()),
        }
    } else if behind > 0 && overlap {
        match evidence.clean_stale_overlap(change) {
            Ok(clean) => clean,
            Err(error) => return not(format!("base merge evidence unknown: {error:#}")),
        }
    } else {
        false
    };
    if behind > 0 && overlap && !clean_stale_overlap {
        return not(format!(
            "{behind} commit(s) behind `{}` with overlapping paths; merge `{}` into the branch",
            change.base, change.base
        ));
    }
    let mut approval = match evidence.approval(change) {
        Ok(approval) => approval,
        Err(refusal) => return not(bounded_diagnostic(&refusal)),
    };
    let checks = match evidence.ci(&change.head) {
        Ok(checks) => checks,
        Err(error) => return not(format!("CI evidence unknown: {error:#}")),
    };
    if !checks.sha.eq_ignore_ascii_case(&change.head) {
        return not(format!(
            "CI evidence is for {}, not the head",
            short(&checks.sha)
        ));
    }
    let policy = evidence.landing_mode();
    let review_gated = policy.mode == crate::landing_policy::LandingMode::ReviewGated;
    if clean_policy || (behind > 0 && review_gated) {
        let (workflow, run, attempt) = match evidence.latest_ci_run(&change.head) {
            Ok(run) => run,
            Err(error) => return not(format!("latest FULL CI unavailable: {error:#}")),
        };
        let mut aggregate = false;
        let mut full = false;
        for row in checks.checks.iter().filter(|row| {
            row.workflow_id.as_ref() == Some(&workflow) && row.run_id.as_ref() == Some(&run)
        }) {
            if row.run_in_progress || row.run_attempt != Some(attempt) {
                return not("latest full-tier CI attempt is unsettled".into());
            }
            let marker = match row.name.as_str() {
                crate::forge::CI_AGGREGATOR_CHECK => &mut aggregate,
                "ci-tier: full" => &mut full,
                name if name.starts_with("ci-tier: ") => {
                    return not("latest CI has a non-full-tier marker".into());
                }
                _ => continue,
            };
            if *marker || row.outcome != crate::forge::CheckOutcome::Passed {
                return not("latest full-tier CI evidence is ambiguous or unsuccessful".into());
            }
            *marker = true;
        }
        if !(aggregate && full) {
            return not("stale base requires successful full-tier CI on the exact head".into());
        }
    }
    let judgment = if review_gated && behind == 0 {
        match review_gated_ci(&checks, &policy, || evidence.red_main_episode()) {
            Ok(info) => approval.ci_info = Some(info),
            Err(reason) => return not(reason),
        }
        crate::forge::CommitCi::Green
    } else {
        let required = match evidence.required_checks() {
            Ok(required) => required,
            Err(error) => return not(format!("required CI checks unknown: {error:#}")),
        };
        let mut required: Vec<_> = required.iter().map(String::as_str).collect();
        if review_gated {
            required.extend(policy.review_gated_checks.iter().map(String::as_str));
        }
        crate::forge::judge_commit_checks(&checks, &required)
    };
    let names = |names: &[String]| bounded_diagnostic(&names.join(", "));
    match judgment {
        crate::forge::CommitCi::Green => {}
        crate::forge::CommitCi::NoChecks => return not("no CI checks on the head".into()),
        crate::forge::CommitCi::MissingRequired(name) => {
            return not(format!(
                "CI check `{name}` has not reported success on the head"
            ))
        }
        crate::forge::CommitCi::Pending(pending) => {
            return not(format!("CI pending: {}", names(&pending)))
        }
        crate::forge::CommitCi::Failed(failed) => {
            return not(format!("CI failed: {}", names(&failed)))
        }
    }
    match evidence.head(change) {
        Ok(head) if head == change.head => {}
        Ok(head) => return not(format!("head moved to {} during evaluation", short(&head))),
        Err(error) => return not(format!("head re-read refused: {error:#}")),
    }
    let readiness = if clean_policy {
        Readiness::ReadyForTrain
    } else if behind > 0 && !clean_stale_overlap {
        Readiness::ReadyAfterUpdateBranch { behind }
    } else {
        Readiness::Ready
    };
    (readiness, Some(approval))
}

// trace:STORY-2897 | ai:codex
fn review_gated_ci(
    checks: &crate::forge::CommitChecks,
    policy: &crate::landing_policy::LandingPolicy,
    episode: impl FnOnce() -> Option<(String, Vec<String>)>,
) -> std::result::Result<String, String> {
    use crate::forge::CheckOutcome;
    let rows = crate::forge::latest_per_name(&checks.checks);
    for name in &policy.review_gated_checks {
        let mut matching = rows.iter().filter(|r| r.name == *name).peekable();
        if matching.peek().is_none()
            || !matching.all(|r| !r.run_in_progress && r.outcome == CheckOutcome::Passed)
        {
            return Err(format!(
                "CI check `{name}` has not reported success on the head"
            ));
        }
    }
    let mut info = Vec::new();
    let mut failures = Vec::new();
    for row in &rows {
        let status = match row.outcome {
            CheckOutcome::Failed => {
                failures.push(&row.name);
                "failed"
            }
            CheckOutcome::Pending => "pending",
            CheckOutcome::Passed => "green",
            CheckOutcome::Skipped => "skipped",
        };
        info.push(format!("{} {status}", row.name));
    }
    if !failures.is_empty() {
        let covered =
            episode().filter(|(_, names)| failures.iter().all(|name| names.contains(name)));
        let (sha, _) = covered
            .ok_or_else(|| format!("CI failed: {}", bounded_diagnostic(&info.join(", "))))?;
        info.push(format!("main red since {}, episode open", short(&sha)));
    }
    for name in &policy.ci_gated_checks {
        if !rows.iter().any(|r| &r.name == name) {
            info.push(format!("{name} absent"));
        }
    }
    Ok(format!(
        "CI at head: {}",
        bounded_diagnostic(&info.join(", "))
    ))
}

/// The project CI run that decides readiness at `head`: the newest one that
/// ran. A newer run that only answered a label and skipped every job is no
/// evidence and is looked past; any other newest run must have succeeded.
/// The whole listing must be this workflow at this head, or nothing is read.
// trace:TASK-3879 | ai:claude
pub(super) fn select_ci_run(
    workflow: &serde_json::Value,
    listing: &serde_json::Value,
    head: &str,
) -> Result<(String, String, u64)> {
    const PATH: &str = ".github/workflows/ci.yml";
    anyhow::ensure!(workflow["path"] == PATH, "unexpected CI workflow path");
    let id = workflow["id"].as_u64().context("missing CI workflow ID")?;
    let runs = listing["workflow_runs"]
        .as_array()
        .context("missing CI runs")?;
    anyhow::ensure!(
        listing["total_count"].as_u64() == Some(runs.len() as u64),
        "incomplete CI run listing"
    );
    let mut ordered = Vec::new();
    for run in runs {
        anyhow::ensure!(
            run["workflow_id"].as_u64() == Some(id)
                && run["head_sha"] == head
                && run["path"] == PATH,
            "CI run listing holds another workflow or head"
        );
        let number = run["run_number"].as_u64().context("missing run number")?;
        ordered.push(((number, run["id"].as_u64().context("missing run ID")?), run));
    }
    ordered.sort_by(|a, b| b.0.cmp(&a.0));
    let label_only = |run: &serde_json::Value| {
        run["event"] == "pull_request"
            && run["status"] == "completed"
            && run["conclusion"] == "skipped"
    };
    let ((_, run_id), run) = ordered
        .into_iter()
        .find(|(_, run)| !label_only(run))
        .context("no project CI run executed on the head")?;
    anyhow::ensure!(
        run["status"] == "completed" && run["conclusion"] == "success",
        "latest project CI run is unsettled or unsuccessful"
    );
    Ok((
        id.to_string(),
        run_id.to_string(),
        run["run_attempt"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("missing run attempt")?,
    ))
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// The advisor's ready wake. Its ID binds the change, head (the commit CI
/// passed on), readiness and approval, so a retry re-delivers the same
/// message and new evidence is a new wake. It names only ordinary commands.
pub(super) fn wake_message(
    repository: &str,
    change: &forge::Change,
    readiness: &Readiness,
    approval: &Approval,
) -> aida_core::mailbox::Message {
    use aida_core::mailbox::{Intent, Message, Recipient, SenderSource};
    let key = change.key();
    let kind = readiness.wake().unwrap_or(WAKE_READY);
    let id = format!(
        "review-watch-{:x}",
        Sha256::digest(format!(
            "{repository}\0{key}\0{}\0{kind}\0{}",
            change.head, approval.identity
        ))
    );
    let carried = approval
        .carried
        .as_deref()
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();
    let ship = format!("`aida pr ship {}`", change.id);
    let (state, next) = match readiness {
        Readiness::ReadyForTrain => (
            format!("behind `{}` with a verified clean merge", change.base),
            format!("Run `aida pr train {}` to land it.", change.id),
        ),
        Readiness::ReadyAfterUpdateBranch { behind } => (
            format!(
                "{behind} commit(s) behind `{}` on paths it does not touch",
                change.base
            ),
            format!(
                "Update the branch with {}, then run {ship} once CI on the new head is green.",
                update_command(change)
            ),
        ),
        _ => (
            format!(
                "ready under the base freshness policy for `{}`",
                change.base
            ),
            format!("Run {ship} to merge it."),
        ),
    };
    let ci_line = approval
        .ci_info
        .clone()
        .unwrap_or_else(|| format!("every CI check on {} passed", change.head));
    let body = format!(
        "{key} at {head} is ready to ship: an authorized approval of {reviewed}{carried} covers the head, \
         {ci_line}, it is {state}, and no merge hold or review in progress is \
         recorded. {next} The watcher only reports; it did not merge or update the branch.",
        head = change.head,
        reviewed = approval.reviewed,
    );
    Message {
        id: id.clone(),
        thread_id: id,
        from: "review-watch".into(),
        to: Recipient::Agent("advisor".into()),
        timestamp: chrono::Utc::now().timestamp_millis(), // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
        in_reply_to: None,
        body,
        subject: Some(match readiness {
            Readiness::ReadyAfterUpdateBranch { .. } => {
                format!("{key}: ready to ship after its branch is updated")
            }
            _ => format!("{key}: ready to ship"),
        }),
        urgent: false,
        intent: Intent::Request,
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

/// The production evidence: the readers `aida pr ship` uses, pinned to the
/// watcher's repository, all read-only.
pub(super) struct Live<'a> {
    pub root: &'a Path,
    pub repo: &'a forge::Repository,
}

// Both readiness readers use the same base-evidence probe adapter.
// trace:TASK-3108 | ai:codex
impl Live<'_> {
    fn probe_base(&self, change: &forge::Change) -> Result<forge::Change> {
        let mut probed = change.clone();
        self.repo.probe(self.root, &mut probed)?;
        Ok(probed)
    }
}

impl Evidence for Live<'_> {
    fn latest_ci_run(&self, head: &str) -> Result<(String, String, u64)> {
        let slug = self
            .repo
            .github_slug()
            .context("unknown GitHub repository")?;
        let (_, project) = slug.split_once('/').context("unknown project")?;
        let path = format!("repos/{project}/actions/workflows/ci.yml");
        let body = crate::forge::landing_ci_api(self.root, self.repo, &path)?;
        let workflow: serde_json::Value = serde_json::from_slice(&body)?;
        // TODO(BUG-2723): share latest_runs_at when available on the protected base.
        anyhow::ensure!(valid_sha(head), "invalid CI head");
        let id = workflow["id"].as_u64().context("missing CI workflow ID")?;
        // trace:TASK-3879 | ai:claude
        let path =
            format!("repos/{project}/actions/workflows/{id}/runs?head_sha={head}&per_page=100");
        let body = crate::forge::landing_ci_api(self.root, self.repo, &path)?;
        select_ci_run(&workflow, &serde_json::from_slice(&body)?, head)
    }
    // An invalid mode falls back to ci-gated, so it alone never enables
    // the clean-merge train. trace:TASK-3879 | ai:claude
    fn clean_merge_train(&self) -> bool {
        let policy = crate::landing_policy::load(self.root);
        policy.origin("mode") != crate::landing_policy::Origin::Invalid
            && policy.clean_merge_train()
    }
    fn approval(&self, change: &forge::Change) -> std::result::Result<Approval, String> {
        live_approval(self.root, change)
    }
    fn train_approval(
        &self,
        change: &forge::Change,
    ) -> std::result::Result<Approval, crate::pr_train::MemberGateError> {
        // trace:BUG-3162 | ai:codex
        let _fresh = crate::forge_lookup::LookScope::suspend();
        use crate::forge_observed::Observed;
        use crate::pr_train::MemberGateError::{Refused, Unavailable};
        let (_, _, ids) = crate::gate::approval::merge_approval_subject(
            &[self.root],
            self.root,
            change.id,
            &[],
            change.head_branch.as_deref(),
            Some(&change.head),
        );
        train_verdict_reads(self.root, change.id, &ids)?;
        match crate::gate::approval::observe_merge_path_approval_gate(
            self.root,
            change.id,
            &[],
            change.head_branch.as_deref(),
            Some(&change.head),
        ) {
            Observed::Known(result) => {
                result.map_err(Refused)?;
            }
            Observed::Pending(why) | Observed::Transient(why) => return Err(Unavailable(why)),
        }
        let (candidates, policy, ids) = crate::gate::approval::merge_approval_subject(
            &[self.root],
            self.root,
            change.id,
            &[],
            None,
            Some(&change.head),
        );
        let site =
            crate::gate::review_carryover::CarryOverSite::read_only(self.root, Some(&change.base));
        let approval =
            approval_at(change.id, &candidates, &change.head, &policy, &site).map_err(Refused)?;
        let decision = crate::gate::merge_hold_core::corpus_gate_decision(
            self.root,
            change.id,
            &ids,
            Some(&change.base),
            || Some(change.head.clone()),
            false,
        )
        .map_err(|e| Unavailable(format!("{e:#}")))?;
        if let crate::gate::merge_hold_core::CorpusMergeGate::Refuse { message, .. } = decision {
            return Err(Refused(message));
        }
        Ok(approval)
    }
    fn approval_only(&self, change: &forge::Change) -> std::result::Result<Approval, String> {
        live_approval_only(self.root, change)
    }
    fn under_review(&self, change: &forge::Change) -> Option<String> {
        live_under_review(self.root, change)
    }
    fn hold(&self, change: &forge::Change) -> Result<Option<String>> {
        live_hold(self.root, change)
    }
    fn ci(&self, sha: &str) -> Result<crate::forge::CommitChecks> {
        self.repo.commit_checks(self.root, sha)
    }
    fn landing_mode(&self) -> crate::landing_policy::LandingPolicy {
        crate::landing_policy::load(self.root)
    }
    fn red_main_episode(&self) -> Option<(String, Vec<String>)> {
        crate::main_watch::open_episode(self.root)
    }
    fn required_checks(&self) -> Result<Vec<String>> {
        required_checks(self.root)
    }
    fn base(&self, change: &forge::Change) -> Result<(u64, bool, Option<bool>)> {
        if let (Some(behind), Some(overlap)) = (change.behind, change.overlap) {
            return Ok((behind, overlap, change.conflict));
        }
        let probed = self.probe_base(change)?;
        Ok((
            probed.behind.context("behind count unknown")?,
            probed.overlap.context("overlap unknown")?,
            probed.conflict,
        ))
    }
    // trace:TASK-3108 | ai:codex
    fn clean_stale_overlap(&self, change: &forge::Change) -> Result<bool> {
        use crate::pr_rebase::StaleBasePolicy;
        if crate::review_helpers::read_stale_base_policy(self.root)?
            == StaleBasePolicy::RefuseOnOverlap
        {
            return Ok(false);
        }
        let conflict = match change.conflict {
            Some(conflict) => conflict,
            None => self
                .probe_base(change)?
                .conflict
                .context("merge-tree conflict evidence unknown")?,
        };
        Ok(!conflict)
    }
    fn head(&self, change: &forge::Change) -> Result<String> {
        Ok(self.repo.change(self.root, change.id)?.head)
    }
}

// The Live adapters' bodies, free of the forge repository so tests drive
// them on real fixtures. trace:TASK-1945 | ai:claude (TASK-2203)
// Optional absent verdicts are settled absence; refused or malformed current
// artifacts are unavailable evidence, never a withdrawn approval.
// trace:STORY-2691 | ai:codex
pub(super) fn train_verdict_reads(
    root: &Path,
    pr: u64,
    ids: &[String],
) -> std::result::Result<(), crate::pr_train::MemberGateError> {
    use crate::pr_train::MemberGateError::Unavailable;
    let main = crate::main_worktree_root_from(root);
    for root in [root, main.as_path()] {
        for key in std::iter::once(format!("PR-{pr}")).chain(ids.iter().cloned()) {
            crate::gate::review_verdict::checked_current_verdict(root, &key).map_err(|error| {
                Unavailable(format!(
                    "approval evidence {key} unreadable or invalid: {error}"
                ))
            })?;
        }
    }
    Ok(())
}

pub(super) fn live_approval(
    root: &Path,
    change: &forge::Change,
) -> std::result::Result<Approval, String> {
    let head = change.head.as_str();
    let (candidates, policy, ids) = crate::gate::approval::merge_approval_subject(
        &[root],
        root,
        change.id,
        &[],
        None,
        Some(head),
    );
    let site = crate::gate::review_carryover::CarryOverSite::read_only(root, Some(&change.base));
    approval_then_corpus(
        || approval_at(change.id, &candidates, head, &policy, &site),
        || corpus_at(root, change, &ids),
    )
}

/// [`live_approval`] without the corpus gate.
// trace:TASK-2238 | ai:claude
pub(super) fn live_approval_only(
    root: &Path,
    change: &forge::Change,
) -> std::result::Result<Approval, String> {
    let head = change.head.as_str();
    let (candidates, policy, _) = crate::gate::approval::merge_approval_subject(
        &[root],
        root,
        change.id,
        &[],
        None,
        Some(head),
    );
    let site = crate::gate::review_carryover::CarryOverSite::read_only(root, Some(&change.base));
    approval_at(change.id, &candidates, head, &policy, &site)
}

/// [`live_approval`]'s composition: the approval gate first, then the corpus
/// gate, whose refusal wins over an approval. The corpus is not read when no
/// approval covers the head.
// trace:TASK-2238 | ai:claude
pub(super) fn approval_then_corpus(
    approval: impl FnOnce() -> std::result::Result<Approval, String>,
    corpus: impl FnOnce() -> std::result::Result<(), String>,
) -> std::result::Result<Approval, String> {
    let approval = approval()?;
    corpus()?;
    Ok(approval)
}

/// The TASK-1968 verdict-corpus gate on the head, read-only. `Err` is its
/// refusal, or the error that made the corpus unreadable.
pub(super) fn corpus_at(
    root: &Path,
    change: &forge::Change,
    ids: &[String],
) -> std::result::Result<(), String> {
    match crate::gate::merge_hold_core::corpus_gate_decision(
        root,
        change.id,
        ids,
        Some(&change.base),
        || Some(change.head.clone()),
        false,
    ) {
        Ok(crate::gate::merge_hold_core::CorpusMergeGate::Clear) => Ok(()),
        Ok(crate::gate::merge_hold_core::CorpusMergeGate::Refuse { message, .. }) => Err(message),
        Err(error) => Err(format!("{error:#}")),
    }
}

pub(super) fn live_under_review(root: &Path, change: &forge::Change) -> Option<String> {
    crate::gate::review_marker::live_description(root, change.id, Some(&change.head))
}

pub(super) fn live_hold(root: &Path, change: &forge::Change) -> Result<Option<String>> {
    hold_at(root, change.id, || {
        crate::merge_hold::label_present(root, change.id)
    })
}

/// The project's required CI checks, from `[review_watch] required_checks`
/// in `.aida/config.toml`. A check's name is the forge's, so each project
/// (and so its one forge repository) names its own; unset requires no named
/// check beyond every check on the head passing. A config that cannot be
/// read or parsed is `Err`, never "nothing required".
// trace:TASK-1945 | ai:claude (TASK-2201)
// Also the live-binary promote's required checks. trace:STORY-1689 | ai:claude
pub(crate) fn required_checks(root: &Path) -> Result<Vec<String>> {
    let path = root.join(".aida").join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let config: toml::Value =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    let Some(value) = config
        .get("review_watch")
        .and_then(|section| section.get("required_checks"))
    else {
        return Ok(Vec::new());
    };
    let names = value
        .as_array()
        .context("`[review_watch] required_checks` is not a list")?
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .context("`[review_watch] required_checks` holds a non-name")
        })
        .collect::<Result<Vec<_>>>()?;
    anyhow::ensure!(
        names.len() <= 32,
        "`[review_watch] required_checks` names more than 32 checks"
    );
    Ok(names)
}

/// The approval gate `aida pr ship` applies, decided read-only: an
/// authorized, non-author approval that covers `head` or carries over to it
/// through `site` (which must be quiet). `Err` is the gate's refusal.
pub(super) fn approval_at(
    pr: u64,
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
    head: &str,
    policy: &crate::gate::ship::ShipApprovalPolicy,
    site: &crate::gate::review_carryover::CarryOverSite<'_>,
) -> std::result::Result<Approval, String> {
    debug_assert!(site.quiet, "readiness never records a carry-over");
    let carried = match crate::gate::approval::approval_decision(
        pr,
        candidates,
        Some(head),
        policy,
        Some(site),
    )? {
        crate::gate::approval::HeadDecision::Covered(Some(_)) => None,
        crate::gate::approval::HeadDecision::Covered(None) => {
            return Err("no approval covers the head".into())
        }
        crate::gate::approval::HeadDecision::CarriedOver(proof, _) => Some(format!(
            "carried over clean merges of `{}` to the head, the PR's own diff unchanged",
            proof.base_branch()
        )),
        crate::gate::approval::HeadDecision::Stale { message, .. } => return Err(message),
    };
    let mut approval = approval_of(candidates).ok_or("no approval covers the head")?;
    approval.carried = carried;
    Ok(approval)
}

/// Any merge hold on `pr`, described: a marker of any kind (an unreadable
/// one reads as an unknown-kind hold), a marker removed without a record,
/// or the forge label, read through `label`. An unreadable label is `Err`.
pub(super) fn hold_at(
    root: &Path,
    pr: u64,
    label: impl FnOnce() -> std::result::Result<bool, String>,
) -> Result<Option<String>> {
    if let Some(record) = crate::gate::merge_hold_core::read_hold_record(root, pr) {
        return Ok(Some(format!(
            "{} hold: {}",
            format!("{:?}", record.reason_kind).to_lowercase(),
            record.detail
        )));
    }
    if let Some(reason) = crate::gate::merge_hold_core::read_hold(root, pr) {
        return Ok(Some(reason));
    }
    match label() {
        Ok(true) => Ok(Some("the merge-hold label is set on the forge".into())),
        Ok(false) => Ok(None),
        Err(error) => anyhow::bail!("merge-hold label unreadable: {error}"),
    }
}

/// The newest open approval among `candidates`, as a wake identity.
pub(super) fn approval_of(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
) -> Option<Approval> {
    let open: Vec<_> = candidates
        .iter()
        .filter(|v| v.kind.approves() && !v.is_closed())
        .cloned()
        .collect();
    let newest = crate::gate::ship::newest_approval(&open)?;
    let reviewed = newest.reviewed_sha.clone()?;
    Some(Approval {
        identity: format!(
            "{reviewed}\0{}\0{}",
            newest.recorded_by.as_deref().unwrap_or(""),
            newest.recorded_at.as_deref().unwrap_or("")
        ),
        reviewed,
        ci_info: None,
        carried: None,
    })
}
