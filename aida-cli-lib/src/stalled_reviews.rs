//! Report stalled review heads using ledger and CI timestamps.
// trace:STORY-3095 | ai:codex
use crate::doctor_root::DoctorFinding;
use crate::gate::ledger::{project, ChangeKey};
use crate::gate::review_verdict::{parse_ledger_record, VerdictKind};
use crate::ownership::store::{JournalEntry, OwnershipStore};
use crate::ownership::{ChangeId, WorkKey};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn stall(
    kind: VerdictKind,
    reviewed: Option<&str>,
    head: &str,
    reworking: bool,
    on_train: bool,
    overdue: bool,
) -> Option<&'static str> {
    if !overdue || !reviewed.is_some_and(|sha| sha.eq_ignore_ascii_case(head)) {
        return None;
    }
    match kind {
        VerdictKind::RequestChanges if !reworking => Some("request-changes without rework"),
        VerdictKind::Approved if !on_train => Some("approved but not landing"),
        _ => None,
    }
}

// trace:STORY-3095 | ai:codex
fn approval_blocker(pr: &serde_json::Value) -> String {
    use crate::land::Ci;
    if pr["isDraft"] == true {
        "draft".into()
    } else if pr["labels"].as_array().is_some_and(|labels| {
        labels
            .iter()
            .any(|label| label["name"] == crate::merge_hold::HOLD_LABEL)
    }) {
        "merge hold".into()
    } else if pr["mergeable"] == "CONFLICTING" {
        "merge conflict".into()
    } else {
        match crate::land::ci_of_rollup(&pr["statusCheckRollup"]) {
            Ci::None => "CI missing".into(),
            Ci::Pending => "CI pending".into(),
            Ci::Red(checks) => format!("CI red: {checks}"),
            _ => "blocker unknown".into(),
        }
    }
}

pub(crate) fn scan(exec: &aida_core::exec_context::ExecContext) -> Result<Vec<DoctorFinding>> {
    let minutes = exec
        .environment()
        .get("AIDA_STALLED_REVIEW_MINUTES")
        .map(|s| -> Result<i64> { Ok(s.to_str().context("non-Unicode stall threshold")?.parse()?) })
        .transpose()?
        .unwrap_or(60);
    let threshold = TimeDelta::try_minutes(minutes)
        .filter(|t| *t > TimeDelta::zero())
        .context("AIDA_STALLED_REVIEW_MINUTES must be a positive duration")?;
    scan_open(exec, threshold, open_prs)
}

/// Rework lanes: queued non-reviewer work and retained implementer leases.
/// Shared with landing-drought's conflict cause. trace:STORY-3131 | ai:claude
pub(crate) struct ReworkLanes {
    queued: HashSet<uuid::Uuid>,
    active: Vec<crate::leases::SessionLease>,
}

impl ReworkLanes {
    pub(crate) fn load(
        root: &Path,
        storage: &aida_core::GitBackend,
        retained: impl FnMut(&crate::leases::SessionLease) -> bool,
    ) -> Result<Self> {
        use aida_core::DatabaseBackend;
        let mut queued = HashSet::new();
        for user in storage.queue_users()? {
            for entry in storage.queue_list(&user, false)? {
                if entry
                    .for_role
                    .as_deref()
                    .is_none_or(|r| !r.eq_ignore_ascii_case("reviewer"))
                {
                    queued.insert(entry.requirement_id);
                }
            }
        }
        let active = crate::list_leases(root)
            .into_iter()
            .filter(|l| {
                l.role
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case("implementer"))
            })
            .filter(retained)
            .collect();
        Ok(Self { queued, active })
    }

    pub(crate) fn covers(
        &self,
        store: &aida_core::RequirementsStore,
        spec: &str,
        branch: &str,
    ) -> bool {
        store
            .get_requirement_by_spec_id(spec)
            .is_some_and(|r| self.queued.contains(&r.id))
            || self
                .active
                .iter()
                .any(|l| aida_core::id_identity::same_id(&l.scope, spec) || l.branch == branch)
    }
}

/// The open-PR listing exists only for GitHub: a recognised GitLab origin
/// gets this typed answer, which doctor reports as "not supported".
// trace:BUG-2998 | ai:claude
#[derive(Debug)]
pub(crate) struct UnsupportedForge;
impl std::fmt::Display for UnsupportedForge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not supported on GitLab projects")
    }
}
impl std::error::Error for UnsupportedForge {}

