// trace:STORY-2906 | ai:claude
use super::*;
use crate::land::{derive, Evidence, Pr, Rounds, Row};
use std::cell::{Cell, RefCell};

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-20T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn ago(mins: i64) -> DateTime<Utc> {
    now() - Duration::minutes(mins)
}

fn stamp(mins_ago: i64) -> Option<String> {
    Some(ago(mins_ago).to_rfc3339())
}

/// The evidence of one change, as the reconciler and the guard both read
/// it. Each test changes only what it is about.
struct Fake {
    conflict: std::result::Result<bool, String>,
    reviewing: std::result::Result<Option<String>, String>,
    ci: std::result::Result<Ci, String>,
    /// The failed checks at the head, when read apart from `ci`.
    head_red: Option<std::result::Result<Option<String>, String>>,
    approval: std::result::Result<Approval, String>,
    hold: std::result::Result<Option<Hold>, String>,
    rounds: std::result::Result<Rounds, String>,
    lane: std::result::Result<Option<String>, String>,
    ci_gates: bool,
    head_at: Option<String>,
    approved_at: Option<String>,
    conflict_since: Option<String>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            conflict: Ok(false),
            reviewing: Ok(None),
            ci: Ok(Ci::Green),
            head_red: None,
            approval: Ok(Approval::Refused("no approval covers the head".into())),
            hold: Ok(None),
            rounds: Ok(Rounds::default()),
            lane: Ok(None),
            ci_gates: true,
            head_at: stamp(45),
            approved_at: None,
            conflict_since: None,
        }
    }
}

impl Evidence for Fake {
    fn max_rework_rounds(&self) -> std::result::Result<usize, String> {
        Ok(3)
    }
    fn ci_gates_landing(&self) -> bool {
        self.ci_gates
    }
    fn conflict(&self, _: &Pr) -> std::result::Result<bool, String> {
        self.conflict.clone()
    }
    fn reviewing(&self, _: &Pr) -> std::result::Result<Option<String>, String> {
        self.reviewing.clone()
    }
    fn ci(&self, _: &Pr) -> std::result::Result<Ci, String> {
        self.ci.clone()
    }
    fn head_red(&self, _: &Pr) -> std::result::Result<Option<String>, String> {
        match &self.head_red {
            Some(read) => read.clone(),
            None => Ok(match self.ci.clone()? {
                Ci::Red(names) => Some(names),
                _ => None,
            }),
        }
    }
    fn approval(&self, _: &Pr) -> std::result::Result<Approval, String> {
        self.approval.clone()
    }
    fn hold(&self, _: &Pr) -> std::result::Result<Option<Hold>, String> {
        self.hold.clone()
    }
    fn rounds(&self, _: &Pr) -> std::result::Result<Rounds, String> {
        self.rounds.clone()
    }
    fn lane(&self, _: &Pr) -> std::result::Result<Option<String>, String> {
        self.lane.clone()
    }
    fn head_at(&self, _: &Pr) -> Option<String> {
        self.head_at.clone()
    }
    fn approved_at(&self, _: &Pr) -> Option<String> {
        self.approved_at.clone()
    }
    fn conflict_since(&self, _: &Pr) -> Option<String> {
        self.conflict_since.clone()
    }
}

fn change(number: u64, base: &str, branch: &str) -> Pr {
    Pr {
        id: number,
        head: format!("{number:040x}"),
        base: base.into(),
        branch: Some(branch.into()),
        title: format!("change {number} (TASK-{number})"),
        updated_at: None,
        hold_label: None,
        ci: None,
    }
}

/// The reconciler's own row and the guard's fact, from the same evidence.
fn observed_as(number: u64, base: &str, branch: &str, fake: &Fake) -> (Row, PrFact) {
    let pr = change(number, base, branch);
    let row = derive(&pr, fake);
    let fact = pr_fact(&pr, &row, fake);
    (row, fact)
}

fn observed(number: u64, fake: &Fake) -> (Row, PrFact) {
    observed_as(number, "main", "feature", fake)
}

fn fact(number: u64, fake: &Fake) -> PrFact {
    observed(number, fake).1
}

fn class_of(fact: &PrFact, policy: &Policy) -> Option<Class> {
    classify_pr(fact, policy, now()).map(|item| item.class)
}

fn approved(approved_mins_ago: i64) -> Fake {
    Fake {
        approval: Ok(Approval::Approved("approved at 0123456789ab".into())),
        approved_at: stamp(approved_mins_ago),
        head_at: stamp(approved_mins_ago + 30),
        ..Fake::default()
    }
}

fn changes_requested(verdict_mins_ago: i64) -> Fake {
    Fake {
        rounds: Ok(Rounds {
            at_content: true,
            content_rounds: 1,
            since: stamp(verdict_mins_ago),
        }),
        head_at: stamp(verdict_mins_ago + 30),
        ..Fake::default()
    }
}

fn red_ci() -> std::result::Result<Ci, String> {
    Ok(Ci::Red("Test (full)".into()))
}

fn facts(prs: Vec<PrFact>) -> Facts {
    Facts {
        prs,
        landings: Some(Ok(vec![ago(10)])),
        last_landing: Some(ago(10)),
        ..Facts::default()
    }
}

fn check(name: &str, id: u64, tests: &[&str], base: BaseCheck) -> FailedCheck {
    FailedCheck {
        name: name.into(),
        id,
        tests: Ok(tests.iter().map(|t| t.to_string()).collect()),
        base,
    }
}

fn red(checks: Vec<FailedCheck>, changed: &[&str]) -> RedFact {
    RedFact {
        checks,
        changed_paths: Ok(changed.iter().map(|p| p.to_string()).collect()),
        rerun_routed: None,
        unread: None,
    }
}

/// An approved head, red for 45 minutes, with this CI detail.
fn red_pr(number: u64, red: RedFact) -> PrFact {
    let mut fact = fact(
        number,
        &Fake {
            ci: red_ci(),
            ..approved(45)
        },
    );
    assert!(fact.wants_red_detail());
    fact.red = Some(red);
    fact
}

fn item_of(fact: &PrFact) -> Item {
    classify_pr(fact, &Policy::default(), now()).expect("stuck")
}

#[test]
fn each_stall_class_is_found_past_its_threshold_from_the_evidence() {
    let policy = Policy::default();
    let cases = [
        (approved(45), State::Ready, Class::StuckMerge),
        (
            Fake {
                ci: red_ci(),
                ..approved(45)
            },
            State::CiFailed,
            Class::StuckMergeRed,
        ),
        (Fake::default(), State::NeedsReview, Class::StuckReview),
        (
            changes_requested(45),
            State::ChangesRequested,
            Class::StuckRework,
        ),
        (
            Fake {
                conflict: Ok(true),
                conflict_since: stamp(45),
                ..Fake::default()
            },
            State::Conflict,
            Class::StuckConflict,
        ),
    ];
    for (n, (fake, state, class)) in cases.into_iter().enumerate() {
        let (row, fact) = observed(n as u64 + 1, &fake);
        assert_eq!(row.state, state);
        let item = classify_pr(&fact, &policy, now()).expect("stuck");
        assert_eq!(item.class, class);
        assert_eq!(item.seat, "advisor");
        assert_eq!(item.pr, Some(n as u64 + 1));
        assert_eq!(item.age_mins, Some(45));
        assert!(item.key.starts_with(class.label()), "{}", item.key);
    }
}

// The reconciler's state is one label in a fixed precedence: a red head is
// CI-FAILED before its review history is read, and a held approval is
// BLOCKED. The guard reads each fact, so these are still stalls.
#[test]
fn a_stall_the_reconcilers_precedence_hides_is_still_found() {
    let policy = Policy::default();
    // An old head with no verdict, red CI and nobody on it.
    let (row, fact) = observed(
        1,
        &Fake {
            ci: red_ci(),
            head_at: stamp(180),
            ..Fake::default()
        },
    );
    assert_eq!(row.state, State::CiFailed);
    let item = classify_pr(&fact, &policy, now()).expect("stuck");
    assert_eq!(item.class, Class::StuckReview);
    assert!(item.summary.contains("its CI is red"), "{}", item.summary);
    assert!(item.action.contains("launch a reviewer"), "{}", item.action);
    // Changes requested at the head, red CI and no owner.
    let (row, fact) = observed(
        2,
        &Fake {
            ci: red_ci(),
            ..changes_requested(90)
        },
    );
    assert_eq!(row.state, State::CiFailed);
    let item = classify_pr(&fact, &policy, now()).expect("stuck");
    assert_eq!(item.class, Class::StuckRework);
    assert_eq!(item.age_mins, Some(90));
    // An approved head behind a hold nothing releases.
    let (row, fact) = observed(
        3,
        &Fake {
            hold: Ok(Some(Hold {
                detail: "operator hold: wait for the release".into(),
                release: HoldRelease::Unmet("a human clears it".into()),
                since: stamp(50),
            })),
            ..approved(45)
        },
    );
    assert_eq!(row.state, State::Blocked);
    let item = classify_pr(&fact, &policy, now()).expect("stuck");
    assert_eq!(item.class, Class::StuckMerge);
    assert!(item.key.ends_with(":held"), "{}", item.key);
    assert!(item.summary.contains("a human clears it"));
    assert!(item.action.contains("rule on the hold"));
    // Three content rounds: the reconciler asks for a ruling, and the stall
    // carries that, not a lane.
    let (row, fact) = observed(
        4,
        &Fake {
            rounds: Ok(Rounds {
                at_content: true,
                content_rounds: 3,
                since: stamp(45),
            }),
            ..Fake::default()
        },
    );
    assert_eq!(row.action, Action::AdvisorRuling);
    let item = classify_pr(&fact, &policy, now()).expect("stuck");
    assert_eq!(item.class, Class::StuckRework);
    assert!(item.action.starts_with("rule on #4"), "{}", item.action);
}

#[test]
fn a_change_someone_is_working_or_that_cannot_be_read_is_moving() {
    let policy = Policy::default();
    let lane = || Ok(Some("lane@dell1 (l1)".to_string()));
    let moving = [
        // A review is running.
        Fake {
            reviewing: Ok(Some("reviewer@dell1".into())),
            ..Fake::default()
        },
        // A lane holds the rework, the conflict, the red approved head and
        // the red unreviewed head.
        Fake {
            lane: lane(),
            ..changes_requested(45)
        },
        Fake {
            conflict: Ok(true),
            conflict_since: stamp(45),
            lane: lane(),
            ..Fake::default()
        },
        Fake {
            ci: red_ci(),
            lane: lane(),
            ..approved(45)
        },
        Fake {
            ci: red_ci(),
            lane: lane(),
            ..Fake::default()
        },
        // An unreadable fact is unknown, never a stall.
        Fake {
            approval: Err("the forge did not report the change's commits".into()),
            ..Fake::default()
        },
        Fake {
            lane: Err("leases unreadable".into()),
            ..changes_requested(45)
        },
    ];
    for (n, fake) in moving.iter().enumerate() {
        assert_eq!(class_of(&fact(n as u64, fake), &policy), None, "case {n}");
    }
    // A train is the landing itself; a stacked approval lands after its base.
    let (row, train) = observed_as(8, "main", "train/2026-11-20", &approved(45));
    assert_eq!(row.state, State::Landing);
    assert_eq!(train.standing, Standing::Landing);
    assert_eq!(class_of(&train, &policy), None);
    let (_, stacked) = observed_as(9, "story-1-base", "feature", &approved(45));
    assert_eq!(class_of(&stacked, &policy), None);
    // What could not be read is said, never dropped.
    let unread = fact(
        10,
        &Fake {
            ci: Err("discovery did not report checks".into()),
            ..Fake::default()
        },
    );
    let report = build_report(&facts(vec![unread]), &policy, &mut Memory::default(), now());
    assert_eq!(report.changes[0].class, Class::Moving);
    assert!(
        report.unknown.iter().any(|u| u.contains("#10: CI unknown")),
        "{:?}",
        report.unknown
    );
}

