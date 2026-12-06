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

/// True only for the canonical durable findings block written by the review
/// hand-off. Discussion that merely embeds or quotes the marker is not review
/// history and must not advance either the reviewer or rework round.
// trace:TASK-1291 | ai:codex
pub(crate) fn is_findings_block(content: &str) -> bool {
    content.starts_with(FINDINGS_BLOCK_PREFIX)
}

/// Render the review delta a rework implementer must address.
///
/// The verdict file is the durable hand-off between reviewer and rework. Older
/// files only carry `summary` + optional `comment_url`; newer files may carry
/// `findings[]` or a fuller comment body. Keep the renderer tolerant so a
/// rework session always sees the blocking review instead of silently looping.
// trace:BUG-814 | ai:codex
pub fn rework_findings_comment(
    spec_id: &str,
    review_ref: &str,
    verdict: &RecordedVerdict,
) -> Option<String> {
    rework_findings_comment_scoped(spec_id, review_ref, verdict, None)
}

/// BUG-2633: what a lane may take from the review of a change its spec does
/// not own: a promotion or integration PR, or one reviewed for several specs.
// trace:BUG-2633 | ai:claude
pub(crate) struct LaneScope {
    /// The lane spec's labels (friendly and native).
    pub labels: Vec<String>,
    /// Files changed by the spec's own commits.
    pub files: Vec<String>,
}

impl LaneScope {
    /// The lane can act on `item` alone: it cites the spec or one of its
    /// files, names no other spec and is not aimed at a pull request.
    fn owns(&self, item: &str) -> bool {
        let lower = item.to_ascii_lowercase();
        let mine = |id: &String| self.labels.iter().any(|l| l.eq_ignore_ascii_case(id));
        let cited = |l: &String| cites(&lower, &l.to_ascii_lowercase());
        let ids = crate::pr_lookup::extract_all_spec_ids(item);
        let named = self.labels.iter().any(cited) || self.files.iter().any(|f| cites(item, f));
        named && ids.iter().all(mine) && !targets_a_change(&lower)
    }
}

/// `needle` appears in `text` as a whole ID or path, case-sensitively:
/// `BUG-26` does not cite `BUG-2633`, and `src/a.rs` cites none of
/// `other/src/a.rs`, `src/a.rs.bak` and `src/A.rs`.
// trace:BUG-2633 | ai:claude
fn cites(text: &str, needle: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !needle.is_empty()
        && text.match_indices(needle).any(|(at, m)| {
            let before = text[..at].chars().next_back();
            let mut after = text[at + m.len()..].chars();
            let next = after.next();
            let extension = next == Some('.') && after.next().is_some_and(word);
            !before.is_some_and(|c| word(c) || "-/.".contains(c))
                && !next.is_some_and(|c| word(c) || "-/".contains(c))
                && !extension
        })
}

/// The lower-cased finding speaks of a pull request or a promotion (`PR #7`,
/// `#7`, `pull/7`, `promote/x`): work on a change, never on the lane's code.
// trace:BUG-2633 | ai:claude
fn targets_a_change(lower: &str) -> bool {
    let numbered = |tag: &str| {
        lower.match_indices(tag).any(|(at, m)| {
            let rest = lower[at + m.len()..].trim_start_matches([' ', '-', '#', '!']);
            !lower[..at].ends_with(|c: char| c.is_ascii_alphanumeric())
                && rest.starts_with(|c: char| c.is_ascii_digit())
        })
    };
    let mut words = "promote/|promotion|pull request|merge request|pull/".split('|');
    words.any(|w| lower.contains(w)) || ["pr", "mr", "#"].into_iter().any(numbered)
}

/// A branch as the forge names it: `refs/heads/x`, `origin/x` and
/// `refs/remotes/<remote>/x` are all `x`.
// trace:BUG-2633 | ai:claude
fn head_name(raw: &str) -> &str {
    let raw = raw.trim();
    let raw = raw.strip_prefix("refs/heads/").unwrap_or(raw);
    match raw.strip_prefix("refs/remotes/") {
        Some(rest) => rest.split_once('/').map_or("", |(_, branch)| branch),
        None => raw.strip_prefix("origin/").unwrap_or(raw),
    }
}

