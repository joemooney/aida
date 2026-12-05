// trace:STORY-2768 | ai:claude
use super::*;
use crate::land::Ci;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NOW: &str = "2026-11-13T12:00:00+00:00";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

fn change(id: u64, base: &str) -> Pr {
    Pr {
        id,
        head: HEAD.into(),
        base: base.into(),
        branch: Some(format!("feature-{id}")),
        title: format!("feat(x): a change (STORY-{id})"),
        updated_at: None,
        hold_label: None,
        ci: Some(Ci::Green),
    }
}

fn row(pr: u64, state: State, action: Action) -> Row {
    Row {
        pr,
        track: Track::Main,
        state,
        action,
        since: None,
        reason: String::new(),
        actor: None,
        ci: Some("green".into()),
    }
}

fn child(kind: Kind, pr: u64, minutes_ago: i64) -> Child {
    Child {
        kind,
        prs: vec![pr],
        head: HEAD.into(),
        spec: None,
        merge_tree: None,
        identity: ProcIdentity {
            boot_id: "boot".into(),
            pidns_inode: 1,
            pid: 1000 + pr as u32,
            starttime: 1,
        },
        started_at: (now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339(),
        log: format!("/logs/{pr}.log"),
    }
}

// trace:TASK-3875 | ai:codex
#[test]
fn task_3875_saturated_listing_refuses_landing_and_wait_supervision() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| {
        assert!(crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success())
    };
    git(&["init", "-qb", "main"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/example/example",
    ]);
    std::fs::create_dir(root.join(".aida")).unwrap();
    let config = "[land]\nhousekeeping_auto_release = true\n";
    std::fs::write(root.join(".aida/config.toml"), config).unwrap();
    git(&["add", ".aida/config.toml"]);
    git(&["commit", "-qm", "fixture"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    crate::test_exec::write_executable(&root.join("gh"), "#!/bin/sh\ncat rows\n");
    crate::test_exec::write_executable(
        &root.join("git"),
        "#!/bin/sh\ncase \" $* \" in *\" fetch \"*) exit 0 ;; esac\nexec /usr/bin/git \"$@\"\n",
    );
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    std::fs::write(
        root.join("rows"),
        serde_json::to_vec(&vec![
            serde_json::json!({"isDraft":true});
            crate::forge::GITHUB_OPEN_CHANGE_LIMIT
        ])
        .unwrap(),
    )
    .unwrap();
    let mut reviewer = child(Kind::Review, 44, 0);
    reviewer.identity = ProcIdentity::capture(std::process::id()).unwrap();
    let mark = Mark {
        pr: 44,
        head: HEAD.into(),
        count: 1,
        reason: "previous refusal".into(),
    };
    let book = Book {
        children: vec![reviewer],
        timeouts: vec![mark.clone()],
        stops: vec![mark],
    };
    book.write(root).unwrap();
    let (partial, ()) = super::super::live_pass_with(root, |_, _| (Vec::new(), ())).unwrap();
    assert!(partial.discovery_cut && partial.changes.is_empty());
    assert_eq!(partial.book, book);
    let orphan = super::super::housekeeping::Orphan {
        spec: "STORY-44".into(),
        ..Default::default()
    };
    assert!(
        super::super::housekeeping::plan(vec![], vec![orphan.clone()], &[change(44, "main")])
            .is_empty()
    );
    assert!(matches!(
        super::super::housekeeping::plan(vec![], vec![orphan], &partial.changes)[..],
        [super::super::housekeeping::Step::Reset { .. }]
    ));
    let args = crate::land::land_args::RunArgs {
        once: true,
        interval: 30,
        dry_run: true,
        vendor: None,
    };
    assert_eq!(
        run(root, &args).unwrap_err().to_string(),
        "open change inventory is incomplete"
    );
    assert!(wait_inventory(root).is_none());
    assert_eq!(Book::read(root).unwrap(), book);
    assert!(alive(&book.children[0]));
}

/// Records every side effect a pass asks for.
#[derive(Default)]
struct Fake {
    calls: Vec<String>,
    train_blocker: Option<String>,
    /// How many minutes ago each verdict at the head was recorded.
    verdict: Option<std::result::Result<Vec<i64>, String>>,
    fail_launch: bool,
    release: Option<String>,
    /// The recorded children were started by a run that has exited.
    inherited: bool,
    /// Why this caller may not merge (review-gated ship).
    merge_refusal: Option<String>,
}

impl Acts for Fake {
    fn update_ci_base(&mut self, pr: &Pr) -> Result<String> {
        self.calls.push(format!("update {} {}", pr.id, pr.head));
        Ok("updated branch".into())
    }
    fn launch_review(&mut self, pr: &Pr, merge_tree: Option<&str>) -> Result<Child> {
        self.calls
            .push(format!("review {} {}", pr.id, merge_tree.unwrap_or("-")));
        anyhow::ensure!(!self.fail_launch, "the store pull was refused");
        Ok(child(Kind::Review, pr.id, 0))
    }
    fn dispatch_rework(&mut self, pr: &Pr, spec: &str) -> Result<Child> {
        self.calls.push(format!("rework {} {spec}", pr.id));
        Ok(child(Kind::Lane, pr.id, 0))
    }
    fn release_hold(&mut self, pr: &Pr) -> Result<String> {
        self.calls.push(format!("release {}", pr.id));
        match &self.release {
            Some(refusal) => anyhow::bail!("{refusal}"),
            None => Ok(format!("PR #{}: released", pr.id)),
        }
    }
    fn train(&mut self, prs: &[u64]) -> Result<Child> {
        self.calls.push(format!("train {prs:?}"));
        Ok(Child {
            prs: prs.to_vec(),
            head: String::new(),
            ..child(Kind::Train, 0, 0)
        })
    }
    fn may_merge(&mut self, pr: &Pr) -> std::result::Result<(), String> {
        self.calls.push(format!("may-merge? {}", pr.id));
        self.merge_refusal.clone().map_or(Ok(()), Err)
    }
    fn ship(&mut self, pr: &Pr) -> Result<String> {
        self.calls.push(format!("ship {}", pr.id));
        Ok(format!("#{}: shipped", pr.id))
    }
    fn train_blocker(&mut self) -> Option<String> {
        self.train_blocker.clone()
    }
    fn verdict_times(
        &mut self,
        pr: u64,
        _: &str,
    ) -> std::result::Result<Vec<DateTime<Utc>>, String> {
        self.calls.push(format!("verdict? {pr}"));
        self.verdict.clone().unwrap_or(Ok(Vec::new())).map(|ago| {
            ago.into_iter()
                .map(|minutes| now() - chrono::Duration::minutes(minutes))
                .collect()
        })
    }
    fn stop(&mut self, child: &Child) {
        self.calls.push(format!("stop {}", child.prs[0]));
    }
    fn owns(&self, _: &Child) -> bool {
        !self.inherited
    }
}

fn acted(changes: &[Pr], rows: &[Row], book: &mut Book, fake: &mut Fake) -> Vec<String> {
    let trees: BTreeMap<u64, String> = changes
        .iter()
        .map(|pr| (pr.id, format!("tree{}", pr.id)))
        .collect();
    act(changes, rows, &trees, book, &Limits::default(), fake, false)
}

#[test]
fn each_row_gets_its_one_action_and_waiting_rows_get_none() {
    let changes: Vec<Pr> = (1..=6).map(|id| change(id, "main")).collect();
    let rows = vec![
        row(1, State::NeedsReview, Action::LaunchReview),
        row(2, State::Conflict, Action::DispatchRework),
        row(3, State::Ready, Action::ClearHoldAndLand),
        row(4, State::Ready, Action::Train),
        row(5, State::Reviewing, Action::Wait),
        row(6, State::Blocked, Action::AdvisorRuling),
    ];
    let (mut book, mut fake) = (Book::default(), Fake::default());
    acted(&changes, &rows, &mut book, &mut fake);
    assert_eq!(
        fake.calls,
        [
            "review 1 tree1",
            "rework 2 STORY-2",
            "release 3",
            "train [4]"
        ]
    );
    // Every child started is recorded, so the next pass sees it alive.
    let kinds: Vec<Kind> = book.children.iter().map(|child| child.kind).collect();
    assert_eq!(kinds, [Kind::Review, Kind::Lane, Kind::Train]);
}

#[test]
fn a_released_hold_is_not_also_landed_in_the_same_pass() {
    let changes = vec![change(3, "main")];
    let rows = vec![row(3, State::Ready, Action::ClearHoldAndLand)];
    let (mut book, mut fake) = (Book::default(), Fake::default());
    let notes = acted(&changes, &rows, &mut book, &mut fake);
    assert_eq!(fake.calls, ["release 3"]);
    assert_eq!(notes, ["PR #3: released"]);
    // The release decides for itself; a refusal leaves the hold in place.
    let mut refused = Fake {
        release: Some("the mandate does not cover a sensitive spec".into()),
        ..Fake::default()
    };
    let notes = acted(&changes, &rows, &mut book, &mut refused);
    assert_eq!(refused.calls, ["release 3"]);
    assert!(notes[0].contains("the hold stays"), "{notes:?}");
    assert!(book.children.is_empty());
}

#[test]
fn reviews_and_lanes_stop_at_their_caps() {
    let changes: Vec<Pr> = (1..=5).map(|id| change(id, "main")).collect();
    // One review is already running, whoever started it.
    let rows = vec![
        row(1, State::Reviewing, Action::Wait),
        row(2, State::NeedsReview, Action::LaunchReview),
        row(3, State::NeedsReview, Action::LaunchReview),
        row(4, State::ChangesRequested, Action::DispatchRework),
        row(5, State::CiFailed, Action::DispatchRework),
    ];
    let mut book = Book {
        children: vec![child(Kind::Lane, 9, 5)],
        ..Book::default()
    };
    let mut fake = Fake::default();
    let notes = acted(&changes, &rows, &mut book, &mut fake);
    assert_eq!(fake.calls, ["review 2 tree2", "rework 4 STORY-4"]);
    assert!(
        notes
            .iter()
            .any(|note| note.starts_with("#3: review waits"))
            && notes
                .iter()
                .any(|note| note.starts_with("#5: rework waits")),
        "{notes:?}"
    );
}

#[test]
fn a_launch_that_fails_records_nothing_and_is_retried_by_the_next_pass() {
    let changes = vec![change(1, "main")];
    let rows = vec![row(1, State::NeedsReview, Action::LaunchReview)];
    let mut book = Book::default();
    let mut failing = Fake {
        fail_launch: true,
        ..Fake::default()
    };
    let notes = acted(&changes, &rows, &mut book, &mut failing);
    assert!(book.children.is_empty());
    assert!(notes[0].contains("retried next pass"), "{notes:?}");
    // The same row, derived again, launches again.
    let mut working = Fake::default();
    acted(&changes, &rows, &mut book, &mut working);
    assert_eq!(working.calls, ["review 1 tree1"]);
    assert_eq!(book.children.len(), 1);
}

#[test]
fn every_ready_main_change_with_green_ci_boards_one_train() {
    let changes: Vec<Pr> = (1..=4).map(|id| change(id, "main")).collect();
    let pending = Row {
        ci: Some("pending".into()),
        ..row(3, State::Ready, Action::Train)
    };
    let rows = vec![
        row(1, State::Ready, Action::Train),
        row(2, State::Ready, Action::Train),
        pending,
        Row {
            track: Track::Integration,
            ..row(4, State::Ready, Action::ReportToIntegration)
        },
    ];
    let (mut book, mut fake) = (Book::default(), Fake::default());
    let notes = acted(&changes, &rows, &mut book, &mut fake);
    assert_eq!(fake.calls, ["train [1, 2]"]);
    assert!(
        notes
            .iter()
            .any(|note| note.starts_with("#3: ready, not boarded")),
        "{notes:?}"
    );
    // While that train runs, no second one starts.
    let mut again = Fake::default();
    let notes = acted(&changes, &rows, &mut book, &mut again);
    assert!(again.calls.is_empty(), "{:?}", again.calls);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("the train of #1 #2 is running")),
        "{notes:?}"
    );
}

