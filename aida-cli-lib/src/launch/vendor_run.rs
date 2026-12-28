//! `aida vendor run`: one model vendor call under limits, as versioned JSON.
//!
//! Engine, because it is the one place that starts a vendor with a sign-in
//! under limits (ADR-602 point 1): a copy elsewhere would miss a security
//! correction. This command and the reviewer check the call before starting it
//! through `RunnerCall::run_guarded`.
// trace:STORY-3966 | ai:claude
// trace:STORY-3966 | ai:codex

use super::review_runner::{
    not_cancelled, stderr_tail, Cancelled, DeadlineExceeded, RunGuard, RunnerCall,
    RunnerExitFailure, SignIn, STDERR_CAP, STDOUT_CAP,
};
use super::review_tuning;
use crate::cmdkit::{CmdPolicy, CommandReg, DispatchCtx, Handler};
use crate::forwarded_signals::{reraise, take_since, Forwarding};
use crate::vendors::review_runner::{review_vendor, AuthRequired, QuotaExceeded};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "vendor_check.rs"]
mod vendor_check;
#[path = "vendor_run_args.rs"]
mod vendor_run_args;
use vendor_run_args::{VendorArgs, VendorCommand};

const SCHEMA: u32 = 1;
const REQUEST_MAX: u64 = 16 << 20;
/// Equal to the reviewer's own deadline; a test holds the two together.
const DEADLINE_MAX: Duration = Duration::from_secs(15 * 60);
const SANDBOX_CHECK_MAX: Duration = Duration::from_secs(20);
const SIGN_IN_CHECK_MAX: Duration = Duration::from_secs(20);
/// Far above the one path that a `.git` or `commondir` file holds.
const GIT_POINTER_MAX: u64 = 64 << 10;
/// The reader of stdout is gone. Clear of every [`Outcome::exit_code`].
const READER_GONE: i32 = 15;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    schema: u32,
    vendor: String,
    pass: String,
    prompt: String,
    checkout: Option<PathBuf>,
    deadline_ms: u64,
    stdout_max: Option<u64>,
    stderr_max: Option<u64>,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Completed,
    Refused,
    SignedOut,
    UsageLimit,
    TimedOut,
    VendorError,
}

impl Outcome {
    /// Part of the interface, and clear of 1, 2 and 101 (errors of aida itself).
    fn exit_code(self) -> i32 {
        match self {
            Outcome::Completed => 0,
            Outcome::Refused => 10,
            Outcome::SignedOut => 11,
            Outcome::UsageLimit => 12,
            Outcome::TimedOut => 13,
            Outcome::VendorError => 14,
        }
    }
}

/// Every field is always present; what does not apply is null.
#[derive(Debug, Serialize)]
pub(crate) struct Answer {
    schema: u32,
    outcome: Outcome,
    text: Option<String>,
    redacted: u64,
    vendor: Option<&'static str>,
    program: Option<PathBuf>,
    detail: Option<String>,
    stream: Option<&'static str>,
    sign_in: Option<&'static str>,
    elapsed_ms: u64,
}

/// What a run takes from its process, passed in so that `execute` reads none.
pub(crate) struct RunEnvironment {
    pub vars: Vec<(OsString, OsString)>,
    /// The real current folder, never PWD or a git variable.
    pub start_dir: PathBuf,
    /// The deadline counts from here.
    pub started: Instant,
}

/// Run `request`. Prints nothing, installs no signal handler and changes no
/// process-wide state, so the reviewer can call it in its own process. Once
/// `cancel` is set the vendor ends, or is not started, and there is no answer.
/// A vendor without bubblewrap ends with the calling thread.
pub(crate) fn execute(
    request: Result<Request>,
    environment: &RunEnvironment,
    cancel: Option<&AtomicBool>,
) -> Result<Answer, Cancelled> {
    execute_within(request, environment, cancel, SIGN_IN_CHECK_MAX)
}

