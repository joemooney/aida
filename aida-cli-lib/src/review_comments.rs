//! `aida review comments publish`: core posts the Review Workbench's line
//! comments with its own forge sign-in and its own private-tracker guard, so
//! the workbench holds no credentials and no second guard (ADR-602).
// trace:STORY-4170 | ai:claude

use crate::forge::{ChangeRef, Forge, ForgeKind, InlineComment};
use crate::review_prepare::LinkedSpecAcceptance;
use crate::review_work_items as wi;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[path = "review_comments_args.rs"]
mod review_comments_args;
pub(crate) use review_comments_args::*;

pub(crate) const INPUT_SCHEMA: &str = "aida.review.comments.input/v1";
pub(crate) const PUBLISH_SCHEMA: &str = "aida.review.comments.publish/v1";
/// Nothing was posted: the head moved, the forge differs, or the guard refused.
pub(crate) const BATCH_REFUSED_EXIT_CODE: i32 = 42;
/// The batch ran and at least one comment was refused.
pub(crate) const COMMENT_REFUSED_EXIT_CODE: i32 = 43;
const MARKER_OPEN: &str = "<!-- aida-fingerprint:v1 ";
const MARKER_CLOSE: &str = " -->";

/// Carries a named exit code (2, 42 or 43) past the top-level error printer.
#[derive(Debug)]
pub(crate) struct ReviewCommentsExit(pub(crate) i32, pub(crate) String);
impl std::fmt::Display for ReviewCommentsExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for ReviewCommentsExit {}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    schema: String,
    forge: String,
    pr: u64,
    head_sha: String,
    /// The review's explicit `--work-item` keys, so the guard sees its context.
    // trace:STORY-4170 | ai:claude
    #[serde(default)]
    work_items: Vec<String>,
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

