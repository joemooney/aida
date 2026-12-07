// trace:STORY-3120 | ai:antigravity
//! Localhost-only interactive review workbench (`aida review ui --sarif <PATH>`).
//!
//! Serves a self-contained web UI on `127.0.0.1:<port>` (ephemeral by default)
//! authenticated by a per-launch 256-bit CSPRNG token exchanged for an `HttpOnly`
//! `SameSite=Strict` cookie. Supports case-by-case triage:
//! - On-demand confined `Propose Fix` (zero-tool `RunnerCall` over pinned git blobs)
//! - Inline diff editing + live validation
//! - Per-finding `Apply Fix` + automatic snippet re-anchoring of sibling findings
//! - One-click `Undo Apply`
//! - `Dismiss` / `Reopen` / Challenger-refutation inspection
//! - Live `.patch` and SARIF 2.1.0 export + repo-confined persistence via `write_output`.

use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
use crate::find_project_root;
use crate::launch::review_propose_fixes;
use crate::launch::review_runner::{RunnerCall, STDERR_CAP, STDOUT_CAP};
use crate::launch::review_tuning::{resolve_for_run, trusted_review_base, TrustedBase};
use crate::review_hub::{
    build_home_base_snapshot, build_publish_payload, load_scope_payload, normalize_sync_ref,
    run_pr_review_in_worktree, sanitize_scope_segment, sync_review_ref, DEFAULT_REVIEW_SYNC_REF,
    DEFAULT_REVIEW_SYNC_REMOTE,
};
use crate::review_prepare::{
    code_span, collect_working_tree_waivers_markdown, cut_balanced, discover_sarif_files,
    ensure_agent_installed, fenced, fenced_suggestion, git_command, git_user_identity,
    read_review_source, run_review_agent, write_output, DiscoveredSarif, COMMENT_CAP,
    MAX_SARIF_INPUT_BYTES, RUN_DEADLINE, SIGN_IN_DEADLINE,
};
use crate::review_report::{
    escape_html_text, highlight_code_line_for_path_html, strip_appended_suggested_fix,
};
use crate::vendors::review_runner::review_vendor_ext;
use aida_core::exec_context::Environment;
use aida_core::review_engine::{
    anchor_snippet_lines, apply_triage_to_sarif, compile_exclusions,
    extract_all_findings_from_sarif, format_in_code_waiver_comment, render_unified_patch_for_fixes,
    AnchoredSpan, CompiledGlob, RawReviewFinding, SarifWorkbenchEntry,
};
use anyhow::{bail, Context, Result};
use colored::Colorize;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const WORKBENCH_HTML: &str = include_str!("review_workbench.html");
const COOKIE_NAME: &str = "aida_review_ui";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_UI_DIFF_LIST_BYTES: u64 = 1024 * 1024;
const MAX_UI_FILE_DIFF_BYTES: usize = 256 * 1024;
const UI_GIT_DIFF_TIMEOUT: Duration = Duration::from_secs(10);
const EMPTY_TREE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Long help for `aida review ui`.
// trace:STORY-3120 | ai:antigravity
pub(crate) const UI_LONG_HELP: &str = "\
Launch a local interactive review workbench in your browser to triage findings
from a SARIF 2.1.0 file and apply fixes case by case.

Common uses:
  aida review ui
      Auto-discover SARIF files from AIDA_REVIEW_SARIF_DIR, .aida/reviews/,
      .aida/review-telemetry/sarif/, and repo root, opening the newest run.
  aida review ui --sarif review.sarif --out review-triaged.sarif
      Open a specific SARIF file and persist triage updates back to disk.
  aida review ui --sarif-dir ./archives --port 8765 --agent codex
      Scan an extra archive folder, bind to 127.0.0.1:8765, and use codex for
      on-demand Propose Fix requests.

Security: binds strictly to 127.0.0.1, requires a per-launch random session
token (exchanged for an HttpOnly SameSite=Strict cookie), validates Host and
Origin headers, runs on-demand Propose Fix inside AIDA's zero-tool sandbox,
and confines all file writes to the repository.";

