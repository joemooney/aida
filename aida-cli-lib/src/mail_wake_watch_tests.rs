// trace:TASK-HOME-2146 | ai:codex
use super::*;
use std::cell::{Cell, RefCell};
use std::fs;

pub(crate) fn fixture_row(root: &Path, process: &ProcIdentity) -> AgentRegistryEntry {
    let now = chrono::Utc::now();
    serde_json::from_value(serde_json::json!({
        "id": agent_registry::agent_id("codex", process.pid),
        "agent_type": "codex", "pid": process.pid, "pid_start": process.legacy().start,
        "pid_namespace": process.pidns_inode, "name": "codex-agent-03", "role": "implementer",
        "started_at": now, "last_active_at": now, "worktree_path": root, "source": "agent-launcher",
        "mail_wake": "pending", "native_session_id": "01a185ba-0000-7000-8000-000000000003",
    }))
    .unwrap()
}

fn local_row(root: &Path) -> (ProcIdentity, AgentRegistryEntry) {
    let process = ProcIdentity::capture(std::process::id()).unwrap();
    let row = fixture_row(root, &process);
    (process, row)
}

fn check_race(at_read: usize, threaded: bool, state: Option<MailWake>, confirms: Option<bool>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (process, mut row) = local_row(root);
    let thread = row.native_session_id.take();
    row.native_session_id = thread.clone().filter(|_| threaded);
    agent_registry::write_entry(root, &row).unwrap();
    let reads = Cell::new(0);
    let calls = Cell::new(0);
    let read = || {
        if reads.replace(reads.get() + 1) + 1 == at_read {
            let mut updated = row.clone();
            updated.native_session_id = thread.clone().filter(|_| threaded || at_read == 3);
            updated.mail_wake = state.or(row.mail_wake);
            updated.ended_at = state.is_none().then(chrono::Utc::now);
            agent_registry::write_entry(root, &updated).unwrap();
        }
        read_row(root, &row.id, &process)
    };
    let mut watch = Watch::default();
    let mut poll = || {
        watch.poll(
            root,
            || if reads.get() < 3 { 117 } else { 120 },
            &|| at_read == 0 && calls.get() > 0,
            &read,
            |pending, heartbeat| {
                calls.set(calls.get() + 1);
                assert_eq!(heartbeat(), state == Some(MailWake::Failed));
                let ok = confirms?;
                arm_pending(root, pending, |_| {
                    anyhow::ensure!(ok, "activation failed");
                    Ok(())
                })
            },
            |_| panic!("unexpected log"),
            |_| panic!("unexpected mail"),
        )
    };
    if !threaded && at_read == 3 {
        assert!(poll());
    }
    assert!(!poll());
    assert_eq!(calls.get(), usize::from(threaded));
    let current = read_row(root, &row.id, &process).unwrap();
    let armed = (confirms == Some(true)).then_some(MailWake::Armed);
    assert_eq!(current.mail_wake, armed.or(state).or(row.mail_wake));
    assert_eq!(current.ended_at.is_some(), at_read != 0 && state.is_none());
}

// trace:TASK-HOME-2146.AC1 | ai:codex
#[test]
fn task_home_2146_hook_failure_before_or_during_attempt() {
    for confirms in [Some(true), Some(false), None] {
        check_race(3, true, Some(MailWake::Failed), confirms);
    }
    check_race(2, true, Some(MailWake::Failed), Some(true));
    check_race(3, false, Some(MailWake::Failed), None);
    use MailWake::{Armed, Off, Retired, Unsupported};
    for state in [Armed, Retired, Off, Unsupported] {
        check_race(3, true, Some(state), None);
    }
    check_race(3, true, None, None);
    check_race(0, true, None, None);
}

// trace:TASK-HOME-2146.AC1 | ai:codex
#[test]
fn task_home_2146_first_failed_row_gets_one_attempt_if_threaded() {
    for confirms in [Some(true), Some(false), None] {
        check_race(1, true, Some(MailWake::Failed), confirms);
    }
    check_race(1, false, Some(MailWake::Failed), None);
}

