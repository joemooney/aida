// trace:TASK-HOME-2144 | ai:codex
use super::*;
use crate::forge::WatchAttempt;
use crate::landing_policy::LandingPolicy;
use crate::main_watch_fix_report::{step, ReportPorts};
use std::collections::VecDeque;

struct ReportFake {
    watch: Fake,
    host: Option<&'static str>,
    retired: bool,
    cancelled_run: Option<&'static str>,
    unverified_opening: bool,
    moves: bool,
    changes_ci: bool,
    reads: usize,
    ci_reads: usize,
    extra_required: bool,
    only_hold: bool,
    reachability_error: bool,
    budget: std::cell::RefCell<VecDeque<i64>>,
}

impl ReportPorts for ReportFake {
    fn now(&self) -> DateTime<Utc> {
        self.watch.now()
    }
    fn core_budget(&self) -> Result<Option<(u64, u64)>> {
        let value = self.budget.borrow_mut().pop_front();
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
    fn reachable(&self, commit: &str, tip: &str) -> Result<bool> {
        anyhow::ensure!(!self.reachability_error, "Git failed");
        Ok(self
            .watch
            .commits
            .iter()
            .position(|c| c.sha == tip)
            .is_some_and(|index| self.watch.commits[..=index].iter().any(|c| c.sha == commit)))
    }
    fn history(&mut self, _: &str) -> Result<Vec<Commit>> {
        self.watch.recent(BATCH)
    }
    fn checks(&mut self, sha: &str, _: &[String]) -> Result<CommitChecks> {
        self.ci_reads += 1;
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
            ci_reads: 0,
            extra_required: false,
            only_hold: false,
            reachability_error: false,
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
            _ => unreachable!(),
        }
        let result = step(root.path(), &enabled, &mut fake);
        assert_eq!(
            result.is_err(),
            !matches!(case, "pending" | "cancelled" | "green" | "other check"),
            "{case}: {result:?}"
        );
        assert!(report_events(root.path()).is_empty(), "{case}");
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

fn report_state(root: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(root.join(".aida/land/fix-report.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn report_reserves_core_budget_in_both_rounds() {
    for (samples, reads) in [
        ([1348, 1312, 1312, 1312, 1312], 4),
        ([1347, 1312, 1312, 1312, 1312], 0),
        ([1348, 1312, 1311, 1312, 1312], 1),
        ([1348, 1312, 1312, 1312, 1311], 3),
        ([-1, 0, 0, 0, 0], 0),
        ([1005, 0, 0, 0, 0], 0),
    ] {
        let (root, mut fake) = fixture();
        fake.watch.push(3, "second red", red("300", 1));
        *fake.budget.get_mut() = samples.into();
        assert_eq!(
            step(root.path(), &policy(true), &mut fake).is_ok(),
            reads == 4
        );
        assert_eq!(fake.ci_reads, reads);
        assert_eq!(report_events(root.path()).len(), usize::from(reads == 4));
        let saved = report_state(root.path());
        assert_eq!(saved["episode"][0], sha(2));
        assert_eq!(saved["wait"].is_array(), reads >= 3);
        if samples[0] == 1005 {
            fake.watch.push(4, "green", green("400"));
            run(root.path(), &mut fake.watch);
            assert_eq!(count(root.path(), "red_end"), 1);
        }
    }
}

#[test]
fn report_clears_only_with_proof() {
    for case in [
        "red",
        "unreadable",
        "pending",
        "left branch",
        "hold only",
        "replacement",
        "missing end",
        "closing budget",
        "replacement low budget",
        "replacement unknown budget",
    ] {
        let (root, mut fake) = fixture();
        let enabled = policy(true);
        let replacement = case.starts_with("replacement");
        step(root.path(), &enabled, &mut fake).unwrap();
        fake.watch.push(3, "green", green("300"));
        fake.watch.commits.last_mut().unwrap().at -= Duration::minutes(1);
        if case == "left branch" {
            fake.watch.commits.remove(1);
        }
        run(root.path(), &mut fake.watch);
        match case {
            "red" | "replacement" => {
                fake.watch.checks.insert(sha(3), red("300", 1));
            }
            "unreadable" => {
                fake.watch.checks.remove(&sha(3));
            }
            "pending" => {
                fake.watch.checks.insert(sha(3), pending("300"));
            }
            "hold only" => fake.only_hold = true,
            "missing end" => {
                std::fs::remove_file(root.path().join(".aida/land").join(JOURNAL_FILE)).unwrap();
            }
            "closing budget" => *fake.budget.get_mut() = [1311].into(),
            "replacement low budget" => *fake.budget.get_mut() = [1311, 1311].into(),
            "replacement unknown budget" => *fake.budget.get_mut() = [-1, -1].into(),
            _ => {}
        }
        if replacement {
            fake.watch.push(4, "new red", red("400", 1));
            run(root.path(), &mut fake.watch);
        }
        let before = fake.ci_reads;
        let result = step(root.path(), &enabled, &mut fake);
        assert_eq!(result.is_ok(), case == "left branch", "{case}: {result:?}");
        assert_eq!(
            report_events(root.path()).len(),
            usize::from(case == "left branch")
        );
        if case.ends_with("budget") || matches!(case, "left branch" | "missing end") {
            assert_eq!(fake.ci_reads, before, "{case}");
        }
        if case != "left branch" {
            let saved = report_state(root.path());
            assert_eq!(saved["closing"][0]["episode"][0], sha(2), "{case}");
            if replacement {
                assert_eq!(saved["episode"][0], sha(4), "{case}");
                fake.watch.push(5, "new second red", red("500", 1));
            }
        }
        fake.only_hold = false;
        fake.watch.checks.insert(sha(3), green("300"));
        if case != "missing end" {
            for _ in 0..2 {
                step(root.path(), &enabled, &mut fake).unwrap();
            }
            let events = report_events(root.path());
            assert_eq!(events.len(), 1 + usize::from(replacement));
            assert_eq!(events.last().unwrap().event, "fix_item_cleared");
            if replacement {
                assert_eq!(events[0].event, "fix_item_due");
            }
        }
    }
}

#[test]
fn task_4350_duration_uses_closing_time_or_first_notice() {
    for (committed, seconds) in [(-5, 600), (5, 600), (15, 300)] {
        let (root, mut fake) = fixture();
        let root = root.path();
        fake.watch.at(10);
        fake.watch.push(3, "second red", red("300", 1));
        step(root, &policy(true), &mut fake).unwrap();
        fake.watch.at(committed);
        fake.watch.push(4, "green", green("400"));
        fake.watch.at(20);
        run(root, &mut fake.watch);
        fake.watch.checks.remove(&sha(4));
        assert!(step(root, &policy(true), &mut fake).is_err());
        fake.watch.at(30);
        fake.watch.checks.insert(sha(4), green("400"));
        step(root, &policy(true), &mut fake).unwrap();
        assert_eq!(
            report_events(root)[1].reason,
            Some(format!("fix item was due for {seconds} seconds"))
        );
    }
}

#[test]
fn task_4350_same_red_uses_its_own_journaled_end() {
    for delay_first in [false, true] {
        let (root, mut fake) = fixture();
        let root = root.path();
        let land = root.join(".aida/land");
        let mut reopened = state(root).episode.unwrap();
        step(root, &policy(true), &mut fake).unwrap();
        fake.watch.push(3, "green first", green("300"));
        run(root, &mut fake.watch);
        if delay_first {
            fake.watch.checks.remove(&sha(3));
        }
        let mut watch = state(root);
        reopened.opened_at += Duration::minutes(10);
        watch.episode = Some(reopened);
        watch.pending = vec![journal(root).pop().unwrap()]; // Same ID in both files.
        write_state_file(&land, STATE_FILE, &watch).unwrap();
        assert_eq!(step(root, &policy(true), &mut fake).is_err(), delay_first);
        fake.watch.push(4, "green second", green("400"));
        watch.episode = None;
        let mut second = event(t0(), "red_end", &sha(2));
        second.id = "second-end".into();
        second.sha = Some(sha(4));
        watch.pending = vec![second.clone()];
        write_state_file(&land, STATE_FILE, &watch).unwrap();
        fake.watch.checks.insert(sha(3), pending("300"));
        let before = fake.ci_reads;
        assert!(step(root, &policy(true), &mut fake).is_err());
        assert_eq!(fake.ci_reads - before, usize::from(delay_first));
        append_to(&land, JOURNAL_FILE, &second).unwrap();
        // Each episode is cleared by its own closing commit only.
        fake.watch.checks.insert(sha(3), green("300"));
        fake.watch.checks.remove(&sha(4));
        for _ in 0..2 {
            let _ = step(root, &policy(true), &mut fake);
        }
        assert_eq!(report_events(root).len(), 1);
        fake.watch.checks.insert(sha(4), green("400"));
        for _ in 0..2 {
            step(root, &policy(true), &mut fake).unwrap();
        }
        assert_eq!(report_events(root).len(), 2);
    }
}

// trace:TASK-4350 | ai:claude
#[test]
fn task_4350_old_state_without_a_count_uses_a_single_end() {
    for ends in [1, 2] {
        let (root, mut fake) = fixture();
        let root = root.path();
        let land = root.join(".aida/land");
        step(root, &policy(true), &mut fake).unwrap();
        let mut saved = report_state(root);
        saved.as_object_mut().unwrap().remove("ends_seen").unwrap();
        write_state_file(&land, "fix-report.json", &saved).unwrap();
        fake.watch.push(3, "green", green("300"));
        run(root, &mut fake.watch);
        if ends == 2 {
            let mut other = event(t0(), "red_end", &sha(2));
            other.id = "other-end".into();
            append_to(&land, JOURNAL_FILE, &other).unwrap();
        }
        let result = step(root, &policy(true), &mut fake);
        assert_eq!(result.is_ok(), ends == 1, "{result:?}");
        assert_eq!(report_events(root).len(), usize::from(ends == 1));
    }
}

#[test]
fn task_4350_rotates_unproven_closes_and_evicts_by_opening_time() {
    use serde_json::json;
    let (root, mut fake) = fixture();
    let root = root.path();
    let land = root.join(".aida/land");
    let enabled = policy(true);
    let closing: Vec<_> = (20..40)
        .map(|i| {
            let opened = t0() - Duration::minutes(i64::from(i == 27));
            json!({"episode": [sha(i), opened], "ends_seen": 0, "noticed": t0()})
        })
        .collect();
    let legacy = json!({"episode": [sha(1), t0()], "closing": closing});
    write_state_file(&land, "fix-report.json", &legacy).unwrap();
    let end = Event {
        sha: Some(sha(1)),
        ..event(t0(), "red_end", &sha(21))
    };
    append_to(&land, JOURNAL_FILE, &end).unwrap();
    fake.watch.push(3, "second red", red("300", 1));
    assert!(step(root, &enabled, &mut fake).is_err());
    assert_eq!(report_events(root)[0].event, "fix_item_due");
    let saved = report_state(root);
    let backlog = saved["closing"].as_array().unwrap();
    assert_eq!(backlog.len(), 20);
    assert!(backlog.iter().all(|entry| entry["episode"][0] != sha(27)));
    fail_at(Some("state"));
    assert!(step(root, &enabled, &mut fake).is_err());
    fail_at(None);
    assert_eq!(report_events(root)[1].red_sha, sha(21));
    step(root, &enabled, &mut fake).unwrap();
    assert_eq!(report_events(root).len(), 2);
    assert_eq!(report_state(root)["closing"].as_array().unwrap().len(), 19);
}

// trace:TASK-4350 | ai:codex
#[test]
fn task_4350_branch_exit_needs_independent_proof() {
    for case in ["unreachable", "no green", "older green", "git error"] {
        let (root, mut fake) = fixture();
        let root = root.path();
        step(root, &policy(true), &mut fake).unwrap();
        let land = root.join(".aida/land");
        let mut watch = state(root);
        watch.episode = None;
        watch.last_green = (case == "older green").then(|| sha(1));
        write_state_file(&land, STATE_FILE, &watch).unwrap();
        let mut end = event(t0(), "red_end", &sha(2));
        end.id = "cursor-left".into();
        append_to(&land, JOURNAL_FILE, &end).unwrap();
        fake.reachability_error = case == "git error";
        if case == "unreachable" {
            fake.watch.commits.pop();
        }
        let reads = fake.ci_reads;
        let proven = case == "unreachable";
        let result = step(root, &policy(true), &mut fake);
        assert_eq!(result.is_ok(), proven, "{case}: {result:?}");
        assert_eq!(fake.ci_reads, reads, "{case}");
        assert_eq!(report_events(root).len(), usize::from(proven), "{case}");
        if case == "no green" {
            fake.watch.push(3, "green again", green("300"));
            watch.last_green = Some(sha(3));
            write_state_file(&land, STATE_FILE, &watch).unwrap();
            step(root, &policy(true), &mut fake).unwrap();
            assert_eq!(report_events(root).len(), 1);
        }
    }
}

// trace:TASK-4350 | ai:codex
#[test]
fn task_4350_live_reachability_in_full_and_shallow_clones() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let git = |args: &[&str]| {
        let mut command = crate::test_git::git_command();
        let out = command.current_dir(&source).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let base = crate::test_git::commit_fixture(&source);
    // Different messages, so that the two commits can't get the same ID.
    let commit = |message: &str| {
        git(&["commit", "-q", "--allow-empty", "-m", message]);
        git(&["rev-parse", "HEAD"])
    };
    git(&["config", "user.name", "fixture"]);
    git(&["config", "user.email", "fixture@localhost"]);
    git(&["branch", "side"]);
    let head = commit("main");
    git(&["checkout", "-q", "side"]);
    let side = commit("side");
    let shallow = dir.path().join("shallow");
    let url = format!("file://{}", source.display());
    let target = shallow.to_str().unwrap();
    git(&[
        "clone",
        "-q",
        "--no-single-branch",
        "--depth=1",
        &url,
        target,
    ]);
    for (root, is_shallow) in [(&source, false), (&shallow, true)] {
        let live = Live {
            root: root.clone(),
            forge: crate::forge::forge_for(root),
            pinned_tip: None,
            call_timeout: std::time::Duration::from_secs(10),
        };
        assert!(live.reachable(&head, &head).unwrap());
        let proof = live.reachable(&side, &head);
        if is_shallow {
            assert!(proof.unwrap_err().to_string().contains("shallow"));
        } else {
            assert!(!proof.unwrap());
            assert!(live.reachable(&base, &head).unwrap());
        }
        assert!(live.reachable(&sha(99), &head).is_err());
    }
}

// trace:TASK-4350 | ai:codex
#[test]
fn task_4350_new_due_is_written_despite_old_ci_or_quota_failure() {
    for low_budget in [false, true] {
        let (root, mut fake) = fixture();
        let root = root.path();
        let enabled = policy(true);
        fake.watch.at(10);
        fake.watch.push(3, "second failure", red("300", 1));
        step(root, &enabled, &mut fake).unwrap();
        fake.watch.at(20);
        fake.watch.push(4, "green", green("400"));
        run(root, &mut fake.watch);
        fake.watch.push(5, "new red", red("500", 1));
        run(root, &mut fake.watch);
        fake.watch.push(6, "new second failure", red("600", 1));
        if low_budget {
            // Enough for the new red, but only if it goes first.
            *fake.budget.get_mut() = [1348, 1312, 1312, 1312, 1312, 1311].into();
        } else {
            fake.watch.checks.remove(&sha(4));
        }
        assert!(step(root, &enabled, &mut fake).is_err());
        assert_eq!(report_events(root)[1].event, "fix_item_due");
        fake.watch.at(30);
        fake.watch.checks.insert(sha(4), green("400"));
        for _ in 0..2 {
            step(root, &enabled, &mut fake).unwrap();
        }
        let events = report_events(root);
        assert_eq!(events.len(), 3);
        let reason = events[2].reason.as_deref();
        assert_eq!(reason, Some("fix item was due for 600 seconds"));
    }
}

#[test]
fn report_pending_requires_a_known_actions_status() {
    let head = sha(2);
    for status in [
        Some("queued"),
        Some("in_progress"),
        Some("requested"),
        Some("waiting"),
        Some("pending"),
        Some("completed"),
        None,
        Some("invented"),
        Some("external"),
    ] {
        let reads = std::cell::Cell::new(0);
        let mut api = |path: &str| {
            use serde_json::json;
            let value = if path.contains("/check-runs?") {
                let mut row = json!({"name": BUILD, "head_sha": head, "status": "queued"});
                if status != Some("external") {
                    row["details_url"] = json!("https://github.com/o/r/actions/runs/42/job/7");
                }
                json!({"total_count": 2, "check_runs": [row, row]})
            } else if path.ends_with("/actions/runs/42") {
                reads.set(reads.get() + 1);
                let mut run =
                    json!({"id": 42, "workflow_id": 8, "head_sha": head, "run_attempt": 1});
                if let Some(status) = status {
                    run["status"] = json!(status);
                }
                run
            } else {
                json!({"sha": head, "total_count": 0, "statuses": []})
            };
            Ok(serde_json::to_vec(&value)?)
        };
        let result = crate::forge::github_checks("o/r", &head, &mut api, true, &required());
        assert_eq!(
            result.is_ok(),
            !matches!(status, Some("completed" | "invented" | "external") | None)
        );
        assert_eq!(reads.get(), usize::from(status != Some("external")));
        if result.is_err() {
            let prior =
                crate::forge::github_checks_with_attempts("o/r", &head, &mut api, true).unwrap();
            assert!(prior
                .checks
                .iter()
                .all(|check| check.outcome == CheckOutcome::Pending));
        }
    }
}

#[test]
fn report_tracks_an_episode_with_a_previously_recorded_due_event() {
    let (root, mut fake) = fixture();
    let enabled = policy(true);
    fake.watch.push(3, "second red", red("300", 1));
    step(root.path(), &enabled, &mut fake).unwrap();
    std::fs::remove_file(root.path().join(".aida/land/fix-report.json")).unwrap();
    step(root.path(), &enabled, &mut fake).unwrap();
    fake.watch.push(4, "green", green("400"));
    run(root.path(), &mut fake.watch);
    step(root.path(), &enabled, &mut fake).unwrap();
    let events = report_events(root.path());
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].event, "fix_item_cleared");
}

#[test]
fn report_clears_after_the_first_ci_read_fails() {
    let (root, mut fake) = fixture();
    let enabled = policy(true);
    fake.watch.push(3, "unreadable", red("300", 1));
    fake.watch.checks.remove(&sha(3));
    assert!(step(root.path(), &enabled, &mut fake).is_err());
    fake.watch.checks.insert(sha(3), green("300"));
    run(root.path(), &mut fake.watch);
    for _ in 0..2 {
        step(root.path(), &enabled, &mut fake).unwrap();
    }
    let events = report_events(root.path());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, "fix_item_cleared");
    assert_eq!(events[0].reason.as_deref(), Some("fix item was not due"));
}

#[test]
fn report_keeps_the_wait_when_the_second_round_stops() {
    let (root, mut fake) = fixture();
    let enabled = policy(true);
    fake.watch.push(3, "second red", red("300", 1));
    *fake.budget.get_mut() = [1348, 1312, 1312, 1311].into();
    assert!(step(root.path(), &enabled, &mut fake).is_err());
    assert!(report_events(root.path()).is_empty());
    fake.watch.push(4, "still running", pending("400"));
    step(root.path(), &enabled, &mut fake).unwrap();
    let events = report_events(root.path());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, "fix_item_due");
}

#[test]
fn report_core_budget_reads_uncached_gh_quota() {
    use crate::forge::{report_core_budget, ForgeKind};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gh = root.join("gh");
    let args = root.join("args");
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_TEST_GH_BINARY", gh.to_str())]);
    let valid = r#"{"resources":{"core":{"remaining":1312,"limit":5000}}}"#;
    let missing = r#"{"resources":{"core":{"remaining":1312}}}"#;
    for (status, response) in [(0, valid), (1, valid), (0, "{"), (0, missing)] {
        crate::test_exec::write_executable(
            &gh,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > args\nprintf '%s' '{response}'\nexit {status}\n"),
        );
        let result = report_core_budget(root, ForgeKind::GitHub);
        if status == 0 && response == valid {
            assert_eq!(result.unwrap(), Some((1312, 5000)));
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("core budget unknown"));
        }
        assert_eq!(std::fs::read_to_string(&args).unwrap(), "api\nrate_limit\n");
        std::fs::remove_file(&args).unwrap();
    }
    assert_eq!(report_core_budget(root, ForgeKind::GitLab).unwrap(), None);
    assert!(!args.exists());
}
