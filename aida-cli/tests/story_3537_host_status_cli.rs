#![cfg(target_os = "linux")]
//! `aida host status [--check]` through the real top-level CLI in a Git-store
//! project: an absent halt record is clear (exit 0), a fleet halt refuses with
//! exit 38, and a malformed record, a FIFO, a dangling link or a linked
//! coordination directory fails closed, naming the path, without blocking.
//! `aida host halt` and `aida host clear` round-trip through the same CLI.
// trace:STORY-3537 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::os::unix::fs::symlink;
use std::process::Command;

const AIDA: &str = env!("CARGO_BIN_EXE_aida");

/// Run `cmd args` hermetically in `repo`; it must exit `code` and print `needle`.
fn expect(mut cmd: Command, args: &str, repo: &std::path::Path, code: i32, needle: &str) {
    cmd.args(args.split(' ')).current_dir(repo).env_clear();
    cmd.envs([("PATH", "/usr/bin:/bin"), ("USER", "fixture-human")]);
    cmd.env("HOME", repo.parent().unwrap().join("home"));
    cmd.envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_AUTHOR_NAME", "F")]);
    cmd.envs([("GIT_COMMITTER_NAME", "F"), ("EMAIL", "f@x.test")]);
    cmd.envs([("AIDA_TELEMETRY", "0"), ("NO_COLOR", "1")]);
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A deadline, so a blocking-open mutant fails instead of hanging. trace:STORY-3537 | ai:claude
    let mut child = cmd.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("{args:?} did not finish within its deadline");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    let ok = out.status.code() == Some(code) && text.contains(needle);
    assert!(ok, "{:?} wanted {code} {needle:?}: {text}", out.status);
    let tty = cmd.get_program() == "script"; // a pty ends lines in \r\n. trace:STORY-3537 | ai:claude
    let ctl = (out.stdout.iter())
        .chain(&out.stderr)
        .any(|b| b.is_ascii_control() && !matches!(b, b'\n' | b'\t') && !(tty && *b == b'\r'));
    assert!(!ctl, "{args:?} printed a raw control byte: {text:?}");
}

#[test]
fn story_3537_host_status_cli_clear_halted_and_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    for args in ["init -q -b main", "commit -q --allow-empty -m base"] {
        expect(test_git::git_command(), args, &repo, 0, "");
    }
    test_git::enroll_synthetic_home(&repo);
    let init = "init --force --no-skills --no-hooks --no-post-hooks --no-agent-config --no-roles";
    expect(Command::new(AIDA), init, &repo, 0, "");
    let (check, store) = ("host status --check", repo.join(".aida-store"));
    let fleet = store.join("coordination/host-halt-fleet.toml");
    expect(Command::new(AIDA), check, &repo, 0, "not halted");

    // An operator at a terminal halts, status refuses, clear, status is clear. trace:STORY-3537 | ai:claude
    // The binary path is one single-quoted shell word. trace:STORY-3537 | ai:claude
    let quoted = format!("'{}'", AIDA.replace('\'', r"'\''"));
    let operator = |args: &str, needle: &str| {
        let mut pty = Command::new("script");
        pty.args(["-qec", &format!("exec {quoted} host {args}")]);
        expect(pty, "/dev/null", &repo, 0, needle);
    };
    operator("halt --all --reason drill-7", "all hosts halted by");
    expect(
        Command::new(AIDA),
        check,
        &repo,
        38,
        ": drill-7; launches refused",
    );
    operator("clear --all", "cleared the halt on all hosts");
    expect(Command::new(AIDA), check, &repo, 0, "not halted");
    // Bare halt and clear route to this host's record, never the fleet's. trace:STORY-3537 | ai:claude
    let host = Command::new("uname").arg("-n").output().unwrap().stdout;
    let host = String::from_utf8(host).unwrap().trim().to_ascii_lowercase();
    let mine = store.join(format!("coordination/host-halts/{host}.toml"));
    operator("halt --reason drill-8", &format!("host {host} halted by"));
    assert!(mine.is_file() && !fleet.exists());
    expect(
        Command::new(AIDA),
        check,
        &repo,
        38,
        ": drill-8; launches refused",
    );
    operator("clear", &format!("cleared the halt on host {host}"));
    assert!(!mine.exists() && !fleet.exists());

    let rec = "version = 1\nscope = 'fleet'\nactor = 'operator'\nreason = 'incident 42'\n";
    std::fs::create_dir_all(fleet.parent().unwrap()).unwrap();
    std::fs::write(&fleet, format!("{rec}started_at = '2026-12-14T00:00:00Z'")).unwrap();
    let halted = "all hosts halted by operator since 2026-12-14T00:00:00Z: incident 42";
    expect(Command::new(AIDA), check, &repo, 38, halted);
    let shown = format!("HALTED: {halted}");
    expect(Command::new(AIDA), "host status", &repo, 0, &shown);

    let unreadable = format!("halt state unreadable at {}/coordination/", store.display());
    let refused = |case: &str| {
        eprintln!("case: {case}");
        expect(Command::new(AIDA), check, &repo, 38, &unreadable);
        let _ = std::fs::remove_file(&fleet);
    };
    std::fs::write(&fleet, rec).unwrap();
    refused("malformed");
    let fifo = fleet.to_str().unwrap();
    expect(Command::new("mkfifo"), fifo, &repo, 0, "");
    refused("fifo");
    let outside = &root.join("outside");
    symlink(outside, &fleet).unwrap();
    refused("dangling link");
    std::fs::rename(store.join("coordination"), outside).unwrap();
    symlink(outside, store.join("coordination")).unwrap();
    refused("linked coordination directory");
    std::fs::remove_file(store.join("coordination")).unwrap();
    std::fs::rename(outside, store.join("coordination")).unwrap();

    // trace:STORY-3537 | ai:claude
    let aida =
        |args: &str, code, needle: &str| expect(Command::new(AIDA), args, &repo, code, needle);
    eprintln!("case: control bytes never reach the terminal");
    std::fs::write(&fleet, "version = 1\nscope = '\x1b]0;x\x07\x1b[2J'\n").unwrap();
    aida(check, 38, "malformed TOML at line 2");
    std::fs::remove_file(&fleet).unwrap();

    eprintln!("case: a halt for this host alone refuses; another host's does not");
    let host_rec = |h: &str| {
        let body = rec.replace("'fleet'", &format!("'host'\nhost = '{h}'"));
        let path = store.join(format!("coordination/host-halts/{h}.toml"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{body}started_at = '2026-12-14T00:00:00Z'")).unwrap();
        path
    };
    let mine = host_rec(&host);
    aida(check, 38, &format!("host {host} halted by operator"));
    std::fs::remove_file(mine).unwrap();
    host_rec("zz-another-host");
    aida(check, 0, "not halted");

    eprintln!("case: an unverified or missing store is unavailable, never clear");
    let (placeholder, missing) = (root.join("placeholder"), root.join("missing"));
    std::fs::create_dir(&placeholder).unwrap();
    let file_check = |p: &std::path::Path| format!("--file {} {check}", p.display());
    aida(&file_check(&placeholder), 38, "not a verified AIDA store");
    aida(&file_check(&missing), 38, "store is unavailable");
    std::fs::rename(&store, root.join("stashed-store")).unwrap();
    std::fs::create_dir(&store).unwrap();
    aida(check, 38, "not a verified AIDA store");
}
