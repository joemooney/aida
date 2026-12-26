// trace:STORY-HOME-096 | ai:claude
use super::*;
use crate::mailbox_view::tests::{mail, mail_repo};
use std::cell::RefCell;

const THREAD: &str = "01a185ba-0000-7000-8000-000000000002";

/// A queue that records what it was asked to send and answers with a script.
struct FakeQueue {
    sent: RefCell<Vec<String>>,
    answers: RefCell<Vec<Result<(), QueueError>>>,
}

impl FakeQueue {
    fn ok() -> Self {
        Self::answering(Vec::new())
    }
    fn answering(answers: Vec<Result<(), QueueError>>) -> Self {
        Self {
            sent: RefCell::new(Vec::new()),
            answers: RefCell::new(answers),
        }
    }
}

impl ThreadQueue for FakeQueue {
    fn submit(&self, thread: &str, message: &str) -> Result<(), QueueError> {
        assert_eq!(thread, THREAD);
        self.sent.borrow_mut().push(message.to_string());
        let mut answers = self.answers.borrow_mut();
        if answers.is_empty() {
            Ok(())
        } else {
            answers.remove(0)
        }
    }
}

fn inbox() -> Inbox {
    Inbox {
        handle: "codex-agent-02".into(),
        keys: vec!["codex-agent-02".into(), "implementer".into()],
        role: Some("implementer".into()),
    }
}

fn scan(unread: &[&str], acked: &[&str]) -> Scan {
    Scan {
        unread: unread.iter().map(|s| s.to_string()).collect(),
        acknowledged: acked.iter().map(|s| s.to_string()).collect(),
        partial: false,
        ..Scan::default()
    }
}

fn step(ledger: &mut Ledger, scan: Scan, now: f64, queue: &FakeQueue) -> TickReport {
    let (_dir, state) = thread_state();
    tick(ledger, scan, &inbox(), now, 5.0, queue, &state).unwrap()
}

fn ledger() -> Ledger {
    Ledger::new(Path::new("/p"), THREAD, "codex-agent-02")
}

// New mail waits out the batch window, wakes once, never twice for the same
// ID, and a read prunes it from the ledger.
#[test]
fn story_home_096_batches_once_dedupes_and_prunes_on_read() {
    let queue = FakeQueue::ok();
    let mut l = ledger();
    let r = step(&mut l, scan(&["m1"], &[]), 100.0, &queue);
    assert!(!r.queue_submitted, "inside the batch window");
    let r = step(&mut l, scan(&["m1", "m2"], &[]), 106.0, &queue);
    assert!(r.queue_submitted);
    assert_eq!(r.ids, vec!["m1", "m2"]);
    let r = step(&mut l, scan(&["m1", "m2"], &[]), 200.0, &queue);
    assert!(!r.queue_submitted, "accepted IDs never wake again");
    assert_eq!(queue.sent.borrow().len(), 1);
    step(&mut l, scan(&[], &["m1"]), 300.0, &queue);
    assert_eq!(l.accepted, BTreeSet::from(["m2".to_string()]));
    assert!(l.accepted_at.contains_key("m2") && !l.accepted_at.contains_key("m1"));
}

// TASK-HOME-119: the notice names whose inbox it read.
#[test]
fn story_home_096_notice_names_the_recipient_inbox() {
    let queue = FakeQueue::ok();
    let mut l = ledger();
    step(&mut l, scan(&["m1"], &[]), 0.0, &queue);
    step(&mut l, scan(&["m1"], &[]), 10.0, &queue);
    let sent = queue.sent.borrow();
    assert!(
        sent[0].starts_with(
            "AIDA mail notification for codex-agent-02 (inbox: codex-agent-02, implementer;"
        ),
        "{}",
        sent[0]
    );
    assert!(sent[0].contains("m1") && !sent[0].contains("advisor"));
}

// A spawn failure retries with backoff; an unknown result pauses the row
// until an explicit recovery, which either records or re-offers the IDs.
#[test]
fn story_home_096_spawn_failure_backs_off_and_uncertainty_needs_recovery() {
    let queue = FakeQueue::answering(vec![Err(QueueError::NotCreated)]);
    let mut l = ledger();
    step(&mut l, scan(&["m1"], &[]), 0.0, &queue);
    let r = step(&mut l, scan(&["m1"], &[]), 10.0, &queue);
    assert!(!r.queue_submitted && l.inflight.is_none());
    assert_eq!(l.retry_after, 20.0);
    assert!(!step(&mut l, scan(&["m1"], &[]), 15.0, &queue).queue_submitted);
    assert!(step(&mut l, scan(&["m1"], &[]), 21.0, &queue).queue_submitted);

    let queue = FakeQueue::answering(vec![Err(QueueError::Uncertain)]);
    let mut l = ledger();
    step(&mut l, scan(&["m1"], &[]), 0.0, &queue);
    let r = step(&mut l, scan(&["m1"], &[]), 10.0, &queue);
    assert!(r.uncertain);
    assert_eq!(l.inflight.as_ref().unwrap().ids, vec!["m1"]);
    let mut retried = l.clone();
    assert!(recover(&mut l, true));
    assert!(l.accepted.contains("m1") && l.pending.is_empty() && l.inflight.is_none());
    assert!(recover(&mut retried, false));
    assert!(retried.pending.contains("m1") && retried.accepted.is_empty());
}

// A partial view wakes once per thread; new queued role IDs wake again.
#[test]
fn story_home_096_partial_and_role_mail_wake_once_per_episode() {
    let queue = FakeQueue::ok();
    let mut l = ledger();
    let partial = || Scan {
        partial: true,
        ..scan(&[], &[])
    };
    assert!(step(&mut l, partial(), 0.0, &queue).queue_submitted);
    assert!(!step(&mut l, partial(), 30.0, &queue).queue_submitted);
    step(&mut l, scan(&[], &[]), 60.0, &queue);
    assert!(!step(&mut l, partial(), 90.0, &queue).queue_submitted);
    let (_dir, state) = thread_state();
    let mut role = |ids: &[&str], now| {
        run_tick(&mut l, roles(ids, false), now, &queue, &state).queue_submitted
    };
    assert!(role(&["a"], 120.0));
    assert!(!role(&["a"], 150.0));
    assert!(role(&["a", "b"], 180.0));
    let sent = queue.sent.borrow();
    assert!(sent
        .last()
        .unwrap()
        .contains("Mail for the implementer role is queued"));
}

// The ledger and the doctor's health record are private and round-trip.
#[test]
fn story_home_096_thread_state_is_private_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let state = ThreadState::open(dir.path(), THREAD).unwrap();
    assert!(state.load().unwrap().is_none());
    let mut l = ledger();
    l.accepted.insert("m1".into());
    state.write(&l, 5.0).unwrap();
    assert_eq!(state.load().unwrap(), Some(l));
    let thread_dir = dir.path().join(THREAD);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&thread_dir), 0o700);
    assert_eq!(mode(&thread_dir.join("ledger.json")), 0o600);
    let health: serde_json::Value =
        serde_json::from_slice(&std::fs::read(thread_dir.join("health.json")).unwrap()).unwrap();
    assert_eq!(health["accepted_unacknowledged_count"], 1);
    assert_eq!(health["accepted_unknown_age_count"], 1);
    assert_eq!(health["recovery_required"], false);
}

/// Write a registry row for this process under `main`'s registry.
fn register_self(main: &Path, handle: &str, mail_wake: Option<&str>) -> PathBuf {
    let pid = std::process::id();
    let id = format!("codex-{pid}");
    let captured = aida_core::proc_identity::ProcIdentity::capture(pid).unwrap();
    let start = captured.legacy().start;
    let mut row = toml::Table::new();
    for (key, value) in [
        ("id", id.clone()),
        ("agent_type", "codex".into()),
        ("pid_start", start),
        ("name", handle.into()),
        ("role", "implementer".into()),
        ("native_session_id", THREAD.into()),
        ("started_at", "2026-10-29T00:00:00Z".into()),
        ("last_active_at", "2026-10-29T00:00:00Z".into()),
        ("worktree_path", main.to_string_lossy().into_owned()),
        ("source", "agent-launcher".into()),
    ] {
        row.insert(key.into(), toml::Value::String(value));
    }
    row.insert(
        "pid_namespace".into(),
        toml::Value::Integer(captured.pidns_inode as i64),
    );
    row.insert("pid".into(), toml::Value::Integer(i64::from(pid)));
    if let Some(wake) = mail_wake {
        row.insert("mail_wake".into(), toml::Value::String(wake.into()));
    }
    let path = crate::agent_registry::agents_dir(main).join(format!("{id}.toml"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, toml::to_string(&row).unwrap()).unwrap();
    path
}

/// A caller whose own verified audience holds `user` (and `role`).
fn own(user: &str, role: Option<&str>) -> ResolvedAudience {
    ResolvedAudience::from_facts(&crate::mailbox_view::unbound_facts(user, role, None))
}

fn options(r: &crate::mailbox_view::tests::MailRepo, state: &Path) -> RunOptions {
    RunOptions {
        project: r.main.clone(),
        store: r.store.clone(),
        state_root: state.to_path_buf(),
        codex: PathBuf::from("/nonexistent/codex"),
        interval: Duration::from_secs(1),
        batch_seconds: 0.0,
        once: true,
    }
}

// trace:TASK-4346 | ai:codex
#[test]
fn task_4346_one_shot_does_not_confirm_service() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&["PATH"]);
    for key in ["PATH", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
        env.set_key(key, project);
    }
    write_managed_test_unit(project);
    let state = state_root(project);
    let _lock = WatchLock::acquire(&state, project).unwrap();
    assert!(
        confirm_service(project, &mut || true, &mut false).is_err(),
        "a one-shot pass must not confirm an ongoing watcher"
    );
    assert!(!state.join("serve.lock").exists());
}

