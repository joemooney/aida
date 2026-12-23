// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
//
// Command-level: `aida agent new codex --rotate`'s supervisor
// (`run_rotating_agent`) with a real `sh` child standing in for codex.
// Codex takes no seeded session id: its thread id is known only after
// startup, when its SessionStart hook records it on the session's registry
// row. A fake generation does that by writing `claude_session_id` onto its
// own row (`.aida/agents/codex-$$.toml`) once the launcher has stamped the
// row's mail wake, so nothing else writes the row afterwards.
use super::*;
use crate::agent_rotation::{RotationOutcome, RotationPolicy, Supervision};

/// Shell prelude every fake generation runs. Defines:
/// - `bind_thread`: wait for this generation's row and its mail-wake stamp,
///   log the stamped state, then record a thread id on the row (the hook);
/// - `handoff <body> [thread]`: write a seat handoff the way `aida session
///   handoff --write` does, with `native_session_id` only when given.
const PRELUDE: &str = r#"#!/bin/sh
case "$1" in --version) echo "codex-cli 0.50.0"; exit 0;; esac
gen="$AIDA_ROTATION_GENERATION"
row="$AIDA_PROJECT_ROOT/.aida/agents/codex-$$.toml"
thread="019a0000-0000-7000-8000-00000000000$gen"
wake=""
i=0
while [ $i -lt 100 ]; do
  wake=$(sed -n 's/^mail_wake = "\(.*\)"$/\1/p' "$row" 2>/dev/null)
  [ -n "$wake" ] && break
  i=$((i + 1))
  sleep 0.05
done
bind_thread() {
  sed -i.bak "1i claude_session_id = \"$thread\"" "$row" && rm -f "$row.bak"
}
echo "gen=$gen name=$AIDA_AGENT_NAME seat=${AIDA_ROTATION_SEAT:-} lease=${AIDA_SESSION_ID:-} cwd=$PWD row=codex-$$ wake=$wake thread=$thread handoff=${AIDA_ROTATION_HANDOFF:-} previous=${AIDA_ROTATION_PREVIOUS_SESSION:-}" >> "$AIDA_PROJECT_ROOT/generations.log"
handoff() {
  d="$AIDA_PROJECT_ROOT/.aida/handoff/$AIDA_ROTATION_SEAT"
  mkdir -p "$d"
  ts=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  f="gen$gen.md"
  printf '<!-- seat handoff: seat=%s written=%s handle=%s -->\n%s\n' "$AIDA_ROTATION_SEAT" "$ts" "$AIDA_AGENT_NAME" "$1" > "$d/$f"
  sid=""
  [ -n "$2" ] && sid=$(printf ',"native_session_id":"%s"' "$2")
  printf '{"ts":"%s","seat":"%s","event":"handoff","path":".aida/handoff/%s/%s","handle":"%s"%s}\n' \
    "$ts" "$AIDA_ROTATION_SEAT" "$AIDA_ROTATION_SEAT" "$f" "$AIDA_AGENT_NAME" "$sid" >> "$d/log.jsonl"
}
"#;

const HANDLE: &str = "codex-implementer-03";

struct Fixture {
    _tmp: tempfile::TempDir,
    project: std::path::PathBuf,
    binary: std::path::PathBuf,
}

fn fixture(body: &str) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let project = base.join("project");
    std::fs::create_dir_all(project.join(".aida/agents")).unwrap();
    std::fs::write(project.join(".aida/config.toml"), "").unwrap();
    let binary = base.join("fake-codex");
    crate::test_exec::write_executable(&binary, &format!("{PRELUDE}{body}"));
    Fixture {
        _tmp: tmp,
        project,
        binary,
    }
}

fn codex_config() -> AgentLaunchConfig {
    AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: vec![CODEX_NO_DAEMON_FLAG.to_string()],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    }
}

fn plan(project: &std::path::Path, lease_id: Option<&str>) -> AgentLaunchPlan {
    AgentLaunchPlan {
        project_root: project.to_path_buf(),
        launch_cwd: project.to_path_buf(),
        role: None,
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: HANDLE.into(),
        lease_id: lease_id.map(str::to_string),
        // Codex: no seeded session id.
        native_session_id: agent_native_session_id_for_new("codex"),
        resumed_from: None,
    }
}

fn quick() -> RotationPolicy {
    RotationPolicy {
        countdown_secs: 0,
        ..RotationPolicy::default()
    }
}

/// Supervise a codex launch with its mail wake requested (`pending`).
fn supervise(fx: &Fixture, plan: AgentLaunchPlan, on_gap: &mut dyn FnMut(u64)) -> RotationOutcome {
    let tick = &mut || panic!("unexpected relaunch wait");
    supervise_ticking(fx, plan, quick(), on_gap, tick)
}

fn supervise_ticking(
    fx: &Fixture,
    plan: AgentLaunchPlan,
    policy: RotationPolicy,
    on_gap: &mut dyn FnMut(u64),
    tick: &mut dyn FnMut(),
) -> RotationOutcome {
    let _serial = crate::agent_rotation::supervisor_test_lock();
    run_rotating_agent(
        &fx.binary,
        &codex_config(),
        &plan,
        None,
        &["first prompt".to_string()],
        None,
        false,
        true,
        Some(agent_registry::MailWake::Pending),
        Supervision {
            inputs: None,
            policy,
            on_gap,
            tick,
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

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let tag = format!("{key}=");
    line.split(' ')
        .find_map(|kv| kv.strip_prefix(tag.as_str()))
        .unwrap_or_default()
}

fn write_lease(project: &std::path::Path, id: &str) {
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
        "id": id, "scope": "00000000-0000-0000-0000-000000000150", "slug": "rotation",
        "owner": "tester", "worktree_path": project, "branch": "story-rotation",
        "started_at": chrono::Utc::now().to_rfc3339(),
        "hostname": crate::coordination::hostname(), "role": "implementer"
    }))
    .unwrap();
    std::fs::write(lease_path(project, id), toml::to_string(&lease).unwrap()).unwrap();
}

