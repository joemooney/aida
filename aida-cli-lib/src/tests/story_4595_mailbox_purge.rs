// trace:STORY-4595 | ai:claude
use super::*;
use crate::mailbox_cmd::MailboxArgs;
use crate::test_env::AmbientGuard;
use clap::Parser;
use std::cell::Cell;
use std::path::PathBuf;

thread_local! {
    static MODIFY: Cell<Option<PathBuf>> = const { Cell::new(None) };
}

pub(super) fn before_verify() {
    if let Some(path) = MODIFY.take() {
        fs::write(path, "changed").unwrap();
    }
}

fn command(root: &Path, argv: &[&str]) -> Result<String> {
    let _guard = AmbientGuard::hermetic(root, None);
    let args =
        MailboxArgs::try_parse_from(["mailbox", "purge"].into_iter().chain(argv.iter().copied()))?;
    let crate::cli::MailboxCommand::Purge(args) = args.inner else {
        unreachable!()
    };
    run(root, &root.join(".aida-store"), &args)
}

fn output(root: &Path, argv: &[&str]) -> Value {
    serde_json::from_str(&command(root, argv).unwrap()).unwrap()
}

fn fixture() -> tempfile::TempDir {
    let tmp = crate::test_git::submodule::repo();
    let store = tmp.path().join(".aida-store");
    fs::create_dir(&store).unwrap();
    crate::test_git::commit_fixture(&store);
    tmp
}

fn mail(root: &Path, id: &str, fields: Value) -> PathBuf {
    let dir = mailbox_dir(root);
    fs::create_dir_all(&dir).unwrap();
    let mut message = json!({
        "id": id, "thread_id": id, "body": "hello", "timestamp": 123,
        "from": "seat:one", "to": {"kind":"agent","agent":"seat:two"}
    });
    for (key, value) in fields.as_object().unwrap() {
        message[key] = value.clone();
    }
    let path = dir.join(format!("{id}.json"));
    fs::write(&path, message.to_string()).unwrap();
    path
}

fn archive(root: &Path) -> PathBuf {
    let text = command(root, &["--archive"]).unwrap();
    let (_, path) = text.split_once(" mails archived in ").unwrap();
    PathBuf::from(path.strip_suffix(". Nothing was deleted.").unwrap())
}

#[test]
fn story_4595_selection_and_thresholds() {
    let tmp = fixture();
    let root = tmp.path();
    let now = Utc::now().timestamp_millis();
    let first = mail(root, "a", json!({"intent":"request"}));
    let second = mail(root, "b", json!({"thread_id":"a","timestamp":456}));
    mail(root, "fresh", json!({"timestamp":now}));
    mail(root, "sibling", json!({"thread_id":"fresh","urgent":true}));
    mail(root, "urgent", json!({"urgent":true}));
    mail(root, "person", json!({"from":" PERSON:Joe "}));
    mail(
        root,
        "question",
        json!({"intent":"request","to":{"kind":"agent","agent":"Person:Joe"}}),
    );
    mail(root, "bad", json!({"timestamp":null}));
    let dir = mailbox_dir(root);
    std::os::unix::fs::symlink(&first, dir.join("link.json")).unwrap();
    let report = output(root, &["--json"]);
    assert_eq!(report["mails"], 2);
    assert_eq!(report["stay"], 7);
    assert_eq!(report["unanswered"], 1);
    assert_eq!(report["oldest"], 123);
    assert_eq!(report["newest"], 456);
    assert_eq!(
        report["bytes"],
        first.metadata().unwrap().len() + second.metadata().unwrap().len()
    );
    assert_eq!(
        report["reasons"],
        json!({"newer_mail_in_its_thread":2,"urgent_and_unread":1,"unread_from_a_person":1,
            "unanswered_question_to_a_person":1,"cannot_be_parsed":1,"unsafe_or_unreadable":1})
    );
    let text = command(root, &[]).unwrap();
    assert!(
        text.starts_with("2 old mails would be archived (2 files, "),
        "{text}"
    );
    assert!(text.contains("dated 1970-01-01 to 1970-01-01; 1 are unanswered"));
    assert!(text.contains("\n7 mails stay:\n  1: cannot be parsed\n  2: newer mail in its thread"));
    assert!(
        text.ends_with("\n  1: urgent and unread\nNothing was changed."),
        "{text}"
    );
    assert!(!text.contains('{'));
    assert_eq!(
        output(root, &["--older-than", "1970-01-01T00:00:00Z", "--json"])["mails"],
        0
    );
    assert_eq!(output(root, &["--list", "--json"]), json!([]));
    assert!(command(root, &["--delete"]).is_err());
    assert!(command(root, &["--archive", "--list"]).is_err());
    record_seen(root, "reader", &["urgent", "person"]).unwrap();
    mail(
        root,
        "answer",
        json!({"thread_id":"question","in_reply_to":"question"}),
    );
    assert_eq!(output(root, &["--json"])["mails"], 6);
}