// trace:TASK-4346 | ai:codex
#[test]
fn task_4346_lasting_watcher_confirms_only_while_serving() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&["PATH"]);
    for key in ["PATH", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
        env.set_key(key, project);
    }
    write_managed_test_unit(project);
    let state = state_root(project);
    let mut lock = WatchLock::acquire(&state, project).unwrap();
    lock.start_serving(&state, Duration::from_secs(2)).unwrap();
    let confirm = || confirm_service(project, &mut || true, &mut false);
    assert!(matches!(confirm(), Ok(Ok(()))));
    drop(lock);
    assert!(state.join("serve.lock").is_file());
    assert!(confirm().is_err());
}

// The real loop: a single pass never opens `serve.lock`, a lasting one holds it.
// trace:TASK-4346 | ai:claude
#[test]
fn task_4346_run_serves_only_as_a_lasting_watcher() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let _env = crate::test_env::EnvVarsGuard::set(&[("XDG_STATE_HOME", project.to_str().unwrap())]);
    let state = state_root(project);
    let mut opts = RunOptions {
        project: project.to_path_buf(),
        store: project.join("store"),
        state_root: state.clone(),
        codex: "/nonexistent/codex".into(),
        interval: Duration::from_secs(3600),
        batch_seconds: 0.0,
        once: true,
    };
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        run(&opts).unwrap();
        done.send(opts).unwrap();
    });
    let limit = Duration::from_secs(20);
    opts = finished.recv_timeout(limit).expect("one pass returns");
    assert!(state.join("watch.lock").is_file());
    assert!(!state.join("serve.lock").exists());

    // The loop never returns; it ends with this test's own process.
    opts.once = false;
    let watcher = std::thread::spawn(move || run(&opts));
    let deadline = std::time::Instant::now() + limit;
    while !watcher_running(project) {
        assert!(!watcher.is_finished(), "{:?}", watcher.join());
        assert!(std::time::Instant::now() < deadline, "serve.lock not held");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// trace:TASK-4346 | ai:claude
#[test]
fn task_4346_second_hard_link_does_not_stop_the_watcher() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let path = state.join("serve.lock");
    drop(lock_file(&path).unwrap());
    std::fs::hard_link(&path, state.join("backup")).unwrap();
    let mut lock = WatchLock::acquire(state, state).unwrap();
    lock.start_serving(state, Duration::from_secs(2)).unwrap();
}

// A session whose lock is the watcher's own file is skipped, also after that file
// was renamed. Mail for another session is delivered after the skip.
// trace:TASK-4346 | ai:claude
#[test]
fn task_4346_thread_lock_linked_to_a_watcher_lock_skips_only_that_session() {
    for name in ["watch.lock", "serve.lock"] {
        let r = mail_repo();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        let row = register_self(&r.main, "codex-agent-02", Some("armed"));
        let id = format!("codex-{}", std::process::id());
        let linked = THREAD.replace("0002", "0003");
        let body = std::fs::read_to_string(&row).unwrap();
        let body = body.replace(&format!("\"{id}\""), "\"codex-linked\"");
        let body = body.replace("codex-agent-02", "codex-agent-03");
        let body = body.replace(THREAD, &linked);
        std::fs::write(row.with_file_name("codex-linked.toml"), body).unwrap();
        let mut lock = WatchLock::acquire(&state, &r.main).unwrap();
        lock.start_serving(&state, Duration::from_secs(2)).unwrap();
        std::fs::create_dir(state.join(&linked)).unwrap();
        std::fs::hard_link(state.join(name), state.join(&linked).join("thread.lock")).unwrap();
        if name == "serve.lock" {
            std::fs::rename(state.join(name), state.join("backup")).unwrap();
            drop(lock_file(&state.join(name)).unwrap());
        }
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (opts, queue) = (options(&r, &state), FakeQueue::ok());
            let pass = || run_once(&opts, &lock, &own("operator", None), &queue);
            let mut reports = pass();
            let wake = mail("wake", "codex-agent-02", 10, false);
            crate::mailbox_store::write_message(&r.sib, &wake).unwrap();
            reports.extend(pass());
            let _ = done.send((reports, queue.sent.borrow().len()));
        });
        let limit = Duration::from_secs(20);
        let (reports, sent) = finished.recv_timeout(limit).expect("no hang");
        assert_eq!((reports.len(), sent), (4, 1), "{reports:?}");
        for report in reports {
            let why = report.skipped.unwrap_or_default();
            let skipped = report.handle == "codex-agent-03";
            assert_eq!(why.contains(name), skipped, "{why}");
            assert_eq!(report.tick.is_none(), skipped, "{why}");
        }
    }
}

// Such a link stops nobody while no watcher holds the file.
// trace:TASK-4346 | ai:claude
#[test]
fn task_4346_linked_thread_lock_works_while_its_file_is_free() {
    for name in ["watch.lock", "serve.lock"] {
        let r = mail_repo();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        register_self(&r.main, "codex-agent-02", Some("armed"));
        drop(lock_file(&state.join(name)).unwrap());
        std::fs::create_dir(state.join(THREAD)).unwrap();
        std::fs::hard_link(state.join(name), state.join(THREAD).join("thread.lock")).unwrap();
        let mut held = Ledger::new(&r.main, THREAD, "codex-agent-02");
        let ids = vec!["m1".into()];
        held.inflight = Some(Receipt {
            ids,
            at: 1.0,
            ..Receipt::default()
        });
        let thread = ThreadState::open(state, THREAD).unwrap();
        thread.write(&held, 1.0).unwrap();
        drop(thread);

        let mut lock = WatchLock::acquire(state, &r.main).unwrap();
        lock.start_serving(state, Duration::from_secs(2)).unwrap();
        let busy = recover_thread(state, THREAD, true).unwrap_err();
        assert!(busy.to_string().contains(name), "{busy}");
        drop(lock);
        assert!(recover_thread(state, THREAD, true).unwrap());

        // A single pass holds watch.lock, but not serve.lock.
        let lock = WatchLock::acquire(state, &r.main).unwrap();
        let own = own("operator", None);
        let pass = run_once(&options(&r, state), &lock, &own, &FakeQueue::ok());
        assert_eq!(pass[0].tick.is_some(), name == "serve.lock", "{pass:?}");
    }
}

// trace:TASK-4346 | ai:codex
#[test]
fn task_4346_serving_lock_retries_shared_probe_and_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let path = state.join("serve.lock");
    let mut lock = WatchLock::acquire(state, state).unwrap();
    let probe = lock_file(&path).unwrap();
    fs2::FileExt::try_lock_shared(&probe).unwrap();
    let err = lock
        .start_serving(state, Duration::from_millis(25))
        .unwrap_err();
    assert!(err.to_string().contains(path.to_str().unwrap()), "{err}");
    assert!(err.to_string().contains("timed out"), "{err}");
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(probe);
    });
    // Only a guard against a hang: a busy machine may release late.
    lock.start_serving(state, Duration::from_secs(10)).unwrap();
    release.join().unwrap();
    let probe = lock_file(&path).unwrap();
    assert_eq!(
        fs2::FileExt::try_lock_shared(&probe).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

/// A state root whose thread.lock is a hard link to the watcher's `name`, which
/// a second descriptor holds for `time`.
fn linked_lock_held_for(name: &str, time: Duration) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let state = ThreadState::open(root.path(), THREAD).unwrap();
    state.write(&ledger(), 1.0).unwrap();
    let (path, thread) = (root.path().join(name), state.dir.join("thread.lock"));
    let held = lock_file(&path).unwrap();
    std::fs::remove_file(&thread).unwrap();
    std::fs::hard_link(&path, thread).unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(time);
        drop(held);
    });
    root
}

// trace:TASK-4381 | ai:claude
#[test]
fn task_4381_recover_takes_a_just_released_linked_lock() {
    for name in ["watch.lock", "serve.lock"] {
        let root = linked_lock_held_for(name, Duration::from_millis(100));
        recover_thread(root.path(), THREAD, true).unwrap();
    }
}

// trace:TASK-4381 | ai:claude
#[test]
fn task_4381_watcher_starts_after_one_that_just_ended() {
    let root = linked_lock_held_for("watch.lock", Duration::from_millis(100));
    WatchLock::acquire(root.path(), root.path()).unwrap();
}

// trace:TASK-4381 | ai:claude
#[test]
fn task_4381_held_watcher_lock_is_still_refused() {
    let dir = linked_lock_held_for("watch.lock", Duration::from_secs(600));
    let root = dir.path();
    let recover = || recover_thread(root, THREAD, true).err().unwrap();
    let acquire = || WatchLock::acquire(root, root).err().unwrap();
    let linked = format!(
        "thread.lock is a hard link to the watcher's watch.lock; remove {}/thread.lock",
        root.join(THREAD).display()
    );
    let owned = "another mail-wake watcher owns this project";
    let cases: [(&dyn Fn() -> anyhow::Error, &str); 2] = [(&recover, &linked), (&acquire, owned)];
    for (refused, message) in cases {
        let start = std::time::Instant::now();
        assert_eq!(format!("{:#}", refused()), message);
        let waited = start.elapsed().as_millis();
        assert!((400..5000).contains(&waited), "{waited} ms");
    }
}

// The watcher wakes an armed session for its own handle and role mail only,
// never advisor mail, and never a session that is not armed.
// trace:TASK-HOME-2146.AC1 trace:TASK-HOME-2146.AC3 | ai:codex
#[test]
fn task_home_2146_running_watcher_delivers_after_unavailable_probe() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for stub in [None, Some("#!/bin/sh\nexit 1\n")] {
        check_running_watcher_delivery(stub);
    }
}

