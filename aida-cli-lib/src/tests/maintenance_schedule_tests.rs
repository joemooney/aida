// trace:TASK-3424 | ai:codex
use super::*;
use chrono::TimeZone;
use std::cell::RefCell;
use std::rc::Rc;

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 11, hour, 0, 0).unwrap()
}

/// STORY-2220 AC7: `aida schedule status` / `list` show the docs-sweep
/// job's last run, findings count and mode, and no other job grows a
/// detail line.
// trace:STORY-2220 | ai:claude
#[test]
fn story_2220_status_shows_the_docs_sweep_detail_line() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida/config.toml"),
        "[[schedule.jobs]]\nname = \"docs-sweep\"\ncommand = \"docs sweep\"\nevery = \"1d\"\n\
             enabled = true\n\n[[schedule.jobs]]\nname = \"watchdog\"\ncommand = \"doctor\"\n\
             every = \"15m\"\nenabled = true\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let tasks = {
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        all_tasks(tmp.path()).unwrap()
    };
    let before = status_rows(tmp.path(), &tasks, at(12), Ok(None)).unwrap();
    assert!(before.iter().all(|r| r.detail.is_none()), "no sweep yet");
    assert_eq!(detail_lines(&before), "");

    crate::docs_sweep::save_state(
        tmp.path(),
        &crate::docs_sweep::SweepState {
            last_swept_rev: Some("0123456789abcdef".into()),
            last_run_at: Some(at(9)),
            findings: 2,
            mode: Some(crate::docs_sweep::SweepMode::Report),
            ..Default::default()
        },
    )
    .unwrap();
    let rows = status_rows(tmp.path(), &tasks, at(12), Ok(None)).unwrap();
    let sweep = rows.iter().find(|r| r.name == "docs-sweep").unwrap();
    let detail = sweep.detail.as_deref().expect("docs-sweep detail");
    assert!(detail.contains("2 findings · mode report"), "{detail}");
    assert!(
        rows.iter()
            .filter(|r| r.name != "docs-sweep")
            .all(|r| r.detail.is_none()),
        "only the docs-sweep job carries a detail"
    );
    let text = detail_lines(&rows);
    assert_eq!(
            text,
            "\ndocs-sweep: last sweep 2026-09-11 09:00 UTC · 2 findings · mode report · swept to 0123456789\n"
        );
    let json = serde_json::to_value(sweep).unwrap();
    assert_eq!(json["detail"].as_str(), Some(detail));
}

fn task(name: &str, interval: &str, command: &str) -> Task {
    Task {
        name: name.to_string(),
        kind: JobKind::Substrate,
        seats: vec!["*".to_string()],
        command: Some(parse_scheduled_command(command).unwrap()),
        prompt: None,
        interval: Some(parse_duration(interval).unwrap()),
        on: Vec::new(),
        repeat_after: Vec::new(),
        when: None,
        when_raw: None,
        while_: None,
        while_raw: None,
        quiet_hours: None,
        enabled: true,
        source: JobSource::Project,
        watch_skip: None,
        problem: None,
        invalid_command: None,
        extension: None,
        note: None,
    }
}

fn seat_task(name: &str, seats: &[&str], interval: Option<&str>, on: &[&str]) -> Task {
    Task {
        name: name.to_string(),
        kind: JobKind::Seat,
        seats: seats.iter().map(|s| s.to_string()).collect(),
        command: None,
        prompt: Some(format!("do {name}")),
        interval: interval.map(|i| parse_duration(i).unwrap()),
        repeat_after: Vec::new(),
        on: on
            .iter()
            .map(|s| EventTrigger::parse(name, s).unwrap())
            .collect(),
        when: None,
        when_raw: None,
        while_: None,
        while_raw: None,
        quiet_hours: None,
        enabled: true,
        source: JobSource::Project,
        watch_skip: None,
        problem: None,
        invalid_command: None,
        extension: None,
        note: None,
    }
}

fn config(tasks: Vec<Task>) -> LoadedScheduleConfig {
    LoadedScheduleConfig {
        min_gap: DEFAULT_MIN_GAP.to_string(),
        tasks,
    }
}

// One actual maintenance tick runs the inline job. The scheduler's own
// ledger commit is a subsequent store write and remains inside the flow cap.
// trace:STORY-1661 | ai:codex
#[test]
fn story_1661_schedule_tick_runs_history_inline_and_skips_prompt_hooks() {
    let _env = crate::test_env::EnvVarGuard::set("AIDA_HISTORY_CACHE", "1");
    let fx = crate::history_indexer::tests::Fixture::new();
    for n in 1..=200 {
        fx.append(n);
    }
    let job = task(
        "history-index-tick",
        "15m",
        "cache refresh --history --if-behind",
    );
    assert!(!job.command.as_ref().unwrap().hook_allowed);
    assert_eq!(
        job.command.as_ref().unwrap().args,
        &["cache", "refresh", "--history", "--if-behind"]
    );
    let calls = std::cell::Cell::new(0);
    let mut state = ScheduleState::default();
    let lines = tick_with_executor(
        fx.root.path(),
        config(vec![job.clone()]),
        &mut state,
        at(12),
        true,
        |_root, _cmd| panic!("history indexing cannot run from a prompt hook"),
    )
    .unwrap();
    assert!(lines.is_empty());
    let lines = tick_with_executor(
        fx.root.path(),
        config(vec![job]),
        &mut state,
        at(13),
        false,
        |_root, _cmd| {
            calls.set(calls.get() + 1);
            assert_eq!(
                crate::history_indexer::run_tick(&fx.store).unwrap(),
                crate::history_indexer::TickOutcome::Advanced {
                    appended: 200,
                    lag: 0
                }
            );
            Ok(TaskOutcome {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        },
    )
    .unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(lines.len(), 1);
    assert!(schedule_ledger::load(&fx.store, "history-index-tick").is_some());
    let before = crate::history_cache::test_support::commit_count(&fx.db);
    crate::history_cache::serve_flow(&fx.store, &crate::history_indexer::tests::opts()).unwrap();
    let extra = crate::history_cache::test_support::commit_count(&fx.db) - before;
    assert_eq!(extra, 1, "the scheduler ledger is a real subsequent commit");
    assert!(
        extra <= crate::history_cache::FLOW_CATCH_UP_CAP as i64,
        "scheduler bookkeeping must not push the next flow beyond its existing cap"
    );
}

fn ok_exec(
    seen: Rc<RefCell<Vec<String>>>,
) -> impl Fn(&Path, &ScheduledCommand) -> Result<TaskOutcome> {
    move |_root, cmd| {
        seen.borrow_mut().push(cmd.display.to_string());
        Ok(TaskOutcome {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

fn parse_project(toml_body: &str) -> Result<Option<LoadedScheduleConfig>> {
    let parsed: ConfigFile = toml::from_str(toml_body)?;
    match parsed.schedule {
        Some(raw) => build_config(raw, JobSource::Project),
        None => Ok(None),
    }
}

// trace:TASK-1222 | ai:codex
#[test]
// trace:TASK-1222.ac14b158 | ai:codex
fn task_1222_weekly_gc_reports_to_advisor_without_apply() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let registry = load_config(repo_root).unwrap().unwrap();
    let guard = registry
        .tasks
        .iter()
        .find(|t| t.name == "worktree-lifecycle-gc")
        .unwrap();
    assert!(guard.enabled);
    assert_eq!(guard.interval, Some(Duration::days(7)));
    let command = guard.command.as_ref().unwrap();
    assert_eq!(
        command.args,
        &["worktree", "gc", "--json", "--fail-on-findings"]
    );
    assert!(!command.hook_allowed);
    assert_eq!(command_timeout(command), HYGIENE_COMMAND_TIMEOUT);
    assert!(parse_scheduled_command("worktree gc --apply").is_err());
    assert!(parse_scheduled_command("worktree gc --yes --force").is_err());
    let route = registry
        .tasks
        .iter()
        .find(|t| t.name == "worktree-lifecycle-gc-route")
        .unwrap();
    assert!(route.enabled);
    assert_eq!(route.seats, vec!["advisor"]);
    assert_eq!(
        route.on.iter().map(ToString::to_string).collect::<Vec<_>>(),
        vec!["CronJobFailed:worktree-lifecycle-gc"]
    );
    assert!(route.command.is_none());
}

// trace:TASK-1596 | ai:codex
#[test]
fn task_1596_monthly_guard_is_superseded_by_weekly_gc() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let registry = load_config(repo_root).unwrap().unwrap();
    assert!(!registry
        .tasks
        .iter()
        .any(|t| t.name.starts_with("merged-worktrees-guard")));
    assert!(registry
        .tasks
        .iter()
        .any(|t| t.name == "worktree-lifecycle-gc" && t.enabled));
}

// trace:BUG-1746 | ai:codex
#[test]
fn bug_1746_mirror_sync_is_scheduled_but_hook_forbidden() {
    let cmd = parse_scheduled_command("remote mirror-sync").unwrap();
    assert_eq!(cmd.display, "remote mirror-sync");
    assert_eq!(cmd.args, &["remote", "mirror-sync", "--json"]);
    assert!(!cmd.hook_allowed, "mirror sync makes a network call");
    assert!(!cmd.args.contains(&"--force") && !cmd.args.contains(&"-f"));

    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    tick_with_executor(
        tmp.path(),
        config(vec![task("hub-mirror-sync", "1h", "remote mirror-sync")]),
        &mut state,
        at(12),
        true,
        ok_exec(Rc::clone(&seen)),
    )
    .unwrap();
    assert!(
        seen.borrow().is_empty(),
        "hook ticks must skip network jobs"
    );
}

// This pins the cadence trigger itself: command allowlisting alone must
// not cause a run when the project has no enabled cadence registration.
// trace:BUG-1746 | ai:codex
#[test]
fn bug_1746_cadence_dispatches_only_when_registered_and_enabled() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("aida-cli-lib has a workspace parent");
    let parsed = load_config(repo_root).unwrap().unwrap();
    let registered: Vec<Task> = parsed
        .tasks
        .into_iter()
        .filter(|t| t.name == "hub-mirror-sync")
        .collect();
    assert_eq!(registered.len(), 1, "repo must register the mirror cadence");
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    tick_with_executor(
        tmp.path(),
        config(registered),
        &mut state,
        at(12),
        false,
        ok_exec(Rc::clone(&seen)),
    )
    .unwrap();
    assert_eq!(&*seen.borrow(), &["remote mirror-sync"]);

    for tasks in [
        Vec::new(),
        vec![{
            let mut disabled = task("hub-mirror-sync", "1h", "remote mirror-sync");
            disabled.enabled = false;
            disabled
        }],
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = ScheduleState::default();
        let seen = Rc::new(RefCell::new(Vec::new()));
        tick_with_executor(
            tmp.path(),
            config(tasks),
            &mut state,
            at(12),
            false,
            ok_exec(Rc::clone(&seen)),
        )
        .unwrap();
        assert!(
            seen.borrow().is_empty(),
            "absent or disabled cadence must not dispatch"
        );
    }
}

// trace:BUG-1746 | ai:codex
#[test]
fn bug_1746_mirror_sync_failure_does_not_wake_unrelated_guard_routes() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("aida-cli-lib has a workspace parent");
    let parsed = load_config(repo_root).unwrap().unwrap();
    assert!(
        build_unbound_route_findings(&parsed.tasks).is_empty(),
        "repo route jobs must all be bound to their guard"
    );
    let route_names = [
        "hub-drift-guard-route",
        "disk-headroom-guard-route",
        "performance-guard-route",
        "watchdog-route",
        "worktree-lifecycle-gc-route",
    ];
    let routes: Vec<Task> = parsed
        .tasks
        .into_iter()
        .filter(|t| route_names.contains(&t.name.as_str()))
        .collect();
    assert_eq!(
        routes.len(),
        route_names.len(),
        "all selected repository route jobs are in fixture"
    );

    // The fake executor models an unreachable/rejecting mirror; tick must
    // persist the failure as CronJobFailed under the cadence job's name.
    let tmp = tempfile::tempdir().unwrap();
    let mut run_state = ScheduleState::default();
    tick_with_executor(
        tmp.path(),
        config(vec![task("hub-mirror-sync", "1h", "remote mirror-sync")]),
        &mut run_state,
        at(12),
        false,
        |_root, _cmd| {
            Ok(TaskOutcome {
                status: 1,
                stdout: String::new(),
                stderr: "mirror unavailable".into(),
            })
        },
    )
    .unwrap();
    let events = events::read_all(tmp.path());
    assert!(
        events.iter().any(|event| matches!(
            &event.kind,
            EventKind::CronJobFailed { job, error, .. }
                if job == "hub-mirror-sync" && error.contains("mirror unavailable")
        )),
        "failed cadence run must emit its own CronJobFailed: {events:?}"
    );

    bug_1655_route(tmp.path(), routes, &events);
    let store = store_root(tmp.path());
    let due: Vec<_> = route_names
        .iter()
        .filter(|name| schedule_ledger::load(&store, name).is_some_and(|l| l.due_since.is_some()))
        .collect();
    assert!(
        due.is_empty(),
        "transient mirror outage must not route guard jobs: {due:?}"
    );
}

// trace:STORY-1218 | ai:claude
#[test]
fn schedule_command_table_shift_tick_not_hook_allowed() {
    let cmd = parse_scheduled_command("shift tick").unwrap();
    assert_eq!(cmd.args, &["shift", "tick"]);
    assert!(
        !cmd.hook_allowed,
        "a per-turn hook tick must never be able to launch a drain"
    );
}

// STORY-2351: the hourly hygiene pass is a substrate job, off the
// per-turn hook path, with a longer kill ceiling than its soft budget.
// trace:STORY-2351 | ai:claude
#[test]
fn story_2351_session_hygiene_is_scheduled_off_the_hook_path() {
    let cmd = parse_scheduled_command("session  hygiene").unwrap();
    assert_eq!(cmd.args, &["session", "hygiene", "--format=human"]);
    assert!(
        !cmd.hook_allowed,
        "a per-turn hook must never delete caches"
    );
    assert_eq!(command_timeout(&cmd), HYGIENE_COMMAND_TIMEOUT);
    assert!(
        HYGIENE_COMMAND_TIMEOUT > crate::session_hygiene::SOFT_BUDGET,
        "the soft budget must defer the reclaim before the scheduler kills the run"
    );
    let reap = parse_scheduled_command("session reap").unwrap();
    assert_eq!(command_timeout(&reap), SCHEDULED_COMMAND_TIMEOUT);
    // The disk guard's floor reclaim runs under the default ceiling; its
    // own budget leaves the re-probe and report room before the kill.
    assert!(
        crate::maintenance_schedule::FLOOR_RECLAIM_BUDGET * 2 <= SCHEDULED_COMMAND_TIMEOUT,
        "the floor reclaim must stop well before the guard child is killed"
    );
}

// STORY-2351: this repo registers the hygiene pass hourly and routes its
// must-keep failures (only those) to the advisor.
// trace:STORY-2351 | ai:claude
#[test]
fn story_2351_project_config_registers_hourly_hygiene_and_its_route() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.aida/config.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let value: toml::Value = toml::from_str(&text).unwrap();
    let jobs = value["schedule"]["jobs"].as_array().unwrap();
    let job = |name: &str| {
        jobs.iter()
            .find(|j| j["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("{name} missing from .aida/config.toml"))
    };
    let hygiene = job("session-hygiene");
    assert_eq!(hygiene["command"].as_str(), Some("session hygiene"));
    assert_eq!(hygiene["every"].as_str(), Some("1h"));
    assert_eq!(hygiene["enabled"].as_bool(), Some(true));
    parse_scheduled_command(hygiene["command"].as_str().unwrap()).unwrap();
    let route = job("session-hygiene-route");
    assert_eq!(
        route["on"].as_array().unwrap(),
        &vec![toml::Value::from("CronJobFailed:session-hygiene")]
    );
    assert_eq!(
        route["seats"].as_array().unwrap(),
        &vec![toml::Value::from("advisor")]
    );
    assert_eq!(route["enabled"].as_bool(), Some(true));
}

// trace:STORY-2402 | ai:codex
#[test]
fn story2402_s4_resurface_is_timer_only() {
    let command = parse_scheduled_command("defer resurface").unwrap();
    assert_eq!(command.args, &["defer", "resurface"]);
    assert!(!command.hook_allowed);
}

#[test]
fn rejects_unknown_commands_with_valid_set() {
    let err = parse_scheduled_command("cache veryfy")
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown scheduled task command"));
    assert!(err.contains("cache verify"));
}

// Review follow-up: a scheduled child that never exits (a stalled network
// call inside a `doctor check` substrate job) must be killed at the
// timeout ceiling rather than left to run `run_now`/`try_tick_lock`
// indefinitely, and the outcome it produces must read as a FAILURE
// (PRIN-5: an unobserved result is never reported as ok), never as a
// silent success. Drives a real hanging `sleep` child through
// `run_with_kill_timeout` — the exact function `run_aida_command` calls
// in production — with a timeout far shorter than the sleep duration.
//
// unix-only: `sleep`/`sh` as fixtures, and the process-group kill this
// pins is itself a unix-only mechanism (see `kill_process_group` in
// lib.rs) — Windows keeps the pre-existing direct-child-only kill.
#[cfg(unix)]
#[test]
fn hanging_command_is_killed_at_the_timeout_and_reported_as_a_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = ProcessCommand::new("sleep");
    cmd.arg("30");
    let started = std::time::Instant::now();
    let outcome = run_with_kill_timeout(
        cmd,
        "sleep 30",
        tmp.path(),
        std::time::Duration::from_millis(300),
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "the 30s sleep must be killed near the 300ms timeout, not waited out; took {elapsed:?}"
    );
    assert_ne!(outcome.status, 0, "a timed-out child must never read as ok");
    assert_eq!(outcome.status, 124, "the conventional timeout(1) sentinel");
    assert!(
        outcome.stderr.contains("did not complete within"),
        "{}",
        outcome.stderr
    );

    // Wire the same outcome through `failure_trip` / `record_outcome_local`
    // the way the real tick does, to pin that a timeout actually trips the
    // job (non-zero status is all `failure_trip` requires) rather than
    // merely LOOKING like a failure in isolation.
    let task = task(
        "hang-guard",
        "1h",
        "doctor check remote-drift --fail-on-findings",
    );
    let trip = failure_trip(&task, at(12), &outcome);
    assert!(trip.is_some(), "a 124 exit must mint a failure trip");
}

// trace:BUG-2667 | ai:codex
#[cfg(unix)]
#[test]
fn shift_phase_timings_survive_scheduler_kill_and_reach_terminal_records() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = ProcessCommand::new("sh");
    cmd.args([
        "-c",
        r#"test "$AIDA_SHIFT_PHASE_TRACE" = 1 || exit 2
           printf 'aida-shift-phase-v1 %s\n' '0 0' '1 3' '2 3' '3 4' '4 5' '5 7' '6 8' '7 9' >&2
           printf 'aida-shift-phase-v1 7 11\naida-shift-phase-v1 8 nope\naida-shift-phase-v1 8 10' >&2
           sleep 30"#,
    ]);
    let outcome = run_with_kill_timeout(
        cmd,
        "shift tick",
        tmp.path(),
        std::time::Duration::from_secs(1),
    );
    assert_eq!(outcome.status, 124);
    let expected = concat!(
        "phases=[config=3ms,lock-and-state=0ms,drain-locks=1ms,events=1ms,",
        "machine-readiness=2ms,queue=1ms,park-history=1ms] last-phase=hold-markers@9ms"
    );
    let task = task("night-shift", "10m", "shift tick");
    let now = at(12);
    let trip = failure_trip(&task, now, &outcome);
    record_outcome_local(
        tmp.path(),
        &mut ScheduleState::default(),
        &task,
        now,
        &outcome,
        trip.as_ref(),
    );
    assert!(std::fs::read_to_string(log_path(tmp.path()))
        .unwrap()
        .contains(expected));
    let events = crate::events::read_all(tmp.path());
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::CronJobFailed { job, error, .. }
            if job == "night-shift" && error.starts_with(TIMEOUT_EXIT_PREFIX)
                && error.contains(expected)
    )));
}

#[cfg(unix)]
#[test]
fn shift_phase_timings_record_success_without_a_failure_event() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = ProcessCommand::new("sh");
    cmd.args([
        "-c",
        "printf 'aida-shift-phase-v1 0 0\naida-shift-phase-v1 20 0\n' >&2",
    ]);
    let outcome = run_with_kill_timeout(
        cmd,
        "shift tick",
        tmp.path(),
        std::time::Duration::from_secs(2),
    );
    assert_eq!(outcome.status, 0);
    let task = task("night-shift", "10m", "shift tick");
    let mut state = ScheduleState::default();
    let now = at(12);
    record_outcome_local(tmp.path(), &mut state, &task, now, &outcome, None);
    assert_eq!(state.tasks["night-shift"].last_success_at, Some(now));
    let log = std::fs::read_to_string(log_path(tmp.path())).unwrap();
    assert!(log.contains("phases=[config=0ms] last-phase=finished@0ms"));
    assert!(crate::events::read_all(tmp.path()).is_empty());
}

// Review follow-up: the GRANDCHILD case — a direct child that
// backgrounds a long-running descendant and then waits on it (`sh -c
// 'sleep 30 & wait'`, the same shape a credential-manager helper or a
// backgrounded git op takes) inherits the pipe write ends too. Killing
// only the direct child (old `Child::kill`-only behavior) would leave
// that grandchild alive, still holding stdout/stderr open, and the
// reader threads' `read_to_end` blocked on them — this is exactly the
// gap `kill_process_group`'s `killpg` closes: `sh` and `sleep` share one
// process group (`process_group(0)` at spawn), so one SIGKILL reaps
// both. Must return within about the ceiling plus slack, not anywhere
// near the 30s the grandchild alone would otherwise run.
#[cfg(unix)]
#[test]
fn hanging_grandchild_is_reaped_via_process_group_kill() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = ProcessCommand::new("sh");
    cmd.arg("-c").arg("sleep 30 & wait");
    let ceiling = std::time::Duration::from_secs(2);
    let started = std::time::Instant::now();
    let outcome = run_with_kill_timeout(cmd, "sh -c 'sleep 30 & wait'", tmp.path(), ceiling);
    let elapsed = started.elapsed();
    assert!(
        elapsed < ceiling + std::time::Duration::from_secs(3),
        "the backgrounded grandchild must be reaped with the parent via killpg, not \
             outlive it and wedge the read; ceiling {ceiling:?}, took {elapsed:?}"
    );
    assert_eq!(
        outcome.status, 124,
        "killed-on-timeout must read as failed, never ok"
    );
}

// BUG-1557: every `command = "..."` string the scaffolded config template
// ships (commented-out examples included — those are exactly the ones a
// project owner un-comments) must parse through `parse_scheduled_command`,
// or the job errors on every tick forever while sitting in config looking
// like a guard.
//
// Deliberately ONE-DIRECTIONAL: the allowlist may (and does) contain
// entries with no scaffolded example — `fetch --code-only`, `store
// compact`, `store gc` — and that is correct, not a defect. A set-equality
// check would fail today for those three false reasons and invite the
// check to be weakened or deleted. Only "scaffolded but unparseable" is a
// bug, so that is the only direction this test asserts.
//
// The extraction is scoped to `[[schedule.jobs]]` blocks specifically
// (tracking block boundaries line-by-line), NOT a blanket
// `command *= *"` grep. That is a deliberate exclusion, recorded here
// rather than discovered as a failure: the leading doc comment in
// `init_schedule_config_section` contains a literal placeholder,
// `command = "<allow-listed aida subcommand>"`, that documents the
// convention rather than declaring a job, and a naive extractor would
// pick it up and it would never parse.
// trace:BUG-1557 | ai:claude
fn scaffolded_job_commands(section: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut in_job_block = false;
    for line in section.lines() {
        let stripped = line.trim().trim_start_matches('#').trim();
        if stripped.starts_with("[[") {
            in_job_block = stripped == "[[schedule.jobs]]";
            continue;
        }
        if stripped.starts_with('[') {
            in_job_block = false;
            continue;
        }
        if !in_job_block {
            continue;
        }
        if let Some((key, value)) = stripped.split_once('=') {
            if key.trim() == "command" {
                if let Some(inner) = value
                    .trim()
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                {
                    commands.push(inner.to_string());
                }
            }
        }
    }
    commands
}

#[test]
fn scaffold_extraction_excludes_the_documentation_placeholder() {
    let section = crate::init_cmd::init_schedule_config_section();
    assert!(
        section.contains("<allow-listed aida subcommand>"),
        "the doc placeholder this test guards against moved or was removed; \
             update this test rather than deleting it silently"
    );
    let commands = scaffolded_job_commands(section);
    assert!(
        !commands.iter().any(|c| c.contains("allow-listed")),
        "extraction picked up the documentation placeholder, not a real job: {commands:?}"
    );
}

/// STORY-1689: this repository's own config registers the live-binary
/// promote job and binds its failure route to the advisor; the route's
/// `CronJobFailed:<job>` binding names a real job, so it loads enabled.
// trace:STORY-1689.ac481f1d | ai:claude
#[test]
fn repo_config_registers_dev_autopromote_and_its_advisor_route() {
    let tmp = autopromote_project();
    let mut config = load_config(tmp.path()).unwrap().expect("a [schedule]");
    disable_unknown_bindings(&mut config);
    check_dev_autopromote_schedule(&config);
}

// trace:BUG-3104 | ai:codex
#[test]
fn bug_3104_project_autopromote_runs_every_two_hours() {
    let tmp = autopromote_project();
    let config = load_display_registry(tmp.path()).unwrap().unwrap();
    assert_eq!(
        check_dev_autopromote_schedule(&config),
        Some(Duration::hours(2))
    );
}

fn autopromote_project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let repo_config = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.aida/config.toml");
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::copy(&repo_config, tmp.path().join(".aida/config.toml")).unwrap();
    tmp
}

fn check_dev_autopromote_schedule(config: &LoadedScheduleConfig) -> Option<Duration> {
    let job = config
        .tasks
        .iter()
        .find(|t| t.name == "dev-autopromote")
        .expect("dev-autopromote job");
    assert!(job.enabled && job.problem.is_none());
    let command = job.command.as_ref().expect("a substrate command");
    assert_eq!(command.args, ["dev", "build", "--if-main-green"]);
    assert!(!command.hook_allowed, "it fetches; never on the hook path");
    let route = config
        .tasks
        .iter()
        .find(|t| t.name == "dev-autopromote-route")
        .expect("dev-autopromote-route");
    assert!(
        route.enabled && route.problem.is_none(),
        "{:?}",
        route.problem
    );
    assert_eq!(route.seats, vec!["advisor".to_string()]);
    assert_eq!(
        route.on.iter().map(ToString::to_string).collect::<Vec<_>>(),
        vec!["CronJobFailed:dev-autopromote".to_string()]
    );
    // TASK-2272 (TASK-2291): the route also fires for a tick that errored
    // or was killed on the scheduler's timeout, not only a failed build.
    // trace:TASK-2272 | ai:claude
    let prompt = route.prompt.as_deref().unwrap_or_default();
    assert!(prompt.contains("errored or timed out"), "{prompt}");
    assert!(
        !prompt.starts_with("The scheduled live-binary build failed"),
        "{prompt}"
    );
    job.interval
}

#[test]
fn every_scaffolded_job_command_parses() {
    let section = crate::init_cmd::init_schedule_config_section();
    let commands = scaffolded_job_commands(section);
    // Sanity floor so a broken extractor (e.g. one that stops matching
    // `[[schedule.jobs]]` blocks entirely) can't silently pass by finding
    // zero commands.
    assert!(
        commands.len() >= 5,
        "expected at least 5 scaffolded `command = ...` examples, found {}: {commands:?}",
        commands.len()
    );
    for command in &commands {
        parse_scheduled_command(command).unwrap_or_else(|e| {
            panic!(
                "scaffolded example `command = \"{command}\"` does not parse \
                     as an allowlisted scheduled command: {e}"
            )
        });
    }
}

#[test]
fn tick_runs_only_due_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    state.tasks.insert(
        "recent".to_string(),
        TaskState {
            last_run_at: Some(at(11)),
            ..TaskState::default()
        },
    );
    let seen = Rc::new(RefCell::new(Vec::new()));
    let out = tick_with_executor(
        tmp.path(),
        config(vec![
            task("due", "1h", "cache verify"),
            task("recent", "24h", "queue gc"),
        ]),
        &mut state,
        at(12),
        false,
        ok_exec(Rc::clone(&seen)),
    )
    .unwrap();
    assert_eq!(&*seen.borrow(), &["cache verify"]);
    assert_eq!(out, vec!["schedule tick: due ok"]);
    // The run is ledgered per job under the store root.
    let ledger = schedule_ledger::load(&store_root(tmp.path()), "due").unwrap();
    assert_eq!(ledger.last_run, Some(at(12)));
    assert_eq!(ledger.result.as_deref(), Some("ok"));
    assert_eq!(
        ledger.last_by.as_ref().map(|b| b.seat.as_str()),
        Some("substrate")
    );
}

// trace:TASK-1281 | ai:codex
#[test]
fn ledger_failure_does_not_lose_local_run_suppression() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(store_root(tmp.path()), "not a directory").unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let out = tick_with_executor(
        tmp.path(),
        config(vec![task("cache", "1h", "cache verify")]),
        &mut state,
        at(12),
        false,
        ok_exec(Rc::clone(&seen)),
    )
    .unwrap();
    assert_eq!(out, vec!["schedule tick: cache ok"]);
    assert_eq!(state.tasks["cache"].last_run_at, Some(at(12)));
    assert_eq!(
        load_state(tmp.path()).unwrap().tasks["cache"].last_run_at,
        Some(at(12))
    );
}

