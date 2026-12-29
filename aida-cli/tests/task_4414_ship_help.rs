// trace:TASK-4414 | ai:codex
#[test]
fn task_4414_ship_help_explains_partial_slice() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_aida"))
        .args(["ship", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    let option = help.split_once("--partial-slice").unwrap().1;
    let option = option.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(option.contains(
        "Omit this option when repairing a PR that completes the spec, since it applies to the spec and not the round"
    ));
}
