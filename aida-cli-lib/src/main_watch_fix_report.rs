// trace:TASK-HOME-2144 | ai:codex
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
};

use crate::forge::{latest_per_name, CheckOutcome, CommitCheck, CommitChecks, WatchAttempt};
use crate::landing_policy::{LandingPolicy, Origin, MERGE_HOLD_GATE};
use crate::main_watch::{
    append_to, event, journal_file, land_dir, pass_budget_spent, read_state_file, sync_state_dir,
    try_lock_file, write_state_file, Commit, Episode, Event, Live, Ports, State, BATCH,
    JOURNAL_FILE, STATE_FILE,
};

const STATE: &str = "fix-report.json";
const JOURNAL: &str = "fix-report.jsonl";
const SAVE_FAILED: &str = "saving the report's entry failed";
const WATCH_RESERVE: u128 = 300;
const CALLS_PER_COMMIT: u128 = 12;

fn call_shortfall(remaining: u64, limit: u64, reads: usize) -> Option<u128> {
    let needed = u128::from(limit).div_ceil(5) + WATCH_RESERVE + reads as u128 * CALLS_PER_COMMIT;
    (remaining > limit || u128::from(remaining) < needed).then_some(needed)
}

// trace:TASK-4350 | ai:codex
fn check_budget(ports: &impl ReportPorts, reads: usize) -> Result<Option<u64>> {
    if let Some((remaining, limit)) = ports.core_budget()? {
        if let Some(needed) = call_shortfall(remaining, limit, reads) {
            anyhow::bail!("GitHub core budget {remaining}/{limit} remaining; need {needed}");
        }
        return Ok(Some(remaining - limit.div_ceil(5) - WATCH_RESERVE as u64));
    }
    Ok(None)
}

type EpisodeId = (String, DateTime<Utc>);

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum EndCount {
    #[serde(rename = "unknown")]
    Unknown,
    #[serde(untagged)]
    Known(usize),
}

#[derive(Default, Serialize, Deserialize)]
struct ReportState {
    episode: Option<EpisodeId>,
    wait: Option<(String, DateTime<Utc>)>,
    ends_seen: Option<EndCount>,
    #[serde(default)]
    closing: VecDeque<ClosingEpisode>,
}

// trace:TASK-4350 | ai:codex
#[derive(Serialize, Deserialize)]
struct ClosingEpisode {
    episode: EpisodeId,
    ends_seen: Option<EndCount>,
    noticed: DateTime<Utc>,
}

pub(crate) trait ReportPorts {
    fn now(&self) -> DateTime<Utc>;
    fn core_budget(&self) -> Result<Option<(u64, u64)>>;
    fn tip(&mut self) -> Result<String>;
    fn reachable(&self, commit: &str, tip: &str) -> Result<bool>;
    fn history(&mut self, tip: &str) -> Result<Vec<Commit>>;
    fn checks(&mut self, sha: &str, required: &[String]) -> Result<CommitChecks>;
    fn policy_at(&mut self, sha: &str) -> Result<LandingPolicy>;
    fn is_host(&self, host: &str) -> Result<bool>;
    fn attempt(&self, sha: &str, check: &CommitCheck, attempt: u64) -> Result<WatchAttempt>;
}

impl ReportPorts for Live {
    fn now(&self) -> DateTime<Utc> {
        Ports::now(self)
    }

    fn core_budget(&self) -> Result<Option<(u64, u64)>> {
        crate::forge::report_core_budget(&self.root, self.forge.kind())
    }

    fn tip(&mut self) -> Result<String> {
        Ports::recent(self, 1)?
            .pop()
            .map(|c| c.sha)
            .context("no remote tip")
    }

    fn reachable(&self, commit: &str, tip: &str) -> Result<bool> {
        self.report_reachable(commit, tip)
    }

    fn history(&mut self, tip: &str) -> Result<Vec<Commit>> {
        self.log(&[&format!("--max-count={BATCH}"), tip])
    }