fn execute_within(
    request: Result<Request>,
    environment: &RunEnvironment,
    cancel: Option<&AtomicBool>,
    sign_in_max: Duration,
) -> Result<Answer, Cancelled> {
    let (mut guard, mut vendor) = (guarded(cancel, Vec::new()), None);
    let result = request.and_then(|r| run(&r, environment, &mut guard, &mut vendor, sign_in_max));
    let mut secrets = RunnerCall::env_secrets(&environment.vars);
    secrets.append(&mut guard.secrets);
    let redact = |text: &str| super::vendor_redact::redact_all_forms(text, &secrets);
    let mut answer = Answer {
        schema: SCHEMA,
        outcome: Outcome::Completed,
        text: None,
        redacted: 0,
        vendor,
        program: guard.program,
        detail: None,
        stream: None,
        sign_in: None,
        elapsed_ms: 0,
    };
    match result {
        Ok(text) => {
            let (text, places) = redact(&text);
            (answer.text, answer.redacted) = (Some(text), places);
        }
        Err(e) if e.is::<Cancelled>() => return Err(Cancelled),
        Err(e) => {
            // `said` is the vendor's own explanation, already redacted and cut.
            let said = if let Some(e) = e.downcast_ref::<AuthRequired>() {
                answer.sign_in = Some(e.sign_in);
                Some((Outcome::SignedOut, &e.stderr))
            } else if let Some(e) = e.downcast_ref::<QuotaExceeded>() {
                Some((Outcome::UsageLimit, &e.detail))
            } else {
                let exit = e.downcast_ref::<RunnerExitFailure>();
                exit.map(|e| (Outcome::VendorError, &e.detail))
            };
            let (outcome, detail) = match said {
                Some((outcome, said)) => {
                    answer.stream = guard.stream;
                    (outcome, said.clone())
                }
                None => {
                    let outcome = if e.downcast_ref::<DeadlineExceeded>().is_some() {
                        Outcome::TimedOut
                    } else if answer.program.is_some() {
                        Outcome::VendorError
                    } else {
                        Outcome::Refused
                    };
                    (outcome, stderr_tail(redact(&format!("{e:#}")).0.as_bytes()))
                }
            };
            (answer.outcome, answer.detail) = (outcome, Some(detail));
        }
    }
    answer.elapsed_ms = environment.started.elapsed().as_millis() as u64;
    Ok(answer)
}

fn run(
    request: &Request,
    environment: &RunEnvironment,
    guard: &mut RunGuard<'_>,
    vendor: &mut Option<&'static str>,
    sign_in_max: Duration,
) -> Result<String> {
    ensure!(request.schema == SCHEMA, "schema must be {SCHEMA}");
    let agent = review_vendor(&request.vendor)?;
    let plain = |c: char| c.is_ascii_alphanumeric() || " ._-".contains(c);
    ensure!(
        (1..=64).contains(&request.pass.len()) && request.pass.chars().all(plain),
        "pass must be 1 to 64 plain characters (letters, digits, space, `.`, `_`, `-`)"
    );
    let deadline_max = DEADLINE_MAX.as_millis() as u64;
    let deadline = within("deadline_ms", Some(request.deadline_ms), deadline_max)?;
    let stdout_cap = within("stdout_max", request.stdout_max, STDOUT_CAP as u64)? as usize;
    let stderr_cap = within("stderr_max", request.stderr_max, STDERR_CAP as u64)? as usize;
    let (model, effort) = (request.model.as_deref(), request.effort.as_deref());
    let blank = |v: Option<&str>| v.is_some_and(|v| v.trim().is_empty());
    ensure!(
        !blank(model) && !blank(effort),
        "model and effort must not be empty"
    );
    let tuning = review_tuning::resolve(Some(agent), &[("effort", effort)], &[("model", model)])?;
    let (forbidden, checkout, _empty) =
        places(&environment.start_dir, request.checkout.as_deref())?;
    guard.forbidden = forbidden;
    let cutoff = environment.started + Duration::from_millis(deadline);
    let left = || cutoff.saturating_duration_since(Instant::now());
    let call = RunnerCall {
        agent: Some(agent),
        checkout: &checkout,
        parent_env: &environment.vars,
        pass: &request.pass,
        deadline: left(),
        stdout_cap,
        stderr_cap,
        sign_in_elapsed: None,
        tuning,
    };
    *vendor = Some(call.vendor().map_or("custom", |agent| agent.program));
    not_cancelled(guard.cancel)?;
    let checked = call.sandbox_check_outside(SANDBOX_CHECK_MAX, &guard.forbidden, Some(cutoff));
    // The check may have taken long; nothing is staged for a caller that left.
    not_cancelled(guard.cancel)?;
    let late = || DeadlineExceeded(Duration::from_millis(deadline));
    if left().is_zero() {
        return Err(late().into());
    }
    checked?;
    start(
        &call,
        &request.prompt,
        Some(cutoff),
        late(),
        sign_in_max,
        guard,
    )
}

