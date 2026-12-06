// TASK-HOME-2111: the real agy launcher, a fake `agy` and `[agents] contained`.
// trace:TASK-HOME-2111 | ai:claude
use super::*;

fn project() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let init = crate::test_git::git_command()
        .args(["init", "-q", "-b", "main"])
        .arg(root)
        .status();
    assert!(init.unwrap().success());
    let store = root.join(".aida-store");
    let storage = crate::test_env::home_fixture_storage(&store);
    storage
        .save(&aida_core::RequirementsStore::default())
        .unwrap();
    // The lane's shared-write umask must not weaken the synthetic HOME config.
    let common = aida_core::allocation_authority::common_dir(&store).unwrap();
    let config = common.join(aida_core::allocation_authority::CONFIG_FILE);
    std::fs::set_permissions(config, std::fs::Permissions::from_mode(0o600)).unwrap();
    for dir in ["home/.aida", ".aida", "bin"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    for (file, body) in [
        ("config.toml", "store_path = \".aida-store\"\n"),
        ("agents.toml", "[agents]\ncontained = true\n"),
    ] {
        std::fs::write(root.join(".aida").join(file), body).unwrap();
    }
    // The fake agy records the posture env it was handed.
    let body = "#!/bin/sh\necho \"${AIDA_CONTAINMENT_POSTURE-unset} ${AIDA_CONTAINED-unset}\" > \"$AGY_RECORD\"\n";
    crate::test_exec::write_executable(&root.join("bin/agy"), body);
    tmp
}

fn guard(root: &std::path::Path) -> crate::test_env::AmbientGuard {
    let mut g = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        root,
        "advisor",
        &["implementer"],
        &[
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_TRUST_PID_NAMESPACE", Some("1")),
        ],
    );
    let keys = "AIDA_HEADLESS AIDA_CONTAINED AIDA_CONTAINMENT_POSTURE AIDA_EVENTS_DISABLE \
                AIDA_BUILD_PROFILE AIDA_BIN AIDA_SESSION_ID AIDA_FOCUS_EPIC";
    keys.split_whitespace().for_each(|key| g.unset_key(key));
    g.set_key(
        "PATH",
        format!("{}:/usr/bin:/bin", root.join("bin").display()),
    );
    g.set_key("AIDA_HOME", root.join("home"));
    g.set_key("AGY_RECORD", root.join("agy-record"));
    g
}

fn launch(root: &std::path::Path, uncontained: bool) -> Result<()> {
    agent_new_antigravity(
        Some("implementer".into()),
        None,
        false,
        Some(root),
        false,
        uncontained,
        AgentContextOptions::new(false, false),
        false,
        false,
        false,
        false,
        AgentPromptOptions::new(Some("work".into()), false),
        AgentResumeOptions::new(false, None, false, false),
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        Some("agy-uncontained".into()),
        None,
    )
}

// AC1-AC6.
#[test]
fn uncontained_agy_registers_with_posture_none_and_stays_uncontained() {
    // AC5: the isolated child's stderr carries the warning.
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return assert!(stderr.contains(AGY_UNCONTAINED_WARNING), "{stderr}");
    }
    let tmp = project();
    let root = tmp.path();
    let agents_toml = std::fs::read(root.join(".aida/agents.toml")).unwrap();
    let mut g = guard(root);
    g.set_terminal(true);
    // AC6: without the flag the knob refusal names it, not `--vendor claude`.
    let err = format!("{:#}", launch(root, false).unwrap_err());
    assert!(
        err.contains("--uncontained") && !err.contains("--vendor claude"),
        "{err}"
    );
    launch(root, true).unwrap();
    let record = std::fs::read_to_string(root.join("agy-record")).unwrap();
    assert_eq!(record.trim(), "none unset");
    let entries = agent_registry::load_entries(root);
    assert!(entries.iter().any(|(_, e)| e.agent_type == "antigravity"));
    assert!(crate::events::read_all(root).iter().any(|e| matches!(
        &e.kind,
        crate::events::EventKind::UncontainedLaunch { vendor, operator, cwd }
            if vendor == "antigravity" && !operator.is_empty() && !cwd.is_empty()
    )));
    // AC3: nothing persisted; a launch from that session without the flag is
    // refused again (nothing inherited).
    assert_eq!(
        std::fs::read(root.join(".aida/agents.toml")).unwrap(),
        agents_toml
    );
    g.set_key("AIDA_CONTAINMENT_POSTURE", "none");
    assert!(format!("{:#}", launch(root, false).unwrap_err()).contains("--uncontained"));
    // AC2: the child's env is not contained, and the headless containment gate
    // still refuses agy with its unchanged guidance.
    assert!(!session::aida_contained_env().unwrap());
    let gate = crate::launch_defaults::refuse_uncontainable_agent_tool("antigravity");
    assert!(!format!("{:#}", gate.unwrap_err()).contains("--uncontained"));
}

// AC1: TTY required, refused under a contained parent or a headless run.
#[test]
fn uncontained_is_refused_without_a_terminal_or_under_containment() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = project();
    let root = tmp.path();
    for (key, terminal, want) in [
        ("", false, "interactive terminal"),
        ("AIDA_CONTAINED", true, "AIDA_CONTAINED"),
        ("AIDA_HEADLESS", true, "interactive terminal"),
    ] {
        let mut g = guard(root);
        g.set_terminal(terminal);
        if !key.is_empty() {
            g.set_key(key, "1");
        }
        let err = format!("{:#}", launch(root, true).unwrap_err());
        assert!(err.contains(want), "{key}: {err}");
    }
    assert!(!root.join("agy-record").exists(), "agy never spawned");
}
