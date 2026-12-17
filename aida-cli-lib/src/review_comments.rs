//! Input validation and fingerprint markers for review comment publication.
// trace:STORY-4170 | ai:codex

use crate::forge;
use crate::forge::{ChangeMetadata, ChangeRef, Forge, ForgeKind, InlineComment, InlinePostFailure};
use crate::orchestrator_leases::strip_control_text as clean;
use crate::review_comments_args::ReviewCommentsCommand as Command;
use crate::review_prepare::{LinkedSpecAcceptance, COMMENT_CAP};
use crate::review_work_items as wi;
use anyhow::{ensure, Context, Result};
use pulldown_cmark::{Event, Parser, Tag};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};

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
    fn refuse(mut self, input: &Input, (reason, detail): (&'static str, String)) -> Self {
        self.comments.clear();
        self.counts = Counts::default();
        for c in &input.comments {
            self.push(c, "refused", None, Some(reason));
        }
        self.batch_refusal = Some(BatchRefusal { reason, detail });
        self
    }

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

pub(crate) type WorkItemContext = (Vec<LinkedSpecAcceptance>, BTreeSet<String>);

pub(crate) struct Batch<'a> {
    pub(crate) forge: &'a dyn Forge,
    pub(crate) current_head: &'a dyn Fn() -> Result<ChangeMetadata>,
    pub(crate) linked: &'a dyn Fn(&ChangeMetadata) -> Result<WorkItemContext>,
    pub(crate) dry_run: bool,
}

