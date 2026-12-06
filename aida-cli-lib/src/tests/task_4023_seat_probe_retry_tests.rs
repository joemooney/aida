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
if args[i:i+2] == ['sh', '-c']:
    op = args[i+3] if len(args) > i+3 else ("coverage-ref-tips" if args[i+2] == {:?} else "sh")
elif args[i+1] in ("status", "rev-parse"):
    op = args[i+2]
else:
    op = args[i+1]
with (root / "attempts").open("a") as log:
    print(op, file=log)
exhaust = (root / "always").exists() and op in ("aida-seat-unpushed", "dispatch")
cleanup = (root / "cleanup").exists()
if op in ("coverage-ref-tips", "aida-remote-missing"):
    if op == "aida-remote-missing" and (root / "slow-coverage").exists():
        args[i:i] = ['sh', '-c', 'sleep 20; exec "$@"', 'delay']
elif marker.exists() and not exhaust:
    marker.unlink()
    if cleanup and op == "aida-seat-unpushed":
        args[i:i] = ['sh', '-c', 'sleep 6; exec "$@"', 'delay']
else:
    (root / "always" if exhaust else marker).open("ab").write(b"x")
    args[i:i] = ['sh', '-c', 'sleep 20; exec "$@"', 'delay']
os.execv({:?}, [{:?}, *args])
"#,
            fx.root, REF_TIPS_SCRIPT, real, real,
        ),
    );
    let _env =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    let attempts = fx.root.join("attempts");
    let take_attempts = || std::fs::read_to_string(&attempts).unwrap();
    let count_attempts = |operation: &str| {
        take_attempts()
            .lines()
            .filter(|op| *op == operation)
            .count()
    };
    let clear_attempts = || std::fs::write(&attempts, "").unwrap();
    let common_probe = ["submodule-evidence", "--porcelain=v2", "local-ref-tips", "aida-seat-unpushed"];
    let assert_retries = |operations: &[&str]| {
        for op in operations {
            assert_eq!(count_attempts(op), 2, "{op}: {}", take_attempts());
        }
    };
    SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(2)));
    assert!(!head_has_unpushed_commits(&fx.main, &clone).unwrap());
    assert_eq!(count_attempts("rev-list"), 2);
    dispatch_snapshot(&fx.main, &clone).unwrap();
    assert_eq!(count_attempts("dispatch"), 2);
    let merge_head = clone.join(".git/MERGE_HEAD");
    let head = git_ok(&clone, &["rev-parse", "HEAD"]);
    std::fs::write(&merge_head, &head).unwrap();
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
    clear_attempts();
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
    assert_retries(&common_probe);
    assert_retries(&["symbolic-ref", "--porcelain=v1", "merge-state"]);
    git_ok(&clone, &["reset", "--hard", "HEAD^"]);
    assert!(!has_pending_merge(&fx.main, &clone).unwrap());
    assert_eq!(count_attempts("pending-merge"), 2);
    assert!(!has_commits_beyond_base(&fx.main, &clone).unwrap());
    assert_eq!(count_attempts("rev-list"), 2);
    // A real count taking more than half the 30-second GC scan still fits.
    let slow_coverage = fx.root.join("slow-coverage");
    std::fs::write(&slow_coverage, "").unwrap();
    SEAT_PROBE_TEST_BUDGET.set(None);
    assert_eq!(origin_missing_commits(&fx.main, &clone, "feat").unwrap(), 0);
    assert_eq!(count_attempts("aida-remote-missing"), 1);
    SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(2)));
    std::fs::remove_file(slow_coverage).unwrap();
    let mut gate = crate::lane_fast_gate::reserve(&fx.main, "feat").unwrap();
    clear_attempts();
    assert_eq!(gate.reconcile_branch(&clone).unwrap(), "feat");
    assert_retries(&common_probe);
    clear_attempts();
    assert!(crate::lane_fast_gate::snapshot(&fx.main, &clone, "feat").is_ok());
    assert_retries(&common_probe);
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
    // The legacy reap caller must refuse after a single five-second read.
    SEAT_PROBE_TEST_BUDGET.set(None);
    let mut lease = crate::list_leases(&fx.main).remove(0);
    lease.branch.clear();
    let reason = crate::session_reap::reap_one_clone(&fx.main, &lease, Some(&head));
    assert!(reason.contains("dispatch did not finish"), "{reason}");
    assert_eq!(count_attempts("dispatch"), 3);
    SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(2)));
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
    assert_eq!(std::fs::read(fx.root.join("always")).unwrap(), b"xxxxxxx");
    assert!(
        crate::lease_path(&fx.main, id).exists() && clone.exists() && ref_exists(&fx.main, &pin)
    );
    std::fs::remove_file(fx.root.join("always")).unwrap();
    clear_attempts();
    SEAT_PROBE_TEST_BUDGET.set(Some(
        SHIP_CLEANUP_PROBE_BUDGET + std::time::Duration::from_secs(1),
    ));
    end_session(id, false).unwrap();
    let log = take_attempts();
    let common_attempts = common_probe.into_iter().flat_map(|op| [op; 2]);
    let coverage_attempts = ["coverage-ref-tips", "aida-remote-missing"].repeat(2);
    let expected = common_attempts.clone().chain(coverage_attempts);
    let expected = expected.chain(common_attempts).chain(["aida-seat-checkpoints"; 2]);
    assert!(log.lines().eq(expected), "{log}");
    assert!(!clone.exists() && !ref_exists(&fx.main, &pin));
    assert!(!crate::lease_path(&fx.main, id).exists());
}
