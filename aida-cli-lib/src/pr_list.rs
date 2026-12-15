use crate::forge::ForgeKind::{GitHub, GitLab, None as PureGit};
use crate::pr_state::{cached_batch, display_rows, print_batch, PrDisplay};
use crate::{find_main_worktree_root, forge, list_leases};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// A person is waiting for this list, so the forge gets longer than in `aida pr state`.
// trace:BUG-2873 | ai:claude
const LIST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize, Deserialize)]
pub struct PrListEntry {
    /// Spec the PR maps to; `None` (JSON `null`) when no title, branch,
    /// body or lease reference was found.
    pub spec_id: Option<String>,
    /// Where `spec_id` came from: `title`, `branch`, `body`, `lease`, or
    /// `none`.
    // trace:BUG-1927 | ai:claude
    pub mapping_source: String,
    pub pr_number: u64,
    pub url: String,
    pub branch: String,
    pub title: String,
    pub status: String,
    pub ci: String,
    pub rebase_needed: bool,
    pub updated_at: String,
    #[serde(default)]
    pub(crate) protection: PrDisplay,
}

/// List open PRs/MRs. Every open PR gets a row; `mapped_only` restores the
/// old behaviour of dropping PRs that map to no spec.
// trace:BUG-1927 | ai:claude
pub(crate) fn pr_list_handler(json: bool, mapped_only: bool) -> Result<()> {
    let project_root = find_main_worktree_root()?;
    let lease_scopes: Vec<(String, String)> = list_leases(&project_root)
        .into_iter()
        .map(|l| (l.branch, l.scope))
        .collect();

    let origin = forge::pr_display_origin(&project_root);
    let origin = origin.as_deref();
    // trace:BUG-2873 | ai:codex
    let (entries, source) = match forge::peek_forge_kind(&project_root) {
        GitHub => pr_list_github(&project_root, &lease_scopes, LIST_TIMEOUT, origin)?,
        GitLab => pr_list_gitlab(&project_root, &lease_scopes, LIST_TIMEOUT, origin)?,
        PureGit => {
            anyhow::bail!("pure-git has no PR concept — `aida list pr` requires GitHub or GitLab")
        }
    };
    let reason = source["reason"].as_str().unwrap_or_default();
    if source["kind"] == "unavailable" && reason.ends_with(INCOMPLETE_LIST) {
        anyhow::bail!("{reason}");
    }
    let entries = filter_mapped(entries, mapped_only);

    print_batch(&source, &entries, json)?;
    if json || source["kind"] == "unavailable" {
        return Ok(());
    }
    if entries.is_empty() {
        if mapped_only {
            println!("No open PRs with mapped specs found.");
        } else {
            println!("No open PRs found.");
        }
        return Ok(());
    }

    for line in render_table(&entries, true) {
        println!("{line}");
    }

    Ok(())
}

/// Minimum width of the CI column; it widens to the longest label present.
const CI_COLUMN_MIN_WIDTH: usize = 12;

/// Left-align `s` in a cell of `width` terminal columns. Pads by display
/// width (not bytes) so a non-ASCII label keeps the following columns aligned;
/// a label wider than `width` is returned unpadded.
// trace:BUG-1970 | ai:claude
fn pad_display(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let w = UnicodeWidthStr::width(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(w)))
}

