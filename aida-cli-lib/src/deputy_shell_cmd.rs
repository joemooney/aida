//! `aida deputy shell`: the script deputy's verbs. `run` is the operator's
//! side (a human terminal, the `aida()` shell function, an advisor grant);
//! every other verb is the submitter's or a reader's.
// trace:STORY-2338 | ai:claude

use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::time::Duration;

#[path = "deputy_shell_cmd_args.rs"]
pub(crate) mod deputy_shell_cmd_args;
pub(crate) use deputy_shell_cmd_args::*;

use crate::deputy_cmd::HumanTerminal;
use crate::deputy_shell::{
    self as ds, JobState, JobView, Queue, ShellJob, OPERATOR_TTY, RC_WAIT_TIMEOUT,
};
use crate::gate::seat_authority::{GrantCheck, GrantRejection};

/// How long `wait` treats a job dir with no state as a claim in progress.
// trace:TASK-2832 | ai:codex
const CLAIM_GRACE: Duration = Duration::from_secs(10);
/// The seats a refreshed grant may delegate unless `--delegate-seat` says.
const DEFAULT_DELEGATE_SEATS: [&str; 4] = ["advisor", "implementer", "reviewer", "integrator"];

pub(crate) fn run(args: DeputyShellArgs) -> Result<()> {
    let mut out = std::io::stdout();
    match args.command {
        DeputyShellCommand::Run(a) => {
            let result = start(&a);
            // trace:STORY-2775 | ai:codex
            if let Err(e) = &result {
                if let Ok(q) = ds::current_queue(&a.name) {
                    if q.root.exists() {
                        let _ = ds::supervisor::record_exit(&q, &format!("rc=1 error={e:#}"));
                    }
                }
            }
            result
        }
        DeputyShellCommand::Submit(a) => {
            let q = ds::current_queue(&a.name)?;
            let main = main_root()?;
            let submitter = ds::attribution::capture(&main)?;
            let rc = submit(&q, &a, submitter, &ds::default_submit_seats(), &mut out)?;
            exit_with(rc, &mut out)
        }
        DeputyShellCommand::List(a) => list(&ds::current_queue(&a.name)?, &a, &mut out),
        DeputyShellCommand::Status(a) => status(&ds::current_queue(&a.name)?, &a.id, &mut out),
        DeputyShellCommand::Log(a) => log(&ds::current_queue(&a.name)?, &a, &mut out),
        DeputyShellCommand::Wait(a) => {
            let q = ds::current_queue(&a.name)?;
            let limit = match &a.timeout {
                Some(t) => Some(Duration::from_secs(parse_secs(t, "--timeout")?)),
                None => None,
            };
            let rc = wait(&q, &a.id, limit, &mut out)?;
            exit_with(rc, &mut out)
        }
        DeputyShellCommand::Cancel(a) => {
            let q = ds::current_queue(&a.name)?;
            let at_tty = HumanTerminal::ambient().refusal(false).is_none();
            // trace:BUG-2579 | ai:claude
            let main = main_root().ok();
            let grant = main
                .as_deref()
                .and_then(|m| crate::gate::seat_authority::grant_check(m).into_valid());
            cancel(
                &q,
                &a.id,
                &Caller {
                    session: crate::kernel::resolve_current_session_id().as_deref(),
                    grant: grant.as_ref(),
                    main: main.as_deref(),
                },
                at_tty,
                &mut out,
            )
        }
        DeputyShellCommand::Pause(a) => pause(&ds::current_queue(&a.name)?, &mut out),
        DeputyShellCommand::Resume(a) => {
            if let Some(why) = HumanTerminal::ambient().refusal(false) {
                bail!("aida deputy shell resume refuses: {why}");
            }
            resume(&ds::current_queue(&a.name)?, &mut out)
        }
        DeputyShellCommand::Ack(a) => {
            let q = ds::current_queue(&a.name)?;
            let main = main_root()?;
            let session = std::env::var("AIDA_SESSION_ID")
                .ok()
                .filter(|s| !s.trim().is_empty());
            let grant = crate::gate::seat_authority::grant_check(&main).into_valid();
            let actor = ack_actor(grant.as_ref(), session.as_deref());
            ack(
                &q,
                &main,
                &a,
                session.as_deref(),
                grant.as_ref(),
                &actor,
                &mut out,
            )
        }
    }
}

fn main_root() -> Result<std::path::PathBuf> {
    crate::worktree_gc::find_main_worktree_root().context("aida deputy shell needs a git checkout")
}

fn exit_with(rc: i32, out: &mut dyn Write) -> Result<()> {
    out.flush()?;
    if rc != 0 {
        std::process::exit(rc.clamp(1, 255));
    }
    Ok(())
}

fn parse_secs(raw: &str, what: &str) -> Result<u64> {
    crate::presence::parse_duration_secs(raw)
        .with_context(|| format!("{what}: not a duration: {raw:?} (try 30m, 2h, 90s)"))
}

