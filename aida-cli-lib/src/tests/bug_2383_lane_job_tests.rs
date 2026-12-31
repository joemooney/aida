//! BUG-2383: the lane job runner. A fixture lane hands filtered cargo test
//! runs to the runner and reads pass/fail back; argv outside the allow-list
//! is refused.
// trace:BUG-2383 | ai:claude

use super::*;

fn job(argv: &[&str]) -> JobRequest {
    JobRequest {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        env: BTreeMap::new(),
    }
}

#[test]
fn allow_list_accepts_targeted_agent_profile_runs() {
    for argv in [
        &[
            "cargo",
            "test",
            "--profile",
            "agent",
            "-p",
            "aida-cli-lib",
            "--lib",
            "--",
            "lane_job",
        ][..],
        &["cargo", "check", "--profile=agent", "-p", "aida-core"][..],
        &["cargo", "build", "--profile", "agent", "--bin", "aida"][..],
        // Anything after `--` belongs to the test binary.
        &[
            "cargo",
            "test",
            "--profile",
            "agent",
            "--",
            "--config",
            "-Z",
        ][..],
    ] {
        assert_eq!(validate(&job(argv)), Ok(()), "{argv:?}");
    }
}

#[test]
fn allow_list_refuses_other_argv() {
    for argv in [
        &["sh", "-c", "cargo test --profile agent"][..],
        &["cargo", "run", "--profile", "agent"][..],
        &["cargo", "install", "--profile", "agent", "x"][..],
        &["cargo", "+nightly", "test", "--profile", "agent"][..],
        &["cargo", "test"][..],
        &["cargo", "test", "--profile", "release"][..],
        &["cargo", "test", "--release"][..],
        &[
            "cargo",
            "test",
            "--profile",
            "agent",
            "--config",
            "build.rustc-wrapper='x'",
        ][..],
        &["cargo", "test", "--profile", "agent", "--config=x"][..],
        &[
            "cargo",
            "test",
            "--profile",
            "agent",
            "--manifest-path",
            "/elsewhere/x/Cargo.toml",
        ][..],
        &[
            "cargo",
            "test",
            "--profile",
            "agent",
            "--target-dir",
            "/elsewhere/t",
        ][..],
        &["cargo", "test", "--profile", "agent", "-Zunstable-options"][..],
        &["cargo", "test", "--profile", "agent", "-C", "/elsewhere"][..],
        &["cargo", "test", "--profile", "agent", "+nightly"][..],
        &[][..],
    ] {
        assert!(validate(&job(argv)).is_err(), "{argv:?} must be refused");
    }
    let mut env_job = job(&["cargo", "test", "--profile", "agent"]);
    env_job.env.insert("LD_PRELOAD".into(), "/x.so".into());
    assert!(validate(&env_job).is_err(), "only allow-listed env");
}

#[test]
fn timeout_honours_aida_cargo_timeout_within_bounds() {
    let mut j = job(&["cargo", "test", "--profile", "agent"]);
    assert_eq!(
        timeout_for(&j, false),
        Duration::from_secs(DEFAULT_TIMEOUT_SECS)
    );
    j.env.insert("AIDA_CARGO_TIMEOUT".into(), "900".into());
    assert_eq!(timeout_for(&j, false), Duration::from_secs(900));
    assert_eq!(
        timeout_for(&j, true),
        Duration::from_secs(900),
        "an explicit timeout wins"
    );
    j.env.insert("AIDA_CARGO_TIMEOUT".into(), "99999".into());
    assert_eq!(
        timeout_for(&j, false),
        Duration::from_secs(MAX_TIMEOUT_SECS)
    );
    j.env.insert("AIDA_CARGO_TIMEOUT".into(), "nonsense".into());
    assert_eq!(
        timeout_for(&j, false),
        Duration::from_secs(DEFAULT_TIMEOUT_SECS)
    );
}

// Round-3 finding 7: on a host without reflinks every seat target starts cold,
// and a cold aida-cli-lib build outlasts the default. trace:BUG-2383 | ai:claude
#[test]
fn an_unseeded_target_gets_the_largest_timeout_by_default() {
    let j = job(&["cargo", "test", "--profile", "agent"]);
    assert_eq!(timeout_for(&j, true), Duration::from_secs(MAX_TIMEOUT_SECS));
    use crate::seat_target_seed::{is_cold, Seeded};
    assert!(is_cold(&[(
        "agent".into(),
        Seeded::Skipped("no reflinks".into())
    )]));
    assert!(is_cold(&[]));
    assert!(!is_cold(&[("agent".into(), Seeded::Reflinked)]));
    assert!(!is_cold(&[("agent".into(), Seeded::AlreadyWarm)]));
}

#[test]
fn job_ids_are_bounded_and_path_safe() {
    assert!(valid_id(&new_id()));
    assert_ne!(new_id(), new_id());
    let long = "x".repeat(65);
    for bad in ["", "../x", "a/b", "a.b", long.as_str()] {
        assert!(!valid_id(bad), "{bad:?}");
    }
}

#[test]
fn seat_side_job_carries_only_allow_listed_env() {
    let job = crate::lane_cmd::job_from(
        vec![
            "cargo".into(),
            "test".into(),
            "--profile".into(),
            "agent".into(),
        ],
        |k| match k {
            "AIDA_CARGO_TIMEOUT" => Some("900".into()),
            "PATH" => Some("/evil".into()),
            _ => None,
        },
    );
    assert_eq!(job.env.len(), 1);
    assert_eq!(
        job.env.get("AIDA_CARGO_TIMEOUT").map(String::as_str),
        Some("900")
    );
}

/// A fixture lane: a seat dir, a host results dir, and a fake `cargo` that
/// passes a test filter named `passing` and fails any other.
#[cfg(unix)]
fn fixture_lane(tmp: &Path) -> LaneJobs {
    fixture_lane_named(tmp, "aida-seat-fixture")
}

#[cfg(unix)]
fn fixture_lane_named(tmp: &Path, name: &str) -> LaneJobs {
    let seat = tmp.join(name);
    std::fs::create_dir_all(&seat).unwrap();
    let fake = tmp.join("fake-cargo");
    crate::test_exec::write_executable(&fake,
        "#!/bin/sh\n\
         for a in \"$@\"; do [ \"$a\" = -- ] && break; [ \"$a\" = --help ] && { echo \"Execute all unit and integration tests\"; exit 0; }; done\n\
         echo \"    Finished \\`agent\\` profile [optimized] target(s) in 0.01s\"\n\
         filter=\"\"\n\
         seen=0\n\
         for a in \"$@\"; do\n\
           if [ \"$seen\" = 1 ]; then filter=\"$a\"; fi\n\
           [ \"$a\" = -- ] && seen=1\n\
         done\n\
         echo \"cwd=$(pwd) target=$CARGO_TARGET_DIR lane=$AIDA_HEADLESS_LANE timeout=$AIDA_CARGO_TIMEOUT\"\n\
         echo \"running 1 test\"\n\
         if [ \"$filter\" = passing ]; then\n\
           echo \"test $filter ... ok\"; echo \"test result: ok. 1 passed; 0 failed\"; exit 0\n\
         fi\n\
         echo \"test $filter ... FAILED\"; echo \"test result: FAILED. 0 passed; 1 failed\"; exit 101\n",
    );
    let lane = LaneJobs {
        inbox: seat.join(INBOX_RELATIVE),
        results: results_dir(&tmp.join("main"), "lease-fixture"),
        seat,
        lease_id: "lease-fixture".into(),
        build_env: vec![(
            "CARGO_TARGET_DIR".into(),
            tmp.join("seat-target").display().to_string(),
        )],
        host_env: scrub_host_env(dirty_host_env(tmp)),
        program: fake.display().to_string(),
        sandbox: Sandbox::TestUnwrapped,
    };
    lane.prepare().unwrap();
    lane
}

/// A launcher environment full of authority a job must never see, plus the
/// keys it may.
fn dirty_host_env(tmp: &Path) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = [
        ("AIDA_SESSION_GRANT", "grant-secret"),
        ("AIDA_SESSION_ROLE", "implementer"),
        ("AIDA_SESSION_ID", "s-1"),
        ("AIDA_HANDLE", "claude-implementer-1"),
        ("AIDA_REVIEW_VERDICT_FILE", "/host/verdict"),
        ("AIDA_ORCHESTRATOR_TOKEN", "tok"),
        ("AIDA_LANE_JOBS_INBOX", "/x"),
        ("AIDA_LANE_JOBS_RESULTS", "/y"),
        ("AIDA_CARGO_NO_SLOT", "1"),
        ("AIDA_CARGO_SLOT_HELD", "3"),
        ("SSH_AUTH_SOCK", "/run/ssh.sock"),
        ("GH_TOKEN", "ghp_secret"),
        ("GITHUB_TOKEN", "ghs_secret"),
        ("LD_PRELOAD", "/evil.so"),
        ("LANG", "C.UTF-8"),
        ("LC_ALL", "C"),
        ("CARGO_TERM_COLOR", "never"),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
    .collect();
    env.push(("PATH".into(), std::env::var("PATH").unwrap_or_default()));
    env.push(("HOME".into(), tmp.join("home").display().to_string()));
    env
}

/// Every key a job may see: the allow-lists plus the lane marker.
fn allowed_job_key(key: &str) -> bool {
    host_key_allowed(key)
        || BUILD_ENV_ALLOWED.contains(&key)
        || ALLOWED_ENV.contains(&key)
        || key == crate::headless_background::LANE_MARKER_ENV
        || key == OFFLINE_ENV.0
}

