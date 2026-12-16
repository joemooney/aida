// trace:TASK-3684 | ai:codex
use crate::test_env::{AmbientGuard, EnvVarsGuard};
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    launch-test*) for attempt in $(seq 1 100); do test -s "$2" && exit 7; sleep .02; done; exit 8 ;;
    '') exec sleep 10 ;;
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
    crate::forge_calls::flush_for_tests();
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
fn task3682_forge_call_tracks_launch_and_live_thread_scopes() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    fake_gh(&root, 5000);
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = EnvVarsGuard::set(&[("PATH", &path), ("GH_REPO", REPO)]);

    assert!(crate::resolve_gh_binary().is_some());
    let command = crate::forge::watcher_command(&root).unwrap();
    let _ = command();
    assert!(!log_path().exists());

    let ready = std::sync::Barrier::new(2);
    let launch = std::sync::Mutex::new(());
    std::thread::scope(|threads| {
        for label in ["first", "second"] {
            let (ready, command, launch) = (&ready, &command, &launch);
            threads.spawn(move || {
                let _scope = crate::forge_calls::scope(label);
                ready.wait();
                let mut cmd = command();
                cmd.args(["api", "rate_limit", "--cache", "60s"]);
                let _launch = launch.lock().unwrap();
                let out = crate::command_output_with_timeout(cmd, Duration::from_secs(3));
                assert!(out.unwrap().status.success());
            });
        }
    });
    let outer = crate::forge_calls::scope("outer");
    let inner = crate::forge_calls::scope("inner");
    drop(inner);
    crate::forge_calls::record();
    let inner = crate::forge_calls::scope("inner");
    drop(outer);
    crate::forge_calls::record();
    drop(inner);
    crate::forge_calls::record();
    let mut labels = callers();
    assert_eq!(labels.len(), 5);
    labels[..2].sort_unstable();
    assert_eq!(labels, ["first", "second", "outer", "inner", "cli"]);

    std::fs::remove_file(log_path()).unwrap();
    let mut probe = command();
    probe.arg("launch-test").arg(log_path());
    let out = crate::forge_lookup_output(probe).unwrap().unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(callers(), ["cli"]);
    let lock = std::fs::File::open(log_path().with_extension("log.lock")).unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    let _scope = crate::forge_calls::scope("stalled-log");
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        drop(lock);
    });
    assert!(crate::command_output_with_timeout(command(), Duration::from_millis(20)).is_none());
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(callers(), ["cli", "stalled-log"]);
}

/// One call to each formerly unrecorded launch, labelled by site. The merge
/// is pinned, so it makes no other GitHub read.
// trace:TASK-4013 | ai:claude
fn call_each_site(root: &Path, gh: &str) -> [anyhow::Result<()>; 3] {
    use crate::{forge_calls::scope, history_timeline::ForgeTimeSource as _};
    crate::test_exec::write_executable(&root.join("gh"), gh);
    let _checks = scope("checks-site"); // The innermost scope labels a call.
    let checks = crate::forge::github_required_checks(root, &change()).map(drop);
    let _merge = scope("merge-site");
    let merge = merge(root, &mut || Ok(()));
    let _timeline = scope("timeline-site");
    let source = crate::history_timeline::GhTimeSource::new(root);
    let timeline = source.pr_checks(9).map(drop);
    [checks, merge, timeline.map_err(anyhow::Error::msg)]
}

fn change() -> crate::forge::ChangeRef {
    crate::forge::ChangeRef {
        id: 9,
        url: String::new(),
        branch: "topic".into(),
        base: "main".into(),
        title: None,
    }
}

fn merge(root: &Path, guard: &mut dyn FnMut() -> anyhow::Result<()>) -> anyhow::Result<()> {
    use crate::forge::Forge as _;
    let mut opts = crate::forge::MergeOptions::squash();
    opts.match_head = Some("abc".into());
    let forge = crate::forge::GitHubForge::new(root);
    let sink = &mut crate::network_retry::NoopSink;
    forge.merge_change_guarded(&change(), &opts, sink, guard)?;
    Ok(())
}

