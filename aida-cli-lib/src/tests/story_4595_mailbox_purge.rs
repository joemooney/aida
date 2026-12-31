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
    /// The limit of names in other mailboxes for this test thread.
    pub(super) static SMALL_NAMES: Cell<usize> = const { Cell::new(200_000) };
}

/// Runs the change a test set for this stage of `--archive`, once.
pub(super) fn hook(stage: &str) {
    let due = HOOK.with_borrow(|h| h.as_ref().is_some_and(|(s, _)| *s == stage));
    if due {
        (HOOK.take().unwrap().1)();
    }
}

pub(super) fn at(stage: &'static str, change: impl FnOnce() + 'static) {
    HOOK.set(Some((stage, Box::new(change))));
}

/// The tests share one HOME and so one archive folder: the test that makes
/// it shared holds this for writing; every other command holds it for reading.
pub(super) static ARCHIVE_MODE: std::sync::RwLock<()> = std::sync::RwLock::new(());

pub(super) fn command(root: &Path, argv: &[&str]) -> Result<String> {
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

pub(super) fn output(root: &Path, argv: &[&str]) -> Value {
    serde_json::from_str(&command(root, argv).unwrap()).unwrap()
}

pub(super) fn fixture() -> tempfile::TempDir {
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

pub(super) fn mail(root: &Path, id: &str, fields: Value) -> PathBuf {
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

pub(super) fn holder_read(root: &Path, id: &str, read: bool) {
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

pub(super) fn archive(root: &Path) -> PathBuf {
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
        text.ends_with(&format!(
            "\n  1: urgent and unread\nNothing was changed.{INCOMPLETE}"
        )),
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
pub(super) fn rows_of(path: &Path) -> Vec<Value> {
    let data = flate2::read::GzDecoder::new(fs::File::open(path).unwrap());
    let lines = BufReader::new(data).lines();
    lines
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect()
}

/// A private copy of the archive `from` named `name`, its lines changed.
pub(super) fn copy_as(from: &Path, name: &str, change: impl FnOnce(&mut Vec<Value>)) -> PathBuf {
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
pub(super) fn archive_folder(root: &Path) -> PathBuf {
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

// trace:STORY-4595 | ai:claude
/// Every file below the mailbox but `.read` and the identity of the folder,
/// which no archive holds: bytes, mode and file time (seconds, or with
/// `nanos` to the nanosecond).
pub(super) fn files_in(dir: &Path, nanos: bool) -> BTreeMap<String, (Vec<u8>, u32, i64, i64)> {
    let mut found = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(folder) = todo.pop() {
        for entry in fs::read_dir(&folder).into_iter().flatten() {
            let path = entry.unwrap().path();
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() && path != dir.join(".read") {
                todo.push(path);
            } else if !meta.is_dir() && path != dir.join(".source-id") {
                let name = path
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let bytes = fs::read(&path).unwrap_or_default();
                let nsec = if nanos { meta.mtime_nsec() } else { 0 };
                found.insert(name, (bytes, meta.mode() & 0o777, meta.mtime(), nsec));
            }
        }
    }
    found
}

pub(super) fn restore_from(root: &Path, archive: &Path, more: &[&str]) -> Result<String> {
    let argv = [&["--restore", archive.to_str().unwrap()][..], more].concat();
    command(root, &argv)
}

/// Move the whole mailbox away, as a deletion would.
fn move_away(root: &Path) -> PathBuf {
    let away = root.join(format!("away-{}", uuid::Uuid::new_v4().simple()));
    fs::rename(mailbox_dir(root), &away).unwrap();
    away
}

const NODE_ID: &str = "STORY-b6b1278890774ef993d2ebc327862470-7";

/// Three old mails: `read` with receipt, delivery record and handover, the
/// unread `unread` and `text` with a node ID and umlauts in its body.
fn three_mails(root: &Path) -> (PathBuf, PathBuf) {
    let dir = mailbox_dir(root);
    mail(root, "read", json!({}));
    holder_read(root, "read", true);
    let handover = dir.join(format!(".deliveries/handover/read.{HOLDER}.json"));
    fs::create_dir_all(handover.parent().unwrap()).unwrap();
    let holder = RecipientUuid::parse(HOLDER).unwrap();
    let record = aida_core::mailbox_delivery::handover_record("read", "original", &holder);
    fs::write(&handover, serde_json::to_vec(&record).unwrap()).unwrap();
    mail(root, "unread", json!({}));
    let body = format!("Grüße, see {NODE_ID}");
    let text = mail(root, "text", json!({"body": body}));
    fs::set_permissions(&text, fs::Permissions::from_mode(0o640)).unwrap();
    // Old file times: a restore that left the time of writing is seen.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    for name in files_in(&dir, false).into_keys() {
        let file = fs::File::options()
            .append(true)
            .open(dir.join(name))
            .unwrap();
        file.set_modified(old).unwrap();
    }
    (dir, archive(root))
}

/// The receipt folder of the one reader in `archive`, below the mailbox.
fn receipt_folder(archive: &Path) -> String {
    let rows = rows_of(archive);
    let path = rows.iter().filter_map(|r| r["path"].as_str());
    let receipt = path
        .filter(|p| p.starts_with(".read-receipts/"))
        .last()
        .unwrap();
    receipt.rsplit_once('/').unwrap().0.to_owned()
}

const AGAIN: &str =
    "\nMail that nobody had read counts as unread again, and its seat can be reminded of it.";

#[test]
fn story_4595_restore_brings_every_file_back_and_a_second_run_changes_nothing() {
    let tmp = fixture();
    let root = tmp.path();
    let (dir, first) = three_mails(root);
    let before = files_in(&dir, false);
    assert_eq!(before.len(), 6, "{:?}", before.keys());
    move_away(root);
    let out = restore_from(root, &first, &[]).unwrap();
    let done =
        "3 mails restored (6 files); 0 files were already there; 0 differ and stay as they are.";
    assert_eq!(out, format!("{done}{AGAIN}"));
    assert_eq!(files_in(&dir, false), before);
    // Restored mail is read as it was: the receipt makes `read` read.
    assert_eq!(output(root, &["--json"])["unread"], 2);
    let exact = files_in(&dir, true);
    let out = restore_from(root, &first, &[]).unwrap();
    let none =
        "0 mails restored (0 files); 6 files were already there; 0 differ and stay as they are.";
    assert_eq!(out, none);
    assert_eq!(
        files_in(&dir, true),
        exact,
        "no byte and no file time changed"
    );
    let again = archive(root);
    assert_eq!(rows_of(&again)[1..], rows_of(&first)[1..]);
}

#[test]
fn story_4595_restore_of_one_id_leaves_its_thread() {
    let tmp = fixture();
    let root = tmp.path();
    mail(root, NODE_ID, json!({}));
    holder_read(root, NODE_ID, true);
    mail(
        root,
        "reply",
        json!({"thread_id": NODE_ID, "in_reply_to": NODE_ID}),
    );
    holder_read(root, "reply", true);
    let dir = mailbox_dir(root);
    let first = archive(root);
    move_away(root);
    let out = restore_from(root, &first, &["--id", NODE_ID]).unwrap();
    assert!(out.starts_with("1 mails restored (3 files); "), "{out}");
    let names: Vec<_> = files_in(&dir, false).into_keys().collect();
    assert!(names.iter().all(|n| n.contains(NODE_ID)), "{names:?}");
    assert_eq!(names.len(), 3, "{names:?}");
    fs::remove_dir_all(&dir).unwrap();
    for id in ["story-b6b1278890774ef993d2ebc327862470-7", "missing"] {
        let err = restore_from(root, &first, &["--id", id])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("does not hold {id}; nothing was written")),
            "{err}"
        );
    }
    assert!(restore_from(root, &first, &["--id", ""]).is_err());
    assert!(command(root, &["--id", NODE_ID]).is_err());
    assert!(!dir.exists(), "nothing was written");
}

#[test]
fn story_4595_restore_keeps_what_differs() {
    let tmp = fixture();
    let root = tmp.path();
    let (dir, first) = three_mails(root);
    move_away(root);
    // A receipt that differs is newer than the archive: counted, rc 0.
    let receipt = files_in(&dir, false);
    assert!(receipt.is_empty());
    let reader = receipt_folder(&first);
    fs::create_dir_all(dir.join(&reader)).unwrap();
    fs::write(dir.join(&reader).join("read.txt"), "newer").unwrap();
    let out = restore_from(root, &first, &[]).unwrap();
    assert!(
        out.starts_with(
            "3 mails restored (5 files); 0 files were already there; 1 differs and stays as it is."
        ),
        "{out}"
    );
    assert_eq!(
        fs::read(dir.join(&reader).join("read.txt")).unwrap(),
        b"newer"
    );
    // A mail that differs stays, is named, and the rest comes back.
    move_away(root);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("unread.json"), "mine").unwrap();
    let elsewhere = root.join("elsewhere.json");
    std::os::unix::fs::symlink(&elsewhere, dir.join("text.json")).unwrap();
    let err = restore_from(root, &first, &[]).unwrap_err().to_string();
    assert!(err.starts_with("1 mails restored (4 files); 0 files were already there; 2 differ and stay as they are."), "{err}");
    assert!(
        err.ends_with("This mail differs from its archive and stays: unread.json, text.json")
            || err
                .ends_with("This mail differs from its archive and stays: text.json, unread.json"),
        "{err}"
    );
    assert_eq!(fs::read(dir.join("unread.json")).unwrap(), b"mine");
    assert!(dir.join("text.json").is_symlink());
    assert!(!elsewhere.exists(), "nothing written through the link");
    assert!(dir.join("read.json").is_file());
}

#[test]
fn story_4595_restore_refuses_a_damaged_foreign_or_unverified_archive() {
    let tmp = fixture();
    let root = tmp.path();
    let (dir, first) = three_mails(root);
    let away = move_away(root);
    let last = copy_as(&first, "last.jsonl.gz", |r| {
        let end = r.len() - 1;
        r[end]["sha256"] = json!("0".repeat(64));
    });
    let unverified = copy_as(&first, "x.unverified.jsonl.gz", |_| ());
    let other = format!("{:x}", Sha256::digest(b"/elsewhere"));
    let foreign = copy_as(&first, "foreign.jsonl.gz", |r| {
        r[0]["identity"] = json!(other)
    });
    let outside = root.join("outside.jsonl.gz");
    fs::copy(&first, &outside).unwrap();
    for (path, why) in [
        (&last, "is damaged; nothing was written"),
        (&unverified, "was never verified"),
        (&foreign, "is damaged; nothing was written"),
        (&outside, "does not lie in"),
    ] {
        let err = format!("{:#}", restore_from(root, path, &[]).unwrap_err());
        assert!(err.contains(why), "{path:?}: {err}");
        assert!(!dir.exists(), "{path:?}: nothing was written");
    }
    let err = format!("{:#}", restore_from(root, &foreign, &[]).unwrap_err());
    assert!(err.contains("foreign archive"), "{err}");
    let err = format!("{:#}", restore_from(root, &last, &[]).unwrap_err());
    assert!(err.contains("wrong hash"), "{err}");
    // Mail in the store refuses before anything else.
    let store = root.join(".aida-store/mailbox");
    fs::create_dir(&store).unwrap();
    fs::write(store.join("m.json"), b"mail").unwrap();
    let err = restore_from(root, &first, &[]).unwrap_err().to_string();
    assert!(err.contains("store holds mail"), "{err}");
    assert!(!dir.exists());
    drop(away);
}

#[test]
fn story_4595_restore_refuses_a_linked_reader_folder() {
    let tmp = fixture();
    let root = tmp.path();
    let (dir, first) = three_mails(root);
    move_away(root);
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    fs::create_dir_all(dir.join(".read-receipts")).unwrap();
    std::os::unix::fs::symlink(&other, dir.join(receipt_folder(&first))).unwrap();
    let err = restore_from(root, &first, &[]).unwrap_err().to_string();
    assert!(err.contains("is a link or not your folder"), "{err}");
    assert_eq!(
        fs::read_dir(&other).unwrap().count(),
        0,
        "nothing outside changed"
    );
    assert!(!dir.join("read.json").exists());
}

#[test]
fn story_4595_restore_writes_side_files_before_any_mail() {
    let tmp = fixture();
    let root = tmp.path();
    let (dir, first) = three_mails(root);
    let before = files_in(&dir, false);
    move_away(root);
    at("mails", || panic!("stopped after the side files"));
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        restore_from(root, &first, &[])
    }));
    assert!(stopped.is_err());
    let now = files_in(&dir, false);
    assert_eq!(now.len(), 3, "{:?}", now.keys());
    assert!(now.keys().all(|n| n.contains('/')), "{:?}", now.keys());
    let out = restore_from(root, &first, &[]).unwrap();
    assert!(
        out.starts_with("3 mails restored (3 files); 3 files were already there;"),
        "{out}"
    );
    assert_eq!(files_in(&dir, false), before);
}