#[cfg(not(unix))]
fn start(_a: &ShellRunArgs) -> Result<()> {
    bail!("aida deputy shell needs a Unix terminal");
}

/// `aida deputy shell run`: the operator's side. Refuses exactly where the
/// command deputy's start refuses, plus without an advisor grant.
#[cfg(unix)]
fn start(a: &ShellRunArgs) -> Result<()> {
    use crate::deputy::worker::GrantState;
    use crate::gate::seat_authority::{grant_check, grant_check_id, GrantCheck};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    if let Some(why) = HumanTerminal::ambient().refusal(true) {
        bail!("aida deputy shell refuses to start: {why}");
    }
    let refresh = parse_secs(&a.refresh, "--refresh")?.max(60);
    let main = main_root()?;
    let grant = runner_grant(grant_check(&main))?;
    let q = ds::current_queue(&a.name)?;
    q.ensure()?;
    drop(ds::runner::acquire_lock(&q)?); // fail fast before the banner

    // trace:STORY-2775 | ai:codex
    if a.loop_mode {
        return ds::supervisor::run(&q, a.progress);
    }
    let config = ds::load_config(&main);
    let keep_days = a.keep_days.unwrap_or(config.keep_days).max(1);
    let submit_seats = submit_seats(&ds::default_submit_seats(), &a.allow_seat);
    let delegate: Vec<String> = if a.delegate_seat.is_empty() {
        DEFAULT_DELEGATE_SEATS
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        a.delegate_seat.clone()
    };

    let now = Utc::now();
    let mandate = crate::deputy_cmd::mandate_probe_with(
        a.keep_after_mandate,
        now,
        Arc::new(crate::gate::mandate::current_state),
    );

    let main_for_probe = main.clone();
    type Cached = Option<(std::time::Instant, String, GrantState)>;
    let cache: Arc<Mutex<Cached>> = Arc::new(Mutex::new(None));
    let probe: ds::runner::GrantProbe = Arc::new(move |id: &str| {
        let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, cached_id, state)) = c.as_ref() {
            if cached_id == id && at.elapsed() < Duration::from_secs(10) {
                return state.clone();
            }
        }
        let state = match grant_check_id(&main_for_probe, id) {
            GrantCheck::Valid(g) => GrantState::Valid {
                expires_at: Some(g.expires_at),
            },
            other => GrantState::Invalid(
                other
                    .rejection_sentence()
                    .unwrap_or_else(|| "the seat grant is gone or expired".into()),
            ),
        };
        *c = Some((std::time::Instant::now(), id.to_string(), state.clone()));
        state
    });
    let main_for_mint = main.clone();
    let mint: ds::runner::Minter = Arc::new(move || {
        crate::gate::seat_authority::issue_runner_refresh(
            &main_for_mint,
            ds::RUNNER_SEAT,
            delegate.clone(),
        )
        .map(|g| g.id)
    });
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(sig, Arc::clone(&stop))
            .context("install the runner's signal handler")?;
    }
    let cfg = ds::runner::RunnerConfig {
        // trace:STORY-2853 | ai:claude
        progress: a.progress,
        project_root: main.clone(),
        grant_id: grant.id.clone(),
        grant: probe,
        mint,
        refresh: chrono::Duration::seconds(refresh as i64),
        submit_seats,
        keep_days,
        mandate,
        probes: ds::attribution::Probes::live(),
        clock: ds::system_clock(),
        poll: Duration::from_millis(500),
        kill_grace: Duration::from_secs(10),
        mail: true,
        terminal: Some(ds::runner::Terminal {
            input: 0,
            output: 1,
        }),
        job_home: crate::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/")),
        bash: "bash".into(),
        max_jobs: None,
        max_rounds: None,
        serve_socket: true,
        pid_observer: aida_core::pid_observer::PidObserver::current(),
        reexec: ds::runner::live_reexec().ok(), // trace:TASK-3919 | ai:claude
    };
    ds::runner::run(&q, &cfg, &stop)?;
    Ok(())
}

/// PURE: the grant `run` starts under, from this shell's grant check. It
/// refuses without a valid grant, and with a valid grant for any seat but the
/// advisor's.
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
pub(crate) fn runner_grant(
    check: crate::gate::seat_authority::GrantCheck,
) -> Result<crate::gate::seat_authority::SeatGrant> {
    use crate::gate::seat_authority::GrantCheck;
    let grant = match check {
        GrantCheck::Valid(g) => g,
        other => bail!(
            "aida deputy shell refuses to start: {}",
            other.rejection_sentence().unwrap_or_else(|| {
                format!(
                    "this shell holds no seat grant. Run `aida role enter {}` here first",
                    ds::RUNNER_SEAT
                )
            })
        ),
    };
    let seat = crate::gate::dispatch_deps::canonical_role_name(&grant.seat);
    if seat != ds::RUNNER_SEAT {
        bail!(
            "aida deputy shell refuses to start: it runs under an {} grant and this shell holds a {seat} grant. Run `aida role enter {}` here first",
            ds::RUNNER_SEAT,
            ds::RUNNER_SEAT
        );
    }
    Ok(grant)
}

