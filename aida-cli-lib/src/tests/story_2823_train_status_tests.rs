//! `aida pr train --status`: the status is read from the journal directory
//! with scripted process and CI probes.
// trace:STORY-2823 | ai:claude
use super::*;

const NOW: &str = "2026-11-14T12:00:00Z";

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn built(prs: &[u64]) -> Built {
    Built {
        base: "b".repeat(40),
        tip: "c".repeat(40),
        cars: prs
            .iter()
            .map(|pr| Car {
                member: Member {
                    pr: *pr,
                    head: format!("{pr:040}"),
                    ..Default::default()
                },
                commit: "d".repeat(40),
                patch_id: "e".repeat(40),
                row_merged: Vec::new(),
            })
            .collect(),
        dropped: Vec::new(),
        regen: None,
        regen_refused: None,
    }
}

/// Journal a two-member train at `step` as train PR #900, then drop the
/// in-process handle the way a dead driver would.
fn journal_train(dir: &Path, step: journal::Step) {
    let mut entry = journal::Entry::new(built(&[11, 12]), "train/abc-1".into());
    entry.change_id = Some(900);
    entry.step = step;
    journal::activate(dir, entry).unwrap();
    journal::before("watch CI").unwrap();
    journal::clear();
}

fn row(name: &str, bucket: &str) -> crate::ci_gate::CheckRow {
    crate::ci_gate::CheckRow {
        name: name.into(),
        workflow: "CI".into(),
        bucket: bucket.into(),
        run_id: Some("77".into()),
        job_id: None,
    }
}

use aida_core::proc_identity::{DeadReason, UnknownReason};

fn alive() -> Option<Verdict> {
    Some(Verdict::Alive)
}
fn dead() -> Option<Verdict> {
    Some(Verdict::Dead(DeadReason::Absent))
}
fn foreign() -> Option<Verdict> {
    Some(Verdict::ForeignUnknown(UnknownReason::OtherNode))
}

fn status_with(
    dir: &Path,
    verdict: fn() -> Option<Verdict>,
    ci: &dyn Fn(u64) -> std::result::Result<Vec<crate::ci_gate::CheckRow>, String>,
) -> TrainStatus {
    collect(
        dir,
        &Probes {
            now: now(),
            observe: &|_| verdict(),
            ci,
        },
    )
    .unwrap()
}

fn no_ci(_: u64) -> std::result::Result<Vec<crate::ci_gate::CheckRow>, String> {
    Ok(Vec::new())
}

