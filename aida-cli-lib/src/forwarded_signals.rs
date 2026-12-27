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
pub(crate) fn record(target: i32, tree: &[u32], sig: i32, reason: &str, rc: i32) {
    use std::io::Write;
    if !matches!(sig, libc::SIGKILL | libc::SIGTERM) || reason.is_empty() {
        return;
    }
    let error = std::io::Error::last_os_error().raw_os_error();
    let result = match rc {
        0 => "sent",
        _ if error == Some(libc::ESRCH) => "no such process",
        _ => "refused",
    };
    let name = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim_end().replace(char::is_whitespace, "_"))
            .unwrap_or_else(|_| "unknown".into())
    };
    let sender = std::process::id();
    let at = chrono::Utc::now().timestamp_micros();
    let (from, to) = (name(sender), name(target.unsigned_abs()));
    let (count, sample) = (tree.len(), &tree[..tree.len().min(10)]);
    let line = format!(
        "{at} {sig} {target} {reason} {sender} ({from}) {result} {to} {count} {sample:?}\n"
    );
    #[cfg(test)]
    let root = crate::kernel::test_ambient::project_root();
    #[cfg(not(test))]
    let root = crate::find_project_root().ok().map(|p| {
        if p.join(".git").is_dir() {
            p
        } else {
            crate::main_worktree_root_from(&p)
        }
    });
    if let Some(root) = root {
        let path = root.join(".aida/signals.log");
        crate::events::rotate_file(&path, &path.with_extension("log.1"), 1 << 20);
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = std::fs::OpenOptions::new();
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        if let Ok(mut file) = options.create(true).append(true).open(path) {
            let _ = file.write(line.as_bytes());
        }
    }
}

pub(crate) fn send(target: i32, sig: i32, reason: &str) -> bool {
    let rc = unsafe { libc::kill(target, sig) };
    record(target, &[], sig, reason, rc);
    rc == 0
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
    // SAFETY: signal delivery to this process's own descendants and their
    // groups, all collected above; ESRCH (already gone) is ignored.
    unsafe {
        let mut rc = -1;
        for g in groups {
            rc &= libc::killpg(g, sig);
        }
        for &pid in tree {
            rc &= libc::kill(pid as libc::pid_t, sig);
        }
        record(-(root as i32), tree, sig, reason, rc);
    }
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
                    "15 -{pid} test-tree {} ({}) sent sleep 1000 {:?}",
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
            let mut f = Fixture::new();
            std::fs::create_dir(f.path()).unwrap();
            assert!(send(f.child.id() as i32, libc::SIGTERM, "test-stop"));
            f.ended();
        }

        #[test]
        fn strict_identity_refuses_recycled_numbers() {
            let mut f = Fixture::new();
            let pid = f.child.id();
            let start = aida_core::proc_identity::ProcIdentity::capture(pid)
                .unwrap()
                .legacy_ticks_start();
            assert!(!crate::solo_lock::signal_stop(pid, "wrong"));
            crate::forward_signal_to_child(pid, libc::SIGTERM, "wrong");
            assert!(f.child.try_wait().unwrap().is_none());
            assert!(!f.path().exists());
            crate::forward_signal_to_child(pid, libc::SIGTERM, &start);
            f.ended();
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("agent-forward"));
        }

        #[test]
        fn delivery_paths_use_their_own_reasons() {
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

            drop(f);
            let mut f = Fixture::new();
            let pid = f.child.id();
            let target = crate::status_sections::TerminateTarget::from_live_process(pid);
            crate::status_sections::terminate_pids_with_grace(&[target], 0);
            f.ended();
            assert!(std::fs::read_to_string(f.path())
                .unwrap()
                .contains("status-stop"));

            drop(f);
            let mut f = Fixture::new();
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
            let mut f = Fixture::new();
            crate::headless_linger::terminate_tree(&mut f.child).unwrap();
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
            let f = Fixture::new();
            let root = f.dir.path();
            std::thread::scope(|scope| {
                for reason in ["first", "second"] {
                    scope.spawn(move || {
                        let _guard = crate::kernel::test_ambient::replace(Some(
                            crate::kernel::test_ambient::Ambient {
                                project_root: root.to_path_buf(),
                                stdin_is_terminal: false,
                                stdout_is_terminal: false,
                                stderr_is_terminal: false,
                            },
                        ));
                        for _ in 0..50 {
                            assert!(!send(i32::MAX, libc::SIGKILL, reason));
                        }
                    });
                }
            });
            let log = std::fs::read_to_string(f.path()).unwrap();
            assert_eq!(log.lines().count(), 100);
            assert_eq!(log.matches("first").count(), 50);
            assert_eq!(log.matches("second").count(), 50);
            assert!(log
                .lines()
                .all(|line| line.ends_with("no such process unknown 0 []")));
        }

        #[test]
        fn bounded_rotation_and_no_such_process() {
            let f = Fixture::new();
            let path = f.path();
            for _ in 0..3 {
                std::fs::write(&path, vec![b'x'; (1 << 20) + 1]).unwrap();
                assert!(!send(i32::MAX, libc::SIGKILL, "test-missing"));
                assert!(std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("no such process unknown"));
            }
            assert_eq!(
                std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
                2
            );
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
