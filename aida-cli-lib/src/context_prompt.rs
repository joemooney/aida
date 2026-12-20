use anyhow::Result;
use std::io::{BufRead, Write};

/// Deterministic help for consequential y/N prompts.
///
// trace:STORY-809 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContextCard {
    pub(crate) decision: String,
    pub(crate) provenance: Vec<String>,
    pub(crate) answers: Vec<String>,
    pub(crate) recommended_default: String,
}

impl ContextCard {
    pub(crate) fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("\nContext\n");
        out.push_str(&format!("  Deciding: {}\n", self.decision));
        if !self.provenance.is_empty() {
            out.push_str("  Provenance:\n");
            for line in &self.provenance {
                out.push_str(&format!("    - {line}\n"));
            }
        }
        if !self.answers.is_empty() {
            out.push_str("  Answers:\n");
            for line in &self.answers {
                out.push_str(&format!("    - {line}\n"));
            }
        }
        out.push_str(&format!(
            "  Recommended default: {}\n",
            self.recommended_default
        ));
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextPromptAnswer {
    Yes,
    No,
    Help,
    AskAi,
    Empty,
    Invalid,
}

fn parse_context_prompt_answer(raw: &str) -> ContextPromptAnswer {
    match raw.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ContextPromptAnswer::Yes,
        "n" | "no" => ContextPromptAnswer::No,
        "?" => ContextPromptAnswer::Help,
        "a" | "ai" | "ask-ai" => ContextPromptAnswer::AskAi,
        "" => ContextPromptAnswer::Empty,
        _ => ContextPromptAnswer::Invalid,
    }
}

fn prompt_suffix(default: bool, ask_ai: bool) -> String {
    let base = if default { "Y/n/?" } else { "y/N/?" };
    if ask_ai {
        format!("[{base}/a]")
    } else {
        format!("[{base}]")
    }
}

pub(crate) fn confirm_with_context(
    question: &str,
    default: bool,
    card: &ContextCard,
) -> Result<bool> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    confirm_with_context_io(question, default, card, &mut input, &mut output, None)
}

/// Strict form for authority-minting prompts: an answer counts only when its
/// line ends with a newline; EOF (with or without partial text) is `Ok(false)`.
// trace:TASK-4403 | ai:antigravity
pub(crate) fn confirm_with_context_strict(
    question: &str,
    default: bool,
    card: &ContextCard,
) -> Result<bool> {
    let (stdin, stdout) = (std::io::stdin(), std::io::stdout());
    confirm_with_context_io_mode(
        question,
        default,
        card,
        &mut stdin.lock(),
        &mut stdout.lock(),
        None,
        true,
    )
}

pub(crate) fn confirm_with_context_and_ai<F>(
    question: &str,
    default: bool,
    card: &ContextCard,
    mut ask_ai: F,
) -> Result<bool>
where
    F: FnMut(&mut dyn Write) -> Result<()>,
{
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    confirm_with_context_io(
        question,
        default,
        card,
        &mut input,
        &mut output,
        Some(&mut ask_ai),
    )
}

fn confirm_with_context_io<R: BufRead, W: Write>(
    question: &str,
    default: bool,
    card: &ContextCard,
    input: &mut R,
    output: &mut W,
    ask_ai: Option<&mut dyn FnMut(&mut dyn Write) -> Result<()>>,
) -> Result<bool> {
    confirm_with_context_io_mode(question, default, card, input, output, ask_ai, false)
}

// trace:TASK-4403 | ai:antigravity
fn read_strict_line<R: BufRead>(input: &mut R) -> std::io::Result<Option<String>> {
    let buf = loop {
        match input.fill_buf() {
            Ok(b) => break b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    };
    let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
        let len = buf.len();
        input.consume(len);
        return Ok(None);
    };
    let line = String::from_utf8_lossy(&buf[..=nl]).into_owned();
    input.consume(nl + 1);
    Ok(Some(line))
}