#[test]
fn no_train_starts_while_a_journal_or_another_train_remains() {
    let changes = vec![change(1, "main")];
    let rows = vec![row(1, State::Ready, Action::Train)];
    let mut book = Book::default();
    let mut fake = Fake {
        train_blocker: Some("the train journal abc-1.json remains".into()),
        ..Fake::default()
    };
    let notes = acted(&changes, &rows, &mut book, &mut fake);
    assert!(fake.calls.is_empty(), "{:?}", fake.calls);
    assert_eq!(notes, ["#1 wait: the train journal abc-1.json remains"]);
}

#[test]
fn a_dry_run_names_every_action_and_takes_none() {
    let changes: Vec<Pr> = (1..=4).map(|id| change(id, "main")).collect();
    let rows = vec![
        row(1, State::NeedsReview, Action::LaunchReview),
        row(2, State::Conflict, Action::DispatchRework),
        row(3, State::Ready, Action::ClearHoldAndLand),
        row(4, State::Ready, Action::Train),
    ];
    let mut book = Book {
        children: vec![child(Kind::Review, 8, 600)],
        ..Book::default()
    };
    let mut fake = Fake::default();
    let mut notes = supervise(
        &changes,
        &mut book,
        &Limits::default(),
        now(),
        &mut fake,
        true,
    );
    notes.extend(act(
        &changes,
        &rows,
        &BTreeMap::new(),
        &mut book,
        &Limits::default(),
        &mut fake,
        true,
    ));
    assert!(fake.calls.is_empty(), "{:?}", fake.calls);
    assert_eq!(book.children.len(), 1);
    assert_eq!(notes.len(), 5, "{notes:?}");
    assert!(
        notes.iter().all(|note| note.contains("would ")),
        "{notes:?}"
    );
}

