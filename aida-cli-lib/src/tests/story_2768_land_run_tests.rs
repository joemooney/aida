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
    /// Read the verdict times from this project's ledger instead.
    ledger: Option<std::path::PathBuf>,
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
        let mut reviewer = child(Kind::Review, pr.id, 0);
        reviewer.head = pr.head.clone();
        // Judged against a real ledger, a reviewer starts on the real clock.
        if self.ledger.is_some() {
            reviewer.started_at = Utc::now().to_rfc3339();
        }
        Ok(reviewer)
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
        head: &str,
    ) -> std::result::Result<Vec<DateTime<Utc>>, String> {
        self.calls.push(format!("verdict? {pr}"));
        if let Some(root) = &self.ledger {
            let change = crate::gate::ledger::ChangeKey::pr(pr);
            let verdicts = crate::gate::ledger::project::change_verdicts_checked(root, change)?;
            return Ok(verdicts
                .iter()
                .filter(|(_, record)| record["reviewed_sha"] == head)
                .map(|(at, _)| {
                    DateTime::parse_from_rfc3339(at)
                        .unwrap()
                        .with_timezone(&Utc)
                })
                .collect());
        }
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
        ended: Vec::new(),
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

// trace:BUG-3118 | ai:codex
mod bug_3118 {
    use super::*;
    use crate::gate::{ledger, review_authority, review_marker, review_verdict};
    use crate::land::{derive, stalls, story_2768_land_tests::live_fixture, Evidence, Live, Pins};
    use crate::test_git::submodule::{git, repo};
    use serde_json::json;

    const REQUEST: &str = "request-changes";
    const APPROVAL: &str = "approved";
    const NEXT: &str = "a second review of this head is refused; an advisor can admit one with --rereview <reason>";

    struct Fixture {
        _env: crate::test_env::AmbientGuard,
        _tmp: tempfile::TempDir,
        pr: Pr,
        live: Live,
        at: &'static str,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = repo();
            let root = tmp.path();
            let contained = [("AIDA_CONTAINED", None)];
            let env = crate::test_env::AmbientGuard::hermetic_and(root, None, &contained);
            let url = "https://github.com/example/fixture";
            git(root, &["remote", "add", "origin", url]);
            let base = git(root, &["rev-parse", "HEAD"]);
            git(root, &["checkout", "-b", "topic"]);
            let mut pr = change(7, "main");
            pr.head = commit(root, "first");
            let pins = Pins {
                heads: [(7, pr.head.clone())].into(),
                bases: [("main".into(), base)].into(),
            };
            let live = live_fixture(root, false, Ok(pins));
            Self {
                _env: env,
                _tmp: tmp,
                pr,
                live,
                at: NOW,
            }
        }

        fn move_head(&mut self, head: String) {
            let pins = self.live.pins.as_mut().unwrap();
            pins.heads.insert(7, head.clone());
            self.pr.head = head;
        }

        fn record(&self, verdict: &str, reviewer: &str, pending: bool) {
            let mut record = json!({
                "verdict": verdict, "reviewed_sha": self.pr.head, "recorded_by": reviewer,
                "recorded_at": self.at, "sweep_pending": pending,
            });
            if reviewer == "attested" {
                record["recorded_at"] = Utc::now().to_rfc3339().into();
            }
            if reviewer == "attested" && verdict == APPROVAL {
                let head = &self.pr.head;
                let identity = vec!["session:independent-reviewer".to_string()];
                let receipt =
                    review_authority::write_human_receipt(head, "PR-7", &identity, false, true)
                        .unwrap();
                record["recorder_attestation"] = json!({
                    "sha": head, "human_at_tty": true, "receipt_id": receipt, "identity": identity
                });
            }
            self.append(record);
        }

        /// A record in the older form: the reviewer, if any, as `reviewer`.
        fn older(&self, verdict: &str, reviewer: Option<&str>) {
            let mut record = json!({
                "verdict": verdict, "reviewed_sha": self.pr.head, "recorded_at": self.at,
            });
            if let Some(name) = reviewer {
                record["reviewer"] = name.into();
            }
            self.append(record);
        }

        fn append(&self, record: serde_json::Value) {
            let body = ledger::EventBody::Verdict {
                record: record.as_object().unwrap().clone(),
            };
            let mut event = ledger::GateEvent::new(ledger::ChangeKey::pr(7), body);
            event.head = Some(self.pr.head.clone());
            ledger::record_event(&self.live.root, event).unwrap();
        }

        fn check(&self, count: usize, stands: bool) {
            let rounds = self.live.rounds(&self.pr).unwrap();
            assert_eq!(rounds.content_rounds, count);
            assert_eq!(rounds.at_content, stands);
            assert_eq!(rounds.since.as_deref(), stands.then_some(self.at));
        }
    }

    fn commit(root: &Path, name: &str) -> String {
        std::fs::write(root.join(name), name).unwrap();
        git(root, &["add", name]);
        crate::test_git::submodule::commit(root, name)
    }

    fn pass(pr: &Pr, evidence: &dyn Evidence, book: &mut Book, acts: &mut Fake) -> Row {
        let row = crate::with_review_pr_subject(subject(), || derive(pr, evidence));
        let changes = std::slice::from_ref(pr);
        acted(changes, std::slice::from_ref(&row), book, acts);
        book.settle(changes, &|_| false, &|_| String::new());
        row
    }

    fn subject() -> crate::ReviewPrSubject {
        crate::ReviewPrSubject {
            head_ref: "topic".into(),
            commit_subjects: vec!["change (TASK-1)".into()],
        }
    }

    #[test]
    fn t1_t9_refused_approval_must_not_retry_review() {
        for requested in [true, false] {
            let f = Fixture::new();
            if requested {
                f.record(REQUEST, "attested", false);
            }
            f.record(APPROVAL, "attested", false);
            f.check(usize::from(requested), false);
            let root = &f.live.root;
            let path = review_verdict::verdict_path(root, "TASK-1");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let request = json!({"verdict": REQUEST, "reviewed_sha": f.pr.head, "recorded_by": "attested", "recorded_at": NOW});
            std::fs::write(path, request.to_string()).unwrap();
            let (mut book, mut acts) = (Book::default(), Fake::default());
            for _ in 0..2 {
                let row = pass(&f.pr, &f.live, &mut book, &mut acts);
                assert_eq!(row.state, State::Blocked);
                assert_eq!(row.action, Action::AdvisorRuling);
                assert!(
                    row.reason.contains("TASK-1") && row.reason.ends_with(NEXT),
                    "{row:?}"
                );
            }
            assert!(acts.calls.is_empty(), "{:?}", acts.calls);
            let head = Some(f.pr.head.as_str());
            let admitted = review_marker::admit_rereview(root, 7, head, "new scope", "advisor");
            assert!(admitted.unwrap().is_some());
            let row = pass(&f.pr, &f.live, &mut book, &mut acts);
            assert_eq!(row.state, State::NeedsReview);
            assert_eq!(acts.calls, ["review 7 tree7"]);
            f.record(REQUEST, "attested", false);
            let row = pass(&f.pr, &f.live, &mut book, &mut acts);
            assert_eq!(row.state, State::ChangesRequested);
            assert_eq!(acts.calls, ["review 7 tree7", "rework 7 STORY-7"]);
        }
    }

    #[test]
    fn t2_then_t3_and_t10() {
        let mut f = Fixture::new();
        f.record(APPROVAL, "one", false);
        f.record(REQUEST, "one", false);
        f.check(1, true);
        let fact = crate::with_review_pr_subject(subject(), || {
            let row = derive(&f.pr, &f.live);
            stalls::pr_fact(&f.pr, &row, &f.live)
        });
        let item = stalls::classify_pr(&fact, &stalls::Policy::default(), Utc::now()).unwrap();
        assert_eq!(item.class, stalls::Class::StuckRework);
        drop(f);
        let mut f = Fixture::new();
        f.record(REQUEST, "one", false);
        for name in ["second", "third"] {
            f.move_head(commit(&f.live.root, name));
            f.record(REQUEST, "one", false);
            f.check(if name == "second" { 2 } else { 3 }, true);
        }
        f.record(APPROVAL, "one", false);
        f.check(3, false);
        let (mut book, mut acts) = (Book::default(), Fake::default());
        let row = pass(&f.pr, &f.live, &mut book, &mut acts);
        assert_eq!(row.state, State::Blocked);
        assert!(row.reason.contains("no verified reviewer identity"));
        assert!(row.reason.contains("; 3 content rounds"));
        assert!(acts.calls.is_empty());
    }

    #[test]
    fn t4_t5_delivery() {
        let mut f = Fixture::new();
        for at in [NOW, "2026-11-13T12:00:10+00:00"] {
            f.at = at;
            f.record(REQUEST, "one", true);
            f.check(1, true);
            f.record(APPROVAL, "one", false);
            f.check(0, false);
        }
    }

    #[test]
    fn t6_independent_reviewers() {
        let f = Fixture::new();
        f.record(REQUEST, "one", false);
        f.record(APPROVAL, "two", false);
        f.check(1, true);
    }

    #[test]
    fn t7_merge_of_base() {
        let mut f = Fixture::new();
        f.record(REQUEST, "one", false);
        let root = &f.live.root;
        git(root, &["checkout", "main"]);
        let base = commit(root, "base");
        git(root, &["checkout", "topic"]);
        git(root, &["merge", "--no-edit", "main"]);
        let pins = f.live.pins.as_mut().unwrap();
        pins.bases.insert("main".into(), base);
        f.move_head(git(root, &["rev-parse", "HEAD"]));
        f.check(1, true);
        f.record(APPROVAL, "one", false);
        f.check(1, false);
    }

    #[test]
    fn t8_t9_unreadable_then_no_verdict() {
        let mut f = Fixture::new();
        let file = ledger::store::ledger_file(&f.live.root, ledger::ChangeKey::pr(7));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "torn").unwrap();
        assert!(f.live.rounds(&f.pr).is_err());
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_dir(file.parent().unwrap()).unwrap();
        let store = f.live.root.join(".aida-store");
        std::fs::create_dir(&store).unwrap();
        let config = "[deployment]\nstore_path = '.aida-store'\n[integration]\nreview_after_merge = 'low-risk'\n";
        let root = &f.live.root;
        git(root, &["checkout", "main"]);
        std::fs::write(root.join(".aida/config.toml"), config).unwrap();
        git(root, &["add", "-f", ".aida/config.toml"]);
        git(root, &["commit", "-qm", "integration policy"]);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&store, &["init", "-qb", "aida-store"]);
        let (mut book, mut acts) = (Book::default(), Fake::default());
        let row = pass(&f.pr, &f.live, &mut book, &mut acts);
        assert_eq!(row.action, Action::Wait, "{row:?}");
        assert!(row.reason.contains("verdict unreadable:"), "{row:?}");
        assert!(acts.calls.is_empty());
        crate::test_git::commit_fixture(&store);
        f.pr.base = INTEGRATION_BRANCH.into();
        let bases = &mut f.live.pins.as_mut().unwrap().bases;
        bases.insert(f.pr.base.clone(), bases["main"].clone());
        let row = pass(&f.pr, &f.live, &mut book, &mut acts);
        assert_eq!(row.state, State::NeedsReview, "{row:?}");
        assert!(row.reason.contains("review before merge"), "{row:?}");
        assert_eq!(acts.calls, ["review 7 tree7"]);
    }

    // trace:BUG-3118 | ai:claude — round 2: the order of `aida land run`'s
    // pass: settle, judge the reviewers that ended, derive, act.
    fn run_pass(f: &mut Fixture, book: &mut Book, acts: &mut Fake) -> Row {
        acts.ledger = Some(f.live.root.clone());
        let changes = std::slice::from_ref(&f.pr);
        book.settle(changes, &|_| false, &|_| String::new());
        judge_ended(changes, book, acts);
        f.live.book = book.clone();
        let row = crate::with_review_pr_subject(subject(), || derive(&f.pr, &f.live));
        acted(changes, std::slice::from_ref(&row), book, acts);
        row
    }

    fn reviews(acts: &Fake) -> usize {
        acts.calls
            .iter()
            .filter(|c| c.starts_with("review "))
            .count()
    }

    fn class(f: &Fixture) -> Option<stalls::Class> {
        let fact = crate::with_review_pr_subject(subject(), || {
            let row = derive(&f.pr, &f.live);
            stalls::pr_fact(&f.pr, &row, &f.live)
        });
        let item = stalls::classify_pr(&fact, &stalls::Policy::default(), Utc::now());
        item.map(|item| item.class)
    }

    /// The approval is refused for another reason: TASK-1 asks for changes.
    fn refuse_for_task(f: &Fixture) {
        let path = review_verdict::verdict_path(&f.live.root, "TASK-1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let request = json!({"verdict": REQUEST, "reviewed_sha": f.pr.head, "recorded_by": "attested", "recorded_at": NOW});
        std::fs::write(path, request.to_string()).unwrap();
    }

    const ENDED: &str = "2 reviewers of this head ended without a verdict";

    #[test]
    fn r2_a_older_form() {
        let mut f = Fixture::new();
        f.older(REQUEST, Some("one"));
        f.at = "2026-11-13T12:00:10+00:00";
        f.older(REQUEST, Some("one"));
        f.check(1, true);
        assert_eq!(class(&f), Some(stalls::Class::StuckRework));
        drop(f);
        // Two reviewers in the older form are two reviewers.
        let f = Fixture::new();
        f.older(REQUEST, Some("one"));
        f.older(APPROVAL, Some("two"));
        f.check(1, true);
        drop(f);
        // An unnamed approval takes away no request, named or unnamed.
        for named in [Some("one"), None] {
            let f = Fixture::new();
            f.older(REQUEST, named);
            f.older(REQUEST, None);
            f.older(APPROVAL, None);
            f.check(1, true);
        }
    }

    #[test]
    fn r2_b_finished_delivery() {
        let mut f = Fixture::new();
        let root = f.live.root.clone();
        git(&root, &["checkout", "main"]);
        let policy = "[review]\nblocking_tiers = [\"p1\"]\n";
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        let trusted = |text: &str| {
            std::fs::write(root.join(".aida/config.toml"), text).unwrap();
            git(&root, &["add", "-f", ".aida/config.toml"]);
            git(&root, &["commit", "-qm", "review policy"]);
            git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        };
        trusted(policy);
        f.at = "2026-11-13T12:00:10+00:00";
        // One blocking and one deferred finding: the writer of a mixed
        // review appends a waiting copy, then the final record.
        let mixed = json!({
            "verdict": REQUEST, "reviewed_sha": f.pr.head, "recorded_by": "attested",
            "recorded_at": f.at, "findings": ["blocking", "deferred"],
            "finding_dispositions": [null, {"severity": "minor", "disposition": "deferred", "rationale": "later"}],
        });
        let collect = || {
            let record = mixed.as_object().unwrap();
            ledger::record_collected_verdict(&root, ledger::ChangeKey::pr(7), record, &[])
        };
        // No store takes the deferred finding: the waiting copy stays alone.
        assert!(collect().is_err());
        f.check(1, true);
        let store = root.join(".aida-store");
        std::fs::create_dir(&store).unwrap();
        git(&store, &["init", "-qb", "aida-store"]);
        crate::test_git::commit_fixture(&store);
        crate::test_env::enroll_synthetic_home(&store).unwrap();
        trusted(&format!(
            "[deployment]\nmode = \"distributed\"\nstore_path = \".aida-store\"\n{policy}"
        ));
        collect().unwrap();
        f.check(1, true);
        refuse_for_task(&f);
        f.record(APPROVAL, "attested", false);
        f.check(1, false);
        let (mut book, mut acts) = (Book::default(), Fake::default());
        let row = run_pass(&mut f, &mut book, &mut acts);
        assert_eq!(row.state, State::Blocked, "{row:?}");
        assert!(row.reason.contains("TASK-1"), "{row:?}");
        assert_ne!(class(&f), Some(stalls::Class::StuckRework));
    }

    #[test]
    fn r2_c_ended_without_verdict() {
        let mut f = Fixture::new();
        let (mut book, mut acts) = (Book::default(), Fake::default());
        for _ in 0..2 {
            let row = run_pass(&mut f, &mut book, &mut acts);
            assert_eq!(row.state, State::NeedsReview, "{row:?}");
        }
        assert_eq!(reviews(&acts), 2);
        for _ in 0..3 {
            let row = run_pass(&mut f, &mut book, &mut acts);
            assert_eq!(
                (row.state, row.action),
                (State::Blocked, Action::AdvisorRuling)
            );
            assert_eq!(row.reason, ENDED);
        }
        assert_eq!(reviews(&acts), 2, "{:?}", acts.calls);
        // A new head starts at zero.
        f.move_head(commit(&f.live.root, "second"));
        let row = run_pass(&mut f, &mut book, &mut acts);
        assert_eq!(row.state, State::NeedsReview, "{row:?}");
        assert_eq!((reviews(&acts), book.timeouts(&f.pr)), (3, 0));
    }

    #[test]
    fn r2_d_admission_until_one_verdict() {
        for verdict in [false, true] {
            let mut f = Fixture::new();
            f.record(APPROVAL, "attested", false);
            refuse_for_task(&f);
            let (mut book, mut acts) = (Book::default(), Fake::default());
            let row = run_pass(&mut f, &mut book, &mut acts);
            assert!(row.reason.ends_with(NEXT), "{row:?}");
            let head = Some(f.pr.head.as_str());
            let root = &f.live.root;
            let admitted = review_marker::admit_rereview(root, 7, head, "new scope", "advisor");
            assert!(admitted.unwrap().is_some());
            assert_eq!(
                run_pass(&mut f, &mut book, &mut acts).state,
                State::NeedsReview
            );
            if verdict {
                // The verdict uses the admission up; the end is not counted.
                f.record(APPROVAL, "attested", false);
                for _ in 0..2 {
                    let row = run_pass(&mut f, &mut book, &mut acts);
                    assert!(row.reason.ends_with(NEXT), "{row:?}");
                }
                assert_eq!((reviews(&acts), book.timeouts(&f.pr)), (1, 0));
            } else {
                // An end without a verdict leaves it standing: one more start.
                let row = run_pass(&mut f, &mut book, &mut acts);
                assert_eq!(row.state, State::NeedsReview, "{row:?}");
                let row = run_pass(&mut f, &mut book, &mut acts);
                assert_eq!((row.state, row.reason.as_str()), (State::Blocked, ENDED));
                assert_eq!(reviews(&acts), 2);
            }
        }
    }

    #[test]
    fn r2_e_ends_that_do_not_count() {
        let f = Fixture::new();
        let changes = std::slice::from_ref(&f.pr);
        let reviewer = |minutes| Child {
            head: f.pr.head.clone(),
            ..child(Kind::Review, 7, minutes)
        };
        let ended = |minutes| Book {
            ended: vec![reviewer(minutes)],
            ..Book::default()
        };
        let fake = || Fake {
            ledger: Some(f.live.root.clone()),
            ..Fake::default()
        };
        // An earlier run started it.
        let (mut book, mut acts) = (ended(5), fake());
        acts.inherited = true;
        judge_ended(changes, &mut book, &mut acts);
        assert_eq!(book.timeouts(&f.pr), 0);
        // `supervise` stopped and counted it: the end is not counted again.
        let mut book = Book {
            children: vec![reviewer(46)],
            ..Book::default()
        };
        let mut acts = fake();
        let limits = Limits::default();
        supervise(changes, &mut book, &limits, now(), &mut acts, false);
        book.settle(changes, &|_| false, &|_| String::new());
        judge_ended(changes, &mut book, &mut acts);
        assert_eq!(book.timeouts(&f.pr), 1);
        // The page settles the record twice and counts nothing on disk.
        let dir = tempfile::tempdir().unwrap();
        let book = Book {
            children: vec![reviewer(5)],
            ..Book::default()
        };
        book.write(dir.path()).unwrap();
        let on_disk = std::fs::read(dir.path().join(BOOK)).unwrap();
        for _ in 0..2 {
            let mut page = Book::read(dir.path()).unwrap();
            page.settle(changes, &|_| false, &|_| String::new());
            assert_eq!(page.timeouts(&f.pr), 0);
        }
        assert_eq!(std::fs::read(dir.path().join(BOOK)).unwrap(), on_disk);
        // A verdict from before its start is not its own; one since is.
        f.record(REQUEST, "one", false);
        let (mut book, mut acts) = (ended(5), fake());
        book.ended[0].started_at = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
        judge_ended(changes, &mut book, &mut acts);
        assert_eq!(book.timeouts(&f.pr), 1);
        let mut book = ended(5);
        judge_ended(changes, &mut book, &mut acts);
        assert_eq!(book.timeouts(&f.pr), 0);
        // The verdicts can not be read: not counted, one note.
        let file = ledger::store::ledger_file(&f.live.root, ledger::ChangeKey::pr(7));
        std::fs::write(&file, "torn").unwrap();
        let mut book = ended(5);
        let notes = judge_ended(changes, &mut book, &mut acts);
        assert_eq!(book.timeouts(&f.pr), 0);
        assert!(
            notes.len() == 1 && notes[0].contains("could not be read"),
            "{notes:?}"
        );
    }
}