fn check_running_watcher_delivery(stub: Option<&str>) {
    let r = mail_repo();
    let state = tempfile::tempdir().unwrap();
    for (id, to) in [
        ("to-handle", "codex-agent-02"),
        ("to-role", "implementer"),
        ("to-advisor", "advisor"),
    ] {
        crate::mailbox_store::write_message(&r.sib, &mail(id, to, 10, false)).unwrap();
    }
    let path = register_self(&r.main, "codex-agent-02", Some("pending"));
    let queue = FakeQueue::ok();
    let bin = state.path();
    let watcher = own("operator", None);
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&["PATH"]);
    env.set_key("XDG_CONFIG_HOME", bin);
    env.set_key("XDG_STATE_HOME", bin);
    let state = state_root(&r.main);
    let opts = options(&r, &state);
    write_managed_test_unit(&r.main);
    if let Some(script) = stub {
        crate::test_exec::write_executable(&bin.join("systemctl"), script);
    }
    env.set_key("PATH", bin);
    let confirm = || confirm_service(&r.main, &mut || true, &mut false);
    let path_lock = state.join("serve.lock");
    assert!(confirm().is_err() && !state.exists());
    let mut lock = WatchLock::acquire(&state, &r.main).unwrap();
    lock.start_serving(&state, Duration::from_secs(2)).unwrap();
    let moved = state.join("other.lock");
    std::fs::rename(&path_lock, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &path_lock).unwrap();
    assert!(confirm().is_err() && path_lock.is_symlink());
    std::fs::rename(&moved, &path_lock).unwrap();
    assert!(confirm_manager(&unit_name(&r.main), &mut || true, &mut false).is_err());
    assert!(
        run_once(&opts, &lock, &watcher, &queue).is_empty(),
        "unarmed"
    );
    let (events, observed) = std::sync::mpsc::channel();
    crate::mail_wake_watch::TEST_EVENTS.with(|slot| slot.replace(Some(events)));
    let start = crate::mail_wake_watch::start;
    let pid = std::process::id();
    let _stop = start(&r.main, "codex", pid, std::time::Instant::now()).unwrap();
    let event = || observed.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(event(), (pid, true));
    assert_eq!(event(), (pid, false));
    drop(env);
    let reports = run_once(&opts, &lock, &watcher, &queue);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let tick = reports[0]
        .tick
        .as_ref()
        .unwrap_or_else(|| panic!("{reports:?}"));
    assert!(tick.queue_submitted);
    assert_eq!(tick.ids, vec!["to-handle", "to-role"]);
    assert!(!queue.sent.borrow()[0].contains("to-advisor"));

    // Only the watcher holding the lock reads the armed row's own inbox.
    let audience = crate::mailbox_wake::audience_for_recipient(
        &watcher,
        "codex-agent-02",
        Some((&lock, &path)),
    )
    .unwrap();
    assert_eq!(
        audience.keys().collect::<Vec<_>>(),
        vec!["codex-agent-02", "implementer"]
    );

    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("mail_wake = \"armed\"", "mail_wake = \"retired\""),
    )
    .unwrap();
    assert!(run_once(&opts, &lock, &watcher, &queue).is_empty());
    assert!(crate::mailbox_wake::audience_for_recipient(
        &watcher,
        "codex-agent-02",
        Some((&lock, &path))
    )
    .is_err());
    assert!(
        state.join(THREAD).join("ledger.json").exists(),
        "retiring keeps the ledger"
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[("XDG_STATE_HOME", bin.to_str().unwrap())]);
    let serve = lock.serve.take().unwrap();
    fs2::FileExt::try_lock_shared(&serve).unwrap();
    assert!(!watcher_running(&r.main));
    drop(serve);
    drop(lock);
    assert!(path_lock.is_file());
    assert!(!watcher_running(&r.main));
}

// trace:TASK-HOME-2146.AC3 | ai:codex
#[test]
fn task_home_2146_linked_watcher_state_does_not_confirm_service() {
    if !crate::test_env::run_path_isolated_test() {
        check_linked_watcher_lock(true);
    }
}

// trace:TASK-HOME-2146.AC3 | ai:codex
#[test]
fn task_home_2146_hard_linked_watcher_lock_does_not_confirm_service() {
    if !crate::test_env::run_path_isolated_test() {
        check_linked_watcher_lock(false);
    }
}

fn check_linked_watcher_lock(link_state: bool) {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let row = register_self(project, "codex-agent-02", Some("pending"));
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&["PATH"]);
    for key in ["PATH", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
        env.set_key(key, project);
    }
    write_managed_test_unit(project);
    let state = state_root(project);
    let path = state.join("serve.lock");
    let mut lock = WatchLock::acquire(&state, project).unwrap();
    lock.start_serving(&state, Duration::from_secs(2)).unwrap();
    let expected_entries = if link_state {
        let moved = state.with_extension("moved");
        std::fs::rename(&state, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &state).unwrap();
        2
    } else {
        std::fs::hard_link(&path, state.join("other.lock")).unwrap();
        3
    };
    let before = std::fs::read(&row).unwrap();
    let entry = toml::from_str(std::str::from_utf8(&before).unwrap()).unwrap();
    let confirmed = confirm_service(project, &mut || true, &mut false);
    if let Ok(result) = confirmed {
        crate::mail_wake::arm_pending(project, &entry, |_| result);
    }
    assert_eq!(
        std::fs::read(&row).unwrap(),
        before,
        "row must stay pending"
    );
    assert!(std::fs::read(&path).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(&state).unwrap().count(), expected_entries);
}

#[test]
fn story_home_096_unit_quotes_specifiers_and_carries_its_marker() {
    let text = unit_text(
        Path::new("/home/u/100%$proj"),
        Path::new("/bin/aida"),
        Path::new("/bin/codex"),
    )
    .unwrap();
    assert!(text.starts_with(&format!("# {UNIT_MARKER}\n")));
    assert!(text.contains("\"/home/u/100%%$$proj\""));
    assert!(text.contains(
        "ExecStart=\"/bin/aida\" \"mailbox\" \"wake-run\" \"--project\" \"/home/u/100%%$$proj\" \
         \"--codex\" \"/bin/codex\""
    ));
    assert_eq!(
        unit_name(Path::new("/a")),
        format!("aida-mail-wake-{}.service", project_key(Path::new("/a")))
    );
}

/// AIDA starts even when systemd cannot enter the project folder, and only its
/// own status for an absent folder is final.
// trace:BUG-2995 | ai:claude
#[test]
fn bug_2995_a_missing_project_folder_is_final_for_the_wake_unit() {
    let text = unit_text(
        Path::new("/gone"),
        Path::new("/bin/aida"),
        Path::new("/bin/codex"),
    )
    .unwrap();
    let (_, service) = text.split_once("\n[Service]\n").unwrap();
    let (service, _) = service.split_once("\n[Install]\n").unwrap();
    let lines: Vec<_> = service.lines().collect();
    assert!(lines.contains(&"WorkingDirectory=-/gone"), "{text}");
    assert!(lines.contains(&"Restart=on-failure"), "{text}");
    let mut finals = lines
        .iter()
        .filter(|l| l.starts_with("RestartPreventExitStatus="));
    assert_eq!(finals.next(), Some(&"RestartPreventExitStatus=79"));
    assert_eq!(finals.next(), None);
}

// `wake-snapshot --recipient` narrows, never widens: another session's
// armed inbox is refused to any caller that does not hold the watcher lock,
// and a second watcher cannot take the lock.
#[test]
fn story_home_096_recipient_narrows_and_only_the_watcher_reads_an_armed_row() {
    use crate::mailbox_wake::audience_for_recipient;
    let r = mail_repo();
    let state = tempfile::tempdir().unwrap();
    let path = register_self(&r.main, "codex-agent-02", Some("armed"));
    let stranger = own("codex-agent-07", Some("reviewer"));
    let err = audience_for_recipient(&stranger, "codex-agent-02", None).unwrap_err();
    assert!(format!("{err:#}").contains("only the project's mail-wake watcher"));

    let lock = WatchLock::acquire(state.path(), &r.main).unwrap();
    assert!(
        WatchLock::acquire(state.path(), &r.main).is_err(),
        "one watcher"
    );
    // The watcher reads only the row that names the recipient, in its project.
    assert!(audience_for_recipient(&stranger, "codex-agent-03", Some((&lock, &path))).is_err());
    let elsewhere = tempfile::tempdir().unwrap();
    let foreign = elsewhere.path().join("codex-1.toml");
    std::fs::copy(&path, &foreign).unwrap();
    assert!(lock.armed_audience(&foreign, "codex-agent-02").is_err());
    assert!(audience_for_recipient(&stranger, "codex-agent-02", Some((&lock, &path))).is_ok());
}

// An agent asking for its OWN handle reads its own audience whether or not a
// row is armed, as before slice 1.
#[test]
fn story_home_096_own_handle_without_an_armed_row_reads_its_own_audience() {
    let r = mail_repo();
    register_self(&r.main, "codex-agent-02", None);
    let me = own("codex-agent-02", Some("implementer"));
    let audience =
        crate::mailbox_wake::audience_for_recipient(&me, "codex-agent-02", None).unwrap();
    assert_eq!(audience.keys().collect::<Vec<_>>(), vec!["codex-agent-02"]);
}

// `--recover` needs exactly one of `--accepted` / `--retry`.
#[test]
fn story_home_096_recover_requires_exactly_one_outcome() {
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[clap(subcommand)]
        command: crate::cli::MailboxCommand,
    }
    let parse = |extra: &[&str]| {
        let mut argv = vec!["mailbox", "wake-run"];
        argv.extend_from_slice(extra);
        Cli::try_parse_from(argv).map(|_| ())
    };
    assert!(parse(&["--recover", THREAD]).is_err(), "bare --recover");
    assert!(parse(&["--recover", THREAD, "--accepted", "--retry"]).is_err());
    assert!(parse(&["--accepted"]).is_err(), "outcome without --recover");
    assert!(parse(&["--recover", THREAD, "--accepted"]).is_ok());
    assert!(parse(&["--recover", THREAD, "--retry"]).is_ok());
    assert!(parse(&["--once"]).is_ok());
}

// A recover waits for the watcher's in-progress step on that thread and
// applies on top of what the watcher wrote, so neither overwrites the other.
#[test]
fn story_home_096_recover_waits_for_the_watcher_thread_lock() {
    let root = tempfile::tempdir().unwrap();
    let mut held = ledger();
    held.inflight = Some(Receipt {
        ids: vec!["m1".into()],
        at: 1.0,
        ..Receipt::default()
    });
    let watcher = ThreadState::open(root.path(), THREAD).unwrap();
    watcher.write(&ledger(), 1.0).unwrap();
    let state_root = root.path().to_path_buf();
    let recovering = std::thread::spawn(move || recover_thread(&state_root, THREAD, true).unwrap());
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !recovering.is_finished(),
        "recover waits for the thread lock"
    );
    // The watcher's step ends with an in-flight submission, then unlocks.
    watcher.write(&held, 2.0).unwrap();
    drop(watcher);
    assert!(
        recovering.join().unwrap(),
        "recover saw the watcher's write"
    );
    let after = ThreadState::open(root.path(), THREAD)
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    assert!(after.inflight.is_none());
    assert!(after.accepted.contains("m1"));
}

