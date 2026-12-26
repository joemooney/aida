//! TASK-3961: a first `aida init` in a fresh HOME and repository prints a
//! short, jargon-free guide: no wall of host-readiness FAIL lines, one line
//! pointing at the details, and no role / advisor / bypass setup chatter.
// trace:TASK-3961 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::path::Path;
use std::process::{Command, Output};

fn run(cmd: &mut Command) -> Output {
    cmd.output().expect("spawn")
}

fn git(repo: &Path, args: &[&str]) {
    let out = run(test_git::git_command().args(args).current_dir(repo));
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
fn task3961_fresh_init_output_is_short_and_jargon_free() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonical tempdir");
    let (repo, home) = (base.join("repo"), base.join("home"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Task 3961 Test"]);
    std::fs::write(repo.join("greet.py"), "print('hi')\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

    // A plain first run: no opt-out flags, as a new user types it.
    let out = run(Command::new(env!("CARGO_BIN_EXE_aida"))
        .arg("init")
        .current_dir(&repo)
        .env("HOME", &home)
        .env("AIDA_TELEMETRY", "0")
        .env("NO_COLOR", "1")
        .env_remove("AIDA_OUTPUT_FORMAT")
        .env_remove("AIDA_SESSION_ROLE"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "aida init: {stdout}\n{stderr}");
    let all = format!("{stdout}\n{stderr}");

    // AC1 / AC4: no FAIL wall; one summary line names where the details are.
    let fails: Vec<&str> = all
        .lines()
        .filter(|l| l.trim_start().starts_with("FAIL"))
        .collect();
    assert!(fails.is_empty(), "FAIL lines in first-run init: {fails:?}");
    assert!(!all.contains("UsernsBlocked"), "{all}");
    let pointers = all
        .lines()
        .filter(|l| l.contains("aida doctor --lane-host"))
        .count();
    assert_eq!(pointers, 1, "exactly one details pointer:\n{all}");

    // AC2: the first-run guide carries the loop, not role/seat jargon.
    assert!(all.contains("The loop:"), "{all}");
    // `aida done` needs the owner's role, so its line comes first, in the form
    // that also works with the shell helper. trace:BUG-3023 | ai:claude
    let enter = all.find("\n    eval \"$(command aida role enter advisor)\"\n");
    let done = all.find("\n    aida done ");
    assert!(enter.is_some() && enter < done, "{all}");
    let end = all.find("\n    eval \"$(command aida role end)\"\n");
    assert!(done < end, "{all}");
    for jargon in [
        "global roles installed",
        "starter global role",
        "Agent bypass confirmation",
        "set up as the implementer",
    ] {
        assert!(
            !all.contains(jargon),
            "first-run init mentions {jargon:?}:\n{all}"
        );
    }

    // Each printed `aida` line runs as it stands, pasted whole into a shell.
    // Without the role `aida done` refuses and names the printed command.
    #[cfg(unix)]
    {
        let bin = Path::new(env!("CARGO_BIN_EXE_aida")).parent().unwrap();
        let mut lines: Vec<&str> = all.lines().filter(|l| l.starts_with("    aida ")).collect();
        assert_eq!(lines.len(), 4, "add, list, done, show:\n{all}");
        // Other steps that need the role name it the same way. trace:BUG-3024 | ai:claude
        let edit = lines[2].replace(" done ", " edit ");
        let (approve, mode) = (
            format!("{edit} --status approved"),
            format!("{edit} --mode drive"),
        );
        let advance = lines[2].replace(" done ", " queue advance ");
        let refused = [
            lines[2],
            &approve,
            &mode,
            &advance,
            "aida add Two --mode drive",
            "aida add Three --status approved --queue",
        ];
        lines.extend(&refused[1..]);
        let mut added = String::new();
        for line in lines {
            // `<ID>` (IDs from a shared block) stands for the ID that add prints.
            let line = &line.replace("<ID>", &added);
            let out = run(Command::new("sh")
                .args(["-c", "PATH=\"$1:$PATH\"; eval \"$2\"", "sh"])
                .arg(bin)
                .arg(line)
                .current_dir(&repo)
                .env("HOME", &home)
                .env("AIDA_OUTPUT_FORMAT", "human")
                .env("AIDA_TELEMETRY", "0")
                .env_remove("AIDA_SESSION_ROLE"));
            let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
            if refused.iter().any(|r| r.replace("<ID>", &added) == *line) {
                let command = "`eval \"$(command aida role enter advisor)\"`";
                assert!(text.contains(command), "{line}: {text}");
                // `queue advance` reports the refusal and exits with 0.
                assert!(
                    !out.status.success() || line.contains(" advance "),
                    "{line}"
                );
                continue;
            }
            assert!(out.status.success(), "{line}: {text}");
            if let Some((_, rest)) = text.split_once("Added: ") {
                added = rest.split(' ').next().unwrap().to_string();
            }
        }
    }
}
