//! What a rework pickup prompt leads with (BUG-057).
//!
//! An advisor steers a relaunched lane with spec comments: rulings
//! (`Advisor ruling …`, BUG-021) and briefs (`ADVISOR BRIEF …`,
//! `ADVISOR REWORK BRIEF round N …` /
//! `REWORK BRIEF …`). The newest brief written after the last review verdict
//! supersedes the older verdict's findings. The newest advisor brief or
//! ruling leads; earlier advisor direction is labelled superseded background.
//! A brief recorded before the last verdict is shown as context that defers
//! to the newer findings. Before this, a lane re-ran the old
//! verdict's work and skipped the merge-only brief. A rework PR that
//! conflicts with main gets a "resolve conflicts first" task above
//! everything else. A brief file delivered with the launch leads instead of
//! any comment, whatever their dates (BUG-2918).
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude

use crate::{forge::ChangeState, gate::ledger::ChangeKey};
use chrono::{DateTime, Utc};
use std::ops::Range;

/// The first non-empty line of a comment, lowercased, with leading markdown
/// emphasis / heading / bracket characters stripped.
pub(crate) fn lead_line(content: &str) -> String {
    content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .trim_start_matches(['#', '*', '_', '[', ' '])
        .to_ascii_lowercase()
}

/// Whether a comment is an advisor brief: its first line starts with
/// `Advisor brief`, `Advisor rework brief` or `Rework brief` (any case,
/// after markdown heading / emphasis). `ADVISOR REWORK BRIEF round N` is
/// the header the advisor actually writes. Timestamped `ADVISOR` comments
/// also participate; explicitly tagged rulings retain their ruling semantics.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
pub(crate) fn is_brief_comment(content: &str) -> bool {
    let first = lead_line(content);
    // Timestamped ADVISOR corrections are also direction, even without a
    // formal BRIEF heading. Keep a word boundary to exclude unrelated prose.
    // trace:BUG-2603 | ai:codex
    if first == "advisor" || first.starts_with("advisor ") || first.starts_with("advisor:") {
        return !crate::queue_cmd::is_ruling_comment(content);
    }
    ["advisor brief", "advisor rework brief", "rework brief"]
        .iter()
        .any(|p| first.starts_with(p))
}

/// Every comment on the spec, replies included.
fn flatten(comments: &[aida_core::Comment]) -> Vec<&aida_core::Comment> {
    fn walk<'a>(comments: &'a [aida_core::Comment], out: &mut Vec<&'a aida_core::Comment>) {
        for c in comments {
            out.push(c);
            walk(&c.replies, out);
        }
    }
    let mut all = Vec::new();
    walk(comments, &mut all);
    all
}

/// The newest comment (replies included) whose content matches `pred`.
pub(crate) fn latest_matching(
    comments: &[aida_core::Comment],
    pred: fn(&str) -> bool,
) -> Option<&aida_core::Comment> {
    flatten(comments)
        .into_iter()
        .filter(|c| pred(&c.content))
        .max_by_key(|c| c.created_at)
}

/// The verdict time a findings block carries on its `Recorded:` line.
fn parse_recorded_line(findings: &str) -> Option<DateTime<Utc>> {
    let raw = findings
        .lines()
        .find_map(|l| l.trim().strip_prefix("Recorded:"))?
        .trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(raw) {
        return Some(t.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(t) = chrono::NaiveDateTime::parse_from_str(raw.trim_end_matches(" UTC"), fmt) {
            return Some(t.and_utc());
        }
    }
    None
}

/// When the last review verdict landed: the live findings block's
/// `Recorded:` time. Only when the block has no usable `Recorded:` line does
/// the newest findings block recorded as a spec comment stand in. That
/// comment uses its own `Recorded:` time when available, otherwise its creation
/// time. It is written by `aida queue rework`, usually after the advisor's
/// brief, so it must never push the cut-off past a real `Recorded:` time.
/// `None` when neither gives a time.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
// trace:BUG-2509 | ai:codex
pub(crate) fn last_verdict_at(
    findings: Option<&str>,
    comments: &[aida_core::Comment],
) -> Option<DateTime<Utc>> {
    findings.and_then(parse_recorded_line).or_else(|| {
        flatten(comments)
            .into_iter()
            .filter(|c| crate::review_verdict_display::is_findings_block(&c.content))
            .map(|c| parse_recorded_line(&c.content).unwrap_or(c.created_at))
            .max()
    })
}

/// How the newest brief stands against the review findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BriefStanding {
    /// Written after the last verdict: the brief is the task and the
    /// verdict's findings become superseded context.
    SupersedesVerdict,
    /// No review findings are open: the brief is binding direction.
    Binding,
    /// Recorded before the last verdict (or the verdict has no known time):
    /// context only; the newer findings stay the task.
    PredatesVerdict,
}

