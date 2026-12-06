// trace:STORY-3283 | ai:antigravity
//! Rich ANSI terminal cards (`--format human` or TTY default when findings are
//! present) and standalone interactive HTML reports (`--html <PATH>`) for
//! `aida review prepare`.
//!
//! Security guarantees:
//! - Every dynamic string rendered to the terminal passes through
//!   [`sanitize_terminal_text`], stripping all raw C0/C1 control characters,
//!   ANSI CSI/OSC escape sequences, and bidirectional override characters
//!   before coloring.
//! - Every dynamic string interpolated into the HTML report passes through
//!   [`escape_html_text`], escaping `&`, `<`, `>`, `"`, and `'` after stripping
//!   raw control characters, and the HTML document enforces a strict inline-only
//!   `Content-Security-Policy` (`default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'`)
//!   with zero external network assets.

use crate::review_prepare::ReviewPreparationBundle;
use aida_core::review_engine::{format_codegraph_batch_context_markdown, RawReviewFinding};
use std::path::Path;

/// Output format selected for `aida review prepare` when writing to stdout
/// (`--write` is not set).
// trace:STORY-3283 | ai:antigravity
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewPrepareStdoutMode {
    Json,
    HumanCards,
    Markdown,
}

/// Pure format selector for `aida review prepare` stdout output:
/// - `--json` or `--format json` -> `Json`
/// - `--format human` -> `HumanCards`
/// - `--format toon` -> `Markdown` (code-fenced inert Markdown)
/// - No format pin -> `HumanCards` when `stdout_is_tty` is true, else `Markdown`.
// trace:STORY-3283 | ai:antigravity
pub(crate) fn resolve_review_prepare_stdout_mode(
    json_flag: bool,
    format_pin: Option<crate::OutputFormat>,
    stdout_is_tty: bool,
) -> ReviewPrepareStdoutMode {
    if json_flag || matches!(format_pin, Some(crate::OutputFormat::Json)) {
        ReviewPrepareStdoutMode::Json
    } else if matches!(format_pin, Some(crate::OutputFormat::Human)) {
        ReviewPrepareStdoutMode::HumanCards
    } else if matches!(format_pin, Some(crate::OutputFormat::Toon)) {
        ReviewPrepareStdoutMode::Markdown
    } else if stdout_is_tty {
        ReviewPrepareStdoutMode::HumanCards
    } else {
        ReviewPrepareStdoutMode::Markdown
    }
}

/// Strip ANSI/VT escape sequences (`\x1b[...`, `\x1b]...`, `\x1b(...)`, `\x1b<c>`,
/// and 8-bit CSI `\u{9b}...`) plus all C0/C1 control characters (`\x00`..`\x1f`
/// except `\n` and `\t` when `allow_newlines` is true, and `\x7f`..`\x9f`), plus
/// bidirectional override characters (`U+202A`..`U+202E`, `U+2066`..`U+2069`),
/// expanding `\t` to 4 spaces. Guarantees untrusted repo or LLM strings cannot
/// inject terminal escape codes.
// trace:STORY-3283 | ai:antigravity
pub(crate) fn sanitize_terminal_text(raw: &str, allow_newlines: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        chars.next();
                        if ('\x40'..='\x7e').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('X') | Some('^') | Some('_') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' || nc == '\u{9c}' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(') | Some(')') | Some('*') | Some('+') | Some('-') | Some('.')
                | Some('/') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\u{9b}' {
            while let Some(&nc) = chars.peek() {
                chars.next();
                if ('\x40'..='\x7e').contains(&nc) {
                    break;
                }
            }
            continue;
        }
        if c == '\r' {
            continue;
        }
        if c == '\n' {
            if allow_newlines {
                out.push('\n');
            } else {
                out.push(' ');
            }
            continue;
        }
        if c == '\t' {
            if allow_newlines {
                out.push_str("    ");
            } else {
                out.push(' ');
            }
            continue;
        }
        let code = c as u32;
        if c.is_control()
            || (0x7f..=0x9f).contains(&code)
            || (0x202a..=0x202e).contains(&code)
            || (0x2066..=0x2069).contains(&code)
        {
            continue;
        }
        out.push(c);
    }
    out
}

