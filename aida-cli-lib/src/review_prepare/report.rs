// trace:STORY-4150 | ai:codex
use super::*;

pub(super) fn render_bundle_markdown(bundle: &ReviewPreparationBundle) -> String {
    report_pieces(bundle).into_iter().map(|p| p.text).collect()
}

// trace:BUG-2960 | ai:codex
fn skip_details(rows: &[RawReviewFinding]) -> impl Iterator<Item = String> + '_ {
    use sha2::{Digest, Sha256};
    let mut repeats = BTreeMap::new();
    for f in rows {
        let location = (&f.path, f.start_line, f.end_line);
        let finding = (&f.message, &f.severity, &f.category);
        let fix = (&f.existing_code, &f.suggestion_code);
        *repeats.entry((location, finding, fix)).or_insert(0) += 1;
    }
    repeats.into_iter().map(|(key, count)| {
        let ((path, start, end), (message, severity, category), fix) = key;
        let line = |n: Option<usize>| n.map_or_else(|| "?".into(), |n| n.to_string());
        let span = format!("{}–{}", line(start), line(end));
        let fix = if fix.0.is_some() || fix.1.is_some() {
            let digest = Sha256::digest(serde_json::to_vec(&fix).expect("serializable fix"));
            format!(" [fix {}]", &format!("{digest:x}")[..8])
        } else {
            String::new()
        };
        let repeat = if count > 1 {
            format!(" (×{count})")
        } else {
            String::new()
        };
        let label = code_span(&format!("{path}:{span} [{severity}/{category}] {message}"));
        format!("- skip {label}{fix}{repeat}\n")
    })
}

/// A slice of the rendered report with balanced fences, and how many
/// findings it carries.
// trace:STORY-3120 | ai:claude
pub(crate) struct ReportPiece {
    pub(super) text: String,
    pub(super) findings: usize,
    pub(super) tier: CommentTier,
}

impl ReportPiece {
    pub(crate) fn new(text: String, findings: usize, tier: CommentTier) -> Self {
        Self {
            text,
            findings,
            tier,
        }
    }
}

// trace:BUG-2960 | ai:codex
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommentTier {
    Audit,
    Waivers,
    Acceptance,
    Findings,
    Skip,
    Other,
}