// trace:BUG-2952 | ai:codex
#[test]
fn bug_2952_status_shows_only_incoming_waiting_train_requests() {
    use deputy::{JobBody, JobRecord, WaitUntilReady};

    let root = tempfile::tempdir().unwrap();
    let spool = deputy::spool_for(root.path(), "named-deputy").unwrap();
    spool.ensure().unwrap();
    let head = "0123456789abcdef0123456789abcdef01234567";
    let body = JobBody::Argv(
        ["aida", "pr", "train", "17", "--expect-head", head]
            .map(String::from)
            .into(),
    );
    let job = JobRecord {
        id: deputy::new_job_id(),
        created_at: now() - chrono::Duration::minutes(2),
        requester: Default::default(),
        serial: None,
        timeout_secs: 60,
        sha256: body.digest(),
        body,
        delegation: None,
        wait_until_ready: Some(WaitUntilReady {
            head: head.into(),
            expires_at: now() + chrono::Duration::hours(1),
        }),
        extra: Default::default(),
    };
    let probes = Probes {
        now: now(),
        observe: &|_| panic!("no driver to observe"),
        ci: &|_| panic!("waiting requests require no CI read"),
    };
    let path = spool.submit(&job).unwrap();
    let status = collect_status(root.path(), &probes).unwrap();
    assert_eq!(status.exit_code, NO_TRAIN_EXIT_CODE);
    assert!(render(&status).contains(&format!(
        "Waiting deputy train requests:\n  PR #17 @ {head}  2m 0s old, expires 2026-11-14T13:00:00Z  (not yet checked)"
    )));
    assert_eq!(
        serde_json::to_value(&status).unwrap()["waiting_requests"],
        serde_json::json!([{
            "pr": 17, "head": head, "age_secs": 120,
            "expires_at": "2026-11-14T13:00:00Z", "reason": "not yet checked"
        }])
    );
    assert!(!spool.root.join("ready-scan.at").exists());

    std::fs::rename(path, spool.job_path("running", &job.id)).unwrap();
    let status = collect_status(root.path(), &probes).unwrap();
    assert_eq!(render(&status), "No train: no journal and no live driver.");
    assert!(serde_json::to_value(&status)
        .unwrap()
        .get("waiting_requests")
        .is_none());

    std::fs::rename(
        spool.job_path("running", &job.id),
        spool.job_path("incoming", &job.id),
    )
    .unwrap();
    let mut poisoned = job.clone();
    poisoned.id = deputy::new_job_id();
    poisoned.created_at = chrono::DateTime::<chrono::Utc>::MAX_UTC;
    let poison_bytes = std::fs::read(spool.submit(&poisoned).unwrap()).unwrap();
    assert_eq!(
        serde_json::from_slice::<JobRecord>(&poison_bytes).unwrap(),
        poisoned
    );

    let mut oversized = job.clone();
    oversized.id = deputy::new_job_id();
    let large_path = spool.submit(&oversized).unwrap();
    let mut bytes = std::fs::read(&large_path).unwrap();
    bytes.resize(MAX_RECORD_BYTES as usize + 1, b' ');
    std::fs::write(large_path, bytes).unwrap();

    let train_dir = root.path().join(".aida/train");
    let _lock = journal::lock(&train_dir).unwrap();
    journal_train(&train_dir, journal::Step::Ci);
    let probes = Probes {
        observe: &|_| alive(),
        ci: &no_ci,
        ..probes
    };
    let status = collect_status(root.path(), &probes).unwrap();
    assert_eq!(status.exit_code, 0);
    assert_eq!(status.waiting_requests.len(), 1);
    let text = render(&status);
    assert!(text.contains("PR #17 @") && text.contains("train PR #900"));
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["trains"][0]["train_pr"], 900);
    assert_eq!(json["waiting_requests"][0]["pr"], 17);
}

#[test]
fn no_journal_and_no_driver_is_no_train() {
    let dir = tempfile::tempdir().unwrap();
    // A directory that does not exist yet reads the same as an empty one.
    for dir in [dir.path().to_path_buf(), dir.path().join("absent")] {
        let status = status_with(&dir, dead, &no_ci);
        assert_eq!(status.state, State::None);
        assert_eq!(status.exit_code, NO_TRAIN_EXIT_CODE);
        assert!(status.driver.is_none() && status.trains.is_empty());
        assert!(
            render(&status).starts_with("No train"),
            "{}",
            render(&status)
        );
    }
    assert!(
        !dir.path().join("absent").exists(),
        "status creates nothing"
    );
}

#[test]
fn a_held_lock_reports_the_recorded_driver_pid_and_the_train() {
    let dir = tempfile::tempdir().unwrap();
    let _lock = journal::lock(dir.path()).unwrap();
    journal_train(dir.path(), journal::Step::Ci);

    let status = status_with(dir.path(), alive, &|pr| {
        assert_eq!(pr, 900);
        Ok(vec![
            row("CI (1/3)", "pass"),
            row("CI (2/3)", "pending"),
            row("CI (3/3)", "fail"),
            row("Build (ubuntu-latest)", "pending"),
        ])
    });
    assert_eq!(status.state, State::Running);
    assert_eq!(status.exit_code, 0);
    // The sandbox may refuse to capture this process's identity; the pid is
    // whatever the driver record holds.
    let recorded = journal::driver_record(dir.path()).unwrap();
    let pid = recorded.holder.identity().map(|id| id.pid);
    assert_eq!(status.driver.as_ref().unwrap().pid, pid);
    if let Some(pid) = pid {
        assert_eq!(pid, std::process::id());
    }

    let train = &status.trains[0];
    assert_eq!(train.train_pr, Some(900));
    assert_eq!(train.journal, "abc-1.json");
    assert_eq!(train.step, "Ci");
    assert_eq!(train.last_call, "watch CI");
    assert_eq!(
        train
            .members
            .iter()
            .map(|m| (m.pr, m.head.clone(), m.state))
            .collect::<Vec<_>>(),
        vec![
            (11, format!("{:040}", 11), "riding"),
            (12, format!("{:040}", 12), "riding"),
        ]
    );
    let ci = train.ci.as_ref().unwrap();
    assert_eq!(
        (ci.checks, ci.passed, ci.failed, ci.pending),
        (4, 1, 1, 2),
        "{ci:?}"
    );
    assert_eq!((ci.shards, ci.shards_passed), (3, 1));

    let text = render(&status);
    if let Some(pid) = pid {
        assert!(text.contains(&format!("driver PID {pid}")), "{text}");
    }
    assert!(text.contains("train PR #900 (train/abc-1)  step Ci for "));
    assert!(text.contains("#11 @ 0000000000"), "{text}");
    assert!(text.contains("CI: 1/3 shards passed"), "{text}");
    assert!(
        !text.contains("--abandon"),
        "a live train needs no recovery"
    );
}