#[test]
fn story_4595_restore_limits_the_mode() {
    let tmp = fixture();
    let root = tmp.path();
    let (dir, first) = three_mails(root);
    move_away(root);
    let open = copy_as(&first, "open.jsonl.gz", |r| {
        r.iter_mut()
            .skip(1)
            .for_each(|row| row["mode"] = json!(0o666));
    });
    restore_from(root, &open, &[]).unwrap();
    for (name, (_, mode, _, _)) in files_in(&dir, false) {
        assert_eq!(mode, 0o644, "{name}");
    }
    move_away(root);
    let shut = copy_as(&first, "shut.jsonl.gz", |r| {
        r.iter_mut()
            .skip(1)
            .for_each(|row| row["mode"] = json!(0o400));
    });
    restore_from(root, &shut, &[]).unwrap();
    for (name, (_, mode, _, _)) in files_in(&dir, false) {
        assert_eq!(mode, 0o600, "{name}");
    }
}

#[test]
fn story_4595_restore_reads_only_the_file_it_checked() {
    let tmp = fixture();
    let root = tmp.path();
    let path = mail(root, "old", json!({}));
    let first = archive(root);
    let original = fs::read(&path).unwrap();
    fs::write(&path, r#"{"id":"old","thread_id":"old","body":"other","timestamp":123,"from":"seat:one","to":{"kind":"agent","agent":"seat:two"}}"#).unwrap();
    let second = archive(root);
    move_away(root);
    let (from, to) = (second.clone(), first.clone());
    at("restore", move || fs::rename(from, to).unwrap());
    restore_from(root, &first, &[]).unwrap();
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(!second.exists(), "the hook ran");
}

#[test]
fn story_4595_restore_is_a_write_and_the_report_a_read() {
    use crate::stakeholder_role::StakeholderAction as SA;
    let policy = |argv: &[&str]| {
        let argv = ["mailbox", "purge"].iter().chain(argv).copied();
        let matches = <MailboxArgs as clap::CommandFactory>::command().get_matches_from(argv);
        (crate::mailbox_cmd::MAILBOX.policy)(&matches).stakeholder
    };
    assert_eq!(policy(&["--restore", "/x.jsonl.gz"]), SA::Write);
    assert_eq!(
        policy(&["--restore", "/x.jsonl.gz", "--id", "a"]),
        SA::Write
    );
    assert_eq!(policy(&[]), SA::Read);
    assert_eq!(policy(&["--list"]), SA::Read);
    assert_eq!(policy(&["--archive"]), SA::Write);
    // trace:STORY-4595 | ai:claude
    assert_eq!(policy(&["--delete"]), SA::Write);
}

#[test]
fn story_4595_restore_refuses_while_the_source_retires() {
    use aida_core::mailbox_lifecycle::{activation::test_writer_scan, guard::retire_checkout};
    let tmp = fixture();
    let root = tmp.path();
    let (dir, first) = three_mails(root);
    move_away(root);
    let _writers = test_writer_scan(true);
    let retirement = retire_checkout(root, "restore fixture").unwrap().unwrap();
    let before = files_in(&dir, true);
    let err = format!("{:#}", restore_from(root, &first, &[]).unwrap_err());
    assert!(err.contains("retir"), "{err}");
    assert_eq!(files_in(&dir, true), before, "nothing was written");
    retirement.reopen().unwrap();
}

/// A live reader under `handle`, with its recipient UUID.
fn relay_reader(root: &Path, handle: &str) -> String {
    use crate::agent_handle::{reserve_handle, HandleRequest};
    let entry = crate::agent_registry::register_existing_agent(
        root,
        "claude",
        std::process::id(),
        "implementer".into(),
        None,
        root.to_path_buf(),
        Some(handle.into()),
        None,
    )
    .unwrap();
    let request = HandleRequest {
        agent_type: "claude",
        explicit: Some(handle),
        registry_id: Some(&entry.id),
        ..Default::default()
    };
    reserve_handle(root, &request).unwrap().recipient_id
}

/// Old mail `id` from `from` to `to`, sent as the CLI records it.
fn relay_send(root: &Path, id: &str, from: &str, to: &str) {
    let directory =
        crate::mailbox_resolver::RecipientDirectory::load(root, &root.join(".aida-store"));
    let resolved = directory.unwrap().resolve(to).unwrap();
    let sidecar = crate::mailbox_resolver::delivery_sidecar(&resolved, id, 10, false).unwrap();
    let message = json!({"id": id, "thread_id": id, "from": from, "to": {"kind":"agent","agent":to},
        "timestamp": 10, "body": "private", "subject": "old"});
    let message = serde_json::from_value(message).unwrap();
    crate::mailbox_store::write_message_with_deliveries(root, &message, sidecar.0.as_ref())
        .unwrap();
}

#[test]
fn story_4595_restore_of_each_record_kind_sends_only_the_notice_still_owed() {
    use crate::relay_mail::{self as relay, outbox, TerminalReason};
    use aida_core::mailbox_delivery::{bind_queued_delivery, BindOutcome, DeliverySidecar};
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    relay_reader(root, "sender-x");
    let lock = |name: &str| {
        let path = root.join(name);
        let mut file = fs::File::create(&path).unwrap();
        writeln!(file, "{}", std::process::id()).unwrap();
        fs2::FileExt::lock_exclusive(&file).unwrap();
        (path, file)
    };
    let me = std::process::id();
    let (owed_lock, _owed) = lock("owed.lock");
    let owed = relay::bind(root, "relay-owed", me, &owed_lock, relay::PROTOCOL).unwrap();
    let (done_lock, _done) = lock("done.lock");
    let done = relay::bind(root, "relay-done", me, &done_lock, relay::PROTOCOL).unwrap();
    relay_send(root, "owed", "sender-x", "relay-owed");
    relay_send(root, "done", "sender-x", "relay-done");
    // A cohort, a queued delivery already bound, an end notice, a handover.
    mail(root, "cohort", json!({}));
    holder_read(root, "cohort", false);
    let write = |id: &str, sidecar: &DeliverySidecar| {
        let path = dir.join(format!(".deliveries/{id}.json"));
        fs::write(path, serde_json::to_vec(sidecar).unwrap()).unwrap();
    };
    mail(root, "queued", json!({}));
    let queued = DeliverySidecar::queued("queued", "advisor", 1);
    write("queued", &queued);
    let reader = RecipientUuid::parse(HOLDER).unwrap();
    let common = root.join(".git");
    let bind = |who: &RecipientUuid| {
        let delivery = &queued.deliveries[0].delivery_id;
        let wait = std::time::Duration::from_secs(5);
        bind_queued_delivery(Some(&common), root, delivery, who, || true, wait).unwrap()
    };
    bind(&reader);
    mail(root, "notice", json!({}));
    write(
        "notice",
        &DeliverySidecar::notice("notice", &reader, "earlier"),
    );
    // The mail of the ended run handed over to a reader.
    let done_record = fs::read(dir.join(".deliveries/done.json")).unwrap();
    let done_record = DeliverySidecar::parse(&done_record, "done").unwrap();
    let original = &done_record.deliveries[0].delivery_id;
    let handover = aida_core::mailbox_delivery::handover_record("done", original, &reader);
    aida_core::mailbox_delivery::write_handover(root, &handover).unwrap();
    let first = archive(root);
    let mails = rows_of(&first)[0]["mails"].as_u64().unwrap();
    assert_eq!(mails, 5, "every mail is in the archive");
    assert_eq!(
        rows_of(&first).len(),
        1 + 5 + 6,
        "and a record of each kind"
    );
    move_away(root);
    // Ended after its mail went: settled, no notice. The other ended
    // before its end notices were inserted.
    relay::end(root, &done.run, &done.capability, TerminalReason::Stop).unwrap();
    let mut run = relay::load_run(root, &owed.run).unwrap().unwrap();
    run.generation += 1;
    run.terminal = Some(relay::Terminal {
        generation: run.generation,
        reason: TerminalReason::Stop,
        at: Utc::now(),
        detail: None,
        resolved_at: None,
    });
    relay::write_run(root, &run).unwrap();
    restore_from(root, &first, &[]).unwrap();
    let count = || {
        entries(&dir)
            .unwrap()
            .iter()
            .filter(|p| p.extension() == Some("json".as_ref()))
            .count()
    };
    assert_eq!(count(), 5);
    let settled = outbox::settle_ended_runs(root).unwrap();
    let entries = outbox::list_entries(root, &owed.run).unwrap();
    let to_sender = entries
        .iter()
        .filter(|e| e.destination.kind == outbox::DestinationKind::Sender);
    assert!(dir.join(".deliveries/owed.json").is_file());
    assert_eq!(to_sender.count(), 1, "{entries:?} {settled:?}");
    assert_eq!(settled.delivered, 1, "{settled:?}");
    assert_eq!(count(), 6, "exactly one notice, to the sender");
    outbox::settle_ended_runs(root).unwrap();
    assert_eq!(count(), 6, "none when it runs again");
    // The queued delivery keeps its reader.
    let other = RecipientUuid::parse(&uuid::Uuid::new_v4().to_string()).unwrap();
    assert!(matches!(bind(&other), BindOutcome::AlreadyBound(r) if r == reader));
}

// trace:STORY-4595 | ai:claude
/// A real ID: node part in lower case.

/// [`mail`] to a handle: no seat mail, whose missing delivery record is partial.
pub(super) fn quiet(root: &Path, id: &str, fields: Value) -> PathBuf {
    let mut all = json!({"to":{"kind":"agent","agent":"lane-bot"}});
    all.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    mail(root, id, all)
}

const REAL: &str = "STORY-b6b1278890774ef993d2ebc327862470-7";
const INCOMPLETE: &str = "\nNot everything could be checked: some mail counted to be archived may still be needed, so more may have to stay.";

#[test]
fn story_4595_strict_unsafe_files_are_named() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    quiet(root, "old", json!({}));
    let report = output(root, &["--json"]);
    assert_eq!(
        (&report["complete"], &report["unsafe"]),
        (&json!(true), &json!([])),
        "{report}"
    );
    assert!(!command(root, &[]).unwrap().contains("Not everything"));
    std::os::unix::fs::symlink(root.join("elsewhere"), dir.join("link.json")).unwrap();
    fs::create_dir(dir.join("release(v2).json")).unwrap();
    let report = output(root, &["--json"]);
    assert_eq!(report["unsafe"], json!(["link.json", "release(v2).json"]));
    assert_eq!(report["reasons"]["unsafe_or_unreadable"], 2);
    assert_eq!(report["complete"], false);
    assert_eq!(report["mails"], 1);
    let text = command(root, &[]).unwrap();
    let line = "\n2 files could not be read safely, for example: link.json, release(v2).json.\n";
    assert!(text.contains(line), "{text}");
    assert!(text.ends_with(INCOMPLETE), "{text}");
    // A line break and an escape sequence in a name never reach the terminal.
    fs::create_dir(dir.join("a\nb\u{1b}[31m.json")).unwrap();
    let text = command(root, &[]).unwrap();
    assert!(!text.contains('\u{1b}') && !text.contains("a\nb"), "{text}");
    assert!(text.contains("a\\nb\\u{1b}[31m.json"), "{text}");
    // Eleven: ten names in sorted order, the number is eleven; no text, lossy.
    use std::os::unix::ffi::OsStrExt;
    fs::create_dir(dir.join(std::ffi::OsStr::from_bytes(b"\xff.json"))).unwrap();
    for n in 0..7 {
        fs::create_dir(dir.join(format!("n{n}.json"))).unwrap();
    }
    let report = output(root, &["--json"]);
    assert_eq!(report["reasons"]["unsafe_or_unreadable"], 11);
    let names = report["unsafe"].as_array().unwrap();
    assert_eq!(names.len(), 10);
    assert_eq!(names[0], "a\nb\u{1b}[31m.json");
    assert_eq!(names[9], "release(v2).json");
    assert!(
        !names.contains(&json!("\u{fffd}.json")),
        "the last in order"
    );
    fs::remove_dir(dir.join("n0.json")).unwrap();
    let names = output(root, &["--json"])["unsafe"].clone();
    assert_eq!(names.as_array().unwrap()[9], "\u{fffd}.json");
    assert!(command(root, &[])
        .unwrap()
        .contains("\n10 files could not be read safely"));
}