#[test]
fn task4013_checks_merge_and_timeline_launches_are_recorded_once() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    // Only the fixture is on PATH, so a failed start cannot reach a real gh.
    let _env = EnvVarsGuard::set(&[("PATH", root.to_str().unwrap())]);
    let [checks, merge, timeline] = call_each_site(&root, "#!/nonexistent/interpreter\n");
    assert!(checks.unwrap_err().is::<std::io::Error>());
    assert!(format!("{:#}", merge.unwrap_err()).contains("could not invoke `gh pr merge`"));
    assert!(timeline.unwrap_err().to_string().contains("could not run"));
    crate::forge_calls::flush_for_tests();
    assert!(!log_path().exists());

    for result in call_each_site(&root, "#!/bin/sh\necho '[]'\n") {
        result.unwrap();
    }
    assert_eq!(callers(), ["checks-site", "merge-site", "timeline-site"]);
}

// trace:TASK-4013 | ai:codex
#[test]
fn task4013_slice2_docs_sweep_and_ci_launches_are_recorded_once() {
    use crate::docs_sweep::{LiveHost, SweepHost};
    use crate::forge_calls::scope;
    use crate::status_awaiting::fetch_cross_platform_ci_runs_with_args;

    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let _env = EnvVarsGuard::set(&[("PATH", root.to_str().unwrap())]);
    let call_each_site = |gh| {
        crate::test_exec::write_executable(&root.join("gh"), gh);
        let _open = scope("open_sweep_pr");
        let open = LiveHost.open_sweep_pr(&root).map(drop);
        let _create = scope("create_pr");
        let create = LiveHost.create_pr(&root, "main", "docs", "body").map(drop);
        let _ci = scope("fetch_cross_platform_ci_runs_with_args");
        let ci = fetch_cross_platform_ci_runs_with_args(&root, &[]).map(drop);
        [open, create, ci.map_err(anyhow::Error::msg)]
    };
    for result in call_each_site("#!/nonexistent/interpreter\n") {
        assert!(result.is_err());
    }
    crate::forge_calls::flush_for_tests();
    assert!(!log_path().exists());

    for result in call_each_site("#!/bin/sh\necho '[]'\n") {
        result.unwrap();
    }
    crate::forge_calls::flush_for_tests();
    let actual = if log_path().exists() {
        callers()
    } else {
        Vec::new()
    };
    assert_eq!(
        actual,
        [
            "open_sweep_pr",
            "create_pr",
            "fetch_cross_platform_ci_runs_with_args"
        ]
    );
}

