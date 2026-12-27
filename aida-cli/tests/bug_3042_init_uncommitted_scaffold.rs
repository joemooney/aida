//! A second `aida init <dir> --remote <url>` after a first run that committed
//! nothing, as an interruption at its commit question leaves it.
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

/// First run without a terminal (nothing committed), a user file beside it,
/// then `aida init proj --remote <bare> <extra>`: the output, the files on the
/// server's branch, and whether the user file is still untracked.
#[rustfmt::skip]
fn second_run(extra: &[&str]) -> (String, String, bool) {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home, hub) = (tmp.path(), tmp.path().join("home"), tmp.path().join("hub.git"));
    std::fs::create_dir_all(&home).unwrap();
    let say = |out: Output| format!("{:?}\n{}{}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let git = |cwd: &Path, args: &[&str]| String::from_utf8_lossy(&run("git", cwd, &home, args).stdout).trim().to_string();
    git(base, &["init", "-q", "--bare", hub.to_str().unwrap()]);
    let first = say(run(env!("CARGO_BIN_EXE_aida"), base, &home, &["init", "proj"]));
    assert!(first.starts_with("Some(0)") && !first.contains("committed them"), "{first}");
    std::fs::write(base.join("proj/mine.txt"), "the user's own file\n").unwrap();
    let out = say(run(env!("CARGO_BIN_EXE_aida"), base, &home, &[&["init", "proj", "--remote", hub.to_str().unwrap()], extra].concat()));
    let branch = git(&base.join("proj"), &["rev-parse", "--abbrev-ref", "HEAD"]);
    let mine = git(&base.join("proj"), &["status", "--porcelain", "mine.txt"]).starts_with("??");
    (out, git(&hub, &["ls-tree", "-r", "--name-only", &branch]), mine)
}

#[test]
fn bug_3042_a_second_init_says_which_files_never_reached_the_server() {
    let (out, on_server, mine_untracked) = second_run(&[]);
    assert!(
        out.starts_with("Some(0)") && out.contains("were never committed"),
        "{out}"
    );
    assert!(
        !out.contains("project ready") && out.contains("&& git push"),
        "{out}"
    );
    assert!(
        !on_server.contains(".aida/config.toml") && mine_untracked,
        "{on_server}"
    );
}

#[test]
fn bug_3042_with_commit_the_second_init_commits_them_and_is_ready() {
    let (out, on_server, mine_untracked) = second_run(&["--commit"]);
    assert!(
        out.contains("were never committed") && out.contains("project ready"),
        "{out}"
    );
    assert!(
        on_server.contains(".aida/config.toml") && mine_untracked,
        "{on_server}"
    );
}
