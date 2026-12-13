//! `aida deputy` (hidden alias `aida runloop`): the operator's stand-in that
//! runs submitted jobs under the grant held by the operator's interactive
//! shell. The start path keeps aida's human-terminal check: it refuses without
//! a human TTY, under an agent or headless drain, outside the `aida()` shell
//! function, and without a seat grant. `submit` is the non-TTY side and never
//! gets the human-terminal attestation itself.
// trace:STORY-B6B1278890774EF993D2EBC327862470-099 | ai:claude

use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::io::{Read, Seek, Write};
use std::time::Duration;

#[path = "deputy_cmd_args.rs"]
pub(crate) mod deputy_cmd_args;
pub(crate) use deputy_cmd_args::*;

// trace:TASK-3448 | ai:codex
use crate::cmdkit::{CmdPolicy, CommandReg, Handler};
use crate::deputy::{self, policy, JobBody, JobRecord, LedgerRow, Spool};
use crate::stakeholder_role::StakeholderAction;

/// What the start path and the TTY-policy edits check about the caller.
/// Gathered by [`HumanTerminal::ambient`]; plain data so the refusal table is
/// unit-testable.
#[derive(Debug, Clone)]
pub(crate) struct HumanTerminal {
    /// stdin, stdout, stderr.
    pub ttys: [bool; 3],
    pub agent: bool,
    pub headless: bool,
    /// Running as (or under) a job of either deputy: `AIDA_DEPUTY_JOB` or
    /// `AIDA_DEPUTY_SHELL_JOB` is set.
    // trace:STORY-2338 | ai:claude
    pub in_deputy_job: bool,
    /// The `aida()` shell function routed this call.
    pub via_wrapper: bool,
    /// `AIDA_SHELL_WRAPPER`, the installed function's capability list.
    pub wrapper_marker: Option<String>,
}

impl HumanTerminal {
    pub(crate) fn ambient() -> Self {
        use crate::gate::kernel_deps as k;
        let set = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
        Self {
            ttys: [
                k::authority_stdin_is_terminal(),
                k::authority_stdout_is_terminal(),
                k::authority_stderr_is_terminal(),
            ],
            agent: set("AIDA_AGENT_TYPE"),
            headless: std::env::var("AIDA_HEADLESS").as_deref() == Ok("1"),
            in_deputy_job: set(deputy::JOB_ENV) || set(crate::deputy_shell::JOB_ENV),
            via_wrapper: std::env::var(deputy::VIA_WRAPPER_ENV).as_deref() == Ok("1"),
            wrapper_marker: std::env::var("AIDA_SHELL_WRAPPER").ok(),
        }
    }

    /// Why the deputy (or a TTY-policy edit) must not run here, if it must
    /// not. `need_wrapper` is false for `allow`/`deny`, which need the human
    /// terminal but not the shell function.
    pub(crate) fn refusal(&self, need_wrapper: bool) -> Option<String> {
        if self.in_deputy_job {
            return Some("this runs inside a deputy job; a job cannot start a deputy or change what may run on the operator's terminal".into());
        }
        if self.agent {
            return Some("this runs in an agent session (AIDA_AGENT_TYPE is set); only a person at their own terminal can do this".into());
        }
        if self.headless {
            return Some("this is a headless run (AIDA_HEADLESS=1); only a person at their own terminal can do this".into());
        }
        if self.ttys.iter().any(|t| !t) {
            return Some(
                "stdin, stdout and stderr must all be your terminal (nothing piped or redirected)"
                    .into(),
            );
        }
        if need_wrapper && !self.via_wrapper {
            let marker = self.wrapper_marker.as_deref();
            if marker.is_some() && !crate::shell_eval::marker_has_cap(marker, deputy::WRAPPER_CAP) {
                return Some("your `aida()` shell function predates `aida deputy`. Update it with `aida dev shell-init --install`, open a new shell (or source your shell profile again), then run `aida deputy`".into());
            }
            return Some("start it from your shell with `aida deputy`, so it runs under the `aida()` shell function and inherits that shell's grant (install the function with `aida dev shell-init --install`; `command aida deputy` bypasses it and is refused)".into());
        }
        None
    }
}

fn ambient_refusal(need_wrapper: bool) -> Option<String> {
    HumanTerminal::ambient().refusal(need_wrapper)
}