#[test]
fn story_4595_strict_an_unreadable_first_mail_keeps_its_thread() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({"thread_id": REAL}));
    let first = mailbox_dir(root).join(format!("{REAL}.json"));
    let giant = "t".repeat(20 << 10);
    for (content, reason) in [
        (
            json!({"id":REAL,"body":"x","from":"seat:one"}),
            "cannot_be_parsed",
        ),
        (
            json!({"id":REAL,"thread_id":7,"timestamp":null}),
            "cannot_be_parsed",
        ),
        (
            json!({"thread_id":giant,"timestamp":123}),
            "header_too_large",
        ),
    ] {
        fs::write(&first, content.to_string()).unwrap();
        if reason == "header_too_large" {
            quiet(root, REAL, content.clone());
        }
        let stay = json!({reason:1,"newer_mail_in_its_thread":1});
        assert_eq!(reasons(root), stay, "{}", &content.to_string()[..60]);
    }
    // A thread it names is the one that stays.
    quiet(
        root,
        REAL,
        json!({"thread_id":"elsewhere","timestamp":null}),
    );
    assert_eq!(output(root, &["--json"])["mails"], 1);
    fs::remove_file(first).unwrap();
    assert_eq!(output(root, &["--json"])["mails"], 1);
}

#[test]
fn story_4595_strict_read_marks_count_as_checked() {
    let tmp = fixture();
    let root = tmp.path();
    let to = json!({"urgent":true,"to":{"kind":"agent","agent":"Reviewer"}});
    quiet(root, "r", to);
    let marks = mailbox_dir(root).join(".read");
    fs::create_dir_all(&marks).unwrap();
    let mark = marks.join("reviewer.txt");
    fs::write(&mark, format!("{:<4097}", 1)).unwrap();
    let err = format!("{:#}", command(root, &["--json"]).unwrap_err());
    assert!(
        err.contains(&format!("read mark {} refused", mark.display())),
        "{err}"
    );
    fs::write(&mark, format!("{:<4096}", i64::MAX)).unwrap();
    assert_eq!(output(root, &["--json"])["mails"], 1, "a real mark reads");
    // Replaced after the check: the checked content counts, both ways.
    let swap = mark.clone();
    at("marks", move || fs::write(swap, "0").unwrap());
    assert_eq!(output(root, &["--json"])["mails"], 1);
    assert_eq!(fs::read_to_string(&mark).unwrap(), "0");
    let swap = mark.clone();
    at("marks", move || {
        fs::write(swap, i64::MAX.to_string()).unwrap()
    });
    assert_eq!(reasons(root), json!({"urgent_and_unread":1}));
}

