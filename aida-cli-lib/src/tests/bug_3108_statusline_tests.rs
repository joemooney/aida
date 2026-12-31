// trace:BUG-3108 | ai:codex
use crate::test_env::{
    run_path_isolated_test, run_path_isolated_test_output, EnvVarGuard, EnvVarsGuard,
};
use crate::test_git::{commit_fixture, submodule::git};
use aida_core::mailbox_logical::WorktreeList;
use std::{fs, path::Path};

// trace:BUG-3108 | ai:codex
const UNCACHED: &str = "[statusline]\nkeep_seconds = 0";

fn fixture(base: &Path, count: usize) -> std::path::PathBuf {
    let root = project(base, count);
    // The golden lines include untracked session, drain and idle fixtures.
    fs::write(root.join(".git/info/exclude"), ".aida/\n").unwrap();
    for checkout in [&root, &base.join("wt0")] {
        if checkout.exists() {
            fs::create_dir_all(checkout.join(".aida")).unwrap();
            fs::write(checkout.join(".aida/config.toml"), UNCACHED).unwrap();
        }
    }
    root
}

fn project(base: &Path, count: usize) -> std::path::PathBuf {
    let root = base.join("sample");
    fs::create_dir_all(root.join(".aida")).unwrap();
    commit_fixture(&root);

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
    idle_fixture(&root);
    render(&[]);
    println!("END");
}

fn idle_fixture(root: &Path) {
    let now = chrono::Utc::now();
    let cache = serde_json::json!({
            "observations": [{"pr":7,"title":"BUG-7","branch":"bug-7","head_sha":"abc",
                "kind":"unreviewed-push","observed_at":now,
                "first_observed_at":now - chrono::Duration::minutes(25)}]
    });
    fs::write(root.join(".aida/idle-eligible.json"), cache.to_string()).unwrap();
}

#[test]
fn bug_3108_git_count() {
    if run_path_isolated_test() {
        return;
    }
    let enter = |dir: &Path| std::env::set_current_dir(dir).unwrap();
    let counts = [3, 40].map(|size| count_calls(size, false, enter));
    assert_eq!(counts[0], counts[1]);
}

#[test]
fn bug_3108_failed_listing() {
    if run_path_isolated_test() {
        return;
    }
    count_calls(3, true, |dir| std::env::set_current_dir(dir).unwrap());
}

// The caller changes the folder, behind its own isolation.
fn count_calls(size: usize, fail: bool, enter: fn(&Path)) -> usize {
    let real = std::process::Command::new("which")
        .arg("git")
        .output()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path(), size - 1);
    enter(&root);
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
        enter(&wt);
        assert_eq!(render(&[]), None);
    } else {
        assert_eq!(render(&[]), Some(root));
    }
    let calls = fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("worktree list").count(), 1, "{calls}");
    // No known main: nothing to compare with, so the status is not asked.
    let asked = usize::from(!fail);
    assert_eq!(
        calls.matches("status --porcelain=v2").count(),
        asked,
        "{calls}"
    );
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

// trace:BUG-3108 | ai:codex
fn limited_git(dir: &Path, fault: &str) -> EnvVarGuard {
    use std::process::Command;
    let real = Command::new("which").arg("git").output().unwrap();
    let real = std::str::from_utf8(&real.stdout).unwrap().trim();
    crate::test_exec::write_executable(
        &dir.join("git"),
        &format!(
            r#"#!/bin/sh
case "$*" in
  *'worktree list'*) echo list >> '{}';;
esac
case "$*" in
  *'worktree list --porcelain -z'*) {fault};;
esac
exec '{real}' "$@"
"#,
            dir.join("calls").display()
        ),
    );
    EnvVarGuard::prepend_path(dir)
}

fn lists(dir: &Path) -> usize {
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    calls.lines().count()
}

