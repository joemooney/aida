// trace:STORY-4595 | ai:claude
//! `aida mailbox purge --delete`, only on made-up mailboxes in a temporary
//! HOME. The person check is driven through its seam (`test_ambient` and the
//! environment it reads), never through an imitated terminal.
use super::super::tests::{
    archive, archive_folder, at, command, copy_as, files_in, fixture, mail, output, quiet,
    restore_from, rows_of, written, ARCHIVE_MODE,
};
use super::*;
use crate::mailbox_cmd::MailboxArgs;
use crate::test_env::AmbientGuard;
use clap::Parser;
use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

thread_local! {
    /// The mailbox path whose look fails with EIO in this test thread.
    pub(super) static FAILS: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Every input of the person check besides the terminals and the seat
/// grant handle, which the hermetic guard sheds itself.
const PERSON: [&str; 7] = [
    "AIDA_AGENT_NAME",
    "AIDA_AGENT_TYPE",
    "AIDA_SESSION_GRANT_FILE",
    "AIDA_HEADLESS",
    "AIDA_DEPUTY_JOB",
    "AIDA_DEPUTY_SHELL_JOB",
    "AIDA_CONTAINED",
];

/// Each cause the refusal names, by the input that makes it.
const CAUSES: [(&str, &str); 8] = [
    ("AIDA_AGENT_NAME", "a managed agent session"),
    ("AIDA_AGENT_TYPE", "a managed agent session"),
    ("AIDA_SESSION_GRANT", "a seat grant"),
    ("AIDA_SESSION_GRANT_FILE", "a seat grant"),
    ("AIDA_HEADLESS", "a headless session"),
    ("AIDA_DEPUTY_JOB", "a deputy job"),
    ("AIDA_DEPUTY_SHELL_JOB", "a deputy job"),
    ("AIDA_CONTAINED", "a contained session"),
];

struct Ran {
    result: Result<String>,
    out: String,
    err: String,
}

fn terminal(root: &Path, on: bool) {
    crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
        project_root: root.to_path_buf(),
        stdin_is_terminal: on,
        stdout_is_terminal: on,
        stderr_is_terminal: on,
    }));
}

/// `aida mailbox purge --delete <argv>` by a person at a terminal who types
/// `answer`.
fn person_runs(root: &Path, argv: &[&str], answer: &str) -> Ran {
    let argv = [&["--delete"][..], argv].concat();
    runs_then(root, &argv, answer, &[], true, None, QUIET)
}