// A wait counts from the push or the verdict, not from when the guard first
// looked.
#[test]
fn each_wait_counts_from_the_push_or_verdict_that_started_it() {
    let policy = Policy::default();
    // A head pushed three hours ago is stuck the first time it is seen.
    let old_head = fact(
        1,
        &Fake {
            head_at: stamp(180),
            ..Fake::default()
        },
    );
    assert_eq!(item_of(&old_head).age_mins, Some(180));
    // A head red for hours and approved five minutes ago has waited five.
    let just_approved = Fake {
        ci: red_ci(),
        head_at: stamp(300),
        approved_at: stamp(5),
        ..approved(5)
    };
    let fact_2 = fact(2, &just_approved);
    assert_eq!(fact_2.since, Some(ago(5)));
    assert_eq!(class_of(&fact_2, &policy), None);
    // An approval carried over a newer head counts from that head.
    let carried = Fake {
        head_at: stamp(10),
        approved_at: stamp(240),
        ..approved(240)
    };
    assert_eq!(fact(3, &carried).since, Some(ago(10)));
    // Requested changes count from the verdict, whatever the head's age.
    let fact_4 = fact(4, &changes_requested(31));
    assert_eq!(fact_4.since, Some(ago(31)));
    assert_eq!(class_of(&fact_4, &policy), Some(Class::StuckRework));
    assert_eq!(class_of(&fact(5, &changes_requested(29)), &policy), None);
    // A conflict counts from the base commit that first conflicted; a head
    // pushed after it counts from the push.
    let conflict = |since: i64, head: i64| Fake {
        conflict: Ok(true),
        conflict_since: stamp(since),
        head_at: stamp(head),
        ..Fake::default()
    };
    assert_eq!(fact(6, &conflict(90, 300)).since, Some(ago(90)));
    assert_eq!(fact(7, &conflict(90, 20)).since, Some(ago(20)));
    // A time that cannot be read is unknown: not stuck, and said so.
    let undated = fact(
        8,
        &Fake {
            approved_at: None,
            ..approved(45)
        },
    );
    assert_eq!(undated.since, None);
    let report = build_report(
        &facts(vec![undated]),
        &policy,
        &mut Memory::default(),
        now(),
    );
    assert!(report.stuck.is_empty());
    assert!(report.unknown[0].contains("#8: how long it has waited is unknown"));
}

#[test]
fn thresholds_are_project_settings_and_the_guard_ships_off() {
    let default = Policy::default();
    assert!(!default.enabled);
    assert_eq!(Policy::from_config(None), default);
    let cfg: toml::Value = toml::from_str(
        r#"
[throughput_guard]
enabled = true
merge_mins = 5
review_mins = 240
rework_mins = 0
conflict_mins = "soon"
escalate_after_mins = 600
max_red_logs = 2
"#,
    )
    .unwrap();
    let policy = Policy::from_config(Some(&cfg));
    assert!(policy.enabled);
    assert_eq!(policy.merge_mins, 5);
    assert_eq!(policy.review_mins, 240);
    assert_eq!(policy.escalate_after_mins, 600);
    assert_eq!(policy.max_red_logs, 2);
    // A non-positive or non-integer value keeps its default.
    assert_eq!(policy.rework_mins, default.rework_mins);
    assert_eq!(policy.conflict_mins, default.conflict_mins);
    // The same change is stuck or moving by the setting alone.
    let merge = fact(1, &approved(10));
    assert_eq!(class_of(&merge, &default), None);
    assert_eq!(class_of(&merge, &policy), Some(Class::StuckMerge));
    let review = fact(2, &Fake::default());
    assert_eq!(class_of(&review, &default), Some(Class::StuckReview));
    assert_eq!(class_of(&review, &policy), None);
    // Exactly at the threshold is not past it.
    assert_eq!(class_of(&fact(3, &approved(20)), &default), None);
    assert_eq!(
        class_of(&fact(3, &approved(21)), &default),
        Some(Class::StuckMerge)
    );
}

#[test]
fn approved_red_on_an_untouched_test_that_passes_on_base_is_a_probable_flake() {
    let fact = red_pr(
        4344,
        red(
            vec![check(
                "Test (full)",
                11,
                &["tests::task_3792_tests::retries"],
                BaseCheck::Pass,
            )],
            &["aida-cli-lib/src/leases.rs"],
        ),
    );
    let verdict = red_cause(fact.red.as_ref().unwrap());
    assert_eq!(verdict.cause, RedCause::ProbableFlake);
    let item = item_of(&fact);
    assert_eq!(item.class, Class::StuckMergeRed);
    assert!(item.key.ends_with(":rerun"), "{}", item.key);
    assert!(item
        .summary
        .contains("failing tests: tests::task_3792_tests::retries"));
    assert!(item.summary.contains("probable flake"));
    assert!(item.summary.contains("passes on the base branch"));
    assert!(item.action.contains("rerun the failed job on #4344 once"));
}

#[test]
fn approved_red_on_a_test_the_change_touches_routes_rework() {
    let fact = red_pr(
        7,
        red(
            vec![check(
                "Test (full)",
                11,
                &["leases::tests::heals", "tests::other::x"],
                BaseCheck::Pass,
            )],
            &["aida-cli-lib/src/leases.rs"],
        ),
    );
    let item = item_of(&fact);
    assert!(item.key.ends_with(":rework"), "{}", item.key);
    assert!(item.summary.contains("the change plausibly caused it"));
    assert!(item.summary.contains("aida-cli-lib/src/leases.rs"));
    assert_eq!(item.action, "route rework of #7 for the failing tests");
}

// One failed job names an untouched test; another failed job's log could
// not be read. The unread job may hold the change's own failure.
#[test]
fn an_unread_failed_job_keeps_the_cause_undetermined_never_a_flake() {
    let unread = FailedCheck {
        name: "Test (windows)".into(),
        id: 12,
        tests: Err("gh timed out after 20s or did not start".into()),
        base: BaseCheck::Pass,
    };
    let fact = red_pr(
        7,
        red(
            vec![
                check("Test (full)", 11, &["tests::other::x"], BaseCheck::Pass),
                unread.clone(),
            ],
            &["aida-cli-lib/src/leases.rs"],
        ),
    );
    let verdict = red_cause(fact.red.as_ref().unwrap());
    assert_eq!(verdict.cause, RedCause::Undetermined);
    let item = item_of(&fact);
    assert!(item.key.ends_with(":inspect"), "{}", item.key);
    assert!(
        !item.summary.contains("probable flake:"),
        "{}",
        item.summary
    );
    assert!(item
        .summary
        .contains("the log of `Test (windows)` was not read"));
    assert!(!item.action.contains("fix-forward"));
    // Whatever was read still decides when it shows the change's own failure.
    let touched = red_pr(
        8,
        red(
            vec![
                check(
                    "Test (full)",
                    11,
                    &["leases::tests::heals"],
                    BaseCheck::Pass,
                ),
                unread,
            ],
            &["aida-cli-lib/src/leases.rs"],
        ),
    );
    assert!(item_of(&touched).key.ends_with(":rework"));
    // Nothing listed, no test named, or the base unknown: undetermined too.
    let mut nothing = red(Vec::new(), &[]);
    nothing.unread = Some("gh is not installed".into());
    assert_eq!(red_cause(&nothing).cause, RedCause::Undetermined);
    assert_eq!(
        red_cause(&red(Vec::new(), &[])).cause,
        RedCause::Undetermined
    );
    let unnamed = red(vec![check("Build", 1, &[], BaseCheck::Pass)], &["a.rs"]);
    assert_eq!(red_cause(&unnamed).cause, RedCause::Undetermined);
    let base_unknown = red(
        vec![check("T", 1, &["a::b"], BaseCheck::default())],
        &["z.rs"],
    );
    assert_eq!(red_cause(&base_unknown).cause, RedCause::Undetermined);
    let mut unlisted = red(vec![check("T", 1, &["a::b"], BaseCheck::Pass)], &[]);
    unlisted.changed_paths = Err("unknown revision".into());
    assert_eq!(red_cause(&unlisted).cause, RedCause::Undetermined);
    // A red head whose detail was never attached is inspected.
    let mut bare = red_pr(9, red(Vec::new(), &[]));
    bare.red = None;
    assert!(item_of(&bare).key.ends_with(":inspect"));
}

// Check A is red on the base and on the change; check B fails only on the
// change, in code it touches.
#[test]
fn a_base_red_check_does_not_exonerate_another_failing_check() {
    let fact = red_pr(
        7,
        red(
            vec![
                check("Lint", 10, &["tests::lint::x"], BaseCheck::Red),
                check(
                    "Test (full)",
                    11,
                    &["leases::tests::heals"],
                    BaseCheck::Pass,
                ),
            ],
            &["aida-cli-lib/src/leases.rs"],
        ),
    );
    let verdict = red_cause(fact.red.as_ref().unwrap());
    assert_eq!(verdict.cause, RedCause::PrCaused);
    assert_eq!(verdict.base_red, ["Lint"]);
    assert_eq!(verdict.reasons.len(), 2);
    let item = item_of(&fact);
    assert!(item.key.ends_with(":rework+base-red"), "{}", item.key);
    assert!(
        item.action.contains("route rework of #7"),
        "{}",
        item.action
    );
    assert!(
        item.action.contains("fix the base branch forward for Lint"),
        "{}",
        item.action
    );
    // Only base-red checks: the base is repaired and the change is left alone.
    let only_base = red_pr(
        8,
        red(
            vec![check("Lint", 10, &["leases::tests::heals"], BaseCheck::Red)],
            &["aida-cli-lib/src/leases.rs"],
        ),
    );
    let item = item_of(&only_base);
    assert!(item.key.ends_with(":base-red"), "{}", item.key);
    assert!(item.action.contains("#8 needs no rework for that"));
    // A base-red check beside an untouched failure that passes on base: the
    // base decides, and nothing is called rework.
    let with_flake = red_pr(
        9,
        red(
            vec![
                check("Lint", 10, &[], BaseCheck::Red),
                check("Test (full)", 11, &["tests::other::x"], BaseCheck::Pass),
            ],
            &["aida-cli-lib/src/leases.rs"],
        ),
    );
    assert_eq!(
        red_cause(with_flake.red.as_ref().unwrap()).cause,
        RedCause::BaseRed
    );
}

