use super::*;
use std::fs;
use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};

const SPEC: &str = "objects/BUG/000/BUG-1.yaml";
const SHIM_DIR: &str = "bug-2840-git-shim";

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

fn child(store: &Path, action: &str) -> std::process::ExitStatus {
    let bin = store.parent().unwrap().join(SHIM_DIR);
    fs::create_dir(&bin).unwrap();
    let shim = bin.join("git");
    fs::write(&shim, format!("#!/bin/sh\ncase \" $* \" in *' diff --name-only --diff-filter=U '*) {action};; esac\nexec /usr/bin/git \"$@\"\n")).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let test = "git_ops::tests::bug_2840_private_rebase_tests::pull_child";
    let path =
        std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", test])
        .current_dir(bin)
        .env("PATH", path)
        .env("BUG_2840_CHILD_STORE", store)
        .status()
        .unwrap()
}

#[test]
#[ignore = "subprocess entry point for the kill and moved-tip regressions"]
fn pull_child() {
    let bin = std::env::current_dir().unwrap();
    assert_eq!(bin.file_name().unwrap(), SHIM_DIR);
    let store = bin.with_file_name(".aida-store");
    let error = pull(&store).unwrap_err().to_string();
    assert!(error.contains("the store moved during the pull"), "{error}");
}

#[test]
fn killed_pull() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let before = head_sha(&store).unwrap();
    let killed = child(&store, r#"kill -KILL "$PPID""#);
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
    assert!(child(&store, action).success());
    assert_eq!(head_sha(&store).unwrap(), moved);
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
    pull(&store).unwrap();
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