fn supervised(book: &mut Book, fake: &mut Fake) -> Vec<String> {
    supervise(
        &[change(1, "main")],
        book,
        &Limits::default(),
        now(),
        fake,
        false,
    )
}

#[test]
fn a_reviewer_past_the_limit_is_stopped_and_counted_only_without_a_verdict() {
    let late = || Book {
        children: vec![child(Kind::Review, 1, 46)],
        ..Book::default()
    };
    // No verdict: stopped, and the head has one timeout against it.
    let (mut book, mut fake) = (late(), Fake::default());
    supervised(&mut book, &mut fake);
    assert_eq!(fake.calls, ["verdict? 1", "stop 1"]);
    assert!(book.children.is_empty());
    assert_eq!(book.timeouts(&change(1, "main")), 1);
    // A second reviewer of the same head times out: two, which derives
    // BLOCKED instead of a third launch.
    book.children.push(child(Kind::Review, 1, 46));
    supervised(&mut book, &mut Fake::default());
    assert_eq!(book.timeouts(&change(1, "main")), MAX_REVIEW_TIMEOUTS);

    // The verdict is recorded: the reviewer is only slow to exit. It is
    // stopped and nothing counts against the head.
    let (mut book, mut fake) = (late(), Fake::default());
    fake.verdict = Some(Ok(vec![3]));
    supervised(&mut book, &mut fake);
    assert_eq!(fake.calls, ["verdict? 1", "stop 1"]);
    assert_eq!(book.timeouts(&change(1, "main")), 0);

    // Whether there is a verdict cannot be read: nothing is stopped.
    let (mut book, mut fake) = (late(), Fake::default());
    fake.verdict = Some(Err("the ledger is locked".into()));
    let notes = supervised(&mut book, &mut fake);
    assert_eq!(fake.calls, ["verdict? 1"]);
    assert_eq!(book.children.len(), 1);
    assert!(notes[0].contains("could not be read"), "{notes:?}");
}