/// Acceptance (1): `--rotate` relaunches codex under the same handle, lease
/// and worktree, with the lease Live in the gap; generation 2 is told the
/// thread it replaced and loads generation 1's handoff.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[cfg(unix)]
#[test]
fn codex_relaunches_under_the_same_handle_lease_and_worktree() {
    let fx = fixture(
        r#"bind_thread
[ "$gen" = 1 ] && handoff "gen 1 handoff" "$thread"
exit 0
"#,
    );
    write_lease(&fx.project, "codex-lease-1");
    let project = fx.project.clone();
    let mut gap_states = Vec::new();
    let mut probe = |next: u64| {
        let lease = list_leases(&project)
            .into_iter()
            .find(|l| l.id == "codex-lease-1")
            .expect("lease present in the gap");
        gap_states.push((
            next,
            crate::leases::lease_state_for(&lease, &[], chrono::Utc::now()),
        ));
    };
    let outcome = supervise(&fx, plan(&fx.project, Some("codex-lease-1")), &mut probe);
    assert!(matches!(outcome, RotationOutcome::Exited(s) if s.success()));
    let lines = generations(&fx);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(gap_states.len(), 1);
    assert_eq!(gap_states[0].0, 2);
    assert!(
        matches!(gap_states[0].1, LeaseState::Live),
        "{:?}",
        gap_states[0].1
    );
    for line in &lines {
        assert_eq!(field(line, "name"), HANDLE, "{line}");
        assert_eq!(field(line, "lease"), "codex-lease-1", "{line}");
        assert_eq!(field(line, "cwd"), fx.project.display().to_string());
        // No --role: the codex launch rotates on the agent-type seat.
        assert_eq!(field(line, "seat"), "codex", "{line}");
    }
    assert_ne!(field(&lines[0], "row"), field(&lines[1], "row"));
    assert_eq!(
        field(&lines[1], "previous"),
        field(&lines[0], "thread"),
        "generation 2 names the thread it replaced"
    );
    assert_eq!(
        field(&lines[1], "handoff"),
        fx.project
            .join(".aida/handoff/codex/gen1.md")
            .display()
            .to_string()
    );
    assert!(list_leases(&fx.project)
        .iter()
        .any(|l| l.id == "codex-lease-1"));
}

/// Acceptance (2), thread known: once the hook recorded generation 1's
/// thread, a same-handle handoff written after the spawn by another thread
/// does not count (the `ts` fallback alone would have relaunched it).
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[cfg(unix)]
#[test]
fn a_known_thread_rejects_a_same_handle_handoff_from_another_thread() {
    let fx = fixture(
        r#"bind_thread
handoff "not mine" "019a0000-0000-7000-8000-0000000000ff"
exit 0
"#,
    );
    supervise(&fx, plan(&fx.project, None), &mut |_| {});
    assert_eq!(generations(&fx).len(), 1, "no relaunch");
}

/// Acceptance (2), thread unknown: a generation whose hook never recorded a
/// thread falls back to `ts >= spawn` plus the handle, so its own handoff
/// relaunches and a stale one from before the spawn does not.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[cfg(unix)]
#[test]
fn before_the_thread_is_known_freshness_falls_back_to_the_spawn_time() {
    let fresh = fixture(
        // The fake stamps whole seconds; wait one so the stamp is past the spawn.
        r#"[ "$gen" = 1 ] && sleep 1 && handoff "gen 1, thread not yet known"
exit 0
"#,
    );
    supervise(&fresh, plan(&fresh.project, None), &mut |_| {});
    let lines = generations(&fresh);
    assert_eq!(
        lines.len(),
        2,
        "the post-spawn handoff relaunched: {lines:?}"
    );
    assert_eq!(field(&lines[1], "previous"), "", "no thread to name");

    let stale = fixture("exit 0\n");
    crate::seat_rotation::write_handoff_by(
        &stale.project,
        "codex",
        "an older session's handoff",
        chrono::Utc::now() - chrono::Duration::minutes(5),
        &crate::seat_rotation::HandoffWriter {
            handle: Some(HANDLE.into()),
            ..Default::default()
        },
    )
    .unwrap();
    supervise(&stale, plan(&stale.project, None), &mut |_| {});
    assert_eq!(generations(&stale).len(), 1, "a pre-spawn handoff is stale");
}

/// Acceptance (3): every generation's own registry row is stamped with the
/// launch's mail wake (`pending`, which the codex hook arms once it records
/// the thread), and each ended row is retired so the watcher stops waking
/// a generation that is gone.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[cfg(unix)]
#[test]
fn mail_wake_is_rearmed_for_every_generation() {
    let fx = fixture(
        r#"bind_thread
[ "$gen" -lt 3 ] && handoff "gen $gen" "$thread"
exit 0
"#,
    );
    supervise(&fx, plan(&fx.project, None), &mut |_| {});
    let lines = generations(&fx);
    assert_eq!(lines.len(), 3, "{lines:?}");
    let mut rows = std::collections::BTreeSet::new();
    for line in &lines {
        assert_eq!(field(line, "wake"), "pending", "{line}");
        rows.insert(field(line, "row").to_string());
    }
    assert_eq!(rows.len(), 3, "one row per generation");
    // Automatic maintenance archives earlier generations when the next one
    // binds. Inspect retained history as well as the final active-directory row.
    // trace:BUG-2639 | ai:codex
    let entries = agent_registry::load_entries(&fx.project);
    for row in rows {
        let (path, entry) = entries
            .iter()
            .find(|(path, _)| path.file_stem().and_then(|stem| stem.to_str()) == Some(&row))
            .unwrap_or_else(|| panic!("missing retained generation row {row}"));
        if row != field(lines.last().unwrap(), "row") {
            assert_eq!(
                path.parent().unwrap(),
                fx.project.join(".aida/agents/retired")
            );
        }
        assert_eq!(entry.name.as_deref(), Some(HANDLE));
        assert!(entry.ended_at.is_some());
        assert_eq!(entry.mail_wake, Some(agent_registry::MailWake::Retired));
    }
}

