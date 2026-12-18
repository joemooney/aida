// trace:TASK-4347 | ai:codex
use crate::forge_lookup::{remaining_call_budget, with_forge_lookup_deadline_at};
use crate::gate::train_ci::{self, Decision, Evidence, MainCi, Merge, TrainCi};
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
pub(in crate::pr_train) type Reuse = Option<Result<Value, String>>;

// trace:STORY-3607 | ai:codex
pub(in crate::pr_train) fn refresh(reuse: &mut Reuse, read: impl FnOnce() -> Reuse) -> bool {
    let Some(Ok(original)) = reuse else {
        return false;
    };
    let reason = match read() {
        Some(Ok(fresh)) if &fresh == original => return true,
        Some(Err(reason)) => reason,
        _ => "source CI proof changed or disappeared".into(),
    };
    *reuse = Some(Err(reason));
    false
}

#[derive(Clone)]
pub(super) struct Display {
    setting: Option<&'static str>,
    tip: Option<String>,
    tested_base: Option<String>,
    answers: [Answer; 2],
    proof: Option<Value>,
}

impl Display {
    fn both(&mut self, answer: &'static str, reason: impl Into<String>) {
        self.answers.fill((answer, reason.into()));
    }

    pub(super) fn text(&self) -> String {
        let [a, b] = self.answers.each_ref();
        let reason = |a: &Answer| a.1.split_whitespace().collect::<Vec<_>>().join(" ");
        let coordinates = self.proof.as_ref().map_or_else(String::new, |p| {
            format!(
                "; run {} attempt {} tested {}",
                p["run_id"],
                p["attempt"],
                p["tested_merge"].as_str().unwrap_or_default()
            )
        });
        format!(
            "train CI: setting {}; skip-identical: {} ({}); skip-disjoint: {} ({}){coordinates}; compared before the train regenerates files; information only\n",
            self.setting.unwrap_or("unknown"), a.0, reason(a), b.0, reason(b)
        )
    }

    pub(super) fn json(&self) -> Value {
        let answer = |a: &Answer| json!({"answer": a.0, "reason": a.1});
        json!({"setting": self.setting, "tip": self.tip, "tested_base": self.tested_base, "proof": self.proof,
            "skip_identical": answer(&self.answers[0]), "skip_disjoint": answer(&self.answers[1])})
    }
}

// trace:STORY-3607 | ai:codex
pub(in crate::pr_train) fn skip_identical(
    root: &Path,
    train: &super::Built,
    change: &crate::forge::ChangeRef,
    announce: bool,
    api: super::TrialApi,
) -> Reuse {
    use landing_policy::TrainCi::{Always, SkipDisjoint, SkipIdentical};
    let policy = landing_policy::load_checked_at(root, &train.base).ok()?;
    if policy.train_ci == SkipDisjoint && announce {
        println!("train_ci = skip-disjoint is not available; this train waits for its CI");
    }
    let [car] = train.cars.as_slice() else {
        return None;
    };
    match policy.train_ci {
        SkipIdentical => (),
        SkipDisjoint => return Some(Err("skip-disjoint is not available".into())),
        Always => return None,
    }
    let stack = (Some(train.base.clone()), Some(train.tip.clone()));
    let member = &car.member;
    let source = (
        member.pr,
        Some(member.head.clone()),
        Some(member.subject.clone()),
    );
    let deadline = crate::forge_lookup::forge_lookup_deadline();
    let display = read(
        root.into(),
        (change.base.clone(), stack),
        source,
        deadline,
        api,
    );
    let [(answer, reason), _] = display.answers;
    Some(display.proof.filter(|_| answer == "skip").ok_or(reason))
}

