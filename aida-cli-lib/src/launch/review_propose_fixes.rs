// trace:STORY-3120 | ai:antigravity
//! Shared confined fix-proposal pass (`aida review prepare --run-review --propose-fixes`
//! and `aida review propose-fixes --sarif <PATH>`).
//!
//! Runs strictly AFTER Pass-1/Pass-2 confirm findings (or on confirmed findings loaded
//! from an existing SARIF 2.1.0 file), through the same hardened zero-tool `RunnerCall`
//! sandbox, and deterministically validates/anchors every proposed replacement snippet
//! against pinned git-tracked file contents before accepting it.

use super::review_runner::RunnerCall;
use aida_core::review_engine::{
    apply_proposed_fixes_to_findings, parse_proposed_fixes_json, severity_rank, RawReviewFinding,
    RejectedFixProposal,
};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

const MAX_FINDINGS_PER_CHUNK: usize = 8;
const MAX_CHUNK_CONTEXT_BYTES: usize = 48 * 1024;
const FULL_FILE_LIMIT_BYTES: usize = 32 * 1024;
const WINDOW_CONTEXT_LINES: usize = 40;

const PROPOSE_FIXES_HEAD: &str = "You are proposing minimal, surgical code fixes for confirmed code-review findings. \
For each numbered finding below, inspect the numbered file context and propose a drop-in replacement \
ONLY when the fix is unambiguous, safe, and self-contained from the code shown. \
Rules: \
(1) `existing_code` MUST be exact, verbatim contiguous lines copied from the shown file (without line-number prefixes) that your fix replaces. \
(2) `replacement_code` MUST be the exact drop-in replacement lines preserving indentation, syntax, and surrounding formatting. \
(3) Keep every change minimal and strictly scoped to the finding—do NOT refactor unrelated code, invent unseen helper functions/imports, or guess external APIs not visible in the context. \
(4) If a finding cannot be safely fixed from the shown context alone (for example, it requires a cross-repo migration or external config change), OMIT that finding from `fixes`. \
Reply with JSON only: \
{\"fixes\":[{\"index\":<n>,\"existing_code\":\"...\",\"replacement_code\":\"...\",\"explanation\":\"...\"}]}\n\n";

/// Summary of the post-Challenger (or post-hoc SARIF) fix-proposal pass.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ProposeFixesSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub min_severity: String,
    pub eligible: usize,
    pub attempted: usize,
    pub applied: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<RejectedFixProposal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    pub elapsed_ms: u64,
    pub prompt_bytes: usize,
    pub response_bytes: usize,
}

/// Normalize and validate a minimum severity threshold (`low`, `medium`, `high`, `critical`).
// trace:STORY-3120 | ai:antigravity
pub(crate) fn normalize_fix_min_severity(raw: &str) -> Result<String> {
    let norm = raw.trim().to_ascii_lowercase();
    if severity_rank(&norm).is_none() {
        bail!(
            "invalid minimum severity `{raw}`: expected one of `low`, `medium`, `high`, `critical`"
        );
    }
    Ok(norm)
}

/// Select 1-based indices of confirmed findings that meet `min_severity` and optional `only_indices`.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn select_eligible_finding_indices(
    findings: &[RawReviewFinding],
    min_severity: &str,
    only_indices: Option<&BTreeSet<usize>>,
) -> Result<Vec<usize>> {
    let min_rank = severity_rank(min_severity).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid minimum severity `{min_severity}`: expected one of `low`, `medium`, `high`, `critical`"
        )
    })?;
    if let Some(indices) = only_indices {
        for &idx in indices {
            if idx == 0 || idx > findings.len() {
                bail!(
                    "--finding index {idx} is out of range (SARIF has {} confirmed finding(s))",
                    findings.len()
                );
            }
        }
    }
    let mut selected = Vec::new();
    for (pos, f) in findings.iter().enumerate() {
        let one_based = pos + 1;
        if let Some(indices) = only_indices {
            if !indices.contains(&one_based) {
                continue;
            }
            // Explicit `--finding` selection overrides `--min-severity` so operators
            // can target a specific Medium/Low finding without also passing `--min-severity low`.
            selected.push(one_based);
            continue;
        }
        let rank = severity_rank(&f.severity).unwrap_or(2);
        if rank >= min_rank {
            selected.push(one_based);
        }
    }
    Ok(selected)
}