/// Render the human `aida pr list` table (header + one line per entry).
/// The CI column is sized to its widest label so "Passing (N informational
/// red)" never pushes the later columns out of alignment. `paint` applies
/// colour; tests pass `false` to inspect the plain layout.
// trace:BUG-1970 | ai:claude
fn render_table(entries: &[PrListEntry], paint: bool) -> Vec<String> {
    use colored::{ColoredString, Colorize};
    use unicode_width::UnicodeWidthStr;

    let ci_width = entries
        .iter()
        .map(|e| UnicodeWidthStr::width(e.ci.as_str()))
        .chain(std::iter::once(CI_COLUMN_MIN_WIDTH))
        .max()
        .unwrap_or(CI_COLUMN_MIN_WIDTH);
    let paint_with = |s: String, f: fn(&str) -> ColoredString| -> String {
        if paint {
            f(&s).to_string()
        } else {
            s
        }
    };

    let mut lines = Vec::with_capacity(entries.len() + 1);
    lines.push(format!(
        "{} {} {} {} {} {} {}",
        paint_with(format!("{:<18}", "Spec ID"), |s| s.bold()),
        paint_with(format!("{:<8}", "PR"), |s| s.bold()),
        paint_with(format!("{:<12}", "Status"), |s| s.bold()),
        paint_with(pad_display("CI", ci_width), |s| s.bold()),
        paint_with(format!("{:<15}", "Rebase Needed?"), |s| s.bold()),
        paint_with(format!("{:<10}", "Updated"), |s| s.bold()),
        paint_with("Title | Protection evidence".to_string(), |s| s.bold()),
    ));

    for e in entries {
        let rebase_str = if e.rebase_needed {
            paint_with(format!("{:<15}", "Yes"), |s| s.red())
        } else {
            paint_with(format!("{:<15}", "No"), |s| s.green())
        };
        let ci_cell = pad_display(&e.ci, ci_width);
        let ci_str = match e.ci.as_str() {
            // trace:BUG-1935 | ai:claude — "Passing (N informational red)" is still green.
            ci if ci == "SUCCESS" || ci.starts_with("Passing") => {
                paint_with(ci_cell, |s| s.green())
            }
            "Failing" | "FAILURE" => paint_with(ci_cell, |s| s.red()),
            "Pending" | "PENDING" | "IN_PROGRESS" => paint_with(ci_cell, |s| s.yellow()),
            _ => ci_cell,
        };
        lines.push(format!(
            "{} {} {} {} {} {} {} | {}",
            paint_with(format!("{:<18}", spec_column(e)), |s| s.bold()),
            format!("{:<8}", format!("#{}", e.pr_number)),
            format!("{:<12}", e.status),
            ci_str,
            rebase_str,
            format!("{:<10}", e.updated_at),
            e.title,
            e.protection.human(),
        ));
    }
    lines
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GhPr {
    number: u64,
    url: String,
    head_ref_name: String,
    title: String,
    #[serde(default)]
    body: String,
    mergeable: String,
    review_decision: String,
    updated_at: String,
    status_check_rollup: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    labels: Vec<serde_json::Value>,
}

/// Run one forge read and say why it failed, without echoing the tool's own text.
// trace:BUG-2873 | ai:claude
fn list_output(cmd: std::process::Command, limit: Duration) -> Result<std::process::Output> {
    use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
    let cli = cmd.get_program().to_string_lossy().into_owned();
    const CAP: u64 = 8 * 1024 * 1024;
    let out = match command_output_with_timeout_capped(cmd, limit, CAP) {
        BoundedCommandOutput::Completed(out) => out,
        BoundedCommandOutput::TimedOut => {
            anyhow::bail!("no answer within {}s; try again", limit.as_secs_f32())
        }
        BoundedCommandOutput::SpawnFailed => {
            anyhow::bail!("could not start `{cli}`; check that it is installed")
        }
    };
    let size = out.stdout.len().max(out.stderr.len()) as u64;
    anyhow::ensure!(size <= CAP, "{UNUSABLE_LIST}");
    if out.status.success() {
        return Ok(out);
    }
    // external-prose-classifier: pr_list::list_output
    let text = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    let has = |markers: &[&str]| markers.iter().any(|marker| text.contains(marker));
    if has(&["rate limit", "http 429"]) {
        anyhow::bail!("rate limit reached; wait for it to reset, then try again");
    }
    if out.status.code() == Some(4) || has(&["http 401", "bad credentials", "auth login"]) {
        anyhow::bail!("not signed in; run `{cli} auth login`");
    }
    anyhow::bail!(
        "`{cli}` failed ({}); run `{cli} auth status` to check it",
        out.status
    )
}

// trace:BUG-2873 | ai:codex
const UNUSABLE_LIST: &str = "unusable forge list response; try again";
const INCOMPLETE_LIST: &str = "incomplete forge list response; try again";

fn list_json<T: serde::de::DeserializeOwned>(out: &std::process::Output) -> Result<Vec<Value>> {
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).context(UNUSABLE_LIST)?;
    anyhow::ensure!(
        rows.iter().all(|row| T::deserialize(row).is_ok()),
        "{INCOMPLETE_LIST}"
    );
    Ok(rows)
}

fn pr_list_github(
    project_root: &std::path::Path,
    lease_scopes: &[(String, String)],
    limit: Duration,
    origin: Option<&str>,
) -> Result<(Vec<PrListEntry>, Value)> {
    let output = |cmd, limit| {
        let out = list_output(cmd, limit)?;
        anyhow::ensure!(list_json::<GhPr>(&out)?.len() <= 1000, "{UNUSABLE_LIST}");
        Ok(out)
    };
    let (rows, mut source) =
        crate::pr_state::github_batch(project_root, limit, output, origin, true);
    if rows.len() == 1000 {
        source["description"] = "live: there may be more PRs".into();
    }
    let mut display = display_rows(project_root, &rows, true);
    let prs = serde_json::from_value(rows.into())?;
    let ci_cfg = crate::ci_gate::read_ci_gate_config(project_root); // trace:BUG-1935 | ai:claude
    let mut entries = github_entries(prs, lease_scopes, &ci_cfg);
    for entry in &mut entries {
        entry.protection = display.remove(&entry.pr_number).unwrap_or_default();
    }
    Ok((entries, source))
}

/// Build exactly one row per PR: every mapped spec ID comma-joined, or a
/// single unmapped row. CI is classified against the `[ci]` informational
/// allow-list.
// trace:BUG-1927 | ai:claude
// trace:BUG-1935 | ai:claude
fn github_entries(
    prs: Vec<GhPr>,
    lease_scopes: &[(String, String)],
    ci_cfg: &crate::ci_gate::CiGateConfig,
) -> Vec<PrListEntry> {
    let mut entries = Vec::new();

    for pr in prs {
        let (specs, source) = map_pr_specs(&pr.title, &pr.head_ref_name, &pr.body, lease_scopes);
        let status = if pr.review_decision.is_empty() {
            "Open".to_string()
        } else {
            pr.review_decision.clone()
        };
        let rebase_needed = pr.mergeable == "CONFLICTING" || pr.mergeable == "UNKNOWN"; // GH often says UNKNOWN if it hasn't checked recently, but CONFLICTING is the main one. We can also check if behind? gh pr list doesn't give behind count easily without fields that cause n+1. We'll stick to CONFLICTING.

        // trace:BUG-2492 | ai:codex — confirm the hold before tolerating pending.
        let has_label = |name| pr.labels.iter().any(|label| label["name"] == name);
        let held = has_label("aida:merge-hold")
            || (has_label("aida:merge-hold-recorded") && !has_label("aida:merge-hold-cleared"));
        // trace:BUG-1935 | ai:claude
        let ci_status = match &pr.status_check_rollup {
            Some(rollup) if held => github_rollup_ci_status_for(rollup, ci_cfg, true),
            Some(rollup) => github_rollup_ci_status(rollup, ci_cfg),
            None => "Unknown".to_string(),
        };

        for spec_id in row_spec_ids(specs) {
            entries.push(PrListEntry {
                spec_id,
                mapping_source: source.as_str().to_string(),
                pr_number: pr.number,
                url: pr.url.clone(),
                branch: pr.head_ref_name.clone(),
                title: pr.title.clone(),
                status: status.clone(),
                ci: ci_status.clone(),
                rebase_needed,
                updated_at: parse_and_format_date(&pr.updated_at),
                protection: PrDisplay::default(),
            });
        }
    }

    collapse_by_pr(entries) // trace:BUG-1935 | ai:claude
}