/// Render in document order, tagging each piece with its claim on the cap.
// trace:STORY-3120 | ai:claude
// trace:BUG-2960 | ai:codex
pub(super) fn report_pieces(bundle: &ReviewPreparationBundle) -> Vec<ReportPiece> {
    use CommentTier::*;
    let mut pieces = Vec::new();
    let mut push = |text, findings| pieces.push(ReportPiece::new(text, findings, Findings));
    let mut out = String::new();
    out.push_str("# AIDA Deterministic Review Preparation\n\n");
    out.push_str(&format!("- **Mode**: `{}`\n", bundle.mode));
    if let Some(mb) = &bundle.merge_base {
        out.push_str(&format!("- **Merge base**: `{mb}`\n"));
    }
    if let Some(head) = &bundle.head_ref {
        out.push_str(&format!("- **Head**: {}\n", code_span(head)));
    }
    if let Some(prog) = &bundle.resolved_runner_program {
        out.push_str(&format!("- **Resolved runner**: {}\n", code_span(prog)));
    }
    if let Some(sec_prog) = &bundle.second_finder_program {
        out.push_str(&format!(
            "- **Second finder runner**: {}\n",
            code_span(sec_prog)
        ));
    }
    out.push_str(&format!(
        "- **Inventory SHA-256**: `{}`\n",
        bundle.inventory.inventory_sha256
    ));
    out.push_str(&format!(
        "- **Reviewable files**: {} | **Excluded files**: {} | **Batches**: {}\n\n",
        bundle.inventory.reviewable_files.len(),
        bundle.inventory.excluded_files.len(),
        bundle.batches.len()
    ));
    // trace:TASK-3953 | ai:claude
    if let Some(why) = &bundle.nothing_to_review {
        out.push_str(&format!(
            "## Nothing to review\n\n{why}\n\nNo files were reviewed, so this is not a pass.\n\n"
        ));
    }
    // trace:BUG-2793 | ai:claude
    let unreviewed = bundle.unreviewed();
    if !unreviewed.is_empty() {
        out.push_str(&format!(
            "## NOT REVIEWED\n\n{} changed file{} could not be reviewed, so this is not a pass:\n\n",
            unreviewed.len(),
            if unreviewed.len() == 1 { "" } else { "s" }
        ));
        for f in unreviewed {
            out.push_str(&format!(
                "- {}: {}\n",
                code_span(&f.path),
                unreviewed_reason(&f.reason)
            ));
        }
        out.push('\n');
    }

    if let Some(cov) = &bundle.coverage_verification {
        out.push_str("## File Coverage Verification\n\n");
        if bundle.nothing_to_review.is_some() {
            out.push_str("- **Passed**: not applicable (no files were reviewed)\n");
        } else {
            out.push_str(&format!(
                "- **Passed**: `{}` ({}% of {} reviewable files accounted)\n",
                cov.passed, cov.coverage_rate_pct, cov.total_reviewable
            ));
        }
        if !cov.not_reviewable_by_batch.is_empty() {
            out.push_str(&format!(
                "- **NOT REVIEWED**: {} (listed above)\n",
                cov.not_reviewable_by_batch.len()
            ));
        }
        for (label, files) in [
            ("Ambiguous ledger rows", &cov.ambiguous_files),
            ("Unaccounted files", &cov.unaccounted_files),
            ("Skipped without reason", &cov.skipped_without_reason),
        ] {
            if !files.is_empty() {
                let list = code_span(&files.join(", "));
                out.push_str(&format!("- **{label}**: {list}\n"));
            }
        }
        out.push('\n');
    }
    push(std::mem::take(&mut out), 0);

    // Every runner-supplied string is fenced. trace:STORY-3120 | ai:claude
    if let Some(found) = &bundle.anchored_findings {
        push(format!("## Findings ({})\n\n", found.len()), 0);
        for f in found {
            push(finding_markdown("-", f), 1);
        }
        push("\n".into(), 0);
    }
    if let Some(adv) = &bundle.adversarial {
        let agent = adv.challenger_agent.as_deref().unwrap_or("custom runner");
        let agent = code_span(agent);
        out.push_str(&format!(
            "## Adversarial Challenge\n\n- **Challenger**: {agent}\n"
        ));
        if let Some(prog) = &adv.challenger_program {
            out.push_str(&format!("- **Challenger binary**: {}\n", code_span(prog)));
        }
        if let Some(note) = &adv.note {
            out.push_str(&format!("- **Note**: {}\n", code_span(note)));
        }
        // The cause is agent stderr, so inert. trace:STORY-3120 | ai:claude
        if let Some(cause) = &adv.challenger_unavailable {
            let cause = code_span(cause);
            out.push_str(&format!("- **challenger: unavailable** ({cause})\n"));
        }
        push(std::mem::take(&mut out), 0);
        for r in &adv.refuted {
            let mut text = finding_markdown("- **Refuted**", &r.finding);
            text.push_str(&format!("  Challenger reason:\n{}", fenced(&r.reason)));
            push(text, 1);
        }
        for f in &adv.unchallenged {
            push(finding_markdown("- **Unchallenged**", f), 1);
        }
        push("\n".into(), 0);
    }

    let mut push = |text, tier| pieces.push(ReportPiece::new(text, 0, tier));
    // trace:BUG-2960 | ai:codex
    if let Some(adv) = &bundle.adversarial {
        for failure in &adv.additional_failures {
            let failure = code_span(failure);
            push(format!("- **Challenger failure**: {failure}\n"), Skip);
        }
        for (rows, reason) in [
            (&adv.skipped_after_stop, "after Challenger dispatch stopped"),
            (&adv.skipped_unverified, "after an unverified batch probe"),
        ] {
            if !rows.is_empty() {
                push(format!("\n**Skipped ({}) {reason}**\n\n", rows.len()), Skip);
                for detail in skip_details(rows) {
                    push(detail, Skip);
                }
            }
        }
    }
    if let Some(pf) = &bundle.propose_fixes {
        let mut text = String::from("## Proposed Fixes\n\n");
        text.push_str(&format!(
            "- **Threshold**: `>= {}` | **Eligible**: {} | **Applied**: {} | **Rejected**: {}\n",
            pf.min_severity,
            pf.eligible,
            pf.applied,
            pf.rejected.len()
        ));
        if let Some(cause) = &pf.unavailable {
            text.push_str(&format!(
                "- **Status**: unavailable ({})\n",
                code_span(cause)
            ));
        }
        text.push('\n');
        push(text, Other);
    }

    if let Some(waivers) = &bundle.waivers {
        let mut text = String::from("## In-Code Waivers (`aida-review:allow`)\n\n");
        if !waivers.new_pr_waivers.is_empty() {
            text.push_str(&format!(
                "### New Waivers Introduced in This Change (Audit Required: {})\n\n",
                waivers.new_pr_waivers.len()
            ));
            for w in &waivers.new_pr_waivers {
                text.push_str(&format!(
                    "- {}:{} [{}]: {}\n",
                    code_span(&w.path),
                    w.line,
                    code_span(&w.category),
                    code_span(&w.reason)
                ));
            }
            text.push('\n');
            push(std::mem::take(&mut text), Audit);
        }
        if !waivers.accepted_base_waivers.is_empty() {
            text.push_str(&format!(
                "### Accepted Base-Branch Waivers ({})\n\n",
                waivers.accepted_base_waivers.len()
            ));
            for acc in &waivers.accepted_base_waivers {
                text.push_str(&format!(
                    "- {}:{} [{}]: {}\n",
                    code_span(&acc.waiver.path),
                    acc.waiver.line,
                    code_span(&acc.waiver.category),
                    code_span(&acc.waiver.reason)
                ));
            }
            text.push('\n');
        }
        if !waivers.malformed_waivers.is_empty() {
            text.push_str(&format!(
                "### Malformed Waiver Markers (Ignored: {})\n\n",
                waivers.malformed_waivers.len()
            ));
            for m in &waivers.malformed_waivers {
                text.push_str(&format!(
                    "- {}:{}: {} ({})\n",
                    code_span(&m.path),
                    m.line,
                    code_span(&m.problem),
                    code_span(&m.raw_text)
                ));
            }
            text.push('\n');
        }
        if !text.is_empty() {
            push(text, Waivers);
        }
    }

    if !bundle.linked_specs.is_empty() || bundle.linked_specs_note.is_some() {
        push(
            "## Linked AIDA Requirement Acceptance Criteria\n\n".into(),
            Acceptance,
        );
        if let Some(note) = &bundle.linked_specs_note {
            push(format!("{note}\n\n"), Acceptance);
        }
        for spec in &bundle.linked_specs {
            // Redact external private tracker prose from forge-publishable report comments
            // by default so `--post-comment` never leaks private Jira/Linear text onto a PR.
            // trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
            if let Some(ref provider) = spec.external_provider {
                push(
                    format!(
                        "- {} (external {} work item — private details omitted from PR report)\n\n",
                        code_span(&spec.spec_id),
                        code_span(provider),
                    ),
                    Acceptance,
                );
                continue;
            }
            push(
                format!(
                    "### {} — {} ({})\n\n{}\n",
                    code_span(&aida_core::node_alias::display_spec_id(&spec.spec_id)),
                    code_span(&spec.title),
                    code_span(&spec.status),
                    // Spec text is fenced, as agent text is. trace:STORY-3120 | ai:claude
                    acceptance_block(&spec.acceptance_markdown)
                ),
                Acceptance,
            );
        }
    }

    let mut push = |text, findings| pieces.push(ReportPiece::new(text, findings, Other));
    push(
        "## Reviewable File Inventory (100% Accountability Required)\n\n".into(),
        0,
    );
    if bundle.inventory.reviewable_files.is_empty() {
        push("_No reviewable files in scope._\n\n".into(), 0);
    } else {
        for f in &bundle.inventory.reviewable_files {
            let trace_badge = if f.has_trace_comment {
                "trace:yes"
            } else {
                "trace:no"
            };
            push(
                format!(
                    "- {} ({}, +{} / -{}, ~{} tok, playbook:{}, {})\n",
                    code_span(&f.path),
                    f.kind.as_str(),
                    f.additions,
                    f.deletions,
                    f.estimated_tokens,
                    code_span(&f.playbook_id),
                    trace_badge
                ),
                0,
            );
        }
        push("\n".into(), 0);
    }

    if !bundle.batches.is_empty() {
        push("## Token-Budgeted Semantic Review Batches\n\n".into(), 0);
        for b in &bundle.batches {
            let mut text = format!(
                "### Batch {} — {} (~{} tokens, playbooks: {})\n",
                b.batch_index,
                code_span(&b.label),
                b.estimated_tokens,
                code_span(&b.playbook_ids.join(", "))
            );
            for path in &b.files {
                text.push_str(&format!("  - {}\n", code_span(path)));
            }
            text.push('\n');
            push(text, 0);
        }
    }

    if !bundle.playbooks.is_empty() {
        push("## Active Path-Scoped Review Playbooks\n\n".into(), 0);
        for pb in &bundle.playbooks {
            push(
                format!(
                    "### Playbook {} — {} ({})\n\n{}\n",
                    code_span(&pb.id),
                    code_span(&pb.title),
                    code_span(&pb.pattern),
                    fenced(&pb.checklist)
                ),
                0,
            );
        }
    }

    if let Some(cg) = &bundle.codegraph_context {
        let cg_md = format_codegraph_batch_context_markdown(cg, None);
        if !cg_md.is_empty() {
            push(cg_md, 0);
        }
    }

    if let Some(md) =
        crate::review_lockfile::format_checks_markdown(&bundle.manifest_lockfile_checks, None)
    {
        push(md, 0);
    }

    if let Some(tel) = &bundle.telemetry {
        let mut text = String::from("## Review Telemetry & Cost Summary\n\n");
        text.push_str(&format!(
            "- **Review ID**: {} | **A/B Arm**: {}\n",
            code_span(&tel.review_id),
            code_span(&tel.ab_arm)
        ));
        text.push_str(&format!(
            "- **Duration**: `{}` ms total (`prepare`: {} ms, `finder`: {} ms, `challenger`: {} ms, `verify`: {} ms)\n",
            tel.total_elapsed_ms,
            tel.prepare_elapsed_ms,
            tel.finder_elapsed_ms,
            tel.challenger_elapsed_ms,
            tel.verify_elapsed_ms
        ));
        text.push_str(&format!(
            "- **Tokens & Cost**: ~`{}` input / ~`{}` output tokens (est. `${:.5}` USD)\n",
            tel.estimated_input_tokens, tel.estimated_output_tokens, tel.estimated_cost_usd
        ));
        text.push_str(&format!(
            "- **Signal & Anchor Precision**: `{}` candidate(s) -> `{}` confirmed (`{}` dismissed, `{}%` suppression) | `{}%` exact line-anchor rate\n",
            tel.pass1_candidate_findings,
            tel.confirmed_findings,
            tel.dismissed_findings,
            tel.false_positive_suppression_pct,
            tel.exact_anchor_rate_pct
        ));
        if let Some(archive_path) = &tel.sarif_archive_path {
            text.push_str(&format!(
                "- **SARIF 2.1.0 Archive**: {}\n",
                code_span(archive_path)
            ));
        }
        text.push('\n');
        push(text, 0);
    }

    if !bundle.inventory.excluded_files.is_empty() {
        push("## Excluded Files\n\n".into(), 0);
        for ex in &bundle.inventory.excluded_files {
            // trace:BUG-2793 | ai:claude
            let verdict = if ex.is_unreviewed() {
                "NOT REVIEWED: "
            } else {
                ""
            };
            push(
                format!(
                    "- {} ({}) -> {verdict}{}\n",
                    code_span(&ex.path),
                    ex.kind.as_str(),
                    code_span(&ex.reason)
                ),
                0,
            );
        }
        push("\n".into(), 0);
    }
    pieces
}

