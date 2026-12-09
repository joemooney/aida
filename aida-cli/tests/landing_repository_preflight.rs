#![cfg(target_os = "linux")]
// trace:TASK-4367 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_aida");
const LAND: &[&str] = &["land", "run", "--once"];
const TRAIN: &[&str] = &["pr", "train", "1"];

fn clean(cmd: &mut Command, cwd: &Path, home: &Path) -> Output {
    cmd.env("HOME", home).current_dir(cwd).output().unwrap()
}

fn isolated(mut cmd: Command) -> Command {
    let env = aida_core::exec_context::Environment::capture();
    cmd.env_clear()
        .env("PATH", env.get("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

fn aida() -> Command {
    isolated(Command::new(BIN))
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let mut cmd = isolated(test_git::git_command());
    cmd.args(["-c", "user.name=Test", "-c", "user.email=t@example.com"]);
    let out = clean(cmd.args(args), cwd, cwd);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn repo(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-qb", "main"]);
    git(path, &["commit", "-qm", "base", "--allow-empty"]);
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap().map(Result::unwrap) {
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            entries.extend(snapshot(&path));
            entries.insert(path, None);
        } else {
            let bytes = if entry.file_type().unwrap().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                target.into_os_string().into_encoded_bytes()
            } else {
                fs::read(&path).unwrap()
            };
            entries.insert(path, Some(bytes));
        }
    }
    entries
}

fn refuses(out: Output, reason: &str) {
    assert_eq!(out.status.code(), Some(78), "{out:?}");
    assert!(String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).contains(reason));
}

#[test]
fn landing_preflight_foreign_selector_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let project = home.join("project");
    let other = home.join("other");
    repo(&project);
    repo(&other);
    let away = clean(aida().arg("away"), &project, home);
    assert!(away.status.success(), "{away:?}");
    fs::write(
        home.join(".gitconfig"),
        format!(
            "[trace2]\neventTarget = {}\n",
            home.join("trace2").display()
        ),
    )
    .unwrap();
    let before = snapshot(home);
    let run = |cmd: &mut Command| {
        cmd.current_dir(&project)
            .env("HOME", home)
            .env("GIT_DIR", other.join(".git"))
            .env("GIT_TRACE", project.join("trace"))
            .env("AIDA_TELEMETRY", "1")
            .env("AIDA_ORCHESTRATED_LEASE_RECEIPT", home.join("receipt"))
            .output()
    };
    let mut script = isolated(Command::new("script"));
    let pty = "exec \"$AIDA_BIN\" land run --once";
    match run(script.env("AIDA_BIN", BIN).args(["-qec", pty, "/dev/null"])) {
        Ok(out) => refuses(out, "GIT_DIR"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("PTY check skipped: script(1) unavailable")
        }
        Err(e) => panic!("{e}"),
    }
    refuses(run(aida().args(TRAIN)).unwrap(), "GIT_DIR");
    assert_eq!(snapshot(home), before);
}

#[test]
fn task_4367_burndown_refusal_parks_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let project = home.join("project");
    repo(home);
    repo(&project);
    git(&project, &["worktree", "add", "-q", "--detach", "linked\n"]);
    let linked = project.join("linked\n");
    let run = |cwd: &Path, selector: &str, args: &[&str]| {
        clean(aida().env("GIT_DIR", selector).args(args), cwd, home)
    };
    refuses(run(&linked, "../.git", LAND), "GIT_DIR");
    let store = project.join(".aida-store");
    repo(&store);
    std::os::unix::fs::symlink(home, store.join("route")).unwrap();
    std::os::unix::fs::symlink(&project, project.join("route")).unwrap();
    std::os::unix::fs::symlink(&project, linked.join("route")).unwrap();
    fs::create_dir(project.join(".aida")).unwrap();
    fs::write(
        project.join(".aida/config.toml"),
        "store_path = '.aida-store'\n",
    )
    .unwrap();
    refuses(run(&linked, "route/.git", TRAIN), ".aida-store");
    let out = run(&linked, "route/.git", &["pr", "train", "--check", "1"]);
    assert_ne!(out.status.code(), Some(78), "{out:?}");
    assert_burndown_refuses_without_parking(&project, &store, home);
}

#[test]
fn task_4367_stray_store_ignored_by_modes_that_never_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let project = home.join("project");
    let store = project.join(".aida-store");
    repo(&project);
    repo(&store);
    let origin = format!("file://github.com{}", project.display()); // Local Git transport.
    git(&project, &["remote", "add", "origin", &origin]);
    fs::write(home.join("gh"), "#!/bin/sh\nprintf '%s\\n' '[]'\n").unwrap();
    fs::set_permissions(home.join("gh"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = aida();
    let env = aida_core::exec_context::Environment::capture();
    let path = env.get("PATH").unwrap_or_default().to_string_lossy();
    cmd.env("PATH", format!("{}:{path}", home.display()))
        .env("GIT_DIR", project.join(".git"))
        .args(["land", "run", "--dry-run"]);
    let out = clean(&mut cmd, &project, home);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("0 open change(s): none"));
    let out = clean(
        aida().env("GIT_DIR", project.join(".git")).args(TRAIN),
        &project,
        home,
    );
    refuses(out, ".aida-store");
}

