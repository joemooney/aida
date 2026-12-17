use super::*;
use std::fs;
use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};

const SPEC: &str = "objects/BUG/000/BUG-1.yaml";
const SHIM_DIR: &str = "bug-2840-git-shim";
const REPLAY: &str = "*' diff --name-only --diff-filter=U '*";
const PUBLISH: &str = "*' read-tree -m -u '*|*' reset --keep '*";

fn run(repo: &Path, args: &[&str]) -> String {
    let result = git(repo, args).unwrap();
    assert!(result.success, "{args:?}: {}", result.stderr);
    result.stdout
}

fn change(repo: &Path, path: &str, content: &str) {
    fs::write(repo.join(path), content).unwrap();
    add(repo, &[path]).unwrap();
    assert!(commit(repo, content.lines().next().unwrap()).unwrap());
}

fn fixture(root: &Path, path: &str, diverge: bool) -> (PathBuf, String) {
    let (_, store) = bug_1929_main_with_store(root);
    let hub = root.join("hub.git");
    let remote = hub.to_str().unwrap();
    run(root, &["init", "--bare", remote]);
    run(&store, &["remote", "add", "origin", remote]);
    fs::create_dir_all(store.join(path).parent().unwrap()).unwrap();
    let mut spec = crate::models::Requirement::new("seed".into(), String::new());
    spec.spec_id = Some("BUG-1".into());
    spec.req_type = crate::models::RequirementType::Bug;
    change(&store, "base", "base");
    let mut edit = |title: &str| {
        spec.title = title.into();
        if title == "local" {
            spec.tags.insert("local-tag".into());
        }
        let content = if path == SPEC {
            serde_yaml::to_string(&spec).unwrap()
        } else {
            title.into()
        };
        change(&store, path, &content);
    };
    if diverge {
        edit("seed");
    }
    run(&store, &["switch", "-c", "upstream"]);
    edit("remote");
    let target = head_sha(&store).unwrap();
    run(&store, &["push", "origin", "upstream:aida-store"]);
    run(&store, &["switch", "aida-store"]);
    if diverge {
        edit("local");
    }
    (store, target)
}

fn pull(store: &Path) -> Result<StorePullOutcome> {
    pull_rebase_auto_merge(store, "origin", "aida-store")
}

fn scratch(store: &Path) -> PathBuf {
    PathBuf::from(run(store, &["rev-parse", "--absolute-git-dir"])).join("aida-pull")
}

fn child(store: &Path, pattern: &str, action: &str, inherited: bool) -> std::process::ExitStatus {
    let bin = store.parent().unwrap().join(SHIM_DIR);
    fs::create_dir(&bin).unwrap();
    let shim = bin.join("git");
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in {pattern}) {action};; esac\nexec /usr/bin/git \"$@\"\n"
    );
    fs::write(&shim, script).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let test = "git_ops::tests::bug_2840_private_rebase_tests::pull_child";
    let path =
        std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--ignored", "--exact", test])
        .current_dir(bin)
        .env("PATH", path)
        .env("BUG_2840_CHILD_STORE", store);
    if inherited {
        let git_dir = scratch(store).parent().unwrap().to_path_buf();
        cmd.env("GIT_DIR", &git_dir)
            .env("GIT_WORK_TREE", store)
            .env("GIT_INDEX_FILE", git_dir.join("index"));
    }
    cmd.status().unwrap()
}

#[test]
#[ignore = "subprocess entry point for the kill and moved-tip regressions"]
fn pull_child() {
    let bin = std::env::current_dir().unwrap();
    assert_eq!(bin.file_name().unwrap(), SHIM_DIR);
    let store = bin.with_file_name(".aida-store");
    let shim = fs::read_to_string(bin.join("git")).unwrap();
    if shim.contains(REPLAY) {
        let error = pull(&store).unwrap_err().to_string();
        assert!(error.contains("the store moved during the pull"), "{error}");
    } else {
        pull(&store).unwrap();
    }
}

#[test]
fn killed_pull() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let before = head_sha(&store).unwrap();
    let killed = child(&store, REPLAY, r#"kill -KILL "$PPID""#, false);
    assert_eq!(killed.signal(), Some(libc::SIGKILL));
    assert_eq!(current_branch(&store).unwrap(), "aida-store");
    assert_eq!(head_sha(&store).unwrap(), before);
    assert!(run(&store, &["status", "--porcelain"]).is_empty());
    ensure_store_write_safe(&store).unwrap();
    change(&store, "after", "after kill");
    assert!(
        matches!(pull(&store).unwrap(), StorePullOutcome::AutoMerged { notes } if notes.len() == 1)
    );
    assert_eq!(scratch(&store).read_dir().unwrap().count(), 0);
}

#[test]
fn refuses_moved_tip() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let moved = run(&store, &["rev-parse", "HEAD^"]);
    let action = r#"/usr/bin/git -C "$BUG_2840_CHILD_STORE" reset --keep HEAD^ || exit 1"#;
    assert!(child(&store, REPLAY, action, false).success());
    assert_eq!(head_sha(&store).unwrap(), moved);
}

