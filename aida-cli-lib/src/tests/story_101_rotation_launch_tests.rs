// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
//
// Command-level: `aida agent new --rotate`'s supervisor (`run_rotating_agent`)
// with a real `sh` child standing in for claude. Each generation appends its
// env to `generations.log`; a generation that writes a handoff does it the
// way `aida session handoff --write` does (a stamped file plus a log record
// on the seat the supervisor named in AIDA_ROTATION_SEAT).
use super::*;
use crate::agent_rotation::{RotationOutcome, RotationPolicy, Supervision};

/// Shell prelude every fake generation runs: log its env, and define
/// `handoff <body>`.
const PRELUDE: &str = r#"#!/bin/sh
case "$1" in --version) echo "2.0.0 (Claude Code)"; exit 0;; esac
sid=""
prev=""
for a in "$@"; do
  case "$prev" in --session-id|--resume) sid="$a";; esac
  prev="$a"
done
# codex: `resume <id>` as the first argument after the `-c` pairs.
codex_sid() { while [ "$1" = -c ]; do shift 2; done; [ "$1" = resume ] && echo "$2"; }
[ -n "$(codex_sid "$@")" ] && sid=$(codex_sid "$@")
echo "gen=$AIDA_ROTATION_GENERATION name=$AIDA_AGENT_NAME sid=$sid seat=${AIDA_ROTATION_SEAT:-} lease=${AIDA_SESSION_ID:-} cwd=$PWD handoff=${AIDA_ROTATION_HANDOFF:-} stamp=${AIDA_ROTATION_HANDOFF_STAMP:-} previous=${AIDA_ROTATION_PREVIOUS_SESSION:-} args=$*" >> "$AIDA_PROJECT_ROOT/generations.log"
handoff() {
  d="$AIDA_PROJECT_ROOT/.aida/handoff/$AIDA_ROTATION_SEAT"
  mkdir -p "$d"
  ts=$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)
  f="gen$AIDA_ROTATION_GENERATION.md"
  printf '<!-- seat handoff: seat=%s written=%s handle=%s -->\n%s\n' "$AIDA_ROTATION_SEAT" "$ts" "$AIDA_AGENT_NAME" "$1" > "$d/$f"
  printf '{"ts":"%s","seat":"%s","event":"handoff","path":".aida/handoff/%s/%s","handle":"%s","native_session_id":"%s"}\n' \
    "$ts" "$AIDA_ROTATION_SEAT" "$AIDA_ROTATION_SEAT" "$f" "$AIDA_AGENT_NAME" "$sid" >> "$d/log.jsonl"
}
"#;

struct Fixture {
    _tmp: tempfile::TempDir,
    project: std::path::PathBuf,
    binary: std::path::PathBuf,
}

/// A project and a fake claude whose body (after [`PRELUDE`]) is `body`.
fn fixture(body: &str) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let project = base.join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(project.join(".aida/config.toml"), "").unwrap();
    let binary = base.join("fake-claude");
    crate::test_exec::write_executable(&binary, &format!("{PRELUDE}{body}"));
    Fixture {
        _tmp: tmp,
        project,
        binary,
    }
}

fn claude_config(sid: Option<&str>) -> AgentLaunchConfig {
    let mut config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    config
        .default_args
        .extend(agent_seed_session_args("claude", sid));
    config
}

fn plan(project: &std::path::Path, role: Option<&str>, lease_id: Option<&str>) -> AgentLaunchPlan {
    AgentLaunchPlan {
        project_root: project.to_path_buf(),
        launch_cwd: project.to_path_buf(),
        role: role.map(str::to_string),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "claude-advisor-08".into(),
        lease_id: lease_id.map(str::to_string),
        native_session_id: None,
        resumed_from: None,
    }
}

/// No countdown, so a test spends no wall time between generations.
fn quick() -> RotationPolicy {
    RotationPolicy {
        countdown_secs: 0,
        ..RotationPolicy::default()
    }
}

/// Supervise `plan` under `policy`, calling `on_gap` between generations.
fn supervise(
    fx: &Fixture,
    plan: AgentLaunchPlan,
    policy: RotationPolicy,
    on_gap: &mut dyn FnMut(u64),
) -> RotationOutcome {
    supervise_as(fx, plan, policy, on_gap, false)
}

fn supervise_as(
    fx: &Fixture,
    mut plan: AgentLaunchPlan,
    policy: RotationPolicy,
    on_gap: &mut dyn FnMut(u64),
    contained: bool,
) -> RotationOutcome {
    // trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let sid = agent_native_session_id_for_new("claude");
    plan.native_session_id = sid.clone();
    let mut config = claude_config(sid.as_deref());
    config.contained = contained;
    run_rotating_agent(
        &fx.binary,
        &config,
        &plan,
        None,
        &["first prompt".to_string()],
        None,
        false,
        false,
        None,
        Supervision {
            policy,
            on_gap,
            tick: &mut || std::thread::sleep(std::time::Duration::from_secs(1)),
        },
        false,
        || {},
    )
    .unwrap()
}

