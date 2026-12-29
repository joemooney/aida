//! A review refused by the provider's content filter is named, holds its head
//! at once and tells the advisor once. trace:BUG-3078 | ai:claude
use super::*;
use crate::session::HeadlessVendor::Codex;
use crate::vendors::usage_limit::{detect_log, refused_by_filter};

// The real ending of four codex sessions of 2026-12-28, word for word.
const ERROR: &str = r#"{"type":"error","message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. If you’re doing authorized security work that requires more cyber permissive safeguards, apply for Daybreak access via https://platform.openai.com/settings/organization/status-and-access before retrying."}"#;
const FAILED: &str = r#"{"type":"turn.failed","error":{"message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. If you’re doing authorized security work that requires more cyber permissive safeguards, apply for Daybreak access via https://platform.openai.com/settings/organization/status-and-access before retrying."}}"#;
const ITEM: &str = r#"{"type":"item.completed","item":{"id":"item_7","type":"agent_message","text":"reading the diff"}}"#;

fn log(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

fn refused(lines: &[&str]) -> bool {
    let temp = tempfile::tempdir().unwrap();
    refused_by_filter("codex", &log(temp.path(), "run.jsonl", lines))
}

#[test]
fn bug_3078_s2_last_event_is_a_refusal() {
    assert!(refused(&[ITEM, ERROR, FAILED]));
    assert!(refused(&[ITEM, ERROR]));
    let temp = tempfile::tempdir().unwrap();
    let path = log(temp.path(), "run.jsonl", &[ITEM, ERROR, FAILED]);
    assert!(
        !refused_by_filter("claude", &path),
        "only codex names a refusal"
    );
    assert!(
        detect_log(Codex, &path).is_none(),
        "a refusal is no usage limit"
    );
}

#[test]
fn bug_3078_s2_only_the_last_event_counts() {
    let done = r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#;
    assert!(!refused(&[ITEM, ERROR, FAILED, done]), "an earlier event");
    // The same words in the review's own text, and in a file it printed.
    let text = serde_json::json!({"type": "item.completed", "item": {"type": "agent_message",
        "text": "the log says: This content was flagged for possible cybersecurity risk."}});
    assert!(!refused(&[ITEM, &text.to_string()]));
    let printed = serde_json::json!({"type": "item.completed", "item": {"type": "command_execution",
        "aggregated_output": format!("{ERROR}\n{FAILED}\n")}});
    assert!(!refused(&[ITEM, &printed.to_string()]));
    let limit = r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit. Upgrade or try again at Dec 30th, 2026 10:41 AM."}}"#;
    let temp = tempfile::tempdir().unwrap();
    let path = log(temp.path(), "limit.jsonl", &[ITEM, limit]);
    assert!(!refused_by_filter("codex", &path));
    assert!(
        detect_log(Codex, &path).is_some(),
        "a usage limit stays one"
    );
    assert!(
        !refused(&[ITEM, ERROR, FAILED, "{\"type\":\"turn.fai"]),
        "broken last line"
    );
    assert!(!refused(&[]), "empty log");
    assert!(!refused_by_filter(
        "codex",
        &temp.path().join("missing.jsonl")
    ));
}

fn running(store: &Store, id: u64) -> (forge::Change, Attempt) {
    let c = change(id, id, false);
    let a = dispatch(select(store, &c, Some("codex".into()), 2).unwrap());
    // The production receipts: this process dispatches and works.
    store
        .transition(&c.key(), &a.token, Phase::Running)
        .unwrap();
    let me = Identity::current().unwrap();
    store.record_worker(&c.key(), &a.token, Some(me)).unwrap();
    (c, a)
}

fn refusal(store: &Store, key: &str) -> Option<FilterRefusal> {
    store.load().unwrap().entries[key].attempts[0]
        .refused_by_filter
        .clone()
}

#[test]
fn bug_3078_s2_only_the_refused_attempt_is_marked() {
    let (temp, store) = fixture();
    let (one, _) = running(&store, 1);
    let (two, _) = running(&store, 2);
    let logs = temp.path().join(".aida/headless-logs");
    std::fs::create_dir_all(&logs).unwrap();
    let own = log(&logs, "review-1.jsonl", &[ITEM, ERROR, FAILED]);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let newer = log(&logs, "review-2.jsonl", &[ITEM]);
    mark_filter_refusal(&store, "PR-1", &one.head, "codex", &own).unwrap();
    mark_filter_refusal(&store, "PR-2", &two.head, "codex", &newer).unwrap();
    let marked = refusal(&store, "PR-1").expect("the refused review is marked");
    assert_eq!(marked.vendor, "codex");
    assert!(refusal(&store, "PR-2").is_none(), "the other review is not");
}

/// The attempt of `c` ended after its refusal: processes gone, no verdict.
fn refused_and_ended(store: &Store, c: &forge::Change, token: &str) {
    let mut gone = Command::new("true").spawn().unwrap();
    let dead = Identity::child(&gone).unwrap();
    gone.wait().unwrap();
    store
        .transaction(&c.key(), |state| {
            let a = attempt_mut(state, &c.key(), token).unwrap();
            (a.phase, a.identity, a.worker) = (Phase::Exited, Some(dead.clone()), Some(dead));
            a.spawning = false;
            a.diagnostic = Some("queue work exited exit status: 1".into());
            a.refused_by_filter = Some(FilterRefusal {
                at: chrono::Utc::now(),
                vendor: "codex".into(),
                notified: false,
            });
            Ok(())
        })
        .unwrap();
}

#[test]
fn bug_3078_s2_a_refusal_holds_its_head_at_once() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let a = dispatch(select(&store, &c, Some("codex".into()), 2).unwrap());
    refused_and_ended(&store, &c, &a.token);
    for pass in 0..3 {
        // A restarted watcher reads the same state.
        let store = Store::open(&store.root, &store.load().unwrap().repository).unwrap();
        let Action::Skip(reason) = select(&store, &c, Some("codex".into()), 2).unwrap() else {
            panic!("pass {pass}: a refused head must not be started again");
        };
        assert!(
            reason.contains("content filter of codex refused"),
            "{reason}"
        );
    }
    let blockers = service::retry_blockers(&store.root, &store.dir).unwrap();
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert!(
        blockers[0].contains("content filter") && !blockers[0].contains("three review attempts")
    );
    let attempt = &store.load().unwrap().entries["PR-1"].attempts[0];
    assert_eq!(attempt.no_verdict_attempts, 1);
    assert!(no_verdict_blocker(attempt).is_some_and(|r| r.contains("content filter")));
    // A new head is reviewed by codex as usual.
    let next = dispatch(select(&store, &change(1, 2, false), Some("codex".into()), 2).unwrap());
    assert_eq!(next.vendor.as_deref(), Some("codex"));
}

