// trace:TASK-3684 | ai:codex
use crate::test_env::{AmbientGuard, EnvVarsGuard};
use std::path::{Path, PathBuf};

const REPO: &str = "github.com/fixture/project";

fn init_repo(root: &Path) {
    for args in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/fixture/project.git",
        ],
    ] {
        let output = crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }
}

fn fake_gh(root: &Path, remaining: u64) -> String {
    let gh = root.join("gh");
    crate::test_exec::write_executable(
        &gh,
        &format!(
            r#"#!/bin/sh
case "$*" in
    --version) echo 'gh version 2.60.0' ;;
    'api rate_limit --cache 60s')
        echo '{{"resources":{{"core":{{"limit":5000,"remaining":{remaining}}}}}}}' ;;
    'run list --branch topic --limit 1 --json databaseId') echo '[{{"databaseId":42}}]' ;;
    'run watch 42') echo watched > watch-result ;;
    'pr list --head topic --state open --json number,headRefOid,statusCheckRollup,labels --limit 1')
        echo '[{{"number":7,"statusCheckRollup":[{{"name":"build","status":"COMPLETED","conclusion":"SUCCESS"}}]}}]' ;;
    *) echo "unexpected forge command: $*" >&2; exit 1 ;;
esac
"#
        ),
    );
    gh.into_os_string().into_string().unwrap()
}

fn log_path() -> PathBuf {
    crate::test_home::test_home().join(".aida/forge-calls.log")
}

fn callers() -> Vec<String> {
    std::fs::read_to_string(log_path())
        .unwrap()
        .lines()
        .map(|line| {
            let (timestamp, caller) = line.split_once(' ').unwrap();
            timestamp.parse::<i64>().unwrap();
            caller.to_owned()
        })
        .collect()
}

#[test]
fn task3684_standalone_review_watch_labels_forge_calls() {
    // Caller state, PATH and the log all belong to this exact test child.
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    // Store discovery will not adopt a configuration at the temp root itself.
    let root = std::env::current_dir().unwrap().join("checkout");
    std::fs::create_dir(&root).unwrap();
    std::env::set_current_dir(&root).unwrap();
    init_repo(&root);
    fake_gh(&root, 999);
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = AmbientGuard::hermetic_with_seat_and(
        &root,
        "advisor",
        &["reviewer"],
        &[("PATH", Some(&path)), ("GIT_ALLOW_PROTOCOL", Some("file"))],
    );

    use clap::Parser;
    #[derive(Parser)]
    struct WatchCli {
        #[command(flatten)]
        args: crate::review_watch::ReviewWatchArgs,
    }
    let args = WatchCli::parse_from(["watch", "--once"]).args;
    let error = crate::review_watch::run(&args).unwrap_err();
    assert!(
        error.is::<crate::review_watch::forge::WatchThrottle>(),
        "{error:#}"
    );
    assert!(error.to_string().contains("999/5000"));
    assert_eq!(callers(), ["review-watch"]);
}

#[test]
fn task3684_main_watch_labels_forge_calls() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    init_repo(&root);
    let gh = fake_gh(&root, 999);
    let _env = EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", &gh), ("GIT_ALLOW_PROTOCOL", "file")]);

    let notes = crate::main_watch::live_pass(&root).unwrap();
    assert!(
        notes.iter().any(|note| note.contains("999/5000")),
        "{notes:?}"
    );
    assert_eq!(callers(), ["main-watch"]);
}

#[test]
fn task3684_seat_watcher_labels_forge_calls() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    init_repo(&root);
    let gh = fake_gh(&root, 5000);
    let _env = EnvVarsGuard::set(&[
        ("AIDA_TEST_GH_BINARY", &gh),
        ("GH_REPO", REPO),
        ("GIT_ALLOW_PROTOCOL", "file"),
    ]);

    assert_eq!(
        crate::ci_watch::watch_ci_terminal(Some(&root), "topic"),
        crate::CiProbe::Green { pr_number: 7 }
    );
    assert_eq!(
        std::fs::read_to_string(root.join("watch-result")).unwrap(),
        "watched\n"
    );
    let labels = callers();
    assert!(!labels.is_empty());
    assert!(
        labels.iter().all(|caller| caller == "seat-watcher"),
        "{labels:?}"
    );
}

#[test]
fn task3684_watcher_command_closure_records_its_call() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let gh = fake_gh(&root, 5000);
    let _env = EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", &gh), ("GH_REPO", REPO)]);

    assert!(!log_path().exists());
    let command = crate::forge::watcher_command(&root).unwrap();
    // Resolving the executable records a call before the closure is invoked.
    assert_eq!(callers(), ["cli"]);
    let _ = command();
    assert_eq!(callers(), ["cli", "cli"]);
}