// trace:TASK-HOME-2146.AC1 trace:TASK-HOME-2146.AC4 | ai:codex
#[test]
fn task_home_2146_watch_lifetime_tracks_ordinary_and_rotating_children() {
    use crate::mail_wake_watch::TEST_EVENTS;
    use agent_registry::MailWake;
    use std::sync::mpsc::{channel, TryRecvError};
    use std::time::Duration;

    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let manager = tempfile::tempdir().unwrap();
    let bin = manager.path();
    let _env = crate::mailbox_wake_run::tests::stub_manager_path(bin);
    crate::test_exec::write_executable(
        &bin.join("systemctl"),
        r#"#!/bin/sh
cd "$XDG_CONFIG_HOME" || exit 9
if [ -f stall ]; then echo $$ > stalled; exec sleep 30; fi
printf '%s\n' "$2" >> calls
test "$2" = is-active
"#,
    );
    let fx = fixture(
        r#"
if [ -f "$XDG_CONFIG_HOME/stall" ]; then
  [ "$gen" = 1 ] || exit 0
  for i in $(seq 1 1000); do [ -s "$XDG_CONFIG_HOME/stalled" ] && break; sleep 0.01; done
  test -s "$XDG_CONFIG_HOME/stalled" || exit 5
  handoff 'rotate during query' "$thread"
  exit 0
fi
if [ "$wake" = pending ]; then
  for i in $(seq 1 1000); do [ -f "$XDG_CONFIG_HOME/started-$$" ] && break; sleep 0.01; done
  test -f "$XDG_CONFIG_HOME/started-$$" || exit 6
fi
if [ "$wake" = pending ] && [ -f "$AIDA_PROJECT_ROOT/allow-thread" ]; then
  [ -n "$gen" ] || thread="019a0000-0000-7000-8000-000000000000"
  bind_thread
  i=0
  while ! grep -q '^mail_wake = "armed"' "$row"; do
    i=$((i + 1))
    [ "$i" -lt 1000 ] || exit 5
    sleep 0.01
  done
fi
[ "$gen" = 1 ] && handoff 'rotate once' "$thread"
exit 0
"#,
    );
    crate::mailbox_wake_run::tests::write_managed_test_unit(&fx.project);
    // No watch starts for a child that has already exited, so each pending
    // child stays until its watch has reported. trace:TASK-4346 | ai:claude
    let (events, reported) = channel();
    let (forward, observed) = channel();
    let started_dir = bin.to_path_buf();
    std::thread::spawn(move || {
        for (pid, started) in reported {
            if started {
                std::fs::write(started_dir.join(format!("started-{pid}")), "").unwrap();
            }
            let _ = forward.send((pid, started));
        }
    });
    TEST_EVENTS.with(|slot| slot.replace(Some(events)));
    let event = || observed.recv_timeout(Duration::from_secs(10)).unwrap();
    let pair = || {
        let (pid, started) = event();
        assert!(started);
        assert_eq!(event(), (pid, false));
        pid
    };
    for (opted_out, version, late_thread) in [
        (false, "0.164.0", false),
        (false, "0.164.0", true),
        (true, "0.164.0", false),
        (false, "0.163.0", false),
    ] {
        if late_thread {
            std::fs::write(fx.project.join("allow-thread"), "").unwrap();
        }
        let wake = crate::mail_wake::launch_wake("codex", opted_out, None, Some(version)).state;
        let exit = run_agent_generation(
            &fx.binary,
            &codex_config(),
            &plan(&fx.project, None),
            None,
            &[],
            None,
            false,
            false,
            wake,
            None,
            || {},
        )
        .unwrap();
        assert!(exit.status.success());
        if wake == Some(MailWake::Pending) {
            pair();
        } else {
            assert_eq!(observed.try_recv(), Err(TryRecvError::Empty));
        }
    }
    let mut first_pid = None;
    let outcome = supervise(&fx, plan(&fx.project, None), &mut |_| {
        first_pid = Some(pair())
    });
    assert!(matches!(outcome, RotationOutcome::Exited(s) if s.success()));
    assert_ne!(first_pid.unwrap(), pair());
    assert_eq!(
        std::fs::read_to_string(bin.join("calls")).unwrap(),
        "is-active\nis-active\nis-active\n"
    );

    let stalled = bin.join("stalled");
    std::fs::write(bin.join("stall"), "").unwrap();
    let mut seeded = plan(&fx.project, None);
    seeded.native_session_id = Some("019a0000-0000-7000-8000-000000000001".into());
    let outcome = supervise(&fx, seeded, &mut |_| {
        pair();
        let called_at = stalled.metadata().unwrap().modified().unwrap();
        assert!(called_at.elapsed().unwrap() < Duration::from_secs(10));
        let pid = std::fs::read_to_string(&stalled).unwrap();
        assert!(!std::path::Path::new("/proc").join(pid.trim()).exists());
    });
    assert!(matches!(outcome, RotationOutcome::Exited(s) if s.success()));
    assert_eq!(generations(&fx).len(), 8);
    TEST_EVENTS.with(|slot| slot.replace(None));
}

