#![cfg(target_os = "linux")]
// trace:TASK-4367 | ai:codex
mod support;
#[path = "support/test_git.rs"]
mod test_git;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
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
            entries.insert(path.clone(), fs::read(path).ok());
        }
    }
    entries
}

fn refuses(out: Output, reason: &str) {
    assert_eq!(out.status.code(), Some(78), "{out:?}");
    assert!(String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).contains(reason));
}

fn real_git() -> PathBuf {
    let env = aida_core::exec_context::Environment::capture();
    std::env::split_paths(env.get("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .and_then(|path| path.canonicalize().ok())
        .unwrap()
}

fn shell_shim(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn task_4367_s3_foreign() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let (project, other) = (home.join("project"), home.join("other"));
    repo(&project);
    repo(&other);
    let fail = r#"echo called > "$HOME/called"; exit 1"#;
    for name in ["gh", "claude", "codex"] {
        shell_shim(&home.join(name), fail);
    }
    symlink(real_git(), home.join("git")).unwrap();
    let before = snapshot(home);
    let routes = "pr ship 1|ship|queue work TASK-1|drain start|dispatch tick|\
                  land mode reconcile|advisor loops train-worker";
    for route in routes.split('|') {
        let mut cmd = aida();
        cmd.env("PATH", home).env("GIT_DIR", other.join(".git"));
        let out = clean(cmd.args(route.split_whitespace()), &project, home);
        refuses(
            out,
            "Nothing was fetched or written. Unset GIT_DIR, or try again.",
        );
        assert!(!home.join("called").exists(), "{route} launched a tool");
        assert!(snapshot(home) == before, "{route} modified the fixture");
    }
}

fn check_ship_git_child_environment(rows: &[&[(&str, &str)]]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    repo(home);
    git(home, &["checkout", "-qb", "task-1-feature"]);
    let calls = home.join("git-calls");
    fs::create_dir(home.join("real")).unwrap();
    symlink(real_git(), home.join("real/git")).unwrap();
    shell_shim(
        &home.join("git"),
        r#"printf '%s|%s|%s|%s|%s|%s\n' "$*" "${GIT_DIR-unset}" "${GIT_INDEX_FILE-unset}" \
            "${GIT_CONFIG_COUNT-unset}" "${GIT_CONFIG_KEY_0-unset}" "${GIT_CONFIG_VALUE_0-unset}" >> "$HOME/git-calls"
        exec "$HOME/real/git" "$@""#,
    );
    for &env in rows {
        let mut cmd = aida();
        cmd.env("PATH", home)
            .envs(env.iter().copied())
            .args(["ship", "--dry-run", "TASK-1"]);
        fs::write(&calls, []).unwrap();
        let out = clean(&mut cmd, home, home);
        assert!(out.status.success(), "{out:?}");
        let log = fs::read_to_string(&calls).unwrap();
        let probes = log.matches("worktree list --porcelain -z|").count();
        let selector = env.iter().any(|&(key, _)| key == "GIT_DIR");
        assert_eq!(probes, usize::from(selector), "{log}");
        let config = env.first().map_or("unset|unset|unset", |_| "1|gc.auto|0");
        let status = format!("status --porcelain --untracked-files=no|unset|unset|{config}");
        assert!(log.lines().any(|line| line.ends_with(&status)), "{log}");
    }
    tmp
}

#[test]
fn task_4367_s3_git_child_environment() {
    let config = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "gc.auto"),
        ("GIT_CONFIG_VALUE_0", "0"),
    ];
    let selectors = [("GIT_DIR", ".git"), ("GIT_INDEX_FILE", ".git/index")];
    let tmp = check_ship_git_child_environment(&[&config, &[&config[..], &selectors].concat()]);
    let home = tmp.path();
    let run =
        |cmd: &mut Command| clean(cmd.env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"), home, home);
    let control = run(isolated(Command::new(real_git())).args(["rev-parse", "--show-toplevel"]));
    assert!(!control.status.success(), "{control:?}");
    assert!(String::from_utf8_lossy(&control.stderr).contains("dubious ownership"));
    let out = run(aida()
        .envs([config[0], ("GIT_CONFIG_KEY_0", "safe.directory")])
        .env("GIT_CONFIG_VALUE_0", home.canonicalize().unwrap())
        .args(["ship", "--dry-run", "TASK-1"]));
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("aida ship — TASK-1"));
}

