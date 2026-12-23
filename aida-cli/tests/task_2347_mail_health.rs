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
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        let home = base.join("home");
        let state = base.join("state");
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
        let health_root = f.root.join(".aida");
        fs::create_dir(&health_root).unwrap();
        // The health reader refuses a group-writable directory regardless of the test umask.
        fs::set_permissions(&health_root, fs::Permissions::from_mode(0o700)).unwrap();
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
    show:aida-mail-wake-a.service) printf 'LoadState=loaded\nActiveState=active\nMainPID=%s\n' "$PPID" ;;
    show:*) [ "$PROBE_MODE" != hang ] || exec /bin/sleep 12 ;;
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
    assert!(completed.status.success(), "{completed:?}");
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

/// A missing directory or lost project config stops the service for good (79).
// trace:BUG-2995 | ai:claude
// trace:BUG-2995 | ai:codex
#[test]
fn bug_2995_wake_run_is_final_only_for_an_absent_project() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let wake_run = |project: &Path, cwd: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        cmd.env_clear().env("HOME", temp.path()).current_dir(cwd);
        cmd.args([
            "mailbox",
            "wake-run",
            "--once",
            "--codex",
            "/bin/true",
            "--project",
        ]);
        cmd.arg(project).output().unwrap()
    };

    let gone = temp.path().join("gone");
    let out = wake_run(&gone, Path::new("/"));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(79), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with(&format!("{} no longer exists", gone.display())));
    assert!(stderr.contains("systemctl --user disable --now aida-mail-wake-"));

    // A file where the folder, or its parent, was.
    fs::write(&gone, "").unwrap();
    for replaced in [gone.clone(), gone.join("project")] {
        assert_eq!(wake_run(&replaced, Path::new("/")).status.code(), Some(79));
    }

    let fixture = Fixture::new();
    let before = wake_run(&fixture.root, &fixture.root);
    assert!(before.status.success(), "{before:?}");
    fs::remove_file(fixture.root.join(".aida/config.toml")).unwrap();
    let after = wake_run(&fixture.root, &fixture.root);
    assert_eq!(after.status.code(), Some(79), "{after:?}");
    let stderr = String::from_utf8(after.stderr).unwrap();
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with(&format!(
        "{} is no longer an AIDA project",
        fixture.root.display()
    )));
    assert!(stderr.contains("systemctl --user disable --now aida-mail-wake-"));

    let locked = temp.path().join("locked");
    fs::create_dir_all(locked.join("project")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let probe = fs::metadata(locked.join("project"));
    let unreadable = wake_run(&locked.join("project"), Path::new("/"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    if let Err(error) = probe {
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(unreadable.status.code(), Some(1), "{unreadable:?}");
    } else {
        eprintln!("skipped: this user (root) can read any folder");
    }
}

// trace:BUG-2995 | ai:codex
#[test]
fn bug_2995_doctor_reports_stopped_wake_units_without_healing() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let systemctl = f.home.join("systemctl");
    let calls = f.home.join("calls");
    fs::write(&systemctl, r#"#!/bin/sh
echo "$2 $3" >> "$FIXTURE_CALLS"
case "$2:$3" in
    list-unit-files:*) printf '%s\n' 'aida-mail-wake-gone\x2dproject.service enabled' 'aida-mail-wake-at-limit.service enabled-runtime' 'aida-mail-wake-inactive.service enabled' 'aida-mail-wake-retrying.service enabled' 'aida-mail-wake-disabled.service disabled' ;;
    'show:aida-mail-wake-gone\x2dproject.service') printf 'LoadState=loaded\nActiveState=failed\nResult=exit-code\nExecMainStatus=79\nNRestarts=0\n' ;;
    show:aida-mail-wake-at-limit.service) printf 'LoadState=loaded\nActiveState=failed\nResult=exit-code\nExecMainStatus=1\nNRestarts=100\n' ;;
    show:aida-mail-wake-inactive.service) printf 'LoadState=loaded\nActiveState=inactive\nNRestarts=0\n' ;;
    show:aida-mail-wake-retrying.service) printf 'LoadState=loaded\nActiveState=activating\nNRestarts=5\n' ;;
    *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700)).unwrap();
    let output = f
        .command(
            false,
            &[
                "doctor",
                "check",
                "codex-mail-wake",
                "--json",
                "--fail-on-findings",
            ],
        )
        .env("FIXTURE_CALLS", &calls)
        .env(
            "PATH",
            std::env::join_paths([f.home.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap(),
        )
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let findings = report["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 3, "{report}");
    assert_eq!(report["total"], 3);
    for finding in findings {
        assert_eq!(finding["safe_heal"], false, "{finding}");
    }
    let limit = &findings[0];
    assert_eq!(
        limit["summary"],
        "Mail-wake service aida-mail-wake-at-limit.service is stopped after 100 automatic restarts"
    );
    assert_eq!(limit["action"], "systemctl --user reset-failed aida-mail-wake-at-limit.service; systemctl --user restart aida-mail-wake-at-limit.service");
    let gone = &findings[1];
    assert!(gone["summary"]
        .as_str()
        .unwrap()
        .ends_with("because its AIDA project is gone"));
    assert!(gone["action"]
        .as_str()
        .unwrap()
        .contains(r"systemctl --user disable --now 'aida-mail-wake-gone\x2dproject.service'"));
    assert_eq!(
        findings[2]["summary"],
        "Mail-wake service aida-mail-wake-inactive.service is stopped"
    );
    assert_eq!(
        fs::read_to_string(calls).unwrap(),
        concat!(
            "list-unit-files --type=service\n",
            "show aida-mail-wake-at-limit.service\n",
            "show aida-mail-wake-gone\\x2dproject.service\n",
            "show aida-mail-wake-inactive.service\n",
            "show aida-mail-wake-retrying.service\n",
        )
    );
}
