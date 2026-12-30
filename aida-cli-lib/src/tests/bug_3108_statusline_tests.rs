// trace:BUG-3108 | ai:codex
use crate::test_env::{
    run_path_isolated_test, run_path_isolated_test_output, EnvVarGuard, EnvVarsGuard,
};
use crate::test_git::{commit_fixture, submodule::git};
use aida_core::mailbox_logical::WorktreeList;
use std::{fs, path::Path};

fn fixture(base: &Path, count: usize) -> std::path::PathBuf {
    let root = base.join("sample");
    fs::create_dir_all(root.join(".aida")).unwrap();
    commit_fixture(&root);
    fs::write(root.join(".git/info/exclude"), ".aida/\n").unwrap();
    for i in 0..count {
        let path = base.join(format!("wt{i}"));
        git(
            &root,
            &["worktree", "add", "--detach", "-q", path.to_str().unwrap()],
        );
    }
    root
}

fn render(args: &[&str]) -> Option<std::path::PathBuf> {
    let cli = crate::command_registry::parse_from(
        ["aida", "statusline", "--color", "never"]
            .into_iter()
            .chain(args.iter().copied()),
    );
    let crate::cli::Command::Registered(invocation) = cli.command;
    let mut root = None;
    crate::statusline_cmd::run_statusline(&invocation.matches, &mut root).unwrap();
    root
}

#[test]
fn bug_3108_golden() {
    if let Some(out) = run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let (_, output) = stdout.split_once("BEGIN\n").unwrap();
        let (lines, _) = output.split_once("END\n").unwrap();
        // Captured from the unmodified binary on the same fixtures.
        assert_eq!(lines, concat!(
            "αιδα · sample · role:implementer (default)\n",
            "\x1b]2;αιδα · sample · role:implementer (default)\x07",
            "Sonnet · ctx:75% · αιδα · sample · role:implementer (default)\n",
            "αιδα · sample · role:implementer (default) · ⌂!\n",
            "αιδα · wt0 · role:implementer (default) · @BUG-7 [sess:BUG-7@main] · sess:BUG-7@main · wt:wt0\n",
            "αιδα · wt0 · drain:1/1 BUG-7 · role:implementer (default) · @BUG-7 [sess:BUG-7@main] · sess:BUG-7@main · wt:wt0\n",
            "αιδα · wt0 · role:implementer (default) · @BUG-7 [sess:BUG-7@main] · sess:BUG-7@main · wt:wt0 · idle eligible:1\n",
        ));
        return;
    }
    let _env = EnvVarsGuard::set(&[("COLUMNS", "160"), ("AIDA_BG_FETCH", "0")]);
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path(), 1);
    let wt = dir.path().join("wt0").canonicalize().unwrap();
    std::env::set_current_dir(&root).unwrap();
    println!("BEGIN");
    render(&[]);
    assert_eq!(render(&["title"]), Some(root.clone()));
    let payload = dir.path().join("payload");
    fs::write(
        &payload,
        r#"{"model":{"display_name":"Sonnet"},"context_window":{"used_percentage":25}}"#,
    )
    .unwrap();
    use std::os::fd::AsRawFd;
    let input = fs::File::open(payload).unwrap();
    // SAFETY: this isolated child owns stdin and the file remains open.
    assert_eq!(
        unsafe { libc::dup2(input.as_raw_fd(), libc::STDIN_FILENO) },
        0
    );
    render(&["--client", "claude"]);
    fs::write("dirty", "").unwrap();
    render(&[]);
    fs::remove_file("dirty").unwrap();
    fs::create_dir_all(wt.join(".aida/sessions")).unwrap();
    fs::write(
        wt.join(".aida/sessions/lease.toml"),
        format!(
            r#"
id = "a001"
scope = "BUG-7"
slug = "bug-7"
owner = "test"
worktree_path = {}
branch = "main"
started_at = "2024-01-01T00:00:00Z"
hostname = "test"
"#,
            aida_core::toml_quote::toml_string(wt.to_str().unwrap())
        ),
    )
    .unwrap();
    std::env::set_current_dir(&wt).unwrap();
    assert_eq!(render(&[]), Some(root.clone()));
    let state = root.join(".aida/drain-state.json");
    fs::write(&state, r#"{"command":"drain","orchestrator_pid":1,"mode":"single","members":[{"spec":"BUG-7","state":"in-phase-1"}],"current":"BUG-7","started_at":"now","on_drain_complete":""}"#).unwrap();
    let lock = serde_json::json!({
            "pid": std::process::id(), "started_at_utc": "now", "command": "drain", "host": "test"
    });
    fs::write(root.join(".aida/drain.lock"), lock.to_string()).unwrap();
    render(&[]);
    fs::remove_file(state).unwrap();
    let now = chrono::Utc::now();
    let cache = serde_json::json!({
            "observations": [{"pr":7,"title":"BUG-7","branch":"bug-7","head_sha":"abc",
                "kind":"unreviewed-push","observed_at":now,
                "first_observed_at":now - chrono::Duration::minutes(25)}]
    });
    fs::write(root.join(".aida/idle-eligible.json"), cache.to_string()).unwrap();
    render(&[]);
    println!("END");
}