fn generations(fx: &Fixture) -> Vec<String> {
    std::fs::read_to_string(fx.project.join("generations.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The `key=value` field of a generations.log line.
fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let tag = format!("{key}=");
    line.split(' ')
        .find_map(|kv| kv.strip_prefix(tag.as_str()))
        .unwrap_or_default()
}

fn handle_released(project: &std::path::Path) -> bool {
    let reservation = crate::agent_handle::load_reservation(project, "claude-advisor-08").unwrap();
    crate::relay_mail::run_holding(project, &reservation).is_none()
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-101.ac433c65 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-101.ac5c23ac | ai:claude
#[cfg(unix)]
#[test]
fn a_fresh_handoff_relaunches_the_same_handle_and_a_bare_fast_exit_stops() {
    let fx = fixture(
        r#"[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "gen 1 handoff"
exit 0
"#,
    );
    let outcome = supervise(&fx, plan(&fx.project, None, None), quick(), &mut |_| {});
    assert!(matches!(outcome, RotationOutcome::Exited(s) if s.success()));
    let lines = generations(&fx);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(field(&lines[0], "gen"), "1");
    assert_eq!(field(&lines[1], "gen"), "2");
    for line in &lines {
        assert_eq!(field(line, "name"), "claude-advisor-08", "{line}");
        // No --role: the supervisor's seat is the agent type, and it names it.
        assert_eq!(field(line, "seat"), "claude", "{line}");
    }
    let sid1 = field(&lines[0], "sid");
    assert!(!sid1.is_empty());
    assert_ne!(
        field(&lines[1], "sid"),
        sid1,
        "generation 2 is a new session"
    );
    assert_eq!(field(&lines[1], "previous"), sid1);
    assert_eq!(
        field(&lines[1], "handoff"),
        fx.project
            .join(".aida/handoff/claude/gen1.md")
            .display()
            .to_string()
    );
    assert!(!field(&lines[1], "stamp").is_empty());
    assert!(
        handle_released(&fx.project),
        "the run no longer holds the handle"
    );
}

/// Finding 1: a sibling session on the same seat writes a newer handoff
/// (and so the seat's latest.md) between generations. Generation 2 still
/// gets the file its supervisor matched, by path and stamp.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[cfg(unix)]
#[test]
fn generation_two_gets_the_matched_handoff_not_a_siblings_newer_one() {
    let fx = fixture(
        r#"[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "MINE: continue the rotation work"
exit 0
"#,
    );
    let project = fx.project.clone();
    let mut sibling_writes = |_next: u64| {
        crate::seat_rotation::write_handoff_by(
            &project,
            "claude",
            "SIBLING: another advisor's notes",
            chrono::Utc::now() + chrono::Duration::seconds(2),
            &crate::seat_rotation::HandoffWriter {
                handle: Some("claude-advisor-09".into()),
                ..Default::default()
            },
        )
        .unwrap();
    };
    supervise(
        &fx,
        plan(&fx.project, None, None),
        quick(),
        &mut sibling_writes,
    );
    let lines = generations(&fx);
    assert_eq!(lines.len(), 2, "{lines:?}");
    let latest =
        std::fs::read_to_string(fx.project.join(".aida/handoff/claude/latest.md")).unwrap();
    assert!(
        latest.contains("SIBLING"),
        "the seat's latest is the sibling's"
    );
    let loaded = crate::agent_rotation::matched_handoff(
        field(&lines[1], "handoff"),
        field(&lines[1], "stamp"),
    )
    .unwrap();
    assert!(loaded.contains("MINE"), "{loaded}");
    assert!(!loaded.contains("SIBLING"), "{loaded}");
    // A re-stamped (rewritten) file is not loaded in its place.
    std::fs::write(
        field(&lines[1], "handoff"),
        "<!-- seat handoff: seat=claude written=2030-01-01T00:00:00Z -->\nREWRITTEN\n",
    )
    .unwrap();
    let err = crate::agent_rotation::matched_handoff(
        field(&lines[1], "handoff"),
        field(&lines[1], "stamp"),
    )
    .unwrap_err();
    assert!(err.contains("instead of"), "{err}");
}

fn write_lease(project: &std::path::Path, id: &str, spec: &str) -> SessionLease {
    // trace:STORY-2325 | ai:codex — rotation observes its ownership record.
    assert!(crate::test_git::git_command()
        .args(["init", "-q", "-b", "main"])
        .arg(project)
        .status()
        .unwrap()
        .success());
    crate::ownership::dual::enable_for_test();
    std::fs::create_dir_all(leases_dir(project)).unwrap();
    let lease: SessionLease = serde_json::from_value(serde_json::json!({
        "id": id, "scope": spec, "slug": "rotation",
        "owner": "tester", "worktree_path": project, "branch": "story-rotation",
        "started_at": chrono::Utc::now().to_rfc3339(),
        "hostname": crate::coordination::hostname(), "role": "implementer"
    }))
    .unwrap();
    std::fs::write(lease_path(project, id), toml::to_string(&lease).unwrap()).unwrap();
    lease
}

fn load_lease(project: &std::path::Path, id: &str) -> Option<SessionLease> {
    list_leases(project).into_iter().find(|l| l.id == id)
}

/// Gate (a): the lease, its claim and the worktree are the same across a
/// relaunch, and the lease reads Live in the gap because the supervisor
/// stamped itself as its active process.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[cfg(unix)]
#[test]
fn lease_claim_and_worktree_survive_a_relaunch_and_the_lease_is_live_in_the_gap() {
    let fx = fixture(
        r#"[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "gen 1"
exit 0
"#,
    );
    let before = write_lease(
        &fx.project,
        "rot-lease-1",
        "00000000-0000-0000-0000-000000000101",
    );
    let project = fx.project.clone();
    let mut gap_states = Vec::new();
    let mut probe = |next: u64| {
        let lease = load_lease(&project, "rot-lease-1").expect("lease present in the gap");
        gap_states.push((
            next,
            lease.active_pid,
            crate::leases::lease_state_for(&lease, &[], chrono::Utc::now()),
        ));
    };
    let outcome = supervise(
        &fx,
        plan(&fx.project, None, Some("rot-lease-1")),
        quick(),
        &mut probe,
    );
    assert!(matches!(outcome, RotationOutcome::Exited(_)));
    assert_eq!(gap_states.len(), 1, "one gap");
    let (next, pid, state) = &gap_states[0];
    assert_eq!(*next, 2);
    assert_eq!(
        *pid,
        Some(std::process::id()),
        "the supervisor holds active_pid"
    );
    assert!(matches!(state, LeaseState::Live), "{state:?}");
    let lines = generations(&fx);
    assert_eq!(lines.len(), 2, "{lines:?}");
    for line in &lines {
        assert_eq!(field(line, "lease"), "rot-lease-1", "{line}");
        assert_eq!(
            field(line, "cwd"),
            fx.project.display().to_string(),
            "{line}"
        );
        assert_eq!(field(line, "seat"), "claude", "{line}");
    }
    let after = load_lease(&fx.project, "rot-lease-1").expect("the lease outlives the run");
    assert_eq!(after.id, before.id);
    assert_eq!(after.scope, before.scope, "the spec claim is unchanged");
    assert_eq!(after.worktree_path, before.worktree_path);
    assert_eq!(after.branch, before.branch);
}

/// Gate (b): three relaunches in the window is the limit; a real run stops
/// at the fourth generation's exit even though it wrote a fresh handoff.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[cfg(unix)]
#[test]
fn the_three_in_ten_minutes_limit_stops_a_real_run() {
    let fx = fixture(
        r#"handoff "gen $AIDA_ROTATION_GENERATION"
exit 0
"#,
    );
    let mut gaps = Vec::new();
    let outcome = supervise(&fx, plan(&fx.project, None, None), quick(), &mut |next| {
        gaps.push(next)
    });
    assert!(matches!(outcome, RotationOutcome::Exited(_)));
    assert_eq!(gaps, vec![2, 3, 4]);
    let lines = generations(&fx);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(field(&lines[3], "gen"), "4");
    assert!(handle_released(&fx.project));
}

/// Gate (c): SIGINT during the countdown stops the run (the launcher then
/// exits 130) and releases the lease instead of leaving it on a dead pid.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[cfg(unix)]
#[test]
fn sigint_during_the_countdown_stops_the_run_and_releases_the_lease() {
    // Generation 1 hands off, then a detached helper sends SIGINT to the
    // launcher (this test process) once the 10s countdown is running.
    let fx = fixture(
        r#"handoff "gen 1"
( sleep 1; kill -INT "$PPID" ) >/dev/null 2>&1 &
exit 0
"#,
    );
    write_lease(&fx.project, "rot-lease-c", "STORY-ROT-C");
    let mut gaps = 0;
    let started = std::time::Instant::now();
    let outcome = supervise(
        &fx,
        plan(&fx.project, None, Some("rot-lease-c")),
        RotationPolicy {
            countdown_secs: 10,
            ..RotationPolicy::default()
        },
        &mut |_| gaps += 1,
    );
    assert!(matches!(outcome, RotationOutcome::Cancelled), "{outcome:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(9),
        "the countdown stopped early"
    );
    assert_eq!(gaps, 0, "no relaunch began");
    assert_eq!(generations(&fx).len(), 1);
    assert!(
        load_lease(&fx.project, "rot-lease-c").is_none(),
        "the lease is released"
    );
    assert!(handle_released(&fx.project), "the relay run ended");
}

/// Gate (d): mail sent to the handle in the gap is accepted for the run and
/// reaches generation 2 exactly once; reading it twice writes one receipt.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[cfg(unix)]
#[test]
fn mail_sent_in_the_gap_reaches_generation_two_exactly_once() {
    let fx = fixture(
        r#"[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "gen 1"
if [ "$AIDA_ROTATION_GENERATION" = 2 ]; then
  n=$(grep -l GAP-MAIL-MARKER "$AIDA_PROJECT_ROOT"/.aida/mailbox/*.json 2>/dev/null | wc -l)
  echo "gap_mail=$n" >> "$AIDA_PROJECT_ROOT/generations.log"
fi
exit 0
"#,
    );
    let project = fx.project.clone();
    let store = project.join(".aida-store");
    let mut sent: Option<aida_core::mailbox::Message> = None;
    let mut send_in_gap = |_next: u64| {
        let directory =
            crate::mailbox_resolver::RecipientDirectory::load_for_send(&project, &store).unwrap();
        let resolved = directory.resolve_send("claude-advisor-08", false).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp_millis();
        let (deliveries, _) =
            crate::mailbox_resolver::delivery_sidecar(&resolved, &id, now, false).unwrap();
        let msg = aida_core::mailbox::Message {
            id: id.clone(),
            thread_id: id,
            from: "operator".into(),
            to: aida_core::mailbox::Recipient::Agent(resolved.address.clone()),
            timestamp: now,
            in_reply_to: None,
            body: "GAP-MAIL-MARKER".into(),
            subject: None,
            urgent: false,
            intent: aida_core::mailbox::Intent::Fyi,
            retracted: false,
            deleted: false,
            archived: false,
            from_source: aida_core::mailbox::SenderSource::Explicit,
            from_role: None,
            from_seat: None,
            from_session: None,
            from_vendor: None,
            relayed_from: None,
        };
        crate::mailbox_store::write_message_with_deliveries(&project, &msg, deliveries.as_ref())
            .unwrap();
        sent = Some(msg);
    };
    supervise(
        &fx,
        plan(&fx.project, None, None),
        quick(),
        &mut send_in_gap,
    );
    let sent = sent.expect("the gap ran");
    assert_eq!(
        sent.to,
        aida_core::mailbox::Recipient::Agent("claude-advisor-08".into()),
        "the run held the handle in the gap, so the mail is addressed to it"
    );
    let lines = generations(&fx);
    assert!(
        lines.iter().any(|l| l == "gap_mail=1"),
        "generation 2 saw the gap mail exactly once: {lines:?}"
    );
    let unread = |project: &std::path::Path| {
        let merged = crate::mailbox_store::read_local_messages(project).unwrap();
        let evidence = crate::mailbox_store::ReadEvidence::load(project).unwrap();
        crate::mailbox_store::unread_by_recipient(&merged, &evidence)
            .get("claude-advisor-08")
            .map(|u| u.count)
            .unwrap_or(0)
    };
    assert_eq!(
        unread(&fx.project),
        1,
        "one copy, unread until generation 2 reads it"
    );
    // Generation 2 reads it (and a second read changes nothing).
    for _ in 0..2 {
        crate::mailbox_store::record_seen(&fx.project, "claude-advisor-08", &[sent.id.as_str()])
            .unwrap();
    }
    assert_eq!(unread(&fx.project), 0);
    let receipts = crate::mailbox_store::read_receipts(&fx.project, "claude-advisor-08");
    assert_eq!(receipts.len(), 1, "one receipt: {receipts:?}");
}

/// Gate (e): the relaunched session sends its own hello, as generation 2,
/// on the handle's one advisor thread. The child's SessionStart hook runs
/// `aida mailbox hello --hook`; here the hello is sent from exactly the
/// identity generation 2's env carried.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[cfg(unix)]
#[test]
fn the_relaunched_session_sends_its_hello() {
    use crate::advisor_handshake::{send_hello, HelloContext, Rotation, SendOutcome};
    let fx = fixture(
        r#"echo "started gen=$AIDA_ROTATION_GENERATION at=$(date -u +%Y-%m-%dT%H:%M:%SZ)" >> "$AIDA_PROJECT_ROOT/starts.log"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "gen 1"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && sleep 1
exit 0
"#,
    );
    supervise(
        &fx,
        // No --role: a role launch mints a child seat grant from a parent
        // grant this test process does not hold; the hello's role is set below.
        plan(&fx.project, None, None),
        quick(),
        &mut |_| {},
    );
    let lines = generations(&fx);
    assert_eq!(lines.len(), 2, "{lines:?}");
    let starts: Vec<chrono::DateTime<chrono::Utc>> =
        std::fs::read_to_string(fx.project.join("starts.log"))
            .unwrap()
            .lines()
            .map(|l| {
                chrono::DateTime::parse_from_rfc3339(l.rsplit("at=").next().unwrap())
                    .unwrap()
                    .with_timezone(&chrono::Utc)
            })
            .collect();
    assert_eq!(starts.len(), 2);
    let home = crate::mailbox_store::mailbox_home(&fx.project);
    let store = fx.project.join(".aida-store");
    let ctx_for = |line: &str, started| HelloContext {
        handle: field(line, "name").to_string(),
        from_source: aida_core::mailbox::SenderSource::Explicit,
        role: "implementer".into(),
        spec: None,
        path: fx.project.clone(),
        rotation: field(line, "gen")
            .parse()
            .ok()
            .filter(|g| *g >= 2)
            .map(|generation| Rotation {
                generation,
                previous_native_session_id: Some(field(line, "previous").to_string())
                    .filter(|p| !p.is_empty()),
            }),
        session_started: Some(started),
    };
    let gen1 = send_hello(&home, &store, &ctx_for(&lines[0], starts[0]), starts[0]).unwrap();
    assert!(!matches!(gen1, SendOutcome::AlreadySent(_)));
    let gen2 = send_hello(&home, &store, &ctx_for(&lines[1], starts[1]), starts[1]).unwrap();
    let (SendOutcome::Sent(rec) | SendOutcome::Queued(rec)) = &gen2 else {
        panic!("generation 2 must say hello again: {gen2:?}");
    };
    let rotation = rec.rotation.as_ref().expect("the hello names the rotation");
    assert_eq!(rotation.generation, 2);
    assert_eq!(
        rotation.previous_native_session_id.as_deref(),
        Some(field(&lines[0], "sid"))
    );
    let hellos: Vec<_> = crate::mailbox_store::read_local_messages(&fx.project)
        .unwrap()
        .into_iter()
        .filter(crate::advisor_handshake::is_hello)
        .collect();
    assert_eq!(hellos.len(), 2);
    assert!(hellos
        .iter()
        .all(|m| m.thread_id == "aida-hello-claude-advisor-08"));
}

// trace:BUG-2467 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-233.ac958507 | ai:codex
#[test]
fn bug_2467_rotation_retains_explicit_delegation_in_every_generation() {
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&[
        "AIDA_USER",
        crate::gate::seat_authority::GRANT_ENV,
        "AIDA_CONTAINED",
    ]);
    env.set_key("AIDA_USER", "rotation-operator");
    env.unset_key("AIDA_CONTAINED");
    let fx = fixture(
        r#"
echo "$AIDA_SESSION_GRANT" >> "$AIDA_PROJECT_ROOT/grants.log"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "continue"
exit 0
"#,
    );
    let parent = crate::gate::seat_authority::test_support::mint_grant_for(
        &fx.project,
        "rotation-operator",
        "advisor",
        &["advisor", "reviewer", "implementer"],
    );
    env.set_key(crate::gate::seat_authority::GRANT_ENV, &parent);
    let sid = agent_native_session_id_for_new("claude");
    let mut launch_plan = plan(&fx.project, Some("advisor"), None);
    launch_plan.native_session_id = sid.clone();
    let mut config = claude_config(sid.as_deref());
    config.delegate_seats = vec!["reviewer".into()];
    let outcome = run_rotating_agent(
        &fx.binary,
        &config,
        &launch_plan,
        None,
        &[],
        None,
        false,
        false,
        None,
        Supervision {
            policy: quick(),
            on_gap: &mut |_| {},
            tick: &mut || panic!("unexpected relaunch wait"),
        },
        false,
        || {},
    )
    .unwrap();
    assert!(matches!(outcome, RotationOutcome::Exited(s) if s.success()));
    let log = std::fs::read_to_string(fx.project.join("grants.log")).unwrap();
    let ids: Vec<_> = log.lines().collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    for id in ids {
        let grant = crate::gate::seat_authority::read_grant(id).unwrap();
        assert_eq!(grant.delegable_seats, ["reviewer"]);
        assert_eq!(grant.parent_grant_id.as_deref(), Some(parent.as_str()));
    }
}

// trace:STORY-2653 | ai:codex
#[test]
fn launcher_ends_fake_vendor_at_stop_and_relaunches_despite_term_ignoring_goal() {
    let fx = fixture(
        r#"
if [ "$AIDA_ROTATION_GENERATION" = 1 ]; then
  d="$AIDA_PROJECT_ROOT/.aida/handoff/$AIDA_ROTATION_SEAT"
  mkdir -p "$d"
  notice=$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)
  sleep 0.02
  ts=$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)
  f=gen1.md
  printf '<!-- seat handoff: seat=%s written=%s -->\nactive goal: ship queue\n' "$AIDA_ROTATION_SEAT" "$ts" > "$d/$f"
  printf '{"ts":"%s","seat":"%s","event":"handoff","path":".aida/handoff/%s/%s","handle":"%s","native_session_id":"%s"}\n' "$ts" "$AIDA_ROTATION_SEAT" "$AIDA_ROTATION_SEAT" "$f" "$AIDA_AGENT_NAME" "$sid" >> "$d/log.jsonl"
  boundary=$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)
  printf '{"session":"%s","notice":"%s","boundary":"%s"}' "$sid" "$notice" "$boundary" > "$d/.rotation-$AIDA_AGENT_NAME-$AIDA_ROTATION_GENERATION.json"
  # Simulate a goal hook that refuses to let the vendor end its session.
  trap '' TERM
  for i in $(seq 1 100); do sleep 0.1; done
  exit 99
fi
exit 0
"#,
    );
    let before = std::time::Instant::now();
    let outcome = supervise(&fx, plan(&fx.project, None, None), quick(), &mut |_| {});
    assert!(matches!(outcome, RotationOutcome::Exited(s) if s.success()));
    assert!(before.elapsed() < std::time::Duration::from_secs(8));
    let lines = generations(&fx);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(field(&lines[0], "name"), field(&lines[1], "name"));
    let loaded = crate::agent_rotation::matched_handoff(
        field(&lines[1], "handoff"),
        field(&lines[1], "stamp"),
    )
    .unwrap();
    assert!(loaded.contains("active goal: ship queue"));
}

// trace:BUG-2996 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2996_a_launch_goes_by_one_reading_of_its_settings() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture(
        r#"
echo "quiet=${AIDA_QUIET:-}" >> "$AIDA_PROJECT_ROOT/quiet.log"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "continue"
exit 0
"#,
    );
    let agents_config = fx.project.join(".aida/agents.toml");
    std::fs::write(&agents_config, "").unwrap();
    // Changed as soon as the launch has read the file for the first time.
    let edited = agents_config.clone();
    let edit = move || {
        std::fs::write(edited, "[agents]\ninherit_env = [\"AIDA_QUIET\"]\n").unwrap();
    };
    crate::agent_config::AFTER_READING.set(Some((agents_config, Box::new(edit))));
    launch_foreground_rotation(&fx, None);
    assert!(crate::agent_config::AFTER_READING.take().is_none());
    // The relaunch reads the settings again.
    let quiet = std::fs::read_to_string(fx.project.join("quiet.log")).unwrap();
    assert_eq!(quiet, "quiet=\nquiet=1\n");
}

fn launch_foreground_rotation(fx: &Fixture, extra: Option<&str>) {
    use crate::gate::seat_authority::{test_support, GRANT_ENV};
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let base = fx._tmp.path().canonicalize().unwrap();
    std::fs::rename(&fx.binary, base.join("claude")).unwrap();
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&[
        "AIDA_USER",
        "AIDA_HOME",
        "AIDA_CONTAINED",
        "AIDA_QUIET",
        "PATH",
        GRANT_ENV,
    ]);
    env.set_key("PATH", format!("{}:/usr/bin:/bin", base.display()));
    env.set_key("AIDA_USER", "launch-operator");
    env.set_key("AIDA_HOME", base.join("home"));
    env.unset_key("AIDA_CONTAINED");
    env.set_key("AIDA_QUIET", "1");
    let grant =
        test_support::mint_grant_for(&fx.project, "launch-operator", "advisor", &["implementer"]);
    env.set_key(GRANT_ENV, &grant);

    let project = fx.project.to_str().unwrap();
    let argv = "aida agent new claude --role implementer --rotate --no-title --no-context \
                --no-prompt --cwd";
    let cli = crate::TEST_CLI
        .try_parse_from(argv.split(' ').chain([project]).chain(extra))
        .unwrap();
    let AgentArgs {
        inner: AgentCommand::New {
            command: Some(command),
            ..
        },
    } = cli.command.registered::<AgentArgs>()
    else {
        panic!("expected agent new");
    };
    dispatch_agent_new(&command, false).unwrap();
}

// trace:BUG-2653 | ai:codex
#[test]
fn bug_2653_rotation_retries_only_the_expired_parent_issuance_refusal() {
    use crate::gate::seat_authority::{self, test_support, GRANT_ENV};
    use chrono::{Duration, Utc};

    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let printed = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            printed.matches("removing bypass flags").count(),
            2,
            "{printed}"
        );
        return;
    }
    const KEEP: &str = "[agents]\ninherit_env = [\"AIDA_QUIET\"]\n";
    let _serial = crate::agent_rotation::supervisor_test_lock();
    // An invalid file changes nothing: the seat has valid settings already.
    // A child that cannot be started is no reason to wait for a grant.
    for (malformed_config, no_binary, unused, can_drop_bypass) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, true),
        (false, false, false, true),
    ] {
        let fx = fixture(
            r#"
echo "$AIDA_SESSION_GRANT" >> "$AIDA_PROJECT_ROOT/grants.log"
echo "quiet=${AIDA_QUIET:-}" >> "$AIDA_PROJECT_ROOT/quiet.log"
case "$*" in *bypassPermissions*) echo "$AIDA_ROTATION_GENERATION" >> "$AIDA_PROJECT_ROOT/bypass.log";; esac
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "continue"
exit 0
"#,
        );
        let subject = "rotation-operator";
        let mut env = crate::test_env::EnvVarsGuard::snapshot(&[
            "AIDA_USER",
            "AIDA_HOME",
            "AIDA_CONTAINED",
            "AIDA_QUIET",
            GRANT_ENV,
        ]);
        env.set_key("AIDA_USER", subject);
        env.set_key("AIDA_HOME", fx._tmp.path().join("home"));
        env.unset_key("AIDA_CONTAINED");
        env.set_key("AIDA_QUIET", "1");
        let old = test_support::mint_grant_for(&fx.project, subject, "advisor", &["implementer"]);
        env.set_key(GRANT_ENV, &old);

        let sid = agent_native_session_id_for_new("claude");
        let mut launch_plan = plan(&fx.project, Some("implementer"), None);
        launch_plan.native_session_id = sid.clone();
        let agents_config = fx.project.join(".aida/agents.toml");
        let mut config = claude_config(sid.as_deref());
        if can_drop_bypass {
            std::fs::write(&agents_config, "[agents]\nbypass = true\n").unwrap();
            config
                .default_args
                .extend(tool_bypass_flags(config.agent_type));
        }
        let mut gaps = Vec::new();
        let mut renewal = None;
        let mut ticks = 0;
        let outcome = run_rotating_agent(
            &fx.binary,
            &config,
            &launch_plan,
            None,
            &[],
            None,
            false,
            false,
            None,
            Supervision {
                policy: quick(),
                on_gap: &mut |next| {
                    gaps.push(next);
                    if no_binary {
                        std::fs::remove_file(&fx.binary).unwrap();
                        return;
                    }
                    test_support::rewrite_grant(&old, |g| {
                        let now = Utc::now();
                        g.issued_at = now - Duration::hours(2);
                        g.expires_at = now - Duration::hours(1);
                    });
                    if malformed_config {
                        std::fs::write(&agents_config, "[agents").unwrap();
                    }
                    if can_drop_bypass {
                        // Valid, but the child that would use it is refused.
                        std::fs::write(&agents_config, KEEP).unwrap();
                    }
                },
                tick: &mut || {
                    assert!(!no_binary, "unrelated error entered the hold");
                    ticks += 1;
                    assert!(ticks <= 5, "the hold did not adopt the renewed grant");
                    if renewal.is_none() {
                        assert_eq!(generations(&fx).len(), 1, "no child spawned while held");
                        // The child after the hold gets this setting, but not
                        // from a file with a wrong value in it.
                        let mut keep = KEEP.to_string();
                        if malformed_config {
                            keep.push_str("contained = \"yes\"\n");
                        }
                        if unused {
                            std::fs::remove_file(&agents_config).unwrap();
                            std::fs::create_dir(&agents_config).unwrap();
                        } else if !can_drop_bypass {
                            std::fs::write(&agents_config, keep).unwrap();
                        }
                        renewal = Some(test_support::mint_grant_for(
                            &fx.project,
                            subject,
                            "advisor",
                            &["implementer"],
                        ));
                    }
                },
            },
            can_drop_bypass,
            || {},
        );
        if can_drop_bypass {
            let log = std::fs::read_to_string(fx.project.join("bypass.log")).unwrap();
            assert_eq!(log, if unused { "1\n2\n" } else { "1\n" });
        }
        assert_eq!(gaps, [2]);
        let lines = generations(&fx);
        if no_binary {
            assert!(outcome.is_err());
            assert!(renewal.is_none());
            assert_eq!(lines.len(), 1);
        } else {
            assert!(matches!(outcome.unwrap(), RotationOutcome::Exited(s) if s.success()));
            assert_eq!(lines.len(), 2);
            assert_eq!(field(&lines[1], "gen"), "2");
            let quiet = std::fs::read_to_string(fx.project.join("quiet.log")).unwrap();
            let after_hold = if malformed_config || unused {
                "quiet="
            } else {
                "quiet=1"
            };
            assert_eq!(quiet.lines().collect::<Vec<_>>(), ["quiet=", after_hold]);
            let log = std::fs::read_to_string(fx.project.join("grants.log")).unwrap();
            let child = seat_authority::read_grant(log.lines().nth(1).unwrap()).unwrap();
            assert_eq!(child.parent_grant_id, Some(renewal.expect("the hold ran")));
        }
    }
}

/// Review F1: a typed child-grant refusal whose cause is NOT expiry (the
/// parent grant was revoked between generations) returns as the refusal on
/// the first issuance attempt; it never enters the relaunch gate. Mutation
/// guarded: replacing `ChildGrantRefused::is_parent_expired` with
/// `ChildGrantRefused::is_in` sends the revoked refusal into the gate, whose
/// one-second countdown calls `tick`, which panics here instead of letting
/// the retry loop spin forever.
// trace:BUG-2653 | ai:claude
#[test]
fn bug_2653_rotation_returns_a_revoked_parent_refusal_without_retry() {
    use crate::gate::seat_authority::{self, test_support, ChildGrantRefused, GRANT_ENV};
    use std::cell::Cell;

    let _serial = crate::agent_rotation::supervisor_test_lock();
    let fx = fixture(
        r#"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "continue"
exit 0
"#,
    );
    let subject = "rotation-operator";
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&[
        "AIDA_USER",
        "AIDA_HOME",
        "AIDA_CONTAINED",
        GRANT_ENV,
    ]);
    env.set_key("AIDA_USER", subject);
    env.set_key("AIDA_HOME", fx._tmp.path().join("home"));
    env.unset_key("AIDA_CONTAINED");
    let parent = test_support::mint_grant_for(&fx.project, subject, "advisor", &["implementer"]);
    env.set_key(GRANT_ENV, &parent);

    let sid = agent_native_session_id_for_new("claude");
    let mut launch_plan = plan(&fx.project, Some("implementer"), None);
    launch_plan.native_session_id = sid.clone();
    let revoked = Cell::new(false);
    let mut gaps = Vec::new();
    let mut ticks_before_revocation = 0;
    let outcome = run_rotating_agent(
        &fx.binary,
        &claude_config(sid.as_deref()),
        &launch_plan,
        None,
        &[],
        None,
        false,
        false,
        None,
        Supervision {
            // One countdown second: every pass through the relaunch gate
            // calls `tick` at least once, so a retry is observable.
            policy: RotationPolicy {
                countdown_secs: 1,
                ..RotationPolicy::default()
            },
            on_gap: &mut |next| {
                gaps.push(next);
                assert!(seat_authority::revoke_by_id(&parent).unwrap());
                revoked.set(true);
            },
            tick: &mut || {
                assert!(
                    !revoked.get(),
                    "a revoked-parent refusal entered the relaunch gate (retry)"
                );
                ticks_before_revocation += 1;
            },
        },
        false,
        || {},
    );
    assert_eq!(gaps, [2]);
    assert_eq!(
        ticks_before_revocation, 1,
        "only the gen-1 gap counted down"
    );
    let error = outcome.expect_err("the revoked parent refuses generation 2");
    assert!(ChildGrantRefused::is_in(&error), "{error:#}");
    assert!(!ChildGrantRefused::is_parent_expired(&error), "{error:#}");
    assert!(format!("{error:#}").contains("revoked"), "{error:#}");
    let lines = generations(&fx);
    assert_eq!(lines.len(), 1, "no child spawned after the refusal");
}

/// STORY-4458: between generations the relay's own root grant expires and
/// is put away in the archive, or simply deleted. Either way it is a missing
/// record: generation 2's child grant is refused once and the relay ends
/// with that refusal, as on main; it never enters the relaunch gate, whose
/// one-second countdown would call `tick`, which panics here. The live
/// expired control is `bug_2653_rotation_retries_only_the_expired_parent_issuance_refusal`.
// trace:STORY-4458 | ai:claude
#[test]
fn story_4458_rotation_ends_on_an_archived_expired_parent() {
    use crate::gate::seat_authority::{self, test_support, ChildGrantRefused, GRANT_ENV};
    use chrono::{Duration, Utc};
    use std::cell::Cell;

    let _serial = crate::agent_rotation::supervisor_test_lock();
    for archive in [true, false] {
        let fx = fixture(
            r#"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "continue"
exit 0
"#,
        );
        let subject = "rotation-operator";
        let mut env = crate::test_env::EnvVarsGuard::snapshot(&[
            "AIDA_USER",
            "AIDA_HOME",
            "AIDA_CONTAINED",
            GRANT_ENV,
        ]);
        env.set_key("AIDA_USER", subject);
        env.set_key("AIDA_HOME", fx._tmp.path().join("home"));
        env.unset_key("AIDA_CONTAINED");
        let parent =
            test_support::mint_grant_for(&fx.project, subject, "advisor", &["implementer"]);
        env.set_key(GRANT_ENV, &parent);

        let sid = agent_native_session_id_for_new("claude");
        let mut launch_plan = plan(&fx.project, Some("implementer"), None);
        launch_plan.native_session_id = sid.clone();
        let gone = Cell::new(false);
        let mut gaps = Vec::new();
        let mut ticks_before_gap = 0;
        let outcome = run_rotating_agent(
            &fx.binary,
            &claude_config(sid.as_deref()),
            &launch_plan,
            None,
            &[],
            None,
            false,
            false,
            None,
            Supervision {
                policy: RotationPolicy {
                    countdown_secs: 1,
                    ..RotationPolicy::default()
                },
                on_gap: &mut |next| {
                    gaps.push(next);
                    test_support::rewrite_grant(&parent, |g| {
                        let now = Utc::now();
                        g.issued_at = now - Duration::hours(2);
                        g.expires_at = now - Duration::hours(1);
                    });
                    let name = format!("{parent}.json");
                    let live = seat_authority::grant_dir().unwrap().join(&name);
                    if archive {
                        let away = seat_authority::grant_archive_dir()
                            .unwrap()
                            .join(&parent[..2]);
                        std::fs::create_dir_all(&away).unwrap();
                        std::fs::rename(live, away.join(name)).unwrap();
                    } else {
                        std::fs::remove_file(live).unwrap();
                    }
                    gone.set(true);
                },
                tick: &mut || {
                    assert!(
                        !gone.get(),
                        "a missing parent entered the relaunch gate (archive={archive})"
                    );
                    ticks_before_gap += 1;
                },
            },
            false,
            || {},
        );
        assert_eq!(gaps, [2], "archive={archive}");
        assert_eq!(ticks_before_gap, 1, "only the gen-1 gap counted down");
        let error = outcome.expect_err("the missing parent refuses generation 2");
        assert!(ChildGrantRefused::is_in(&error), "{error:#}");
        assert!(!ChildGrantRefused::is_parent_expired(&error), "{error:#}");
        assert_eq!(
            generations(&fx).len(),
            1,
            "no child spawned after the refusal"
        );
    }
}

#[test]
fn story_985_agent_launcher_effort_argv() {
    use aida_core::vendors::{profile, LaunchVendor};

    let fx = fixture("exit 99");
    let root = &fx.project;
    let home = root.to_str().unwrap();
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_HOME", home), ("CODEX_HOME", home)]);
    let plan = plan(root, None, None);
    #[rustfmt::skip]
    let cases = [
        (LaunchVendor::Claude, vec!["--effort", "low", "--effort=medium"], ["--effort", "high"]),
        (LaunchVendor::Agy, vec!["--effort=medium"], ["--effort", "high"]),
        (LaunchVendor::Codex, vec!["-c", "model_reasoning_effort='low'", "--config", "model_reasoning_effort = \"medium\"", "--effort", "low", "--effort=medium"], ["-c", "model_reasoning_effort=high"]),
    ];
    for (vendor, configured, explicit) in cases {
        let profile = profile(vendor);
        for settings in [&[][..], &configured] {
            let mut defaults = vec!["--verbose"];
            defaults.extend_from_slice(settings);
            defaults.extend(["--example", "keep"]);
            let name = profile.launch_name;
            let body = format!(
                "[agents]\nmcp = 'native'\n[agents.{name}]\ndefault_flags = {defaults:?}\n"
            );
            std::fs::write(root.join(".aida/agents.toml"), body).unwrap();
            for with_effort in [false, true] {
                let mut config = AgentLaunchConfig {
                    agent_type: profile.launch_name,
                    binary: profile.executable,
                    prompt_style: profile.interactive_prompt,
                    ..claude_config(None)
                };
                let separator = (vendor != LaunchVendor::Agy).then_some("--");
                let extra = separator.map(String::from).into_iter().collect();
                let flags = AgentDefaultFlagOptions::new(true, extra, None)
                    .with_effort(with_effort.then(|| "high".into()));
                apply_agent_default_flags(&mut config, root, flags, false).unwrap();
                let prompt = config.prompt_style.expand("fixture prompt".into());
                let (_, args) =
                    resolved_agent_program_and_args(&fx.binary, &config, &plan, &prompt, false)
                        .unwrap();
                let mut expected = defaults.clone();
                if with_effort {
                    expected.splice(1..1 + settings.len(), []);
                    expected.extend(explicit);
                }
                expected.extend(separator);
                expected.extend(prompt.iter().map(String::as_str));
                assert_eq!(args, expected);
                if vendor == LaunchVendor::Codex && with_effort {
                    let flags = &config.default_args[..config.default_args.len() - 1];
                    agent_codex_background::refuse_posture_overrides(flags).unwrap();
                    let args = agent_codex_background::exec_args(flags, &prompt);
                    #[rustfmt::skip]
                    assert_eq!(args, ["--verbose", "--example", "keep", "-c",
                        "model_reasoning_effort=high", "exec", "--json", "--", "fixture prompt"]);
                }
            }
        }
    }
}

#[test]
fn story_3801_long_attached_effort() {
    check_attached_effort("--config=model_reasoning_effort='low'");
}

#[test]
fn story_3801_short_attached_effort() {
    check_attached_effort("-cmodel_reasoning_effort=low");
}

#[test]
fn story_3801_short_equals_effort() {
    check_attached_effort("-c=model_reasoning_effort = 'low'");
}

fn check_attached_effort(setting: &str) {
    let command = AgentNewCommand::Codex {
        common: AgentNewOptions {
            effort: Some("high".into()),
            extra_flags: vec![setting.into(), "--".into()],
            ..Default::default()
        },
        spec_positional: None,
    };
    let conflict = crate::vendors::validate_agent_new_options(&command);

    let fx = fixture("exit 99");
    let home = fx.project.to_str().unwrap();
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_HOME", home), ("CODEX_HOME", home)]);
    let defaults = [setting, "-cmodel=keep", "--config=personality=none"];
    std::fs::write(
        fx.project.join(".aida/agents.toml"),
        format!("[agents]\nmcp = 'native'\n[agents.codex]\ndefault_flags = {defaults:?}\n"),
    )
    .unwrap();
    let profile = aida_core::vendors::profile(aida_core::vendors::LaunchVendor::Codex);
    let mut config = AgentLaunchConfig {
        agent_type: profile.launch_name,
        binary: profile.executable,
        prompt_style: profile.interactive_prompt,
        ..claude_config(None)
    };
    let flags = AgentDefaultFlagOptions::new(true, vec![], None).with_effort(Some("high".into()));
    apply_agent_default_flags(&mut config, &fx.project, flags, false).unwrap();
    let refused = conflict.is_err_and(|error| error.to_string().contains("give only one"));
    let expected = [
        "-cmodel=keep",
        "--config=personality=none",
        "-c",
        "model_reasoning_effort=high",
    ];
    assert!(
        config.default_args == expected && refused,
        "{setting}: argv={:?}, conflict refused={refused}",
        config.default_args
    );
}

#[test]
fn story_3801_effort_lookalikes_after_delimiter() {
    for positional in ["--effort=low", "--config=model_reasoning_effort=low"] {
        let command = AgentNewCommand::Codex {
            common: AgentNewOptions {
                effort: Some("high".into()),
                extra_flags: vec!["--".into(), positional.into()],
                ..Default::default()
            },
            spec_positional: None,
        };
        crate::vendors::validate_agent_new_options(&command).unwrap();
    }
}

#[test]
fn story_985_rotation_retains_effort() {
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let fx = fixture(
        r#"
printf '%s\n' "$@" >> "$AIDA_PROJECT_ROOT/argv.log"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "continue"
exit 0
"#,
    );
    let mut plan = plan(&fx.project, None, None);
    plan.native_session_id = agent_native_session_id_for_new("claude");
    let mut config = claude_config(plan.native_session_id.as_deref());
    let flags = AgentDefaultFlagOptions::new(false, vec![], None).with_effort(Some("high".into()));
    apply_agent_default_flags(&mut config, &fx.project, flags, false).unwrap();
    let supervision = Supervision {
        policy: quick(),
        on_gap: &mut |_| {},
        tick: &mut || panic!("unexpected wait"),
    };
    #[rustfmt::skip]
    let result = run_rotating_agent(
        &fx.binary, &config, &plan, None, &["first prompt".into()], None,
        false, false, None, supervision, false, || {},
    ).unwrap();
    assert!(matches!(result, RotationOutcome::Exited(status) if status.success()));
    let log = std::fs::read_to_string(fx.project.join("argv.log")).unwrap();
    let (first, second) = log.split_once("first prompt\n").unwrap();
    for generation in [first, second] {
        assert_eq!(generation.matches("--effort\nhigh\n").count(), 1, "{log}");
    }
    assert!(second.contains("You were relaunched"), "{log}");
}

/// AC8: the level picked at `aida agent new` (inserted into the launch args)
/// is in the relaunched generation's command too, once, beside a new session.
// trace:STORY-3801 | ai:claude
#[test]
fn story_3801_rotation_relaunch_keeps_the_picked_effort() {
    let fx = fixture("exit 0");
    let mut plan = plan(&fx.project, None, None);
    plan.native_session_id = agent_native_session_id_for_new("claude");
    let mut config = claude_config(plan.native_session_id.as_deref());
    config.default_args.push("--".into());
    let claude = crate::vendors::review_runner::review_vendor("claude").unwrap();
    claude.insert_effort_args(&mut config.default_args, "high");
    let prompt = ["go".to_string()];
    let command = |config: &AgentLaunchConfig, plan: &AgentLaunchPlan| {
        resolved_agent_program_and_args(&fx.binary, config, plan, &prompt, false)
            .unwrap()
            .1
    };
    let first = command(&config, &plan);
    let effort = |args: &[String]| {
        args.windows(2)
            .filter(|w| w == &["--effort", "high"])
            .count()
    };
    assert_eq!(effort(&first), 1, "{first:?}");
    // What `run_rotating_agent` does between generations.
    plan.native_session_id = agent_native_session_id_for_new("claude");
    reseed_session_args(
        "claude",
        &mut config.default_args,
        plan.native_session_id.as_deref(),
    );
    let next = command(&config, &plan);
    assert_eq!(effort(&next), 1, "{next:?}");
    assert_ne!(first, next, "the relaunch takes a new session id");
    let before_delimiter = |args: &[String]| {
        args.iter().position(|a| a == "--") > args.iter().position(|a| a == "--effort")
    };
    assert!(before_delimiter(&next), "{next:?}");
}

/// A generation changes the containment settings. The supervisor names the
/// change before the relaunch, and only then; the next child is launched as
/// before.
// trace:BUG-2996 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2996_a_relaunch_names_changed_containment_settings() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let printed = [output.stdout, output.stderr].concat();
        let printed = String::from_utf8(printed).unwrap();
        let notices: Vec<_> = printed
            .lines()
            .filter(|l| l.contains("containment: "))
            .collect();
        let [changed, invalid, broken] = notices[..] else {
            panic!("{printed}");
        };
        // The whole line, so nothing of the launch command is in it.
        assert_eq!(
            changed,
            "containment: the settings changed since this seat started (contained: false -> \
             true, contained for role advisor: true -> false, bypass: false -> true). The seat \
             keeps the old ones. To use the new ones, exit it and start it again the \
             way you started it."
        );
        assert!(invalid.contains("must be a boolean"), "{invalid}");
        assert!(broken.contains("keeps the ones it has"), "{broken}");
        assert!(
            printed.contains("parsing agent defaults config"),
            "{printed}"
        );
        // The prompt that `supervise` passes on.
        assert!(!changed.contains("first prompt") && !invalid.contains("first prompt"));
        assert!(!printed.contains("note: ignoring"), "{printed}");
        return;
    }
    // Generation 2 starts after a relaunch without a change. The project's
    // `false` is ignored, which must not be said again at every relaunch.
    let fx = fixture(
        r#"flags=""
for a in "$@"; do case "$a" in --*) flags="$flags $a";; esac; done
echo "contained=${AIDA_CONTAINED:-}$flags" >> "$AIDA_PROJECT_ROOT/posture.log"
mkdir -p "$HOME/.aida"
role='[agents.roles.advisor]\ncontained'
case "$AIDA_ROTATION_GENERATION" in
  1) handoff "no change";;
  2) printf "[agents]\ncontained = true\nbypass = true\n$role = false\n" > "$HOME/.aida/agents.toml"; handoff "changed";;
  3) printf "$role = \"no\"\n" > "$HOME/.aida/agents.toml"; handoff "invalid";;
  4) printf "[agents" > "$HOME/.aida/agents.toml"; handoff "broken";;
esac
exit 0
"#,
    );
    let project_file = "[agents.roles.advisor]\ncontained = false\n";
    std::fs::write(fx.project.join(".aida/agents.toml"), project_file).unwrap();
    // A launch with a role needs a parent grant.
    use crate::gate::seat_authority::{test_support::mint_grant_for, GRANT_ENV};
    let keys = ["AIDA_USER", GRANT_ENV, "AIDA_CONTAINED"];
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&keys);
    env.set_key("AIDA_USER", "rotation-operator");
    let parent = mint_grant_for(&fx.project, "rotation-operator", "advisor", &["advisor"]);
    env.set_key(GRANT_ENV, &parent);
    let plan = plan(&fx.project, Some("advisor"), None);
    let policy = RotationPolicy {
        max_relaunches: 4,
        ..quick()
    };
    supervise(&fx, plan, policy, &mut |_| {});
    let posture = std::fs::read_to_string(fx.project.join("posture.log")).unwrap();
    let posture: Vec<_> = posture.lines().collect();
    // Not even a file that is no TOML ends the seat.
    assert_eq!(posture.len(), 5);
    assert!(
        posture.iter().all(|line| *line == posture[0]),
        "{posture:?}"
    );
}

#[test]
fn bug_2996_round1_malformed_flags_keep_the_running_bypass() {
    let fx = fixture("");
    let path = fx.project.join(".aida/agents.toml");
    let mut running = claude_config(None);
    running.default_args = tool_bypass_flags(running.agent_type);
    for malformed in ["'invalid'", "[true]"] {
        let mut settings = crate::rotation_settings::SeatSettings::new(&fx.project, None, true);
        let body = format!("[agents.claude]\ndefault_flags = {malformed}");
        std::fs::write(&path, body).unwrap();
        assert!(settings.refresh(&running, true).is_none(), "{malformed}");
    }
}

// trace:BUG-2996 | ai:codex
#[test]
fn bug_2996_round2_keeps_the_running_bypass() {
    use crate::agent_config::load_agent_default_flags;
    use crate::rotation_settings::SeatSettings;

    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let printed = String::from_utf8(output.stderr).unwrap();
        assert!(
            !printed.contains("containment: removing bypass flags"),
            "{printed}"
        );
        let refusals = "containment: the seat keeps its arguments: ";
        assert_eq!(printed.matches(refusals).count(), 2, "{printed}");
        assert!(printed.contains("without the bypass flags another bypass would remain"));
        assert!(printed
            .contains("refusing to launch interactive Claude with --permission-mode dontAsk"));
        return;
    }
    let fx = fixture("");
    let home = fx._tmp.path().join("home");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&["AIDA_HOME", "HOME"]);
    env.set_key("AIDA_HOME", &home);
    env.set_key("HOME", &home);
    let user = home.join(".aida/agents.toml");
    let mut running = claude_config(None);
    running.default_args = tool_bypass_flags(running.agent_type);

    const ROLE: &str = "[agents.roles.advisor]\ncontained = false\n";
    const GLOBAL: &str = "[agents]\nbypass = true\n";
    const TOOL: &str = "[agents.claude]\ndefault_flags = ['--dangerously-skip-permissions']\n";
    const OVERRIDE: &str =
        "[agents]\nbypass = true\n[agents.claude]\ndefault_flags = ['--verbose']\n";
    for (case, initial, next, role) in [
        ("role retained", ROLE, ROLE, Some("advisor")),
        ("global retained", GLOBAL, GLOBAL, None),
        ("global replaces tool", TOOL, OVERRIDE, None),
    ] {
        std::fs::write(&user, initial).unwrap();
        let mut seat = SeatSettings::new(&fx.project, role, true);
        seat.child_started(None);
        std::fs::write(&user, next).unwrap();
        assert!(seat.refresh(&running, true).is_none(), "{case}");
    }

    for value in ["bypassPermissions", "dontAsk"] {
        running.default_args = ["--permission-mode", "--dangerously-skip-permissions", value]
            .map(String::from)
            .to_vec();
        std::fs::write(&user, TOOL).unwrap();
        let mut seat = SeatSettings::new(&fx.project, None, true);
        seat.child_started(None);
        std::fs::write(&user, "").unwrap();
        assert!(seat.refresh(&running, true).is_none(), "{value}");
        assert!(
            load_agent_default_flags(&fx.project, running.agent_type)
                .unwrap()
                .is_empty(),
            "{value}"
        );
    }
    std::fs::write(&user, TOOL).unwrap();
    let mut seat = SeatSettings::new(&fx.project, None, true);
    seat.child_started(None);
    std::fs::write(&user, "[agents").unwrap();
    assert!(seat.refresh(&running, true).is_none(), "invalid TOML");
    assert_eq!(
        load_agent_default_flags(&fx.project, running.agent_type).unwrap(),
        ["--dangerously-skip-permissions"]
    );
}

#[test]
fn bug_2996_round1_extra_argument_completes_an_explicit_bypass() {
    let options = AgentDefaultFlagOptions::new(true, vec!["bypassPermissions".into()], None);
    assert!(!options.can_drop_bypass(false));
}

#[test]
fn bug_2996_round1_foreground_rotation_distinguishes_role_and_explicit_bypass() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for extra in [None, Some("--extra-flag=--dangerously-skip-permissions")] {
        let fx = fixture(
            r#"printf '%s\n' "$@" | sed -n '/bypassPermissions\|dangerously-skip-permissions/p' >> "$AIDA_PROJECT_ROOT/bypass.log"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && rm "$AIDA_PROJECT_ROOT/../home/.aida/agents.toml" && handoff "continue"
exit 0
"#,
        );
        let home = fx._tmp.path().join("home/.aida");
        std::fs::create_dir_all(&home).unwrap();
        let role = "[agents.roles.implementer]\ncontained = false";
        std::fs::write(home.join("agents.toml"), role).unwrap();
        std::fs::write(home.join("config.toml"), "[agents]\nconfirm_bypass=false").unwrap();
        crate::test_git::commit_fixture(&fx.project);
        launch_foreground_rotation(&fx, extra);
        assert_eq!(generations(&fx).len(), 2);
        let log = std::fs::read_to_string(fx.project.join("bypass.log")).unwrap();
        let expected = if extra.is_some() { (2, 2) } else { (1, 0) };
        let role = log.matches("bypassPermissions").count();
        let explicit = log.matches("--dangerously-skip-permissions").count();
        assert_eq!((role, explicit), expected, "{log}");
    }
}

/// Each generation is recorded with the containment it was launched with, which
/// is what `aida agent ls` shows.
// trace:BUG-2996 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2996_each_generation_records_its_containment() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for contained in [true, false] {
        let fx = fixture("[ \"$AIDA_ROTATION_GENERATION\" -le 2 ] && handoff \"again\"\nexit 0\n");
        let plan = plan(&fx.project, None, None);
        let name = plan.name.clone();
        let mut recorded = Vec::new();
        let mut on_gap = |_| {
            let census = crate::agent_rotation::rotation_census(&fx.project);
            recorded.push(census[&name].containment.clone().unwrap());
        };
        supervise_as(&fx, plan, quick(), &mut on_gap, contained);
        assert_eq!(recorded, [if contained { "aida" } else { "none" }; 2]);
    }

    let mut env = crate::test_env::EnvVarsGuard::snapshot(&["AIDA_OS_WRAP"]);
    let cwd = std::path::Path::new("/");
    let by = |agent_type: &'static str, args: &str| {
        let mut config = claude_config(None);
        config.agent_type = agent_type;
        config.default_args = args.split(' ').map(str::to_string).collect();
        generation_containment(&config, cwd)
    };
    env.set_key("AIDA_OS_WRAP", "0");
    assert_eq!(by("claude", "--permission-mode bypassPermissions"), "none");
    let native = "--sandbox workspace-write --ask-for-approval never";
    let joined = "--sandbox=workspace-write --ask-for-approval=never";
    assert_eq!([by("codex", native), by("codex", joined)], ["native"; 2]);
    // The wrapper is only for Claude.
    env.set_key("AIDA_OS_WRAP", "1");
    assert_eq!(by("claude", "--permission-mode bypassPermissions"), "aida");
    assert_eq!(by("codex", "--sandbox read-only"), "none");
}

// trace:BUG-2996 | ai:codex
#[test]
fn bug_2996_rotation_only_removes_configured_bypass() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let printed = String::from_utf8(output.stderr).unwrap();
        let refusal = "containment: the seat keeps its arguments: a bypass spelling after -- is a positional argument";
        assert_eq!(printed.matches(refusal).count(), 1, "{printed}");
        assert_eq!(
            printed.matches("removing bypass flags").count(),
            5,
            "{printed}"
        );
        assert_eq!(
            printed
                .matches("contained: false -> true, bypass: true -> false). The seat keeps")
                .count(),
            1,
            "{printed}"
        );
        return;
    }
    const BYPASS: &str = "[agents]\nbypass = true\n";
    const ROLE: &str = "[agents.roles.advisor]\ncontained = false\n";
    const FLAGS: &str =
        "[agents.claude]\ndefault_flags = ['--permission-mode=bypassPermissions']\n";
    let _serial = crate::agent_rotation::supervisor_test_lock();
    const CONTAINED: &str = "[agents]\ncontained = true\n";
    for (initial, next, launch, drops) in [
        (
            BYPASS,
            "[agents.claude]\ndefault_flags = ['--verbose']\n",
            "defaults",
            true,
        ),
        (
            "[agents.claude]\ndefault_flags = ['--permission-mode', 'bypassPermissions']\n",
            "",
            "defaults",
            true,
        ),
        (FLAGS, "", "defaults", true),
        (
            "[agents.claude]\ndefault_flags = ['--dangerously-skip-permissions']\n",
            "",
            "defaults",
            true,
        ),
        (
            "[agents]\ninherit_env = ['AIDA_QUIET']\n[agents.claude]\ndefault_flags = ['--', '--dangerously-skip-permissions']\n",
            "",
            "defaults",
            false,
        ),
        (ROLE, "", "role", true),
        (ROLE, "", "role and flags", false),
        (BYPASS, "", "lane", false),
        (BYPASS, "", "permission mode", false),
        (BYPASS, "", "extra flag", false),
        (BYPASS, "", "declined", false),
        (BYPASS, CONTAINED, "defaults", false),
    ] {
        let role = initial == ROLE;
        let mode = launch == "permission mode";
        let decline = launch == "declined";
        let fx = fixture(
            r#"
printf '%s\n' "$@" > "$AIDA_PROJECT_ROOT/argv-$AIDA_ROTATION_GENERATION"
echo "quiet=${AIDA_QUIET-}" >> "$AIDA_PROJECT_ROOT/quiet.log"
case "$AIDA_ROTATION_GENERATION" in
    1) [ ! -f "$AIDA_PROJECT_ROOT/next.toml" ] || cp "$AIDA_PROJECT_ROOT/next.toml" "$HOME/.aida/agents.toml"
       handoff "continue";;
    2) printf '[agents]\nbypass = true\n' > "$HOME/.aida/agents.toml"; handoff "again";;
esac
exit 0
"#,
        );
        let home = fx._tmp.path().join("home");
        std::fs::create_dir_all(home.join(".aida")).unwrap();
        let user = home.join(".aida/agents.toml");
        std::fs::write(&user, initial).unwrap();
        if next != CONTAINED {
            std::fs::write(fx.project.join("next.toml"), next).unwrap();
        }
        if launch == "role and flags" {
            std::fs::write(fx.project.join(".aida/agents.toml"), FLAGS).unwrap();
        }
        use crate::gate::seat_authority::{test_support::mint_grant_for, GRANT_ENV};
        let mut env = crate::test_env::EnvVarsGuard::snapshot(&[
            "AIDA_HOME",
            "HOME",
            "AIDA_CONTAINED",
            "AIDA_QUIET",
            "AIDA_USER",
            GRANT_ENV,
        ]);
        env.set_key("AIDA_QUIET", "1");
        env.set_key("AIDA_HOME", &home);
        env.set_key("HOME", &home);
        env.unset_key("AIDA_CONTAINED");
        env.set_key("AIDA_USER", "rotation-operator");
        if role {
            env.set_key(
                GRANT_ENV,
                mint_grant_for(&fx.project, "rotation-operator", "advisor", &["advisor"]),
            );
        }
        let mut plan = plan(&fx.project, role.then_some("advisor"), None);
        plan.current_spec = (launch == "lane").then(|| "BUG-2996".into());
        plan.native_session_id = agent_native_session_id_for_new("claude");
        let mut config = claude_config(None);
        if mode || role {
            config.default_args = tool_bypass_flags(config.agent_type);
        }
        let passthrough = if launch == "extra flag" {
            vec!["--dangerously-skip-permissions".into()]
        } else {
            vec![]
        };
        let options = AgentDefaultFlagOptions::new(true, passthrough, Some("opus".into()))
            .with_effort(Some("high".into()))
            .role_bypassing(role);
        let can_drop = options.can_drop_bypass(mode || role);
        apply_agent_default_flags(&mut config, &fx.project, options, mode || role).unwrap();
        if decline {
            gate_agent_bypass(
                &fx.project,
                config.agent_type,
                &mut config.default_args,
                false,
                false,
            )
            .unwrap();
        }
        reseed_session_args(
            config.agent_type,
            &mut config.default_args,
            plan.native_session_id.as_deref(),
        );
        let supervision = Supervision {
            policy: quick(),
            on_gap: &mut |generation| {
                if next == CONTAINED && generation == 2 {
                    std::fs::write(&user, next).unwrap();
                }
            },
            tick: &mut || panic!("unexpected hold"),
        };
        #[rustfmt::skip]
        let outcome = run_rotating_agent(&fx.binary, &config, &plan, None, &["first".into()], None, false, false, None, supervision, can_drop, || {}).unwrap();
        assert!(matches!(outcome, RotationOutcome::Exited(s) if s.success()));
        let argv = |generation| {
            let log =
                std::fs::read_to_string(fx.project.join(format!("argv-{generation}"))).unwrap();
            let mut args: Vec<_> = log.lines().map(str::to_owned).collect();
            args.pop(); // First prompt or relaunch prompt.
            reseed_session_args(config.agent_type, &mut args, None);
            args
        };
        let mut expected = argv(1);
        assert_eq!(
            bypass_confirm::args_have_bypass(&expected),
            !decline,
            "{initial}"
        );
        if drops {
            bypass_confirm::strip_bypass_flags(&mut expected);
        }
        assert_eq!(argv(2), expected, "{initial} -> {next}");
        if initial.contains("inherit_env") {
            let quiet = std::fs::read_to_string(fx.project.join("quiet.log")).unwrap();
            assert!(quiet.starts_with("quiet=1\nquiet=\n"), "{quiet}");
        }
        assert_eq!(argv(3), expected, "{initial} -> {next} -> {BYPASS}");
    }
}

// STORY-HOME-1158 slice 3: generation 1 of a plan with `resumed_from`
// resumes `native_session_id`; every later generation starts fresh.
// trace:STORY-HOME-1158 | ai:claude
use crate::agent_restore_proof::tests::{store, talking};
const RESUMED: &str = "11111111-1111-4111-8111-111111111111";
const GEN1_HANDOFF: &str = "[ \"$AIDA_ROTATION_GENERATION\" = 1 ] && handoff x\nexit 0\n";

/// `assert_eq!` that counts a failure in `$failed` and lets the next case
/// run, so that each case shows its own red.
macro_rules! case_eq {
    ($failed:ident, $($args:tt)*) => {
        let unwind = std::panic::AssertUnwindSafe(|| assert_eq!($($args)*));
        $failed += usize::from(std::panic::catch_unwind(unwind).is_err());
    };
}

#[rustfmt::skip]
fn resume(
    fx: &Fixture,
    vendor: &'static str,
    defaults: &[&str],
    plan: AgentLaunchPlan,
) -> Result<RotationOutcome> {
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let mut config = claude_config(None);
    (config.agent_type, config.binary) = (vendor, vendor);
    config.default_args = defaults.iter().map(|a| a.to_string()).collect();
    let (on_gap, tick) = (&mut |_| {}, &mut || panic!("no relaunch wait"));
    let supervision = Supervision { policy: quick(), on_gap, tick };
    run_rotating_agent(
        &fx.binary, &config, &plan, None, &["first prompt".into()], None,
        false, false, None, supervision, false, || {},
    )
}

/// A plan restoring the crashed row `row-1` of conversation [`RESUMED`].
fn resuming(fx: &Fixture) -> AgentLaunchPlan {
    let mut row = talking("row-1", 99_999_901, "claude-advisor-08", "advisor", -60);
    (row.native_session_id, row.role) = (Some(RESUMED.into()), None);
    // A day old: the test row's pid namespace is not this machine's, so the
    // handle check cannot verify its process and falls back to the heartbeat.
    row.last_active_at -= chrono::Duration::days(1);
    store(&fx.project, &[row], &[]);
    let mut plan = plan(&fx.project, None, None);
    (plan.native_session_id, plan.resumed_from) = (Some(RESUMED.into()), Some("row-1".into()));
    plan
}

/// A generation's arguments, without the environment that codex's
/// finalizer puts first as `-c` pairs.
fn args(line: &str) -> &str {
    let mut args = line.split_once(" args=").map_or("", |(_, args)| args);
    while let Some(rest) = args.strip_prefix("-c shell_environment_policy.set.") {
        args = rest.split_once(' ').map_or("", |(_, rest)| rest);
    }
    args
}

#[cfg(unix)]
#[test]
fn story_1158_generation_one_resumes_and_generation_two_starts_fresh() {
    let claude = ["--session-id", RESUMED, "--effort", "high"];
    let codex = ["--effort", "high", "--no-daemon"];
    let mut failed = 0;
    for (vendor, defaults, first, second) in [
        (
            "claude",
            &claude[..],
            format!("--resume {RESUMED} --effort high"),
            "--effort high --session-id FRESH",
        ),
        (
            "codex",
            &codex[..],
            format!("resume {RESUMED} --no-daemon --effort high"),
            "--effort high --no-daemon",
        ),
    ] {
        let fx = fixture(GEN1_HANDOFF);
        let plan = resuming(&fx);
        let mut row = agent_registry::load_entries(&fx.project).remove(0).1;
        row.agent_type = vendor.into(); // the restored row is of the launched vendor
        store(&fx.project, &[row], &[]);
        resume(&fx, vendor, defaults, plan).unwrap();
        let lines = generations(&fx);
        let relaunch = relaunch_prompt_args(&claude_config(None), vendor).join(" ");
        let second = format!(
            "{} {relaunch}",
            second.replace("FRESH", field(&lines[1], "sid"))
        );
        case_eq! { failed, args(&lines[0]), format!("{first} first prompt"), "{vendor}" }
        case_eq! { failed, (lines.len(), args(&lines[1])), (2, second.as_str()), "{vendor}" }
    }
    assert_eq!(failed, 0, "failed cases");
}

#[cfg(unix)]
#[test]
fn story_1158_only_a_fresh_handoff_of_the_resumed_conversation_relaunches() {
    let early = fixture("exit 0\n");
    let dir = early.project.join(".aida/handoff/claude");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("gen0.md"), "<!-- seat handoff -->\nx\n").unwrap();
    let ts = (chrono::Utc::now() - chrono::Duration::seconds(5)).to_rfc3339();
    let path = ".aida/handoff/claude/gen0.md";
    let record = serde_json::json!({"ts": ts, "seat": "claude", "event": "handoff", "path": path,
        "handle": "claude-advisor-08", "native_session_id": RESUMED});
    std::fs::write(dir.join("log.jsonl"), format!("{record}\n")).unwrap();
    let other =
        fixture("[ \"$AIDA_ROTATION_GENERATION\" = 1 ] && sid=other && handoff x\nexit 0\n");
    let crash = fixture("exit 3\n");
    let mut failed = 0;
    for (fx, case) in [
        (&early, "before the spawn"),
        (&other, "another conversation"),
        (&crash, "crash"),
    ] {
        let outcome = resume(fx, "claude", &[], resuming(fx)).unwrap();
        case_eq! { failed, generations(fx).len(), 1, "{case}: {:?}", generations(fx) }
        let code = match outcome {
            RotationOutcome::Exited(status) => status.code(),
            _ => None,
        };
        let want = (Some(if case == "crash" { 3 } else { 0 }), true);
        case_eq! { failed, (code, handle_released(&fx.project)), want, "{case}" }
    }
    assert_eq!(failed, 0, "failed cases");
    let fx = fixture(GEN1_HANDOFF);
    resume(&fx, "claude", &[], resuming(&fx)).unwrap();
    let mut rows: Vec<_> = agent_registry::load_entries(&fx.project)
        .into_iter()
        .map(|(_, e)| e)
        .collect();
    rows.sort_by_key(|e| e.started_at);
    let lines = generations(&fx);
    let fresh = field(&lines[1], "sid");
    let row = |e: &agent_registry::AgentRegistryEntry| {
        (e.resumed_from.clone(), e.native_session_id.clone())
    };
    let want = [
        (None, Some(RESUMED.into())),
        (Some("row-1".into()), Some(RESUMED.into())),
        (None, Some(fresh.to_string())),
    ];
    assert_eq!(rows.iter().map(row).collect::<Vec<_>>(), want, "the rows");
    assert_eq!(
        (fresh != RESUMED, field(&lines[1], "previous")),
        (true, RESUMED)
    );
}

#[cfg(unix)]
#[test]
fn story_1158_an_unsupported_vendor_or_a_missing_id_is_refused_before_anything_is_written() {
    for (vendor, id, words) in [
        ("antigravity", Some(RESUMED), "cannot be resumed"),
        ("claude", None, "no conversation id"),
    ] {
        let fx = fixture("exit 0\n");
        let mut plan = resuming(&fx);
        plan.native_session_id = id.map(str::to_string);
        let before = [listing(&fx, ".aida"), listing(&fx, ".aida/agents")];
        let refused = resume(&fx, vendor, &[], plan)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains(words) && generations(&fx).is_empty(),
            "{vendor}: {refused}"
        );
        let after = [listing(&fx, ".aida"), listing(&fx, ".aida/agents")];
        assert_eq!(after, before, "{vendor}: nothing is written");
    }
}

fn listing(fx: &Fixture, dir: &str) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(fx.project.join(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    names
}

#[test]
#[rustfmt::skip]
fn story_1158_proof_two_reads_the_rows_after_the_bind_and_releases_the_run() {
    let (fx, alive) = (fixture("exit 0\n"), aida_core::proc_identity::Verdict::Alive);
    let plan = resuming(&fx);
    let (project, live) = (fx.project.clone(), talking("r2", 99_999_902, "claude-advisor-08", "advisor", 0));
    let hook = move || store(&project, &[live], &[(99_999_902, alive)]);
    super::AFTER_BIND.with(|after| after.set(Some(Box::new(hook))));
    let refused = resume(&fx, "claude", &[], plan).map(|_| ()).unwrap_err().to_string();
    let locks = agent_registry::agents_dir(&fx.project).join("rotation-locks");
    let locks = std::fs::read_dir(locks).map_or(0, |dir| dir.count());
    let got = (generations(&fx).len(), locks, handle_released(&fx.project));
    assert_eq!(got, (0, 0, true), "{refused}");
    assert!(refused.contains("claude-advisor-08 (pid 99999902) has the same handle"), "{refused}");
}

/// A row ID (vendor plus pid) reused by another session after the bind refuses.
#[test]
#[rustfmt::skip]
fn story_1158_proof_two_refuses_a_reused_row_id() {
    let (fx, alive) = (fixture("exit 0\n"), aida_core::proc_identity::Verdict::Alive);
    let plan = resuming(&fx);
    let (mut reused, mut holder) = (talking("row-1", 99_999_903, "other", "product", 0), talking("r2", 99_999_902, "x", "x", 0));
    (reused.last_active_at, holder.native_session_id) = (reused.started_at - chrono::Duration::days(1), Some(RESUMED.into()));
    let project = fx.project.clone();
    let hook = move || store(&project, &[reused, holder], &[(99_999_902, alive)]);
    super::AFTER_BIND.with(|after| after.set(Some(Box::new(hook))));
    let refused = resume(&fx, "claude", &[], plan).map(|_| ()).unwrap_err().to_string();
    assert_eq!((generations(&fx).len(), handle_released(&fx.project)), (0, true), "{refused}");
    assert!(refused.contains("the registry row row-1 now belongs to another session"), "{refused}");
}

/// A living seat of the same role, with another handle and conversation,
/// appearing after the bind refuses the start.
#[test]
#[rustfmt::skip]
fn story_1158_proof_two_refuses_a_living_holder_of_the_same_seat() {
    let (fx, alive) = (fixture("exit 0\n"), aida_core::proc_identity::Verdict::Alive);
    let mut plan = resuming(&fx);
    let mut row = agent_registry::load_entries(&fx.project).remove(0).1;
    (row.role, plan.role) = (Some("advisor".into()), Some("advisor".into()));
    store(&fx.project, &[row], &[]);
    let (project, live) = (fx.project.clone(), talking("r3", 99_999_905, "other-advisor", "advisor", 0));
    let hook = move || store(&project, &[live], &[(99_999_905, alive)]);
    super::AFTER_BIND.with(|after| after.set(Some(Box::new(hook))));
    let refused = resume(&fx, "claude", &[], plan).map(|_| ()).unwrap_err().to_string();
    let locks = agent_registry::agents_dir(&fx.project).join("rotation-locks");
    let locks = std::fs::read_dir(locks).map_or(0, |dir| dir.count());
    assert_eq!((generations(&fx).len(), locks, handle_released(&fx.project)), (0, 0, true), "{refused}");
    assert!(refused.contains("other-advisor (pid 99999905) holds the same seat"), "{refused}");
}

/// Through the launch: a crashed rotating seat's two unread label messages
/// go to the restored run, its role mail does not. A handover fault spawns
/// nothing and releases the run and its lock.
#[cfg(unix)]
#[test]
#[rustfmt::skip]
fn story_1158_the_launch_hands_the_crashed_runs_label_mail_to_the_restored_run() {
    use crate::relay_mail::reuse_tests::{held_lock, recorded, seen_by};
    let got = [None, Some(0)].map(|fault| {
        let fx = fixture("exit 0\n");
        let plan = resuming(&fx);
        let (lock, handle) = (held_lock(&fx.project, "old.lock"), "claude-advisor-08");
        let old = crate::relay_mail::bind(&fx.project, handle, std::process::id(), &lock.path, crate::relay_mail::PROTOCOL).unwrap();
        let me = aida_core::mailbox_delivery::RecipientUuid::parse(&old.run).unwrap();
        recorded(&fx.project, &me, &[("m1", handle), ("m2", handle), ("r1", "advisor")]);
        crate::relay_mail::end(&fx.project, &old.run, &old.capability, crate::relay_mail::TerminalReason::Stop).unwrap();
        crate::relay_mail::reuse::FAULT_AFTER.with(|f| f.set(fault));
        let result = resume(&fx, "claude", &[], plan).map(|_| ());
        crate::relay_mail::reuse::FAULT_AFTER.with(|f| f.set(None));
        let run = crate::agent_handle::load_reservation(&fx.project, handle).unwrap().recipient_id;
        let locks = std::fs::read_dir(agent_registry::agents_dir(&fx.project).join("rotation-locks")).map_or(0, |d| d.count());
        (result.is_ok(), generations(&fx).len(), locks, seen_by(&fx.project, handle, &run).0)
    });
    assert_eq!(got, [(true, 1, 0, 2), (false, 0, 0, 0)]);
}