fn parse_secs(raw: &str, what: &str) -> Result<u64> {
    crate::presence::parse_duration_secs(raw)
        .with_context(|| format!("{what}: not a duration: {raw:?} (try 30m, 8h, 90s)"))
}

fn run_deputy(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> Result<()> {
    let args = <DeputyArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let mut out = std::io::stdout();
    match args.command {
        None => start(&args.start),
        Some(DeputyCommand::Run(a)) => start(&a),
        Some(DeputyCommand::Submit(a)) => {
            let spool = deputy::current_spool(&a.name)?;
            let requester = deputy::current_requester(a.spec.clone());
            let rc = submit(&spool, &a, requester, &mut out)?;
            out.flush()?;
            if rc != 0 {
                std::process::exit(rc.clamp(1, 255));
            }
            Ok(())
        }
        Some(DeputyCommand::Status(a)) => status(&deputy::current_spool(&a.name)?, &a, &mut out),
        Some(DeputyCommand::Log(a)) => log(&deputy::current_spool(&a.name)?, &a, &mut out),
        Some(DeputyCommand::Cancel(a)) => cancel(&deputy::current_spool(&a.name)?, &a, &mut out),
        Some(DeputyCommand::List(a)) => list(&deputy::current_spool(&a.name)?, &a, &mut out),
        Some(DeputyCommand::Allow(a)) => allow(&a),
        Some(DeputyCommand::Deny(a)) => deny(&a),
        Some(DeputyCommand::Policy(a)) => show_policy(&deputy::current_spool(&a.name)?),
        Some(DeputyCommand::Pause(a)) => pause(&deputy::current_spool(&a.name)?, &mut out),
        Some(DeputyCommand::Resume(a)) => resume_checked(
            &deputy::current_spool(&a.name)?,
            ambient_refusal(false),
            &mut out,
        ),
        // trace:STORY-2338 | ai:claude
        Some(DeputyCommand::Shell(a)) => crate::deputy_shell_cmd::run(a),
        Some(DeputyCommand::Ack(a)) => {
            let main = crate::worktree_gc::find_main_worktree_root()
                .context("aida deputy needs a git checkout")?;
            let session = std::env::var("AIDA_SESSION_ID")
                .ok()
                .filter(|s| !s.trim().is_empty());
            ack(&main, &a, session.as_deref(), &mut out)
        }
    }
}

#[cfg(not(unix))]
fn start(_a: &DeputyStartArgs) -> Result<()> {
    bail!("aida deputy needs a Unix terminal");
}

#[cfg(unix)]
fn start(a: &DeputyStartArgs) -> Result<()> {
    use crate::deputy::worker::{GrantState, WorkerConfig};
    use crate::gate::seat_authority::{grant_check, GrantCheck};
    use std::sync::{Arc, Mutex};

    if let Some(why) = ambient_refusal(true) {
        bail!("aida deputy refuses to start: {why}");
    }
    if a.workers == 0 || a.workers > 16 {
        bail!("--workers must be between 1 and 16");
    }
    let ttl = parse_secs(&a.ttl, "--ttl")?;
    let tty_idle = parse_secs(&a.tty_idle, "--tty-idle")?.max(1);
    let main = crate::worktree_gc::find_main_worktree_root()
        .context("aida deputy needs a git checkout")?;
    let grant = match grant_check(&main) {
        GrantCheck::Valid(g) => g,
        other => bail!(
            "aida deputy refuses to start: {}",
            other.rejection_sentence().unwrap_or_else(|| {
                "this shell holds no seat grant. Run `aida role enter <seat>` here first".into()
            })
        ),
    };
    let mut allow_exec = Vec::new();
    for p in &a.allow_exec {
        allow_exec.push(
            std::fs::canonicalize(p)
                .with_context(|| format!("--allow-exec {}: not found", p.display()))?,
        );
    }
    let spool = deputy::spool_for(&main, &a.name)?;
    spool.ensure()?;
    let lock_check = deputy::worker::acquire_lock(&spool)?;
    drop(lock_check); // run() takes it for good; this only fails fast before the banner

    let now = Utc::now();
    let mut pol = policy::load(&spool)?;
    pol.prune(now);
    for prefix in &a.allow_tty {
        let e = pol.allow(policy::parse_prefix(prefix), ttl, false, now)?;
        log_policy(&spool, &a.name, "allow", &e.label());
    }
    policy::save(&spool, &pol)?;

    let entries = pol.live_entries(now);
    let tty_policy = if entries.is_empty() {
        "no TTY entries".to_string()
    } else {
        entries
            .iter()
            .map(|entry| entry.label())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let left = crate::gate::seat_authority::format_remaining(grant.expires_at - now);
    // trace:STORY-2853 | ai:claude
    let startup = format!(
        "started command deputy {:?}, seats: submitters with spool access, policy: aida and {:?}, TTY: {}, {} worker(s), operator seat {} for {} (expires in {left}), spool {}",
        a.name, allow_exec, tty_policy, a.workers, grant.seat, grant.principal, spool.root.display()
    );
    let mandate = mandate_probe(a.keep_after_mandate, now);

    let main_for_probe = main.clone();
    let cache: Arc<Mutex<Option<(std::time::Instant, GrantState)>>> = Arc::new(Mutex::new(None));
    let probe = Arc::new(move || {
        let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, state)) = c.as_ref() {
            if at.elapsed() < Duration::from_secs(10) {
                return state.clone();
            }
        }
        let state = match grant_check(&main_for_probe) {
            GrantCheck::Valid(g) => GrantState::Valid {
                expires_at: Some(g.expires_at),
            },
            other => GrantState::Invalid(
                other
                    .rejection_sentence()
                    .unwrap_or_else(|| "the seat grant is gone or expired".into()),
            ),
        };
        *c = Some((std::time::Instant::now(), state.clone()));
        state
    });
    let cfg = WorkerConfig {
        name: a.name.clone(),
        progress: a.progress,
        startup,
        workers: a.workers,
        allow_exec,
        tty_idle: Duration::from_secs(tty_idle),
        poll: Duration::from_millis(500),
        grant: probe,
        mandate,
        mail_root: Some(main.clone()),
        max_jobs: None,
        aida_program: crate::resolve_aida_exe(),
        ready: deputy::ready::forge_probe(main.clone()),
    };
    let stop = std::sync::atomic::AtomicBool::new(false);
    deputy::worker::run(&spool, &cfg, &stop)?;
    Ok(())
}

