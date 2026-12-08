// trace:TASK-HOME-2144 | ai:codex
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

use crate::forge::{latest_per_name, CheckOutcome, CommitCheck, CommitChecks, WatchAttempt};
use crate::landing_policy::{LandingPolicy, Origin, MERGE_HOLD_GATE};
use crate::main_watch::{
    append_to, event, journal_file, land_dir, pass_budget_spent, read_state_file, sync_state_dir,
    try_lock_file, write_state_file, Commit, Episode, Live, Ports, State, BATCH, JOURNAL_FILE,
    STATE_FILE,
};

const STATE: &str = "fix-report.json";
const JOURNAL: &str = "fix-report.jsonl";

type EpisodeId = (String, DateTime<Utc>);

#[derive(Default, Serialize, Deserialize)]
struct ReportState {
    episode: Option<EpisodeId>,
    wait: Option<(String, DateTime<Utc>)>,
}

pub(crate) trait ReportPorts {
    fn now(&self) -> DateTime<Utc>;
    fn in_backoff(&self) -> bool;
    fn tip(&mut self) -> Result<String>;
    fn history(&mut self, tip: &str) -> Result<Vec<Commit>>;
    fn checks(&mut self, sha: &str) -> Result<CommitChecks>;
    fn policy_at(&mut self, sha: &str) -> Result<LandingPolicy>;
    fn is_host(&self, host: &str) -> Result<bool>;
    fn attempt(&self, sha: &str, check: &CommitCheck, attempt: u64) -> Result<WatchAttempt>;
}

impl ReportPorts for Live {
    fn now(&self) -> DateTime<Utc> {
        Ports::now(self)
    }

    fn in_backoff(&self) -> bool {
        self.watcher_backoff().is_some()
    }

    fn tip(&mut self) -> Result<String> {
        Ports::recent(self, 1)?
            .pop()
            .map(|c| c.sha)
            .context("no remote tip")
    }

    fn history(&mut self, tip: &str) -> Result<Vec<Commit>> {
        self.log(&[&format!("--max-count={BATCH}"), tip])
    }

    fn checks(&mut self, sha: &str) -> Result<CommitChecks> {
        Ports::checks(self, sha)
    }

    fn policy_at(&mut self, sha: &str) -> Result<LandingPolicy> {
        crate::landing_policy::load_checked_at(&self.root, sha).map_err(anyhow::Error::msg)
    }

    fn is_host(&self, host: &str) -> Result<bool> {
        let store = self.root.join(".aida-store");
        let Some(node) = aida_core::allocation_authority::clone_node_id(&store)? else {
            return Ok(false);
        };
        Ok(host.eq_ignore_ascii_case(&node)
            && crate::landing_policy::registered_watch_host(&store, &node)?)
    }

    fn attempt(&self, sha: &str, check: &CommitCheck, attempt: u64) -> Result<WatchAttempt> {
        self.forge.watch_attempt(sha, check, attempt)
    }
}

fn authorized_policy(ports: &mut impl ReportPorts, tip: &str) -> Result<LandingPolicy> {
    let policy = ports.policy_at(tip)?;
    ensure!(
        policy.report_fix_item,
        "fix reporting is disabled at the remote tip"
    );
    let host = policy
        .watch_host
        .as_deref()
        .context("remote policy has no watch_host")?;
    ensure!(
        ports.is_host(host)?,
        "this clone is not the registered watch_host {host}"
    );
    ensure!(
        ["required_checks", "required_checks.ci_gated"]
            .iter()
            .all(|key| policy.origin(key) != Origin::Invalid),
        "invalid required checks at the remote tip"
    );
    Ok(policy)
}

