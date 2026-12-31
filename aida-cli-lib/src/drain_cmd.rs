//! `aida drain` command cluster — `handle_drain_command`, `drain_clear`,
//! and the drain-resume handlers (`handle_drain_resume` + resume probes),
//! extracted from `lib.rs` (SPIKE-78 / STORY-771; pure movement, no
//! behavior change). The no-human gate and `handle_from_pr` stay in
//! `lib.rs`.
// trace:STORY-771 | ai:claude

use crate::process_retry::RetryEtxtbsy;
use crate::{
    agent_output_mode, aida_exe_path, auto_complete, autoprogress, ci_probe_with_forge,
    collect_git_linkage_opts, drain_lock, drain_resume, drain_state, events,
    find_main_worktree_root, handle_tail_cli, last_drain, network_retry, output_format_is_json,
    pr_head_branch, pr_is_merged_with_sink, probe_branch_on_origin, process_probe,
    release_dead_leases_for_resume, resolve_review_surface_forge_first, run_auto_complete, worker,
    BranchOriginProbe, CiProbe, DrainCommand, ResumeEntry, ReviewSurface,
};
use aida_core::{RequirementStatus, Storage};
use anyhow::Context;
use anyhow::Result;
use colored::Colorize;
use serde::{Deserialize, Serialize};

// trace:STORY-1728 | ai:claude
#[path = "drain_cmd_args.rs"]
pub(crate) mod drain_cmd_args;
pub(crate) use drain_cmd_args::*;

const DRAIN_STOP_FILE: &str = "drain-stop.json";
const DRAIN_STOP_ENV: &str = "AIDA_DRAIN_STOP_FILE";

// trace:TASK-4020 | ai:codex
fn exit_after_forge_flush(code: i32) -> ! {
    crate::forge_calls::flush_on_exit();
    std::process::exit(code);
}

// trace:BUG-1822 | ai:codex
fn drain_start_mode_flag(selector: Option<&str>, batch: Option<&str>, once: bool) -> &'static str {
    if selector.is_none() && batch.is_none() && !once {
        "--drain"
    } else {
        "--auto-complete"
    }
}

#[cfg(test)]
mod bug_1822_tests {
    use super::drain_start_mode_flag;

    // trace:TASK-4020.AC1 | ai:codex
    #[test]
    fn resume_flushes() {
        use super::*;
        const CHILD: &str = "AIDA_TEST_DRAIN_RESUME_EXIT";
        if let Some(root) = aida_core::exec_context::Environment::capture().get(CHILD) {
            let _caller = crate::forge_calls::scope("resume-exit-test");
            let root = std::path::Path::new(&root);
            let mut state = drain_state::DrainState::new_single("BUG-1", "resume-exit-test", false);
            state.members[0].pr = Some(1);
            state.write(root).unwrap();
            handle_drain_resume(
                &Storage::new(root.join(".aida-store")),
                "tester",
                None,
                true,
                false,
                None,
                None,
                auto_complete::EscalateMode::Blocks,
                false,
                false,
                false,
                false,
                false,
            );
        }
        let dir = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
        let output =
            std::process::Command::new(crate::aida_bin::current_executable_path().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .arg("--nocapture")
                .current_dir(dir.path())
                .env(CHILD, dir.path())
                .env("AIDA_HOME", dir.path())
                .env("AIDA_TEST_GH_BINARY", "/bin/false")
                .output()
                .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("is still alive."));
        let log = std::fs::read_to_string(dir.path().join(".aida/forge-calls.log")).unwrap();
        assert!(log.ends_with(" resume-exit-test\n"), "{log}");
    }

    #[test]
    fn queue_wide_start_uses_only_the_drain_alias() {
        assert_eq!(drain_start_mode_flag(None, None, false), "--drain");
    }