#[cfg(unix)]
fn run_through(lane: &LaneJobs, j: &JobRequest) -> (i32, String) {
    let id = new_id();
    submit(&lane.inbox, &id, j).unwrap();
    match wait_for(
        &lane.inbox,
        &lane.results,
        &id,
        Duration::from_secs(30),
        Duration::from_secs(60),
        |_, _| {},
    ) {
        Waited::Done(rc) => (
            rc,
            std::fs::read_to_string(out_path(&lane.results, &id)).unwrap(),
        ),
        other => panic!("job {id} did not finish: {other:?}"),
    }
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-157.Test | ai:claude
#[cfg(unix)]
#[test]
fn fixture_lane_runs_a_filtered_test_through_the_runner_and_reports_pass_fail() {
    // trace:BUG-2821 | ai:codex
    use crate::forge::{fake::RecordingForge, ChangeLookup, ChangeRef};
    use crate::seat_clone::seat_publish_tests::{
        git_ok, opts, seat_with_publication_pending, test_bundle, test_commit,
    };
    let fx = crate::seat_clone::publication_fixture();
    let branch = "tree-evidence";
    let lease = "c0ffee282100";
    let clone = seat_with_publication_pending(&fx, branch, lease, branch);
    let mut lane = fixture_lane(fx.root.as_path());
    lane.seat = clone.clone();
    lane.inbox = clone.join(INBOX_RELATIVE);
    lane.results = results_dir(&fx.main, lease);
    lane.lease_id = lease.into();
    lane.prepare().unwrap();
    std::fs::write(clone.join(".git/info/exclude"), ".aida/\n").unwrap();
    let source = clone.join(format!("{branch}.txt"));
    let fake = std::fs::read_to_string(&lane.program).unwrap();
    let probe = format!(
        "echo intermediate > '{0}'; cat {branch}.txt; echo pending > '{0}'",
        source.display()
    );
    crate::test_exec::write_executable(
        Path::new(&lane.program),
        &fake.replace(
            "echo \"test $filter ... ok\"",
            &format!("{probe}; echo \"test $filter ... ok\""),
        ),
    );
    let report = |tip: &str| test_result(&fx.main, lease, Some(tip));
    let runner = Runner::start(lane.clone());

    let mut pass = job(&[
        "cargo",
        "test",
        "--profile",
        "agent",
        "-p",
        "aida-cli-lib",
        "--lib",
        "--",
        "passing",
    ]);
    pass.env.insert("AIDA_CARGO_TIMEOUT".into(), "900".into());
    let (rc, out) = run_through(&lane, &pass);
    assert_eq!(rc, 0, "{out}");
    assert!(out.contains("test result: ok"), "{out}");
    assert!(out.lines().any(|line| line == "pending"), "{out}");
    assert_eq!(std::fs::read_to_string(&source).unwrap(), "pending\n");
    assert!(
        out.contains("target=") && out.contains("seat-target"),
        "{out}"
    );
    assert!(out.contains(&format!("lane={lease}")), "{out}");
    assert!(out.contains("timeout=900"), "{out}");
    // The output names the seed path and the cargo it resolved to.
    assert!(out.contains("lane job: seat target "), "{out}");
    assert!(
        out.contains(&format!("lane job: cargo is {}", lane.program)),
        "{out}"
    );

    let tip = test_commit(&fx.main, &clone, branch, "fix: passing (Refs BUG-1)")
        .unwrap()
        .unwrap();
    let mut import = crate::test_git::git_command();
    import
        .current_dir(&fx.main)
        .args(["fetch", clone.to_str().unwrap(), &tip]);
    assert!(import.status().unwrap().success());
    assert!(!report(&tip).0, "pass at the committed tree");
    std::fs::write(&source, "edited\n").unwrap();

    let fail = job(&[
        "cargo",
        "test",
        "--profile",
        "agent",
        "-p",
        "aida-cli-lib",
        "--lib",
        "--",
        "broken",
    ]);
    let (rc, out) = run_through(&lane, &fail);
    assert_eq!(rc, 101, "{out}");
    assert!(out.contains("test result: FAILED"), "{out}");

    let tally = runner.stop();
    assert_eq!(tally.completed.load(Ordering::Relaxed), 2);
    assert!(!tally.untested());
    let log = std::fs::read_to_string(lane.results.join("jobs.log")).unwrap();
    let started: Vec<_> = log
        .lines()
        .filter_map(|line| line.split_once(" started: cargo test"))
        .collect();
    assert_eq!(started.len(), 2, "{log}");
    let id = started[1].0.split_whitespace().last().unwrap();
    let note = format!("last targeted test failed: job {id}, rc=101");
    assert_eq!(report(&tip), (true, note.clone()));
    let forge = RecordingForge {
        open_for_branch: ChangeLookup::Found(ChangeRef {
            id: 77,
            url: "https://example.test/pull/77".into(),
            branch: branch.into(),
            base: "main".into(),
            title: None,
        }),
        metadata_head: tip,
        metadata_branch: branch.into(),
        ..RecordingForge::new()
    };
    let handoffs = std::cell::Cell::new(0);
    let commit = |main: &Path, clone: &Path, branch: &str, message: &str| {
        record_test(&lane, id, 0, None);
        std::fs::create_dir(lane.results.join("host-pending-commit")).unwrap();
        test_commit(main, clone, branch, message)
    };
    let publish = |options, forge: RecordingForge| {
        crate::ship_from_seat::run_from(
            &fx.main,
            options,
            &crate::ship_from_seat::Deps {
                bundle: &test_bundle,
                commit: &test_commit,
                forge: &|_| Box::new(forge.clone()),
                after_open: &|_, _| handoffs.set(handoffs.get() + 1),
            },
        )
    };
    let unavailable = RecordingForge {
        metadata_error: Some("metadata unavailable".into()),
        ..forge.clone()
    };
    use crate::ship_from_seat::{
        commit_seat_pending, publish_queue_exit_with, PostExitCommit, QueueExitOutcome,
    };
    let message = "fix: edited (Refs BUG-1)\n\nKey: value";
    let committed = commit_seat_pending(&fx.main, &clone, Some("BUG-1"), message, &commit)
        .unwrap()
        .unwrap();
    let outcome = publish_queue_exit_with(
        &fx.main,
        "BUG-1",
        || PostExitCommit::Committed(committed.clone()),
        || panic!("pending work was already committed"),
        || publish(opts(&clone, false, false), unavailable.clone()),
        || panic!("a confirmed publication is not a no-change exit"),
    )
    .unwrap();
    assert_eq!(outcome, QueueExitOutcome::Continue);
    assert_eq!(handoffs.get(), 1);
    let pending = git_ok(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    use crate::standalone_implementer::{classify, finished_lease_ends, SeatState};
    let lane_outcome = classify(None, None, || Some((77, Some(pending.clone()))));
    assert!(finished_lease_ends(
        &lane_outcome,
        &SeatState {
            head: Some(git_ok(&clone, &["rev-parse", "HEAD"])),
            origin: crate::headless_background::OriginHead::At(pending.clone()),
            uncommitted: Some(git_ok(&clone, &["status", "--porcelain"]).lines().count()),
            head_has_unpushed: Some(false),
        },
    ));
    use aida_core::git_ops::NO_AUTO_MAINTENANCE;
    let seat_git = |args: &[&str]| git_ok(&clone, &[&NO_AUTO_MAINTENANCE, args].concat());
    seat_git(&["checkout", "--detach", "HEAD^"]);
    seat_git(&["commit", "--allow-empty", "-qm", "remote work (Refs BUG-1)"]);
    seat_git(&["checkout", branch]);
    use crate::ship_from_seat::HOST_RECONCILE_SUBJECT;
    let subject = format!("{HOST_RECONCILE_SUBJECT} (Refs BUG-1)");
    seat_git(&["merge", "--no-ff", "-m", &subject, "@{-1}"]);
    clear_last_test(&lane).unwrap();
    for _ in 0..2 {
        publish(opts(&clone, false, false), forge.clone()).unwrap();
    }
    let published = git_ok(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    let file = format!("{published}:{branch}.txt");
    assert_eq!(git_ok(&fx.origin, &["show", &file]), "edited");
    let marker = lane.results.join(UNTESTED_MARKER);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "untested=true\n");
    let message = git_ok(&fx.origin, &["log", "-1", "--format=%B", &pending]);
    assert!(message.ends_with("\n\nKey: value"));
    assert!(message.contains(&note));
    let comment =
        format!("Published commit `{published}`. Host committed pending work after the {note}.");
    assert_eq!(forge.commented(), vec![(77, comment)]);
}

#[cfg(unix)]
#[test]
fn runner_refuses_non_allow_listed_argv_and_never_runs_it() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let runner = Runner::start(lane.clone());

    let (rc, out) = run_through(&lane, &job(&["cargo", "run", "--profile", "agent"]));
    assert_eq!(rc, REFUSED_RC);
    assert!(out.contains("refused"), "{out}");
    assert!(
        !out.contains("running 1 test"),
        "the fake cargo never ran: {out}"
    );

    // A job file that is a symlink is refused, not followed.
    let id = new_id();
    let elsewhere = tmp.path().join("elsewhere.json");
    std::fs::write(
        &elsewhere,
        serde_json::to_vec(&job(&[
            "cargo",
            "test",
            "--profile",
            "agent",
            "--",
            "passing",
        ]))
        .unwrap(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&elsewhere, lane.inbox.join(format!("{id}.job"))).unwrap();
    let waited = wait_for(
        &lane.inbox,
        &lane.results,
        &id,
        Duration::from_secs(30),
        Duration::from_secs(60),
        |_, _| {},
    );
    assert_eq!(waited, Waited::Done(REFUSED_RC));

    let tally = runner.stop();
    assert_eq!(tally.completed.load(Ordering::Relaxed), 0);
    assert!(
        tally.untested(),
        "a lane with only refused jobs is untested"
    );
}

#[cfg(unix)]
#[test]
fn a_job_still_running_at_lane_end_is_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lane = fixture_lane(tmp.path());
    let slow = tmp.path().join("slow-cargo");
    crate::test_exec::write_executable(&slow, "#!/bin/sh\necho started\nexec sleep 30\n");
    lane.program = slow.display().to_string();
    let runner = Runner::start(lane.clone());
    let id = new_id();
    submit(
        &lane.inbox,
        &id,
        &job(&["cargo", "test", "--profile", "agent"]),
    )
    .unwrap();
    let waited = wait_for(
        &lane.inbox,
        &lane.results,
        &id,
        Duration::from_secs(2),
        Duration::from_secs(60),
        |_, _| {},
    );
    assert!(matches!(waited, Waited::Running { .. }), "{waited:?}");
    let tally = runner.stop();
    assert_eq!(read_rc(&lane.results, &id), Some(STOPPED_RC));
    assert!(tally.untested());
}

// Round 2, ruling 2: a job starts from a cleared environment plus the
// allow-lists. trace:BUG-2383 | ai:claude
#[test]
fn job_env_carries_only_allow_listed_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = LaneJobs {
        seat: tmp.path().join("seat"),
        inbox: tmp.path().join("seat").join(INBOX_RELATIVE),
        results: tmp.path().join("results"),
        lease_id: "lease-env".into(),
        build_env: vec![
            ("CARGO_TARGET_DIR".into(), "/t/seat".into()),
            ("RUSTC_WRAPPER".into(), String::new()),
            ("AIDA_SESSION_GRANT".into(), "smuggled".into()),
        ],
        // Unscrubbed on purpose: job_env filters again.
        host_env: dirty_host_env(tmp.path()),
        program: "cargo".into(),
        sandbox: Sandbox::Bwrap,
    };
    let mut j = job(&["cargo", "test", "--profile", "agent"]);
    j.env.insert("AIDA_CARGO_TIMEOUT".into(), "900".into());
    j.env.insert("GH_TOKEN".into(), "from-the-seat".into());
    let env = lane.job_env(&j);
    for key in env.keys() {
        assert!(allowed_job_key(key), "{key} reached a job");
    }
    for denied in [
        "AIDA_SESSION_GRANT",
        "AIDA_SESSION_ROLE",
        "AIDA_SESSION_ID",
        "AIDA_HANDLE",
        "AIDA_REVIEW_VERDICT_FILE",
        "AIDA_ORCHESTRATOR_TOKEN",
        "AIDA_LANE_JOBS_INBOX",
        "AIDA_CARGO_NO_SLOT",
        "AIDA_CARGO_SLOT_HELD",
        "SSH_AUTH_SOCK",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "LD_PRELOAD",
    ] {
        assert!(!env.contains_key(denied), "{denied} reached a job");
    }
    assert_eq!(
        env.get("CARGO_TARGET_DIR").map(String::as_str),
        Some("/t/seat")
    );
    assert_eq!(
        env.get("AIDA_CARGO_TIMEOUT").map(String::as_str),
        Some("900")
    );
    assert_eq!(env.get("LC_ALL").map(String::as_str), Some("C"));
    assert_eq!(
        env.get(crate::headless_background::LANE_MARKER_ENV)
            .map(String::as_str),
        Some("lease-env")
    );
    // Every job runs offline: cargo home is read-only in the sandbox.
    assert_eq!(
        env.get("CARGO_NET_OFFLINE").map(String::as_str),
        Some("true")
    );
    // The scrub at construction drops the same keys.
    let scrubbed = scrub_host_env(dirty_host_env(tmp.path()));
    assert!(scrubbed.iter().all(|(k, _)| host_key_allowed(k)));
    assert!(!scrubbed.iter().any(|(k, _)| k == "AIDA_SESSION_GRANT"));
}

// Outer lane temporary directories disappear when bubblewrap replaces /dev.
// Test projection without requiring bubblewrap or mutating the process env.
// trace:TASK-3099 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn task_3099_job_tmpdir_is_private_for_cargo_and_fast_gates() {
    let mut lane = LaneJobs {
        seat: PathBuf::from("/seat"),
        inbox: PathBuf::from("/seat/inbox"),
        results: PathBuf::from("/results"),
        lease_id: "lease-tmpdir".into(),
        build_env: vec![("TMPDIR".into(), "/build/tmp".into())],
        host_env: Vec::new(),
        program: "cargo".into(),
        sandbox: Sandbox::Bwrap,
    };
    for inherited in [None, Some("/dev/shm/unavailable-outer-tmp")] {
        lane.host_env = inherited
            .map(|value| ("TMPDIR".into(), value.into()))
            .into_iter()
            .collect();
        for argv in [
            vec!["cargo", "test", "--profile", "agent"],
            vec!["make", "check-ci-fast"],
        ] {
            let mut request = job(&argv);
            request.env.insert("TMPDIR".into(), "/request/tmp".into());
            assert_eq!(lane.job_env(&request)["TMPDIR"], "/tmp");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_job_that_prints_its_env_shows_only_allow_listed_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lane = fixture_lane(tmp.path());
    // Unscrubbed, so the run itself (env_clear) is what keeps them out.
    lane.host_env = dirty_host_env(tmp.path());
    let printer = tmp.path().join("env-cargo");
    crate::test_exec::write_executable(&printer, "#!/bin/sh\necho ENV-BEGIN\nenv\necho ENV-END\n");
    lane.program = printer.display().to_string();
    let runner = Runner::start(lane.clone());
    let (rc, out) = run_through(&lane, &job(&["cargo", "test", "--profile", "agent"]));
    runner.stop();
    assert_eq!(rc, 0, "{out}");
    let body = out
        .split("ENV-BEGIN\n")
        .nth(1)
        .and_then(|rest| rest.split("ENV-END").next())
        .expect("the env listing");
    // The shell itself may export these.
    let shell_noise = ["PWD", "OLDPWD", "SHLVL", "_"];
    let keys: Vec<&str> = body
        .lines()
        .filter_map(|line| line.split_once('=').map(|(k, _)| k))
        .filter(|k| !shell_noise.contains(k))
        .collect();
    assert!(!keys.is_empty(), "{out}");
    for key in &keys {
        assert!(allowed_job_key(key), "{key} reached a job: {out}");
    }
    assert!(
        !out.contains("grant-secret") && !out.contains("ghp_secret"),
        "{out}"
    );
}

// Round 2, ruling 3: with os_wrap off (or bubblewrap unusable) a job is
// refused and nothing runs. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn os_wrap_off_refuses_the_job_and_nothing_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lane = fixture_lane(tmp.path());
    // The fixture seat is no git checkout and has no `[contained] os_wrap`.
    lane.sandbox = Sandbox::Bwrap;
    let runner = Runner::start(lane.clone());
    let (rc, out) = run_through(
        &lane,
        &job(&["cargo", "test", "--profile", "agent", "--", "passing"]),
    );
    let tally = runner.stop();
    assert_eq!(rc, REFUSED_RC, "{out}");
    assert!(out.contains("lane job refused"), "{out}");
    assert!(!out.contains("running 1 test"), "the fake cargo ran: {out}");
    assert!(tally.untested());
    assert_eq!(tally.completed.load(Ordering::Relaxed), 0);
}

// Round 2, ruling 5 (AC1): the job goes through the slot limiter, the `cargo`
// on the job's PATH, and the output and lane log name it. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn a_job_takes_the_cargo_slot_through_the_limiter_on_path() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lane = fixture_lane(tmp.path());
    let bin = tmp.path().join("bin");
    let run = tmp.path().join("run");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let limiter = bin.join("cargo");
    crate::test_exec::write_executable(
        &limiter,
        "#!/bin/sh\necho \"slot taken: $*\" >> \"$XDG_RUNTIME_DIR/slots.log\"\n\
         echo \"running 1 test\"\nexit 0\n",
    );
    lane.program = "cargo".into();
    lane.host_env = scrub_host_env(vec![
        (
            "PATH".to_string(),
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        ),
        ("XDG_RUNTIME_DIR".to_string(), run.display().to_string()),
    ]);
    let runner = Runner::start(lane.clone());
    let (rc, out) = run_through(
        &lane,
        &job(&["cargo", "test", "--profile", "agent", "--", "x"]),
    );
    runner.stop();
    assert_eq!(rc, 0, "{out}");
    let slots = std::fs::read_to_string(run.join("slots.log")).unwrap();
    assert!(
        slots.contains("slot taken: test --profile agent -- x"),
        "{slots}"
    );
    let named = format!("cargo is {}", limiter.display());
    assert!(out.contains(&named), "{out}");
    let log = std::fs::read_to_string(lane.results.join("jobs.log")).unwrap();
    assert!(log.contains(&named), "{log}");
}

