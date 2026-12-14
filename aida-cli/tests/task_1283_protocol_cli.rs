#![cfg(target_os = "linux")]

//! Black-box coverage for the protocol CLI surfaces introduced by STORY-1221.
//! These tests deliberately execute the binary so Clap dispatch, distributed
//! store discovery, lease discovery, and user-visible output are all covered.
// trace:TASK-1283 | ai:codex

#[path = "support/test_git.rs"]
mod test_git;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

// STORY-1473 / ADR-66: env roles confer no authority; advisor-gated setup
// steps ride a validated seat grant.
mod support;

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn git(repo: &Path, args: &[&str]) {
    let status = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(
        status.success(),
        "git {args:?} failed in {}",
        repo.display()
    );
}

// trace:BUG-1563 | ai:claude
// Hermetic-env root cause: this suite spawns the real `aida` binary, and
// `Command` inherits the calling process's *entire* environment unless told
// otherwise — `env_remove`/`env` only ever add or subtract individual keys.
// A developer shell that has run `aida dev activate` carries AIDA_DEV_*,
// AIDA_PERMISSION_MODE, a real USER, etc.; none of that exists in CI. Most
// of those vars are inert here, but "inert today" is not a property the
// compiler checks, and BUG-1563's own history (a 1s notice-watchdog racing
// a real-store read, masquerading first as sibling-agent lock contention
// and then as a dirty working tree before the actual deadline bug was
// found — see BUG-1563 comments) is a case study in how load- and
// environment-shaped flakes get misdiagnosed when the only local signal is
// "it failed here and passed in CI". A clean, isolated rerun in this repo
// did not reproduce that failure, which is consistent with the deadline
// race already being closed for this test via AIDA_TEST_NOTICE_DEADLINE_MS
// below (BUG-1567) rather than with an env-leakage cause — but there is no
// reason for this suite to keep depending on whichever AIDA_* vars happen
// to be unset in whoever's shell runs it next. `env_clear()` plus an
// explicit allowlist makes "what env the binary sees" part of the test
// itself instead of an ambient fact about the caller's shell.
fn aida(repo: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.current_dir(repo).env_clear();
    // PATH is the one ambient value we must keep: `aida` shells out to a
    // real `git` for worktree/session operations, and `git` is resolved via
    // PATH inside the spawned process.
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("HOME", home)
        // Fixed, non-ambient identity so `USER`-derived owner/attribution
        // fields are the same on every machine and in CI, never the real
        // developer's login name.
        .env("USER", "aida-protocol-test")
        .env("AIDA_TELEMETRY", "0")
        // These assertions exercise the human protocol notice. Pin the format
        // so CI's non-TTY auto-selection cannot silently switch them to TOON.
        .env("AIDA_OUTPUT_FORMAT", "human")
        .env("NO_COLOR", "1");
    // Everything else (AIDA_HEADLESS, AIDA_SESSION_ID, AIDA_SESSION_ROLE,
    // AIDA_USER, AIDA_DEV_*, AIDA_PERMISSION_MODE, ...) is absent by
    // construction now; individual tests still `.env(...)` in the specific
    // values they need (e.g. AIDA_SESSION_ID once a lease exists).
    // These fixtures own all relevant processes inside their test namespace.
    // trace:BUG-2450 | ai:codex
    cmd.env("AIDA_TRUST_PID_NAMESPACE", "1");
    cmd
}