#[derive(Serialize, Debug, Default)]
pub(crate) struct Counts {
    posted: usize,
    would_post: usize,
    skipped_duplicate: usize,
    refused: usize,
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
            _ => &mut self.counts.refused,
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

/// Fingerprints of whole-line markers; quoted or mid-line markers do not count.
pub(crate) fn body_fingerprints(body: &str) -> Vec<&str> {
    body.lines()
        .filter_map(|l| l.trim_end_matches('\r').strip_prefix(MARKER_OPEN))
        .filter_map(|rest| rest.strip_suffix(MARKER_CLOSE))
        .filter(|fp| valid_fingerprint(fp))
        .collect()
}

/// Parse and validate the input before any forge call; every error exits 2.
pub(crate) fn parse_input(text: &str) -> Result<Input> {
    let input: Input = serde_json::from_str(text).context("invalid comments input")?;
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

fn forge_name(kind: ForgeKind) -> &'static str {
    match kind {
        ForgeKind::GitHub => "github",
        ForgeKind::GitLab => "gitlab",
        ForgeKind::None => "none",
    }
}

/// A work-item key in `body` that belongs to neither AIDA nor this forge.
fn private_key(body: &str, kind: ForgeKind, jira: &BTreeSet<String>) -> Option<String> {
    wi::extract_work_item_keys(body, jira)
        .into_iter()
        .find(|k| match wi::parse_forge_issue_key(k) {
            Some((forge, _)) => forge.is_some_and(|f| f != kind),
            None => !wi::is_aida_key(k),
        })
}

/// What one publish run reads before it decides.
pub(crate) struct Batch<'a> {
    pub(crate) forge: &'a dyn Forge,
    /// The pull request head read once at the start.
    pub(crate) current_head: &'a str,
    /// The pull request's linked items, for the whole-batch guard.
    pub(crate) linked: &'a [LinkedSpecAcceptance],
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
    let refusal = if forge_name(kind) != input.forge {
        Some((
            "forge_mismatch",
            format!("the origin is {}", forge_name(kind)),
        ))
    } else if !b.current_head.eq_ignore_ascii_case(&input.head_sha) {
        Some(("head_moved", format!("the head is now {}", b.current_head)))
    } else {
        wi::ensure_no_external_work_items_for_post(b.linked)
            .err()
            .map(|e| ("external_work_item_context", format!("{e:#}")))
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
    // Only this account's markers count: anyone else's could hide a finding.
    let login = b.forge.comment_author_login()?;
    let mut posted: BTreeMap<String, (u64, String, String)> = BTreeMap::new();
    for fc in b.forge.list_change_comments(&change)? {
        if !fc.author.eq_ignore_ascii_case(&login) {
            continue;
        }
        let rank = fc.id.parse().unwrap_or(u64::MAX);
        for fp in body_fingerprints(&fc.body) {
            let entry =
                posted
                    .entry(fp.to_string())
                    .or_insert((rank, fc.id.clone(), fc.url.clone()));
            if rank < entry.0 {
                *entry = (rank, fc.id.clone(), fc.url.clone());
            }
        }
    }
    for c in &input.comments {
        if let Some((_, id, url)) = posted.get(&c.fingerprint) {
            out.push(
                c,
                "skipped_duplicate",
                Some((id.clone(), url.clone())),
                None,
            );
            continue;
        }
        let body = format!("{}\n\n{}", c.body, marker(&c.fingerprint));
        let reason = if c.body.contains("aida-fingerprint:") {
            Some("marker_in_body")
        } else if private_key(&c.body, kind, b.jira_projects).is_some() {
            Some("private_work_item_key")
        } else if body.len() > crate::review_prepare::COMMENT_CAP {
            Some("body_too_large")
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
        match b
            .forge
            .post_inline_comment(&change, &input.head_sha, &inline)
        {
            Ok(p) => out.push(c, "posted", Some((p.id, p.url)), None),
            Err(e) => {
                eprintln!("comment {} was rejected: {e:#}", c.fingerprint);
                out.push(c, "refused", None, Some("forge_rejected"));
            }
        }
    }
    Ok(out)
}

/// The exit code for a finished run: 42 batch refused, 43 a comment refused.
pub(crate) fn exit_code(out: &PublishOutput) -> i32 {
    if out.batch_refusal.is_some() {
        BATCH_REFUSED_EXIT_CODE
    } else if out.counts.refused > 0 {
        COMMENT_REFUSED_EXIT_CODE
    } else {
        0
    }
}

pub(crate) fn handle_review_comments(args: &ReviewCommentsArgs) -> Result<()> {
    let ReviewCommentsCommand::Publish {
        input,
        dry_run,
        json,
    } = &args.cmd;
    let text = if input.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin()).context("read comments from stdin")?
    } else {
        std::fs::read_to_string(input).with_context(|| format!("read {}", input.display()))?
    };
    let input = parse_input(&text).map_err(|e| ReviewCommentsExit(2, format!("{e:#}")))?;
    let root = crate::find_project_root()?;
    let forge = crate::review_prepare::pr_forge(&root)?;
    let rules = wi::trusted_work_item_rules(&root);
    let cfg = wi::EffectiveWorkItemConfig::load(&root, rules.as_ref());
    let mut head = String::new();
    let mut linked = Vec::new();
    if forge_name(forge.kind()) == input.forge {
        let meta = forge.change_metadata(input.pr, &mut crate::network_retry::NoopSink)?;
        if meta.head_sha.eq_ignore_ascii_case(&input.head_sha) {
            // Prepare's own context; unreadable refuses, never posts keyless prose.
            // trace:STORY-4170 | ai:claude
            let keys = (!input.work_items.is_empty()).then(|| input.work_items.join(","));
            linked =
                crate::review_prepare::pr_work_item_context(&root, &cfg, keys.as_deref(), &meta)
                    .map_err(|e| {
                        ReviewCommentsExit(2, format!("review context unreadable: {e:#}"))
                    })?;
        }
        head = meta.head_sha;
    }
    let batch = Batch {
        forge: forge.as_ref(),
        current_head: &head,
        linked: &linked,
        jira_projects: &cfg.jira_projects,
        dry_run: *dry_run,
    };
    let out = publish(&batch, &input)?;
    if *json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        for c in &out.comments {
            let why = c.reason.map(|r| format!(" ({r})")).unwrap_or_default();
            println!("{} {} {}:{}{why}", c.state, c.fingerprint, c.path, c.line);
        }
    }
    match exit_code(&out) {
        0 => Ok(()),
        code => {
            let what = out
                .batch_refusal
                .as_ref()
                .map_or("a comment was refused", |r| r.reason);
            Err(ReviewCommentsExit(code, format!("review comments: {what}")).into())
        }
    }
}

#[cfg(test)]
#[path = "tests/story_4170_review_comments_tests.rs"]
mod story_4170_review_comments_tests;