/// The advisor direction a rework pickup leads with: the newest brief and
/// the newest ruling. Their timestamps determine which leads; the older
/// comment remains visible only as superseded background. Brief standing
/// against review findings is resolved independently of advisor ordering.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AdvisorDirection<'a> {
    pub brief: Option<(&'a aida_core::Comment, BriefStanding)>,
    pub ruling: Option<&'a aida_core::Comment>,
}

impl AdvisorDirection<'_> {
    /// Whether the brief replaces the verdict's findings as the task.
    pub(crate) fn supersedes_verdict(&self) -> bool {
        matches!(self.brief, Some((_, BriefStanding::SupersedesVerdict)))
    }
}

/// Resolve the spec's advisor direction against the live review findings.
/// A verdict with no known time is treated as current: the findings stay
/// authoritative and any brief is context.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
pub(crate) fn resolve_direction<'a>(
    comments: &'a [aida_core::Comment],
    review_findings: Option<&str>,
) -> AdvisorDirection<'a> {
    let ruling = latest_matching(comments, crate::queue_cmd::is_ruling_comment);
    let brief = latest_matching(comments, is_brief_comment).map(|b| {
        // trace:BUG-2509 | ai:codex
        let verdict_at = last_verdict_at(review_findings, comments);
        let standing = if review_findings.is_none() && verdict_at.is_none() {
            BriefStanding::Binding
        } else {
            match verdict_at {
                Some(at) if b.created_at > at => BriefStanding::SupersedesVerdict,
                _ => BriefStanding::PredatesVerdict,
            }
        };
        (b, standing)
    });
    AdvisorDirection { brief, ruling }
}

/// A rework PR whose branch does not merge cleanly into main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MainConflict {
    pub pr: u64,
    pub base: String,
    pub files: Vec<String>,
}

/// How long the best-effort conflict-forecast fetch may run.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
const CONFLICT_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Forecast whether the rework PR's branch merges cleanly into its actual
/// base branch. Fetches both first, then runs `git merge-tree` without touching
/// any worktree. A clean or unknown result, or a fetch that failed or timed
/// out, returns `None`.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
pub(crate) fn detect_main_conflict(
    project_root: &std::path::Path,
    pr: u64,
    head_branch: &str,
) -> Option<MainConflict> {
    // trace:BUG-2603 | ai:codex
    let base = format!(
        "origin/{}",
        crate::seat_clone::rework_base_branch(project_root, pr, head_branch).ok()?
    );
    detect_base_conflict(project_root, pr, head_branch, &base)
}

fn detect_base_conflict(
    project_root: &std::path::Path,
    pr: u64,
    head_branch: &str,
    base: &str,
) -> Option<MainConflict> {
    let base_name = base.strip_prefix("origin/").unwrap_or(&base).to_string();
    // Never prompt for credentials: with no terminal a prompt would hang the
    // launch (or a test) instead of failing the best-effort fetch. Stored
    // remote credentials are routed off argv like every other remote call.
    // The forecast is best-effort, so a stalled connection must not block
    // the launch either: the fetch is bounded. A failed or timed-out fetch
    // skips the forecast: merge-tree on stale refs could report a conflict
    // already fixed on the remote, or miss a new one.
    let mut fetch = aida_core::git_ops::host_remote_git_command(project_root, "origin");
    fetch
        .args(["fetch", "--quiet", "origin", "--"])
        .arg(&base_name)
        .arg(head_branch)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    match crate::command_output_with_timeout_detail(fetch, CONFLICT_FETCH_TIMEOUT) {
        crate::BoundedCommandOutput::Completed(out) if out.status.success() => {}
        _ => return None,
    }
    let head = format!("origin/{head_branch}");
    match crate::worktree_gc::forecast_rebase_onto(project_root, &base, &head) {
        crate::integrate::RebaseForecast::Conflict(files) => Some(MainConflict {
            pr,
            base: base_name,
            files,
        }),
        _ => None,
    }
}

