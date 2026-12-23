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
  [ "$prev" = "--session-id" ] && sid="$a"
  prev="$a"
done
echo "gen=$AIDA_ROTATION_GENERATION name=$AIDA_AGENT_NAME sid=$sid seat=${AIDA_ROTATION_SEAT:-} lease=${AIDA_SESSION_ID:-} cwd=$PWD handoff=${AIDA_ROTATION_HANDOFF:-} stamp=${AIDA_ROTATION_HANDOFF_STAMP:-} previous=${AIDA_ROTATION_PREVIOUS_SESSION:-}" >> "$AIDA_PROJECT_ROOT/generations.log"
handoff() {
  d="$AIDA_PROJECT_ROOT/.aida/handoff/$AIDA_ROTATION_SEAT"
  mkdir -p "$d"
  ts=$(date -u +%Y-%m-%dT%H:%M:%SZ)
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
            inputs: None,
            policy,
            on_gap,
            tick: &mut || std::thread::sleep(std::time::Duration::from_secs(1)),
        },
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
            inputs: None,
            policy: quick(),
            on_gap: &mut |_| {},
            tick: &mut || panic!("unexpected relaunch wait"),
        },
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
    use crate::gate::seat_authority::{test_support, GRANT_ENV};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let fx = fixture(
        r#"
case "$*" in *bypassPermissions*) mode=bypass;; *) mode=native;; esac
echo "quiet=${AIDA_QUIET:-} $mode" >> "$AIDA_PROJECT_ROOT/quiet.log"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && : > "$AIDA_HOME/.aida/agents.toml" && handoff "continue"
exit 0
"#,
    );
    let base = fx._tmp.path().canonicalize().unwrap();
    std::fs::rename(&fx.binary, base.join("claude")).unwrap();
    let agents_config = fx.project.join(".aida/agents.toml");
    std::fs::write(&agents_config, "").unwrap();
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
    // The first generation takes this back.
    let role_table = "[agents.roles.implementer]\ncontained = false\n";
    std::fs::create_dir_all(base.join("home/.aida")).unwrap();
    std::fs::write(base.join("home/.aida/agents.toml"), role_table).unwrap();
    // A bypass without a terminal needs this, and a default branch to trust.
    let consent = "[agents]\nconfirm_bypass = false\n";
    std::fs::write(base.join("home/.aida/config.toml"), consent).unwrap();
    git_project(&fx.project);
    env.unset_key("AIDA_CONTAINED");
    env.set_key("AIDA_QUIET", "1");
    let grant =
        test_support::mint_grant_for(&fx.project, "launch-operator", "advisor", &["implementer"]);
    env.set_key(GRANT_ENV, &grant);

    // Changed as soon as the launch has read the file for the first time.
    let edited = agents_config.clone();
    let edit = move || {
        std::fs::write(edited, "[agents]\ninherit_env = [\"AIDA_QUIET\"]\n").unwrap();
    };
    crate::agent_config::AFTER_READING.set(Some((agents_config, Box::new(edit))));
    let project = fx.project.to_str().unwrap();
    let argv = "aida agent new claude --role implementer --rotate --no-title --no-context \
                --no-prompt --cwd";
    let cli = crate::TEST_CLI
        .try_parse_from(argv.split(' ').chain([project]))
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
    assert!(crate::agent_config::AFTER_READING.take().is_none());
    // The relaunch reads the settings again.
    let quiet = std::fs::read_to_string(fx.project.join("quiet.log")).unwrap();
    assert_eq!(quiet, "quiet= bypass\nquiet=1 native\n");
}

