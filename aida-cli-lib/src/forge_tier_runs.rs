//! Attempt-specific CI evidence for the train and landing gates.
// trace:BUG-2723 | ai:codex
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
pub(crate) struct TierRun {
    pub id: u64,
    pub attempt: u64,
    pub number: u64,
    pub tier: &'static str,
    pub workflow: String,
    pub path: String,
    pub conclusion: String,
    pub jobs: Vec<Value>,
}

impl TierRun {
    pub fn detail(&self) -> String {
        format!(
            "run {} attempt {} tier {} conclusion {} (selected, not superseded)",
            self.id, self.attempt, self.tier, self.conclusion
        )
    }

    pub fn bucket(&self) -> &'static str {
        bucket(&self.conclusion)
    }
}

pub(crate) fn bucket(conclusion: &str) -> &'static str {
    match conclusion {
        "success" => "pass",
        "neutral" | "skipped" => "skipping",
        "cancelled" => "cancel",
        "queued" | "waiting" | "pending" | "requested" | "in_progress" => "pending",
        _ => "fail",
    }
}

pub(crate) fn outcome(row: &Value) -> Result<&str> {
    let status = row["status"].as_str().context("missing Actions status")?;
    if status == "completed" {
        let conclusion = row["conclusion"]
            .as_str()
            .context("missing completed Actions conclusion")?;
        ensure!(
            matches!(
                conclusion,
                "success"
                    | "skipped"
                    | "neutral"
                    | "failure"
                    | "cancelled"
                    | "timed_out"
                    | "action_required"
                    | "startup_failure"
                    | "stale"
            ),
            "unknown Actions conclusion {conclusion}"
        );
        Ok(conclusion)
    } else {
        ensure!(
            bucket(status) == "pending",
            "unknown Actions status {status}"
        );
        Ok(status)
    }
}

#[derive(Default, Debug)]
pub(crate) struct TierSelection {
    conclusions: BTreeMap<String, String>,
    attempts: BTreeMap<String, u64>,
    pub owned: BTreeSet<String>,
    ignored: BTreeSet<String>,
    pub selected: Vec<TierRun>,
    pub newest_unavailable_ci: Option<(u64, u64, u64)>,
    pub ci_workflow_ids: BTreeSet<u64>,
}

pub(crate) fn list(
    path: &str,
    field: &str,
    api: &mut impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<Vec<Value>> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut rows = Vec::new();
    let mut total = None;
    for page in 1..=10 {
        let endpoint = format!("{path}{sep}per_page=100&page={page}");
        let body: Value = serde_json::from_slice(&api(&endpoint)?)
            .with_context(|| format!("invalid JSON from {endpoint}"))?;
        let count = body["total_count"]
            .as_u64()
            .context("missing Actions total_count")?;
        ensure!(
            *total.get_or_insert(count) == count,
            "Actions count changed during pagination"
        );
        let batch = body[field]
            .as_array()
            .with_context(|| format!("missing Actions {field}"))?;
        rows.extend(batch.iter().cloned());
        if rows.len() as u64 == count {
            return Ok(rows);
        }
        ensure!(
            batch.len() == 100 && (rows.len() as u64) < count,
            "incomplete Actions {field}"
        );
    }
    anyhow::bail!("Actions {field} exceeds page limit")
}