// trace:TASK-1281 | ai:codex
#[test]
fn legacy_fires_task_has_no_run_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let legacy = Task {
        name: "legacy".into(),
        kind: JobKind::FiresTask,
        seats: vec!["*".into()],
        command: None,
        prompt: None,
        interval: Some(Duration::hours(1)),
        on: Vec::new(),
        repeat_after: Vec::new(),
        when: None,
        when_raw: None,
        while_: None,
        while_raw: None,
        quiet_hours: None,
        enabled: true,
        source: JobSource::Project,
        watch_skip: None,
        problem: None,
        invalid_command: None,
        extension: None,
        note: None,
    };
    let mut state = ScheduleState::default();
    let lines = run_with_executor(
        tmp.path(),
        config(vec![legacy]),
        &mut state,
        at(12),
        Some("legacy"),
        |_root, _command| unreachable!(),
    )
    .unwrap();
    assert!(lines.is_empty());
}

// trace:TASK-1281 | ai:codex
// trace:BUG-1595 | ai:claude
#[test]
fn tick_lock_is_nonblocking_and_reusable() {
    let tmp = tempfile::tempdir().unwrap();
    let first = try_tick_lock(tmp.path()).unwrap().unwrap();
    assert!(try_tick_lock(tmp.path()).unwrap().is_none());
    drop(first);

    // BUG-1595 (recurrence of BUG-1303): re-locking right after drop can
    // still observe contention under `--test-threads` parallelism, even
    // though this process's own fd for the lock file is closed.
    //
    // Root cause, not a test artifact: `try_tick_lock` takes an
    // fs2 `flock`(2)-style advisory lock, which is owned by the OPEN
    // FILE DESCRIPTION, not by this process's fd. `std::fs::File`
    // already opens with `O_CLOEXEC` (confirmed via strace: the
    // `openat` call carries `O_CLOEXEC`), so that is not the gap.
    // The gap is that `O_CLOEXEC` only takes effect at `execve()` — it
    // does nothing about `fork()` itself. `aida-cli-lib`'s test binary
    // shells out to git constantly (`std::process::Command`, 700+
    // call sites), and every such spawn forks the *whole* process,
    // which briefly duplicates every open fd — including this test's
    // lock fd, if it happens to be open at that instant — into the
    // child. For the short fork()..execve() window the child holds
    // its own reference to the same open file description, so the
    // advisory lock stays held even after `drop(first)` closes our
    // fd. Switching to Linux OFD locks (`fcntl(F_OFD_SETLK)`) would
    // not close this gap either: POSIX defines OFD locks as
    // inherited across `fork()` exactly like `flock()` (a copy of
    // the fd from `fork()` refers to the same open file description
    // and shares its OFD lock). So this window is not a bug in the
    // lock; it is real, unavoidable, and cannot be raced out of the
    // implementation by picking a different lock primitive. The
    // bounded retry below is what BUG-1595 calls for in that case.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let reacquired = loop {
        match try_tick_lock(tmp.path()).unwrap() {
            Some(guard) => break Some(guard),
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            None => break None,
        }
    };
    assert!(
        reacquired.is_some(),
        "lock was not reacquired within 2s of dropping the first guard"
    );
}

// A chatty tick advances the store once, regardless of job count.
// trace:TASK-1280 | ai:codex
#[test]
fn tick_batches_three_job_ledgers_into_one_store_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    std::fs::create_dir_all(&store).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&store)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "AIDA Test"]);
    git(&["config", "user.email", "aida@example.invalid"]);

    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let out = tick_with_executor(
        tmp.path(),
        config(vec![
            task("one", "1h", "cache verify"),
            task("two", "1h", "queue gc"),
            task("three", "1h", "session reap"),
        ]),
        &mut state,
        at(12),
        false,
        ok_exec(Rc::clone(&seen)),
    )
    .unwrap();

    assert_eq!(out.len(), 3);
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(schedule_ledger::load_all(&store).len(), 3);
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-097.ace81ddf | ai:claude
#[test]
fn bridge_job_reconciles_without_yes_and_routes_failures_to_advisor() {
    let tasks = bridge_tasks(None).unwrap();
    let job = &tasks[0];
    assert_eq!(job.name, crate::store_local::BRIDGE_JOB);
    assert_eq!(job.kind, JobKind::Substrate);
    assert_eq!(job.source, JobSource::Local);
    assert_eq!(job.interval, Some(Duration::hours(1)));
    assert!(job.enabled);
    let argv = job.command.as_ref().unwrap().args;
    assert_eq!(argv, ["remote", "reconcile", "--execute"]);
    assert!(
        !argv.contains(&"--yes"),
        "identity content must stop the run"
    );
    assert!(!job.command.as_ref().unwrap().hook_allowed);

    let route = &tasks[1];
    assert_eq!(route.name, crate::store_local::BRIDGE_ROUTE_JOB);
    assert_eq!(route.kind, JobKind::Seat);
    assert!(route.applies_to_seat("advisor"));
    assert_eq!(
        route.on,
        vec![EventTrigger {
            kind: "CronJobFailed".to_string(),
            job: Some(crate::store_local::BRIDGE_JOB.to_string()),
        }]
    );

    let slower = bridge_tasks(Some("6h")).unwrap();
    assert_eq!(slower[0].interval, Some(Duration::hours(6)));
    assert!(bridge_tasks(Some("soon")).is_err());
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-097.acc25d32 | ai:claude
#[test]
fn tracked_reconcile_job_never_runs() {
    let cfg = parse_project(
        r#"
[schedule]
[[schedule.jobs]]
name = "reconcile-everywhere"
command = "remote reconcile --execute"
every = "1h"
enabled = true
"#,
    )
    .unwrap()
    .unwrap();
    let job = &cfg.tasks[0];
    assert!(
        job.command.is_none(),
        "a tracked job must not get a runnable command"
    );
    let invalid = job.invalid_command.as_ref().unwrap();
    assert!(invalid.error.contains("hub bridge"), "{}", invalid.error);
    // The machine-global layer applies to every clone too.
    let rebuilt = build_task(
        JobConfig {
            name: "g".into(),
            command: Some("remote reconcile --execute".into()),
            prompt: None,
            interval: Some("1h".into()),
            on: Vec::new(),
            repeat_after: None,
            when: None,
            while_: None,
            quiet_hours: None,
            enabled: true,
            seats: Vec::new(),
            kind: None,
            extension: None,
            args: None,
            project: None,
        },
        JobSource::Global,
    )
    .unwrap();
    assert!(rebuilt.command.is_none() && rebuilt.invalid_command.is_some());
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-097.acc25d32 | ai:claude
// trace:STORY-B6B1278890774EF993D2EBC327862470-097.ac3ff691 | ai:claude
#[test]
fn only_a_clone_marked_bridge_gets_the_bridge_jobs() {
    let home = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join(".aida")).unwrap();
    std::fs::write(
        project.path().join(".aida/config.toml"),
        r#"
[schedule]
[[schedule.jobs]]
name = "hub-drift-guard"
command = "doctor check remote-drift --fail-on-findings"
every = "6h"
enabled = true
"#,
    )
    .unwrap();
    let names = |root: &Path| -> Vec<String> {
        load_registry(root)
            .unwrap()
            .unwrap()
            .tasks
            .iter()
            .map(|t| t.name.clone())
            .collect()
    };
    assert_eq!(names(project.path()), vec!["hub-drift-guard"]);

    let layer = home
        .path()
        .join(".aida")
        .join(crate::store_local::LOCAL_LAYER_FILE);
    let key = crate::store_local::clone_key(project.path());
    crate::store_local::write_bridge(&layer, &key, true).unwrap();
    let registry = load_registry(project.path()).unwrap().unwrap();
    let got: Vec<&str> = registry.tasks.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        got,
        vec![
            "hub-drift-guard",
            crate::store_local::BRIDGE_JOB,
            crate::store_local::BRIDGE_ROUTE_JOB
        ]
    );
    // The drift guard stays the escalation for what the bridge cannot union.
    assert!(registry.tasks[0].enabled && registry.tasks[0].problem.is_none());
    assert!(registry.tasks.iter().all(|t| t.enabled));

    // Another clone on the same machine is not the bridge.
    let other = tempfile::tempdir().unwrap();
    assert!(load_registry(other.path())
        .unwrap()
        .is_none_or(|c| c.tasks.is_empty()));
}

// trace:TASK-3903 | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-1418.AC1 | ai:codex
#[test]
fn watch_host_requires_agreement_and_a_known_node() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for (dir, node) in [(&a, "A"), (&b, "B")] {
        init_watch_node(dir.path(), node);
        tracking(dir.path(), Some("Unknown"));
        sync_local(dir.path());
        check(dir.path(), None);
        tracking(dir.path(), None);
        sync_local(dir.path());
        check(dir.path(), None);
        tracking(dir.path(), Some("A"));
        sync_local(dir.path());
        check(dir.path(), (node == "B").then_some("A"));
    }
    crate::main_watch::tests::assert_scheduled_red_alert(a.path());
    tracking(a.path(), Some("B"));
    sync_local(a.path());
    check(a.path(), Some("B"));
    check(b.path(), Some("A")); // B has not fetched yet.
    {
        let _routing = crate::test_env::EnvVarGuard::set("GIT_DIR", b.path().join(".git"));
        check(a.path(), Some("B"));
    }
    tracking(b.path(), Some("B"));
    check(b.path(), None);
    sync_local(b.path());
    check(b.path(), None);
    crate::main_watch::tests::assert_scheduled_red_alert(b.path());
    let root = a.path();
    for invalid in ["/checkout/B", "B ", "bad.token!", "", "Retired", "b"] {
        tracking(root, Some(invalid));
        sync_local(root);
        check(root, None);
    }
    tracking(root, Some("B"));
    sync_local(root);
    git(
        root,
        &["update-ref", "refs/heads/origin/main", "refs/heads/main"],
    );
    tracking(root, Some("A"));
    sync_local(root);
    {
        let bin = tempfile::tempdir().unwrap();
        crate::test_exec::write_executable(
            &bin.path().join("git"),
            "#!/bin/sh\n[ \"$GIT_NO_LAZY_FETCH\" = 1 ] || exit 1\nexec /usr/bin/git \"$@\"\n",
        );
        let _path = crate::test_env::EnvVarGuard::prepend_path(bin.path());
        assert_eq!(agreed_watch_host(root).as_deref(), Some("A"));
    }
    git(
        root,
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
    );
    assert!(agreed_watch_host(root).is_none());
    check(root, None);
    tracking(root, Some("B"));
    sync_local(root);
    let config = root.join(".aida/config.toml");
    let original = std::fs::read_to_string(&config).unwrap();
    let job = |cmd, enabled| {
        format!("[[schedule.jobs]]\nname='same'\ncommand='{cmd}'\nevery='5m'\nenabled={enabled}\n")
    };
    let watch = job("land watch", false);
    let other = job("doctor", true);
    for jobs in [format!("{watch}{other}"), format!("{other}{watch}")] {
        std::fs::write(&config, jobs).unwrap();
        let seen = Rc::default();
        let lines = run_now(root, Some("same"), ok_exec(Rc::clone(&seen))).unwrap();
        assert_eq!(*seen.borrow(), ["doctor"]);
        assert!(lines.contains(&"skipped: watch_host is B".into()));
    }
    std::fs::write(config, original).unwrap();
    git(
        root,
        &[
            "update-ref",
            "refs/tags/refs/remotes/origin/main",
            "refs/heads/main",
        ],
    );
    git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
    assert!(agreed_watch_host(root).is_none());
    check(root, None);
    let seen = Rc::default();
    run_now(root, Some("renamed-watch"), ok_exec(Rc::clone(&seen))).unwrap();
    assert_eq!(*seen.borrow(), ["land watch"]);
    git(
        root,
        &["update-ref", "refs/remotes/origin/main", "refs/heads/main"],
    );
    let identity = store_root(root).join(".aida/node.toml");
    std::fs::remove_file(&identity).unwrap();
    check(root, None);
    std::fs::write(identity, "[").unwrap();
    check(root, None);

    fn check(root: &Path, skip: Option<&str>) {
        let registry = load_registry(root).unwrap().unwrap();
        assert_eq!(registry.tasks.iter().any(is_land_watch), skip.is_none());
        let rows = status_rows(root, &all_tasks(root).unwrap(), at(12), Ok(None)).unwrap();
        let row = rows.iter().find(|r| r.name == "renamed-watch").unwrap();
        assert_eq!(row.enabled, skip.is_none());
        if let Some(host) = skip {
            assert_eq!(row.status, format!("skipped: watch_host is {host}"));
        }
        let mut cron = Vec::new();
        emit_cron(root, &mut cron).unwrap();
        assert!(String::from_utf8(cron).unwrap().contains("renamed-watch"));
    }
}

// trace:BUG-2894 | ai:codex
#[test]
fn watch_host_accepts_canonical_label_and_root_ids() {
    use crate::landing_policy::registered_watch_host;

    let store = tempfile::tempdir().unwrap();
    let store = store.path();
    let registry = store.join("registry");
    std::fs::create_dir(&registry).unwrap();
    let label_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let root_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let unknown_id = "cccccccccccccccccccccccccccccccc";
    std::fs::write(
        registry.join("node_aliases.toml"),
        format!("[[binding]]\nlabel='HOME'\nnode='{label_id}'\n"),
    )
    .unwrap();
    std::fs::write(
        registry.join("root.yaml"),
        format!("holder_node: '{root_id}'\nepoch: 1\n"),
    )
    .unwrap();
    assert!(registered_watch_host(store, label_id).unwrap());
    assert!(registered_watch_host(store, root_id).unwrap());
    assert!(!registered_watch_host(store, unknown_id).unwrap());
    assert!(!registered_watch_host(store, &label_id.to_ascii_uppercase()).unwrap());

    for (host, row, retired) in [
        (label_id, label_id.to_owned(), true),
        (label_id, label_id.to_ascii_uppercase(), true),
        (label_id, label_id.to_ascii_uppercase(), false),
        (root_id, root_id.to_owned(), true),
    ] {
        let mut nodes = aida_core::node::NodeRegistry::default();
        nodes.register_specific(row, 0, String::new(), None);
        nodes.nodes[0].retired_at = retired.then(Utc::now);
        std::fs::write(
            registry.join("nodes.toml"),
            toml::to_string(&nodes).unwrap(),
        )
        .unwrap();
        assert!(!registered_watch_host(store, host).unwrap());
    }
    std::fs::write(registry.join("nodes.toml"), "[").unwrap();
    assert!(registered_watch_host(store, label_id).is_err());
}

// trace:BUG-2894 | ai:codex
#[test]
fn watch_host_keeps_exact_row_behavior_when_aliases_are_malformed() {
    use crate::landing_policy::registered_watch_host;

    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for clone in ["Rack1", "rack1"] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        init_watch_node(root, clone);
        let store = store_root(root);
        let path = store.join("registry/nodes.toml");
        let mut nodes = aida_core::node::NodeRegistry::default();
        for id in ["Rack1", "rack1"] {
            nodes.register_specific(id.into(), 0, String::new(), None);
        }
        std::fs::write(&path, toml::to_string(&nodes).unwrap()).unwrap();
        std::fs::write(store.join("registry/node_aliases.toml"), "[").unwrap();
        assert!(registered_watch_host(&store, "Rack1").unwrap());
        tracking(root, Some("Rack1"));
        sync_local(root);
        let runs_watch = || {
            load_registry(root)
                .unwrap()
                .unwrap()
                .tasks
                .iter()
                .any(is_land_watch)
        };
        assert_eq!(runs_watch(), clone == "Rack1");

        nodes.nodes[0].retired_at = Some(Utc::now());
        std::fs::write(&path, toml::to_string(&nodes).unwrap()).unwrap();
        assert!(!registered_watch_host(&store, "Rack1").unwrap());
        assert!(registered_watch_host(&store, "rack1").unwrap());
        assert!(runs_watch());

        let full_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let error = registered_watch_host(&store, full_id).unwrap_err();
        assert!(format!("{error:#}").contains("node_aliases.toml"));
        tracking(root, Some(full_id));
        sync_local(root);
        assert!(runs_watch());
    }
}

#[path = "maintenance_schedule_done_tests.rs"]
mod done_tests;
#[path = "maintenance_schedule_due_mail_tests.rs"]
mod due_mail_tests;

fn git(root: &Path, args: &[&str]) {
    assert!(crate::test_git::git_command()
        .current_dir(root)
        .args(args)
        .status()
        .unwrap()
        .success());
}
fn init_watch_node(root: &Path, node: &str) {
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let store = store_root(root);
    std::fs::create_dir(&store).unwrap();
    crate::test_git::commit_fixture(&store);
    std::fs::create_dir(store.join(".aida")).unwrap();
    let mut nodes = aida_core::node::NodeRegistry::default();
    for id in ["A", "B"] {
        nodes.register_specific(id.into(), 0, String::new(), None);
    }
    nodes.register_specific("Retired".into(), 0, String::new(), None);
    nodes.nodes.last_mut().unwrap().retired_at = Some(Utc::now());
    std::fs::create_dir_all(store.join("registry")).unwrap();
    std::fs::write(
        store.join("registry/nodes.toml"),
        toml::to_string(&nodes).unwrap(),
    )
    .unwrap();
    let identity = store.join(".aida/node.toml");
    std::fs::write(
        &identity,
        format!("node_id='{node}'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'"),
    )
    .unwrap();
}
fn tracking(root: &Path, host: Option<&str>) {
    let mut body = String::from(
        "[[schedule.jobs]]\nname='renamed-watch'\ncommand='land watch'\nevery='5m'\nenabled=true\n",
    );
    if let Some(host) = host {
        body.push_str(&format!("[landing]\nwatch_host = '{host}' # designation\n"));
    }
    std::fs::write(root.join(".aida/config.toml"), body).unwrap();
    crate::review_blocking::commit_config_for_test(root);
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
}
fn sync_local(root: &Path) {
    git(
        root,
        &["update-ref", "refs/heads/main", "refs/remotes/origin/main"],
    );
}

/// The install path's stopgap retirement removes the marker line on the
/// bridge clone and leaves the crontab alone on any other clone.
// trace:STORY-B6B1278890774EF993D2EBC327862470-097.ac9e5341 | ai:claude
#[test]
fn install_retires_the_stopgap_cron_only_on_the_bridge_clone() {
    let home = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
    let bridge = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let layer = home
        .path()
        .join(".aida")
        .join(crate::store_local::LOCAL_LAYER_FILE);
    crate::store_local::write_bridge(&layer, &crate::store_local::clone_key(bridge.path()), true)
        .unwrap();
    let stopgap = "# aida-store-reconcile\n\
                       0 * * * * flock -n ~/.aida/store-reconcile.lock aida remote reconcile --execute\n\
                       30 2 * * * backup.sh\n";
    let crontab = std::cell::RefCell::new(stopgap.to_string());
    let remove = || -> Result<bool> {
        let next = crate::store_local::crontab_without_stopgap(&crontab.borrow());
        Ok(next.map(|body| *crontab.borrow_mut() = body).is_some())
    };

    retire_stopgap_reconcile_cron(other.path(), remove);
    assert_eq!(
        *crontab.borrow(),
        stopgap,
        "a non-bridge clone keeps the stopgap"
    );

    retire_stopgap_reconcile_cron(bridge.path(), remove);
    assert_eq!(*crontab.borrow(), "30 2 * * * backup.sh\n");
}

// trace:TASK-1532 | ai:agy
#[test]
fn min_gap_suppresses_recent_tick() {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", tmp.path());
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida/config.toml"),
        r#"
[schedule]
min_gap = "60s"

[[schedule.tasks]]
name = "cache"
command = "cache verify"
interval = "1h"
enabled = true
"#,
    )
    .unwrap();
    let state = ScheduleState {
        last_tick_at: Some(Utc::now()),
        tasks: BTreeMap::new(),
    };
    save_state(tmp.path(), &state).unwrap();
    let lines = tick(tmp.path(), false, None).unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("suppressed by min-gap"));
}

// BUG-1600: `~/.aida/schedule-tick.log` must never grow without bound —
// a stale/misconfigured cron entry that fails identically every 15
// minutes must not flood it forever.
// trace:BUG-1600 | ai:claude
#[test]
fn bound_global_schedule_log_leaves_small_file_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", tmp.path());
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    let log = tmp.path().join(".aida").join("schedule-tick.log");
    std::fs::write(&log, "small content\n").unwrap();

    bound_global_schedule_log();

    let body = std::fs::read_to_string(&log).unwrap();
    assert_eq!(body, "small content\n", "well under the cap → untouched");
}

#[test]
fn bound_global_schedule_log_truncates_when_over_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", tmp.path());
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    let log = tmp.path().join(".aida").join("schedule-tick.log");
    // The exact repeated-failure shape BUG-1600 produced: the same
    // error line, over and over, forever.
    let line = "error: `aida schedule tick --format json` is unsupported\n";
    let repeats = (GLOBAL_SCHEDULE_LOG_MAX_BYTES as usize / line.len()) + 100;
    let big = line.repeat(repeats);
    std::fs::write(&log, &big).unwrap();
    let before_len = std::fs::metadata(&log).unwrap().len();
    assert!(
        before_len > GLOBAL_SCHEDULE_LOG_MAX_BYTES,
        "test setup sanity"
    );

    bound_global_schedule_log();

    let after = std::fs::read_to_string(&log).unwrap();
    assert!(
        (after.len() as u64) <= GLOBAL_SCHEDULE_LOG_MAX_BYTES,
        "must be at/under the cap after truncation: {} bytes",
        after.len()
    );
    assert!(
        after.contains("truncated"),
        "must leave evidence that truncation happened: {after}"
    );
    // The newest content (the tail of the repeated line) must survive —
    // truncation drops the OLDEST bytes, not the newest.
    assert!(
        after.trim_end().ends_with(line.trim_end()),
        "must keep the newest lines: {after}"
    );
}

#[test]
fn tick_bounds_global_schedule_log_for_timer_but_not_hook_invocation() {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", tmp.path());
    // trace:BUG-1804 | ai:codex
    // The log is already test-local. Use separate project locks: a parallel
    // subprocess spawn can retain the hook's flock briefly after it returns
    // (see tick_lock_is_nonblocking_and_reusable), making a timer tick on the
    // same root skip housekeeping. Both projects still share this temp home.
    let hook_root = tmp.path().join("hook-project");
    let timer_root = tmp.path().join("timer-project");
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    let log = tmp.path().join(".aida").join("schedule-tick.log");
    assert_eq!(global_schedule_log_path().as_deref(), Some(log.as_path()));
    let line = "error: unsupported\n";
    let big = line.repeat((GLOBAL_SCHEDULE_LOG_MAX_BYTES as usize / line.len()) + 100);
    let big_len = big.len() as u64;

    // A HOOK tick (the per-turn invoker) leaves the log alone — it's
    // meant to stay minimal, and the installed hook script redirects
    // its own output to /dev/null anyway.
    std::fs::write(&log, &big).unwrap();
    let hook_lines = tick(&hook_root, true, None).unwrap();
    assert!(hook_lines.is_empty(), "hook tick must run: {hook_lines:?}");
    let after_hook = std::fs::metadata(&log).unwrap().len();
    assert_eq!(
        after_hook, big_len,
        "a hook tick must not touch the global log"
    );

    // A timer/cron-shaped tick (hook = false — the shape the installed
    // crontab entry uses) bounds it.
    let timer_lines = tick(&timer_root, false, None).unwrap();
    assert!(
        timer_lines.is_empty(),
        "timer tick must run: {timer_lines:?}"
    );
    let after_timer = std::fs::metadata(&log).unwrap().len();
    assert!(
        after_timer <= GLOBAL_SCHEDULE_LOG_MAX_BYTES,
        "a non-hook (timer/cron) tick must bound the log: {after_timer} bytes"
    );
}

#[test]
fn failing_task_logs_and_later_task_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let seen_exec = Rc::clone(&seen);
    tick_with_executor(
        tmp.path(),
        config(vec![
            task("bad", "1h", "cache verify"),
            task("good", "1h", "queue gc"),
        ]),
        &mut state,
        at(12),
        false,
        move |_root, cmd| {
            seen_exec.borrow_mut().push(cmd.display.to_string());
            Ok(TaskOutcome {
                status: if cmd.display == "cache verify" { 2 } else { 0 },
                stdout: String::new(),
                stderr: "boom".to_string(),
            })
        },
    )
    .unwrap();
    assert_eq!(&*seen.borrow(), &["cache verify", "queue gc"]);
    let log = std::fs::read_to_string(log_path(tmp.path())).unwrap();
    assert!(log.contains("task=bad"));
    assert!(log.contains("boom"));
    let ledger = schedule_ledger::load(&store_root(tmp.path()), "bad").unwrap();
    assert_eq!(ledger.result.as_deref(), Some("failed:2"));
}

fn performance_json(denominator: usize) -> String {
    serde_json::json!({
            "total": 1,
            "findings": [],
            "performance_audits": [{
                "command": "show",
                "budget_ms": 1000,
                "over_budget": if denominator == 0 { 0 } else { 19 },
                "denominator": denominator,
                "proportion_millipercent": if denominator == 0 { 0 } else { 19700 },
                "tolerated_millipercent": 10000,
                "window_hours": 24,
                "worst_ms": if denominator == 0 { serde_json::Value::Null } else { serde_json::json!(165672) },
                "excluded_samples": 3,
                "lineage_scoped": true
            }]
        })
        .to_string()
}

// trace:BUG-1573 | ai:codex
#[test]
fn performance_failure_is_auditable_and_routed_by_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    tick_with_executor(
        tmp.path(),
        config(vec![task(
            "performance-guard",
            "1h",
            "doctor check performance --fail-on-findings",
        )]),
        &mut state,
        at(12),
        false,
        |_root, _cmd| {
            Ok(TaskOutcome {
                status: 1,
                stdout: performance_json(96),
                stderr: "format hint that must not replace evidence".into(),
            })
        },
    )
    .unwrap();

    let ledger = schedule_ledger::load(&store_root(tmp.path()), "performance-guard").unwrap();
    let trip = ledger.failure_trips.last().unwrap();
    let audit = &trip.performance[0];
    assert_eq!(
        (audit.proportion_millipercent, audit.denominator),
        (19_700, 96)
    );
    assert_eq!(
        (audit.budget_ms, audit.tolerated_millipercent),
        (1000, 10_000)
    );
    assert_eq!(audit.worst_ms, Some(165_672));

    let events = events::read_all(tmp.path());
    let routed = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::CronJobFailed {
                trip_id,
                performance,
                ..
            } => Some((trip_id.as_deref(), performance)),
            _ => None,
        })
        .unwrap();
    assert_eq!(routed.0, Some(trip.trip_id.as_str()));
    assert_eq!(routed.1, &trip.performance);

    // Consumer-side proof: the routed event makes the advisor job due,
    // and carries enough evidence to perform its prompt without rerunning.
    let mut route_state = ScheduleState::default();
    route_state.tasks.insert(
        "performance-guard-route".into(),
        TaskState {
            last_seen_event_ts: Some(at(11)),
            ..Default::default()
        },
    );
    tick_core(
        tmp.path(),
        config(vec![seat_task(
            "performance-guard-route",
            &["advisor"],
            None,
            &["CronJobFailed"],
        )]),
        &mut route_state,
        at(13),
        false,
        |_root, _cmd| unreachable!(),
        |_| Snapshot::default(),
        &events,
    )
    .unwrap();
    let route = schedule_ledger::load(&store_root(tmp.path()), "performance-guard-route").unwrap();
    assert!(route.due_since.is_some());
    assert_eq!(
        route.due_failure.as_ref().map(|f| f.trip_id.as_str()),
        Some(trip.trip_id.as_str())
    );

    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida/config.toml"),
        r#"
[[schedule.jobs]]
name = "performance-guard-route"
seats = ["advisor"]
on = ["CronJobFailed"]
prompt = "decide whether this is a regression"
enabled = true
"#,
    )
    .unwrap();
    let delivered = due_seat_jobs(tmp.path(), Some("advisor"));
    let artifact = render_due_jobs_block(&delivered, "advisor");
    assert!(artifact.contains(&trip.trip_id), "{artifact}");
    assert!(artifact.contains("19.700% over 1000 ms"), "{artifact}");
    assert!(artifact.contains("19 of 96 calls"), "{artifact}");
    assert!(artifact.contains("tolerance 10.000%"), "{artifact}");
    assert!(artifact.contains("worst 165672 ms"), "{artifact}");
    assert!(artifact.contains("lineage_scoped=true"), "{artifact}");

    let log = std::fs::read_to_string(log_path(tmp.path())).unwrap();
    assert!(log.contains("19.700%/96,budget=1000ms,tolerance=10.000%"));
    assert!(!log.contains(&performance_json(96)));
}