/// The scope to filter `verdict` (recorded for change `key`) by, or `None`
/// when the change is the spec's own and the brief stays whole. A change is
/// foreign when its reviewed head is `promote/*` or `integration`, or when
/// the gate ledger holds a review of it recorded for another spec. The head
/// is the recorded branch, else the refs at the reviewed commit; a head that
/// cannot be confirmed is treated as foreign.
// trace:BUG-2633 | ai:claude
pub(crate) fn lane_scope(
    project_root: &Path,
    key: &str,
    labels: &[String],
    verdict: &RecordedVerdict,
) -> Option<LaneScope> {
    use crate::gate::ledger::{project, store_root, ChangeKey};
    // A review recorded under the spec's own label is the spec's, whole.
    let change = ChangeKey::parse(key)?;
    use crate::phase_driver::git_capture;
    let git = |args: &[&str]| git_capture(project_root, args).unwrap_or_default();
    let sha = verdict.reviewed_sha.as_deref().unwrap_or_default().trim();
    let sha = Some(sha).filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let mut heads = verdict.reviewed_branch.clone().unwrap_or_default();
    if let Some(sha) = sha.filter(|_| heads.trim().is_empty()) {
        let refs = "for-each-ref --format=%(refname) refs/heads refs/remotes --points-at";
        heads = git(&refs.split(' ').chain([sha]).collect::<Vec<_>>());
    }
    let heads = heads.lines().map(head_name);
    let heads: Vec<&str> = heads.filter(|h| !h.is_empty() && *h != "HEAD").collect();
    let reserved = |h: &&str| *h == "integration" || h.starts_with("promote/");
    let shared = || {
        let events = project::events(&store_root(project_root).ok()?, change);
        Some(events.iter().any(|e| {
            e.verdict_record().is_some()
                && e.spec
                    .as_deref()
                    .is_some_and(|spec| !labels.iter().any(|l| l.eq_ignore_ascii_case(spec)))
        }))
    };
    if !heads.is_empty() && !heads.iter().any(reserved) && !shared().unwrap_or(false) {
        return None;
    }
    // The lane's contribution: commits the reviewed head contains whose
    // subject names this spec and no other. A multi-spec squash proves none.
    let mut files = Vec::new();
    for (label, sha) in labels.iter().filter_map(|l| Some((l, sha?))) {
        let args = "log --no-merges -i -F -n 200 --name-only --format=%x01%s --grep";
        let args: Vec<&str> = args.split(' ').chain([label.as_str(), sha]).collect();
        let log = git(&args);
        for commit in log.split('\u{1}') {
            let mut lines = commit.lines().map(str::trim);
            let ids = crate::pr_lookup::extract_all_spec_ids(lines.next().unwrap_or_default());
            let mine = |id: &String| labels.iter().any(|l| l.eq_ignore_ascii_case(id));
            if !ids.is_empty() && ids.iter().all(mine) {
                files.extend(lines.filter(|l| !l.is_empty()).map(str::to_string));
            }
        }
    }
    Some(LaneScope {
        labels: labels.to_vec(),
        files,
    })
}

/// [`rework_findings_comment`], filtered to `scope` when the verdict belongs
/// to a change the lane's spec does not own. The filtered brief names the
/// spec, never the foreign change: the lane must not take it as its target.
// trace:BUG-2633 | ai:claude
pub(crate) fn rework_findings_comment_scoped(
    spec_id: &str,
    review_ref: &str,
    verdict: &RecordedVerdict,
    scope: Option<&LaneScope>,
) -> Option<String> {
    if !verdict.kind.requires_changes() {
        return None;
    }
    let review_ref = if scope.is_some() { spec_id } else { review_ref };
    let own = |item: &String| scope.is_none_or(|s| s.owns(item));
    let mut out = format!(
        "{}{}):\nVerdict: {}",
        FINDINGS_BLOCK_PREFIX,
        review_ref,
        verdict.kind.label()
    );
    // The foreign change's commit and comment URL would point the lane at it.
    if let Some(sha) = verdict.reviewed_sha.as_deref().filter(|_| scope.is_none()) {
        out.push_str(&format!("\nReviewed commit: {}", short_sha(sha)));
    }
    if let Some(at) = verdict.recorded_at.as_deref() {
        out.push_str(&format!("\nRecorded: {at}"));
    }
    if let Some(url) = verdict.comment_url.as_deref().filter(|_| scope.is_none()) {
        out.push_str(&format!("\nReview comment: {url}"));
    }
    if scope.is_some() {
        out.push_str(&format!(
            "\nWork target: {spec_id}'s own branch and pull request. These findings come from \
             a combined review of several specs; that change is not yours to edit or push."
        ));
    }

    let mut items: Vec<String> = verdict.findings.clone();
    if items.is_empty() {
        if let Some(body) = verdict.review_comment.as_deref() {
            items.extend(
                body.lines()
                    .map(str::trim)
                    .filter(|line| {
                        !line.is_empty()
                            && !line.starts_with('|')
                            && !line.starts_with("##")
                            && !line.starts_with("**CI**")
                            && !line.starts_with("**Recommendation**")
                    })
                    .map(|line| {
                        line.trim_start_matches(['-', '*'])
                            .trim()
                            .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.')
                            .trim()
                            .to_string()
                    })
                    .filter(|line| !line.is_empty()),
            );
        }
    }
    if items.is_empty() {
        if let Some(summary) = verdict.summary.as_deref() {
            items.push(summary.to_string());
        }
    }
    let all = items.len();
    items.retain(own);
    let withheld = all - items.len();
    if items.is_empty() && scope.is_some() {
        out.push_str(&format!(
            "\nFindings: none attributable to {spec_id}. No finding of the combined review \
             cites {spec_id} or a file its commits changed. The other specs' findings are not \
             yours: do not fix them.\nContract: no change is required by this brief; punt if \
             you believe a finding of the combined review is yours."
        ));
        return Some(out);
    }
    if items.is_empty() {
        items.push(format!(
            "{} has a blocking review verdict; inspect the review comment before changing code.",
            spec_id
        ));
    }

    out.push_str("\nFindings:");
    for (idx, item) in items.iter().enumerate() {
        out.push_str(&format!("\n{}. {}", idx + 1, item));
    }
    if withheld > 0 {
        out.push_str(&format!(
            "\nWithheld: {withheld} finding(s) of the combined review that name another spec \
             or a pull request. They are not instructions for {spec_id}'s lane."
        ));
    }
    // STORY-1391: a finding that survives a round is evidence about the BRIEF,
    // not about the implementer. The wording below is load-bearing and is the
    // spec's central point: an implementer-performance framing produces the
    // escalating firmness that demonstrably failed three times, so this says
    // what to DO — establish implementability — and never says "again".
    // trace:STORY-1391 | ai:claude
    let surviving: Vec<&String> = verdict
        .surviving_findings
        .iter()
        .filter(|i| own(i))
        .collect();
    if !surviving.is_empty() {
        out.push_str("\nSurvived the previous round:");
        for item in surviving {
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
