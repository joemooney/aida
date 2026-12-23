//! Real doctor JSON -> substrate failure -> advisor due-route coverage.
// trace:TASK-2347 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
const JOB: &str = "aida-codex-mail-fixture-health";
const THREAD: &str = "01a1700b-717d-71f2-b7e0-0569b05f3dee";
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        for path in [&root, &home, &state] {
            fs::create_dir(path).unwrap();
        }
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let f = Self {
            _temp: temp,
            root,
            home,
            state,
        };
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["commit", "--allow-empty", "-qm", "project"],
            vec!["checkout", "-q", "--orphan", "aida-store"],
            vec!["commit", "--allow-empty", "-qm", "store"],
            vec!["checkout", "-q", "main"],
            vec!["worktree", "add", "-q", ".aida-store", "aida-store"],
        ] {
            assert!(f.command(true, &args).output().unwrap().status.success());
        }
        fs::create_dir(f.root.join(".aida")).unwrap();
        fs::write(f.root.join(".aida/config.toml"), format!(
            "[store]\nmode='distributed'\nstore_path='.aida-store'\n[schedule]\nmin_gap='1s'\n[[schedule.jobs]]\nname='{JOB}'\ncommand='doctor check codex-mail-wake --fail-on-findings'\nevery='15m'\nenabled=true\n[[schedule.jobs]]\nname='{JOB}-route'\nseats=['advisor']\non=['CronJobFailed:{JOB}']\nprompt='Inspect counts and ages'\nenabled=true\n")).unwrap();
        f.write(
            &f.root.join(".aida/codex-mail-health.json"),
            serde_json::json!({"version":1,"project":f.root,"thread":THREAD,
            "state_dir":f.state,"job":JOB,"max_age_seconds":3600,"snapshot_max_age_seconds":900}),
        );
        f.snapshot(false);
        f
    }
    fn command(&self, git: bool, args: &[&str]) -> Command {
        let mut c = if git {
            test_git::git_command()
        } else {
            Command::new(env!("CARGO_BIN_EXE_aida"))
        };
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AIDA_")
                || key.to_string_lossy().starts_with("GIT_")
            {
                c.env_remove(key);
            }
        }
        c.current_dir(&self.root)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("XDG_STATE_HOME", self.home.join("state"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig"))
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("AIDA_TELEMETRY", "0");
        c
    }
    fn aida(&self, args: &[&str]) -> Output {
        self.command(false, args).output().unwrap()
    }
    fn write(&self, path: &Path, value: serde_json::Value) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fn snapshot(&self, stale: bool) {
        let now = chrono::Utc::now().timestamp() as f64;
        self.write(&self.state.join("health.json"), serde_json::json!({"version":1,"project":self.root,"thread":THREAD,
            "observed_at":now,"accepted_unacknowledged_count":u32::from(stale),"accepted_unknown_age_count":0,
            "oldest_known_notification_at":if stale { Some(now-86400.0) } else { None },"recovery_required":false}));
    }
}
#[test]
fn task_2347_real_health_routes_counts_once_and_recovers() {
    let f = Fixture::new();
    let seed = f.aida(&["schedule", "tick"]);
    assert!(
        seed.status.success(),
        "{}{}",
        String::from_utf8_lossy(&seed.stdout),
        String::from_utf8_lossy(&seed.stderr)
    );
    f.snapshot(true);
    let doctor = f.aida(&[
        "doctor",
        "check",
        "codex-mail-wake",
        "--json",
        "--fail-on-findings",
    ]);
    assert!(!doctor.status.success());
    let stderr = String::from_utf8_lossy(&doctor.stderr);
    assert!(
        stderr.contains("accepted_unacknowledged_count=1"),
        "{stderr}"
    );
    assert!(stderr.contains("recovery_required=false"));
    let run = f.aida(&["schedule", "run", JOB]);
    // schedule run reports child failure in the job ledger/stdout; the CLI
    // invocation itself succeeds after recording that outcome.
    assert!(run.status.success());
    assert!(String::from_utf8_lossy(&run.stdout).contains("failed"));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(f.aida(&["schedule", "tick"]).status.success());
    let due = f.aida(&["schedule", "due", "--seat", "advisor", "--json"]);
    assert!(due.status.success());
    let rows: serde_json::Value = serde_json::from_slice(&due.stdout).unwrap();
    let jobs = rows.as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{rows}");
    let error = jobs[0]["failure"]["error"].as_str().unwrap();
    assert!(error.contains("accepted_unacknowledged_count=1"), "{error}");
    assert!(error.contains("oldest_known_notification_age_seconds="));
    assert!(error.contains("recovery_required=false"));
    assert!(!error.contains(THREAD));
    f.snapshot(false);
    assert!(f.aida(&["schedule", "run", JOB]).status.success());
    assert!(f
        .aida(&[
            "doctor",
            "check",
            "codex-mail-wake",
            "--json",
            "--fail-on-findings"
        ])
        .status
        .success());
}