#[test]
fn story_4595_empty_and_refusals() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    for _ in 0..2 {
        assert_eq!(output(root, &["--json"])["mails"], 0);
        assert_eq!(
            command(root, &["--archive"]).unwrap(),
            "No old mail to archive; no file was written."
        );
        fs::create_dir_all(&dir).unwrap();
    }
    mail(
        root,
        "new",
        json!({"timestamp": Utc::now().timestamp_millis()}),
    );
    assert_eq!(
        command(root, &["--archive"]).unwrap(),
        "No old mail to archive; no file was written."
    );
    assert_eq!(output(root, &["--list", "--json"]), json!([]));
    assert_eq!(command(root, &["--list"]).unwrap(), "No matching archive.");
    fs::write(dir.join(".deliveries"), b"not a directory").unwrap();
    assert!(command(root, &[]).is_err());
    fs::remove_file(dir.join(".deliveries")).unwrap();
    let store = root.join(".aida-store/mailbox");
    fs::create_dir(&store).unwrap();
    fs::write(store.join("m.json"), b"bad").unwrap();
    assert!(command(root, &[])
        .unwrap_err()
        .to_string()
        .contains("store holds mail"));
    let git = crate::test_git::submodule::git;
    let repo = store.parent().unwrap();
    git(repo, &["add", "mailbox/m.json"]);
    git(
        repo,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "user.email=t@example.test",
            "-c",
            "user.name=test",
            "commit",
            "-m",
            "mail",
        ],
    );
    fs::remove_file(store.join("m.json")).unwrap();
    assert!(command(root, &[])
        .unwrap_err()
        .to_string()
        .contains("store branch holds mail"));
    let work = root.join("sibling");
    crate::test_git::submodule::git(root, &["worktree", "add", "--detach", "sibling"]);
    assert!(command(&work, &[])
        .unwrap_err()
        .to_string()
        .contains(root.to_str().unwrap()));
    let clone = root.join("aida-seat-example");
    fs::create_dir_all(clone.join(".git")).unwrap();
    assert!(command(&clone, &[]).is_err());
}