#[test]
fn task_home_2146_decision_table() {
    let (_, mut row) = local_row(Path::new("."));
    let thread = row.native_session_id.take();
    let mut watch = Watch::default();
    for (sent, secs) in [(false, 119), (false, 120), (true, 120)] {
        if sent {
            let mut notice = Notice::new(&row, String::new());
            notice.deliver(&|| false, &|_| Ok(()), &|_| Ok(()));
            watch.pending = Some(notice);
        }
        for has_thread in [true, false] {
            row.native_session_id = thread.clone().filter(|_| has_thread);
            assert_eq!(
                watch.decide(Some(&row), secs),
                Action::Pending {
                    notice: secs == 120 && !sent,
                    arm: has_thread,
                }
            );
        }
    }
    for state in [
        MailWake::Armed,
        MailWake::Off,
        MailWake::Unsupported,
        MailWake::Failed,
        MailWake::Retired,
    ] {
        row.mail_wake = Some(state);
        assert_eq!(watch.decide(Some(&row), 120), Action::Stop);
    }
    row.mail_wake = None;
    assert_eq!(watch.decide(Some(&row), 120), Action::Wait);
    row.ended_at = Some(chrono::Utc::now());
    assert_eq!(watch.decide(Some(&row), 120), Action::Stop);
    assert_eq!(watch.decide(None, 120), Action::Wait);
}

// trace:TASK-HOME-2146.AC1 trace:TASK-HOME-2146.AC2 | ai:codex
#[test]
fn task_home_2146_unreadable_missing_foreign_then_late_thread_arms() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (process, mut row) = local_row(root);
    let id = row.id.clone();
    let path = agent_registry::registry_path(root, &id);
    let read = || read_row(root, &id, &process);
    let mut watch = Watch::default();
    let now = Cell::new(0);
    let (logs, mail) = (Cell::new(0), Cell::new(0));
    let mut poll = |secs| {
        now.set(secs);
        watch.poll(
            root,
            || now.get(),
            &|| false,
            &read,
            |row, heartbeat| {
                assert_eq!(now.get(), 117);
                assert_eq!(logs.get(), 0);
                now.set(120);
                assert!(heartbeat());
                assert_eq!(read().unwrap().mail_wake, Some(MailWake::Pending));
                assert_eq!(logs.get(), 1);
                now.set(123);
                assert!(heartbeat());
                arm_pending(root, row, |_| Ok(()))
            },
            |body| {
                assert!(body.contains("still pending after two minutes"));
                logs.set(logs.get() + 1);
                Ok(())
            },
            |msg| {
                assert_eq!(msg.to, Recipient::Agent("implementer".into()));
                mail.set(mail.get() + 1);
                Ok(())
            },
        )
    };
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "invalid TOML").unwrap();
    assert!(poll(3));
    fs::remove_file(&path).unwrap();
    assert!(poll(6));
    let start = row
        .pid_start
        .replace("linux:00000000-0000-4000-8000-000000000001:1".into());
    agent_registry::write_entry(root, &row).unwrap();
    assert!(poll(9));
    let thread = row.native_session_id.take();
    row.pid_start = start;
    agent_registry::write_entry(root, &row).unwrap();
    assert!(poll(12));
    row.native_session_id = thread;
    agent_registry::write_entry(root, &row).unwrap();
    assert!(!poll(117));
    assert_eq!((logs.get(), mail.get()), (1, 1));
    assert_eq!(read().unwrap().mail_wake, Some(MailWake::Armed));
}

// trace:TASK-HOME-2146.AC2 | ai:codex
#[test]
fn task_home_2146_no_late_notice_after_arming() {
    check_notice(119, false, false, false);
    check_notice(120, false, false, false);
    check_notice(120, false, true, false);
}

// trace:TASK-HOME-2146.AC2 | ai:codex
#[test]
fn task_home_2146_armed_retries_pending_mail_until_delivery_or_child_exit() {
    check_notice(120, true, false, false);
    check_notice(120, true, false, true);
}