/// The launch path itself restores the terminal after a death by signal, and
/// does so before the relaunch countdown. Each case runs this test again as
/// the foreground process of its own terminal.
// trace:BUG-2896 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2896_launch_path_restores_the_terminal_before_the_countdown() {
    launch_pty_cases(&["signal", "exit", "exit-raw", "no-terminal", "rotation"]);
}

// trace:TASK-4359 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_4359_report_stop_launch_pty() {
    launch_pty_cases(&[
        "report-unmanaged",
        "report-subdir",
        "report-zero",
        "report-chmod",
        "report-clock-fifo",
        "report-kill",
        "report-late",
        "report-missing",
        "report-old",
        "report-refused",
        "report-identity",
        "report-thread",
    ]);
}

#[cfg(target_os = "linux")]
#[test]
fn task_4359_report_stop_wins_rotation() {
    launch_pty_cases(&["report-overlap"]);
}

#[cfg(target_os = "linux")]
#[test]
fn task_4359_report_stop_requires_turn_request() {
    launch_pty_cases(&["report-turn"]);
}

#[cfg(target_os = "linux")]
fn launch_pty_cases(cases: &[&str]) {
    use std::process::Command;
    const RESET: &str = "\x1b[?2026l\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[<1u\x1b[>4;0m\x1b[?2004l\x1b[?1004l\x1b[0 q\x1b[?25h";
    let env = aida_core::exec_context::Environment::capture();
    let exe = crate::test_exec::current_test_runner();
    let name = std::thread::current().name().unwrap().to_string();
    if let Ok(case) = env.var("BUG_2896_LAUNCH") {
        if case == "publish" {
            use crate::seat_rotation::HandoffWriter;
            let root = std::env::current_dir().unwrap();
            let seat = env.var(crate::agent_rotation::SEAT_ENV).unwrap();
            let mut writer = HandoffWriter::from_env(false);
            writer.native_session_id = Some("019a0000-0000-7000-8000-000000000001".into());
            publish_rotation_handoff(&root, seat, &writer);
            return;
        }
        let state = || {
            let tty = std::fs::File::open("/dev/tty").unwrap();
            let out = Command::new("stty").arg("-g").stdin(tty).output().unwrap();
            assert!(out.status.success());
            out.stdout
        };
        if let Some(report) = case.strip_prefix("report-") {
            report_pty_case(report, &env, &exe, &name, state);
            return;
        }
        let ending = match case {
            "exit" => "stty \"$cooked\" < /dev/tty; exit 0",
            "exit-raw" => "exit 0",
            _ => "kill -TERM $$",
        };
        let finish = if case == "rotation" {
            // The publisher starts only once the child can receive TERM in raw mode.
            format!(
                "trap 'touch term-receipt; exit 0' TERM\n\
                 BUG_2896_LAUNCH=publish '{}' --exact {name} || exit 9\nwhile :; do :; done\n",
                exe.display()
            )
        } else {
            format!("handoff again \"$thread\"\n{ending}\n")
        };
        let fx = fixture(&format!(
            "[ \"$gen\" = 1 ] || exit 0\nbind_thread\ncooked=$(stty -g < /dev/tty)\n\
             stty raw -echo < /dev/tty || exit 9\n{finish}"
        ));
        let (before, mut at_countdown) = (state(), Vec::new());
        let policy = RotationPolicy {
            countdown_secs: 1,
            ..RotationPolicy::default()
        };
        let tick = &mut || at_countdown.push(state());
        supervise_ticking(&fx, plan(&fx.project, None), policy, &mut |_| {}, tick);
        assert!(case != "rotation" || fx.project.join("term-receipt").exists());
        assert_eq!(generations(&fx).len(), 2);
        assert_eq!(at_countdown.len(), 1);
        if case != "exit-raw" {
            assert_eq!(
                at_countdown[0] == before,
                case != "no-terminal",
                "{case}: saved modes at countdown"
            );
        }
        return;
    }
    for &case in cases {
        let home = tempfile::tempdir().unwrap();
        let log = home.path().join("log");
        std::fs::write(&log, "").unwrap();
        let redirect = match case {
            "no-terminal" => "< /dev/null > \"$HOME/log\" 2>&1",
            _ => "",
        };
        // `timeout` is the deadline; it ends the whole process group of the case.
        let inner = format!(
            "exec timeout -s KILL 60 '{}' --exact {name} --nocapture {redirect}",
            exe.display()
        );
        let out = Command::new("script")
            .args(["-qec", &inner, "/dev/null"])
            .env("BUG_2896_LAUNCH", case)
            .envs((case == "report-unmanaged").then_some(("AIDA_REPORT_STOP", "inherited")))
            .env("SHELL", "/bin/sh")
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let output = [out.stdout, std::fs::read(&log).unwrap()].concat();
        let output = String::from_utf8_lossy(&output);
        assert!(out.status.success(), "{case}: {} {output:?}", out.status);
        if let Some(row) = case.strip_prefix("report-") {
            let term = usize::from(matches!(
                row,
                "zero" | "chmod" | "kill" | "old" | "overlap" | "subdir" | "turn"
            ));
            assert_eq!(
                output.matches("pidfd attempt 15").count(),
                term,
                "{case}: {output}"
            );
            assert_eq!(
                output.matches("pidfd attempt 9").count(),
                usize::from(row == "kill"),
                "{case}: {output}"
            );
            assert_eq!(output.matches(RESET).count(), term, "{case}: {output}");
            if row == "kill" {
                let ms: u64 = output
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("pidfd grace millis ")?
                            .trim()
                            .parse()
                            .ok()
                    })
                    .unwrap();
                assert!(ms >= 2000, "TERM-to-KILL was {ms} ms");
            }
            assert!(
                !output.contains("\rrelaunching "),
                "{case}: unexpected countdown"
            );
            assert!(row != "overlap" || output.contains("not ending"));
            continue;
        }
        let countdown = output.find("\rrelaunching ");
        assert!(countdown.is_some(), "{case}: {output:?}");
        if matches!(case, "signal" | "rotation") {
            let before = &output[..countdown.unwrap()];
            assert!(case != "rotation" || before.contains("exited: success=true code=0"));
            assert_eq!(output.matches(RESET).count(), 1, "{case}: {output:?}");
            assert!(before.contains(RESET), "{case}: {output:?}");
        } else {
            assert!(!output.contains("\x1b[?2026l"), "{case}: {output:?}");
        }
    }
}