/// `select` in a thread of its own: a test that waits on a pipe fails.
fn select_alone(root: &Path) -> Value {
    let store = root.join(".aida-store");
    let limit = std::time::Duration::from_secs(20);
    alone(root, limit, move |root| {
        select(root, &store, 1000).unwrap().0
    })
}

/// `work` on a thread of its own under the environment guard. The limit
/// starts once the guard is held: waiting behind other tests is no block.
// trace:BUG-3153 | ai:claude
fn alone<T: Send + 'static>(
    root: &Path,
    limit: std::time::Duration,
    work: impl FnOnce(&Path) -> T + Send + 'static,
) -> T {
    let root = root.to_path_buf();
    let (held, guarded) = std::sync::mpsc::channel();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _guard = AmbientGuard::hermetic(&root, None);
        held.send(()).unwrap();
        let _ = send.send(work(&root));
    });
    guarded.recv().expect("the guard is taken");
    receive.recv_timeout(limit).expect("blocked")
}

/// Another thread holds the guard longer than the limit: no block.
// trace:BUG-3153 | ai:claude
#[test]
fn bug_3153_the_limit_starts_once_the_guard_is_held() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (taken, holding) = std::sync::mpsc::channel();
    let other = root.clone();
    let holder = std::thread::spawn(move || {
        let _guard = AmbientGuard::hermetic(&other, None);
        taken.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
    });
    holding.recv().unwrap();
    let limit = std::time::Duration::from_millis(500);
    assert_eq!(alone(&root, limit, |_| 7), 7);
    holder.join().unwrap();
}

