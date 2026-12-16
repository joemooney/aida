//! Input validation and fingerprint markers for review comment publication.
// trace:STORY-4170 | ai:codex

use crate::forge::{ChangeRef, Forge, ForgeKind, InlineComment, InlinePostFailure};
use crate::review_prepare::{LinkedSpecAcceptance, COMMENT_CAP};
use crate::review_work_items as wi;
use anyhow::{ensure, Context, Result};
use pulldown_cmark::{Event, Parser, Tag};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};

pub(crate) const INPUT_SCHEMA: &str = "aida.review.comments.input/v1";
const MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MARKER_OPEN: &str = "<!-- aida-fingerprint:v1 ";
const MARKER_CLOSE: &str = " -->";

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    schema: String,
    forge: String,
    pr: u64,
    head_sha: String,
    /// Keys from outside this AIDA store whose text the reviewer received.
    external_work_items: Vec<String>,
    comments: Vec<InputComment>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct InputComment {
    path: String,
    line: u32,
    side: String,
    body: String,
    fingerprint: String,
}

fn valid_fingerprint(fp: &str) -> bool {
    fp.len() <= 128
        && fp.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && fp
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:".contains(&b))
}

/// The hidden marker, the last line of every posted body.
pub(crate) fn marker(fp: &str) -> String {
    format!("{MARKER_OPEN}{fp}{MARKER_CLOSE}")
}

/// Only a whole marker on the last nonblank line supplies a fingerprint.
pub(crate) fn body_fingerprint(body: &str) -> Option<&str> {
    let fp = body
        .trim_end()
        .lines()
        .next_back()?
        .strip_prefix(MARKER_OPEN)?
        .strip_suffix(MARKER_CLOSE)?;
    valid_fingerprint(fp).then_some(fp)
}

/// Check the marker in a finished body (comment text, blank line, marker).
pub(crate) fn marker_is_hidden(body: &str) -> bool {
    let body = body.trim_end();
    let Some(fp) = body_fingerprint(body) else {
        return false;
    };
    let start = body.len() - MARKER_OPEN.len() - fp.len() - MARKER_CLOSE.len();
    let mut marker_block = false;
    Parser::new(body).into_offset_iter().any(|(event, range)| {
        match event {
            // A preceding raw HTML block can also emit its lines as Html.
            Event::Start(Tag::HtmlBlock) => marker_block = range.start == start,
            Event::Html(_) if marker_block => return range == (start..body.len()),
            _ => {}
        }
        false
    })
}

#[derive(Debug)]
pub(crate) enum InputError {
    Read(io::Error),
    Refused(anyhow::Error),
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(err) => write!(f, "read comments input: {err}"),
            Self::Refused(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for InputError {}

/// Read a bounded input stream and validate it before any forge call.
pub(crate) fn read_input(reader: impl Read) -> Result<Input, InputError> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(InputError::Read)?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(InputError::Refused(anyhow::anyhow!(
            "comments input exceeds 16 MiB"
        )));
    }
    let text = std::str::from_utf8(&bytes)
        .context("comments input is not UTF-8")
        .map_err(InputError::Refused)?;
    parse_input(text).map_err(InputError::Refused)
}

fn parse_input(text: &str) -> Result<Input> {
    let input: Input = serde_json::from_str(text).context(
        "invalid comments input (use external_work_items: [] when no external work-item text was given to the reviewer)",
    )?;
    ensure!(
        input.schema == INPUT_SCHEMA,
        "schema must be {INPUT_SCHEMA}"
    );
    ensure!(
        matches!(input.forge.as_str(), "github" | "gitlab"),
        "forge must be github or gitlab"
    );
    ensure!(input.pr >= 1, "pr must be a pull request number");
    ensure!(
        crate::forge::is_full_commit_sha(&input.head_sha),
        "head_sha must be a full commit SHA"
    );
    ensure!(
        (1..=200).contains(&input.comments.len()),
        "the input must hold 1 to 200 comments"
    );
    ensure!(
        input.external_work_items.len() <= 100,
        "external_work_items must have at most 100 entries"
    );
    for key in &input.external_work_items {
        ensure!(
            (1..=128).contains(&key.len()) && !key.chars().any(char::is_control),
            "external work-item keys must be 1 to 128 bytes without control characters"
        );
    }
    let mut seen = BTreeSet::new();
    for c in &input.comments {
        let p = &c.path;
        ensure!(
            !p.is_empty() && !p.starts_with('/') && !p.contains('\0'),
            "path `{p}` must be relative"
        );
        ensure!(!p.split('/').any(|s| s == ".."), "path `{p}` holds `..`");
        ensure!(c.line >= 1, "line must be 1 or more");
        ensure!(
            matches!(c.side.as_str(), "LEFT" | "RIGHT"),
            "side must be LEFT or RIGHT"
        );
        ensure!(
            valid_fingerprint(&c.fingerprint),
            "invalid fingerprint `{}`",
            c.fingerprint
        );
        ensure!(
            seen.insert(&c.fingerprint),
            "fingerprint `{}` repeats",
            c.fingerprint
        );
    }
    Ok(input)
}