fn live_drain(root: &Path) {
    let state = root.join(".aida/drain-state.json");
    fs::write(&state, r#"{"command":"drain","orchestrator_pid":1,"mode":"single","members":[{"spec":"BUG-7","state":"in-phase-1"}],"current":"BUG-7","started_at":"now","on_drain_complete":""}"#).unwrap();
    let lock = serde_json::json!({
        "pid": std::process::id(), "started_at_utc": "now", "command": "drain", "host": "test"
    });
    fs::write(root.join(".aida/drain.lock"), lock.to_string()).unwrap();
    fs::write(root.join("dirty"), "").unwrap();
}

fn unknown_main(fault: &str) {
    if let Some(out) = run_path_isolated_test_output() {
        let line = String::from_utf8(out.stdout).unwrap();
        assert!(
            line.contains("wt0 · role:implementer (default)\n"),
            "{line}"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path(), 1);
    live_drain(&root);
    let config = root.join(".aida/config.toml");
    fs::write(config, "[telemetry]\nenabled = false").unwrap();
    let wt = dir.path().join("wt0");
    fs::create_dir_all(wt.join(".aida")).unwrap();
    let legacy = wt.join(".aida/cache.db");
    fs::write(&legacy, "legacy").unwrap();
    std::env::set_current_dir(&wt).unwrap();
    let _git = limited_git(dir.path(), fault);
    let log = crate::usage::log_path().unwrap();
    let usage_root = render(&[]);
    assert_eq!(lists(dir.path()), 1);
    assert!(!crate::cli_entry::usage_enabled_at_exit(usage_root.clone()));
    assert!(!log.exists());
    assert_eq!(lists(dir.path()), 2);
    assert_eq!(usage_root, None);
    assert!(!wt.join(".aida/idle-eligible.json").exists());
    assert!(!root.join(KEPT).exists() && !wt.join(KEPT).exists());
    assert!(legacy.exists());
    assert!(!wt.join(".aida/cache-db").exists());
}

#[test]
fn bug_3108_timeout() {
    unknown_main("sleep 0.65");
}

#[test]
fn bug_3108_oversize() {
    unknown_main("head -c 1048577 /dev/zero; exit 0");
}

#[test]
fn bug_3108_primary() {
    if let Some(out) = run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = stdout.lines().filter(|s| s.contains("αιδα")).collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("drain:1/1 BUG-7"));
        assert!(lines[0].contains("⌂!"));
        assert!(lines[0].ends_with(lines[1]));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path(), 1);
    live_drain(&root);
    std::env::set_current_dir(&root).unwrap();
    assert_eq!(render(&[]), Some(root.clone()));
    let _git = limited_git(dir.path(), "exit 1");
    assert_eq!(render(&[]), Some(root));
    assert_eq!(lists(dir.path()), 1);
}

#[test]
#[cfg(target_os = "linux")]
fn bug_3108_byte_paths() {
    use aida_core::mailbox_logical::{MailboxContext, Query, SourceErrorCode};
    use std::os::unix::ffi::OsStrExt;
    if let Some(out) = run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = stdout.lines().filter(|s| s.contains("αιδα")).collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("drain:1/1 BUG-7"));
        assert!(lines[0].replace("wt0", "wt�").ends_with(lines[1]));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = fixture(dir.path(), 1);
    live_drain(&root);
    let old = dir.path().join("wt0");
    let wt = dir.path().join(std::ffi::OsStr::from_bytes(b"wt\xff"));
    let _git = limited_git(dir.path(), ":");
    std::env::set_current_dir(&old).unwrap();
    assert_eq!(render(&[]), Some(root.clone()));
    assert_eq!(lists(dir.path()), 1);
    std::env::set_current_dir(&root).unwrap();
    let moved = crate::test_git::git_command()
        .args(["worktree", "move"])
        .args([&old, &wt])
        .output()
        .unwrap();
    assert!(moved.status.success(), "{moved:?}");
    std::env::set_current_dir(&wt).unwrap();
    assert_eq!(render(&[]), Some(root.clone()));
    assert_eq!(lists(dir.path()), 2);
    let limits = crate::mailbox_view::explicit_limits();
    let list = WorktreeList::read(&wt, &limits);
    assert_eq!(list.main(&wt), Some(root.clone()));
    assert_eq!(list.main(&root), None);
    let audience = crate::mailbox_view::own_audience();
    let to = audience.keys().next().unwrap();
    let msg = crate::mailbox_view::tests::mail("m1", to, 1, true);
    crate::mailbox_store::write_message(&wt, &msg).unwrap();
    let store = root.join(".aida-store");
    let (snapshot, _) = crate::mailbox_view::snapshot_view_with_list(
        &root,
        &store,
        &audience,
        &Query::Inbox,
        &limits,
        Some(list),
    );
    assert_eq!(snapshot.unwrap().1.records.len(), 1);
    let back = root.join(".git/worktrees/wt0/gitdir");
    fs::write(back, root.join(".git").as_os_str().as_bytes()).unwrap();
    assert_eq!(
        MailboxContext::resolve(&wt, None),
        Err(SourceErrorCode::CommonGitMismatch)
    );
}

