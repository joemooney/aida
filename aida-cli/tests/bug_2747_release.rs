// trace:BUG-b6b1278890774ef993d2ebc327862470-508.AC1 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-508.AC2 | ai:codex

#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Mutex,
};

const AIDA: &str = env!("CARGO_BIN_EXE_aida");
// Recovery scans the live process table. Keep the two fixtures' CLI children
// from appearing in each other's scan.
static RECOVERY_TEST_LOCK: Mutex<()> = Mutex::new(());

fn prepared_receipt(root: &Path) -> (String, PathBuf, serde_json::Value) {
    fs::create_dir(root.join(".aida")).unwrap();
    fs::write(root.join(".aida/config.toml"), "").unwrap();
    let key_input = root.join("project-path");
    fs::write(&key_input, root.as_os_str().as_encoded_bytes()).unwrap();
    let hash = Command::new("sha256sum").arg(key_input).output().unwrap();
    assert!(hash.status.success());
    let digest = String::from_utf8(hash.stdout).unwrap();
    let dir = root.join(".aida/launch-attempts").join(&digest[..24]);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir.join("attempts"))
        .unwrap();
    let attempt = uuid::Uuid::new_v4().to_string();
    let path = dir.join("attempts").join(format!("{attempt}.json"));
    let start = aida_core::liveness::process_start_identity(std::process::id()).unwrap();
    let receipt = serde_json::json!({
        "version": 1,
        "attempt": attempt,
        "project_root": root,
        "scope": {"role": "implementer", "spec": "BUG-2747"},
        "phase": "prepared",
        "owner": {"kind": "dispatcher", "pid": u32::MAX, "start": start},
        "dispatcher": {"pid": u32::MAX, "start": start},
        "released_before_transfer": false,
        "generation": 0,
        "agent_name": "fixture",
        "lease_id": null,
        "grant_id": null,
        "worktree": root.join("worker"),
        "log_path": root.join("log"),
        "context_path": null,
        "supervisor": null,
        "worker": null,
        "terminal": null,
        "reason": null,
        "updated_at": "2026-01-01T00:00:00Z"
    });
    (attempt, path, receipt)
}

fn run_in_fixture(cmd: &mut Command, root: &Path) -> Output {
    cmd.env_clear()
        .env("HOME", root)
        .env("AIDA_HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root)
        .output()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn bug_2747_release_checks_real_ancestor() {
    let _process_table = RECOVERY_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (attempt, path, known) = prepared_receipt(&root);
    // Unknown receipts still need full occupancy attribution to reach the retirement scan.
    let mut unknown = known.clone();
    unknown.as_object_mut().unwrap().remove("phase");
    unknown["worker"] = serde_json::json!({
        "pid": u32::MAX - 1,
        "start": known["dispatcher"]["start"]
    });
    unknown["supervisor"] = serde_json::json!({
        "pid": u32::MAX - 2,
        "start": known["dispatcher"]["start"]
    });
    for retire in [false, true] {
        let initial = if retire { &unknown } else { &known }.to_string();
        fs::write(&path, &initial).unwrap();
        for held in [true, false] {
            let mut cmd = if held {
                let mut sh = Command::new("sh");
                sh.args(["-c", r#""$0" "$@"; exit $?"#, AIDA]);
                sh
            } else {
                Command::new(AIDA)
            };
            cmd.args(["agent", "recover-launch", &attempt]);
            if retire {
                cmd.arg("--retire-unknown");
            }
            let out = run_in_fixture(&mut cmd, &root);
            let err = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
            assert_eq!(out.status.success(), !held, "{err}");
            if held {
                assert!(err.contains("names attempt"), "{err}");
                assert_eq!(fs::read_to_string(&path).unwrap(), initial);
            } else if retire {
                assert!(!path.exists());
            } else {
                let r: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(r["phase"], "exited");
            }
        }
    }
}

// trace:BUG-2748.AC1 | ai:codex
#[test]
fn bug_2748_legacy_receipt_without_dispatcher_stays_held() {
    let _process_table = RECOVERY_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (attempt, path, mut legacy) = prepared_receipt(&root);
    legacy.as_object_mut().unwrap().remove("dispatcher");
    let initial = legacy.to_string();
    fs::write(&path, &initial).unwrap();

    let out = run_in_fixture(
        Command::new(AIDA).args(["agent", "recover-launch", &attempt]),
        &root,
    );
    assert!(!out.status.success(), "{out:?}");
    let output = [out.stdout, out.stderr].concat();
    let err = String::from_utf8_lossy(&output);
    for expected in [
        "UNKNOWN",
        "missing field `dispatcher`",
        "its scope stays held",
        &format!("aida agent launch-status {attempt}"),
    ] {
        assert!(err.contains(expected), "{err}");
    }

    let out = run_in_fixture(
        Command::new(AIDA).args(["agent", "launch-status", &attempt]),
        &root,
    );
    let status = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(
        status.contains(&format!("attempt {attempt}: UNKNOWN")),
        "{status}"
    );
    assert!(status.contains("holds:   implementer BUG-2747"), "{status}");
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
}