/// Clap arguments for `aida review ui`.
// trace:STORY-3120 | ai:antigravity
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ReviewUiArgs {
    /// Input SARIF 2.1.0 file produced by a previous review. When omitted,
    /// discovers SARIF files from `AIDA_REVIEW_SARIF_DIR`, `.aida/reviews/`,
    /// `.aida/review-telemetry/sarif/`, and the repository root, opening the
    /// newest run automatically.
    #[clap(long, value_name = "PATH")]
    pub sarif: Option<PathBuf>,

    /// Additional directory to scan for SARIF 2.1.0 files (also honors the
    /// `AIDA_REVIEW_SARIF_DIR` environment variable).
    #[clap(long, alias = "dir", value_name = "DIR")]
    pub sarif_dir: Option<PathBuf>,

    /// Git revision used for trusted exclusion policy and pinned-blob
    /// on-demand Propose Fix context (default: `HEAD`).
    #[clap(long = "ref", value_name = "REV")]
    pub git_ref: Option<String>,

    /// Loopback TCP port on 127.0.0.1 (0 picks a free ephemeral port).
    #[clap(long, value_name = "PORT", default_value_t = 0)]
    pub port: u16,

    /// Optional repo-relative path to persist updated SARIF 2.1.0 (`fixes` and
    /// `suppressions`) as you triage.
    #[clap(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Agent used for on-demand Propose Fix requests inside the UI
    /// (or set AIDA_REVIEW_RUNNER_CMD to run your own command).
    #[clap(long, value_name = "AGENT")]
    pub agent: Option<String>,

    /// Reasoning effort for on-demand Propose Fix requests.
    #[clap(long, value_name = "LEVEL")]
    #[clap(help_heading = "Advanced")]
    pub effort: Option<String>,

    /// Model override for on-demand Propose Fix requests.
    #[clap(long, value_name = "MODEL")]
    #[clap(help_heading = "Advanced")]
    pub model: Option<String>,

    /// Git remote used by the Team Review Home Base sync (default: `origin`).
    #[clap(long, value_name = "REMOTE")]
    #[clap(help_heading = "Team Sync")]
    pub remote: Option<String>,

    /// Conflict-free Git ref for team review runs & feedback (default: `refs/aida/reviews`;
    /// shorthand like `aida/reviews` maps to orphan branch `refs/heads/aida/reviews`).
    #[clap(long, value_name = "REF")]
    #[clap(help_heading = "Team Sync")]
    pub sync_ref: Option<String>,

    /// Additional local Git repository roots registered for in-UI project switching
    /// (repeatable; also loads operator config `~/.config/aida/review-projects.toml`).
    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    #[clap(long = "repo", value_name = "DIR")]
    pub repos: Vec<PathBuf>,

    /// Dev-only: serve `review_workbench.html` directly from disk on every `GET /`
    /// so UI edits reload on browser refresh without recompiling.
    #[clap(long, hide = true, value_name = "PATH")]
    pub dev_html: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppliedSnapshot {
    start_line: usize,
    old_lines: Vec<String>,
    new_line_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct AlternativeApproach {
    title: String,
    summary: String,
    #[serde(default)]
    pros: Vec<String>,
    #[serde(default)]
    cons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacement_code: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct FindingExplanation {
    #[serde(default)]
    code_walkthrough: String,
    #[serde(default)]
    failure_scenario: String,
    #[serde(default)]
    why_fix_works: String,
    #[serde(default)]
    tradeoffs_and_risks: Vec<String>,
    #[serde(default)]
    alternatives: Vec<AlternativeApproach>,
    #[serde(default)]
    verification_checks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct QaTurn {
    question: String,
    answer: String,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Append-only team feedback, Decision Brief, and Q&A event persisted in
/// `<sarif>.feedback.jsonl`, synced over `refs/aida/reviews`, and mirrored into
/// exported SARIF `properties.aidaFeedback` / `aidaExplanation` / `aidaQaHistory`.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct FeedbackEvent {
    id: String,
    fingerprint: String,
    author: String,
    timestamp: String,
    /// `"thumbs_up"` | `"thumbs_down"` | `"approve"` | `"comment"` | `"explain"` | `"qa"`
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    explanation: Option<FindingExplanation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    qa_question: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    retracted: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FeedbackSummary {
    thumbs_up_by: Vec<String>,
    thumbs_down_by: Vec<String>,
    approved_by: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    down_tags: BTreeMap<String, usize>,
    comments: Vec<FeedbackEvent>,
}

/// Secondary file/line reference parsed from SARIF 2.1.0 `result.relatedLocations[]`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-925 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UiRelatedLocation {
    path: String,
    start_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UiFinding {
    id: usize,
    sarif_result_index: usize,
    fingerprint: String,
    mode: String, // "confirmed" | "refuted"
    severity: String,
    category: String,
    rule_id: String,
    path: String,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    existing_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suggestion_code: Option<String>,
    start_line: usize,
    end_line: usize,
    original_start_line: usize,
    anchor_status: String, // "exact" | "trimmed_whitespace" | "reanchored" | "stale" | "unanchored"
    status: String,        // "pending" | "applied" | "dismissed" | "refuted"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dismiss_reason: Option<String>,
    refuted_by_challenger: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_snapshot: Option<AppliedSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ack_comment_line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    explanation: Option<FindingExplanation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    qa_history: Vec<QaTurn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    related_locations: Vec<UiRelatedLocation>,
    #[serde(default)]
    feedback: FeedbackSummary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckoutIdentity {
    root_canon: PathBuf,
    git_dir_canon: PathBuf,
    common_dir_canon: PathBuf,
    #[cfg(unix)]
    root_dev_ino: (u64, u64),
    #[cfg(unix)]
    git_dir_dev_ino: (u64, u64),
    #[cfg(unix)]
    common_dev_ino: (u64, u64),
}

#[derive(Debug, Clone, Serialize)]
struct RegisteredProject {
    index: usize,
    name: String,
    #[serde(skip_serializing)]
    path: PathBuf,
    #[serde(skip_serializing)]
    identity: CheckoutIdentity,
    path_display: String,
    forge: String,
    branch: String,
}

#[derive(Clone)]
struct SavedProjectSession {
    project_root: PathBuf,
    repo_name: String,
    git_ref: String,
    default_author: String,
    remote: String,
    sync_ref: String,
    has_active_review: bool,
    active_scope: Option<String>,
    active_sarif_path: PathBuf,
    sarif_path_display: String,
    active_sarif_index: usize,
    discovered_sarifs: Vec<DiscoveredSarif>,
    out_sarif: Option<PathBuf>,
    sarif_doc: serde_json::Value,
    trusted: TrustedBase,
    trusted_work_items_rules: Option<aida_core::review_engine::ProjectReviewRulesConfig>,
    cached_scope_context: BTreeMap<String, String>,
    exclude_patterns: Vec<String>,
    findings: Vec<UiFinding>,
    feedback_events: Vec<FeedbackEvent>,
    active_work_items: Vec<crate::review_work_items::WorkItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct OperatorProjectsConfig {
    #[serde(default)]
    repos: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct StateSnapshot {
    repo_name: String,
    project_root: String,
    git_ref: String,
    default_author: String,
    remote: String,
    sync_ref: String,
    has_active_review: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_scope: Option<String>,
    sarif_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback_path: Option<String>,
    active_sarif_index: usize,
    discovered_sarifs: Vec<DiscoveredSarif>,
    #[serde(skip_serializing_if = "Option::is_none")]
    out_sarif: Option<String>,
    findings: Vec<UiFinding>,
    files: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    active_work_items: Vec<crate::review_work_items::WorkItem>,
    #[serde(default)]
    projects: Vec<RegisteredProject>,
    active_project_index: usize,
    state_generation: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ReanchoredShift {
    id: usize,
    delta: isize,
    start_line: usize,
}

/// One changed file in the Whole-PR File Diff Explorer (`STORY-HOME-913`).
// trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
#[derive(Debug, Clone, Serialize)]
struct PrDiffFileEntry {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_path: Option<String>,
    status: String, // "added" | "modified" | "deleted" | "renamed"
    additions: usize,
    deletions: usize,
    is_binary: bool,
    confirmed_count: usize,
    high_count: usize,
    finding_ids: Vec<usize>,
}

/// Summary of all reviewable changed files in the active comparison range (`GET /api/pr-diff`).
// trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
#[derive(Debug, Clone, Serialize)]
struct PrDiffSummary {
    base_ref: String,
    head_ref: String,
    total_files: usize,
    total_additions: usize,
    total_deletions: usize,
    files: Vec<PrDiffFileEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// Every changed path, excluded ones included; never sent to the browser.
    // trace:STORY-3559 | ai:claude
    #[serde(skip)]
    all_changed_paths: BTreeSet<String>,
    #[serde(skip)]
    hidden_move_paths: BTreeSet<String>,
}

/// One explorer request's commits and the exclusions that hide paths in it.
// trace:STORY-3559 | ai:claude
struct ExplorerScope {
    base: String,
    head: String,
    exclude_patterns: Vec<String>,
}

/// One parsed line of a unified file diff (`POST /api/pr-file-diff`).
// trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
#[derive(Debug, Clone, Serialize)]
struct PrDiffRow {
    kind: String, // "hunk" | "ctx" | "add" | "del"
    #[serde(skip_serializing_if = "Option::is_none")]
    old_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_line: Option<usize>,
    text: String,
}

/// Bounded per-file diff plus inline anchored findings (`POST /api/pr-file-diff`).
// trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
#[derive(Debug, Clone, Serialize)]
struct PrFileDiffResponse {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_path: Option<String>,
    base_ref: String,
    head_ref: String,
    status: String,
    additions: usize,
    deletions: usize,
    is_binary: bool,
    truncated: bool,
    rows: Vec<PrDiffRow>,
    findings: Vec<UiFinding>,
}

#[derive(Clone)]
pub(crate) struct WorkbenchState {
    project_root: PathBuf,
    repo_name: String,
    git_ref: String,
    default_author: String,
    remote: String,
    sync_ref: String,
    has_active_review: bool,
    active_scope: Option<String>,
    active_sarif_path: PathBuf,
    sarif_path_display: String,
    active_sarif_index: usize,
    discovered_sarifs: Vec<DiscoveredSarif>,
    out_sarif: Option<PathBuf>,
    sarif_doc: serde_json::Value,
    trusted: TrustedBase,
    /// Work-item rules loaded strictly from the repository's verified trusted default branch
    /// (never from a checked-out PR `HEAD`).
    // trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
    trusted_work_items_rules: Option<aida_core::review_engine::ProjectReviewRulesConfig>,
    /// Cached `scope -> "<title> <head_branch>"` context populated from Home Base snapshots
    /// so opening a PR linked only by its title still surfaces its work item in the drawer.
    cached_scope_context: BTreeMap<String, String>,
    exclude_patterns: Vec<String>,
    agent_flag: Option<String>,
    effort_flag: Option<String>,
    model_flag: Option<String>,
    dev_html: Option<PathBuf>,
    findings: Vec<UiFinding>,
    feedback_events: Vec<FeedbackEvent>,
    active_work_items: Vec<crate::review_work_items::WorkItem>,
    registered_projects: Vec<RegisteredProject>,
    active_project_index: usize,
    state_generation: u64,
    saved_project_sessions: BTreeMap<usize, SavedProjectSession>,
    launch_args: ReviewUiArgs,
    token: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PrCommentPreviewRequest {
    #[serde(default = "default_true")]
    include_waivers: bool,
    #[serde(default)]
    include_dismissed: bool,
    #[serde(default)]
    finding_ids: Option<Vec<usize>>,
}

#[derive(Debug, Clone, Serialize)]
struct PrCommentFindingOption {
    id: usize,
    severity: String,
    status: String,
    path: String,
    start_line: usize,
    included: bool,
}

#[derive(Debug, Clone, Serialize)]
struct PrCommentPreviewResponse {
    markdown: String,
    markdown_bytes: usize,
    max_bytes: usize,
    truncated: bool,
    finding_count: usize,
    waiver_count: usize,
    finding_options: Vec<PrCommentFindingOption>,
}

fn compute_finding_fingerprint(
    path: &str,
    rule_id: &str,
    existing_code: Option<&str>,
    message: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(path.trim().as_bytes());
    h.update(b"\0");
    h.update(rule_id.trim().as_bytes());
    h.update(b"\0");
    let basis = existing_code
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| message.lines().next().unwrap_or("").trim());
    for line in basis.lines() {
        h.update(line.trim().as_bytes());
        h.update(b"\n");
    }
    let digest = h.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn summarize_feedback_for_fingerprint(
    events: &[FeedbackEvent],
    fingerprint: &str,
) -> FeedbackSummary {
    let mut up_state: BTreeMap<String, bool> = BTreeMap::new();
    let mut down_state: BTreeMap<String, (bool, Option<String>)> = BTreeMap::new();
    let mut approve_state: BTreeMap<String, bool> = BTreeMap::new();
    let mut comments: Vec<FeedbackEvent> = Vec::new();

    for ev in events.iter().filter(|e| e.fingerprint == fingerprint) {
        match ev.kind.as_str() {
            "thumbs_up" => {
                up_state.insert(ev.author.clone(), !ev.retracted);
            }
            "thumbs_down" => {
                down_state.insert(ev.author.clone(), (!ev.retracted, ev.tag.clone()));
            }
            "approve" => {
                approve_state.insert(ev.author.clone(), !ev.retracted);
            }
            "comment" if !ev.retracted => {
                comments.push(ev.clone());
            }
            _ => {}
        }
    }

    let thumbs_up_by: Vec<String> = up_state
        .into_iter()
        .filter_map(|(a, on)| on.then_some(a))
        .collect();
    let mut thumbs_down_by = Vec::new();
    let mut down_tags: BTreeMap<String, usize> = BTreeMap::new();
    for (author, (on, tag)) in down_state {
        if on {
            thumbs_down_by.push(author);
            if let Some(t) = tag.filter(|s| !s.trim().is_empty()) {
                *down_tags.entry(t).or_insert(0) += 1;
            }
        }
    }
    let approved_by: Vec<String> = approve_state
        .into_iter()
        .filter_map(|(a, on)| on.then_some(a))
        .collect();

    FeedbackSummary {
        thumbs_up_by,
        thumbs_down_by,
        approved_by,
        down_tags,
        comments,
    }
}

fn feedback_sidecar_rel_path(project_root: &Path, sarif_path: &Path) -> PathBuf {
    let resolved = if sarif_path.is_absolute() {
        sarif_path.to_path_buf()
    } else {
        project_root.join(sarif_path)
    };
    let rel_sarif = resolved
        .strip_prefix(project_root)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| {
            let name = sarif_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("review.sarif");
            PathBuf::from(".aida").join("reviews").join(name)
        });
    let mut os = rel_sarif.into_os_string();
    os.push(".feedback.jsonl");
    PathBuf::from(os)
}

fn parse_feedback_jsonl(raw: &str) -> Vec<FeedbackEvent> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<FeedbackEvent>(trimmed) {
            out.push(ev);
        }
    }
    out
}

fn format_feedback_jsonl(events: &[FeedbackEvent]) -> String {
    let mut out = String::new();
    for ev in events {
        if let Ok(line) = serde_json::to_string(ev) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

fn extract_embedded_sarif_feedback(sarif_doc: &serde_json::Value) -> Vec<FeedbackEvent> {
    let mut out = Vec::new();
    let Some(results) = sarif_doc
        .get("runs")
        .and_then(|r| r.get(0))
        .and_then(|r0| r0.get("results"))
        .and_then(|res| res.as_array())
    else {
        return out;
    };
    for item in results {
        let Some(arr) = item
            .get("properties")
            .and_then(|p| p.get("aidaFeedback"))
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for ev_val in arr {
            if let Ok(ev) = serde_json::from_value::<FeedbackEvent>(ev_val.clone()) {
                out.push(ev);
            }
        }
    }
    out
}

fn generate_session_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("CSPRNG failure: {e}"))?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn split_lines_preserving_meta(text: &str) -> (Vec<String>, bool, bool) {
    let uses_crlf = text.contains("\r\n");
    let trailing_nl = text.ends_with('\n');
    let normalized = text.replace("\r\n", "\n");
    let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);
    let lines = if trimmed.is_empty() && !trailing_nl {
        Vec::new()
    } else {
        trimmed.split('\n').map(str::to_string).collect()
    };
    (lines, uses_crlf, trailing_nl)
}

fn join_lines_preserving_meta(lines: &[String], uses_crlf: bool, trailing_nl: bool) -> String {
    let sep = if uses_crlf { "\r\n" } else { "\n" };
    let mut out = lines.join(sep);
    if trailing_nl {
        out.push_str(sep);
    }
    out
}

const MAX_RELATED_LOCATIONS: usize = 24;
const MAX_RELATED_LOCATION_MSG_CHARS: usize = 240;

fn sanitize_related_location_path(
    project_root: &Path,
    raw: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.contains("://")
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| c.is_control() || c == '\0')
        || !is_safe_repo_rel_path(trimmed)
    {
        return None;
    }
    // Reject Windows drive-letter prefixes such as `C:foo`.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg == ".git" {
            return None;
        }
    }
    // Enforce the shared review exclusion classifier (built-in credential/substrate rules +
    // custom globs), matching `read_review_source` and the Files Changed explorer.
    if aida_core::review_engine::classify_raw_path_exclusion(trimmed.as_bytes(), excludes).is_some()
    {
        return None;
    }
    // Fail closed for symlinks (escaping or in-root aliases), directories, and unresolved/unreadable
    // paths so editor links never resolve outside the repository or into excluded targets.
    let root_canon = std::fs::canonicalize(project_root).ok()?;
    let mut cur = project_root.to_path_buf();
    let mut final_meta = None;
    for seg in trimmed.split('/') {
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        final_meta = Some(meta);
    }
    let final_meta = final_meta?;
    if !final_meta.file_type().is_file() {
        return None;
    }
    let cand_canon = std::fs::canonicalize(&cur).ok()?;
    let rel_canon = cand_canon.strip_prefix(&root_canon).ok()?;
    let rel_canon_str = rel_canon.to_str()?;
    if !is_safe_repo_rel_path(rel_canon_str)
        || aida_core::review_engine::classify_raw_path_exclusion(rel_canon_str.as_bytes(), excludes)
            .is_some()
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Extract safe, non-excluded SARIF 2.1.0 `result.relatedLocations[]` entries for one finding.
// trace:STORY-b6b1278890774ef993d2ebc327862470-925 | ai:antigravity
fn extract_related_locations(
    project_root: &Path,
    sarif_doc: &serde_json::Value,
    sarif_result_index: usize,
    excludes: &[(&str, CompiledGlob)],
) -> Vec<UiRelatedLocation> {
    let Some(items) = sarif_doc
        .get("runs")
        .and_then(|r| r.get(0))
        .and_then(|r0| r0.get("results"))
        .and_then(|res| res.get(sarif_result_index))
        .and_then(|item| item.get("relatedLocations"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for loc in items {
        if out.len() >= MAX_RELATED_LOCATIONS {
            break;
        }
        let Some(raw_uri) = loc
            .pointer("/physicalLocation/artifactLocation/uri")
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let Some(path) = sanitize_related_location_path(project_root, raw_uri, excludes) else {
            continue;
        };
        let start_line = loc
            .pointer("/physicalLocation/region/startLine")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1)
            .unwrap_or(1);
        let end_line = loc
            .pointer("/physicalLocation/region/endLine")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= start_line);
        let message = loc
            .pointer("/message/text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.chars()
                    .take(MAX_RELATED_LOCATION_MSG_CHARS)
                    .collect::<String>()
            });
        let dedup_key = (
            path.clone(),
            start_line,
            end_line,
            message.clone().unwrap_or_default(),
        );
        if seen.insert(dedup_key) {
            out.push(UiRelatedLocation {
                path,
                start_line,
                end_line,
                message,
            });
        }
    }
    out
}

impl WorkbenchState {
    fn load_sarif_findings(
        project_root: &Path,
        git_ref: &str,
        sarif_path: &Path,
        excludes: &[(&str, CompiledGlob)],
    ) -> Result<(serde_json::Value, Vec<UiFinding>)> {
        let meta = std::fs::metadata(sarif_path)
            .with_context(|| format!("read SARIF metadata {}", sarif_path.display()))?;
        anyhow::ensure!(
            meta.is_file(),
            "SARIF input {} must be a regular file",
            sarif_path.display()
        );
        anyhow::ensure!(
            meta.len() <= MAX_SARIF_INPUT_BYTES,
            "SARIF input {} exceeds {} MiB limit",
            sarif_path.display(),
            MAX_SARIF_INPUT_BYTES / (1024 * 1024)
        );
        let raw_sarif = std::fs::read_to_string(sarif_path)
            .with_context(|| format!("read SARIF {}", sarif_path.display()))?;
        Self::load_sarif_from_text(
            project_root,
            git_ref,
            &raw_sarif,
            &sarif_path.display().to_string(),
            excludes,
        )
    }

    fn load_sarif_from_text(
        project_root: &Path,
        git_ref: &str,
        raw_sarif: &str,
        label: &str,
        excludes: &[(&str, CompiledGlob)],
    ) -> Result<(serde_json::Value, Vec<UiFinding>)> {
        let sarif_doc: serde_json::Value =
            serde_json::from_str(raw_sarif).with_context(|| format!("parse SARIF JSON {label}"))?;

        let extracted = extract_all_findings_from_sarif(&sarif_doc);
        let mut findings = Vec::with_capacity(extracted.len());
        for (pos, entry) in extracted.into_iter().enumerate() {
            let f = entry.finding;
            let file_text = read_review_source(project_root, None, &f.path, excludes)
                .ok()
                .flatten()
                .or_else(|| {
                    read_review_source(project_root, Some(git_ref), &f.path, excludes)
                        .ok()
                        .flatten()
                });

            let mut start_line = f
                .resolved_span
                .as_ref()
                .map(|s| s.start_line)
                .or(f.start_line)
                .unwrap_or(1)
                .max(1);
            let mut end_line = f
                .resolved_span
                .as_ref()
                .map(|s| s.end_line)
                .or(f.end_line)
                .unwrap_or(start_line)
                .max(start_line);
            let mut existing_code = f.existing_code.clone();
            let mut anchor_status = f
                .anchor_status
                .clone()
                .unwrap_or_else(|| "exact".to_string());

            if let Some(ref content) = file_text {
                let (lines, _, _) = split_lines_preserving_meta(content);
                if let Some(ref snippet) = existing_code {
                    if let Some(span) = anchor_snippet_lines(content, snippet, Some(start_line)) {
                        start_line = span.start_line;
                        end_line = span.end_line;
                        anchor_status = span.match_kind;
                    } else {
                        anchor_status = "stale".to_string();
                    }
                // trace:BUG-2856 | ai:antigravity
                } else if !lines.is_empty() && start_line >= 1 && start_line <= lines.len() {
                    let clamped_end = end_line.min(lines.len()).max(start_line);
                    existing_code = Some(lines[start_line - 1..clamped_end].join("\n"));
                    end_line = clamped_end;
                }
            } else {
                anchor_status = "unanchored".to_string();
            }

            let is_refuted = entry.suppressed_reason.is_some();
            let fingerprint = compute_finding_fingerprint(
                &f.path,
                &entry.rule_id,
                existing_code.as_deref(),
                &f.message,
            );
            let related_locations = extract_related_locations(
                project_root,
                &sarif_doc,
                entry.sarif_result_index,
                excludes,
            );
            findings.push(UiFinding {
                id: pos + 1,
                sarif_result_index: entry.sarif_result_index,
                fingerprint,
                mode: if is_refuted {
                    "refuted".to_string()
                } else {
                    "confirmed".to_string()
                },
                severity: f.severity.to_ascii_lowercase(),
                category: f.category,
                rule_id: entry.rule_id,
                path: f.path,
                message: f.message,
                existing_code,
                suggestion_code: f.suggestion_code,
                start_line,
                end_line,
                original_start_line: start_line,
                anchor_status,
                status: if is_refuted {
                    "refuted".to_string()
                } else {
                    "pending".to_string()
                },
                dismiss_reason: entry.suppressed_reason,
                refuted_by_challenger: entry.refuted_by_challenger,
                applied_snapshot: None,
                ack_comment_line: None,
                explanation: None,
                qa_history: Vec::new(),
                related_locations,
                feedback: FeedbackSummary::default(),
            });
        }
        Ok((sarif_doc, findings))
    }

    fn load_feedback_events(
        project_root: &Path,
        sarif_path: &Path,
        sarif_doc: &serde_json::Value,
    ) -> Vec<FeedbackEvent> {
        let mut events = extract_embedded_sarif_feedback(sarif_doc);
        let mut seen: BTreeSet<String> = events.iter().map(|e| e.id.clone()).collect();
        let sidecar_abs = project_root.join(feedback_sidecar_rel_path(project_root, sarif_path));
        if let Ok(meta) = std::fs::symlink_metadata(&sidecar_abs) {
            if meta.file_type().is_file() && meta.len() <= MAX_SARIF_INPUT_BYTES {
                if let Ok(raw) = std::fs::read_to_string(&sidecar_abs) {
                    for ev in parse_feedback_jsonl(&raw) {
                        if seen.insert(ev.id.clone()) {
                            events.push(ev);
                        }
                    }
                }
            }
        }
        events
    }

    fn refresh_feedback_summaries(&mut self) {
        for f in &mut self.findings {
            f.feedback = summarize_feedback_for_fingerprint(&self.feedback_events, &f.fingerprint);
            let mut latest_exp: Option<FindingExplanation> = None;
            let mut qa_turns: Vec<QaTurn> = Vec::new();
            for ev in self
                .feedback_events
                .iter()
                .filter(|e| e.fingerprint == f.fingerprint && !e.retracted)
            {
                match ev.kind.as_str() {
                    "explain" => {
                        if let Some(ref exp) = ev.explanation {
                            latest_exp = Some(exp.clone());
                        }
                    }
                    "qa" => {
                        if let (Some(q), Some(a)) = (ev.qa_question.as_deref(), ev.body.as_deref())
                        {
                            qa_turns.push(QaTurn {
                                question: q.to_string(),
                                answer: a.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            if latest_exp.is_some() {
                f.explanation = latest_exp;
            }
            if !qa_turns.is_empty() {
                f.qa_history = qa_turns;
            }
        }
    }

    fn persist_feedback_sidecar(&self) -> Result<()> {
        let sidecar_rel = feedback_sidecar_rel_path(&self.project_root, &self.active_sarif_path);
        let jsonl = self.export_feedback_jsonl();
        write_output(&self.project_root, &sidecar_rel, &jsonl)?;
        self.auto_save_sarif_if_configured()?;
        Ok(())
    }

    fn open_regular_file_nofollow_nonblock(path: &Path) -> Option<std::fs::File> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let fd = rustix::fs::open(
                path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok()?;
            Some(std::fs::File::from(fd))
        }
        #[cfg(not(unix))]
        {
            std::fs::File::open(path).ok()
        }
    }

    fn read_bounded_regular_file_text(
        path: &Path,
        max_bytes: u64,
        require_operator_perms: bool,
    ) -> Option<String> {
        let file = Self::open_regular_file_nofollow_nonblock(path)?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() || meta.len() > max_bytes {
            return None;
        }
        #[cfg(unix)]
        if require_operator_perms {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid has no preconditions and cannot fail.
            let my_uid = unsafe { libc::geteuid() };
            if meta.uid() != my_uid || (meta.mode() & 0o022) != 0 {
                return None;
            }
        }
        #[cfg(not(unix))]
        let _ = require_operator_perms;

        let mut buf = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .ok()?;
        if (buf.len() as u64) > max_bytes {
            return None;
        }
        String::from_utf8(buf).ok()
    }

    fn user_projects_config_path() -> Option<PathBuf> {
        let env = Environment::capture();
        if let Ok(xdg) = env.var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            let base = Path::new(trimmed);
            if !trimmed.is_empty() && base.is_absolute() {
                return Some(base.join("aida/review-projects.toml"));
            }
        }
        let home = aida_core::home::home_in(&|k| {
            env.var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })?;
        home.is_absolute()
            .then(|| home.join(".config/aida/review-projects.toml"))
    }

    /// Load operator-owned project paths from `path`, refusing symlinks, untrusted
    /// lexical or redirected ancestors, writable/oversized files, or any path that
    /// resolves inside `launch_root` or its Git metadata directory.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    fn load_operator_project_paths_from(
        path: &Path,
        launch_root: &Path,
    ) -> Option<(PathBuf, Vec<PathBuf>)> {
        if !path.is_absolute() {
            return None;
        }
        let parent = path.parent()?;
        #[cfg(unix)]
        {
            if crate::launch::review_runner::validate_path_ancestors(path).is_err() {
                return None;
            }
        }
        let parent_canon = std::fs::canonicalize(parent).ok()?;
        #[cfg(unix)]
        if parent_canon != parent
            && crate::launch::review_runner::validate_path_ancestors(&parent_canon.join("probe"))
                .is_err()
        {
            return None;
        }
        // Keep operator registry configuration strictly outside the launch checkout and
        // any Git metadata directory so repository-controlled files can never grant access.
        let launch_canon = std::fs::canonicalize(launch_root).ok()?;
        if parent_canon.starts_with(&launch_canon) {
            return None;
        }
        if let Ok(common_dir) = crate::review_hub::git_common_dir(&launch_canon) {
            if let Ok(common_canon) = std::fs::canonicalize(&common_dir) {
                if parent_canon.starts_with(&common_canon) {
                    return None;
                }
            }
        }
        if parent_canon
            .components()
            .any(|c| c.as_os_str() == std::ffi::OsStr::new(".git"))
        {
            return None;
        }

        const MAX_CONFIG_BYTES: u64 = 64 * 1024;
        let text = Self::read_bounded_regular_file_text(path, MAX_CONFIG_BYTES, true)?;
        let cfg = toml::from_str::<OperatorProjectsConfig>(&text).ok()?;
        let repos = cfg
            .repos
            .into_iter()
            .map(|r| PathBuf::from(r.trim()))
            .filter(|p| p.is_absolute())
            .collect();
        Some((parent_canon, repos))
    }

    fn load_operator_project_paths(launch_root: &Path) -> Option<(PathBuf, Vec<PathBuf>)> {
        let path = Self::user_projects_config_path()?;
        Self::load_operator_project_paths_from(&path, launch_root)
    }

    /// Bounded, non-blocking forge badge lookup for project switcher rows.
    /// Reads `.aida/config.toml` only if it is a small non-symlink regular file
    /// (never blocking on a FIFO or huge file), falling back to bounded `git remote get-url origin`.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    fn detect_project_forge_badge(root: &Path) -> String {
        let cfg_path = root.join(".aida/config.toml");
        if let Some(text) = Self::read_bounded_regular_file_text(&cfg_path, 64 * 1024, false) {
            if let Ok(val) = toml::from_str::<toml::Value>(&text) {
                if let Some(prov) = val
                    .get("forge")
                    .and_then(|f| f.get("provider"))
                    .and_then(|p| p.as_str())
                {
                    match prov.trim().to_ascii_lowercase().as_str() {
                        "github" => return "github".to_string(),
                        "gitlab" => return "gitlab".to_string(),
                        _ => {}
                    }
                }
            }
        }
        let mut cmd = aida_core::git_ops::host_fetch_git_command(root);
        cmd.args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "remote",
            "get-url",
            "origin",
        ]);
        if let BoundedCommandOutput::Completed(out) =
            command_output_with_timeout_capped(cmd, Duration::from_secs(2), 4096)
        {
            if out.status.success() {
                let url = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                if url.contains("github") {
                    return "github".to_string();
                }
                if url.contains("gitlab") {
                    return "gitlab".to_string();
                }
            }
        }
        "local".to_string()
    }

    /// Verify that `dir` is a real Git worktree root (rejecting fake empty `.git` dirs)
    /// and capture its stable checkout identity (canonical root + per-worktree git dir +
    /// git common dir + Unix dev/ino).
    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    fn verify_git_checkout_root(dir: &Path, reject_leaf_symlink: bool) -> Option<CheckoutIdentity> {
        if reject_leaf_symlink {
            let meta = std::fs::symlink_metadata(dir).ok()?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return None;
            }
        }
        let root_canon = std::fs::canonicalize(dir).ok()?;
        let root_meta = std::fs::symlink_metadata(&root_canon).ok()?;
        if !root_meta.file_type().is_dir() {
            return None;
        }
        let mut cmd = aida_core::git_ops::host_fetch_git_command(&root_canon);
        cmd.args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "rev-parse",
            "--show-toplevel",
        ]);
        let BoundedCommandOutput::Completed(out) =
            command_output_with_timeout_capped(cmd, Duration::from_secs(3), 4096)
        else {
            return None;
        };
        if !out.status.success() {
            return None;
        }
        let toplevel_raw = String::from_utf8(out.stdout).ok()?;
        let toplevel = toplevel_raw.trim_end_matches(&['\n', '\r'][..]);
        if toplevel.is_empty() {
            return None;
        }
        let toplevel_canon = std::fs::canonicalize(toplevel).ok()?;
        if toplevel_canon != root_canon {
            return None;
        }
        // Per-worktree `--git-dir` distinguishes linked worktrees that share one common dir.
        let mut gd_cmd = aida_core::git_ops::host_fetch_git_command(&root_canon);
        gd_cmd.args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "rev-parse",
            "--git-dir",
        ]);
        let BoundedCommandOutput::Completed(gd_out) =
            command_output_with_timeout_capped(gd_cmd, Duration::from_secs(3), 4096)
        else {
            return None;
        };
        if !gd_out.status.success() {
            return None;
        }
        let gd_raw = String::from_utf8(gd_out.stdout).ok()?;
        let gd_trimmed = gd_raw.trim_end_matches(&['\n', '\r'][..]);
        if gd_trimmed.is_empty() {
            return None;
        }
        let gd_path = Path::new(gd_trimmed);
        let gd_abs = if gd_path.is_absolute() {
            gd_path.to_path_buf()
        } else {
            root_canon.join(gd_path)
        };
        let git_dir_canon = std::fs::canonicalize(&gd_abs).ok()?;
        let git_dir_meta = std::fs::symlink_metadata(&git_dir_canon).ok()?;
        if !git_dir_meta.file_type().is_dir() {
            return None;
        }

        let common_dir = crate::review_hub::git_common_dir(&root_canon).ok()?;
        let common_dir_canon = std::fs::canonicalize(&common_dir).ok()?;
        let common_meta = std::fs::symlink_metadata(&common_dir_canon).ok()?;
        if !common_meta.file_type().is_dir() {
            return None;
        }
        #[cfg(unix)]
        let (root_dev_ino, git_dir_dev_ino, common_dev_ino) = {
            use std::os::unix::fs::MetadataExt;
            (
                (root_meta.dev(), root_meta.ino()),
                (git_dir_meta.dev(), git_dir_meta.ino()),
                (common_meta.dev(), common_meta.ino()),
            )
        };
        Some(CheckoutIdentity {
            root_canon,
            git_dir_canon,
            common_dir_canon,
            #[cfg(unix)]
            root_dev_ino,
            #[cfg(unix)]
            git_dir_dev_ino,
            #[cfg(unix)]
            common_dev_ino,
        })
    }

    /// Build the host-validated allowlist of switchable local Git repositories
    /// (launch checkout first, then `--repo` CLI flags, then operator config).
    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    fn build_project_registry(launch_root: &Path, cli_repos: &[PathBuf]) -> Vec<RegisteredProject> {
        let mut candidates: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        candidates.push((launch_root.to_path_buf(), None));
        candidates.extend(cli_repos.iter().cloned().map(|p| (p, None)));
        if let Some((cfg_parent_canon, cfg_repos)) = Self::load_operator_project_paths(launch_root)
        {
            candidates.extend(
                cfg_repos
                    .into_iter()
                    .map(|p| (p, Some(cfg_parent_canon.clone()))),
            );
        }

        let mut seen = BTreeSet::new();
        let mut projects = Vec::new();
        for (cand, cfg_parent_canon) in candidates {
            let Some(identity) = Self::verify_git_checkout_root(&cand, false) else {
                continue;
            };
            // Refuse any operator-config entry whose own repository or Git metadata
            // contains the config file itself.
            if let Some(ref cfg_parent) = cfg_parent_canon {
                if cfg_parent.starts_with(&identity.root_canon)
                    || cfg_parent.starts_with(&identity.git_dir_canon)
                    || cfg_parent.starts_with(&identity.common_dir_canon)
                {
                    continue;
                }
            }
            let canon = identity.root_canon.clone();
            if !seen.insert(canon.clone()) {
                continue;
            }
            let name = canon
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("repository")
                .to_string();
            let forge = Self::detect_project_forge_badge(&canon);
            let branch = crate::review_hub::git_current_branch(&canon);
            let index = projects.len();
            projects.push(RegisteredProject {
                index,
                name,
                path_display: canon.display().to_string(),
                path: canon,
                identity,
                forge,
                branch,
            });
            if projects.len() >= 64 {
                break;
            }
        }
        projects
    }

    /// Re-verify that the currently active checkout still matches the exact
    /// directory and Git worktree identity admitted at launch.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    fn verify_active_checkout_identity(&self) -> std::result::Result<(), String> {
        let Some(active) = self.registered_projects.get(self.active_project_index) else {
            return Ok(());
        };
        if Self::verify_git_checkout_root(&self.project_root, true).as_ref()
            != Some(&active.identity)
        {
            return Err(format!(
                "active project `{}` directory or Git identity changed since admission; switch project or restart workbench",
                active.name
            ));
        }
        Ok(())
    }

    pub(crate) fn load(args: &ReviewUiArgs) -> Result<Self> {
        let project_root = find_project_root()?;
        let registered_projects = Self::build_project_registry(&project_root, &args.repos);
        let token = generate_session_token()?;
        Self::load_for_root(
            project_root,
            args,
            true,
            registered_projects,
            0,
            1,
            BTreeMap::new(),
            token,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn load_for_root(
        project_root: PathBuf,
        args: &ReviewUiArgs,
        is_launch_repo: bool,
        registered_projects: Vec<RegisteredProject>,
        active_project_index: usize,
        state_generation: u64,
        saved_project_sessions: BTreeMap<usize, SavedProjectSession>,
        token: String,
    ) -> Result<Self> {
        // Scope launch-specific external SARIF env (`AIDA_REVIEW_SARIF_DIR`) strictly to
        // the launch repo so switching to a secondary repo never loads repo A's archive.
        let parent_env = if is_launch_repo {
            Environment::capture().to_pairs()
        } else {
            Vec::new()
        };
        let explicit_sarif = is_launch_repo.then(|| args.sarif.as_deref()).flatten();
        let explicit_sarif_dir = is_launch_repo.then(|| args.sarif_dir.as_deref()).flatten();
        let discovered_sarifs = discover_sarif_files(
            &project_root,
            explicit_sarif,
            explicit_sarif_dir,
            &parent_env,
        );
        let active_path_opt = match explicit_sarif {
            Some(p) => Some(p.to_path_buf()),
            None => discovered_sarifs.first().map(|d| d.path.clone()),
        };

        let git_ref = if is_launch_repo {
            args.git_ref.as_deref().unwrap_or("HEAD").to_string()
        } else {
            "HEAD".to_string()
        };
        let remote = args
            .remote
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_REVIEW_SYNC_REMOTE)
            .to_string();
        let sync_ref =
            normalize_sync_ref(args.sync_ref.as_deref().unwrap_or(DEFAULT_REVIEW_SYNC_REF))?;
        // Switched secondary checkouts must load review policy/excludes strictly from their
        // verified trusted default branch and refuse if HEAD modifies review policy.
        let trusted = if is_launch_repo {
            trusted_review_base(&project_root, &git_ref, Some(&git_ref))?
        } else {
            let trusted_base =
                crate::trusted_config::local_trusted_default_branch_sha(&project_root)
                    .with_context(|| {
                        format!(
                            "switched repository `{}` has no resolvable trusted default branch",
                            project_root.display()
                        )
                    })?;
            trusted_review_base(&project_root, &trusted_base, Some(&git_ref))?
        };
        let trusted_work_items_rules = crate::trusted_config::local_trusted_default_branch_sha(
            &project_root,
        )
        .and_then(|sha| {
            crate::launch::review_tuning::committed_review_rules(&project_root, Some(&sha)).ok()
        });
        let exclude_patterns = trusted.rules.exclude.clone();
        let excludes = compile_exclusions(&exclude_patterns)?;
        let default_author = git_user_identity(&project_root);

        let (
            has_active_review,
            active_sarif_path,
            sarif_path_display,
            sarif_doc,
            findings,
            feedback_events,
        ) = if let Some(active_path) = active_path_opt {
            let (sarif_doc, findings) =
                Self::load_sarif_findings(&project_root, &git_ref, &active_path, &excludes)?;
            let feedback_events =
                Self::load_feedback_events(&project_root, &active_path, &sarif_doc);
            let display = discovered_sarifs
                .first()
                .map(|d| d.display_path.clone())
                .unwrap_or_else(|| {
                    active_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("review.sarif")
                        .to_string()
                });
            (
                true,
                active_path,
                display,
                sarif_doc,
                findings,
                feedback_events,
            )
        } else {
            // Zero-SARIF launch: open directly into Team Review Home Base!
            (
                false,
                project_root
                    .join(".aida")
                    .join("reviews")
                    .join("home.sarif"),
                "No run loaded (Home Base)".to_string(),
                serde_json::json!({"version": "2.1.0", "runs": [{"results": []}]}),
                Vec::new(),
                Vec::new(),
            )
        };

        let repo_name = project_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repository")
            .to_string();

        let mut state = Self {
            project_root,
            repo_name,
            git_ref,
            default_author,
            remote,
            sync_ref,
            has_active_review,
            active_scope: None,
            active_sarif_path,
            sarif_path_display,
            active_sarif_index: 0,
            discovered_sarifs,
            out_sarif: is_launch_repo.then(|| args.out.clone()).flatten(),
            sarif_doc,
            trusted,
            trusted_work_items_rules,
            cached_scope_context: BTreeMap::new(),
            exclude_patterns,
            agent_flag: args.agent.clone(),
            effort_flag: args.effort.clone(),
            model_flag: args.model.clone(),
            dev_html: args.dev_html.clone(),
            findings,
            feedback_events,
            active_work_items: Vec::new(),
            registered_projects,
            active_project_index,
            state_generation,
            saved_project_sessions,
            launch_args: args.clone(),
            token,
        };
        state.filter_related_locations_for_scope();
        state.refresh_feedback_summaries();
        state.refresh_active_work_items();
        Ok(state)
    }

    /// Re-filter secondary `related_locations` against the effective comparison-base exclusions
    /// AND hidden-move decisions collected by `explorer_scope()` / `pr_diff_summary_in()`.
    /// Fails closed (clears related links) if the effective comparison policy cannot be resolved.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-925 | ai:antigravity
    fn sanitize_findings_related_locations(
        &self,
        findings: &mut [UiFinding],
        scope_and_hidden: Option<(&ExplorerScope, &BTreeSet<String>)>,
    ) {
        if !findings.iter().any(|f| !f.related_locations.is_empty()) {
            return;
        }
        let owned_scope;
        let owned_hidden;
        let (scope, hidden_moves) = match scope_and_hidden {
            Some(pair) => pair,
            None => {
                let Ok(sc) = self.explorer_scope() else {
                    for f in findings {
                        f.related_locations.clear();
                    }
                    return;
                };
                let Ok(sum) = self.pr_diff_summary_in(&sc) else {
                    for f in findings {
                        f.related_locations.clear();
                    }
                    return;
                };
                owned_scope = sc;
                owned_hidden = sum.hidden_move_paths;
                (&owned_scope, &owned_hidden)
            }
        };
        let Ok(excludes) = compile_exclusions(&scope.exclude_patterns) else {
            for f in findings {
                f.related_locations.clear();
            }
            return;
        };
        for f in findings {
            f.related_locations.retain(|loc| {
                !hidden_moves.contains(&loc.path)
                    && sanitize_related_location_path(&self.project_root, &loc.path, &excludes)
                        .is_some()
            });
        }
    }

    fn filter_related_locations_for_scope(&mut self) {
        let mut findings = std::mem::take(&mut self.findings);
        self.sanitize_findings_related_locations(&mut findings, None);
        self.findings = findings;
    }

    fn capture_project_session(&self) -> SavedProjectSession {
        SavedProjectSession {
            project_root: self.project_root.clone(),
            repo_name: self.repo_name.clone(),
            git_ref: self.git_ref.clone(),
            default_author: self.default_author.clone(),
            remote: self.remote.clone(),
            sync_ref: self.sync_ref.clone(),
            has_active_review: self.has_active_review,
            active_scope: self.active_scope.clone(),
            active_sarif_path: self.active_sarif_path.clone(),
            sarif_path_display: self.sarif_path_display.clone(),
            active_sarif_index: self.active_sarif_index,
            discovered_sarifs: self.discovered_sarifs.clone(),
            out_sarif: self.out_sarif.clone(),
            sarif_doc: self.sarif_doc.clone(),
            trusted: self.trusted.clone(),
            trusted_work_items_rules: self.trusted_work_items_rules.clone(),
            cached_scope_context: self.cached_scope_context.clone(),
            exclude_patterns: self.exclude_patterns.clone(),
            findings: self.findings.clone(),
            feedback_events: self.feedback_events.clone(),
            active_work_items: self.active_work_items.clone(),
        }
    }

    fn restore_project_session(&mut self, saved: SavedProjectSession, index: usize, next_gen: u64) {
        self.project_root = saved.project_root;
        self.repo_name = saved.repo_name;
        self.git_ref = saved.git_ref;
        self.default_author = saved.default_author;
        self.remote = saved.remote;
        self.sync_ref = saved.sync_ref;
        self.has_active_review = saved.has_active_review;
        self.active_scope = saved.active_scope;
        self.active_sarif_path = saved.active_sarif_path;
        self.sarif_path_display = saved.sarif_path_display;
        self.active_sarif_index = saved.active_sarif_index;
        self.discovered_sarifs = saved.discovered_sarifs;
        self.out_sarif = saved.out_sarif;
        self.sarif_doc = saved.sarif_doc;
        self.trusted = saved.trusted;
        self.trusted_work_items_rules = saved.trusted_work_items_rules;
        self.cached_scope_context = saved.cached_scope_context;
        self.exclude_patterns = saved.exclude_patterns;
        self.findings = saved.findings;
        self.feedback_events = saved.feedback_events;
        self.active_work_items = saved.active_work_items;
        self.active_project_index = index;
        self.state_generation = next_gen;
    }

    fn refresh_registered_project_branches(&mut self) {
        for entry in &mut self.registered_projects {
            if Self::verify_git_checkout_root(&entry.path, true).as_ref() == Some(&entry.identity) {
                entry.branch = crate::review_hub::git_current_branch(&entry.path);
            }
        }
    }

    /// Switch the active Workbench repository to an entry in the host-validated
    /// project registry, verifying checkout identity, preserving unpublished
    /// in-session triage/undo state for outgoing projects, and bumping `state_generation`.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    fn select_project(&mut self, index: usize) -> std::result::Result<(), (&'static str, String)> {
        let Some(target) = self.registered_projects.get(index).cloned() else {
            return Err((
                "404 Not Found",
                format!("project index {index} is not in the registered project allowlist"),
            ));
        };
        if Self::verify_git_checkout_root(&target.path, true).as_ref() != Some(&target.identity) {
            return Err((
                "409 Conflict",
                format!(
                    "registered project `{}` directory or Git identity changed since launch; restart workbench to re-authorize",
                    target.name
                ),
            ));
        }
        if index == self.active_project_index {
            self.refresh_registered_project_branches();
            return Ok(());
        }
        let next_gen = self.state_generation.saturating_add(1);
        let old_index = self.active_project_index;
        let outgoing = self.capture_project_session();

        let mut refreshed = self.registered_projects.clone();
        if let Some(entry) = refreshed.get_mut(index) {
            entry.branch = crate::review_hub::git_current_branch(&entry.path);
        }

        if let Some(mut saved) = self.saved_project_sessions.get(&index).cloned() {
            // Recompute trusted default-branch rules, exclusions, SARIF discovery, and
            // work-item rules fresh on return so policy changes adopted while away take
            // effect immediately; reattach only compatible in-session triage state.
            let fresh_trusted = if index == 0 {
                trusted_review_base(&target.path, &saved.git_ref, Some(&saved.git_ref))
                    .map_err(|e| ("422 Unprocessable Entity", format!("{e:#}")))?
            } else {
                let trusted_base =
                    crate::trusted_config::local_trusted_default_branch_sha(&target.path)
                        .ok_or_else(|| {
                            (
                                "422 Unprocessable Entity",
                                format!(
                            "switched repository `{}` has no resolvable trusted default branch",
                            target.path.display()
                        ),
                            )
                        })?;
                trusted_review_base(&target.path, &trusted_base, Some(&saved.git_ref))
                    .map_err(|e| ("422 Unprocessable Entity", format!("{e:#}")))?
            };
            let fresh_wi_rules = crate::trusted_config::local_trusted_default_branch_sha(
                &target.path,
            )
            .and_then(|sha| {
                crate::launch::review_tuning::committed_review_rules(&target.path, Some(&sha)).ok()
            });
            let fresh_exclude_patterns = fresh_trusted.rules.exclude.clone();
            let fresh_excludes = compile_exclusions(&fresh_exclude_patterns)
                .map_err(|e| ("422 Unprocessable Entity", format!("{e:#}")))?;

            // Retain the saved findings vector verbatim (preserving finding IDs, undo
            // snapshots, reopened confirmed/pending modes, and reanchored line numbers),
            // removing ONLY paths newly excluded by the fresh trusted default-branch rules.
            saved.findings.retain(|f| {
                aida_core::review_engine::classify_raw_path_exclusion(
                    f.path.as_bytes(),
                    &fresh_excludes,
                )
                .is_none()
            });
            // Keep the saved SARIF discovery list and active_sarif_index together so the
            // picker stays aligned with the loaded report until an explicit reload.
            saved.trusted = fresh_trusted;
            saved.trusted_work_items_rules = fresh_wi_rules;
            saved.exclude_patterns = fresh_exclude_patterns;
            saved.cached_scope_context.clear();

            self.saved_project_sessions.remove(&index);
            self.saved_project_sessions.insert(old_index, outgoing);
            self.registered_projects = refreshed;
            self.restore_project_session(saved, index, next_gen);
            self.filter_related_locations_for_scope();
            self.refresh_feedback_summaries();
            self.refresh_active_work_items();
            return Ok(());
        }

        let mut sessions = self.saved_project_sessions.clone();
        sessions.insert(old_index, outgoing);
        let next = Self::load_for_root(
            target.path,
            &self.launch_args,
            index == 0,
            refreshed,
            index,
            next_gen,
            sessions,
            self.token.clone(),
        )
        .map_err(|e| ("422 Unprocessable Entity", format!("{e:#}")))?;
        *self = next;
        Ok(())
    }

    fn select_sarif(&mut self, index: usize) -> Result<()> {
        let entry = self
            .discovered_sarifs
            .get(index)
            .cloned()
            .context("SARIF index out of range")?;
        let excludes = self.compiled_excludes()?;
        let (sarif_doc, findings) =
            Self::load_sarif_findings(&self.project_root, &self.git_ref, &entry.path, &excludes)?;
        let feedback_events =
            Self::load_feedback_events(&self.project_root, &entry.path, &sarif_doc);
        self.sarif_doc = sarif_doc;
        self.findings = findings;
        self.feedback_events = feedback_events;
        self.active_sarif_path = entry.path;
        self.active_sarif_index = index;
        self.sarif_path_display = entry.display_path;
        self.has_active_review = true;
        self.active_scope = None;
        self.filter_related_locations_for_scope();
        self.state_generation = self.state_generation.saturating_add(1);
        self.refresh_feedback_summaries();
        self.refresh_active_work_items();
        Ok(())
    }

    fn refresh_active_work_items(&mut self) {
        let wi_cfg = crate::review_work_items::EffectiveWorkItemConfig::load(
            &self.project_root,
            self.trusted_work_items_rules.as_ref(),
        );
        let mut text = String::new();
        if let Some(ref scope) = self.active_scope {
            text.push_str(scope);
            text.push(' ');
            if let Some(ctx) = self.cached_scope_context.get(scope) {
                text.push_str(ctx);
                text.push(' ');
            }
        }
        text.push_str(&self.sarif_path_display);
        text.push(' ');
        for ptr in [
            "/runs/0/properties/aidaTelemetry/linked_specs",
            "/runs/0/properties/aidaTelemetry/linkedSpecs",
        ] {
            if let Some(linked) = self.sarif_doc.pointer(ptr).and_then(|v| v.as_array()) {
                for v in linked {
                    if let Some(s) = v.as_str() {
                        text.push_str(s);
                        text.push(' ');
                    }
                }
            }
        }
        if self.active_scope.is_none() {
            if let Ok(out) = std::process::Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .current_dir(&self.project_root)
                .output()
            {
                if out.status.success() {
                    let b = String::from_utf8_lossy(&out.stdout);
                    let trimmed = b.trim();
                    if trimmed != "HEAD" {
                        text.push_str(trimmed);
                    }
                }
            }
        }

        let keys = crate::review_work_items::extract_work_item_keys(&text, &wi_cfg.jira_projects);
        if keys.is_empty() {
            self.active_work_items.clear();
            return;
        }
        let aida_snapshot =
            crate::review_work_items::AidaStoreSnapshot::load_once(&self.project_root);
        let mut resolved = Vec::new();
        let mut seen = BTreeSet::new();
        for key in keys.into_iter().take(6) {
            if let Ok(Some(item)) = crate::review_work_items::resolve_work_item(
                &self.project_root,
                &key,
                &wi_cfg,
                &aida_snapshot,
                wi_cfg.enabled,
            ) {
                if seen.insert((
                    item.provider.to_ascii_lowercase(),
                    item.id.to_ascii_uppercase(),
                )) {
                    resolved.push(item);
                }
            }
        }
        self.active_work_items = resolved;
    }

    fn record_hub_scope_context(&mut self, hub: &crate::review_hub::HomeBaseSnapshot) {
        for pr in &hub.prs {
            self.cached_scope_context
                .insert(pr.scope.clone(), format!("{} {}", pr.title, pr.head_branch));
        }
        for br in &hub.local_branches {
            self.cached_scope_context
                .insert(br.scope.clone(), br.branch.clone());
        }
    }

    fn resolve_single_work_item(
        &self,
        key: &str,
    ) -> Result<(Option<crate::review_work_items::WorkItem>, Option<String>)> {
        resolve_single_work_item_unlocked(
            &self.project_root,
            self.trusted_work_items_rules.as_ref(),
            key,
        )
    }

    fn hub_snapshot(&self) -> Result<crate::review_hub::HomeBaseSnapshot> {
        build_home_base_snapshot(&self.project_root, &self.remote, &self.sync_ref)
    }

    /// The diff explorer's git: the confined review builder, so paths are
    /// literal and no inherited GIT_* variable or textconv driver applies.
    // trace:STORY-3559 | ai:claude
    fn explorer_git(&self, args: &[&str]) -> std::process::Command {
        let args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        git_command(&self.project_root, &args)
    }

    /// Whether [`Self::resolve_pr_diff_range`] finds both ends in the report.
    // trace:STORY-3559 | ai:claude
    fn records_reviewed_range(&self) -> bool {
        let run = &self.sarif_doc["runs"][0];
        let telemetry = &run["properties"]["aidaTelemetry"];
        let set = |v: &serde_json::Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
        (set(&run["versionControlProvenance"][0]["revisionId"]) || set(&telemetry["head_ref"]))
            && (set(&telemetry["merge_base"]) || set(&telemetry["base_ref"]))
    }

    /// Resolve a safe, verified `(base_sha, head_sha)` pair for the Whole-PR File Diff Explorer.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
    fn resolve_pr_diff_range(&self) -> Result<(String, String)> {
        let rev_parse_commit = |rev: &str| -> Option<String> {
            let trimmed = rev.trim();
            if trimmed.is_empty()
                || crate::git_arg_guard::reject_option_like("git ref", trimmed).is_err()
            {
                return None;
            }
            let cmd = self.explorer_git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{trimmed}^{{commit}}"),
            ]);
            let BoundedCommandOutput::Completed(out) =
                command_output_with_timeout_capped(cmd, UI_GIT_DIFF_TIMEOUT, 4096)
            else {
                return None;
            };
            if !out.status.success() {
                return None;
            }
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!sha.is_empty()).then_some(sha)
        };

        let merge_base = |base: &str, head: &str| -> Option<String> {
            let cmd = self.explorer_git(&["merge-base", base, head]);
            match command_output_with_timeout_capped(cmd, UI_GIT_DIFF_TIMEOUT, 4096) {
                BoundedCommandOutput::Completed(out) if out.status.success() => {
                    let found = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    (!found.is_empty()).then_some(found)
                }
                _ => None,
            }
        };
        let recorded_pr = self
            .sarif_doc
            .pointer("/runs/0/properties/aidaTelemetry/pr_number");
        let recorded = |pointer: &str| {
            let value = self.sarif_doc.pointer(pointer).and_then(|v| v.as_str());
            value.map(str::trim).filter(|v| !v.is_empty())
        };

        // 1. The commits the report records are the only comparison it has: a
        // branch name may have moved, and a missing commit has no substitute.
        // trace:STORY-3559 | ai:claude
        let reviewed_head = recorded("/runs/0/versionControlProvenance/0/revisionId")
            .or_else(|| recorded("/runs/0/properties/aidaTelemetry/head_ref"));
        let exact = |rev: &str| {
            let commit = crate::forge::is_full_commit_sha(rev).then(|| rev_parse_commit(rev));
            commit.flatten().with_context(|| {
                format!("the reviewed commit `{rev}` is not available here, so no files are shown")
            })
        };
        let head = match reviewed_head {
            Some(rev) => exact(rev)?,
            None => rev_parse_commit(&self.git_ref)
                .or_else(|| rev_parse_commit("HEAD"))
                .context("unable to resolve a valid HEAD commit for file diff")?,
        };
        if reviewed_head.is_some() {
            if let Some(base) = recorded("/runs/0/properties/aidaTelemetry/merge_base") {
                if base == EMPTY_TREE_OID {
                    return Ok((base.to_string(), head));
                }
                return Ok((exact(base)?, head));
            }
            if let Some(base) = recorded("/runs/0/properties/aidaTelemetry/base_ref") {
                let pr = recorded_pr.and_then(|n| n.as_u64());
                let again = pr.map_or("--from <base>".into(), |n| format!("--pr {n}"));
                anyhow::ensure!(
                    crate::forge::is_full_commit_sha(base),
                    "this older report does not record the exact base commit, so no files are shown; create a new one with `aida review prepare --run-review {again}`"
                );
                let base = merge_base(&exact(base)?, &head)
                    .context("the reviewed base and head share no commit, so no files are shown")?;
                return Ok((base, head));
            }
        }

        // 2. Compute merge-base against trusted default branch (or origin/main / main / master).
        let base_candidates = [
            crate::trusted_config::local_trusted_default_branch_sha(&self.project_root),
            Some("origin/main".to_string()),
            Some("main".to_string()),
            Some("master".to_string()),
        ];
        for cand in base_candidates.into_iter().flatten() {
            let Some(cand_sha) = rev_parse_commit(&cand) else {
                continue;
            };
            if let Some(mb) = merge_base(&cand_sha, &head).filter(|mb| *mb != head) {
                return Ok((mb, head));
            }
        }

        // 3. Standing on main or single-branch repo: compare against parent commit (or empty tree).
        if let Some(parent) = rev_parse_commit(&format!("{head}~1")) {
            return Ok((parent, head));
        }
        Ok((EMPTY_TREE_OID.to_string(), head))
    }

    /// Resolve the range once and collect every exclusion that applies to it:
    /// the launch rules, those committed at the range's base, and those at the
    /// merge base with the trusted default branch. The report names the base,
    /// so its rules only ever add to the others. Rules that cannot be read
    /// refuse the request; the message quotes nothing from them.
    // trace:STORY-3559 | ai:claude
    fn explorer_scope(&self) -> Result<ExplorerScope> {
        let (base, head) = self.resolve_pr_diff_range()?;
        let mut rule_commits = BTreeSet::from([base.clone()]);
        if let Some(trusted) =
            crate::trusted_config::local_trusted_default_branch_sha(&self.project_root)
        {
            let cmd = self.explorer_git(&["merge-base", "--all", &trusted, &head]);
            let BoundedCommandOutput::Completed(out) =
                command_output_with_timeout_capped(cmd, UI_GIT_DIFF_TIMEOUT, 4096)
            else {
                bail!(
                    "cannot find where this change left the default branch, so no files are shown"
                );
            };
            // Exit 1 means the histories share no commit.
            anyhow::ensure!(
                out.stdout.len() <= 4096 && matches!(out.status.code(), Some(0 | 1)),
                "cannot find where this change left the default branch, so no files are shown"
            );
            let found = String::from_utf8_lossy(&out.stdout);
            rule_commits.extend(found.lines().map(str::to_owned));
        }
        let mut exclude_patterns = self.exclude_patterns.clone();
        for commit in &rule_commits {
            let rules = crate::launch::review_tuning::committed_review_rules(
                &self.project_root,
                Some(commit),
            )
            .ok()
            .filter(|rules| compile_exclusions(&rules.exclude).is_ok());
            let Some(rules) = rules else {
                let short: String = commit.chars().take(12).collect();
                bail!("the review exclusions committed at {short} cannot be read, so no files are shown");
            };
            exclude_patterns.extend(rules.exclude);
        }
        Ok(ExplorerScope {
            base,
            head,
            exclude_patterns,
        })
    }

    /// List all non-excluded files changed in the reviewed range, annotated with finding counts.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
    fn build_pr_diff_summary(&self) -> Result<PrDiffSummary> {
        self.pr_diff_summary_in(&self.explorer_scope()?)
    }

    fn pr_diff_summary_in(&self, scope: &ExplorerScope) -> Result<PrDiffSummary> {
        let (base_ref, head_ref) = (scope.base.clone(), scope.head.clone());
        let excludes = compile_exclusions(&scope.exclude_patterns)?;
        let mut all_changed_paths = BTreeSet::new();

        // Names and object IDs only: without rename detection, `--raw` opens no
        // file, so excluded contents are never read. trace:STORY-3559 | ai:claude
        let mut status_map: BTreeMap<String, &str> = BTreeMap::new();
        let mut changed = Vec::new();
        let (mut hidden_moves, mut unnamed) = (BTreeSet::new(), 0usize);
        {
            let cmd = self.explorer_git(&[
                "diff",
                "--no-ext-diff",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-z",
                "--end-of-options",
                &base_ref,
                &head_ref,
                "--",
            ]);
            let BoundedCommandOutput::Completed(out) = command_output_with_timeout_capped(
                cmd,
                UI_GIT_DIFF_TIMEOUT,
                MAX_UI_DIFF_LIST_BYTES,
            ) else {
                bail!("git diff --raw timed out or failed to spawn");
            };
            // Git's message may name a hidden path, and a cut list would miss
            // some. trace:STORY-3559 | ai:claude
            if !out.status.success() || out.stdout.len() as u64 > MAX_UI_DIFF_LIST_BYTES {
                bail!("git could not list every changed file, so no files are shown");
            }
            let mut toks = out.stdout.split(|&b| b == 0).filter(|t| !t.is_empty());
            while let (Some(meta), Some(raw_path)) = (toks.next(), toks.next()) {
                let meta = String::from_utf8_lossy(meta).into_owned();
                let path = String::from_utf8_lossy(raw_path).into_owned();
                let fields: Vec<&str> = meta.split(' ').collect();
                let [_, _, old, new, code] = fields[..] else {
                    bail!("git listed a changed file in an unknown form, so no files are shown");
                };
                // The content that left or arrived, and the opposite step.
                let (label, object, other) = match code {
                    "A" => ("added", new, "deleted"),
                    "D" => ("deleted", old, "added"),
                    _ => ("modified", "", ""),
                };
                if !is_safe_repo_rel_path(&path)
                    || aida_core::review_engine::classify_raw_path_exclusion(raw_path, &excludes)
                        .is_some()
                {
                    hidden_moves.insert((other, object.to_owned()));
                } else if std::str::from_utf8(raw_path).is_err() {
                    // Its readable spelling could name another, excluded file.
                    unnamed += 1;
                } else {
                    status_map.insert(path.clone(), label);
                    changed.push((path.clone(), (label, object.to_owned())));
                }
                all_changed_paths.insert(path);
            }
        }
        // A file moved unchanged into or out of an excluded path stays hidden.
        let mut hidden_move_paths = BTreeSet::new();
        changed.retain(|(path, step)| {
            if hidden_moves.contains(step) {
                hidden_move_paths.insert(path.clone());
                false
            } else {
                true
            }
        });
        // A name that became a folder would select everything below it.
        let (folders, readable): (Vec<_>, Vec<_>) =
            changed.into_iter().map(|(path, _)| path).partition(|path| {
                let below = format!("{path}/");
                let next = all_changed_paths.range(below.clone()..).next();
                next.is_some_and(|p| p.starts_with(&below))
            });

        // Fetch additions/deletions/binary flags via `--numstat -z -M`, for the
        // readable files alone. No path would mean every file, so then the head
        // is compared with itself.
        let from = [&base_ref, &head_ref][usize::from(readable.is_empty())];
        let mut cmd = self.explorer_git(&[
            "diff",
            "--no-ext-diff",
            "--numstat",
            "-z",
            "-M",
            "--end-of-options",
            from,
            &head_ref,
            "--",
        ]);
        cmd.args(&readable);
        let BoundedCommandOutput::Completed(mut out) =
            command_output_with_timeout_capped(cmd, UI_GIT_DIFF_TIMEOUT, MAX_UI_DIFF_LIST_BYTES)
        else {
            bail!("git diff --numstat timed out or failed to spawn");
        };
        if !out.status.success() || out.stdout.len() as u64 > MAX_UI_DIFF_LIST_BYTES {
            bail!("git could not count every changed file, so no files are shown");
        }
        for path in &folders {
            (out.stdout).extend(format!("0\t0\t{path}\0").bytes());
        }

        let mut files = Vec::new();
        let mut total_additions = 0usize;
        let mut total_deletions = 0usize;
        let mut recs = out.stdout.split(|&b| b == 0).peekable();
        while let Some(rec) = recs.next() {
            if rec.is_empty() {
                continue;
            }
            let mut fields = rec.splitn(3, |&b| b == b'\t');
            let Some(add_b) = fields.next() else { continue };
            let Some(del_b) = fields.next() else { continue };
            let Some(path_b) = fields.next() else {
                continue;
            };

            let (old_path, path) = if path_b.is_empty() {
                // Rename entry under `-z`: empty path followed by `old\0new\0`.
                let Some(old_b) = recs.next() else { break };
                let Some(new_b) = recs.next() else { break };
                (
                    Some(String::from_utf8_lossy(old_b).into_owned()),
                    String::from_utf8_lossy(new_b).into_owned(),
                )
            } else {
                (None, String::from_utf8_lossy(path_b).into_owned())
            };

            let status = match &old_path {
                Some(_) => "renamed",
                None => status_map.get(&path).copied().unwrap_or("modified"),
            }
            .to_string();
            // Both sides of a rename must be reviewable.
            // trace:STORY-3559 | ai:claude
            if [Some(&path), old_path.as_ref()]
                .into_iter()
                .flatten()
                .any(|side| {
                    !is_safe_repo_rel_path(side)
                        || aida_core::review_engine::classify_raw_path_exclusion(
                            side.as_bytes(),
                            &excludes,
                        )
                        .is_some()
                })
            {
                continue;
            }

            let is_binary = add_b == b"-" || del_b == b"-";
            let additions = if is_binary {
                0
            } else {
                std::str::from_utf8(add_b)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0)
            };
            let deletions = if is_binary {
                0
            } else {
                std::str::from_utf8(del_b)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0)
            };
            total_additions = total_additions.saturating_add(additions);
            total_deletions = total_deletions.saturating_add(deletions);

            let mut confirmed_count = 0usize;
            let mut high_count = 0usize;
            let mut finding_ids = Vec::new();
            for f in &self.findings {
                if f.path == path {
                    finding_ids.push(f.id);
                    if f.mode == "confirmed" {
                        confirmed_count += 1;
                        if matches!(f.severity.as_str(), "critical" | "high") {
                            high_count += 1;
                        }
                    }
                }
            }

            files.push(PrDiffFileEntry {
                path,
                old_path,
                status,
                additions,
                deletions,
                is_binary,
                confirmed_count,
                high_count,
                finding_ids,
            });
        }

        files.sort_by(|a, b| a.path.cmp(&b.path));
        let total_files = files.len();
        let mut notes = Vec::new();
        if !self.records_reviewed_range() {
            notes.push("This report does not record what was reviewed: these are the current checkout's changes, which may differ.".to_string());
        }
        if unnamed > 0 {
            notes.push(format!("Files left out, name not valid UTF-8: {unnamed}."));
        }
        if total_files == 0 {
            notes.push("No non-excluded changed files in this comparison range.".into());
        }
        let note = (!notes.is_empty()).then(|| notes.join(" "));

        Ok(PrDiffSummary {
            base_ref,
            head_ref,
            total_files,
            total_additions,
            total_deletions,
            files,
            note,
            all_changed_paths,
            hidden_move_paths,
        })
    }

    /// Fetch the bounded, exclusion-enforced unified diff for a single changed file plus
    /// its projected anchored findings (`POST /api/pr-file-diff`).
    // trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
    fn build_pr_file_diff(
        &self,
        req_path: &str,
    ) -> std::result::Result<PrFileDiffResponse, (&'static str, String)> {
        let path = req_path;
        if !is_safe_repo_rel_path(path) {
            return Err((
                "403 Forbidden",
                format!("path `{path}` is not a valid repo-relative path"),
            ));
        }
        // The same commits serve the rules, the list and the diff.
        // trace:STORY-3559 | ai:claude
        let scope = self
            .explorer_scope()
            .map_err(|e| ("500 Internal Server Error", format!("{e:#}")))?;
        let excludes = compile_exclusions(&scope.exclude_patterns)
            .map_err(|e| ("500 Internal Server Error", format!("{e:#}")))?;
        if aida_core::review_engine::classify_raw_path_exclusion(path.as_bytes(), &excludes)
            .is_some()
        {
            return Err((
                "403 Forbidden",
                format!("path `{path}` is excluded by repository review policy"),
            ));
        }

        let summary = self
            .pr_diff_summary_in(&scope)
            .map_err(|e| ("500 Internal Server Error", format!("{e:#}")))?;
        // Only an exact member of the filtered list is ever diffed.
        // trace:STORY-3559 | ai:claude
        let Some(entry) = summary.files.iter().find(|f| f.path == path) else {
            return Err((
                "404 Not Found",
                format!("`{path}` is not a reviewable changed file in this comparison"),
            ));
        };
        let old_path = entry.old_path.clone();
        // Even a literal pathspec selects everything below it when a file was
        // replaced by a directory. trace:STORY-3559 | ai:claude
        for side in [Some(path), old_path.as_deref()].into_iter().flatten() {
            let below = format!("{side}/");
            if (summary.all_changed_paths.iter()).any(|p| p.starts_with(&below)) {
                return Err((
                    "422 Unprocessable Entity",
                    format!("`{path}` cannot be shown as a single-file diff"),
                ));
            }
        }
        let status = entry.status.clone();
        let (additions, deletions) = (entry.additions, entry.deletions);
        let mut is_binary = entry.is_binary;

        let mut file_findings: Vec<UiFinding> = self
            .findings
            .iter()
            .filter(|f| f.path == path)
            .cloned()
            .collect();
        file_findings.sort_by_key(|f| (f.start_line, f.id));
        self.sanitize_findings_related_locations(
            &mut file_findings,
            Some((&scope, &summary.hidden_move_paths)),
        );

        if is_binary {
            return Ok(PrFileDiffResponse {
                path: path.to_string(),
                old_path,
                base_ref: summary.base_ref,
                head_ref: summary.head_ref,
                status,
                additions,
                deletions,
                is_binary: true,
                truncated: false,
                rows: Vec::new(),
                findings: file_findings,
            });
        }

        let mut cmd = self.explorer_git(&[
            "diff",
            "--no-ext-diff",
            "--submodule=short",
            "--no-color",
            "-U3",
            "-M",
            "--end-of-options",
            &summary.base_ref,
            &summary.head_ref,
            "--",
        ]);
        if let Some(ref op) = old_path {
            cmd.arg(op);
        }
        cmd.arg(path);

        let BoundedCommandOutput::Completed(out) = command_output_with_timeout_capped(
            cmd,
            UI_GIT_DIFF_TIMEOUT,
            (MAX_UI_FILE_DIFF_BYTES + 1) as u64,
        ) else {
            return Err((
                "500 Internal Server Error",
                "git diff timed out or failed to spawn".to_string(),
            ));
        };
        // Git is killed at the size limit, so a cut diff also reports failure.
        // trace:STORY-3559 | ai:antigravity
        let truncated = out.stdout.len() > MAX_UI_FILE_DIFF_BYTES;
        if !truncated && !out.status.success() {
            return Err((
                "422 Unprocessable Entity",
                format!("git could not show the diff of `{path}`"),
            ));
        }

        let bounded_bytes = if truncated {
            let kept = &out.stdout[..MAX_UI_FILE_DIFF_BYTES];
            let end = kept.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            &kept[..end]
        } else {
            &out.stdout[..]
        };
        if bounded_bytes.contains(&0) {
            is_binary = true;
        }
        let raw_text = String::from_utf8_lossy(bounded_bytes);
        if raw_text
            .lines()
            .any(|l| l.starts_with("Binary files ") && l.ends_with(" differ"))
        {
            is_binary = true;
        }

        let rows = if is_binary {
            Vec::new()
        } else {
            parse_unified_diff_rows(&raw_text)
        };

        Ok(PrFileDiffResponse {
            path: path.to_string(),
            old_path,
            base_ref: summary.base_ref,
            head_ref: summary.head_ref,
            status,
            additions,
            deletions,
            is_binary,
            truncated,
            rows,
            findings: file_findings,
        })
    }

    fn hub_open_scope(&mut self, scope: &str) -> Result<()> {
        let scope_clean = sanitize_scope_segment(scope);
        let (run_path, sarif_text, fb_text) =
            load_scope_payload(&self.project_root, &self.sync_ref, &scope_clean)?;
        let excludes = self.compiled_excludes()?;
        let (sarif_doc, findings) = Self::load_sarif_from_text(
            &self.project_root,
            &self.git_ref,
            &sarif_text,
            &run_path,
            &excludes,
        )?;
        let mut events = extract_embedded_sarif_feedback(&sarif_doc);
        let mut seen: BTreeSet<String> = events.iter().map(|e| e.id.clone()).collect();
        for ev in parse_feedback_jsonl(&fb_text) {
            if seen.insert(ev.id.clone()) {
                events.push(ev);
            }
        }
        // Also fold any local sidecar events for this scope so unsynced local notes persist.
        let virtual_sarif = self
            .project_root
            .join(".aida")
            .join("reviews")
            .join(format!("synced-{scope_clean}.sarif"));
        let sidecar_abs = self.project_root.join(feedback_sidecar_rel_path(
            &self.project_root,
            &virtual_sarif,
        ));
        if let Ok(meta) = std::fs::symlink_metadata(&sidecar_abs) {
            if meta.file_type().is_file() && meta.len() <= MAX_SARIF_INPUT_BYTES {
                if let Ok(raw) = std::fs::read_to_string(&sidecar_abs) {
                    for ev in parse_feedback_jsonl(&raw) {
                        if seen.insert(ev.id.clone()) {
                            events.push(ev);
                        }
                    }
                }
            }
        }
        self.sarif_doc = sarif_doc;
        self.findings = findings;
        self.feedback_events = events;
        self.active_sarif_path = virtual_sarif;
        self.sarif_path_display = format!("{} · {scope_clean}", self.sync_ref);
        self.has_active_review = true;
        self.active_scope = Some(scope_clean);
        self.filter_related_locations_for_scope();
        self.state_generation = self.state_generation.saturating_add(1);
        self.refresh_feedback_summaries();
        self.refresh_active_work_items();
        Ok(())
    }

    fn hub_sync(
        &mut self,
        direction: &str,
        scope_override: Option<&str>,
    ) -> Result<crate::review_hub::SyncReport> {
        let dir = direction.trim().to_ascii_lowercase();
        let pull = matches!(dir.as_str(), "pull" | "both" | "");
        let push = matches!(dir.as_str(), "push" | "both" | "");
        let mut extra = BTreeMap::new();
        if push && self.has_active_review {
            let scope = scope_override
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| self.active_scope.clone())
                .unwrap_or_else(|| sanitize_scope_segment(&self.sarif_path_display));
            let sarif_json = self.export_sarif_json().ok();
            let fb_jsonl = self.export_feedback_jsonl();
            let fb_opt = (!fb_jsonl.trim().is_empty()).then_some(fb_jsonl.as_str());
            extra = build_publish_payload(
                &scope,
                &self.git_ref,
                sarif_json.as_deref(),
                fb_opt,
                &self.default_author,
            );
        }
        let report = sync_review_ref(
            &self.project_root,
            &self.remote,
            &self.sync_ref,
            pull,
            push,
            &extra,
            "aida review ui: sync team review metadata",
        )?;
        // If we pulled while viewing a synced scope, reload its merged team feedback immediately!
        if pull {
            if let Some(scope) = self.active_scope.clone() {
                let _ = self.hub_open_scope(&scope);
            }
        }
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn hub_review_pr(
        &mut self,
        scope: &str,
        pr_number: Option<u64>,
        base_branch: &str,
        head_branch: &str,
        head_sha: Option<&str>,
        propose_fixes: bool,
        adversarial: bool,
        push_after: bool,
    ) -> Result<String> {
        let (run_path, _sarif_text) = run_pr_review_in_worktree(
            &self.project_root,
            &self.remote,
            &self.sync_ref,
            scope,
            pr_number,
            base_branch,
            head_branch,
            head_sha,
            self.agent_flag.clone(),
            self.effort_flag.clone(),
            self.model_flag.clone(),
            propose_fixes,
            adversarial,
            push_after,
        )?;
        self.hub_open_scope(scope)?;
        Ok(run_path)
    }

    fn compiled_excludes(&self) -> Result<Vec<(&str, CompiledGlob)>> {
        compile_exclusions(&self.exclude_patterns)
    }

    fn read_working_file(&self, path: &str) -> Result<Option<String>> {
        let excludes = self.compiled_excludes()?;
        read_review_source(&self.project_root, None, path, &excludes)
    }

    fn read_pinned_file(&self, path: &str) -> Result<Option<String>> {
        let excludes = self.compiled_excludes()?;
        read_review_source(&self.project_root, Some(&self.git_ref), path, &excludes)
    }

    fn snapshot(&self) -> StateSnapshot {
        let mut files = BTreeMap::new();
        let unique_paths: BTreeSet<&str> = self.findings.iter().map(|f| f.path.as_str()).collect();
        for path in unique_paths {
            let content = self
                .read_working_file(path)
                .ok()
                .flatten()
                .or_else(|| self.read_pinned_file(path).ok().flatten());
            if let Some(text) = content {
                let (lines, _, _) = split_lines_preserving_meta(&text);
                files.insert(path.to_string(), lines);
            }
        }
        let feedback_rel = feedback_sidecar_rel_path(&self.project_root, &self.active_sarif_path);
        let mut findings = self.findings.clone();
        self.sanitize_findings_related_locations(&mut findings, None);
        StateSnapshot {
            repo_name: self.repo_name.clone(),
            project_root: self.project_root.display().to_string(),
            git_ref: self.git_ref.clone(),
            default_author: self.default_author.clone(),
            remote: self.remote.clone(),
            sync_ref: self.sync_ref.clone(),
            has_active_review: self.has_active_review,
            active_scope: self.active_scope.clone(),
            sarif_path: self.sarif_path_display.clone(),
            feedback_path: Some(feedback_rel.display().to_string()),
            active_sarif_index: self.active_sarif_index,
            discovered_sarifs: self.discovered_sarifs.clone(),
            out_sarif: self.out_sarif.as_ref().map(|p| p.display().to_string()),
            findings,
            files,
            active_work_items: self.active_work_items.clone(),
            projects: self.registered_projects.clone(),
            active_project_index: self.active_project_index,
            state_generation: self.state_generation,
        }
    }

    fn to_raw_finding(f: &UiFinding) -> RawReviewFinding {
        RawReviewFinding {
            path: f.path.clone(),
            severity: f.severity.clone(),
            category: f.category.clone(),
            message: f.message.clone(),
            existing_code: f.existing_code.clone(),
            suggestion_code: f.suggestion_code.clone(),
            start_line: Some(f.start_line),
            end_line: Some(f.end_line),
            resolved_span: Some(AnchoredSpan {
                start_line: f.start_line,
                end_line: f.end_line,
                match_kind: f.anchor_status.clone(),
            }),
            anchor_status: Some(f.anchor_status.clone()),
        }
    }

    fn to_workbench_entries(&self) -> Vec<SarifWorkbenchEntry> {
        self.findings
            .iter()
            .map(|f| SarifWorkbenchEntry {
                sarif_result_index: f.sarif_result_index,
                rule_id: f.rule_id.clone(),
                finding: Self::to_raw_finding(f),
                suppressed_reason: if f.mode == "refuted"
                    || f.status == "dismissed"
                    || f.status == "acknowledged"
                {
                    Some(
                        f.dismiss_reason
                            .clone()
                            .unwrap_or_else(|| "Dismissed in AIDA Review Workbench".to_string()),
                    )
                } else {
                    None
                },
                refuted_by_challenger: f.refuted_by_challenger,
            })
            .collect()
    }

    fn export_sarif_json(&self) -> Result<String> {
        let entries = self.to_workbench_entries();
        let mut doc = apply_triage_to_sarif(&self.sarif_doc, &entries);
        if let Some(results) = doc
            .get_mut("runs")
            .and_then(|r| r.get_mut(0))
            .and_then(|r0| r0.get_mut("results"))
            .and_then(|res| res.as_array_mut())
        {
            for f in &self.findings {
                let Some(item) = results.get_mut(f.sarif_result_index) else {
                    continue;
                };
                if let Some(obj) = item.as_object_mut() {
                    let fps = obj
                        .entry("partialFingerprints")
                        .or_insert_with(|| serde_json::json!({}));
                    if let Some(fp_map) = fps.as_object_mut() {
                        fp_map.insert(
                            "aidaFindingV1".to_string(),
                            serde_json::json!(f.fingerprint),
                        );
                    }
                    let finding_events: Vec<&FeedbackEvent> = self
                        .feedback_events
                        .iter()
                        .filter(|e| e.fingerprint == f.fingerprint)
                        .collect();
                    if !finding_events.is_empty()
                        || f.explanation.is_some()
                        || !f.qa_history.is_empty()
                    {
                        let props = obj
                            .entry("properties")
                            .or_insert_with(|| serde_json::json!({}));
                        if let Some(pm) = props.as_object_mut() {
                            if !finding_events.is_empty() {
                                pm.insert(
                                    "aidaFeedback".to_string(),
                                    serde_json::to_value(&finding_events)?,
                                );
                            }
                            if let Some(ref exp) = f.explanation {
                                pm.insert(
                                    "aidaExplanation".to_string(),
                                    serde_json::to_value(exp)?,
                                );
                            }
                            if !f.qa_history.is_empty() {
                                pm.insert(
                                    "aidaQaHistory".to_string(),
                                    serde_json::to_value(&f.qa_history)?,
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(serde_json::to_string_pretty(&doc)?)
    }

    fn export_feedback_jsonl(&self) -> String {
        format_feedback_jsonl(&self.feedback_events)
    }

    fn record_feedback(
        &mut self,
        id: usize,
        kind: String,
        author: Option<String>,
        tag: Option<String>,
        body: Option<String>,
    ) -> Result<()> {
        let kind_norm = kind.trim().to_ascii_lowercase();
        if !matches!(
            kind_norm.as_str(),
            "thumbs_up" | "thumbs_down" | "approve" | "comment"
        ) {
            bail!("unsupported feedback kind `{kind_norm}`");
        }
        let f = self
            .findings
            .iter()
            .find(|x| x.id == id)
            .cloned()
            .context("finding not found")?;

        let author_clean = author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.default_author.as_str())
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect::<String>();
        anyhow::ensure!(!author_clean.is_empty(), "reviewer name cannot be empty");

        let tag_clean = tag
            .as_deref()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| {
                matches!(
                    t.as_str(),
                    "false_positive" | "wrong_fix" | "low_value" | "duplicate"
                )
            });

        let body_clean = body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if kind_norm == "comment" {
            let text = body_clean
                .as_deref()
                .context("comment body cannot be empty")?;
            anyhow::ensure!(text.len() <= 2000, "comment exceeds 2000 character limit");
        } else if let Some(ref text) = body_clean {
            anyhow::ensure!(text.len() <= 2000, "note exceeds 2000 character limit");
        }

        let now = chrono::Utc::now().to_rfc3339();
        let next_id = |seq: usize| format!("fb-{seq}");

        if kind_norm == "comment" {
            let ev = FeedbackEvent {
                id: next_id(self.feedback_events.len() + 1),
                fingerprint: f.fingerprint.clone(),
                author: author_clean,
                timestamp: now,
                kind: kind_norm,
                tag: tag_clean,
                body: body_clean,
                explanation: None,
                qa_question: None,
                retracted: false,
            };
            self.feedback_events.push(ev);
        } else {
            let summary = summarize_feedback_for_fingerprint(&self.feedback_events, &f.fingerprint);
            let already_active = match kind_norm.as_str() {
                "thumbs_up" => summary.thumbs_up_by.iter().any(|a| a == &author_clean),
                "thumbs_down" => summary.thumbs_down_by.iter().any(|a| a == &author_clean),
                "approve" => summary.approved_by.iter().any(|a| a == &author_clean),
                _ => false,
            };
            // Keep thumbs_up and thumbs_down mutually exclusive per author.
            if !already_active {
                let opposite = match kind_norm.as_str() {
                    "thumbs_up" if summary.thumbs_down_by.iter().any(|a| a == &author_clean) => {
                        Some("thumbs_down")
                    }
                    "thumbs_down" if summary.thumbs_up_by.iter().any(|a| a == &author_clean) => {
                        Some("thumbs_up")
                    }
                    _ => None,
                };
                if let Some(opp) = opposite {
                    self.feedback_events.push(FeedbackEvent {
                        id: next_id(self.feedback_events.len() + 1),
                        fingerprint: f.fingerprint.clone(),
                        author: author_clean.clone(),
                        timestamp: now.clone(),
                        kind: opp.to_string(),
                        tag: None,
                        body: None,
                        explanation: None,
                        qa_question: None,
                        retracted: true,
                    });
                }
            }
            self.feedback_events.push(FeedbackEvent {
                id: next_id(self.feedback_events.len() + 1),
                fingerprint: f.fingerprint.clone(),
                author: author_clean,
                timestamp: now,
                kind: kind_norm,
                tag: if already_active { None } else { tag_clean },
                body: if already_active { None } else { body_clean },
                explanation: None,
                qa_question: None,
                retracted: already_active,
            });
        }

        self.refresh_feedback_summaries();
        self.persist_feedback_sidecar()?;
        Ok(())
    }

    fn export_patch_text(&self) -> String {
        let active: Vec<RawReviewFinding> = self
            .findings
            .iter()
            .filter(|f| f.mode == "confirmed" && f.status == "pending")
            .map(Self::to_raw_finding)
            .collect();
        render_unified_patch_for_fixes(&active, |path| {
            self.read_working_file(path)
                .ok()
                .flatten()
                .or_else(|| self.read_pinned_file(path).ok().flatten())
        })
    }

    fn auto_save_sarif_if_configured(&self) -> Result<()> {
        if let Some(ref out_path) = self.out_sarif {
            let text = self.export_sarif_json()?;
            write_output(&self.project_root, out_path, &text)?;
        }
        Ok(())
    }

    fn reanchor_file_findings(&mut self, path: &str, content: &str) -> Vec<ReanchoredShift> {
        let mut shifted = Vec::new();
        for f in &mut self.findings {
            if f.path != path || f.status == "applied" || f.status == "acknowledged" {
                continue;
            }
            let Some(ref snippet) = f.existing_code else {
                continue;
            };
            if let Some(span) = anchor_snippet_lines(content, snippet, Some(f.start_line)) {
                let delta = span.start_line as isize - f.start_line as isize;
                if delta != 0 {
                    f.start_line = span.start_line;
                    f.end_line = span.end_line;
                    f.anchor_status = "reanchored".to_string();
                    shifted.push(ReanchoredShift {
                        id: f.id,
                        delta,
                        start_line: span.start_line,
                    });
                } else if f.anchor_status == "stale" {
                    f.anchor_status = span.match_kind;
                }
            } else {
                f.anchor_status = "stale".to_string();
            }
        }
        shifted
    }

    fn edit_fix(&mut self, id: usize, replacement_code: String) -> Result<()> {
        let idx = self
            .findings
            .iter()
            .position(|f| f.id == id)
            .context("finding not found")?;
        let path = self.findings[idx].path.clone();
        let existing = self.findings[idx].existing_code.clone().unwrap_or_default();
        let normalized_rep = replacement_code.replace("\r\n", "\n");
        anyhow::ensure!(
            !normalized_rep.trim().is_empty(),
            "replacement code cannot be empty"
        );
        anyhow::ensure!(
            normalized_rep != existing.replace("\r\n", "\n"),
            "replacement code is identical to existing code"
        );
        // Ensure target file is readable and not excluded.
        anyhow::ensure!(
            self.read_working_file(&path)?.is_some(),
            "target file `{path}` is excluded or unavailable"
        );
        self.findings[idx].suggestion_code = Some(normalized_rep);
        self.auto_save_sarif_if_configured()?;
        Ok(())
    }

    fn apply_fix(
        &mut self,
        id: usize,
        override_replacement: Option<String>,
    ) -> Result<Vec<ReanchoredShift>> {
        let idx = self
            .findings
            .iter()
            .position(|f| f.id == id)
            .context("finding not found")?;
        anyhow::ensure!(
            self.findings[idx].mode == "confirmed",
            "cannot apply a refuted finding before promoting it"
        );
        anyhow::ensure!(
            self.findings[idx].status != "applied",
            "finding #{id} is already applied"
        );
        let replacement = override_replacement
            .or_else(|| self.findings[idx].suggestion_code.clone())
            .context("finding has no proposed fix yet")?
            .replace("\r\n", "\n");
        anyhow::ensure!(
            !replacement.trim().is_empty(),
            "replacement code cannot be empty"
        );

        let path = self.findings[idx].path.clone();
        let content = self
            .read_working_file(&path)?
            .with_context(|| format!("target file `{path}` is excluded or unavailable"))?;
        let (mut lines, uses_crlf, trailing_nl) = split_lines_preserving_meta(&content);
        let existing = self.findings[idx]
            .existing_code
            .clone()
            .context("finding has no anchored existing_code snippet")?;
        let span = anchor_snippet_lines(&content, &existing, Some(self.findings[idx].start_line))
            .with_context(|| {
            format!("cannot apply: snippet for finding #{id} no longer matches `{path}`")
        })?;

        let old_lines: Vec<String> = lines[span.start_line - 1..span.end_line].to_vec();
        let new_lines: Vec<String> = replacement.split('\n').map(str::to_string).collect();
        anyhow::ensure!(
            old_lines != new_lines,
            "replacement code is identical to the current file lines"
        );

        lines.splice(span.start_line - 1..span.end_line, new_lines.clone());
        let updated_text = join_lines_preserving_meta(&lines, uses_crlf, trailing_nl);
        write_output(&self.project_root, Path::new(&path), &updated_text)
            .with_context(|| format!("write patched file `{path}`"))?;

        {
            let f = &mut self.findings[idx];
            f.suggestion_code = Some(replacement);
            f.start_line = span.start_line;
            f.end_line = span.start_line + new_lines.len().saturating_sub(1);
            f.status = "applied".to_string();
            f.dismiss_reason = None;
            f.applied_snapshot = Some(AppliedSnapshot {
                start_line: span.start_line,
                old_lines,
                new_line_count: new_lines.len(),
            });
        }

        let shifted = self.reanchor_file_findings(&path, &updated_text);
        self.auto_save_sarif_if_configured()?;
        Ok(shifted)
    }

    fn undo_fix(&mut self, id: usize) -> Result<Vec<ReanchoredShift>> {
        let idx = self
            .findings
            .iter()
            .position(|f| f.id == id)
            .context("finding not found")?;
        let status = self.findings[idx].status.clone();
        anyhow::ensure!(
            status == "applied" || status == "acknowledged",
            "finding #{id} is not currently applied or acknowledged in code"
        );
        let snapshot = self.findings[idx]
            .applied_snapshot
            .clone()
            .context("missing undo snapshot")?;
        let target_code = if status == "acknowledged" {
            self.findings[idx]
                .ack_comment_line
                .clone()
                .context("missing acknowledged comment line")?
        } else {
            self.findings[idx]
                .suggestion_code
                .clone()
                .context("missing applied suggestion_code")?
        };
        let path = self.findings[idx].path.clone();

        let content = self
            .read_working_file(&path)?
            .with_context(|| format!("target file `{path}` is excluded or unavailable"))?;
        let (mut lines, uses_crlf, trailing_nl) = split_lines_preserving_meta(&content);
        let span = anchor_snippet_lines(&content, &target_code, Some(snapshot.start_line))
            .with_context(|| {
                format!("cannot undo: applied change for #{id} was modified in `{path}`")
            })?;

        lines.splice(
            span.start_line - 1..span.end_line,
            snapshot.old_lines.clone(),
        );
        let restored_text = join_lines_preserving_meta(&lines, uses_crlf, trailing_nl);
        write_output(&self.project_root, Path::new(&path), &restored_text)
            .with_context(|| format!("restore `{path}`"))?;

        {
            let f = &mut self.findings[idx];
            if status == "acknowledged" {
                f.ack_comment_line = None;
                f.dismiss_reason = None;
            } else {
                f.start_line = span.start_line;
                f.end_line = span.start_line + snapshot.old_lines.len().saturating_sub(1);
            }
            f.status = "pending".to_string();
            f.applied_snapshot = None;
        }

        let shifted = self.reanchor_file_findings(&path, &restored_text);
        self.auto_save_sarif_if_configured()?;
        Ok(shifted)
    }

    fn acknowledge_in_code(&mut self, id: usize, reason: String) -> Result<Vec<ReanchoredShift>> {
        let clean_reason = reason.trim();
        anyhow::ensure!(!clean_reason.is_empty(), "waiver rationale cannot be empty");
        anyhow::ensure!(
            clean_reason.len() <= 400,
            "waiver rationale exceeds 400 character limit"
        );
        let idx = self
            .findings
            .iter()
            .position(|f| f.id == id)
            .context("finding not found")?;
        anyhow::ensure!(
            self.findings[idx].mode == "confirmed",
            "promote refuted finding before acknowledging in code"
        );
        anyhow::ensure!(
            self.findings[idx].status == "pending" || self.findings[idx].status == "dismissed",
            "undo applied change on finding #{id} before acknowledging in code"
        );
        let path = self.findings[idx].path.clone();
        let category = self.findings[idx].category.clone();
        let existing = self.findings[idx]
            .existing_code
            .clone()
            .context("finding has no anchored existing_code snippet")?;

        let content = self
            .read_working_file(&path)?
            .with_context(|| format!("target file `{path}` is excluded or unavailable"))?;
        let (mut lines, uses_crlf, trailing_nl) = split_lines_preserving_meta(&content);
        let span = anchor_snippet_lines(&content, &existing, Some(self.findings[idx].start_line))
            .with_context(|| {
            format!("cannot insert waiver: snippet for finding #{id} no longer matches `{path}`")
        })?;

        let target_line = lines
            .get(span.start_line - 1)
            .map(String::as_str)
            .unwrap_or("");
        let indent: String = target_line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let comment_line = format_in_code_waiver_comment(&path, &category, clean_reason, &indent)
            .map_err(anyhow::Error::msg)?;

        lines.insert(span.start_line - 1, comment_line.clone());
        let updated_text = join_lines_preserving_meta(&lines, uses_crlf, trailing_nl);
        write_output(&self.project_root, Path::new(&path), &updated_text)
            .with_context(|| format!("write waiver comment into `{path}`"))?;

        {
            let f = &mut self.findings[idx];
            f.start_line = span.start_line + 1;
            f.end_line = span.end_line + 1;
            f.status = "acknowledged".to_string();
            f.dismiss_reason = Some(comment_line.trim().to_string());
            f.ack_comment_line = Some(comment_line);
            f.applied_snapshot = Some(AppliedSnapshot {
                start_line: span.start_line,
                old_lines: Vec::new(),
                new_line_count: 1,
            });
        }

        let shifted = self.reanchor_file_findings(&path, &updated_text);
        self.auto_save_sarif_if_configured()?;
        Ok(shifted)
    }

    fn dismiss(&mut self, id: usize, reason: String) -> Result<()> {
        let f = self
            .findings
            .iter_mut()
            .find(|f| f.id == id)
            .context("finding not found")?;
        anyhow::ensure!(
            f.status != "applied",
            "undo applied fix before dismissing finding #{id}"
        );
        let clean = reason.trim();
        f.status = "dismissed".to_string();
        f.dismiss_reason = Some(if clean.is_empty() {
            "Dismissed in AIDA Review Workbench".to_string()
        } else {
            clean.to_string()
        });
        self.auto_save_sarif_if_configured()?;
        Ok(())
    }

    fn reopen(&mut self, id: usize) -> Result<()> {
        let f = self
            .findings
            .iter_mut()
            .find(|f| f.id == id)
            .context("finding not found")?;
        f.mode = "confirmed".to_string();
        f.status = "pending".to_string();
        f.dismiss_reason = None;
        self.auto_save_sarif_if_configured()?;
        Ok(())
    }

    fn propose_fix(&mut self, id: usize) -> Result<(usize, Option<String>)> {
        let idx = self
            .findings
            .iter()
            .position(|f| f.id == id)
            .context("finding not found")?;
        let path = self.findings[idx].path.clone();
        // Verify file is not excluded BEFORE launching any runner.
        let pinned_text = self.read_pinned_file(&path)?;
        anyhow::ensure!(
            pinned_text.is_some(),
            "target file `{path}` is excluded or unavailable at `{}`",
            self.git_ref
        );

        let parent_env = Environment::capture().to_pairs();
        let agent = match self.agent_flag.as_deref() {
            Some(name) => Some(review_vendor_ext(name)?),
            None => run_review_agent(None, &self.trusted, &parent_env)?,
        };
        let mut call = RunnerCall {
            agent,
            checkout: &self.project_root,
            parent_env: &parent_env,
            pass: "propose-fixes",
            deadline: RUN_DEADLINE,
            stdout_cap: STDOUT_CAP,
            stderr_cap: STDERR_CAP,
            tuning: Default::default(),
        };
        ensure_agent_installed(&call)?;
        let flags = (self.effort_flag.as_deref(), self.model_flag.as_deref());
        call.tuning = resolve_for_run(call.vendor(), &parent_env, flags, &self.trusted)?;
        call.sandbox_check(SIGN_IN_DEADLINE)?;
        call.sign_in_check(SIGN_IN_DEADLINE)?;

        let mut single = vec![Self::to_raw_finding(&self.findings[idx])];
        let mut only = BTreeSet::new();
        only.insert(1usize);
        let excludes = self.compiled_excludes()?;
        let summary = review_propose_fixes::run_propose_fixes_pass(
            &call,
            &mut single,
            "low",
            Some(&only),
            |p| {
                read_review_source(&self.project_root, Some(&self.git_ref), p, &excludes)
                    .ok()
                    .flatten()
            },
        )?;
        if let Some(cause) = summary.unavailable {
            bail!("propose-fixes runner unavailable: {cause}");
        }
        if summary.applied > 0 {
            let updated = &single[0];
            let live = self.read_working_file(&path).ok().flatten();
            {
                let f = &mut self.findings[idx];
                f.suggestion_code = updated.suggestion_code.clone();
                if let Some(ref existing) = updated.existing_code {
                    f.existing_code = Some(existing.clone());
                }
                // Re-anchor against current working tree in case earlier fixes shifted lines.
                if let Some(ref live) = live {
                    if let Some(ref ex) = f.existing_code {
                        if let Some(span) = anchor_snippet_lines(live, ex, Some(f.start_line)) {
                            f.start_line = span.start_line;
                            f.end_line = span.end_line;
                            f.anchor_status = span.match_kind;
                        }
                    }
                }
            }
            self.auto_save_sarif_if_configured()?;
            Ok((summary.applied, None))
        } else {
            let note = summary
                .rejected
                .first()
                .map(|r| r.reason.clone())
                .or_else(|| Some("runner did not propose a safe replacement".to_string()));
            Ok((0, note))
        }
    }

    fn save_sarif(&mut self, override_path: Option<&str>) -> Result<String> {
        let target = match override_path {
            Some(p) if !p.trim().is_empty() => PathBuf::from(p.trim()),
            _ => self
                .out_sarif
                .clone()
                .context("no --out SARIF path configured")?,
        };
        let text = self.export_sarif_json()?;
        write_output(&self.project_root, &target, &text)?;
        Ok(target.display().to_string())
    }

    fn export_waivers_markdown(&self) -> Result<String> {
        let excludes = self.compiled_excludes()?;
        collect_working_tree_waivers_markdown(&self.project_root, &self.git_ref, &excludes)
    }

    fn severity_rank_for_comment(severity: &str) -> u8 {
        match severity.trim().to_ascii_lowercase().as_str() {
            "critical" => 0,
            "high" => 1,
            "medium" => 2,
            "low" => 3,
            _ => 4,
        }
    }

    /// Build a sanitized, code-fenced PR review summary preview using the exact
    /// audited helpers (`code_span`, `fenced`, `fenced_suggestion`, `cut_balanced`)
    /// from `review_prepare`. The Workbench only shows and copies this text; it
    /// never posts it.
    // trace:STORY-3557 | ai:antigravity
    fn build_pr_comment_preview(&self, req: &PrCommentPreviewRequest) -> PrCommentPreviewResponse {
        let selected_set: Option<BTreeSet<usize>> = req
            .finding_ids
            .as_ref()
            .map(|ids| ids.iter().copied().collect());

        let mut confirmed: Vec<&UiFinding> = self
            .findings
            .iter()
            .filter(|f| f.mode == "confirmed")
            .collect();
        confirmed.sort_by_key(|f| (Self::severity_rank_for_comment(&f.severity), f.id));

        let refuted_count = self.findings.iter().filter(|f| f.mode == "refuted").count();
        let applied_count = confirmed.iter().filter(|f| f.status == "applied").count();
        let waived_count = confirmed
            .iter()
            .filter(|f| f.status == "acknowledged")
            .count();
        let dismissed_count = confirmed.iter().filter(|f| f.status == "dismissed").count();
        let pending_count = confirmed.iter().filter(|f| f.status == "pending").count();

        let mut finding_options = Vec::with_capacity(confirmed.len());
        let mut chosen: Vec<&UiFinding> = Vec::new();
        for f in &confirmed {
            let included = match &selected_set {
                Some(set) => set.contains(&f.id),
                None => req.include_dismissed || f.status != "dismissed",
            };
            finding_options.push(PrCommentFindingOption {
                id: f.id,
                severity: f.severity.clone(),
                status: f.status.clone(),
                path: f.path.clone(),
                start_line: f.start_line,
                included,
            });
            if included {
                chosen.push(*f);
            }
        }

        let mut header = String::new();
        header.push_str(&format!(
            "## AIDA Code Review Summary — {}\n\n",
            code_span(&self.repo_name)
        ));
        header.push_str(&format!("- **Target ref:** {}\n", code_span(&self.git_ref)));
        header.push_str(&format!(
            "- **Triage:** {} confirmed ({} applied, {} waived in code, {} pending, {} dismissed) · {} refuted\n",
            confirmed.len(),
            applied_count,
            waived_count,
            pending_count,
            dismissed_count,
            refuted_count
        ));
        let spec_list: Vec<String> = self
            .sarif_doc
            .pointer("/runs/0/properties/aidaTelemetry/linked_specs")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(code_span)
            .collect();
        if !spec_list.is_empty() {
            header.push_str(&format!("- **Linked specs:** {}\n", spec_list.join(", ")));
        }
        header.push('\n');

        let mut pieces: Vec<(String, usize)> = vec![(header, 0)];
        if chosen.is_empty() {
            pieces.push((
                "_No confirmed findings selected for publication._\n".to_string(),
                0,
            ));
        } else {
            pieces.push(("### Findings\n\n".to_string(), 0));
            for f in &chosen {
                let status_label = match f.status.as_str() {
                    "applied" => "applied",
                    "acknowledged" => "waived-in-code",
                    "dismissed" => "dismissed",
                    _ if f
                        .suggestion_code
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()) =>
                    {
                        "fix-ready"
                    }
                    _ => "pending",
                };
                let span = if f.end_line > f.start_line {
                    format!("lines {}-{}", f.start_line, f.end_line)
                } else if f.start_line > 0 {
                    format!("line {}", f.start_line)
                } else {
                    "unanchored".to_string()
                };
                let body_raw = strip_appended_suggested_fix(
                    &f.message,
                    f.suggestion_code
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                );
                let mut item = format!(
                    "- {} {} ({}) in {} ({span})\n{}",
                    code_span(&f.severity.to_ascii_uppercase()),
                    code_span(&f.category),
                    code_span(status_label),
                    code_span(&f.path),
                    fenced(body_raw.trim()),
                );
                // A waived finding's reason is the waiver itself.
                // trace:STORY-3557 | ai:antigravity
                let waived = f.status == "acknowledged" || f.ack_comment_line.is_some();
                if let Some(reason) = f
                    .dismiss_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && (req.include_waivers || !waived))
                {
                    item.push_str("  Disposition:\n");
                    item.push_str(&fenced(reason));
                }
                if let Some(suggest) = f
                    .suggestion_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    item.push_str("  Proposed fix:\n");
                    item.push_str(&fenced_suggestion(suggest));
                }
                pieces.push((item, 1));
            }
        }

        // Only chosen findings: a deselected one leaves the comment entirely.
        // trace:STORY-3557 | ai:claude
        let waived_items: Vec<&UiFinding> = if req.include_waivers {
            chosen
                .iter()
                .copied()
                .filter(|f| f.status == "acknowledged" || f.ack_comment_line.is_some())
                .collect()
        } else {
            Vec::new()
        };
        if !waived_items.is_empty() {
            let mut wblock = String::from("\n### In-Code Waivers\n\n");
            for w in &waived_items {
                wblock.push_str(&format!(
                    "- {} in {} (line {})\n",
                    code_span(&w.rule_id),
                    code_span(&w.path),
                    w.start_line
                ));
                if let Some(ack) = w
                    .ack_comment_line
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    wblock.push_str(&fenced(ack));
                } else if let Some(reason) = w
                    .dismiss_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    wblock.push_str(&fenced(reason));
                }
            }
            pieces.push((wblock, 0));
        }

        let total_len: usize = pieces.iter().map(|(s, _)| s.len()).sum();
        let (markdown, truncated) = if total_len <= COMMENT_CAP {
            (
                pieces.into_iter().map(|(s, _)| s).collect::<String>(),
                false,
            )
        } else {
            let total_findings: usize = pieces.iter().map(|(_, c)| *c).sum();
            // The comment is public: name the file, never its local folder.
            // trace:STORY-3557 | ai:claude
            let shown = self.sarif_path_display.as_str();
            let report = match Path::new(shown).file_name() {
                Some(name) if !shown.starts_with(&self.sync_ref) => name.to_string_lossy(),
                _ => shown.into(),
            };
            let note = |kept: usize| {
                format!(
                    "\n---\n\ntruncated: {} findings omitted (60 KB comment cap); full report in {}\n",
                    total_findings.saturating_sub(kept),
                    code_span(&report)
                )
            };
            let room = COMMENT_CAP.saturating_sub(note(0).len() + 20);
            let (mut out, mut kept) = (String::new(), 0usize);
            for (text, count) in &pieces {
                if out.len() + text.len() <= room {
                    out.push_str(text);
                    kept += *count;
                    continue;
                }
                out.push_str(&cut_balanced(text, room.saturating_sub(out.len())));
                break;
            }
            (out + &note(kept), true)
        };

        PrCommentPreviewResponse {
            markdown_bytes: markdown.len(),
            max_bytes: COMMENT_CAP,
            truncated,
            finding_count: chosen.len(),
            waiver_count: waived_items.len(),
            finding_options,
            markdown,
        }
    }

    fn export_markdown_report(&self) -> String {
        let confirmed: Vec<&UiFinding> = self
            .findings
            .iter()
            .filter(|f| f.mode == "confirmed")
            .collect();
        let refuted: Vec<&UiFinding> = self
            .findings
            .iter()
            .filter(|f| f.mode == "refuted")
            .collect();
        let applied = confirmed.iter().filter(|f| f.status == "applied").count();
        let waived = confirmed
            .iter()
            .filter(|f| f.status == "acknowledged")
            .count();
        let dismissed = confirmed.iter().filter(|f| f.status == "dismissed").count();
        let pending = confirmed.iter().filter(|f| f.status == "pending").count();

        let mut out = String::new();
        out.push_str(&format!(
            "# AIDA Code Review Report — `{}`\n\n",
            self.repo_name
        ));
        out.push_str(&format!("- **Target ref:** `{}`\n", self.git_ref));
        out.push_str(&format!(
            "- **Source SARIF:** `{}`\n",
            self.sarif_path_display
        ));
        out.push_str(&format!(
            "- **Summary:** {} confirmed ({} applied, {} waived in code, {} dismissed, {} pending) · {} refuted\n\n",
            confirmed.len(),
            applied,
            waived,
            dismissed,
            pending,
            refuted.len()
        ));

        if confirmed.is_empty() {
            out.push_str("_No confirmed findings._\n");
        } else {
            out.push_str("## Confirmed Findings\n\n");
            for f in &confirmed {
                let status_label = match f.status.as_str() {
                    "applied" => "Applied",
                    "acknowledged" => "Waived in Code",
                    "dismissed" => "Dismissed",
                    _ if f.suggestion_code.is_some() => "Fix Ready",
                    _ => "Pending",
                };
                let span = if f.end_line > f.start_line {
                    format!("L{}-L{}", f.start_line, f.end_line)
                } else {
                    format!("L{}", f.start_line)
                };
                out.push_str(&format!(
                    "### #{} [{}] `{}` (`{}` · {} · {})\n\n",
                    f.id,
                    f.severity.to_ascii_uppercase(),
                    f.path,
                    span,
                    f.category,
                    status_label
                ));
                let body = strip_appended_suggested_fix(
                    &f.message,
                    f.suggestion_code
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                );
                out.push_str(body.trim());
                out.push_str("\n\n");
                if let Some(reason) = f.dismiss_reason.as_deref().filter(|s| !s.trim().is_empty()) {
                    out.push_str(&format!("> **Disposition:** {}\n\n", reason.trim()));
                }
                if let Some(suggest) = f
                    .suggestion_code
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    let ext = f.path.rsplit('.').next().unwrap_or("");
                    out.push_str(&format!(
                        "**Suggested Fix:**\n```{ext}\n{}\n```\n\n",
                        suggest.trim_end()
                    ));
                }
                if let Some(exp) = &f.explanation {
                    out.push_str("**Decision Brief:**\n");
                    if !exp.code_walkthrough.is_empty() {
                        out.push_str(&format!("- **Walkthrough:** {}\n", exp.code_walkthrough));
                    }
                    if !exp.failure_scenario.is_empty() {
                        out.push_str(&format!(
                            "- **Failure scenario:** {}\n",
                            exp.failure_scenario
                        ));
                    }
                    if !exp.why_fix_works.is_empty() {
                        out.push_str(&format!("- **Why fix works:** {}\n", exp.why_fix_works));
                    }
                    out.push('\n');
                }
                if !f.qa_history.is_empty() {
                    out.push_str("**Follow-Up Q&A:**\n");
                    for turn in &f.qa_history {
                        out.push_str(&format!(
                            "- **Q:** {}\n  **A:** {}\n",
                            turn.question, turn.answer
                        ));
                    }
                    out.push('\n');
                }
                let fb = &f.feedback;
                if !fb.thumbs_up_by.is_empty()
                    || !fb.thumbs_down_by.is_empty()
                    || !fb.approved_by.is_empty()
                    || !fb.comments.is_empty()
                {
                    let mut parts = Vec::new();
                    if !fb.approved_by.is_empty() {
                        parts.push(format!("✓ Approved by {}", fb.approved_by.join(", ")));
                    }
                    if !fb.thumbs_up_by.is_empty() {
                        parts.push(format!(
                            "👍  {} ({})",
                            fb.thumbs_up_by.len(),
                            fb.thumbs_up_by.join(", ")
                        ));
                    }
                    if !fb.thumbs_down_by.is_empty() {
                        parts.push(format!(
                            "👎  {} ({})",
                            fb.thumbs_down_by.len(),
                            fb.thumbs_down_by.join(", ")
                        ));
                    }
                    if !parts.is_empty() {
                        out.push_str(&format!("**Team Feedback:** {}\n\n", parts.join(" · ")));
                    }
                    if !fb.comments.is_empty() {
                        out.push_str("**Team Comments:**\n");
                        for c in &fb.comments {
                            out.push_str(&format!(
                                "- **{}** ({}): {}\n",
                                c.author,
                                c.timestamp,
                                c.body.as_deref().unwrap_or("")
                            ));
                        }
                        out.push('\n');
                    }
                }
            }
        }

        if !refuted.is_empty() {
            out.push_str("## Refuted / Suppressed Findings\n\n");
            for f in &refuted {
                out.push_str(&format!(
                    "- **#{}** `{}:L{}` ({} / {}): {}\n",
                    f.id,
                    f.path,
                    f.start_line,
                    f.severity,
                    f.category,
                    f.dismiss_reason.as_deref().unwrap_or("Suppressed in SARIF")
                ));
            }
            out.push('\n');
        }
        out
    }

    fn export_html_report(&self) -> String {
        let confirmed: Vec<&UiFinding> = self
            .findings
            .iter()
            .filter(|f| f.mode == "confirmed")
            .collect();
        let refuted: Vec<&UiFinding> = self
            .findings
            .iter()
            .filter(|f| f.mode == "refuted")
            .collect();
        let applied = confirmed.iter().filter(|f| f.status == "applied").count();
        let waived = confirmed
            .iter()
            .filter(|f| f.status == "acknowledged")
            .count();
        let dismissed = confirmed.iter().filter(|f| f.status == "dismissed").count();
        let pending = confirmed.iter().filter(|f| f.status == "pending").count();

        let repo_esc = escape_html_text(&self.repo_name);
        let ref_esc = escape_html_text(&self.git_ref);
        let sarif_esc = escape_html_text(&self.sarif_path_display);

        let mut cards = String::new();
        for f in &confirmed {
            let sev_norm = match f.severity.trim().to_ascii_lowercase().as_str() {
                "critical" => "critical",
                "high" => "high",
                "medium" => "medium",
                _ => "low",
            };
            let status_norm = f.status.as_str();
            let (status_cls, status_text) = match status_norm {
                "applied" => ("st-applied", "✓ Applied"),
                "acknowledged" => ("st-applied", "✓ Waived in Code"),
                "dismissed" => ("st-dismissed", "⊘ Dismissed"),
                _ if f.suggestion_code.is_some() => ("st-ready", "⚡ Fix Ready"),
                _ => ("st-pending", "Pending"),
            };
            let span = if f.end_line > f.start_line {
                format!("L{}–L{}", f.start_line, f.end_line)
            } else {
                format!("L{}", f.start_line)
            };
            let has_sugg = f
                .suggestion_code
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let body_esc = escape_html_text(strip_appended_suggested_fix(&f.message, has_sugg));

            let mut code_sections = String::new();
            if let Some(ex) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
                let mut rows = String::new();
                for (i, line) in ex.lines().enumerate() {
                    let ln = f.start_line + i;
                    let hi = highlight_code_line_for_path_html(line, &f.path);
                    rows.push_str(&format!(
                        r#"<div class="cl"><span class="ln">{ln:>4}</span><span class="lc">{hi}</span></div>"#
                    ));
                }
                code_sections.push_str(&format!(
                    r#"<div class="code-box"><div class="code-head">Anchored Code ({} · {span})</div><pre class="code-pre">{rows}</pre></div>"#,
                    escape_html_text(&f.path)
                ));
            }
            if let Some(sugg) = f
                .suggestion_code
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let mut rows = String::new();
                for line in sugg.lines() {
                    let hi = highlight_code_line_for_path_html(line, &f.path);
                    rows.push_str(&format!(
                        r#"<div class="cl"><span class="ln ln-add">   +</span><span class="lc">{hi}</span></div>"#
                    ));
                }
                let line_cnt = sugg.lines().count();
                code_sections.push_str(&format!(
                    r#"<details class="code-box code-sugg" open><summary class="code-head">Suggested Fix ({line_cnt} lines)</summary><pre class="code-pre">{rows}</pre></details>"#
                ));
            }

            let disp_html = f
                .dismiss_reason
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|r| {
                    format!(
                        r#"<div class="disp-note"><strong>Disposition:</strong> {}</div>"#,
                        escape_html_text(r)
                    )
                })
                .unwrap_or_default();

            let explain_html = if let Some(exp) = &f.explanation {
                let mut inner = String::new();
                if !exp.code_walkthrough.is_empty() {
                    inner.push_str(&format!(
                        r#"<p><strong>Walkthrough:</strong> {}</p>"#,
                        escape_html_text(&exp.code_walkthrough)
                    ));
                }
                if !exp.failure_scenario.is_empty() {
                    inner.push_str(&format!(
                        r#"<p><strong>Failure scenario:</strong> {}</p>"#,
                        escape_html_text(&exp.failure_scenario)
                    ));
                }
                if !exp.why_fix_works.is_empty() {
                    inner.push_str(&format!(
                        r#"<p><strong>Why fix works:</strong> {}</p>"#,
                        escape_html_text(&exp.why_fix_works)
                    ));
                }
                if !exp.tradeoffs_and_risks.is_empty() {
                    let items: String = exp
                        .tradeoffs_and_risks
                        .iter()
                        .map(|t| format!("<li>{}</li>", escape_html_text(t)))
                        .collect();
                    inner.push_str(&format!(
                        r#"<p><strong>Trade-offs &amp; risks:</strong></p><ul>{items}</ul>"#
                    ));
                }
                if !f.qa_history.is_empty() {
                    let turns: String = f
                        .qa_history
                        .iter()
                        .map(|t| {
                            format!(
                                "<li><strong>Q:</strong> {}<br/><strong>A:</strong> {}</li>",
                                escape_html_text(&t.question),
                                escape_html_text(&t.answer)
                            )
                        })
                        .collect();
                    inner.push_str(&format!(
                        r#"<p><strong>Follow-Up Q&amp;A:</strong></p><ul>{turns}</ul>"#
                    ));
                }
                format!(
                    r#"<details class="brief-box"><summary>✦ Decision Brief</summary><div class="brief-body">{inner}</div></details>"#
                )
            } else {
                String::new()
            };

            let fb = &f.feedback;
            let feedback_html = if !fb.thumbs_up_by.is_empty()
                || !fb.thumbs_down_by.is_empty()
                || !fb.approved_by.is_empty()
                || !fb.comments.is_empty()
            {
                let mut pills = String::new();
                if !fb.approved_by.is_empty() {
                    pills.push_str(&format!(
                        r#"<span class="st st-applied">✓ Approved ({}) · {}</span>"#,
                        fb.approved_by.len(),
                        escape_html_text(&fb.approved_by.join(", "))
                    ));
                }
                if !fb.thumbs_up_by.is_empty() {
                    pills.push_str(&format!(
                        r#"<span class="tag">👍 {} ({})</span>"#,
                        fb.thumbs_up_by.len(),
                        escape_html_text(&fb.thumbs_up_by.join(", "))
                    ));
                }
                if !fb.thumbs_down_by.is_empty() {
                    pills.push_str(&format!(
                        r#"<span class="tag">👎 {} ({})</span>"#,
                        fb.thumbs_down_by.len(),
                        escape_html_text(&fb.thumbs_down_by.join(", "))
                    ));
                }
                let mut comment_items = String::new();
                for c in &fb.comments {
                    comment_items.push_str(&format!(
                        r#"<li><strong>{}</strong> <span class="meta">{}</span>: {}</li>"#,
                        escape_html_text(&c.author),
                        escape_html_text(&c.timestamp),
                        escape_html_text(c.body.as_deref().unwrap_or(""))
                    ));
                }
                let comments_ul = if comment_items.is_empty() {
                    String::new()
                } else {
                    format!(r#"<ul class="refuted-list">{comment_items}</ul>"#)
                };
                format!(
                    r#"<div class="brief-box"><div class="badges">{pills}</div>{comments_ul}</div>"#
                )
            } else {
                String::new()
            };

            cards.push_str(&format!(
                r#"<article class="card finding" data-sev="{sev_norm}" data-status="{status_norm}">
  <div class="card-top">
    <div class="badges">
      <span class="sev sev-{sev_norm}">{}</span>
      <span class="tag">{}</span>
      <span class="tag mono">{}:{span}</span>
    </div>
    <span class="st {status_cls}">{status_text}</span>
  </div>
  <h2 class="card-title">#{} · {}</h2>
  <p class="card-msg">{body_esc}</p>
  {disp_html}
  {code_sections}
  {explain_html}
  {feedback_html}
</article>"#,
                escape_html_text(&f.severity.to_ascii_uppercase()),
                escape_html_text(&f.category),
                escape_html_text(&f.path),
                f.id,
                escape_html_text(f.message.lines().next().unwrap_or(&f.rule_id)),
            ));
        }

        let refuted_section = if refuted.is_empty() {
            String::new()
        } else {
            let mut items = String::new();
            for f in &refuted {
                items.push_str(&format!(
                    r#"<li><strong>#{}</strong> <code>{}:L{}</code> ({} / {}) — {}</li>"#,
                    f.id,
                    escape_html_text(&f.path),
                    f.start_line,
                    escape_html_text(&f.severity),
                    escape_html_text(&f.category),
                    escape_html_text(f.dismiss_reason.as_deref().unwrap_or("Suppressed in SARIF")),
                ));
            }
            format!(
                r#"<details class="card refuted-sec"><summary class="refuted-head">Refuted / Suppressed Findings ({})</summary><ul class="refuted-list">{items}</ul></details>"#,
                refuted.len()
            )
        };

        format!(
            r#"<!DOCTYPE html>
<html lang="en" data-theme="dark">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:;" />
<title>AIDA Review Report — {repo_esc}</title>
<style>
  :root,[data-theme="dark"]{{--bg:#0d1017;--surf:#141923;--surf2:#1a2030;--bdr:rgba(255,255,255,.09);--txt:#e6edf7;--muted:#8b949e;--acc:#7c8cff;--crit:#f87171;--high:#fb923c;--med:#fbbf24;--low:#60a5fa;--ok:#34d399;--codebg:#0b0e14;--kw:#d2a8ff;--str:#a5d6ff;--num:#79c0ff;--cm:#7d8590;--ty:#ffa657;--fn:#d2a8ff;--mac:#79c0ff;--attr:#e3b341;}}
  [data-theme="light"]{{--bg:#f4f6fa;--surf:#fff;--surf2:#f8fafc;--bdr:rgba(15,23,42,.12);--txt:#0f172a;--muted:#64748b;--acc:#4f46e5;--crit:#dc2626;--high:#ea580c;--med:#b45309;--low:#2563eb;--ok:#059669;--codebg:#f8fafc;--kw:#cf222e;--str:#0a3069;--num:#0550ae;--cm:#6e7781;--ty:#953800;--fn:#8250df;--mac:#0550ae;--attr:#953800;}}
  *{{box-sizing:border-box}} body{{margin:0;padding:24px;background:var(--bg);color:var(--txt);font:14px/1.55 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif}}
  .wrap{{max-width:1040px;margin:0 auto;display:flex;flex-direction:column;gap:16px}}
  .hdr{{display:flex;justify-content:space-between;align-items:flex-start;gap:16px;flex-wrap:wrap;padding:18px 20px;background:var(--surf);border:1px solid var(--bdr);border-radius:12px}}
  .hdr h1{{margin:0 0 6px;font-size:20px}} .meta{{color:var(--muted);font-size:12.5px}} .mono{{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}}
  .kpis{{display:grid;grid-template-columns:repeat(auto-fit,minmax(130px,1fr));gap:10px}}
  .kpi{{padding:12px 14px;background:var(--surf);border:1px solid var(--bdr);border-radius:10px}}
  .kpi .v{{font-size:22px;font-weight:700}} .kpi .k{{font-size:11.5px;color:var(--muted);text-transform:uppercase;letter-spacing:.05em}}
  .filters{{display:flex;gap:8px;flex-wrap:wrap;align-items:center}}
  .chip{{padding:5px 11px;border-radius:999px;border:1px solid var(--bdr);background:var(--surf);color:var(--txt);cursor:pointer;font-size:12px;font-weight:600}}
  .chip.active{{background:var(--acc);color:#fff;border-color:transparent}}
  .card{{background:var(--surf);border:1px solid var(--bdr);border-radius:12px;padding:18px 20px;display:flex;flex-direction:column;gap:10px}}
  .card-top{{display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap}}
  .badges{{display:flex;gap:6px;flex-wrap:wrap;align-items:center}}
  .sev{{padding:2px 8px;border-radius:999px;font-size:11px;font-weight:700}}
  .sev-critical{{background:rgba(248,113,113,.15);color:var(--crit)}} .sev-high{{background:rgba(251,146,60,.15);color:var(--high)}} .sev-medium{{background:rgba(251,191,36,.15);color:var(--med)}} .sev-low{{background:rgba(96,165,250,.15);color:var(--low)}}
  .tag{{padding:2px 8px;border-radius:6px;background:var(--surf2);border:1px solid var(--bdr);font-size:11.5px;color:var(--muted)}}
  .st{{padding:3px 9px;border-radius:999px;font-size:11.5px;font-weight:600}}
  .st-applied{{background:rgba(52,211,153,.14);color:var(--ok)}} .st-ready{{background:rgba(124,140,255,.15);color:var(--acc)}} .st-dismissed{{background:var(--surf2);color:var(--muted)}} .st-pending{{background:var(--surf2);color:var(--txt)}}
  .card-title{{margin:0;font-size:16px}} .card-msg{{margin:0;color:var(--muted);white-space:pre-wrap}}
  .disp-note{{padding:8px 12px;border-radius:8px;background:var(--surf2);border-left:3px solid var(--acc);font-size:12.5px}}
  .code-box{{border:1px solid var(--bdr);border-radius:8px;overflow:hidden;background:var(--codebg)}}
  .code-head{{padding:6px 12px;background:var(--surf2);border-bottom:1px solid var(--bdr);font-size:11.5px;font-weight:700;color:var(--muted);cursor:pointer}}
  .code-sugg .code-head{{color:var(--ok)}}
  .code-pre{{margin:0;padding:10px 12px;overflow-x:auto;font:12.3px/1.6 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}}
  .cl{{display:flex;gap:12px}} .ln{{color:var(--muted);user-select:none;min-width:4ch;text-align:right}} .ln-add{{color:var(--ok);font-weight:700}} .lc{{white-space:pre}}
  .tok-kw{{color:var(--kw);font-weight:500}} .tok-str{{color:var(--str)}} .tok-num{{color:var(--num)}} .tok-cm{{color:var(--cm);font-style:italic}} .tok-ty{{color:var(--ty)}} .tok-fn{{color:var(--fn)}} .tok-mac{{color:var(--mac);font-weight:600}} .tok-attr{{color:var(--attr)}}
  .brief-box{{border:1px solid var(--bdr);border-radius:8px;padding:10px 14px;background:var(--surf2)}} .brief-box summary{{cursor:pointer;font-weight:700;color:var(--acc)}} .brief-body{{margin-top:8px;font-size:13px}}
  .refuted-head{{cursor:pointer;font-weight:700;color:var(--muted)}} .refuted-list{{margin:10px 0 0;padding-left:20px;font-size:13px;color:var(--muted)}}
  @media print{{.filters,#themeBtn{{display:none}} body{{padding:0}}}}
</style>
</head>
<body>
<div class="wrap">
  <header class="hdr">
    <div>
      <h1>AIDA Code Review Report — <span class="mono">{repo_esc}</span></h1>
      <div class="meta">Target ref: <code class="mono">{ref_esc}</code> · Source: <code class="mono">{sarif_esc}</code></div>
    </div>
    <button class="chip" id="themeBtn">☀ Light / Dark</button>
  </header>
  <section class="kpis">
    <div class="kpi"><div class="v">{}</div><div class="k">Confirmed</div></div>
    <div class="kpi"><div class="v" style="color:var(--ok)">{applied}</div><div class="k">Applied</div></div>
    <div class="kpi"><div class="v" style="color:var(--acc)">{waived}</div><div class="k">Waived in Code</div></div>
    <div class="kpi"><div class="v" style="color:var(--muted)">{dismissed}</div><div class="k">Dismissed</div></div>
    <div class="kpi"><div class="v">{pending}</div><div class="k">Pending</div></div>
    <div class="kpi"><div class="v" style="color:var(--muted)">{}</div><div class="k">Refuted</div></div>
  </section>
  <div class="filters">
    <button class="chip active" data-f="all">All ({})</button>
    <button class="chip" data-f="high">Critical / High</button>
    <button class="chip" data-f="pending">Pending ({pending})</button>
    <button class="chip" data-f="applied">Applied ({applied})</button>
    <button class="chip" data-f="waived">Waived / Dismissed ({})</button>
  </div>
  {cards}
  {refuted_section}
</div>
<script>
document.getElementById("themeBtn").addEventListener("click",()=>{{const r=document.documentElement;r.dataset.theme=r.dataset.theme==="dark"?"light":"dark";}});
document.querySelectorAll("[data-f]").forEach(btn=>btn.addEventListener("click",()=>{{
  document.querySelectorAll("[data-f]").forEach(b=>b.classList.remove("active"));
  btn.classList.add("active");
  const f=btn.dataset.f;
  document.querySelectorAll(".finding").forEach(el=>{{
    const sev=el.dataset.sev, st=el.dataset.status;
    let show=true;
    if(f==="high") show=(sev==="critical"||sev==="high");
    else if(f==="pending") show=(st==="pending");
    else if(f==="applied") show=(st==="applied");
    else if(f==="waived") show=(st==="acknowledged"||st==="dismissed");
    el.style.display=show?"flex":"none";
  }});
}}));
</script>
</body>
</html>"#,
            confirmed.len(),
            refuted.len(),
            confirmed.len(),
            waived + dismissed,
        )
    }

    fn run_confined_explain_prompt(&self, prompt: &str) -> Result<String> {
        let parent_env = Environment::capture().to_pairs();
        let agent = match self.agent_flag.as_deref() {
            Some(name) => Some(review_vendor_ext(name)?),
            None => run_review_agent(None, &self.trusted, &parent_env)?,
        };
        let mut call = RunnerCall {
            agent,
            checkout: &self.project_root,
            parent_env: &parent_env,
            pass: "explain",
            deadline: RUN_DEADLINE,
            stdout_cap: STDOUT_CAP,
            stderr_cap: STDERR_CAP,
            tuning: Default::default(),
        };
        ensure_agent_installed(&call)?;
        let flags = (self.effort_flag.as_deref(), self.model_flag.as_deref());
        call.tuning = resolve_for_run(call.vendor(), &parent_env, flags, &self.trusted)?;
        call.sandbox_check(SIGN_IN_DEADLINE)?;
        call.sign_in_check(SIGN_IN_DEADLINE)?;
        call.run(prompt)
    }

    fn explain_finding(&mut self, id: usize, refresh: bool) -> Result<bool> {
        let idx = self
            .findings
            .iter()
            .position(|f| f.id == id)
            .context("finding not found")?;
        if !refresh && self.findings[idx].explanation.is_some() {
            return Ok(true);
        }
        let f = self.findings[idx].clone();
        let content = self
            .read_pinned_file(&f.path)?
            .or(self.read_working_file(&f.path)?)
            .with_context(|| {
                format!(
                    "target file `{}` is excluded or unavailable at `{}`",
                    f.path, self.git_ref
                )
            })?;
        let prompt = build_explain_prompt(&f, &content);
        let raw = self.run_confined_explain_prompt(&prompt)?;
        let parsed = parse_explanation_json(&raw);
        let ev_id = format!("fb-{}", self.feedback_events.len() + 1);
        self.feedback_events.push(FeedbackEvent {
            id: ev_id,
            fingerprint: f.fingerprint.clone(),
            author: self.default_author.clone(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            kind: "explain".to_string(),
            tag: None,
            body: None,
            explanation: Some(parsed),
            qa_question: None,
            retracted: false,
        });
        self.refresh_feedback_summaries();
        self.persist_feedback_sidecar()?;
        Ok(false)
    }

    fn ask_followup(&mut self, id: usize, question: String) -> Result<()> {
        let q = question.trim();
        anyhow::ensure!(!q.is_empty(), "question cannot be empty");
        anyhow::ensure!(q.len() <= 2000, "question exceeds 2000 character limit");
        let idx = self
            .findings
            .iter()
            .position(|f| f.id == id)
            .context("finding not found")?;
        let f = self.findings[idx].clone();
        let content = self
            .read_pinned_file(&f.path)?
            .or(self.read_working_file(&f.path)?)
            .with_context(|| {
                format!(
                    "target file `{}` is excluded or unavailable at `{}`",
                    f.path, self.git_ref
                )
            })?;
        let prompt = build_followup_prompt(&f, &content, q);
        let raw = self.run_confined_explain_prompt(&prompt)?;
        let answer = clean_followup_answer(&raw);
        let ev_id = format!("fb-{}", self.feedback_events.len() + 1);
        self.feedback_events.push(FeedbackEvent {
            id: ev_id,
            fingerprint: f.fingerprint.clone(),
            author: self.default_author.clone(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            kind: "qa".to_string(),
            tag: None,
            body: Some(answer),
            explanation: None,
            qa_question: Some(q.to_string()),
            retracted: false,
        });
        self.refresh_feedback_summaries();
        self.persist_feedback_sidecar()?;
        Ok(())
    }
}

const EXPLAIN_FULL_FILE_CAP: usize = 32 * 1024;
const EXPLAIN_WINDOW_LINES: usize = 60;

fn render_numbered_context(content: &str, start_line: usize, end_line: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let (lo, hi) = if content.len() <= EXPLAIN_FULL_FILE_CAP {
        (1, lines.len())
    } else {
        (
            start_line.saturating_sub(EXPLAIN_WINDOW_LINES).max(1),
            (end_line + EXPLAIN_WINDOW_LINES).min(lines.len()),
        )
    };
    let mut out = String::new();
    for ln in lo..=hi {
        if let Some(line) = lines.get(ln - 1) {
            out.push_str(&format!("{ln:>5}: {line}\n"));
        }
    }
    out
}

fn build_explain_prompt(f: &UiFinding, file_content: &str) -> String {
    let mut p = String::from(
        "You are helping a human engineer deeply understand a code-review finding and decide \
         whether and how to fix it (never rubber-stamping). Read the numbered file context, \
         the reported issue, and the proposed fix (if any), then return a clear, honest, \
         scannable JSON Decision Brief.\n\
         Rules:\n\
         (1) Reference exact line numbers from the context shown.\n\
         (2) Be candid about trade-offs, assumptions, and behavioral changes of the proposed fix.\n\
         (3) Provide 2-3 genuinely distinct alternative approaches (with concise pros and cons). \
             If an alternative can be expressed as a safe drop-in replacement for the exact anchored \
             `Existing snippet` lines, include `replacement_code` (verbatim lines without line numbers); \
             otherwise omit `replacement_code`.\n\
         (4) Reply with JSON ONLY matching this exact schema:\n\
         {\"code_walkthrough\":\"...\",\"failure_scenario\":\"...\",\"why_fix_works\":\"...\",\
         \"tradeoffs_and_risks\":[\"...\"],\"alternatives\":[{\"title\":\"...\",\"summary\":\"...\",\
         \"pros\":[\"...\"],\"cons\":[\"...\"],\"replacement_code\":\"optional\"}],\
         \"verification_checks\":[\"...\"]}\n\n",
    );
    p.push_str(&format!(
        "## Finding\n- Severity: {}\n- Category: {}\n- Rule: {}\n- Status: {}\n- Location: `{}` L{}-L{}\n- Message: {}\n",
        f.severity, f.category, f.rule_id, f.mode, f.path, f.start_line, f.end_line, f.message
    ));
    if let Some(reason) = &f.dismiss_reason {
        p.push_str(&format!("- Suppression / Refutation note: {reason}\n"));
    }
    if let Some(existing) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
        p.push_str("\n### Existing snippet (anchored span)\n```\n");
        p.push_str(existing.trim_end());
        p.push_str("\n```\n");
    }
    if let Some(suggest) = f
        .suggestion_code
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        p.push_str("\n### Currently proposed fix\n```\n");
        p.push_str(suggest.trim_end());
        p.push_str("\n```\n");
    } else {
        p.push_str("\n### Currently proposed fix\n(None proposed yet — explain what a safe fix needs to achieve.)\n");
    }
    p.push_str(&format!("\n## Numbered File Context: `{}`\n```\n", f.path));
    p.push_str(&render_numbered_context(
        file_content,
        f.start_line,
        f.end_line,
    ));
    p.push_str("```\n");
    p
}

fn build_followup_prompt(f: &UiFinding, file_content: &str, question: &str) -> String {
    let mut p = String::from(
        "You are answering a human engineer's follow-up question about a code-review finding, \
         the surrounding code, and the proposed fix or alternatives. Be direct, concrete, cite \
         exact line numbers from the context shown, and state clearly if something cannot be \
         verified from the shown file alone. Reply in concise plain text / Markdown (no JSON wrapper).\n\n",
    );
    p.push_str(&format!(
        "## Finding\n- Location: `{}` L{}-L{} ({} / {})\n- Message: {}\n",
        f.path, f.start_line, f.end_line, f.severity, f.category, f.message
    ));
    if let Some(suggest) = f
        .suggestion_code
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        p.push_str("\n### Currently proposed fix\n```\n");
        p.push_str(suggest.trim_end());
        p.push_str("\n```\n");
    }
    if let Some(exp) = &f.explanation {
        p.push_str(&format!(
            "\n### Prior Decision Brief Summary\n- Walkthrough: {}\n- Failure: {}\n- Why fix works: {}\n",
            exp.code_walkthrough, exp.failure_scenario, exp.why_fix_works
        ));
    }
    if !f.qa_history.is_empty() {
        p.push_str("\n### Previous Q&A\n");
        let start = f.qa_history.len().saturating_sub(4);
        for turn in &f.qa_history[start..] {
            p.push_str(&format!("Q: {}\nA: {}\n\n", turn.question, turn.answer));
        }
    }
    p.push_str(&format!("\n## Numbered File Context: `{}`\n```\n", f.path));
    p.push_str(&render_numbered_context(
        file_content,
        f.start_line,
        f.end_line,
    ));
    p.push_str("```\n\n## Human Reviewer's Question\n");
    p.push_str(question);
    p.push('\n');
    p
}

fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(fenced) = trimmed.strip_prefix("```") {
        let (_lang, body) = fenced.split_once('\n').unwrap_or(("", fenced));
        body.trim_end().strip_suffix("```").unwrap_or(body).trim()
    } else {
        trimmed
    }
}

fn parse_explanation_json(raw: &str) -> FindingExplanation {
    let cleaned = strip_code_fences(raw);
    if let Ok(parsed) = serde_json::from_str::<FindingExplanation>(cleaned) {
        if !parsed.code_walkthrough.is_empty()
            || !parsed.failure_scenario.is_empty()
            || !parsed.why_fix_works.is_empty()
        {
            return parsed;
        }
    }
    if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
        if start < end {
            if let Ok(parsed) = serde_json::from_str::<FindingExplanation>(&cleaned[start..=end]) {
                if !parsed.code_walkthrough.is_empty()
                    || !parsed.failure_scenario.is_empty()
                    || !parsed.why_fix_works.is_empty()
                {
                    return parsed;
                }
            }
        }
    }
    // Graceful fallback if the runner answered in plain prose instead of strict JSON.
    FindingExplanation {
        code_walkthrough: cleaned.to_string(),
        ..Default::default()
    }
}

fn clean_followup_answer(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(ans) = val.get("answer").and_then(|v| v.as_str()) {
            return ans.trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Bind the review workbench strictly on loopback (`127.0.0.1`).
// trace:STORY-3120 | ai:antigravity
pub(crate) fn bind_workbench_listener(port: u16) -> Result<TcpListener> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(addr).map_err(|e| {
        anyhow::anyhow!("failed to bind review workbench to {addr}: {e} (try --port 0)")
    })?;
    let local = listener.local_addr()?;
    if !local.ip().is_loopback() {
        bail!("refusing to serve review workbench on non-loopback address {local}");
    }
    Ok(listener)
}

/// CLI entry point for `aida review ui`.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn handle_review_ui(args: &ReviewUiArgs) -> Result<()> {
    #[cfg(unix)]
    {
        // `run_cli` restores SIGPIPE to SIG_DFL for shell pipelines (BUG-99).
        // Browsers routinely open speculative TCP sockets and close them without
        // sending bytes, or abort in-flight fetches; ignoring SIGPIPE turns a
        // closed-socket write into EPIPE instead of killing the local HTTP server.
        // SAFETY: SIG_IGN is a standard async-signal-safe disposition.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
    }

    let mut state = WorkbenchState::load(args)?;
    let listener = bind_workbench_listener(args.port)?;
    let bound = listener.local_addr()?;
    let url = format!("http://{bound}/?token={}", state.token);

    println!();
    println!(
        "{} AIDA Review Workbench serving on {}",
        "ONLINE:".green().bold(),
        url.cyan().underline()
    );
    println!("Loopback only (127.0.0.1) with per-session HttpOnly cookie auth.");
    println!(
        "Loaded {} finding(s) from {} ({} SARIF run(s) discovered)",
        state.findings.len(),
        state.sarif_path_display,
        state.discovered_sarifs.len()
    );
    if let Some(ref out) = args.out {
        println!("Auto-saving SARIF triage to: {}", out.display());
    }
    println!("Press Ctrl+C to terminate.");
    println!();

    serve_workbench(&listener, bound.port(), &mut state, None);
    Ok(())
}

/// Serve HTTP/1.1 requests on `listener`. `max_connections` bounds tests; `None` serves forever.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn serve_workbench(
    listener: &TcpListener,
    bound_port: u16,
    state: &mut WorkbenchState,
    max_connections: Option<usize>,
) {
    if let Some(max) = max_connections {
        for (idx, stream_res) in listener.incoming().enumerate() {
            match stream_res {
                Ok(mut stream) => handle_http_connection(&mut stream, bound_port, state),
                Err(e) => eprintln!("review ui connection error: {e}"),
            }
            if idx + 1 >= max {
                break;
            }
        }
        return;
    }

    // In live browser mode, read each socket on its own thread before acquiring
    // the state lock so idle Firefox/Chrome speculative preconnect sockets never
    // block real API requests.
    let shared = std::sync::Mutex::new(state);
    std::thread::scope(|scope| {
        for stream_res in listener.incoming() {
            match stream_res {
                Ok(mut stream) => {
                    let shared = &shared;
                    scope.spawn(move || {
                        let req = match read_http_request(&mut stream) {
                            Ok(r) => r,
                            Err(HttpReadError::EmptyClose) => return,
                            Err(HttpReadError::Status(status)) => {
                                send_error_json(&mut stream, status, status);
                                return;
                            }
                        };
                        // Run remote/network Home Base and work-item lookups WITHOUT holding the
                        // shared WorkbenchState lock so slow trackers never block review actions.
                        // trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
                        if try_handle_unlocked_hub_request(&mut stream, bound_port, &req, shared) {
                            return;
                        }
                        let Ok(mut guard) = shared.lock() else {
                            send_error_json(
                                &mut stream,
                                "500 Internal Server Error",
                                "workbench state lock poisoned",
                            );
                            return;
                        };
                        // The explorer only reads: its Git calls run on a copy,
                        // so no other request waits. trace:STORY-3559 | ai:claude
                        if matches!(req.path.as_str(), "/api/pr-diff" | "/api/pr-file-diff") {
                            let mut copy = WorkbenchState::clone(&guard);
                            drop(guard);
                            handle_parsed_request(&mut stream, bound_port, &req, &mut copy);
                            return;
                        }
                        handle_parsed_request(&mut stream, bound_port, &req, &mut guard);
                    });
                }
                Err(e) => eprintln!("review ui connection error: {e}"),
            }
        }
    });
}

enum HttpReadError {
    EmptyClose,
    Status(&'static str),
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(
    stream: &mut TcpStream,
) -> std::result::Result<ParsedHttpRequest, HttpReadError> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) if buf.is_empty() => return Err(HttpReadError::EmptyClose),
            Err(_) => return Err(HttpReadError::Status("400 Bad Request")),
        };
        if n == 0 {
            if buf.is_empty() {
                return Err(HttpReadError::EmptyClose);
            }
            return Err(HttpReadError::Status("400 Bad Request"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(HttpReadError::Status("431 Request Header Fields Too Large"));
        }
    }

    let head_str = std::str::from_utf8(&buf[..header_end - 4])
        .map_err(|_| HttpReadError::Status("400 Bad Request"))?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines
        .next()
        .ok_or(HttpReadError::Status("400 Bad Request"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(HttpReadError::Status("400 Bad Request"))?
        .to_string();
    let target = parts
        .next()
        .ok_or(HttpReadError::Status("400 Bad Request"))?;
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (target.to_string(), None),
    };

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .map(|s| {
            s.parse::<usize>()
                .map_err(|_| HttpReadError::Status("400 Bad Request"))
        })
        .transpose()?
        .unwrap_or(0);
    if content_len > MAX_BODY_BYTES {
        return Err(HttpReadError::Status("413 Payload Too Large"));
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let remaining = content_len - body.len();
        let to_read = remaining.min(chunk.len());
        let n = match stream.read(&mut chunk[..to_read]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(HttpReadError::Status("400 Bad Request")),
        };
        if n == 0 {
            return Err(HttpReadError::Status("400 Bad Request"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.resize(content_len, 0);

    Ok(ParsedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn write_tcp_bytes(stream: &mut TcpStream, mut data: &[u8]) {
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => break,
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    write_tcp_bytes(stream, head.as_bytes());
    write_tcp_bytes(stream, body);
}

fn send_json(stream: &mut TcpStream, status: &str, val: &serde_json::Value) {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    send_response(
        stream,
        status,
        "application/json; charset=utf-8",
        &[],
        &bytes,
    );
}

fn send_error_json(stream: &mut TcpStream, status: &str, msg: &str) {
    send_json(stream, status, &serde_json::json!({ "error": msg }));
}

fn host_is_valid(headers: &BTreeMap<String, String>, port: u16) -> bool {
    let Some(host) = headers.get("host") else {
        return false;
    };
    let h = host.trim().to_ascii_lowercase();
    h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}")
}

fn origin_is_valid_for_post(headers: &BTreeMap<String, String>, port: u16) -> bool {
    let Some(origin) = headers.get("origin") else {
        return true;
    };
    let o = origin.trim().to_ascii_lowercase();
    o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}")
}

fn extract_query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

fn extract_cookie_token(headers: &BTreeMap<String, String>) -> Option<&str> {
    let raw = headers.get("cookie")?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == COOKIE_NAME {
                return Some(v.trim());
            }
        }
    }
    None
}

fn request_is_authenticated(req: &ParsedHttpRequest, expected_token: &str) -> bool {
    if let Some(hdr) = req.headers.get("x-aida-token") {
        if ct_eq(hdr.trim(), expected_token) {
            return true;
        }
    }
    if let Some(cookie) = extract_cookie_token(&req.headers) {
        if ct_eq(cookie, expected_token) {
            return true;
        }
    }
    false
}

fn resolve_single_work_item_unlocked(
    project_root: &Path,
    trusted_rules: Option<&aida_core::review_engine::ProjectReviewRulesConfig>,
    key: &str,
) -> Result<(Option<crate::review_work_items::WorkItem>, Option<String>)> {
    let wi_cfg =
        crate::review_work_items::EffectiveWorkItemConfig::load(project_root, trusted_rules);
    let aida_snapshot = crate::review_work_items::AidaStoreSnapshot::load_once(project_root);
    match crate::review_work_items::resolve_work_item(
        project_root,
        key,
        &wi_cfg,
        &aida_snapshot,
        true,
    ) {
        Ok(Some(item)) => Ok((Some(item), None)),
        Ok(None) => Ok((
            None,
            Some(
                "No provider returned details (configure Jira env/config, gh/glab CLI, or ~/.config/aida/review-work-items.toml)"
                    .to_string(),
            ),
        )),
        Err(e) => Ok((None, Some(format!("lookup failed: {e}")))),
    }
}

/// Handle read-only remote Home Base and work-item fetches without holding the shared
/// `WorkbenchState` mutex across network/subprocess I/O.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
fn try_handle_unlocked_hub_request(
    stream: &mut TcpStream,
    bound_port: u16,
    req: &ParsedHttpRequest,
    shared: &std::sync::Mutex<&mut WorkbenchState>,
) -> bool {
    if !matches!(
        (req.method.as_str(), req.path.as_str()),
        ("GET", "/api/hub") | ("POST", "/api/hub/work-item")
    ) {
        return false;
    }
    if !host_is_valid(&req.headers, bound_port) {
        send_error_json(
            stream,
            "403 Forbidden",
            "Host header must match loopback 127.0.0.1 or localhost",
        );
        return true;
    }
    let (project_root, expected_identity, remote, sync_ref, trusted_rules, token, req_gen) = {
        let Ok(guard) = shared.lock() else {
            send_error_json(
                stream,
                "500 Internal Server Error",
                "workbench state lock poisoned",
            );
            return true;
        };
        (
            guard.project_root.clone(),
            guard
                .registered_projects
                .get(guard.active_project_index)
                .map(|p| (p.name.clone(), p.identity.clone())),
            guard.remote.clone(),
            guard.sync_ref.clone(),
            guard.trusted_work_items_rules.clone(),
            guard.token.clone(),
            guard.state_generation,
        )
    };
    if !request_is_authenticated(req, &token) {
        send_error_json(
            stream,
            "401 Unauthorized",
            "missing or invalid session token; open the URL printed by `aida review ui`",
        );
        return true;
    }
    if req.method == "POST" && !origin_is_valid_for_post(&req.headers, bound_port) {
        send_error_json(
            stream,
            "403 Forbidden",
            "Origin header refused for cross-site POST",
        );
        return true;
    }
    if let Some(hdr) = req.headers.get("x-aida-generation") {
        if hdr.trim().parse::<u64>().ok() != Some(req_gen) {
            send_error_json(
                stream,
                "409 Conflict",
                "active project or review run changed; reload state before retrying",
            );
            return true;
        }
    }
    if let Some((ref proj_name, ref expected_id)) = expected_identity {
        if WorkbenchState::verify_git_checkout_root(&project_root, true).as_ref()
            != Some(expected_id)
        {
            send_error_json(
                stream,
                "409 Conflict",
                &format!(
                    "active project `{proj_name}` directory or Git identity changed since admission; switch project or restart workbench"
                ),
            );
            return true;
        }
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/hub") => match build_home_base_snapshot(&project_root, &remote, &sync_ref) {
            Ok(hub) => {
                let mut stale = false;
                if let Ok(mut guard) = shared.lock() {
                    if guard.state_generation == req_gen && guard.project_root == project_root {
                        guard.record_hub_scope_context(&hub);
                    } else {
                        stale = true;
                    }
                }
                if stale {
                    send_error_json(
                        stream,
                        "409 Conflict",
                        "active project changed while refreshing Home Base",
                    );
                    return true;
                }
                match serde_json::to_value(&hub) {
                    Ok(mut val) => {
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("state_generation".into(), serde_json::json!(req_gen));
                        }
                        send_json(stream, "200 OK", &val);
                    }
                    Err(e) => send_error_json(stream, "500 Internal Server Error", &e.to_string()),
                }
            }
            Err(e) => send_error_json(stream, "500 Internal Server Error", &format!("{e:#}")),
        },
        ("POST", "/api/hub/work-item") => {
            #[derive(Deserialize)]
            struct Req {
                key: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return true;
                }
            };
            let key = parsed.key.trim();
            if !crate::review_work_items::is_safe_work_item_key(key) {
                send_error_json(
                    stream,
                    "400 Bad Request",
                    &format!("invalid work-item key `{key}`"),
                );
                return true;
            }
            match resolve_single_work_item_unlocked(&project_root, trusted_rules.as_ref(), key) {
                Ok((work_item, note)) => {
                    let still_current = shared.lock().ok().is_some_and(|g| {
                        g.state_generation == req_gen && g.project_root == project_root
                    });
                    if !still_current {
                        send_error_json(
                            stream,
                            "409 Conflict",
                            "active project changed while fetching work item",
                        );
                        return true;
                    }
                    send_json(
                        stream,
                        "200 OK",
                        &serde_json::json!({
                            "key": key,
                            "work_item": work_item,
                            "note": note,
                            "state_generation": req_gen,
                        }),
                    );
                }
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        _ => return false,
    }
    true
}

fn handle_http_connection(stream: &mut TcpStream, bound_port: u16, state: &mut WorkbenchState) {
    let req = match read_http_request(stream) {
        Ok(r) => r,
        Err(HttpReadError::EmptyClose) => return,
        Err(HttpReadError::Status(status)) => {
            send_error_json(stream, status, status);
            return;
        }
    };
    handle_parsed_request(stream, bound_port, &req, state);
}

fn handle_parsed_request(
    stream: &mut TcpStream,
    bound_port: u16,
    req: &ParsedHttpRequest,
    state: &mut WorkbenchState,
) {
    if !host_is_valid(&req.headers, bound_port) {
        send_error_json(
            stream,
            "403 Forbidden",
            "Host header must match loopback 127.0.0.1 or localhost",
        );
        return;
    }

    // Token bootstrap: GET /?token=<hex> sets HttpOnly SameSite=Strict cookie & strips URL token.
    if req.method == "GET" && req.path == "/" {
        if let Some(query_tok) = req
            .query
            .as_deref()
            .and_then(|q| extract_query_param(q, "token"))
        {
            if ct_eq(query_tok, &state.token) {
                let cookie = format!(
                    "{COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/",
                    state.token
                );
                send_response(
                    stream,
                    "302 Found",
                    "text/plain; charset=utf-8",
                    &[("Set-Cookie", &cookie), ("Location", "/")],
                    b"Authenticated",
                );
                return;
            }
            send_error_json(stream, "401 Unauthorized", "invalid session token");
            return;
        }
    }

    if !request_is_authenticated(&req, &state.token) {
        send_error_json(
            stream,
            "401 Unauthorized",
            "missing or invalid session token; open the URL printed by `aida review ui`",
        );
        return;
    }

    if req.method == "POST" && !origin_is_valid_for_post(&req.headers, bound_port) {
        send_error_json(
            stream,
            "403 Forbidden",
            "Origin header refused for cross-site POST",
        );
        return;
    }

    // A page still on another report or project generation gets no mutation/stale answer.
    // trace:STORY-3559 trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    let named = (req.query.as_deref()).and_then(|q| extract_query_param(q, "report"));
    if named.is_some_and(|r| aida_core::git_ops::percent_decode(r) != state.sarif_path_display) {
        return send_error_json(stream, "409 Conflict", "this report is no longer loaded");
    }
    let id_exempt = matches!(
        (req.method.as_str(), req.path.as_str()),
        ("GET", "/") | ("GET", "/api/projects") | ("POST", "/api/select-project")
    );
    if !id_exempt {
        if let Err(msg) = state.verify_active_checkout_identity() {
            return send_error_json(stream, "409 Conflict", &msg);
        }
    }

    let gen_exempt = matches!(
        (req.method.as_str(), req.path.as_str()),
        ("GET", "/")
            | ("GET", "/api/state")
            | ("GET", "/api/projects")
            | ("POST", "/api/select-project")
    );
    if !gen_exempt {
        if let Some(hdr) = req.headers.get("x-aida-generation") {
            if hdr.trim().parse::<u64>().ok() != Some(state.state_generation) {
                return send_error_json(
                    stream,
                    "409 Conflict",
                    "active project or review run changed; reload state before retrying",
                );
            }
        } else if req.method == "POST" && state.state_generation > 1 {
            return send_error_json(
                stream,
                "409 Conflict",
                "missing X-Aida-Generation header after project or run switch",
            );
        }
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            if let Some(ref dev_path) = state.dev_html {
                if let Ok(bytes) = std::fs::read(dev_path) {
                    send_response(stream, "200 OK", "text/html; charset=utf-8", &[], &bytes);
                    return;
                }
            }
            send_response(
                stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                WORKBENCH_HTML.as_bytes(),
            );
        }
        ("GET", "/api/state") => {
            let snap = state.snapshot();
            match serde_json::to_value(&snap) {
                Ok(val) => send_json(stream, "200 OK", &val),
                Err(e) => send_error_json(stream, "500 Internal Server Error", &e.to_string()),
            }
        }
        ("GET", "/api/projects") => {
            state.refresh_registered_project_branches();
            send_json(
                stream,
                "200 OK",
                &serde_json::json!({
                    "projects": state.registered_projects,
                    "active_project_index": state.active_project_index,
                    "state_generation": state.state_generation,
                }),
            );
        }
        ("GET", "/api/pr-diff") => match state.build_pr_diff_summary() {
            Ok(summary) => match serde_json::to_value(&summary) {
                Ok(val) => send_json(stream, "200 OK", &val),
                Err(e) => send_error_json(stream, "500 Internal Server Error", &e.to_string()),
            },
            Err(e) => send_error_json(stream, "500 Internal Server Error", &format!("{e:#}")),
        },
        ("POST", "/api/pr-file-diff") => {
            #[derive(Deserialize)]
            struct Req {
                path: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.build_pr_file_diff(&parsed.path) {
                Ok(resp) => match serde_json::to_value(&resp) {
                    Ok(val) => send_json(stream, "200 OK", &val),
                    Err(e) => send_error_json(stream, "500 Internal Server Error", &e.to_string()),
                },
                Err((status, msg)) => send_error_json(stream, status, &msg),
            }
        }
        ("GET", "/api/hub") => match state.hub_snapshot() {
            Ok(hub) => {
                state.record_hub_scope_context(&hub);
                match serde_json::to_value(&hub) {
                    Ok(val) => send_json(stream, "200 OK", &val),
                    Err(e) => send_error_json(stream, "500 Internal Server Error", &e.to_string()),
                }
            }
            Err(e) => send_error_json(stream, "500 Internal Server Error", &format!("{e:#}")),
        },
        ("POST", "/api/hub/work-item") => {
            #[derive(Deserialize)]
            struct Req {
                key: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            let key = parsed.key.trim();
            if !crate::review_work_items::is_safe_work_item_key(key) {
                send_error_json(
                    stream,
                    "400 Bad Request",
                    &format!("invalid work-item key `{key}`"),
                );
                return;
            }
            match state.resolve_single_work_item(key) {
                Ok((work_item, note)) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({
                        "key": key,
                        "work_item": work_item,
                        "note": note,
                    }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/hub/sync") => {
            #[derive(Deserialize, Default)]
            struct Req {
                #[serde(default)]
                direction: String,
                #[serde(default)]
                scope: Option<String>,
            }
            let parsed: Req = if req.body.is_empty() {
                Req::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => {
                        send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                        return;
                    }
                }
            };
            match state.hub_sync(&parsed.direction, parsed.scope.as_deref()) {
                Ok(report) => {
                    let hub = state.hub_snapshot().ok();
                    send_json(
                        stream,
                        "200 OK",
                        &serde_json::json!({
                            "report": report,
                            "hub": hub,
                            "state": state.snapshot(),
                        }),
                    );
                }
                Err(e) => {
                    eprintln!("review ui: /api/hub/sync failed: {e:#}");
                    send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}"));
                }
            }
        }
        ("POST", "/api/hub/open-scope") => {
            #[derive(Deserialize)]
            struct Req {
                scope: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.hub_open_scope(&parsed.scope) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/hub/review-pr") => {
            fn default_true() -> bool {
                true
            }
            #[derive(Deserialize)]
            struct Req {
                scope: String,
                #[serde(default)]
                pr_number: Option<u64>,
                base_branch: String,
                head_branch: String,
                #[serde(default)]
                head_sha: Option<String>,
                #[serde(default = "default_true")]
                propose_fixes: bool,
                #[serde(default)]
                adversarial: bool,
                #[serde(default)]
                push: bool,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.hub_review_pr(
                &parsed.scope,
                parsed.pr_number,
                &parsed.base_branch,
                &parsed.head_branch,
                parsed.head_sha.as_deref(),
                parsed.propose_fixes,
                parsed.adversarial,
                parsed.push,
            ) {
                Ok(run_path) => {
                    let hub = state.hub_snapshot().ok();
                    send_json(
                        stream,
                        "200 OK",
                        &serde_json::json!({
                            "run_path": run_path,
                            "hub": hub,
                            "state": state.snapshot(),
                        }),
                    );
                }
                Err(e) => {
                    eprintln!("review ui: /api/hub/review-pr failed: {e:#}");
                    send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}"));
                }
            }
        }
        ("GET", "/api/export/patch") => {
            let patch = state.export_patch_text();
            send_response(
                stream,
                "200 OK",
                "text/x-diff; charset=utf-8",
                &[],
                patch.as_bytes(),
            );
        }
        ("GET", "/api/export/sarif") => match state.export_sarif_json() {
            Ok(sarif) => send_response(
                stream,
                "200 OK",
                "application/sarif+json; charset=utf-8",
                &[],
                sarif.as_bytes(),
            ),
            Err(e) => send_error_json(stream, "500 Internal Server Error", &e.to_string()),
        },
        ("GET", "/api/export/html") => {
            let html = state.export_html_report();
            send_response(
                stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                html.as_bytes(),
            );
        }
        ("GET", "/api/export/markdown") => {
            let md = state.export_markdown_report();
            send_response(
                stream,
                "200 OK",
                "text/markdown; charset=utf-8",
                &[],
                md.as_bytes(),
            );
        }
        ("GET", "/api/export/waivers") => match state.export_waivers_markdown() {
            Ok(md) => send_response(
                stream,
                "200 OK",
                "text/markdown; charset=utf-8",
                &[],
                md.as_bytes(),
            ),
            Err(e) => send_error_json(stream, "500 Internal Server Error", &format!("{e:#}")),
        },
        ("GET", "/api/export/feedback") => {
            let jsonl = state.export_feedback_jsonl();
            send_response(
                stream,
                "200 OK",
                "application/x-ndjson; charset=utf-8",
                &[],
                jsonl.as_bytes(),
            );
        }
        ("POST", "/api/feedback") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
                kind: String,
                #[serde(default)]
                author: Option<String>,
                #[serde(default)]
                tag: Option<String>,
                #[serde(default)]
                body: Option<String>,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.record_feedback(
                parsed.id,
                parsed.kind,
                parsed.author,
                parsed.tag,
                parsed.body,
            ) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/propose") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.propose_fix(parsed.id) {
                Ok((applied, note)) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({
                        "applied": applied,
                        "note": note,
                        "state": state.snapshot(),
                    }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/edit") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
                replacement_code: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.edit_fix(parsed.id, parsed.replacement_code) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/apply") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
                #[serde(default)]
                replacement_code: Option<String>,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.apply_fix(parsed.id, parsed.replacement_code) {
                Ok(shifted) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({
                        "shifted": shifted,
                        "state": state.snapshot(),
                    }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/undo") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.undo_fix(parsed.id) {
                Ok(shifted) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({
                        "shifted": shifted,
                        "state": state.snapshot(),
                    }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/acknowledge") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
                reason: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.acknowledge_in_code(parsed.id, parsed.reason) {
                Ok(shifted) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({
                        "shifted": shifted,
                        "state": state.snapshot(),
                    }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/dismiss") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
                #[serde(default)]
                reason: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.dismiss(parsed.id, parsed.reason) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/reopen") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.reopen(parsed.id) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/explain") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
                #[serde(default)]
                refresh: bool,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.explain_finding(parsed.id, parsed.refresh) {
                Ok(cached) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({
                        "cached": cached,
                        "state": state.snapshot(),
                    }),
                ),
                Err(e) => {
                    eprintln!("review ui: /api/explain #{0} failed: {e:#}", parsed.id);
                    send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}"));
                }
            }
        }
        ("POST", "/api/ask") => {
            #[derive(Deserialize)]
            struct Req {
                id: usize,
                question: String,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.ask_followup(parsed.id, parsed.question) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err(e) => {
                    eprintln!("review ui: /api/ask #{0} failed: {e:#}", parsed.id);
                    send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}"));
                }
            }
        }
        ("POST", "/api/select-project") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Req {
                index: usize,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.select_project(parsed.index) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err((status, msg)) => send_error_json(stream, status, &msg),
            }
        }
        ("POST", "/api/select-sarif") => {
            #[derive(Deserialize)]
            struct Req {
                index: usize,
            }
            let parsed: Req = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                    return;
                }
            };
            match state.select_sarif(parsed.index) {
                Ok(()) => send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({ "state": state.snapshot() }),
                ),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        ("POST", "/api/pr-comment-preview") => {
            let parsed: PrCommentPreviewRequest = if req.body.is_empty() {
                PrCommentPreviewRequest::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => {
                        send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                        return;
                    }
                }
            };
            let preview = state.build_pr_comment_preview(&parsed);
            send_json(
                stream,
                "200 OK",
                &serde_json::to_value(preview).unwrap_or(serde_json::Value::Null),
            );
        }
        ("POST", "/api/save-sarif") => {
            #[derive(Deserialize, Default)]
            struct Req {
                #[serde(default)]
                path: Option<String>,
            }
            let parsed: Req = if req.body.is_empty() {
                Req::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => {
                        send_error_json(stream, "400 Bad Request", &format!("invalid JSON: {e}"));
                        return;
                    }
                }
            };
            match state.save_sarif(parsed.path.as_deref()) {
                Ok(saved) => send_json(stream, "200 OK", &serde_json::json!({ "path": saved })),
                Err(e) => send_error_json(stream, "422 Unprocessable Entity", &format!("{e:#}")),
            }
        }
        _ => send_error_json(stream, "404 Not Found", "endpoint not found"),
    }
}

fn is_safe_repo_rel_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > 1024
        || path.starts_with('-')
        || path.starts_with('/')
        || path.contains('\0')
        || path.contains('\\')
    {
        return false;
    }
    let p = Path::new(path);
    !p.is_absolute()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Parse unified `git diff` output into structured rows with exact 1-based line numbers.
// trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
fn parse_unified_diff_rows(diff_text: &str) -> Vec<PrDiffRow> {
    let mut rows = Vec::new();
    let mut old_ln = 0usize;
    let mut new_ln = 0usize;
    let mut in_hunk = false;

    for line in diff_text.lines() {
        if line.starts_with("@@ ") {
            if let Some((o, n)) = parse_hunk_header_starts(line) {
                old_ln = o;
                new_ln = n;
                in_hunk = true;
                rows.push(PrDiffRow {
                    kind: "hunk".to_string(),
                    old_line: None,
                    new_line: None,
                    text: line.to_string(),
                });
                continue;
            }
        }
        // A file that became a link has a second section, with its own header.
        in_hunk &= !line.starts_with("diff --git ");
        if !in_hunk {
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            rows.push(PrDiffRow {
                kind: "add".to_string(),
                old_line: None,
                new_line: Some(new_ln),
                text: rest.to_string(),
            });
            new_ln += 1;
        } else if let Some(rest) = line.strip_prefix('-') {
            rows.push(PrDiffRow {
                kind: "del".to_string(),
                old_line: Some(old_ln),
                new_line: None,
                text: rest.to_string(),
            });
            old_ln += 1;
        } else if let Some(rest) = line.strip_prefix(' ') {
            rows.push(PrDiffRow {
                kind: "ctx".to_string(),
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                text: rest.to_string(),
            });
            old_ln += 1;
            new_ln += 1;
        } else if line.starts_with('\\') {
            rows.push(PrDiffRow {
                kind: "ctx".to_string(),
                old_line: None,
                new_line: None,
                text: line.to_string(),
            });
        }
    }
    rows
}

fn parse_hunk_header_starts(header: &str) -> Option<(usize, usize)> {
    // Format: `@@ -<old_start>[,<old_len>] +<new_start>[,<new_len>] @@...`
    let after = header.strip_prefix("@@ -")?;
    let (old_part, rest) = after.split_once(" +")?;
    let new_part = rest.split_once(" @@")?.0;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aida_core::review_engine::findings_to_sarif_json_with_suppressed;
    use std::process::Command;

    fn http_roundtrip(addr: SocketAddr, raw_req: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write_tcp_bytes(&mut stream, raw_req.as_bytes());
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8(resp).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, head.to_string(), body.to_string())
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_review_ui_auth_apply_reanchor_undo_propose_and_sarif_export() {
        let temp = tempfile::tempdir().unwrap();
        let (root, bin) = (temp.path().join("repo"), temp.path().join("bin"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let runner = bin.join("runner");
        let extra = [("AIDA_REVIEW_RUNNER_CMD", runner.to_str())];
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&root, None, &extra);

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        let src_initial = "\
pub fn divide(a: i32, b: i32) -> i32 {
    a / b
}

pub fn add_one(x: u32) -> u32 {
    x + 1
}
";
        std::fs::write(root.join("src/calc.rs"), src_initial).unwrap();
        std::fs::write(root.join(".env"), "API_SECRET=workbench_canary_secret\n").unwrap();
        git(&["add", "-A"]);
        crate::test_git::commit_fixture(&root);

        let fixes_json = serde_json::json!({
            "fixes": [{
                "index": 1,
                "existing_code": "    x + 1",
                "replacement_code": "    x.saturating_add(1)",
                "explanation": "Use saturating addition"
            }]
        });
        let script = format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{fixes_json}'\n");
        crate::test_exec::write_executable(&runner, &script);

        let sarif = findings_to_sarif_json_with_suppressed(
            &[
                RawReviewFinding {
                    path: "src/calc.rs".into(),
                    severity: "high".into(),
                    category: "bug".into(),
                    message: "Division by zero".into(),
                    existing_code: Some("    a / b".into()),
                    suggestion_code: Some(
                        "    if b == 0 {\n        return 0;\n    }\n    a / b".into(),
                    ),
                    start_line: Some(2),
                    end_line: Some(2),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 2,
                        end_line: 2,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
                RawReviewFinding {
                    path: "src/calc.rs".into(),
                    severity: "medium".into(),
                    category: "bug".into(),
                    message: "Overflow on x + 1".into(),
                    existing_code: Some("    x + 1".into()),
                    suggestion_code: None,
                    start_line: Some(6),
                    end_line: Some(6),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 6,
                        end_line: 6,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
                RawReviewFinding {
                    path: ".env".into(),
                    severity: "high".into(),
                    category: "security".into(),
                    message: "Hardcoded secret".into(),
                    existing_code: Some("API_SECRET=workbench_canary_secret".into()),
                    suggestion_code: Some("API_SECRET=redacted".into()),
                    start_line: Some(1),
                    end_line: Some(1),
                    resolved_span: None,
                    anchor_status: None,
                },
            ],
            &[(
                RawReviewFinding {
                    path: "src/calc.rs".into(),
                    severity: "low".into(),
                    category: "style".into(),
                    message: "Refuted candidate".into(),
                    existing_code: None,
                    suggestion_code: None,
                    start_line: Some(1),
                    end_line: Some(1),
                    resolved_span: None,
                    anchor_status: None,
                },
                "refuted by challenger: not a bug".into(),
            )],
        );
        let sarif_path = root.join("review.sarif");
        std::fs::write(&sarif_path, serde_json::to_string_pretty(&sarif).unwrap()).unwrap();

        let args = ReviewUiArgs {
            sarif: Some(sarif_path),
            git_ref: Some("HEAD".into()),
            port: 0,
            out: Some("triaged.sarif".into()),
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();

        // Spawn server for exactly 10 HTTP requests covering every security & workflow path.
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(10));
        });

        // 1. Unauthenticated request is rejected with 401.
        let (st, _, _) = http_roundtrip(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 401);

        // 2. Host-header DNS rebinding attempt is rejected with 403.
        let (st, _, _) = http_roundtrip(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: evil.example:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 403);

        // 3. Cross-origin POST CSRF attempt is rejected with 403.
        let (st, _, _) = http_roundtrip(
            addr,
            &format!("POST /api/apply HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.example\r\nX-Aida-Token: {token}\r\nContent-Length: 8\r\n\r\n{{\"id\":1}}"),
        );
        assert_eq!(st, 403);

        // 4. Token query bootstrap sets HttpOnly SameSite=Strict cookie and 302 redirects to `/`.
        let (st, head, _) = http_roundtrip(
            addr,
            &format!("GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 302);
        assert!(head.contains("Set-Cookie: aida_review_ui="));
        assert!(head.contains("HttpOnly; SameSite=Strict"));

        // 5. GET /api/state with cookie succeeds and never leaks `.env` file contents.
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: aida_review_ui={token}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let snap: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(snap["findings"].as_array().unwrap().len(), 4);
        assert!(snap["files"].get("src/calc.rs").is_some());
        assert!(snap["files"].get(".env").is_none());

        // 6. POST /api/apply on `.env` finding #3 is refused by credential exclusion.
        let apply_env = r#"{"id":3}"#;
        let (st, _, _) = http_roundtrip(
            addr,
            &format!("POST /api/apply HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{apply_env}", apply_env.len()),
        );
        assert_eq!(st, 422);

        // 7. POST /api/apply on finding #1 inserts 3 lines and auto-reanchors finding #2 (L6 -> L9)!
        let apply_1 = r#"{"id":1}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/apply HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{apply_1}", apply_1.len()),
        );
        assert_eq!(st, 200, "{body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["shifted"][0]["id"], 2);
        assert_eq!(res["shifted"][0]["delta"], 3);
        assert_eq!(res["shifted"][0]["start_line"], 9);
        assert!(std::fs::read_to_string(root.join("src/calc.rs"))
            .unwrap()
            .contains("if b == 0 {"));

        // 8. POST /api/propose on finding #2 runs confined mock runner and attaches validated fix!
        let prop_2 = r#"{"id":2}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/propose HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{prop_2}", prop_2.len()),
        );
        assert_eq!(st, 200, "{body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["applied"], 1);
        assert_eq!(
            res["state"]["findings"][1]["suggestion_code"],
            "    x.saturating_add(1)"
        );
        assert_eq!(res["state"]["findings"][1]["start_line"], 9);

        // 9. POST /api/undo on finding #1 restores original src/calc.rs and shifts #2 back to L6!
        let undo_1 = r#"{"id":1}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/undo HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{undo_1}", undo_1.len()),
        );
        assert_eq!(st, 200, "{body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["shifted"][0]["id"], 2);
        assert_eq!(res["shifted"][0]["start_line"], 6);
        assert_eq!(
            std::fs::read_to_string(root.join("src/calc.rs")).unwrap(),
            src_initial
        );

        // 10. POST /api/dismiss on finding #1 writes SARIF suppression to `triaged.sarif`!
        let dis_1 = r#"{"id":1,"reason":"Won't fix"}"#;
        let (st, _, _) = http_roundtrip(
            addr,
            &format!("POST /api/dismiss HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{dis_1}", dis_1.len()),
        );
        assert_eq!(st, 200);

        handle.join().unwrap();

        // Auto-saved `triaged.sarif` has suppression on #1 and SARIF 2.1.0 `fixes` on #2!
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("triaged.sarif")).unwrap())
                .unwrap();
        let results = saved["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results[0]["suppressions"][0]["justification"], "Won't fix");
        assert!(results[0].get("fixes").is_none());
        assert_eq!(
            results[1]["fixes"][0]["artifactChanges"][0]["replacements"][0]["insertedContent"]
                ["text"],
            "    x.saturating_add(1)\n"
        );
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_review_ui_auto_discovers_and_switches_sarif_runs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let external_dir = temp.path().join("external-sarifs");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".aida/reviews")).unwrap();
        std::fs::create_dir_all(&external_dir).unwrap();

        let extra = [("AIDA_REVIEW_SARIF_DIR", external_dir.to_str())];
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&root, None, &extra);

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("src/lib.rs"), "pub fn f() -> i32 { 1 }\n").unwrap();
        git(&["add", "-A"]);
        crate::test_git::commit_fixture(&root);

        let mk_sarif = |msg: &str| {
            serde_json::to_string_pretty(&findings_to_sarif_json_with_suppressed(
                &[RawReviewFinding {
                    path: "src/lib.rs".into(),
                    severity: "high".into(),
                    category: "bug".into(),
                    message: msg.into(),
                    existing_code: Some("pub fn f() -> i32 { 1 }".into()),
                    suggestion_code: None,
                    start_line: Some(1),
                    end_line: Some(1),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 1,
                        end_line: 1,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                }],
                &[],
            ))
            .unwrap()
        };

        std::fs::write(
            root.join(".aida/reviews/older.sarif"),
            mk_sarif("Finding from .aida/reviews"),
        )
        .unwrap();
        std::fs::write(
            external_dir.join("from-env.sarif"),
            mk_sarif("Finding from AIDA_REVIEW_SARIF_DIR"),
        )
        .unwrap();

        // Zero-arg `aida review ui` discovers BOTH locations automatically.
        let args = ReviewUiArgs {
            sarif: None,
            git_ref: Some("HEAD".into()),
            port: 0,
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        assert_eq!(state.discovered_sarifs.len(), 2);
        let first_msg = state.findings[0].message.clone();
        let old = state.sarif_path_display.clone();

        // Switching to index 1 via POST /api/select-sarif loads the other SARIF live.
        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(3));
        });
        let req_body = r#"{"index":1}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!(
                "POST /api/select-sarif HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{req_body}",
                req_body.len()
            ),
        );
        // trace:STORY-3559 | ai:claude
        for call in ["GET /api/pr-diff", "POST /api/pr-file-diff"] {
            let (st, _, body) = http_roundtrip(addr, &format!("{call}?report={old} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: 21\r\n\r\n{{\"path\":\"src/lib.rs\"}}"));
            assert!(st == 409 && !body.contains("lib.rs"), "{call}: {st} {body}");
        }
        handle.join().unwrap();
        assert_eq!(st, 200, "{body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["state"]["active_sarif_index"], 1);
        assert_ne!(
            parsed["state"]["findings"][0]["message"].as_str().unwrap(),
            first_msg
        );
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_review_ui_explain_and_followup_qa_enforces_exclusions() {
        let temp = tempfile::tempdir().unwrap();
        let (root, bin) = (temp.path().join("repo"), temp.path().join("bin"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let runner = bin.join("runner");
        let extra = [("AIDA_REVIEW_RUNNER_CMD", runner.to_str())];
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&root, None, &extra);

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        std::fs::write(
            root.join("src/billing.rs"),
            "pub fn split(total: u64, seats: u64) -> u64 {\n    total / seats\n}\n",
        )
        .unwrap();
        std::fs::write(root.join(".env"), "SECRET=explain_canary_never_read\n").unwrap();
        git(&["add", "-A"]);
        crate::test_git::commit_fixture(&root);

        let explain_json = serde_json::json!({
            "code_walkthrough": "Line 2 divides total cents by seats.",
            "failure_scenario": "Passing seats = 0 panics with divide-by-zero.",
            "why_fix_works": "Guarding seats == 0 prevents the runtime panic.",
            "tradeoffs_and_risks": ["Returning 0 silently hides invalid zero-seat input."],
            "alternatives": [{
                "title": "Return Option<u64> via checked_div",
                "summary": "Force callers to handle invalid seat counts explicitly.",
                "pros": ["Type-safe error handling"],
                "cons": ["Changes public return type"],
                "replacement_code": "    total.checked_div(seats).unwrap_or(0)"
            }],
            "verification_checks": ["Add unit test for split(100, 0)."]
        });
        let script = format!(
            "#!/bin/sh\n\
             body=$(cat)\n\
             if printf '%s' \"$body\" | grep -q 'Human Reviewer'; then\n\
               printf 'Using checked_div avoids panic without changing signature if paired with unwrap_or.\\n'\n\
             else\n\
               printf '%s\\n' '{}'\n\
             fi\n",
            explain_json
        );
        crate::test_exec::write_executable(&runner, &script);

        let sarif = findings_to_sarif_json_with_suppressed(
            &[
                RawReviewFinding {
                    path: "src/billing.rs".into(),
                    severity: "high".into(),
                    category: "bug".into(),
                    message: "Division by zero when seats == 0".into(),
                    existing_code: Some("    total / seats".into()),
                    suggestion_code: Some("    if seats == 0 { 0 } else { total / seats }".into()),
                    start_line: Some(2),
                    end_line: Some(2),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 2,
                        end_line: 2,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
                RawReviewFinding {
                    path: ".env".into(),
                    severity: "high".into(),
                    category: "security".into(),
                    message: "Secret in .env".into(),
                    existing_code: Some("SECRET=explain_canary_never_read".into()),
                    suggestion_code: None,
                    start_line: Some(1),
                    end_line: Some(1),
                    resolved_span: None,
                    anchor_status: None,
                },
            ],
            &[],
        );
        let sarif_path = root.join("review.sarif");
        std::fs::write(&sarif_path, serde_json::to_string_pretty(&sarif).unwrap()).unwrap();

        let args = ReviewUiArgs {
            sarif: Some(sarif_path),
            git_ref: Some("HEAD".into()),
            port: 0,
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(4));
        });

        // 1. POST /api/explain returns structured Decision Brief + alternatives.
        let req1 = r#"{"id":1}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/explain HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{req1}", req1.len()),
        );
        assert_eq!(st, 200, "{body}");
        let v1: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v1["cached"], false);
        assert_eq!(
            v1["state"]["findings"][0]["explanation"]["alternatives"][0]["title"],
            "Return Option<u64> via checked_div"
        );

        // 2. Second POST /api/explain serves cached brief immediately.
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/explain HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{req1}", req1.len()),
        );
        assert_eq!(st, 200);
        let v2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v2["cached"], true);

        // 3. POST /api/ask appends follow-up Q&A turn.
        let req3 = r#"{"id":1,"question":"Does checked_div break callers?"}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/ask HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{req3}", req3.len()),
        );
        assert_eq!(st, 200, "{body}");
        let v3: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v3["state"]["findings"][0]["qa_history"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(v3["state"]["findings"][0]["qa_history"][0]["answer"]
            .as_str()
            .unwrap()
            .contains("checked_div"));

        // 4. POST /api/explain on `.env` finding #2 is refused before invoking runner.
        let req4 = r#"{"id":2}"#;
        let (st, _, _) = http_roundtrip(
            addr,
            &format!("POST /api/explain HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{req4}", req4.len()),
        );
        assert_eq!(st, 422);

        handle.join().unwrap();

        // 5. Decision Brief + Follow-Up Q&A persist in `.feedback.jsonl`, survive restart,
        //    and mirror into exported SARIF `properties.aidaExplanation` / `aidaQaHistory`.
        let reloaded = WorkbenchState::load(&args).unwrap();
        assert!(
            reloaded.findings[0].explanation.is_some(),
            "Decision Brief should reload from sidecar"
        );
        assert_eq!(reloaded.findings[0].qa_history.len(), 1);
        assert!(reloaded.findings[0].qa_history[0]
            .answer
            .contains("checked_div"));
        let sarif_out: serde_json::Value =
            serde_json::from_str(&reloaded.export_sarif_json().unwrap()).unwrap();
        assert!(sarif_out["runs"][0]["results"][0]["properties"]["aidaExplanation"].is_object());
        assert!(sarif_out["runs"][0]["results"][0]["properties"]["aidaQaHistory"].is_array());
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_review_ui_acknowledge_in_code_inserts_comment_reanchors_and_undoes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic(&root, None);

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        let initial = "\
pub fn split(total: u64, seats: u64) -> u64 {
    total / seats
}