#[test]
fn a_verdict_older_than_the_reviewer_does_not_excuse_its_timeout() {
    // The head already carries a verdict from before this reviewer started
    // (a re-review of the same head). It is not this reviewer's work.
    let mut book = Book {
        children: vec![child(Kind::Review, 1, 46)],
        ..Book::default()
    };
    let mut fake = Fake {
        verdict: Some(Ok(vec![120])),
        ..Fake::default()
    };
    let notes = supervised(&mut book, &mut fake);
    assert_eq!(fake.calls, ["verdict? 1", "stop 1"]);
    assert!(notes[0].contains("no verdict after 46 min"), "{notes:?}");
    assert_eq!(book.timeouts(&change(1, "main")), 1);
    // The relaunched reviewer times out the same way: the head reaches the
    // limit that derives BLOCKED, where a counted-as-done stop never would.
    book.children.push(child(Kind::Review, 1, 46));
    supervised(&mut book, &mut fake);
    assert_eq!(book.timeouts(&change(1, "main")), MAX_REVIEW_TIMEOUTS);

    // A verdict recorded the moment the reviewer started is its own.
    let mut book = Book {
        children: vec![child(Kind::Review, 1, 46)],
        ..Book::default()
    };
    fake.verdict = Some(Ok(vec![120, 46]));
    supervised(&mut book, &mut fake);
    assert_eq!(book.timeouts(&change(1, "main")), 0);
}