#[derive(Debug, PartialEq, Eq)]
enum ResultKind {
    Pending,
    Red,
    Green,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
struct Reading {
    kind: ResultKind,
    checks: Vec<CommitCheck>,
    attempts: Vec<WatchAttempt>,
}

fn failed_job(attempt: &WatchAttempt) -> bool {
    matches!(
        attempt.job_conclusion.as_str(),
        "failure" | "timed_out" | "action_required"
    )
}

fn inspect(
    ports: &mut impl ReportPorts,
    commits: &[Commit],
    required: &[String],
    episode: &Episode,
) -> Result<(Vec<Reading>, Option<(String, CommitCheck)>)> {
    let mut readings = Vec::new();
    let mut failed = BTreeMap::new();
    let mut repeat = None;
    for commit in commits.iter().rev() {
        let sha = &commit.sha;
        let response = ports
            .checks(sha)
            .with_context(|| format!("reading CI on {sha}"))?;
        ensure!(response.sha == *sha, "CI response names a different commit");
        let latest = latest_per_name(&response.checks);
        let mut checks = Vec::new();
        for name in required.iter().filter(|n| n.as_str() != MERGE_HOLD_GATE) {
            let mut matches = latest.iter().filter(|c| c.name == *name);
            let check = matches
                .next()
                .with_context(|| format!("required check {name} absent on {sha}"))?;
            ensure!(
                matches.next().is_none(),
                "ambiguous required check {name} on {sha}"
            );
            ensure!(
                check.run_id.is_none() || check.run_attempt.is_some_and(|n| n > 0),
                "unknown workflow attempt for {name} on {sha}"
            );
            checks.push((*check).clone());
        }
        let mut reading = Reading {
            kind: ResultKind::Other,
            checks,
            attempts: Vec::new(),
        };
        if reading
            .checks
            .iter()
            .any(|c| c.outcome == CheckOutcome::Pending || c.run_in_progress)
        {
            reading.kind = ResultKind::Pending;
        } else if !reading.checks.is_empty()
            && reading
                .checks
                .iter()
                .all(|c| c.outcome == CheckOutcome::Passed)
        {
            reading.kind = ResultKind::Green;
        } else {
            for check in reading
                .checks
                .iter()
                .filter(|c| c.outcome == CheckOutcome::Failed && !c.cancelled)
            {
                let (Some(workflow), Some(run), Some(attempt)) =
                    (&check.workflow_id, &check.run_id, check.run_attempt)
                else {
                    anyhow::bail!("missing workflow evidence for {} on {sha}", check.name);
                };
                let observed = ports.attempt(sha, check, attempt)?;
                ensure!(
                    observed.status == "completed" && failed_job(&observed),
                    "workflow or job result changed on {sha}"
                );
                if observed.conclusion != "cancelled" {
                    reading.kind = ResultKind::Red;
                    let runs = failed
                        .entry((check.name.clone(), workflow.clone()))
                        .or_insert_with(Vec::new);
                    let opening_attempt = (sha == &episode.red_sha)
                        .then(|| episode.attempts.get(run).copied())
                        .flatten();
                    if let Some(first) =
                        opening_attempt.filter(|&first| first > 0 && first < attempt)
                    {
                        let previous = ports.attempt(sha, check, first)?;
                        if previous.status == "completed"
                            && previous.conclusion != "cancelled"
                            && failed_job(&previous)
                        {
                            runs.push((run.clone(), first));
                        }
                        reading.attempts.push(previous);
                    }
                    if runs.iter().any(|prior| prior != &(run.clone(), attempt)) {
                        repeat = Some((sha.clone(), check.clone()));
                    }
                    runs.push((run.clone(), attempt));
                }
                reading.attempts.push(observed);
            }
        }
        readings.push(reading);
    }
    Ok((readings, repeat))
}

pub(crate) fn step(root: &Path, local: &LandingPolicy, ports: &mut impl ReportPorts) -> Result<()> {
    if !local.report_fix_item {
        if let Some(warning) = local
            .warnings
            .iter()
            .find(|w| w.contains("red_main.fix_item"))
        {
            anyhow::bail!("{warning}");
        }
        return Ok(());
    }
    if pass_budget_spent() || ports.in_backoff() {
        return Ok(());
    }
    let tip = ports.tip()?;
    let policy = authorized_policy(ports, &tip)?;
    let land = land_dir(root)?;
    let Some(_lock) = try_lock_file(&land, "fix-report.lock")? else {
        return Ok(());
    };
    let mut state: ReportState = read_state_file(&land, STATE)?;
    let watch: State = read_state_file(&land, STATE_FILE)?;
    let active = watch
        .episode
        .as_ref()
        .map(|e| (e.red_sha.clone(), e.opened_at));
    let events = journal_file(&land, JOURNAL)?;
    let now = ports.now();
    let verify = |ports: &mut _| -> Result<()> {
        verify_tip(ports, &tip)?;
        let fresh: State = read_state_file(&land, STATE_FILE)?;
        ensure!(
            fresh.episode == watch.episode && !pass_budget_spent(),
            "watch episode or pass budget changed"
        );
        Ok(())
    };
    if let Some((red, opened)) = state
        .episode
        .as_ref()
        .filter(|id| Some(*id) != active.as_ref())
    {
        let mut cleared = event(now, "fix_item_cleared", red);
        cleared.id = format!("fix-item-cleared-{red}-{}", opened.to_rfc3339());
        if !events.iter().any(|e| e.id == cleared.id) {
            let ended = journal_file(&land, JOURNAL_FILE)?
                .into_iter()
                .find(|e| e.event == "red_end" && e.red_sha == *red && e.at >= *opened)
                .map_or(now, |e| e.at);
            cleared.reason = Some(
                match events
                    .iter()
                    .find(|e| e.id == format!("fix-item-due-{red}") && e.at >= *opened)
                {
                    Some(due) => format!(
                        "fix item was due for {} seconds",
                        (ended - due.at).num_seconds().max(0)
                    ),
                    None => "fix item was not due".into(),
                },
            );
            verify(ports)?;
            append_to(&land, JOURNAL, &cleared)?;
            sync_state_dir(&land)?;
        }
        state = ReportState::default();
        write_state_file(&land, STATE, &state)?;
        // The next pass starts tracking a replacement episode with fresh evidence.
        return Ok(());
    }
    let Some(episode) = watch.episode.as_ref() else {
        return Ok(());
    };
    if state.episode != active {
        state.episode = active;
        write_state_file(&land, STATE, &state)?;
    }
    let red = &episode.red_sha;
    let key = format!("fix-item-due-{red}");
    if events.iter().any(|e| e.id == key) {
        return Ok(());
    }
    let commits = ports.history(&tip)?;
    ensure!(
        commits.first().is_some_and(|c| c.sha == tip),
        "history does not start at the pinned tip"
    );
    let end = commits
        .iter()
        .position(|c| &c.sha == red)
        .context("red commit absent from bounded history")?;
    let commits = &commits[..=end];
    let (readings, repeat) = inspect(ports, commits, &policy.ci_gated_checks, episode)?;
    if readings.iter().any(|r| r.kind == ResultKind::Green) {
        if state.wait.take().is_some() {
            write_state_file(&land, STATE, &state)?;
        }
        return Ok(());
    }
    let Some(repeat) = repeat else {
        return Ok(());
    };
    if state.wait.is_none() {
        state.wait = Some((tip.clone(), now));
        write_state_file(&land, STATE, &state)?;
    }
    let (pin, since) = state.wait.as_ref().context("missing report wait")?;
    let pin = commits
        .iter()
        .rev()
        .position(|c| &c.sha == pin)
        .context("tip pinned for report wait left branch")?;
    if readings
        .iter()
        .rev()
        .find(|r| r.kind != ResultKind::Pending)
        .is_none_or(|r| r.kind != ResultKind::Red)
        || (readings[pin].kind == ResultKind::Pending && now - *since < Duration::minutes(60))
    {
        return Ok(());
    }

    let fresh = inspect(ports, commits, &policy.ci_gated_checks, episode)?;
    ensure!(
        fresh == (readings, Some(repeat.clone())),
        "deciding CI evidence changed"
    );
    verify(ports)?;
    let mut due = event(now, "fix_item_due", red);
    due.id = key;
    due.sha = Some(repeat.0);
    due.reason = Some(format!(
        "Main has been red for {} min. Required check `{}` failed again.",
        (now - episode.opened_at).num_minutes(),
        repeat.1.name,
    ));
    append_to(&land, JOURNAL, &due)?;
    sync_state_dir(&land)
}

fn verify_tip(ports: &mut impl ReportPorts, tip: &str) -> Result<()> {
    ensure!(ports.tip()? == tip, "remote tip changed");
    authorized_policy(ports, tip)?;
    Ok(())
}