/// The "resolve conflicts with main first" task.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
pub(crate) fn conflict_task(conflict: &MainConflict) -> String {
    let files = if conflict.files.is_empty() {
        String::new()
    } else {
        format!(" (conflicting files: {})", conflict.files.join(", "))
    };
    format!(
        "FIRST TASK — resolve conflicts with {base} first: PR #{pr} conflicts with \
         {base}{files}. Run `git fetch origin {base} && git merge origin/{base}`, resolve \
         every conflict, commit the merge, and push before any other work. The PR cannot \
         merge until this is done.",
        base = conflict.base,
        pr = conflict.pr,
    )
}

/// The paths come from the shared host journal, after the merge was retained.
// trace:STORY-2710 | ai:codex
// trace:BUG-2679 | ai:codex
pub(crate) fn host_conflict_task(conflict: &MainConflict, host_publishes: bool) -> String {
    let finish = if host_publishes {
        "Edit only working-tree files. Leave Git metadata read-only and declare Refs-only \
         publication with aida ship. The host stages, commits and publishes the resolved merge \
         after a successful exit."
    } else {
        "Stage the resolved files and commit the merge before ending your turn, then ship it \
         through the normal rework workflow. Check that MERGE_HEAD is gone after committing."
    };
    format!(
        "FIRST TASK — resolve the host-staged merge for PR #{} (conflicting files: {}). \
         Use the existing merge. Remove every opening and closing conflict marker in the \
         host-recorded paths. {finish} If you cannot finish, or if the repair overlaps behavior \
         or is ambiguous, explicitly run aida punt before ending your turn and name the unresolved files \
         and the blocker.",
        conflict.pr,
        conflict.files.join(", ")
    )
}

// trace:BUG-2679 | ai:codex
#[test]
fn bug_2679_host_conflict_contract_distinguishes_git_ownership() {
    let conflict = MainConflict {
        pr: 42,
        base: "main".into(),
        files: vec!["one.rs".into(), "two.rs".into()],
    };
    let self_publish = host_conflict_task(&conflict, false);
    let host_publish = host_conflict_task(&conflict, true);
    assert!(self_publish.contains("commit the merge before ending your turn"));
    assert!(host_publish.contains("Leave Git metadata read-only"));
    assert!(host_publish.contains("host stages, commits and publishes"));
    for prompt in [self_publish, host_publish] {
        assert!(prompt.contains("one.rs, two.rs"));
        assert!(prompt.contains("explicitly run aida punt"));
        assert!(prompt.contains("name the unresolved files"));
    }
}

// trace:TASK-4399 | ai:codex
fn truncate_chars(text: &str, max: usize) -> (&str, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => (&text[..end], true),
        None => (text, false),
    }
}

// trace:TASK-4399 | ai:codex
fn comment_block(label: &str, comment: &aida_core::Comment, scope: &str, clip: bool) -> String {
    let body = comment.content.trim();
    let (body, truncated) = if clip {
        truncate_chars(body, 4000)
    } else {
        (body, false)
    };
    let note = if truncated {
        "\n[direction truncated]"
    } else {
        ""
    };
    format!(
        "{label} ({} by {}) — {scope}:\n{body}{note}",
        comment.created_at.format("%Y-%m-%d %H:%M UTC"),
        comment.author,
    )
}

/// The brief, worded for how it stands against the findings.
fn brief_block(brief: &aida_core::Comment, standing: BriefStanding) -> String {
    let scope = match standing {
        BriefStanding::SupersedesVerdict => {
            "the newest advisor brief, written after the last review verdict. This is your \
             task; it supersedes the older review findings below and the spec description \
             where they differ"
        }
        BriefStanding::Binding => {
            "binding; where it differs from the spec description, the brief wins"
        }
        BriefStanding::PredatesVerdict => {
            "OLDER CONTEXT, recorded before the latest review verdict. The review findings \
             above are the current task; where this brief differs from them, the findings win"
        }
    };
    comment_block("ADVISOR BRIEF", brief, scope, false)
}

fn ruling_block(ruling: &aida_core::Comment) -> String {
    comment_block(
        "ADVISOR RULING",
        ruling,
        "binding; where it differs from the spec description, the ruling wins",
        false,
    )
}

