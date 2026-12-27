use std::process::Command;

// trace:BUG-3034 | ai:codex
#[test]
fn bug_3034_whoami_distinguishes_settings_from_sessions() {
    let dir = tempfile::tempdir().unwrap();
    for (name, expected) in [
        ("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "other"),
        ("CLAUDECODE", "claude"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_aida"))
            .current_dir(dir.path())
            .env_clear()
            .env(name, "1")
            .args(["whoami", "--format", "json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let view: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(view["agent_type"], expected, "{name}");
    }
}
