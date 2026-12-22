#[path = "support/test_git.rs"]
mod test_git;

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::Read;
use std::path::Path;

mod support;

// trace:TASK-1325 | ai:codex
// Pin the roster and every child to the same identity. Windows runners may
// provide USERNAME without USER; never substitute a different PTY-only user.
const TEST_USER: &str = "delegation-test";
const SESSION_ENV: &[&str] = &[
    "AIDA_SESSION_GRANT",
    "AIDA_SESSION_ROLE",
    "AIDA_AGENT_NAME",
    "AIDA_AGENT_TYPE",
    "AIDA_HEADLESS",
];

fn command(bin: &str, home: &Path, repo: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(bin);
    for key in SESSION_ENV {
        cmd.env_remove(key);
    }
    cmd.env("HOME", home)
        .env("AIDA_USER", TEST_USER)
        .current_dir(repo);
    cmd
}

fn tty_command(bin: &str, home: &Path, repo: &Path) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(bin);
    for key in SESSION_ENV {
        cmd.env_remove(key);
    }
    cmd.env("HOME", home);
    cmd.env("AIDA_USER", TEST_USER);
    cmd.cwd(repo);
    cmd
}

/// `aida role enter advisor [extra_args...]` with the terminal as stdin and
/// stderr. On Unix its stdout is redirected to `out`, as
/// `eval "$(aida role enter ...)"` captures it; elsewhere no secret is minted,
/// so stdout stays the terminal.
#[cfg(unix)]
fn role_enter_tty_command(
    bin: &str,
    home: &Path,
    repo: &Path,
    out: &Path,
    extra_args: &str,
) -> CommandBuilder {
    let mut cmd = tty_command("sh", home, repo);
    cmd.arg("-c");
    cmd.arg(format!(
        "exec \"$0\" role enter advisor {extra_args} > \"$1\""
    ));
    cmd.arg(bin);
    cmd.arg(out);
    cmd
}

#[cfg(not(unix))]
fn role_enter_tty_command(
    bin: &str,
    home: &Path,
    repo: &Path,
    _out: &Path,
    extra_args: &str,
) -> CommandBuilder {
    let mut cmd = tty_command(bin, home, repo);
    cmd.arg("role");
    cmd.arg("enter");
    cmd.arg("advisor");
    for arg in extra_args.split_whitespace() {
        cmd.arg(arg);
    }
    cmd
}

fn extract_grant_id(eval_out: &Path, pty_output: &str) -> String {
    let eval_text = std::fs::read_to_string(eval_out).unwrap_or_default();
    for line in eval_text.lines().chain(pty_output.lines()) {
        if let Some((_, rest)) = line.split_once("export AIDA_SESSION_GRANT='") {
            if let Some((id, _)) = rest.split_once('\'') {
                return id.to_string();
            }
        }
    }
    String::new()
}

fn run_role_enter_tty(bin: &str, home: &Path, repo: &Path, extra_args: &str) -> (String, String) {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    // stdin and stderr are the terminal; stdout goes where `eval "$(...)"`
    // sends it, never the terminal (it carries the grant's session-key
    // secret, BUG-1934). trace:BUG-1934 | ai:claude
    let eval_out = home.join(format!(
        "role-enter-{}.out",
        if extra_args.is_empty() {
            "default"
        } else {
            "explicit"
        }
    ));
    let cmd = role_enter_tty_command(bin, home, repo, &eval_out, extra_args);

    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    drop(pair.master);

    let mut output = String::new();
    reader.read_to_string(&mut output).unwrap();

    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "TTY role enter ({extra_args}) failed: {status:?}\n{output}"
    );
    let grant_id = extract_grant_id(&eval_out, &output);
    assert!(
        !grant_id.is_empty(),
        "could not find AIDA_SESSION_GRANT in pty output: {output}"
    );
    (grant_id, output)
}

fn setup_repo(home: &Path, repo: &Path) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::create_dir_all(repo).unwrap();
    test_git::git_command()
        .args(["init", "-q", "-b", "main"])
        .current_dir(repo)
        .status()
        .unwrap();
    test_git::git_command()
        .args(["config", "user.email", "you@example.com"])
        .current_dir(repo)
        .status()
        .unwrap();
    test_git::git_command()
        .args(["config", "user.name", "Your Name"])
        .current_dir(repo)
        .status()
        .unwrap();
    test_git::git_command()
        .args(["commit", "-q", "--allow-empty", "-m", "init"])
        .current_dir(repo)
        .status()
        .unwrap();

    // trace:BUG-2017 | ai:codex — explicit positive HOME fixture.
    test_git::enroll_synthetic_home(repo);
    let bin = env!("CARGO_BIN_EXE_aida");
    let init = command(bin, home, repo)
        .args(["init", "--no-skills", "--no-hooks", "--no-agent-config"])
        .env("AIDA_HEADLESS", "1")
        .output()
        .unwrap();
    assert!(init.status.success(), "init failed: {init:?}");

    support::ensure_seat_for(home, repo, TEST_USER, "advisor", &[]);
}