#[test]
fn a_live_reviewer_of_ours_counts_against_the_cap_once_per_change() {
    let changes: Vec<Pr> = (1..=4).map(|id| change(id, "main")).collect();
    // Our reviewer of #1 is alive but its row does not read as in review
    // (its lease was not seen); #2 reads as in review and is also ours.
    let rows = vec![
        row(1, State::NeedsReview, Action::Wait),
        row(2, State::Reviewing, Action::Wait),
        row(3, State::NeedsReview, Action::LaunchReview),
    ];
    let mut book = Book {
        children: vec![child(Kind::Review, 1, 5), child(Kind::Review, 2, 5)],
        ..Book::default()
    };
    let mut fake = Fake::default();
    let notes = acted(&changes, &rows, &mut book, &mut fake);
    assert!(fake.calls.is_empty(), "{:?}", fake.calls);
    assert_eq!(notes, ["#3: review waits: 2 of 2 reviews are running"]);

    // One change in review and ours at once is one review, not two.
    let rows = vec![
        row(2, State::Reviewing, Action::Wait),
        row(3, State::NeedsReview, Action::LaunchReview),
        row(4, State::NeedsReview, Action::LaunchReview),
    ];
    let mut book = Book {
        children: vec![child(Kind::Review, 2, 5)],
        ..Book::default()
    };
    let mut fake = Fake::default();
    let notes = acted(&changes, &rows, &mut book, &mut fake);
    assert_eq!(fake.calls, ["review 3 tree3"]);
    assert_eq!(
        notes.last().unwrap(),
        "#4: review waits: 2 of 2 reviews are running"
    );
}

#[test]
fn a_log_starts_with_what_the_child_was_launched_against() {
    let header = log_header(
        now(),
        &[7],
        &[("head", HEAD), ("base", "main"), ("merge tree", "tree7")],
        &strings(&["queue", "work", "PR-7", "--allow-stale-base"]),
    );
    assert_eq!(
        header,
        format!(
            "# aida land run launched this at {NOW}\n# changes: #7\n# head: {HEAD}\n# base: main\n# merge tree: tree7\n# command: aida queue work PR-7 --allow-stale-base\n"
        )
    );
}

#[test]
fn a_reviewer_inside_the_limit_is_left_alone_and_one_of_a_moved_head_is_stopped() {
    let mut book = Book {
        children: vec![child(Kind::Review, 1, 44)],
        ..Book::default()
    };
    let mut fake = Fake::default();
    supervised(&mut book, &mut fake);
    assert!(fake.calls.is_empty(), "{:?}", fake.calls);
    assert_eq!(book.children.len(), 1);

    let moved = Pr {
        head: "b".repeat(40),
        ..change(1, "main")
    };
    let notes = supervise(
        &[moved],
        &mut book,
        &Limits::default(),
        now(),
        &mut fake,
        false,
    );
    assert_eq!(fake.calls, ["stop 1"]);
    assert!(book.children.is_empty());
    assert!(notes[0].contains("the head moved"), "{notes:?}");
}

#[test]
fn a_train_is_never_stopped_however_long_it_runs() {
    let mut book = Book {
        children: vec![Child {
            prs: vec![1, 2],
            ..child(Kind::Train, 1, 300)
        }],
        ..Book::default()
    };
    let mut fake = Fake::default();
    let notes = supervised(&mut book, &mut fake);
    assert!(fake.calls.is_empty(), "{:?}", fake.calls);
    assert_eq!(book.children.len(), 1);
    assert!(notes[0].contains("left running"), "{notes:?}");
}

