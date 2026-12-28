// trace:BUG-3067 | ai:codex
use super::*;
use aida_core::exec_context::Environment;
use std::{fs, path::Path, process::Command};

const HOOKS: &str = r#"{"hooks":{"PreToolUse":[{"hooks":[
    {"type":"command","command":"./local.sh"},
    {"type":"command","command":"bash \"$top/.codex/hooks/aida-guard.sh\""}
]}]}}"#;

fn trust(path: &Path) -> String {
    format!(
        "[hooks.state]\n{:?} = {{}}\n",
        format!("{}:pre_tool_use:0:0", path.display())
    )
}

fn fixture() -> (tempfile::TempDir, Environment) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(home.join(".codex/config.toml"), "[hooks]\n").unwrap();
    let env = Environment::from_pairs([("HOME".into(), home.into_os_string())]);
    (dir, env)
}

#[test]
fn bug_3067_requires_aida_commands_and_readable_files() {
    let (dir, env) = fixture();
    let root = dir.path();
    let probe = || codex_hook_trust(&env, root, None);
    assert!(probe().is_none());
    fs::create_dir(root.join(".codex")).unwrap();
    let path = root.join(".codex/hooks.json");
    for content in [
        "",
        r#"{"hooks":{}}"#,
        r#"{"hooks":{"Stop":[{"hooks":[
        {"command":"./local.sh","statusMessage":".codex/hooks/aida-guard.sh"}
    ]}]}}"#,
    ] {
        fs::write(&path, content).unwrap();
        assert!(probe().is_none());
    }
    fs::write(&path, HOOKS).unwrap();
    assert!(probe().is_some());
    assert!(codex_hook_trust(&env, root, Some("git-hooks")).is_none());
    let config = root.join("home/.codex/config.toml");
    fs::remove_file(&config).unwrap();
    assert!(probe().is_none());
    fs::create_dir(config).unwrap();
    assert!(probe().is_none());
}

#[test]
fn bug_3067_only_matching_file_keys_suppress_notice() {
    let (dir, env) = fixture();
    let root = dir.path().join("aida");
    fs::create_dir_all(root.join(".codex")).unwrap();
    let path = root.join(".codex/hooks.json");
    fs::write(&path, HOOKS).unwrap();
    let config = dir.path().join("home/.codex/config.toml");
    let probe = || codex_hook_trust(&env, &root, Some("permission-posture"));
    for other in ["other", "aida-web"] {
        fs::write(
            &config,
            trust(&dir.path().join(other).join(".codex/hooks.json")),
        )
        .unwrap();
        assert!(probe().is_some());
    }
    fs::write(&config, trust(&path.with_extension("json.bak"))).unwrap();
    assert!(probe().is_some());
    let sibling = root.join(".codex/hooks.json:archive/.codex/hooks.json");
    fs::write(&config, trust(&sibling)).unwrap();
    assert!(probe().is_some());
    let mut entries = String::from("[hooks.state]\n");
    for i in 0..1000 {
        entries.push_str(&format!(
            "\"/other/{i}/.codex/hooks.json:stop:0:0\" = {{}}\n"
        ));
    }
    fs::write(&config, &entries).unwrap();
    assert!(probe().is_some());
    entries.push_str(trust(&path).strip_prefix("[hooks.state]\n").unwrap());
    fs::write(&config, entries).unwrap();
    assert!(probe().is_none());
}

/// A linked configuration is read; a pipe nobody writes to is not waited for.
// trace:BUG-3067 | ai:claude
#[cfg(unix)]
#[test]
fn bug_3067_config_may_be_a_link_but_not_a_pipe() {
    let (dir, env) = fixture();
    let root = dir.path().to_path_buf();
    fs::create_dir(root.join(".codex")).unwrap();
    let path = root.join(".codex/hooks.json");
    fs::write(&path, HOOKS).unwrap();
    let config = root.join("home/.codex/config.toml");
    fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(root.join("dotfiles.toml"), &config).unwrap();
    fs::write(root.join("dotfiles.toml"), "").unwrap();
    assert!(codex_hook_trust(&env, &root, None).is_some());
    fs::write(root.join("dotfiles.toml"), trust(&path)).unwrap();
    assert!(codex_hook_trust(&env, &root, None).is_none());
    fs::remove_file(root.join("dotfiles.toml")).unwrap();
    let made = Command::new("mkfifo")
        .arg(root.join("dotfiles.toml"))
        .status();
    assert!(made.unwrap().success());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(codex_hook_trust(&env, &root, None)));
    let answer = rx.recv_timeout(std::time::Duration::from_secs(20));
    assert_eq!(answer.expect("the probe waits for a pipe"), None);
}