    fn checks(&mut self, sha: &str, required: &[String]) -> Result<CommitChecks> {
        self.forge.report_commit_checks(sha, required)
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
        let _requests = crate::forge::limit_report_requests(check_budget(ports, 1)?);
        let response = ports
            .checks(sha, required)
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
            ensure!(
                check.run_id.is_some() || check.outcome != CheckOutcome::Pending,
                "unverified pending check {name} on {sha}"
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
    if pass_budget_spent() {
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
            fresh.episode == watch.episode
                && fresh.last_green == watch.last_green
                && !pass_budget_spent(),
            "watch episode or pass budget changed"
        );
        Ok(())
    };
    let changed = state.episode != active;
    let mut counted = Ok(());
    if changed || active.is_some() {
        if changed {
            if let Some(episode) = state.episode.take() {
                state.closing.push_back(ClosingEpisode {
                    episode,
                    ends_seen: state.ends_seen,
                    noticed: now,
                });
            }
            state.wait = None;
        }
        let previous = state.ends_seen.filter(|_| !changed);
        let ends_seen = active.as_ref().map(|episode| {
            let count = (|| -> Result<usize> {
                let journal = journal_file(&land, JOURNAL_FILE)?;
                let fresh: State = read_state_file(&land, STATE_FILE)?;
                ensure!(
                    fresh.episode == watch.episode && fresh.pending == watch.pending,
                    "watch changed while counting red ends"
                );
                let source_at = watch.episode.as_ref().and_then(|e| e.source_at);
                prior_ends(&journal, &watch.pending, episode, source_at)
            })()
            .with_context(|| format!("counting prior ends for {} in {JOURNAL_FILE}", episode.0));
            match count {
                Ok(seen) => match previous {
                    Some(EndCount::Known(saved)) => EndCount::Known(saved.max(seen)),
                    _ => EndCount::Known(seen),
                },
                Err(error) => {
                    counted = Err(error);
                    previous.unwrap_or(EndCount::Unknown)
                }
            }
        });
        state.episode = active;
        if state.closing.len() > 20 {
            let oldest = (0..state.closing.len())
                .min_by_key(|&i| state.closing[i].episode.1)
                .unwrap();
            let dropped = state.closing.remove(oldest).unwrap().episode.0;
            eprintln!("fix-item report: dropped unproven close for {dropped}");
        }
        if changed || state.ends_seen != ends_seen {
            state.ends_seen = ends_seen;
            write_state_file(&land, STATE, &state)?;
        }
    }

    // The active red goes first, so that an old one can't use up its budget.
    // trace:TASK-4350 | ai:codex
    let tracked = track(
        &land, &mut state, &watch, ports, &tip, &policy, &events, now, verify,
    );
    let closed = state.closing.pop_front().map_or(Ok(()), |closing| {
        let (red, opened) = &closing.episode;
        let result = (|| -> Result<Option<Event>> {
            let mut cleared = event(now, "fix_item_cleared", red);
            cleared.id = format!("fix-item-cleared-{red}-{}", opened.to_rfc3339());
            if events.iter().any(|e| e.id == cleared.id) {
                return Ok(None);
            }
            let ends = journal_file(&land, JOURNAL_FILE)?;
            let end = journaled_end(&ends, &watch.pending, &closing)?;
            let ended = if let Some(sha) = &end.sha {
                prove_green(ports, sha, &policy.ci_gated_checks)?;
                end.at
            } else if !ports.reachable(red, &tip)? {
                closing.noticed
            } else {
                let green = watch.last_green.as_deref().context("no last green")?;
                ensure!(
                    ports.reachable(green, &tip)? && ports.reachable(red, green)?,
                    "last green commit does not prove recovery on the pinned branch"
                );
                prove_green(ports, green, &policy.ci_gated_checks)?;
                closing.noticed
            };
            let due_id = format!("fix-item-due-{red}");
            cleared.reason = Some(
                match events.iter().find(|e| e.id == due_id && e.at >= *opened) {
                    Some(due) => {
                        let end = if ended < due.at {
                            closing.noticed
                        } else {
                            ended
                        };
                        let seconds = (end - due.at).num_seconds().max(0);
                        format!("fix item was due for {seconds} seconds")
                    }
                    None => "fix item was not due".into(),
                },
            );
            verify(ports)?;
            Ok(Some(cleared))
        })()
        .with_context(|| format!("the end of old red {red} is not proven"))
        .and_then(|entry| {
            entry.map_or(Ok(()), |entry| {
                save_entry(&land, &entry).with_context(|| {
                    format!("the end of old red {red} is proven, but {SAVE_FAILED}")
                })
            })
        });
        if result.is_err() {
            state.closing.push_back(closing);
        }
        combine(result, write_state_file(&land, STATE, &state))
    });

    let outcome = match tracked {
        Ok(true) => "reported",
        Ok(false) => "not due yet",
        Err(ref error) if error.is::<DueSaveFailed>() => "is due",
        Err(_) => "could not be checked",
    };
    combine(combine(tracked.map(drop), counted), closed).with_context(|| {
        CurrentRed(watch.episode.as_ref().map_or_else(
            || "no current red".into(),
            |episode| format!("current red {} {outcome}", episode.red_sha),
        ))
    })
}

#[derive(Debug)]
struct CurrentRed(String);

#[derive(Debug)]
struct DueSaveFailed;

impl std::fmt::Display for DueSaveFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(SAVE_FAILED)
    }
}