#[test]
fn bug_3078_s2_a_recorded_verdict_frees_the_head() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let a = dispatch(select(&store, &c, Some("codex".into()), 2).unwrap());
    refused_and_ended(&store, &c, &a.token);
    let verdicts = Directory::open(&store.runtime.path().join("review-verdicts")).unwrap();
    write_verdict(
        &verdicts.path().join("PR-1.json"),
        &verdict_json(&c.head, "approved"),
    );
    let Action::Skip(reason) = select(&store, &c, Some("codex".into()), 2).unwrap() else {
        panic!("a reviewed head needs no review");
    };
    assert!(!reason.contains("content filter"), "{reason}");
    assert!(service::retry_blockers(&store.root, &store.dir)
        .unwrap()
        .is_empty());
    assert!(pause::filter_refusals(&store, &store.load().unwrap())
        .unwrap()
        .is_empty());
}

#[test]
fn bug_3078_s2_one_notice_to_the_advisor_and_a_wake_event() {
    let (temp, store) = fixture();
    let root = temp.path();
    assert_eq!(
        advisor_seat(root),
        None,
        "no advisor seat: the operator's inbox"
    );
    std::fs::create_dir_all(root.join(".aida/handoff/advisor")).unwrap();
    assert_eq!(advisor_seat(root).as_deref(), Some("seat:advisor"));
    let c = change(1, 1, false);
    let a = dispatch(select(&store, &c, Some("codex".into()), 2).unwrap());
    refused_and_ended(&store, &c, &a.token);
    let sent = std::cell::RefCell::new(Vec::new());
    let fail = std::cell::Cell::new(true);
    let send = |_: &Path, body: String| {
        if fail.replace(false) {
            anyhow::bail!("mailbox busy");
        }
        sent.borrow_mut().push(body);
        Ok(())
    };
    assert!(filter_refusal_notice(root, &store, &c, &send).is_err());
    assert!(sent.borrow().is_empty());
    for _ in 0..3 {
        let store = Store::open(&store.root, &store.load().unwrap().repository).unwrap();
        filter_refusal_notice(root, &store, &c, &send).unwrap();
    }
    assert_eq!(sent.borrow().len(), 1, "{:?}", sent.borrow());
    let body = &sent.borrow()[0];
    assert!(
        body.starts_with(
            "The content filter of codex refused the review of PR-1 at head 000000000."
        ),
        "{body}"
    );
    assert!(
        !body.contains("cybersecurity"),
        "the provider's words stay out: {body}"
    );
    let events: Vec<_> = crate::events::read_all(root)
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| matches!(k, crate::events::EventKind::ReviewFilterRefused { .. }))
        .collect();
    assert_eq!(events.len(), 1);
    assert!(events[0].is_actionable(), "the event wakes `aida watch`");
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn bug_3078_s2_the_command_names_an_independent_enabled_vendor() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    git(
        root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "[AI:claude] fix(x): y (BUG-1)",
        ],
    );
    let head = git(root, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let enable = |names: &str| {
        std::fs::write(
            root.join(".aida/agents.toml"),
            format!("[agents]\nenabled = [{names}]\n"),
        )
        .unwrap();
    };
    enable(r#""claude", "codex", "agy""#);
    let text = filter_refusal_text(root, "PR-12", &head, "codex");
    assert!(
        text.ends_with(
            "Choose another reviewer: aida queue work PR-12 --role reviewer --vendor agy"
        ),
        "the writer of the head is never named: {text}"
    );
    enable(r#""claude", "codex""#);
    let text = filter_refusal_text(root, "PR-12", &head, "codex");
    assert!(!text.contains("aida queue work"), "none left: {text}");
    assert!(text.contains("No other enabled vendor"), "{text}");
    git(
        root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "[AI:codex] fix(x): z (BUG-1)",
        ],
    );
    let head = git(root, &["rev-parse", "HEAD"]);
    let command = filter_refusal_command(root, "PR-12", &head, "codex");
    assert_eq!(
        command.as_deref(),
        Some("aida queue work PR-12 --role reviewer --vendor claude")
    );
    // The printed command parses as a real command line.
    let argv = command.unwrap();
    assert!(
        crate::TEST_CLI.try_parse_from(argv.split(' ')).is_ok(),
        "{argv}"
    );
}

#[test]
fn bug_3078_s2_status_names_the_refusal_in_text_and_json() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let a = dispatch(select(&store, &c, Some("codex".into()), 2).unwrap());
    refused_and_ended(&store, &c, &a.token);
    let json_cli = crate::TEST_CLI
        .try_parse_from(["aida", "review", "watch", "status", "--format", "json"])
        .unwrap();
    let json = json_cli.globals.format == Some(crate::OutputFormat::Json);
    assert!(json);
    let text_cli = crate::TEST_CLI
        .try_parse_from(["aida", "review", "watch", "status"])
        .unwrap();
    assert_eq!(text_cli.globals.format, None);
    let text = pause::status_output(&store, false).unwrap();
    assert!(
        text.contains("The content filter of codex refused the review of PR-1 at head 000000000.")
            && text.contains("(refused at 20"),
        "{text}"
    );
    let value: serde_json::Value =
        serde_json::from_str(&pause::status_output(&store, json).unwrap()).unwrap();
    let row = &value["filter_refusals"][0];
    assert_eq!(row["change"], "PR-1");
    assert_eq!(row["vendor"], "codex");
    assert!(
        row["at"].as_str().is_some_and(|at| at.starts_with("20")),
        "{row}"
    );
    assert!(row["text"]
        .as_str()
        .unwrap()
        .starts_with("The content filter of codex"));
    assert!(row.get("command").is_some(), "{row}");
}

#[test]
fn bug_3078_s2_state_of_today_and_of_an_older_reader_load() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let a = dispatch(select(&store, &c, Some("codex".into()), 2).unwrap());
    let today = serde_json::to_value(&a).unwrap();
    assert!(
        today.get("refused_by_filter").is_none(),
        "left out when absent"
    );
    let loaded: Attempt = serde_json::from_value(today.clone()).unwrap();
    assert!(loaded.refused_by_filter.is_none());
    refused_and_ended(&store, &c, &a.token);
    let state = store.load().unwrap();
    validate_state(&state, &state.repository).unwrap();
    // An attempt ignores fields it does not know, as an older program's
    // attempt does with `refused_by_filter`.
    let mut newer = serde_json::to_value(&state.entries["PR-1"].attempts[0]).unwrap();
    assert!(newer.get("refused_by_filter").is_some());
    newer["a_field_of_a_later_program"] = serde_json::json!({"at": "2026-12-28T00:00:00Z"});
    let read: Attempt = serde_json::from_value(newer).unwrap();
    assert!(read.refused_by_filter.is_some());
}
