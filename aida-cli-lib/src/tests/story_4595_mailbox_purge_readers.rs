// trace:STORY-4595 | ai:claude
//! A reader during a deletion of old mail. The real `mailbox inbox`,
//! `mailbox list` and `awaiting --notice` each run in a process of this
//! test binary, with a file removed between the listing and the reading by
//! the reader's own test hook; never a deletion of a real mailbox.
use super::super::tests::{holder_read, mail};
use super::*;
use crate::mailbox_cmd::MailboxArgs;
use crate::test_env::AmbientGuard;
use aida_core::mailbox_logical::read_hook;
use clap::Parser;

const WORKER: &str = "AIDA_STORY_4595_READER";
const FRESH: &str = "freshmail";
const OLD: &str = "oldmail";

/// A fresh unread mail to `bob`, and an old seat mail with its delivery
/// record that a deletion takes. The store is a work folder of the same
/// repository, so that a full read is complete.
fn mailbox() -> tempfile::TempDir {
    let tmp = crate::test_git::submodule::repo();
    let root = tmp.path();
    let store = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["worktree", "add", "-q", "--detach", ".aida-store"])
        .status();
    assert!(store.unwrap().success());
    let now = Utc::now().timestamp_millis();
    let bob = json!({"kind": "agent", "agent": "bob"});
    // Its body names it: `awaiting --notice` shows a body, not an ID.
    let body = format!("{FRESH} body");
    mail(
        root,
        FRESH,
        json!({"to": bob, "timestamp": now, "body": body}),
    );
    mail(root, OLD, json!({}));
    holder_read(root, OLD, false);
    tmp
}

/// The work folder beside the mailbox of `root`.
fn work(root: &Path) -> PathBuf {
    mailbox_dir(root).with_file_name("mailbox-purge")
}

/// What a deletion does to the old mail while `case` reads: its mail and
/// then its record go, with a run folder that stays or not.
fn deletion(root: &Path, keep_run: bool) {
    let (dir, run) = (
        mailbox_dir(root),
        work(root).join("20261228T101010Z-0123abcd"),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&run)
        .unwrap();
    fs::remove_file(dir.join(format!("{OLD}.json"))).unwrap();
    fs::remove_file(dir.join(format!(".deliveries/{OLD}.json"))).unwrap();
    if !keep_run {
        fs::remove_dir(&run).unwrap();
    }
}