#[cfg(target_os = "linux")]
fn report_pty_case(
    case: &str,
    env: &aida_core::exec_context::Environment,
    exe: &std::path::Path,
    name: &str,
    state: impl Fn() -> Vec<u8>,
) {
    use crate::agent_rotation::{
        write_report_stop, ReportStopEvidence, REFUSE_REPORT_PIN, REPORT_BEFORE_SPAWN, REPORT_POLL,
    };
    use crate::gate::seat_authority as authority;
    use std::io::{BufRead, Write};
    use std::os::{fd::AsRawFd, unix::process::ExitStatusExt};
    use std::process::Command;

    if case == "bind" {
        let root = crate::find_project_root().unwrap();
        let binary = agent_registry::AgentBinaryIdentity::new("test".into(), "test".into());
        agent_registry::touch_session_start_agent(&root, &root, Some("native"), &binary).unwrap();
        return;
    }
    if env.var("REPORT_PTY_CHILD").is_err() && case != "unmanaged" {
        crate::launch_sequence::creator_tests::run_checked_fixture(|_| {
            let mut command = Command::new(exe);
            command
                .args(["--exact", name, "--nocapture"])
                .env("REPORT_PTY_CHILD", "1");
            command
        });
    }
    // This subprocess stands in for single-threaded CLI startup.
    unsafe { crate::launch_sequence::retain_report_pipe(env) };
    let (ready, ready_writer) = std::io::pipe().unwrap();
    let (release_reader, release) = std::io::pipe().unwrap();
    let proc_fd = |fd| format!("/proc/{}/fd/{fd}", std::process::id());
    let ready_fd = proc_fd(ready_writer.as_raw_fd());
    let release_fd = proc_fd(release_reader.as_raw_fd());
    let mut fx = fixture("");
    // A real repository: an empty .git makes the launch refuse an unreadable default branch.
    assert!(crate::test_git::git_command()
        .args(["init", "-q"])
        .arg(&fx.project)
        .status()
        .unwrap()
        .success());
    let mut plan = plan(&fx.project, None);
    #[rustfmt::skip]
    let _env_guard = (case == "overlap").then(|| {
        (plan.role, plan.seat) = (Some("implementer".into()), Some("codex".into()));
        let mut env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_HOME", None), ("AIDA_USER", Some("report-tester")), (authority::GRANT_ENV, None)]);
        env.set_key(authority::GRANT_ENV, authority::test_support::mint_grant_for(&fx.project, "report-tester", "advisor", &["implementer"]));
        env
    });
    if case == "subdir" {
        plan.launch_cwd = fx.project.join("nested");
        // Let the wrong-root mutation start polling and reach the release below.
        std::fs::create_dir_all(plan.launch_cwd.join(".aida")).unwrap();
    }
    fx.binary.set_file_name("codex");
    let on_term = if case == "kill" { ":" } else { "exit 0" };
    crate::test_exec::write_executable(
        &fx.binary,
        crate::test_exec::codex_probe_script(format!(
            r#"#!/bin/sh
[ "$1" != --version ] || {{ echo 'codex-cli 0.50.0'; exit 0; }}
trap 'touch "$AIDA_PROJECT_ROOT/term-receipt"; {on_term}' TERM
stty raw -echo < /dev/tty || exit 9
BUG_2896_LAUNCH=report-bind '{}' --exact '{name}' > bind.log 2>&1 || exit 9
echo spawn >> generations.log
# Redirect the compound command so an interrupted read cannot exit the worker.
{{
    printf '%s\n' "${{AIDA_REPORT_STOP-unset}}" > '{ready_fd}'
    while :; do read -r go && exit 0; done
}} < '{release_fd}'
"#,
            exe.display()
        )),
    );
    let ready = std::io::BufReader::new(ready);
    let mut selector = String::new();
    let before = state();
    let paired = matches!(case, "turn" | "overlap");
    let ended = paired || matches!(case, "zero" | "chmod" | "kill" | "old" | "subdir");
    let mut unmanaged = Some((ready, release));
    let decision = if case == "unmanaged" {
        assert_eq!(env.var("AIDA_REPORT_STOP").unwrap(), "inherited");
        None
    } else {
        let (mut ready, mut release) = unmanaged.take().unwrap();
        let root = fx.project.clone();
        let request = root.join(".aida/next-spec.json");
        let row = case.to_owned();
        let foreign = matches!(case, "identity" | "thread");
        let defer = paired || matches!(case, "old" | "missing");
        if row == "old" {
            let old = request.clone();
            REPORT_BEFORE_SPAWN.set(Some(Box::new(move || std::fs::write(old, "old").unwrap())));
        }
        let publish = |root: &std::path::Path, launch, overlap| {
            let record = ReportStopEvidence {
                version: 1,
                launch,
                session: "native".into(),
                received: chrono::Utc::now(),
            };
            write_report_stop(root, &record).unwrap();
            if overlap {
                let writer = crate::seat_rotation::HandoffWriter {
                    handle: Some(HANDLE.into()),
                    native_session_id: Some("native".into()),
                    generation: Some(1),
                    final_: false,
                    snapshot_owner: None,
                    rotation_run: None,
                };
                publish_rotation_handoff(root, "codex", &writer);
                crate::presence::stamp_turn_clock(Some("native"), false, chrono::Utc::now());
                #[rustfmt::skip]
                let _expired = authority::test_support::rewrite_grant(&authority::current_grant_id().unwrap(), |g| g.expires_at = chrono::Utc::now());
            }
        };
        let (ack, decision) = std::sync::mpsc::channel();
        let mut first = true;
        let mut follow = None;
        let mut next_request = paired;
        REFUSE_REPORT_PIN.set(row == "refused");
        REPORT_POLL.replace(Some(Box::new(move |pidfd| {
            assert_eq!(pidfd.is_none(), row == "refused");
            if let Some(id) = follow.take() {
                let new_turn = std::mem::take(&mut next_request);
                if new_turn || row == "old" {
                    let replacement =
                        tempfile::NamedTempFile::new_in(request.parent().unwrap()).unwrap();
                    std::fs::write(replacement.path(), "malformed").unwrap();
                    replacement.persist(&request).unwrap();
                }
                if new_turn {
                    follow = Some(id);
                    return;
                }
                if paired || row == "old" {
                    publish(&root, id, false);
                } else {
                    release.write_all(b"go\n").unwrap();
                    if matches!(row.as_str(), "subdir" | "clock-fifo" | "chmod") {
                        return;
                    }
                }
            } else if std::mem::take(&mut first) {
                assert_ne!(ready.read_line(&mut selector).unwrap(), 0);
                let id = selector.trim().parse().unwrap();
                #[rustfmt::skip]
                let _ = crate::presence::stamp_turn_clock(Some("native"), false, chrono::DateTime::UNIX_EPOCH);
                if foreign {
                    let mut entries = agent_registry::load_active_entries(&root);
                    assert_eq!(entries.len(), 1);
                    let (_, mut entry) = entries.pop().unwrap();
                    if row == "identity" {
                        let mut identity = entry.process_identity().unwrap();
                        identity.starttime = identity.starttime.checked_add(1).unwrap();
                        entry.pid_start = Some(identity.legacy().start);
                    } else {
                        entry.native_session_id = Some("other-native".into());
                    }
                    agent_registry::write_entry(&root, &entry).unwrap();
                }
                if !defer || paired {
                    std::fs::write(&request, "malformed").unwrap();
                }
                if row == "late" {
                    release.write_all(b"go\n").unwrap();
                    let mut fd = libc::pollfd {
                        fd: pidfd.unwrap().as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1);
                    assert_ne!(fd.revents & libc::POLLIN, 0);
                }
                publish(&root, id, row == "overlap");
                if row == "chmod" {
                    use std::os::unix::fs::PermissionsExt;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    std::fs::set_permissions(&request, std::fs::Permissions::from_mode(0o400))
                        .unwrap();
                }
                if row == "clock-fifo" {
                    let clock = crate::presence::turn_clock_dir().unwrap().join("native.toml");
                    std::fs::remove_file(&clock).unwrap();
                    assert!(Command::new("mkfifo").arg(clock).status().unwrap().success());
                }
                if row == "turn" {
                    crate::presence::stamp_turn_clock(Some("native"), false, chrono::Utc::now());
                }
                // The next checkpoint runs after the monitor checks the published Stop.
                if foreign || defer {
                    follow = Some(id);
                    return;
                }
                if matches!(row.as_str(), "subdir" | "clock-fifo" | "chmod") {
                    follow = Some(id);
                }
                if row == "refused" {
                    release.write_all(b"go\n").unwrap();
                }
            } else {
                let _ = paired.then(|| release.write_all(b"go\n").unwrap());
                return;
            }
            ack.send(()).unwrap();
        })));
        Some(decision)
    };
    let on_spawn = || {
        if let Some((mut ready, mut release)) = unmanaged {
            let mut selector = String::new();
            assert_ne!(ready.read_line(&mut selector).unwrap(), 0);
            release.write_all(b"go\n").unwrap();
            assert_eq!(selector.trim(), "unset", "unexpected report selector");
        }
    };
    let status = if paired {
        let outcome = supervise(&fx, plan, &mut |_| panic!("unexpected relaunch"));
        assert_eq!(generations(&fx).len(), 1);
        let RotationOutcome::Exited(status) = outcome else {
            panic!("unexpected cancellation")
        };
        status
    } else {
        #[rustfmt::skip]
        let exit = run_agent_generation(
            &fx.binary, &codex_config(), &plan, None, &[], None,
            false, false, None, None, on_spawn,
        ).unwrap();
        assert_eq!(exit.report_stop, ended, "{case}: report cause");
        exit.status
    };
    if let Some(decision) = decision {
        assert_eq!(decision.try_recv(), Ok(()), "{case}: poll acknowledgement");
    }
    assert_eq!(
        status.into_raw(),
        if case == "kill" { libc::SIGKILL } else { 0 }
    );
    assert_eq!(state() == before, ended, "{case}: saved modes");
    assert_eq!(fx.project.join("term-receipt").exists(), ended);
    assert!(!std::fs::read_dir(fx.project.join(".aida"))
        .unwrap()
        .any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("report-stop-")
        }));
}