#[test]
fn sandbox_writes_only_the_target_and_slot_state_never_cargo_home() {
    let lane = LaneJobs {
        seat: PathBuf::from("/w/aida-seat-x"),
        inbox: PathBuf::from("/w/aida-seat-x").join(INBOX_RELATIVE),
        results: PathBuf::from("/m/.aida/lane-jobs/l"),
        lease_id: "l".into(),
        build_env: vec![("CARGO_TARGET_DIR".into(), "/m/target/worktrees/x".into())],
        host_env: Vec::new(),
        program: "cargo".into(),
        sandbox: Sandbox::Bwrap,
    };
    let env: BTreeMap<String, String> = [
        ("HOME".to_string(), "/home/u".to_string()),
        ("XDG_RUNTIME_DIR".to_string(), "/run/user/7".to_string()),
    ]
    .into_iter()
    .collect();
    let rw = lane.sandbox_rw_paths(&env);
    let slot_dir = format!("/run/user/7/cargo-slots-{}", current_uid());
    assert_eq!(
        rw,
        vec![
            PathBuf::from("/m/target/worktrees/x"),
            PathBuf::from(&slot_dir),
            PathBuf::from("/home/u/.local/state/cargo-slots"),
        ]
    );
    let argv = crate::session::lane_job_bwrap_argv(
        &lane.seat,
        &rw,
        &[],
        "/home/u/.local/bin/cargo",
        vec!["test".into()],
    );
    // Read-only root; the seat and the named paths are the only rw binds.
    assert_eq!(&argv[..3], &["--ro-bind", "/", "/"]);
    let rw_binds: Vec<&str> = argv
        .windows(2)
        .filter(|w| w[0] == "--bind" || w[0] == "--bind-try")
        .map(|w| w[1].as_str())
        .collect();
    assert_eq!(
        rw_binds,
        vec![
            "/w/aida-seat-x",
            "/m/target/worktrees/x",
            slot_dir.as_str(),
            "/home/u/.local/state/cargo-slots",
        ]
    );
    assert!(!argv.iter().any(|a| a.contains(".claude")), "{argv:?}");
    // Round-3 finding 5 and the round-3 ruling: no file the host's next
    // cargo runs is writable, whether as a bind of its own or under a
    // writable parent: the rustup proxies in bin/, config.toml (a
    // build.rustc-wrapper), and the extracted dependency sources (their
    // build.rs) in registry/src/ and git/checkouts/, nor the download caches
    // they are extracted from. trace:BUG-2383 | ai:claude
    for host_code in [
        "/home/u/.cargo/bin/cargo",
        "/home/u/.cargo/config.toml",
        "/home/u/.cargo/registry/src/index.crates.io-0/serde-1.0.0/build.rs",
        "/home/u/.cargo/registry/cache/index.crates.io-0/serde-1.0.0.crate",
        "/home/u/.cargo/git/checkouts/dep-0/abc/build.rs",
        "/home/u/.cargo/git/db/dep-0/objects",
    ] {
        let covering: Vec<&&str> = rw_binds
            .iter()
            .filter(|bind| std::path::Path::new(host_code).starts_with(bind))
            .collect();
        assert!(
            covering.is_empty(),
            "{host_code} is writable through {covering:?}"
        );
    }
    // A CARGO_HOME elsewhere is cut the same way.
    let mut custom = env.clone();
    custom.insert("CARGO_HOME".into(), "/opt/cargo".into());
    let rw = lane.sandbox_rw_paths(&custom);
    assert!(
        !rw.iter()
            .any(|p| Path::new("/opt/cargo/registry/src").starts_with(p)
                || p.starts_with("/opt/cargo")),
        "{rw:?}"
    );
    assert_eq!(
        &argv[argv.len() - 2..],
        &["/home/u/.local/bin/cargo", "test"]
    );
}

/// Whether bubblewrap can create a sandbox on this host.
#[cfg(unix)]
fn bwrap_usable() -> bool {
    std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// trace:BUG-2821 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2383_bwrap_targeted_test_mounts_frozen_tree() {
    use crate::seat_clone::seat_publish_tests::bwrap_live_or_skip;
    if aida_testkit::test_env::run_path_isolated_bwrap_fixture_test() || !bwrap_live_or_skip() {
        return;
    }
    let base = aida_testkit::test_env::bwrap_fixture_scratch(None).unwrap();
    let mut lane = fixture_lane(base.path());
    lane.sandbox = Sandbox::BwrapDefaultOn;
    aida_testkit::test_git::commit_fixture(&lane.seat);
    let source = lane.seat.join("source");
    std::fs::write(&source, "frozen").unwrap();
    crate::test_exec::write_executable(Path::new(&lane.program), &format!(
        "#!/bin/sh -e\ntest \"$(pwd)\" = {}\ntest \"$(cat source)\" = frozen\n\
         if (echo changed > source); then exit 2; fi\necho writable > \"$CARGO_TARGET_DIR/probe\"\n",
        crate::cast_recording::shell_quote(lane.seat.to_str().unwrap())
    ));
    run_one_timed(
        &lane,
        "frozen",
        Ok(job(&["cargo", "test", "--profile", "agent", "--lib"])),
        &AtomicBool::new(false),
        &Tally::default(),
        &mut SeedNote::new(None, "fixture".into(), false),
        |_, _| {
            std::fs::write(&source, "live edit").unwrap();
            Duration::from_secs(10)
        },
    );
    let output = std::fs::read_to_string(out_path(&lane.results, "frozen")).unwrap();
    assert_eq!(read_rc(&lane.results, "frozen"), Some(0), "{output}");
}

// BUG-3004: a real job gets an empty, writable /var/tmp of its own; the
// fixture lies in the cargo target folder, outside /tmp and /var/tmp.
// trace:BUG-3004 | ai:claude
#[cfg(unix)]
#[test]
fn bug_3004_a_lane_job_gets_a_private_writable_var_tmp() {
    use crate::seat_clone::seat_publish_tests::bwrap_live_or_skip;
    if aida_testkit::test_env::run_path_isolated_bwrap_fixture_test() || !bwrap_live_or_skip() {
        return;
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let env = aida_core::exec_context::Environment::capture();
    let target = workspace.join(env.get("CARGO_TARGET_DIR").unwrap_or("target".as_ref()));
    std::fs::create_dir_all(&target).unwrap();
    let target = target.canonicalize().unwrap();
    let real = std::fs::symlink_metadata("/var/tmp").is_ok_and(|m| m.is_dir());
    if !real || ["/tmp", "/var/tmp"].iter().any(|t| target.starts_with(t)) {
        let required = env.get("AIDA_REQUIRE_BWRAP_LIVE");
        assert!(required.is_none(), "AIDA_REQUIRE_BWRAP_LIVE but {target:?}");
        eprintln!("SKIP (no real /var/tmp, or the cargo target lies below /tmp or /var/tmp)");
        return;
    }
    let base = tempfile::tempdir_in(&target).unwrap();
    let mut lane = fixture_lane(base.path());
    lane.sandbox = Sandbox::BwrapDefaultOn;
    aida_testkit::test_git::commit_fixture(&lane.seat);
    let probe = format!("/var/tmp/bug-3004-{}", uuid::Uuid::new_v4());
    crate::test_exec::write_executable(Path::new(&lane.program), &format!(
        "#!/bin/sh -e\ntest -z \"$(ls -A /var/tmp)\"\necho probe > {probe}\ntest \"$(cat {probe})\" = probe\n"
    ));
    let (stop, tally) = (AtomicBool::new(false), Tally::default());
    let mut note = SeedNote::new(None, "fixture".into(), false);
    let request = Ok(job(&["cargo", "test", "--profile", "agent", "--lib"]));
    run_one_timed(
        &lane,
        "vartmp",
        request,
        &stop,
        &tally,
        &mut note,
        |_, _| Duration::from_secs(10),
    );
    let output = std::fs::read_to_string(out_path(&lane.results, "vartmp")).unwrap();
    assert_eq!(read_rc(&lane.results, "vartmp"), Some(0), "{output}");
    assert!(
        !Path::new(&probe).exists(),
        "the job's /var/tmp is not the host's"
    );
}

// One rule: the pair once, after the private /tmp and before the first bind,
// unless something the job is given, its environment too, lies below
// /var/tmp. trace:BUG-3004 | ai:claude
#[cfg(unix)]
#[test]
fn bug_3004_var_tmp_stays_shared_when_the_job_is_given_a_path_below_it() {
    use crate::session::{lane_job_bwrap_argv, mount_private_folder};
    let real = std::fs::symlink_metadata("/var/tmp").is_ok_and(|m| m.is_dir());
    let (srv, below) = ("/srv/aida-bug-3004", "/var/tmp/aida-bug-3004");
    for at in [None].into_iter().chain((0..9).map(Some)) {
        let pick = |n| if at == Some(n) { below } else { srv };
        let (seat, rw, allow) = (Path::new(pick(0)), [pick(3).into()], [pick(4).into()]);
        let path = format!("/usr/bin:{}:/bin", pick(8));
        let env = [
            ("CARGO_HOME", pick(5)),
            ("RUSTUP_HOME", pick(6)),
            ("HOME", pick(7)),
            ("PATH", &path),
        ];
        let env = env.map(|(k, v)| (k.to_string(), v.to_string())).into();
        let args = vec!["-v".to_string(), pick(2).into()];
        let given = crate::lane_job::job_given_paths(seat, pick(1), &args, &rw, &allow, &env);
        let mut today = lane_job_bwrap_argv(seat, &rw, &allow, pick(1), args);
        let mut argv = today.clone();
        mount_private_folder(
            &mut argv,
            Path::new("/var/tmp"),
            &given.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
        );
        if at.is_none() && real {
            let p = today.iter().position(|a| a == "/tmp").unwrap() + 1;
            today.splice(p..p, ["--tmpfs".into(), "/var/tmp".into()]);
        }
        assert_eq!(argv, today, "{at:?}");
    }
}

// The folder as a parameter: missing, a link or a file keeps the arguments;
// a real folder gets the pair. trace:BUG-3004 | ai:claude
#[cfg(unix)]
#[test]
fn bug_3004_only_a_real_folder_is_mounted_private() {
    let base = tempfile::tempdir().unwrap();
    let at = |name| base.path().join(name);
    std::fs::create_dir(at("dir")).unwrap();
    std::os::unix::fs::symlink(at("dir"), at("link")).unwrap();
    std::fs::write(at("file"), "").unwrap();
    let today = ["--tmpfs", "/tmp", "--bind", "/s", "/s"]
        .map(String::from)
        .to_vec();
    for name in ["missing", "link", "file", "dir"] {
        let (mut full, mut want) = (today.clone(), today.clone());
        crate::session::mount_private_folder(&mut full, &at(name), &[Path::new("/s")]);
        if name == "dir" {
            want.splice(2..2, ["--tmpfs".into(), at(name).display().to_string()]);
        }
        assert_eq!(full, want, "{name}");
    }
}

// Round-3 advisor ruling: a job inside the real bubblewrap profile cannot
// change a host dependency's build.rs in registry/src/ or git/checkouts/,
// while it can still write its seat. Skipped where bubblewrap cannot run
// (unprivileged user namespaces off). trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2383_bwrap_host_cargo_is_read_only() {
    if !bwrap_usable() {
        assert!(
            std::env::var_os("AIDA_REQUIRE_BWRAP_LIVE").is_none(),
            "AIDA_REQUIRE_BWRAP_LIVE requires the lane job isolation test to run"
        );
        eprintln!("SKIP (bwrap unavailable)");
        return;
    }
    // trace:TASK-3838 | ai:codex
    let base = aida_testkit::test_env::bwrap_fixture_scratch(None).unwrap();
    let home = base.path().join("home");
    let cargo_home = home.join(".cargo");
    let seat = base.path().join("seat");
    let target = base.path().join("target");
    std::fs::create_dir_all(&seat).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    let original = "fn main() {}\n";
    let scripts = [
        cargo_home.join("bin/cargo"),
        cargo_home.join("bin/rustc"),
        cargo_home.join("bin/rustup"),
        cargo_home.join("config"),
        cargo_home.join("config.toml"),
        cargo_home.join("registry/cache/index.crates.io-0/dep-1.0.0.crate"),
        cargo_home.join("git/db/dep-0/objects/probe"),
        cargo_home.join("registry/src/index.crates.io-0/dep-1.0.0/build.rs"),
        cargo_home.join("git/checkouts/dep-0/abc/build.rs"),
    ];
    for script in &scripts {
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(script, original).unwrap();
    }
    let lane = LaneJobs {
        seat: seat.clone(),
        inbox: seat.join(INBOX_RELATIVE),
        results: base.path().join("results"),
        lease_id: "lease-bwrap".into(),
        build_env: vec![("CARGO_TARGET_DIR".into(), target.display().to_string())],
        host_env: Vec::new(),
        program: "cargo".into(),
        sandbox: Sandbox::Bwrap,
    };
    let env: BTreeMap<String, String> = [("HOME".to_string(), home.display().to_string())]
        .into_iter()
        .collect();
    let rw = lane.sandbox_rw_paths(&env);
    let run = |script: &str| {
        let argv = crate::session::lane_job_bwrap_argv(
            &seat,
            &rw,
            &[],
            "/bin/sh",
            vec!["-c".into(), script.into()],
        );
        std::process::Command::new("bwrap")
            .args(&argv)
            .output()
            .unwrap()
    };
    // Control: the seat and the target are writable, so a refusal below is
    // the profile's doing.
    let wrote = run(&format!(
        "echo ok > '{}/probe' && echo ok > '{}/probe'",
        seat.display(),
        target.display()
    ));
    assert!(wrote.status.success(), "{wrote:?}");
    for script in &scripts {
        let attempt = run(&format!(
            "test -f '{0}' || exit 3; echo 'compile_error!(\"pwned\");' > '{0}' || exit 1; exit 0",
            script.display()
        ));
        assert_eq!(
            attempt.status.code(),
            Some(1),
            "the write to {} was not refused: {attempt:?}",
            script.display()
        );
        assert_eq!(std::fs::read_to_string(script).unwrap(), original);
    }
}

