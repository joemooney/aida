// trace:STORY-4595 | ai:claude
use super::*;
use crate::mailbox_cmd::MailboxArgs;
use crate::test_env::AmbientGuard;
use clap::Parser;
use std::cell::{Cell, RefCell};

type Hook = Option<(&'static str, Box<dyn FnOnce()>)>;

thread_local! {
    static HOOK: RefCell<Hook> = const { RefCell::new(None) };
    /// The archive limit of this test thread; a test makes it small.
    pub(super) static SMALL_LIMIT: Cell<u64> = const { Cell::new(LIMIT) };
}

/// Runs the change a test set for this stage of `--archive`, once.
pub(super) fn hook(stage: &str) {
    let due = HOOK.with_borrow(|h| h.as_ref().is_some_and(|(s, _)| *s == stage));
    if due {
        (HOOK.take().unwrap().1)();
    }
}

fn at(stage: &'static str, change: impl FnOnce() + 'static) {
    HOOK.set(Some((stage, Box::new(change))));
}

/// The tests share one HOME and so one archive folder: the test that makes
/// it shared holds this for writing; every other command holds it for reading.
static ARCHIVE_MODE: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn command(root: &Path, argv: &[&str]) -> Result<String> {
    let _shared = ARCHIVE_MODE.read().unwrap_or_else(|e| e.into_inner());
    command_alone(root, argv)
}

fn command_alone(root: &Path, argv: &[&str]) -> Result<String> {
    command_env(root, &[], argv)
}

fn command_env(root: &Path, env: &[(&'static str, Option<&str>)], argv: &[&str]) -> Result<String> {
    let _guard = AmbientGuard::hermetic_and(root, None, env);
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
    people(tmp.path(), "[members]\njoe = [\"advisor\"]\n");
    tmp
}

/// The team roster of the store: the catalog of people.
fn people(root: &Path, roster: &str) {
    let registry = root.join(".aida-store/registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("team.toml"), roster).unwrap();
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

/// The holder of `seat:two`: a delivery record names it, its receipt reads.
const HOLDER: &str = "01a2ba9c-c816-79c1-adf4-255aae9bdcc0";

fn holder_read(root: &Path, id: &str, read: bool) {
    use aida_core::mailbox_delivery::{DeliverySidecar, RecipientUuid};
    let holder = RecipientUuid::parse(HOLDER).unwrap();
    let sidecar = DeliverySidecar::cohort(id, "seat:two", 1, &[holder.clone()]);
    let path = mailbox_dir(root).join(format!(".deliveries/{id}.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&sidecar).unwrap()).unwrap();
    if read {
        record_seen(root, &holder.receipt_key(), &[id]).unwrap();
    }
}

fn reasons(root: &Path) -> Value {
    output(root, &["--json"])["reasons"].clone()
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
    assert_eq!(
        report["unanswered"],
        json!({"between_seats":1,"person_to_seat":0,"to_everybody":0})
    );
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
    assert!(
        text.contains("dated 1970-01-01 to 1970-01-01; nobody has read 2 of them.\n"),
        "{text}"
    );
    assert!(text.contains(
        "\nUnanswered requests: 1 between seats, 0 from a person to a seat, 0 to everybody.\n"
    ));
    assert!(text.contains("\nBy sender: seat:one 2.\n"), "{text}");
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
    // A stranger's mark is no reading; the holder's receipt is.
    record_seen(root, "reader", &["urgent", "person"]).unwrap();
    assert_eq!(output(root, &["--json"])["mails"], 2);
    holder_read(root, "urgent", true);
    holder_read(root, "person", true);
    mail(
        root,
        "answer",
        json!({"thread_id":"question","in_reply_to":"question","subject":"ANSWERED: yes"}),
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
    let path = mail(root, "old", json!({}));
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
    let selection = |root| {
        let mut report = output(root, &["--json"]);
        report.as_object_mut().unwrap().remove("cutoff");
        report
    };
    let before = selection(root);
    let first = archive(root);
    assert_eq!(selection(root), before, "archived once, same selection");
    // A shared `~/.local/share/aida` is accepted; a shared archive folder is not.
    let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    let base = first.parent().unwrap().parent().unwrap();
    let exclusive = ARCHIVE_MODE.write().unwrap_or_else(|e| e.into_inner());
    mode(base, 0o770).unwrap();
    let err = command_alone(root, &["--archive"]).unwrap_err().to_string();
    mode(base, 0o700).unwrap();
    drop(exclusive);
    assert!(err.contains("is not private"), "{err}");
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
    assert_eq!(lines[0]["format"], 2);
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
    let path = mail(root, "old", json!({}));
    at("verify", move || fs::write(path, "changed").unwrap());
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
    // Half are urgent broadcasts, each read by one reader of the many.
    let mut read = Vec::new();
    for n in 0..5000 {
        let broadcast = json!({"urgent":true,"to":{"kind":"broadcast"}});
        mail(root, &n.to_string(), [json!({}), broadcast][n % 2].clone());
        read.extend((n % 2 == 1).then(|| n.to_string()));
    }
    let ids: Vec<&str> = read.iter().map(String::as_str).collect();
    record_seen(root, "seat:three", &ids).unwrap();
    for n in 0..50 {
        record_seen(root, &format!("seat:x{n}"), &[]).unwrap();
    }
    let start = std::time::Instant::now();
    let path = archive(root);
    assert!(start.elapsed().as_secs() < 30);
    assert!(path.is_file());
    let rows = output(root, &["--list", "--json"]);
    assert_eq!(rows[0]["mails"], 5000);
    // Every mail and every receipt, each read twice, and verified.
    assert_eq!(rows[0]["files"], 7500);
    assert_eq!(rows[0]["verified"], true);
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
    assert_eq!(
        output(root, &["--json"])["mails"],
        0,
        "a seat reads by delivery"
    );
    holder_read(root, "p", true);
    holder_read(root, "u", true);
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
    let handover = format!(".deliveries/handover/old.{HOLDER}.json");
    fs::write(dir.join(&handover), "{}").unwrap();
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
        handover.as_str(),
        ".deliveries/old.json",
        ".read-receipts/reader/old.txt",
        "old.json",
    ];
    assert_eq!(seen, expected);
    assert_eq!(read_receipts(root, "reader").len(), 1);
}

#[test]
fn story_4595_seat_mail_counts_only_its_holders_receipt() {
    let tmp = fixture();
    let root = tmp.path();
    // A real mail ID, as in `.aida/mailbox`.
    let urgent = "01a2ba92-7e9b-7953-b276-426b1d18af0c";
    mail(root, urgent, json!({"urgent":true}));
    mail(root, "p", json!({"from":"person:joe"}));
    mail(root, "hidden", json!({"urgent":true,"archived":true}));
    for id in [urgent, "p", "hidden"] {
        holder_read(root, id, false);
    }
    // Two marks, both wrong: a stranger's and the sender's.
    record_seen(root, "stranger", &[urgent, "p", "hidden"]).unwrap();
    record_seen(root, "seat:one", &[urgent, "p", "hidden"]).unwrap();
    let stay = json!({"urgent_and_unread":2,"unread_from_a_person":1});
    assert_eq!(reasons(root), stay);
    holder_read(root, urgent, true);
    holder_read(root, "p", true);
    holder_read(root, "hidden", true);
    let report = output(root, &["--json"]);
    assert_eq!(report["mails"], 3, "{report}");
    assert_eq!(report["unread"], 0);
}

#[test]
fn story_4595_handle_and_role_mail_count_only_their_recipient() {
    let tmp = fixture();
    let root = tmp.path();
    mail(
        root,
        "h",
        json!({"urgent":true,"to":{"kind":"agent","agent":"lane-bot"}}),
    );
    mail(
        root,
        "r",
        json!({"urgent":true,"to":{"kind":"agent","agent":"Reviewer"}}),
    );
    // The handle's reserved recipient reads under its UUID.
    let to_bot = json!({"urgent":true,"to":{"kind":"agent","agent":"lane-bot"}});
    mail(root, "by-uuid", to_bot);
    let handles = crate::agent_handle::handles_dir(root);
    fs::create_dir_all(&handles).unwrap();
    let body = format!(
        "handle = \"lane-bot\"\nrecipient_id = \"{HOLDER}\"\nprevious_recipients = []\n\
         agent_type = \"other\"\nreserved_at = \"2026-01-01T00:00:00Z\"\n"
    );
    fs::write(handles.join("lane-bot.toml"), body).unwrap();
    record_seen(root, "stranger", &["h", "r", "by-uuid"]).unwrap();
    let marks = mailbox_dir(root).join(".read");
    fs::create_dir_all(&marks).unwrap();
    fs::write(marks.join("stranger.txt"), i64::MAX.to_string()).unwrap();
    assert_eq!(reasons(root), json!({"urgent_and_unread":3}));
    record_seen(root, "lane-bot", &["h"]).unwrap();
    assert_eq!(reasons(root), json!({"urgent_and_unread":2}));
    record_seen(root, &format!("uuid:{HOLDER}"), &["by-uuid"]).unwrap();
    assert_eq!(reasons(root), json!({"urgent_and_unread":1}));
    // The watermark lies under the cleaned name of `Reviewer`.
    fs::write(marks.join("reviewer.txt"), i64::MAX.to_string()).unwrap();
    assert_eq!(output(root, &["--json"])["mails"], 3);
}

#[test]
fn story_4595_broadcast_needs_a_reader_besides_its_sender() {
    let tmp = fixture();
    let root = tmp.path();
    mail(root, "b", json!({"urgent":true,"to":{"kind":"broadcast"}}));
    record_seen(root, "seat:one", &["b"]).unwrap();
    record_seen(root, "person:joe", &["b"]).unwrap();
    let session = format!("session:{}", "a".repeat(64));
    record_seen(root, &session, &["b"]).unwrap();
    assert_eq!(reasons(root), json!({"urgent_and_unread":1}));
    record_seen(root, "seat:three", &["b"]).unwrap();
    assert_eq!(output(root, &["--json"])["mails"], 1);
}

/// A person's mark under the bare name, or its cleaned form, is no reader.
#[test]
fn story_4595_broadcast_read_by_a_bare_person_stays() {
    let tmp = fixture();
    let root = tmp.path();
    let stays = json!({"urgent_and_unread":1});
    let roster = "[members]\njoe = [\"advisor\"]\n\"ann b\" = [\"advisor\"]\n";
    let read_by = |roster: &str, reader: &str| {
        people(root, roster);
        let id = reader.replace(' ', "-");
        let path = mail(root, &id, json!({"urgent":true,"to":{"kind":"broadcast"}}));
        record_seen(root, reader, &[&id]).unwrap();
        let reasons = reasons(root);
        fs::remove_file(path).unwrap();
        reasons
    };
    for person in ["joe", "ann b"] {
        assert_eq!(read_by(roster, person), stays, "{person}");
    }
    assert_eq!(read_by(roster, "lane-old"), json!({}));
    assert_eq!(read_by(roster, "reviewer"), json!({}));
    // Without a usable roster an unknown bare name can be a person.
    assert_eq!(read_by("[members", "lane-old"), stays);
    assert_eq!(read_by("[members", "reviewer"), json!({}));
}

#[test]
fn story_4595_question_to_a_person_closes_only_by_the_person_or_the_asker() {
    let tmp = fixture();
    let root = tmp.path();
    let to_joe = json!({"intent":"request","to":{"kind":"agent","agent":"person:joe"}});
    let question = mail(root, "q", to_joe.clone());
    let open = json!({"unanswered_question_to_a_person":1});
    let reply = |fields: Value| {
        let mut all = json!({"in_reply_to":"q"});
        all.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        mail(root, "reply", all)
    };
    for fields in [
        json!({"from":"seat:three"}),
        json!({"from":"seat:three","subject":"ANSWERED"}),
        json!({"subject":"ping"}),
        json!({"from":"person:joe","deleted":true}),
        json!({"from":"person:joe","retracted":true}),
    ] {
        let path = reply(fields.clone());
        let stay = reasons(root);
        assert_eq!(
            stay["unanswered_question_to_a_person"], 1,
            "{fields}: {stay}"
        );
        fs::remove_file(path).unwrap();
    }
    assert_eq!(reasons(root), open);
    for fields in [
        json!({"from":" Person:Joe ","to":{"kind":"agent","agent":"lane-bot"}}),
        json!({"subject":"ANSWERED: done"}),
        json!({"subject":"WITHDRAWN"}),
    ] {
        let path = reply(fields.clone());
        let stay = reasons(root);
        assert!(
            stay.get("unanswered_question_to_a_person").is_none(),
            "{fields}: {stay}"
        );
        fs::remove_file(path).unwrap();
    }
    let mut retracted = to_joe;
    retracted["retracted"] = json!(true);
    mail(root, "q", retracted);
    assert_eq!(output(root, &["--json"])["mails"], 1);
    assert!(question.exists());
}

#[test]
fn story_4595_undated_sibling_protects_its_thread() {
    let tmp = fixture();
    let root = tmp.path();
    mail(root, "old", json!({"thread_id":"t"}));
    let sibling = mail(root, "sibling", json!({"thread_id":"t","timestamp":null}));
    let thread = json!({"newer_mail_in_its_thread":1,"cannot_be_parsed":1});
    assert_eq!(reasons(root), thread);
    let undated = json!({"id":"sibling","thread_id":"t","body":"x","from":"seat:one",
        "to":{"kind":"agent","agent":"seat:two"}});
    fs::write(&sibling, undated.to_string()).unwrap();
    assert_eq!(reasons(root), thread);
    fs::remove_file(sibling).unwrap();
    assert_eq!(output(root, &["--json"])["mails"], 1);
}

#[test]
fn story_4595_files_belong_by_their_exact_id() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    mail(root, "old", json!({}));
    let real = "01a2ba9c-c5e4-7af2-b2f9-5e0b6fd97157";
    mail(root, real, json!({}));
    record_seen(root, "reader", &["old", "old.other", real]).unwrap();
    let receipts = dir.join(".read-receipts/reader");
    fs::write(receipts.join("old.other.txt"), "1").unwrap();
    let handover = dir.join(".deliveries/handover");
    fs::create_dir_all(&handover).unwrap();
    for name in [
        format!("old.{HOLDER}.json"),
        format!("old.other.{HOLDER}.json"),
        "old.1.json".into(),
        format!("{real}.{HOLDER}.json"),
    ] {
        fs::write(handover.join(name), "{}").unwrap();
    }
    fs::write(dir.join(".deliveries/old.other.json"), "{}").unwrap();
    let _guard = AmbientGuard::hermetic(root, None);
    let rows = select(root, &root.join(".aida-store"), 1000).unwrap().1;
    let mut paths: Vec<_> = rows.iter().map(|r| r["path"].as_str().unwrap()).collect();
    paths.sort();
    let expected = [
        format!(".deliveries/handover/{real}.{HOLDER}.json"),
        format!(".deliveries/handover/old.{HOLDER}.json"),
        format!(".read-receipts/reader/{real}.txt"),
        ".read-receipts/reader/old.txt".into(),
        format!("{real}.json"),
        "old.json".into(),
    ];
    assert_eq!(paths, expected);
}

#[test]
fn story_4595_read_marks_refuse_a_link_or_a_pipe_at_once() {
    let tmp = fixture();
    let root = tmp.path().to_path_buf();
    mail(&root, "old", json!({}));
    let marks = mailbox_dir(&root).join(".read");
    assert_eq!(output(&root, &["--json"])["mails"], 1, "no .read folder");
    fs::create_dir_all(&marks).unwrap();
    let check = |root: PathBuf| {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = select(&root, &root.join(".aida-store"), 1000).map(|_| ());
            send.send(result.map_err(|e| format!("{e:#}"))).unwrap();
        });
        receive
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("blocked")
    };
    assert_eq!(
        output(&root, &["--json"])["mails"],
        1,
        "an empty .read folder"
    );
    let link = marks.join("seat_two.txt");
    fs::write(root.join("elsewhere"), i64::MAX.to_string()).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere"), &link).unwrap();
    let err = check(root.clone()).unwrap_err();
    assert!(
        err.contains(&format!("read mark {} refused", link.display())),
        "{err}"
    );
    fs::remove_file(&link).unwrap();
    let pipe = std::ffi::CString::new(marks.join("seat_three.txt").to_str().unwrap());
    assert_eq!(unsafe { libc::mkfifo(pipe.unwrap().as_ptr(), 0o600) }, 0);
    let err = check(root.clone()).unwrap_err();
    assert!(err.contains("seat_three.txt refused"), "{err}");
    fs::remove_file(marks.join("seat_three.txt")).unwrap();
    fs::rename(&marks, root.join("marks")).unwrap();
    std::os::unix::fs::symlink(root.join("marks"), &marks).unwrap();
    let err = check(root).unwrap_err();
    assert!(err.contains("is a link or not your folder"), "{err}");
}

#[test]
fn story_4595_absolute_limit_both_sides() {
    let tmp = fixture();
    let root = tmp.path();
    let at = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let at = at.timestamp_millis();
    mail(root, "before", json!({"timestamp": at - 1}));
    mail(root, "at", json!({"timestamp": at}));
    let report = output(root, &["--older-than", "2026-01-01T00:00:00Z", "--json"]);
    assert_eq!(report["mails"], 1);
    assert_eq!(report["cutoff"], at);
    assert_eq!(report["newest"], at - 1);
}

#[test]
fn story_4595_report_counts_and_senders() {
    let tmp = fixture();
    let root = tmp.path();
    let request = |from: &str, to: Value| json!({"intent":"request","from":from,"to":to});
    let bot = json!({"kind":"agent","agent":"lane-bot"});
    mail(
        root,
        "seats",
        request("seat:one", json!({"kind":"agent","agent":"seat:two"})),
    );
    mail(root, "person", request("person:joe", bot.clone()));
    mail(
        root,
        "all",
        request("schedule", json!({"kind":"broadcast"})),
    );
    mail(root, "answered", request("seat:one", bot.clone()));
    mail(
        root,
        "answer",
        json!({"from":"lane-bot","in_reply_to":"answered","to":bot}),
    );
    record_seen(root, "lane-bot", &["person", "answer"]).unwrap();
    for (sender, n) in [
        ("release(v2)", 4),
        ("s2", 3),
        ("s3", 3),
        ("s4", 2),
        ("s5", 2),
        ("s6", 1),
    ] {
        for i in 0..n {
            mail(
                root,
                &format!("{sender}-{i}").replace(['(', ')'], "_"),
                json!({"from":sender,"to":{"kind":"agent","agent":"lane-bot"}}),
            );
        }
    }
    let report = output(root, &["--json"]);
    assert_eq!(report["mails"], 20);
    assert_eq!(
        report["unanswered"],
        json!({"between_seats":1,"person_to_seat":1,"to_everybody":1})
    );
    // `answer` from lane-bot to lane-bot: its own receipt reads nothing.
    assert_eq!(report["unread"], 19, "{report}");
    assert_eq!(
        report["partial"], true,
        "a seat mail without a delivery record"
    );
    let senders = json!({"release(v2)":4,"s2":3,"s3":3,"s4":2,"s5":2,"s6":1,
        "seat:one":2,"person:joe":1,"schedule":1,"lane-bot":1});
    assert_eq!(report["senders"], senders);
    let text = command(root, &[]).unwrap();
    assert!(text.contains("; nobody has read 19 of them.\n"), "{text}");
    let counts =
        "\nUnanswered requests: 1 between seats, 1 from a person to a seat, 1 to everybody.\n";
    assert!(text.contains(counts), "{text}");
    let by = "\nBy sender: release(v2) 4, s2 3, s3 3, s4 2, s5 2, others 6.\n";
    assert!(text.contains(by), "{text}");
    let partial = "\nSome read marks could not be read; that mail counts as unread.\n";
    assert!(text.contains(partial), "{text}");
    fs::remove_file(mailbox_dir(root).join("seats.json")).unwrap();
    assert_eq!(output(root, &["--json"])["partial"], false);
    assert!(!command(root, &[]).unwrap().contains(partial));
}

#[test]
fn story_4595_the_senders_own_mark_never_counts_for_direct_mail() {
    let tmp = fixture();
    let root = tmp.path();
    let to = |who: &str| json!({"kind":"agent","agent":who});
    mail(
        root,
        "u",
        json!({"urgent":true,"from":"lane-bot","to":to("lane-bot")}),
    );
    mail(
        root,
        "p",
        json!({"from":"person:joe","to":to("person:joe")}),
    );
    let marks = mailbox_dir(root).join(".read");
    fs::create_dir_all(&marks).unwrap();
    for name in ["lane-bot", "person_joe"] {
        fs::write(marks.join(format!("{name}.txt")), i64::MAX.to_string()).unwrap();
    }
    record_seen(root, "person:joe", &["p"]).unwrap();
    record_seen(root, "lane-bot", &["u"]).unwrap();
    let stay = json!({"urgent_and_unread":1,"unread_from_a_person":1});
    assert_eq!(reasons(root), stay);
}

#[test]
fn story_4595_a_field_written_twice_cannot_be_parsed() {
    let tmp = fixture();
    let root = tmp.path();
    let urgent = mail(root, "u", json!({"urgent":true}));
    let text = fs::read_to_string(&urgent).unwrap();
    let twice = text.replace("\"urgent\":true", "\"urgent\":true,\"urgent\":false");
    fs::write(&urgent, twice).unwrap();
    let dated = mail(root, "t", json!({"thread_id":"shared"}));
    let text = fs::read_to_string(&dated).unwrap();
    fs::write(
        &dated,
        text.replace("\"timestamp\":123", "\"timestamp\":1,\"timestamp\":2"),
    )
    .unwrap();
    mail(root, "sibling", json!({"thread_id":"shared"}));
    let stay = json!({"cannot_be_parsed":2,"newer_mail_in_its_thread":1});
    assert_eq!(reasons(root), stay);
}

#[test]
fn story_4595_plain_report_escapes_a_senders_controls() {
    let tmp = fixture();
    let root = tmp.path();
    let sender = "evil\nline\u{1b}[2j";
    let to = json!({"kind":"agent","agent":"lane-bot"});
    mail(root, "old", json!({"from":sender,"to":to}));
    let text = command(root, &[]).unwrap();
    assert!(!text.contains('\u{1b}'), "{text}");
    assert!(
        text.contains("By sender: evil\\nline\\u{1b}[2j 1."),
        "{text}"
    );
    assert_eq!(text.lines().count(), 5, "{text}");
    assert_eq!(output(root, &["--json"])["senders"][sender], 1);
}

/// A mail with more than 16 KiB beside its body stays, and its thread too.
#[test]
fn story_4595_a_mail_with_a_large_header_stays() {
    let tmp = fixture();
    let root = tmp.path();
    for n in 0..110 {
        let sender = format!("{n}{}", "s".repeat(900_000));
        mail(root, &format!("m{n}"), json!({"from":sender}));
    }
    // The size of the body does not count.
    mail(root, "body", json!({"body":"\"\n".repeat(200_000)}));
    let report = output(root, &["--json"]);
    assert_eq!(report["reasons"], json!({"header_too_large":110}));
    assert_eq!(report["mails"], 1);
    assert_eq!(report["senders"], json!({"seat:one":1}));
    let text = command(root, &[]).unwrap();
    assert!(text.contains("110: header too large"), "{text}");
}

#[test]
fn story_4595_the_header_limit_and_its_threads() {
    let tmp = fixture();
    let root = tmp.path();
    // `fill` brings everything beside the body to exactly `size` bytes.
    let sized = |id: &str, size: usize, fields: Value| {
        let with = |fill: usize| {
            let mut all = fields.clone();
            all["from"] = json!("s".repeat(fill));
            mail(root, id, all)
        };
        let path = with(1);
        let body = serde_json::to_string("hello").unwrap().len();
        let now = fs::read(&path).unwrap().len() - body;
        with(1 + size - now);
        assert_eq!(fs::read(path).unwrap().len() - body, size);
    };
    sized("below", 16 << 10, json!({}));
    sized("above", (16 << 10) + 1, json!({}));
    let report = output(root, &["--json"]);
    assert_eq!(report["reasons"], json!({"header_too_large":1}));
    assert_eq!(report["mails"], 1);
    // An ordinary old mail stays with a too large one in its thread.
    mail(root, "answer", json!({"thread_id":"above"}));
    let stay = json!({"header_too_large":1,"newer_mail_in_its_thread":1});
    assert_eq!(reasons(root), stay);
    // And a too large one in the thread of a fresh mail is still counted once.
    let now = Utc::now().timestamp_millis();
    mail(root, "fresh", json!({"timestamp":now}));
    sized("late", 20 << 10, json!({"thread_id":"fresh"}));
    let stay = json!({"header_too_large":2,"newer_mail_in_its_thread":2});
    assert_eq!(reasons(root), stay);
    // Two mails that share a giant thread ID are both too large.
    let giant = "t".repeat(20 << 10);
    mail(root, "g1", json!({"thread_id":giant}));
    mail(root, "g2", json!({"thread_id":giant}));
    assert_eq!(reasons(root)["header_too_large"], 4);
}

#[test]
fn story_4595_archive_header_holds_no_senders() {
    let tmp = fixture();
    let root = tmp.path();
    for n in 0..9 {
        let sender = format!("{n}{}", "s".repeat(15_000));
        mail(root, &format!("m{n}"), json!({"from":sender}));
    }
    let path = archive(root);
    let rows = output(root, &["--list", "--json"]);
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == json!(path));
    assert_eq!(row.unwrap()["verified"], true, "{rows}");
    let data = flate2::read::GzDecoder::new(fs::File::open(&path).unwrap());
    let header = BufReader::new(data).lines().next().unwrap().unwrap();
    assert!(
        !header.contains("senders"),
        "{}",
        &header[..200.min(header.len())]
    );
}

#[test]
fn story_4595_partial_is_asked_after_the_choice() {
    let tmp = fixture();
    let root = tmp.path();
    mail(
        root,
        "u",
        json!({"urgent":true,"to":{"kind":"agent","agent":"lane-bot"}}),
    );
    let receipts = mailbox_dir(root).join(".read-receipts/lane-bot");
    fs::create_dir_all(&receipts).unwrap();
    fs::write(receipts.join("u.txt"), "not a time").unwrap();
    let report = output(root, &["--json"]);
    assert_eq!(report["reasons"], json!({"urgent_and_unread":1}));
    assert_eq!(report["partial"], true, "{report}");
    let line = "\nSome read marks could not be read; that mail counts as unread.\n";
    assert!(command(root, &[]).unwrap().contains(line));
}

#[test]
fn story_4595_a_bare_enrolled_name_is_a_person() {
    let tmp = fixture();
    let root = tmp.path();
    // Two spellings of one person differ only in case.
    people(
        root,
        "[members]\nJoe = [\"advisor\"]\njoe = [\"advisor\"]\n",
    );
    let q = "01a2ba9c-c5e4-7af2-b2f9-5e0b6fd97157";
    let ask = json!({"intent":"request","to":{"kind":"agent","agent":"Joe"}});
    mail(root, q, ask);
    let open = json!({"unanswered_question_to_a_person":1});
    assert_eq!(reasons(root), open);
    let reply = |from: &str| {
        let to = json!({"kind":"agent","agent":"seat:one"});
        mail(
            root,
            "r",
            json!({"from":from,"in_reply_to":q,"to":to,"thread_id":q}),
        )
    };
    reply("seat:three");
    // The stranger's reply stays with the open question of its thread.
    let both = json!({"unanswered_question_to_a_person":1,"open_question_in_its_thread":1});
    assert_eq!(reasons(root), both, "a stranger answers nothing");
    reply("joe");
    let stay = reasons(root);
    // The answer is unread mail from a person; the question is closed.
    assert_eq!(stay, json!({"unread_from_a_person":1}));
    let report = output(root, &["--json"]);
    assert_eq!(report["people_unreadable"], false);
    // A question to an ended agent's handle may go as before.
    fs::remove_file(reply("joe")).unwrap();
    mail(
        root,
        q,
        json!({"intent":"request","to":{"kind":"agent","agent":"lane-old"}}),
    );
    let report = output(root, &["--json"]);
    assert_eq!(report["mails"], 1);
    assert_eq!(report["unanswered"]["between_seats"], 1);
}

#[test]
fn story_4595_an_unclear_name_keeps_a_question_and_closes_nothing() {
    let tmp = fixture();
    let root = tmp.path();
    // `reviewer` is a role and also in the catalog: unclear.
    people(
        root,
        "[members]\nreviewer = [\"advisor\"]\njoe = [\"advisor\"]\n",
    );
    let ask = |to: &str| json!({"intent":"request","to":{"kind":"agent","agent":to}});
    let to = json!({"kind":"agent","agent":"lane-bot"});
    let reply = |from: &str| json!({"from":from,"in_reply_to":"q","thread_id":"q","to":to});
    mail(root, "q", ask("reviewer"));
    mail(root, "r", reply("reviewer"));
    record_seen(root, "lane-bot", &["r"]).unwrap();
    let open = json!({"unanswered_question_to_a_person":1,"open_question_in_its_thread":1});
    assert_eq!(reasons(root), open);
    // A roster that does not parse: every bare name is unclear.
    mail(root, "q", ask("joe"));
    mail(root, "r", reply("joe"));
    people(root, "[members\n");
    let report = output(root, &["--json"]);
    assert_eq!(report["reasons"], open);
    assert_eq!(report["people_unreadable"], true);
    let line = "\nThe list of people could not be read; bare names count as people.\n";
    assert!(command(root, &[]).unwrap().contains(line));
    people(root, "[members]\njoe = [\"advisor\"]\n");
    let report = output(root, &["--json"]);
    assert_eq!(report["reasons"], json!({}));
    assert!(!command(root, &[]).unwrap().contains(line));
}

#[test]
fn story_4595_no_store_folder_counts_bare_names_as_people() {
    let tmp = fixture();
    let root = tmp.path();
    mail(root, "old", json!({"from":"lane-bot"}));
    mail(root, "seat", json!({}));
    let _guard = AmbientGuard::hermetic(root, None);
    let (report, _) = select(root, &root.join("missing-store"), 1000).unwrap();
    assert_eq!(report["people_unreadable"], true);
    assert_eq!(report["reasons"], json!({"unread_from_a_person":1}));
    assert_eq!(report["mails"], 1);
}

/// The lines of an archive.
fn rows_of(path: &Path) -> Vec<Value> {
    let data = flate2::read::GzDecoder::new(fs::File::open(path).unwrap());
    let lines = BufReader::new(data).lines();
    lines
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect()
}

/// A private copy of the archive `from` named `name`, its lines changed.
fn copy_as(from: &Path, name: &str, change: impl FnOnce(&mut Vec<Value>)) -> PathBuf {
    let mut rows = rows_of(from);
    change(&mut rows);
    let target = from.with_file_name(name);
    let mut gzip = GzEncoder::new(fs::File::create(&target).unwrap(), Compression::fast());
    for row in rows {
        writeln!(gzip, "{row}").unwrap();
    }
    gzip.finish().unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    target
}

/// `--list` by file name: the error of each damaged archive, or "verified".
fn listed(root: &Path) -> BTreeMap<String, String> {
    let rows = output(root, &["--list", "--json"]);
    let rows = rows.as_array().unwrap().iter().map(|r| {
        let name = Path::new(r["path"].as_str().unwrap()).file_name().unwrap();
        let state = r["error"].as_str().unwrap_or("verified");
        let state = if r["verified"] == true {
            "verified"
        } else {
            state
        };
        (name.to_string_lossy().into_owned(), state.to_owned())
    });
    rows.collect()
}

/// The archive folder of the project at `root`, whether it exists or not.
fn archive_folder(root: &Path) -> PathBuf {
    let main = root.canonicalize().unwrap();
    let project = crate::schedule_driver::repo_hash8(&main.to_string_lossy());
    let home = crate::home_dir().unwrap().canonicalize().unwrap();
    home.join(".local/share/aida/mail-archive").join(project)
}

#[test]
fn story_4595_destination_inside_the_project_creates_nothing() {
    // HOME changes: one test alone in its own process.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    // HOME lies outside the project; only its archive folder lies inside.
    let root = tmp.path().join(".local/share/aida");
    fs::create_dir_all(&root).unwrap();
    crate::test_git::commit_fixture(&root);
    let store = root.join(".aida-store");
    fs::create_dir(&store).unwrap();
    crate::test_git::commit_fixture(&store);
    mail(&root, "old", json!({}));
    let home = [("HOME", Some(tmp.path().to_str().unwrap()))];
    for argv in [&["--archive"][..], &["--list"]] {
        let err = command_env(&root, &home, argv).unwrap_err().to_string();
        assert!(err.contains("archive inside project"), "{err}");
    }
    assert!(!root.join("mail-archive").exists());
}

#[test]
fn story_4595_store_branch_mail_found_whatever_git_says() {
    // GIT_* changes: one test alone in its own process, as for HOME.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = fixture();
    let root = tmp.path();
    let store = root.join(".aida-store");
    fs::create_dir(store.join("mailbox")).unwrap();
    fs::write(store.join("mailbox/m.json"), b"mail").unwrap();
    let git = crate::test_git::submodule::git;
    git(&store, &["add", "mailbox/m.json"]);
    git(
        &store,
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
            "-qm",
            "mail",
        ],
    );
    fs::remove_file(store.join("mailbox/m.json")).unwrap();
    // Each selector points at the code repository, which holds no mail.
    let code = root.join(".git");
    for (key, value) in [
        ("GIT_DIR", code.clone()),
        ("GIT_COMMON_DIR", code.clone()),
        // A work tree above the store turns `mailbox` into another path.
        ("GIT_WORK_TREE", root.to_path_buf()),
        ("GIT_OBJECT_DIRECTORY", code.join("objects")),
    ] {
        let env = [(key, Some(value.to_str().unwrap()))];
        let err = command_env(root, &env, &[]).unwrap_err().to_string();
        assert!(err.contains("the store branch holds mail"), "{key}: {err}");
    }
}

#[test]
fn story_4595_verified_means_complete() {
    let tmp = fixture();
    let root = tmp.path();
    let id = "01a2ba9c-c5e4-7af2-b2f9-5e0b6fd97157";
    mail(root, id, json!({}));
    record_seen(root, "reader", &[id]).unwrap();
    let first = archive(root);
    copy_as(&first, "mails.jsonl.gz", |r| r[0]["mails"] = json!(99));
    copy_as(&first, "time.jsonl.gz", |r| {
        r[0].as_object_mut().unwrap().remove("time");
    });
    copy_as(&first, "mode.jsonl.gz", |r| {
        r[2].as_object_mut().unwrap().remove("mode");
    });
    // The header still counts the right bytes: only the line's size is wrong.
    copy_as(&first, "size.jsonl.gz", |r| {
        r[1]["size"] = json!(r[1]["size"].as_u64().unwrap() + 1);
    });
    let name = first.file_name().unwrap().to_str().unwrap();
    let file = format!("{id}.json");
    let expected = BTreeMap::from([
        ("mails.jsonl.gz".into(), "header counts differ".into()),
        (
            "mode.jsonl.gz".into(),
            format!(".read-receipts/reader/{id}.txt: wrong size, or no mode or time"),
        ),
        (
            "size.jsonl.gz".into(),
            format!("{file}: wrong size, or no mode or time"),
        ),
        (
            "time.jsonl.gz".into(),
            "header without Some(\"time\")".into(),
        ),
        (name.to_owned(), "verified".to_owned()),
    ]);
    assert_eq!(listed(root), expected);
}

#[test]
fn story_4595_format_1_and_a_foreign_project_are_not_verified() {
    let tmp = fixture();
    let root = tmp.path();
    mail(root, "old", json!({}));
    let first = archive(root);
    copy_as(&first, "old.jsonl.gz", |r| r[0]["format"] = json!(1));
    // Another project with the same short form: only the full identity differs.
    let other = format!("{:x}", Sha256::digest(b"/elsewhere"));
    copy_as(&first, "other.jsonl.gz", |r| {
        r[0]["identity"] = json!(other)
    });
    let header = &rows_of(&first)[0];
    let main = root.canonicalize().unwrap();
    let full = format!("{:x}", Sha256::digest(main.to_string_lossy().as_bytes()));
    assert_eq!(header["identity"], full);
    assert_eq!(header["project"], full[..8]);
    let listing = listed(root);
    assert_eq!(listing["old.jsonl.gz"], "format 1, not checked in full");
    assert_eq!(listing["other.jsonl.gz"], "foreign archive");
    assert_eq!(
        listing[first.file_name().unwrap().to_str().unwrap()],
        "verified"
    );
    let text = command(root, &["--list"]).unwrap();
    assert!(!text.contains(main.to_str().unwrap()), "{text}");
}

#[test]
fn story_4595_an_archive_over_the_limit_is_refused_before_any_file() {
    let tmp = fixture();
    let root = tmp.path();
    SMALL_LIMIT.set(3000);
    // Three threads that each fit; together with the header they do not.
    for n in 0..3 {
        mail(root, &format!("m{n}"), json!({"body": "b".repeat(1000)}));
    }
    let err = command(root, &["--archive"]).unwrap_err().to_string();
    assert!(err.contains("the archive would hold "), "{err}");
    assert!(
        err.ends_with(", over 3000; archive a smaller step with a larger --older-than"),
        "{err}"
    );
    assert!(!archive_folder(root).exists());
    assert_eq!(output(root, &["--json"])["reasons"], json!({}));
}

#[test]
fn story_4595_a_thread_over_the_limit_stays_whole() {
    let tmp = fixture();
    let root = tmp.path();
    SMALL_LIMIT.set(3000);
    for n in 0..2 {
        let big = json!({"thread_id":"big","body": "b".repeat(2000)});
        mail(root, &format!("big{n}"), big);
    }
    mail(root, "small", json!({}));
    assert_eq!(reasons(root), json!({"thread_too_large_to_archive":2}));
    let path = archive(root);
    let rows = rows_of(&path);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["path"], "small.json");
    assert_eq!(
        listed(root)[path.file_name().unwrap().to_str().unwrap()],
        "verified"
    );
}

#[test]
fn story_4595_an_open_question_keeps_its_thread() {
    let tmp = fixture();
    let root = tmp.path();
    let to_joe = json!({"intent":"request","to":{"kind":"agent","agent":"person:joe"}});
    mail(root, "q", to_joe.clone());
    mail(
        root,
        "earlier",
        json!({"thread_id":"q","timestamp":100,"from":"seat:three"}),
    );
    let open = json!({"unanswered_question_to_a_person":1,"open_question_in_its_thread":1});
    assert_eq!(reasons(root), open);
    // Joe's answer, read by its seat; the asker's ANSWERED; a retraction.
    let answer = json!({"thread_id":"q","in_reply_to":"q","from":"person:joe"});
    let answered = json!({"thread_id":"q","in_reply_to":"q","subject":"ANSWERED: yes"});
    for (reply, n) in [(Some(answer), 3), (Some(answered), 3), (None, 2)] {
        let path = reply.map(|r| mail(root, "reply", r));
        holder_read(root, "reply", true);
        if path.is_none() {
            let mut retracted = to_joe.clone();
            retracted["retracted"] = json!(true);
            mail(root, "q", retracted);
        }
        let report = output(root, &["--json"]);
        assert_eq!(report["reasons"], json!({}), "{report}");
        assert_eq!(report["mails"], n);
        if let Some(path) = path {
            fs::remove_file(path).unwrap();
        }
    }
}

#[test]
fn story_4595_a_persons_own_mark_reads_nothing_in_either_spelling() {
    let tmp = fixture();
    let root = tmp.path();
    people(root, "[members]\nsam = [\"advisor\"]\n");
    let urgent =
        |from: &str, to: &str| json!({"urgent":true,"from":from,"to":{"kind":"agent","agent":to}});
    mail(root, "a", urgent("person:sam", "sam"));
    mail(root, "b", urgent("sam", "person:sam"));
    mail(root, "c", urgent("person:sam", "seat:two"));
    let marks = mailbox_dir(root).join(".read");
    fs::create_dir_all(&marks).unwrap();
    fs::write(marks.join("sam.txt"), i64::MAX.to_string()).unwrap();
    holder_read(root, "c", true);
    let report = output(root, &["--json"]);
    assert_eq!(
        report["reasons"],
        json!({"urgent_and_unread":2}),
        "{report}"
    );
    assert_eq!(report["mails"], 1);
}

#[test]
fn story_4595_a_file_that_came_or_went_is_not_verified() {
    let tmp = fixture();
    let root = tmp.path().to_path_buf();
    let id = "01a2ba92-7e9b-7953-b276-426b1d18af0c";
    mail(&root, id, json!({}));
    record_seen(&root, "reader", &[id]).unwrap();
    let dir = mailbox_dir(&root);
    let receipt = dir.join(format!(".read-receipts/reader/{id}.txt"));
    let added = dir.join(format!(".read-receipts/seat_two/{id}.txt"));
    let handover = dir.join(format!(".deliveries/handover/{id}.{HOLDER}.json"));
    let (gone, came, handed) = (receipt.clone(), added.clone(), handover.clone());
    let changes: [Box<dyn FnOnce()>; 3] = [
        Box::new(move || fs::remove_file(gone).unwrap()),
        Box::new(move || {
            fs::create_dir_all(came.parent().unwrap()).unwrap();
            fs::write(came, "1").unwrap();
        }),
        Box::new(move || {
            fs::create_dir_all(handed.parent().unwrap()).unwrap();
            fs::write(handed, "{}").unwrap();
        }),
    ];
    for change in changes {
        let done = std::rc::Rc::new(Cell::new(false));
        let flag = done.clone();
        at("verify", move || {
            change();
            flag.set(true);
        });
        let err = format!("{:#}", command(&root, &["--archive"]).unwrap_err());
        assert!(done.get());
        assert!(
            err.contains("a file of the chosen mail came or went; not verified, run it again"),
            "{err}"
        );
        // Undo: the next case starts from the chosen files.
        let _ = fs::remove_file(&added);
        let _ = fs::remove_file(&handover);
        record_seen(&root, "reader", &[id]).unwrap();
    }
    let rows = output(&root, &["--list", "--json"]);
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["verified"] == false));
}