// Arming or retiring is the session's own act or the operator's, as with
// `agent stop`: another agent is refused.
#[test]
fn story_home_096_wake_arm_is_the_owner_or_the_operator_only() {
    use crate::agent_launch::require_wake_authority;
    let r = mail_repo();
    register_self(&r.main, "codex-agent-02", None);
    let (_, row) = crate::agent_registry::load_active_entries(&r.main)
        .into_iter()
        .next()
        .unwrap();
    let no_human = || -> Result<()> { bail!("not a direct terminal") };
    assert!(require_wake_authority(&row, Some("codex-agent-02"), no_human).is_ok());
    let err = require_wake_authority(&row, Some("codex-agent-07"), no_human).unwrap_err();
    assert!(format!("{err:#}").contains("only the session itself or the operator"));
    assert!(require_wake_authority(&row, None, no_human).is_err());
    assert!(require_wake_authority(&row, Some("codex-agent-07"), || Ok(())).is_ok());
}

// trace:BUG-2397 | ai:codex
#[test]
fn bug_2397_working_directory_is_literal_and_exec_keeps_argv_escaping() {
    let text = unit_text(
        Path::new("/home/joe/ai/aida"),
        Path::new("/bin/true"),
        Path::new("/bin/true"),
    )
    .unwrap();
    assert!(text.contains("\nWorkingDirectory=-/home/joe/ai/aida\n"));
    let text = unit_text(
        Path::new("/home/u/a space/100%$proj"),
        Path::new("/bin/true"),
        Path::new("/bin/true"),
    )
    .unwrap();
    assert!(text.contains("\nWorkingDirectory=-/home/u/a space/100%%$proj\n"));
    assert!(text.contains("\"/home/u/a space/100%%$$proj\""));
    for path in ["relative", "/p\n[Service]", "/p\r", "/p\t", "/p ", "/p\\"] {
        assert!(working_directory(Path::new(path)).is_err(), "{path:?}");
    }
}

// This only parses temporary fixtures; it never loads a unit into a manager.
// trace:BUG-2397 | ai:codex
#[test]
fn bug_2397_generated_units_pass_systemd_analyze_when_available() {
    if which("systemd-analyze").is_none() {
        eprintln!("SKIP systemd-analyze is unavailable");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for project in ["/home/joe/ai/aida", "/home/u/a space/100%$proj"] {
        let path = dir.path().join("mail-wake.service");
        std::fs::write(
            &path,
            unit_text(
                Path::new(project),
                Path::new("/bin/true"),
                Path::new("/bin/true"),
            )
            .unwrap(),
        )
        .unwrap();
        let output = std::process::Command::new("systemd-analyze")
            .args(["verify", "--man=no"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

// All manager calls go to a stub under a fake HOME in a one-test child.
// Failed installs must return before printing their success announcement.
// trace:BUG-2397 | ai:codex
#[test]
fn bug_2397_install_failures_and_runtime_status_use_stub_manager() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        assert!(!String::from_utf8_lossy(&output.stdout).contains("installed aida-mail-wake-"));
        return;
    }
    let r = mail_repo();
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let stub = bin.join("systemctl");
    let log = home.path().join("calls");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let mut env = crate::test_env::EnvVarsGuard::set(&[
        ("HOME", home.path().to_str().unwrap()),
        ("XDG_CONFIG_HOME", home.path().to_str().unwrap()),
        ("PATH", &path),
    ]);
    let write_stub = |body: &str| {
        std::fs::write(
            &stub,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n{}\n", log.display(), body),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    };
    for (fail, expected) in [("daemon-reload", 1), ("enable", 3), ("is-active", 4)] {
        std::fs::write(&log, "").unwrap();
        write_stub(&format!(
            "if [ \"$2\" = '{fail}' ]; then exit 9; fi\nexit 0"
        ));
        let error = service(
            &r.main,
            crate::mailbox_cmd::WakeServiceAction::Install,
            Some(Path::new("/bin/true")),
            false,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains(fail), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().lines().count(),
            expected
        );
        assert!(
            unit_path(&unit_name(&r.main)).is_file(),
            "file presence survives activation failure"
        );
    }
    write_stub("exit 0");
    install_unit(
        &unit_path(&unit_name(&r.main)),
        &unit_name(&r.main),
        "fixture",
    )
    .unwrap();
    for (active, sub, result, running, failed) in [
        ("active", "running", "success", true, false),
        ("inactive", "dead", "success", false, false),
        ("failed", "failed", "exit-code", false, true),
    ] {
        write_stub(&format!("printf 'LoadState=loaded\\nActiveState={active}\\nSubState={sub}\\nResult={result}\\n'"));
        let runtime = service_runtime(&unit_name(&r.main));
        assert_eq!(runtime["running"], running);
        assert_eq!(runtime["failed"], failed);
        assert_eq!(runtime["result"], result);
    }
    write_stub("exit 7");
    let runtime = service_runtime(&unit_name(&r.main));
    assert!(runtime["running"].is_null());
    assert!(runtime["error"].as_str().unwrap().contains("show"));
    std::fs::remove_file(&stub).unwrap();
    env.set_key("PATH", &bin);
    let error = systemctl(&["daemon-reload"]).unwrap_err();
    assert!(format!("{error:#}").contains("systemctl --user daemon-reload"));
}

// End to end for a hand-started Codex seat (`aida session start` then
// `codex`): its SessionStart hook's row arms, mail to its handle queues
// exactly one notification, and ending the session retires the row.
// trace:STORY-2256 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-279.ac0721fb | ai:claude
#[test]
fn story_2256_hand_started_codex_session_arms_wakes_once_and_retires() {
    let r = mail_repo();
    let state = tempfile::tempdir().unwrap();
    crate::mailbox_store::write_message(&r.sib, &mail("to-handle", "codex-agent-02", 10, false))
        .unwrap();
    // The row as a hand-started session's own SessionStart hook writes it:
    // no launcher, no mail-wake decision, the hook's exact thread id.
    let path = register_self(&r.main, "codex-agent-02", None);
    let mut row: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    row.remove("native_session_id");
    row.insert(
        "claude_session_id".into(),
        toml::Value::String(THREAD.into()),
    );
    row.insert(
        "source".into(),
        toml::Value::String("session-start-hook".into()),
    );
    std::fs::write(&path, toml::to_string(&row).unwrap()).unwrap();
    let entry: AgentRegistryEntry =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(entry.mail_wake, None);

    let installs = std::cell::Cell::new(0);
    let armed = crate::mail_wake::arm_session(
        &r.main,
        &entry,
        None,
        || None,
        |_| {
            installs.set(installs.get() + 1);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(armed.state, MailWake::Armed);
    assert_eq!(installs.get(), 1, "the hook installs the missing service");
    let on_disk: AgentRegistryEntry =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(on_disk.mail_wake, Some(MailWake::Armed));
    assert_eq!(row_thread(&on_disk).as_deref(), Some(THREAD));

    let queue = FakeQueue::ok();
    let opts = options(&r, state.path());
    let lock = WatchLock::acquire(state.path(), &r.main).unwrap();
    let watcher = own("operator", None);
    let reports = run_once(&opts, &lock, &watcher, &queue);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let tick = reports[0]
        .tick
        .as_ref()
        .unwrap_or_else(|| panic!("{reports:?}"));
    assert!(tick.queue_submitted);
    assert_eq!(tick.ids, vec!["to-handle"]);
    run_once(&opts, &lock, &watcher, &queue);
    assert_eq!(queue.sent.borrow().len(), 1, "exactly one notification");

    let ended = crate::agent_registry::mark_agent_ended(&r.main, "codex", std::process::id())
        .unwrap()
        .unwrap();
    assert_eq!(ended.mail_wake, Some(MailWake::Retired));
    assert!(run_once(&opts, &lock, &watcher, &queue).is_empty());
    assert_eq!(queue.sent.borrow().len(), 1);
}

// trace:BUG-2424 | ai:codex
#[test]
fn restart_enabled_mail_wake_services_reports_each_and_continues_after_failure() {
    let mut calls = Vec::new();
    let mut out = Vec::new();
    restart_enabled_services_with(&mut out, |args| {
        calls.push(args.join(" "));
        if args[0] == "list-unit-files" {
            return Ok(ok_run("aida-mail-wake-a.service enabled enabled\naida-mail-wake-b.service enabled-runtime -\naida-mail-wake-c.service enabled enabled\naida-mail-wake-disabled.service disabled enabled\nunrelated.service enabled enabled\naida-mail-wake-a.service enabled enabled\naida-mail-wake-;bad.service enabled enabled\n"));
        }
        if args[1] == "aida-mail-wake-a.service" {
            anyhow::bail!("manager refused");
        }
        if args[1] == "aida-mail-wake-c.service" {
            return Ok(failed_run("Job for aida-mail-wake-c.service failed.\n"));
        }
        Ok(ok_run(""))
    }).unwrap();
    assert_eq!(
        calls[0], "list-unit-files --type=service --no-legend --no-pager",
        "discovery passes no unit pattern"
    );
    assert_eq!(
        &calls[1..],
        [
            "reset-failed aida-mail-wake-a.service",
            "restart aida-mail-wake-a.service",
            "reset-failed aida-mail-wake-b.service",
            "restart aida-mail-wake-b.service",
            "reset-failed aida-mail-wake-c.service",
            "restart aida-mail-wake-c.service"
        ]
    );
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("systemctl --user restart aida-mail-wake-a.service"));
    assert!(out.contains("Restarted mail-wake service: aida-mail-wake-b.service"));
    assert!(out.contains("could not restart mail-wake service aida-mail-wake-c.service"));
    assert!(out.contains("Job for aida-mail-wake-c.service failed."));
}

// trace:BUG-2424 | ai:claude
fn ok_run(stdout: &str) -> SystemctlRun {
    SystemctlRun {
        success: true,
        code: Some(0),
        status: "exit status: 0".into(),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

// trace:BUG-2424 | ai:claude
fn failed_run(stderr: &str) -> SystemctlRun {
    SystemctlRun {
        success: false,
        code: Some(1),
        status: "exit status: 1".into(),
        stdout: String::new(),
        stderr: stderr.into(),
    }
}

// What systemd 255 actually returns when nothing is listed: with no pattern
// and no mail-wake unit, a zero exit whose listing holds only foreign units;
// when a listing matches nothing, a nonzero exit with no output at all
// (`--no-legend` suppresses "0 unit files listed."). Both mean zero units.
// trace:BUG-2424 | ai:codex
// trace:BUG-2424 | ai:claude
#[test]
fn restart_mail_wake_empty_and_unavailable_manager() {
    let mut out = Vec::new();
    let mut restarts = 0;
    restart_enabled_services_with(&mut out, |args| {
        if args[0] == "restart" {
            restarts += 1;
        }
        Ok(ok_run(
            "dbus.service static -\nsyncthing.service enabled enabled\n",
        ))
    })
    .unwrap();
    for empty in ["", "0 unit files listed.\n"] {
        restart_enabled_services_with(&mut out, |args| {
            if args[0] == "restart" {
                restarts += 1;
            }
            Ok(SystemctlRun {
                stdout: empty.into(),
                ..failed_run("")
            })
        })
        .unwrap();
    }
    assert_eq!(restarts, 0);
    assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));

    let no_bus = restart_enabled_services_with(&mut out, |_| {
        Ok(failed_run("Failed to connect to bus: No medium found\n"))
    })
    .unwrap_err();
    assert!(format!("{no_bus:#}").contains("Failed to connect to bus"));
    assert!(restart_enabled_services_with(&mut out, |_| anyhow::bail!("no user manager")).is_err());
}

#[test]
fn bug_2909_s2a_cron_systemctl_child_environment() {
    use aida_core::exec_context::Environment;
    use std::ffi::OsStr;

    let env = Environment::default();
    let command = mail_wake_systemctl_command(&env, 1234, |bus| {
        assert_eq!(bus, Path::new("/run/user/1234/bus"));
        true
    });
    assert_eq!(
        command.get_envs().collect::<Vec<_>>(),
        [
            (
                OsStr::new("DBUS_SESSION_BUS_ADDRESS"),
                Some(OsStr::new("unix:path=/run/user/1234/bus"))
            ),
            (
                OsStr::new("XDG_RUNTIME_DIR"),
                Some(OsStr::new("/run/user/1234"))
            )
        ]
    );
    let with_runtime = env
        .clone()
        .with_value("XDG_RUNTIME_DIR", Some("/other".into()));
    let command = mail_wake_systemctl_command(&with_runtime, 1234, |_| panic!("unexpected probe"));
    assert_eq!(command.get_envs().count(), 0);
    let with_dbus = env
        .clone()
        .with_value("DBUS_SESSION_BUS_ADDRESS", Some("unix:path=/other".into()));
    let command = mail_wake_systemctl_command(&with_dbus, 1234, |_| true);
    assert_eq!(command.get_envs().count(), 1);
    assert_eq!(command.get_envs().next().unwrap().0, "XDG_RUNTIME_DIR");

    let command = mail_wake_systemctl_command(&env, 1234, |_| false);
    assert_eq!(command.get_envs().count(), 0);
    let error = restart_enabled_services_with(&mut Vec::new(), |args| {
        assert_eq!(args[0], "list-unit-files");
        Ok(failed_run("Failed to connect to bus: No medium found"))
    })
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("Failed to connect to bus: No medium found"));
}

// trace:TASK-3366 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn proc_identity_s4_changed_thread_is_not_queued() {
    let r = mail_repo();
    let state = tempfile::tempdir().unwrap();
    let path = register_self(&r.main, "codex-agent-02", Some("armed"));
    let original: AgentRegistryEntry =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut successor = original.clone();
    successor.native_session_id = Some("01a185ba-0000-7000-8000-000000000099".into());
    crate::agent_registry::write_entry(&r.main, &successor).unwrap();
    let queue = FakeQueue::ok();
    let opts = options(&r, state.path());
    let lock = WatchLock::acquire(state.path(), &r.main).unwrap();
    let error = watch_row(
        &opts,
        &lock,
        &own("operator", None),
        &queue,
        &path,
        &original,
    )
    .unwrap_err();
    assert!(error.to_string().contains("registry row changed"));
    assert!(queue.sent.borrow().is_empty());
}

// trace:TASK-3366 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn proc_identity_s4_submission_releases_allocator_and_detects_replacement() {
    struct ReplacingQueue<'a> {
        project: &'a Path,
        row: AgentRegistryEntry,
    }
    impl ThreadQueue for ReplacingQueue<'_> {
        fn submit(&self, _: &str, _: &str) -> Result<(), QueueError> {
            // This would time out if watch_row held the allocator across I/O.
            crate::agent_registry::write_entry(self.project, &self.row).unwrap();
            Ok(())
        }
    }
    let r = mail_repo();
    let state = tempfile::tempdir().unwrap();
    crate::mailbox_store::write_message(&r.sib, &mail("wake", "codex-agent-02", 10, false))
        .unwrap();
    let path = register_self(&r.main, "codex-agent-02", Some("armed"));
    let original: AgentRegistryEntry =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut successor = original.clone();
    successor.native_session_id = Some("01a185ba-0000-7000-8000-000000000099".into());
    let queue = ReplacingQueue {
        project: &r.main,
        row: successor,
    };
    let opts = options(&r, state.path());
    let lock = WatchLock::acquire(state.path(), &r.main).unwrap();
    let report = watch_row(
        &opts,
        &lock,
        &own("operator", None),
        &queue,
        &path,
        &original,
    )
    .unwrap();
    assert!(report.submitted && report.error.unwrap().contains("registry row changed"));
    // Queue acceptance remains recorded even when the generation changed.
    let ledger = ThreadState::open(state.path(), THREAD)
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    assert!(ledger.accepted.contains("wake"));
}

pub(crate) fn stub_manager_path(dir: &Path) -> crate::test_env::EnvVarsGuard {
    let dir = dir.to_str().unwrap();
    let path = format!("{dir}:/usr/bin:/bin");
    crate::test_env::EnvVarsGuard::set(&[("XDG_CONFIG_HOME", dir), ("PATH", &path)])
}

pub(crate) fn write_managed_test_unit(project: &Path) -> PathBuf {
    let unit = unit_path(&unit_name(project));
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, format!("# {UNIT_MARKER}\nfixture contents\n")).unwrap();
    unit
}