#[test]
fn a_journal_whose_recorded_driver_is_dead_is_orphaned() {
    let dir = tempfile::tempdir().unwrap();
    drop(journal::lock(dir.path()).unwrap());
    journal_train(dir.path(), journal::Step::Merge);

    let status = status_with(dir.path(), dead, &|_| Err("gh is not installed".into()));
    assert_eq!(status.state, State::Orphaned);
    assert_eq!(status.exit_code, ORPHANED_EXIT_CODE);
    assert!(status.driver.is_none());
    assert_eq!(status.trains[0].step, "Merge");
    assert_eq!(
        status.trains[0].ci_unavailable.as_deref(),
        Some("gh is not installed")
    );
    let text = render(&status);
    assert!(text.contains("no live driver (orphaned journal)"), "{text}");
    assert!(text.contains("CI: unavailable (gh is not installed)"));
    assert!(
        text.contains("`aida pr train 11 12`") && text.contains("--abandon abc-1.json"),
        "{text}"
    );
}

/// A driver record this process cannot judge (another node or namespace)
/// falls back to the lock itself: held means running, free means orphaned.
#[test]
fn an_unjudgeable_driver_record_is_decided_by_the_run_lock() {
    let dir = tempfile::tempdir().unwrap();
    journal_train(dir.path(), journal::Step::Gate);

    let lock = journal::lock(dir.path()).unwrap();
    let held = status_with(dir.path(), foreign, &no_ci);
    assert_eq!(held.state, State::Running);
    assert_eq!(held.driver.as_ref().unwrap().pid, None);
    assert!(render(&held).contains("PID is not visible"));

    drop(lock);
    for verdict in [foreign as fn() -> Option<Verdict>, || None] {
        let free = status_with(dir.path(), verdict, &no_ci);
        assert_eq!(free.state, State::Orphaned);
    }
}

/// A lock held by a driver older than the driver record still reads running.
#[test]
fn a_held_lock_with_no_driver_record_is_running() {
    let dir = tempfile::tempdir().unwrap();
    journal_train(dir.path(), journal::Step::Ci);
    let _lock = journal::lock(dir.path()).unwrap();
    std::fs::write(dir.path().join("run.lock"), b"").unwrap();
    // The verdict must not be consulted without a record.
    let status = status_with(dir.path(), dead, &no_ci);
    assert_eq!(status.state, State::Running);
    assert_eq!(status.driver.unwrap().pid, None);
}

#[test]
fn a_live_driver_before_any_journal_is_running() {
    let dir = tempfile::tempdir().unwrap();
    let _lock = journal::lock(dir.path()).unwrap();
    let status = status_with(dir.path(), alive, &no_ci);
    assert_eq!(status.state, State::Running);
    assert!(status.trains.is_empty());
    assert!(render(&status).contains("no train built yet"));
}

