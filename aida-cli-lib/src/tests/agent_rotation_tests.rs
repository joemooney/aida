// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
use super::*;
use std::sync::atomic::AtomicBool;

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
}

fn record(ts: i64, seat: &str, handle: &str, sid: Option<&str>, final_: bool) -> HandoffRecord {
    HandoffRecord {
        ts: at(ts),
        seat: seat.to_string(),
        event: "handoff".to_string(),
        path: format!(".aida/handoff/{seat}/{ts}.md"),
        handle: Some(handle.to_string()),
        native_session_id: sid.map(str::to_string),
        final_,
        generation: None,
        rotation_run: None,
    }
}

fn run(sid: Option<&'static str>) -> GenerationRun<'static> {
    GenerationRun {
        seat: "advisor",
        handle: "claude-advisor-08",
        native_session_id: sid,
        spawned_at: at(0),
    }
}

fn decide(sid: Option<&'static str>, exit: i64, records: &[HandoffRecord]) -> RotationDecision {
    rotation_decision(
        &run(sid),
        at(exit),
        records,
        &[],
        &RotationPolicy::default(),
    )
}

#[test]
fn a_handoff_from_this_session_relaunches() {
    let r = [record(
        500,
        "advisor",
        "claude-advisor-08",
        Some("s1"),
        false,
    )];
    assert_eq!(
        decide(Some("s1"), 600, &r),
        RotationDecision::Relaunch {
            handoff: PathBuf::from(".aida/handoff/advisor/500.md"),
            stamp: at(500),
        }
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.acc7cb9f | ai:claude
#[test]
fn a_stale_or_foreign_handoff_never_relaunches() {
    // Another session of the same handle (a stale handoff), another handle,
    // and a sibling seat: none is this generation's.
    let r = [
        record(500, "advisor", "claude-advisor-08", Some("old"), false),
        record(510, "advisor", "claude-advisor-06", Some("s1"), false),
        record(520, "reviewer", "claude-advisor-08", Some("s1"), false),
    ];
    assert_eq!(decide(Some("s1"), 600, &r), RotationDecision::Exit);
}

// A resumed conversation keeps its id: its handoff from before this
// generation's start is not fresh (a), the newer one is (b), and one written
// at the start's very second counts (c). trace:STORY-HOME-1158 | ai:claude
#[test]
fn a_handoff_from_before_the_start_never_counts_even_with_the_same_id() {
    let before = record(-5, "advisor", "claude-advisor-08", Some("s1"), false);
    assert_eq!(
        decide(Some("s1"), 600, &[before.clone()]),
        RotationDecision::Exit
    );
    let after = record(30, "advisor", "claude-advisor-08", Some("s1"), false);
    assert_eq!(
        decide(Some("s1"), 600, &[before, after]),
        RotationDecision::Relaunch {
            handoff: PathBuf::from(".aida/handoff/advisor/30.md"),
            stamp: at(30),
        }
    );
    let at_start = [record(0, "advisor", "claude-advisor-08", Some("s1"), false)];
    assert!(matches!(
        decide(Some("s1"), 600, &at_start),
        RotationDecision::Relaunch { .. }
    ));
}

#[test]
fn without_a_seeded_session_id_freshness_falls_back_to_the_spawn_time() {
    let stale = [record(-5, "advisor", "claude-advisor-08", None, false)];
    assert_eq!(decide(None, 600, &stale), RotationDecision::Exit);
    let fresh = [record(5, "advisor", "claude-advisor-08", None, false)];
    assert!(matches!(
        decide(None, 600, &fresh),
        RotationDecision::Relaunch { .. }
    ));
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.acc7cb9f | ai:claude
#[test]
fn a_final_handoff_ends_the_run() {
    let r = [record(
        500,
        "advisor",
        "claude-advisor-08",
        Some("s1"),
        true,
    )];
    assert_eq!(decide(Some("s1"), 600, &r), RotationDecision::Final);
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.ac7aed7c | ai:claude
#[test]
fn a_fast_exit_without_a_handoff_is_a_crash_but_with_one_is_a_rotation() {
    assert_eq!(
        decide(Some("s1"), 12, &[]),
        RotationDecision::Crash { after_secs: 12 }
    );
    let r = [record(5, "advisor", "claude-advisor-08", Some("s1"), false)];
    assert!(matches!(
        decide(Some("s1"), 12, &r),
        RotationDecision::Relaunch { .. }
    ));
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.ac7aed7c | ai:claude
#[test]
fn the_window_caps_relaunches() {
    let r = [record(
        500,
        "advisor",
        "claude-advisor-08",
        Some("s1"),
        false,
    )];
    let policy = RotationPolicy::default();
    let three = [at(100), at(200), at(300)];
    assert_eq!(
        rotation_decision(&run(Some("s1")), at(600), &r, &three, &policy),
        RotationDecision::Limit {
            relaunches: 3,
            window_mins: 10
        }
    );
    // Relaunches older than the window no longer count.
    let old = [at(-1000), at(-900), at(300)];
    assert!(matches!(
        rotation_decision(&run(Some("s1")), at(600), &r, &old, &policy),
        RotationDecision::Relaunch { .. }
    ));
}

#[test]
fn stop_messages_say_why() {
    let crash = stop_message("h", 2, &RotationDecision::Crash { after_secs: 12 });
    assert!(crash.contains("h #2 exited after 12s without a handoff"));
    let limit = stop_message(
        "h",
        4,
        &RotationDecision::Limit {
            relaunches: 3,
            window_mins: 10,
        },
    );
    assert!(limit.contains("3 relaunches in 10 min (limit)"));
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.aca30260 | ai:claude
#[test]
fn countdown_runs_to_zero_or_stops_on_ctrl_c() {
    let stop = AtomicBool::new(false);
    let mut ticks = 0;
    let mut out = Vec::new();
    assert!(countdown("h", 2, 5, &stop, &mut || ticks += 1, &mut out));
    assert_eq!(ticks, 5);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("relaunching h #2 in 5s, Ctrl-C to stop"));

    let stop = AtomicBool::new(false);
    let mut n = 0;
    let mut out = Vec::new();
    let proceed = countdown(
        "h",
        2,
        5,
        &stop,
        &mut || {
            n += 1;
            if n == 2 {
                stop.store(true, Ordering::SeqCst);
            }
        },
        &mut out,
    );
    assert!(!proceed);
    assert_eq!(n, 2);
}

#[test]
fn a_stamped_handoff_round_trips_through_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let writer = crate::seat_rotation::HandoffWriter {
        handle: Some("claude-advisor-08".to_string()),
        native_session_id: Some("s1".to_string()),
        generation: Some(2),
        final_: false,
        snapshot_owner: None,
        rotation_run: None,
    };
    let w =
        crate::seat_rotation::write_handoff_by(dir.path(), "advisor", "next: x", at(5), &writer)
            .unwrap();
    let latest = std::fs::read_to_string(&w.latest).unwrap();
    assert!(latest.contains("handle=claude-advisor-08 generation=2"));
    let records = read_handoff_log(dir.path(), "advisor");
    assert_eq!(records.len(), 1);
    let RotationDecision::Relaunch { handoff, stamp } = rotation_decision(
        &run(Some("s1")),
        at(600),
        &records,
        &[],
        &RotationPolicy::default(),
    ) else {
        panic!("expected a relaunch");
    };
    // The log's stamp identifies the very file the writer produced.
    let matched = matched_handoff(
        &dir.path().join(&handoff).display().to_string(),
        &stamp.to_rfc3339(),
    )
    .unwrap();
    assert!(matched.contains("next: x"), "{matched}");
    let final_writer = crate::seat_rotation::HandoffWriter {
        final_: true,
        ..writer
    };
    crate::seat_rotation::write_handoff_by(dir.path(), "advisor", "done", at(6), &final_writer)
        .unwrap();
    let records = read_handoff_log(dir.path(), "advisor");
    assert_eq!(
        rotation_decision(
            &run(Some("s1")),
            at(600),
            &records,
            &[],
            &RotationPolicy::default()
        ),
        RotationDecision::Final
    );
}

#[test]
fn reseeding_replaces_the_session_id() {
    let mut args = vec![
        "--model".to_string(),
        "opus".to_string(),
        "--session-id".to_string(),
        "old".to_string(),
    ];
    crate::agent_launch::reseed_session_args("claude", &mut args, Some("new"));
    assert_eq!(args, ["--model", "opus", "--session-id", "new"]);
}

#[test]
fn the_supervised_ceiling_notice_promises_a_relaunch_under_the_handle() {
    let line =
        crate::seat_rotation::rotation_notice_line(400_000, Some(300_000), "advisor").unwrap();
    let supervised =
        crate::seat_rotation::supervised_rotation_notice(&line, "advisor", "claude-advisor-08");
    assert!(supervised.starts_with("Seat rotation: context at 400k tokens (ceiling 300k)."));
    assert!(supervised.contains("relaunches you as claude-advisor-08"));
    assert!(!supervised.contains("start a fresh session"));
}

// The launch's own reservation becomes a relay run: every generation binds
// the same recipient, the label is held in the gap between generations, and
// ending the run lets it go.
// trace:STORY-b6b1278890774ef993d2ebc327862470-101.ac433c65 | ai:claude
#[test]
fn the_rotation_run_keeps_one_recipient_across_generations() {
    use crate::agent_handle::{load_reservation, reserve_handle, HandleRequest};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let handle = "claude-advisor-08";
    reserve_handle(
        &root,
        &HandleRequest {
            agent_type: "claude",
            role: Some("advisor"),
            explicit: Some(handle),
            launcher: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut run = RotationRun::bind(&root, handle).unwrap();
    let first = load_reservation(&root, handle).unwrap();
    assert_eq!(first.recipient_id, run.run_id);
    run.bind_child(Some("gen-1"), "native").unwrap();
    let gen1 = load_reservation(&root, handle).unwrap();
    assert_eq!(gen1.native_session_id.as_deref(), Some("gen-1"));
    // The gap: no child is bound, and another launch cannot take the label.
    assert_eq!(
        crate::relay_mail::run_holding(&root, &gen1).as_deref(),
        Some(run.run_id.as_str())
    );
    let note = || ls_rotation_note(rotation_census(&root).get(handle), true, Utc::now());
    assert_eq!(note(), "  containment:native");
    let other = reserve_handle(
        &root,
        &HandleRequest {
            agent_type: "claude",
            explicit: Some(handle),
            native_session_id: Some("intruder"),
            ..Default::default()
        },
    );
    assert!(other.is_err(), "the label must be held between generations");
    run.bind_child(Some("gen-2"), "none").unwrap();
    // The list shows the current generation, not the first. trace:BUG-2996 | ai:claude
    assert!(
        note().starts_with("  containment:not by AIDA  rotated "),
        "{}",
        note()
    );
    // The last child's row while the relay waits: ended, still rotated.
    let ended = ls_rotation_note(rotation_census(&root).get(handle), false, Utc::now());
    assert!(ended.starts_with("  rotated "), "{ended}");
    let gen2 = load_reservation(&root, handle).unwrap();
    assert_eq!(gen2.recipient_id, gen1.recipient_id);
    assert_eq!(gen2.native_session_id.as_deref(), Some("gen-2"));
    run.end(crate::relay_mail::TerminalReason::Exit);
    assert!(crate::relay_mail::run_holding(&root, &gen2).is_none());
}

// trace:BUG-2996 | ai:codex
#[test]
fn bug_2996_the_list_shows_the_containment_on_the_current_row_only() {
    assert_containment_rows("codex", None, false, false);
}

#[test]
fn bug_2996_the_list_leaves_the_sole_crashed_row_unlabeled_after_rebind() {
    assert_containment_rows("codex", None, true, false);
}

#[test]
fn bug_2996_the_list_matches_a_seeded_native_session_id() {
    assert_containment_rows("claude", Some("seeded-child"), false, false);
}

#[test]
fn bug_2996_the_list_omits_rotation_when_the_reservation_is_corrupt() {
    assert_containment_rows("codex", None, false, true);
}

fn assert_containment_rows(
    vendor: &str,
    session: Option<&str>,
    without_identity: bool,
    corrupt_reservation: bool,
) {
    use crate::{agent_handle, agent_registry};

    let handle = format!("{vendor}-advisor-08");
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let rows: Vec<_> = stdout
            .lines()
            .filter(|line| line.starts_with(&handle))
            .collect();
        assert_eq!(rows.len(), if without_identity { 1 } else { 2 }, "{stdout}");
        let crashed_rows = rows.iter().filter(|row| row.contains("crashed-before"));
        assert_eq!(crashed_rows.count(), 1, "{stdout}");
        for row in rows {
            let count = row[handle.len()..].split_whitespace().next();
            assert_eq!(
                count.filter(|cell| cell.starts_with('#')),
                (!corrupt_reservation).then_some("#2"),
                "{row}"
            );
            assert_eq!(row.contains("  rotated "), !corrupt_reservation, "{row}");
            let labeled = row.contains("runs-now") && !without_identity && !corrupt_reservation;
            assert_eq!(row.contains("  containment:"), labeled, "{row}");
            if labeled {
                assert!(row.contains("  containment:aida  rotated "), "{row}");
            }
        }
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(root.join(".aida/config.toml"), "").unwrap();
    let run = RotationRun::bind(&root, &handle).unwrap();
    run.bind_child(None, "none").unwrap();
    if !without_identity {
        run.bind_child(session, "aida").unwrap();
    }
    let bound = agent_handle::load_reservation(&root, &handle).unwrap();
    let mut current = {
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_AGENT_TYPE", Some(vendor)),
            (agent_handle::HANDLE_ENV, Some(&handle)),
            (
                agent_handle::LAUNCH_TOKEN_ENV,
                bound.launch_token.as_deref(),
            ),
        ]);
        let binary = agent_registry::AgentBinaryIdentity::new("0.0.0".into(), "test".into());
        let session_id = Some(session.unwrap_or("token-child"));
        let row =
            agent_registry::touch_session_start_agent(&root, &root, session_id, &binary).unwrap();
        assert_eq!(row.name.as_deref(), Some(handle.as_str()));
        let registered = agent_handle::load_reservation(&root, &handle).unwrap();
        assert_eq!(
            registered.registry_id.as_deref(),
            session.is_none().then_some(row.id.as_str())
        );
        assert_eq!(registered.native_session_id.as_deref(), session_id);
        row
    };
    current.description = Some("runs-now".into());
    let step = chrono::Duration::seconds(1);
    current.started_at = bound.reserved_at - step;
    let mut crashed = current.clone();
    crashed.pid = i32::MAX as u32;
    crashed.id = format!("{vendor}-{}", crashed.pid);
    crashed.pid_start = None;
    crashed.description = Some("crashed-before".into());
    crashed.started_at = bound.reserved_at + if without_identity { -step } else { step };
    if without_identity {
        // The rebind's local PID cleanup cannot observe the crashed row's namespace.
        crashed.pid_namespace = current.pid_namespace.map(|namespace| namespace + 1);
    }
    crashed.native_session_id = None;
    crashed.claude_session_id = None;
    agent_registry::write_entry(&root, &crashed).unwrap();
    if without_identity {
        std::fs::remove_file(agent_registry::registry_path(&root, &current.id)).unwrap();
        run.bind_child(None, "aida").unwrap();
        let rebound = agent_handle::load_reservation(&root, &handle).unwrap();
        assert_eq!(rebound.recipient_id, run.run_id);
        assert!(rebound.launch_token.is_some());
        assert!(rebound.registry_id.is_none() && rebound.native_session_id.is_none());
    } else {
        agent_registry::write_entry(&root, &current).unwrap();
    }
    if corrupt_reservation {
        let path = agent_handle::handles_dir(&root).join(format!("{handle}.toml"));
        std::fs::write(path, "invalid reservation").unwrap();
    }
    let _ambient = crate::test_env::AmbientGuard::hermetic(&root, None);
    crate::agent_registry_root::agent_ls_in(&root, true, false, false).unwrap();
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.acb71b7b | ai:claude
#[test]
fn ls_shows_the_generation_and_the_last_rotation() {
    use crate::relay_mail::ChildBinding;
    let child = |generation, secs| ChildBinding {
        generation,
        native_session_id: None,
        bound_at: at(secs),
        containment: None,
    };
    // Run generation 2 is the first child: no rotation yet.
    let first = rotation_status(&[child(2, 0)]).unwrap();
    assert_eq!(first.generation, 1);
    assert_eq!(
        ls_handle_label("claude-advisor-08", Some(&first)),
        "claude-advisor-08"
    );
    assert_eq!(ls_rotation_note(Some(&first), true, at(100)), "");
    let third = rotation_status(&[child(2, 0), child(3, 100), child(4, 200)]).unwrap();
    assert_eq!(third.generation, 3);
    assert_eq!(
        ls_handle_label("claude-advisor-08", Some(&third)),
        "claude-advisor-08 #3"
    );
    assert!(ls_rotation_note(Some(&third), true, at(320)).starts_with("  rotated 2m"));
    assert_eq!(rotation_status(&[]), None);
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.acccf8c6 | ai:claude
#[test]
fn a_rotated_hello_names_the_generation_and_the_previous_session() {
    use crate::advisor_handshake::{handle_label, hello_message, HelloContext, Rotation};
    let rotation = Rotation {
        generation: 3,
        previous_native_session_id: Some("s2".into()),
    };
    assert_eq!(
        handle_label("claude-implementer-12", Some(&rotation)),
        "claude-implementer-12 #3 (rotated)"
    );
    let ctx = HelloContext {
        handle: "claude-implementer-12".into(),
        from_source: aida_core::mailbox::SenderSource::Explicit,
        role: "implementer".into(),
        spec: None,
        path: PathBuf::from("/w"),
        rotation: Some(rotation),
        session_started: None,
    };
    let msg = hello_message("id-1", &ctx, "advisor", Path::new("/m"), at(0));
    assert!(msg
        .body
        .contains("generation: 3 (rotated; previous session s2)"));
    assert_eq!(msg.from, "claude-implementer-12");
    // One advisor thread per handle, whatever the generation.
    assert_eq!(msg.thread_id, "aida-hello-claude-implementer-12");
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[test]
fn successive_generations_resend_the_hello_on_one_thread() {
    use crate::advisor_handshake::{send_hello, HelloContext, Rotation, SendOutcome};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(root.join(".aida/config.toml"), "").unwrap();
    let store = root.join(".aida-store");
    let home = crate::mailbox_store::mailbox_home(&root);
    let gen1_started = Utc::now() - chrono::Duration::seconds(30);
    let mut ctx = HelloContext {
        handle: "claude-implementer-12".into(),
        from_source: aida_core::mailbox::SenderSource::Explicit,
        role: "implementer".into(),
        spec: None,
        path: root.clone(),
        rotation: None,
        session_started: Some(gen1_started),
    };
    let first = send_hello(
        &home,
        &store,
        &ctx,
        gen1_started + chrono::Duration::seconds(1),
    )
    .unwrap();
    assert!(!matches!(first, SendOutcome::AlreadySent(_)));
    // Generation 1 re-running its hook does not send twice.
    let again = send_hello(
        &home,
        &store,
        &ctx,
        gen1_started + chrono::Duration::seconds(2),
    )
    .unwrap();
    assert!(matches!(again, SendOutcome::AlreadySent(_)));
    // Generation 2 has a new registry row (a later start) and says hello
    // again, as #2, on the same thread.
    let gen2_started = Utc::now();
    ctx.session_started = Some(gen2_started);
    ctx.rotation = Some(Rotation {
        generation: 2,
        previous_native_session_id: Some("s1".into()),
    });
    let second = send_hello(
        &home,
        &store,
        &ctx,
        gen2_started + chrono::Duration::seconds(1),
    )
    .unwrap();
    let (SendOutcome::Sent(rec) | SendOutcome::Queued(rec)) = &second else {
        panic!("generation 2 must send its own hello: {second:?}");
    };
    assert_eq!(rec.rotation.as_ref().map(|r| r.generation), Some(2));
    assert_ne!(rec.hello_id, first.record().hello_id);
    let hellos: Vec<_> = crate::mailbox_store::read_local_messages(&root)
        .unwrap()
        .into_iter()
        .filter(crate::advisor_handshake::is_hello)
        .collect();
    assert_eq!(hellos.len(), 2, "{hellos:?}");
    assert!(hellos
        .iter()
        .all(|m| m.thread_id == "aida-hello-claude-implementer-12"));
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[test]
fn the_matched_handoff_loads_only_with_its_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let w = crate::seat_rotation::write_handoff_by(
        dir.path(),
        "claude",
        "mine",
        at(5),
        &crate::seat_rotation::HandoffWriter::default(),
    )
    .unwrap();
    let path = w.path.display().to_string();
    assert!(matched_handoff(&path, &at(5).to_rfc3339())
        .unwrap()
        .contains("mine"));
    let wrong = matched_handoff(&path, &at(6).to_rfc3339()).unwrap_err();
    assert!(wrong.contains("instead of"), "{wrong}");
    let gone = matched_handoff(&format!("{path}.missing"), &at(5).to_rfc3339()).unwrap_err();
    assert!(gone.contains("is gone"), "{gone}");
    assert!(matched_handoff("", &at(5).to_rfc3339()).is_err());
    assert!(matched_handoff(&path, "not-a-time").is_err());
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[test]
fn the_config_default_rotates_only_a_terminal_launch() {
    // Explicit --rotate always supervises (a script may ask for it).
    assert!(rotation_enabled("claude", true, false, false));
    // agents.toml `rotate = true`: a terminal launch, never a piped one.
    assert!(rotation_enabled("claude", false, true, true));
    assert!(!rotation_enabled("claude", false, true, false));
    assert!(!rotation_enabled("claude", false, false, true));
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[test]
fn codex_rotates_like_claude_and_other_vendors_do_not() {
    assert!(rotation_enabled("codex", true, false, false));
    assert!(rotation_enabled("codex", false, true, true));
    assert!(!rotation_enabled("codex", false, true, false));
    assert!(!rotation_enabled("antigravity", true, true, true));
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[test]
fn a_generation_uses_its_seeded_id_else_the_thread_its_hook_recorded() {
    assert_eq!(
        generation_session_id(Some("seed"), Some("t")).as_deref(),
        Some("seed")
    );
    assert_eq!(
        generation_session_id(None, Some("thread-1")).as_deref(),
        Some("thread-1")
    );
    assert_eq!(generation_session_id(None, Some("  ")), None);
    assert_eq!(generation_session_id(None, None), None);
}

/// Codex freshness: with the thread known, only that thread's handoff
/// counts; with none, any same-handle handoff written after the spawn does.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[test]
fn codex_freshness_uses_the_thread_once_known_else_the_spawn_time() {
    let other = [record(
        5,
        "advisor",
        "claude-advisor-08",
        Some("thread-2"),
        false,
    )];
    let own = [record(
        5,
        "advisor",
        "claude-advisor-08",
        Some("thread-1"),
        false,
    )];
    let before_spawn = [record(
        -5,
        "advisor",
        "claude-advisor-08",
        Some("thread-1"),
        false,
    )];
    let known = run(Some("thread-1"));
    assert!(fresh_handoff(&other, &known).is_none());
    assert!(fresh_handoff(&own, &known).is_some());
    let unknown = run(None);
    assert!(fresh_handoff(&other, &unknown).is_some());
    assert!(fresh_handoff(&before_spawn, &unknown).is_none());
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[test]
fn an_explicit_rotate_refuses_a_resume_and_the_default_is_off_for_it() {
    let err = refuse_rotating_resume(true).unwrap_err();
    assert!(err.contains("cannot supervise a resumed session"), "{err}");
    assert!(refuse_rotating_resume(false).is_ok());
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[test]
fn the_supervisor_and_the_handoff_commands_share_one_seat() {
    use crate::session_misc::resolve_handoff_seat_from;
    // No --role: the supervisor rotates on the agent type and names it in
    // AIDA_ROTATION_SEAT, which the child's handoff commands then use.
    let seat = supervisor_seat(None, "claude");
    assert_eq!(seat, "claude");
    assert_eq!(
        resolve_handoff_seat_from(None, Some(&seat), None).unwrap(),
        "claude"
    );
    // With a role the two agree too, and the rotation seat beats the role.
    let seat = supervisor_seat(Some("Advisor"), "claude");
    assert_eq!(seat, "advisor");
    assert_eq!(
        resolve_handoff_seat_from(None, Some(&seat), Some("implementer")).unwrap(),
        "advisor"
    );
    assert_eq!(
        resolve_handoff_seat_from(None, None, Some("implementer")).unwrap(),
        "implementer"
    );
    assert_eq!(
        resolve_handoff_seat_from(Some("x"), Some(&seat), None).unwrap(),
        "x"
    );
    assert!(resolve_handoff_seat_from(None, None, None).is_err());
}

// trace:TASK-4359 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_4359_late_stop_attempts_no_signal() {
    use std::os::fd::FromRawFd;
    use std::process::{Command, Stdio};

    let mut child = Command::new("sh")
        .args(["-c", "read -r release && exit 23"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
    assert!(
        fd >= 0,
        "pin fake child: {}",
        std::io::Error::last_os_error()
    );
    let pinned = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    child.stdin.take().unwrap().write_all(b"go\n").unwrap();
    let mut poll_fd = libc::pollfd {
        fd: pinned.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ready =
        unsafe { libc::poll(&mut poll_fd, 1, 5000) } == 1 && poll_fd.revents & libc::POLLIN != 0;
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        panic!("fake child did not report exit through pidfd");
    }
    let shutdown = end_pinned_child(&pinned, &AtomicBool::new(false));
    let status = child.wait().unwrap();
    let sends = PINNED_SENDS.with_borrow_mut(std::mem::take);
    assert_eq!(sends.len(), 0, "late Stop signal attempts");
    assert!(!shutdown);
    assert_eq!(status.code(), Some(23));
    eprintln!(
        "late Stop: {} signal attempts; original {status}",
        sends.len()
    );
}

// trace:STORY-2653 | ai:codex
#[test]
fn turn_monitor_requires_notice_fresh_own_handoff_and_stop_boundary() {
    use crate::seat_rotation::{write_handoff_by, HandoffWriter};
    let dir = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("20")
        .spawn()
        .unwrap();
    let started = Utc::now();
    let monitor = TurnMonitor::start(
        dir.path().into(),
        Some(("advisor".into(), 1)),
        "codex-advisor-1".into(),
        started,
        child.id(),
        Some("own".into()),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    let writer = HandoffWriter {
        handle: Some("codex-advisor-1".into()),
        native_session_id: Some("own".into()),
        generation: Some(1),
        final_: false,
        snapshot_owner: None,
        rotation_run: None,
    };
    let payload = |event: &str, session: &str| {
        serde_json::json!({"session_id":session,"hook_event_name":event}).to_string()
    };
    let alive = |child: &mut std::process::Child| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(child.try_wait().unwrap().is_none());
    };
    // A notice without any handoff cannot end the session.
    hook_turn(
        dir.path(),
        "advisor",
        &payload("UserPromptSubmit", "own"),
        true,
        &writer,
    )
    .unwrap();
    hook_turn(
        dir.path(),
        "advisor",
        &payload("Stop", "own"),
        false,
        &writer,
    )
    .unwrap();
    alive(&mut child);
    hook_turn(
        dir.path(),
        "advisor",
        &payload("UserPromptSubmit", "own"),
        false,
        &writer,
    )
    .unwrap();
    // A Stop with no notice cannot initiate rotation, even with a handoff.
    write_handoff_by(dir.path(), "advisor", "old", Utc::now(), &writer).unwrap();
    hook_turn(
        dir.path(),
        "advisor",
        &payload("Stop", "own"),
        true,
        &writer,
    )
    .unwrap();
    alive(&mut child);
    hook_turn(
        dir.path(),
        "advisor",
        &payload("UserPromptSubmit", "own"),
        true,
        &writer,
    )
    .unwrap();
    hook_turn(
        dir.path(),
        "advisor",
        &payload("Stop", "own"),
        false,
        &writer,
    )
    .unwrap();
    alive(&mut child); // Handoff predates notice.
    let sibling = HandoffWriter {
        native_session_id: Some("sibling".into()),
        ..writer.clone()
    };
    write_handoff_by(dir.path(), "advisor", "sibling", Utc::now(), &sibling).unwrap();
    hook_turn(
        dir.path(),
        "advisor",
        &payload("Stop", "own"),
        false,
        &writer,
    )
    .unwrap();
    alive(&mut child);
    // Compaction disarms the notice; a later handoff alone still cannot rotate.
    hook_turn(
        dir.path(),
        "advisor",
        &payload("UserPromptSubmit", "own"),
        false,
        &writer,
    )
    .unwrap();
    write_handoff_by(dir.path(), "advisor", "compacted", Utc::now(), &writer).unwrap();
    hook_turn(
        dir.path(),
        "advisor",
        &payload("Stop", "own"),
        false,
        &writer,
    )
    .unwrap();
    alive(&mut child);
    hook_turn(
        dir.path(),
        "advisor",
        &payload("UserPromptSubmit", "own"),
        true,
        &writer,
    )
    .unwrap();
    write_handoff_by(dir.path(), "advisor", "fresh", Utc::now(), &writer).unwrap();
    alive(&mut child); // No Stop boundary since the fresh write.
    hook_turn(
        dir.path(),
        "advisor",
        &payload("Stop", "own"),
        false,
        &writer,
    )
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("monitor failed to end fake vendor child");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    drop(monitor);
    assert!(!status.success());
    let records = read_handoff_log(dir.path(), "advisor");
    let handoff = std::fs::read_to_string(dir.path().join(&records.last().unwrap().path)).unwrap();
    assert!(handoff.contains("automatic rotation context"));
    assert!(handoff.contains("Goal state unknown"));
}

// trace:STORY-2653 | ai:codex
#[test]
fn automatic_rotation_context_reports_goal_and_grant_process_without_environment_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");
    std::fs::write(&transcript, concat!(
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"functions.create_goal\",\"arguments\":\"ship the queue\"}}\n",
        "{\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"update_goal\",\"input\":{\"status\":\"active\"}}]}}\n"
    )).unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("20")
        .env(
            crate::gate::seat_authority::GRANT_ENV,
            "rotation-test-grant",
        )
        .env("ROTATION_PRIVATE_SECRET", "must-not-appear")
        .spawn()
        .unwrap();
    let (goal, rest) = rotation_context(
        &serde_json::json!({"transcript_path":transcript}),
        Some("rotation-test-grant"),
    );
    let context = goal + &rest;
    let _ = child.kill();
    let _ = child.wait();
    assert!(context.contains("ship the queue"), "{context}");
    assert!(context.contains("update_goal"), "{context}");
    assert!(
        context.contains(&format!("PID {}", child.id())),
        "{context}"
    );
    assert!(!context.contains("must-not-appear"));
    assert!(!context.contains("rotation-test-grant"));
}

// trace:STORY-4089 | ai:claude
#[test]
fn story_4089_one_invalid_byte_in_the_tail_leaves_the_goal_state_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("t.jsonl");
    let goal = b"{\"name\":\"create_goal\",\"arguments\":\"ship it\"}\n";
    std::fs::write(&t, goal).unwrap();
    let (found, _) = rotation_context(&serde_json::json!({"transcript_path": t}), None);
    assert!(found.contains("create_goal: \"ship it\""), "{found}");
    // After the record, and inside the partial first line a mid-file seek drops.
    let late = [&goal[..], b"\xff\n"].concat();
    let early = [&b"x".repeat(512 * 1024)[..], b"\xff\n", goal].concat();
    for body in [late, early] {
        std::fs::write(&t, body).unwrap();
        let (found, _) = rotation_context(&serde_json::json!({"transcript_path": t}), None);
        assert!(found.starts_with("Goal state unknown"), "{found}");
    }
}

// trace:STORY-4089 | ai:claude
#[test]
fn story_4089_the_assembled_handoff_fits_the_monitor_limit_at_the_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("t.jsonl");
    let goal = format!(
        r#"{{"name":"create_goal","arguments":"{}"}}"#,
        "é".repeat(1500)
    );
    std::fs::write(&t, format!("{goal}\n")).unwrap();
    let (goal, _) = rotation_context(&serde_json::json!({"transcript_path": t}), None);
    // Queued-job previews of four-byte characters, as the section renders them.
    let rest = (0..32)
        .map(|i| format!("- job-{i:02} (deputy d): {}\n", "🦀".repeat(120)))
        .collect::<String>();
    let base = ROTATION_CONTEXT_HEAD.len() + goal.len() + rest.len();
    for over in [0, 1, 2, 3, 777] {
        let content = format!("{}\n", "h".repeat(HANDOFF_READ_CAP + over - base - 1));
        let plain = format!("{content}{ROTATION_CONTEXT_HEAD}{goal}{rest}");
        assert_eq!(plain.len(), HANDOFF_READ_CAP + over);
        let fitted = fit_handoff(&content, &goal, &rest);
        assert!(fitted.len() <= HANDOFF_READ_CAP, "{over}: {}", fitted.len());
        let kept = format!("{content}{ROTATION_CONTEXT_HEAD}");
        assert!(fitted.starts_with(&kept) && fitted.ends_with(&rest));
        assert_eq!(over == 0, fitted == plain, "{over}");
        let path = dir.path().join("h.md");
        std::fs::write(&path, &fitted).unwrap();
        assert!(bounded_rotation_file(&path, HANDOFF_READ_CAP as u64).is_ok());
    }
    // Content alone at the limit: the final file still fits.
    let content = "h".repeat(HANDOFF_READ_CAP);
    assert_eq!(fit_handoff(&content, &goal, &rest), content);
}

// trace:STORY-4089 | ai:claude
#[test]
fn story_4089_the_stop_path_publishes_a_handoff_the_monitor_reads() {
    let (dir, g) = (tempfile::tempdir().unwrap(), "é".repeat(1500));
    let t = dir.path().join("t.jsonl");
    let goal = format!(r#"{{"name":"create_goal","arguments":"{g}"}}"#);
    // The goal record starts at the first byte of the 512 KiB tail.
    let pad = "x".repeat(512 * 1024 - goal.len() - 2);
    std::fs::write(&t, format!("{{}}\n{goal}\n{pad}\n")).unwrap();
    let mut writer = crate::seat_rotation::HandoffWriter::default();
    writer.handle = Some("claude-advisor-1".into());
    (writer.native_session_id, writer.generation) = (Some("own".into()), Some(1));
    let event =
        |e: &str| serde_json::json!({"session_id":"own","hook_event_name":e,"transcript_path":t});
    let turn = |e: &str, on| hook_turn(dir.path(), "advisor", &event(e).to_string(), on, &writer);
    turn("UserPromptSubmit", true).unwrap();
    let now = Utc::now();
    let stored = crate::seat_rotation::write_handoff_by(dir.path(), "advisor", "h", now, &writer);
    let stored = stored.unwrap().path;
    let grant = crate::gate::seat_authority::current_grant_id();
    let (goal, rest) = rotation_context(&event("Stop"), grant.as_deref());
    // Unicode context fills the stamped file to 20 bytes under the cut note.
    let text = std::fs::read_to_string(&stored).unwrap();
    let header = text.replace(" -->\nh\n", " -->\n");
    let fill = HANDOFF_READ_CAP - 20 - ROTATION_CONTEXT_HEAD.len() - rest.len() - header.len();
    let body = format!("{}{}", "🦀".repeat(fill / 4), "h".repeat(fill % 4));
    std::fs::write(&stored, format!("{header}{body}")).unwrap();
    assert!(goal.len() > 20, "the plain join must exceed the limit");
    turn("Stop", false).unwrap();
    let published = std::fs::read_to_string(&stored).unwrap();
    assert!(published.len() <= HANDOFF_READ_CAP, "{}", published.len());
    assert!(matched_handoff(&stored.to_string_lossy(), &now.to_rfc3339()).is_ok());
}

// trace:STORY-2653 | ai:codex
#[test]
fn rotation_evidence_refuses_fifo_symlinks_and_oversize_without_blocking() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("file");
    std::fs::write(&target, "data").unwrap();
    let link = dir.path().join("link");
    symlink(&target, &link).unwrap();
    assert!(bounded_rotation_file(&link, 100).is_err());
    assert!(bounded_rotation_file(&target, 3).is_err());
    let fifo = dir.path().join("fifo");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    // A delayed writer releases a regressed blocking open, so failure is
    // bounded and cannot wedge the test runner.
    let writer = std::thread::spawn(move || {
        use std::os::unix::fs::OpenOptionsExt;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo);
    });
    let started = std::time::Instant::now();
    let refused = bounded_rotation_file(&dir.path().join("fifo"), 100).is_err();
    let elapsed = started.elapsed();
    writer.join().unwrap();
    assert!(refused);
    assert!(
        elapsed < std::time::Duration::from_millis(250),
        "blocking FIFO open: {elapsed:?}"
    );
}

// trace:STORY-2662 | ai:codex
#[test]
fn compact_snapshot_does_not_request_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let writer = crate::seat_rotation::HandoffWriter {
        handle: Some("claude-advisor-08".into()),
        native_session_id: Some("s1".into()),
        generation: Some(1),
        final_: false,
        snapshot_owner: None,
        rotation_run: None,
    };
    crate::seat_rotation::write_handoff_kind(
        dir.path(),
        "advisor",
        "recover this session",
        at(5),
        &writer,
        "compact-snapshot",
    )
    .unwrap();
    let records = read_handoff_log(dir.path(), "advisor");
    assert_eq!(records[0].event, "compact-snapshot");
    assert!(fresh_handoff(&records, &run(Some("s1"))).is_none());
    assert_eq!(decide(Some("s1"), 600, &records), RotationDecision::Exit);
}

// trace:BUG-2639 | ai:codex
#[test]
fn bug_2639_rotation_fault_survives_exit_and_maintenance_until_relaunch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let handle = "claude-advisor-08";
    let mut run = RotationRun::bind(&root, handle).unwrap();
    run.bind_child(Some("fault-generation"), "aida").unwrap();
    run.block(&anyhow::anyhow!("allocation retry failed: test diagnostic"))
        .unwrap();
    let run_id = run.run_id.clone();
    drop(run);
    crate::relay_mail::outbox::settle_ended_runs(&root).unwrap();
    crate::agent_registry::maintain_allocation_records(&root).unwrap();
    let fault = crate::relay_mail::load_run(&root, &run_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::relay_mail::unresolved_fault(&fault),
        Some("allocation retry failed: test diagnostic")
    );
    assert!(crate::relay_mail::runs_dir(&root)
        .join(format!("{run_id}.json"))
        .exists());
    let findings = crate::relay_stall::scan(&root);
    assert_eq!(findings.len(), 1);
    assert!(findings[0].summary.contains("test diagnostic"));
    let blocked = crate::ps_integrate::collect_blocked_seat_items(&root);
    assert_eq!(blocked.len(), 1);
    assert!(blocked[0]
        .tool
        .as_deref()
        .unwrap()
        .contains("test diagnostic"));
    crate::agent_registry_root::agent_ls_in(&root, false, false, false).unwrap();
    let mut successor = RotationRun::bind(&root, handle).unwrap();
    assert!(crate::relay_mail::rotation_faults(&root).is_empty());
    crate::relay_mail::outbox::settle_ended_runs(&root).unwrap();
    let old = crate::relay_mail::load_run(&root, &run_id)
        .unwrap()
        .unwrap();
    assert!(old
        .terminal
        .unwrap()
        .detail
        .unwrap()
        .contains("test diagnostic"));
    successor.end(crate::relay_mail::TerminalReason::Exit);
}

// trace:BUG-2930 | ai:claude
#[test]
fn bug_2930_a_new_handle_settles_only_a_stopped_advisor_or_product_rotation() {
    use crate::relay_mail::{load_run, rotation_faults, settles_earlier_run, write_run};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let bind = |handle, role| RotationRun::bind_for_role(&root, handle, role);
    let stop = |handle, role| {
        let mut run = bind(handle, role).unwrap();
        run.block(&anyhow::anyhow!("{handle} diagnostic")).unwrap();
        run.run_id.clone()
    };
    let faults = || rotation_faults(&root).len();

    // A product run bound before the stop settles nothing; nor does an advisor.
    let _earlier = bind("claude-product-19", Some("product")).unwrap();
    let product = stop("claude-product-20", Some("product"));
    assert_eq!(faults(), 1, "an earlier bind must not settle the fault");
    let _advisor = bind("claude-advisor-01", Some("advisor")).unwrap();
    assert_eq!(faults(), 1, "an advisor must not settle a product fault");
    let _product = bind("claude-product-21", Some("product")).unwrap();
    assert_eq!(faults(), 0, "the next product run settles the fault");
    let old = load_run(&root, &product).unwrap().unwrap();
    let ended = old.terminal.clone().unwrap();
    assert_eq!(ended.detail.unwrap(), "claude-product-20 diagnostic");
    assert!(ended.resolved_at.is_some());

    stop("claude-implementer-01", Some("implementer"));
    let _implementer = bind("claude-implementer-02", Some("implementer")).unwrap();
    let _no_role = bind("solo-seat", None).unwrap();
    assert_eq!(faults(), 1, "another implementer's fault must stay");

    // Old faults of the seat that fill the record limit do not refuse its bind.
    let mut fault = old;
    fault.notices_settled = true;
    fault.terminal.as_mut().unwrap().resolved_at = None;
    for _ in 0..1024 {
        fault.run_id = uuid::Uuid::new_v4().to_string();
        write_run(&root, &fault).unwrap();
    }
    let refused = bind("claude-implementer-04", Some("implementer")).err();
    assert!(format!("{:#}", refused.unwrap()).contains("limit reached"));
    bind("claude-product-22", Some("product")).unwrap();

    for (new, earlier, settles) in [
        (("a", Some("implementer")), ("a", Some("product")), true),
        (("a", Some("dialog")), ("b", Some("advisor")), true),
        (("a", Some("reviewer")), ("b", Some("reviewer")), false),
        (("a", None), ("b", None), false),
        (("a", None), ("b", Some("product")), false),
        (("a", Some("product")), ("b", None), false),
    ] {
        assert_eq!(settles_earlier_run(new, earlier), settles, "{new:?}");
    }
}