#[cfg(test)]
#[path = "tests/story_4170_comments_input_tests.rs"]
mod story_4170_comments_input_tests;

// trace:STORY-4170 | ai:codex
pub(crate) const PUBLISH_SCHEMA: &str = "aida.review.comments.publish/v1";
pub(crate) const BATCH_REFUSED_EXIT_CODE: i32 = 42;
pub(crate) const COMMENT_REFUSED_EXIT_CODE: i32 = 43;

#[derive(Serialize, Debug, Default)]
pub(crate) struct Counts {
    posted: usize,
    would_post: usize,
    skipped_duplicate: usize,
    refused: usize,
    unknown: usize,
}

#[derive(Serialize, Debug)]
pub(crate) struct BatchRefusal {
    reason: &'static str,
    detail: String,
}

#[derive(Serialize, Debug)]
pub(crate) struct CommentResult {
    fingerprint: String,
    path: String,
    line: u32,
    side: String,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

#[derive(Serialize, Debug)]
pub(crate) struct PublishOutput {
    schema: &'static str,
    forge: String,
    pr: u64,
    head_sha: String,
    dry_run: bool,
    batch_refusal: Option<BatchRefusal>,
    counts: Counts,
    comments: Vec<CommentResult>,
}

impl PublishOutput {
    fn push(
        &mut self,
        c: &InputComment,
        state: &'static str,
        at: Option<(String, String)>,
        reason: Option<&'static str>,
    ) {
        *match state {
            "posted" => &mut self.counts.posted,
            "would_post" => &mut self.counts.would_post,
            "skipped_duplicate" => &mut self.counts.skipped_duplicate,
            "unknown" => &mut self.counts.unknown,
            "refused" => &mut self.counts.refused,
            _ => unreachable!("invalid comment state"),
        } += 1;
        let (id, url) = at.unzip();
        self.comments.push(CommentResult {
            fingerprint: c.fingerprint.clone(),
            path: c.path.clone(),
            line: c.line,
            side: c.side.clone(),
            state,
            id,
            url,
            reason,
        });
    }
}

fn forge_name(kind: ForgeKind) -> &'static str {
    match kind {
        ForgeKind::GitHub => "github",
        ForgeKind::GitLab => "gitlab",
        ForgeKind::None => "none",
    }
}

/// A work-item key in `body` that belongs to neither AIDA nor this forge.
// trace:STORY-4170 | ai:codex
fn private_key(body: &str, kind: ForgeKind, jira: &BTreeSet<String>) -> bool {
    let bytes = body.as_bytes();
    let configured = jira.iter().filter_map(|project| {
        let len = project.len();
        let found = bytes.windows(len + 2).enumerate().any(|(i, key)| {
            (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
                && key[..len].eq_ignore_ascii_case(project.as_bytes())
                && matches!(key[len..], [b'-', b'1'..=b'9'])
        });
        // The issue number does not affect classification.
        found.then(|| format!("{project}-1"))
    });
    let raw = wi::extract_work_item_keys(body, jira).into_iter();
    let emphasis = wi::extract_work_item_keys(&body.replace('_', " "), jira);
    raw.chain(emphasis)
        .chain(configured)
        .any(|k| match wi::parse_forge_issue_key(&k) {
            Some((forge, _)) => forge.is_some_and(|f| f != kind),
            None => !wi::is_aida_key(&k),
        })
}

pub(crate) struct Batch<'a> {
    pub(crate) forge: &'a dyn Forge,
    pub(crate) current_head: &'a str,
    pub(crate) linked: &'a dyn Fn() -> Result<Vec<LinkedSpecAcceptance>>,
    pub(crate) jira_projects: &'a BTreeSet<String>,
    pub(crate) dry_run: bool,
}