// trace:TASK-4013 | ai:codex
#[test]
fn task4013_slice4_core_launches_are_recorded_once() {
    use crate::forge::{CheckRegistration, Forge as _, GitHubForge};
    use crate::forge_calls::scope;

    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let _env = EnvVarsGuard::set(&[("PATH", root.to_str().unwrap())]);
    let gh = root.join("gh");
    let forge = GitHubForge::new(&root);
    let call_each_site = || {
        let _checks = scope("checks_registered");
        let checks = forge.checks_registered(&change()).ok() == Some(CheckRegistration::Registered);
        let _open = scope("open_prs");
        let open = crate::ownership::migrate::open_prs(&root).is_ok_and(|prs| prs.is_empty());
        let _wait = scope("wait_for_pr_checks_to_register_with_gh");
        let wait = crate::pr_cmd::wait_for_pr_checks_to_register_with_gh(
            &root,
            9,
            gh.as_os_str(),
            Duration::from_millis(50),
            Duration::from_millis(5),
        )
        .is_ok();
        let _info = scope("fetch_pr_info_via_gh_bin");
        let info = crate::pr_service::fetch_pr_info_via_gh_bin(&root, 9, gh.as_os_str()).is_ok();
        let _base = scope("finish_ceremony_pr_base");
        let base = crate::pr_service::finish_ceremony_pr_base(9).as_deref() == Some("integration");
        let _api = scope("gh_api");
        let api = crate::forge::gh_api(&root, &["fixture", "--input", "-"], Some("fixture body\n"))
            .as_deref()
            .is_ok_and(|out| out == "fixture body\n");
        let _watch = scope("watch_ci");
        let watch = matches!(
            forge.watch_ci(&change()),
            Ok(crate::gate::dispatch_types::CiState::Success)
        );
        [checks, open, wait, info, base, api, watch]
    };
    crate::test_exec::write_executable(&gh, "#!/nonexistent/interpreter\n");
    assert_eq!(call_each_site(), [false; 7]);
    crate::forge_calls::flush_for_tests();
    assert!(!log_path().exists());

    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
case "$*" in
    'pr checks 9') echo 'build pass' ;;
    'pr checks 9 --watch') exit 0 ;;
    'pr list --state open --limit 1000 --json number,headRefName,headRefOid') echo '[]' ;;
    'pr view 9 --json baseRefName,headRefName,headRefOid,isCrossRepository,headRepository,isDraft') echo '{"baseRefName":"integration"}' ;;
    'pr view 9 --json baseRefName -q .baseRefName') echo integration ;;
    'api fixture --input -') IFS= read -r body && printf '%s\n' "$body" ;;
    *) exit 1 ;;
esac
"#,
    );
    assert_eq!(call_each_site(), [true; 7]);
    crate::forge_calls::flush_for_tests();
    let actual = if log_path().exists() {
        callers()
    } else {
        Vec::new()
    };
    assert_eq!(
        actual,
        [
            "checks_registered",
            "open_prs",
            "wait_for_pr_checks_to_register_with_gh",
            "fetch_pr_info_via_gh_bin",
            "finish_ceremony_pr_base",
            "gh_api",
            "watch_ci",
        ]
    );
}

#[cfg(feature = "tui")]
#[test]
fn task4013_tui_callback_records_tui_once() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    crate::tui_entry::record_tui_forge_call();
    assert_eq!(callers(), ["tui"]);
}

#[test]
fn task4013_a_merge_attempt_the_guard_refuses_is_not_recorded() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    std::fs::create_dir(root.join(".aida")).unwrap();
    let config = "[orchestrator]\nretry_max_attempts = 3\nretry_base_delay_ms = 0\n";
    std::fs::write(root.join(".aida/config.toml"), config).unwrap();
    let gh = "#!/bin/sh\necho launched >> launches\necho 'error connecting to api' >&2\nexit 1\n";
    crate::test_exec::write_executable(&root.join("gh"), gh);
    let _env = EnvVarsGuard::set(&[("PATH", root.to_str().unwrap())]);
    // Refused at once, then refused only before the retry.
    for allowed in [0, 1] {
        let mut attempts = 0;
        let error = merge(&root, &mut || {
            attempts += 1;
            anyhow::ensure!(attempts <= allowed, "guard refused");
            Ok(())
        });
        assert!(format!("{:#}", error.unwrap_err()).contains("guard refused"));
        crate::forge_calls::flush_for_tests();
        assert_eq!(root.join("launches").exists(), allowed == 1);
        assert_eq!(log_path().exists(), allowed == 1);
    }
    assert_eq!(std::fs::read(root.join("launches")).unwrap(), b"launched\n");
    assert_eq!(callers(), ["cli"]);
}

