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
    // Seat mail without a delivery record leaves the check incomplete.
    let last = "Nothing was changed.\nNot everything could be checked: some mail counted to be archived may still be needed, so more may have to stay.\n";
    assert!(text.ends_with(last), "{text}");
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

/// Every file below `dir` but `.read`: bytes, mode, file time in nanoseconds.
fn files_below(dir: &std::path::Path) -> std::collections::BTreeMap<String, (Vec<u8>, u32, i64)> {
    let mut found = std::collections::BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(folder) = todo.pop() {
        for entry in fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() {
                if path != dir.join(".read") {
                    todo.push(path);
                }
                continue;
            }
            let name = path
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let time = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
            found.insert(name, (fs::read(&path).unwrap(), meta.mode() & 0o777, time));
        }
    }
    found
}

#[cfg(unix)]
#[test]
fn story_4595_restore_real_binary_brings_old_mail_back_as_it_was() {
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
    let run = |args: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aida"));
        child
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
        child.output().unwrap()
    };
    let invoke = |args: &[&str]| {
        let out = run(args);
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
    let mails = || {
        let entries = fs::read_dir(&dir).into_iter().flatten();
        let entries = entries.map(|e| e.unwrap().path());
        let mut all: Vec<_> = entries
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        all.sort();
        all
    };
    let send = |body: &str| {
        let before = mails();
        invoke(&["mailbox", "send", "--to", "person:mail-test", body]);
        let after = mails();
        let path = after.into_iter().find(|p| !before.contains(p)).unwrap();
        // From a seat, so that the reader's own sending marks nothing.
        let mut m: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        m["from"] = "seat:one".into();
        fs::write(&path, m.to_string()).unwrap();
        path
    };
    let read = send("read before");
    invoke(&["mailbox", "inbox"]);
    let unread = send("nobody read this");
    let text = send("Grüße zu STORY-b6b1278890774ef993d2ebc327862470-7");
    let id = |p: &std::path::Path| p.file_stem().unwrap().to_string_lossy().into_owned();
    // Old mail: the time is the only field changed after the reading.
    for path in [&read, &unread, &text] {
        let mut m: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        m["timestamp"] = 123.into();
        fs::write(path, m.to_string()).unwrap();
    }
    use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
    let holder = RecipientUuid::parse("01a2ba9c-c816-79c1-adf4-255aae9bdcc0").unwrap();
    let cohort = DeliverySidecar::cohort(&id(&read), "advisor", 1, &[holder]);
    let record = dir.join(format!(".deliveries/{}.json", id(&read)));
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(&record, serde_json::to_vec(&cohort).unwrap()).unwrap();
    let handover = dir.join(format!(
        ".deliveries/handover/{}.01a2ba9c-c816-79c1-adf4-255aae9bdcc0.json",
        id(&read)
    ));
    fs::create_dir_all(handover.parent().unwrap()).unwrap();
    let record = serde_json::json!({"delivery_id": "handover-1", "message_id": id(&read),
        "recipient_uuid": "01a2ba9c-c816-79c1-adf4-255aae9bdcc0",
        "run_uuid": "01a2ba9c-c816-79c1-adf4-255aae9bdcc0", "handover_of": "original"});
    fs::write(&handover, record.to_string()).unwrap();
    let unread_now = || invoke(&["mailbox", "inbox", "--unread", "--peek", "--format", "toon"]);
    let shown = unread_now();
    let (old, new) = ("read before", "nobody read this");
    assert!(!shown.contains(old) && shown.contains(new), "{shown}");
    invoke(&["mailbox", "purge", "--archive"]);
    let list = invoke(&["mailbox", "purge", "--list", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&list).unwrap();
    let archive = rows[0]["path"].as_str().unwrap().to_owned();
    assert_eq!(rows[0]["mails"], 3, "{rows}");
    let ids = [id(&read), id(&unread), id(&text)];
    let before = files_below(&dir);
    let owned: Vec<_> = before
        .keys()
        .filter(|k| ids.iter().any(|i| k.contains(i.as_str())))
        .cloned()
        .collect();
    assert!(owned.len() >= 5, "{owned:?}");
    assert!(
        owned.iter().any(|k| k.starts_with(".read-receipts/")),
        "{owned:?}"
    );
    assert!(
        owned
            .iter()
            .any(|k| k.starts_with(".deliveries/") && !k.contains("handover")),
        "{owned:?}"
    );
    let away = tmp.path().join("away");
    fs::create_dir(&away).unwrap();
    for (n, name) in owned.iter().enumerate() {
        fs::rename(dir.join(name), away.join(n.to_string())).unwrap();
    }
    let events = root.join(".aida/events.jsonl");
    let logged = fs::read(&events).unwrap_or_default();
    let out = invoke(&["mailbox", "purge", "--restore", &archive]);
    let first = format!(
        "3 mails restored ({} files); 0 files were already there;",
        owned.len()
    );
    assert!(out.starts_with(&first), "{out}");
    assert!(out.ends_with("its seat can be reminded of it.\n"), "{out}");
    let back = files_below(&dir);
    for name in &owned {
        let (bytes, mode, time) = &before[name];
        let (b, m, t) = &back[name];
        assert_eq!(
            (b, m, t / 1_000_000_000),
            (bytes, mode, time / 1_000_000_000),
            "{name}"
        );
    }
    let shown = unread_now();
    assert!(!shown.contains(old), "{shown}");
    assert!(
        shown.contains(new) && shown.contains("Grüße zu STORY-"),
        "{shown}"
    );
    assert_eq!(fs::read(&events).unwrap_or_default(), logged, "no event");
    // A second run changes no byte and no file time.
    let exact = files_below(&dir);
    let out = invoke(&["mailbox", "purge", "--restore", &archive]);
    assert!(out.starts_with("0 mails restored (0 files); "), "{out}");
    assert_eq!(files_below(&dir), exact);
    // Archived again, the same lines; an unknown ID is refused.
    invoke(&["mailbox", "purge", "--archive"]);
    let refused = run(&["mailbox", "purge", "--restore", &archive, "--id", "nope"]);
    assert!(!refused.status.success());
    assert_eq!(files_below(&dir), exact);
    let list = invoke(&["mailbox", "purge", "--list", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&list).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let lines = |path: &str| {
        let out = Command::new("gzip").args(["-dc", path]).output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        text.lines().skip(1).map(str::to_owned).collect::<Vec<_>>()
    };
    let (a, b) = (
        rows[0]["path"].as_str().unwrap(),
        rows[1]["path"].as_str().unwrap(),
    );
    assert_eq!(lines(a).len(), owned.len());
    assert_eq!(lines(a), lines(b));
}