/// The mandate tie-in: with a mandate active at start (and no
/// `--keep-after-mandate`), the probe reports once no mandate is active any
/// more, re-reading the mandate records at most every 10s (an expiry is seen
/// at once: it compares the clock). Prints the banner line.
// trace:STORY-B6B1278890774EF993D2EBC327862470-155 | ai:claude
#[cfg(unix)]
fn mandate_probe(
    keep_after_mandate: bool,
    now: chrono::DateTime<Utc>,
) -> deputy::worker::MandateProbe {
    mandate_probe_with(
        keep_after_mandate,
        now,
        std::sync::Arc::new(crate::gate::mandate::current_state),
    )
}

/// What [`mandate_probe`] reads the mandate records with; a test injects one.
pub(crate) type MandateStateFn =
    std::sync::Arc<dyn Fn() -> crate::gate::mandate::MandateState + Send + Sync>;

/// [`mandate_probe`] over an injected mandate reader.
// trace:STORY-B6B1278890774EF993D2EBC327862470-155 | ai:claude
#[cfg(unix)]
pub(crate) fn mandate_probe_with(
    keep_after_mandate: bool,
    _now: chrono::DateTime<Utc>,
    current_state: MandateStateFn,
) -> deputy::worker::MandateProbe {
    use crate::gate::mandate::MandateState;
    use std::sync::{Arc, Mutex};
    let MandateState::Active(m) = current_state() else {
        return deputy::worker::no_mandate_stop();
    };
    if keep_after_mandate {
        return deputy::worker::no_mandate_stop();
    }
    // Follow the mandate by id, not by the expiry seen at start: `aida
    // mandate renew` extends the same mandate in place, so a renewal moves
    // the stop point instead of ending the run at the old expiry.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-166.ac446b4b | ai:claude
    let id = m.id.clone();
    // (latest known expiry, last re-read: when and whether it still held)
    type Seen = (chrono::DateTime<Utc>, Option<(std::time::Instant, bool)>);
    let seen: Arc<Mutex<Seen>> = Arc::new(Mutex::new((m.expires_at, None)));
    Arc::new(move || {
        let now = Utc::now();
        let mut s = seen.lock().unwrap_or_else(|p| p.into_inner());
        let past_expiry = now >= s.0;
        let fresh = matches!(s.1, Some((at, _)) if at.elapsed() < Duration::from_secs(10));
        let last_held = s.1.map_or(true, |(_, h)| h);
        // Crossing the known expiry forces a re-read (a renewal may have
        // moved it); a fresh "no longer holds" is not re-read every call.
        let holds = if !fresh || (past_expiry && last_held) {
            let holds = match current_state() {
                MandateState::Active(cur) if cur.id == id && cur.expires_at > now => {
                    s.0 = cur.expires_at;
                    true
                }
                _ => false,
            };
            s.1 = Some((std::time::Instant::now(), holds));
            holds
        } else {
            last_held
        };
        if holds {
            return None;
        }
        Some(if now >= s.0 {
            format!("the mandate expired at {}", s.0.to_rfc3339())
        } else {
            "the mandate it started under was stopped".to_string()
        })
    })
}