// trace:BUG-3108 | ai:codex
#[test]
fn bug_3108_r3_nested() {
    if let Some(out) = run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = stdout.lines().filter(|s| s.starts_with("αιδα")).collect();
        let expected = [
            "αιδα · sample · reader · focus:BUG-7 · role:implementer (default) · ⚠ mail:1 · idle eligible:1",
            "αιδα · sample · reader · drain:1/1 BUG-7 · auto:?/6 · pause-here · focus:BUG-7 · role:implementer (default) · ⚠ mail:1 · ⌂! · idle eligible:1",
            "αιδα · sample · reader · focus:BUG-7 · role:implementer (default) · ⚠ mail:1 · idle eligible:1",
            "αιδα · sample · reader · drain:1/1 BUG-7 · auto:?/6 · pause-here · focus:BUG-7 · role:implementer (default) · ⌂! · idle eligible:1",
            "αιδα · sample · reader · focus:BUG-7 · role:implementer (default) · ⚠ mail:1 · idle eligible:1",
            "αιδα · sample · reader · drain:1/1 BUG-7 · auto:?/6 · pause-here · focus:BUG-7 · role:implementer (default) · ⚠ mail:1 · idle eligible:1",
        ];
        assert_eq!(lines, expected);
        return;
    }
    use crate::orchestrator;
    let token = uuid::Uuid::new_v4().to_string();
    for submodule in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let p = fixture(dir.path(), 1);
        let c = p.join("vendor/lib");
        fs::create_dir_all(&c).unwrap();
        commit_fixture(&c);
        if submodule {
            git(&p, &["submodule", "add", "./vendor/lib", "vendor/lib"]);
            git(&p, &["submodule", "absorbgitdirs"]);
            assert!(c.join(".git").is_file());
        }
        let main = crate::main_worktree_root_from(&c);
        fs::create_dir_all(main.join(".aida")).unwrap();
        fs::write(p.join(".aida/config.toml"), "").unwrap();
        crate::focus::write_focus_marker(&p, "BUG-7").unwrap();
        let pid = std::process::id();
        crate::agent_registry::register_existing_agent(
            &p,
            "codex",
            pid,
            "implementer".into(),
            None,
            p.clone(),
            Some("reader".into()),
            None,
        )
        .unwrap();
        let now = chrono::Utc::now();
        let cache = serde_json::json!({
            "observations": [{"pr":7,"title":"BUG-7","branch":"bug-7","head_sha":"abc",
                "kind":"unreviewed-push","observed_at":now,
                "first_observed_at":now - chrono::Duration::minutes(25)}]
        });
        fs::write(p.join(".aida/idle-eligible.json"), cache.to_string()).unwrap();
        let mut msg = crate::mailbox_view::tests::mail("m1", "reader", 1, true);
        msg.to = aida_core::mailbox::Recipient::Broadcast;
        crate::mailbox_store::write_message(&dir.path().join("wt0"), &msg).unwrap();
        std::env::set_current_dir(&c).unwrap();
        let inputs = {
            let _git = limited_git(dir.path(), "test ! -f .aida/fail || exit 1");
            aida_core::exec_context::Environment::capture()
        };
        let mut env = EnvVarsGuard::set(&[
            ("AIDA_BG_FETCH", "0"),
            ("AIDA_AGENT_NAME", "reader"),
            (orchestrator::AUTO_COMPLETE_ENV, "1"),
            (orchestrator::TOKEN_ENV, &token),
        ]);
        env.set_key("PATH", inputs.get("PATH").unwrap());
        let pane = pid.to_string();
        let args = ["--tmux-pane-pid", &pane];
        println!("BEGIN");
        let marker = orchestrator::RunMarker {
            pid,
            spec: "BUG-7".into(),
            started_at: now.to_rfc3339(),
            zen: false,
        };
        for root in [&p, &main] {
            live_drain(root);
            orchestrator::publish_run(root, &token, &marker).unwrap();
            assert_eq!(render(&args), Some(main.clone()));
            fs::remove_file(root.join(".aida/drain-state.json")).unwrap();
            orchestrator::remove_run(root, &token);
        }
        assert_eq!(lists(dir.path()), 4);
        if !submodule {
            let linked = p.join("vendor/linked");
            git(
                &c,
                &["worktree", "add", "--detach", linked.to_str().unwrap()],
            );
            std::env::set_current_dir(&linked).unwrap();
            fs::create_dir_all(linked.join(".aida")).unwrap();
            live_drain(&c);
            orchestrator::publish_run(&c, &token, &marker).unwrap();
            for root in [&linked, &p] {
                let fail = root.join(".aida/fail");
                fs::write(&fail, "").unwrap();
                render(&args);
                fs::remove_file(fail).unwrap();
            }
            assert_eq!(lists(dir.path()), 8);
        }
    }
}