// trace:TASK-4013 | ai:codex
#[test]
fn task4013_slice5_shared_runner_counts_only_gh() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let alias = root.join("fixture-forge");
    let _env = EnvVarsGuard::set(&[
        ("PATH", root.to_str().unwrap()),
        ("AIDA_TEST_GH_BINARY", alias.to_str().unwrap()),
    ]);
    for name in ["git", "aida", "gh", "fixture-forge"] {
        crate::test_exec::write_executable(&root.join(name), "#!/bin/sh\nexit 0\n");
    }
    let run = |command| {
        assert!(
            crate::command_output_with_timeout(command, Duration::from_secs(5))
                .unwrap()
                .status
                .success()
        );
    };
    run(std::process::Command::new("git"));
    run(std::process::Command::new("aida"));
    crate::forge_calls::flush_for_tests();
    assert!(!log_path().exists(), "git and aida must not be recorded");

    run(std::process::Command::new("gh"));
    assert_eq!(callers(), ["cli"]);
    run(std::process::Command::new(&alias));
    assert_eq!(callers(), ["cli", "cli"]);
}

#[test]
fn task4013_slice5_draft_reset_records_only_successful_spawns() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let _env = EnvVarsGuard::set(&[("PATH", root.to_str().unwrap())]);
    crate::pr_cmd::return_to_draft(&root, 42);
    crate::forge_calls::flush_for_tests();
    assert!(!log_path().exists(), "gh could not start");

    crate::test_exec::write_executable(&root.join("gh"), "#!/bin/sh\nexit 1\n");
    crate::pr_cmd::return_to_draft(&root, 42);
    assert_eq!(callers(), ["cli"]);
}

#[test]
fn task4013_slice6_remaining_launches_are_recorded_once() {
    use crate::gate::rework_hold_release::post_audit_comment;
    use crate::session_start::{self, ReviewForge};

    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let _env = EnvVarsGuard::set(&[("PATH", root.to_str().unwrap())]);
    let rows: [(&str, fn(ReviewForge, &Path)); 5] = [
        ("query_pr_metadata", |forge, root| {
            let _ = session_start::query_pr_metadata(forge, 42, root);
        }),
        ("query_pr_source_branch", |forge, root| {
            let _ = session_start::query_pr_source_branch(forge, 42, root);
        }),
        ("run_forge_cli", |forge, root| {
            let _ = crate::merge_hold::run_forge_cli(root, forge.cli_name(), &[]);
        }),
        ("run_forge_cli_stdout_bounded_with", |forge, root| {
            let _ = crate::merge_hold::run_forge_cli_stdout_bounded_with(
                root,
                forge.cli_name(),
                &[],
                Duration::from_secs(5),
            );
        }),
        ("post_audit_comment", |forge, root| {
            let result = post_audit_comment(root, forge.forge_kind(), 42, "o/r", "audit log");
            assert_eq!(result.is_ok(), forge == ReviewForge::GitLab, "{result:?}");
        }),
    ];
    let mut failures = Vec::new();
    let mut previous = 0;
    let failure = "#!/bin/sh\nprintf '%s\\0' \"$@\" > args\nexit 1\n";
    let success = "#!/bin/sh\nexit 0\n";
    for (case, forge, script, expected) in [
        ("missing gh", ReviewForge::GitHub, None, 0),
        ("gh exits 1", ReviewForge::GitHub, Some(failure), 1),
        ("glab exits 0", ReviewForge::GitLab, Some(success), 0),
    ] {
        if let Some(script) = script {
            crate::test_exec::write_executable(&root.join(forge.cli_name()), script);
        }
        for (name, run) in rows {
            run(forge, &root);
            crate::forge_calls::flush_for_tests();
            let current = match std::fs::read_to_string(log_path()) {
                Ok(log) => log.lines().count(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(error) => panic!("read forge log: {error}"),
            };
            if current != previous + expected {
                failures.push(format!(
                    "{name}, {case}: records {previous} -> {current}, expected +{expected}"
                ));
            }
            previous = current;
        }
    }
    assert!(std::fs::read("args").unwrap() == b"pr\0comment\x0042\0-R\0o/r\0--body\0audit log\0");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