fn confirm_with_context_io_mode<R: BufRead, W: Write>(
    question: &str,
    default: bool,
    card: &ContextCard,
    input: &mut R,
    output: &mut W,
    mut ask_ai: Option<&mut dyn FnMut(&mut dyn Write) -> Result<()>>,
    require_newline: bool,
) -> Result<bool> {
    loop {
        write!(
            output,
            "{} {} ",
            question,
            prompt_suffix(default, ask_ai.is_some())
        )?;
        output.flush()?;

        let answer = if require_newline {
            match read_strict_line(input)? {
                Some(line) => line,
                None => return Ok(false),
            }
        } else {
            let mut line = String::new();
            input.read_line(&mut line)?;
            line
        };
        match parse_context_prompt_answer(&answer) {
            ContextPromptAnswer::Yes => return Ok(true),
            ContextPromptAnswer::No => return Ok(false),
            ContextPromptAnswer::Empty => return Ok(default),
            ContextPromptAnswer::Help => {
                writeln!(output, "{}", card.render())?;
            }
            ContextPromptAnswer::AskAi => match ask_ai.as_mut() {
                Some(callback) => {
                    callback(output)?;
                    writeln!(output)?;
                }
                None => writeln!(output, "Please answer y, n, or ? for context.")?,
            },
            ContextPromptAnswer::Invalid => {
                if ask_ai.is_some() {
                    writeln!(output, "Please answer y, n, ?, or a for Ask-AI.")?;
                } else {
                    writeln!(output, "Please answer y, n, or ? for context.")?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn card() -> ContextCard {
        ContextCard {
            decision: "whether to open a PR before review".to_string(),
            provenance: vec!["branch bug-814: 1 commit; no open PR".to_string()],
            answers: vec![
                "y: prints the push/create command; reversible by closing the PR".to_string(),
                "n: leaves the spec held; reversible by rerunning review".to_string(),
            ],
            recommended_default: "n - avoid opening review surface until you inspect it"
                .to_string(),
        }
    }

    #[test]
    fn question_mark_prints_context_and_reasks() {
        let mut input = Cursor::new(b"?\ny\n".to_vec());
        let mut output = Vec::new();

        let accepted = confirm_with_context_io(
            "Open a PR from `bug-814` first?",
            false,
            &card(),
            &mut input,
            &mut output,
            None,
        )
        .unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(accepted);
        assert!(rendered.contains("Context"));
        assert!(rendered.contains("Deciding: whether to open a PR before review"));
        assert!(rendered.contains("branch bug-814: 1 commit; no open PR"));
        assert_eq!(
            rendered.matches("Open a PR from `bug-814` first?").count(),
            2
        );
    }

    #[test]
    fn empty_answer_uses_default() {
        let mut input = Cursor::new(b"\n".to_vec());
        let mut output = Vec::new();

        let accepted = confirm_with_context_io(
            "Rebase PR-7 now?",
            true,
            &card(),
            &mut input,
            &mut output,
            None,
        )
        .unwrap();

        assert!(accepted);
        assert!(String::from_utf8(output).unwrap().contains("[Y/n/?]"));
    }

    // trace:TASK-4403 | ai:antigravity
    #[test]
    fn eof_fails_closed_even_when_default_is_true() {
        let q = "Launch the product under a one-time grant from you (operator)?";
        let run_strict = |raw: &[u8]| {
            let mut out = Vec::new();
            let ok = confirm_with_context_io_mode(
                q,
                true,
                &card(),
                &mut Cursor::new(raw),
                &mut out,
                None,
                true,
            )
            .unwrap();
            (ok, String::from_utf8(out).unwrap())
        };
        // Strict: empty EOF, spaces without newline, and "y" without newline mint nothing.
        for raw in [b"".as_slice(), b"   ", b"y"] {
            let (ok, out) = run_strict(raw);
            assert!(!ok && out.contains("[Y/n/?]"), "input={raw:?}");
        }
        // Strict: `?` shows facts, re-asks [Y/n/?], grants nothing before next answer.
        let (ok, out) = run_strict(b"?\n");
        assert!(!ok && out.contains("Deciding: whether to open a PR before review"));
        assert_eq!(out.matches("[Y/n/?]").count(), 2);
        assert!(run_strict(b"?\n\n").0);
        // Shared prompt: queue advance ("Close <epic>?") and rebase keep main's EOF result.
        let mut cb = |_o: &mut dyn Write| Ok(());
        assert!(confirm_with_context_io(
            "Close EPIC-001?",
            true,
            &card(),
            &mut Cursor::new(&b""[..]),
            &mut Vec::new(),
            None
        )
        .unwrap());
        assert!(confirm_with_context_io(
            "Rebase now?",
            true,
            &card(),
            &mut Cursor::new(&b""[..]),
            &mut Vec::new(),
            Some(&mut cb)
        )
        .unwrap());
    }

    #[test]
    fn invalid_answer_reasks() {
        let mut input = Cursor::new(b"maybe\nn\n".to_vec());
        let mut output = Vec::new();

        let accepted = confirm_with_context_io(
            "Open a PR from `bug-814` first?",
            false,
            &card(),
            &mut input,
            &mut output,
            None,
        )
        .unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(!accepted);
        assert!(rendered.contains("Please answer y, n, or ? for context."));
        assert_eq!(
            rendered.matches("Open a PR from `bug-814` first?").count(),
            2
        );
    }

    #[test]
    fn ask_ai_callback_prints_and_reasks() {
        let mut input = Cursor::new(b"a\nn\n".to_vec());
        let mut output = Vec::new();
        let mut called = false;
        let mut ask = |out: &mut dyn Write| {
            called = true;
            writeln!(out, "AI says no")?;
            Ok(())
        };

        let accepted = confirm_with_context_io(
            "Open a PR from `bug-814` first?",
            false,
            &card(),
            &mut input,
            &mut output,
            Some(&mut ask),
        )
        .unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(!accepted);
        assert!(called);
        assert!(rendered.contains("[y/N/?/a]"));
        assert!(rendered.contains("AI says no"));
        assert_eq!(
            rendered.matches("Open a PR from `bug-814` first?").count(),
            2
        );
    }
}

#[cfg(test)]
mod story_809_coverage_tests {
    /// The STORY-809 adopt-or-annotate gate: every bare yes/no confirm
    /// (`Confirm::new`) outside this module either went through
    /// `confirm_with_context` (and so no longer matches) or carries a
    /// `?-exempt:` comment within the two preceding lines. A new bare
    /// confirm without an exemption fails this test.
    // trace:STORY-809 | ai:claude
    #[test]
    fn every_bare_confirm_is_exempted_or_adopted() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut violations = Vec::new();
        for entry in std::fs::read_dir(&src_dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs")
                || path.file_name().and_then(|n| n.to_str()) == Some("context_prompt.rs")
            {
                continue;
            }
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            let lines: Vec<&str> = body.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if line.contains("Confirm::new") && !line.trim_start().starts_with("//") {
                    let window = lines[i.saturating_sub(2)..i].join("\n");
                    if !window.contains("?-exempt:") {
                        violations.push(format!("{}:{}", path.display(), i + 1));
                    }
                }
            }
        }
        assert!(
            violations.is_empty(),
            "bare confirms without a ContextCard or ?-exempt annotation: {violations:?}"
        );
    }
}