/// The command with `set` in the environment and the terminals `tty`.
fn runs(root: &Path, argv: &[&str], answer: &str, set: &[(&'static str, &str)], tty: bool) -> Ran {
    runs_then(root, argv, answer, set, tty, None, QUIET)
}

/// As `runs`, `later` set to "1" once the number was typed; `wait` per mail.
fn runs_then(
    root: &Path,
    argv: &[&str],
    answer: &str,
    set: &[(&'static str, &str)],
    tty: bool,
    later: Option<&'static str>,
    wait: Duration,
) -> Ran {
    let _shared = ARCHIVE_MODE.read().unwrap_or_else(|e| e.into_inner());
    let quiet: Vec<_> = PERSON.iter().map(|k| (*k, None)).collect();
    let guard = Rc::new(RefCell::new(AmbientGuard::hermetic_and(root, None, &quiet)));
    // Every key set here is one the guard restores.
    for (key, value) in set {
        guard.borrow_mut().set_key(key, value);
    }
    if let Some(key) = later {
        let guard = Rc::clone(&guard);
        at("typed", move || guard.borrow_mut().set_key(key, "1"));
    }
    terminal(root, tty);
    let args = purge(argv);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut input = answer.as_bytes();
    let io = &mut Io {
        input: &mut input,
        out: &mut out,
        err: &mut err,
    };
    let result = run_io(root, &root.join(".aida-store"), &args, io, wait);
    // A hook that did not run holds the guard; drop it before the guard.
    at("none", || ());
    drop(guard);
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    Ran {
        result,
        out: text(out),
        err: text(err),
    }
}

fn failed(ran: Ran) -> String {
    format!("{:#}", ran.result.unwrap_err())
}

/// `n` old mails `m0..` that may go, each read by `seat:a`; `m0` also with
/// a delivery record and a handover record. And `fresh`, which stays.
fn old(root: &Path, n: usize) {
    quiet(
        root,
        "fresh",
        json!({"timestamp": Utc::now().timestamp_millis()}),
    );
    let ids: Vec<String> = (0..n).map(|i| format!("m{i}")).collect();
    for id in &ids {
        quiet(root, id, json!({}));
    }
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    record_seen(root, "seat:a", &ids).unwrap();
    if n > 0 {
        let dir = mailbox_dir(root);
        fs::create_dir_all(dir.join(".deliveries/handover")).unwrap();
        fs::write(dir.join(".deliveries/m0.json"), "{\"delivered\":1}").unwrap();
        let uuid = "01a2ba9c-c816-79c1-adf4-255aae9bdcc0";
        fs::write(
            dir.join(format!(".deliveries/handover/m0.{uuid}.json")),
            "{}",
        )
        .unwrap();
    }
    let report = output(root, &["--json"]);
    assert_eq!(
        (&report["complete"], &report["mails"]),
        (&json!(true), &json!(n)),
        "{report}"
    );
}

/// The archive a deletion names in its last line.
fn named(out: &str) -> PathBuf {
    let (_, rest) = out.split_once("Archive: ").unwrap();
    PathBuf::from(rest.split_once(". ").unwrap().0)
}

fn names(dir: &Path) -> Vec<String> {
    files_in(dir, false).into_keys().collect()
}

fn archives(root: &Path) -> Vec<PathBuf> {
    let found = entries(&archive_folder(root)).unwrap().into_iter();
    found
        .filter(|p| p.extension() == Some("gz".as_ref()))
        .collect()
}

/// The newest archive of this project.
fn newest(root: &Path) -> PathBuf {
    let mut all = archives(root);
    all.sort_by_key(|p| p.metadata().unwrap().modified().unwrap());
    all.pop().unwrap()
}

/// The records of `id` in the mailbox `dir`.
fn records_of(dir: &Path, id: &str) -> Vec<String> {
    let all = names(dir).into_iter();
    all.filter(|p| p.contains('/') && owner(p) == Some(id))
        .collect()
}

/// A thread joined on every way out of a test, also a failing assertion:
/// its stop flag is set first, also while the test unwinds.
struct Joined<T>(Arc<AtomicBool>, Option<std::thread::JoinHandle<T>>);

fn joined<T: Send + 'static>(
    stop: &Arc<AtomicBool>,
    f: impl FnOnce() -> T + Send + 'static,
) -> Joined<T> {
    Joined(stop.clone(), Some(std::thread::spawn(f)))
}

impl<T> Joined<T> {
    fn join(mut self) -> T {
        self.0.store(true, SeqCst);
        self.1
            .take()
            .unwrap()
            .join()
            .expect("the thread ended well")
    }
}

impl<T> Drop for Joined<T> {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
        if let Some(thread) = self.1.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn story_4595_delete_then_restore_brings_back_every_byte() {
    for n in [0, 1, 1000] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, n);
        let before = files_in(&dir, false);
        let ran = person_runs(root, &[], &format!(" {n} \n"));
        if n == 0 {
            let out = ran.result.unwrap();
            assert_eq!(out, "No old mail to delete; no archive was written.");
            assert!(ran.err.is_empty(), "no question: {}", ran.err);
            assert!(!archive_folder(root).exists() || archives(root).is_empty());
            continue;
        }
        let question = format!("Type the number of mails to delete them ({n}): ");
        assert_eq!(ran.err, question);
        let would = format!("{n} old mails would be archived");
        assert!(ran.out.contains(&would), "{}", ran.out);
        let out = ran.result.unwrap();
        let files = n + 2 + n;
        let start = format!("{n} mails deleted ({files} files). Archive: ");
        assert!(out.starts_with(&start), "{out}");
        let path = named(&out);
        let shown = path.display();
        let again = format!("Bring them back with: aida mailbox purge --restore {shown}");
        assert!(out.ends_with(&again), "{out}");
        assert_eq!(names(&dir), ["fresh.json"]);
        assert!(!root.join(".aida/mailbox-purge").exists(), "no work folder");
        restore_from(root, &path, &[]).unwrap();
        assert_eq!(files_in(&dir, false), before, "every byte, mode and time");
    }
}

// trace:TASK-4436 | ai:claude
#[test]
fn story_4595_delete_with_an_age_takes_only_the_older_mail() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    fs::create_dir_all(dir.join(".deliveries/handover")).unwrap();
    for (id, days) in [("d100", 100), ("d80", 80), ("d40", 40), ("d1", 1)] {
        let time = Utc::now() - chrono::Duration::days(days);
        quiet(root, id, json!({"timestamp": time.timestamp_millis()}));
        record_seen(root, "seat:a", &[id]).unwrap();
        let uuid = "01a2ba9c-c816-79c1-adf4-255aae9bdcc0";
        fs::write(dir.join(format!(".deliveries/{id}.json")), "{}").unwrap();
        let handover = format!(".deliveries/handover/{id}.{uuid}.json");
        fs::write(dir.join(handover), "{}").unwrap();
    }
    let older = |p: &str| p.contains("d100") || p.contains("d80");
    let before = files_in(&dir, true);
    let mut stays = before.clone();
    stays.retain(|p, _| !older(p));
    assert_eq!((before.len(), stays.len()), (16, 8));
    // Without an age three mails are old, with this one two.
    assert_eq!(output(root, &["--json"])["mails"], 3);
    let age = ["--older-than", "60d"];
    let report = output(root, &["--older-than", "60d", "--json"]);
    assert_eq!(report["mails"], 2);
    // The number without the age deletes nothing.
    let ran = person_runs(root, &age, "3\n");
    let question = "Type the number of mails to delete them (2): ";
    assert_eq!(ran.err, question);
    assert!(failed(ran).starts_with("Nothing was changed. Archive: "));
    assert_eq!(files_in(&dir, true), before);
    let ran = person_runs(root, &age, "2\n");
    assert_eq!(ran.err, question);
    let shown = "2 old mails would be archived (8 files";
    assert!(ran.out.contains(shown), "{}", ran.out);
    let out = ran.result.unwrap();
    assert!(out.starts_with("2 mails deleted (8 files). "), "{out}");
    assert_eq!(files_in(&dir, true), stays, "every byte, mode and time");
    let rows = rows_of(&named(&out));
    assert_eq!(rows[0]["mails"], 2);
    let kept = rows.iter().filter_map(|r| r["path"].as_str());
    let mut kept: Vec<_> = kept.filter(|p| !p.contains('/')).collect();
    kept.sort();
    assert_eq!(kept, ["d100.json", "d80.json"]);
}

#[test]
fn story_4595_delete_every_cause_of_the_person_check_at_both_places() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    let refused = |err: &str, cause: &str| {
        assert!(err.contains(&format!("({cause})")), "{err}");
        let plain = "open a plain terminal outside a seat";
        assert!(err.contains(plain), "{err}");
        assert_eq!(files_in(&dir, true), before, "{cause}: nothing changed");
    };
    for (key, cause) in CAUSES {
        // First place: before anything is read; no report, no archive.
        let ran = runs(root, &["--delete"], "1\n", &[(key, "1")], true);
        assert!(ran.out.is_empty() && ran.err.is_empty(), "{key}");
        refused(&failed(ran), cause);
        // Second place: the seam changes after the number was typed.
        let ran = runs_then(root, &["--delete"], "1\n", &[], true, Some(key), QUIET);
        assert!(ran.err.ends_with("(1): "), "{key}: asked first");
        refused(&failed(ran), cause);
    }
    let cause = "no terminal at input or error output";
    refused(&failed(runs(root, &["--delete"], "1\n", &[], false)), cause);
    let checkout = root.to_path_buf();
    at("typed", move || terminal(&checkout, false));
    refused(&failed(person_runs(root, &[], "1\n")), cause);
    // With every input clear it deletes.
    assert!(person_runs(root, &[], "1\n").result.is_ok());
}

#[test]
fn story_4595_delete_only_the_exact_number_starts_it() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 2);
    let before = files_in(&dir, true);
    let long = format!("2{}\n", " ".repeat(70));
    for answer in ["3\n", "\n", "", "2 x\n", "02\n", "+2\n", long.as_str()] {
        let err = failed(person_runs(root, &[], answer));
        let nothing = "Nothing was changed. Archive: ";
        assert!(err.starts_with(nothing), "{answer:?}: {err}");
        assert_eq!(files_in(&dir, true), before, "{answer:?}");
    }
    // A number right for the choice, while the archive holds another.
    let fewer = only_m0(root);
    let first = archives(root);
    let folder = archive_folder(root);
    at("archived", move || {
        let new = entries(&folder).unwrap().into_iter();
        let new = new.into_iter().find(|p| !first.contains(p)).unwrap();
        fs::copy(&fewer, new).unwrap();
    });
    let err = failed(person_runs(root, &[], "2\n"));
    assert!(err.contains("nothing was deleted"), "{err}");
    assert_eq!(files_in(&dir, true), before);
    // Blanks around it are allowed.
    assert!(person_runs(root, &[], "\t 2 \r\n").result.is_ok());
}

/// A verified archive of this project that holds only `m0` of the old mail.
fn only_m0(root: &Path) -> PathBuf {
    let path = archive(root);
    let mut rows = rows_of(&path);
    rows.retain(|r| r.get("format").is_some() || owner(r["path"].as_str().unwrap()) == Some("m0"));
    let bytes: u64 = rows[1..].iter().map(|r| r["size"].as_u64().unwrap()).sum();
    rows[0]["files"] = json!(rows.len() - 1);
    (rows[0]["mails"], rows[0]["bytes"]) = (json!(1), json!(bytes));
    let copy = path.with_file_name("fewer.jsonl.gz");
    let mut gzip = GzEncoder::new(fs::File::create(&copy).unwrap(), Compression::fast());
    for row in rows {
        writeln!(gzip, "{row}").unwrap();
    }
    gzip.finish().unwrap();
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(path).unwrap();
    copy
}