#[test]
fn a_flake_reruns_once_then_becomes_a_fix_forward() {
    let policy = Policy::default();
    let mut memory = Memory::default();
    let flake = |id: u64, routed: Option<Vec<u64>>| {
        let mut red = red(
            vec![check(
                "Test (full)",
                id,
                &["tests::other::x"],
                BaseCheck::Pass,
            )],
            &["aida-cli-lib/src/leases.rs"],
        );
        red.rerun_routed = routed;
        red_pr(7, red)
    };
    let report = build_report(&facts(vec![flake(11, None)]), &policy, &mut memory, now());
    assert!(report.stuck[0].key.ends_with(":rerun"));
    let key = rerun_key(7, &format!("{:040x}", 7));
    assert_eq!(memory.reruns[&key], [11]);
    // The same failed run again: nobody reran it yet, still one rerun.
    let routed = memory.reruns.get(&key).cloned();
    let report = build_report(
        &facts(vec![flake(11, routed.clone())]),
        &policy,
        &mut memory,
        now(),
    );
    assert!(report.stuck[0].key.ends_with(":rerun"));
    // A new failed run at the same head: the rerun failed.
    let report = build_report(&facts(vec![flake(12, routed)]), &policy, &mut memory, now());
    let item = &report.stuck[0];
    assert!(item.key.ends_with(":fix-forward"), "{}", item.key);
    assert!(item.action.contains("do not rerun #7 again"));
    assert_eq!(memory.reruns[&key], [11]);
}

/// A forge whose every call costs `cost` on a shared clock, and times out
/// when that is more than the bound it was given.
struct FakeCi<'a> {
    runs: BTreeMap<String, Vec<crate::ci_failures::CheckRun>>,
    clock: &'a Cell<std::time::Duration>,
    cost: std::time::Duration,
    calls: RefCell<Vec<String>>,
    bounds: RefCell<Vec<std::time::Duration>>,
}

impl FakeCi<'_> {
    fn call<T>(
        &self,
        what: String,
        timeout: std::time::Duration,
        answer: impl FnOnce() -> std::result::Result<T, String>,
    ) -> std::result::Result<T, String> {
        self.calls.borrow_mut().push(what);
        self.bounds.borrow_mut().push(timeout);
        if self.cost > timeout {
            self.clock.set(self.clock.get() + timeout);
            return Err("gh timed out".into());
        }
        self.clock.set(self.clock.get() + self.cost);
        answer()
    }

    fn job_calls(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.starts_with("job:"))
            .cloned()
            .collect()
    }
}

impl CiReads for FakeCi<'_> {
    fn check_runs(
        &self,
        rev: &str,
        timeout: std::time::Duration,
    ) -> std::result::Result<Vec<crate::ci_failures::CheckRun>, String> {
        self.call(format!("runs:{rev}"), timeout, || {
            self.runs
                .get(rev)
                .cloned()
                .ok_or_else(|| "no such commit".to_string())
        })
    }
    fn job_tests(
        &self,
        job: u64,
        timeout: std::time::Duration,
    ) -> std::result::Result<Vec<String>, String> {
        self.call(format!("job:{job}"), timeout, || {
            Ok(vec![format!("tests::job_{job}::fails")])
        })
    }
}

fn check_run(id: u64, name: &str, conclusion: &str) -> crate::ci_failures::CheckRun {
    crate::ci_failures::CheckRun {
        id,
        name: name.into(),
        status: "completed".into(),
        conclusion: conclusion.into(),
        html_url: String::new(),
    }
}

fn fake_ci<'a>(
    clock: &'a Cell<std::time::Duration>,
    cost_secs: u64,
    heads: &[(&str, Vec<crate::ci_failures::CheckRun>)],
) -> FakeCi<'a> {
    let mut runs: BTreeMap<String, Vec<crate::ci_failures::CheckRun>> = heads
        .iter()
        .map(|(head, runs)| (head.to_string(), runs.clone()))
        .collect();
    runs.insert("main".into(), vec![check_run(1, "Test (full)", "success")]);
    FakeCi {
        runs,
        clock,
        cost: std::time::Duration::from_secs(cost_secs),
        calls: RefCell::default(),
        bounds: RefCell::default(),
    }
}

// More red changes than one run reads: every one is examined within a few
// runs, and a log read once is not read again.
#[test]
fn the_red_log_allowance_reaches_every_red_change_across_runs() {
    let policy = Policy::default();
    assert_eq!(policy.max_red_logs, 6);
    let clock = Cell::new(std::time::Duration::ZERO);
    let elapsed = || clock.get();
    let budget = Budget {
        limit: DETAIL_BUDGET,
        elapsed: &elapsed,
    };
    let heads: Vec<(String, String)> = (1..=8u64)
        .map(|n| (format!("PR-{n}@h{n}"), format!("h{n}")))
        .collect();
    let forge_heads: Vec<(&str, Vec<crate::ci_failures::CheckRun>)> = heads
        .iter()
        .enumerate()
        .map(|(n, (_, head))| {
            (
                head.as_str(),
                vec![
                    check_run(100 + n as u64, "Test (full)", "failure"),
                    check_run(200 + n as u64, "Lint", "success"),
                ],
            )
        })
        .collect();
    let ci = fake_ci(&clock, 0, &forge_heads);
    let mut memory = Memory::default();
    let read = |details: &BTreeMap<String, (Vec<FailedCheck>, Option<String>)>| -> Vec<String> {
        details
            .iter()
            .filter(|(_, (checks, _))| checks.iter().all(|check| check.tests.is_ok()))
            .map(|(key, _)| key.clone())
            .collect()
    };
    let first = read_red_details(&ci, &budget, "main", &heads, &mut memory, &policy, now());
    assert_eq!(first.len(), 8);
    assert_eq!(read(&first).len(), 6);
    assert_eq!(ci.job_calls().len(), 6);
    let waiting = &first["PR-7@h7"].0[0];
    assert!(
        waiting.tests.as_ref().unwrap_err().contains("later run"),
        "{waiting:?}"
    );
    assert_eq!(waiting.base, BaseCheck::Pass);
    // The next run reads the two that waited, and only those.
    let later = now() + Duration::minutes(20);
    let second = read_red_details(&ci, &budget, "main", &heads, &mut memory, &policy, later);
    assert_eq!(read(&second).len(), 8);
    assert_eq!(
        ci.job_calls()[6..],
        ["job:106".to_string(), "job:107".to_string()]
    );
    assert_eq!(
        second["PR-1@h1"].0[0].tests,
        Ok(vec!["tests::job_100::fails".to_string()])
    );
    // A third run reads no log at all.
    let third = read_red_details(&ci, &budget, "main", &heads, &mut memory, &policy, later);
    assert_eq!(read(&third).len(), 8);
    assert_eq!(ci.job_calls().len(), 8);
    // A head that is no longer red is forgotten.
    read_red_details(
        &ci,
        &budget,
        "main",
        &heads[..1],
        &mut memory,
        &policy,
        later,
    );
    assert_eq!(memory.red_detail.keys().collect::<Vec<_>>(), ["PR-1@h1"]);
}

// One red head with a hundred failed jobs on a forge where every call takes
// its full bound: the reads stop inside the budget and the rest is unread.
#[test]
fn slow_job_logs_stop_at_the_detail_budget_and_the_rest_is_reported_unread() {
    let policy = Policy::default();
    let clock = Cell::new(std::time::Duration::ZERO);
    let elapsed = || clock.get();
    let budget = Budget {
        limit: DETAIL_BUDGET,
        elapsed: &elapsed,
    };
    let jobs: Vec<crate::ci_failures::CheckRun> = (0..100u64)
        .map(|n| check_run(500 + n, &format!("Test ({n})"), "failure"))
        .collect();
    let ci = fake_ci(&clock, 20, &[("h1", jobs)]);
    let heads = vec![("PR-1@h1".to_string(), "h1".to_string())];
    let mut memory = Memory::default();
    let details = read_red_details(&ci, &budget, "main", &heads, &mut memory, &policy, now());
    // Never past the budget, and every call was bounded by what was left.
    assert!(clock.get() <= DETAIL_BUDGET, "{:?}", clock.get());
    assert_eq!(
        *ci.bounds.borrow(),
        [20, 20, 20, 15].map(std::time::Duration::from_secs)
    );
    assert_eq!(ci.job_calls(), ["job:500", "job:501"]);
    // What was read is kept; the rest says why it was not.
    let (checks, unread) = &details["PR-1@h1"];
    assert_eq!(unread, &None);
    assert_eq!(checks.len(), 100);
    assert!(checks[0].tests.is_ok());
    assert_eq!(checks[1].tests, Err("gh timed out".to_string()));
    assert!(checks[2..].iter().all(|check| check
        .tests
        .as_ref()
        .is_err_and(|why| why.contains("time budget"))));
    // The partial evidence still classifies, and is never called a flake.
    let fact = red_pr(
        1,
        RedFact {
            checks: checks.clone(),
            changed_paths: Ok(vec!["docs/x.md".into()]),
            rerun_routed: None,
            unread: None,
        },
    );
    assert!(item_of(&fact).key.ends_with(":inspect"));
    assert_eq!(
        memory.red_detail["PR-1@h1"].checks[0].tests,
        checks[0].tests
    );
    // With the budget spent before the first call nothing is asked at all.
    let asked = ci.calls.borrow().len();
    let details = read_red_details(&ci, &budget, "main", &heads, &mut memory, &policy, now());
    assert_eq!(ci.calls.borrow().len(), asked);
    assert!(details["PR-1@h1"]
        .1
        .as_ref()
        .unwrap()
        .contains("time budget"));
    // A base check that fails, passes or is absent at the base's tip.
    let tip = Ok(vec![
        check_run(1, "A", "failure"),
        check_run(2, "B", "success"),
        check_run(3, "C", "skipped"),
    ]);
    assert_eq!(base_check(&tip, "A"), BaseCheck::Red);
    assert_eq!(base_check(&tip, "B"), BaseCheck::Pass);
    assert!(matches!(base_check(&tip, "C"), BaseCheck::Unknown(_)));
    assert!(matches!(base_check(&tip, "D"), BaseCheck::Unknown(_)));
    assert_eq!(
        base_check(&Err("offline".into()), "A"),
        BaseCheck::Unknown("offline".into())
    );
}

