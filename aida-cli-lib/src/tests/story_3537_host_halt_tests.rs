//! STORY-3537 S1a: the host halt reader and the early check at each entry.
// trace:STORY-3537 | ai:claude
use super::*;

const FLEET_HALT: &str = "version = 1\nscope = \"fleet\"\nactor = \"op (uid 1)\"\n\
                          reason = \"incident\"\nstarted_at = \"2026-12-13T00:00:00Z\"\n";

fn put(store: &Path, rel: &str, body: &str) -> std::path::PathBuf {
    let path = store.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    path
}

fn tree(root: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        out.push(entry.path());
        out.extend(tree(&entry.path()));
    }
    out.sort();
    out
}

fn is_halt(err: &anyhow::Error) -> bool {
    crate::orchestrator_leases::exit_code_for_error(err) == EXIT_CODE
}

#[test]
fn story_3537_host_halt_absent_record_is_clear() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(status(tmp.path()), None, "an empty store");
    std::fs::create_dir_all(tmp.path().join(HOST_DIR)).unwrap();
    assert_eq!(status(tmp.path()), None, "an empty halt directory");
    put(
        tmp.path(),
        "coordination/host-halts/some-other-host.toml",
        "junk",
    );
    assert_eq!(status(tmp.path()), None, "another host's record");
    assert_eq!(status(&tmp.path().join("missing")), None, "no store");
    let file_store = put(tmp.path(), "requirements.yaml", "");
    assert_eq!(status(&file_store), None, "a file store");
}

#[test]
fn story_3537_host_halt_record_refuses_with_exit_38() {
    let tmp = tempfile::tempdir().unwrap();
    put(tmp.path(), FLEET, FLEET_HALT);
    let err = refuse_launch(tmp.path()).unwrap_err();
    assert!(is_halt(&err), "{err:#}");
    assert_eq!(
        err.to_string(),
        "all hosts halted by op (uid 1) since 2026-12-13T00:00:00Z: incident; \
         clear with 'aida host clear --all'"
    );
    let Some(host) = this_host() else { return };
    std::fs::remove_file(tmp.path().join(FLEET)).unwrap();
    let body = FLEET_HALT.replace("\"fleet\"", &format!("\"host\"\nhost = \"{host}\""));
    put(tmp.path(), &format!("{HOST_DIR}/{host}.toml"), &body);
    let why = status(tmp.path()).expect("this host's record refuses");
    assert!(
        why.starts_with(&format!("host {host} halted by op")),
        "{why}"
    );
}

#[test]
fn story_3537_host_halt_unreadable_record_refuses_naming_the_path() {
    let bad: [&str; 5] = [
        "not toml",
        &format!("{FLEET_HALT}extra = 1\n"),
        &FLEET_HALT.replace("\"fleet\"", "\"host\""),
        &FLEET_HALT.replace("incident", ""),
        &format!("{FLEET_HALT}# {}\n", "x".repeat(4096)),
    ];
    for body in bad {
        let tmp = tempfile::tempdir().unwrap();
        let path = put(tmp.path(), FLEET, body);
        let why = status(tmp.path()).expect(body);
        assert!(
            why.contains(&format!("unreadable at {}", path.display())),
            "{why}"
        );
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(FLEET)).unwrap();
    assert!(status(tmp.path()).unwrap().contains("not a regular file"));
    #[cfg(unix)]
    {
        let real = put(tmp.path(), "elsewhere/host-halt-fleet.toml", FLEET_HALT);
        let link = |at: &str, to: &Path| {
            let tmp = tempfile::tempdir().unwrap();
            let at = tmp.path().join(at);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, &at).unwrap();
            status(tmp.path()).expect("a link refuses")
        };
        assert!(link(FLEET, &real).contains("unreadable at"));
        assert!(link("coordination", real.parent().unwrap()).contains("not a plain directory"));
        let fifo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(fifo.path().join("coordination")).unwrap();
        let path = std::ffi::CString::new(fifo.path().join(FLEET).to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(status(fifo.path()).unwrap().contains("not a regular file"));
    }
}