// A pipe nobody writes to, where git keeps a small file, never holds the line.
// trace:BUG-3108 | ai:claude
#[test]
fn bug_3108_r4_pipe() {
    use std::os::unix::ffi::OsStrExt;
    if let Some(out) = run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = stdout.lines().filter(|s| s.starts_with("αιδα")).collect();
        assert_eq!(lines.len(), 4, "{stdout}");
        assert!(lines[0].contains("focus:BUG-7") && lines[0].contains("drain:1/1 BUG-7"));
        assert_eq!(lines[0], lines[1], "nested checkout");
        assert!(lines[2].contains("focus:BUG-7") && lines[3].contains("focus:BUG-7"));
        return;
    }
    // The parent sees this exit code when a read hangs.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(20));
        std::process::exit(86);
    });
    let pipe = |path: &Path| {
        let _ = fs::remove_file(path);
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    };
    let _env = EnvVarsGuard::set(&[("AIDA_BG_FETCH", "0")]);
    let dir = tempfile::tempdir().unwrap();
    let p = fixture(dir.path(), 1);
    let c = p.join("vendor/lib");
    fs::create_dir_all(&c).unwrap();
    commit_fixture(&c);
    git(&p, &["submodule", "add", "./vendor/lib", "vendor/lib"]);
    git(&p, &["submodule", "absorbgitdirs"]);
    fs::write(p.join(".aida/config.toml"), "").unwrap();
    crate::focus::write_focus_marker(&p, "BUG-7").unwrap();
    let main = crate::main_worktree_root_from(&c);
    fs::create_dir_all(main.join(".aida")).unwrap();
    live_drain(&main);
    let linked = dir.path().join("wt0");
    fs::create_dir_all(linked.join(".aida")).unwrap();
    crate::focus::write_focus_marker(&linked, "BUG-7").unwrap();
    println!("BEGIN");
    for (checkout, admin) in [
        (&c, p.join(".git/modules/vendor/lib")),
        (&linked, p.join(".git/worktrees/wt0")),
    ] {
        std::env::set_current_dir(checkout).unwrap();
        render(&[]);
        pipe(&admin.join("gitdir"));
        render(&[]);
        let limits = crate::mailbox_view::passive_limits();
        assert!(!WorktreeList::read(checkout, &limits).covers(checkout));
    }
    // The third small file, and the pointer itself, in an ordinary worktree.
    // Git waits at these two itself, so the list is read before.
    let admin = p.join(".git/worktrees/wt0");
    fs::remove_file(admin.join("gitdir")).unwrap();
    let back = format!("{}\n", linked.join(".git").display());
    fs::write(admin.join("gitdir"), back).unwrap();
    let limits = crate::mailbox_view::passive_limits();
    let list = WorktreeList::read(&linked, &limits);
    assert!(list.covers(&linked));
    for path in [admin.join("commondir"), linked.join(".git")] {
        let text = fs::read(&path).unwrap();
        pipe(&path);
        assert!(!list.covers(&linked));
        fs::remove_file(&path).unwrap();
        fs::write(&path, text).unwrap();
        assert!(list.covers(&linked));
    }
}

