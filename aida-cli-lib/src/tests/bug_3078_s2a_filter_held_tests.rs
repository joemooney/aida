//! A review refused by the provider's content filter is remembered for its
//! exact head and holds it. Every test serves the criterion "after the first
//! refusal the watch starts no review of that head by itself, with any
//! vendor". trace:BUG-3078 | ai:claude
use super::*;
use crate::session::HeadlessVendor;
use crate::vendors::usage_limit::{detect_log, refused_by_filter};

// The real last lines of a refused codex run, word for word.
const ERROR: &str = r#"{"type":"error","message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. If you’re doing authorized security work that requires more cyber permissive safeguards, apply for Daybreak access via https://platform.openai.com/settings/organization/status-and-access before retrying."}"#;
const FAILED: &str = r#"{"type":"turn.failed","error":{"message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. If you’re doing authorized security work that requires more cyber permissive safeguards, apply for Daybreak access via https://platform.openai.com/settings/organization/status-and-access before retrying."}}"#;
const ITEM: &str = r#"{"type":"item.completed","item":{"id":"item_7","type":"agent_message","text":"reading the diff"}}"#;

fn codex() -> String {
    HeadlessVendor::Codex.as_str().into()
}
fn claude() -> String {
    HeadlessVendor::Claude.as_str().into()
}

fn log(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

fn refused(lines: &[&str]) -> bool {
    let temp = tempfile::tempdir().unwrap();
    refused_by_filter(&codex(), &log(temp.path(), "run.jsonl", lines))
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor: only the run's last event names a refusal.
#[test]
fn bug_3078_s2a_only_the_last_event_names_a_refusal() {
    assert!(refused(&[ITEM, ERROR, FAILED]));
    assert!(refused(&[ITEM, ERROR]));
    assert!(
        refused(&[ITEM, ERROR, FAILED, "", "  "]),
        "blank lines after"
    );
    let done = r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#;
    assert!(!refused(&[ITEM, ERROR, FAILED, done]), "an earlier event");
    let text = serde_json::json!({"type": "item.completed", "item": {"type": "agent_message",
        "text": "the log says: This content was flagged for possible cybersecurity risk."}});
    assert!(!refused(&[ITEM, &text.to_string()]), "the review's text");
    let printed = serde_json::json!({"type": "item.completed", "item": {"type": "command_execution",
        "aggregated_output": format!("{ERROR}\n{FAILED}\n")}});
    assert!(!refused(&[ITEM, &printed.to_string()]), "a printed file");
    assert!(
        !refused(&[ITEM, ERROR, FAILED, "{\"type\":\"turn.fai"]),
        "broken last line"
    );
    assert!(!refused(&[]), "empty log");
    let temp = tempfile::tempdir().unwrap();
    assert!(!refused_by_filter(
        &codex(),
        &temp.path().join("missing.jsonl")
    ));
    let limit = r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit. Upgrade or try again at Dec 30th, 2026 10:41 AM."}}"#;
    let path = log(temp.path(), "limit.jsonl", &[ITEM, limit]);
    assert!(!refused_by_filter(&codex(), &path));
    assert!(
        detect_log(HeadlessVendor::Codex, &path).is_some(),
        "a usage limit stays one"
    );
    let path = log(temp.path(), "refused.jsonl", &[ITEM, ERROR, FAILED]);
    assert!(
        detect_log(HeadlessVendor::Codex, &path).is_none(),
        "a refusal is no usage limit"
    );
    for other in [HeadlessVendor::Claude, HeadlessVendor::Agy] {
        assert!(
            !refused_by_filter(other.as_str(), &path),
            "only codex names one"
        );
    }
}

#[cfg(target_os = "linux")]
fn mkfifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `name` is a valid NUL-terminated path for the call's duration.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// `refused_by_filter` on `path` in a thread, or `None` after five seconds.
#[cfg(target_os = "linux")]
fn within_limit(vendor: String, path: PathBuf) -> Option<bool> {
    let (send, receive) = std::sync::mpsc::channel();
    let log = &path;
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || send.send(refused_by_filter(&vendor, log)));
        let result = receive.recv_timeout(std::time::Duration::from_secs(5)).ok();
        if result.is_none() {
            // Release a reader stuck in a blocking FIFO open before joining.
            let _rescue = std::fs::OpenOptions::new().read(true).write(true).open(log);
            reader.join().unwrap().unwrap();
        }
        result
    })
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor; a replaced log neither blocks the watch nor names one.
// trace:BUG-3111 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_3078_s2a_a_replaced_log_returns_at_once() {
    use std::time::{Duration, Instant};

    fn waiting(task: &Path) -> Option<bool> {
        let call = std::fs::read_to_string(task.join("syscall")).ok()?;
        let stat = std::fs::read_to_string(task.join("stat")).ok()?;
        let state = stat.rsplit_once(") ")?.1;
        Some(call.starts_with(&format!("{} ", libc::SYS_openat)) && state.starts_with("S "))
    }

    let temp = tempfile::tempdir().unwrap();
    let fifo = temp.path().join("run.jsonl");
    mkfifo(&fifo);
    assert_eq!(
        within_limit(codex(), fifo.clone()),
        Some(false),
        "a FIFO without writer"
    );
    let real = log(temp.path(), "real.jsonl", &[ITEM, ERROR, FAILED]);
    let link = temp.path().join("link.jsonl");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(within_limit(codex(), link), Some(false), "a symlink");
    // A writer's open returns only once a reader opened the FIFO.
    let opened = |vendor: String| {
        let (send, receive) = std::sync::mpsc::channel();
        let (ready, task) = std::sync::mpsc::channel();
        let path = fifo.clone();
        let writer = std::thread::spawn(move || {
            ready
                .send(std::fs::read_link("/proc/thread-self").unwrap())
                .unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            send.send(()).unwrap();
            file
        });
        // The thread can still be running between sending its ID and openat.
        let limit = Duration::from_secs(30);
        let start = Instant::now();
        let blocked = task.recv_timeout(limit).is_ok_and(|id| {
            let task = Path::new("/proc").join(id);
            while start.elapsed() < limit {
                if waiting(&task) == Some(true) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        });
        let wait = if vendor == codex() {
            limit
        } else {
            Duration::from_millis(500)
        };
        let result = blocked
            .then(|| within_limit(vendor, fifo.clone()))
            .flatten();
        let seen = blocked && receive.recv_timeout(wait).is_ok();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        drop(writer.join().unwrap());
        drop(reader);
        assert!(blocked, "the FIFO writer must be asleep in openat");
        assert_eq!(result, Some(false));
        seen
    };
    assert!(!opened(claude()), "a log of another vendor is not opened");
    assert!(opened(codex()), "the probe sees an open");
}