fn pr_list_gitlab(
    project_root: &std::path::Path,
    lease_scopes: &[(String, String)],
    limit: Duration,
    origin: Option<&str>,
) -> Result<(Vec<PrListEntry>, Value)> {
    let mut cmd = std::process::Command::new("glab");
    cmd.current_dir(project_root).args([
        "api",
        "-X",
        "GET",
        "projects/:id/merge_requests?state=opened",
    ]);

    #[derive(Deserialize)]
    struct GlabMr {
        iid: u64,
        web_url: String,
        source_branch: String,
        title: String,
        #[serde(default)]
        description: Option<String>,
        merge_status: String,
        updated_at: String,
        head_pipeline: Option<serde_json::Value>,
    }

    let (rows, source) = cached_batch::<GlabMr>(project_root, "gitlab", origin, || {
        list_output(cmd, limit).and_then(|out| list_json::<GlabMr>(&out))
    });
    let display = display_rows(project_root, &rows, false);
    let mrs: Vec<GlabMr> = serde_json::from_value(rows.into())?;
    let mut entries = Vec::new();

    for mr in mrs {
        // trace:BUG-1927 | ai:claude
        let (specs, source) = map_pr_specs(
            &mr.title,
            &mr.source_branch,
            mr.description.as_deref().unwrap_or(""),
            lease_scopes,
        );
        let rebase_needed = mr.merge_status != "can_be_merged";

        let mut ci_status = "None".to_string();
        if let Some(pipeline) = &mr.head_pipeline {
            if let Some(status) = pipeline.get("status").and_then(|s| s.as_str()) {
                ci_status = match status {
                    "success" => "Passing".to_string(),
                    "failed" => "Failing".to_string(),
                    "running" | "pending" | "created" => "Pending".to_string(),
                    _ => "Unknown".to_string(),
                };
            }
        }

        for spec_id in row_spec_ids(specs) {
            entries.push(PrListEntry {
                spec_id,
                mapping_source: source.as_str().to_string(),
                pr_number: mr.iid,
                url: mr.web_url.clone(),
                branch: mr.source_branch.clone(),
                title: mr.title.clone(),
                status: "Open".to_string(), // Could fetch approvals but that's N+1 calls
                ci: ci_status.clone(),
                rebase_needed,
                updated_at: parse_and_format_date(&mr.updated_at),
                protection: display.get(&mr.iid).cloned().unwrap_or_default(),
            });
        }
    }

    Ok((collapse_by_pr(entries), source)) // trace:BUG-1935 | ai:claude
}

/// BUG-1935: classify a GitHub `statusCheckRollup` through the same
/// informational-aware matcher `aida pr ship` uses. Branch-protection required
/// checks are not fetched here (one extra call per PR), so with an empty
/// required set the `[ci]` informational allow-list alone decides: "Failing"
/// means some red check is NOT on that allow-list, whether or not branch
/// protection actually requires it.
// trace:BUG-1935 | ai:claude
pub(crate) fn github_rollup_ci_status(
    rollup: &[serde_json::Value],
    cfg: &crate::ci_gate::CiGateConfig,
) -> String {
    github_rollup_ci_status_for(rollup, cfg, false)
}

/// [`github_rollup_ci_status`] for a PR whose merge-hold state is known:
/// with `held`, a pending or legacy red `merge-hold-gate` check is the hold (owned by the hold
/// clear), not a CI failure — the way `aida pr ship` classifies it.
// trace:STORY-1887 | ai:claude
pub(crate) fn github_rollup_ci_status_for(
    rollup: &[serde_json::Value],
    cfg: &crate::ci_gate::CiGateConfig,
    held: bool,
) -> String {
    if rollup.is_empty() {
        return "None".to_string();
    }
    let rows: Vec<crate::ci_gate::CheckRow> = rollup.iter().map(rollup_check_row).collect();
    // trace:BUG-2492 | ai:codex — the listing has no release authority.
    // Ship refuses an unconfirmed pending hold; here a transient label
    // inspection remains Pending rather than claiming an actual CI failure.
    let unconfirmed_pending_hold = |row: &crate::ci_gate::CheckRow| {
        !held
            && row.bucket == "pending"
            && crate::ci_gate::check_name_eq(&row.name, crate::ci_gate::HOLD_GATE_CHECK)
    };
    let inspecting_hold = rows.iter().any(unconfirmed_pending_hold);
    let classified_rows: Vec<_> = rows
        .into_iter()
        .filter(|row| !unconfirmed_pending_hold(row))
        .collect();
    let refined = crate::ci_gate::classify_red(&classified_rows, &[], cfg, false, held);
    if refined.is_real() {
        "Failing".to_string()
    } else if refined.has_pending() || inspecting_hold {
        "Pending".to_string()
    } else if refined.ignored_informational.is_empty() {
        "Passing".to_string()
    } else {
        format!(
            "Passing ({} informational red)",
            refined.ignored_informational.len()
        )
    }
}