/// Earlier advisor direction retains its history without granting it task authority.
// trace:BUG-2489 | ai:codex
fn superseded_direction_block(label: &str, comment: &aida_core::Comment) -> String {
    comment_block(
        label,
        comment,
        "EARLIER DIRECTION, superseded by the newer advisor direction above. Background \
         only; do not act on it where it differs from that direction",
        label == "ADVISOR RULING",
    )
}

/// Older review findings, shown for context only.
fn superseded_block(findings: &str) -> String {
    format!(
        "SUPERSEDED CONTEXT — older review verdict, superseded by a later advisor brief. \
         Follow the current advisor direction above where it differs from these findings:\n{}",
        findings.trim()
    )
}

/// Lead with a conflict with main, then the newest advisor direction.
/// Older advisor direction is superseded background below the pickup body.
/// A pre-verdict brief still defers to the findings and follows the body;
/// a post-verdict brief still supersedes the findings even if a later ruling
/// supersedes that brief. The final skill line stays last.
/// Agent gates have a stricter verdict contract and get the prompt as-is.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
// trace:BUG-2489 | ai:codex
pub(crate) fn lead_rework_prompt(
    prompt: String,
    direction: &AdvisorDirection<'_>,
    superseded_findings: Option<&str>,
    conflict: Option<&MainConflict>,
    cuts: &mut PromptCuts,
) -> String {
    if std::env::var("AIDA_AGENT_GATE_NAME").is_ok() {
        return prompt;
    }
    let mut blocks = Vec::new();
    if let Some(c) = conflict {
        blocks.push(conflict_task(c));
    }
    let mut background = Vec::new();
    // Equal timestamps prefer the ruling deterministically; never emit two
    // binding advisor blocks for one pickup.
    let ruling_leads = match (direction.brief, direction.ruling) {
        (Some((brief, _)), Some(ruling)) => ruling.created_at >= brief.created_at,
        (None, Some(_)) => true,
        _ => false,
    };
    if ruling_leads {
        blocks.push(ruling_block(direction.ruling.unwrap()));
    }
    if let Some((brief, standing)) = direction.brief {
        if ruling_leads {
            background.push(superseded_direction_block("ADVISOR BRIEF", brief));
        } else if standing == BriefStanding::PredatesVerdict {
            background.push(brief_block(brief, standing));
        } else {
            blocks.push(brief_block(brief, standing));
        }
    }
    if !ruling_leads {
        if let Some(ruling) = direction.ruling {
            background.push(superseded_direction_block("ADVISOR RULING", ruling));
        }
    }
    let mut prompt = prompt;
    for block in background {
        prompt = append_before_skill_line(prompt, &block, cuts);
    }
    let start = blocks.iter().map(|block| block.len() + 2).sum();
    if let Some(f) = superseded_findings.filter(|_| direction.supersedes_verdict()) {
        blocks.push(superseded_block(f));
    }
    let end = blocks.iter().map(|block| block.len() + 2).sum();
    cuts.shift(0, end);
    cuts.history.push(start..end);
    blocks.push(prompt);
    blocks.join("\n\n")
}

/// Insert history before the final skill line and record the inserted bytes.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 TASK-4399 | ai:codex
fn append_before_skill_line(prompt: String, block: &str, cuts: &mut PromptCuts) -> String {
    let trimmed = prompt.trim_end();
    let (at, result) = match trimmed.rsplit_once('\n') {
        Some((body, last))
            if last.trim_start().starts_with("/aida-")
                && !cuts
                    .history
                    .iter()
                    .any(|range| range.contains(&(trimmed.len() - last.len()))) =>
        {
            let body = body.trim_end();
            (body.len(), format!("{body}\n\n{block}\n\n{last}"))
        }
        _ if trimmed.trim_start().starts_with("/aida-") => (0, format!("{block}\n\n{trimmed}")),
        _ => (trimmed.len(), format!("{trimmed}\n\n{block}")),
    };
    let len = block.len() + 2;
    cuts.shift(at, len);
    cuts.history.push(at..at + len);
    result
}

// trace:TASK-4399 | ai:codex
const PICKUP_PROMPT_BYTES: usize = 112 * 1024;

#[derive(Clone, Default)]
pub(crate) struct PromptCuts {
    description: Range<usize>,
    history: Vec<Range<usize>>,
}