pub fn discount(price: u64, off: u64) -> u64 {
    price - off
}
";
        std::fs::write(root.join("src/billing.rs"), initial).unwrap();
        git(&["add", "-A"]);
        crate::test_git::commit_fixture(&root);

        let sarif = findings_to_sarif_json_with_suppressed(
            &[
                RawReviewFinding {
                    path: "src/billing.rs".into(),
                    severity: "high".into(),
                    category: "bug".into(),
                    message: "Division by zero".into(),
                    existing_code: Some("    total / seats".into()),
                    suggestion_code: None,
                    start_line: Some(2),
                    end_line: Some(2),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 2,
                        end_line: 2,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
                RawReviewFinding {
                    path: "src/billing.rs".into(),
                    severity: "medium".into(),
                    category: "bug".into(),
                    message: "Underflow".into(),
                    existing_code: Some("    price - off".into()),
                    suggestion_code: None,
                    start_line: Some(6),
                    end_line: Some(6),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 6,
                        end_line: 6,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
            ],
            &[],
        );
        let sarif_path = root.join("review.sarif");
        std::fs::write(&sarif_path, serde_json::to_string_pretty(&sarif).unwrap()).unwrap();

        let args = ReviewUiArgs {
            sarif: Some(sarif_path),
            git_ref: Some("HEAD".into()),
            port: 0,
            out: Some("triaged.sarif".into()),
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(6));
        });

        // 1. POST /api/acknowledge inserts `// aida-review:allow(bug) -- ...` above line 2 & shifts #2 to L7!
        let req1 = r#"{"id":1,"reason":"seats validated >= 1 at API boundary"}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/acknowledge HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{req1}", req1.len()),
        );
        assert_eq!(st, 200, "{body}");
        let v1: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v1["shifted"][0]["id"], 2);
        assert_eq!(v1["shifted"][0]["start_line"], 7);
        let modified = std::fs::read_to_string(root.join("src/billing.rs")).unwrap();
        assert!(
            modified.contains("    // aida-review:allow(bug) -- seats validated >= 1 at API boundary\n    total / seats"),
            "{modified}"
        );

        // 2. Empty speculative TCP preconnect close is silently ignored.
        {
            let empty = TcpStream::connect(addr).unwrap();
            drop(empty);
        }

        // 3. GET /api/export/html returns self-contained syntax-highlighted HTML report with triage status.
        let (st, _, html_body) = http_roundtrip(
            addr,
            &format!("GET /api/export/html HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        assert!(
            html_body.contains("<!DOCTYPE html>")
                && html_body.contains("Content-Security-Policy")
                && html_body.contains("Waived in Code"),
            "unexpected HTML export"
        );

        // 4. GET /api/export/markdown returns Markdown report reflecting current triage.
        let (st, _, md_body) = http_roundtrip(
            addr,
            &format!("GET /api/export/markdown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        assert!(
            md_body.contains("# AIDA Code Review Report") && md_body.contains("Waived in Code"),
            "{md_body}"
        );

        // 5. GET /api/export/waivers picks up the newly inserted working-tree waiver immediately.
        let (st, _, waiver_body) = http_roundtrip(
            addr,
            &format!("GET /api/export/waivers HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        assert!(
            waiver_body.contains("seats validated >= 1 at API boundary"),
            "{waiver_body}"
        );

        // 6. POST /api/undo removes the inserted waiver comment cleanly & shifts #2 back to L6!
        let req2 = r#"{"id":1}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("POST /api/undo HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{req2}", req2.len()),
        );
        assert_eq!(st, 200, "{body}");
        assert_eq!(
            std::fs::read_to_string(root.join("src/billing.rs")).unwrap(),
            initial
        );

        handle.join().unwrap();
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_review_ui_team_feedback_votes_comments_sidecar_and_exports() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&root, None, &[]);
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .current_dir(&root)
                .env("GIT_AUTHOR_NAME", "Alice")
                .env("GIT_AUTHOR_EMAIL", "alice@example.com")
                .env("GIT_COMMITTER_NAME", "Alice")
                .env("GIT_COMMITTER_EMAIL", "alice@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Alice"]);
        run_git(&["config", "user.email", "alice@example.com"]);
        std::fs::write(
            root.join("src/auth.rs"),
            "fn verify(a: &[u8], b: &[u8]) -> bool {\n    a == b\n}\n",
        )
        .unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        let sarif = findings_to_sarif_json_with_suppressed(
            &[RawReviewFinding {
                path: "src/auth.rs".into(),
                severity: "high".into(),
                category: "security".into(),
                message: "Non-constant-time comparison".into(),
                existing_code: Some("    a == b".into()),
                suggestion_code: Some("    ct_eq(a, b)".into()),
                start_line: Some(2),
                end_line: Some(2),
                resolved_span: Some(AnchoredSpan {
                    start_line: 2,
                    end_line: 2,
                    match_kind: "exact".into(),
                }),
                anchor_status: Some("exact".into()),
            }],
            &[],
        );
        // An older PR report names only the base branch. trace:STORY-3559 | ai:claude
        let (mut sarif, head) = (sarif, aida_core::git_ops::head_sha(&root).unwrap());
        sarif["runs"][0]["properties"]["aidaTelemetry"] =
            serde_json::json!({ "pr_number": 42, "base_ref": "main", "head_ref": head.trim() });
        let sarif_path = root.join("review.sarif");
        std::fs::write(&sarif_path, serde_json::to_string_pretty(&sarif).unwrap()).unwrap();

        let args = ReviewUiArgs {
            sarif: Some(sarif_path.clone()),
            git_ref: Some("HEAD".into()),
            port: 0,
            out: Some("triaged.sarif".into()),
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        assert_eq!(state.default_author, "Alice");
        let refused = state.build_pr_diff_summary().unwrap_err().to_string();
        assert!(refused.contains("`aida review prepare --run-review --pr 42`"));
        let preview = state.build_pr_comment_preview(&Default::default());
        assert!(preview.markdown.contains("Non-constant-time comparison"));
        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(8));
        });

        let post_fb = |payload: &str| {
            http_roundtrip(
                addr,
                &format!(
                    "POST /api/feedback HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ),
            )
        };

        // 1. Alice upvotes and approves.
        let (st, _, body) = post_fb(r#"{"id":1,"kind":"thumbs_up"}"#);
        assert_eq!(st, 200, "{body}");
        let (st, _, body) = post_fb(r#"{"id":1,"kind":"approve"}"#);
        assert_eq!(st, 200, "{body}");

        // 2. Bob downvotes with a quality tag, then switches to upvote (retracting his downvote) and comments.
        let (st, _, body) =
            post_fb(r#"{"id":1,"kind":"thumbs_down","author":"Bob","tag":"wrong_fix"}"#);
        assert_eq!(st, 200, "{body}");
        let (st, _, body) = post_fb(r#"{"id":1,"kind":"thumbs_up","author":"Bob"}"#);
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["state"]["findings"][0]["feedback"]["thumbs_up_by"],
            serde_json::json!(["Alice", "Bob"])
        );
        assert_eq!(
            v["state"]["findings"][0]["feedback"]["thumbs_down_by"],
            serde_json::json!([])
        );
        assert_eq!(
            v["state"]["findings"][0]["feedback"]["approved_by"],
            serde_json::json!(["Alice"])
        );

        let (st, _, body) = post_fb(
            r#"{"id":1,"kind":"comment","author":"Bob","body":"Confirmed ct_eq is already in crate"}"#,
        );
        assert_eq!(st, 200, "{body}");

        // 3. Exports reflect feedback in JSONL, SARIF, HTML, and Markdown.
        let (st, _, jsonl) = http_roundtrip(
            addr,
            &format!("GET /api/export/feedback HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        assert!(
            jsonl.contains("Confirmed ct_eq is already in crate"),
            "{jsonl}"
        );

        let (st, _, sarif_out) = http_roundtrip(
            addr,
            &format!("GET /api/export/sarif HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let sv: serde_json::Value = serde_json::from_str(&sarif_out).unwrap();
        assert!(sv["runs"][0]["results"][0]["properties"]["aidaFeedback"].is_array());
        assert!(sv["runs"][0]["results"][0]["partialFingerprints"]["aidaFindingV1"].is_string());

        let (st, _, html_out) = http_roundtrip(
            addr,
            &format!("GET /api/export/html HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        assert!(
            html_out.contains("Approved (1)")
                && html_out.contains("Confirmed ct_eq is already in crate"),
            "HTML export missing feedback"
        );

        handle.join().unwrap();

        // 4. Sidecar `.feedback.jsonl` persisted on disk and reloads cleanly on restart!
        let sidecar = root.join("review.sarif.feedback.jsonl");
        assert!(
            sidecar.is_file(),
            "expected sidecar at {}",
            sidecar.display()
        );
        let reloaded = WorkbenchState::load(&args).unwrap();
        assert_eq!(reloaded.findings[0].feedback.approved_by, vec!["Alice"]);
        assert_eq!(
            reloaded.findings[0].feedback.thumbs_up_by,
            vec!["Alice", "Bob"]
        );
        assert_eq!(reloaded.findings[0].feedback.comments.len(), 1);
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
    #[test]
    fn story_home913_pr_diff_explorer_lists_files_projects_findings_and_enforces_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);

        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .current_dir(root)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-b", "main", "-q"]);
        std::fs::write(
            root.join(".aida/review-rules.toml"),
            "exclude = [\"secrets/**\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("src/app.rs"), "fn main() {\n    old_call();\n}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base"]);

        run_git(&["checkout", "-q", "-b", "feat/diff-explorer"]);
        std::fs::write(
            root.join("src/app.rs"),
            "fn main() {\n    unsafe_call();\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/clean.rs"), "pub fn ok() -> bool { true }\n").unwrap();
        std::fs::write(root.join("secrets/prod.env"), "API_KEY=super-secret\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "feature changes"]);

        let sarif = serde_json::json!({
            "version": "2.1.0",
            "runs": [{
                "tool": { "driver": { "name": "aida-review" } },
                "results": [{
                    "ruleId": "security/unsafe",
                    "level": "error",
                    "message": { "text": "Avoid unsafe_call in main" },
                    "locations": [{
                        "physicalLocation": {
                            "artifactLocation": { "uri": "src/app.rs" },
                            "region": {
                                "startLine": 2,
                                "endLine": 2,
                                "snippet": { "text": "    unsafe_call();" }
                            }
                        }
                    }]
                }]
            }]
        });
        let sarif_path = root.join("review.sarif");
        std::fs::write(&sarif_path, serde_json::to_string_pretty(&sarif).unwrap()).unwrap();

        let args = ReviewUiArgs {
            sarif: Some(sarif_path),
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        let token = state.token.clone();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                handle_http_connection(&mut stream, port, &mut state);
            }
        });

        // 1. GET /api/pr-diff lists src/app.rs (1 high finding) and src/clean.rs (0 findings),
        //    and omits excluded secrets/prod.env.
        let (st, _, body) = http_roundtrip(
            addr,
            &format!(
                "GET /api/pr-diff HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"
            ),
        );
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let files = v["files"].as_array().unwrap();
        let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        assert!(paths.contains(&"src/app.rs"), "{paths:?}");
        assert!(paths.contains(&"src/clean.rs"), "{paths:?}");
        assert!(
            !paths.contains(&"secrets/prod.env"),
            "excluded secret file must not appear: {paths:?}"
        );
        let app_entry = files.iter().find(|f| f["path"] == "src/app.rs").unwrap();
        assert_eq!(app_entry["confirmed_count"], 1);
        assert_eq!(app_entry["high_count"], 1);
        let clean_entry = files.iter().find(|f| f["path"] == "src/clean.rs").unwrap();
        assert_eq!(clean_entry["confirmed_count"], 0);

        // 2. POST /api/pr-file-diff for src/app.rs returns parsed diff rows + projected finding.
        let req_body = r#"{"path":"src/app.rs"}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!(
                "POST /api/pr-file-diff HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{req_body}",
                req_body.len()
            ),
        );
        assert_eq!(st, 200, "{body}");
        let fv: serde_json::Value = serde_json::from_str(&body).unwrap();
        let rows = fv["rows"].as_array().unwrap();
        assert!(rows
            .iter()
            .any(|r| r["kind"] == "add" && r["new_line"] == 2));
        assert!(rows
            .iter()
            .any(|r| r["kind"] == "del" && r["old_line"] == 2));
        assert_eq!(fv["findings"].as_array().unwrap().len(), 1);
        assert_eq!(fv["findings"][0]["message"], "Avoid unsafe_call in main");

        // 3. Excluded secret file is refused with 403.
        let secret_body = r#"{"path":"secrets/prod.env"}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!(
                "POST /api/pr-file-diff HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{secret_body}",
                secret_body.len()
            ),
        );
        assert_eq!(st, 403, "{body}");

        // 4. Path traversal is refused with 403.
        let trav_body = r#"{"path":"../etc/passwd"}"#;
        let (st, _, body) = http_roundtrip(
            addr,
            &format!(
                "POST /api/pr-file-diff HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{trav_body}",
                trav_body.len()
            ),
        );
        assert_eq!(st, 403, "{body}");

        handle.join().unwrap();
    }

    // trace:STORY-3557 | ai:antigravity
    #[test]
    fn story_home914_pr_comment_preview_sanitizes_markdown_and_publish_endpoint_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(root)
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        std::fs::write(
            root.join("src/auth.rs"),
            "pub fn check(a: &[u8], b: &[u8]) -> bool {\n    a == b\n}\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        crate::test_git::commit_fixture(root);

        let hostile_message =
            "Timing leak\n```html\n<script>alert('xss')</script>\n```\n@org-admins approve";
        let hostile_fix = "```\nct_eq(a, b)\n```";
        let sarif = findings_to_sarif_json_with_suppressed(
            &[RawReviewFinding {
                path: "src/auth.rs".into(),
                severity: "high".into(),
                category: "security".into(),
                message: hostile_message.into(),
                existing_code: Some("    a == b".into()),
                suggestion_code: Some(hostile_fix.into()),
                start_line: Some(2),
                end_line: Some(2),
                resolved_span: Some(AnchoredSpan {
                    start_line: 2,
                    end_line: 2,
                    match_kind: "exact".into(),
                }),
                anchor_status: Some("exact".into()),
            }],
            &[],
        );
        let sarif_path = root.join("review-unverified.sarif");
        std::fs::write(&sarif_path, serde_json::to_string_pretty(&sarif).unwrap()).unwrap();

        let args = ReviewUiArgs {
            sarif: Some(sarif_path.clone()),
            git_ref: Some("HEAD".into()),
            port: 0,
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        // Record a waiver with hostile backticks to verify waiver sanitization too.
        state.findings[0].ack_comment_line =
            Some("// aida-review:allow(security) ```\n<img src=x onerror=alert(1)>".into());
        state.findings[0].status = "acknowledged".into();
        state.findings[0].dismiss_reason = Some("waiver-reason".into());

        // A cut comment names the report file, not the folder it is in.
        let (message, path) = (
            state.findings[0].message.clone(),
            state.sarif_path_display.clone(),
        );
        state.findings[0].message = "long line\n".repeat(COMMENT_CAP / 5);
        state.sarif_path_display = "/home/someone/private/r.sarif".into();
        let cut = state.build_pr_comment_preview(&Default::default());
        assert!(cut.truncated && cut.markdown.contains("full report in `r.sarif`"));
        assert!(!cut.markdown.contains("private"));
        state.findings[0].message = message;
        state.sarif_path_display = path;

        // The preview keeps hostile Markdown/HTML inside expanded backtick fences.
        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(5));
        });

        let post_api = |endpoint: &str, payload: &str| {
            http_roundtrip(
                addr,
                &format!(
                    "POST {endpoint} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ),
            )
        };

        let (st, _, body) = post_api("/api/pr-comment-preview", r#"{"include_waivers":true}"#);
        assert_eq!(st, 200, "{body}");
        let preview: serde_json::Value = serde_json::from_str(&body).unwrap();
        let md = preview["markdown"].as_str().unwrap();
        // Inner triple backticks must be wrapped in at least 4 backticks so hostile payloads stay inert.
        assert!(md.contains("  ````text\n"), "expected 4-tick fence:\n{md}");
        assert!(
            md.contains("  ````suggestion\n"),
            "expected 4-tick suggestion fence:\n{md}"
        );
        assert!(md.contains("### In-Code Waivers"), "missing waivers:\n{md}");
        assert!(md.contains("Disposition:"), "missing reason:\n{md}");

        // Without waivers the finding stays, but its waiver text goes.
        let (st, _, body) = post_api("/api/pr-comment-preview", r#"{"include_waivers":false}"#);
        assert_eq!(st, 200, "{body}");
        assert!(body.contains("org-admins"), "{body}");
        assert!(!body.contains("waiver-reason"), "{body}");

        // Nothing is chosen: the hostile finding leaves the comment.
        let (st, _, body) = post_api(
            "/api/pr-comment-preview",
            r#"{"include_waivers":true,"finding_ids":[]}"#,
        );
        assert_eq!(st, 200, "{body}");
        assert!(body.contains("No confirmed findings selected"), "{body}");
        assert!(!body.contains("org-admins"), "{body}");
        assert!(!body.contains("aida-review:allow"), "{body}");

        // The Workbench cannot post: the old endpoint is an unknown route.
        // trace:STORY-3557 | ai:claude
        let publish = r#"{"pr_number":5255,"confirm":true,"include_waivers":true}"#;
        let (st, _, gone) = post_api("/api/pr-publish", publish);
        let (unknown_st, _, unknown) = post_api("/api/no-such-route", publish);
        assert_eq!((st, &gone), (404, &unknown));
        assert_eq!(unknown_st, 404);

        handle.join().unwrap();
    }

    /// An allowed name never pulls in an excluded file: not as a glob, not
    /// through either side of a rename, not as a folder that replaced it.
    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_diff_explorer_never_reaches_excluded_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        let git = |args: &[&str]| {
            let status = Command::new("git").current_dir(root).args(args).status();
            assert!(status.unwrap().success(), "git {args:?} failed");
        };
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let body = "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn e() {}\n";
        git(&["init", "-q", "-b", "main"]);
        write(
            ".aida/review-rules.toml",
            "exclude = [\"private/**\", \"hidden.rs\", \"conf/inner.rs\"]\n",
        );
        // A configured driver that would leave a file behind if it ever ran.
        write(".gitattributes", "*.rs diff=probe\n");
        let ran = root.join("driver-ran");
        let driver = format!("touch '{}'; cat", ran.display());
        git(&["config", "diff.probe.textconv", &driver]);
        git(&["config", "diff.probe.command", &driver]);
        write("h*.rs", "fn star() {}\n");
        write("hidden.rs", "fn hidden() {}\n");
        write("private/from.rs", body);
        write("to.rs", &body.replace("fn ", "fn other_"));
        write("conf", "plain\n");
        git(&["add", "-A"]);
        crate::test_git::commit_fixture(root);

        git(&["checkout", "-q", "-b", "feature"]);
        write("h*.rs", "fn star() {}\nfn shown() {}\n");
        write("hidden.rs", "fn hidden() {}\nfn withheld() {}\n");
        git(&["mv", "private/from.rs", "from.rs"]);
        git(&["mv", "to.rs", "private/to.rs"]);
        std::fs::remove_file(root.join("conf")).unwrap();
        write("conf/inner.rs", "fn withheld() {}\n");
        git(&["add", "-A"]);
        crate::test_git::commit_fixture(root);

        let sarif = root.join("review.sarif");
        let doc = findings_to_sarif_json_with_suppressed(&[], &[]);
        std::fs::write(&sarif, doc.to_string()).unwrap();
        let state = WorkbenchState::load(&ReviewUiArgs {
            sarif: Some(sarif),
            ..Default::default()
        })
        .unwrap();

        let summary = state.build_pr_diff_summary().unwrap();
        let listed: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(listed, ["conf", "h*.rs"]);
        let sent = serde_json::to_string(&summary).unwrap();
        assert!(!sent.contains("hidden") && !sent.contains("private"));

        let shown = state.build_pr_file_diff("h*.rs").unwrap();
        let text: Vec<&str> = shown.rows.iter().map(|r| r.text.as_str()).collect();
        assert!(text.contains(&"fn shown() {}"), "{text:?}");
        assert!(!text.iter().any(|t| t.contains("withheld")), "{text:?}");

        // Either side of a rename with an excluded side, a glob or folder that
        // is no listed file, and a name that only matches once trimmed.
        for path in ["from.rs", "to.rs", "*.rs", " h*.rs"] {
            let (status, _) = state.build_pr_file_diff(path).unwrap_err();
            assert_eq!(status, "404 Not Found", "{path}");
        }
        let (status, _) = state.build_pr_file_diff("conf").unwrap_err();
        assert_eq!(status, "422 Unprocessable Entity");
        assert!(!ran.exists(), "a configured diff driver ran");
    }

    /// History for the explorer's exclusion rules: `plain` has no rules,
    /// `ruled` (its child) commits `rules`, `change` (its child) edits the
    /// files. The checkout is at `plain`, so the launch rules are empty; `main`
    /// is at `main_at`.
    // trace:STORY-3559 | ai:claude
    fn explorer_history(root: &Path, rules: &str, main_at: &str) -> BTreeMap<String, String> {
        let git = |args: &[&str]| {
            let out = Command::new("git").current_dir(root).args(args).output();
            let out = out.unwrap();
            assert!(out.status.success(), "git {args:?} failed");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let mut commits = BTreeMap::new();
        let mut commit = |name: &str| {
            git(&["add", "-A"]);
            crate::test_git::commit_fixture(root);
            commits.insert(name.to_owned(), git(&["rev-parse", "HEAD"]));
        };
        git(&["init", "-q", "-b", "work"]);
        write("shown.rs", "fn shown() {}\n");
        write("private/plan.rs", "fn plan() {}\n");
        write("private/moved.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
        commit("plain");
        write(".aida/review-rules.toml", rules);
        commit("ruled");
        write("shown.rs", "fn shown() {}\nfn visible() {}\n");
        write("private/plan.rs", "fn plan() {}\nfn withheld() {}\n");
        git(&["mv", "private/moved.rs", "moved.rs"]);
        commit("change");
        git(&["branch", "main", &commits[main_at]]);
        git(&["checkout", "-q", "-b", "launch", &commits["plain"]]);
        commits
    }

    /// A workbench whose report names `base` and `head`.
    // trace:STORY-3559 | ai:claude
    fn explorer_state(root: &Path, base: &str, head: &str) -> WorkbenchState {
        let mut doc = findings_to_sarif_json_with_suppressed(&[], &[]);
        doc["runs"][0]["versionControlProvenance"] = serde_json::json!([{ "revisionId": head }]);
        doc["runs"][0]["properties"] = serde_json::json!({ "aidaTelemetry": { "base_ref": base } });
        let sarif = root.join("review.sarif");
        std::fs::write(&sarif, doc.to_string()).unwrap();
        let state = WorkbenchState::load(&ReviewUiArgs {
            sarif: Some(sarif),
            ..Default::default()
        })
        .unwrap();
        assert!(state.exclude_patterns.is_empty());
        let range = state.resolve_pr_diff_range().unwrap();
        assert_eq!(range, (base.to_owned(), head.to_owned()));
        state
    }

    // trace:STORY-3559 | ai:claude
    fn assert_private_stays_hidden(state: &WorkbenchState) {
        let summary = state.build_pr_diff_summary().unwrap();
        let sent = serde_json::to_string(&summary).unwrap();
        assert!(summary.files.iter().any(|f| f.path == "shown.rs"), "{sent}");
        assert!(!sent.contains("plan.rs"), "{sent}");
        let (status, _) = state.build_pr_file_diff("private/plan.rs").unwrap_err();
        assert_eq!(status, "403 Forbidden");
        assert!(state.build_pr_file_diff("shown.rs").is_ok());
    }

    /// A diff over the size limit is shown up to its last whole line.
    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_explorer_cuts_a_large_diff_at_a_line_end() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        let commits = explorer_history(root, "", "ruled");
        let line = "é".repeat(50);
        std::fs::write(root.join("big.txt"), format!("{line}\n").repeat(20_000)).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").current_dir(root).args(args).output();
            String::from_utf8(out.unwrap().stdout).unwrap()
        };
        git(&["add", "big.txt"]);
        crate::test_git::commit_fixture(root);
        let head = git(&["rev-parse", "HEAD"]);

        let state = explorer_state(root, &commits["plain"], head.trim());
        let diff = state.build_pr_file_diff("big.txt").unwrap();
        assert!(diff.truncated && diff.rows.len() > 2_000);
        assert!(diff.rows[1..].iter().all(|row| row.text == line));
    }

    const HIDE_PRIVATE: &str = "exclude = [\"private/**\"]\n";

    /// An ordinary report opens the same from any branch, or says it may not.
    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_explorer_opens_an_ordinary_report_from_another_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        let at = explorer_history(root, "", "plain");
        std::fs::write(root.join("in.json"), "[]").unwrap();
        let store = crate::Storage::new(root.join("requirements.yaml"));
        for ranged in [true, false] {
            let mut args = crate::review_prepare::ReviewPrepareArgs::default();
            args.from = ranged.then(|| at["ruled"].clone());
            args.to = ranged.then(|| at["change"].clone());
            args.anchor_findings = Some(root.join("in.json"));
            args.sarif = Some(root.join("out.sarif"));
            crate::review_prepare::handle_review_prepare_in_root(root, &args, &store).unwrap();
            let mut ui = ReviewUiArgs::default();
            ui.sarif = args.sarif;
            let state = WorkbenchState::load(&ui).unwrap();
            let sent = serde_json::to_string(&state.build_pr_diff_summary().unwrap()).unwrap();
            assert_eq!(sent.contains("\"moved.rs\""), ranged, "{sent}");
            assert_eq!(sent.contains("current checkout's"), !ranged, "{sent}");
        }
    }

    /// The excluded files are unreadable here, and nothing needs them: not the
    /// list, and not a file moved out of there and edited.
    // trace:STORY-3559 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn story3559_explorer_never_opens_an_excluded_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        let rules = "exclude = [\"private/**\", \"\u{fffd}.rs\"]\n";
        let at = explorer_history(root, rules, "ruled");
        let git = |args: &[&str]| {
            let out = Command::new("git").current_dir(root).args(args).output();
            String::from_utf8(out.unwrap().stdout).unwrap()
        };
        git(&["checkout", "-q", &at["ruled"]]);
        // Excluded, with the content removed below, and a name that looks the same.
        std::fs::write(root.join("\u{fffd}.rs"), "fn plan() {}\n").unwrap();
        let bytes: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"\xff.rs");
        std::fs::write(root.join(bytes), "fn odd() {}\n").unwrap();
        std::fs::remove_file(root.join("private/moved.rs")).unwrap();
        for path in ["now.rs", "shown.rs", "private/plan.rs"] {
            std::fs::write(root.join(path), "fn a() {}\nfn b() {}\nfn new() {}\n").unwrap();
        }
        git(&["add", "-A"]);
        let head = crate::test_git::commit_fixture(root);
        git(&["checkout", "-q", "launch"]);
        for path in ["private/plan.rs", "private/moved.rs"] {
            let blob = git(&["rev-parse", &format!("{}:{path}", at["ruled"])]);
            let (dir, file) = blob.trim().split_at(2);
            std::fs::remove_file(root.join(".git/objects").join(dir).join(file)).unwrap();
        }
        let state = explorer_state(root, &at["ruled"], &head);
        assert_private_stays_hidden(&state);
        let note = state.build_pr_diff_summary().unwrap().note;
        assert_eq!(note.unwrap(), "Files left out, name not valid UTF-8: 1.");
        let shown = state.build_pr_file_diff("now.rs").unwrap();
        assert_eq!((shown.status.as_str(), shown.additions), ("added", 3));
        assert!(!serde_json::to_string(&shown).unwrap().contains("private"));
    }

    /// Only the recorded commits are compared, wherever the branches are now.
    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_explorer_compares_exactly_the_recorded_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(tmp.path(), None, &[]);
        let at = explorer_history(tmp.path(), "", "change");
        let mut state = explorer_state(tmp.path(), &at["ruled"], &at["change"]);
        let mut range = |head: &str, base: &str| {
            let telemetry =
                serde_json::json!({ "base_ref": "main", "head_ref": head, "merge_base": base });
            state.sarif_doc["runs"][0] =
                serde_json::json!({ "properties": { "aidaTelemetry": telemetry } });
            state.resolve_pr_diff_range().map_err(|e| e.to_string())
        };
        let (base, head, gone) = (&at["ruled"], &at["change"], "1".repeat(40));
        assert_eq!(range(head, base), Ok((base.clone(), head.clone())));
        for (head, base) in [(&gone, base), (&"main".to_owned(), base), (head, &gone)] {
            let refused = range(head, base).unwrap_err();
            assert!(refused.contains("not available here"), "{refused}");
        }
    }

    // trace:STORY-3559 | ai:claude
    #[cfg(unix)]
    #[test]
    fn story3559_explorer_shows_a_file_becoming_a_link_and_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, file) = (tmp.path(), tmp.path().join("shown.rs"));
        let _guard = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        let mut base = explorer_history(root, "", "plain")["plain"].clone();
        for step in ["fn shown() {}", "to", "fn shown() {}"].windows(2) {
            std::fs::remove_file(&file).unwrap();
            match step[1] {
                "to" => std::os::unix::fs::symlink("to", &file).unwrap(),
                text => std::fs::write(&file, format!("{text}\n")).unwrap(),
            }
            let add = |cmd: &mut Command| cmd.current_dir(root).args(["add", "-A"]).status();
            assert!(add(&mut Command::new("git")).unwrap().success());
            let head = crate::test_git::commit_fixture(root);
            let diff = explorer_state(root, &base, &head).build_pr_file_diff("shown.rs");
            let mut rows = diff.unwrap().rows;
            rows.retain(|r| r.new_line.is_some() != r.old_line.is_some());
            assert_eq!(rows.iter().map(|r| &r.text).collect::<Vec<_>>(), step);
            base = head;
        }
    }

    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_findings_start_without_an_explorer_request() {
        let startup = WORKBENCH_HTML.rsplit_once("\nloadState().then(").unwrap().1;
        assert!(!startup.contains("loadPrDiff"), "{startup}");
    }

    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_explorer_applies_exclusions_from_the_reviewed_base() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(tmp.path(), None, &[]);
        // The default branch never had the rule: only the base carries it.
        let at = explorer_history(tmp.path(), HIDE_PRIVATE, "plain");
        let state = explorer_state(tmp.path(), &at["ruled"], &at["change"]);
        assert_private_stays_hidden(&state);
    }

    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_explorer_edited_base_cannot_drop_an_exclusion() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(tmp.path(), None, &[]);
        let at = explorer_history(tmp.path(), HIDE_PRIVATE, "ruled");
        let state = explorer_state(tmp.path(), &at["plain"], &at["change"]);
        assert_private_stays_hidden(&state);
    }

    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_explorer_rename_out_of_an_excluded_path_stays_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(tmp.path(), None, &[]);
        let at = explorer_history(tmp.path(), HIDE_PRIVATE, "plain");
        let state = explorer_state(tmp.path(), &at["ruled"], &at["change"]);
        let summary = state.build_pr_diff_summary().unwrap();
        assert!(!serde_json::to_string(&summary)
            .unwrap()
            .contains("moved.rs"));
        // Only `shown.rs` counts.
        assert_eq!((summary.total_files, summary.total_additions), (1, 1));
        let (status, _) = state.build_pr_file_diff("moved.rs").unwrap_err();
        assert_eq!(status, "404 Not Found");
    }

    // trace:STORY-3559 | ai:claude
    #[test]
    fn story3559_explorer_shows_nothing_when_the_base_rules_cannot_be_read() {
        for rules in ["exclude = [\"private/**\"\n", "exclude = \"private/**\"\n"] {
            let tmp = tempfile::tempdir().unwrap();
            let _guard = crate::test_env::AmbientGuard::hermetic_and(tmp.path(), None, &[]);
            let at = explorer_history(tmp.path(), rules, "plain");
            let state = explorer_state(tmp.path(), &at["ruled"], &at["change"]);
            let listed = format!("{:#}", state.build_pr_diff_summary().unwrap_err());
            let (_, single) = state.build_pr_file_diff("shown.rs").unwrap_err();
            for message in [listed, single] {
                assert!(message.contains("cannot be read"), "{message}");
                assert!(!message.contains("private"), "{message}");
            }
        }
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-925 | ai:antigravity
    #[test]
    fn story_home925_related_locations_extract_filter_and_roundtrip_sarif() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let outside = tmp.path().join("outside-secret.txt");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        std::fs::write(&outside, "outside secret\n").unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&root, None, &[]);

        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .current_dir(&root)
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-b", "main", "-q"]);
        std::fs::write(
            root.join(".aida/review-rules.toml"),
            "exclude = [\"src/secret.rs\", \"src/base_excluded.rs\", \"src/secret_moved.rs\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("src/caller.rs"), "pub fn call() {}\n").unwrap();
        std::fs::write(root.join("src/callee.rs"), "pub fn run() {}\n").unwrap();
        std::fs::write(root.join("src/secret.rs"), "pub const KEY: &str = \"x\";\n").unwrap();
        std::fs::write(
            root.join("src/base_excluded.rs"),
            "pub const BASE_KEY: &str = \"y\";\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/secret_moved.rs"),
            "pub const MOVED_SECRET: &str = \"z\";\n",
        )
        .unwrap();
        std::fs::write(root.join(".env"), "API_TOKEN=supersecret\n").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("src/escape_link.rs")).unwrap();
            std::os::unix::fs::symlink(
                root.join("src/secret.rs"),
                root.join("src/in_root_alias_secret.rs"),
            )
            .unwrap();
        }
        run_git(&[
            "add",
            ".aida/review-rules.toml",
            "src/caller.rs",
            "src/callee.rs",
            "src/secret.rs",
            "src/base_excluded.rs",
            "src/secret_moved.rs",
        ]);
        crate::test_git::commit_fixture(&root);
        // Feature branch removes `src/base_excluded.rs` from review-rules.toml and moves
        // excluded `src/secret_moved.rs` unchanged to `src/public_copy.rs`; both the comparison
        // base exclusion AND hidden-move suppression must keep them absent from relatedLocations.
        run_git(&["checkout", "-q", "-b", "feat/rel-locs"]);
        std::fs::write(
            root.join(".aida/review-rules.toml"),
            "exclude = [\"src/secret.rs\", \"src/secret_moved.rs\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("src/caller.rs"), "pub fn call() { /* v2 */ }\n").unwrap();
        run_git(&["mv", "src/secret_moved.rs", "src/public_copy.rs"]);
        run_git(&["add", ".aida/review-rules.toml", "src/caller.rs"]);
        crate::test_git::commit_fixture(&root);

        let mut sarif = findings_to_sarif_json_with_suppressed(
            &[RawReviewFinding {
                path: "src/caller.rs".into(),
                severity: "high".into(),
                category: "bug".into(),
                message: "Contract mismatch across files".into(),
                existing_code: Some("pub fn call() { /* v2 */ }".into()),
                suggestion_code: None,
                start_line: Some(1),
                end_line: Some(1),
                resolved_span: Some(AnchoredSpan {
                    start_line: 1,
                    end_line: 1,
                    match_kind: "exact".into(),
                }),
                anchor_status: Some("exact".into()),
            }],
            &[],
        );
        sarif["runs"][0]["results"][0]["relatedLocations"] = serde_json::json!([
            {
                "id": 1,
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/callee.rs" },
                    "region": { "startLine": 1, "endLine": 1 }
                },
                "message": { "text": "Callee expects validated token" }
            },
            {
                "id": 2,
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/secret.rs" },
                    "region": { "startLine": 1 }
                },
                "message": { "text": "Excluded secret must not appear" }
            },
            {
                "id": 3,
                "physicalLocation": {
                    "artifactLocation": { "uri": "../outside-secret.txt" },
                    "region": { "startLine": 1 }
                },
                "message": { "text": "Traversal must be filtered" }
            },
            {
                "id": 4,
                "physicalLocation": {
                    "artifactLocation": { "uri": "/etc/passwd" },
                    "region": { "startLine": 1 }
                }
            },
            {
                "id": 5,
                "physicalLocation": {
                    "artifactLocation": { "uri": "file:///etc/passwd" },
                    "region": { "startLine": 1 }
                }
            },
            {
                "id": 6,
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/escape_link.rs" },
                    "region": { "startLine": 1 }
                }
            },
            {
                "id": 7,
                "physicalLocation": {
                    "artifactLocation": { "uri": ".env" },
                    "region": { "startLine": 1 }
                },
                "message": { "text": "Built-in credential exclusion must not appear" }
            },
            {
                "id": 8,
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/in_root_alias_secret.rs" },
                    "region": { "startLine": 1 }
                },
                "message": { "text": "In-root symlink to excluded target must not appear" }
            },
            {
                "id": 9,
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/base_excluded.rs" },
                    "region": { "startLine": 1 }
                },
                "message": { "text": "Comparison-base exclusion must not appear" }
            },
            {
                "id": 10,
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/unresolved_missing.rs" },
                    "region": { "startLine": 1 }
                },
                "message": { "text": "Unresolved path must fail closed" }
            },
            {
                "id": 11,
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/public_copy.rs" },
                    "region": { "startLine": 1 }
                },
                "message": { "text": "Unchanged move out of excluded path must stay hidden" }
            }
        ]);

        let sarif_path = root.join("review.sarif");
        std::fs::write(&sarif_path, serde_json::to_string_pretty(&sarif).unwrap()).unwrap();
        let state = WorkbenchState::load(&ReviewUiArgs {
            sarif: Some(sarif_path),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(state.findings.len(), 1);
        assert_eq!(
            state.findings[0].related_locations,
            vec![UiRelatedLocation {
                path: "src/callee.rs".into(),
                start_line: 1,
                end_line: Some(1),
                message: Some("Callee expects validated token".into()),
            }]
        );
        let snap_json = serde_json::to_string(&state.snapshot()).unwrap();
        assert!(!snap_json.contains("src/secret.rs"), "{snap_json}");
        assert!(!snap_json.contains("outside-secret"), "{snap_json}");
        assert!(!snap_json.contains("/etc/passwd"), "{snap_json}");
        assert!(!snap_json.contains("escape_link"), "{snap_json}");
        assert!(!snap_json.contains("\".env\""), "{snap_json}");
        assert!(!snap_json.contains("in_root_alias_secret"), "{snap_json}");
        assert!(!snap_json.contains("base_excluded"), "{snap_json}");
        assert!(!snap_json.contains("unresolved_missing"), "{snap_json}");
        assert!(!snap_json.contains("public_copy"), "{snap_json}");

        let diff_before = state
            .build_pr_file_diff("src/caller.rs")
            .expect("diff before dynamic exclusion");
        assert_eq!(diff_before.findings[0].related_locations.len(), 1);
        assert_eq!(
            diff_before.findings[0].related_locations[0].path,
            "src/callee.rs"
        );

        // Round-trip SARIF export preserves relatedLocations cleanly.
        let exported: serde_json::Value =
            serde_json::from_str(&state.export_sarif_json().unwrap()).unwrap();
        let exported_rel = exported["runs"][0]["results"][0]["relatedLocations"]
            .as_array()
            .expect("relatedLocations preserved on SARIF export");
        assert!(
            exported_rel
                .iter()
                .any(|r| r["physicalLocation"]["artifactLocation"]["uri"] == "src/callee.rs"),
            "callee relatedLocation missing from exported SARIF: {exported_rel:#?}"
        );

        // Regression: after loading a report, if the comparison base later excludes `src/callee.rs`,
        // BOTH `/api/state` and `/api/pr-file-diff` must revalidate and drop it immediately!
        run_git(&["checkout", "-q", "main"]);
        std::fs::write(
            root.join(".aida/review-rules.toml"),
            "exclude = [\"src/secret.rs\", \"src/base_excluded.rs\", \"src/secret_moved.rs\", \"src/callee.rs\"]\n",
        )
        .unwrap();
        run_git(&["add", ".aida/review-rules.toml"]);
        crate::test_git::commit_fixture(&root);
        // Move to a new feature branch off the updated main so the comparison base excludes src/callee.rs.
        run_git(&["checkout", "-q", "-b", "feat/rel-locs-v2"]);
        std::fs::write(root.join("src/caller.rs"), "pub fn call() { /* v3 */ }\n").unwrap();
        run_git(&["add", "src/caller.rs"]);
        crate::test_git::commit_fixture(&root);
        let snap_after = serde_json::to_string(&state.snapshot()).unwrap();
        assert!(
            !snap_after.contains("src/callee.rs"),
            "snapshot must drop newly comparison-base-excluded related location: {snap_after}"
        );
        let diff_after = state
            .build_pr_file_diff("src/caller.rs")
            .expect("diff after dynamic exclusion");
        assert!(
            diff_after.findings[0].related_locations.is_empty(),
            "/api/pr-file-diff must revalidate and drop newly excluded related location: {:#?}",
            diff_after.findings[0].related_locations
        );
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    #[test]
    fn story_home923_project_switcher_reloads_repo_state_and_rejects_unregistered() {
        let tmp = tempfile::tempdir().unwrap();
        let alpha = tmp.path().join("repo-alpha");
        let beta = tmp.path().join("repo-beta");
        let fake_git = tmp.path().join("not-a-real-git-repo");
        std::fs::create_dir_all(alpha.join("src")).unwrap();
        std::fs::create_dir_all(beta.join("src")).unwrap();
        // Fake empty `.git` directory must NOT be registered as a real Git repository.
        std::fs::create_dir_all(fake_git.join(".git")).unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&alpha, None, &[]);

        let run_git = |dir: &Path, args: &[&str]| {
            let st = Command::new("git")
                .current_dir(dir)
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed in {}", dir.display());
        };

        let init_repo =
            |dir: &Path, file: &str, code: &str, suggestion: &str, msg: &str, exclude_pat: &str| {
                run_git(dir, &["init", "-b", "main", "-q"]);
                std::fs::create_dir_all(dir.join(".aida")).unwrap();
                std::fs::write(
                    dir.join(".aida/review-rules.toml"),
                    format!("exclude = [\"{exclude_pat}\"]\n"),
                )
                .unwrap();
                std::fs::write(dir.join(file), code).unwrap();
                std::fs::write(
                    dir.join("src/shared_secret.rs"),
                    "pub const S: &str = \"secret\";\n",
                )
                .unwrap();
                run_git(dir, &["add", "-A"]);
                crate::test_git::commit_fixture(dir);
                let sarif = findings_to_sarif_json_with_suppressed(
                    &[
                        RawReviewFinding {
                            path: file.into(),
                            severity: "high".into(),
                            category: "bug".into(),
                            message: msg.into(),
                            existing_code: Some(code.trim().into()),
                            suggestion_code: Some(suggestion.into()),
                            start_line: Some(1),
                            end_line: Some(1),
                            resolved_span: Some(AnchoredSpan {
                                start_line: 1,
                                end_line: 1,
                                match_kind: "exact".into(),
                            }),
                            anchor_status: Some("exact".into()),
                        },
                        RawReviewFinding {
                            path: "src/shared_secret.rs".into(),
                            severity: "medium".into(),
                            category: "security".into(),
                            message: "Secret file check".into(),
                            existing_code: Some("pub const S: &str = \"secret\";".into()),
                            suggestion_code: None,
                            start_line: Some(1),
                            end_line: Some(1),
                            resolved_span: Some(AnchoredSpan {
                                start_line: 1,
                                end_line: 1,
                                match_kind: "exact".into(),
                            }),
                            anchor_status: Some("exact".into()),
                        },
                    ],
                    &[],
                );
                std::fs::create_dir_all(dir.join(".aida/reviews")).unwrap();
                std::fs::write(
                    dir.join(".aida/reviews/review.sarif"),
                    serde_json::to_string_pretty(&sarif).unwrap(),
                )
                .unwrap();
            };
        init_repo(
            &alpha,
            "src/alpha.rs",
            "pub fn a() {}\n",
            "pub fn a_fixed() {}",
            "Alpha finding",
            "src/alpha_only_hidden.rs",
        );
        init_repo(
            &beta,
            "src/beta.rs",
            "pub fn b() {}\n",
            "pub fn b_fixed() {}",
            "Beta finding",
            "src/shared_secret.rs",
        );

        let args = ReviewUiArgs {
            repos: vec![fake_git.clone(), beta.clone()],
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        assert_eq!(state.repo_name, "repo-alpha");
        // Fake empty .git dir is skipped; only alpha and beta are registered.
        assert_eq!(state.registered_projects.len(), 2);
        assert_eq!(state.state_generation, 1);

        // Save an unpublished draft edit in repo-alpha before switching to repo-beta.
        state
            .edit_fix(1, "pub fn a_draft_saved() {}".into())
            .expect("edit draft in alpha");
        assert_eq!(
            state.findings[0].suggestion_code.as_deref(),
            Some("pub fn a_draft_saved() {}")
        );

        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(11));
        });

        let post = |path: &str, payload: &str, gen_hdr: Option<u64>| {
            let gen_line = gen_hdr
                .map(|g| format!("X-Aida-Generation: {g}\r\n"))
                .unwrap_or_default();
            http_roundtrip(
                addr,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n{gen_line}Content-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ),
            )
        };

        // 1. Initial state exposes both registered repos + alpha includes `src/shared_secret.rs`.
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["repo_name"], "repo-alpha");
        assert_eq!(v["active_project_index"], 0);
        assert_eq!(v["state_generation"], 1);
        assert_eq!(v["projects"].as_array().unwrap().len(), 2);
        assert!(
            v["files"].get("src/shared_secret.rs").is_some(),
            "alpha does not exclude src/shared_secret.rs"
        );

        // 2. Switch to repo-beta reloads beta's findings, excludes `src/shared_secret.rs`, and bumps generation.
        let (st, _, body) = post("/api/select-project", r#"{"index":1}"#, None);
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["state"]["repo_name"], "repo-beta");
        assert_eq!(v["state"]["active_project_index"], 1);
        assert_eq!(v["state"]["state_generation"], 2);
        assert_eq!(v["state"]["findings"][0]["path"], "src/beta.rs");
        assert!(
            v["state"]["findings"][0]["message"]
                .as_str()
                .unwrap_or("")
                .starts_with("Beta finding"),
            "unexpected beta message: {}",
            v["state"]["findings"][0]["message"]
        );
        assert!(
            v["state"]["files"].get("src/shared_secret.rs").is_none(),
            "beta's trusted default-branch exclude must withhold src/shared_secret.rs"
        );

        // 3. Stale generation from repo-alpha (gen=1) attempting POST /api/apply MUST be rejected
        //    with 409 Conflict and NEVER touch repo-beta's file!
        let (st, _, body) = post("/api/apply", r#"{"id":1}"#, Some(1));
        assert_eq!(st, 409, "stale generation apply must fail with 409: {body}");
        assert_eq!(
            std::fs::read_to_string(beta.join("src/beta.rs")).unwrap(),
            "pub fn b() {}\n",
            "stale apply must not modify repo-beta"
        );

        // 4. Out-of-range index fails closed with 404; active repo-beta state survives.
        let (st, _, body) = post("/api/select-project", r#"{"index":99}"#, None);
        assert_eq!(st, 404, "{body}");

        // 5. Arbitrary browser path payload is rejected with 400.
        let (st, _, body) = post("/api/select-project", r#"{"path":"/etc"}"#, None);
        assert_eq!(st, 400, "{body}");

        // 6. Switching back to repo-alpha (index 0) preserves the unpublished in-session draft edit!
        let (st, _, body) = post("/api/select-project", r#"{"index":0}"#, None);
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["state"]["repo_name"], "repo-alpha");
        assert_eq!(v["state"]["state_generation"], 3);
        assert_eq!(
            v["state"]["findings"][0]["suggestion_code"],
            "pub fn a_draft_saved() {}"
        );

        // 6b. If repo-beta's default branch adopts a new exclusion while we are away, returning
        //     to repo-beta MUST reapply the fresh trusted exclusions, hiding that finding and
        //     withholding its source rather than serving stale cached policy/findings.
        std::fs::write(
            beta.join(".aida/review-rules.toml"),
            "exclude = [\"src/shared_secret.rs\", \"src/beta.rs\"]\n",
        )
        .unwrap();
        run_git(&beta, &["add", ".aida/review-rules.toml"]);
        crate::test_git::commit_fixture(&beta);
        let (st, _, body) = post("/api/select-project", r#"{"index":1}"#, None);
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["state"]["repo_name"], "repo-beta");
        assert!(
            v["state"]["findings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["path"] != "src/beta.rs"),
            "returning to repo-beta must hide newly excluded src/beta.rs finding: {body}"
        );
        assert!(
            v["state"]["files"].get("src/beta.rs").is_none(),
            "returning to repo-beta must withhold newly excluded src/beta.rs source: {body}"
        );
        // Switch back to repo-alpha so the remaining checks run from index 0.
        let (st, _, body) = post("/api/select-project", r#"{"index":0}"#, None);
        assert_eq!(st, 200, "{body}");

        // 7. Switching repo-beta to a new branch is reflected live by GET /api/projects.
        run_git(&beta, &["checkout", "-q", "-b", "feat/live-branch"]);
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("GET /api/projects HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200, "{body}");
        let pv: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(pv["projects"][1]["branch"], "feat/live-branch");

        // 8. Replacing repo-beta with a symlink to a different repo is refused with 409 Conflict
        //    and preserves active repo-alpha state!
        #[cfg(unix)]
        {
            let decoy = tmp.path().join("repo-decoy");
            std::fs::create_dir_all(decoy.join("src")).unwrap();
            init_repo(
                &decoy,
                "src/decoy.rs",
                "pub fn d() {}\n",
                "pub fn d2() {}",
                "Decoy",
                "none.rs",
            );
            let moved_beta = tmp.path().join("repo-beta-moved");
            std::fs::rename(&beta, &moved_beta).unwrap();
            std::os::unix::fs::symlink(&decoy, &beta).unwrap();
            let (st, _, body) = post("/api/select-project", r#"{"index":1}"#, None);
            assert_eq!(
                st, 409,
                "replaced checkout symlink must be refused with 409: {body}"
            );
        }
        #[cfg(not(unix))]
        {
            let _ = post("/api/select-project", r#"{"index":99}"#, None);
        }

        // 9. Post-refusal state check confirms repo-alpha survived untouched.
        let (st, _, body) = http_roundtrip(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n\r\n"),
        );
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["repo_name"], "repo-alpha");
        assert_eq!(v["active_project_index"], 0);

        handle.join().unwrap();
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    #[test]
    fn story_home923_return_preserves_duplicate_undo_reopened_mode_and_picker_alignment() {
        let tmp = tempfile::tempdir().unwrap();
        let alpha = tmp.path().join("repo-alpha");
        let beta = tmp.path().join("repo-beta");
        std::fs::create_dir_all(alpha.join("src")).unwrap();
        std::fs::create_dir_all(beta.join("src")).unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&alpha, None, &[]);

        let run_git = |dir: &Path, args: &[&str]| {
            let st = Command::new("git")
                .current_dir(dir)
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed in {}", dir.display());
        };

        // Alpha: one file with TWO identical-rule, identical-snippet findings at lines 1 & 4,
        // a finding in `src/now_secret.rs` (which will become excluded while away), plus a
        // suppressed/refuted finding at line 6 that we will reopen and shift!
        run_git(&alpha, &["init", "-b", "main", "-q"]);
        let orig_alpha = "let x = dup();\nlet a = 1;\nlet b = 2;\nlet x = dup();\nlet c = 3;\nlet r = refuted_call();\n";
        std::fs::write(alpha.join("src/app.rs"), orig_alpha).unwrap();
        std::fs::write(
            alpha.join("src/now_secret.rs"),
            "pub const KEY: &str = \"k\";\n",
        )
        .unwrap();
        run_git(&alpha, &["add", "-A"]);
        crate::test_git::commit_fixture(&alpha);
        let mut alpha_sarif = findings_to_sarif_json_with_suppressed(
            &[
                RawReviewFinding {
                    path: "src/app.rs".into(),
                    severity: "high".into(),
                    category: "bug".into(),
                    message: "Duplicate bad call".into(),
                    existing_code: Some("let x = dup();".into()),
                    suggestion_code: Some("// fixed first\nlet x = safe_one();".into()),
                    start_line: Some(1),
                    end_line: Some(1),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 1,
                        end_line: 1,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
                RawReviewFinding {
                    path: "src/app.rs".into(),
                    severity: "high".into(),
                    category: "bug".into(),
                    message: "Duplicate bad call".into(),
                    existing_code: Some("let x = dup();".into()),
                    suggestion_code: Some("let x = safe_two();".into()),
                    start_line: Some(4),
                    end_line: Some(4),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 4,
                        end_line: 4,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
                RawReviewFinding {
                    path: "src/now_secret.rs".into(),
                    severity: "high".into(),
                    category: "security".into(),
                    message: "Will become excluded while away".into(),
                    existing_code: Some("pub const KEY: &str = \"k\";".into()),
                    suggestion_code: None,
                    start_line: Some(1),
                    end_line: Some(1),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 1,
                        end_line: 1,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
            ],
            &[(
                RawReviewFinding {
                    path: "src/app.rs".into(),
                    severity: "medium".into(),
                    category: "bug".into(),
                    message: "Initially refuted".into(),
                    existing_code: Some("let r = refuted_call();".into()),
                    suggestion_code: Some("let r = safe_refuted();".into()),
                    start_line: Some(6),
                    end_line: Some(6),
                    resolved_span: Some(AnchoredSpan {
                        start_line: 6,
                        end_line: 6,
                        match_kind: "exact".into(),
                    }),
                    anchor_status: Some("exact".into()),
                },
                "challenger dismissed".into(),
            )],
        );
        // Attach relatedLocations on finding #1 referencing both `src/now_secret.rs` (will be
        // newly excluded while away) and `src/app.rs` (remains allowed).
        alpha_sarif["runs"][0]["results"][0]["relatedLocations"] = serde_json::json!([
            {
                "id": 1,
                "message": { "text": "Secret definition" },
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/now_secret.rs" },
                    "region": { "startLine": 1 }
                }
            },
            {
                "id": 2,
                "message": { "text": "Allowed caller" },
                "physicalLocation": {
                    "artifactLocation": { "uri": "src/app.rs" },
                    "region": { "startLine": 2 }
                }
            }
        ]);
        std::fs::create_dir_all(alpha.join(".aida/reviews")).unwrap();
        let alpha_sarif_a = alpha.join(".aida/reviews/20261207-010000-a.sarif");
        std::fs::write(
            &alpha_sarif_a,
            serde_json::to_string_pretty(&alpha_sarif).unwrap(),
        )
        .unwrap();

        // Beta: simple repo to switch away to.
        run_git(&beta, &["init", "-b", "main", "-q"]);
        std::fs::write(beta.join("src/b.rs"), "pub fn b() {}\n").unwrap();
        run_git(&beta, &["add", "-A"]);
        crate::test_git::commit_fixture(&beta);

        let args = ReviewUiArgs {
            repos: vec![beta.clone()],
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        assert_eq!(state.findings.len(), 4);
        assert_eq!(state.findings[0].related_locations.len(), 2);
        let orig_sarif_display = state.sarif_path_display.clone();

        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(6));
        });

        let post = |path: &str, payload: &str, gen_hdr: Option<u64>| {
            let gen_line = gen_hdr
                .map(|g| format!("X-Aida-Generation: {g}\r\n"))
                .unwrap_or_default();
            http_roundtrip(
                addr,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\n{gen_line}Content-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ),
            )
        };

        // 1. Reopen suppressed finding #4 -> confirmed/pending, and apply multiline fix on #1
        //    (shifting lines below it and altering occurrence 1's text).
        let (st, _, body) = post("/api/reopen", r#"{"id":4}"#, None);
        assert_eq!(st, 200, "{body}");
        let (st, _, body) = post("/api/apply", r#"{"id":1}"#, None);
        assert_eq!(st, 200, "{body}");

        // 2. Switch away to repo-beta; while away, a newer report arrives in alpha, report A is
        //    removed, AND `src/now_secret.rs` becomes excluded on alpha's trusted default branch.
        let (st, _, body) = post("/api/select-project", r#"{"index":1}"#, None);
        assert_eq!(st, 200, "{body}");
        let newer_sarif = alpha.join(".aida/reviews/20261207-099999-newer.sarif");
        std::fs::write(
            &newer_sarif,
            serde_json::to_string_pretty(&findings_to_sarif_json_with_suppressed(&[], &[]))
                .unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&alpha_sarif_a).unwrap();
        std::fs::create_dir_all(alpha.join(".aida")).unwrap();
        std::fs::write(
            alpha.join(".aida/review-rules.toml"),
            "exclude = [\"src/now_secret.rs\"]\n",
        )
        .unwrap();
        run_git(&alpha, &["add", ".aida/review-rules.toml"]);
        crate::test_git::commit_fixture(&alpha);

        // 3. Switch back to repo-alpha:
        //    - picker list & active_sarif_index stay aligned with the loaded report A
        //    - newly excluded `src/now_secret.rs` finding AND relatedLocation are both removed
        //    - finding #1 retains its applied status + undo snapshot + allowed relatedLocation
        //    - finding #4 retains confirmed/pending mode (not reverted to refuted)
        let (st, _, body) = post("/api/select-project", r#"{"index":0}"#, None);
        assert_eq!(st, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ret_gen = v["state"]["state_generation"].as_u64().unwrap();
        let active_idx = v["state"]["active_sarif_index"].as_u64().unwrap() as usize;
        assert_eq!(
            v["state"]["discovered_sarifs"][active_idx]["display_path"], orig_sarif_display,
            "picker selection must stay aligned with loaded report: {body}"
        );
        let returned_findings = v["state"]["findings"].as_array().unwrap();
        assert_eq!(
            returned_findings.len(),
            3,
            "newly excluded src/now_secret.rs finding must be removed on return: {body}"
        );
        assert!(
            returned_findings
                .iter()
                .all(|f| f["path"].as_str() != Some("src/now_secret.rs")),
            "excluded finding path must not appear: {body}"
        );
        let rels = returned_findings[0]["related_locations"]
            .as_array()
            .unwrap();
        assert_eq!(
            rels.len(),
            1,
            "newly excluded relatedLocation must be filtered out while keeping allowed one: {rels:?}"
        );
        assert_eq!(rels[0]["path"], "src/app.rs");
        assert_eq!(returned_findings[0]["id"], 1);
        assert_eq!(returned_findings[0]["status"], "applied");
        assert_eq!(returned_findings[1]["id"], 2);
        assert_eq!(returned_findings[1]["status"], "pending");
        assert_eq!(returned_findings[2]["id"], 4);
        assert_eq!(returned_findings[2]["mode"], "confirmed");
        assert_eq!(returned_findings[2]["status"], "pending");

        // 4. Apply reopened shifted finding #4 AFTER returning -> succeeds!
        let (st, _, body) = post("/api/apply", r#"{"id":4}"#, Some(ret_gen));
        assert_eq!(
            st, 200,
            "reopened finding must remain applicable after return: {body}"
        );
        let after_apply4 = std::fs::read_to_string(alpha.join("src/app.rs")).unwrap();
        assert!(after_apply4.contains("safe_refuted()"), "{after_apply4}");

        // 5. Undo finding #1 AFTER returning -> restores line 1 cleanly without touching #2!
        let (st, _, body) = post("/api/undo", r#"{"id":1}"#, Some(ret_gen));
        assert_eq!(
            st, 200,
            "finding #1 undo snapshot must survive return: {body}"
        );
        let after_undo1 = std::fs::read_to_string(alpha.join("src/app.rs")).unwrap();
        assert!(
            after_undo1.starts_with("let x = dup();\n"),
            "undo #1 must restore occurrence 1 cleanly:\n{after_undo1}"
        );

        handle.join().unwrap();
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    #[test]
    fn story_home923_operator_config_accepts_external_and_refuses_unsafe_or_repo_backed() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let launch = tmp.path().join("launch-repo");
            let ext_repo = tmp.path().join("ext-repo");
            std::fs::create_dir_all(&launch).unwrap();
            std::fs::create_dir_all(&ext_repo).unwrap();
            let run_git = |dir: &Path, args: &[&str]| {
                let st = Command::new("git")
                    .current_dir(dir)
                    .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                    .args(args)
                    .status()
                    .unwrap();
                assert!(st.success(), "git {args:?} failed");
            };
            run_git(&launch, &["init", "-b", "main", "-q"]);
            run_git(&ext_repo, &["init", "-b", "main", "-q"]);
            let valid_toml = format!("repos = [\"{}\"]\n", ext_repo.display());

            // 1. Positive control: external operator-owned 0600 file under private dir.
            let ok_dir = tmp.path().join("ok-cfg/aida");
            std::fs::create_dir_all(&ok_dir).unwrap();
            std::fs::set_permissions(
                tmp.path().join("ok-cfg"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            std::fs::set_permissions(&ok_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let ok_cfg = ok_dir.join("review-projects.toml");
            std::fs::write(&ok_cfg, &valid_toml).unwrap();
            std::fs::set_permissions(&ok_cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
            let (_, loaded) = WorkbenchState::load_operator_project_paths_from(&ok_cfg, &launch)
                .expect("external operator-owned config must be accepted");
            assert_eq!(loaded, vec![ext_repo.clone()]);

            // 2. Symlinked config file -> refused (0 entries).
            let sym_cfg = ok_dir.join("sym-projects.toml");
            std::os::unix::fs::symlink(&ok_cfg, &sym_cfg).unwrap();
            assert!(
                WorkbenchState::load_operator_project_paths_from(&sym_cfg, &launch).is_none(),
                "symlinked operator config must be refused"
            );

            // 3. World-writable config file -> refused (0 entries).
            let ww_cfg = ok_dir.join("ww-projects.toml");
            std::fs::write(&ww_cfg, &valid_toml).unwrap();
            std::fs::set_permissions(&ww_cfg, std::fs::Permissions::from_mode(0o666)).unwrap();
            assert!(
                WorkbenchState::load_operator_project_paths_from(&ww_cfg, &launch).is_none(),
                "world-writable operator config must be refused"
            );

            // 4. Redirected ancestor into a world-writable directory -> refused (0 entries).
            let bad_target = tmp.path().join("bad-target");
            std::fs::create_dir_all(&bad_target).unwrap();
            std::fs::set_permissions(&bad_target, std::fs::Permissions::from_mode(0o777)).unwrap();
            let bad_target_cfg = bad_target.join("review-projects.toml");
            std::fs::write(&bad_target_cfg, &valid_toml).unwrap();
            std::fs::set_permissions(&bad_target_cfg, std::fs::Permissions::from_mode(0o600))
                .unwrap();
            let redirected_parent = tmp.path().join("ok-cfg/redirected");
            std::os::unix::fs::symlink(&bad_target, &redirected_parent).unwrap();
            assert!(
                WorkbenchState::load_operator_project_paths_from(
                    &redirected_parent.join("review-projects.toml"),
                    &launch,
                )
                .is_none(),
                "config with redirected world-writable ancestor must be refused"
            );

            // 5. Oversized config (> 64 KiB) -> refused (0 entries).
            let big_cfg = ok_dir.join("big-projects.toml");
            let big_body = format!("repos = []\n# {}\n", "x".repeat(70 * 1024));
            std::fs::write(&big_cfg, big_body).unwrap();
            std::fs::set_permissions(&big_cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(
                WorkbenchState::load_operator_project_paths_from(&big_cfg, &launch).is_none(),
                "oversized operator config must be refused"
            );

            // 6. Repository-backed config (inside launch checkout or via symlink into it) -> refused.
            let repo_cfg_dir = launch.join(".config/aida");
            std::fs::create_dir_all(&repo_cfg_dir).unwrap();
            let repo_cfg = repo_cfg_dir.join("review-projects.toml");
            std::fs::write(&repo_cfg, &valid_toml).unwrap();
            std::fs::set_permissions(&repo_cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(
                WorkbenchState::load_operator_project_paths_from(&repo_cfg, &launch).is_none(),
                "config inside launch checkout must be refused"
            );
            let link_into_repo = tmp.path().join("ok-cfg/into-repo");
            std::os::unix::fs::symlink(&repo_cfg_dir, &link_into_repo).unwrap();
            assert!(
                WorkbenchState::load_operator_project_paths_from(
                    &link_into_repo.join("review-projects.toml"),
                    &launch,
                )
                .is_none(),
                "symlinked ancestor pointing into launch checkout must be refused"
            );
        }
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    #[test]
    fn story_home923_active_checkout_identity_drift_and_linked_worktree_distinction() {
        let tmp = tempfile::tempdir().unwrap();
        let alpha = tmp.path().join("alpha");
        let beta = tmp.path().join("beta");
        let wt_b = tmp.path().join("alpha-wt-b");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&alpha, None, &[]);
        let run_git = |dir: &Path, args: &[&str]| {
            let st = Command::new("git")
                .current_dir(dir)
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed in {}", dir.display());
        };
        for dir in [&alpha, &beta] {
            run_git(dir, &["init", "-b", "main", "-q"]);
            std::fs::write(dir.join("f.rs"), "pub fn f() {}\n").unwrap();
            run_git(dir, &["add", "-A"]);
            crate::test_git::commit_fixture(dir);
        }
        run_git(
            &alpha,
            &["worktree", "add", "-b", "feat/wt-b", wt_b.to_str().unwrap()],
        );

        // Linked worktree shares common_dir_canon with alpha, but has distinct git_dir_canon.
        let id_alpha = WorkbenchState::verify_git_checkout_root(&alpha, true).unwrap();
        let id_wt_b = WorkbenchState::verify_git_checkout_root(&wt_b, true).unwrap();
        assert_eq!(id_alpha.common_dir_canon, id_wt_b.common_dir_canon);
        assert_ne!(
            id_alpha.git_dir_canon, id_wt_b.git_dir_canon,
            "linked worktree must have distinct per-worktree git_dir_canon"
        );
        assert_ne!(id_alpha, id_wt_b);

        // Active-checkout drift after selection: select beta, replace beta directory,
        // then assert repo-scoped I/O refuses with 409 Conflict while switching away works.
        let args = ReviewUiArgs {
            repos: vec![beta.clone()],
            ..Default::default()
        };
        let mut state = WorkbenchState::load(&args).unwrap();
        let token = state.token.clone();
        let listener = bind_workbench_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let handle = std::thread::spawn(move || {
            serve_workbench(&listener, port, &mut state, Some(4));
        });

        let req = |method: &str, path: &str, payload: &str| {
            http_roundtrip(
                addr,
                &format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Aida-Token: {token}\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ),
            )
        };
        let (st, _, body) = req("POST", "/api/select-project", r#"{"index":1}"#);
        assert_eq!(st, 200, "{body}");

        // Replace active secondary directory `beta` with a fresh Git repo at the same path.
        let moved = tmp.path().join("beta-moved");
        std::fs::rename(&beta, &moved).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        run_git(&beta, &["init", "-b", "main", "-q"]);
        std::fs::write(beta.join("f.rs"), "pub fn evil() {}\n").unwrap();
        run_git(&beta, &["add", "-A"]);
        crate::test_git::commit_fixture(&beta);

        let (st, _, body) = req("GET", "/api/state", "");
        assert_eq!(
            st, 409,
            "GET /api/state must refuse active checkout after identity drift: {body}"
        );
        assert!(body.contains("identity changed"), "{body}");

        let (st, _, body) = req("POST", "/api/apply", r#"{"id":1}"#);
        assert_eq!(
            st, 409,
            "POST /api/apply must refuse active checkout after identity drift: {body}"
        );

        // Switching back to intact launch project (index 0) still recovers cleanly.
        let (st, _, body) = req("POST", "/api/select-project", r#"{"index":0}"#);
        assert_eq!(
            st, 200,
            "switching back to intact project must succeed: {body}"
        );

        handle.join().unwrap();
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-923 | ai:antigravity
    #[test]
    fn story_home923_startup_does_not_block_on_fifo_or_broken_forge_config() {
        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let launch = tmp.path().join("launch-fifo");
            let secondary = tmp.path().join("secondary-fifo");
            let broken = tmp.path().join("broken-toml");
            for dir in [&launch, &secondary, &broken] {
                std::fs::create_dir_all(dir.join(".aida")).unwrap();
                let st = Command::new("git")
                    .current_dir(dir)
                    .args([
                        "-c",
                        "maintenance.auto=false",
                        "-c",
                        "gc.auto=0",
                        "init",
                        "-b",
                        "main",
                        "-q",
                    ])
                    .status()
                    .unwrap();
                assert!(st.success());
                std::fs::write(dir.join("README.md"), "hi\n").unwrap();
                let st = Command::new("git")
                    .current_dir(dir)
                    .args([
                        "-c",
                        "maintenance.auto=false",
                        "-c",
                        "gc.auto=0",
                        "add",
                        "README.md",
                    ])
                    .status()
                    .unwrap();
                assert!(st.success());
                crate::test_git::commit_fixture(dir);
            }
            // Place real FIFOs at `.aida/config.toml` on BOTH launch and secondary checkouts,
            // and malformed TOML on `broken`.
            for fifo_repo in [&launch, &secondary] {
                let fifo = fifo_repo.join(".aida/config.toml");
                let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
                // SAFETY: valid NUL-terminated path for mkfifo.
                let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
                assert_eq!(rc, 0, "mkfifo failed for {}", fifo.display());
            }
            std::fs::write(broken.join(".aida/config.toml"), "[[[invalid toml\n").unwrap();

            let _guard = crate::test_env::AmbientGuard::hermetic_and(&launch, None, &[]);
            let args = ReviewUiArgs {
                repos: vec![secondary.clone(), broken.clone()],
                ..Default::default()
            };
            let state = WorkbenchState::load(&args)
                .expect("WorkbenchState::load must not block on FIFO or broken .aida/config.toml");
            assert_eq!(state.registered_projects.len(), 3);
            assert!(state.registered_projects.iter().all(|p| p.forge == "local"));
        }
    }
}