/// GitHub rejects a comment over 65,536 characters; this many bytes (so at
/// most this many characters) leaves room for the truncation note.
// trace:STORY-3120 | ai:claude
pub(crate) const COMMENT_CAP: usize = 60_000;

// trace:BUG-2960 | ai:codex
pub(crate) fn comment_markdown(bundle: &ReviewPreparationBundle, full_report: &str) -> String {
    // The report of a model gives the provider no orders. trace:BUG-3164 | ai:claude
    let mut pieces = report_pieces(bundle);
    for piece in &mut pieces {
        piece.text = crate::pr_ship::without_commands(&piece.text);
    }
    let total: usize = pieces.iter().map(|p| p.findings).sum();
    let note = |kept: usize| {
        format!(
            "\n---\n\ntruncated: {} findings omitted; full report at {}\n",
            total - kept,
            code_span(full_report)
        )
    };
    allocate(&pieces, COMMENT_CAP, note)
}

// trace:BUG-2960 | ai:codex
pub(super) fn legacy_cut<'a>(
    pieces: impl Iterator<Item = &'a ReportPiece>,
    cap: usize,
    note: &impl Fn(usize) -> String,
) -> (String, usize) {
    let room = cap.saturating_sub(note(0).len() + 20);
    let (mut out, mut kept) = (String::new(), 0);
    for piece in pieces {
        if out.len() + piece.text.len() <= room {
            out.push_str(&piece.text);
            kept += piece.findings;
            continue;
        }
        out.push_str(&cut_balanced(&piece.text, room - out.len()));
        break;
    }
    (out, kept)
}