impl PromptCuts {
    // trace:TASK-4399 | ai:codex
    pub(crate) fn shift(&mut self, at: usize, bytes: usize) {
        for range in self
            .history
            .iter_mut()
            .chain(std::iter::once(&mut self.description))
        {
            if range.start >= at {
                range.start += bytes;
                range.end += bytes;
            }
        }
    }

    // trace:TASK-4399 | ai:codex
    pub(crate) fn finish(mut self, prompt: &mut String) -> anyhow::Result<()> {
        if prompt.len() > PICKUP_PROMPT_BYTES {
            prompt.replace_range(self.description.clone(), "");
            // Description precedes any historical text.
            let removed = self.description.len();
            self.history.sort_unstable_by(|a, b| b.start.cmp(&a.start));
            for range in self.history.into_iter().filter(|r| !r.is_empty()) {
                if prompt.len() <= PICKUP_PROMPT_BYTES {
                    break;
                }
                prompt.replace_range(range.start - removed..range.end - removed, "");
            }
        }
        anyhow::ensure!(
            prompt.len() <= PICKUP_PROMPT_BYTES,
            "required pickup text exceeds {PICKUP_PROMPT_BYTES} bytes; shorten the binding direction or active findings and retry"
        );
        // Linux argv permits every byte in a UTF-8 string except NUL.
        if prompt.contains('\0') {
            *prompt = prompt.replace('\0', "?");
        }
        Ok(())
    }
}

/// Distinguish absent evidence from a review that authoritatively cleared findings.
// trace:BUG-2509 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReviewResult<T> {
    Available(T),
    ClearedByApproval,
    Unavailable,
}

impl ReviewResult<String> {
    pub(crate) fn as_deref(&self) -> ReviewResult<&str> {
        match self {
            Self::Available(value) => ReviewResult::Available(value.as_str()),
            Self::ClearedByApproval => ReviewResult::ClearedByApproval,
            Self::Unavailable => ReviewResult::Unavailable,
        }
    }

    pub(crate) fn findings(&self) -> Option<&str> {
        match self {
            Self::Available(value) => Some(value),
            _ => None,
        }
    }
}

fn findings_change(block: &str) -> Option<ChangeKey> {
    let header = block.lines().next()?.strip_suffix("):")?;
    let header = header.strip_prefix(crate::review_verdict_display::FINDINGS_BLOCK_PREFIX)?;
    let (kind @ ("PR" | "MR"), number) = header.split_once(" #")? else {
        return None;
    };
    ChangeKey::parse(&format!("{kind}-{number}")).filter(|key| key.number > 0)
}

// trace:BUG-2891 | ai:codex
fn durable_findings<'a>(
    inputs: &PickupInputs<'a>,
    history: &mut Vec<String>,
    finished: &mut std::collections::HashSet<ChangeKey>,
) -> Option<&'a aida_core::Comment> {
    let mut findings = flatten(inputs.spec_comments);
    findings.retain(|c| crate::review_verdict_display::is_findings_block(&c.content));
    findings.sort_by_key(|c| c.created_at);
    findings.into_iter().rev().find(|comment| {
        let Some(key) = findings_change(&comment.content) else {
            return true;
        };
        if !finished.insert(key) {
            return false;
        }
        let state = (finished.len() <= 5)
            .then(|| (inputs.change_state)(key))
            .flatten();
        if state == Some(ChangeState::Open)
            || (state.is_none() && inputs.selected_change == Some(key))
        {
            finished.remove(&key);
            return true;
        }
        let id = key.as_key().replacen('-', " #", 1);
        let mut notice = format!("Findings from {id} are history, not your task.");
        if state.is_none() {
            notice.push_str(" The change state could not be read.");
        }
        history.push(notice);
        false
    })
}

// Only history loses its round and verdict time; replies stay, including
// advisor direction. trace:BUG-2891 | ai:claude
fn omit_history(
    comments: &mut [aida_core::Comment],
    finished: &std::collections::HashSet<ChangeKey>,
) {
    for comment in comments {
        if findings_change(&comment.content).is_some_and(|key| finished.contains(&key)) {
            comment.content.clear();
        }
        omit_history(&mut comment.replies, finished);
    }
}