pub(crate) fn open_prs(root: &Path) -> Result<Vec<serde_json::Value>> {
    let repo = crate::review_watch::forge::Repository::load(root)?;
    let slug = repo.github_slug().ok_or(UnsupportedForge)?;
    if let Some((report, true)) = crate::forge::github_core_budget_uncached(root) {
        anyhow::bail!("{report} Skipping stalled-review scan");
    }
    crate::forge::github_open_changes_detailed(root, &slug, &|cmd| repo.pin_command(cmd))
}

type ReviewEnds = HashMap<(ChangeId, String), DateTime<Utc>>;
// trace:TASK-HOME-2090 trace:BUG-2806 | ai:codex
fn reviewer_ends(root: &Path) -> Result<(Option<std::fs::File>, ReviewEnds)> {
    let mut ends = HashMap::new();
    let store = match OwnershipStore::for_project(root)? {
        Some(store) if store.dir().try_exists()? => store,
        _ => return Ok((None, ends)),
    };
    let lock = std::fs::File::open(store.dir().join(".lock"))?;
    fs2::FileExt::try_lock_shared(&lock)?;
    let pending = store.dir().join(".pending.json");
    ensure!(!pending.try_exists()?, "pending ownership batch");
    let path = store.journal_path();
    if !path.try_exists()? {
        return Ok((Some(lock), ends));
    }
    let limit = 64 * 1024 * 1024;
    let body = aida_core::seat_clone_detect::read_regular_file_result_with_limit(&path, limit)?;
    for line in body.lines() {
        let entry: JournalEntry = serde_json::from_str(line).context("reading reviewer ends")?;
        let WorkKey::Review { change, head } = entry.key else {
            continue;
        };
        if matches!(entry.op.as_str(), "release" | "review_finished") {
            let end = ends
                .entry((change, head.to_ascii_lowercase()))
                .or_insert(entry.at);
            *end = (*end).max(entry.at);
        }
    }
    Ok((Some(lock), ends))
}

