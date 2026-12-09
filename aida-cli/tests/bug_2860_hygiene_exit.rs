// trace:BUG-2860 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;
use aida_core::exec_context::Environment;
use std::{fs, path::Path, process::Command};

fn fixture_command(mut cmd: Command, root: &Path) -> Command {
    cmd.env_clear()
        .current_dir(root)
        .env("PATH", Environment::capture().get("PATH").unwrap())
        .env("HOME", root.join("home"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_OUTPUT_FORMAT", "toon")
        .env("RUST_LIB_BACKTRACE", "1")
        .env("NO_COLOR", "1");
    cmd
}

fn run_hygiene(keep_cursor: bool) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    fs::create_dir(root.join("home")).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "--allow-empty", "-qm", "project"],
        &["checkout", "-q", "--orphan", "aida-store"],
        &["commit", "--allow-empty", "-qm", "store"],
        &["checkout", "-q", "main"],
        &["worktree", "add", "-q", ".aida-store", "aida-store"],
    ] {
        let out = fixture_command(test_git::git_command(), root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
    fs::create_dir(root.join(".aida")).unwrap();
    fs::write(
        root.join(".aida/config.toml"),
        "[store]\nmode='distributed'\nstore_path='.aida-store'\n\
         [[schedule.jobs]]\nname='session-hygiene'\ncommand='session hygiene'\n\
         every='1h'\nenabled=true\n",
    )
    .unwrap();
    if keep_cursor {
        fs::create_dir(root.join(".aida/hygiene-reap-cursor")).unwrap();
    }
    let out = fixture_command(Command::new(env!("CARGO_BIN_EXE_aida")), root)
        .args(["schedule", "run", "session-hygiene"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    repo
}

fn recorded_status(root: &Path) -> serde_json::Value {
    let state = fs::read(root.join(".aida/schedule-state.json")).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
    state["tasks"]["session-hygiene"]["last_status"].clone()
}

#[test]
fn bug_2860_hygiene_exit_clean() {
    let repo = run_hygiene(false);
    assert_eq!(recorded_status(repo.path()), 0);
}

#[test]
fn bug_2860_hygiene_exit_names_kept_cursor() {
    let repo = run_hygiene(true);
    assert_eq!(recorded_status(repo.path()), 1);
    let log = fs::read_to_string(repo.path().join(".aida/schedule.log")).unwrap();
    let last = log.lines().last().unwrap();
    let diagnostic = "session reap could not write cursor";
    assert!(last.contains(diagnostic), "{log}");
    assert!(last.contains(".aida/hygiene-reap-cursor"), "{log}");
    assert!(last.contains("remove anything at the cursor path"), "{log}");
}