fn check_notice(write_at: u64, retry: bool, late_thread: bool, stop: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (process, mut row) = local_row(root);
    let thread = row.native_session_id.take();
    let id = row.id.clone();
    let read = || read_row(root, &id, &process);
    let (logs, calls, now) = (Cell::new(0), Cell::new(0), Cell::new(119));
    let messages = RefCell::new(Vec::new());
    let mut watch = Watch::default();
    let mut poll = |secs, stopped| {
        now.set(secs);
        watch.poll(
            root,
            || now.get(),
            &|| stopped,
            &read,
            |row, _| {
                calls.set(calls.get() + 1);
                let result = arm_pending(root, row, |_| Ok(()));
                now.set(now.get().max(write_at));
                result
            },
            |_| {
                logs.set(logs.get() + 1);
                Ok(())
            },
            |msg| {
                messages.borrow_mut().push(msg.id.clone());
                anyhow::ensure!(!retry || messages.borrow().len() > 1, "try again");
                Ok(())
            },
        )
    };
    if late_thread {
        agent_registry::write_entry(root, &row).unwrap();
        assert!(poll(120, false));
        assert_eq!((logs.get(), messages.borrow().len()), (1, 1));
    }
    row.native_session_id = thread;
    agent_registry::write_entry(root, &row).unwrap();
    assert_eq!(
        poll(if retry || late_thread { 120 } else { 117 }, false),
        retry
    );
    assert_eq!(read().unwrap().mail_wake, Some(MailWake::Armed));
    if retry {
        assert_eq!(messages.borrow().len(), 1);
        assert!(!poll(123, stop));
    }
    assert_eq!(calls.get(), 1);
    assert_eq!(logs.get(), usize::from(retry || late_thread));
    let messages = messages.borrow();
    assert_eq!(messages.len(), logs.get() + usize::from(retry && !stop));
    assert!(messages.windows(2).all(|pair| pair[0] == pair[1]));
}

// trace:TASK-HOME-2146.AC2 | ai:codex
#[test]
fn task_home_2146_still_pending_reports_once_on_next_poll() {
    let root = Path::new(".");
    let (_, row) = local_row(root);
    let (now, logs, mail) = (Cell::new(117), Cell::new(0), Cell::new(0));
    let mut watch = Watch::default();
    let mut poll = |secs| {
        now.set(secs);
        watch.poll(
            root,
            || now.get(),
            &|| false,
            &|| Some(row.clone()),
            |_, _| {
                now.set(120);
                None
            },
            |_| {
                logs.set(logs.get() + 1);
                Ok(())
            },
            |_| {
                mail.set(mail.get() + 1);
                Ok(())
            },
        )
    };
    assert!(poll(117));
    assert_eq!((logs.get(), mail.get()), (0, 0));
    assert!(poll(120));
    assert!(poll(121));
    assert_eq!((logs.get(), mail.get()), (1, 1));
}

// trace:TASK-HOME-2146.AC2 | ai:codex
#[test]
fn task_home_2146_armed_notice_survives_unreadable_retry_row() {
    let root = Path::new(".");
    let (_, pending) = local_row(root);
    let mut armed = pending.clone();
    armed.mail_wake = Some(MailWake::Armed);
    let logs = Cell::new(0);
    let messages = RefCell::new(Vec::new());
    let mut watch = Watch::default();
    let mut poll = |secs| {
        let reads = Cell::new(0);
        watch.poll(
            root,
            || secs,
            &|| false,
            &|| match (secs, reads.replace(reads.get() + 1)) {
                (120, _) | (123, 0) => Some(pending.clone()),
                (123, 2) => None,
                _ => Some(armed.clone()),
            },
            |_, _| None,
            |_| {
                logs.set(logs.get() + 1);
                Ok(())
            },
            |msg| {
                messages.borrow_mut().push(msg.id.clone());
                anyhow::ensure!(messages.borrow().len() == 2, "first mail attempt failed");
                Ok(())
            },
        )
    };
    assert!(poll(120));
    assert!(poll(123));
    assert!(!poll(126));
    assert_eq!(logs.get(), 1);
    let messages = messages.borrow();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0], messages[1]);
}

