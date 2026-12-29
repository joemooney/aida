// trace:STORY-4595 | ai:claude
//! `aida mailbox purge --delete`, only on made-up mailboxes in a temporary
//! HOME. The person check is driven through its seam (`test_ambient` and the
//! environment it reads), never through an imitated terminal.
use super::super::tests::{
    archive, archive_folder, at, command, files_in, fixture, output, quiet, restore_from, rows_of,
    written, ARCHIVE_MODE,
};
use super::*;
use crate::mailbox_cmd::MailboxArgs;
use crate::test_env::AmbientGuard;
use clap::Parser;
use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

thread_local! {
    /// The error the file system of this test thread answers a rename with.
    pub(super) static RENAME_REFUSED: Cell<Option<i32>> = const { Cell::new(None) };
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
    runs(root, &[&["--delete"][..], argv].concat(), answer, &[], true)
}

/// The command with `set` in the environment and the terminals `tty`.
fn runs(root: &Path, argv: &[&str], answer: &str, set: &[(&'static str, &str)], tty: bool) -> Ran {
    runs_then(root, argv, answer, set, tty, None)
}

/// As `runs`, and `later` is set to "1" once the number was typed.
fn runs_then(
    root: &Path,
    argv: &[&str],
    answer: &str,
    set: &[(&'static str, &str)],
    tty: bool,
    later: Option<&'static str>,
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
    let argv = ["mailbox", "purge"].iter().chain(argv).copied();
    let crate::cli::MailboxCommand::Purge(args) = MailboxArgs::try_parse_from(argv).unwrap().inner
    else {
        unreachable!()
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut input = answer.as_bytes();
    let io = &mut Io {
        input: &mut input,
        out: &mut out,
        err: &mut err,
    };
    let result = run_io(root, &root.join(".aida-store"), &args, io);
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

/// The work folder beside the mailbox `dir`.
fn work(dir: &Path) -> PathBuf {
    dir.with_file_name("mailbox-purge")
}

/// The one folder of an unfinished run.
fn run_folder(dir: &Path) -> PathBuf {
    let mut runs = fs::read_dir(work(dir)).unwrap();
    runs.next().unwrap().unwrap().path()
}

/// No run is unfinished: the work folder is missing or empty.
fn no_run(dir: &Path) -> bool {
    fs::read_dir(work(dir)).map_or(true, |mut runs| runs.next().is_none())
}

/// The files an unfinished run will remove or put back, counted here: each
/// file in its folder and, with its archive, each record of a mail that is
/// gone from the mailbox.
fn to_finish(root: &Path, archived: bool) -> usize {
    let dir = mailbox_dir(root);
    let moved = fs::read_dir(run_folder(&dir)).unwrap().count();
    let records = names(&dir).into_iter().filter(|p| {
        let mail = owner(p).map(|id| dir.join(format!("{id}.json")));
        p.contains('/') && mail.is_some_and(|m| !m.exists())
    });
    moved + [0, records.count()][usize::from(archived)]
}

/// Finish an unfinished run with the number counted here, which the
/// question must name.
fn finish_it(root: &Path, archived: bool) -> String {
    let n = to_finish(root, archived);
    let out = person_runs(root, &[], &format!("{n}\n"));
    assert!(out.err.ends_with(&format!(" ({n}): ")), "{}", out.err);
    out.result.unwrap()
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
        assert!(
            ran.out
                .contains(&format!("{n} old mails would be archived")),
            "{}",
            ran.out
        );
        let out = ran.result.unwrap();
        let files = n + 2 + n;
        let start = format!("{n} mails deleted ({files} files). Archive: ");
        assert!(out.starts_with(&start), "{out}");
        let path = named(&out);
        let again = format!(
            "Bring them back with: aida mailbox purge --restore {}",
            path.display()
        );
        assert!(out.ends_with(&again), "{out}");
        assert_eq!(names(&dir), ["fresh.json"]);
        assert!(no_run(&dir) && work(&dir).is_dir(), "the work folder stays");
        restore_from(root, &path, &[]).unwrap();
        assert_eq!(files_in(&dir, false), before, "every byte, mode and time");
    }
}

fn archives(root: &Path) -> Vec<PathBuf> {
    let found = entries(&archive_folder(root)).unwrap().into_iter();
    found
        .filter(|p| p.extension() == Some("gz".as_ref()))
        .collect()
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
        assert!(
            err.contains("open a plain terminal outside a seat"),
            "{err}"
        );
        assert_eq!(files_in(&dir, true), before, "{cause}: nothing changed");
        assert!(no_run(&dir), "{cause}");
    };
    for (key, cause) in CAUSES {
        // First place: before anything is read; no report, no archive.
        let ran = runs(root, &["--delete"], "1\n", &[(key, "1")], true);
        assert!(ran.out.is_empty() && ran.err.is_empty(), "{key}");
        refused(&failed(ran), cause);
        // Second place: the seam changes after the number was typed.
        let ran = runs_then(root, &["--delete"], "1\n", &[], true, Some(key));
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
        let ran = person_runs(root, &[], answer);
        let err = failed(ran);
        assert!(
            err.starts_with("Nothing was changed. Archive: "),
            "{answer:?}: {err}"
        );
        assert_eq!(files_in(&dir, true), before, "{answer:?}");
    }
    // A number right for the choice, while the archive holds another.
    let fewer = only_m0(root);
    let first = archives(root);
    let folder = archive_folder(root);
    at("archived", move || {
        let new = entries(&folder)
            .unwrap()
            .into_iter()
            .find(|p| !first.contains(p))
            .unwrap();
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
fn story_4595_delete_what_changes_between_archive_and_rename_stays() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 0);
    for id in [
        "changed", "thread", "asked", "link", "removed", "moved", "receipt",
    ] {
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
        quiet(
            &checkout,
            "answer",
            json!({"thread_id":"thread","timestamp":now}),
        );
        let person = json!({"kind":"agent","agent":"person:joe"});
        let ask = json!({"thread_id":"asked","intent":"request","to":person});
        quiet(&checkout, "question", ask);
        // After the second choice: a link, a removal, a change, a newer receipt.
        at("folder", move || after_the_choice(&folder));
    });
    let ran = person_runs(root, &[], "7\n");
    let out = ran.result.unwrap();
    assert!(out.starts_with("1 mails deleted (1 files)"), "{out}");
    let stay = "\n5 archived mails stay: 3 have a reason to stay now or changed after the archive was written, 2 differ from the archive or a new file took their place.";
    assert!(out.contains(stay), "{out}");
    assert!(
        out.contains("\n1 receipts or delivery records stay"),
        "{out}"
    );
    let left = names(&dir);
    for kept in [
        "changed.json",
        "thread.json",
        "asked.json",
        "link.json",
        "moved.json",
    ] {
        assert!(left.contains(&kept.to_owned()), "{kept}: {left:?}");
    }
    assert!(dir.join("link.json").is_symlink());
    assert!(
        !left.contains(&"receipt.json".to_owned()) && !left.contains(&"removed.json".to_owned())
    );
    assert!(
        left.iter().any(|k| k.ends_with("/receipt.txt")),
        "the newer receipt stays"
    );
}

/// What changes between the second choice and the first rename.
fn after_the_choice(folder: &Path) {
    let link = folder.join("link.json");
    fs::rename(&link, folder.join("aside")).unwrap();
    std::os::unix::fs::symlink(folder.join("aside"), &link).unwrap();
    fs::remove_file(folder.join("removed.json")).unwrap();
    let moved = folder.join("moved.json");
    let text = fs::read_to_string(&moved)
        .unwrap()
        .replace("hello", "HELLO");
    fs::write(moved, text).unwrap();
    let receipts = files_in(&folder, false).into_keys();
    let receipt = receipts
        .into_iter()
        .find(|k| k.ends_with("/receipt.txt"))
        .unwrap();
    fs::write(folder.join(receipt), "newer").unwrap();
}

#[test]
fn story_4595_delete_every_stop_is_finished_by_the_next_run() {
    for stage in ["folder", "moved", "mail", "records"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 2);
        at(stage, || panic!("stopped by the test"));
        let ran = catch_unwind(AssertUnwindSafe(|| person_runs(root, &[], "2\n")));
        assert!(ran.is_err(), "{stage}");
        let folder = run_folder(&dir);
        let name = folder.file_name().unwrap().to_string_lossy().into_owned();
        if stage == "moved" {
            // The mail goes first: no read mail is unread for a moment.
            let moved = fs::read_dir(&folder)
                .unwrap()
                .map(|e| e.unwrap().file_name());
            assert_eq!(moved.collect::<Vec<_>>(), ["m0.json"], "{stage}");
        }
        // Every reader: no mail of the folder is seen, the report names it.
        let shown = format!("{}/{name}", work(&dir).display());
        let report = output(root, &["--json"]);
        assert!(
            report["unfinished"].as_str().unwrap().contains(&shown),
            "{stage}: {report}"
        );
        assert!(command(root, &[])
            .unwrap()
            .contains("A deletion is unfinished"));
        assert!(command(root, &["--list"]).unwrap().contains(&shown));
        assert!(output(root, &["--list", "--json"]).is_array());
        let listed = crate::mailbox_store::read_local_messages(root).unwrap();
        let ids: Vec<_> = listed.iter().map(|m| m.id.as_str()).collect();
        let present: Vec<_> = ["fresh", "m0", "m1"]
            .into_iter()
            .filter(|id| dir.join(format!("{id}.json")).exists())
            .collect();
        let mut ids = ids;
        ids.sort();
        assert_eq!(ids, present, "{stage}");
        let path = archive_folder(root).join(format!("{name}.jsonl.gz"));
        let err = format!("{:#}", restore_from(root, &path, &[]).unwrap_err());
        assert!(err.contains("A deletion is unfinished"), "{stage}: {err}");
        let done = finish_it(root, true);
        assert!(
            done.starts_with(&format!("The unfinished deletion {name} is finished: ")),
            "{done}"
        );
        assert!(no_run(&dir), "{stage}");
        let rest = output(root, &["--json"])["mails"].as_u64().unwrap();
        if rest > 0 {
            person_runs(root, &[], &format!("{rest}\n")).result.unwrap();
        }
        assert_eq!(names(&dir), ["fresh.json"], "{stage}: the same end");
        assert!(rest == 2 || stage != "folder");
    }
}

#[test]
fn story_4595_delete_a_stop_with_the_archive_gone_or_damaged_puts_all_back() {
    for (stage, damage) in [("moved", false), ("moved", true), ("folder", true)] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let before = files_in(&dir, false);
        at(stage, || panic!("stopped by the test"));
        let _ = catch_unwind(AssertUnwindSafe(|| person_runs(root, &[], "1\n")));
        let name = run_folder(&dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let path = archive_folder(root).join(format!("{name}.jsonl.gz"));
        match damage {
            true => fs::write(&path, b"damaged").unwrap(),
            false => fs::remove_file(&path).unwrap(),
        }
        let done = finish_it(root, false);
        let all = "is gone or damaged";
        assert!(
            done.contains(all) && done.contains("nothing was removed"),
            "{done}"
        );
        assert_eq!(files_in(&dir, false), before, "{stage} {damage}");
        assert!(no_run(&dir));
    }
}

#[test]
fn story_4595_delete_refuses_what_no_run_left_in_its_folder() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    let purge = work(&dir);
    fs::create_dir_all(purge.join("not-an-archive")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(
        err.contains("holds what no deletion left: not-an-archive"),
        "{err}"
    );
    fs::create_dir(purge.join("20261228T101010Z-0123abcd")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(
        err.contains("20261228T101010Z-0123abcd, not-an-archive"),
        "{err}"
    );
    fs::remove_dir(purge.join("not-an-archive")).unwrap();
    fs::remove_dir(purge.join("20261228T101010Z-0123abcd")).unwrap();
    std::os::unix::fs::symlink(root, purge.join("20261228T101010Z-0123abcd")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(err.contains("holds what no deletion left"), "a link: {err}");
    assert_eq!(files_in(&dir, true), before);
}

#[test]
fn story_4595_delete_a_new_file_in_the_place_of_the_moved_one() {
    for equal in [true, false] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let bytes = fs::read(dir.join("m0.json")).unwrap();
        let folder = dir.clone();
        at("moved", move || {
            let new = [b"{\"new\":1}".to_vec(), bytes.clone()][usize::from(equal)].clone();
            fs::write(folder.join("m0.json"), new).unwrap();
            if !equal {
                fs::write(run_folder(&folder).join("m0.json"), "changed").unwrap();
            }
        });
        let ran = person_runs(root, &[], "1\n");
        assert!(dir.join("m0.json").is_file(), "the new file stays");
        if equal {
            let out = ran.result.unwrap();
            assert!(out.starts_with("0 mails deleted (0 files)"), "{out}");
            assert!(no_run(&dir));
            assert!(
                names(&dir).iter().any(|n| n.starts_with(".read-receipts/")),
                "its receipt stays"
            );
        } else {
            let err = failed(ran);
            assert!(
                err.contains(
                    "m0.json differs from the archive and a new file took its place; it stays in"
                ),
                "{err}"
            );
            assert_eq!(
                fs::read(run_folder(&dir).join("m0.json")).unwrap(),
                b"changed"
            );
        }
    }
}

#[test]
fn story_4595_delete_beside_another_run_or_a_restore_is_refused() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let first = archive(root);
    let before = files_in(&dir, true);
    use std::os::unix::fs::OpenOptionsExt;
    let mut held = fs::OpenOptions::new();
    let held = held.read(true).write(true).create(true).mode(0o600);
    let held = held.open(archive_folder(root).join("delete.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(
        err.contains("another deletion or restore of this mail is running"),
        "{err}"
    );
    let err = format!("{:#}", restore_from(root, &first, &[]).unwrap_err());
    assert!(
        err.contains("another deletion or restore of this mail is running"),
        "{err}"
    );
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
        let place = folder.clone();
        let change = move || {
            let path = entries(&place)
                .unwrap()
                .into_iter()
                .find(|p| p.extension() == Some("gz".as_ref()))
                .unwrap();
            if how == "changed" || how == "damaged" {
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(b"x")
                    .unwrap();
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
            _ => at("folder", change),
        }
        let err = failed(person_runs(root, &[], "1\n"));
        let perms = saved.borrow_mut().take();
        assert_eq!(
            perms.is_some(),
            how == "unwritable",
            "{how}: the write was reached"
        );
        if let Some(perms) = perms {
            fs::set_permissions(&folder, perms).unwrap();
            assert!(err.contains("Permission denied"), "the write failed: {err}");
        }
        if how == "changed" || how == "replaced" {
            assert!(
                err.contains("changed after its check; nothing was deleted"),
                "{how}: {err}"
            );
        }
        assert_eq!(files_in(&dir, true), before, "{how}");
        assert!(no_run(&dir), "{how}");
    }
}

#[test]
fn story_4595_delete_without_noreplace_deletes_nothing() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    RENAME_REFUSED.set(Some(libc::EINVAL));
    let err = failed(person_runs(root, &[], "1\n"));
    RENAME_REFUSED.set(None);
    assert!(
        err.starts_with(
            "this file system cannot move a file without replacing another; nothing was deleted"
        ),
        "{err}"
    );
    assert_eq!(files_in(&dir, true), before);
    assert!(no_run(&dir), "its empty folder is taken away");
}

#[test]
fn story_4595_delete_refuses_before_reading_and_without_a_permit() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    for age in ["6d", "1h", "7d"] {
        let ran = person_runs(root, &["--older-than", age], "");
        let err = failed(ran);
        let week = "--delete takes only mail older than 7 days";
        assert_eq!(err.contains(week), age != "7d", "{age}: {err}");
    }
    for other in ["--json", "--list", "--archive", "--yes"] {
        let argv = ["mailbox", "purge", "--delete", other];
        assert!(MailboxArgs::try_parse_from(argv).is_err(), "{other}");
    }
    let argv = [
        "mailbox",
        "purge",
        "--delete",
        "--restore",
        "/x.jsonl.gz",
        "--id",
        "a",
    ];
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
    assert!(
        err.contains("could not be read safely, for example: odd\\nname.json."),
        "{err}"
    );
    assert!(
        err.contains("Nothing is deleted while not everything could be checked."),
        "{err}"
    );
    fs::remove_dir(dir.join("odd\nname.json")).unwrap();
    // A work folder in git's list that is gone, and a receipt to look up.
    let gone = root
        .parent()
        .unwrap()
        .join(format!("gone-{}", uuid::Uuid::new_v4().simple()));
    let git = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&gone)
        .status();
    assert!(git.unwrap().success());
    fs::remove_dir_all(&gone).unwrap();
    quiet(
        root,
        "seat",
        json!({"to":{"kind":"agent","agent":"seat:two"}}),
    );
    let before = files_in(&dir, true);
    let err = failed(person_runs(root, &[], "2\n"));
    let named = format!("gone from disk: {}. `git worktree prune` takes them off its list, if you decide to run it.", gone.display());
    assert!(err.contains(&named), "{err}");
    assert_eq!(files_in(&dir, true), before);
}

#[test]
fn story_4595_delete_a_full_purge_folder_changes_no_reader() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    let store = root.join(".aida-store");
    old(root, 3);
    let seen = || {
        let _guard = AmbientGuard::hermetic(root, None);
        let (local, canonical, bad) =
            crate::mailbox_store::read_messages_for_list(root, &store).unwrap();
        let book = crate::mailbox_view::addressable(root, &store);
        let ids = |m: &[Message]| {
            m.iter()
                .map(|m| format!("{}:{}", m.id, m.thread_id))
                .collect::<Vec<_>>()
        };
        let thread = aida_core::mailbox::thread("m1", book.messages());
        let view = crate::mailbox_view::read_own_mail(
            root,
            &store,
            &crate::mailbox_view::own_audience_in(root),
            &aida_core::mailbox_logical::ReadLimits::explicit_read(),
        );
        let rows = crate::mailbox_cmd::select_inbox_rows(view.records(), false, true, 0);
        let core = aida_core::mailbox::read_local_messages(root).unwrap();
        format!(
            "{:?} {:?} {bad} {:?} {:?} {} {:?} {:?}",
            ids(&local),
            ids(&canonical),
            ids(book.messages()),
            thread.iter().map(|m| &m.id).collect::<Vec<_>>(),
            rows.len(),
            ids(&core),
            crate::mailbox_store::read_local_messages(root)
                .unwrap()
                .len()
        )
    };
    let before = seen();
    let folder = work(&dir).join("20261228T101010Z-0123abcd");
    fs::create_dir_all(&folder).unwrap();
    for (name, _) in files_in(&dir, false) {
        let copy = folder.join(encode(&name));
        fs::copy(dir.join(&name), &copy).unwrap();
        fs::copy(
            dir.join(&name),
            folder.join(encode(&name).replace("m", "x")),
        )
        .unwrap();
    }
    assert_eq!(seen(), before);
}