#[test]
fn task_4367_s3_without_git_environment_skips_probes() {
    check_ship_git_child_environment(&[&[]]);
}

#[test]
fn task_4367_drain_child() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let (source, target) = (home.join("source"), home.join("target"));
    repo(&source);
    repo(&target);
    let init = "init --no-skills --no-hooks --no-roles --no-post-hooks";
    let out = clean(aida().args(init.split_whitespace()), &target, home);
    assert!(out.status.success(), "{out:?}");
    let grant = support::ensure_seat_for(home, &target, "t", "advisor", &[]).unwrap();
    let receipt = home.join("session.json");
    let mut cmd = aida();
    let out = clean(
        cmd.args(["drain", "start", "--project"])
            .arg(&target)
            .env("GIT_DIR", target.join(".git"))
            .env("AIDA_USER", "t")
            .env("AIDA_SESSION_GRANT", grant)
            .env("AIDA_CONTAINED", "1")
            .env("AIDA_NO_HUMAN_ACKNOWLEDGED", "1")
            .env("AIDA_ORCHESTRATED_LEASE_RECEIPT", &receipt),
        &source,
        home,
    );
    // The child reaches normal empty-queue exhaustion before any pickup.
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no drivable items in the queue"),
        "{out:?}"
    );
    assert!(!receipt.with_extension("refusal.txt").exists());
    cmd.env("GIT_DIR", source.join(".git"));
    refuses(clean(&mut cmd, &source, home), "Git path differs");
    cmd.env_remove("GIT_DIR");
    cmd.env("GIT_CONFIG_PARAMETERS", "'gc.auto=0'");
    let out = clean(&mut cmd, home, home);
    assert!(String::from_utf8_lossy(&out.stderr).contains("no drivable items in the queue"));
    cmd.env("GIT_CONFIG_PARAMETERS", "'url.x.insteadOf=0'");
    refuses(clean(&mut cmd, home, home), "injected Git config key");

    cmd.env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_CEILING_DIRECTORIES", &source);
    let ceiling = clean(&mut cmd, home, home);
    fs::write(source.join(".git/config"), "[broken\n").unwrap();
    cmd.env_remove("GIT_CEILING_DIRECTORIES").envs([
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "gc.auto"),
        ("GIT_CONFIG_VALUE_0", "0"),
    ]);
    let harmless = clean(&mut cmd, &source, home);
    let [ceiling, harmless] = [&ceiling, &harmless].map(|out| String::from_utf8_lossy(&out.stderr));
    assert!(
        [&ceiling, &harmless]
            .iter()
            .all(|err| err.contains("no drivable items in the queue")),
        "neutral ceiling: {ceiling}\nbroken config with gc.auto: {harmless}"
    );
    cmd.env("GIT_CONFIG_KEY_0", "url.x.insteadOf");
    refuses(clean(&mut cmd, &source, home), "injected Git config key");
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