/// The attempt of `c` ended without a verdict: its processes are gone.
fn ended(store: &Store, c: &forge::Change, token: &str) {
    let mut gone = Command::new("true").spawn().unwrap();
    let dead = Identity::child(&gone).unwrap();
    gone.wait().unwrap();
    store
        .transaction(&c.key(), |state| {
            let a = attempt_mut(state, &c.key(), token).unwrap();
            (a.phase, a.identity, a.worker) = (Phase::Exited, Some(dead.clone()), Some(dead));
            a.spawning = false;
            a.diagnostic = Some("queue work exited exit status: 1".into());
            Ok(())
        })
        .unwrap();
}

/// What the queue work process of the watch's launch does after its reviewer.
fn worker_notes(store: &Store, c: &forge::Change, log: &Path) {
    let launch = (
        store.root.clone(),
        store.repository.clone(),
        c.key(),
        c.head.clone(),
    );
    LAUNCH.with(|l| *l.borrow_mut() = Some(launch));
    note_filter_refusal(&codex(), log);
    LAUNCH.with(|l| *l.borrow_mut() = None);
}

/// A watch review of `c` that the content filter refused, ended.
fn refuse(store: &Store, c: &forge::Change) {
    let a = dispatch(select(store, c, Some(codex()), 2).unwrap());
    let temp = tempfile::tempdir().unwrap();
    worker_notes(
        store,
        c,
        &log(temp.path(), "run.jsonl", &[ITEM, ERROR, FAILED]),
    );
    ended(store, c, &a.token);
}

fn held(store: &Store, c: &forge::Change, vendor: String) -> String {
    match select(store, c, Some(vendor), 2).unwrap() {
        Action::Skip(reason) => reason,
        other => panic!("a refused head must stay held: {other:?}"),
    }
}

