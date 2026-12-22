// BUG-688: binary-driving e2e tests share the Linux-only gate used by the
// existing real-CLI suites.
// trace:BUG-688 | ai:claude
#![cfg(target_os = "linux")]

#[path = "support/test_git.rs"]
mod test_git;

use std::path::Path;
use std::process::Command;

fn aida(repo: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.env_clear().env("PATH", "/usr/bin:/bin");
    cmd.current_dir(repo);
    cmd.env("HOME", home);
    cmd.env("AIDA_TELEMETRY", "0");
    cmd
}

// trace:BUG-2808 | ai:codex
#[test]
fn bug_2808_review_prepare_write_format() {
    let (_base, repo, home) = init_repo();
    std::fs::write(repo.join("greet.py"), "print('hello')\n").unwrap();
    git(&repo, &["add", "greet.py"]);
    git(&repo, &["commit", "-qm", "Add greeting"]);
    for target in [Some("out.md"), Some("out.json"), None] {
        let mut cmd = aida(&repo, &home);
        cmd.args(["review", "prepare", "--commit", "HEAD", "--format", "json"]);
        cmd.args(target.into_iter().flat_map(|path| ["--write", path]));
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{target:?}: {out:?}");
        let report = target.map_or(out.stdout, |path| std::fs::read(repo.join(path)).unwrap());
        if target == Some("out.md") {
            assert!(report.starts_with(b"# AIDA Deterministic Review Preparation"));
        } else {
            let json: serde_json::Value = serde_json::from_slice(&report).unwrap();
            assert_eq!(json["mode"], "commit");
        }
    }
}

fn git(repo: &Path, args: &[&str]) {
    let status = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn init_repo() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed (exit {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
        init.status.code(),
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    (base, repo, home)
}

#[test]
fn unsupported_format_json_on_focus_errors_instead_of_silent_fallback() {
    let (_base, repo, home) = init_repo();

    let out = aida(&repo, &home)
        .args(["--format", "json", "focus", "show"])
        .output()
        .expect("run aida focus show");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "unsupported JSON must fail closed");
    assert!(
        !stdout.contains("No focus set."),
        "unsupported JSON reached the human renderer:\n{stdout}"
    );
    assert!(
        stdout.contains("has no JSON projection") || stderr.contains("has no JSON projection"),
        "--format json must explain the unsupported projection:\nstdout={stdout}\nstderr={stderr}"
    );
}

// A2: `aida db status --json` holds the human fields and the commits ahead of
// and behind origin/<branch> (null when detached); a legacy store refuses JSON.
// trace:TASK-4407 | ai:claude
#[test]
fn task_4407_db_status_format_json_counts_and_refusals() {
    let (base, repo, home) = init_repo();
    let run = |args: &[&str]| aida(&repo, &home).args(args).output().unwrap();
    let status = || {
        let local = run(&["db", "status", "--json"]);
        let global = run(&["--format", "json", "db", "status"]);
        assert!(local.status.success() && local.stdout == global.stdout);
        serde_json::from_slice::<serde_json::Value>(&local.stdout).unwrap()
    };
    let first = status();
    let store = repo.join(first["path"].as_str().unwrap());
    let branch = first["git"]["branch"].as_str().unwrap().to_string();
    let sh = |dir: &Path, cmd: &str| git(dir, &cmd.split(' ').collect::<Vec<_>>());
    let commit = "-c user.name=t -c user.email=t@t.t commit -q --allow-empty -m";
    let (b, other) = (base.path(), base.path().join("other"));
    sh(b, "init -q --bare remote.git");
    sh(&store, "remote add origin ../../remote.git");
    sh(&store, "push -q origin HEAD");
    sh(b, &format!("clone -q -b {branch} remote.git other"));
    sh(&other, &format!("{commit} remote"));
    sh(&other, "push -q origin HEAD");
    sh(&store, "fetch -q origin");
    sh(&store, &format!("{commit} local"));
    sh(&store, &format!("tag {branch} HEAD~1"));
    sh(&store, "remote set-url origin ../../missing.git");
    let json = status();
    assert_eq!(json["git"]["ahead"], 1, "{json}");
    assert_eq!(json["git"]["behind"], 1, "{json}");
    assert_eq!(json["git"]["remote_reachable"], false, "{json}");
    assert_eq!(json["id_mode"], "distributed", "{json}");
    assert_eq!(
        (&json["node_id"], &json["ids_dispensed"]),
        (&"1".into(), &0.into())
    );
    sh(&store, "checkout -q --detach");
    assert!(status()["git"]["ahead"].is_null());
    let legacy = repo.join("legacy.db");
    let ok = |args: &[&str]| {
        run(&[&["--file", legacy.to_str().unwrap()][..], args].concat())
            .status
            .success()
    };
    assert!(ok(&["add", "x", "--type", "task"]) && !ok(&["db", "status", "--json"]));
    assert!(!ok(&["--format", "json", "db", "status"]));
}