fn run(mut cmd: Command, label: &str) -> Output {
    let out = cmd.output().unwrap_or_else(|e| panic!("run {label}: {e}"));
    assert!(
        out.status.success(),
        "{label} failed ({:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

// trace:STORY-4089 | ai:codex
#[test]
fn story_home_1054_rotation_relays_finish_before_grant_and_mail() {
    use aida_core::mailbox::{write_local_message_with_deliveries, Message};
    use aida_core::mailbox_delivery::{binding_dir_components, binding_file_name, DeliverySidecar};
    use aida_core::proc_identity::{registry_wire_id, ProcIdentity};
    use serde_json::{json, Value};
    use std::fs;

    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let pre = include_str!(
        "../../aida-cli-lib/src/tests/fixtures/story_home_1054/agy-hook-PreInvocation.json"
    );
    let stop =
        include_str!("../../aida-cli-lib/src/tests/fixtures/story_home_1054/agy-hook-Stop.json");
    // trace:STORY-4089 | ai:codex
    let in_checkout = |fixture: &str| {
        let mut payload: Value = serde_json::from_str(fixture).unwrap();
        payload["cwd"] = json!(p.repo);
        payload
    };
    let mut mixed = in_checkout(pre);
    let pre = mixed.to_string();
    let stop = in_checkout(stop).to_string();
    let session = mixed["conversationId"].as_str().unwrap().to_owned();
    let grant = support::grant_seat_for(&p.home, &p.repo, "aida-protocol-test", "advisor", &[]);
    let stamp = p.home.join(format!(".aida/turn-clock/grant-{grant}.toml"));
    let now = chrono::Utc::now();

    // Use a session with a native-ID fallback so even malformed input can
    // claim this fixture's mail if dispatch reaches the store.
    let process = ProcIdentity::capture(std::process::id()).unwrap();
    let agents = p.repo.join(".aida/agents");
    fs::create_dir_all(agents.join("handles")).unwrap();
    let row = toml::toml! {
        id = (registry_wire_id("fixture-reader"))
        agent_type = "codex"
        pid = (i64::from(process.pid))
        pid_start = (process.legacy().start)
        pid_namespace = (process.pidns_inode as i64)
        name = "fixture-reader"
        role = "advisor"
        native_session_id = (session.as_str())
        started_at = (now.to_rfc3339())
        last_active_at = (now.to_rfc3339())
        worktree_path = (p.repo.to_str().unwrap())
        source = "manual-register"
    };
    fs::write(agents.join("fixture-reader.toml"), row.to_string()).unwrap();
    let recipient = uuid::Uuid::new_v4().to_string();
    fs::write(
        agents.join("handles/fixture-reader.toml"),
        format!("handle = 'fixture-reader'\nrecipient_id = '{recipient}'\nregistry_id = 'fixture-reader'\n"),
    )
    .unwrap();
    let message: Message = serde_json::from_value(json!({
        "id": "queued-fixture", "thread_id": "queued-fixture", "from": "sender",
        "to": {"kind": "agent", "agent": "advisor"}, "timestamp": now.timestamp_millis(),
        "body": "queued fixture"
    }))
    .unwrap();
    let delivery = DeliverySidecar::queued(&message.id, "advisor", message.timestamp);
    write_local_message_with_deliveries(&p.repo, &message, Some(&delivery)).unwrap();
    let binding = binding_dir_components(true)
        .iter()
        .fold(p.repo.join(".git"), |path, part| path.join(part))
        .join(binding_file_name(&delivery.deliveries[0].delivery_id));

    let transcript = p.home.join("transcript.jsonl");
    fs::write(
        &transcript,
        r#"{"message":{"usage":{"input_tokens":400000}}}"#,
    )
    .unwrap();
    mixed["session_id"] = json!(session);
    mixed["transcript_path"] = json!(transcript);
    let mixed_payload = mixed.to_string();
    mixed["hook_event_name"] = json!("Stop");
    let mixed_stop_key = mixed.to_string();
    let rotation = p
        .repo
        .join(".aida/handoff/advisor/.rotation-fixture-reader-1.json");
    let notice = |event: &str, payload: &str, relay: bool| {
        let mut cmd = aida(&p.repo, &p.home);
        cmd.args(["awaiting", "--notice"])
            .env("AIDA_TEST_NOTICE_DEADLINE_MS", "0")
            .env("AIDA_HOOK_EVENT", event)
            .env("AIDA_HOOK_PAYLOAD", payload)
            .env("AIDA_SESSION_GRANT", &grant)
            .env("AIDA_SESSION_ROLE", "advisor")
            .env("AIDA_AGENT_NAME", "fixture-reader")
            .env("AIDA_ROTATION_GENERATION", "1")
            .env("CODEX_THREAD_ID", &session);
        if relay {
            cmd.args(["--client", "agy"]);
        }
        run(cmd, event)
    };
    for (event, fixture) in [("PreInvocation", pre.as_str()), ("Stop", stop.as_str())] {
        // Arm a turn and write its handoff first, so a Stop that ignored
        // the refusal would stamp this turn's boundary.
        // trace:STORY-4089 | ai:claude
        let armed = (event == "Stop").then(|| {
            let turn = json!({"session": session, "notice": now - chrono::Duration::minutes(1), "boundary": null});
            fs::create_dir_all(rotation.parent().unwrap()).unwrap();
            fs::write(&rotation, turn.to_string()).unwrap();
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["session", "handoff", "--write", "-"])
                .env("AIDA_SESSION_ROLE", "advisor")
                .env("AIDA_AGENT_NAME", "fixture-reader")
                .env("AIDA_ROTATION_GENERATION", "1")
                .env("CODEX_THREAD_ID", &session);
            handoff_from(cmd, "armed handoff");
            turn.to_string()
        });
        for (payload, refusal) in [
            (fixture, ""),
            (mixed_payload.as_str(), "carries snake_case keys"),
            (mixed_stop_key.as_str(), "carries snake_case keys"),
            ("", "is not a JSON object"),
            (r#"{"conversationId":"abc"#, "is not a JSON object"),
            ("[]", "is not a JSON object"),
        ] {
            let out = notice(event, payload, true);
            assert!(
                !binding.exists(),
                "{event} claimed pending mail: {}",
                text(&out)
            );
            assert!(
                !stamp.exists(),
                "{event} stamped the grant turn: {}",
                text(&out)
            );
            match &armed {
                None => assert!(!rotation.exists(), "{event} armed rotation: {}", text(&out)),
                Some(turn) => assert_eq!(
                    &fs::read_to_string(&rotation).unwrap(),
                    turn,
                    "{event} {payload:?} stamped the armed turn: {}",
                    text(&out)
                ),
            }
            let expected = if refusal.is_empty() {
                String::new()
            } else {
                format!("Seat rotation: off for this session: the Antigravity hook payload {refusal}.\n")
            };
            assert_eq!(String::from_utf8(out.stdout).unwrap(), expected, "{event}");
        }
    }

    fs::remove_file(&rotation).unwrap();
    // An ordinary notice proves the same fixtures can arm rotation, stamp
    // this bound grant and claim this very delivery.
    let generic = json!({"session_id": session, "transcript_path": transcript});
    let control = notice("UserPromptSubmit", &generic.to_string(), false);
    assert!(stamp.is_file(), "grant stamp control: {}", text(&control));
    assert!(binding.is_file(), "mail claim control: {}", text(&control));
    assert!(rotation.is_file(), "rotation control: {}", text(&control));
}

/// Run `aida session handoff --write -` with a body on stdin.
// trace:STORY-4089 | ai:claude
fn handoff_from(mut cmd: Command, label: &str) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"carry on").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{label}: {}", text(&out));
    out
}