// A linked worktree inside the project, without a config of its own: when the
// one list fails, the project still shows what is its own.
// trace:BUG-3108 | ai:claude
#[test]
fn bug_3108_r4_inside() {
    if let Some(out) = run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = stdout.lines().filter(|s| s.starts_with("αιδα")).collect();
        assert_eq!(lines.len(), 2, "{stdout}");
        assert!(lines[0].contains("drain:1/1 BUG-7"), "{}", lines[0]);
        for line in lines {
            assert!(line.starts_with("αιδα · sample · reader · "), "{line}");
            assert!(line.contains("idle eligible:1"), "{line}");
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = fixture(dir.path(), 0);
    let wt = p.join("vendor/wt");
    git(
        &p,
        &["worktree", "add", "--detach", "-q", wt.to_str().unwrap()],
    );
    fs::write(p.join(".aida/config.toml"), "").unwrap();
    live_drain(&p);
    let now = chrono::Utc::now();
    let cache = serde_json::json!({
        "observations": [{"pr":7,"title":"BUG-7","branch":"bug-7","head_sha":"abc",
            "kind":"unreviewed-push","observed_at":now,
            "first_observed_at":now - chrono::Duration::minutes(25)}]
    });
    fs::write(p.join(".aida/idle-eligible.json"), cache.to_string()).unwrap();
    let pid = std::process::id();
    let role = "implementer".into();
    let name = Some("reader".into());
    crate::agent_registry::register_existing_agent(
        &p,
        "codex",
        pid,
        role,
        None,
        p.clone(),
        name,
        None,
    )
    .unwrap();
    let fail = dir.path().join("fail");
    let inputs = {
        let _git = limited_git(
            dir.path(),
            &format!("test ! -f '{}' || exit 1", fail.display()),
        );
        aida_core::exec_context::Environment::capture()
    };
    let mut env = EnvVarsGuard::set(&[("AIDA_BG_FETCH", "0"), ("AIDA_AGENT_NAME", "reader")]);
    env.set_key("PATH", inputs.get("PATH").unwrap());
    std::env::set_current_dir(&wt).unwrap();
    let pane = pid.to_string();
    let args = ["--tmux-pane-pid", &pane];
    println!("BEGIN");
    render(&args);
    fs::write(&fail, "").unwrap();
    assert_eq!(render(&args), None);
    // One list for each of the two lines.
    assert_eq!(lists(dir.path()), 2);
}

#[test]
fn bug_3108_r3_configured() {
    if let Some(out) = run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = stdout.lines().filter(|s| s.starts_with("αιδα")).collect();
        let expected = [
            "αιδα · sample · role:implementer (default) · ⌂!",
            "αιδα · wt0 · role:implementer (default) · ⌂!",
            "αιδα · sample · role:implementer (default)",
            "αιδα · wt0 · role:implementer (default)",
        ];
        assert_eq!(lines, expected);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = fixture(dir.path(), 1);
    let c = fixture(&p.join("vendor"), 0);
    let wt = dir.path().join("wt0");
    let log = dir.path().join("status");
    let _git = limited_git(dir.path(), "test ! -f .aida/fail || exit 1");
    let script = dir.path().join("git");
    let source = fs::read_to_string(&script).unwrap();
    let status = format!(
        r#"case "$*" in *'status --porcelain=v2'*) touch '{}' ;; esac"#,
        log.display()
    );
    let source = source.replace("exec ", &format!("{status}\nexec "));
    fs::write(&script, source).unwrap();
    println!("BEGIN");
    for root in [&p, &wt, &c] {
        fs::create_dir_all(root.join(".aida")).unwrap();
        fs::write(root.join(".aida/config.toml"), UNCACHED).unwrap();
        std::env::set_current_dir(root).unwrap();
        render(&[]);
    }
    assert_eq!(lists(dir.path()), 3);
    std::env::set_current_dir(&wt).unwrap();
    fs::write(wt.join(".aida/fail"), "").unwrap();
    fs::remove_file(&log).unwrap();
    assert_eq!(render(&[]), None);
    assert_eq!(lists(dir.path()), 4);
    assert!(!log.exists());
}

// trace:BUG-3108 | ai:codex
const KEPT: &str = ".git/aida-cache/statusline-parts.json";

fn lines(out: std::process::Output) -> Vec<String> {
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|s| s.starts_with("αιδα"))
        .map(str::to_owned)
        .collect()
}

