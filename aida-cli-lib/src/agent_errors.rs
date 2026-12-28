// trace:TASK-3428 | ai:codex
use crate::{did_you_mean_for_not_found, toon};

/// An error with explicit guidance and a message that may include external evidence.
// trace:BUG-2966 | ai:codex
#[derive(Debug)]
pub(crate) struct ErrorWithExplicitHelp {
    pub(crate) message: String,
    pub(crate) help: Option<&'static str>,
}

impl std::fmt::Display for ErrorWithExplicitHelp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ErrorWithExplicitHelp {}

/// First line the error, every other line advice: an agent gets all of it.
// trace:TASK-4406 | ai:claude
#[derive(Debug)]
pub(crate) struct ErrorWithAdviceLines(pub(crate) String);
impl std::fmt::Display for ErrorWithAdviceLines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ErrorWithAdviceLines {}

/// Render the agent-mode (TOON) error block for `err`, whose Debug-formatted
/// text is `msg`. A typed error that carries its own help list renders every
/// item. Explicit-help errors use typed guidance. Other errors keep the TASK-972
/// shape of a one-line summary plus the first embedded `aida …` command.
// trace:TASK-972 trace:TASK-1486 | ai:claude
pub(crate) fn agent_error_block(err: &anyhow::Error, msg: &str) -> String {
    if let Some(no_project) = err
        .chain()
        .find_map(|e| e.downcast_ref::<aida_core::NoProjectFound>())
    {
        return toon::error_block_with_help_list(no_project.summary(), &no_project.help_lines());
    }
    // trace:TASK-4406 | ai:claude
    if let Some(ErrorWithAdviceLines(text)) = err.downcast_ref::<ErrorWithAdviceLines>() {
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let summary = lines.next().unwrap_or_default();
        let help: Vec<String> = lines.map(String::from).collect();
        return toon::error_block_with_help_list(summary, &help);
    }
    // trace:BUG-2966 | ai:codex
    if let Some(guided) = err.downcast_ref::<ErrorWithExplicitHelp>() {
        let summary = with_cause_chain(agent_error_summary(msg), err);
        return toon::error_block(&summary, guided.help);
    }
    let (summary, help) = agent_error_summary_help(msg);
    let summary = with_cause_chain(summary, err);
    // TASK-1082: fold a did-you-mean suggestion into the agent-mode
    // summary when a "Requirement not found" error is a near-miss of
    // a real spec id. trace:TASK-1082 | ai:claude
    let summary_owned = match did_you_mean_for_not_found(msg) {
        Some(hint) => format!("{summary} ({hint})"),
        None => summary.to_string(),
    };
    toon::error_block(&summary_owned, help.as_deref())
}

/// Append every cause below the outermost context to `summary`, in anyhow's
/// alternate-Display order (`outer: inner: root`), so an agent sees why a
/// layered `with_context` error happened, not only its outermost line. A
/// multi-line cause is flattened with ` | ` so the summary stays one line.
// trace:TASK-3511 | ai:claude
fn with_cause_chain(summary: &str, err: &anyhow::Error) -> String {
    err.chain()
        .skip(1)
        .map(|cause| {
            cause
                .to_string()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .filter(|text| !text.is_empty())
        .fold(summary.to_string(), |acc, text| format!("{acc}: {text}"))
}

pub(crate) fn agent_error_summary_help(msg: &str) -> (&str, Option<String>) {
    (agent_error_summary(msg), extract_aida_suggestion(msg))
}

// trace:BUG-2966 | ai:codex
fn agent_error_summary(msg: &str) -> &str {
    let first = msg.lines().next().unwrap_or("").trim();
    first
        .strip_prefix("Error: ")
        .or_else(|| first.strip_prefix("error: "))
        .unwrap_or(first)
}

/// TASK-972: pull the first backtick-quoted `aida …` command out of an error
/// message, to reuse as the agent error block's `help:` next-command
/// suggestion. AIDA's rich not-found / parse-failure errors already embed
/// hints like ``try `aida list` or `aida search <terms>` ``; surfacing the
/// first one keeps the suggestion truthful without a brittle per-error table.
/// Returns None when the message embeds no such command.
// trace:TASK-972
pub(crate) fn extract_aida_suggestion(msg: &str) -> Option<String> {
    let mut rest = msg;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let close = after.find('`')?;
        let candidate = &after[..close];
        if candidate.starts_with("aida ") {
            return Some(candidate.to_string());
        }
        rest = &after[close + 1..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::agent_error_block;

    // trace:TASK-3511 | ai:claude
    #[test]
    fn agent_error_block_renders_the_whole_cause_chain() {
        let err = anyhow::anyhow!("connection refused")
            .context("fetch origin failed")
            .context("review batch 1 failed");
        let block = agent_error_block(&err, &format!("{err:?}"));
        assert_eq!(
            block,
            "error: \"review batch 1 failed: fetch origin failed: connection refused\""
        );
    }

    // trace:TASK-3511 | ai:claude
    #[test]
    fn agent_error_block_flattens_multiline_causes() {
        let err = anyhow::anyhow!("CONFLICT in a.yaml\n\nAutomatic merge failed")
            .context("merge of abc123 failed")
            .context("sync refused; run `aida sync --retry`\n  details follow");
        let block = agent_error_block(&err, &format!("{err:?}"));
        assert_eq!(
            block,
            "error: \"sync refused; run `aida sync --retry`: merge of abc123 failed: \
             CONFLICT in a.yaml | Automatic merge failed\"\nhelp: aida sync --retry"
        );
    }

    // trace:TASK-3511 | ai:claude
    #[test]
    fn agent_error_block_single_cause_is_unchanged() {
        let err = anyhow::anyhow!("Error: brief missing\n  more detail");
        let block = agent_error_block(&err, &format!("{err:?}"));
        assert_eq!(block, "error: \"brief missing\"");
    }
}
