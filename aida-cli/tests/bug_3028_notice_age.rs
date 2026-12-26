// trace:BUG-3028 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;
use std::{fs, process::Command};

#[test]
fn hygiene() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut git = test_git::git_command();
    let init = git.current_dir(root).args(["init", "-q"]);
    assert!(init.status().unwrap().success());
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        cmd.env_clear().current_dir(root).env("HOME", root);
        cmd.env("PATH", "/usr/bin:/bin");
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let dir = root.join(".aida/mailbox");
    fs::create_dir_all(&dir).unwrap();
    let body = r#"{"id":"a","thread_id":"t","from":"schedule","from_source":"explicit","to":{"kind":"broadcast"},"timestamp":1700000000000,"body":"test"}"#;
    let seat = body.replace("\"a\"", "\"b\"");
    let seat = seat.replace("explicit", "agent_name");
    fs::write(dir.join("a.json"), body).unwrap();
    fs::write(dir.join("b.json"), &seat).unwrap();
    let read = |name| fs::read_to_string(dir.join(name)).unwrap();
    assert!(!run(&["session", "hygiene"]).contains("notices"));
    assert_eq!(read("a.json"), body);
    assert_eq!(read("b.json"), seat);
    let config = "[mailbox]\narchive_automatic_notices=true";
    fs::write(root.join(".aida/config.toml"), config).unwrap();
    let dry = run(&["session", "hygiene", "--dry-run"]);
    assert!(dry.contains("notices   : would archive 1, 0 left\n"));
    assert_eq!(read("a.json"), body);
    assert_eq!(read("b.json"), seat);
    fs::write(dir.join("bad.json"), "bad").unwrap();
    let out = run(&["session", "hygiene"]);
    assert!(out.contains("notices   : archived 1, 0 left, 1 unreadable\n"));
    assert!(read("a.json").contains("\"archived\": true"));
    assert_eq!(read("b.json"), seat);
    assert_eq!(read("bad.json"), "bad");
}
