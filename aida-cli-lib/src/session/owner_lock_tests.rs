// trace:BUG-2761 | ai:claude
use super::*;
use std::os::unix::{fs::MetadataExt, process::CommandExt};
use std::process::Command;
use OwnerEvidence::{Held, Released, Unknown};

const ID: &str = "abc123";
const HELPER_MAIN: &str = "AIDA_OWNER_LOCK_TEST_MAIN";

fn lease() -> LeaseOwnerLock {
    LeaseOwnerLock {
        protocol: OWNER_PROTOCOL,
        generation: "g1".into(),
    }
}

/// A record written by this process, beside a lock file nobody holds.
fn fixture(main: &Path, state: OwnerState) -> OwnerRecordFile {
    drop(OwnerLock::try_acquire(main, ID, true).unwrap());
    let record = OwnerRecord {
        protocol: OWNER_PROTOCOL,
        lease_id: ID.into(),
        generation: "g1".into(),
        node_id: local_node_id().unwrap(),
        supervisor: ProcIdentity::capture(std::process::id()).unwrap(),
        worker: None,
        pgid: None,
        group_mode: GroupMode::Pgid,
        state,
        heartbeat_at: chrono::Utc::now(),
    };
    OwnerRecordFile::create(main, record).unwrap()
}

fn on_disk(main: &Path) -> Option<OwnerRecord> {
    serde_json::from_slice(&std::fs::read(owner_path(main, ID, "json").unwrap()).ok()?).ok()
}

/// The child is killed when the spawning thread ends, so a failed test leaks nothing.
fn die_with_parent(command: &mut Command) -> &mut Command {
    let arm = || (unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } == 0).then_some(());
    // SAFETY: the hook only calls prctl, which is async-signal-safe.
    unsafe { command.pre_exec(move || arm().ok_or_else(Error::last_os_error)) }
}

fn sleeper() -> std::process::Child {
    die_with_parent(Command::new("sleep").arg("300").process_group(0))
        .spawn()
        .unwrap()
}

