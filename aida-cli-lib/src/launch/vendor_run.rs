//! `aida vendor run`: one model vendor call under limits, as versioned JSON.
//!
//! Engine, because it is the one place that starts a vendor with a sign-in
//! under limits (ADR-602 point 1): a copy elsewhere would miss a security
//! correction. It adds no start of its own; `RunnerCall::run_guarded` is the only one.
// trace:STORY-3966 | ai:claude

use super::review_runner::{
    stderr_tail, DeadlineExceeded, RunGuard, RunnerCall, RunnerExitFailure, STDERR_CAP, STDOUT_CAP,
};
use super::review_tuning;
use crate::cmdkit::{CmdPolicy, CommandReg, DispatchCtx, Handler};
use crate::vendors::review_runner::{review_vendor, AuthRequired, QuotaExceeded};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[path = "vendor_run_args.rs"]
mod vendor_run_args;
use vendor_run_args::{VendorArgs, VendorCommand};

const SCHEMA: u32 = 1;
const REQUEST_MAX: u64 = 16 << 20;
/// Equal to the reviewer's own deadline; a test holds the two together.
const DEADLINE_MAX: Duration = Duration::from_secs(15 * 60);
const SANDBOX_CHECK_MAX: Duration = Duration::from_secs(20);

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
/// process-wide state, so the reviewer can call it in its own process.
pub(crate) fn execute(request: Result<Request>, environment: &RunEnvironment) -> Answer {
    let (mut guard, mut vendor) = (RunGuard::default(), None);
    guard.all_forms = true;
    let result = request.and_then(|r| run(&r, environment, &mut guard, &mut vendor));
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
    answer
}

fn run(
    request: &Request,
    environment: &RunEnvironment,
    guard: &mut RunGuard,
    vendor: &mut Option<&'static str>,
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
    guard.forbidden = start_repository(&environment.start_dir)?;
    // Without a checkout an empty folder stands in for it and forbids nothing.
    let empty = tempfile::tempdir()?;
    let checkout = match &request.checkout {
        Some(dir) => {
            ensure!(dir.is_absolute(), "checkout must be an absolute path");
            let dir = dir.canonicalize().context("checkout cannot be read")?;
            ensure!(dir.is_dir(), "checkout must be a folder");
            dir
        }
        None => empty.path().to_owned(),
    };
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
        tuning,
    };
    *vendor = Some(call.vendor().map_or("custom", |agent| agent.program));
    let checked = call.sandbox_check_outside(SANDBOX_CHECK_MAX.min(left()), &guard.forbidden);
    if left().is_zero() {
        return Err(DeadlineExceeded(Duration::from_millis(deadline)).into());
    }
    checked?;
    call.run_guarded(&request.prompt, Some(cutoff), guard)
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
fn start_repository(start: &Path) -> Result<Vec<PathBuf>> {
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
        if let Some(dir) = (std::fs::read_to_string(&git).ok())
            .and_then(|raw| Some(tree.join(raw.strip_prefix("gitdir:")?.trim())))
        {
            git = dir;
        }
        if let Ok(common) = std::fs::read_to_string(git.join("commondir")) {
            found.extend(git.join(common.trim()).canonicalize());
        }
        found.extend(git.canonicalize());
        if linked && is_git_folder(&git) {
            break;
        }
    }
    Ok(found)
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

fn run_vendor(matches: &clap::ArgMatches, _ctx: &DispatchCtx) -> Result<()> {
    let started = Instant::now();
    let VendorCommand::Run = <VendorArgs as clap::FromArgMatches>::from_arg_matches(matches)?.inner;
    let environment = RunEnvironment {
        vars: aida_core::exec_context::Environment::capture().to_pairs(),
        start_dir: std::env::current_dir().unwrap_or_default(),
        started,
    };
    let answer = execute(read_request(std::io::stdin().lock()), &environment);
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", serde_json::to_string(&answer)?)?;
    out.flush()?;
    std::process::exit(answer.outcome.exit_code())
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