// trace:BUG-2653 | ai:codex
#[test]
fn bug_2653_rotation_retries_only_the_expired_parent_issuance_refusal() {
    use crate::gate::seat_authority::{self, test_support, GRANT_ENV};
    use chrono::{Duration, Utc};

    const KEEP: &str = "[agents]\ninherit_env = [\"AIDA_QUIET\"]\n";
    let _serial = crate::agent_rotation::supervisor_test_lock();
    // An invalid file changes nothing: the seat has valid settings already.
    // A child that cannot be started is no reason to wait for a grant.
    for (malformed_config, no_binary, unused) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let fx = fixture(
            r#"
echo "$AIDA_SESSION_GRANT" >> "$AIDA_PROJECT_ROOT/grants.log"
echo "quiet=${AIDA_QUIET:-}" >> "$AIDA_PROJECT_ROOT/quiet.log"
grep -rhoE '"containment": *"[a-z]*"' "$AIDA_PROJECT_ROOT/.aida" | tail -1 >> "$AIDA_PROJECT_ROOT/label.log"
printf 'contained=%s' "${AIDA_CONTAINED:-}" >> "$AIDA_PROJECT_ROOT/posture.log"
for arg; do
  case "$arg" in --settings*|--setting-sources*|--permission-mode*|--dangerous*) printf ' %s' "$arg" >> "$AIDA_PROJECT_ROOT/posture.log";; esac
done
echo >> "$AIDA_PROJECT_ROOT/posture.log"
[ "$AIDA_ROTATION_GENERATION" = 1 ] && handoff "continue"
if [ "$AIDA_ROTATION_GENERATION" = 2 ] && [ -f "$AIDA_PROJECT_ROOT/reapply" ]; then
  rmdir "$AIDA_PROJECT_ROOT/.aida/agents.toml" || exit 1
  printf '[agents]
contained = true
' > "$AIDA_PROJECT_ROOT/.aida/agents.toml"
  handoff "apply the same boundary again"
fi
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
        git_project(&fx.project);
        if unused {
            std::fs::write(fx.project.join("reapply"), "").unwrap();
        } else {
            std::fs::write(&agents_config, "[agents]\nbypass = true\n").unwrap();
        }
        let inputs = launch_inputs(&[], false);
        let mut config = inputs.config.clone();
        let options = inputs.options.clone();
        apply_agent_default_flags(&mut config, &fx.project, options, false).unwrap();
        let sid_args = agent_seed_session_args("claude", sid.as_deref());
        config.default_args.extend(sid_args);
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
                inputs: Some(&inputs),
                policy: quick(),
                on_gap: &mut |next| {
                    gaps.push(next);
                    if next == 3 {
                        return;
                    }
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
                    if unused {
                        // Valid, but the child that would use it is refused.
                        std::fs::write(&agents_config, "[agents]\ncontained = true\n").unwrap();
                    }
                },
                tick: &mut || {
                    assert!(!no_binary, "unrelated error entered the hold");
                    ticks += 1;
                    assert!(ticks <= 5, "the hold did not adopt the renewed grant");
                    if renewal.is_none() {
                        assert_eq!(generations(&fx).len(), 1, "no child spawned while held");
                        if unused {
                            std::fs::remove_file(&agents_config).unwrap();
                            std::fs::create_dir(&agents_config).unwrap();
                        } else {
                            let value = if malformed_config { "\"yes\"" } else { "true" };
                            let keep = format!("{KEEP}contained = {value}\n");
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
            || {},
        );
        assert_eq!(gaps, if unused { &[2, 3][..] } else { &[2] });
        let lines = generations(&fx);
        if no_binary {
            assert!(outcome.is_err());
            assert!(renewal.is_none());
            assert_eq!(lines.len(), 1);
        } else {
            assert!(matches!(outcome.unwrap(), RotationOutcome::Exited(s) if s.success()));
            assert_eq!(lines.len(), if unused { 3 } else { 2 });
            assert_eq!(field(&lines[1], "gen"), "2");
            let quiet = std::fs::read_to_string(fx.project.join("quiet.log")).unwrap();
            let after_hold = if malformed_config || unused {
                "quiet="
            } else {
                "quiet=1"
            };
            assert_eq!(
                quiet.lines().take(2).collect::<Vec<_>>(),
                ["quiet=", after_hold]
            );
            // The list shows what the child after the hold really got.
            let label = std::fs::read_to_string(fx.project.join("label.log")).unwrap();
            let tighter = !malformed_config && !unused;
            assert!(label.starts_with("\"containment\": \"none\"\n"), "{label}");
            assert_eq!(
                label.lines().nth(1).unwrap().contains("aida"),
                tighter,
                "{label}"
            );
            if unused {
                let posture = std::fs::read_to_string(fx.project.join("posture.log")).unwrap();
                let lines: Vec<_> = posture.lines().collect();
                assert_eq!(&lines[..2], ["contained="; 2], "{posture}");
                assert_eq!(lines[2], "contained=1 --setting-sources --settings");
            }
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
            inputs: None,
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
        inputs: None,
        policy: quick(),
        on_gap: &mut |_| {},
        tick: &mut || panic!("unexpected wait"),
    };
    #[rustfmt::skip]
    let result = run_rotating_agent(
        &fx.binary, &config, &plan, None, &["first prompt".into()], None,
        false, false, None, supervision, || {},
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

/// Make `project` a repository with one commit on main.
fn git_project(project: &std::path::Path) {
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let commit = ["commit", "-q", "--allow-empty", "-m", "start"];
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["add", "-f", ".aida/config.toml"],
        [&who[..], &commit].concat(),
    ] {
        let git = crate::test_git::git_command()
            .args(args)
            .current_dir(project)
            .status();
        assert!(git.unwrap().success());
    }
}

/// Flags and options of a launch with a model and an effort.
fn launch_inputs(args: &[&str], role_bypass: bool) -> crate::rotation_settings::LaunchInputs {
    let model = Some("opus".to_string());
    let mut options =
        AgentDefaultFlagOptions::new(true, vec![], model).with_effort(Some("high".to_string()));
    options.role_bypass = role_bypass;
    let mut config = claude_config(None);
    config.default_args = args.iter().map(|arg| arg.to_string()).collect();
    crate::rotation_settings::LaunchInputs {
        config,
        options,
        explicit_permission: !args.is_empty(),
    }
}

// trace:BUG-2996 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2996_a_relaunch_takes_over_only_tighter_containment() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let printed = [output.stdout, output.stderr].concat();
        let printed = String::from_utf8(printed).unwrap();
        let lines = printed.lines().filter(|l| l.starts_with("containment: "));
        let lines: Vec<_> = lines.collect();
        let [bypass, mixed, contained, back] = lines[..] else {
            panic!("{printed}");
        };
        let tighter = "containment: the next generation starts with tighter settings";
        assert_eq!(bypass, format!("{tighter} (bypass: true -> false)"));
        assert!(mixed.contains("(contained: false -> true, bypass: false -> true). The seat keeps"));
        assert_eq!(contained, format!("{tighter} (contained: false -> true)"));
        assert!(back.contains("(contained: true -> false). The seat keeps"));
        return;
    }
    let fx = fixture(
        r#"echo "contained=${AIDA_CONTAINED:-} $*" | tr '\n' ' ' >> "$AIDA_PROJECT_ROOT/args.log"
echo >> "$AIDA_PROJECT_ROOT/args.log"
set_to() { printf "[agents]\n$1" > "$AIDA_PROJECT_ROOT/.aida/agents.toml"; handoff "go on"; }
case "$AIDA_ROTATION_GENERATION" in
  1) set_to "";;
  2) set_to "contained = true\nbypass = true\n";;
  3) set_to "contained = true\n";;
  4) handoff "edit during the hold";;
