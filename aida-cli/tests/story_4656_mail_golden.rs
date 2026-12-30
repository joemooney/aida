// trace:STORY-4656 | ai:codex
// Exclude purge --delete, purge --restore, sync and retention activate (durable changes),
// wake-run without --once and wake-service (watchers and service management).
// Refresh only with AIDA_TEST_WRITE_MAIL_GOLDEN=1.
use aida_core::{exec_context::Environment, mailbox, proc_identity::ProcIdentity};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/story_4656");

// This CLI takes BODY positionally. Keep its --body, --limit, inbox JSON and
// archive/gc --dry-run diagnostics alongside successful supported invocations.
fn cases() -> Vec<(String, String)> {
    let mut cases = Vec::new();
    for (name, args, json) in [
        ("list", "list", true),
        ("inbox", "inbox", false),
        ("person", "inbox Mira", false),
        ("archived", "inbox --archived", false),
        ("no-limit", "inbox --no-limit", false),
        ("limit", "inbox --limit 1", false),
        ("notice", "notice", false),
        ("read", "read root-001", true),
        ("thread", "thread root-001", false),
        ("latency", "latency --for advisor", true),
        ("retention", "retention prune --dry-run", true),
        ("archive-noop", "archive twin-b", false),
        ("archive-unread", "archive root-001", false),
        ("archive", "archive read-001", false),
        ("gc", "gc --older-than 30d", false),
        ("purge", "purge", true),
        ("wake", "wake-snapshot --recipient advisor", true),
        ("retract", "retract reply-001", false),
        ("delete", "delete reply-001", false),
        (
            "disposition",
            "disposition root-001 declined --reason busy",
            true,
        ),
        ("migrate", "migrate --dry-run", true),
        ("hello", "hello", false),
    ] {
        for fmt in ["human", "toon"] {
            cases.push((format!("{name}-{fmt}"), format!("{args} --format {fmt}")));
        }
        if json {
            cases.push((format!("{name}-json"), format!("{args} --json")));
        }
    }
    for (name, args) in [
        ("damaged", "inbox"),
        ("inbox-json", "inbox --json"),
        ("inbox-format-json", "inbox --format json"),
        ("archive-trial", "archive --dry-run read-001"),
        ("gc-trial", "gc --dry-run"),
        ("wake-once", "wake-run --once --codex /bin/false"),
        ("agent", "send --to writer hello"),
        ("role", "send --to implementer --body-file note.txt"),
        ("send-person", "send --to person:Mira --stdin"),
        ("body-option", "send --to writer --body hello"),
        ("reply", "send --in-reply-to root-001 thanks"),
        ("short", "send --in-reply-to roo thanks"),
        ("unknown-recipient", "send --to nobody hello"),
        ("no-recipient", "send hello"),
        ("intent", "send --to writer --intent invalid hello"),
        (
            "warning",
            "send --to implementer --intent invalid hello --format human",
        ),
        ("empty", "send --to writer --stdin"),
        ("missing-body", "send --to writer"),
        ("missing-file", "send --to writer --body-file missing"),
        ("two-faults", "send --to nobody --body-file missing"),
    ] {
        cases.push((name.into(), args.into()));
    }
    for verb in ["read", "thread", "retract", "reply"] {
        for id in ["absent", "twin"] {
            let args = if verb == "reply" {
                format!("send --in-reply-to {id} thanks")
            } else {
                format!("{verb} {id}")
            };
            cases.push((format!("{verb}-{id}"), args));
        }
    }
    cases
}

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.current_dir(root)
        .env_clear()
        .envs([
            ("PATH", "/usr/bin:/bin"),
            ("TZ", "UTC"),
            ("AIDA_USER", "reader"),
            ("AIDA_SESSION_ROLE", "advisor"),
            ("AIDA_AGENT_NAME", "reader"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ])
        .env("HOME", root.join("home"))
        .env("AIDA_STORE", root.join(".aida-store"));
    cmd
}