/// Map one rollup entry (a `CheckRun` or a commit `StatusContext`) onto the
/// `gh pr checks` bucket vocabulary `ci_gate` classifies. Only the outcomes the
/// listing always treated as red are red; a cancelled run is not.
// trace:BUG-1935 | ai:claude
fn rollup_check_row(check: &serde_json::Value) -> crate::ci_gate::CheckRow {
    let field = |key: &str| {
        check
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let name = if check.get("context").is_some() {
        field("context")
    } else {
        field("name")
    };
    let status = field("status");
    let conclusion = field("conclusion");
    let state = field("state");
    let bucket = if matches!(
        conclusion.as_str(),
        "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
    ) || matches!(state.as_str(), "FAILURE" | "ERROR")
    {
        "fail"
    } else if matches!(
        status.as_str(),
        "IN_PROGRESS" | "QUEUED" | "PENDING" | "WAITING" | "REQUESTED"
    ) || matches!(state.as_str(), "PENDING" | "EXPECTED")
    {
        "pending"
    } else {
        "pass"
    };
    crate::ci_gate::CheckRow {
        name,
        workflow: field("workflowName"),
        bucket: bucket.to_string(),
        run_id: None,
        job_id: None,
    }
}

/// BUG-1935: one row per PR. A PR whose title names several specs used to be
/// listed once per spec; merge rows sharing a PR number, joining the spec IDs
/// with `,` in first-seen order (unmapped `None` IDs are skipped, so a PR
/// stays `None` only when no row carried an ID).
// trace:BUG-1935 | ai:claude
fn collapse_by_pr(entries: Vec<PrListEntry>) -> Vec<PrListEntry> {
    let mut out: Vec<PrListEntry> = Vec::new();
    for entry in entries {
        match out.iter_mut().find(|e| e.pr_number == entry.pr_number) {
            Some(existing) => {
                let Some(id) = entry.spec_id else {
                    continue;
                };
                match &mut existing.spec_id {
                    None => existing.spec_id = Some(id),
                    Some(joined) => {
                        if !joined.split(',').any(|s| s == id) {
                            joined.push(',');
                            joined.push_str(&id);
                        }
                    }
                }
            }
            None => out.push(entry),
        }
    }
    out
}

fn extract_specs(title: &str, branch: &str) -> Vec<String> {
    // Regex or simple parsing. In AIDA, specs are usually like (TASK-123) or branch is pr-123-TASK-123 etc.
    // Let's use a simple regex via regex crate if available, or just string matching.
    let mut specs = Vec::new();
    let re = regex::Regex::new(r"(?i)\b([A-Z]+-\d+)\b").unwrap();

    // Check title trailer usually `(TASK-123 BUG-456)`
    for cap in re.captures_iter(title) {
        let s = cap[1].to_uppercase();
        if !specs.contains(&s) {
            specs.push(s);
        }
    }

    if specs.is_empty() {
        for cap in re.captures_iter(branch) {
            let s = cap[1].to_uppercase();
            if !specs.contains(&s) {
                specs.push(s);
            }
        }
    }
    specs
}

/// Where a PR's spec mapping came from, in lookup order.
// trace:BUG-1927 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MappingSource {
    Title,
    Branch,
    Body,
    Lease,
    None,
}

impl MappingSource {
    fn as_str(self) -> &'static str {
        match self {
            MappingSource::Title => "title",
            MappingSource::Branch => "branch",
            MappingSource::Body => "body",
            MappingSource::Lease => "lease",
            MappingSource::None => "none",
        }
    }
}

/// Map a PR to its spec IDs: title, then branch (every ID found), then the
/// first ID named in the body, then the scope of a lease riding the PR's
/// branch. An empty list with `MappingSource::None` means "unmapped" — the
/// PR still gets a row.
// trace:BUG-1927 | ai:claude
fn map_pr_specs(
    title: &str,
    branch: &str,
    body: &str,
    lease_scopes: &[(String, String)],
) -> (Vec<String>, MappingSource) {
    let from_title = extract_specs(title, "");
    if !from_title.is_empty() {
        return (from_title, MappingSource::Title);
    }
    let from_branch = extract_specs("", branch);
    if !from_branch.is_empty() {
        return (from_branch, MappingSource::Branch);
    }
    if let Some(id) = first_strict_spec_id(body) {
        return (vec![id], MappingSource::Body);
    }
    let lease_id = lease_scopes
        .iter()
        .filter(|(lease_branch, _)| !branch.is_empty() && lease_branch == branch)
        .find_map(|(_, scope)| first_strict_spec_id(scope));
    if let Some(id) = lease_id {
        return (vec![id], MappingSource::Lease);
    }
    (Vec::new(), MappingSource::None)
}

/// First uppercase spec-shaped ID in free text (PR body, lease scope).
/// Case-sensitive so prose like "utf-8" never maps, and forge refs or
/// common non-spec tokens are skipped.
// trace:BUG-1927 | ai:claude
fn first_strict_spec_id(text: &str) -> Option<String> {
    let re =
        regex::Regex::new(r"\b([A-Z][A-Z0-9]*(?:-[A-Z0-9]+)*-\d+)\b").expect("valid spec id regex");
    let found = re
        .captures_iter(text)
        .map(|cap| cap[1].to_string())
        .find(|id| {
            let prefix = id.split('-').next().unwrap_or("");
            !matches!(
                prefix,
                "PR" | "MR" | "GH" | "GL" | "UTF" | "SHA" | "ISO" | "RFC" | "CVE"
            )
        });
    found
}

/// One `Some(id)` per mapped spec, or a single `None` for an unmapped PR.
// trace:BUG-1927 | ai:claude
fn row_spec_ids(specs: Vec<String>) -> Vec<Option<String>> {
    if specs.is_empty() {
        vec![None]
    } else {
        specs.into_iter().map(Some).collect()
    }
}

