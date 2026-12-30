// trace:BUG-3087 | ai:codex
use super::{run_edit, run_show, EditArgs, ShowArgs};
use crate::bounded_process::{command_output_with_timeout_io, BoundedCommandOutput};
use crate::cmdkit::{DispatchCtx, StoreCtx};
use crate::{leases, role};
use aida_core::{DatabaseBackend, Requirement};
use clap::CommandFactory;
use std::time::{Duration, Instant};
use std::{fs, path::Path, process::Command};

const ID: &str = "TASK-77";
const ROLE: &str = "implementer";

#[test]
fn bug_3087_child() {
    let environment = aida_core::exec_context::Environment::capture();
    let Ok(mode) = environment.var("AIDA_TEST_SHOW_MODE") else {
        return;
    };
    if mode == "expired" {
        let deadline = role::ActivityDeadline {
            end: Instant::now(),
            step: Default::default(),
        };
        let action = role::ActivityAction("show", Some(&deadline));
        assert!(!role::record_role_activity(ID, action));
        return;
    }
    if mode.starts_with("hold") {
        let hold = || {
            println!("HELD");
            loop {
                std::thread::park();
            }
        };
        if mode == "hold-session" {
            leases::BEFORE_SESSION_READ.set(hold).unwrap();
        } else if mode == "hold-session-write" {
            leases::BEFORE_SESSION_WRITE.set(hold).unwrap();
        } else if mode == "hold-role-write" {
            role::BEFORE_ACTIVITY_WRITE.set(hold).unwrap();
        } else {
            role::BEFORE_ACTIVITY_READ.set(hold).unwrap();
        }
    }
    let root = environment.var("AIDA_SESSION_PROJECT").unwrap();
    let root = Path::new(root);
    let store = root.join("store");
    let backend = aida_core::CachedGitBackend::open(&store, &root.join("cache.db")).unwrap();
    let store = StoreCtx::Git {
        store_path: &store,
        backend: &backend,
    };
    let ctx = DispatchCtx {
        globals: None,
        store: Some(store),
    };
    if mode == "edit" {
        let delay = || std::thread::sleep(Duration::from_secs(1));
        role::BEFORE_ACTIVITY_READ.set(delay).unwrap();
        let args = EditArgs::command().get_matches_from(["edit", ID, "--title", "Changed"]);
        run_edit(&args, &ctx).unwrap();
        return;
    }
    let mut args = vec!["show", ID, "--no-git"];
    match mode {
        "second-tree" => args = vec!["show", "TASK-88", "--no-git", "--tree"],
        "hold-tree" => args.push("--tree"),
        _ => {}
    }
    args.extend(mode.starts_with("--").then_some(mode));
    let args = ShowArgs::command().get_matches_from(args);
    crate::usage::arm_phases();
    println!("BEGIN");
    run_show(&args, &ctx).unwrap();
    println!("END");
    let phases = crate::usage::take_phases();
    let names: Vec<_> = phases.iter().map(|p| p.name.as_str()).collect();
    assert!(names.contains(&"activity"), "{names:?}");
    let skipped: Vec<_> = names
        .iter()
        .filter(|n| n.starts_with("activity-skipped"))
        .collect();
    match mode {
        "hold-session-write" => {
            assert_eq!(skipped, [&"activity-skipped-session-write"]);
            let wait = phases.iter().find(|p| p.name == "activity").unwrap().ms;
            assert!((250..4000).contains(&wait), "waited {wait} ms");
        }
        "hold-role-write" => assert_eq!(skipped, [&"activity-skipped-role-write"]),
        "hold-tree" => assert_eq!(skipped, [&"activity-skipped-role-read"]),
        "hold" => assert_eq!(skipped, [&"activity-skipped-role-read"]),
        "hold-session" => assert_eq!(skipped, [&"activity-skipped-session-read"]),
        _ => assert!(skipped.is_empty(), "{names:?}"),
    }
    let active = environment.var("AIDA_SESSION_ROLE").unwrap() == ROLE;
    if !active {
        assert!(
            !names.iter().any(|n| n.starts_with("activity-")),
            "{names:?}"
        );
    } else if skipped.is_empty() {
        for step in ["activity-lease", "activity-read", "activity-write"] {
            assert!(names.contains(&step), "{names:?}");
        }
        let leased = root.join("worktree").is_dir();
        assert_eq!(
            names.contains(&"activity-session-write"),
            leased,
            "{names:?}"
        );
        assert_eq!(
            names.contains(&"activity-session-read"),
            leased,
            "{names:?}"
        );
    }
    let total: u64 = phases
        .iter()
        .filter(|p| !p.name.contains('.') && !p.name.starts_with("activity-"))
        .map(|p| p.ms)
        .sum();
    let accounted = crate::usage::with_residual(phases, total + 10);
    assert_eq!(accounted.last().unwrap().ms, 10);
}

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = root.join("store");
    let cache = root.join("cache.db");
    let backend = crate::test_env::home_fixture_cached_backend(&store, &cache).unwrap();
    let mut spec = Requirement::new("Sample".into(), "details".into());
    spec.spec_id = Some(ID.into());
    backend.add_requirement(spec).unwrap();
    let role = role::project_role_file(root, ROLE);
    fs::create_dir_all(role.parent().unwrap()).unwrap();
    fs::write(role, "name='implementer'\ncreated_at='2026-01-01T00:00:00Z'\nlast_active_at='2026-01-01T00:00:00Z'\n").unwrap();
    tmp
}

