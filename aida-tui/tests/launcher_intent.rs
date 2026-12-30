//! Integration tests for the launcher's intent emission (STORY-244).
//!
//! These exercise the public `Intent` + `write_to_fd` surface end-to-end:
//! a temp file stands in for the bash wrapper's fd 3, the launcher's
//! serializer writes one intent line, and we read it back to confirm the
//! wire format the wrapper consumes. The full TUI event loop is not
//! exercised here (it needs a real terminal); see the launcher's unit
//! tests for the route_key / act_on_row coverage.
//!
//! trace:STORY-244 | ai:claude

#![cfg(unix)]

use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;

fn temp_intent_file() -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(std::env::temp_dir().join(format!(
            "aida-launcher-intent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )))
        .expect("open temp intent file")
}

fn read_back(mut f: std::fs::File) -> String {
    f.seek(SeekFrom::Start(0)).unwrap();
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    s
}

#[test]
fn launcher_serializes_quit_intent_with_newline() {
    // The launcher's quit path is the simplest end-to-end check:
    // write a Quit intent to a non-stdio fd and confirm the wire
    // format the bash wrapper's `case "$intent" in quit) break` arm
    // expects.
    let f = temp_intent_file();
    let fd = f.as_raw_fd() as u32;
    aida_tui::__test_only::write_intent(&aida_tui::__test_only::Intent::Quit, fd)
        .expect("write succeeds");
    assert_eq!(read_back(f), "quit\n");
}

#[test]
fn launcher_serializes_launch_intent_for_queue_work() {
    let f = temp_intent_file();
    let fd = f.as_raw_fd() as u32;
    aida_tui::__test_only::write_intent(
        &aida_tui::__test_only::Intent::Launch("aida queue work STORY-244".to_string()),
        fd,
    )
    .expect("write succeeds");
    let out = read_back(f);
    assert!(
        out.starts_with("launch:"),
        "wire prefix must be `launch:` so the bash wrapper's case arm matches; got {out:?}"
    );
    assert!(out.contains("aida queue work STORY-244"));
    assert!(out.ends_with('\n'));
}

#[test]
fn launcher_serializes_resume_intent_for_session() {
    let f = temp_intent_file();
    let fd = f.as_raw_fd() as u32;
    aida_tui::__test_only::write_intent(
        &aida_tui::__test_only::Intent::Resume("019e2d4f-7777-7abc".to_string()),
        fd,
    )
    .expect("write succeeds");
    let out = read_back(f);
    assert_eq!(out, "resume:019e2d4f-7777-7abc\n");
}

// --- STORY-681 in-process dispatch ------------------------------------
//
// The launcher no longer needs the fd-3 wire format / bash wrapper to act
// on an Intent: it plans the Intent into a spawnable command and runs it
// in-process. These tests assert that Intent → command mapping (the Rust
// equivalent of the wrapper's `case "$_intent"` dispatch) end-to-end
// through the public test surface. trace:STORY-681 | ai:claude

#[test]
fn in_process_quit_plans_to_quit() {
    use aida_tui::__test_only::{dispatch_plan, Dispatch, Intent};
    assert_eq!(dispatch_plan(&Intent::Quit).unwrap(), Dispatch::Quit);
}

#[test]
fn in_process_launch_plans_to_run_aida_queue_work() {
    use aida_tui::__test_only::{dispatch_plan, Dispatch, Intent};
    // The board's most common Intent: `launch:aida queue work <SPEC>`.
    // The bash wrapper `eval`'d this; in-process we spawn `aida` directly.
    let d = dispatch_plan(&Intent::Launch("aida queue work STORY-244".to_string())).unwrap();
    assert_eq!(
        d,
        Dispatch::Run {
            program: "aida".to_string(),
            args: vec![
                "queue".to_string(),
                "work".to_string(),
                "STORY-244".to_string()
            ],
        }
    );
}

#[test]
fn in_process_resume_plans_to_vendor_neutral_session_resume() {
    use aida_tui::__test_only::{dispatch_plan, Dispatch, Intent};
    // `resume:<id>` → `aida session resume <id>`, which resumes on the
    // vendor that recorded the session (BUG-2386). trace:BUG-2386 | ai:claude
    let d = dispatch_plan(&Intent::Resume("019e2d4f-7777-7abc".to_string())).unwrap();
    assert_eq!(
        d,
        Dispatch::Run {
            program: "aida".to_string(),
            args: vec![
                "session".to_string(),
                "resume".to_string(),
                "019e2d4f-7777-7abc".to_string()
            ],
        }
    );
}

#[test]
fn in_process_shell_plans_to_run_gh() {
    use aida_tui::__test_only::{dispatch_plan, Dispatch, Intent};
    let d = dispatch_plan(&Intent::Shell("gh pr view 42".to_string())).unwrap();
    assert_eq!(
        d,
        Dispatch::Run {
            program: "gh".to_string(),
            args: vec!["pr".to_string(), "view".to_string(), "42".to_string()],
        }
    );
}

#[test]
fn story_3962_dispatch_runs_sibling_with_inherited_environment() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    const CHILD: &str = "STORY_3962_DISPATCH_CHILD";
    if aida_core::exec_context::Environment::capture()
        .var(CHILD)
        .is_ok()
    {
        aida_tui::use_sibling_aida().unwrap();
        let args = ["cache".into(), "two words".into()];
        let status = aida_tui::__test_only::dispatch_run_child("aida", &args).unwrap();
        assert!(status.success());
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let harness = root.join("aida-tui");
    // trace:BUG-3137 | ai:codex
    aida_testkit::test_exec::copy_executable(std::env::current_exe().unwrap(), &harness);
    let sibling = root.join("aida");
    fs::write(
        &sibling,
        "#!/bin/sh\nprintf '%s\\n' \"$VALUE\" \"$@\" > result\n",
    )
    .unwrap();
    fs::set_permissions(&sibling, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(root.join("fake")).unwrap();
    std::os::unix::fs::symlink("/bin/false", root.join("fake/aida")).unwrap();
    let out = Command::new(harness)
        .args([
            "--exact",
            "story_3962_dispatch_runs_sibling_with_inherited_environment",
        ])
        .current_dir(root)
        .env_clear()
        .env("PATH", root.join("fake"))
        .env(CHILD, "1")
        .env("VALUE", "inherited")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        fs::read_to_string(root.join("result")).unwrap(),
        "inherited\ncache\ntwo words\n"
    );
}

#[test]
fn in_process_run_child_spawns_waits_and_reports_status() {
    use aida_tui::__test_only::dispatch_run_child;
    // Proves the in-process path actually spawns + waits + reports the
    // child's exit status (the loop branches on this to decide whether to
    // sanitize the terminal). `true`/`false` are portable Unix stand-ins.
    assert!(dispatch_run_child("true", &[]).unwrap().success());
    assert!(!dispatch_run_child("false", &[]).unwrap().success());
}

#[test]
fn launcher_rejects_shell_metacharacters() {
    let f = temp_intent_file();
    let fd = f.as_raw_fd() as u32;
    let err = aida_tui::__test_only::write_intent(
        &aida_tui::__test_only::Intent::Launch("rm -rf / && touch /tmp/x".to_string()),
        fd,
    )
    .expect_err("must reject metacharacters");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("disallowed"),
        "error should explain the rejection; got {msg:?}"
    );
}
