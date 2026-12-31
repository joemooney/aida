// trace:STORY-3962 | ai:codex
use aida_cmdkit::stakeholder_role::{
    stakeholder_action_label, stakeholder_refusal, StakeholderAction,
};
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::{fs, process::*, time::*};

#[test]
fn story_3962_tui_argv() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();
    let tui = root.join("aida-tui");
    // trace:BUG-3137 | ai:codex
    aida_testkit::test_exec::copy_executable(env!("CARGO_BIN_EXE_aida-tui"), &tui);
    let fake = root.join("fake/aida");
    fs::create_dir(root.join("fake")).unwrap();
    fs::write(&fake, "#!/bin/sh\necho called > marker\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let run = |args: &[&str], role: Option<&str>| {
        let mut cmd = Command::new(&tui);
        cmd.current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", root.join("fake"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(role) = role {
            cmd.env("AIDA_SESSION_ROLE", role);
        }
        unsafe {
            cmd.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut child = cmd.spawn().unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() >= Duration::from_secs(20) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("aida-tui timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = child.wait_with_output().unwrap();
        assert!(!root.join("marker").exists());
        out
    };
    for flag in ["--help", "--version"] {
        let out = run(&[flag], None);
        assert!(out.status.success(), "{flag}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("aida-tui "));
    }
    let missing = run(&[], None);
    assert_eq!(missing.status.code(), Some(2));
    let refusal = format!(
        "aida-tui: expected executable aida at {:?}\n",
        root.join("aida")
    );
    assert_eq!(String::from_utf8(missing.stderr).unwrap(), refusal);
    // Any program beside the TUI is enough; it is found, never run here.
    std::os::unix::fs::symlink("/bin/true", root.join("aida")).unwrap();
    assert!(!String::from_utf8_lossy(&run(&[], None).stderr).contains("expected executable aida"));

    fs::create_dir(root.join(".aida")).unwrap();
    let state = root.join(".aida/tui-state.json");
    let original = b"{\"tabs\": [], \"dialog_session_id\": \"saved\"}\n";
    fs::write(&state, original).unwrap();
    assert!(run(&["--help"], Some("guest")).status.success());
    for (role, args) in [("guest", &[][..]), ("requester", &["--no-recover"][..])] {
        let out = run(args, Some(role));
        assert_eq!(out.status.code(), Some(2), "{role}: {out:?}");
        let refusal = stakeholder_refusal(role, stakeholder_action_label(StakeholderAction::Write));
        assert_eq!(out.stderr, format!("aida-tui: {refusal}\n").as_bytes());
        assert_eq!(fs::read(&state).unwrap(), original);
    }
}