/// A wait inside the work still fails within the limit.
// trace:BUG-3153 | ai:claude
#[test]
#[should_panic(expected = "blocked")]
fn bug_3153_a_wait_in_the_work_still_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let limit = std::time::Duration::from_millis(200);
    alone(tmp.path(), limit, |_| {
        std::thread::sleep(std::time::Duration::from_secs(2))
    });
}

fn work_folder(root: &Path, name: &str) -> PathBuf {
    let _guard = AmbientGuard::hermetic(root, None);
    crate::test_git::submodule::git(root, &["worktree", "add", "--detach", name]);
    root.join(name)
}

#[test]
fn story_4595_strict_mail_also_in_a_work_folder_stays() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, REAL, json!({}));
    quiet(root, "other", json!({"thread_id": REAL}));
    quiet(root, "u", json!({"urgent":true}));
    let work = work_folder(root, "sibling");
    let second = work_folder(root, "second");
    for folder in [&work, &second] {
        quiet(folder, REAL, json!({}));
        quiet(folder, "u", json!({}));
    }
    // Counted once; a protecting reason comes first; the thread may go.
    let report = output(root, &["--json"]);
    let stay = json!({"also_in_a_work_folder":1,"urgent_and_unread":1});
    assert_eq!(report["reasons"], stay);
    assert_eq!(
        (&report["mails"], &report["complete"]),
        (&json!(1), &json!(true))
    );
    // Names only: a pipe or an unreadable file there is never opened.
    let theirs = mailbox_dir(&work).join(format!("{REAL}.json"));
    fs::remove_file(&theirs).unwrap();
    let pipe = std::ffi::CString::new(theirs.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    fs::remove_dir_all(mailbox_dir(&second)).unwrap();
    assert_eq!(select_alone(root)["reasons"], stay);
    fs::remove_file(&theirs).unwrap();
    quiet(&work, REAL, json!({}));
    fs::set_permissions(&theirs, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(select_alone(root)["reasons"], stay);
    // Its mailbox a link to the main one: as without it.
    fs::remove_dir_all(mailbox_dir(&work)).unwrap();
    std::os::unix::fs::symlink(mailbox_dir(root), mailbox_dir(&work)).unwrap();
    let report = output(root, &["--json"]);
    assert_eq!(report["reasons"], json!({"urgent_and_unread":1}));
    assert_eq!(
        (&report["mails"], &report["complete"]),
        (&json!(2), &json!(true))
    );
    // Gone from disk but still in git's list: nothing to look at. A mark
    // reads all mail, so no receipt lookup (partial for a gone folder) runs.
    let marks = mailbox_dir(root).join(".read");
    fs::create_dir_all(&marks).unwrap();
    fs::write(marks.join("lane-bot.txt"), i64::MAX.to_string()).unwrap();
    fs::remove_dir_all(&work).unwrap();
    let report = output(root, &["--json"]);
    assert_eq!(
        (&report["mails"], &report["complete"]),
        (&json!(3), &json!(true)),
        "{report}"
    );
    // There but not listable: the choice is not complete.
    let other = mailbox_dir(&second);
    fs::create_dir_all(&other).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o000)).unwrap();
    let report = output(root, &["--json"]);
    let text = command(root, &[]).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(
        (&report["mails"], &report["complete"]),
        (&json!(3), &json!(false))
    );
    assert_eq!(
        (&report["partial"], &report["people_unreadable"]),
        (&json!(false), &json!(false))
    );
    assert!(text.ends_with(INCOMPLETE), "{text}");
}