/// STORY-HOME-1054 S1a-2: the agy generation's first hook binds its
/// conversation; its tool-shell handoff carries exactly that id.
// trace:STORY-4089 | ai:claude
#[test]
fn story_home_1054_s1a2_agy_shell_handoff_carries_the_bound_conversation() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let pre = include_str!(
        "../../aida-cli-lib/src/tests/fixtures/story_home_1054/agy-hook-PreInvocation.json"
    );
    let bound = "966fe5a3-3e60-4e79-9ab6-77be144878a2";
    let agy = |generation: &str| {
        let mut cmd = aida(&p.repo, &p.home);
        cmd.env("AIDA_AGENT_TYPE", "antigravity")
            // trace:STORY-4089 | ai:codex
            .env("AIDA_ROTATION_RUN", ROTATION_RUN)
            .env("AIDA_ROTATION_SEAT", "advisor")
            .env("AIDA_AGENT_NAME", "agy-advisor-01")
            .env("AIDA_ROTATION_GENERATION", generation)
            .env("AIDA_TEST_NOTICE_DEADLINE_MS", "0");
        cmd
    };
    let hook = |payload: &str| {
        // trace:STORY-4089 | ai:codex
        let mut payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        payload["cwd"] = serde_json::json!(p.repo);
        let mut cmd = agy("1");
        cmd.args(["awaiting", "--notice", "--client", "agy"])
            .env("AIDA_HOOK_EVENT", "PreInvocation")
            .env("AIDA_HOOK_PAYLOAD", payload.to_string());
        run(cmd, "agy hook")
    };
    hook(pre);
    let rebind = hook(&pre.replace(bound, "0123abcd-0000-4000-8000-000000000000"));
    assert!(
        text(&rebind).contains("refused to rebind"),
        "{}",
        text(&rebind)
    );
    let binding = p.repo.join(format!(
        ".aida/handoff/advisor/.rotation-agy-advisor-01-1.{ROTATION_RUN}.conversation"
    ));
    assert_eq!(fs_read(&binding), bound);
    // A decoy session variable is never the agy handoff's id.
    for (generation, expected) in [("1", Some(bound)), ("2", None)] {
        let mut cmd = agy(generation);
        cmd.args(["session", "handoff", "--write", "-"])
            .env("CLAUDE_CODE_SESSION_ID", "decoy");
        handoff_from(cmd, "agy shell handoff");
        let log = fs_read(&p.repo.join(".aida/handoff/advisor/log.jsonl"));
        let last: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(last["native_session_id"].as_str(), expected, "{log}");
    }
}