/// Check sign-in before starting the vendor under the caller's guard.
// trace:STORY-3966 | ai:codex
fn start(
    call: &RunnerCall<'_>,
    prompt: &str,
    cutoff: Option<Instant>,
    late: DeadlineExceeded,
    sign_in_max: Duration,
    guard: &mut RunGuard<'_>,
) -> Result<String> {
    // A signed-out codex would retry until the deadline. The probe reports into
    // a guard of its own: only where its answer is the last one does it count.
    let mut probe = RunGuard {
        cancel: guard.cancel,
        die_with_parent: guard.die_with_parent,
        forbidden: guard.forbidden.clone(),
        ..RunGuard::default()
    };
    let limit = cutoff.map_or(sign_in_max, |end| {
        sign_in_max.min(end.saturating_duration_since(Instant::now()))
    });
    let state = call.sign_in_state(limit, cutoff, &mut probe);
    guard.secrets.append(&mut probe.secrets);
    not_cancelled(guard.cancel)?;
    match state {
        // Unclear: the run itself reports a real failure, a refusal too.
        SignIn::NotNeeded | SignIn::SignedIn | SignIn::Unclear(_) => {}
        SignIn::SignedOut(signed_out) => {
            (guard.program, guard.stream) = (probe.program, probe.stream);
            return Err(signed_out.into());
        }
        SignIn::NoAnswer if cutoff.is_some_and(|end| Instant::now() >= end) => {
            return Err(late.into());
        }
        SignIn::NoAnswer => {
            (guard.program, guard.stream) = (probe.program, probe.stream);
            let name = call.label();
            bail!("{name} did not answer its sign-in check within {limit:?}");
        }
    }
    call.run_guarded(prompt, cutoff, guard)
}

/// Check and run a reviewer call, returning the vendor's text as given.
// trace:STORY-3966 | ai:codex
pub(super) fn run_review(
    call: &RunnerCall<'_>,
    prompt: &str,
    cutoff: Option<Instant>,
) -> Result<String> {
    let started = Instant::now();
    // Round up so sub-millisecond limits stay positive and anything above
    // the allowance is refused. Keep the caller's exact duration for the run.
    let deadline_ms =
        u64::try_from(call.deadline.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX);
    within(
        "deadline_ms",
        Some(deadline_ms),
        DEADLINE_MAX.as_millis() as u64,
    )?;
    within(
        "stdout_max",
        Some(call.stdout_cap as u64),
        STDOUT_CAP as u64,
    )?;
    within(
        "stderr_max",
        Some(call.stderr_cap as u64),
        STDERR_CAP as u64,
    )?;
    // trace:STORY-3966 | ai:codex
    let budget = call
        .deadline
        .saturating_sub(call.sign_in_elapsed.unwrap_or_default());
    let end = started + budget;
    let cutoff = cutoff.map_or(end, |earlier| earlier.min(end));
    let late = DeadlineExceeded(call.deadline);
    if Instant::now() >= cutoff {
        return Err(late.into());
    }
    let mut guard = RunGuard {
        forbidden: start_repository(&std::env::current_dir()?)?,
        ..RunGuard::default()
    };
    if call.sign_in_elapsed.is_some() {
        return call.run_guarded(prompt, Some(cutoff), &mut guard);
    }
    start(
        call,
        prompt,
        Some(cutoff),
        late,
        SIGN_IN_CHECK_MAX.min(call.deadline),
        &mut guard,
    )
}