/// Who may submit: the default seats (the advisor) plus each `--allow-seat`
/// typed at the operator's terminal, canonical and deduplicated.
pub(crate) fn submit_seats(configured: &[String], extra: &[String]) -> Vec<String> {
    let mut seats: Vec<String> = configured
        .iter()
        .chain(extra)
        .map(|s| crate::gate::dispatch_deps::canonical_role_name(s))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    seats.retain(|s| seen.insert(s.clone()));
    seats
}

/// Queue a script and print its id; with `--wait`, print its transcript and
/// the result line and return the job's rc (the caller exits with it).
pub(crate) fn submit(
    q: &Queue,
    a: &ShellSubmitArgs,
    submitter: ds::Submitter,
    allowed_seats: &[String],
    out: &mut dyn Write,
) -> Result<i32> {
    submit_with_runner_status(q, a, submitter, allowed_seats, out, || q.runner_status())
}

// Inject the observer so legacy diagnostics can also be tested in a PID sandbox.
// trace:TASK-b6b1278890774ef993d2ebc327862470-897 | ai:codex
pub(crate) fn submit_with_runner_status(
    q: &Queue,
    a: &ShellSubmitArgs,
    submitter: ds::Submitter,
    allowed_seats: &[String],
    out: &mut dyn Write,
    runner_status: impl FnOnce() -> ds::RunnerStatus,
) -> Result<i32> {
    // Pin one observation for policy selection and diagnostics. Unknown host
    // liveness may use the native record; the socket runner still authenticates
    // the submitter and enforces its own seat policy before accepting the job.
    // trace:BUG-2594 | ai:codex
    let status = runner_status();
    let runner = match &status {
        ds::RunnerStatus::Live(info) => Some(info.clone()),
        ds::RunnerStatus::Unknown(_) => q.runner_info().filter(|r| r.pid_start.is_some()),
        _ => None,
    };
    let allowed_seats = runner
        .as_ref()
        .map(|r| r.submit_seats.as_slice())
        .unwrap_or(allowed_seats);
    if !allowed_seats.iter().any(|s| s == &submitter.seat) {
        if let ds::RunnerStatus::Unknown(why) = &status {
            bail!(
                "seat {} may not submit to script deputy {:?} (allowed: {}); runner status is UNKNOWN ({why}); check the runner's seat policy from the host terminal",
                submitter.seat, q.name, allowed_seats.join(", ")
            );
        }
        bail!(
            "seat {} may not submit to script deputy {:?} (allowed: {}). The operator widens it with `aida deputy shell run --allow-seat {}`",
            submitter.seat,
            q.name,
            allowed_seats.join(", "),
            submitter.seat
        );
    }
    let script =
        std::fs::read_to_string(&a.file).with_context(|| format!("read {}", a.file.display()))?;
    let timeout_secs = parse_secs(&a.timeout, "--timeout")?.max(1);
    let job = ShellJob {
        schema: ds::SCHEMA,
        id: crate::deputy::new_job_id(),
        deputy: q.name.clone(),
        created_at: Utc::now(),
        sha256: ds::script_digest(&script),
        script,
        source: Some(
            std::fs::canonicalize(&a.file)
                .unwrap_or_else(|_| a.file.clone())
                .display()
                .to_string(),
        ),
        timeout_secs,
        spec: a.spec.clone(),
        submitter,
    };
    // trace:STORY-2343 | ai:claude
    if runner.is_none() {
        // Legacy liveness is diagnostic only; native submission still requires
        // a stamped native runner and its authenticated socket protocol.
        // trace:TASK-b6b1278890774ef993d2ebc327862470-897 | ai:codex
        // Preserve uncertainty when host process evidence is unavailable.
        // trace:TASK-b6b1278890774ef993d2ebc327862470-905 | ai:codex
        match status {
            ds::RunnerStatus::Unknown(why) => bail!(
                "script deputy {:?} runner status is UNKNOWN ({why}); cannot verify a native runner; check from the host terminal before restarting the deputy",
                q.name
            ),
            ds::RunnerStatus::Legacy(pid) => bail!(
                "legacy bash runner live for script deputy {:?}, pid {pid}; use `aida-deputy-shell submit {} <file>` or stop it and restart natively with `aida deputy shell run --name {}` in the operator's terminal",
                q.name,
                q.name,
                q.name
            ),
            _ => {}
        }
        bail!(
            "no script deputy {:?} is running; the operator starts it with `aida deputy shell run --name {}` in their terminal first",
            q.name,
            q.name
        );
    }
    ds::socket::expect_accepted(
        q,
        &ds::socket::Request::Submit {
            job: Box::new(job.clone()),
        },
    )?;
    writeln!(out, "{}", job.id)?;
    if !a.wait {
        eprintln!(
            "queued for script deputy {:?}. Result: `aida deputy shell status {id}`; wait: `aida deputy shell wait {id}`",
            q.name,
            id = job.id
        );
        return Ok(0);
    }
    // The queue is serial, so allow for the jobs ahead of this one.
    let limit = Duration::from_secs(timeout_secs + 3600);
    wait(q, &job.id, Some(limit), out)
}

