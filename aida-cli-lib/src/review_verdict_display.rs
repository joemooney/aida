//! Review verdict display (STORY-1889, from `review_verdict.rs`): the
//! rework-findings comment, the record-outcome and notice lines, and the
//! `aida doctor` audit of non-canonical verdict bodies. These render or
//! report verdicts; none decides whether one counts, so they sit outside
//! the protected `gate/` module and read it.
// trace:STORY-1889 | ai:claude

#[allow(unused_imports)]
use crate::gate::review_verdict::*;
#[allow(unused_imports)]
use std::path::{Path, PathBuf};

// BUG-1213: every rework findings block starts with this, so the recurrence
/// guard can find the last recorded block by prefix.
// trace:BUG-1213 | ai:claude
pub(crate) const FINDINGS_BLOCK_PREFIX: &str = "REVIEW FINDINGS TO ADDRESS (";

/// Match the heading used for review handoff comments in history and round
/// counts. The prefix carries no evidence of who wrote the comment.
// trace:TASK-1291 | ai:codex
pub(crate) fn is_findings_block(content: &str) -> bool {
    content.starts_with(FINDINGS_BLOCK_PREFIX)
}

/// Render the numbered work resolved from the selected review record.
// trace:BUG-2799 | ai:codex
pub(crate) fn rework_findings_comment(
    review_ref: &str,
    direction: &crate::rework_direction::ReworkDirection,
) -> Option<String> {
    if direction.blocking.is_empty() {
        return None;
    }
    let verdict = &direction.verdict;
    let mut out = format!(
        "{}{}):\nVerdict: {}",
        FINDINGS_BLOCK_PREFIX,
        review_ref,
        verdict.kind.label()
    );
    if let Some(sha) = verdict.reviewed_sha.as_deref() {
        out.push_str(&format!("\nReviewed commit: {}", short_sha(sha)));
    }
    if let Some(at) = verdict.recorded_at.as_deref() {
        out.push_str(&format!("\nRecorded: {at}"));
    }
    if let Some(url) = verdict.comment_url.as_deref() {
        out.push_str(&format!("\nReview comment: {url}"));
    }

    out.push_str("\nFindings:");
    for (position, item) in &direction.blocking {
        out.push_str(&format!("\n{position}. {}", item.replace('\n', "\n    ")));
    }
    // trace:STORY-1391 | ai:claude
    let mut survivors = direction
        .blocking
        .iter()
        .filter(|(position, _)| verdict.surviving_positions.binary_search(position).is_ok())
        .peekable();
    if survivors.peek().is_some() {
        out.push_str("\nSurvived the previous round:");
        for (_, item) in survivors {
            out.push_str(&format!("\n- {item}"));
        }
        out.push_str(
            "\nThese were raised before and are unchanged. Restating them more firmly will not \
             help: establish whether each can be done AS WRITTEN. Supply the missing mechanism \
             (a constant, a helper, a terminating definition), split the finding into parts that \
             can be done, or say explicitly that it is blocked and why.",
        );
    }
    // trace:TASK-1190 | ai:codex
    out.push_str(
        "\nContract: produce at least one commit, or punt explicitly naming the finding you dispute; never pass through silently with no changes.",
    );
    Some(out)
}

pub(crate) fn rework_review_context(
    review_ref: &str,
    direction: &crate::rework_direction::ReworkDirection,
) -> String {
    let mut sections = Vec::new();
    if !direction.deferred.is_empty() {
        let mut deferred = String::from("Deferred — do not address");
        for (position, text) in &direction.deferred {
            deferred.push_str(&format!(
                "\n- {review_ref} #{position}: {}",
                text.replace('\n', "\n  ")
            ));
        }
        sections.push(deferred);
    }
    if direction.source.is_some()
        && direction.blocking.is_empty()
        && direction.verdict.kind.requires_changes()
    {
        sections.push(format!("{review_ref}: review still requires action. Inspect the recorded verdict before proceeding."));
    }
    if let Some(summary) = &direction.summary {
        sections.push(format!(
            "Reviewer summary (context) — {review_ref}\n> {}",
            summary.replace('\n', "\n> ")
        ));
    }
    sections.join("\n\n")
}

pub(crate) fn rework_guard_reason(
    review_ref: &str,
    direction: &crate::rework_direction::ReworkDirection,
) -> String {
    let context = rework_review_context(review_ref, direction);
    match rework_findings_comment(review_ref, direction) {
        Some(block) if !context.is_empty() => format!("{block}\n\n{context}"),
        Some(block) => block,
        None if !context.is_empty() => context,
        None => format!("blocking review: {}", direction.verdict.kind.label()),
    }
}

/// BUG-2136: the one outcome line `aida review record` prints, e.g.
/// `recorded APPROVED for BUG-7 at 0123456789ab (round 2)` or
/// `unchanged: identical APPROVED already recorded at 0123456789ab`.
// trace:BUG-2136 | ai:claude
pub(crate) fn record_outcome_line(
    outcome: &RecordOutcome,
    label: &str,
    key: &str,
    sha: Option<&str>,
) -> String {
    let sha = sha.map(short_sha).unwrap_or("unknown commit");
    match outcome {
        RecordOutcome::Recorded { round } => {
            format!("recorded {label} for {key} at {sha} (round {round})")
        }
        RecordOutcome::Unchanged => {
            format!("unchanged: identical {label} already recorded at {sha}")
        }
    }
}