#[test]
fn story_4595_delete_what_changes_between_archive_and_removal_stays() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 0);
    let seven = [
        "changed", "thread", "asked", "link", "removed", "moved", "receipt",
    ];
    for id in seven {
        quiet(root, id, json!({}));
    }
    record_seen(root, "seat:a", &["receipt"]).unwrap();
    let report = output(root, &["--json"]);
    assert_eq!(report["mails"], 7, "{report}");
    // After the number: a mail changed, an answer and an open question.
    let (folder, checkout) = (dir.clone(), root.to_path_buf());
    at("typed", move || {
        fs::write(folder.join("changed.json"), "{}").unwrap();
        let now = Utc::now().timestamp_millis();
        let answer = json!({"thread_id":"thread","timestamp":now});
        quiet(&checkout, "answer", answer);
        let person = json!({"kind":"agent","agent":"person:joe"});
        let ask = json!({"thread_id":"asked","intent":"request","to":person});
        quiet(&checkout, "question", ask);
        // After the second choice: a link, a removal, a change, a newer receipt.
        at("chosen", move || after_the_choice(&folder));
    });
    let out = person_runs(root, &[], "7\n").result.unwrap();
    assert!(out.starts_with("1 mails deleted (1 files)"), "{out}");
    let stay = "\n5 archived mails stay: 3 have a reason to stay now or changed after the archive was written, 2 differ from the archive or a new file took their place.";
    assert!(out.contains(stay), "{out}");
    let records = "\n1 receipts or delivery records stay";
    assert!(out.contains(records), "{out}");
    let left = names(&dir);
    for kept in ["changed", "thread", "asked", "link", "moved"] {
        let kept = format!("{kept}.json");
        assert!(left.contains(&kept), "{kept}: {left:?}");
    }
    assert!(dir.join("link.json").is_symlink());
    assert!(!left.contains(&"receipt.json".into()) && !left.contains(&"removed.json".into()));
    let newer = left.iter().any(|k| k.ends_with("/receipt.txt"));
    assert!(newer, "the newer receipt stays");
}

/// What changes between the second choice and the first look.
fn after_the_choice(folder: &Path) {
    let link = folder.join("link.json");
    fs::rename(&link, folder.join("aside")).unwrap();
    std::os::unix::fs::symlink(folder.join("aside"), &link).unwrap();
    fs::remove_file(folder.join("removed.json")).unwrap();
    let moved = folder.join("moved.json");
    let text = fs::read_to_string(&moved).unwrap();
    fs::write(moved, text.replace("hello", "HELLO")).unwrap();
    let receipts = files_in(folder, false).into_keys();
    let receipt = receipts.into_iter().find(|k| k.ends_with("/receipt.txt"));
    fs::write(folder.join(receipt.unwrap()), "newer").unwrap();
}

#[test]
fn story_4595_delete_beside_another_run_or_a_restore_is_refused() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let first = archive(root);
    let before = files_in(&dir, true);
    // The lock is the mailbox folder's own handle.
    let held = fs::File::open(&dir).unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    let busy = "another deletion or restore of this mail is running";
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(err.contains(busy), "{err}");
    let err = format!("{:#}", restore_from(root, &first, &[]).unwrap_err());
    assert!(err.contains(busy), "{err}");
    assert_eq!(files_in(&dir, true), before);
    drop(held);
    assert!(person_runs(root, &[], "1\n").result.is_ok());
}

#[test]
fn story_4595_delete_an_archive_changed_after_its_check_deletes_nothing() {
    for how in ["changed", "replaced", "unwritable", "damaged"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let before = files_in(&dir, true);
        let folder = archive_folder(root);
        let saved = Rc::new(RefCell::new(None));
        let place = root.to_path_buf();
        let change = move || {
            let path = newest(&place);
            if how == "changed" || how == "damaged" {
                let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(b"x").unwrap();
            } else {
                let copy = path.with_extension("copy");
                fs::copy(&path, &copy).unwrap();
                fs::rename(copy, path).unwrap();
            }
        };
        match how {
            // Damaged before its full check, after the step named it verified.
            "damaged" => at("archived", change),
            "unwritable" => {
                // A write that fails while the archive is written: a full disk.
                let (place, keep) = (folder.clone(), saved.clone());
                at("write", move || {
                    let mut perms = fs::metadata(&place).unwrap().permissions();
                    *keep.borrow_mut() = Some(perms.clone());
                    perms.set_readonly(true);
                    fs::set_permissions(&place, perms).unwrap();
                });
            }
            _ => at("chosen", change),
        }
        let err = failed(person_runs(root, &[], "1\n"));
        let perms = saved.borrow_mut().take();
        let reached = perms.is_some() == (how == "unwritable");
        assert!(reached, "{how}: the write was reached");
        if let Some(perms) = perms {
            fs::set_permissions(&folder, perms).unwrap();
            assert!(err.contains("Permission denied"), "the write failed: {err}");
        }
        if how == "changed" || how == "replaced" {
            let nothing = "changed after its check; nothing was deleted";
            assert!(err.contains(nothing), "{how}: {err}");
        }
        assert_eq!(files_in(&dir, true), before, "{how}");
    }
}

/// The ways an archive stops being the private file it was at its check.
fn spoil(path: &Path, how: &str) {
    match how {
        "mode" => fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap(),
        "link" => fs::hard_link(path, path.with_extension("second")).unwrap(),
        _ => {
            let aside = path.with_extension("aside");
            fs::rename(path, &aside).unwrap();
            std::os::unix::fs::symlink(&aside, path).unwrap();
        }
    }
}