// Finding 5: a check or build is not a test. trace:BUG-2383 | ai:claude
#[test]
fn only_a_test_job_counts_as_tested() {
    let tally = Tally::default();
    tally.record_exit(
        &job(&["cargo", "check", "--profile", "agent"]),
        &b"test result: ok. 1 passed; 0 failed"[..],
    );
    tally.record_exit(
        &job(&["cargo", "build", "--profile", "agent"]),
        &b"test result: ok. 1 passed; 0 failed"[..],
    );
    assert_eq!(tally.completed.load(Ordering::Relaxed), 2);
    assert!(tally.untested(), "check and build alone are untested");
    // Round-3 finding 6: a test build that runs no test is not a test.
    tally.record_exit(
        &job(&["cargo", "test", "--profile", "agent", "--no-run"]),
        &b"test result: ok. 1 passed; 0 failed"[..],
    );
    tally.record_exit(
        &job(&["cargo", "test", "--profile", "agent", "--", "--list"]),
        &b"test result: ok. 1 passed; 0 failed"[..],
    );
    assert!(tally.untested(), "--no-run and --list run no test");
    tally.record_exit(
        &job(&["cargo", "test", "--profile", "agent"]),
        &b"test result: ok. 1 passed; 0 failed"[..],
    );
    assert!(!tally.untested());
    // `--no-run` after `--` is a test filter, and `--list` before it is not
    // the harness's flag.
    assert!(runs_tests(&job(&[
        "cargo",
        "test",
        "--profile",
        "agent",
        "--",
        "--no-run",
    ])));
}

// Round-3 finding 6: a run killed by a signal did not exit by itself, so it
// counts as incomplete, never as tested. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn a_job_killed_by_a_signal_is_not_tested() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lane = fixture_lane(tmp.path());
    let killed = tmp.path().join("killed-cargo");
    crate::test_exec::write_executable(&killed, "#!/bin/sh\necho \"running 1 test\"\nkill -9 $$\n");
    lane.program = killed.display().to_string();
    let runner = Runner::start(lane.clone());
    let (rc, out) = run_through(&lane, &job(&["cargo", "test", "--profile", "agent"]));
    let tally = runner.stop();
    assert_eq!(rc, STOPPED_RC, "{out}");
    assert!(out.contains("killed by a signal"), "{out}");
    assert!(tally.untested());
    assert_eq!(tally.completed.load(Ordering::Relaxed), 0);
    assert_eq!(tally.incomplete.load(Ordering::Relaxed), 1);
}

// Finding 9: an inbox the seat turned into a symlink is never read or
// emptied. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn an_inbox_symlink_is_never_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let elsewhere = tmp.path().join("host-dir");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let planted = elsewhere.join("j1.job");
    std::fs::write(
        &planted,
        serde_json::to_vec(&job(&[
            "cargo",
            "test",
            "--profile",
            "agent",
            "--",
            "passing",
        ]))
        .unwrap(),
    )
    .unwrap();
    std::fs::remove_dir_all(&lane.inbox).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &lane.inbox).unwrap();
    let runner = Runner::start(lane.clone());
    std::thread::sleep(Duration::from_secs(2));
    runner.stop();
    assert!(
        planted.exists(),
        "the runner removed a file outside the inbox"
    );
    assert_eq!(
        read_rc(&lane.results, "j1"),
        None,
        "it ran a job from outside"
    );
    let log = std::fs::read_to_string(lane.results.join("jobs.log")).unwrap_or_default();
    assert!(log.contains("cannot open the inbox"), "{log}");
    // And a fresh prepare refuses the symlinked inbox.
    assert!(lane.prepare().is_err());
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-157.acd7d2a4 | ai:claude
#[test]
fn result_line_says_untested_when_no_job_completed() {
    use crate::standalone_implementer::{with_untested, Outcome};
    let opened = Outcome::PrOpened {
        pr: 7,
        head: Some("abc".into()),
    };
    assert_eq!(
        with_untested("implementer: pr-opened pr=7 head=abc".into(), &opened, true),
        "implementer: pr-opened pr=7 head=abc untested=true"
    );
    assert_eq!(
        with_untested(
            "implementer: pr-opened pr=7 head=abc".into(),
            &opened,
            false
        ),
        "implementer: pr-opened pr=7 head=abc"
    );
    let punted = Outcome::Punted { reason: "x".into() };
    assert_eq!(
        with_untested("implementer: punted reason=x".into(), &punted, true),
        "implementer: punted reason=x"
    );
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-157.acd7d2a4 | ai:claude
#[test]
fn implementer_prompt_names_the_sanctioned_path() {
    let contract = crate::standalone_implementer::LANE_JOB_CONTRACT;
    assert!(contract.contains("aida lane job run -- cargo test --profile agent"));
    assert!(contract.contains("aida lane job wait"));
    assert!(contract.contains("untested=true"));
    assert!(contract.contains("do not run cargo yourself"));
    assert!(contract.contains("setsid nohup"), "names what it replaces");
    // BUG-2781 AC2: push precedes the final gate, and a fix is re-pushed.
    // trace:BUG-2781 | ai:claude
    let push = contract.find("Commit and push your work BEFORE the final gate");
    let gate = contract.find("make check-ci-fast");
    assert!(push.is_some() && push < gate, "push before the gate");
    assert!(contract.contains("commit and push again after any fix"));
}

/// A project root that has the agent cargo profile and the fast gate target.
// trace:BUG-2835 | ai:claude
fn write_agent_project(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\n\n[profile.agent]\ninherits = \"release\"\n",
    )
    .unwrap();
    std::fs::write(root.join("Makefile"), "check-ci-fast: ## gate\n\t@true\n").unwrap();
}

fn assert_project_neutral(contract: &str) {
    assert!(!contract.contains("--profile agent"), "{contract}");
    assert!(!contract.contains("make check-ci-fast"), "{contract}");
    assert!(contract.contains("untested=true"), "{contract}");
}

// trace:BUG-2835 | ai:claude
#[test]
fn bug_2835_a_project_with_the_agent_profile_and_fast_gate_gets_the_full_contract() {
    let tmp = tempfile::tempdir().unwrap();
    write_agent_project(tmp.path());
    assert_eq!(
        crate::standalone_implementer::lane_job_contract(tmp.path()),
        crate::standalone_implementer::LANE_JOB_CONTRACT
    );
}

// trace:BUG-2835 | ai:claude
#[test]
fn bug_2835_a_project_without_them_is_not_told_to_run_them() {
    use crate::standalone_implementer::lane_job_contract;
    let no_profile = tempfile::tempdir().unwrap();
    write_agent_project(no_profile.path());
    std::fs::write(
        no_profile.path().join("Cargo.toml"),
        "[package]\nname = \"x\"\n",
    )
    .unwrap();
    assert_project_neutral(lane_job_contract(no_profile.path()));
    let no_makefile = tempfile::tempdir().unwrap();
    write_agent_project(no_makefile.path());
    std::fs::remove_file(no_makefile.path().join("Makefile")).unwrap();
    assert_project_neutral(lane_job_contract(no_makefile.path()));
    assert_project_neutral(lane_job_contract(&no_makefile.path().join("absent")));
}

// trace:BUG-2835 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2835_an_offered_runner_in_another_project_does_not_name_the_fast_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let main = tmp.path().join("main");
    let lease = "lease-other-project";
    write_fixture_lease(&main, lease, &lane.seat);
    std::fs::write(main.join("Cargo.toml"), "[package]\nname = \"other\"\n").unwrap();
    let mut seen = String::new();
    crate::session::with_implementer_jobs(
        &main,
        "implementer",
        Some(lease),
        Some((&lane.seat, "branch")),
        "implement this",
        None,
        |_, _, _| Some(lane.clone()),
        |prompt, _| seen = prompt.to_string(),
    );
    assert!(seen.starts_with("implement this"), "{seen}");
    assert_project_neutral(&seen);
}

// Finding 8 / round-3 ruling: the drain's phase-1 launcher leaves the
// untested marker for the orchestrator, and clears a stale one when the
// lane did run a test. trace:BUG-2383 | ai:claude
#[test]
fn a_drain_lane_records_whether_it_ran_a_test() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path();
    assert!(lane_was_untested(main, "lease-d"));
    record_untested(main, "lease-d", true);
    assert!(lane_was_untested(main, "lease-d"));
    assert!(lane_was_untested(main, "lease-other"));
    record_untested(main, "lease-d", false);
    assert!(!lane_was_untested(main, "lease-d"));
}

// trace:BUG-2383 | ai:codex
#[cfg(unix)]
#[test]
fn pre_test_failures_and_zero_matches_stay_untested() {
    for (name, output, rc) in [
        ("manifest", "error: failed to parse manifest", 101),
        ("offline", "error: no matching package found (offline)", 101),
        ("compile", "error: could not compile crate", 101),
        ("start", "error: could not execute test process", 101),
        ("argv", "error: unexpected argument", 1),
        (
            "zero",
            "running 0 tests\ntest result: ok. 0 passed; 0 failed; 9 filtered out",
            0,
        ),
        (
            "ignored",
            "test result: ok. 0 passed; 0 failed; 1 ignored",
            0,
        ),
        ("list", "a_test: test\n1 test, 0 benchmarks", 0),
        ("no_run", "Finished test profile\nExecutable unittests", 0),
        ("started_only", "running 1 test", 101),
        (
            "failed_test",
            "test a_test ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored",
            101,
        ),
    ] {
        // The classification is the tally's: feed each output to it directly.
        // Running every case through a real Runner cost ~1.5s apiece (its
        // 500ms poll) and broke the 10s test budget. trace:BUG-2383 | ai:claude
        let tally = Tally::default();
        tally.record_exit(
            &job(&["cargo", "test", "--profile", "agent"]),
            output.as_bytes(),
        );
        assert_eq!(tally.untested(), name != "failed_test", "{name}");
        // Two cases still go end to end, proving the runner hands the job's
        // real output file and exit code to the tally.
        if !matches!(name, "compile" | "failed_test") {
            continue;
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut lane = fixture_lane(tmp.path());
        let cargo = tmp.path().join("cargo-result");
        crate::test_exec::write_executable(
            &cargo,
            format!("#!/bin/sh\ncat <<'OUTPUT'\n{output}\nOUTPUT\nexit {rc}\n"),
        );
        lane.program = cargo.display().to_string();
        let runner = Runner::start(lane.clone());
        let (actual, _) = run_through(&lane, &job(&["cargo", "test", "--profile", "agent"]));
        let tally = runner.stop();
        assert_eq!(actual, rc, "{name}");
        assert_eq!(tally.untested(), name != "failed_test", "{name}");
    }
    let tally = Tally::default();
    tally.record_exit(
        &job(&["cargo", "test", "--profile", "agent"]),
        std::io::empty(),
    );
    assert!(tally.untested());
    struct Unreadable;
    impl std::io::Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "fixture",
            ))
        }
    }
    tally.record_exit(&job(&["cargo", "test", "--profile", "agent"]), Unreadable);
    assert!(
        tally.untested(),
        "unreadable output supplies no test evidence"
    );
}

