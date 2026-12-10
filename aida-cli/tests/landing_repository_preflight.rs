#![cfg(target_os = "linux")]
// trace:TASK-4367 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_aida");
const LAND: &[&str] = &["land", "run", "--once"];
const TRAIN: &[&str] = &["pr", "train", "1"];
const CHECK: &[&str] = &["pr", "train", "--check", "1", "--timeout", "3"];

fn shim(home: &Path, name: &str, body: &str) -> String {
    let source = home.join("shim.rs");
    fs::write(&source, format!("fn main() {{ {body} }}")).unwrap();
    let out = Command::new("rustc")
        .arg(source)
        .arg("-o")
        .arg(home.join(name))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let env = aida_core::exec_context::Environment::capture();
    format!(
        "{}:{}",
        home.display(),
        env.get("PATH").unwrap_or_default().to_string_lossy()
    )
}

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
            entries.insert(path.clone(), Some(fs::read(path).unwrap()));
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
    let trace2 = home.join("trace2");
    let config = format!("[trace2]\n eventTarget = {}\n", trace2.display());
    fs::write(home.join(".gitconfig"), config).unwrap();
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
    refuses(run(aida().args(CHECK)).unwrap(), "GIT_DIR");
    assert_eq!(snapshot(home), before);
    git(home, &["-C", "project", "rev-parse", "HEAD"]);
    assert!(trace2.is_file(), "configured Trace2 target did not write");
}

#[test]
fn landing_preflight_relative_selector_checks_main_and_store() {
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
    let out = clean(
        aida()
            .env("GIT_INDEX_FILE", project.join(".git/index"))
            .args(CHECK),
        &linked,
        home,
    );
    refuses(out, "Git path differs for --git-path index");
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
}

#[test]
fn task_4367_stray_store_ignored_by_modes_that_never_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let project = home.join("project");
    repo(&project);
    repo(&project.join(".aida-store"));
    let origin = format!("file://github.com{}", project.display()); // Local Git transport.
    git(&project, &["remote", "add", "origin", &origin]);
    let path = shim(home, "gh", r#"println!("[]");"#);
    let preview = |args: &[&str]| {
        clean(
            aida()
                .env("PATH", &path)
                .env("GIT_DIR", project.join(".git"))
                .args(args),
            &project,
            home,
        )
    };
    let out = preview(&["land", "run", "--dry-run"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("0 open change(s): none"));
    let preview_args = ["pr", "train", "--dry-run", "1"];
    assert_ne!(preview(&preview_args).status.code(), Some(78));

    let store = home.join("configured-store");
    repo(&store);
    fs::create_dir(store.join("objects")).unwrap();
    let before = snapshot(&project);
    refuses(
        clean(
            aida()
                .env("PATH", &path)
                .env("GIT_DIR", project.join(".git"))
                .env("AIDA_STORE", &store)
                .args(preview_args),
            &project,
            home,
        ),
        "configured-store",
    );
    assert_eq!(snapshot(&project), before);
    fs::create_dir_all(project.join(".aida")).unwrap();
    fs::write(
        project.join(".aida/config.toml"),
        "store_path = '../configured-store'\n",
    )
    .unwrap();
    refuses(preview(&preview_args), "configured-store");
}

#[test]
fn task_4367_pr_train_check_stalled_git_refuses_within_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    repo(home);
    let path = shim(
        home,
        "git",
        "std::thread::sleep(std::time::Duration::from_secs(8));",
    );
    let start = Instant::now();
    let out = clean(
        aida()
            .env("PATH", path)
            .env("GIT_DIR", home.join(".git"))
            .args(CHECK),
        home,
        home,
    );
    assert!(start.elapsed() < Duration::from_secs(5), "{out:?}");
    refuses(out, "Git did not answer within 3 seconds");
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