#[cfg(unix)]
#[test]
fn bug_3067_linked_path_and_home_override() {
    let (dir, env) = fixture();
    let root = dir.path();
    let link = root.join("release(v2)");
    std::os::unix::fs::symlink(root, &link).unwrap();
    fs::create_dir(root.join(".codex")).unwrap();
    let path = link.join(".codex/hooks.json");
    fs::write(&path, HOOKS).unwrap();
    let config = root.join("home/.codex/config.toml");
    for file in [path.clone(), path.canonicalize().unwrap()] {
        fs::write(&config, trust(&file)).unwrap();
        assert!(codex_hook_trust(&env, &link, None).is_none());
    }
    fs::write(root.join("config.toml"), "").unwrap();
    let custom = env
        .clone()
        .with_value("CODEX_HOME", Some(root.as_os_str().into()));
    assert!(codex_hook_trust(&custom, &link, None).is_some());
    let empty = env.with_value("CODEX_HOME", Some("".into()));
    assert!(codex_hook_trust(&empty, &link, None).is_none());
    assert_eq!(
        aida_core::work_binding::shell_quote("release(v2)"),
        "'release(v2)'"
    );
    assert_eq!(aida_core::work_binding::shell_quote("release"), "release");
}

#[test]
fn bug_3067_doctor_cli_reports_without_findings_or_config_disclosure() {
    let (dir, _) = fixture();
    let root = dir.path();
    let home = root.join("home");
    let config = home.join(".codex/config.toml");
    crate::test_git::commit_fixture(root);
    crate::test_env::home_fixture_storage(root.join(".aida-store"))
        .save(&RequirementsStore::default())
        .unwrap();
    fs::create_dir(root.join(".codex")).unwrap();
    let path = root.join(".codex/hooks.json");
    fs::write(&path, HOOKS).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(crate::test_exec::matching_aida_cli())
            .env_clear()
            .env("HOME", &home)
            .env("AIDA_HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(root)
            .args(["doctor"])
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stdout.contains("fake-secret") && !stderr.contains("fake-secret"));
        (out.status.code().unwrap(), stdout)
    };
    let note = crate::vendors::codex_hook_hints::NOTICE;
    assert!(note.contains("no trust entry") && note.contains("/hooks"));
    let (code, text) = run(&["--format", "human"]);
    assert_eq!(
        text.lines().filter(|l| l.trim() == note).count(),
        1,
        "{text}"
    );
    let (json_code, json) = run(&["--json"]);
    let report: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(report["codex_hook_trust"], note);
    let (_, compact) = run(&["--format", "toon"]);
    assert!(compact.contains("codex_hook_trust:") && compact.contains(note));
    let (gated, _) = run(&["check", "permission-posture", "--fail-on-findings"]);
    fs::write(&config, trust(&path)).unwrap();
    let (trusted_code, trusted) = run(&["--format", "human"]);
    assert_eq!(trusted_code, code);
    assert!(!trusted.contains(note));
    let (trusted_json_code, trusted_json) = run(&["--json"]);
    assert_eq!(trusted_json_code, json_code);
    let trusted: serde_json::Value = serde_json::from_str(&trusted_json).unwrap();
    assert!(trusted.get("codex_hook_trust").is_none());
    assert_eq!(report["total"], trusted["total"]);
    assert_eq!(report["findings"], trusted["findings"]);
    assert_eq!(
        gated,
        run(&["check", "permission-posture", "--fail-on-findings"]).0
    );
    fs::write(&config, "key = \"fake-secret").unwrap();
    let (broken_code, broken) = run(&["--json"]);
    assert_eq!(broken_code, json_code);
    assert!(!broken.contains("codex_hook_trust"));
}
