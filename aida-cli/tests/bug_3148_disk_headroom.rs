// trace:BUG-3148 | ai:codex
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

#[test]
fn bug_3148_command_temp_disk() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let Ok(temp) = tempfile::tempdir_in("/dev/shm") else {
        eprintln!("BUG-3148 skipped: /dev/shm is not writable");
        return;
    };
    if fs::metadata(root).unwrap().dev() == fs::metadata(temp.path()).unwrap().dev() {
        eprintln!("BUG-3148 skipped: /dev/shm shares the project device");
        return;
    }
    for dir in [".git", ".aida", "home"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    for (floor, code) in [(999999999, 1), (0, 0)] {
        fs::write(root.join(".aida/config.toml"), format!(
            "[doctor.disk_headroom]\nmin_free_gib = 1\nother_min_free_gib = {floor}\nci_cache_max_gib = 0\n"
        )).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_aida"))
            .current_dir(root)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("TMPDIR", temp.path())
            .env("AIDA_TELEMETRY", "0")
            .args([
                "doctor",
                "check",
                "disk-headroom",
                "--json",
                "--fail-on-findings",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let path = temp.path().to_str().unwrap();
        let findings = json["findings"].as_array().unwrap();
        let rows = json["disk_status"]["filesystems"].as_array().unwrap();
        let finding = findings.iter().find(|f| f["id"] == "disk-headroom-temp");
        let row = rows.iter().find(|r| r["role"] == "temp");
        assert_eq!(finding.is_some(), floor != 0);
        assert_eq!(row.is_some(), floor != 0);
        if let Some(f) = finding {
            assert!(f["summary"].as_str().unwrap().contains(path));
            let row = row.unwrap();
            assert_eq!(row["path"], path);
            assert_eq!(row.as_object().unwrap().len(), 5);
        }
    }
}
