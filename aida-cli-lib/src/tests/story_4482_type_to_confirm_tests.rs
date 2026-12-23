//! A type-to-confirm prompt puts the text to type on its own line, in color
//! only when color is on.
//! trace:STORY-4482 | ai:claude

use super::*;

/// The prompt as a fresh process prints it: the color setting is global.
fn prompt(mode: &str, env: &[(&str, &str)]) -> String {
    let module = module_path!().split_once("::").unwrap().1;
    let out = std::process::Command::new(crate::aida_bin::current_executable_path().unwrap())
        .args(["--ignored", "--exact", "--nocapture"])
        .arg(format!("{module}::print_{mode}"))
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CLICOLOR")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let start = text.find("<<").unwrap() + 2;
    text[start..text.find(">>").unwrap()].to_string()
}

fn print_prompt(mode: &str) {
    apply_color_mode(mode);
    print!("<<{}>>", type_to_confirm("release it", "lane-7"));
}

#[test]
#[ignore = "child of the prompt test"]
fn print_always() {
    print_prompt("always");
}

#[test]
#[ignore = "child of the prompt test"]
fn print_never() {
    print_prompt("never");
}

#[test]
#[ignore = "child of the prompt test"]
fn print_auto() {
    print_prompt("auto");
}

#[test]
fn a_type_to_confirm_prompt_highlights_the_text_on_its_own_line() {
    let plain = "To release it, type exactly:\n\n    lane-7\n\n> ";
    let color = "To release it, type exactly:\n\n    \u{1b}[1;36mlane-7\u{1b}[0m\n\n> ";
    assert_eq!(prompt("always", &[]), color);
    assert_eq!(prompt("auto", &[("CLICOLOR_FORCE", "1")]), color);
    assert_eq!(prompt("never", &[("CLICOLOR_FORCE", "1")]), plain);
    assert_eq!(prompt("auto", &[("NO_COLOR", "1")]), plain);
    assert_eq!(prompt("auto", &[]), plain, "not a terminal");
}