// trace:BUG-1573 | ai:codex
#[test]
fn performance_pass_has_no_failure_context_and_zero_denominator_is_explicit() {
    let tmp = tempfile::tempdir().unwrap();
    let perf = task(
        "performance-guard",
        "1h",
        "doctor check performance --fail-on-findings",
    );
    let mut state = ScheduleState::default();
    run_with_executor(
        tmp.path(),
        config(vec![perf.clone()]),
        &mut state,
        at(12),
        Some("performance-guard"),
        |_root, _cmd| {
            Ok(TaskOutcome {
                status: 0,
                stdout: "not parsed on success".into(),
                stderr: String::new(),
            })
        },
    )
    .unwrap();
    assert!(
        schedule_ledger::load(&store_root(tmp.path()), "performance-guard")
            .unwrap()
            .failure_trips
            .is_empty()
    );

    run_with_executor(
        tmp.path(),
        config(vec![perf]),
        &mut state,
        at(13),
        Some("performance-guard"),
        |_root, _cmd| {
            Ok(TaskOutcome {
                status: 1,
                stdout: performance_json(0),
                stderr: String::new(),
            })
        },
    )
    .unwrap();
    let ledger = schedule_ledger::load(&store_root(tmp.path()), "performance-guard").unwrap();
    let audit = &ledger.failure_trips[0].performance[0];
    assert_eq!(
        (
            audit.denominator,
            audit.proportion_millipercent,
            audit.worst_ms
        ),
        (0, 0, None)
    );
}

// trace:TASK-2347 | ai:codex — unchanged failures remain one due seat job;
// successful health recovery is visible in the existing substrate ledger.
#[test]
fn task_2347_health_due_route_deduplicates_and_recovery_is_visible() {
    let tmp = tempfile::tempdir().unwrap();
    let guard = task(
        "mail-health",
        "15m",
        "doctor check codex-mail-wake --fail-on-findings",
    );
    let mut state = ScheduleState::default();
    run_with_executor(tmp.path(), config(vec![guard.clone()]), &mut state, at(13), Some("mail-health"),
            |_, command| {
                assert_eq!(command.args, ["doctor", "check", "codex-mail-wake", "--json", "--fail-on-findings"]);
                Ok(TaskOutcome { status: 1, stdout: String::new(), stderr: "accepted_unacknowledged_count=1 oldest_known_notification_age_seconds=86400 recovery_required=false".into() })
            }).unwrap();
    let events = events::read_all(tmp.path());
    let route = seat_task(
        "mail-health-route",
        &["advisor"],
        None,
        &["CronJobFailed:mail-health"],
    );
    let mut route_state = ScheduleState::default();
    route_state.tasks.insert(
        route.name.clone(),
        TaskState {
            last_seen_event_ts: Some(at(12)),
            ..Default::default()
        },
    );
    for hour in [14, 15] {
        tick_core(
            tmp.path(),
            config(vec![route.clone()]),
            &mut route_state,
            at(hour),
            false,
            |_, _| unreachable!(),
            |_| Snapshot::default(),
            &events,
        )
        .unwrap();
    }
    let routed = schedule_ledger::load(&store_root(tmp.path()), "mail-health-route").unwrap();
    assert!(routed.due_since.is_some());
    assert!(routed.due_failure.is_some());
    let fired = events::read_all(tmp.path()).iter().filter(|e| matches!(&e.kind, EventKind::CronJobFired { job, .. } if job == "mail-health-route")).count();
    assert_eq!(fired, 1);
    run_with_executor(
        tmp.path(),
        config(vec![guard]),
        &mut state,
        at(16),
        Some("mail-health"),
        |_, _| {
            Ok(TaskOutcome {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        },
    )
    .unwrap();
    let recovered = schedule_ledger::load(&store_root(tmp.path()), "mail-health").unwrap();
    assert_eq!(recovered.result.as_deref(), Some("ok"));
}

// STORY-1367: the three first substrate jobs the story registers
// (hub-drift, stranded-branches, disk-headroom) all ride the same
// GATING `doctor check <category> --fail-on-findings` shape as
// performance-guard, with no job-specific evidence parsing — a plain
// non-zero exit is enough for `failure_trip` to mint a trip_id and for
// the routing seat job to pick it up. Drives the tick against a fixture
// where the check trips (asserts each job reports, once, through the
// existing CronJobFailed → due-seat-job surface) and a clean fixture
// (asserts silence): acceptance criteria 2, 3 and 5.
// trace:STORY-1367 | ai:claude
#[test]
fn each_new_guard_job_trips_and_routes_on_failure_and_is_silent_when_clean() {
    for command in [
        "doctor check remote-drift --fail-on-findings",
        "doctor check stale-remote-branches --fail-on-findings",
        "doctor check disk-headroom --fail-on-findings",
        "doctor check runaway-seats --fail-on-findings",
        // trace:TASK-1222.ac14b158 | ai:codex
        "worktree gc --fail-on-findings",
        // trace:STORY-1699 | ai:claude
        "doctor check relay-stall --fail-on-findings",
        // trace:TASK-2347 | ai:codex
        "doctor check codex-mail-wake --fail-on-findings",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let job_name = "guard";
        let guard = task(job_name, "6h", command);

        // Clean fixture: the check finds nothing, exits 0. Silent — no
        // CronJobFailed event, no failure trip.
        let mut state = ScheduleState::default();
        run_with_executor(
            tmp.path(),
            config(vec![guard.clone()]),
            &mut state,
            at(12),
            Some(job_name),
            |_root, _cmd| {
                Ok(TaskOutcome {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            },
        )
        .unwrap();
        assert!(
            schedule_ledger::load(&store_root(tmp.path()), job_name)
                .unwrap()
                .failure_trips
                .is_empty(),
            "{command}: clean run must not trip"
        );
        assert!(
            events::read_all(tmp.path()).is_empty(),
            "{command}: clean run must emit nothing"
        );

        // Failing fixture: the check finds something, exits non-zero.
        // Reports exactly once, through CronJobFailed, and a routing seat
        // job on that event becomes due carrying the trip evidence.
        run_with_executor(
            tmp.path(),
            config(vec![guard]),
            &mut state,
            at(13),
            Some(job_name),
            |_root, _cmd| {
                Ok(TaskOutcome {
                    status: 1,
                    stdout: String::new(),
                    stderr: "finding(s) detected".into(),
                })
            },
        )
        .unwrap();
        let ledger = schedule_ledger::load(&store_root(tmp.path()), job_name).unwrap();
        let trip = ledger
            .failure_trips
            .last()
            .unwrap_or_else(|| panic!("{command}: failing run must trip"));

        let events = events::read_all(tmp.path());
        let routed = events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::CronJobFailed { trip_id, .. } => trip_id.as_deref(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{command}: failure must emit CronJobFailed"));
        assert_eq!(routed, trip.trip_id, "{command}");

        // A cold cursor (no prior tick) seeds itself to "now" and skips
        // event replay on its first tick (see the STORY-1226 comment in
        // `tick_core`), so seed a cursor before the failing run's
        // timestamp — same setup `performance_failure_is_auditable_and_routed_by_trip`
        // uses — or the routing job would never see the event it exists
        // to route.
        let mut route_state = ScheduleState::default();
        route_state.tasks.insert(
            "guard-route".into(),
            TaskState {
                last_seen_event_ts: Some(at(12)),
                ..Default::default()
            },
        );
        tick_core(
            tmp.path(),
            config(vec![seat_task(
                "guard-route",
                &["advisor"],
                None,
                &["CronJobFailed"],
            )]),
            &mut route_state,
            at(14),
            false,
            |_root, _cmd| unreachable!(),
            |_| Snapshot::default(),
            &events,
        )
        .unwrap();
        let route = schedule_ledger::load(&store_root(tmp.path()), "guard-route").unwrap();
        assert!(route.due_since.is_some(), "{command}: routing job not due");
        assert_eq!(
            route.due_failure.as_ref().map(|f| f.trip_id.as_str()),
            Some(trip.trip_id.as_str()),
            "{command}"
        );
    }
}

// trace:BUG-1573 | ai:codex
#[test]
fn malformed_performance_output_fails_visibly_without_persisting_payload() {
    let task = task(
        "performance-guard",
        "1h",
        "doctor check performance --fail-on-findings",
    );
    let outcome = TaskOutcome {
        status: 1,
        stdout: "SECRET noisy payload".into(),
        stderr: String::new(),
    };
    let trip = failure_trip(&task, at(12), &outcome).unwrap();
    assert!(trip
        .audit_error
        .as_deref()
        .unwrap()
        .contains("malformed typed doctor output"));
    assert!(!serde_yaml::to_string(&trip).unwrap().contains("SECRET"));
}

// trace:BUG-1573 | ai:codex
#[test]
fn failure_history_has_a_deterministic_oldest_first_bound() {
    let task = task("bad", "1h", "cache verify");
    let outcome = TaskOutcome {
        status: 2,
        stdout: String::new(),
        stderr: "boom".into(),
    };
    let mut ledger = JobLedger::new("bad");
    for hour in 0..=schedule_ledger::MAX_FAILURE_TRIPS as u32 {
        let now = at(hour);
        let trip = failure_trip(&task, now, &outcome).unwrap();
        apply_outcome_ledger(&mut ledger, now, &outcome, Some(&trip));
    }
    assert_eq!(
        ledger.failure_trips.len(),
        schedule_ledger::MAX_FAILURE_TRIPS
    );
    assert_eq!(ledger.failure_trips.first().unwrap().at, at(1));
    assert_eq!(ledger.failure_trips.last().unwrap().at, at(20));
}

// BUG-1961: the tick persists through the batch writer, whose three-way
// merge dropped failure_trips (and the route job's due_failure) whenever
// the ledger file already existed. Two failing ticks must leave two trips,
// and a re-fired route job must name the NEW trip. trace:BUG-1961 | ai:claude
#[test]
fn two_failing_ticks_append_two_trips_and_route_names_the_newest() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    let guard = || {
        config(vec![task(
            "performance-guard",
            "1h",
            "doctor check performance --fail-on-findings",
        )])
    };
    let failing = |_root: &Path, _cmd: &ScheduledCommand| {
        Ok(TaskOutcome {
            status: 1,
            stdout: performance_json(96),
            stderr: String::new(),
        })
    };
    let route_cfg = || {
        config(vec![seat_task(
            "performance-guard-route",
            &["advisor"],
            None,
            &["CronJobFailed"],
        )])
    };
    let mut state = ScheduleState::default();
    let mut route_state = ScheduleState::default();
    route_state.tasks.insert(
        "performance-guard-route".into(),
        TaskState {
            last_seen_event_ts: Some(at(11)),
            ..Default::default()
        },
    );

    let mut trip_ids = Vec::new();
    for (n, hour) in [12u32, 14].into_iter().enumerate() {
        tick_with_executor(tmp.path(), guard(), &mut state, at(hour), false, failing).unwrap();
        let ledger = schedule_ledger::load(&store, "performance-guard").unwrap();
        assert_eq!(ledger.result.as_deref(), Some("failed:1"));
        assert_eq!(ledger.last_run, Some(at(hour)));
        assert_eq!(ledger.failure_trips.len(), n + 1, "{ledger:?}");
        let trip = ledger.failure_trips.last().unwrap();
        assert_eq!(trip.at, at(hour));
        assert_eq!(trip.performance[0].denominator, 96);
        trip_ids.push(trip.trip_id.clone());

        let events = events::read_all(tmp.path());
        tick_core(
            tmp.path(),
            route_cfg(),
            &mut route_state,
            at(hour) + chrono::Duration::minutes(5),
            false,
            |_root, _cmd| unreachable!(),
            |_| Snapshot::default(),
            &events,
        )
        .unwrap();
        let route = schedule_ledger::load(&store, "performance-guard-route").unwrap();
        assert_eq!(
            route.due_failure.as_ref().map(|f| f.trip_id.as_str()),
            Some(trip.trip_id.as_str()),
            "route job must point at the trip it was raised for"
        );
    }
    assert_ne!(trip_ids[0], trip_ids[1]);
    let ledger = schedule_ledger::load(&store, "performance-guard").unwrap();
    let ids: Vec<_> = ledger
        .failure_trips
        .iter()
        .map(|t| t.trip_id.clone())
        .collect();
    assert_eq!(ids, trip_ids);
}

#[test]
fn emit_cron_uses_valid_crontab_prefixes() {
    assert_eq!(cron_interval(parse_duration("1h").unwrap()), "0 * * * *");
    assert_eq!(cron_interval(parse_duration("24h").unwrap()), "0 3 * * *");
    assert_eq!(cron_interval(parse_duration("7d").unwrap()), "0 3 * * 0");
}

// trace:STORY-1226 | ai:claude
#[test]
fn legacy_task_config_still_parses() {
    // The STORY-1047 shape, verbatim: `interval`, `command`, `enabled`,
    // `quiet-hours`, under `[[schedule.tasks]]`.
    let cfg = parse_project(
        r#"
[schedule]
min_gap = "90s"

[[schedule.tasks]]
name = "cache-verify"
command = "cache verify"
interval = "24h"
quiet-hours = "22:00-06:00"
enabled = false
"#,
    )
    .unwrap()
    .unwrap();
    assert_eq!(cfg.min_gap, "90s");
    assert_eq!(cfg.tasks.len(), 1);
    let t = &cfg.tasks[0];
    assert_eq!(t.kind, JobKind::Substrate);
    assert_eq!(t.seats, vec!["*".to_string()]);
    assert_eq!(t.interval, Some(Duration::hours(24)));
    assert!(t.quiet_hours.is_some());
    assert!(!t.enabled);
    assert_eq!(t.schedule_summary(), "every 1d");
}

// trace:STORY-1226 | ai:claude
#[test]
fn new_job_shape_parses_and_validates() {
    let cfg = parse_project(
        r#"
[schedule]

[[schedule.jobs]]
name = "mailbox-triage"
seats = ["advisor"]
every = "30m"
on = ["MailReceived"]
prompt = "triage the mailbox"
enabled = true

[[schedule.jobs]]
name = "mailbox-latency"
when = "mail.oldest_unread_age > 15m"
command = "notify check"
enabled = true
"#,
    )
    .unwrap()
    .unwrap();
    assert_eq!(cfg.tasks.len(), 2);
    let triage = &cfg.tasks[0];
    assert_eq!(triage.kind, JobKind::Seat);
    assert!(triage.applies_to_seat("advisor"));
    assert!(triage.applies_to_seat("dialog"), "legacy alias folds");
    assert!(!triage.applies_to_seat("product"));
    assert_eq!(triage.schedule_summary(), "every 30m + on MailReceived");
    let latency = &cfg.tasks[1];
    assert_eq!(latency.kind, JobKind::Substrate);
    assert!(latency.when.is_some());

    // Validation errors name the job and the fix.
    let err = parse_project(
        r#"
[schedule]
[[schedule.jobs]]
name = "x"
prompt = "p"
on = ["PrMergd"]
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown event 'PrMergd'"), "{err}");
    let err = parse_project(
        r#"
[schedule]
[[schedule.jobs]]
name = "x"
prompt = "p"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("needs a schedule"), "{err}");
    let err = parse_project(
        r#"
[schedule]
[[schedule.jobs]]
name = "x"
every = "1h"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("needs a `command`"), "{err}");
}

// trace:STORY-1226 | ai:claude
#[test]
fn merge_registries_project_wins() {
    let project = config(vec![
        task("session-reap", "30m", "session reap"),
        seat_task("mailbox-triage", &["advisor"], Some("30m"), &[]),
    ]);
    let mut global_reap = task("session-reap", "6h", "session reap");
    global_reap.source = JobSource::Global;
    let mut global_doctor = task("doctor", "6h", "doctor");
    global_doctor.source = JobSource::Global;
    let global = LoadedScheduleConfig {
        min_gap: "5m".to_string(),
        tasks: vec![global_reap, global_doctor],
    };
    let merged = merge_registries(Some(project), Some(global)).unwrap();
    assert_eq!(merged.min_gap, DEFAULT_MIN_GAP, "project min_gap wins");
    let names: Vec<&str> = merged.tasks.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["session-reap", "mailbox-triage", "doctor"]);
    let reap = merged
        .tasks
        .iter()
        .find(|t| t.name == "session-reap")
        .unwrap();
    assert_eq!(
        reap.interval,
        Some(Duration::minutes(30)),
        "project entry kept"
    );
    assert_eq!(reap.source, JobSource::Project);
    assert_eq!(
        merged
            .tasks
            .iter()
            .find(|t| t.name == "doctor")
            .unwrap()
            .source,
        JobSource::Global
    );
    // One-sided layers pass through; none → none.
    assert!(merge_registries(None, None).is_none());
    assert_eq!(
        merge_registries(None, Some(config(vec![task("a", "1h", "queue gc")])))
            .unwrap()
            .tasks
            .len(),
        1
    );
}

// trace:STORY-1226 | ai:claude
#[test]
fn seat_job_never_executes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let out = tick_with_executor(
        tmp.path(),
        config(vec![seat_task(
            "mailbox-triage",
            &["advisor"],
            Some("30m"),
            &[],
        )]),
        &mut state,
        at(12),
        false,
        ok_exec(Rc::clone(&seen)),
    )
    .unwrap();
    assert!(
        seen.borrow().is_empty(),
        "executor must never see a seat job"
    );
    assert_eq!(
        out,
        vec!["schedule tick: mailbox-triage due (every 30m) → seat advisor"]
    );
    let store = store_root(tmp.path());
    let ledger = schedule_ledger::load(&store, "mailbox-triage").unwrap();
    assert_eq!(ledger.due_since, Some(at(12)));
    assert_eq!(ledger.due_reason.as_deref(), Some("every 30m"));
    assert!(ledger.last_run.is_none(), "due ≠ ran");
    // The event stream carries the nudge.
    let events = events::read_all(tmp.path());
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::CronJobFired { job, seat } if job == "mailbox-triage" && seat == "advisor"
    )));
    // A second tick does not re-flag (still due, not re-nudged).
    let out = tick_with_executor(
        tmp.path(),
        config(vec![seat_task(
            "mailbox-triage",
            &["advisor"],
            Some("30m"),
            &[],
        )]),
        &mut state,
        at(13),
        false,
        ok_exec(Rc::clone(&seen)),
    )
    .unwrap();
    assert!(out.is_empty());
    // `done` clears it and ledgers the reporter.
    schedule_ledger::write_cas(&store, "mailbox-triage", |l| {
        l.last_run = Some(at(13));
        l.due_since = None;
        l.due_reason = None;
        l.result = Some("done".into());
    })
    .unwrap();
    let ledger = schedule_ledger::load(&store, "mailbox-triage").unwrap();
    assert!(ledger.due_since.is_none());
    let t = seat_task("mailbox-triage", &["advisor"], Some("30m"), &[]);
    assert!(
        due_reason(&t, Some(&ledger), None, at(13), |_| unreachable!())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        due_reason(&t, Some(&ledger), None, at(14), |_| unreachable!())
            .unwrap()
            .as_deref(),
        Some("every 30m")
    );
}

// trace:STORY-1226 | ai:claude
// Advisor review round 1 (#1946). trace:STORY-1226 | ai:claude
#[test]
fn on_job_first_sight_initialises_cursor_to_now_without_replaying_history() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mk = |ts: DateTime<Utc>, kind: EventKind| Event {
        ts,
        spec: None,
        run_uuid: String::new(),
        seat: None,
        kind,
    };
    // A week of historical merges before the job ever existed.
    let history = vec![
        mk(at(1), EventKind::PrMerged { pr: 1 }),
        mk(at(5), EventKind::PrMerged { pr: 2 }),
    ];
    let mut job = task("capture-sweep", "24h", "queue gc");
    job.interval = None;
    job.on = vec![EventTrigger::parse("t", "PrMerged").unwrap()];
    let run = |state: &mut ScheduleState, now, events: &[Event]| {
        tick_core(
            tmp.path(),
            config(vec![job.clone()]),
            state,
            now,
            false,
            ok_exec(Rc::clone(&seen)),
            |_| Snapshot::default(),
            events,
        )
        .unwrap()
    };
    // First sight: nothing fires, cursor = now.
    let out = run(&mut state, at(10), &history);
    assert!(out.is_empty(), "{out:?}");
    assert!(seen.borrow().is_empty());
    assert_eq!(
        state.tasks["capture-sweep"].last_seen_event_ts,
        Some(at(10))
    );
    // An event after the cursor fires once.
    let mut later = history.clone();
    later.push(mk(at(11), EventKind::PrMerged { pr: 3 }));
    let out = run(&mut state, at(12), &later);
    assert_eq!(out, vec!["schedule tick: capture-sweep ok"]);
    assert_eq!(
        state.tasks["capture-sweep"].last_seen_event_ts,
        Some(at(11))
    );
}

// Advisor review round 1 (#1946). trace:STORY-1226 | ai:claude
#[test]
fn load_global_config_surfaces_a_type_error_inside_the_schedule_table() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".aida");
    std::fs::create_dir_all(&dir).unwrap();
    // `name` must be a string: a typed error INSIDE [schedule] must not be
    // swallowed by the bare-shape fallback.
    std::fs::write(
        dir.join(GLOBAL_SCHEDULE_FILE),
        "[schedule]\n[[schedule.jobs]]\nname = 5\nevery = \"30m\"\ncommand = \"doctor\"\n",
    )
    .unwrap();
    let err = load_global_config(home.path(), Path::new("/nonexistent")).unwrap_err();
    assert!(err.to_string().contains("failed to parse"), "{err}");
    // The bare shape (no `schedule` table) still loads.
    std::fs::write(
        dir.join(GLOBAL_SCHEDULE_FILE),
        "[[jobs]]\nname = \"doctor\"\nevery = \"6h\"\ncommand = \"doctor\"\n",
    )
    .unwrap();
    let cfg = load_global_config(home.path(), Path::new("/nonexistent"))
        .unwrap()
        .unwrap();
    assert_eq!(cfg.tasks.len(), 1);
}

#[test]
fn on_job_fires_once_per_new_event() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mk = |ts: DateTime<Utc>, kind: EventKind| Event {
        ts,
        spec: None,
        run_uuid: String::new(),
        seat: None,
        kind,
    };
    let events_a = vec![
        mk(at(9), EventKind::PrMerged { pr: 1 }),
        mk(at(10), EventKind::RunStarted),
    ];
    let mut on_reap = task("queue-gc", "24h", "queue gc");
    on_reap.interval = None;
    on_reap.on = vec![EventTrigger::parse("t", "PrMerged").unwrap()];
    let run = |state: &mut ScheduleState, now, events: &[Event]| {
        tick_core(
            tmp.path(),
            config(vec![on_reap.clone()]),
            state,
            now,
            false,
            ok_exec(Rc::clone(&seen)),
            |_| Snapshot::default(),
            events,
        )
        .unwrap()
    };
    // First tick: the job is seen for the first time — history is NOT
    // replayed (advisor round 1 on #1946); the cursor initialises to now.
    let out = run(&mut state, at(11), &events_a);
    assert!(out.is_empty(), "{out:?}");
    assert!(seen.borrow().is_empty());
    assert_eq!(
        state.tasks["queue-gc"].last_seen_event_ts,
        Some(at(11)),
        "cursor initialises to now on first sight"
    );
    // Same events again: nothing new → no run.
    let out = run(&mut state, at(12), &events_a);
    assert!(out.is_empty());
    assert!(seen.borrow().is_empty());
    // A new PrMerged after the cursor → runs once; an unlisted kind
    // (RunStarted) never triggers.
    let mut events_b = events_a.clone();
    events_b.push(mk(at(12), EventKind::RunStarted));
    events_b.push(mk(at(13), EventKind::PrMerged { pr: 2 }));
    let out = run(&mut state, at(14), &events_b);
    assert_eq!(out, vec!["schedule tick: queue-gc ok"]);
    assert_eq!(seen.borrow().len(), 1);
    assert_eq!(state.tasks["queue-gc"].last_seen_event_ts, Some(at(13)));
}

// trace:STORY-1226 | ai:claude
#[test]
fn when_job_fires_once_until_cleared() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut latency = task("mailbox-latency", "1h", "notify check");
    latency.interval = None;
    latency.when = Some(schedule_predicate::parse("mail.oldest_unread_age > 15m").unwrap());
    latency.when_raw = Some("mail.oldest_unread_age > 15m".into());
    let run = |state: &mut ScheduleState, now, age_secs: i64| {
        tick_core(
            tmp.path(),
            config(vec![latency.clone()]),
            state,
            now,
            false,
            ok_exec(Rc::clone(&seen)),
            move |fields| {
                assert!(fields.contains(&Field::MailOldestUnreadAge));
                Snapshot {
                    mail_oldest_unread_age_secs: age_secs,
                    ..Default::default()
                }
            },
            &[],
        )
        .unwrap()
    };
    // false → nothing.
    assert!(run(&mut state, at(9), 60).is_empty());
    // turns true → fires once.
    assert_eq!(
        run(&mut state, at(10), 20 * 60),
        vec!["schedule tick: mailbox-latency ok"]
    );
    // still true → no re-fire.
    assert!(run(&mut state, at(11), 30 * 60).is_empty());
    assert_eq!(seen.borrow().len(), 1);
    // clears.
    assert!(run(&mut state, at(12), 0).is_empty());
    let ledger = schedule_ledger::load(&store_root(tmp.path()), "mailbox-latency").unwrap();
    assert_eq!(ledger.episode.as_ref().unwrap().cleared_at, Some(at(12)));
    // true again → a new episode fires.
    assert_eq!(
        run(&mut state, at(13), 40 * 60),
        vec!["schedule tick: mailbox-latency ok"]
    );
    assert_eq!(seen.borrow().len(), 2);
}

// trace:TASK-1281 | ai:codex
#[test]
fn substrate_when_firing_writes_one_ledger_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    std::fs::create_dir_all(&store).unwrap();
    let git = |args: &[&str]| {
        let output = ProcessCommand::new("git")
            .arg("-C")
            .arg(&store)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "aida-store"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Schedule Test"]);

    let mut job = task("mailbox-latency", "1h", "notify check");
    job.interval = None;
    job.when = Some(schedule_predicate::parse("mail.oldest_unread_age > 15m").unwrap());
    job.when_raw = Some("mail.oldest_unread_age > 15m".into());
    let mut state = ScheduleState::default();
    tick_core(
        tmp.path(),
        config(vec![job]),
        &mut state,
        at(12),
        false,
        |_root, _command| {
            Ok(TaskOutcome {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        },
        |_| Snapshot {
            mail_oldest_unread_age_secs: 20 * 60,
            ..Default::default()
        },
        &[],
    )
    .unwrap();

    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1");
    let ledger = schedule_ledger::load(&store, "mailbox-latency").unwrap();
    assert_eq!(ledger.result.as_deref(), Some("ok"));
    assert_eq!(ledger.episode.unwrap().fired_at, Some(at(12)));
}

// trace:TASK-1281 | ai:codex
#[test]
fn seat_when_stays_debounced_after_done_clears_due() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    let mut state = ScheduleState::default();
    let mut job = seat_task("mailbox-triage", &["advisor"], None, &[]);
    job.when = Some(schedule_predicate::parse("mail.oldest_unread_age > 15m").unwrap());
    job.when_raw = Some("mail.oldest_unread_age > 15m".into());
    let run = |state: &mut ScheduleState, now| {
        tick_core(
            tmp.path(),
            config(vec![job.clone()]),
            state,
            now,
            false,
            |_root, _command| panic!("seat jobs must never execute"),
            |_| Snapshot {
                mail_oldest_unread_age_secs: 20 * 60,
                ..Default::default()
            },
            &[],
        )
        .unwrap()
    };

    assert_eq!(
        run(&mut state, at(10)),
        vec!["schedule tick: mailbox-triage due (when) → seat advisor"]
    );
    let ledger = schedule_ledger::load(&store, "mailbox-triage").unwrap();
    assert!(ledger.episode.as_ref().is_some_and(|ep| ep.is_open()));

    // Simulate `aida schedule done`: it clears delivery state, but the
    // condition episode remains open until the predicate turns false.
    schedule_ledger::write_cas(&store, "mailbox-triage", |l| {
        l.last_run = Some(at(11));
        l.result = Some("done".into());
        l.due_since = None;
        l.due_reason = None;
    })
    .unwrap();

    assert!(run(&mut state, at(12)).is_empty());
    let ledger = schedule_ledger::load(&store, "mailbox-triage").unwrap();
    assert!(ledger.due_since.is_none());
    assert!(ledger.episode.as_ref().is_some_and(|ep| ep.is_open()));
}

// trace:STORY-1226 | ai:claude
#[test]
fn every_and_on_combined() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = ScheduleState::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let triage = seat_task(
        "mailbox-triage",
        &["advisor"],
        Some("30m"),
        &["MailReceived"],
    );
    let mail = Event {
        ts: at(12),
        spec: None,
        run_uuid: String::new(),
        seat: None,
        kind: EventKind::MailReceived {
            to: "advisor".into(),
        },
    };
    // Reported done at 11:50 → the interval is NOT due at 12:01, but the
    // 12:00 MailReceived is → due via the event fast path.
    let store = store_root(tmp.path());
    let done_at = Utc.with_ymd_and_hms(2026, 9, 11, 11, 50, 0).unwrap();
    schedule_ledger::write_cas(&store, "mailbox-triage", |l| {
        l.last_run = Some(done_at);
        l.result = Some("done".into());
    })
    .unwrap();
    let now = Utc.with_ymd_and_hms(2026, 9, 11, 12, 1, 0).unwrap();
    let out = tick_core(
        tmp.path(),
        config(vec![triage.clone()]),
        &mut state,
        now,
        false,
        ok_exec(Rc::clone(&seen)),
        |_| Snapshot::default(),
        std::slice::from_ref(&mail),
    )
    .unwrap();
    assert_eq!(
        out,
        vec!["schedule tick: mailbox-triage due (on MailReceived) → seat advisor"]
    );
    assert!(seen.borrow().is_empty());
    // Clear it; with no new event, the interval fallback takes over at 12:30.
    schedule_ledger::write_cas(&store, "mailbox-triage", |l| {
        l.last_run = Some(now);
        l.due_since = None;
        l.due_reason = None;
    })
    .unwrap();
    let later = Utc.with_ymd_and_hms(2026, 9, 11, 12, 35, 0).unwrap();
    let out = tick_core(
        tmp.path(),
        config(vec![triage]),
        &mut state,
        later,
        false,
        ok_exec(Rc::clone(&seen)),
        |_| Snapshot::default(),
        std::slice::from_ref(&mail),
    )
    .unwrap();
    assert_eq!(
        out,
        vec!["schedule tick: mailbox-triage due (every 30m) → seat advisor"]
    );
}