#[test]
fn settling_drops_dead_children_and_keeps_what_a_refusing_lane_said() {
    let changes = vec![change(1, "main"), change(2, "main")];
    let mut book = Book {
        children: vec![
            child(Kind::Review, 1, 5),
            child(Kind::Lane, 1, 5),
            child(Kind::Lane, 2, 5),
        ],
        timeouts: vec![
            Mark {
                pr: 1,
                head: HEAD.into(),
                count: 1,
                reason: String::new(),
            },
            // Recorded against a head the change no longer has.
            Mark {
                pr: 2,
                head: "b".repeat(40),
                count: 2,
                reason: String::new(),
            },
        ],
        stops: Vec::new(),
    };
    // The reviewer is alive; both lanes are dead, and the first one's log
    // ends with the seat refusal.
    let notes = book.settle(&changes, &|child| child.kind == Kind::Review, &|child| {
        if child.prs == [1] {
            "claiming STORY-1\nrefused: its seat has 3 commit(s) that no remote has\n".into()
        } else {
            "exited".into()
        }
    });
    assert_eq!(book.children.len(), 1);
    assert_eq!(book.children[0].kind, Kind::Review);
    assert!(book.stop(&changes[0]).unwrap().contains("3 commit(s)"));
    assert_eq!(book.stop(&changes[1]), None);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(book.timeouts(&changes[0]), 1);
    assert_eq!(book.timeouts.len(), 1);
    // The stop goes when the head moves: a new head may be reworked.
    let moved = Pr {
        head: "c".repeat(40),
        ..change(1, "main")
    };
    book.settle(&[moved.clone()], &|_| true, &|_| String::new());
    assert_eq!(book.stop(&moved), None);
}

#[test]
fn a_record_that_cannot_be_parsed_is_an_error_and_a_missing_one_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(Book::read(dir.path()).unwrap(), Book::default());
    let book = Book {
        children: vec![child(Kind::Review, 1, 5)],
        ..Book::default()
    };
    book.write(dir.path()).unwrap();
    assert_eq!(Book::read(dir.path()).unwrap(), book);
    std::fs::write(dir.path().join(BOOK), "{ not json").unwrap();
    assert!(Book::read(dir.path()).is_err());
}

#[test]
fn the_record_finds_a_reviewer_by_head_and_a_lane_by_change() {
    let book = Book {
        children: vec![child(Kind::Review, 1, 5), child(Kind::Lane, 2, 5)],
        ..Book::default()
    };
    let moved = |id: u64| Pr {
        head: "b".repeat(40),
        ..change(id, "main")
    };
    assert!(book.reviewer(&change(1, "main")).is_some());
    // A reviewer of an older head is not a review of this one.
    assert!(book.reviewer(&moved(1)).is_none());
    // A lane is what moves the head, so it still counts.
    assert!(book.lane(&moved(2)).is_some());
    assert!(book.lane(&change(1, "main")).is_none());
}

// After `aida land run` restarts, the reviewers the earlier process started
// are still recorded and alive. Each was left to run to the time limit and
// then counted against its head, so restarts alone could block a change.
// trace:BUG-2571 | ai:claude
#[test]
fn bug_2571_an_earlier_runs_reviewer_is_stopped_at_once_and_never_counted() {
    for minutes in [5, 600] {
        let mut book = Book {
            children: vec![child(Kind::Review, 1, minutes)],
            ..Book::default()
        };
        let mut fake = Fake {
            inherited: true,
            ..Fake::default()
        };
        let notes = supervised(&mut book, &mut fake);
        assert_eq!(fake.calls, ["stop 1"], "{minutes} min: {notes:?}");
        assert!(book.children.is_empty());
        assert!(
            book.timeouts.is_empty(),
            "{minutes} min: an earlier run's reviewer is not the head's fault"
        );
        assert!(notes[0].contains("an earlier run started it"), "{notes:?}");
    }
}