/// Everything the queue-work pickup prompt is built from, gathered by
/// `handle_queue_work`.
pub(crate) struct PickupInputs<'a> {
    pub plan: &'a crate::queue_cmd::QueueWorkPlan,
    pub role: &'a str,
    pub plan_only: bool,
    pub guided: bool,
    /// Local review evidence; only Unavailable permits durable-comment fallback.
    pub review_findings: ReviewResult<&'a str>,
    pub selected_change: Option<ChangeKey>,
    pub change_state: &'a dyn Fn(ChangeKey) -> Option<ChangeState>,
    /// The spec's comments (replies included in the tree).
    pub spec_comments: &'a [aida_core::Comment],
    pub spec: Option<&'a aida_core::Requirement>,
    /// The rework PR's conflict with main, if any.
    pub conflict: Option<&'a MainConflict>,
    /// The PR head's failing CI tests (BUG-2380), when the spec is in rework.
    /// It sits on top of the base prompt, below the advisor leads.
    pub ci_failures: Option<&'a str>,
    /// A brief file is delivered with this launch and leads the final prompt
    /// (`brief::lead_with_pickup_briefs`), so no spec comment is binding.
    pub brief_leads: bool,
}

impl PickupInputs<'_> {
    fn implementer_item(&self) -> bool {
        !self.role.eq_ignore_ascii_case("reviewer")
            && !self.plan_only
            && !self.guided
            && self.plan.mode == crate::queue_cmd::QueueWorkMode::Item
    }
}

// trace:TASK-4399 | ai:codex
pub(crate) fn assemble_stored_pickup_prompt(
    storage: &aida_core::Storage,
    inputs: PickupInputs<'_>,
) -> (String, Option<PromptCuts>) {
    let store = (matches!(inputs.review_findings, ReviewResult::Available(_))
        || inputs.implementer_item())
    .then(|| storage.load().ok())
    .flatten();
    let id = inputs
        .plan
        .entries
        .first()
        .map_or(inputs.plan.anchor_display.as_str(), |e| &e.spec_id);
    let spec = store.as_ref().and_then(|store| {
        store
            .requirements
            .iter()
            .find(|req| crate::queue_cmd::spec_matches(req, id))
    });
    assemble_pickup_prompt(&PickupInputs {
        spec,
        spec_comments: spec.map_or(&[], |req| req.comments.as_slice()),
        ..inputs
    })
}

// trace:TASK-4399 | ai:codex
fn description_block(spec: &aida_core::Requirement) -> Option<String> {
    let (body, truncated) = truncate_chars(spec.description.trim(), 8000);
    if truncated {
        Some(format!(
            "SPEC DESCRIPTION\n{body}\n[description truncated; run aida show {}]",
            spec.friendly_id()
        ))
    } else {
        (!body.is_empty()).then(|| format!("SPEC DESCRIPTION\n{body}"))
    }
}

/// The newest advisor comment and the review findings under a delivered brief
/// file: dated background, whether older or newer than the brief.
// trace:BUG-2918 | ai:claude
fn brief_file_background(
    direction: &AdvisorDirection<'_>,
    findings: Option<&str>,
    comments: &[aida_core::Comment],
) -> Option<String> {
    let brief = direction.brief.map(|(c, _)| ("ADVISOR BRIEF COMMENT", c));
    let ruling = direction.ruling.map(|c| ("ADVISOR RULING", c));
    // As without a brief file, equal timestamps prefer the ruling.
    let newest = brief
        .into_iter()
        .chain(ruling)
        .max_by_key(|(_, c)| c.created_at);
    let mut blocks: Vec<String> = newest
        .map(|(label, c)| comment_block(label, c, "background", label == "ADVISOR RULING"))
        .into_iter()
        .collect();
    if let Some(f) = findings {
        let date = last_verdict_at(findings, comments).map_or_else(
            || "date not recorded".to_string(),
            |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
        );
        blocks.push(format!(
            "REVIEW VERDICT ({date}) — background:\n{}",
            f.trim()
        ));
    }
    (!blocks.is_empty()).then(|| {
        format!(
            "OTHER DIRECTION ON THE SPEC — background only. Where it differs from the brief \
             file that leads this prompt, the brief wins.\n\n{}",
            blocks.join("\n\n")
        )
    })
}