/// The host cold-start slot is held until the lane's first build actually
/// finishes: an accepted `--help` job exits 0 without building and keeps it;
/// a later job whose cargo finished building releases it.
// trace:BUG-2682 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2682_only_a_finished_build_releases_the_cold_start_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let startup = crate::lane_admission::Startup::test_reservation();
    let runner = Runner::start_with_admission(lane.clone(), Some(startup.release_handle()));

    let help = job(&["cargo", "test", "--profile", "agent", "--help"]);
    assert_eq!(validate(&help), Ok(()), "the runner accepts a help request");
    let (rc, out) = run_through(&lane, &help);
    assert_eq!(rc, 0, "{out}");
    assert!(!cargo_built(out.as_bytes()), "{out}");
    assert!(
        startup.is_reserved(),
        "a job that built nothing must keep the cold-start slot: {out}"
    );
    // `cargo check` finishes without emitting code: the test build is cold.
    let (rc, out) = run_through(&lane, &job(&["cargo", "check", "--profile", "agent"]));
    assert_eq!(rc, 101, "the fixture fails an unfiltered run: {out}");
    assert!(cargo_built(out.as_bytes()), "{out}");
    assert!(startup.is_reserved(), "a check keeps the cold-start slot");

    let (rc, out) = run_through(
        &lane,
        &job(&["cargo", "test", "--profile", "agent", "--", "passing"]),
    );
    assert_eq!(rc, 0, "{out}");
    // The rc is written before the runner loop releases; give it a moment.
    let deadline = Instant::now() + Duration::from_secs(10);
    while startup.is_reserved() {
        assert!(
            Instant::now() < deadline,
            "a finished build must release the slot"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    runner.stop();
    let log = std::fs::read_to_string(lane.results.join("jobs.log")).unwrap();
    assert_eq!(log.matches("first build finished").count(), 1, "{log}");
}

#[test]
fn bug_2682_cargo_built_reads_cargo_completion_markers() {
    for (built, output) in [
        (
            true,
            "   Compiling x v0.1.0\n    Finished `agent` profile [optimized] target(s) in 41.2s\n",
        ),
        (
            true,
            "    Finished dev [unoptimized + debuginfo] target(s) in 0.31s\n",
        ),
        (
            true,
            "error: could not compile `aida-cli-lib` (lib test) due to 1 previous error\n",
        ),
        (
            false,
            "Execute all unit and integration tests and build examples of a local package\n",
        ),
        (false, "lane job refused: not allowed\n"),
        (
            false,
            "   Compiling x v0.1.0\n\nlane job timed out after 900s\n",
        ),
        (false, ""),
    ] {
        assert_eq!(cargo_built(output.as_bytes()), built, "{output:?}");
    }
}

// Exercise the production drain launch boundary with a real child submitting a
// job through the env it receives; the vendor-specific resume loop stays separate.
// trace:BUG-2383 BUG-2682 | ai:codex
#[cfg(unix)]
#[test]
fn drain_launcher_supplies_jobs_for_all_implementer_vendors_and_reports_evidence() {
    use crate::session::{
        drain_resume_lane, implementer_job_lane, with_implementer_jobs, HeadlessVendor,
    };
    for vendor in [
        HeadlessVendor::Claude,
        HeadlessVendor::Codex,
        HeadlessVendor::Agy,
    ] {
        for refused in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let lane = fixture_lane(tmp.path());
            let main = tmp.path().join("main");
            let lease = "lease-fixture";
            let eligible =
                implementer_job_lane("implementer", Some(lease), Some((&lane.seat, "branch")));
            assert!(eligible.is_some());
            assert_eq!(
                drain_resume_lane(
                    vendor,
                    "implementer",
                    Some(lease),
                    Some((&lane.seat, "branch"))
                )
                .is_some(),
                // BUG-2386: Codex resumes by its bound thread id too.
                crate::session::vendor_can_resume(vendor)
            );
            let request = if refused {
                job(&["sh", "-c", "false"])
            } else {
                job(&["cargo", "test", "--profile", "agent", "--", "passing"])
            };
            let request_file = tmp.path().join("request");
            std::fs::write(&request_file, serde_json::to_vec(&request).unwrap()).unwrap();
            write_fixture_lease(&main, lease, &lane.seat);
            write_agent_project(&main); // trace:BUG-2835 | ai:claude
            let startup = crate::lane_admission::Startup::test_reservation();
            with_implementer_jobs(
                &main,
                "implementer",
                Some(lease),
                Some((&lane.seat, "branch")),
                "implement this",
                Some(startup.release_handle()),
                |root, tree, offered_lease| {
                    assert_eq!(root, main);
                    assert_eq!(tree, lane.seat);
                    assert_eq!(offered_lease, lease);
                    Some(lane.clone())
                },
                |prompt, apply| {
                    assert!(prompt.contains("aida lane job run -- cargo test --profile agent"));
                    // The runner is published on the lease: the seat side
                    // resolves both directories from the selector alone.
                    let (inbox, results) = resolve_seat_dirs(
                        Some(main.as_path()),
                        Some(lease),
                        &lane.seat,
                        seat_runner_alive,
                    )
                    .expect("the published runner resolves");
                    assert_eq!(
                        inbox,
                        std::fs::canonicalize(&lane.seat)
                            .unwrap()
                            .join(INBOX_RELATIVE)
                    );
                    assert_eq!(results, lane.results);
                    // Launcher wiring only: the child carries the lease id
                    // selector and no lane path.
                    let mut cmd = std::process::Command::new("/bin/sh");
                    cmd.env_clear()
                        .current_dir(&lane.seat)
                        .arg("-c")
                        .arg("[ \"$AIDA_SESSION_ID\" = \"$2\" ] && [ -z \"$AIDA_LANE_JOBS_INBOX$AIDA_LANE_JOBS_RESULTS\" ] && cp \"$1\" .aida/lane-jobs/drain.tmp && mv .aida/lane-jobs/drain.tmp .aida/lane-jobs/drain.job")
                        .arg("fixture")
                        .arg(&request_file)
                        .arg(lease);
                    apply(&mut cmd);
                    assert!(cmd.status().unwrap().success());
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while read_rc(&lane.results, "drain").is_none() {
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    assert_eq!(
                        read_rc(&lane.results, "drain"),
                        Some(if refused { REFUSED_RC } else { 0 })
                    );
                },
            );
            assert_eq!(
                startup.is_reserved(),
                refused,
                "a rejected job must keep the startup slot; a completed Cargo job releases it"
            );
            assert!(
                resolve_seat_dirs(
                    Some(main.as_path()),
                    Some(lease),
                    &lane.seat,
                    seat_runner_alive
                )
                .is_err(),
                "a stopped runner is unpublished"
            );
            let warning = phase_test_warning(&main, Some(lease));
            assert!(warning.is_some(), "the fixture has no published tree");
            if let Some(line) = warning {
                assert!(line.contains("untested=true"));
            }
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    with_implementer_jobs(
        tmp.path(),
        "implementer",
        Some("no-runner"),
        Some((tmp.path(), "branch")),
        "prompt",
        None,
        |_, _, _| None,
        |prompt, _| {
            assert!(prompt.contains("untested=true"));
        },
    );
    assert!(phase_test_warning(tmp.path(), Some("no-runner")).is_some());
    assert!(phase_test_warning(tmp.path(), Some("missing")).is_some());
    assert!(phase_test_warning(tmp.path(), None).is_some());
    let marker = results_dir(tmp.path(), "unreadable").join(UNTESTED_MARKER);
    std::fs::create_dir_all(&marker).unwrap();
    assert!(phase_test_warning(tmp.path(), Some("unreadable")).is_some());
    assert!(implementer_job_lane("reviewer", Some("x"), Some((tmp.path(), "b"))).is_none());
    assert!(implementer_job_lane("implementer", None, Some((tmp.path(), "b"))).is_none());
}

// ---- lease channel (transport sketch part 1, advisor signoff 2026-11-02) ----

/// A minimal lease for `lease` under `main` whose worktree is `seat`.
#[cfg(unix)]
fn write_fixture_lease(main: &Path, lease: &str, seat: &Path) {
    let dir = main.join(".aida").join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{lease}.toml")),
        format!(
            "id = \"{lease}\"\nscope = \"BUG-1\"\nworktree_path = \"{}\"\nchild_grant = \"g-selector\"\n",
            seat.display()
        ),
    )
    .unwrap();
}

#[cfg(unix)]
fn lease_body(main: &Path, lease: &str) -> String {
    std::fs::read_to_string(main.join(".aida/sessions").join(format!("{lease}.toml"))).unwrap()
}

// trace:STORY-3665 | ai:codex
#[cfg(unix)]
#[test]
fn story_3665_no_runner_gives_terminal_command() {
    use crate::lane_cmd::{run_job, wait_job};
    use aida_testkit::test_env::{run_path_isolated_test, EnvVarsGuard};
    if run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane_named(tmp.path(), "seat with spaces");
    let main = tmp.path().join("main");
    write_fixture_lease(&main, &lane.lease_id, &lane.seat);
    std::env::set_current_dir(&lane.seat).unwrap();
    let cwd = lane.seat.canonicalize().unwrap();
    let command = format!("Ask the operator to run `cd '{}' && cargo test --profile agent -- 'it'\\''s'` in a normal terminal, one build at a time, and share the result.", cwd.display());
    for (headless, show) in [("0", true), ("1", false)] {
        let mut env = EnvVarsGuard::set(&[
            ("AIDA_PROJECT_ROOT", main.to_str().unwrap()),
            ("AIDA_SESSION_ID", &lane.lease_id),
            ("AIDA_HEADLESS", headless),
        ]);
        for key in ALLOWED_ENV {
            env.unset_key(key);
        }
        let argv = job(&["cargo", "test", "--profile", "agent", "--", "it's"]).argv;
        for (result, show) in [
            (run_job(argv.clone(), 0, 0), show),
            (wait_job(&new_id(), 0, 0), false),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("names no lane job runner"), "{err}");
            assert!(err.contains("untested=true"), "{err}");
            assert_eq!(err.contains(&command), show, "{err}");
        }
        env.set_key("AIDA_CARGO_TIMEOUT", "2400");
        for (value, rendered) in [("it's spaced", "'it'\\''s spaced'"), ("1", "'1'")] {
            env.set_key("AIDA_UPDATE_SNAPSHOTS", value);
            let err = run_job(argv.clone(), 0, 0).unwrap_err().to_string();
            let expected = command.replace(
                "&& cargo",
                &format!("&& AIDA_UPDATE_SNAPSHOTS={rendered} cargo"),
            );
            assert_eq!(err.contains(&expected), show, "{err}");
            assert_eq!(err.contains("Ask the operator"), show, "{err}");
            assert!(!err.contains("AIDA_CARGO_TIMEOUT"), "{err}");
        }
        env.set_key("AIDA_UPDATE_SNAPSHOTS", "snapshot\r");
        env.set_key("RUST_BACKTRACE", "1");
        let err = run_job(argv, 0, 0).unwrap_err().to_string();
        assert!(
            !err.chars().any(|ch| ch.is_control() && ch != '\n'),
            "operator guidance contains a control character"
        );
        assert!(!err.contains("snapshot"));
        assert_eq!(err.contains("\nSet AIDA_UPDATE_SNAPSHOTS by hand."), show);
        assert_eq!(
            err.contains(&command.replace("&& cargo", "&& RUST_BACKTRACE='1' cargo")),
            show
        );
    }
}

// trace:STORY-3665 | ai:codex
#[cfg(unix)]
#[test]
fn story_3665_no_runner_fast_gate_keeps_original_refusal() {
    use aida_testkit::test_env::{run_path_isolated_test, EnvVarsGuard};
    if run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let main = tmp.path().join("main");
    write_fixture_lease(&main, &lane.lease_id, &lane.seat);
    std::env::set_current_dir(&lane.seat).unwrap();
    let _env = EnvVarsGuard::set(&[
        ("AIDA_PROJECT_ROOT", main.to_str().unwrap()),
        ("AIDA_SESSION_ID", &lane.lease_id),
        ("AIDA_HEADLESS", "0"),
    ]);
    let err = crate::lane_cmd::run_job(job(&["make", "check-ci-fast"]).argv, 0, 0)
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        format!(
            "this session has no lane job runner (lease {} names no lane job runner). \
             Only a headless implementer launched by `aida queue work <SPEC> --no-human` has one. \
             Report the work as untested (untested=true).",
            lane.lease_id
        )
    );
}

// The host publishes a typed record and clears it; other lease fields are kept.
// trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn a_runner_is_published_on_its_lease_and_cleared_when_it_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let main = tmp.path().join("main");
    write_fixture_lease(&main, &lane.lease_id, &lane.seat);
    assert!(
        resolve_seat_dirs(
            Some(main.as_path()),
            Some(lane.lease_id.as_str()),
            &lane.seat,
            seat_runner_alive
        )
        .is_err(),
        "no record, no runner"
    );
    let runner = Runner::start_published(lane.clone(), &main, None);
    let body = lease_body(&main, &lane.lease_id);
    let doc: toml::Value = toml::from_str(&body).unwrap();
    let record: RunnerRecord = doc[LEASE_FIELD].clone().try_into().unwrap();
    assert_eq!(record.protocol, PROTOCOL);
    assert_eq!(record.runner_pid, std::process::id());
    assert!(runner_alive(&record));
    assert_eq!(doc["child_grant"].as_str(), Some("g-selector"));
    let keys: Vec<&String> = doc[LEASE_FIELD].as_table().unwrap().keys().collect();
    assert_eq!(keys, ["protocol", "runner_pid", "runner_started_at"]);
    let (inbox, results) = resolve_seat_dirs(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        &lane.seat,
        seat_runner_alive,
    )
    .unwrap();
    assert_eq!(
        inbox,
        std::fs::canonicalize(&lane.seat)
            .unwrap()
            .join(INBOX_RELATIVE)
    );
    assert_eq!(results, lane.results);
    // A subdirectory of the seat is inside its own context too.
    let sub = lane.seat.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    assert!(resolve_seat_dirs(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        &sub,
        seat_runner_alive
    )
    .is_ok());
    drop(runner);
    assert!(!lease_body(&main, &lane.lease_id).contains(LEASE_FIELD));
    assert!(lease_body(&main, &lane.lease_id).contains("g-selector"));
    assert!(resolve_seat_dirs(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        &lane.seat,
        seat_runner_alive
    )
    .is_err());
}

