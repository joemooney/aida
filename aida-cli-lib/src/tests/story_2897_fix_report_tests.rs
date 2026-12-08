// trace:TASK-HOME-2144 | ai:codex
use super::*;
use crate::forge::WatchAttempt;
use crate::landing_policy::LandingPolicy;
use crate::main_watch_fix_report::{step, ReportPorts};

struct ReportFake {
    watch: Fake,
    host: Option<&'static str>,
    retired: bool,
    cancelled_run: Option<&'static str>,
    unverified_opening: bool,
    moves: bool,
    changes_ci: bool,
    reads: usize,
    extra_required: bool,
    only_hold: bool,
    budget: std::cell::RefCell<Vec<i64>>,
}

impl ReportPorts for ReportFake {
    fn now(&self) -> DateTime<Utc> {
        self.watch.now()
    }
    fn core_budget(&self) -> Result<Option<(u64, u64)>> {
        let value = self.budget.borrow_mut().pop();
        anyhow::ensure!(value != Some(-1), "GitHub core budget unknown");
        Ok(value.map(|n| (n as u64, 5000)))
    }
    fn tip(&mut self) -> Result<String> {
        self.reads += 1;
        if self.moves && self.reads > 1 {
            return Ok(sha(200));
        }
        Ok(self.watch.commits.last().unwrap().sha.clone())
    }
    fn history(&mut self, _: &str) -> Result<Vec<Commit>> {
        self.watch.recent(BATCH)
    }
    fn checks(&mut self, sha: &str, _: &[String]) -> Result<CommitChecks> {
        let mut checks = self.watch.checks(sha)?;
        if self.changes_ci && sha == super::sha(3) {
            self.changes_ci = false;
            checks.checks[0].run_attempt = Some(2);
        }
        Ok(checks)
    }
    fn policy_at(&mut self, _: &str) -> Result<LandingPolicy> {
        let mut policy = policy(true);
        policy.watch_host = self.host.map(str::to_owned);
        if self.extra_required {
            policy.ci_gated_checks.push("other".into());
        }
        if self.only_hold {
            policy.ci_gated_checks.truncate(1);
        }
        Ok(policy)
    }
    fn is_host(&self, host: &str) -> Result<bool> {
        Ok(host.eq_ignore_ascii_case("node-a") && !self.retired)
    }
    fn attempt(&self, _: &str, check: &CommitCheck, attempt: u64) -> Result<WatchAttempt> {
        Ok(WatchAttempt {
            status: "completed".into(),
            conclusion: if check.run_id.as_deref() == self.cancelled_run {
                "cancelled"
            } else {
                "failure"
            }
            .into(),
            job_conclusion: if self.unverified_opening && Some(attempt) != check.run_attempt {
                "success"
            } else {
                "failure"
            }
            .into(),
        })
    }
}

fn policy(report: bool) -> LandingPolicy {
    let mode = if report { "report" } else { "off" };
    let config = format!("[landing.red_main]\nfix_item = \"{mode}\"")
        .parse()
        .unwrap();
    let mut result = LandingPolicy::from_config(Some(&config));
    result.watch_host = Some("node-a".into());
    result.ci_gated_checks = required();
    result
}

fn fixture() -> (tempfile::TempDir, ReportFake) {
    let (dir, mut watch) = red_on_green();
    run(dir.path(), &mut watch);
    (
        dir,
        ReportFake {
            watch,
            host: Some("NODE-A"),
            retired: false,
            cancelled_run: None,
            unverified_opening: false,
            moves: false,
            changes_ci: false,
            reads: 0,
            extra_required: false,
            only_hold: false,
            budget: Default::default(),
        },
    )
}

