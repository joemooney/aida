// trace:TASK-HOME-2147 | ai:codex
use crate::forge::{tier_runs, CI_AGGREGATOR_CHECK};
use crate::process_retry::RetryEtxtbsy;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::{cmp::Reverse, collections::BTreeSet, path::Path, process::Command, time::Duration};
use std::{collections::BTreeMap, io::BufRead, time::Instant};

pub(crate) struct MainCiState {
    pub green: bool,
    // A failed run or job ordered before the deciding build.
    pub newer_red_job: bool,
    pub commits_since_green: Option<usize>,
}

pub(crate) fn read<F>(root: &Path, branch: &str, tip: &str, mut api: F) -> Result<MainCiState>
where
    F: FnMut(&str) -> Result<Vec<u8>>,
{
    let sha = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    ensure!(sha(tip) && !branch.is_empty(), "invalid branch or SHA");
    let query = crate::landing_health::path_segment(branch);
    let path = format!("actions/workflows/ci.yml/runs?branch={query}&event=push&per_page=50");
    let page: Value = serde_json::from_slice(&api(&path)?)?;
    let rows = page["workflow_runs"].as_array().context("no CI runs")?;
    let expected = page["total_count"].as_u64().map(|n| n.min(50));
    ensure!(Some(rows.len() as u64) == expected, "invalid CI run page");
    let mut runs = BTreeMap::<_, Vec<_>>::new();
    let (mut ids, mut numbers) = (BTreeSet::new(), BTreeSet::new());
    for row in rows {
        let positive = |key: &str| row[key].as_u64().filter(|&n| n > 0);
        let coords = ["id", "run_attempt", "run_number"].map(positive);
        let [Some(id), Some(attempt), Some(number)] = coords else {
            bail!("invalid CI run coordinates");
        };
        let head = row["head_sha"].as_str().unwrap_or_default();
        ensure!(sha(head), "invalid CI SHA");
        ensure!(row["event"] == "push", "wrong CI event");
        ensure!(row["head_branch"] == branch, "wrong CI branch");
        ensure!(row["path"] == ".github/workflows/ci.yml", "wrong CI path");
        ensure!(ids.insert(id) && numbers.insert(number), "duplicate CI run");
        let state = tier_runs::outcome(row)?;
        let finished = row["status"] == "completed" && state != "cancelled";
        let run = (Reverse(number), id, attempt, head, state, finished);
        runs.entry(head.to_ascii_lowercase()).or_default().push(run);
    }
    let mut runs = read_history(root, tip, runs)?;
    runs.sort_unstable_by_key(|(distance, run)| (*distance, run.0));
    let failed = |state: &str| matches!(state, "failure" | "timed_out" | "startup_failure");
    let mut newer_red_job = false;
    for (distance, (_, id, attempt, head, state, finished)) in runs.into_iter().take(10) {
        let path = format!("actions/runs/{id}/attempts/{attempt}/jobs");
        let (mut summary, mut tier, mut shards) = (None, None, Vec::new());
        // trace:STORY-3607 | ai:codex
        let mut red = finished && state != "success";
        let mut job_ids = BTreeSet::new();
        for job in tier_runs::list(&path, "jobs", &mut api)? {
            let job_head = job["head_sha"].as_str().unwrap_or_default();
            ensure!(job["run_id"] == id, "wrong CI job run");
            ensure!(job_head.eq_ignore_ascii_case(head), "wrong CI job SHA");
            ensure!(
                job.get("run_attempt").is_none_or(|value| value == attempt),
                "wrong CI job attempt"
            );
            let job_id = job["id"].as_u64().context("missing CI job ID")?;
            ensure!(
                job_id > 0 && job_ids.insert(job_id),
                "invalid or duplicate CI job ID"
            );
            let name = job["name"].as_str().context("missing CI job name")?;
            let status = tier_runs::outcome(&job)?;
            let success = status == "success";
            red |= failed(status) && (finished || name != CI_AGGREGATOR_CHECK);
            match name {
                CI_AGGREGATOR_CHECK => {
                    ensure!(
                        !(finished && state == "success") || job["status"] == "completed",
                        "unfinished Build job in successful CI run"
                    );
                    ensure!(summary.replace(success).is_none(), "duplicate CI summary");
                }
                "ci-tier: full" | "ci-tier: fast" => {
                    let full = name == "ci-tier: full" && success;
                    ensure!(tier.replace(full).is_none(), "duplicate CI tier");
                }
                "CI (fast gates)" | "CI (fast compile)" => (),
                _ if name.starts_with("CI (") && name.ends_with(')') => {
                    let steps = match &job["steps"] {
                        Value::Null => &[][..],
                        Value::Array(steps) => steps.as_slice(),
                        _ => bail!("invalid CI shard steps"),
                    };
                    for step in steps {
                        let name = step["name"].as_str().unwrap_or_default();
                        ensure!(!name.trim().is_empty(), "missing CI shard step name");
                    }
                    let mut docs = steps
                        .iter()
                        .filter(|s| s["name"] == "CI docs-only short-circuit");
                    let skipped = if let Some(step) = docs.next() {
                        ensure!(docs.next().is_none(), "duplicate CI docs-only step");
                        ensure!(
                            step["status"] == "completed" || step["conclusion"].is_null(),
                            "unfinished CI docs-only step has a conclusion"
                        );
                        tier_runs::outcome(step)? == "skipped"
                    } else {
                        false
                    };
                    shards.push((skipped, success));
                }
                _ => (),
            }
        }
        red |= state == "cancelled" && summary == Some(true);
        let full = finished && tier == Some(true) && summary.is_some();
        let built = full && !shards.is_empty() && shards.iter().all(|shard| shard.0);
        let passed = summary == Some(true) && shards.iter().all(|shard| shard.1);
        if built {
            let green = !red && state == "success" && passed;
            return Ok(MainCiState {
                green,
                newer_red_job,
                commits_since_green: green.then_some(distance),
            });
        }
        newer_red_job |= red;
    }
    bail!("no deciding main CI run within search limits")
}