/// `aida deputy pause`: no terminal needed, since pausing only takes
/// authority away. The deputy notices at its next scan.
// trace:STORY-B6B1278890774EF993D2EBC327862470-155 | ai:claude
pub(crate) fn pause(spool: &Spool, out: &mut dyn Write) -> Result<()> {
    if !spool.root.is_dir() {
        bail!("no deputy is set up at {}", spool.root.display());
    }
    let by = std::env::var("AIDA_SESSION_ID")
        .ok()
        .or_else(|| std::env::var("USER").ok());
    if spool.pause(by)? {
        writeln!(out, "deputy paused: it claims no new jobs; running jobs finish. Resume at your terminal with `aida deputy resume`.")?;
    } else {
        writeln!(out, "deputy already paused")?;
    }
    Ok(())
}

/// `aida deputy resume` as dispatched: resuming hands claim authority back,
/// so it refuses (leaving the pause marker in place) unless `refusal` (the
/// human-terminal check) is `None`.
// trace:STORY-B6B1278890774EF993D2EBC327862470-155 | ai:claude
pub(crate) fn resume_checked(
    spool: &Spool,
    refusal: Option<String>,
    out: &mut dyn Write,
) -> Result<()> {
    if let Some(why) = refusal {
        bail!("aida deputy resume refuses: {why}");
    }
    resume(spool, out)
}

/// `aida deputy resume`: the caller checked for a human terminal.
pub(crate) fn resume(spool: &Spool, out: &mut dyn Write) -> Result<()> {
    if spool.resume()? {
        writeln!(out, "deputy resumed: it claims jobs again at its next scan")?;
    } else {
        writeln!(out, "deputy was not paused")?;
    }
    Ok(())
}

/// `aida deputy ack`: acknowledge failed jobs. `--all` takes every failed
/// job `session` submitted (every one when there is no session). Inside a
/// session, an explicit id another session submitted is refused, so one
/// session cannot silence another's failure (or the operator's view of it);
/// the operator's own shell (no session) may acknowledge any.
// trace:STORY-B6B1278890774EF993D2EBC327862470-155 | ai:claude
pub(crate) fn ack(
    main: &std::path::Path,
    a: &DeputyAckArgs,
    session: Option<&str>,
    out: &mut dyn Write,
) -> Result<()> {
    let spool = deputy::spool_for(main, &a.name)?;
    let ids: Vec<String> = if a.all {
        deputy::unacked_failed_jobs(main, session)
            .into_iter()
            .filter(|j| j.deputy == a.name)
            .map(|j| j.id)
            .collect()
    } else {
        a.ids.clone()
    };
    let mut refused = 0usize;
    for id in &ids {
        match spool.locate(id)? {
            Some(("failed", _)) => {
                if let Some(me) = session {
                    let owner = std::fs::read(spool.job_path("failed", id))
                        .ok()
                        .and_then(|b| serde_json::from_slice::<JobRecord>(&b).ok())
                        .and_then(|r| r.requester.session_id);
                    if owner.as_deref() != Some(me) {
                        writeln!(
                            out,
                            "job {id}: submitted by {}, not this session; not acknowledged (the operator's shell can)",
                            owner.as_deref().unwrap_or("an unknown session")
                        )?;
                        refused += 1;
                        continue;
                    }
                }
                spool.acknowledge(id)?;
                writeln!(out, "job {id}: acknowledged")?;
            }
            Some((state, _)) => {
                writeln!(out, "job {id}: {state}, not failed; nothing to acknowledge")?
            }
            None => bail!("no job {id} in deputy {:?}", a.name),
        }
    }
    if ids.is_empty() {
        writeln!(out, "no failed jobs to acknowledge")?;
    }
    if refused > 0 {
        bail!("{refused} job(s) belong to another session and were not acknowledged");
    }
    Ok(())
}