/// What a run of this command adds to a vendor call: the cancel, an end with
/// the starting thread, all forms of a secret, and `forbidden`.
fn guarded(cancel: Option<&AtomicBool>, forbidden: Vec<PathBuf>) -> RunGuard<'_> {
    let (all_forms, die_with_parent) = (true, true);
    RunGuard {
        cancel,
        die_with_parent,
        forbidden,
        all_forms,
        ..RunGuard::default()
    }
}

/// The folders that may not hold the program, bwrap or the sign-in: the
/// repository around `start`, and `checkout`, which only adds one. Without a
/// checkout an empty folder stands in for it and forbids nothing.
fn places(
    start: &Path,
    checkout: Option<&Path>,
) -> Result<(Vec<PathBuf>, PathBuf, tempfile::TempDir)> {
    let forbidden = start_repository(start)?;
    let empty = tempfile::tempdir()?;
    let checkout = match checkout {
        Some(dir) => {
            ensure!(
                dir.is_absolute(),
                "checkout must be an absolute path, not `{}`",
                dir.display()
            );
            let dir = dir.canonicalize().context("checkout cannot be read")?;
            ensure!(dir.is_dir(), "checkout must be a folder");
            dir
        }
        None => empty.path().to_owned(),
    };
    Ok((forbidden, checkout, empty))
}

/// `asked`, or `max` when absent. Too large is refused, never cut, so that the
/// caller notices.
fn within(field: &str, asked: Option<u64>, max: u64) -> Result<u64> {
    let value = asked.unwrap_or(max);
    ensure!((1..=max).contains(&value), "{field} must be 1 to {max}");
    Ok(value)
}

/// The work tree and the git folders of the repository around `start`, found on
/// disk only: the caller controls GIT_DIR, GIT_WORK_TREE and PWD. Empty outside
/// of a repository. A broken `.git` is forbidden too and the walk goes on.
pub(super) fn start_repository(start: &Path) -> Result<Vec<PathBuf>> {
    let start = start.canonicalize();
    let start = start.context("the current folder cannot be read")?;
    let is_git_folder = |dir: &Path| {
        dir.join("HEAD").is_file()
            && (dir.join("objects").is_dir() || dir.join("commondir").is_file())
    };
    let mut found = Vec::new();
    for tree in start.ancestors() {
        let entry = tree.join(".git");
        let linked = entry.symlink_metadata().is_ok();
        if !linked && !is_git_folder(tree) {
            continue;
        }
        found.push(tree.to_owned());
        let mut git = if linked { entry } else { tree.to_owned() };
        if let Some(dir) =
            git_pointer(&git)?.and_then(|raw| Some(tree.join(raw.strip_prefix("gitdir:")?.trim())))
        {
            git = dir;
        }
        if let Some(common) = git_pointer(&git.join("commondir"))? {
            found.extend(git.join(common.trim()).canonicalize());
        }
        found.extend(git.canonicalize());
        if linked && is_git_folder(&git) {
            break;
        }
    }
    Ok(found)
}

/// The text of a `.git` or `commondir` file; `None` for a folder, or where
/// nothing can be read. A pipe, socket, device or oversized file is refused:
/// reading it could wait for ever, before any deadline counts.
// trace:STORY-3966 | ai:codex
fn git_pointer(path: &Path) -> Result<Option<String>> {
    use std::io::ErrorKind::{NotADirectory as NotDir, NotFound, PermissionDenied as Denied};
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    let opened = options
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        // A socket cannot be opened at all.
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
            bail!("{} is not a regular file", path.display())
        }
        // Ignore inaccessible ancestors up to root. Their trees and .git paths stay forbidden.
        Err(e) if matches!(e.kind(), NotFound | NotDir | Denied) => return Ok(None),
        Err(e) => bail!("cannot open {}: {e}", path.display()),
    };
    let kind = file.metadata()?;
    if kind.is_dir() {
        return Ok(None);
    }
    ensure!(kind.is_file(), "{} is not a regular file", path.display());
    read_git_pointer(path, file)
}