impl std::fmt::Display for CurrentRed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) fn report_note(error: anyhow::Error) -> String {
    if error.is::<CurrentRed>() {
        format!("red-main watch: {error:#}")
    } else {
        format!("red-main watch: nothing reported: {error:#}")
    }
}

#[allow(clippy::too_many_arguments)]
fn track<P: ReportPorts>(
    land: &Path,
    state: &mut ReportState,
    watch: &State,
    ports: &mut P,
    tip: &str,
    policy: &LandingPolicy,
    events: &[Event],
    now: DateTime<Utc>,
    verify: impl FnOnce(&mut P) -> Result<()>,
) -> Result<bool> {
    let Some(episode) = watch.episode.as_ref() else {
        return Ok(false);
    };
    let red = &episode.red_sha;
    let key = format!("fix-item-due-{red}");
    if events.iter().any(|e| e.id == key) {
        return Ok(true);
    }
    let commits = ports.history(tip)?;
    ensure!(
        commits.first().is_some_and(|c| c.sha == tip),
        "history does not start at the pinned tip"
    );
    let end = commits
        .iter()
        .position(|c| &c.sha == red)
        .context("red commit absent from bounded history")?;
    let commits = &commits[..=end];
    let pin = if let Some((pin, _)) = &state.wait {
        let Some(index) = commits.iter().rev().position(|c| c.sha == *pin) else {
            state.wait = None;
            write_state_file(land, STATE, state)?;
            anyhow::bail!("tip pinned for report wait left branch; reset wait");
        };
        index
    } else {
        commits.len() - 1
    };
    check_budget(ports, 2 * commits.len())?;
    let (readings, repeat) = inspect(ports, commits, &policy.ci_gated_checks, episode)?;
    if readings.iter().any(|r| r.kind == ResultKind::Green) {
        if state.wait.take().is_some() {
            write_state_file(land, STATE, state)?;
        }
        return Ok(false);
    }
    let Some(repeat) = repeat else {
        return Ok(false);
    };
    if state.wait.is_none() {
        state.wait = Some((tip.to_owned(), now));
        write_state_file(land, STATE, state)?;
    }
    let (_, since) = state.wait.as_ref().context("missing report wait")?;
    if readings
        .iter()
        .rev()
        .find(|r| r.kind != ResultKind::Pending)
        .is_none_or(|r| r.kind != ResultKind::Red)
        || (readings[pin].kind == ResultKind::Pending && now - *since < Duration::minutes(60))
    {
        return Ok(false);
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
    save_entry(land, &due).context(DueSaveFailed)?;
    Ok(true)
}

fn save_entry(land: &Path, entry: &Event) -> Result<()> {
    append_to(land, JOURNAL, entry)?;
    sync_state_dir(land)
}

fn combine(first: Result<()>, second: Result<()>) -> Result<()> {
    match (first, second) {
        (Err(first), Err(second)) => anyhow::bail!("{first:#}; {second:#}"),
        (first, second) => first.and(second),
    }
}

// trace:TASK-4350 | ai:codex
fn journaled_end<'a>(
    journal: &'a [Event],
    pending: &[Event],
    closing: &ClosingEpisode,
) -> Result<&'a Event> {
    let (red, opened) = &closing.episode;
    let mut ends = journal
        .iter()
        .enumerate()
        .filter(|(_, e)| e.event == "red_end" && e.red_sha == *red);
    let mut matching = ends.clone().filter(|(_, e)| e.opened_at == Some(*opened));
    if let Some((_, end)) = matching.next() {
        ensure!(matching.next().is_none(), "ambiguous red_end for episode");
        return Ok(end);
    }

    let missing = if matches!(closing.ends_seen, Some(EndCount::Unknown)) {
        "opening end count is unknown because the watch journal could not be read"
    } else {
        "missing or ambiguous red_end"
    };
    // Without an episode identity, only a sole committed legacy end can prove a close.
    let (index, legacy) = ends
        .next()
        .filter(|(_, e)| e.opened_at.is_none())
        .context(missing)?;
    ensure!(
        ends.next().is_none() && !matches!(closing.ends_seen, Some(EndCount::Known(1..))),
        "{missing}"
    );
    if !matches!(closing.ends_seen, Some(EndCount::Known(0))) {
        let committed_ids: BTreeSet<_> = journal.iter().map(|e| e.id.as_str()).collect();
        let uncommitted = pending
            .iter()
            .filter(|e| e.id.is_empty() || !committed_ids.contains(e.id.as_str()));
        ensure!(
            !journal[index + 1..].iter().chain(uncommitted).any(|e| {
                e.red_sha == *red && matches!(e.event.as_str(), "red_start" | "red_end")
            }),
            "{missing}"
        );
    }
    Ok(legacy)
}