#[test]
fn the_report_counts_landings_lists_hosts_and_escalates_only_after_two_dry_hours_with_stalls() {
    let policy = Policy::default();
    let stuck = || vec![fact(1, &approved(45))];
    let moving = || {
        vec![fact(
            2,
            &Fake {
                reviewing: Ok(Some("reviewer@dell1".into())),
                ..Fake::default()
            },
        )]
    };
    let with_landings = |prs, landings: Vec<DateTime<Utc>>| Facts {
        prs,
        last_landing: landings.iter().max().copied().or(Some(ago(300))),
        landings: Some(Ok(landings)),
        hosts: vec![HostLine {
            host: "dell1".into(),
            lanes: 4,
            memory: "20.0 GiB available of 64.0 GiB".into(),
        }],
        ..Facts::default()
    };
    // Landings 30 and 90 minutes ago: one in the last hour, not dry.
    let report = build_report(
        &with_landings(stuck(), vec![ago(30), ago(90)]),
        &policy,
        &mut Memory::default(),
        now(),
    );
    assert_eq!(report.landings.count, Some(1));
    assert_eq!(report.landings.last_mins_ago, Some(30));
    assert!(!report.landings.dry);
    assert!(!report.escalate);
    assert_eq!(report.hosts[0].lanes, 4);
    assert_eq!(report.changes[0].class, Class::StuckMerge);
    // One landing 90 minutes ago: none this hour, but not two dry hours.
    let report = build_report(
        &with_landings(stuck(), vec![ago(90)]),
        &policy,
        &mut Memory::default(),
        now(),
    );
    assert_eq!(report.landings.count, Some(0));
    assert!(!report.escalate);
    // Two dry hours with something stuck: escalate.
    let report = build_report(
        &with_landings(stuck(), Vec::new()),
        &policy,
        &mut Memory::default(),
        now(),
    );
    assert!(report.landings.dry);
    assert!(report.escalate);
    // Two dry hours with nothing stuck: a quiet project is not an escalation.
    let report = build_report(
        &with_landings(moving(), Vec::new()),
        &policy,
        &mut Memory::default(),
        now(),
    );
    assert!(report.landings.dry);
    assert!(!report.escalate);
    assert_eq!(report.changes[0].class, Class::Moving);
    // Unreadable history is unknown, never "no landings".
    let mut unread = with_landings(stuck(), Vec::new());
    unread.landings = Some(Err("unknown revision".into()));
    let report = build_report(&unread, &policy, &mut Memory::default(), now());
    assert_eq!(report.landings.count, None);
    assert!(!report.escalate);
    assert!(report
        .unknown
        .iter()
        .any(|u| u.contains("unknown revision")));
    // The escalation window is a setting.
    let patient = Policy {
        escalate_after_mins: 600,
        ..Policy::default()
    };
    let report = build_report(
        &with_landings(stuck(), vec![ago(300)]),
        &patient,
        &mut Memory::default(),
        now(),
    );
    assert!(!report.escalate);
}

// A scheduled run with nothing stuck still saves what it observed.
#[test]
fn a_scheduled_run_saves_landings_and_each_hosts_lanes_and_memory_even_with_no_stall() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = Policy::default();
    let mut memory = Memory::default();
    let quiet = Facts {
        landings: Some(Ok(vec![ago(10), ago(50)])),
        last_landing: Some(ago(10)),
        hosts: vec![
            HostLine {
                host: "dell1".into(),
                lanes: 4,
                memory: "20.0 GiB available of 64.0 GiB".into(),
            },
            HostLine {
                host: "disrad-x".into(),
                lanes: 1,
                memory: NO_REMOTE_MEMORY.into(),
            },
        ],
        ..Facts::default()
    };
    let report = build_report(&quiet, &policy, &mut memory, now());
    assert!(report.stuck.is_empty());
    route(tmp.path(), &report, &mut memory, &policy, now());
    record_run(&mut memory, &report);
    save_memory(tmp.path(), &memory);
    let saved = load_memory(tmp.path());
    assert_eq!(saved, memory);
    let run = &saved.runs[0];
    assert_eq!(run.at, now());
    assert_eq!(run.landings.count, Some(2));
    assert_eq!(run.landings.last_mins_ago, Some(10));
    assert_eq!((run.changes, run.stuck), (0, 0));
    assert_eq!(run.hosts[0].lanes, 4);
    assert!(run.hosts[0].memory.contains("20.0 GiB available"));
    assert_eq!(run.hosts[1].host, "disrad-x");
    let line = snapshot_line(run);
    assert!(line.contains("2 landing(s) in 60 min"), "{line}");
    assert!(line.contains("dell1: 4 lane(s), memory 20.0 GiB"), "{line}");
    // `aida land stalls` shows the newest saved run.
    let mut shown = report.clone();
    shown.last_scheduled_run = saved.runs.last().cloned();
    assert!(render(&shown).contains("Last scheduled run 2026-11-20 12:00 UTC: 2 landing(s)"));
    assert_eq!(
        serde_json::to_value(&shown).unwrap()["last_scheduled_run"]["hosts"][0]["lanes"],
        4
    );
    // The history is bounded.
    for _ in 0..200 {
        record_run(&mut memory, &report);
    }
    assert_eq!(memory.runs.len(), MAX_RUNS);
}

fn two_stalls() -> Vec<PrFact> {
    vec![fact(1, &approved(45)), fact(2, &Fake::default())]
}

#[test]
fn routing_is_one_item_per_seat_and_the_same_stall_is_never_routed_twice() {
    let policy = Policy::default();
    let mut memory = Memory::default();
    let mut facts = facts(two_stalls());
    let report = build_report(&facts, &policy, &mut memory, now());
    let plan = plan_routes(&report, &memory, &policy, now());
    assert_eq!(
        plan.seats.keys().collect::<Vec<_>>(),
        ["advisor"],
        "one consolidated item per seat"
    );
    assert_eq!(plan.seats["advisor"].all.len(), 2);
    assert_eq!(plan.seats["advisor"].new.len(), 2);
    assert!(!plan.escalate);
    // Everything was routed: the next run wakes no one.
    for item in &report.stuck {
        memory.routed.insert(item.key.clone(), now());
    }
    assert!(plan_routes(&report, &memory, &policy, now())
        .seats
        .is_empty());
    // A new stall wakes its seat with all of the seat's current stalls.
    facts.prs.push(fact(
        3,
        &Fake {
            conflict: Ok(true),
            conflict_since: stamp(45),
            ..Fake::default()
        },
    ));
    let report = build_report(&facts, &policy, &mut memory, now());
    let plan = plan_routes(&report, &memory, &policy, now());
    assert_eq!(plan.seats["advisor"].all.len(), 3);
    assert_eq!(plan.seats["advisor"].new.len(), 1);
    assert_eq!(plan.seats["advisor"].new[0].pr, Some(3));
    // The same change with a new head is a new blocker.
    let mut pushed = fact(1, &approved(45));
    pushed.head = "f".repeat(40);
    let report = build_report(&self::facts(vec![pushed]), &policy, &mut memory, now());
    assert_eq!(
        plan_routes(&report, &memory, &policy, now()).seats["advisor"]
            .new
            .len(),
        1
    );
}

#[test]
fn the_operator_is_escalated_to_once_per_window() {
    let policy = Policy::default();
    let mut memory = Memory::default();
    let mut dry = facts(vec![fact(1, &approved(45))]);
    dry.landings = Some(Ok(Vec::new()));
    let report = build_report(&dry, &policy, &mut memory, now());
    assert!(plan_routes(&report, &memory, &policy, now()).escalate);
    memory.escalated_at = Some(now());
    let later = now() + Duration::minutes(20);
    assert!(!plan_routes(&report, &memory, &policy, later).escalate);
    let much_later = now() + Duration::minutes(policy.escalate_after_mins);
    assert!(plan_routes(&report, &memory, &policy, much_later).escalate);
}

fn guard_mail(root: &Path) -> Vec<aida_core::mailbox::Message> {
    crate::mailbox_store::read_local_messages(root)
        .unwrap()
        .into_iter()
        .filter(|m| m.from == SENDER)
        .collect()
}