// trace:STORY-1226 | ai:claude
#[test]
fn due_jobs_block_renders_report_back_line() {
    let due = vec![DueJob {
        name: "mailbox-triage".into(),
        kind: JobKind::Seat,
        seats: vec!["advisor".into()],
        schedule: "every 30m".into(),
        reason: "every 30m".into(),
        prompt: Some("triage the mailbox".into()),
        command: None,
        last_run: Some(Utc::now() - Duration::minutes(47)),
        last_by: Some("advisor/claude".into()),
        due_since: None,
        paused: None,
        failure: None,
        report: None,
    }];
    let block = render_due_jobs_block(&due, "advisor");
    assert!(block.starts_with("DUE JOBS (seat: advisor):\n"));
    assert!(block.contains("- mailbox-triage (every 30m, last 47m ago) → triage the mailbox"));
    assert!(block.contains("aida schedule done <job>"));
    assert_eq!(render_due_jobs_block(&[], "advisor"), "");
}

// trace:STORY-1226 | ai:claude
#[test]
fn due_seat_jobs_reads_registry_and_ledger_file_only() {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", tmp.path());
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida/config.toml"),
        r#"
[schedule]

[[schedule.jobs]]
name = "mailbox-triage"
seats = ["advisor"]
every = "30m"
prompt = "triage the mailbox"
enabled = true

[[schedule.jobs]]
name = "capture-sweep"
seats = ["product"]
on = ["QueueDrained"]
prompt = "capture sweep"
enabled = true

[[schedule.jobs]]
name = "session-reap"
command = "session reap"
every = "30m"
enabled = true
"#,
    )
    .unwrap();
    // Never run → the interval job is due; the on-job is not (no tick flagged it).
    let due = due_seat_jobs(tmp.path(), Some("advisor"));
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].name, "mailbox-triage");
    assert_eq!(due[0].reason, "every 30m");
    assert!(due_seat_jobs(tmp.path(), Some("product")).is_empty());
    // Substrate jobs never surface through the seat read.
    assert!(due_seat_jobs(tmp.path(), None)
        .iter()
        .all(|j| j.kind == JobKind::Seat));
    // A tick-flagged on-job surfaces for its seat with the event reason.
    schedule_ledger::write_cas(&store_root(tmp.path()), "capture-sweep", |l| {
        l.due_since = Some(Utc::now());
        l.due_reason = Some("on QueueDrained".into());
    })
    .unwrap();
    let due = due_seat_jobs(tmp.path(), Some("product"));
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].reason, "on QueueDrained");
    // No seat filter → both.
    assert_eq!(due_seat_jobs(tmp.path(), None).len(), 2);
}

// trace:STORY-1226 | ai:claude
#[test]
fn global_layer_reads_schedule_toml_in_both_shapes() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".aida")).unwrap();
    std::fs::write(
        home.path().join(".aida/schedule.toml"),
        r#"
[[jobs]]
name = "doctor"
command = "doctor"
every = "6h"
enabled = true
"#,
    )
    .unwrap();
    let cfg = load_global_config(home.path(), Path::new("/nonexistent"))
        .unwrap()
        .unwrap();
    assert_eq!(cfg.tasks.len(), 1);
    assert_eq!(cfg.tasks[0].source, JobSource::Global);
    std::fs::write(
        home.path().join(".aida/schedule.toml"),
        r#"
[schedule]
min_gap = "2m"
[[schedule.jobs]]
name = "doctor"
command = "doctor"
every = "6h"
enabled = true
"#,
    )
    .unwrap();
    let cfg = load_global_config(home.path(), Path::new("/nonexistent"))
        .unwrap()
        .unwrap();
    assert_eq!(cfg.min_gap, "2m");
    assert_eq!(cfg.tasks.len(), 1);
    assert!(load_global_config(
        tempfile::tempdir().unwrap().path(),
        Path::new("/nonexistent")
    )
    .unwrap()
    .is_none());
}

/// STORY-1423 criterion 3 (THE TRIGGER): a dogfood regression test over
/// this repo's OWN `.aida/config.toml`, not a fixture. `aida schedule
/// list` reporting both jobs enabled was a point-in-time observation
/// (2026-09-21, PR #2062); nothing stopped a later config edit from
/// silently disabling or deleting either entry and letting the gate go
/// dark again — exactly the "commented example is a trigger for nobody"
/// defect this spec exists to close, recurring one layer out. Reads the
/// real file via `CARGO_MANIFEST_DIR` so this fails the moment the
/// dogfood surface regresses.
// trace:STORY-1423 | ai:claude
#[test]
fn this_repo_keeps_the_performance_guard_pair_registered_and_enabled() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("aida-cli-lib has a workspace parent");
    let cfg = load_config(repo_root)
        .unwrap()
        .expect("this repo's .aida/config.toml must declare a [schedule] section");

    let guard = cfg
        .tasks
        .iter()
        .find(|t| t.name == "performance-guard")
        .expect("the performance-guard substrate job must stay registered in this repo");
    assert_eq!(guard.kind, JobKind::Substrate);
    assert!(
        guard.enabled,
        "performance-guard must stay enabled — a disabled entry is a trigger for nobody"
    );

    let route = cfg
        .tasks
        .iter()
        .find(|t| t.name == "performance-guard-route")
        .expect("the performance-guard-route seat job must stay registered in this repo");
    assert_eq!(route.kind, JobKind::Seat);
    assert!(
        route.enabled,
        "performance-guard-route must stay enabled so a trip still reaches a seat"
    );
}

// ---- a guard's failure routes only to its own route job ----
// trace:BUG-1655 | ai:claude

const DISK: &str = "doctor check disk-headroom --fail-on-findings";
const DRIFT: &str = "doctor check remote-drift --fail-on-findings";

/// Run both guards once at `at(12)`; only the disk guard fails with
/// `status`. Returns the events the tick emitted.
fn bug_1655_trip_disk_guard(root: &Path, status: i32, stderr: &str) -> Vec<Event> {
    let mut state = ScheduleState::default();
    let stderr = stderr.to_string();
    tick_with_executor(
        root,
        config(vec![
            task("disk-headroom-guard", "30m", DISK),
            task("hub-drift-guard", "6h", DRIFT),
        ]),
        &mut state,
        at(12),
        false,
        move |_root, cmd| {
            Ok(TaskOutcome {
                status: if cmd.display == DISK { status } else { 0 },
                stdout: String::new(),
                stderr: if cmd.display == DISK {
                    stderr.clone()
                } else {
                    String::new()
                },
            })
        },
    )
    .unwrap();
    events::read_all(root)
}

/// Route every event through `routes` with cursors set before the trip.
fn bug_1655_route(root: &Path, routes: Vec<Task>, events: &[Event]) {
    let mut state = ScheduleState::default();
    for r in &routes {
        state.tasks.insert(
            r.name.clone(),
            TaskState {
                last_seen_event_ts: Some(at(11)),
                ..Default::default()
            },
        );
    }
    tick_core(
        root,
        config(routes),
        &mut state,
        at(13),
        false,
        |_root, _cmd| unreachable!("route jobs are never executed"),
        |_| Snapshot::default(),
        events,
    )
    .unwrap();
}

/// STORY-1916 AC3: when reclaim cannot restore the floor, the routed
/// item's evidence says so, with the top consumers. The guard's
/// `--fail-on-findings` reason is its last stderr line, and the route
/// carries exactly that line.
// trace:STORY-1916.ac641c6e | ai:claude
#[test]
fn story_1916_routed_disk_item_carries_the_stuck_sentence() {
    let tmp = tempfile::tempdir().unwrap();
    let finding = crate::doctor_root::DoctorFinding {
        category: "disk-headroom".into(),
        id: "disk-headroom-cache".into(),
        summary: format!(
            "free disk space is 12.0 GiB, below the 60 GiB floor. {}",
            crate::disk_emergency::stuck_summary(
                3 << 30,
                48 << 30,
                &[("/t/worktrees/take-2845".into(), 39 << 30)]
            )
        ),
        action: String::new(),
        safe_heal: false,
    };
    let findings = [finding];
    let stuck = crate::maintenance_schedule::disk_stuck_detail(&findings);
    let reason =
        crate::maintenance_schedule::disk_headroom_fail_reason(&findings, stuck.as_deref(), "")
            .unwrap();
    let events = bug_1655_trip_disk_guard(tmp.path(), 1, &format!("warning: noise\n{reason}\n"));
    bug_1655_route(
        tmp.path(),
        vec![seat_task(
            "disk-headroom-guard-route",
            &["advisor"],
            None,
            &["CronJobFailed:disk-headroom-guard"],
        )],
        &events,
    );
    let routed = schedule_ledger::load(&store_root(tmp.path()), "disk-headroom-guard-route")
        .and_then(|l| l.due_failure)
        .and_then(|f| f.error)
        .expect("routed evidence");
    assert!(routed.starts_with("exit 1: STUCK:"), "{routed}");
    assert!(
        routed.contains("can free only 3.0 GiB of the 48.0 GiB"),
        "{routed}"
    );
    assert!(
        routed.contains("39.0 GiB /t/worktrees/take-2845"),
        "{routed}"
    );
}

#[test]
fn bug_1655_only_the_failing_guards_route_comes_due_with_its_own_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let events = bug_1655_trip_disk_guard(tmp.path(), 1, "free 12 GiB below floor 60 GiB");
    let failures: Vec<&str> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::CronJobFailed { job, .. } => Some(job.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(failures, vec!["disk-headroom-guard"]);

    bug_1655_route(
        tmp.path(),
        vec![
            seat_task(
                "disk-headroom-guard-route",
                &["advisor"],
                None,
                &["CronJobFailed:disk-headroom-guard"],
            ),
            seat_task(
                "hub-drift-guard-route",
                &["advisor"],
                None,
                &["CronJobFailed:hub-drift-guard"],
            ),
        ],
        &events,
    );

    let store = store_root(tmp.path());
    let disk = schedule_ledger::load(&store, "disk-headroom-guard-route").unwrap();
    assert!(disk.due_since.is_some(), "the tripped guard's route is due");
    assert_eq!(
        disk.due_reason.as_deref(),
        Some("on CronJobFailed:disk-headroom-guard")
    );
    let failure = disk.due_failure.expect("routed evidence");
    assert!(
        failure.trip_id.starts_with("disk-headroom-guard@"),
        "{}",
        failure.trip_id
    );
    assert_eq!(failure.job.as_deref(), Some("disk-headroom-guard"));
    assert_eq!(
        failure.error.as_deref(),
        Some("exit 1: free 12 GiB below floor 60 GiB")
    );

    let drift = schedule_ledger::load(&store, "hub-drift-guard-route");
    assert!(
        drift
            .as_ref()
            .is_none_or(|l| l.due_since.is_none() && l.due_failure.is_none()),
        "a clean guard's route must not wake on another guard's trip: {drift:?}"
    );
}

// trace:TASK-3218 | ai:codex
#[test]
// trace:TASK-3859 | ai:codex
fn task_3859_red_main_watch_routes_only_its_failed_passes_to_advisor() {
    let shipped = load_config(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())
        .unwrap()
        .unwrap();
    let job = |name: &str| {
        shipped
            .tasks
            .iter()
            .find(|t| t.name == name)
            .unwrap()
            .clone()
    };
    let watch = job("red-main-watch");
    assert_eq!(
        watch.command.as_ref().unwrap().args,
        ["land", "watch", "--format", "human"]
    );
    let route = job("red-main-watch-route");
    assert_eq!(route.seats, ["advisor"]);
    for (status, diagnostic) in [
        (0, ""),
        (1, "history: git fetch failed"),
        (TIMEOUT_EXIT_STATUS, "timed out: land watch was killed"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        tick_with_executor(
            tmp.path(),
            config(vec![watch.clone(), job("hub-drift-guard")]),
            &mut ScheduleState::default(),
            at(12),
            false,
            |_, cmd| {
                let (status, line) = if cmd.display == "land watch" {
                    (status, diagnostic)
                } else {
                    (1, "unrelated drift")
                };
                Ok(TaskOutcome {
                    status,
                    stdout: String::new(),
                    stderr: format!(
                        "progress\nError: red-main watch: read history\nCaused by:\n{line}\n"
                    ),
                })
            },
        )
        .unwrap();
        let events = events::read_all(tmp.path());
        bug_1655_route(tmp.path(), vec![route.clone()], &events);
        let ledger = schedule_ledger::load(&store_root(tmp.path()), &route.name);
        if status == 0 {
            assert!(ledger.is_none_or(|l| l.due_since.is_none() && l.due_failure.is_none()));
        } else {
            let ledger = ledger.unwrap();
            assert!(ledger.due_since.is_some());
            let failure = ledger.due_failure.unwrap();
            assert_eq!(failure.job.as_deref(), Some("red-main-watch"));
            assert!(failure.trip_id.starts_with("red-main-watch@"));
            assert_eq!(
                failure.error.unwrap(),
                format!("exit {status}: Error: red-main watch: read history | {diagnostic}")
            );
        }
    }
}

#[test]
fn bug_1655_unbound_trigger_keeps_matching_any_job_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let events = bug_1655_trip_disk_guard(tmp.path(), 1, "below floor");
    bug_1655_route(
        tmp.path(),
        vec![seat_task(
            "legacy-route",
            &["advisor"],
            None,
            &["CronJobFailed"],
        )],
        &events,
    );
    let legacy = schedule_ledger::load(&store_root(tmp.path()), "legacy-route").unwrap();
    assert!(
        legacy.due_since.is_some(),
        "an unbound trigger is unchanged"
    );
    assert_eq!(
        legacy.due_failure.and_then(|f| f.job).as_deref(),
        Some("disk-headroom-guard")
    );
}

#[test]
fn bug_1655_timeout_is_labelled_as_not_a_finding() {
    let tmp = tempfile::tempdir().unwrap();
    let events = bug_1655_trip_disk_guard(
        tmp.path(),
        TIMEOUT_EXIT_STATUS,
        "timed out: doctor check disk-headroom did not complete within 120s (killed)",
    );
    bug_1655_route(
        tmp.path(),
        vec![seat_task(
            "disk-headroom-guard-route",
            &["advisor"],
            None,
            &["CronJobFailed:disk-headroom-guard"],
        )],
        &events,
    );
    let ledger =
        schedule_ledger::load(&store_root(tmp.path()), "disk-headroom-guard-route").unwrap();
    let due = DueJob {
        name: "disk-headroom-guard-route".into(),
        kind: JobKind::Seat,
        seats: vec!["advisor".into()],
        schedule: "on CronJobFailed:disk-headroom-guard".into(),
        reason: ledger.due_reason.clone().unwrap(),
        prompt: Some("reclaim space".into()),
        command: None,
        last_run: None,
        last_by: None,
        due_since: ledger.due_since,
        paused: None,
        failure: ledger.due_failure.clone(),
        report: None,
    };
    let line = due.line(at(14));
    assert!(
        line.contains("disk-headroom-guard timed out before reporting — this is not a finding"),
        "{line}"
    );

    // A real finding reads as a failure, not a timeout.
    let mut finding = due.clone();
    finding.failure.as_mut().unwrap().error = Some("exit 1: below floor".into());
    let line = finding.line(at(14));
    assert!(
        line.contains("disk-headroom-guard failed: exit 1: below floor"),
        "{line}"
    );
    assert!(!line.contains("timed out"), "{line}");
}

#[test]
fn bug_1655_trigger_binding_is_validated_at_load() {
    assert!(EventTrigger::parse("r", "CronJobFailed:").is_err());
    assert!(EventTrigger::parse("r", "PrMerged:some-job").is_err());
    assert!(EventTrigger::parse("r", "NoSuchEvent:x").is_err());
    let t = EventTrigger::parse("r", "CronJobFailed:guard").unwrap();
    assert_eq!(t.to_string(), "CronJobFailed:guard");

    let known = parse_project(
        r#"
[[schedule.jobs]]
name = "guard"
command = "doctor"
every = "6h"
enabled = true

[[schedule.jobs]]
name = "guard-route"
seats = ["advisor"]
on = ["CronJobFailed:guard"]
prompt = "look"
enabled = true
"#,
    )
    .unwrap()
    .unwrap();
    let mut known = known;
    disable_unknown_bindings(&mut known);
    assert!(known.tasks.iter().all(|t| t.enabled && t.problem.is_none()));
    assert_eq!(known.tasks[1].schedule_summary(), "on CronJobFailed:guard");
}

/// A binding to a job that is not in the registry disables ONLY that
/// route (with a reason tick and status surface); every other job still
/// loads and runs.
#[test]
fn bug_1655_unknown_bound_job_disables_only_that_route() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida/config.toml"),
        r#"
[[schedule.jobs]]
name = "watchdog"
command = "doctor"
every = "15m"
enabled = true

[[schedule.jobs]]
name = "watchdog-route"
seats = ["advisor"]
on = ["CronJobFailed:watchdog"]
prompt = "look"
enabled = true

[[schedule.jobs]]
name = "guard-route"
seats = ["advisor"]
on = ["CronJobFailed:gaurd"]
prompt = "look"
enabled = true
"#,
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let loaded = {
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        load_registry(tmp.path())
    };
    let mut cfg = loaded
        .expect("one bad route must not fail the registry")
        .unwrap();
    let by_name = |cfg: &LoadedScheduleConfig, n: &str| {
        cfg.tasks.iter().find(|t| t.name == n).cloned().unwrap()
    };
    let bad = by_name(&cfg, "guard-route");
    assert!(!bad.enabled);
    let problem = bad.problem.clone().unwrap();
    assert!(problem.contains("CronJobFailed:gaurd"), "{problem}");
    assert!(by_name(&cfg, "watchdog").enabled);
    assert!(by_name(&cfg, "watchdog-route").enabled);

    let row = status_row(
        Path::new("/"),
        &bad,
        &BTreeMap::new(),
        &ScheduleState::default(),
        at(12),
        &|_| unreachable!(),
    );
    assert_eq!(row.status, "invalid");
    assert_eq!(row.problem.as_deref(), Some(problem.as_str()));

    cfg.tasks.retain(|t| t.name != "watchdog-route");
    let mut state = ScheduleState::default();
    let ran = std::cell::Cell::new(0);
    let lines = tick_with_executor(tmp.path(), cfg, &mut state, at(12), false, |_r, _c| {
        ran.set(ran.get() + 1);
        Ok(TaskOutcome {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    })
    .unwrap();
    assert_eq!(ran.get(), 1, "the watchdog still runs: {lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("schedule tick: guard-route skipped:")),
        "{lines:?}"
    );
}

/// Every scaffolded `<guard>-route` binds its `on` to `<guard>`, so no
/// route wakes on another guard's failure. (This repo's own config is
/// switched separately, once the installed binary understands bindings.)
#[test]
fn bug_1655_every_guard_route_binds_to_its_own_guard() {
    for (label, body) in [("scaffold", crate::init_cmd::init_schedule_config_section())] {
        let lines: Vec<&str> = body
            .lines()
            .map(|l| l.trim().trim_start_matches('#').trim())
            .collect();
        let mut routes = 0;
        for (i, line) in lines.iter().enumerate() {
            let Some(route) = line
                .strip_prefix("name = \"")
                .and_then(|r| r.strip_suffix("-route\""))
            else {
                continue;
            };
            routes += 1;
            let on = lines[i..]
                .iter()
                .find(|l| l.starts_with("on = "))
                .unwrap_or_else(|| panic!("{label}: {route}-route has no `on`"));
            assert_eq!(
                *on,
                format!("on = [\"CronJobFailed:{route}\"]"),
                "{label}: {route}-route must bind to its own guard"
            );
        }
        assert!(
            routes >= 4,
            "{label}: expected the guard routes, found {routes}"
        );
    }
}

#[test]
fn bug_1655_doctor_flags_an_enabled_route_with_an_unbound_trigger() {
    let mut disabled = seat_task("old-guard-route", &["advisor"], None, &["CronJobFailed"]);
    disabled.enabled = false;
    let tasks = vec![
        task("disk-headroom-guard", "1h", "doctor"),
        seat_task(
            "disk-headroom-guard-route",
            &["advisor"],
            None,
            &["CronJobFailed"],
        ),
        seat_task(
            "watchdog-route",
            &["advisor"],
            None,
            &["CronJobFailed:watchdog"],
        ),
        seat_task("any-failure-notice", &["advisor"], None, &["CronJobFailed"]),
        disabled,
    ];
    let findings = build_unbound_route_findings(&tasks);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(
        findings[0].id,
        "schedule-route-unbound:disk-headroom-guard-route"
    );
    assert!(
        findings[0]
            .action
            .contains("on = [\"CronJobFailed:disk-headroom-guard\"]"),
        "{}",
        findings[0].action
    );
}

// trace:TASK-1535 | ai:codex
#[test]
fn task_1535_doctor_finds_invalid_route_and_only_suggests_known_guard() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida/config.toml"),
        r#"
[[schedule.jobs]]
name = "known-guard"
command = "doctor"
every = "1h"
enabled = false

[[schedule.jobs]]
name = "known-guard-route"
seats = ["advisor"]
on = ["CronJobFailed"]
prompt = "look"
enabled = true

[[schedule.jobs]]
name = "orphan-route"
seats = ["advisor"]
on = ["CronJobFailed"]
prompt = "look"
enabled = true

[[schedule.jobs]]
name = "renamed-route"
seats = ["advisor"]
on = ["CronJobFailed:missing-guard"]
prompt = "look"
enabled = true

[[schedule.jobs]]
name = "failure-notice"
seats = ["advisor"]
on = ["CronJobFailed:missing-guard"]
prompt = "look"
enabled = true

[[schedule.jobs]]
name = "user-disabled-route"
seats = ["advisor"]
on = ["CronJobFailed:missing-guard"]
prompt = "look"
enabled = false

[[schedule.jobs]]
name = "user-disabled-notice"
seats = ["advisor"]
on = ["CronJobFailed:missing-guard"]
prompt = "look"
enabled = false
"#,
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (findings, cfg) = {
        let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let findings = scheduler_driver_doctor_findings(tmp.path()).unwrap();
        let cfg = load_registry(tmp.path()).unwrap().unwrap();
        (findings, cfg)
    };
    let find = |id: &str| findings.iter().find(|f| f.id == id).unwrap();
    assert!(find("schedule-route-invalid:renamed-route")
        .summary
        .contains("missing-guard"));
    let failure_notice = cfg
        .tasks
        .iter()
        .find(|t| t.name == "failure-notice")
        .unwrap();
    assert!(!failure_notice.enabled);
    assert!(failure_notice
        .problem
        .as_deref()
        .unwrap()
        .contains("missing-guard"));
    assert!(find("schedule-route-invalid:failure-notice")
        .summary
        .contains("missing-guard"));
    assert!(find("schedule-route-unbound:known-guard-route")
        .action
        .contains("CronJobFailed:known-guard"));
    let orphan = &find("schedule-route-unbound:orphan-route").action;
    assert!(orphan.contains("bind it to the job it guards"), "{orphan}");
    assert!(!orphan.contains("CronJobFailed:orphan"), "{orphan}");
    assert!(!findings.iter().any(|f| f.id.contains("user-disabled")));
    let user_disabled_notice = cfg
        .tasks
        .iter()
        .find(|t| t.name == "user-disabled-notice")
        .unwrap();
    assert!(!user_disabled_notice.enabled);
    assert!(user_disabled_notice.problem.is_none());

    let mut state = ScheduleState::default();
    let lines = tick_with_executor(tmp.path(), cfg, &mut state, at(12), false, |_r, _c| {
        panic!("no substrate job should run")
    })
    .unwrap();
    assert!(lines.iter().any(|l| l.contains("renamed-route skipped")));
    assert!(lines.iter().any(|l| l.contains("failure-notice skipped")));
    assert!(!lines
        .iter()
        .any(|l| l.contains("user-disabled-route skipped")));
    assert!(!lines
        .iter()
        .any(|l| l.contains("user-disabled-notice skipped")));
}

#[test]
fn task_1535_spawn_failure_is_not_labelled_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let cmd = ProcessCommand::new(tmp.path().join("no-such-command"));
    let outcome = run_with_kill_timeout(
        cmd,
        "missing",
        tmp.path(),
        std::time::Duration::from_millis(50),
    );
    assert_eq!(outcome.status, 124);
    assert!(outcome.stderr.starts_with("could not be spawned:"));
    assert!(!outcome.stderr.contains("timed out"));
}

// -----------------------------------------------------------------
// BUG-2142: an unsupported job command fails only that job.
// -----------------------------------------------------------------

const BUG_2142_REGISTRY: &str = r#"
[[schedule.jobs]]
name = "watchdog"
command = "doctor"
every = "15m"
enabled = true

[[schedule.jobs]]
name = "history-index-tick"
command = "cache refresh --history --from-the-future"
every = "15m"
enabled = true

[[schedule.jobs]]
name = "history-index-tick-route"
seats = ["advisor"]
on = ["CronJobFailed:history-index-tick"]
prompt = "look"
enabled = true
"#;

// trace:BUG-2142 | ai:claude
#[test]
fn bug_2142_unknown_command_loads_as_an_invalid_job_not_a_registry_error() {
    let cfg = parse_project(BUG_2142_REGISTRY)
        .expect("one unknown command must not fail the registry")
        .unwrap();
    let bad = cfg
        .tasks
        .iter()
        .find(|t| t.name == "history-index-tick")
        .unwrap();
    assert!(bad.command.is_none());
    let invalid = bad.invalid_command.as_ref().unwrap();
    assert!(invalid.error.contains("unknown scheduled task command"));
    assert!(bad.enabled, "it stays enabled so each due tick records it");
    assert!(cfg
        .tasks
        .iter()
        .find(|t| t.name == "watchdog")
        .unwrap()
        .command
        .is_some());
    assert_eq!(
        unsupported_substrate_jobs(&cfg),
        vec!["history-index-tick (`aida cache refresh --history --from-the-future`)"]
    );

    let row = status_row(
        Path::new("/"),
        bad,
        &BTreeMap::new(),
        &ScheduleState::default(),
        at(12),
        &|_| unreachable!(),
    );
    assert_eq!(row.status, "invalid");
    assert!(row.problem.unwrap().contains("does not support"));
    assert!(row.command.contains("(unsupported)"));

    let findings = build_unsupported_command_findings(&cfg.tasks);
    assert_eq!(findings.len(), 1);
    assert_eq!(
        findings[0].id,
        "schedule-command-unsupported:history-index-tick"
    );
}

// trace:BUG-2142 | ai:claude
#[test]
fn bug_2142_tick_fails_only_the_unsupported_job_and_routes_it() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = parse_project(BUG_2142_REGISTRY).unwrap().unwrap();
    let routes: Vec<Task> = cfg
        .tasks
        .iter()
        .filter(|t| t.kind == JobKind::Seat)
        .cloned()
        .collect();
    let mut jobs = cfg.clone();
    jobs.tasks.retain(|t| t.kind == JobKind::Substrate);
    let mut state = ScheduleState::default();
    let ran = RefCell::new(Vec::new());
    let lines = tick_with_executor(tmp.path(), jobs, &mut state, at(12), false, |_r, cmd| {
        ran.borrow_mut().push(cmd.display);
        Ok(TaskOutcome {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    })
    .expect("an unsupported job must not abort the tick");
    assert_eq!(*ran.borrow(), vec!["doctor"], "every other due job ran");
    assert!(
        lines.contains(&"schedule tick: watchdog ok".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"schedule tick: history-index-tick failed".to_string()),
        "{lines:?}"
    );

    let ledger = schedule_ledger::load(&store_root(tmp.path()), "history-index-tick").unwrap();
    assert_eq!(
        ledger.result.as_deref(),
        Some(format!("failed:{UNSUPPORTED_COMMAND_STATUS}").as_str())
    );
    assert_eq!(ledger.failure_trips.len(), 1);
    assert_eq!(
        state.tasks["history-index-tick"].last_status,
        Some(UNSUPPORTED_COMMAND_STATUS)
    );

    let events = events::read_all(tmp.path());
    let failed: Vec<(&str, &str)> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::CronJobFailed { job, error, .. } => Some((job.as_str(), error.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "history-index-tick");
    assert!(failed[0].1.contains("does not support"), "{}", failed[0].1);

    // Its CronJobFailed route comes due like any other failure.
    bug_1655_route(tmp.path(), routes, &events);
    let route = schedule_ledger::load(&store_root(tmp.path()), "history-index-tick-route").unwrap();
    assert!(route.due_since.is_some());
    assert_eq!(
        route.due_failure.and_then(|f| f.job).as_deref(),
        Some("history-index-tick")
    );
}

// trace:BUG-2142 | ai:claude
#[test]
fn bug_2142_hook_tick_leaves_an_unsupported_job_to_the_full_tick() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = parse_project(BUG_2142_REGISTRY).unwrap().unwrap();
    cfg.tasks.retain(|t| t.name == "history-index-tick");
    let mut state = ScheduleState::default();
    let lines = tick_with_executor(tmp.path(), cfg, &mut state, at(12), true, |_r, _c| {
        unreachable!("nothing runnable in a hook tick")
    })
    .unwrap();
    assert!(lines.is_empty(), "{lines:?}");
    assert!(schedule_ledger::load(&store_root(tmp.path()), "history-index-tick").is_none());
}

// trace:BUG-2142 | ai:claude
#[test]
fn bug_2142_full_tick_runs_the_rest_and_reports_the_unsupported_job() {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", tmp.path());
    let root = tmp.path().join("project");
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        r#"
[[schedule.jobs]]
name = "history-index-tick"
command = "cache refresh --history --from-the-future"
every = "15m"
enabled = true

[[schedule.jobs]]
name = "nightly-review"
seats = ["advisor"]
every = "1h"
prompt = "review"
enabled = true
"#,
    )
    .unwrap();
    let run = run_tick(&root, false, None).expect("the tick itself must not abort");
    assert!(
        run.lines
            .contains(&"schedule tick: history-index-tick failed".to_string()),
        "{:?}",
        run.lines
    );
    assert!(
        run.lines
            .iter()
            .any(|l| l.starts_with("schedule tick: nightly-review due")),
        "the other due job still ran: {:?}",
        run.lines
    );
    assert_eq!(run.unsupported.len(), 1);
    assert!(run.unsupported[0].starts_with("history-index-tick"));

    let hook = run_tick(&root, true, None).unwrap();
    assert!(
        hook.unsupported.is_empty(),
        "a hook tick never reports them"
    );
}