fn log_policy(spool: &Spool, name: &str, event: &str, label: &str) {
    let mut row = LedgerRow::new(name, "-", "policy");
    row.summary = Some(format!("{event} {label}"));
    let _ = spool.ledger(&row);
}

/// Queue a job and print its id; with `--wait`, print its output and the
/// result line and return the job's rc (the caller exits with it). Writes
/// only under the spool's `incoming/`, the one place a contained session may
/// write, so the ledger's first row for the job is the deputy's `claimed`,
/// which names the requester.
pub(crate) fn submit(
    spool: &Spool,
    a: &DeputySubmitArgs,
    requester: deputy::Requester,
    out: &mut dyn Write,
) -> Result<i32> {
    submit_waiting(spool, a, requester, None, out)
}

/// [`submit`], with the job left waiting until ready when `wait` is given.
// trace:BUG-2952 | ai:claude
pub(crate) fn submit_waiting(
    spool: &Spool,
    a: &DeputySubmitArgs,
    requester: deputy::Requester,
    wait: Option<deputy::WaitUntilReady>,
    out: &mut dyn Write,
) -> Result<i32> {
    // A shell script is the script deputy's job (`aida deputy shell submit`).
    // trace:STORY-2338 | ai:claude
    if a.argv.is_empty() {
        bail!("give the job as `-- <command…>`; to run a shell script, use `aida deputy shell submit --file FILE`");
    }
    let body = JobBody::Argv(a.argv.clone());
    let timeout_secs = parse_secs(&a.timeout, "--timeout")?.max(1);
    let rec = JobRecord {
        id: deputy::new_job_id(),
        created_at: Utc::now(),
        requester,
        serial: a.serial.clone(),
        timeout_secs,
        sha256: body.digest(),
        body,
        delegation: None,
        wait_until_ready: wait,
        extra: Default::default(),
    };
    spool.submit(&rec)?;
    writeln!(out, "{}", rec.id)?;
    if let Some(w) = waiting_label(&rec).filter(|_| !a.wait) {
        eprintln!(
            "{w} in deputy {:?}. State: `aida deputy status {}`",
            a.name, rec.id
        );
        return Ok(0);
    }
    if !a.wait {
        eprintln!(
            "queued for deputy {:?}. Result: `aida deputy status {}`; output: `aida deputy log {}`",
            a.name, rec.id, rec.id
        );
        return Ok(0);
    }
    let limit = Duration::from_secs(timeout_secs + 600);
    let res = wait_for(spool, &rec.id, limit)?;
    if let Ok(mut f) = std::fs::File::open(&res.output) {
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        out.write_all(&buf)?;
    }
    writeln!(
        out,
        "job {}: rc {} ({}) — output: {}",
        res.id,
        res.rc,
        res.reason,
        res.output.display()
    )?;
    Ok(res.rc)
}

