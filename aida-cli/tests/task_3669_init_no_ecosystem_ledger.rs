#![cfg(target_os = "linux")]
//! TASK-3669: a default `aida init` does not copy AIDA's own ecosystem-watch
//! release ledger into the user's project. Driven through the real binary.
// trace:TASK-3669 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::path::Path;
use std::process::Command;

fn git(repo: &Path, args: &[&str]) {
    let out = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?} failed");
}

/// AC1: a default init in a fresh repository creates no
/// `docs/competitive-analysis/` and does not list it among its files.
#[test]
fn default_init_does_not_create_competitive_analysis_dir() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "init"]);

    let out = Command::new(env!("CARGO_BIN_EXE_aida"))
        .current_dir(&repo)
        .env("HOME", &home)
        .env("AIDA_TELEMETRY", "0")
        .env_remove("AIDA_INIT_COMMIT_SCAFFOLD")
        .env_remove("AIDA_SESSION_ROLE")
        .env_remove("AIDA_AGENT_OUTPUT")
        .env_remove("AIDA_OUTPUT_FORMAT")
        .arg("init")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run aida init");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "aida init failed:\n{stdout}\n{stderr}"
    );

    assert!(
        repo.join(".aida/config.toml").is_file(),
        "init ran and scaffolded the project"
    );
    assert!(
        !repo.join("docs/competitive-analysis").exists(),
        "a default init must not create docs/competitive-analysis/"
    );
    let combined = format!("{stdout}{stderr}");
    assert!(
        !combined.contains("competitive-analysis") && !combined.contains("release.sh"),
        "init output must not mention AIDA's own release ledger:\n{combined}"
    );
}