    #[test]
    fn scoped_starts_use_auto_complete() {
        assert_eq!(
            drain_start_mode_flag(Some("BUG-1"), None, false),
            "--auto-complete"
        );
        assert_eq!(
            drain_start_mode_flag(None, Some("nightly"), false),
            "--auto-complete"
        );
        assert_eq!(drain_start_mode_flag(None, None, true), "--auto-complete");
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DrainStopRequest {
    requested_at_utc: String,
    mode: String,
    pid: Option<u32>,
}

#[cfg(test)]
mod bug_1548_tests {
    use super::*;

    fn recent() -> last_drain::LastDrainOutcome {
        last_drain::LastDrainOutcome {
            shipped: 0,
            shelved: 0,
            skipped: 0,
            findings_to_triage: 0,
            finished_at: "2026-09-22T00:00:00Z".into(),
            acknowledged: false,
            consecutive_idle_runs: 6,
            invocation: Some(last_drain::DrainInvocation {
                pid: 41,
                process_started_at: Some("2026-09-21T23:59:58Z".into()),
                parent_pid: Some(17),
                parent_started_at: Some("2026-09-21T20:00:00Z".into()),
                source: "foreground-process".into(),
            }),
        }
    }

    // Running/stale/none use different base renderers; the recent-finished
    // envelope must remain identical for every supported status verdict.
    // trace:BUG-1548 | ai:codex
    #[test]
    fn recent_finished_json_is_status_independent_and_attributable() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-22T00:03:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let outcome = recent();
        for base in [
            r#"{"status":"none"}"#,
            r#"{"status":"active","pid":41}"#,
            r#"{"status":"stale","pid":41}"#,
        ] {
            let rendered = add_status_context_json(base, Some(&outcome), now, &[]).unwrap();
            let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(value["recent_finished"]["consecutive_idle_runs"], 6);
            assert_eq!(value["recent_finished"]["invocation"]["pid"], 41);
            assert_eq!(value["recent_finished"]["invocation"]["parent_pid"], 17);
        }
    }

    // trace:BUG-1548 | ai:codex
    #[test]
    fn toon_recent_finished_matches_json_fields() {
        let mut rendered = "status: none".to_string();
        append_recent_finished_toon(&mut rendered, &recent());
        assert!(rendered.contains("recent_finished_idle_runs: 6"));
        assert!(rendered.contains("recent_finished_pid: 41"));
        assert!(rendered.contains("recent_finished_parent_pid: 17"));
    }
}

// trace:BUG-1548 | ai:codex
// trace:BUG-3119 | ai:codex
fn add_status_context_json(
    rendered: &str,
    recent: Option<&last_drain::LastDrainOutcome>,
    now: chrono::DateTime<chrono::Utc>,
    directives: &[worker::Directive],
) -> Result<String> {
    let mut value: serde_json::Value = serde_json::from_str(rendered)?;
    if let Some(map) = value.as_object_mut() {
        map.insert("worker_directives_pending".into(), directives.len().into());
        map.insert(
            "worker_directives_next".into(),
            serde_json::json!(directives.first().map(worker::Directive::summary)),
        );
        map.insert(
            "recent_finished".to_string(),
            recent
                .map(|outcome| outcome.status_json(now))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    Ok(serde_json::to_string_pretty(&value)?)
}

// trace:BUG-3119 | ai:codex
fn append_worker_toon(rendered: &mut String, directives: &[worker::Directive]) {
    if let Some(next) = directives.first() {
        rendered.push('\n');
        rendered.push_str(&crate::toon::scalar(
            r#""worker directives pending""#,
            &directives.len().to_string(),
        ));
        rendered.push('\n');
        rendered.push_str(&crate::toon::scalar(
            r#""worker directives next""#,
            &next.summary(),
        ));
    }
}

fn print_worker_human(directives: &[worker::Directive]) {
    if let Some(line) = worker::status_line(directives) {
        println!();
        println!("  {line}");
    }
}

fn append_recent_finished_toon(rendered: &mut String, outcome: &last_drain::LastDrainOutcome) {
    let invocation = outcome.invocation.as_ref();
    for (key, value) in [
        ("recent_finished_at", outcome.finished_at.clone()),
        ("recent_finished_shipped", outcome.shipped.to_string()),
        ("recent_finished_shelved", outcome.shelved.to_string()),
        ("recent_finished_skipped", outcome.skipped.to_string()),
        (
            "recent_finished_idle_runs",
            outcome.consecutive_idle_runs.to_string(),
        ),
        (
            "recent_finished_pid",
            invocation.map(|p| p.pid.to_string()).unwrap_or_default(),
        ),
        (
            "recent_finished_parent_pid",
            invocation
                .and_then(|p| p.parent_pid)
                .map(|p| p.to_string())
                .unwrap_or_default(),
        ),
        (
            "recent_finished_parent_alive",
            invocation
                .and_then(|p| {
                    p.parent_pid.map(|pid| {
                        process_probe::process_identity_is_alive(
                            pid,
                            p.parent_started_at.as_deref(),
                        )
                        .to_string()
                    })
                })
                .unwrap_or_default(),
        ),
    ] {
        rendered.push('\n');
        rendered.push_str(&crate::toon::scalar(key, &value));
    }
}

fn print_recent_finished_human(
    outcome: &last_drain::LastDrainOutcome,
    now: chrono::DateTime<chrono::Utc>,
) {
    let age = outcome
        .age_secs(now)
        .map(last_drain::format_age)
        .unwrap_or_else(|| "recently".to_string());
    println!(
        "Last drain finished {age}: {} shipped, {} shelved, {} skipped; unacknowledged.",
        outcome.shipped, outcome.shelved, outcome.skipped
    );
    if outcome.consecutive_idle_runs > 1 {
        println!(
            "  Warning: {} consecutive idle drains.",
            outcome.consecutive_idle_runs
        );
    }
    if let Some(invocation) = &outcome.invocation {
        print!("  Invocation: {} pid {}", invocation.source, invocation.pid);
        if let Some(parent_pid) = invocation.parent_pid {
            let alive = process_probe::process_identity_is_alive(
                parent_pid,
                invocation.parent_started_at.as_deref(),
            );
            print!(
                ", parent pid {parent_pid} ({})",
                if alive { "alive" } else { "stopped" }
            );
        }
        println!(".");
    } else {
        println!("  Invocation: unavailable (legacy record).");
    }
}

/// `aida drain status` — show the active `aida queue work --auto-complete`
/// drain (STORY-301). Reads `.aida/drain-state.json`, corroborates the recorded
/// orchestrator PID against a liveness probe, and prints the human summary —
/// or `No drain in progress.` (exit 0) when no drain is running. `--clear`
/// removes a stale file left by a crashed orchestrator. trace:STORY-301
// BUG-759: launcher-held drains (`aida burndown run`, `aida queue integrate`)
// hold `.aida/drain.lock` for their entire wall-clock but write no drain-state
// file, so the state-file read alone said "No drain in progress" mid-burndown.
// When the state file is absent (or a stale tombstone) and the lock's pid is
// LIVE, report the drain from the lock instead. trace:BUG-759 | ai:claude
pub(crate) fn handle_drain_command(cmd: &DrainCommand) -> Result<()> {
    match cmd {
        DrainCommand::Start {
            selector,
            project,
            batch,
            once,
            no_human,
            role,
            max_failures,
            max_iterations,
            max_runtime,
            max_tokens,
            json,
            vendor,
            model,
        } => handle_drain_start(
            selector.as_deref(),
            project.as_deref(),
            batch.as_deref(),
            *once,
            no_human.as_deref(),
            role.as_deref(),
            *max_failures,
            *max_iterations,
            max_runtime.as_deref(),
            *max_tokens,
            *json,
            vendor.as_deref(),
            model.as_deref(),
        ),
        DrainCommand::Resume { spec, json } => handle_shelved_resume(spec, *json),
        DrainCommand::Stop { now, project } => handle_drain_stop(project.as_deref(), *now),
        DrainCommand::Clear => {
            let project_root = find_main_worktree_root()
                .or_else(|_| std::env::current_dir())
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            let status = drain_state::probe(&project_root);
            let json_output = output_format_is_json();
            drain_clear(&project_root, &status, json_output)
        }
        DrainCommand::Status { json } => {
            // Resolve the shared `.aida/` root from any worktree so a child in
            // a sibling worktree reads the *orchestrator's* drain-state file.
            // On a resolution failure the lookup simply finds nothing — the
            // verdict fails safe to "no drain".
            let project_root = find_main_worktree_root()
                .or_else(|_| std::env::current_dir())
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            let status = drain_state::probe(&project_root);
            let now = chrono::Utc::now();
            let last = last_drain::LastDrainOutcome::read(&project_root);
            let recent_finished = last
                .as_ref()
                .filter(|outcome| outcome.should_show_in_drain_status(now));
            // trace:BUG-3119 | ai:codex
            let directives = worker::parse_directives(&worker::worker_cmd_path(&project_root));
            let json_output = *json || output_format_is_json();
            // BUG-759: corroborate the launcher-held drain lock alongside the
            // orchestrator drain-state file. A live lock is authoritative when
            // the state file can't speak for the drain (absent, or a dead-pid
            // tombstone a killed orchestrator left behind).
            let live_lock = match drain_lock::probe_lock(&project_root) {
                drain_lock::LockStatus::Running(lock) => Some(lock),
                _ => None,
            };
            if let (
                drain_state::DrainStatus::None
                | drain_state::DrainStatus::Stale(_)
                | drain_state::DrainStatus::Stopped(_),
                Some(lock),
            ) = (&status, &live_lock)
            {
                let stale_state = matches!(
                    status,
                    drain_state::DrainStatus::Stale(_) | drain_state::DrainStatus::Stopped(_)
                );
                if json_output {
                    println!(
                        "{}",
                        add_status_context_json(
                            &drain_state::render_lock_json(lock, stale_state),
                            recent_finished,
                            now,
                            &directives,
                        )?
                    );
                } else if agent_output_mode() {
                    let mut rendered = drain_state::render_lock_toon(lock, stale_state);
                    if let Some(outcome) = recent_finished {
                        append_recent_finished_toon(&mut rendered, outcome);
                    }
                    append_worker_toon(&mut rendered, &directives);
                    println!("{rendered}");
                } else {
                    print!("{}", drain_state::render_lock_human(lock, stale_state));
                    if let Some(outcome) = recent_finished {
                        print_recent_finished_human(outcome, now);
                    }
                    print_worker_human(&directives);
                }
                return Ok(());
            }
            if json_output {
                println!(
                    "{}",
                    add_status_context_json(
                        &drain_state::render_json_with_context(&status, &project_root),
                        recent_finished,
                        now,
                        &directives,
                    )?
                );
                return Ok(());
            }
            if agent_output_mode() {
                let mut rendered = drain_state::render_toon_with_context(&status, &project_root);
                if let Some(outcome) = recent_finished {
                    append_recent_finished_toon(&mut rendered, outcome);
                }
                append_worker_toon(&mut rendered, &directives);
                println!("{rendered}");
                return Ok(());
            }
            match status {
                drain_state::DrainStatus::None => {
                    println!("No drain in progress.");
                }
                drain_state::DrainStatus::Active(state) => {
                    print!(
                        "{}",
                        drain_state::render_human_with_context(&state, false, &project_root)
                    );
                }
                drain_state::DrainStatus::Stale(state) => {
                    print!(
                        "{}",
                        drain_state::render_human_with_context(&state, true, &project_root)
                    );
                }
                drain_state::DrainStatus::Stopped(state) => {
                    print!(
                        "{}",
                        drain_state::render_human_with_context(&state, true, &project_root)
                    );
                }
            }
            if let Some(outcome) = recent_finished {
                print_recent_finished_human(outcome, now);
            } else if let Some(outcome) = last.as_ref() {
                if !outcome.acknowledged {
                    println!(
                        "Last drain record is older than 24h (historical only; not evidence of a live drain)."
                    );
                }
            }
            print_worker_human(&directives);
            Ok(())
        }
        // `aida drain tail` is the discoverable drain-cluster spelling for
        // the existing `aida tail drain` stream.
        // trace:TASK-1209 | ai:codex
        DrainCommand::Tail {
            json,
            lines,
            since,
            no_follow,
            with_tools,
            no_timestamp,
            annotate,
        } => handle_tail_cli(
            Some("drain".to_string()),
            false,
            *json,
            *lines,
            since.as_deref(),
            *no_follow,
            *with_tools,
            *no_timestamp,
            *annotate,
        ),
    }
}

/// `aida drain resume <SPEC>` — recover the latest deliberately parked run.
/// The event stream is authoritative for both the failed phase and the PR
/// produced by that same run; using the correlated `PhaseDonePr` prevents a
/// stale or unrelated open PR from being reviewed or merged.
// trace:TASK-1272 | ai:codex
fn handle_shelved_resume(spec: &str, json: bool) -> Result<()> {
    let project_root = find_main_worktree_root().or_else(|_| std::env::current_dir())?;
    let events = events::read_all(&project_root);
    let shelf = events::latest_spec_shelved(&events, spec).ok_or_else(|| {
        anyhow::anyhow!(
            "no recorded failure for `{spec}` — `aida drain resume` only re-drives a shelved run"
        )
    })?;
    let storage = Storage::new(project_root.join(".aida-store"));
    if !requirement_has_failure_reason(&storage, spec) {
        anyhow::bail!(
            "`{spec}` is no longer shelved; its last shelve was at {} but it has since recovered",
            shelf.ts
        );
    }
    let phase_slug = match &shelf.kind {
        events::EventKind::SpecShelved { phase, .. } => phase.as_str(),
        _ => unreachable!("latest_spec_shelved returned a non-shelving event"),
    };
    let phase = drain_resume::shelved_resume_phase(phase_slug).ok_or_else(|| {
        anyhow::anyhow!(
            "recorded failure for `{spec}` is at `{phase_slug}`; resume requires an existing PR and supports phases ci through build"
        )
    })?;
    let pr = events
        .iter()
        .rev()
        .find(|event| {
            event.run_uuid == shelf.run_uuid
                && event
                    .spec
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(spec))
                && matches!(event.kind, events::EventKind::PhaseDonePr { .. })
        })
        .and_then(|event| match event.kind {
            events::EventKind::PhaseDonePr { pr } => Some(pr),
            _ => None,
        })
        .ok_or_else(|| {
            anyhow::anyhow!("no PhaseDonePr was recorded for `{spec}` in the shelved run")
        })?;

    eprintln!(
        "{} resuming `{}` at phase {} ({}) with PR-{} from run {}",
        "↩".cyan().bold(),
        spec,
        phase.index(),
        phase.slug(),
        pr,
        shelf.run_uuid
    );
    let exe = aida_exe_path();
    let mut cmd = std::process::Command::new(exe);
    cmd.current_dir(&project_root)
        .args([
            "queue",
            "work",
            &format!("PR-{pr}"),
            "--auto-complete",
            "--from-pr",
            "--force-claim",
        ])
        .env("AIDA_DRAIN_RESUME_PHASE", phase.slug());
    if json {
        cmd.arg("--json");
    }
    let status = cmd
        .status_retrying_etxtbsy()
        .context("launching the resumed drain")?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!(
            "resumed drain exited with status {}",
            status.code().unwrap_or(-1)
        )
    }
}

// trace:STORY-1130 | ai:codex
#[allow(clippy::too_many_arguments)]
fn handle_drain_start(
    selector: Option<&str>,
    project: Option<&str>,
    batch: Option<&str>,
    once: bool,
    no_human: Option<&str>,
    role: Option<&str>,
    max_failures: Option<usize>,
    max_iterations: Option<u64>,
    max_runtime: Option<&str>,
    max_tokens: Option<u64>,
    json: bool,
    vendor: Option<&str>,
    model: Option<&str>,
) -> Result<()> {
    let root = autoprogress::resolve_project(project)?;
    if let drain_lock::LockStatus::Running(lock) = drain_lock::probe_lock(&root) {
        anyhow::bail!(
            "a drain is already running (pid {}, started {}, cmd `{}`)",
            lock.pid,
            lock.started_at_utc,
            lock.command
        );
    }

    clear_stop_request(&root);
    let mut args: Vec<String> = vec!["queue".into(), "work".into()];
    if let Some(sel) = selector.filter(|s| !s.trim().is_empty()) {
        args.push(sel.to_string());
    } else if once {
        args.push("next".into());
    }
    args.push(drain_start_mode_flag(selector, batch, once).into());
    if let Some(batch) = batch.filter(|s| !s.trim().is_empty()) {
        args.push("--batch".into());
        args.push(batch.to_string());
    }
    args.push(format!("--no-human={}", no_human.unwrap_or("both")));
    if let Some(role) = role.filter(|s| !s.trim().is_empty()) {
        args.push("--role".into());
        args.push(role.to_string());
    }
    if let Some(n) = max_failures {
        args.push("--max-failures".into());
        args.push(n.to_string());
    }
    if let Some(n) = max_iterations {
        args.push("--max-iterations".into());
        args.push(n.to_string());
    }
    if let Some(v) = max_runtime.filter(|s| !s.trim().is_empty()) {
        args.push("--max-runtime".into());
        args.push(v.to_string());
    }
    if let Some(n) = max_tokens {
        args.push("--max-tokens".into());
        args.push(n.to_string());
    }
    if json {
        args.push("--json".into());
    }
    if let Some(vendor) = vendor.filter(|s| !s.trim().is_empty()) {
        args.push("--vendor".into());
        args.push(vendor.to_string());
    }
    if let Some(model) = model.filter(|s| !s.trim().is_empty()) {
        args.push("--model".into());
        args.push(model.to_string());
    }

    if !json {
        eprintln!("aida drain start -> aida {}", args.join(" "));
        eprintln!("  project: {}", root.display().to_string().cyan());
        eprintln!("  stop:    aida drain stop");
    }

    let exe = crate::aida_exe_path();
    let status = std::process::Command::new(exe)
        .current_dir(&root)
        .args(&args)
        .env(DRAIN_STOP_ENV, drain_stop_path(&root))
        .status_retrying_etxtbsy()
        .with_context(|| format!("failed to run `aida {}`", args.join(" ")))?;
    exit_after_forge_flush(status.code().unwrap_or(1));
}

// trace:STORY-1130 | ai:codex
fn handle_drain_stop(project: Option<&str>, now: bool) -> Result<()> {
    let root = autoprogress::resolve_project(project)?;
    let lock = match drain_lock::probe_lock(&root) {
        drain_lock::LockStatus::Running(lock) => Some(lock),
        _ => None,
    };
    if lock.is_none() {
        println!("No drain in progress.");
        return Ok(());
    }
    let lock = lock.unwrap();
    write_stop_request(&root, if now { "now" } else { "graceful" }, Some(lock.pid))?;
    if now {
        // TASK-1768: `probe_lock` is the lenient lock-holding probe, which
        // reads an uncomparable identity as Running. Signal only on a strict
        // positive identity match; otherwise the cooperative stop request
        // written above is the whole stop.
        let signal = signal_drain_stop_now(&lock);
        if let Some(why) = stop_now_not_signalled_message(signal, lock.pid) {
            println!("{why}");
            return Ok(());
        }
        // TASK-1518: the drain catches SIGTERM and may keep driving its
        // in-flight head (possibly an integrate on main) for up to its grace
        // window, holding the drain lock the whole time. Removing the lock
        // file here would let `aida drain start` or the next night-shift tick
        // double-drive main under it, so the file is left to the exiting
        // drain: wait (bounded) for the pid to go, then remove it only if it
        // still records that pid. trace:TASK-1518 | ai:claude
        println!(
            "Hard stop requested for drain pid {}; waiting up to {}s for it to exit...",
            lock.pid,
            STOP_NOW_EXIT_WAIT.as_secs()
        );
        match release_lock_after_stop_now(
            &root,
            &lock,
            process_probe::process_identity_is_alive,
            STOP_NOW_EXIT_WAIT,
            STOP_NOW_POLL,
        ) {
            StopNowLock::ReleasedAfterExit => {
                println!("Drain pid {} exited; drain lock released.", lock.pid)
            }
            StopNowLock::ReleasedByDrain => {
                println!("Drain pid {} exited and released its lock.", lock.pid)
            }
            StopNowLock::LeftToDrain => println!(
                "Drain pid {} is still finishing its in-flight phase; it releases the drain lock \
                 when it exits (a second `aida drain stop --now` exits it immediately).",
                lock.pid
            ),
        }
        let _ = drain_state::DrainState::clear(&root);
    } else {
        println!(
            "Graceful stop requested for drain pid {}. The in-flight phase may finish; no new spec will be picked up.",
            lock.pid
        );
    }
    Ok(())
}

/// What `stop --now` did about signalling the drain pid. The two refusals
/// read differently: an unconfirmed identity may be a different process, a
/// failed kill is the drain we meant but the signal did not land.
// trace:TASK-1955 | ai:claude (TASK-1773)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopNowSignal {
    Sent,
    /// No strict identity match (or a pid of 0/1): never signalled.
    Unconfirmed,
    /// The identity matched, but `kill -TERM` itself failed.
    KillFailed,
}