/// A reader in a loop beside a deletion: it has read once in full when
/// `start` returns, and it is stopped and joined on every way out.
struct Reader {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<usize>>,
}

impl Reader {
    fn start(root: PathBuf) -> Self {
        use std::sync::atomic::Ordering::Relaxed;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (first, read) = std::sync::mpsc::channel();
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut rounds = 0;
            while !flag.load(Relaxed) {
                crate::mailbox_store::read_local_messages(&root).unwrap();
                aida_core::mailbox::read_local_messages(&root).unwrap();
                rounds += 1;
                let _ = first.send(());
            }
            rounds
        });
        let reader = Reader {
            stop,
            thread: Some(thread),
        };
        read.recv().expect("the reader read once in full");
        reader
    }

    /// Its rounds; a reader error fails here.
    fn stop(mut self) -> usize {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let thread = self.thread.take().unwrap();
        thread.join().expect("no reader error ends a command")
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn story_4595_delete_a_reader_beside_five_thousand_deletions() {
    let tmp = fixture();
    let root = tmp.path().to_path_buf();
    let dir = mailbox_dir(&root);
    old(&root, 0);
    let ids: Vec<String> = (0..5000).map(|n| format!("n{n}")).collect();
    for id in &ids {
        quiet(&root, id, json!({}));
    }
    let marks = |d: &Path| {
        (
            files_in(&d.join(".read-receipts"), false),
            files_in(&d.join(".read"), false),
        )
    };
    let before = marks(&dir);
    let reader = Reader::start(root.clone());
    let start = std::time::Instant::now();
    let out = person_runs(&root, &[], "5000\n").result.unwrap();
    let rounds = reader.stop();
    assert!(out.starts_with("5000 mails deleted (5000 files)"), "{out}");
    assert!(start.elapsed().as_secs() < 60, "{:?}", start.elapsed());
    assert!(rounds > 0);
    assert_eq!(marks(&dir), before, "nothing marked as read");
}

/// Interrupt a deletion of `old(root, n)` at `stage`; the name of its run.
fn interrupted(root: &Path, n: usize, stage: &'static str) -> String {
    old(root, n);
    at(stage, || panic!("stopped by the test"));
    let ran = catch_unwind(AssertUnwindSafe(|| {
        person_runs(root, &[], &format!("{n}\n"))
    }));
    assert!(ran.is_err(), "{stage}");
    let folder = run_folder(&mailbox_dir(root));
    folder.file_name().unwrap().to_string_lossy().into_owned()
}

/// The newest archive of this project.
fn newest(root: &Path) -> PathBuf {
    archives(root).into_iter().max().unwrap()
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_the_work_folder_lies_beside_the_mailbox_and_git_ignores_it() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    let name = interrupted(root, 1, "moved");
    assert_eq!(
        run_folder(&dir),
        root.join(".aida/mailbox-purge").join(&name)
    );
    let meta = work(&dir).symlink_metadata().unwrap();
    assert!(meta.is_dir() && meta.mode() & 0o777 == 0o700);
    // In a project made by the templates, git ignores it.
    crate::add_aida_gitignore_entries(root, ".aida-store").unwrap();
    let moved = format!(".aida/mailbox-purge/{name}/m0.json");
    let ignored = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "-q", &moved])
        .status()
        .unwrap();
    assert!(ignored.success(), "{moved}");
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_on_another_file_system_deletes_nothing() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    RENAME_REFUSED.set(Some(libc::EXDEV));
    let err = failed(person_runs(root, &[], "1\n"));
    RENAME_REFUSED.set(None);
    let why =
        "the mailbox and its work folder lie on two file systems; nothing was deleted. Archive: ";
    assert!(err.starts_with(why), "{err}");
    assert_eq!(files_in(&dir, true), before);
    assert!(no_run(&dir), "its empty folder is taken away");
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
        assert!(
            err.contains("holds mail; nothing was deleted. Archive: "),
            "{place}: {err}"
        );
        assert!(
            named(&format!("{err}. ")).is_file(),
            "{place}: the archive stays"
        );
        assert_eq!(files_in(&dir, true), before, "{place}");
        assert!(no_run(&dir), "{place}");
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
        let commit = [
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
        ];
        crate::test_git::submodule::git(store, &commit);
        fs::remove_file(&mail).unwrap();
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

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_archive_that_is_no_longer_private_deletes_nothing() {
    for how in ["mode", "link", "symlink"] {
        // A new deletion: after the number.
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let before = files_in(&dir, true);
        let place = root.to_path_buf();
        at("typed", move || spoil(&newest(&place), how));
        let err = failed(person_runs(root, &[], "1\n"));
        assert!(
            err.contains("changed after its check; nothing was deleted"),
            "{how}: {err}"
        );
        assert_eq!(files_in(&dir, true), before, "{how}");
        assert!(no_run(&dir), "{how}");
        // An unfinished one: after its number, before it is finished.
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        interrupted(root, 1, "moved");
        let before = (files_in(&dir, true), files_in(&run_folder(&dir), true));
        let n = to_finish(root, true);
        let place = root.to_path_buf();
        at("typed", move || spoil(&newest(&place), how));
        let err = failed(person_runs(root, &[], &format!("{n}\n")));
        assert!(err.contains("changed after its check"), "{how}: {err}");
        let after = (files_in(&dir, true), files_in(&run_folder(&dir), true));
        assert_eq!(after, before, "{how}: nothing moved");
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_error_other_than_absence_stops_the_finishing() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    interrupted(root, 1, "folder");
    let before = files_in(&dir, true);
    let n = to_finish(root, true);
    assert_eq!(n, 0, "nothing moved, nothing gone");
    at("typed", || FAILS.set(Some("m0.json".into())));
    let ran = person_runs(root, &[], "0\n");
    FAILS.set(None);
    let err = failed(ran);
    assert!(err.contains("stopped after 0 files were removed"), "{err}");
    assert!(err.contains("Input/output error"), "{err}");
    assert_eq!(files_in(&dir, true), before, "every record of m0 stays");
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_records_stay_while_a_new_mail_has_the_name() {
    // In a new deletion: the new mail comes after its namesake went.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let records: Vec<_> = names(&dir)
        .into_iter()
        .filter(|p| p.contains('/') && owner(p) == Some("m0"))
        .collect();
    assert_eq!(records.len(), 3, "{records:?}");
    let checkout = root.to_path_buf();
    at("mail", move || drop(quiet(&checkout, "m0", json!({}))));
    let out = person_runs(root, &[], "1\n").result.unwrap();
    assert!(out.starts_with("1 mails deleted (1 files)"), "{out}");
    assert!(
        out.contains("\n3 receipts or delivery records stay"),
        "{out}"
    );
    let left = names(&dir);
    assert!(records.iter().all(|r| left.contains(r)), "{left:?}");
    // In the finishing of an unfinished one: after its number.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    interrupted(root, 1, "mail");
    let n = to_finish(root, true);
    assert_eq!(n, 3);
    let checkout = root.to_path_buf();
    at("typed", move || drop(quiet(&checkout, "m0", json!({}))));
    let out = person_runs(root, &[], "3\n").result.unwrap();
    assert!(out.contains("0 files removed, 0 put back"), "{out}");
    let left = names(&dir);
    assert!(records.iter().all(|r| left.contains(r)), "{left:?}");
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_only_names_of_the_archive_shapes_are_finished() {
    let uuid = "01a2ba9c-c816-79c1-adf4-255aae9bdcc0";
    let handover = format!(".deliveries/handover/x.{uuid}.json");
    let shapes = [
        "x.json",
        ".deliveries/x.json",
        &handover,
        ".read-receipts/seat_a/x.txt",
    ];
    for path in shapes {
        assert_eq!(decode(&encode(path)).as_deref(), Some(path));
    }
    let foreign = ".read-receipts%2F..%2Fnote.txt";
    assert_eq!(decode(foreign), None);
    // A run folder of the example name: refused, named, nothing changed.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let run = work(&dir).join("20261228T101010Z-0123abcd");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&run)
        .unwrap();
    fs::write(run.join(foreign), "foreign").unwrap();
    let before = files_in(&dir, true);
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(
        err.contains("note.txt is no file a deletion moved; nothing was changed"),
        "{err}"
    );
    assert_eq!(files_in(&dir, true), before);
    assert!(!dir.join("note.txt").exists());
    // One name of each shape: without its archive every one goes back.
    fs::remove_file(run.join(foreign)).unwrap();
    for path in shapes {
        fs::write(run.join(encode(path)), path).unwrap();
    }
    let out = person_runs(root, &[], "4\n").result.unwrap();
    assert!(
        out.contains("all 4 files of the unfinished deletion were put back"),
        "{out}"
    );
    for path in shapes {
        assert_eq!(fs::read_to_string(dir.join(path)).unwrap(), path);
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_file_replaced_after_its_reading_is_not_removed() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let folder = dir.clone();
    at("read", move || {
        let moved = run_folder(&folder).join("m0.json");
        let copy = moved.with_extension("copy");
        fs::copy(&moved, &copy).unwrap();
        fs::rename(copy, moved).unwrap();
    });
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(
        err.contains("m0.json changed while it was compared"),
        "{err}"
    );
    assert!(
        run_folder(&dir).join("m0.json").is_file(),
        "the replacement stays"
    );
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_the_number_to_finish_counts_files() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    let name = interrupted(root, 1, "mail");
    // Its receipt, delivery record and handover: three files, one mail.
    assert_eq!(to_finish(root, true), 3);
    let ran = person_runs(root, &[], "3\n");
    let question =
        format!("Type the number of files to finish the unfinished deletion {name} (3): ");
    assert_eq!(ran.err, question);
    let out = ran.result.unwrap();
    assert!(
        out.contains("finished: 3 files removed, 0 put back"),
        "{out}"
    );
    assert_eq!(names(&dir), ["fresh.json"]);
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
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(folder)
        .unwrap();
    let (with, hint) = read();
    assert_eq!(with, without);
    let line = "Old mail may be in an archive: aida mailbox purge --list 'gone'\"'\"'1'";
    assert_eq!(hint.as_deref(), Some(line));
}

/// The records of `id` in the mailbox `dir`.
fn records_of(dir: &Path, id: &str) -> Vec<String> {
    let all = names(dir).into_iter();
    all.filter(|p| p.contains('/') && owner(p) == Some(id))
        .collect()
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_mail_written_in_place_after_its_reading_stays() {
    use std::os::unix::fs::FileExt;
    // At `read` after the first reading, at `again` after the second one.
    for (how, stage) in [
        ("longer", "read"),
        ("size", "read"),
        ("mtime", "read"),
        ("mtime", "again"),
    ] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 1);
        let records = records_of(&dir, "m0");
        let path = dir.join("m0.json");
        let text = fs::read_to_string(&path).unwrap();
        // A descriptor opened before the move, as a writer would hold it.
        let held = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mtime = held.metadata().unwrap().modified().unwrap();
        let new = match how {
            "longer" => text.replace("hello", "hello, longer"),
            _ => text.replace("hello", "HELLO"),
        };
        assert_ne!(new, text);
        let written = new.clone();
        at(stage, move || {
            held.write_all_at(written.as_bytes(), 0).unwrap();
            if how == "mtime" {
                held.set_modified(mtime).unwrap();
            }
        });
        let out = person_runs(root, &[], "1\n").result.unwrap();
        let at = format!("{how} at {stage}");
        assert!(out.starts_with("0 mails deleted (0 files)"), "{at}: {out}");
        assert!(out.contains("\n1 archived mails stay"), "{at}: {out}");
        assert_eq!(fs::read_to_string(&path).unwrap(), new, "{at}");
        assert_eq!(records_of(&dir, "m0"), records, "{at}");
        assert!(no_run(&dir), "{at}");
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_the_finishing_touches_only_its_plan() {
    // The review's case: nothing moved, the mail goes after the number 0.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    interrupted(root, 1, "folder");
    let records = records_of(&dir, "m0");
    assert_eq!((to_finish(root, true), records.len()), (0, 3));
    let mail = dir.join("m0.json");
    at("typed", move || fs::remove_file(mail).unwrap());
    let out = person_runs(root, &[], "0\n").result.unwrap();
    assert!(out.contains(": 0 files removed, 0 put back"), "{out}");
    let later = "\n3 receipts or delivery records stay: their mail went only after the number was typed; the same command shows them again.";
    assert!(out.ends_with(later), "{out}");
    assert_eq!(records_of(&dir, "m0"), records, "nothing removed");
    // The same command shows them again, as a plan of their own.
    assert_eq!(to_finish(root, true), 3);
    assert!(finish_it(root, true).contains("finished: 3 files removed"));
    assert_eq!(names(&dir), ["fresh.json"]);
    // Another mail goes after the number while the plan holds files.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    interrupted(root, 2, "mail");
    assert_eq!(to_finish(root, true), 3, "the records of m0");
    let receipt = records_of(&dir, "m1");
    assert_eq!(receipt.len(), 1);
    let mail = dir.join("m1.json");
    at("typed", move || fs::remove_file(mail).unwrap());
    let out = person_runs(root, &[], "3\n").result.unwrap();
    assert!(out.contains(": 3 files removed, 0 put back"), "{out}");
    assert!(
        out.contains("\n1 receipts or delivery records stay"),
        "{out}"
    );
    assert_eq!(records_of(&dir, "m1"), receipt, "only the plan goes");
    assert!(records_of(&dir, "m0").is_empty());
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_store_mail_at_the_finishing_question_is_refused() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    let name = interrupted(root, 1, "moved");
    let before = (files_in(&dir, true), files_in(&run_folder(&dir), true));
    let n = to_finish(root, true);
    assert_eq!(n, 4, "the staged mail and its three records");
    let store = root.join(".aida-store");
    at("typed", move || publish(&store, true));
    let err = failed(person_runs(root, &[], &format!("{n}\n")));
    let stays = format!(
        "holds mail; nothing was deleted. The unfinished deletion stays in {}. Archive: ",
        work(&dir).join(&name).display()
    );
    assert!(err.contains(&stays), "{err}");
    let after = (files_in(&dir, true), files_in(&run_folder(&dir), true));
    assert_eq!(after, before, "everything as before");
    assert!(unfinished(root).unwrap().is_some_and(|n| n == name));
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_mail_back_after_its_record_moved_keeps_the_record() {
    // A new deletion: the mail comes back once its first record is moved.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let records = records_of(&dir, "m0");
    let checkout = root.to_path_buf();
    at("mail", move || {
        at("moved", move || drop(quiet(&checkout, "m0", json!({}))));
    });
    let out = person_runs(root, &[], "1\n").result.unwrap();
    assert!(out.starts_with("1 mails deleted (1 files)"), "{out}");
    assert!(
        out.contains("\n3 receipts or delivery records stay"),
        "{out}"
    );
    assert_eq!(records_of(&dir, "m0"), records, "the record is back");
    // The finishing of an unfinished one: the same after its number.
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    interrupted(root, 1, "mail");
    assert_eq!(to_finish(root, true), 3);
    let checkout = root.to_path_buf();
    at("typed", move || {
        at("moved", move || drop(quiet(&checkout, "m0", json!({}))));
    });
    let out = person_runs(root, &[], "3\n").result.unwrap();
    assert!(
        out.contains("finished: 0 files removed, 0 put back"),
        "{out}"
    );
    assert_eq!(records_of(&dir, "m0"), records, "the record is back");
    assert!(no_run(&dir));
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_archive_replaced_between_two_mails_stops() {
    for how in ["replaced", "gone"] {
        let tmp = fixture();
        let root = tmp.path();
        let dir = mailbox_dir(root);
        old(root, 2);
        let before = (records_of(&dir, "m0"), records_of(&dir, "m1"));
        let place = root.to_path_buf();
        at("mail", move || {
            let path = newest(&place);
            let copy = path.with_extension("copy");
            fs::copy(&path, &copy).unwrap();
            match how {
                "replaced" => fs::rename(copy, path).unwrap(),
                _ => fs::remove_file(path).unwrap(),
            }
        });
        let err = failed(person_runs(root, &[], "2\n"));
        let stop = "stopped after 1 mails were deleted; the rest is in place.";
        assert!(err.starts_with(stop), "{how}: {err}");
        assert!(err.contains("changed after its check"), "{how}: {err}");
        assert!(
            dir.join("m1.json").is_file(),
            "{how}: the moved one is back"
        );
        assert!(!dir.join("m0.json").exists(), "{how}");
        let after = (records_of(&dir, "m0"), records_of(&dir, "m1"));
        assert_eq!(after, before, "{how}: no further removal");
        assert_eq!(fs::read_dir(run_folder(&dir)).unwrap().count(), 0);
    }
}