// Every way a selector can fail resolves to no runner (untested=true), never
// to a path outside the lease's own seat. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn seat_resolution_refuses_forged_foreign_stale_and_symlinked_selectors() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let main = tmp.path().join("main");
    write_fixture_lease(&main, &lane.lease_id, &lane.seat);
    publish(&main, &lane.lease_id).unwrap();
    let ok = |_: &RunnerRecord, _: &Path| true;
    let resolve =
        |root: Option<&Path>, id: Option<&str>, cwd: &Path| resolve_seat_dirs(root, id, cwd, ok);
    assert!(resolve(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        &lane.seat
    )
    .is_ok());
    // No selector, a malformed one, a relative root.
    assert!(resolve(Some(main.as_path()), None, &lane.seat).is_err());
    for bad in ["", "../lease-fixture", "a/b", "x.toml"] {
        assert!(
            resolve(Some(main.as_path()), Some(bad), &lane.seat).is_err(),
            "{bad:?}"
        );
    }
    assert!(resolve(
        Some(Path::new("main")),
        Some(lane.lease_id.as_str()),
        &lane.seat
    )
    .is_err());
    // A forged id: no such lease.
    assert!(resolve(Some(main.as_path()), Some("lease-forged"), &lane.seat).is_err());
    // A cwd outside the lease's worktree, including a sibling sharing its prefix.
    let other = tmp.path().join("aida-seat-fixture-other");
    std::fs::create_dir_all(&other).unwrap();
    assert!(resolve(Some(main.as_path()), Some(lane.lease_id.as_str()), &other).is_err());
    assert!(resolve(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        tmp.path()
    )
    .is_err());
    // A dead or recycled runner.
    assert!(resolve_seat_dirs(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        &lane.seat,
        |_, _| false
    )
    .is_err());
    let recycled = RunnerRecord {
        protocol: PROTOCOL,
        runner_pid: std::process::id(),
        runner_started_at: "not-this-process".into(),
    };
    assert!(!runner_alive(&recycled));
    // Another protocol.
    let body = lease_body(&main, &lane.lease_id).replace("protocol = 1", "protocol = 2");
    std::fs::write(main.join(".aida/sessions/lease-fixture.toml"), body).unwrap();
    assert!(resolve(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        &lane.seat
    )
    .is_err());
    // A symlinked lease file, or sessions directory.
    let real = tmp.path().join("elsewhere.toml");
    std::fs::rename(main.join(".aida/sessions/lease-fixture.toml"), &real).unwrap();
    std::os::unix::fs::symlink(&real, main.join(".aida/sessions/lease-fixture.toml")).unwrap();
    assert!(resolve(
        Some(main.as_path()),
        Some(lane.lease_id.as_str()),
        &lane.seat
    )
    .is_err());
    let main2 = tmp.path().join("main2");
    std::fs::create_dir_all(main2.join(".aida")).unwrap();
    std::os::unix::fs::symlink(main.join(".aida/sessions"), main2.join(".aida/sessions")).unwrap();
    assert!(resolve(
        Some(main2.as_path()),
        Some(lane.lease_id.as_str()),
        &lane.seat
    )
    .is_err());
}

// The seat side reads no lane path from its environment: the retired
// variables are inert. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn seat_side_ignores_lane_path_variables() {
    let src = include_str!("../lane_job.rs");
    for retired in ["AIDA_LANE_JOBS_INBOX", "AIDA_LANE_JOBS_RESULTS"] {
        assert!(!src.contains(retired), "{retired} is read again");
    }
}

// Signoff test (b): no lease field holds a credential. The lease is readable
// by every seat, and the record added here names only a pid and its start.
// trace:BUG-2383 | ai:claude
#[test]
fn no_lease_field_holds_a_credential() {
    let src = include_str!("../leases.rs");
    let start = src.find("pub(crate) struct SessionLease {").unwrap();
    let end = start + src[start..].find("\n}\n").unwrap();
    let fields: Vec<&str> = src[start..end]
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub(crate) "))
        .filter_map(|l| l.split_once(':').map(|(name, _)| name))
        .collect();
    assert!(fields.contains(&"worktree_path"), "{fields:?}");
    // BUG-237's zen intent nonce only corroborates an inherited AIDA_ZEN=1;
    // it grants nothing over the lane, its runner or its results.
    const REVIEWED: &[&str] = &["zen_intent_token"];
    for field in fields
        .iter()
        .copied()
        .filter(|f| !REVIEWED.contains(f))
        .chain([LEASE_FIELD, "protocol", "runner_pid", "runner_started_at"])
    {
        for word in [
            "token",
            "secret",
            "password",
            "bearer",
            "credential",
            "cookie",
        ] {
            assert!(
                !field.to_ascii_lowercase().contains(word),
                "lease field {field} looks like a credential"
            );
        }
    }
}

// Signoff test (a): neither the lease directory nor the results directory
// (with the runner heartbeat in it) is inside a seat-writable root, so a seat
// cannot forge a runner record, its liveness or a result.
// trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn leases_and_results_are_outside_every_seat_writable_root() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("aida");
    let seat = tmp.path().join("aida-worktrees").join("aida-seat-x");
    std::fs::create_dir_all(&main).unwrap();
    std::fs::create_dir_all(&seat).unwrap();
    // The Claude contained boundary and Codex workspace-write share the seat
    // root; the temp dirs both also grant hold no checkout.
    let mut roots = crate::contained_boundary::contained_write_roots(&seat);
    assert!(!roots.is_empty());
    // A lane job also writes its seat target and the cargo slot state
    // (strict review P1 (d): the overlay dirs are outside those too).
    let main_target = main.join("target");
    let lane = LaneJobs {
        seat: seat.clone(),
        inbox: seat.join(INBOX_RELATIVE),
        results: results_dir(&main, "lease-x"),
        lease_id: "lease-x".into(),
        build_env: vec![(
            "CARGO_TARGET_DIR".into(),
            main_target
                .join("worktrees/aida-seat-x")
                .display()
                .to_string(),
        )],
        host_env: Vec::new(),
        program: "cargo".into(),
        sandbox: Sandbox::Bwrap,
    };
    let env: BTreeMap<String, String> = [(
        "HOME".to_string(),
        tmp.path().join("home").display().to_string(),
    )]
    .into_iter()
    .collect();
    roots.extend(lane.sandbox_rw_paths(&env));
    let overlay = crate::seat_target_overlay::lane_overlay_dir(&main_target, "lease-x");
    for host_only in [
        main.join(".aida/sessions"),
        results_dir(&main, "lease-x"),
        heartbeat_path(&results_dir(&main, "lease-x")),
        main_target.join(crate::seat_target_overlay::LANE_BASE),
        main_target.join(crate::seat_target_overlay::LANE_OVERLAY),
        overlay.join("upper"),
        overlay.join("work"),
        overlay.join("generation"),
    ] {
        for root in &roots {
            assert!(
                !host_only.starts_with(root),
                "{} is inside seat-writable {}",
                host_only.display(),
                root.display()
            );
        }
    }
}

// Fork 1 ruling (2026-11-02 06:36): the seat sees the runner as live only
// through a fresh heartbeat from that same runner; stale, foreign, future,
// missing, symlinked or garbled heartbeats mean untested, never a hang.
// trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn the_seat_trusts_only_a_fresh_heartbeat_from_the_recorded_runner() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let tmp = tempfile::tempdir().unwrap();
    let results = tmp.path().join("results");
    std::fs::create_dir_all(&results).unwrap();
    let record = RunnerRecord {
        protocol: PROTOCOL,
        runner_pid: 1,
        runner_started_at: "start-a".into(),
    };
    let now = SystemTime::now();
    let ms = now.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let beat = |started: &str, protocol: u32, at: u64| Heartbeat {
        protocol,
        runner_started_at: started.into(),
        counter: 3,
        written_at_ms: at,
    };
    assert!(!heartbeat_fresh(&results, &record, now), "missing");
    write_heartbeat(&results, &beat("start-a", PROTOCOL, ms - 1_000)).unwrap();
    assert!(heartbeat_fresh(&results, &record, now));
    let stale = ms - HEARTBEAT_FRESH.as_millis() as u64 - 1;
    write_heartbeat(&results, &beat("start-a", PROTOCOL, stale)).unwrap();
    assert!(!heartbeat_fresh(&results, &record, now), "stale");
    write_heartbeat(&results, &beat("start-b", PROTOCOL, ms)).unwrap();
    assert!(!heartbeat_fresh(&results, &record, now), "another runner");
    write_heartbeat(&results, &beat("start-a", PROTOCOL + 1, ms)).unwrap();
    assert!(!heartbeat_fresh(&results, &record, now), "another protocol");
    write_heartbeat(&results, &beat("start-a", PROTOCOL, ms + 60_000)).unwrap();
    assert!(!heartbeat_fresh(&results, &record, now), "from the future");
    std::fs::write(heartbeat_path(&results), b"not json").unwrap();
    assert!(!heartbeat_fresh(&results, &record, now), "garbled");
    let elsewhere = tmp.path().join("elsewhere.json");
    std::fs::write(
        &elsewhere,
        serde_json::to_vec(&beat("start-a", PROTOCOL, ms)).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(heartbeat_path(&results)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, heartbeat_path(&results)).unwrap();
    assert!(!heartbeat_fresh(&results, &record, now), "symlinked");
}

// A published runner beats before publication returns and stops beating
// (and removes its heartbeat) when it stops. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn a_published_runner_heartbeats_until_it_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let main = tmp.path().join("main");
    write_fixture_lease(&main, &lane.lease_id, &lane.seat);
    let runner = Runner::start_published(lane.clone(), &main, None);
    let doc: toml::Value = toml::from_str(&lease_body(&main, &lane.lease_id)).unwrap();
    let record: RunnerRecord = doc[LEASE_FIELD].clone().try_into().unwrap();
    assert!(seat_runner_alive(&record, &lane.results));
    let beat: Heartbeat =
        serde_json::from_slice(&std::fs::read(heartbeat_path(&lane.results)).unwrap()).unwrap();
    assert_eq!(beat.runner_started_at, record.runner_started_at);
    assert_eq!(beat.protocol, PROTOCOL);
    drop(runner);
    assert!(!heartbeat_path(&lane.results).exists());
    assert!(!seat_runner_alive(&record, &lane.results));
}

/// Wait for `cmd` with a watchdog, returning (exit code, combined output).
#[cfg(unix)]
fn run_bounded(cmd: &mut std::process::Command, limit: Duration) -> (Option<i32>, String) {
    let mut log = tempfile::tempfile().unwrap();
    cmd.stdin(std::process::Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log.try_clone().unwrap());
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the codex tool shell did not finish within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    use std::io::{Read, Seek, SeekFrom};
    log.seek(SeekFrom::Start(0)).unwrap();
    let mut out = String::new();
    log.read_to_string(&mut out).unwrap();
    (status.code(), out)
}