#[test]
fn time_in_step_restarts_when_the_step_changes_and_survives_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    journal_train(dir.path(), journal::Step::Ci);
    let path = dir.path().join("abc-1.json");
    let clock = journal::step_clock(&path).unwrap();
    assert_eq!(clock.step, "Ci");

    // Age the clock; a checkpoint in the same step must not reset it.
    let aged = journal::StepClock {
        step: "Ci".into(),
        since: "2026-11-14T11:48:00Z".into(),
    };
    std::fs::write(
        path.with_extension("step"),
        serde_json::to_vec(&aged).unwrap(),
    )
    .unwrap();
    let entry = journal::peek(dir.path()).unwrap().remove(0).1;
    journal::activate(dir.path(), entry.clone()).unwrap();
    journal::before("read CI rows").unwrap();
    journal::clear();
    assert_eq!(journal::step_clock(&path).unwrap(), aged);
    let status = status_with(dir.path(), dead, &no_ci);
    assert_eq!(status.trains[0].time_in_step_secs, Some(12 * 60));
    assert!(render(&status).contains("step Ci for 12m 0s"));

    // Entering the next step restarts it.
    let mut next = entry;
    next.step = journal::Step::Gate;
    journal::activate(dir.path(), next).unwrap();
    journal::clear();
    assert_eq!(journal::step_clock(&path).unwrap().step, "Gate");

    // A journal with no clock (written by an older binary) reports no time.
    std::fs::remove_file(path.with_extension("step")).unwrap();
    let status = status_with(dir.path(), dead, &no_ci);
    assert_eq!(status.trains[0].time_in_step_secs, None);
    assert!(render(&status).contains("step Gate for an unknown time"));
}

#[test]
fn landed_and_rejected_members_are_marked_and_json_carries_the_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut entry = journal::Entry::new(built(&[11, 12, 13]), "train/abc-1".into());
    entry.change_id = Some(900);
    entry.step = journal::Step::Members;
    journal::activate(dir.path(), entry).unwrap();
    journal::complete_member(11).unwrap();
    journal::rejected(&[Ejected {
        pr: 12,
        reason: "head moved".into(),
    }])
    .unwrap();
    journal::clear();

    let status = status_with(dir.path(), dead, &no_ci);
    let states: Vec<_> = status.trains[0]
        .members
        .iter()
        .map(|m| (m.pr, m.state, m.reason.as_deref()))
        .collect();
    assert_eq!(
        states,
        vec![
            (11, "landed", None),
            (12, "rejected", Some("head moved")),
            (13, "riding", None)
        ]
    );
    let json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
    assert_eq!(json["state"], "orphaned");
    assert_eq!(json["exit_code"], ORPHANED_EXIT_CODE);
    assert_eq!(json["driver"], serde_json::Value::Null);
    assert_eq!(json["trains"][0]["train_pr"], 900);
    assert_eq!(json["trains"][0]["step"], "Members");
    assert_eq!(json["trains"][0]["members"][1]["reason"], "head moved");
}

