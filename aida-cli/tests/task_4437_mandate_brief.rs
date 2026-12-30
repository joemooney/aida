// trace:TASK-4437 | ai:codex
use chrono::{Duration, Utc};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Instant, SystemTime};
use tempfile::tempdir;
use uuid::Uuid;

/// The grant every run is started with, as in a seat.
const GRANT: &str = "5b0c0f52-6d0f-4d0a-9a55-0d3f1c1f4437";
const BRIEF: &[&str] = &["--json", "--brief"];
const NONE: &str = r#"{"state":"none","ends_at":null,"stopped_at":null,"scopes":[]}"#;
const UNKNOWN: &str = "1 mandate record(s) could not be used, so the state is not known";

fn run(home: &Path, flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aida"))
        .env_clear()
        .env("HOME", home)
        .env("USER", "fixture")
        .env("AIDA_SESSION_GRANT", GRANT)
        .current_dir(home)
        .args(["mandate", "status"])
        .args(flags)
        .output()
        .unwrap()
}

fn check(home: &Path, expected: &str) {
    let out = run(home, BRIEF);
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    assert_eq!(out.stdout, format!("{expected}\n").as_bytes());
}

fn refused(home: &Path, reason: &str) {
    let out = run(home, BRIEF);
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(out.stdout.is_empty(), "{:?}", out.stdout);
    assert_eq!(err.lines().count(), 1);
    assert!(err.contains(reason) && !err.contains('/'), "{err}");
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn record(home: &Path, state: &str, drive: bool) -> (PathBuf, String) {
    let dir = home.join(".aida/mandates");
    fs::create_dir_all(&dir).unwrap();
    let id = Uuid::new_v4();
    let path = dir.join(format!("{id}.json"));
    let minutes = if state == "ended" { -10 } else { 20 };
    let end = Utc::now() + Duration::minutes(minutes);
    let stop = (state == "stopped").then_some(end - Duration::minutes(25));
    let body = json!({
        "id": id, "principal":"fixture", "seat":"advisor", "scope":"ship-held",
        "scopes":["dispatch","ship-held"], "kind":drive.then_some("drive"),
        "issued_at":end - Duration::minutes(30), "expires_at":end, "revoked_at":stop
    });
    fs::write(&path, body.to_string()).unwrap();
    chmod(&path, 0o600);
    let scopes = if drive {
        json!(["drive"])
    } else {
        json!(["ship-held", "dispatch"])
    };
    let expected = format!(
        r#"{{"state":"{state}","ends_at":{},"stopped_at":{},"scopes":{scopes}}}"#,
        json!(end),
        json!(stop)
    );
    (path, expected)
}

#[test]
fn task_4437_states() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    check(home, NONE);
    fs::create_dir_all(home.join(".aida/mandates")).unwrap();
    check(home, NONE);
    for state in ["active", "ended", "stopped"] {
        let (path, expected) = record(home, state, false);
        check(home, &expected);
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn task_4437_records() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let (path, _) = record(home, "active", false);
    chmod(&path, 0o644);
    refused(home, UNKNOWN);
    chmod(&path, 0o600);
    fs::write(path, "{").unwrap();
    refused(home, UNKNOWN);
    record(home, "ended", false);
    refused(home, UNKNOWN);
    check(home, &record(home, "active", true).1);
}

#[test]
fn task_4437_listing() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join(".aida/mandates");
    fs::create_dir_all(&dir).unwrap();
    chmod(&dir, 0);
    refused(tmp.path(), "cannot list mandate records");
    chmod(&dir, 0o700);
}

#[test]
fn task_4437_grants() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let (_, expected) = record(home, "active", true);
    let dir = home.join(".aida/session-grants");
    fs::create_dir_all(&dir).unwrap();
    for _ in 0..1000 {
        let path = dir.join(format!("{}.json", Uuid::new_v4()));
        fs::write(&path, "").unwrap();
        chmod(&path, 0);
    }
    fs::create_dir(dir.join(format!("{}.json", Uuid::new_v4()))).unwrap();
    let selected = dir.join(format!("{GRANT}.json"));
    fs::write(&selected, "{}").unwrap();
    let epoch = SystemTime::UNIX_EPOCH;
    let accessed = |path: &Path| path.metadata().unwrap().accessed().unwrap();
    for path in [&selected, &dir] {
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_accessed(epoch))
            .unwrap();
    }
    for mode in [0o700, 0] {
        chmod(&dir, mode);
        let start = Instant::now();
        check(home, &expected);
        assert!(start.elapsed().as_secs() < 5);
        assert_eq!(accessed(&dir), epoch);
        if mode != 0 {
            assert_eq!(accessed(&selected), epoch, "the selected grant was opened");
        }
    }
    chmod(&dir, 0o700);
}

fn snapshot(path: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let meta = path.metadata().unwrap();
    let mut entries = vec![(path.into(), meta.len(), meta.modified().unwrap())];
    if meta.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            entries.extend(snapshot(&entry.unwrap().path()));
        }
    }
    entries.sort();
    entries
}

#[test]
fn task_4437_read_only() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let (_, expected) = record(home, "active", true);
    let before = snapshot(home);
    check(home, &expected);
    assert_eq!(snapshot(home), before);
}

#[test]
fn task_4437_flags() {
    let tmp = tempdir().unwrap();
    for flags in [
        &["--brief"][..],
        &["--json", "--brief", "--all"],
        &["--json", "--brief", "--line"],
    ] {
        let out = run(tmp.path(), flags);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(out.stdout.is_empty());
    }
}