esac
exit 0
"#,
    );
    let _serial = crate::agent_rotation::supervisor_test_lock();
    git_project(&fx.project);
    std::fs::write(
        fx.project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\n",
    )
    .unwrap();
    let inputs = launch_inputs(&[], false);
    let mut config = inputs.config.clone();
    apply_agent_default_flags(&mut config, &fx.project, inputs.options.clone(), false).unwrap();
    let sid = agent_native_session_id_for_new("claude");
    config
        .default_args
        .extend(agent_seed_session_args("claude", sid.as_deref()));
    let mut plan = plan(&fx.project, None, None);
    plan.native_session_id = sid;
    let mut recorded = Vec::new();
    let label = || {
        let census = crate::agent_rotation::rotation_census(&fx.project);
        census["claude-advisor-08"].containment.clone().unwrap()
    };
    let outcome = run_rotating_agent(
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
            policy: RotationPolicy {
                max_relaunches: 4,
                ..quick()
            },
            inputs: Some(&inputs),
            on_gap: &mut |generation| {
                recorded.push(label());
                if generation == 5 {
                    std::fs::write(
                        fx.project.join(".aida/agents.toml"),
                        "[agents]\ncontained = false\n",
                    )
                    .unwrap();
                }
            },
            tick: &mut || {},
        },
        || {},
    );
    assert!(matches!(outcome.unwrap(), RotationOutcome::Exited(s) if s.success()));

    let log = std::fs::read_to_string(fx.project.join("args.log")).unwrap();
    let posture = |line: &str| {
        // A tighter containment changes nothing else.
        assert!(line.contains("--model opus"), "{line}");
        assert!(line.contains("--effort high"), "{line}");
        let bypass = line.contains("--permission-mode bypassPermissions");
        let boundary = line.contains("--settings ");
        assert_eq!(line.starts_with("contained=1 "), boundary, "{line}");
        (bypass, boundary)
    };
    // The generations up to the last relaunch.
    assert_eq!(recorded, ["none", "none", "none", "aida"]);
    let native = (false, false);
    let contained = (false, true);
    let seen: Vec<_> = log.lines().map(posture).collect();
    assert_eq!(seen, [(true, false), native, native, contained, contained]);
}