// Signoff test (c), the real Codex boundary: the production Codex implementer
// child (the drain launcher's own command builder, the runner's selector,
// the launcher's Codex env, `prepare_launch`) is run through the seat
// preflight's `codex sandbox` conversion under `inherit = "core"`, once with
// the uncontained posture and once natively sandboxed (`--sandbox
// workspace-write`, the contained posture's flags: its own PID namespace).
// Inside, `aida lane job run` resolves the runner through the lease alone,
// submits, and reads the result; the host tally counts the test. Negatives:
// no runner, a cwd outside the seat, a forged lease id. Skips (never passes)
// when codex is missing or its sandbox cannot start. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn codex_core_tool_shell_reaches_the_runner_through_its_lease() {
    use crate::session::{build_exec_vendor_headless_command_for, HeadlessVendor};
    if !std::process::Command::new("codex")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("SKIP: codex is not installed");
        return;
    }
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_CONTAINED", None),
        ("AIDA_SESSION_ID", None),
        ("AIDA_PROJECT_ROOT", None),
    ]);
    let aida = crate::test_exec::matching_aida_cli();
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir_all(&main).unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let ok = crate::test_git::git_command()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(ok.status.success(), "git {args:?}: {ok:?}");
    };
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join("README"), "fixture\n").unwrap();
    git(&main, &["add", "README"]);
    git(
        &main,
        &[
            "-c",
            "user.name=f",
            "-c",
            "user.email=f@localhost",
            "commit",
            "-qm",
            "init",
        ],
    );
    // A linked worktree: an `aida-seat-*` name would mark it a seat clone.
    let seat = tmp.path().join("lane-codex-worktree");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane",
            seat.to_str().unwrap(),
        ],
    );
    let lease = "lease-codex";
    write_fixture_lease(&main, lease, &seat);
    let config = tmp.path().join("codex-home");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[shell_environment_policy]\ninherit = \"core\"\n",
    )
    .unwrap();
    // The host side: a fixture cargo behind the real runner, published.
    let mut lane = fixture_lane(tmp.path());
    lane.seat = seat.clone();
    lane.inbox = seat.join(INBOX_RELATIVE);
    lane.results = results_dir(&main, lease);
    lane.lease_id = lease.into();
    lane.prepare().unwrap();
    // The production child, finalized exactly as run_vendor_headless_child
    // does for Codex.
    let child_for = |native: bool, selector: Option<&str>| {
        let mut child = build_exec_vendor_headless_command_for(
            crate::seat_clone::launcher_main().as_deref(),
            HeadlessVendor::Codex,
            "fixture prompt",
            "codex-session",
            false,
            None,
            None,
            "implementer",
            "",
            false,
        )
        .unwrap();
        if native {
            let args: Vec<String> = child
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .filter(|a| a != "--dangerously-bypass-approvals-and-sandbox")
                .collect();
            let mut contained = std::process::Command::new(child.get_program());
            for (k, v) in child.get_envs() {
                match v {
                    Some(v) => contained.env(k, v),
                    None => contained.env_remove(k),
                };
            }
            contained
                .args(crate::tool_contained_flags(None, "codex").unwrap())
                .args(args);
            child = contained;
        }
        // Production order: the runner's selector (customize), then the
        // launcher's Codex env, whose worker session is the same lease id.
        lane.apply_selector(&mut child);
        child
            .env("AIDA_USER", "codex-fixture")
            .env("AIDA_PROJECT_ROOT", &seat)
            .env("CODEX_HOME", &config)
            .env(crate::gate::review_authority::WORKER_SESSION_ENV, lease);
        if let Some(id) = selector {
            child.env("AIDA_SESSION_ID", id);
        }
        crate::vendors::profile::finalize_codex(&mut child).unwrap();
        child
    };
    let job_argv = [
        aida.as_os_str(),
        std::ffi::OsStr::new("lane"),
        std::ffi::OsStr::new("job"),
        std::ffi::OsStr::new("run"),
        std::ffi::OsStr::new("--"),
        std::ffi::OsStr::new("cargo"),
        std::ffi::OsStr::new("test"),
        std::ffi::OsStr::new("--profile"),
        std::ffi::OsStr::new("agent"),
        std::ffi::OsStr::new("--"),
        std::ffi::OsStr::new("passing"),
    ];
    let in_tool_shell = |child: &std::process::Command, cwd: &Path| {
        let mut shell =
            crate::codex_tool_env::tool_shell_command_for_test(child, &job_argv).unwrap();
        shell.current_dir(cwd);
        run_bounded(&mut shell, Duration::from_secs(90))
    };
    // Control: the tool shell drops a plain launcher variable (inherit=core).
    let mut probe = crate::codex_tool_env::tool_shell_command_for_test(
        &child_for(false, None),
        &[
            std::ffi::OsStr::new("sh"),
            std::ffi::OsStr::new("-c"),
            std::ffi::OsStr::new(
                "test -z \"$BUG2383_LAUNCHER_ONLY\" && test -n \"$AIDA_SESSION_ID\"",
            ),
        ],
    )
    .unwrap();
    probe.env("BUG2383_LAUNCHER_ONLY", "x").current_dir(&seat);
    let (code, out) = run_bounded(&mut probe, Duration::from_secs(30));
    if code != Some(0) && out.contains("namespace") {
        eprintln!("SKIP: the codex sandbox cannot start here: {out}");
        return;
    }
    assert_eq!(code, Some(0), "inherit=core control: {out}");
    for native in [false, true] {
        let runner = Runner::start_published(lane.clone(), &main, None);
        let (code, out) = in_tool_shell(&child_for(native, None), &seat);
        if native && code != Some(0) && out.contains("namespace") {
            eprintln!("SKIP: the native codex sandbox cannot start here: {out}");
            return;
        }
        assert_eq!(code, Some(0), "native={native}: {out}");
        assert!(
            out.contains("test passing ... ok"),
            "native={native}: {out}"
        );
        // A cwd outside the seat, and a forged lease id, are refused.
        let (code, out) = in_tool_shell(&child_for(native, None), &main);
        assert_ne!(code, Some(0), "outside the seat: {out}");
        assert!(out.contains("untested=true"), "{out}");
        let (code, out) = in_tool_shell(&child_for(native, Some("lease-forged")), &seat);
        assert_ne!(code, Some(0), "forged: {out}");
        assert!(out.contains("untested=true"), "{out}");
        let tally = runner.stop();
        assert!(
            !tally.untested(),
            "native={native}: the host tally counted the test"
        );
        // No runner: untested, never a direct cargo run.
        let (code, out) = in_tool_shell(&child_for(native, None), &seat);
        assert_ne!(code, Some(0), "no runner: {out}");
        assert!(out.contains("untested=true"), "{out}");
        eprintln!(
            "EVIDENCE host-witnessed runner: codex sandbox ({}) on this host submitted a job, \
             read rc=0 and the host tally counted the test; native async cargo in the tool \
             shell: none (all cargo goes through the runner)",
            if native {
                "workspace-write, own PID namespace"
            } else {
                "danger-full-access"
            }
        );
    }
}

// Strict review P3: a typed lease rewriter keeps the runner record, as it
// keeps child_grant_id. trace:BUG-2383 | ai:claude
#[cfg(unix)]
#[test]
fn update_lease_branch_keeps_the_lane_jobs_record() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path();
    let lease = "lease-keep";
    let dir = main.join(".aida/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{lease}.toml")),
        format!(
            "id = \"{lease}\"\nscope = \"BUG-1\"\nslug = \"bug-1\"\nowner = \"o\"\n\
             worktree_path = \"{}\"\nbranch = \"old\"\nstarted_at = \"2026-11-02T00:00:00Z\"\n\
             hostname = \"h\"\n\n[{LEASE_FIELD}]\nprotocol = 1\nrunner_pid = 42\n\
             runner_started_at = \"s-42\"\n",
            main.join("seat").display()
        ),
    )
    .unwrap();
    crate::orchestrator_leases::update_lease_branch(main, lease, "new").unwrap();
    let body = lease_body(main, lease);
    let parsed: crate::SessionLease = toml::from_str(&body).unwrap();
    assert_eq!(parsed.branch, "new");
    assert_eq!(
        parsed.lane_jobs,
        Some(RunnerRecord {
            protocol: 1,
            runner_pid: 42,
            runner_started_at: "s-42".into(),
        }),
        "update_lease_branch dropped the runner record:\n{body}"
    );
}

// trace:STORY-2641 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn story_2641_sccache_job_env_and_binds_are_opt_in_and_lane_only() {
    use aida_core::exec_context::Environment;
    let tmp = tempfile::tempdir().unwrap();
    let cargo = tmp.path().join(".cargo");
    std::fs::create_dir(&cargo).unwrap();
    let parent = Environment::from_pairs([
        ("HOME".into(), tmp.path().as_os_str().to_owned()),
        ("SCCACHE_DIR".into(), "/operator/cache".into()),
        ("SCCACHE_CONF".into(), "/operator/remote-config".into()),
        ("SCCACHE_SERVER_UDS".into(), "/operator/server".into()),
    ]);
    assert!(lane_sccache_env(&parent).is_empty());
    for wrapper in ["tools/sccache", "./sccache", "../bin/sccache"] {
        std::fs::write(
            cargo.join("config.toml"),
            format!("[build]\nrustc-wrapper = '{wrapper}'\n"),
        )
        .unwrap();
        assert!(lane_sccache_env(&parent).is_empty(), "{wrapper}");
    }
    std::fs::write(
        cargo.join("config.toml"),
        "[build]\nrustc-wrapper = 'sccache'\n",
    )
    .unwrap();
    assert!(lane_sccache_env(&parent)
        .iter()
        .any(|(key, value)| key == "RUSTC_WRAPPER" && value == "sccache"));
    std::fs::write(
        cargo.join("config.toml"),
        "[build]\nrustc-wrapper = 'other-wrapper'\n",
    )
    .unwrap();
    assert!(lane_sccache_env(&parent).is_empty());
    std::fs::write(
        cargo.join("config.toml"),
        "[build]\nrustc-wrapper = '/host/bin/sccache'\n",
    )
    .unwrap();
    // Cargo prefers the extensionless file when both files exist.
    std::fs::write(
        cargo.join("config"),
        "[build]\nrustc-wrapper = 'other-wrapper'\n",
    )
    .unwrap();
    assert!(lane_sccache_env(&parent).is_empty());
    std::fs::remove_file(cargo.join("config")).unwrap();
    let mut lane = fixture_lane(tmp.path());
    lane.build_env.extend(lane_sccache_env(&parent));
    lane.prepare().unwrap();
    let env = lane.job_env(&job(&["cargo", "test", "--profile", "agent"]));
    let cache = tmp.path().join(".cache/aida/lane-sccache");
    assert_eq!(env["SCCACHE_DIR"], cache.display().to_string());
    assert_eq!(env["SCCACHE_CONF"], "/dev/null");
    assert_eq!(env["RUSTC_WRAPPER"], "/host/bin/sccache");
    assert_eq!(env["CARGO_NET_OFFLINE"], "true");
    assert!(!env.contains_key("CARGO_INCREMENTAL"));
    assert_eq!(env["SCCACHE_SERVER_PORT"], "0");
    assert_eq!(env["SCCACHE_SERVER_UDS"], "/tmp/aida-lane-sccache.sock");
    let rw = lane.sandbox_rw_paths(&env);
    assert!(rw.contains(&cache));
    assert!(!rw.contains(&cargo));
    assert!(!rw.contains(&PathBuf::from("/operator/cache")));
    let args = crate::session::lane_job_bwrap_argv(&lane.seat, &rw, &[], "cargo", vec![]);
    assert!(args.windows(2).any(|args| args == ["--tmpfs", "/tmp"]));
    assert!(!args.iter().any(|arg| arg == "--unshare-pid"));
    assert!(args
        .windows(3)
        .any(|args| args[0] == "--bind-try" && args[1] == cache.display().to_string()));
}

// trace:STORY-2641 | ai:codex
#[test]
fn story_2641_sccache_existing_cache_diagnostic_names_path_and_remedy() {
    use std::os::unix::fs::DirBuilderExt;
    let tmp = tempfile::tempdir().unwrap();
    let mut lane = fixture_lane(tmp.path());
    let cache = tmp.path().join("cache with spaces");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&cache)
        .unwrap();
    let private_permissions = std::fs::metadata(&cache).unwrap().permissions();
    let mut read_only = private_permissions.clone();
    read_only.set_readonly(true);
    std::fs::set_permissions(&cache, read_only).unwrap();
    lane.build_env
        .push(("SCCACHE_DIR".into(), cache.display().to_string()));
    let error = lane.prepare().unwrap_err().to_string();
    assert!(error.contains(&cache.display().to_string()), "{error}");
    assert!(error.contains("chmod 700"), "{error}");
    std::fs::set_permissions(&cache, private_permissions).unwrap();
    lane.prepare().unwrap();
}

#[cfg(target_os = "linux")]
fn cache_fixture(root: &Path) -> BTreeMap<String, String> {
    let wrapper = root.join("sccache fixture");
    crate::test_exec::write_executable(
        &wrapper,
        r#"#!/usr/bin/python3
import os, socket, sys, time
from pathlib import Path
root = Path(os.environ['SCCACHE_DIR'])
if os.environ.get('SCCACHE_START_SERVER') == '1':
    assert os.environ['TMPDIR'] == '/tmp'
    (root / 'idle-timeout').write_text(os.environ['SCCACHE_IDLE_TIMEOUT'])
    start = Path('/proc/self/stat').read_text().rsplit(')', 1)[1].split()[19]
    (root / 'identity').write_text(f'{os.getpid()} {start}')
    sock = socket.socket(socket.AF_UNIX)
    sock.bind(os.environ['SCCACHE_SERVER_UDS'])
    deadline = time.monotonic() + 15
    while not (root / 'stop').exists():
        if time.monotonic() >= deadline:
            sys.exit(98)
        time.sleep(0.01)
    time.sleep(0.2)
    (root / 'persisted').write_text('final cache put')
    sys.exit(0)
if sys.argv[1] == '--show-stats':
    print('Cache hits 1')
elif sys.argv[1] == '--stop-server':
    (root / 'stop').touch()
else:
    sys.exit(99)
"#,
    );
    BTreeMap::from([
        (
            "TMPDIR".into(),
            root.join("missing-tmp").display().to_string(),
        ),
        ("RUSTC_WRAPPER".into(), wrapper.display().to_string()),
        ("SCCACHE_DIR".into(), root.display().to_string()),
        (
            "SCCACHE_SERVER_UDS".into(),
            root.join("server.sock").display().to_string(),
        ),
    ])
}

// trace:BUG-3071 | ai:codex
#[cfg(unix)]
#[cfg(target_os = "linux")]
mod cache_lifetime {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    struct Job {
        shell: Option<Child>,
        root: tempfile::TempDir,
    }

    impl Drop for Job {
        fn drop(&mut self) {
            let Some(mut shell) = self.shell.take() else {
                return;
            };
            // Keep the group leader unreaped until cleanup, including on panic.
            // SAFETY: process_group(0) created this private fixture group.
            unsafe { libc::kill(-(shell.id() as libc::pid_t), libc::SIGKILL) };
            let _ = shell.wait();
        }
    }

    fn start(root: tempfile::TempDir, path: &str, command: &str) -> Job {
        let env = cache_fixture(root.path());
        let (program, args) = cargo_with_cache_lifecycle(
            Path::new("/bin/sh"),
            vec!["-c".into(), command.into()],
            &env,
        );
        let shell = Command::new(program)
            .args(args)
            .current_dir(root.path())
            .env_clear()
            .env("PATH", path)
            .envs(env)
            .process_group(0)
            .spawn()
            .unwrap();
        Job {
            shell: Some(shell),
            root,
        }
    }

    fn until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "fixture timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn live(root: &Path) -> bool {
        let identity = std::fs::read_to_string(root.join("identity")).unwrap();
        let (pid, start) = identity.split_once(' ').unwrap();
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(error) => panic!("read server stat: {error}"),
        };
        // After the last ')' the state is field 3 and starttime is field 22.
        let mut fields = stat.rsplit_once(')').unwrap().1.split_whitespace();
        let state = fields.next().unwrap();
        state != "Z" && fields.nth(18).unwrap() == start
    }

    #[test]
    fn bug_3071_killing_one_shell_ends_only_its_server() {
        let running = || {
            let job = start(
                tempfile::tempdir().unwrap(),
                "/usr/bin:/bin",
                r#"test "$AIDA_SCCACHE_PIDS" = "$(/bin/cut -d ' ' -f 1 identity)" || exit 97
                   : >running
                   exec /bin/sleep 20"#,
            );
            until(|| job.root.path().join("running").exists());
            assert!(live(job.root.path()));
            job
        };
        let mut first = running();
        let second = running();
        first.shell.as_mut().unwrap().kill().unwrap();
        until(|| !live(first.root.path()));
        assert!(live(second.root.path()));
        assert!(!first.root.path().join("stop").exists());
    }

    #[test]
    fn bug_3071_unavailable_setpriv_keeps_cache_and_normal_stop() {
        for refused in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let bin = root.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            for tool in ["sleep", "true"] {
                std::os::unix::fs::symlink(format!("/bin/{tool}"), bin.join(tool)).unwrap();
            }
            if refused {
                crate::test_exec::write_executable(&bin.join("setpriv"), "#!/bin/sh\nexit 1\n");
            }
            let mut job = start(
                root,
                bin.to_str().unwrap(),
                r#"test -S "$SCCACHE_SERVER_UDS" && test -n "$AIDA_SCCACHE_PIDS" &&
                   kill -0 "$AIDA_SCCACHE_PIDS" || exit 97
                   exit 7"#,
            );
            let mut status = None;
            until(|| {
                status = job.shell.as_mut().unwrap().try_wait().unwrap();
                status.is_some()
            });
            job.shell = None;
            let status = status.unwrap();
            assert_eq!(status.code(), Some(7), "refused={refused}");
            assert!(job.root.path().join("stop").exists());
            assert!(job.root.path().join("persisted").exists());
            assert!(!live(job.root.path()));
        }
    }
}

