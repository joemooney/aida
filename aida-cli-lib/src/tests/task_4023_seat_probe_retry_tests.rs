// trace:TASK-4023 | ai:codex
#[test]
fn task_2053_bwrap_task_4023_seat_probe_retries() {
    if aida_testkit::test_env::run_path_isolated_bwrap_fixture_test() || !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee004023";
    let clone = seat(&fx, "retry", id);
    let path = bwrap_shim_path(&fx, "");
    let real = crate::agent_registry_root::find_executable_on_path("bwrap").unwrap();
    crate::test_exec::write_executable(
        &fx.root.join("bwrap-shim/bwrap"),
        format!(
            r#"#!/usr/bin/python3
import hashlib, os, pathlib, sys
args = sys.argv[1:]
i = args.index('--') + 1
root = pathlib.Path({:?})
marker = root / hashlib.sha256(os.fsencode(repr(args[i:]))).hexdigest()
op = args[i+3] if args[i:i+2] == ['sh', '-c'] and len(args) > i+3 else args[i+1]
with (root / "attempts").open("a") as log:
    print("--verify" if args[i:i+3] == ["git", "rev-parse", "--verify"] else op, file=log)
exhaust = (root / "always").exists() and op in ("aida-seat-unpushed", "dispatch")
cleanup = (root / "cleanup").exists()
if (root / "slow-coverage").exists():
    if op == "aida-remote-missing":
        args[i:i] = ['sh', '-c', 'sleep 20; exec "$@"', 'delay']
elif marker.exists() and not exhaust:
    marker.unlink()
    if cleanup and op == "aida-seat-unpushed":
        args[i:i] = ['sh', '-c', 'sleep 6; exec "$@"', 'delay']
elif exhaust or not cleanup or op in ("aida-seat-unpushed", "aida-remote-missing", "aida-seat-checkpoints"):
    (root / "always" if exhaust else marker).open("ab").write(b"x")
    args[i:i] = ['sh', '-c', 'sleep 20; exec "$@"', 'delay']
os.execv({:?}, [{:?}, *args])
"#,
            fx.root, real, real,
        ),
    );
    let _env =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    let attempts = fx.root.join("attempts");
    let take_attempts = || std::fs::read_to_string(&attempts).unwrap();
    let count_attempts = |operation| {
        take_attempts()
            .lines()
            .filter(|op| *op == operation)
            .count()
    };
    SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(2)));
    assert!(!head_has_unpushed_commits(&fx.main, &clone).unwrap());
    assert_eq!(count_attempts("rev-list"), 2);
    dispatch_snapshot(&fx.main, &clone).unwrap();
    assert_eq!(count_attempts("dispatch"), 2);
    let merge_head = clone.join(".git/MERGE_HEAD");
    std::fs::write(&merge_head, git_ok(&clone, &["rev-parse", "HEAD"])).unwrap();
    let error = commit_pending(&fx.main, &clone, "feat", "test").unwrap_err();
    assert!(format!("{error:#}").contains("no matching host repair journal"));
    assert_eq!(count_attempts("merge-state"), 2);
    assert_eq!(count_attempts("--verify"), 2);
    std::fs::remove_file(merge_head).unwrap();
    let commit = || {
        let pending = commit_pending(&fx.main, &clone, "feat", "test").unwrap();
        assert!(pending.is_none());
        crate::ship_from_seat::PostExitCommit::Clean
    };
    seat_commit(&clone, "committed.txt");
    let outcome = crate::ship_from_seat::publish_queue_exit_with(
        &fx.main,
        "TASK-2053",
        commit,
        || probe(&fx.main, &clone),
        || std::fs::write(fx.root.join("published"), "").map_err(Into::into),
        || unreachable!(),
    )
    .unwrap();
    assert_eq!(outcome, crate::ship_from_seat::QueueExitOutcome::Continue);
    assert!(fx.root.join("published").exists());
    assert_eq!(count_attempts("aida-seat-unpushed"), 2);
    git_ok(&clone, &["reset", "--hard", "HEAD^"]);
    assert!(!has_pending_merge(&fx.main, &clone).unwrap());
    assert_eq!(count_attempts("pending-merge"), 2);
    assert!(!has_commits_beyond_base(&fx.main, &clone).unwrap());
    assert_eq!(count_attempts("rev-list"), 4);
    assert_eq!(origin_missing_commits(&fx.main, &clone, "feat").unwrap(), 0);
    assert_eq!(count_attempts("aida-remote-missing"), 2);
    // A real count taking more than half the 30-second GC scan still fits.
    let slow_coverage = fx.root.join("slow-coverage");
    std::fs::write(&slow_coverage, "").unwrap();
    SEAT_PROBE_TEST_BUDGET.set(None);
    assert_eq!(origin_missing_commits(&fx.main, &clone, "feat").unwrap(), 0);
    assert_eq!(count_attempts("aida-remote-missing"), 3);
    SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(2)));
    std::fs::remove_file(slow_coverage).unwrap();
    let mut gate = crate::lane_fast_gate::reserve(&fx.main, "feat").unwrap();
    assert_eq!(gate.reconcile_branch(&clone).unwrap(), "feat");
    assert_eq!(count_attempts("aida-seat-unpushed"), 4);
    assert!(crate::lane_fast_gate::snapshot(&fx.main, &clone, "feat").is_ok());
    assert_eq!(count_attempts("aida-seat-unpushed"), 6);
    std::fs::write(fx.root.join("always"), "").unwrap();
    let error = gate.reconcile_branch(&clone).unwrap_err().to_string();
    assert!(error.contains("unpushed commit count"), "{error}");
    assert!(error.contains(clone.to_str().unwrap()), "{error}");
    assert_eq!(std::fs::read(fx.root.join("always")).unwrap(), b"xx");
    let error = dispatch_snapshot(&fx.main, &clone).unwrap_err().to_string();
    assert!(
        error.contains("dispatch") && error.contains(clone.to_str().unwrap()),
        "{error}"
    );
    assert_eq!(std::fs::read(fx.root.join("always")).unwrap(), b"xxxx");
    drop(_env);
    let secs = SHIP_CLEANUP_PROBE_BUDGET.as_secs().to_string();
    let _cleanup = crate::test_env::AmbientGuard::hermetic_and(
        &fx.main,
        None,
        &[("PATH", Some(&path)), (SHIP_CLEANUP_PROBE_ENV, Some(&secs))],
    );
    std::fs::write(fx.root.join("cleanup"), "").unwrap();
    let pin = pin_ref(&clone).unwrap();
    let error = end_session(id, false).unwrap_err().to_string();
    assert!(
        error.contains("unpushed commit count") && error.contains(clone.to_str().unwrap()),
        "{error}"
    );
    assert_eq!(std::fs::read(fx.root.join("always")).unwrap(), b"xxxxxx");
    assert!(
        crate::lease_path(&fx.main, id).exists() && clone.exists() && ref_exists(&fx.main, &pin)
    );
    std::fs::remove_file(fx.root.join("always")).unwrap();
    std::fs::write(&attempts, "").unwrap();
    SEAT_PROBE_TEST_BUDGET.set(Some(
        SHIP_CLEANUP_PROBE_BUDGET + std::time::Duration::from_secs(1),
    ));
    end_session(id, false).unwrap();
    let log = take_attempts();
    let phases: Vec<_> = log.lines().filter(|op| op.starts_with("aida-")).collect();
    let expected = [
        "aida-seat-unpushed",
        "aida-remote-missing",
        "aida-remote-missing",
        "aida-seat-unpushed",
        "aida-seat-checkpoints",
    ];
    assert!(
        phases
            .into_iter()
            .eq(expected.into_iter().flat_map(|op| [op; 2])),
        "{log}"
    );
    assert!(!clone.exists() && !ref_exists(&fx.main, &pin));
    assert!(!crate::lease_path(&fx.main, id).exists());
}
