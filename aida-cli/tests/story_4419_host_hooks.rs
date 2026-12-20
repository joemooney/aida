// Real `aida agent new` binary integration test for STORY-4419 host lifecycle hooks.
#![cfg(unix)]
// trace:STORY-4419 | ai:antigravity

#[path = "support/test_git.rs"]
mod test_git;

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const TEST_USER: &str = "story-4419-user";

fn scrubbed(name: &str) -> bool {
    name.starts_with("AIDA_")
        || name.starts_with("CODEX_")
        || name == "CLAUDECODE"
        || name.starts_with("CLAUDE_CODE")
}

fn git(repo: &Path, args: &[&str]) {
    let out = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?} failed: {out:?}");
}

fn path_env(bin: &Path) -> std::ffi::OsString {
    std::env::join_paths(
        std::iter::once(bin.to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn real_agent_new_registers_before_launch_hook_propagates_nonzero_exit_and_scrubs_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let repo: PathBuf = base.join("repo");
    let home: PathBuf = base.join("home");
    let bin: PathBuf = base.join("bin");
    let hooks: PathBuf = base.join("hooks");
    let log: PathBuf = base.join("hooks.log");
    for dir in [&repo, &home, &bin, &hooks] {
        std::fs::create_dir_all(dir).unwrap();
    }

    // Fake claude answers `--version`, briefly stays alive while the launch hook
    // inspects the registry, and exits with a non-zero status code (42).
    write_executable(
        &bin.join("claude"),
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '2.1.0 (Claude Code)'; exit 0; fi\nsleep 0.2\nexit 42\n",
    );
    write_executable(&bin.join("gh"), "#!/bin/sh\nexit 1\n");

    git(&repo, &["init", "-q", "-b", "main"]);
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let mut init = Command::new(env!("CARGO_BIN_EXE_aida"));
    for (name, _) in std::env::vars() {
        if scrubbed(&name) {
            init.env_remove(name);
        }
    }
    let init = init
        .current_dir(&repo)
        .env("HOME", &home)
        .env("AIDA_HOME", &home)
        .env("AIDA_USER", TEST_USER)
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_HEADLESS", "1")
        .env("PATH", path_env(&bin))
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");

    std::fs::write(
        repo.join(".aida/config.toml"),
        "[agents]\nenabled = [\"claude\"]\n",
    )
    .unwrap();
    let grant = support::ensure_seat_for(&home, &repo, TEST_USER, "advisor", &["implementer"])
        .expect("grant created");

    write_executable(
        &hooks.join("agent-launch.d/10-record"),
        &format!(
            "#!/bin/sh\n\
             reg=no\n\
             if grep -qs \"pid = $AIDA_AGENT_PID\" \"$AIDA_PROJECT_ROOT/.aida/agents/\"*.toml 2>/dev/null; then reg=yes; fi\n\
             printf '%s|registered=%s|%s|%s|%s|%s|%s|%s|grant=%s|key=%s\\n' \
               \"$AIDA_HOOK_EVENT\" \"$reg\" \"$AIDA_AGENT_TYPE\" \"$AIDA_AGENT_ROLE\" \
               \"${{AIDA_AGENT_SEAT:-}}\" \"$AIDA_AGENT_PID\" \"${{AIDA_AGENT_EXIT_CODE:-}}\" \
               \"${{HERDR_PANE_ID:-}}\" \"${{AIDA_SESSION_GRANT:-}}\" \"${{ANTHROPIC_API_KEY:-}}\" \
               >> '{}'\n",
            log.display()
        ),
    );
    write_executable(
        &hooks.join("agent-exit.d/10-record"),
        &format!(
            "#!/bin/sh\n\
             printf '%s|%s|%s|%s|%s|%s|%s|grant=%s|key=%s\\n' \
               \"$AIDA_HOOK_EVENT\" \"$AIDA_AGENT_TYPE\" \"$AIDA_AGENT_ROLE\" \
               \"${{AIDA_AGENT_SEAT:-}}\" \"$AIDA_AGENT_PID\" \"${{AIDA_AGENT_EXIT_CODE:-}}\" \
               \"${{HERDR_PANE_ID:-}}\" \"${{AIDA_SESSION_GRANT:-}}\" \"${{ANTHROPIC_API_KEY:-}}\" \
               >> '{}'\n",
            log.display()
        ),
    );

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    for (name, _) in std::env::vars() {
        if scrubbed(&name) {
            cmd.env_remove(name);
        }
    }
    let out = cmd
        .current_dir(&repo)
        .env("HOME", &home)
        .env("AIDA_HOME", &home)
        .env("AIDA_USER", TEST_USER)
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_SESSION_GRANT", &grant)
        .env("ANTHROPIC_API_KEY", "sk-ant-should-not-leak")
        .env("HERDR_PANE_ID", "pane-4419")
        .env("AIDA_HOOKS_DIR", &hooks)
        .env("PATH", path_env(&bin))
        .args([
            "agent",
            "new",
            "claude",
            "--role",
            "implementer",
            "--seat",
            "seat-4419",
        ])
        .output()
        .unwrap();

    assert_eq!(
        out.status.code(),
        Some(42),
        "agent new must propagate non-zero child exit code 42; stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let body = std::fs::read_to_string(&log).expect("hooks log written");
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "expected launch + exit hook lines: {body:?}"
    );

    let launch_fields: Vec<&str> = lines[0].split('|').collect();
    assert_eq!(launch_fields[0], "agent-launch", "{lines:?}");
    assert_eq!(
        launch_fields[1], "registered=yes",
        "agent must be registered before agent-launch hook runs: {lines:?}"
    );
    assert_eq!(launch_fields[2], "claude", "{lines:?}");
    assert_eq!(launch_fields[3], "implementer", "{lines:?}");
    assert_eq!(launch_fields[4], "seat-4419", "{lines:?}");
    let launched_pid = launch_fields[5];
    assert!(
        launched_pid.parse::<u32>().is_ok(),
        "valid pid expected: {lines:?}"
    );
    assert_eq!(launch_fields[6], "", "no exit code on launch: {lines:?}");
    assert_eq!(launch_fields[7], "pane-4419", "{lines:?}");
    assert_eq!(
        launch_fields[8], "grant=",
        "session grant must be scrubbed from launch hook: {lines:?}"
    );
    assert_eq!(
        launch_fields[9], "key=",
        "credentials must be scrubbed from launch hook: {lines:?}"
    );

    let exit_fields: Vec<&str> = lines[1].split('|').collect();
    assert_eq!(exit_fields[0], "agent-exit", "{lines:?}");
    assert_eq!(exit_fields[1], "claude", "{lines:?}");
    assert_eq!(exit_fields[2], "implementer", "{lines:?}");
    assert_eq!(exit_fields[3], "seat-4419", "{lines:?}");
    assert_eq!(exit_fields[4], launched_pid, "{lines:?}");
    assert_eq!(
        exit_fields[5], "42",
        "non-zero exit code 42 must reach agent-exit hook: {lines:?}"
    );
    assert_eq!(exit_fields[6], "pane-4419", "{lines:?}");
    assert_eq!(
        exit_fields[7], "grant=",
        "session grant must be scrubbed from exit hook: {lines:?}"
    );
    assert_eq!(
        exit_fields[8], "key=",
        "credentials must be scrubbed from exit hook: {lines:?}"
    );
}