#[test]
fn task_home_2146_unsaved_attempts_back_off_and_report_last_reason() {
    let root = Path::new("/example checkout");
    let (_, mut row) = local_row(root);
    row.name = Some("handle'with-quote".into());
    let mut watch = Watch::default();
    let calls = RefCell::new(Vec::new());
    let logs = RefCell::new(Vec::new());
    let mail = RefCell::new(Vec::new());
    for secs in (3..=129).step_by(3) {
        assert!(watch.poll(
            root,
            || secs,
            &|| false,
            &|| {
                let mut snapshot = row.clone();
                if (51..120).contains(&secs) {
                    snapshot.native_session_id = None;
                }
                Some(snapshot)
            },
            |_, _| {
                if secs == 120 {
                    assert_eq!(logs.borrow().len(), 1, "notice precedes arming");
                }
                calls.borrow_mut().push(secs);
                Some(Armed {
                    state: MailWake::Failed,
                    recorded: false,
                    warning: Some(format!("could not save at {secs}")),
                })
            },
            |body| {
                logs.borrow_mut().push(body.to_owned());
                Ok(())
            },
            |msg| {
                mail.borrow_mut().push(msg.clone());
                Ok(())
            },
        ));
        let expected = usize::from(secs >= 120);
        assert_eq!(logs.borrow().len(), expected);
        assert_eq!(mail.borrow().len(), expected);
    }
    assert_eq!(*calls.borrow(), [3, 6, 12, 24, 48, 120]);
    let body = &logs.borrow()[0];
    assert!(body.contains("could not save at 48"));
    assert!(body.contains("cd '/example checkout'"));
    assert!(body.contains(r#"aida agent wake arm 'handle'"'"'with-quote'"#));
    assert_eq!(&mail.borrow()[0].body, body);
    assert_eq!(watch.delay, 60);
    assert_eq!(watch.retry_at, 180);
}

#[test]
fn task_home_2146_each_delivery_retries_independently_with_stable_message() {
    let root = Path::new(".");
    let (_, mut row) = local_row(root);
    row.native_session_id = None;
    for fail_log in [false, true] {
        let attempts = Cell::new(0);
        let log_count = Cell::new(0);
        let messages = RefCell::new(Vec::new());
        let mut watch = Watch::default();
        for secs in [120, 123, 126] {
            assert!(watch.poll(
                root,
                || secs,
                &|| false,
                &|| Some(row.clone()),
                |_, _| panic!("no thread"),
                |_| {
                    if fail_log && attempts.replace(1) == 0 {
                        anyhow::bail!("log failed");
                    }
                    log_count.set(log_count.get() + 1);
                    Ok(())
                },
                |msg| {
                    messages.borrow_mut().push(msg.clone());
                    if !fail_log && attempts.replace(1) == 0 {
                        anyhow::bail!("mail failed");
                    }
                    Ok(())
                },
            ));
        }
        assert_eq!(log_count.get(), 1);
        let messages = messages.borrow();
        assert_eq!(messages.len(), if fail_log { 1 } else { 2 });
        assert!(messages
            .iter()
            .all(|msg| msg.id == messages[0].id && msg.timestamp == messages[0].timestamp));
        assert_eq!(messages[0].to, Recipient::Agent("implementer".into()));
    }
}

#[test]
fn task_home_2146_only_own_failure_reports_and_stop_suppresses_it() {
    for (stop_during_arm, competing_failure) in [(true, false), (false, true), (false, false)] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (process, row) = local_row(root);
        agent_registry::write_entry(root, &row).unwrap();
        let read = || read_row(root, &row.id, &process);
        let stopped = Cell::new(false);
        let logged = Cell::new(false);
        let attempts = Cell::new(0);
        let mut watch = Watch::default();
        let mut poll = |secs| {
            watch.poll(
                root,
                || secs,
                &|| stopped.get(),
                &read,
                |row, _| {
                    arm_pending(root, row, |_| {
                        stopped.set(stop_during_arm);
                        if competing_failure {
                            agent_registry::set_mail_wake_on_row(root, row, MailWake::Failed)
                                .unwrap();
                        }
                        anyhow::bail!("activation failed")
                    })
                },
                |body| {
                    assert!(!logged.replace(true));
                    assert!(
                        body.contains("activation failed")
                            && body.contains("wake arm codex-agent-03")
                    );
                    Ok(())
                },
                |_| {
                    if attempts.replace(attempts.get() + 1) == 0 {
                        anyhow::bail!("retry me");
                    }
                    Ok(())
                },
            )
        };
        let reports = !stop_during_arm && !competing_failure;
        assert_eq!(poll(3), reports);
        assert_eq!(logged.get(), reports);
        if reports {
            assert!(!poll(6));
        }
        assert_eq!(attempts.get(), if reports { 2 } else { 0 });
        assert_eq!(read().unwrap().mail_wake, Some(MailWake::Failed));
    }
}

#[test]
fn task_home_2146_log_refuses_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".aida")).unwrap();
    let log = root.join(".aida/mail-wake-launch.log");
    let target = root.join("target");
    fs::write(&target, "original").unwrap();
    let link: [fn(&Path, &Path) -> std::io::Result<()>; 2] = [
        |target, link| std::os::unix::fs::symlink(target, link),
        |target, link| fs::hard_link(target, link),
    ];
    for create in link {
        create(&target, &log).unwrap();
        assert!(write_log(root, "notice").is_err());
        fs::remove_file(&log).unwrap();
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), "original");
    write_log(root, "notice\nsecond line").unwrap();
    let lines = fs::read_to_string(&log).unwrap();
    assert_eq!(lines.lines().count(), 1);
    assert!(lines.contains("notice\\nsecond line"));
}