// The coordinator advances the store remote (and, on request, reconfigures the
// store); the forge lists one open wave change for the ready member.
const WAVE: &str = r##"use std::fs;
    let exe = std::env::current_exe().unwrap();
    let home = exe.parent().unwrap();
    let args = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    if exe.ends_with("claude") {
        if home.join("change-store").exists() {
            let selector = std::env::var("GIT_DIR").unwrap_or_else(|_| "unset".into());
            fs::write(home.join("coordinator-selector"), selector).unwrap();
            fs::write(".aida/config.toml", "store_path = 'alternate'\n").unwrap();
        }
        fs::copy(home.join("next"), home.join("origin.git/refs/heads/aida-store")).unwrap();
    } else if args == "--version" {
        println!("gh version 2.75.0");
    } else if args.starts_with("pr merge 1 ") {
        let sha = fs::read_to_string(home.join("wave-head")).unwrap();
        assert!(args.contains(&format!("--match-head-commit {sha}")), "{}", args);
        fs::write(home.join("origin.git/refs/heads/main"), sha).unwrap();
        fs::write(home.join("wave-merged"), []).unwrap();
    } else if args.starts_with("pr view") && home.join("wave-head").exists() {
        let sha = fs::read_to_string(home.join("wave-head")).unwrap();
        if args.contains("state,mergeable,reviewDecision,headRefOid") {
            println!("OPEN\tMERGEABLE\tAPPROVED\t{sha}");
        } else {
            println!(r#"{{"state":"OPEN","baseRefName":"main","headRefName":"wave-TASK-0-1","headRefOid":"{sha}","author":{{"login":"writer"}}}}"#);
        }
    } else if args.starts_with("pr list") && !home.join("wave-merged").exists() {
        println!("{}", r#"[{"number":1,"title":"Ready wave member (TASK-0-1)","headRefName":"wave-TASK-0-1","headRefOid":"1111111111111111111111111111111111111111","baseRefName":"main","state":"OPEN","mergeable":"MERGEABLE","reviewDecision":"APPROVED","statusCheckRollup":[],"labels":[],"isDraft":false,"createdAt":"2026-01-01T00:00:00Z"}]"#);
    } else {
        println!("[]");
    }"##;

#[test]
fn task_4367_burndown_refusal_parks_nothing_and_residual_uses_one_store() {
    use aida_core::{ExecutionMode, Requirement, RequirementStatus, RequirementType};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let (project, origin) = (home.join("project"), home.join("origin.git"));
    let (store, alternate) = (project.join(".aida-store"), project.join("alternate"));
    repo(home);
    repo(&project);
    let init = "init --no-skills --no-hooks --no-roles --no-post-hooks";
    let out = clean(aida().args(init.split_whitespace()), &project, home);
    assert!(out.status.success(), "{out:?}");
    let mut req = Requirement::new("Ready wave member".into(), String::new());
    req.spec_id = Some("TASK-0-1".into());
    req.status = RequirementStatus::Approved;
    req.req_type = RequirementType::Task;
    req.execution_mode = Some(ExecutionMode::Drain);
    let object = store.join("objects/TASK/000/TASK-0-1.yaml");
    fs::create_dir_all(object.parent().unwrap()).unwrap();
    fs::create_dir_all(store.join("registry/queues")).unwrap();
    let entry = "position: 0\n  added_by: t\n  added_at: 2026-01-01T00:00:00Z";
    let queue = format!("- user_id: t\n  requirement_id: {}\n  {entry}\n", req.id);
    fs::write(store.join("registry/queues/t.yaml"), queue).unwrap();
    let head = |repo: &Path| git(repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let routing = "store_path = '.aida-store'\n[forge]\nprovider = 'github'\n";
    let mut commit = |req: &Requirement, routing: String| {
        fs::write(&object, serde_json::to_vec(req).unwrap()).unwrap();
        fs::write(store.join("routing.toml"), routing).unwrap();
        git(&store, &["add", "-A"]);
        git(&store, &["commit", "-qm", "wave"]);
        head(&store)
    };
    let base = commit(&req, routing.into());
    // Only the remote holds the change and later reroutes the configuration.
    req.tags.insert("review:draft-only".into());
    let next = commit(&req, routing.replace(".aida-store", "alternate"));
    git(&store, &["reset", "-q", "--hard", &base]);
    git(&project, &["branch", "next", &next]);
    git(home, &["clone", "-q", "--bare", "project", "origin.git"]);
    let url = format!("file://github.com{}", origin.display()); // Local Git transport.
    git(&project, &["remote", "add", "origin", &url]);
    let config = project.join(".aida/config.toml");
    fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(store.join("routing.toml"), &config).unwrap();
    repo(&alternate);
    let alternate_head = head(&alternate);
    fs::write(home.join("next"), &next).unwrap();
    let path = shim(home, "gh", WAVE);
    fs::hard_link(home.join("gh"), home.join("claude")).unwrap();
    let run = |args: &[&str], env: &[(&str, &OsStr)]| {
        let wave = [
            "burndown",
            "run",
            "--force",
            "--max",
            "1",
            "--concurrency",
            "1",
        ];
        let mut cmd = aida();
        cmd.env("PATH", &path).args(wave).args(args);
        clean(cmd.envs(env.iter().copied()), &project, home)
    };
    let text = |out: &Output| {
        String::from_utf8_lossy(&[&out.stdout[..], &out.stderr].concat()).into_owned()
    };

    let out = text(&run(&["--dry-run"], &[]));
    assert!(out.contains("1 blessed spec(s) will drain"), "{out}");
    std::os::unix::fs::symlink(&project, project.join("route")).unwrap();
    std::os::unix::fs::symlink(home, store.join("route")).unwrap();
    let before = snapshot(home);
    // The selector names the code checkout at the main root, another repository at the store.
    let at_store = [("GIT_DIR", OsStr::new("route/.git"))];
    refuses(run(&[], &at_store), ".aida-store");
    refuses(run(&["--dry-run"], &at_store), ".aida-store");
    assert_eq!(snapshot(home), before);

    let armed = [("GIT_CONFIG_COUNT", OsStr::new("0"))];
    fs::write(home.join("change-store"), []).unwrap();
    // The fixture override lets the coordinator inherit the real process env.
    let out = text(&run(
        &[],
        &[
            ("GIT_DIR", OsStr::new(".git")),
            ("AIDA_AGENT_CMD", home.join("claude").as_os_str()),
        ],
    ));
    assert!(out.contains("alternate. Nothing was refreshed."), "{out}");
    assert_eq!(
        fs::read_to_string(home.join("coordinator-selector")).unwrap(),
        "unset"
    );
    let held = || {
        fs::read_to_string(&object)
            .unwrap()
            .contains("review:draft-only")
    };
    assert!(!held(), "the remote-only hold arrived without a refresh");
    assert_eq!(head(&alternate), alternate_head);
    git(&store, &["checkout", "--", "routing.toml"]);
    fs::remove_file(home.join("change-store")).unwrap();
    fs::write(origin.join("refs/heads/aida-store"), &base).unwrap();

    let out = run(&[], &armed);
    assert!(out.status.success(), "{out:?}");
    assert!(!text(&out).contains("integrating"), "{out:?}");
    assert!(held(), "{out:?}");

    // A second wave starts ready; the coordinator leaves it Done with an open PR.
    git(&store, &["reset", "-q", "--hard", &base]);
    fs::remove_file(store.join("route")).unwrap();
    fs::write(origin.join("refs/heads/aida-store"), &base).unwrap();
    req.tags.remove("review:draft-only");
    req.status = RequirementStatus::Done;
    let done = commit(&req, routing.into());
    git(&store, &["reset", "-q", "--hard", &base]);
    fs::write(home.join("next"), done).unwrap();
    let msg = "Land (TASK-0-1)";
    let sha = git(
        &project,
        &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", msg],
    );
    let sha = sha.trim();
    git(&project, &["branch", "wave-TASK-0-1", sha]);
    git(&project, &["push", "-q", "origin", "wave-TASK-0-1"]);
    git(&project, &["fetch", "-q", "origin", "main"]);
    git(&project, &["remote", "set-head", "origin", "main"]);
    fs::write(home.join("wave-head"), sha).unwrap();
    let id = "1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f";
    let at = chrono::Utc::now().to_rfc3339();
    let identity = ["session:fixture-reviewer"];
    let receipt = serde_json::json!({"id":id,"sha":sha,"subject":"PR-1","recorded_at":at,"identity":identity});
    let verdict = serde_json::json!({"verdict":"approved","reviewed_sha":sha,"recorded_at":at,"recorded_by":"aida review record (operator)","recorder_attestation":{"sha":sha,"human_at_tty":true,"receipt_id":id,"identity":identity}});
    for (path, body) in [
        (
            home.join(format!(".aida/review-receipts/{id}.json")),
            receipt,
        ),
        (project.join(".aida/review-verdicts/PR-1.json"), verdict),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body.to_string()).unwrap();
    }
    let out = run(&[], &armed);
    let log = text(&out);
    assert!(
        out.status.success() && log.contains("merged PR-1") && !log.contains("parked —"),
        "{log}"
    );
    assert_eq!(head(&project), sha, "{log}");
    let landed = aida_core::object_store::read_object_from_path(&object).unwrap();
    assert_eq!(landed.status, RequirementStatus::Completed, "{log}");
}

// trace:TASK-4367 | ai:claude
fn release_repo(path: &Path) {
    repo(path);
    let manifest = "[workspace]\nrepository = \"https://github.com/joemooney/aida\"\n";
    fs::write(path.join("Cargo.toml"), manifest).unwrap();
}

fn release_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let (project, other, away) = (home.join("project"), home.join("other"), home.join("away"));
    release_repo(&project);
    repo(&other);
    fs::create_dir(&away).unwrap();
    (tmp, project, other, away)
}

#[test]
fn task_4367_release_check_explicit_checkout_passes() {
    let (_tmp, project, _, away) = release_fixture();
    // The unarmed control and the selector naming the AIDA_DEV_REPO checkout.
    for selector in [None, Some(project.join(".git"))] {
        let mut cmd = aida();
        cmd.env("AIDA_DEV_REPO", &project)
            .args(["release", "check"]);
        if let Some(selector) = &selector {
            cmd.env("GIT_DIR", selector);
        }
        let out = clean(&mut cmd, &away, &away);
        assert!(out.status.success(), "{selector:?}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!("repo:    {}", project.display())),
            "{stdout}"
        );
    }
}

#[test]
fn task_4367_release_check_foreign_selector_refused() {
    let (_tmp, project, other, away) = release_fixture();
    let check = |cwd: &Path, env: &[(&str, &OsStr)]| {
        clean(
            aida().envs(env.iter().copied()).args(["release", "check"]),
            cwd,
            &away,
        )
    };
    let dev_repo = ("AIDA_DEV_REPO", project.as_os_str());
    let foreign = ("GIT_DIR", other.join(".git").into_os_string());
    refuses(
        check(&away, &[dev_repo, (foreign.0, &foreign.1)]),
        "GIT_DIR",
    );
    refuses(check(&project, &[(foreign.0, &foreign.1)]), "GIT_DIR");
    // A selector with no release checkout, and a checkout Git cannot resolve.
    refuses(
        check(&away, &[("GIT_DIR", project.join(".git").as_os_str())]),
        "no release",
    );
    let plain = away.join("plain");
    fs::create_dir(&plain).unwrap();
    fs::copy(project.join("Cargo.toml"), plain.join("Cargo.toml")).unwrap();
    let config = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "gc.auto"),
        ("GIT_CONFIG_VALUE_0", "0"),
    ];
    refuses(
        check(&plain, &config.map(|(k, v)| (k, OsStr::new(v)))),
        "GIT_CONFIG",
    );
}