// trace:BUG-2571 | ai:claude
#[test]
fn bug_2571_a_limit_outside_its_range_is_named_and_not_used() {
    let read = |text: &str| Limits::from_config(Some(&toml::from_str(text).unwrap()));

    let (limits, warnings) = read("[land]\nmax_reviews = 3\nreview_timeout_secs = 600\n");
    assert_eq!((limits.max_reviews, limits.review_timeout_secs), (3, 600));
    assert_eq!(limits.max_lanes, Limits::default().max_lanes);
    assert!(warnings.is_empty(), "{warnings:?}");

    let (limits, warnings) =
        read("[land]\nmax_reviews = 40\nmax_lanes = \"two\"\nreview_timeout_secs = 5\n");
    let defaults = Limits::default();
    assert_eq!(limits.max_reviews, defaults.max_reviews);
    assert_eq!(limits.max_lanes, defaults.max_lanes);
    assert_eq!(limits.review_timeout_secs, defaults.review_timeout_secs);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(
        warnings[0].contains("max_reviews = 40") && warnings[0].contains("from 1 to 8"),
        "{warnings:?}"
    );

    let (_, warnings) = Limits::from_config(None);
    assert!(warnings.is_empty());
}

/// The hygiene pass runs beside the landing pass, one at a time: nothing is
/// started while the earlier one runs, and the next start reports how the
/// finished one ended.
// trace:STORY-2768 | ai:claude
#[test]
fn only_one_background_hygiene_pass_runs_at_a_time() {
    assert_eq!(hygiene_step(None), HygieneStep::Start { last: None });
    assert_eq!(hygiene_step(Some(None)), HygieneStep::StillRunning);
    assert_eq!(
        hygiene_step(Some(Some(Some(1)))),
        HygieneStep::Start {
            last: Some(Some(1))
        }
    );
    assert_eq!(
        hygiene_step(Some(Some(None))),
        HygieneStep::Start { last: Some(None) }
    );
}

/// STORY-2903 S1c: in review-gated mode there is no train. A ready change is
/// shipped exactly once by a caller who may merge it; a caller who may not
/// only reports it. Nothing boards a train either way.
// trace:STORY-2903 | ai:claude
#[test]
fn review_gated_ready_changes_ship_once_for_a_caller_who_may_merge() {
    let changes = vec![change(4, "main")];
    let rows = vec![row(4, State::Ready, Action::Train)];
    let limits = Limits {
        review_gated: true,
        ..Limits::default()
    };
    let trees = BTreeMap::new();

    let (mut book, mut fake) = (Book::default(), Fake::default());
    let notes = act(
        &changes, &rows, &trees, &mut book, &limits, &mut fake, false,
    );
    assert_eq!(fake.calls, ["may-merge? 4", "ship 4"], "{notes:?}");
    assert!(notes.iter().any(|n| n == "#4: shipped"), "{notes:?}");

    let mut fake = Fake {
        merge_refusal: Some("this session's seat is `implementer`".into()),
        ..Fake::default()
    };
    let notes = act(
        &changes, &rows, &trees, &mut book, &limits, &mut fake, false,
    );
    assert_eq!(fake.calls, ["may-merge? 4"], "report only: {notes:?}");
    assert!(
        notes[0].contains("#4: ready to merge; not merged by this run"),
        "{notes:?}"
    );

    // The dry run says what it would do and does nothing.
    let mut fake = Fake::default();
    let notes = act(&changes, &rows, &trees, &mut book, &limits, &mut fake, true);
    assert_eq!(fake.calls, ["may-merge? 4"]);
    assert_eq!(notes, ["#4: would ship"]);
}