#[test]
fn story_4595_strict_no_work_folder_list_is_not_complete() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({}));
    assert_eq!(select_alone(root)["complete"], true);
    fs::rename(root.join(".git"), root.join("away")).unwrap();
    let report = select_alone(root);
    assert_eq!(report["complete"], false, "{report}");
    // Neither of the other two: only the missing list of work folders.
    assert_eq!(
        (&report["partial"], &report["people_unreadable"]),
        (&json!(false), &json!(false))
    );
}

#[test]
fn story_4595_strict_the_limit_of_names() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({}));
    let work = work_folder(root, "sibling");
    for id in ["a", "b", "c"] {
        quiet(&work, id, json!({}));
    }
    SMALL_NAMES.set(3);
    assert_eq!(output(root, &["--json"])["complete"], true);
    quiet(&work, "d", json!({}));
    let report = output(root, &["--json"]);
    assert_eq!(
        (&report["mails"], &report["complete"]),
        (&json!(1), &json!(false))
    );
}

// trace:STORY-4595 | ai:claude
/// A mark that reads all mail to `lane-bot`: no receipt lookup runs, so only
/// the copies in other work folders decide.
fn watermark(root: &Path) {
    let marks = mailbox_dir(root).join(".read");
    fs::create_dir_all(&marks).unwrap();
    fs::write(marks.join("lane-bot.txt"), i64::MAX.to_string()).unwrap();
}

/// [`work_folder`] whose name is any bytes.
fn work_folder_named(root: &Path, name: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let path = root.join(std::ffi::OsStr::from_bytes(name));
    let _guard = AmbientGuard::hermetic(root, None);
    let mut git = crate::test_git::git_command();
    let add = git.current_dir(root).args(["worktree", "add", "--detach"]);
    let out = add.arg(&path).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    path
}

#[test]
fn story_4595_folders_any_byte_and_a_last_blank() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({}));
    watermark(root);
    let mut names = vec![&b"blank "[..]];
    if cfg!(target_os = "linux") {
        names.push(b"odd\xff");
    }
    let (mut last, mut missed) = (None, Vec::new());
    for name in names {
        let folder = work_folder_named(root, name);
        quiet(&folder, "old", json!({}));
        let report = select_alone(root);
        let stay = json!({"also_in_a_work_folder":1});
        if (&report["reasons"], &report["complete"]) != (&stay, &json!(true)) {
            missed.push(format!("{:?}: {report}", folder.file_name().unwrap()));
        }
        // Each folder alone: the next one holds the only copy.
        fs::remove_file(mailbox_dir(&folder).join("old.json")).unwrap();
        last = Some(folder);
    }
    assert!(missed.is_empty(), "copies missed in {missed:#?}");
    // Gone from disk but in git's list: nothing to look at, still complete.
    fs::remove_dir_all(last.unwrap()).unwrap();
    let report = select_alone(root);
    assert_eq!(
        (&report["mails"], &report["complete"]),
        (&json!(1), &json!(true)),
        "{report}"
    );
}

/// [`select_alone`] with `env` set around it.
fn select_with(root: &Path, env: &[(&'static str, Option<&str>)]) -> Value {
    let _guard = AmbientGuard::hermetic_and(root, None, env);
    select(root, &root.join(".aida-store"), 1000).unwrap().0
}

#[test]
fn story_4595_folders_of_this_repository_whatever_git_says() {
    // GIT_* changes: one test alone in its own process.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({}));
    watermark(root);
    let work = work_folder(root, "sibling");
    quiet(&work, "old", json!({}));
    // Another repository, without work folders, and no mail.
    let other = crate::test_git::submodule::repo();
    let foreign = other.path().join(".git");
    for key in ["GIT_DIR", "GIT_COMMON_DIR"] {
        let report = select_with(root, &[(key, Some(foreign.to_str().unwrap()))]);
        let stay = json!({"also_in_a_work_folder":1});
        assert_eq!(report["reasons"], stay, "{key}: {report}");
        assert_eq!(report["complete"], true, "{key}");
    }
}

#[test]
fn story_4595_folders_a_list_without_this_checkout() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({}));
    let work = work_folder(root, "sibling");
    quiet(&work, "old", json!({}));
    let dir = mailbox_dir(root);
    let old = std::ffi::OsString::from("old.json");
    let (names, complete) = elsewhere_in(root, &dir, vec![root.to_path_buf(), work.clone()]);
    assert!(complete && names.contains(&old));
    // This checkout through a link is this checkout: the same folder.
    let links = tempfile::tempdir().unwrap();
    let link = links.path().join("link");
    std::os::unix::fs::symlink(root, &link).unwrap();
    assert!(elsewhere_in(root, &dir, vec![link, work.clone()]).1);
    // Without it: not complete, and the names found still hold mail back.
    let (names, complete) = elsewhere_in(root, &dir, vec![work]);
    assert!(!complete && names.contains(&old));
    assert_eq!(
        elsewhere_in(root, &dir, Vec::new()),
        (HashSet::new(), false)
    );
}

