//! A type-to-confirm prompt goes to stderr with the text to type on its own
//! line, highlighted only when stderr itself is a terminal.
//! trace:STORY-4482 | ai:claude

use super::*;
use crate::launch::contained::pty::PrivatePty;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Stdio};

const PLAIN: &str = "To release it, type exactly:\n\n    lane-7\n\n>";
const HIGHLIGHTED: &str = "To release it, type exactly:\n\n    \u{1b}[1;36mlane-7\u{1b}[0m\n\n>";

#[test]
#[ignore = "child of the prompt tests"]
fn ask() {
    ask_to_type("release it", "lane-7");
}

/// A fresh process that asks, with its own color environment.
fn child() -> Command {
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = Command::new(crate::aida_bin::current_executable_path().unwrap());
    child
        .args(["--ignored", "--exact", "--nocapture"])
        .arg(format!("{module}::ask"))
        .env("TERM", "xterm")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE");
    child
}

/// What the child prints when stderr is a terminal and stdout is not.
fn on_a_terminal(mut command: Command) -> String {
    let (master, slave) = PrivatePty::open().unwrap().test_endpoints();
    let mut child = command.stdout(Stdio::null()).stderr(slave).spawn().unwrap();
    drop(command); // it holds the slave end open
    let mut shown = Vec::new();
    BufReader::new(master).read_until(b'>', &mut shown).unwrap();
    assert!(child.wait().unwrap().success());
    String::from_utf8(shown).unwrap().replace('\r', "")
}

#[test]
fn a_terminal_shows_the_text_highlighted_on_its_own_line() {
    assert_eq!(on_a_terminal(child()), HIGHLIGHTED);
    let not_unicode = std::ffi::OsStr::from_bytes(b"\xff");
    for (name, value) in [
        ("NO_COLOR", "1".as_ref()),
        ("NO_COLOR", not_unicode),
        ("CLICOLOR", "0".as_ref()),
        ("TERM", "dumb".as_ref()),
    ] {
        let mut plain = child();
        plain.env(name, value);
        assert_eq!(on_a_terminal(plain), PLAIN, "{name}={value:?}");
    }
}

#[test]
fn a_redirected_stderr_gets_plain_text_though_stdout_is_a_terminal() {
    let (_master, slave) = PrivatePty::open().unwrap().test_endpoints();
    let mut child = child()
        .stdout(slave)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut shown = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut shown)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(shown, format!("{PLAIN} "));
}
