// trace:TASK-4347 | ai:codex
use crate::forge_lookup::{remaining_call_budget, with_forge_lookup_deadline_at};
use crate::gate::train_ci::{self, Decision, Evidence, MainCi, TrainCi};
use crate::{ci_tested, landing_policy, main_ci_state, status_prs};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Output,
    sync::mpsc,
    time::{Duration, Instant},
};

type Answer = (&'static str, String);

#[derive(Clone)]
pub(crate) struct Display {
    setting: Option<&'static str>,
    tip: Option<String>,
    tested_base: Option<String>,
    answers: [Answer; 2],
}

impl Display {
    fn both(&mut self, answer: &'static str, reason: impl Into<String>) {
        self.answers.fill((answer, reason.into()));
    }

    pub(crate) fn text(&self) -> String {
        let [a, b] = self.answers.each_ref();
        let reason = |a: &Answer| a.1.split_whitespace().collect::<Vec<_>>().join(" ");
        format!(
            "train CI: setting {}; skip-identical: {} ({}); skip-disjoint: {} ({}); compared before the train regenerates files; information only\n",
            self.setting.unwrap_or("unknown"), a.0, reason(a), b.0, reason(b)
        )
    }

    pub(crate) fn json(&self) -> Value {
        let answer = |a: &Answer| json!({"answer": a.0, "reason": a.1});
        json!({"setting": self.setting, "tip": self.tip, "tested_base": self.tested_base,
            "skip_identical": answer(&self.answers[0]), "skip_disjoint": answer(&self.answers[1])})
    }
}

pub(crate) fn read(
    root: PathBuf,
    (branch, tip): (String, Option<String>),
    (pr, head): (u64, Option<String>),
    budget: Duration,
    mut api: impl FnMut(&Path, &str) -> Result<Output> + Send + 'static,
) -> Display {
    let mut latest = Display {
        setting: None,
        tip,
        tested_base: None,
        answers: [(); 2].map(|()| ("unknown", "read deadline expired".into())),
    };
    let deadline = Instant::now() + budget.min(Duration::from_secs(20));
    if budget.is_zero() {
        return latest;
    }
    let (tx, rx) = mpsc::channel();
    let mut display = latest.clone();
    if let Err(error) = std::thread::Builder::new().spawn(move || {
        with_forge_lookup_deadline_at(Some(deadline), || {
            let mut api = |endpoint: &str| {
                remaining_call_budget(Duration::MAX)?;
                api(&root, endpoint)
            };
            let result = (|| {
                let tip = display.tip.clone().context("origin tip unavailable")?;
                let head = head.context("PR head unavailable")?;
                macro_rules! stage {
                    ($name:literal, $read:expr) => {{
                        display.both("unknown", concat!($name, ": read deadline expired"));
                        let _ = tx.send(display.clone());
                        let value = $read.context($name)?;
                        remaining_call_budget(Duration::MAX).context($name)?;
                        value
                    }};
                }
                let policy = stage!(
                    "setting",
                    landing_policy::load_checked_at(&root, &tip).map_err(|e| anyhow!("{e}"))
                );
                let setting = match policy.train_ci {
                    landing_policy::TrainCi::Always => TrainCi::Always,
                    landing_policy::TrainCi::SkipIdentical => TrainCi::SkipIdentical,
                    landing_policy::TrainCi::SkipDisjoint => TrainCi::SkipDisjoint,
                };
                display.setting = Some(policy.train_ci.as_str());
                let proof = stage!(
                    "proof",
                    ci_tested::read(&root, pr, &head, (&branch, &tip), |path| api_bytes(
                        &mut api, path
                    ))
                );
                display.tested_base = Some(proof.base.clone());
                let checks = stage!(
                    "required checks",
                    status_prs::train_required_status_checks(&branch, &mut api)
                );
                let main = stage!(
                    "main CI",
                    main_ci_state::read(&root, &branch, &tip, |path| api_bytes(&mut api, path))
                );
                let comparison = stage!("comparison", ci_tested::compare(&proof, &tip, &head));
                let Some(paths) = comparison else {
                    display.both("run", "the merge has conflicts");
                    return Ok(());
                };
                let evidence = Evidence {
                    setting,
                    prs: 1,
                    proof: Ok(()),
                    identical_tree: paths.identical,
                    pr_paths: Some(&paths.pr),
                    main_paths: Some(&paths.main),
                    required_checks: Some(&checks),
                    main: Some(MainCi {
                        newest_finished_build_green: main.green,
                        newer_red_job: main.newer_red_job,
                        first_parent_commits_since_green: main.commits_since_green,
                    }),
                };
                display.answers = [TrainCi::SkipIdentical, TrainCi::SkipDisjoint].map(|setting| {
                    match train_ci::decide(Evidence {
                        setting,
                        ..evidence
                    }) {
                        Decision::Run(reason) => ("run", reason.into()),
                        Decision::Skip(reason) => ("skip", reason.into()),
                    }
                });
                Ok::<_, anyhow::Error>(())
            })();
            if let Err(error) = result {
                display.both("unknown", format!("{error:#}"));
            }
            if Instant::now() < deadline {
                let _ = tx.send(display);
            }
        });
    }) {
        latest.both("unknown", error.to_string());
        return latest;
    }
    while let Ok(update) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        latest = update;
    }
    latest
}

fn api_bytes(api: &mut impl FnMut(&str) -> Result<Output>, path: &str) -> Result<Vec<u8>> {
    let output = api(&format!("repos/{{owner}}/{{repo}}/{path}"))?;
    ensure!(
        output.status.success(),
        "GitHub read failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}