/// S1a-2 r1: the installed agy Stop relay (the scaffolded hook config, run
/// by `sh`) binds a generation that no earlier hook bound.
// trace:STORY-4089 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn story_home_1054_s1a2_installed_stop_relay_binds_the_generation() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let hooks: serde_json::Value = serde_json::from_str(include_str!(
        "../../aida-core/templates/antigravity-hooks.json"
    ))
    .unwrap();
    let stop = hooks["aida-rotation-turn"]["Stop"][0]["command"]
        .as_str()
        .unwrap();
    let payload =
        include_str!("../../aida-cli-lib/src/tests/fixtures/story_home_1054/agy-hook-Stop.json");
    // trace:STORY-4089 | ai:codex
    run_agy_relay(&p, stop, payload, Some(ROTATION_RUN), None);
    let binding = p.repo.join(format!(
        ".aida/handoff/advisor/.rotation-agy-advisor-01-2.{ROTATION_RUN}.conversation"
    ));
    assert_eq!(fs_read(&binding), "966fe5a3-3e60-4e79-9ab6-77be144878a2");
}

// trace:STORY-4089 | ai:codex
#[test]
fn story_4089_scaffolded_session_start_binds_in_its_checkout() {
    use aida_core::scaffolding::codex_hooks::scaffold_antigravity_hooks;

    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let foreign = p.repo.with_file_name("foreign");
    std::fs::create_dir(&foreign).unwrap();
    git(&foreign, &["init", "-q"]);
    scaffold_antigravity_hooks(&p.repo, false).unwrap();
    let hooks: serde_json::Value =
        serde_json::from_str(&fs_read(&p.repo.join(".agents/hooks.json"))).unwrap();
    let start = hooks["aida-mail-notice"]["SessionStart"][0]["command"]
        .as_str()
        .unwrap();
    let payload = include_str!(
        "../../aida-cli-lib/src/tests/fixtures/story_home_1054/agy-hook-SessionStart.json"
    );
    let id: serde_json::Value = serde_json::from_str(payload).unwrap();
    let state = p.repo.join(".aida/handoff/advisor");
    run_agy_relay(&p, start, payload, Some(ROTATION_RUN), Some(&foreign));
    let name = ".rotation-agy-advisor-01-2";
    assert_eq!(
        fs_read(&state.join(format!("{name}.{ROTATION_RUN}.conversation"))),
        id["conversationId"].as_str().unwrap()
    );
    assert!(!foreign.join(".aida/handoff").exists());

    let legacy = state.join(format!("{name}.conversation"));
    run_agy_relay(&p, start, payload, Some("invalid"), None);
    assert!(!legacy.exists());
    run_agy_relay(&p, start, payload, None, None);
    assert_eq!(fs_read(&legacy), id["conversationId"].as_str().unwrap());
    let mut cmd = aida(&p.repo, &p.home);
    cmd.args(["session", "handoff", "--write", "-"])
        .env("AIDA_AGENT_TYPE", "antigravity")
        .env("AIDA_ROTATION_SEAT", "advisor")
        .env("AIDA_AGENT_NAME", "agy-advisor-01")
        .env("AIDA_ROTATION_GENERATION", "2");
    handoff_from(cmd, "legacy supervised handoff");
    let log = fs_read(&state.join("log.jsonl"));
    let record: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(record["native_session_id"], id["conversationId"]);
    assert!(record.get("rotation_run").is_none());
}