/// Every launching `queue work` route refuses before any change while
/// halted; with no record it reaches main's own outcome, not a halt.
#[test]
fn story_3537_host_halt_queue_work_entry_refuses_before_any_change() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let store = project.join(".aida-store");
    let storage = crate::Storage::new(&store);
    let prev = crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
        project_root: project.clone(),
        stdin_is_terminal: false,
        stdout_is_terminal: false,
        stderr_is_terminal: false,
    }));
    let run = |argv: &str| {
        let cli = crate::TEST_CLI
            .try_parse_from(argv.split_whitespace())
            .unwrap();
        let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
        crate::queue_cmd::handle_queue_command(&args.inner, &storage, &store)
    };
    let routes = [
        "aida queue work TASK-1 --no-pull",
        "aida queue work TASK-1 --no-pull --no-human",
        "aida queue work TASK-1 --no-pull --auto-complete",
        "aida queue work --drain --no-pull",
    ];
    for argv in routes {
        if let Err(err) = run(argv) {
            assert!(!is_halt(&err), "no record: {argv}: {err:#}");
        }
    }
    let record = put(&store, FLEET, FLEET_HALT);
    let before = tree(tmp.path());
    for argv in routes {
        assert!(is_halt(&run(argv).unwrap_err()), "{argv}");
        assert_eq!(tree(tmp.path()), before, "{argv}");
    }
    if let Err(err) = run("aida queue work TASK-1 --no-pull --dry-run") {
        assert!(!is_halt(&err), "a preview still runs: {err:#}");
    }
    std::fs::remove_file(record).unwrap();
    crate::test_ambient::replace(prev);
}

/// `aida agent new` refuses interactive, headless and `--bg` launches while
/// halted; its no-spawn preview and every launch with no record run.
#[test]
fn story_3537_host_halt_agent_new_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let check = |argv: &str| {
        let cli = crate::TEST_CLI
            .try_parse_from(argv.split_whitespace())
            .unwrap();
        let args = cli.command.registered::<crate::agent_launch::AgentArgs>();
        crate::agent_launch::refuse_halted_agent_new(&args.inner, tmp.path())
    };
    let launches = [
        "aida agent new",
        "aida agent new claude",
        "aida agent new codex --bg",
    ];
    for argv in launches.iter().chain(&["aida agent new claude --no-exec"]) {
        check(argv).unwrap_or_else(|e| panic!("no record: {argv}: {e:#}"));
    }
    put(tmp.path(), FLEET, FLEET_HALT);
    for argv in launches {
        assert!(is_halt(&check(argv).unwrap_err()), "{argv}");
    }
    check("aida agent new claude --no-exec").expect("a preview still runs");
}

/// The standalone reviewer refuses at its entry, so the prior round's
/// verdict is kept (Row D never runs).
#[test]
fn story_3537_host_halt_reviewer_entry_keeps_the_prior_verdict() {
    let tmp = tempfile::tempdir().unwrap();
    let verdict = put(
        tmp.path(),
        ".aida/review-verdicts/PR-7.json",
        "{\"verdict\":\"Approved\"}",
    );
    put(tmp.path(), FLEET, FLEET_HALT);
    let err = crate::queue_cmd::run_standalone_reviewer(
        tmp.path(),
        7,
        crate::QueueWorkLaunch::Fresh("019e0000-0000-7000-8000-000000000007".into()),
        "/aida-review --pr 7",
        None,
        "PR-7",
        "pr-7",
        "reviewer",
        tmp.path(),
        true,
        true,
        &verdict,
        false,
        crate::session::HeadlessVendor::Claude,
        None,
        tmp.path(),
    )
    .unwrap_err();
    assert!(is_halt(&err), "{err:#}");
    assert_eq!(
        std::fs::read_to_string(&verdict).unwrap(),
        "{\"verdict\":\"Approved\"}"
    );
}
