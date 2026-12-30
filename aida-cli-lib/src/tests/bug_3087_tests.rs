// trace:BUG-3087 | ai:codex
use super::{run_edit, run_show, EditArgs, ShowArgs};
use crate::bounded_process::{command_output_with_timeout_io, BoundedCommandOutput};
use crate::cmdkit::{DispatchCtx, StoreCtx};
use crate::role;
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
        role::record_role_activity(ID, role::ActivityAction("show", Some(Instant::now())));
        return;
    }
    if mode == "hold" {
        let hold = || {
            println!("HELD");
            loop {
                std::thread::park();
            }
        };
        role::BEFORE_ACTIVITY_READ.set(hold).unwrap();
    }
    let store = Path::new("store");
    let backend = aida_core::CachedGitBackend::open(store, Path::new("cache.db")).unwrap();
    let store = StoreCtx::Git {
        store_path: store,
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
    args.extend(mode.starts_with("--").then_some(mode));
    let args = ShowArgs::command().get_matches_from(args);
    crate::usage::arm_phases();
    println!("BEGIN");
    run_show(&args, &ctx).unwrap();
    println!("END");
    let phases = crate::usage::take_phases();
    let skipped = phases.iter().any(|p| p.name == "activity-skipped");
    assert_eq!(skipped, mode == "hold");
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
    cmd.args(["--exact", child, "--nocapture"])
        .current_dir(root)
        .env("AIDA_SESSION_PROJECT", root)
        .env("AIDA_TEST_SHOW_MODE", mode)
        .env("AIDA_SESSION_ROLE", if active { ROLE } else { "" });
    let result = command_output_with_timeout_io(cmd, Duration::from_secs(60)).unwrap();
    let BoundedCommandOutput::Completed(out) = result else {
        panic!("child stalled or failed to start");
    };
    assert!(out.status.success(), "{out:?}");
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
        assert_eq!(run(root, flag, false), run(root, flag, true));
        let (state, _) = role::load_role(root, ROLE).unwrap();
        assert_eq!(state.activity[0].spec_id, ID);
    }
    let path = crate::leases::lease_path(root, "abc");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lease = format!("id='abc'\nscope='TASK-77'\nslug='task-77'\nowner='test'\nworktree_path='{}'\nbranch='test'\nstarted_at='2026-01-01T00:00:00Z'\nhostname='test'\n", root.display());
    fs::write(path, lease).unwrap();
    run(root, "--tree", true);
    let recent = crate::leases::session_log_recent_spec(root, "abc");
    assert_eq!(recent.as_deref(), Some(ID));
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