#[test]
fn bug_3108_git_count() {
    if run_path_isolated_test() {
        return;
    }
    let counts = [3, 40].map(|size| count_calls(size, false));
    assert_eq!(counts[0], counts[1]);
}

#[test]
fn bug_3108_failed_listing() {
    if run_path_isolated_test() {
        return;
    }
    count_calls(3, true);
}

fn count_calls(size: usize, fail: bool) -> usize {
    let real = std::process::Command::new("which")
        .arg("git")
        .output()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path(), size - 1);
    std::env::set_current_dir(&root).unwrap();
    let log = dir.path().join("calls");
    crate::test_exec::write_executable(
            &dir.path().join("git"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in *'worktree list'*) test ! -f '{}' || exit 1;; esac\nexec '{}' \"$@\"\n",
                log.display(),
                dir.path().join("fail").display(),
                std::str::from_utf8(&real.stdout).unwrap().trim()
            ),
        );
    let _path = EnvVarGuard::prepend_path(dir.path());
    if fail {
        fs::write(dir.path().join("fail"), "").unwrap();
        let wt = dir.path().join("wt0");
        std::env::set_current_dir(&wt).unwrap();
        assert_eq!(render(&[]), Some(wt));
    } else {
        assert_eq!(render(&[]), Some(root));
    }
    let calls = fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("worktree list").count(), 1, "{calls}");
    assert_eq!(calls.matches("status --porcelain=v2").count(), 1, "{calls}");
    let count = calls.lines().count();
    assert!(count <= 8, "{calls}");
    count
}

#[test]
fn bug_3108_usage_root() {
    if run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let main = fixture(dir.path(), 1);
    let wt = dir.path().join("wt0");
    fs::create_dir_all(wt.join(".aida")).unwrap();
    fs::write(wt.join(".aida/config.toml"), "").unwrap();
    let disabled = "[telemetry]\nenabled = false";
    fs::write(main.join(".aida/config.toml"), disabled).unwrap();
    std::env::set_current_dir(&wt).unwrap();
    let root = render(&[]);
    assert_eq!(root.as_deref(), Some(main.as_path()));
    assert!(!crate::usage::is_enabled(root.as_deref()));
    std::env::set_current_dir("/").unwrap();
    assert_eq!(render(&[]), None);
    fs::write(main.join(".aida/seat-clone.toml"), "").unwrap();
    std::env::set_current_dir(&main).unwrap();
    assert_eq!(render(&[]), None);
}

#[test]
fn bug_3108_list_parity() {
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path(), 1);
    let wt = dir.path().join("wt0");
    let limits = crate::mailbox_view::explicit_limits();
    let list = WorktreeList::read(&wt, &limits);
    let main = crate::worktree_gc::main_worktree_root_with(&wt, || list.main(&wt));
    assert_eq!(main, crate::main_worktree_root_from(&wt));
    assert_eq!(main, root);
    let foreign = fixture(&dir.path().join("foreign"), 0);
    assert!(WorktreeList::read(&foreign, &limits).main(&wt).is_none());
    let now = chrono::Utc::now();
    assert_eq!(
        crate::idle_eligible::collect(&wt, None, now).len(),
        crate::idle_eligible::collect_at(&main, None, now).len()
    );
    assert_eq!(
        crate::agent_handle::current_session_row_in(&wt),
        crate::agent_handle::session_row_at(&main)
    );
    let facts = crate::mailbox_root::mail_identity_at(Some(&main));
    let audience = aida_core::mailbox_logical::ResolvedAudience::from_facts(&facts);
    let store = wt.join(".aida-store");
    let (_, mail) = crate::mailbox_view::snapshot_view_with_list(
        &wt,
        &store,
        &audience,
        &aida_core::mailbox_logical::Query::Inbox,
        &limits,
        Some(list),
    );
    assert!(!mail.is_partial());
    assert_eq!(
        crate::statusline_counts::urgent_count(&mail),
        crate::read_urgent_unread_count_for(&wt, &audience, &limits)
    );
}
