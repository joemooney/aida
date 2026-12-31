// trace:TASK-4017 | ai:claude
use super::*;
use aida_core::mailbox::{Message, Recipient};

fn route(name: &str, seats: &[&str]) -> Task {
    seat_task(name, seats, None, &[&format!("CronJobFailed:{name}-check")])
}

pub(super) fn trip(route: &str, id: &str, hour: u32) -> Event {
    let mut ev = Event::new(
        None,
        "",
        EventKind::CronJobFailed {
            job: format!("{route}-check"),
            seat: "*".into(),
            error: "exit 1: boom".into(),
            trip_id: Some(id.into()),
            performance: vec![],
        },
    );
    ev.ts = at(hour);
    ev
}

fn tick(
    root: &Path,
    jobs: &[Task],
    state: &mut ScheduleState,
    hour: u32,
    hook: bool,
    ev: &[Event],
) {
    for t in jobs {
        let seen = &mut state
            .tasks
            .entry(t.name.clone())
            .or_default()
            .last_seen_event_ts;
        seen.get_or_insert(at(1));
    }
    let (now, snap) = (at(hour), |_: &BTreeSet<Field>| Snapshot::default());
    tick_core(
        root,
        config(jobs.to_vec()),
        state,
        now,
        hook,
        |_, _| {
            Ok(TaskOutcome {
                status: 1,
                stdout: FINDING.into(),
                stderr: "boom".into(),
            })
        },
        snap,
        ev,
    )
    .unwrap();
}

pub(super) fn mail(root: &Path) -> Vec<Message> {
    crate::mailbox_store::read_local_messages(root).unwrap()
}

// trace:STORY-3321 | ai:codex
const REPORT: &str = ".aida/schedule-reports/r-check.txt";
const FINDING: &str = "SECRET-FINDING";

fn first_failed_check(root: &Path) -> (Task, ScheduleState) {
    let mut state = ScheduleState::default();
    let command = "doctor check landing-drought --fail-on-findings";
    let check = task("r-check", "1h", command);
    tick_core(
        root,
        config(vec![check.clone()]),
        &mut state,
        at(9),
        false,
        |_, _| {
            Ok(TaskOutcome {
                status: 1,
                stdout: FINDING.into(),
                stderr: "boom".into(),
            })
        },
        |_| Snapshot::default(),
        &[],
    )
    .unwrap();
    (check, state)
}

fn tick_failed_check_and_route(root: &Path) {
    let (_, mut state) = first_failed_check(root);
    let events = events::read_all(root);
    tick(
        root,
        &[route("r", &["advisor"])],
        &mut state,
        10,
        false,
        &events,
    );
}

#[test]
fn story_3321_mail_names_the_report_and_never_carries_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", root);
    tick_failed_check_and_route(root);
    let body = &mail(root)[0].body;
    let log = std::fs::read_to_string(log_path(root)).unwrap();
    assert!(!body.contains(FINDING), "mail leaked the finding");
    assert!(log.contains(&format!("status=1 report={REPORT}")));
    let read = |path| std::fs::read_to_string(path).unwrap();
    assert!(read(root.join(REPORT)).contains(FINDING));
    assert!(!log.contains(FINDING));
    assert!(!read(root.join(".aida/events.jsonl")).contains(FINDING));
    let ledger_dir = store_root(root).join(schedule_ledger::LEDGER_DIR);
    for entry in ledger_dir.read_dir().unwrap() {
        assert!(!read(entry.unwrap().path()).contains(FINDING));
    }
    let due = report_due(root);
    let note = due[0].report.as_ref().unwrap();
    assert!(body.contains(&format!("Error: exit 1: boom\n{note}")));
    assert!(due[0].line(at(10)).contains(REPORT));
}

