// trace:STORY-3962 | ai:codex
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::{fs, path::Path, process::*, time::*};

#[test]
fn story_3962_tui_argv() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();
    let cli = Path::new(env!("CARGO_BIN_EXE_aida"));
    let tui = root.join("aida-tui");
    fs::copy(cli.with_file_name("aida-tui"), &tui).unwrap();
    let fake = root.join("fake/aida");
    fs::create_dir(root.join("fake")).unwrap();
    fs::write(&fake, "#!/bin/sh\necho called > marker\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let mut cmd = Command::new(&tui);
        cmd.current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", root.join("fake"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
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
        let out = run(&[flag]);
        assert!(out.status.success(), "{flag}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("aida-tui "));
    }
    let missing = run(&[]);
    assert_eq!(missing.status.code(), Some(2));
    let refusal = format!(
        "aida-tui: expected executable aida at {:?}\n",
        root.join("aida")
    );
    assert_eq!(String::from_utf8(missing.stderr).unwrap(), refusal);
    fs::copy(cli, root.join("aida")).unwrap();
    assert!(!String::from_utf8_lossy(&run(&[]).stderr).contains("expected executable aida"));
}