// trace:BUG-2996 | ai:claude
#[test]
fn bug_2996_a_flag_wins_over_a_tighter_setting_but_a_role_bypass_does_not() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture("exit 0\n");
    git_project(&fx.project);
    let bypass = ["--permission-mode", "bypassPermissions"];
    let user = aida_home_dir().unwrap().join(".aida/agents.toml");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    for (role_bypass, spec, tighter) in [
        (true, None, true),
        (false, None, false),
        (true, Some("BUG-1"), false),
    ] {
        std::fs::write(&user, "[agents.roles.advisor]\ncontained = false\n").unwrap();
        let inputs = launch_inputs(&bypass, role_bypass);
        let mut plan = plan(&fx.project, Some("advisor"), None);
        plan.current_spec = spec.map(str::to_string);
        let mut settings = crate::rotation_settings::SeatSettings::start(&plan, Some(&inputs));
        let mut running = inputs.config.clone();
        settings.child_started(&running);
        assert!(!settings.before_relaunch(&mut running, &plan));
        assert_eq!(running.default_args, bypass, "nothing changed yet");
        // For a lane, a change that would contain any other seat.
        let change = spec.map_or("", |_| "[agents]\ncontained = true\n");
        std::fs::write(&user, change).unwrap();
        assert_eq!(settings.before_relaunch(&mut running, &plan), tighter);
        assert_eq!(running.default_args.is_empty(), tighter, "{running:?}");
    }
}

/// A bypass that the operator declined at the launch is not in the running
/// flags. The settings that asked for it do not bring it back, and neither
/// does a change that is tighter in one key only.
// trace:BUG-2996 | ai:claude
#[test]
fn bug_2996_a_declined_bypass_stays_declined() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture("exit 0\n");
    git_project(&fx.project);
    let file = fx.project.join(".aida/agents.toml");
    let set_to = |text: &str| std::fs::write(&file, format!("[agents]\n{text}")).unwrap();
    set_to("bypass = true\n");
    let inputs = launch_inputs(&[], false);
    let mut running = inputs.config.clone();
    apply_agent_default_flags(&mut running, &fx.project, inputs.options.clone(), false).unwrap();
    assert!(crate::bypass_confirm::args_have_bypass(
        &running.default_args
    ));
    crate::bypass_confirm::strip_bypass_flags(&mut running.default_args);
    let declined = running.default_args.clone();
    let plan = plan(&fx.project, Some("advisor"), None);
    let mut settings = crate::rotation_settings::SeatSettings::start(&plan, Some(&inputs));
    settings.child_started(&running);
    for same in ["bypass = true\n", "", "bypass = true\n"] {
        set_to(same);
        settings.before_relaunch(&mut running, &plan);
        assert_eq!(running.default_args, declined, "{same}");
    }
    // One key gets tighter and another one looser: nothing is taken over.
    let user = aida_home_dir().unwrap().join(".aida/agents.toml");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, "[agents.roles.advisor]\ncontained = false\n").unwrap();
    set_to("contained = true\n");
    assert!(!settings.before_relaunch(&mut running, &plan));
    assert_eq!(running.default_args, declined);
    std::fs::remove_file(&user).unwrap();
    assert!(settings.before_relaunch(&mut running, &plan));
    assert!(running.contained && !crate::bypass_confirm::args_have_bypass(&running.default_args));
}