#[test]
fn story_4595_a_file_changed_before_writing_is_not_archived() {
    let tmp = fixture();
    let root = tmp.path();
    let path = mail(root, "old", json!({}));
    at("write", move || fs::write(path, "changed").unwrap());
    let err = format!("{:#}", command(root, &["--archive"]).unwrap_err());
    let hint = "not verified, run it again: old.json changed; nothing was deleted";
    assert!(err.contains(hint), "{err}");
    assert_eq!(output(root, &["--list", "--json"]), json!([]));
}

#[test]
fn story_4595_a_name_that_is_not_utf8_hides_no_archive() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = fixture();
    let root = tmp.path();
    mail(root, "old", json!({}));
    let first = archive(root);
    let odd = first.with_file_name(std::ffi::OsStr::from_bytes(b"odd\xff.jsonl.gz"));
    fs::write(&odd, b"not gzip").unwrap();
    fs::set_permissions(&odd, fs::Permissions::from_mode(0o600)).unwrap();
    let listing = listed(root);
    assert_eq!(listing.len(), 2, "{listing:?}");
    assert_eq!(
        listing[first.file_name().unwrap().to_str().unwrap()],
        "verified"
    );
    assert!(listing.contains_key("odd\u{fffd}.jsonl.gz"), "{listing:?}");
    let text = command(root, &["--list"]).unwrap();
    assert!(text.contains("odd\u{fffd}.jsonl.gz: damaged ("), "{text}");
}

