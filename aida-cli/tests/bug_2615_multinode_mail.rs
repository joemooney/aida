#![cfg(target_os = "linux")]
//! Cross-node recipient admission and db sync mailbox publication.
// trace:BUG-2615 | ai:codex
use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    path: Option<std::ffi::OsString>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let fx = Self {
            _tmp: tmp,
            root,
            home,
            path: aida_core::exec_context::Environment::capture()
                .get("PATH")
                .map(std::ffi::OsStr::to_os_string),
        };
        fx.checked(Command::new("git").args(["init", "-q", "-b", "main"]));
        std::fs::write(
            fx.root.join(".git/aida-allocation.toml"),
            "version=1\nauthoritative=true\n",
        )
        .unwrap();
        fx.aida_ok(&["init", "--no-skills", "--no-hooks"]);
        fx
    }

    fn env(&self, cmd: &mut Command) {
        // Keep child inputs explicit; inherited seat/vendor state must not
        // reach these independent CLI fixtures. trace:BUG-2615 | ai:codex
        cmd.env_clear();
        if let Some(path) = &self.path {
            cmd.env("PATH", path);
        }
        cmd.current_dir(&self.root)
            .env("HOME", &self.home)
            .env("AIDA_HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("AIDA_TELEMETRY", "0")
            .env("AIDA_OS_WRAP", "0")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
    }

    fn checked(&self, cmd: &mut Command) -> Output {
        self.env(cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{cmd:?}: {}", text(&out));
        out
    }

    fn aida(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        cmd.args(args);
        self.env(&mut cmd);
        cmd.output().unwrap()
    }

    fn aida_ok(&self, args: &[&str]) -> String {
        let out = self.aida(args);
        assert!(out.status.success(), "aida {args:?}: {}", text(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn send(&self, to: &str, subject: &str) -> Output {
        self.aida(&[
            "mailbox",
            "send",
            "--to",
            to,
            "--from",
            "fixture-operator",
            "--subject",
            subject,
            "body",
        ])
    }
}

fn text(out: &Output) -> String {
    format!(
        "status={:?} stdout={} stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

// trace:BUG-2892 | ai:codex
#[test]
fn bug2892_partial_inbox_process_exit() {
    let fx = Fixture::new();
    let inbox = |flags: &[&str], code, expected: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        fx.env(&mut cmd);
        let out = cmd
            .env("AIDA_USER", "reader")
            .args(["mailbox", "inbox"])
            .args(flags)
            .output()
            .unwrap();
        let diagnostic = text(&out);
        assert_eq!(out.status.code(), Some(code), "{diagnostic}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        for &phrase in expected {
            assert!(stdout.contains(phrase), "expected {phrase:?}: {diagnostic}");
        }
        assert!(!diagnostic.contains("inbox read incomplete"));
    };
    inbox(&[], 0, &["inbox empty"]);
    let canonical = fx.store().join("mailbox");
    std::fs::create_dir_all(&canonical).unwrap();
    let oversized = canonical.join("oversized.json");
    let make_partial = || std::fs::write(&oversized, vec![0; 1024 * 1024 + 1]).unwrap();
    make_partial();
    inbox(
        &[],
        37,
        &["nothing shown", "canonical store (too many bytes)"],
    );
    inbox(&["--peek"], 0, &["nothing shown"]);
    inbox(&["--archived"], 0, &["nothing shown"]);
    let local = fx.root.join(".aida/mailbox");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(
        local.join("direct.json"),
        r#"{"id":"direct","thread_id":"direct","from":"sender","to":{"kind":"agent","agent":"reader"},"timestamp":1,"body":"receipt fixture","subject":"receipt fixture"}"#,
    )
    .unwrap();
    inbox(&["--unread"], 37, &["receipt fixture", "not marked read"]);
    inbox(&["--peek", "--unread"], 0, &["receipt fixture"]);
    std::fs::remove_file(&oversized).unwrap();
    inbox(&["--unread"], 0, &["receipt fixture"]);
    inbox(&["--unread"], 0, &["no unread mail"]);
    make_partial();
    inbox(&[], 0, &["receipt fixture"]);
}

// trace:BUG-2892 | ai:codex
#[test]
fn bug2892_inbox_groups_unchecked_receipts_without_marking() {
    let fx = Fixture::new();
    let run = |args: &[&str], code| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        fx.env(&mut cmd);
        let out = cmd.env("AIDA_USER", "reader").args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{}", text(&out));
        String::from_utf8(out.stdout).unwrap()
    };
    let inbox = |flags: &[&str], code| {
        let mut args = vec!["mailbox", "inbox"];
        args.extend_from_slice(flags);
        run(&args, code)
    };
    let local = fx.root.join(".aida/mailbox");
    let receipts = local.join(".read-receipts/reader");
    std::fs::create_dir_all(&receipts).unwrap();
    let put = |id: &str, timestamp| {
        let message = serde_json::json!({
            "id": id, "thread_id": id, "from": "sender",
            "to": {"kind": "agent", "agent": "reader"},
            "timestamp": timestamp, "body": format!("fixture {id}"),
        });
        std::fs::write(local.join(format!("{id}.json")), message.to_string()).unwrap();
    };
    let heading = "May already be read (receipts could not be checked)";
    put("mail00", 1);
    let receipt = receipts.join("mail00.txt");
    std::fs::write(&receipt, "bad receipt").unwrap();
    for (flags, code) in [
        (&[][..], 37),
        (&["--unread"][..], 37),
        (&["--peek"][..], 0),
        (&["reader"][..], 37),
    ] {
        let output = inbox(flags, code);
        let (summary, group) = output.split_once(&format!("{heading} (1)\n")).unwrap();
        assert!(summary.contains("no mail confirmed unread for reader"));
        assert!(summary.contains("mail view partial"));
        assert!(group.contains("fixture mail00"));
    }
    for flags in [&["--archived"][..], &["--all"][..], &["other"][..]] {
        assert!(!inbox(flags, 0).contains(heading));
    }
    assert!(!inbox(&["--archived"], 0).contains("mail00"));
    assert!(!run(&["mailbox", "notice"], 0).contains("mail00"));

    put("certain", 2);
    let mixed = inbox(&["--unread"], 37);
    let (normal, group) = mixed.split_once(&format!("{heading} (1)\n")).unwrap();
    assert!(normal.lines().next().unwrap().ends_with(" (1)"));
    assert!(normal.contains("fixture certain"));
    assert!(!normal.contains("fixture mail00"));
    let (rows, _) = group.split_once("not marked read").unwrap();
    assert!(rows.contains("fixture mail00") && !rows.contains("fixture certain"));
    std::fs::remove_file(receipt).unwrap();
    let recovered = inbox(&["--unread"], 0);
    assert!(recovered.lines().next().unwrap().ends_with(" (2)"));
    assert!(recovered.contains("fixture mail00"));
    assert!(!recovered.contains(heading));

    for n in 1..=22 {
        let id = format!("mail{n:02}");
        put(&id, (n + 1) / 2);
        std::fs::write(receipts.join(format!("{id}.txt")), "bad receipt").unwrap();
    }
    let capped = inbox(&["--peek", "--unread"], 0);
    let (_, group) = capped.split_once(&format!("{heading} (22)\n")).unwrap();
    let (rows, _) = group.split_once("  and 2 more\n").unwrap();
    let shown: Vec<_> = rows
        .lines()
        .map(|row| row.split_once("fixture ").unwrap().1.to_string())
        .collect();
    let expected: Vec<_> = (2..=11)
        .rev()
        .flat_map(|pair| {
            [
                format!("mail{:02}", 2 * pair - 1),
                format!("mail{:02}", 2 * pair),
            ]
        })
        .collect();
    assert_eq!(shown, expected);
}

// trace:BUG-2892 | ai:codex
#[test]
fn bug2892_empty_unread_with_truncated_history() {
    let fx = Fixture::new();
    let local = fx.root.join(".aida/mailbox");
    std::fs::create_dir_all(&local).unwrap();
    let body = "x".repeat(768 * 1024);
    for id in 0..44 {
        let message = serde_json::json!({
            "id": format!("history-{id}"), "thread_id": "history", "from": "sender",
            "to": {"kind": "agent", "agent": "reader"}, "timestamp": id,
            "archived": true, "body": body, "subject": "archived fixture",
        });
        let path = local.join(format!("history-{id}.json"));
        std::fs::write(path, message.to_string()).unwrap();
    }
    for flags in [&[][..], &["--unread"][..], &["--recent-read-tail", "0"][..]] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        fx.env(&mut cmd);
        cmd.env("AIDA_USER", "reader").args(["mailbox", "inbox"]);
        let out = cmd.args(flags).output().unwrap();
        let diagnostic = text(&out);
        let complete_discovery = diagnostic.contains("unread discovery complete");
        assert!(complete_discovery, "{diagnostic}");
        assert_eq!(out.status.code(), Some(0), "{diagnostic}");
    }
}

impl Fixture {
    fn store(&self) -> PathBuf {
        self.root.join(".aida-store")
    }

    fn lease(&self, node: &str, age_secs: i64) {
        let dir = self.store().join("coordination/leases");
        std::fs::create_dir_all(&dir).unwrap();
        let heartbeat = chrono::Utc::now() - chrono::Duration::seconds(age_secs);
        std::fs::write(
            dir.join(format!("{node}.toml")),
            format!(
                "scope = 'TASK-peer'\nnode_id = '{node}'\nheartbeat_at = '{}'\nttl_secs = 1800\n",
                heartbeat.to_rfc3339()
            ),
        )
        .unwrap();
    }

    fn without_roster() -> Self {
        let fx = Self::new();
        let roster = fx.store().join("registry/team.toml");
        if roster.exists() {
            std::fs::remove_file(roster).unwrap();
        }
        fx
    }
}

#[test]
fn bug_2615_live_node_lease_delivers_without_roster_and_expiry_refuses() {
    let fx = Fixture::without_roster();
    fx.lease("node-b", 0);
    let sent = fx.send("node-b", "live peer");
    assert!(sent.status.success(), "{}", text(&sent));
    let messages = aida_core::mailbox::read_local_messages(&fx.root).unwrap();
    let inbox = aida_core::mailbox::inbox_for("node-b", &messages);
    assert!(inbox
        .iter()
        .any(|m| m.subject.as_deref() == Some("live peer")));
    fx.lease("node-b", 3600);
    let refused = fx.send("node-b", "expired peer");
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("aida team set-role --role <ROLE> node-b")
            && !text(&refused).contains("aida team add"),
        "{}",
        text(&refused)
    );
}

#[test]
fn bug_2615_author_only_identity_refuses() {
    let fx = Fixture::without_roster();
    // A canonical object's author is not enrollment evidence.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.args(["add", "--type", "bug", "--title", "Authored by peer"]);
    fx.env(&mut cmd);
    cmd.env("AIDA_USER", "author-only");
    let added = cmd.output().unwrap();
    assert!(added.status.success(), "{}", text(&added));
    let refused = fx.send("author-only", "not enrolled");
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("aida team set-role --role <ROLE> author-only")
            && !text(&refused).contains("aida team add"),
        "{}",
        text(&refused)
    );
    assert!(
        text(&refused).contains("live node lease"),
        "{}",
        text(&refused)
    );
}

#[test]
fn bug_2615_db_sync_push_publishes_mailbox_to_remote() {
    let fx = Fixture::without_roster();
    fx.lease("node-b", 0);
    let sent = fx.send("node-b", "publish this");
    assert!(sent.status.success(), "{}", text(&sent));
    let remote = fx._tmp.path().join("remote.git");
    fx.checked(
        Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(&remote),
    );
    fx.checked(
        Command::new("git")
            .arg("-C")
            .arg(fx.store())
            .args(["remote", "add", "origin"])
            .arg(&remote),
    );
    fx.aida_ok(&["db", "sync", "--push"]);
    let branch = fx.checked(
        Command::new("git")
            .arg("-C")
            .arg(fx.store())
            .args(["branch", "--show-current"]),
    );
    let branch = String::from_utf8(branch.stdout).unwrap();
    let tree = fx.checked(Command::new("git").arg("--git-dir").arg(&remote).args([
        "ls-tree",
        "-r",
        "--name-only",
        branch.trim(),
        "mailbox/",
    ]));
    assert!(
        !tree.stdout.is_empty(),
        "mailbox missing from pushed commit"
    );
    let paths = String::from_utf8(tree.stdout).unwrap();
    let mut found = false;
    for path in paths.lines() {
        let blob = fx.checked(
            Command::new("git")
                .arg("--git-dir")
                .arg(&remote)
                .args(["show", &format!("{}:{path}", branch.trim())]),
        );
        found |= String::from_utf8_lossy(&blob.stdout).contains("publish this");
    }
    assert!(found, "pushed mailbox must contain the sent payload");
}