fn scan_open(
    exec: &aida_core::exec_context::ExecContext,
    threshold: TimeDelta,
    list: impl FnOnce(&Path) -> Result<Vec<serde_json::Value>>,
) -> Result<Vec<DoctorFinding>> {
    let root = exec.project_root();
    let prs = list(root)?;
    ensure!(
        prs.len() < 1000,
        "open PR listing reached the 1000-row limit"
    );
    use aida_core::DatabaseBackend;
    let storage = aida_core::GitBackend::open_existing(&root.join(".aida-store"))?;
    let store = storage.load_for_read()?;
    let now = DateTime::<Utc>::from(exec.clock().wall_now());
    let leases = crate::status_prs::live_owned_leases_strict(root);
    let active: HashSet<_> = leases.iter().flatten().map(|l| l.id.as_str()).collect();
    let lanes = ReworkLanes::load(root, &storage, |l| active.contains(l.id.as_str()))?;
    let ends = std::cell::OnceCell::new();
    let uncovered_age = |number, head: &str, specs: &[String]| -> Result<Option<String>> {
        use crate::gate::review_marker as marker;
        let scope = format!("PR-{number}");
        if leases
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .iter()
            .any(|l| l.scope.eq_ignore_ascii_case(&scope))
        {
            return Ok(None);
        }
        let (lock, ends) = ends
            .get_or_init(|| reviewer_ends(root))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let meta = marker::marker_path(root, number).symlink_metadata();
        if !matches!(&meta, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            ensure!(meta?.is_file(), "invalid review marker");
            let m = marker::read(root, number).context("unreadable review marker")?;
            let host = crate::coordination::hostname();
            let fresh = marker::expired_reason(&m, &host, now.timestamp().max(0) as u64).is_none();
            let live = lock
                .as_ref()
                .map_or(fresh, |_| marker::is_live_at(root, &m));
            if live && marker::covers_head(&m.head_sha, Some(head)) {
                return Ok(None);
            }
        }
        let receipt = format!(
            "Implementer push {} declared this spec complete for its scope; Done until it lands.",
            &head[..12]
        );
        let pushed = specs
            .iter()
            .filter_map(|spec| store.get_requirement_by_spec_id(spec))
            .flat_map(|req| &req.comments)
            .filter(|c| {
                c.author == aida_core::conflict::PUBLICATION_DONE_AUTHOR
                    && c.created_at == c.modified_at
                    && c.content.eq_ignore_ascii_case(&receipt)
            })
            .map(|c| c.created_at)
            .max();
        let change = crate::ownership::dual::change(number);
        let end = ends.get(&(change, head.to_ascii_lowercase())).copied();
        let since = pushed
            .max(end)
            .context("missing publication and reviewer-end timestamps")?;
        let age = now.signed_duration_since(since);
        Ok((age >= threshold).then(|| format!("no live reviewer, waiting {}m", age.num_minutes())))
    };
    let mut findings = Vec::new();
    for pr in prs {
        let number = pr["number"].as_u64().context("PR number missing")?;
        let head = pr["headRefOid"]
            .as_str()
            .filter(|h| crate::forge::is_full_commit_sha(h))
            .context("invalid PR head")?;
        let records = project::change_verdicts_checked(root, ChangeKey::pr(number))
            .map_err(anyhow::Error::msg)?;
        let matches_head = |sha: &str| sha.eq_ignore_ascii_case(head);
        let latest = records
            .into_iter()
            .filter_map(|(at, record)| Some((at, parse_ledger_record(&record)?)))
            .filter(|(_, v)| v.reviewed_sha.as_deref().is_some_and(matches_head))
            .map(|(at, v)| Ok((DateTime::parse_from_rfc3339(&at)?, v)))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max_by_key(|(at, _)| *at);
        let branch = pr["headRefName"].as_str().context("PR branch missing")?;
        let title = pr["title"].as_str().context("PR title missing")?;
        let mut specs = crate::pr_ship::extract_pr_spec_ids(branch, title);
        specs.retain(|s| store.get_requirement_by_spec_id(s).is_some());
        if specs.is_empty() {
            specs.push("unknown spec".into());
        }
        let Some((at, verdict)) = latest else {
            // A landing train's own PR gets no review: its members were reviewed
            // at their own heads. A fork can pick any branch name, so only a
            // literal `false` counts as ours. trace:BUG-2923 | ai:claude
            if branch.starts_with(crate::land::TRAIN_PREFIX) && pr["isCrossRepository"] == false {
                continue;
            }
            if !specs.iter().any(|spec| lanes.covers(&store, spec, branch)) {
                if let Some(detail) = uncovered_age(number, head, &specs)
                    .unwrap_or_else(|e| Some(format!("age unknown: {e:#}")))
                {
                    findings.push(DoctorFinding {
                        category: "stalled-reviews".into(),
                        id: format!("PR-{number}"),
                        summary: format!(
                            "PR-{number}: no verdict at head {}, {detail}",
                            &head[..9]
                        ),
                        action: "Inspect the review and landing status".into(),
                        safe_heal: false,
                    });
                }
            }
            continue;
        };
        if verdict.is_closed() {
            continue;
        }
        let age = now.signed_duration_since(at);
        let approved = verdict.kind == VerdictKind::Approved;
        let green_at = approved
            .then(|| crate::land::green_rollup_at(&pr["statusCheckRollup"]))
            .flatten();
        let since = green_at.map_or(at, |ci| at.max(ci));
        let overdue = now.signed_duration_since(since) > threshold;
        // trace:STORY-3095 | ai:codex
        let (on_train, blocker) = if approved && overdue {
            match crate::pr_train::pr_head_pins(root, number) {
                Ok(pins) => (!pins.is_empty(), format!(" ({})", approval_blocker(&pr))),
                Err(error) => (false, format!(" (unknown: train pins: {error:#})")),
            }
        } else {
            (false, String::new())
        };
        for spec in specs {
            let reworking = lanes.covers(&store, &spec, branch);
            let Some(reason) = stall(
                verdict.kind,
                verdict.reviewed_sha.as_deref(),
                head,
                reworking,
                on_train,
                overdue,
            ) else {
                continue;
            };
            let summary = format!(
                "PR-{number} {spec}: {reason}{blocker}, verdict age {}m, {} findings",
                age.num_minutes(),
                verdict.findings.len()
            );
            findings.push(DoctorFinding {
                category: "stalled-reviews".into(),
                id: format!("PR-{number}/{spec}"),
                summary,
                action: "Inspect the review and landing status".into(),
                safe_heal: false,
            });
        }
    }
    Ok(findings)
}

#[cfg(test)]
#[path = "tests/stalled_reviews_tests.rs"]
mod tests;