// Each fingerprint maps to its first position in the sorted listing and its copy count.
// trace:STORY-4170 | ai:codex
fn posted_comments<'a>(
    listed: &'a mut [forge::ForgeComment],
    login: &str,
) -> BTreeMap<&'a str, (usize, &'a forge::ForgeComment, usize)> {
    listed.sort_by_key(|comment| comment.id.parse::<u64>().unwrap_or(u64::MAX));
    let mut posted = BTreeMap::new();
    for (index, comment) in listed.iter().enumerate() {
        if comment.author.eq_ignore_ascii_case(login) {
            if let Some(fp) = body_fingerprint(&comment.body) {
                posted.entry(fp).or_insert((index, comment, 0)).2 += 1;
            }
        }
    }
    posted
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
    let moved = || ("head_moved", "The input head is no longer current.".into());
    let matches_head =
        |change: &ChangeMetadata| change.head_sha.eq_ignore_ascii_case(&input.head_sha);
    let mut jira_projects = BTreeSet::new();
    let refusal = if forge_name(kind) != input.forge {
        Some(wrong_forge)
    } else if !input.external_work_items.is_empty() {
        let keys = input.external_work_items.join(", ");
        let detail = format!("The review used external work items {keys}.");
        Some((external, detail))
    } else {
        let metadata = (b.current_head)()?;
        if !matches_head(&metadata) {
            return Ok(out.refuse(input, moved()));
        }
        match (b.linked)(&metadata) {
            Ok((linked, projects)) => {
                jira_projects = projects;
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
    if let Some(refusal) = refusal {
        return Ok(out.refuse(input, refusal));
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
    let posted = posted_comments(&mut listed, &login);
    let mut stopped = false;
    let mut first = true;
    for c in &input.comments {
        if let Some(&(_, fc, _)) = posted.get(c.fingerprint.as_str()) {
            let location = (fc.id.clone(), fc.url.clone());
            out.push(c, "skipped_duplicate", Some(location), None);
            continue;
        }
        // GitLab removes CRs before interpreting and storing notes.
        // trace:STORY-4170 | ai:codex
        let gitlab = kind == ForgeKind::GitLab;
        let normalized = (gitlab && c.body.contains('\r')).then(|| c.body.replace('\r', ""));
        let text = normalized.as_deref().unwrap_or(&c.body);
        let texts = || std::iter::once(text).chain(normalized.as_ref().map(|_| c.body.as_str()));
        let body = format!("{text}\n\n{}", marker(&c.fingerprint));
        let reason = if stopped {
            Some("not_attempted")
        } else if text.contains("aida-fingerprint:") {
            Some("marker_in_body")
        } else if gitlab
            && texts().flat_map(|text| text.split(['\r', '\n'])).any(|line| {
                matches!(line.trim_start().as_bytes(), [b'/', next, ..] if next.is_ascii_alphabetic())
            })
        {
            Some("quick_action_in_body")
        } else if texts().any(|text| private_key(text, kind, &jira_projects)) {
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
        if first && !matches_head(&(b.current_head)()?) {
            return Ok(out.refuse(input, moved()));
        }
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
                    None if first => return Err(e),
                    None => ("refused", None, Some("not_attempted")),
                },
            };
        first = false;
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

const PUBLISH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

#[derive(Debug)]
pub(crate) struct ReviewCommentsExit(pub(crate) i32, String);
impl std::fmt::Display for ReviewCommentsExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for ReviewCommentsExit {}

// trace:STORY-4170 | ai:codex
pub(crate) fn publication_forge(root: &std::path::Path) -> Result<Box<dyn Forge>> {
    match forge::GitLabForge::for_publication(root)? {
        Some(forge) => Ok(Box::new(forge)),
        None => Ok(Box::new(forge::GitHubForge::for_publication(root)?)),
    }
}

fn publication_metadata(forge: &dyn Forge, pr: u64) -> Result<ChangeMetadata> {
    let change = forge.change_metadata(pr, &mut crate::network_retry::NoopSink)?;
    let fields = [&change.title, &change.base_ref, &change.head_ref];
    ensure!(
        fields.iter().all(|field| !field.trim().is_empty())
            && forge::is_full_commit_sha(&change.head_sha),
        "the pull request data is incomplete"
    );
    Ok(change)
}

pub(crate) fn handle(args: &Command, writer: impl Write) -> Result<()> {
    let (input, dry_run, json) = match args {
        Command::Publish {
            input,
            dry_run,
            json,
        } => (input, dry_run, json),
        Command::Status {
            pr,
            fingerprint,
            json,
        } => {
            let (pr, json) = (*pr, *json || crate::output_format_is_json());
            if fingerprint.iter().any(|fp| !valid_fingerprint(fp)) {
                return Err(ReviewCommentsExit(2, "invalid fingerprint".into()).into());
            }
            let run = || -> Result<()> {
                let forge = publication_forge(&crate::find_project_root()?)?;
                crate::forge_lookup::with_forge_lookup_deadline(PUBLISH_DEADLINE, || {
                    status(forge.as_ref(), pr, fingerprint, json, writer)
                })
            };
            return run().map_err(|err| ReviewCommentsExit(1, clean(&format!("{err:#}"))).into());
        }
    };
    let input = match if input.as_os_str() == "-" {
        read_input(io::stdin().lock())
    } else {
        read_input(
            std::fs::File::open(input)
                .with_context(|| clean(&format!("open {}", input.display())))?,
        )
    } {
        Ok(input) => input,
        Err(err @ InputError::Refused(_)) => {
            return Err(ReviewCommentsExit(2, clean(&err.to_string())).into())
        }
        Err(err) => return Err(err.into()),
    };
    let not_posted =
        |err: anyhow::Error| anyhow::anyhow!("nothing was posted: {}", clean(&format!("{err:#}")));
    let root = crate::find_project_root().map_err(not_posted)?;
    let forge = publication_forge(&root).map_err(not_posted)?;
    let batch = Batch {
        forge: forge.as_ref(),
        current_head: &|| publication_metadata(forge.as_ref(), input.pr),
        linked: &|change| crate::review_prepare::publication_work_items(&root, change),
        dry_run: *dry_run,
    };
    let run = || publish(&batch, &input);
    let out = crate::forge_lookup::with_forge_lookup_deadline(PUBLISH_DEADLINE, run)
        .map_err(not_posted)?;
    write_output(&out, *json || crate::output_format_is_json(), writer)?;
    let code = exit_code(&out);
    if code != 0 {
        return Err(ReviewCommentsExit(code, "incomplete publication".into()).into());
    }
    Ok(())
}

fn status(
    forge: &dyn Forge,
    pr: u64,
    requested: &[String],
    json: bool,
    mut writer: impl Write,
) -> Result<()> {
    use serde_json::json;
    let metadata = publication_metadata(forge, pr)?;
    let change = ChangeRef {
        id: pr,
        url: String::new(),
        branch: metadata.head_ref,
        base: metadata.base_ref,
        title: Some(metadata.title),
    };
    let head_sha = metadata.head_sha;
    let login = forge.comment_author_login()?;
    let mut listed = forge.list_change_comments(&change)?;
    let posted = posted_comments(&mut listed, &login);
    let fingerprints: Vec<&str> = if requested.is_empty() {
        let mut ordered: Vec<_> = posted.iter().collect();
        ordered.sort_by_key(|(_, (index, _, _))| *index);
        ordered.into_iter().map(|(&fp, _)| fp).collect()
    } else {
        let mut seen = BTreeSet::new();
        requested
            .iter()
            .map(String::as_str)
            .filter(|fp| seen.insert(*fp))
            .collect()
    };
    for (_, c, _) in fingerprints.iter().filter_map(|fp| posted.get(fp)) {
        ensure!(!c.url.is_empty(), "the forge gave no link for a comment");
    }
    let mut comments = Vec::new();
    if !json && fingerprints.is_empty() {
        writeln!(writer, "No workbench comments found.")?;
    }
    for fp in fingerprints {
        match (json, posted.get(fp)) {
            (true, Some(&(_, c, copies))) => {
                comments.push(json!({"fingerprint":fp,"state":"posted","kind":c.kind,
                    "id":c.id,"url":c.url,"copies":copies}));
            }
            (true, None) => comments.push(json!({"fingerprint":fp,"state":"absent"})),
            (false, Some(&(_, c, copies))) => {
                let (fp, kind, url) = (clean(fp), clean(c.kind), clean(&c.url));
                write!(writer, "{fp} posted {kind} {url}")?;
                if copies > 1 {
                    write!(writer, " ({copies} copies)")?;
                }
                writeln!(writer)?;
            }
            (false, None) => writeln!(writer, "{} absent", clean(fp))?,
        }
    }
    if json {
        let output = json!({"schema":"aida.review.comments.status/v1","forge":forge_name(forge.kind()),
            "pr":pr,"head_sha":head_sha,"comments":comments});
        writeln!(writer, "{output}")?;
    }
    writer.flush()?;
    Ok(())
}

fn write_output(out: &PublishOutput, json: bool, mut writer: impl Write) -> Result<()> {
    let mut write = || -> Result<()> {
        if json {
            writeln!(writer, "{}", serde_json::to_string(out)?)?;
        } else {
            if let Some(r) = &out.batch_refusal {
                writeln!(writer, "{}: {}", r.reason, clean(&r.detail))?;
            }
            for c in &out.comments {
                let (line, side, state) = (c.line, &c.side, c.state);
                let (path, fp) = (clean(&c.path), clean(&c.fingerprint));
                let detail = clean(c.url.as_deref().or(c.reason).unwrap_or_default());
                writeln!(writer, "{path}:{line} {side} {fp} {state} {detail}")?;
            }
        }
        writer.flush()?;
        Ok(())
    };
    write().context(if out.counts.posted > 0 || out.counts.unknown > 0 {
        "comments may have been posted; run the same command again to see which"
    } else {
        "nothing was posted"
    })
}