// trace:TASK-HOME-2146.AC3 | ai:codex
#[test]
fn task_home_2146_launcher_confirms_and_recovers_interrupted_service() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut env = stub_manager_path(root);
    env.set_key("XDG_STATE_HOME", root);
    let _lock = WatchLock::acquire(&state_root(root), root).unwrap();
    let unit = write_managed_test_unit(root);
    let target = root.join("managed.service");
    std::fs::rename(&unit, &target).unwrap();
    std::os::unix::fs::symlink(&target, &unit).unwrap();
    let original = std::fs::read_to_string(&unit).unwrap();
    let log = root.join("calls");
    let active = root.join("active");
    let stub = root.join("systemctl");
    let write_stub = |enable: &str| {
        crate::test_exec::write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$2\" >> '{}'\ncase \"$2\" in\nis-active) test -f '{}' || exit 3;;\nenable) {};;\nesac\n",
            log.display(), active.display(), enable,
        ),
    )
    };
    let confirm = |root: &Path| confirm_service(root, &mut || true, &mut false).unwrap();
    let enable = format!("touch '{}'", active.display());
    write_stub(&enable);
    std::fs::write(&active, "").unwrap();
    confirm(root).unwrap();
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "is-active\n");
    std::fs::remove_file(&active).unwrap();
    std::fs::remove_file(&log).unwrap();

    // The hook's installation check passes without restoring the inactive unit.
    ensure_service(root).unwrap();
    assert!(!active.exists() && !log.exists());
    confirm(root).unwrap();
    assert!(active.exists());
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "is-active\ndaemon-reload\nreset-failed\nenable\nis-active\n"
    );
    assert_eq!(std::fs::read_to_string(&unit).unwrap(), original);

    std::fs::remove_file(&active).unwrap();
    write_stub("exit 9");
    let process = aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
    let row = crate::mail_wake_watch::tests::fixture_row(root, &process);
    crate::agent_registry::write_entry(root, &row).unwrap();
    let mut retry = false;
    let mut confirm_retry = |root: &Path| confirm_service(root, &mut || true, &mut retry);
    assert!(confirm_retry(root).is_err());
    let out =
        crate::mail_wake::arm_pending(root, &row, |root| confirm_retry(root).unwrap()).unwrap();
    assert_eq!(out.state, MailWake::Failed);
    assert!(out.warning.unwrap().contains("enable --now"));
    let entries = crate::agent_registry::load_entries(root);
    assert_eq!(entries[0].1.mail_wake, Some(MailWake::Failed));
    assert_eq!(std::fs::read_to_string(&unit).unwrap(), original);

    std::fs::write(&unit, "foreign unit").unwrap();
    let calls = std::fs::read_to_string(&log).unwrap();
    let error = confirm(root).unwrap_err();
    assert!(error.to_string().contains("not managed by AIDA"));
    assert_eq!(std::fs::read_to_string(&log).unwrap(), calls);
}

