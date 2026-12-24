//! A type-to-confirm prompt goes to stderr, with the text to type on its own
//! line. trace:STORY-4482 | ai:claude

use super::*;
use std::process::Command;

#[test]
#[ignore = "child of the prompt test"]
fn ask() {
    ask_to_type("release it", "lane-7");
}

// trace:STORY-4482 | ai:claude — `colored`'s override is global: a child only.
#[test]
#[ignore = "child of the prompt test"]
fn ask_in_colour() {
    colored::control::set_override(true);
    ask_to_type("release it", "lane-7");
}

/// Runs the prompt in its own process, where stderr can be read.
#[test]
fn the_text_to_type_is_alone_on_its_line_on_stderr() {
    let module = module_path!().split_once("::").unwrap().1;
    let shown = |child: &str| {
        let shown = Command::new(crate::aida_bin::current_executable_path().unwrap())
            .args(["--ignored", "--exact", "--nocapture"])
            .arg(format!("{module}::{child}"))
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE") // it wins over NO_COLOR
            .output()
            .unwrap();
        assert!(shown.status.success());
        assert!(!String::from_utf8_lossy(&shown.stdout).contains("lane-7"));
        String::from_utf8_lossy(&shown.stderr).into_owned()
    };
    assert_eq!(
        shown("ask"),
        "To release it, type exactly:\n\n    lane-7\n\n> "
    );
    let bold = "To release it, type exactly:\n\n    \u{1b}[1mlane-7\u{1b}[0m\n\n> ";
    assert_eq!(shown("ask_in_colour"), bold);
}
