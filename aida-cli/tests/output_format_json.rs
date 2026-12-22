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

// A2: `aida db status --json` is valid JSON with the human fields, also when
// the store's remote cannot be reached.
// trace:TASK-4407 | ai:claude
#[test]
fn task_4407_db_status_format_json_with_unreachable_remote() {
    let (base, repo, home) = init_repo();
    let db_status = |label: &str| {
        let out = aida(&repo, &home)
            .args(["db", "status", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{label}: {out:?}");
        let global = aida(&repo, &home)
            .args(["--format", "json", "db", "status"])
            .output();
        assert_eq!(global.unwrap().stdout, out.stdout, "{label}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{label}: not JSON ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    };
    let add = ["add", "fixture", "--type", "task", "--format", "human"];
    assert!(aida(&repo, &home).args(add).status().unwrap().success());
    let first = db_status("before remote");
    let store = first["path"].as_str().expect("path").to_string();
    let store_dir = repo.join(&store);
    assert!(
        store_dir.is_dir(),
        "store path {store} is not a folder: {first}"
    );
    let b = base.path();
    let sh = |dir: &Path, cmd: &str| git(dir, &cmd.split(' ').collect::<Vec<_>>());
    let commit = "-c user.name=t -c user.email=t@t.t commit -q --allow-empty -m";
    sh(b, "init -q --bare remote.git");
    sh(
        &store_dir,
        &format!("remote add origin {}/remote.git", b.display()),
    );
    sh(&store_dir, "push -q origin HEAD");
    let branch = first["git"]["branch"].as_str().unwrap();
    sh(b, &format!("clone -q -b {branch} remote.git other"));
    sh(&b.join("other"), &format!("{commit} remote"));
    sh(&b.join("other"), "push -q origin HEAD");
    sh(&store_dir, "fetch -q origin");
    sh(&store_dir, &format!("{commit} local"));
    sh(
        &store_dir,
        &format!("remote set-url origin {}/missing.git", b.display()),
    );

    let json = db_status("unreachable remote");
    assert_eq!(json["path"], store.as_str());
    let total = json["requirements"].as_u64().unwrap();
    assert_eq!(total, first["requirements"].as_u64().unwrap(), "{json}");
    assert_eq!(json["with_agreed_id"], 1, "{json}");
    assert_eq!(json["pending_merge_gate"], total - 1, "{json}");
    assert_eq!(
        (&json["node_id"], &json["ids_dispensed"]),
        (&"1".into(), &0.into())
    );
    let git_section = &json["git"];
    assert!(git_section["branch"].is_string(), "{json}");
    assert!(git_section["head"].is_string(), "{json}");
    assert_eq!(git_section["working_tree_clean"], true, "{json}");
    assert_eq!(git_section["remote_reachable"], false, "{json}");
    assert_eq!(git_section["ahead"], 1, "{json}");
    assert_eq!(git_section["behind"], 1, "{json}");
    assert_eq!(json["id_mode"], "distributed", "{json}");
    sh(&store_dir, "checkout -q --detach");
    let detached = db_status("detached");
    assert!(detached["git"]["ahead"].is_null() && detached["git"]["behind"].is_null());
}

// A2: a legacy store refuses both JSON spellings with a nonzero exit.
// trace:TASK-4407 | ai:claude
#[test]
fn task_4407_legacy_store_db_status_format_json_fails_closed() {
    let (_base, repo, home) = init_repo();
    let file = repo.join("legacy.db").to_str().unwrap().to_string();
    let ok = |args: &[&str]| {
        let mut cmd = aida(&repo, &home);
        cmd.arg("--file")
            .arg(&file)
            .args(args)
            .status()
            .unwrap()
            .success()
    };
    assert!(ok(&["add", "x", "--type", "task"]));
    assert!(!ok(&["db", "status", "--json"]) && !ok(&["--format", "json", "db", "status"]));
}

// A3: the help line names the command path with `--format toon` and never
// an argument value (a token must not leak).
// trace:TASK-4407 | ai:claude
#[test]
fn task_4407_no_json_projection_format_help_names_a_working_form() {
    let (_base, repo, home) = init_repo();
    let h = |args: &[&str], env| help(&repo, &home, args, env);
    let toon = "aida focus show --format toon";
    assert_eq!(h(&["--format", "json", "focus", "show"], false), toon);
    assert_eq!(h(&["focus", "show"], true), toon);
    let secret = ["github", "config", "--token", "SECRET-123"];
    assert_eq!(
        h(&[&["--format", "json"][..], &secret].concat(), false),
        "aida github config --format toon"
    );
    assert_eq!(h(&secret, true), "aida github config --format toon");
    let mut rerun = aida(&repo, &home);
    let rerun = rerun
        .env("AIDA_OUTPUT_FORMAT", "json")
        .args(toon.split(' ').skip(1));
    assert!(
        rerun.status().unwrap().success(),
        "the suggested form must run"
    );
}

fn help(repo: &Path, home: &Path, args: &[&str], env_json: bool) -> String {
    let mut cmd = aida(repo, home);
    if env_json {
        cmd.env("AIDA_OUTPUT_FORMAT", "json");
    }
    let out = cmd.args(args).output().unwrap();
    assert!(!out.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(combined.contains("has no JSON projection"), "{combined}");
    assert!(
        !combined.contains("SECRET-123"),
        "an argument value leaked:\n{combined}"
    );
    let line = combined.lines().find_map(|l| l.strip_prefix("help: "));
    line.unwrap_or_else(|| panic!("no help line:\n{combined}"))
        .to_string()
}