#[cfg(target_os = "linux")]
fn publish_rotation_handoff(
    root: &std::path::Path,
    seat: &str,
    writer: &crate::seat_rotation::HandoffWriter,
) {
    let hook = |event, notice| {
        let payload =
            serde_json::json!({"session_id": writer.native_session_id, "hook_event_name": event});
        crate::agent_rotation::hook_turn(root, seat, &payload.to_string(), notice, writer).unwrap();
    };
    hook("UserPromptSubmit", true);
    crate::seat_rotation::write_handoff_by(root, seat, "again", chrono::Utc::now(), writer)
        .unwrap();
    hook("Stop", false);
}

// STORY-HOME-1054 S1a-2 r1: run_rotating_agent's Antigravity branch, with a
// real `sh` child standing in for agy. `bind` writes the binding the
// generation's first hook records; `handoff` logs a note of this generation.
// trace:STORY-4089 | ai:claude
// trace:STORY-4089 | ai:codex
const AGY: &str = r#"#!/bin/sh
case "$1" in --version) echo "agy 1.0.0"; exit 0;; esac
gen="$AIDA_ROTATION_GENERATION"
run="$AIDA_ROTATION_RUN"
d="$AIDA_PROJECT_ROOT/.aida/handoff/$AIDA_ROTATION_SEAT"
mkdir -p "$d"
echo "gen=$gen" >> "$AIDA_PROJECT_ROOT/generations.log"
bind() { printf %s "$1" > "$d/.rotation-$AIDA_AGENT_NAME-$gen.$run.conversation"; }
handoff() {
  ts=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  printf '<!-- seat handoff: seat=%s written=%s handle=%s -->\nx\n' "$AIDA_ROTATION_SEAT" "$ts" "$AIDA_AGENT_NAME" > "$d/gen$gen.md"
  sid=""
  [ -n "$1" ] && sid=$(printf ',"native_session_id":"%s"' "$1")
  printf '{"ts":"%s","seat":"%s","event":"handoff","path":".aida/handoff/%s/gen%s.md","handle":"%s","generation":%s,"rotation_run":"%s"%s}\n' \
    "$ts" "$AIDA_ROTATION_SEAT" "$AIDA_ROTATION_SEAT" "$gen" "$AIDA_AGENT_NAME" "$gen" "$run" "$sid" >> "$d/log.jsonl"
}
A=966fe5a3-3e60-4e79-9ab6-77be144878a2
"#;

