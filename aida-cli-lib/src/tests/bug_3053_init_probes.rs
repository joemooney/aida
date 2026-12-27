// trace:BUG-3053 | ai:codex
use super::*;
use std::{fs, io::Write, path::Path, process::Command, time::Duration};

const HANG: &str = "exec sleep 600";
const SLOW: &str = "if [ ! -f first ]; then touch first; exec sleep 600; fi";
const SHORT: Duration = Duration::from_millis(250);

fn fake(root: &Path, name: &str, script: &str) {
    crate::test_exec::write_executable(
        &root.join(name),
        format!("#!/bin/sh\necho \"$1\" >> \"{name}.calls\"\n{script}\n"),
    );
}

fn calls(root: &Path, name: &str) -> usize {
    fs::read_to_string(root.join(format!("{name}.calls")))
        .unwrap()
        .lines()
        .count()
}

#[cfg(unix)]
fn child(root: &Path, exe: &Path, args: &[&str]) -> String {
    let output = Command::new("sh")
        .args(["-c", "export PATH=\"$PWD:$PATH\"; exec \"$@\"", "sh"])
        .arg(exe)
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.org")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.org")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Scaffold agent support for:"), "{stdout}");
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn short_bound() {
    // Only the exact child has this fixture in its working directory.
    if Path::new("probe-case").exists() {
        let selection = resolve_init_agent_selection_for_root(Path::new("."), None, SHORT).unwrap();
        fs::write("selected", selection.names().join(",")).unwrap();
        return;
    }
    for (programs, expected, note) in [
        (vec![], "claude,codex,antigravity", None),
        (vec![("claude", SLOW), ("codex", "exit 1")], "claude", None),
        (
            vec![("claude", HANG), ("codex", HANG), ("agy", HANG)],
            "claude,codex,antigravity",
            None,
        ),
        (
            vec![
                ("claude", "exit 0"),
                ("agy", HANG),
                ("antigravity", "exit 0"),
            ],
            "claude,antigravity",
            None,
        ),
        (
            vec![("claude", "exit 0"), ("agy", HANG), ("antigravity", HANG)],
            "claude",
            Some("aida init --agent 'claude,antigravity'"),
        ),
        (
            vec![("claude", "exit 0"), ("codex", HANG)],
            "claude,codex",
            None,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("probe-case"), "").unwrap();
        if expected == "claude,codex" {
            fs::create_dir(root.join(".aida")).unwrap();
            fs::write(
                root.join(".aida/agents.toml"),
                "[agents]\nvendor = ' Codex '\n",
            )
            .unwrap();
        }
        for (name, script) in &programs {
            fake(root, name, script);
        }
        let stderr = child(
            root,
            &crate::test_exec::current_test_runner(),
            &[
                "--exact",
                concat!(module_path!(), "::short_bound")
                    .strip_prefix("aida_cli_lib::")
                    .unwrap(),
                "--nocapture",
            ],
        );
        assert_eq!(fs::read_to_string(root.join("selected")).unwrap(), expected);
        for (name, script) in programs {
            assert_eq!(
                calls(root, name),
                if script == HANG || script == SLOW {
                    2
                } else {
                    1
                },
                "{name}"
            );
        }
        assert_eq!(
            stderr.matches("did not answer").count(),
            usize::from(note.is_some()),
            "{stderr}"
        );
        if let Some(command) = note {
            assert!(stderr.contains(command), "{stderr}");
        }
    }
}

#[test]
fn missing_is_attempted_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = fs::File::create(dir.path().join("attempts")).unwrap();
    let result = retry_version_probe(|| {
        writeln!(log, "attempt").unwrap();
        probe_version_silent(dir.path().join("absent").as_os_str(), SHORT)
    });
    assert_eq!(result, Some(false));
    assert_eq!(
        fs::read_to_string(dir.path().join("attempts")).unwrap(),
        "attempt\n"
    );
}

#[test]
fn legacy_warning() {
    if Path::new("release(v2)").exists() {
        assert!(matches!(
            crate::bounded_process::probe_version_within("release(v2)", VERSION_PROBE_TIMEOUT),
            VersionProbe::TimedOut
        ));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    fake(dir.path(), "release(v2)", HANG);
    let stderr = child(
        dir.path(),
        &crate::test_exec::current_test_runner(),
        &[
            "--exact",
            "init_cmd::bug_3053_init_probes::legacy_warning",
            "--nocapture",
        ],
    );
    assert_eq!(
        stderr.trim(),
        "Note: `release(v2)` did not answer --version within 5s; treating it as unavailable."
    );
    assert_eq!(
        crate::cast_recording::shell_quote("release(v2)"),
        "'release(v2)'"
    );
}

#[test]
fn init_reports_once_and_reinit_preserves_the_selection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fake(root, "claude", "exit 0");
    fake(root, "agy", HANG);
    let cli = crate::test_exec::matching_aida_cli();
    let stderr = child(
        root,
        &cli,
        &["init", "--git-init", "--footprint", "full", "--no-hooks"],
    );
    assert_eq!(stderr.matches("did not answer").count(), 1, "{stderr}");
    assert!(
        stderr.contains("agy did not answer --version twice within 5s, so antigravity is left out of the suggested agents"),
        "{stderr}"
    );
    assert_eq!(calls(root, "agy"), 2);
    let command = "aida init --agent 'claude,antigravity'";
    assert!(stderr.contains(command), "{stderr}");
    assert_eq!(
        read_enabled_agent_selection(root).unwrap().names(),
        ["claude"]
    );
    let args = command.strip_prefix("aida ").unwrap();
    let stderr = child(
        root,
        Path::new("/bin/sh"),
        &[
            "-c",
            &format!("exec \"$1\" {args}"),
            "sh",
            cli.to_str().unwrap(),
        ],
    );
    assert!(stderr.contains("already initialized"), "{stderr}");
    assert_eq!(
        read_enabled_agent_selection(root).unwrap().names(),
        ["claude"]
    );
    let path = root.join(".aida/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        config.replace(
            "enabled = [\"claude\"]",
            "enabled = [\"claude\", \"antigravity\"]",
        ),
    )
    .unwrap();
    assert_eq!(
        read_enabled_agent_selection(root).unwrap().names(),
        ["claude", "antigravity"]
    );
}

#[test]
fn mcp_retries_and_reports_double_timeout() {
    for (script, registered) in [(SLOW, true), (HANG, false)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fake(
            root,
            "codex",
            &format!("if [ \"$1\" = --version ]; then {script}; fi"),
        );
        let stderr = child(
            root,
            &crate::test_exec::matching_aida_cli(),
            &[
                "init",
                "--git-init",
                "--footprint",
                "full",
                "--no-hooks",
                "--agent",
                "codex",
                "--with-mcp",
            ],
        );
        assert_eq!(
            stderr
                .matches("The Codex MCP server was not registered.")
                .count(),
            usize::from(!registered),
            "{stderr}"
        );
        let log = fs::read_to_string(root.join("codex.calls")).unwrap();
        assert_eq!(log.matches("--version").count(), 2, "{log}");
        assert_eq!(
            log.matches("mcp").count(),
            if registered { 2 } else { 0 },
            "{log}"
        );
    }
}