#[test]
fn task_4367_release_after_pr_refused_before_forge() {
    let (tmp, project, other, _) = release_fixture();
    let home = tmp.path().canonicalize().unwrap();
    git(
        &project,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/project.git",
        ],
    );
    let log = home.join("gh.log");
    let body = format!(
        r#"std::fs::write({:?}, "called").unwrap(); std::process::exit(1);"#,
        log
    );
    let path = shim(&home.join("away"), "gh", &body);
    let before = snapshot(&home);
    let mut cmd = aida();
    cmd.env("PATH", path).env("GIT_DIR", other.join(".git"));
    let out = clean(cmd.args(["release", "--after-pr", "1"]), &project, &home);
    refuses(out, "GIT_DIR");
    assert!(!log.exists(), "the forge was called");
    // No landing_read_failures record or any other write.
    assert_eq!(snapshot(&home), before);
}

#[test]
fn task_4367_dev_patch_and_dev_release_patch_refused_before_script() {
    let (tmp, project, other, _) = release_fixture();
    let home = tmp.path().canonicalize().unwrap();
    let marker = home.join("release-ran");
    let body = format!(r#"std::fs::write({:?}, "ran").unwrap();"#, marker);
    fs::create_dir(project.join("scripts")).unwrap();
    shim(&project.join("scripts"), "release.sh", &body);
    // The store is one commit behind its origin, so a pull would move it.
    repo(&home.join("origin"));
    git(
        &home.join("origin"),
        &["commit", "-qm", "two", "--allow-empty"],
    );
    git(&home, &["clone", "-q", "origin", "project/store"]);
    git(&project.join("store"), &["reset", "-q", "--hard", "HEAD~1"]);
    fs::create_dir(project.join(".aida")).unwrap();
    fs::write(project.join(".aida/config.toml"), "store_path = 'store'\n").unwrap();
    std::os::unix::fs::symlink(&project, project.join("route")).unwrap();
    let before = snapshot(&home);
    for form in [&["dev", "patch"][..], &["dev", "release", "patch"]] {
        let out = clean(
            aida().env("GIT_DIR", other.join(".git")).args(form),
            &project,
            &home,
        );
        refuses(out, "GIT_DIR");
        assert!(!marker.exists(), "{form:?} started release.sh");
        assert_eq!(snapshot(&home), before, "{form:?}");
    }
    let out = clean(
        aida().env("GIT_DIR", "route/.git").args(["dev", "patch"]),
        &project,
        &home,
    );
    assert!(!marker.exists(), "release.sh started: {out:?}");
    refuses(out, "configured store");
    assert_eq!(snapshot(&home), before);

    // Invalid UTF-8 makes the existing store configuration unreadable. trace:TASK-4367 | ai:codex
    fs::write(project.join(".aida/config.toml"), [0xff]).unwrap();
    let before = snapshot(&home);
    let out = clean(
        aida()
            .env("GIT_DIR", project.join(".git"))
            .args(["dev", "patch"]),
        &project,
        &home,
    );
    refuses(out, "cannot read release store configuration");
    assert!(!marker.exists(), "release.sh started");
    assert_eq!(snapshot(&home), before);
}

// trace:BUG-3118 | ai:codex
#[test]
fn bug_3118_t1_open_changes_and_stalls_show_the_refusal_on_both_forges() {
    use serde_json::json;
    for (forge, key, prefix) in [
        ("github", "PR-7", "pull"),
        ("gitlab", "MR-7", "merge-requests"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        repo(root);
        git(root, &["checkout", "-qb", "task-1-topic"]);
        fs::write(root.join("change"), "change").unwrap();
        git(root, &["add", "change"]);
        git(root, &["commit", "-qm", "topic (TASK-1)"]);
        let head = git(root, &["rev-parse", "HEAD"]);
        let head = head.trim();
        let url = format!("https://{forge}.com/group/project.git");
        git(root, &["remote", "add", "origin", &url]);
        let remote_head = format!("refs/{prefix}/7/head");
        git(root, &["update-ref", &remote_head, head]);
        let shim = |name: &str, body: &str| shell_shim(&root.join(name), body);
        shim(
            "git",
            &format!(
                r#"case "$1" in
fetch|ls-remote) exec /usr/bin/git -c maintenance.auto=false -c gc.auto=0 -c "url.file://$PWD.insteadOf={url}" "$@" ;;
*) exec /usr/bin/git -c maintenance.auto=false -c gc.auto=0 "$@" ;;
esac"#
            ),
        );
        let gh = json!({"number":7,"state":"OPEN","title":"topic","headRefOid":head,
            "headRefName":"task-1-topic","baseRefName":"main","isDraft":false,"statusCheckRollup":[]});
        let gl = json!({"iid":7,"state":"opened","title":"topic","sha":head,
            "source_branch":"task-1-topic","target_branch":"main","draft":false,"author":{"username":"test"}});
        shim(
            "gh",
            &format!(
                r#"case "$1 $2" in
"pr list") echo '[{gh}]' ;;
"pr view") echo '{gh}' ;;
"--version ") echo 'gh version 2' ;;
"api --help") echo 'Usage: gh api <endpoint> [flags]' ;;
api\ *actions/runs*) echo '{{"total_count":0,"workflow_runs":[]}}' ;;
*) exit 1 ;;
esac"#
            ),
        );
        shim(
            "glab",
            &format!(
                r#"case "$*" in
--version) echo 'glab version 1.36'; exit ;;
*--include*) printf 'HTTP/1.1 200 OK\r\n\r\n' ;;
esac
case "$*" in
*pipelines*) echo '[]' ;;
*merge_requests/7*) echo '{gl}' ;;
*merge_requests*) echo '[{gl}]' ;;
*) exit 1 ;;
esac"#
            ),
        );
        let write = |path: &str, body: String| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        let at = chrono::Utc::now().to_rfc3339();
        let id = "1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f";
        let identity = ["session:fixture-reviewer"];
        write(
            &format!(".aida/review-receipts/{id}.json"),
            json!({
                "id":id,"sha":head,"subject":"PR-7","recorded_at":at,"identity":identity
            })
            .to_string(),
        );
        let mut request = json!({"verdict":"request-changes","reviewed_sha":head,"recorded_at":at,"recorded_by":"reviewer"});
        let mut approval = request.clone();
        approval["verdict"] = "approved".into();
        approval["recorder_attestation"] =
            json!({"sha":head,"human_at_tty":true,"receipt_id":id,"identity":identity});
        let event = |seq, record| json!({"v":2,"seq":seq,"at":at,"change":key,"head":head,"kind":"verdict","record":record});
        write(
            &format!(".aida/gate-ledger/{key}.jsonl"),
            format!("{}\n{}\n", event(1, &request), event(2, &approval)),
        );
        let marker = ".aida/gate-ledger/bindings-complete.json";
        write(marker, json!({"format":1}).to_string());
        let fence = "gate-ledger-is-format-2.this-aida-is-too-old-to-write-it/upgrade-aida";
        symlink(fence, root.join(".aida/gate-ledger.lock")).unwrap();
        if key == "MR-7" {
            write(".aida/review-verdicts/PR-7.json", approval.to_string());
        }
        request["recorded_at"] = "2026-01-01T00:00:00Z".into();
        write(".aida/review-verdicts/TASK-1.json", request.to_string());
        for page in ["stalls", "status"] {
            let path = format!("{}:/usr/bin:/bin", root.display());
            let out = clean(aida().env("PATH", path).args(["land", page]), root, root);
            assert!(out.status.success(), "{out:?}");
            let text = String::from_utf8(out.stdout).unwrap();
            for expected in ["BLOCKED", "TASK-1", "--rereview <reason>"] {
                assert!(text.contains(expected), "{forge}: {text}");
            }
            assert!(!text.contains("STUCK-REWORK"), "{forge}: {text}");
        }
    }
}
