// trace:BUG-3138 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;

use std::os::unix::fs::{symlink, PermissionsExt};
use std::{fs, io, path::Path, process::Command};

const TEMPLATE: &str = ".claude/commands/aida-commit.md";
const AGENTS: &str = "AGENTS.md";

fn run(root: &Path, args: &str, code: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_aida"))
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home"))
        .env("AIDA_TELEMETRY", "0")
        .args(args.split_whitespace())
        .output()
        .unwrap();
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert_eq!(out.status.code(), Some(code), "{args}: {text}");
    text
}

fn project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("home")).unwrap();
    let git = test_git::git_command()
        .current_dir(root)
        .args(["init", "-q", "-b", "main"])
        .status()
        .unwrap();
    assert!(git.success());
    run(root, "init", 0);
    tmp
}

fn check_error(root: &Path, reason: &str) {
    for path in [TEMPLATE, ""] {
        let args = format!("scaffold diff --no-color {path}");
        assert_eq!(run(root, &args, 1), format!("# {TEMPLATE} {reason}\n"));
        let listed = run(root, &format!("{args} --list"), 1);
        assert_eq!(listed, format!("{TEMPLATE}\n"));
    }
}

#[test]
fn bug_3138_non_utf8() {
    let tmp = project();
    fs::write(tmp.path().join(TEMPLATE), [0xff]).unwrap();
    check_error(
        tmp.path(),
        "is not a text file (not UTF-8); it can not be compared",
    );
}

#[test]
fn bug_3138_read_errors() {
    let tmp = project();
    let path = tmp.path().join(TEMPLATE);
    if unsafe { libc::geteuid() } != 0 {
        fs::set_permissions(&path, fs::Permissions::from_mode(0)).unwrap();
        let error = io::Error::from_raw_os_error(libc::EACCES);
        check_error(tmp.path(), &format!("can not be read: {error}"));
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let error = io::Error::from_raw_os_error(libc::EISDIR);
    check_error(tmp.path(), &format!("can not be read: {error}"));
}

#[test]
fn bug_3138_walk() {
    let tmp = project();
    let paths = [TEMPLATE, ".claude/settings.json", AGENTS];
    for path in paths {
        fs::write(tmp.path().join(path), [0xff]).unwrap();
    }
    let text = run(tmp.path(), "scaffold diff --no-color", 1);
    for path in paths {
        let line = format!("# {path} is not a text file");
        assert!(text.contains(&line), "{text}");
    }
    assert_eq!(text.lines().count(), paths.len());
}

#[test]
fn bug_3138_missing() {
    let tmp = project();
    let path = tmp.path().join(TEMPLATE);
    fs::remove_file(&path).unwrap();
    check_error(tmp.path(), "is missing on disk");
    symlink("gone", path).unwrap();
    check_error(tmp.path(), "is a link that points nowhere");
}

#[test]
fn bug_3138_clean_readme() {
    let tmp = project();
    let clean = || run(tmp.path(), "scaffold diff --no-color --format human", 0);
    assert_eq!(clean(), "No managed scaffold drift.\n");
    fs::write(tmp.path().join("README.md"), [0xff]).unwrap();
    assert_eq!(clean(), "No managed scaffold drift.\n");
    assert_eq!(run(tmp.path(), "scaffold diff --list README.md", 0), "");
}

#[test]
fn bug_3138_disk_end() {
    let tmp = project();
    let root = tmp.path();
    let guide = ".aida/discipline/README.md";
    let path = root.join(guide);
    let original = fs::read_to_string(&path).unwrap();
    fs::write(root.join("expected"), &original).unwrap();
    let args = format!("scaffold diff --no-color {guide}");
    fs::write(&path, "new\n").unwrap();
    assert!(!run(root, &args, 1).contains("No newline"));
    fs::write(&path, original.strip_suffix('\n').unwrap()).unwrap();
    let text = run(root, &args, 1);
    let diff = Command::new("diff")
        .current_dir(root)
        .args(["-u", "expected", guide])
        .output()
        .unwrap();
    assert_eq!(diff.status.code(), Some(1));
    let reference = String::from_utf8(diff.stdout).unwrap();
    let body = reference.split_once("@@\n").unwrap().1;
    assert_eq!(text.split_once("@@\n").unwrap().1, body);
}

#[test]
fn bug_3138_block() {
    let tmp = project();
    let path = tmp.path().join(AGENTS);
    let old = fs::read_to_string(&path).unwrap();
    let end = "<!-- AIDA-AUTOGEN-END -->";
    let new = old.replace(end, &format!("extra\n{end}"));
    fs::write(path, new).unwrap();
    let text = run(tmp.path(), "scaffold diff --no-color AGENTS.md", 1);
    assert!(text.contains(
        "# diff scoped to <!-- AIDA-AUTOGEN-BEGIN --> ... <!-- AIDA-AUTOGEN-END --> block\n"
    ));
    assert!(
        text.ends_with("+extra\n") && !text.contains("No newline"),
        "{text}"
    );
}
