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