#[test]
fn test_task_1597_delegation_prompt_and_recovery_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    setup_repo(&home, &repo);

    let bin = env!("CARGO_BIN_EXE_aida");

    // 1. Headless no-prompt check
    let headless = command(bin, &home, &repo)
        .arg("role")
        .arg("enter")
        .arg("advisor")
        .env("AIDA_HEADLESS", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8(headless.stderr).unwrap();
    assert!(
        !headless.status.success(),
        "should exit with non-zero status in headless"
    );
    assert!(
        !stderr.contains("Include it in the TTY-issued delegation set?"),
        "should not prompt headless"
    );

    // 2. TTY role enter advisor uses roster-intersected default delegations
    // without an interactive prompt (STORY-HOME-1112).
    // trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
    let (default_grant_id, default_output) = run_role_enter_tty(bin, &home, &repo, "");
    assert!(
        !default_output.contains("Include it in the TTY-issued delegation set?"),
        "default delegations must not prompt interactively: {default_output}"
    );
    assert!(
        default_output.contains("delegating: advisor (default)"),
        "stderr should echo effective default delegations: {default_output}"
    );
    let default_grant_json: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            home.join(".aida")
                .join("session-grants")
                .join(format!("{default_grant_id}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        default_grant_json["delegable_seats"],
        serde_json::json!(["advisor"]),
        "default delegations must intersect with the user's roster"
    );

    // 2b. TTY role enter advisor --no-delegate issues an empty delegation set
    // and preserves the recovery hint on sub-launch failure.
    let (grant_id, no_del_output) = run_role_enter_tty(bin, &home, &repo, "--no-delegate");
    assert!(
        no_del_output.contains("delegating: none"),
        "stderr should echo empty delegation: {no_del_output}"
    );
    let no_del_grant_json: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            home.join(".aida")
                .join("session-grants")
                .join(format!("{grant_id}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        no_del_grant_json["delegable_seats"],
        serde_json::json!([]),
        "--no-delegate must clear default delegations"
    );

    let added = command(bin, &home, &repo)
        .args([
            "add", "--type", "task", "--title", "test", "--status", "approved",
        ])
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", &grant_id)
        .output()
        .unwrap();
    assert!(added.status.success(), "add failed: {added:?}");

    let sub = command(bin, &home, &repo)
        .arg("questions")
        .arg("clarify")
        .arg("TASK-1") // The first spec added above
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", &grant_id)
        .output()
        .unwrap();

    let sub_stderr = String::from_utf8(sub.stderr).unwrap();
    let sub_stdout = String::from_utf8(sub.stdout).unwrap();
    println!("sub_stderr: {}\nsub_stdout: {}", sub_stderr, sub_stdout);
    assert!(sub_stdout.contains("does not delegate `advisor`"));

    // 3. Managed agent with TTY gets immediate refusal, no prompt
    let pty_system2 = native_pty_system();
    let pair2 = pty_system2
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd2 = tty_command(bin, &home, &repo);
    cmd2.arg("role");
    cmd2.arg("enter");
    cmd2.arg("advisor");
    cmd2.env("AIDA_AGENT_NAME", "codex");

    let mut child2 = pair2.slave.spawn_command(cmd2).unwrap();
    drop(pair2.slave);

    let mut reader2 = pair2.master.try_clone_reader().unwrap();
    // we don't need to write to it because it should immediately refuse
    let mut output2 = String::new();
    reader2.read_to_string(&mut output2).unwrap();

    let status2 = child2.wait().unwrap();
    assert!(!status2.success(), "should exit with non-zero status");
    assert!(
        !output2.contains("Include it in the TTY-issued delegation set?"),
        "should not prompt managed agents: {output2}"
    );
    assert!(
        output2.contains("AIDA-managed agent sessions cannot issue direct TTY grants"),
        "should show the managed agent refusal message: {output2}"
    );

    assert!(sub_stdout.contains("aida role enter advisor --delegate-seat advisor"));
}