// STORY-1688 criterion 3: no model-side polling. The lane-liveness check
// is a substrate command kept off the per-turn hook path, every seat job
// it routes to fires only on its own CronJobFired event (no interval, no
// schedule), and this repo registers the check alone: disabled, with no
// polling seat job or failure route of its own.
// trace:STORY-1688.acfeeb8f | ai:claude
#[test]
fn story_1688_lane_liveness_has_no_model_side_polling() {
    let command = parse_scheduled_command("doctor check lane-liveness").unwrap();
    assert!(
        !command.hook_allowed,
        "the forge-calling check never runs per turn"
    );
    assert_eq!(command.args, ["doctor", "check", "lane-liveness", "--json"]);

    for route in crate::lane_liveness::ROUTES {
        let name = crate::lane_liveness::route_job_name(route.seat);
        let task = builtin_routed_seat_task(Path::new("."), &name).unwrap();
        assert_eq!(task.kind, JobKind::Seat);
        assert_eq!(task.seats, [route.seat]);
        assert!(
            task.interval.is_none() && task.when.is_none(),
            "{name} polls"
        );
        assert_eq!(task.on.len(), 1);
        assert_eq!(task.on[0].kind, "CronJobFired");
        assert_eq!(task.on[0].job.as_deref(), Some(name.as_str()));
    }
    assert!(builtin_routed_seat_task(Path::new("."), "lane-liveness-merge").is_none());
    assert!(builtin_routed_seat_task(Path::new("."), "lane-liveness-operator").is_none());

    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let config = load_config(repo).unwrap().unwrap();
    let registered: Vec<&Task> = config
        .tasks
        .iter()
        .filter(|t| t.name.starts_with("lane-liveness"))
        .collect();
    assert_eq!(
        registered
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["lane-liveness"],
        "route prompts live in lane_liveness::ROUTES, not config"
    );
    let job = registered[0];
    assert_eq!(job.kind, JobKind::Substrate);
    assert_eq!(job.interval, Some(parse_duration("10m").unwrap()));
    assert!(
        !job.enabled,
        "ships disabled until enabled after a read-only run"
    );
    assert!(config.tasks.iter().all(|t| t
        .on
        .iter()
        .all(|e| e.job.as_deref() != Some("lane-liveness"))));
}

// A typo'd mail-backlog route name is not a job: `done` refuses it and
// writes no ledger. Routes the guard raised (ledger present) and the
// operator escalation are jobs.
// trace:TASK-B6B1278890774EF993D2EBC327862470-134 | ai:claude
#[test]
fn mail_backlog_route_jobs_are_only_routes_the_guard_raised() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    let typo = "mail-backlog-guard-route-typo";
    let err = done(tmp.path(), typo, None).unwrap_err();
    assert!(err.to_string().contains("no scheduled job named"), "{err}");
    assert!(
        schedule_ledger::load(&store, typo).is_none(),
        "stray ledger"
    );

    assert!(builtin_routed_seat_task(&store, "mail-backlog-guard-route-operator").is_some());
    let advisor = "mail-backlog-guard-route-advisor";
    assert!(builtin_routed_seat_task(&store, advisor).is_none());
    schedule_ledger::write_cas(&store, advisor, |l| l.due_since = Some(Utc::now())).unwrap();
    let task = builtin_routed_seat_task(&store, advisor).unwrap();
    assert_eq!(task.seats, ["advisor"]);
    done(tmp.path(), advisor, None).unwrap();
    assert!(schedule_ledger::load(&store, advisor)
        .unwrap()
        .due_since
        .is_none());
}

// Operator escalations reach `aida awaiting` only in sessions a human
// reads — the operator terminal and interactive advisor — never in a
// headless lane or a doer seat; other seats' jobs stay scoped away.
// trace:TASK-B6B1278890774EF993D2EBC327862470-135 | ai:claude
// trace:TASK-B6B1278890774EF993D2EBC327862470-142 | ai:claude
#[test]
fn operator_escalations_reach_awaiting_only_where_a_human_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    let op = "mail-backlog-guard-route-operator";
    let adv = "mail-backlog-guard-route-advisor";
    for job in [op, adv] {
        schedule_ledger::write_cas(&store, job, |l| l.due_since = Some(Utc::now())).unwrap();
    }
    let names = |seat: Option<&str>, headless: bool| {
        let mut names: Vec<String> =
            awaiting_seat_jobs(tmp.path(), seat, headless, Reader::Full(None))
                .into_iter()
                .map(|j| j.name)
                .collect();
        names.sort();
        names
    };
    // The operator terminal (no seat, or seat `operator`) sees it.
    assert_eq!(names(None, false), [adv, op]);
    assert_eq!(names(Some("operator"), false), [op]);
    // An interactive advisor sees it alongside its own.
    assert_eq!(names(Some("advisor"), false), [adv, op]);
    // Doer seats never see it, attended or not.
    assert!(names(Some("implementer"), false).is_empty());
    assert!(names(Some("implementer"), true).is_empty());
    assert!(names(Some("reviewer"), false).is_empty());
    // Headless lanes never see it, whatever the seat.
    assert_eq!(names(Some("advisor"), true), [adv]);
    assert_eq!(names(None, true), [adv]);
    assert!(names(Some("operator"), true).is_empty());
    // The seat-scoped delivery read itself is unchanged.
    assert!(due_seat_jobs(tmp.path(), Some("implementer")).is_empty());
}

// A doer seat (or any headless lane) cannot clear the operator
// escalation; the operator terminal and an interactive advisor can.
// trace:TASK-B6B1278890774EF993D2EBC327862470-142 | ai:claude
#[test]
fn schedule_done_refuses_operator_escalation_outside_human_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    let op = "mail-backlog-guard-route-operator";
    let raise = || {
        schedule_ledger::write_cas(&store, op, |l| l.due_since = Some(Utc::now())).unwrap();
    };
    raise();
    for (seat, headless) in [
        (Some("implementer"), true),
        (Some("implementer"), false),
        (Some("reviewer"), false),
        (Some("advisor"), true),
        (None, true),
    ] {
        let err = done_as(tmp.path(), op, None, Ok(seat), headless).unwrap_err();
        assert!(err.to_string().contains("operator escalation"), "{err}");
        assert!(
            schedule_ledger::load(&store, op)
                .unwrap()
                .due_since
                .is_some(),
            "{seat:?}/{headless} cleared the escalation"
        );
    }
    for (seat, headless) in [
        (None, false),
        (Some("operator"), false),
        (Some("advisor"), false),
    ] {
        raise();
        done_as(tmp.path(), op, None, Ok(seat), headless).unwrap();
        assert!(schedule_ledger::load(&store, op)
            .unwrap()
            .due_since
            .is_none());
    }
}

// The DUE JOBS block tells seats to report every listed job with
// `aida schedule done <job>`; the synthetic mandate-renewal job is not in
// the registry, so it must be accepted as a no-op acknowledgement.
// trace:TASK-2805 | ai:claude
#[test]
fn schedule_done_accepts_synthetic_mandate_renewal_job() {
    let tmp = tempfile::tempdir().unwrap();
    for (seat, headless) in [
        (Some("advisor"), false),
        (Some("advisor"), true),
        (None, false),
    ] {
        done_as(tmp.path(), MANDATE_RENEWAL_JOB, None, Ok(seat), headless).unwrap();
    }
    let store = store_root(tmp.path());
    assert!(schedule_ledger::load(&store, MANDATE_RENEWAL_JOB).is_none());
    // An unknown job is still refused.
    let err = done_as(tmp.path(), "no-such-job", None, Ok(None), false).unwrap_err();
    assert!(err.to_string().contains("no scheduled job"), "{err}");
}

fn write_role_lease(root: &Path, worktree: &Path, role: &str) {
    let mut table: toml::Table = toml::from_str(
        r#"
id = "lease-impl"
scope = "STORY-9"
slug = "story-9"
owner = "tester"
branch = "claude/story-9"
started_at = "2026-10-22T00:00:00Z"
hostname = "h"
"#,
    )
    .unwrap();
    table.insert(
        "worktree_path".into(),
        toml::Value::String(worktree.to_string_lossy().into_owned()),
    );
    table.insert("role".into(), toml::Value::String(role.into()));
    let path = crate::lease_path(root, "lease-impl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, toml::to_string_pretty(&table).unwrap()).unwrap();
}

// `schedule done` resolves the seat exactly as the awaiting notice does
// (env, else the lease covering cwd): a role-leased implementer with no
// AIDA_SESSION_ROLE is refused, and an unresolvable seat fails closed.
// trace:TASK-B6B1278890774EF993D2EBC327862470-142 | ai:claude
#[test]
fn schedule_done_seat_comes_from_the_covering_lease_and_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let lane = root.join("lane");
    std::fs::create_dir_all(lane.join("src")).unwrap();
    write_role_lease(&root, &lane, "implementer");
    let store = store_root(&root);
    let op = "mail-backlog-guard-route-operator";
    schedule_ledger::write_cas(&store, op, |l| l.due_since = Some(Utc::now())).unwrap();

    let cwd = lane.join("src");
    let seat = resolve_done_seat(&root, None, Some(&cwd));
    assert_eq!(seat, Ok(Some("implementer".to_string())));
    // The notice's rule agrees on the same inputs.
    let (lease, role) = crate::session_seat(None, &crate::leases::list_leases(&root), Some(&cwd));
    assert!(lease.is_some());
    assert_eq!(role.as_deref(), Some("implementer"));

    let err = done_as(
        &root,
        op,
        None,
        seat.as_ref().map(|s| s.as_deref()).map_err(String::as_str),
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("operator escalation"), "{err}");
    // Unknown cwd: the seat cannot be resolved, so the gate refuses.
    let unresolved = resolve_done_seat(&root, None, None);
    assert!(unresolved.is_err());
    let err = done_as(&root, op, None, Err("no cwd"), false).unwrap_err();
    assert!(err.to_string().contains("could not be resolved"), "{err}");
    assert!(schedule_ledger::load(&store, op)
        .unwrap()
        .due_since
        .is_some());
    // The env still wins, as in the notice; outside any lease the
    // operator terminal (no seat) can clear it.
    assert_eq!(
        resolve_done_seat(&root, Some("advisor".into()), Some(&cwd)),
        Ok(Some("advisor".to_string()))
    );
    assert_eq!(resolve_done_seat(&root, None, Some(&root)), Ok(None));
    done_as(&root, op, None, Ok(None), false).unwrap();
}

// A launched agent's context never lists the operator escalation, even
// when its seat is unknown and every seat's due jobs are listed.
// trace:TASK-B6B1278890774EF993D2EBC327862470-142 | ai:claude
#[test]
fn launch_due_jobs_section_omits_operator_escalations() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_root(tmp.path());
    let op = "mail-backlog-guard-route-operator";
    let adv = "mail-backlog-guard-route-advisor";
    for job in [op, adv] {
        schedule_ledger::write_cas(&store, job, |l| l.due_since = Some(Utc::now())).unwrap();
    }
    assert!(due_seat_jobs(tmp.path(), None).iter().any(|j| j.name == op));
    for role in [None, Some("operator"), Some("advisor")] {
        let out = crate::agent_launch::render_launch_due_jobs_section(tmp.path(), role, "claude");
        assert!(!out.contains(op), "{role:?}: {out}");
    }
    let out = crate::agent_launch::render_launch_due_jobs_section(tmp.path(), None, "claude");
    assert!(out.contains(adv), "{out}");
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-772.ac42195e | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-772.acfd3464 | ai:codex
#[test]
fn landing_health_tick_routes_to_live_codex_advisor_or_product() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
    // Use the shipped guard pair, without bringing unrelated repo jobs along.
    let source = include_str!("../../../.aida/config.toml");
    // trace:STORY-2849 | ai:claude — stop at the next traced block so jobs
    // appended after the pair (e.g. seat-health-guard) do not join the tick.
    let pair = source
        .split("# trace:STORY-2849 | ai:codex")
        .nth(1)
        .unwrap();
    let pair = pair.split("\n# trace:").next().unwrap();
    for claude_files in [true, false] {
        for advisor_live in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            std::fs::create_dir_all(root.join(".aida")).unwrap();
            std::fs::write(root.join(".aida/config.toml"), pair).unwrap();
            std::fs::write(root.join("AGENTS.md"), "Codex checkout fixture").unwrap();
            if claude_files {
                std::fs::create_dir(root.join(".claude")).unwrap();
                std::fs::write(root.join("CLAUDE.md"), "Claude fixture").unwrap();
            }
            let seat = if advisor_live { "advisor" } else { "product" };
            crate::agent_registry::register_spawned_agent(
                root,
                "codex",
                std::process::id(),
                Some(seat.into()),
                None,
                root.to_path_buf(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let live = crate::agent_registry::load_live_entries(root);
            assert_eq!(live.len(), 1);
            assert_eq!(live[0].agent_type, "codex");
            let registry = load_registry(root).unwrap().unwrap();
            let route = registry
                .tasks
                .iter()
                .find(|t| t.name == "landing-health-guard-route")
                .unwrap();
            assert_eq!(route.seats, [seat]);
            let rows = status_rows(root, &all_tasks(root).unwrap(), at(12), Ok(None)).unwrap();
            for name in ["landing-health-guard", "landing-health-guard-route"] {
                assert!(rows.iter().any(|r| r.name == name));
            }
            let mut state = ScheduleState::default();
            // Prime the real event cursor on the first tick; the failure is
            // emitted by the substrate executor and consumed on the next tick.
            tick_with_executor(root, registry, &mut state, at(12), false, |_, cmd| {
                assert_eq!(
                    cmd.display,
                    "doctor check landing-health --fail-on-findings"
                );
                Ok(TaskOutcome {
                    status: 1,
                    stdout: String::new(),
                    stderr: "probable infrastructure or base cause: 3 open PRs fail Ratchet set"
                        .into(),
                })
            })
            .unwrap();
            let guard = schedule_ledger::load(&store_root(root), "landing-health-guard").unwrap();
            let trip = guard.failure_trips.last().unwrap();
            let events = events::read_all(root);
            assert!(events.iter().any(|e| matches!(&e.kind,
                EventKind::CronJobFailed {job, trip_id: Some(id), ..}
                    if job == "landing-health-guard" && id == &trip.trip_id)));
            let mut routes = load_registry(root).unwrap().unwrap();
            routes.tasks.retain(|t| t.kind == JobKind::Seat);
            tick_core(
                root,
                routes,
                &mut state,
                Utc::now() + Duration::seconds(1),
                false,
                |_, _| unreachable!("seat jobs are delivered"),
                |_| Snapshot::default(),
                &events,
            )
            .unwrap();
            let due = due_seat_jobs(root, Some(seat));
            let delivered = due
                .iter()
                .find(|j| j.name == "landing-health-guard-route")
                .unwrap();
            assert!(delivered
                .prompt
                .as_deref()
                .unwrap()
                .starts_with("Diagnose the shared CI cause first"));
            assert!(delivered
                .prompt
                .as_deref()
                .unwrap()
                .contains("aida doctor check landing-health"));
            assert_eq!(delivered.failure.as_ref().unwrap().trip_id, trip.trip_id);
            let artifact = render_due_jobs_block(&due, seat);
            assert!(artifact.contains(&trip.trip_id), "{artifact}");
            assert!(
                artifact.contains("3 open PRs fail Ratchet set"),
                "{artifact}"
            );
            let other = if advisor_live { "product" } else { "advisor" };
            assert!(!due_seat_jobs(root, Some(other))
                .iter()
                .any(|j| j.name == "landing-health-guard-route"));
            if !claude_files {
                assert!(!root.join(".claude").exists());
                assert!(!root.join("CLAUDE.md").exists());
            }
        }
    }
}

// trace:BUG-2836 | ai:codex
#[test]
fn landing_health_tick_routes_timeout_streak_only_to_operator() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let home = tempfile::tempdir().unwrap();
    let mut env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_HOME", home.path().to_str().unwrap()),
        (events::EVENTS_DISABLE_ENV, "0"),
    ]);
    std::fs::create_dir(root.join(".aida")).unwrap();
    let source = include_str!("../../../.aida/config.toml");
    let guard = source
        .split_once("# trace:STORY-2849 | ai:codex")
        .unwrap()
        .1
        .split("\n# trace:")
        .next()
        .unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        guard.replace("consecutive_timeouts = 3\n", ""),
    )
    .unwrap();

    let mut sleeper = ProcessCommand::new("/bin/sleep");
    sleeper.arg("60");
    let hard_timeout = run_with_kill_timeout(
        sleeper,
        "doctor check landing-health --fail-on-findings",
        root,
        std::time::Duration::from_millis(50),
    );
    assert_eq!(hard_timeout.status, TIMEOUT_EXIT_STATUS);
    let scan_timeout = TaskOutcome {
        status: 1,
        stdout: String::new(),
        stderr: format!(
            "\x1b[31mError:\x1b[0m \x1b[31m{}\x1b[0m",
            crate::landing_health::DEADLINE_ERROR
        ),
    };
    let success = TaskOutcome {
        status: 0,
        stdout: String::new(),
        stderr: String::new(),
    };
    let mut now = at(12);
    for (outcome, escalations) in [
        (&hard_timeout, 0),
        (&hard_timeout, 0),
        (&success, 0),
        (&hard_timeout, 0),
        (&scan_timeout, 0),
        (&hard_timeout, 1),
        (&hard_timeout, 1),
    ] {
        let config = load_registry(root).unwrap().unwrap();
        let mut state = load_state(root).unwrap();
        tick_core(
            root,
            config,
            &mut state,
            now,
            false,
            |_, _| Ok(outcome.clone()),
            |_| Snapshot::default(),
            &events::read_all(root),
        )
        .unwrap();
        let failures: Vec<_> = events::read_all(root)
            .into_iter()
            .filter_map(|ev| match ev.kind {
                EventKind::CronJobFailed { job, error, .. } if job == "landing-health-guard" => {
                    Some(error)
                }
                _ => None,
            })
            .collect();
        assert_eq!(failures.len(), escalations, "{failures:?}");
        assert!(failures
            .iter()
            .all(|error| error.starts_with("landing guard unhealthy: 3 consecutive timeouts")));
        now += Duration::minutes(15);
    }
    let operator_job = "landing-health-guard-operator";
    let due = awaiting_seat_jobs(root, Some("operator"), false, Reader::Full(None));
    let job = due.iter().find(|j| j.name == operator_job).unwrap();
    assert!(job
        .failure
        .as_ref()
        .unwrap()
        .error
        .as_deref()
        .unwrap()
        .starts_with(LANDING_UNHEALTHY_PREFIX));
    assert!(
        !awaiting_seat_jobs(root, Some("advisor"), true, Reader::Full(None))
            .iter()
            .any(|j| j.name == operator_job)
    );
    assert!(!due_seat_jobs(root, None)
        .iter()
        .any(|j| j.name == "landing-health-guard-route"));

    // A failed event append leaves the next timeout eligible for escalation.
    let registry = load_registry(root).unwrap().unwrap();
    let guard = registry
        .tasks
        .iter()
        .find(|t| t.name == "landing-health-guard")
        .unwrap();
    let mut state = ScheduleState::default();
    env.set_key(events::EVENTS_DISABLE_ENV, "1");
    for _ in 0..3 {
        record_outcome_local(root, &mut state, guard, now, &hard_timeout, None);
    }
    assert!(!state.tasks[&guard.name].landing_health_timeout_alerted);
    env.set_key(events::EVENTS_DISABLE_ENV, "0");
    record_outcome_local(root, &mut state, guard, now, &hard_timeout, None);
    assert!(state.tasks[&guard.name].landing_health_timeout_alerted);
}

// trace:BUG-2762 | ai:codex
#[test]
fn bug_2762_repository_job_commands_are_allowlisted() {
    let config: ConfigFile = toml::from_str(include_str!("../../../.aida/config.toml")).unwrap();
    for job in config.schedule.unwrap().jobs {
        if let Some(command) = job.command {
            parse_scheduled_command(&command)
                .unwrap_or_else(|err| panic!("job {}: {err}", job.name));
        }
    }
}

// trace:BUG-2762 | ai:codex
#[test]
fn bug_2762_stalled_reviews_is_a_scheduler_only_gate() {
    let command =
        parse_scheduled_command("doctor check stalled-reviews --fail-on-findings").unwrap();
    assert_eq!(
        command.args,
        [
            "doctor",
            "check",
            "stalled-reviews",
            "--json",
            "--fail-on-findings"
        ]
    );
    assert!(!command.hook_allowed);
}

// The landing-drought guard runs under its own 60s hard ceiling and is
// registered exactly once. trace:STORY-3131 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-830.AC3 | ai:codex
#[test]
fn story_3131_landing_drought_has_own_timeout() {
    let cmd = parse_scheduled_command("doctor check landing-drought --fail-on-findings").unwrap();
    assert!(!cmd.hook_allowed);
    assert_eq!(command_timeout(&cmd), LANDING_DROUGHT_TIMEOUT);
    assert_eq!(LANDING_DROUGHT_TIMEOUT, std::time::Duration::from_secs(60));
    for display in [
        "doctor check landing-drought --fail-on-findings",
        "doctor check stalled-reviews --fail-on-findings",
    ] {
        let rows = command_table()
            .iter()
            .filter(|(_, c)| c.display == display)
            .count();
        assert_eq!(rows, 1, "{display} must be registered once");
    }
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-830.AC3 | ai:codex
#[test]
fn story_3131_landing_drought_timeout_alerts_the_advisor() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let command = "doctor check landing-drought --fail-on-findings";
    tick_with_executor(
        root,
        config(vec![task("landing-drought", "10m", command)]),
        &mut ScheduleState::default(),
        at(12),
        false,
        |root, cmd| {
            let mut sleeper = ProcessCommand::new("/bin/sleep");
            sleeper.arg("60");
            Ok(run_with_kill_timeout(
                sleeper,
                cmd.display,
                root,
                std::time::Duration::from_millis(100),
            ))
        },
    )
    .unwrap();
    bug_1655_route(
        root,
        vec![seat_task(
            "landing-drought-route",
            &["advisor"],
            None,
            &["CronJobFailed:landing-drought"],
        )],
        &events::read_all(root),
    );
    let error = schedule_ledger::load(&store_root(root), "landing-drought-route")
        .and_then(|ledger| ledger.due_failure)
        .and_then(|failure| failure.error)
        .expect("the advisor route must receive the guard timeout");
    assert!(error.contains("timed out"), "{error}");
    assert!(error.contains(command), "{error}");
}

// trace:BUG-3076 | ai:codex
fn bug_3076_project(root: &Path, jobs: &[(&str, &str, &str)]) {
    crate::test_git::commit_fixture(root);
    git(root, &["checkout", "-q", "--orphan", "aida-store"]);
    let out = crate::test_git::git_command()
        .current_dir(root)
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@localhost",
            "commit",
            "--allow-empty",
            "-qm",
            "store",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    git(root, &["checkout", "-q", "main"]);
    git(
        root,
        &["worktree", "add", "-q", ".aida-store", "aida-store"],
    );
    let mut body = "[store]\nmode = 'distributed'\nstore_path = '.aida-store'\n".to_owned();
    for (name, seat, condition) in jobs {
        body.push_str(&format!(
            "[[schedule.jobs]]\nname = '{name}'\nseats = ['{seat}']\nprompt = 'check'\nevery = '1h'\nenabled = true\n"
        ));
        if !condition.is_empty() {
            body.push_str(&format!("while = '{condition}'\n"));
        }
    }
    crate::test_env::write_project_config_fixture(root, &body);
}

fn bug_3076_cli(root: &Path, args: &[&str]) -> String {
    let out = bug_3076_command(root, &["schedule"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn bug_3076_command(root: &Path, args: &[&str]) -> ProcessCommand {
    let mut cmd = ProcessCommand::new(crate::test_exec::matching_aida_cli());
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", crate::home_dir().unwrap())
        .env("USER", "fixture")
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_SESSION_ROLE", "advisor")
        // trace:BUG-3096 | ai:codex — Check notice content even when a cold start takes longer than 750 ms.
        .env("AIDA_TEST_NOTICE_DEADLINE_MS", "0")
        .args(args);
    cmd
}

#[test]
fn bug_3076_dispatch_delivery_and_listings() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::gate::mandate;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("USER", "fixture"),
        (
            "AIDA_CACHE_FALLBACK_DIR",
            root.join("blocked").to_str().unwrap(),
        ),
    ]);
    let cond = "mandate.dispatch_active == true";
    bug_3076_project(
        root,
        &[
            ("dispatch-watch", "advisor", cond),
            ("operator-watch", "operator", cond),
        ],
    );
    let check = |open: bool| {
        let due = due_seat_jobs(root, Some("advisor"));
        assert_eq!(due.len(), usize::from(open));
        if open {
            assert_eq!(due[0].reason, "every 1h");
        }
        let launch =
            crate::agent_launch::render_launch_due_jobs_section(root, Some("advisor"), "codex");
        let prompt = crate::queue_cmd::prepend_due_jobs(
            "pickup".into(),
            &render_due_jobs_block(&due, "advisor"),
        );
        let awaiting = awaiting_seat_jobs(root, Some("advisor"), false, Reader::Full(None));
        assert_eq!(launch.contains("dispatch-watch"), open);
        assert_eq!(prompt.contains("dispatch-watch"), open);
        for job in ["dispatch-watch", "operator-watch"] {
            assert_eq!(awaiting.iter().any(|j| j.name == job), open);
        }
        let cli = bug_3076_cli(root, &["due", "--seat", "advisor"]);
        assert_eq!(cli.contains("dispatch-watch"), open, "{cli}");
        let note = format!("waits: its condition `{cond}` is false");
        for command in ["status", "list"] {
            let rows: serde_json::Value =
                serde_json::from_str(&bug_3076_cli(root, &[command, "--json"])).unwrap();
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["name"] == "dispatch-watch")
                .unwrap();
            assert_eq!(row["status"], if open { "due" } else { "pending" });
            assert_eq!(row["next_due"], "now");
            if open {
                assert_eq!(row["due_reason"], "every 1h");
            } else {
                assert_eq!(row["note"], note);
                assert!(bug_3076_cli(root, &[command]).contains(&note));
            }
        }
    };
    check(false);
    let dir = mandate::mandate_dir().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    mandate::start_with_scopes(
        &dir,
        &|| Ok(()),
        &mandate::operator_principal(),
        Duration::hours(4),
        Some("fixture".into()),
        false,
        false,
        BTreeSet::from([mandate::Scope::Dispatch]),
        Utc::now(),
    )
    .unwrap();
    check(true);
    let expr = "mandate.dispatch_active == true || queue.project_work_idle == true";
    crate::test_env::write_project_config_fixture(root, &format!(
        "[store]\nmode = 'distributed'\nstore_path = '.aida-store'\n[[schedule.jobs]]\nname = 'dispatch-watch'\nseats = ['advisor']\nprompt = 'check'\nevery = '1h'\nenabled = true\nwhile = '{expr}'\n"
    ));
    let cache = CachedGitBackend::default_cache_path(&store_root(root));
    std::fs::remove_file(&cache).unwrap();
    std::fs::create_dir(&cache).unwrap();
    let fallback = root.join("blocked");
    std::fs::write(&fallback, "block fallback").unwrap();
    let due = due_seat_jobs(root, Some("advisor"));
    assert_eq!(due[0].name, "dispatch-watch");
    assert!(
        crate::agent_launch::render_launch_due_jobs_section(root, Some("advisor"), "codex")
            .contains("dispatch-watch")
    );
    assert!(crate::queue_cmd::prepend_due_jobs(
        "pickup".into(),
        &render_due_jobs_block(&due, "advisor")
    )
    .contains("dispatch-watch"));
    assert_eq!(
        awaiting_seat_jobs(root, Some("advisor"), false, Reader::Full(None))[0].name,
        "dispatch-watch"
    );
    let lines = tick_project_registry_for_test(root, at(12), &|_| unreachable!()).unwrap();
    assert!(
        lines
            .iter()
            .any(|s| s.contains("dispatch-watch due (every 1h)")),
        "{lines:?}"
    );
}