#[test]
fn status_changes_nothing_and_finishing_or_abandoning_removes_the_clock() {
    let dir = tempfile::tempdir().unwrap();
    journal_train(dir.path(), journal::Step::Ci);
    let listing = |dir: &Path| {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|f| {
                let f = f.unwrap();
                (f.file_name(), std::fs::read(f.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    };
    let before = listing(dir.path());
    status_with(dir.path(), dead, &no_ci);
    assert_eq!(listing(dir.path()), before);

    let clock = dir.path().join("abc-1.step");
    assert!(clock.exists());
    journal::abandon(dir.path(), "abc-1.json").unwrap();
    assert!(!clock.exists(), "abandon removes the step clock");

    journal_train(dir.path(), journal::Step::Ci);
    let mut done = journal::peek(dir.path()).unwrap().remove(0).1;
    done.step = journal::Step::Done;
    journal::activate(dir.path(), done).unwrap();
    assert!(!clock.exists(), "a finished train removes the step clock");
}

#[test]
fn the_exit_codes_reach_the_process_without_an_error_message() {
    for code in [NO_TRAIN_EXIT_CODE, ORPHANED_EXIT_CODE] {
        let err = anyhow::Error::new(TrainStatusExit(code)).context(crate::TypedPayloadEmitted);
        assert_eq!(crate::exit_code_for_error(&err), code);
        assert!(err.downcast_ref::<crate::TypedPayloadEmitted>().is_some());
    }
    assert_eq!(State::Running.exit_code(), 0);
}

#[test]
fn status_flag_stands_alone() {
    let parse =
        |args: &[&str]| crate::TEST_CLI.try_parse_from([&["aida", "pr", "train"], args].concat());
    assert!(parse(&["--status"]).is_ok());
    assert!(parse(&["--status", "--json"]).is_ok());
    for extra in [
        &["12"][..],
        &["--all-ready"],
        &["--dry-run"],
        &["--no-pull"],
        &["--abandon", "abc-1.json"],
    ] {
        assert!(
            parse(&[&["--status"], extra].concat()).is_err(),
            "{extra:?}"
        );
    }
}

// trace:STORY-2823 | ai:codex
#[test]
fn lock_occupancy_overrides_stale_or_live_driver_records() {
    let dir = tempfile::tempdir().unwrap();
    journal_train(dir.path(), journal::Step::Ci);
    let lock = journal::lock(dir.path()).unwrap();
    let held = status_with(dir.path(), dead, &no_ci);
    assert_eq!(held.state, State::Running);
    assert_eq!(held.driver.unwrap().pid, None);
    drop(lock);
    let free = status_with(dir.path(), alive, &no_ci);
    assert_eq!(free.state, State::Orphaned);
    assert!(free.driver.is_none());
}

// trace:STORY-2823 | ai:codex
#[test]
fn forge_classification_preserves_stale_config_and_bounds_origin_lookup() {
    use crate::forge::{train_status_forge_kind_with_origin, ForgeKind};
    use std::process::Command;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".aida")).unwrap();
    let config = dir.path().join(".aida/config.toml");
    let body = "[forge]\nprovider = \"pure-git\"\n";
    std::fs::write(&config, body).unwrap();
    let mut origin = Command::new("printf");
    origin.arg("https://github.com/example/project.git");
    assert_eq!(
        train_status_forge_kind_with_origin(dir.path(), origin, Duration::from_secs(1)).unwrap(),
        ForgeKind::GitHub
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), body);
    let mut stalled = Command::new("sleep");
    stalled.arg("30");
    let started = Instant::now();
    assert!(
        train_status_forge_kind_with_origin(dir.path(), stalled, Duration::from_millis(100))
            .is_err()
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(std::fs::read_to_string(config).unwrap(), body);
}

// trace:STORY-2823 | ai:codex
#[test]
fn journal_retirement_after_listing_is_a_finite_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    journal_train(dir.path(), journal::Step::Ci);
    let path = dir.path().join("abc-1.json");
    let body = std::fs::read(&path).unwrap();
    let entries = journal::peek_snapshot(dir.path(), &|| {
        // Join a concurrent remover at the exact listing/open boundary.
        std::thread::scope(|scope| {
            scope
                .spawn(|| std::fs::remove_file(&path).unwrap())
                .join()
                .unwrap();
        });
        // A new receipt is outside this snapshot, so it is not rediscovered.
        let mut next: journal::Entry = serde_json::from_slice(&body).unwrap();
        next.branch = "train/next-1".into();
        std::fs::write(
            dir.path().join("next-1.json"),
            serde_json::to_vec(&next).unwrap(),
        )
        .unwrap();
    })
    .unwrap();
    assert!(entries.is_empty());
    assert_eq!(journal::peek(dir.path()).unwrap().len(), 1);
}

// trace:STORY-2823 | ai:codex
#[test]
fn journal_snapshot_still_refuses_corrupt_and_unsafe_receipts() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.json");
    std::fs::write(&path, "{").unwrap();
    assert!(journal::peek(dir.path()).is_err());
    std::fs::remove_file(&path).unwrap();
    // Even a dangling link must refuse rather than look like a retired file.
    symlink(dir.path().join("absent"), &path).unwrap();
    assert!(journal::peek(dir.path()).is_err());
    std::fs::remove_file(&path).unwrap();
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(journal::peek(dir.path()).is_err());
}

// trace:STORY-2823 | ai:codex
#[test]
fn journal_snapshot_refuses_an_exhausted_listing_budget() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..4097 {
        std::fs::write(dir.path().join(format!("{index}.step")), "").unwrap();
    }
    let err = journal::peek(dir.path()).unwrap_err();
    assert!(err.to_string().contains("snapshot budget"), "{err:#}");
}

// trace:BUG-2595 | ai:codex
#[test]
fn journal_status_reads_large_running_train_but_preserves_marker_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut entry = journal::Entry::new(built(&[11, 12]), "train/large-1".into());
    entry.step = journal::Step::Ci;
    entry.change_id = Some(900);
    for car in &mut entry.train.cars {
        car.member.body = "merged PR description and evidence\n".repeat(1500);
    }
    let path = dir.path().join("large-1.json");
    let body = serde_json::to_vec_pretty(&entry).unwrap();
    assert!(body.len() > 64 * 1024);
    std::fs::write(&path, &body).unwrap();
    assert!(aida_core::seat_clone_detect::read_regular_file_result(&path).is_err());
    let lock = journal::lock(dir.path()).unwrap();
    let status = status_with(dir.path(), alive, &no_ci);
    assert_eq!(status.state, State::Running);
    assert_eq!(journal::peek(dir.path()).unwrap()[0].1.train.cars.len(), 2);
    drop(lock);
}