fn report_events(root: &Path) -> Vec<Event> {
    let path = root.join(".aida/land/fix-report.jsonl");
    if !path.exists() {
        return Vec::new();
    }
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn report_is_independent_of_saved_watch() {
    let (root, mut fake) = fixture();
    let (control, mut ordinary) = fixture();
    let land = root.path().join(".aida/land");
    step(root.path(), &LandingPolicy::default(), &mut fake).unwrap();
    step(root.path(), &policy(false), &mut fake).unwrap();
    let queue = "[landing.red_main]\nfix_item = 'queue'".parse().unwrap();
    let refused = step(
        root.path(),
        &LandingPolicy::from_config(Some(&queue)),
        &mut fake,
    );
    assert!(refused.unwrap_err().to_string().contains("using `off`"));
    assert_eq!(fake.reads, 0);
    for name in ["fix-report.lock", "fix-report.json", "fix-report.jsonl"] {
        assert!(!land.join(name).exists());
    }
    for bad in ["fix-report.json", "fix-report.jsonl"] {
        std::fs::create_dir(land.join(bad)).unwrap();
        step(root.path(), &policy(false), &mut fake).unwrap();
        assert!(step(root.path(), &policy(true), &mut fake).is_err());
        std::fs::remove_dir(land.join(bad)).unwrap();
    }

    step(root.path(), &policy(true), &mut fake).unwrap();
    assert_eq!(state(root.path()), state(control.path()));
    assert_eq!(fake.watch.mails, ordinary.watch.mails);
    fake.watch.push(3, "green", green("300"));
    ordinary.watch.push(3, "green", green("300"));
    std::fs::create_dir(land.join("fix-report.jsonl")).unwrap();
    run(root.path(), &mut fake.watch);
    run(control.path(), &mut ordinary.watch);
    assert!(step(root.path(), &policy(true), &mut fake).is_err());
    assert_eq!(state(root.path()), state(control.path()));
    let without_ids = |root| {
        journal(root)
            .into_iter()
            .map(|mut e| {
                e.id.clear();
                e
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(without_ids(root.path()), without_ids(control.path()));
    assert_eq!(fake.watch.mails, ordinary.watch.mails);
    assert_eq!(count(root.path(), "red_end"), 1);
}

#[test]
fn report_requires_fresh_host_and_ci() {
    for case in [
        "moved host",
        "missing",
        "retired",
        "pending",
        "cancelled",
        "unknown",
        "unknown attempt",
        "green",
        "other check",
        "moved tip",
        "changed CI",
        "low reserve",
        "first round reserve",
        "second round reserve",
        "unknown reserve",
    ] {
        let (root, mut fake) = fixture();
        let enabled = policy(true);
        fake.watch.push(3, "candidate", red("300", 1));
        match case {
            "moved host" => fake.host = Some("node-b"),
            "missing" => fake.host = None,
            "retired" => fake.retired = true,
            "pending" | "other check" => {
                fake.extra_required = true;
                fake.watch.checks.get_mut(&sha(2)).unwrap().push(check(
                    "other",
                    CheckOutcome::Passed,
                    "202",
                    1,
                ));
                let (build, other) = if case == "pending" {
                    (CheckOutcome::Failed, CheckOutcome::Pending)
                } else {
                    (CheckOutcome::Passed, CheckOutcome::Failed)
                };
                fake.watch.checks.insert(
                    sha(3),
                    vec![
                        check(BUILD, build, "300", 1),
                        check("other", other, "302", 1),
                    ],
                );
            }
            "cancelled" => fake.cancelled_run = Some("300"),
            "unknown" => {
                fake.watch.checks.remove(&sha(3));
            }
            "unknown attempt" => {
                let mut stale = pending("400");
                stale[0].run_attempt = None;
                fake.watch.push(4, "unknown attempt", stale);
            }
            "green" => {
                fake.watch.checks.insert(sha(3), green("300"));
                fake.watch.push(4, "red after green", red("400", 1));
            }
            "moved tip" => fake.moves = true,
            "changed CI" => fake.changes_ci = true,
            "low reserve" => *fake.budget.get_mut() = vec![1005],
            "first round reserve" => *fake.budget.get_mut() = vec![1311, 1312, 1348],
            "second round reserve" => *fake.budget.get_mut() = vec![1311, 1312, 1312, 1312, 1348],
            "unknown reserve" => *fake.budget.get_mut() = vec![-1],
            _ => unreachable!(),
        }
        let result = step(root.path(), &enabled, &mut fake);
        assert_eq!(
            result.is_err(),
            !matches!(case, "pending" | "cancelled" | "green" | "other check"),
            "{case}: {result:?}"
        );
        assert!(report_events(root.path()).is_empty(), "{case}");
        if case.ends_with("reserve") {
            assert!(fake.budget.get_mut().is_empty());
            assert!(!root.path().join(".aida/land/fix-report.json").exists());
        }
        if matches!(case, "moved host" | "missing" | "retired") {
            assert!(
                !root.path().join(".aida/land/fix-report.lock").exists(),
                "{case}"
            );
        }
    }
}

#[test]
fn report_waits_and_recovers_across_journal_boundaries() {
    for case in ["rerun", "later", "time alone", "forged", "wait"] {
        let (root, mut fake) = fixture();
        match case {
            "later" | "wait" => fake.watch.push(3, "also red", red("300", 1)),
            "rerun" | "forged" => {
                fake.watch.checks.insert(sha(2), red("200", 2));
            }
            _ => {}
        }
        if case == "wait" {
            fake.watch.push(4, "still running", pending("400"));
        }
        fake.unverified_opening = case == "forged";
        let due = matches!(case, "rerun" | "later" | "wait");
        let enabled = policy(true);
        if case == "wait" {
            step(root.path(), &enabled, &mut fake).unwrap();
            fake.watch.at(59);
            step(root.path(), &enabled, &mut fake).unwrap();
            assert!(report_events(root.path()).is_empty());
            fake.watch.commits.pop();
            fake.watch.push(6, "replacement", pending("600"));
            assert!(step(root.path(), &enabled, &mut fake).is_err());
            step(root.path(), &enabled, &mut fake).unwrap();
        }
        fake.watch.at(if case == "wait" { 119 } else { 60 });
        if due {
            fail_at(Some("journal"));
            assert!(step(root.path(), &enabled, &mut fake).is_err());
            fail_at(Some("state_dir_sync"));
            assert!(step(root.path(), &enabled, &mut fake).is_err());
            fail_at(None);
        }
        for _ in 0..2 {
            step(root.path(), &enabled, &mut fake).unwrap();
        }
        let events = report_events(root.path());
        assert_eq!(events.len(), usize::from(due), "{case}");
        if due {
            assert_eq!(events[0].id, format!("fix-item-due-{}", sha(2)));
        }

        fake.watch.at(if case == "wait" { 120 } else { 61 });
        fake.watch.checks.insert(sha(2), green("200"));
        fake.watch.push(5, "green again", green("500"));
        run(root.path(), &mut fake.watch);
        fake.only_hold = case == "time alone";
        if fake.only_hold {
            assert!(step(root.path(), &enabled, &mut fake).is_err());
            assert!(report_events(root.path()).is_empty());
            fake.only_hold = false;
        }
        fail_at(Some("state_dir_sync"));
        assert!(step(root.path(), &enabled, &mut fake).is_err());
        fail_at(None);
        for _ in 0..2 {
            step(root.path(), &enabled, &mut fake).unwrap();
        }
        let events = report_events(root.path());
        assert_eq!(events.len(), 1 + usize::from(due), "{case}");
        let cleared = events.last().unwrap();
        assert_eq!(cleared.event, "fix_item_cleared");
        assert_eq!(
            cleared.reason.as_deref(),
            Some(if due {
                "fix item was due for 60 seconds"
            } else {
                "fix item was not due"
            })
        );
    }
}