#[test]
fn bug_3076_idle_store_and_queued_work() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(
        root,
        &[("idle", "advisor", "queue.project_work_idle == true")],
    );
    let due = || due_seat_jobs(root, Some("advisor"));
    assert_eq!(due()[0].reason, "every 1h");
    let store = store_root(root);
    let backend = crate::test_env::home_fixture_backend(&store).unwrap();
    let mut req = aida_core::Requirement::new("queued".into(), "work".into());
    req.status = aida_core::RequirementStatus::Approved;
    req.spec_id = Some("STORY-b6b1278890774ef993d2ebc327862470-7".into());
    let req = backend.add_requirement(req).unwrap();
    let queues = store.join("registry/queues");
    std::fs::create_dir_all(&queues).unwrap();
    let row = aida_core::QueueEntry {
        user_id: "peer".into(),
        requirement_id: req.id,
        position: 0,
        added_by: "peer".into(),
        note: None,
        added_at: Utc::now(),
        for_role: Some("implementer".into()),
        for_scope: None,
        for_session: None,
        added_by_machine: None,
        advisor_scope_stamp: None,
    };
    std::fs::write(
        queues.join("peer.yaml"),
        serde_yaml::to_string(&vec![row]).unwrap(),
    )
    .unwrap();
    assert!(due().is_empty());
    assert!(!bug_3076_cli(root, &["due", "--seat", "advisor"]).contains("idle"));
    let status = bug_3076_cli(root, &["status", "--json"]);
    assert!(
        status.contains("queue.project_work_idle == true` is false"),
        "{status}"
    );
}

#[test]
fn bug_3076_unavailable_cache_is_unknown() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let jobs = [
        ("idle", "advisor", "queue.project_work_idle == true"),
        ("findings", "advisor", "findings.open == 0"),
        ("ready", "advisor", "queue.drain_mode_ready == 0"),
        ("escalations", "advisor", "escalations.open == 0"),
        ("local", "advisor", "mandate.dispatch_active == false"),
    ];
    bug_3076_project(root, &jobs);
    let cache = aida_core::CachedGitBackend::default_cache_path(&store_root(root));
    std::fs::create_dir_all(&cache).unwrap();
    let fallback = root.join("fallback-is-a-file");
    std::fs::write(&fallback, "block fallback").unwrap();
    let _fallback = crate::test_env::EnvVarGuard::set("AIDA_CACHE_FALLBACK_DIR", &fallback);
    let out = bug_3076_command(root, &["schedule", "status", "--json"])
        .env("AIDA_CACHE_FALLBACK_DIR", &fallback)
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("cache.db"),
        "{out:?}"
    );
    let lines = tick_project_registry_for_test(root, at(12), &|_| unreachable!()).unwrap();
    for (job, _, cond) in &jobs[..4] {
        let field = cond.split_whitespace().next().unwrap();
        assert!(
            lines
                .iter()
                .any(|s| s.contains(&format!("{job} `while` predicate error: {field}:"))),
            "{lines:?}"
        );
    }
    let due = due_seat_jobs(root, Some("advisor"));
    assert_eq!(
        due.iter().map(|j| j.name.as_str()).collect::<Vec<_>>(),
        ["local"]
    );
    let mut tasks = all_tasks(root).unwrap();
    tasks[0].note = Some("earlier".into());
    let rows = status_rows(root, &tasks, at(12), Ok(None)).unwrap();
    for (name, _, condition) in &jobs[..4] {
        let row = rows.iter().find(|r| r.name == *name).unwrap();
        assert_eq!(row.status, "pending");
        let note = row.note.as_deref().unwrap();
        assert!(
            note.contains(&format!(
                "waits: its condition `{condition}` cannot be evaluated: "
            )),
            "{note}"
        );
        assert!(note.contains("cache"), "{note}");
    }
    assert!(rows[0]
        .note
        .as_deref()
        .unwrap()
        .starts_with("earlier; waits: "));
}

#[test]
fn bug_3076_flagged_until_done() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cond = "mandate.dispatch_active == true";
    bug_3076_project(
        root,
        &[("interval", "advisor", cond), ("event", "advisor", cond)],
    );
    // The due list reads the project's file, so the trigger stands there too;
    // the event job is the last one in it. trace:BUG-3093 | ai:claude
    let config_path = root.join(aida_core::adoption_projection::CONFIG);
    let body = std::fs::read_to_string(config_path).unwrap() + "on = ['PrMerged']\n";
    crate::test_env::write_project_config_fixture(root, &body);
    let tasks = all_tasks(root).unwrap();
    let mut state = ScheduleState::default();
    state
        .tasks
        .entry("event".into())
        .or_default()
        .last_seen_event_ts = Some(at(10));
    let event = Event {
        ts: at(11),
        spec: None,
        run_uuid: String::new(),
        seat: None,
        kind: EventKind::PrMerged { pr: 1 },
    };
    let mut gate = Snapshot {
        mandate_dispatch_active: true,
        ..Default::default()
    };
    for (task, events) in [
        (&tasks[0], &[][..]),
        (&tasks[1], std::slice::from_ref(&event)),
    ] {
        tick_core(
            root,
            config(vec![task.clone()]),
            &mut state,
            at(12),
            false,
            |_, _| unreachable!(),
            |_| gate.clone(),
            events,
        )
        .unwrap();
        gate.mandate_dispatch_active = false;
    }
    let due = due_seat_jobs(root, Some("advisor"));
    assert_eq!(due.len(), 2);
    assert_eq!(due[0].reason, "every 1h");
    assert!(due[1].reason.contains("PrMerged"), "{:?}", due[1].reason);
    for job in &due {
        done_as(root, &job.name, None, Ok(Some("advisor")), false).unwrap();
    }
    assert!(due_seat_jobs(root, Some("advisor")).is_empty());
}

#[test]
fn bug_3076_tick_reports_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let mut job = seat_task("idle", &["advisor"], Some("1h"), &[]);
    job.while_ = Some(schedule_predicate::parse("queue.project_work_idle == true").unwrap());
    let lines = tick_core(
        tmp.path(),
        config(vec![job]),
        &mut ScheduleState::default(),
        at(12),
        false,
        |_, _| unreachable!(),
        |fields| collect_snapshot(tmp.path(), fields, None),
        &[],
    )
    .unwrap();
    assert_eq!(lines, ["schedule tick: idle `while` predicate error: queue.project_work_idle: project feature-work queue evidence is unknown: missing project cache"]);
    assert!(schedule_ledger::load(&store_root(tmp.path()), "idle").is_none());
}

// trace:BUG-3093 | ai:codex
fn bug_3093_config(root: &Path, jobs: &[(&str, &str)]) {
    let mut body = "[store]\nmode = 'distributed'\nstore_path = '.aida-store'\n".to_owned();
    for (name, triggers) in jobs {
        body.push_str(&format!(
            "[[schedule.jobs]]\nname = '{name}'\nseats = ['advisor']\nprompt = 'check'\nenabled = true\n{triggers}\n"
        ));
    }
    crate::test_env::write_project_config_fixture(root, &body);
}

fn bug_3093_tick(root: &Path) {
    // Advance past the driver's minimum gap without sleeping.
    let mut state = load_state(root).unwrap();
    state.last_tick_at = None;
    save_state(root, &state).unwrap();
    bug_3076_cli(root, &["tick", "--hook"]);
}

fn bug_3093_due(root: &Path) -> Vec<serde_json::Value> {
    let json = bug_3076_cli(root, &["due", "--seat", "advisor", "--json"]);
    serde_json::from_str(&json).unwrap()
}

fn bug_3093_replace_when(root: &Path, idle: bool) -> JobLedger {
    bug_3076_project(root, &[]);
    bug_3093_config(root, &[("ask", "when = 'queue.project_work_idle == true'")]);
    bug_3093_tick(root);
    let mark = schedule_ledger::load(&store_root(root), "ask").unwrap();
    assert_eq!(mark.due_reason.as_deref(), Some("when"));
    assert!(mark.due_since.is_some());
    let interval = format!("every = '4h'\nwhile = 'queue.project_work_idle == {idle}'");
    bug_3093_config(root, &[("ask", &interval)]);
    mark
}

#[test]
fn bug_3093_a_false_while() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut expected = bug_3093_replace_when(root, false);
    let status = bug_3076_cli(root, &["status", "--json"]);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&status).unwrap();
    assert_eq!(rows[0]["status"], "pending");
    assert!(
        status.contains("queue.project_work_idle == false` is false"),
        "{status}"
    );
    assert!(bug_3093_due(root).is_empty());
    assert!(due_seat_jobs(root, Some("advisor")).is_empty());
    assert!(scheduled_due(root, Some("advisor"), false, Reader::Notice).is_empty());
    bug_3093_tick(root);
    expected.due_since = None;
    expected.due_reason = None;
    assert_eq!(
        schedule_ledger::load(&store_root(root), "ask").unwrap(),
        expected
    );
    assert!(bug_3093_due(root).is_empty());
}

#[test]
fn bug_3093_b_rearm_once() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let old = bug_3093_replace_when(root, true);
    let wakes = || {
        events::read_all(root)
            .iter()
            .filter(|ev| matches!(&ev.kind, EventKind::CronJobFired { job, .. } if job == "ask"))
            .count()
    };
    let before = wakes();
    bug_3093_tick(root);
    let mark = schedule_ledger::load(&store_root(root), "ask").unwrap();
    assert_eq!(mark.due_reason.as_deref(), Some("every 4h"));
    assert_eq!(mark.episode, old.episode);
    assert_eq!(wakes(), before + 1);
    bug_3093_tick(root);
    assert_eq!(wakes(), before + 1);
    assert_eq!(
        schedule_ledger::load(&store_root(root), "ask").unwrap(),
        mark
    );
}

#[test]
fn bug_3093_c_edited_triggers_stay_due() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    bug_3093_config(
        root,
        &[("interval", "every = '4h'"), ("event", "on = ['PrMerged']")],
    );
    bug_3093_tick(root);
    events::emit(root, &Event::new(None, "", EventKind::PrMerged { pr: 1 }));
    bug_3093_tick(root);
    let store = store_root(root);
    let interval = schedule_ledger::load(&store, "interval").unwrap();
    let event = schedule_ledger::load(&store, "event").unwrap();
    assert_eq!(interval.due_reason.as_deref(), Some("every 4h"));
    assert_eq!(event.due_reason.as_deref(), Some("on PrMerged"));
    bug_3093_config(
        root,
        &[
            (
                "interval",
                "every = '2h'\nwhile = 'queue.project_work_idle == false'",
            ),
            ("event", "on = ['CronJobFired']"),
        ],
    );
    for _ in 0..2 {
        let due = bug_3093_due(root);
        assert_eq!(due.len(), 2);
        assert!(due.iter().any(|job| job["reason"] == "every 4h"));
        assert!(due.iter().any(|job| job["reason"] == "on PrMerged"));
        bug_3093_tick(root);
    }
    assert_eq!(schedule_ledger::load(&store, "interval").unwrap(), interval);
    assert_eq!(schedule_ledger::load(&store, "event").unwrap(), event);
}

#[test]
fn bug_3093_d_trigger_kinds() {
    let bare = seat_task("ask", &["advisor"], None, &[]);
    let mut ledger = JobLedger::new("ask");
    ledger.due_since = Some(at(10));
    assert!(valid_due_mark(&bare, &ledger));
    ledger.due_reason = Some("legacy reason".into());
    assert!(valid_due_mark(&bare, &ledger));
    let mut condition = bare.clone();
    condition.when = Some(schedule_predicate::parse("queue.depth == 0").unwrap());
    let event = seat_task("ask", &["advisor"], None, &["PrMerged"]);
    let interval = seat_task("ask", &["advisor"], Some("2h"), &[]);
    for (reason, task) in [
        ("when", &condition),
        ("on CronJobFired:other", &event),
        ("every 4h", &interval),
        ("every 4h + on PrMerged", &event),
        // A bound job name may contain the separator.
        ("on CronJobFailed:build + deploy", &event),
    ] {
        ledger.due_reason = Some(reason.into());
        assert!(valid_due_mark(task, &ledger), "{reason}");
        assert!(!valid_due_mark(&bare, &ledger), "{reason}");
    }
}

fn bug_3093_failure(name: &str, reason: &str) -> JobLedger {
    let mut ledger = JobLedger::new(name);
    ledger.due_since = Some(at(10));
    ledger.due_reason = Some(reason.into());
    ledger.due_failure = Some(schedule_ledger::RoutedFailure {
        trip_id: "trip".into(),
        performance: vec![],
        job: Some("check".into()),
        error: Some("alarm evidence".into()),
    });
    ledger
}

#[test]
fn bug_3093_d_guard_routes() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    let store = store_root(root);
    let names = [
        crate::land::stalls::route_job_name("advisor"),
        crate::lane_liveness::route_job_name("advisor"),
        crate::mail_backlog::route_job_name("advisor"),
    ];
    let mut marks = Vec::new();
    for name in &names {
        let ledger = bug_3093_failure(name, &format!("on CronJobFired:{name}"));
        schedule_ledger::save(&store, &ledger).unwrap();
        let builtin = builtin_routed_seat_task(&store, name).unwrap();
        assert!(valid_due_mark(&builtin, &ledger));
        marks.push(ledger);
    }
    let jobs = names.each_ref().map(|name| (name.as_str(), "every = '4h'"));
    bug_3093_config(root, &jobs);
    bug_3093_tick(root);
    for mark in marks {
        assert_eq!(schedule_ledger::load(&store, &mark.job).unwrap(), mark);
    }
}

/// What another writer does to the job's ledger while a tick is running,
/// between the tick's reading and its commit. Returns the ledger afterwards.
fn bug_3093_tick_with_writer(name: &str, open: bool, write: fn(&mut JobLedger)) -> JobLedger {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    let store = store_root(root);
    let mut old = JobLedger::new(name);
    old.due_since = Some(at(10));
    old.due_reason = Some("when".into());
    schedule_ledger::save(&store, &old).unwrap();
    let mut seat = seat_task(name, &["advisor"], Some("4h"), &[]);
    seat.while_ = Some(schedule_predicate::parse("mandate.dispatch_active == true").unwrap());
    let ran = std::cell::Cell::new(false);
    tick_core(
        root,
        config(vec![task("check", "1h", "remote mirror-sync"), seat]),
        &mut ScheduleState::default(),
        at(12),
        false,
        |_, _| {
            schedule_ledger::write_cas(&store, name, write).unwrap();
            ran.set(true);
            Ok(TaskOutcome {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        },
        |_| Snapshot {
            mandate_dispatch_active: open,
            ..Default::default()
        },
        &[],
    )
    .unwrap();
    assert!(ran.get());
    schedule_ledger::load(&store, name).unwrap()
}

#[test]
fn bug_3093_f_mark_written_during_the_tick() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    // A guard keeps the time of the old mark and brings its own evidence.
    let after = bug_3093_tick_with_writer("lane-liveness-advisor", false, |ledger| {
        let alarm = bug_3093_failure(
            "lane-liveness-advisor",
            "on CronJobFired:lane-liveness-advisor",
        );
        ledger.due_reason = alarm.due_reason;
        ledger.due_failure = alarm.due_failure;
        ledger.note = Some("alarm".into());
    });
    let alarm = bug_3093_failure(
        "lane-liveness-advisor",
        "on CronJobFired:lane-liveness-advisor",
    );
    assert_eq!(after.due_since, alarm.due_since);
    assert_eq!(after.due_reason, alarm.due_reason);
    assert_eq!(after.due_failure, alarm.due_failure);
    assert_eq!(after.note.as_deref(), Some("alarm"));
    // The seat reports the job done in between: no mark, whether the tick only
    // drops the old one or sets a new one. The job rests for its interval.
    let seat = seat_task("ask", &["advisor"], Some("4h"), &[]);
    let due =
        |ledger: &JobLedger, hour| due_reason(&seat, Some(ledger), None, at(hour), |_| Ok(true));
    for open in [false, true] {
        let after = bug_3093_tick_with_writer("ask", open, |ledger| {
            clear_due_mark(ledger);
            ledger.last_run = Some(at(13));
            ledger.result = Some("done".into());
        });
        assert_eq!(
            (after.due_since, &after.due_reason),
            (None, &None),
            "{open}"
        );
        assert_eq!(after.last_run, Some(at(13)));
        assert_eq!(due(&after, 14), Ok(None));
        assert_eq!(due(&after, 17), Ok(Some("every 4h".into())));
    }
    // Nobody wrote in between: the new mark of the tick holds.
    let after = bug_3093_tick_with_writer("ask", true, |ledger| ledger.note = Some("x".into()));
    assert_eq!(after.due_since, Some(at(12)));
    assert_eq!(after.due_reason.as_deref(), Some("every 4h"));
}

#[test]
fn bug_3093_e_void_failure() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[("ask", "advisor", "")]);
    let store = store_root(root);
    let mark = bug_3093_failure("ask", "on CronJobFailed:route-check");
    schedule_ledger::save(&store, &mark).unwrap();
    let due = bug_3093_due(root);
    assert_eq!(due[0]["reason"], "every 1h");
    assert!(due[0]["due_since"].is_null());
    assert!(due[0]["failure"].is_null());
    mail_due_failures(root, &load_registry(root).unwrap().unwrap());
    assert!(crate::mailbox_store::read_local_messages(root)
        .unwrap()
        .is_empty());
    bug_3093_tick(root);
    let fresh = schedule_ledger::load(&store, "ask").unwrap();
    assert_eq!(fresh.due_reason.as_deref(), Some("every 1h"));
    assert!(fresh.due_failure.is_none());
}

#[test]
fn bug_3076_single_snapshot_after_interval() {
    let tmp = tempfile::tempdir().unwrap();
    let mut tasks = Vec::new();
    for (name, expr) in [
        ("dispatch", "mandate.dispatch_active == true"),
        ("idle", "queue.project_work_idle == true"),
        ("disabled", "mail.unread == 0"),
        ("quiet", "findings.open == 0"),
        ("flagged", "queue.depth == 0"),
    ] {
        let mut job = seat_task(name, &["advisor"], Some("1h"), &[]);
        job.while_ = Some(schedule_predicate::parse(expr).unwrap());
        job.while_raw = Some(expr.into());
        tasks.push(job);
    }
    tasks[2].enabled = false;
    let start = at(12).with_timezone(&Local).time();
    tasks[3].quiet_hours = Some(QuietHours {
        start,
        end: start + Duration::hours(2),
    });
    let mut ledger = JobLedger::new("flagged");
    ledger.due_since = Some(at(10));
    let ledgers = BTreeMap::from([("flagged".to_string(), ledger)]);
    let mut state = ScheduleState::default();
    for name in ["dispatch", "idle"] {
        state.tasks.entry(name.into()).or_default().last_run_at = Some(at(12));
    }
    let reads = RefCell::new(Vec::new());
    let list = |tasks: &[Task], now| {
        let gate = listing_gate(tasks, &state, &ledgers, now, |fields| {
            reads.borrow_mut().push(fields.clone());
            collect_snapshot(tmp.path(), fields, None)
        });
        tasks
            .iter()
            .map(|t| status_row(tmp.path(), t, &ledgers, &state, now, &gate))
            .collect::<Vec<_>>()
    };
    let plain = seat_task("plain", &["advisor"], Some("1h"), &[]);
    assert_eq!(list(&[plain], at(12))[0].status, "due");
    let rows = list(&tasks, at(12));
    assert_eq!(rows[0].next_due, at(13).to_rfc3339());
    assert!(rows[0].note.is_none());
    assert_eq!(rows[4].status, "due");
    assert!(reads.borrow().is_empty());
    let rows = list(&tasks, at(13));
    assert_eq!(rows[0].status, "pending");
    assert_eq!(rows[1].status, "pending");
    assert_eq!(rows[1].next_due, at(13).to_rfc3339());
    assert!(rows[1]
        .note
        .as_deref()
        .unwrap()
        .contains("queue.project_work_idle: project feature-work queue evidence is unknown: missing project cache"));
    assert_eq!(
        *reads.borrow(),
        [BTreeSet::from([
            Field::MandateDispatchActive,
            Field::ProjectWorkIdle
        ])]
    );
}

// trace:BUG-3076 | ai:codex
#[test]
fn bug_3076_watch_interval() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(
        root,
        &[("wake-check", "advisor", "drain.lock_free == true")],
    );
    let job = all_tasks(root)
        .unwrap()
        .into_iter()
        .find(|t| t.name == "wake-check")
        .unwrap();
    for open in [false, true] {
        tick_core(
            root,
            config(vec![job.clone()]),
            &mut ScheduleState::default(),
            at(12),
            false,
            |_, _| unreachable!(),
            |_| Snapshot {
                drain_lock_free: open,
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        let events = events::read_all(root);
        assert_eq!(events.iter().filter(|e| matches!(&e.kind, EventKind::CronJobFired { job, .. } if job == "wake-check")).count(), usize::from(open));
        let out = bug_3076_command(root, &["watch", "--once", "--emit-wakes"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let wake = String::from_utf8(out.stdout).unwrap();
        if open {
            assert!(
                wake.contains("scheduled job wake-check due for seat advisor"),
                "{wake}"
            );
        } else {
            assert!(wake.is_empty(), "{wake}");
        }
    }
}

#[test]
fn bug_3076_when_episode_survives_unknown() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    crate::test_env::write_project_config_fixture(
        root,
        r#"
[store]
mode = 'distributed'
store_path = '.aida-store'
[[schedule.jobs]]
name = 'once'
seats = ['advisor']
prompt = 'check'
enabled = true
when = 'findings.open == 0'
[[schedule.jobs]]
name = 'both'
seats = ['advisor']
prompt = 'check'
enabled = true
when = 'findings.open == 0'
every = '1h'
"#,
    );
    let backend = crate::queue_cmd::advance_backend(&store_root(root)).unwrap();
    let start = Utc::now();
    let tick = |hour, cache| {
        tick_with_backend_for_test(
            root,
            start + Duration::hours(hour),
            cache,
            &|_| unreachable!(),
        )
        .unwrap()
    };
    let first = tick(0, Some(&backend));
    assert!(first.iter().any(|s| s.contains("once due")), "{first:?}");
    for job in ["once", "both"] {
        done_as(root, job, None, Ok(Some("advisor")), false).unwrap();
    }
    let middle = tick(2, None);
    assert!(
        middle
            .iter()
            .any(|s| s.contains("once predicate error: findings.open:")),
        "{middle:?}"
    );
    assert!(
        middle.iter().any(|s| s.contains("both due (every 1h)")),
        "{middle:?}"
    );
    done_as(root, "both", None, Ok(Some("advisor")), false).unwrap();
    let last = tick(3, Some(&backend));
    assert!(!last.iter().any(|s| s.contains("once due")), "{last:?}");
    assert_eq!(
        events::read_all(root)
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::CronJobFired { job, .. } if job == "once"))
            .count(),
        1
    );
}

#[cfg(target_os = "linux")]
fn bug_3076_watch_opens(path: &Path) -> impl FnMut() -> bool {
    use std::{ffi::CString, io::Read, os::fd::FromRawFd};
    let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    let mut events = unsafe { std::fs::File::from_raw_fd(fd) };
    assert!(unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_OPEN) } >= 0);
    move || match events.read(&mut [0; 4096]) {
        Ok(n) => n > 0,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(e) => panic!("{e}"),
    }
}

