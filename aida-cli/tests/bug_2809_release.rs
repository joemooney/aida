// trace:BUG-2809 | ai:codex
// trace:BUG-2857 | ai:codex

#[cfg(unix)]
#[test]
fn bug_2809_long_release_pr_flow() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let output = std::process::Command::new("bash")
        .arg(root.join("tests/test_release_pr_flow.sh"))
        .env("AIDA_TEST_BIN", env!("CARGO_BIN_EXE_aida"))
        .output()
        .expect("run the release PR fixture");
    assert!(
        output.status.success(),
        "release PR fixture failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
