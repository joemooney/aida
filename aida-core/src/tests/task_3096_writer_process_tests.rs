//! Writer diagnostics and cleanup used by intake journal recovery.
// trace:TASK-3096 | ai:codex
use super::*;

#[test]
#[cfg(unix)]
fn writer_refusal_captures_stderr_and_exit_status() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "printf refused >&2; exit 7"]);
    let (status, stdout, stderr) =
        bounded_with_stderr(cmd, &[], 1024, Instant::now() + Duration::from_secs(2)).unwrap();
    assert_eq!(status.code(), Some(7));
    assert!(stdout.is_empty());
    assert_eq!(stderr, b"refused");
}

#[test]
#[cfg(unix)]
fn writer_timeout_preserves_diagnostics_and_reaps_the_group() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "printf waiting >&2; exec sleep 30"]);
    let error = bounded_with_stderr(cmd, &[], 1024, Instant::now() + Duration::from_millis(200))
        .unwrap_err();
    assert!(error.to_string().contains("deadline exceeded"));
    assert!(error.to_string().contains("waiting"));
}

#[test]
#[cfg(unix)]
fn writer_diagnostic_overflow_and_spawn_failure_return_promptly() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "printf too-long >&2; exec sleep 30"]);
    let error =
        bounded_with_stderr(cmd, &[], 3, Instant::now() + Duration::from_millis(200)).unwrap_err();
    assert!(error.to_string().contains("limit"));
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("contains\0nul");
    assert!(bounded_with_stderr(cmd, &[], 1024, Instant::now() + Duration::from_secs(2)).is_err());
}

// Slow reader: the leader exits and its output lands within the short grace
// window after exit; the whole output is returned. trace:BUG-2881 | ai:claude
#[test]
#[cfg(unix)]
fn bug_2881_output_arriving_within_the_exit_grace_window_is_read() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "(sleep 0.05; printf late; printf note >&2) & exit 0"]);
    let (status, stdout, stderr) =
        bounded_with_stderr(cmd, &[], 1024, Instant::now() + Duration::from_secs(10)).unwrap();
    assert!(status.success());
    assert_eq!(stdout, b"late");
    assert_eq!(stderr, b"note");
}

// A helper still holding stdout past the grace window after the leader exits
// is refused well before the caller's deadline, and the group is killed: the
// helper never gets to act. trace:BUG-2881 | ai:claude
#[test]
#[cfg(unix)]
fn bug_2881_helper_holding_stdout_past_the_grace_window_is_refused_and_killed() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("survived");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        "(sleep 1; printf survived > \"$1\"; printf late) & exit 0",
        "writer-child",
    ])
    .arg(&marker);
    let start = Instant::now();
    let error = bounded_with_stderr(cmd, &[], 1024, start + Duration::from_secs(10)).unwrap_err();
    assert!(error.to_string().contains("incomplete"), "{error}");
    assert!(
        start.elapsed() < Duration::from_millis(900),
        "{:?}",
        start.elapsed()
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!marker.exists(), "helper survived an incomplete read");
}