#[test]
fn landing_preflight_linked_paths_and_routing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let project = home.join("project ");
    repo(&project);
    git(&project, &["worktree", "add", "-q", "--detach", "linked\n"]);
    let linked = project.join("linked\n");
    let raw = git(&linked, &["rev-parse", "--absolute-git-dir"]);
    let admin = Path::new(raw.strip_suffix('\n').unwrap());
    let mut cmd = aida();
    cmd.env("GIT_DIR", admin).args(LAND);
    let mut land = |params: &str| clean(cmd.env("GIT_CONFIG_PARAMETERS", params), &project, home);
    let out = land("'safe.directory'='*'");
    let text = [out.stdout, out.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(text.contains("no valid parent seat grant"), "{text}");
    refuses(land("'remote.origin.url'='/other'"), "remote.origin.url");
    git(&project, &["config", "extensions.worktreeConfig", "true"]);
    let origin = ["config", "--worktree", "remote.origin.url", "/other"];
    git(&linked, &origin);
    cmd.env_remove("GIT_CONFIG_PARAMETERS");
    let out = clean(&mut cmd, &project, home);
    refuses(out, "Git remote routing differs");
}

#[test]
fn landing_preflight_checks_linked_backlink_as_path_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let project = home.join("project");
    repo(&project);
    git(&project, &["remote", "add", "origin", "/same-origin"]);
    let linked = home.join(OsStr::from_bytes(b"sibling-\xff")).join("linked");
    let mut cmd = isolated(test_git::git_command());
    let out = clean(
        cmd.args(["worktree", "add", "-q", "--detach"]).arg(&linked),
        &project,
        home,
    );
    assert!(out.status.success(), "{out:?}");
    let raw = git(&linked, &["rev-parse", "--absolute-git-dir"]);
    let admin = Path::new(raw.strip_suffix('\n').unwrap());
    let run = || clean(aida().env("GIT_DIR", admin).args(LAND), &project, home);
    let out = run();
    let output = [out.stdout, out.stderr].concat();
    let output = String::from_utf8_lossy(&output);
    assert!(output.contains("no valid parent seat grant"), "{output}");

    git(&project, &["worktree", "add", "-q", "--detach", "decoy"]);
    // The other checkout has a real .git file but resolves to another admin directory.
    let decoy = project.join("decoy/.git");
    fs::write(admin.join("gitdir"), decoy.as_os_str().as_bytes()).unwrap();
    refuses(run(), "Git worktree backlink does not match its checkout");
}

#[test]
fn task_4367_pr_train_check_stalled_git_refuses_within_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let project = home.join("project");
    repo(&project);
    let source = home.join("shim.rs");
    fs::write(
        &source,
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(60)); }",
    )
    .unwrap();
    let compiler = Command::new("rustc")
        .arg(source)
        .arg("-o")
        .arg(home.join("git"))
        .output()
        .unwrap();
    assert!(compiler.status.success(), "{compiler:?}");
    let env = aida_core::exec_context::Environment::capture();
    let path = env.get("PATH").unwrap_or_default().to_string_lossy();
    let start = Instant::now();
    let out = clean(
        aida()
            .env("PATH", format!("{}:{path}", home.display()))
            .env("GIT_DIR", project.join(".git"))
            .args(["pr", "train", "--check", "1", "--timeout", "3"]),
        &project,
        home,
    );
    assert!(start.elapsed() < Duration::from_secs(5), "{out:?}");
    refuses(out, "Git did not answer within 10 seconds");
}

fn assert_burndown_refuses_without_parking(project: &Path, store: &Path, home: &Path) {
    use aida_core::{Requirement, RequirementStatus, RequirementType};

    let mut req = Requirement::new("Ready wave member".into(), String::new());
    req.spec_id = Some("TASK-0-1".into());
    req.status = RequirementStatus::Approved;
    req.req_type = RequirementType::Task;
    req.execution_mode = Some(aida_core::ExecutionMode::Drain);
    let directory = store.join("objects/TASK/000");
    fs::create_dir_all(&directory).unwrap();
    let object = serde_json::to_vec(&req).unwrap();
    fs::write(directory.join("TASK-0-1.yaml"), object).unwrap();
    fs::create_dir_all(store.join("registry/queues")).unwrap();
    fs::write(
        store.join("registry/queues/test.yaml"),
        format!("- user_id: test\n  requirement_id: {}\n  position: 0\n  added_by: test\n  added_at: 2026-01-01T00:00:00Z\n", req.id),
    ).unwrap();
    let args = ["burndown", "run", "--force"];
    let preview = clean(aida().args(args).arg("--dry-run"), project, home);
    assert!(preview.status.success(), "{preview:?}");
    let text = String::from_utf8_lossy(&preview.stdout);
    assert!(text.contains("1 blessed spec(s) will drain"), "{text}");
    let before = snapshot(home);
    let mut wave = aida();
    wave.args(args)
        .env("GIT_DIR", "route/.git")
        .env("GIT_TRACE", home.join("trace"));
    refuses(clean(&mut wave, project, home), ".aida-store");
    assert_eq!(snapshot(home), before);
}
