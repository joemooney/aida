// trace:TASK-4367 | ai:codex
#![cfg(target_os = "linux")]

#[path = "support/test_git.rs"]
mod test_git;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn environment<'a>(command: &'a mut Command, home: &Path) -> &'a mut Command {
    let env = aida_core::exec_context::Environment::capture();
    command
        .env_clear()
        .env("PATH", env.get("PATH").unwrap())
        .env("HOME", home)
        .env("AIDA_HOME", home)
        .env("AIDA_TELEMETRY", "0")
}

fn git(repo: &Path, home: &Path, args: &[&str]) -> Vec<u8> {
    let output = environment(&mut test_git::git_command(), home)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
        ])
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    output.stdout
}

fn run(cwd: &Path, home: &Path, foreign: &Path, args: &[&str]) -> Output {
    environment(&mut Command::new("timeout"), home)
        .args(["--kill-after=1s", "15s", env!("CARGO_BIN_EXE_aida")])
        .current_dir(cwd)
        .env("GIT_DIR", foreign)
        .env("AIDA_ORCHESTRATED_LEASE_RECEIPT", cwd.join(".aida/receipt"))
        .args(args)
        .output()
        .unwrap()
}

type Tree = BTreeMap<PathBuf, (u32, Vec<u8>)>;

fn snapshot(root: &Path, home: &Path) -> (Vec<u8>, Tree) {
    fn visit(dir: &Path, root: &Path, tree: &mut Tree) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let bytes = if meta.is_dir() {
                visit(&path, root, tree);
                Vec::new()
            } else if meta.is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else {
                assert!(meta.is_file(), "unexpected entry {path:?}");
                fs::read(&path).unwrap()
            };
            let relative = path.strip_prefix(root).unwrap().into();
            tree.insert(relative, (meta.mode(), bytes));
        }
    }
    let mut tree = Tree::new();
    visit(root, root, &mut tree);
    (git(root, home, &["show-ref"]), tree)
}

fn message(output: &Output) -> String {
    String::from_utf8_lossy(&[output.stdout.as_slice(), &output.stderr].concat()).into_owned()
}

fn effective_root_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let [main, linked, home] = ["project", "lanes/linked", "home"].map(|name| root.join(name));
    for dir in [&main, linked.parent().unwrap(), &home] {
        fs::create_dir(dir).unwrap();
    }
    for repo in [root, &main] {
        git(repo, &home, &["init", "-q", "-b", "main"]);
        git(repo, &home, &["commit", "-qm", "fixture", "--allow-empty"]);
    }
    git(
        &main,
        &home,
        &["worktree", "add", "--detach", "../lanes/linked"],
    );
    (main, linked, home)
}

#[test]
fn task_4367_effective_root_main_relative_selector_reaches_admission() {
    let temp = tempfile::tempdir().unwrap();
    let (main, linked, home) = effective_root_fixture(temp.path());
    let selector = Path::new("../project/.git");
    assert!(main.join(selector).is_dir() && !linked.join(selector).exists());
    let output = run(&linked, &home, selector, &["land", "run", "--once"]);
    let text = message(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("no valid parent seat grant is active"),
        "{text}"
    );
    assert!(main.join(".aida/admission-owner").is_dir());
}

#[test]
fn task_4367_effective_root_other_repo_still_refused() {
    let temp = tempfile::tempdir().unwrap();
    let (main, linked, home) = effective_root_fixture(temp.path());
    let trace = temp.path().join("git-trace");
    let output = environment(&mut Command::new("timeout"), &home)
        .args(["--kill-after=1s", "15s", env!("CARGO_BIN_EXE_aida")])
        .current_dir(&linked)
        .env("GIT_DIR", "../.git")
        .env("GIT_TRACE", &trace)
        .args(["land", "run", "--once"])
        .output()
        .unwrap();
    let text = message(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("GIT_DIR: the environment selects another repository")
            && text.contains(main.to_str().unwrap()),
        "{text}"
    );
    assert!(!main.join(".aida/admission-owner").exists());
    assert!(!main.join(".aida/cache/land-run.lock").exists());
    let git_trace = fs::read_to_string(trace).unwrap();
    assert!(!git_trace.contains("built-in: git fetch"), "{git_trace}");
}

#[test]
fn landing_commands_refuse_before_any_write() {
    let temp = tempfile::tempdir().unwrap();
    let [project, other, home] = ["project", "other", "home"].map(|name| temp.path().join(name));
    fs::create_dir(&home).unwrap();
    for repo in [&project, &other] {
        fs::create_dir_all(repo.join(".aida")).unwrap();
        git(repo, &home, &["init", "-q", "-b", "main"]);
        git(repo, &home, &["commit", "-qm", "fixture", "--allow-empty"]);
        fs::write(repo.join(".aida/sentinel"), b"initial state").unwrap();
    }
    let foreign = other.join(".git");
    let state = || [&project, &other].map(|repo| snapshot(repo, &home));
    let before = state();
    let cases: &[(&[&str], bool)] = &[
        (&["ship", "TASK-1", "-m", "fixture"], true),
        (&["pr", "ship", "7"], true),
        (&["pr", "ship-batch", "7"], true),
        (&["pr", "train", "7"], true),
        (&["pr", "emergency-land", "7"], true),
        (&["land", "run"], true),
        (&["land", "mode", "set", "ci-gated"], false),
        (&["land", "mode", "reconcile"], false),
        (&["drain", "start", "TASK-1"], false),
        (&["drain", "resume", "TASK-1"], false),
        (&["burndown", "run"], true),
        (&["release", "--after-pr", "7"], false),
        (&["queue", "work", "TASK-1"], true),
        (&["dispatch", "tick"], false),
        (&["dispatch", "serve"], false),
        (&["advisor", "loops", "train-worker"], false),
        (&["--format", "human", "pr", "review", "PR-7"], false),
    ];
    let refuse = |cwd: &Path, args: &[&str]| {
        let output = run(cwd, &home, &foreign, args);
        let text = message(&output);
        assert!(
            !output.status.success()
                && text.contains("GIT_DIR")
                && text.contains("the environment selects another repository"),
            "{args:?} from {cwd:?}: {}\n{text}",
            output.status
        );
        assert!(state() == before, "{args:?} changed a repository");
    };
    for &(args, dry_run) in cases {
        refuse(&project, args);
        if dry_run {
            let mut preview = args.to_vec();
            preview.push("--dry-run");
            refuse(&project, &preview);
        }
    }
    refuse(&project.join(".aida"), &["pr", "ship", "7"]);
    refuse(&home, &["pr", "ship", "7"]);
    let text = message(&run(&project, &home, &foreign, &["dispatch", "list"]));
    assert!(
        !text.contains("the environment selects another repository"),
        "{text}"
    );
}