/// Reserve main's document-order cut, then spend the remainder by claim.
// trace:BUG-2960 | ai:codex
pub(crate) fn allocate(
    pieces: &[ReportPiece],
    cap: usize,
    note: impl Fn(usize) -> String,
) -> String {
    use CommentTier::*;
    if pieces.iter().map(|p| p.text.len()).sum::<usize>() <= cap {
        return pieces.iter().map(|p| p.text.as_str()).collect();
    }
    // trace:BUG-2960 | ai:codex
    let original = || pieces.iter().filter(|p| p.tier != Skip);
    let room = cap.checked_sub(note(0).len());
    let (floor, mut count) = if original().map(|p| p.text.len()).sum::<usize>() <= cap {
        let floor: String = original().map(|p| p.text.as_str()).collect();
        if room.is_none_or(|room| floor.len() > room) {
            return floor;
        }
        (floor, original().map(|p| p.findings).sum())
    } else {
        legacy_cut(original(), cap, &note)
    };
    let Some(room) = room else {
        return String::new();
    };
    let mut prefix = floor.as_str();
    let mut kept: Vec<_> = pieces
        .iter()
        .map(|p| {
            if p.tier == Skip {
                return String::new();
            }
            let (text, rest) = prefix.split_at(prefix.len().min(p.text.len()));
            prefix = rest;
            text.to_owned()
        })
        .collect();
    let mut left = room - floor.len();
    for tier in [Audit, Waivers, Acceptance, Findings, Skip, Other] {
        for (p, text) in pieces.iter().zip(&mut kept).filter(|(p, _)| p.tier == tier) {
            let additional = p.text.len() - text.len();
            if additional == 0 {
                continue;
            }
            if additional <= left {
                left -= additional;
                count += p.findings;
                text.clone_from(&p.text);
            } else {
                // With extra room, recompute from the original, replacing any
                // synthetic fence closer in the floor cut.
                if left > 0 && tier != Acceptance {
                    let cut = cut_balanced(&p.text, text.len() + left);
                    left = left + text.len() - cut.len();
                    *text = cut;
                }
                break;
            }
        }
    }
    kept.concat() + &note(count)
}