/// Reads a pointer of at most `GIT_POINTER_MAX` bytes. trace:STORY-3966 | ai:codex
fn read_git_pointer(path: &Path, input: impl Read) -> Result<Option<String>> {
    let mut raw = Vec::new();
    let read = input.take(GIT_POINTER_MAX + 1).read_to_end(&mut raw);
    read.map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
    ensure!(
        raw.len() as u64 <= GIT_POINTER_MAX,
        "{} is larger than {GIT_POINTER_MAX} bytes",
        path.display()
    );
    Ok(String::from_utf8(raw).ok())
}

/// One JSON object of at most `REQUEST_MAX` bytes.
fn read_request(input: impl Read) -> Result<Request> {
    let mut raw = Vec::new();
    let read = input.take(REQUEST_MAX + 1).read_to_end(&mut raw);
    read.context("the request cannot be read")?;
    ensure!(
        raw.len() as u64 <= REQUEST_MAX,
        "the request is larger than {REQUEST_MAX} bytes"
    );
    // serde would also take the fields as a bare JSON array.
    ensure!(
        raw.trim_ascii_start().starts_with(b"{"),
        "the request must be one JSON object"
    );
    serde_json::from_slice(&raw).context("bad request")
}

/// The flag that is set once a signal newer than `seen` arrives, or once the
/// reader of stdout is gone if stdout is a pipe. Its thread ends with the process.
fn watch_caller(mut seen: [usize; 3]) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    std::thread::spawn(move || {
        // SAFETY: fstat(2) writes only into `stat`, which may be all zero.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let known = unsafe { libc::fstat(libc::STDOUT_FILENO, &mut stat) } == 0;
        let pipe = known && stat.st_mode & libc::S_IFMT == libc::S_IFIFO;
        // poll(2) skips a negative descriptor and only waits.
        let fd = if pipe { libc::STDOUT_FILENO } else { -1 };
        let (events, revents) = (0, 0);
        let mut out = libc::pollfd {
            fd,
            events,
            revents,
        };
        while out.revents & libc::POLLERR == 0 && take_since(&mut seen).is_none() {
            // SAFETY: one valid pollfd that outlives the call.
            unsafe { libc::poll(&mut out, 1, 20) };
        }
        flag.store(true, SeqCst);
    });
    cancel
}

fn run_vendor(matches: &clap::ArgMatches, _ctx: &DispatchCtx) -> Result<()> {
    let started = Instant::now();
    let command = <VendorArgs as clap::FromArgMatches>::from_arg_matches(matches)?.inner;
    // trace:BUG-2967 | ai:codex
    if let VendorCommand::List { json } = command {
        let list = vendor_check::list();
        return if json {
            print(&list.discovery_json(), 0)
        } else {
            print(&list, 0)
        };
    }
    let environment = RunEnvironment {
        vars: aida_core::exec_context::Environment::capture().to_pairs(),
        start_dir: std::env::current_dir().unwrap_or_default(),
        started,
    };
    match command {
        VendorCommand::Check {
            vendor,
            checkout,
            json,
        } => answer_caller(
            |cancel| vendor_check::check(&vendor, checkout.as_deref(), &environment, cancel),
            |answer| {
                let code = answer.outcome.exit_code();
                if json {
                    print(&answer.discovery_json(), code)
                } else {
                    print(&answer, code)
                }
            },
        ),
        _ => {
            // Until the request is here no vendor runs, and a signal ends this
            // process as usual: a handler would swallow it and the read would go on.
            let request = read_request(std::io::stdin().lock());
            answer_caller(
                |cancel| execute(request, &environment, cancel),
                |answer| print(&answer, answer.outcome.exit_code()),
            )
        }
    }
}

