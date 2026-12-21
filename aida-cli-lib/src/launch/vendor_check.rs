//! `aida vendor list` and `aida vendor check`: the vendor facts, and whether one
//! can run here, from the same table, checks and limits as `aida vendor run`.
// trace:STORY-3966 | ai:claude

use super::super::review_runner::{
    not_cancelled, stderr_tail, Cancelled, RunnerCall, SignIn, STDERR_CAP, STDOUT_CAP,
};
use super::{guarded, places, Outcome, RunEnvironment, SCHEMA, SIGN_IN_CHECK_MAX};
use crate::vendors::review_runner::{
    review_vendor, ReviewVendor, CODEX_SIGN_IN_PROBE, REVIEW_VENDORS,
};
use anyhow::{anyhow, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

#[derive(Serialize)]
pub(crate) struct List {
    schema: u32,
    vendors: Vec<Listed>,
    limits: Limits,
}

#[derive(Serialize)]
struct Listed {
    vendor: &'static str,
    name: &'static str,
    efforts: &'static [&'static str],
    sandboxed: bool,
    confinement_verified: bool,
    may_post: bool,
    sign_in_checked: bool,
    sign_in: &'static str,
    install: &'static str,
}

#[derive(Serialize)]
struct Limits {
    deadline_ms: u64,
    stdout_max: usize,
    stderr_max: usize,
    request_max: u64,
}

/// Every field is always present; what does not apply is null.
#[derive(Debug, Serialize)]
pub(crate) struct Checked {
    schema: u32,
    ready: bool,
    vendor: Option<&'static str>,
    program: Program,
    sandbox: Sandbox,
    sign_in: Signed,
    elapsed_ms: u64,
    #[serde(skip)]
    pub(super) outcome: Outcome,
}

#[derive(Debug, Serialize)]
struct Program {
    state: &'static str,
    path: Option<PathBuf>,
    detail: Option<String>,
}

#[derive(Debug, Serialize)]
struct Sandbox {
    state: &'static str,
    detail: Option<String>,
}

#[derive(Debug, Serialize)]
struct Signed {
    state: &'static str,
    detail: Option<String>,
    how: Option<&'static str>,
}

const NOT_CHECKED: &str = "not_checked";

// trace:BUG-2967 | ai:codex
impl List {
    pub(super) fn discovery_json(&self) -> Value {
        let vendors: Vec<_> = self
            .vendors
            .iter()
            .map(|vendor| {
                json!({
                    "vendor": vendor.vendor,
                    "name": vendor.name,
                    "limits": {
                        "deadline_ms": self.limits.deadline_ms,
                        "stdout_max": self.limits.stdout_max,
                        "stderr_max": self.limits.stderr_max,
                    },
                    "has_sign_in_check": vendor.sign_in_checked,
                })
            })
            .collect();
        json!({"schema": self.schema, "vendors": vendors})
    }
}

// trace:BUG-2967 | ai:codex
impl Checked {
    pub(super) fn discovery_json(&self) -> Value {
        let reason = if self.ready {
            None
        } else {
            self.program
                .detail
                .as_deref()
                .or(self.sandbox.detail.as_deref())
                .or(self.sign_in.detail.as_deref())
        };
        let path = self.program.path.as_deref();
        let mut program = json!({
            "state": self.program.state,
            "path": path.map(Path::to_string_lossy),
            "detail": self.program.detail,
        });
        if path.is_some_and(|path| path.to_str().is_none()) {
            program["program_lossy"] = json!(true);
        }
        json!({
            "schema": self.schema,
            "vendor": self.vendor,
            "can_run": self.ready,
            "program": program,
            "sandbox": self.sandbox,
            "sign_in": self.sign_in,
            "reason": reason,
        })
    }
}