// trace:STORY-4089 | ai:codex
#[cfg(target_os = "linux")]
fn run_agy_relay(
    p: &Project,
    command: &str,
    payload: &str,
    run: Option<&str>,
    inherited: Option<&Path>,
) {
    // trace:STORY-4089 | ai:codex — replace the redacted harness cwd.
    let mut payload: serde_json::Value = serde_json::from_str(payload).unwrap();
    payload["cwd"] = serde_json::json!(p.repo);
    // The hermetic env of `aida()`, with the built binary first on PATH.
    let base = aida(&p.repo, &p.home);
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command]).current_dir(&p.repo).env_clear();
    for (key, value) in base.get_envs() {
        cmd.env(key, value.unwrap_or_default());
    }
    let bin = Path::new(env!("CARGO_BIN_EXE_aida")).parent().unwrap();
    let path = base
        .get_envs()
        .find(|(k, _)| *k == "PATH")
        .and_then(|(_, v)| v);
    let path = format!(
        "{}:{}",
        bin.display(),
        path.unwrap_or_default().to_string_lossy()
    );
    if let Some(run) = run {
        cmd.env("AIDA_ROTATION_RUN", run);
    }
    if let Some(inherited) = inherited {
        cmd.env("AIDA_SESSION_PROJECT", inherited);
    }
    cmd.env("PATH", path)
        .env("AIDA_ROTATION_SEAT", "advisor")
        .env("AIDA_AGENT_NAME", "agy-advisor-01")
        .env("AIDA_ROTATION_GENERATION", "2")
        .env("AIDA_TEST_NOTICE_DEADLINE_MS", "0");
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
}

// trace:STORY-4089 | ai:codex
const ROTATION_RUN: &str = "712bc173-5237-46f9-ada3-f86c1703be05";

fn fs_read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

struct Project {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    home: PathBuf,
}