/// Format numbered lines around the requested spans (or the full file when small).
fn render_file_context_for_findings(content: &str, spans: &[(usize, usize)]) -> String {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    if content.len() <= FULL_FILE_LIMIT_BYTES {
        let mut out = String::with_capacity(content.len() + lines.len() * 8);
        for (idx, line) in lines.iter().enumerate() {
            out.push_str(&format!("{:>5}: {line}\n", idx + 1));
        }
        return out;
    }

    // Merge ±WINDOW_CONTEXT_LINES windows around all finding spans in this file.
    let mut intervals: Vec<(usize, usize)> = spans
        .iter()
        .map(|&(s, e)| {
            let lo = s.saturating_sub(WINDOW_CONTEXT_LINES).max(1);
            // trace:TASK-4281 | ai:codex
            let hi = e.saturating_add(WINDOW_CONTEXT_LINES).min(lines.len());
            (lo, hi.max(lo))
        })
        .collect();
    if intervals.is_empty() {
        intervals.push((1, lines.len().min(WINDOW_CONTEXT_LINES * 2)));
    }
    intervals.sort_by_key(|&(lo, hi)| (lo, hi));
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (lo, hi) in intervals {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1.saturating_add(3) {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }

    let mut out = String::new();
    for (idx, (lo, hi)) in merged.iter().enumerate() {
        if idx > 0 {
            out.push_str("  ...\n");
        }
        for ln in *lo..=*hi {
            if let Some(line) = lines.get(ln - 1) {
                out.push_str(&format!("{ln:>5}: {line}\n"));
            }
        }
    }
    out
}

/// Build the confined fix-proposal prompt for one chunk of numbered findings.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn build_propose_fixes_prompt(
    findings: &[RawReviewFinding],
    chunk_indices: &[usize],
    file_contents: &BTreeMap<String, String>,
) -> String {
    let mut prompt = String::from(PROPOSE_FIXES_HEAD);
    prompt.push_str("## Confirmed Findings\n\n");

    let mut spans_by_file: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
    for &one_based in chunk_indices {
        let f = &findings[one_based - 1];
        let (start, end) = match &f.resolved_span {
            Some(span) => (span.start_line, span.end_line),
            None => (
                f.start_line.unwrap_or(1),
                f.end_line.unwrap_or(f.start_line.unwrap_or(1)),
            ),
        };
        spans_by_file
            .entry(f.path.as_str())
            .or_default()
            .push((start, end));

        prompt.push_str(&format!(
            "{one_based}. [{}] ({}) `{}` L{}-L{}: {}\n",
            f.severity, f.category, f.path, start, end, f.message
        ));
        if let Some(existing) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
            prompt.push_str("   Quoted snippet:\n```\n");
            prompt.push_str(existing.trim_end());
            prompt.push_str("\n```\n");
        }
    }

    prompt.push_str("\n## Target File Context (1-based line numbers)\n\n");
    for (path, spans) in spans_by_file {
        if let Some(content) = file_contents.get(path) {
            prompt.push_str(&format!("### File: `{path}`\n```\n"));
            prompt.push_str(&render_file_context_for_findings(content, &spans));
            prompt.push_str("```\n\n");
        }
    }
    prompt
}

