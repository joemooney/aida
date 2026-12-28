//! STORY-4615: `aida schedule status` shows an extension job of the person's
//! own file with its resolved program and arguments, quoted, text and JSON.
// trace:STORY-4615 | ai:claude
#![cfg(unix)]
#[path = "support/test_git.rs"]
mod test_git;
use aida_core::exec_context::Environment;
use std::os::unix::fs::PermissionsExt;
use std::{fs, path::Path, process::Command};

fn fixture_command(mut cmd: Command, root: &Path) -> Command {
    cmd.env_clear()
        .current_dir(root)
        .env("PATH", Environment::capture().get("PATH").unwrap())
        // Beside the project: a home inside the checkout is not personal.
        .env("HOME", root.with_file_name("home"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("AIDA_TELEMETRY", "0")
        .env("NO_COLOR", "1");
    cmd
}

fn status(root: &Path, json: bool) -> String {
    let mut cmd = fixture_command(Command::new(env!("CARGO_BIN_EXE_aida")), root);
    cmd.args(["schedule", "status"]);
    if json {
        cmd.arg("--json");
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn story_4615_status_shows_the_extension_quoted() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path().canonicalize().unwrap().join("project");
    fs::create_dir(&root).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "--allow-empty", "-qm", "project"],
        &["checkout", "-q", "--orphan", "aida-store"],
        &["commit", "--allow-empty", "-qm", "store"],
        &["checkout", "-q", "main"],
        &["worktree", "add", "-q", ".aida-store", "aida-store"],
    ] {
        let out = fixture_command(test_git::git_command(), &root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
    let (home, bin) = (root.with_file_name("home/.aida"), root.join("tools"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(root.join(".aida")).unwrap();
    fs::create_dir_all(&bin).unwrap();
    for dir in [&root, &root.with_file_name("home"), &home, &bin] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let program = bin.join("aida-release(v2)");
    // Never started here: status only checks it.
    fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        root.join(".aida/config.toml"),
        "[store]\nmode='distributed'\nstore_path='.aida-store'\n\
         [[schedule.jobs]]\nname = \"plain\"\ncommand = \"doctor\"\nevery = \"1d\"\n",
    )
    .unwrap();
    let file = home.join("schedule.toml");
    fs::write(
        &file,
        format!(
            "[[schedule.jobs]]\nname = \"cleanup\"\nextension = \"{}\"\n\
             args = [\"--base\", \"release(v2)\", \"red\\u001b[31m\"]\n\
             project = \"{}\"\nevery = \"1d\"\nenabled = true\n",
            program.display(),
            root.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

    let text = status(&root, false);
    let want = format!(
        "'{}' --base 'release(v2)' 'red\\u{{1b}}[31m'",
        program.display()
    );
    assert!(text.contains(&want), "{text}");
    assert!(
        !text.contains('\u{1b}'),
        "a control character reached the terminal raw"
    );

    let rows: serde_json::Value = serde_json::from_str(&status(&root, true)).unwrap();
    let rows = rows.as_array().unwrap();
    let job = rows.iter().find(|r| r["name"] == "cleanup").unwrap();
    assert_eq!(job["source"], "global");
    assert_eq!(job["status"], "due");
    assert_eq!(job["extension"]["path"], program.display().to_string());
    assert_eq!(
        job["extension"]["args"],
        serde_json::json!(["--base", "release(v2)", "red\u{1b}[31m"])
    );
    // A job without an extension keeps today's row.
    let plain = rows.iter().find(|r| r["name"] == "plain").unwrap();
    assert!(plain.get("extension").is_none() && plain.get("note").is_none());

    // The program deleted between two reads: shown with its reason.
    fs::remove_file(&program).unwrap();
    let rows: serde_json::Value = serde_json::from_str(&status(&root, true)).unwrap();
    let job = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "cleanup")
        .unwrap()
        .clone();
    assert_eq!(job["status"], "invalid");
    assert!(job["problem"]
        .as_str()
        .unwrap()
        .contains("(program not found)"));
}