// trace:TASK-HOME-2146.AC3 | ai:codex
#[test]
fn task_home_2146_activation_error_retries_once() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _env = stub_manager_path(root);
    write_managed_test_unit(root);
    let set = |script: &str| crate::test_exec::write_executable(&root.join("systemctl"), script);
    for (command, recover) in [
        ("enable", true),
        ("enable", false),
        ("daemon-reload", true),
        ("daemon-reload", false),
    ] {
        let mut retry = false;
        let failing =
            format!("#!/bin/sh\ncase \"$2\" in\nis-active) exit 3;;\n{command}) exit 9;;\nesac\n");
        let mut confirm = || confirm_service(root, &mut || true, &mut retry);
        set(&failing);
        assert!(confirm().is_err(), "{command}");
        set("#!/bin/sh\nexit 1\n");
        assert!(confirm().is_err());
        if recover {
            set("#!/bin/sh\ncase \"$2\" in\nis-active) test -e \"$XDG_CONFIG_HOME/active\" || exit 3;;\nenable) : > \"$XDG_CONFIG_HOME/active\";;\nesac\n");
            confirm().unwrap().unwrap();
            std::fs::remove_file(root.join("active")).unwrap();
        } else {
            set(&failing);
            let error = confirm().unwrap().unwrap_err();
            assert!(error.to_string().contains(command));
        }
    }
}

/// Like systemd after the start limit: `enable --now` reports success but the
/// unit only becomes active when its failures were reset first.
// trace:BUG-2995 | ai:claude
#[test]
fn bug_2995_a_unit_at_its_start_limit_is_started_again() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _env = stub_manager_path(root);
    write_managed_test_unit(root);
    crate::test_exec::write_executable(
        &root.join("systemctl"),
        "#!/bin/sh\ncd \"$XDG_CONFIG_HOME\" || exit 1\ncase \"$2\" in\n\
         is-active) test -e active || exit 3;;\n\
         reset-failed) : > reset;;\n\
         enable) if test -e reset; then : > active; fi;;\nesac\n",
    );
    confirm_service(root, &mut || true, &mut false)
        .unwrap()
        .unwrap();
    for made in ["reset", "active"] {
        std::fs::remove_file(root.join(made)).unwrap();
    }
    install_unit(&root.join("unit"), "aida-mail-wake-x.service", "fixture").unwrap();
}

// trace:BUG-2995 | ai:claude
#[test]
fn bug_2995_a_running_watcher_stops_only_when_its_project_stays_gone() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join(".aida");
    let mut before = false;
    let mut pass = |there: bool| {
        if there {
            std::fs::create_dir(&marker).unwrap();
        } else if marker.exists() {
            std::fs::remove_dir(&marker).unwrap();
        }
        still_gone(dir.path(), &mut before)
    };
    assert!(!pass(true));
    // Away for one pass, then back: it keeps running, and counts anew.
    assert!(!pass(false));
    assert!(!pass(true));
    assert!(!pass(false));
    assert!(pass(false));
    // Whatever AIDA could still find a store in keeps the service.
    for folder in [".aida", ".aida-store", ".git"] {
        std::fs::create_dir(dir.path().join(folder)).unwrap();
        assert!(!project_gone(dir.path()), "{folder}");
        std::fs::remove_dir(dir.path().join(folder)).unwrap();
    }
    for file in ["requirements.yaml", "requirements.db", ".git"] {
        std::fs::write(dir.path().join(file), "").unwrap();
        assert!(!project_gone(dir.path()), "{file}");
        std::fs::remove_file(dir.path().join(file)).unwrap();
    }
    // So does a folder that cannot be read.
    use std::os::unix::fs::PermissionsExt;
    let allow = |mode| std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(mode));
    allow(0o000).unwrap();
    let denied = std::fs::symlink_metadata(&marker).unwrap_err().kind();
    let gone = project_gone(dir.path());
    allow(0o700).unwrap();
    // Root can read any folder.
    assert_eq!(gone, denied == std::io::ErrorKind::NotFound);
    assert!(project_gone(dir.path()));
}

// trace:BUG-2995 | ai:claude
#[test]
fn bug_2995_the_wake_unit_has_a_start_limit() {
    let path = Path::new("/bin/true");
    let text = unit_text(Path::new("/project"), path, path).unwrap();
    // systemd ignores both lines outside [Unit].
    let section = text.split("[Service]").next().unwrap();
    let lines: Vec<&str> = section.lines().collect();
    assert!(lines.contains(&"StartLimitIntervalSec=7200"), "{text}");
    assert!(lines.contains(&"StartLimitBurst=100"), "{text}");
}

// trace:TASK-HOME-2146.AC4 | ai:codex
#[cfg(test)]
#[test]
fn task_home_2146_session_start_hook_exits_with_stalled_unit() {
    if crate::test_env::is_path_isolated_process() {
        let root = std::env::current_dir().unwrap();
        let _env = stub_manager_path(&root);
        let unit = root.join("systemd/user").join(unit_name(&root));
        let err = check_launch_unit(&root, &unit).unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
        use crate::cmdkit::{DispatchCtx, Handler};
        use crate::status_awaiting::{notice_deadline, AWAITING};
        assert_eq!(notice_deadline(), Some(Duration::from_millis(750)));
        let Handler::Store(run) = AWAITING.run else {
            panic!("awaiting handler")
        };
        let args = (AWAITING.command)().get_matches_from(["awaiting", "--notice"]);
        run(
            &args,
            &DispatchCtx {
                globals: None,
                store: None,
            },
        )
        .unwrap();
        panic!("the hook returned before the deadline");
    }
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap().join("project");
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(root.join(".aida/config.toml"), "").unwrap();
    let unit = root.join("systemd/user").join(unit_name(&root));
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let fifo = std::process::Command::new("/usr/bin/mkfifo")
        .arg(unit)
        .status();
    assert!(fifo.unwrap().success());
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    let host = aida_core::exec_context::Environment::capture();
    let inherited = ["LD_LIBRARY_PATH", aida_testkit::test_home::REAL_HOMES_ENV];
    let status = std::process::Command::new("/usr/bin/timeout")
        .args(["10"])
        .arg(crate::test_exec::current_test_runner())
        .args(["--exact", "--nocapture", "--test-threads=1", name])
        .current_dir(&root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &root)
        .env("TMPDIR", scratch.path())
        .env("AIDA_TEST_PATH_CHILD", name)
        .env("AIDA_AGENT_TYPE", "codex")
        .env("AIDA_AGENT_NAME", "codex-agent-02")
        .env("AIDA_MAIL_WAKE", "pending")
        .env("AIDA_HOOK_PAYLOAD", r#"{"session_id":"019a0000-0000-7000-8000-000000000001","hook_event_name":"SessionStart"}"#)
        .envs(inherited.into_iter().filter_map(|key| host.get(key).map(|value| (key, value))))
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(crate::agent_registry::load_entries(&root)
        .iter()
        .any(|(_, row)| row.mail_wake == Some(MailWake::Pending)));
}

fn thread_state() -> (tempfile::TempDir, ThreadState) {
    let dir = tempfile::tempdir().unwrap();
    let state = ThreadState::open(dir.path(), THREAD).unwrap();
    (dir, state)
}

fn run_tick(
    l: &mut Ledger,
    scan: Scan,
    now: f64,
    queue: &dyn ThreadQueue,
    state: &ThreadState,
) -> TickReport {
    tick(l, scan, &inbox(), now, 0.0, queue, state).unwrap()
}

fn roles(ids: &[&str], partial: bool) -> Scan {
    Scan {
        role_ids: ids.iter().map(|id| (*id).into()).collect(),
        role_pending: ids.len(),
        partial,
        ..Scan::default()
    }
}

#[test]
fn bug_2909_partial_alone_once_and_new_mail_still_wakes() {
    let (_dir, state) = thread_state();
    let mut ledger = ledger();
    let queue = FakeQueue::ok();
    let mut run = |scan| run_tick(&mut ledger, scan, 0.0, &queue, &state);
    assert_eq!(run(roles(&[], true)).reasons, ["partial_view"]);
    for partial in [false, true, false, true] {
        let report = serde_json::to_value(run(roles(&[], partial))).unwrap();
        assert!(report.get("reasons").is_none());
    }
    let mut own = scan(&["own"], &[]);
    own.partial = true;
    assert_eq!(run(own).ids, ["own"]);
    let role = run(roles(&["role-secret"], true));
    assert_eq!(role.reasons, ["role_mail"]);
    assert!(role.ids.is_empty());
    let mut mixed = roles(&["role-secret", "another"], true);
    mixed.unread.insert("new-own".into());
    assert_eq!(run(mixed).reasons, ["new_mail", "role_mail"]);
    assert!(queue.sent.borrow()[3].contains("view as partial"));
}

#[test]
fn bug_2909_role_identity_survives_count_changes_and_restart() {
    let (dir, state) = thread_state();
    let queue = FakeQueue::ok();
    let legacy = serde_json::json!({
        "version":1,"project":"/p","thread":THREAD,"handle":"codex-agent-02",
        "accepted":[],"accepted_at":{},"pending":[],"failures":0,"retry_after":0.0,
        "first_pending":null,"last_acceptance":null,"inflight":null,
        "partial_notified":false,"role_notified":2
    });
    std::fs::write(state.dir.join("ledger.json"), legacy.to_string()).unwrap();
    drop(state);
    let run = |ids: &[&str], partial, due| {
        let state = ThreadState::open(dir.path(), THREAD).unwrap();
        let mut l = state.load().unwrap().unwrap();
        let report = run_tick(&mut l, roles(ids, partial), 0.0, &queue, &state);
        assert_eq!(report.reasons.contains(&"role_mail"), due);
    };
    run(&["a", "b"], false, true);
    run(&["a"], false, false);
    run(&["a", "b"], false, false);
    run(&["a", "b", "c"], true, true);
    run(&["c"], true, false);
    run(&["a", "b", "c"], true, false);
    assert_eq!(queue.sent.borrow().len(), 2);
    let bytes = std::fs::read(dir.path().join(THREAD).join("ledger.json")).unwrap();
    let actual: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&bytes).unwrap();
    assert!(actual.keys().eq(legacy.as_object().unwrap().keys()));
}