/// The line `stop --now` prints when it did not signal, or `None` once the
/// signal was sent.
// trace:TASK-1955 | ai:claude (TASK-1773)
pub(crate) fn stop_now_not_signalled_message(signal: StopNowSignal, pid: u32) -> Option<String> {
    match signal {
        StopNowSignal::Sent => None,
        StopNowSignal::Unconfirmed => Some(format!(
            "Drain pid {pid} was not signalled: its process identity could not be confirmed, \
             so it may be a different process. A stop request was written; a live drain \
             stops at its next phase."
        )),
        StopNowSignal::KillFailed => Some(format!(
            "Drain pid {pid} was confirmed but could not be signalled (kill -TERM failed). \
             A stop request was written; a live drain stops at its next phase."
        )),
    }
}

/// SIGTERM the drain named by `lock` ONLY when its recorded start identity
/// strictly matches the live process (TASK-1768). A missing, unparsable,
/// non-canonical or cross-scheme identity is "cannot tell", and "cannot tell"
/// never signals: the pid may have been recycled onto an unrelated process.
// trace:TASK-1768 | ai:claude
pub(crate) fn signal_drain_stop_now(lock: &drain_lock::DrainLock) -> StopNowSignal {
    signal_drain_stop_now_with(lock, |pid| {
        std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// [`signal_drain_stop_now`] over an injected `kill`, so a failed signal on
/// a confirmed identity is testable.
// trace:TASK-1955 | ai:claude (TASK-1773)
fn signal_drain_stop_now_with(
    lock: &drain_lock::DrainLock,
    kill: impl FnOnce(u32) -> bool,
) -> StopNowSignal {
    let confirmed = lock
        .pid_start_time
        .as_deref()
        .is_some_and(|start| aida_core::liveness::process_identity_matches_strict(lock.pid, start));
    if !confirmed || lock.pid <= 1 {
        return StopNowSignal::Unconfirmed;
    }
    if kill(lock.pid) {
        StopNowSignal::Sent
    } else {
        StopNowSignal::KillFailed
    }
}

#[cfg(all(test, unix))]
mod task_1768_stop_now_tests {
    use super::*;

    fn lock_for(pid: u32, start: Option<&str>) -> drain_lock::DrainLock {
        serde_json::from_value(serde_json::json!({
            "pid": pid,
            "pid_start_time": start,
            "started_at_utc": "2026-10-15T00:00:00Z",
            "command": "queue work --drain",
            "host": "test",
        }))
        .unwrap()
    }

    /// Kills the `sleep` child on drop, so an early assert failure never
    /// orphans it.
    // trace:TASK-1955 | ai:claude (TASK-1773)
    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_sleep() -> KillOnDrop {
        KillOnDrop(
            std::process::Command::new("sleep")
                .arg("60")
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    /// A drain lock whose start identity is Unknown (garbage, non-canonical
    /// exact ticks, absent) naming a LIVE unrelated pid is never signalled by
    /// `stop --now`, even though the lenient lock probe reads it Running.
    // trace:TASK-1768 | ai:claude
    #[test]
    fn task_1768_stop_now_never_signals_an_unconfirmed_identity() {
        let mut guard = spawn_sleep();
        let unrelated = &mut guard.0;
        let pid = unrelated.id();
        for start in [
            Some("garbage"),
            Some("linux-starttime:+5"),
            Some("linux-starttime:007"),
            None,
        ] {
            let lock = lock_for(pid, start);
            if let Some(s) = start {
                assert!(process_probe::process_identity_is_alive(pid, Some(s)));
            }
            assert_eq!(
                signal_drain_stop_now(&lock),
                StopNowSignal::Unconfirmed,
                "{start:?} was signalled"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "the unrelated process must be untouched"
        );

        // Positive control: the genuine identity IS signalled.
        let real = aida_core::liveness::process_start_identity(pid).expect("identity");
        assert_eq!(
            signal_drain_stop_now(&lock_for(pid, Some(&real))),
            StopNowSignal::Sent
        );
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(unrelated.wait().unwrap().signal(), Some(15));
    }

    /// A confirmed identity whose `kill` fails is reported as a failed
    /// signal, not as an unconfirmed identity.
    // trace:TASK-1955 | ai:claude (TASK-1773)
    #[test]
    fn stop_now_reports_a_failed_kill_distinctly_from_an_unconfirmed_identity() {
        let guard = spawn_sleep();
        let pid = guard.0.id();
        let real = aida_core::liveness::process_start_identity(pid).expect("identity");
        let signal = signal_drain_stop_now_with(&lock_for(pid, Some(&real)), |_| false);
        assert_eq!(signal, StopNowSignal::KillFailed);
        let msg = stop_now_not_signalled_message(signal, pid).unwrap();
        assert!(msg.contains("could not be signalled"), "{msg}");
        assert!(!msg.contains("could not be confirmed"), "{msg}");

        let msg = stop_now_not_signalled_message(StopNowSignal::Unconfirmed, pid).unwrap();
        assert!(msg.contains("could not be confirmed"), "{msg}");
        assert_eq!(
            stop_now_not_signalled_message(StopNowSignal::Sent, pid),
            None
        );
    }
}

/// How long `aida drain stop --now` waits for the signalled drain to exit
/// before leaving the lock to it: the handler's grace cap
/// (`drain_signal::MAX_GRACE_SECS`) plus a margin for the release itself.
// trace:TASK-1518 | ai:claude
const STOP_NOW_EXIT_WAIT: std::time::Duration =
    std::time::Duration::from_secs(crate::drain_signal::MAX_GRACE_SECS + 15);
const STOP_NOW_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// What `aida drain stop --now` did about the drain lock.
// trace:TASK-1518 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopNowLock {
    /// The pid exited within the wait and the file still recorded it, so
    /// `stop --now` removed it (the drain's own release did not land).
    ReleasedAfterExit,
    /// The pid exited within the wait and the file was already gone (or
    /// re-taken by another pid): the drain released it itself.
    ReleasedByDrain,
    /// The pid is still alive after the wait: the lock file is left in place
    /// for the drain to release on exit — never removed under a live drain.
    LeftToDrain,
}

/// The lock disposition after `stop --now` signalled `lock.pid`: poll
/// `is_alive` for up to `wait`, and remove the lock file ONLY once the pid is
/// gone and the file still records that pid. Pure over the injected liveness
/// so the "never remove under a live drain" rule is unit-testable without a
/// process.
// trace:TASK-1518 | ai:claude
pub(crate) fn release_lock_after_stop_now(
    project_root: &std::path::Path,
    lock: &drain_lock::DrainLock,
    is_alive: impl Fn(u32, Option<&str>) -> bool,
    wait: std::time::Duration,
    poll: std::time::Duration,
) -> StopNowLock {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if !is_alive(lock.pid, lock.pid_start_time.as_deref()) {
            return if drain_lock::release_lock_if_pid(project_root, lock.pid) {
                StopNowLock::ReleasedAfterExit
            } else {
                StopNowLock::ReleasedByDrain
            };
        }
        if std::time::Instant::now() >= deadline {
            return StopNowLock::LeftToDrain;
        }
        std::thread::sleep(poll);
    }
}

pub(crate) fn drain_stop_path(project_root: &std::path::Path) -> std::path::PathBuf {
    project_root.join(".aida").join(DRAIN_STOP_FILE)
}

pub(crate) fn install_stop_request_env(project_root: &std::path::Path) {
    std::env::set_var(DRAIN_STOP_ENV, drain_stop_path(project_root));
}

pub(crate) fn clear_stop_request(project_root: &std::path::Path) {
    let _ = std::fs::remove_file(drain_stop_path(project_root));
}

pub(crate) fn stop_requested_from_env() -> bool {
    std::env::var_os(DRAIN_STOP_ENV)
        .map(std::path::PathBuf::from)
        .map(|p| p.exists())
        .unwrap_or(false)
}

/// Write the cooperative stop request. Crate-visible so the drain's SIGTERM
/// handler can ask the dispatch loop to stop through the same file
/// `aida drain stop` uses.
// trace:TASK-1518 | ai:claude
pub(crate) fn write_stop_request(
    project_root: &std::path::Path,
    mode: &str,
    pid: Option<u32>,
) -> Result<()> {
    let path = drain_stop_path(project_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let req = DrainStopRequest {
        requested_at_utc: chrono::Utc::now().to_rfc3339(),
        mode: mode.to_string(),
        pid,
    };
    let json = serde_json::to_string_pretty(&req)?;
    aida_core::write_atomic(&path, json)?;
    Ok(())
}

/// `aida drain clear` — remove a stale drain-state file. Refuses
/// while the orchestrator is still live: a live orchestrator removes the file
/// itself on a clean exit, so clearing it from under a running drain would
/// only hide work in progress. trace:STORY-301 | ai:claude
pub(crate) fn drain_clear(
    project_root: &std::path::Path,
    status: &drain_state::DrainStatus,
    json: bool,
) -> Result<()> {
    match status {
        drain_state::DrainStatus::None => {
            if json {
                println!("{{\"status\":\"none\"}}");
            } else {
                println!("No drain-state file to clear.");
            }
            Ok(())
        }
        drain_state::DrainStatus::Active(state) => anyhow::bail!(
            "the drain is still live (orchestrator pid {}) — not clearing. \
             The drain-state file is removed automatically when the \
             orchestrator exits.",
            state.orchestrator_pid
        ),
        drain_state::DrainStatus::Stale(_) | drain_state::DrainStatus::Stopped(_) => {
            drain_state::DrainState::clear(project_root)?;
            if json {
                println!("{{\"status\":\"cleared\"}}");
            } else {
                println!(
                    "{} removed the stale drain-state file",
                    crate::glyph(crate::glyphs::Glyph::Check).green().bold()
                );
            }
            Ok(())
        }
    }
}

/// STORY-492: clamp a reconciled resume phase to one a *fresh* resume process
/// can actually run. Phases 1-2 are coupled to the implementer session/lease,
/// which a restarted process does not hold: phase 1 (branch absent) re-runs the
/// whole drain cleanly, but a reconciled CI(2) — implementer done, CI
/// postcondition unmet — is bumped to the reviewer (phase 3), because the
/// lease-coupled CI-end step cannot be replayed and the reviewer + merge phases
/// re-establish gating (`gh pr merge` still respects required checks). Pure so
/// the safety clamp is unit-pinned. trace:STORY-492 | ai:claude
pub(crate) fn clamp_resume_start_phase(reconciled: auto_complete::Phase) -> auto_complete::Phase {
    if reconciled == auto_complete::Phase::Ci {
        auto_complete::Phase::Reviewer
    } else {
        reconciled
    }
}

/// BUG-478: does the requirement for `spec` carry a `failure_reason` — the TRUE
/// "deliberately shelved" signal? The shelve function (`finish_failure`) sets
/// `req.failure_reason` (+ usually `NeedsAttention`) on a shelvable phase
/// failure; the drain-state member's `STATE_FAILED` is stamped on ANY non-zero
/// outcome and so cannot distinguish a deliberate shelve from a non-shelve
/// resume failure. Resolves spec→requirement the same way `probe_resume_facts`
/// resolves `spec_completed` (matching `spec_id` OR `agreed_id`) so agreed/raw
/// ids behave identically. Returns `false` when the store can't be loaded or the
/// requirement isn't found — a missing req must not wedge resume into the
/// LeaveShelved branch. trace:BUG-478 | ai:claude
pub(crate) fn requirement_has_failure_reason(storage: &Storage, spec: &str) -> bool {
    storage
        .load()
        .ok()
        .and_then(|store| {
            store
                .requirements
                .iter()
                .find(|r| {
                    r.spec_id.as_deref() == Some(spec) || r.agreed_id.as_deref() == Some(spec)
                })
                .map(|r| r.failure_reason.is_some())
        })
        .unwrap_or(false)
}

/// STORY-492 (slice 2c): probe the real world for a crashed drain member's
/// per-phase postconditions, returning the [`drain_resume::ResumeFacts`] plus
/// the branch + PR the re-entry must seed into the driver.
///
/// Conservative by design: a postcondition we cannot confirm stays `false`
/// (re-run that phase). Re-running an already-merged `merge()` is redeemed by
/// the BUG-241 reconcile, and CI / reviewer / build are idempotent — so the
/// only postconditions that MUST be accurate are the ones gating the
/// irreversible tail: `pr_merged` (don't re-merge) and `spec_completed` (don't
/// re-pull). trace:STORY-492 | ai:claude
pub(crate) fn probe_resume_facts(
    project_root: &std::path::Path,
    storage: &Storage,
    spec: &str,
    member: Option<&drain_state::DrainMember>,
) -> (drain_resume::ResumeFacts, Option<String>, Option<u32>) {
    let mut sink = network_retry::StderrSink;

    // PR number: prefer what drain-state recorded; else resolve the same
    // forge-first review surface that `aida review` uses. A PR-only
    // `queue work --from-pr` has no lease/drain member, so the open PR must be
    // discoverable by spec trailer or spec-named head branch alone.
    // trace:BUG-881 | ai:codex
    let mut pr = member.and_then(|m| m.pr);
    let mut resolved_branch: Option<String> = None;
    if pr.is_none() {
        let ids = vec![spec.to_string()];
        let linkage = collect_git_linkage_opts(project_root, &ids, false);
        if let ReviewSurface::OpenChange { branch, number, .. } =
            resolve_review_surface_forge_first(project_root, spec, &linkage)
        {
            pr = Some(number as u32);
            resolved_branch = Some(branch);
        }
    }
    // The PR's head branch (the merge / CI phases probe against it).
    let branch =
        resolved_branch.or_else(|| pr.and_then(|n| pr_head_branch(project_root, n as u64)));

    // pr_merged — ACCURATE (gates skipping the irreversible merge).
    let pr_merged = pr
        .and_then(|n| pr_is_merged_with_sink(project_root, n, &mut sink))
        .unwrap_or(false);

    // branch_exists — a PR (open or merged) exists, or the branch is on origin.
    let branch_exists = pr.is_some()
        || branch
            .as_deref()
            .map(|b| {
                matches!(
                    probe_branch_on_origin(project_root, b),
                    BranchOriginProbe::Present
                )
            })
            .unwrap_or(false);

    // ci_green — a point-in-time CI probe; a merged PR implies CI cleared.
    // STORY-516: forge-routed. The branch-origin probe above and the verdict
    // path below both resolve against `project_root`; this probe did not, so a
    // resume driven from outside the worktree asked the wrong repository's
    // forge. trace:TASK-1273 | ai:claude
    let ci_forge_kind = crate::forge::resolve_forge_kind(project_root);
    let ci_green = pr_merged
        || branch
            .as_deref()
            .map(|b| {
                matches!(
                    ci_probe_with_forge(project_root, ci_forge_kind, b),
                    CiProbe::Green { .. }
                )
            })
            .unwrap_or(false);

    // reviewed — an Approved verdict file exists for the PR.
    // The spelling is insufficient: prove it names the current branch tip.
    // trace:BUG-1466 | ai:codex
    // trace:BUG-1538 | ai:codex
    let current_head = pr.and_then(|n| {
        let change = crate::forge::ChangeRef {
            id: n as u64,
            url: String::new(),
            branch: branch.clone().unwrap_or_default(),
            base: String::new(),
            title: None,
        };
        crate::forge::forge_for(project_root)
            .change_status(&change)
            .ok()
            .map(|status| status.head_sha)
            .filter(|sha| !sha.trim().is_empty())
    });
    let reviewed = pr
        .map(|n| {
            let Some(head) = current_head.as_deref() else {
                return false;
            };
            // The merge chokepoint's corpus, gate ledger included (M1).
            // trace:TASK-1801 | ai:claude
            // trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
            let bodies: Vec<String> = match crate::gate::merge_hold_core::corpus_gate_bodies(
                &[project_root],
                u64::from(n),
                &[spec.to_string()],
            ) {
                Ok(found) if !found.is_empty() => found.into_iter().map(|(_, body)| body).collect(),
                _ => return false,
            };
            matches!(
                crate::gate::review_verdict::reconcile_artifacts_for_sha(
                    bodies.iter().map(String::as_str),
                    head
                ),
                Ok(Some(crate::gate::review_verdict::VerdictKind::Approved))
            )
        })
        .unwrap_or(false);

    // spec_completed — ACCURATE (gates skipping the pull/auto-bump).
    let spec_completed = storage
        .load()
        .ok()
        .and_then(|store| {
            store
                .requirements
                .iter()
                .find(|r| {
                    r.spec_id.as_deref() == Some(spec) || r.agreed_id.as_deref() == Some(spec)
                })
                .map(|r| r.status == RequirementStatus::Completed)
        })
        .unwrap_or(false);

    let facts = drain_resume::ResumeFacts {
        branch_exists,
        ci_green,
        reviewed,
        pr_merged,
        // Build is idempotent — always re-run on resume (plan note).
        build_ok: false,
        spec_completed,
    };
    (facts, branch, pr)
}

/// STORY-492 (slice 2d): the `--resume-drain` entry point. Reads the
/// crashed-drain state, runs the PID-liveness gate (refuse if the original
/// orchestrator is still alive — the catastrophic double-drive guard),
/// reconciles the re-entry phase from probed git/PR/spec reality, prints the
/// decision, and — unless `--dry-run` — re-enters the current member at the
/// reconciled phase. Never returns. trace:STORY-492 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_drain_resume(
    storage: &Storage,
    user_id: &str,
    drain_id: Option<&str>,
    dry_run: bool,
    json: bool,
    permission_mode: Option<&str>,
    no_human: Option<auto_complete::NoHumanMode>,
    escalate_mode: auto_complete::EscalateMode,
    steal: bool,
    force_claim: bool,
    over_wip: bool,
    allow_stale_base: bool,
    no_auto_rebase: bool,
) -> ! {
    let project_root = match storage.path().parent() {
        Some(p) => p.to_path_buf(),
        None => {
            eprintln!(
                "{} cannot derive project root from the store path",
                crate::glyph(crate::glyphs::Glyph::Cross)
            );
            exit_after_forge_flush(1);
        }
    };
    let Some(state) = drain_state::DrainState::read(&project_root) else {
        eprintln!(
            "{} no `.aida/drain-state.json` — there is no crashed drain to resume.",
            crate::glyph(crate::glyphs::Glyph::Cross).red().bold()
        );
        eprintln!(
            "  {} a clean drain removes its state file on exit; only a crashed/killed \
             drain leaves one behind.",
            "→".dimmed()
        );
        exit_after_forge_flush(1);
    };

    // Optional `--drain-id` corroboration — match the run UUID or the start
    // timestamp so a stale state file isn't resumed by mistake.
    if let Some(id) = drain_id {
        let matches = state.run_uuid == id || state.started_at.starts_with(id);
        if !matches {
            eprintln!(
                "{} --drain-id `{}` does not match the recorded drain (run `{}`, started {}).",
                crate::glyph(crate::glyphs::Glyph::Cross).red().bold(),
                id,
                state.run_uuid,
                state.started_at
            );
            exit_after_forge_flush(1);
        }
    }

    // PID-liveness gate — the catastrophic double-drive guard. Conservative:
    // any doubt resolves to "alive". trace:STORY-492 | ai:claude
    // trace:TASK-1750 | ai:claude
    let orchestrator_alive = state.orchestrator_alive();

    let current = state.current.clone();
    let member = current
        .as_ref()
        .and_then(|c| state.members.iter().find(|m| &m.spec == c))
        .cloned();
    let member_in_flight = current.is_some();
    let member_state_in_phase = member.as_ref().map(|m| m.is_running()).unwrap_or(false);
    // BUG-478: the "deliberately shelved" signal lives on the REQUIREMENT
    // (`failure_reason`, set by the shelve function), NOT on the drain-state
    // member. The member is stamped STATE_FAILED on ANY non-zero outcome —
    // including a non-shelve resume failure (spawn / internal error) — so
    // keying `has_failure_reason` off `member.state == STATE_FAILED` conflated
    // "failed resume" with "deliberately shelved", wedging a re-resumable crash
    // into the LeaveShelved branch. Read the requirement's `failure_reason`
    // instead: a genuinely shelved spec still has it set (→ Shelved), but a
    // non-shelve resume failure leaves it None (→ ResumableCrash, restoring
    // BUG-438's keep-state-and-re-resume intent). A requirement we can't load
    // defaults to not-shelved (resumable) — a missing req must not wedge resume.
    // The spec→requirement resolution mirrors `probe_resume_facts`'s
    // spec_completed lookup so agreed/raw ids match identically.
    // trace:BUG-478 | ai:claude
    let has_failure_reason = current
        .as_deref()
        .map(|spec| requirement_has_failure_reason(storage, spec))
        .unwrap_or(false);

    // Probe the world for the current member's per-phase postconditions.
    let (facts, branch, pr) = match &current {
        Some(spec) => probe_resume_facts(&project_root, storage, spec, member.as_ref()),
        None => (drain_resume::ResumeFacts::default(), None, None),
    };

    let outcome = drain_resume::resume_plan(
        orchestrator_alive,
        member_in_flight,
        member_state_in_phase,
        has_failure_reason,
        &facts,
    );

    let spec_label = current.as_deref().unwrap_or("<none>");
    match outcome {
        drain_resume::ResumeOutcome::RefuseOrchestratorAlive => {
            eprintln!(
                "{} refusing to resume — the original orchestrator (pid {}) is still alive.",
                crate::glyph(crate::glyphs::Glyph::Cross).red().bold(),
                state.orchestrator_pid
            );
            eprintln!(
                "  {} resuming a live drain would DOUBLE-DRIVE the same spec (two processes \
                 merging the same PR). Stop the running drain first, then re-run --resume-drain.",
                "→".dimmed()
            );
            exit_after_forge_flush(1);
        }
        drain_resume::ResumeOutcome::NothingToResume => {
            println!(
                "{} nothing to resume — no member was mid-flight in `{}`.",
                crate::glyph(crate::glyphs::Glyph::Info).cyan(),
                drain_state::drain_state_path(&project_root).display()
            );
            exit_after_forge_flush(0);
        }
        drain_resume::ResumeOutcome::LeaveShelved => {
            println!(
                "{} `{}` was deliberately shelved, not crashed — leave it parked and triage \
                 with `aida findings list` (don't resume).",
                crate::glyph(crate::glyphs::Glyph::Info).cyan(),
                spec_label
            );
            exit_after_forge_flush(0);
        }
        drain_resume::ResumeOutcome::AlreadyComplete => {
            println!(
                "{} every phase of `{}` is already complete — clearing the stale drain-state.",
                crate::glyph(crate::glyphs::Glyph::Check).green().bold(),
                spec_label
            );
            let _ = drain_state::DrainState::clear(&project_root);
            exit_after_forge_flush(0);
        }
        drain_resume::ResumeOutcome::ResumeAt(reconciled) => {
            // SAFETY clamp: phases 1-2 (implementer + CI-wait) are coupled to the
            // implementer session/lease, which a fresh resume process does not
            // hold. Phase 1 (branch absent) re-runs the whole drain cleanly. A
            // reconciled CI(2) means the implementer finished but CI's
            // postcondition is unmet — we cannot re-run the lease-coupled CI-end
            // step, so re-enter at the reviewer (phase 3); the reviewer + merge
            // re-establish gating and `gh pr merge` still respects required
            // checks. trace:STORY-492 | ai:claude
            let start_phase = clamp_resume_start_phase(reconciled);
            if reconciled != start_phase {
                println!(
                    "{} reconciled to phase {} (CI) — re-entering at phase {} (reviewer) instead \
                     (CI-wait is coupled to the implementer session a resume cannot hold).",
                    crate::glyph(crate::glyphs::Glyph::Info).cyan(),
                    reconciled.index(),
                    start_phase.index()
                );
            }
            println!(
                "{} resuming `{}` at phase {} ({}) — earlier phases reconciled as already done.",
                "↩".cyan().bold(),
                spec_label,
                start_phase.index(),
                start_phase.slug()
            );
            if let Some(n) = pr {
                println!("  {} seeded PR-{}", "→".dimmed(), n);
            }
            if dry_run {
                println!(
                    "  {} --dry-run — not re-entering. Drop --dry-run to resume.",
                    "→".dimmed()
                );
                exit_after_forge_flush(0);
            }
            // Live re-entry: phase 1 means a from-scratch redo (no seed); any
            // later phase seeds the probed branch + PR.
            let spec = current.expect("ResumeAt implies a current member");
            let variant = auto_complete::AutoCompleteVariant::Full;
            let resume_entry = if start_phase == auto_complete::Phase::Implementer {
                None
            } else {
                Some(ResumeEntry {
                    start_phase,
                    branch,
                    pr,
                    head_sha: member.as_ref().and_then(|m| m.head_sha.clone()),
                    from_pr: false,
                    ci_terminal_sha: None,
                    ci_terminal_green: None,
                })
            };
            // BUG-438: when we re-enter past phase 1, the crashed implementer's
            // lease on this spec may still be held (a fast resume outruns the
            // mtime-based auto-release). Release it now — process-dead +
            // clean-worktree only — so the reviewer phase doesn't collide with
            // it (it resolves PR→spec and would otherwise hit "scope owned by
            // lease …"). trace:BUG-438 | ai:claude
            if resume_entry.is_some() {
                release_dead_leases_for_resume(&project_root, &spec);
            }
            let result = run_auto_complete(
                storage,
                user_id,
                &spec,
                variant,
                json,
                permission_mode,
                no_human,
                escalate_mode,
                // The resume owns the drain-state file (updates it, clears on a
                // clean finish).
                true,
                steal,
                force_claim,
                over_wip,
                allow_stale_base,
                no_auto_rebase,
                resume_entry,
            );
            // TASK-1054: collapse the failed-phase index to the canonical
            // 0/2/3 process code so a wrapping script can branch on the outcome.
            exit_after_forge_flush(result.process_exit_code());
        }
    }
}

/// Inspect the active `aida queue work --auto-complete` drain — what
/// command launched it, the batch members and their progress, and what
/// happens to the queue when the current session exits. If a spec will
/// not drain because it needs guided/operator attention, de-risk it with
/// `aida derisk <ID>`.
// trace:STORY-301 | ai:claude
// trace:TASK-1235 | ai:codex
#[derive(clap::Parser, Debug)]
#[clap(name = "drain")]
pub(crate) struct DrainArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::DrainCommand,
}

// STORY-301: drain-state introspection. Dispatched before storage init —
// it reads only `.aida/drain-state.json`, no requirement store.
// trace:STORY-301 | ai:claude
fn run_drain(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> anyhow::Result<()> {
    let args = <DrainArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let drain_cmd = &args.inner;
    return handle_drain_command(drain_cmd);
}

// trace:STORY-1728 | ai:claude
pub(crate) static DRAIN: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "drain",
    help_after: "zen",
    command: <DrainArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run_drain),
};