#[test]
fn publication_holds_branch_and_head_locks() {
    let dir = tempfile::tempdir().unwrap();
    let (store, target) = fixture(dir.path(), "new", false);
    let action = r#"/usr/bin/git -c maintenance.auto=false -c gc.auto=0 commit --allow-empty -m racer; commit=$?
        /usr/bin/git switch upstream; switch=$?
        printf '%s %s\n' "$commit" "$switch" > ../exit-codes"#;
    let status = child(&store, PUBLISH, action, false);
    let codes = fs::read_to_string(store.with_file_name("exit-codes")).unwrap();
    let codes: Vec<_> = codes.split_whitespace().collect();
    assert_eq!(codes.len(), 2);
    assert!(!codes.contains(&"0"), "commit/switch exit codes: {codes:?}");
    assert!(status.success());
    assert_eq!(current_branch(&store).unwrap(), "aida-store");
    assert_eq!(head_sha(&store).unwrap(), target);
    let locks = Command::new("find")
        .current_dir(store.parent().unwrap())
        .args([".git", "-name", "*.lock"])
        .output()
        .unwrap();
    assert!(locks.status.success() && locks.stdout.is_empty());
}

#[test]
fn publication_keeps_unrelated_staged_content() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), "new", false);
    let action = r#"printf A > base && /usr/bin/git add base && printf B > base || exit 1"#;
    assert!(child(&store, PUBLISH, action, false).success());
    assert_eq!(run(&store, &["show", ":base"]), "A");
    assert_eq!(fs::read(store.join("base")).unwrap(), b"B");
}
#[test]
fn private_replay_ignores_inherited_git_selectors() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let status = child(&store, PUBLISH, ":", true);
    let sparse = scratch(&store).with_file_name("info/sparse-checkout");
    assert!(!sparse.exists(), "live sparse-checkout file was created");
    assert!(status.success());
    let merged = fs::read_to_string(store.join(SPEC)).unwrap();
    assert!(merged.contains("local-tag") && merged.contains("title: remote"));
    assert!(run(&store, &["status", "--porcelain"]).is_empty());
}

#[test]
fn refuses_unmergeable_rebase() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), "conflict", true);
    let file = store.join("conflict");
    let index = scratch(&store).with_file_name("index");
    let bytes = || (fs::read(&index).unwrap(), fs::read(&file).unwrap());
    let before = bytes();
    let head = head_sha(&store).unwrap();
    let error = pull(&store).unwrap_err().to_string();
    assert!(
        error.contains("rebase conflict in non-mergeable path `conflict`"),
        "{error}"
    );
    assert_eq!(head_sha(&store).unwrap(), head);
    assert_eq!(bytes(), before);
    assert_eq!(scratch(&store).read_dir().unwrap().count(), 0);
}

#[test]
fn fast_paths_preserve_untracked_obstruction() {
    let dir = tempfile::tempdir().unwrap();
    let (store, target) = fixture(dir.path(), "new", false);
    let start = head_sha(&store).unwrap();
    let file = store.join("new");
    fs::write(&file, "untracked").unwrap();
    let error = pull(&store).unwrap_err().to_string();
    assert!(error.contains("would be overwritten"), "{error}");
    assert_eq!(fs::read(&file).unwrap(), b"untracked");
    assert_eq!(head_sha(&store).unwrap(), start);
    fs::remove_file(file).unwrap();
    let sha_path = store.join(&target);
    fs::write(&sha_path, "untracked").unwrap();
    pull(&store).unwrap();
    assert_eq!(fs::read(sha_path).unwrap(), b"untracked");
    pull_rebase_fetched(&store, &start).unwrap();
    assert_eq!(head_sha(&store).unwrap(), target);
    assert!(!scratch(&store).exists());
}

#[test]
fn refuses_linked_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let root = scratch(&store);
    let sentinel = dir.path().join(".aida-store/sentinel");
    fs::create_dir(sentinel.parent().unwrap()).unwrap();
    fs::write(&sentinel, "protected").unwrap();
    fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(dir.path(), root.join("linked")).unwrap();
    let error = pull(&store).unwrap_err().to_string();
    assert_eq!(fs::read(sentinel).unwrap(), b"protected");
    assert!(error.contains("not a real directory"), "{error}");
}

#[test]
fn retires_only_private_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let root = scratch(&store);
    let other = dir.path().join("unrelated");
    for name in ["complete", "partial", "missing", "unrelated"] {
        let path = if name == "unrelated" {
            other.clone()
        } else {
            root.join(name).join(".aida-store")
        };
        let arg = path.to_str().unwrap();
        run(&store, &["worktree", "add", "--detach", arg, "HEAD"]);
        match name {
            "partial" => {
                run(
                    &store,
                    &["worktree", "lock", "--reason", "initializing", arg],
                );
                fs::remove_file(path.join(".git")).unwrap();
            }
            "missing" | "unrelated" => fs::remove_dir_all(path).unwrap(),
            _ => {}
        }
    }
    pull(&store).unwrap();
    let listed = run(&store, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains(other.to_str().unwrap()), "{listed}");
    assert!(!listed.contains(root.to_str().unwrap()), "{listed}");
    assert_eq!(root.read_dir().unwrap().count(), 0);
}
