//! Input validation and fingerprint markers for review comment publication.
// trace:STORY-4170 | ai:codex

use anyhow::{ensure, Context, Result};
use pulldown_cmark::{Event, Parser, Tag};
use serde::Deserialize;
use std::collections::BTreeSet;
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
