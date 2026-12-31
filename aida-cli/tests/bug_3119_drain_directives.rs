// trace:BUG-3119 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;

use serde_json::{json, Value};
use std::{fs, process::Command, time::Instant};

struct Project(tempfile::TempDir);

impl Project {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::create_dir_all(tmp.path().join("repo/.aida")).unwrap();
        assert!(test_git::git_command()
            .env_clear()
            .env("HOME", home)
            .current_dir(tmp.path().join("repo"))
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        Self(tmp)
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.0.path().join("repo/.aida").join(name), contents).unwrap();
    }

    fn status(&self, args: &[&str]) -> String {
        let start = Instant::now();
        let out = Command::new(env!("CARGO_BIN_EXE_aida"))
            .current_dir(self.0.path().join("repo"))
            .env_clear()
            .env("HOME", self.0.path().join("home"))
            .env("PATH", "/usr/bin:/bin")
            .args(["drain", "status"])
            .args(args)
            .output()
            .unwrap();
        eprintln!("status {args:?} took {:?}", start.elapsed());
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.status(&["--json"])).unwrap()
    }

    fn check_pending(&self, status: &str) {
        self.write("worker.cmd", "drain batch:b\nexit\n");
        let agent = self.status(&[]);
        assert!(agent.starts_with(&format!("status: {status}\n")), "{agent}");
        assert!(
            agent.ends_with(
                "\"worker directives pending\": 2\n\"worker directives next\": \"drain batch:b\"\n"
            ),
            "{agent}"
        );
        let data = self.json();
        assert_eq!(data["status"], status);
        assert_eq!(data["worker_directives_pending"], 2);
        assert_eq!(data["worker_directives_next"], "drain batch:b");
    }
}

#[test]
fn bug_3119_no_drain() {
    let project = Project::new();
    project.check_pending("none");
    assert_eq!(
        project.status(&["--format", "human"]),
        "No drain in progress.\n\n  Worker directives: 2 pending (next: drain batch:b)\n"
    );
}

#[test]
fn bug_3119_missing_and_empty() {
    let project = Project::new();
    for _ in 0..2 {
        assert_eq!(project.status(&[]), "status: none\n");
        let data = project.json();
        assert_eq!(data["worker_directives_pending"], 0);
        assert_eq!(data.get("worker_directives_next"), Some(&Value::Null));
        project.write("worker.cmd", "");
    }
}

#[test]
fn bug_3119_live_lock() {
    let project = Project::new();
    let pid = std::process::id();
    let lock = json!({
        "pid": pid,
        "pid_start_time": aida_core::liveness::process_start_identity(pid).unwrap(),
        "started_at_utc": "2026-01-01T00:00:00Z",
        "command": "drain",
        "host": "fixture"
    });
    project.write("drain.lock", &lock.to_string());
    project.check_pending("active");
}

#[test]
fn bug_3119_stale() {
    let project = Project::new();
    let state = json!({
        "orchestrator_pid": 99999999,
        "command": "drain",
        "mode": "single",
        "members": [],
        "started_at": "2026-01-01T00:00:00Z",
        "on_drain_complete": "exit"
    });
    project.write("drain-state.json", &state.to_string());
    project.check_pending("stale");
}

#[test]
fn bug_3119_quoted_text() {
    let project = Project::new();
    let text = r#"drain "status: active""#;
    project.write("worker.cmd", text);
    let agent = project.status(&[]);
    assert_eq!(
        agent.lines().filter(|s| s.starts_with("status:")).count(),
        1
    );
    assert_eq!(
        agent.lines().last(),
        Some(r#""worker directives next": "drain \"status: active\"""#)
    );
    assert_eq!(project.json()["worker_directives_next"], text);
}