#[test]
fn story_4595_delete_an_archive_that_is_no_longer_private_deletes_nothing() {
    for how in ["mode", "link", "symlink"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let before = files_in(&dir, true);
        let place = root.to_path_buf();
        at("typed", move || spoil(&newest(&place), how));
        let err = failed(person_runs(root, &[], "1\n"));
        let nothing = "changed after its check; nothing was deleted";
        assert!(err.contains(nothing), "{how}: {err}");
        assert_eq!(files_in(&dir, true), before, "{how}");
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_archive_replaced_between_two_mails_stops() {
    for how in ["replaced", "gone", "mode", "link"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 2);
        let m1 = records_of(&dir, "m1");
        let place = root.to_path_buf();
        at("mail", move || {
            let path = newest(&place);
            let copy = path.with_extension("copy");
            fs::copy(&path, &copy).unwrap();
            match how {
                "replaced" => fs::rename(copy, path).unwrap(),
                "mode" => fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap(),
                "link" => fs::hard_link(&path, path.with_extension("second")).unwrap(),
                _ => fs::remove_file(path).unwrap(),
            }
        });
        let err = failed(person_runs(root, &[], "2\n"));
        let stop = "stopped after 1 mails were deleted; the rest is in place.";
        assert!(err.starts_with(stop), "{how}: {err}");
        assert!(err.contains("The same command goes on"), "{how}: {err}");
        assert!(err.contains("changed after its check"), "{how}: {err}");
        assert!(dir.join("m1.json").is_file(), "{how}: m1 stays");
        assert!(!dir.join("m0.json").exists(), "{how}");
        assert!(records_of(&dir, "m0").is_empty(), "{how}: went with m0");
        assert_eq!(records_of(&dir, "m1"), m1, "{how}: no further removal");
    }
}

#[test]
fn story_4595_delete_refuses_before_reading_and_without_a_permit() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    for age in ["6d", "1h", "7d"] {
        let err = failed(person_runs(root, &["--older-than", age], ""));
        let week = "--delete takes only mail older than 7 days";
        assert_eq!(err.contains(week), age != "7d", "{age}: {err}");
    }
    for other in ["--json", "--list", "--archive", "--yes"] {
        let argv = ["mailbox", "purge", "--delete", other];
        assert!(MailboxArgs::try_parse_from(argv).is_err(), "{other}");
    }
    let restore = ["--restore", "/x.jsonl.gz", "--id", "a"];
    let argv = [&["mailbox", "purge", "--delete"][..], &restore].concat();
    assert!(MailboxArgs::try_parse_from(argv).is_err());
    assert_eq!(files_in(&dir, true), before);
    // Without an admitted permit nothing is written, also no archive.
    let tmp = fixture();
    let root = tmp.path();
    written(root, "old");
    fs::remove_file(mailbox_dir(root).join(".source-id")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(err.contains("gives no write permit"), "{err}");
    assert!(!archive_folder(root).exists() || archives(root).is_empty());
}

#[test]
fn story_4595_delete_refuses_an_incomplete_choice_and_names_the_cause() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    fs::create_dir(dir.join("odd\nname.json")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    let unsafe_name = "could not be read safely, for example: odd\\nname.json.";
    assert!(err.contains(unsafe_name), "{err}");
    let nothing = "Nothing is deleted while not everything could be checked.";
    assert!(err.contains(nothing), "{err}");
    fs::remove_dir(dir.join("odd\nname.json")).unwrap();
    // A work folder in git's list that is gone, and a receipt to look up.
    let gone = format!("gone-{}", uuid::Uuid::new_v4().simple());
    let gone = root.parent().unwrap().join(gone);
    let git = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&gone)
        .status();
    assert!(git.unwrap().success());
    fs::remove_dir_all(&gone).unwrap();
    let seat = json!({"to":{"kind":"agent","agent":"seat:two"}});
    quiet(root, "seat", seat);
    let before = files_in(&dir, true);
    let err = failed(person_runs(root, &[], "2\n"));
    let named = format!("gone from disk: {}. `git worktree prune` takes them off its list, if you decide to run it.", gone.display());
    assert!(err.contains(&named), "{err}");
    assert_eq!(files_in(&dir, true), before);
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_store_mail_after_the_number_deletes_nothing() {
    for place in ["folder", "branch"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let before = files_in(&dir, true);
        let store = root.join(".aida-store");
        at("typed", move || publish(&store, place == "branch"));
        let err = failed(person_runs(root, &[], "1\n"));
        let nothing = "holds mail; nothing was deleted. Archive: ";
        assert!(err.contains(nothing), "{place}: {err}");
        let kept = named(&format!("{err}. ")).is_file();
        assert!(kept, "{place}: the archive stays");
        assert_eq!(files_in(&dir, true), before, "{place}");
    }
}

/// A copy of `m0.json` in the store folder, or published to the store
/// branch and gone from the folder.
fn publish(store: &Path, branch: bool) {
    let mail = store.join("mailbox/m0.json");
    fs::create_dir_all(mail.parent().unwrap()).unwrap();
    fs::write(&mail, "{}").unwrap();
    if branch {
        crate::test_git::submodule::git(store, &["add", "mailbox/m0.json"]);
        let who = ["-c", "user.email=t@example.test", "-c", "user.name=test"];
        let quiet = ["-c", "maintenance.auto=false", "-c", "gc.auto=0"];
        let commit = [&quiet[..], &who, &["commit", "-qm", "mail"]].concat();
        crate::test_git::submodule::git(store, &commit);
        fs::remove_file(&mail).unwrap();
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_records_stay_while_a_new_mail_has_the_name() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let records = records_of(&dir, "m0");
    assert_eq!(records.len(), 3, "{records:?}");
    // Written without a permit, after its namesake went: under the lock.
    let checkout = root.to_path_buf();
    at("removed", move || drop(quiet(&checkout, "m0", json!({}))));
    let out = person_runs(root, &[], "1\n").result.unwrap();
    assert!(out.starts_with("1 mails deleted (1 files)"), "{out}");
    let stay = "\n3 receipts or delivery records stay";
    assert!(out.contains(stay), "{out}");
    assert_eq!(records_of(&dir, "m0"), records);
    // Any error but absence of that name stops the run, records in place.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    at("removed", || FAILS.set(Some("m0.json".into())));
    let ran = person_runs(root, &[], "1\n");
    FAILS.set(None);
    let err = failed(ran);
    let stop = "stopped after 1 mails were deleted; the rest is in place. 3 receipts or delivery records of the last mail stay; without their mail they have no effect. Archive: ";
    assert!(err.starts_with(stop), "{err}");
    let shown = format!("Archive: {}.", newest(root).display());
    assert!(err.contains(&shown), "{err}");
    assert!(err.contains("Input/output error"), "{err}");
    assert_eq!(records_of(&dir, "m0"), records);
    // A receipt that differs from the archive is still there: counted.
    for n in [1, 2] {
        let tmp = fixture();
        let (root, last) = (tmp.path(), format!("m{}", n - 1));
        let dir = mailbox_dir(root);
        old(root, n);
        let folder = dir.clone();
        at("chosen", move || {
            let receipt = records_of(&folder, "m0")
                .into_iter()
                .find(|r| r.ends_with(".txt"));
            fs::write(folder.join(receipt.unwrap()), "changed").unwrap();
            at("removed", move || FAILS.set(Some(format!("{last}.json"))));
        });
        let ran = person_runs(root, &[], &format!("{n}\n"));
        FAILS.set(None);
        // Of the last mail only, not of the mail before it.
        let left = [
            "3 receipts or delivery records",
            "1 receipts or delivery records",
        ];
        let err = failed(ran);
        assert!(
            err.contains(&format!("{} of the last mail stay", left[n - 1])),
            "{err}"
        );
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_file_replaced_after_its_reading_stays() {
    // By a rename, or removed and written anew, after the reading and
    // before the last look; and a record replaced the same way.
    for (how, path) in [
        ("rename", "m0.json"),
        ("new", "m0.json"),
        ("rename", ".deliveries/m0.json"),
    ] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let file = dir.join(path);
        let bytes = fs::read(&file).unwrap();
        let place = file.clone();
        at("read", move || {
            let copy = place.with_extension("copy");
            fs::write(&copy, &bytes).unwrap();
            match how {
                "rename" => fs::rename(copy, &place).unwrap(),
                _ => {
                    fs::remove_file(&place).unwrap();
                    fs::rename(copy, &place).unwrap();
                }
            }
        });
        let out = person_runs(root, &[], "1\n").result.unwrap();
        let case = format!("{how} {path}");
        assert!(file.is_file(), "{case}: the new file stays");
        if path == "m0.json" {
            assert!(
                out.starts_with("0 mails deleted (0 files)"),
                "{case}: {out}"
            );
            let counted = "1 archived mails stay: 0 have a reason to stay now or changed after the archive was written, 1 differ";
            assert!(out.contains(counted), "{case}: {out}");
            assert_eq!(records_of(&dir, "m0").len(), 3, "{case}");
        } else {
            assert!(
                out.starts_with("1 mails deleted (3 files)"),
                "{case}: {out}"
            );
            let counted = "\n1 receipts or delivery records stay";
            assert!(out.contains(counted), "{case}: {out}");
        }
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_mail_written_in_place_after_its_reading_stays() {
    use std::os::unix::fs::FileExt;
    for how in ["longer", "size", "mtime"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let records = records_of(&dir, "m0");
        let path = dir.join("m0.json");
        let text = fs::read_to_string(&path).unwrap();
        // A descriptor opened before the reading, as a writer would hold it.
        let held = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mtime = held.metadata().unwrap().modified().unwrap();
        let new = match how {
            "longer" => text.replace("hello", "hello, longer"),
            _ => text.replace("hello", "HELLO"),
        };
        assert_ne!(new, text);
        let written = new.clone();
        at("read", move || {
            held.write_all_at(written.as_bytes(), 0).unwrap();
            if how == "mtime" {
                held.set_modified(mtime).unwrap();
            }
        });
        let out = person_runs(root, &[], "1\n").result.unwrap();
        assert!(out.starts_with("0 mails deleted (0 files)"), "{how}: {out}");
        assert!(out.contains("\n1 archived mails stay"), "{how}: {out}");
        assert_eq!(fs::read_to_string(&path).unwrap(), new, "{how}");
        assert_eq!(records_of(&dir, "m0"), records, "{how}");
    }
}

/// Message `id` to `lane-bot` as the message writer writes it.
fn message(id: &str, body: &str) -> Message {
    let now = Utc::now().timestamp_millis();
    let message = json!({"id": id, "thread_id": id, "from": "seat:one", "body": body,
        "to": {"kind":"agent","agent":"lane-bot"}, "timestamp": now});
    serde_json::from_value(message).unwrap()
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_registered_writer_waits_for_the_lock() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    // Under the lock, after `m0` went: a writer of a new `m0` starts.
    let early = Rc::new(Cell::new(None));
    let writer: Rc<RefCell<Option<Joined<()>>>> = Rc::default();
    let (seen, thread, checkout) = (early.clone(), writer.clone(), root.to_path_buf());
    at("removed", move || {
        let path = mailbox_dir(&checkout).join("m0.json");
        let write = move || {
            let new = message("m0", "new");
            aida_core::mailbox::write_local_message(&checkout, &new).unwrap()
        };
        *thread.borrow_mut() = Some(joined(&Arc::default(), write));
        std::thread::sleep(Duration::from_millis(300));
        seen.set(Some(path.exists()));
    });
    let out = person_runs(root, &[], "1\n").result;
    let thread = writer.borrow_mut().take().expect("the writer started");
    thread.join();
    assert_eq!(early.get(), Some(false), "not written under the lock");
    let out = out.unwrap();
    assert!(out.starts_with("1 mails deleted (4 files)"), "{out}");
    let text = fs::read_to_string(dir.join("m0.json")).unwrap();
    assert!(
        text.contains("\"new\""),
        "its file is there, untouched: {text}"
    );
}

/// The record of this mailbox's lifecycle source, as JSON, and its path.
fn source_record(root: &Path) -> (PathBuf, Value) {
    let sources = root.join(".git/aida/mail-lifecycle/sources");
    let mailbox = mailbox_dir(root).canonicalize().unwrap();
    for path in entries(&sources).unwrap() {
        let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let at = PathBuf::from(record["mailbox"].as_str().unwrap_or_default());
        if at.canonicalize().ok() == Some(mailbox.clone()) {
            return (path, record);
        }
    }
    panic!("no source record in {}", sources.display())
}

/// A permit of this process, taken outside the deletion.
fn foreign_permit(root: &Path) -> aida_core::mailbox_lifecycle::LocalPermit {
    let _guard = AmbientGuard::hermetic(root, None);
    aida_core::mailbox_lifecycle::admit_local_write(root)
        .unwrap()
        .unwrap()
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_living_foreign_permit_stops_the_run() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    let other = foreign_permit(root);
    let short = Duration::from_millis(200);
    let ran = runs_then(root, &["--delete"], "1\n", &[], true, None, short);
    let err = failed(ran);
    assert!(
        err.starts_with("stopped after 0 mails were deleted"),
        "{err}"
    );
    assert!(err.contains("1 other writers of this mailbox"), "{err}");
    assert_eq!(files_in(&dir, true), before, "nothing of that mail is gone");
    // The same row, now of a process proven dead, does not stop it.
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let probe = aida_core::process_probe::ProbeSource::system();
    let dead = probe.capture(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    // Made dead after the deletion took its own permit, which reaps dead rows.
    let checkout = root.to_path_buf();
    at("read", move || {
        let (path, mut record) = source_record(&checkout);
        let rows = record["permits"].as_array_mut().unwrap();
        assert_eq!(rows.len(), 2, "the foreign row and the deletion's");
        rows[0]["holder"] = serde_json::to_value(dead).unwrap();
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    });
    let ran = runs_then(root, &["--delete"], "1\n", &[], true, None, short);
    assert!(ran.result.unwrap().starts_with("1 mails deleted (4 files)"));
    drop(other);
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_writer_beside_two_thousand_deletions_is_always_covered() {
    use aida_core::mailbox_lifecycle::{cover_local_write, AdmissionCoverage as Cover};
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 0);
    for n in 0..2000 {
        quiet(root, &format!("n{n}"), json!({}));
    }
    // From the first mail on: 200 mails, each as the message writer does.
    let uncovered = Arc::new(AtomicUsize::new(0));
    let writer: Rc<RefCell<Option<Joined<()>>>> = Rc::default();
    let (count, thread, checkout) = (uncovered.clone(), writer.clone(), root.to_path_buf());
    at("read", move || {
        let write = move || {
            for n in 0..200 {
                let coverage = cover_local_write(&checkout).unwrap();
                let text = serde_json::to_string(&message(&format!("w{n}"), "w")).unwrap();
                let path = mailbox_dir(&checkout).join(format!("w{n}.json"));
                aida_core::write_atomic_mode(&path, text.as_bytes(), 0o600).unwrap();
                match coverage {
                    Cover::Admitted(permit) => permit.complete().unwrap(),
                    Cover::Uncovered(_) => {
                        count.fetch_add(1, SeqCst);
                    }
                }
            }
        };
        *thread.borrow_mut() = Some(joined(&Arc::default(), write));
    });
    let out = person_runs(root, &[], "2000\n").result;
    writer
        .borrow_mut()
        .take()
        .expect("the writer started")
        .join();
    let out = out.unwrap();
    assert!(out.starts_with("2000 mails deleted (2000 files)"), "{out}");
    assert_eq!(uncovered.load(SeqCst), 0, "every write had its permit");
    let left = names(&dir);
    assert_eq!(left.len(), 201, "fresh and all 200: {left:?}");
    assert!((0..200).all(|n| left.contains(&format!("w{n}.json"))));
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_mail_that_stays_is_in_every_listing() {
    let tmp = fixture();
    let root = tmp.path().to_path_buf();
    old(&root, 0);
    for n in 0..1000 {
        quiet(&root, &format!("n{n}"), json!({}));
    }
    let now = Utc::now().timestamp_millis();
    for n in 0..3 {
        quiet(&root, &format!("stay{n}"), json!({"timestamp": now}));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let missing = Arc::new(Mutex::new(Vec::new()));
    let (flag, gaps, checkout) = (stop.clone(), missing.clone(), root.clone());
    let lists = joined(&stop, move || {
        let mut listings = 0;
        while !flag.load(SeqCst) {
            for listed in [
                crate::mailbox_store::read_local_messages(&checkout).ok(),
                aida_core::mailbox::read_local_messages(&checkout).ok(),
            ] {
                let Some(listed) = listed else { continue };
                listings += 1;
                let ids: HashSet<_> = listed.iter().map(|m| m.id.as_str()).collect();
                for id in ["fresh", "stay0", "stay1", "stay2"] {
                    if !ids.contains(id) {
                        gaps.lock()
                            .unwrap()
                            .push(format!("{id} in listing {listings}"));
                    }
                }
            }
        }
        listings
    });
    let out = person_runs(&root, &[], "1000\n").result;
    let listings = lists.join();
    assert!(out.unwrap().starts_with("1000 mails deleted"));
    assert!(listings > 0);
    assert_eq!(*missing.lock().unwrap(), Vec::<String>::new());
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_stopped_run_goes_on_and_restores_every_byte() {
    // After the mail, after its first record, between two mails.
    for (stage, left) in [("removed", 3), ("record", 2), ("mail", 0)] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 2);
        let before = files_in(&dir, false);
        at(stage, || panic!("stopped by the test"));
        let ran = catch_unwind(AssertUnwindSafe(|| person_runs(root, &[], "2\n")));
        assert!(ran.is_err(), "{stage}");
        let first = archives(root);
        assert!(!dir.join("m0.json").exists() && dir.join("m1.json").is_file());
        assert_eq!(records_of(&dir, "m0").len(), left, "{stage}");
        // An ordinary new run takes the rest; the records left have no mail.
        assert_eq!(output(root, &["--json"])["mails"], 1, "{stage}");
        let out = person_runs(root, &[], "1\n").result.unwrap();
        assert!(
            out.starts_with("1 mails deleted (2 files)"),
            "{stage}: {out}"
        );
        let rest: Vec<_> = names(&dir)
            .into_iter()
            .filter(|n| n != "fresh.json")
            .collect();
        assert_eq!(rest, records_of(&dir, "m0"), "{stage}");
        restore_from(root, &first[0], &[]).unwrap();
        assert_eq!(files_in(&dir, false), before, "{stage}: every byte");
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_unknown_id_names_the_archive_list() {
    let tmp = fixture();
    let root = tmp.path();
    old(root, 0);
    let read = || {
        let _shared = ARCHIVE_MODE.read().unwrap_or_else(|e| e.into_inner());
        let _guard = AmbientGuard::hermetic(root, None);
        let argv = ["mailbox", "read", "gone'1"];
        let cmd = MailboxArgs::try_parse_from(argv).unwrap().inner;
        let err = crate::mailbox_cmd::handle_mailbox_command(&cmd, &root.join(".aida-store"));
        let hint = archive_hint(root, "gone'1");
        (format!("{:#}", err.unwrap_err()), hint)
    };
    assert!(!archive_folder(root).exists());
    let (without, hint) = read();
    assert_eq!(hint, None, "without an archive folder no line more");
    // With an archive folder: one line more, the error stays as it is.
    let folder = archive_folder(root);
    let mut make = fs::DirBuilder::new();
    make.mode(0o700).recursive(true).create(folder).unwrap();
    let (with, hint) = read();
    assert_eq!(with, without);
    let line = "Old mail may be in an archive: aida mailbox purge --list 'gone'\"'\"'1'";
    assert_eq!(hint.as_deref(), Some(line));
}

const WORKER: &str = "AIDA_STORY_4595_INBOX";
const FRESH: &str = "freshmail";

/// `aida mailbox inbox bob` in this process, its exit code as the process's.
// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_inbox_worker() {
    let env = aida_core::exec_context::Environment::capture();
    let Some(root) = env.get(WORKER) else {
        return;
    };
    let root = PathBuf::from(root);
    let _guard = AmbientGuard::hermetic_and(&root, None, &[("AIDA_USER", Some("bob"))]);
    let cmd = MailboxArgs::try_parse_from(["mailbox", "inbox", "bob"]).unwrap();
    let code =
        match crate::mailbox_cmd::handle_mailbox_command(&cmd.inner, &root.join(".aida-store")) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("worker error: {e:#}");
                1
            }
        };
    std::io::stdout().flush().unwrap();
    std::process::exit(code);
}

/// `mailbox inbox bob` in a process of its own: exit code and output.
fn inbox(root: &Path) -> (i32, String) {
    let name = "mailbox_cmd::mailbox_purge::delete::delete_tests::story_4595_delete_inbox_worker";
    let out = std::process::Command::new(crate::aida_exe_path())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(WORKER, root)
        .env_remove("AIDA_HANDLE")
        .env_remove("AIDA_AGENT_NAME")
        .env_remove("AIDA_SESSION_ROLE")
        .env_remove("AIDA_AGENT_TYPE")
        .env_remove("AIDA_HOOK_PAYLOAD")
        .env_remove("CLAUDE_PID")
        .current_dir(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    (out.status.code().unwrap_or(-1), text.into_owned())
}

/// Every read mark of the mailbox `dir`: only `bob`'s reader writes one.
fn marks(dir: &Path) -> BTreeMap<String, (Vec<u8>, u32, i64, i64)> {
    let mut all = files_in(&dir.join(".read-receipts"), true);
    all.extend(files_in(&dir.join(".read"), true));
    all
}

/// The deletion slowed to one mail in two milliseconds, from the first on.
fn slow() {
    at("mail", || {
        std::thread::sleep(Duration::from_millis(2));
        slow();
    });
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_inbox_beside_a_deletion_marks_only_what_it_showed() {
    // The store is a work folder of the same repository: a read is complete.
    let tmp = crate::test_git::submodule::repo();
    let root = tmp.path().to_path_buf();
    let store = crate::test_git::git_command()
        .arg("-C")
        .arg(&root)
        .args(["worktree", "add", "-q", "--detach", ".aida-store"])
        .status();
    assert!(store.unwrap().success());
    let registry = root.join(".aida-store/registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(
        registry.join("team.toml"),
        "[members]\njoe = [\"advisor\"]\n",
    )
    .unwrap();
    let now = Utc::now().timestamp_millis();
    let bob = json!({"kind": "agent", "agent": "bob"});
    let body = format!("{FRESH} body");
    mail(
        &root,
        FRESH,
        json!({"to": bob, "timestamp": now, "body": body}),
    );
    for n in 0..1500 {
        quiet(&root, &format!("n{n}"), json!({}));
    }
    let dir = mailbox_dir(&root);
    assert!(marks(&dir).is_empty());
    // From the second choice on, readers one after the other while the
    // deletion runs; each answer kept with whether the read marks changed.
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Rc<RefCell<Option<Joined<_>>>> = Rc::default();
    let (flag, checkout, slot) = (stop.clone(), root.clone(), readers.clone());
    let stops = stop.clone();
    at("chosen", move || {
        let read = move || {
            let (mut answers, dir) = (Vec::new(), mailbox_dir(&checkout));
            while !flag.load(SeqCst) {
                let before = marks(&dir);
                let (code, text) = inbox(&checkout);
                answers.push((code, text, marks(&dir) != before));
            }
            answers
        };
        *slot.borrow_mut() = Some(joined(&stops, read));
        slow();
    });
    let out = person_runs(&root, &[], "1500\n").result;
    let readers = readers.borrow_mut().take();
    assert!(out.unwrap().starts_with("1500 mails deleted"));
    let answers = readers.expect("readers started").join();
    let mut disturbed = 0;
    for (code, text, marked) in &answers {
        let complete = *code == 0 && !text.contains("partial") && !text.contains("incomplete");
        disturbed += usize::from(!complete);
        // Marked only what it showed, in a view it called complete.
        if *marked {
            assert!(
                complete && text.contains(FRESH),
                "marked unshown: {code} {text}"
            );
        }
    }
    let saw = |(c, t, _): &(i32, String, bool)| format!("{c}: {}", t.lines().last().unwrap_or(""));
    let seen: Vec<_> = answers.iter().map(saw).collect();
    assert!(disturbed > 0, "no reader read beside a removal: {seen:?}");
    // The first read after the deletion is complete and shows the mail.
    let (code, text) = inbox(&root);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains(FRESH) && !text.contains("partial"), "{text}");
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_archive_that_is_not_the_choice_deletes_nothing() {
    for how in ["other", "more", "twice", "sha256"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 0);
        quiet(root, "m0", json!({}));
        let place = root.to_path_buf();
        // An equally old mail of its size; a private archive, the same header.
        at("archived", move || {
            let dir = mailbox_dir(&place);
            quiet(&place, "m1", json!({}));
            let m1 = record(&dir, &dir.join("m1.json")).unwrap();
            let path = newest(&place);
            let swap = copy_as(&path, "swap.jsonl.gz", |rows| match how {
                "other" => rows[1] = m1,
                "more" => rows.push(m1),
                "twice" => rows.push(rows[1].clone()),
                _ => rows[1]["sha256"] = json!(format!("{:x}", Sha256::digest(b"x"))),
            });
            fs::rename(swap, path).unwrap();
        });
        let ran = person_runs(root, &[], "1\n");
        assert_eq!(ran.err, "", "{how}: refused before the question");
        let err = failed(ran);
        let named = format!("nothing was deleted. Archive: {}", newest(root).display());
        assert!(err.contains(&named), "{how}: {err}");
        let both = ["m0.json", "m1.json"].map(|m| dir.join(m).is_file());
        assert_eq!(both, [true; 2], "{how}: both mails stay");
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_archive_with_a_second_link_is_read_but_not_relied_on() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, false);
    let path = archive(root);
    fs::hard_link(&path, path.with_extension("backup")).unwrap();
    let listed = output(root, &["--list", "--json"]);
    let one = (&listed[0]["path"], &listed[0]["verified"]);
    assert_eq!(one, (&json!(path), &json!(true)), "{listed}");
    for name in [vec!["m0.json".to_owned()], records_of(&dir, "m0")].concat() {
        fs::remove_file(dir.join(name)).unwrap();
    }
    restore_from(root, &path, &[]).unwrap();
    assert_eq!(files_in(&dir, false), before, "every byte back");
    // A deletion relies only on one link: at its check; after it, see above.
    let place = root.to_path_buf();
    at("archived", move || spoil(&newest(&place), "link"));
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(err.contains("more than one link"), "{err}");
    assert_eq!(files_in(&dir, false), before);
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_restore_from_an_archive_folder_that_can_only_be_read() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("runs as root, who may write in a folder of mode 0500: the test ends");
        return;
    }
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, false);
    let path = archive(root);
    for name in [vec!["m0.json".to_owned()], records_of(&dir, "m0")].concat() {
        fs::remove_file(dir.join(name)).unwrap();
    }
    let folder = archive_folder(root);
    let saved = fs::metadata(&folder).unwrap().permissions();
    let mut mode = saved.clone();
    mode.set_readonly(true);
    fs::set_permissions(&folder, mode).unwrap();
    let restored = restore_from(root, &path, &[]);
    fs::set_permissions(&folder, saved).unwrap();
    restored.unwrap();
    assert_eq!(files_in(&dir, false), before, "every byte back");
    assert_eq!(
        names(&folder),
        [path.file_name().unwrap().to_string_lossy()]
    );
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_restore_below_a_parent_that_can_only_be_searched() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("runs as root, who may read a folder of mode 0300: the test ends");
        return;
    }
    let tmp = fixture();
    let root = tmp.path();
    let (dir, aida) = (mailbox_dir(root), root.join(".aida"));
    old(root, 1);
    let before = files_in(&dir, false);
    let path = archive(root);
    fs::remove_file(dir.join("m0.json")).unwrap();
    let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    mode(&dir, 0o700).unwrap();
    let saved = fs::metadata(&aida).unwrap().permissions();
    mode(&aida, 0o300).unwrap();
    let restored = catch_unwind(AssertUnwindSafe(|| restore_from(root, &path, &[])));
    fs::set_permissions(&aida, saved).unwrap();
    restored.unwrap().unwrap();
    assert_eq!(files_in(&dir, false), before, "every byte back");
    // A linked parent is refused as before, and nothing is written.
    fs::remove_file(dir.join("m0.json")).unwrap();
    let real = root.join("real");
    fs::rename(&aida, &real).unwrap();
    std::os::unix::fs::symlink(&real, &aida).unwrap();
    let err = format!("{:#}", restore_from(root, &path, &[]).unwrap_err());
    assert!(err.contains("linked mailbox parent"), "{err}");
    assert!(!real.join("mailbox/m0.json").exists());
}

fn purge(argv: &[&str]) -> Purge {
    let argv = ["mailbox", "purge"].iter().chain(argv).copied();
    let crate::cli::MailboxCommand::Purge(args) = MailboxArgs::try_parse_from(argv).unwrap().inner
    else {
        unreachable!()
    };
    args
}

/// `argv` from a hook of another run, under its guard: refused, nothing changed.
fn refused_beside(root: &Path, argv: &[&str]) {
    let (dir, args) = (mailbox_dir(root), purge(argv));
    let (before, mut input) = (files_in(&dir, true), &b"1\n"[..]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let io = &mut Io {
        input: &mut input,
        out: &mut out,
        err: &mut err,
    };
    let why = run_io(root, &root.join(".aida-store"), &args, io, QUIET).unwrap_err();
    let busy = "another deletion or restore of this mail is running";
    assert!(format!("{why:#}").contains(busy), "{argv:?}: {why:#}");
    assert_eq!(files_in(&dir, true), before, "{argv:?}");
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_beside_a_restore_and_a_restore_beside_a_deletion() {
    let tmp = fixture();
    let root = tmp.path();
    old(root, 1);
    let first = archive(root);
    let path = first.to_string_lossy().into_owned();
    let ran = Rc::new(Cell::new(0));
    let (checkout, count, from) = (root.to_path_buf(), ran.clone(), path.clone());
    at("typed", move || {
        refused_beside(&checkout, &["--restore", &from]);
        count.set(1);
    });
    let out = person_runs(root, &[], "1\n").result.unwrap();
    assert!(out.starts_with("1 mails deleted"), "{out}");
    // An old mail that no archive holds, beside a restore.
    quiet(root, "m1", json!({}));
    let (checkout, count) = (root.to_path_buf(), ran.clone());
    at("restore", move || {
        refused_beside(&checkout, &["--delete"]);
        count.set(2);
    });
    runs(root, &["--restore", &path], "", &[], true)
        .result
        .unwrap();
    assert_eq!(ran.get(), 2, "both ran beside the other");
    let out = person_runs(root, &[], "2\n").result.unwrap();
    assert!(out.starts_with("2 mails deleted"), "{out}");
    assert!(!archive_folder(root).join("delete.lock").exists());
}

/// Every name below `dir` with its mode, and the bytes of a file.
fn tree(dir: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let (mut found, mut todo) = (BTreeMap::new(), vec![dir.to_path_buf()]);
    while let Some(folder) = todo.pop() {
        for path in fs::read_dir(&folder).unwrap().map(|e| e.unwrap().path()) {
            let meta = path.symlink_metadata().unwrap();
            todo.extend(meta.is_dir().then(|| path.clone()));
            found.insert(
                path.clone(),
                (meta.mode(), fs::read(path).unwrap_or_default()),
            );
        }
    }
    found
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_with_only_new_mail_writes_nothing() {
    // Its own HOME, in its own process; the project holds the git folder.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (tmp, home) = (fixture(), tempfile::tempdir().unwrap());
    let root = tmp.path();
    old(root, 0);
    let all = || [tree(home.path()), tree(root)];
    let before = all();
    let set = [("HOME", home.path().to_str().unwrap())];
    let ran = runs(root, &["--delete"], "", &set, true);
    let nothing = "No old mail to delete; no archive was written.";
    assert_eq!(ran.result.unwrap(), nothing);
    assert_eq!(all(), before);
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_panic_in_a_test_ends_its_helper_thread() {
    let stop = Arc::new(AtomicBool::new(false));
    let (sent, ended) = std::sync::mpsc::channel();
    let flag = stop.clone();
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _helper = joined(&stop, move || {
            while !flag.load(SeqCst) {
                std::thread::yield_now();
            }
            sent.send(()).unwrap();
        });
        panic!("made up by the test");
    }));
    assert!(panicked.is_err());
    assert_eq!(ended.try_recv(), Ok(()));
}

// trace:BUG-3117 | ai:codex
fn stop_after_mail() {
    at("removed", || FAILS.set(Some("m0.json".into())));
}

const HANDOVER: &str = ".deliveries/handover/m0.01a2ba9c-c816-79c1-adf4-255aae9bdcc0.json";

/// `left` names every file that stays, written by hand and in order.
fn bug_3117_run(root: &Path, left: &[&str], stop: bool) -> String {
    let ran = person_runs(root, &[], "1\n");
    FAILS.set(None);
    assert_eq!(names(&mailbox_dir(root)), left);
    if stop {
        let err = failed(ran);
        assert!(err.contains("Input/output error"), "{err}");
        assert!(
            err.starts_with("stopped after 1 mails were deleted"),
            "{err}"
        );
        err
    } else {
        ran.result.unwrap()
    }
}

#[test]
fn bug_3117_late_receipt() {
    let tmp = fixture();
    let root = tmp.path();
    old(root, 1);
    let checkout = root.to_owned();
    at("typed", move || {
        record_seen(&checkout, "second", &["m0"]).unwrap();
        stop_after_mail();
    });
    let left = [
        HANDOVER,
        ".deliveries/m0.json",
        ".read-receipts/seat_a/m0.txt",
        ".read-receipts/second/m0.txt",
        "fresh.json",
    ];
    let err = bug_3117_run(root, &left, true);
    assert!(
        err.contains("place. 4 receipts or delivery records of the last mail stay"),
        "{err}"
    );
}

fn vanish(left: &[&str], stop: bool) -> String {
    let tmp = fixture();
    let root = tmp.path();
    old(root, 1);
    let dir = mailbox_dir(root);
    at("read", move || {
        fs::remove_file(dir.join(".read-receipts/seat_a/m0.txt")).unwrap();
        if stop {
            stop_after_mail();
        }
    });
    bug_3117_run(root, left, stop)
}

#[test]
fn bug_3117_vanished_at_stop() {
    let err = vanish(&[HANDOVER, ".deliveries/m0.json", "fresh.json"], true);
    assert!(
        err.contains("place. 2 receipts or delivery records of the last mail stay"),
        "{err}"
    );
}

#[test]
fn bug_3117_vanished_at_end() {
    let out = vanish(&["fresh.json"], false);
    assert!(!out.contains("receipts or delivery records"), "{out}");
}

#[test]
fn bug_3117_unreadable() {
    let tmp = fixture();
    let root = tmp.path();
    old(root, 1);
    let dir = mailbox_dir(root);
    at("removed", move || {
        fs::write(dir.join(".read-receipts/broken"), "").unwrap();
        FAILS.set(Some("m0.json".into()));
    });
    let left = [
        HANDOVER,
        ".deliveries/m0.json",
        ".read-receipts/broken",
        ".read-receipts/seat_a/m0.txt",
        "fresh.json",
    ];
    let err = bug_3117_run(root, &left, true);
    let unknown = "place. The number of receipts or delivery records of the last mail that stay is not known. Archive:";
    assert!(err.contains(unknown), "{err}");
}

#[test]
fn bug_3117_nothing_stays() {
    let tmp = fixture();
    old(tmp.path(), 1);
    let out = bug_3117_run(tmp.path(), &["fresh.json"], false);
    assert!(!out.contains("receipts or delivery records"), "{out}");
}