fn supervise_agy(fx: &Fixture, body: &str) -> usize {
    crate::test_exec::write_executable(&fx.binary, &format!("{AGY}{body}"));
    let plan = AgentLaunchPlan {
        seat: Some("advisor".into()),
        native_session_id: None,
        ..plan(&fx.project, None)
    };
    let config = AgentLaunchConfig {
        agent_type: "antigravity",
        binary: "agy",
        default_args: Vec::new(),
        ..codex_config()
    };
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let supervision = Supervision {
        inputs: None,
        policy: quick(),
        on_gap: &mut |_| {},
        tick: &mut || panic!("unexpected relaunch wait"),
    };
    let outcome = run_rotating_agent(
        &fx.binary,
        &config,
        &plan,
        None,
        &[],
        None,
        false,
        false,
        None,
        supervision,
        || {},
    )
    .unwrap();
    assert!(matches!(outcome, RotationOutcome::Exited(status) if status.success()));
    generations(fx).len()
}

/// Generation 1 binds and relaunches. Generation 2 stays unbound even
/// though it writes a handoff after spawn, so it must exit without relaunching.
// trace:STORY-4089 | ai:codex
#[cfg(unix)]
#[test]
fn story_home_1054_s1a2_agy_relaunches_only_from_its_own_generation() {
    let fx = fixture("");
    let body = r#"
case "$gen" in
  1) bind "$A"; handoff "$A" ;;
  2)
    # The handoff fixture timestamps to whole seconds. Cross that boundary
    # so the generic rotation decision would match this generation's note.
    sleep 1
    handoff ''
    ;;
esac
exit 0
"#;
    assert_eq!(supervise_agy(&fx, body), 2, "{:?}", generations(&fx));
}

// trace:STORY-4089 | ai:codex
#[cfg(unix)]
#[test]
fn story_4089_agy_same_conversation_requires_its_own_generation_handoff() {
    let fx = fixture("");
    let body = r#"
case "$gen" in
  1) bind "$A"; handoff "$A" ;;
  2) bind "$A" ;;
esac
exit 0
"#;
    assert_eq!(supervise_agy(&fx, body), 2, "{:?}", generations(&fx));
}

// trace:STORY-4089 | ai:codex
#[cfg(unix)]
#[test]
fn story_4089_agy_ignores_readable_bindings_and_handoffs_from_an_earlier_run() {
    let stale = "966fe5a3-3e60-4e79-9ab6-77be144878a2";
    for action in ["handoff \"$A\"", "bind \"$A\""] {
        let fx = fixture("");
        let old_run = uuid::Uuid::new_v4();
        let writer = crate::seat_rotation::HandoffWriter {
            handle: Some(HANDLE.into()),
            native_session_id: Some(stale.into()),
            generation: Some(1),
            rotation_run: Some(old_run),
            ..Default::default()
        };
        let payload = serde_json::json!({"conversationId": stale}).to_string();
        crate::agent_rotation::bind_hook_conversation(&fx.project, "advisor", &payload, &writer)
            .unwrap();
        let earlier = chrono::Utc::now() - chrono::Duration::minutes(5);
        crate::seat_rotation::write_handoff_by(&fx.project, "advisor", "old", earlier, &writer)
            .unwrap();

        let body = format!("if [ \"$gen\" = 1 ]; then {action}; fi\nexit 0\n");
        assert_eq!(
            supervise_agy(&fx, &body),
            1,
            "{action}: {:?}",
            generations(&fx)
        );
        assert_eq!(
            crate::agent_rotation::bound_conversation(
                &fx.project,
                "advisor",
                HANDLE,
                1,
                Some(old_run)
            )
            .as_deref(),
            Some(stale)
        );
    }
}