#[test]
fn story_4595_folders_a_line_break_in_a_name() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({}));
    let first = archive(root);
    let away = move_away(root);
    let dir = mailbox_dir(root);
    for field in ["mode", "size"] {
        let damaged = copy_as(&first, &format!("{field}.jsonl.gz"), |rows| {
            let row = rows.iter_mut().find(|r| r["path"] == "old.json").unwrap();
            row["path"] = json!("old\nextra.json");
            row[field] = json!(-1);
        });
        let text = command(root, &["--list"]).unwrap();
        assert_eq!(text.lines().count(), 2, "{field}: {text}");
        assert!(text.contains("old\\nextra.json"), "{field}: {text}");
        let err = format!("{:#}", restore_from(root, &damaged, &[]).unwrap_err());
        assert!(!err.contains('\n'), "{field}: {err}");
        assert!(err.contains("old\\nextra.json"), "{field}: {err}");
        assert!(!dir.exists(), "{field}: nothing was written");
        fs::remove_file(damaged).unwrap();
    }
    drop(away);
}

#[test]
fn story_4595_strict_an_archive_of_an_incomplete_choice() {
    let tmp = fixture();
    let root = tmp.path();
    quiet(root, "old", json!({}));
    fs::create_dir(mailbox_dir(root).join("folder.json")).unwrap();
    let path = archive(root);
    let header = &rows_of(&path)[0];
    assert!(header.get("unsafe").is_none(), "{header}");
    assert_eq!(header["complete"], false);
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let older = copy_as(&path, "older.jsonl.gz", |rows| {
        rows[0].as_object_mut().unwrap().remove("complete");
    });
    let list = listed(root);
    assert_eq!(list[&name], "verified");
    assert_eq!(list["older.jsonl.gz"], "verified");
    fs::remove_file(older).unwrap();
}

// trace:STORY-4595 | ai:claude
/// Old mail `id` written by the message writer itself, so that a mailbox it
/// makes is born with its `.source-id`.
pub(super) fn written(root: &Path, id: &str) {
    let message = json!({"id": id, "thread_id": id, "from": "seat:one", "body": "hello",
        "to": {"kind":"agent","agent":"lane-bot"}, "timestamp": 10});
    let _guard = AmbientGuard::hermetic(root, None);
    let message = serde_json::from_value(message).unwrap();
    aida_core::mailbox::write_local_message(root, &message).unwrap();
}

/// Whether a write here now gets a permit; the permit is given back.
fn admitted(root: &Path) -> bool {
    use aida_core::mailbox_lifecycle::{cover_local_write, AdmissionCoverage};
    let _guard = AmbientGuard::hermetic(root, None);
    match cover_local_write(root).unwrap() {
        AdmissionCoverage::Admitted(permit) => permit.complete().is_ok(),
        AdmissionCoverage::Uncovered(_) => false,
    }
}

const SOURCE: &str = ".source-id";

#[test]
fn story_4595_source_a_missing_mailbox_is_made_as_the_writer_makes_it() {
    use aida_core::mailbox_lifecycle::{activation::test_writer_scan, guard::retire_checkout};
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    written(root, "first");
    written(root, REAL);
    let old = fs::read(dir.join(SOURCE)).unwrap();
    assert!(admitted(root));
    let first = archive(root);
    let before = files_in(&dir, false);
    assert_eq!(before.len(), 2, "{:?}", before.keys());
    fs::remove_dir_all(&dir).unwrap();
    let out = restore_from(root, &first, &[]).unwrap();
    assert!(
        out.starts_with("2 mails restored (2 files); 0 files"),
        "{out}"
    );
    assert_eq!(files_in(&dir, false), before, "equal bytes, mode and time");
    let new = fs::read(dir.join(SOURCE)).expect("born with its identity");
    assert_ne!(new, old, "a new source");
    assert!(admitted(root));
    written(root, "later");
    assert!(dir.join("later.json").is_file());
    // A second run writes nothing and keeps the one identity.
    let out = restore_from(root, &first, &[]).unwrap();
    let none = "0 mails restored (0 files); 2 files were already there;";
    assert!(out.starts_with(none), "{out}");
    assert_eq!(fs::read(dir.join(SOURCE)).unwrap(), new);
    // The restore asks for its permit after the folder is made: a source
    // that retires in between refuses it, and nothing is written.
    fs::remove_dir_all(&dir).unwrap();
    let _writers = test_writer_scan(true);
    let seen = std::rc::Rc::new(RefCell::new(None));
    let (keep, folder, checkout) = (seen.clone(), dir.clone(), root.to_path_buf());
    at("restore", move || {
        let born = folder.join(SOURCE).is_file();
        let retirement = retire_checkout(&checkout, "fixture").unwrap().unwrap();
        *keep.borrow_mut() = Some((born, files_in(&folder, true), retirement));
    });
    let err = format!("{:#}", restore_from(root, &first, &[]).unwrap_err());
    assert!(err.contains("retir"), "{err}");
    let (born, files, retirement) = seen.take().expect("the hook ran");
    assert!(born, "the folder and its identity exist before the permit");
    assert_eq!(files_in(&dir, true), files, "nothing was written");
    retirement.reopen().unwrap();
}