// trace:BUG-2595 | ai:codex
#[test]
fn journal_snapshot_names_oversized_and_unsafe_files_and_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oversized.json");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(journal::MAX_JOURNAL_BYTES + 1).unwrap();
    let assert_refused = || {
        let err = journal::peek(dir.path()).unwrap_err().to_string();
        assert!(err.contains(path.to_str().unwrap()), "{err}");
        assert!(
            err.contains(&format!("cap: {} bytes", journal::MAX_JOURNAL_BYTES)),
            "{err}"
        );
    };
    assert_refused();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
    assert_refused();
    std::fs::remove_file(&path).unwrap();
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert_refused();
}

// trace:BUG-2622 | ai:codex
#[test]
fn bug2622_controller_status_uses_observational_identity_without_holder_authority() {
    let dir = tempfile::tempdir().unwrap();
    let lock = journal::lock(dir.path()).unwrap();
    let mut record = journal::driver_record(dir.path()).unwrap();
    record.controller =
        Some(aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap());
    std::fs::write(
        dir.path().join("run.lock"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    // A refused cooperative holder must not hide a live controller's PID.
    let status = status_with(dir.path(), || None, &no_ci);
    assert_eq!(
        status.driver.as_ref().unwrap().pid,
        Some(std::process::id())
    );
    assert!(render(&status).contains(&format!(
        "held by the auto-train controller pid {}",
        std::process::id()
    )));
    // The advisory record cannot report a running train after release.
    drop(lock);
    assert!(status_with(dir.path(), || None, &no_ci).driver.is_none());
}

// trace:BUG-2622 | ai:codex
#[test]
fn bug2622_stale_controller_identity_does_not_name_a_lock_holder() {
    let dir = tempfile::tempdir().unwrap();
    let _lock = journal::lock(dir.path()).unwrap();
    let mut record = journal::driver_record(dir.path()).unwrap();
    let mut identity = aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
    identity.starttime += 1;
    record.controller = Some(identity);
    std::fs::write(
        dir.path().join("run.lock"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let status = status_with(dir.path(), || None, &no_ci);
    assert_eq!(status.driver.unwrap().pid, None);
}

/// Landing-drought ages an orphaned lock from the record's `since`, and reads
/// progress from the step clock and recorded run history.
// trace:STORY-3131 | ai:claude
#[test]
fn story_3131_lock_evidence_ages_an_orphaned_lock_and_records_runs() {
    let dir = tempfile::tempdir().unwrap();
    assert!(journal::run_history(dir.path()).is_empty());
    drop(journal::lock(dir.path()).unwrap());
    assert_eq!(
        journal::run_history(dir.path()).len(),
        1,
        "a run is recorded"
    );

    journal_train(dir.path(), journal::Step::Ci);
    let _lock = journal::lock(dir.path()).unwrap();
    let later = chrono::Utc::now() + chrono::TimeDelta::minutes(30);
    let probes = |verdict: fn() -> Option<Verdict>| -> Option<LockEvidence> {
        lock_evidence(
            dir.path(),
            &Probes {
                now: later,
                observe: &|_| verdict(),
                ci: &no_ci,
            },
        )
        .unwrap()
    };
    let orphan = probes(dead).unwrap();
    assert_eq!(orphan.pid, None);
    let held = orphan.held_secs.unwrap();
    assert!((1790..=1810).contains(&held), "{held}");
    let idle = orphan.idle_secs.unwrap();
    assert!((1790..=1810).contains(&idle), "{idle}");
    assert_eq!(orphan.train_prs, [900]);
    assert_eq!(orphan.history_secs.len(), 1);
    assert_eq!(probes(alive).unwrap().pid, Some(std::process::id()));

    drop(_lock);
    assert!(probes(alive).is_none(), "a free lock has no driver");
    assert_eq!(journal::run_history(dir.path()).len(), 2);
}

/// The open checkpoint makes the PR number durable at once; a signal re-saves
/// it naming the signal; status names the orphan and the resume command.
// trace:BUG-2789 | ai:claude
#[test]
fn bug2789_a_killed_driver_leaves_its_open_train_pr_on_record() {
    let dir = tempfile::tempdir().unwrap();
    journal::activate(
        dir.path(),
        journal::Entry::new(built(&[11, 12]), "train/abc-1".into()),
    )
    .unwrap();
    journal::opened(900).unwrap();
    // Any later GitHub call checkpoints without losing the number.
    journal::before("GitHub command").unwrap();
    let (path, entry) = journal::peek(dir.path()).unwrap().remove(0);
    assert_eq!((entry.step.label(), entry.change_id), ("Open", Some(900)));
    journal::clear();

    let mut last = Some((dir.path().to_path_buf(), entry.clone()));
    assert_eq!(
        journal::checkpoint_interrupted(&mut last, "SIGTERM"),
        Some(900)
    );
    let (_, saved) = journal::peek(dir.path()).unwrap().remove(0);
    assert_eq!(saved.call, "interrupted by SIGTERM; driver exited");
    assert_eq!(saved.change_id, Some(900));

    // The checkpoint's mtime is real time, so age it from the real clock.
    let probes = Probes {
        now: chrono::Utc::now(),
        observe: &|_| dead(),
        ci: &no_ci,
    };
    let text = render(&collect(dir.path(), &probes).unwrap());
    assert!(
        text.contains("orphaned at Open with PR #900 open (driver gone since "),
        "{text}"
    );
    assert!(text.contains("resume with `aida pr train 11 12`"), "{text}");

    // A journal retired since is never resurrected by a late signal.
    std::fs::remove_file(&path).unwrap();
    journal::checkpoint_interrupted(&mut last, "SIGINT");
    assert!(!path.exists());
}

/// The sweep retires only journals whose members all landed or closed; an
/// open or unreadable member keeps the journal, and a dry run removes nothing.
// trace:BUG-2789 | ai:claude
#[test]
fn bug2789_sweep_retires_only_all_landed_or_closed_journals() {
    use crate::forge::ChangeState::{Closed, Merged, Open};
    let dir = tempfile::tempdir().unwrap();
    for (branch, prs) in [
        ("train/a-1", [1, 2]),
        ("train/b-1", [3, 4]),
        ("train/c-1", [5, 6]),
    ] {
        journal::activate(dir.path(), journal::Entry::new(built(&prs), branch.into())).unwrap();
        journal::clear();
    }
    let state = |pr: u64| match pr {
        1 => Some(Merged),
        2 => Some(Closed),
        3 => Some(Merged),
        4 => Some(Open),
        5 => Some(Merged),
        _ => None,
    };
    assert_eq!(
        journal::sweep(dir.path(), true, &state).unwrap(),
        ["a-1.json"]
    );
    assert_eq!(
        journal::peek(dir.path()).unwrap().len(),
        3,
        "dry run removes nothing"
    );
    assert_eq!(
        journal::sweep(dir.path(), false, &state).unwrap(),
        ["a-1.json"]
    );
    let left: Vec<_> = journal::peek(dir.path())
        .unwrap()
        .into_iter()
        .map(|(_, e)| e.branch)
        .collect();
    assert_eq!(left, ["train/b-1", "train/c-1"]);
}

// trace:BUG-2584 | ai:codex
#[test]
fn last_merge_phases_survive_terminal_journal_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let green = chrono::Utc::now();
    let _clock = super::super::timing::LandingClock::start(
        900,
        green,
        Some(green - chrono::Duration::seconds(7)),
    );
    for label in [
        "structure verify",
        "store refresh (lookup)",
        "forge merge call",
        "forge confirmation",
    ] {
        let _phase = super::super::timing::phase(label);
    }
    super::super::timing::LandingClock::recorded(Some(dir.path()));
    let status = status_with(dir.path(), dead, &no_ci);
    assert_eq!(status.state, State::None);
    let value = serde_json::to_value(&status).unwrap();
    let phases = value["last_merge"]["phases"].as_array().unwrap();
    assert_eq!(phases[0]["duration_ms"], 7000);
    assert!(phases
        .windows(2)
        .all(|pair| pair[0]["end"] == pair[1]["start"]));
    let text = render(&status);
    for name in [
        "Train #900",
        "Build completion to green observation 7000ms",
        "structure verify",
        "store refresh (lookup)",
        "forge merge call",
        "forge confirmation",
    ] {
        assert!(text.contains(name), "{text}");
    }
}