#[test]
fn story_4595_archive_and_list() {
    let tmp = fixture();
    let root = tmp.path();
    let path = mail(root, "old", json!({"urgent":true}));
    let dir = mailbox_dir(root);
    record_seen(root, "reader", &["old"]).unwrap();
    let receipt = dir.join(".read-receipts/reader/old.txt");
    let delivery = dir.join(".deliveries/old.json");
    fs::create_dir(delivery.parent().unwrap()).unwrap();
    fs::write(&delivery, [255]).unwrap();
    for other in [".read", ".handshake"] {
        fs::create_dir(dir.join(other)).unwrap();
        fs::write(dir.join(other).join("old.txt"), "ignored").unwrap();
    }
    let first = archive(root);
    // A shared `~/.local/share/aida` is accepted; a shared archive folder is not.
    let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    let base = first.parent().unwrap().parent().unwrap();
    mode(base, 0o770).unwrap();
    let err = command(root, &["--archive"]).unwrap_err().to_string();
    assert!(err.contains("is not private"), "{err}");
    mode(base, 0o700).unwrap();
    mode(base.parent().unwrap(), 0o775).unwrap();
    let second = archive(root);
    assert_ne!(first, second);
    let list = output(root, &["--list", "old", "--json"]);
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["verified"], true);
    assert_eq!(list[0]["mails"], 1);
    assert_eq!(list[0]["oldest"], 123);
    assert_eq!(list[0]["newest"], 123);
    assert_eq!(output(root, &["--list", "other", "--json"]), json!([]));
    let text = command(root, &["--list", "old"]).unwrap();
    let today = Utc::now().format("%Y-%m-%d");
    let line = format!(": written {today}, 1 mails dated 1970-01-01 to 1970-01-01");
    assert_eq!(
        text.lines().filter(|l| l.ends_with(&line)).count(),
        2,
        "{text}"
    );
    assert_eq!(first.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        first.parent().unwrap().metadata().unwrap().mode() & 0o777,
        0o700
    );
    let data = flate2::read::GzDecoder::new(fs::File::open(&first).unwrap());
    let lines: Vec<Value> = BufReader::new(data)
        .lines()
        .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["format"], 1);
    assert_eq!(
        lines[0]["bytes"],
        path.metadata().unwrap().len() + receipt.metadata().unwrap().len() + 1
    );
    assert_eq!(lines[1]["content"], fs::read_to_string(&path).unwrap());
    assert_eq!(lines[1]["mode"], path.metadata().unwrap().mode() & 0o777);
    assert_eq!(lines[1]["mtime"], path.metadata().unwrap().mtime());
    assert_eq!(lines[2]["content"], fs::read_to_string(&receipt).unwrap());
    assert_eq!(lines[3]["base64"], true);
    assert_eq!(lines[3]["content"], "/w==");
    assert_eq!(fs::read(delivery).unwrap(), [255]);
    for (index, name) in [
        "../x",
        "/x",
        ".other/old.json",
        "old.json",
        ".deliveries/..",
    ]
    .iter()
    .enumerate()
    {
        let target = first.with_file_name(format!("bad{index}.jsonl.gz"));
        let mut gzip = GzEncoder::new(fs::File::create(&target).unwrap(), Compression::fast());
        let mut bad = lines.clone();
        bad[1]["path"] = json!(name);
        if index == 3 {
            bad[1]["sha256"] = json!("wrong");
        }
        for row in bad {
            writeln!(gzip, "{row}").unwrap();
        }
        gzip.finish().unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut bytes = fs::read(&first).unwrap();
    bytes.pop();
    fs::write(&first, bytes).unwrap();
    let list = output(root, &["--list", "--json"]);
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .filter(|r| r["verified"] == true)
            .count(),
        1
    );
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .filter(|r| r["error"].is_string() && r["verified"] == false)
            .count(),
        6
    );
    let text = command(root, &["--list"]).unwrap();
    assert!(text.contains("bad0.jsonl.gz: damaged (bad path), NOT VERIFIED"));
    assert!(text.contains("bad1.jsonl.gz: damaged (bad path)"), "{text}");
    assert!(text.contains("bad2.jsonl.gz: damaged (path outside the mail folders)"));
    assert!(text.contains("bad3.jsonl.gz: damaged (wrong hash)"));
    let folder = first.parent().unwrap();
    fs::rename(folder, root.join("backup")).unwrap();
    std::os::unix::fs::symlink(root.join("backup"), folder).unwrap();
    assert!(command(root, &["--archive"]).is_err());
    fs::remove_file(folder).unwrap();
}

#[test]
fn story_4595_changed_after_write() {
    let tmp = fixture();
    let root = tmp.path();
    MODIFY.set(Some(mail(root, "old", json!({}))));
    let err = format!("{:#}", command(root, &["--archive"]).unwrap_err());
    let rows = output(root, &["--list", "--json"]);
    assert_eq!(rows[0]["verified"], false);
    let path = rows[0]["path"].as_str().unwrap();
    assert!(path.ends_with(".unverified.jsonl.gz"));
    let hint = format!("not verified, run it again; {path} can be deleted. Nothing was deleted");
    assert!(err.contains(&hint), "{err}");
    assert!(err.contains("old.json changed"), "{err}");
    assert!(command(root, &["--list"])
        .unwrap()
        .ends_with(", NOT VERIFIED"));
}

#[test]
fn story_4595_five_thousand() {
    let tmp = fixture();
    let root = tmp.path();
    for n in 0..5000 {
        mail(root, &n.to_string(), json!({}));
    }
    let start = std::time::Instant::now();
    let path = archive(root);
    assert!(start.elapsed().as_secs() < 30);
    assert!(path.is_file());
    assert_eq!(output(root, &["--list", "--json"])[0]["mails"], 5000);
}