// trace:STORY-4089 | ai:codex
#[cfg(unix)]
#[test]
fn story_4089_agy_linked_checkout_shares_one_rotation_root() {
    const HOOK: &str = "AIDA_HOOK_PAYLOAD";
    if let Ok(payload) = aida_core::exec_context::Environment::capture().var(HOOK) {
        let client =
            crate::vendors::agy_rotation::RelayClient(aida_core::vendors::LaunchVendor::Agy);
        crate::status_awaiting::emit_notice_time_line(Some(client), Some("Stop"));
        let rebind = payload.replace("abcdef", "fedcba");
        let _env = crate::test_env::EnvVarsGuard::set(&[(HOOK, &rebind)]);
        crate::status_awaiting::emit_notice_time_line(Some(client), Some("Stop"));
        let body = std::env::current_dir().unwrap().join("note");
        crate::session_misc::session_handoff_seat(
            body.to_str(),
            false,
            None,
            false,
            false,
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        return;
    }

    let mut fx = fixture("");
    let main = fx.project.with_file_name("main");
    std::fs::create_dir(&main).unwrap();
    aida_testkit::test_git::commit_fixture(&main);
    let linked = main.with_file_name("linked");
    let output = aida_testkit::test_git::git_command()
        .current_dir(&main)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&linked)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    fx.project = linked;
    std::fs::create_dir(fx.project.join(".aida")).unwrap();
    std::fs::write(fx.project.join("note"), "carry on").unwrap();
    let exe = crate::aida_bin::current_executable_path().unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let payload = serde_json::json!({"conversationId": "abcdef", "cwd": fx.project});
    let payload = aida_core::work_binding::shell_quote(&payload.to_string());
    let body = format!(
        "if [ \"$gen\" = 1 ]; then {HOOK}={payload} {} --exact {module}::story_4089_agy_linked_checkout_shares_one_rotation_root; else test -f \"$AIDA_ROTATION_HANDOFF\"; fi\n",
        aida_core::work_binding::shell_quote(exe.to_str().unwrap())
    );
    assert_eq!(supervise_agy(&fx, &body), 2);
    // trace:STORY-4089 | ai:codex
    let log =
        std::fs::read_to_string(main.join(".aida/handoff/advisor/binding-refusals.jsonl")).unwrap();
    let records = crate::agent_rotation::read_handoff_log(&main, "advisor");
    assert_eq!(records.len(), 1);
    assert!(
        log.contains("refused to rebind") && log.contains("fedcba"),
        "{log}"
    );
    assert_eq!(records[0].native_session_id.as_deref(), Some("abcdef"));
    assert!(crate::agent_rotation::read_handoff_log(&fx.project, "advisor").is_empty());
}

// trace:STORY-4089 | ai:codex
#[cfg(unix)]
#[test]
fn story_4089_custom_session_start_refuses_a_foreign_rotation_root() {
    const NAME: &str = "story_4089_custom_session_start_refuses_a_foreign_rotation_root";
    if let Ok(event) = aida_core::exec_context::Environment::capture().var("AIDA_HOOK_EVENT") {
        assert_eq!(event, "SessionStart");
        let client =
            crate::vendors::agy_rotation::RelayClient(aida_core::vendors::LaunchVendor::Agy);
        crate::status_awaiting::emit_notice_time_line(Some(client), Some(event));
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("local");
    let foreign = tmp.path().join("foreign");
    for repo in [&local, &foreign] {
        std::fs::create_dir(repo).unwrap();
        aida_testkit::test_git::commit_fixture(repo);
    }
    crate::test_exec::write_executable(
        &local.join("notice"),
        include_str!("../../../aida-core/templates/hooks/aida-mail-notice.sh"),
    );
    let exe = crate::aida_bin::current_executable_path().unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    crate::test_exec::write_executable(
        &tmp.path().join("aida"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = awaiting ] || exit 0\nexec {} --nocapture --exact {module}::{NAME}\n",
            aida_core::work_binding::shell_quote(exe.to_str().unwrap())
        ),
    );
    let payload = serde_json::json!({"conversationId": "abcdef", "cwd": local});
    let out = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf %s \"$1\" | ./notice --event SessionStart --client agy",
            "hook",
        ])
        .arg(payload.to_string())
        .current_dir(&local)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", tmp.path().display()))
        .env("HOME", tmp.path())
        .env("AIDA_SESSION_PROJECT", &foreign)
        .env("AIDA_ROTATION_GENERATION", "2")
        .env("AIDA_ROTATION_SEAT", "advisor")
        .env("AIDA_AGENT_NAME", "agy-advisor-01")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("refused to write"),
        "{out:?}"
    );
    assert!(!foreign.join(".aida").exists());
}

/// Another vendor's rotation leaves a conversation sibling alone.
#[cfg(unix)]
#[test]
fn story_home_1054_s1a2_codex_rotation_keeps_conversation_siblings() {
    let fx = fixture("exit 0\n");
    let sibling = fx.project.join(format!(
        ".aida/handoff/codex/.rotation-{HANDLE}-1.conversation"
    ));
    std::fs::create_dir_all(sibling.parent().unwrap()).unwrap();
    std::fs::write(&sibling, "not-agy").unwrap();
    supervise(&fx, plan(&fx.project, None), &mut |_| {});
    assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "not-agy");
}