#[test]
fn reader_matrix_covers_every_refusal_and_terminal_state() {
    let dir = tempfile::tempdir().unwrap();
    let (main, file) = (dir.path(), fixture(dir.path(), OwnerState::Released));
    let read = |lease: Option<&LeaseOwnerLock>| owner_release_evidence(main, ID, lease);
    let state = |state: OwnerState| {
        file.update(|record| record.state = state).unwrap();
        read(Some(&lease()))
    };
    assert_eq!(state(OwnerState::Released), Released(ReleaseWhy::Terminal));
    assert_eq!(
        state(OwnerState::GroupKilled),
        Released(ReleaseWhy::Terminal)
    );
    assert!(matches!(
        state(OwnerState::NotSignalled {
            why: "starttime".into()
        }),
        Unknown(_)
    ));
    assert!(
        matches!(state(OwnerState::Armed), Unknown(_)),
        "no worker recorded"
    );
    assert!(matches!(
        state(OwnerState::WorkerExited { status: 0 }),
        Unknown(_)
    ));
    file.update(|record| record.state = OwnerState::Released)
        .unwrap();
    assert!(matches!(read(None), Unknown(_)), "legacy lease");
    let other = LeaseOwnerLock {
        generation: "g2".into(),
        ..lease()
    };
    assert!(
        matches!(read(Some(&other)), Unknown(_)),
        "generation mismatch"
    );

    let held = OwnerLock::try_acquire(main, ID, false).unwrap().unwrap();
    let me = std::process::id().to_string();
    assert!(
        matches!(read(Some(&lease())), Held(why) if why.contains(&me) && !why.contains("unresponsive"))
    );
    let mut stale = on_disk(main).unwrap();
    stale.heartbeat_at -= chrono::Duration::seconds(HEARTBEAT_STALE_SECS + 5);
    std::fs::write(
        owner_path(main, ID, "json").unwrap(),
        serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();
    assert!(matches!(read(Some(&lease())), Held(why) if why.contains("unresponsive")));
    drop(held);

    let boot = uuid::Uuid::new_v4().to_string();
    file.update(|record| record.supervisor.boot_id = boot)
        .unwrap();
    assert_eq!(
        read(Some(&lease())),
        Released(ReleaseWhy::Reboot),
        "same node, another boot"
    );
    file.update(|record| record.node_id = "another-node".into())
        .unwrap();
    assert!(matches!(read(Some(&lease())), Unknown(why) if why.contains("another node")));
    std::fs::remove_file(owner_path(main, ID, "json").unwrap()).unwrap();
    assert!(matches!(read(Some(&lease())), Unknown(_)), "record removed");
}

#[test]
fn crash_observation_releases_only_a_dead_worker_with_an_empty_group() {
    let dir = tempfile::tempdir().unwrap();
    let (main, file) = (dir.path(), fixture(dir.path(), OwnerState::Running));
    let (mut live, mut gone) = (sleeper(), sleeper());
    let alive = ProcIdentity::capture(live.id()).unwrap();
    let dead = ProcIdentity::capture(gone.id()).unwrap();
    gone.kill().unwrap();
    gone.wait().unwrap();
    let read = |worker: &ProcIdentity, pgid: u32, mode: GroupMode| {
        let worker = Some(worker.clone());
        file.update(|r| (r.worker, r.pgid, r.group_mode) = (worker, Some(pgid), mode))
            .unwrap();
        owner_release_evidence(main, ID, Some(&lease()))
    };
    let seen = [
        read(&alive, alive.pid, GroupMode::Pgid),
        read(&dead, alive.pid, GroupMode::Pgid),
        read(&dead, dead.pid, GroupMode::Pidns { inode: 1 }),
        read(&dead, dead.pid, GroupMode::Pgid),
    ];
    live.kill().unwrap();
    live.wait().unwrap();
    assert!(
        matches!(&seen[0], Held(why) if why.contains("outlived")),
        "{seen:?}"
    );
    assert!(
        matches!(&seen[1], Unknown(why) if why.contains("still runs")),
        "{seen:?}"
    );
    assert!(matches!(&seen[2], Unknown(_)), "{seen:?}");
    assert_eq!(seen[3], Released(ReleaseWhy::SupervisorCrashed));
}

#[test]
fn heartbeat_restamps_the_record_and_keeps_its_state() {
    let dir = tempfile::tempdir().unwrap();
    let file = fixture(dir.path(), OwnerState::Running);
    let first = on_disk(dir.path()).unwrap().heartbeat_at;
    let beat = file.start_heartbeat(std::time::Duration::from_millis(10));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while on_disk(dir.path()).is_none_or(|record| record.heartbeat_at == first) {
        assert!(
            std::time::Instant::now() < deadline,
            "no heartbeat was written"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    drop(beat);
    assert_eq!(on_disk(dir.path()).unwrap().state, OwnerState::Running);
}

/// Not a test of its own: the supervisor process the next test launches. It
/// holds K, spawns a parent-death-signalled worker from this thread and waits.
#[test]
fn supervisor_helper() {
    let env = aida_core::exec_context::Environment::capture();
    let Some(main) = env.get(HELPER_MAIN).map(PathBuf::from) else {
        return;
    };
    let _k = OwnerLock::try_acquire(Path::new(&main), ID, true)
        .unwrap()
        .expect("K is free");
    let worker = sleeper();
    let file = fixture(Path::new(&main), OwnerState::Armed);
    let identity = ProcIdentity::capture(worker.id()).unwrap();
    file.update(|r| {
        (r.worker, r.pgid, r.state) = (Some(identity), Some(worker.id()), OwnerState::Running)
    })
    .unwrap();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn killed_supervisor_frees_the_lock_and_takes_its_worker_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path();
    let helper = format!(
        "{}::supervisor_helper",
        module_path!().split_once("::").unwrap().1
    );
    let mut supervisor = Command::new(crate::test_exec::current_test_runner());
    supervisor
        .args([helper.as_str(), "--exact", "--nocapture"])
        .env(HELPER_MAIN, main);
    let mut supervisor = die_with_parent(&mut supervisor)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    let worker = loop {
        if let Some(worker) = on_disk(main)
            .filter(|r| r.state == OwnerState::Running)
            .and_then(|r| r.worker)
        {
            break worker;
        }
        assert!(
            started.elapsed().as_secs() < 60 && supervisor.try_wait().unwrap().is_none(),
            "no supervisor"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let lock = std::fs::metadata(owner_path(main, ID, "lock").unwrap()).unwrap();
    let has_lock_fd = |pid: u32| {
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
        fds.filter_map(|fd| std::fs::metadata(fd.ok()?.path()).ok())
            .any(|m| (m.dev(), m.ino()) == (lock.dev(), lock.ino()))
    };
    assert!(
        has_lock_fd(supervisor.id()),
        "the probe sees the supervisor's own fd"
    );
    assert!(!has_lock_fd(worker.pid), "the spawned worker inherited K");
    assert!(
        OwnerLock::try_acquire(main, ID, false).unwrap().is_none(),
        "K is held"
    );
    let pid = supervisor.id().to_string();
    assert!(
        matches!(owner_release_evidence(main, ID, Some(&lease())), Held(why) if why.contains(&pid))
    );

    supervisor.kill().unwrap();
    supervisor.wait().unwrap();
    let killed = std::time::Instant::now();
    while !matches!(observe(&worker, true), Verdict::Dead(_)) {
        assert!(
            killed.elapsed().as_secs() < 1,
            "the worker outlived its supervisor"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        OwnerLock::try_acquire(main, ID, false).unwrap().is_some(),
        "K is free"
    );
    assert_eq!(
        owner_release_evidence(main, ID, Some(&lease())),
        Released(ReleaseWhy::SupervisorCrashed)
    );
}

#[test]
fn a_lease_parses_with_and_without_the_owner_lock_field() {
    let old = "id = 'a'\nscope = 'BUG-1'\nslug = 'bug-1'\nowner = 'o'\nworktree_path = '/w'\n\
               branch = 'b'\nstarted_at = '2026-01-01T00:00:00Z'\nhostname = 'h'\n";
    let mut parsed: crate::leases::SessionLease = toml::from_str(old).unwrap();
    assert_eq!(parsed.owner_lock, None);
    assert!(!toml::to_string(&parsed).unwrap().contains("owner_lock"));
    parsed.owner_lock = Some(lease());
    let written = toml::to_string(&parsed).unwrap();
    assert_eq!(
        toml::from_str::<crate::leases::SessionLease>(&written).unwrap(),
        parsed
    );
}