/// Assemble the queue-work pickup prompt: the base prompt (with the
/// findings as the authoritative round unless a newer brief supersedes
/// them), led by the advisor direction and any conflict with main for an
/// implementer item pickup.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
// trace:TASK-4399 | ai:codex
pub(crate) fn assemble_pickup_prompt(inputs: &PickupInputs<'_>) -> (String, Option<PromptCuts>) {
    let mut cuts = PromptCuts::default();
    // Remote lanes may have no host gate ledger. Keep the durable hand-off
    // visible as well as using it to order advisor direction.
    // trace:BUG-2509 | ai:codex
    let mut history = Vec::new();
    let mut eligible;
    let mut comments = inputs.spec_comments;
    let review_findings = match inputs.review_findings {
        ReviewResult::Available(findings) => Some(findings),
        ReviewResult::ClearedByApproval => None,
        ReviewResult::Unavailable => {
            let mut finished = Default::default();
            let durable = durable_findings(inputs, &mut history, &mut finished);
            if !finished.is_empty() {
                eligible = comments.to_vec();
                omit_history(&mut eligible, &finished);
                comments = &eligible;
            }
            durable.map(|c| c.content.as_str())
        }
    };
    let implementer_item = inputs.implementer_item();
    // Agent gates keep the findings in the base prompt: they get no lead.
    let gate = std::env::var("AIDA_AGENT_GATE_NAME").is_ok();
    let direction = if implementer_item && !gate {
        let mut direction = resolve_direction(comments, review_findings);
        // A local clearance also retires the historical verdict timestamp.
        if matches!(inputs.review_findings, ReviewResult::ClearedByApproval) {
            if let Some((_, standing)) = &mut direction.brief {
                *standing = BriefStanding::Binding;
            }
        }
        direction
    } else {
        AdvisorDirection::default()
    };
    // trace:BUG-2918 | ai:claude
    let brief_leads = inputs.brief_leads && !gate;
    let background = brief_leads
        .then(|| brief_file_background(&direction, review_findings, comments))
        .flatten();
    let direction = if brief_leads {
        AdvisorDirection::default()
    } else {
        direction
    };
    let supersedes = direction.supersedes_verdict();
    let prompt = crate::queue_cmd::derive_rework_queue_work_prompt(
        inputs.plan,
        inputs.role,
        inputs.plan_only,
        inputs.guided,
        review_findings.filter(|_| !supersedes && !brief_leads),
        if review_findings.is_some() {
            comments
        } else {
            &[]
        },
    );
    // trace:BUG-2380 | ai:claude
    let prompt = match inputs.ci_failures {
        Some(section) => format!("{}\n\n{prompt}", section.trim_end()),
        None => prompt,
    };
    let mut prompt = if implementer_item {
        lead_rework_prompt(
            prompt,
            &direction,
            review_findings.filter(|_| supersedes),
            inputs.conflict,
            &mut cuts,
        )
    } else {
        prompt
    };
    if let Some(block) = background {
        prompt = append_before_skill_line(prompt, &block, &mut cuts);
    }
    if !history.is_empty() {
        prompt = append_before_skill_line(prompt, &history.join("\n"), &mut cuts);
    }
    // trace:TASK-4399 | ai:codex
    let prompt = if let Some(description) = inputs
        .spec
        .filter(|_| implementer_item && !gate)
        .and_then(description_block)
    {
        // Keep the conflict task or a leading skill invocation at the front.
        let offset = match inputs.conflict {
            Some(conflict) => conflict_task(conflict).len(),
            None if prompt.starts_with("/aida-") => prompt.lines().next().unwrap_or_default().len(),
            None => 0,
        };
        let text = if offset == 0 {
            format!("{description}\n\n")
        } else {
            format!("\n\n{description}")
        };
        cuts.shift(offset, text.len());
        cuts.description = offset..offset + text.len();
        prompt.insert_str(offset, &text);
        prompt
    } else {
        prompt
    };
    // Preserve leading slash invocations for native expansion and skill inlining.
    // Append after assembly so existing rework context ordering is unchanged.
    // trace:STORY-2630 | ai:codex
    (
        format!(
            "{prompt}\n\n{}",
            include_str!("../../aida-core/templates/dispatch/code-navigation.md").trim()
        ),
        (implementer_item && !gate).then_some(cuts),
    )
}

#[cfg(test)]
#[path = "tests/rework_direction_tests.rs"]
mod tests;
