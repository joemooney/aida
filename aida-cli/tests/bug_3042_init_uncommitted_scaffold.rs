//! A second `aida init <dir> --remote <url>` after a first run that committed
//! nothing, as an interruption at its commit question leaves it: it commits
//! nothing and says that AIDA's files never reached the server.
// trace:BUG-3042 | ai:claude

use std::{
    path::Path,
    process::{Command, Output, Stdio},
};

#[rustfmt::skip]
fn run(program: &str, cwd: &Path, home: &Path, args: &[&str]) -> Output {
    let git = [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@example.com"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@example.com")];
    let mut cmd = Command::new(program);
    cmd.env_clear().envs(git).env("AIDA_TELEMETRY", "0").env("HOME", home).env("PATH", "/usr/local/bin:/usr/bin:/bin");
    cmd.current_dir(cwd).stdin(Stdio::null()).args(args).output().unwrap()
}

/// `aida init proj <first>`, then `prepare` in proj, then `aida init proj
/// --remote <bare> <second>`: the second run's output, the files on the
/// server's branch, and what proj has staged.
#[rustfmt::skip]
fn two_runs(first: &[&str], prepare: impl Fn(&Path, &dyn Fn(&[&str])), second: &[&str]) -> (String, String, String) {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home, hub) = (tmp.path(), tmp.path().join("home"), tmp.path().join("hub.git"));
    let (proj, aida) = (base.join("proj"), env!("CARGO_BIN_EXE_aida"));
    std::fs::create_dir_all(&home).unwrap();
    let say = |out: Output| format!("{:?}\n{}{}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let git = |cwd: &Path, args: &[&str]| {
        let result = run("git", cwd, &home, args);
        assert!(result.status.success(), "{args:?}: {}", say(result));
        String::from_utf8_lossy(&result.stdout).trim().to_string()
    };
    git(base, &["init", "-q", "--bare", hub.to_str().unwrap()]);
    let out = say(run(aida, base, &home, &[&["init", "proj"], first].concat()));
    assert!(out.starts_with("Some(0)"), "{out}");
    prepare(&proj, &|args| { git(&proj, args); });
    let head = git(&proj, &["rev-parse", "HEAD"]);
    let out = say(run(aida, base, &home, &[&["init", "proj", "--remote", hub.to_str().unwrap()], second].concat()));
    let branch = git(&proj, &["rev-parse", "--abbrev-ref", "HEAD"]);
    assert_eq!(git(&proj, &["rev-parse", "HEAD"]), head, "{out}");
    assert_eq!(git(&hub, &["rev-parse", &branch]), head, "{out}");
    (out, git(&hub, &["ls-tree", "-r", "--name-only", &branch]), git(&proj, &["diff", "--cached", "--name-only"]))
}

/// A staged user file and a private file inside AIDA's folders beside the
/// scaffold the first run left uncommitted.
fn user_files(proj: &Path, git: &dyn Fn(&[&str])) {
    std::fs::write(proj.join("mine.txt"), "the user's own file\n").unwrap();
    git(&["add", "mine.txt"]);
    std::fs::create_dir_all(proj.join(".claude/skills/local")).unwrap();
    std::fs::write(proj.join(".claude/skills/local/private.md"), "private\n").unwrap();
}

#[test]
fn bug_3042_a_second_init_commits_nothing_and_says_so() {
    for second in [&[][..], &["--commit"]] {
        let (out, on_server, staged) = two_runs(&[], user_files, second);
        assert!(
            out.starts_with("Some(0)")
                && out.contains("were never committed, so they are not on the server")
                && out.contains("git status")
                && out.contains("then git push"),
            "{out}"
        );
        assert!(
            out.split_once("pushed `aida-store`")
                .is_some_and(|(_, after)| after.contains("not on the server")),
            "{out}"
        );
        assert!(!out.contains("project ready"), "{out}");
        assert_eq!(
            second.is_empty(),
            !out.contains("--commit does not apply"),
            "{out}"
        );
        for file in [".aida/config.toml", "mine.txt", "private.md"] {
            assert!(
                !on_server.contains(file),
                "{file} on the server: {on_server}"
            );
        }
        assert_eq!(staged, "mine.txt", "{out}");
    }
}

#[test]
fn bug_3042_a_committed_scaffold_is_ready_and_untracked_files_stay_home() {
    let notes = |proj: &Path, _: &dyn Fn(&[&str])| {
        std::fs::create_dir_all(proj.join("docs/plans")).unwrap();
        std::fs::write(proj.join("docs/plans/notes.md"), "notes\n").unwrap();
    };
    for second in [&[][..], &["--commit"]] {
        let (out, on_server, staged) = two_runs(&["--commit"], notes, second);
        assert!(
            out.starts_with("Some(0)")
                && out.contains("project ready")
                && !out.contains("never committed"),
            "{out}"
        );
        assert!(
            on_server.contains(".aida/config.toml") && !on_server.contains("notes.md"),
            "{on_server}"
        );
        assert!(staged.is_empty(), "{staged}");
    }
}

#[test]
fn bug_3042_local_init_warns_on_one_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let init = || {
        run(
            env!("CARGO_BIN_EXE_aida"),
            tmp.path(),
            &home,
            &["init", "proj"],
        )
    };
    assert!(init().status.success());
    let out = init();
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .matches("AIDA's files were never committed; see git status.")
            .count(),
        1,
        "{stderr}"
    );
}
