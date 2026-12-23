//! A type-to-confirm prompt goes to stderr, with the text to type on its own
//! line. trace:STORY-4482 | ai:claude

use super::*;
use std::process::Command;

#[test]
#[ignore = "child of the prompt test"]
fn ask() {
    ask_to_type("release it", "lane-7");
}

/// Runs the prompt in its own process, where stderr can be read.
#[test]
fn the_text_to_type_is_alone_on_its_line_on_stderr() {
    let module = module_path!().split_once("::").unwrap().1;
    let shown = Command::new(crate::aida_bin::current_executable_path().unwrap())
        .args(["--ignored", "--exact", "--nocapture"])
        .arg(format!("{module}::ask"))
        .output()
        .unwrap();
    assert!(shown.status.success());
    assert_eq!(
        String::from_utf8_lossy(&shown.stderr),
        "To release it, type exactly:\n\n    lane-7\n\n> "
    );
    assert!(!String::from_utf8_lossy(&shown.stdout).contains("lane-7"));
}