// trace:TASK-HOME-2148 | ai:codex
pub(crate) fn read_history<T>(
    root: &Path,
    tip: &str,
    runs: BTreeMap<String, Vec<T>>,
) -> Result<Vec<(usize, T)>> {
    use std::{io, process::Stdio, sync::mpsc, thread};
    let limit = crate::forge_lookup::remaining_call_budget(Duration::from_secs(15))?;
    let deadline = Instant::now() + limit;
    let mut git = Command::new("git");
    git.current_dir(root).env("GIT_NO_REPLACE_OBJECTS", "1");
    git.args(["rev-list", "--first-parent", tip]);
    git.process_group(0);
    let mut child = git
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_retrying_etxtbsy()?;
    let stdout = child.stdout.take().unwrap();
    let (send, receive) = mpsc::sync_channel(16);
    let reader = thread::Builder::new().spawn(move || {
        for line in io::BufReader::new(stdout).lines() {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let placed = reader.context("start CI history reader").and_then(|_| {
        let lines = std::iter::from_fn(|| match remaining() {
            left if left.is_zero() => Some(Err(io::ErrorKind::TimedOut.into())),
            left => match receive.recv_timeout(left) {
                Ok(line) => Some(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
                Err(mpsc::RecvTimeoutError::Timeout) => Some(Err(io::ErrorKind::TimedOut.into())),
            },
        });
        place_runs(lines, tip, runs)
    });
    let stopped = !matches!(placed, Ok((_, false)));
    let status = loop {
        if stopped || remaining().is_zero() {
            crate::bounded_process::kill_process_group(child.id());
            break child.wait();
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => thread::sleep(remaining().min(Duration::from_millis(5))),
            Err(err) => {
                crate::bounded_process::kill_process_group(child.id());
                let _ = child.wait();
                break Err(err);
            }
        }
    };
    drop(receive);
    ensure!(Instant::now() < deadline, "CI history timed out");
    let status = status?;
    let (runs, _) = placed?;
    let intentionally_killed = stopped && status.signal() == Some(libc::SIGKILL);
    ensure!(status.success() || intentionally_killed, "unreadable tip");
    Ok(runs)
}

// trace:TASK-HOME-2148 | ai:codex
fn place_runs<T>(
    mut commits: impl Iterator<Item = std::io::Result<String>>,
    tip: &str,
    mut runs: BTreeMap<String, Vec<T>>,
) -> Result<(Vec<(usize, T)>, bool)> {
    let first = commits.next().context("unreadable tip")??;
    ensure!(first.eq_ignore_ascii_case(tip), "wrong tip");
    let mut placed = Vec::new();
    for (distance, commit) in std::iter::once(Ok(first)).chain(commits).enumerate() {
        let commit = commit?;
        if let Some(at_commit) = runs.remove(&commit.to_ascii_lowercase()) {
            placed.extend(at_commit.into_iter().map(|run| (distance, run)));
        }
        if placed.len() >= 10 || runs.is_empty() {
            return Ok((placed, true));
        }
    }
    Ok((placed, false))
}

// trace:TASK-b6b1278890774ef993d2ebc327862470-2147.AC1 | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-2147.AC2 | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-2147.AC3 | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-2147.AC4 | ai:codex
#[cfg(test)]
#[cfg(target_os = "linux")]
pub(crate) fn recorded_main_runs() {
    use serde_json::json;
    for (heads, reads, placed) in [
        ((0..11).collect::<Vec<_>>(), 10, 10),
        ([0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 2].to_vec(), 2, 11),
        (vec![0, 2], 3, 2),
        (vec![0, 20], 12, 1),
    ] {
        let mut runs = BTreeMap::<_, Vec<_>>::new();
        for head in heads {
            runs.entry(head.to_string()).or_default().push(());
        }
        let mut consumed = 0;
        let commits = (0..12)
            .inspect(|_| consumed += 1)
            .map(|head| Ok(head.to_string()));
        let (runs, _) = place_runs(commits, "0", runs).unwrap();
        assert_eq!((consumed, runs.len()), (reads, placed));
    }
    let repo = tempfile::tempdir().unwrap();
    let setup = r#"git init -q --template= --object-format=sha1
        git config user.name CI && git config user.email ci@example.test
        tree=$(git mktree </dev/null)
        base=$(git -c maintenance.auto=false -c gc.auto=0 commit-tree "$tree" -m base)
        side=$(git -c maintenance.auto=false -c gc.auto=0 commit-tree "$tree" -p "$base" -m side)
        second=$(git -c maintenance.auto=false -c gc.auto=0 commit-tree "$tree" -p "$base" -m second)
        third=$(git -c maintenance.auto=false -c gc.auto=0 commit-tree "$tree" -p "$second" -m third)
        tip=$(git -c maintenance.auto=false -c gc.auto=0 commit-tree "$tree" -p "$third" -p "$side" -m tip)
        printf '%s\n' "$tip"
        printf '%s\n' "$third" "$second" "$base" "$side"
        {
            for i in $(seq 201); do
                printf 'commit refs/heads/deep\ncommitter CI <ci@example.test> 1 +0000\ndata 4\ndeep\n'
                if [ "$i" = 1 ]; then printf 'from %s\n' "$tip"; fi
                printf '\n'
            done
        } | git -c maintenance.auto=false -c gc.auto=0 fast-import --quiet
        git rev-parse refs/heads/deep
    "#;
    let mut git = Command::new("sh");
    git.current_dir(repo.path()).args(["-ec", setup]);
    let seed = git.output().unwrap();
    assert!(seed.status.success());
    let heads: Vec<_> = std::str::from_utf8(&seed.stdout).unwrap().lines().collect();
    let green = |distance| Some((true, false, Some(distance)));
    let newer_red = Some((true, true, Some(1)));
    let red_build = Some((false, false, None));
    let pending = "in_progress/success";
    let cases: &[(&[&str], _, _)] = &[
        (&["green"], green(0), 2),
        (&[pending, pending, pending, "green"], green(3), 5),
        (&["cancelled/cancelled", "green"], green(1), 3),
        (&["cancelled/failure", "green"], newer_red, 3),
        (&["in_progress/failure", "green"], newer_red, 3),
        (&["in_progress/failure"], None, 2),
        (&["success/timed_out", "green"], red_build, 2),
        (&["failure/failure", "green"], red_build, 2),
        (&["failure/failure missing", "green"], newer_red, 3),
        (&["failure/success missing", "green"], newer_red, 3),
        (&["startup_failure/success", "green"], newer_red, 3),
        (&["timed_out/success", "green"], newer_red, 3),
        (&["skipped summary", "green"], red_build, 2),
        (&["action_required/success", "green"], red_build, 2),
        (&["stale/success", "green"], red_build, 2),
        (&["deep"], green(201), 2),
        (&["docs", "missing step", "green"], green(2), 4),
        (&["docs"], None, 2),
        (&["rerun"], green(0), 2),
        (&["green", "success/failure"], green(0), 2),
        (&["side"], None, 1),
        (&["green", "failure/success"], Some((false, false, None)), 2),
        (&[pending; 50], None, 11),
        (&["green", "bad row"], None, 1),
        (&["duplicate summary"], None, 2),
        (&["duplicate tier"], None, 2),
        (&["wrong attempt", "green"], None, 2),
        (&["duplicate job", "green"], None, 2),
        (&["missing job ID", "green"], None, 2),
        (&["steps object", "green"], None, 2),
        (&["nameless step", "green"], None, 2),
        (&["unfinished summary", "green"], None, 2),
        (&["duplicate step", "green"], None, 2),
        (&["unfinished step conclusion", "green"], None, 2),
        (&["unknown step outcome", "green"], None, 2),
        (&["success/unknown"], None, 2),
        (&["API error"], None, 2),
        (&["failure/empty", "green"], newer_red, 3),
    ];
    let query = "actions/workflows/ci.yml/runs?branch=main%2Fci&event=push&per_page=50";
    for &(kinds, expected, calls) in cases {
        let mut pages = std::collections::BTreeMap::new();
        let runs: Vec<_> = kinds.iter().enumerate().rev().map(|(i, &kind)| {
            let id = 47892126610u64 + i as u64;
            let attempt = if matches!(kind, "rerun" | "wrong attempt") { 2 } else { 1 };
            let head = heads[match kind { "side" => 4, "failure/success" => 0, _ => i.min(3) }];
            let (state, shard) = kind.split_once('/').unwrap_or(("success", "success"));
            let shard = shard.strip_suffix(" missing").unwrap_or(shard);
            let unfinished = matches!(state, "in_progress" | "cancelled");
            let job = |job_id, name, conclusion| json!({"id":job_id,"run_id":id,"run_attempt":attempt,
                "head_sha":head,"name":name,"status":"completed","conclusion":conclusion});
            let build = if unfinished { "failure" } else if kind == "skipped summary" { "skipped" } else { "success" };
            let mut jobs = vec![job(1, CI_AGGREGATOR_CHECK, build), job(2, "ci-tier: full", "success"), job(3, "CI (unit)", shard)];
            if !unfinished && kind != "missing step" && !kind.ends_with(" missing") {
                jobs[2]["steps"] = json!([{"name":"CI docs-only short-circuit","status":"completed",
                    "conclusion":if kind == "docs" { "success" } else { "skipped" }}]);
            }
            match kind {
                "startup_failure/success" | "timed_out/success" | "failure/empty" => jobs.clear(),
                "duplicate summary" => jobs.push(job(4, CI_AGGREGATOR_CHECK, build)),
                "duplicate tier" => jobs.push(job(4, "ci-tier: full", "success")),
                "cancelled/cancelled" => jobs.push(job(4, "((github.event.action", "skipped")),
                "wrong attempt" => jobs[2]["run_attempt"] = json!(1),
                "duplicate job" => jobs.push(job(3, "CI (other)", "success")),
                "missing job ID" => { jobs[2].as_object_mut().unwrap().remove("id"); }
                "steps object" => jobs[2]["steps"] = json!({}),
                "nameless step" => jobs[2]["steps"].as_array_mut().unwrap().push(Value::Null),
                "unfinished summary" => jobs[0]["status"] = json!("in_progress"),
                "duplicate step" => {
                    let steps = jobs[2]["steps"].as_array_mut().unwrap();
                    steps.push(steps[0].clone());
                }
                "unfinished step conclusion" => jobs[2]["steps"][0]["status"] = json!("in_progress"),
                "unknown step outcome" => jobs[2]["steps"][0]["conclusion"] = json!("unknown"),
                _ => (),
            }
            let path = format!("actions/runs/{id}/attempts/{attempt}/jobs?per_page=100&page=1");
            pages.insert(path, json!({"total_count":jobs.len(),"jobs":jobs}));
            let status = if state == "in_progress" { state } else { "completed" };
            json!({"id":id,"run_attempt":attempt,"run_number":i+1,"head_sha":head,"head_branch":"main/ci",
                "event":if kind == "bad row" { "pull_request" } else { "push" },
                "path":".github/workflows/ci.yml","status":status,"conclusion":(status == "completed").then_some(state)})
        }).collect();
        let run_page = json!({"total_count":if kinds.len() == 50 { 2500 } else { kinds.len() },"workflow_runs":runs});
        pages.insert(query.into(), run_page);
        let mut requested = 0;
        let tip = if kinds == ["deep"] {
            heads[5]
        } else {
            heads[0]
        };
        let result = read(repo.path(), "main/ci", tip, |path| {
            requested += 1;
            ensure!(path == query || kinds != ["API error"], "fixture API error");
            let page = pages.remove(path).context("unexpected API request")?;
            Ok(page.to_string().into_bytes())
        });
        let flags = |s: MainCiState| (s.green, s.newer_red_job, s.commits_since_green);
        assert_eq!(result.map(flags).ok(), expected, "{kinds:?}");
        assert_eq!(requested, calls, "{kinds:?}");
    }
}