#[cfg(target_os = "linux")]
fn bug_3076_move_history(store: &Path) -> std::path::PathBuf {
    let cache = CachedGitBackend::default_cache_path(store);
    let backend = crate::queue_cmd::advance_backend(store).unwrap();
    backend.rebuild_cache().unwrap();
    let old = backend.cache().source_head_sha().unwrap().unwrap();
    drop(backend);
    let amend = crate::test_git::git_command()
        .current_dir(store)
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@localhost",
            "commit",
            "--amend",
            "--allow-empty",
            "-qm",
            "new root",
        ])
        .output()
        .unwrap();
    assert!(amend.status.success(), "{amend:?}");
    let ancestor = crate::test_git::git_command()
        .current_dir(store)
        .args(["merge-base", "--is-ancestor", &old, "HEAD"])
        .status()
        .unwrap();
    assert_eq!(ancestor.code(), Some(1));
    cache
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3076_notice_uses_only_flags_for_conditioned_jobs() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let idle = "queue.project_work_idle == true";
    bug_3076_project(
        root,
        &[
            ("advisor-idle", "advisor", idle),
            ("operator-idle", "operator", idle),
            ("advisor-plain", "advisor", ""),
            ("operator-plain", "operator", ""),
        ],
    );
    let store = store_root(root);
    let cache = bug_3076_move_history(&store);
    let before = std::fs::read(&cache).unwrap();
    let mut opened = bug_3076_watch_opens(&cache);
    let due = |seat| awaiting_seat_jobs(root, Some(seat), false, Reader::Notice);
    let jobs = due("advisor");
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].name, "advisor-plain");
    assert_eq!(jobs[1].name, "operator-plain");
    let operator = due("operator");
    assert_eq!(operator.len(), 1);
    assert_eq!(operator[0].name, "operator-plain");
    assert!(!opened(), "notice opened a second backend");
    assert_eq!(std::fs::read(&cache).unwrap(), before);

    let listed = bug_3076_cli(root, &["due", "--seat", "advisor"]);
    assert!(listed.contains("advisor-idle"), "{listed}");
    let backend = crate::queue_cmd::advance_backend(&store).unwrap();
    tick_with_backend_for_test(root, Utc::now(), Some(&backend), &|_| unreachable!()).unwrap();
    let jobs = due("advisor");
    for name in ["advisor-idle", "operator-idle"] {
        assert!(
            jobs.iter()
                .any(|job| job.name == name && job.due_since.is_some()),
            "{jobs:?}"
        );
    }
    assert!(due("operator")
        .iter()
        .any(|job| job.name == "operator-idle"));
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3076_notice_skips_missing_objects() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(
        root,
        &[
            ("escalation", "advisor", "escalations.open > 0"),
            ("ready", "operator", "queue.drain_mode_ready > 0"),
        ],
    );
    let store = store_root(root);
    let git = crate::test_env::home_fixture_backend(&store).unwrap();
    let mut escalation = aida_core::Requirement::new("escalation".into(), "body".into());
    escalation.status = aida_core::RequirementStatus::NeedsAttention;
    let escalation = git.add_requirement(escalation).unwrap();
    let mut queued = aida_core::Requirement::new("queued".into(), "body".into());
    queued.status = aida_core::RequirementStatus::Approved;
    queued.execution_mode = Some(aida_core::ExecutionMode::Drain);
    let queued = git.add_requirement(queued).unwrap();
    // trace:BUG-3081 | ai:codex
    bug_3081_queue(root, &queued.id.to_string(), "implementer", None);
    let backend = crate::queue_cmd::advance_backend(&store).unwrap();
    backend.rebuild_cache().unwrap();
    for req in [escalation, queued] {
        let path =
            aida_core::object_store::relative_object_path(req.spec_id.as_ref().unwrap()).unwrap();
        std::fs::remove_file(store.join(path)).unwrap();
    }
    let mut scanned = bug_3076_watch_opens(&store.join("objects"));
    assert!(awaiting_seat_jobs(root, Some("advisor"), false, Reader::Notice).is_empty());
    assert!(!scanned(), "notice scanned objects");
    for field in [Field::EscalationsOpen, Field::QueueDrainModeReady] {
        collect_snapshot(root, &BTreeSet::from([field]), Some(&backend));
        assert!(scanned(), "positive control for {field:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3076_notice_labels_stale_rows_and_delivers_mail() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(
        root,
        &[("idle", "advisor", "queue.project_work_idle == true")],
    );
    let store = store_root(root);
    let objects = store.join("objects");
    std::fs::create_dir_all(&objects).unwrap();
    let message =
        crate::mailbox_view::tests::mail("unread", "advisor", Utc::now().timestamp_millis(), false);
    crate::mailbox_store::write_message(root, &message).unwrap();
    let cache = bug_3076_move_history(&store);
    let _refresh = crate::stale_cache_fixture::hold_foreign_refresh(&cache);
    let mut scanned = bug_3076_watch_opens(&objects);
    let out = bug_3076_command(root, &["awaiting", "--notice"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let line = String::from_utf8(out.stdout).unwrap();
    assert!(line.contains("1 mail"), "{line:?}");
    assert!(!line.contains("due job"), "{line:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr
            .lines()
            .any(|note| note.starts_with("note: showing results cached at ")
                && note.ends_with(
                    "; the cache is refreshing. Re-run in a few seconds for current data."
                )),
        "{stderr:?}"
    );
    assert!(!scanned(), "notice scanned objects");

    let pinned = CachedGitBackend::with_inner_stale_snapshot(
        aida_core::GitBackend::new(&store).unwrap(),
        &cache,
    )
    .unwrap();
    let ctx = crate::status_sections::UserStatusContext {
        session: None,
        role: Some("advisor".into()),
        branch: None,
        pr: None,
        queue_head: Vec::new(),
        queue_total: 0,
        agents: Vec::new(),
    };
    let report = crate::status_awaiting::collect_awaiting_report_inner(
        root,
        &pinned,
        &ctx,
        true,
        true,
        crate::status_awaiting::AwaitingView::Meter,
    );
    let meter = crate::statusbar_cmd::you_channels(&report);
    assert!(!meter.iter().any(|(_, label)| label == "cron"), "{meter:?}");
    assert!(!scanned(), "status meter scanned objects");
}

#[test]
fn bug_3076_notice_cold_start_delivers_escalation_and_finding() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    let store = store_root(root);
    let backend = crate::test_env::home_fixture_backend(&store).unwrap();
    let mut escalation = aida_core::Requirement::new("escalation".into(), "body".into());
    escalation.status = aida_core::RequirementStatus::NeedsAttention;
    assert!(escalation.failure_reason.is_none());
    backend.add_requirement(escalation).unwrap();
    let mut finding = aida_core::Requirement::new("finding".into(), "body".into());
    finding.req_type = aida_core::RequirementType::Task;
    finding.status = aida_core::RequirementStatus::Draft;
    finding.tags.insert("from-review:PR-1".into());
    backend.add_requirement(finding).unwrap();
    git(&store, &["diff", "--exit-code", "HEAD", "--", "objects"]);
    assert!(!CachedGitBackend::default_cache_path(&store).exists());
    let out = bug_3076_command(root, &["awaiting", "--notice"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let line = String::from_utf8(out.stdout).unwrap();
    assert!(line.contains("1 escalation"), "{line:?}");
    assert!(line.contains("1 finding"), "{line:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3076_notice_skips_session_scan_and_preserves_flag() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = store_root(root);
    bug_3076_project(
        root,
        &[("sessions", "advisor", "sessions.finished_unreaped > 0")],
    );
    let backend = crate::queue_cmd::advance_backend(&store).unwrap();
    let mut opened = bug_3076_watch_opens(backend.cache().path());
    let due = || awaiting_seat_jobs(root, Some("advisor"), false, Reader::Notice);
    assert!(due().is_empty());
    assert!(!opened(), "session scan opened a backend");
    let mut job = seat_task("sessions", &["advisor"], Some("1h"), &[]);
    job.while_ = Some(schedule_predicate::parse("sessions.finished_unreaped > 0").unwrap());
    tick_core(
        root,
        config(vec![job]),
        &mut ScheduleState::default(),
        at(12),
        false,
        |_, _| unreachable!(),
        |_| Snapshot {
            sessions_finished_unreaped: 1,
            ..Default::default()
        },
        &[],
    )
    .unwrap();
    assert_eq!(due()[0].name, "sessions");
    assert!(!opened());
    crate::session_reap::scan_reapable(root);
    assert!(opened(), "positive control: session scan opens the cache");
}

// trace:BUG-3076 | ai:codex
#[test]
fn bug_3076_listings_skip_reviewer_forge_until_tick() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path();
    let project = bin.join("project");
    let root = project.as_path();
    std::fs::create_dir(root).unwrap();
    let condition = "sessions.finished_unreaped > 0";
    bug_3076_project(root, &[("reap-review", "advisor", condition)]);
    let config = root.join(aida_core::adoption_projection::CONFIG);
    let body = std::fs::read_to_string(config).unwrap();
    crate::test_env::write_project_config_fixture(
        root,
        &format!("[forge]\nprovider = \"github\"\n{body}"),
    );
    git(root, &["clone", "-q", "--bare", ".", "../remote"]);
    git(root, &["remote", "add", "origin", "../remote"]);
    let review = bin.join("review");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "review/pr-42",
            review.to_str().unwrap(),
        ],
    );
    let head = crate::test_git::submodule::git(&review, &["rev-parse", "HEAD"]);
    let mut child = ProcessCommand::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let lease = crate::lease_path(root, "01a15ac30042");
    std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
    std::fs::write(
        lease,
        toml::to_string(&serde_json::json!({
            "id": "01a15ac30042",
            "slug": "pr-42",
            "scope": "PR-42",
            "owner": "fixture",
            "branch": "review/pr-42",
            "role": "reviewer",
            "review_verb": true,
            "worktree_path": review,
            "pr_head_sha": head,
            "started_at": Utc::now(),
            "hostname": crate::coordination::hostname(),
            "pid_namespace": crate::agent_registry::current_pid_namespace(),
            "creator_pid": pid,
        }))
        .unwrap(),
    )
    .unwrap();

    let log = bin.join("calls");
    crate::test_exec::write_executable(
        &bin.join("gh"),
        format!(
            r#"#!/bin/sh
printf 'gh %s\n' "$*" >> "$CALLS"
if [ "$1 $2 $3" = 'pr view 42' ]; then
    echo '{{"state":"MERGED","headRefOid":"{head}","baseRefName":"main","headRefName":"feature"}}'
else
    echo '[]'
fi
"#
        ),
    );
    crate::test_exec::write_executable(
        &bin.join("git"),
        r#"#!/bin/sh
case " $* " in
    *" fetch "*) printf 'git %s\n' "$*" >> "$CALLS" ;;
esac
exec /usr/bin/git "$@"
"#,
    );
    let run = |args: &[&str]| {
        std::fs::write(&log, "").unwrap();
        let out = bug_3076_command(root, args)
            .env("AIDA_OUTPUT_FORMAT", "human")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("CALLS", &log)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        let calls = std::fs::read_to_string(&log).unwrap();
        (String::from_utf8(out.stdout).unwrap(), calls)
    };
    let listings: &[&[&str]] = &[
        &["awaiting", "--no-ci"],
        &["awaiting"],
        &["schedule", "due", "--seat", "advisor"],
        &["schedule", "status"],
        &["status", "--no-ci"],
        &["status", "--awaiting", "--no-ci"],
    ];
    for flagged in [false, true] {
        if flagged {
            let (tick, calls) = run(&["schedule", "tick"]);
            assert!(calls.contains("gh pr view 42 "), "{calls}");
            assert!(calls.contains(" fetch "), "{calls}");
            assert!(tick.contains("reap-review due"), "{tick}");
        }
        for &args in listings {
            let (out, calls) = run(args);
            assert!(
                !calls.contains("gh pr view 42 ") && !calls.contains(" fetch "),
                "{args:?}: {calls}"
            );
            match args {
                ["status", "--no-ci"] => (),
                ["schedule", "status"] => {
                    let row = out
                        .lines()
                        .find(|line| line.starts_with("reap-review"))
                        .unwrap();
                    assert!(
                        row.contains(if flagged { "due" } else { "pending" }),
                        "{out}"
                    );
                    if !flagged {
                        let reason = "counted only on a timer tick; the job shows here once the tick has set it due";
                        assert!(out.contains(reason), "{out}");
                    }
                }
                _ => assert_eq!(out.contains("reap-review"), flagged, "{args:?}: {out}"),
            }
        }
    }
}

#[test]
fn bug_3076_listing_short_circuits_finished_sessions() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(
        root,
        &[(
            "free-drain",
            "advisor",
            "drain.lock_free == true || sessions.finished_unreaped > 0",
        )],
    );
    let due = due_seat_jobs(root, Some("advisor"));
    assert_eq!(due[0].name, "free-drain");
}

#[test]
fn bug_3076_failed_reads_are_unknown() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    let store = store_root(root);
    let backend = crate::queue_cmd::advance_backend(&store).unwrap();
    let user = aida_core::db::resolve_queue_user(&store, &crate::current_user_id(None));
    let queues = store.join("registry/queues");
    std::fs::create_dir_all(&queues).unwrap();
    std::fs::write(queues.join(format!("{user}.yaml")), "broken queue").unwrap();
    // Schema drift is repaired on read. A malformed row fails the query itself.
    let mut req = aida_core::Requirement::new("draft".into(), "body".into());
    req.status = aida_core::RequirementStatus::Draft;
    backend.cache().upsert_requirement(&req).unwrap();
    let db = rusqlite::Connection::open(backend.cache().path()).unwrap();
    assert_eq!(
        db.execute("UPDATE requirements_cache SET id = 'invalid-uuid'", [])
            .unwrap(),
        1
    );
    let fields = BTreeSet::from([
        Field::ProjectWorkIdle,
        Field::FindingsOpen,
        Field::EscalationsOpen,
        Field::QueueDrainModeReady,
    ]);
    let snap = collect_snapshot(root, &fields, Some(&backend));
    for field in fields {
        assert!(snap.unknown.contains_key(&field), "{field:?}: {snap:?}");
    }
}

// trace:BUG-3081 | ai:codex
fn bug_3081_spec(
    root: &Path,
    status: aida_core::RequirementStatus,
    mode: aida_core::ExecutionMode,
) -> String {
    let backend = crate::test_env::home_fixture_backend(&store_root(root)).unwrap();
    let mut req = aida_core::Requirement::new("Build a shelf".into(), "Work".into());
    req.status = status;
    req.execution_mode = Some(mode);
    backend.add_requirement(req).unwrap().id.to_string()
}

fn bug_3081_queue(root: &Path, id: &str, route: &str, user: Option<&str>) {
    let grant =
        crate::gate::seat_authority::test_support::mint_grant_for(root, "fixture", "advisor", &[]);
    let mut cmd = bug_3076_command(root, &["queue", "add", id, "--for", route]);
    cmd.env("AIDA_SESSION_GRANT", grant)
        .env("AIDA_USER", "fixture");
    if let Some(user) = user {
        cmd.args(["--user", user]);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn bug_3081_ready(root: &Path) -> i64 {
    let snap = local_snapshot(root, &BTreeSet::from([Field::QueueDrainModeReady]), None);
    assert!(snap.unknown.is_empty(), "{snap:?}");
    snap.queue_drain_mode_ready
}

#[test]
fn bug_3081_ready_across_queues_once() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use aida_core::{ExecutionMode::*, RequirementStatus::*};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    assert_eq!(bug_3081_ready(root), 0);
    for (status, mode, route) in [
        (InProgress, Drain, "implementer"),
        (Approved, Drive, "implementer"),
        (Approved, Drain, "reviewer"),
        (Approved, Drain, "person"),
    ] {
        bug_3081_queue(root, &bug_3081_spec(root, status, mode), route, None);
        assert_eq!(bug_3081_ready(root), 0, "{route}");
    }
    let id = bug_3081_spec(root, Approved, Drain);
    bug_3081_queue(root, &id, "implementer", None);
    assert_eq!(bug_3081_ready(root), 1);
    bug_3081_queue(root, &id, "any", Some("peer"));
    assert_eq!(bug_3081_ready(root), 1);
    let _user = crate::test_env::EnvVarGuard::set("AIDA_USER", "peer");
    let depth = || collect_snapshot(root, &BTreeSet::from([Field::QueueDepth]), None).queue_depth;
    assert_eq!(depth(), 1);
    bug_3081_queue(
        root,
        &bug_3081_spec(root, Planned, Drain),
        "any",
        Some("peer"),
    );
    assert_eq!(bug_3081_ready(root), 2);
    assert_eq!(depth(), 2);
}

#[test]
fn bug_3081_thousand_rows_tick() {
    if let Some(child) = crate::test_env::run_path_isolated_test_output() {
        eprint!("{}", String::from_utf8_lossy(&child.stderr));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[("ready", "advisor", "queue.drain_mode_ready == 1")]);
    let id = bug_3081_spec(
        root,
        aida_core::RequirementStatus::Approved,
        aida_core::ExecutionMode::Drain,
    );
    let queues = store_root(root).join("registry/queues");
    std::fs::create_dir_all(&queues).unwrap();
    let row = format!("- user_id: peer\n  added_by: peer\n  requirement_id: {id}\n  position: 0\n  added_at: 2026-09-11T12:00:00Z\n");
    std::fs::write(queues.join("peer.yaml"), row.repeat(1000)).unwrap();
    let backend = crate::queue_cmd::advance_backend(&store_root(root)).unwrap();
    let start = std::time::Instant::now();
    tick_with_backend_for_test(root, at(12), Some(&backend), &|_| unreachable!()).unwrap();
    eprintln!("BUG-3081 1000 rows tick: {:?}", start.elapsed());
    assert_eq!(
        schedule_ledger::load(&store_root(root), "ready")
            .unwrap()
            .due_since,
        Some(at(12))
    );
}

#[test]
fn bug_3081_broken_queue_and_cache_block_ready() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[("ready", "advisor", "queue.drain_mode_ready > 0")]);
    let id = bug_3081_spec(
        root,
        aida_core::RequirementStatus::Approved,
        aida_core::ExecutionMode::Drain,
    );
    bug_3081_queue(root, &id, "implementer", None);
    assert_eq!(bug_3081_ready(root), 1);
    let store = store_root(root);
    let broken = store.join("registry/queues/broken.yaml");
    let backend = crate::queue_cmd::advance_backend(&store).unwrap();
    for content in ["", "{}", "[", "[{}]"] {
        std::fs::write(&broken, content).unwrap();
        let lines =
            tick_with_backend_for_test(root, at(12), Some(&backend), &|_| unreachable!()).unwrap();
        assert!(
            lines
                .iter()
                .any(|s| s.contains("queue.drain_mode_ready:") && s.contains("broken.yaml")),
            "{lines:?}"
        );
        assert!(due_seat_jobs(root, Some("advisor")).is_empty());
        let status = bug_3076_cli(root, &["status", "--json"]);
        assert!(
            status.contains("cannot be evaluated: queue.drain_mode_ready:")
                && status.contains("broken.yaml"),
            "{status}"
        );
    }
    std::fs::remove_file(&broken).unwrap();
    std::fs::create_dir(&broken).unwrap();
    let snap = collect_snapshot(
        root,
        &BTreeSet::from([Field::QueueDrainModeReady]),
        Some(&backend),
    );
    assert!(snap.unknown[&Field::QueueDrainModeReady].contains("broken.yaml"));
    std::fs::remove_dir(&broken).unwrap();
    let fallback = bug_3080_block_cache(root, backend);
    let _guard = crate::test_env::EnvVarGuard::set("AIDA_CACHE_FALLBACK_DIR", &fallback);
    let snap = local_snapshot(root, &BTreeSet::from([Field::QueueDrainModeReady]), None);
    assert!(
        snap.unknown[&Field::QueueDrainModeReady].contains("cache.db"),
        "{snap:?}"
    );
    assert!(due_seat_jobs(root, Some("advisor")).is_empty());
    let out = bug_3076_command(root, &["schedule", "status", "--json"])
        .env("AIDA_CACHE_FALLBACK_DIR", &fallback)
        .output()
        .unwrap();
    let status = String::from_utf8(out.stdout).unwrap();
    assert!(
        status.contains("cannot be evaluated: queue.drain_mode_ready:")
            && status.contains("cache.db"),
        "{status}"
    );
}

// trace:BUG-3080 | ai:codex
fn bug_3080_block_cache(root: &Path, backend: CachedGitBackend) -> std::path::PathBuf {
    let cache = backend.cache().path().to_owned();
    drop(backend);
    std::fs::remove_file(&cache).unwrap();
    std::fs::create_dir(&cache).unwrap();
    let fallback = root.join("blocked");
    std::fs::write(&fallback, "file").unwrap();
    fallback
}

// trace:BUG-3080 | ai:codex
fn bug_3080_stdout(root: &Path, args: &[&str]) -> String {
    let out = bug_3076_command(root, args).output().unwrap();
    assert!(out.status.success(), "{args:?} {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn bug_3080_finding(root: &Path) {
    let backend = crate::test_env::home_fixture_backend(&store_root(root)).unwrap();
    let mut finding = aida_core::Requirement::new("finding".into(), "body".into());
    finding.req_type = aida_core::RequirementType::Task;
    finding.status = aida_core::RequirementStatus::Draft;
    finding.tags.insert("from-review:PR-1".into());
    backend.add_requirement(finding).unwrap();
}

#[test]
fn bug_3080_statusbar_without_store_or_cache() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let plain = || bug_3080_stdout(root, &["statusbar", "--plain"]);
    let quiet = "aida · q:0 · live:0\n";
    assert_eq!(
        plain(),
        "aida · q:0 · live:0 · ⚠ mail: view partial — some mail may be missing\n"
    );
    bug_3076_project(root, &[]);
    bug_3080_finding(root);
    let store = store_root(root);
    let cache = CachedGitBackend::default_cache_path(&store);
    assert_eq!(plain(), quiet);
    assert!(!cache.exists());
    let backend = crate::queue_cmd::advance_backend(&store).unwrap();
    let _fallback = bug_3080_block_cache(root, backend);
    assert_eq!(plain(), quiet);
}

// trace:BUG-3080 | ai:codex
#[cfg(target_os = "linux")]
fn bug_3080_meter_without_object_opens(root: &Path) -> String {
    let objects = store_root(root).join("objects");
    let paths = aida_core::object_store::list_objects(&objects).unwrap();
    let mut opened = vec![bug_3076_watch_opens(&objects)];
    for (_, path) in paths {
        opened.push(bug_3076_watch_opens(&path));
    }
    let meter = bug_3080_stdout(root, &["statusbar", "--plain"]);
    assert!(
        !opened.iter_mut().any(|watch| watch()),
        "statusbar opened objects"
    );
    meter
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3080_statusbar_stale_snapshot_skips_objects() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    let store = store_root(root);
    bug_3080_finding(root);
    bug_3076_move_history(&store);
    bug_3080_finding(root);
    assert_eq!(
        bug_3080_meter_without_object_opens(root),
        "aida · q:0 · live:0 · you:1 (1 finding)\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3080_missing_escalation_counts_without_scanning() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    let store = store_root(root);
    let backend = crate::test_env::home_fixture_backend(&store).unwrap();
    let mut req = aida_core::Requirement::new("escalation".into(), "body".into());
    req.status = aida_core::RequirementStatus::NeedsAttention;
    let req = backend.add_requirement(req).unwrap();
    bug_3080_finding(root);
    bug_3076_move_history(&store);
    let path =
        aida_core::object_store::relative_object_path(req.spec_id.as_deref().unwrap()).unwrap();
    std::fs::remove_file(store.join(path)).unwrap();
    let meter = bug_3080_meter_without_object_opens(root);
    assert!(
        meter.contains("you:2") && meter.contains("1 punt") && meter.contains("1 finding"),
        "{meter}"
    );
}

#[cfg(target_os = "linux")]
fn bug_3080_lease(root: &Path, spec: &str, pid: u32, driver: Option<String>) {
    let worktree = root.join("lane");
    if !worktree.exists() {
        git(
            root,
            &["worktree", "add", "-q", "-b", "feature", "lane", "main"],
        );
    }
    write_role_lease(root, &worktree, "implementer");
    let path = crate::lease_path(root, "lease-impl");
    let mut lease = crate::leases::list_leases(root).pop().unwrap();
    lease.scope = spec.to_owned();
    lease.branch = "feature".into();
    lease.started_at = Utc::now();
    lease.active_pid = Some(pid);
    lease.active_pid_start_time = aida_core::liveness::process_start_identity(pid);
    lease.driver = driver;
    std::fs::write(path, toml::to_string_pretty(&lease).unwrap()).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3080_statusbar_preserves_integration_standing() {
    use aida_core::driver_registry::{self, DriverKind, Registration};
    use aida_core::RequirementStatus::{Completed, Done, InProgress};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    let pid = std::process::id();
    let relay = driver_registry::register(
        root,
        Registration {
            kind: DriverKind::Relay,
            id: "batch".into(),
            pid,
            selector: None,
            seat: None,
            handoff: None,
            ttl_secs: None,
        },
        aida_core::liveness::process_start_identity(pid),
        Utc::now(),
    )
    .unwrap();
    let backend = crate::test_env::home_fixture_backend(&store_root(root)).unwrap();
    for (status, branch, owner, live) in [
        (InProgress, "integration", i32::MAX as u32, false),
        (Done, "feature", i32::MAX as u32, false),
        (Completed, "feature", i32::MAX as u32, false),
        (InProgress, "integration", pid, true),
    ] {
        let mut req = aida_core::Requirement::new("work".into(), "body".into());
        req.status = status;
        let req = backend.add_requirement(req).unwrap();
        let spec = req.agreed_id.as_ref().or(req.spec_id.as_ref()).unwrap();
        bug_3080_lease(root, spec, owner, Some(relay.label()));
        let verdict = crate::gate::review_verdict::verdict_path(root, spec);
        std::fs::create_dir_all(verdict.parent().unwrap()).unwrap();
        std::fs::write(
            verdict,
            serde_json::json!({"verdict":"approve","reviewed_branch":branch}).to_string(),
        )
        .unwrap();
        bug_3080_stdout(root, &["cache", "rebuild"]);
        let ps: serde_json::Value =
            serde_json::from_str(&bug_3080_stdout(root, &["ps", "--json"])).unwrap();
        let row = &ps["sessions"][0];
        assert_eq!(row["live"], live, "{ps}");
        if !live {
            assert_eq!(row["dispatch_state"], "awaiting-integration", "{ps}");
        }
        let meter = bug_3080_meter_without_object_opens(root);
        let expected = if live { "live:1" } else { "live:0 · STALE:1" };
        assert!(meter.contains(expected), "{:?} {ps} {meter}", req.status);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3080_blocked_seat_only_in_notice() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    bug_3080_finding(root);
    let cache = bug_3076_move_history(&store_root(root));
    let db = rusqlite::Connection::open(cache).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE cache_meta SET value = '1' WHERE key = 'schema_version'",
            []
        )
        .unwrap(),
        1
    );
    drop(db);
    bug_3080_lease(root, "TASK-9999", std::process::id(), None);
    let manifest = crate::session_manifest::SessionManifest {
        session_id: "lease-impl".into(),
        planned_at: Utc::now(),
        plan_source: "test".into(),
        claude_session_id: Some("blocked-session".into()),
        batch_name: None,
        agent_name: None,
        plan: None,
        seat: None,
        items: Vec::new(),
    };
    crate::session_manifest::save(
        &crate::session_manifest::manifest_path(root, "lease-impl"),
        &manifest,
    )
    .unwrap();
    crate::pending_approval::write_marker(root, "blocked-session", Some("Bash"), None, Utc::now())
        .unwrap();
    assert_eq!(
        bug_3080_meter_without_object_opens(root),
        "aida · q:0 · live:1 · you:1 (1 finding)\n"
    );
    let notice = bug_3080_stdout(root, &["awaiting", "--notice"]);
    assert!(notice.contains("1 BLOCKED seat"), "{notice}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3080_statusbar_loop_sees_another_commands_refresh() {
    use std::io::{BufRead, BufReader};
    use std::os::fd::AsRawFd;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    struct StopChild(Child);
    impl Drop for StopChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3076_project(root, &[]);
    bug_3080_finding(root);
    bug_3080_stdout(root, &["cache", "rebuild"]);
    let mut child = StopChild(
        bug_3076_command(root, &["statusbar", "--interval", "2"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(child.0.stdout.take().unwrap());
    let mut title = |deadline: Instant| {
        let mut fd = libc::pollfd {
            fd: stdout.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut line = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for title");
            if stdout.buffer().is_empty() {
                assert_eq!(
                    unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32) },
                    1,
                    "timed out waiting for title"
                );
            }
            let bytes = stdout.fill_buf().unwrap();
            assert!(!bytes.is_empty(), "statusbar exited");
            let count = bytes
                .iter()
                .position(|b| *b == 7)
                .map_or(bytes.len(), |i| i + 1);
            line.extend_from_slice(&bytes[..count]);
            stdout.consume(count);
            if line.last() == Some(&7) {
                return String::from_utf8(line).unwrap();
            }
        }
    };
    let deadline = || Instant::now() + Duration::from_secs(60);
    let old = "\x1b]2;aida · q:0 · live:0 · you:1 (1 finding)\x07";
    let fresh = "\x1b]2;aida · q:0 · live:0 · you:2 (2 findings)\x07";
    assert_eq!(title(deadline()), old);
    bug_3080_finding(root);
    assert_eq!(title(deadline()), old);
    bug_3080_stdout(root, &["cache", "rebuild"]);
    let until = deadline();
    loop {
        let observed = title(until);
        if observed == fresh {
            break;
        }
        assert_eq!(observed, old);
    }
}

fn bug_3080_ready_project(root: &Path) {
    bug_3076_project(root, &[("ready", "advisor", "queue.drain_mode_ready > 0")]);
    let id = bug_3081_spec(
        root,
        aida_core::RequirementStatus::Approved,
        aida_core::ExecutionMode::Drain,
    );
    bug_3081_queue(root, &id, "implementer", None);
}

#[test]
fn bug_3080_schedule_listings_succeed_with_reason() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3080_ready_project(root);
    let backend = crate::queue_cmd::advance_backend(&store_root(root)).unwrap();
    let fallback = bug_3080_block_cache(root, backend);
    for sub in ["status", "list"] {
        let out = bug_3076_command(root, &["schedule", sub, "--json"])
            .env("AIDA_CACHE_FALLBACK_DIR", &fallback)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{sub} {out:?}");
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "ready");
        let note = rows[0]["note"].as_str().unwrap();
        assert!(
            note.contains("cannot be evaluated: queue.drain_mode_ready:")
                && note.contains("cache.db"),
            "{note}"
        );
    }
}

#[test]
fn bug_3080_schedule_tick_refuses_broken_cache() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3080_ready_project(root);
    let backend = crate::queue_cmd::advance_backend(&store_root(root)).unwrap();
    let fallback = bug_3080_block_cache(root, backend);
    let out = bug_3076_command(root, &["schedule", "tick"])
        .env("AIDA_CACHE_FALLBACK_DIR", &fallback)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("cache.db"),
        "{out:?}"
    );
}

#[test]
fn bug_3080_good_cache_output() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    bug_3080_ready_project(root);
    bug_3080_finding(root);
    bug_3080_stdout(root, &["cache", "rebuild"]);
    let meter = bug_3080_stdout(root, &["statusbar", "--plain"]);
    assert_eq!(meter, "aida · q:0 · live:0 · you:1 (1 finding)\n");
    let status = bug_3080_stdout(root, &["schedule", "status", "--json"]);
    let list = bug_3080_stdout(root, &["schedule", "list", "--json"]);
    assert_eq!(status, list);
    assert!(status.contains("\"status\": \"due\""), "{status}");
}

#[test]
fn bug_3081_missing_and_unreadable_meters() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let jobs = [
        ("depth", "advisor", "queue.depth == 0"),
        ("unread", "advisor", "mail.unread == 0"),
        ("age", "advisor", "mail.oldest_unread_age == 0"),
    ];
    bug_3076_project(root, &jobs);
    let store = store_root(root);
    let queues = store.join("registry/queues");
    std::fs::create_dir_all(&queues).unwrap();
    let own = queues.join("fixture.yaml");
    let _user = crate::test_env::EnvVarGuard::set("AIDA_USER", "fixture");
    let fields = BTreeSet::from([
        Field::QueueDepth,
        Field::MailUnread,
        Field::MailOldestUnreadAge,
    ]);
    let snap = collect_snapshot(root, &fields, None);
    assert!(snap.unknown.is_empty(), "{snap:?}");
    assert_eq!(
        (
            snap.queue_depth,
            snap.mail_unread,
            snap.mail_oldest_unread_age_secs
        ),
        (0, 0, 0)
    );
    assert_eq!(due_seat_jobs(root, Some("advisor")).len(), 3);
    std::fs::write(&own, "[broken").unwrap();
    for dir in [
        crate::mailbox_store::mailbox_dir(root),
        crate::mailbox_store::canonical_dir(&store),
    ] {
        std::fs::write(&dir, "file").unwrap();
        let lines = tick_project_registry_for_test(root, at(12), &|_| unreachable!()).unwrap();
        assert!(due_seat_jobs(root, Some("advisor")).is_empty());
        let status = bug_3076_cli(root, &["status", "--json"]);
        let list = bug_3076_cli(root, &["list", "--json"]);
        for (name, _, cond) in jobs {
            let path = if name == "depth" { &own } else { &dir };
            let field = cond.split_whitespace().next().unwrap();
            let reason = format!("{field}:");
            assert!(
                lines
                    .iter()
                    .any(|s| s.contains(&reason) && s.contains(path.to_str().unwrap())),
                "{lines:?}"
            );
            for listing in [&status, &list] {
                let rows: serde_json::Value = serde_json::from_str(listing).unwrap();
                let row = rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["name"] == name)
                    .unwrap();
                assert_eq!(row["status"], "pending");
                let note = row["note"].as_str().unwrap();
                assert!(
                    note.contains(&reason) && note.contains(path.to_str().unwrap()),
                    "{note}"
                );
            }
        }
        std::fs::remove_file(dir).unwrap();
    }
}

// trace:BUG-3081 | ai:claude
#[test]
fn bug_3081_depth_reads_the_queue_the_backend_reads() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (user, file) in [
        ("fixture", "fixture.yaml"),
        ("role:implementer", "role%3Aimplementer.yaml"),
    ] {
        let _user = crate::test_env::EnvVarGuard::set("AIDA_USER", user);
        for (rows, content) in [(Some(0), " \n\n"), (Some(1), ""), (None, "[broken")] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let expected = rows.unwrap_or(0);
            let jobs = [(
                "depth",
                "advisor",
                format!("queue.depth == {expected}").leak() as &str,
            )];
            bug_3076_project(root, &jobs);
            let store = store_root(root);
            let path = store.join("registry/queues").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if rows == Some(1) {
                let id = bug_3081_spec(
                    root,
                    aida_core::RequirementStatus::Approved,
                    aida_core::ExecutionMode::Drain,
                );
                bug_3081_queue(root, &id, "implementer", Some(user));
                assert!(path.exists(), "{user}: the queue lies in {file}");
            } else {
                std::fs::write(&path, content).unwrap();
            }
            let listing = |what: &str| {
                let out = bug_3076_command(root, &["schedule", what, "--json"])
                    .env("AIDA_USER", user)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                let row = rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["name"] == "depth");
                row.unwrap().clone()
            };
            let listings = [listing("status"), listing("list")];
            let backend = crate::queue_cmd::advance_backend(&store).unwrap();
            let lines =
                tick_with_backend_for_test(root, at(12), Some(&backend), &|_| unreachable!())
                    .unwrap();
            let due = schedule_ledger::load(&store, "depth").and_then(|l| l.due_since);
            let what = format!("{user} {rows:?} {lines:?} {listings:?}");
            assert_eq!(due.is_some(), rows.is_some(), "{what}");
            let named = |s: &str| s.contains("queue.depth:") && s.contains(file);
            assert_eq!(lines.iter().any(|l| named(l)), rows.is_none(), "{what}");
            for row in &listings {
                let note = row["note"].as_str().unwrap_or_default();
                assert_eq!(named(note), rows.is_none(), "{what}");
            }
        }
    }
}

