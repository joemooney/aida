// trace:STORY-4595 | ai:claude
#![cfg(unix)]

mod support;
#[path = "support/test_git.rs"]
mod test_git;

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

#[cfg(unix)]
#[test]
fn story_4595_real_binary_under_open_umask() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let home = tmp.path().join("home");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&home).unwrap();
    let git = |args: &[&str]| {
        let result = test_git::git_command()
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.email=test@example.test",
        "-c",
        "user.name=test",
        "commit",
        "-qm",
        "seed",
        "--allow-empty",
    ]);
    let invoke = |args: &[&str]| {
        let mut child = Command::new("sh");
        child
            .args([
                "-c",
                "umask 000\nexec \"$@\"",
                "sh",
                env!("CARGO_BIN_EXE_aida"),
            ])
            .args(args)
            .current_dir(&root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("AIDA_USER", "mail-test")
            .env("AIDA_TELEMETRY", "0");
        if root.join(".aida/config.toml").exists() {
            let grant =
                support::ensure_seat_for(&home, &root, "mail-test", "advisor", &[]).unwrap();
            child
                .env("AIDA_SESSION_GRANT", grant)
                .env("AIDA_SESSION_ROLE", "advisor");
        }
        let out = child.output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    invoke(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]);
    let dir = root.join(".aida/mailbox");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("sample.json");
    let original = r#"{"id":"sample","thread_id":"t","timestamp":123,"body":"old","from":"seat:one","to":{"kind":"broadcast"}}"#;
    fs::write(&file, original).unwrap();
    // Urgent mail that only a stranger has marked stays.
    let urgent = r#"{"id":"urgent","thread_id":"u","timestamp":123,"body":"old","from":"seat:one","to":{"kind":"agent","agent":"lane-bot"},"urgent":true}"#;
    fs::write(dir.join("urgent.json"), urgent).unwrap();
    fs::create_dir_all(dir.join(".read-receipts/stranger")).unwrap();
    fs::write(dir.join(".read-receipts/stranger/urgent.txt"), "1").unwrap();
    let report = invoke(&["mailbox", "purge", "--json"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&report).unwrap()["mails"],
        1
    );
    let text = invoke(&["mailbox", "purge", "--older-than", "1d"]);
    assert!(
        text.starts_with("1 old mails would be archived (1 files, "),
        "{text}"
    );
    assert!(text.contains("; nobody has read 1 of them.\n"), "{text}");
    assert!(text.contains("\n  1: urgent and unread\n"), "{text}");
    assert!(text.ends_with("Nothing was changed.\n"), "{text}");
    let base = home.join(".local/share/aida/mail-archive");
    assert!(!base.exists());
    let output = invoke(&["mailbox", "purge", "--archive"]);
    let list = invoke(&["mailbox", "purge", "--list", "sample", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&list).unwrap();
    let path = std::path::Path::new(rows[0]["path"].as_str().unwrap());
    assert!(path.starts_with(&base));
    assert!(output.contains(&format!(
        "1 mails archived in {}. Nothing was deleted.",
        path.display()
    )));
    assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        path.parent().unwrap().metadata().unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(base.metadata().unwrap().mode() & 0o777, 0o700);
    assert_eq!(fs::read_to_string(file).unwrap(), original);
    let listed = invoke(&["mailbox", "purge", "--list"]);
    assert!(
        listed.starts_with(&format!("{}: written ", path.display())),
        "{listed}"
    );
    assert!(
        listed.ends_with(", 1 mails dated 1970-01-01 to 1970-01-01\n"),
        "{listed}"
    );
    // A question sent to an enrolled person is stored under the bare name.
    let registry = root.join(".aida-store/registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(
        registry.join("team.toml"),
        "[members]\njoe = [\"advisor\"]\n",
    )
    .unwrap();
    invoke(&[
        "mailbox",
        "send",
        "--to",
        "person:joe",
        "--intent",
        "request",
        "Which one?",
    ]);
    let sent = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
    let sent = sent.filter(|p| p.extension().is_some_and(|e| e == "json"));
    let known = ["sample.json", "urgent.json"].map(|n| dir.join(n));
    let question = sent.into_iter().find(|p| !known.contains(p)).unwrap();
    let mut q: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&question).unwrap()).unwrap();
    assert_eq!(q["to"]["agent"], "joe", "{q}");
    // Old enough for the purge: the time is the only field changed.
    q["timestamp"] = 123.into();
    fs::write(&question, q.to_string()).unwrap();
    let reasons = || {
        let report = invoke(&["mailbox", "purge", "--json"]);
        serde_json::from_str::<serde_json::Value>(&report).unwrap()["reasons"].clone()
    };
    assert_eq!(reasons()["unanswered_question_to_a_person"], 1);
    let answer = |from: &str| {
        let reply = serde_json::json!({"id":"answer","thread_id":q["thread_id"],"timestamp":123,
            "body":"this one","from":from,"in_reply_to":q["id"],"to":{"kind":"agent","agent":"seat:x"}});
        fs::write(dir.join("answer.json"), reply.to_string()).unwrap();
    };
    answer("seat:stranger");
    assert_eq!(
        reasons()["unanswered_question_to_a_person"],
        1,
        "a stranger"
    );
    answer("joe");
    assert!(reasons().get("unanswered_question_to_a_person").is_none());
}