fn seed(root: &Path) {
    fs::create_dir(root.join("home")).unwrap();
    for args in [
        "init -q -b main",
        "-c user.name=test -c user.email=test@example.test commit --allow-empty -qm seed",
        "worktree add -q -b aida-store .aida-store",
    ] {
        let out = Command::new("git")
            .current_dir(root)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    fs::create_dir(root.join(".aida")).unwrap();
    fs::write(root.join(".aida/config.toml"), "").unwrap();
    fs::create_dir(root.join(".aida-store/objects")).unwrap();
    fs::write(root.join("note.txt"), "Hello\nfrom a file.\n").unwrap();
    let registry = root.join(".aida-store/registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("team.toml"), "[members]\nMira = []\n").unwrap();
    let agents = root.join(".aida/agents");
    fs::create_dir_all(agents.join("handles")).unwrap();
    fs::write(agents.join("handles/writer.toml"),"handle = 'writer'\nrecipient_id = 'e41c8996-1c49-4081-a5d3-f15987495d62'\nagent_type = 'codex'\nreserved_at = '2025-01-01T00:00:00Z'\nregistry_id = 'writer'\n").unwrap();
    let identity = ProcIdentity::capture(std::process::id()).unwrap();
    for (name, role) in [("reader", "advisor"), ("writer", "implementer")] {
        fs::write(agents.join(format!("{name}.toml")),format!(
            "id = '{name}'\nagent_type = 'codex'\npid = {}\npid_namespace = {}\npid_start = '{}'\nname = '{name}'\nrole = '{role}'\nstarted_at = '2025-01-01T00:00:00Z'\nlast_active_at = '2025-01-01T00:00:00Z'\nworktree_path = '{}'\nsource = 'agent-launcher'\n",
            identity.pid,identity.pidns_inode,identity.legacy().start,root.display())).unwrap();
    }
    for (n, (id, from, to, parent, body)) in [
        ("read-001", "writer", "reader", None, "Already seen"),
        ("root-001", "writer", "reader", None, "Review this?"),
        ("reply-001", "reader", "writer", Some("root-001"), "Reading"),
        (
            "last-001",
            "writer",
            "advisor",
            Some("reply-001"),
            "Any news?",
        ),
        ("twin-a", "writer", "reader", None, "Withdrawn"),
        ("twin-b", "writer", "reader", None, "Filed"),
        ("ask-001", "writer", "Mira", None, "Which colour?"),
    ]
    .into_iter()
    .enumerate()
    {
        let msg = serde_json::from_value(serde_json::json!({
            "id":id,"thread_id":if parent.is_some() {"root-001"} else {id},
            "from":from,"to":{"kind":"agent","agent":to},"in_reply_to":parent,
            "timestamp":1735689600000_i64+n as i64*60000,"body":body,
            "intent":if body.ends_with('?') {"request"} else {"fyi"},
            "retracted":id=="twin-a","archived":id=="twin-b"
        }))
        .unwrap();
        mailbox::write_local_message_quiet(root, &msg).unwrap();
    }
    let dir = mailbox::local_mailbox_dir(root);
    fs::create_dir_all(dir.join(".read")).unwrap();
    fs::write(dir.join(".read/reader.txt"), "1735689600000").unwrap();
}

#[test]
fn subcommands() {
    let tmp = tempfile::tempdir().unwrap();
    let out = command(tmp.path())
        .args(["mailbox", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let help = String::from_utf8(out.stdout).unwrap();
    let cases = cases();
    let commands = help
        .split_once("Commands:\n")
        .unwrap()
        .1
        .split_once("\n\n")
        .unwrap()
        .0;
    assert!(commands.lines().any(|line| line.starts_with("  inbox ")));
    for line in commands.lines() {
        let Some(word) = line.strip_prefix("  ").filter(|s| !s.starts_with(' ')) else {
            continue;
        };
        let verb = word.split_whitespace().next().unwrap();
        assert!(
            matches!(verb, "sync" | "wake-service" | "help")
                || cases
                    .iter()
                    .any(|(_, args)| args.split_whitespace().next() == Some(verb)),
            "uncovered mailbox command {verb}"
        );
    }
}

fn capture(name: &str, args: &str) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root);
    // Corruption hides the source from logical reads. Exercise it separately.
    if matches!(args.split_whitespace().next(), Some("list" | "migrate")) || name == "damaged" {
        fs::write(mailbox::local_mailbox_dir(root).join("damaged.json"), "{").unwrap();
    }
    if name == "warning" {
        fs::write(root.join(".aida/agents/broken.toml"), "[").unwrap();
    }
    let mut child = command(root)
        .arg("mailbox")
        .args(args.split_whitespace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if name == "send-person" {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"Hello from stdin\n")
            .unwrap();
    }
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    let normalize = |bytes| {
        let text = String::from_utf8(bytes).unwrap();
        let s = mark_path(&text, root.to_str().unwrap());
        mark_pid(&mark_age(&mark_time(&mark_id(&s))), pid)
    };
    format!(
        "$ aida mailbox {args}\nexit {}\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- end ---\n",
        out.status.code().unwrap(),
        normalize(out.stdout),
        normalize(out.stderr)
    )
}

#[test]
fn golden() {
    let write = Environment::capture().var("AIDA_TEST_WRITE_MAIL_GOLDEN") == Ok("1");
    let dir = Path::new(DIR);
    if write {
        fs::create_dir_all(dir).unwrap();
    }
    let mut used = BTreeSet::new();
    for (name, args) in cases() {
        let path = dir.join(format!("{name}.golden"));
        assert!(used.insert(path.clone()));
        let actual = capture(&name, &args);
        if write {
            fs::write(&path, &actual).unwrap();
        }
        let expected =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut wanted = expected.split_inclusive('\n');
        let mut got = actual.split_inclusive('\n');
        for n in 1.. {
            let line = wanted.next();
            assert_eq!(line, got.next(), "{} line {n}", path.display());
            if line.is_none() {
                break;
            }
        }
    }
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        assert!(used.contains(&path), "unused golden {}", path.display());
    }
}
// Consume a complete field only. Keep its delimiters and the rest of the line verbatim.
fn field(s: &str, key: &str, mark: &str, valid: impl Fn(&str) -> bool) -> String {
    let Some((before, tail)) = s.split_once(key) else {
        return s.into();
    };
    let n = tail.find([' ', ',', '}', '\n', ')']).unwrap_or(tail.len());
    let (value, rest) = tail.split_at(n);
    if valid(value) {
        format!("{before}{key}{mark}{rest}")
    } else {
        s.into()
    }
}
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn mark_age(s: &str) -> String {
    let s = field(s, "\"oldest_unread_age_ms\": ", "<AGE_MS>", digits);
    let s = field(&s, "oldest ", "<AGE>", |v| {
        v.strip_suffix('h')
            .and_then(|dh| dh.split_once('d'))
            .is_some_and(|(d, h)| digits(d) && digits(h))
    });
    s.split_inclusive('\n')
        .map(|line| {
            if let Some((before, last)) = line.rsplit_once(" ago") {
                if let Some((prefix, age)) = before.rsplit_once(' ') {
                    if age.strip_suffix(['s', 'm', 'h', 'd']).is_some_and(digits) {
                        return format!("{prefix} <AGE> ago{last}");
                    }
                }
            }
            line.to_string()
        })
        .collect()
}
#[test]
fn age_boundaries() {
    assert_eq!(
        mark_age("one 3m ago two\noldest 727d2h next\noldest 3d4hours"),
        "one <AGE> ago two\noldest <AGE> next\noldest 3d4hours"
    );
    assert_eq!(
        mark_age("\"oldest_unread_age_ms\": 123, next"),
        "\"oldest_unread_age_ms\": <AGE_MS>, next"
    );
}
fn mark_time(s: &str) -> String {
    let s = field(s, "\"cutoff\":", "<CUTOFF>", digits);
    let s = field(&s, "\"recorded_at\":", "<NOW>", digits);
    field(&s, "; recorded: ", "<NOW>", |v| {
        chrono::DateTime::parse_from_rfc3339(v).is_ok()
    })
}
#[test]
fn time_boundaries() {
    assert_eq!(
        mark_time("Disposition recorded: declined; recorded: 2025-01-01T00:00:00Z next"),
        "Disposition recorded: declined; recorded: <NOW> next"
    );
    assert_eq!(
        mark_time("{\"cutoff\":123,\"recorded_at\":124,\"oldest\":123}"),
        "{\"cutoff\":<CUTOFF>,\"recorded_at\":<NOW>,\"oldest\":123}"
    );
}
fn mark_id(s: &str) -> String {
    let valid = |v: &str| v.len() == 36 && uuid::Uuid::parse_str(v).is_ok();
    let Some((_, tail)) = s.split_once(" sent ") else {
        return s.into();
    };
    let Some(id) = tail.split_whitespace().next().filter(|v| valid(v)) else {
        return s.into();
    };
    let s = field(s, " sent ", "<ID>", valid);
    field(&s, "(thread ", "<ID>", |v| v == id)
}
#[test]
fn id_boundaries() {
    let id = "88112345-caff-4db2-8afe-abcdef123456";
    assert_eq!(
        mark_id(&format!("x sent {id} (thread {id}) next")),
        "x sent <ID> (thread <ID>) next"
    );
    assert_eq!(
        mark_id(&format!("x sent {id} (thread root-001)")),
        "x sent <ID> (thread root-001)"
    );
}
fn mark_path(s: &str, root: &str) -> String {
    s.replace(&format!("{root}/"), "<PROJECT>/")
        .replace(&format!("{root} ("), "<PROJECT> (")
}
#[test]
fn path_boundaries() {
    assert_eq!(
        mark_path("x /tmp/p/file /tmp/p (why) /tmp/peer", "/tmp/p"),
        "x <PROJECT>/file <PROJECT> (why) /tmp/peer"
    );
}
fn mark_pid(s: &str, pid: u32) -> String {
    field(s, "pid ", "<PID>", |v| v == pid.to_string())
}
#[test]
fn pid_boundaries() {
    assert_eq!(mark_pid("pid 42 next 42", 42), "pid <PID> next 42");
    assert_eq!(mark_pid("pid 420 next", 42), "pid 420 next");
}