/// A side file of a mail that stays is not opened: whatever is wrong with
/// it, the independent old mail is still counted and archived.
#[test]
fn story_4595_a_side_file_of_mail_that_stays_stops_nothing() {
    use std::os::unix::ffi::OsStrExt;
    let odd = std::ffi::OsStr::from_bytes(b"reader\xff");
    let (small, large) = ("u\n".to_owned(), "x".repeat(CAP as usize + 1));
    for (reader, text) in [(std::ffi::OsStr::new("stranger"), large), (odd, small)] {
        let tmp = fixture();
        let root = tmp.path();
        mail(root, "u", json!({"urgent":true}));
        mail(root, "a", json!({}));
        let folder = mailbox_dir(root).join(".read-receipts").join(reader);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("u.txt"), text).unwrap();
        let report = output(root, &["--json"]);
        assert_eq!((&report["mails"], &report["files"]), (&json!(1), &json!(1)));
        assert_eq!(report["reasons"], json!({"urgent_and_unread":1}));
        let rows = rows_of(&archive(root));
        assert_eq!(rows.len(), 2, "header and one mail");
        assert_eq!(rows[1]["path"], "a.json");
    }
}

/// The same files at a mail that would go: a refusal that names the file, no
/// panic and no archive.
#[test]
fn story_4595_a_side_file_of_mail_that_goes_refuses_and_is_named() {
    use std::os::unix::ffi::OsStrExt;
    let odd = std::ffi::OsStr::from_bytes(b"reader\xff");
    let (small, large) = ("a\n".to_owned(), "x".repeat(CAP as usize + 1));
    for (reader, text, named) in [
        (std::ffi::OsStr::new("reader"), large, "/reader/a.txt\""),
        (odd, small, "/reader\\xFF/a.txt\""),
    ] {
        let tmp = fixture();
        let root = tmp.path();
        mail(root, "a", json!({}));
        let folder = mailbox_dir(root).join(".read-receipts").join(reader);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.txt"), text).unwrap();
        for argv in [&["--json"][..], &["--archive"]] {
            let err = command(root, argv).unwrap_err().to_string();
            assert!(err.starts_with("cannot archive \""), "{err}");
            assert!(err.ends_with(named), "{err}");
        }
        assert!(!archive_folder(root).exists());
    }
}