#[test]
fn bug_3081_init_product_wakes_only_with_ready_work() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    crate::test_git::commit_fixture(root);
    let out = bug_3076_command(root, &["init", "--no-skills", "--no-hooks"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let job = "product-wave-relaunch";
    let mut registry = load_registry(root).unwrap().unwrap();
    registry.tasks.retain(|task| task.name == job);
    assert_eq!(registry.tasks.len(), 1);
    assert_eq!(registry.tasks[0].interval, Some(Duration::minutes(5)));
    let store = store_root(root);
    let mut state = ScheduleState::default();
    let start = at(12);
    let mut check = |minutes, expected: bool| {
        let now = start + Duration::minutes(minutes);
        tick_core(
            root,
            registry.clone(),
            &mut state,
            now,
            false,
            |_, _| unreachable!(),
            |fields| local_snapshot(root, fields, None),
            &[],
        )
        .unwrap();
        let flag = schedule_ledger::load(&store, job).and_then(|l| l.due_since);
        assert_eq!(flag, expected.then_some(now), "minute {minutes}");
        assert_eq!(
            events::read_all(root)
                .iter()
                .filter(
                    |e| matches!(&e.kind, EventKind::CronJobFired { job: name, .. } if name == job)
                )
                .count(),
            usize::from(expected),
            "minute {minutes}"
        );
        let out = bug_3076_command(root, &["watch", "--once", "--emit-wakes"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let wake = String::from_utf8(out.stdout).unwrap();
        assert_eq!(wake.matches(job).count(), usize::from(expected), "{wake}");
        // watch --once replays the entire log. Keep each interval's events separate.
        let log = events::events_path(root);
        if log.exists() {
            std::fs::rename(log, root.join(format!("events-{minutes}.jsonl"))).unwrap();
        }
        if expected {
            schedule_ledger::write_cas(&store, job, |l| {
                l.due_since = None;
                l.due_reason = None;
                l.last_run = Some(now);
            })
            .unwrap();
        }
    };
    for minute in [0, 5, 10] {
        check(minute, false);
    }
    let id = bug_3081_spec(
        root,
        aida_core::RequirementStatus::Approved,
        aida_core::ExecutionMode::Drain,
    );
    bug_3081_queue(root, &id, "implementer", None);
    check(15, true);
    check(16, false);
    check(20, true);
    let _lock = crate::drain_lock::acquire_drain_lock(root, "fixture").unwrap();
    check(25, false);
    check(30, false);
}

// trace:STORY-4652 | ai:codex
fn done_as(
    root: &Path,
    job: &str,
    note: Option<&str>,
    seat: Result<Option<&str>, &str>,
    headless: bool,
) -> Result<()> {
    super::done_as(root, job, note, seat, headless, Utc::now())
}

// trace:STORY-4652 | ai:codex
const REPEAT: &str = "repeat_after = ['1h','2h','4h','8h','1d']";

fn story_4652_config(root: &Path, option: &str) {
    story_4652_bind(root, "route-check", option);
}

fn story_4652_bind(root: &Path, watched: &str, option: &str) {
    let route = format!("on = ['CronJobFailed:{watched}']\n{option}");
    bug_3093_config(root, &[(watched, "every = '1d'"), ("route", &route)]);
}

fn story_4652_project(option: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    story_4652_config(dir.path(), option);
    story_4652_done(dir.path(), 0);
    dir
}

fn story_4652_tick(root: &Path, hour: i64, success: bool) -> JobLedger {
    let now = at(0) + Duration::hours(hour);
    let mut jobs = load_registry(root).unwrap().unwrap().tasks;
    jobs.remove(0);
    if success {
        jobs.insert(0, task("route-check", "1h", "queue gc"));
    }
    let mut failure = due_mail_tests::trip("route", &hour.to_string(), 0);
    failure.ts = now;
    let events = if success {
        &[][..]
    } else {
        std::slice::from_ref(&failure)
    };
    story_4652_scan(root, now, jobs, events)
}

fn story_4652_scan(
    root: &Path,
    now: DateTime<Utc>,
    jobs: Vec<Task>,
    events: &[Event],
) -> JobLedger {
    let mut state = load_state(root).unwrap();
    tick_core(
        root,
        config(jobs),
        &mut state,
        now,
        false,
        ok_exec(Rc::new(RefCell::new(Vec::new()))),
        |_| Snapshot {
            mail_unread: (now - at(0)).num_hours(),
            ..Default::default()
        },
        events,
    )
    .unwrap();
    schedule_ledger::load(&store_root(root), "route").unwrap()
}

fn story_4652_done(root: &Path, hour: i64) -> JobLedger {
    let now = at(0) + Duration::hours(hour);
    super::done_as(root, "route", None, Ok(Some("advisor")), false, now).unwrap();
    schedule_ledger::load(&store_root(root), "route").unwrap()
}

#[test]
fn story_4652_without_setting() {
    let dir = story_4652_project("");
    let root = dir.path();
    story_4652_tick(root, 1, false);
    story_4652_done(root, 1);
    let mark = story_4652_tick(root, 2, false);
    assert_eq!(mark.due_since, Some(at(2)));
    let yaml =
        std::fs::read_to_string(schedule_ledger::ledger_path(&store_root(root), "route")).unwrap();
    assert!(!yaml.contains("repeat:"));
    assert_eq!(yaml, serde_yaml::to_string(&mark).unwrap());
}

#[test]
fn story_4652_steps() {
    let dir = story_4652_project(REPEAT);
    let root = dir.path();
    let mut hour = 0;
    for (i, wait) in [1, 2, 4, 8, 24, 24].into_iter().enumerate() {
        hour += 1;
        assert!(story_4652_tick(root, hour, false).due_since.is_some());
        let pause = story_4652_done(root, hour).repeat.unwrap();
        assert_eq!(pause.step, i.min(4));
        assert_eq!(pause.until - pause.since, Duration::hours(wait));
        hour += wait;
    }
}

#[test]
fn story_4652_suppressed_failure() {
    let dir = story_4652_project(REPEAT);
    let root = dir.path();
    story_4652_tick(root, 1, false);
    let saved = story_4652_done(root, 1);
    assert_eq!(due_mail_tests::mail(root).len(), 1);
    let fired = events::read_all(root).len();
    assert_eq!(story_4652_tick(root, 2, false), saved);
    assert_eq!(events::read_all(root).len(), fired);
    assert_eq!(due_mail_tests::mail(root).len(), 1);
    assert_eq!(
        load_state(root).unwrap().tasks["route"].last_seen_event_ts,
        Some(at(2))
    );
    let mark = story_4652_tick(root, 3, false);
    assert_eq!(mark.due_since, Some(at(3)));
    assert_eq!(mark.due_failure.unwrap().trip_id, "3");
}

#[test]
fn story_4652_success_resets() {
    let dir = story_4652_project(REPEAT);
    let root = dir.path();
    for hour in [1, 3] {
        story_4652_tick(root, hour, false);
        story_4652_done(root, hour);
    }
    assert!(story_4652_tick(root, 4, true).repeat.is_none());
    assert!(story_4652_tick(root, 5, false).due_since.is_some());
    assert_eq!(story_4652_done(root, 5).repeat.unwrap().step, 0);
}

#[test]
fn story_4652_other_marks() {
    let dir = story_4652_project(&format!("{REPEAT}\nevery = '1h'\nwhen = 'mail.unread > 1'"));
    let root = dir.path();
    story_4652_tick(root, 1, false);
    let pause = story_4652_done(root, 1).repeat;
    let mark = story_4652_tick(root, 2, false);
    assert_eq!(mark.due_reason.as_deref(), Some("every 1h + when"));
    assert_eq!(story_4652_done(root, 2).repeat, pause);
    let mut alarm = bug_3093_failure("route", "on CronJobFired:route");
    alarm.repeat = pause;
    schedule_ledger::save(&store_root(root), &alarm).unwrap();
    assert!(scheduled_due(root, None, false, Reader::Full(None))
        .iter()
        .any(|j| j.reason == "on CronJobFired:route"));
}

#[test]
fn story_4652_bad_values() {
    for value in ["[]", "['0h']", "['1x']", "true", "[1]", "'1h'"] {
        let dir = story_4652_project(&format!("repeat_after = {value}"));
        let root = dir.path();
        let jobs = load_registry(root).unwrap().unwrap().tasks;
        assert!(jobs.iter().all(|t| t.enabled));
        let note = jobs[1].note.as_ref().unwrap();
        let value = value.replace('\'', "\"");
        assert!(note.contains("route") && note.contains(&value), "{note}");
        assert!(story_4652_tick(root, 1, false).due_since.is_some());
        assert!(story_4652_done(root, 1).repeat.is_none());
    }
    for job in ["command='queue gc'", "prompt='x'"] {
        let text = format!("[[schedule.jobs]]\nname='bad'\n{job}\non=['CronJobFailed']\n{REPEAT}");
        let task = &parse_project(&text).unwrap().unwrap().tasks[0];
        assert!(task.note.is_some() && task.repeat_after.is_empty());
    }
}

#[test]
fn story_4652_listings() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        print!("{}", String::from_utf8_lossy(&out.stdout));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    bug_3076_project(root, &[]);
    let line = story_4652_pause_line(root);
    for command in ["list", "status", "due"] {
        let plain = bug_3076_cli(root, &[command]);
        assert!(plain.contains(&line), "{plain}");
        let json = bug_3076_cli(root, &[command, "--json"]);
        assert!(
            json.contains("\"paused\"") && json.contains(&line),
            "{json}"
        );
    }
    bug_3093_config(root, &[("route", "every = '1h'")]);
    assert!(!bug_3076_cli(root, &["list", "--json"]).contains("paused"));
}

// trace:STORY-4652 | ai:codex
fn story_4652_pause_line(root: &Path) -> String {
    story_4652_config(root, "repeat_after = ['1h','5s','4h','8h','1d']");
    let now = Utc.with_ymd_and_hms(2099, 1, 1, 12, 0, 10).unwrap();
    let mut mark = bug_3093_failure("route", "on CronJobFailed:route-check");
    mark.due_failure.as_mut().unwrap().job = Some("route-check".into());
    mark.repeat = Some(schedule_ledger::Repeat {
        watched: "route-check".into(),
        step: 0,
        since: now,
        until: now,
    });
    schedule_ledger::save(&store_root(root), &mark).unwrap();
    super::done_as(root, "route", None, Ok(Some("advisor")), false, now).unwrap();
    let jobs = load_registry(root).unwrap().unwrap().tasks;
    let rows = status_rows(root, &jobs, now, Ok(None)).unwrap();
    let end = (now + Duration::seconds(5)).with_timezone(&Local);
    let line = format!(
        "paused until {} (step 2 of 5)",
        end.format("%Y-%m-%d %H:%M:%S")
    );
    assert_eq!(rows[1].paused.as_deref(), Some(line.as_str()));
    let first = story_4652_run(root, now + Duration::seconds(1), 2).unwrap();
    let last = now + Duration::seconds(3);
    let second = story_4652_run(root, last, 1).unwrap();
    let mark = story_4652_scan(root, last, jobs.clone(), &[first, second]);
    assert!(mark.due_since.is_none());
    let line = format!(
        "{line}; route-check last: failed:1 at {}",
        last.with_timezone(&Local).format("%H:%M")
    );
    let rows = status_rows(root, &jobs, last, Ok(None)).unwrap();
    assert_eq!(rows[1].paused.as_deref(), Some(line.as_str()));
    line
}

fn story_4652_run(root: &Path, now: DateTime<Utc>, status: i32) -> Option<Event> {
    let job = task("route-check", "1h", "queue gc");
    let outcome = TaskOutcome {
        status,
        stdout: String::new(),
        stderr: format!("cause {status}"),
    };
    let trip = failure_trip(&job, now, &outcome);
    let mut state = load_state(root).unwrap();
    record_outcome_local(root, &mut state, &job, now, &outcome, trip.as_ref());
    save_state(root, &state).unwrap();
    let mut ledger = JobLedger::new(&job.name);
    apply_outcome_ledger(&mut ledger, now, &outcome, trip.as_ref());
    schedule_ledger::save(&store_root(root), &ledger).unwrap();
    trip.map(|trip| {
        let mut event = events::read_all(root).pop().unwrap();
        event.ts = trip.at;
        event
    })
}

#[test]
fn story_4652_between_ticks() {
    for success in [false, true] {
        let dir = story_4652_project(REPEAT);
        let root = dir.path();
        story_4652_done(root, -1);
        assert!(story_4652_tick(root, 0, false).due_since.is_some());
        assert_eq!(story_4652_done(root, 0).repeat.unwrap().step, 0);
        let time = |m| at(0) + Duration::minutes(m);
        let first = story_4652_run(root, time(5), 2).unwrap();
        if success {
            story_4652_run(root, time(10), 0);
        }
        let next = story_4652_run(root, time(20), 1).unwrap();
        let jobs = load_registry(root).unwrap().unwrap().tasks;
        let mark = story_4652_scan(root, time(21), jobs, &[first, next]);
        assert_eq!(mark.due_since, success.then(|| time(21)));
        if success {
            assert!(mark.repeat.is_none());
            let failure = mark.due_failure.unwrap();
            assert!(failure.trip_id.contains("00:20:00"));
            assert!(failure.error.unwrap().contains("cause 1"));
            assert_eq!(story_4652_done(root, 1).repeat.unwrap().step, 0);
        }
    }
}

#[test]
fn story_4652_rebound() {
    for legacy in [false, true] {
        let dir = story_4652_project(REPEAT);
        let root = dir.path();
        story_4652_bind(root, "check-a", REPEAT);
        let mut mark = bug_3093_failure("route", "on CronJobFailed:check-a");
        mark.due_failure.as_mut().unwrap().job = Some("check-a".into());
        schedule_ledger::save(&store_root(root), &mark).unwrap();
        let mut mark = story_4652_done(root, 0);
        let pause = mark.repeat.as_mut().unwrap();
        pause.until = at(0) + Duration::days(36500);
        schedule_ledger::save(&store_root(root), &mark).unwrap();
        if legacy {
            let path = schedule_ledger::ledger_path(&store_root(root), "route");
            let yaml = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, yaml.replace("  watched: check-a\n", "")).unwrap();
        }
        story_4652_bind(root, "check-b", REPEAT);
        let jobs = load_registry(root).unwrap().unwrap().tasks;
        let rows = status_rows(root, &jobs, at(0), Ok(None)).unwrap();
        assert!(rows.iter().all(|row| row.paused.is_none()));
        assert!(scheduled_due(root, None, false, Reader::Due(None))
            .iter()
            .all(|job| job.paused.is_none()));
        let mut event = due_mail_tests::trip("route", "b", 1);
        if let EventKind::CronJobFailed { job, .. } = &mut event.kind {
            *job = "check-b".into();
        }
        let mark = story_4652_scan(root, at(1), jobs, &[event]);
        assert_eq!(mark.due_failure.unwrap().trip_id, "b");
        let pause = story_4652_done(root, 1).repeat.unwrap();
        assert_eq!((pause.watched.as_str(), pause.step), ("check-b", 0));
    }
}

#[test]
fn story_4652_separator() {
    let dir = story_4652_project(REPEAT);
    let root = dir.path();
    let event = "on CronJobFailed:disk + cache";
    for (name, reason, expected) in [
        ("disk + cache", event, true),
        (
            "disk + cache",
            "every 1h + on CronJobFailed:disk + cache + when",
            true,
        ),
        ("disk", event, false),
    ] {
        story_4652_bind(root, name, REPEAT);
        let mut mark = bug_3093_failure("route", reason);
        mark.due_failure.as_mut().unwrap().job = Some("disk + cache".into());
        schedule_ledger::save(&store_root(root), &mark).unwrap();
        assert_eq!(story_4652_done(root, 0).repeat.is_some(), expected);
    }
}

#[test]
fn story_4652_warnings() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    story_4652_merged_status();
}

fn story_4652_merged_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    bug_3076_project(root, &[]);
    story_4652_config(root, "repeat_after = ['0h']");
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".aida")).unwrap();
    std::fs::write(
        home.path().join(".aida/schedule.toml"),
        format!("[[jobs]]\nname = 'route'\nextension = '/bin/true'\nproject = '{}'\nevery = '1h'\nenabled = true", root.display()),
    ).unwrap();
    let merged = merge_registries(
        load_config(root).unwrap(),
        load_global_config(home.path(), root).unwrap(),
    )
    .unwrap();
    let rows = status_rows(root, &merged.tasks, at(0), Ok(None)).unwrap();
    assert!(rows[1]
        .note
        .as_ref()
        .unwrap()
        .contains("; hides the extension"));
    for args in [&["status"][..], &["status", "--json"]] {
        let out = bug_3076_command(root, &["schedule"])
            .args(args)
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("ignoring repeat_after") && text.contains("; hides the extension"),
            "{text}"
        );
    }
}

#[test]
fn story_4652_two_writers() {
    let dir = story_4652_project(REPEAT);
    let root = dir.path();
    story_4652_tick(root, 1, false);
    let store = store_root(root);
    let base = schedule_ledger::load_all(&store);
    let next = std::collections::BTreeMap::from([("route".into(), story_4652_done(root, 1))]);
    schedule_ledger::save(&store, &base["route"]).unwrap();
    schedule_ledger::write_cas(&store, "route", |l| l.cold_boot_at = Some(at(2))).unwrap();
    schedule_ledger::write_batch_cas_opts(&store, &base, &next, false).unwrap();
    let actual = schedule_ledger::load(&store, "route").unwrap();
    assert_eq!(actual.repeat, next["route"].repeat);
    assert_eq!(actual.cold_boot_at, Some(at(2)));
}

// trace:STORY-4652 | ai:codex
fn story_4652_interval(failure: Option<&str>) -> Option<schedule_ledger::Repeat> {
    let dir = story_4652_project("every = '6h'\nrepeat_after = ['1h','2h']");
    let root = dir.path();
    let time = |minute| at(6) + Duration::minutes(minute);
    let scan = |minute, trip: Option<&str>| {
        let mut jobs = load_registry(root).unwrap().unwrap().tasks;
        jobs.remove(0);
        let events: Vec<_> = trip
            .into_iter()
            .map(|id| {
                let mut ev = due_mail_tests::trip("route", id, 6);
                ev.ts = time(minute);
                ev
            })
            .collect();
        story_4652_scan(root, time(minute), jobs, &events)
    };
    let mark = scan(0, None);
    assert_eq!(mark.due_reason.as_deref(), Some("every 6h"));
    assert!(mark.due_failure.is_none());
    let store = store_root(root);
    if let Some(job) = failure {
        let mut mark = scan(1, Some("first"));
        assert_eq!(mark.due_reason.as_deref(), Some("every 6h"));
        let attached = mark.due_failure.as_mut().unwrap();
        assert_eq!(attached.trip_id, "first");
        if job != "route-check" {
            attached.job = Some(job.into());
            schedule_ledger::save(&store, &mark).unwrap();
        }
    }
    super::done_as(root, "route", None, Ok(Some("advisor")), false, time(2)).unwrap();
    let pause = schedule_ledger::load(&store, "route").unwrap().repeat;
    if failure == Some("route-check") {
        let step = pause.as_ref().unwrap();
        assert_eq!(step.step, 0);
        assert_eq!(step.until, time(62));
        assert!(scan(3, Some("held")).due_since.is_none());
        let wake = scan(63, Some("wake"));
        assert_eq!(wake.due_since, Some(time(63)));
        assert_eq!(wake.due_failure.unwrap().trip_id, "wake");
    }
    pause
}

#[test]
fn story_4652_interval_watched() {
    story_4652_interval(Some("route-check"));
}

#[test]
fn story_4652_interval_only() {
    assert!(story_4652_interval(None).is_none());
}

#[test]
fn story_4652_interval_other() {
    assert!(story_4652_interval(Some("other-check")).is_none());
}

// trace:STORY-4652 | ai:codex
#[test]
fn story_4652_p2_success_before_done() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for old in [false, true] {
        let dir = story_4652_project(REPEAT);
        let root = dir.path();
        if old {
            story_4652_tick(root, 1, false);
            story_4652_done(root, 1);
        }
        let time = |minute| at(2) + Duration::minutes(minute);
        let failure = story_4652_run(root, time(5), 1).unwrap();
        let jobs = load_registry(root).unwrap().unwrap().tasks;
        let scan = if old { time(5) } else { time(12) };
        if !old {
            story_4652_run(root, time(10), 0);
        }
        let mark = story_4652_scan(root, scan, jobs.clone(), &[failure]);
        assert_eq!(mark.due_since, Some(scan));
        if old {
            assert!(mark.repeat.is_some());
            story_4652_run(root, time(10), 0);
        }
        super::done_as(root, "route", None, Ok(Some("advisor")), false, time(15)).unwrap();
        let next = story_4652_run(root, time(20), 2).unwrap();
        assert!(schedule_ledger::load(&store_root(root), "route")
            .unwrap()
            .repeat
            .is_none());
        let wake = story_4652_scan(root, time(21), jobs, &[next]);
        assert_eq!(wake.due_since, Some(time(21)));
        assert_eq!(story_4652_done(root, 3).repeat.unwrap().step, 0);
    }
}

#[test]
fn story_4652_p2_bad_date() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = story_4652_project("repeat_after = ['1h', '1000000000d']");
    let root = dir.path();
    let jobs = load_registry(root).unwrap().unwrap().tasks;
    let note = jobs[1].note.as_ref().unwrap();
    assert!(note.contains("route: ignoring repeat_after") && note.contains("1000000000d"));
    assert!(story_4652_tick(root, 1, false).due_since.is_some());
    assert!(story_4652_done(root, 1).repeat.is_none());
    assert!(story_4652_tick(root, 2, false).due_since.is_some());
}

#[test]
fn story_4652_p2_throughput_guard() {
    use crate::land::stalls;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let route = stalls::route_job_name("advisor");
    let config = format!("on = ['CronJobFailed:throughput-guard']\n{REPEAT}");
    bug_3093_config(root, &[(&route, &config)]);
    let done = |hour| {
        super::done_as(root, &route, None, Ok(Some("advisor")), false, at(hour)).unwrap();
        schedule_ledger::load(&store_root(root), &route)
            .unwrap()
            .repeat
    };
    let mut mark = bug_3093_failure(&route, "on CronJobFailed:throughput-guard");
    mark.due_failure.as_mut().unwrap().job = Some("throughput-guard".into());
    schedule_ledger::save(&store_root(root), &mark).unwrap();
    let pause = done(1);
    assert!(pause.is_some());
    let mut memory = stalls::Memory::default();
    let policy = stalls::Policy::default();
    let mut report = stalls::build_report(&Default::default(), &policy, &mut memory, at(2));
    report.stuck.push(stalls::Item {
        key: "stall".into(),
        class: stalls::Class::StuckMerge,
        pr: Some(1),
        seat: "advisor".into(),
        age_mins: Some(60),
        summary: "waiting".into(),
        action: "check".into(),
    });
    stalls::route_with(root, &report, &mut memory, &policy, at(2), &|_, _| Ok(()));
    let guard = schedule_ledger::load(&store_root(root), &route).unwrap();
    assert_eq!(
        guard.due_failure.unwrap().job.as_deref(),
        Some("throughput-guard")
    );
    assert_eq!(done(2), pause);
}

#[test]
fn story_4652_p2_concurrent_done() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = story_4652_project(REPEAT);
    let root = dir.path();
    let store = store_root(root);
    story_4652_tick(root, 1, false);
    story_4652_done(root, 1);
    story_4652_tick(root, 3, false);
    let base = schedule_ledger::load_all(&store);
    let mut watched = JobLedger::new("route-check");
    watched.result = Some("ok".into());
    watched.last_run = Some(at(4));
    schedule_ledger::save(&store, &watched).unwrap();
    let jobs = load_registry(root).unwrap().unwrap().tasks;
    assert!(story_4652_scan(root, at(4), jobs, &[]).repeat.is_none());
    let next = schedule_ledger::load_all(&store);
    schedule_ledger::save(&store, &base["route"]).unwrap();
    watched.result = Some("failed:1".into());
    schedule_ledger::save(&store, &watched).unwrap();
    let newer = story_4652_done(root, 4);
    assert_ne!(newer.repeat, base["route"].repeat);
    for staged in [&next, &base] {
        schedule_ledger::write_batch_cas_opts(&store, &base, staged, false).unwrap();
        assert_eq!(
            schedule_ledger::load(&store, "route").unwrap().repeat,
            newer.repeat
        );
    }
}

#[test]
fn story_4652_p2_listing_success() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    bug_3076_project(root, &[]);
    let line = story_4652_pause_line(root);
    let now = Utc.with_ymd_and_hms(2099, 1, 1, 12, 0, 14).unwrap();
    assert!(bug_3076_cli(root, &["due"]).contains(&line));
    for local in [false, true] {
        story_4652_run(root, now, 0);
        if local {
            story_4652_run(root, now + Duration::seconds(1), 1);
        } else {
            save_state(root, &ScheduleState::default()).unwrap();
        }
        for command in ["list", "status", "due"] {
            assert!(!bug_3076_cli(root, &[command]).contains("paused until"));
        }
    }
}

#[test]
fn story_4652_p2_quiet() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    bug_3076_project(root, &[]);
    story_4652_config(root, REPEAT);
    let now = Utc::now();
    story_4652_run(root, now - Duration::minutes(6), 1);
    let mut mark = bug_3093_failure("route", "on CronJobFailed:route-check");
    mark.due_failure.as_mut().unwrap().job = Some("route-check".into());
    schedule_ledger::save(&store_root(root), &mark).unwrap();
    super::done_as(
        root,
        "route",
        None,
        Ok(Some("advisor")),
        false,
        now - Duration::minutes(5),
    )
    .unwrap();
    let local = now.with_timezone(&Local);
    let start = local - Duration::hours(1);
    let end = local + Duration::hours(1);
    story_4652_config(
        root,
        &format!(
            "{REPEAT}\nquiet_hours = '{}-{}'",
            start.format("%H:%M"),
            end.format("%H:%M")
        ),
    );
    let mut jobs = load_registry(root).unwrap().unwrap().tasks;
    jobs.remove(0);
    let mut trip = due_mail_tests::trip("route", "quiet", 0);
    trip.ts = now;
    let fired = events::read_all(root).len();
    let mail = due_mail_tests::mail(root).len();
    let mut mark = story_4652_scan(root, now, jobs.clone(), &[trip]);
    assert!(mark.due_since.is_none());
    assert!(bug_3076_cli(root, &["due"]).contains("paused until"));
    mark.due_since = Some(now);
    mark.due_reason = Some("on CronJobFailed:route-check".into());
    mark.due_failure = bug_3093_failure("route", "").due_failure;
    schedule_ledger::save(&store_root(root), &mark).unwrap();
    story_4652_scan(root, now, jobs, &[]);
    let due = bug_3076_cli(root, &["due"]);
    assert!(!due.contains("route ("), "{due}");
    assert_eq!(events::read_all(root).len(), fired);
    assert_eq!(due_mail_tests::mail(root).len(), mail);
}

#[test]
fn story_4652_p2_printable() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    bug_3076_project(root, &[]);
    story_4652_pause_line(root);
    let mut ledger = schedule_ledger::load(&store_root(root), "route-check").unwrap();
    let result = "failed\n\x1b[31m";
    ledger.result = Some(result.into());
    schedule_ledger::save(&store_root(root), &ledger).unwrap();
    for command in ["list", "status", "due"] {
        let text = bug_3076_cli(root, &[command]);
        assert!(
            text.contains(&format!("route-check last: {}", printable(result))),
            "{text}"
        );
        let json = bug_3076_cli(root, &[command, "--json"]);
        let rows: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert!(rows
            .iter()
            .any(|row| row["paused"].as_str().is_some_and(|s| s.contains(result))));
    }
}

#[test]
fn story_4652_p2_label_only() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = story_4652_project(REPEAT);
    let root = dir.path();
    story_4652_bind(root, "disk + cache", REPEAT);
    for (step, reason) in [
        "on CronJobFailed:disk + cache",
        "every 1h + on CronJobFailed:disk + cache + when",
    ]
    .into_iter()
    .enumerate()
    {
        let mut mark = bug_3093_failure("route", reason);
        mark.due_failure.as_mut().unwrap().job = None;
        mark.repeat = schedule_ledger::load(&store_root(root), "route")
            .unwrap()
            .repeat;
        schedule_ledger::save(&store_root(root), &mark).unwrap();
        assert_eq!(story_4652_done(root, 10).repeat.unwrap().step, step);
    }
}