#[test]
fn bug_2909_bad_memory_is_replaced_or_role_notice_is_suppressed() {
    for broken in [
        Some(b"{".to_vec()),
        Some(vec![b' '; ROLE_MEMORY_BYTES as usize + 1]),
        None,
    ] {
        let (_dir, state) = thread_state();
        let path = state.dir.join(ROLE_MEMORY_FILE);
        match broken {
            Some(bytes) => std::fs::write(&path, bytes).unwrap(),
            None => std::fs::create_dir(&path).unwrap(),
        }
        let queue = FakeQueue::ok();
        let mut l = ledger();
        for i in 0..3 {
            let report = run_tick(&mut l, roles(&["a"], false), 0.0, &queue, &state);
            assert_eq!(report.queue_submitted, i == 0);
        }
        let mut own = roles(&["a"], false);
        own.unread.insert("own".into());
        let report = run_tick(&mut l, own, 0.0, &queue, &state);
        assert_eq!(report.reasons, ["new_mail"]);
        assert_eq!(report.ids, ["own"]);
    }
}

#[test]
fn bug_2909_role_memory_is_durable_at_submit_and_retries_only_not_created() {
    struct CheckQueue<'a>(&'a ThreadState, FakeQueue);
    impl ThreadQueue for CheckQueue<'_> {
        fn submit(&self, thread: &str, message: &str) -> Result<(), QueueError> {
            assert!(self.0.load_roles().unwrap().contains_key("a"));
            self.1.submit(thread, message)
        }
    }
    let (_dir, state) = thread_state();
    let answers = vec![Err(QueueError::NotCreated), Err(QueueError::Uncertain)];
    let queue = CheckQueue(&state, FakeQueue::answering(answers));
    let mut l = ledger();
    let mut run = |now| run_tick(&mut l, roles(&["a"], false), now, &queue, &state);
    assert!(run(0.0).reasons.is_empty());
    assert!(run(9.0).reasons.is_empty());
    assert_eq!(run(10.0).reasons, ["role_mail"]);
    assert!(run(30.0).reasons.is_empty());
    assert_eq!(queue.1.sent.borrow().len(), 2);
}

#[test]
fn bug_2909_s2b_overflow_once_until_a_complete_view_at_limit() {
    let (_dir, state) = thread_state();
    let queue = FakeQueue::ok();
    let mut l = ledger();
    let mut run =
        |ids: &[&str], partial| run_tick(&mut l, roles(ids, partial), 0.0, &queue, &state);
    assert_eq!(
        run(&["a", "b", "c", "d", "e"], false).reasons,
        ["role mail over limit"]
    );
    assert!(queue.sent.borrow()[0].contains("5 queued, limit 4"));
    assert!(!queue.sent.borrow()[0].contains("mail view as partial"));
    let partial = run(&["a", "b", "c", "d", "e"], true);
    assert!(partial.queue_submitted);
    assert_eq!(partial.reasons, ["partial_view"]);
    assert!(queue.sent.borrow()[1].contains("mail view as partial"));
    assert!(!queue.sent.borrow()[1].contains("role mail over limit"));
    assert!(!run(&[], true).queue_submitted);
    assert!(!run(&["b", "c", "d", "e", "f"], true).queue_submitted);
    assert_eq!(run(&["b", "c", "d", "e"], false).reasons, ["role_mail"]);
    assert_eq!(
        run(&["b", "c", "d", "e", "f"], false).reasons,
        ["role mail over limit"]
    );
}

pub(super) fn block_health_replacement(path: PathBuf) -> std::io::Result<()> {
    std::fs::remove_file(&path)?;
    std::fs::create_dir(path)
}

#[test]
fn bug_2909_s2b_overflow_retries_after_presubmit_health_failure() {
    let (_dir, state) = thread_state();
    let queue = FakeQueue::ok();
    let overflow = || roles(&["a", "b", "c", "d", "e"], false);
    let mut l = ledger();
    state.fail_health_replacement.set(true);
    let failure = tick(&mut l, overflow(), &inbox(), 0.0, 0.0, &queue, &state);
    assert!(format!("{:#}", failure.unwrap_err()).contains("health.json"));
    assert!(queue.sent.borrow().is_empty());
    std::fs::remove_dir(state.dir.join("health.json")).unwrap();
    l = state.load().unwrap().unwrap();
    assert!(run_tick(&mut l, overflow(), 1.0, &queue, &state).queue_submitted);
    assert!(!run_tick(&mut l, overflow(), 2.0, &queue, &state).queue_submitted);
    assert_eq!(queue.sent.borrow().len(), 1);
    assert!(queue.sent.borrow()[0].contains("role mail over limit"));
}

#[test]
fn bug_2909_s2b_direct_mail_records_partial_warning_during_overflow() {
    for recovery in [None, Some(true), Some(false)] {
        let (_dir, state) = thread_state();
        let answer = recovery.map_or(Ok(()), |_| Err(QueueError::Uncertain));
        let queue = FakeQueue::answering(vec![Ok(()), answer]);
        let mut l = ledger();
        let mut run = |scan, now| run_tick(&mut l, scan, now, &queue, &state);
        assert!(run(roles(&["a", "b", "c", "d", "e"], false), 0.0).queue_submitted);
        let mut own = roles(&["e"], true);
        own.unread.insert("own".into());
        assert_eq!(run(own.clone(), 1.0).uncertain, recovery.is_some());
        assert!(queue.sent.borrow()[1].contains("mail view as partial"));
        if let Some(accepted) = recovery {
            l = state.load().unwrap().unwrap();
            assert!(recover(&mut l, accepted) && l.partial_notified == accepted);
            if !accepted {
                assert!(run_tick(&mut l, own, 30.0, &queue, &state).queue_submitted);
            }
        }
        assert!(!run_tick(&mut l, scan(&[], &["own"]), 31.0, &queue, &state).queue_submitted);
        assert!(!run_tick(&mut l, roles(&[], true), 32.0, &queue, &state).queue_submitted);
    }
}

#[test]
fn bug_2909_s2b_unwritable_role_memory_stays_in_process() {
    let (_dir, state) = thread_state();
    let path = state.dir.join(ROLE_MEMORY_FILE);
    std::fs::create_dir(&path).unwrap();
    let queue = FakeQueue::ok();
    let mut l = ledger();
    let mut run = |ids: &[&str]| run_tick(&mut l, roles(ids, false), 0.0, &queue, &state);
    assert!(run(&["a"]).queue_submitted);
    std::fs::remove_dir(&path).unwrap();
    assert!(run(&["a", "b"]).queue_submitted);
    assert!(!run(&["a", "b"]).queue_submitted);
    let health: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.dir.join("health.json")).unwrap()).unwrap();
    let error = health["role_memory_error"].as_str().unwrap();
    assert!(error.contains(path.to_str().unwrap()), "{error}");
    assert!(error.contains("directory"), "{error}");
}

#[test]
fn bug_2909_s2b_retry_releases_only_the_attempts_marks() {
    for accepted in [false, true] {
        let (dir, state) = thread_state();
        let queue = FakeQueue::answering(vec![Ok(()), Err(QueueError::Uncertain)]);
        let mut l = ledger();
        run_tick(&mut l, roles(&["a"], false), 0.0, &queue, &state);
        let mut mixed = roles(&["a", "b"], true);
        mixed.unread.insert("own".into());
        assert!(run_tick(&mut l, mixed, 1.0, &queue, &state).uncertain);
        drop(state);
        assert!(recover_thread(dir.path(), THREAD, accepted).unwrap());
        let state = ThreadState::open(dir.path(), THREAD).unwrap();
        let mut l = state.load().unwrap().unwrap();
        let mut after = roles(&["a", "b"], false);
        after.acknowledged.insert("own".into());
        assert_eq!(l.partial_notified, accepted);
        assert_eq!(
            run_tick(&mut l, after.clone(), 30.0, &queue, &state).queue_submitted,
            !accepted
        );
        assert!(!run_tick(&mut l, after, 31.0, &queue, &state).queue_submitted);
        assert_eq!(state.load_roles().unwrap()["a"], 0.0);
    }
}

#[test]
fn bug_2909_s2b_submitted_reasons_survive_failed_ledger_write() {
    struct BreakLedger(PathBuf);
    impl ThreadQueue for BreakLedger {
        fn submit(&self, _: &str, _: &str) -> Result<(), QueueError> {
            std::fs::remove_file(&self.0).unwrap();
            std::fs::create_dir(&self.0).unwrap();
            Ok(())
        }
    }
    let (_dir, state) = thread_state();
    let queue = BreakLedger(state.dir.join("ledger.json"));
    let report = run_tick(&mut ledger(), scan(&["own"], &[]), 0.0, &queue, &state);
    let row = serde_json::to_value(report).unwrap();
    assert_eq!(row["submitted"], true);
    assert_eq!(row["reasons"], serde_json::json!(["new_mail"]));
    assert!(row["error"].as_str().unwrap().contains("ledger.json"));
}

#[test]
fn bug_2909_snapshot_keeps_queued_ids_out_of_json() {
    let r = mail_repo();
    let sidecar = aida_core::mailbox_delivery::DeliverySidecar::queued("queued", "implementer", 5);
    crate::mailbox_store::write_message_with_deliveries(
        &r.sib,
        &mail("queued", "implementer", 5, false),
        Some(&sidecar),
    )
    .unwrap();
    let handle = "codex-agent-02";
    let row = register_self(&r.main, handle, Some("armed"));
    let entry = toml::from_str(&std::fs::read_to_string(&row).unwrap()).unwrap();
    crate::mailbox_resolver::reserve_test_reader(&r.main, &entry);
    let lock = WatchLock::acquire(&r.main.join(".wake"), &r.main).unwrap();
    let audience = lock.armed_audience(&row, handle).unwrap();
    let snapshot = crate::mailbox_wake::snapshot(&r.main, &r.store, &audience).unwrap();
    let expected = serde_json::json!({
        "version":1,"messages":[],"acknowledged_ids":[],"partial":false,"partial_codes":[],"pending":1
    });
    assert_eq!(serde_json::to_value(&snapshot).unwrap(), expected);
    assert!(snapshot.scan().role_ids.iter().eq(["queued"]));
}