#[test]
fn story_4595_source_two_restores_at_once_into_a_missing_mailbox() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    written(root, "one");
    written(root, "two");
    let first = archive(root);
    fs::remove_dir_all(&dir).unwrap();
    let argv = ["mailbox", "purge", "--restore", first.to_str().unwrap()];
    let crate::cli::MailboxCommand::Purge(args) = MailboxArgs::parse_from(argv).inner else {
        unreachable!()
    };
    let home = first.parent().unwrap();
    let identity = rows_of(&first)[0]["identity"].as_str().unwrap().to_owned();
    let _shared = ARCHIVE_MODE.read().unwrap_or_else(|e| e.into_inner());
    let _guard = AmbientGuard::hermetic(root, None);
    let both = std::sync::Barrier::new(2);
    let outs: Vec<String> = std::thread::scope(|s| {
        let run = || {
            both.wait();
            // trace:STORY-4595 | ai:claude
            // The deletion lock may refuse the second one; it writes nothing.
            restore(root, home, &identity, &first, &args).unwrap_or_else(|e| {
                let busy = "another deletion or restore of this mail is running";
                assert!(e.to_string().contains(busy), "{e:#}");
                "0 mails restored (0 files)".into()
            })
        };
        let runs = [s.spawn(run), s.spawn(run)];
        runs.map(|r| r.join().unwrap()).into()
    });
    let count = |out: &String| {
        let (_, rest) = out.split_once(" mails restored (").unwrap();
        rest.split_once(' ').unwrap().0.parse::<usize>().unwrap()
    };
    assert_eq!(outs.iter().map(count).sum::<usize>(), 2, "{outs:?}");
    let names: Vec<_> = files_in(&dir, false).into_keys().collect();
    assert_eq!(names, ["one.json", "two.json"], "{outs:?}");
    assert!(dir.join(SOURCE).is_file());
}

#[test]
fn story_4595_source_a_refused_restore_makes_no_mailbox() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    written(root, "old");
    let first = archive(root);
    fs::remove_dir_all(&dir).unwrap();
    let damaged = copy_as(&first, "damaged.jsonl.gz", |r| {
        r[1]["sha256"] = json!("0".repeat(64))
    });
    let other = format!("{:x}", Sha256::digest(b"/elsewhere"));
    let foreign = copy_as(&first, "foreign.jsonl.gz", |r| {
        r[0]["identity"] = json!(other)
    });
    for (path, more, why) in [
        (&damaged, &[][..], "wrong hash"),
        (&first, &["--id", "missing"][..], "does not hold missing"),
        (&foreign, &[][..], "foreign archive"),
    ] {
        let err = format!("{:#}", restore_from(root, path, more).unwrap_err());
        assert!(err.contains(why), "{err}");
        assert!(!dir.exists(), "{why}: nothing was made");
    }
}

#[test]
fn story_4595_source_a_file_time_before_1970_comes_back() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    let path = quiet(root, "old", json!({}));
    let early = std::time::UNIX_EPOCH - std::time::Duration::from_secs(86_400);
    let file = fs::File::options().append(true).open(&path).unwrap();
    file.set_modified(early).unwrap();
    let before = files_in(&dir, false);
    assert_eq!(before["old.json"].2, -86_400);
    let first = archive(root);
    let name = first.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(listed(root)[&name], "verified");
    assert_eq!(rows_of(&first)[1]["mtime"], -86_400);
    move_away(root);
    restore_from(root, &first, &[]).unwrap();
    assert_eq!(files_in(&dir, false), before, "the same time");
    // A number that is no time, and a mode below zero, are refused at once.
    move_away(root);
    let never = copy_as(&first, "never.jsonl.gz", |r| {
        r[1]["mtime"] = json!(i64::MIN)
    });
    let minus = copy_as(&first, "minus.jsonl.gz", |r| r[1]["mode"] = json!(-1));
    let list = listed(root);
    for (path, file) in [(&never, "never.jsonl.gz"), (&minus, "minus.jsonl.gz")] {
        assert_eq!(list[file], "old.json: impossible mode or time");
        let err = format!("{:#}", restore_from(root, path, &[]).unwrap_err());
        assert!(err.contains("is damaged; nothing was written"), "{err}");
        assert!(!dir.exists(), "{file}: nothing was written");
    }
}

#[test]
fn story_4595_source_a_stop_names_what_was_written() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    quiet(root, "old", json!({}));
    record_seen(root, "seat:a", &["old"]).unwrap();
    record_seen(root, "seat:b", &["old"]).unwrap();
    let first = archive(root);
    let rows = rows_of(&first);
    let paths = rows.iter().filter_map(|r| r["path"].as_str());
    let receipts: Vec<_> = paths.filter(|p| p.contains('/')).collect();
    assert_eq!(receipts.len(), 2, "{receipts:?}");
    let before = files_in(&dir, false);
    move_away(root);
    // The second folder written to is a link.
    let second = dir.join(receipts[1].rsplit_once('/').unwrap().0);
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    fs::create_dir_all(second.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&other, &second).unwrap();
    let err = restore_from(root, &first, &[]).unwrap_err().to_string();
    let stop = "stopped after 1 files were written; what is there stays, run it again after the cause is gone: ";
    assert!(err.starts_with(stop), "{err}");
    assert!(err.contains("is a link or not your folder"), "{err}");
    let now = files_in(&dir, false);
    let there: Vec<_> = now.keys().filter(|n| before.contains_key(*n)).collect();
    assert_eq!(there, [receipts[0]], "the number is what is there");
    assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
    fs::remove_file(&second).unwrap();
    let out = restore_from(root, &first, &[]).unwrap();
    let rest = "1 mails restored (2 files); 1 files were already there;";
    assert!(out.starts_with(rest), "{out}");
    assert_eq!(files_in(&dir, false), before);
}

#[test]
fn story_4595_source_a_link_or_file_at_the_mailbox_path_is_refused() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    quiet(root, "old", json!({}));
    let first = archive(root);
    move_away(root);
    let refused = |what: &str| {
        let err = restore_from(root, &first, &[]).unwrap_err().to_string();
        let why = "is a link or not your folder; nothing was written";
        assert!(err.contains(why), "{what}: {err}");
    };
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    refused("a link to a folder");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(&dir).unwrap();
    let gone = root.join("gone");
    std::os::unix::fs::symlink(&gone, &dir).unwrap();
    refused("a dangling link");
    assert!(!gone.exists() && dir.is_symlink());
    fs::remove_file(&dir).unwrap();
    fs::write(&dir, "a file").unwrap();
    refused("a file");
    assert_eq!(fs::read(&dir).unwrap(), b"a file");
}