fn finished(state: &ds::ShellState) -> bool {
    matches!(state.state, JobState::Done | JobState::Cancelled)
}

/// Wait for job `id`; print its transcript and a result line, and return
/// its rc. When only the wait times out, say so and return 75.
pub(crate) fn wait(
    q: &Queue,
    id: &str,
    limit: Option<Duration>,
    out: &mut dyn Write,
) -> Result<i32> {
    wait_with_grace(q, id, limit, CLAIM_GRACE, out)
}

// Inject the claim grace so expiry regressions need not wait ten seconds.
// trace:TASK-2832 | ai:codex
pub(crate) fn wait_with_grace(
    q: &Queue,
    id: &str,
    limit: Option<Duration>,
    claim_grace: Duration,
    out: &mut dyn Write,
) -> Result<i32> {
    let begun = std::time::Instant::now();
    let mut last_note = std::time::Instant::now();
    let mut claiming_since: Option<std::time::Instant> = None;
    loop {
        let Some(view) = q.locate(id)? else {
            // Mid-claim the runner has moved the job out of `accepted/` into
            // its `jobs/<id>/` dir but not yet written `state.json`, so for a
            // moment it is in neither place. Keep polling through that window
            // (bounded, so an interrupted claim still errors) instead of
            // reporting a live job as missing.
            // trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac930a33 | ai:claude
            // trace:TASK-2832 | ai:codex
            let since = *claiming_since.get_or_insert_with(std::time::Instant::now);
            if q.job_dir(id).is_dir() && since.elapsed() < claim_grace {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            bail!("no script job {id} in deputy {:?}", q.name);
        };
        claiming_since = None;
        if finished(&view.state) {
            if let Ok(bytes) = std::fs::read(q.transcript_path(id)) {
                out.write_all(&bytes)?;
            }
            let rc = view.state.rc.unwrap_or_default();
            writeln!(
                out,
                "script job {id}: {} rc {} ({}) — transcript: {}",
                view.state.state.as_str(),
                rc,
                view.state.reason.as_deref().unwrap_or("-"),
                q.transcript_path(id).display()
            )?;
            return Ok(rc);
        }
        if limit.is_some_and(|l| begun.elapsed() > l) {
            writeln!(
                out,
                "script job {id}: still {} after {}s; this is not a job failure. Check `aida deputy shell status {id}`",
                view.state.state.as_str(),
                begun.elapsed().as_secs()
            )?;
            return Ok(RC_WAIT_TIMEOUT);
        }
        if last_note.elapsed() > Duration::from_secs(60) {
            eprintln!(
                "script job {id}: still {} after {}s",
                view.state.state.as_str(),
                begun.elapsed().as_secs()
            );
            last_note = std::time::Instant::now();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub(crate) fn status(q: &Queue, id: &str, out: &mut dyn Write) -> Result<()> {
    status_with_grace(q, id, CLAIM_GRACE, out)
}

// Status can race the same accepted -> claimed transition as wait. Bound
// retries so an interrupted claim still refuses instead of hanging.
// trace:TASK-2879 | ai:codex
pub(crate) fn status_with_grace(
    q: &Queue,
    id: &str,
    grace: Duration,
    out: &mut dyn Write,
) -> Result<()> {
    // trace:BUG-2625 | ai:claude
    if ds::legacy::is_legacy_id(id) {
        return ds::legacy::status(q, id, out);
    }
    let begun = std::time::Instant::now();
    let view = loop {
        if let Some(view) = q.locate(id)? {
            // trace:BUG-2625 | ai:codex
            if view.state.state == JobState::Running {
                ds::runner::recover_orphan_for_status(q, id)?;
                if let Some(current) = q.locate(id)? {
                    break current;
                }
            } else {
                break view;
            }
        }
        if !q.job_dir(id).is_dir() || begun.elapsed() >= grace {
            bail!("no script job {id} in deputy {:?}", q.name);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let JobView {
        job,
        state,
        cancel_requested,
        ..
    } = &view;
    writeln!(out, "script job {id}: {}", state.state.as_str())?;
    if *cancel_requested && !finished(state) {
        writeln!(out, "  cancel:     requested")?;
    }
    if let Some(job) = job {
        let first = job.script.lines().next().unwrap_or("").trim();
        writeln!(out, "  script:     {first}")?;
        writeln!(out, "  sha256:     {}", job.sha256)?;
        writeln!(
            out,
            "  submitter:  {} · session {}",
            job.submitter.actor(),
            job.submitter.session_id.as_deref().unwrap_or("?")
        )?;
        if let Some(spec) = &job.spec {
            writeln!(out, "  spec:       {spec}")?;
        }
    }
    let ts = |t: Option<chrono::DateTime<Utc>>| t.map_or_else(|| "-".into(), |t| t.to_rfc3339());
    writeln!(out, "  queued:     {}", state.queued_at.to_rfc3339())?;
    writeln!(out, "  started:    {}", ts(state.started_at))?;
    writeln!(out, "  finished:   {}", ts(state.finished_at))?;
    if let Some(rc) = state.rc {
        writeln!(
            out,
            "  rc:         {rc} ({})",
            state.reason.as_deref().unwrap_or("-")
        )?;
    }
    if state.reason.as_deref() == Some("orphaned") {
        if let Some(runner) = &state.runner {
            writeln!(out, "  runner:     pid {} (died during job)", runner.pid)?;
        }
    }
    if let Some(att) = &state.attribution {
        writeln!(
            out,
            "  attributed: {} [{}]",
            att.verdict,
            att.checks.join(", ")
        )?;
    }
    if state.failed() {
        writeln!(
            out,
            "  ack:        {}",
            if q.acknowledged(id) {
                "acknowledged".to_string()
            } else {
                format!("listed in `aida awaiting` until `aida deputy shell ack {id}`")
            }
        )?;
    }
    if state.state != JobState::Queued {
        writeln!(out, "  transcript: {}", q.transcript_path(id).display())?;
    }
    Ok(())
}

pub(crate) fn log(q: &Queue, a: &ShellLogArgs, out: &mut dyn Write) -> Result<()> {
    if q.locate(&a.id)?.is_none() {
        bail!("no script job {} in deputy {:?}", a.id, q.name);
    }
    let path = q.transcript_path(&a.id);
    let mut pos = 0u64;
    loop {
        if let Ok(mut f) = std::fs::File::open(&path) {
            f.seek(std::io::SeekFrom::Start(pos))?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)?;
            pos += buf.len() as u64;
            out.write_all(&buf)?;
            out.flush()?;
        }
        let done = q.locate(&a.id)?.is_some_and(|v| finished(&v.state));
        if !a.follow || done {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Who is asking to cancel or acknowledge a job.
// trace:BUG-2579 | ai:claude
pub(crate) struct Caller<'a> {
    pub session: Option<&'a str>,
    /// The caller's own seat grant, when it holds a valid one.
    pub grant: Option<&'a crate::gate::seat_authority::SeatGrant>,
    /// The project the caller's grant was checked in.
    pub main: Option<&'a Path>,
}

/// PURE (but for path canonicalization): whether the caller owns a job
/// submitted by `s`. The submitting session owns it. So does a session
/// holding a valid grant for the same seat, subject and principal in the
/// same project: a rotated seat keeps its handle (the grant subject) and
/// gets a new session id and grant, and must still be able to cancel what
/// its predecessor queued. Another handle's grant never matches.
// trace:BUG-2579 | ai:claude
pub(crate) fn owns_job(s: &ds::Submitter, caller: &Caller<'_>) -> bool {
    if caller.session.is_some() && s.session_id.as_deref() == caller.session {
        return true;
    }
    let (Some(grant), Some(main)) = (caller.grant, caller.main) else {
        return false;
    };
    let same_root = s.project_root == main
        || std::fs::canonicalize(&s.project_root)
            .ok()
            .is_some_and(|p| Some(p) == std::fs::canonicalize(main).ok());
    same_root
        && !s.subject.is_empty()
        && crate::gate::dispatch_deps::canonical_role_name(&grant.seat) == s.seat
        && grant.subject == s.subject
        && grant.principal == s.principal
}

/// Ask the runner to cancel job `id`. Allowed for the session that
/// submitted it, for a session of the same seat (see [`owns_job`]), or at
/// the operator's own terminal.
pub(crate) fn cancel(
    q: &Queue,
    id: &str,
    caller: &Caller<'_>,
    at_operator_tty: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let Some(view) = q.locate(id)? else {
        bail!("no script job {id} in deputy {:?}", q.name);
    };
    if finished(&view.state) {
        writeln!(
            out,
            "script job {id}: already {}",
            view.state.state.as_str()
        )?;
        return Ok(());
    }
    let owner = view
        .job
        .as_ref()
        .and_then(|j| j.submitter.session_id.clone());
    let own = view
        .job
        .as_ref()
        .is_some_and(|j| owns_job(&j.submitter, caller));
    if !own && !at_operator_tty {
        bail!(
            "script job {id} was submitted by {}, not this session or its seat; cancel it from that session or at the operator's terminal",
            owner.as_deref().unwrap_or("an unknown session")
        );
    }
    ds::socket::expect_accepted(q, &ds::socket::Request::Cancel { id: id.to_string() })?;
    writeln!(
        out,
        "script job {id}: cancel requested; the runner stops it {}",
        if view.state.state == JobState::Queued {
            "before it runs"
        } else {
            "shortly"
        }
    )?;
    Ok(())
}

pub(crate) fn pause(q: &Queue, out: &mut dyn Write) -> Result<()> {
    if !q.root.is_dir() {
        bail!("no script deputy is set up at {}", q.root.display());
    }
    if q.pause()? {
        writeln!(out, "script deputy paused: it claims no new jobs; a running job finishes. Resume at your terminal with `aida deputy shell resume`.")?;
    } else {
        writeln!(out, "script deputy already paused")?;
    }
    Ok(())
}

pub(crate) fn resume(q: &Queue, out: &mut dyn Write) -> Result<()> {
    if q.resume()? {
        writeln!(
            out,
            "script deputy resumed: it claims jobs again at its next scan"
        )?;
    } else {
        writeln!(out, "script deputy was not paused")?;
    }
    Ok(())
}

/// PURE: the audit actor of an `ack`, in the `AuditRow::actor` form: the
/// acking shell's grant prefix and seat, else `operator-tty` outside any
/// session, else `- unattributed` (a session holding no valid grant).
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acf28460 | ai:claude
pub(crate) fn ack_actor(
    grant: Option<&crate::gate::seat_authority::SeatGrant>,
    session: Option<&str>,
) -> String {
    match (grant, session) {
        (Some(g), _) => format!(
            "{} {}",
            g.id.chars().take(8).collect::<String>(),
            crate::gate::dispatch_deps::canonical_role_name(&g.seat)
        ),
        (None, None) => OPERATOR_TTY.to_string(),
        (None, Some(_)) => "- unattributed".to_string(),
    }
}

/// Acknowledge failed script jobs. `--all` takes every failed job `session`
/// submitted from this project (every one outside a session). Inside a
/// session, another session's job is refused, as for the command deputy.
pub(crate) fn ack(
    q: &Queue,
    main: &Path,
    a: &ShellAckArgs,
    session: Option<&str>,
    grant: Option<&crate::gate::seat_authority::SeatGrant>,
    actor: &str,
    out: &mut dyn Write,
) -> Result<()> {
    let ids: Vec<String> = if a.all {
        ds::unacked_failed_jobs_in(&q.base, main, session)
            .into_iter()
            .filter(|j| j.deputy == q.name)
            .map(|j| j.id)
            .collect()
    } else {
        a.ids.clone()
    };
    let mut refused = 0usize;
    for id in &ids {
        let Some(view) = q.locate(id)? else {
            bail!("no script job {id} in deputy {:?}", q.name);
        };
        if !view.state.failed() {
            writeln!(
                out,
                "script job {id}: {}, not failed; nothing to acknowledge",
                view.state.state.as_str()
            )?;
            continue;
        }
        let owner = view
            .job
            .as_ref()
            .and_then(|j| j.submitter.session_id.clone());
        if session.is_some() {
            // trace:BUG-2579 | ai:claude
            let caller = Caller {
                session,
                grant,
                main: Some(main),
            };
            let own = view
                .job
                .as_ref()
                .is_some_and(|j| owns_job(&j.submitter, &caller));
            if !own {
                writeln!(
                    out,
                    "script job {id}: submitted by {}, not this session or its seat; not acknowledged (the operator's shell can)",
                    owner.as_deref().unwrap_or("an unknown session")
                )?;
                refused += 1;
                continue;
            }
        }
        q.acknowledge(id)?;
        q.audit_event(Utc::now(), "acked", Some(id), actor, |r| {
            r.detail = session.map(|s| serde_json::json!({ "session": s }));
        });
        writeln!(out, "script job {id}: acknowledged")?;
    }
    if ids.is_empty() {
        writeln!(out, "no failed script jobs to acknowledge")?;
    }
    if refused > 0 {
        bail!("{refused} job(s) belong to another session and were not acknowledged");
    }
    Ok(())
}

// trace:BUG-2468 | ai:codex
pub(crate) fn write_runner_status(status: ds::RunnerStatus, out: &mut dyn Write) -> Result<()> {
    match status {
        ds::RunnerStatus::Live(r) => writeln!(
            out,
            "runner: live, pid {} (grant {}…), submitters {}",
            r.pid,
            r.grant_prefix,
            r.submit_seats.join(", ")
        )?,
        ds::RunnerStatus::Legacy(pid) => {
            writeln!(out, "runner: live, pid {pid} (legacy bash runner)")?
        }
        ds::RunnerStatus::NotRunning | ds::RunnerStatus::Dead(_) => {
            writeln!(out, "runner: NOT running")?
        }
        ds::RunnerStatus::Unknown(why) => writeln!(out, "runner: UNKNOWN ({why})")?,
    }
    Ok(())
}

pub(crate) fn list(q: &Queue, a: &ShellListArgs, out: &mut dyn Write) -> Result<()> {
    list_with_probes(q, a, out, ds::attribution::Probes::live())
}

// trace:TASK-4407 | ai:codex
pub(crate) fn list_with_probes(
    q: &Queue,
    a: &ShellListArgs,
    out: &mut dyn Write,
    probes: ds::attribution::Probes,
) -> Result<()> {
    let seats = q
        .live_runner()
        .map(|r| r.submit_seats)
        .unwrap_or_else(ds::default_submit_seats);
    // trace:BUG-2945 | ai:claude
    let forecast = ListForecast::new(probes);
    // The verdict probes pids and reads the runner's seats as the runner
    // does, which only works where the runner can be observed.
    let blind = forecast_blind(&q.runner_status());
    list_with(q, a, out, &|job| match &blind {
        Some(unknown) => unknown.clone(),
        None => forecast.forecast(job, &seats, chrono::Utc::now(), !a.json),
    })
}

/// The list's own claim forecast: the runner's verdict, run with a grant
/// probe that remembers why the grant was rejected. The probe runs in the
/// viewing process (its AIDA home, its `AIDA_USER`), so a rejection that
/// depends on that process says the claim is unknown; only a grant this
/// process reads as revoked or expired is forecast as refused.
// trace:BUG-2945 | ai:claude
pub(crate) struct ListForecast {
    probes: ds::attribution::Probes,
    rejected: std::sync::Arc<std::sync::Mutex<Option<GrantCheck>>>,
}

impl ListForecast {
    pub(crate) fn new(mut probes: ds::attribution::Probes) -> Self {
        let rejected = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (inner, seen) = (probes.grant.clone(), rejected.clone());
        probes.grant = std::sync::Arc::new(move |root: &Path, id: &str| {
            let check = inner(root, id);
            if matches!(check, GrantCheck::Rejected { .. }) {
                *seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(check.clone());
            }
            check
        });
        Self { probes, rejected }
    }

    pub(crate) fn forecast(
        &self,
        job: &ShellJob,
        seats: &[String],
        now: chrono::DateTime<Utc>,
        show_grant_detail: bool,
    ) -> String {
        let slot = || self.rejected.lock().unwrap_or_else(|e| e.into_inner());
        slot().take();
        let verdict = ds::attribution::verdict(job, seats, &self.probes, now);
        let rejected = slot().take();
        grant_forecast(verdict, rejected.as_ref(), show_grant_detail)
    }
}

/// [`claim_forecast`] for the list: a `grant` refusal carries its sentence,
/// and a rejection that depends on the viewing process is a `claim unknown`.
// trace:BUG-2945 | ai:claude
pub(crate) fn grant_forecast(
    verdict: std::result::Result<Vec<String>, ds::attribution::Refusal>,
    rejected: Option<&GrantCheck>,
    show_grant_detail: bool,
) -> String {
    match verdict {
        Err(refusal) if refusal.code == "grant" => {
            let reason = rejected.and_then(|check| match check {
                GrantCheck::Rejected { reason, .. } => Some(reason),
                _ => None,
            });
            let sentence = rejected
                .and_then(GrantCheck::rejection_sentence)
                .unwrap_or(refusal.why);
            // Grant diagnostics can include a grant prefix and a binding reference.
            let detail = show_grant_detail.then(|| format!(" ({sentence})"));
            let suffix = detail.as_deref().unwrap_or("");
            if reason.is_none_or(refused_for_runner_too) {
                format!("would be refused: grant{suffix}")
            } else {
                format!("claim unknown: this process cannot check the submitter's grant{suffix}")
            }
        }
        other => claim_forecast(other),
    }
}

/// Whether a grant rejection holds whichever process reads the record: it
/// was read and is revoked or expired (or its parent is).
// trace:BUG-2945 | ai:claude
fn refused_for_runner_too(reason: &GrantRejection) -> bool {
    match reason {
        GrantRejection::Revoked { .. } | GrantRejection::Expired { .. } => true,
        GrantRejection::Parent(inner) => refused_for_runner_too(inner),
        _ => false,
    }
}

/// The forecast to print when this process cannot observe the runner (a
/// sandboxed seat sees neither the runner nor a submitter's process, so its
/// own verdict would differ from the runner's): `None` when it can.
// trace:BUG-2579 | ai:claude
pub(crate) fn forecast_blind(runner: &ds::RunnerStatus) -> Option<String> {
    match runner {
        ds::RunnerStatus::Unknown(why) => Some(format!("claim unknown: {why}")),
        _ => None,
    }
}

/// What the runner would do with a queued job if it claimed it now.
// trace:BUG-2579 | ai:claude
pub(crate) fn claim_forecast(
    verdict: std::result::Result<Vec<String>, ds::attribution::Refusal>,
) -> String {
    match verdict {
        Ok(_) => "will run".to_string(),
        Err(refusal) => format!("would be refused: {}", refusal.code),
    }
}

// trace:TASK-4407 | ai:codex
#[derive(serde::Serialize)]
struct ShellListOutput<'a> {
    deputy: &'a str,
    queue_exists: bool,
    runner: Option<serde_json::Value>,
    paused: bool,
    jobs: Vec<serde_json::Value>,
}

pub(crate) fn list_runner_state(status: ds::RunnerStatus) -> (&'static str, Option<&'static str>) {
    use ds::RunnerStatus::*;
    match status {
        Live(_) | Legacy(_) => ("running", None),
        NotRunning | Dead(_) => ("not_running", None),
        Unknown(why) => ("unknown", Some(why)),
    }
}

/// [`list`] with the claim forecast injected: for each queued job, whether
/// its submitter still passes the claim-side checks, so a rotated seat can
/// tell which of its predecessor's jobs will run.
// trace:BUG-2579 | ai:claude
pub(crate) fn list_with(
    q: &Queue,
    a: &ShellListArgs,
    out: &mut dyn Write,
    forecast: &dyn Fn(&ds::ShellJob) -> String,
) -> Result<()> {
    // trace:TASK-4407 | ai:codex
    let path = q.root.display();
    let mut output = ShellListOutput {
        deputy: &q.name,
        queue_exists: match std::fs::read_dir(&q.root) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => bail!("Queue state unknown for {path}: {e}"),
        },
        runner: None,
        paused: false,
        jobs: Vec::new(),
    };
    if !output.queue_exists {
        if a.json {
            return Ok(serde_json::to_writer(out, &output)?);
        }
        writeln!(
            out,
            "script deputy {:?} has no queue yet (start it with `aida deputy shell run --name {}`)",
            q.name, q.name
        )?;
        return Ok(());
    }
    if !a.json {
        write_runner_status(q.runner_status(), out)?;
        // trace:STORY-2775 | ai:codex
        #[cfg(unix)]
        ds::supervisor::write_status(q, out)?;
    }
    if !a.json && q.paused() {
        writeln!(
            out,
            "PAUSED: claiming no new jobs (`aida deputy shell resume` at the operator's terminal)"
        )?;
    }
    let want = match a.state.as_deref() {
        None => None,
        Some(s @ ("queued" | "running" | "done" | "cancelled")) => Some(s.to_string()),
        Some(other) => {
            bail!("--state must be one of queued, running, done, cancelled (got {other:?})")
        }
    };
    let mut ids = q.queued_ids();
    ids.extend(q.job_ids());
    ids.sort();
    ids.dedup();
    ids.reverse();
    let mut shown = 0;
    for id in ids {
        if shown >= a.limit {
            break;
        }
        let Some(view) = q.locate(&id)? else {
            continue;
        };
        if want
            .as_deref()
            .is_some_and(|w| w != view.state.state.as_str())
        {
            continue;
        }
        shown += 1;
        if a.json {
            let job = view.job.as_ref();
            output.jobs.push(serde_json::json!({
                "id": id,
                "state": view.state.state.as_str(),
                "created_at": job.map(|j| j.created_at),
                "spec": job.and_then(|j| j.spec.as_deref()),
                "submitter": job.map(|j| &j.submitter.seat),
                "forecast": job.filter(|_| view.state.state == JobState::Queued).map(forecast),
                "started_at": view.state.started_at,
                "finished_at": view.state.finished_at,
                "exit_code": view.state.rc,
            }));
            continue;
        }
        let first = view
            .job
            .as_ref()
            .map(|j| j.script.lines().next().unwrap_or("").trim().to_string())
            .unwrap_or_else(|| "(unreadable)".into());
        let rc = view
            .state
            .rc
            .map(|rc| {
                format!(
                    "  rc {rc} ({})",
                    view.state.reason.as_deref().unwrap_or("-")
                )
            })
            .unwrap_or_default();
        let who = view
            .job
            .as_ref()
            .map(|j| j.submitter.actor())
            .unwrap_or_else(|| "?".into());
        let claim = match (&view.job, view.state.state == JobState::Queued) {
            (Some(job), true) => format!("  [{}]", forecast(job)),
            _ => String::new(),
        };
        writeln!(
            out,
            "  {id}  {:<9} {who}  {first}{rc}{claim}",
            view.state.state.as_str()
        )?;
    }
    // Show orphaned legacy jobs without rewriting their records.
    // trace:BUG-2625 TASK-4407 | ai:codex
    let mut fate = None;
    for id in q.legacy_job_ids().into_iter().rev() {
        if shown >= a.limit {
            break;
        }
        let Some(meta) = q.read_legacy_meta(&id) else {
            continue;
        };
        let mut status = ds::legacy::legacy_status(&meta).unwrap_or_else(|| "unknown".into());
        if status == "running" {
            let runner = fate.get_or_insert_with(|| q.legacy_runner_fate());
            if matches!(
                ds::legacy::judge(runner, q.legacy_written(&id, &meta)),
                ds::legacy::LegacyJobFate::Orphaned { .. }
            ) {
                status = ds::legacy::ABANDONED.into();
            }
        }
        if want.as_deref().is_some_and(|w| w != status) {
            continue;
        }
        if a.json {
            output.jobs.push(serde_json::json!({"id": id, "state": status, "created_at": null, "spec": null, "submitter": null, "forecast": null}));
        } else {
            writeln!(out, "  {id}  {status:<9} (legacy bash runner)")?;
        }
        shown += 1;
    }
    if a.json {
        let (state, detail) = list_runner_state(q.runner_status());
        output.runner = Some(serde_json::json!({"state": state, "detail": detail}));
        output.paused = q.paused();
        return Ok(serde_json::to_writer(out, &output)?);
    }
    if shown == 0 {
        writeln!(out, "  no jobs")?;
    }
    Ok(())
}
