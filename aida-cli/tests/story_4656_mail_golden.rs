// trace:STORY-4656 | ai:codex
// Exclude purge --delete, purge --restore, sync and retention activate (durable changes),
// wake-run without --once and wake-service (watchers and service management).
// Refresh only with AIDA_TEST_WRITE_MAIL_GOLDEN=1.
use aida_core::{exec_context::Environment, mailbox, proc_identity::ProcIdentity};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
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
        // trace:STORY-4656 | ai:codex
        ("clean", "migrate --dry-run", true),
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
        // trace:STORY-4656 | ai:codex
        ("send-twin", "send --to writer --thread twin hello"),
        ("send-root", "send --to writer --thread root-001 hello"),
        ("send-absent", "send --to writer --thread absent hello"),
        // trace:STORY-4656 | ai:codex
        ("retract-deleted", "retract reply-001"),
        ("delete-retracted", "delete reply-001"),
        ("read-deleted", "read reply-001"),
        ("thread-deleted", "thread reply-001"),
        ("read-retracted", "read reply-001"),
        ("thread-retracted", "thread reply-001"),
        ("read-disposed", "read root-001"),
        ("read-disposed-json", "read root-001 --json"),
        ("read-archive-miss", "read absent"),
        ("thread-archive-miss", "thread absent"),
        ("purge-archive", "purge --archive"),
        ("purge-list", "purge --list"),
        ("purge-list-json", "purge --list --json"),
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
        // trace:STORY-4656 | ai:codex
        ("ambiguous-recipient", "send --to writer hello"),
        ("broadcast", "send --broadcast hello"),
        ("second-refused", "send --broadcast you"),
        (
            "second-allowed",
            "send --broadcast you --allow-second-person",
        ),
        (
            "urgent-request",
            "send --to writer --urgent --intent request hello",
        ),
        (
            "intent-file",
            "send --to writer --intent invalid --body-file missing",
        ),
    ] {
        cases.push((name.into(), args.into()));
    }
    for verb in ["retract", "delete"] {
        for case in ["disabled", "sibling"] {
            cases.push((format!("{verb}-{case}"), format!("{verb} reply-001")));
        }
        cases.push((format!("{verb}-foreign"), format!("{verb} root-001")));
    }
    for verb in ["read", "thread", "retract", "delete", "reply"] {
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

fn seed(root: &Path, name: &str) {
    fs::create_dir(root.join("home")).unwrap();
    for args in [
        "init -q -b main",
        "-c user.name=test -c user.email=test@example.test commit --allow-empty -qm seed",
        "worktree add -q -b aida-store .aida-store",
        "worktree add -q -b sibling sibling",
    ] {
        if args.contains("sibling") && !name.ends_with("-sibling") {
            continue;
        }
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
    let config = if name.ends_with("-disabled") {
        "[mailbox]\nallow_retract = false\nallow_delete = false\n"
    } else {
        ""
    };
    fs::write(root.join(".aida/config.toml"), config).unwrap();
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
        let reply = id == "reply-001";
        let msg = serde_json::from_value(serde_json::json!({
            "id":id,"thread_id":if parent.is_some() {"root-001"} else {id},
            "from":from,"to":{"kind":"agent","agent":to},"in_reply_to":parent,
            "timestamp":1735689600000_i64+n as i64*60000,"body":body,
            "intent":if body.ends_with('?') {"request"} else {"fyi"},
            "deleted":reply && name.ends_with("-deleted"),
            "retracted":id=="twin-a" || (reply && name.ends_with("-retracted")),"archived":id=="twin-b"
        }))
        .unwrap();
        let sibling = root.join("sibling");
        let root = if reply && sibling.exists() {
            &sibling
        } else {
            root
        };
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

// trace:STORY-4656 | ai:codex
fn capture(name: &str, args: &str, tz: &str) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let hint = name.contains("-archive-");
    let archive = hint || args.starts_with("purge --archive") || args.starts_with("purge --list");
    let root = if archive {
        fs::create_dir(&project).unwrap();
        &project
    } else {
        tmp.path()
    };
    seed(root, name);
    // Corruption hides the source from logical reads. Exercise it separately.
    if args.starts_with("list ") || name.starts_with("migrate-") || name == "damaged" {
        fs::write(mailbox::local_mailbox_dir(root).join("damaged.json"), "{").unwrap();
    }
    if name == "ambiguous-recipient" {
        let path = root.join(".aida/agents/reader.toml");
        let row = fs::read_to_string(&path).unwrap();
        fs::write(path, row.replace("name = 'reader'", "name = 'writer'")).unwrap();
    }
    if name == "warning" {
        fs::write(root.join(".aida/agents/broken.toml"), "[").unwrap();
    }
    let mut home = root.join("home");
    if archive {
        home = tmp.path().join("home");
        fs::rename(root.join("home"), &home).unwrap();
    }
    let mailbox = || {
        let mut cmd = command(root);
        cmd.env("HOME", &home).env("TZ", tz).arg("mailbox");
        if name.ends_with("-foreign") {
            cmd.env("USER", "operator");
        }
        cmd
    };
    let setup = if name.starts_with("read-disposed") {
        Some("disposition root-001 declined --reason busy")
    } else if hint || args.starts_with("purge --list") {
        Some("purge --archive")
    } else {
        None
    };
    if let Some(args) = setup {
        let setup = mailbox().args(args.split_whitespace()).output().unwrap();
        assert!(setup.status.success(), "{setup:?}");
    }
    let mut child = mailbox()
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
        let s = mark_pid(&mark_age(&mark_time(&mark_id(&s))), pid);
        if name.starts_with("clean-") {
            mark_migration(&s)
        } else if archive && !hint {
            mark_archive(&s, tmp.path())
        } else {
            s
        }
    };
    format!(
        "$ aida mailbox {args}\nexit {}\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- end ---\n",
        out.status.code().unwrap(),
        normalize(out.stdout),
        normalize(out.stderr)
    )
}

// Only the message lines use local time. Both zones share every other golden.
fn is_local(name: &str) -> bool {
    matches!(
        name.rsplit_once('-'),
        Some((
            "inbox" | "archived" | "person" | "no-limit" | "read" | "thread",
            "human" | "toon"
        )) | Some(("read" | "thread", "deleted" | "retracted" | "disposed"))
    )
}

fn golden_path(name: &str, tz: &str) -> PathBuf {
    let suffix = if is_local(name) && tz != "UTC" {
        "-kolkata"
    } else {
        ""
    };
    Path::new(DIR).join(format!("{name}{suffix}.golden"))
}

const ZONES: [&str; 2] = ["UTC", "Asia/Kolkata"];
const PARTS: usize = 6;

// Every sixth case, so that no single test takes long.
fn golden_part(part: usize) {
    let write = Environment::capture().var("AIDA_TEST_WRITE_MAIL_GOLDEN") == Ok("1");
    if write {
        fs::create_dir_all(DIR).unwrap();
    }
    let mut ran = 0;
    for (name, args) in cases().into_iter().skip(part).step_by(PARTS) {
        for tz in ZONES {
            let path = golden_path(&name, tz);
            let actual = capture(&name, &args, tz);
            if write && (tz == "UTC" || is_local(&name)) {
                fs::write(&path, &actual).unwrap();
            }
            compare(&path, &actual);
        }
        ran += 1;
    }
    assert!(ran > 0, "part {part} has no case");
}

macro_rules! golden_parts {
    ($($name:ident = $part:literal),*) => {
        $(#[test]
        fn $name() {
            golden_part($part);
        })*

        #[test]
        fn golden_parts_cover_every_case() {
            let parts: Vec<usize> = vec![$($part),*];
            assert_eq!(parts, (0..PARTS).collect::<Vec<_>>(), "a part has no test");
        }
    };
}
golden_parts!(
    golden_0 = 0,
    golden_1 = 1,
    golden_2 = 2,
    golden_3 = 3,
    golden_4 = 4,
    golden_5 = 5
);

#[test]
fn golden_files_are_all_used() {
    let mut used = BTreeSet::new();
    for (name, _) in cases() {
        for tz in ZONES {
            let first = used.insert(golden_path(&name, tz));
            assert_eq!(first, tz == "UTC" || is_local(&name), "{name}");
        }
    }
    for entry in fs::read_dir(DIR).unwrap() {
        let path = entry.unwrap().path();
        assert!(used.contains(&path), "unused golden {}", path.display());
    }
}

fn compare(path: &Path, actual: &str) {
    let expected = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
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

// trace:STORY-4656 | ai:codex
fn hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn quoted(s: &str) -> Option<&str> {
    s.strip_prefix('"')?.strip_suffix('"')
}

fn mark_migration(s: &str) -> String {
    let s = field(s, "\"sampled_at\": ", "<SAMPLED_AT>", |v| {
        quoted(v).is_some_and(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok())
    });
    let s = field(
        &s,
        "\"source_fingerprint\": ",
        "<SOURCE_FINGERPRINT>",
        |v| quoted(v).is_some_and(hash),
    );
    field(&s, "mailbox snapshot ", "<SOURCE_FINGERPRINT>", hash)
}

#[test]
fn migration_boundaries() {
    let t = "2025-01-01T00:00:00+00:00";
    let h = "a".repeat(64);
    let input = format!("\"sampled_at\": \"{t}\", \"source_fingerprint\": \"{h}\", next");
    assert_eq!(
        mark_migration(&input),
        "\"sampled_at\": <SAMPLED_AT>, \"source_fingerprint\": <SOURCE_FINGERPRINT>, next"
    );
    let bad = format!("\"sampled_at\": \"{t}x\", \"source_fingerprint\": \"{h}x\", next");
    assert_eq!(mark_migration(&bad), bad);
    assert_eq!(
        mark_migration(&format!("mailbox snapshot {h}\n")),
        "mailbox snapshot <SOURCE_FINGERPRINT>\n"
    );
}

fn mark_archive(s: &str, tmp: &Path) -> String {
    let folder = tmp.join("home/.local/share/aida/mail-archive");
    let only = |dir: &Path| {
        let mut entries = fs::read_dir(dir).unwrap();
        let path = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none());
        path
    };
    let project = only(&folder);
    let file = only(&project);
    assert!(file.is_file() && file.to_str().unwrap().ends_with(".jsonl.gz"));
    let s = s.replace(
        file.to_str().unwrap(),
        "<HOME>/.local/share/aida/mail-archive/<PROJECT_KEY>/<RUN>.jsonl.gz",
    );
    let s = field(&s, "\"identity\":", "<IDENTITY>", |v| {
        quoted(v).is_some_and(hash)
    });
    let s = field(&s, "\"project\":", "<PROJECT_KEY>", |v| {
        quoted(v) == project.file_name().unwrap().to_str()
    });
    let s = field(&s, "\"time\":", "<TIME>", |v| {
        quoted(v).is_some_and(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok())
    });
    field(&s, "written ", "<DAY>", |v| {
        chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d").is_ok()
    })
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
        mark_path("x work/p/file work/p (why) work/peer", "work/p"),
        "x <PROJECT>/file <PROJECT> (why) work/peer"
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