// trace:BUG-2909 | ai:codex
fn uncertain_role_attempt(dir: &Path, role_ids: &[&str]) -> FakeQueue {
    let state = ThreadState::open(dir, THREAD).unwrap();
    let queue = FakeQueue::answering(vec![Err(QueueError::Uncertain)]);
    let mut attempt = roles(role_ids, false);
    attempt.unread.insert("own".into());
    assert!(run_tick(&mut ledger(), attempt, 1.0, &queue, &state).uncertain);
    drop(state);
    assert!(recover_thread(dir, THREAD, false).unwrap());
    queue
}

fn acked(ids: &[&str]) -> Scan {
    let mut scan = roles(ids, false);
    scan.acknowledged.insert("own".into());
    scan
}

#[test]
fn bug_2909_followup_failed_release_save_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let queue = uncertain_role_attempt(dir.path(), &["e"]);
    let state = ThreadState::open(dir.path(), THREAD).unwrap();
    let mut l = state.load().unwrap().unwrap();
    state.fail_role_replacement.set(true);
    assert!(!run_tick(&mut l, acked(&[]), 30.0, &queue, &state).queue_submitted);
    assert!(state.load_roles().unwrap().is_empty());
    drop(state);
    for (now, due) in [(31.0, true), (32.0, false)] {
        let state = ThreadState::open(dir.path(), THREAD).unwrap();
        let mut l = state.load().unwrap().unwrap();
        let report = run_tick(&mut l, acked(&["e"]), now, &queue, &state);
        assert_eq!(report.queue_submitted, due, "at {now}");
    }
    assert_eq!(queue.sent.borrow().len(), 2);
}

#[test]
fn bug_2909_followup_rotation_keeps_displaced_mark_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let state = ThreadState::open(dir.path(), THREAD).unwrap();
    let marks = [("a", 0.0), ("b", 0.1), ("c", 0.2), ("d", 0.3)];
    let full: RoleMemory = marks.iter().map(|(id, at)| ((*id).into(), *at)).collect();
    state.write_roles(&full).unwrap();
    drop(state);
    let queue = uncertain_role_attempt(dir.path(), &["b", "c", "d", "e"]);
    let state = ThreadState::open(dir.path(), THREAD).unwrap();
    let mut l = state.load().unwrap().unwrap();
    assert!(!run_tick(&mut l, acked(&["a", "b", "c", "d"]), 30.0, &queue, &state).queue_submitted);
    assert_eq!(state.load_roles().unwrap(), full);
    assert!(run_tick(&mut l, acked(&["b", "c", "d", "e"]), 31.0, &queue, &state).queue_submitted);
}

#[test]
fn bug_2909_followup_retired_thread_drops_its_role_fallback() {
    let r = mail_repo();
    let state = tempfile::tempdir().unwrap();
    register_self(&r.main, "codex-agent-02", Some("armed"));
    let lock = WatchLock::acquire(state.path(), &r.main).unwrap();
    let remembered = RoleMemory::from([("a".to_string(), 0.0)]);
    for thread in [THREAD, "retired-thread"] {
        let fallback = RoleFallback::default();
        *fallback.lock().unwrap() = Some((remembered.clone(), "unwritable".into()));
        lock.role_fallbacks
            .borrow_mut()
            .insert(thread.into(), fallback);
    }
    run_once(
        &options(&r, state.path()),
        &lock,
        &own("operator", None),
        &FakeQueue::ok(),
    );
    let kept = lock.role_fallbacks.borrow().clone();
    assert!(kept.keys().eq([THREAD]), "{:?}", kept.keys());
    let (_dir, mut thread) = thread_state();
    thread.role_fallback = kept[THREAD].clone();
    let queue = FakeQueue::ok();
    assert!(!run_tick(&mut ledger(), roles(&["a"], false), 0.0, &queue, &thread).queue_submitted);
}

// trace:BUG-2984 | ai:antigravity
#[test]
fn bug2984_default_seat_send_inbox_reply_isolation_and_wake() {
    use crate::cli::MailboxCommand;
    use crate::mailbox_cmd::handle_mailbox_command;
    let r = mail_repo();
    crate::role::scaffold_starter_roles(&r.main).unwrap();
    let state = tempfile::tempdir().unwrap();
    let path = register_self(&r.main, "codex-product-01", Some("armed"));
    let mut row: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    row.insert("role".into(), toml::Value::String("product".into()));
    std::fs::write(&path, toml::to_string(&row).unwrap()).unwrap();
    let handles = crate::agent_registry::agents_dir(&r.main).join("handles");
    std::fs::create_dir_all(&handles).unwrap();
    std::fs::write(
        handles.join("codex-product-01.toml"),
        format!(
            "handle = \"codex-product-01\"\nrecipient_id = \"11111111-1111-4111-8111-111111111111\"\n\
             agent_type = \"codex\"\nrole = \"product\"\nnative_session_id = \"{THREAD}\"\n\
             registry_id = \"codex-{}\"\n",
            std::process::id()
        ),
    )
    .unwrap();
    let send = |to: Option<&str>, reply: Option<&str>, body: &str| MailboxCommand::Send {
        to: to.map(str::to_string),
        broadcast: false,
        subject: Some("subj".into()),
        body_file: None,
        stdin: false,
        thread: None,
        in_reply_to: reply.map(str::to_string),
        from: None,
        urgent: false,
        intent: "request".into(),
        relayed_from: None,
        allow_second_person: false,
        queue_for_role: false,
        body: Some(body.into()),
    };
    let unread_has = |id: &str| {
        let aud = crate::mailbox_view::own_audience_in(&r.main);
        crate::mailbox_view::read_own_mail(
            &r.main,
            &r.store,
            &aud,
            &aida_core::mailbox_logical::ReadLimits::explicit_read(),
        )
        .unread()
        .iter()
        .any(|m| m.id == id)
    };
    let sender_env = [
        ("AIDA_AGENT_NAME", Some("advisor-1")),
        ("AIDA_SESSION_ROLE", Some("advisor")),
        ("AIDA_ROTATION_SEAT", None),
    ];
    let prod_env = [
        ("AIDA_AGENT_NAME", Some("codex-product-01")),
        ("AIDA_SESSION_ROLE", Some("product")),
        ("AIDA_ROTATION_SEAT", None),
        ("CODEX_THREAD_ID", Some(THREAD)),
    ];
    let inbox_cmd = MailboxCommand::Inbox {
        agent: None,
        all: false,
        archived: false,
        peek: false,
        unread: false,
        recent_read_tail: 0,
        no_limit: false,
    };
    let _cwd = crate::session::contained_cwd_seam::pin(&r.main);
    // 1. Send to `seat:product` via the command; address stays `seat:product`.
    {
        let _s = crate::test_env::AgentSessionIsolation::apply(&sender_env);
        handle_mailbox_command(&send(Some("seat:product"), None, "hello-seat"), &r.store).unwrap();
    }
    let find_body = |b: &str| {
        crate::mailbox_store::read_local_messages(&r.main)
            .unwrap()
            .into_iter()
            .find(|m| m.body == b)
            .unwrap()
    };
    let m1 = find_body("hello-seat");
    assert_eq!(
        m1.to,
        aida_core::mailbox::Recipient::Agent("seat:product".into())
    );
    // 2. Wake-run wakes the armed seatless `product` Codex thread on `seat:product`.
    let lock = WatchLock::acquire(state.path(), &r.main).unwrap();
    let queue = FakeQueue::ok();
    run_once(
        &options(&r, state.path()),
        &lock,
        &own("operator", None),
        &queue,
    );
    assert!(queue.sent.borrow().iter().any(|n| n.contains(&m1.id)));
    // 3. A `product` session holding ANOTHER explicit seat does NOT see `seat:product`.
    row.insert("seat".into(), toml::Value::String("beta".into()));
    std::fs::write(&path, toml::to_string(&row).unwrap()).unwrap();
    {
        let _o = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_NAME", Some("codex-product-01")),
            ("AIDA_SESSION_ROLE", Some("product")),
            ("AIDA_ROTATION_SEAT", Some("beta")),
        ]);
        assert!(!unread_has(&m1.id));
    }
    row.remove("seat");
    std::fs::write(&path, toml::to_string(&row).unwrap()).unwrap();
    // 4. Seatless `product` runs `mailbox inbox`: sees m1 and marks it read.
    {
        let _p = crate::test_env::AgentSessionIsolation::apply(&prod_env);
        assert!(unread_has(&m1.id));
        handle_mailbox_command(&inbox_cmd, &r.store).unwrap();
        assert!(!unread_has(&m1.id));
    }
    // 5. Reply to a parent with `from_seat = "product"` resolves to `seat:product` & marks read.
    let mut parent = mail("from-prod-seat", "advisor", 20, false);
    parent.from_seat = Some("product".into());
    crate::mailbox_store::write_message(&r.main, &parent).unwrap();
    {
        let _s = crate::test_env::AgentSessionIsolation::apply(&sender_env);
        handle_mailbox_command(&send(None, Some(&parent.id), "reply-seat"), &r.store).unwrap();
    }
    let m2 = find_body("reply-seat");
    assert_eq!(
        m2.to,
        aida_core::mailbox::Recipient::Agent("seat:product".into())
    );
    {
        let _p = crate::test_env::AgentSessionIsolation::apply(&prod_env);
        assert!(unread_has(&m2.id));
        handle_mailbox_command(&inbox_cmd, &r.store).unwrap();
        assert!(!unread_has(&m2.id));
    }
    // 6. F5: mail to bare role `product` is also seen and marked read by the same session.
    {
        let _s = crate::test_env::AgentSessionIsolation::apply(&sender_env);
        handle_mailbox_command(&send(Some("product"), None, "bare-role"), &r.store).unwrap();
    }
    let m3 = find_body("bare-role");
    assert_eq!(
        m3.to,
        aida_core::mailbox::Recipient::Agent("product".into())
    );
    {
        let _p = crate::test_env::AgentSessionIsolation::apply(&prod_env);
        assert!(unread_has(&m3.id));
        handle_mailbox_command(&inbox_cmd, &r.store).unwrap();
        assert!(!unread_has(&m3.id));
    }
}
