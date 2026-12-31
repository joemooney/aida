// trace:TASK-4438 | ai:codex
use crate::source_scan::{scan_raw_env_writes_in_dir, scan_unisolated_set_current_dir_in_dir};
use std::path::Path;

fn scan_test_code(scan: fn(&Path) -> Vec<String>) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut offenders = Vec::new();
    for relative in [
        "aida-cli-lib/src",
        "aida-cli-lib/tests",
        "aida-testkit/src",
        "aida-testkit/tests",
    ] {
        let directory = root.join(relative);
        // Only testkit has no integration tests on main.
        if relative == "aida-testkit/tests" && !directory.try_exists().unwrap() {
            continue;
        }
        let entries = directory
            .read_dir()
            .unwrap_or_else(|error| panic!("cannot scan {relative}: {error}"));
        let files = entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "rs") && path.is_file())
            .count();
        assert!(files > 0, "no Rust files to scan in {relative}");
        offenders.extend(scan(&directory));
    }
    offenders
}

// Early run of aida-cli-lib's no_unisolated_set_current_dir_in_test_code.
#[test]
fn task_4438_no_unisolated_set_current_dir_in_test_code() {
    let offenders = scan_test_code(scan_unisolated_set_current_dir_in_dir);
    assert!(
        offenders.is_empty(),
        "Move set_current_dir into the test itself, behind run_path_isolated_test():\n{}",
        offenders.join("\n")
    );
}

// Early run of aida-cli-lib's no_raw_env_writes_in_test_code.
#[test]
fn task_4438_no_raw_env_writes_in_test_code() {
    let offenders = scan_test_code(scan_raw_env_writes_in_dir);
    assert!(
        offenders.is_empty(),
        "Use the test_env guards instead of raw env::set_var / remove_var:\n{}",
        offenders.join("\n")
    );
}