#[test]
fn task_home_2146_notice_delivery_keeps_retention_warnings_off_the_terminal() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (quiet, control) = stderr
            .split_once("control write\n")
            .expect("control reached");
        assert!(
            !quiet.contains("mail retention is not established"),
            "{stderr}"
        );
        assert!(
            control.contains("mail retention is not established"),
            "{stderr}"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert!(crate::test_git::git_command()
        .args(["init", "-q"])
        .arg(root)
        .status()
        .unwrap()
        .success());
    fs::create_dir_all(root.join(".git/aida")).unwrap();
    fs::write(root.join(".git/aida/mail-lifecycle"), "invalid anchor").unwrap();
    let (_, row) = local_row(root);
    let notice = Notice::new(&row, "notice".into());
    let mail = notice.message.unwrap();
    for _ in 0..2 {
        aida_core::mailbox::write_local_message_quiet(root, &mail).unwrap();
    }
    assert_eq!(
        aida_core::mailbox::read_local_messages(root).unwrap().len(),
        1
    );
    // The control write still emits the diagnostic, including after the quiet writes.
    eprintln!("control write");
    aida_core::mailbox::write_local_message(root, &mail).unwrap();
}

#[test]
fn task_home_2146_arm_refuses_a_row_redirected_during_service() {
    let dir = tempfile::tempdir().unwrap();
    let (process, row) = local_row(dir.path());
    let root = dir.path();
    agent_registry::write_entry(root, &row).unwrap();
    let mut foreign = row.clone();
    foreign.id = "foreign-row".into();
    let path = agent_registry::registry_path(root, &row.id);
    let foreign_path = agent_registry::registry_path(root, &foreign.id);
    fs::write(&foreign_path, "untouched").unwrap();
    let outcome = arm_pending(root, &row, |_| {
        fs::write(&path, toml::to_string(&foreign).unwrap())?;
        Ok(())
    })
    .unwrap();
    assert!(!outcome.recorded);
    assert!(read_row(root, &row.id, &process).is_none());
    assert_eq!(fs::read_to_string(foreign_path).unwrap(), "untouched");
}