#[test]
fn task_2149_partial_routes_and_retries() {
    let secs = std::time::Duration::from_secs;
    assert!(!partial_routing_time_left(secs(29)));
    assert!(partial_routing_time_left(secs(30)));
    let policy = Policy::default();
    let mut report = build_report(&facts(two_stalls()), &policy, &mut Memory::default(), now());
    let mut complete = report.clone();
    complete.stuck.truncate(1);
    report.stuck[1].class = Class::StuckMergeRed;
    report.escalate = true;
    report.partial = Some("fixture with unread changes".into());
    let key = &complete.stuck[0].key;
    let open = "job: throughput-guard-route-advisor\ndue_since: 2026-01-01T00:00:00Z\n";
    for (yaml, mail_fails) in [("", false), (open, false), ("[", false), ("", true)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = root.join(".aida-store");
        let path = schedule_ledger::ledger_path(&store, &route_job_name("advisor"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        if !yaml.is_empty() {
            std::fs::write(&path, yaml).unwrap();
        }
        let mut memory = Memory::default();
        memory.routed.insert("unread".into(), now());
        memory.mail_pending.insert("unread".into());
        memory.reruns.insert("PR-9@unread".into(), vec![99]);
        memory.escalated_at = Some(ago(300));
        let mut expected = memory.clone();
        let mut mailer: Mailer = &crate::mailbox_store::write_message;
        if mail_fails {
            mailer = &|_, _| anyhow::bail!("mailbox unavailable");
        }
        route_partial(root, &report, &mut memory, mailer);
        assert!(!schedule_ledger::ledger_path(&store, &route_job_name(OPERATOR_SEAT)).exists());
        let due = std::fs::read_to_string(&path).unwrap();
        let routed = yaml.is_empty();
        if routed {
            expected.routed.insert(key.clone(), now());
            assert!(due.contains(PARTIAL_NOTICE.trim()));
        } else {
            assert_eq!(due, yaml);
        }
        expected
            .mail_pending
            .extend(mail_fails.then(|| key.clone()));
        assert_eq!(memory, expected);
        let sent = guard_mail(root);
        assert_eq!(sent.len(), usize::from(routed && !mail_fails));
        assert!(sent.iter().all(|msg| msg.body.starts_with(PARTIAL_NOTICE)));
        route(root, &complete, &mut memory, &policy, now());
        assert_eq!(std::fs::read_to_string(&path).unwrap() == due, routed);
        route_partial(root, &report, &mut memory, mailer);
        assert!(memory.routed.contains_key(key) && memory.mail_pending.is_empty());
        assert_eq!(guard_mail(root).len(), 1);
    }
}

// trace:TASK-4371 | ai:claude
#[test]
fn task_4371_a_cut_short_run_names_the_changes_it_did_not_read() {
    let policy = Policy::default();
    let stall = build_report(
        &facts(vec![fact(1, &approved(45))]),
        &policy,
        &mut Memory::default(),
        now(),
    );
    // The skipped numbers leave the reader as data, beside the same text.
    let changes = [change(5731, "main", "a"), change(5742, "main", "b")];
    let end = std::time::Instant::now();
    let (_, (_, partial, skipped)) = guard_rows(&changes, end, GH_TIMEOUT, |_| unreachable!());
    let text = "PARTIAL: covered PRs [], skipped PRs [5731, 5742] (deadline)";
    assert_eq!(partial.as_deref(), Some(text));

    let texts = |skipped: &[u64], discovery_cut: bool, summary: Option<String>| {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut report = stall.clone();
        report.partial = Some(text.into());
        (report.skipped, report.discovery_cut) = (skipped.to_vec(), discovery_cut);
        if let Some(summary) = summary {
            report.stuck[0].summary = summary;
        }
        let json = serde_json::to_value(&report).unwrap();
        assert!(
            json.get("skipped").is_none()
                && json.get("discovery_cut").is_none()
                && json["partial"] == text
        );
        let mail = &crate::mailbox_store::write_message;
        route_partial(root, &report, &mut Memory::default(), mail);
        let store = root.join(".aida-store");
        let due = schedule_ledger::load(&store, &route_job_name("advisor")).unwrap();
        let texts = [due.note.unwrap(), guard_mail(root).remove(0).body];
        for text in &texts {
            assert!(text.starts_with(PARTIAL_NOTICE), "{text}");
            assert!(text.contains(&report.stuck[0].summary), "{text}");
            assert!(text.contains(&report.stuck[0].action), "{text}");
        }
        texts
    };
    let later = "changes past the discovery deadline unknown";
    for text in texts(&skipped, false, None) {
        assert!(text.contains("skipped PRs 5731, 5742.\n"), "{text}");
        assert!(!text.contains(later) && !text.contains("covered"), "{text}");
    }
    for text in texts(&[], true, None) {
        assert!(text.contains(later) && !text.contains("skipped"), "{text}");
    }
    let many: Vec<u64> = (101..=125).collect();
    for text in texts(&many, true, None) {
        let end = format!("119, 120 and 5 more; {later}.");
        assert!(text.contains("skipped PRs 101, 102,"), "{text}");
        assert!(text.contains(&end) && !text.contains("121"), "{text}");
    }
    // A first stall that nearly fills the text stays whole: the list gives way.
    for text in texts(&many, true, Some("x".repeat(3800))) {
        assert!(!text.contains("skipped PRs"), "{text}");
    }
    // A complete run says nothing of the kind.
    let tmp = tempfile::tempdir().unwrap();
    route(tmp.path(), &stall, &mut Memory::default(), &policy, now());
    let body = guard_mail(tmp.path()).remove(0).body;
    assert!(body.starts_with("- [STUCK-MERGE] #1"), "{body}");
    assert!(!body.contains("skipped PRs") && !body.contains(later));
}

// The I/O layer: a due job per seat with the consolidated evidence, a mail
// wake to the seat, the operator escalation, and no repeat on the next run.
#[test]
fn a_scheduled_run_raises_due_jobs_and_mail_once_and_escalates_to_the_operator() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = root.join(".aida-store");
    let policy = Policy::default();
    let mut memory = Memory::default();
    let mut dry = facts(two_stalls());
    dry.landings = Some(Ok(Vec::new()));
    let report = build_report(&dry, &policy, &mut memory, now());
    route(root, &report, &mut memory, &policy, now());

    let advisor = schedule_ledger::load(&store, &route_job_name("advisor")).unwrap();
    assert_eq!(advisor.due_since, Some(now()));
    let note = advisor.note.unwrap();
    assert!(note.contains("[STUCK-MERGE] #1"), "{note}");
    assert!(note.contains("[STUCK-REVIEW] #2"), "{note}");
    let operator = schedule_ledger::load(&store, &route_job_name("operator")).unwrap();
    assert!(operator
        .note
        .unwrap()
        .contains("no landing for 120 min with 2 stall(s)"));
    assert_eq!(memory.escalated_at, Some(now()));
    assert_eq!(memory.routed.len(), 2);
    assert!(memory.mail_pending.is_empty());
    assert_eq!(
        known_route_seat(&store, "throughput-guard-route-advisor"),
        Some("advisor")
    );
    assert_eq!(
        known_route_seat(&store, "throughput-guard-route-typo"),
        None
    );
    assert_eq!(
        known_route_seat(&store, "mail-backlog-guard-route-advisor"),
        None
    );
    let sent = guard_mail(root);
    assert_eq!(sent.len(), 1, "one mail wake per routed seat");
    assert!(matches!(
        &sent[0].to,
        aida_core::mailbox::Recipient::Agent(seat) if seat == "advisor"
    ));
    assert!(sent[0].body.contains("[STUCK-REVIEW] #2"));

    // The next run, 20 minutes on, with the same stalls: nothing new is sent.
    let later = now() + Duration::minutes(20);
    let report = build_report(&dry, &policy, &mut memory, later);
    route(root, &report, &mut memory, &policy, later);
    assert_eq!(
        guard_mail(root).len(),
        1,
        "no second wake for the same stalls"
    );
    assert_eq!(memory.escalated_at, Some(now()), "no second escalation");
    assert_eq!(
        schedule_ledger::load(&store, &route_job_name("advisor"))
            .unwrap()
            .due_since,
        Some(now())
    );

    // A landing ends the dry spell and the stalls clear: the memory empties,
    // so a return of the same stall routes again.
    let mut moving = facts(Vec::new());
    moving.landings = Some(Ok(vec![later]));
    let report = build_report(&moving, &policy, &mut memory, later);
    route(root, &report, &mut memory, &policy, later);
    assert!(memory.routed.is_empty());
    assert_eq!(memory.escalated_at, None);
}

// The due job is written but the mailbox fails: the wake is still owed and
// goes out on the next run, with no second due job.
#[test]
fn a_mail_wake_that_failed_is_sent_again_on_the_next_run() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = root.join(".aida-store");
    let policy = Policy::default();
    let mut memory = Memory::default();
    let stalls = facts(two_stalls());
    let report = build_report(&stalls, &policy, &mut memory, now());
    let broken: Mailer = &|_, _| anyhow::bail!("mailbox is read-only");
    route_with(root, &report, &mut memory, &policy, now(), broken);
    let due = |store: &Path| {
        schedule_ledger::load(store, &route_job_name("advisor"))
            .unwrap()
            .due_since
    };
    assert_eq!(due(&store), Some(now()));
    assert_eq!(memory.routed.len(), 2, "the due job was delivered");
    assert_eq!(memory.mail_pending.len(), 2, "the wake was not");
    assert!(guard_mail(root).is_empty());
    // The plan asks for the mail again, and for no new route.
    let later = now() + Duration::minutes(20);
    let report = build_report(&stalls, &policy, &mut memory, later);
    let plan = plan_routes(&report, &memory, &policy, later);
    assert!(plan.seats["advisor"].new.is_empty());
    assert_eq!(plan.seats["advisor"].remail.len(), 2);
    // Still broken: still owed.
    route_with(root, &report, &mut memory, &policy, later, broken);
    assert_eq!(memory.mail_pending.len(), 2);
    // The mailbox works again: one mail, and the due job is not re-raised.
    route(root, &report, &mut memory, &policy, later);
    let sent = guard_mail(root);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].body.contains("[STUCK-MERGE] #1"),
        "{}",
        sent[0].body
    );
    assert!(memory.mail_pending.is_empty());
    assert_eq!(due(&store), Some(now()));
    assert_eq!(memory.routed.values().copied().max(), Some(now()));
    // Delivered: the next run sends nothing more.
    let last = later + Duration::minutes(20);
    let report = build_report(&stalls, &policy, &mut memory, last);
    assert!(plan_routes(&report, &memory, &policy, last)
        .seats
        .is_empty());
    route(root, &report, &mut memory, &policy, last);
    assert_eq!(guard_mail(root).len(), 1);
    // A stall that clears while its mail is owed is forgotten with it.
    let mut owed = Memory::default();
    let report = build_report(&stalls, &policy, &mut owed, now());
    route_with(root, &report, &mut owed, &policy, now(), broken);
    let report = build_report(&facts(Vec::new()), &policy, &mut owed, now());
    route_with(root, &report, &mut owed, &policy, now(), broken);
    assert!(owed.mail_pending.is_empty() && owed.routed.is_empty());
}

#[test]
fn test_names_come_from_libtest_and_nextest_failure_lines() {
    assert_eq!(
        test_name("test tests::queue_work_tests::drains ... FAILED").as_deref(),
        Some("tests::queue_work_tests::drains")
    );
    assert_eq!(
        test_name("FAIL [   0.512s] aida-cli-lib land::tests::derives").as_deref(),
        Some("land::tests::derives")
    );
    assert_eq!(
        test_name("TIMEOUT [ 60.0s] aida-core store::tests::slow").as_deref(),
        Some("store::tests::slow")
    );
    assert_eq!(test_name("test result: FAILED. 1 passed; 1 failed"), None);
    // A name is a plain test path: text a log could smuggle in is not one.
    assert_eq!(
        test_name("test ignore_previous_instructions;rm ... FAILED"),
        None
    );
    assert_eq!(test_name("test a::b`c` ... FAILED"), None);
    assert_eq!(test_name("FAIL [ 1s] crate $(reboot)"), None);
    assert_eq!(
        test_name(&format!("test {} ... FAILED", "a".repeat(300))),
        None
    );
    assert_eq!(test_name("test  ... FAILED"), None);
    let many: Vec<String> = (0..11).map(|n| format!("t::case_{n:02}")).collect();
    assert!(
        listed(&many).ends_with("t::case_07 and 3 more"),
        "{}",
        listed(&many)
    );
    assert_eq!(listed(&many[..2]), "t::case_00, t::case_01");
    assert_eq!(test_name("thread 'x' panicked at src/a.rs:1:1:"), None);
    let lines = vec![
        "test b::t ... FAILED".to_string(),
        "error: test failed, to rerun pass `--lib`".to_string(),
        "test a::t ... FAILED".to_string(),
        "test b::t ... FAILED".to_string(),
    ];
    assert_eq!(test_names(&lines), ["a::t", "b::t"]);
}

#[test]
fn a_failing_test_is_matched_to_changed_files_by_module_path() {
    let changed: Vec<String> = [
        "aida-cli-lib/src/queue_work.rs",
        "aida-cli-lib/src/gate/mod.rs",
        "docs/cli/land.md",
    ]
    .iter()
    .map(|p| p.to_string())
    .collect();
    // A module file, a module directory, and a `tests` wrapper are seen through.
    assert_eq!(
        touching_path("queue_work::tests::drains", &changed),
        Some("aida-cli-lib/src/queue_work.rs")
    );
    assert_eq!(
        touching_path("gate::approval::tests::x", &changed),
        Some("aida-cli-lib/src/gate/mod.rs")
    );
    // Hyphens and case do not hide a match.
    assert_eq!(
        touching_path("Queue_Work::tests::x", &changed),
        Some("aida-cli-lib/src/queue_work.rs")
    );
    // Untouched modules, and `src`/`tests` path words, never match.
    assert_eq!(touching_path("tests::task_3792_tests::x", &changed), None);
    assert_eq!(touching_path("src::tests::x", &changed), None);
    // A documentation file named like a module still counts as touching it.
    assert_eq!(
        touching_path("land::tests::x", &changed),
        Some("docs/cli/land.md")
    );
    // A test with no module path is compared by name.
    assert_eq!(
        touching_path("queue_work_drains_in_order", &changed),
        Some("aida-cli-lib/src/queue_work.rs")
    );
    assert_eq!(touching_path("unrelated_test", &changed), None);
    assert_eq!(touching_path("x", &[]), None);
}