impl Project {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        let repo = root.join("repo");
        let home = root.join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
        test_git::enroll_synthetic_home(&repo);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Protocol Test"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        // trace:BUG-2450 | ai:codex — cleanup requires remote commit coverage.
        let origin = repo.parent().unwrap().join("origin.git");
        git(&repo, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "origin", "main"]);
        run(
            {
                let mut cmd = aida(&repo, &home);
                cmd.args([
                    "init",
                    "--no-skills",
                    "--no-hooks",
                    "--no-agent-config",
                    "--no-roles",
                ]);
                cmd
            },
            "aida init",
        );
        std::fs::write(
            repo.join(".aida/config.toml"),
            "[agents]\nenabled = [\"codex\"]\n",
        )
        .unwrap();
        Self {
            _temp: temp,
            repo,
            home,
        }
    }

    fn add(&self, kind: &str, title: &str) -> String {
        let out = run(
            {
                let mut cmd = aida(&self.repo, &self.home);
                // ADR-66: `--mode` is an advisor-authority write; carry a
                // validated advisor seat grant for the fixed test identity.
                // trace:STORY-1473 | ai:claude
                let grant = support::ensure_seat_for(
                    &self.home,
                    &self.repo,
                    "aida-protocol-test",
                    "advisor",
                    &[],
                )
                .expect("fixture repo is initialized");
                cmd.env("AIDA_SESSION_ROLE", "advisor")
                    .env("AIDA_SESSION_GRANT", grant)
                    .args([
                        "add",
                        "--type",
                        kind,
                        "--status",
                        "approved",
                        "--mode",
                        "operator",
                        "--title",
                        title,
                        "--description",
                        "## Acceptance\n- fixture acceptance",
                    ]);
                if kind == "spike" {
                    cmd.arg("--no-human-only");
                }
                cmd
            },
            "aida add",
        );
        String::from_utf8_lossy(&out.stdout)
            .split(|c: char| c.is_whitespace() || c == ',')
            .find(|token| {
                token.starts_with("SPIKE-")
                    || token.starts_with("BUG-")
                    || token.starts_with("STORY-")
            })
            .unwrap_or_else(|| panic!("no spec id in {}", text(&out)))
            .to_string()
    }
}

fn assert_pickup_block(output: &str, kind: &str) {
    let heading = format!("protocol: {kind} [META-");
    let start = output
        .find(&heading)
        .unwrap_or_else(|| panic!("missing {heading:?} in:\n{output}"));
    let block = output[start..].split("\n\n").next().unwrap();
    assert!(
        block.contains("META-"),
        "protocol must cite its META row:\n{block}"
    );
    assert!(
        block.to_ascii_lowercase().contains("spec acceptance"),
        "missing precedence label:\n{block}"
    );
    assert!(
        block.lines().count() <= 42,
        "pickup protocol exceeded the 40-line body cap:\n{block}"
    );
}

#[test]
fn pickup_commands_dispatch_and_render_protocols_before_acceptance() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let spike = p.add("spike", "queue work protocol fixture");
    let bug = p.add("bug", "do protocol fixture");
    let story = p.add("story", "worktree protocol fixture");

    let queue = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args([
                "queue",
                "work",
                &spike,
                "--no-launch",
                "--no-human",
                "--no-pull",
            ]);
            cmd
        },
        "queue work",
    );
    let queue_text = text(&queue);
    assert_pickup_block(&queue_text, "spike");
    assert!(queue_text.contains("lane:research"));

    let do_out = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["do", &bug, "--mode", "operator"]);
            cmd
        },
        "do",
    );
    assert_pickup_block(&text(&do_out), "bug");

    let enter = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["worktree", "enter", &story]);
            cmd
        },
        "worktree enter",
    );
    assert_pickup_block(&text(&enter), "story");
}

