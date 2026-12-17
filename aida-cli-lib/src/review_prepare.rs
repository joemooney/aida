// trace:TASK-3862 | ai:codex
// trace:STORY-3076 | ai:antigravity
//! CLI handler for `aida review prepare` — deterministic review preparation,
//! path-scoped playbook grouping, semantic file batching, file-coverage verification,
//! and snippet-anchored line positioning.

use crate::launch::review_challenger::{self as challenger, AdversarialSummary, RefutedFinding};
use crate::launch::review_propose_fixes::{self as propose_fixes, ProposeFixesSummary};
use crate::launch::review_runner::{
    DeadlineExceeded, RunnerCall, RunnerExitFailure, STDERR_CAP, STDOUT_CAP,
};
use crate::launch::review_tuning::{
    committed_review_rules, resolve_for_run, resolve_for_run_with_profile, trusted_default_vendor,
    trusted_review_base, trusted_review_base_for, TrustedBase,
};
use crate::review_report::{
    render_bundle_html, render_bundle_human_cards, resolve_review_prepare_stdout_mode,
    ReviewPrepareStdoutMode,
};
use crate::vendors::review_runner::{
    review_vendor, review_vendor_ext, AuthRequired, QuotaExceeded, ReviewVendor,
    DEFAULT_REVIEW_VENDOR, REVIEW_VENDORS,
};
use crate::{detect_forge_from_origin, extract_acceptance_section, find_project_root, Storage};
use aida_core::exec_context::Environment;
#[cfg(test)]
use aida_core::review_engine::classify_with_exclusions;
use aida_core::review_engine::{
    anchor_findings_with, bundle_review_batches, classify_waivers_against_base,
    classify_with_limits, compute_addressed_findings_with, compute_severity_weighted_score,
    consolidate_cross_batch_findings, estimate_review_cost_usd,
    extract_confirmed_findings_from_sarif, findings_to_sarif_json_with_telemetry,
    format_codegraph_batch_context_markdown, format_review_telemetry_report_markdown,
    match_finding_waiver, merge_fixes_into_sarif, parse_unified_diff_new_line_ranges,
    render_unified_patch_for_fixes, render_waivers_report_markdown, resolve_ab_arm_assignment,
    summarize_review_telemetry_by_arm, verify_coverage_ledger, ClassifiedInventory,
    CodegraphCrossFileEdge, CodegraphFileFanIn, CodegraphReviewContext, CodegraphTouchedSymbol,
    CoverageLedger, CoverageVerificationReport, DismissedReviewFinding, FileChangeKind,
    InCodeWaiver, MalformedWaiver, PlaybookRegistry, ProjectReviewRulesConfig, RawDiffEntry,
    RawReviewFinding, ResolvedPlaybook, ReviewBatch, ReviewTelemetryRecord,
    DEFAULT_BATCH_TOKEN_BUDGET, DEFAULT_MAX_FILES_PER_BATCH,
};
use aida_core::review_engine::{anchor_snippet_lines, AnchoredSpan};
use aida_core::review_engine::{classify_compiled, compile_exclusions, CompiledGlob};
use aida_core::review_engine::{decode_path, encode_path};
use aida_core::review_engine::{effective_severity_rank, estimate_file_tokens, PatchWindow};
use aida_core::review_engine::{ExcludedFile, FileCoverageEntry, FileCoverageStatus};
use anyhow::{ensure, Context, Result};
use rustix::fs::{self as fd_fs, AtFlags, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[path = "review_finder_bundle.rs"]
mod finder_bundle;

#[path = "review_pre_pr.rs"]
mod pre_pr;
pub(crate) use pre_pr::pre_pr_review;

/// Long help for `aida review prepare`: what it does in one line, then the
/// three invocations a new user needs. trace:TASK-3959 | ai:claude
pub(crate) const PREPARE_LONG_HELP: &str = "\
Review a change with an AI agent and get line-anchored findings.

Common uses:
  aida review prepare --run-review --pr 42
      Review a pull request.
  aida review prepare --run-review --from v1.2 --to v1.3
      Review the commits between two refs.
  aida review prepare --run-review --from main
      Review the commits on your branch (commit your work first).

Add --agent codex to choose the reviewer, or --sarif review.sarif to save the
findings for code-scanning tools. Without --run-review, it lists the files to
review and how they are grouped, without running an agent.

Exit codes: 0 reviewed with no blocking findings; 1 an error or a --fail-on
match; 4 the --adversarial challenger was unavailable; 5 nothing to review
(no changed files), which is not a pass; 6 some changed files could not be
reviewed (too large, binary, or not a regular file), which is not a pass.
Without --run-review, 6 means no changed file can be reviewed at all. When
more than one applies, 1 wins, then 6, then 4.";

/// Clap arguments for `aida review prepare`. Everyday flags come first;
/// tuning and tooling flags sit under the Advanced heading.
// trace:STORY-3076 | ai:antigravity
// trace:TASK-3959 | ai:claude
#[derive(clap::Args, Debug, Clone, Default)]
#[clap(group(clap::ArgGroup::new("findings_source").args(["anchor_findings", "run_review"])))]
pub struct ReviewPrepareArgs {
    /// Run an AI agent over the change and report its findings with line
    /// numbers. Needs --pr or --from. Review settings are read from the base
    /// branch, so the change under review cannot alter them.
    // trace:STORY-3120 | ai:claude
    #[clap(long, conflicts_with_all = ["anchor_findings", "scan", "commit", "verify_coverage"])]
    pub run_review: bool,

    /// Which agent reviews with --run-review: `claude`, `codex`, `agy`,
    /// `opencode` or `pi` (or set AIDA_REVIEW_RUNNER_CMD to run your own command).
    #[clap(long, value_name = "AGENT", requires = "run_review")]
    pub agent: Option<String>,

    /// Review pull request N (its base and head, and any specs it names).
    #[clap(long, value_name = "N", conflicts_with_all = ["commit", "from", "to"])]
    pub pr: Option<u64>,

    /// Review the commits since this ref (for example `main`).
    #[clap(long, value_name = "REF")]
    pub from: Option<String>,

    /// End of the range for --from (default: `HEAD`).
    #[clap(long, value_name = "REF")]
    #[clap(requires = "from")]
    pub to: Option<String>,

    /// Review a single commit against its parent.
    #[clap(long, short = 'c', value_name = "SHA", conflicts_with = "from")]
    pub commit: Option<String>,

    /// Review whole files instead of a change: every tracked file under
    /// --path, or the whole repository when --path is omitted.
    // trace:STORY-3076 | ai:antigravity
    #[clap(
        long,
        conflicts_with_all = ["from", "to", "commit", "pr"]
    )]
    pub scan: bool,

    /// Only review files under this path. Repeatable (`--path src --path docs`).
    #[clap(long, value_name = "PATH")]
    pub path: Vec<String>,

    /// Skip files matching these comma-separated glob patterns.
    #[clap(long, value_name = "GLOBS", value_delimiter = ',')]
    pub exclude: Vec<String>,

    /// Have a second agent try to reproduce each finding. Findings it refutes
    /// are listed separately and marked suppressed in SARIF, but still count
    /// for --fail-on. It prefers an agent that did not write the change.
    // trace:STORY-3120 | ai:claude
    #[clap(long, requires = "run_review")]
    pub adversarial: bool,

    /// Run a confined post-review pass to propose minimal drop-in code fixes
    /// for confirmed findings. Populates SARIF 2.1.0 `fixes`, report suggestion
    /// blocks, and optional `--patch` output. Never modifies the working tree.
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, requires = "run_review")]
    pub propose_fixes: bool,

    /// Minimum severity for `--propose-fixes`: `low`, `medium`, `high`, or
    /// `critical` (default: `high`).
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, value_name = "SEVERITY", requires = "propose_fixes")]
    #[clap(help_heading = "Advanced")]
    pub fix_min_severity: Option<String>,

    /// Save validated proposed fixes as a unified `.patch` file inside the
    /// repository (`git apply --check` compatible; never auto-applied).
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, value_name = "PATH", requires = "findings_source")]
    #[clap(help_heading = "Advanced")]
    pub patch: Option<PathBuf>,

    /// Save the findings as a SARIF 2.1.0 file inside the repository.
    #[clap(long, value_name = "PATH", requires = "findings_source")]
    pub sarif: Option<PathBuf>,

    /// Do not automatically archive a timestamped SARIF 2.1.0 file under
    /// `.aida/reviews/` (or `AIDA_REVIEW_SARIF_DIR`) after `--run-review`.
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, requires = "run_review")]
    #[clap(help_heading = "Advanced")]
    pub no_save_sarif: bool,

    /// Save a self-contained interactive HTML report inside the repository.
    // trace:STORY-3283 | ai:antigravity
    #[clap(long, value_name = "PATH")]
    pub html: Option<PathBuf>,

    /// Exit with an error when any finding is at or above this severity.
    #[clap(long, value_name = "SEVERITY", requires = "findings_source")]
    pub fail_on: Option<String>,

    /// Post the report as a comment on the --pr pull request. Agent text in
    /// the comment is code-fenced so it renders inert.
    // trace:STORY-3120 | ai:claude
    #[clap(long, requires = "pr")]
    pub post_comment: bool,

    /// Reasoning effort for --run-review: low, medium, high, xhigh (claude: max).
    #[clap(long, value_name = "LEVEL", requires = "run_review")]
    #[clap(help_heading = "Advanced")]
    pub effort: Option<String>,

    /// Model for --run-review.
    #[clap(long, value_name = "MODEL", requires = "run_review")]
    #[clap(help_heading = "Advanced")]
    pub model: Option<String>,

    /// Reasoning effort for the --adversarial challenger. When omitted,
    /// cross-vendor mode defaults to `high` and same-vendor mode automatically
    /// steps up Challenger effort by one tier (low -> medium -> high -> xhigh).
    #[clap(long, value_name = "LEVEL", requires = "adversarial")]
    #[clap(help_heading = "Advanced")]
    pub challenger_effort: Option<String>,

    /// Challenger agent for --adversarial: `claude`, `codex`, `agy`, `opencode`
    /// or `pi`. Overrides the automatic pick, which commit `[AI:<tool>]` tags
    /// steer and which never chooses an unverified vendor.
    // trace:STORY-3120 | ai:claude
    #[clap(long, value_name = "AGENT", requires = "adversarial")]
    #[clap(help_heading = "Advanced")]
    pub challenger_agent: Option<String>,

    /// Comma-separated spec IDs whose acceptance criteria are added to the
    /// review bundle.
    #[clap(long, value_name = "SPEC-IDS")]
    #[clap(help_heading = "Advanced")]
    #[clap(value_parser = crate::spec_arg::spec_id_csv)]
    pub specs: Option<String>,

    /// Comma-separated external or AIDA work-item keys (for example `PROJ-123,#42`)
    /// resolved read-only via Jira, GitHub/GitLab Issues, AIDA, or user config.
    /// If `jira_projects` is set, list every project or Linear team key to read there.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
    #[clap(long, value_name = "KEYS")]
    #[clap(help_heading = "Advanced")]
    pub work_item: Option<String>,

    /// Check a reviewer coverage ledger (JSON) against the file list. Exits
    /// non-zero if any reviewable file is missing or skipped without a reason.
    #[clap(long, value_name = "LEDGER_JSON")]
    #[clap(help_heading = "Advanced")]
    pub verify_coverage: Option<PathBuf>,

    /// Pin the quoted `existing_code` snippets in a findings JSON file to exact
    /// line ranges in the reviewed revision.
    #[clap(long, value_name = "FINDINGS_JSON")]
    #[clap(help_heading = "Advanced")]
    pub anchor_findings: Option<PathBuf>,

    /// Run only the --adversarial challenger, on the findings a previous run saved
    /// (`.finder.json`), for the same change, base and exclusions only.
    // trace:BUG-2904 | ai:claude
    #[clap(long, value_name = "FINDER_JSON", requires = "adversarial")]
    #[clap(conflicts_with_all = ["post_comment", "follow_up", "second_finder"])]
    #[clap(help_heading = "Advanced")]
    pub resume_challenger: Option<PathBuf>,

    /// Persist review telemetry (`.aida/review-telemetry/reviews.jsonl`) and a SARIF 2.1.0 archive.
    // trace:STORY-3120 | ai:antigravity
    #[clap(long)]
    #[clap(help_heading = "Advanced")]
    pub record_telemetry: bool,

    /// Tag the review with an A/B experiment arm (`single-pass`, `adversarial`, or `auto`).
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, value_name = "ARM")]
    #[clap(help_heading = "Advanced")]
    pub ab_arm: Option<String>,

    /// Aggregate `.aida/review-telemetry/reviews.jsonl` and print the A/B telemetry comparison report.
    // trace:STORY-3120 | ai:antigravity
    #[clap(
        long,
        help_heading = "Advanced",
        conflicts_with_all = ["run_review", "anchor_findings", "verify_coverage", "post_comment"]
    )]
    pub telemetry_report: bool,

    /// Disable automatic CodeGraph AST blast-radius and cross-file caller/callee enrichment.
    // trace:STORY-3120 | ai:antigravity
    #[clap(long)]
    #[clap(help_heading = "Advanced")]
    pub no_codegraph: bool,

    /// Run an additional confined sibling-defect propagation pass after Pass-1/Pass-2
    /// to check whether confirmed bugs also appear in sibling modified files.
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, requires = "run_review")]
    #[clap(help_heading = "Advanced")]
    pub follow_up: bool,

    /// Optional secondary Finder agent (`claude`, `codex`, `agy`, `opencode`, `pi`, or `auto`
    /// to pick a verified vendor other than `--agent`) for multi-vendor dual-finder discovery.
    /// Novel findings are merged and deduplicated before the `--adversarial` challenger pass.
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, value_name = "AGENT", requires = "run_review")]
    #[clap(help_heading = "Advanced")]
    pub second_finder: Option<String>,

    /// Reasoning effort for `--second-finder` (defaults to the primary Finder's effort).
    // trace:STORY-3120 | ai:antigravity
    #[clap(long, value_name = "LEVEL", requires = "run_review")]
    #[clap(help_heading = "Advanced")]
    pub second_finder_effort: Option<String>,

    /// Review profile preset (`fast`, `balanced`, or `thorough`).
    // trace:STORY-3861 | ai:antigravity
    #[clap(long, value_name = "PROFILE")]
    #[clap(help_heading = "Advanced")]
    pub profile: Option<String>,

    /// Emit machine-readable JSON output.
    #[clap(long)]
    #[clap(help_heading = "Advanced")]
    pub json: bool,

    /// Write output inside the repository (relative paths start at the project root).
    #[clap(long, value_name = "PATH")]
    #[clap(help_heading = "Advanced")]
    pub write: Option<PathBuf>,
}

/// Linked AIDA spec or external work-item summary + acceptance criteria included in the bundle.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LinkedSpecAcceptance {
    pub spec_id: String,
    pub title: String,
    pub status: String,
    pub acceptance_markdown: String,
    /// When `Some("jira" | "github" | "gitlab" | "custom" | ...)`, marks this entry as
    /// external untrusted work-item data so prompts wrap it in a fixed untrusted boundary
    /// BEFORE any remote field and `--post-comment` redacts private tracker prose by default.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_provider: Option<String>,
}

/// Finding automatically suppressed because an equivalent `aida-review:allow(...)`
/// comment already existed on the trusted base branch.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptedWaiverFinding {
    pub finding: RawReviewFinding,
    pub waiver: InCodeWaiver,
}

/// Summary of in-code `aida-review:allow(<category>) -- <reason>` waivers observed
/// during `aida review prepare`.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WaiverAuditSummary {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_base_waivers: Vec<AcceptedWaiverFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_pr_waivers: Vec<InCodeWaiver>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub malformed_waivers: Vec<MalformedWaiver>,
}

// trace:STORY-3765 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FinderProvenance {
    pub agent: Option<String>,
    pub effort: Option<String>,
    pub model: Option<String>,
    pub program: Option<String>,
}

// trace:STORY-3765 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdversarialProvenance {
    pub enabled: bool,
    pub challenger_agent: Option<String>,
    pub challenger_effort: Option<String>,
    pub challenger_model: Option<String>,
    pub challenger_program: Option<String>,
}

// trace:STORY-3765 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodegraphProvenance {
    pub active: bool,
    pub status: String,
}

// trace:BUG-2931 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FinderRetryRecord {
    pub batch_index: usize,
    pub reason: String,
}

// trace:STORY-3861 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedReviewProfile {
    pub name: String,
    pub max_files_per_batch: usize,
    pub pass0_lookup: bool,
    pub max_pass0_batches: usize,
    pub follow_up_pass: bool,
    /// Profile's default reasoning effort (effective efforts are recorded in
    /// `finder.effort` and `adversarial.challenger_effort`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

// trace:STORY-3861 | ai:antigravity
fn parse_review_profile_value(source: &str, raw: &str) -> Result<(String, Option<&'static str>)> {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "fast" => Ok(("fast".into(), Some("medium"))),
        "balanced" => Ok(("balanced".into(), None)),
        "thorough" => Ok(("thorough".into(), Some("xhigh"))),
        _ => anyhow::bail!(
            "unknown {source} {:?}: expected fast, balanced, or thorough",
            raw
        ),
    }
}

// trace:STORY-3861 | ai:antigravity
fn resolve_review_profile(
    cli_profile: Option<&str>,
    cli_follow_up: bool,
    rules: &ProjectReviewRulesConfig,
) -> Result<ResolvedReviewProfile> {
    // Validate every configured source even when overridden, matching effort validation.
    let base = rules
        .review_profile
        .as_deref()
        .map(|v| parse_review_profile_value("review-rules.toml review_profile", v))
        .transpose()?;
    let cli = cli_profile
        .map(|v| parse_review_profile_value("--profile", v))
        .transpose()?;
    let (name, p_effort) = cli.or(base).unwrap_or_else(|| ("balanced".into(), None));
    Ok(ResolvedReviewProfile {
        name,
        max_files_per_batch: rules
            .max_files_per_batch
            .unwrap_or(DEFAULT_MAX_FILES_PER_BATCH)
            .max(1),
        pass0_lookup: rules.pass0_lookup.unwrap_or(true),
        max_pass0_batches: rules.max_pass0_batches.unwrap_or(4).clamp(1, 8),
        follow_up_pass: if cli_follow_up {
            true
        } else {
            rules.follow_up_pass.unwrap_or(false)
        },
        default_effort: p_effort.map(str::to_owned),
    })
}

// trace:STORY-3765 BUG-2931 STORY-3861 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunProvenance {
    pub aida_version: String,
    pub aida_git_sha: String,
    pub confinement_mode: String,
    pub finder: FinderProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_finder: Option<FinderProvenance>,
    pub follow_up: bool,
    pub adversarial: AdversarialProvenance,
    pub codegraph: CodegraphProvenance,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finder_retries: Vec<FinderRetryRecord>,
    pub profile: ResolvedReviewProfile,
}

/// Complete output of `aida review prepare`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewPreparationBundle {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    pub inventory: ClassifiedInventory,
    pub batches: Vec<ReviewBatch>,
    pub playbooks: Vec<ResolvedPlaybook>,
    pub linked_specs: Vec<LinkedSpecAcceptance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_specs_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codegraph_context: Option<CodegraphReviewContext>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manifest_lockfile_checks: Vec<crate::review_lockfile::ManifestLockfileCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_verification: Option<CoverageVerificationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchored_findings: Option<Vec<RawReviewFinding>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adversarial: Option<AdversarialSummary>,
    /// Canonical resolved binary path executed for the finder pass (`--run-review`).
    // trace:TASK-3972 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_runner_program: Option<String>,
    /// Canonical resolved binary path executed for the secondary finder pass (`--second-finder`).
    // trace:TASK-3972 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_finder_program: Option<String>,
    /// Set when no file is in scope: why there was nothing to review.
    // trace:TASK-3953 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nothing_to_review: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<ReviewTelemetryRecord>,
    /// Summary of the optional post-review confined fix-proposal pass (`--propose-fixes`).
    // trace:STORY-3120 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub propose_fixes: Option<ProposeFixesSummary>,
    /// Repo-relative path where this run's SARIF 2.1.0 file was saved (either via
    /// `--sarif` or automatic archiving under `.aida/reviews/` / `AIDA_REVIEW_SARIF_DIR`).
    // trace:STORY-3120 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_sarif_path: Option<String>,
    /// In-code `aida-review:allow(...)` waivers observed in reviewed files (accepted
    /// trusted-base waivers, new PR waivers requiring human audit, and malformed markers).
    // trace:STORY-3120 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waivers: Option<WaiverAuditSummary>,
    /// Non-secret execution provenance (build identity, confinement, finders, challenger, CodeGraph).
    // trace:STORY-3765 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_provenance: Option<RunProvenance>,
}

impl ReviewPreparationBundle {
    pub(crate) fn unreviewed(&self) -> &[ExcludedFile] {
        match &self.coverage_verification {
            Some(cov) => &cov.not_reviewable_by_batch,
            None => &self.inventory.unreviewed_files,
        }
    }
}

/// Execute `aida review prepare`. The top-level error carries its whole cause
/// chain on one line: agent-mode output keeps only the outermost message.
/// A partial review passes through untouched: its type carries exit code 4,
/// and its message already holds the cause.
// trace:BUG-2779 STORY-3120 | ai:claude
pub(crate) fn handle_review_prepare(args: &ReviewPrepareArgs, storage: &Storage) -> Result<()> {
    let project_root = find_project_root()?;
    handle_review_prepare_in_root(&project_root, args, storage)
}

/// Execute `aida review prepare` against an explicit checkout/worktree root (used by
/// callers that have already selected the repository root).
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn handle_review_prepare_in_root(
    project_root: &Path,
    args: &ReviewPrepareArgs,
    storage: &Storage,
) -> Result<()> {
    review_prepare(args, storage, project_root.to_path_buf(), None).map_err(|e| {
        if e.is::<PartialReviewExit>()
            || e.is::<NothingToReviewExit>()
            || e.is::<UnreviewedFilesExit>()
        {
            e
        } else {
            anyhow::anyhow!("{e:#}")
        }
    })
}

// trace:STORY-3076 | ai:antigravity
fn review_prepare(
    args: &ReviewPrepareArgs,
    storage: &Storage,
    project_root: PathBuf,
    advisory: Option<(u8, &mut dyn std::io::Write, &str)>,
) -> Result<()> {
    // clap's `requires` alone lets `--from` through. trace:STORY-3120 | ai:claude
    anyhow::ensure!(
        !args.post_comment || args.pr.is_some(),
        "--post-comment needs --pr"
    );
    // Rows of a producer this run cannot verify are never posted. trace:BUG-2904 | ai:claude
    if args.resume_challenger.is_some() {
        ensure!(args.adversarial, "--resume-challenger needs --adversarial");
        ensure!(
            !args.post_comment,
            "--resume-challenger never posts: drop --post-comment"
        );
    }
    let fix_min_severity = match args.fix_min_severity.as_deref() {
        Some(raw) => Some(propose_fixes::normalize_fix_min_severity(raw)?),
        None => None,
    };
    let total_start = std::time::Instant::now();
    let prepare_start = std::time::Instant::now();
    if args.telemetry_report {
        return handle_telemetry_report(&project_root, args);
    }
    // 1. Resolve comparison mode and git endpoints (plus PR title/head branch when `--pr`).
    let (mode, base_ref, head_ref, merge_base, pr_context) =
        resolve_comparison_endpoints_with_pr_context(&project_root, args)?;
    // trace:STORY-3120 | ai:claude
    let trusted = if args.run_review {
        let base = run_review_base(&mode, merge_base.as_deref())?;
        let head = head_ref.as_deref();
        Some(if advisory.is_some() {
            trusted_review_base_for(&project_root, base, head, true)?
        } else {
            trusted_review_base(&project_root, base, head)?
        })
    } else {
        None
    };
    let rules_cfg = match &trusted {
        Some(trusted) => trusted.rules.clone(),
        None => {
            committed_review_rules(&project_root, merge_base.as_deref().or(base_ref.as_deref()))?
        }
    };
    let registry = PlaybookRegistry::new(rules_cfg.rules.clone())?;

    let mut excludes = rules_cfg.exclude.clone();
    excludes.extend(args.exclude.iter().cloned());

    let excludes = compile_exclusions(&excludes)?;

    // 2. Collect raw diff or full-file scan entries from git.
    let mut raw_entries = if mode == "scan" {
        collect_git_scan_entries(&project_root, &args.path, &excludes)?
    } else {
        collect_git_diff_entries(
            &project_root,
            &mode,
            merge_base.as_deref(),
            head_ref.as_deref(),
            &excludes,
        )?
    };
    if mode != "scan" && !args.path.is_empty() {
        raw_entries.retain(|e| path_matches_any_scope(&e.path, &args.path));
    }

    // 3. Classify inventory and cache target revision file contents for trace + facet detection.
    let token_budget = rules_cfg
        .batch_token_budget
        .unwrap_or(DEFAULT_BATCH_TOKEN_BUDGET);
    let target_rev = head_ref.as_deref();
    let mut content_cache: BTreeMap<String, String> = BTreeMap::new();
    let (base, head) = (merge_base.as_deref(), head_ref.as_deref());
    let range = match (mode.as_str(), base, head) {
        ("range" | "commit", Some(b), Some(h)) => format!("{b}..{h}"),
        _ => base_ref.as_deref().unwrap_or("HEAD").to_owned(),
    };
    let mut unreadable = BTreeMap::new();
    let mut chunks = BTreeMap::new();
    let mut patches = BTreeMap::new();
    for entry in &mut raw_entries {
        if mode == "scan" || classify_compiled(entry, &excludes).is_some() {
            continue;
        }
        let patch = if entry.kind == FileChangeKind::Untracked {
            if estimate_file_tokens(entry.patch_bytes, entry.additions, 0) <= token_budget {
                continue;
            }
            let Ok(Some(body)) = read_review_source(&project_root, None, &entry.path, &excludes)
            else {
                continue;
            };
            let lines = body.strip_suffix('\n').unwrap_or(&body);
            format!("\n@@ -0,0 +1 @@\n+{}", lines.replace('\n', "\n+"))
        } else {
            // Numstat alone misses even a single oversized line. Measure the runner's
            // actual patch once and retain it for ordinary batches.
            let old = entry.old_path.as_deref();
            match file_patch(&project_root, &range, &entry.path, old, &excludes) {
                Ok(patch) => patch,
                Err(err) => {
                    unreadable.insert(entry.path.clone(), format!("unreadable patch: {err}"));
                    continue;
                }
            }
        };
        entry.patch_bytes = patch.len();
        if estimate_file_tokens(patch.len(), entry.additions, entry.deletions) > token_budget {
            if let Some(parts) = split_review_patch(&patch, &entry.path, token_budget) {
                chunks.insert(entry.path.clone(), parts);
            }
        } else if args.run_review {
            patches.insert(entry.path.clone(), patch);
        }
    }
    let mut detect_trace =
        |rel_path: &str| match read_review_source(&project_root, target_rev, rel_path, &excludes) {
            Ok(Some(content)) => {
                let has_trace = content.contains("trace:");
                content_cache.insert(rel_path.to_owned(), content);
                Ok(has_trace)
            }
            _ => Err("unreadable target".into()),
        };
    let mut inventory = classify_with_limits(
        &raw_entries,
        &registry,
        &excludes,
        |path| chunks.get(path).map_or(token_budget, |_| usize::MAX),
        |path| match unreadable.remove(path) {
            Some(reason) => Err(reason),
            None => detect_trace(path),
        },
    );
    // trace:TASK-3668 | ai:codex
    if let (Some(base), Some(head)) = (base, head) {
        let renames: BTreeMap<_, _> = raw_entries
            .iter()
            .filter_map(|e| Some((&e.path, e.old_path.as_ref()?)))
            .collect();
        for f in &mut inventory.unreviewed_files {
            let symlink = f.reason == "non_regular:symlink";
            if !symlink && f.reason != "non_regular:gitlink" {
                continue;
            }
            let old_path = renames.get(&f.path).copied().unwrap_or(&f.path);
            let old = match f.kind {
                FileChangeKind::Added => "(absent)".into(),
                _ => link_endpoint(&project_root, base, old_path, symlink)?,
            };
            let new = link_endpoint(&project_root, head, &f.path, symlink)?;
            let detail = if symlink {
                format!("{old} → {new}")
            } else {
                format!("submodule pointer {old}..{new}. Review this range in the submodule")
            };
            f.reason.push_str(": ");
            f.reason.push_str(&detail);
        }
    }
    // Only a link whose two targets are now recorded leaves the unreviewed
    // list; it is counted as a reviewed file. trace:BUG-2832 | ai:codex
    let (links, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut inventory.unreviewed_files)
        .into_iter()
        .partition(ExcludedFile::is_inspected_link);
    inventory.unreviewed_files = rest;
    let reviewed_link = !links.is_empty();
    inventory.excluded_files.extend(links);
    // trace:TASK-3953 BUG-2793 | ai:claude
    let mut unreviewed = inventory.unreviewed_files.clone();
    let empty_scope = inventory.reviewable_files.is_empty() && unreviewed.is_empty();
    let nothing_to_review = (empty_scope && !reviewed_link).then(|| {
        let ends = (
            base_ref.as_deref(),
            head_ref.as_deref(),
            merge_base.as_deref(),
        );
        nothing_to_review_message(&project_root, &mode, ends, &inventory, &args.path)
    });
    // Warn clearly on stderr when `--from <base>` (targeting HEAD) runs with
    // uncommitted tracked edits so users don't assume local edits were reviewed.
    // trace:STORY-3120 | ai:antigravity
    if nothing_to_review.is_none() && mode == "range" && args.to.is_none() {
        if let Some(from_ref) = args.from.as_deref() {
            if let Some(warn) = uncommitted_tracked_files_warning(&project_root, from_ref) {
                eprintln!("{warn}");
            }
        }
    }

    // 4. Bundle reviewable files into semantic, token-bounded batches.
    let resolved_profile =
        resolve_review_profile(args.profile.as_deref(), args.follow_up, &rules_cfg)?;
    let max_files = resolved_profile.max_files_per_batch;
    let windowed: BTreeSet<_> = chunks.keys().cloned().collect();
    let mut ordinary = inventory.reviewable_files.clone();
    ordinary.retain(|f| !chunks.contains_key(&f.path));
    let mut batches = bundle_review_batches(&ordinary, token_budget, max_files)?;
    for file in &inventory.reviewable_files {
        for part in chunks.remove(&file.path).into_iter().flatten() {
            let batch_index = batches.len() + 1;
            let label = format!("{}: target lines {}-{}", file.path, part.start, part.end);
            batches.push(ReviewBatch {
                batch_index,
                label,
                playbook_ids: vec![file.playbook_id.clone()],
                files: vec![file.path.clone()],
                estimated_tokens: part.tokens.max(32),
                chunk: Some(part),
            });
        }
    }

    // 5. Collect distinct resolved playbooks referenced by reviewable files and
    //    enrich each with diff/content-triggered facets (ANSSI / Tokio / Rust API).
    let mut playbooks_by_id: BTreeMap<String, (ResolvedPlaybook, Vec<(&str, &str)>)> =
        BTreeMap::new();
    for rf in &inventory.reviewable_files {
        let entry = playbooks_by_id
            .entry(rf.playbook_id.clone())
            .or_insert_with(|| (registry.resolve(&rf.path), Vec::new()));
        if let Some(body) = content_cache.get(&rf.path) {
            entry.1.push((&rf.path, body.as_str()));
        }
    }
    let playbooks: Vec<ResolvedPlaybook> = playbooks_by_id
        .into_values()
        .map(|(pb, samples)| registry.enrich_with_content_facets(pb, &samples))
        .collect();

    // 6. Resolve linked AIDA requirements and optional external work items
    //    (Jira, GitHub/GitLab Issues, custom user provider) for AC-aware review.
    let (mut linked_specs, mut unread_ids, reason) = resolve_linked_specs(
        &project_root,
        storage,
        args,
        merge_base.as_deref(),
        head_ref.as_deref(),
    )?;
    // `rules_cfg` can come from the reviewed HEAD, which must not configure providers.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:claude
    let wi_rules = crate::review_work_items::trusted_work_item_rules(&project_root);
    let wi_cfg =
        crate::review_work_items::EffectiveWorkItemConfig::load(&project_root, wi_rules.as_ref());
    enrich_linked_specs_with_work_items(
        &project_root,
        args,
        &wi_cfg,
        merge_base.as_deref(),
        head_ref.as_deref(),
        pr_context.as_ref(),
        &mut linked_specs,
        &mut unread_ids,
    )?;
    let linked_specs_note = unread_note(unread_ids, reason, &linked_specs);

    let environment = Environment::capture();
    let parent_env = environment.to_pairs();
    let (codegraph_db, codegraph_status) = if args.no_codegraph {
        (None, "disabled_flag")
    } else if inventory.reviewable_files.is_empty() {
        (None, "skipped_empty_inventory")
    } else {
        resolve_trusted_codegraph_db_with_status(&project_root)
    };
    // Trusted base only: an uncommitted worktree setting is never read. trace:STORY-4198 | ai:claude
    let cross_batch_ctx = rules_cfg.cross_batch_context.unwrap_or(true);
    let codegraph_context = codegraph_db.and_then(|db| {
        build_codegraph_review_context(
            &db,
            &project_root,
            &mode,
            merge_base.as_deref(),
            head_ref.as_deref(),
            &inventory,
            &excludes,
            cross_batch_ctx,
        )
    });
    let manifest_lockfile_checks = target_rev
        .filter(|_| mode != "scan")
        .map(|rev| {
            crate::review_lockfile::collect_for_inventory(&project_root, rev, &inventory, &excludes)
        })
        .unwrap_or_default();
    let prepare_elapsed_ms = prepare_start.elapsed().as_millis() as u64;
    let verify_start = std::time::Instant::now();

    // 7. Optional: verify a coverage ledger file.
    let mut coverage_verification = if let Some(ledger_path) = &args.verify_coverage {
        let raw_ledger = std::fs::read_to_string(ledger_path)
            .with_context(|| format!("read coverage ledger {}", ledger_path.display()))?;
        let ledger: CoverageLedger = serde_json::from_str(&raw_ledger)
            .with_context(|| format!("parse coverage ledger JSON {}", ledger_path.display()))?;
        Some(verify_coverage_ledger(&inventory, &ledger))
    } else {
        None
    };

    let (ab_arm, effective_adversarial) = resolve_ab_arm_assignment(
        args.ab_arm.as_deref().or(rules_cfg.ab_arm.as_deref()),
        args.pr,
        head_ref.as_deref(),
        &inventory.inventory_sha256,
        args.run_review,
        args.adversarial,
    );
    // An untrusted saved Finder result: read-only, bound to this run, one result
    // per batch, all checked before any runner starts. trace:BUG-2904 | ai:claude
    let resume = match &args.resume_challenger {
        Some(path) => {
            ensure!(
                effective_adversarial,
                "--resume-challenger needs --adversarial"
            );
            let outputs = [&args.write, &args.sarif, &args.html, &args.patch];
            let outputs = outputs.into_iter().flatten().map(PathBuf::as_path);
            finder_bundle::refuse_outputs_over(&project_root, path, outputs)?;
            let refs = [&head_ref, &merge_base, &base_ref].map(Option::as_deref);
            let want = finder_bundle::bind(&mode, refs, &inventory.inventory_sha256, &excludes)?;
            let saved = finder_bundle::load_bound(&project_root, path, &want)?;
            let mut seen: Vec<_> = saved.outputs.iter().map(|o| o.batch_index).collect();
            seen.sort_unstable();
            let planned: Vec<_> = batches.iter().map(|b| b.batch_index).collect(); // ascending
            let what = format!("Finder bundle batches {seen:?} are not this run's {planned:?}");
            ensure!(seen == planned, what);
            eprintln!("resumed run: the saved Finder result holds no per-file coverage, so coverage is not verified");
            Some(saved)
        }
        None => None,
    };

    // 8. Optional: anchor findings' `existing_code` snippets to exact 1-based line numbers.
    let mut adversarial = None;
    let mut propose_fixes_summary = None;
    let mut waiver_audit = WaiverAuditSummary::default();
    let mut runner_metrics = RunnerExecutionMetrics::default();
    let mut finder_agent_name = None;
    let mut finder_program_path = None;
    let mut second_finder_program_path = None;
    let mut finder_model_name = None;
    let mut finder_effort_name = None;
    let mut confinement_mode = "prepare-only";
    let mut second_finder_meta: Option<(String, Option<String>, Option<String>)> = None;
    let mut challenger_model_name = None;
    let mut challenger_program_path = None;
    let mut challenger_effort_name = None;
    let mut effective_follow_up_used = false;
    // trace:STORY-3765 | ai:claude
    let mut challenger_chosen = false;
    // Producers of the findings that could read local files, by name: they
    // refuse `--post-comment`. trace:BUG-2783 | ai:claude
    let mut unconfined: Vec<&'static str> = Vec::new();
    let mut runner_threshold_count = None;
    // trace:TASK-4281 | ai:codex
    let is_advisory = advisory.is_some();
    let mut proposals_failed = false;
    let anchored_findings = if let Some(findings_path) = &args.anchor_findings {
        // An imported file names no producer this run can verify, so its
        // findings may come from a runner that read local files.
        unconfined.push(IMPORTED_PRODUCER);
        let raw_findings = std::fs::read_to_string(findings_path)
            .with_context(|| format!("read findings JSON {}", findings_path.display()))?;
        // trace:STORY-3120 | ai:codex
        let (parsed, _) = aida_core::review_engine::parse_runner_findings_json(&raw_findings)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("parse findings JSON {}", findings_path.display()))?;
        ensure_in_inventory(&inventory, &parsed)?;
        Some(anchor_findings_with(&parsed, |path| {
            content_cache.get(path).cloned()
        }))
    } else if let (Some(trusted), None, false) = (&trusted, &nothing_to_review, batches.is_empty())
    {
        // No agent starts when nothing is in scope. trace:TASK-3953 | ai:claude
        // trace:STORY-3120 | ai:claude
        let agent = match args.agent.as_deref() {
            Some(a)
                if a.trim().eq_ignore_ascii_case("opencode")
                    || a.trim().eq_ignore_ascii_case("pi") =>
            {
                review_vendor_ext(a).map(Some)?
            }
            other => run_review_agent(other, trusted, &parent_env)?,
        };
        let forced = (args.challenger_agent.as_deref().map(review_vendor_ext))
            .transpose()
            .context("--challenger-agent")?;
        let mut call = RunnerCall {
            agent,
            checkout: &project_root,
            parent_env: &parent_env,
            pass: "finder",
            deadline: RUN_DEADLINE,
            stdout_cap: STDOUT_CAP,
            stderr_cap: STDERR_CAP,
            sign_in_elapsed: None,
            tuning: Default::default(),
        };
        ensure_agent_installed(&call)?;
        let flags = (args.effort.as_deref(), args.model.as_deref());
        call.tuning = resolve_for_run_with_profile(
            call.vendor(),
            &parent_env,
            flags,
            resolved_profile.default_effort.as_deref(),
            trusted,
        )?;
        finder_agent_name = Some(call.label().to_owned());
        finder_model_name = call.tuning.model().map(str::to_owned);
        finder_effort_name = applied_effort(&call);
        confinement_mode = if call.runner_cmd_set() {
            "custom-runner"
        } else if call.vendor().is_some_and(|v| v.confinement_verified) {
            "bwrap-zero-tool"
        } else {
            "bwrap-unverified"
        };
        let renames = rename_sources(&inventory, &excludes);
        let trusted_guideline_rev = run_review_base(&mode, merge_base.as_deref()).ok();
        let repo_path_index = if rules_cfg.repo_path_check.unwrap_or(true) {
            target_rev.and_then(|rev| {
                crate::review_path_check::build_repo_path_index(&project_root, rev, &excludes)
            })
        } else {
            None
        };
        // Earlier refusal reasons lead a rework-round sweep. trace:TASK-4277 | ai:claude
        let refusals = advisory.as_ref().map_or("", |advisory| advisory.2);
        // Pass-0 sees no modified-edge body, as with the feature off. trace:STORY-4198 | ai:claude
        let mut pass0_cg = codegraph_context.clone();
        for s in pass0_cg.iter_mut().flat_map(|cg| &mut cg.touched_symbols) {
            for e in s.sample_callers.iter_mut().chain(&mut s.sample_callees) {
                e.body_snippet = e.body_snippet.take().filter(|_| e.is_untouched_in_diff);
            }
        }
        let prompt = |batch: &ReviewBatch, (list_other_files, cross): (bool, bool)| {
            let cg = if cross { &codegraph_context } else { &pass0_cg };
            let mut p = refusals.to_owned();
            p += &batch_prompt_enriched(
                &project_root,
                &mode,
                &range,
                target_rev,
                trusted_guideline_rev,
                batch,
                &renames,
                &patches,
                &excludes,
                &playbooks,
                &linked_specs,
                &content_cache,
                cg.as_ref(),
                list_other_files,
                cross_batch_ctx && cross,
            )?;
            if let Some(md) = crate::review_lockfile::format_checks_markdown(
                &manifest_lockfile_checks,
                Some(&batch.files),
            ) {
                p.push_str(&md);
            }
            if let Some(md) = repo_path_index.as_ref().and_then(|idx| {
                crate::review_path_check::format_batch_repo_path_check_markdown(
                    idx,
                    &batch.files,
                    &content_cache,
                    &excludes,
                )
            }) {
                p.push_str(&md);
            }
            Ok(p)
        };
        // trace:STORY-3120 | ai:claude
        let pick_challenge = || -> Result<_> {
            if !effective_adversarial {
                return Ok(None);
            }
            let log_rev = head.unwrap_or("HEAD");
            let log_range;
            let log: &[&str] = if mode == "commit" {
                &[
                    "show",
                    "-s",
                    "--no-color",
                    "--format=%B",
                    "--end-of-options",
                    log_rev,
                ]
            } else if mode == "range" {
                log_range = range.clone();
                &[
                    "log",
                    "--no-color",
                    "--format=%B",
                    "--end-of-options",
                    &log_range,
                ]
            } else {
                &[
                    "show",
                    "-s",
                    "--no-color",
                    "--format=%B",
                    "--end-of-options",
                    log_rev,
                ]
            };
            let authors = change_authors(&project_root, log)?;
            let effort = args.challenger_effort.as_deref();
            let (pass, summary) = challenger::challenger_call_with_profile(
                &call,
                &authors,
                forced,
                effort,
                resolved_profile.default_effort.as_deref(),
                trusted,
            )?;
            let distinct = pass.vendor().is_some_and(|v| !authors.contains(v.program));
            if is_advisory && (authors.is_empty() || !distinct) {
                eprintln!("  pre-PR review: no verified cross-vendor challenger");
                return Ok(None);
            }
            if let Some(note) = &summary.note {
                eprintln!("adversarial review: {note}");
            }
            Ok(Some((pass, summary)))
        };
        // trace:TASK-4281 | ai:codex
        let mut challenge = match pick_challenge() {
            Err(err) if is_advisory => {
                let cause = format!("{err:#}");
                eprintln!("  pre-PR review: no challenger: {}", cause.escape_debug());
                None
            }
            result => result?,
        };
        let second_finder_spec = args
            .second_finder
            .as_deref()
            .or(rules_cfg.second_finder.as_deref())
            .filter(|_| resume.is_none()); // trace:BUG-2904 | ai:claude
        let second_finder_effort_flag = args
            .second_finder_effort
            .as_deref()
            .or(rules_cfg.second_finder_effort.as_deref());
        let mut second_finder_call = resolve_second_finder_call(
            &call,
            second_finder_spec,
            second_finder_effort_flag,
            trusted,
        )?;
        let pass = challenge.as_ref().map(|(pass, _)| pass);
        challenger_chosen = pass.is_some();
        let second_pass = second_finder_call.as_ref();
        second_finder_meta = second_pass.map(|sf| {
            (
                sf.label().to_owned(),
                applied_effort(sf),
                sf.tuning.model().map(str::to_owned),
            )
        });
        challenger_model_name = pass.and_then(|p| p.tuning.model().map(str::to_owned));
        challenger_effort_name = pass.and_then(applied_effort);
        let passes = [
            Some(call.vendor()),
            second_pass.map(|p| p.vendor()),
            pass.map(|p| p.vendor()),
        ];
        ensure_postable(args.post_comment, passes.into_iter().flatten())?;
        // A signed-out codex would otherwise retry silently until the
        // deadline. trace:TASK-3955 | ai:claude
        // A sandbox that cannot start refuses here, in plain words, not with
        // bwrap's stderr from the first batch. trace:TASK-3670 | ai:claude
        if !batches.is_empty() && resume.is_none() {
            call.sandbox_check(SIGN_IN_DEADLINE)?;
            call.sign_in_check(SIGN_IN_DEADLINE)?;
            if let Some(sf) = second_finder_call.as_mut() {
                sf.sandbox_check(SIGN_IN_DEADLINE)?;
                sf.sign_in_check(SIGN_IN_DEADLINE)?;
            }
        }
        // A signed-out or unsandboxable challenger is unavailable from the
        // start (exit 4), never a silent hang. trace:TASK-3955 TASK-3670 | ai:claude
        let second_pass = second_finder_call.as_ref();
        // trace:STORY-3966 | ai:codex
        let challenge_pass = challenge.as_mut().map(|(p, _)| {
            let check = (!batches.is_empty()).then(|| {
                let sandbox = p
                    .sandbox_check(SIGN_IN_DEADLINE)
                    .map_err(|e| ("sandbox check", e));
                sandbox.and_then(|()| {
                    (p.sign_in_check(SIGN_IN_DEADLINE)).map_err(|e| ("sign-in check", e))
                })
            });
            let failed = check.and_then(Result::err);
            let cause = failed.map(|(what, e)| format!("{:#}", runner_failure(p, what, e)));
            (&*p, cause)
        });
        let pass = challenge_pass.as_ref().map(|(p, _)| *p);
        let pass0_enabled = resolved_profile.pass0_lookup;
        let max_pass0_batches = resolved_profile.max_pass0_batches;
        let lookup_env = target_rev
            .filter(|_| mode != "scan")
            .map(|rev| Pass0LookupEnv {
                root: &project_root,
                target_rev: rev,
                excludes: &excludes,
                content_cache: &content_cache,
                pass0_enabled,
                max_pass0_batches,
                cross_batch: cross_batch_ctx,
            });
        let (mut found, ledger, mut refuted, mut unchallenged, mut metrics) = review_batches_from(
            &call,
            second_pass,
            challenge_pass.clone(),
            lookup_env,
            &batches,
            prompt,
            &inventory,
            resume.as_ref(),
        )?;
        let effective_follow_up = resolved_profile.follow_up_pass && resume.is_none();
        // True only when a follow-up runner call was made. trace:STORY-3765 | ai:claude
        // trace:BUG-2960 | ai:codex
        let fallback = is_advisory && unchallenged.cause.is_some();
        let judged = found.len();
        if fallback {
            found.append(&mut unchallenged.rows);
        }
        if effective_follow_up && !found.is_empty() && (fallback || !unchallenged.dispatch_stopped)
        {
            effective_follow_up_used = run_sibling_followup_pass(
                &call,
                if fallback { None } else { challenge_pass },
                lookup_env,
                &inventory,
                &patches,
                &content_cache,
                &mut found,
                &mut refuted,
                &mut unchallenged,
                &mut metrics,
            );
        }
        if fallback && metrics.challenger_program.is_some() {
            unchallenged.rows = found.split_off(judged);
        }
        // Count each original finding once, before consolidation can promote a primary.
        if let Some(threshold) = args.fail_on.as_deref() {
            let rows: Vec<_> = found
                .iter()
                .chain(refuted.iter().map(|r| &r.finding))
                .chain(&unchallenged.rows)
                .cloned()
                .collect();
            runner_threshold_count = Some(
                aida_core::review_engine::findings_exceeding_threshold(&rows, threshold)
                    .map_err(anyhow::Error::msg)?
                    .len(),
            );
        }
        finder_program_path = metrics.finder_program.clone();
        second_finder_program_path = metrics.second_finder_program.clone();
        let executed_challenger_program = metrics.challenger_program.clone();
        challenger_program_path = executed_challenger_program.clone();
        runner_metrics = metrics;
        // Provenance names the Finder that really ran. trace:BUG-2904 | ai:claude
        if let Some(saved) = &resume {
            finder_agent_name.clone_from(&saved.finder.agent);
            finder_effort_name.clone_from(&saved.finder.effort);
            finder_model_name.clone_from(&saved.finder.model);
            finder_program_path.clone_from(&saved.finder.program);
        }
        // Count the challenger even when it gave up partway: it may already
        // have read a file on an earlier batch. trace:BUG-2783 | ai:claude
        for runner in std::iter::once(&call).chain(second_pass).chain(pass) {
            if !runner.may_post() && !unconfined.contains(&runner.label()) {
                unconfined.push(runner.label());
            }
        }
        let read = |path: &str| content_cache.get(path).cloned();
        let anchor_review_findings = |rows: &[RawReviewFinding]| {
            let mut result = rows.to_vec();
            for row in result.iter_mut().filter(|r| !windowed.contains(&r.path)) {
                *row = anchor_findings_with(std::slice::from_ref(row), read).remove(0);
            }
            result
        };
        let anchored_found = anchor_review_findings(&found);
        let (mut consolidated_found, folded_dups) = if batches.len() > 1 {
            consolidate_cross_batch_findings(anchored_found)
        } else {
            (anchored_found, Vec::new())
        };
        // Deterministic in-code waiver matching against trusted base (`merge_base`):
        // - Waivers ALREADY on trusted base are honored automatically (moved to
        //   `accepted_base_waivers`, excluded from `--fail-on` and `--propose-fixes`,
        //   emitted as standard SARIF 2.1.0 `inSource` accepted suppressions).
        // - New waivers introduced in this PR are surfaced in `new_pr_waivers` for
        //   human audit and remain fail-closed under `--fail-on`.
        // trace:STORY-3120 | ai:antigravity
        let mut base_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut load_base = |path: &str| -> Option<String> {
            base_cache
                .entry(path.to_string())
                .or_insert_with(|| {
                    merge_base.as_deref().and_then(|mb| {
                        read_review_source(&project_root, Some(mb), path, &excludes)
                            .ok()
                            .flatten()
                    })
                })
                .clone()
        };
        for rf in &inventory.reviewable_files {
            let Some(target_text) = content_cache.get(&rf.path) else {
                continue;
            };
            let base_text = load_base(&rf.path);
            let (valid, bad) =
                classify_waivers_against_base(&rf.path, target_text, base_text.as_deref());
            waiver_audit.malformed_waivers.extend(bad);
            for mut w in valid {
                if w.is_new_in_pr != Some(false) {
                    w.is_new_in_pr = Some(true);
                    waiver_audit.new_pr_waivers.push(w);
                }
            }
        }
        let mut kept_after_waivers = Vec::with_capacity(consolidated_found.len());
        let mut unjudged = anchor_review_findings(&unchallenged.rows);
        let judged = consolidated_found.len();
        if is_advisory {
            consolidated_found.append(&mut unjudged);
        }
        let mut accepted_for_threshold = Vec::new();
        let mut kept = [&mut kept_after_waivers, &mut unjudged];
        for (i, f) in consolidated_found.into_iter().enumerate() {
            let target_text = content_cache.get(&f.path);
            let base_text = load_base(&f.path);
            if let Some(m) =
                target_text.and_then(|t| match_finding_waiver(&f, t, base_text.as_deref()))
            {
                if m.on_trusted_base {
                    accepted_for_threshold.push(f.clone());
                    waiver_audit
                        .accepted_base_waivers
                        .push(AcceptedWaiverFinding {
                            finding: f,
                            waiver: m.waiver,
                        });
                    continue;
                }
            }
            kept[usize::from(i >= judged)].push(f);
        }
        consolidated_found = kept_after_waivers;
        if let (Some(count), Some(threshold)) =
            (runner_threshold_count.as_mut(), args.fail_on.as_deref())
        {
            if !accepted_for_threshold.is_empty() {
                let waived_exceeding = aida_core::review_engine::findings_exceeding_threshold(
                    &accepted_for_threshold,
                    threshold,
                )
                .map_err(anyhow::Error::msg)?
                .len();
                *count = count.saturating_sub(waived_exceeding);
            }
        }
        // Optional post-Challenger + post-consolidation confined fix-proposal pass:
        // runs strictly on confirmed findings only, never during Pass-1 Finder and
        // never on refuted findings. trace:STORY-3120 | ai:antigravity
        if args.propose_fixes {
            let min_sev = fix_min_severity.as_deref().unwrap_or("high");
            let summary = propose_fixes::run_propose_fixes_pass(
                &call,
                &mut consolidated_found,
                min_sev,
                None,
                |path| {
                    content_cache.get(path).cloned().or_else(|| {
                        read_review_source(&project_root, target_rev, path, &excludes)
                            .ok()
                            .flatten()
                    })
                },
            );
            // trace:TASK-4281 | ai:codex
            match summary {
                Ok(summary) => {
                    proposals_failed = summary.unavailable.is_some();
                    propose_fixes_summary = Some(summary);
                }
                Err(_) if is_advisory => proposals_failed = true,
                Err(err) => return Err(err),
            }
        }
        // Refuted and unchallenged findings are anchored too: they still
        // gate and reach SARIF. Folded cross-batch duplicates also stay in
        // `refuted` so they still count for `--fail-on` (D1 fail-closed).
        let rows: Vec<_> = refuted.iter().map(|r| r.finding.clone()).collect();
        let mut refuted: Vec<RefutedFinding> =
            (refuted.into_iter().zip(anchor_review_findings(&rows)))
                .map(|(r, finding)| RefutedFinding { finding, ..r })
                .collect();
        for dup in folded_dups {
            refuted.push(RefutedFinding {
                finding: dup.finding,
                reason: dup.dismissal_reason,
            });
        }
        if is_advisory && effective_adversarial && executed_challenger_program.is_none() {
            unjudged = std::mem::take(&mut consolidated_found);
        }
        adversarial = match challenge {
            Some((_, summary)) => Some(AdversarialSummary {
                challenger_program: executed_challenger_program,
                refuted,
                challenger_unavailable: unchallenged.cause,
                unchallenged: unjudged,
                // trace:BUG-2960 | ai:codex
                additional_failures: unchallenged.additional_failures,
                skipped_after_stop: unchallenged.skipped_after_stop,
                skipped_unverified: unchallenged.skipped_unverified,
                ..summary
            }),
            // trace:TASK-4281 | ai:codex
            None if effective_adversarial => Some(AdversarialSummary {
                refuted,
                challenger_unavailable: Some("could not choose a challenger".into()),
                unchallenged: unjudged,
                ..Default::default()
            }),
            None if !refuted.is_empty() => Some(AdversarialSummary {
                refuted,
                ..Default::default()
            }),
            None => None,
        };
        // A runner that does not report every reviewable file is incomplete.
        let mut coverage = verify_coverage_ledger(&inventory, &ledger);
        let missing: BTreeSet<_> = coverage.unaccounted_files.iter().collect();
        for file in &inventory.reviewable_files {
            if missing.contains(&file.path) && windowed.contains(&file.path) {
                unreviewed.push(ExcludedFile {
                    path: file.path.clone(),
                    kind: file.kind,
                    reason: "one or more review windows lacked reviewed coverage".into(),
                });
            }
        }
        coverage.unaccounted_files.retain(|p| !windowed.contains(p));
        coverage.not_reviewable_by_batch.clone_from(&unreviewed);
        coverage_verification = Some(coverage);
        Some(consolidated_found)
    } else {
        None
    };
    // With no agent batches, verify the inventory directly. trace:BUG-2793 | ai:claude
    if trusted.is_some() && nothing_to_review.is_none() && batches.is_empty() {
        coverage_verification = Some(verify_coverage_ledger(
            &inventory,
            &CoverageLedger::default(),
        ));
    }

    let verify_elapsed_ms = verify_start.elapsed().as_millis() as u64;
    let total_elapsed_ms = total_start.elapsed().as_millis() as u64;

    let waivers = if waiver_audit.accepted_base_waivers.is_empty()
        && waiver_audit.new_pr_waivers.is_empty()
        && waiver_audit.malformed_waivers.is_empty()
    {
        None
    } else {
        Some(waiver_audit)
    };

    // A padded secret (trailing newline) is redacted by its trimmed value too;
    // the exact list's 4-byte floor keeps an empty trim out. trace:STORY-3765 | ai:claude
    let padded: Vec<String> = RunnerCall::env_secrets(&parent_env)
        .into_iter()
        .map(|v| v.trim().to_string())
        .filter(|v| v.len() >= 4)
        .collect();
    let scrub = |v: Option<String>| {
        v.map(|s| {
            let s = RunnerCall::redact_credentials_in_env(&parent_env, &s);
            padded.iter().fold(s, |s, t| s.replace(t, "[REDACTED]"))
        })
    };
    // Folded duplicates alone make `adversarial` Some; enabled means a
    // Challenger was chosen. trace:STORY-3765 | ai:claude
    let adv = adversarial.as_ref().filter(|_| challenger_chosen);
    // Challenger fields only when a Challenger call was made. trace:STORY-3765 | ai:claude
    let ran = adv.filter(|_| runner_metrics.challenger_called());
    let run_provenance = RunProvenance {
        aida_version: env!("CARGO_PKG_VERSION").to_string(),
        aida_git_sha: crate::BUILD_GIT_SHA.to_string(),
        confinement_mode: confinement_mode.to_string(),
        finder: FinderProvenance {
            agent: scrub(finder_agent_name.clone()),
            effort: scrub(finder_effort_name.clone()),
            model: scrub(finder_model_name.clone()),
            program: scrub(program_basename(finder_program_path.as_deref())),
        },
        second_finder: second_finder_meta.map(|(agent, effort, model)| FinderProvenance {
            agent: scrub(Some(agent)),
            effort: scrub(effort),
            model: scrub(model),
            program: scrub(program_basename(second_finder_program_path.as_deref())),
        }),
        follow_up: effective_follow_up_used,
        adversarial: AdversarialProvenance {
            enabled: adv.is_some(),
            challenger_agent: scrub(ran.and_then(|a| a.challenger_agent.clone())),
            challenger_effort: scrub(challenger_effort_name.filter(|_| ran.is_some())),
            challenger_model: scrub(challenger_model_name.filter(|_| ran.is_some())),
            challenger_program: scrub(program_basename(challenger_program_path.as_deref())),
        },
        codegraph: CodegraphProvenance {
            active: codegraph_context.is_some(),
            status: codegraph_status.to_string(),
        },
        finder_retries: runner_metrics.finder_retries.clone(),
        profile: resolved_profile,
    };

    let mut bundle = ReviewPreparationBundle {
        mode,
        base_ref,
        head_ref,
        merge_base,
        inventory,
        batches,
        playbooks,
        linked_specs,
        linked_specs_note,
        codegraph_context,
        manifest_lockfile_checks,
        coverage_verification,
        anchored_findings,
        adversarial,
        resolved_runner_program: finder_program_path.clone(),
        second_finder_program: second_finder_program_path.clone(),
        nothing_to_review,
        telemetry: None,
        propose_fixes: propose_fixes_summary,
        saved_sarif_path: None,
        waivers,
        run_provenance: Some(run_provenance),
    };

    // trace:STORY-3120 | ai:codex
    let findings = bundle.anchored_findings.as_deref().unwrap_or_default();
    // Fail closed: a challenger's refutation never removes a finding from
    // `--fail-on`, so a wrong or prompt-injected challenger cannot turn the
    // gate green; SARIF keeps it as a suppressed result. trace:STORY-3120 | ai:claude
    let mut suppressed: Vec<_> = (bundle.adversarial.iter().flat_map(|a| &a.refuted))
        .map(|r| {
            (
                r.finding.clone(),
                format!("refuted by challenger: {}", r.reason),
            )
        })
        .collect();
    if let Some(w) = &bundle.waivers {
        for acc in &w.accepted_base_waivers {
            suppressed.push((
                acc.finding.clone(),
                format!(
                    "aida-review:allow({}) -- {}",
                    acc.waiver.category, acc.waiver.reason
                ),
            ));
        }
    }
    let unchallenged = bundle
        .adversarial
        .as_ref()
        .map_or(&[][..], |a| &a.unchallenged);
    let reported: Vec<_> = findings.iter().chain(unchallenged).cloned().collect();
    let exceeded = match (runner_threshold_count, args.fail_on.as_deref()) {
        (Some(count), _) => count,
        (None, Some(threshold)) => {
            aida_core::review_engine::findings_exceeding_threshold(findings, threshold)
                .map_err(anyhow::Error::msg)?
                .len()
        }
        (None, None) => 0,
    };
    let gate_failed = exceeded > 0
        || bundle
            .coverage_verification
            .as_ref()
            .is_some_and(|c| !c.passed);

    // The record takes provenance's scrubbed values. trace:STORY-3765 | ai:claude
    let scrubbed = bundle.run_provenance.as_ref().map(|p| &p.finder);
    let mut telemetry_rec = build_review_telemetry_record(
        &ab_arm,
        &bundle.mode,
        args.pr,
        bundle.base_ref.as_deref(),
        bundle.head_ref.as_deref(),
        &bundle.inventory,
        &bundle.batches,
        &bundle.playbooks,
        &bundle.linked_specs,
        finder_agent_name.as_deref(),
        finder_program_path.as_deref(),
        scrubbed.and_then(|f| f.model.as_deref()),
        scrubbed.and_then(|f| f.effort.as_deref()),
        bundle.adversarial.as_ref(),
        &runner_metrics,
        prepare_elapsed_ms,
        verify_elapsed_ms,
        total_elapsed_ms,
        &reported,
        suppressed.len(),
        bundle.coverage_verification.as_ref(),
        gate_failed,
    );
    telemetry_rec.merge_base = bundle.merge_base.clone();
    if is_review_telemetry_recording_enabled(args, &rules_cfg) {
        let dismissed_rows: Vec<DismissedReviewFinding> = suppressed
            .iter()
            .map(|(f, why)| DismissedReviewFinding {
                finding: f.clone(),
                dismissal_reason: why.clone(),
            })
            .collect();
        persist_review_telemetry_and_sarif(
            &project_root,
            &reported,
            &dismissed_rows,
            &mut telemetry_rec,
            &bundle.inventory.excluded_files,
            bundle.run_provenance.as_ref(),
        )?;
        bundle.telemetry = Some(telemetry_rec.clone());
    } else if args.record_telemetry || args.ab_arm.is_some() {
        bundle.telemetry = Some(telemetry_rec.clone());
    }

    let auto_save_sarif_target = if args.sarif.is_none()
        && should_auto_save_sarif(args, &rules_cfg, &parent_env)
        && bundle.nothing_to_review.is_none()
    {
        auto_save_sarif_rel_path(
            &project_root,
            &parent_env,
            args.pr,
            bundle.head_ref.as_deref(),
            &bundle.mode,
        )
    } else {
        None
    };
    if let Some(ref explicit) = args.sarif {
        bundle.saved_sarif_path = Some(explicit.display().to_string());
    } else if let Some((ref rel_file, _)) = auto_save_sarif_target {
        bundle.saved_sarif_path = Some(rel_file.clone());
    }
    // trace:BUG-2904 | ai:claude
    if let (Some(path), Some((rel, _))) = (&args.resume_challenger, &auto_save_sarif_target) {
        finder_bundle::refuse_outputs_over(&project_root, path, [Path::new(rel)])?;
    }

    if let Some(write_path) = &args.write {
        let rendered = if write_json_report(write_path, args.json, crate::output_format_is_json()) {
            serde_json::to_string_pretty(&bundle)?
        } else {
            render_bundle_markdown(&bundle)
        };
        write_output(&project_root, write_path, &rendered)?;
    } else if advisory.is_none() {
        let rendered = match resolve_review_prepare_stdout_mode(
            args.json,
            crate::output_format_override(),
            crate::authority_stdout_is_terminal(),
        ) {
            ReviewPrepareStdoutMode::Json => serde_json::to_string_pretty(&bundle)?,
            ReviewPrepareStdoutMode::HumanCards => {
                render_bundle_human_cards(&bundle, Some(&project_root))
            }
            ReviewPrepareStdoutMode::Markdown => render_bundle_markdown(&bundle),
        };
        println!("{rendered}");
    }

    if args.sarif.is_some() || auto_save_sarif_target.is_some() {
        let mut report = aida_core::review_engine::findings_to_sarif_json_with_suppressed(
            &reported,
            &suppressed,
        );
        // Results follow `reported`'s order, so these are the unchallenged.
        let results = report["runs"][0]["results"].as_array_mut();
        let marked = results.into_iter().flatten().skip(findings.len());
        for result in marked.take(unchallenged.len()) {
            if let Some(obj) = result["properties"].as_object_mut() {
                obj.insert("unchallenged".into(), serde_json::Value::Bool(true));
            } else {
                result["properties"] = serde_json::json!({ "unchallenged": true });
            }
        }
        // Zero results would read as a clean pass. trace:TASK-3953 | ai:claude
        if let Some(why) = &bundle.nothing_to_review {
            report["runs"][0]["invocations"] = serde_json::json!([{
                "executionSuccessful": false,
                "toolExecutionNotifications": [{
                    "level": "warning",
                    "message": { "text": format!("No files were reviewed. {why}") },
                }],
            }]);
            report["runs"][0]["properties"] = serde_json::json!({ "filesReviewed": 0 });
        }
        // Zero results for a file nobody reviewed would read as clean. The
        // uri and text are encoded as the findings' locations are.
        // trace:BUG-2793 | ai:claude
        // An inspected link's two targets are shown too. trace:BUG-2832 | ai:codex
        let failed = unreviewed.iter().map(|f| {
            let text = format!("NOT REVIEWED: {}: {}", f.path, unreviewed_reason(&f.reason));
            sarif_file_notification("error", &f.path, &text)
        });
        let notes: Vec<_> = failed
            .chain(inspected_link_sarif_notes(&bundle.inventory.excluded_files))
            .collect();
        if !notes.is_empty() {
            report["runs"][0]["invocations"] = serde_json::json!([{
                "executionSuccessful": unreviewed.is_empty(),
                "toolExecutionNotifications": notes,
            }]);
            if !unreviewed.is_empty() {
                report["runs"][0]["properties"] =
                    serde_json::json!({ "filesNotReviewed": unreviewed.len() });
            }
        }
        // What was reviewed and which agent ran, for the workbench. trace:STORY-3559 BUG-b6b1278890774ef993d2ebc327862470-632 | ai:antigravity
        attach_standard_sarif_telemetry(
            &mut report,
            bundle.head_ref.as_deref(),
            bundle.merge_base.as_deref(),
            finder_agent_name.as_deref(),
        );
        attach_run_provenance_sarif_telemetry(&mut report, bundle.run_provenance.as_ref());
        let sarif_pretty = serde_json::to_string_pretty(&report)?;
        if let Some(path) = &args.sarif {
            write_output(&project_root, path, &sarif_pretty)
                .with_context(|| format!("write SARIF {}", path.display()))?;
        } else if let Some((rel_file, exclude_rule)) = &auto_save_sarif_target {
            if rules_cfg.sarif_git_ignored.unwrap_or(true) {
                ensure_review_telemetry_ignored(
                    &project_root,
                    &[rel_file.as_str()],
                    exclude_rule.as_str(),
                )?;
            }
            write_output_no_overwrite(&project_root, Path::new(rel_file), &sarif_pretty)
                .with_context(|| format!("write archived SARIF {rel_file}"))?;
            eprintln!("{}", sarif_saved_message(rel_file, environment.get("PATH")));
            // Adversarial runs only; a failed save only warns. trace:BUG-2904 | ai:claude
            let path = Path::new(rel_file).with_extension("finder.json");
            if !runner_metrics.finder_outputs.is_empty() {
                match finder_bundle::save(
                    &project_root,
                    &path,
                    &bundle,
                    &excludes,
                    &runner_metrics.finder_outputs,
                    &parent_env,
                    rules_cfg.sarif_git_ignored.unwrap_or(true),
                ) {
                    Ok(()) => eprintln!("Finder findings saved: {}", path.display()),
                    Err(e) => eprintln!("warning: Finder findings not saved: {e:#}"),
                }
            }
        }
    }
    if let Some((rank, output, _)) = advisory {
        // trace:TASK-4281 | ai:codex
        let judged = findings.iter().map(|f| (f, ""));
        let unjudged = unchallenged.iter().map(|f| (f, " (not challenged)"));
        for (finding, suffix) in judged.chain(unjudged) {
            let severity = effective_severity_rank(finding);
            if severity >= rank && !(effective_adversarial && suffix.is_empty() && severity == 1) {
                let (path, message) = (&finding.path, &finding.message);
                let severity = finding.severity.escape_debug();
                let warning = format!("  pre-PR review [{severity}] {path:?}: {message:?}{suffix}");
                writeln!(output, "{warning}")?;
            }
        }
        if proposals_failed {
            let notice = match bundle.propose_fixes.as_ref().map(|s| s.applied) {
                Some(1..) => "some fixes could not be proposed",
                _ => "no fixes were proposed",
            };
            writeln!(output, "  pre-PR review: {notice}")?;
        }
        if let Some(path) = &args.sarif {
            writeln!(output, "  pre-PR review SARIF: {}", path.display())?;
        }
    }
    if let Some(html_path) = &args.html {
        let html_report = render_bundle_html(&bundle, args.sarif.is_some());
        write_output(&project_root, html_path, &html_report)
            .with_context(|| format!("write HTML report {}", html_path.display()))?;
    }
    if let Some(patch_path) = &args.patch {
        let patch_text = render_unified_patch_for_fixes(findings, |path| {
            content_cache.get(path).cloned().or_else(|| {
                read_review_source(&project_root, bundle.head_ref.as_deref(), path, &excludes)
                    .ok()
                    .flatten()
            })
        });
        write_output(&project_root, patch_path, &patch_text)
            .with_context(|| format!("write patch {}", patch_path.display()))?;
    }

    // Outward-facing, so opt-in only and before the gates below: a failing
    // review is still published. trace:STORY-3120 | ai:claude
    if args.post_comment {
        let pr = args.pr.context("--post-comment needs --pr")?;
        let full_report = (args.write.as_ref().or(args.sarif.as_ref()))
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("aida review prepare --pr {pr} --write <file>"));
        ensure_no_read_producers(&unconfined)?;
        post_review_comment(pr_forge(&project_root)?.as_ref(), pr, &bundle, &full_report)?;
    }
    // trace:TASK-3953 | ai:claude
    if let Some(why) = bundle.nothing_to_review {
        return Err(NothingToReviewExit(why).into());
    }
    if let Some(threshold) = &args.fail_on {
        anyhow::ensure!(
            exceeded == 0,
            "{exceeded} findings meet or exceed --fail-on {threshold}"
        );
    }

    if let Some(cov) = &bundle.coverage_verification {
        let ledger_ok = cov.ambiguous_files.is_empty()
            && cov.unaccounted_files.is_empty()
            && cov.skipped_without_reason.is_empty();
        if !ledger_ok {
            anyhow::bail!(
                "file coverage verification failed ({}% accounted; missing: {:?}, ambiguous: {:?}, skipped without reason: {:?})",
                cov.coverage_rate_pct,
                cov.unaccounted_files,
                cov.ambiguous_files,
                cov.skipped_without_reason
            );
        }
        // trace:BUG-2793 | ai:claude
        if !cov.not_reviewable_by_batch.is_empty() {
            let why = unreviewed_message(&cov.not_reviewable_by_batch);
            return Err(UnreviewedFilesExit(why).into());
        }
    } else if bundle.batches.is_empty() && !unreviewed.is_empty() {
        // A listing whose changed files are all unreviewable has nothing for
        // anyone to review: exit 6, never 0. trace:BUG-2793 | ai:claude
        return Err(UnreviewedFilesExit(unreviewed_message(&unreviewed)).into());
    }
    // After every gate above, so `--fail-on` (exit 1) wins. trace:STORY-3120 | ai:claude
    if let Some(cause) = bundle
        .adversarial
        .filter(|a| !is_advisory && !a.unchallenged.is_empty())
        .and_then(|a| a.challenger_unavailable)
    {
        return Err(PartialReviewExit(cause).into());
    }

    Ok(())
}

/// Long help for `aida review propose-fixes`.
// trace:STORY-3120 | ai:antigravity
pub(crate) const PROPOSE_FIXES_LONG_HELP: &str = "\
Propose minimal, validated code fixes for confirmed findings in an existing
SARIF 2.1.0 review file.

Common uses:
  aida review propose-fixes --sarif review.sarif --patch fixes.patch
      Propose fixes for confirmed high/critical findings and save a unified patch.
  aida review propose-fixes --sarif review.sarif --finding 1,3 --out review-fixed.sarif
      Propose fixes for specific confirmed findings (1-based) and emit enriched SARIF.
  aida review propose-fixes --sarif review.sarif --min-severity medium --ref main
      Include medium findings against files pinned at `main`.

This command runs inside the same zero-tool sandbox as `aida review prepare`,
reads only git-tracked blobs screened against secret/exclusion rules, validates
every replacement snippet deterministically, and never modifies your working tree.";

/// Clap arguments for `aida review propose-fixes`.
// trace:STORY-3120 | ai:antigravity
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ReviewProposeFixesArgs {
    /// Input SARIF 2.1.0 file produced by a previous review. When omitted,
    /// selects the newest SARIF found in `AIDA_REVIEW_SARIF_DIR`,
    /// `.aida/reviews/`, `.aida/review-telemetry/sarif/`, or the repo root.
    #[clap(long, value_name = "PATH")]
    pub sarif: Option<PathBuf>,

    /// Git revision to read target files from (default: `HEAD`).
    #[clap(long = "ref", value_name = "REV")]
    pub git_ref: Option<String>,

    /// Minimum severity to propose fixes for: `low`, `medium`, `high`, or
    /// `critical` (default: `high`). Ignored when `--finding` selects specific
    /// finding indices.
    #[clap(long, value_name = "SEVERITY")]
    pub min_severity: Option<String>,

    /// 1-based index(es) of confirmed findings from the SARIF file to target
    /// (comma-separated or repeatable, e.g. `--finding 1,3`).
    #[clap(long, value_name = "INDICES", value_delimiter = ',')]
    pub finding: Vec<usize>,

    /// Which agent proposes fixes: `claude`, `codex`, `agy`, `opencode`, or `pi`
    /// (or set AIDA_REVIEW_RUNNER_CMD to run your own command).
    #[clap(long, value_name = "AGENT")]
    pub agent: Option<String>,

    /// Reasoning effort for the fix-proposal pass: low, medium, high, xhigh (claude: max).
    #[clap(long, value_name = "LEVEL")]
    #[clap(help_heading = "Advanced")]
    pub effort: Option<String>,

    /// Model for the fix-proposal pass.
    #[clap(long, value_name = "MODEL")]
    #[clap(help_heading = "Advanced")]
    pub model: Option<String>,

    /// Write an enriched SARIF 2.1.0 file (with standard `fixes` entries) inside
    /// the repository.
    #[clap(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Write validated fixes as a unified `.patch` file inside the repository
    /// (`git apply --check` compatible; never auto-applied).
    #[clap(long, value_name = "PATH")]
    pub patch: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[clap(long)]
    #[clap(help_heading = "Advanced")]
    pub json: bool,
}

pub(crate) const MAX_SARIF_INPUT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProposeFixesOutput {
    sarif_input: String,
    git_ref: String,
    summary: ProposeFixesSummary,
    findings: Vec<RawReviewFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    out_sarif: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    out_patch: Option<String>,
}

/// Execute `aida review propose-fixes --sarif <PATH>`.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn handle_review_propose_fixes(args: &ReviewProposeFixesArgs) -> Result<()> {
    review_propose_fixes(args).map_err(|e| anyhow::anyhow!("{e:#}"))
}

// trace:STORY-3120 | ai:antigravity
fn review_propose_fixes(args: &ReviewProposeFixesArgs) -> Result<()> {
    let min_sev =
        propose_fixes::normalize_fix_min_severity(args.min_severity.as_deref().unwrap_or("high"))?;
    let project_root = find_project_root()?;
    let parent_env = Environment::capture().to_pairs();
    let sarif_path = match &args.sarif {
        Some(p) => p.clone(),
        None => discover_sarif_files(&project_root, &parent_env)
            .into_iter()
            .next()
            .map(|d| d.path)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no SARIF review files found in `AIDA_REVIEW_SARIF_DIR`, `.aida/reviews/`, `.aida/review-telemetry/sarif/`, or repo root; pass `--sarif <PATH>` or run `aida review prepare --run-review`"
                )
            })?,
    };

    let meta = std::fs::metadata(&sarif_path)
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
    let raw_sarif = std::fs::read_to_string(&sarif_path)
        .with_context(|| format!("read SARIF {}", sarif_path.display()))?;
    let sarif_doc: serde_json::Value = serde_json::from_str(&raw_sarif)
        .with_context(|| format!("parse SARIF JSON {}", sarif_path.display()))?;

    let mut findings = extract_confirmed_findings_from_sarif(&sarif_doc);
    let only_indices: Option<BTreeSet<usize>> = if args.finding.is_empty() {
        None
    } else {
        Some(args.finding.iter().copied().collect())
    };
    let eligible =
        propose_fixes::select_eligible_finding_indices(&findings, &min_sev, only_indices.as_ref())?;

    let git_ref = args.git_ref.as_deref().unwrap_or("HEAD");
    let trusted = trusted_review_base(&project_root, git_ref, Some(git_ref))?;
    let excludes = compile_exclusions(&trusted.rules.exclude)?;

    let summary = if eligible.is_empty() {
        ProposeFixesSummary {
            min_severity: min_sev,
            eligible: 0,
            ..Default::default()
        }
    } else {
        let agent = match args.agent.as_deref() {
            Some(a)
                if a.trim().eq_ignore_ascii_case("opencode")
                    || a.trim().eq_ignore_ascii_case("pi") =>
            {
                review_vendor_ext(a).map(Some)?
            }
            other => run_review_agent(other, &trusted, &parent_env)?,
        };
        let mut call = RunnerCall {
            agent,
            checkout: &project_root,
            parent_env: &parent_env,
            pass: "propose-fixes",
            deadline: RUN_DEADLINE,
            stdout_cap: STDOUT_CAP,
            stderr_cap: STDERR_CAP,
            sign_in_elapsed: None,
            tuning: Default::default(),
        };
        ensure_agent_installed(&call)?;
        let flags = (args.effort.as_deref(), args.model.as_deref());
        call.tuning = resolve_for_run(call.vendor(), &parent_env, flags, &trusted)?;
        call.sandbox_check(SIGN_IN_DEADLINE)?;
        call.sign_in_check(SIGN_IN_DEADLINE)?;

        propose_fixes::run_propose_fixes_pass(
            &call,
            &mut findings,
            &min_sev,
            only_indices.as_ref(),
            |path| {
                read_review_source(&project_root, Some(git_ref), path, &excludes)
                    .ok()
                    .flatten()
            },
        )?
    };

    if let Some(out_path) = &args.out {
        let enriched = merge_fixes_into_sarif(&sarif_doc, &findings);
        write_output(
            &project_root,
            out_path,
            &serde_json::to_string_pretty(&enriched)?,
        )
        .with_context(|| format!("write enriched SARIF {}", out_path.display()))?;
    }
    if let Some(patch_path) = &args.patch {
        let patch_text = render_unified_patch_for_fixes(&findings, |path| {
            read_review_source(&project_root, Some(git_ref), path, &excludes)
                .ok()
                .flatten()
        });
        write_output(&project_root, patch_path, &patch_text)
            .with_context(|| format!("write patch {}", patch_path.display()))?;
    }

    let payload = ProposeFixesOutput {
        sarif_input: sarif_path.display().to_string(),
        git_ref: git_ref.to_string(),
        summary: summary.clone(),
        findings: findings.clone(),
        out_sarif: args.out.as_ref().map(|p| p.display().to_string()),
        out_patch: args.patch.as_ref().map(|p| p.display().to_string()),
    };

    if args.json || crate::output_format_is_json() {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("# AIDA Proposed Fixes\n");
        println!("- **SARIF input**: {}", code_span(&payload.sarif_input));
        println!("- **Target ref**: {}", code_span(&payload.git_ref));
        println!(
            "- **Confirmed findings**: {} | **Eligible** (`>= {}`): {} | **Applied**: {} | **Rejected**: {}",
            findings.len(),
            summary.min_severity,
            summary.eligible,
            summary.applied,
            summary.rejected.len()
        );
        if let Some(out_sarif) = &payload.out_sarif {
            println!("- **Enriched SARIF**: {}", code_span(out_sarif));
        }
        if let Some(out_patch) = &payload.out_patch {
            println!(
                "- **Unified patch**: {} (validate with `git apply --check {}`)",
                code_span(out_patch),
                out_patch
            );
        }
        println!();
        for (idx, f) in findings.iter().enumerate() {
            if f.suggestion_code
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                print!(
                    "{}",
                    finding_markdown(&format!("- **Fix #{}**", idx + 1), f)
                );
            }
        }
        if !summary.rejected.is_empty() {
            println!("\n## Skipped / Rejected Proposals\n");
            for rej in &summary.rejected {
                println!("- Finding #{}: {}", rej.index, code_span(&rej.reason));
            }
        }
    }

    if let Some(cause) = summary.unavailable {
        anyhow::bail!("propose-fixes pass unavailable: {cause}");
    }
    Ok(())
}

/// Long help for `aida review waivers`.
// trace:STORY-3120 | ai:antigravity
pub(crate) const WAIVERS_LONG_HELP: &str = "\
Audit all in-code `aida-review:allow(<category>) -- <reason>` waivers across
tracked source files in the repository.

Common uses:
  aida review waivers
      List every accepted risk waiver at HEAD and flag any malformed markers.
  aida review waivers --from main
      Highlight waivers newly introduced since `main` (audit required).
  aida review waivers --category security --write waivers-security.md
      Export a Markdown security-waiver register inside the repository.

This command is 100% deterministic (zero LLM calls), reads pinned git blobs
screened against credential/exclusion rules, and works in standalone Git repos.";

/// Clap arguments for `aida review waivers`.
// trace:STORY-3120 | ai:antigravity
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ReviewWaiversArgs {
    /// Git revision to scan (default: `HEAD`).
    #[clap(long = "ref", value_name = "REV")]
    pub git_ref: Option<String>,

    /// Optional base ref (e.g. `main`) to distinguish newly added waivers from
    /// established base-branch waivers.
    #[clap(long, value_name = "REF")]
    pub from: Option<String>,

    /// Filter report to a specific category (e.g. `security`, `bug`, `race`, `perf`).
    #[clap(long, value_name = "CATEGORY")]
    pub category: Option<String>,

    /// Emit machine-readable JSON output.
    #[clap(long)]
    pub json: bool,

    /// Write report inside the repository (relative paths start at the project root).
    #[clap(long, value_name = "PATH")]
    pub write: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct WaiversReportJson {
    git_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_ref: Option<String>,
    waivers: Vec<InCodeWaiver>,
    malformed: Vec<MalformedWaiver>,
}

/// Resolve the local git `user.name` (falling back to `"reviewer"`) for team feedback attribution.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn git_user_identity(project_root: &Path) -> String {
    if let Ok(raw) = git_bytes(
        project_root,
        &[OsStr::new("config"), OsStr::new("user.name")],
    ) {
        let name = String::from_utf8_lossy(&raw).trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    "reviewer".to_string()
}

/// Execute `aida review waivers`.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn handle_review_waivers(args: &ReviewWaiversArgs) -> Result<()> {
    review_waivers(args).map_err(|e| anyhow::anyhow!("{e:#}"))
}

// trace:STORY-3120 | ai:antigravity
fn review_waivers(args: &ReviewWaiversArgs) -> Result<()> {
    let project_root = find_project_root()?;
    let git_ref = args.git_ref.as_deref().unwrap_or("HEAD");
    let rules_cfg = committed_review_rules(&project_root, args.from.as_deref().or(Some(git_ref)))?;
    let excludes = compile_exclusions(&rules_cfg.exclude)?;

    let raw_list = git_bytes(
        &project_root,
        &[
            OsStr::new("ls-tree"),
            OsStr::new("-r"),
            OsStr::new("-z"),
            OsStr::new("--name-only"),
            OsStr::new("--end-of-options"),
            OsStr::new(git_ref),
        ],
    )?;

    let cat_filter = args
        .category
        .as_deref()
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty());

    let mut waivers = Vec::new();
    let mut malformed = Vec::new();

    for raw_path in raw_list.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let encoded = encode_path(raw_path);
        let Ok(Some(content)) =
            read_review_source(&project_root, Some(git_ref), &encoded, &excludes)
        else {
            continue;
        };
        if !content.contains("aida-review:allow") {
            continue;
        }
        let base_content = args.from.as_deref().and_then(|base_ref| {
            read_review_source(&project_root, Some(base_ref), &encoded, &excludes)
                .ok()
                .flatten()
        });
        let (mut file_waivers, file_malformed) =
            classify_waivers_against_base(&encoded, &content, base_content.as_deref());
        if let Some(ref want) = cat_filter {
            file_waivers.retain(|w| w.category.eq_ignore_ascii_case(want));
        }
        waivers.extend(file_waivers);
        malformed.extend(file_malformed);
    }

    let payload = WaiversReportJson {
        git_ref: git_ref.to_string(),
        from_ref: args.from.clone(),
        waivers,
        malformed,
    };

    let rendered = if args.json || crate::output_format_is_json() {
        serde_json::to_string_pretty(&payload)?
    } else {
        render_waivers_report_markdown(
            &payload.waivers,
            &payload.malformed,
            &payload.git_ref,
            payload.from_ref.as_deref(),
        )
    };

    if let Some(write_path) = &args.write {
        write_output(&project_root, write_path, &rendered)?;
    } else {
        println!("{rendered}");
    }
    Ok(())
}

// trace:TASK-3977 BUG-2808 | ai:codex
fn write_json_report(path: &Path, explicit_json: bool, global_json: bool) -> bool {
    explicit_json
        || path
            .extension()
            .map_or(global_json, |ext| ext.eq_ignore_ascii_case("json"))
}

pub(crate) fn open_confined_output_dir_labeled(
    root: &Path,
    path: &Path,
    create_parents: bool,
    outside_label: &str,
    label: &str,
) -> Result<(PinnedDir, std::ffi::OsString)> {
    use std::path::Component;

    let relative = if path.is_absolute() {
        path.strip_prefix(root)
            .map_err(|_| anyhow::anyhow!("{outside_label} outside repository"))?
    } else {
        path
    };
    let name = relative
        .file_name()
        .with_context(|| format!("{label} requires a file name"))?
        .to_os_string();
    anyhow::ensure!(
        relative
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "{label} escapes repository"
    );
    anyhow::ensure!(
        !path.components().any(|c| c.as_os_str() == ".git"),
        "{label} refuses Git metadata"
    );
    let destination = root.canonicalize()?.join(relative);
    for flag in ["--absolute-git-dir", "--git-common-dir"] {
        let output = git_text(root, &["rev-parse", "--path-format=absolute", flag])?;
        let metadata = Path::new(output.strip_suffix('\n').context("invalid git directory")?)
            .canonicalize()?;
        anyhow::ensure!(
            !destination.starts_with(metadata),
            "{label} refuses Git metadata"
        );
    }
    let parents = relative.parent().into_iter().flat_map(Path::components);
    let dir = confined_dir(
        root,
        parents.filter_map(|c| match c {
            Component::Normal(part) => Some(part),
            _ => None,
        }),
        create_parents,
    )?;
    Ok((dir, name))
}

/// Open and pin the repository-confined parent directory of `path` using the exact
/// same Git-metadata refusal (`--absolute-git-dir` and `--git-common-dir`) and
/// component-by-component `O_NOFOLLOW` traversal as [`write_output`].
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn open_confined_output_dir(root: &Path, path: &Path) -> Result<PinnedDir> {
    Ok(open_confined_output_dir_labeled(root, path, false, "output path", "output path")?.0)
}

// trace:TASK-3862 BUG-2802 | ai:codex
pub(crate) fn write_output(root: &Path, path: &Path, text: &str) -> Result<()> {
    let (dir, name) = open_confined_output_dir_labeled(root, path, true, "output path", "--write")?;
    replace_output_mode(&dir, &name, text.as_bytes(), true)
}

/// Write a brand-new repo-confined output file atomically without overwriting
/// any existing destination (`linkat` fails with `EEXIST` if `path` exists).
// trace:STORY-3120 | ai:antigravity
pub(crate) fn write_output_no_overwrite(root: &Path, path: &Path, text: &str) -> Result<()> {
    let (dir, name) =
        open_confined_output_dir_labeled(root, path, true, "output path", "output path")?;
    replace_output_mode(&dir, &name, text.as_bytes(), false)
}

fn check_output_leaf(dir: &PinnedDir, name: &OsStr) -> Result<()> {
    match fd_fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => Ok(()),
        Ok(_) => anyhow::bail!("--write destination must be a regular file"),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Replace `name` beneath `dir` via a temporary file and `renameat`.
///
/// Each distinct step (leaf check, temp create, write, fsync, rename, failure
/// cleanup) is preceded by its own [`PinnedDir::verify_confined`], and each
/// mutating step is followed by [`PinnedDir::verify_write`]: a directory moved
/// out of the repository between two steps refuses the next step rather than
/// carrying on through the moved handle. The failure cleanup (unlinking the
/// temp file) is itself an unlink beneath the directory, so it is skipped once
/// the directory is outside (an orphaned temp file left in a moved-out
/// directory is preferred over mutating outside the checkout), and a cleanup
/// unlink that succeeds is verified afterwards like any other write.
// trace:BUG-2802 | ai:claude
#[cfg(test)]
fn replace_output(dir: &PinnedDir, name: &OsStr, text: &str) -> Result<()> {
    replace_output_mode(dir, name, text.as_bytes(), true)
}

fn replace_output_mode(dir: &PinnedDir, name: &OsStr, bytes: &[u8], overwrite: bool) -> Result<()> {
    dir.verify_confined()?;
    if overwrite {
        check_output_leaf(dir, name)?;
    } else {
        match fd_fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "archive destination already exists (refusing to overwrite): {}",
                        name.to_string_lossy()
                    ),
                )
                .into());
            }
            Err(e) => return Err(e.into()),
        }
    }
    let tmp = format!(".review-{}.tmp", uuid::Uuid::new_v4());
    dir.verify_confined()?;
    let mut file = std::fs::File::from(fd_fs::openat(
        dir,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let placed = (|| -> std::io::Result<()> {
        dir.verify_write()?;
        confined_step("replace:created");
        dir.verify_confined()?;
        confined_write_all(dir, &mut file, bytes, "replace:write")?;
        confined_step("replace:written");
        dir.verify_confined()?;
        file.sync_all()?;
        confined_step("replace:synced");
        dir.verify_confined()?;
        if overwrite {
            // renameat operates on directory entries and never follows a leaf link.
            fd_fs::renameat(dir, tmp.as_str(), dir, name)?;
        } else {
            // linkat fails atomically with EEXIST if `name` was created concurrently,
            // guaranteeing no existing archive file is ever overwritten.
            fd_fs::linkat(dir, tmp.as_str(), dir, name, AtFlags::empty())?;
            let _ = fd_fs::unlinkat(dir, tmp.as_str(), AtFlags::empty());
        }
        dir.verify_write()
    })();
    if let Err(failed) = placed {
        // Only clean up while the directory is still inside the repository;
        // the rename may already have consumed the temp name, so a failed
        // unlink (ENOENT or otherwise) is ignored. A SUCCESSFUL unlink is a
        // mutation, so confinement is verified again after it and a directory
        // that left the repository in between is reported, not discarded.
        if dir.is_confined() {
            confined_step("replace:cleanup");
            if fd_fs::unlinkat(dir, tmp.as_str(), AtFlags::empty()).is_ok() {
                dir.verify_write()
                    .with_context(|| format!("cleaning up after a failed replace: {failed}"))?;
            }
        }
        return Err(failed.into());
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Test-only hook run between the internal steps of the confined output
    /// helpers, so a regression can move the pinned directory mid-helper.
    #[allow(clippy::type_complexity)]
    static CONFINED_STEP_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> =
        const { std::cell::RefCell::new(None) };
}

/// A step boundary inside a confined helper; a no-op outside tests.
#[inline]
fn confined_step(_label: &str) {
    #[cfg(test)]
    CONFINED_STEP_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(_label);
        }
    });
}

/// Append `line` (followed by `\n`) to a repository-confined file without
/// rewriting existing contents. Enforces the same symlink-free `confined_dir`
/// and Git-metadata boundaries as [`write_output`].
// trace:STORY-3120 | ai:antigravity
fn append_output_line(root: &Path, path: &Path, line: &str) -> Result<()> {
    let (dir, name) = open_confined_output_dir_labeled(root, path, true, "--write", "--write")?;
    append_output_at(&dir, &name, line)
}

/// Each step (leaf check, open/create, write) gets its own pre-check, and the
/// create and the write each get a post-check, as in [`replace_output`].
// trace:BUG-2802 | ai:claude
fn append_output_at(dir: &PinnedDir, name: &OsStr, line: &str) -> Result<()> {
    dir.verify_confined()?;
    check_output_leaf(dir, name)?;
    dir.verify_confined()?;
    let mut file = std::fs::File::from(fd_fs::openat(
        dir,
        name,
        OFlags::WRONLY
            | OFlags::CREATE
            | OFlags::APPEND
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o666),
    )?);
    // O_CREAT may have created the leaf: post-check the create.
    dir.verify_write()?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "--write destination must be a regular file"
    );
    let mut row = String::with_capacity(line.len() + 1);
    row.push_str(line.trim_end_matches('\n'));
    row.push('\n');
    confined_step("append:opened");
    dir.verify_confined()?;
    confined_write_all(dir, &mut file, row.as_bytes(), "append:write")?;
    Ok(())
}

/// `write_all` beneath `dir`, post-checked on EVERY outcome. A `write_all`
/// error can follow a successful partial write, so the confinement recheck
/// also runs on the error path: a directory that left the repository during
/// the write is reported as an unconfined write (with the I/O error kept as
/// context), never as the bare I/O error alone.
// trace:BUG-2802 | ai:claude
fn confined_write_all(
    dir: &PinnedDir,
    file: &mut std::fs::File,
    bytes: &[u8],
    _label: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(test)]
    let written = CONFINED_WRITE_FAULT.with(|fault| match fault.borrow_mut().as_mut() {
        Some(fault) => fault(_label, file, bytes),
        None => file.write_all(bytes),
    });
    #[cfg(not(test))]
    let written = file.write_all(bytes);
    match (written, dir.verify_write()) {
        (Ok(()), checked) => checked,
        (Err(io), Ok(())) => Err(io),
        (Err(io), Err(unconfined)) => Err(std::io::Error::new(
            unconfined.kind(),
            format!("{unconfined} (the write also failed: {io})"),
        )),
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only replacement for the `write_all` inside [`confined_write_all`],
    /// so a regression can inject a write error after a partial write.
    #[allow(clippy::type_complexity)]
    static CONFINED_WRITE_FAULT: std::cell::RefCell<
        Option<Box<dyn FnMut(&str, &mut std::fs::File, &[u8]) -> std::io::Result<()>>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn resolve_comparison_endpoints(
    project_root: &Path,
    args: &ReviewPrepareArgs,
) -> Result<(String, Option<String>, Option<String>, Option<String>)> {
    let (mode, base, head, mb, _) =
        resolve_comparison_endpoints_with_pr_context(project_root, args)?;
    Ok((mode, base, head, mb))
}

fn resolve_comparison_endpoints_with_pr_context(
    project_root: &Path,
    args: &ReviewPrepareArgs,
) -> Result<(
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<(String, String)>,
)> {
    if args.scan {
        for p in &args.path {
            crate::git_arg_guard::reject_option_like("--path", p)?;
        }
        let head_sha = git_rev_parse(project_root, "HEAD").ok();
        return Ok(("scan".to_string(), head_sha, None, None, None));
    }

    if let Some(commit) = &args.commit {
        crate::git_arg_guard::reject_option_like("--commit", commit)?;
        let head_sha = git_rev_parse(project_root, &format!("{commit}^{{commit}}"))?;
        // Raw headers retain parents hidden by shallow revision traversal.
        let raw = git_text(
            project_root,
            &["show", "-s", "--format=raw", &head_sha, "--"],
        )?;
        let parent = raw
            .lines()
            .take_while(|line| !line.is_empty())
            .find_map(|line| line.strip_prefix("parent "));
        let parent_sha = match parent {
            Some(parent) => git_rev_parse(project_root, &format!("{parent}^{{commit}}"))
                .context("commit parent unavailable")?,
            None => git_text(project_root, &["hash-object", "-t", "tree", "/dev/null"])?
                .trim()
                .to_owned(),
        };
        return Ok((
            "commit".to_string(),
            Some(parent_sha.clone()),
            Some(head_sha),
            Some(parent_sha),
            None,
        ));
    }

    if let Some(from) = &args.from {
        crate::git_arg_guard::reject_option_like("--from", from)?;
        let to = args.to.as_deref().unwrap_or("HEAD");
        crate::git_arg_guard::reject_option_like("--to", to)?;
        let head_sha = git_rev_parse(project_root, to)?;
        let mb = git_merge_base(project_root, from, &head_sha)?;
        return Ok((
            "range".to_string(),
            Some(from.clone()),
            Some(head_sha),
            Some(mb),
            None,
        ));
    }

    if let Some(pr_n) = args.pr {
        let reader = pr_forge(project_root)?;
        let meta = reader.change_metadata(pr_n, &mut crate::network_retry::NoopSink)?;
        let (head, mb) = pr_comparison(project_root, &meta.base_ref, &meta.head_sha)?;
        return Ok((
            "range".into(),
            Some(meta.base_ref),
            Some(head),
            Some(mb),
            Some((meta.title, meta.head_ref)),
        ));
    }

    let head_sha = git_rev_parse(project_root, "HEAD").ok();
    Ok(("workspace".to_string(), head_sha, None, None, None))
}

/// The origin's forge client, pinned to the origin repository on GitHub. It
/// reads `--pr` metadata and posts `--post-comment`, so no raw forge CLI or
/// HTTP call with ambient tokens is made here.
// trace:TASK-3862 STORY-3120 | ai:claude
fn pr_forge(project_root: &Path) -> Result<Box<dyn crate::forge::Forge>> {
    let forge = detect_forge_from_origin(project_root).context("cannot resolve PR forge")?;
    Ok(match forge.forge_kind() {
        crate::forge::ForgeKind::GitHub => {
            Box::new(crate::forge::GitHubForge::for_review(project_root)?)
        }
        kind => crate::forge::forge_for_kind(project_root, kind),
    })
}

/// Post the bundle on change `pr` through `forge`, capped by
/// [`comment_markdown`]; `full_report` names where the whole report is.
// trace:STORY-3120 | ai:claude
pub(crate) fn post_review_comment(
    forge: &dyn crate::forge::Forge,
    pr: u64,
    bundle: &ReviewPreparationBundle,
    full_report: &str,
) -> Result<()> {
    // Only refuse when external tracker context reached a review producer or
    // imported findings are present; report-only runs already redact external
    // tracker prose in `report_pieces` and never send it to a model prompt.
    let has_review_producer_or_findings = bundle.anchored_findings.is_some()
        || bundle.adversarial.is_some()
        || bundle.resolved_runner_program.is_some()
        || bundle.second_finder_program.is_some()
        || bundle.propose_fixes.is_some();
    if has_review_producer_or_findings {
        crate::review_work_items::ensure_no_external_work_items_for_post(&bundle.linked_specs)?;
    }
    let change = crate::forge::ChangeRef {
        id: pr,
        url: String::new(),
        branch: String::new(),
        base: String::new(),
        title: None,
    };
    forge
        .comment(&change, &comment_markdown(bundle, full_report))
        .with_context(|| format!("post review comment on change {pr}"))
}

// trace:TASK-3862 | ai:codex
fn pr_comparison(root: &Path, base: &str, head: &str) -> Result<(String, String)> {
    anyhow::ensure!(
        crate::forge::is_full_commit_sha(head),
        "invalid forge head SHA"
    );
    let base_ref = format!("refs/remotes/origin/{base}");
    git_text(root, &["check-ref-format", &base_ref])?;
    let resolved = git_rev_parse(root, &format!("{head}^{{commit}}"))?;
    anyhow::ensure!(
        resolved.eq_ignore_ascii_case(head),
        "forge head SHA mismatch"
    );
    let mb = git_merge_base(root, &base_ref, &resolved)?;
    Ok((resolved, mb))
}

// trace:STORY-4170 | ai:codex
pub(crate) fn publication_work_items(
    root: &Path,
    change: &crate::forge::ChangeMetadata,
) -> Result<crate::review_comments::WorkItemContext> {
    use crate::review_work_items as wi;
    let cfg = wi::EffectiveWorkItemConfig::load_for_publication(root)?;
    if !cfg.enabled {
        return Ok((Vec::new(), cfg.jira_projects));
    }
    anyhow::ensure!(
        git_text(root, &["rev-parse", "--is-shallow-repository"])?.trim() != "true",
        "the local history is shallow, so commit subjects may be missing"
    );
    let (head, base) = pr_comparison(root, &change.base_ref, &change.head_sha)
        .context("Could not read the change head and merge base")?;
    let range = format!("{base}..{head}");
    let args = ["log", "--format=%s", &range, "--"];
    let subjects = git_text(root, &args).context("Could not read change commit subjects")?;
    let snapshot =
        wi::AidaStoreSnapshot::read(root, true).context("Could not read the AIDA store")?;
    let corpus = format!("{}\n{}\n{subjects}", change.title, change.head_ref);
    let linked = wi::extract_work_item_keys(&corpus, &cfg.jira_projects)
        .into_iter()
        .filter(|key| wi::could_ask_tracker(root, key, &cfg, &snapshot))
        .map(|spec_id| LinkedSpecAcceptance {
            spec_id,
            external_provider: Some("tracker".into()),
            ..LinkedSpecAcceptance::default()
        })
        .collect();
    Ok((linked, cfg.jira_projects))
}

/// Per-batch runner deadline for `--run-review`.
pub(crate) const RUN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// Bound on the codex sign-in check that runs before the first batch.
// trace:TASK-3955 | ai:claude
pub(crate) const SIGN_IN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

/// The trusted base for `--run-review`: the merge base of the target (the
/// forge's with `--pr`, `--from` otherwise) and the reviewed head. Workspace,
/// scan and commit modes have no base the change cannot choose, so they refuse.
// trace:STORY-3120 | ai:claude
fn run_review_base<'a>(mode: &str, merge_base: Option<&'a str>) -> Result<&'a str> {
    match (mode, merge_base) {
        ("range", Some(base)) => Ok(base),
        // A new user's first try: say what to do. trace:TASK-3958 | ai:claude
        ("workspace", _) => anyhow::bail!(
            "--run-review reviews committed work against a base branch: commit your change, \
             then run `aida review prepare --run-review --from main` (or your base branch); \
             to list uncommitted changes without an agent review, run `aida review prepare` \
             without --run-review"
        ),
        _ => anyhow::bail!(
            "--run-review needs a base branch to compare against: use --from <base branch> \
             (for example --from main) or --pr <number> instead"
        ),
    }
}

/// Reviewable renames whose old path passes every inventory exclusion
/// (secret, substrate, generated, user pattern); only those old paths reach
/// a runner's diff. Inventory already drops such renames; this keeps the
/// prompt safe on its own.
// trace:STORY-3120 | ai:claude
fn rename_sources<'a>(
    inventory: &'a ClassifiedInventory,
    excludes: &[(&str, CompiledGlob)],
) -> BTreeMap<&'a str, &'a str> {
    (inventory.reviewable_files.iter())
        .filter_map(|f| Some((f.path.as_str(), f.old_path.as_deref()?)))
        .filter(|(_, old)| !raw_review_path_excluded(&decode_path(old), excludes))
        .collect()
}

fn ensure_in_inventory(inventory: &ClassifiedInventory, found: &[RawReviewFinding]) -> Result<()> {
    let allowed: BTreeSet<_> = inventory
        .reviewable_files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    for finding in found {
        // trace:TASK-3320 STORY-3120 | ai:claude
        anyhow::ensure!(
            aida_core::review_engine::classify_raw_path_exclusion(&decode_path(&finding.path), &[])
                != Some(aida_core::review_engine::ExclusionReason::SecretSensitivePath),
            "finding cites a credential path, which review never reads: {:?}",
            finding.path
        );
        anyhow::ensure!(
            allowed.contains(finding.path.as_str()),
            "finding path outside reviewable inventory: {:?}",
            finding.path
        );
    }
    Ok(())
}

const PROMPT_HEAD: &str = "Review this batch of a code change for defects. Report only \
files listed below (when a listed file calls a buggy helper or updates an unused/deprecated \
symbol while leaving an active sibling untouched, anchor the finding on the listed file that \
introduces or relies on it). Check for: data races across lock/unlock boundaries and helper \
calls, edits to symbols with 0 external callers that miss the active sibling implementation, \
and bugs in called helpers or duplicate helpers in the same package. Calibrate severity: defects \
that break core change behavior, corrupt data, cause races/crashes, break clean builds, or fail \
open on security/auth are `high` or `critical`. Reply with JSON only: {\"findings\":[{\"path\":\"<listed file>\",\
\"severity\":\"critical|high|medium|low\",\"category\":\"bug|security|race|perf|untested-path\",\
\"message\":\"...\",\"existing_code\":\"verbatim lines from the new file\"}],\
\"files\":[{\"path\":\"<listed file>\",\"status\":\"reviewed\"}]}\n\n";

/// True when `line` looks like a function/method declaration for `name` (not a call site)
/// across Go, Rust, C#, Java, Kotlin, TypeScript/JavaScript, Python, PHP, and C/C++.
// trace:STORY-3120 | ai:antigravity
fn is_function_definition_line(line: &str, name: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('#')
        || trimmed.starts_with("--")
    {
        return false;
    }
    let needle_paren = format!("{name}(");
    let needle_gen = format!("{name}<");
    let pos = trimmed.find(&needle_paren).or_else(|| {
        trimmed
            .find(&needle_gen)
            .filter(|&p| trimmed[p..].contains('('))
    });
    let Some(pos) = pos else {
        return false;
    };
    let prefix = &trimmed[..pos];
    if let Some(prev) = prefix.as_bytes().last() {
        if prev.is_ascii_alphanumeric() || *prev == b'_' || *prev == b'.' || *prev == b'>' {
            return false;
        }
    }
    if prefix.ends_with("->") || prefix.ends_with("?.") || prefix.ends_with("::") {
        return false;
    }
    const DECL_PREFIXES: &[&str] = &[
        "func ",
        "fn ",
        "pub ",
        "pub(",
        "async ",
        "def ",
        "function ",
        "export ",
        "private ",
        "protected ",
        "public ",
        "internal ",
        "static ",
        "override ",
        "virtual ",
        "abstract ",
        "sealed ",
        "extern ",
        "suspend ",
        "fun ",
        "inline ",
        "constexpr ",
    ];
    if DECL_PREFIXES.iter().any(|kw| trimmed.starts_with(kw)) {
        return true;
    }
    if (trimmed.starts_with("const ") || trimmed.starts_with("let "))
        && (trimmed.contains("=>") || trimmed.contains("= function"))
    {
        return true;
    }
    // Bare method definition inside a class/impl (e.g. TS/JS/C++ `renderShape(x) {`).
    if !trimmed.contains(';')
        && (trimmed.ends_with('{') || trimmed.ends_with(')') || trimmed.ends_with("=>"))
        && !prefix.contains('=')
        && !prefix.contains('(')
        && !prefix.contains('.')
        && !trimmed.starts_with("if ")
        && !trimmed.starts_with("if(")
        && !trimmed.starts_with("for ")
        && !trimmed.starts_with("for(")
        && !trimmed.starts_with("while ")
        && !trimmed.starts_with("while(")
        && !trimmed.starts_with("switch ")
        && !trimmed.starts_with("return ")
        && !trimmed.starts_with("await ")
        && !trimmed.starts_with("throw ")
        && !trimmed.starts_with("new ")
    {
        return true;
    }
    false
}

/// Extract distinctive called function/method identifiers (`fooBar(`, `x.FooBar(`) from source lines.
// trace:STORY-3120 | ai:antigravity
fn extract_called_identifiers<'a>(
    lines: impl Iterator<Item = &'a str>,
    min_len: usize,
    require_multi_word: bool,
) -> Vec<String> {
    const COMMON_CALLEES: &[&str] = &[
        "return",
        "switch",
        "select",
        "sizeof",
        "typeof",
        "string",
        "format",
        "append",
        "delete",
        "assert",
        "expect",
        "println",
        "printf",
        "sprintf",
        "errorf",
        "fprintf",
        "unwrap",
        "toString",
        "toLowerCase",
        "toUpperCase",
        "indexOf",
        "lastIndexOf",
        "forEach",
        "substring",
        "startsWith",
        "endsWith",
        "replaceAll",
        "trimStart",
        "trimEnd",
        "padStart",
        "padEnd",
        "isEmpty",
        "IsNullOrEmpty",
        "IsNullOrWhiteSpace",
        "GetBytes",
        "WriteLine",
        "ReadLine",
        "ToArray",
        "ToList",
        "ToString",
        "ContainsKey",
        "TryGetValue",
        "GetOrDefault",
        "addEventListener",
        "removeEventListener",
        "querySelector",
        "createElement",
        "getElementById",
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "hasOwnProperty",
        "defineProperty",
        "stringify",
        "preventDefault",
        "stopPropagation",
        "toHaveBeenCalled",
        "toHaveBeenCalledWith",
        "toStrictEqual",
        "toEqual",
        "toContain",
        "assertEquals",
        "assertTrue",
        "assertFalse",
        "assertNotNull",
        "unwrap_or",
        "unwrap_or_else",
        "ok_or_else",
        "push_str",
        "starts_with",
        "ends_with",
        "strip_prefix",
        "strip_suffix",
        "to_string",
        "to_owned",
        "as_bytes",
        "is_empty",
        "iter_mut",
        "into_iter",
        "filter_map",
    ];
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for line in lines {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let end = i;
                let followed_by_call = i < bytes.len() && bytes[i] == b'(';
                if followed_by_call && end > start {
                    let name = &line[start..end];
                    let is_multi_word =
                        name.contains('_') || name.bytes().skip(1).any(|b| b.is_ascii_uppercase());
                    if name.len() >= min_len
                        && name.len() <= 56
                        && (!require_multi_word || is_multi_word)
                        && !COMMON_CALLEES.contains(&name)
                        && seen.insert(name.to_owned())
                    {
                        out.push(name.to_owned());
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    out
}

/// For a large file split across multiple patch windows, attach bounded bodies of same-file
/// helpers/methods called from this window whose definitions live outside `part.start..=part.end`.
/// Prevents split-window blindness (for example a lock/unlock in window 1 calling a helper in
/// window 2 that reads shared fields without holding the lock).
// trace:STORY-3120 | ai:antigravity
fn collect_cross_window_same_file_helpers(
    path: &str,
    part: &PatchWindow,
    full_text: &str,
) -> String {
    const MAX_HELPERS: usize = 12;
    const MAX_HELPER_LINES: usize = 55;
    const MAX_TOTAL_BYTES: usize = 10_240;

    let called = extract_called_identifiers(
        part.body
            .lines()
            .filter_map(|l| l.strip_prefix('+').or_else(|| l.strip_prefix(' '))),
        6,
        true,
    );
    if called.is_empty() {
        return String::new();
    }
    let called_set: BTreeSet<&str> = called.iter().map(String::as_str).collect();
    let all_lines: Vec<&str> = full_text.lines().collect();
    if all_lines.is_empty() {
        return String::new();
    }

    let mut sections: Vec<String> = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let mut total_bytes = 0usize;

    for (idx, line) in all_lines.iter().enumerate() {
        if sections.len() >= MAX_HELPERS || total_bytes >= MAX_TOTAL_BYTES {
            break;
        }
        let line_no = idx + 1;
        if line_no >= part.start && line_no <= part.end {
            continue;
        }
        let matched = called_set
            .iter()
            .copied()
            .find(|name| !seen_names.contains(*name) && is_function_definition_line(line, name));
        let Some(name) = matched else {
            continue;
        };
        seen_names.insert(name.to_owned());

        let base_indent = line.len() - line.trim_start().len();
        let mut snippet = String::new();
        let mut saw_open_brace = false;
        let end_idx = (idx + MAX_HELPER_LINES).min(all_lines.len());
        for (j, body_line) in all_lines[idx..end_idx].iter().enumerate() {
            let cur_no = idx + j + 1;
            snippet.push_str(&format!("L{cur_no}: {body_line}\n"));
            if body_line.contains('{') {
                saw_open_brace = true;
            }
            if j > 0 && saw_open_brace {
                let t = body_line.trim();
                let ind = body_line.len() - body_line.trim_start().len();
                if t == "}" && ind <= base_indent {
                    break;
                }
            }
        }
        let block = format!(
            "### Helper `{name}` in {} (starting line {line_no})\n{}\n",
            code_span(path),
            fenced(&snippet)
        );
        if total_bytes + block.len() > MAX_TOTAL_BYTES {
            let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
            if remaining >= 256 {
                let mut cut = remaining;
                while cut > 0 && !block.is_char_boundary(cut) {
                    cut -= 1;
                }
                sections.push(format!("{}\n... (truncated)\n", &block[..cut]));
            }
            break;
        }
        total_bytes += block.len();
        sections.push(block);
    }

    if sections.is_empty() {
        return String::new();
    }
    format!(
        "## Same-File Helper Definitions Outside This Window (Read-Only Reference)\n\
         The functions/methods below are defined elsewhere in {} and called from this window. \
         Verify lock/unlock discipline, state mutation, and error handling across the call boundary:\n\n{}",
        code_span(path),
        sections.join("\n")
    )
}

/// Safely extract a 1-based line window around `line_no` within `lines`,
/// returning `None` when `line_no` is 0 or lies past `lines.len()` (for example
/// when a `git grep` match falls past a bounded `LOOKUP_BLOB_BYTES_CAP` prefix read).
// trace:BUG-2856 | ai:antigravity
fn slice_line_window<'a>(
    lines: &'a [&'a str],
    line_no: usize,
    before: usize,
    after: usize,
) -> Option<(usize, usize, &'a [&'a str])> {
    if lines.is_empty() || line_no == 0 || line_no > lines.len() {
        return None;
    }
    let start = line_no.saturating_sub(before).max(1);
    let end = line_no.saturating_add(after).min(lines.len());
    Some((start, end, &lines[start - 1..end]))
}

/// Safely extract up to `max_lines` 1-based lines starting `before` lines before
/// `line_no` (clamped to line 1), preserving the full `max_lines` window even when
/// `line_no` is near the top of the file. Returns `None` when `line_no` is 0 or
/// lies past `lines.len()`.
// trace:BUG-2856 | ai:antigravity
fn slice_line_window_capped<'a>(
    lines: &'a [&'a str],
    line_no: usize,
    before: usize,
    max_lines: usize,
) -> Option<(usize, usize, &'a [&'a str])> {
    if lines.is_empty() || line_no == 0 || line_no > lines.len() || max_lines == 0 {
        return None;
    }
    let start = line_no.saturating_sub(before).max(1);
    let end = start
        .saturating_add(max_lines.saturating_sub(1))
        .min(lines.len());
    Some((start, end, &lines[start - 1..end]))
}

/// Collapse a single `git grep` fallback line to a bounded one-line preview of at
/// most `max_bytes` UTF-8 bytes (including any `...` truncation markers) when the
/// matching line falls past or is cut by the `LOOKUP_BLOB_BYTES_CAP` blob prefix.
/// When `needle` lies past the leading preview window, centers the bounded preview
/// around `needle` so the matched text itself is preserved.
// trace:BUG-2856 | ai:antigravity
fn truncate_lookup_line_around(raw: &str, max_bytes: usize, needle: Option<&str>) -> String {
    const MARKER: &str = "...";
    let single = raw.trim_end_matches(['\r', '\n']);
    if single.len() <= max_bytes {
        return single.to_owned();
    }
    if max_bytes <= MARKER.len() {
        let mut cut = max_bytes;
        while cut > 0 && !single.is_char_boundary(cut) {
            cut -= 1;
        }
        return single[..cut].to_owned();
    }
    if let Some(n) = needle.filter(|n| !n.is_empty()) {
        if let Some(pos) = single.find(n) {
            let prefix_budget = max_bytes - MARKER.len();
            if pos + n.len() > prefix_budget && max_bytes > MARKER.len() * 2 {
                let inner_budget = max_bytes - MARKER.len() * 2;
                let lead = inner_budget.saturating_sub(n.len()) / 2;
                let mut lo = pos.saturating_sub(lead);
                while lo < single.len() && !single.is_char_boundary(lo) {
                    lo += 1;
                }
                let mut hi = (lo + inner_budget).min(single.len());
                while hi > lo && !single.is_char_boundary(hi) {
                    hi -= 1;
                }
                return if hi == single.len() {
                    format!("{MARKER}{}", &single[lo..hi])
                } else {
                    format!("{MARKER}{}{MARKER}", &single[lo..hi])
                };
            }
        }
    }
    let mut cut = max_bytes - MARKER.len();
    while cut > 0 && !single.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{MARKER}", &single[..cut])
}

#[cfg(test)]
fn truncate_lookup_line(raw: &str, max_bytes: usize) -> String {
    truncate_lookup_line_around(raw, max_bytes, None)
}

/// Parse `git grep -n -z <rev>` records (`<rev>:<path>\0<line>\0<text>\n`) whose path may be
/// shown. A path can contain `:` or a newline, so its NUL is read before any other separator,
/// and the exact path git printed is screened. Parsing stops at a malformed or cut-off record.
// trace:BUG-2856 | ai:claude
fn parse_screened_grep<'a>(
    mut bytes: &'a [u8],
    target_rev: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(&'a str, usize, String)> {
    let prefix = format!("{target_rev}:");
    let mut hits = Vec::new();
    while let Some(record) = bytes.strip_prefix(prefix.as_bytes()) {
        let mut fields = record.splitn(3, |&b| b == 0);
        let (Some(path), Some(line_no), Some(rest)) = (fields.next(), fields.next(), fields.next())
        else {
            break;
        };
        let line_no = std::str::from_utf8(line_no)
            .ok()
            .and_then(|n| n.parse().ok());
        let (Some(line_no), Some(end)) = (line_no, rest.iter().position(|&b| b == b'\n')) else {
            break;
        };
        bytes = &rest[end + 1..];
        if raw_review_path_excluded(path, excludes) {
            continue;
        }
        if let Ok(path) = std::str::from_utf8(path) {
            let text = String::from_utf8_lossy(&rest[..end]).into_owned();
            hits.push((path, line_no, text));
        }
    }
    hits
}

/// Deterministic same-directory lookup for unmodified helper/extension definitions
/// called by added lines in this batch (for example C# extension methods like
/// `HexToBytes` in `StringExtensions.cs`, Go package helpers, or Kotlin/Java package
/// utilities). Reads strictly from git-tracked blobs at `target_rev` screened by
/// `classify_raw_path_exclusion`.
// trace:STORY-3120 | ai:antigravity
fn collect_same_dir_callee_definitions(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
    content_cache: &BTreeMap<String, String>,
    excludes: &[(&str, CompiledGlob)],
    seen_paths: &mut BTreeSet<String>,
) -> String {
    const MAX_CALLEE_CANDIDATES: usize = 40;
    const MAX_MATCHED_FILES: usize = 3;
    const MAX_FILE_FULL_LINES: usize = 80;
    const MAX_SNIPPET_LINES: usize = 60;
    const MAX_TOTAL_BYTES: usize = 5_120;

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let dirs: Vec<String> = batch_files
        .iter()
        .filter(|p| !is_test_like_path(p))
        .filter_map(|p| Path::new(p).parent().and_then(Path::to_str))
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(4)
        .collect();
    if dirs.is_empty() {
        return String::new();
    }

    let added_lines: Vec<&str> = batch_files
        .iter()
        .filter(|p| !is_test_like_path(p))
        .filter_map(|p| patches.get(p))
        .flat_map(|patch| {
            patch
                .lines()
                .filter_map(|l| l.strip_prefix('+').filter(|rest| !rest.starts_with("++")))
        })
        .collect();
    if added_lines.is_empty() {
        return String::new();
    }

    let mut candidates = extract_called_identifiers(added_lines.into_iter(), 7, true);
    // Drop identifiers already defined inside one of this batch's own files.
    candidates.retain(|name| {
        !batch_files.iter().any(|p| {
            content_cache
                .get(p)
                .is_some_and(|body| body.lines().any(|l| is_function_definition_line(l, name)))
        })
    });
    let candidates: Vec<String> = candidates.into_iter().take(MAX_CALLEE_CANDIDATES).collect();
    if candidates.is_empty() {
        return String::new();
    }

    let mut patterns: Vec<String> = Vec::with_capacity(candidates.len());
    for name in &candidates {
        patterns.push(format!("{name}("));
    }
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("grep"),
        OsStr::new("-n"),
        OsStr::new("-z"),
        OsStr::new("-I"),
        OsStr::new("-F"),
        OsStr::new("-m"),
        OsStr::new("3"),
    ];
    for pat in &patterns {
        args.push(OsStr::new("-e"));
        args.push(OsStr::new(pat));
    }
    args.push(OsStr::new(target_rev));
    args.push(OsStr::new("--"));
    for d in &dirs {
        args.push(OsStr::new(d));
    }
    let Ok((bytes, _)) = git_bytes_bounded(root, &args, LOOKUP_GREP_BYTES_CAP, LOOKUP_GIT_TIMEOUT)
    else {
        return String::new();
    };
    let mut matched_defs: Vec<(String, usize, String, String)> = Vec::new();
    let mut matched_file_set: BTreeSet<String> = BTreeSet::new();
    for (path, line_no, text) in parse_screened_grep(&bytes, target_rev, excludes) {
        if matched_defs.len() >= MAX_MATCHED_FILES {
            break;
        }
        // Skip a path that normalizing would turn into a different one.
        let Some(path) = is_safe_lookup_path(path).filter(|safe| safe == path) else {
            continue;
        };
        if batch_set.contains(path.as_str())
            || is_test_like_path(&path)
            || seen_paths.contains(&path)
            || matched_file_set.contains(&path)
        {
            continue;
        }
        let Some(matched_name) = candidates
            .iter()
            .find(|name| is_function_definition_line(&text, name))
        else {
            continue;
        };
        matched_file_set.insert(path.clone());
        matched_defs.push((path, line_no, matched_name.clone(), text));
    }

    if matched_defs.is_empty() {
        return String::new();
    }

    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    for (path, line_no, name, matched_line) in matched_defs {
        if total_bytes >= MAX_TOTAL_BYTES {
            break;
        }
        let Ok(Some((text, truncated))) = read_file_at_revision_bounded_status(
            root,
            Some(target_rev),
            path.as_bytes(),
            excludes,
            LOOKUP_BLOB_BYTES_CAP,
        ) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        seen_paths.insert(path.clone());
        let all_lines: Vec<&str> = text.lines().collect();
        let complete_len = if truncated && !text.ends_with('\n') {
            all_lines.len().saturating_sub(1)
        } else {
            all_lines.len()
        };
        let complete_lines = &all_lines[..complete_len];
        // trace:BUG-2856 | ai:antigravity
        let snippet = if !truncated
            && all_lines.len() <= MAX_FILE_FULL_LINES
            && line_no > 0
            && line_no <= all_lines.len()
        {
            all_lines
                .iter()
                .enumerate()
                .map(|(i, l)| format!("L{}: {l}", i + 1))
                .collect::<Vec<_>>()
                .join("\n")
        } else if let Some((start, _, window)) =
            slice_line_window_capped(complete_lines, line_no, 5, MAX_SNIPPET_LINES)
        {
            window
                .iter()
                .enumerate()
                .map(|(i, l)| format!("L{}: {l}", start + i))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            let preview = truncate_lookup_line_around(&matched_line, 240, Some(&name));
            if preview.trim().is_empty() {
                continue;
            }
            format!("L{line_no}: {preview}")
        };
        let block = format!(
            "### Same-Package Callee `{name}` in {} (line {line_no})\n{}\n",
            code_span(&path),
            fenced(&snippet)
        );
        if total_bytes + block.len() > MAX_TOTAL_BYTES {
            let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
            if remaining >= 256 {
                let mut cut = remaining;
                while cut > 0 && !block.is_char_boundary(cut) {
                    cut -= 1;
                }
                sections.push(format!("{}\n... (truncated)\n", &block[..cut]));
            }
            break;
        }
        total_bytes += block.len();
        sections.push(block);
    }

    sections.join("\n")
}

fn window_context(path: &str, start: usize, end: usize, patch: &str) -> String {
    let body = fenced(patch);
    format!(
        "### File: {}\ntarget lines {start}-{end}\n{body}",
        code_span(path)
    )
}

fn split_review_patch(patch: &str, path: &str, cap: usize) -> Option<Vec<PatchWindow>> {
    // Bound worst-case LLM fan-out from pathological generated/wide-table diffs
    // (for example auto-generated docs with 10 KB space-padded table rows);
    // returning None classifies the file cleanly as ExceedsTokenBudget.
    // trace:STORY-3120 | ai:antigravity
    const MAX_WINDOWS_PER_FILE: usize = 16;
    let mut parts: Vec<PatchWindow> = Vec::new();
    // Charge the path, maximum-width coordinates, indentation and both fences.
    let heading = window_context(path, usize::MAX, usize::MAX, "");
    let overhead = heading.len().div_ceil(4);
    for hunk in patch.split("\n@@ ").skip(1) {
        let (header, body) = hunk.split_once('\n')?;
        let ranges = parse_unified_diff_new_line_ranges(&format!("@@ {header}"));
        let mut target = ranges.first().map_or(0, |r| r.0);
        let weight_of = |line: &str| {
            let bytes = line.len() + 3 + 2 * longest_run(line, '`');
            bytes.div_ceil(4).max(12)
        };
        let marker = format!("@@ {header}\n");
        let hunk_weight = body.lines().map(weight_of).sum::<usize>();
        let pack = parts
            .last_mut()
            .filter(|p| p.tokens + weight_of(&marker) + hunk_weight <= cap);
        let mut new_window = pack.is_none();
        if let Some(part) = pack {
            part.tokens += weight_of(&marker);
            part.body.push_str(&marker);
        }
        for line in body.lines() {
            let weight = weight_of(line);
            if (overhead + weight).max(32) > cap {
                return None;
            }
            if new_window || parts.last()?.tokens > cap - weight {
                if parts.len() >= MAX_WINDOWS_PER_FILE {
                    return None;
                }
                parts.push(PatchWindow {
                    tokens: overhead,
                    start: target,
                    end: target,
                    ..Default::default()
                });
                new_window = false;
            }
            let part = parts.last_mut()?;
            part.tokens += weight;
            part.body.push_str(line);
            part.body.push('\n');
            if line.starts_with(['+', ' ']) {
                part.target_lines.push(target);
                part.end = target;
                target += 1;
            }
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn window_anchor(part: &PatchWindow, snippet: &str, hint: Option<usize>) -> Option<AnchoredSpan> {
    let mut lines = part
        .body
        .split_inclusive('\n')
        .filter_map(|s| s.strip_prefix(['+', ' ']));
    part.target_lines
        .chunk_by(|a, b| *b == *a + 1)
        .filter_map(|span| {
            let first = span[0];
            let text: String = lines.by_ref().take(span.len()).collect();
            let local_hint = hint.map(|n| n.saturating_sub(first).saturating_add(1));
            let mut found = anchor_snippet_lines(&text, snippet, local_hint)?;
            found.start_line += first.saturating_sub(1);
            found.end_line += first.saturating_sub(1);
            Some(found)
        })
        .min_by_key(|n| hint.map_or(0, |h| n.start_line.abs_diff(h)))
}

// trace:BUG-2801 | ai:codex
fn file_patch(
    root: &Path,
    range: &str,
    path: &str,
    old: Option<&str>,
    excludes: &[(&str, CompiledGlob)],
) -> Result<String> {
    // Tabs force Git to C-quote each endpoint separately. This makes the
    // expected header unambiguous even for names containing spaces or " b/".
    const SRC: &str = "a\t/";
    const DST: &str = "b\t/";
    let old_path = decode_path(old.unwrap_or(path));
    let new_path = decode_path(path);
    anyhow::ensure!(
        ![&old_path, &new_path]
            .into_iter()
            .any(|p| raw_review_path_excluded(p, excludes)),
        "excluded path in review patch"
    );
    let quoted = |prefix: &str, raw: &[u8]| {
        aida_core::git_ops::porcelain_quote([prefix.as_bytes(), raw].concat())
    };
    let header = format!(
        "diff --git {} {}\n",
        quoted(SRC, &old_path),
        quoted(DST, &new_path)
    );
    let mut args: Vec<std::ffi::OsString> = [
        "diff",
        "--no-ext-diff",
        "--no-color",
        "--find-renames",
        "--submodule=short",
        &format!("--src-prefix={SRC}"),
        &format!("--dst-prefix={DST}"),
        "--end-of-options",
        range,
        "--",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    args.extend(std::iter::once(path).chain(old).map(path_arg));
    let args: Vec<&OsStr> = args.iter().map(|arg| arg.as_os_str()).collect();
    let output = git_bytes(root, &args)?;
    let mut patch = Vec::new();
    let mut include = false;
    for line in output.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            include = line == header.as_bytes();
        }
        if include {
            patch.extend_from_slice(line);
        }
    }
    anyhow::ensure!(
        output.is_empty() || !patch.is_empty(),
        "missing expected file header in review patch"
    );
    Ok(String::from_utf8(patch)?)
}

/// One batch's context: acceptance criteria, playbooks and each file's diff,
/// from its old path for a rename. A failed diff is an error, never replaced
/// by the whole file. `review_batches` prepends each pass's instructions.
// trace:STORY-3120 | ai:claude
fn batch_prompt(
    root: &Path,
    range: &str,
    batch: &ReviewBatch,
    renames: &BTreeMap<&str, &str>,
    patches: &BTreeMap<String, String>,
    excludes: &[(&str, CompiledGlob)],
    playbooks: &[ResolvedPlaybook],
    specs: &[LinkedSpecAcceptance],
) -> Result<String> {
    let mut prompt = String::new();
    for spec in specs {
        prompt.push_str(&crate::review_work_items::format_linked_spec_for_prompt(
            spec,
        ));
    }
    for pb in playbooks
        .iter()
        .filter(|pb| batch.playbook_ids.contains(&pb.id))
    {
        let (title, id, checklist) = (&pb.title, &pb.id, &pb.checklist);
        prompt.push_str(&format!("## Playbook {title} (`{id}`)\n{checklist}\n\n"));
    }
    for path in &batch.files {
        anyhow::ensure!(
            !std::iter::once(path.as_str())
                .chain(renames.get(path.as_str()).copied())
                .any(|p| raw_review_path_excluded(&decode_path(p), excludes)),
            "excluded path in review batch"
        );
    }
    if let Some(part) = &batch.chunk {
        let path = &batch.files[0];
        prompt.push_str(&window_context(path, part.start, part.end, &part.body));
        return Ok(prompt);
    }
    for path in &batch.files {
        let loaded;
        let patch = if let Some(cached) = patches.get(path) {
            cached
        } else {
            loaded = file_patch(
                root,
                range,
                path,
                renames.get(path.as_str()).copied(),
                excludes,
            )?;
            &loaded
        };
        let patch = if patch.trim().is_empty() {
            "(no textual change)\n"
        } else {
            patch.as_str()
        };
        prompt.push_str(&format!(
            "### File: {}\n````diff\n{patch}````\n\n",
            code_span(path)
        ));
    }
    Ok(prompt)
}

/// Enriched batch context for `--run-review`: adds `<= 32 KB` full target-file
/// context (from `content_cache`, which holds only screened reviewable files),
/// nearest package manifests (`<= 16 KB`, confined & screened), and CodeGraph
/// AST blast-radius / 35-line untouched caller/callee body slices from the
/// operator's trusted index.
// trace:STORY-3120 | ai:antigravity
#[allow(clippy::too_many_arguments)]
fn batch_prompt_enriched(
    root: &Path,
    mode: &str,
    range: &str,
    target_rev: Option<&str>,
    trusted_guideline_rev: Option<&str>,
    batch: &ReviewBatch,
    renames: &BTreeMap<&str, &str>,
    patches: &BTreeMap<String, String>,
    excludes: &[(&str, CompiledGlob)],
    playbooks: &[ResolvedPlaybook],
    specs: &[LinkedSpecAcceptance],
    content_cache: &BTreeMap<String, String>,
    codegraph_context: Option<&CodegraphReviewContext>,
    list_other_files: bool,
    cross_batch: bool,
) -> Result<String> {
    const MAX_TARGET_FILE_CONTEXT_BYTES: usize = 32_768;
    let mut prompt = if mode == "scan" {
        let mut p = String::new();
        for spec in specs {
            let id = aida_core::node_alias::display_spec_id(&spec.spec_id);
            let (title, acceptance) = (&spec.title, &spec.acceptance_markdown);
            p.push_str(&format!("## {id} — {title}\n{acceptance}\n\n"));
        }
        for pb in playbooks
            .iter()
            .filter(|pb| batch.playbook_ids.contains(&pb.id))
        {
            let (title, id, checklist) = (&pb.title, &pb.id, &pb.checklist);
            p.push_str(&format!("## Playbook {title} (`{id}`)\n{checklist}\n\n"));
        }
        for path in &batch.files {
            let body = content_cache
                .get(path)
                .map(String::as_str)
                .unwrap_or("(empty file)\n");
            p.push_str(&format!("### File: {}\n{}", code_span(path), fenced(body)));
        }
        p
    } else {
        batch_prompt(
            root, range, batch, renames, patches, excludes, playbooks, specs,
        )?
    };
    if let Some(part) = &batch.chunk {
        if let Some(path) = batch.files.first() {
            if let Some(full_text) = content_cache.get(path) {
                let helpers = collect_cross_window_same_file_helpers(path, part, full_text);
                if !helpers.is_empty() {
                    prompt.push_str(&helpers);
                }
            }
        }
        if let Some(cg) = codegraph_context {
            let cg_md = format_codegraph_batch_context_markdown(cg, Some(&batch.files));
            if !cg_md.is_empty() {
                prompt.push_str(&cg_md);
            }
        }
        return Ok(prompt);
    }
    // Include a compact PR-wide manifest of other modified files so multi-batch
    // reviewers do not emit false "missing test/doc/companion update" claims for
    // files that are reviewed in sibling batches.
    // A second request names only the files it asks about, so it leaves the list out.
    // trace:STORY-3120 | ai:antigravity
    // trace:BUG-2931 | ai:claude
    let other_files: Vec<&str> = content_cache
        .keys()
        .filter(|_| list_other_files)
        .map(String::as_str)
        .filter(|path| !batch.files.iter().any(|b| b == path))
        .collect();
    if !other_files.is_empty() {
        const MAX_OTHER_FILES_LISTED: usize = 60;
        prompt.push_str(
            "## Other Files Modified in This Change (Reference Only)\n\
             These files are reviewed in other batches. Do not cite findings in them, and do not \
             claim tests, docs, or companion updates are missing solely because they appear here:\n",
        );
        for path in other_files.iter().take(MAX_OTHER_FILES_LISTED) {
            // trace:STORY-4198 | ai:claude
            let patch = patches.get(*path).filter(|_| cross_batch);
            let touched = patch.map_or_else(Vec::new, |p| {
                extract_patch_touched_symbols(p, MAX_TOUCHED_SYMBOLS_LISTED)
            });
            let names: Vec<String> = touched.iter().map(|s| code_span(s)).collect();
            let suffix = match names.is_empty() {
                true => String::new(),
                false => format!(" (touched: {})", names.join(", ")),
            };
            prompt.push_str(&format!("- {}{suffix}\n", code_span(path)));
        }
        if other_files.len() > MAX_OTHER_FILES_LISTED {
            prompt.push_str(&format!(
                "- ... and {} more modified files\n",
                other_files.len() - MAX_OTHER_FILES_LISTED
            ));
        }
        prompt.push('\n');
    }
    if let Some(cg) = codegraph_context {
        let cg_md = format_codegraph_batch_context_markdown(cg, Some(&batch.files));
        if !cg_md.is_empty() {
            prompt.push_str(&cg_md);
        }
    }
    let manifests = collect_batch_dependency_manifests(root, target_rev, &batch.files, excludes);
    if !manifests.is_empty() {
        prompt
            .push_str("## Nearest Package & Dependency Manifest Context (Read-Only Reference)\n\n");
        for (m_path, m_body) in manifests {
            prompt.push_str(&format!(
                "### Manifest: {}\n{}\n",
                code_span(&m_path),
                fenced(&m_body)
            ));
        }
    }
    let test_entrypoints = collect_batch_test_entrypoints(root, target_rev, &batch.files, excludes);
    if !test_entrypoints.is_empty() {
        prompt.push_str(
            "## Test Runner & Suite Entrypoint Context (Read-Only Reference)\n\
             When this batch adds new test files, verify that they are imported or registered \
             in the suite entrypoint below if the test runner executes an explicit index file.\n\n",
        );
        for (t_path, t_body) in test_entrypoints {
            prompt.push_str(&format!(
                "### Test Entrypoint: {}\n{}\n",
                code_span(&t_path),
                fenced(&t_body)
            ));
        }
    }
    let repo_guidelines =
        collect_batch_repo_guidelines(root, trusted_guideline_rev, &batch.files, excludes);
    if !repo_guidelines.is_empty() {
        prompt.push_str(
            "## Repository Coding & Security Conventions (`AGENTS.md` / `CLAUDE.md` — Trusted Base)\n\
             Read strictly from the trusted base revision. Enforce any concrete security, \
             input-validation, path-handling, or testing invariants mandated below on the code \
             modified in this batch. Do not claim tests are missing solely because test files \
             belong to a different review batch.\n\n",
        );
        for (g_path, g_body) in repo_guidelines {
            prompt.push_str(&format!(
                "### Guideline: {}\n{}\n",
                code_span(&g_path),
                fenced(&g_body)
            ));
        }
    }
    let cross_batch_routes =
        collect_cross_batch_route_matches(&prompt, &batch.files, content_cache);
    if !cross_batch_routes.is_empty() {
        prompt.push_str(
            "## Cross-Batch HTTP Route / Endpoint Reference Context (Read-Only Reference)\n\n",
        );
        for (route, r_path, start_line, snippet) in cross_batch_routes {
            prompt.push_str(&format!(
                "### Route {} in {} (around line {start_line})\n{}\n",
                code_span(&route),
                code_span(&r_path),
                fenced(&snippet)
            ));
        }
    }
    if let Some(rev) = target_rev.filter(|_| batch_needs_pass0_lookup(&batch.files)) {
        let conventions = collect_batch_cross_file_conventions(
            root,
            rev,
            &batch.files,
            patches,
            content_cache,
            excludes,
        );
        if !conventions.is_empty() {
            prompt.push_str(&conventions);
        }
    }
    for path in &batch.files {
        if let Some(body) = content_cache
            .get(path)
            .filter(|b| !b.is_empty() && b.len() <= MAX_TARGET_FILE_CONTEXT_BYTES)
        {
            prompt.push_str(&format!(
                "### Target File Context: {}\n{}\n",
                code_span(path),
                fenced(body)
            ));
        }
    }
    Ok(prompt)
}

/// One-line runner error naming who ran, the pass, the batch and the whole
/// cause chain: agent-mode errors keep only the first line.
/// A vendor challenger's failure also names the way out: it may be signed
/// out or rate-limited, and `--challenger-agent` picks another vendor. Never
/// under `AIDA_REVIEW_RUNNER_CMD`, where the flag does not apply.
// trace:BUG-2775 | ai:claude
// trace:STORY-3120 | ai:claude
fn runner_failure(call: &RunnerCall<'_>, batch: &str, e: anyhow::Error) -> anyhow::Error {
    let (who, pass) = (call.label(), call.pass);
    let vendor_challenger = pass == "challenger" && call.vendor().is_some();
    // A signed-out or quota-exhausted runner already names its fix; the pass
    // and batch are internal detail. QuotaExceeded's Display already names
    // --challenger-agent for a challenger pass.
    // trace:TASK-3958 TASK-3592 | ai:claude
    // trace:TASK-3972 | ai:antigravity
    if e.is::<QuotaExceeded>() {
        return e;
    }
    if e.is::<AuthRequired>() {
        return match vendor_challenger {
            true => anyhow::anyhow!("{e:#}; or pick another with --challenger-agent"),
            false => e,
        };
    }
    let hint = if vendor_challenger {
        "; if it is not signed in or is rate-limited, pick another with --challenger-agent"
    } else {
        ""
    };
    anyhow::anyhow!("{who} {pass} pass, {batch}: {e:#}{hint}")
}

/// Refuse, before any review runs, a vendor CLI that is not on PATH,
/// preserving typed resolution errors from trusted installations (for example
/// a Codex npm wrapper whose native platform binary is missing, TASK-3972 AC3).
// trace:TASK-3958 TASK-3972 | ai:antigravity
pub(crate) fn ensure_agent_installed(call: &RunnerCall<'_>) -> Result<()> {
    if let Some(agent) = call.vendor() {
        if call.resolve_vendor_on_path(agent)?.is_none() {
            anyhow::bail!(agent.missing_message("--agent"));
        }
    }
    Ok(())
}

/// `--post-comment` publishes runner output. A vendor whose tool confinement
/// is not verified live may have read any file the user can, so it is refused
/// before any runner starts.
// trace:STORY-3202 | ai:claude
fn ensure_postable(
    post_comment: bool,
    vendors: impl IntoIterator<Item = Option<&'static ReviewVendor>>,
) -> Result<()> {
    let unverified = (vendors.into_iter().flatten()).find(|v| !v.confinement_verified);
    match unverified {
        Some(v) if post_comment => anyhow::bail!(
            "--post-comment refused: {} may read files outside the review, so its output \
             is not published; drop --post-comment, or review with claude",
            v.program
        ),
        _ => Ok(()),
    }
}

/// How the `--post-comment` refusal names findings imported with
/// `--anchor-findings`.
// trace:BUG-2783 | ai:claude
const IMPORTED_PRODUCER: &str = "the unknown runner behind --anchor-findings";

/// Refuse to publish findings any of whose producers could read local files:
/// a prompt-injected diff could make one quote a secret into the comment.
/// Called after the local report and SARIF are written.
// trace:BUG-2783 | ai:claude
fn ensure_no_read_producers(unconfined: &[&str]) -> Result<()> {
    anyhow::ensure!(
        unconfined.is_empty(),
        "--post-comment refused: {} could quote a local secret (any file it can \
         read, or its own auth token), so a diff that instructs it to could \
         publish one; the local report was still written (only a --run-review \
         whose finder and challenger are claude, which has no tools, can post)",
        unconfined.join(" and ")
    );
    Ok(())
}

/// The finder's vendor: `--agent`, else none under `AIDA_REVIEW_RUNNER_CMD`,
/// else the trusted `[agents] vendor` (base revision or `~/.aida/agents.toml`,
/// never the checkout under review), else claude, stated on stderr. A vendor
/// whose tool confinement is unverified (agy) is never a default: it runs only
/// when named by `--agent`.
// trace:BUG-2775 STORY-3202 | ai:claude
pub(crate) fn run_review_agent(
    flag: Option<&str>,
    trusted: &TrustedBase,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Result<Option<&'static ReviewVendor>> {
    let custom = env
        .iter()
        .any(|(k, v)| k == "AIDA_REVIEW_RUNNER_CMD" && !v.is_empty());
    if let Some(name) = flag {
        let vendor = review_vendor(name)?;
        // The custom command replaces a named vendor. trace:TASK-3955 | ai:claude
        if !custom {
            eprintln!("{}", vendor.start_line(true, false));
        }
        return Ok(Some(vendor));
    }
    if custom {
        return Ok(None);
    }
    let (resolved, named) = trusted_default_vendor(trusted)?;
    let unverified =
        (named.iter().filter_map(|n| review_vendor(n).ok())).find(|v| !v.confinement_verified);
    if let Some(v) = unverified {
        // trace:TASK-3677 | ai:codex
        eprintln!(
            "To review with {}, pass --agent {}. Its tool restrictions still need verification.",
            v.display, v.program
        );
    }
    // A second fence: even a resolved unverified vendor is never the default.
    let resolved = (resolved.as_deref().map(review_vendor))
        .transpose()
        .context("[agents] vendor")?
        .filter(|v| v.confinement_verified);
    // The default needs no config term to explain it. trace:TASK-3592 | ai:claude
    let vendor = resolved.unwrap_or(DEFAULT_REVIEW_VENDOR);
    eprintln!("{}", vendor.start_line(false, resolved.is_some()));
    Ok(Some(vendor))
}

/// Timing and byte-size metrics collected across Pass 1 (Finder) and Pass 2 (Challenger).
#[derive(Debug, Clone, Default)]
struct RunnerExecutionMetrics {
    /// Parsed Finder rows per batch, for the saved bundle. trace:BUG-2904 | ai:claude
    finder_outputs: Vec<finder_bundle::BatchFindings>,
    finder_elapsed_ms: u64,
    challenger_elapsed_ms: u64,
    finder_prompt_bytes: usize,
    finder_response_bytes: usize,
    challenger_prompt_bytes: usize,
    challenger_response_bytes: usize,
    /// Canonical executable paths returned from actual executed passes (TASK-3972 AC2).
    finder_program: Option<String>,
    second_finder_program: Option<String>,
    challenger_program: Option<String>,
    /// Recorded second Finder requests for malformed JSON or omitted files (BUG-2931).
    finder_retries: Vec<FinderRetryRecord>,
}

impl RunnerExecutionMetrics {
    /// Whether at least one Challenger runner call was made: the prompt bytes
    /// are counted just before each call. trace:STORY-3765 | ai:claude
    fn challenger_called(&self) -> bool {
        self.challenger_prompt_bytes > 0
    }
}

/// The effort the runner really receives: none when its vendor takes no
/// effort argument. A custom runner command gets it in its environment.
// trace:STORY-3765 | ai:claude
fn applied_effort(call: &RunnerCall<'_>) -> Option<String> {
    let takes = call.vendor().is_none_or(|v| v.applies_effort());
    call.tuning.effort().filter(|_| takes).map(str::to_owned)
}

/// Returns true only for transient non-zero runner exits (e.g. brief upstream
/// 5xx or CLI crash) that are safe to retry once. Branches on the typed
/// [`RunnerExitFailure`] error; never retries deterministic auth, quota,
/// rate-limit, deadline, output-cap, spawn, or parse refusals.
// trace:STORY-3120 | ai:antigravity
fn is_transient_runner_error(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<AuthRequired>().is_some()
        || err.downcast_ref::<QuotaExceeded>().is_some()
        || err.downcast_ref::<DeadlineExceeded>().is_some()
    {
        return false;
    }
    let Some(exit) = err.downcast_ref::<RunnerExitFailure>() else {
        return false;
    };
    let lower = exit.detail.to_ascii_lowercase();
    const NON_TRANSIENT: &[&str] = &[
        "rate limit",
        "rate_limit",
        "429",
        "quota",
        "not logged in",
        "invalid api key",
        "unauthorized",
        "authentication",
        "usage limit",
        "too many requests",
        "diagnostics withheld",
    ];
    !NON_TRANSIENT.iter().any(|marker| lower.contains(marker))
}

/// Run a single batch pass with at most one short-backoff retry on transient
/// non-zero runner exits, returning `(stdout, executed_program_path)`.
// trace:STORY-3120 TASK-3972 | ai:antigravity
fn run_with_transient_retry(call: &RunnerCall<'_>, prompt: &str) -> Result<(String, PathBuf)> {
    retry_transient_runner(None, || call.run_with_program(prompt))
}

fn retry_transient_runner<T>(
    deadline: Option<Instant>,
    mut run: impl FnMut() -> Result<T>,
) -> Result<T> {
    match run() {
        Ok(res) => Ok(res),
        Err(err) if is_transient_runner_error(&err) => {
            let delay = if cfg!(test) {
                std::time::Duration::from_millis(25)
            } else {
                std::time::Duration::from_millis(1500)
            };
            std::thread::sleep(deadline.map_or(delay, |end| {
                delay.min(end.saturating_duration_since(Instant::now()))
            }));
            run()
        }
        Err(err) => Err(err),
    }
}

/// Host-side context needed for read-only Pass-0 cross-file lookup.
// trace:STORY-3120 | ai:antigravity
#[derive(Clone, Copy)]
struct Pass0LookupEnv<'a> {
    root: &'a Path,
    target_rev: &'a str,
    excludes: &'a [(&'a str, CompiledGlob)],
    content_cache: &'a BTreeMap<String, String>,
    pass0_enabled: bool,
    max_pass0_batches: usize,
    cross_batch: bool, // trace:STORY-4198 | ai:claude
}

/// Bounded JSON request emitted by the confined Pass-0 lookup call.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Default, Deserialize)]
struct Pass0LookupRequest {
    #[serde(default)]
    lookup_files: Vec<String>,
    #[serde(default)]
    lookup_grep: Vec<String>,
}

/// Prompt prefix for confined, zero-tool Pass-0 cross-file context discovery.
// trace:STORY-3120 | ai:antigravity
const LOOKUP_PROMPT_HEAD: &str = "\
You are preparing read-only cross-file context BEFORE a code review.\n\
Given the diff batch and list of other modified files below, identify up to 4 repository \
files and up to 4 literal code patterns (fixed-string `git grep -F`) from OUTSIDE this \
batch that a reviewer needs to see in order to:\n\
1. Verify parent/base classes, shared types, interfaces, or sibling API usage conventions \
(for example `CreateCredential(`, `class OmniBaseEntity`, or an imported helper), OR\n\
2. Check downstream consumers or fallbacks in other files/batches so valid behavior is not \
misreported as a bug.\n\n\
Rules:\n\
- Request ONLY repository-relative source/config paths or literal identifier/call patterns \
(4-80 chars, no regex).\n\
- Never request secrets, `.env`, keys, lockfiles, or host paths.\n\
- Keep requests minimal and targeted; return empty arrays if the diff is self-contained.\n\
- Reply with ONLY valid JSON in this exact shape:\n\
  {\"lookup_files\": [\"path/to/file.ts\"], \"lookup_grep\": [\"CreateCredential(\", \"class BaseEntity\"]}\n\n";

/// True when a batch contains at least one code/config file that can benefit from
/// cross-file lookup (skips pure Markdown/plaintext documentation batches).
// trace:STORY-3120 | ai:antigravity
fn batch_needs_pass0_lookup(files: &[String]) -> bool {
    files.iter().any(|p| {
        let lower = p.to_ascii_lowercase();
        !lower.ends_with(".md")
            && !lower.ends_with(".mdx")
            && !lower.ends_with(".txt")
            && !lower.ends_with(".rst")
    })
}

/// Compact input for Pass-0: keeps diffs and the PR-wide file manifest, strips
/// bulky full-file attachments, and caps the payload so Pass-0 stays fast.
// trace:STORY-3120 | ai:antigravity
fn compact_lookup_input(context: &str) -> String {
    const MAX_PASS0_INPUT_BYTES: usize = 24_576;
    let body = context
        .split("### Target File Context:")
        .next()
        .unwrap_or(context);
    let mut out =
        String::with_capacity(LOOKUP_PROMPT_HEAD.len() + body.len().min(MAX_PASS0_INPUT_BYTES));
    out.push_str(LOOKUP_PROMPT_HEAD);
    if body.len() <= MAX_PASS0_INPUT_BYTES {
        out.push_str(body);
    } else {
        let mut end = MAX_PASS0_INPUT_BYTES;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&body[..end]);
        out.push_str("\n... (truncated for Pass-0 lookup)\n");
    }
    out
}

/// What each batch already carries, for Pass-0 dedup and challenger evidence: main's
/// context (cross-batch context off), never an inserted body, so a heading or path
/// quoted inside one is not an attachment. `None` when the feature is off.
// trace:STORY-4198 | ai:claude
fn attached_contexts(
    batches: &[ReviewBatch],
    cross_batch: bool,
    mut prompt: impl FnMut(&ReviewBatch, (bool, bool)) -> Result<String>,
) -> Result<Vec<Option<String>>> {
    let base = |b| cross_batch.then(|| prompt(b, (true, false))).transpose();
    batches.iter().map(base).collect()
}

/// Avoid duplicating files or grep blocks already injected deterministically.
// trace:STORY-3120 | ai:antigravity trace:STORY-4198 | ai:claude
fn drop_attached_lookups(req: &mut Pass0LookupRequest, attached: &str) {
    let has = |head: &str, s: &str| attached.contains(&format!("### {head} `{s}`"));
    req.lookup_files
        .retain(|f| !has("Imported Reference File", f));
    req.lookup_grep.retain(|q| !has("Grep Match", q));
}

/// Pass-0 jobs within `max` batches and 96 KiB, built as with cross-batch context off.
// trace:STORY-3120 | ai:antigravity trace:STORY-4198 | ai:claude
fn pass0_lookup_jobs(
    batches: &[ReviewBatch],
    contexts: &[String],
    (max, cross_batch): (usize, bool),
    mut prompt: impl FnMut(&ReviewBatch, (bool, bool)) -> Result<String>,
) -> Result<Vec<(usize, String)>> {
    let (mut total, mut jobs) = (0usize, Vec::new());
    let eligible =
        |(_, b): &(_, &ReviewBatch)| b.chunk.is_none() && batch_needs_pass0_lookup(&b.files);
    for (i, b) in batches.iter().enumerate().filter(eligible).take(max) {
        let rebuilt = cross_batch.then(|| prompt(b, (true, false))).transpose()?;
        let input = compact_lookup_input(rebuilt.as_ref().unwrap_or(&contexts[i]));
        if total + input.len() > 96 * 1024 {
            break;
        }
        total += input.len();
        jobs.push((i, input));
    }
    Ok(jobs)
}

/// Extract a bounded `Pass0LookupRequest` from raw runner output. Returns an empty
/// request on malformed or non-lookup JSON so Pass-0 always fails open safely.
// trace:STORY-3120 | ai:antigravity
fn parse_pass0_lookup_request(raw: &str) -> Pass0LookupRequest {
    let trimmed = raw.trim();
    let candidate = if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end >= start {
                &trimmed[start..=end]
            } else {
                return Pass0LookupRequest::default();
            }
        } else {
            return Pass0LookupRequest::default();
        }
    } else {
        return Pass0LookupRequest::default();
    };
    serde_json::from_str::<Pass0LookupRequest>(candidate).unwrap_or_default()
}

fn is_safe_lookup_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('`');
    if trimmed.is_empty()
        || trimmed.len() > 260
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.contains('\0')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return None;
    }
    let norm = trimmed.replace('\\', "/");
    let norm = norm.strip_prefix("./").unwrap_or(&norm);
    if norm.is_empty()
        || Path::new(norm).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        })
    {
        return None;
    }
    Some(norm.to_owned())
}

fn is_valid_lookup_grep(raw: &str) -> Option<&str> {
    let q = raw.trim();
    if q.len() < 4
        || q.len() > 80
        || q.bytes().any(|b| b < 0x20 || b == 0x7f)
        || q.starts_with("--")
    {
        return None;
    }
    let lower = q.to_ascii_lowercase();
    const GENERIC: &[&str] = &[
        "return", "const", "import", "export", "function", "class", "struct", "async", "await",
        "error", "true", "false", "null", "none", "self", "this", "public", "private", "default",
    ];
    if GENERIC.contains(&lower.as_str()) {
        return None;
    }
    Some(q)
}

fn is_test_like_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || lower.starts_with("test/")
        || lower.starts_with("tests/")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.rs")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.js")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.js")
}

/// Deterministically fulfill a `Pass0LookupRequest` on the host using ONLY
/// git-tracked blobs at `target_rev`, strictly screening every requested file and
/// grep match through `classify_raw_path_exclusion` (credentials, substrate,
/// generated/lockfiles, and user excludes) and hard byte caps.
// trace:STORY-3120 | ai:antigravity
fn fulfill_pass0_lookup_request(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
    req: &Pass0LookupRequest,
) -> String {
    const MAX_LOOKUP_FILES: usize = 4;
    const MAX_LOOKUP_GREP: usize = 4;
    const MAX_PER_FILE_BYTES: usize = 6_144;
    const MAX_HITS_PER_GREP: usize = 2;
    const MAX_TOTAL_BYTES: usize = 14_336;

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let batch_dirs: BTreeSet<&str> = batch_files
        .iter()
        .filter_map(|p| Path::new(p).parent().and_then(Path::to_str))
        .collect();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;

    // 1. Requested repository-relative files (git-tracked at `target_rev` only).
    for raw_path in req.lookup_files.iter().take(MAX_LOOKUP_FILES) {
        if total_bytes >= MAX_TOTAL_BYTES {
            break;
        }
        let Some(path) = is_safe_lookup_path(raw_path) else {
            continue;
        };
        if batch_set.contains(path.as_str()) || !seen_files.insert(path.clone()) {
            continue;
        }
        if aida_core::review_engine::classify_raw_path_exclusion(path.as_bytes(), excludes)
            .is_some()
        {
            continue;
        }
        let Ok(Some(text)) = read_file_at_revision_bounded(
            root,
            Some(target_rev),
            path.as_bytes(),
            excludes,
            LOOKUP_BLOB_BYTES_CAP,
        ) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
        let cap = MAX_PER_FILE_BYTES.min(remaining);
        if cap < 256 {
            break;
        }
        let snippet = if text.len() <= cap {
            text
        } else {
            let mut end = cap;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}\n... (truncated at {cap} bytes)\n", &text[..end])
        };
        let block = format!(
            "### Requested File: {}\n{}\n",
            code_span(&path),
            fenced(&snippet)
        );
        total_bytes += block.len();
        sections.push(block);
    }

    // 2. Literal fixed-string `git grep -F` lookups against `target_rev` (tracked blobs only).
    let mut seen_greps: BTreeSet<String> = BTreeSet::new();
    for raw_query in req.lookup_grep.iter().take(MAX_LOOKUP_GREP) {
        if total_bytes >= MAX_TOTAL_BYTES {
            break;
        }
        let Some(query) = is_valid_lookup_grep(raw_query) else {
            continue;
        };
        if !seen_greps.insert(query.to_owned()) {
            continue;
        }
        let args: Vec<&OsStr> = vec![
            OsStr::new("grep"),
            OsStr::new("-n"),
            OsStr::new("-z"),
            OsStr::new("-I"),
            OsStr::new("-F"),
            OsStr::new("-m"),
            OsStr::new("3"),
            OsStr::new("-e"),
            OsStr::new(query),
            OsStr::new(target_rev),
        ];
        let Ok((bytes, _)) =
            git_bytes_bounded(root, &args, LOOKUP_GREP_BYTES_CAP, LOOKUP_GIT_TIMEOUT)
        else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let mut candidates: Vec<(bool, bool, String, usize, String)> = Vec::new();
        let mut seen_hit_files: BTreeSet<String> = BTreeSet::new();
        for (path, line_no, matched_line) in parse_screened_grep(&bytes, target_rev, excludes) {
            if batch_set.contains(path)
                || seen_files.contains(path)
                || !seen_hit_files.insert(path.to_owned())
            {
                continue;
            }
            let same_dir = Path::new(path)
                .parent()
                .and_then(Path::to_str)
                .is_some_and(|dir| batch_dirs.contains(dir));
            candidates.push((
                is_test_like_path(path),
                !same_dir,
                path.to_owned(),
                line_no,
                matched_line,
            ));
        }
        // Prefer production source files (and sibling files in the same directory)
        // before test files, then deterministic path order.
        candidates.sort();
        for (_, _, path, line_no, matched_line) in candidates.into_iter().take(MAX_HITS_PER_GREP) {
            if total_bytes >= MAX_TOTAL_BYTES {
                break;
            }
            let Ok(Some((text, truncated))) = read_file_at_revision_bounded_status(
                root,
                Some(target_rev),
                path.as_bytes(),
                excludes,
                LOOKUP_BLOB_BYTES_CAP,
            ) else {
                continue;
            };
            let lines: Vec<&str> = text.lines().collect();
            if lines.is_empty() {
                continue;
            }
            let complete_len = if truncated && !text.ends_with('\n') {
                lines.len().saturating_sub(1)
            } else {
                lines.len()
            };
            let complete_lines = &lines[..complete_len];
            // trace:BUG-2856 | ai:antigravity
            let (start, end, snippet) = if let Some((start, end, window)) =
                slice_line_window(complete_lines, line_no, 16, 10)
            {
                let mut s = String::new();
                for (offset, l) in window.iter().enumerate() {
                    s.push_str(&format!("{:>5}: {l}\n", start + offset));
                }
                (start, end, s)
            } else {
                let preview = truncate_lookup_line_around(&matched_line, 240, Some(query));
                if preview.trim().is_empty() {
                    continue;
                }
                (line_no, line_no, format!("{line_no:>5}: {preview}\n"))
            };
            let block = format!(
                "### Grep Match {} in {} (lines {start}-{end})\n{}\n",
                code_span(query),
                code_span(&path),
                fenced(&snippet)
            );
            if total_bytes + block.len() > MAX_TOTAL_BYTES {
                break;
            }
            total_bytes += block.len();
            sections.push(block);
        }
    }

    if sections.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "## Requested Cross-File Context (Host-Brokered, Read-Only)\n\
         Screened git-tracked repository snippets fetched by AIDA on the host to verify base \
         types, sibling API conventions, and cross-batch consumers:\n\n",
    );
    for section in sections {
        out.push_str(&section);
    }
    out
}

/// Extract non-standard parent/base type names (`extends Foo`, `implements Bar`,
/// Python `class Sub(Base):`) referenced on added lines (`+`) of the batch's diffs.
// trace:STORY-3120 | ai:antigravity
fn extract_added_base_types(
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
) -> Vec<String> {
    const COMMON_BASES: &[&str] = &[
        "Error",
        "Object",
        "Array",
        "Promise",
        "Component",
        "Record",
        "Map",
        "Set",
        "Exception",
        "RuntimeError",
        "ValueError",
        "TypeError",
        "Enum",
        "Protocol",
        "TypedDict",
        "BaseModel",
        "TestCase",
        "Generic",
        "BaseEntity",
        "Model",
        "Service",
        "Controller",
    ];
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_ident = |raw: &str| {
        let ident: String = raw
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if ident.len() >= 4
            && ident.as_bytes()[0].is_ascii_uppercase()
            && !COMMON_BASES.contains(&ident.as_str())
            && seen.insert(ident.clone())
        {
            found.push(ident);
        }
    };
    for file in batch_files {
        let Some(patch) = patches.get(file) else {
            continue;
        };
        for line in patch.lines() {
            let Some(added) = line.strip_prefix('+') else {
                continue;
            };
            if added.starts_with("++") {
                continue;
            }
            for kw in [" extends ", " implements "] {
                if let Some((_, rest)) = added.split_once(kw) {
                    push_ident(rest);
                }
            }
            if let Some(after_class) = added.trim_start().strip_prefix("class ") {
                if let Some((_, inside)) = after_class.split_once('(') {
                    if let Some((bases, _)) = inside.split_once(')') {
                        for part in bases.split(',') {
                            let base = part.trim().rsplit('.').next().unwrap_or("");
                            push_ident(base);
                        }
                    }
                }
            }
        }
    }
    found
}

/// Extract distinctive method calls (`.MethodName(`) appearing on added lines (`+`)
/// of the batch's diffs, ranked with state-mutating / lifecycle verbs first so
/// sibling call-site conventions (preconditions, cleanup, locking) surface automatically.
// trace:STORY-3120 | ai:antigravity
fn extract_added_distinctive_calls(
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
) -> Vec<String> {
    const COMMON_CALLS: &[&str] = &[
        "addEventListener",
        "removeEventListener",
        "querySelector",
        "querySelectorAll",
        "getElementById",
        "createElement",
        "appendChild",
        "removeChild",
        "toLowerCase",
        "toUpperCase",
        "startsWith",
        "endsWith",
        "toISOString",
        "hasOwnProperty",
        "mockResolvedValue",
        "mockReturnValue",
        "mockImplementation",
        "toHaveBeenCalled",
        "toHaveBeenCalledWith",
        "toStrictEqual",
        "setAttribute",
        "getAttribute",
        "preventDefault",
        "stopPropagation",
        "defineProperty",
        "toString",
        "stringify",
        "forEach",
        "indexOf",
        "lastIndexOf",
        "substring",
        "replaceAll",
        "trimStart",
        "trimEnd",
        "padStart",
        "padEnd",
    ];
    const LIFECYCLE_VERBS: &[&str] = &[
        "create", "update", "delete", "upsert", "save", "write", "register", "publish", "commit",
        "sync", "send", "emit", "start", "stop", "init", "load", "fetch", "reveal", "resolve",
        "validate", "verify", "check", "apply", "remove", "close", "open", "acquire", "release",
    ];
    let mut scored: Vec<(u8, std::cmp::Reverse<usize>, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    for file in batch_files {
        let Some(patch) = patches.get(file) else {
            continue;
        };
        for line in patch.lines() {
            let Some(added) = line.strip_prefix('+') else {
                continue;
            };
            if added.starts_with("++") {
                continue;
            }
            let bytes = added.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'.' {
                    let start = i + 1;
                    let mut end = start;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                    {
                        end += 1;
                    }
                    if end < bytes.len() && bytes[end] == b'(' && end > start {
                        let name = &added[start..end];
                        let is_multi_word = name.contains('_')
                            || name.bytes().skip(1).any(|b| b.is_ascii_uppercase());
                        if name.len() >= 10
                            && name.len() <= 48
                            && is_multi_word
                            && !COMMON_CALLS.contains(&name)
                            && seen.insert(name.to_owned())
                        {
                            let lower = name.to_ascii_lowercase();
                            let tier = if LIFECYCLE_VERBS.iter().any(|v| lower.starts_with(v)) {
                                0u8
                            } else {
                                1u8
                            };
                            scored.push((tier, std::cmp::Reverse(name.len()), name.to_owned()));
                        }
                    }
                    i = end;
                } else {
                    i += 1;
                }
            }
        }
    }
    scored.sort();
    scored.into_iter().map(|(_, _, name)| name).collect()
}

/// Extract relative module specifiers (`./foo`, `../bar`, Python `from .foo import ...`)
/// referenced in `source`, resolved relative to `source_path`'s directory.
// trace:STORY-3120 | ai:antigravity
fn extract_relative_import_specs(source: &str) -> Vec<String> {
    let mut specs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_spec = |raw: &str| {
        let s = raw.trim();
        if (s.starts_with("./") || s.starts_with("../"))
            && s.len() <= 160
            && seen.insert(s.to_owned())
        {
            specs.push(s.to_owned());
        }
    };
    for line in source.lines().take(120) {
        let trimmed = line.trim();
        // JS/TS: `import ... from './x'`, `export ... from './x'`, `require('./x')`
        for marker in [" from '", " from \"", "require('", "require(\""] {
            if let Some((_, after)) = trimmed.split_once(marker) {
                let quote = if marker.ends_with('\'') { '\'' } else { '"' };
                if let Some((spec, _)) = after.split_once(quote) {
                    push_spec(spec);
                }
            }
        }
        // Python: `from .sub.mod import X` or `from ..base import Y`
        if let Some(after_from) = trimmed.strip_prefix("from ") {
            if after_from.starts_with('.') {
                if let Some((module_part, _)) = after_from.split_once(" import ") {
                    let dots = module_part.bytes().take_while(|&b| b == b'.').count();
                    let rest = &module_part[dots..];
                    if dots >= 1 && !rest.is_empty() && !rest.contains(' ') {
                        let prefix = if dots == 1 {
                            "./".to_owned()
                        } else {
                            "../".repeat(dots - 1)
                        };
                        let rel = format!("{prefix}{}", rest.replace('.', "/"));
                        push_spec(&rel);
                    }
                }
            }
        }
    }
    specs
}

/// Normalize a relative import specifier against `importer_path`'s parent directory and
/// try common source extensions (including TypeScript NodeNext `.js` -> `.ts`) against
/// git-tracked blobs at `target_rev`.
// trace:STORY-3120 | ai:antigravity
fn resolve_relative_import_at_rev(
    root: &Path,
    target_rev: &str,
    importer_path: &str,
    spec: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Option<(String, String)> {
    let mut parts: Vec<&str> = Path::new(importer_path)
        .parent()
        .and_then(Path::to_str)
        .unwrap_or("")
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join("/");
    let mut candidates: Vec<String> = Vec::new();
    if let Some(stem) = joined
        .strip_suffix(".js")
        .or_else(|| joined.strip_suffix(".mjs"))
        .or_else(|| joined.strip_suffix(".cjs"))
    {
        // TypeScript NodeNext ESM imports use `.js` for `.ts` source files.
        candidates.push(format!("{stem}.ts"));
        candidates.push(format!("{stem}.tsx"));
        candidates.push(joined.clone());
    } else if joined.contains('.') {
        candidates.push(joined.clone());
    } else {
        for ext in [
            ".ts",
            ".tsx",
            ".js",
            ".jsx",
            ".py",
            "/index.ts",
            "/index.js",
            "/__init__.py",
        ] {
            candidates.push(format!("{joined}{ext}"));
        }
    }
    for cand in candidates {
        let Some(safe) = is_safe_lookup_path(&cand) else {
            continue;
        };
        if is_test_like_path(&safe)
            || aida_core::review_engine::classify_raw_path_exclusion(safe.as_bytes(), excludes)
                .is_some()
        {
            continue;
        }
        if let Ok(Some(text)) = read_file_at_revision_bounded(
            root,
            Some(target_rev),
            safe.as_bytes(),
            excludes,
            LOOKUP_BLOB_BYTES_CAP,
        ) {
            if !text.trim().is_empty() {
                return Some((safe, text));
            }
        }
    }
    None
}

/// Extract relative `<ProjectReference Include="..." />` paths from a `.csproj` file,
/// normalizing Windows backslashes to POSIX `/` separators.
// trace:STORY-3120 | ai:antigravity
fn extract_csproj_project_references(source: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen = BTreeSet::new();
    for line in source.lines().take(200) {
        let Some((_, after_tag)) = line.split_once("<ProjectReference") else {
            continue;
        };
        let Some((_, after_inc)) = after_tag.split_once("Include=") else {
            continue;
        };
        let quote = after_inc.chars().next();
        if !matches!(quote, Some('"') | Some('\'')) {
            continue;
        }
        let q = quote.unwrap();
        let Some((raw_path, _)) = after_inc[1..].split_once(q) else {
            continue;
        };
        let norm = raw_path.trim().replace('\\', "/");
        if !norm.is_empty() && norm.len() <= 180 && seen.insert(norm.clone()) {
            refs.push(norm);
        }
    }
    refs
}

/// Deterministic, zero-LLM host-side lookup of cross-batch relative imports (with 1 transitive
/// base-type hop), `.csproj` `<ProjectReference>` targets, parent/base types, and same-directory
/// sibling call sites for distinctive methods added in this batch.
// trace:STORY-3120 | ai:antigravity
fn collect_batch_cross_file_conventions(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    patches: &BTreeMap<String, String>,
    content_cache: &BTreeMap<String, String>,
    excludes: &[(&str, CompiledGlob)],
) -> String {
    const MAX_IMPORT_FILES: usize = 4;
    const MAX_IMPORT_FILE_BYTES: usize = 4_096;
    const MAX_IMPORT_LINES: usize = 80;
    const MAX_BASE_TYPES: usize = 2;
    const MAX_CALL_PATTERNS: usize = 3;
    const MAX_BYTES: usize = 18_432;

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut seen_import_paths: BTreeSet<String> = BTreeSet::new();

    // 1. Resolve relative imports pointing outside this batch (plus 1 transitive base-class hop
    //    so e.g. `service.ts` -> `child.entity.ts` -> `base.entity.ts` is visible in one pass).
    let mut import_candidates: Vec<(u8, String, String)> = Vec::new();
    for file in batch_files {
        if is_test_like_path(file) {
            continue;
        }
        let Some(src) = content_cache.get(file) else {
            continue;
        };
        for spec in extract_relative_import_specs(src) {
            let lower = spec.to_ascii_lowercase();
            let priority = if lower.contains("entity")
                || lower.contains("base")
                || lower.contains("model")
                || lower.contains("schema")
                || lower.contains("service")
            {
                0u8
            } else {
                1u8
            };
            import_candidates.push((priority, file.clone(), spec));
        }
    }
    import_candidates.sort();

    let mut resolved_hop1: Vec<(String, String)> = Vec::new();
    for (_, importer, spec) in import_candidates {
        if resolved_hop1.len() >= MAX_IMPORT_FILES {
            break;
        }
        let Some((path, text)) =
            resolve_relative_import_at_rev(root, target_rev, &importer, &spec, excludes)
        else {
            continue;
        };
        if batch_set.contains(path.as_str()) || !seen_import_paths.insert(path.clone()) {
            continue;
        }
        resolved_hop1.push((path, text));
    }

    let mut resolved_all: Vec<(String, String)> = Vec::new();
    for (path, text) in resolved_hop1 {
        let mut hop2: Vec<(String, String)> = Vec::new();
        if text.contains(" extends ") || text.contains(" implements ") || text.contains("class ") {
            for spec in extract_relative_import_specs(&text) {
                if resolved_all.len() + hop2.len() + 1 >= MAX_IMPORT_FILES + 2 {
                    break;
                }
                let lower = spec.to_ascii_lowercase();
                if !lower.contains("base")
                    && !lower.contains("entity")
                    && !lower.contains("model")
                    && !lower.contains("abstract")
                {
                    continue;
                }
                if let Some((p2, t2)) =
                    resolve_relative_import_at_rev(root, target_rev, &path, &spec, excludes)
                {
                    if !batch_set.contains(p2.as_str()) && seen_import_paths.insert(p2.clone()) {
                        hop2.push((p2, t2));
                    }
                }
            }
        }
        resolved_all.push((path, text));
        resolved_all.extend(hop2);
    }

    // 1b. Resolve C# `.csproj` `<ProjectReference Include="..." />` targets (including from
    //     test projects) so cross-assembly visibility (`public partial class Program`,
    //     `<InternalsVisibleTo>`) is directly observable across batches.
    let batch_mentions_program = batch_files.iter().any(|f| {
        f.ends_with(".cs")
            && content_cache
                .get(f)
                .is_some_and(|body| body.contains("<Program>") || body.contains("typeof(Program)"))
    });
    let mut csproj_importers: Vec<String> = batch_files
        .iter()
        .filter(|f| f.ends_with(".csproj"))
        .cloned()
        .collect();
    if csproj_importers.is_empty() && batch_files.iter().any(|f| f.ends_with(".cs")) {
        for cand in content_cache.keys().filter(|k| k.ends_with(".csproj")) {
            let dir = Path::new(cand)
                .parent()
                .and_then(Path::to_str)
                .unwrap_or("");
            if !dir.is_empty()
                && batch_files
                    .iter()
                    .any(|f| f.ends_with(".cs") && f.starts_with(&format!("{dir}/")))
            {
                csproj_importers.push(cand.clone());
            }
        }
    }
    for csproj in csproj_importers {
        let Some(src) = content_cache.get(&csproj) else {
            continue;
        };
        for ref_spec in extract_csproj_project_references(src) {
            if resolved_all.len() >= MAX_IMPORT_FILES + 2 {
                break;
            }
            let Some((ref_path, ref_text)) =
                resolve_relative_import_at_rev(root, target_rev, &csproj, &ref_spec, excludes)
            else {
                continue;
            };
            if !batch_set.contains(ref_path.as_str()) && seen_import_paths.insert(ref_path.clone())
            {
                resolved_all.push((ref_path.clone(), ref_text));
            }
            if batch_mentions_program && resolved_all.len() < MAX_IMPORT_FILES + 2 {
                if let Some(ref_dir) = Path::new(&ref_path).parent().and_then(Path::to_str) {
                    let prog_rel = if ref_dir.is_empty() {
                        "Program.cs".to_owned()
                    } else {
                        format!("{ref_dir}/Program.cs")
                    };
                    if !batch_set.contains(prog_rel.as_str())
                        && seen_import_paths.insert(prog_rel.clone())
                        && aida_core::review_engine::classify_raw_path_exclusion(
                            prog_rel.as_bytes(),
                            excludes,
                        )
                        .is_none()
                    {
                        if let Ok(Some(prog_text)) = read_file_at_revision_bounded(
                            root,
                            Some(target_rev),
                            prog_rel.as_bytes(),
                            excludes,
                            LOOKUP_BLOB_BYTES_CAP,
                        ) {
                            if !prog_text.trim().is_empty() {
                                resolved_all.push((prog_rel, prog_text));
                            }
                        }
                    }
                }
            }
        }
    }

    for (path, text) in resolved_all {
        if total_bytes >= MAX_BYTES / 2 {
            break;
        }
        let all_lines: Vec<&str> = text.lines().collect();
        let mut snippet = if all_lines.len() <= MAX_IMPORT_LINES {
            all_lines.join("\n")
        } else {
            // Preserve both top declarations/imports and bottom-of-file exports/partial types
            // (e.g. `public partial class Program {}` in C# top-level statement files).
            let head = 45usize;
            let tail = MAX_IMPORT_LINES.saturating_sub(head);
            let omitted = all_lines.len().saturating_sub(head + tail);
            format!(
                "{}\n// ... ({omitted} lines omitted) ...\n{}",
                all_lines[..head].join("\n"),
                all_lines[all_lines.len() - tail..].join("\n")
            )
        };
        if snippet.len() > MAX_IMPORT_FILE_BYTES {
            let half = MAX_IMPORT_FILE_BYTES / 2;
            let mut head_end = half;
            while head_end > 0 && !snippet.is_char_boundary(head_end) {
                head_end -= 1;
            }
            let mut tail_start = snippet.len().saturating_sub(half);
            while tail_start < snippet.len() && !snippet.is_char_boundary(tail_start) {
                tail_start += 1;
            }
            snippet = format!(
                "{}\n// ... (middle truncated) ...\n{}",
                &snippet[..head_end],
                &snippet[tail_start..]
            );
        }
        let block = format!(
            "### Imported Reference File {}\n{}\n",
            code_span(&path),
            fenced(&snippet)
        );
        if total_bytes + block.len() > MAX_BYTES {
            break;
        }
        total_bytes += block.len();
        sections.push(block);
    }

    // 1c. Same-directory unmodified callee definitions (e.g. C# extension methods, Go/Kotlin
    //     package helpers) called by added lines in this batch.
    let same_dir_defs = collect_same_dir_callee_definitions(
        root,
        target_rev,
        batch_files,
        patches,
        content_cache,
        excludes,
        &mut seen_import_paths,
    );
    if !same_dir_defs.is_empty() {
        let remaining = MAX_BYTES.saturating_sub(total_bytes);
        if remaining >= 256 {
            let capped = if same_dir_defs.len() <= remaining {
                same_dir_defs
            } else {
                let mut end = remaining;
                while end > 0 && !same_dir_defs.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}\n... (truncated)\n", &same_dir_defs[..end])
            };
            total_bytes += capped.len();
            sections.push(capped);
        }
    }

    // 2. Grep for base types (`class Foo`) and distinctive sibling method calls (`.Method(`).
    let base_types = extract_added_base_types(batch_files, patches);
    let calls = extract_added_distinctive_calls(batch_files, patches);
    let mut grep_queries: Vec<String> = Vec::new();
    for base in base_types.into_iter().take(MAX_BASE_TYPES) {
        let already_in_imports = sections
            .iter()
            .any(|s| s.contains(&format!("class {base}")));
        if !already_in_imports {
            grep_queries.push(format!("class {base}"));
        }
    }
    for call in calls.into_iter().take(MAX_CALL_PATTERNS) {
        grep_queries.push(format!(".{call}("));
    }

    if !grep_queries.is_empty() {
        let req = Pass0LookupRequest {
            lookup_files: Vec::new(),
            lookup_grep: grep_queries,
        };
        let fetched = fulfill_pass0_lookup_request(root, target_rev, batch_files, excludes, &req);
        if !fetched.is_empty() {
            let body = fetched
                .split_once("\n\n")
                .map(|(_, rest)| rest)
                .unwrap_or(&fetched);
            let remaining = MAX_BYTES.saturating_sub(total_bytes);
            if remaining >= 256 {
                let capped = if body.len() <= remaining {
                    body.to_owned()
                } else {
                    let mut end = remaining;
                    while end > 0 && !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}\n... (truncated)\n", &body[..end])
                };
                sections.push(capped);
            }
        }
    }

    if sections.is_empty() {
        return String::new();
    }
    let body = sections.join("\n");
    format!(
        "## Cross-File Imports, Base Types & Sibling Call-Site Conventions (Read-Only Reference)\n\
         Compare the added code in this batch against these screened imported types, parent classes, \
         and sibling call sites from elsewhere in the repository (for example required primary keys, \
         delete-before-create rules, locks, or cleanup invariants):\n\n{body}"
    )
}

/// Deterministic post-Finder host lookup for Pass-2 Challenger: extracts distinctive
/// backticked patterns/identifiers, non-backticked high-severity symbols, relative paths,
/// and cross-batch modified sibling files referenced in Pass-1's candidate findings so
/// Challenger can verify cross-batch claims instead of dismissing unseen layers.
// trace:STORY-3120 | ai:antigravity
fn collect_challenger_evidence_for_findings(
    root: &Path,
    target_rev: &str,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
    content_cache: &BTreeMap<String, String>,
    rows: &[RawReviewFinding],
    existing_context: &str,
) -> String {
    const MAX_BYTES: usize = 10_240;
    const MAX_CACHE_SIBLINGS: usize = 2;
    const MAX_CACHE_FILE_BYTES: usize = 4_096;
    const STOP_WORDS: &[&str] = &[
        "about", "after", "before", "because", "between", "batch", "change", "check", "class",
        "could", "default", "error", "existing", "field", "first", "function", "guard", "handle",
        "index", "input", "issue", "method", "module", "other", "output", "request", "response",
        "result", "return", "should", "state", "struct", "their", "there", "using", "value",
        "where", "which", "while", "without", "would",
    ];

    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut sections: Vec<String> = Vec::new();
    let mut total_bytes: usize = 0;

    // 1. Cross-batch modified sibling files from `content_cache` whose file stem appears
    //    as a word in a candidate finding's message (e.g. "encryption layer" -> `encryption.rs`).
    let mut message_words: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        for word in row
            .message
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        {
            let lower = word.to_ascii_lowercase();
            if lower.len() >= 5 && !STOP_WORDS.contains(&lower.as_str()) {
                message_words.insert(lower);
            }
        }
    }
    if !message_words.is_empty() && !content_cache.is_empty() {
        let mut matched_paths: Vec<(bool, String)> = Vec::new();
        for path in content_cache.keys() {
            if batch_set.contains(path.as_str())
                || is_test_like_path(path)
                || existing_context.contains(&format!("### Imported Reference File `{path}`"))
                || existing_context.contains(&format!("### Target File Context: `{path}`"))
                || aida_core::review_engine::classify_raw_path_exclusion(path.as_bytes(), excludes)
                    .is_some()
            {
                continue;
            }
            let stem = Path::new(path)
                .file_stem()
                .and_then(OsStr::to_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if stem.len() >= 5
                && !STOP_WORDS.contains(&stem.as_str())
                && message_words.contains(&stem)
            {
                let same_prefix = batch_files.iter().any(|b| {
                    let b_top = b.split('/').next().unwrap_or("");
                    let p_top = path.split('/').next().unwrap_or("");
                    !b_top.is_empty() && b_top == p_top
                });
                matched_paths.push((!same_prefix, path.clone()));
            }
        }
        matched_paths.sort();
        for (_, path) in matched_paths.into_iter().take(MAX_CACHE_SIBLINGS) {
            let Some(body) = content_cache.get(&path) else {
                continue;
            };
            if body.trim().is_empty() {
                continue;
            }
            let snippet = if body.len() <= MAX_CACHE_FILE_BYTES {
                body.clone()
            } else {
                let half = MAX_CACHE_FILE_BYTES / 2;
                let mut head_end = half;
                while head_end > 0 && !body.is_char_boundary(head_end) {
                    head_end -= 1;
                }
                let mut tail_start = body.len().saturating_sub(half);
                while tail_start < body.len() && !body.is_char_boundary(tail_start) {
                    tail_start += 1;
                }
                format!(
                    "{}\n// ... (middle truncated) ...\n{}",
                    &body[..head_end],
                    &body[tail_start..]
                )
            };
            let block = format!(
                "### Cross-Batch Modified File {}\n{}\n",
                code_span(&path),
                fenced(&snippet)
            );
            if total_bytes + block.len() <= MAX_BYTES {
                total_bytes += block.len();
                sections.push(block);
            }
        }
    }

    // 2. Backticked paths, query suffixes (`*.svg?raw`), and distinctive symbols (plus
    //    unbackticked CamelCase/snake_case symbols on `high`/`critical` findings).
    let mut lookup_files = Vec::new();
    let mut lookup_grep = Vec::new();
    let mut seen_files = BTreeSet::new();
    let mut seen_greps = BTreeSet::new();

    for row in rows {
        let text = &row.message;
        let mut rest = text.as_str();
        while let Some((_, after_open)) = rest.split_once('`') {
            let Some((span, after_close)) = after_open.split_once('`') else {
                break;
            };
            rest = after_close;
            let token = span.trim();
            if token.len() < 4 || token.len() > 80 {
                continue;
            }
            if token.contains('/') && !token.contains('*') && !token.contains(' ') {
                if let Some(safe) = is_safe_lookup_path(token) {
                    if !existing_context.contains(&safe) && seen_files.insert(safe.clone()) {
                        lookup_files.push(safe);
                    }
                }
            } else if let Some(idx) = token.find('?') {
                // Resource query suffixes like `*.svg?raw` -> grep `?raw`
                let suffix = &token[idx..];
                if suffix.len() >= 4
                    && suffix.len() <= 24
                    && !suffix.contains(' ')
                    && seen_greps.insert(suffix.to_owned())
                {
                    lookup_grep.push(suffix.to_owned());
                }
            } else if is_valid_lookup_grep(token).is_some()
                && !token.contains(' ')
                && !token.contains('*')
                && (token.contains('_') || token.bytes().skip(1).any(|b| b.is_ascii_uppercase()))
                && token.len() >= 8
                && !existing_context.contains(&format!("### Grep Match `{token}`"))
                && seen_greps.insert(token.to_owned())
            {
                lookup_grep.push(token.to_owned());
            }
        }
        if matches!(
            row.severity.to_ascii_lowercase().as_str(),
            "high" | "critical"
        ) {
            for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                if word.len() >= 10
                    && word.len() <= 48
                    && (word.contains('_')
                        || (word.as_bytes()[0].is_ascii_alphabetic()
                            && word.bytes().skip(1).any(|b| b.is_ascii_uppercase())))
                    && is_valid_lookup_grep(word).is_some()
                    && !existing_context.contains(&format!("### Grep Match `{word}`"))
                    && seen_greps.insert(word.to_owned())
                {
                    lookup_grep.push(word.to_owned());
                }
            }
        }
    }

    if !lookup_files.is_empty() || !lookup_grep.is_empty() {
        let req = Pass0LookupRequest {
            lookup_files,
            lookup_grep,
        };
        let fetched = fulfill_pass0_lookup_request(root, target_rev, batch_files, excludes, &req);
        if !fetched.is_empty() {
            let body = fetched
                .split_once("\n\n")
                .map(|(_, rest)| rest)
                .unwrap_or(&fetched);
            let remaining = MAX_BYTES.saturating_sub(total_bytes);
            if remaining >= 256 {
                let capped = if body.len() <= remaining {
                    body.to_owned()
                } else {
                    let mut end = remaining;
                    while end > 0 && !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}\n... (truncated)\n", &body[..end])
                };
                sections.push(capped);
            }
        }
    }

    if sections.is_empty() {
        return String::new();
    }
    let body = sections.join("\n");
    format!(
        "\n## Host-Fetched Cross-File Verification Evidence (Read-Only)\n\
         Verify whether these screened cross-batch files and consumer/fallback snippets confirm \
         or refute the candidate findings above:\n\n{body}"
    )
}

/// Run each batch prompt; any runner error, unparsable output, finding outside
/// the inventory or its batch, or ledger row outside its batch refuses the
/// whole run. The
/// returned ledger keeps only files the runner reports `reviewed`, so a skip
/// or silence leaves the file unaccounted when the caller verifies coverage.
/// With a `challenger`, each batch's findings must then be reproduced (kept)
/// or refuted (returned apart) by it. An unusable verdict leaves its rows unchallenged.
///
/// Finder passes execute in bounded parallel chunks of up to 4 concurrent
/// batches (`std::thread::scope`) inside the S3a deadline/caps, joining in
/// deterministic batch order before Challenger verification. Challenger passes
/// probe the first pending batch sequentially (preserving fail-fast when the
/// challenger is unavailable) and execute subsequent batches concurrently up to 4.
// trace:STORY-3120 | ai:claude
/// Resolve an optional secondary Finder (`--second-finder` or trusted-base `second_finder`)
/// for multi-vendor dual-finder discovery. Supports `"auto"` (first installed verified vendor
/// different from primary) or an explicit vendor name. Refuses missing explicit binaries.
// trace:STORY-3120 | ai:antigravity
fn resolve_second_finder_call<'a>(
    primary: &RunnerCall<'a>,
    spec: Option<&str>,
    effort_override: Option<&str>,
    trusted: &TrustedBase,
) -> Result<Option<RunnerCall<'a>>> {
    let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    let vendor = if raw.eq_ignore_ascii_case("auto") {
        let primary_prog = primary.vendor().map(|v| v.program);
        let picked = REVIEW_VENDORS.iter().copied().find(|v| {
            v.confinement_verified
                && Some(v.program) != primary_prog
                && primary.on_path(v).is_some()
        });
        let Some(v) = picked else {
            eprintln!(
                "dual-finder review: no secondary confinement-verified vendor installed on PATH; \
                 continuing with single finder ({})",
                primary.label()
            );
            return Ok(None);
        };
        v
    } else {
        review_vendor_ext(raw).context("--second-finder")?
    };

    let mut second = RunnerCall {
        agent: Some(vendor),
        checkout: primary.checkout,
        parent_env: primary.parent_env,
        pass: "finder-2",
        deadline: primary.deadline,
        stdout_cap: primary.stdout_cap,
        stderr_cap: primary.stderr_cap,
        sign_in_elapsed: None,
        tuning: Default::default(),
    };
    ensure_agent_installed(&second)?;
    let inherited_effort = effort_override.or_else(|| {
        primary
            .tuning
            .effort()
            .filter(|e| vendor.efforts.contains(e))
    });
    second.tuning = resolve_for_run(
        second.vendor(),
        primary.parent_env,
        (inherited_effort, None),
        trusted,
    )?;
    eprintln!(
        "dual-finder review: primary={} secondary={} (effort={})",
        primary.label(),
        second.label(),
        second.tuning.effort().unwrap_or("default")
    );
    Ok(Some(second))
}

/// Extract normalized significant words (`len >= 4`) and backticked identifiers from a finding message
/// for pre-Challenger dual-finder deduplication.
// trace:STORY-3120 | ai:antigravity
fn dual_finder_tokens(msg: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    const STOP: &[&str] = &[
        "that", "this", "with", "from", "when", "then", "than", "into", "over", "only", "also",
        "does", "will", "have", "been", "were", "what", "which", "where", "while", "should",
        "could", "would", "there", "their", "about", "after", "before", "because", "without",
        "still", "never", "always", "other", "every", "using", "value", "error", "code", "line",
        "file", "path", "call", "check", "state", "return", "returns", "result",
    ];
    let mut backticks = BTreeSet::new();
    let mut rest = msg;
    while let Some((_, after_open)) = rest.split_once('`') {
        if let Some((inside, after_close)) = after_open.split_once('`') {
            let clean = inside.trim();
            if clean.len() >= 3 && clean.len() <= 64 && !clean.contains(' ') {
                backticks.insert(clean.to_ascii_lowercase());
            }
            rest = after_close;
        } else {
            break;
        }
    }
    let words: BTreeSet<String> = msg
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 4 && !STOP.contains(&w.as_str()))
        .collect();
    (backticks, words)
}

/// Merge primary and secondary Finder candidate lists on a batch before Pass-2 Challenger.
/// Deduplicates findings on the same file by line proximity + shared category/tokens, shared
/// backticked identifiers (`>= 2`), or high word Jaccard (`>= 0.45`), promoting severity to
/// the higher of the two on duplicates and preserving all novel secondary findings.
// trace:STORY-3120 | ai:antigravity
fn merge_dual_finder_findings(
    mut primary: Vec<RawReviewFinding>,
    secondary: Vec<RawReviewFinding>,
) -> Vec<RawReviewFinding> {
    if secondary.is_empty() {
        return primary;
    }
    let mut primary_tokens: Vec<(BTreeSet<String>, BTreeSet<String>)> = primary
        .iter()
        .map(|f| dual_finder_tokens(&f.message))
        .collect();

    for sec in secondary {
        let (sec_bt, sec_words) = dual_finder_tokens(&sec.message);
        let dup_idx = primary
            .iter()
            .zip(primary_tokens.iter())
            .position(|(p, (p_bt, p_words))| {
                if p.path != sec.path {
                    return false;
                }
                let shared_bt = p_bt.intersection(&sec_bt).count();
                let shared_words = p_words.intersection(&sec_words).count();
                if shared_bt >= 2 {
                    return true;
                }
                let p_line = p
                    .resolved_span
                    .as_ref()
                    .map(|s| s.start_line)
                    .or(p.start_line);
                let s_line = sec
                    .resolved_span
                    .as_ref()
                    .map(|s| s.start_line)
                    .or(sec.start_line);
                if let (Some(pl), Some(sl)) = (p_line, s_line) {
                    if pl.abs_diff(sl) <= 12
                        && (p.category == sec.category || shared_words >= 2 || shared_bt >= 1)
                    {
                        return true;
                    }
                }
                let union = p_words.union(&sec_words).count();
                union > 0
                    && (shared_words * 100 >= union * 45
                        || (shared_words >= 4 && shared_words * 100 >= union * 30))
            });
        if let Some(idx) = dup_idx {
            if effective_severity_rank(&sec) > effective_severity_rank(&primary[idx]) {
                primary[idx].severity = sec.severity;
            }
        } else {
            primary_tokens.push((sec_bt, sec_words));
            primary.push(sec);
        }
    }
    primary
}

#[cfg(test)]
thread_local! {
    static INLINE_CHALLENGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CHALLENGER_CLOCK: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static CHALLENGER_ALLOWANCES: std::cell::RefCell<Vec<std::time::Duration>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// True when `raw` holds one JSON object matching the challenger `{"verdicts":[...]}`
/// envelope (even if a verdict label is unknown or has the wrong JSON type), proving the
/// runner started and spoke the verdict contract rather than failing to run.
// trace:BUG-2951 | ai:antigravity
fn challenger_output_has_verdict_envelope(raw: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct ProbeVerdict {
        #[allow(dead_code)]
        index: serde_json::Value,
        #[allow(dead_code)]
        verdict: serde_json::Value,
    }
    #[derive(serde::Deserialize)]
    struct ProbeEnvelope {
        #[allow(dead_code)]
        verdicts: Vec<ProbeVerdict>,
    }
    let parse_at = |at: usize| {
        let mut stream =
            serde_json::Deserializer::from_str(&raw[at..]).into_iter::<ProbeEnvelope>();
        stream
            .next()
            .and_then(Result::ok)
            .map(|_| at + stream.byte_offset())
    };
    let starts = |from: usize| raw[from..].match_indices('{').map(move |(i, _)| from + i);
    for at in starts(0) {
        if let Some(end) = parse_at(at) {
            return !starts(end).any(|next| parse_at(next).is_some());
        }
    }
    false
}

fn challenger_now() -> Instant {
    #[cfg(test)]
    if let Some(now) = CHALLENGER_CLOCK.get() {
        CHALLENGER_CLOCK.set(Some(now + std::time::Duration::from_millis(450)));
        return now;
    }
    Instant::now()
}

fn review_batches(
    call: &RunnerCall<'_>,
    second_finder: Option<&RunnerCall<'_>>,
    challenge: Option<(&RunnerCall<'_>, Option<String>)>,
    lookup: Option<Pass0LookupEnv<'_>>,
    batches: &[ReviewBatch],
    prompt: impl FnMut(&ReviewBatch, (bool, bool)) -> Result<String>,
    inventory: &ClassifiedInventory,
) -> Result<BatchesOutcome> {
    let (finder, inv) = (second_finder, inventory);
    review_batches_from(call, finder, challenge, lookup, batches, prompt, inv, None)
}

/// [`review_batches`], or with `resume` the saved Finder rows in place of
/// every Finder reply: no Finder, Pass-0 or retry call starts, and the rows
/// pass the same parse and batch checks. trace:BUG-2904 | ai:claude
#[allow(clippy::too_many_arguments)]
fn review_batches_from(
    call: &RunnerCall<'_>,
    second_finder: Option<&RunnerCall<'_>>,
    challenge: Option<(&RunnerCall<'_>, Option<String>)>,
    lookup: Option<Pass0LookupEnv<'_>>,
    batches: &[ReviewBatch],
    mut prompt: impl FnMut(&ReviewBatch, (bool, bool)) -> Result<String>,
    inventory: &ClassifiedInventory,
    resume: Option<&finder_bundle::FinderBundle>,
) -> Result<BatchesOutcome> {
    const MAX_CONCURRENT_BATCHES: usize = 4;
    let (mut found, mut ledger, mut refuted) = (Vec::new(), CoverageLedger::default(), Vec::new());
    let (challenge, cause) = challenge.map_or((None, None), |(p, c)| (Some(p), c));
    // trace:BUG-2960 | ai:codex
    let mut challenger_blocked = cause.is_some();
    let mut unchallenged = Unchallenged {
        cause,
        ..Default::default()
    };
    let mut metrics = RunnerExecutionMetrics::default();
    let mut challenger_verified = false;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let (prompt_bytes, response_bytes) = (AtomicUsize::new(0), AtomicUsize::new(0));

    let mut remaining = BTreeMap::new();
    for batch in batches.iter().filter(|b| b.chunk.is_some()) {
        *remaining.entry(&batch.files[0]).or_insert(0usize) += 1;
    }
    let mut contexts = Vec::with_capacity(batches.len());
    for batch in batches {
        contexts.push(prompt(batch, (true, true))?);
    }
    let cross = lookup.is_some_and(|l| l.cross_batch);
    let mut bases = attached_contexts(batches, cross, &mut prompt)?;

    // Host-brokered Pass-0 lookup: bounded, opt-outable low-effort call asks for
    // up to 4 files / 4 literal grep patterns, and AIDA fetches screened
    // git-tracked snippets on the host before Pass-1 Finder and Pass-2 Challenger.
    // Cost is bounded by `max_pass0_batches`, total prompt bytes (`96 KiB`), and
    // a 45s per-call deadline, and all prompt/response bytes & elapsed ms are
    // accounted in `metrics`. trace:STORY-3120 | ai:antigravity
    let pass0 = lookup.filter(|l| l.pass0_enabled && resume.is_none());
    if let (Some(lookup_env), Some(vendor)) = (pass0, call.vendor()) {
        let low_effort = vendor.efforts.iter().copied().find(|&e| e == "low");
        let lookup_call = RunnerCall {
            agent: call.agent,
            checkout: call.checkout,
            parent_env: call.parent_env,
            pass: "lookup",
            deadline: std::time::Duration::from_secs(45).min(call.deadline),
            stdout_cap: call.stdout_cap,
            stderr_cap: call.stderr_cap,
            sign_in_elapsed: call.sign_in_elapsed,
            tuning: call.tuning.with_effort(low_effort),
        };
        let limits = (lookup_env.max_pass0_batches, lookup_env.cross_batch);
        let lookup_jobs = pass0_lookup_jobs(batches, &contexts, limits, &mut prompt)?;
        for job_chunk in lookup_jobs.chunks(MAX_CONCURRENT_BATCHES) {
            let pass0_start = std::time::Instant::now();
            let fetched: Vec<(usize, usize, usize, String)> = std::thread::scope(|s| {
                let handles: Vec<_> = job_chunk
                    .iter()
                    .map(|(i, input)| {
                        let i = *i;
                        let batch_files = &batches[i].files;
                        let existing = bases[i].as_deref().unwrap_or(&contexts[i]);
                        let prompt_bytes = input.len();
                        let lc = &lookup_call;
                        s.spawn(move || {
                            let raw = match lc.run(input) {
                                Ok(raw) => raw,
                                Err(err) => {
                                    eprintln!(
                                        "pass-0 lookup skipped for batch {} ({err:#})",
                                        i + 1
                                    );
                                    return (i, prompt_bytes, 0, String::new());
                                }
                            };
                            let resp_bytes = raw.len();
                            let mut req = parse_pass0_lookup_request(&raw);
                            drop_attached_lookups(&mut req, existing);
                            if req.lookup_files.is_empty() && req.lookup_grep.is_empty() {
                                return (i, prompt_bytes, resp_bytes, String::new());
                            }
                            let extra = fulfill_pass0_lookup_request(
                                lookup_env.root,
                                lookup_env.target_rev,
                                batch_files,
                                lookup_env.excludes,
                                &req,
                            );
                            (i, prompt_bytes, resp_bytes, extra)
                        })
                    })
                    .collect();
                handles.into_iter().filter_map(|h| h.join().ok()).collect()
            });
            metrics.finder_elapsed_ms += pass0_start.elapsed().as_millis() as u64;
            for (i, p_bytes, r_bytes, extra) in fetched {
                metrics.finder_prompt_bytes += p_bytes;
                metrics.finder_response_bytes += r_bytes;
                if !extra.is_empty() {
                    contexts[i].push_str(&extra);
                    if let Some(b) = bases[i].as_mut() {
                        b.push_str(&extra);
                    }
                }
            }
        }
    }

    let indexed: Vec<(usize, &ReviewBatch, &str)> = batches
        .iter()
        .zip(contexts.iter())
        .enumerate()
        .map(|(i, (b, c))| (i, b, c.as_str()))
        .collect();

    let finder_chunk_size = if second_finder.is_some() {
        2
    } else {
        MAX_CONCURRENT_BATCHES
    };
    for chunk in indexed.chunks(finder_chunk_size) {
        let finder_start = std::time::Instant::now();
        let (finder_outputs, second_outputs): (
            Vec<Result<(String, PathBuf, usize)>>,
            Vec<Option<Result<(String, PathBuf, usize)>>>,
        ) = std::thread::scope(|s| {
            if let Some(saved) = resume {
                return saved_replies(saved, chunk);
            }
            let primary_handles: Vec<_> = chunk
                .iter()
                .map(|&(i, _batch, context)| {
                    s.spawn(move || {
                        let fail = |pass: &RunnerCall<'_>, what: &str, e: anyhow::Error| {
                            runner_failure(pass, &format!("{what} {}", i + 1), e)
                        };
                        let full_prompt = format!("{PROMPT_HEAD}{context}");
                        let prompt_bytes = full_prompt.len();
                        let (out, prog) = run_with_transient_retry(call, &full_prompt)
                            .map_err(|e| fail(call, "review batch", e))?;
                        Ok((out, prog, prompt_bytes))
                    })
                })
                .collect();
            let secondary_handles: Vec<_> = chunk
                .iter()
                .map(|&(i, _batch, context)| {
                    second_finder.map(|sf| {
                        s.spawn(move || {
                            let fail = |pass: &RunnerCall<'_>, what: &str, e: anyhow::Error| {
                                runner_failure(pass, &format!("{what} {}", i + 1), e)
                            };
                            let full_prompt = format!("{PROMPT_HEAD}{context}");
                            let prompt_bytes = full_prompt.len();
                            let (out, prog) = run_with_transient_retry(sf, &full_prompt)
                                .map_err(|e| fail(sf, "review batch", e))?;
                            Ok((out, prog, prompt_bytes))
                        })
                    })
                })
                .collect();
            let p_out = primary_handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("review batch thread panicked")))
                })
                .collect();
            let s_out = secondary_handles
                .into_iter()
                .map(|opt| {
                    opt.map(|h| {
                        h.join().unwrap_or_else(|_| {
                            Err(anyhow::anyhow!("secondary review batch thread panicked"))
                        })
                    })
                })
                .collect();
            (p_out, s_out)
        });
        metrics.finder_elapsed_ms += finder_start.elapsed().as_millis() as u64;

        let mut pending_challenges = Vec::new();

        for ((&(i, batch, context), finder_res), second_res) in
            chunk.iter().zip(finder_outputs).zip(second_outputs)
        {
            let fail = |pass: &RunnerCall<'_>, what: &str, e: anyhow::Error| {
                runner_failure(pass, &format!("{what} {}", i + 1), e)
            };
            let (out, prog, prompt_bytes) = finder_res?;
            metrics
                .finder_program
                .get_or_insert_with(|| prog.display().to_string());
            metrics.finder_prompt_bytes += prompt_bytes;
            metrics.finder_response_bytes += out.len();
            let mut retried = false;
            let parse = aida_core::review_engine::parse_runner_findings_json;
            let mut ask_again = |reason: &str, retry_prompt: &str| -> Result<String> {
                metrics.finder_retries.push(FinderRetryRecord {
                    batch_index: batch.batch_index,
                    reason: reason.into(),
                });
                let t0 = std::time::Instant::now();
                let (reply, _) = run_with_transient_retry(call, retry_prompt)?;
                metrics.finder_elapsed_ms += t0.elapsed().as_millis() as u64;
                metrics.finder_prompt_bytes += retry_prompt.len();
                metrics.finder_response_bytes += reply.len();
                Ok(reply)
            };
            let no_second_answer = |e: anyhow::Error| {
                let e = fail(call, "review batch retry", e);
                eprintln!("{e:#}; the files it was asked for do not count as reviewed");
            };
            let (mut rows, mut files) = match parse(&out) {
                Ok(parsed) => parsed,
                Err(_) => {
                    // Ask at most once on malformed Finder JSON. trace:BUG-2931 | ai:antigravity
                    retried = true;
                    eprintln!("review batch {}: malformed JSON; asking once more", i + 1);
                    let p = format!(
                        "{PROMPT_HEAD}{context}\n\nIMPORTANT: Your previous response was not valid JSON. \
                         Reply with ONLY one raw JSON object: {{\"findings\":[...],\"files\":[...]}}.\n"
                    );
                    // No usable second answer: the batch stays uncovered, so the
                    // report is written and fails coverage. trace:BUG-2931 | ai:claude
                    ask_again("malformed_json", &p)
                        .and_then(|reply| parse(&reply).map_err(anyhow::Error::msg))
                        .unwrap_or_else(|e| {
                            no_second_answer(e);
                            Default::default()
                        })
                }
            };
            // trace:BUG-2929 | ai:claude
            let unclear = |e: &&FileCoverageEntry| e.status == FileCoverageStatus::NotUnderstood;
            let unclear_count = files.files.iter().filter(unclear).count();
            if unclear_count > 0 {
                eprintln!(
                    "review batch {}: file entries with a status that was not understood: {unclear_count}; those files do not count as reviewed",
                    i + 1
                );
            }
            let normalize_window =
                |part: &PatchWindow,
                 rows: &mut [RawReviewFinding],
                 files: Option<&mut CoverageLedger>| {
                    for row in rows.iter_mut() {
                        if row.path == batch.label {
                            row.path.clone_from(&batch.files[0]);
                        }
                        row.resolved_span = row
                            .existing_code
                            .as_deref()
                            .and_then(|snippet| window_anchor(part, snippet, row.start_line));
                        let span = row.resolved_span.as_ref();
                        row.start_line = span
                            .map(|s| s.start_line)
                            .or_else(|| row.start_line.filter(|n| part.target_lines.contains(n)));
                        row.end_line = span.map(|s| s.end_line);
                        row.anchor_status =
                            Some(span.map_or("unanchored", |s| &s.match_kind).into());
                    }
                    if let Some(ledger_files) = files {
                        for entry in &mut ledger_files.files {
                            if entry.path == batch.label {
                                entry.path.clone_from(&batch.files[0]);
                            }
                        }
                    }
                };
            if let Some(part) = &batch.chunk {
                normalize_window(part, &mut rows, Some(&mut files));
            }
            // A batch's runner saw only its own files. trace:STORY-3120 | ai:claude
            let in_batch = |rows: &[RawReviewFinding], files: &CoverageLedger| -> Result<()> {
                ensure_in_inventory(inventory, rows)?;
                for row in rows {
                    anyhow::ensure!(
                        batch.files.contains(&row.path),
                        "review batch {} cites a finding outside its batch: {:?}",
                        i + 1,
                        row.path
                    );
                }
                for entry in &files.files {
                    anyhow::ensure!(
                        batch.files.contains(&entry.path),
                        "review batch {} reports coverage for a file outside it: {:?}",
                        i + 1,
                        entry.path
                    );
                }
                Ok(())
            };
            // A stray path rejects a second answer only. trace:BUG-2931 | ai:claude
            match in_batch(&rows, &files) {
                Err(e) if retried => {
                    no_second_answer(e);
                    (rows, files) = Default::default();
                }
                checked => checked?,
            }
            // Ask at most once for omitted, skipped, or unrecognized-status reviewable files;
            // keep NotUnderstood fail-closed unless the retry gives an unambiguous `reviewed`.
            // trace:BUG-2931 BUG-2943 | ai:antigravity
            let initial_ambiguous: BTreeSet<String> = files
                .files
                .iter()
                .filter(|e| e.status == FileCoverageStatus::NotUnderstood)
                .map(|e| e.path.clone())
                .collect();
            let seen: BTreeSet<String> = files
                .files
                .iter()
                .filter(|e| {
                    e.status == FileCoverageStatus::Reviewed && !initial_ambiguous.contains(&e.path)
                })
                .map(|e| e.path.clone())
                .collect();
            let missed: Vec<_> = batch
                .files
                .iter()
                .filter(|p| !seen.contains(p.as_str()))
                .cloned()
                .collect();
            if !retried && !missed.is_empty() && resume.is_none() {
                let any_listed = missed
                    .iter()
                    .any(|p| files.files.iter().any(|e| &e.path == p));
                let retry_reason = if any_listed {
                    "uncovered_files"
                } else {
                    "omitted_files"
                };
                eprintln!(
                    "review batch {}: {} uncovered file(s); retrying once ({retry_reason})",
                    i + 1,
                    missed.len()
                );
                let asked = ReviewBatch {
                    files: missed.clone(),
                    ..batch.clone()
                };
                let ctx = prompt(&asked, (false, true))?;
                let list = missed
                    .iter()
                    .map(|p| format!("- `{p}`"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let p = format!("{PROMPT_HEAD}{ctx}\n\nIMPORTANT: Review ONLY these uncovered reviewable file(s) and return one raw JSON object with exact status \"reviewed\" for each (do not use \"skipped\" or any other status string):\n{list}\n");
                // trace:BUG-2931 BUG-2943 | ai:antigravity
                let second = ask_again(retry_reason, &p).and_then(|reply| {
                    let (mut rows, mut files) = parse(&reply).map_err(anyhow::Error::msg)?;
                    if let Some(part) = &batch.chunk {
                        normalize_window(part, &mut rows, Some(&mut files));
                    }
                    in_batch(&rows, &files)?;
                    Ok((rows, files))
                });
                match second {
                    Ok((mut r_rows, r_files)) => {
                        let same = |x: &RawReviewFinding, r: &RawReviewFinding| {
                            (&x.path, x.start_line, &x.message, &x.existing_code)
                                == (&r.path, r.start_line, &r.message, &r.existing_code)
                        };
                        r_rows.retain(|r| {
                            missed.contains(&r.path) && !rows.iter().any(|x| same(x, r))
                        });
                        rows.extend(r_rows);
                        let retried_paths: BTreeSet<String> = r_files
                            .files
                            .iter()
                            .filter(|e| missed.contains(&e.path))
                            .map(|e| e.path.clone())
                            .collect();
                        files.files.retain(|e| !retried_paths.contains(&e.path));
                        files.files.extend(
                            r_files
                                .files
                                .into_iter()
                                .filter(|e| missed.contains(&e.path)),
                        );
                    }
                    Err(e) => no_second_answer(e),
                }
            }
            if let (Some(sf), Some(sec_res)) = (second_finder, second_res) {
                match sec_res {
                    Ok((sec_out, sec_prog, sec_prompt_bytes)) => {
                        metrics
                            .second_finder_program
                            .get_or_insert_with(|| sec_prog.display().to_string());
                        metrics.finder_prompt_bytes += sec_prompt_bytes;
                        metrics.finder_response_bytes += sec_out.len();
                        match aida_core::review_engine::parse_runner_findings_json(&sec_out) {
                            Ok((mut sec_rows, _)) => {
                                if let Some(part) = &batch.chunk {
                                    normalize_window(part, &mut sec_rows, None);
                                }
                                sec_rows.retain(|r| batch.files.contains(&r.path));
                                if ensure_in_inventory(inventory, &sec_rows).is_ok() {
                                    if batch.chunk.is_none() {
                                        if let Some(lookup_env) = lookup {
                                            let read =
                                                |p: &str| lookup_env.content_cache.get(p).cloned();
                                            rows = anchor_findings_with(&rows, read);
                                            sec_rows = anchor_findings_with(&sec_rows, read);
                                        }
                                    }
                                    rows = merge_dual_finder_findings(rows, sec_rows);
                                }
                            }
                            Err(err) => {
                                eprintln!(
                                    "dual-finder review: {} batch {} output skipped ({err})",
                                    sf.label(),
                                    i + 1
                                );
                            }
                        }
                    }
                    Err(err) => {
                        if err.is::<AuthRequired>() || err.is::<QuotaExceeded>() {
                            return Err(err);
                        }
                        eprintln!(
                            "dual-finder review: {} batch {} failed ({err:#}); keeping primary findings",
                            sf.label(),
                            i + 1
                        );
                    }
                }
            }
            if challenge.is_some() && resume.is_none() {
                // trace:BUG-2904 | ai:claude
                metrics.finder_outputs.push(finder_bundle::BatchFindings {
                    batch_index: batch.batch_index,
                    findings: rows.clone(),
                });
            }
            match challenge {
                Some(_) if challenger_blocked => {
                    unchallenged.skip(&rows, true);
                }
                Some(_) if !rows.is_empty() => {
                    const MAX_CHALLENGER_FINDINGS_PER_CALL: usize = 8;
                    let chall_context = match lookup {
                        Some(lookup_env) => {
                            let evidence = collect_challenger_evidence_for_findings(
                                lookup_env.root,
                                lookup_env.target_rev,
                                &batch.files,
                                lookup_env.excludes,
                                lookup_env.content_cache,
                                &rows,
                                bases[i].as_deref().unwrap_or(context),
                            );
                            if evidence.is_empty() {
                                std::borrow::Cow::Borrowed(context)
                            } else {
                                std::borrow::Cow::Owned(format!("{context}{evidence}"))
                            }
                        }
                        None => std::borrow::Cow::Borrowed(context),
                    };
                    let context: std::sync::Arc<str> = chall_context.as_ref().into();
                    for sub_rows in rows.chunks(MAX_CHALLENGER_FINDINGS_PER_CALL) {
                        let sub_vec = sub_rows.to_vec();
                        pending_challenges.push((i, sub_vec, context.clone()));
                    }
                }
                _ => {
                    found.extend(rows);
                }
            }
            let reviewed = |e: &FileCoverageEntry| e.status == FileCoverageStatus::Reviewed;
            if batch.chunk.is_some() {
                let count = remaining.get_mut(&batch.files[0]).expect("planned chunk");
                if files.files.len() != 1 || !reviewed(&files.files[0]) {
                    continue;
                }
                *count -= 1;
                if *count > 0 {
                    continue;
                }
            }
            // A status that was not understood stays in, so that a valid entry
            // beside it is ambiguous and not a review. trace:BUG-2929 | ai:claude
            let kept = |e: &FileCoverageEntry| e.status != FileCoverageStatus::Skipped;
            ledger.files.extend(files.files.into_iter().filter(kept));
        }

        if let Some(pass) = challenge {
            if !pending_challenges.is_empty() {
                // trace:BUG-2904 | ai:codex
                let run_one_challenge = |i: usize, chunk: &[RawReviewFinding], context: &str| {
                    #[cfg(test)]
                    INLINE_CHALLENGES.set(INLINE_CHALLENGES.get() + 1);
                    let fail =
                        |err| runner_failure(pass, &format!("challenge batch {}", i + 1), err);
                    let deadline = challenger_now() + pass.deadline;
                    let mut results = Vec::new();
                    let mut pending = vec![(chunk, false)];
                    let mut first = true;
                    // trace:BUG-2960 | ai:codex
                    let mut received_reply = false;
                    while let Some((rows, repair)) = pending.pop() {
                        let res =
                            challenger::challenge_prompt(rows, context).and_then(|mut prompt| {
                                if repair {
                                    prompt.push_str(CHALLENGER_REPAIR_REMINDER);
                                }
                                let (out, prog) = retry_transient_runner(Some(deadline), || {
                                    let remaining =
                                        deadline.saturating_duration_since(challenger_now());
                                    // trace:BUG-2904 | ai:claude
                                    // Only the first call keeps the full budget; its retry,
                                    // the repair and the splits share the chunk's cutoff.
                                    let (allowance, cutoff) = match std::mem::take(&mut first) {
                                        true => (pass.deadline, None),
                                        false => (remaining, Some(deadline)),
                                    };
                                    if allowance.is_zero() {
                                        return Err(DeadlineExceeded(pass.deadline).into());
                                    }
                                    #[cfg(test)]
                                    if CHALLENGER_CLOCK.get().is_some() {
                                        CHALLENGER_ALLOWANCES
                                            .with_borrow_mut(|v| v.push(allowance));
                                    }
                                    prompt_bytes.fetch_add(prompt.len(), Relaxed);
                                    RunnerCall {
                                        deadline: allowance,
                                        tuning: pass.tuning.clone(),
                                        ..*pass
                                    }
                                    .run_with_program_until(&prompt, cutoff)
                                })?;
                                received_reply = true;
                                response_bytes.fetch_add(out.len(), Relaxed);
                                // trace:BUG-2951 | ai:antigravity
                                let spoke_envelope = challenger_output_has_verdict_envelope(&out);
                                Ok((
                                    challenger::apply_verdicts(rows.to_vec(), &out),
                                    prog,
                                    spoke_envelope,
                                ))
                            });
                        let (res, spoke_envelope, runner_error) = match res {
                            // trace:BUG-2904 | ai:claude
                            // Every chunk, a split half too, gets one repair before it is
                            // split again; an unusable verdict still leaves it unchallenged.
                            Ok((Err(_), _, _)) if !repair => {
                                pending.push((rows, true));
                                continue;
                            }
                            Ok((Err(_), _, _)) if rows.len() > 2 => {
                                let (left, right) = rows.split_at(rows.len() / 2);
                                pending.extend([(right, false), (left, false)]);
                                continue;
                            }
                            Ok((verdicts, prog, spoke_envelope)) => (
                                verdicts
                                    .context("runner output rejected")
                                    .map(|v| (v, prog)),
                                spoke_envelope,
                                None,
                            ),
                            Err(err) => {
                                let terminal =
                                    err.is::<AuthRequired>() || err.is::<QuotaExceeded>();
                                let stop = (terminal || !received_reply).then_some(terminal);
                                (Err(err), false, stop)
                            }
                        };
                        let res = res.map_err(fail);
                        results.push((rows.to_vec(), res, spoke_envelope, runner_error));
                    }
                    results
                };

                let mut remaining = pending_challenges.as_slice();
                while let Some(&(batch_index, _, _)) = remaining.first() {
                    let limit = remaining.len().min(MAX_CONCURRENT_BATCHES);
                    let width = if challenger_verified { limit } else { 1 };
                    let (rest_chunk, rest) = remaining.split_at(width);
                    remaining = rest;
                    let chall_start = std::time::Instant::now();
                    let chall_results: Vec<_> = std::thread::scope(|s| {
                        // trace:BUG-2904 | ai:codex
                        // Reserve the available task slots for the runner and its pipe threads.
                        if !challenger_verified {
                            let (i, rows, context) = &rest_chunk[0];
                            return run_one_challenge(*i, rows, context);
                        }
                        let handles: Vec<_> = rest_chunk
                            .iter()
                            .map(|(i, rows, chall_prompt)| {
                                s.spawn(move || run_one_challenge(*i, rows, chall_prompt))
                            })
                            .collect();
                        handles
                            .into_iter()
                            .zip(rest_chunk)
                            .flat_map(|(h, (_, rows, _))| {
                                h.join().unwrap_or_else(|_| {
                                    vec![(
                                        rows.clone(),
                                        Err(anyhow::anyhow!("challenge batch thread panicked")),
                                        false,
                                        None,
                                    )]
                                })
                            })
                            .collect()
                    });
                    metrics.challenger_elapsed_ms += chall_start.elapsed().as_millis() as u64;
                    let mut runner_failed = false;
                    for (orig_rows, res, spoke_envelope, runner_error) in chall_results {
                        runner_failed |= runner_error.is_some();
                        challenger_blocked |= runner_error == Some(true);
                        if spoke_envelope {
                            challenger_verified = true;
                        }
                        match res {
                            Ok(((kept, dropped), prog)) => {
                                challenger_verified = true;
                                metrics
                                    .challenger_program
                                    .get_or_insert_with(|| prog.display().to_string());
                                refuted.extend(dropped);
                                found.extend(kept);
                            }
                            Err(err) => {
                                let cause = format!("{err:#}").chars().take(2000).collect();
                                unchallenged.record_failure(cause, orig_rows);
                            }
                        }
                    }
                    challenger_blocked |= runner_failed && !challenger_verified;
                    if challenger_blocked || !challenger_verified {
                        let skip = remaining
                            .partition_point(|(i, _, _)| challenger_blocked || *i == batch_index);
                        for (_, rows, _) in &remaining[..skip] {
                            unchallenged.skip(rows, challenger_blocked);
                        }
                        remaining = &remaining[skip..];
                    }
                }
            }
        }
    }
    unchallenged.dispatch_stopped = challenger_blocked;
    metrics.challenger_prompt_bytes = prompt_bytes.into_inner();
    metrics.challenger_response_bytes = response_bytes.into_inner();
    if resume.is_some() {
        // No Finder ran: the saved rows are not its reply. trace:BUG-2904 | ai:claude
        (metrics.finder_program, metrics.finder_response_bytes) = (None, 0);
    }
    Ok((found, ledger, refuted, unchallenged, metrics))
}

type FinderReply = Result<(String, PathBuf, usize)>;

/// Each batch's saved rows as a Finder reply. trace:BUG-2904 | ai:claude
fn saved_replies(
    saved: &finder_bundle::FinderBundle,
    chunk: &[(usize, &ReviewBatch, &str)],
) -> (Vec<FinderReply>, Vec<Option<FinderReply>>) {
    let reply = |batch: &ReviewBatch| {
        let i = batch.batch_index;
        let out = saved.outputs.iter().find(|o| o.batch_index == i);
        let out = out.with_context(|| format!("Finder bundle lacks batch {i}"))?;
        Ok((serde_json::to_string(&out.findings)?, PathBuf::new(), 0))
    };
    let replies = chunk.iter().map(|&(_, batch, _)| reply(batch)).collect();
    (replies, chunk.iter().map(|_| None).collect())
}

/// A bounded sibling-defect propagation prompt targeting modified sibling files in the
/// same directory or sharing a basename with a file that already had confirmed defects.
// trace:STORY-3120 | ai:antigravity
struct SiblingFollowUpTask {
    target_files: Vec<String>,
    context: String,
}

/// Build up to 4 bounded sibling-defect propagation tasks from confirmed Pass-1/Pass-2
/// findings. Targets modified non-test code files in the same directory or sharing a
/// basename (e.g. `Program.cs` across sibling projects) with a confirmed finding's file.
// trace:STORY-3120 | ai:antigravity
fn build_sibling_followup_tasks(
    inventory: &ClassifiedInventory,
    patches: &BTreeMap<String, String>,
    content_cache: &BTreeMap<String, String>,
    confirmed: &[RawReviewFinding],
) -> Vec<SiblingFollowUpTask> {
    const MAX_TASKS: usize = 4;
    const MAX_TARGET_FILES_PER_TASK: usize = 3;
    const MAX_CONTEXT_BYTES: usize = 24_576;
    const MAX_FILE_BODY_BYTES: usize = 6_144;

    let reviewable_code: Vec<&str> = inventory
        .reviewable_files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| {
            !is_test_like_path(p)
                && patches.contains_key(*p)
                && batch_needs_pass0_lookup(&[(*p).to_owned()])
        })
        .collect();
    if reviewable_code.len() < 2 {
        return Vec::new();
    }

    // Group confirmed medium/high/critical findings by parent directory and by basename.
    let mut by_dir: BTreeMap<String, Vec<&RawReviewFinding>> = BTreeMap::new();
    let mut by_name: BTreeMap<String, Vec<&RawReviewFinding>> = BTreeMap::new();
    for f in confirmed {
        if !matches!(
            f.severity.to_ascii_lowercase().as_str(),
            "critical" | "high" | "medium"
        ) || is_test_like_path(&f.path)
        {
            continue;
        }
        let dir = Path::new(&f.path)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("")
            .to_owned();
        if !dir.is_empty() {
            by_dir.entry(dir).or_default().push(f);
        }
        if let Some(name) = Path::new(&f.path).file_name().and_then(OsStr::to_str) {
            by_name.entry(name.to_owned()).or_default().push(f);
        }
    }

    // Map each candidate target sibling file to the confirmed findings from *other* files
    // in the same directory or sharing the same basename.
    let mut target_clues: BTreeMap<String, Vec<&RawReviewFinding>> = BTreeMap::new();
    for &path in &reviewable_code {
        let dir = Path::new(path)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("");
        let name = Path::new(path)
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("");
        let mut clues: Vec<&RawReviewFinding> = Vec::new();
        if let Some(list) = by_dir.get(dir) {
            clues.extend(list.iter().copied().filter(|f| f.path != path));
        }
        if let Some(list) = by_name.get(name) {
            for &f in list {
                if f.path != path && !clues.iter().any(|c| std::ptr::eq(*c, f)) {
                    clues.push(f);
                }
            }
        }
        if !clues.is_empty() {
            target_clues.insert(path.to_owned(), clues);
        }
    }
    if target_clues.is_empty() {
        return Vec::new();
    }

    // Group target sibling files by parent directory into bounded follow-up tasks.
    let mut grouped_targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in target_clues.keys() {
        let dir = Path::new(path)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("")
            .to_owned();
        grouped_targets.entry(dir).or_default().push(path.clone());
    }

    // Prioritize directory groups that carry confirmed `critical`/`high` sibling clues
    // first (instead of alphabetical directory order) so high-risk sibling defects are
    // never crowded out by `MAX_TASKS`.
    let sev_rank = |s: &str| -> u8 {
        match s.to_ascii_lowercase().as_str() {
            "critical" => 0,
            "high" => 1,
            _ => 2,
        }
    };
    let mut ranked_groups: Vec<(u8, std::cmp::Reverse<usize>, String, Vec<String>)> =
        grouped_targets
            .into_iter()
            .map(|(dir, files)| {
                let mut best = 2u8;
                let mut high_count = 0usize;
                for fpath in &files {
                    if let Some(clues) = target_clues.get(fpath) {
                        for c in clues {
                            let r = sev_rank(&c.severity);
                            if r < best {
                                best = r;
                            }
                            if r <= 1 {
                                high_count += 1;
                            }
                        }
                    }
                }
                (best, std::cmp::Reverse(high_count), dir, files)
            })
            .collect();
    ranked_groups.sort();

    let mut tasks = Vec::new();
    for (_, _, _, files) in ranked_groups {
        for slice in files.chunks(MAX_TARGET_FILES_PER_TASK) {
            if tasks.len() >= MAX_TASKS {
                return tasks;
            }
            let mut ctx = String::from(
                "## Sibling-Defect Propagation Follow-Up Pass\n\
                 The defects below were ALREADY confirmed in sibling files of this same change. \
                 Inspect ONLY the target sibling file(s) listed below to determine whether any of \
                 these exact defect patterns (or a closely parallel missing guard, broken retry, \
                 fail-open default, or state-handling bug) ALSO occur in the target file(s). \
                 Do NOT repeat findings already reported for the target file(s); return an empty \
                 `findings` array if the target file(s) are free of these defects.\n\n\
                 ### Already-Confirmed Sibling Defects (Reference Only)\n",
            );
            let mut seen_clue = BTreeSet::new();
            for tpath in slice {
                if let Some(clues) = target_clues.get(tpath) {
                    for f in clues.iter().take(6) {
                        let key = (&f.path, &f.message);
                        if seen_clue.insert(key) {
                            let summary: String = f.message.chars().take(240).collect();
                            ctx.push_str(&format!(
                                "- [{}] {}: {}\n",
                                f.severity,
                                code_span(&f.path),
                                summary
                            ));
                        }
                    }
                }
            }
            // List existing confirmed findings on the target files themselves so Finder doesn't duplicate them.
            let existing_on_targets: Vec<&RawReviewFinding> = confirmed
                .iter()
                .filter(|f| slice.iter().any(|t| t == &f.path))
                .collect();
            if !existing_on_targets.is_empty() {
                ctx.push_str("\n### Already Reported on Target File(s) (Do Not Repeat)\n");
                for f in existing_on_targets.iter().take(12) {
                    let summary: String = f.message.chars().take(180).collect();
                    ctx.push_str(&format!(
                        "- [{}] {}: {}\n",
                        f.severity,
                        code_span(&f.path),
                        summary
                    ));
                }
            }
            ctx.push_str("\n### Target Sibling File(s) to Check\n\n");
            let mut added_any = false;
            for tpath in slice {
                if ctx.len() >= MAX_CONTEXT_BYTES {
                    break;
                }
                let Some(patch) = patches.get(tpath) else {
                    continue;
                };
                let remaining = MAX_CONTEXT_BYTES.saturating_sub(ctx.len());
                if remaining < 512 {
                    break;
                }
                let patch_slice = if patch.len() <= remaining / 2 {
                    patch.as_str()
                } else {
                    let mut end = remaining / 2;
                    while end > 0 && !patch.is_char_boundary(end) {
                        end -= 1;
                    }
                    &patch[..end]
                };
                ctx.push_str(&format!(
                    "### File: {}\n{}\n",
                    code_span(tpath),
                    fenced(patch_slice)
                ));
                if let Some(body) = content_cache.get(tpath) {
                    let body_budget = MAX_FILE_BODY_BYTES.min(
                        MAX_CONTEXT_BYTES
                            .saturating_sub(ctx.len())
                            .saturating_sub(128),
                    );
                    if body_budget >= 256 && !body.is_empty() {
                        let snippet = if body.len() <= body_budget {
                            body.as_str()
                        } else {
                            let mut end = body_budget;
                            while end > 0 && !body.is_char_boundary(end) {
                                end -= 1;
                            }
                            &body[..end]
                        };
                        ctx.push_str(&format!(
                            "### Target File Context: {}\n{}\n",
                            code_span(tpath),
                            fenced(snippet)
                        ));
                    }
                }
                added_any = true;
            }
            if added_any {
                tasks.push(SiblingFollowUpTask {
                    target_files: slice.to_vec(),
                    context: ctx,
                });
            }
        }
    }
    tasks
}

/// Appended to a Challenger prompt whose answer could not be used; it names
/// the only verdict labels `apply_verdicts` accepts. trace:BUG-2904 | ai:claude
const CHALLENGER_REPAIR_REMINDER: &str = concat!(
    "\nReturn only strict JSON with one verdict per finding.\n",
    r#"Every "verdict" must be exactly "reproduced" or "refuted"; no other label is accepted."#,
    "\n"
);

/// Optional, fail-safe confined sibling-defect propagation pass: checks modified sibling
/// files for defect patterns already confirmed elsewhere in the PR, then verifies any new
/// candidates through Pass-2 Challenger before appending to `found`.
// trace:STORY-3120 | ai:antigravity
#[allow(clippy::too_many_arguments)]
fn run_sibling_followup_pass(
    call: &RunnerCall<'_>,
    challenge: Option<(&RunnerCall<'_>, Option<String>)>,
    lookup: Option<Pass0LookupEnv<'_>>,
    inventory: &ClassifiedInventory,
    patches: &BTreeMap<String, String>,
    content_cache: &BTreeMap<String, String>,
    found: &mut Vec<RawReviewFinding>,
    refuted: &mut Vec<RefutedFinding>,
    unchallenged: &mut Unchallenged,
    metrics: &mut RunnerExecutionMetrics,
) -> bool {
    const MAX_CONCURRENT_FOLLOWUPS: usize = 4;
    let tasks = build_sibling_followup_tasks(inventory, patches, content_cache, found);
    if tasks.is_empty() {
        return false;
    }

    let finder_start = std::time::Instant::now();
    let raw_outputs: Vec<Option<(usize, String, usize)>> = std::thread::scope(|s| {
        let handles: Vec<_> = tasks
            .iter()
            .enumerate()
            .take(MAX_CONCURRENT_FOLLOWUPS)
            .map(|(idx, task)| {
                s.spawn(move || {
                    let full_prompt = format!("{PROMPT_HEAD}{}", task.context);
                    let prompt_bytes = full_prompt.len();
                    let (out, _) = run_with_transient_retry(call, &full_prompt).ok()?;
                    Some((idx, out, prompt_bytes))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    metrics.finder_elapsed_ms += finder_start.elapsed().as_millis() as u64;

    let mut pending_challenges: Vec<(usize, Vec<RawReviewFinding>, String)> = Vec::new();
    for item in raw_outputs.into_iter().flatten() {
        let (idx, out, prompt_bytes) = item;
        metrics.finder_prompt_bytes += prompt_bytes;
        metrics.finder_response_bytes += out.len();
        let Ok((rows, _)) = aida_core::review_engine::parse_runner_findings_json(&out) else {
            continue;
        };
        let task = &tasks[idx];
        let mut novel: Vec<RawReviewFinding> = Vec::new();
        for row in rows {
            if !task.target_files.contains(&row.path) {
                continue;
            }
            if ensure_in_inventory(inventory, std::slice::from_ref(&row)).is_err() {
                continue;
            }
            let already_present = found.iter().any(|prev| {
                prev.path == row.path
                    && prev.message.to_ascii_lowercase() == row.message.to_ascii_lowercase()
            });
            if !already_present {
                novel.push(row);
            }
        }
        if novel.is_empty() {
            continue;
        }
        match challenge {
            // trace:BUG-2960 | ai:codex
            Some((pass, None)) => {
                let chall_context = match lookup {
                    Some(lookup_env) => {
                        let evidence = collect_challenger_evidence_for_findings(
                            lookup_env.root,
                            lookup_env.target_rev,
                            &task.target_files,
                            lookup_env.excludes,
                            lookup_env.content_cache,
                            &novel,
                            &task.context,
                        );
                        if evidence.is_empty() {
                            std::borrow::Cow::Borrowed(task.context.as_str())
                        } else {
                            std::borrow::Cow::Owned(format!("{}{evidence}", task.context))
                        }
                    }
                    None => std::borrow::Cow::Borrowed(task.context.as_str()),
                };
                const MAX_CHALLENGER_FINDINGS_PER_CALL: usize = 8;
                let _ = pass;
                for sub_rows in novel.chunks(MAX_CHALLENGER_FINDINGS_PER_CALL) {
                    let sub_vec = sub_rows.to_vec();
                    match challenger::challenge_prompt(&sub_vec, &chall_context) {
                        Ok(chall_prompt) => pending_challenges.push((idx, sub_vec, chall_prompt)),
                        Err(err) => {
                            unchallenged
                                .record_failure(format!("follow-up task {idx}: {err:#}"), sub_vec);
                        }
                    }
                }
            }
            Some(_) => {
                unchallenged.skip(&novel, true);
            }
            None => {
                found.extend(novel);
            }
        }
    }

    if let (Some((pass, None)), false) = (challenge, pending_challenges.is_empty()) {
        for (_, _, chall_prompt) in &pending_challenges {
            metrics.challenger_prompt_bytes += chall_prompt.len();
        }
        let chall_start = std::time::Instant::now();
        let results: Vec<(
            Vec<RawReviewFinding>,
            Result<((Vec<RawReviewFinding>, Vec<RefutedFinding>), PathBuf, usize)>,
        )> = std::thread::scope(|s| {
            let handles: Vec<_> = pending_challenges
                .into_iter()
                .map(|(idx, rows, chall_prompt)| {
                    s.spawn(move || {
                        let res = run_with_transient_retry(pass, &chall_prompt).and_then(
                            |(out, prog)| {
                                let resp_bytes = out.len();
                                let applied = challenger::apply_verdicts(rows.clone(), &out)
                                    .context("runner output rejected")?;
                                Ok((applied, prog, resp_bytes))
                            },
                        );
                        let batch = idx + 1;
                        (
                            rows,
                            res.with_context(|| format!("follow-up batch {batch}")),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            Vec::new(),
                            Err(anyhow::anyhow!("follow-up challenge thread panicked")),
                        )
                    })
                })
                .collect()
        });
        metrics.challenger_elapsed_ms += chall_start.elapsed().as_millis() as u64;
        for (orig_rows, res) in results {
            match res {
                Ok(((kept, dropped), prog, resp_bytes)) => {
                    metrics
                        .challenger_program
                        .get_or_insert_with(|| prog.display().to_string());
                    metrics.challenger_response_bytes += resp_bytes;
                    refuted.extend(dropped);
                    found.extend(kept);
                }
                Err(err) => {
                    // Fail closed: never drop candidate sibling findings on a challenger error.
                    unchallenged
                        .record_failure(format!("{err:#}").chars().take(2000).collect(), orig_rows);
                }
            }
        }
    }
    true
}

/// Findings, the coverage ledger, refuted findings, unchallenged ones, and runner metrics.
type BatchesOutcome = (
    Vec<RawReviewFinding>,
    CoverageLedger,
    Vec<RefutedFinding>,
    Unchallenged,
    RunnerExecutionMetrics,
);

/// Finder rows the challenger never judged, and why it could not.
#[derive(Debug, Default)]
struct Unchallenged {
    rows: Vec<RawReviewFinding>,
    cause: Option<String>,
    // trace:BUG-2960 | ai:codex
    additional_failures: BTreeSet<String>,
    skipped_after_stop: Vec<RawReviewFinding>,
    skipped_unverified: Vec<RawReviewFinding>,
    dispatch_stopped: bool,
}

// trace:BUG-2960 | ai:codex
impl Unchallenged {
    fn record_failure(&mut self, cause: String, rows: Vec<RawReviewFinding>) {
        let first = self.cause.get_or_insert_with(|| cause.clone());
        if first != &cause {
            self.additional_failures.insert(cause);
        }
        self.rows.extend(rows);
    }

    fn skip(&mut self, rows: &[RawReviewFinding], stopped: bool) {
        let skipped = if stopped {
            &mut self.skipped_after_stop
        } else {
            &mut self.skipped_unverified
        };
        skipped.extend_from_slice(rows);
        self.rows.extend_from_slice(rows);
    }
}

/// `aida review prepare` exits 4 when the challenger was unavailable: the
/// report is the finder's alone. No other review-prepare path uses 4, so it
/// never reads as `--fail-on` (1) or an `--auto-complete` hard failure (3).
// trace:STORY-3120 | ai:claude
pub(crate) const PARTIAL_REVIEW_EXIT_CODE: i32 = 4;

/// Carries [`PARTIAL_REVIEW_EXIT_CODE`] past the top-level error printer.
#[derive(Debug)]
pub(crate) struct PartialReviewExit(String);
impl std::fmt::Display for PartialReviewExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "partial: challenger unavailable ({})", self.0)
    }
}
impl std::error::Error for PartialReviewExit {}

/// `aida review prepare` exits 5 when no file is in scope: nothing was
/// reviewed, so the run is neither a pass (0) nor a failure (1).
// trace:TASK-3953 | ai:claude
pub(crate) const NOTHING_TO_REVIEW_EXIT_CODE: i32 = 5;

/// Carries [`NOTHING_TO_REVIEW_EXIT_CODE`] past the top-level error printer.
#[derive(Debug)]
pub(crate) struct NothingToReviewExit(String);
impl std::fmt::Display for NothingToReviewExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NothingToReviewExit {}

/// `aida review prepare` exits 6 when a changed file could not be reviewed
/// (too large for a batch, binary, or not a regular file): the review is
/// incomplete, so it is neither a pass (0) nor an error (1).
// trace:BUG-2793 | ai:claude
pub(crate) const UNREVIEWED_FILES_EXIT_CODE: i32 = 6;

/// Carries [`UNREVIEWED_FILES_EXIT_CODE`] past the top-level error printer.
#[derive(Debug)]
pub(crate) struct UnreviewedFilesExit(String);
impl std::fmt::Display for UnreviewedFilesExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UnreviewedFilesExit {}

/// One line per changed file that was not reviewed, with its reason.
// trace:BUG-2793 | ai:claude
pub(crate) fn unreviewed_message(files: &[ExcludedFile]) -> String {
    let n = files.len();
    let mut why = format!(
        "Not a pass: {n} changed file{} {} NOT REVIEWED:",
        if n == 1 { "" } else { "s" },
        if n == 1 { "was" } else { "were" }
    );
    for f in files {
        // A control character in a path cannot forge a line of its own.
        let path = match f.path.chars().any(char::is_control) {
            true => format!("{:?}", f.path),
            false => f.path.clone(),
        };
        why.push_str(&format!("\n  {path}: {}", unreviewed_reason(&f.reason)));
    }
    why
}

/// One `REVIEWED symlink` line per inspected link, naming both targets.
// trace:BUG-2832 | ai:codex
pub(crate) fn inspected_link_lines(files: &[ExcludedFile]) -> Vec<(&str, String)> {
    let links = files.iter().filter(|f| f.is_inspected_link());
    links
        .map(|f| {
            let targets = &f.reason["non_regular:symlink: ".len()..];
            // A control character in a path cannot forge a line of its own.
            let path = match f.path.chars().any(char::is_control) {
                true => format!("{:?}", f.path),
                false => f.path.clone(),
            };
            (
                f.path.as_str(),
                format!("REVIEWED symlink: {path}: {targets}"),
            )
        })
        .collect()
}

// trace:TASK-3668 | ai:codex
fn inspected_link_sarif_notes(
    files: &[ExcludedFile],
) -> impl Iterator<Item = serde_json::Value> + '_ {
    inspected_link_lines(files)
        .into_iter()
        .map(|(path, text)| sarif_file_notification("note", path, &text))
}

fn sarif_file_notification(level: &str, path: &str, text: &str) -> serde_json::Value {
    use aida_core::review_engine::{sarif_artifact_uri, sarif_message_text};

    serde_json::json!({
        "level": level,
        "message": { "text": sarif_message_text(text) },
        "locations": [{
            "physicalLocation": { "artifactLocation": {
                "uri": sarif_artifact_uri(decode_path(path)),
                "uriBaseId": "%SRCROOT%",
            } },
        }],
    })
}

/// The plain-English reason a file could not be reviewed.
// trace:BUG-2793 | ai:claude
fn unreviewed_reason(reason: &str) -> String {
    if let Some(size) = reason.strip_prefix("oversize: ") {
        format!("too large to review in one batch ({size})")
    } else if reason == "binary_file" {
        "binary file".to_owned()
    } else if let Some(detail) = reason.strip_prefix("non_regular:gitlink: ") {
        detail.to_owned()
    } else if let Some(kind) = reason.strip_prefix("non_regular:") {
        format!("not a regular file ({kind})")
    } else {
        reason.to_owned()
    }
}

/// Plain-English reason nothing is in scope, naming the resolved range, and
/// a hint when committed-range modes miss uncommitted work.
// trace:TASK-3953 | ai:claude
fn nothing_to_review_message(
    root: &Path,
    mode: &str,
    (base, head, merge_base): (Option<&str>, Option<&str>, Option<&str>),
    inventory: &ClassifiedInventory,
    paths: &[String],
) -> String {
    let short = |sha: Option<&str>| sha.unwrap_or("?").chars().take(12).collect::<String>();
    // Refs and paths are code spans, so a hostile name renders inert.
    let code = |text: &str| match text.contains('`') || text.chars().any(char::is_control) {
        true => code_span(text),
        false => format!("`{text}`"),
    };
    let excluded = inventory.excluded_files.len();
    let files = if excluded == 0 {
        "files"
    } else {
        "reviewable files"
    };
    let mut why = match mode {
        "range" => format!(
            "Nothing to review: no {files} changed between {} (merge base {}) and {}",
            code(base.unwrap_or("?")),
            short(merge_base),
            short(head)
        ),
        "commit" => format!(
            "Nothing to review: commit {} changes no {files}",
            short(head)
        ),
        "scan" => format!("Nothing to review: no tracked {files} to scan"),
        _ => format!("Nothing to review: the working tree has no {files} changed against HEAD"),
    };
    if !paths.is_empty() {
        let scope: Vec<_> = paths.iter().map(|p| code(p)).collect();
        why.push_str(&format!(" under {}", scope.join(", ")));
    }
    why.push('.');
    match excluded {
        0 => {}
        1 => why.push_str(" 1 changed file is excluded from review."),
        n => why.push_str(&format!(" {n} changed files are excluded from review.")),
    }
    let committed = matches!(mode, "range" | "commit");
    let status = ["status", "--porcelain", "--untracked-files=no"];
    if committed && git_text(root, &status).is_ok_and(|s| !s.trim().is_empty()) {
        why.push_str(
            " You have uncommitted changes, which a commit range does not include: \
             commit them, then run this again.",
        );
    }
    why
}

/// Build a concise stderr warning when `--from <base>` (reviewing `<base>..HEAD`)
/// runs while tracked files in the working tree have uncommitted edits.
// trace:STORY-3120 | ai:antigravity
fn uncommitted_tracked_files_warning(root: &Path, from_ref: &str) -> Option<String> {
    let raw = git_text(root, &["status", "--porcelain", "--untracked-files=no"]).ok()?;
    let paths: Vec<String> = raw
        .lines()
        .filter_map(|line| {
            let trimmed = line.get(3..)?.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .collect();
    if paths.is_empty() {
        return None;
    }
    let preview = if paths.len() <= 3 {
        paths.join(", ")
    } else {
        format!("{}, +{} more", paths[..3].join(", "), paths.len() - 3)
    };
    Some(format!(
        "warning: {} uncommitted tracked file(s) ({preview}) are NOT included in `--from {from_ref}` \
         (reviews committed {from_ref}..HEAD only); commit them first to include them.",
        paths.len()
    ))
}

// trace:TASK-3862 | ai:codex
fn git_rev_parse(root: &Path, rev: &str) -> Result<String> {
    let value = git_text(root, &["rev-parse", "--verify", "--end-of-options", rev])?;
    Ok(value.trim_end().to_owned())
}

fn git_merge_base(root: &Path, base: &str, head: &str) -> Result<String> {
    let value = git_text(root, &["merge-base", "--end-of-options", base, head])?;
    Ok(value.trim_end().to_owned())
}

// trace:STORY-3076 | ai:antigravity
fn collect_git_diff_entries(
    project_root: &Path,
    mode: &str,
    merge_base: Option<&str>,
    head_ref: Option<&str>,
    excludes: &[(&str, CompiledGlob)],
) -> Result<Vec<RawDiffEntry>> {
    let range = match (mode, merge_base, head_ref) {
        ("commit" | "range", Some(base), Some(head)) => format!("{base}..{head}"),
        _ => "HEAD".into(),
    };
    // Paths stay raw bytes until `encode_path`; git output is never decoded as
    // UTF-8. trace:TASK-3869 | ai:claude
    let diff = |flag: &str, renames: &str| {
        let args = ["diff", "--no-ext-diff", renames, "-z", flag, &range, "--"];
        git_bytes(project_root, &args.map(OsStr::new))
    };
    let field = |bytes: Option<&[u8]>, what: &str| -> Result<String> {
        let bytes = bytes.with_context(|| format!("missing {what}"))?;
        Ok(std::str::from_utf8(bytes)?.to_owned())
    };
    let mut stats = BTreeMap::new();
    for row in diff("--numstat", "--no-renames")?.split(|&b| b == 0) {
        if row.is_empty() {
            continue;
        }
        let mut fields = row.splitn(3, |&b| b == b'\t');
        let added = field(fields.next(), "additions")?;
        let removed = field(fields.next(), "deletions")?;
        let path = encode_path(fields.next().context("missing numstat path")?);
        let binary = added == "-" && removed == "-";
        let counts = if binary {
            (0, 0, true)
        } else {
            (added.parse::<usize>()?, removed.parse::<usize>()?, false)
        };
        stats.insert(path, counts);
    }
    // `--raw` carries each side's mode, so a symlink or gitlink is named and
    // never read. trace:TASK-3869 | ai:claude
    let raw = diff("--raw", "--find-renames")?;
    let mut fields = raw.split(|&b| b == 0).filter(|f| !f.is_empty());
    let mut entries = Vec::new();
    while let Some(header) = fields.next() {
        let header = field(Some(header), "diff --raw row")?;
        let meta: Vec<&str> = header.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, _, _, code] = meta[..] else {
            anyhow::bail!("unexpected git diff --raw row {header:?}");
        };
        let first = encode_path(fields.next().context("missing status path")?);
        let (kind, path, old_path) = match code.as_bytes().first() {
            Some(b'R') => (
                FileChangeKind::Renamed,
                encode_path(fields.next().context("missing rename target")?),
                Some(first),
            ),
            Some(b'A') => (FileChangeKind::Added, first, None),
            Some(b'D') => (FileChangeKind::Deleted, first, None),
            _ => (FileChangeKind::Modified, first, None),
        };
        use aida_core::review_engine::NonRegularKind::{self, Other};
        let non_regular = [old_mode, new_mode]
            .into_iter()
            .find_map(NonRegularKind::from_git_mode)
            .map(|kind| if code == "T" { Other } else { kind });
        let &(additions, deletions, is_binary) = stats.get(&path).context("missing diff stats")?;
        entries.push(RawDiffEntry {
            path,
            old_path,
            kind,
            additions,
            deletions,
            is_binary,
            patch_bytes: additions.saturating_add(deletions).saturating_mul(48),
            non_regular,
        });
    }
    if mode == "workspace" {
        let args = ["ls-files", "-z", "--others", "--exclude-standard"];
        let paths = git_bytes(project_root, &args.map(OsStr::new))?;
        entries.extend(worktree_entries(
            project_root,
            &paths,
            FileChangeKind::Untracked,
            excludes,
        )?);
    }
    Ok(entries)
}

// trace:TASK-3668 | ai:codex
fn link_endpoint(root: &Path, rev: &str, path: &str, symlink: bool) -> Result<String> {
    let mut object = std::ffi::OsString::from(format!("{rev}:"));
    object.push(path_arg(path));
    let git = |cmd: &str, arg: &str| git_bytes(root, &[cmd.as_ref(), arg.as_ref(), &object]);
    if !symlink {
        let oid = String::from_utf8(git("rev-parse", "--verify")?)?;
        return Ok(oid.trim().into());
    }
    // Bound the read even when the tree contains a synthetic link blob.
    let size: usize = String::from_utf8(git("cat-file", "-s")?)?.trim().parse()?;
    anyhow::ensure!(size <= 4096, "oversize symlink target: {path}");
    let target = git("cat-file", "blob")?;
    Ok(aida_core::git_ops::porcelain_quote(target))
}

/// Variables `git_text` keeps; GIT_DIR, GIT_CONFIG*, GIT_INDEX_FILE and the
/// rest of the caller's environment never reach git.
// trace:STORY-3120 | ai:claude
fn git_env_kept(key: &std::ffi::OsStr) -> bool {
    let key = key.to_string_lossy();
    ["PATH", "HOME", "LANG", "XDG_CONFIG_HOME"].contains(&&*key) || key.starts_with("LC_")
}

/// Host git (seat-clone refusal, fsmonitor off, store pins) with only the
/// `git_env_kept` part of the caller's environment.
// trace:STORY-3120 | ai:claude
fn git_text(root: &Path, args: &[&str]) -> Result<String> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    Ok(String::from_utf8(git_bytes(root, &args)?)?)
}

/// `git_text` with raw-byte arguments and output, for repository paths that
/// need not be UTF-8. trace:TASK-3869 | ai:claude
fn git_bytes(root: &Path, args: &[&OsStr]) -> Result<Vec<u8>> {
    let sub = args[0].to_string_lossy();
    let out = git_command(root, args)
        .output()
        .with_context(|| format!("run git {sub}"))?;
    anyhow::ensure!(
        out.status.success(),
        "git {sub} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

/// The git argument a path's `encode_path` text form names.
// trace:TASK-3869 | ai:claude
fn path_arg(text: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(decode_path(text))
}

/// The AI agents that wrote the change, from its commit messages. A failed
/// git read refuses the run: an empty set would let the automatic challenger
/// pick the agent that wrote the change.
// trace:TASK-3646 | ai:claude
fn change_authors(root: &Path, log: &[&str]) -> Result<std::collections::BTreeSet<&'static str>> {
    let messages =
        git_text(root, log).context("read the change's commit messages to pick a challenger")?;
    Ok(challenger::detect_ai_authors(&messages))
}

/// The confined git command behind [`git_text`], for callers that read the
/// exit status themselves.
// trace:STORY-3120 trace:TASK-3969 | ai:claude
pub(crate) fn git_command(root: &Path, args: &[&OsStr]) -> Command {
    let mut cmd = aida_core::git_ops::host_git_command(root);
    cmd.args(["-c", "core.quotePath=true"]);
    // The builder's own pins survive the clear; inherited variables do not.
    let pins: Vec<_> = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
        .collect();
    cmd.env_clear()
        .envs(
            Environment::capture()
                .to_pairs()
                .into_iter()
                .filter(|(k, _)| git_env_kept(k)),
        )
        .envs(pins)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .current_dir(root);
    // Repo-controlled paths (`.e*`, `a[b]`, a rename's old path) are never
    // globs or magic. trace:STORY-3120 | ai:claude
    // `check-ignore` takes plain pathnames and refuses any pathspec magic,
    // `literal` included. trace:TASK-3969 | ai:claude
    if args.first() != Some(&OsStr::new("check-ignore")) {
        cmd.arg("--literal-pathspecs");
    }
    // No textconv driver from the reviewed tree's attributes ever runs.
    match args.split_first() {
        Some((sub, rest)) if ["diff", "show", "log"].map(OsStr::new).contains(sub) => {
            cmd.arg(sub).arg("--no-textconv").args(rest)
        }
        _ => cmd.args(args),
    };
    cmd
}

fn path_matches_any_scope(candidate: &str, scopes: &[String]) -> bool {
    // Scope the raw bytes: an escape's `\` is never a separator.
    // trace:TASK-3869 | ai:claude
    let norm = |b: &[u8]| -> Vec<u8> {
        let b: Vec<u8> = b
            .iter()
            .map(|&c| if c == b'\\' { b'/' } else { c })
            .collect();
        let start = b.iter().position(|&c| c != b'/').unwrap_or(b.len());
        let end = b.iter().rposition(|&c| c != b'/').map_or(start, |e| e + 1);
        b[start..end].to_vec()
    };
    let norm_cand = norm(&decode_path(candidate));
    for s in scopes {
        let norm_s = norm(s.as_bytes());
        let under = norm_cand.strip_prefix(&norm_s[..]);
        if norm_s.is_empty() || under.is_some_and(|rest| rest.is_empty() || rest[0] == b'/') {
            return true;
        }
    }
    false
}

// trace:STORY-3076 | ai:antigravity
fn collect_git_scan_entries(
    project_root: &Path,
    paths: &[String],
    excludes: &[(&str, CompiledGlob)],
) -> Result<Vec<RawDiffEntry>> {
    for p in paths {
        crate::git_arg_guard::reject_option_like("--path", p)?;
        if Path::new(p).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        }) {
            anyhow::bail!("invalid --path `{p}`: must be a relative path inside the repository");
        }
    }

    let list = |flags: &[&str]| {
        let args: Vec<_> = ["ls-files", "-z"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain(["--"])
            .chain(paths.iter().map(String::as_str))
            .map(OsStr::new)
            .collect();
        git_bytes(project_root, &args)
    };
    let tracked = list(&["-t", "--stage"])?;
    let mut names = list(&["--others", "--exclude-standard"])?;
    let mut modes = BTreeMap::new();
    for row in tracked.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab = row
            .iter()
            .position(|&b| b == b'\t')
            .context("invalid index entry")?;
        let (tag, header) = std::str::from_utf8(&row[..tab])?
            .split_once(' ')
            .context("missing index tag")?;
        let path = &row[tab + 1..];
        names.extend_from_slice(path);
        names.push(0);
        let mode = header.split(' ').next().unwrap_or("");
        let kind = aida_core::review_engine::NonRegularKind::from_git_mode(mode);
        if tag == "S" && kind.is_none() {
            continue; // A missing skip-worktree regular file is expected.
        }
        modes
            .entry(path)
            .and_modify(|old: &mut Option<_>| *old = old.or(kind))
            .or_insert(kind);
    }
    worktree_entries_with_index(
        project_root,
        &names,
        FileChangeKind::Scanned,
        excludes,
        &modes,
    )
}

fn worktree_entries(
    root: &Path,
    paths: &[u8],
    kind: FileChangeKind,
    excludes: &[(&str, CompiledGlob)],
) -> Result<Vec<RawDiffEntry>> {
    worktree_entries_with_index(root, paths, kind, excludes, &BTreeMap::new())
}

fn worktree_entries_with_index(
    root: &Path,
    paths: &[u8],
    kind: FileChangeKind,
    excludes: &[(&str, CompiledGlob)],
    modes: &BTreeMap<&[u8], Option<aida_core::review_engine::NonRegularKind>>,
) -> Result<Vec<RawDiffEntry>> {
    let mut entries = Vec::new();
    let paths = paths.split(|&b| b == 0).filter(|p| !p.is_empty());
    for path in paths.collect::<BTreeSet<_>>() {
        let mut entry = RawDiffEntry {
            path: encode_path(path),
            old_path: None,
            kind,
            additions: 0,
            deletions: 0,
            is_binary: false,
            patch_bytes: 0,
            non_regular: None,
        };
        if let Some(Some(index_kind)) = modes.get(path) {
            entry.non_regular = Some(*index_kind);
            entries.push(entry);
            continue;
        }
        // Classify by path first: an excluded (secret, substrate, generated or
        // user-excluded) path is never opened. Only an lstat decides whether
        // it still exists, and an lstat error (an unreadable parent) keeps it
        // listed as excluded instead of failing the scan. trace:TASK-3869 | ai:claude
        if classify_compiled(&entry, excludes).is_some() {
            if !matches!(locate_confined(root, path), Ok(Located::Missing)) {
                entries.push(entry);
            }
            continue;
        }
        let Ok(opened) = open_confined(root, path) else {
            entries.push(entry);
            continue;
        };
        match opened {
            Confined::Missing if modes.contains_key(path) => {
                entry.non_regular = Some(aida_core::review_engine::NonRegularKind::Other)
            }
            Confined::Missing => continue,
            Confined::NonRegular(kind) => entry.non_regular = Some(kind),
            Confined::File(file) => {
                let Ok(bytes) = file.read_all() else {
                    entries.push(entry);
                    continue;
                };
                entry.is_binary = bytes.iter().take(8000).any(|&b| b == 0);
                if !entry.is_binary {
                    entry.additions = bytes.split_inclusive(|&b| b == b'\n').count();
                }
                entry.patch_bytes = bytes.len();
            }
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// The one reader for reviewed-repository content (diff batches, CodeGraph
/// symbol bodies, dependency manifests, SARIF-cited files). `path` is an
/// `encode_path` text form; it is decoded once, and the credential and
/// exclusion screen runs on the exact bytes that are then opened, so no caller can
/// pass the screen with one name and read another. A refused path reads as
/// `None`. trace:TASK-3869 | ai:claude
pub(crate) fn read_review_source(
    root: &Path,
    rev: Option<&str>,
    path: &str,
    excludes: &[(&str, CompiledGlob)],
) -> Result<Option<String>> {
    read_file_at_revision(root, rev, &decode_path(path), excludes)
}

fn raw_review_path_excluded(path: &[u8], excludes: &[(&str, CompiledGlob)]) -> bool {
    path.split(|&b| b == b'/')
        .any(|part| part.is_empty() || part == b"." || part == b"..")
        || path.contains(&0)
        || aida_core::review_engine::classify_raw_path_exclusion(path, excludes).is_some()
}

/// SARIF artifact locations contain percent-encoded raw path bytes.
// trace:TASK-3869 | ai:codex
fn read_cited_file(root: &Path, uri: &str, excludes: &[(&str, CompiledGlob)]) -> Option<String> {
    let mut path = Vec::with_capacity(uri.len());
    let mut bytes = uri.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            path.push((high * 16 + low) as u8);
        } else {
            path.push(byte);
        }
    }
    read_file_at_revision(root, None, &path, excludes)
        .ok()
        .flatten()
}

/// `path` is raw bytes, opened as given: no escape is decoded here. Reviewed
/// content goes through `read_review_source`. trace:TASK-3869 | ai:claude
/// Subprocess byte/time bounds for host-side Pass-0 and deterministic lookup
/// helpers so large repositories or blobs cannot exhaust memory or stall review.
// trace:STORY-3120 | ai:antigravity
const LOOKUP_GREP_BYTES_CAP: usize = 128 * 1024;
const LOOKUP_BLOB_BYTES_CAP: usize = 64 * 1024;
const LOOKUP_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Run `git_command(root, args)` through AIDA's shared bounded-process runner
/// with a hard stdout byte cap and wall-clock deadline (killing the whole
/// process group if either limit is exceeded). Returns `(stdout_bytes, truncated)`.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn git_bytes_bounded(
    root: &Path,
    args: &[&OsStr],
    max_bytes: usize,
    timeout: std::time::Duration,
) -> Result<(Vec<u8>, bool)> {
    use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
    let mut cmd = git_command(root, args);
    cmd.stdin(std::process::Stdio::null());
    match command_output_with_timeout_capped(cmd, timeout, max_bytes as u64) {
        BoundedCommandOutput::Completed(out) => {
            if out.stdout.len() > max_bytes {
                let slice = &out.stdout[..max_bytes];
                let clipped = match slice.iter().rposition(|&b| b == b'\n') {
                    Some(pos) => slice[..=pos].to_vec(),
                    None => slice.to_vec(),
                };
                return Ok((clipped, true));
            }
            if !out.status.success() {
                anyhow::bail!("git exited with {}", out.status);
            }
            Ok((out.stdout, false))
        }
        BoundedCommandOutput::TimedOut => {
            anyhow::bail!("git lookup timed out after {}s", timeout.as_secs())
        }
        BoundedCommandOutput::SpawnFailed => anyhow::bail!("failed to spawn git lookup"),
    }
}

/// Read at most `max_bytes` from a git-tracked blob at `rev` (or the workspace),
/// applying the byte and time cap at the subprocess boundary before decoding.
// trace:STORY-3120 | ai:antigravity
fn read_file_at_revision_bounded(
    root: &Path,
    rev: Option<&str>,
    path: &[u8],
    excludes: &[(&str, CompiledGlob)],
    max_bytes: usize,
) -> Result<Option<String>> {
    Ok(
        read_file_at_revision_bounded_status(root, rev, path, excludes, max_bytes)?
            .map(|(text, _)| text),
    )
}

/// Like `read_file_at_revision_bounded`, also returning `true` when the blob read
/// hit `max_bytes` so callers know whether the final line in the prefix may be partial.
// trace:BUG-2856 | ai:antigravity
fn read_file_at_revision_bounded_status(
    root: &Path,
    rev: Option<&str>,
    path: &[u8],
    excludes: &[(&str, CompiledGlob)],
    max_bytes: usize,
) -> Result<Option<(String, bool)>> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(rev) = rev {
        if raw_review_path_excluded(path, excludes) {
            return Ok(None);
        }
        let (row, _) = git_bytes_bounded(
            root,
            &[
                "ls-tree".as_ref(),
                "-z".as_ref(),
                "--full-tree".as_ref(),
                "--end-of-options".as_ref(),
                rev.as_ref(),
                "--".as_ref(),
                OsStr::from_bytes(path),
            ],
            8 * 1024,
            LOOKUP_GIT_TIMEOUT,
        )?;
        let Some(tab) = row.iter().position(|&b| b == b'\t') else {
            return Ok(None);
        };
        if row[tab + 1..].strip_suffix(&[0]) != Some(path) {
            return Ok(None);
        }
        let mut meta = std::str::from_utf8(&row[..tab])?.split(' ');
        if !matches!(meta.next(), Some("100644" | "100755")) || meta.next() != Some("blob") {
            return Ok(None);
        }
        let oid = meta.next().context("missing ls-tree blob id")?;
        let (bytes, truncated) = git_bytes_bounded(
            root,
            &["cat-file".as_ref(), "blob".as_ref(), oid.as_ref()],
            max_bytes,
            LOOKUP_GIT_TIMEOUT,
        )?;
        let text = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(err) => {
                let valid = err.utf8_error().valid_up_to();
                let raw = err.into_bytes();
                String::from_utf8(raw[..valid].to_vec())?
            }
        };
        return Ok(Some((text, truncated)));
    }
    Ok(read_file_at_revision(root, None, path, excludes)?.map(|s| (s, false)))
}

fn read_file_at_revision(
    root: &Path,
    rev: Option<&str>,
    path: &[u8],
    excludes: &[(&str, CompiledGlob)],
) -> Result<Option<String>> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(rev) = rev {
        if raw_review_path_excluded(path, excludes) {
            return Ok(None);
        }
        let row = git_bytes(
            root,
            &[
                "ls-tree".as_ref(),
                "-z".as_ref(),
                "--full-tree".as_ref(),
                "--end-of-options".as_ref(),
                rev.as_ref(),
                "--".as_ref(),
                OsStr::from_bytes(path),
            ],
        )?;
        let Some(tab) = row.iter().position(|&b| b == b'\t') else {
            return Ok(None);
        };
        if row[tab + 1..].strip_suffix(&[0]) != Some(path) {
            return Ok(None);
        }
        let mut meta = std::str::from_utf8(&row[..tab])?.split(' ');
        if !matches!(meta.next(), Some("100644" | "100755")) || meta.next() != Some("blob") {
            return Ok(None);
        }
        let oid = meta.next().context("missing ls-tree blob id")?;
        return Ok(Some(String::from_utf8(git_bytes(
            root,
            &["cat-file".as_ref(), "blob".as_ref(), oid.as_ref()],
        )?)?));
    }
    Ok(read_workspace_file(root, path, excludes)?.and_then(|bytes| String::from_utf8(bytes).ok()))
}

/// `path` is raw bytes, opened confined as given. trace:TASK-3869 | ai:claude
fn read_workspace_file(
    root: &Path,
    path: &[u8],
    excludes: &[(&str, CompiledGlob)],
) -> Result<Option<Vec<u8>>> {
    if raw_review_path_excluded(path, excludes) {
        return Ok(None);
    }
    let Confined::File(file) = open_confined(root, path)? else {
        return Ok(None);
    };
    Ok(Some(file.read_all()?))
}

/// A worktree path as `open_confined` found it.
enum Confined {
    Missing,
    NonRegular(aida_core::review_engine::NonRegularKind),
    File(ConfinedFile),
}

/// A regular file opened beneath a [`PinnedDir`], which it keeps alive until
/// the contents are consumed so the read boundary can recheck confinement.
// trace:BUG-2802 | ai:claude
struct ConfinedFile {
    dir: PinnedDir,
    file: std::fs::File,
}

impl ConfinedFile {
    /// Read the whole file. Confinement is checked before the read and again
    /// after `read_to_end`, before any byte is returned: bytes read while the
    /// parent sits outside the repository are discarded and refused.
    fn read_all(mut self) -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        self.dir.verify_confined()?;
        let mut bytes = Vec::new();
        self.file.read_to_end(&mut bytes)?;
        confined_step("read:consumed");
        self.dir.verify_confined()?;
        Ok(bytes)
    }
}

/// Upper bound on the `..` steps [`PinnedDir::verify_confined`] takes before
/// it gives up and refuses; deeper than any real checkout nesting.
const MAX_ANCESTRY_DEPTH: usize = 4096;

/// Flags for the `..` walk. `O_PATH` (Linux) needs no read permission on
/// the ancestors; other unix targets open them read-only.
#[cfg(any(target_os = "linux", target_os = "android"))]
const ANCESTRY_FLAGS: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const ANCESTRY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A directory opened beneath the repository root by [`confined_dir`],
/// carrying the root's identity as pinned when the root was opened.
///
/// Every operation beneath it is dirfd-relative (`*at` calls on `dir`, never
/// a path re-resolved from the root), and every one first calls
/// [`PinnedDir::verify_confined`]: if the directory has since been moved
/// OUTSIDE the repository, the operation refuses instead of acting through
/// the moved handle. Writes re-verify afterwards and report an unconfined
/// write as an error.
///
/// Residual window: the check and the `*at` call are two system calls, so a
/// concurrent mover in the same checkout can relocate the directory between
/// them. The post-write check reports that case as an error; it cannot undo
/// the write. This window is accepted for the threat model (a concurrent
/// mover in the same checkout, advisor ruling 2026-11-30).
// trace:BUG-2802 | ai:claude
pub(crate) struct PinnedDir {
    dir: std::fs::File,
    /// `(st_dev, st_ino)` of the repository root as opened.
    root: (u64, u64),
    /// Path of `dir` relative to the root, for error messages.
    rel: PathBuf,
}

impl rustix::fd::AsFd for PinnedDir {
    fn as_fd(&self) -> rustix::fd::BorrowedFd<'_> {
        self.dir.as_fd()
    }
}

fn dev_ino(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    file.metadata().map(|m| (m.dev(), m.ino()))
}

impl PinnedDir {
    fn display(&self) -> String {
        if self.rel.as_os_str().is_empty() {
            ".".to_string()
        } else {
            self.rel.display().to_string()
        }
    }

    /// Whether `dir` is still the root or a descendant of it, decided by
    /// walking `openat(fd, "..", O_DIRECTORY | O_NOFOLLOW)` and comparing each
    /// `(st_dev, st_ino)` with the pinned root, at most
    /// [`MAX_ANCESTRY_DEPTH`] steps. Reaching the filesystem root (`..` is
    /// itself), an unlinked directory or any walk error is "not confined".
    fn is_confined(&self) -> bool {
        let Ok(mut current) = dev_ino(&self.dir) else {
            return false;
        };
        let mut cursor: Option<std::fs::File> = None;
        for _ in 0..MAX_ANCESTRY_DEPTH {
            if current == self.root {
                return true;
            }
            let from = cursor.as_ref().unwrap_or(&self.dir);
            let Ok(parent) = fd_fs::openat(from, "..", ANCESTRY_FLAGS, Mode::empty()) else {
                return false;
            };
            let parent = std::fs::File::from(parent);
            let Ok(parent_id) = dev_ino(&parent) else {
                return false;
            };
            if parent_id == current {
                return false;
            }
            current = parent_id;
            cursor = Some(parent);
        }
        false
    }

    /// Refuse an operation beneath a directory no longer inside the
    /// repository. Called immediately before each read/write/create/rename.
    pub(crate) fn verify_confined(&self) -> std::io::Result<()> {
        if self.is_confined() {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing: confined directory `{}` is no longer inside the repository",
                self.display()
            ),
        ))
    }

    #[cfg(test)]
    fn try_clone(&self) -> std::io::Result<Self> {
        Ok(Self {
            dir: self.dir.try_clone()?,
            root: self.root,
            rel: self.rel.clone(),
        })
    }

    /// Re-verify after a write; a directory that left the repository during
    /// the write makes the write unconfined, which is reported as an error.
    pub(crate) fn verify_write(&self) -> std::io::Result<()> {
        if self.is_confined() {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "unconfined write: confined directory `{}` left the repository during the write",
                self.display()
            ),
        ))
    }
}

/// The directory `parts` beneath `root`, opened one component at a time with
/// `openat(O_NOFOLLOW | O_DIRECTORY)` relative to the previous descriptor: a
/// symlink anywhere on the path fails instead of leading outside. Callers act
/// beneath the returned handle only through `*at` calls on it, never through
/// a path re-resolved from `root`, and each such call is preceded by
/// [`PinnedDir::verify_confined`], so a directory moved out of the
/// repository afterwards is refused rather than written through.
/// These are POSIX dirfd calls, so every unix target uses the same code.
// trace:TASK-3869 TASK-3862 BUG-2802 | ai:claude
// trace:STORY-4089 | ai:codex
pub(crate) fn confined_dir<'a>(
    root: &Path,
    parts: impl IntoIterator<Item = &'a OsStr>,
    create: bool,
) -> std::io::Result<PinnedDir> {
    let dir = std::fs::File::open(root)?;
    let root_id = dev_ino(&dir)?;
    let mut dir = PinnedDir {
        dir,
        root: root_id,
        rel: PathBuf::new(),
    };
    for part in parts {
        dir = open_child_dir(&dir, part, create)?;
    }
    Ok(dir)
}

// trace:BUG-2802 | ai:claude
fn open_child_dir(dir: &PinnedDir, name: &OsStr, create: bool) -> std::io::Result<PinnedDir> {
    dir.verify_confined()?;
    if create {
        match fd_fs::mkdirat(dir, name, Mode::from_raw_mode(0o777)) {
            Ok(()) => dir.verify_write()?,
            Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        confined_step("child:mkdir");
    }
    // Fresh check before the open (also after mkdirat returned EXIST).
    dir.verify_confined()?;
    let opened = fd_fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    );
    match opened {
        Ok(next) => {
            // The child handle is only confined if its parent still is.
            dir.verify_confined()?;
            Ok(PinnedDir {
                dir: next.into(),
                root: dir.root,
                rel: dir.rel.join(name),
            })
        }
        // Linux reports a symlinked directory as ENOTDIR here; name it.
        Err(rustix::io::Errno::NOTDIR) => {
            dir.verify_confined()?;
            let symlink = fd_fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink);
            Err(if symlink {
                rustix::io::Errno::LOOP
            } else {
                rustix::io::Errno::NOTDIR
            }
            .into())
        }
        Err(e) => Err(e.into()),
    }
}

/// A worktree path as `locate_confined` found it, by lstat alone.
enum Located<'a> {
    Missing,
    NonRegular(aida_core::review_engine::NonRegularKind),
    Regular(PinnedDir, &'a OsStr),
}

fn non_regular_kind(kind: FileType) -> aida_core::review_engine::NonRegularKind {
    use aida_core::review_engine::NonRegularKind;
    match kind {
        FileType::Symlink => NonRegularKind::Symlink,
        FileType::Directory => NonRegularKind::Gitlink,
        _ => NonRegularKind::Other,
    }
}

fn refused(e: std::io::Error) -> Result<Located<'static>> {
    match e.raw_os_error() {
        Some(libc::ELOOP) => Ok(Located::NonRegular(
            aida_core::review_engine::NonRegularKind::Symlink,
        )),
        Some(libc::ENOENT | libc::ENOTDIR) => Ok(Located::Missing),
        _ => Err(anyhow::Error::from(e)),
    }
}

/// Walk to the worktree path `rel` without following any symlink and lstat
/// its leaf; the leaf itself is never opened. trace:TASK-3869 | ai:claude
fn locate_confined<'a>(root: &Path, rel: &'a [u8]) -> Result<Located<'a>> {
    use std::os::unix::ffi::OsStrExt;
    let mut parts: Vec<&OsStr> = (rel.split(|&b| b == b'/'))
        .filter(|p| !p.is_empty())
        .map(OsStr::from_bytes)
        .collect();
    let Some(leaf) = parts.pop() else {
        return Ok(Located::Missing);
    };
    if parts.iter().chain([&leaf]).any(|p| *p == "." || *p == "..") {
        return Ok(Located::Missing);
    }
    let dir = match confined_dir(root, parts, false) {
        Ok(dir) => dir,
        Err(e) => return refused(e),
    };
    dir.verify_confined()?;
    match fd_fs::statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Ok(Located::Regular(dir, leaf)),
            kind => Ok(Located::NonRegular(non_regular_kind(kind))),
        },
        Err(e) => refused(e.into()),
    }
}

#[cfg(test)]
thread_local! {
    /// Every leaf `open_confined` opened on this thread, for the
    /// never-open-an-excluded-path proof.
    static LEAF_OPENS: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Open the worktree path `rel` without following any symlink on it; a
/// symlink, directory (gitlink) or special file is reported, never opened
/// for reading. trace:TASK-3869 | ai:claude
fn open_confined(root: &Path, rel: &[u8]) -> Result<Confined> {
    let (dir, name) = match locate_confined(root, rel)? {
        Located::Missing => return Ok(Confined::Missing),
        Located::NonRegular(kind) => return Ok(Confined::NonRegular(kind)),
        Located::Regular(dir, name) => (dir, name),
    };
    #[cfg(test)]
    LEAF_OPENS.with(|o| o.borrow_mut().push(rel.to_vec()));
    open_confined_leaf(dir, name)
}

/// Open the regular leaf `name` beneath `dir` for reading.
///
/// The ancestry check runs before and after the `openat`. The returned
/// [`ConfinedFile`] owns `dir`, so the check runs once more at the read
/// boundary ([`ConfinedFile::read_all`]): a parent moved out of the
/// repository after the open and before or during the read is refused there.
/// The residual window is the usual check-to-use gap between two system calls
/// (see [`PinnedDir`]).
// trace:BUG-2802 | ai:claude
fn open_confined_leaf(dir: PinnedDir, name: &OsStr) -> Result<Confined> {
    dir.verify_confined()?;
    let file = match fd_fs::openat(
        &dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => std::fs::File::from(fd),
        Err(e) => {
            return Ok(match refused(e.into())? {
                Located::NonRegular(kind) => Confined::NonRegular(kind),
                _ => Confined::Missing,
            });
        }
    };
    // Re-check the opened object: a swap after the lstat lands here.
    let kind = FileType::from_raw_mode(fd_fs::fstat(&file)?.st_mode);
    // A directory moved out between the check and the open: drop the file.
    dir.verify_confined()?;
    Ok(match kind {
        FileType::RegularFile => Confined::File(ConfinedFile { dir, file }),
        kind => Confined::NonRegular(non_regular_kind(kind)),
    })
}

/// IDs from `--specs`, else from the commits of the change. trace:TASK-4277 | ai:claude
fn linked_spec_ids(
    project_root: &Path,
    args: &ReviewPrepareArgs,
    merge_base: Option<&str>,
    head_ref: Option<&str>,
) -> Result<Vec<String>> {
    let mut spec_ids: Vec<String> = Vec::new();
    if let Some(csv) = &args.specs {
        spec_ids.extend(
            csv.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
    } else if let (Some(mb), Some(head)) = (merge_base, head_ref) {
        let messages = if args.commit.is_some() {
            vec![git_text(
                project_root,
                &["show", "-s", "--format=%B", head, "--"],
            )?]
        } else {
            let range = format!("{mb}..{head}");
            git_text(
                project_root,
                &["log", "-z", "--format=%B", "--end-of-options", &range, "--"],
            )?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
        };
        let cov = crate::review_gates::review_coverage_from_commits(&messages);
        spec_ids.extend(cov.delivered);
        spec_ids.extend(cov.slice_refs);
    }
    Ok(spec_ids)
}

// trace:BUG-2973 | ai:codex
fn resolve_linked_specs(
    project_root: &Path,
    storage: &Storage,
    args: &ReviewPrepareArgs,
    merge_base: Option<&str>,
    head_ref: Option<&str>,
) -> Result<(Vec<LinkedSpecAcceptance>, Vec<String>, &'static str)> {
    let spec_ids = linked_spec_ids(project_root, args, merge_base, head_ref)?;
    // IDs resolve only through the loaded AIDA store, never a file of the
    // reviewed tree. Explicit `--specs` refuse a missing store or an unknown
    // ID instead of silently reviewing without criteria. trace:TASK-3869 | ai:claude
    let explicit = args.specs.is_some();
    if spec_ids.is_empty() && !explicit {
        return Ok((Vec::new(), spec_ids, ""));
    }
    // Avoid `storage.load()` when no store path exists: YAML storage creates an
    // empty store file and lock file as a side effect. trace:BUG-2949 | ai:antigravity
    let loaded = match storage.path().try_exists() {
        Ok(true) => storage.load(),
        Ok(false) if explicit => {
            anyhow::bail!(
                "--specs needs the AIDA store ({})",
                storage.path().display()
            );
        }
        Ok(false) => return Ok((vec![], spec_ids, "there is no AIDA store in this checkout")),
        Err(e) if explicit => {
            return Err(anyhow::Error::from(e).context(format!(
                "--specs needs the AIDA store ({})",
                storage.path().display()
            )));
        }
        Err(e) => Err(e.into()),
    };
    let store = match loaded {
        Ok(store) => store,
        Err(e) if explicit => return Err(e.context("--specs needs the AIDA store")),
        Err(e) => {
            let detail = aida_term::terminal_text::sanitize_terminal_text(&format!("{e:#}"), false);
            eprintln!("The AIDA store could not be read: {detail}");
            return Ok((Vec::new(), spec_ids, "the AIDA store could not be read"));
        }
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut unread = Vec::new();
    for id in spec_ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(req) = store.requirements.iter().find(|r| {
            r.spec_id
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&id))
                || r.agreed_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&id))
        }) {
            let acceptance = extract_acceptance_section(&req.description)
                .unwrap_or_else(|| req.description.trim().to_string());
            out.push(LinkedSpecAcceptance {
                spec_id: req.display_id().to_string(), // canonical-id: JSON bundle identity
                title: req.title.clone(),
                status: req.status.to_string(),
                acceptance_markdown: acceptance,
                external_provider: None,
            });
        } else if explicit {
            anyhow::bail!("--specs names `{id}`, which is not in the AIDA store");
        } else {
            unread.push(id);
        }
    }
    Ok((out, unread, "not found in the AIDA store"))
}

// trace:BUG-2973 | ai:codex
fn unread_note(mut ids: Vec<String>, why: &str, linked: &[LinkedSpecAcceptance]) -> Option<String> {
    ids.retain(|id| {
        let aida_key = crate::review_work_items::is_aida_key(id);
        let core_prefix = id.split_once('-').is_some_and(|(prefix, _)| {
            aida_core::models::RequirementType::ALL
                .iter()
                .any(|kind| kind.default_prefix().eq_ignore_ascii_case(prefix))
        });
        // A core-only prefix can also identify an outside ticket with criteria.
        (aida_key || core_prefix)
            && !linked.iter().any(|row| {
                row.spec_id.eq_ignore_ascii_case(id)
                    && (row.external_provider.is_none() || !aida_key)
            })
    });
    let shown: Vec<_> = ids.iter().take(20).map(|id| code_span(id)).collect();
    let mut names = shown.join(", ");
    if ids.len() > 20 {
        names.push_str(&format!(" and {} more", ids.len() - 20));
    }
    (!ids.is_empty()).then(|| format!("Could not read linked requirements {names} ({why}), so this review ran without their acceptance criteria."))
}

/// Resolve explicit `--work-item` keys (failing closed on invalid/unresolvable keys) or
/// best-effort auto-detected keys from PR metadata / commits when `[work_items].enabled` is true.
/// Enforces per-item (8 KiB) and aggregate (32 KiB) prompt budgets plus an overall deadline.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
fn enrich_linked_specs_with_work_items(
    project_root: &Path,
    args: &ReviewPrepareArgs,
    wi_cfg: &crate::review_work_items::EffectiveWorkItemConfig,
    merge_base: Option<&str>,
    head_ref: Option<&str>,
    pr_context: Option<&(String, String)>,
    linked_specs: &mut Vec<LinkedSpecAcceptance>,
    unread_ids: &mut Vec<String>,
) -> Result<()> {
    let explicit = args.work_item.is_some();
    let mut keys: Vec<String> = Vec::new();
    if let Some(ref csv) = args.work_item {
        for raw in csv.split(',') {
            let k = raw.trim();
            if !k.is_empty() {
                keys.push(k.to_string());
            }
        }
        anyhow::ensure!(
            !keys.is_empty(),
            "--work-item requires at least one key (for example `PROJ-123` or `#42`)"
        );
        anyhow::ensure!(
            keys.len() <= crate::review_work_items::MAX_EXPLICIT_WORK_ITEMS,
            "--work-item accepts at most {} keys per review (got {})",
            crate::review_work_items::MAX_EXPLICIT_WORK_ITEMS,
            keys.len()
        );
    } else if wi_cfg.enabled {
        let mut corpus = String::new();
        if let Some((pr_title, pr_branch)) = pr_context {
            corpus.push_str(pr_title);
            corpus.push(' ');
            corpus.push_str(pr_branch);
            corpus.push('\n');
        }
        if let (Some(mb), Some(head)) = (merge_base, head_ref) {
            let text = if args.commit.is_some() {
                git_text(project_root, &["show", "-s", "--format=%B", head, "--"])
                    .unwrap_or_default()
            } else {
                let range = format!("{mb}..{head}");
                git_text(
                    project_root,
                    &[
                        "log",
                        "-n",
                        "32",
                        "--format=%s",
                        "--end-of-options",
                        &range,
                        "--",
                    ],
                )
                .unwrap_or_default()
            };
            corpus.push_str(&text);
            corpus.push('\n');
        }
        // Only scan the local checkout's HEAD branch when NOT reviewing an explicit PR/range/commit.
        if pr_context.is_none() && args.pr.is_none() && args.to.is_none() && args.commit.is_none() {
            if let Ok(branch) = git_text(project_root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
                let b = branch.trim();
                if b != "HEAD" {
                    corpus.push_str(b);
                }
            }
        }
        keys = crate::review_work_items::extract_work_item_keys(&corpus, &wi_cfg.jira_projects)
            .into_iter()
            .take(5)
            .collect();
    } else {
        return Ok(());
    }

    if keys.is_empty() {
        return Ok(());
    }

    let mut seen: BTreeSet<String> = linked_specs
        .iter()
        .map(|s| s.spec_id.to_ascii_uppercase())
        .collect();
    let aida_snapshot = crate::review_work_items::AidaStoreSnapshot::load_once(project_root);
    let started = std::time::Instant::now();
    let mut total_external_bytes = 0usize;
    let mut omitted_count = 0usize;

    for key in keys {
        if !seen.insert(key.to_ascii_uppercase()) {
            continue;
        }
        if !explicit && started.elapsed() >= crate::review_work_items::PREPARE_WORK_ITEM_DEADLINE {
            omitted_count += 1;
            continue;
        }
        match crate::review_work_items::resolve_work_item(
            project_root,
            &key,
            wi_cfg,
            &aida_snapshot,
            true,
        ) {
            Ok(Some(item)) => {
                if seen.insert(item.id.to_ascii_uppercase()) || item.id.eq_ignore_ascii_case(&key) {
                    let spec = crate::review_work_items::work_item_to_linked_spec(&item);
                    let est_bytes = spec.spec_id.len()
                        + spec.title.len()
                        + spec.status.len()
                        + spec.acceptance_markdown.len()
                        + 256;
                    if total_external_bytes + est_bytes
                        > crate::review_work_items::MAX_TOTAL_WORK_ITEM_PROMPT_BYTES
                    {
                        omitted_count += 1;
                        continue;
                    }
                    total_external_bytes += est_bytes;
                    linked_specs.push(spec);
                }
                // trace:BUG-2973 | ai:codex
                let is_native = item.provider == "aida";
                if (is_native || !crate::review_work_items::is_aida_key(&key))
                    && linked_specs.iter().any(|spec| {
                        spec.external_provider.is_none() == is_native
                            && spec.spec_id.eq_ignore_ascii_case(&item.id)
                    })
                {
                    let key = crate::spec_arg::canonical(&key);
                    unread_ids.retain(|id| !id.eq_ignore_ascii_case(&key));
                }
            }
            Ok(None) if explicit => {
                anyhow::bail!(
                    "--work-item `{key}` could not be resolved via AIDA, custom provider, GitHub/GitLab Issues, or Jira"
                );
            }
            Err(e) if explicit => {
                return Err(e.context(format!("resolve --work-item `{key}`")));
            }
            _ => {}
        }
    }
    if omitted_count > 0 {
        eprintln!(
            "notice: omitted {omitted_count} work item(s) after hitting the 32 KiB / {}s work-item context budget",
            crate::review_work_items::PREPARE_WORK_ITEM_DEADLINE.as_secs()
        );
    }
    Ok(())
}

fn render_bundle_markdown(bundle: &ReviewPreparationBundle) -> String {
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
    text: String,
    findings: usize,
    tier: CommentTier,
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
fn report_pieces(bundle: &ReviewPreparationBundle) -> Vec<ReportPiece> {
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
    let pieces = report_pieces(bundle);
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
fn legacy_cut<'a>(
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
fn fence_opener(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let mark = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = trimmed.chars().take_while(|&c| c == mark).count();
    let inline = mark == '`' && trimmed[run..].contains('`');
    (run >= 3 && !inline).then(|| mark.to_string().repeat(run))
}

/// Whether `line` closes `fence`: only its mark, at least as long.
fn fence_closes(line: &str, fence: &str) -> bool {
    let (trimmed, mark) = (line.trim(), fence.chars().next());
    trimmed.len() >= fence.len() && trimmed.chars().all(|c| Some(c) == mark)
}

/// One finding: severity, category and location as code spans, the message
/// in a fenced block.
// trace:STORY-3120 | ai:claude
fn finding_markdown(bullet: &str, f: &RawReviewFinding) -> String {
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
fn longest_run(text: &str, tick: char) -> usize {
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
fn acceptance_block(acceptance: &str) -> String {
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

// Attach standard-SARIF range and agent metadata for the Review Workbench.
// trace:STORY-3559 BUG-b6b1278890774ef993d2ebc327862470-632 | ai:antigravity
pub(crate) fn attach_standard_sarif_telemetry(
    report: &mut serde_json::Value,
    head_ref: Option<&str>,
    merge_base: Option<&str>,
    finder_agent_name: Option<&str>,
) {
    let mut telemetry = serde_json::Map::new();
    if let (Some(head), Some(base)) = (head_ref, merge_base) {
        telemetry.insert("head_ref".into(), serde_json::json!(head));
        telemetry.insert("merge_base".into(), serde_json::json!(base));
    }
    if let Some(name) = finder_agent_name {
        if review_vendor_ext(name).is_ok() {
            telemetry.insert("agent".into(), serde_json::json!(name));
        }
    }
    if !telemetry.is_empty() {
        report["runs"][0]["properties"]["aidaTelemetry"] = serde_json::Value::Object(telemetry);
    }
}

/// The bare file name of an executed program path (never a directory). Every
/// caller passes the spawned executable's path, which holds no arguments, so
/// a space belongs to the path. trace:STORY-3765 | ai:antigravity+claude
fn program_basename(raw: Option<&str>) -> Option<String> {
    let name = Path::new(raw?).file_name()?.to_str()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

// trace:STORY-3765 | ai:antigravity
fn attach_run_provenance_sarif_telemetry(
    report: &mut serde_json::Value,
    provenance: Option<&RunProvenance>,
) {
    let Some(val) = provenance.and_then(|p| serde_json::to_value(p).ok()) else {
        return;
    };
    if !report["runs"][0]["properties"].is_object() {
        report["runs"][0]["properties"] = serde_json::json!({});
    }
    if !report["runs"][0]["properties"]["aidaTelemetry"].is_object() {
        report["runs"][0]["properties"]["aidaTelemetry"] = serde_json::json!({});
    }
    if let Some(obj) = report["runs"][0]["properties"]["aidaTelemetry"].as_object_mut() {
        obj.insert("run_provenance".into(), val);
    }
}

// trace:STORY-3120 | ai:antigravity
#[allow(clippy::too_many_arguments)]
fn build_review_telemetry_record(
    ab_arm: &str,
    mode: &str,
    pr_number: Option<u64>,
    base_ref: Option<&str>,
    head_ref: Option<&str>,
    inventory: &ClassifiedInventory,
    batches: &[ReviewBatch],
    playbooks: &[ResolvedPlaybook],
    linked_specs: &[LinkedSpecAcceptance],
    finder_agent: Option<&str>,
    finder_program: Option<&str>,
    finder_model: Option<&str>,
    finder_effort: Option<&str>,
    adversarial: Option<&AdversarialSummary>,
    metrics: &RunnerExecutionMetrics,
    prepare_elapsed_ms: u64,
    verify_elapsed_ms: u64,
    total_elapsed_ms: u64,
    anchored_findings: &[RawReviewFinding],
    dismissed_findings: usize,
    coverage: Option<&CoverageVerificationReport>,
    gate_failed: bool,
) -> ReviewTelemetryRecord {
    let now = chrono::Utc::now();
    let short_inv = if inventory.inventory_sha256.len() > 8 {
        &inventory.inventory_sha256[..8]
    } else {
        &inventory.inventory_sha256
    };
    let review_id = format!("rev-{}-{short_inv}", now.format("%Y%m%dT%H%M%SZ"));
    let timestamp = now.to_rfc3339();

    let total_added_lines: usize = inventory.reviewable_files.iter().map(|f| f.additions).sum();
    let total_removed_lines: usize = inventory.reviewable_files.iter().map(|f| f.deletions).sum();
    let active_playbooks: Vec<String> = playbooks.iter().map(|p| p.id.clone()).collect();
    let spec_ids: Vec<String> = linked_specs
        .iter()
        .map(|s| aida_core::node_alias::display_spec_id(&s.spec_id).to_string())
        .collect();
    let detected_author_agents = adversarial
        .map(|a| a.ai_authors.clone())
        .unwrap_or_default();

    let finder_in_tok = (metrics.finder_prompt_bytes + 3) / 4;
    let finder_out_tok = (metrics.finder_response_bytes + 3) / 4;
    let chall_in_tok = (metrics.challenger_prompt_bytes + 3) / 4;
    let chall_out_tok = (metrics.challenger_response_bytes + 3) / 4;
    let estimated_input_tokens = finder_in_tok + chall_in_tok;
    let estimated_output_tokens = finder_out_tok + chall_out_tok;

    let finder_cost =
        estimate_review_cost_usd(finder_agent, finder_model, finder_in_tok, finder_out_tok);
    let challenger_cost = if let Some(adv) = adversarial {
        estimate_review_cost_usd(
            adv.challenger_agent.as_deref(),
            None,
            chall_in_tok,
            chall_out_tok,
        )
    } else {
        0.0
    };
    let estimated_cost_usd = ((finder_cost + challenger_cost) * 100_000.0).round() / 100_000.0;

    let confirmed_findings = anchored_findings.len();
    let pass1_candidate_findings = confirmed_findings + dismissed_findings;
    let false_positive_suppression_pct = if pass1_candidate_findings > 0 {
        ((dismissed_findings * 100) / pass1_candidate_findings).min(100) as u8
    } else {
        0
    };

    let mut critical_count = 0usize;
    let mut high_count = 0usize;
    let mut medium_count = 0usize;
    let mut low_count = 0usize;
    let mut counts_by_category: BTreeMap<String, usize> = BTreeMap::new();
    let mut exact_anchor_count = 0usize;
    let mut shifted_anchor_count = 0usize;
    let mut unanchored_count = 0usize;

    for f in anchored_findings {
        // trace:TASK-3715 | ai:codex
        match effective_severity_rank(f) {
            4 => critical_count += 1,
            3 => high_count += 1,
            2 => medium_count += 1,
            _ => low_count += 1,
        }
        let cat = if f.category.trim().is_empty() {
            "general".to_string()
        } else {
            f.category.trim().to_string()
        };
        *counts_by_category.entry(cat).or_insert(0) += 1;

        match f.anchor_status.as_deref() {
            Some("exact") => exact_anchor_count += 1,
            Some("trimmed_whitespace") => shifted_anchor_count += 1,
            _ => unanchored_count += 1,
        }
    }

    let exact_anchor_rate_pct = if confirmed_findings > 0 {
        (((exact_anchor_count + shifted_anchor_count) * 100) / confirmed_findings).min(100) as u8
    } else {
        100
    };

    ReviewTelemetryRecord {
        review_id,
        timestamp,
        ab_arm: ab_arm.to_string(),
        mode: mode.to_string(),
        pr_number,
        base_ref: base_ref.map(str::to_string),
        head_ref: head_ref.map(str::to_string),
        merge_base: None,
        inventory_sha256: inventory.inventory_sha256.clone(),
        linked_specs: spec_ids,
        detected_author_agents,
        finder_agent: finder_agent.map(str::to_string),
        finder_program: finder_program.map(str::to_string),
        finder_model: finder_model.map(str::to_string),
        finder_effort: finder_effort.map(str::to_string),
        challenger_agent: adversarial.and_then(|a| a.challenger_agent.clone()),
        challenger_program: adversarial.and_then(|a| a.challenger_program.clone()),
        challenger_model: None,
        challenger_effort: adversarial.and_then(|a| a.challenger_effort.clone()),
        reviewable_files: inventory.reviewable_files.len(),
        excluded_files: inventory.excluded_files.len(),
        batch_count: batches.len(),
        total_added_lines,
        total_removed_lines,
        active_playbooks,
        prepare_elapsed_ms,
        finder_elapsed_ms: metrics.finder_elapsed_ms,
        challenger_elapsed_ms: metrics.challenger_elapsed_ms,
        verify_elapsed_ms,
        total_elapsed_ms,
        finder_prompt_bytes: metrics.finder_prompt_bytes,
        finder_response_bytes: metrics.finder_response_bytes,
        challenger_prompt_bytes: metrics.challenger_prompt_bytes,
        challenger_response_bytes: metrics.challenger_response_bytes,
        challenger_byte_counts_are_estimates: true,
        estimated_input_tokens,
        estimated_output_tokens,
        estimated_cost_usd,
        pass1_candidate_findings,
        confirmed_findings,
        dismissed_findings,
        false_positive_suppression_pct,
        critical_count,
        high_count,
        medium_count,
        low_count,
        counts_by_category,
        exact_anchor_count,
        shifted_anchor_count,
        unanchored_count,
        exact_anchor_rate_pct,
        coverage_rate_pct: coverage.map(|c| c.coverage_rate_pct.min(100) as u8),
        gate_failed,
        sarif_archive_path: None,
        severity_weighted_score: compute_severity_weighted_score(
            critical_count,
            high_count,
            medium_count,
            low_count,
        ),
        addressed_findings: None,
        addressed_rate_pct: None,
    }
}

fn is_review_telemetry_recording_enabled(
    args: &ReviewPrepareArgs,
    rules_cfg: &ProjectReviewRulesConfig,
) -> bool {
    args.record_telemetry || rules_cfg.record_telemetry.unwrap_or(false)
}

/// Persist the full SARIF 2.1.0 report (confirmed + Pass-2 suppressed findings + embedded telemetry)
/// to `.aida/review-telemetry/sarif/<review_id>.sarif.json` and append the `ReviewTelemetryRecord`
/// row to `.aida/review-telemetry/reviews.jsonl` via `write_output`.
// trace:STORY-3120 | ai:antigravity
fn persist_review_telemetry_and_sarif(
    project_root: &Path,
    confirmed: &[RawReviewFinding],
    dismissed: &[DismissedReviewFinding],
    telemetry: &mut ReviewTelemetryRecord,
    excluded_files: &[ExcludedFile],
    run_provenance: Option<&RunProvenance>,
) -> Result<String> {
    let sarif_rel = format!(
        ".aida/review-telemetry/sarif/{}.sarif.json",
        telemetry.review_id
    );
    telemetry.sarif_archive_path = Some(sarif_rel.clone());
    let jsonl_rel = ".aida/review-telemetry/reviews.jsonl";
    ensure_review_telemetry_ignored(
        project_root,
        &[&sarif_rel, jsonl_rel],
        REVIEW_TELEMETRY_EXCLUDE,
    )?;

    let mut sarif_doc =
        findings_to_sarif_json_with_telemetry(confirmed, dismissed, Some(telemetry));
    let links: Vec<_> = inspected_link_sarif_notes(excluded_files).collect();
    if !links.is_empty() {
        sarif_doc["runs"][0]["invocations"][0]["toolExecutionNotifications"] =
            serde_json::json!(links);
    }
    // The archive carries the explicit report's provenance. trace:STORY-3765 | ai:claude
    attach_run_provenance_sarif_telemetry(&mut sarif_doc, run_provenance);
    let sarif_str = serde_json::to_string_pretty(&sarif_doc)?;
    write_output(project_root, Path::new(&sarif_rel), &sarif_str)?;

    let line = serde_json::to_string(telemetry)?;
    append_output_line(project_root, Path::new(jsonl_rel), &line)?;

    Ok(sarif_rel)
}

#[cfg(test)]
pub(crate) fn write_test_review_telemetry_archive(root: &Path, finder: &str) -> PathBuf {
    let inventory = classify_with_exclusions(&[], &PlaybookRegistry::default(), &[], 0, |_| false);
    let mut record = build_review_telemetry_record(
        "test",
        "range",
        None,
        None,
        None,
        &inventory,
        &[],
        &[],
        &[],
        Some(finder),
        None,
        None,
        None,
        None,
        &RunnerExecutionMetrics::default(),
        0,
        0,
        0,
        &[],
        0,
        None,
        false,
    );
    let path = persist_review_telemetry_and_sarif(root, &[], &[], &mut record, &[], None).unwrap();
    root.join(path)
}

/// Ignore rule added to the repository's own `info/exclude` when the review
/// telemetry output is not already git-ignored. Anchored at the work-tree
/// root so it can never hide a user's file elsewhere.
const REVIEW_TELEMETRY_EXCLUDE: &str = "/.aida/review-telemetry/";
pub(crate) const DEFAULT_REVIEW_SARIF_DIR: &str = ".aida/reviews";
pub(crate) const ENV_REVIEW_SARIF_DIR: &str = "AIDA_REVIEW_SARIF_DIR";
pub(crate) const ENV_REVIEW_SAVE_SARIF: &str = "AIDA_REVIEW_SAVE_SARIF";

/// Make sure every telemetry/SARIF output path is git-ignored before the
/// first write, so a user cannot commit them by accident. A repository that
/// already ignores them (AIDA's `.aida/*` rule, or the user's own rule) is
/// left untouched; otherwise one line goes into `<git-common-dir>/info/exclude`,
/// never into the user's `.gitignore`. Idempotent; never stages anything.
// trace:TASK-3969 | ai:claude
fn ensure_review_telemetry_ignored(root: &Path, outputs: &[&str], rule: &str) -> Result<()> {
    use std::io::Write;
    let ignored = |path: &str| {
        git_command(
            root,
            &["check-ignore", "-q", "--no-index", "--", path].map(OsStr::new),
        )
        .output()
        .is_ok_and(|out| out.status.success())
    };
    if outputs.iter().all(|path| ignored(path)) {
        return Ok(());
    }
    let common = git_text(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let exclude = Path::new(common.trim_end_matches('\n')).join("info/exclude");
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !existing.lines().any(|l| l.trim() == rule) {
        std::fs::create_dir_all(exclude.parent().context("invalid info/exclude path")?)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&exclude)
            .with_context(|| format!("open {}", exclude.display()))?;
        // A leading newline keeps the rule off an unterminated last line.
        let note = "# AIDA review telemetry and SARIF archives (local only)";
        writeln!(file, "\n{note}\n{rule}")?;
    }
    if !outputs.iter().all(|path| ignored(path)) {
        eprintln!(
            "warning: review archive under {rule} is not git-ignored \
             (a .gitignore rule re-includes it); do not commit it"
        );
    }
    Ok(())
}

fn env_pair_str<'a>(
    env: &'a [(std::ffi::OsString, std::ffi::OsString)],
    key: &str,
) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| v.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Determine whether `--run-review` should automatically archive a timestamped SARIF 2.1.0 file.
// trace:STORY-3120 | ai:antigravity
fn should_auto_save_sarif(
    args: &ReviewPrepareArgs,
    rules: &ProjectReviewRulesConfig,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> bool {
    if !args.run_review || args.no_save_sarif {
        return false;
    }
    if let Some(val) = env_pair_str(env, ENV_REVIEW_SAVE_SARIF) {
        return match val.to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => false,
            "1" | "true" | "yes" | "on" => true,
            _ => rules.save_sarif.unwrap_or(true),
        };
    }
    rules.save_sarif.unwrap_or(true)
}

/// Build the repo-confined `(relative_sarif_file, info_exclude_rule)` pair for auto-saved SARIF.
/// Returns `None` if `AIDA_REVIEW_SARIF_DIR` points outside the repository (keeping writes strictly
/// repo-confined via `write_output`).
// trace:STORY-3120 | ai:antigravity
fn auto_save_sarif_rel_path(
    project_root: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    pr: Option<u64>,
    head_ref: Option<&str>,
    mode: &str,
) -> Option<(String, String)> {
    use std::path::Component;

    let raw_dir = env_pair_str(env, ENV_REVIEW_SARIF_DIR).unwrap_or(DEFAULT_REVIEW_SARIF_DIR);
    let raw_path = Path::new(raw_dir);
    let rel_dir = if raw_path.is_absolute() {
        raw_path.strip_prefix(project_root).ok()?.to_path_buf()
    } else {
        raw_path.to_path_buf()
    };
    let clean_parts: Vec<String> = rel_dir
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            Component::CurDir => None,
            _ => Some("..".to_string()),
        })
        .collect();
    if clean_parts.is_empty()
        || clean_parts
            .iter()
            .any(|p| p == ".." || p == ".git" || p.is_empty())
    {
        return None;
    }
    let dir_str = clean_parts.join("/");
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S%.3f");
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let short_id = &unique[..8];
    let tag_raw = if let Some(n) = pr {
        format!("pr-{n}")
    } else if let Some(h) = head_ref {
        h.chars().take(12).collect()
    } else {
        mode.to_string()
    };
    let tag: String = tag_raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let tag = tag.trim_matches('-');
    let suffix = if tag.is_empty() { "review" } else { tag };
    let rel_file = format!("{dir_str}/{ts}-{short_id}-{suffix}.sarif");
    let exclude_rule = format!("/{dir_str}/");
    Some((rel_file, exclude_rule))
}

// trace:TASK-4385 | ai:codex
fn sarif_saved_message(file: &str, path: Option<&std::ffi::OsStr>) -> String {
    use crate::external_cmd::{discover_in, shadowed_names};
    let installed = discover_in(path, &shadowed_names());
    let tip = if installed.iter().any(|cmd| cmd.name == "review-workbench") {
        " (triage in browser: aida review workbench)"
    } else {
        ""
    };
    format!("SARIF saved: {file}{tip}")
}

/// One SARIF file discovered for `aida review propose-fixes`.
// trace:STORY-3120 | ai:antigravity
pub(crate) struct DiscoveredSarif {
    pub path: PathBuf,
    pub label: String,
    pub modified_epoch_secs: u64,
}

fn is_sarif_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".sarif") || lower.ends_with(".sarif.json")
}

fn inspect_sarif_candidate(path: &Path) -> Option<DiscoveredSarif> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_SARIF_INPUT_BYTES {
        return None;
    }
    let modified_epoch_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let label = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("review.sarif")
        .to_string();
    Some(DiscoveredSarif {
        path: path.to_path_buf(),
        label,
        modified_epoch_secs,
    })
}

/// Discover bounded SARIF files in the configured and default directories, newest first.
// trace:STORY-3120 | ai:antigravity
pub(crate) fn discover_sarif_files(
    project_root: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Vec<DiscoveredSarif> {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut found: Vec<DiscoveredSarif> = Vec::new();
    let resv =
        |p: &Path| crate::review_line_comments::is_reserved_synced_scopes_path(project_root, p);

    let configured = env_pair_str(env, ENV_REVIEW_SARIF_DIR).map(|dir| project_root.join(dir));
    let dirs = [
        project_root.join(DEFAULT_REVIEW_SARIF_DIR),
        project_root.join(".aida/review-telemetry/sarif"),
        project_root.to_path_buf(),
    ];
    for dir in configured.into_iter().chain(dirs) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_sarif_filename(name) {
                continue;
            }
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            if resv(&path) || resv(&canon) || !seen.insert(canon.clone()) {
                continue;
            }
            if let Some(item) = inspect_sarif_candidate(&canon) {
                found.push(item);
            }
        }
    }

    found.sort_by(|a, b| {
        b.modified_epoch_secs
            .cmp(&a.modified_epoch_secs)
            .then_with(|| b.label.cmp(&a.label))
    });
    found
}

/// Aggregate `.aida/review-telemetry/reviews.jsonl` (read-only; malformed rows are skipped and counted)
/// and print the A/B telemetry comparison report.
// trace:STORY-3120 | ai:antigravity
fn handle_telemetry_report(project_root: &Path, args: &ReviewPrepareArgs) -> Result<()> {
    let jsonl_rel = ".aida/review-telemetry/reviews.jsonl";
    let mut records: Vec<ReviewTelemetryRecord> = Vec::new();
    let mut malformed_rows = 0usize;
    if let Some(bytes) = read_workspace_file(project_root, jsonl_rel.as_bytes(), &[])? {
        let raw = String::from_utf8_lossy(&bytes);
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<ReviewTelemetryRecord>(trimmed) else {
                malformed_rows += 1;
                continue;
            };
            records.push(rec);
        }
    }

    if records.iter().any(|rec| rec.sarif_archive_path.is_some()) {
        // Without a trusted default branch (including an unborn repository),
        // skip archive and cited-source reads. trace:BUG-2801 | ai:codex
        if let Some(revision) = crate::trusted_config::trusted_default_branch_sha(project_root) {
            let mut patterns = committed_review_rules(project_root, Some(&revision))?.exclude;
            patterns.extend(args.exclude.iter().cloned());
            let excludes = compile_exclusions(&patterns)?;
            for rec in &mut records {
                if let Some(sarif_rel) = rec.sarif_archive_path.as_deref() {
                    if let Ok(Some(sarif_bytes)) =
                        read_workspace_file(project_root, sarif_rel.as_bytes(), &excludes)
                    {
                        if let Ok(sarif_val) =
                            serde_json::from_slice::<serde_json::Value>(&sarif_bytes)
                        {
                            let confirmed = extract_confirmed_findings_from_sarif(&sarif_val);
                            let (addressed, evaluable, rate) =
                                compute_addressed_findings_with(&confirmed, |rel_path| {
                                    read_cited_file(project_root, rel_path, &excludes)
                                });
                            rec.addressed_findings = (evaluable > 0).then_some(addressed);
                            rec.addressed_rate_pct = rate;
                        }
                    }
                }
            }
        }
    }

    let rendered = if args.write.as_deref().map_or(args.json, |path| {
        write_json_report(path, args.json, crate::output_format_is_json())
    }) {
        let summaries = summarize_review_telemetry_by_arm(&records);
        serde_json::to_string_pretty(&serde_json::json!({
            "total_runs": records.len(),
            "malformed_rows": malformed_rows,
            "arms": summaries,
            "records": records
        }))?
    } else {
        let mut md = format_review_telemetry_report_markdown(&records);
        if malformed_rows > 0 {
            md.push_str(&format!(
                "\n- **Skipped malformed JSONL rows**: `{malformed_rows}`\n"
            ));
        }
        md
    };

    if let Some(write_path) = &args.write {
        write_output(project_root, write_path, &rendered)?;
    } else {
        println!("{rendered}");
    }
    Ok(())
}

/// Resolve the operator's trusted CodeGraph SQLite database path.
///
/// Security rule (S8b): NEVER reads `.codegraph/codegraph.db` from `checkout`
/// (the checkout under review), because a PR under review could ship a crafted
/// SQLite file or symlink. Only accepts an absolute regular file outside `checkout`
/// from:
///   1. The operator's primary worktree `<primary>/.codegraph/codegraph.db` when `primary != checkout`, or
///   2. `[codegraph] db = "/abs/path"` in `~/.aida/config.toml`.
// trace:STORY-3120 STORY-3765 | ai:antigravity
#[cfg(test)]
fn resolve_trusted_codegraph_db(checkout: &Path) -> Option<PathBuf> {
    resolve_trusted_codegraph_db_with_status(checkout).0
}

// trace:STORY-3120 STORY-3765 | ai:antigravity
fn resolve_trusted_codegraph_db_with_status(checkout: &Path) -> (Option<PathBuf>, &'static str) {
    let Ok(checkout_real) = checkout.canonicalize() else {
        return (None, "not_found");
    };
    let accept = |candidate: PathBuf| -> Option<PathBuf> {
        if !candidate.is_absolute() {
            return None;
        }
        let meta = std::fs::symlink_metadata(&candidate).ok()?;
        if !meta.is_file() {
            return None;
        }
        let real = candidate.canonicalize().ok()?;
        if !real.is_file() || real.starts_with(&checkout_real) {
            return None;
        }
        Some(real)
    };

    let mut skipped_same = false;
    let primary = crate::main_worktree_root_from(checkout);
    if let Ok(primary_real) = primary.canonicalize() {
        if primary_real != checkout_real {
            if let Some(db) = accept(primary_real.join(".codegraph/codegraph.db")) {
                return (Some(db), "trusted_primary_worktree");
            }
        } else if std::fs::symlink_metadata(checkout_real.join(".codegraph/codegraph.db")).is_ok() {
            skipped_same = true;
        }
    }

    if let Some(home) = aida_core::home::home_dir() {
        let cfg_path = home.join(".aida/config.toml");
        if let Ok(raw) = std::fs::read_to_string(cfg_path) {
            if let Ok(val) = toml::from_str::<toml::Value>(&raw) {
                if let Some(db_str) = val
                    .get("codegraph")
                    .and_then(|c| c.get("db"))
                    .and_then(|d| d.as_str())
                {
                    if let Some(db) = accept(PathBuf::from(db_str.trim())) {
                        return (Some(db), "trusted_user_config");
                    }
                }
            }
        }
    }

    let st = if skipped_same {
        "skipped_same_checkout"
    } else {
        "not_found"
    };
    (None, st)
}

/// Query the operator's trusted CodeGraph SQLite index in read-only mode to enrich
/// the review preparation bundle and batch prompts with AST symbol definitions, inbound
/// cross-file callers (highlighting callers untouched by this diff), and outbound callees.
// trace:STORY-3120 STORY-3765 | ai:antigravity
fn build_codegraph_review_context(
    db_path: &Path,
    project_root: &Path,
    mode: &str,
    merge_base: Option<&str>,
    head_ref: Option<&str>,
    inventory: &ClassifiedInventory,
    excludes: &[(&str, CompiledGlob)],
    cross_batch: bool,
) -> Option<CodegraphReviewContext> {
    use rusqlite::{Connection, OpenFlags};

    if inventory.reviewable_files.is_empty() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));

    let diff_files: BTreeSet<Vec<u8>> = inventory
        .reviewable_files
        .iter()
        .map(|f| decode_path(&f.path))
        .collect();
    let range_arg = match (mode, merge_base, head_ref) {
        ("commit" | "range", Some(mb), Some(head)) => Some(format!("{mb}..{head}")),
        _ => None,
    };

    let mut file_fan_in = Vec::new();
    let mut touched_symbols = Vec::new();
    let mut total_untouched_external_callers = 0usize;

    let mut fan_in_stmt = conn
        .prepare(
            "SELECT COUNT(DISTINCT caller.file_path), COUNT(*)
             FROM edges e
             JOIN nodes target ON e.target = target.id
             JOIN nodes caller ON e.source = caller.id
             WHERE target.file_path = CAST(?1 AS TEXT) AND caller.file_path != CAST(?1 AS TEXT)",
        )
        .ok()?;

    let mut symbols_stmt = conn
        .prepare(
            "SELECT id, kind, name, start_line, end_line, signature
             FROM nodes
             WHERE file_path = CAST(?1 AS TEXT)
               AND kind IN ('function', 'method', 'struct', 'trait', 'enum', 'interface', 'class')
             ORDER BY start_line ASC",
        )
        .ok()?;

    let mut callers_stmt = conn
        .prepare(
            "SELECT CAST(caller.file_path AS BLOB), caller.name, caller.kind, COALESCE(e.line, caller.start_line), caller.signature, caller.start_line, caller.end_line
             FROM edges e
             JOIN nodes caller ON e.source = caller.id
             WHERE e.target = ?1
               AND caller.file_path != CAST(?2 AS TEXT)
               AND e.kind IN ('calls', 'references', 'instantiates', 'implements')
             ORDER BY caller.file_path ASC, e.line ASC",
        )
        .ok()?;

    let mut callees_stmt = conn
        .prepare(
            "SELECT CAST(target.file_path AS BLOB), target.name, target.kind, COALESCE(e.line, target.start_line), target.signature, target.start_line, target.end_line
             FROM edges e
             JOIN nodes target ON e.target = target.id
             WHERE e.source = ?1
               AND target.file_path != CAST(?2 AS TEXT)
               AND e.kind IN ('calls', 'extends', 'implements')
               AND target.kind IN ('function', 'method', 'class', 'struct', 'interface', 'trait')
             ORDER BY target.file_path ASC, target.start_line ASC
             LIMIT 8",
        )
        .ok()?;

    for rf in &inventory.reviewable_files {
        let path = rf.path.as_str();
        let raw = decode_path(path);
        if let Ok((distinct_files, inbound_edges)) = fan_in_stmt.query_row([&raw], |row| {
            Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?))
        }) {
            if distinct_files > 0 {
                file_fan_in.push(CodegraphFileFanIn {
                    file_path: path.to_string(),
                    distinct_caller_files: distinct_files,
                    inbound_edges,
                    is_high_fan_in_hub: distinct_files >= 25,
                });
            }
        }

        let hunk_ranges = if mode == "scan" {
            vec![(1usize, usize::MAX)]
        } else {
            use std::os::unix::ffi::OsStrExt;
            let args = [
                "diff",
                "--unified=0",
                "--no-ext-diff",
                "--no-color",
                "--end-of-options",
                range_arg.as_deref().unwrap_or("HEAD"),
                "--",
            ]
            .map(OsStr::new);
            let mut args = args.to_vec();
            args.push(OsStr::from_bytes(&raw));
            let patch = git_bytes(project_root, &args).unwrap_or_default();
            let parsed = parse_unified_diff_new_line_ranges(&String::from_utf8_lossy(&patch));
            if parsed.is_empty() {
                vec![(1usize, usize::MAX)]
            } else {
                parsed
            }
        };

        let Ok(rows) = symbols_stmt.query_map([&raw], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, isize>(3)?.max(1) as usize,
                row.get::<_, isize>(4)?.max(1) as usize,
                row.get::<_, Option<String>>(5)?,
            ))
        }) else {
            continue;
        };

        let mut file_symbol_count = 0usize;
        for row in rows.flatten() {
            if file_symbol_count >= 12 {
                break;
            }
            let (node_id, kind, name, start_line, end_line, signature) = row;
            let overlaps = hunk_ranges
                .iter()
                .any(|(hs, he)| start_line <= *he && end_line >= *hs);
            if !overlaps {
                continue;
            }

            let mut total_external_callers = 0usize;
            let mut untouched_external_callers = 0usize;
            let mut sample_callers = Vec::new();
            let mut seen_callers = BTreeSet::new();

            if let Ok(caller_rows) = callers_stmt.query_map(rusqlite::params![node_id, raw], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, isize>(3)?.max(1) as usize,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, isize>(5)?.max(1) as usize,
                    r.get::<_, isize>(6)?.max(1) as usize,
                ))
            }) {
                for c in caller_rows.flatten() {
                    let (c_path, c_name, c_kind, c_line, c_sig, c_start, c_end) = c;
                    if raw_review_path_excluded(&c_path, excludes) {
                        continue;
                    }
                    let dedup_key = (c_path.clone(), c_name.clone(), c_line);
                    if !seen_callers.insert(dedup_key) {
                        continue;
                    }
                    total_external_callers += 1;
                    let is_untouched = !diff_files.contains(c_path.as_slice());
                    if is_untouched {
                        untouched_external_callers += 1;
                    }
                    if sample_callers.len() < 6 {
                        // Modified edges too when enabled. trace:STORY-4198 | ai:claude
                        let wanted = is_untouched || cross_batch;
                        let body_snippet = if wanted && sample_callers.len() < 3 {
                            slice_external_symbol_body(
                                project_root,
                                head_ref,
                                &c_path,
                                excludes,
                                c_start,
                                c_end,
                                70,
                            )
                        } else {
                            None
                        };
                        sample_callers.push(CodegraphCrossFileEdge {
                            file_path: encode_path(&c_path),
                            symbol_name: c_name,
                            symbol_kind: c_kind,
                            line: c_line,
                            signature: c_sig.map(|s| truncate_str(&s, 120)),
                            is_untouched_in_diff: is_untouched,
                            body_snippet,
                        });
                    }
                }
            }

            let mut sample_callees = Vec::new();
            let mut seen_callees = BTreeSet::new();
            if let Ok(callee_rows) = callees_stmt.query_map(rusqlite::params![node_id, raw], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, isize>(3)?.max(1) as usize,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, isize>(5)?.max(1) as usize,
                    r.get::<_, isize>(6)?.max(1) as usize,
                ))
            }) {
                for c in callee_rows.flatten() {
                    let (t_path, t_name, t_kind, t_line, t_sig, t_start, t_end) = c;
                    if raw_review_path_excluded(&t_path, excludes) {
                        continue;
                    }
                    let dedup_key = (t_path.clone(), t_name.clone());
                    if !seen_callees.insert(dedup_key) {
                        continue;
                    }
                    if sample_callees.len() < 5 {
                        let is_untouched = !diff_files.contains(t_path.as_slice());
                        let wanted = is_untouched || cross_batch; // trace:STORY-4198 | ai:claude
                        let body_snippet = if wanted && sample_callees.len() < 3 {
                            slice_external_symbol_body(
                                project_root,
                                head_ref,
                                &t_path,
                                excludes,
                                t_start,
                                t_end,
                                70,
                            )
                        } else {
                            None
                        };
                        sample_callees.push(CodegraphCrossFileEdge {
                            file_path: encode_path(&t_path),
                            symbol_name: t_name,
                            symbol_kind: t_kind,
                            line: t_line,
                            signature: t_sig.map(|s| truncate_str(&s, 120)),
                            is_untouched_in_diff: is_untouched,
                            body_snippet,
                        });
                    }
                }
            }

            total_untouched_external_callers += untouched_external_callers;
            touched_symbols.push(CodegraphTouchedSymbol {
                file_path: path.to_string(),
                name,
                kind,
                start_line,
                end_line,
                signature: signature.map(|s| truncate_str(&s, 120)),
                total_external_callers,
                untouched_external_callers,
                sample_callers,
                sample_callees,
            });
            file_symbol_count += 1;
        }
    }

    if file_fan_in.is_empty() && touched_symbols.is_empty() {
        return None;
    }

    Some(CodegraphReviewContext {
        index_path: ".codegraph/codegraph.db".to_string(),
        total_touched_symbols: touched_symbols.len(),
        total_untouched_external_callers,
        file_fan_in,
        touched_symbols,
    })
}

/// Touched symbols listed per sibling file under "Other Files Modified in This Change".
// trace:STORY-4198 | ai:claude
const MAX_TOUCHED_SYMBOLS_LISTED: usize = 6;

/// Up to `max` distinct declared names from a cached patch, in first-seen order: the hunk
/// header's context and `+`/`-` lines that declare a function, type or class. No git calls.
// trace:STORY-4198 | ai:claude
fn extract_patch_touched_symbols(patch: &str, max: usize) -> Vec<String> {
    const KEYWORDS: &str = "fn def function func class struct enum trait interface type";
    const MODIFIERS: &str = "pub crate export default async static public private protected \
        abstract final unsafe extern";
    let mut out: Vec<String> = Vec::new();
    for line in patch.lines() {
        if out.len() >= max {
            break;
        }
        let text = if line.starts_with("@@") {
            line.splitn(3, "@@").nth(2).unwrap_or("")
        } else if line.starts_with("+++") || line.starts_with("---") {
            continue;
        } else if let Some(rest) = line.strip_prefix(['+', '-']) {
            rest
        } else {
            continue;
        };
        let text = text.trim_start();
        if ["//", "#", "*", "/*"].iter().any(|c| text.starts_with(c)) {
            continue;
        }
        let tokens: Vec<&str> = text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
            .take(6)
            .collect();
        // The keyword leads the line, after declaration modifiers only: prose never matches.
        let is = |list: &str, t: &str| list.split(' ').any(|k| k == t);
        let Some(i) = tokens.iter().position(|t| !is(MODIFIERS, t)) else {
            continue;
        };
        let (Some(name), true) = (tokens.get(i + 1), is(KEYWORDS, tokens[i])) else {
            continue;
        };
        if !out.iter().any(|seen| seen == name) {
            out.push((*name).to_owned());
        }
    }
    out
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let clean = s.trim().replace('\n', " ");
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let mut out: String = clean.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Slice up to `max_lines` (`<= 4096` bytes) of an untouched external caller or callee symbol,
/// screening the path through `is_credential_path` and `classify_path_exclusion` and reading
/// through revision-pinned `read_file_at_revision` (`open_confined` in workspace mode).
// trace:STORY-3120 | ai:antigravity
fn slice_external_symbol_body(
    project_root: &Path,
    target_rev: Option<&str>,
    rel_path: &[u8],
    excludes: &[(&str, CompiledGlob)],
    start_line: usize,
    end_line: usize,
    max_lines: usize,
) -> Option<String> {
    const MAX_SLICE_BYTES: usize = 5120;
    // `rel_path` is raw CodeGraph text: encode it so the screened and the
    // opened name are the same bytes. trace:TASK-3869 | ai:claude
    let text =
        read_review_source(project_root, target_rev, &encode_path(rel_path), excludes).ok()??;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() || start_line == 0 || start_line > lines.len() {
        return None;
    }
    let s_idx = start_line - 1;
    let e_idx = end_line.max(start_line).min(lines.len()) - 1;
    let take_count = (e_idx - s_idx + 1).min(max_lines);
    let mut snippet = lines[s_idx..s_idx + take_count].join("\n");
    if e_idx - s_idx + 1 > max_lines {
        snippet.push_str("\n// ... (truncated)");
    }
    if snippet.len() > MAX_SLICE_BYTES {
        let cut = (0..=MAX_SLICE_BYTES)
            .rev()
            .find(|&i| snippet.is_char_boundary(i))
            .unwrap_or(0);
        snippet.truncate(cut);
    }
    if snippet.trim().is_empty() {
        None
    } else {
        Some(snippet)
    }
}

/// Discover and read up to 2 nearest package/dependency manifests (`<= 16 KB` each)
/// for a batch of reviewed files, screening each candidate path through `is_credential_path`
/// and `classify_path_exclusion` and reading via `read_file_at_revision`.
// trace:STORY-3120 | ai:antigravity
fn collect_batch_dependency_manifests(
    project_root: &Path,
    target_rev: Option<&str>,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(String, String)> {
    const MANIFEST_NAMES: &[&str] = &[
        "pyproject.toml",
        "requirements.txt",
        "package.json",
        "Cargo.toml",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ];
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut candidate_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    candidate_dirs.insert(PathBuf::new());
    for file in batch_files {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            candidate_dirs.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }

    let mut manifests = Vec::new();
    let mut seen_paths = BTreeSet::new();
    for dir in candidate_dirs {
        for &name in MANIFEST_NAMES {
            let rel = if dir.as_os_str().is_empty() {
                name.to_string()
            } else {
                format!("{}/{name}", dir.to_string_lossy())
            };
            if batch_set.contains(rel.as_str()) || !seen_paths.insert(rel.clone()) {
                continue;
            }
            if let Ok(Some(text)) = read_review_source(project_root, target_rev, &rel, excludes) {
                if text.len() <= 16_384 && !text.trim().is_empty() {
                    manifests.push((rel, text));
                }
            }
            if manifests.len() >= 2 {
                return manifests;
            }
        }
    }
    manifests
}

/// Discover lightweight repository coding/security guidelines (`AGENTS.md`, `CLAUDE.md`,
/// `.github/copilot-instructions.md`) nearest to the batch files (deepest directory first),
/// reading strictly from `trusted_base_rev` (never from the untrusted PR head or working tree).
/// When a file exceeds 6 KB, extract the security, validation, testing, and key conventions sections.
// trace:STORY-3120 | ai:antigravity
fn collect_batch_repo_guidelines(
    project_root: &Path,
    trusted_base_rev: Option<&str>,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(String, String)> {
    const GUIDELINE_NAMES: &[&str] = &["AGENTS.md", "CLAUDE.md", ".github/copilot-instructions.md"];
    let Some(base_rev) = trusted_base_rev else {
        // Fail closed when no trusted base revision exists: never read untrusted checkout guidance.
        return Vec::new();
    };
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut dir_set: BTreeSet<PathBuf> = BTreeSet::new();
    dir_set.insert(PathBuf::new());
    for file in batch_files {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            dir_set.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }
    // Nearest-directory lookup: deepest directory first, then deterministic path order.
    let mut candidate_dirs: Vec<PathBuf> = dir_set.into_iter().collect();
    candidate_dirs.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });

    let mut guidelines = Vec::new();
    let mut seen_paths = BTreeSet::new();
    for dir in candidate_dirs {
        for &name in GUIDELINE_NAMES {
            let rel = if dir.as_os_str().is_empty() {
                name.to_string()
            } else {
                format!("{}/{name}", dir.to_string_lossy().replace('\\', "/"))
            };
            if batch_set.contains(rel.as_str())
                || !seen_paths.insert(rel.clone())
                || aida_core::review_engine::is_credential_path(&rel)
                || aida_core::review_engine::classify_path_exclusion(&rel, excludes).is_some()
            {
                continue;
            }
            if let Ok(Some(text)) = read_file_at_revision_bounded(
                project_root,
                Some(base_rev),
                rel.as_bytes(),
                excludes,
                32_768,
            ) {
                if !text.trim().is_empty() {
                    let excerpt = extract_guideline_invariants(&text);
                    if !excerpt.trim().is_empty() {
                        guidelines.push((rel, excerpt));
                    }
                }
            }
            if !guidelines.is_empty() {
                return guidelines;
            }
        }
    }
    guidelines
}

/// Extract high-signal security, validation, convention, and testing sections from a
/// repository `AGENTS.md` / `CLAUDE.md` file, capped to 6 KB.
// trace:STORY-3120 | ai:antigravity
fn extract_guideline_invariants(text: &str) -> String {
    const MAX_EXCERPT_BYTES: usize = 6_144;
    if text.len() <= MAX_EXCERPT_BYTES {
        return text.to_string();
    }
    let priority_keywords = [
        "security",
        "convention",
        "validation",
        "testing",
        "error",
        "rule",
        "invariant",
        "guideline",
        "quality",
    ];
    let mut sections: Vec<(bool, String)> = Vec::new();
    let mut current_header = String::new();
    let mut current_body = String::new();
    for line in text.lines() {
        if line.starts_with("## ") || line.starts_with("### ") {
            if !current_header.is_empty() || !current_body.trim().is_empty() {
                let lower = current_header.to_ascii_lowercase();
                let is_priority = priority_keywords.iter().any(|k| lower.contains(k));
                sections.push((
                    is_priority,
                    format!("{current_header}\n{}", current_body.trim_end()),
                ));
            }
            current_header = line.to_string();
            current_body.clear();
        } else {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }
    if !current_header.is_empty() || !current_body.trim().is_empty() {
        let lower = current_header.to_ascii_lowercase();
        let is_priority = priority_keywords.iter().any(|k| lower.contains(k));
        sections.push((
            is_priority,
            format!("{current_header}\n{}", current_body.trim_end()),
        ));
    }
    let mut out = String::new();
    for (prio, sec) in sections.iter().filter(|(p, _)| *p) {
        let _ = prio;
        if out.len() + sec.len() + 2 <= MAX_EXCERPT_BYTES {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(sec);
        }
    }
    for (prio, sec) in sections.iter().filter(|(p, _)| !*p) {
        let _ = prio;
        if out.len() + sec.len() + 2 <= MAX_EXCERPT_BYTES {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(sec);
        }
    }
    if out.is_empty() {
        text.chars().take(MAX_EXCERPT_BYTES).collect()
    } else {
        out
    }
}

/// When a batch modifies or adds test files (`*test*`, `*spec*`), discover sibling test
/// runner index / entrypoint files (such as `tests/index.ts`, `tests/index.js`, or
/// `scripts/test.ts`) so the reviewer can detect unregistered test modules.
// trace:STORY-3120 | ai:antigravity
fn collect_batch_test_entrypoints(
    project_root: &Path,
    target_rev: Option<&str>,
    batch_files: &[String],
    excludes: &[(&str, CompiledGlob)],
) -> Vec<(String, String)> {
    let has_test_file = batch_files.iter().any(|f| {
        let lower = f.to_ascii_lowercase();
        lower.contains("test") || lower.contains("spec")
    });
    if !has_test_file {
        return Vec::new();
    }
    const TEST_ENTRYPOINT_SUFFIXES: &[&str] = &[
        "tests/index.ts",
        "tests/index.js",
        "test/index.ts",
        "test/index.js",
        "__tests__/index.ts",
        "scripts/test.ts",
        "scripts/test.js",
    ];
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    let mut candidate_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    candidate_dirs.insert(PathBuf::new());
    for file in batch_files {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            candidate_dirs.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }

    let mut entrypoints = Vec::new();
    let mut seen_paths = BTreeSet::new();
    for dir in candidate_dirs {
        for &suffix in TEST_ENTRYPOINT_SUFFIXES {
            let rel = if dir.as_os_str().is_empty() {
                suffix.to_string()
            } else {
                format!("{}/{suffix}", dir.to_string_lossy().replace('\\', "/"))
            };
            if batch_set.contains(rel.as_str())
                || !seen_paths.insert(rel.clone())
                || aida_core::review_engine::is_credential_path(&rel)
                || aida_core::review_engine::classify_path_exclusion(&rel, excludes).is_some()
            {
                continue;
            }
            if let Ok(Some(text)) =
                read_file_at_revision(project_root, target_rev, rel.as_bytes(), excludes)
            {
                if text.len() <= 12_288 && !text.trim().is_empty() {
                    entrypoints.push((rel, text));
                }
            }
            if entrypoints.len() >= 2 {
                return entrypoints;
            }
        }
    }
    entrypoints
}

/// Extract HTTP route/endpoint path prefixes from `batch_diff_prompt` (e.g. `"/admin/audit/"`
/// or `"/api/v1/"`) and attach up to 3 matching 30-line handler/caller slices from other
/// changed files in `content_cache` outside `batch_files`.
// trace:STORY-3120 | ai:antigravity
fn collect_cross_batch_route_matches(
    batch_diff_prompt: &str,
    batch_files: &[String],
    content_cache: &BTreeMap<String, String>,
) -> Vec<(String, String, usize, String)> {
    let batch_set: BTreeSet<&str> = batch_files.iter().map(String::as_str).collect();
    if content_cache.len() <= batch_set.len() {
        return Vec::new();
    }
    let mut routes = BTreeSet::new();
    for line in batch_diff_prompt.lines() {
        if !line.starts_with('+') && !line.starts_with('-') {
            continue;
        }
        for delim in ['"', '\'', '`'] {
            let mut rest = line;
            while let Some(idx) = rest.find(delim) {
                let after = &rest[idx + 1..];
                let Some(end) = after.find(delim) else { break };
                let token = &after[..end];
                if token.starts_with('/')
                    && !token.starts_with("//")
                    && token.len() >= 6
                    && token.len() <= 80
                    && token[1..].contains('/')
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "/_-.:{}$".contains(c))
                {
                    let prefix = token
                        .split(['{', '$', ':'])
                        .next()
                        .unwrap_or(token)
                        .trim_end_matches('/');
                    if prefix.len() >= 6 && prefix[1..].contains('/') {
                        routes.insert(prefix.to_string());
                    }
                }
                rest = &after[end + 1..];
            }
        }
    }
    if routes.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (other_path, other_body) in content_cache {
        if batch_set.contains(other_path.as_str()) {
            continue;
        }
        let lines: Vec<&str> = other_body.lines().collect();
        for route in &routes {
            if let Some(hit_idx) = lines.iter().position(|l| l.contains(route.as_str())) {
                let start = hit_idx.saturating_sub(5);
                let end = (hit_idx + 25).min(lines.len());
                let snippet = lines[start..end].join("\n");
                matches.push((route.clone(), other_path.clone(), start + 1, snippet));
                if matches.len() >= 3 {
                    return matches;
                }
            }
        }
    }
    matches
}

// trace:BUG-2960 | ai:codex
#[cfg(test)]
mod comment_budget_tests;

// trace:TASK-3862 | ai:codex
// trace:STORY-4150 | ai:codex
#[cfg(test)]
mod tests;

// trace:BUG-2960 | ai:codex
#[cfg(test)]
#[test]
fn bug_2960_no_verdict_only_leaves_its_batch_unchallenged() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (root, runner) = (temp.path().join("repo"), temp.path().join("runner"));
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let extra = [("AIDA_REVIEW_RUNNER_CMD", runner.to_str())];
    let _guard = crate::test_env::AmbientGuard::hermetic_and(&root, None, &extra);
    let store = Storage::new(root.join("requirements.yaml"));
    git_text(&root, &["init", "-q"]).unwrap();
    std::fs::write(
        root.join(".aida/review-rules.toml"),
        "max_files_per_batch = 1\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    for value in [0, 1] {
        for file in ["a", "b", "c", "d"] {
            std::fs::write(
                root.join(format!("src/{file}.rs")),
                format!("fn {file}() -> u8 {{ {value} }}\n"),
            )
            .unwrap();
        }
        git_text(&root, &["add", "-A"]).unwrap();
        crate::test_git::commit_fixture(&root);
    }
    let calls = temp.path().join("challenges");
    crate::test_exec::write_executable(
        &runner,
        &format!(
            r#"#!/bin/sh
prompt=$(sed 's/File: `src\//File: `/g')
case "$AIDA_REVIEW_PASS:$prompt" in
  finder:*'Target Sibling File(s) to Check'*)
    echo '{{"findings":[{{"path":"src/d.rs","severity":"low","category":"bug","message":"sibling finding"}}],"files":[]}}'
    exit;;
  *'Target Sibling File(s) to Check'*) f=followup;;
  *'File: `a.rs`'*) f=a.rs;;
  *'File: `b.rs`'*) f=b.rs;;
  *'File: `c.rs`'*) f=c.rs;;
  *'File: `d.rs`'*) f=d.rs;;
  *) exit 1;;
esac
if [ "$AIDA_REVIEW_PASS" = challenger ]; then
    printf '%s\n' "$f" >> '{}'
    if [ "$f" = b.rs ]; then
        printf 'No verdict\n'
    else
        printf '%s\n' '{{"verdicts":[{{"index":0,"verdict":"reproduced"}}]}}'
    fi
else
    printf '{{"findings":[{{"path":"src/%s","severity":"high","category":"bug","message":"finding %s"}}],"files":[{{"path":"src/%s","status":"reviewed"}}]}}\n' "$f" "$f" "$f"
fi
"#,
            calls.display(),
        ),
    );
    let args = ReviewPrepareArgs {
        from: Some(
            git_text(&root, &["rev-parse", "HEAD~1"])
                .unwrap()
                .trim()
                .into(),
        ),
        run_review: true,
        adversarial: true,
        follow_up: true,
        // Dual Finder dispatches in pairs, so batches 3 and 4 are in the next wave.
        second_finder: Some("claude".into()),
        json: true,
        write: Some("out.json".into()),
        ..Default::default()
    };
    let err = handle_review_prepare(&args, &store).unwrap_err();
    assert_eq!(crate::exit_code_for_error(&err), 4, "{err:#}");
    let calls = std::fs::read_to_string(&calls).unwrap();
    let mut calls: Vec<_> = calls.lines().collect();
    calls.sort_unstable();
    assert_eq!(calls, ["a.rs", "b.rs", "b.rs", "c.rs", "d.rs", "followup"]);

    let report = std::fs::read_to_string(root.join("out.json")).unwrap();
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    let adv = &report["adversarial"];
    let unchallenged = adv["unchallenged"].as_array().unwrap();
    assert_eq!(unchallenged.len(), 1);
    assert_eq!(unchallenged[0]["path"], "src/b.rs");
    assert!(adv["challenger_unavailable"]
        .as_str()
        .unwrap()
        .contains("challenge batch 2"));
}