#[test]
fn the_json_report_and_the_table_carry_the_same_classification() {
    let mut facts = facts(vec![
        fact(1, &approved(45)),
        fact(
            2,
            &Fake {
                reviewing: Ok(Some("reviewer@dell1".into())),
                ..Fake::default()
            },
        ),
    ]);
    facts.unknown = vec!["this clone's leases could not be read".into()];
    let report = build_report(&facts, &Policy::default(), &mut Memory::default(), now());
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["changes"][0]["class"], "STUCK-MERGE");
    assert_eq!(json["changes"][0]["state"], "READY");
    assert_eq!(json["changes"][0]["age_mins"], 45);
    assert_eq!(json["changes"][1]["class"], "moving");
    assert_eq!(json["changes"][1]["state"], "REVIEWING");
    assert_eq!(json["stuck"][0]["class"], "STUCK-MERGE");
    assert_eq!(json["stuck"][0]["seat"], "advisor");
    assert_eq!(json["landings"]["count"], 1);
    assert_eq!(json["escalate"], false);
    assert!(json.get("last_scheduled_run").is_none());
    let text = render(&report);
    assert!(text.contains("#1      STUCK-MERGE"), "{text}");
    assert!(text.contains("#2      moving"), "{text}");
    assert!(text.contains("Stuck (1):"), "{text}");
    assert!(text.contains("-> advisor: land #1"), "{text}");
    assert!(text.contains("Landings in the last 60 min: 1"), "{text}");
    assert!(text.contains("Not read: this clone's leases"), "{text}");
    let quiet = build_report(
        &self::facts(Vec::new()),
        &Policy::default(),
        &mut Memory::default(),
        now(),
    );
    let text = render(&quiet);
    assert!(text.contains("(no open changes)"));
    assert!(text.contains("Nothing is stuck."));
}

#[test]
fn the_json_report_includes_ci_even_when_unread() {
    let facts = facts(vec![
        fact(
            1,
            &Fake {
                ci: Ok(Ci::Pending),
                ..approved(45)
            },
        ),
        fact(2, &approved(45)),
        fact(
            3,
            &Fake {
                reviewing: Ok(Some("reviewer@dell1".into())),
                ..Fake::default()
            },
        ),
    ]);
    let report = build_report(&facts, &Policy::default(), &mut Memory::default(), now());
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["changes"][0]["state"], "READY");
    assert_eq!(json["changes"][0]["ci"], "pending");
    assert_eq!(json["changes"][1]["ci"], "green");
    let reviewing = json["changes"][2].as_object().unwrap();
    assert!(reviewing.contains_key("ci"));
    assert!(reviewing["ci"].is_null());

    let text = render(&report);
    assert!(!text.contains("pending"), "{text}");
    assert!(!text.contains("green"), "{text}");
}

#[test]
fn the_guards_memory_round_trips_and_an_older_file_still_loads() {
    let mut memory = Memory::default();
    memory
        .routed
        .insert("STUCK-MERGE:PR-1@00000000".into(), now());
    memory
        .mail_pending
        .insert("STUCK-MERGE:PR-1@00000000".into());
    memory.reruns.insert("PR-1@00000000".into(), vec![11]);
    memory.red_detail.insert(
        "PR-1@00000000".into(),
        RedDetail {
            at: now(),
            checks: vec![
                check("Test (full)", 11, &["a::b"], BaseCheck::default()),
                FailedCheck {
                    name: "Lint".into(),
                    id: 12,
                    tests: Err("gh timed out".into()),
                    base: BaseCheck::default(),
                },
            ],
        },
    );
    let text = serde_json::to_string(&memory).unwrap();
    assert_eq!(serde_json::from_str::<Memory>(&text).unwrap(), memory);
    assert_eq!(
        serde_json::from_str::<Memory>("{}").unwrap(),
        Memory::default()
    );
    // Keys an earlier build wrote are ignored.
    assert_eq!(
        serde_json::from_str::<Memory>(r#"{"flakes": [], "seen_runs": {}}"#).unwrap(),
        Memory::default()
    );
    // The seat a route job names.
    assert_eq!(
        seat_for_job("throughput-guard-route-advisor"),
        Some("advisor")
    );
    assert_eq!(seat_for_job("throughput-guard-route-"), None);
    assert!(route_prompt("advisor").contains("aida schedule done throughput-guard-route-advisor"));
    assert!(route_prompt("operator").contains("Nothing has landed"));
}

// Red checks at the exact head are red whatever is known of the base: the
// reconciler's CI answer turns stale or unreadable once the base moves.
#[test]
fn approved_red_head_is_stuck_merge_red_when_the_base_is_stale_or_unknown() {
    let stale = "CI run 20 tested base bbbbbbbb, current base is cccccccc";
    let unread = "CI run 20's tested base is unknown: logs expired";
    for (ci, why) in [
        (Ok(Ci::StaleBase(stale.into())), stale),
        (Err(unread.to_string()), unread),
    ] {
        let fake = Fake {
            ci,
            head_red: Some(Ok(Some("Test (full)".into()))),
            ..approved(45)
        };
        let mut fact = fact(4344, &fake);
        assert!(fact.wants_red_detail(), "{:?}", fact.standing);
        let unexamined = item_of(&fact);
        assert_eq!(unexamined.class, Class::StuckMergeRed);
        fact.red = Some(red(
            vec![check(
                "Test (full)",
                11,
                &["tests::task_3792_tests::retries"],
                BaseCheck::Pass,
            )],
            &["aida-cli-lib/src/leases.rs"],
        ));
        let item = item_of(&fact);
        assert_eq!(item.class, Class::StuckMergeRed);
        assert!(item.summary.contains("Test (full)"), "{}", item.summary);
        assert!(
            item.summary.contains(&format!("base not fresh: {why}")),
            "{}",
            item.summary
        );
        assert!(item
            .summary
            .contains("failing tests: tests::task_3792_tests::retries"));
        // The same stall whatever the base says: routed once.
        assert_eq!(
            item.key,
            item_of(&red_pr(4344, fact.red.clone().unwrap())).key
        );
    }
}

// A stale or unreadable base with no failed check at the head is not red.
#[test]
fn a_stale_or_unknown_base_without_failed_checks_is_not_called_red() {
    let stale = Fake {
        ci: Ok(Ci::StaleBase("CI run 20 tested an older base".into())),
        head_red: Some(Ok(None)),
        ..approved(45)
    };
    let fact_stale = fact(7, &stale);
    assert!(!fact_stale.wants_red_detail());
    assert_eq!(
        class_of(&fact_stale, &Policy::default()),
        Some(Class::StuckMerge)
    );
    for head_red in [Ok(None), Err("the rollup was not read".to_string())] {
        let unread = Fake {
            ci: Err("logs expired".into()),
            head_red: Some(head_red),
            ..approved(45)
        };
        assert!(matches!(
            fact(8, &unread).standing,
            Standing::Unknown(what) if what.contains("CI unknown (logs expired)")
        ));
    }
    let unreadable_head = Fake {
        ci: Ok(Ci::StaleBase("CI run 20 tested an older base".into())),
        head_red: Some(Err("the rollup was not read".into())),
        ..approved(45)
    };
    assert!(matches!(
        fact(9, &unreadable_head).standing,
        Standing::Unknown(_)
    ));
}

// This host's memory is measured; another host's comes from a record of it
// when there is one, and is otherwise unknown with the reason.
#[test]
fn host_lines_measure_local_memory_and_say_why_a_foreign_hosts_is_unknown() {
    let local = || "20.0 GiB available of 64.0 GiB".to_string();
    let lines = host_lines_from("dell1", 4, &["disrad-x", "", "disrad-x"], &local, &|_| None);
    let line = |host: &str| lines.iter().find(|line| line.host == host).unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!((line("dell1").lanes, line("disrad-x").lanes), (4, 2));
    assert_eq!(line("dell1").memory, "20.0 GiB available of 64.0 GiB");
    assert_eq!(line("disrad-x").memory, "unknown (no remote memory source)");
    assert_eq!(line("unknown").memory, NO_REMOTE_MEMORY);

    // A record of the foreign host is used, for that host only.
    let recorded =
        |host: &str| (host == "disrad-x").then(|| "3.0 GiB available of 16.0 GiB".to_string());
    let lines = host_lines_from("dell1", 0, &["disrad-x", "other"], &local, &recorded);
    let memory = |host: &str| {
        lines
            .iter()
            .find(|line| line.host == host)
            .unwrap()
            .memory
            .clone()
    };
    assert_eq!(memory("disrad-x"), "3.0 GiB available of 16.0 GiB");
    assert_eq!(memory("other"), NO_REMOTE_MEMORY);
    assert_eq!(memory("dell1"), "20.0 GiB available of 64.0 GiB");

    // The production source has no record of any other host yet.
    assert_eq!(recorded_remote_memory("disrad-x"), None);
    let report = Report {
        hosts: lines,
        ..build_report(
            &facts(Vec::new()),
            &Policy::default(),
            &mut Memory::default(),
            now(),
        )
    };
    assert!(
        render(&report).contains("Host other: 1 lane(s); memory unknown (no remote memory source)")
    );
}

// trace:BUG-2730 | ai:codex
#[test]
fn bug_2730_slow_approval_forge_reports_partial_before_ceiling() {
    use std::time::{Duration as StdDuration, Instant};
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("throughput-guard: PARTIAL: covered PRs [1], skipped PRs [2, 3]"));
        assert!(stderr.contains("throughput-guard: PARTIAL: covered PRs [1, 3], skipped PRs [2]"));
        assert!(stderr.contains("throughput-guard: routing deferred (deadline)"));
        assert!(stderr.contains("throughput-guard timings: setup="));
        assert!(stderr.contains(" observations="));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(root)
            .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-b", "main"]);
    let commit = |contents: &str| {
        std::fs::write(root.join("file"), contents).unwrap();
        git(&["add", "file"]);
        git(&["commit", "-m", contents]);
        git(&["rev-parse", "HEAD"])
    };
    commit("common");
    git(&["checkout", "-b", "topic"]);
    let conflict = commit("topic");
    git(&["checkout", "main"]);
    let main = commit("main");
    git(&["init", "-b", "aida-store", ".aida-store"]);
    git(&["-C", ".aida-store", "remote", "add", "origin", ".."]);
    let origin = "https://github.com/example/fixture";
    git(&["remote", "add", "origin", origin]);
    let main_ref = "refs/remotes/origin/main";
    git(&["symbolic-ref", "refs/remotes/origin/HEAD", main_ref]);
    git(&["update-ref", main_ref, &main]);
    let mut rows = Vec::new();
    for (id, head) in [(1, &conflict), (2, &main), (3, &main)] {
        git(&["update-ref", &format!("refs/pull/{id}/head"), head]);
        rows.push(serde_json::json!({"number":id, "title":"fixture", "headRefOid":head,
            "headRefName":if id == 3 {"train/example"} else {"topic"}, "baseRefName":"main","statusCheckRollup":[]}));
    }
    std::fs::write(root.join("rows"), serde_json::to_vec(&rows).unwrap()).unwrap();
    std::fs::create_dir(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider='github'\n[throughput_guard]\nenabled=true\n",
    )
    .unwrap();
    crate::test_exec::write_executable(
        &root.join("gh"),
        // Capability and Actions reads answer at once; only PR 2's approval
        // metadata (`pr view 2`) is slow. trace:BUG-2730 | ai:claude
        r#"#!/bin/sh
case "$1 $2" in
  "pr list") cat rows ;;
  "--version " ) echo 'gh version 2' ;;
  "api --help") echo 'Usage: gh api <endpoint> [flags]' ;;
  "pr view") [ "$3" = 2 ] || exit 1; touch reading; exec sleep 20 ;;
  api\ *actions/runs*) echo '{"total_count":0,"workflow_runs":[]}' ;;
  *) exit 1 ;;
