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
    /// The file system of this test thread refuses NOREPLACE.
    pub(super) static NOREPLACE_REFUSED: Cell<bool> = const { Cell::new(false) };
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

/// The one folder of an unfinished run.
fn run_folder(dir: &Path) -> PathBuf {
    let mut runs = fs::read_dir(dir.join(".purge")).unwrap();
    runs.next().unwrap().unwrap().path()
}

/// Finish an unfinished run: the number is read from the question.
fn finish_it(root: &Path) -> String {
    let asked = person_runs(root, &[], "");
    let (_, number) = asked.err.rsplit_once('(').unwrap();
    let number = number.strip_suffix("): ").unwrap();
    let out = person_runs(root, &[], &format!("{number}\n"));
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
            assert_eq!(out, "No old mail to delete; no file was written.");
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
        assert!(!dir.join(".purge").exists());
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
        assert!(!dir.join(".purge").exists(), "{cause}");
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
        let shown = format!("{}/.purge/{name}", dir.display());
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
        let done = finish_it(root);
        assert!(
            done.starts_with(&format!("The unfinished deletion {name} is finished: ")),
            "{done}"
        );
        assert!(!dir.join(".purge").exists(), "{stage}");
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
        let done = finish_it(root);
        let all = "is gone or damaged";
        assert!(
            done.contains(all) && done.contains("nothing was removed"),
            "{done}"
        );
        assert_eq!(files_in(&dir, false), before, "{stage} {damage}");
        assert!(!dir.join(".purge").exists());
    }
}

#[test]
fn story_4595_delete_refuses_what_no_run_left_in_its_folder() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    fs::create_dir_all(dir.join(".purge/not-an-archive")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(
        err.contains("holds what no deletion left: not-an-archive"),
        "{err}"
    );
    fs::create_dir(dir.join(".purge/20261228T101010Z-0123abcd")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(
        err.contains("20261228T101010Z-0123abcd, not-an-archive"),
        "{err}"
    );
    fs::remove_dir(dir.join(".purge/not-an-archive")).unwrap();
    fs::remove_dir(dir.join(".purge/20261228T101010Z-0123abcd")).unwrap();
    std::os::unix::fs::symlink(root, dir.join(".purge/20261228T101010Z-0123abcd")).unwrap();
    let err = failed(person_runs(root, &[], "1\n"));
    assert!(err.contains("holds what no deletion left"), "a link: {err}");
    let mut now = files_in(&dir, true);
    now.retain(|k, _| !k.starts_with(".purge/"));
    assert_eq!(now, before);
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
            assert!(!dir.join(".purge").exists());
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
        assert!(!dir.join(".purge").exists(), "{how}");
    }
}

#[test]
fn story_4595_delete_without_noreplace_deletes_nothing() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = mailbox_dir(root);
    old(root, 1);
    let before = files_in(&dir, true);
    NOREPLACE_REFUSED.set(true);
    let err = failed(person_runs(root, &[], "1\n"));
    NOREPLACE_REFUSED.set(false);
    assert!(
        err.starts_with(
            "this file system cannot move a file without replacing another; nothing was deleted"
        ),
        "{err}"
    );
    assert_eq!(files_in(&dir, true), before);
    assert!(
        !dir.join(".purge").exists(),
        "its empty folder is taken away"
    );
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
    let folder = dir.join(".purge/20261228T101010Z-0123abcd");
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
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop, reader_root) = (done.clone(), root.clone());
    let reader = std::thread::spawn(move || {
        let mut rounds = 0;
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            crate::mailbox_store::read_local_messages(&reader_root).unwrap();
            aida_core::mailbox::read_local_messages(&reader_root).unwrap();
            rounds += 1;
        }
        rounds
    });
    let start = std::time::Instant::now();
    let out = person_runs(&root, &[], "5000\n").result.unwrap();
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let rounds = reader.join().expect("no reader error ends a command");
    assert!(out.starts_with("5000 mails deleted (5000 files)"), "{out}");
    assert!(start.elapsed().as_secs() < 60, "{:?}", start.elapsed());
    assert!(rounds > 0);
    assert_eq!(marks(&dir), before, "nothing marked as read");
}
