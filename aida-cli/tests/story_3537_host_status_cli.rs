#![cfg(target_os = "linux")]
//! `aida host status [--check]` through the real top-level CLI in a Git-store
//! project: an absent halt record is clear (exit 0), a fleet halt refuses with
//! exit 38, and a malformed record, a FIFO, a dangling link or a linked
//! coordination directory fails closed, naming the path, without blocking.
// trace:STORY-3537 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::os::unix::fs::symlink;
use std::process::Command;

const AIDA: &str = env!("CARGO_BIN_EXE_aida");

/// Run `cmd args` hermetically in `repo`; it must exit `code` and print `needle`.
fn expect(mut cmd: Command, args: &str, repo: &std::path::Path, code: i32, needle: &str) {
    cmd.args(args.split(' ')).current_dir(repo).env_clear();
    cmd.envs([("PATH", "/usr/bin:/bin"), ("USER", "fixture-human")]);
    cmd.env("HOME", repo.parent().unwrap().join("home"));
    cmd.envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_AUTHOR_NAME", "F")]);
    cmd.envs([("GIT_COMMITTER_NAME", "F"), ("EMAIL", "f@x.test")]);
    cmd.env("AIDA_TELEMETRY", "0")
        .stdin(std::process::Stdio::null());
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    let ok = out.status.code() == Some(code) && text.contains(needle);
    assert!(ok, "{:?} wanted {code} {needle:?}: {text}", out.status);
}

#[test]
fn story_3537_host_status_cli_clear_halted_and_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    for args in ["init -q -b main", "commit -q --allow-empty -m base"] {
        expect(test_git::git_command(), args, &repo, 0, "");
    }
    test_git::enroll_synthetic_home(&repo);
    let init = "init --force --no-skills --no-hooks --no-post-hooks --no-agent-config --no-roles";
    expect(Command::new(AIDA), init, &repo, 0, "");
    let (check, store) = ("host status --check", repo.join(".aida-store"));
    let fleet = store.join("coordination/host-halt-fleet.toml");
    expect(Command::new(AIDA), check, &repo, 0, "not halted");

    let rec = "version = 1\nscope = 'fleet'\nactor = 'operator'\nreason = 'incident 42'\n";
    std::fs::create_dir_all(fleet.parent().unwrap()).unwrap();
    std::fs::write(&fleet, format!("{rec}started_at = '2026-12-14T00:00:00Z'")).unwrap();
    let halted = "all hosts halted by operator since 2026-12-14T00:00:00Z: incident 42";
    expect(Command::new(AIDA), check, &repo, 38, halted);
    let shown = format!("HALTED: {halted}");
    expect(Command::new(AIDA), "host status", &repo, 0, &shown);

    let unreadable = format!("halt state unreadable at {}/coordination/", store.display());
    let refused = |case: &str| {
        eprintln!("case: {case}");
        expect(Command::new(AIDA), check, &repo, 38, &unreadable);
        let _ = std::fs::remove_file(&fleet);
    };
    std::fs::write(&fleet, rec).unwrap();
    refused("malformed");
    let fifo = fleet.to_str().unwrap();
    expect(Command::new("mkfifo"), fifo, &repo, 0, "");
    refused("fifo");
    let outside = &root.join("outside");
    symlink(outside, &fleet).unwrap();
    refused("dangling link");
    std::fs::rename(store.join("coordination"), outside).unwrap();
    symlink(outside, store.join("coordination")).unwrap();
    refused("linked coordination directory");
}