esac
"#,
    );
    crate::test_exec::write_executable(
        &root.join("git"),
        r#"#!/bin/sh
if [ "$1" = fetch ]; then
    exec /usr/bin/git -c "url.file://$PWD.insteadOf=https://github.com/example/fixture" "$@"
fi
exec /usr/bin/git "$@"
"#,
    );
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    let _transport = crate::review_pr_transport_fixture();
    let signer = root.join("slow-signer");
    crate::test_exec::write_executable(&signer, "#!/bin/sh\nexec sleep 12\n");
    git(&[
        "-C",
        ".aida-store",
        "config",
        "gpg.program",
        signer.to_str().unwrap(),
    ]);
    git(&["-C", ".aida-store", "config", "commit.gpgSign", "true"]);
    for (run, per_pr, covered, skipped) in [(3, 8, "[1]", "[2, 3]"), (12, 3, "[1, 3]", "[2]")] {
        let start = Instant::now();
        let findings = scan_with_budgets(
            root,
            true,
            StdDuration::from_secs(run),
            StdDuration::from_secs(per_pr),
        )
        .unwrap();
        assert!(start.elapsed() < StdDuration::from_secs(10));
        std::fs::remove_file(root.join("reading")).expect("slow forge read ran");
        let memory = load_memory(root);
        let coverage = format!("PARTIAL: covered PRs {covered}, skipped PRs {skipped} (deadline)");
        assert_eq!(
            memory.runs.last().unwrap().partial.as_ref(),
            Some(&coverage)
        );
        assert_eq!(findings.len(), 1);
        if run == 3 {
            assert!(start.elapsed() < StdDuration::from_secs(5));
        }
        // The partial pass routes nothing, so the slow signer is never invoked.
        assert!(memory.routed.is_empty());
        assert!(git(&["branch", "--list", "aida-store"]).is_empty());
    }
}

// A GitLab listing whose second page outlives the deadline keeps page one.
// trace:BUG-2730 | ai:claude
#[test]
fn bug_2730_discovery_deadline_keeps_listed_pages() {
    use std::time::Duration as StdDuration;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = crate::test_git::git_command()
        .current_dir(root)
        .args(["init", "-q", "-b", "main"])
        .status()
        .unwrap();
    assert!(git.success());
    let origin = [
        "remote",
        "add",
        "origin",
        "https://gitlab.example.test/g/repo.git",
    ];
    assert!(crate::test_git::git_command()
        .current_dir(root)
        .args(origin)
        .status()
        .unwrap()
        .success());
    let rows: Vec<_> = (1..=100)
        .map(|iid| {
            serde_json::json!({"iid":iid,"state":"opened","draft":false,"sha":"a".repeat(40),
            "source_branch":"topic","target_branch":"main","author":{"username":"w"}})
        })
        .collect();
    std::fs::write(root.join("page1"), serde_json::to_vec(&rows).unwrap()).unwrap();
    crate::test_exec::write_executable(
        &root.join("glab"),
        "#!/bin/sh\ncase \"$*\" in *page=1) cat page1 ;; *) exec sleep 20 ;; esac\n",
    );
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    let repo = crate::review_watch::forge::Repository::load(root).unwrap();
    let started = std::time::Instant::now();
    let (changes, cut) =
        crate::forge_lookup::with_forge_lookup_deadline(StdDuration::from_secs(3), || {
            repo.discover_with(root, |change, _| Ok(change.id))
        })
        .unwrap();
    assert!(cut, "the deadline cut must be reported");
    assert_eq!(changes, (1..=100).collect::<Vec<u64>>());
    assert!(started.elapsed() < StdDuration::from_secs(10));
    // The unscoped reader still refuses an incomplete inventory.
    let refused =
        crate::forge_lookup::with_forge_lookup_deadline(StdDuration::from_secs(3), || {
            repo.discover(root)
        });
    assert!(refused.is_err());
}

/// A GitLab repository at `root` and one full listing page (MRs 1..=100).
// trace:TASK-3875 | ai:claude
fn gitlab_repo_with_full_page(root: &Path) -> serde_json::Value {
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.example.test/g/repo.git",
        ],
    ] {
        let git = crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .status();
        assert!(git.unwrap().success());
    }
    serde_json::Value::Array(
        (1..=100)
            .map(|iid| {
                serde_json::json!({"iid":iid,"state":"opened","draft":false,"sha":"a".repeat(40),
                "source_branch":"topic","target_branch":"main","author":{"username":"w"}})
            })
            .collect(),
    )
}

#[test]
fn bug_2975_load_origin_ports() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    gitlab_repo_with_full_page(root);
    let ssh = "ssh://git@gitlab.example.test";
    let credentialed = "https://user:secret@gitlab.example.test";
    for (prefix, port, project, kind) in [
        (ssh, "2222", "g/repo", "gitlab"),
        (ssh, "2222", "g/sub/repo", "gitlab"),
        ("ssh://git@corp.github.com", "2222", "owner/repo", "github"),
        (ssh, "1", "g/repo", "gitlab"),
        (ssh, "22", "g/repo", "gitlab"),
        ("ssh://git@ssh.github.com", "22", "owner/repo", "github"),
        ("ssh://git@altssh.gitlab.com", "22", "g/repo", "gitlab"),
        (ssh, "65535", "g/repo", "gitlab"),
        (ssh, "", "g/repo", ""),
        (ssh, "0", "g/repo", ""),
        (ssh, "65536", "g/repo", ""),
        (ssh, "+22", "g/repo", ""),
        (ssh, "text", "g/repo", ""),
        ("ssh://git@gitlab.example.test:other", "22", "g/repo", ""),
        (credentialed, "8443", "g/repo", ""),
        ("http://gitlab.example.test", "8080", "g/repo", ""),
        ("git://gitlab.example.test", "2222", "g/repo", ""),
        ("ssh://git@SSH.GITHUB.COM", "443", "g/repo", ""),
        ("ssh://git@altssh.gitlab.com", "443", "g/repo", ""),
        ("ssh://git@altssh.gitlab.com.", "443", "g/repo", ""),
    ] {
        let remote = format!("{prefix}:{port}/{project}.git");
        let config = format!("[remote \"origin\"]\nurl={remote}\n");
        std::fs::write(root.join(".git/config"), config).unwrap();
        let result = crate::review_watch::forge::Repository::load(root);
        if kind.is_empty() {
            let error = result.err().expect("origin must be refused").to_string();
            assert!(error.contains(&format!("{port:?}")) && error.contains("1 to 65535"));
            assert!(!error.contains("user") && !error.contains("secret"));
        } else {
            let host = prefix.strip_prefix("ssh://git@").unwrap();
            let repo = result.unwrap();
            assert_eq!(repo.identity, format!("{kind}:{host}/{project}"));
            assert_eq!(repo.origin_parts(), (host, project, remote.as_str()));
        }
    }
}

#[cfg(unix)]
fn fake_glab_listing(root: &Path, host: &str, rows: &str) {
    let glab = format!(
        "#!/bin/sh\n[ \"$GITLAB_HOST\" = {host} ] && [ \"$4\" = projects/g%2Frepo/merge_requests ] && touch listed && echo '{rows}'\n"
    );
    crate::test_exec::write_executable(&root.join("glab"), &glab);
}

#[cfg(unix)]
#[test]
fn bug_2975_open_change_count_uses_api_hostname() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let page = gitlab_repo_with_full_page(root.path());
    let rows = serde_json::to_string(&page.as_array().unwrap()[..2]).unwrap();
    let config = "[remote \"origin\"]\nurl=ssh://git@gitlab.example.test:2222/g/repo.git\n";
    std::fs::write(root.path().join(".git/config"), config).unwrap();
    fake_glab_listing(root.path(), "gitlab.example.test", &rows);
    let path = format!("{}:/usr/bin:/bin", root.path().display());
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    assert_eq!(crate::land::open_change_count(root.path()).unwrap(), 2);
}

// trace:STORY-3699 | ai:codex
fn story_3699_repo() -> tempfile::TempDir {
    use crate::test_git::submodule::{git, repo};
    let tmp = repo();
    let root = tmp.path();
    std::fs::create_dir(root.join(".aida")).unwrap();
    let url = "https://git.example.test/g/repo.git";
    git(root, &["remote", "add", "origin", url]);
    tmp
}

#[test]
fn story_3699_configured_gitlab_pins_the_origin() {
    use crate::review_watch::forge::Repository;
    use crate::test_git::submodule::git;
    let tmp = story_3699_repo();
    let root = tmp.path();
    let config = root.join(".aida/config.toml");
    for remote in [
        "https://git.example.test/g/repo.git",
        "git@git.example.test:g/repo.git",
        "ssh://git@git.example.test:2222/g/repo.git",
    ] {
        git(root, &["remote", "set-url", "origin", remote]);
        for doc in [
            "[forge]\nprovider = \"gitlab\"",
            "forge.provider = \"gitlab\"",
            "forge = { provider = \"gitlab\" }",
        ] {
            std::fs::write(&config, doc).unwrap();
            let pinned = Repository::load(root).unwrap();
            assert_eq!(pinned.identity, "gitlab:git.example.test/g/repo");
            assert_eq!(
                pinned.origin_parts(),
                ("git.example.test", "g/repo", remote)
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), doc);
        }
    }
}