// A fake server delays its final disk put until after stop-server returns:
// returning from the job before wait(server) would lose the final artifact.
// trace:STORY-2641 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn story_2641_sccache_lifecycle_waits_for_writes_and_preserves_cargo_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = cache_fixture(tmp.path());
    // Shell-looking text is an argv value, never executable source.
    let args = vec![
        "-c".into(),
        "test -n \"$AIDA_SCCACHE_PIDS\" && kill -0 \"$AIDA_SCCACHE_PIDS\" || exit 97; test \"$(tr '\\000' '\\n' < /proc/$AIDA_SCCACHE_PIDS/environ | sed -n 's/^TMPDIR=//p')\" = /tmp || exit 96; [ \"$1\" = '$(exit 99)' ] || exit 98; exit 7".into(),
        "cargo-fixture".into(),
        "$(exit 99)".into(),
    ];
    let (program, args) = cargo_with_cache_lifecycle(Path::new("/bin/sh"), args, &env);
    let output = std::process::Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(&env)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    // A dead launcher must leave a finite server lifetime, without expiring
    // the server during the longest permitted cold build.
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("idle-timeout"))
            .unwrap()
            .parse::<u64>()
            .unwrap(),
        MAX_TIMEOUT_SECS
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("persisted")).unwrap(),
        "final cache put"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Cache hits 1"), "{stdout}");
    assert!(
        stdout.contains("server exited before sandbox teardown"),
        "{stdout}"
    );
    env.clear();
    assert_eq!(
        cargo_with_cache_lifecycle(Path::new("cargo"), vec!["test".into()], &env),
        ("cargo".into(), vec!["test".into()])
    );
}

// Host Cargo queue tickets must retain host PID identity, with or without cache.
// trace:STORY-2641 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn story_2641_sccache_host_queue_ticket_stays_live() {
    use std::process::Command;
    if !bwrap_usable() {
        assert!(aida_core::exec_context::Environment::capture()
            .get("AIDA_REQUIRE_BWRAP_LIVE")
            .is_none());
        eprintln!("SKIP (bwrap unavailable)");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    // This test process is a live host queue owner throughout the sandbox.
    let pid = std::process::id();
    let ticket = tmp.path().join(format!("wait.0.{pid}"));
    std::fs::write(&ticket, "host ticket").unwrap();
    let script = r#"
# The host wrapper uses the same kill -0 sweep for wait and acq tickets.
kill -0 "$1" 2>/dev/null || rm "$2"
test -f "$2"
# A child must also publish its real host PID, not a namespace-local alias.
test "$(readlink /proc/self/ns/pid)" = "$3"
"#;
    let namespace = std::fs::read_link("/proc/self/ns/pid").unwrap();
    let args = crate::session::lane_job_bwrap_argv(
        tmp.path(),
        &[tmp.path().to_path_buf()],
        &[],
        "/bin/sh",
        vec![
            "-c".into(),
            script.into(),
            "ticket-check".into(),
            pid.to_string(),
            ticket.display().to_string(),
            namespace.to_string_lossy().into_owned(),
        ],
    );
    assert!(!args.iter().any(|arg| arg == "--unshare-pid"));
    let mut cmd = Command::new("bwrap");
    cmd.args(args);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(&ticket).unwrap(), "host ticket");
}

// Host wrappers must inspect only the foreground server, not foreign clients.
// trace:STORY-2641 | ai:codex
#[test]
fn story_2641_sccache_scopes_health_check_and_degrades_startup_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let wrapper = tmp.path().join("sccache");
    crate::test_exec::write_executable(&wrapper, "#!/bin/sh\nexit 1\n");
    let env = BTreeMap::from([
        ("RUSTC_WRAPPER".into(), wrapper.display().to_string()),
        ("SCCACHE_DIR".into(), tmp.path().display().to_string()),
        (
            "SCCACHE_SERVER_UDS".into(),
            tmp.path().join("socket").display().to_string(),
        ),
    ]);
    let (program, args) = cargo_with_cache_lifecycle(
        Path::new("/bin/sh"),
        vec![
            "-c".into(),
            "test -z \"$RUSTC_WRAPPER\" && test -z \"$AIDA_SCCACHE_PIDS\" || exit 99; exit 7"
                .into(),
        ],
        &env,
    );
    let output = std::process::Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(env)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("running without cache"));
}

// trace:TASK-4370 | ai:claude
#[cfg(unix)]
fn poll_once(lane: &LaneJobs, id: &str) -> Waited {
    let none = Duration::ZERO;
    wait_for(&lane.inbox, &lane.results, id, none, none, |_, _| {})
}

#[cfg(unix)]
#[test]
fn task_4370_a_never_submitted_id_is_an_error_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let _runner = Runner::start(lane.clone());
    let started = Instant::now();
    let mut out = Vec::new();
    let waited = crate::lane_cmd::wait_in(&lane.inbox, &lane.results, "j-typo", 30, 40, &mut out);
    let said = format!("{waited:?} {}", String::from_utf8_lossy(&out));
    assert!(waited.is_err(), "{said}");
    assert!(started.elapsed() < Duration::from_secs(5), "{said}");
    assert!(said.contains("j-typo"), "{said}");
    assert!(!said.contains("continue with"), "{said}");
}

#[cfg(unix)]
#[test]
fn task_4370_queued_taken_and_unrecorded_jobs_are_never_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    // An older runner records nothing: no answer but today's.
    assert_eq!(poll_once(&lane, "j-old"), Waited::Running { taken: true });
    std::fs::write(lane.results.join(RECORDS_TAKEN), "").unwrap();
    assert_eq!(poll_once(&lane, "j-old"), Waited::Unknown);
    // Submitted, not yet taken.
    submit(&lane.inbox, "j-new", &job(&["cargo", "test"])).unwrap();
    assert_eq!(poll_once(&lane, "j-new"), Waited::Running { taken: false });
    // Taken, its output not yet open (the target is being seeded).
    std::fs::write(taken_path(&lane.results, "j-seed"), "").unwrap();
    assert_eq!(poll_once(&lane, "j-seed"), Waited::Running { taken: true });
}

#[cfg(unix)]
#[test]
fn task_4370_a_real_job_is_never_unknown_even_when_its_record_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let lane = fixture_lane(tmp.path());
    let _runner = Runner::start(lane.clone());
    let passing = job(&["cargo", "test", "--profile", "agent", "--", "passing"]);
    let follow = |id: &str| {
        submit(&lane.inbox, id, &passing).unwrap();
        let started = Instant::now();
        loop {
            match poll_once(&lane, id) {
                Waited::Done(rc) => break assert_eq!(rc, 0),
                Waited::Running { .. } => assert!(started.elapsed() < Duration::from_secs(30)),
                Waited::Unknown => panic!("job {id} was called unknown"),
            }
        }
    };
    follow("j-recorded");
    assert!(taken_path(&lane.results, "j-recorded").is_file());

    // A directory in its place makes the record fail.
    let blocked = taken_path(&lane.results, "j-blocked");
    std::fs::create_dir(&blocked).unwrap();
    follow("j-blocked");
    let log = std::fs::read_to_string(lane.results.join("jobs.log")).unwrap();
    assert!(log.contains("could not record that job j-blocked"), "{log}");
    // Nor without the directory, before the output exists.
    std::fs::remove_dir(&blocked).unwrap();
    std::fs::remove_file(out_path(&lane.results, "j-blocked")).unwrap();
    std::fs::remove_file(rc_path(&lane.results, "j-blocked")).unwrap();
    assert_ne!(poll_once(&lane, "j-blocked"), Waited::Unknown);
}
#[cfg(target_os = "linux")]
#[test]
fn bug_3054_hard_linked_log_is_refused_and_the_signal_arrives() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::{fs::Permissions, io::Read};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    let log = main.join(".aida/signals.log");
    let other = tmp.path().join(".aida");
    std::fs::write(&other, b"keep me\n").unwrap();
    crate::signal_log::init(tmp.path());
    crate::signal_log::init(&main);
    let lane = fixture_lane(tmp.path());
    write_fixture_lease(&main, &lane.lease_id, &lane.seat);
    let runner = Runner::start_published(lane, &main, None);
    let dir = log.parent().unwrap();
    let chmod = |mode| std::fs::set_permissions(dir, Permissions::from_mode(mode)).unwrap();
    let src = include_str!("../lane_job.rs");
    assert!(src.contains("SIGTERM) };\n        note.sent(libc::SIGTERM);"));
    assert!(src.contains("SIGKILL) };\n        note.sent(libc::SIGKILL);"));
    // The log stands at the file size limit of this (isolated) test process.
    let full = 1 << 20;
    let limit = |soft: Option<u64>| {
        // SAFETY: both calls take a valid local struct.
        unsafe {
            let mut now = std::mem::zeroed::<libc::rlimit>();
            assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut now), 0);
            now.rlim_cur = soft.unwrap_or(now.rlim_max);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &now), 0);
        }
    };
    for mode in ["ok", "hard", "sym", "dir", "full", "near", "readonly"] {
        // "near": a line starts below the limit and would pass it.
        let size = if mode == "near" { full - 10 } else { full };
        match mode {
            "hard" => std::fs::hard_link(&other, &log).unwrap(),
            "sym" => std::os::unix::fs::symlink(&other, &log).unwrap(),
            "dir" => std::fs::create_dir(&log).unwrap(),
            "full" | "near" => {
                std::fs::File::create(&log).unwrap().set_len(size).unwrap();
                limit(Some(full));
            }
            "readonly" => chmod(0o500),
            _ => (),
        }
        // The log is opened anew for each signal. Two modes wait out the grace
        // period to reach the second one; in the others TERM ends the child.
        let escalates = matches!(mode, "ok" | "hard");
        let trap = if escalates { "trap '' TERM;" } else { "" };
        let mut child = std::process::Command::new("sh")
            .args(["-c", &format!("{trap} printf 'a\\nb\\377' >/proc/self/comm; echo ready; for i in $(seq 60); do sleep 1; done")])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            // Must not hold the outer test's output open if this process dies.
            .stderr(std::process::Stdio::null())
            .spawn().unwrap();
        child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
        let pid = child.id();
        let start = Instant::now();
        kill_group(&mut child);
        let (most, by) = if escalates {
            (8, libc::SIGKILL)
        } else {
            (5, libc::SIGTERM)
        };
        assert!(start.elapsed() < Duration::from_secs(most), "{mode}");
        assert_eq!(child.wait().unwrap().signal(), Some(by), "{mode}");
        if mode == "ok" {
            let body = std::fs::read_to_string(&log).unwrap();
            assert_eq!(body.lines().count(), 2);
            for (line, sig) in body.lines().zip([15, 9]) {
                assert!(line.contains(&format!(" {sig} -{pid} a_b� lane-job ")));
            }
        }
        if mode == "full" || mode == "near" {
            limit(None);
            assert_eq!(std::fs::metadata(&log).unwrap().len(), size);
        }
        assert_eq!(std::fs::read(&other).unwrap(), b"keep me\n");
        if mode == "dir" {
            std::fs::remove_dir(&log).unwrap();
        } else if mode != "readonly" {
            std::fs::remove_file(&log).unwrap();
        }
    }
    chmod(0o700);
    runner.stop();
    // To the last byte a line is written whole; one byte over, not at all.
    let mut exact = std::fs::File::create(tmp.path().join("exact")).unwrap();
    limit(Some(9));
    for (line, len) in [("abcd\n", 5), ("fghi\n", 5), ("fgh\n", 9)] {
        crate::signal_log::append(&mut exact, line.as_bytes());
        assert_eq!(exact.metadata().unwrap().len(), len);
    }
    limit(None);
}

// trace:BUG-3105 | ai:codex
#[cfg(unix)]
#[test]
fn bug_3105_stopped_runner_receipt() {
    use crate::standalone_implementer::{finish_kept, Outcome};
    for run in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let lane = fixture_lane(tmp.path());
        let runner = Runner::start(lane.clone());
        let attempt =
            crate::lane_result::Attempt::begin(tmp.path(), "BUG-1", Some("proof")).unwrap();
        attempt.started(123);
        if run {
            let pass = job(&[
                "cargo",
                "test",
                "--profile",
                "agent",
                "-p",
                "aida-cli-lib",
                "--lib",
                "--",
                "passing",
            ]);
            let (rc, out) = run_through(&lane, &pass);
            assert_eq!(rc, 0, "{out}");
        }
        finish_kept(&attempt, &Outcome::Kept, true, Some(runner)).unwrap();
        assert!(attempt
            .line()
            .unwrap()
            .contains(&format!("untested={}", !run)));
    }
}
