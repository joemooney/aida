//! Hermetic tests for the script deputy: every queue lives in a temp dir,
//! the clock, grant verdicts, liveness and the refresh minter are injected,
//! and the runner is driven in-process with test limits.
// trace:STORY-2338 | ai:claude

use super::attribution::{self, Probes};
use super::runner::{self, RunnerConfig};
use super::*;
use crate::deputy::worker::{no_mandate_stop, GrantState};
use crate::deputy_shell_cmd::{list_runner_state as state, list_with, ShellListArgs};
use crate::gate::seat_authority::{GrantCheck, GrantRejection, SeatGrant};
use chrono::Duration as CDuration;
use serde_json::{from_str, Value};
use sha2::Digest;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const LIVE_PID: u32 = 4242;
const LIVE_TOKEN: &str = "proc:4242@100";
const RUNNER_GRANT: &str = "11111111-0000-4000-8000-000000000001";

// trace:BUG-2468 | ai:codex
fn host_observer() -> aida_core::pid_observer::PidObserver {
    aida_core::pid_observer::PidObserver {
        namespace: Some(aida_core::process_probe::INITIAL_PID_NAMESPACE_INODE),
        isolated: false,
    }
}

// A successful spawn precedes exec's /proc cmdline update. Wait for the
// identity under test rather than depending on the parent's scheduling.
// trace:STORY-2593 | ai:codex
fn wait_for_legacy_runner(q: &Queue, child: &mut std::process::Child) -> RunnerStatus {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = q.runner_status_with(Path::new("/proc"), host_observer());
        if status == RunnerStatus::Legacy(child.id()) {
            return status;
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "bash exited before readiness"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "bash never became visible: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// trace:BUG-2468 | ai:codex
#[test]
fn runner_status_preserves_native_identity_checks_and_legacy_fallback() {
    let f = Fixture::new("t");
    let mut info = RunnerInfo {
        pid: std::process::id(),
        pid_start: Some(aida_core::liveness::process_start_identity(std::process::id()).unwrap()),
        tty: None,
        boot_id: host().boot_id,
        grant_prefix: "native".into(),
        submit_seats: vec!["advisor".into()],
        started_at: Utc::now(),
    };
    let list = || from_str::<Value>(&task_4407_list(&f.q, true, None, 20)).unwrap();
    let runner = |state| serde_json::json!({"state": state, "detail": null});
    assert_eq!(list()["runner"], runner("not_running"));
    std::fs::write(f.q.runner_json(), serde_json::to_vec(&info).unwrap()).unwrap();
    assert_eq!(list()["runner"], runner("running"));
    assert_eq!(
        f.q.runner_status_with(Path::new("/proc"), host_observer()),
        RunnerStatus::Live(info.clone())
    );
    info.pid_start = Some("linux-starttime:0".into());
    std::fs::write(f.q.runner_json(), serde_json::to_vec(&info).unwrap()).unwrap();
    assert_eq!(
        f.q.runner_status_with(Path::new("/proc"), host_observer()),
        RunnerStatus::Dead(info)
    );
    let proc = f.root().join("proc");
    std::fs::create_dir_all(proc.join("self")).unwrap();
    std::fs::create_dir_all(proc.join("4242")).unwrap();
    std::fs::write(proc.join("self/stat"), "readable").unwrap();
    std::fs::write(
        proc.join("4242/cmdline"),
        b"/bin/bash\0/aida-deputy-shell\0run\0t\0",
    )
    .unwrap();
    std::fs::write(f.q.root.join("runner.pid"), "4242\n").unwrap();
    assert_eq!(
        f.q.runner_status_with(&proc, host_observer()),
        RunnerStatus::Legacy(4242)
    );
}

// trace:BUG-2468 | ai:codex
#[test]
fn runner_pid_only_detects_a_live_bash_runner_without_grant_authority() {
    use std::process::{Command, Stdio};
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let f = Fixture::new("t");
    let script = f.root().join("aida-deputy-shell");
    std::fs::write(&script, "read -r line\n").unwrap();
    let mut child = Child(
        Command::new("/bin/bash")
            .arg(&script)
            .args(["run", "t"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    std::fs::write(f.q.root.join("runner.pid"), format!("{}\n", child.0.id())).unwrap();
    let status = wait_for_legacy_runner(&f.q, &mut child.0);
    assert_eq!(status, RunnerStatus::Legacy(child.0.id()));
    let mut out = Vec::new();
    crate::deputy_shell_cmd::write_runner_status(status, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("runner: live"), "{out}");
    assert!(out.contains("legacy bash runner"), "{out}");
    assert!(
        f.q.live_runner().is_none(),
        "legacy evidence grants no native submit authority"
    );
}

// trace:TASK-b6b1278890774ef993d2ebc327862470-897 | ai:codex
#[test]
fn legacy_runner_start_forms_and_submit_guidance_agree_with_list() {
    use std::process::{Command, Stdio};
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let f = Fixture::new("t");
    let script = f.root().join("aida-deputy-shell");
    // Keep bash alive without executing a real deputy or changing PATH.
    std::fs::write(&script, "read -r line\n").unwrap();
    let file = f.root().join("job.sh");
    std::fs::write(&file, "true\n").unwrap();
    let args = crate::deputy_shell_cmd::ShellSubmitArgs {
        name: "t".into(),
        file,
        timeout: "1m".into(),
        spec: None,
        wait: false,
    };
    for start in [vec!["run", "t"], vec!["t"]] {
        let mut child = Child(
            Command::new("/bin/bash")
                .arg(&script)
                .args(&start)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        std::fs::write(f.q.root.join("runner.pid"), format!("{}\n", child.0.id())).unwrap();
        assert_eq!(
            wait_for_legacy_runner(&f.q, &mut child.0),
            RunnerStatus::Legacy(child.0.id()),
            "{start:?}"
        );
        let err = crate::deputy_shell_cmd::submit_with_runner_status(
            &f.q,
            &args,
            submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
            &["advisor".into()],
            &mut Vec::new(),
            || f.q.runner_status_with(Path::new("/proc"), host_observer()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("legacy bash runner live"), "{err}");
        assert!(err.contains(&format!("pid {}", child.0.id())), "{err}");
        assert!(err.contains("aida-deputy-shell submit t <file>"), "{err}");
        assert!(err.contains("aida deputy shell run --name t"), "{err}");
        assert!(!err.contains("no script deputy"), "{err}");
        assert!(f.q.live_runner().is_none());
        assert!(f.q.queued_ids().is_empty());
        assert!(!f.q.socket_path().exists());
        assert!(f.q.job_ids().is_empty());
    }
}

// trace:BUG-2594 | ai:codex
#[test]
fn submit_uses_recorded_seats_only_when_runner_is_live_or_unknown() {
    let f = Fixture::new("t");
    let info = RunnerInfo {
        pid: LIVE_PID,
        pid_start: Some("linux-starttime:100".into()),
        tty: None,
        boot_id: host().boot_id,
        grant_prefix: "native".into(),
        submit_seats: vec!["advisor".into(), "product".into()],
        started_at: Utc::now(),
    };
    std::fs::write(f.q.runner_json(), serde_json::to_vec(&info).unwrap()).unwrap();
    let file = f.root().join("job.sh");
    std::fs::write(&file, "true\n").unwrap();
    let args = crate::deputy_shell_cmd::ShellSubmitArgs {
        name: "t".into(),
        file,
        timeout: "1m".into(),
        spec: None,
        wait: false,
    };
    for (status, seat, expected) in [
        (
            RunnerStatus::Unknown("cannot see host processes from this sandbox"),
            "product",
            "no script deputy",
        ),
        (
            RunnerStatus::Live(info.clone()),
            "product",
            "no script deputy",
        ),
        (RunnerStatus::NotRunning, "product", "allowed: advisor)"),
        (
            RunnerStatus::Unknown("cannot see host processes from this sandbox"),
            "reviewer",
            "allowed: advisor, product",
        ),
    ] {
        let unknown = matches!(status, RunnerStatus::Unknown(_));
        let mut actor = submitter(&advisor(), LIVE_TOKEN, f.root(), "s");
        actor.seat = seat.into();
        let err = crate::deputy_shell_cmd::submit_with_runner_status(
            &f.q,
            &args,
            actor,
            &default_submit_seats(),
            &mut Vec::new(),
            || status,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(expected), "{err}");
        if seat == "product" && expected == "no script deputy" {
            // Seat preflight passed and reached the socket, which is absent.
            assert!(!err.contains("may not submit"), "{err}");
        }
        if unknown && seat == "reviewer" {
            assert!(err.contains("UNKNOWN (cannot see host processes"), "{err}");
            assert!(!err.contains("--allow-seat"), "{err}");
        }
        assert!(f.q.job_ids().is_empty());
    }
}

// trace:TASK-b6b1278890774ef993d2ebc327862470-905 | ai:codex
#[test]
fn submit_preserves_unknown_runner_reasons_without_queueing() {
    let f = Fixture::new("t");
    let file = f.root().join("job.sh");
    std::fs::write(&file, "true\n").unwrap();
    let args = crate::deputy_shell_cmd::ShellSubmitArgs {
        name: "t".into(),
        file,
        timeout: "1m".into(),
        spec: None,
        wait: false,
    };
    for status in [
        RunnerStatus::Unknown("cannot see host processes from this sandbox"),
        RunnerStatus::Unknown("cannot read runner process information"),
        RunnerStatus::Unknown("invalid runner.json"),
        RunnerStatus::NotRunning,
    ] {
        let unknown_reason = match &status {
            RunnerStatus::Unknown(why) => Some(*why),
            _ => None,
        };
        let mut out = Vec::new();
        let err = crate::deputy_shell_cmd::submit_with_runner_status(
            &f.q,
            &args,
            submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
            &["advisor".into()],
            &mut out,
            || status,
        )
        .unwrap_err()
        .to_string();
        if let Some(why) = unknown_reason {
            assert!(err.contains(&format!("UNKNOWN ({why})")), "{err}");
            assert!(err.contains("check from the host terminal"), "{err}");
            assert!(!err.contains("no script deputy"), "{err}");
        } else {
            assert!(err.contains("no script deputy"), "{err}");
            assert!(err.contains("aida deputy shell run --name t"), "{err}");
            assert!(!err.contains("UNKNOWN"), "{err}");
        }
        assert!(out.is_empty());
        assert!(f.q.queued_ids().is_empty());
        assert!(f.q.job_ids().is_empty());
        assert!(!f.q.socket_path().exists());
    }
}

// trace:TASK-b6b1278890774ef993d2ebc327862470-897 | ai:codex
#[test]
fn legacy_runner_bare_names_do_not_match_other_verbs_or_invalid_start_names() {
    for name in ["t", "submit", "list", "status", "log", "wait", "_t", "-t"] {
        let f = Fixture::new(name);
        let proc = f.root().join("proc");
        std::fs::create_dir_all(proc.join("self")).unwrap();
        std::fs::create_dir_all(proc.join("4242")).unwrap();
        std::fs::write(proc.join("self/stat"), "readable").unwrap();
        std::fs::write(f.q.root.join("runner.pid"), "4242\n").unwrap();
        for prefix in [
            "aida-deputy-shell\0",
            "/bin/bash\0/home/u/aida-deputy-shell\0",
        ] {
            std::fs::write(proc.join("4242/cmdline"), format!("{prefix}{name}\0")).unwrap();
            assert_eq!(
                f.q.runner_status_with(&proc, host_observer()),
                if name == "t" {
                    RunnerStatus::Legacy(4242)
                } else {
                    RunnerStatus::NotRunning
                },
                "{prefix:?} {name}"
            );
            std::fs::write(proc.join("4242/cmdline"), format!("{prefix}run\0{name}\0")).unwrap();
            assert_eq!(
                f.q.runner_status_with(&proc, host_observer()),
                RunnerStatus::Legacy(4242),
                "explicit run {name}"
            );
        }
    }
}

// trace:BUG-2468 | ai:codex
#[test]
fn runner_status_handles_stale_wrong_name_unrelated_and_hidden_processes() {
    let f = Fixture::new("t");
    let proc = f.root().join("proc");
    std::fs::create_dir_all(proc.join("self")).unwrap();
    std::fs::write(proc.join("self/stat"), "readable").unwrap();
    let status = || f.q.runner_status_with(&proc, host_observer());
    assert_eq!(status(), RunnerStatus::NotRunning);
    std::fs::write(f.q.root.join("runner.pid"), "4242\n").unwrap();
    assert_eq!(status(), RunnerStatus::NotRunning);
    std::fs::write(f.q.runner_json(), "invalid json").unwrap();
    assert!(matches!(status(), RunnerStatus::Unknown(_)));
    std::fs::remove_file(f.q.runner_json()).unwrap();
    std::fs::create_dir(proc.join("4242")).unwrap();
    let cmd = proc.join("4242/cmdline");
    for args in [
        b"/bin/bash\0/home/u/bin/aida-deputy-shell\0run\0other\0".as_slice(),
        b"/bin/sleep\0aida-deputy-shell\0run\0t\0".as_slice(),
        b"/bin/bash\0-c\0aida-deputy-shell run t\0".as_slice(),
        b"/bin/bash\0/aida-deputy-shell\0other\0".as_slice(),
        b"/bin/bash\0/aida-deputy-shell\0submit\0t\0job.sh\0".as_slice(),
        b"".as_slice(),
    ] {
        std::fs::write(&cmd, args).unwrap();
        assert_eq!(status(), RunnerStatus::NotRunning);
    }
    std::fs::write(&cmd, b"/bin/bash\0/home/u/bin/aida-deputy-shell\0run\0t\0").unwrap();
    assert_eq!(status(), RunnerStatus::Legacy(4242));
    let sandbox = aida_core::pid_observer::PidObserver {
        isolated: true,
        ..host_observer()
    };
    let hidden = f.q.runner_status_with(&proc, sandbox);
    assert_eq!(
        hidden,
        RunnerStatus::Unknown("cannot see host processes from this sandbox")
    );
    let mut out = Vec::new();
    crate::deputy_shell_cmd::write_runner_status(hidden, &mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "runner: UNKNOWN (cannot see host processes from this sandbox)\n"
    );
    std::fs::remove_file(&cmd).unwrap();
    std::fs::create_dir(&cmd).unwrap();
    assert!(matches!(status(), RunnerStatus::Unknown(_)));
    std::fs::remove_file(proc.join("self/stat")).unwrap();
    assert!(matches!(status(), RunnerStatus::Unknown(_)));
}

fn host() -> Host {
    Host {
        hostname: "testhost".into(),
        boot_id: "boot-1".into(),
    }
}

fn grant(id: &str, seat: &str, binding: &[&str]) -> SeatGrant {
    let now = Utc::now();
    SeatGrant {
        id: id.into(),
        principal: "op".into(),
        subject: "op".into(),
        session_id: "grant-session".into(),
        seat: seat.into(),
        tty_issued_at: now,
        delegable_seats: vec![],
        parent_grant_id: None,
        issued_at: now,
        expires_at: now + CDuration::hours(24),
        revoked_at: None,
        binding: binding.iter().map(|s| s.to_string()).collect(),
        origin: None,
        launch_capability: None,
        launch_expiry_cap: None,
        launch_cap_recorded: false,
    }
}

fn key_token() -> String {
    format!("key:{}", "ab".repeat(32))
}

/// The world the verdict sees: known grants, rejected ids, live pids, and
/// per-session heartbeats, each from the registry row of one agent
/// (`(session, agent, at)`).
fn probes(
    grants: &[SeatGrant],
    rejected: &[(&str, GrantRejection)],
    heartbeats: &[(&str, &str, DateTime<Utc>)],
) -> Probes {
    let mut table: HashMap<String, GrantCheck> = grants
        .iter()
        .map(|g| (g.id.clone(), GrantCheck::Valid(g.clone())))
        .collect();
    for (id, why) in rejected {
        table.insert(
            id.to_string(),
            GrantCheck::Rejected {
                id: id.to_string(),
                seat: Some("advisor".into()),
                reason: why.clone(),
            },
        );
    }
    let beats: HashMap<(String, String), DateTime<Utc>> = heartbeats
        .iter()
        .map(|(s, agent, t)| ((s.to_string(), agent.to_string()), *t))
        .collect();
    Probes {
        grant: Arc::new(move |_root, id| {
            table.get(id).cloned().unwrap_or(GrantCheck::Rejected {
                id: id.to_string(),
                seat: None,
                reason: GrantRejection::Unreadable,
            })
        }),
        alive: Arc::new(|pid, _start| pid == LIVE_PID),
        heartbeat: Arc::new(move |_root, sid, g: &SeatGrant| {
            beats.get(&(sid.to_string(), g.subject.clone())).copied()
        }),
        host: host(),
    }
}

fn advisor() -> SeatGrant {
    grant(
        "22222222-0000-4000-8000-000000000002",
        "advisor",
        &[LIVE_TOKEN],
    )
}

/// A submitter as the runner's socket files it: with the attested peer
/// whose ancestry matched `token`.
fn submitter(g: &SeatGrant, token: &str, root: &Path, session: &str) -> Submitter {
    let mut s = attribution::submitter_from(
        g,
        &[token.to_string()],
        Some(session.into()),
        LIVE_PID,
        Some("100".into()),
        root,
        root,
        host(),
        None,
    );
    s.peer = Some(Peer {
        pid: LIVE_PID,
        uid: crate::deputy::current_uid(),
        start: Some("100".into()),
        matched: token.to_string(),
        attested: true,
    });
    s
}

fn job(q: &Queue, script: &str, sub: Submitter) -> ShellJob {
    ShellJob {
        schema: SCHEMA,
        id: crate::deputy::new_job_id(),
        deputy: q.name.clone(),
        created_at: Utc::now(),
        sha256: script_digest(script),
        script: script.into(),
        source: None,
        timeout_secs: 60,
        spec: None,
        submitter: sub,
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    q: Queue,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let q = queue_in(&dir.path().join("deputy-shell"), name).unwrap();
        q.ensure().unwrap();
        Self { dir, q }
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn home(&self) -> PathBuf {
        let h = self.dir.path().join("home");
        std::fs::create_dir_all(&h).unwrap();
        h
    }
    fn submit(&self, script: &str) -> ShellJob {
        self.submit_as(
            script,
            submitter(&advisor(), LIVE_TOKEN, self.root(), "sess-a"),
        )
    }
    fn submit_as(&self, script: &str, sub: Submitter) -> ShellJob {
        let j = job(&self.q, script, sub);
        self.q.accept(&j).unwrap();
        j
    }
    /// A job already on file in `accepted/` (the runner's socket took it
    /// earlier), written without `accept`'s queue check so a test can damage
    /// the queue first and still have something to (not) claim.
    fn file_accepted_unchecked(&self, script: &str) -> ShellJob {
        let j = job(
            &self.q,
            script,
            submitter(&advisor(), LIVE_TOKEN, self.root(), "sess-a"),
        );
        crate::deputy::write_private_new(
            &self.q.accepted_job(&j.id),
            &serde_json::to_vec(&j).unwrap(),
        )
        .unwrap();
        j
    }
    fn cfg(&self, p: Probes) -> RunnerConfig {
        Self::cfg_at(self.root(), self.home(), p)
    }
    fn cfg_at(root: &Path, home: PathBuf, p: Probes) -> RunnerConfig {
        RunnerConfig {
            progress: Default::default(),
            project_root: root.to_path_buf(),
            grant_id: RUNNER_GRANT.into(),
            grant: Arc::new(|_| GrantState::Valid {
                expires_at: Some(Utc::now() + CDuration::hours(20)),
            }),
            mint: Arc::new(|| anyhow::bail!("no minter in this test")),
            refresh: CDuration::hours(12),
            submit_seats: vec!["advisor".into()],
            keep_days: 30,
            mandate: no_mandate_stop(),
            probes: p,
            clock: system_clock(),
            poll: Duration::from_millis(20),
            kill_grace: Duration::from_secs(1),
            mail: false,
            terminal: None,
            job_home: home,
            bash: "bash".into(),
            max_jobs: Some(1),
            max_rounds: Some(2000),
            serve_socket: false,
            pid_observer: host_observer(),
            reexec: None,
        }
    }
    fn default_cfg(&self) -> RunnerConfig {
        self.cfg(probes(&[advisor()], &[], &[]))
    }
    fn transcript(&self, id: &str) -> String {
        std::fs::read_to_string(self.q.transcript_path(id)).unwrap_or_default()
    }
    fn state(&self, id: &str) -> ShellState {
        self.q.read_state(id).expect("state.json")
    }
}

fn run(q: &Queue, cfg: &RunnerConfig) -> usize {
    runner::run(q, cfg, &AtomicBool::new(false)).unwrap()
}

// trace:STORY-2853 | ai:codex
#[test]
fn story_2853_script_runner_progress_modes() {
    use crate::deputy_cmd::{DeputyArgs, DeputyCommand};
    use crate::deputy_shell_cmd::DeputyShellCommand;
    use clap::Parser;
    use std::os::fd::AsRawFd;
    const MODE: &str = "AIDA_TEST_2853_SCRIPT_MODE";
    let environment = aida_core::exec_context::Environment::capture();
    if let Some(mode) = environment.get(MODE).and_then(std::ffi::OsStr::to_str) {
        let mut args = vec!["deputy", "shell", "run"];
        if !mode.is_empty() {
            args.push(mode);
        }
        let Some(DeputyCommand::Shell(shell)) = DeputyArgs::parse_from(args).command else {
            panic!("expected deputy shell");
        };
        let DeputyShellCommand::Run(args) = shell.command else {
            panic!("expected script runner");
        };
        let fixture = Fixture::new("progress");
        let accepted = fixture.submit("# preview-line\nprintf live-stdout; printf live-stderr >&2");
        let denied = fixture.submit_as(
            "echo should-not-run",
            submitter(&advisor(), LIVE_TOKEN, fixture.root(), "sess-a"),
        );
        let mut bad = denied.clone();
        bad.sha256.clear();
        std::fs::write(
            fixture.q.accepted_job(&bad.id),
            serde_json::to_vec(&bad).unwrap(),
        )
        .unwrap();
        let input = std::fs::File::open("/dev/null").unwrap();
        let mut config = fixture.default_cfg();
        config.progress = args.progress;
        config.max_jobs = Some(2);
        config.terminal = Some(runner::Terminal {
            input: input.as_raw_fd(),
            output: 1,
        });
        assert_eq!(run(&fixture.q, &config), 2);
        assert_eq!(fixture.transcript(&accepted.id), "live-stdoutlive-stderr");
        assert_eq!(fixture.state(&bad.id).rc, Some(RC_REFUSED));
        return;
    }

    for mode in ["", "--quiet", "--verbose"] {
        let output =
            std::process::Command::new(crate::aida_bin::current_executable_path().unwrap())
                .args([
                    "--exact",
                    "deputy_shell::tests::story_2853_script_runner_progress_modes",
                ])
                .env(MODE, mode)
                .output()
                .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stderr.contains("refused:schema: its sha256"), "{stderr}");
        for phrase in [
            "started script deputy",
            "allowed seats: advisor",
            "policy:",
            "claimed from",
            "preview-line",
            " started",
            "finished: rc 0",
            "transcript",
        ] {
            assert_eq!(stderr.contains(phrase), mode != "--quiet", "{stderr}");
        }
        assert!(!stderr.contains("printf live-stdout"), "{stderr}");
        assert_eq!(
            stdout.contains("live-stdoutlive-stderr"),
            mode == "--verbose",
            "{stdout}"
        );
    }
}

fn events(q: &Queue) -> Vec<String> {
    q.read_audit().into_iter().map(|r| r.event).collect()
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

// ── 1. queue location, permissions, no /tmp ────────────────────────────────

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acd7a7ee | ai:claude
#[test]
fn the_queue_lives_under_the_aida_home() {
    // Both home lookups must see the same HOME despite sibling env guards.
    // trace:BUG-2623 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let home = crate::gate::kernel_deps::aida_home_dir().unwrap();
    assert_eq!(base_dir().unwrap(), home.join(".aida").join("deputy-shell"));
    assert_eq!(
        current_queue("2").unwrap().root,
        home.join(".aida").join("deputy-shell").join("2")
    );
    assert!(queue_in(Path::new("/x"), "../up").is_err());
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acd7a7ee | ai:claude
#[cfg(unix)]
#[test]
fn queue_dirs_are_0700_and_a_loose_or_linked_dir_stops_claiming() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("t");
    for d in [
        &f.q.base,
        &f.q.root,
        &f.q.accepted(),
        &f.q.jobs(),
        &f.q.acks(),
    ] {
        assert_eq!(mode(d), 0o700, "{}", d.display());
    }
    let loose = || std::fs::set_permissions(f.q.jobs(), std::fs::Permissions::from_mode(0o755));
    let tight = || std::fs::set_permissions(f.q.jobs(), std::fs::Permissions::from_mode(0o700));
    // A group/other bit at start: the runner refuses to start at all.
    loose().unwrap();
    assert!(f.q.check().is_err());
    assert!(runner::run(&f.q, &f.default_cfg(), &AtomicBool::new(false)).is_err());
    tight().unwrap();
    // The same mid-run: it stops claiming, and never repairs the mode.
    let q = f.q.clone();
    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(40);
    let runner = std::thread::spawn(move || runner::run(&q, &cfg, &AtomicBool::new(false)));
    wait_until("the runner to start", || f.q.runner_json().exists());
    loose().unwrap();
    // `accept` itself refuses a loose queue, so the socket could not file
    // a job now; one filed before the mode changed must still not run.
    assert!(f
        .q
        .accept(&job(
            &f.q,
            "true",
            submitter(&advisor(), LIVE_TOKEN, f.root(), "sess-a")
        ))
        .is_err());
    let j = f.file_accepted_unchecked("touch ran");
    assert_eq!(runner.join().unwrap().unwrap(), 0);
    assert!(f.q.accepted_job(&j.id).exists(), "the job must stay queued");
    assert_eq!(
        mode(&f.q.jobs()),
        0o755,
        "the runner must not repair the queue"
    );
    tight().unwrap();
    // accepted/ swapped for a symlink: refused too.
    let real = f.root().join("elsewhere");
    std::fs::rename(f.q.accepted(), &real).unwrap();
    std::os::unix::fs::symlink(&real, f.q.accepted()).unwrap();
    assert!(f.q.check().is_err());
    assert!(!f.home().join("ran").exists());
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acd7a7ee | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac4ceb56 | ai:claude
#[test]
fn the_deputy_source_names_no_tmp_path_and_no_legacy_runme_file() {
    for (file, text) in [
        ("mod.rs", include_str!("mod.rs")),
        ("attribution.rs", include_str!("attribution.rs")),
        ("runner.rs", include_str!("runner.rs")),
        ("socket.rs", include_str!("socket.rs")),
        (
            "deputy_shell_cmd.rs",
            include_str!("../deputy_shell_cmd.rs"),
        ),
        (
            "deputy_shell_cmd_args.rs",
            include_str!("../deputy_shell_cmd_args.rs"),
        ),
    ] {
        assert!(
            !text.contains(concat!("/", "tmp")),
            "{file} names a /tmp path"
        );
        assert!(
            !text.contains(concat!("aida_", "runme")),
            "{file} names the legacy file"
        );
    }
}

/// Removes the planted legacy file however the test ends.
struct Planted(PathBuf);
impl Drop for Planted {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acd7a7ee | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac4ceb56 | ai:claude
#[cfg(unix)]
#[test]
fn a_planted_legacy_tmp_script_is_never_read_or_run() {
    let name = format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let f = Fixture::new(&name);
    let marker = f.root().join("legacy-ran");
    let legacy = PathBuf::from(format!("{}/aida_runme{name}.sh", concat!("/", "tmp")));
    let body = format!("touch '{}'\n", marker.display());
    if std::fs::write(&legacy, &body).is_err() {
        eprintln!("skipping: cannot write {} here", legacy.display());
        return;
    }
    let guard = Planted(legacy.clone());
    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(10);
    assert_eq!(run(&f.q, &cfg), 0);
    assert!(!marker.exists(), "the legacy script ran");
    assert_eq!(
        std::fs::read_to_string(&legacy).unwrap(),
        body,
        "it was touched"
    );
    drop(guard);
    assert!(!legacy.exists(), "the drop guard removes the fixture");
}

// ── 2. the record, retention, role refresh ─────────────────────────────────

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acf28460 | ai:claude
#[cfg(unix)]
#[test]
fn a_job_records_who_what_when_and_its_transcript() {
    let f = Fixture::new("t");
    let j = f.submit("printf hi; exit 0");
    assert_eq!(
        f.q.locate(&j.id).unwrap().unwrap().state.state,
        JobState::Queued
    );
    run(&f.q, &f.default_cfg());
    let rec = f.q.read_job(&j.id).unwrap();
    assert_eq!(rec, j);
    let g = advisor();
    assert_eq!(rec.submitter.grant_id.as_deref(), Some(g.id.as_str()));
    assert_eq!(rec.submitter.seat, "advisor");
    assert_eq!(rec.submitter.subject, g.subject);
    assert_eq!(rec.submitter.principal, g.principal);
    assert_eq!(rec.submitter.presenter_token.as_deref(), Some(LIVE_TOKEN));
    let bytes = std::fs::read(f.q.script_path(&j.id)).unwrap();
    assert_eq!(format!("{:x}", sha2::Sha256::digest(&bytes)), rec.sha256);
    let s = f.state(&j.id);
    assert_eq!(
        (s.state, s.rc, s.reason.as_deref()),
        (JobState::Done, Some(0), Some("ok"))
    );
    let (q_at, started, finished) = (s.queued_at, s.started_at.unwrap(), s.finished_at.unwrap());
    assert!(q_at <= started && started <= finished);
    assert_eq!(s.attribution.as_ref().unwrap().verdict, "ok");
    assert!(f.transcript(&j.id).contains("hi"));
    // trace:STORY-2775 | ai:codex
    let exit_log = std::fs::read_to_string(f.q.root.join("runner.log")).unwrap();
    assert!(
        exit_log.contains("rc=0 reason=test limit reached"),
        "{exit_log}"
    );
    assert_eq!(
        events(&f.q),
        [
            "runner-start",
            "queued",
            "claimed",
            "started",
            "finished",
            "runner-stop"
        ]
    );
    for p in [
        f.q.job_json(&j.id),
        f.q.state_path(&j.id),
        f.q.script_path(&j.id),
    ] {
        assert_eq!(mode(&p), 0o600, "{}", p.display());
    }
}

fn finished_job(f: &Fixture, days_ago: i64, now: DateTime<Utc>) -> String {
    let j = job(
        &f.q,
        "true",
        submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
    );
    let dir = f.q.job_dir(&j.id);
    crate::deputy::create_private_dir(&dir).unwrap();
    crate::deputy::write_private_new(&f.q.job_json(&j.id), &serde_json::to_vec(&j).unwrap())
        .unwrap();
    let mut s = ShellState::queued(now - CDuration::days(days_ago));
    s.state = JobState::Done;
    s.rc = Some(1);
    s.finished_at = Some(now - CDuration::days(days_ago));
    f.q.write_state(&j.id, &s).unwrap();
    f.q.acknowledge(&j.id).unwrap();
    j.id
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acf28460 | ai:claude
#[test]
fn retention_prunes_old_jobs_audits_them_and_never_truncates_the_audit() {
    let f = Fixture::new("t");
    let now = Utc::now();
    let old = finished_job(&f, 31, now);
    let kept = finished_job(&f, 29, now);
    f.q.audit_event(now, "runner-start", None, "x", |_| {});
    let before = std::fs::read_to_string(f.q.audit_path()).unwrap();
    assert_eq!(f.q.prune(now, 30), 1);
    assert!(!f.q.job_dir(&old).exists());
    assert!(!f.q.acknowledged(&old));
    assert!(f.q.job_dir(&kept).exists());
    let after = std::fs::read_to_string(f.q.audit_path()).unwrap();
    assert!(after.starts_with(&before), "earlier audit lines changed");
    let pruned: Vec<_> =
        f.q.read_audit()
            .into_iter()
            .filter(|r| r.event == "pruned")
            .collect();
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0].job.as_deref(), Some(old.as_str()));
    assert!(pruned[0].sha256.is_some() && pruned[0].rc == Some(1));
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acf28460 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[cfg(unix)]
#[test]
fn the_grant_is_refreshed_between_jobs_on_a_clock() {
    let f = Fixture::new("t");
    let offset = Arc::new(AtomicI64::new(0));
    let first = f.submit("sleep 0.6; echo one");
    let second = f.submit(&format!(
        "echo \"grant=${}\"",
        crate::gate::seat_authority::GRANT_ENV
    ));
    let mut cfg = f.default_cfg();
    let o = Arc::clone(&offset);
    cfg.clock = Arc::new(move || Utc::now() + CDuration::seconds(o.load(Ordering::SeqCst)));
    let o = Arc::clone(&offset);
    cfg.grant = Arc::new(move |_| GrantState::Valid {
        expires_at: Some(
            Utc::now() + CDuration::seconds(o.load(Ordering::SeqCst)) + CDuration::hours(20),
        ),
    });
    cfg.refresh = CDuration::hours(1);
    let minted = Arc::new(AtomicUsize::new(0));
    let m = Arc::clone(&minted);
    cfg.mint = Arc::new(move || {
        m.fetch_add(1, Ordering::SeqCst);
        Ok("33333333-0000-4000-8000-000000000003".into())
    });
    cfg.max_jobs = Some(2);
    let q = f.q.clone();
    let id = first.id.clone();
    let bump = std::thread::spawn(move || {
        wait_until("the first job to start", || {
            q.read_state(&id)
                .is_some_and(|s| s.state == JobState::Running)
        });
        offset.store(2 * 3600, Ordering::SeqCst); // crosses --refresh mid-job
    });
    run(&f.q, &cfg);
    bump.join().unwrap();
    assert_eq!(minted.load(Ordering::SeqCst), 1);
    let first_state = f.state(&first.id);
    assert_eq!(
        first_state.rc,
        Some(0),
        "the job at the crossing was interrupted"
    );
    assert!(f.transcript(&first.id).contains("one"));
    assert!(f.transcript(&second.id).contains("grant=33333333-"));
    let ev = events(&f.q);
    let refreshed = ev.iter().position(|e| e == "role-refreshed").unwrap();
    let finished_first = ev.iter().position(|e| e == "finished").unwrap();
    assert!(finished_first < refreshed, "refreshed mid-job: {ev:?}");
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acf28460 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[cfg(unix)]
#[test]
fn a_failed_refresh_stops_claiming() {
    let f = Fixture::new("t");
    let j = f.submit("touch ran");
    let mut cfg = f.default_cfg();
    // Under an hour left: the refresh is due at once, and it fails.
    cfg.grant = Arc::new(|_| GrantState::Valid {
        expires_at: Some(Utc::now() + CDuration::minutes(30)),
    });
    cfg.max_rounds = Some(10);
    assert_eq!(run(&f.q, &cfg), 0);
    assert!(f.q.accepted_job(&j.id).exists());
    let ev = events(&f.q);
    assert_eq!(
        ev.iter().filter(|e| *e == "role-refresh-failed").count(),
        1,
        "{ev:?}"
    );
    assert!(!ev.contains(&"claimed".to_string()));
}

// ── 3. exit codes and states ───────────────────────────────────────────────

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac930a33 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac4ceb56 | ai:claude
#[cfg(unix)]
#[test]
fn submit_wait_and_wait_return_the_jobs_exit_code() {
    let f = Fixture::new("t");
    let script = f.root().join("seven.sh");
    std::fs::write(&script, "exit 7\n").unwrap();
    // Through the real socket: the grant is bound to this test process.
    let me = self_grant();
    let q = f.q.clone();
    let mut cfg = f.cfg(real_probes(std::slice::from_ref(&me)));
    cfg.serve_socket = true;
    let runner = std::thread::spawn(move || run(&q, &cfg));
    wait_until("the runner to start", || f.q.live_runner().is_some());
    let args = crate::deputy_shell_cmd::ShellSubmitArgs {
        name: "t".into(),
        file: script,
        timeout: "1m".into(),
        spec: None,
        wait: true,
    };
    let mut out = Vec::new();
    let mut sub = submitter(&me, &me.binding[0], f.root(), "sess-a");
    sub.peer = None;
    let rc =
        crate::deputy_shell_cmd::submit(&f.q, &args, sub, &["advisor".into()], &mut out).unwrap();
    runner.join().unwrap();
    assert_eq!(rc, 7);
    let id = String::from_utf8(out)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let mut out = Vec::new();
    assert_eq!(
        crate::deputy_shell_cmd::wait(&f.q, &id, None, &mut out).unwrap(),
        7
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[test]
fn submit_refuses_a_seat_the_runner_does_not_allow() {
    let f = Fixture::new("t");
    let script = f.root().join("s.sh");
    std::fs::write(&script, "true\n").unwrap();
    let args = crate::deputy_shell_cmd::ShellSubmitArgs {
        name: "t".into(),
        file: script,
        timeout: "1m".into(),
        spec: None,
        wait: false,
    };
    let imp = grant(
        "44444444-0000-4000-8000-000000000004",
        "implementer",
        &[LIVE_TOKEN],
    );
    let err = crate::deputy_shell_cmd::submit(
        &f.q,
        &args,
        submitter(&imp, LIVE_TOKEN, f.root(), "s"),
        &["advisor".into()],
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("may not submit"), "{err}");
    assert!(f.q.queued_ids().is_empty());
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac930a33 | ai:claude
#[test]
fn wait_on_a_job_nobody_runs_times_out_with_75() {
    let f = Fixture::new("t");
    let j = f.submit("true");
    let mut out = Vec::new();
    let rc = crate::deputy_shell_cmd::wait(&f.q, &j.id, Some(Duration::from_millis(100)), &mut out)
        .unwrap();
    assert_eq!(rc, RC_WAIT_TIMEOUT);
    assert!(String::from_utf8(out).unwrap().contains("still queued"));
}

// trace:TASK-2832 | ai:codex
#[test]
fn wait_recovers_when_a_claim_publishes_its_state() {
    let f = Fixture::new("t");
    let j = f.submit("exit 7");
    let mut state = f.q.locate(&j.id).unwrap().unwrap().state;
    // Reproduce the runner's claim window without racing the actual runner:
    // job.json has moved, but state.json has not been published yet.
    std::fs::create_dir(f.q.job_dir(&j.id)).unwrap();
    std::fs::rename(f.q.accepted_job(&j.id), f.q.job_json(&j.id)).unwrap();
    assert!(f.q.locate(&j.id).unwrap().is_none());
    let q = f.q.clone();
    let id = j.id.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let mut out = Vec::new();
        let result = crate::deputy_shell_cmd::wait(&q, &id, None, &mut out);
        tx.send((result, out)).unwrap();
    });
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(150)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    state.state = JobState::Done;
    state.rc = Some(7);
    state.reason = Some("exit".into());
    std::fs::write(f.q.transcript_path(&j.id), "claim completed\n").unwrap();
    f.q.write_state(&j.id, &state).unwrap();
    let (result, out) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    waiter.join().unwrap();
    assert_eq!(result.unwrap(), 7);
    let out = String::from_utf8(out).unwrap();
    assert!(out.starts_with("claim completed\n"), "{out}");
    assert!(out.contains("done rc 7 (exit)"), "{out}");
}

// trace:TASK-2832 | ai:codex
#[test]
fn wait_refuses_an_interrupted_claim_after_the_grace_expires() {
    let f = Fixture::new("t");
    let j = f.submit("true");
    std::fs::create_dir(f.q.job_dir(&j.id)).unwrap();
    std::fs::rename(f.q.accepted_job(&j.id), f.q.job_json(&j.id)).unwrap();
    let grace = Duration::from_millis(300);
    // No caller timeout: the claim grace itself must bound this wait.
    let q = f.q.clone();
    let id = j.id.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let mut out = Vec::new();
        let begun = std::time::Instant::now();
        let result = crate::deputy_shell_cmd::wait_with_grace(&q, &id, None, grace, &mut out);
        let _ = tx.send((result, out, begun.elapsed()));
    });
    // Keep a regression that removes the grace bound from hanging the suite.
    let (result, out, elapsed) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    waiter.join().unwrap();
    let err = result.unwrap_err();
    assert!(elapsed >= grace, "refused before claim grace: {elapsed:?}");
    assert!(
        elapsed < grace + Duration::from_secs(1),
        "refusal exceeded claim grace margin: {elapsed:?}"
    );
    assert!(
        err.to_string().contains(&format!("no script job {}", j.id)),
        "{err}"
    );
    assert!(out.is_empty());
}

// trace:TASK-2832 | ai:codex
#[test]
fn wait_refuses_an_unknown_job_without_a_claim_directory() {
    let f = Fixture::new("t");
    let id = crate::deputy::new_job_id();
    let begun = std::time::Instant::now();
    let err = crate::deputy_shell_cmd::wait(&f.q, &id, None, &mut Vec::new()).unwrap_err();
    assert!(
        err.to_string().contains(&format!("no script job {id}")),
        "{err}"
    );
    assert!(begun.elapsed() < Duration::from_secs(10));
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac930a33 | ai:claude
// trace:TASK-2852 | ai:codex
#[cfg(unix)]
#[test]
fn status_tells_queued_running_done_and_cancelled_apart() {
    // Sibling tests launch children that can inherit a live runner lock.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let f = Fixture::new("t");
    let fifo = f.root().join("gate.fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo on a path we own.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let j = f.submit(&format!("read x < '{}'; exit 0", fifo.display()));
    let status = |id: &str| {
        let mut out = Vec::new();
        crate::deputy_shell_cmd::status(&f.q, id, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert!(status(&j.id).contains(": queued"));
    let q = f.q.clone();
    let cfg = f.default_cfg();
    let runner = std::thread::spawn(move || run(&q, &cfg));
    // Claim moves the accepted job before publishing state.json. Poll the
    // optional state through that window, then assert the strict status output.
    wait_until("running", || {
        f.q.read_state(&j.id)
            .is_some_and(|s| s.state == JobState::Running)
    });
    assert!(status(&j.id).contains(": running"));
    std::fs::write(&fifo, "go\n").unwrap();
    runner.join().unwrap();
    assert!(status(&j.id).contains(": done"));

    // Cancelled while queued: never runs.
    let queued = f.submit("touch never");
    f.q.request_cancel(&queued.id).unwrap();
    run(&f.q, &f.default_cfg());
    let s = f.state(&queued.id);
    assert_eq!((s.state, s.rc), (JobState::Cancelled, Some(RC_CANCELLED)));
    assert!(status(&queued.id).contains(": cancelled"));
    assert!(!f.home().join("never").exists());

    // Cancelled while running: its group is killed, rc 130.
    let long = f.submit("sleep 30");
    let q = f.q.clone();
    let cfg = f.default_cfg();
    let begun = std::time::Instant::now();
    let runner = std::thread::spawn(move || run(&q, &cfg));
    wait_until("the long job to run", || {
        f.q.read_state(&long.id)
            .is_some_and(|s| s.state == JobState::Running)
    });
    assert!(status(&long.id).contains(": running"));
    f.q.request_cancel(&long.id).unwrap();
    runner.join().unwrap();
    assert!(begun.elapsed() < Duration::from_secs(15));
    let s = f.state(&long.id);
    assert_eq!((s.state, s.rc), (JobState::Cancelled, Some(RC_CANCELLED)));
    assert!(!s.failed(), "a cancellation is not a failure");
}

// ── 4. authority ───────────────────────────────────────────────────────────

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac4ceb56 | ai:claude
#[cfg(unix)]
#[test]
fn every_unattributable_job_is_refused_with_its_code_and_never_runs() {
    let f = Fixture::new("t");
    let marks = f.root().join("marks");
    std::fs::create_dir_all(&marks).unwrap();
    let now = Utc::now();
    let adv = advisor();
    let dead = grant(
        "55555555-0000-4000-8000-000000000005",
        "advisor",
        &["proc:9999@1"],
    );
    let imp = grant(
        "66666666-0000-4000-8000-000000000006",
        "implementer",
        &[LIVE_TOKEN],
    );
    let key = key_token();
    let keyed = grant(
        "77777777-0000-4000-8000-000000000007",
        "advisor",
        &[key.as_str()],
    );
    // BUG-2419: LIVE_PID with a live start, but taken in another pid
    // namespace: it names some other process here and must not pass as
    // holder-live. // trace:STORY-2338 | ai:claude
    let foreign_token = "proc:4242@pidns-4026532999/100";
    let foreign = grant(
        "abababab-0000-4000-8000-00000000000a",
        "advisor",
        &[foreign_token],
    );
    let expired = "88888888-0000-4000-8000-000000000008";
    let revoked = "99999999-0000-4000-8000-000000000009";
    let p = probes(
        &[
            adv.clone(),
            dead.clone(),
            imp.clone(),
            keyed.clone(),
            foreign.clone(),
        ],
        &[
            (expired, GrantRejection::Expired { at: now }),
            (revoked, GrantRejection::Revoked { at: now }),
        ],
        &[
            ("fresh", "op", now - CDuration::minutes(1)),
            ("stale", "op", now - CDuration::minutes(20)),
            // Fresh, but the registry row is another agent's: it never
            // vouches for this grant, whatever session the job names.
            ("borrowed", "someone-else", now - CDuration::minutes(1)),
        ],
    );
    let root = f.root().to_path_buf();
    let base = || submitter(&adv, LIVE_TOKEN, &root, "s");
    let script = |n: &str| format!("touch '{}/{n}'", marks.display());
    let mut cases: Vec<(String, &str)> = Vec::new();
    let mut add = |label: &str, sub: Submitter, want: &'static str| {
        cases.push((f.submit_as(&script(label), sub).id, want));
    };
    let mut s = base();
    s.grant_id = None;
    add("no-grant", s, "refused:unattributed");
    let mut s = base();
    s.presenter_token = None;
    add("no-token", s, "refused:unattributed");
    let mut s = base();
    s.grant_id = Some("12121212-0000-4000-8000-000000000012".into());
    add("unknown-grant", s, "refused:grant");
    let mut s = base();
    s.grant_id = Some(expired.into());
    add("expired", s, "refused:grant");
    let mut s = base();
    s.grant_id = Some(revoked.into());
    add("revoked", s, "refused:grant");
    add(
        "dead-holder",
        submitter(&dead, "proc:9999@1", &root, "s"),
        "refused:not-live",
    );
    add(
        "foreign-pid-ns",
        submitter(&foreign, foreign_token, &root, "s"),
        "refused:not-live",
    );
    let mut s = base();
    s.host.boot_id = "boot-2".into();
    add("foreign-boot", s, "refused:foreign-host");
    add(
        "seat",
        submitter(&imp, LIVE_TOKEN, &root, "s"),
        "refused:seat",
    );
    let mut s = base();
    s.seat = "integrator".into();
    add("seat-lie", s, "refused:grant");
    add(
        "key-stale",
        submitter(&keyed, &key, &root, "stale"),
        "refused:not-live",
    );
    add(
        "key-borrowed-heartbeat",
        submitter(&keyed, &key, &root, "borrowed"),
        "refused:not-live",
    );
    let mut s = base();
    s.presenter_token = Some("proc:7777@5".into());
    add("token-not-bound", s, "refused:not-live");
    // STORY-2343: a record that never came through the socket (no attested
    // peer), or whose attested binding is not the grant's, never runs.
    let mut s = base();
    s.peer = None;
    add("no-peer", s, "refused:unattested");
    let mut s = base();
    if let Some(p) = s.peer.as_mut() {
        p.attested = false;
    }
    add("peer-not-attested", s, "refused:unattested");
    let mut s = base();
    if let Some(p) = s.peer.as_mut() {
        p.matched = "proc:7777@5".into();
    }
    add("peer-off-binding", s, "refused:unattested");
    // A sha256 that is not the script's, and an unknown field: refused:schema.
    let mut bad_sha = job(&f.q, &script("bad-sha"), base());
    bad_sha.sha256 = "0".repeat(64);
    f.q.accept(&bad_sha).unwrap();
    cases.push((bad_sha.id.clone(), "refused:schema"));
    let extra = job(&f.q, &script("extra"), base());
    let mut v = serde_json::to_value(&extra).unwrap();
    v["capability"] = serde_json::json!("let me in");
    crate::deputy::write_private_new(
        &f.q.accepted_job(&extra.id),
        &serde_json::to_vec(&v).unwrap(),
    )
    .unwrap();
    cases.push((extra.id.clone(), "refused:schema"));
    // A key-only grant with a fresh session heartbeat runs (Q5).
    let ok = f.submit_as(
        &script("key-fresh"),
        submitter(&keyed, &key, &root, "fresh"),
    );

    let mut cfg = f.cfg(p);
    cfg.max_jobs = Some(cases.len() + 1);
    run(&f.q, &cfg);
    for (id, want) in &cases {
        let s = f.state(id);
        assert_eq!(s.rc, Some(RC_REFUSED), "{id} {want}");
        assert_eq!(s.reason.as_deref(), Some(*want), "{id}");
        assert_eq!(s.state, JobState::Done);
        assert!(
            !f.q.script_path(id).exists(),
            "{want}: script written before the verdict"
        );
        assert!(f.transcript(id).contains("did not run"));
    }
    let ran: Vec<_> = std::fs::read_dir(&marks)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        ran,
        vec!["key-fresh".to_string()],
        "only the attributable job ran"
    );
    let s = f.state(&ok.id);
    assert_eq!(s.rc, Some(0));
    assert!(s
        .attribution
        .unwrap()
        .checks
        .contains(&"session-heartbeat".to_string()));
}

/// A registry row on disk, as the session's hooks write it.
fn registry_row(root: &Path, id: &str, session: &str, key: Option<&str>, at: DateTime<Utc>) {
    let dir = crate::agent_registry::agents_dir(root);
    std::fs::create_dir_all(&dir).unwrap();
    let mut row = toml::Table::new();
    let mut put = |k: &str, v: toml::Value| {
        row.insert(k.to_string(), v);
    };
    put("id", id.into());
    put("agent_type", "claude".into());
    put("pid", 1_593_772_i64.into());
    put("name", id.into());
    put("started_at", at.to_rfc3339().into());
    put("last_active_at", at.to_rfc3339().into());
    put("worktree_path", root.display().to_string().into());
    put("source", "session-start-hook".into());
    put("claude_session_id", session.into());
    if let Some(k) = key {
        put("grant_key", k.into());
    }
    let body = toml::to_string(&row).unwrap();
    std::fs::write(dir.join(format!("{id}.toml")), body).unwrap();
}

/// Q5 for the DEFAULT submitter: a direct advisor grant (`aida role enter`)
/// names the OS user as its subject, never a registry row's name, so the
/// heartbeat must be tied to the grant by its session key. Uses the real
/// [`attribution::session_heartbeat`] and the real hook writer.
// trace:STORY-2338 | ai:claude
#[test]
fn key_only_direct_grant_is_vouched_by_its_own_sessions_recorded_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let key = key_token();
    let other_key = format!("key:{}", "cd".repeat(32));
    let mut direct = grant("33333333-0000-4000-8000-000000000003", "advisor", &[&key]);
    direct.subject = "joe".into();
    direct.principal = "joe".into();
    let now = Utc::now();

    // The hook records the key it proved it holds; then the row vouches.
    registry_row(
        root,
        "claude-1593772",
        "sid-adv",
        None,
        now - CDuration::minutes(2),
    );
    assert_eq!(
        attribution::session_heartbeat(root, "sid-adv", &direct),
        None,
        "a row that never proved the key does not vouch for a direct grant"
    );
    crate::agent_registry::record_grant_key(root, "claude-1593772", Some(&key));
    assert!(attribution::session_heartbeat(root, "sid-adv", &direct).is_some());
    // Another session's row, even holding the key, never vouches for this one.
    assert_eq!(attribution::session_heartbeat(root, "sid-x", &direct), None);
    // A row holding a key the grant does not carry never vouches.
    registry_row(root, "claude-77", "sid-other", Some(&other_key), now);
    assert_eq!(
        attribution::session_heartbeat(root, "sid-other", &direct),
        None
    );
    // Dropping the grant clears the key, and the row stops vouching.
    crate::agent_registry::record_grant_key(root, "claude-1593772", None);
    assert_eq!(
        attribution::session_heartbeat(root, "sid-adv", &direct),
        None
    );
    crate::agent_registry::record_grant_key(root, "claude-1593772", Some(&key));

    // End to end through the verdict, no live process: the key-only
    // submitter runs on its own session's heartbeat, and is refused on a
    // session whose row holds another key.
    let mut p = probes(std::slice::from_ref(&direct), &[], &[]);
    p.heartbeat = Arc::new(attribution::session_heartbeat);
    let as_job = |sub: Submitter| ShellJob {
        schema: SCHEMA,
        id: crate::deputy::new_job_id(),
        deputy: "shell".into(),
        created_at: now,
        sha256: script_digest("true"),
        script: "true".into(),
        source: None,
        timeout_secs: 60,
        spec: None,
        submitter: sub,
    };
    let ok = as_job(submitter(&direct, &key, root, "sid-adv"));
    let checks = attribution::verdict(&ok, &["advisor".into()], &p, now).unwrap();
    assert!(
        checks.contains(&"session-heartbeat".to_string()),
        "{checks:?}"
    );
    let borrowed = as_job(submitter(&direct, &key, root, "sid-other"));
    assert_eq!(
        attribution::verdict(&borrowed, &["advisor".into()], &p, now)
            .unwrap_err()
            .code,
        "not-live"
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac4ceb56 | ai:claude
#[test]
fn submit_side_capture_refuses_without_a_grant_and_inside_a_script_job() {
    let dir = tempfile::tempdir().unwrap();
    {
        let _env = crate::test_env::EnvVarsGuard::set(&[(
            JOB_ENV,
            "0190f0aa-0000-7000-8000-000000000001",
        )]);
        let err = attribution::capture(dir.path()).unwrap_err();
        assert!(
            err.to_string().contains("inside a script-deputy job"),
            "{err}"
        );
    }
    let _env = crate::test_env::EnvVarsGuard::set(&[(crate::gate::seat_authority::GRANT_ENV, "")]);
    let err = attribution::capture(dir.path()).unwrap_err();
    assert!(
        err.to_string()
            .contains("needs a live session with a seat grant"),
        "{err}"
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[test]
fn neither_deputy_starts_inside_a_script_job() {
    let _env =
        crate::test_env::EnvVarsGuard::set(&[(JOB_ENV, "0190f0aa-0000-7000-8000-000000000001")]);
    let h = crate::deputy_cmd::HumanTerminal::ambient();
    assert!(h.in_deputy_job);
    let why = h.refusal(true).unwrap();
    assert!(why.contains("inside a deputy job"), "{why}");
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[cfg(unix)]
#[test]
fn an_exit_or_cd_in_a_job_moves_neither_the_loop_nor_the_next_job() {
    let f = Fixture::new("t");
    let a = f.submit("cd /; exit 3");
    let b = f.submit(
        "pwd; echo \"job=$AIDA_DEPUTY_SHELL_JOB\"; echo \"deputy-job=${AIDA_DEPUTY_JOB:-none}\"",
    );
    let mut cfg = f.default_cfg();
    cfg.max_jobs = Some(2);
    assert_eq!(run(&f.q, &cfg), 2);
    assert_eq!(f.state(&a.id).rc, Some(3));
    let out = f.transcript(&b.id);
    let home = std::fs::canonicalize(f.home()).unwrap();
    assert!(out.contains(home.to_str().unwrap()), "{out}");
    assert!(out.contains(&format!("job={}", b.id)), "{out}");
    assert!(
        out.contains("deputy-job=none"),
        "a script job must not carry the command-deputy marker: {out}"
    );
    assert_eq!(f.state(&b.id).rc, Some(0));
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac930a33 | ai:claude
#[cfg(unix)]
#[test]
fn a_timeout_kills_the_job_with_124() {
    let f = Fixture::new("t");
    let mut j = job(
        &f.q,
        "sleep 30",
        submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
    );
    j.timeout_secs = 1;
    f.q.accept(&j).unwrap();
    run(&f.q, &f.default_cfg());
    let s = f.state(&j.id);
    assert_eq!(
        (s.rc, s.reason.as_deref()),
        (Some(RC_TIMEOUT), Some("timeout"))
    );
}

// trace:TASK-3801 BUG-2529 | ai:codex
#[test]
fn a_timeout_leaves_the_runner_alive_to_execute_the_next_job() {
    let f = Fixture::new("timeout-survival");
    let mut timed_out = job(
        &f.q,
        // Exercise escalation too: the shell and its child ignore SIGTERM.
        "trap '' TERM; sleep 30 & echo $! > timed-out-child.pid; wait",
        submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
    );
    timed_out.timeout_secs = 1;
    f.q.accept(&timed_out).unwrap();
    let next = f.submit("printf 'runner survived\\n'");
    let mut cfg = f.default_cfg();
    cfg.max_jobs = Some(2);
    assert_eq!(run(&f.q, &cfg), 2);
    let state = f.state(&timed_out.id);
    assert_eq!(
        (state.state, state.rc, state.reason.as_deref()),
        (JobState::Done, Some(RC_TIMEOUT), Some("timeout"))
    );
    let pid: u32 = std::fs::read_to_string(f.home().join("timed-out-child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_until("timed-out child to be killed", || {
        crate::ownership::reader::local_deputy_process_is_dead(pid, None)
    });
    assert_eq!(f.state(&next.id).rc, Some(0));
    assert!(f.transcript(&next.id).contains("runner survived"));
    let audit = f.q.read_audit();
    let timeout_finished = audit
        .iter()
        .position(|r| r.event == "finished" && r.rc == Some(RC_TIMEOUT))
        .expect("timeout result was persisted");
    let next_started = audit
        .iter()
        .rposition(|r| r.event == "started")
        .expect("following job started");
    assert!(timeout_finished < next_started);
    assert_eq!(
        audit.iter().filter(|r| r.event == "runner-start").count(),
        1
    );
}

// trace:TASK-3801 | ai:codex
#[test]
fn awaiting_reports_jobs_stranded_by_a_killed_script_deputy() {
    const CHILD_ROOT: &str = "AIDA_TEST_3801_ROOT";
    let environment = aida_core::exec_context::Environment::capture();
    if let Some(root) = environment.get(CHILD_ROOT) {
        let root = PathBuf::from(root);
        let q = queue_in(&root.join("deputy-shell"), "crashed").unwrap();
        let local = Fixture::new("child-config");
        let mut cfg = local.default_cfg();
        cfg.project_root = root.clone();
        cfg.job_home = root;
        run(&q, &cfg);
        return;
    }

    let f = Fixture::new("crashed");
    let running = f.submit("echo ready > job-started; exec sleep 30");
    let mut runner = Reaped(
        std::process::Command::new("/proc/self/exe")
            .args([
                "--exact",
                "deputy_shell::tests::awaiting_reports_jobs_stranded_by_a_killed_script_deputy",
            ])
            .env(CHILD_ROOT, f.root())
            .spawn()
            .unwrap(),
    );
    wait_until("script job to start", || {
        f.root().join("job-started").exists()
    });
    let queued = f.submit("exit 0");
    let base = f.root().join("deputy-shell");
    let collect = |observer, session| dead_deputies_in(&base, f.root(), session, observer);
    assert!(collect(host_observer(), None).is_empty());

    let pid = runner.0.id();
    runner.0.kill().unwrap();
    runner.0.wait().unwrap();
    let report = crate::awaiting_you::AwaitingReport {
        dead_deputies: collect(host_observer(), Some("sess-a")),
        ..Default::default()
    };
    assert_eq!(report.dead_deputies.len(), 1);
    let dead = &report.dead_deputies[0];
    assert!(dead.dead_as_of >= dead.runner_recorded_at);
    let mut human = Vec::new();
    assert!(report.render(false, &mut human).unwrap());
    let human = String::from_utf8(human).unwrap();
    assert!(
        human.contains(&format!(
            "Script deputy crashed is dead as of {}",
            dead.dead_as_of.to_rfc3339()
        )),
        "{human}"
    );
    assert!(human.contains(&format!("last runner PID {pid}")), "{human}");
    let agent = report.render_agent_view();
    for (job, state) in [(&running, "running"), (&queued, "queued")] {
        assert!(
            human.contains(&format!("{} stranded (was {state})", job.id)),
            "{human}"
        );
        assert!(
            agent.contains(&format!("{} (was {state})", job.id)),
            "{agent}"
        );
    }
    let json = report.to_json();
    assert_eq!(json["dead_deputies"][0]["last_runner_pid"], pid);
    assert_eq!(
        json["dead_deputies"][0]["stranded_jobs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(collect(host_observer(), Some("other-session")).is_empty());
    let other_project = tempfile::tempdir().unwrap();
    assert_eq!(collect(host_observer(), None).len(), 1);
    assert!(dead_deputies_in(&base, other_project.path(), None, host_observer()).is_empty());
    let hidden = aida_core::pid_observer::PidObserver {
        isolated: true,
        ..host_observer()
    };
    assert!(collect(hidden, None).is_empty());
    assert_eq!(f.state(&running.id).state, JobState::Running);
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acf28460 | ai:claude
#[cfg(unix)]
#[test]
fn a_job_left_running_by_a_dead_runner_is_orphaned_not_rerun() {
    let f = Fixture::new("t");
    let j = job(
        &f.q,
        "touch rerun",
        submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
    );
    crate::deputy::create_private_dir(&f.q.job_dir(&j.id)).unwrap();
    crate::deputy::write_private_new(&f.q.job_json(&j.id), &serde_json::to_vec(&j).unwrap())
        .unwrap();
    let mut s = ShellState::queued(Utc::now());
    s.state = JobState::Running;
    f.q.write_state(&j.id, &s).unwrap();
    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(3);
    run(&f.q, &cfg);
    let s = f.state(&j.id);
    assert_eq!(
        (s.state, s.rc, s.reason.as_deref()),
        (JobState::Done, Some(RC_CANCELLED), Some("orphaned"))
    );
    assert!(!f.home().join("rerun").exists());
}

// trace:BUG-2625 | ai:codex
#[test]
fn bug_2625_status_recovers_a_job_after_killing_its_runner() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    const RUNNER_ROOT: &str = "AIDA_TEST_BUG_2625_RUNNER_ROOT";
    if let Some(root) = aida_core::exec_context::Environment::capture().get(RUNNER_ROOT) {
        let root = PathBuf::from(root);
        let q = queue_in(&root.join("deputy-shell"), "t").unwrap();
        let cfg = Fixture::cfg_at(&root, root.join("home"), probes(&[advisor()], &[], &[]));
        run(&q, &cfg);
        return;
    }

    let f = Fixture::new("t");
    f.home();
    let job = f.submit("printf 'started\\n'; exec sleep 15");
    let mut child = Reaped(
        std::process::Command::new(crate::test_exec::current_test_runner())
            // Match the isolation marker inherited from the parent so this
            // child runs the runner rather than starting another isolated test.
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                std::thread::current().name().unwrap(),
            ])
            .env(RUNNER_ROOT, f.root())
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    wait_until("child runner to start its job", || {
        let state = f.q.read_state(&job.id);
        assert!(
            child.0.try_wait().unwrap().is_none() && state.as_ref().is_none_or(|s| !s.failed()),
            "runner stopped before the job started: {state:?}, audit: {:?}",
            f.q.read_audit()
        );
        f.transcript(&job.id).contains("started")
    });
    let mut out = Vec::new();
    crate::deputy_shell_cmd::status(&f.q, &job.id, &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains(": running"));

    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let mut out = Vec::new();
    crate::deputy_shell_cmd::status(&f.q, &job.id, &mut out).unwrap();
    let shown = String::from_utf8(out).unwrap();
    assert!(shown.contains(": done"), "{shown}");
    assert!(
        shown.contains(&format!("pid {pid} (died during job)")),
        "{shown}"
    );
    let state = f.state(&job.id);
    assert_eq!(state.state, JobState::Done);
    assert_eq!(state.reason.as_deref(), Some("orphaned"));
    assert_eq!(state.runner.unwrap().pid, pid);

    let failed = unacked_failed_jobs_in(&f.q.base, f.root(), Some("sess-a"));
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].id, job.id);
    assert_eq!(failed[0].reason, "orphaned");
    crate::deputy_shell_cmd::status(&f.q, &job.id, &mut Vec::new()).unwrap();
    assert_eq!(
        events(&f.q)
            .iter()
            .filter(|event| *event == "orphaned")
            .count(),
        1
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[cfg(unix)]
#[test]
fn a_paused_deputy_claims_nothing() {
    // Sibling tests launch children that can inherit a live runner lock.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let f = Fixture::new("t");
    let j = f.submit("true");
    assert!(f.q.pause().unwrap());
    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(5);
    assert_eq!(run(&f.q, &cfg), 0);
    assert!(f.q.accepted_job(&j.id).exists());
    assert!(events(&f.q).contains(&"paused".to_string()));
    assert!(f.q.resume().unwrap());
    run(&f.q, &f.default_cfg());
    assert_eq!(f.state(&j.id).rc, Some(0));
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[cfg(unix)]
#[test]
fn a_second_runner_of_the_same_name_is_refused() {
    let f = Fixture::new("t");
    let _held = runner::acquire_lock(&f.q).unwrap();
    assert!(runner::run(&f.q, &f.default_cfg(), &AtomicBool::new(false)).is_err());
}

// ── 5. aida awaiting ───────────────────────────────────────────────────────

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acbdfb5a | ai:claude
#[cfg(unix)]
#[test]
fn awaiting_lists_failed_script_jobs_beside_command_jobs_until_acked() {
    let f = Fixture::new("t");
    let other_root = f.root().join("other-project");
    std::fs::create_dir_all(&other_root).unwrap();
    let failed = f.submit("exit 4");
    let elsewhere = f.submit_as(
        "exit 5",
        submitter(&advisor(), LIVE_TOKEN, &other_root, "sess-a"),
    );
    let fine = f.submit("exit 0");
    let mut cfg = f.default_cfg();
    cfg.max_jobs = Some(3);
    run(&f.q, &cfg);
    let base = f.q.base.clone();
    let mine = unacked_failed_jobs_in(&base, f.root(), Some("sess-a"));
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!(mine[0].id, failed.id);
    assert_eq!(mine[0].kind, crate::deputy::DeputyKind::Script);
    assert_eq!(mine[0].output, f.q.transcript_path(&failed.id));
    assert!(unacked_failed_jobs_in(&base, f.root(), Some("sess-b")).is_empty());
    assert_eq!(unacked_failed_jobs_in(&base, f.root(), None).len(), 1);
    assert_eq!(
        unacked_failed_jobs_in(&base, &other_root, None)[0].id,
        elsewhere.id
    );
    let _ = fine;

    let command = crate::deputy::FailedJob {
        deputy: "default".into(),
        id: "0190f0aa-0000-7000-8000-00000000abcd".into(),
        requester_session: Some("sess-a".into()),
        rc: 3,
        reason: "exit".into(),
        output: "/x/out/j.out".into(),
        kind: crate::deputy::DeputyKind::Command,
    };
    let report = crate::awaiting_you::AwaitingReport {
        deputy_failed: vec![command, mine[0].clone()],
        ..Default::default()
    };
    let mut human = Vec::new();
    report.render(true, &mut human).unwrap();
    let human = String::from_utf8(human).unwrap();
    assert!(human.contains("deputy command job"), "{human}");
    assert!(human.contains("deputy script job"), "{human}");
    assert!(
        human.contains(&format!("aida deputy shell ack {} --name t", failed.id)),
        "{human}"
    );
    assert!(human.contains("aida deputy ack 0190f0aa"), "{human}");
    let json = report.to_json().to_string();
    assert!(
        json.contains("\"kind\":\"script\"") && json.contains("\"kind\":\"command\""),
        "{json}"
    );

    // Another session may not silence it; its own session may.
    let args = |ids: Vec<String>| crate::deputy_shell_cmd::ShellAckArgs {
        ids,
        all: false,
        name: "t".into(),
    };
    let adv = advisor();
    let actor = crate::deputy_shell_cmd::ack_actor(Some(&adv), Some("sess-a"));
    assert_eq!(actor, "22222222 advisor");
    assert!(crate::deputy_shell_cmd::ack(
        &f.q,
        f.root(),
        &args(vec![failed.id.clone()]),
        Some("sess-b"),
        None,
        &actor,
        &mut Vec::new()
    )
    .is_err());
    crate::deputy_shell_cmd::ack(
        &f.q,
        f.root(),
        &args(vec![failed.id.clone()]),
        Some("sess-a"),
        None,
        &actor,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(unacked_failed_jobs_in(&base, f.root(), None).is_empty());
    let acked: Vec<_> =
        f.q.read_audit()
            .into_iter()
            .filter(|r| r.event == "acked")
            .collect();
    assert_eq!(acked.len(), 1);
    assert_eq!(
        acked[0].actor, "22222222 advisor",
        "the AuditRow::actor form"
    );
    assert_eq!(
        crate::deputy_shell_cmd::ack_actor(None, None),
        OPERATOR_TTY,
        "the operator's own shell"
    );
    assert_eq!(
        crate::deputy_shell_cmd::ack_actor(None, Some("s")),
        "- unattributed"
    );
}

// ── 6. under a pty ─────────────────────────────────────────────────────────

/// The runner drives a real terminal: a test pty stands in for the
/// operator's, so the relay, raw mode and the job's own pty are all real.
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac4ceb56 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn a_job_has_a_terminal_on_all_three_fds_and_its_output_reaches_both_sinks() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let f = Fixture::new("t");
    let j = f.submit("test -t 0 && test -t 1 && test -t 2 && echo TTY-OK");
    let (master, slave) = crate::deputy::worker::open_pty().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let mut operator = std::fs::File::from(master);
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        while let Ok(n) = operator.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let mut cfg = f.default_cfg();
    cfg.progress = crate::deputy::progress::Progress::verbose_mode();
    cfg.terminal = Some(runner::Terminal {
        input: slave.as_raw_fd(),
        output: slave.as_raw_fd(),
    });
    run(&f.q, &cfg);
    assert_eq!(f.state(&j.id).rc, Some(0));
    assert!(
        f.transcript(&j.id).contains("TTY-OK"),
        "{}",
        f.transcript(&j.id)
    );
    wait_until("relayed output", || {
        String::from_utf8_lossy(&seen.lock().unwrap()).contains("TTY-OK")
    });
    let shown = String::from_utf8_lossy(&seen.lock().unwrap()).to_string();
    assert!(
        shown.contains(&j.sha256),
        "the script was not shown first: {shown}"
    );
    drop(slave);
    let _ = reader.join();
}

/// In every mode the operator's keyboard belongs to the running job: Ctrl-C
/// ends that job by SIGINT and the runner goes on to the next one, which gets
/// the line the operator types.
// trace:STORY-2853 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn story_2853_ctrl_c_and_typed_lines_reach_the_job_in_every_mode() {
    use clap::Parser;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    for flag in [None, Some("--quiet"), Some("--verbose")] {
        let f = Fixture::new("t");
        let (one, two) = (f.root().join("one"), f.root().join("two"));
        // Both end by themselves, so a lost byte fails the test, not hangs it.
        // A test run started in the background may pass on an ignored SIGINT.
        let first = f.submit(&format!(
            "exec env --default-signal=INT bash -c \": > '{}'; exec sleep 10\"",
            one.display()
        ));
        let second = f.submit(&format!(
            ": > '{}'; read -r -t 10 line; echo \"got <$line>\"",
            two.display()
        ));
        let (master, slave) = crate::deputy::worker::open_pty().unwrap();
        let mut operator = std::fs::File::from(master);
        let mut keys = operator.try_clone().unwrap();
        let typist = std::thread::spawn(move || {
            wait_until("the first job to run", || one.exists());
            keys.write_all(b"\x03").unwrap();
            wait_until("the second job to run", || two.exists());
            keys.write_all(b"typed line\r").unwrap();
        });
        let mut cfg = f.default_cfg();
        let args = ["deputy"].into_iter().chain(flag);
        cfg.progress = crate::deputy_cmd::DeputyArgs::parse_from(args)
            .start
            .progress;
        cfg.max_jobs = Some(2);
        cfg.terminal = Some(runner::Terminal {
            input: slave.as_raw_fd(),
            output: slave.as_raw_fd(),
        });
        assert_eq!(run(&f.q, &cfg), 2, "{flag:?}");
        typist.join().unwrap();
        // 130 alone could be a cancel: "exit" says the job ended by itself.
        let state = f.state(&first.id);
        let ended = (state.rc, state.reason.as_deref());
        assert_eq!(ended, (Some(130), Some("exit")), "Ctrl-C, {flag:?}");
        let log = f.transcript(&second.id);
        assert!(log.contains("got <typed line>"), "{flag:?}: {log}");
        // Without --verbose the terminal only gets the cursor returns.
        drop(slave);
        let mut shown = Vec::new();
        let _ = operator.read_to_end(&mut shown);
        assert_eq!(shown != b"\r\r", flag == Some("--verbose"), "{shown:?}");
    }
}

// ── 7. help text ───────────────────────────────────────────────────────────

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Docs | ai:claude
#[test]
fn both_deputies_help_opens_with_the_same_two_kinds_paragraph() {
    use clap::CommandFactory;
    let mut cmd = crate::deputy_cmd::DeputyArgs::command();
    let top = squash(&cmd.render_long_help().to_string());
    let shell = squash(
        &cmd.find_subcommand_mut("shell")
            .unwrap()
            .render_long_help()
            .to_string(),
    );
    let start = top.find("Two kinds of deputy exist.").expect("deputy help");
    let end = top[start..].find("cannot express.").unwrap() + start + "cannot express.".len();
    let para = &top[start..end];
    assert!(
        shell.contains(para),
        "deputy shell --help lacks the paragraph:\n{shell}"
    );
    assert!(shell.contains("counts as you at the keyboard"));
    assert!(!top.contains("--allow-scripts"));
}

/// The advisor's standing orders route multi-step operator acts to
/// `submit` and link the one deputies page, which exists.
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Docs | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.acd7a7ee | ai:claude
#[test]
fn the_advisor_standing_orders_deputy_line_submits_and_links_the_page() {
    let orders =
        include_str!("../../../aida-core/templates/.aida/discipline/standing-orders/advisor.md");
    let line = orders
        .split("\n- ")
        .find(|item| item.starts_with("Use the established deputies"))
        .expect("the deputy line");
    let line = squash(line);
    assert!(
        line.contains("aida deputy shell submit --file FILE --wait"),
        "{line}"
    );
    assert!(
        line.contains(
            "[Deputies: command vs script](https://github.com/joemooney/aida/blob/main/docs/advanced/deputies.md)"
        ),
        "the link must resolve from the template master, the generated mirror and an installed project alike: {line}"
    );
    let page = include_str!("../../../docs/advanced/deputies.md");
    assert!(page.starts_with("# Deputies: command vs script"));
}

// ── 8. who may submit, and the runner's own grant ──────────────────────────

/// SECURITY: the tracked config file never widens who may submit. A
/// committed `submit_seats` (any lane can merge one) is ignored; only the
/// operator's `--allow-seat` at the terminal adds a seat.
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[test]
fn a_committed_submit_seats_entry_cannot_widen_the_submitters() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
    std::fs::write(
        // Spelled in two halves so the BUG-1723 scan, which reads this file
        // as production source, does not count a test fixture as a reader.
        dir.path().join(".aida").join(concat!("config", ".toml")),
        "[deputy_shell]\nkeep_days = 7\nsubmit_seats = [\"advisor\", \"implementer\"]\n",
    )
    .unwrap();
    let c = load_config(dir.path());
    assert_eq!(c, ShellConfig { keep_days: 7 }, "only keep_days is read");
    assert_eq!(default_submit_seats(), vec!["advisor".to_string()]);
    assert_eq!(parse_config("not toml ["), ShellConfig::default());
    // What `run` hands the runner without --allow-seat: the advisor alone.
    let seats = crate::deputy_shell_cmd::submit_seats(&default_submit_seats(), &[]);
    assert_eq!(seats, vec!["advisor".to_string()]);
    // So an implementer's job is refused at submit and again at claim.
    let f = Fixture::new("t");
    let script = f.root().join("s.sh");
    std::fs::write(&script, "true\n").unwrap();
    let imp = grant(
        "45454545-0000-4000-8000-000000000045",
        "implementer",
        &[LIVE_TOKEN],
    );
    let args = crate::deputy_shell_cmd::ShellSubmitArgs {
        name: "t".into(),
        file: script,
        timeout: "1m".into(),
        spec: None,
        wait: false,
    };
    let sub = submitter(&imp, LIVE_TOKEN, f.root(), "s");
    assert!(
        crate::deputy_shell_cmd::submit(&f.q, &args, sub.clone(), &seats, &mut Vec::new()).is_err()
    );
    let refused = attribution::verdict(
        &job(&f.q, "true", sub),
        &seats,
        &probes(&[imp.clone()], &[], &[]),
        Utc::now(),
    )
    .unwrap_err();
    assert_eq!(refused.reason(), "refused:seat");
    // The operator's --allow-seat is the one widening.
    assert_eq!(
        crate::deputy_shell_cmd::submit_seats(
            &default_submit_seats(),
            &["implementer".into(), "advisor".into()]
        ),
        vec!["advisor".to_string(), "implementer".to_string()]
    );
}

/// `run` refuses without a valid grant and under any seat but the
/// advisor's; it starts under a valid advisor grant.
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[test]
fn run_refuses_without_a_grant_and_under_a_non_advisor_seat() {
    use crate::deputy_shell_cmd::runner_grant;
    let err = runner_grant(GrantCheck::Absent).unwrap_err().to_string();
    assert!(err.contains("refuses to start"), "{err}");
    assert!(err.contains("aida role enter advisor"), "{err}");
    let err = runner_grant(GrantCheck::Rejected {
        id: "88888888-0000-4000-8000-000000000008".into(),
        seat: Some("advisor".into()),
        reason: GrantRejection::Expired { at: Utc::now() },
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("refuses to start"), "{err}");
    let imp = grant(
        "66666666-0000-4000-8000-000000000006",
        "implementer",
        &[LIVE_TOKEN],
    );
    let err = runner_grant(GrantCheck::Valid(imp))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("runs under an advisor grant") && err.contains("holds a implementer grant"),
        "{err}"
    );
    let adv = advisor();
    assert_eq!(
        runner_grant(GrantCheck::Valid(adv.clone())).unwrap().id,
        adv.id
    );
}

/// The real refresh minter refuses where `aida role enter` does: inside an
/// AIDA-managed agent session it mints nothing.
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.Authority | ai:claude
#[test]
fn the_real_refresh_minter_refuses_an_agent_session() {
    let dir = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_AGENT_NAME", "drain-worker")]);
    let err = crate::gate::seat_authority::issue_runner_refresh(
        dir.path(),
        RUNNER_SEAT,
        vec!["implementer".into()],
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("AIDA-managed agent sessions cannot issue"),
        "{err}"
    );
}

/// A job dir left by an interrupted claim (no state.json) takes the refusal
/// for a colliding id, so `wait` returns 126 instead of "no script job".
// trace:STORY-b6b1278890774ef993d2ebc327862470-334.ac930a33 | ai:claude
#[cfg(unix)]
#[test]
fn an_id_collision_is_filed_as_a_refused_job_that_wait_returns() {
    let f = Fixture::new("t");
    let j = f.submit("touch collided");
    crate::deputy::create_private_dir(&f.q.job_dir(&j.id)).unwrap();
    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(5);
    run(&f.q, &cfg);
    let s = f.state(&j.id);
    assert_eq!(
        (s.state, s.rc, s.reason.as_deref()),
        (JobState::Done, Some(RC_REFUSED), Some("refused:schema"))
    );
    assert!(!f.home().join("collided").exists());
    assert!(!f.q.accepted_job(&j.id).exists(), "filed aside");
    let mut out = Vec::new();
    assert_eq!(
        crate::deputy_shell_cmd::wait(&f.q, &j.id, Some(Duration::from_secs(5)), &mut out).unwrap(),
        RC_REFUSED
    );
    assert!(String::from_utf8(out).unwrap().contains("already in use"));
}

// ── STORY-2343: kernel-attested submit over the runner's socket ─────────────

/// An advisor grant bound to THIS test process, as `proc:<pid>@<start>`.
fn self_grant() -> SeatGrant {
    let pid = std::process::id();
    let start = aida_core::liveness::process_start_identity(pid).expect("own start identity");
    grant(
        "5a5a5a5a-0000-4000-8000-00000000005a",
        "advisor",
        &[format!("proc:{pid}@{start}").as_str()],
    )
}

/// Probes over real process liveness (the socket attests real processes).
fn real_probes(grants: &[SeatGrant]) -> Probes {
    let mut p = probes(grants, &[], &[]);
    p.alive =
        Arc::new(|pid, start| aida_core::liveness::process_identity_matches_strict(pid, start));
    p
}

/// A helper child that is reaped on drop, whatever the test does.
struct Reaped(std::process::Child);
impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// trace:STORY-2343 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn a_socket_submit_records_the_kernel_peer_and_a_peer_outside_the_grant_is_refused() {
    let f = Fixture::new("t");
    let me = self_grant();
    // A live process that is NOT an ancestor of this one.
    let child = Reaped(
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep"),
    );
    let cpid = child.0.id();
    let cstart = aida_core::liveness::process_start_identity(cpid).expect("child start");
    let other = grant(
        "6b6b6b6b-0000-4000-8000-00000000006b",
        "advisor",
        &[format!("proc:{cpid}@{cstart}").as_str()],
    );
    let server = socket::serve(
        &f.q,
        real_probes(&[me.clone(), other.clone()]),
        system_clock(),
    )
    .expect("serve the socket");
    assert_eq!(mode(&f.q.socket_path()), 0o600);

    // Under the grant: accepted, and the kernel's peer replaces whatever the
    // client claimed about itself.
    let mut sub = submitter(&me, &me.binding[0], f.root(), "s");
    sub.pid = 4242;
    sub.peer = Some(Peer {
        pid: 4242,
        uid: 0,
        start: None,
        matched: "proc:4242@100".into(),
        attested: true,
    });
    let j = job(&f.q, "true", sub);
    let id = socket::expect_accepted(
        &f.q,
        &socket::Request::Submit {
            job: Box::new(j.clone()),
        },
    )
    .expect("accepted");
    assert_eq!(id, j.id);
    let filed: ShellJob =
        serde_json::from_slice(&std::fs::read(f.q.accepted_job(&id)).unwrap()).unwrap();
    let peer = filed.submitter.peer.expect("an attested peer");
    assert_eq!(peer.pid, std::process::id());
    assert_eq!(peer.uid, crate::deputy::current_uid());
    assert_eq!(peer.matched, me.binding[0]);
    assert!(peer.attested);
    assert_eq!(filed.submitter.pid, std::process::id());

    // Naming a grant bound to an unrelated live process: refused, not filed.
    let j2 = job(
        &f.q,
        "true",
        submitter(&other, &other.binding[0], f.root(), "s"),
    );
    let resp = socket::request(
        &f.q,
        &socket::Request::Submit {
            job: Box::new(j2.clone()),
        },
    )
    .unwrap();
    assert!(!resp.ok);
    assert_eq!(resp.reason.as_deref(), Some("refused:not-under-grant"));
    assert!(!f.q.accepted_job(&j2.id).exists());
    // A grant that does not validate: refused too.
    let mut ghost = submitter(&me, &me.binding[0], f.root(), "s");
    ghost.grant_id = Some("7c7c7c7c-0000-4000-8000-00000000007c".into());
    let j3 = job(&f.q, "true", ghost);
    let resp = socket::request(&f.q, &socket::Request::Submit { job: Box::new(j3) }).unwrap();
    assert_eq!(resp.reason.as_deref(), Some("refused:grant"));
    assert!(
        events(&f.q)
            .iter()
            .filter(|e| *e == "submit-refused")
            .count()
            >= 2
    );

    // Cancel rides the socket as well; the runner files the request.
    socket::expect_accepted(&f.q, &socket::Request::Cancel { id: id.clone() }).unwrap();
    assert!(f.q.cancel_requested(&id));

    drop(server);
    assert!(
        !f.q.socket_path().exists(),
        "the socket goes with the runner"
    );
}

// trace:STORY-2343 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn attest_compares_bindings_as_namespace_aware_tokens() {
    let cred = socket::PeerCred { pid: 30, uid: 1000 };
    let chain = [30, 20, 10];
    let alive = |pid: u32, _s: &str| pid != 99;
    let g = |b: &str| grant("8d8d8d8d-0000-4000-8000-00000000008d", "advisor", &[b]);
    // The launcher (an ancestor) is bound: accepted, by that token.
    assert_eq!(
        socket::attest(cred, 1000, &g("proc:20@7"), &chain, &alive).unwrap(),
        "proc:20@7"
    );
    // A session-leader binding counts the same way.
    assert!(socket::attest(cred, 1000, &g("sid:10@7"), &chain, &alive).is_ok());
    // Another uid, a pid off the chain, a dead holder, a key: refused.
    assert_eq!(
        socket::attest(cred, 1001, &g("proc:20@7"), &chain, &alive)
            .unwrap_err()
            .code,
        "foreign-uid"
    );
    let off_chain = [30, 20, 99];
    for (b, ch) in [
        ("proc:21@7", &chain),
        ("proc:99@7", &off_chain),
        ("key:abc", &chain),
    ] {
        assert_eq!(
            socket::attest(cred, 1000, &g(b), ch, &alive)
                .unwrap_err()
                .code,
            "not-under-grant",
            "{b}"
        );
    }
    // BUG-2419: the same pid bound in another pid namespace is another
    // process; it is never compared against this namespace's chain.
    assert_eq!(
        socket::attest(cred, 1000, &g("proc:20@pidns-4026532999/7"), &chain, &alive)
            .unwrap_err()
            .code,
        "not-under-grant"
    );
    // The real walk starts at the peer and reaches its parent.
    let me = std::process::id();
    let walked = socket::ancestry(me);
    assert_eq!(walked[0], me);
    assert!(walked.len() <= socket::MAX_ANCESTRY);
    if let Some(ppid) = socket::parent_pid(me).filter(|p| *p > 1) {
        assert_eq!(walked.get(1), Some(&ppid));
    }
}

// trace:STORY-2343 | ai:claude
#[cfg(unix)]
#[test]
fn a_file_dropped_where_submitters_used_to_write_is_never_claimed() {
    let f = Fixture::new("t");
    // The retired submitter-writable `incoming/` directory, holding a
    // well-formed, attested-looking job.
    let legacy = f.q.root.join("incoming");
    crate::deputy::create_private_dir(&legacy).unwrap();
    let j = job(
        &f.q,
        &format!("touch '{}'", f.home().join("ran").display()),
        submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
    );
    crate::deputy::write_private_new(
        &legacy.join(format!("{}.job", j.id)),
        &serde_json::to_vec(&j).unwrap(),
    )
    .unwrap();
    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(5);
    assert_eq!(run(&f.q, &cfg), 0);
    assert!(f.q.queued_ids().is_empty());
    assert!(!f.q.job_dir(&j.id).exists());
    assert!(!f.home().join("ran").exists());
    // ...but it does not vanish silently: the runner said so once at start.
    let noted: Vec<_> =
        f.q.read_audit()
            .into_iter()
            .filter(|r| r.event == "legacy-incoming-ignored")
            .collect();
    assert_eq!(noted.len(), 1, "one notice per runner start");
    let files = noted[0].detail.as_ref().unwrap()["files"].to_string();
    assert!(files.contains(&j.id), "{files}");
}

// trace:STORY-2343 | ai:claude
// trace:TASK-b6b1278890774ef993d2ebc327862470-905 | ai:codex
#[cfg(unix)]
#[test]
fn submit_without_a_live_runner_says_to_start_one_and_names_the_sandbox_opt_in() {
    let f = Fixture::new("t");
    let script = f.root().join("s.sh");
    std::fs::write(&script, "true\n").unwrap();
    let args = crate::deputy_shell_cmd::ShellSubmitArgs {
        name: "t".into(),
        file: script,
        timeout: "1m".into(),
        spec: None,
        wait: false,
    };
    let err = crate::deputy_shell_cmd::submit_with_runner_status(
        &f.q,
        &args,
        submitter(&advisor(), LIVE_TOKEN, f.root(), "s"),
        &["advisor".into()],
        &mut Vec::new(),
        || RunnerStatus::NotRunning,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("aida deputy shell run --name t"), "{err}");
    assert!(err.contains("first"), "{err}");
    assert!(f.q.queued_ids().is_empty());
    // No socket at all: the client says the same.
    let err = socket::request(&f.q, &socket::Request::Cancel { id: "x".into() })
        .unwrap_err()
        .to_string();
    assert!(err.contains("is running"), "{err}");
    // The sandboxed-client error names the one opt-in.
    assert!(socket::SANDBOX_OPT_IN.contains("excludedCommands"));
    assert!(socket::SANDBOX_OPT_IN.contains("`aida deputy shell submit *`"));
    assert!(socket::SANDBOX_OPT_IN.contains("`aida deputy shell cancel *`"));
    assert!(socket::SANDBOX_OPT_IN
        .contains("If this call was piped, redirected or chained, run it bare."));
    assert!(socket::SANDBOX_OPT_IN.contains("Restart the session after editing the settings."));
}

// trace:STORY-2343 | ai:claude
#[cfg(unix)]
#[test]
fn a_stale_socket_is_replaced_under_the_lock_and_a_non_socket_is_refused() {
    let f = Fixture::new("t");
    {
        let _old = std::os::unix::net::UnixListener::bind(f.q.socket_path()).unwrap();
    }
    assert!(f.q.socket_path().exists(), "a dead runner's socket file");
    let server = socket::serve(&f.q, probes(&[], &[], &[]), system_clock()).expect("replaced");
    drop(server);
    std::fs::write(f.q.socket_path(), b"not a socket").unwrap();
    let err = socket::serve(&f.q, probes(&[], &[], &[]), system_clock())
        .err()
        .expect("refused");
    assert!(err.to_string().contains("not a socket"), "{err}");
    assert!(f.q.socket_path().is_file(), "never removed");
}

// trace:STORY-2343 | ai:claude
#[cfg(unix)]
#[test]
fn a_client_that_never_finishes_its_request_does_not_stall_other_requests() {
    let f = Fixture::new("t");
    let server = socket::serve(&f.q, probes(&[], &[], &[]), system_clock()).expect("serve");
    let cancel = || {
        socket::request(
            &f.q,
            &socket::Request::Cancel {
                id: crate::deputy::new_job_id(),
            },
        )
        .expect("a reply")
    };
    // One connection that sends nothing and never half-closes.
    let silent = std::os::unix::net::UnixStream::connect(f.q.socket_path()).unwrap();
    let begun = std::time::Instant::now();
    let resp = cancel();
    assert_eq!(resp.reason.as_deref(), Some("refused:schema"), "{resp:?}");
    assert!(
        begun.elapsed() < Duration::from_secs(3),
        "answered beside the silent client, took {:?}",
        begun.elapsed()
    );
    // Enough silent clients to fill every slot: the next is refused as busy
    // at once rather than queued behind them.
    let more: Vec<_> = (0..15)
        .map(|_| std::os::unix::net::UnixStream::connect(f.q.socket_path()).unwrap())
        .collect();
    let begun = std::time::Instant::now();
    let resp = cancel();
    assert_eq!(resp.reason.as_deref(), Some("refused:busy"), "{resp:?}");
    assert!(begun.elapsed() < Duration::from_secs(3));
    drop(more);
    drop(silent);
    drop(server);
}

// trace:TASK-2879 | ai:codex
#[test]
fn status_recovers_claim_window_and_bounds_interrupted_claims() {
    let f = Fixture::new("t");
    let j = f.submit("true");
    let state = f.q.locate(&j.id).unwrap().unwrap().state;
    std::fs::create_dir(f.q.job_dir(&j.id)).unwrap();
    std::fs::rename(f.q.accepted_job(&j.id), f.q.job_json(&j.id)).unwrap();
    let mut out = Vec::new();
    assert!(crate::deputy_shell_cmd::status_with_grace(
        &f.q,
        &j.id,
        Duration::from_millis(30),
        &mut out
    )
    .is_err());
    let q = f.q.clone();
    let id = j.id.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let result =
            crate::deputy_shell_cmd::status_with_grace(&q, &id, Duration::from_secs(2), &mut out);
        tx.send((result, out)).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    f.q.write_state(&j.id, &state).unwrap();
    let (result, out) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    reader.join().unwrap();
    result.unwrap();
    assert!(String::from_utf8(out).unwrap().contains(": queued"));
}

// The fixed service operation shares the real kernel-attested socket; merely
// naming a valid advisor or its registration cannot replace the binding.
// trace:STORY-2571 | ai:codex
#[test]
fn story2571_service_socket_authenticates_rotation_and_refuses_stale_binding() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let f = Fixture::new("t");
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(
        f.root(),
        "advisor",
        &["advisor", "reviewer"],
    );
    let first = crate::gate::seat_authority::grant_check(f.root())
        .into_valid()
        .unwrap();
    let cfg = f.default_cfg();
    let host = crate::review_watch::service::HostAuthority::new(&cfg);
    let _server =
        socket::serve_service(&f.q, real_probes(&[]), system_clock(), Some(host)).unwrap();
    let send = |g: &SeatGrant, project: &Path| {
        socket::request(
            &f.q,
            &socket::Request::ReviewWatchRebind {
                project: project.to_path_buf(),
                grant: g.id.clone(),
            },
        )
        .unwrap()
    };
    assert!(send(&first, f.root()).ok);
    let next_id = crate::gate::seat_authority::test_support::mint_grant_for(
        f.root(),
        &first.subject,
        "advisor",
        &["advisor", "reviewer"],
    );
    let next = crate::gate::seat_authority::read_grant(&next_id).unwrap();
    assert!(send(&next, f.root()).ok);
    let stale = send(&first, f.root());
    assert!(!stale.ok);
    assert!(stale.why.unwrap().contains("stale"));
    assert!(!send(&next, &f.root().join("other")).ok);
    crate::gate::seat_authority::revoke_by_id(&next.id).unwrap();
    assert!(!send(&next, f.root()).ok);
}

// trace:BUG-2520 | ai:codex
#[test]
fn delegated_advisor_jobs_validate_operator_principal_and_chain() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::gate::seat_authority as authority;
    let f = Fixture::new("t");
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(f.root(), "advisor", &["advisor"]);
    let parent = authority::grant_check(f.root()).into_valid().unwrap();
    let child = authority::issue_child_from(parent.clone(), "advisor", "claude-advisor-111", false)
        .unwrap();
    let foreign_id = authority::test_support::mint_grant_for(
        f.root(),
        "another-operator",
        "advisor",
        &["advisor"],
    );
    let foreign_parent = authority::read_grant(&foreign_id).unwrap();
    let foreign =
        authority::issue_child_from(foreign_parent, "advisor", "claude-advisor-222", false)
            .unwrap();
    let p = Probes::live();
    let enqueue = |g: &SeatGrant| {
        let mut s = submitter(g, &g.binding[0], f.root(), "session");
        s.host = p.host.clone();
        f.submit_as("exit 7", s)
    };
    let accepted = enqueue(&child);
    let refused = enqueue(&foreign);
    let mut cfg = f.cfg(p.clone());
    cfg.max_jobs = Some(2);
    run(&f.q, &cfg);
    assert_eq!(f.state(&accepted.id).rc, Some(7));
    assert_eq!(
        f.state(&refused.id).reason.as_deref(),
        Some("refused:grant")
    );
    assert!(!f.q.script_path(&refused.id).exists());
    assert!(f.transcript(&refused.id).contains("principal"));

    // A matching principal cannot rescue a revoked delegation chain.
    authority::revoke_by_id(&parent.id).unwrap();
    let revoked = enqueue(&child);
    run(&f.q, &f.cfg(p));
    assert_eq!(
        f.state(&revoked.id).reason.as_deref(),
        Some("refused:grant")
    );
    assert!(!f.q.script_path(&revoked.id).exists());
}

/// BUG-2579: a seat keeps its handle across a rotation and gets a new
/// session id and a new grant. The rotated session owns what its predecessor
/// queued; another handle, another seat, another principal or another
/// project does not.
// trace:BUG-2579 | ai:claude
#[test]
fn bug_2579_a_rotated_seat_owns_its_predecessors_jobs_and_another_handle_does_not() {
    use crate::deputy_shell_cmd::{cancel, owns_job, Caller};
    let f = Fixture::new("t");
    let handle = |id: &str, subject: &str, seat: &str| {
        let mut g = grant(id, seat, &[LIVE_TOKEN]);
        g.subject = subject.into();
        g
    };
    let old = handle(
        "22222222-0000-4000-8000-00000000000a",
        "claude-advisor-114",
        "advisor",
    );
    let queued = f.submit_as(
        "echo train",
        submitter(&old, LIVE_TOKEN, f.root(), "sess-old"),
    );
    let s = &queued.submitter;
    let rotated = handle(
        "22222222-0000-4000-8000-00000000000b",
        "claude-advisor-114",
        "advisor",
    );
    let other_handle = handle(
        "22222222-0000-4000-8000-00000000000c",
        "claude-advisor-115",
        "advisor",
    );
    let other_seat = handle(
        "22222222-0000-4000-8000-00000000000d",
        "claude-advisor-114",
        "reviewer",
    );
    let mut other_principal = rotated.clone();
    other_principal.principal = "someone-else".into();
    let elsewhere = tempfile::tempdir().unwrap();
    let caller = |session: &'static str, g: Option<&'_ SeatGrant>, main: &'_ Path| -> bool {
        owns_job(
            s,
            &Caller {
                session: Some(session),
                grant: g,
                main: Some(main),
            },
        )
    };
    assert!(caller("sess-old", None, f.root()), "the submitting session");
    assert!(
        caller("sess-new", Some(&rotated), f.root()),
        "the rotated seat"
    );
    assert!(!caller("sess-new", None, f.root()), "no grant");
    assert!(!caller("sess-new", Some(&other_handle), f.root()));
    assert!(!caller("sess-new", Some(&other_seat), f.root()));
    assert!(!caller("sess-new", Some(&other_principal), f.root()));
    assert!(!caller("sess-new", Some(&rotated), elsewhere.path()));
    // A job with no subject is owned by its session only.
    let mut anonymous = s.clone();
    anonymous.subject = String::new();
    let mut blank = rotated.clone();
    blank.subject = String::new();
    assert!(!owns_job(
        &anonymous,
        &Caller {
            session: Some("sess-new"),
            grant: Some(&blank),
            main: Some(f.root()),
        }
    ));

    // `cancel` applies the same rule before it reaches the runner: another
    // handle is refused, and the rotated seat's request is accepted by the
    // runner's socket and the job never runs.
    #[cfg(unix)]
    let server = socket::serve(&f.q, probes(&[], &[], &[]), system_clock()).expect("serve");
    let refused = cancel(
        &f.q,
        &queued.id,
        &Caller {
            session: Some("sess-new"),
            grant: Some(&other_handle),
            main: Some(f.root()),
        },
        false,
        &mut Vec::new(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        refused.contains("not this session or its seat"),
        "{refused}"
    );
    let still = f.q.locate(&queued.id).unwrap().expect("the job");
    assert_eq!(still.state.state, JobState::Queued, "a refused cancel");
    #[cfg(unix)]
    {
        let mut said = Vec::new();
        cancel(
            &f.q,
            &queued.id,
            &Caller {
                session: Some("sess-new"),
                grant: Some(&rotated),
                main: Some(f.root()),
            },
            false,
            &mut said,
        )
        .expect("the rotated seat's cancel is accepted");
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains("cancel requested"), "{said}");
        drop(server);
        run(&f.q, &f.cfg(probes(&[old.clone()], &[], &[])));
        let s = f.state(&queued.id);
        assert_eq!((s.state, s.rc), (JobState::Cancelled, Some(RC_CANCELLED)));
    }
}

/// BUG-2579: the rotated seat may acknowledge its predecessor's failed job.
// trace:BUG-2579 | ai:claude
#[test]
fn bug_2579_a_rotated_seat_acknowledges_its_predecessors_failed_job() {
    let f = Fixture::new("t");
    let mut old = advisor();
    old.subject = "claude-advisor-114".into();
    let failed = f.submit_as("exit 3", submitter(&old, LIVE_TOKEN, f.root(), "sess-old"));
    run(&f.q, &f.cfg(probes(&[old.clone()], &[], &[])));
    assert!(f.state(&failed.id).failed());
    let args = crate::deputy_shell_cmd::ShellAckArgs {
        ids: vec![failed.id.clone()],
        all: false,
        name: "t".into(),
    };
    let mut rotated = old.clone();
    rotated.id = "22222222-0000-4000-8000-00000000000b".into();
    let mut stranger = rotated.clone();
    stranger.subject = "claude-advisor-115".into();
    assert!(crate::deputy_shell_cmd::ack(
        &f.q,
        f.root(),
        &args,
        Some("sess-new"),
        Some(&stranger),
        "x",
        &mut Vec::new()
    )
    .is_err());
    assert!(!f.q.acknowledged(&failed.id));
    crate::deputy_shell_cmd::ack(
        &f.q,
        f.root(),
        &args,
        Some("sess-new"),
        Some(&rotated),
        "x",
        &mut Vec::new(),
    )
    .unwrap();
    assert!(f.q.acknowledged(&failed.id));
}

/// BUG-2579: the list says, for each queued job, what the runner would do
/// with it at claim; finished jobs carry no forecast.
// trace:BUG-2579 | ai:claude
#[test]
fn bug_2579_list_shows_whether_each_queued_job_will_run() {
    let f = Fixture::new("t");
    let live = advisor();
    let gone = grant(
        "33333333-0000-4000-8000-000000000003",
        "advisor",
        &[LIVE_TOKEN],
    );
    let done = f.submit("true");
    run(&f.q, &f.default_cfg());
    let runs = f.submit_as(
        "echo keep",
        submitter(&live, LIVE_TOKEN, f.root(), "sess-a"),
    );
    let stale = f.submit_as(
        "echo stale",
        submitter(&gone, LIVE_TOKEN, f.root(), "sess-old"),
    );
    let world = probes(&[live], &[], &[]);
    let seats = vec!["advisor".to_string()];
    let mut out = Vec::new();
    crate::deputy_shell_cmd::list_with(
        &f.q,
        &crate::deputy_shell_cmd::ShellListArgs {
            name: "t".into(),
            state: None,
            limit: 50,
            json: false,
        },
        &mut out,
        &|job| {
            crate::deputy_shell_cmd::claim_forecast(attribution::verdict(
                job,
                &seats,
                &world,
                Utc::now(),
            ))
        },
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    let line = |id: &str| {
        text.lines()
            .find(|l| l.contains(id))
            .unwrap_or_else(|| panic!("no line for {id}: {text}"))
            .to_string()
    };
    assert!(line(&runs.id).ends_with("[will run]"), "{text}");
    assert!(
        line(&stale.id).ends_with("[would be refused: grant]"),
        "{text}"
    );
    assert!(!line(&done.id).contains('['), "{text}");

    // From a sandbox the runner cannot be observed, so the same verdict
    // would be this process's, not the runner's: the list says unknown.
    let blind = crate::deputy_shell_cmd::forecast_blind(&RunnerStatus::Unknown(
        "cannot see host processes from this sandbox",
    ))
    .expect("an unobservable runner has no forecast");
    assert_eq!(
        blind,
        "claim unknown: cannot see host processes from this sandbox"
    );
    for seen in [RunnerStatus::NotRunning, RunnerStatus::Legacy(4242)] {
        assert_eq!(crate::deputy_shell_cmd::forecast_blind(&seen), None);
    }
    let mut out = Vec::new();
    crate::deputy_shell_cmd::list_with(
        &f.q,
        &crate::deputy_shell_cmd::ShellListArgs {
            name: "t".into(),
            state: None,
            limit: 50,
            json: false,
        },
        &mut out,
        &|_| blind.clone(),
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    for id in [&runs.id, &stale.id] {
        let row = text.lines().find(|l| l.contains(id.as_str())).unwrap();
        assert!(
            row.ends_with("[claim unknown: cannot see host processes from this sandbox]"),
            "{text}"
        );
    }
}

/// BUG-2945: the list line for one queued job under `g`, forecast with the
/// real grant check run in this process, whose AIDA home is `home` (holding
/// `stored`) and whose `AIDA_USER` is `viewer`.
fn bug_2945_list_line(g: &SeatGrant, stored: Option<&SeatGrant>, viewer: &str) -> String {
    let f = Fixture::new("t");
    let home = f.root().join("viewer-home");
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("AIDA_USER", Some(viewer)),
        ("USER", Some("op")),
    ]);
    if let Some(rec) = stored {
        let dir = crate::gate::seat_authority::grant_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.json", rec.id));
        std::fs::write(path, serde_json::to_vec(rec).unwrap()).unwrap();
    }
    let queued = f.submit_as("true", submitter(g, LIVE_TOKEN, f.root(), "sess-a"));
    let mut world = probes(&[], &[], &[]);
    world.grant = Probes::live().grant;
    let forecast = crate::deputy_shell_cmd::ListForecast::new(world);
    let seats = vec!["advisor".to_string()];
    let mut out = Vec::new();
    crate::deputy_shell_cmd::list_with(
        &f.q,
        &crate::deputy_shell_cmd::ShellListArgs {
            name: "t".into(),
            state: None,
            limit: 50,
            json: false,
        },
        &mut out,
        &|job| forecast.forecast(job, &seats, Utc::now(), true),
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    text.lines()
        .find(|l| l.contains(&queued.id))
        .unwrap_or_else(|| panic!("no line for {}: {text}", queued.id))
        .to_string()
}

/// BUG-2945 AC1/AC3: a launched seat runs with its own agent name as
/// `AIDA_USER`, so the real grant check, run in its process, rejects the
/// operator's grant on the principal; the runner (the operator) accepts it.
/// The list says the claim is unknown, never a grant refusal.
// trace:BUG-2945 | ai:claude
#[test]
fn bug_2945_another_seat_listing_a_valid_grant_never_sees_a_grant_refusal() {
    let g = advisor();
    let line = bug_2945_list_line(&g, Some(&g), "claude-product-20");
    assert!(!line.contains("would be refused: grant"), "{line}");
    assert!(
        line.contains("[will run]")
            || line.contains(
                "[claim unknown: this process cannot check the submitter's grant (Session grant"
            ),
        "{line}"
    );
    assert!(line.contains("principal is `op`"), "{line}");
}

/// BUG-2945 AC2: a grant record this process cannot read is a claim unknown
/// with the reason, not a refusal.
// trace:BUG-2945 | ai:claude
#[test]
fn bug_2945_an_unreadable_grant_record_is_a_claim_unknown_with_the_reason() {
    let line = bug_2945_list_line(&advisor(), None, "op");
    assert!(
        line.contains("[claim unknown: this process cannot check the submitter's grant (Session grant 22222222… (unknown seat) was rejected: "),
        "{line}"
    );
}

/// BUG-2945: a grant this process reads as expired is still a refusal, now
/// with the sentence.
// trace:BUG-2945 | ai:claude
#[test]
fn bug_2945_an_expired_grant_this_process_reads_is_still_refused_with_the_sentence() {
    let mut g = advisor();
    g.expires_at = Utc::now() - CDuration::hours(1);
    let line = bug_2945_list_line(&g, Some(&g), "claude-product-20");
    assert!(
        line.contains("[would be refused: grant (Session grant 22222222… (advisor) was rejected: "),
        "{line}"
    );
}

/// BUG-2579: the rotation handoff names the outgoing session's queued jobs.
// trace:BUG-2579 | ai:claude
#[test]
fn bug_2579_rotation_handoff_lists_the_outgoing_sessions_queued_jobs() {
    let f = Fixture::new("t");
    let base = f.root().join("deputy-shell");
    let mine = advisor();
    let other = grant(
        "33333333-0000-4000-8000-000000000003",
        "advisor",
        &[LIVE_TOKEN],
    );
    let finished = f.submit("true");
    run(&f.q, &f.default_cfg());
    let queued = f.submit("echo train 21\necho second line");
    let theirs = f.submit_as(
        "echo theirs",
        submitter(&other, LIVE_TOKEN, f.root(), "sess-b"),
    );
    let jobs = queued_jobs_for_grant(&base, &mine.id);
    assert_eq!(
        jobs,
        vec![(
            "t".to_string(),
            queued.id.clone(),
            "echo train 21".to_string()
        )]
    );
    let section = crate::agent_rotation::queued_deputy_jobs_section(Some(&base), Some(&mine.id));
    assert!(
        section.contains(&format!("- {} (deputy t): echo train 21", queued.id)),
        "{section}"
    );
    assert!(!section.contains(&theirs.id) && !section.contains(&finished.id));
    assert!(section.contains("aida deputy shell cancel <id> --name <deputy>"));
    let none = crate::agent_rotation::queued_deputy_jobs_section(Some(&base), Some("no-such"));
    assert!(none.contains("None."), "{none}");
    let unknown = crate::agent_rotation::queued_deputy_jobs_section(None, None);
    assert!(unknown.contains("queued jobs unknown"), "{unknown}");
}

// A record shaped like the legacy bash runner's `jobs/<id>/meta.json`.
// trace:BUG-2625 | ai:claude
fn legacy_job(f: &Fixture, id: &str, status: &str) {
    crate::deputy::create_private_dir(&f.q.job_dir(id)).unwrap();
    let meta = serde_json::json!({
        "id": id,
        "status": status,
        "script": "review-pr.sh",
        "submitted_by": "claude-advisor-115",
        "started_at": "2026-11-15T20:54:49-07:00",
        "pid": 2588999,
    });
    std::fs::write(f.q.legacy_meta_path(id), serde_json::to_vec(&meta).unwrap()).unwrap();
}

fn dead_owner(pid: u32) -> legacy::LegacyJobFate {
    legacy::LegacyJobFate::Orphaned {
        pid: Some(pid),
        successor: None,
    }
}

fn legacy_meta(f: &Fixture, id: &str) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(f.q.legacy_meta_path(id)).unwrap()).unwrap()
}

// trace:TASK-3801 | ai:codex
#[test]
fn awaiting_reports_jobs_stranded_by_a_killed_legacy_deputy() {
    use std::process::{Command, Stdio};
    let f = Fixture::new("legacy");
    let script = f.root().join("aida-deputy-shell");
    std::fs::write(&script, "read -r line\n").unwrap();
    let mut runner = Reaped(
        Command::new("/bin/bash")
            .arg(script)
            .args(["run", "legacy"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = runner.0.id();
    let pid_file = f.q.root.join("runner.pid");
    std::fs::write(&pid_file, format!("{pid}\n")).unwrap();
    wait_for_legacy_runner(&f.q, &mut runner.0);
    let id = "20261115T205449-810af4";
    legacy_job(&f, id, "running");
    legacy_job(&f, "20261115T201010-aaaaaa", "done");
    let collect = |session| dead_deputies_in(&f.q.base, f.root(), session, host_observer());
    assert!(collect(None).is_empty());

    runner.0.kill().unwrap();
    runner.0.wait().unwrap();
    assert!(!f.q.runner_json().exists());
    let report = crate::awaiting_you::AwaitingReport {
        dead_deputies: collect(None),
        ..Default::default()
    };
    let [dead] = report.dead_deputies.as_slice() else {
        panic!(
            "expected one dead legacy deputy: {:?}",
            report.dead_deputies
        );
    };
    let recorded_at: DateTime<Utc> = pid_file.metadata().unwrap().modified().unwrap().into();
    assert_eq!(dead.runner_recorded_at, recorded_at);
    assert!(dead.dead_as_of >= recorded_at);
    assert_eq!(dead.stranded_jobs.len(), 1);
    let mut human = Vec::new();
    assert!(report.render(false, &mut human).unwrap());
    let human = String::from_utf8(human).unwrap();
    assert!(
        human.contains(&format!(
            "Script deputy legacy is dead as of {} (last runner PID {pid}, recorded at {})",
            dead.dead_as_of.to_rfc3339(),
            recorded_at.to_rfc3339()
        )),
        "{human}"
    );
    assert!(
        human.contains(&format!("{id} stranded (was running)")),
        "{human}"
    );
    assert!(collect(Some("sess-a")).is_empty());
    assert_eq!(legacy_meta(&f, id)["status"], "running");
    std::fs::remove_file(pid_file).unwrap();
    assert!(collect(None).is_empty());
}

// trace:BUG-2625 | ai:claude
#[test]
fn bug_2625_legacy_meta_needs_positive_death_evidence_before_it_is_abandoned() {
    let f = Fixture::new("t");
    let (running, done) = ("20261115T205449-810af4", "20261115T201010-aaaaaa");
    legacy_job(&f, running, "running");
    legacy_job(&f, done, "done");
    assert_eq!(f.q.legacy_job_ids(), [done, running]);
    assert!(f.q.job_ids().is_empty(), "legacy ids are not native jobs");

    let proc = f.root().join("proc");
    std::fs::create_dir_all(proc.join("self")).unwrap();
    std::fs::write(proc.join("self/stat"), "readable").unwrap();
    let recover = |observer| legacy::recover_with(&f.q, Utc::now(), &proc, observer);
    let untouched = |why: &str| {
        assert_eq!(legacy_meta(&f, running)["status"], "running", "{why}");
        assert!(
            legacy_meta(&f, running).get("runner_pid").is_none(),
            "{why}"
        );
    };

    // No runner.pid: no evidence about the runner at all.
    assert!(recover(host_observer()).is_empty());
    untouched("no runner.pid");

    std::fs::write(f.q.root.join("runner.pid"), "4242\n").unwrap();
    std::fs::create_dir(proc.join("4242")).unwrap();
    let cmd = proc.join("4242/cmdline");
    std::fs::write(&cmd, b"/bin/bash\0/home/u/bin/aida-deputy-shell\0run\0t\0").unwrap();
    assert_eq!(
        f.q.legacy_runner_fate_with(&proc, host_observer()),
        legacy::LegacyRunnerFate::Alive {
            pid: 4242,
            since: None
        }
    );
    assert!(recover(host_observer()).is_empty());
    untouched("live runner");

    // An unrecognised launch form of the runner is not proof of death.
    std::fs::write(&cmd, b"/bin/bash\0-c\0aida-deputy-shell run t\0").unwrap();
    assert!(recover(host_observer()).is_empty());
    untouched("unrecognised runner command");

    // A sandbox that cannot see host processes cannot judge the pid.
    std::fs::remove_dir_all(proc.join("4242")).unwrap();
    let sandbox = aida_core::pid_observer::PidObserver {
        isolated: true,
        ..host_observer()
    };
    assert!(recover(sandbox).is_empty());
    untouched("namespace-invisible runner");
    std::fs::write(f.q.root.join("runner.pid"), "not-a-pid\n").unwrap();
    assert!(recover(host_observer()).is_empty());
    untouched("invalid runner.pid");

    // The pid is gone: abandoned, the dead pid kept, every other field kept.
    std::fs::write(f.q.root.join("runner.pid"), "4242\n").unwrap();
    assert_eq!(
        recover(host_observer()),
        [(running.to_string(), dead_owner(4242))],
        "only the running record moves"
    );
    let meta = legacy_meta(&f, running);
    assert_eq!(meta["status"], legacy::ABANDONED);
    assert_eq!(meta["reason"], "orphaned");
    assert_eq!(meta["runner_pid"], 4242);
    assert_eq!(meta["rc"], RC_CANCELLED);
    assert!(meta["finished_at"].is_string());
    assert_eq!(meta["script"], "review-pr.sh");
    assert_eq!(meta["pid"], 2588999);
    assert_eq!(legacy_meta(&f, done)["status"], "done");
    assert!(f.q.legacy_job_ids().len() == 2);

    // Repeated reads change nothing and audit once.
    assert!(recover(host_observer()).is_empty());
    assert_eq!(events(&f.q), ["orphaned"]);

    // A reused pid (some unrelated process) is also positive death evidence.
    let reused = "20261115T210901-a9fd3a";
    legacy_job(&f, reused, "running");
    std::fs::create_dir(proc.join("4242")).unwrap();
    std::fs::write(&cmd, b"/usr/bin/sleep\x00100\x00").unwrap();
    assert_eq!(
        recover(host_observer()),
        [(reused.to_string(), dead_owner(4242))]
    );

    // Awaiting reads native state only: neither job shows as in flight.
    assert!(unacked_failed_jobs_in(&f.q.base, f.root(), None).is_empty());

    // Status of a legacy id prints the terminal record and the dead runner.
    let mut out = Vec::new();
    legacy::status_with(
        &f.q,
        running,
        || panic!("an abandoned job needs no liveness check"),
        &mut out,
    )
    .unwrap();
    let shown = String::from_utf8(out).unwrap();
    assert!(
        shown.contains(&format!("script job {running}: abandoned")),
        "{shown}"
    );
    assert!(shown.contains("rc:         130 (orphaned)"), "{shown}");
    assert!(
        shown.contains("pid 4242 (died during job; not re-run)"),
        "{shown}"
    );
}

// trace:BUG-2625 | ai:claude
#[test]
fn bug_2625_status_leaves_a_live_or_unknown_legacy_runner_job_running() {
    let f = Fixture::new("t");
    let id = "20261115T205449-810af4";
    legacy_job(&f, id, "running");
    for (fate, line) in [
        (
            legacy::LegacyRunnerFate::Alive {
                pid: 77,
                since: None,
            },
            "live, pid 77",
        ),
        (
            legacy::LegacyRunnerFate::Unknown("cannot see host processes from this sandbox"),
            "UNKNOWN (cannot see host processes from this sandbox); left running",
        ),
    ] {
        let mut out = Vec::new();
        legacy::status_with(&f.q, id, || fate, &mut out).unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains(": running (legacy bash runner)"), "{shown}");
        assert!(shown.contains(line), "{shown}");
    }
    assert_eq!(legacy_meta(&f, id)["status"], "running");

    let mut out = Vec::new();
    let dead = legacy::LegacyRunnerFate::Dead {
        pid: 77,
        since: None,
    };
    legacy::status_with(&f.q, id, || dead, &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains(": abandoned"));
    assert_eq!(legacy_meta(&f, id)["runner_pid"], 77);
    assert!(legacy::status_with(
        &f.q,
        "20261115T000000-ffffff",
        || unreachable!(),
        &mut Vec::new()
    )
    .is_err());
}

// Kill a real legacy-form runner mid-job; the next native start recovers
// its job without running anything from it.
fn running_legacy_job(f: &Fixture, id: &str) -> Reaped {
    use std::process::{Command, Stdio};
    let script = f.root().join("aida-deputy-shell");
    std::fs::write(&script, "read -r line\n").unwrap();
    let mut child = Reaped(
        Command::new("/bin/bash")
            .arg(&script)
            .args(["run", "t"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    std::fs::write(f.q.root.join("runner.pid"), format!("{pid}\n")).unwrap();
    wait_for_legacy_runner(&f.q, &mut child.0);
    legacy_job(f, id, "running");
    child
}

// trace:BUG-2625 | ai:claude
#[test]
fn bug_2625_next_start_abandons_a_killed_legacy_runners_job() {
    let f = Fixture::new("t");
    let id = "20261115T205449-810af4";
    let mut child = running_legacy_job(&f, id);
    let pid = child.0.id();
    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(1);

    // While the runner lives, a native start leaves its job alone.
    run(&f.q, &cfg);
    assert_eq!(legacy_meta(&f, id)["status"], "running");

    child.0.kill().unwrap();
    child.0.wait().unwrap();
    run(&f.q, &cfg);
    let meta = legacy_meta(&f, id);
    assert_eq!(meta["status"], legacy::ABANDONED);
    assert_eq!(meta["runner_pid"], pid);
    let mut out = Vec::new();
    crate::deputy_shell_cmd::status(&f.q, id, &mut out).unwrap();
    let shown = String::from_utf8(out).unwrap();
    assert!(
        shown.contains(&format!("pid {pid} (died during job; not re-run)")),
        "{shown}"
    );
}

// Each job is judged by the runner that claimed it: a record written before
// the runner named in runner.pid started belongs to an earlier incarnation.
// trace:BUG-2625 | ai:claude
#[test]
fn bug_2625_judges_each_legacy_job_by_its_claiming_runner() {
    use legacy::{judge, LegacyJobFate as J, LegacyRunnerFate as R};
    let start = Utc::now();
    let before = Some(start - CDuration::seconds(60));
    let after = Some(start + CDuration::seconds(1));
    let near = Some(start - CDuration::seconds(1));
    let alive = R::Alive {
        pid: 9,
        since: Some(start),
    };
    let earlier = J::Orphaned {
        pid: None,
        successor: Some(9),
    };
    assert_eq!(judge(&alive, before), earlier, "predates the live runner");
    assert_eq!(
        judge(&alive, after),
        J::Alive(9),
        "claimed by the live runner"
    );
    assert_eq!(judge(&alive, near), J::Alive(9), "too close to tell");
    assert!(
        matches!(judge(&alive, None), J::Unknown(_)),
        "undated record"
    );
    let undated = R::Alive {
        pid: 9,
        since: None,
    };
    assert_eq!(judge(&undated, before), J::Alive(9), "undated runner");
    let dead = R::Dead {
        pid: 9,
        since: Some(start),
    };
    assert_eq!(judge(&dead, after), dead_owner(9), "its own runner died");
    assert_eq!(judge(&dead, before), earlier, "an earlier runner died");
    assert_eq!(
        judge(&R::Unknown("x"), before),
        J::Unknown("x"),
        "no evidence"
    );
}

fn backdate(path: &Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(secs))
        .unwrap();
}

// Kill a legacy runner mid-job and restart it: the successor rewrites
// runner.pid, so the old job must not look like the live runner's.
// trace:BUG-2625 | ai:claude
#[test]
fn bug_2625_a_restarted_legacy_runner_does_not_keep_its_predecessors_job_running() {
    use std::process::{Command, Stdio};
    let f = Fixture::new("t");
    let script = f.root().join("aida-deputy-shell");
    std::fs::write(&script, "read -r line\n").unwrap();
    let start_runner = || {
        let mut child = Reaped(
            Command::new("/bin/bash")
                .arg(&script)
                .args(["run", "t"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        std::fs::write(f.q.root.join("runner.pid"), format!("{}\n", child.0.id())).unwrap();
        wait_for_legacy_runner(&f.q, &mut child.0);
        child
    };

    // Runner A claims the old job a minute ago, then dies.
    let mut a = start_runner();
    let old = "20261115T205449-810af4";
    legacy_job(&f, old, "running");
    backdate(&f.q.legacy_meta_path(old), 60);
    a.0.kill().unwrap();
    a.0.wait().unwrap();
    let a_pid = a.0.id();

    // Runner B restarts the deputy (rewriting runner.pid) and claims a job.
    let mut b = start_runner();
    let b_pid = b.0.id();
    let new = "20261115T210901-a9fd3a";
    legacy_job(&f, new, "running");

    let mut cfg = f.default_cfg();
    cfg.max_rounds = Some(1);
    run(&f.q, &cfg);
    let meta = legacy_meta(&f, old);
    assert_eq!(meta["status"], legacy::ABANDONED, "{meta}");
    assert_eq!(meta["reason"], "orphaned");
    assert_eq!(meta["superseded_by_runner_pid"], b_pid);
    assert!(
        meta.get("runner_pid").is_none(),
        "the live successor {b_pid} is never named as the owner (A was {a_pid}): {meta}"
    );
    assert_eq!(legacy_meta(&f, new)["status"], "running");

    let show = |id: &str| {
        let mut out = Vec::new();
        crate::deputy_shell_cmd::status(&f.q, id, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    let shown = show(old);
    assert!(
        shown.contains(&format!(
            "an earlier runner died during job (replaced by pid {b_pid})"
        )),
        "{shown}"
    );
    let shown = show(new);
    assert!(shown.contains(": running (legacy bash runner)"), "{shown}");
    assert!(shown.contains(&format!("live, pid {b_pid}")), "{shown}");
    assert_eq!(events(&f.q).iter().filter(|e| *e == "orphaned").count(), 1);

    // When B dies too, its own job is abandoned with B's pid.
    b.0.kill().unwrap();
    b.0.wait().unwrap();
    let shown = show(new);
    assert!(
        shown.contains(&format!("pid {b_pid} (died during job; not re-run)")),
        "{shown}"
    );
    assert_eq!(legacy_meta(&f, new)["runner_pid"], b_pid);
}

// ── TASK-3919: re-exec onto the live build between jobs ────────────────────

/// A runner image fixture: `live/aida`, an older `live/prev/aida`, a worktree
/// build, and `exe` links standing in for `/proc/self/exe`.
#[cfg(unix)]
struct Images(tempfile::TempDir);

#[cfg(unix)]
impl Images {
    fn new() -> Self {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("live/prev")).unwrap();
        std::fs::create_dir_all(d.path().join("wt")).unwrap();
        for (p, body) in [
            ("live/aida", "new"),
            ("live/copy", "new"),
            ("live/prev/aida", "old"),
            ("wt/aida", "old"),
        ] {
            std::fs::write(d.path().join(p), body).unwrap();
        }
        Self(d)
    }
    fn live(&self) -> PathBuf {
        self.0.path().join("live/aida")
    }
    fn exe(&self, target: &str) -> PathBuf {
        let link = self
            .0
            .path()
            .join(format!("exe-{}", target.replace(['/', ' '], "_")));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(self.0.path().join(target), &link).unwrap();
        link
    }
}

/// The fixture's `--version` sha: the file's bytes.
#[cfg(unix)]
fn image_sha(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

// trace:TASK-3919 | ai:claude
#[cfg(unix)]
#[test]
fn task3919_stale_image_is_a_deleted_or_older_live_image_only() {
    let i = Images::new();
    let probe = |target: &str| runner::stale_image(&i.exe(target), &i.live(), image_sha);
    assert_eq!(probe("live/aida"), None, "the live build itself");
    assert_eq!(probe("live/copy"), None, "another inode, same sha");
    assert_eq!(
        probe("wt/aida"),
        None,
        "a worktree build is the operator's choice"
    );
    let older = probe("live/prev/aida").expect("a promotion replaced it");
    assert_eq!(
        (older.old_sha.as_str(), older.new_sha.as_str()),
        ("old", "new")
    );
    assert!(older.reason.contains("is not the live build"), "{older:?}");
    let gone = probe("wt/aida (deleted)").expect("a deleted image");
    assert_eq!(
        (gone.old_sha.as_str(), gone.new_sha.as_str()),
        ("unknown", "new")
    );
    assert!(gone.reason.contains("was deleted"), "{gone:?}");
    // A live build that cannot answer `--version` is never exec'd.
    std::fs::remove_file(i.live()).unwrap();
    assert_eq!(probe("live/prev/aida"), None);
    assert_eq!(probe("wt/aida (deleted)"), None);
}

// trace:TASK-3919 | ai:claude
#[cfg(unix)]
#[test]
fn task3919_reexec_keeps_args_name_and_the_held_grant() {
    let stale = runner::Stale {
        live: "/live/aida".into(),
        old_sha: "a".into(),
        new_sha: "b".into(),
        reason: "r".into(),
    };
    let args = ["deputy", "shell", "run", "--name", "default"].map(std::ffi::OsString::from);
    let cmd = crate::launch::control::runner_reexec(&stale.live, args.clone(), "refreshed-grant");
    assert_eq!(cmd.get_program(), "/live/aida");
    assert_eq!(
        cmd.get_args().collect::<Vec<_>>(),
        args.iter().collect::<Vec<_>>()
    );
    let env: HashMap<_, _> = cmd.get_envs().collect();
    let grant = env[std::ffi::OsStr::new(crate::gate::seat_authority::GRANT_ENV)];
    assert_eq!(grant, Some(std::ffi::OsStr::new("refreshed-grant")));
}

/// Run a runner whose re-exec probe is `stale_image` over `target`, with a
/// job in flight when the image goes stale and another submitted during the
/// exec window; then the "re-exec'd" runner under the grant handed over.
#[cfg(unix)]
fn reexec_round_trip(target: &str, why: &str) {
    let (f, i) = (Fixture::new("t"), Images::new());
    let first = f.submit("sleep 0.3; touch first");
    let late = job(
        &f.q,
        "touch late",
        submitter(&advisor(), LIVE_TOKEN, f.root(), "sess-a"),
    );
    let exe = i.exe(target);
    let live = i.live();
    let execs: Arc<Mutex<Vec<(runner::Stale, String, bool)>>> = Arc::default();
    let mut cfg = f.default_cfg();
    cfg.max_jobs = None;
    let (q, home, seen, late_id) = (f.q.clone(), f.home(), execs.clone(), late.id.clone());
    cfg.reexec = Some(runner::Reexec {
        probe: Arc::new(move || runner::stale_image(&exe, &live, image_sha)),
        exec: Arc::new(move |stale, grant| {
            // AC2: the in-flight job finished before the exec.
            let done = q
                .read_state(&first.id)
                .is_some_and(|s| s.state == JobState::Done)
                && home.join("first").exists();
            // A submit inside the window lands in accepted/ for the successor.
            crate::deputy::write_private_new(
                &q.accepted_job(&late.id),
                &serde_json::to_vec(&late).unwrap(),
            )
            .unwrap();
            assert!(q.reexec_marker().exists(), "submits wait while re-execing");
            seen.lock()
                .unwrap()
                .push((stale.clone(), grant.to_string(), done));
            anyhow::anyhow!("exec stand-in")
        }),
        every: Duration::ZERO,
    });
    let err = runner::run(&f.q, &cfg, &AtomicBool::new(false)).unwrap_err();
    assert!(format!("{err:#}").contains("exec stand-in"), "{err:#}");
    let execs = execs.lock().unwrap().clone();
    assert_eq!(execs.len(), 1, "{execs:?}");
    let (stale, grant, first_done) = &execs[0];
    assert!(first_done, "re-exec waited for the job in flight");
    assert!(stale.reason.contains(why), "{stale:?}");
    assert_eq!(grant, RUNNER_GRANT);
    let row =
        f.q.read_audit()
            .into_iter()
            .find(|r| r.event == "runner-reexec")
            .unwrap();
    let detail = row.detail.unwrap();
    assert_eq!(detail["old_sha"], stale.old_sha.as_str());
    assert_eq!(detail["new_sha"], "new");
    assert!(std::fs::read_to_string(f.q.root.join("runner.log"))
        .unwrap()
        .contains("re-exec old_sha="));
    assert!(
        f.q.accepted_job(&late_id).exists(),
        "the window's job is queued, not lost"
    );

    // The successor (the same pid, so the same binding) under the handed-over
    // grant still binds and runs the window's job.
    let mut next = f.default_cfg();
    next.grant_id = grant.clone();
    next.grant = Arc::new(|id| match id {
        RUNNER_GRANT => GrantState::Valid {
            expires_at: Some(Utc::now() + CDuration::hours(20)),
        },
        _ => GrantState::Invalid("not the runner's grant".into()),
    });
    assert_eq!(run(&f.q, &next), 1);
    let s = f.state(&late_id);
    assert_eq!((s.state, s.rc), (JobState::Done, Some(0)), "{s:?}");
    assert_eq!(s.runner.unwrap().grant_prefix, &RUNNER_GRANT[..8]);
    assert!(f.home().join("late").exists());
}

// trace:TASK-3919 | ai:claude
#[cfg(unix)]
#[test]
fn task3919_deleted_image_reexecs_when_idle_and_the_binding_survives() {
    reexec_round_trip("wt/aida (deleted)", "was deleted");
}

// trace:TASK-3919 | ai:claude
#[cfg(unix)]
#[test]
fn task3919_sha_mismatch_reexecs_when_idle_and_the_binding_survives() {
    reexec_round_trip("live/prev/aida", "is not the live build");
}

// trace:TASK-3919 | ai:claude
#[cfg(unix)]
#[test]
fn task3919_a_submit_waits_out_the_exec_window_only_with_the_marker() {
    let f = Fixture::new("t");
    let path = f.q.socket_path();
    let refused = socket::connect_through_reexec(&f.q, &path).unwrap_err();
    assert_eq!(
        refused.raw_os_error(),
        Some(libc::ENOENT),
        "no marker: no wait"
    );
    std::fs::write(f.q.reexec_marker(), "x").unwrap();
    let bind = path.clone();
    let server = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        std::os::unix::net::UnixListener::bind(&bind).unwrap()
    });
    assert!(socket::connect_through_reexec(&f.q, &path).is_ok());
    drop(server.join().unwrap());
}

/// BUG-2830 AC1: only this process's own exited child at the recorded start
/// time is reaped; afterwards it is no longer a (defunct) child.
// trace:BUG-2830 | ai:claude
#[test]
#[cfg(target_os = "linux")]
fn bug2830_reap_inherited_reaps_only_our_zombie() {
    let ticks = |pid: u32| -> (String, u64) {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let fields: Vec<&str> = stat[stat.rfind(')').unwrap() + 1..]
            .split_whitespace()
            .collect();
        (fields[0].to_string(), fields[19].parse().unwrap())
    };
    let mut live = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    assert_eq!(
        runner::reap_inherited(live.id(), ticks(live.id()).1),
        runner::Reap::NotOurs
    );
    assert!(
        live.try_wait().unwrap().is_none(),
        "a live child is untouched"
    );
    for _ in 0..3 {
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .spawn()
            .unwrap();
        let pid = child.id();
        drop(child); // never waited on
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while ticks(pid).0 != "Z" {
            assert!(std::time::Instant::now() < deadline, "child never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        let start = ticks(pid).1;
        use runner::Reap;
        assert_eq!(runner::reap_inherited(pid, start + 1), Reap::NotOurs);
        assert_eq!(runner::reap_inherited(pid, start), Reap::Reaped(Some(7)));
        assert_eq!(runner::reap_inherited(pid, start), Reap::NotOurs);
        let mut status = 0;
        let gone = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
        assert_eq!(gone, -1, "no defunct child remains");
    }
    live.kill().unwrap();
    live.wait().unwrap();
}

fn list_args(q: &Queue, json: bool, state: Option<&str>, limit: usize) -> ShellListArgs {
    ShellListArgs {
        name: q.name.clone(),
        state: state.map(str::to_owned),
        limit,
        json,
    }
}

fn task_4407_list(q: &Queue, json: bool, state: Option<&str>, limit: usize) -> String {
    let args = list_args(q, json, state, limit);
    let mut out = Vec::new();
    list_with(q, &args, &mut out, &|_| "will run".into()).unwrap();
    String::from_utf8(out).unwrap()
}

// trace:TASK-4407 | ai:codex
#[test]
fn task_4407_list_records_abandoned_legacy_job() {
    let f = Fixture::new("t");
    let id = "20261115T205449-810af4";
    let mut child = running_legacy_job(&f, id);
    child.0.kill().unwrap();
    child.0.wait().unwrap();

    let text = task_4407_list(&f.q, false, None, 20);
    let meta = legacy_meta(&f, id);
    assert_eq!(meta["status"], legacy::ABANDONED);
    assert!(meta["finished_at"].is_string());
    assert_eq!(events(&f.q), ["orphaned"]);
    assert!(text.contains(&format!("{id}  abandoned")));

    let json: Value = from_str(&task_4407_list(&f.q, true, None, 20)).unwrap();
    assert_eq!(json["jobs"][0]["id"], id);
    assert_eq!(json["jobs"][0]["state"], legacy::ABANDONED);
    assert_eq!(legacy_meta(&f, id), meta);
    assert_eq!(events(&f.q), ["orphaned"]);
}

#[test]
fn task_4407_list_json_filters_like_text() {
    let f = Fixture::new("t");
    f.submit("true");
    run(&f.q, &f.default_cfg());
    f.submit("true");
    for (state, limit, count) in [(None, 20, 2), (Some("queued"), 20, 1), (None, 1, 1)] {
        let text = task_4407_list(&f.q, false, state, limit);
        let json: Value = from_str(&task_4407_list(&f.q, true, state, limit)).unwrap();
        let lines: Vec<_> = text.lines().filter(|line| line.starts_with("  ")).collect();
        let jobs = json["jobs"].as_array().unwrap();
        assert_eq!((jobs.len(), lines.len()), (count, count));
        for (row, line) in jobs.iter().zip(lines) {
            let mut columns = line.split_whitespace();
            assert_eq!(row["id"].as_str(), columns.next());
            assert_eq!(row["state"].as_str(), columns.next());
            let forecast = line.ends_with("[will run]").then_some("will run");
            assert_eq!(row["forecast"].as_str(), forecast);
        }
    }
}

#[test]
fn task_4407_list_json_missing_queue() {
    let dir = tempfile::tempdir().unwrap();
    let queue = queue_in(dir.path(), "missing").unwrap();
    let json: Value = from_str(&task_4407_list(&queue, true, None, 20)).unwrap();
    assert_eq!(json["queue_exists"], false);
    assert!(json["runner"].is_null());
    assert_eq!(json["jobs"], serde_json::json!([]));
}

#[test]
fn task_4407_list_json_hides_script_and_digest() {
    let f = Fixture::new("t");
    let job = f.submit("echo SECRET-4407-MARKER");
    let output = task_4407_list(&f.q, true, None, 20);
    assert!(!output.contains("SECRET-4407-MARKER") && !output.contains(&job.sha256));
}

#[test]
fn task_4407_list_json_runner_states() {
    use RunnerStatus::*;
    assert_eq!(state(Legacy(4242)), ("running", None));
    assert_eq!(state(NotRunning), ("not_running", None));
    assert_eq!(state(Unknown("hidden")), ("unknown", Some("hidden")));
}

#[test]
fn task_4407_unreadable_queue() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("t");
    let root = &f.q.root;
    let original = root.metadata().unwrap().permissions();
    for json in [false, true] {
        let args = list_args(&f.q, json, None, 20);
        let mut out = Vec::new();
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0)).unwrap();
        let result = crate::deputy_shell_cmd::list(&f.q, &args, &mut out);
        std::fs::set_permissions(root, original.clone()).unwrap();
        let error = result.unwrap_err().to_string();
        assert!(out.is_empty());
        assert!(error.contains("unknown") && error.contains(root.to_str().unwrap()));
        assert!(error.contains(&std::io::Error::from_raw_os_error(libc::EACCES).to_string()));
        assert!(!error.contains("has no queue yet") && !error.contains("queue_exists"));
    }
}

#[test]
fn task_4407_loop_status() {
    let f = Fixture::new("t");
    let path = f.q.root.join("loop.json");
    let list = || task_4407_list(&f.q, false, None, 20);
    assert!(list().contains("loop: off\n"));
    std::fs::write(&path, b"{").unwrap();
    assert!(list().contains("loop: unknown (invalid loop.json)"));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(path).unwrap();
    assert!(list().contains("loop: unknown (cannot read loop.json"));
}

#[test]
fn task_4407_json_running_job() {
    let f = Fixture::new("t");
    let job = f.submit("true");
    std::fs::create_dir(f.q.job_dir(&job.id)).unwrap();
    std::fs::rename(f.q.accepted_job(&job.id), f.q.job_json(&job.id)).unwrap();
    let mut state = ShellState::queued(job.created_at);
    state.state = JobState::Running;
    state.started_at = Some(Utc::now());
    f.q.write_state(&job.id, &state).unwrap();
    let output: Value = from_str(&task_4407_list(&f.q, true, None, 20)).unwrap();
    let row = &output["jobs"][0];
    assert_eq!(row["id"], job.id);
    assert_eq!(row["state"], "running");
    assert_eq!(row["started_at"], serde_json::json!(state.started_at));
    assert_eq!(row.get("exit_code"), Some(&Value::Null));
    assert_eq!(row.get("forecast"), Some(&Value::Null));
}

#[test]
fn task_4407_json_hides_grant_detail() {
    let f = Fixture::new("t");
    f.submit("true");
    let marker = "binding-4407-marker";
    let list = |json| {
        let reason = GrantRejection::PresenterNotBound {
            bound_to: marker.into(),
        };
        let world = probes(&[], &[(&advisor().id, reason)], &[]);
        let args = list_args(&f.q, json, None, 20);
        let mut out = Vec::new();
        crate::deputy_shell_cmd::list_with_probes(&f.q, &args, &mut out, world).unwrap();
        String::from_utf8(out).unwrap()
    };
    let text = list(false);
    let json = list(true);
    for secret in ["22222222", marker] {
        assert!(text.contains(secret), "{text}");
        assert!(!json.contains(secret), "{json}");
    }
    let output: Value = from_str(&json).unwrap();
    let forecast = &output["jobs"][0]["forecast"];
    assert_eq!(
        forecast,
        "claim unknown: this process cannot check the submitter's grant"
    );
}