/// `--mapped-only` drops the rows that map to no spec.
// trace:BUG-1927 | ai:claude
fn filter_mapped(entries: Vec<PrListEntry>, mapped_only: bool) -> Vec<PrListEntry> {
    if mapped_only {
        entries
            .into_iter()
            .filter(|e| e.spec_id.is_some())
            .collect()
    } else {
        entries
    }
}

/// Spec ID column text: `—` when unmapped, `body:ID` / `lease:ID` when the
/// mapping came from a secondary source, the bare ID otherwise.
// trace:BUG-1927 | ai:claude
fn spec_column(e: &PrListEntry) -> String {
    match (&e.spec_id, e.mapping_source.as_str()) {
        (None, _) => "—".to_string(),
        (Some(id), "body" | "lease") => format!("{}:{}", e.mapping_source, id),
        (Some(id), _) => id.clone(),
    }
}

fn parse_and_format_date(iso: &str) -> String {
    if let Ok(dt) = DateTime::parse_from_rfc3339(iso) {
        let now = Utc::now();
        let diff = now.signed_duration_since(dt.with_timezone(&Utc));
        if diff.num_days() > 0 {
            format!("{}d ago", diff.num_days())
        } else if diff.num_hours() > 0 {
            format!("{}h ago", diff.num_hours())
        } else {
            format!("{}m ago", diff.num_minutes())
        }
    } else {
        iso.to_string()
    }
}

#[cfg(test)]
mod tests {
    // trace:BUG-1927 | ai:claude
    // trace:BUG-1935 | ai:claude
    use super::*;
    use crate::ci_gate::CiGateConfig;

    fn gh_prs(json: &str) -> Vec<GhPr> {
        serde_json::from_str(json).expect("valid gh pr list fixture")
    }

    fn gh_pr_json(number: u64, title: &str, branch: &str, body: &str) -> String {
        serde_json::json!({
            "number": number,
            "url": format!("https://github.com/o/r/pull/{number}"),
            "headRefName": branch,
            "title": title,
            "body": body,
            "mergeable": "CONFLICTING",
            "mergeStateStatus": "DIRTY", "state": "OPEN",
            "headRefOid": "a".repeat(40), "baseRefOid": "b".repeat(40), "labels": [],
            "reviewDecision": "",
            "updatedAt": "2026-10-10T00:00:00Z",
            "statusCheckRollup": [
                {"conclusion": "FAILURE", "status": "COMPLETED"}
            ]
        })
        .to_string()
    }

