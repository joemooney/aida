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
exhaust = "aida-seat-unpushed" in args[i:] and (root / "always").exists()
if marker.exists() and not exhaust:
    marker.unlink()
elif i < len(args):
    (root / "always" if exhaust else marker).open("ab").write(b"x")
    args[i:i] = ['sh', '-c', 'sleep 9; exec "$@"', 'delay']
if "aida-remote-missing" in args[i:]:
    (root / "aida-remote-missing").touch()
os.execv({:?}, [{:?}, *args])
"#,
            fx.root, real, real,
        ),
    );
    let _env =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(5)));
    assert!(!head_has_unpushed_commits(&fx.main, &clone).unwrap());
    let commit = || {
        let pending = commit_pending(&fx.main, &clone, "feat", "test").unwrap();
        assert!(pending.is_none());
        SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(2)));
        crate::ship_from_seat::PostExitCommit::Clean
    };
    let outcome = crate::ship_from_seat::publish_queue_exit_with(
        &fx.main,
        "TASK-2053",
        commit,
        || probe(&fx.main, &clone),
        || unreachable!(),
        || Ok(()),
    )
    .unwrap();
    assert_eq!(outcome, crate::ship_from_seat::QueueExitOutcome::NoChange);
    assert!(!has_pending_merge(&fx.main, &clone).unwrap());
    assert!(!has_commits_beyond_base(&fx.main, &clone).unwrap());
    let mut gate = crate::lane_fast_gate::reserve(&fx.main, "feat").unwrap();
    assert_eq!(gate.reconcile_branch(&clone).unwrap(), "feat");
    assert!(crate::lane_fast_gate::snapshot(&fx.main, &clone, "feat").is_ok());
    std::fs::write(fx.root.join("always"), "").unwrap();
    let error = gate.reconcile_branch(&clone).unwrap_err().to_string();
    assert!(error.contains("unpushed commit count"), "{error}");
    assert!(error.contains(clone.to_str().unwrap()), "{error}");
    assert_eq!(std::fs::read(fx.root.join("always")).unwrap(), b"xx");
    std::fs::remove_file(fx.root.join("always")).unwrap();
    end_session(id, false).unwrap();
    assert!(fx.root.join("aida-remote-missing").exists());
}