/// The call `run` would make for `agent`, for its rules and its checks.
fn call<'a>(
    agent: &'static ReviewVendor,
    checkout: &'a Path,
    vars: &'a [(OsString, OsString)],
) -> RunnerCall<'a> {
    RunnerCall {
        agent: Some(agent),
        checkout,
        parent_env: vars,
        pass: "check",
        deadline: SIGN_IN_CHECK_MAX,
        stdout_cap: STDOUT_CAP,
        stderr_cap: STDERR_CAP,
        sign_in_elapsed: None,
        tuning: Default::default(),
    }
}

/// Only codex can be asked without a run whether it is signed in.
fn sign_in_checked(agent: &ReviewVendor) -> bool {
    agent.program == CODEX_SIGN_IN_PROBE.program
}

/// Reads no environment and starts, reads or writes nothing.
pub(crate) fn list() -> List {
    let vendors = REVIEW_VENDORS.iter().map(|v| Listed {
        vendor: v.program,
        name: v.display,
        efforts: v.efforts,
        sandboxed: v.confined_auth.is_some(),
        confinement_verified: v.confinement_verified,
        may_post: call(v, Path::new("/"), &[]).may_post(),
        sign_in_checked: sign_in_checked(v),
        sign_in: v.sign_in,
        install: v.install,
    });
    let limits = Limits {
        deadline_ms: super::DEADLINE_MAX.as_millis() as u64,
        stdout_max: STDOUT_CAP,
        stderr_max: STDERR_CAP,
        request_max: super::REQUEST_MAX,
    };
    List {
        schema: SCHEMA,
        vendors: vendors.collect(),
        limits,
    }
}

/// Check `vendor` as `run` would before its start. Prints nothing and changes
/// no process-wide state; once `cancel` is set there is no answer.
pub(crate) fn check(
    vendor: &str,
    checkout: Option<&Path>,
    environment: &RunEnvironment,
    cancel: Option<&AtomicBool>,
) -> Result<Checked, Cancelled> {
    check_within(vendor, checkout, environment, cancel, SIGN_IN_CHECK_MAX)
}

pub(super) fn check_within(
    vendor: &str,
    checkout: Option<&Path>,
    environment: &RunEnvironment,
    cancel: Option<&AtomicBool>,
    sign_in_max: Duration,
) -> Result<Checked, Cancelled> {
    let mut answer = Checked {
        schema: SCHEMA,
        ready: false,
        vendor: None,
        program: Program {
            state: NOT_CHECKED,
            path: None,
            detail: None,
        },
        sandbox: Sandbox {
            state: NOT_CHECKED,
            detail: None,
        },
        sign_in: Signed {
            state: NOT_CHECKED,
            detail: None,
            how: None,
        },
        elapsed_ms: 0,
        outcome: Outcome::Refused,
    };
    let mut secrets = RunnerCall::env_secrets(&environment.vars);
    let steps = steps(
        &mut answer,
        &mut secrets,
        vendor,
        checkout,
        environment,
        cancel,
        sign_in_max,
    );
    match steps {
        Ok(outcome) => answer.outcome = outcome,
        Err(e) if e.is::<Cancelled>() => return Err(Cancelled),
        // A bad argument, or a program that cannot run here.
        Err(e) => {
            (answer.program.state, answer.program.detail) = ("failed", Some(format!("{e:#}")))
        }
    }
    let details = [&mut answer.program.detail, &mut answer.sandbox.detail];
    for detail in details
        .into_iter()
        .chain([&mut answer.sign_in.detail])
        .flatten()
    {
        let said = super::super::vendor_redact::redact_all_forms(detail, &secrets).0;
        *detail = stderr_tail(said.as_bytes());
    }
    answer.ready = answer.outcome == Outcome::Completed;
    answer.elapsed_ms = environment.started.elapsed().as_millis() as u64;
    Ok(answer)
}