/// A handover record of the old mail, written here; its path.
fn handover(mailbox: &Path) -> PathBuf {
    use aida_core::mailbox_delivery::{handover_file_name, handover_record, RecipientUuid};
    let holder = RecipientUuid::parse("01a2ba9c-c816-79c1-adf4-255aae9bdcc0").unwrap();
    let record = handover_record(OLD, "delivery-old", &holder);
    let path = mailbox.join(format!(
        ".deliveries/handover/{}",
        handover_file_name(OLD, &holder)
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    path
}

/// Sets the hook of `case` in this process. `mailbox list` reads only the
/// delivery records through the snapshot's reader, so its deletion comes
/// after their listing.
fn arrange(case: &str, command: &str, root: &Path) {
    let mailbox = mailbox_dir(root);
    let (stage, keep) = match case {
        "running" => ("listed", true),
        "over" | "first" => ("listed", false),
        "record" => ("records", false),
        "after" => ("read", false),
        "plain" | "unreadable" | "keep" | "file" | "link" | "run" => {
            let old = mailbox.join(format!("{OLD}.json"));
            read_hook::at(&mailbox, "listed", move || fs::remove_file(old).unwrap());
            return;
        }
        // Between the opening of a file and the look at its metadata.
        // trace:STORY-4595 | ai:claude
        "open-mail" | "open-record" | "open-handover" | "open-plain" => {
            let file = match case {
                "open-record" => mailbox.join(format!(".deliveries/{OLD}.json")),
                "open-handover" => handover(&mailbox),
                _ => mailbox.join(format!("{OLD}.json")),
            };
            let (root, gone, case) = (root.to_path_buf(), file.clone(), case.to_owned());
            read_hook::at_opened(&file, move || match case.as_str() {
                "open-plain" => fs::remove_file(gone).unwrap(),
                "open-handover" => {
                    fs::remove_file(gone).unwrap();
                    deletion(&root, true);
                }
                _ => deletion(&root, true),
            });
            return;
        }
        // A receipt the deletion takes while the reader looks at receipts:
        // the old one when it is open, or a third one read before it.
        // trace:STORY-4595 | ai:claude
        "receipt-open" | "receipt-gone" => {
            let name = if case == "receipt-open" { OLD } else { THIRD };
            let root = root.to_path_buf();
            read_hook::at_opened(&receipt(&root, name), move || receipt_deletion(&root));
            return;
        }
        _ => return,
    };
    let stage = if command == "list" { "records" } else { stage };
    let root = root.to_path_buf();
    read_hook::at(&mailbox, stage, move || deletion(&root, keep));
}

/// The worker: one command in this process, its exit code as the process's.
// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_readers_worker() {
    let env = aida_core::exec_context::Environment::capture();
    let Some(task) = env.get(WORKER) else {
        return;
    };
    let task = task.to_string_lossy().into_owned();
    let [case, command, root] = task.splitn(3, '|').collect::<Vec<_>>()[..] else {
        panic!("{task}")
    };
    let root = PathBuf::from(root);
    let _guard = AmbientGuard::hermetic_and(&root, None, &[("AIDA_USER", Some("bob"))]);
    arrange(case, command, &root);
    let store = root.join(".aida-store");
    let result = match command {
        "awaiting" => {
            let cache = aida_core::db::project_cache_path(&root);
            let backend = aida_core::CachedGitBackend::open(&store, &cache).unwrap();
            crate::status_awaiting::handle_awaiting_command(true, false, false, true, &backend)
        }
        _ => {
            let argv = match command {
                "inbox" => vec!["mailbox", "inbox", "bob"],
                "unread" => vec!["mailbox", "inbox", "bob", "--unread", "--peek"],
                _ => vec!["mailbox", "list", "--json"],
            };
            let cmd = MailboxArgs::try_parse_from(argv).unwrap().inner;
            crate::mailbox_cmd::handle_mailbox_command(&cmd, &store)
        }
    };
    let code = match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("worker error: {e:#}");
            1
        }
    };
    std::io::stdout().flush().unwrap();
    std::process::exit(code);
}

/// `command` of `case` in a process of its own: exit code and output.
fn reads(root: &Path, case: &str, command: &str) -> (i32, String) {
    let task = format!("{case}|{command}|{}", root.display());
    let name = "mailbox_cmd::mailbox_purge::delete::reader_tests::story_4595_delete_readers_worker";
    let out = std::process::Command::new(crate::aida_exe_path())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(WORKER, task)
        .env_remove("AIDA_HANDLE")
        .env_remove("AIDA_AGENT_NAME")
        .env_remove("AIDA_SESSION_ROLE")
        .env_remove("AIDA_AGENT_TYPE")
        .env_remove("AIDA_HOOK_PAYLOAD")
        .env_remove("CLAUDE_PID")
        .current_dir(root)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.code().unwrap_or(-1), text)
}