pub(crate) fn latest_runs_at(
    head: &str,
    pr: u64,
    base: &str,
    mut api: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<TierSelection> {
    ensure!(
        head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid pinned Actions SHA"
    );
    let mut result = TierSelection::default();
    let mut groups = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let path = format!("actions/runs?head_sha={head}");
    let runs = list(&path, "workflow_runs", &mut api)?;
    for run in &runs {
        ensure!(
            run["head_sha"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(head)),
            "Actions run on different head"
        );
        let id = run["id"].as_u64().context("missing Actions run ID")?;
        ensure!(seen.insert(id), "duplicate Actions run {id}");
        // trace:TASK-3879 | ai:claude
        if let Some(attempt) = run["run_attempt"].as_u64() {
            result.attempts.insert(id.to_string(), attempt);
        }
        if run["event"].as_str().context("missing Actions event")? != "pull_request" {
            // Other triggers never replace PR checks, but their run state can
            // explain a blocking row (e.g. a pull_request_target hold gate).
            if let Ok(state) = outcome(run) {
                result.conclusions.insert(id.to_string(), state.to_owned());
            }
            continue;
        }
        // Commit checks are SHA-scoped. Even ignoring a foreign run here would
        // leave its raw checks eligible to satisfy the exact-tip gate.
        ensure!(
            pr > 0
                && !base.is_empty()
                && run["pull_requests"].as_array().is_some_and(|owners| {
                    matches!(owners.as_slice(), [owner] if owner["number"].as_u64() == Some(pr)
                    && owner["base"]["ref"].as_str() == Some(base))
                }),
            "run {id} is not uniquely associated with PR #{pr} targeting {base}"
        );
        let identity =
            super::ci_run_identity(run, id, Some(head)).context("invalid pinned run identity")?;
        let path = run["path"]
            .as_str()
            .context("missing workflow path")?
            .to_owned();
        if path == ".github/workflows/ci.yml" {
            result.ci_workflow_ids.insert(identity.0);
        }
        let attempt = run["run_attempt"].as_u64().context("missing run attempt")?;
        let number = run["run_number"].as_u64().context("missing run number")?;
        ensure!(
            attempt > 0 && number > 0 && id > 0 && !path.trim().is_empty(),
            "invalid Actions run coordinates"
        );
        let mut jobs = list(
            &format!("actions/runs/{id}/attempts/{attempt}/jobs"),
            "jobs",
            &mut api,
        )?;
        let latest = jobs.len();
        // A rerun of failed jobs lists only the jobs it re-ran. A job the
        // newer attempts did not re-run keeps its most recent earlier result,
        // whatever that was, so a re-run job is judged by its latest result.
        // trace:TASK-3879 | ai:claude
        let mut names = BTreeSet::new();
        for job in &jobs {
            names.insert(
                job["name"]
                    .as_str()
                    .context("missing Actions job name")?
                    .to_owned(),
            );
        }
        for earlier in (1..attempt).rev() {
            let path = format!("actions/runs/{id}/attempts/{earlier}/jobs");
            let mut kept = BTreeSet::new();
            for job in list(&path, "jobs", &mut api)? {
                ensure!(
                    job.get("run_attempt").is_none_or(|value| value == earlier),
                    "job identity mismatch for run {id} attempt {earlier}"
                );
                let name = job["name"].as_str().context("missing Actions job name")?;
                if !names.contains(name) {
                    kept.insert(name.to_owned());
                    jobs.push(job);
                }
            }
            names.extend(kept);
        }
        let mut tier = None;
        let mut ids = BTreeSet::new();
        for (index, job) in jobs.iter().enumerate() {
            ensure!(
                job["run_id"] == id
                    && job["head_sha"]
                        .as_str()
                        .is_some_and(|sha| sha.eq_ignore_ascii_case(head))
                    && (index >= latest
                        || job.get("run_attempt").is_none_or(|value| value == attempt)),
                "job identity mismatch for run {id} attempt {attempt}"
            );
            ensure!(
                ids.insert(job["id"].as_u64().context("missing job id")?),
                "duplicate job"
            );
            outcome(job)?;
            let marker = match job["name"].as_str().context("missing Actions job name")? {
                "ci-tier: fast" => "FAST",
                "ci-tier: full" => "FULL",
                _ => continue,
            };
            ensure!(tier.replace(marker).is_none(), "ambiguous tier in run {id}");
        }
        let conclusion = outcome(run)?.to_owned();
        result
            .conclusions
            .insert(id.to_string(), conclusion.clone());
        let tier = if let Some(marker) = tier {
            marker
        } else if path == ".github/workflows/ci.yml" && jobs.is_empty() && conclusion == "cancelled"
        {
            let order = Some((number, attempt, id));
            result.newest_unavailable_ci = result.newest_unavailable_ci.max(order);
            "unavailable"
        } else {
            // Skipped jobs can retain unevaluated names. trace:BUG-2890 | ai:codex
            if path == ".github/workflows/ci.yml"
                && !(conclusion == "skipped"
                    && !jobs.is_empty()
                    && jobs.iter().all(|job| matches!(outcome(job), Ok("skipped"))))
            {
                anyhow::bail!("tier unavailable for run {id} attempt {attempt} ({conclusion})");
            }
            if path == ".github/workflows/ci.yml" {
                result.ignored.insert(id.to_string());
            }
            continue;
        };
        result.owned.insert(id.to_string());
        let candidate = TierRun {
            id,
            number,
            path: path.clone(),
            attempt,
            tier,
            conclusion,
            jobs,
            workflow: run["name"]
                .as_str()
                .context("missing workflow name")?
                .to_owned(),
        };
        let tiers = groups
            .entry((identity, path))
            .or_insert_with(BTreeMap::<_, TierRun>::new);
        if tiers
            .get(tier)
            .is_none_or(|old| (number, attempt, id) > (old.number, old.attempt, old.id))
        {
            tiers.insert(tier, candidate);
        }
    }
    // A rerun can replace an attempt without changing the head or run ID.
    // Refuse a mixed snapshot if selection changed while fetching the jobs.
    if !runs.is_empty() {
        ensure!(
            runs == list(&path, "workflow_runs", &mut api)?,
            "Actions runs changed during tier selection"
        );
    }
    for mut tiers in groups.into_values() {
        if let Some(full) = tiers.get("FULL") {
            if full.conclusion == "success"
                && full.jobs.iter().any(|j| {
                    j["name"] == super::CI_AGGREGATOR_CHECK && j["conclusion"] == "success"
                })
            {
                let full_id = full.id;
                tiers.retain(|tier, run| *tier != "FAST" || run.id >= full_id);
            }
        }
        // A cancelled run with no jobs is no evidence either way: another
        // tier run of the workflow decides, and alone it still refuses.
        // trace:TASK-3879 | ai:claude
        if tiers.len() > 1 {
            tiers.remove("unavailable");
        }
        for run in tiers.into_values() {
            if run.conclusion == "success" {
                ensure!(
                    run.jobs
                        .iter()
                        .any(|j| j["name"] == super::CI_AGGREGATOR_CHECK
                            && j["conclusion"] == "success"),
                    "{} lacks a successful Build job",
                    run.detail()
                );
            }
            result.selected.push(run);
        }
    }
    Ok(result)
}

impl TierRun {
    /// A run may be queued with partial jobs, or terminate without reporting its aggregate.
    pub fn rows(&self) -> Result<Vec<crate::ci_gate::CheckRow>> {
        use crate::ci_gate::CheckRow;
        let mut rows = Vec::new();
        for job in &self.jobs {
            rows.push(CheckRow {
                name: job["name"].as_str().context("missing job name")?.into(),
                workflow: self.workflow.clone(),
                run_id: Some(self.id.to_string()),
                job_id: job["id"].as_u64(),
                // A pending run keeps every row pending, an earlier attempt's failure included, until the run finishes. trace:STORY-3607 | ai:codex
                bucket: if self.bucket() == "pending" {
                    "pending"
                } else if self.conclusion == "cancelled"
                    && job["name"] == super::CI_AGGREGATOR_CHECK
                {
                    "cancel"
                } else {
                    bucket(outcome(job)?)
                }
                .into(),
            });
        }
        if self.bucket() != "pass"
            && !rows
                .iter()
                .any(|row| matches!(row.bucket.as_str(), "fail" | "cancel" | "pending"))
        {
            let state = if self.bucket() == "skipping" {
                "pending"
            } else {
                self.bucket()
            };
            rows.push(CheckRow {
                name: self.detail(),
                workflow: self.workflow.clone(),
                run_id: Some(self.id.to_string()),
                job_id: None,
                bucket: state.into(),
            });
        }
        Ok(rows)
    }
}

impl TierSelection {
    pub fn replaces_raw(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.owned.contains(id) || self.ignored.contains(id))
    }

    pub fn describe(&self, id: Option<&str>, check_state: &str) -> String {
        let id = id.unwrap_or("unavailable");
        if let Some(run) = self.selected.iter().find(|r| Some(r.id) == id.parse().ok()) {
            return run.detail();
        }
        let conclusion = self
            .conclusions
            .get(id)
            .map(String::as_str)
            .unwrap_or("unavailable");
        // Name the attempt the failed check came from. trace:TASK-3879 | ai:claude
        let attempt = (self.attempts.get(id))
            .map(|attempt| format!("attempt {attempt}, "))
            .unwrap_or_default();
        format!(
            "run {id} conclusion {conclusion} ({attempt}check {check_state}, supersession unavailable)"
        )
    }

    pub fn verify_marker(&self, name: &str, id: Option<&str>) -> Result<()> {
        if matches!(name, "ci-tier: fast" | "ci-tier: full") {
            ensure!(
                id.is_some_and(|id| self.owned.contains(id)),
                "tier marker {name} missing from pinned Actions evidence"
            );
        }
        Ok(())
    }

    pub fn judge_commit_checks(
        &self,
        mut checks: super::CommitChecks,
        required: &[&str],
    ) -> Result<super::CommitCi> {
        use super::{CheckOutcome, CommitCheck};
        for c in &checks.checks {
            self.verify_marker(&c.name, c.run_id.as_deref())?;
        }
        checks
            .checks
            .retain(|c| !self.replaces_raw(c.run_id.as_deref()));
        let mut effective = super::latest_per_name(&checks.checks);
        let mut selected = Vec::new();
        for run in &self.selected {
            for row in run.rows()? {
                let outcome = match row.bucket.as_str() {
                    "pass" => CheckOutcome::Passed,
                    "skipping" => CheckOutcome::Skipped,
                    "pending" => CheckOutcome::Pending,
                    _ => CheckOutcome::Failed,
                };
                selected.push(CommitCheck {
                    name: row.name,
                    outcome,
                    run_id: row.run_id,
                    workflow_id: None,
                    cancelled: row.bucket == "cancel",
                    job_id: row.job_id,
                    run_attempt: Some(run.attempt),
                    run_in_progress: run.bucket() == "pending",
                });
            }
        }
        effective.extend(&selected);
        let mut verdict = super::commit_ci::judge_effective_checks(&effective, required, |c| {
            let state = if c.cancelled {
                "cancelled"
            } else if c.outcome == CheckOutcome::Pending {
                "pending"
            } else {
                "failed"
            };
            format!("{} ({})", c.name, self.describe(c.run_id.as_deref(), state))
        });
        if let super::CommitCi::MissingRequired(name) = &mut verdict {
            for run in &self.selected {
                name.push_str(&format!("; {}", run.detail()));
            }
        }
        Ok(verdict)
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use serde_json::json;
    pub const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    pub fn run(id: u64, tier: &str, conclusion: &str) -> Value {
        json!({"id":id, "name":"CI", "path":".github/workflows/ci.yml", "event":"pull_request",
            "pull_requests":[{"number":1,"base":{"ref":"main"}}],
            "head_sha":HEAD,"head_repository":{"id":1},"head_branch":"feature","workflow_id":1,
            "run_attempt":1,"run_number":id,"status":if conclusion=="in_progress" {conclusion} else {"completed"},
            "conclusion":conclusion,"fixture_tier":tier})
    }
    pub fn read(runs: &[Value]) -> Result<TierSelection> {
        replay(HEAD, 1, "main", runs)
    }

    fn replay(head: &str, pr: u64, base: &str, runs: &[Value]) -> Result<TierSelection> {
        latest_runs_at(head, pr, base, |endpoint| {
            if endpoint == format!("actions/runs?head_sha={head}&per_page=100&page=1") {
                return Ok(serde_json::to_vec(
                    &json!({"total_count":runs.len(),"workflow_runs":runs}),
                )?);
            }
            for run in runs {
                let (id, attempt) = (&run["id"], &run["run_attempt"]);
                for earlier in 1..attempt.as_u64().unwrap() {
                    let path =
                        format!("actions/runs/{id}/attempts/{earlier}/jobs?per_page=100&page=1");
                    if endpoint == path {
                        let jobs = &run["fixture_attempts"][earlier.to_string()];
                        let jobs = jobs.as_array().cloned().unwrap_or_default();
                        let page = json!({"total_count":jobs.len(),"jobs":jobs});
                        return Ok(serde_json::to_vec(&page)?);
                    }
                }
                if endpoint
                    != format!("actions/runs/{id}/attempts/{attempt}/jobs?per_page=100&page=1")
                {
                    continue;
                }
                if let Some(jobs) = run["fixture_jobs"].as_array() {
                    let page = json!({"total_count":jobs.len(),"jobs":jobs});
                    return Ok(serde_json::to_vec(&page)?);
                }
                if run["fixture_tier"].is_null() {
                    return Ok(serde_json::to_vec(&json!({"total_count":0,"jobs":[]}))?);
                }
                let tier_job = format!("ci-tier: {}", run["fixture_tier"].as_str().unwrap());
                let job = |id, name: &str, status, conclusion| {
                    json!({
                        "id":id, "name":name, "run_id":run["id"], "head_sha":run["head_sha"],
                        "status":status, "conclusion":conclusion
                    })
                };
                let conclusion = run["conclusion"].as_str().unwrap();
                let status = run["status"].as_str().unwrap();
                let aggregate = if conclusion == "cancelled" {
                    "failure"
                } else {
                    conclusion
                };
                let jobs = [
                    job(100, &tier_job, "completed", "success"),
                    job(101, super::super::CI_AGGREGATOR_CHECK, status, aggregate),
                ];
                return Ok(serde_json::to_vec(
                    &json!({"total_count":jobs.len(),"jobs":jobs}),
                )?);
            }
            anyhow::bail!("unexpected endpoint {endpoint}")
        })
    }

    // trace:BUG-b6b1278890774ef993d2ebc327862470-624.AC1 trace:BUG-b6b1278890774ef993d2ebc327862470-624.AC2
    #[test]
    fn bug2890_all_skipped_label_runs() {
        const SHA: &str = "03ea251861ec75e545db81f5346dea62229da62d";
        const ID: u64 = 47860926737;
        let names = [
            "((github.event.action == 'labeled' || github.event.action == 'unlabeled') && github.event.label.name != 'ci:full') && 'label event (CI tier unchanged)' || format('ci-tier: {0}', (github.event_name != 'pull_request' || startsWith(github.head_ref, 'train/') || (contains(github.event.pull_request.labels.*.name, 'ci:full') && github.event.action != 'synchronize') || vars.AIDA_PR_CI_TIER == 'full') && 'full' || 'fast')",
            "((github.event.action == 'labeled' || github.event.action == 'unlabeled') && github.event.label.name != 'ci:full') && 'label event (Build not rerun)' || 'Build (ubuntu-latest)'",
            "CI (${{ matrix.shard }})",
            "((github.event.action == 'labeled' || github.event.action == 'unlabeled') && github.event.label.name != 'ci:full') && 'label event (fast gates not rerun)' || 'CI (fast gates)'",
            "Release (${{ matrix.os }})",
            "((github.event.action == 'labeled' || github.event.action == 'unlabeled') && github.event.label.name != 'ci:full') && 'label event (fast compile not rerun)' || 'CI (fast compile)'",
        ];
        // Recorded evidence from PR #5365, with repository and branch filled by the fixture.
        let mut recorded = run(ID, "", "skipped");
        recorded["head_sha"] = json!(SHA);
        recorded["pull_requests"] =
            json!([{"number":5365,"base":{"ref":"integration"},"head":{"sha":SHA}}]);
        recorded["workflow_id"] = json!(210963026);
        recorded["run_number"] = json!(18689);
        let mut ids = [146774518489_u64, 146774584783, 146774619071]
            .into_iter()
            .chain([146774519802, 146774580493, 146774587530]);
        recorded["fixture_jobs"] = json!(names.map(|name| json!({
            "id":ids.next().unwrap(),"run_id":ID,"run_attempt":1,"head_sha":SHA,"name":name,
            "status":"completed","conclusion":"skipped"
        })));
        let picked = replay(SHA, 5365, "integration", &[recorded]).unwrap();
        assert!(picked.selected.is_empty());
        assert!(picked.ignored.contains(&ID.to_string()));
        let mut cancelled = run(11, "", "cancelled");
        cancelled["fixture_jobs"] = json!([]);
        let picked = read(&[cancelled]).unwrap();
        assert_eq!(picked.selected[0].tier, "unavailable");

        for (id, event, state, job_state, count, ignored) in [
            (9, "pull_request", "skipped", "skipped", 3, true),
            (11, "pull_request", "skipped", "skipped", 3, true),
            (11, "pull_request", "skipped", "success", 3, false),
            (11, "pull_request", "skipped", "skipped", 0, false),
            (11, "pull_request", "in_progress", "skipped", 3, false),
            (11, "pull_request", "neutral", "skipped", 3, false),
            (11, "pull_request", "skipped", "in_progress", 3, false),
            (11, "push", "skipped", "skipped", 3, true),
        ] {
            let mut skipped = run(id, "", state);
            skipped["event"] = json!(event);
            skipped["fixture_jobs"] = json!(names[..count].iter().enumerate().map(|(i, name)| {
                json!({"id":i+1,"name":name,"run_id":id,"head_sha":HEAD,
                    "status":if i == 0 && job_state == "in_progress" {"in_progress"} else {"completed"},
                    "conclusion":if i == 0 {job_state} else {"skipped"}})
            }).collect::<Vec<_>>());
            let result = read(&[skipped, run(10, "full", "success")]);
            if ignored {
                let picked = result.unwrap();
                assert_eq!(picked.owned, ["10".to_owned()].into());
                assert_eq!(picked.newest_unavailable_ci, None);
                assert_eq!(picked.selected.len(), 1);
                let full = &picked.selected[0];
                assert_eq!((full.id, full.tier, full.bucket()), (10, "FULL", "pass"));
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.starts_with("tier unavailable for run 11 attempt 1"));
            }
        }
    }

    // trace:TASK-3879 | ai:claude
    use crate::forge::{CheckOutcome, CommitCheck, CommitChecks, CommitCi, CI_AGGREGATOR_CHECK};
    fn judge(runs: &[Value], checks: Vec<CommitCheck>) -> CommitCi {
        let (sha, required) = (HEAD.into(), [CI_AGGREGATOR_CHECK]);
        let selection = read(runs).unwrap();
        selection
            .judge_commit_checks(CommitChecks { sha, checks }, &required)
            .unwrap()
    }
    fn job(id: u64, attempt: u64, name: &str, conclusion: &str) -> Value {
        json!({"id":id,"name":name,"run_id":20,"run_attempt":attempt,"head_sha":HEAD,
            "status":"completed","conclusion":conclusion})
    }

    #[test]
    fn task_3879_jobless_cancelled_run_is_no_evidence() {
        // PR 4391 run 45099765934 attempt 1: cancelled before any job existed.
        const ID: u64 = 45099765934;
        let mut jobless = run(ID, "", "cancelled");
        jobless["fixture_jobs"] = json!([]);
        for fast in [10, ID + 1] {
            let runs = [run(fast, "fast", "success"), jobless.clone()];
            assert_eq!(read(&runs).unwrap().selected[0].tier, "FAST");
            assert_eq!(judge(&runs, vec![]), CommitCi::Green, "FAST run {fast}");
        }
        assert!(matches!(judge(&[jobless.clone()], vec![]),
            CommitCi::Failed(names) if names[0].contains("run 45099765934 attempt 1 tier unavailable")));
        let red = [run(10, "fast", "failure"), jobless];
        assert!(matches!(judge(&red, vec![]), CommitCi::Failed(_)));
    }

    #[test]
    fn task_3879_rerun_of_failed_jobs_keeps_earlier_successes() {
        let mut rerun = run(20, "", "success");
        rerun["run_attempt"] = 2.into();
        rerun["fixture_attempts"] = json!({"1": [
            job(1, 1, "ci-tier: fast", "success"), job(2, 1, "CI (fast gates)", "success"),
            job(3, 1, "CI (fast compile)", "failure"), job(4, 1, CI_AGGREGATOR_CHECK, "failure"),
        ]});
        rerun["fixture_jobs"] = json!([
            job(5, 2, "CI (fast compile)", "success"),
            job(6, 2, CI_AGGREGATOR_CHECK, "success"),
        ]);
        let picked = read(std::slice::from_ref(&rerun)).unwrap();
        let ids: Vec<_> = picked.selected[0].jobs.iter().map(|j| &j["id"]).collect();
        assert_eq!(picked.selected[0].tier, "FAST");
        assert_eq!(ids, [5, 6, 1, 2]);
        assert_eq!(judge(&[rerun], vec![]), CommitCi::Green);
    }

    #[test]
    fn task_3879_red_tiered_job_in_a_rerun_still_refuses() {
        let earlier = [
            job(1, 1, "ci-tier: fast", "success"),
            job(2, 1, "CI (fast gates)", "success"),
            job(3, 1, "CI (fast compile)", "success"),
            job(4, 1, CI_AGGREGATOR_CHECK, "success"),
        ];
        // Red in the latest attempt, whether or not the run reports it.
        for (conclusion, build) in [("failure", "failure"), ("success", "success")] {
            let mut rerun = run(20, "", conclusion);
            rerun["run_attempt"] = 2.into();
            rerun["fixture_attempts"] = json!({"1": earlier});
            rerun["fixture_jobs"] = json!([
                job(5, 2, "CI (fast compile)", "failure"),
                job(6, 2, CI_AGGREGATOR_CHECK, build),
            ]);
            assert!(matches!(judge(&[rerun], vec![]),
                CommitCi::Failed(names) if names.iter().any(|n| n.starts_with("CI (fast compile)"))));
        }
        // Red in attempt 2 and not re-run in attempt 3: attempt 1's success never wins.
        let mut rerun = run(20, "", "success");
        rerun["run_attempt"] = 3.into();
        rerun["fixture_attempts"] = json!({"1": earlier, "2": [
            job(7, 2, "CI (fast gates)", "failure"), job(8, 2, CI_AGGREGATOR_CHECK, "failure"),
        ]});
        rerun["fixture_jobs"] = json!([job(9, 3, CI_AGGREGATOR_CHECK, "success")]);
        assert!(matches!(judge(&[rerun], vec![]),
            CommitCi::Failed(names) if names.iter().any(|n| n.starts_with("CI (fast gates)"))));
    }

    // trace:STORY-3607 | ai:codex
    #[test]
    fn story_3607_rerun_inherited_failure_pending() {
        let mut rerun = run(20, "full", "in_progress");
        rerun["run_attempt"] = 2.into();
        rerun["fixture_attempts"] = json!({"1": [
            job(1, 1, "ci-tier: full", "success"),
            job(2, 1, "CI (unit)", "failure"),
            job(3, 1, CI_AGGREGATOR_CHECK, "failure"),
        ]});
        let mut queued = job(4, 2, CI_AGGREGATOR_CHECK, "success");
        queued["status"] = "queued".into();
        queued["conclusion"] = Value::Null;
        let mut running = job(5, 2, "CI (unit)", "success");
        running["status"] = "in_progress".into();
        running["conclusion"] = Value::Null;

        for shard_listed in [false, true] {
            rerun["fixture_jobs"] = if shard_listed {
                json!([running, queued])
            } else {
                json!([queued])
            };
            let selection = read(std::slice::from_ref(&rerun)).unwrap();
            let selected = &selection.selected[0];
            if !shard_listed {
                assert!(selected.jobs.iter().any(|job| {
                    job["name"] == "CI (unit)"
                        && job["run_attempt"] == 1
                        && job["conclusion"] == "failure"
                }));
            }
            let verdict = judge(std::slice::from_ref(&rerun), vec![]);
            assert!(
                matches!(verdict, CommitCi::Pending(_)),
                "shard_listed={shard_listed}: {verdict:?}"
            );
            let rows = selected.rows().unwrap();
            assert!(rows.iter().all(|row| row.bucket == "pending"), "{rows:?}");
        }

        rerun["status"] = "completed".into();
        for conclusion in ["success", "failure"] {
            rerun["conclusion"] = conclusion.into();
            rerun["fixture_jobs"] = json!([
                job(5, 2, "CI (unit)", conclusion),
                job(4, 2, CI_AGGREGATOR_CHECK, conclusion),
            ]);
            let verdict = judge(std::slice::from_ref(&rerun), vec![]);
            if conclusion == "success" {
                assert_eq!(verdict, CommitCi::Green);
            } else {
                assert!(
                    matches!(&verdict, CommitCi::Failed(names)
                    if names.iter().any(|name| name.starts_with("CI (unit)"))),
                    "{verdict:?}"
                );
            }
        }
    }

    #[test]
    fn task_3879_untiered_failure_names_its_run_attempt() {
        let mut audit = run(42, "", "cancelled");
        audit["path"] = ".github/workflows/audit.yml".into();
        audit["run_attempt"] = 2.into();
        audit["fixture_jobs"] = json!([]);
        let check = |outcome| CommitCheck {
            name: "audit".into(),
            outcome,
            run_id: Some("42".into()),
            workflow_id: None,
            cancelled: outcome == CheckOutcome::Failed,
            job_id: Some(7),
            run_attempt: Some(2),
            run_in_progress: false,
        };
        let runs = [audit, run(10, "fast", "success")];
        let detail =
            "run 42 conclusion cancelled (attempt 2, check cancelled, supersession unavailable)";
        assert_eq!(
            judge(&runs, vec![check(CheckOutcome::Failed)]),
            CommitCi::Failed(vec![format!("audit ({detail})")])
        );
        // Reporting only: the untiered check is not made required.
        assert_eq!(
            judge(&runs, vec![check(CheckOutcome::Passed)]),
            CommitCi::Green
        );
    }
}