/// The longest whole-line prefix of `text` that, with any fence it leaves
/// open closed, fits in `room` bytes. Line cuts keep code spans whole.
// trace:STORY-3120 | ai:claude
pub(crate) fn cut_balanced(text: &str, room: usize) -> String {
    let (mut out, mut open) = (String::new(), None::<String>);
    for line in text.split_inclusive('\n') {
        let after = match &open {
            Some(fence) if fence_closes(line, fence) => None,
            None => fence_opener(line),
            other => other.clone(),
        };
        let closer = after.as_ref().map_or(0, |f| f.len() + 4);
        if !line.ends_with('\n') || out.len() + line.len() + closer > room {
            break;
        }
        out.push_str(line);
        open = after;
    }
    match open {
        Some(fence) => format!("{out}  {fence}\n"),
        None => out,
    }
}

/// The fence `line` opens, per CommonMark: three or more backticks or
/// tildes; a backtick run whose rest holds a backtick is inline code.
// trace:STORY-3120 | ai:claude
pub(super) fn fence_opener(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let mark = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = trimmed.chars().take_while(|&c| c == mark).count();
    let inline = mark == '`' && trimmed[run..].contains('`');
    (run >= 3 && !inline).then(|| mark.to_string().repeat(run))
}

/// Whether `line` closes `fence`: only its mark, at least as long.
pub(super) fn fence_closes(line: &str, fence: &str) -> bool {
    let (trimmed, mark) = (line.trim(), fence.chars().next());
    trimmed.len() >= fence.len() && trimmed.chars().all(|c| Some(c) == mark)
}