/// Escape `&`, `<`, `>`, `"`, and `'` for safe HTML text and attribute interpolation,
/// after stripping raw control characters (`\x00`..`\x1f` except `\n`/`\t`, and `\x7f`..`\x9f`).
// trace:STORY-3283 | ai:antigravity
pub(crate) fn escape_html_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for c in raw.chars() {
        if c == '\r' {
            continue;
        }
        let code = c as u32;
        if (c.is_control() && c != '\n' && c != '\t')
            || (0x7f..=0x9f).contains(&code)
            || (0x202a..=0x202e).contains(&code)
            || (0x2066..=0x2069).contains(&code)
        {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.chars().take(max_chars).collect()
}

fn finding_line_range(f: &RawReviewFinding) -> (Option<usize>, Option<usize>) {
    match &f.resolved_span {
        Some(span) => (Some(span.start_line), Some(span.end_line)),
        None => (f.start_line, f.end_line),
    }
}

fn format_line_suffix(start_line: Option<usize>, end_line: Option<usize>) -> String {
    match (start_line, end_line) {
        (Some(s), Some(e)) if s == e => format!(":{s}"),
        (Some(s), Some(e)) => format!(":{s}-{e}"),
        (Some(s), None) => format!(":{s}"),
        _ => String::new(),
    }
}

fn word_wrap_sanitized_paragraph(text: &str, max_width: usize) -> Vec<String> {
    let width = max_width.max(24);
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let trimmed = para.trim_end();
        if trimmed.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut cur_len = 0usize;
        for word in trimmed.split_whitespace() {
            let w_len = word.chars().count();
            if cur_len == 0 {
                current.push_str(word);
                cur_len = w_len;
            } else if cur_len + 1 + w_len <= width {
                current.push(' ');
                current.push_str(word);
                cur_len += 1 + w_len;
            } else {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
                cur_len = w_len;
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn format_severity_pill_ansi(severity: &str) -> String {
    use colored::Colorize;
    let clean = sanitize_terminal_text(severity, false);
    let upper = clean.trim().to_ascii_uppercase();
    let label = if upper.is_empty() {
        "INFO".to_string()
    } else {
        upper
    };
    let padded = format!(" {label} ");
    match label.as_str() {
        "CRITICAL" | "HIGH" => padded.on_red().white().bold().to_string(),
        "MEDIUM" => padded.on_yellow().black().bold().to_string(),
        "LOW" => padded.on_blue().white().bold().to_string(),
        _ => padded.dimmed().bold().to_string(),
    }
}

fn format_finding_card_ansi(
    idx: usize,
    total: usize,
    f: &RawReviewFinding,
    art: &crate::glyphs::LineArt,
    wrap_width: usize,
    status_tag: Option<&str>,
) -> String {
    use colored::Colorize;
    let mut card = String::new();
    let sev_pill = format_severity_pill_ansi(&f.severity);
    let cat_clean = sanitize_terminal_text(&f.category, false);
    let cat_badge = format!(
        "[{}]",
        if cat_clean.trim().is_empty() {
            "general"
        } else {
            cat_clean.trim()
        }
    )
    .cyan()
    .bold();

    let path_clean = sanitize_terminal_text(&f.path, false);
    let (start_line, end_line) = finding_line_range(f);
    let loc_str = format!("{path_clean}{}", format_line_suffix(start_line, end_line));
    let anchor_badge = match f.anchor_status.as_deref() {
        Some(st) if !st.is_empty() => format!(" ({})", sanitize_terminal_text(st, false))
            .dimmed()
            .to_string(),
        _ => String::new(),
    };
    let status_prefix = match status_tag {
        Some(tag) => format!("{} ", format!("[{tag}]").yellow().bold()),
        None => String::new(),
    };

    let rule = art.rule_light.repeat(wrap_width.clamp(36, 84));
    card.push_str(&format!(
        "  {}{} {} {} {} {}\n",
        status_prefix,
        format!("#{}/{}", idx + 1, total).dimmed(),
        sev_pill,
        cat_badge,
        loc_str.bold().underline(),
        anchor_badge,
    ));
    card.push_str(&format!("  {}\n", rule.dimmed()));

    let msg_clean = sanitize_terminal_text(&f.message, true);
    for line in word_wrap_sanitized_paragraph(&msg_clean, wrap_width.saturating_sub(6)) {
        card.push_str(&format!("  {} {}\n", art.vertical.dimmed(), line));
    }

    if let Some(snippet) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
        let snip_clean = sanitize_terminal_text(snippet, true);
        let base_line = start_line.unwrap_or(1).max(1);
        card.push_str(&format!(
            "  {} {}\n",
            art.vertical.dimmed(),
            "Quoted code:".dimmed()
        ));
        for (offset, code_line) in snip_clean.lines().enumerate() {
            let line_no = base_line + offset;
            card.push_str(&format!(
                "  {}   {} {} {}\n",
                art.vertical.dimmed(),
                format!("{line_no:>4}").dimmed(),
                art.vertical.dimmed(),
                code_line.cyan()
            ));
        }
    }

    if let Some(suggest) = f
        .suggestion_code
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let sug_clean = sanitize_terminal_text(suggest, true);
        card.push_str(&format!(
            "  {} {}\n",
            art.vertical.dimmed(),
            "Suggested fix:".green().bold()
        ));
        for code_line in sug_clean.lines() {
            card.push_str(&format!(
                "  {}     {} {}\n",
                art.vertical.dimmed(),
                "+".green().bold(),
                code_line.green()
            ));
        }
    }
    card.push('\n');
    card
}

/// Render [`ReviewPreparationBundle`] as rich ANSI terminal cards (`--format human`
/// or default at an interactive TTY when `--write` is not set).
///
/// Security guarantee: every dynamic string from the repository or review runner
/// passes through [`sanitize_terminal_text`] before styling, stripping all raw
/// control characters and ANSI CSI/OSC sequences so terminal escape injection is
/// impossible.
// trace:STORY-3283 | ai:antigravity
pub(crate) fn render_bundle_human_cards(
    bundle: &ReviewPreparationBundle,
    project_root: Option<&Path>,
) -> String {
    use crate::glyphs::{active_profile, Glyph, LineArt};
    use colored::Colorize;

    let profile = active_profile(project_root);
    let art = LineArt::for_profile(profile);
    let check_glyph = Glyph::Check.render(profile);
    let cross_glyph = Glyph::Cross.render(profile);
    let warn_glyph = Glyph::Warning.render(profile);
    let bullet_glyph = Glyph::Bullet.render(profile);
    let width = crate::markdown_render::terminal_width().clamp(64, 108);
    let box_inner = width.saturating_sub(4);

    let mut out = String::new();
    let top_bar = format!(
        "{}{}{}",
        art.top[0],
        art.rule_heavy.repeat(box_inner + 2),
        art.top[2]
    );
    let bot_bar = format!(
        "{}{}{}",
        art.bottom[0],
        art.rule_heavy.repeat(box_inner + 2),
        art.bottom[2]
    );
    out.push_str(&format!("{}\n", top_bar.bold()));
    out.push_str(&format!(
        "{} {} {}\n",
        art.vertical.bold(),
        "AIDA DETERMINISTIC CODE REVIEW".bold(),
        format!("(mode: {})", sanitize_terminal_text(&bundle.mode, false)).dimmed()
    ));

    let mb_short = bundle
        .merge_base
        .as_deref()
        .map(|s| sanitize_terminal_text(&truncate_chars(s, 12), false))
        .unwrap_or_else(|| "-".to_string());
    let head_short = bundle
        .head_ref
        .as_deref()
        .map(|s| sanitize_terminal_text(&truncate_chars(s, 12), false))
        .unwrap_or_else(|| "WORKTREE".to_string());
    let inv_short = sanitize_terminal_text(
        &truncate_chars(&bundle.inventory.inventory_sha256, 16),
        false,
    );
    out.push_str(&format!(
        "{} Range: {}..{}  {}  Inventory SHA-256: {}\n",
        art.vertical.bold(),
        mb_short.cyan(),
        head_short.cyan(),
        art.vertical.dimmed(),
        inv_short.dimmed()
    ));

    let cov_badge = if bundle.nothing_to_review.is_some() {
        format!("{warn_glyph} NOTHING TO REVIEW")
            .yellow()
            .bold()
            .to_string()
    } else if let Some(cov) = &bundle.coverage_verification {
        if cov.passed {
            format!(
                "{check_glyph} COVERAGE PASS ({}% of {} files)",
                cov.coverage_rate_pct, cov.total_reviewable
            )
            .green()
            .bold()
            .to_string()
        } else {
            format!(
                "{cross_glyph} COVERAGE FAIL ({}% of {} files)",
                cov.coverage_rate_pct, cov.total_reviewable
            )
            .red()
            .bold()
            .to_string()
        }
    } else {
        format!(
            "{} files  {} excluded  {} batches",
            bundle.inventory.reviewable_files.len(),
            bundle.inventory.excluded_files.len(),
            bundle.batches.len()
        )
        .dimmed()
        .to_string()
    };

    let seats_summary = if let Some(tel) = &bundle.telemetry {
        let finder = tel
            .finder_agent
            .as_deref()
            .map(|a| sanitize_terminal_text(a, false))
            .unwrap_or_else(|| "none".to_string());
        let f_eff = tel
            .finder_effort
            .as_deref()
            .map(|e| format!(" ({})", sanitize_terminal_text(e, false)))
            .unwrap_or_default();
        let chall = tel
            .challenger_agent
            .as_deref()
            .or_else(|| {
                bundle
                    .adversarial
                    .as_ref()
                    .and_then(|a| a.challenger_agent.as_deref())
            })
            .map(|a| sanitize_terminal_text(a, false));
        let c_eff = tel
            .challenger_effort
            .as_deref()
            .or_else(|| {
                bundle
                    .adversarial
                    .as_ref()
                    .and_then(|a| a.challenger_effort.as_deref())
            })
            .map(|e| format!(" ({})", sanitize_terminal_text(e, false)))
            .unwrap_or_default();
        match chall {
            Some(c) => format!("Finder: {finder}{f_eff} -> Challenger: {c}{c_eff}"),
            None => format!("Finder: {finder}{f_eff}"),
        }
    } else if let Some(adv) = &bundle.adversarial {
        let chall = adv
            .challenger_agent
            .as_deref()
            .map(|a| sanitize_terminal_text(a, false))
            .unwrap_or_else(|| "custom runner".to_string());
        format!("Challenger: {chall}")
    } else {
        format!(
            "Files: {} reviewable | {} excluded | {} batches",
            bundle.inventory.reviewable_files.len(),
            bundle.inventory.excluded_files.len(),
            bundle.batches.len()
        )
    };
    out.push_str(&format!(
        "{} {}  {}  {}\n",
        art.vertical.bold(),
        cov_badge,
        art.vertical.dimmed(),
        seats_summary
    ));
    out.push_str(&format!("{}\n\n", bot_bar.bold()));

    if let Some(why) = &bundle.nothing_to_review {
        out.push_str(&format!(
            "{} {}\n  {}\n\n",
            warn_glyph.yellow().bold(),
            "Nothing to review (not a pass):".yellow().bold(),
            sanitize_terminal_text(why, false)
        ));
    }

    if bundle.coverage_verification.is_none() && !bundle.unreviewed().is_empty() {
        let why = crate::review_prepare::unreviewed_message(bundle.unreviewed());
        out.push_str(&sanitize_terminal_text(&why, true));
        out.push('\n');
    }
    if let Some(cov) = &bundle.coverage_verification {
        for file in &cov.not_reviewable_by_batch {
            out.push_str(&format!(
                "{} {}: {} ({})\n",
                cross_glyph.red().bold(),
                "NOT REVIEWED".red().bold(),
                sanitize_terminal_text(&file.path, false).bold(),
                sanitize_terminal_text(&file.reason, false).dimmed()
            ));
        }
        for (label, files) in [
            ("Ambiguous ledger rows", &cov.ambiguous_files),
            ("Unaccounted files", &cov.unaccounted_files),
            ("Skipped without reason", &cov.skipped_without_reason),
        ] {
            if !files.is_empty() {
                let list = sanitize_terminal_text(&files.join(", "), false);
                out.push_str(&format!(
                    "  {} {}: {}\n",
                    cross_glyph.red(),
                    label.bold(),
                    list
                ));
            }
        }
        if !cov.not_reviewable_by_batch.is_empty()
            || !cov.ambiguous_files.is_empty()
            || !cov.unaccounted_files.is_empty()
            || !cov.skipped_without_reason.is_empty()
        {
            out.push('\n');
        }
    }

    if let Some(found) = &bundle.anchored_findings {
        out.push_str(&format!(
            "{} ({})\n\n",
            "Confirmed Findings".bold(),
            found.len()
        ));
        if found.is_empty() {
            out.push_str(&format!(
                "  {} {}\n\n",
                check_glyph.green().bold(),
                "0 confirmed findings.".green()
            ));
        } else {
            for (idx, f) in found.iter().enumerate() {
                out.push_str(&format_finding_card_ansi(
                    idx,
                    found.len(),
                    f,
                    &art,
                    width,
                    None,
                ));
            }
        }
    }

    // trace:TASK-3977 TASK-3674 | ai:codex
    if let Some(context) = &bundle.codegraph_context {
        let section = format_codegraph_batch_context_markdown(context, None);
        out.push_str(&sanitize_terminal_text(&section, true));
    }

    if let Some(adv) = &bundle.adversarial {
        if let Some(note) = &adv.note {
            out.push_str(&format!(
                "Challenger note: {}\n\n",
                sanitize_terminal_text(note, true)
            ));
        }
        if let Some(cause) = &adv.challenger_unavailable {
            out.push_str(&format!(
                "{} {}: {}\n\n",
                warn_glyph.yellow().bold(),
                "Challenger unavailable".yellow().bold(),
                sanitize_terminal_text(cause, false).dimmed()
            ));
        }
        if !adv.unchallenged.is_empty() {
            out.push_str(&format!(
                "{} ({})\n\n",
                "Unchallenged Finder Findings".yellow().bold(),
                adv.unchallenged.len()
            ));
            for (idx, f) in adv.unchallenged.iter().enumerate() {
                out.push_str(&format_finding_card_ansi(
                    idx,
                    adv.unchallenged.len(),
                    f,
                    &art,
                    width,
                    Some("UNCHALLENGED"),
                ));
            }
        }
        if !adv.refuted.is_empty() {
            out.push_str(&format!(
                "{}\n",
                format!("Suppressed by Challenger ({})", adv.refuted.len())
                    .dimmed()
                    .bold()
            ));
            for r in &adv.refuted {
                let path_clean = sanitize_terminal_text(&r.finding.path, false);
                let (s_line, e_line) = finding_line_range(&r.finding);
                let span_label = format_line_suffix(s_line, e_line);
                let sev_clean =
                    sanitize_terminal_text(&r.finding.severity, false).to_ascii_uppercase();
                let cat_clean = sanitize_terminal_text(&r.finding.category, false);
                let msg_clean = sanitize_terminal_text(&r.finding.message, false);
                let reason_clean = sanitize_terminal_text(&r.reason, false);
                out.push_str(&format!(
                    "  {} {}\n    {}\n",
                    bullet_glyph.dimmed(),
                    format!("[{sev_clean}] {cat_clean} in {path_clean}{span_label} — {msg_clean}")
                        .dimmed(),
                    format!("Reason: {reason_clean}").dimmed()
                ));
            }
            out.push('\n');
        }
    }

    if !bundle.linked_specs.is_empty() {
        out.push_str(&format!(
            "{} ({})\n",
            "Linked AIDA Requirement Acceptance Criteria".bold(),
            bundle.linked_specs.len()
        ));
        for spec in &bundle.linked_specs {
            let id_clean = sanitize_terminal_text(
                &aida_core::node_alias::display_spec_id(&spec.spec_id),
                false,
            );
            let title_clean = sanitize_terminal_text(&spec.title, false);
            let status_clean = sanitize_terminal_text(&spec.status, false);
            out.push_str(&format!(
                "  {} {} — {} ({})\n",
                bullet_glyph.dimmed(),
                id_clean.bold(),
                title_clean,
                status_clean.dimmed()
            ));
            let acc_clean = sanitize_terminal_text(&spec.acceptance_markdown, true);
            if acc_clean.trim().is_empty() {
                out.push_str(&format!(
                    "    {}\n",
                    "No acceptance criteria; the review checks only general quality.".dimmed()
                ));
            } else {
                for line in acc_clean.lines() {
                    out.push_str(&format!("    {}\n", line.dimmed()));
                }
            }
        }
        out.push('\n');
    }

    if !bundle.inventory.reviewable_files.is_empty() {
        out.push_str(&format!(
            "{} ({})\n",
            "Reviewable File Inventory".bold(),
            bundle.inventory.reviewable_files.len()
        ));
        for f in &bundle.inventory.reviewable_files {
            let trace_label = if f.has_trace_comment {
                "trace:yes".green().to_string()
            } else {
                "trace:no".dimmed().to_string()
            };
            out.push_str(&format!(
                "  {} {} ({}, +{} / -{}, ~{} tok, playbook:{}, {})\n",
                bullet_glyph.dimmed(),
                sanitize_terminal_text(&f.path, false).bold(),
                f.kind.as_str(),
                f.additions,
                f.deletions,
                f.estimated_tokens,
                sanitize_terminal_text(&f.playbook_id, false),
                trace_label
            ));
        }
        out.push('\n');
    }

    if !bundle.batches.is_empty() {
        out.push_str(&format!(
            "{} ({})\n",
            "Token-Budgeted Semantic Review Batches".bold(),
            bundle.batches.len()
        ));
        for b in &bundle.batches {
            let label_clean = sanitize_terminal_text(&b.label, false);
            let pbs_clean = sanitize_terminal_text(&b.playbook_ids.join(", "), false);
            out.push_str(&format!(
                "  {} Batch {} — {} (~{} tokens, playbooks: {})\n",
                bullet_glyph.dimmed(),
                b.batch_index,
                label_clean.bold(),
                b.estimated_tokens,
                pbs_clean
            ));
            for path in &b.files {
                out.push_str(&format!(
                    "      - {}\n",
                    sanitize_terminal_text(path, false)
                ));
            }
        }
        out.push('\n');
    }

    if !bundle.playbooks.is_empty() {
        out.push_str(&format!(
            "{} ({})\n",
            "Active Path-Scoped Review Playbooks".bold(),
            bundle.playbooks.len()
        ));
        for pb in &bundle.playbooks {
            out.push_str(&format!(
                "  {} {} — {} ({})\n",
                bullet_glyph.dimmed(),
                sanitize_terminal_text(&pb.id, false).bold(),
                sanitize_terminal_text(&pb.title, false),
                sanitize_terminal_text(&pb.pattern, false).dimmed()
            ));
            let chk_clean = sanitize_terminal_text(&pb.checklist, true);
            for line in chk_clean.lines() {
                if !line.trim().is_empty() {
                    out.push_str(&format!("    {}\n", line.dimmed()));
                }
            }
        }
        out.push('\n');
    }

    if !bundle.inventory.excluded_files.is_empty() {
        out.push_str(&format!(
            "{} ({})\n",
            "Excluded Files".bold(),
            bundle.inventory.excluded_files.len()
        ));
        for ex in &bundle.inventory.excluded_files {
            out.push_str(&format!(
                "  {} {} ({}) -> {}\n",
                bullet_glyph.dimmed(),
                sanitize_terminal_text(&ex.path, false),
                ex.kind.as_str(),
                sanitize_terminal_text(&ex.reason, false).dimmed()
            ));
        }
        out.push('\n');
    }

    if let Some(tel) = &bundle.telemetry {
        out.push_str(&format!(
            "{}  {}\n",
            "Telemetry:".dimmed().bold(),
            format!(
                "{} ms total | ~{} in / ~{} out tok (${:.5} USD) | {}->{} findings ({}% suppressed) | {}% exact anchor",
                tel.total_elapsed_ms,
                tel.estimated_input_tokens,
                tel.estimated_output_tokens,
                tel.estimated_cost_usd,
                tel.pass1_candidate_findings,
                tel.confirmed_findings,
                tel.false_positive_suppression_pct,
                tel.exact_anchor_rate_pct
            )
            .dimmed()
        ));
    }

    out
}

/// Render [`ReviewPreparationBundle`] as a self-contained, zero-external-dependency
/// interactive HTML report styled after `docs/showcase/code-review.html` and
/// `docs/showcase/reviewbench-report.html`.
///
/// Security guarantee: every dynamic string from the repository or review runner
/// is escaped via [`escape_html_text`] so arbitrary HTML/JS in findings, code
/// snippets, file paths, or commit messages renders strictly as inert text, and
/// a restrictive `Content-Security-Policy` meta tag blocks all external resources.
// trace:STORY-3283 | ai:antigravity
pub(crate) fn render_bundle_html(
    bundle: &ReviewPreparationBundle,
    explicit_sarif_written: bool,
) -> String {
    let mode_esc = escape_html_text(&bundle.mode);
    let mb_esc = bundle
        .merge_base
        .as_deref()
        .map(escape_html_text)
        .unwrap_or_else(|| "none".to_string());
    let head_esc = bundle
        .head_ref
        .as_deref()
        .map(escape_html_text)
        .unwrap_or_else(|| "WORKTREE".to_string());
    let inv_sha_esc = escape_html_text(&bundle.inventory.inventory_sha256);
    let inv_short_esc = escape_html_text(&truncate_chars(&bundle.inventory.inventory_sha256, 16));

    let confirmed = bundle.anchored_findings.as_deref().unwrap_or_default();
    let unchallenged = bundle
        .adversarial
        .as_ref()
        .map(|a| a.unchallenged.as_slice())
        .unwrap_or_default();
    let refuted = bundle
        .adversarial
        .as_ref()
        .map(|a| a.refuted.as_slice())
        .unwrap_or_default();

    let mut crit_high_count = 0usize;
    let mut med_count = 0usize;
    let mut low_count = 0usize;
    for f in confirmed.iter().chain(unchallenged.iter()) {
        match f.severity.trim().to_ascii_lowercase().as_str() {
            "critical" | "high" => crit_high_count += 1,
            "medium" => med_count += 1,
            _ => low_count += 1,
        }
    }
    let total_active_findings = confirmed.len() + unchallenged.len();

    let (cov_value, cov_badge_cls, cov_foot) = if bundle.nothing_to_review.is_some() {
        (
            "0 files".to_string(),
            "badge-warn",
            "Nothing to review (not a pass)".to_string(),
        )
    } else if let Some(cov) = &bundle.coverage_verification {
        (
            format!("{}%", cov.coverage_rate_pct),
            if cov.passed {
                "badge-elite"
            } else {
                "badge-crit"
            },
            format!(
                "{} ({} / {} files)",
                if cov.passed { "Passed" } else { "Failed" },
                cov.reviewed_count,
                cov.total_reviewable
            ),
        )
    } else {
        (
            format!("{}", bundle.inventory.reviewable_files.len()),
            "badge-info",
            format!("{} batches prepared", bundle.batches.len()),
        )
    };

    let (anchor_rate_val, cost_val, duration_val) = if let Some(tel) = &bundle.telemetry {
        (
            format!("{}%", tel.exact_anchor_rate_pct),
            format!("${:.4}", tel.estimated_cost_usd),
            format!("{:.1} s", tel.total_elapsed_ms as f64 / 1000.0),
        )
    } else {
        ("100%".to_string(), "$0.0000".to_string(), "—".to_string())
    };

    let mut findings_cards_html = String::new();
    if total_active_findings == 0 {
        findings_cards_html.push_str(
            r#"<div class="card"><p style="margin:0;color:var(--emerald);font-weight:600;">✓ No confirmed findings in this review scope.</p></div>"#,
        );
    } else {
        for (idx, (f, is_unchallenged)) in confirmed
            .iter()
            .map(|f| (f, false))
            .chain(unchallenged.iter().map(|f| (f, true)))
            .enumerate()
        {
            let sev_norm = match f.severity.trim().to_ascii_lowercase().as_str() {
                "critical" => "critical",
                "high" => "high",
                "medium" => "medium",
                _ => "low",
            };
            let sev_badge_cls = match sev_norm {
                "critical" | "high" => "badge-crit",
                "medium" => "badge-warn",
                _ => "badge-info",
            };
            let sev_esc = escape_html_text(&f.severity.to_ascii_uppercase());
            let cat_esc = escape_html_text(if f.category.trim().is_empty() {
                "general"
            } else {
                f.category.trim()
            });
            let path_esc = escape_html_text(&f.path);
            let (start_line, end_line) = finding_line_range(f);
            let span_esc = format_line_suffix(start_line, end_line);
            let anchor_esc = escape_html_text(f.anchor_status.as_deref().unwrap_or("unanchored"));
            let unchallenged_badge = if is_unchallenged {
                r#" <span class="badge badge-warn">Unchallenged</span>"#
            } else {
                ""
            };
            let msg_esc = escape_html_text(&f.message);

            let mut snippet_html = String::new();
            if let Some(snippet) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
                let base_line = start_line.unwrap_or(1).max(1);
                let mut rows = String::new();
                for (offset, line) in snippet.lines().enumerate() {
                    let ln = base_line + offset;
                    let line_esc = escape_html_text(line);
                    rows.push_str(&format!(
                        r#"<div class="code-line"><span class="ln">{ln:>4}</span><span class="lc">{line_esc}</span></div>"#
                    ));
                }
                snippet_html.push_str(&format!(
                    r#"<div class="code-block"><div class="code-kicker">Anchored Code ({path_esc}{span_esc} · anchor:{anchor_esc})</div><pre class="numbered-pre">{rows}</pre></div>"#
                ));
            }
            if let Some(suggest) = f
                .suggestion_code
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let suggest_esc = escape_html_text(suggest);
                snippet_html.push_str(&format!(
                    r#"<div class="code-block suggest-block"><div class="code-kicker">Suggested Fix</div><pre><code>{suggest_esc}</code></pre></div>"#
                ));
            }

            findings_cards_html.push_str(&format!(
                r#"<article class="card finding-card" data-severity="{sev_norm}">
  <div class="card-header">
    <div>
      <h3 class="card-title"><span class="badge {sev_badge_cls}">{sev_esc}</span> <span class="badge badge-info">{cat_esc}</span>{unchallenged_badge} <code>{path_esc}{span_esc}</code></h3>
      <p class="card-subtitle">FINDING #{num} · ANCHOR: {anchor_esc}</p>
    </div>
  </div>
  <p class="finding-msg">{msg_esc}</p>
  {snippet_html}
</article>"#,
                num = idx + 1
            ));
        }
    }

    // trace:TASK-3977 | ai:codex
    let sarif_written = explicit_sarif_written
        || bundle
            .telemetry
            .as_ref()
            .is_some_and(|t| t.sarif_archive_path.is_some());
    // trace:TASK-3679 | ai:codex
    let refuted_badge = if sarif_written {
        "SARIF suppressions (§3.27.23)"
    } else {
        "Challenger review"
    };
    let challenger_note_html = bundle.adversarial.as_ref().and_then(|adv| adv.note.as_deref())
        .map(|note| format!(r#"<section class="card"><h3>Challenger note</h3><p class="finding-msg">{}</p></section>"#, escape_html_text(note)))
        .unwrap_or_default();
    let codegraph_html = bundle.codegraph_context.as_ref()
        .map(|context| format_codegraph_batch_context_markdown(context, None))
        .filter(|section| !section.is_empty())
        .map(|section| format!(r#"<section class="card" aria-label="CodeGraph context"><pre class="finding-msg">{}</pre></section>"#, escape_html_text(&section)))
        .unwrap_or_default();

    let mut refuted_drawer_html = String::new();
    if !refuted.is_empty() {
        let mut items = String::new();
        for (idx, r) in refuted.iter().enumerate() {
            let sev_esc = escape_html_text(&r.finding.severity.to_ascii_uppercase());
            let cat_esc = escape_html_text(&r.finding.category);
            let path_esc = escape_html_text(&r.finding.path);
            let (s_line, e_line) = finding_line_range(&r.finding);
            let span_esc = format_line_suffix(s_line, e_line);
            let msg_esc = escape_html_text(&r.finding.message);
            let reason_esc = escape_html_text(&r.reason);
            let row_num = idx + 1;
            items.push_str(&format!(
                r#"<tr>
  <td><strong>D{row_num}</strong></td>
  <td><span class="badge badge-warn">{sev_esc}</span> <code>{cat_esc}</code></td>
  <td><code>{path_esc}{span_esc}</code></td>
  <td>{msg_esc}</td>
  <td>{reason_esc}</td>
</tr>"#
            ));
        }
        refuted_drawer_html.push_str(&format!(
            r#"<details class="card refuted-drawer">
  <summary class="drawer-summary">
    <span><strong>Refuted / Suppressed by Challenger ({count})</strong> — filtered out under the 3-condition rubric</span>
    <span class="badge badge-info">Click to Expand ▾</span>
  </summary>
  <div class="table-wrap" style="margin-top:16px;">
    <table>
      <thead>
        <tr><th>#</th><th>Severity / Category</th><th>Location</th><th>Pass-1 Candidate Summary</th><th>Challenger Refutation Reason</th></tr>
      </thead>
      <tbody>{items}</tbody>
    </table>
  </div>
</details>"#,
            count = refuted.len()
        ));
    }

    let mut inv_rows_html = String::new();
    for f in &bundle.inventory.reviewable_files {
        let path_esc = escape_html_text(&f.path);
        let kind_esc = escape_html_text(f.kind.as_str());
        let pb_esc = escape_html_text(&f.playbook_id);
        let trace_badge = if f.has_trace_comment {
            r#"<span class="badge badge-elite">trace:yes</span>"#
        } else {
            r#"<span class="badge badge-warn">trace:no</span>"#
        };
        inv_rows_html.push_str(&format!(
            r#"<tr>
  <td><code>{path_esc}</code></td>
  <td>{kind_esc}</td>
  <td>+{add} / -{del}</td>
  <td>~{tok} tok</td>
  <td><code>{pb_esc}</code></td>
  <td>{trace_badge}</td>
</tr>"#,
            add = f.additions,
            del = f.deletions,
            tok = f.estimated_tokens
        ));
    }
    if inv_rows_html.is_empty() {
        inv_rows_html.push_str(
            r#"<tr><td colspan="6" style="color:var(--ink-secondary);">No reviewable files in scope.</td></tr>"#,
        );
    }

    let telemetry_html = if let Some(tel) = &bundle.telemetry {
        let rev_id_esc = escape_html_text(&tel.review_id);
        let arm_esc = escape_html_text(&tel.ab_arm);
        let finder_esc = escape_html_text(tel.finder_agent.as_deref().unwrap_or("none"));
        let chall_esc = escape_html_text(tel.challenger_agent.as_deref().unwrap_or("none"));
        format!(
            r#"<div class="card">
  <div class="card-header">
    <div>
      <h3 class="card-title">Review Telemetry, Latency &amp; Token/Cost Ledger</h3>
      <p class="card-subtitle">REVIEW ID: <code>{rev_id_esc}</code> · A/B ARM: <code>{arm_esc}</code></p>
    </div>
    <span class="badge badge-elite">Severity-Weighted Score: {score}</span>
  </div>
  <div class="table-wrap">
    <table>
      <thead>
        <tr><th>Finder Seat</th><th>Challenger Seat</th><th>Prepare (ms)</th><th>Finder (ms)</th><th>Challenger (ms)</th><th>Total (ms)</th><th>Input / Output Tokens</th><th>Est. Cost (USD)</th><th>Candidates → Confirmed</th></tr>
      </thead>
      <tbody>
        <tr>
          <td><code>{finder_esc}</code></td>
          <td><code>{chall_esc}</code></td>
          <td>{prep_ms} ms</td>
          <td>{find_ms} ms</td>
          <td>{chal_ms} ms</td>
          <td><strong>{tot_ms} ms</strong></td>
          <td>~{in_tok} / ~{out_tok}</td>
          <td><strong>${cost:.5}</strong></td>
          <td>{cand} → <strong>{conf}</strong> ({supp}% pruned)</td>
        </tr>
      </tbody>
    </table>
  </div>
</div>"#,
            score = tel.severity_weighted_score,
            prep_ms = tel.prepare_elapsed_ms,
            find_ms = tel.finder_elapsed_ms,
            chal_ms = tel.challenger_elapsed_ms,
            tot_ms = tel.total_elapsed_ms,
            in_tok = tel.estimated_input_tokens,
            out_tok = tel.estimated_output_tokens,
            cost = tel.estimated_cost_usd,
            cand = tel.pass1_candidate_findings,
            conf = tel.confirmed_findings,
            supp = tel.false_positive_suppression_pct,
        )
    } else {
        String::new()
    };

    let nothing_banner_html = if let Some(why) = &bundle.nothing_to_review {
        let why_esc = escape_html_text(why);
        format!(
            r#"<div class="card" style="border-left:4px solid var(--amber);">
  <h3 class="card-title">Nothing to Review (Not a Pass)</h3>
  <p style="margin:8px 0 0;">{why_esc}</p>
</div>"#
        )
    } else if !bundle.unreviewed().is_empty() {
        let why = crate::review_prepare::unreviewed_message(bundle.unreviewed());
        format!("<pre>{}</pre>", escape_html_text(&why))
    } else {
        String::new()
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en" data-theme="paper">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'" />
  <title>AIDA Deterministic Code Review Report — {mode_esc}</title>
  <style>
    :root, [data-theme="paper"] {{
      --bg: #f4f1e9; --bg-elevated: #fbf9f4; --bg-panel: #eae5d9; --bg-dark-card: #232a26;
      --ink: #252a26; --ink-secondary: #5a6057; --line: #d5d0c3;
      --accent: #ba3916; --emerald: #1b6b4c; --emerald-soft: rgba(27, 107, 76, 0.13);
      --amber: #b4650c; --amber-soft: rgba(180, 101, 12, 0.14);
      --crimson: #a82020; --crimson-soft: rgba(168, 32, 32, 0.13);
      --blue: #235789; --blue-soft: rgba(35, 87, 137, 0.13);
      --shadow: 0 8px 28px rgba(37, 42, 38, 0.06);
      --mono: "SFMono-Regular", Consolas, "Liberation Mono", Menlo, monospace;
      --sans: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
      --serif: Georgia, "Times New Roman", Times, serif;
    }}
    [data-theme="terminal"] {{
      --bg: #111513; --bg-elevated: #181d1a; --bg-panel: #1f2622; --bg-dark-card: #0c0f0d;
      --ink: #ece9e0; --ink-secondary: #adb3aa; --line: #2c3530;
      --accent: #ff7849; --emerald: #3dd68c; --emerald-soft: rgba(61, 214, 140, 0.15);
      --amber: #f5a623; --amber-soft: rgba(245, 166, 35, 0.16);
      --crimson: #ff5c5c; --crimson-soft: rgba(255, 92, 92, 0.16);
      --blue: #58a6ff; --blue-soft: rgba(88, 166, 255, 0.16);
      --shadow: 0 10px 32px rgba(0, 0, 0, 0.4);
    }}
    * {{ box-sizing: border-box; }}
    body {{ margin: 0; background: var(--bg); color: var(--ink); font-family: var(--sans); font-size: 15px; line-height: 1.6; }}
    code {{ font-family: var(--mono); font-size: 0.9em; background: var(--bg-panel); padding: 1px 5px; border-radius: 2px; }}
    .shell {{ max-width: 1320px; width: calc(100% - 48px); margin: 0 auto; padding-bottom: 64px; }}
    .topbar {{ position: sticky; top: 0; z-index: 100; background: var(--bg); border-bottom: 1px solid var(--line); padding: 14px 0; }}
    .topbar-inner {{ display: flex; align-items: center; justify-content: space-between; gap: 16px; flex-wrap: wrap; }}
    .brand {{ font-weight: 750; font-size: 20px; display: flex; align-items: center; gap: 12px; }}
    .brand-sub {{ font-family: var(--mono); font-size: 11px; color: var(--ink-secondary); border-left: 1px solid var(--line); padding-left: 12px; font-weight: 500; }}
    .btn-ghost {{ background: var(--bg-elevated); color: var(--ink); border: 1px solid var(--line); padding: 6px 11px; font-family: var(--mono); font-size: 11px; cursor: pointer; }}
    .btn-ghost:hover, .btn-ghost.active {{ border-color: var(--accent); color: var(--accent); font-weight: 600; }}
    .hero {{ padding: 36px 0 24px; border-bottom: 1px solid var(--line); }}
    h1 {{ font-family: var(--serif); font-weight: 400; font-size: 36px; margin: 0 0 12px; letter-spacing: -1px; }}
    .meta-strip {{ display: flex; flex-wrap: wrap; gap: 10px 22px; padding: 12px 16px; background: var(--bg-panel); border-left: 3px solid var(--accent); font-family: var(--mono); font-size: 11px; color: var(--ink-secondary); }}
    .kpi-grid {{ display: grid; grid-template-columns: repeat(6, 1fr); border: 1px solid var(--line); border-top: 0; background: var(--bg-elevated); margin-bottom: 32px; }}
    .kpi-cell {{ padding: 18px 16px; border-right: 1px solid var(--line); }}
    .kpi-cell:last-child {{ border-right: 0; }}
    .kpi-label {{ font-family: var(--mono); font-size: 10px; text-transform: uppercase; color: var(--ink-secondary); margin-bottom: 6px; }}
    .kpi-value {{ font-family: var(--serif); font-size: 28px; line-height: 1.05; margin-bottom: 6px; }}
    .badge {{ display: inline-block; padding: 2px 7px; font-family: var(--mono); font-size: 10px; font-weight: 600; text-transform: uppercase; border-radius: 2px; }}
    .badge-elite {{ background: var(--emerald-soft); color: var(--emerald); border: 1px solid rgba(27, 107, 76, 0.3); }}
    .badge-warn {{ background: var(--amber-soft); color: var(--amber); border: 1px solid rgba(180, 101, 12, 0.3); }}
    .badge-crit {{ background: var(--crimson-soft); color: var(--crimson); border: 1px solid rgba(168, 32, 32, 0.3); }}
    .badge-info {{ background: var(--blue-soft); color: var(--blue); border: 1px solid rgba(35, 87, 137, 0.3); }}
    .filter-bar {{ display: flex; align-items: center; gap: 8px; flex-wrap: wrap; margin-bottom: 20px; font-family: var(--mono); font-size: 11px; }}
    .card {{ background: var(--bg-elevated); border: 1px solid var(--line); padding: 22px; box-shadow: var(--shadow); margin-bottom: 20px; }}
    .card-header {{ display: flex; justify-content: space-between; align-items: flex-start; gap: 12px; margin-bottom: 12px; padding-bottom: 10px; border-bottom: 1px solid var(--line); flex-wrap: wrap; }}
    .card-title {{ font-family: var(--serif); font-size: 19px; font-weight: 400; margin: 0 0 4px; }}
    .card-subtitle {{ font-family: var(--mono); font-size: 10px; color: var(--ink-secondary); margin: 0; }}
    .finding-msg {{ white-space: pre-wrap; margin: 0 0 12px; }}
    .code-block {{ margin-top: 12px; border: 1px solid #353d38; background: #141816; color: #ece9e0; }}
    .code-kicker {{ font-family: var(--mono); font-size: 10px; padding: 6px 12px; background: #1d2320; color: #adb3aa; border-bottom: 1px solid #353d38; }}
    .numbered-pre {{ margin: 0; padding: 10px 0; font-family: var(--mono); font-size: 12px; overflow-x: auto; }}
    .code-line {{ display: flex; padding: 1px 14px; }}
    .code-line .ln {{ color: #7b8278; min-width: 44px; padding-right: 12px; user-select: none; text-align: right; border-right: 1px solid #2c3530; margin-right: 12px; }}
    .code-line .lc {{ white-space: pre; }}
    .drawer-summary {{ cursor: pointer; display: flex; justify-content: space-between; align-items: center; gap: 12px; font-family: var(--sans); }}
    .table-wrap {{ overflow-x: auto; }}
    table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
    th, td {{ padding: 10px 12px; text-align: left; border-bottom: 1px solid var(--line); vertical-align: top; }}
    th {{ font-family: var(--mono); font-size: 10px; text-transform: uppercase; color: var(--ink-secondary); background: var(--bg-panel); }}
    @media (max-width: 960px) {{ .kpi-grid {{ grid-template-columns: repeat(2, 1fr); }} }}
  </style>
</head>
<body>
  <header class="topbar">
    <div class="shell topbar-inner" style="padding-bottom:0;">
      <div class="brand">
        <span>AIDA</span>
        <span class="brand-sub">DETERMINISTIC CODE REVIEW REPORT</span>
      </div>
      <div>
        <button class="btn-ghost" id="theme-toggle" type="button">◐ Toggle Paper / Terminal Theme</button>
      </div>
    </div>
  </header>
  <main class="shell">
    <section class="hero">
      <h1>AIDA Code Review Report</h1>
      <div class="meta-strip">
        <div><strong>MODE:</strong> <code>{mode_esc}</code></div>
        <div><strong>MERGE BASE:</strong> <code>{mb_esc}</code></div>
        <div><strong>HEAD:</strong> <code>{head_esc}</code></div>
        <div><strong>INVENTORY SHA-256:</strong> <code title="{inv_sha_esc}">{inv_short_esc}</code></div>
      </div>
    </section>

    <section class="kpi-grid" aria-label="Review Key Metrics">
      <div class="kpi-cell">
        <div class="kpi-label">File Coverage</div>
        <div class="kpi-value">{cov_value}</div>
        <div><span class="badge {cov_badge_cls}">{cov_foot}</span></div>
      </div>
      <div class="kpi-cell">
        <div class="kpi-label">Confirmed Findings</div>
        <div class="kpi-value">{total_active_findings}</div>
        <div><span class="badge badge-info">{crit_high_count} High/Crit · {med_count} Med · {low_count} Low</span></div>
      </div>
      <div class="kpi-cell">
        <div class="kpi-label">Refuted by Challenger</div>
        <div class="kpi-value">{refuted_len}</div>
        <div><span class="badge badge-elite">{refuted_badge}</span></div>
      </div>
      <div class="kpi-cell">
        <div class="kpi-label">Exact Line Anchor</div>
        <div class="kpi-value">{anchor_rate_val}</div>
        <div><span class="badge badge-elite">2-Pass Snippet Anchor</span></div>
      </div>
      <div class="kpi-cell">
        <div class="kpi-label">Review Duration</div>
        <div class="kpi-value">{duration_val}</div>
        <div><span class="badge badge-info">{batches_len} Batches</span></div>
      </div>
      <div class="kpi-cell">
        <div class="kpi-label">Estimated Cost</div>
        <div class="kpi-value">{cost_val}</div>
        <div><span class="badge badge-info">Token Telemetry</span></div>
      </div>
    </section>

    {nothing_banner_html}

    <section aria-label="Confirmed Findings">
      <div class="filter-bar" role="group" aria-label="Filter findings by severity">
        <span>FILTER SEVERITY:</span>
        <button class="btn-ghost active" type="button" data-sev-filter="all">All ({total_active_findings})</button>
        <button class="btn-ghost" type="button" data-sev-filter="high">High / Critical ({crit_high_count})</button>
        <button class="btn-ghost" type="button" data-sev-filter="medium">Medium ({med_count})</button>
        <button class="btn-ghost" type="button" data-sev-filter="low">Low ({low_count})</button>
      </div>
      <div id="findings-list">
        {findings_cards_html}
      </div>
    </section>

    {challenger_note_html}
    {refuted_drawer_html}
    {codegraph_html}

    <section class="card" aria-label="Reviewable File Inventory">
      <div class="card-header">
        <div>
          <h3 class="card-title">Reviewable File Inventory ({files_len} files)</h3>
          <p class="card-subtitle">100% ACCOUNTABILITY REQUIRED · SEALED INVENTORY SHA-256: <code>{inv_sha_esc}</code></p>
        </div>
      </div>
      <div class="table-wrap">
        <table>
          <thead>
            <tr><th>File Path</th><th>Change Kind</th><th>Diff Lines</th><th>Est. Tokens</th><th>Playbook</th><th>AIDA Trace</th></tr>
          </thead>
          <tbody>{inv_rows_html}</tbody>
        </table>
      </div>
    </section>

    {telemetry_html}
  </main>
  <script>
    const themeBtn = document.getElementById('theme-toggle');
    themeBtn?.addEventListener('click', () => {{
      const root = document.documentElement;
      const next = root.getAttribute('data-theme') === 'terminal' ? 'paper' : 'terminal';
      root.setAttribute('data-theme', next);
    }});
    const filterBtns = Array.from(document.querySelectorAll('[data-sev-filter]'));
    const cards = Array.from(document.querySelectorAll('.finding-card'));
    filterBtns.forEach(btn => {{
      btn.addEventListener('click', () => {{
        filterBtns.forEach(b => b.classList.remove('active'));
        btn.classList.add('active');
        const target = btn.getAttribute('data-sev-filter');
        cards.forEach(card => {{
          const sev = card.getAttribute('data-severity');
          const show = target === 'all' || (target === 'high' ? (sev === 'high' || sev === 'critical') : sev === target);
          card.style.display = show ? '' : 'none';
        }});
      }});
    }});
  </script>
</body>
</html>"#,
        refuted_len = refuted.len(),
        batches_len = bundle.batches.len(),
        files_len = bundle.inventory.reviewable_files.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::review_challenger::{AdversarialSummary, RefutedFinding};
    use crate::review_prepare::LinkedSpecAcceptance;
    use aida_core::review_engine::{
        AnchoredSpan, ClassifiedInventory, CoverageVerificationReport, ExcludedFile,
        FileChangeKind, ResolvedPlaybook, ReviewBatch, ReviewableFile,
    };

    fn sample_bundle() -> ReviewPreparationBundle {
        let finding = RawReviewFinding {
            path: "src/auth.rs".into(),
            severity: "high".into(),
            category: "security".into(),
            message: "Unvalidated token".into(),
            existing_code: Some("let tok = req.header(\"auth\");\nverify(tok);".into()),
            suggestion_code: Some("let tok = validate(req.header(\"auth\"))?;".into()),
            start_line: Some(84),
            end_line: Some(85),
            resolved_span: Some(AnchoredSpan {
                start_line: 84,
                end_line: 85,
                match_kind: "exact".into(),
            }),
            anchor_status: Some("exact".into()),
        };
        let refuted_finding = RawReviewFinding {
            path: "src/lib.rs".into(),
            severity: "low".into(),
            category: "style".into(),
            message: "Minor naming nit".into(),
            existing_code: None,
            suggestion_code: None,
            start_line: Some(12),
            end_line: Some(12),
            resolved_span: None,
            anchor_status: None,
        };
        ReviewPreparationBundle {
            mode: "range".into(),
            base_ref: Some("main".into()),
            head_ref: Some("feature/cafée-branch".into()),
            merge_base: Some("1234567890abcdef".into()),
            inventory: ClassifiedInventory {
                reviewable_files: vec![ReviewableFile {
                    path: "src/auth.rs".into(),
                    old_path: None,
                    kind: FileChangeKind::Modified,
                    additions: 10,
                    deletions: 2,
                    estimated_tokens: 120,
                    playbook_id: "rust".into(),
                    has_trace_comment: true,
                }],
                unreviewed_files: Vec::new(),
                excluded_files: vec![ExcludedFile {
                    path: "Cargo.lock".into(),
                    kind: FileChangeKind::Modified,
                    reason: "generated_or_lockfile".into(),
                }],
                inventory_sha256: "abcdef0123456789abcdef0123456789".into(),
            },
            batches: vec![ReviewBatch {
                chunk: None,
                batch_index: 1,
                label: "playbook:rust".into(),
                playbook_ids: vec!["rust".into()],
                files: vec!["src/auth.rs".into()],
                estimated_tokens: 120,
            }],
            playbooks: vec![ResolvedPlaybook {
                id: "rust".into(),
                title: "Rust Safety".into(),
                pattern: "*.rs".into(),
                checklist: "- Check error paths".into(),
                active_facets: Vec::new(),
            }],
            linked_specs: vec![LinkedSpecAcceptance {
                spec_id: "STORY-42".into(),
                title: "Auth hardening".into(),
                status: "Approved".into(),
                acceptance_markdown: "- Validate header tokens".into(),
            }],
            codegraph_context: None,
            coverage_verification: Some(CoverageVerificationReport {
                passed: true,
                not_reviewable_by_batch: Vec::new(),
                total_reviewable: 1,
                reviewed_count: 1,
                skipped_count: 0,
                ambiguous_files: Vec::new(),
                unaccounted_files: Vec::new(),
                skipped_without_reason: Vec::new(),
                coverage_rate_pct: 100,
            }),
            anchored_findings: Some(vec![finding]),
            adversarial: Some(AdversarialSummary {
                challenger_agent: Some("codex".into()),
                challenger_effort: Some("high".into()),
                refuted: vec![RefutedFinding {
                    finding: refuted_finding,
                    reason: "Guarded by caller".into(),
                }],
                ..Default::default()
            }),
            nothing_to_review: None,
            resolved_runner_program: None,
            second_finder_program: None,
            telemetry: None,
        }
    }

    // trace:TASK-3977 | ai:codex
    #[test]
    fn report_preserves_optional_context_and_reports_written_sarif() {
        use aida_core::review_engine::{CodegraphFileFanIn, CodegraphReviewContext};
        let mut bundle = sample_bundle();
        bundle.adversarial.as_mut().unwrap().note = Some("Check <owner>\x1b[2J now".into());
        bundle.codegraph_context = Some(CodegraphReviewContext {
            file_fan_in: vec![CodegraphFileFanIn {
                file_path: "src/<entry>.rs".into(),
                distinct_caller_files: 3,
                inbound_edges: 4,
                is_high_fan_in_hub: false,
            }],
            ..Default::default()
        });
        let cards = render_bundle_human_cards(&bundle, None);
        assert!(cards.contains("Challenger note: Check <owner> now"));
        assert!(cards.contains("src/<entry>.rs") && cards.contains("4 inbound AST edges"));
        let html = render_bundle_html(&bundle, false);
        assert!(html.contains("Check &lt;owner&gt;") && html.contains("src/&lt;entry&gt;.rs"));
        assert!(html.contains(r#"<meta http-equiv="Content-Security-Policy""#));
        assert!(!html.contains("SARIF"));
        assert!(render_bundle_html(&bundle, true).contains("SARIF suppressions (§3.27.23)"));
    }

    // trace:TASK-3674 | ai:codex
    #[test]
    fn task3674_terminal_cards_render_optional_review_context() {
        use aida_core::review_engine::{CodegraphFileFanIn, CodegraphReviewContext};
        let mut bundle = sample_bundle();
        let heading = "CodeGraph AST Blast-Radius & Cross-File Caller/Callee Context";
        let cards = render_bundle_human_cards(&bundle, None);
        assert!(!cards.contains("Challenger note:"));
        assert!(!cards.contains(heading));

        bundle.adversarial.as_mut().unwrap().note =
            Some("Vérify callers\n\x1b[2JCheck signatures".into());
        bundle.codegraph_context = Some(CodegraphReviewContext::default());
        let cards = render_bundle_human_cards(&bundle, None);
        assert!(cards.contains("Challenger note: Vérify callers\nCheck signatures"));
        assert!(!cards.contains("\x1b[2J"));
        assert!(!cards.contains(heading));

        let context = bundle.codegraph_context.as_mut().unwrap();
        context.file_fan_in = vec![
            CodegraphFileFanIn {
                file_path: "src/\u{202e}entrée.rs".into(),
                distinct_caller_files: 3,
                inbound_edges: 4,
                is_high_fan_in_hub: true,
            },
            CodegraphFileFanIn {
                file_path: "src/parse.rs".into(),
                distinct_caller_files: 1,
                inbound_edges: 2,
                is_high_fan_in_hub: false,
            },
        ];
        bundle.adversarial = None;
        let cards = render_bundle_human_cards(&bundle, None);
        assert_eq!(cards.matches(heading).count(), 1);
        assert!(cards.contains("src/entrée.rs") && !cards.contains('\u{202e}'));
        assert!(cards.contains("4 inbound AST edges") && cards.contains("[HIGH BLAST-RADIUS HUB]"));
        assert!(cards.contains("src/parse.rs") && cards.contains("2 inbound AST edges"));
        assert!(!cards.contains("Challenger note:"));
    }

    // trace:STORY-3283 | ai:antigravity
    #[test]
    fn story3283_stdout_mode_resolution_covers_tty_pipe_and_format_flags() {
        assert_eq!(
            resolve_review_prepare_stdout_mode(true, Some(crate::OutputFormat::Human), true),
            ReviewPrepareStdoutMode::Json
        );
        assert_eq!(
            resolve_review_prepare_stdout_mode(false, Some(crate::OutputFormat::Json), true),
            ReviewPrepareStdoutMode::Json
        );
        assert_eq!(
            resolve_review_prepare_stdout_mode(false, Some(crate::OutputFormat::Human), false),
            ReviewPrepareStdoutMode::HumanCards
        );
        assert_eq!(
            resolve_review_prepare_stdout_mode(false, Some(crate::OutputFormat::Toon), true),
            ReviewPrepareStdoutMode::Markdown
        );
        assert_eq!(
            resolve_review_prepare_stdout_mode(false, None, true),
            ReviewPrepareStdoutMode::HumanCards
        );
        assert_eq!(
            resolve_review_prepare_stdout_mode(false, None, false),
            ReviewPrepareStdoutMode::Markdown
        );
    }

    // trace:STORY-3283 | ai:antigravity
    #[test]
    fn story3283_ansi_osc_csi_injection_stripped_from_terminal_cards() {
        let hostile =
            "bad\x1b[2J\x1b]52;c;aGVsbG8=\x07\u{9b}31m\x00\x08\x7f\u{202e}text\tline\nnext";
        let single = sanitize_terminal_text(hostile, false);
        assert_eq!(single, "badtext line next");
        assert!(!single.contains('\x1b') && !single.contains('\u{9b}'));

        let multi = sanitize_terminal_text(hostile, true);
        assert_eq!(multi, "badtext    line\nnext");

        let mut bundle = sample_bundle();
        if let Some(findings) = &mut bundle.anchored_findings {
            findings[0].message = "Inject \x1b[31mCSI\x1b]0;title\x07 and \u{202e}bidi".into();
            findings[0].path = "src/\x1b[2Jauth.rs".into();
            findings[0].category = "sec\x1b[1murity".into();
        }
        colored::control::set_override(false);
        let cards = render_bundle_human_cards(&bundle, None);
        colored::control::unset_override();

        assert!(!cards.contains('\x1b'), "raw escape leaked: {cards}");
        assert!(!cards.contains('\u{9b}'), "8-bit CSI leaked: {cards}");
        assert!(!cards.contains('\u{202e}'), "bidi override leaked: {cards}");
        assert!(cards.contains("Inject CSI and bidi"), "{cards}");
        assert!(cards.contains("src/auth.rs:84-85"), "{cards}");
    }

    // trace:STORY-3283 | ai:antigravity
    #[test]
    fn story3283_html_escapes_script_and_quote_breaking_payloads_in_all_fields() {
        let payload = "<script>alert(\"xss\" & '1')</script>\x00\x07\u{202e}";
        assert_eq!(
            escape_html_text(payload),
            "&lt;script&gt;alert(&quot;xss&quot; &amp; &#39;1&#39;)&lt;/script&gt;"
        );

        let mut bundle = sample_bundle();
        bundle.mode = "range\" onload=\"alert(1)".into();
        bundle.head_ref = Some("<script>evil()</script>".into());
        bundle.inventory.reviewable_files[0].path = "src/\"><script>p()</script>.rs".into();
        bundle.inventory.reviewable_files[0].playbook_id = "rule'\"<id>".into();
        if let Some(findings) = &mut bundle.anchored_findings {
            findings[0].path = "src/\"><script>p()</script>.rs".into();
            findings[0].category = "bug\"><img src=x onerror=alert(1)>".into();
            findings[0].message = "msg <script>alert(\"m\" & '1')</script>".into();
            findings[0].existing_code =
                Some("let x = \"</script><script>alert(2)</script>\";".into());
        }
        if let Some(adv) = &mut bundle.adversarial {
            adv.refuted[0].reason = "refuted \"' <img src=x onerror=alert(3)>".into();
        }

        let html = render_bundle_html(&bundle, false);
        assert!(!html.contains("<script>evil()"), "{html}");
        assert!(!html.contains("<script>p()"), "{html}");
        assert!(!html.contains("<script>alert("), "{html}");
        assert!(!html.contains("<img src=x onerror="), "{html}");
        assert!(
            html.contains("&lt;script&gt;alert(&quot;m&quot; &amp; &#39;1&#39;)&lt;/script&gt;"),
            "{html}"
        );
        assert!(
            html.contains("&lt;img src=x onerror=alert(3)&gt;"),
            "{html}"
        );
    }

    // trace:STORY-3283 | ai:antigravity
    #[test]
    fn story3283_html_report_has_strict_csp_and_no_remote_assets() {
        let bundle = sample_bundle();
        let html = render_bundle_html(&bundle, false);
        assert!(
            html.contains("http-equiv=\"Content-Security-Policy\""),
            "{html}"
        );
        assert!(
            html.contains(
                "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'"
            ),
            "{html}"
        );
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "{html}"
        );
        assert!(!html.contains("<link "), "{html}");
        assert!(!html.contains("<script src="), "{html}");
        assert!(!html.contains("@import"), "{html}");
        assert!(
            !html.contains("STORY-3283"),
            "no internal spec ID in brand header: {html}"
        );
    }

    // trace:STORY-3283 | ai:antigravity
    #[test]
    fn story3283_golden_render_human_cards_and_html_for_small_bundle() {
        let bundle = sample_bundle();
        colored::control::set_override(false);
        let cards = render_bundle_human_cards(&bundle, None);
        colored::control::unset_override();

        // Non-ASCII ref (`feature/cafée-branch`, 12 chars = `feature/café`) truncates on char boundary without panicking.
        assert!(
            cards.contains("Range: 1234567890ab..feature/café"),
            "{cards}"
        );
        assert!(cards.contains("COVERAGE PASS (100% of 1 files)"), "{cards}");
        assert!(
            cards.contains("#1/1  HIGH  [security] src/auth.rs:84-85  (exact)"),
            "{cards}"
        );
        assert!(
            cards.contains("  84 ") && cards.contains("verify(tok);"),
            "{cards}"
        );
        // Refuted finding with resolved_span=None falls back to start_line=12.
        assert!(
            cards.contains("[LOW] style in src/lib.rs:12 — Minor naming nit"),
            "{cards}"
        );
        // Batch-planning sections are present in human cards too.
        assert!(
            cards.contains("Linked AIDA Requirement Acceptance Criteria (1)")
                && cards.contains("Token-Budgeted Semantic Review Batches (1)")
                && cards.contains("Active Path-Scoped Review Playbooks (1)")
                && cards.contains("- Check error paths")
                && cards.contains("Excluded Files (1)"),
            "{cards}"
        );

        let html = render_bundle_html(&bundle, false);
        assert!(html.contains("<td><strong>D1</strong></td>"), "{html}");
        assert!(
            html.contains("<td><code>src/lib.rs:12</code></td>"),
            "{html}"
        );
        assert!(html.contains("<code>src/auth.rs:84-85</code>"), "{html}");
    }
}
