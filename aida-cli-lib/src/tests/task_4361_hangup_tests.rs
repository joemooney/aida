//! A hangup while a native Codex implementer runs still commits its work.
//! trace:TASK-4361 | ai:claude
use super::*;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::time::{Duration, Instant};

const NAME: &str = "agent_launch::task_4361_hangup_tests::task_4361_hangup";

// trace:TASK-4361 | ai:codex
pub(crate) fn checkpoint(site: &str) {
    use aida_core::exec_context::Environment;
    let env = Environment::capture();
    assert!(
        site != "grant-issue" || env.var("HANGUP_FIXTURE") != Ok("first-probe"),
        "the version checkpoint let the launcher reach issuance"
    );
    if !hung_up() && env.var("HANGUP_FIXTURE") == Ok(site) {
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn gone(pid: i32) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    stat.rsplit(") ")
        .next()
        .is_none_or(|rest| rest.is_empty() || rest.starts_with('Z'))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=h",
            "-c",
            "user.email=h@h",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The launcher: a native Codex implementer whose fake child writes work and
/// waits for `release`. The post-exit step commits with the trailer it gets.
fn fixture(mode: &str) -> ! {
    let dir = std::env::current_dir().unwrap();
    let project = dir.join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let user = crate::current_user_id(None);
    let grant = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &user,
        "advisor",
        &["implementer"],
    );
    let grant_env = crate::gate::seat_authority::GRANT_ENV;
    let _env = crate::test_env::EnvVarsGuard::apply(&[(grant_env, Some(grant.as_str()))]);
    let trap = if mode == "exit0" {
        "trap 'exit 0' HUP"
    } else {
        ""
    };
    // trace:TASK-4361 | ai:codex
    let version_hook = if mode == "first-probe" {
        r#"kill -HUP "$PPID""#
    } else {
        ":"
    };
    let agent = dir.join("agent");
    crate::test_exec::write_executable(
        &agent,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n\
             *\" --version \"*) : > '{d}/version-probe'; {version_hook}; echo 'codex-cli 0.0.0'; exit 0;;\n\
             *\" --probe-seat \"*) : > '{d}/seat-probe'; {preflight_hook}; echo \"seat_grant_valid=true expected_seat=true\"; exit 0;;\n\
             esac\n{trap}\n\
             echo work >> pending.txt\necho $$ >> {d}/child-pid\n\
             while [ ! -e {d}/release ]; do sleep 0.05; done\n",
            d = dir.display(),
            preflight_hook = if mode == "preflight" { r#"kill -HUP "$PPID""# } else { ":" },
        ),
    );
    if mode == "ignore" {
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }
    if mode == "gap" {
        *crate::forwarded_signals::tests::GAPS[2].lock().unwrap() = vec![libc::SIGHUP];
    }
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    crate::test_git::commit_fixture(&tree);
    // trace:TASK-4361 | ai:codex
    let startup = matches!(
        mode,
        "first-probe" | "lease-wait" | "grant-issue" | "preflight" | "bind-busy" | "before-version"
    );
    let _namespace =
        (mode == "bind-busy").then(|| crate::agent_handle::lock_namespace(&project).unwrap());
    let held = (mode == "lease-wait").then(|| {
        let sessions = project.join(".aida/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let record = format!(
            "id = '012345abcdef'\nscope = 'STORY-433'\nslug = 'story-433'\nowner = 'test'\nhostname = 'test'\nbranch = 'fixture'\nstarted_at = '{}'\nworktree_path = {tree:?}\n",
            chrono::Utc::now().to_rfc3339(),
        );
        std::fs::write(sessions.join("012345abcdef.toml"), record).unwrap();
        let lock = std::fs::File::create(sessions.join(session::LEASE_WRITE_LOCK)).unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        lock
    });
    if startup {
        std::fs::write(tree.join("pending.txt"), "before launch\n").unwrap();
        std::fs::write(dir.join("release"), "").unwrap();
    }
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: crate::codex_native_sandbox::CODEX_NATIVE_POSTURE
            .iter()
            .map(|s| s.to_string())
            .collect(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project,
        launch_cwd: tree,
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("STORY-433".into()),
        name: "hangup-relay".into(),
        lease_id: held.as_ref().map(|_| "012345abcdef".into()),
        native_session_id: None,
        resumed_from: None,
    };
    let step: Box<crate::ship_from_seat::PostExitStep> =
        Box::new(|_: &Path, tree: &Path, spec: &str, _: &str, clean: bool| {
            let refs = if clean { "" } else { "Refs " };
            git(tree, &["add", "-A"]);
            git(tree, &["commit", "-qm", &format!("work ({refs}{spec})")]);
            crate::ship_from_seat::PostExitCommit::Committed(git(tree, &["rev-parse", "HEAD"]))
        });
    let prompt = agent_initial_prompt_args(&config, &plan, &AgentPromptOptions::new(None, false));
    let pid_file = dir.join("child-pid");
    let rotate = startup || matches!(mode, "rotate" | "ignore" | "countdown" | "grant-hold");
    crate::ship_from_seat::with_post_exit_step(step, || {
        let on_spawn = || {
            // trace:TASK-4361 | ai:codex
            if matches!(mode, "countdown" | "grant-hold") {
                crate::seat_rotation::write_handoff_by(
                    &plan.project_root,
                    "implementer",
                    "next",
                    chrono::Utc::now(),
                    &crate::seat_rotation::HandoffWriter {
                        handle: Some(plan.name.clone()),
                        ..Default::default()
                    },
                )
                .unwrap();
                if mode == "grant-hold" {
                    crate::gate::seat_authority::test_support::rewrite_grant(&grant, |record| {
                        record.issued_at = chrono::Utc::now() - chrono::Duration::hours(2);
                        record.expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
                    });
                }
                std::fs::write(dir.join("release"), "").unwrap();
            }
            if matches!(mode, "on_spawn" | "rotate" | "preflight") {
                until("the child", || {
                    std::fs::metadata(&pid_file).is_ok_and(|m| m.len() > 0)
                });
                if mode != "preflight" {
                    unsafe { libc::raise(libc::SIGHUP) };
                }
            }
        };
        run_tracked_agent_after_spawn(
            &agent, &config, &plan, None, &prompt, None, false, false, None, rotate, on_spawn,
        )
    })
    .unwrap();
    std::process::exit(7)
}

/// A started launcher; dropping it kills whatever is left of it.
struct Run {
    dir: tempfile::TempDir,
    launcher: std::process::Child,
}

impl Run {
    fn start(mode: &str, terminal: Option<std::os::fd::OwnedFd>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        if mode == "gap" {
            std::fs::write(dir.path().join("release"), "").unwrap();
        }
        let mut cmd = std::process::Command::new(crate::test_exec::current_test_runner());
        cmd.args(["--exact", NAME, "--nocapture"])
            .env("HANGUP_FIXTURE", mode)
            .env("AIDA_HOME", dir.path().join("home"))
            .current_dir(dir.path())
            .stdin(std::process::Stdio::null());
        let tty = terminal.is_some();
        match terminal {
            Some(slave) => cmd.stdout(slave.try_clone().unwrap()).stderr(slave),
            None => cmd
                .stdout(std::process::Stdio::null())
                .stderr(std::fs::File::create(dir.path().join("log")).unwrap()),
        };
        // SAFETY: async-signal-safe calls only. A terminal's defaults, whatever
        // the test runner inherited (a lane may ignore or block SIGHUP).
        unsafe {
            cmd.pre_exec(move || {
                let mut set = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                for sig in crate::forwarded_signals::SIGNALS {
                    libc::signal(sig, libc::SIG_DFL);
                    libc::sigaddset(&mut set, sig);
                }
                libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                libc::setsid();
                if tty {
                    libc::ioctl(2, libc::TIOCSCTTY, 0);
                }
                Ok(())
            });
        }
        let launcher = cmd.spawn().unwrap();
        Self { dir, launcher }
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn child(&self) -> i32 {
        let file = self.path("child-pid");
        until("the child", || {
            std::fs::metadata(&file).is_ok_and(|m| m.len() > 0)
        });
        std::fs::read_to_string(file)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn signal(&self, sig: i32) {
        unsafe { libc::kill(self.launcher.id() as i32, sig) };
    }

    fn release(&self) {
        std::fs::write(self.path("release"), "").unwrap();
    }

    /// The launcher's end and the subject of the tree's last commit.
    fn end(&mut self) -> (std::process::ExitStatus, String) {
        let mut status = None;
        until("the launcher", || {
            status = self.launcher.try_wait().unwrap();
            status.is_some()
        });
        let log = std::fs::read_to_string(self.path("log")).unwrap_or_default();
        let subject = git(&self.path("tree"), &["log", "-1", "--format=%s"]);
        (status.unwrap(), format!("{subject}\n{log}"))
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if let Some(pid) = std::fs::read_to_string(self.path("child-pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
            .filter(|&pid| !gone(pid))
        {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = self.launcher.kill();
        let _ = self.launcher.wait();
    }
}

fn assert_hangup_commit(run: &mut Run) {
    let (status, subject) = run.end();
    let child = run.child();
    assert!(
        subject.starts_with("work (Refs STORY-433)"),
        "nothing committed: {subject}"
    );
    assert_eq!(status.signal(), Some(libc::SIGHUP), "{status:?} {subject}");
    until("the child's end", || gone(child));
}

#[cfg(target_os = "linux")]
#[test]
fn task_4361_hangup() {
    if let Ok(mode) = aida_core::exec_context::Environment::capture().var("HANGUP_FIXTURE") {
        fixture(&mode);
    }
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    // trace:TASK-4361 | ai:codex
    for mode in ["lease-wait", "grant-issue", "first-probe"] {
        let mut run = Run::start(mode, None);
        let (status, log) = run.end();
        use crate::gate::seat_authority::SeatGrant;
        let children = std::fs::read_dir(run.path("home/.aida/session-grants"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .map(|path| {
                serde_json::from_reader::<_, SeatGrant>(std::fs::File::open(path).unwrap()).unwrap()
            })
            .filter(|record| record.parent_grant_id.is_some());
        assert_eq!(children.count(), 0, "{mode}: issued a child grant");
        assert!(
            !run.path("seat-probe").exists(),
            "{mode}: seat preflight ran"
        );
        assert!(!run.path("child-pid").exists(), "{mode}: vendor started");
        assert!(log.starts_with("work (Refs STORY-433)"), "{mode}: {log}");
        assert_eq!(status.signal(), Some(libc::SIGHUP), "{mode}: {log}");
        assert_eq!(
            git(&run.path("tree"), &["show", "HEAD:pending.txt"]),
            "before launch"
        );
    }
    // trace:TASK-4361 | ai:codex
    for mode in ["preflight", "bind-busy", "before-version"] {
        let mut run = Run::start(mode, None);
        let (status, log) = run.end();
        assert!(!run.path("child-pid").exists(), "{mode}: vendor started");
        assert_eq!(status.signal(), Some(libc::SIGHUP), "{mode}: {log}");
        for probe in ["seat-probe", "version-probe"] {
            let started = run.path(probe).exists();
            assert_eq!(started, mode == "preflight", "{mode}: {probe}");
        }
        assert!(log.starts_with("work (Refs STORY-433)"), "{mode}: {log}");
    }
    for (mode, waiting) in [
        ("countdown", "relaunching hangup-relay #2"),
        ("grant-hold", "expired at"),
    ] {
        let mut run = Run::start(mode, None);
        until(waiting, || {
            std::fs::read_to_string(run.path("log"))
                .unwrap()
                .contains(waiting)
        });
        run.signal(libc::SIGHUP);
        assert_hangup_commit(&mut run);
    }

    // 1. The terminal closes while the child runs.
    let (mut master, mut slave) = (-1, -1);
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(opened, 0, "openpty");
    // Only the driver may hold the master, or closing it hangs up nothing.
    let (master, slave) = unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
        use std::os::fd::FromRawFd;
        (
            std::os::fd::OwnedFd::from_raw_fd(master),
            std::os::fd::OwnedFd::from_raw_fd(slave),
        )
    };
    let mut run = Run::start("default", Some(slave));
    run.child();
    drop(master);
    assert_hangup_commit(&mut run);
    // 2. The child exits 0 on the SIGHUP it is sent: still not completing.
    let mut run = Run::start("exit0", None);
    run.child();
    run.signal(libc::SIGHUP);
    assert_hangup_commit(&mut run);
    // 3. Right after the spawn, before any forwarder exists.
    assert_hangup_commit(&mut Run::start("on_spawn", None));
    // 4. Between the child's end and the exit step's own handling.
    assert_hangup_commit(&mut Run::start("gap", None));
    // 5. Ignored (nohup) under rotation: launcher and child run on, then end normally.
    // trace:TASK-4361 | ai:codex
    let mut run = Run::start("ignore", None);
    let child = run.child();
    run.signal(libc::SIGHUP);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        run.launcher.try_wait().unwrap().is_none() && !gone(child),
        "ignored SIGHUP ended it"
    );
    run.release();
    let (status, subject) = run.end();
    assert_eq!(status.code(), Some(7), "{status:?} {subject}");
    assert!(subject.starts_with("work (STORY-433)"), "{subject}");
    // 8. SIGINT while the child runs: as before this change.
    let mut run = Run::start("default", None);
    let child = run.child();
    // The launcher forwards SIGINT to the child once it catches it.
    let status = format!("/proc/{}/status", run.launcher.id());
    until("the SIGINT forwarder", || {
        let text = std::fs::read_to_string(&status).unwrap_or_default();
        let caught = text
            .lines()
            .find_map(|l| l.strip_prefix("SigCgt:"))
            .unwrap_or("0");
        u64::from_str_radix(caught.trim(), 16).unwrap_or(0) & 1 << (libc::SIGINT - 1) != 0
    });
    run.signal(libc::SIGINT);
    let (status, subject) = run.end();
    assert_eq!(status.code(), Some(1), "{status:?} {subject}");
    assert!(subject.starts_with("work (Refs STORY-433)"), "{subject}");
    until("the child's end", || gone(child));
    // 9. --rotate catches SIGHUP during the first generation.
    // trace:TASK-4361 | ai:codex
    assert_hangup_commit(&mut Run::start("rotate", None));
}

/// Kills and reaps the child on every way out of the test.
struct Reap(std::process::Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn task_4361_wait_escalates_to_the_own_child() {
    for (ignored, ends_by) in [("HUP TERM", libc::SIGKILL), ("HUP", libc::SIGTERM)] {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let script = format!(
            "trap '' {ignored}; : > {}; while :; do sleep 0.05; done",
            ready.display()
        );
        let mut child = Reap(
            std::process::Command::new("sh")
                .args(["-c", &script])
                .spawn()
                .unwrap(),
        );
        let started = Instant::now();
        let seen = || {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{ignored}: never ended"
            );
            ready.exists()
        };
        let status = crate::hangup::wait(&mut child.0, seen, Duration::from_millis(300)).unwrap();
        assert_eq!(status.signal(), Some(ends_by), "{ignored}");
    }
}