fn wait_for(spool: &Spool, id: &str, limit: Duration) -> Result<deputy::JobResult> {
    let begun = std::time::Instant::now();
    let mut last_note = std::time::Instant::now();
    loop {
        if let Some(r) = spool.read_result(id) {
            return Ok(r);
        }
        if begun.elapsed() > limit {
            bail!(
                "job {id} has no result after {}s; check `aida deputy status {id}` (is the deputy running?)",
                limit.as_secs()
            );
        }
        if last_note.elapsed() > Duration::from_secs(30) {
            let state = spool.locate(id)?.map(|(s, _)| s).unwrap_or("missing");
            eprintln!(
                "job {id}: still {state} after {}s",
                begun.elapsed().as_secs()
            );
            last_note = std::time::Instant::now();
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// "waiting on a prompt" when a running terminal job has gone quiet.
fn waiting_note(spool: &Spool, id: &str) -> Option<String> {
    spool.waiting(id).map(|w| {
        format!(
            "waiting on a prompt (no terminal output for {}s+, since {}); it keeps running until it ends or times out",
            w.idle_secs,
            w.since.format("%H:%M:%S UTC")
        )
    })
}

/// `waiting for PR #N at <head>, expires <when>` for a job that waits in
/// `incoming/` until its PR is ready; `None` for an ordinary queued job.
// trace:BUG-2952 | ai:claude
fn waiting_label(rec: &JobRecord) -> Option<String> {
    let w = rec.wait_until_ready.as_ref()?;
    let pr = deputy::ready::well_formed(rec).map_or("?".into(), |n| format!("#{n}"));
    let head = w.head.get(..12).unwrap_or(&w.head);
    let at = w.expires_at.format("%Y-%m-%d %H:%M UTC");
    Some(format!("waiting for PR {pr} at {head}, expires {at}"))
}

pub(crate) fn status(spool: &Spool, a: &DeputyIdArgs, out: &mut dyn Write) -> Result<()> {
    let Some((state, path)) = spool.locate(&a.id)? else {
        bail!("no job {} in deputy {:?}", a.id, a.name);
    };
    // trace:BUG-2952 | ai:claude
    let waiting = (state == "incoming")
        .then(|| deputy::read_job_file(&path, &a.id).ok())
        .flatten()
        .and_then(|rec| waiting_label(&rec));
    match &waiting {
        Some(w) => writeln!(out, "job {}: {w}", a.id)?,
        None => writeln!(out, "job {}: {state}", a.id)?,
    }
    if state == "running" {
        if let Some(note) = waiting_note(spool, &a.id) {
            writeln!(out, "  state:     {note}")?;
        }
    }
    if state != "done" && state != "failed" && spool.cancel_requested(&a.id) {
        writeln!(out, "  cancel:    requested")?;
    }
    if let Ok(rec) = std::fs::read(&path)
        .map_err(anyhow::Error::from)
        .and_then(|b| serde_json::from_slice::<JobRecord>(&b).map_err(Into::into))
    {
        writeln!(out, "  command:   {}", rec.body.summary())?;
        writeln!(
            out,
            "  requester: session {} · role {} · seat {}{}",
            rec.requester.session_id.as_deref().unwrap_or("?"),
            rec.requester.role.as_deref().unwrap_or("?"),
            rec.requester.seat.as_deref().unwrap_or("?"),
            if rec.requester.grant_verified {
                " (grant verified)"
            } else {
                ""
            }
        )?;
        writeln!(out, "  submitted: {}", rec.created_at.to_rfc3339())?;
    }
    if let Some(r) = spool.read_result(&a.id) {
        writeln!(out, "  rc:        {} ({})", r.rc, r.reason)?;
        if state == "failed" {
            writeln!(
                out,
                "  ack:       {}",
                if spool.acknowledged(&a.id) {
                    "acknowledged".to_string()
                } else {
                    format!("listed in `aida awaiting` until `aida deputy ack {}`", a.id)
                }
            )?;
        }
        writeln!(out, "  terminal:  {}", if r.tty { "yes" } else { "no" })?;
        writeln!(out, "  output:    {}", r.output.display())?;
    } else if state == "running" {
        writeln!(out, "  output:    {}", spool.out_path(&a.id).display())?;
    }
    Ok(())
}

pub(crate) fn log(spool: &Spool, a: &DeputyLogArgs, out: &mut dyn Write) -> Result<()> {
    if spool.locate(&a.id)?.is_none() {
        bail!("no job {} in deputy {:?}", a.id, a.name);
    }
    let path = spool.out_path(&a.id);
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
        if !a.follow || spool.read_result(&a.id).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if a.follow {
        if let Some(r) = spool.read_result(&a.id) {
            eprintln!("job {}: rc {} ({})", r.id, r.rc, r.reason);
        }
    }
    Ok(())
}

/// Ask the deputy to cancel a queued or running job. The request is a file
/// under `incoming/` (the only part of the spool a contained session may
/// write); the deputy acts on it at its next scan.
pub(crate) fn cancel(spool: &Spool, a: &DeputyIdArgs, out: &mut dyn Write) -> Result<()> {
    match spool.locate(&a.id)? {
        None => bail!("no job {} in deputy {:?}", a.id, a.name),
        Some((state @ ("incoming" | "running"), _)) => {
            spool.request_cancel(&a.id)?;
            let when = if state == "incoming" {
                "before it runs"
            } else {
                "shortly"
            };
            writeln!(
                out,
                "job {}: cancel requested; the deputy stops it {when}",
                a.id
            )?;
        }
        Some((state, _)) => writeln!(out, "job {}: already {state}", a.id)?,
    }
    Ok(())
}

pub(crate) fn list(spool: &Spool, a: &DeputyListArgs, out: &mut dyn Write) -> Result<()> {
    if !spool.root.exists() {
        writeln!(
            out,
            "deputy {:?} has no spool yet (start it with `aida deputy`)",
            a.name
        )?;
        return Ok(());
    }
    if let Some(p) = spool.paused() {
        writeln!(
            out,
            "PAUSED{}: claiming no new jobs (`aida deputy resume` at the operator's terminal)",
            p.at.map(|t| format!(" since {}", t.format("%H:%M:%S UTC")))
                .unwrap_or_default()
        )?;
    }
    let states: Vec<&str> = match &a.state {
        Some(s) if deputy::STATES.contains(&s.as_str()) => vec![s.as_str()],
        Some(s) => bail!("--state must be one of incoming, running, done, failed (got {s:?})"),
        None => deputy::STATES.to_vec(),
    };
    for state in states {
        let mut ids = spool.list_ids(state);
        ids.reverse();
        writeln!(out, "{state} ({}):", ids.len())?;
        for id in ids.into_iter().take(a.limit) {
            let rec = std::fs::read(spool.job_path(state, &id))
                .ok()
                .and_then(|b| serde_json::from_slice::<JobRecord>(&b).ok());
            let summary = rec
                .as_ref()
                .map(|r| r.body.summary())
                .unwrap_or_else(|| "(unreadable)".into());
            // trace:BUG-2952 | ai:claude
            let summary = match rec.as_ref().filter(|_| state == "incoming") {
                Some(r) => waiting_label(r).map_or(summary.clone(), |w| format!("{w}  {summary}")),
                None => summary,
            };
            let rc = spool
                .read_result(&id)
                .map(|r| format!("  rc {} ({})", r.rc, r.reason))
                .unwrap_or_default();
            let waiting = if state == "running" && spool.waiting(&id).is_some() {
                "  (waiting on a prompt)"
            } else {
                ""
            };
            writeln!(out, "  {id}  {summary}{rc}{waiting}")?;
        }
    }
    Ok(())
}

fn allow(a: &DeputyAllowArgs) -> Result<()> {
    if let Some(why) = ambient_refusal(false) {
        bail!("aida deputy allow refuses: {why}");
    }
    let ttl = parse_secs(&a.ttl, "--ttl")?;
    let spool = deputy::current_spool(&a.name)?;
    spool.ensure()?;
    let now = Utc::now();
    let mut pol = policy::load(&spool)?;
    pol.prune(now);
    let e = pol.allow(policy::parse_prefix(&a.prefix), ttl, a.single_use, now)?;
    policy::save(&spool, &pol)?;
    log_policy(&spool, &a.name, "allow", &e.label());
    println!(
        "[{}] {} may run on a terminal until {}",
        e.id,
        e.label(),
        e.expires_at.to_rfc3339()
    );
    Ok(())
}

fn deny(a: &DeputyDenyArgs) -> Result<()> {
    if let Some(why) = ambient_refusal(false) {
        bail!("aida deputy deny refuses: {why}");
    }
    let spool = deputy::current_spool(&a.name)?;
    let mut pol = policy::load(&spool)?;
    let n = pol.deny(&a.entry);
    policy::save(&spool, &pol)?;
    log_policy(&spool, &a.name, "deny", &a.entry);
    println!("removed {n} TTY entr{}", if n == 1 { "y" } else { "ies" });
    Ok(())
}

fn show_policy(spool: &Spool) -> Result<()> {
    let pol = policy::load(spool)?;
    let now = Utc::now();
    let live = pol.live_entries(now);
    if live.is_empty() {
        println!("no live TTY entries: every job runs without a terminal");
    }
    for e in live {
        println!(
            "[{}] {}  until {}{}",
            e.id,
            e.label(),
            e.expires_at.to_rfc3339(),
            if e.single_use { " (single use)" } else { "" }
        );
    }
    Ok(())
}

// The deputy touches only its own spool, never the requirement store.
// trace:STORY-B6B1278890774EF993D2EBC327862470-099 | ai:claude
pub(crate) static DEPUTY: CommandReg = CommandReg {
    name: "deputy",
    help_after: "gate",
    command: <DeputyArgs as clap::CommandFactory>::command,
    policy: |_| CmdPolicy {
        stakeholder: StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: false,
    },
    run: Handler::Early(run_deputy),
};