/// The fresh mail as the command shows it, in a complete view. `list`
/// also lists the old seat mail it saw before the deletion; that its
/// record went after is said as partial read evidence, not as a hidden mail.
fn shows_fresh(command: &str, text: &str) -> bool {
    match command {
        "list" => text.contains("\"unread_ids\":[\"freshmail\"]"),
        _ => !text.contains("partial") && text.contains(FRESH),
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_reader_shows_the_other_mail_during_a_deletion() {
    let cases = ["running", "over", "first", "record", "after"];
    let opened = ["open-mail", "open-record", "open-handover"];
    for case in cases.into_iter().chain(opened) {
        for command in ["inbox", "list", "awaiting"] {
            // `mailbox list` opens only the delivery records.
            if command == "list" && ["open-mail", "open-handover"].contains(&case) {
                continue;
            }
            let tmp = mailbox();
            let root = tmp.path();
            if case != "first" {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(work(root))
                    .unwrap();
            }
            let (code, text) = reads(root, case, command);
            let at = format!("{case} {command}");
            assert_eq!(code, 0, "{at}: {text}");
            assert!(shows_fresh(command, &text), "{at}: {text}");
            assert!(
                !mailbox_dir(root).join(format!("{OLD}.json")).exists(),
                "{at}"
            );
            // Unread afterwards for a reader that did not show it.
            let (code, again) = reads(root, "none", "unread");
            let unread = command != "inbox";
            assert_eq!(
                (code, shows_fresh("unread", &again)),
                (0, unread),
                "{at}: {again}"
            );
        }
    }
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_reader_without_a_seen_deletion_answers_as_before() {
    for case in ["plain", "unreadable", "open-plain", "keep", "file", "link"] {
        let tmp = mailbox();
        let root = tmp.path();
        let run = work(root).join("20261228T101010Z-0123abcd");
        match case {
            // A link is no folder that can be read: no answer either.
            "unreadable" => std::os::unix::fs::symlink(root, work(root)).unwrap(),
            // A stable entry that is no run folder is no sign of a deletion.
            // trace:STORY-4595 | ai:claude
            "keep" => stable(root, ".keep", |p| fs::write(p, "").unwrap()),
            "file" => stable(root, &run, |p| fs::write(p, "").unwrap()),
            "link" => stable(root, &run, |p| std::os::unix::fs::symlink(root, p).unwrap()),
            _ => (),
        }
        let (code, text) = reads(root, case, "inbox");
        let _ = fs::remove_file(work(root));
        // The source changed under the read: the fresh mail is not shown.
        assert!(text.contains("(SourceChanged)"), "{case}: {code} {text}");
        assert!(!shows_fresh("inbox", &text), "{case}: {text}");
        let (code, again) = reads(root, "none", "unread");
        assert_eq!(
            (code, shows_fresh("unread", &again)),
            (0, true),
            "{case}: nothing was marked"
        );
    }
}

/// The work folder of `root` with one entry `name` made by `make`.
fn stable(root: &Path, name: impl AsRef<Path>, make: impl FnOnce(&Path)) {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(work(root))
        .unwrap();
    make(&work(root).join(name));
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_reader_beside_a_real_run_folder_leaves_the_mail_out() {
    let tmp = mailbox();
    let root = tmp.path();
    let run = work(root).join("20261228T101010Z-0123abcd");
    stable(root, &run, |p| fs::create_dir(p).unwrap());
    let (code, text) = reads(root, "run", "inbox");
    assert_eq!(code, 0, "{text}");
    assert!(shows_fresh("inbox", &text), "{text}");
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_an_inbox_at_the_entry_limit_reads_the_same_beside_a_run() {
    use aida_core::mailbox_logical::ReadLimits;
    let tmp = mailbox();
    let root = tmp.path();
    let store = root.join(".aida-store");
    let _guard = AmbientGuard::hermetic_and(root, None, &[("AIDA_USER", Some("bob"))]);
    let view = |max_entries| {
        let limits = ReadLimits {
            max_entries,
            ..ReadLimits::explicit_read()
        };
        let audience = crate::mailbox_view::own_audience_in(root);
        let view = crate::mailbox_view::read_own_mail(root, &store, &audience, &limits);
        let ids: Vec<_> = view
            .records()
            .iter()
            .map(|r| r.message.id.clone())
            .collect();
        ids
    };
    // Below the limit the source loses all its rows.
    let exact = (1..2000)
        .find(|n| !view(*n).is_empty())
        .expect("a full read");
    assert!(view(exact - 1).is_empty(), "{exact} is the exact limit");
    let before = view(exact);
    assert_eq!(before, [FRESH]);
    // An unfinished run with a copy of every file.
    let run = work(root).join("20261228T101010Z-0123abcd");
    fs::create_dir_all(&run).unwrap();
    for name in [
        "freshmail.json",
        "oldmail.json",
        ".deliveries%2Foldmail.json",
    ] {
        let from = mailbox_dir(root).join(name.replace("%2F", "/"));
        fs::copy(from, run.join(name)).unwrap();
    }
    assert_eq!(view(exact), before);
    assert!(view(exact - 1).is_empty());
}

const THIRD: &str = "thirdmail";

/// The receipt of `id` for bob.
fn receipt(root: &Path, id: &str) -> PathBuf {
    mailbox_dir(root).join(format!(".read-receipts/bob/{id}.txt"))
}

/// Direct mails to bob, each in its own thread, no delivery record: the
/// old one read by a receipt of its own, the fresh one unread and, with
/// `third`, an older read mail whose receipt is looked at first.
fn receipts(third: bool) -> tempfile::TempDir {
    let tmp = crate::test_git::submodule::repo();
    let root = tmp.path();
    let store = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["worktree", "add", "-q", "--detach", ".aida-store"])
        .status();
    assert!(store.unwrap().success());
    let bob = json!({"kind": "agent", "agent": "bob"});
    let now = Utc::now().timestamp_millis();
    let mut read = vec![(OLD, 123)];
    if third {
        read.push((THIRD, 100));
    }
    for (id, at) in read {
        mail(root, id, json!({"to": bob, "timestamp": at, "body": id}));
        crate::mailbox_store::record_seen(root, "bob", &[id]).unwrap();
        assert!(receipt(root, id).exists());
    }
    let body = format!("{FRESH} body");
    mail(
        root,
        FRESH,
        json!({"to": bob, "timestamp": now, "body": body}),
    );
    // Without a deletion only the fresh mail is unread.
    let (code, text) = reads(root, "none", "unread");
    assert_eq!(code, 0, "{text}");
    assert!(
        shows_fresh("unread", &text) && !text.contains(OLD),
        "{text}"
    );
    tmp
}

/// A deletion of the old mail first and then its receipt, beside a run
/// folder that is there before the first removal and gone afterwards.
fn receipt_deletion(root: &Path) {
    let run = work(root).join("20261228T101010Z-0123abcd");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&run)
        .unwrap();
    fs::remove_file(mailbox_dir(root).join(format!("{OLD}.json"))).unwrap();
    fs::remove_file(receipt(root, OLD)).unwrap();
    fs::remove_dir(&run).unwrap();
}

/// D2 point 2 a and limit c: nothing marked that was not shown, the next
/// reads complete; the first read's answer is printed, not asserted.
fn receipt_race(case: &str) {
    let tmp = receipts(case == "receipt-gone");
    let root = tmp.path();
    let (code, first) = reads(root, case, "inbox");
    // 1. The deletion ran.
    let gone = mailbox_dir(root).join(format!("{OLD}.json"));
    assert!(
        !gone.exists() && !receipt(root, OLD).exists(),
        "{case}: {first}"
    );
    println!("{case}: first read exit {code}:\n{first}");
    // 2. The fresh mail is shown, or the view says it is incomplete.
    let incomplete = first.contains("partial") || first.contains("incomplete");
    assert!(first.contains(FRESH) || incomplete, "{case}: {first}");
    // 3. Nothing marked that was not shown, nor when marking was refused.
    let (peek_code, peek) = reads(root, "none", "unread");
    assert_eq!(peek_code, 0, "{case}: {peek}");
    assert!(
        !peek.contains(OLD) && !peek.contains("partial"),
        "{case}: {peek}"
    );
    let refused = code != 0 || first.contains("not marked") || first.contains("did not finish");
    let unread = shows_fresh("unread", &peek);
    if !first.contains(FRESH) || refused {
        assert!(unread, "{case}: refused, yet marked: {first}\n{peek}");
    }
    println!("{case}: fresh mail marked by the first read: {}", !unread);
    // 4. The next read is complete; after it nothing is unread.
    let (code, next) = reads(root, "none", "inbox");
    assert_eq!(code, 0, "{case}: {next}");
    assert!(!next.contains(OLD), "{case}: {next}");
    // `inbox` lists read mail too: only an unread fresh mail must be there.
    assert!(!unread || shows_fresh("inbox", &next), "{case}: {next}");
    let (code, last) = reads(root, "none", "unread");
    assert_eq!(code, 0, "{case}: {last}");
    assert!(
        !last.contains(FRESH) && !last.contains(OLD),
        "{case}: {last}"
    );
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_receipt_gone_while_open_marks_nothing_unshown() {
    receipt_race("receipt-open");
}

// trace:STORY-4595 | ai:claude
#[test]
fn story_4595_delete_a_receipt_gone_before_its_lookup_marks_nothing_unshown() {
    receipt_race("receipt-gone");
}
