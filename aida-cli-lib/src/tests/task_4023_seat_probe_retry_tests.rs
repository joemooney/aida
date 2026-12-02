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
import os, pathlib, sys
args = sys.argv[1:]
i = args.index('--') + 1
root = pathlib.Path({:?})
for probe in ('--max-count=1', 'aida-seat-unpushed', 'aida-remote-missing'):
    marker = root / probe
    if probe in args[i:] and (not marker.exists() or (root / 'always').exists()):
        marker.touch()
        args[i:i] = ['sh', '-c', 'sleep 9; exec "$@"', 'delay']
os.execv({:?}, [{:?}, *args])
"#,
            fx.root, real, real,
        ),
    );
    let _env =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    SEAT_PROBE_TEST_BUDGET.set(Some(std::time::Duration::from_secs(2)));
    assert!(!has_commits_beyond_base(&fx.main, &clone).unwrap());
    let mut gate = crate::lane_fast_gate::reserve(&fx.main, "feat").unwrap();
    assert_eq!(gate.reconcile_branch(&clone).unwrap(), "feat");
    std::fs::write(fx.root.join("always"), "").unwrap();
    let error = gate.reconcile_branch(&clone).unwrap_err().to_string();
    assert!(error.contains("unpushed commit count"), "{error}");
    assert!(error.contains(clone.to_str().unwrap()), "{error}");
    std::fs::remove_file(fx.root.join("always")).unwrap();
    std::fs::remove_file(fx.root.join("aida-seat-unpushed")).unwrap();
    end_session(id, false).unwrap();
    assert!(fx.root.join("aida-remote-missing").exists());
}