/// Partition eligible 1-based finding indices into bounded chunks so each runner call stays
/// within both count and byte budgets.
fn chunk_finding_indices(
    findings: &[RawReviewFinding],
    eligible: &[usize],
    file_contents: &BTreeMap<String, String>,
) -> Vec<Vec<usize>> {
    let mut chunks: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_files: BTreeSet<&str> = BTreeSet::new();
    let mut current_bytes = PROPOSE_FIXES_HEAD.len();

    for &idx in eligible {
        let f = &findings[idx - 1];
        let file_extra = if current_files.contains(f.path.as_str()) {
            0
        } else {
            file_contents
                .get(&f.path)
                .map_or(0, |c| c.len().min(FULL_FILE_LIMIT_BYTES))
        };
        let entry_bytes = f.message.len() + f.existing_code.as_ref().map_or(0, String::len) + 256;
        let would_exceed = !current.is_empty()
            && (current.len() >= MAX_FINDINGS_PER_CHUNK
                || current_bytes + file_extra + entry_bytes > MAX_CHUNK_CONTEXT_BYTES);
        if would_exceed {
            chunks.push(std::mem::take(&mut current));
            current_files.clear();
            current_bytes = PROPOSE_FIXES_HEAD.len();
        }
        if current_files.insert(f.path.as_str()) {
            current_bytes += file_extra;
        }
        current_bytes += entry_bytes;
        current.push(idx);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Execute the confined fix-proposal pass across eligible confirmed findings, deterministically
/// validating and anchoring each proposed fix onto `findings`.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn run_propose_fixes_pass<F>(
    base_call: &RunnerCall<'_>,
    findings: &mut [RawReviewFinding],
    min_severity: &str,
    only_indices: Option<&BTreeSet<usize>>,
    mut read_file: F,
) -> Result<ProposeFixesSummary>
where
    F: FnMut(&str) -> Option<String>,
{
    let min_sev = normalize_fix_min_severity(min_severity)?;
    let eligible = select_eligible_finding_indices(findings, &min_sev, only_indices)?;

    let mut summary = ProposeFixesSummary {
        agent: base_call.vendor().map(|v| v.program.to_string()),
        program: base_call.program().ok().map(|p| p.display().to_string()),
        effort: base_call.tuning.effort().map(str::to_string),
        min_severity: min_sev,
        eligible: eligible.len(),
        ..Default::default()
    };
    if eligible.is_empty() {
        return Ok(summary);
    }

    // Pre-read unique target files once via the caller's screened git-blob reader.
    let mut file_contents: BTreeMap<String, String> = BTreeMap::new();
    for &idx in &eligible {
        let path = &findings[idx - 1].path;
        if !file_contents.contains_key(path) {
            if let Some(content) = read_file(path) {
                file_contents.insert(path.clone(), content);
            }
        }
    }

    // Filter out findings whose target files could not be read (e.g., secret-excluded or absent).
    let mut readable_eligible = Vec::with_capacity(eligible.len());
    for idx in eligible {
        if file_contents.contains_key(&findings[idx - 1].path) {
            readable_eligible.push(idx);
        } else {
            summary.rejected.push(RejectedFixProposal {
                index: idx,
                path: Some(findings[idx - 1].path.clone()),
                reason: "target file content unavailable or excluded from review context"
                    .to_string(),
            });
        }
    }
    if readable_eligible.is_empty() {
        return Ok(summary);
    }

    let chunks = chunk_finding_indices(findings, &readable_eligible, &file_contents);
    let fix_call = RunnerCall {
        agent: base_call.agent,
        checkout: base_call.checkout,
        parent_env: base_call.parent_env,
        pass: "propose-fixes",
        deadline: base_call.deadline,
        stdout_cap: base_call.stdout_cap,
        stderr_cap: base_call.stderr_cap,
        sign_in_elapsed: base_call.sign_in_elapsed,
        tuning: base_call.tuning.clone(),
    };

    let start = Instant::now();
    let mut unavailable_errors: Vec<String> = Vec::new();
    let mut all_proposals = Vec::new();

    for (chunk_num, chunk) in chunks.iter().enumerate() {
        let prompt = build_propose_fixes_prompt(findings, chunk, &file_contents);
        summary.prompt_bytes += prompt.len();
        summary.attempted += chunk.len();

        let raw = match fix_call.run(&prompt) {
            Ok(out) => out,
            Err(err) => {
                unavailable_errors.push(format!("propose-fixes chunk {}: {err:#}", chunk_num + 1));
                continue;
            }
        };
        summary.response_bytes += raw.len();

        match parse_proposed_fixes_json(&raw) {
            Ok(parsed) => {
                let allowed: BTreeSet<usize> = chunk.iter().copied().collect();
                for prop in parsed {
                    if !allowed.contains(&prop.index) {
                        summary.rejected.push(RejectedFixProposal {
                            index: prop.index,
                            path: None,
                            reason: "fix proposal targeted a finding outside the requested chunk"
                                .to_string(),
                        });
                        continue;
                    }
                    all_proposals.push(prop);
                }
            }
            Err(err) => {
                unavailable_errors.push(format!("propose-fixes chunk {}: {err}", chunk_num + 1));
            }
        }
    }

    if !all_proposals.is_empty() {
        let applied = apply_proposed_fixes_to_findings(findings, &all_proposals, |p| {
            file_contents.get(p).cloned()
        });
        summary.applied = applied.applied;
        summary.rejected.extend(applied.rejected);
    }
    if !unavailable_errors.is_empty() {
        summary.unavailable = Some(unavailable_errors.join("; "));
    }
    summary.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propose_fixes_prompt_handles_max_model_end_line() {
        let finding = serde_json::from_value(serde_json::json!({
            "path": "large.rs", "severity": "high", "category": "correctness",
            "message": "Example finding", "start_line": 1, "end_line": usize::MAX,
        }))
        .unwrap();
        let line = "example\n";
        let line_count = FULL_FILE_LIMIT_BYTES / line.len() + 1;
        let files = BTreeMap::from([("large.rs".to_string(), line.repeat(line_count))]);
        let prompt = build_propose_fixes_prompt(&[finding], &[1], &files);
        assert!(prompt.contains(&format!("{line_count:>5}: {line}")));
    }
}