fn report_due(root: &Path) -> Vec<DueJob> {
    std::fs::write(
        root.join(".aida/config.toml"),
        "[[schedule.jobs]]\nname = 'r-check'\ncommand = 'doctor check landing-drought --fail-on-findings'\nevery = '1h'\nenabled = true\n\
         [[schedule.jobs]]\nname = 'r'\nprompt = 'do r'\nseats = ['advisor']\non = ['CronJobFailed:r-check']\nenabled = true\n",
    ).unwrap();
    scheduled_due(root, Some("advisor"), false, Reader::Full(None))
}

// trace:STORY-3321.AC2 | ai:codex
// trace:STORY-3321.AC4 | ai:codex
#[test]
fn story_3321_due_mail_names_the_later_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (check, mut state) = first_failed_check(root);
    let jobs = [check, route("r", &["advisor"])];
    tick(root, &jobs, &mut state, 10, false, &events::read_all(root));
    let due = &report_due(root)[0];
    let routed = &due.failure.as_ref().unwrap().trip_id;
    let report = std::fs::read_to_string(root.join(REPORT)).unwrap();
    let header = report.lines().next().unwrap();
    assert_eq!(header, "trip: r-check@2026-09-11T10:00:00.000000000Z");
    assert_ne!(header, format!("trip: {routed}"));
    let body = &mail(root)[0].body;
    assert!(body.contains(&format!("Trip: {routed}\n")));
    assert!(body.contains(REPORT) && due.line(at(10)).contains(REPORT));
    assert!(!body.contains(FINDING));
}

#[test]
fn story_3321_mail_survives_missing_or_unwritable_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let jobs = [route("r", &["advisor"])];
    let mut state = ScheduleState::default();
    tick(root, &jobs, &mut state, 10, false, &[trip("r", "t", 9)]);
    assert!(!mail(root)[0].body.contains("Latest report"));

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join(".aida")).unwrap();
    std::fs::write(root.join(".aida/schedule-reports"), "").unwrap();
    tick_failed_check_and_route(root);
    let log = std::fs::read_to_string(log_path(root)).unwrap();
    assert!(log.contains("status=1"));
    assert!(!log.contains(" report="), "{log}");
    assert!(!mail(root)[0].body.contains("Latest report"));
}

#[test]
fn story_3321_mail_and_due_omit_an_older_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join(".aida")).unwrap();
    std::os::unix::fs::symlink(root, root.join(".aida/schedule-reports")).unwrap();
    let old = b"trip: older\n\nold finding";
    std::fs::write(root.join(REPORT), old).unwrap();
    tick_failed_check_and_route(root);
    assert!(!mail(root)[0].body.contains("Latest report"));
    assert!(!report_due(root)[0].line(at(10)).contains("Latest report"));
    let log = std::fs::read_to_string(log_path(root)).unwrap();
    assert!(!log.contains(" report="), "{log}");
    assert_eq!(std::fs::read(root.join(REPORT)).unwrap(), old);
}
fn id(job: &str, hour: u32, seat: &str) -> String {
    format!(
        "schedule-due-{}",
        due_mail_hash(&[job, &at(hour).to_rfc3339(), seat])
    )
}

#[test]
fn due_mail_goes_to_every_seat_once_per_episode() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, jobs) = (tmp.path(), [route("r", &["advisor", "qa", "advisor"])]);
    let mut state = ScheduleState::default();
    tick(
        root,
        &jobs,
        &mut state,
        10,
        false,
        &[trip("r", "trip-1", 9)],
    );
    let sent = mail(root);
    assert_eq!(sent.len(), 2, "{sent:?}");
    for seat in ["advisor", "qa"] {
        let m = sent
            .iter()
            .find(|m| m.to == Recipient::Agent(seat.into()))
            .unwrap();
        assert_eq!(m.id, id("r", 10, seat));
        assert_eq!(
            m.subject.as_deref(),
            Some("Scheduled check failed: r-check")
        );
        for part in [
            "r-check",
            "trip-1",
            "exit 1: boom",
            "do r",
            "aida schedule done r",
        ] {
            assert!(m.body.contains(part), "{}", m.body);
        }
    }
    tick(root, &jobs, &mut state, 11, false, &[]);
    assert_eq!(mail(root).len(), 2);

    // f: only the canonical store copy remains → no second mail.
    let (local, canon) = (root.join(".aida/mailbox"), root.join(".aida-store/mailbox"));
    std::fs::rename(&local, &canon).unwrap();
    tick(root, &jobs, &mut state, 12, false, &[]);
    assert!(mail(root).is_empty());

    // e: `schedule done`, then a new failure → a new mail with another ID.
    let store = store_root(root);
    let mut ledger = schedule_ledger::load(&store, "r").unwrap();
    (ledger.due_since, ledger.due_reason, ledger.due_failure) = (None, None, None);
    schedule_ledger::save(&store, &ledger).unwrap();
    tick(
        root,
        &jobs,
        &mut state,
        14,
        false,
        &[trip("r", "trip-2", 13)],
    );
    let ids: BTreeSet<_> = mail(root).into_iter().map(|m| m.id).collect();
    assert_eq!(ids, [id("r", 14, "advisor"), id("r", 14, "qa")].into());
}