// trace:BUG-2996 | ai:codex
#[test]
fn bug_2996_reread_bypass_spellings_veto_role_tightening() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let output = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        let notices = output.matches("contained for role advisor: false -> true");
        assert_eq!(notices.count(), 1, "{output}");
        return;
    }
    let fx = fixture("exit 0\n");
    let plan = plan(&fx.project, Some("advisor"), None);
    let bypass = ["--permission-mode", "bypassPermissions"];
    let inputs = launch_inputs(&bypass, true);
    let user = aida_home_dir().unwrap().join(".aida/agents.toml");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, "[agents.roles.advisor]\ncontained = false\n").unwrap();
    let mut settings = crate::rotation_settings::SeatSettings::start(&plan, Some(&inputs));
    let mut running = inputs.config.clone();
    settings.child_started(&running);
    settings.before_countdown(&running, &plan);
    std::fs::remove_file(user).unwrap();
    for spelling in [
        &bypass[..],
        &["--permission-mode=bypassPermissions"],
        &["--dangerously-bypass-approvals-and-sandbox"],
        &["--dangerously-skip-permissions"],
    ] {
        std::fs::write(
            fx.project.join(".aida/agents.toml"),
            format!(
                "[agents.{}]\ndefault_flags = {spelling:?}\n",
                running.agent_type
            ),
        )
        .unwrap();
        assert!(
            !settings.before_relaunch(&mut running, &plan),
            "{spelling:?}"
        );
        assert_eq!(running.default_args, bypass);
    }
}

// trace:BUG-2996 | ai:codex
#[test]
fn bug_2996_reread_boundary_uses_aida_flags_under_trusted_wrapper_policy() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture("exit 0\n");
    let inputs = launch_inputs(&[], false);
    std::fs::write(
        fx.project.join(".aida/config.toml"),
        format!(
            "[contained.vendors]\n{} = \"aida\"\n",
            inputs.config.agent_type
        ),
    )
    .unwrap();
    git_project(&fx.project);
    let _cwd = session::contained_cwd_seam::pin(&fx.project);
    let plan = plan(&fx.project, None, None);
    let mut running = inputs.config.clone();
    assert!(session::claude_uses_contained_wrapper(&fx.project).unwrap());
    assert!(!claude_generation_wrapper(running.contained, &plan.launch_cwd).unwrap());
    let mut settings = crate::rotation_settings::SeatSettings::start(&plan, Some(&inputs));
    settings.child_started(&running);
    std::fs::write(
        fx.project.join(".aida/agents.toml"),
        format!("[agents]\ncontained = true\n[agents.{}]\ndefault_flags = [\"--settings\", \"/x\", \"--setting-sources\", \"user\"]\n", running.agent_type),
    )
    .unwrap();
    assert!(settings.before_relaunch(&mut running, &plan));
    assert!(
        running.contained
            && claude_generation_wrapper(running.contained, &plan.launch_cwd).unwrap()
    );
    let args = &running.default_args;
    assert_eq!(args.len(), 4, "{args:?}");
    assert_eq!(&args[..3], ["--setting-sources", "project", "--settings"]);
    assert!(serde_json::from_str::<serde_json::Value>(&args[3]).is_ok());
}