#[test]
fn story_4595_sibling_copy_stays_local() {
    let tmp = fixture();
    let root = tmp.path();
    let _guard = AmbientGuard::hermetic(root, None);
    let work = root.join("sibling");
    crate::test_git::submodule::git(root, &["worktree", "add", "--detach", "sibling"]);
    let main_copy = mail(root, "old", json!({}));
    let copy = mail(&work, "old", json!({}));
    let store = root.join(".aida-store");
    fs::remove_file(&main_copy).unwrap();
    aida_core::git_ops::init(&store).unwrap();
    aida_core::git_ops::configure_user(&store, "Test", "test@example.test").unwrap();
    assert_eq!(crate::digest_mailbox_to_canonical(&store, root).unwrap(), 0);
    assert_eq!(
        crate::store_push_pull::maybe_publish_mailbox_for_sync(&store, "test"),
        0
    );
    assert_eq!(
        crate::digest_mailbox_to_canonical(&store, &work).unwrap(),
        1
    );
    crate::relay_mail::reconcile_relay_runs(root).unwrap();
    super::super::mailbox_migration::report(root, &store).unwrap();
    assert!(read_local_messages(root).unwrap().is_empty());
    assert_eq!(read_canonical_messages(&store).unwrap()[0].id, "old");
    assert!(copy.exists());
    assert!(!main_copy.exists());
}

#[test]
fn story_4595_the_senders_own_receipt_is_not_a_reading() {
    let tmp = fixture();
    let root = tmp.path();
    mail(root, "p", json!({"from":"person:joe"}));
    mail(root, "u", json!({"from":"Seat:One","urgent":true}));
    record_seen(root, "person:joe", &["p"]).unwrap();
    record_seen(root, "seat:one", &["u"]).unwrap();
    let report = output(root, &["--json"]);
    assert_eq!(report["mails"], 0);
    assert_eq!(
        report["reasons"],
        json!({"unread_from_a_person":1,"urgent_and_unread":1})
    );
    record_seen(root, "seat:two", &["p", "u"]).unwrap();
    assert_eq!(output(root, &["--json"])["mails"], 2);
}

#[test]
fn story_4595_unpacked_archive_equals_every_original() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    mail(root, "old", json!({}));
    fs::set_permissions(dir.join("old.json"), fs::Permissions::from_mode(0o640)).unwrap();
    record_seen(root, "reader", &["old"]).unwrap();
    fs::create_dir_all(dir.join(".deliveries/handover")).unwrap();
    fs::write(dir.join(".deliveries/old.json"), [0, 159, 146, 150]).unwrap();
    fs::write(dir.join(".deliveries/handover/old.1.json"), "{}").unwrap();
    let archive = archive(root);
    let gzip = flate2::read::GzDecoder::new(fs::File::open(&archive).unwrap());
    let mut rows = BufReader::new(gzip).lines().skip(1);
    let mut seen = Vec::new();
    for row in rows.by_ref() {
        let row: Value = serde_json::from_str(&row.unwrap()).unwrap();
        let name = row["path"].as_str().unwrap();
        let content = row["content"].as_str().unwrap();
        let bytes = match row["base64"] == true {
            true => STANDARD.decode(content).unwrap(),
            false => content.as_bytes().to_vec(),
        };
        let original = dir.join(name);
        let meta = original.metadata().unwrap();
        assert_eq!(bytes, fs::read(&original).unwrap(), "{name}");
        assert_eq!(row["mode"], meta.mode() & 0o777, "{name}");
        assert_eq!(row["mtime"], meta.mtime(), "{name}");
        assert_eq!(row["sha256"], format!("{:x}", Sha256::digest(&bytes)));
        seen.push(name.to_owned());
    }
    seen.sort();
    let expected = [
        ".deliveries/handover/old.1.json",
        ".deliveries/old.json",
        ".read-receipts/reader/old.txt",
        "old.json",
    ];
    assert_eq!(seen, expected);
    assert_eq!(read_receipts(root, "reader").len(), 1);
}