#[cfg(unix)]
#[test]
fn due_mail_failures_are_retried_and_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, jobs) = (
        tmp.path(),
        [route("a", &["advisor"]), route("b", &["advisor"])],
    );
    let mut state = ScheduleState::default();
    // c: A's message path is a symlink loop, so its check errors; B arrives.
    let local = root.join(".aida/mailbox");
    std::fs::create_dir_all(&local).unwrap();
    let a_file = local.join(format!("{}.json", id("a", 10, "advisor")));
    std::os::unix::fs::symlink(&a_file, &a_file).unwrap();
    tick(
        root,
        &jobs,
        &mut state,
        10,
        false,
        &[trip("a", "t-a", 9), trip("b", "t-b", 9)],
    );
    assert_eq!(
        mail(root).iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        [id("b", 10, "advisor")]
    );
    assert_eq!(state.tasks["b"].last_seen_event_ts, Some(at(9)));
    // b: the local mailbox cannot be written → the tick succeeds, nothing sent;
    // restored, the next tick sends A's mail with an empty event list.
    std::fs::remove_dir_all(&local).unwrap();
    std::fs::write(&local, "not a dir").unwrap();
    tick(root, &jobs, &mut state, 11, false, &[]);
    std::fs::remove_file(&local).unwrap();
    tick(root, &jobs, &mut state, 12, false, &[]);
    tick(root, &jobs, &mut state, 13, false, &[]);
    let mut ids: Vec<_> = mail(root).into_iter().map(|m| m.id).collect();
    ids.sort();
    assert_eq!(ids, [id("a", 10, "advisor"), id("b", 10, "advisor")]);
}

#[test]
fn due_mail_waits_for_a_written_ledger_and_a_full_tick() {
    let git = |store: &Path, args: &[&str]| {
        let st = ProcessCommand::new("git")
            .arg("-C")
            .arg(store)
            .args(args)
            .status();
        assert!(st.unwrap().success());
    };
    for case in ["refused", "failed", "hook"] {
        let tmp = tempfile::tempdir().unwrap();
        let (root, jobs) = (tmp.path(), [route("r", &["*"])]);
        let store = store_root(root);
        std::fs::create_dir_all(&store).unwrap();
        match case {
            "refused" => {
                git(&store, &["init", "-q", "-b", "aida-store"]);
                std::fs::create_dir_all(store.join(".git/rebase-merge")).unwrap();
            }
            "failed" => std::fs::write(store.join(schedule_ledger::LEDGER_DIR), "").unwrap(),
            _ => {}
        }
        let mut state = ScheduleState::default();
        tick(
            root,
            &jobs,
            &mut state,
            10,
            case == "hook",
            &[trip("r", "t", 9)],
        );
        assert!(mail(root).is_empty(), "{case}");
        if case == "hook" {
            tick(root, &jobs, &mut state, 11, false, &[]);
            assert_eq!(mail(root)[0].to, Recipient::Broadcast);
        } else {
            assert!(schedule_ledger::load(&store, "r").is_none(), "{case}");
        }
    }
}
