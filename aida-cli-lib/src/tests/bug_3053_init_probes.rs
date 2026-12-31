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
fn child_command(root: &Path, exe: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "export PATH=\"$PWD:$PATH\"; exec \"$@\"", "sh"])
        .arg(exe)
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.org")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.org");
    cmd
}

#[cfg(unix)]
fn child(root: &Path, exe: &Path, args: &[&str]) -> String {
    let output = child_command(root, exe, args).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Scaffold agent support for:"), "{stdout}");
    String::from_utf8(output.stderr).unwrap()
}

// trace:BUG-3146 | ai:codex
fn init(root: &Path, args: &[&str]) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    child_command(root, Path::new("/usr/bin/timeout"), &["-s", "KILL", "20"])
        .arg(crate::test_exec::matching_aida_cli())
        .arg("init")
        .args(args)
        .env("HOME", home.path())
        .output()
        .unwrap()
}

fn snapshot(root: &Path, format: &str) -> Vec<String> {
    let mut find = child_command(root, Path::new("find"), &[".", "-printf", format]);
    let output = find.output().unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let mut lines: Vec<_> = text.lines().map(String::from).collect();
    lines.sort();
    lines
}

#[test]
fn bug_3146_pipes() {
    let start = std::time::Instant::now();
    for (setup, ignore, pipe) in [
        (false, ".gitignore", ".gitignore"),
        (false, ".aida/.gitignore", ".aida/.gitignore"),
        (false, ".gitignore", "target"),
        (true, ".gitignore", ".gitignore"),
        (true, ".aida/.gitignore", ".aida/.gitignore"),
        (true, ".gitignore", "target"),
    ] {
        let tmp = crate::test_git::submodule::repo();
        let root = tmp.path();
        if setup {
            assert!(init(root, &["--footprint", "minimal"]).status.success());
        } else if ignore != ".gitignore" {
            fs::create_dir(root.join(".aida")).unwrap();
        }
        if setup && ignore == ".gitignore" {
            fs::remove_file(root.join(ignore)).unwrap();
        }
        let name = std::ffi::CString::new(root.join(pipe).as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a live C string in the private fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        if pipe != ignore {
            std::os::unix::fs::symlink(pipe, root.join(ignore)).unwrap();
        }
        let before = snapshot(root, "%p %y %s %T@ %l\\n");
        for args in [&[][..], &["--refresh"]] {
            eprintln!(
                "setup={setup} ignore={ignore} pipe={pipe} {args:?} elapsed={:?}",
                start.elapsed()
            );
            let output = init(root, args);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains(&format!("{ignore} is a pipe, not a file")));
            assert_eq!(snapshot(root, "%p %y %s %T@ %l\\n"), before);
        }
    }
    eprintln!("pipes took {:?}", start.elapsed());
}

#[test]
fn bug_3146_ordinary() {
    let start = std::time::Instant::now();
    for case in ["missing", "file", "link", "broken", "folder"] {
        let tmp = crate::test_git::submodule::repo();
        let root = tmp.path();
        let file = root.join(".gitignore");
        match case {
            "file" => fs::write(&file, "keep\n").unwrap(),
            "link" => fs::write(root.join("target"), "keep\n").unwrap(),
            "folder" => fs::create_dir(&file).unwrap(),
            _ => {}
        }
        if matches!(case, "link" | "broken") {
            std::os::unix::fs::symlink("target", &file).unwrap();
        }
        eprintln!("case={case} elapsed={:?}", start.elapsed());
        let output = init(root, &["--footprint", "minimal"]);
        assert_eq!(output.status.code(), Some(i32::from(case == "folder")));
        if case == "file" {
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("\nAIDA initialized ✓\n"), "{text}");
            let written = fs::read_to_string(&file).unwrap();
            assert!(written.starts_with("keep\n\n# AIDA distributed store"));
            assert!(written.contains("\n.aida/*\n"), "{written}");
            let again = init(root, &["--footprint", "minimal"]);
            assert_eq!(again.status.code(), Some(0));
            let text = String::from_utf8(again.stderr).unwrap();
            assert!(text.contains("AIDA distributed mode is already initialized"));
            assert_eq!(fs::read_to_string(&file).unwrap(), written);
        }
        let mut names = snapshot(root, "%p\\n");
        names.retain(|p| !p.starts_with("./.git/") && !p.starts_with("./.aida-store/"));
        let target = matches!(case, "link" | "broken");
        assert_eq!(names.last().unwrap() == "./target", target);
        names.retain(|p| p != "./target");
        let expected = if case == "folder" {
            ". ./.aida-store ./.git ./.gitignore"
        } else {
            ". ./.aida ./.aida-store ./.aida/cache-db ./.aida/cache-db/cache.db \
             ./.aida/capabilities.local.toml ./.aida/config.toml ./.git ./.gitignore"
        };
        assert_eq!(names.join(" "), expected, "{case}");
    }
    eprintln!("ordinary took {:?}", start.elapsed());
}

// trace:BUG-3146 | ai:claude
#[test]
fn bug_3146_null_device() {
    for (setup, ignore, device) in [
        (false, ".gitignore", "/dev/null"),
        (false, ".aida/.gitignore", "/dev/null"),
        (true, ".gitignore", "/dev/null"),
        (true, ".aida/.gitignore", "/dev/null"),
        (false, ".gitignore", "/dev/zero"),
    ] {
        let tmp = crate::test_git::submodule::repo();
        let root = tmp.path();
        let file = root.join(ignore);
        if setup {
            assert!(init(root, &["--footprint", "minimal"]).status.success());
            let _ = fs::remove_file(&file);
        }
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(device, &file).unwrap();
        let output = init(root, &["--footprint", "minimal"]);
        let text = String::from_utf8_lossy(&output.stdout);
        let null = device == "/dev/null";
        assert_eq!(output.status.code(), Some(i32::from(!null)), "{output:?}");
        assert_eq!(text.contains(" is a device, not a file"), !null, "{text}");
        assert_eq!(fs::read_link(&file).unwrap(), Path::new(device));
    }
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
