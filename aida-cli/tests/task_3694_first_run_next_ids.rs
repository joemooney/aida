#![cfg(target_os = "linux")]
//! The first task's next commands repeat the ID printed by `aida add`.
// trace:TASK-3694 | ai:codex

#[path = "support/test_git.rs"]
mod test_git;

use std::path::Path;
use std::process::Command;

fn run(mut command: Command, repo: &Path, home: &Path, args: &[&str]) -> String {
    let output = command
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .env("AIDA_TELEMETRY", "0")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .expect("run fixture command");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    assert!(
        output.status.success(),
        "{args:?} failed ({}):\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

fn toon_next_commands(output: &str) -> Vec<&str> {
    let (_, rows) = output
        .split_once("next[2]{cmd,to}:\n")
        .unwrap_or_else(|| panic!("missing TOON next table:\n{output}"));
    rows.lines()
        .take(2)
        .map(|row| row.trim_start().split_once(',').expect("TOON next row").0)
        .collect()
}

fn human_next_commands(output: &str) -> Vec<&str> {
    let (_, rows) = output
        .split_once("\nNext:\n")
        .unwrap_or_else(|| panic!("missing human Next block:\n{output}"));
    rows.lines()
        .map(|row| {
            let (_, command) = row.trim_start().split_once(' ').expect("next marker");
            command.split_once("   ").expect("next command and hint").0
        })
        .collect()
}

#[test]
fn first_run_next_commands_use_the_added_id_verbatim() {
    // trace:TASK-4002 | ai:codex
    assert_next_commands(false);
    assert_next_commands(true);
}

fn assert_next_commands(authoritative: bool) {
    let fixture = tempfile::tempdir().expect("fixture directory");
    let root = fixture.path().canonicalize().expect("fixture path");
    let repo = root.join("repo");
    let home = root.join("home");
    std::fs::create_dir(&repo).unwrap();
    std::fs::create_dir(&home).unwrap();

    let git = |args: &[&str]| run(test_git::git_command(), &repo, &home, args);
    git(&["init", "-q", "-b", "main"]);
    if authoritative {
        test_git::enroll_synthetic_home(&repo);
    }
    git(&["commit", "-q", "--allow-empty", "-m", "fixture"]);
    let aida = |args: &[&str]| run(Command::new(env!("CARGO_BIN_EXE_aida")), &repo, &home, args);
    aida(&[
        "--format",
        "human",
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]);
    assert!(git(&["remote"]).is_empty(), "fixture must have no upstream");

    let title = "Check first-run next commands";
    let added = aida(&[
        "--format", "toon", "add", "--type", "task", "--title", title,
    ]);
    let (id, added_title) = added
        .lines()
        .find_map(|line| line.strip_prefix("Added: "))
        .and_then(|line| line.split_once(" - "))
        .unwrap_or_else(|| panic!("missing Added line:\n{added}"));
    assert_eq!(added_title, title);
    let key = aida_core::id_identity::IdKey::parse(id).expect("valid spec ID");
    let stored_id = if authoritative {
        assert_eq!(key.prefix, "TASK");
        id.to_string()
    } else {
        assert!(key.is_node_local(), "expected a node-local ID, got {id}");
        let (prefix, rest) = id.split_once('-').unwrap();
        format!("{prefix}-{}", rest.to_ascii_lowercase())
    };
    assert_eq!(id, id.to_ascii_uppercase(), "expected an uppercase ID");

    let toon_show = aida(&["--format", "toon", "show", id, "--no-git"]);
    assert!(toon_show
        .lines()
        .any(|line| line.strip_prefix("id: ") == Some(id)));
    let human_show = aida(&["--format", "human", "show", id, "--no-git"]);
    assert!(human_show
        .lines()
        .filter_map(|line| line.strip_prefix("ID: "))
        .any(|value| value.split_whitespace().next() == Some(id)));
    let approve = format!("aida edit {id} --status approved");
    let reject = format!("aida edit {id} --status rejected");
    let expected = [approve.as_str(), reject.as_str()];
    assert_eq!(toon_next_commands(&added), expected);
    let json_show = aida(&["--format", "json", "show", id, "--no-git"]);
    let shown: serde_json::Value = serde_json::from_str(&json_show).expect("JSON show output");
    assert_eq!(shown["spec_id"], stored_id);
    assert_eq!(shown["display_id"], id);
    let json_commands: Vec<_> = shown["next"]
        .as_array()
        .expect("JSON next steps")
        .iter()
        .map(|step| step["cmd"].as_str().expect("JSON next command"))
        .collect();
    let actual = [
        ("TOON show", toon_next_commands(&toon_show)),
        ("JSON show", json_commands),
    ];
    let mismatches: Vec<_> = actual
        .iter()
        .filter(|(_, commands)| commands.as_slice() != expected)
        .collect();
    assert!(
        mismatches.is_empty(),
        "expected {expected:?} on each surface, got {mismatches:?}"
    );
    assert_eq!(human_next_commands(&human_show), expected);

    let args: Vec<_> = actual[0].1[1].split_whitespace().skip(1).collect();
    aida(&args);
    let rejected = aida(&["--format", "toon", "show", id, "--no-git"]);
    assert!(rejected.lines().any(|line| line == "status: rejected"));
}