// trace:BUG-2909 | ai:codex
#[test]
fn bug_2909_scheduled_doctor_preserves_base_result_on_probe_timeout() {
    use std::{
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };
    let f = Fixture::new();
    let systemctl = f.home.join("systemctl");
    fs::write(&systemctl, r#"#!/bin/sh
[ "$PROBE_MODE" != empty ] || exit 0
case "$2:$3" in
    list-unit-files:*) printf 'aida-mail-wake-a.service enabled\naida-mail-wake-b.service enabled\naida-mail-wake-c.service enabled\n' ;;
    is-active:aida-mail-wake-a.service) printf 'active\n' ;;
    is-active:*) [ "$PROBE_MODE" != hang ] || exec /bin/sleep 12 ;;
    show:-p) printf 'MainPID=%s\n' "$PPID" ;;
    *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700)).unwrap();
    let link_dir = f.home.join(".local/bin");
    fs::create_dir_all(&link_dir).unwrap();
    std::os::unix::fs::symlink("/bin/false", link_dir.join("aida")).unwrap();
    let doctor = |mode| {
        f.command(
            false,
            &[
                "doctor",
                "check",
                "codex-mail-wake",
                "--json",
                "--fail-on-findings",
            ],
        )
        .env("AIDA_SCHEDULE_CHILD", "1")
        .env("PROBE_MODE", mode)
        .env(
            "PATH",
            std::env::join_paths([f.home.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap(),
        )
        .output()
        .unwrap()
    };
    let completed = doctor("complete");
    assert!(completed.status.success());
    assert!(String::from_utf8_lossy(&completed.stdout).contains("running a replaced program"));
    for healthy in [true, false] {
        if !healthy {
            fs::remove_file(f.state.join("health.json")).unwrap();
        }
        let base = doctor("empty");
        let start = Instant::now();
        let stalled = doctor("hang");
        assert!(
            start.elapsed() < Duration::from_secs(22),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(base.status.success(), healthy);
        assert_eq!(stalled.status, base.status);
        assert_eq!(stalled.stdout, base.stdout);
        let mut stderr = b"Mail-wake check was incomplete (time limit).\n".to_vec();
        stderr.extend_from_slice(&base.stderr);
        assert_eq!(stalled.stderr, stderr);
    }
}

/// What the wake unit runs, started from `/` because the folder could not be
/// entered: only a project that is gone ends it for good (79).
// trace:BUG-2995 | ai:claude
#[test]
fn bug_2995_wake_run_is_final_only_when_the_project_is_gone() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let wake_run = |project: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        cmd.env_clear().env("HOME", temp.path()).current_dir("/");
        cmd.args(["mailbox", "wake-run", "--once", "--codex", "/bin/true"]);
        cmd.arg("--project").arg(project).output().unwrap()
    };

    let gone = temp.path().join("gone");
    let out = wake_run(&gone);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(79), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with(&format!("{} is no longer an AIDA project", gone.display())));
    assert!(stderr.contains("systemctl --user disable --now aida-mail-wake-"));

    // A file where the folder, or its parent, was.
    fs::write(&gone, "").unwrap();
    for replaced in [gone.clone(), gone.join("project")] {
        assert_eq!(wake_run(&replaced).status.code(), Some(79));
    }

    // A folder that is no AIDA project.
    let locked = temp.path().join("locked");
    fs::create_dir_all(locked.join("project")).unwrap();
    assert_eq!(wake_run(&locked.join("project")).status.code(), Some(79));

    // A checkout with an attached store, but without `.aida` or a store
    // branch that could stand in for it, is a project.
    let f = Fixture::new();
    fs::remove_dir_all(f.root.join(".aida")).unwrap();
    for args in [
        &["worktree", "remove", "--force", ".aida-store"][..],
        &["branch", "-q", "-D", "aida-store"],
    ] {
        assert!(f.command(true, args).status().unwrap().success());
    }
    let mut refs = f.command(true, &["for-each-ref", "--format=%(refname)"]);
    let refs = refs.output().unwrap().stdout;
    assert_eq!(String::from_utf8(refs).unwrap(), "refs/heads/main\n");
    fs::create_dir_all(f.root.join(".aida-store/objects")).unwrap();
    // It runs in the checkout, as the unit does.
    let args = ["mailbox", "wake-run", "--once", "--codex", "/bin/true"];
    let mut cmd = f.command(false, &args);
    let out = cmd.arg("--project").arg(&f.root).output().unwrap();
    assert!(out.status.success(), "{out:?}");

    fs::create_dir(locked.join("project/.aida")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fs::metadata(locked.join("project")).is_err();
    let unreadable = wake_run(&locked.join("project"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    if denied {
        assert_eq!(unreadable.status.code(), Some(1), "{unreadable:?}");
    } else {
        eprintln!("skipped: this user (root) can read any folder");
    }
}

/// A watcher runs in a real project, and stops by itself when the project is
/// moved away while it runs.
// trace:BUG-2995 | ai:claude
#[test]
fn bug_2995_a_running_watcher_ends_when_its_project_goes_away() {
    use std::time::{Duration, Instant};
    let f = Fixture::new();
    let args = [
        "mailbox",
        "wake-run",
        "--codex",
        "/bin/true",
        "--interval",
        "1",
    ];
    let once = f.command(false, &args).arg("--once").output().unwrap();
    assert!(once.status.success(), "{once:?}");

    let mut watcher = f.command(false, &args).spawn().unwrap();
    // Taken just before the loop starts, after the check at the start.
    let serving = || {
        let projects = fs::read_dir(f.home.join("state/aida/mail-wake"));
        projects.is_ok_and(|mut all| all.any(|p| p.unwrap().path().join("serve.lock").exists()))
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut moved = false;
    let status = loop {
        if let Some(status) = watcher.try_wait().unwrap() {
            break status;
        }
        if !moved && serving() {
            fs::rename(&f.root, f.root.with_extension("moved")).unwrap();
            moved = true;
        }
        if Instant::now() > deadline {
            watcher.kill().unwrap();
            panic!("still running; moved: {moved}; {:?}", watcher.wait());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(moved, "ended before the move: {status}");
    assert_eq!(status.code(), Some(79));
}