/// One-line summary of a recorded verdict for read-only surfaces (the pickup
/// view). `None` when there is nothing worth showing.
pub fn verdict_notice_line(v: &RecordedVerdict) -> String {
    let mut line = v.kind.label().to_string();
    if v.kind == VerdictKind::Unknown {
        line = format!("{} ({})", line, v.raw);
    }
    if let Some(sha) = v.reviewed_sha.as_deref() {
        line.push_str(&format!(" against {}", short_sha(sha)));
    } else {
        line.push_str(" — UNVERIFIABLE (missing reviewed_sha)");
    }
    if let Some(at) = v.recorded_at.as_deref() {
        line.push_str(&format!(" ({at})"));
    }
    if let Some(s) = v
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        line.push_str(&format!(" — {s}"));
    }
    line
}

/// BUG-1505: one verdict file that does not match the canonical shape, with
/// every reason it does not. Produced by [`audit_verdict_dir`] for the
/// `aida doctor --category review-verdicts` report. Report-only: the audit
/// never rewrites a file (the gitignored store has no history to recover a
/// bad rewrite from).
// trace:BUG-1505 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonCanonicalVerdict {
    /// File name under `.aida/review-verdicts/`, or `<ledger file>#<seq>`
    /// when the key's current record is on the gate ledger.
    pub file: String,
    /// The verdict word as written (empty when absent/unreadable).
    pub raw: String,
    /// What the canonical parser reads it as.
    pub kind: VerdictKind,
    /// Human-readable reasons, one per deviation.
    pub issues: Vec<String>,
}

/// Why `body` is not a canonical verdict record. Empty = canonical. Pure, so
/// the audit's rules are unit-testable without a filesystem.
// trace:BUG-1505 | ai:claude
pub fn audit_verdict_body(body: &str) -> (String, VerdictKind, Vec<String>) {
    let mut issues = Vec::new();
    let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(body) else {
        issues.push("not a JSON object".to_string());
        return (String::new(), VerdictKind::Unknown, issues);
    };
    let raw = obj
        .get("verdict")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let kind = VerdictKind::parse(&raw);
    if raw.is_empty() {
        issues.push("no verdict".to_string());
    } else {
        match kind.canonical() {
            Some(c) if c == raw => {}
            Some(c) => issues.push(format!("verdict `{raw}` is not canonical (reads as `{c}`)")),
            None => issues.push(format!(
                "verdict `{raw}` is UNKNOWN or ambiguous — read as NOT approved; a human must decide it"
            )),
        }
    }
    for keys in [SHA_KEYS, RECORDER_KEYS, RECORDED_AT_KEYS, FINDINGS_KEYS] {
        for alias in &keys[1..] {
            if obj.contains_key(*alias) && !obj.contains_key(keys[0]) {
                issues.push(format!("legacy key `{alias}` (canonical: `{}`)", keys[0]));
            }
        }
    }
    let has_sha = !is_marked_unverifiable(&obj)
        && SHA_KEYS.iter().any(|k| {
            obj.get(*k)
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty())
        });
    if !has_sha {
        issues.push("no reviewed sha — cannot be placed against any head".to_string());
    }
    if !RECORDER_KEYS.iter().any(|k| obj.contains_key(*k)) {
        issues.push("no recorder".to_string());
    }
    (raw, kind, issues)
}

/// Audit every top-level `*.json` under `.aida/review-verdicts/` and return
/// the non-canonical ones, sorted by file name. Per-sha archives are not
/// walked — they are copies of rounds whose live file is audited here.
// trace:BUG-1505 | ai:claude
///
/// M1: each key is audited as the gates read it ([`current_verdict`]), so a
/// ledger-only record (a collected verdict) is audited too and is named by
/// its ledger location instead of a file name.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub fn audit_verdict_dir(project_root: &Path) -> Vec<NonCanonicalVerdict> {
    let mut out: Vec<NonCanonicalVerdict> = verdict_keys(project_root)
        .into_iter()
        .filter_map(|key| {
            // The file the key names as found on disk: `verdict_path`
            // uppercases, which misses a mixed-case stem (`PR-1979-advisor`).
            // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
            let path = verdict_path(project_root, "x").with_file_name(format!("{key}.json"));
            let current = current_verdict_at(&path);
            let (file, body) = match current {
                Some(CurrentVerdict {
                    body,
                    source: source @ VerdictSource::Ledger { .. },
                    ..
                }) => (source.display(), body),
                Some(current) => (path.file_name()?.to_str()?.to_string(), current.body),
                None if path.is_file() => (path.file_name()?.to_str()?.to_string(), String::new()),
                None => return None,
            };
            let (raw, kind, issues) = audit_verdict_body(&body);
            (!issues.is_empty()).then_some(NonCanonicalVerdict {
                file,
                raw,
                kind,
                issues,
            })
        })
        .collect();
    out.sort_by(|a, b| a.file.cmp(&b.file));
    out
}

#[cfg(test)]
#[path = "tests/review_verdict_display_tests.rs"]
mod review_verdict_display_tests;