fn s2_project(base: &Path) -> std::path::PathBuf {
    assert!(!run_path_isolated_test());
    let root = project(base, 1);
    fs::write(root.join(".aida/config.toml"), "").unwrap();
    git(&root, &["add", ".aida/config.toml"]);
    crate::test_git::submodule::commit(&root, "config");
    std::env::set_current_dir(&root).unwrap();
    root
}

fn send(root: &Path, id: &str, to: &str) {
    let msg = crate::mailbox_view::tests::mail(id, to, 1, true);
    crate::mailbox_store::write_message(root, &msg).unwrap();
}

fn change_times(path: &Path, time: i64) {
    let mut data: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    data["listing"] = time.into();
    data["drift"][0] = time.into();
    data["idle"][0] = time.into();
    for entry in data["mail"].as_object_mut().unwrap().values_mut() {
        entry[0] = time.into();
    }
    fs::write(path, data.to_string()).unwrap();
}

#[test]
fn bug_3108_s2_reuse() {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::PermissionsExt;
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("mail:1"));
        assert_eq!(lines[0], lines[1]);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    let _git = limited_git(dir.path(), ":");
    let audience = crate::mailbox_view::own_audience();
    let to = audience.keys().next().unwrap();
    let script = dir.path().join("git");
    let log = dir.path().join("git-log");
    let source = fs::read_to_string(&script).unwrap();
    let record = format!("echo git >> '{}'\nexec ", log.display());
    fs::write(&script, source.replace("exec ", &record)).unwrap();
    send(&root, "m1", to);
    println!("BEGIN");
    render(&[]);
    let file = root.join(KEPT);
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved = fs::read_to_string(&file).unwrap();
    assert!(!saved.contains("body of") && !saved.contains("sender"));
    send(&root, "m2", to);
    fs::remove_file(&log).unwrap();
    let mail = std::ffi::CString::new(".aida/mailbox").unwrap();
    // SAFETY: own the new descriptor and keep the C string live during the call.
    let mut events = unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK);
        assert!(fd >= 0);
        assert!(libc::inotify_add_watch(fd, mail.as_ptr(), libc::IN_OPEN) >= 0);
        fs::File::from_raw_fd(fd)
    };
    render(&[]);
    assert!(!log.exists(), "git started again");
    assert_eq!(
        events.read(&mut [0; 4096]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn bug_3108_s2_expired() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert!(lines[0].contains("mail:1"));
        assert!(lines[1].contains("mail:2") && lines[1].contains("⌂!"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    let _env = EnvVarsGuard::set(&[("AIDA_USER", "alice")]);
    send(&root, "m1", "alice");
    println!("BEGIN");
    render(&[]);
    send(&root, "m2", "alice");
    fs::write("dirty", "").unwrap();
    change_times(&root.join(KEPT), 0);
    render(&[]);
}

#[test]
fn bug_3108_s2_live() {
    use crate::gate::{mandate, seat_authority as seat};
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert!(lines[0].contains("role:implementer (default)"));
        assert!(lines[1].contains("role:reviewer (no grant)"));
        assert!(lines[2].contains("role:reviewer") && !lines[2].contains("no grant"));
        assert!(lines[3].contains("MANDATE") && !lines[2].contains("MANDATE"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    let mut env = EnvVarsGuard::set(&[("USER", "alice")]);
    println!("BEGIN");
    render(&[]);
    env.set_key("AIDA_SESSION_ROLE", "reviewer");
    render(&[]);
    let id = seat::test_support::mint_grant_for(&root, "alice", "reviewer", &[]);
    env.set_key(seat::GRANT_ENV, id);
    render(&[]);
    let home = mandate::mandate_dir().unwrap();
    mandate::start(
        &home,
        &|| Ok(()),
        "alice",
        chrono::Duration::hours(1),
        None,
        false,
        chrono::Utc::now(),
    )
    .unwrap();
    render(&[]);
}

#[test]
fn bug_3108_s2_audiences() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert_eq!(lines.len(), 4);
        for (line, count) in lines.iter().zip([1, 2, 2, 1]) {
            assert!(line.contains(&format!("mail:{count}")), "{line}");
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    let mut env = EnvVarsGuard::set(&[("AIDA_USER", "alice")]);
    send(&root, "m1", "alice");
    send(&root, "m2", "bob");
    send(&root, "m3", "bob");
    println!("BEGIN");
    for user in ["alice", "bob", "bob", "alice"] {
        env.set_key("AIDA_USER", user);
        render(&[]);
    }
}

#[test]
fn bug_3108_s2_damaged() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert_eq!(lines.len(), 7);
        assert!(lines[0].contains("mail:1"));
        for line in &lines[1..] {
            assert!(line.contains("mail:2"), "{line}");
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    let _env = EnvVarsGuard::set(&[("AIDA_USER", "alice")]);
    send(&root, "m1", "alice");
    println!("BEGIN");
    render(&[]);
    let file = root.join(KEPT);
    let target = dir.path().join("target");
    let original = fs::read(&file).unwrap();
    fs::rename(&file, &target).unwrap();
    send(&root, "m2", "alice");
    std::os::unix::fs::symlink(&target, &file).unwrap();
    render(&[]);
    assert_eq!(fs::read(&target).unwrap(), original);
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    render(&[]);
    fs::remove_dir(&file).unwrap();
    fs::write(&file, "garbage").unwrap();
    render(&[]);
    let mut large = original.clone();
    large.resize(65 * 1024, b' ');
    fs::write(&file, large).unwrap();
    render(&[]);
    fs::write(&file, &original).unwrap();
    change_times(&file, chrono::Utc::now().timestamp_millis() + 3600000);
    render(&[]);
    let mut foreign: serde_json::Value = serde_json::from_slice(&original).unwrap();
    foreign["root"] = serde_json::json!(dir.path());
    fs::write(&file, foreign.to_string()).unwrap();
    render(&[]);
}

#[test]
fn bug_3108_s2_partial() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert!(lines[0].contains("mail:1"));
        assert!(lines[1].contains("mail:2"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    let _env = EnvVarsGuard::set(&[("AIDA_USER", "alice")]);
    let wt = dir.path().join("wt0");
    send(&root, "m1", "alice");
    send(&wt, "m2", "alice");
    let bad = wt.join(".aida/mailbox/bad.json");
    fs::write(&bad, "broken").unwrap();
    println!("BEGIN");
    render(&[]);
    fs::remove_file(bad).unwrap();
    render(&[]);
}

#[test]
fn bug_3108_s2_linked() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert!(lines[0].contains("drain:") && lines[0].contains("⌂!"));
        assert!(lines[1].contains("drain:") && lines[1].contains("⌂!"));
        assert!(!lines[2].contains("drain:") && !lines[2].contains("⌂!"));
        assert!(!lines[2].contains("idle eligible"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    let wt = dir.path().join("wt0");
    fs::create_dir_all(wt.join(".aida")).unwrap();
    fs::write(wt.join(".aida/config.toml"), "").unwrap();
    live_drain(&root);
    let _git = limited_git(dir.path(), "test ! -f .aida/fail || exit 1");
    println!("BEGIN");
    render(&[]);
    std::env::set_current_dir(&wt).unwrap();
    assert_eq!(render(&[]), Some(root.clone()));
    assert_eq!(lists(dir.path()), 1);
    fs::remove_file(root.join(KEPT)).unwrap();
    fs::write(".aida/fail", "").unwrap();
    assert_eq!(render(&[]), None);
    for path in [&root, &wt] {
        assert!(!path.join(KEPT).exists());
        assert!(!path.join(".aida/idle-eligible.json").exists());
    }
}

#[test]
fn bug_3108_s2_disabled() {
    if run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    fs::write(".aida/config.toml", UNCACHED).unwrap();
    render(&[]);
    assert!(!root.join(KEPT).exists());
}

// trace:BUG-3108 | ai:codex
fn crossing(expected: &str, change: fn(&Path)) {
    use crate::statusline_cmd::kept::CLOCK;
    use std::os::fd::AsRawFd;
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert!(!lines[0].contains(expected));
        assert!(lines[1].contains(expected), "{lines:?}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    println!("BEGIN");
    let _env = EnvVarsGuard::set(&[("AIDA_USER", "alice"), ("COLUMNS", "160")]);
    fs::create_dir(".aida/mailbox").unwrap();
    CLOCK.set(Some(|| 5100));
    render(&[]);
    change(&root);
    CLOCK.set(Some(|| 10000));
    let (input, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
    // SAFETY: the isolated child owns stdin and both ends stay live.
    assert_eq!(
        unsafe { libc::dup2(input.as_raw_fd(), libc::STDIN_FILENO) },
        0
    );
    crate::statusline_contract::STDIN_HOOK.set(Some(|| CLOCK.set(Some(|| 10200))));
    render(&["--client", "claude"]);
}

#[test]
fn bug_3108_s2_urgent() {
    crossing("mail:1", |root| send(root, "m1", "alice"));
}

#[test]
fn bug_3108_s2_drift() {
    crossing("⌂!", |_| fs::write("dirty", "").unwrap());
}

#[test]
fn bug_3108_s2_idle() {
    crossing("idle eligible:1", idle_fixture);
}

#[test]
fn bug_3108_s2_slow() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert!(lines[0].contains("drain:"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    println!("BEGIN");
    let _git = limited_git(dir.path(), ":");
    live_drain(&root);
    std::env::set_current_dir("../wt0").unwrap();
    crate::statusline_cmd::kept::CLOCK.set(Some(|| {
        if Path::new("../calls").exists() {
            16000
        } else {
            10000
        }
    }));
    assert_eq!(render(&[]), Some(root.clone()));
    let data: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(KEPT)).unwrap()).unwrap();
    assert!(data["listing"].is_null());
}

#[test]
fn bug_3108_s2_clean() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| !line.contains("⌂!")));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    println!("BEGIN");
    for _ in 0..3 {
        render(&[]);
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        change_times(&root.join(KEPT), 0);
    }
}

#[test]
fn bug_3108_s2_folder() {
    if let Some(lines) = run_path_isolated_test_output().map(lines) {
        assert!(lines[0].contains("⌂!"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = s2_project(dir.path());
    println!("BEGIN");
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), ".git/aida-cache").unwrap();
    fs::write("dirty", "").unwrap();
    assert_eq!(render(&[]), Some(root));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}