fn assert_filter(reason: &str) {
    let filter = format!(
        "held: the content filter of {} refused its review at",
        codex()
    );
    assert!(reason.contains(&filter), "{reason}");
    assert!(reason.ends_with("; choose another reviewer"), "{reason}");
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor, also when no attempt of it is left.
#[test]
fn bug_3078_s2a_the_head_stays_held_without_its_attempt() {
    let (_temp, store) = fixture();
    let a = change(1, 1, false);
    refuse(&store, &a);
    for vendor in [codex(), claude()] {
        assert_filter(&held(&store, &a, vendor));
    }
    // B is pushed and reviewed: the attempts of A are gone.
    let b = change(1, 2, false);
    let next = dispatch(select(&store, &b, Some(codex()), 2).unwrap());
    complete(&store, &b, &next);
    assert!(store.load().unwrap().entries["PR-1"]
        .attempts
        .iter()
        .all(|x| x.head == b.head));
    for vendor in [codex(), claude()] {
        assert_filter(&held(&store, &a, vendor));
    }
    // Closed or draft, then open again: the state of the change is dropped.
    store.prune(&BTreeSet::new()).unwrap();
    assert!(!store.load().unwrap().entries.contains_key("PR-1"));
    assert_filter(&held(&store, &a, claude()));
    // A restarted watch.
    let restarted = Store::open(&store.root, &store.repository).unwrap();
    refusal::remove(&restarted.dir, |_, p| refusal::too_old(p)).unwrap();
    assert_filter(&held(&restarted, &a, codex()));
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor, though the state lock was busy when the reviewer ended.
#[test]
fn bug_3078_s2a_written_while_another_holds_the_state_lock() {
    let (temp, store) = fixture();
    let c = change(1, 1, false);
    let a = dispatch(select(&store, &c, Some(codex()), 2).unwrap());
    let other = Directory::open(&temp.path().join(".aida/review-watch")).unwrap();
    let lock = other.admission_lock("somebody else").unwrap();
    worker_notes(
        &store,
        &c,
        &log(temp.path(), "run.jsonl", &[ITEM, ERROR, FAILED]),
    );
    drop(lock);
    ended(&store, &c, &a.token);
    assert_filter(&held(&store, &c, codex()));
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor; it holds only that head.
#[test]
fn bug_3078_s2a_only_the_refused_head_is_held() {
    let (temp, store) = fixture();
    let (one, two) = (change(1, 1, false), change(2, 2, false));
    let a1 = dispatch(select(&store, &one, Some(codex()), 2).unwrap());
    let a2 = dispatch(select(&store, &two, Some(codex()), 2).unwrap());
    worker_notes(
        &store,
        &one,
        &log(temp.path(), "one.jsonl", &[ITEM, ERROR, FAILED]),
    );
    worker_notes(&store, &two, &log(temp.path(), "two.jsonl", &[ITEM]));
    ended(&store, &one, &a1.token);
    ended(&store, &two, &a2.token);
    assert_filter(&held(&store, &one, codex()));
    assert!(!held(&store, &two, codex()).contains("content filter"));
    let newer = change(1, 3, false);
    assert_eq!(
        dispatch(select(&store, &newer, Some(codex()), 2).unwrap()).head,
        newer.head
    );
}

fn refusal_files(store: &Store) -> Vec<String> {
    let names = std::fs::read_dir(store.dir.path()).unwrap();
    let names = names.map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
    names.filter(|n| n.starts_with("refused-")).collect()
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor, until a verdict, a release or thirty days end the hold.
#[test]
fn bug_3078_s2a_a_verdict_a_release_or_age_ends_the_hold() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    refuse(&store, &c);
    let verdicts = Directory::open(&store.runtime.path().join("review-verdicts")).unwrap();
    write_verdict(
        &verdicts.path().join("PR-1.json"),
        &verdict_json(&c.head, "approved"),
    );
    assert!(!held(&store, &c, codex()).contains("content filter"));
    assert!(service::retry_blockers(&store.root, &store.dir)
        .unwrap()
        .is_empty());
    assert!(refusal::status_rows(&store).is_empty());
    // A release without any attempt in the state.
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    refusal::record(&store.dir, "PR-1", &c.head, &codex()).unwrap();
    refusal::record(&store.dir, "PR-1", &change(1, 2, false).head, &codex()).unwrap();
    refusal::record(&store.dir, "PR-12", &c.head, &codex()).unwrap();
    assert!(store.load().unwrap().entries.is_empty());
    assert_filter(&held(&store, &c, claude()));
    assert_eq!(store.release("PR-1").unwrap(), (0, 2));
    assert_eq!(
        dispatch(select(&store, &c, Some(codex()), 2).unwrap()).head,
        c.head
    );
    assert_eq!(
        refusal_files(&store).len(),
        1,
        "another change keeps its hold"
    );
    // Age, by the file's time, at the watch's start.
    let (_temp, store) = fixture();
    let day = std::time::Duration::from_secs(86400);
    for (head, days) in [(1, 31), (2, 29)] {
        let c = change(1, head, false);
        refusal::record(&store.dir, "PR-1", &c.head, &codex()).unwrap();
        let path = store
            .dir
            .path()
            .join(format!("refused-PR-1-{}.json", c.head));
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - day * days)
            .unwrap();
    }
    refusal::remove(&store.dir, |_, p| refusal::too_old(p)).unwrap();
    let left = refusal_files(&store);
    assert_eq!(
        left,
        [format!("refused-PR-1-{}.json", change(1, 2, false).head)]
    );
}

fn write_private(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor; a broken file is a hold whose details are unreadable.
#[test]
fn bug_3078_s2a_a_broken_file_holds_and_status_says_so() {
    let (_temp, store) = fixture();
    let (one, two, three) = (
        change(1, 1, false),
        change(2, 2, false),
        change(3, 3, false),
    );
    let name = |c: &forge::Change| {
        store
            .dir
            .path()
            .join(format!("refused-{}-{}.json", c.key(), c.head))
    };
    write_private(&name(&one), b"{not json");
    let reason = held(&store, &one, codex());
    assert!(reason.contains("details unreadable"), "{reason}");
    // A file whose head differs from its name.
    let other = serde_json::json!({"version": 1, "key": "PR-2", "head": one.head,
        "vendor": codex(), "at": "2026-12-28T00:00:00Z"});
    write_private(&name(&two), other.to_string().as_bytes());
    assert!(held(&store, &two, codex()).contains("details unreadable"));
    // A refused head beside them, and a reservation.
    refuse(&store, &three);
    let four = change(4, 4, false);
    let _reserved = dispatch(select(&store, &four, Some(codex()), 3).unwrap());
    // The history of PR-3 is broken.
    write_private(&store.dir.path().join("history/PR-3.json"), b"{broken");
    let text = pause::status(&store, false).unwrap();
    assert!(
        text.starts_with("Review-watch launch pause inactive.\n"),
        "{text}"
    );
    assert!(text.contains("Outstanding review reservations"), "{text}");
    for (key, words) in [
        ("PR-1", "details unreadable"),
        ("PR-2", "details unreadable"),
        ("PR-3", "review history unreadable"),
    ] {
        let lines: Vec<_> = text
            .lines()
            .filter(|l| l.starts_with(&format!("{key}: head")))
            .collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert!(
            lines[0].contains(words) && lines[0].contains("; choose another reviewer"),
            "{text}"
        );
    }
    assert!(!text.contains("aida queue work"), "no command: {text}");
    let json: serde_json::Value =
        serde_json::from_str(&pause::status(&store, true).unwrap()).unwrap();
    assert_eq!(json["paused"], false);
    let rows = json["filter_refusals"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{json}");
    assert!(
        rows.iter()
            .all(|r| r["error"].is_string() && r["text"].is_string()),
        "{json}"
    );
    // A broken history file of one change leaves the others as they are.
    std::fs::remove_file(store.dir.path().join("history/PR-3.json")).unwrap();
    write_private(&store.dir.path().join("history/PR-1.json"), b"{broken");
    let json: serde_json::Value =
        serde_json::from_str(&pause::status(&store, true).unwrap()).unwrap();
    let row = json["filter_refusals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["change"] == "PR-3")
        .cloned()
        .unwrap();
    assert_eq!(row["vendor"], codex().as_str(), "{json}");
    assert_eq!(row["head"], three.head.as_str());
    assert!(
        row["at"].as_str().is_some_and(|at| at.starts_with("20")),
        "{row}"
    );
    assert!(
        row["text"]
            .as_str()
            .unwrap()
            .starts_with("PR-3: head 000000000 held: the content filter of"),
        "{row}"
    );
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor: the advisor's and the state's readers say why after one.
#[test]
#[rustfmt::skip]
fn bug_3078_s2a_blockers_name_the_filter_after_one_attempt() {
    use crate::forge_observed::Observed::Known;
    use crate::pr_state::{Ci, PrFacts};
    let (temp, store) = fixture();
    let c = change(1, 1, false);
    refuse(&store, &c);
    let blockers = service::retry_blockers(&store.root, &store.dir).unwrap();
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert!(blockers[0].starts_with("PR-1: head 000000000 held: the content filter"), "{blockers:?}");
    let mut f = PrFacts { observed_at: String::new(), project: String::new(), number: 1,
        head: c.head.clone(), observed_head: c.head.clone(), base: "b".repeat(40),
        workflow: Known("w".into()), workflow_fresh: true, open: Known(true), mergeable: Known(true),
        behind: false, ci: Known(Ci::Green), held: Known(false), operation_owner: None,
        unsafe_evidence: None, policy_ruling: None, attempts: 0, retry_backoff: false,
        verdict: None, retry_exhausted: false, owners: crate::pr_state::Owners { advisor: vec!["a".into()],
            implementer: vec!["i".into()], reviewer: vec!["r".into()], train: vec!["t".into()] } };
    apply_pr_state_snapshot(&pr_state_snapshot(temp.path()).unwrap(), &mut f);
    assert!(f.retry_exhausted, "{f:?}");
    assert!(f.attempts <= 1, "{f:?}");
}
