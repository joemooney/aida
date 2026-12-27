//! Forward the terminal signals this process receives to a child that runs
//! in its own process group (STORY-1917).
//!
//! A child put in its own group no longer gets a terminal's Ctrl+C directly,
//! so while [`Forwarding`] is alive SIGINT, SIGTERM and SIGHUP are caught
//! here and handed to the child's tree by the caller's poll loop. A signal
//! the process was already ignoring (`nohup` → SIGHUP) is left alone, so the
//! child keeps inheriting that ignore. The previous dispositions come back
//! when the last [`Forwarding`] drops; [`reraise`] then lets a forwarded
//! signal end this process the way it would have without forwarding.
//!
//! trace:STORY-1917 | ai:claude

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub(crate) const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Times each of [`SIGNALS`] arrived. Counters rather than a pending flag, so
/// every live [`Forwarding`] sees every signal.
static COUNTS: [AtomicUsize; 3] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

/// Live [`Forwarding`] count and, per signal, the disposition replaced while
/// it is non-zero (`None`: the signal was ignored and is left alone).
static STATE: Mutex<(usize, [Option<libc::sigaction>; 3])> = Mutex::new((0, [None; 3]));

extern "C" fn on_signal(sig: libc::c_int) {
    // Async-signal-safe: atomic increments only.
    for (i, s) in SIGNALS.iter().enumerate() {
        if *s == sig {
            COUNTS[i].fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Catches SIGINT/SIGTERM/SIGHUP while alive; [`Forwarding::take`] reports
/// each one that arrived since the last call.
pub(crate) struct Forwarding {
    pub(crate) seen: [usize; 3],
    // Tests raise real signals at this process; see `tests::exclusive`.
    #[cfg(test)]
    _gate: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

impl Forwarding {
    pub(crate) fn install() -> std::io::Result<Self> {
        // Before the state lock: the test that holds the gate takes that lock too.
        #[cfg(test)]
        let _gate = (!tests::EXCLUSIVE.with(|c| c.get()))
            .then(|| tests::GATE.read().unwrap_or_else(|e| e.into_inner()));
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        // Before the handlers: a signal during the installation is reported.
        // trace:TASK-HOME-2155 | ai:claude
        let seen = std::array::from_fn(|i| COUNTS[i].load(Ordering::SeqCst));
        if state.0 == 0 {
            for (i, sig) in SIGNALS.iter().enumerate() {
                // SAFETY: zeroed `sigaction` is a valid "default" value; the
                // calls only read/replace this process's dispositions.
                unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(*sig, std::ptr::null(), &mut old) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if old.sa_sigaction == libc::SIG_IGN {
                        state.1[i] = None;
                        continue;
                    }
                    let mut new: libc::sigaction = std::mem::zeroed();
                    new.sa_sigaction = on_signal as libc::sighandler_t;
                    new.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&mut new.sa_mask);
                    if libc::sigaction(*sig, &new, std::ptr::null_mut()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    state.1[i] = Some(old);
                }
            }
            #[cfg(test)]
            tests::raise_in_gap(0);
        }
        state.0 += 1;
        Ok(Self {
            seen,
            #[cfg(test)]
            _gate,
        })
    }

    /// The next signal that arrived since the previous call, if any.
    pub(crate) fn take(&mut self) -> Option<libc::c_int> {
        take_since(&mut self.seen)
    }
}

/// [`Forwarding::take`] for a caller that has already dropped it.
pub(crate) fn take_since(seen: &mut [usize; 3]) -> Option<libc::c_int> {
    for (i, sig) in SIGNALS.iter().enumerate() {
        let now = COUNTS[i].load(Ordering::SeqCst);
        if now != seen[i] {
            seen[i] = now;
            return Some(*sig);
        }
    }
    None
}

impl Drop for Forwarding {
    fn drop(&mut self) {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        state.0 -= 1;
        if state.0 == 0 {
            for (i, sig) in SIGNALS.iter().enumerate() {
                if let Some(old) = state.1[i].take() {
                    // SAFETY: restores the disposition saved by `install`.
                    unsafe {
                        libc::sigaction(*sig, &old, std::ptr::null_mut());
                    }
                }
            }
        }
    }
}

/// Deliver `sig` to this process again, after every [`Forwarding`] has
/// dropped, so it acts as it would have without forwarding (by default:
/// terminates the process).
pub(crate) fn reraise(sig: libc::c_int) {
    // A test cannot survive its own SIGINT; it asserts the forwarding instead.
    if cfg!(test) {
        return;
    }
    // SAFETY: plain signal delivery to this process.
    unsafe {
        libc::raise(sig);
    }
}

// trace:BUG-3054 | ai:codex
pub(crate) static LOG: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub(crate) fn init(main: &std::path::Path) {
    if main.is_absolute() && main.join(".aida").is_dir() {
        LOG.get_or_init(|| main.join(".aida/signals.log"));
    }
}

/// Find the main checkout from files alone: a hanging git must never hold up
/// a signal. A private seat clone logs into its verified main only.
pub(crate) fn discover(root: &std::path::Path) {
    use crate::seat_clone::MainFor;
    if LOG.get().is_none() {
        match crate::seat_clone::main_for(root) {
            MainFor::Verified(main) => init(&main),
            MainFor::Unverified(_) => {}
            MainFor::NotAClone => init(&crate::now::primary_root(root)),
        }
    }
}

pub(crate) fn start_lane(main: &std::path::Path) {
    init(main);
    if let Some(path) = LOG.get() {
        let dir = main.join(".aida");
        if let Ok(Some(_lock)) = crate::main_watch::try_lock_file(&dir, "signals.lock") {
            crate::events::rotate_file(path, &path.with_extension("log.1"), 1 << 20);
        }
    }
}

fn record(
    target: i32,
    tree: &[u32],
    sig: i32,
    reason: &str,
    deliver: impl FnOnce() -> (usize, usize),
) -> bool {
    use std::io::Write;
    let name = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim_end().replace(char::is_whitespace, "_"))
            .unwrap_or_else(|_| "unknown".into())
    };
    let sender = std::process::id();
    let log = LOG
        .get()
        .filter(|_| !reason.is_empty() && matches!(sig, libc::SIGTERM | libc::SIGKILL));
    let names = log.map(|path| (path, name(sender), name(target.unsigned_abs())));
    let (reached, total) = deliver();
    if let Some((path, from, to)) = names {
        let at = chrono::Utc::now().timestamp_micros();
        let (count, sample) = (tree.len(), &tree[..tree.len().min(10)]);
        let line = format!(
            "{at} {sig} {target} {reason} {sender} ({from}) {reached} of {total} {to} {count} {sample:?}\n"
        );
        // One link, below the pinned .aida, no symlinks; a refusal never stops delivery.
        let root = path.parent().and_then(std::path::Path::parent);
        let flags = libc::O_WRONLY | libc::O_CREAT;
        let opened = root.map(|r| crate::events::open_checked_event_log(r, c"signals.log", flags));
        if let Some(Ok((_, mut file))) = opened {
            let _ = file.write(line.as_bytes());
        }
    }
    reached > 0
}

pub(crate) fn send(target: i32, sig: i32, reason: &str) -> bool {
    record(target, &[], sig, reason, || {
        let rc = unsafe { libc::kill(target, sig) };
        (usize::from(rc == 0), 1)
    })
}

pub(crate) fn kill_child(child: &mut std::process::Child, reason: &str) {
    record(child.id() as i32, &[], libc::SIGKILL, reason, || {
        (usize::from(child.kill().is_ok()), 1)
    });
}

pub(crate) fn send_batch(pids: &[u32], sig: i32, reason: &str) {
    if let Some(&pid) = pids.first() {
        batch(pid as i32, &[], pids, sig, reason);
    }
}

/// Send `sig` to the process group of `root` (a child spawned with
/// `process_group(0)`) and to every other group its descendants in `tree`
/// moved into (a headless vendor launched in its own group, a `setsid`
/// helper), and to each descendant directly. This process's own group is
/// never signalled.
pub(crate) fn signal_child_tree(root: u32, tree: &[u32], sig: libc::c_int, reason: &str) {
    // SAFETY: `getpgrp`/`getpgid` only read process-group ids.
    let own = unsafe { libc::getpgrp() };
    let mut groups = vec![root as libc::pid_t];
    for &pid in tree {
        let g = unsafe { libc::getpgid(pid as libc::pid_t) };
        if g > 1 && g != own && !groups.contains(&g) {
            groups.push(g);
        }
    }
    batch(-(root as i32), &groups, tree, sig, reason);
}

fn batch(target: i32, groups: &[i32], tree: &[u32], sig: i32, reason: &str) {
    // SAFETY: signal delivery to this process's own descendants and their
    // groups, all collected above; ESRCH (already gone) is ignored.
    record(target, tree, sig, reason, || unsafe {
        let total = groups.len() + tree.len();
        let mut reached = 0;
        for &g in groups {
            reached += usize::from(libc::killpg(g, sig) == 0);
        }
        for &pid in tree {
            reached += usize::from(libc::kill(pid as libc::pid_t, sig) == 0);
        }
        (reached, total)
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::sync::RwLock;
    #[cfg(target_os = "linux")]
    use std::time::{Duration, Instant};

    #[cfg(target_os = "linux")]
    mod bug_3054 {
        use super::super::*;
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use std::process::{Child, Command};
        use std::time::Duration;

        struct Fixture {
            _ambient: crate::test_env::AmbientGuard,
            dir: tempfile::TempDir,
            child: Child,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        impl Fixture {
            fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let ambient = crate::test_env::AmbientGuard::hermetic(dir.path(), None);
                std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
                init(dir.path());
                let child = Command::new("sleep")
                    .arg("94123456789")
                    .process_group(0)
                    .spawn()
                    .unwrap();
                Self {
                    _ambient: ambient,
                    dir,
                    child,
                }
            }

            fn path(&self) -> std::path::PathBuf {
                self.dir.path().join(".aida/signals.log")
            }

            fn restart(&mut self) {
                self.child = Command::new("sleep")
                    .arg("60")
                    .process_group(0)
                    .spawn()
                    .unwrap();
            }

            fn ended(&mut self) {
                for _ in 0..100 {
                    if let Some(status) = self.child.try_wait().unwrap() {
                        assert_eq!(status.signal(), Some(libc::SIGTERM));
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                panic!("child survived SIGTERM");
            }
        }

        #[test]
        fn tree_has_one_line_with_names_and_no_arguments() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let mut f = Fixture::new();
            let pid = f.child.id();
            let tree = vec![pid; 1000];
            signal_child_tree(pid, &tree, libc::SIGTERM, "test-tree");
            f.ended();
            let log = std::fs::read_to_string(f.path()).unwrap();
            let sender = std::fs::read_to_string("/proc/self/comm").unwrap();
            assert_eq!(log.lines().count(), 1);
            assert!(
                log.contains(&format!(
                    "15 -{pid} test-tree {} ({}) 1001 of 1001 sleep 1000 {:?}",
                    std::process::id(),
                    sender.trim(),
                    &tree[..10]
                )),
                "{log}"
            );
            assert!(!log.contains("94123456789"), "{log}");
        }

        #[test]
        fn directory_in_place_of_log_does_not_change_delivery() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let mut f = Fixture::new();
            std::fs::create_dir(f.path()).unwrap();
            assert!(send(f.child.id() as i32, libc::SIGTERM, "test-stop"));
            f.ended();
        }

        #[test]
        fn strict_identity_refuses_recycled_numbers() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let mut f = Fixture::new();
            let pid = f.child.id();
            let start = aida_core::proc_identity::ProcIdentity::capture(pid)
                .unwrap()
                .legacy_ticks_start();
            assert!(!crate::solo_lock::signal_stop(pid, "wrong"));
            let wrong = "linux-starttime:1";
            crate::forward_signal_to_child(pid, libc::SIGINT, Some(wrong));
            crate::forward_signal_to_child(pid, libc::SIGTERM, Some(wrong));
            assert!(f.child.try_wait().unwrap().is_none());
            assert!(!f.path().exists());
            crate::forward_signal_to_child(pid, libc::SIGTERM, Some(&start));
            f.ended();
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("agent-forward"));
        }

        #[test]
        fn delivery_paths_use_their_own_reasons() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let mut f = Fixture::new();
            let pid = f.child.id();
            let start_time = aida_core::proc_identity::ProcIdentity::capture(pid)
                .unwrap()
                .legacy_ticks_start();
            let child = crate::drain_signal::VendorChild {
                lease_id: "test".into(),
                pid,
                start_time,
            };
            assert_eq!(
                crate::drain_signal::forward_term_to_children(&[child]),
                [pid]
            );
            f.ended();
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("drain-stop"));

            f.restart();
            let pid = f.child.id();
            let target = crate::status_sections::TerminateTarget::from_live_process(pid);
            crate::status_sections::terminate_pids_with_grace(&[target], 0);
            f.ended();
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("status-stop"));

            f.restart();
            let pid = f.child.id();
            let first = std::cell::Cell::new(true);
            crate::headless_background::terminate_background_work(|| {
                if first.replace(false) {
                    vec![crate::headless_background::MarkedProcess {
                        pid,
                        comm: "sleep".into(),
                        exe: "/bin/sleep".into(),
                    }]
                } else {
                    Vec::new()
                }
            });
            f.ended();
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("background-timeout"));
        }

        #[test]
        fn bounded_review_and_forge_take_different_log_paths() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let f = Fixture::new();
            for reason in ["", "review-forward"] {
                let mut cmd = Command::new("sleep");
                cmd.arg("94123");
                crate::command_output_with_timeout_forwarding(
                    cmd,
                    Duration::from_millis(100),
                    1024,
                    reason,
                )
                .unwrap();
                assert_eq!(f.path().exists(), !reason.is_empty());
            }
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("review-forward"));
        }

        #[test]
        fn linger_and_exit_paths_log_tree_and_group() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let mut f = Fixture::new();
            let pid = f.child.id();
            crate::headless_linger::terminate_tree(&mut f.child).unwrap();
            let log = std::fs::read_to_string(f.path()).unwrap();
            assert_eq!(
                log.lines()
                    .filter(|line| line.contains(&format!("9 {pid} headless-linger")))
                    .count(),
                1,
                "{log}"
            );
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("headless-linger"));
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                "trap '' TERM; touch \"$AIDA_EXIT_SENTINEL\"; exec sleep 94123",
            ]);
            let config = crate::exit_signal::ExitSignalConfig {
                poll: Duration::from_millis(10),
                grace: Duration::from_millis(100),
                wait_delay: Duration::from_secs(1),
            };
            crate::exit_signal::spawn_and_wait_grouped(
                cmd,
                &f.dir.path().join("sentinel"),
                &config,
            )
            .unwrap();
            let log = std::fs::read_to_string(f.path()).unwrap();
            assert!(
                log.contains("15 ") && log.contains("exit-tree") && log.contains("9 "),
                "{log}"
            );
        }

        #[test]
        fn concurrent_senders_write_whole_lines() {
            let cwd = std::env::current_dir().unwrap();
            if cwd.join("signal-writer").exists() {
                init(&cwd);
                for _ in 0..50 {
                    assert!(!send(i32::MAX, libc::SIGKILL, "test-missing"));
                }
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(".aida")).unwrap();
            std::fs::write(dir.path().join("signal-writer"), "").unwrap();
            let thread = std::thread::current();
            let mut writers = [(); 2].map(|_| {
                Command::new(crate::aida_bin::current_executable_path().unwrap())
                    .current_dir(dir.path())
                    .args(["--exact", thread.name().unwrap()])
                    .spawn()
                    .unwrap()
            });
            for writer in &mut writers {
                assert!(writer.wait().unwrap().success());
            }
            let log = std::fs::read_to_string(dir.path().join(".aida/signals.log")).unwrap();
            assert_eq!(log.lines().count(), 100);
            for writer in writers {
                assert_eq!(
                    log.matches(&format!("test-missing {} (", writer.id()))
                        .count(),
                    50
                );
            }
            assert!(log
                .lines()
                .all(|line| line.ends_with("0 of 1 unknown 0 []")));
        }

        #[test]
        fn bounded_rotation_and_no_such_process() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let f = Fixture::new();
            let path = f.path();
            let archive = path.with_extension("log.1");
            let bytes = vec![b'x'; (1 << 20) + 1];
            std::fs::write(&path, &bytes).unwrap();
            assert!(!send(i32::MAX, libc::SIGKILL, "test-missing"));
            assert!(!archive.exists());
            let lock = crate::main_watch::try_lock_file(path.parent().unwrap(), "signals.lock")
                .unwrap()
                .unwrap();
            start_lane(f.dir.path());
            assert!(!archive.exists());
            drop(lock);
            start_lane(f.dir.path());
            assert!(std::fs::read(archive).unwrap().starts_with(&bytes));
            assert!(!path.exists());
        }

        #[test]
        fn absent_path_still_delivers() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let _ambient = crate::test_env::AmbientGuard::hermetic(dir.path(), None);
            std::fs::create_dir(dir.path().join(".aida")).unwrap();
            let mut child = Command::new("sleep").arg("60").spawn().unwrap();
            assert!(send(child.id() as i32, libc::SIGTERM, "no-path"));
            assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
            assert!(!dir.path().join(".aida/signals.log").exists());
        }

        // trace:BUG-3054 | ai:claude
        #[test]
        fn linked_worktree_logs_into_its_main_checkout_only() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let (main, tree) = (dir.path().join("main"), dir.path().join("tree"));
            std::fs::create_dir_all(main.join(".git/worktrees/tree")).unwrap();
            for root in [&main, &tree] {
                std::fs::create_dir_all(root.join(".aida")).unwrap();
            }
            let gitdir = format!("gitdir: {}\n", main.join(".git/worktrees/tree").display());
            std::fs::write(tree.join(".git"), gitdir).unwrap();
            let _ambient = crate::test_env::AmbientGuard::hermetic(&tree, None);
            discover(&tree);
            let mut child = Command::new("sleep").arg("60").spawn().unwrap();
            assert!(send(child.id() as i32, libc::SIGTERM, "test-stop"));
            assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
            let log = std::fs::read_to_string(main.join(".aida/signals.log")).unwrap();
            assert_eq!(log.lines().count(), 1, "{log}");
            assert!(!tree.join(".aida/signals.log").exists());
        }

        #[test]
        fn relative_gitdir_is_read_from_the_worktree_not_the_current_directory() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let (main, tree) = (dir.path().join("main"), dir.path().join("tree"));
            std::fs::create_dir_all(main.join(".git/worktrees/tree")).unwrap();
            for root in [&main, &tree] {
                std::fs::create_dir_all(root.join(".aida")).unwrap();
            }
            std::fs::write(tree.join(".git"), "gitdir: ../main/.git/worktrees/tree\n").unwrap();
            let _ambient = crate::test_env::AmbientGuard::hermetic(&tree, None);
            assert_ne!(std::env::current_dir().unwrap(), tree);
            let found = crate::now::primary_root(&tree);
            assert_eq!(found.canonicalize().unwrap(), main.canonicalize().unwrap());
            discover(&tree);
            let mut child = Command::new("sleep").arg("60").spawn().unwrap();
            assert!(send(child.id() as i32, libc::SIGTERM, "test-stop"));
            assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
            assert!(main.join(".aida/signals.log").exists());
            assert!(!tree.join(".aida/signals.log").exists());
        }

        #[test]
        fn fifo_in_place_of_git_does_not_hold_discovery() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let tree = dir.path().join("tree");
            std::fs::create_dir_all(tree.join(".aida")).unwrap();
            let fifo = std::ffi::CString::new(tree.join(".git").to_str().unwrap()).unwrap();
            // SAFETY: a valid NUL-terminated path for mkfifo.
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            let (tx, rx) = std::sync::mpsc::channel();
            let start = tree.clone();
            std::thread::spawn(move || tx.send(crate::now::primary_root(&start)).unwrap());
            rx.recv_timeout(Duration::from_secs(2))
                .expect("primary_root hung on a FIFO .git");
        }

        #[test]
        fn hard_linked_log_is_refused_and_the_signal_arrives() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let mut f = Fixture::new();
            let other = f.dir.path().join("other");
            std::fs::write(&other, b"keep me\n").unwrap();
            std::fs::hard_link(&other, f.path()).unwrap();
            assert!(send(f.child.id() as i32, libc::SIGTERM, "test-stop"));
            f.ended();
            assert_eq!(std::fs::read(&other).unwrap(), b"keep me\n");
        }

        #[test]
        fn symlinked_aida_is_refused_and_the_signal_arrives() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let elsewhere = dir.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, dir.path().join(".aida")).unwrap();
            let _ambient = crate::test_env::AmbientGuard::hermetic(dir.path(), None);
            init(dir.path());
            assert!(LOG.get().is_some());
            let mut child = Command::new("sleep").arg("60").spawn().unwrap();
            assert!(send(child.id() as i32, libc::SIGTERM, "test-stop"));
            assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
            assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        }

        #[test]
        fn missing_start_forwards_both_signals() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(".aida")).unwrap();
            init(dir.path());
            for sig in [libc::SIGINT, libc::SIGTERM] {
                let mut child = Command::new("env")
                    .args(["--default-signal=INT,TERM", "sleep", "60"])
                    .spawn()
                    .unwrap();
                let pid = child.id();
                let comm = format!("/proc/{pid}/comm");
                for _ in 0..100 {
                    if std::fs::read_to_string(&comm).unwrap().trim() == "sleep" {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                crate::forward_signal_to_child(pid, sig, None);
                let mut ended = None;
                for _ in 0..100 {
                    ended = child.try_wait().unwrap();
                    if ended.is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if ended.is_none() {
                    child.kill().unwrap();
                    child.wait().unwrap();
                }
                assert_eq!(ended.and_then(|status| status.signal()), Some(sig));
            }
        }

        #[test]
        fn partial_delivery_counts_only_successes() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let mut f = Fixture::new();
            let pid = f.child.id();
            send_batch(&[pid, i32::MAX as u32], libc::SIGTERM, "partial");
            f.ended();
            let log = std::fs::read_to_string(f.path()).unwrap();
            assert!(log.contains("1 of 2 sleep"), "{log}");
        }

        #[cfg(unix)]
        #[test]
        fn background_rounds_finish_before_logging_even_with_hanging_git() {
            if crate::test_env::run_path_isolated_test() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::create_dir(root.join(".aida")).unwrap();
            let path = root.join(".aida/signals.log");
            init(root);
            let git = root.join("git");
            crate::test_exec::write_executable(
                &git,
                "#!/bin/sh
touch git-called
exec sleep 15
",
            );
            let _path = crate::test_env::AmbientGuard::hermetic_and(
                root,
                None,
                &[("PATH", Some(&format!("{}:/usr/bin:/bin", root.display())))],
            );
            let mut workers = [1, 2].map(|n| {
                let ready = root.join(format!("ready{n}"));
                let child = Command::new("sh")
                    .current_dir(root)
                    .args([
                        "-c",
                        r#"trap '' TERM; touch "$1"; exec sleep 60"#,
                        "worker",
                        ready.to_str().unwrap(),
                    ])
                    .spawn()
                    .unwrap();
                for _ in 0..100 {
                    if ready.exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(ready.exists());
                child
            });
            let started = std::time::Instant::now();
            crate::headless_background::terminate_background_work(|| {
                workers
                    .iter()
                    .map(|c| crate::headless_background::MarkedProcess {
                        pid: c.id(),
                        comm: "sleep".into(),
                        exe: "/bin/sleep".into(),
                    })
                    .collect()
            });
            assert!(started.elapsed() < Duration::from_secs(10));
            for child in &mut workers {
                assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
            }
            let log = std::fs::read_to_string(path).unwrap();
            assert_eq!(log.lines().count(), 2, "{log}");
            for sig in [15, 9] {
                assert!(
                    log.contains(&format!(" {sig} {} background-timeout", workers[0].id())),
                    "{log}"
                );
            }
            assert_eq!(log.matches("2 of 2").count(), 2, "{log}");
        }
    }

    /// Held shared by every [`super::Forwarding`] and exclusively by a test
    /// that signals this process, so a signal meant for one test's child is
    /// never forwarded to another's under a threaded `cargo test`.
    pub(crate) static GATE: RwLock<()> = RwLock::new(());
    thread_local! {
        pub(crate) static EXCLUSIVE: Cell<bool> = const { Cell::new(false) };
    }

    /// Signals a fixture raises once the handlers are installed (0), right
    /// before they are restored (1) and before the exit step installs them (2).
    // trace:TASK-HOME-2155 TASK-4361 | ai:claude
    pub(crate) static GAPS: [std::sync::Mutex<Vec<i32>>; 3] =
        [const { std::sync::Mutex::new(Vec::new()) }; 3];

    pub(crate) fn raise_in_gap(gap: usize) {
        for sig in std::mem::take(&mut *GAPS[gap].lock().unwrap()) {
            // SAFETY: signals this thread; only a fixture process fills `GAPS`.
            unsafe { libc::raise(sig) };
        }
    }

    #[cfg(target_os = "linux")]
    fn wait_for(path: &std::path::Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if text.ends_with('\n') {
                    return text;
                }
            }
            assert!(
                Instant::now() < deadline,
                "{} never appeared",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A SIGINT this process receives reaches a grandchild the child started
    /// in a session (and process group) of its own, and the runner reports it.
    // trace:STORY-1917 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn sigint_to_the_parent_reaches_a_grandchild_in_its_own_group() {
        let _exclusive = GATE.write().unwrap_or_else(|e| e.into_inner());
        EXCLUSIVE.with(|c| c.set(true));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                EXCLUSIVE.with(|c| c.set(false));
            }
        }
        let _reset = Reset;

        let tmp = tempfile::tempdir().unwrap();
        let gpid = tmp.path().join("gpid");
        let got = tmp.path().join("got");
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!(
                "setsid sh -c 'trap \"echo INT > {got}; exit 0\" INT; echo $$ > {gpid}; \
                 while :; do sleep 0.05; done'",
                got = got.display(),
                gpid = gpid.display()
            ))
            .stdin(std::process::Stdio::null());
        // The runner stays on this thread, which holds the exclusive gate;
        // a helper signals the process once the grandchild is up.
        let signaller = std::thread::spawn(move || {
            let grandchild: i32 = wait_for(&gpid).trim().parse().unwrap();
            // SAFETY: `getpgid`/`getpgrp`/`kill` only read ids or signal.
            unsafe {
                assert_eq!(libc::getpgid(grandchild), grandchild, "own group");
                assert_ne!(libc::getpgid(grandchild), libc::getpgrp());
                libc::kill(libc::getpid(), libc::SIGINT);
            }
        });
        let (_, interrupted) =
            crate::command_output_with_timeout_forwarding(cmd, Duration::from_secs(30), 1024, "")
                .unwrap();
        signaller.join().unwrap();
        assert_eq!(interrupted, Some(libc::SIGINT));
        assert_eq!(wait_for(&got), "INT\n");
    }
}