pub(super) fn read(
    root: PathBuf,
    (branch, (tip, car)): (String, super::StackProof),
    (pr, head, subject): (u64, Option<String>, Option<String>),
    deadline: Option<Instant>,
    mut api: impl FnMut(&Path, &str) -> Result<Output> + Send + 'static,
) -> Display {
    let mut latest = Display {
        setting: None,
        tip,
        tested_base: None,
        proof: None,
        answers: [(); 2].map(|()| ("unknown", "read deadline expired".into())),
    };
    let cap = Instant::now() + Duration::from_secs(20);
    let deadline = deadline.map_or(cap, |end| end.min(cap));
    if Instant::now() >= deadline {
        return latest;
    }
    let (tx, rx) = mpsc::channel();
    let mut display = latest.clone();
    if let Err(error) = std::thread::Builder::new().spawn(move || {
        let result = with_forge_lookup_deadline_at(Some(deadline), || {
            let mut api = |endpoint: &str| {
                remaining_call_budget(Duration::MAX)?;
                api(&root, endpoint)
            };
            let tip = display.tip.clone().context("origin tip unavailable")?;
            let head = head.context("PR head unavailable")?;
            macro_rules! stage {
                ($name:literal, $read:expr) => {{
                    display.both("unknown", concat!($name, ": read deadline expired"));
                    let _ = tx.send(display.clone());
                    remaining_call_budget(Duration::MAX).context($name)?;
                    $read.context($name)?
                }};
            }
            let policy = stage!(
                "setting",
                landing_policy::load_checked_at(&root, &tip).map_err(|e| anyhow!("{e}"))
            );
            display.setting = Some(policy.train_ci.as_str());
            let range = format!("{tip}..{head}");
            let args = ["--no-replace-objects", "log", "--format=%s", &range, "--"];
            let log = super::git_raw(&root, &args).context("source subjects")?;
            ensure!(log.status.success(), "source subjects unreadable");
            if !std::str::from_utf8(&log.stdout)?
                .split_terminator('\n')
                .any(|s| !s.is_empty() && Some(s) == subject.as_deref())
            {
                display.both("run", "source subject does not match");
                return Ok(());
            }
            let read_proof = |path: &str| api_bytes(&mut api, path);
            let proof = stage!(
                "proof",
                ci_tested::read(&root, pr, &head, (&branch, &tip), read_proof)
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
            let car = stage!("comparison", car.context("train car unavailable"));
            let revision = format!("{car}^{{tree}}");
            let car_args = ["--no-replace-objects", "rev-parse", "--verify", &revision];
            let car_tree = stage!("comparison", super::git(&root, &car_args));
            let comparison = stage!("comparison", ci_tested::compare(&proof, &tip, &head));
            let (merge, pr_paths, main_paths) = match &comparison {
                Some(paths) => (
                    Merge::Trees {
                        tested: &proof.tree,
                        plain: &paths.plain_tree,
                        car: &car_tree,
                    },
                    Some(paths.pr.as_slice()),
                    Some(paths.main.as_slice()),
                ),
                None => (Merge::Conflicts, None, None),
            };
            let predict = |setting| match train_ci::decide(Evidence {
                setting,
                prs: 1,
                proof: Ok(()),
                merge,
                pr_paths,
                main_paths,
                required_checks: Some(&checks),
                main: Some(MainCi {
                    newest_finished_build_green: main.green,
                    newer_red_job: main.newer_red_job,
                    first_parent_commits_since_green: main.commits_since_green,
                }),
            }) {
                Decision::Run(reason) => ("run", reason.into()),
                Decision::Skip(reason) => ("skip", reason.into()),
            };
            display.answers = [TrainCi::SkipIdentical, TrainCi::SkipDisjoint].map(predict);
            if let Some((_, reason)) = display.answers.iter().find(|answer| answer.0 == "skip") {
                display.proof = Some(json!({"reason": reason, "run_id": proof.run.0,
                    "attempt": proof.run.1, "tested_merge": proof.commit, "tested_base": proof.base,
                    "tree": proof.tree, "train_tip": car, "train_base": tip}));
            }
            Ok::<_, anyhow::Error>(())
        });
        if let Err(error) = result {
            display.both("unknown", format!("{error:#}"));
        }
        if Instant::now() < deadline {
            let _ = tx.send(display);
        }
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