/// STORY-2903 F7, at process level through a real pseudo-terminal: when
/// the run holds the operator's floor authority, the ship child it starts
/// keeps the operator's terminal (so the ship is judged with the same
/// authority the run decided with); without it, the child gets none. The
/// test re-runs itself under `script`, which supplies the terminal.
// trace:STORY-2903 | ai:claude
#[cfg(unix)]
#[test]
fn the_ship_child_keeps_the_operators_terminal_only_under_floor_authority() {
    const HELPER: &str = "AIDA_TEST_OPERATOR_TERMINAL_FLOOR";
    let env = aida_core::exec_context::Environment::capture();
    if let Some(floor) = env.get(HELPER).and_then(|v| v.to_str()) {
        // Inside `script`: start a child as the land run does (null input
        // first), apply the terminal rule, report what the child sees.
        let mut child = std::process::Command::new("sh");
        child
            .args([
                "-c",
                "if test -t 0; then echo CHILD-TTY; else echo CHILD-NOTTY; fi",
            ])
            .stdin(std::process::Stdio::null());
        super::operator_terminal(&mut child, floor == "1");
        let out = child.output().unwrap();
        print!("{}", String::from_utf8_lossy(&out.stdout));
        return;
    }
    if std::process::Command::new("script")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: `script` is not installed");
        return;
    }
    let exe = crate::test_exec::current_test_runner();
    let name =
        "land::run::tests::the_ship_child_keeps_the_operators_terminal_only_under_floor_authority";
    for (floor, want) in [("1", "CHILD-TTY"), ("0", "CHILD-NOTTY")] {
        let inner = format!(
            "{} --exact {name} --nocapture --test-threads=1",
            exe.display()
        );
        let out = std::process::Command::new("script")
            .args(["-qec", &inner, "/dev/null"])
            .env(HELPER, floor)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(want), "floor={floor}: {text}");
    }
}

// trace:BUG-2690 | ai:codex
#[test]
fn bug_2690_lander_only_updates_a_stale_branch_and_dry_run_only_reports() {
    let changes = [change(7, "main")];
    let rows = [row(7, State::StaleCiBase, Action::UpdateBranch)];
    let mut book = Book::default();
    let mut fake = Fake::default();
    let notes = act(
        &changes,
        &rows,
        &BTreeMap::new(),
        &mut book,
        &Limits::default(),
        &mut fake,
        true,
    );
    assert!(notes[0].contains("would request update-branch"));
    assert!(fake.calls.is_empty());
    acted(&changes, &rows, &mut book, &mut fake);
    assert_eq!(fake.calls, [format!("update 7 {HEAD}")]);
    assert!(book.children.is_empty());
}

/// Promotion 23 review F4 (STORY-2903 AC2): the land loop resolves the
/// effective trusted landing mode on EACH pass. One `Limits`, as one
/// running loop holds: ci-gated, then the default branch switches to
/// review-gated, then back, each seen on the next pass with no restart. A
/// mode that cannot be established leaves the limits as they were and the
/// pass lands nothing.
// trace:STORY-2903 | ai:claude
#[test]
fn the_landing_mode_is_resolved_on_every_pass_without_a_restart() {
    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = crate::test_git::git_command()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let origin = base.join("origin.git");
    git(
        &base,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    let repo = base.join("repo");
    git(&base, &["clone", "-q", origin.to_str().unwrap(), "repo"]);
    let other = base.join("other");
    git(&base, &["clone", "-q", origin.to_str().unwrap(), "other"]);
    let set_mode = |mode: &str| {
        std::fs::create_dir_all(other.join(".aida")).unwrap();
        std::fs::write(
            other.join(".aida/config.toml"),
            format!("[landing]\nmode = \"{mode}\"\n"),
        )
        .unwrap();
        git(&other, &["add", "."]);
        git(
            &other,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                mode,
            ],
        );
        git(&other, &["push", "-q", "origin", "HEAD:main"]);
    };
    set_mode("ci-gated");
    git(&repo, &["fetch", "-q", "origin"]);
    git(&repo, &["checkout", "-q", "main"]);
    let mut limits = Limits::default();
    for (mode, review_gated) in [
        ("ci-gated", false),
        ("review-gated", true),
        ("ci-gated", false),
    ] {
        set_mode(mode);
        super::refresh_landing_mode(&repo, &mut limits).unwrap();
        assert_eq!(
            limits.review_gated, review_gated,
            "after switching to {mode}"
        );
    }
    set_mode("review-gated");
    git(
        &repo,
        &["remote", "set-url", "origin", "/nonexistent/origin.git"],
    );
    let why = super::refresh_landing_mode(&repo, &mut limits).unwrap_err();
    assert!(why.contains("cannot be established"), "{why}");
    assert!(!limits.review_gated, "an unknown mode changes nothing");
}