// BUG-1563: this test failed locally and passed in CI at the same sha under
// the same `cargo test --workspace --no-fail-fast` command. The eventual
// root cause (recorded on BUG-1563) was NOT the working tree, and NOT
// cross-process lock contention with sibling agents (both were seriously
// investigated and eliminated with evidence) — it was `arm_notice_deadline`
// in aida-cli-lib/src/lib.rs, a 1s fail-open watchdog on the per-turn
// notice (BUG-1239) that raced this test's real-store lease lookup under
// load. That race is why the assertion below overrides
// AIDA_TEST_NOTICE_DEADLINE_MS to 0 (BUG-1567): this test owns the
// lease-lifecycle contract, not the watchdog's latency contract, so the
// deadline must not be able to turn a correct reminder into an empty,
// successful response. Separately, and defensively rather than as the
// traced cause, the `aida()` helper above now `env_clear()`s and allowlists
// the spawned binary's environment so a developer's `aida dev activate`
// shell (AIDA_DEV_*, AIDA_PERMISSION_MODE, a real USER, ...) can never
// silently diverge this suite's behavior from CI's clean environment.
#[test]
fn awaiting_notice_tracks_real_lease_through_session_end() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let bug = p.add("bug", "notice lifecycle fixture");

    let before = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["awaiting", "--notice"]);
            cmd
        },
        "awaiting before lease",
    );
    assert!(!text(&before).contains("protocol: bug [META-"));

    let enter = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["worktree", "enter", &bug]);
            cmd
        },
        "worktree enter for notice",
    );
    let shell = String::from_utf8_lossy(&enter.stdout);
    let worktree = shell
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("cd '")
                .and_then(|s| s.strip_suffix('\''))
        })
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("no worktree cd payload in:\n{shell}"));
    let session_id = shell
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("export AIDA_SESSION_ID='")
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or_else(|| panic!("no session id export in:\n{shell}"));

    // `worktree enter` is itself a short-lived child process. In a Docker
    // executor its creator PID cannot be resolved back through the runner's
    // process tree, so explicitly attach the still-live test harness to the
    // real lease before exercising notice and session-end behavior.
    let lease_path = p
        .repo
        .join(".aida/sessions")
        .join(format!("{session_id}.toml"));
    let mut lease = std::fs::OpenOptions::new()
        .append(true)
        .open(&lease_path)
        .unwrap_or_else(|e| panic!("open lease {}: {e}", lease_path.display()));
    writeln!(lease, "active_pid = {}", std::process::id()).unwrap();

    // BUG-1569 red-first control: an unrelated unreadable object makes the old
    // backend.load() lookup fail (and silently omit the protocol line). A
    // targeted lookup must not inspect it. Leave git HEAD unchanged so the
    // already-current cache remains a valid index of canonical objects.
    let poison_dir = p.repo.join(".aida-store/objects/BUG/999");
    std::fs::create_dir_all(&poison_dir).unwrap();
    std::fs::write(poison_dir.join("BUG-999999.yaml"), "not: [valid yaml").unwrap();

    let held = run(
        {
            let mut cmd = aida(&worktree, &p.home);
            cmd.env("AIDA_SESSION_ID", session_id)
                // BUG-1567: this test owns the lease-lifecycle contract, not
                // the watchdog's latency contract. Disable the test-injected
                // deadline so scheduler/filesystem load cannot silently turn
                // a correct reminder into an empty, successful response.
                .env("AIDA_TEST_NOTICE_DEADLINE_MS", "0")
                .args(["awaiting", "--notice"]);
            cmd
        },
        "awaiting with lease",
    );
    assert!(
        text(&held).contains("protocol: bug [META-"),
        "{}",
        text(&held)
    );

    // trace:BUG-2490 | ai:codex — session end syncs pending objects; the
    // invalid read-only probe must not be offered to the commit boundary.
    std::fs::remove_file(poison_dir.join("BUG-999999.yaml")).unwrap();

    run(
        {
            let mut cmd = aida(&worktree, &p.home);
            cmd.env("AIDA_SESSION_ID", session_id).args([
                "session",
                "end",
                session_id,
                "--yes",
                "--skip-ci",
            ]);
            cmd
        },
        "session end",
    );
    let after = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.env("AIDA_SESSION_ID", session_id)
                .args(["awaiting", "--notice"]);
            cmd
        },
        "awaiting after session end",
    );
    assert!(
        !text(&after).contains("protocol: bug [META-"),
        "{}",
        text(&after)
    );
}

