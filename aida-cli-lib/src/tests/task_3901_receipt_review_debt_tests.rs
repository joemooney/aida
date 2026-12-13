//! TASK-3901: deferred review findings on detached-launch receipts.
// trace:TASK-3901 | ai:claude

use super::*;

/// A regression of a bounded lock wait to a blocking one must FAIL the
/// shared contention fixture within its bound, never hang it: the holder
/// releases on its own after two seconds, the blocking call then succeeds,
/// and the fixture rejects that success.
#[test]
fn task_3901_blocking_lock_regression_fails_the_fixture_within_a_bound() {
    use fs2::FileExt;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("held.lock");
    let start = std::time::Instant::now();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::test_env_base::assert_lock_timeout(&path, |_| {
            let file = std::fs::File::open(&path)?;
            file.lock_exclusive()?;
            Ok(true)
        });
    }));
    assert!(outcome.is_err(), "a blocking lock must fail the fixture");
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
}

fn fake_process(root: &Path, pid: u32, group: u32, argv: Option<&str>) {
    let base = root.join(pid.to_string());
    std::fs::create_dir(&base).unwrap();
    // Fields after the comm: state ppid pgrp session, then up to start tick 100.
    let stat = format!("{pid} (proc) S 1 {group} {group}{} 100", " 0".repeat(15));
    std::fs::write(base.join("stat"), stat).unwrap();
    // A directory in place of a file makes the read fail with a non-gone error.
    std::fs::create_dir(base.join("environ")).unwrap();
    match argv {
        Some(argv) => std::fs::write(base.join("cmdline"), argv).unwrap(),
        None => std::fs::create_dir(base.join("cmdline")).unwrap(),
    }
    std::os::unix::fs::symlink("/", base.join("cwd")).unwrap();
}

/// The scope-less admission check never needs a process's environment: an
/// unrelated same-user process whose stat and argv rule it out does not
/// block admission although its environ is unreadable. A plausible holder
/// with unreadable environ still blocks: argv naming the attempt, the
/// worker's group, or argv that cannot be read.
#[test]
#[cfg(target_os = "linux")]
fn task_3901_unrelated_unreadable_environ_does_not_block_scopeless_admission() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_HOME", home.path().to_str())]);
    let root = project.path();
    let dir = runtime_dir(root).unwrap();
    let me = ProcId::current().unwrap();
    let receipt = |spec: &str| {
        let attempt = uuid::Uuid::new_v4().to_string();
        let scope = ScopeKey::new("implementer", spec);
        LaunchReceipt::new(
            root,
            &attempt,
            scope,
            me.clone(),
            "codex-implementer-01",
            root,
            &root.join("log"),
        )
    };
    let mut old = receipt("TASK-1");
    let supervisor = ProcId {
        pid: 2147483646,
        start: "linux-starttime:10".into(),
    };
    old.phase = Phase::SupervisorOwned;
    old.owner = Owner::Supervisor(supervisor.clone());
    old.supervisor = Some(supervisor);
    old.worker = Some(ProcId {
        pid: 2147483647,
        start: "linux-starttime:11".into(),
    });
    let mut raw = serde_json::to_value(&old).unwrap();
    raw.as_object_mut().unwrap().remove("scope").unwrap();
    let old_path = receipt_path(&dir, &old.attempt).unwrap();
    std::fs::write(&old_path, raw.to_string()).unwrap();

    let admits = |procs: &[(u32, u32, Option<String>)]| {
        let proc_root = tempfile::tempdir().unwrap();
        for (pid, group, argv) in procs {
            fake_process(proc_root.path(), *pid, *group, argv.as_deref());
        }
        // A fresh scope each time: an admitted receipt holds its own.
        let spec = format!("TASK-{}", uuid::Uuid::new_v4());
        admit_in(&dir, &receipt(&spec), proc_root.path(), || Ok(())).is_ok()
    };
    let unrelated = (500, 500, Some("bash\0-l\0".to_string()));
    assert!(
        admits(&[unrelated.clone()]),
        "an unrelated process must not block"
    );
    let named = format!("sh\0-c\0{}\0", old.attempt);
    for holder in [
        (501, 501, Some(named)),
        (502, 2147483647, Some("x\0".into())),
        (503, 503, None),
    ] {
        assert!(
            !admits(&[unrelated.clone(), holder.clone()]),
            "{holder:?} must block"
        );
    }

    // With no birth bound the receipt cannot be attributed at all, so it
    // blocks every scope before any process is read (fail closed).
    raw.as_object_mut().unwrap().remove("worker").unwrap();
    std::fs::write(&old_path, raw.to_string()).unwrap();
    assert!(
        !admits(&[unrelated]),
        "an unattributable receipt must block"
    );
}