fn run(root: &Path, mode: &str, active: bool) -> String {
    let mut cmd = Command::new(crate::test_exec::current_test_runner());
    let child = "requirements_cli::bug_3087_tests::bug_3087_child";
    let worktree = root.join("worktree");
    let cwd = if worktree.exists() { &worktree } else { root };
    cmd.args(["--exact", child, "--nocapture"])
        .current_dir(cwd)
        .env("AIDA_SESSION_PROJECT", root)
        .env("AIDA_TEST_SHOW_MODE", mode)
        .env("AIDA_SESSION_ROLE", if active { ROLE } else { "" });
    let result = command_output_with_timeout_io(cmd, Duration::from_secs(60)).unwrap();
    let BoundedCommandOutput::Completed(out) = result else {
        panic!("child stalled or failed to start");
    };
    assert!(out.status.success(), "{mode}: {out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let body = stdout.split("BEGIN\n").last().unwrap();
    body.split("END\n").next().unwrap().to_owned()
}

#[test]
fn bug_3087_output_first_and_stalled_note() {
    let tmp = fixture();
    let root = tmp.path();
    let file = role::project_role_file(root, ROLE);
    let before = fs::read(&file).unwrap();
    let output = run(root, "hold", true);
    assert_eq!(output, run(root, "", false) + "HELD\n");
    assert_eq!(fs::read(file).unwrap(), before);
    role::load_role(root, ROLE).unwrap();
}

#[test]
fn bug_3087_normal_and_bytes() {
    let tmp = fixture();
    let root = tmp.path();
    for flag in ["", "--json", "--full"] {
        let (mut state, file) = role::load_role(root, ROLE).unwrap();
        state.activity.clear();
        role::save_role_at(&state, &file).unwrap();
        assert_eq!(run(root, flag, false), run(root, flag, true));
        let (state, _) = role::load_role(root, ROLE).unwrap();
        assert_eq!(state.activity[0].spec_id, ID);
    }
    lease(root);
    run(root, "", true);
    run(root, "--tree", true);
    let recent = crate::leases::session_log_recent_spec(root, "abc");
    assert_eq!(recent.as_deref(), Some(ID));
}

fn lease(root: &Path) {
    let worktree = root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    let path = leases::lease_path(root, "abc");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lease = format!("id='abc'\nscope='TASK-77'\nslug='task-77'\nowner='test'\nworktree_path='{}'\nbranch='test'\nstarted_at='2026-01-01T00:00:00Z'\nhostname='test'\n", worktree.display());
    fs::write(path, lease).unwrap();
}

#[test]
fn bug_3087_without_role() {
    let tmp = fixture();
    assert!(run(tmp.path(), "", false).contains("Sample"));
}

#[test]
fn bug_3087_session_read_stalled() {
    let tmp = fixture();
    let root = tmp.path();
    lease(root);
    let output = run(root, "hold-session", true);
    assert_eq!(output, run(root, "", false) + "HELD\n");
}

#[test]
fn bug_3087_session_expired_before_write() {
    let tmp = fixture();
    let root = tmp.path();
    lease(root);
    let log = leases::session_activity_path(root, "abc");
    let role = role::project_role_file(root, ROLE);
    fs::write(&log, "entries = []\n").unwrap();
    let before = fs::read(&role).unwrap();
    run(root, "expired", true);
    assert_eq!(fs::read(log).unwrap(), b"entries = []\n");
    assert_eq!(fs::read(role).unwrap(), before);
}

#[test]
fn bug_3087_expired_before_write() {
    let tmp = fixture();
    run(tmp.path(), "expired", true);
    let state = role::load_role(tmp.path(), ROLE).unwrap().0;
    assert!(state.activity.is_empty());
}

#[test]
fn bug_3087_edit_waits() {
    let tmp = fixture();
    run(tmp.path(), "edit", true);
    let (state, _) = role::load_role(tmp.path(), ROLE).unwrap();
    assert_eq!(state.activity[0].action, "edit");
}

// trace:BUG-3087 | ai:codex
fn held_write(root: &Path, mode: &str) {
    let file = role::project_role_file(root, ROLE);
    let before = fs::read(&file).unwrap();
    let expected = run(root, "", false);
    assert!(expected.contains("Sample"));
    assert_eq!(run(root, mode, true), expected + "HELD\n");
    assert_eq!(fs::read(file).unwrap(), before);
}

#[test]
fn bug_3087_session_write_and_limit() {
    let tmp = fixture();
    let root = tmp.path();
    lease(root);
    held_write(root, "hold-session-write");
    assert_eq!(role::TEST_SHOW_ACTIVITY_LIMIT, Duration::from_millis(250));
}

fn check_session(root: &Path, expected: &str) {
    let log = leases::load_session_activity(root, "abc");
    assert_eq!(log.entries.len(), 1);
    assert_eq!(log.entries[0].spec_id, expected);
    assert_eq!(log.entries[0].action, "show");
}

#[test]
fn bug_3087_role_write_stalled() {
    let tmp = fixture();
    let root = tmp.path();
    held_write(root, "hold-role-write");
    lease(root);
    held_write(root, "hold-role-write");
    check_session(root, "TASK-77");
}

#[test]
fn bug_3087_write_timers() {
    let tmp = fixture();
    let root = tmp.path();
    run(root, "", true);
    lease(root);
    run(root, "", true);
}

#[test]
fn bug_3087_independent_entries() {
    let tmp = fixture();
    let root = tmp.path();
    let backend =
        aida_core::CachedGitBackend::open(&root.join("store"), &root.join("cache.db")).unwrap();
    let mut second = Requirement::new("Second".into(), "details".into());
    second.spec_id = Some("TASK-88".into());
    backend.add_requirement(second).unwrap();
    drop(backend);

    let cases = [("", "TASK-77"), ("second-tree", "TASK-88")];
    for (mode, expected) in cases {
        let (mut state, file) = role::load_role(root, ROLE).unwrap();
        state.activity.clear();
        role::save_role_at(&state, &file).unwrap();
        run(root, mode, true);
        let entries = role::load_role(root, ROLE).unwrap().0.activity;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].spec_id, expected);
        assert_eq!(entries[0].action, "show");
    }
    lease(root);
    for (mode, expected) in cases {
        leases::save_session_activity(root, "abc", &Default::default()).unwrap();
        run(root, mode, true);
        check_session(root, expected);
    }
}

#[test]
fn bug_3087_tree_before_note() {
    let tmp = fixture();
    let root = tmp.path();
    let tree = run(root, "--tree", false);
    assert!(tree.contains("Sample"));
    assert_eq!(run(root, "hold-tree", true), tree + "HELD\n");
}