#[test]
fn awaiting_notice_does_not_read_an_open_stdin_pipe() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let mut child = aida(&p.repo, &p.home)
        .args(["awaiting", "--notice"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn awaiting --notice");
    // Keep the writer alive without sending data or EOF. Before BUG-1239 the
    // child drained non-TTY stdin and remained blocked here indefinitely.
    // trace:BUG-1239 | ai:codex
    let _held_open = child.stdin.take().expect("piped stdin");
    let started = Instant::now();
    let contract_budget = Duration::from_secs(2);
    // Give the test harness one extra second to reap and diagnose a late child,
    // while separately asserting the command met its two-second contract. This
    // avoids a scheduler race exactly at the assertion/kill boundary.
    let reap_deadline = started + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait().expect("poll awaiting --notice") {
            let elapsed = started.elapsed();
            assert!(status.success(), "awaiting --notice failed: {status}");
            assert!(
                elapsed < contract_budget,
                "awaiting --notice exceeded its two-second budget: {elapsed:?}"
            );
            let stdout = child.stdout.take().expect("piped stdout");
            let output = std::io::read_to_string(stdout).expect("read notice stdout");
            assert!(
                output.starts_with("Current date/time:"),
                "notice did not emit its fail-open time line: {output:?}"
            );
            break;
        }
        if Instant::now() >= reap_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "awaiting --notice remained alive for {:?} with an open stdin pipe",
                started.elapsed()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn protocol_seed_dispatch_adds_four_and_is_idempotent() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let store = p.repo.join(".aida-store");
    let mut protocol_files = Vec::new();
    fn files_below(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files_below(&path, files);
            } else {
                files.push(path);
            }
        }
    }
    let mut object_files = Vec::new();
    files_below(&store.join("objects"), &mut object_files);
    for path in object_files {
        let body = std::fs::read_to_string(&path).unwrap();
        if [
            "protocol:story",
            "protocol:task",
            "protocol:decision",
            "protocol:doc",
        ]
        .iter()
        .any(|tag| body.contains(tag))
        {
            protocol_files.push(path);
        }
    }
    assert_eq!(
        protocol_files.len(),
        4,
        "expected four removable protocol rows"
    );
    for path in &protocol_files {
        std::fs::remove_file(path).unwrap();
    }
    git(&store, &["add", "-u"]);
    git(
        &store,
        &["commit", "-q", "-m", "test: remove four protocols"],
    );

    let first = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["protocol", "seed"]);
            cmd
        },
        "protocol seed first",
    );
    assert!(
        text(&first).contains("seeded 4 missing type protocol(s)"),
        "{}",
        text(&first)
    );
    let second = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["protocol", "seed"]);
            cmd
        },
        "protocol seed second",
    );
    assert!(
        text(&second).contains("seeded 0 missing type protocol(s)"),
        "{}",
        text(&second)
    );
}

// trace:BUG-2490 | ai:codex
#[test]
fn bug_2490_doctor_reports_conflict_file_without_aborting() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Project::new();
    let path = p.repo.join(".aida-store/objects/BUG/999/BUG-999999.yaml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "<<<<<<< Updated upstream\ntitle: one\n=======\ntitle: two\n>>>>>>> Stashed changes\n",
    )
    .unwrap();
    let report = run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["doctor", "check", "store-objects", "--json"]);
            cmd
        },
        "doctor reports conflict object",
    );
    let report: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    let findings = report["findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| f["category"] == "store-objects"
            && f["id"].as_str().unwrap().contains("BUG-999999.yaml")
            && f["summary"].as_str().unwrap().contains("conflict markers")
            && f["action"].as_str().unwrap().contains("BUG-999999.yaml")),
        "{report}"
    );
    // A different category also continues with the damaged object present.
    run(
        {
            let mut cmd = aida(&p.repo, &p.home);
            cmd.args(["doctor", "check", "parent-tag-drift", "--json"]);
            cmd
        },
        "doctor continues other category",
    );
    assert!(std::fs::read_to_string(path).unwrap().contains("<<<<<<<"));
}