// trace:TASK-4350 | ai:codex
fn prior_ends(
    journal: &[Event],
    pending: &[Event],
    (red, opened): &EpisodeId,
    source_at: Option<DateTime<Utc>>,
) -> Result<usize> {
    let mut seen = BTreeSet::new();
    let mut ends = 0;
    let mut legacy_start = false;
    for e in journal.iter().chain(pending).filter(|e| e.red_sha == *red) {
        if !e.id.is_empty() && !seen.insert(e.id.as_str()) {
            continue;
        }
        match e.event.as_str() {
            "red_start" => {
                if e.opened_at == Some(*opened) {
                    return Ok(ends);
                }
                // Legacy starts were stamped with the red commit time.
                legacy_start = e.opened_at.is_none() && source_at.is_none_or(|at| e.at == at);
            }
            "red_end" => {
                legacy_start = false;
                ends += 1;
            }
            _ => {}
        }
    }
    if legacy_start {
        return Ok(ends);
    }
    anyhow::bail!("{JOURNAL_FILE} does not hold the start of this red")
}

fn prove_green(ports: &mut impl ReportPorts, sha: &str, names: &[String]) -> Result<()> {
    let _requests = crate::forge::limit_report_requests(check_budget(ports, 1)?);
    let ci = ports.checks(sha, names)?;
    let latest = latest_per_name(&ci.checks);
    let mut required = names
        .iter()
        .filter(|name| name.as_str() != MERGE_HOLD_GATE)
        .peekable();
    ensure!(
        ci.sha == sha
            && required.peek().is_some()
            && required.all(|name| latest
                .iter()
                .filter(|c| c.name == *name)
                .map(|c| c.outcome == CheckOutcome::Passed && !c.run_in_progress)
                .eq([true])),
        "closing CI on {sha} is not proven green"
    );
    Ok(())
}

fn verify_tip(ports: &mut impl ReportPorts, tip: &str) -> Result<()> {
    ensure!(ports.tip()? == tip, "remote tip changed");
    authorized_policy(ports, tip)?;
    Ok(())
}