pub(crate) fn publish(b: &Batch<'_>, input: &Input) -> Result<PublishOutput> {
    let kind = b.forge.kind();
    let mut out = PublishOutput {
        schema: PUBLISH_SCHEMA,
        forge: input.forge.clone(),
        pr: input.pr,
        head_sha: input.head_sha.clone(),
        dry_run: b.dry_run,
        batch_refusal: None,
        counts: Counts::default(),
        comments: Vec::new(),
    };
    let external = "external_work_item_context";
    let wrong_forge = (
        "forge_mismatch",
        "The input and origin forges differ.".into(),
    );
    let moved = ("head_moved", "The input head is no longer current.".into());
    let refusal = if forge_name(kind) != input.forge {
        Some(wrong_forge)
    } else if !input.external_work_items.is_empty() {
        let keys = input.external_work_items.join(", ");
        let detail = format!("The review used external work items {keys}.");
        Some((external, detail))
    } else if !b.current_head.eq_ignore_ascii_case(&input.head_sha) {
        Some(moved)
    } else {
        match (b.linked)() {
            Ok(linked) => {
                let keys = linked
                    .iter()
                    .filter_map(|s| {
                        let p = s.external_provider.as_deref()?;
                        (!p.trim().is_empty() && p != "aida").then_some(s.spec_id.as_str())
                    })
                    .collect::<Vec<_>>();
                let names = keys.join(", ");
                let detail = format!("The change names {names} with a tracker configured.");
                (!keys.is_empty()).then_some((external, detail))
            }
            Err(err) => {
                let detail = err.to_string().replace(['\r', '\n'], " ");
                Some(("context_unavailable", detail))
            }
        }
    };
    if let Some((reason, detail)) = refusal {
        for c in &input.comments {
            out.push(c, "refused", None, Some(reason));
        }
        out.batch_refusal = Some(BatchRefusal { reason, detail });
        return Ok(out);
    }
    let change = ChangeRef {
        id: input.pr,
        url: String::new(),
        branch: String::new(),
        base: String::new(),
        title: None,
    };
    let login = b.forge.comment_author_login()?;
    let mut listed = b.forge.list_change_comments(&change)?;
    listed.sort_by_key(|fc| fc.id.parse::<u64>().unwrap_or(u64::MAX));
    let mut posted = BTreeMap::new();
    for fc in &listed {
        if fc.author.eq_ignore_ascii_case(&login) {
            if let Some(fp) = body_fingerprint(&fc.body) {
                posted.entry(fp).or_insert(fc);
            }
        }
    }
    let mut stopped = false;
    for c in &input.comments {
        if let Some(fc) = posted.get(c.fingerprint.as_str()) {
            let location = (fc.id.clone(), fc.url.clone());
            out.push(c, "skipped_duplicate", Some(location), None);
            continue;
        }
        let body = format!("{}\n\n{}", c.body, marker(&c.fingerprint));
        let reason = if stopped {
            Some("not_attempted")
        } else if c.body.contains("aida-fingerprint:") {
            Some("marker_in_body")
        } else if private_key(&c.body, kind, b.jira_projects) {
            Some("private_work_item_key")
        } else if body.len() > COMMENT_CAP {
            Some("body_too_large")
        } else if !marker_is_hidden(&body) {
            Some("marker_not_hidden")
        } else {
            None
        };
        if reason.is_some() {
            out.push(c, "refused", None, reason);
            continue;
        }
        if b.dry_run {
            out.push(c, "would_post", None, None);
            continue;
        }
        let inline = InlineComment {
            path: c.path.clone(),
            line: c.line,
            side: c.side.clone(),
            body,
        };
        let (state, location, reason) =
            match b
                .forge
                .post_inline_comment(&change, &input.head_sha, &inline)
            {
                Ok(p) => ("posted", Some((p.id, p.url)), None),
                Err(e) => match e.downcast_ref::<InlinePostFailure>() {
                    Some(InlinePostFailure::Rejected(_)) => {
                        ("refused", None, Some("forge_rejected"))
                    }
                    Some(InlinePostFailure::OutcomeUnknown(_)) => {
                        ("unknown", None, Some("outcome_unknown"))
                    }
                    None => ("refused", None, Some("not_attempted")),
                },
            };
        stopped = matches!(reason, Some("outcome_unknown" | "not_attempted"));
        out.push(c, state, location, reason);
    }
    Ok(out)
}

pub(crate) fn exit_code(out: &PublishOutput) -> i32 {
    if out.batch_refusal.is_some() {
        BATCH_REFUSED_EXIT_CODE
    } else if out.counts.refused > 0 || out.counts.unknown > 0 {
        COMMENT_REFUSED_EXIT_CODE
    } else {
        0
    }
}

#[cfg(test)]
#[path = "tests/story_4170_comments_publish_tests.rs"]
mod story_4170_comments_publish_tests;
