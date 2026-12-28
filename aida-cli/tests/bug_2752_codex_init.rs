// trace:BUG-2752 | ai:codex
#[test]
fn bug_2752_codex_init_and_advisor_launch() {
    run_fixture("terminal");
}

// trace:BUG-3053 | ai:codex
#[test]
fn bug_3053_codex_init_with_pipes() {
    run_fixture("pipes");
}

fn run_fixture(mode: &str) {
    let result = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/codex_init.py"
        ))
        .arg(env!("CARGO_BIN_EXE_aida"))
        .arg(mode)
        .status()
        .unwrap();
    assert!(result.success());
}