/// `work` under the signal handlers and the watch of stdout; then its answer,
/// or none once the caller cancelled.
fn answer_caller<T>(
    work: impl FnOnce(Option<&AtomicBool>) -> Result<T, Cancelled>,
    emit: impl FnOnce(T) -> Result<()>,
) -> Result<()> {
    let handlers = Forwarding::install().context("the signal handlers cannot be installed")?;
    let mut seen = handlers.seen;
    let cancel = watch_caller(seen);
    let answer = work(Some(&cancel));
    // Before the answer is written: a write into a full pipe is restarted after
    // a handled signal, and would wait for its reader for ever.
    drop(handlers);
    if let Some(signal) = take_since(&mut seen) {
        reraise(signal);
        // Only where a handler from before ours returned.
        std::process::exit(128 + signal);
    }
    // No signal came, so a set flag means that the reader is gone.
    let Some(answer) = answer.ok().filter(|_| !cancel.load(SeqCst)) else {
        std::process::exit(READER_GONE)
    };
    emit(answer)
}

fn print(answer: &impl Serialize, code: i32) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", serde_json::to_string(answer)?)?;
    out.flush()?;
    std::process::exit(code)
}

pub(crate) static VENDOR: CommandReg = CommandReg {
    name: "vendor",
    help_after: "review",
    command: <VendorArgs as clap::CommandFactory>::command,
    // Touches no store and needs no seat; stdin is the request, not an answer
    // to the role prompt.
    policy: |_| CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Read,
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: false,
    },
    run: Handler::Early(run_vendor),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_3001_run_help_explains_prompt_and_checkout() {
        let mut vendor = (VENDOR.command)();
        let run = vendor.find_subcommand_mut("run").unwrap();
        let help = run.render_long_help().to_string();
        assert!(help.contains("is given only `prompt`"));
        assert!(help.contains("is not given to the vendor"));
    }

    #[test]
    fn story3966_git_pointer_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".git");
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let error = git_pointer(&path).unwrap_err().to_string();
        assert_eq!(error, format!("{} is not a regular file", path.display()));
    }

    #[test]
    fn story3966_git_pointer_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".git");
        let mut raw = "x".repeat(GIT_POINTER_MAX as usize);
        std::fs::write(&path, &raw).unwrap();
        assert_eq!(git_pointer(&path).unwrap().as_deref(), Some(raw.as_str()));
        raw.push('x');
        std::fs::write(&path, &raw).unwrap();
        assert!(git_pointer(&path).is_err());
    }

    #[test]
    fn story3966_git_pointer_reader_size() {
        let raw = vec![b'x'; GIT_POINTER_MAX as usize + 1];
        assert!(read_git_pointer(Path::new(".git"), raw.as_slice()).is_err());
    }

    #[test]
    fn story3966_git_pointer_reader_error() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("test read error"))
            }
        }
        let input = std::io::repeat(b'x').take(1).chain(Broken);
        let error = read_git_pointer(Path::new(".git"), input).unwrap_err();
        assert_eq!(error.to_string(), "cannot read .git: test read error");
    }

    #[test]
    fn story3966_git_pointer_symlink_loop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".git");
        std::os::unix::fs::symlink(".git", &path).unwrap();
        let error = start_repository(dir.path()).unwrap_err().to_string();
        let reason = std::io::Error::from_raw_os_error(libc::ELOOP);
        assert_eq!(error, format!("cannot open {}: {reason}", path.display()));
    }

    #[test]
    fn story3966_git_pointer_absent_unreadable_or_non_utf8() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".git");
        assert_eq!(git_pointer(&path).unwrap(), None);
        std::fs::write(&path, [0xff]).unwrap();
        assert_eq!(git_pointer(&path).unwrap(), None);
        assert_eq!(git_pointer(&path.join("commondir")).unwrap(), None);
        // SAFETY: geteuid reads the current process's effective user ID.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0)).unwrap();
            assert_eq!(git_pointer(&path).unwrap(), None);
        }
    }

    fn execute(request: Result<Request>, environment: &RunEnvironment) -> Answer {
        super::execute(request, environment, None).unwrap()
    }

    /// `tool` as the custom program, or the vendors in `dir/bin`; started in `/`.
    fn environment(dir: &Path, tool: Option<&Path>) -> RunEnvironment {
        let path = format!("{}/bin:/usr/bin:/bin", dir.display());
        let mut vars: Vec<(OsString, OsString)> =
            vec![("PATH".into(), path.into()), ("HOME".into(), dir.into())];
        vars.extend(tool.map(|tool| ("AIDA_REVIEW_RUNNER_CMD".into(), tool.into())));
        RunEnvironment {
            vars,
            start_dir: "/".into(),
            started: Instant::now(),
        }
    }

    fn ask(vendor: usize, checkout: Option<&Path>) -> Result<Request> {
        let vendor = crate::vendors::review_runner::REVIEW_VENDORS[vendor].program;
        let text = serde_json::json!({"schema": 1, "vendor": vendor, "pass": "p",
            "prompt": "", "deadline_ms": 60000, "checkout": checkout});
        read_request(text.to_string().as_bytes())
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The parent-death signal belongs to the starting thread, so a worker
    /// thread has to keep its vendor whole; a flag from elsewhere ends it.
    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_a_worker_thread_keeps_its_vendor_until_the_flag_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let (tool, pid) = (dir.path().join("tool"), dir.path().join("pid"));
        let start = |cancel: Arc<AtomicBool>| {
            let environment = environment(dir.path(), Some(&tool));
            std::thread::spawn(move || super::execute(ask(0, None), &environment, Some(&cancel)))
        };
        crate::test_exec::write_executable(&tool, "#!/bin/sh\necho a; sleep 1; echo b\n");
        let answer = start(Arc::default()).join().unwrap().unwrap();
        let got = (answer.outcome, answer.text.as_deref());
        assert_eq!(got, (Outcome::Completed, Some("a\nb\n")));

        let body = format!("#!/bin/sh\necho $$ >{}\nexec sleep 60\n", pid.display());
        crate::test_exec::write_executable(&tool, &body);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = start(Arc::clone(&cancel));
        let read = || std::fs::read_to_string(&pid).unwrap_or_default();
        wait_for("no vendor", || read().ends_with('\n'));
        let vendor = read().trim().parse().unwrap();
        let identity = || aida_core::liveness::process_start_identity_exact(vendor);
        let began = identity();
        assert!(began.is_some());
        cancel.store(true, SeqCst);
        wait_for("the flag did not end it", || worker.is_finished());
        assert!(worker.join().unwrap().is_err());
        assert_ne!(identity(), began, "the vendor lives on");
    }

    /// A set flag starts nothing, not even the sandbox check; set during that
    /// check, it comes before the sign-in is staged, which would be refused here.
    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_a_set_flag_starts_and_stages_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let (ran, go) = (at("ran"), at("go"));
        std::fs::create_dir_all(at("checkout")).unwrap();
        std::fs::create_dir_all(at("bin")).unwrap();
        std::fs::write(at("checkout/auth.json"), "{}").unwrap();
        let body = format!(
            "#!/bin/sh\n: >{}\nwhile [ ! -e {} ]; do sleep 0.02; done\n",
            ran.display(),
            go.display()
        );
        for name in ["tool", "bin/codex", "bin/bwrap"] {
            crate::test_exec::write_executable(&at(name), &body);
        }
        let codex = (crate::vendors::review_runner::REVIEW_VENDORS.iter())
            .position(|v| v.confined_auth.is_some())
            .unwrap();
        let mut confined = environment(dir.path(), None);
        (confined.vars).push(("CODEX_HOME".into(), at("checkout").into()));
        let set = AtomicBool::new(true);
        let custom = environment(dir.path(), Some(&at("tool")));
        assert!(super::execute(ask(0, None), &custom, Some(&set)).is_err());
        let request = || ask(codex, Some(&at("checkout")));
        assert!(super::execute(request(), &confined, Some(&set)).is_err());
        assert!(!ran.exists(), "something was started");

        let late = AtomicBool::new(false);
        let cancelled = std::thread::scope(|scope| {
            scope.spawn(|| {
                wait_for("no sandbox check", || ran.exists());
                late.store(true, SeqCst);
                std::fs::write(&go, "").unwrap();
            });
            super::execute(request(), &confined, Some(&late))
        });
        assert!(cancelled.is_err(), "{cancelled:?}");
        // The control: without the flag the same request stops at the sign-in.
        let refused = execute(request(), &confined);
        assert_eq!(refused.outcome, Outcome::Refused);
        assert!(refused.detail.unwrap().contains("lies inside"));
    }

    /// The check has its own limit inside the deadline, and is no timed_out.
    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_no_answer_of_the_sign_in_check_is_a_vendor_error() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        super::super::review_runner::passthrough_bwrap(&bin);
        crate::test_exec::write_executable(&bin.join("codex"), "#!/bin/sh\nexec sleep 40\n");
        let codex = (crate::vendors::review_runner::REVIEW_VENDORS.iter())
            .position(|v| v.confined_auth.is_some())
            .unwrap();
        let environment = environment(dir.path(), None);
        let limit = Duration::from_secs(2);
        let answer = execute_within(ask(codex, None), &environment, None, limit).unwrap();
        assert_eq!(answer.outcome, Outcome::VendorError, "{answer:?}");
        assert!(answer.program.is_some() && answer.elapsed_ms < 15_000);
        let detail = answer.detail.unwrap();
        assert!(detail.ends_with("did not answer its sign-in check within 2s"));
        // `vendor check` says the same in its own shape.
        let name = crate::vendors::review_runner::REVIEW_VENDORS[codex].program;
        let checked = vendor_check::check_within(name, None, &environment, None, limit).unwrap();
        assert_eq!(checked.outcome, Outcome::VendorError, "{checked:?}");
        let checked = serde_json::to_value(checked).unwrap();
        assert_eq!(
            (&checked["ready"], &checked["sign_in"]["state"]),
            (&false.into(), &"no_answer".into())
        );
    }

    /// A sandbox check that begins after the caller's deadline starts no bwrap.
    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_a_sandbox_check_after_the_deadline_starts_no_bwrap() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        super::super::review_runner::passthrough_bwrap(&bin);
        crate::test_exec::write_executable(&bin.join("codex"), "#!/bin/sh\nexit 0\n");
        let codex = (crate::vendors::review_runner::REVIEW_VENDORS.iter())
            .position(|v| v.confined_auth.is_some())
            .unwrap();
        let mut environment = environment(dir.path(), None);
        environment.started = Instant::now() - Duration::from_secs(58);
        let cutoff = environment.started + Duration::from_secs(60);
        let wait = move || std::thread::sleep(cutoff.saturating_duration_since(Instant::now()));
        super::super::review_runner::BEFORE_SANDBOX_START.replace(Some(Box::new(wait)));
        let answer = execute(ask(codex, None), &environment);
        assert_eq!((answer.outcome, answer.program), (Outcome::TimedOut, None));
        assert!(!bin.join("bwrap.argv").exists(), "bwrap started late");
    }

    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_deadline_is_the_reviewers_and_counts_from_the_start() {
        assert_eq!(DEADLINE_MAX, crate::review_prepare::RUN_DEADLINE);
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let tool = dir.path().join("tool");
        let body = format!("#!/bin/sh\ntouch {}\nsleep 20\n", ran.display());
        crate::test_exec::write_executable(&tool, &body);
        let request = |ms: u64| {
            let vendor = crate::vendors::review_runner::REVIEW_VENDORS[0].program;
            let text = serde_json::json!({"schema": 1, "vendor": vendor, "pass": "p",
                "prompt": "", "deadline_ms": ms});
            read_request(text.to_string().as_bytes())
        };
        let mut environment = RunEnvironment {
            vars: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("AIDA_REVIEW_RUNNER_CMD".into(), tool.into()),
            ],
            start_dir: "/".into(),
            started: Instant::now() - Duration::from_secs(60),
        };
        let late = execute(request(60_000), &environment);
        assert_eq!((late.outcome, late.program), (Outcome::TimedOut, None));
        assert!(!ran.exists(), "started after its deadline");
        let began = Instant::now();
        environment.started = began - Duration::from_secs(58);
        let cut = execute(request(60_000), &environment);
        assert_eq!(cut.outcome, Outcome::TimedOut);
        assert!(ran.exists() && began.elapsed() < Duration::from_secs(15));
    }
}
