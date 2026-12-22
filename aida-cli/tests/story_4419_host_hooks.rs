// Real `aida agent new` integration test for STORY-4419 host lifecycle hooks.
#![cfg(unix)]
// trace:STORY-4419 | ai:antigravity

mod support;
#[path = "support/test_git.rs"]
mod test_git;

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const USER: &str = "story-4419-user";

fn chmod(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

fn write_exec(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
    chmod(path, 0o755);
}

#[test]
fn real_agent_new_registers_before_hooks_propagates_nonzero_exit_and_scrubs_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let b = tmp.path().canonicalize().unwrap();
    let (repo, home, bin, log) = (b.join("r"), b.join("h"), b.join("b"), b.join("l"));
    for d in [&repo, &home, &bin] {
        std::fs::create_dir_all(d).unwrap();
    }
    chmod(&home, 0o700);
    let claude =
        "#!/bin/sh\n[ \"$1\" = --version ] && { echo '2.1.0 (Claude Code)'; exit 0; }\nsleep 0.2\n";
    let vendor = bin.join("claude");
    write_exec(&vendor, &format!("{claude}exit 42\n"));
    write_exec(&bin.join("gh"), "#!/bin/sh\nexit 1\n");
    for line in [
        "init -q -b main",
        "config user.email t@t.t",
        "config user.name t",
        "commit -q --allow-empty -m init",
    ] {
        let mut g = test_git::git_command();
        assert!(g
            .current_dir(&repo)
            .args(line.split_whitespace())
            .status()
            .unwrap()
            .success());
    }
    test_git::enroll_synthetic_home(&repo);
    let cap = aida_core::exec_context::Environment::capture();
    let sys_p = cap
        .get("PATH")
        .unwrap_or_else(|| OsStr::new("/usr/bin:/bin"));
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(sys_p))).unwrap();
    let run = |extra: &[(&str, &str)], args: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_aida"));
        c.env_clear()
            .current_dir(&repo)
            .env("HOME", &home)
            .env("AIDA_HOME", &home)
            .env("PATH", &path);
        for (k, v) in [("AIDA_USER", USER), ("AIDA_TELEMETRY", "0")]
            .into_iter()
            .chain(extra.iter().copied())
        {
            c.env(k, v);
        }
        c.args(args.split_whitespace()).output().unwrap()
    };
    assert!(run(
        &[("AIDA_HEADLESS", "1")],
        "init --no-skills --no-hooks --no-agent-config --no-roles"
    )
    .status
    .success());
    std::fs::write(
        repo.join(".aida/config.toml"),
        "[agents]\nenabled = [\"claude\"]\n",
    )
    .unwrap();
    let grant = support::ensure_seat_for(&home, &repo, USER, "advisor", &["implementer"]).unwrap();

    for rel in ".config .config/aida .config/aida/hooks .config/aida/hooks/agent-launch.d .config/aida/hooks/agent-exit.d".split_whitespace() {
        let d = home.join(rel);
        std::fs::create_dir_all(&d).unwrap();
        chmod(&d, 0o755);
    }
    let g = aida_core::launch_policy::GRANT_ENV;
    let hooks = home.join(".config/aida/hooks");
    let lsh = format!(
        "#!/bin/sh\nreg=no\ngrep -qs \"pid = $AIDA_AGENT_PID\" \"$AIDA_PROJECT_ROOT/.aida/agents/\"*.toml && reg=yes\n\
         printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s\\n' \"$AIDA_HOOK_EVENT\" \"$reg\" \"$AIDA_AGENT_TYPE\" \"$AIDA_AGENT_ROLE\" \
         \"${{AIDA_AGENT_SEAT:-}}\" \"$AIDA_AGENT_PID\" \"${{AIDA_AGENT_EXIT_CODE:-}}\" \"${{HERDR_PANE_ID:-}}\" \
         \"${{{g}:-}}\" \"${{ANTHROPIC_API_KEY:-}}\" >> '{}'\n", log.display()
    );
    let esh = format!(
        "#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s|%s|%s|%s\\n' \"$AIDA_HOOK_EVENT\" \"$AIDA_AGENT_TYPE\" \"$AIDA_AGENT_ROLE\" \
         \"${{AIDA_AGENT_SEAT:-}}\" \"$AIDA_AGENT_PID\" \"${{AIDA_AGENT_EXIT_CODE:-}}\" \"${{HERDR_PANE_ID:-}}\" \
         \"${{{g}:-}}\" \"${{ANTHROPIC_API_KEY:-}}\" >> '{}'\n", log.display()
    );
    for (event, record, tail) in [
        ("agent-launch", &lsh, "exit 11"),
        ("agent-exit", &esh, "sleep 30"),
    ] {
        let second = format!(
            "#!/bin/sh\necho '{event}-second' >> '{}'\n{tail}\n",
            log.display()
        );
        write_exec(&hooks.join(format!("{event}.d/20-second")), &second);
        write_exec(&hooks.join(format!("{event}.d/10-rec")), record);
    }
    write_exec(&repo.join(".aida/hooks/agent-launch.d/10-project"), &lsh);

    let mut env = vec![
        (g, grant.as_str()),
        ("ANTHROPIC_API_KEY", "sk-ant-x"),
        ("HERDR_PANE_ID", "pane-4419"),
    ];
    let agent_new = "agent new claude --role implementer --seat seat-4419";
    let out = run(&env, agent_new);
    assert_eq!(
        out.status.code(),
        Some(42),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 4, "{body:?}");
    let pid = lines[0].split('|').nth(5).unwrap();
    assert_eq!(
        lines[0],
        format!("agent-launch|yes|claude|implementer|seat-4419|{pid}||pane-4419||")
    );
    assert_eq!(
        lines[2],
        format!("agent-exit|claude|implementer|seat-4419|{pid}|42|pane-4419||")
    );
    assert_eq!(lines[1], "agent-launch-second");
    assert_eq!(lines[3], "agent-exit-second");

    std::fs::remove_file(&log).unwrap();
    env.push(("AIDA_NO_HOOKS", "1"));
    assert_eq!(run(&env, agent_new).status.code(), Some(42));
    assert!(!log.exists(), "AIDA_NO_HOOKS must suppress both events");

    env.pop();
    write_exec(&vendor, &format!("{claude}exit 0\n"));
    let out = run(&env, agent_new);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let body = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<_> = body.lines().collect();
    assert_eq!(lines.len(), 4, "{body:?}");
    assert!(lines[2].ends_with("|0|pane-4419||"), "{body:?}");
}