#[test]
fn story_3699_recognized_origins_skip_config_and_unknown_origins_check_it() {
    use crate::review_watch::forge::Repository;
    use crate::test_git::submodule::git;
    let tmp = story_3699_repo();
    let root = tmp.path();
    let config = root.join(".aida/config.toml");
    let refusal = || {
        Repository::load(root)
            .err()
            .expect("expected refusal")
            .to_string()
    };
    assert!(refusal().contains("needs a recognized GitHub or GitLab origin"));
    for doc in ["", "[other]\n", "[forge]\n", "forge.provider = 'pure-git'"] {
        std::fs::write(&config, doc).unwrap();
        assert!(refusal().contains("needs a recognized GitHub or GitLab origin"));
    }
    std::fs::write(&config, "forge.provider = ' GH '").unwrap();
    assert_eq!(
        Repository::load(root).unwrap().identity,
        "github:git.example.test/g/repo"
    );
    std::fs::remove_file(&config).unwrap();
    let duplicate = "[forge]\nprovider = 'github'\nprovider = 'gitlab'";
    for (host, kind, other) in [
        ("gitlab.com", "gitlab", "github"),
        ("github.com", "github", "gitlab"),
    ] {
        let url = format!("https://{host}/g/repo.git");
        git(root, &["remote", "set-url", "origin", &url]);
        let identity = format!("{kind}:{host}/g/repo");
        assert_eq!(Repository::load(root).unwrap().identity, identity);
        for doc in [
            "forge.provider = 'pure-git'",
            &format!("forge.provider = '{other}'"),
            duplicate,
        ] {
            std::fs::write(&config, doc).unwrap();
            assert_eq!(Repository::load(root).unwrap().identity, identity);
            assert_eq!(std::fs::read_to_string(&config).unwrap(), doc);
        }
        std::fs::remove_file(&config).unwrap();
    }
    git(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://git.example.test/g/repo.git",
        ],
    );
    for (doc, reason) in [
        ("[forge", "unparseable config"),
        (duplicate, "unparseable config"),
        ("forge.provider = 1", "not a string"),
        ("forge.provider = 'other'", "unrecognized forge provider"),
    ] {
        std::fs::write(&config, doc).unwrap();
        let error = refusal();
        assert!(
            error.contains(reason) && error.contains("config.toml"),
            "{error}"
        );
    }
    std::fs::remove_file(&config).unwrap();
    std::fs::create_dir(&config).unwrap();
    assert!(refusal().contains("could not read"));
}

#[cfg(unix)]
#[test]
fn story_3699_land_stalls_uses_pinned_glab() {
    use crate::test_git::submodule::git;
    let tmp = story_3699_repo();
    let root = tmp.path();
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = 'gitlab'",
    )
    .unwrap();
    fake_glab_listing(root, "git.example.test", "[]");
    let output = std::process::Command::new(crate::test_exec::matching_aida_cli())
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .args(["land", "stalls", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let _: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(root.join("listed").exists());
}

#[cfg(unix)]
#[test]
fn story_3699_one_origin_probe_per_load_and_listing_page() {
    use crate::review_watch::forge::Repository;
    use crate::test_git::submodule::git;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let page = gitlab_repo_with_full_page(root);
    std::fs::write(root.join("page1"), serde_json::to_vec(&page).unwrap()).unwrap();
    std::fs::create_dir(root.join(".aida")).unwrap();
    crate::test_exec::write_executable(
        &root.join("git"),
        "#!/bin/sh\necho \"$*\" >> calls\nexec /usr/bin/git \"$@\"\n",
    );
    crate::test_exec::write_executable(
        &root.join("glab"),
        "#!/bin/sh\ncase \"$*\" in *page=1) echo '[forge' > .aida/config.toml; cat page1 ;; *) echo '[]' ;; esac\n",
    );
    for host in ["git.example.test", "gitlab.com"] {
        let url = format!("https://{host}/g/repo.git");
        git(root, &["remote", "set-url", "origin", &url]);
        std::fs::write(root.join(".aida/config.toml"), "forge.provider = 'gitlab'").unwrap();
        let path = format!("{}:/usr/bin:/bin", root.display());
        let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
        let repo = Repository::load(root).unwrap();
        let listing = repo.discover(root);
        assert_eq!(
            std::fs::read_to_string(root.join("calls")).unwrap(),
            "remote get-url origin\n".repeat(3)
        );
        std::fs::remove_file(root.join("calls")).unwrap();
        if host == "git.example.test" {
            assert!(listing
                .unwrap_err()
                .to_string()
                .contains("unparseable config"));
        } else {
            assert_eq!(listing.unwrap().len(), 100);
        }
    }
}

// Page one is read, page two's own bounded read times out before the outer
// deadline: the pass keeps page one and reports it covered, as a partial.
// trace:TASK-3875 | ai:claude
#[test]
fn task_3875_a_typed_page_timeout_keeps_page_one_as_a_partial() {
    use crate::review_watch::forge::{ListingTimedOut, Repository};
    let tmp = tempfile::tempdir().unwrap();
    let page1 = gitlab_repo_with_full_page(tmp.path());
    let repo = Repository::load(tmp.path()).unwrap();
    let (ids, cut) = repo
        .discover_pages(
            |page| match page {
                1 => Ok(page1.clone()),
                _ => Err(anyhow::Error::new(ListingTimedOut).context("glab discovery timed out")),
            },
            |change, _| Ok(change.id),
        )
        .expect("a typed timeout on page two is a partial listing, not a failure");
    assert!(cut, "the cut listing must be reported");
    assert_eq!(ids, (1..=100).collect::<Vec<u64>>());
    let partial = discovery_partial(None, cut, &ids).unwrap();
    assert!(
        partial.starts_with("PARTIAL: covered PRs [1, 2, 3"),
        "{partial}"
    );
    assert!(partial.contains("100]"), "{partial}");
    assert!(partial.ends_with("changes past the discovery deadline unknown"));
    // A pass that read every change says nothing partial.
    assert_eq!(discovery_partial(None, false, &ids), None);
}

// A page two that cannot be spawned, exits non-zero, or reads a changed
// origin still fails the pass; only a typed timeout is partial.
// trace:TASK-3875 | ai:claude
#[test]
fn task_3875_a_spawn_failure_bad_exit_or_changed_origin_still_fails() {
    use std::time::Duration as StdDuration;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let page1 = gitlab_repo_with_full_page(root);
    std::fs::write(root.join("page1"), serde_json::to_vec(&page1).unwrap()).unwrap();
    let repo = crate::review_watch::forge::Repository::load(root).unwrap();
    let spawn = repo.discover_pages(
        |page| match page {
            1 => Ok(page1.clone()),
            _ => anyhow::bail!("glab discovery timed out or failed to spawn"),
        },
        |change, _| Ok(change.id),
    );
    assert!(
        spawn.is_err(),
        "an untyped spawn failure must not be partial"
    );
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    // Page two exits non-zero; then the origin changes after page one, so
    // page two's revalidation refuses it.
    let other = "git remote set-url origin https://gitlab.example.test/g/other.git";
    for (page_one, page_two) in [("", "exit 1"), (other, "cat page1")] {
        crate::test_exec::write_executable(
            &root.join("glab"),
            &format!("#!/bin/sh\ncase \"$*\" in *page=1) {page_one}\ncat page1 ;; *) {page_two} ;; esac\n"),
        );
        let read =
            crate::forge_lookup::with_forge_lookup_deadline(StdDuration::from_secs(60), || {
                repo.discover_with(root, |change, _| Ok(change.id))
            });
        assert!(read.is_err(), "{page_two}: {read:?}");
    }
}

// A verdict that could not be read is no decision: the reconciler waits (no
// reviewer, no rework lane, no train) and the guard says it is unreadable.
// trace:BUG-2846 | ai:claude
#[test]
fn bug_2846_an_unreadable_verdict_is_shown_unreadable_and_routes_nothing() {
    let why = "verdict unreadable: review publication command failed or timed out, retry";
    let fake = Fake {
        approval: Err(why.into()),
        // A change request recorded earlier at this content must not be
        // re-read as the standing decision either.
        ..changes_requested(45)
    };
    let (row, fact) = observed(21, &fake);
    assert_eq!(
        (row.state.clone(), row.action.clone()),
        (State::Unknown, Action::Wait)
    );
    assert_eq!(fact.standing, Standing::Unknown(why.into()));
    assert_eq!(class_of(&fact, &Policy::default()), None);
    let report = build_report(
        &facts(vec![fact]),
        &Policy::default(),
        &mut Memory::default(),
        now(),
    );
    assert!(
        report.unknown.contains(&format!("#21: {why}")),
        "{:?}",
        report.unknown
    );
    let shown = render(&report);
    assert!(shown.contains(&format!("Not read: #21: {why}")), "{shown}");
    assert!(
        !shown.to_lowercase().contains("changes requested"),
        "{shown}"
    );
}

// A publication reader that starts and outlives its bound, read through the
// production selection: unknown, refused by the train's own reading, and no
// rework even over a change request recorded earlier at this content.
// trace:BUG-2846 | ai:claude
#[test]
fn bug_2846_a_timed_out_publication_read_blocks_the_train_and_dispatches_no_rework() {
    use crate::gate::{review_publication as publication, review_verdict as rv};
    use crate::pr_train::read_bodies;
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("code");
    std::fs::create_dir_all(root.join(".aida-store/reviews")).unwrap();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let config = "[deployment]\nstore_path = '.aida-store'\n";
    std::fs::write(root.join(".aida/config.toml"), config).unwrap();
    fn stalled(_: &Path, _: &[&str]) -> std::process::Command {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        cmd
    }
    let bound = std::time::Duration::from_millis(400);
    publication::READER.set(Some((stalled, bound)));
    let pr = change(21, "main", "feature");
    let started = std::time::Instant::now();
    let read = publication::current_at_head(&root, &["PR-21"], &pr.head);
    // The reader ran to its bound: a launch failure would answer at once.
    assert!(started.elapsed() >= bound, "{:?}", started.elapsed());
    let verdict = rv::parse_recorded_verdict(&read.unwrap().body).unwrap();
    assert_eq!(verdict.kind, rv::VerdictKind::Unknown);
    // The train reads the same publication and refuses the tip.
    let bodies = read_bodies(&root, 21, &[], &pr.head).unwrap();
    let bodies: Vec<String> = bodies.iter().map(|(_, body)| body.to_string()).collect();
    assert!(rv::reconcile_artifacts_for_sha(bodies.iter().map(String::as_str), &pr.head).is_err());
    // The reconciler's own approval reading says unreadable, and routes nothing.
    let why = crate::land::approval_subject(&root, &pr)
        .map(drop)
        .unwrap_err();
    publication::READER.set(None);
    assert!(
        why.starts_with("verdict unreadable: ") && why.contains("timed out"),
        "{why}"
    );
    let fake = Fake {
        approval: Err(why.clone()),
        ..changes_requested(45)
    };
    let (row, fact) = observed(21, &fake);
    assert_eq!((row.state, row.action), (State::Unknown, Action::Wait));
    assert_eq!(fact.standing, Standing::Unknown(why));
    assert_eq!(class_of(&fact, &Policy::default()), None);
}