fn steps(
    answer: &mut Checked,
    secrets: &mut Vec<String>,
    vendor: &str,
    checkout: Option<&Path>,
    environment: &RunEnvironment,
    cancel: Option<&AtomicBool>,
    sign_in_max: Duration,
) -> Result<Outcome> {
    let agent = review_vendor(vendor)?;
    let (forbidden, checkout, _empty) = places(&environment.start_dir, checkout)?;
    let call = call(agent, &checkout, &environment.vars);
    let custom = call.vendor().is_none();
    answer.vendor = Some(call.vendor().map_or("custom", |agent| agent.program));
    not_cancelled(cancel)?;
    // The custom command can hold a secret: no word of it is shown.
    let program = (call.program_outside(&forbidden)).map_err(|e| match custom {
        true => {
            anyhow!("the custom command is not an absolute, safe program outside the repository")
        }
        false => e,
    })?;
    answer.program = Program {
        state: "ok",
        path: (!custom).then_some(program),
        detail: None,
    };
    answer.sandbox.state = "not_needed";
    if call
        .vendor()
        .is_some_and(|agent| agent.confined_auth.is_some())
    {
        not_cancelled(cancel)?;
        let checked = call.sandbox_check_outside(super::SANDBOX_CHECK_MAX, &forbidden, None);
        if let Err(e) = checked {
            answer.sandbox = Sandbox {
                state: "failed",
                detail: Some(format!("{e:#}")),
            };
            return Ok(Outcome::Refused);
        }
        answer.sandbox.state = "ok";
    }
    not_cancelled(cancel)?;
    let mut probe = guarded(cancel, forbidden);
    let state = call.sign_in_state(sign_in_max, None, &mut probe);
    secrets.append(&mut probe.secrets);
    not_cancelled(cancel)?;
    let name = agent.display;
    let (state, detail, how, outcome) = match state {
        SignIn::NotNeeded => {
            let why = if custom {
                "the custom command has no sign-in check".to_owned()
            } else if !sign_in_checked(agent) {
                format!("{name} has no sign-in check; a sign-in failure shows when it runs")
            } else {
                format!("{name} runs on an API key without a sign-in, so it is not asked")
            };
            (NOT_CHECKED, Some(why), None, Outcome::Completed)
        }
        SignIn::SignedIn => ("signed_in", None, None, Outcome::Completed),
        SignIn::SignedOut(e) => (
            "signed_out",
            Some(e.stderr),
            Some(e.sign_in),
            Outcome::SignedOut,
        ),
        SignIn::NoAnswer => {
            let why = format!("{name} did not answer its sign-in check within {sign_in_max:?}");
            ("no_answer", Some(why), None, Outcome::VendorError)
        }
        SignIn::Unclear(e) => ("unclear", Some(format!("{e:#}")), None, Outcome::Completed),
    };
    answer.sign_in = Signed { state, detail, how };
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_the_list_is_the_vendor_table_and_the_limits_of_run() {
        let list = serde_json::to_value(list()).unwrap();
        let vendors = list["vendors"].as_array().unwrap();
        assert_eq!(vendors.len(), REVIEW_VENDORS.len());
        for (got, v) in vendors.iter().zip(REVIEW_VENDORS) {
            let facts = [v.program, v.display, v.sign_in, v.install].map(serde_json::Value::from);
            let listed = ["vendor", "name", "sign_in", "install"].map(|k| got[k].clone());
            assert_eq!(listed, facts);
            assert_eq!(got["efforts"], serde_json::json!(v.efforts));
            assert_eq!(got["sandboxed"], v.confined_auth.is_some());
            assert_eq!(got["confinement_verified"], v.confinement_verified);
            assert_eq!(got["may_post"], v.no_read && v.post_allowed);
        }
        let limits = serde_json::json!({"deadline_ms": 900_000, "stdout_max": STDOUT_CAP,
            "stderr_max": STDERR_CAP, "request_max": super::super::REQUEST_MAX});
        assert_eq!(list["limits"], limits);
        assert_eq!(super::super::DEADLINE_MAX.as_millis(), 900_000);
    }
}
