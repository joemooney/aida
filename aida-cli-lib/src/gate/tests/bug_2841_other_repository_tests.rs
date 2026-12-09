// trace:TASK-4367 | ai:codex
use super::*;
use crate::test_env::{run_path_isolated_test, EnvVarGuard, EnvVarsGuard};

fn git(root: &Path, args: &[&str]) -> String {
    let mut git = crate::test_git::git_command();
    let out = git.current_dir(root).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim_end().into()
}

fn repo(parent: &Path, name: &str) -> std::path::PathBuf {
    let root = parent.join(name);
    std::fs::create_dir(&root).unwrap();
    crate::test_git::commit_fixture(&root);
    root
}

fn repository_refusal(why: &str, name: &str) -> bool {
    why.contains(name) && why.contains("selects another repository")
}

#[test]
fn bug_2841_s5a_refuses_other_paths_and_unreadable_git() {
    if run_path_isolated_test() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "project");
    let other = repo(temp.path(), "other");
    for (name, path) in [
        ("GIT_DIR", other.join(".git")),
        ("GIT_COMMON_DIR", other.join(".git")),
        ("GIT_OBJECT_DIRECTORY", other.join(".git/objects")),
    ] {
        let _selector = EnvVarGuard::set(name, path);
        let why = other_repository_refusal(Some(&root)).unwrap();
        assert!(repository_refusal(&why, name), "{why}");
        assert!(why.contains("Nothing was fetched or merged"), "{why}");
        assert!(why.contains(&format!("Unset {name}")), "{why}");
    }
    {
        let _selectors = EnvVarsGuard::set(&[
            ("GIT_DIR", other.join(".git").to_str().unwrap()),
            ("GIT_COMMON_DIR", root.join(".git").to_str().unwrap()),
        ]);
        let why = other_repository_refusal(Some(&root)).expect("foreign Git directory");
        assert!(repository_refusal(&why, "GIT_DIR"), "{why}");
    }
    let _selector = EnvVarGuard::set("GIT_DIR", other.join("missing"));
    let why = other_repository_refusal(Some(&root)).unwrap();
    assert!(
        why.contains("GIT_DIR") && why.contains("not a git repository"),
        "{why}"
    );
}

#[test]
fn bug_2841_s5a_same_repository_across_worktrees_and_aliases() {
    if run_path_isolated_test() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "project");
    git(&root, &["worktree", "add", "-q", "--detach", "../linked"]);
    let linked = temp.path().join("linked");
    let common = root.join(".git");
    let linked_git = linked.join(git(&linked, &["rev-parse", "--git-dir"]));
    for checkout in [&root, &linked] {
        for git_dir in [&common, &linked_git] {
            let _selector = EnvVarGuard::set("GIT_DIR", git_dir);
            assert_eq!(
                other_repository_refusal(Some(checkout)),
                None,
                "{checkout:?}, {git_dir:?}"
            );
        }
    }
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&common, &alias).unwrap();
    for git_dir in [Path::new(".git"), &alias] {
        let _selector = EnvVarGuard::set("GIT_DIR", git_dir);
        assert_eq!(other_repository_refusal(Some(&root)), None);
    }
    let object_dir = temp
        .path()
        .join(std::ffi::OsStr::from_bytes(b"objects-\xff\n"));
    std::fs::rename(common.join("objects"), &object_dir).unwrap();
    std::os::unix::fs::symlink(&object_dir, common.join("objects")).unwrap();
    let _selector = EnvVarGuard::set("GIT_OBJECT_DIRECTORY", &object_dir);
    assert_eq!(other_repository_refusal(Some(&root)), None);
}

#[test]
fn bug_2841_s5a_overlays_and_no_git_fast_path() {
    if run_path_isolated_test() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "project");
    crate::test_exec::write_executable(&temp.path().join("git"), "#!/bin/sh\n: > git-ran\n");
    {
        let _safe = EnvVarsGuard::set(&[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "safe.directory"),
            ("GIT_CONFIG_VALUE_0", root.to_str().unwrap()),
        ]);
        assert_eq!(other_repository_refusal(Some(&root)), None);
    }
    let mut env = EnvVarsGuard::set(&[("PATH", temp.path().to_str().unwrap())]);
    assert_eq!(other_repository_refusal(Some(&root)), None);
    for name in ["GIT_NAMESPACE", "GIT_ALTERNATE_OBJECT_DIRECTORIES"] {
        env.set_key(name, "");
        assert_eq!(other_repository_refusal(Some(&root)), None);
        env.set_key(name, "other");
        let why = other_repository_refusal(Some(&root)).unwrap();
        assert!(repository_refusal(&why, name), "{why}");
        env.unset_key(name);
    }
    assert!(!root.join("git-ran").exists());
}

fn advancing_origin(root: &Path) -> String {
    let origin = root.with_extension("git");
    let origin = origin.to_str().unwrap();
    git(root, &["clone", "-q", "--bare", ".", origin]);
    git(root, &["remote", "add", "origin", origin]);
    git(root, &["commit", "-qm", "next", "--allow-empty"]);
    git(root, &["push", "-q", "origin", "main"]);
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD^"]);
    git(root, &["remote", "set-head", "origin", "main"]);
    git(root, &["rev-parse", "HEAD"])
}

#[test]
fn bug_2841_s5a_callers_refuse_before_fetch_or_claim() {
    if run_path_isolated_test() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "project");
    let other = repo(temp.path(), "other");
    let advanced = advancing_origin(&root);
    advancing_origin(&other);
    let refs = || [&root, &other].map(|checkout| git(checkout, &["rev-parse", "origin/main"]));
    let before = refs();
    let entry = Entry::capture(&root);
    let change = ChangeRef {
        id: 7,
        url: String::new(),
        branch: "main".into(),
        base: "main".into(),
        title: None,
    };
    let opts = MergeOptions::squash();
    let base = || "main".into();
    let pins = |_: &Path, _: u64| Ok(Vec::new());
    let attempt = Attempt::new(Caller::Ship, &entry, &change, base(), &[], &opts, &pins);
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.metadata_error = Some("unexpected forge metadata lookup".into());
    let selector = EnvVarGuard::set("GIT_DIR", other.join(".git"));
    let landed = land(&forge, &root, &attempt, &mut crate::network_retry::NoopSink);
    let checked = recheck(&root, &change, base(), &entry.policy, &[], false, || false);
    drop(selector);
    let refuses = |why: &str| repository_refusal(why, "GIT_DIR");
    assert!(
        matches!(landed, Err(MergeError::Refused(ShipRefusal::Review, ref why)) if refuses(why)),
        "land: {landed:?}"
    );
    assert!(
        matches!(checked, Err((ShipRefusal::Review, ref why)) if refuses(why)),
        "recheck: {checked:?}"
    );
    assert_eq!(refs(), before);
    assert!(!root.join(".aida/coordination.lock").exists());
    assert_eq!(*forge.attempts.lock().unwrap(), 0);
    let selector = EnvVarGuard::set("GIT_DIR", ".git");
    assert!(!effective_review_gated(&root).unwrap());
    drop(selector);
    assert_eq!(refs(), [advanced, before[1].clone()]);
}