/// One finding: severity, category and location as code spans, the message
/// in a fenced block.
// trace:STORY-3120 | ai:claude
pub(super) fn finding_markdown(bullet: &str, f: &RawReviewFinding) -> String {
    let lines = (f.resolved_span.as_ref())
        .map(|s| format!(" lines {}-{}", s.start_line, s.end_line))
        .unwrap_or_default();
    let (severity, category) = (code_span(&f.severity), code_span(&f.category));
    let path = code_span(&f.path);
    let body = fenced(&f.message);
    if let Some(suggestion) = f
        .suggestion_code
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let fix = fenced_suggestion(suggestion);
        format!("{bullet} {severity} {category} in {path}{lines}\n{body}  Proposed fix:\n{fix}")
    } else {
        format!("{bullet} {severity} {category} in {path}{lines}\n{body}")
    }
}

/// The longest run of `tick` in `text`.
pub(super) fn longest_run(text: &str, tick: char) -> usize {
    let mut run = 0;
    (text.chars())
        .map(|c| {
            run = if c == tick { run + 1 } else { 0 };
            run
        })
        .max()
        .unwrap_or(0)
}

/// `text` as an inline code span, so Markdown, HTML and @mentions in it
/// render literally: the delimiter outruns any backtick run inside and line
/// breaks become spaces, so the text cannot end the span.
// trace:STORY-3120 | ai:claude
pub(crate) fn code_span(text: &str) -> String {
    let flat: String = (text.chars())
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let ticks = "`".repeat(longest_run(&flat, '`') + 1);
    // Pad only where CommonMark needs it, so ordinary spans read `x`, not
    // ` x `. trace:TASK-3961 | ai:claude
    let pad = flat.trim().is_empty()
        || flat.starts_with('`')
        || flat.ends_with('`')
        || (flat.starts_with(' ') && flat.ends_with(' '));
    let sp = if pad { " " } else { "" };
    format!("{ticks}{sp}{flat}{sp}{ticks}")
}

/// A linked spec's acceptance, fenced; a visible note when it has none.
// trace:TASK-3961 | ai:claude
pub(super) fn acceptance_block(acceptance: &str) -> String {
    if acceptance.trim().is_empty() {
        "_No acceptance criteria; the review checks only general quality._\n".into()
    } else {
        fenced(acceptance)
    }
}

/// `text` as an indented fenced code block whose fence outruns any backtick
/// run inside, so the text cannot close it and renders inert.
// trace:STORY-3120 | ai:claude
pub(crate) fn fenced(text: &str) -> String {
    // Measure what is printed: a dropped `\r` can join two backtick runs.
    // trace:STORY-3557 | ai:claude
    let text = text.replace('\r', "");
    let fence = "`".repeat(longest_run(&text, '`').max(2) + 1);
    let body = text.replace('\n', "\n  ");
    format!("  {fence}text\n  {body}\n  {fence}\n")
}

/// `text` as an indented fenced `suggestion` block whose fence outruns any
/// backtick run inside, so hostile agent output cannot close the fence.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn fenced_suggestion(text: &str) -> String {
    // Measure what is printed: a dropped `\r` can join two backtick runs.
    // trace:STORY-3557 | ai:claude
    let text = text.replace('\r', "");
    let fence = "`".repeat(longest_run(&text, '`').max(2) + 1);
    let body = text.replace('\n', "\n  ");
    format!("  {fence}suggestion\n  {body}\n  {fence}\n")
}