    // trace:BUG-2873 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_2873_list_waits_longer_and_labels_the_last_known_list() {
        if let Some(out) = crate::test_env::run_path_isolated_test_output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains(r#""pr_number": 7"#), "{stdout}");
            assert!(stdout.contains(r#""number": 8"#), "{stdout}");
            assert!(stdout.contains(r#""pr_number": 9"#), "{stdout}");
            let seen = |needle| stdout.matches(needle).count();
            assert_eq!(seen(r#""protected": true"#), 2);
            assert_eq!(seen("PR #42 (owner: train ("), 4);
            assert_eq!(seen("s old (live read failed:"), 2);
            return;
        }
        assert_eq!(LIST_TIMEOUT, Duration::from_secs(10));
        assert_eq!(crate::pr_state::STATE_TIMEOUT, Duration::from_secs(2));
        let tmp = tempfile::tempdir().unwrap();
        let (root, bin) = (tmp.path().join("repo"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        crate::test_exec::write_executable(&bin.join("gh"), "#!/bin/sh\n. \"$0.sh\"\n");
        let _path = crate::test_env::EnvVarGuard::prepend_path(&bin);
        let git = |args: &str| {
            let mut cmd = std::process::Command::new("git");
            let status = cmd.current_dir(&root).args(args.split(' ')).status();
            assert!(status.unwrap().success(), "{args}");
        };
        std::fs::create_dir(&root).unwrap();
        git("init -q");
        git("remote add origin https://github.com/O/R.git");
        let list = |script: &str, millis| {
            std::fs::write(bin.join("gh.sh"), script).unwrap();
            let origin = forge::pr_display_origin(&root);
            let (rows, source) =
                pr_list_github(&root, &[], Duration::from_millis(millis), origin.as_deref())
                    .unwrap();
            (rows.len(), source)
        };
        let why = |script: &str| list(script, 5000).1["description"].to_string();
        // Nothing cached yet: each failure says what it was and what to do.
        let (rows, source) = list("exec sleep 30", 300);
        assert_eq!((rows, &source["kind"]), (0, &"unavailable".into()));
        assert!(
            source["description"].to_string().contains("within 0.3s"),
            "{source}"
        );
        assert!(why("echo 'HTTP 401: secret' >&2; exit 1").contains("gh auth login"));
        assert!(why("echo 'API rate limit exceeded' >&2; exit 1").contains("rate limit reached"));
        let other = why("echo 'secret' >&2; exit 1");
        assert!(
            other.contains("gh auth status") && !other.contains("secret"),
            "{other}"
        );
        let cache = root.join(".aida/cache/pr-display-github.json");
        let fixtures: Vec<_> = (1..=1000).map(|n| gh_pr_json(n, "t", "b", "")).collect();
        let at_limit = format!("echo '[{}]'", fixtures.join(","));
        let check_limit = || {
            let (rows, source) = list(&at_limit, 5000);
            assert_eq!((rows, &source["kind"]), (1000, &"live".into()));
            assert_eq!(source["description"], "live: there may be more PRs");
        };
        check_limit();
        assert!(!cache.exists());
        // A slow answer inside the limit is the live list.
        let answer = format!("sleep 0.5; echo '[{}]'", gh_pr_json(7, "t", "b", ""));
        let (rows, source) = list(&answer, 5000);
        assert_eq!((rows, &source["kind"]), (1, &"live".into()), "{source}");
        // Once that list is old, a failed read shows it and says so.
        let mut saved: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        saved["fetched_at"] = (Utc::now().timestamp_millis() - 3_600_000).into();
        std::fs::write(&cache, saved.to_string()).unwrap();
        let (rows, source) = list("exec sleep 30", 300);
        assert_eq!((rows, &source["current"]), (1, &false.into()), "{source}");
        assert!(source["age_secs"].as_u64().unwrap() >= 3600);
        assert!(source["description"].to_string().contains("not current"));
        // trace:STORY-2901 | ai:codex
        std::env::set_current_dir(&root).unwrap();
        crate::ownership::dual::enable_for_test();
        crate::ownership::dual::train_opened(&root, 42, &[8, 9]);
        for (list, number) in [(false, 8), (true, 9)] {
            let show = |json| {
                if list {
                    pr_list_handler(json, false)
                } else {
                    crate::pr_train::set_test_check_rows(None, Vec::new());
                    crate::pr_state::run(&crate::pr_state::StateArgs { json })
                }
                .unwrap()
            };
            let script = format!("echo '[{}]'", gh_pr_json(number, "t", "b", ""));
            std::fs::write(bin.join("gh.sh"), script).unwrap();
            show(true);
            show(false);
            std::fs::write(&cache, saved.to_string()).unwrap();
            std::fs::write(bin.join("gh.sh"), "exit 1").unwrap();
            show(false);
        }
        saved["repository"][1] = "o/r".into();
        std::fs::write(&cache, saved.to_string()).unwrap();
        let before = std::fs::read(&cache).unwrap();
        check_limit();
        assert_eq!(std::fs::read(&cache).unwrap(), before);
        for script in ["echo '[{}]'", r#"echo '["secret"'"#] {
            let (rows, source) = list(script, 5000);
            assert_eq!((rows, &source["kind"]), (1, &"stale_cache".into()));
            assert!(source["reason"].as_str().unwrap().ends_with("; try again"));
        }
        // The same file is no answer for another repository.
        git("remote set-url origin https://github.com/o/other.git");
        assert_eq!(list("exit 1", 5000).0, 0);
        assert_eq!(list(&answer, 5000).1["kind"], "live");
        let glab = r#"#!/bin/sh
echo '[{"iid":9,"web_url":"https://gitlab.com/o/other/-/merge_requests/9","source_branch":"b","title":"t","merge_status":"can_be_merged","updated_at":""}]'
"#;
        crate::test_exec::write_executable(&bin.join("glab"), glab);
        let origin = Some("https://gitlab.com/o/r.git");
        let gl_cache = root.join(".aida/cache/pr-display-gitlab.json");
        let gl_old = r#"{"repository":["gitlab.com","o/r"],"fetched_at":0,"rows":[]}"#;
        std::fs::write(&gl_cache, gl_old).unwrap();
        let (rows, source) = pr_list_gitlab(&root, &[], LIST_TIMEOUT, origin).unwrap();
        assert_eq!((rows[0].pr_number, &source["kind"]), (9, &"live".into()));
        assert_eq!(std::fs::read_to_string(gl_cache).unwrap(), gl_old);
        git("remote remove origin");
        assert_eq!(list(&answer, 5000).0, 1);
        // trace:BUG-2873 | ai:codex
        let git = "#!/bin/sh\ncase \"$*\" in *get-url*) sleep 0.7; echo https://github.com/o/r.git;; *) exit 1;; esac\n";
        crate::test_exec::write_executable(&bin.join("git"), git);
        let start = std::time::Instant::now();
        std::env::set_current_dir(&root).unwrap();
        pr_list_handler(true, false).unwrap();
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(std::fs::read(&cache).unwrap(), before);
    }

    // trace:BUG-2492 | ai:codex
    #[test]
    fn bug2492_pr_list_pending_hold_uses_labels_and_preserves_other_pending() {
        for labels in [
            serde_json::json!([]),
            serde_json::json!([{"name":"aida:merge-hold"}]),
            serde_json::json!([{"name":"aida:merge-hold-recorded"}]),
            serde_json::json!([{"name":"aida:merge-hold-recorded"},{"name":"aida:merge-hold-cleared"}]),
        ] {
            let held = labels.as_array().unwrap().len() == 1;
            for build in ["SUCCESS", "PENDING", "FAILURE"] {
                let mut pr: serde_json::Value =
                    serde_json::from_str(&gh_pr_json(42, "work", "topic", "")).unwrap();
                pr["labels"] = labels.clone();
                pr["statusCheckRollup"] = serde_json::json!([
                    {"__typename":"StatusContext","context":"merge-hold-gate","state":"PENDING"},
                    {"__typename":"StatusContext","context":"Build","state":build}
                ]);
                let entries =
                    github_entries(gh_prs(&format!("[{pr}]")), &[], &CiGateConfig::default());
                let expected = if build == "FAILURE" {
                    "Failing"
                } else if held && build == "SUCCESS" {
                    "Passing"
                } else {
                    "Pending"
                };
                assert_eq!(entries[0].ci, expected, "{labels}: {build}");
            }
        }
    }

    #[test]
    fn pr_list_keeps_unmapped_pr() {
        let fixture = format!(
            "[{}]",
            gh_pr_json(
                2480,
                "refactor: split lib.rs into modules",
                "split-stack",
                ""
            )
        );
        let entries = github_entries(gh_prs(&fixture), &[], &CiGateConfig::default());
        let rows: Vec<&PrListEntry> = entries.iter().filter(|e| e.pr_number == 2480).collect();
        assert_eq!(rows.len(), 1, "unmapped PR must appear exactly once");
        let row = rows[0];
        assert_eq!(row.spec_id, None);
        assert_eq!(row.mapping_source, "none");
        assert_eq!(row.ci, "Failing");
        assert!(row.rebase_needed);
        assert_eq!(row.status, "Open");
        assert_eq!(spec_column(row), "—");
    }

    #[test]
    fn pr_list_maps_body_only_reference() {
        let fixture = format!(
            "[{}]",
            gh_pr_json(
                2480,
                "refactor: split lib.rs into modules",
                "split-stack",
                "Slice of TASK-1538, uses UTF-8 output.\n"
            )
        );
        let entries = github_entries(gh_prs(&fixture), &[], &CiGateConfig::default());
        let rows: Vec<&PrListEntry> = entries.iter().filter(|e| e.pr_number == 2480).collect();
        assert_eq!(rows.len(), 1, "body-mapped PR must appear exactly once");
        assert_eq!(rows[0].spec_id.as_deref(), Some("TASK-1538"));
        assert_eq!(rows[0].mapping_source, "body");
        assert_eq!(spec_column(rows[0]), "body:TASK-1538");
    }

    #[test]
    fn pr_list_title_mapping_wins_over_body() {
        let fixture = format!(
            "[{}]",
            gh_pr_json(
                7,
                "[AI:claude] fix(x): y (BUG-1927)",
                "bug-1927-work",
                "see TASK-1"
            )
        );
        let entries = github_entries(gh_prs(&fixture), &[], &CiGateConfig::default());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].spec_id.as_deref(), Some("BUG-1927"));
        assert_eq!(entries[0].mapping_source, "title");
        assert_eq!(spec_column(&entries[0]), "BUG-1927");
    }

    #[test]
    fn pr_list_maps_through_lease_on_branch() {
        let leases = vec![
            ("other".to_string(), "TASK-9".to_string()),
            ("split-stack".to_string(), "STORY-1488".to_string()),
        ];
        let (specs, source) = map_pr_specs("refactor: split", "split-stack", "", &leases);
        assert_eq!(specs, vec!["STORY-1488".to_string()]);
        assert_eq!(source, MappingSource::Lease);
    }

    #[test]
    fn pr_list_body_ignores_lowercase_and_non_spec_tokens() {
        assert_eq!(
            first_strict_spec_id("uses utf-8 and SHA-256, see PR-12"),
            None
        );
        assert_eq!(
            first_strict_spec_id("STORY-1488/TASK-1538"),
            Some("STORY-1488".to_string())
        );
    }

    #[test]
    fn pr_list_mapped_only_drops_unmapped_rows() {
        let fixture = format!(
            "[{},{}]",
            gh_pr_json(1, "refactor: no id", "no-id", ""),
            gh_pr_json(2, "fix: thing (BUG-5)", "bug-5", "")
        );
        let all = github_entries(gh_prs(&fixture), &[], &CiGateConfig::default());
        assert_eq!(all.len(), 2);
        let mapped = filter_mapped(all, true);
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].pr_number, 2);
    }

    #[test]
    fn pr_list_json_unmapped_spec_id_is_null() {
        let fixture = format!("[{}]", gh_pr_json(3, "refactor: no id", "no-id", ""));
        let entries = github_entries(gh_prs(&fixture), &[], &CiGateConfig::default());
        let value = serde_json::to_value(&entries).expect("serialize entries");
        assert!(value[0]["spec_id"].is_null());
        assert_eq!(value[0]["mapping_source"], "none");
    }

    fn check_run(name: &str, workflow: &str, status: &str, conclusion: &str) -> serde_json::Value {
        serde_json::json!({
            "__typename": "CheckRun",
            "name": name,
            "workflowName": workflow,
            "status": status,
            "conclusion": conclusion,
        })
    }

    fn entry(spec_id: &str, pr_number: u64) -> PrListEntry {
        PrListEntry {
            spec_id: Some(spec_id.to_string()),
            mapping_source: "title".to_string(),
            pr_number,
            url: format!("https://example.invalid/pull/{pr_number}"),
            branch: format!("branch-{pr_number}"),
            title: format!("title {pr_number}"),
            status: "Open".to_string(),
            ci: "Passing".to_string(),
            rebase_needed: false,
            updated_at: "1h ago".to_string(),
            protection: PrDisplay::default(),
        }
    }

    /// Display column at which `needle` starts in `line`.
    fn display_col(line: &str, needle: &str) -> usize {
        use unicode_width::UnicodeWidthStr;
        let byte = line
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
        UnicodeWidthStr::width(&line[..byte])
    }

    // trace:BUG-1970 | ai:claude
    #[test]
    fn pr_list_table_long_ci_label_keeps_columns_aligned() {
        let mut short = entry("TASK-1", 1);
        short.ci = "Failing".to_string();
        let mut long = entry("TASK-2", 2);
        long.ci = "Passing (12 informational red)".to_string();
        long.rebase_needed = true;
        long.protection.protected = Some(true); // trace:STORY-2901 | ai:codex
        let mut wide = entry("TASK-3", 3);
        // Double-width glyphs: byte length and display width differ.
        wide.ci = "検査中".to_string();
        let lines = render_table(&[short, long, wide], false);
        assert!(lines[2].ends_with(" | PROTECTED"));
        let snapshot = lines
            .iter()
            .map(|line| line.split_once(" | ").unwrap().0)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            snapshot,
            "Spec ID            PR       Status       CI                             Rebase Needed?  Updated    Title\n\
             TASK-1             #1       Open         Failing                        No              1h ago     title 1\n\
             TASK-2             #2       Open         Passing (12 informational red) Yes             1h ago     title 2\n\
             TASK-3             #3       Open         検査中                         No              1h ago     title 3"
        );
        let header_col = display_col(&lines[0], "Rebase Needed?");
        for (line, rebase) in lines[1..].iter().zip(["No", "Yes", "No"]) {
            assert_eq!(
                display_col(line, &format!(" {rebase} ")) + 1,
                header_col,
                "{line}"
            );
        }
    }

    #[test]
    fn pr_list_table_short_labels_keep_minimum_ci_width() {
        let lines = render_table(&[entry("TASK-1", 1)], false);
        assert_eq!(
            display_col(&lines[0], "Rebase"),
            display_col(&lines[1], "No ")
        );
        assert_eq!(
            display_col(&lines[0], "Rebase") - display_col(&lines[0], "CI"),
            CI_COLUMN_MIN_WIDTH + 1
        );
    }

    #[test]
    fn ci_column_ignores_informational_checks() {
        let rollup = vec![
            check_run("Build (ubuntu-latest)", "CI", "COMPLETED", "SUCCESS"),
            check_run("merge-hold-gate", "merge-hold-gate", "COMPLETED", "SUCCESS"),
            check_run(
                "Build (windows-latest)",
                "Cross-platform (nightly)",
                "COMPLETED",
                "FAILURE",
            ),
        ];
        assert_eq!(
            github_rollup_ci_status(&rollup, &CiGateConfig::default()),
            "Passing (1 informational red)"
        );
        // A configured informational check name is honoured the same way.
        let cfg =
            crate::ci_gate::parse_ci_gate_config("[ci]\ninformational_checks = [\"nightly-*\"]\n");
        let rollup = vec![
            check_run("Build (ubuntu-latest)", "CI", "COMPLETED", "SUCCESS"),
            check_run("nightly-soak", "Nightly", "COMPLETED", "TIMED_OUT"),
        ];
        assert_eq!(
            github_rollup_ci_status(&rollup, &cfg),
            "Passing (1 informational red)"
        );
    }

    #[test]
    fn ci_column_fails_on_required_red() {
        let rollup = vec![
            check_run("Build (ubuntu-latest)", "CI", "COMPLETED", "FAILURE"),
            check_run(
                "Build (windows-latest)",
                "Cross-platform (nightly)",
                "COMPLETED",
                "FAILURE",
            ),
        ];
        assert_eq!(
            github_rollup_ci_status(&rollup, &CiGateConfig::default()),
            "Failing"
        );
        // A red commit status context (no workflow) is a real failure too.
        let rollup = vec![serde_json::json!({
            "__typename": "StatusContext",
            "context": "ci/external",
            "state": "ERROR",
        })];
        assert_eq!(
            github_rollup_ci_status(&rollup, &CiGateConfig::default()),
            "Failing"
        );
    }

    #[test]
    fn ci_column_pending_ignores_informational_pending() {
        let cfg = CiGateConfig::default();
        let rollup = vec![
            check_run("Build (ubuntu-latest)", "CI", "COMPLETED", "SUCCESS"),
            check_run(
                "Build (macos-latest)",
                "Cross-platform (nightly)",
                "IN_PROGRESS",
                "",
            ),
        ];
        assert_eq!(github_rollup_ci_status(&rollup, &cfg), "Passing");
        let rollup = vec![check_run("Build (ubuntu-latest)", "CI", "QUEUED", "")];
        assert_eq!(github_rollup_ci_status(&rollup, &cfg), "Pending");
        assert_eq!(github_rollup_ci_status(&[], &cfg), "None");
    }

    #[test]
    fn multi_spec_pr_is_one_row() {
        let specs = extract_specs("feat(x): retire legs (ADR-72) (TASK-1723)", "branch");
        let entries: Vec<PrListEntry> = specs
            .iter()
            .map(|s| entry(s, 2487))
            .chain(std::iter::once(entry("BUG-1", 2483)))
            .collect();
        let rows = collapse_by_pr(entries);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pr_number, 2487);
        assert_eq!(rows[0].spec_id.as_deref(), Some("ADR-72,TASK-1723"));
        assert_eq!(rows[1].pr_number, 2483);
        assert_eq!(rows[1].spec_id.as_deref(), Some("BUG-1"));
        // JSON shape: one object per PR, spec_id carries every ID comma-joined.
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(json[0]["spec_id"], "ADR-72,TASK-1723");
        assert_eq!(json.as_array().unwrap().len(), 2);
    }

    #[test]
    fn github_entries_lists_multi_spec_pr_once_beside_unmapped() {
        // trace:BUG-1935 | ai:claude — collapse composes with BUG-1927 mapping.
        let fixture = format!(
            "[{},{}]",
            gh_pr_json(2487, "feat(x): retire legs (ADR-72) (TASK-1723)", "b", ""),
            gh_pr_json(2480, "refactor: split lib.rs", "split-stack", "")
        );
        let rows = github_entries(gh_prs(&fixture), &[], &CiGateConfig::default());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pr_number, 2487);
        assert_eq!(rows[0].spec_id.as_deref(), Some("ADR-72,TASK-1723"));
        assert_eq!(rows[0].mapping_source, "title");
        assert_eq!(rows[1].pr_number, 2480);
        assert_eq!(rows[1].spec_id, None);
        assert_eq!(rows[1].mapping_source, "none");
        let mapped = filter_mapped(rows, true);
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].pr_number, 2487);
    }
}
