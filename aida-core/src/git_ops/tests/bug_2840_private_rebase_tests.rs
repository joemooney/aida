use super::*;
use fs2::FileExt;
use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
use std::{fs, sync::Arc, time::Instant};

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
    child_command(store, pattern, action, inherited)
        .status()
        .unwrap()
}

fn child_command(store: &Path, pattern: &str, action: &str, inherited: bool) -> Command {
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
    cmd
}

#[test]
#[ignore = "subprocess entry point for the kill and moved-tip regressions"]
fn pull_child() {
    let bin = std::env::current_dir().unwrap();
    assert_eq!(bin.file_name().unwrap(), SHIM_DIR);
    let shim = fs::read_to_string(bin.join("git")).unwrap();
    let env = crate::exec_context::Environment::capture();
    let store = PathBuf::from(env.get("BUG_2840_CHILD_STORE").unwrap());
    let _path = env.get("BUG_2840_PATH_TEST").map(|path| {
        // Warm the live file lookup under the normal PATH. This keeps the
        // pre-existing unscoped .gitmodules probe out of this replay test.
        crate::host_git_cache::ALWAYS_SETTLED.set(true);
        gitmodules_submodule_names(&store).unwrap();
        gitmodules_submodule_names(&fs::canonicalize(&store).unwrap()).unwrap();
        crate::test_env::EnvVarGuard::set("PATH", path)
    });
    // trace:BUG-2840 | ai:claude
    if let Some(rejected) = env.get("BUG_2840_ROLLBACK") {
        rollback_commit_if_head_matches(&store, rejected.to_str().unwrap()).unwrap();
    } else if shim.contains(REPLAY) {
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
    let root = scratch(&store);
    let entry = root.read_dir().unwrap().next().unwrap().unwrap().path();
    wait_for_lock(&entry.join("lock"));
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
    let orig = run(&store, &["rev-parse", "HEAD^^"]);
    run(&store, &["update-ref", "ORIG_HEAD", &orig]);
    let action = r#"/usr/bin/git -C "$BUG_2840_CHILD_STORE" update-ref HEAD HEAD^ || exit 1"#;
    assert!(child(&store, REPLAY, action, false).success());
    assert_eq!(head_sha(&store).unwrap(), moved);
    assert_eq!(run(&store, &["rev-parse", "ORIG_HEAD"]), orig);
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
    let root = scratch(&store);
    let outside = dir.path().join("outside");
    fs::rename(&root, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &root).unwrap();
    let list = || run(&store, &["worktree", "list", "--porcelain"]);
    let listed = list();
    let error = pull(&store).unwrap_err().to_string();
    assert!(error.contains("is not a real directory"), "{error}");
    assert_eq!(head_sha(&store).unwrap(), head);
    assert_eq!(bytes(), before);
    assert_eq!(list(), listed);
    assert_eq!(outside.read_dir().unwrap().count(), 0);

    let ordinary = ordinary_checkout(&store);
    assert!(pull(&ordinary)
        .unwrap_err()
        .to_string()
        .contains("non-mergeable path"));
    assert!(
        !rebase_in_progress(&ordinary),
        "ordinary rebase was left in progress"
    );
    assert_eq!(head_sha(&ordinary).unwrap(), head);
    assert!(!scratch(&ordinary).exists());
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
fn leaves_unowned_entries() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let root = scratch(&store);
    let sentinel = dir.path().join(".aida-store/sentinel");
    fs::create_dir(sentinel.parent().unwrap()).unwrap();
    fs::write(&sentinel, "protected").unwrap();
    fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(dir.path(), root.join("linked")).unwrap();
    let marked = root.join(uuid());
    let entries = [root.join("manual"), root.join(uuid()), marked.clone()];
    let files = entries.map(|entry| entry.join(".aida-store/file"));
    for file in &files {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "protected").unwrap();
    }
    fs::write(marked.join("lock"), "").unwrap();
    fs::write(marked.join("extra"), "protected").unwrap();
    pull(&store).unwrap();
    assert!(root.join("linked").is_symlink());
    for file in files.into_iter().chain([sentinel, marked.join("extra")]) {
        assert_eq!(fs::read(file).unwrap(), b"protected");
    }
}

#[test]
fn retires_only_private_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let root = scratch(&store);
    let other = dir.path().join("unrelated");
    let mut held = None;
    for name in ["complete", "partial", "missing", "unrelated"] {
        let path = if name == "unrelated" {
            other.clone()
        } else {
            let entry = root.join(uuid());
            fs::create_dir_all(&entry).unwrap();
            fs::write(entry.join("lock"), "").unwrap();
            entry.join(".aida-store")
        };
        let arg = path.to_str().unwrap();
        run(&store, &["worktree", "add", "--detach", arg, "HEAD"]);
        match name {
            "complete" => held = Some(path),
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
    let path = held.unwrap();
    let lock_path = path.with_file_name("lock");
    let lock = Arc::new(fs::File::open(&lock_path).unwrap());
    FileExt::try_lock_exclusive(&*lock).unwrap();
    let sleep = |cwd: &Path| {
        let mut cmd = Command::new("sleep");
        protect_private_checkout_probe(cmd.current_dir(cwd).arg("60"));
        cmd.spawn()
    };
    let (mut inside, mut outside) =
        with_private_checkout(&store, &path, &lock, || Ok((sleep(&path)?, sleep(&store)?)))
            .unwrap();
    drop(lock);
    let before = head_sha(&store).unwrap();
    let admin = fs::read(path.join(".git")).unwrap();
    let result = pull(&store);
    let kept = fs::read(path.join(".git"));
    let listed = run(&store, &["worktree", "list", "--porcelain"]);
    inside.kill().unwrap();
    inside.wait().unwrap();
    wait_for_lock(&lock_path);
    outside.kill().unwrap();
    outside.wait().unwrap();
    result.unwrap();
    assert_eq!(kept.unwrap(), admin);
    assert!(listed.contains(path.to_str().unwrap()));
    run(&store, &["reset", "--hard", &before]);
    pull(&store).unwrap();
    let listed = run(&store, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains(other.to_str().unwrap()), "{listed}");
    assert!(!listed.contains(root.to_str().unwrap()), "{listed}");
    assert_eq!(root.read_dir().unwrap().count(), 0);
}

#[test]
fn scoped_commands_are_local_and_reset_on_every_exit() {
    let dir = tempfile::tempdir().unwrap();
    let (live, _) = fixture(dir.path(), "new", false);
    let (_, other) = bug_1929_main_with_store(&dir.path().join("other"));
    let checkout = dir.path().join("linked/.aida-store");
    let lock = Arc::new(tempfile::tempfile().unwrap());
    let arg = checkout.to_str().unwrap();
    run(&live, &["worktree", "add", "--detach", arg]);
    let command = |path: &Path| format!("{:?}", host_git_command(path));
    let ordinary = command(&checkout);
    let independent = command(&other);
    with_private_checkout(&live, &checkout, &lock, || {
        let protected = command(&checkout);
        assert_ne!(protected, ordinary);
        assert_eq!(command(&other), independent);
        assert!(with_private_checkout(&other, &checkout, &lock, || Ok(())).is_err());
        assert_eq!(command(&checkout), protected);
        Ok(())
    })
    .unwrap();
    assert_eq!(command(&checkout), ordinary);
    let error = || anyhow::bail!("error");
    assert!(with_private_checkout::<()>(&live, &checkout, &lock, error).is_err());
    assert_eq!(command(&checkout), ordinary);
    let panic = || with_private_checkout::<()>(&live, &checkout, &lock, || panic!("scope panic"));
    assert!(std::panic::catch_unwind(panic).is_err());
    assert_eq!(command(&checkout), ordinary);
}

#[test]
fn replay_through_symlink_filters_path_and_runs_shipped_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let ordinary = ordinary_checkout(&store);
    run(&ordinary, &["config", "rebase.updateRefs", "true"]);
    run(&ordinary, &["branch", "replayed"]);
    let before = head_sha(&ordinary).unwrap();
    pull(&ordinary).unwrap();
    let after = run(&ordinary, &["rev-parse", "replayed"]);
    assert_ne!(after, before);
    assert_eq!(after, head_sha(&ordinary).unwrap());
    let before = head_sha(&store).unwrap();
    run(&store, &["update-ref", "ORIG_HEAD", "HEAD^"]);
    assert!(!scratch(&ordinary).exists());
    let parent = store.parent().unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(parent, &alias).unwrap();
    let common = crate::store_hooks::git_common_dir(&store).unwrap();
    let marker = common.join("aida-precommit-sentinel");
    fs::write(&marker, "seed").unwrap();
    fs::write(store.join(".gitmodules"), "").unwrap();
    let path = format!("{}:/usr/bin:/bin", store.display());
    let shim = store.join("git");
    let script = "#!/bin/sh\ntouch \"$BUG_2840_CHILD_STORE/../ran\"\nexec /usr/bin/git \"$@\"\n";
    fs::write(&shim, script).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let scratch = scratch(&store);
    let git_dir = scratch.parent().unwrap().strip_prefix(parent).unwrap();
    let status = child_command(&alias.join(".aida-store"), PUBLISH, ":", false)
        .env("GIT_DIR", Path::new("..").join(git_dir))
        .env("BUG_2840_PATH_TEST", path)
        .status()
        .unwrap();
    let ran = store.with_file_name("ran");
    assert!(!ran.exists(), "live store git was executed");
    assert!(status.success());
    assert!(!marker.exists(), "post-commit left its sentinel");
    assert_eq!(run(&store, &["rev-parse", "ORIG_HEAD"]), before);
}

fn ordinary_checkout(store: &Path) -> PathBuf {
    let repo = store.with_file_name("ordinary");
    let arg = repo.to_str().unwrap();
    run(store, &["worktree", "add", "-b", "ordinary", arg]);
    repo
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn wait_for_lock(path: &Path) {
    let file = fs::File::open(path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while FileExt::try_lock_exclusive(&file).is_err() {
        assert!(Instant::now() < deadline, "lock remained held: {path:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn preserves_live_gitdir_committer() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let author = run(&store, &["log", "-1", "--format=%an <%ae>"]);
    run(&store, &["config", "--local", "--remove-section", "user"]);
    let global = dir.path().join("global");
    let root = scratch(&store);
    let gitdir = root.parent().unwrap().display();
    let include = format!("[includeIf \"gitdir:{gitdir}\"]\npath=identity\n");
    fs::write(&global, include).unwrap();
    let user = "[user]\nname=Live\nemail=live@example.com\n";
    fs::write(dir.path().join("identity"), user).unwrap();
    let mut cmd = child_command(&store, PUBLISH, ":", false);
    cmd.env("GIT_CONFIG_GLOBAL", global)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for key in ["GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL", "EMAIL"] {
        cmd.env_remove(key);
    }
    assert!(cmd.status().unwrap().success());
    assert_eq!(
        run(&store, &["log", "-1", "--format=%an <%ae>%n%cn <%ce>"]),
        format!("{author}\nLive <live@example.com>")
    );
}

#[test]
fn pulls_linked_override_with_non_utf8_gitdir() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let (store, target) = fixture(dir.path(), SPEC, true);
    let linked = dir.path().join(std::ffi::OsStr::from_bytes(b"st\xff"));
    run(&store, &["switch", "--detach"]);
    let mut add = host_git_command(&store);
    add.args(["worktree", "add"]).arg(&linked).arg("aida-store");
    assert!(add.status().unwrap().success());
    fs::write(linked.join("metadata.yaml"), "").unwrap();
    assert!(linked.join("objects").is_dir());
    pull_rebase_fetched(&linked, &target).unwrap();
    assert!(is_ancestor(&linked, &target, &head_sha(&linked).unwrap()).unwrap());
}

fn try_store_lock(store: &Path) -> bool {
    let file = fs::File::open(crate::db::store_write_lock_path(store)).unwrap();
    FileExt::try_lock_exclusive(&file).is_ok()
}

// trace:BUG-2840 | ai:claude
#[test]
fn killed_publication_keeps_store_locked_until_git_exits() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let release = store.with_file_name("release");
    let action = r#"kill -KILL "$PPID"; i=0
        while [ ! -e ../release ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done"#;
    let killed = child(&store, "*' read-tree -m -u '*", action, false);
    assert_eq!(killed.signal(), Some(libc::SIGKILL));
    assert!(
        !try_store_lock(&store),
        "a writer got the lock during read-tree"
    );
    fs::write(release, "").unwrap();
    wait_for_lock(&crate::db::store_write_lock_path(&store));
}

// trace:BUG-2840 | ai:claude
#[test]
fn retires_scratch_without_worktree_list_z() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    let action = r#"printf '%s\n' "$*" >> ../list-calls
        case " $* " in *' -z '*) exit 1;; esac"#;
    assert!(child(&store, "*' worktree list '*", action, false).success());
    let calls = fs::read_to_string(store.with_file_name("list-calls")).unwrap();
    assert!(calls.contains("worktree list --porcelain"), "{calls}");
    assert_eq!(scratch(&store).read_dir().unwrap().count(), 0);
    let listed = run(&store, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("aida-pull"), "{listed}");
}

// trace:BUG-2840 | ai:claude
#[test]
fn cleanup_skips_symlink_and_fifo_locks() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), "new", false);
    let root = scratch(&store);
    let entry = |kind: &str| {
        let entry = root.join(uuid());
        fs::create_dir_all(entry.join(".aida-store")).unwrap();
        let lock = entry.join("lock");
        match kind {
            "symlink" => std::os::unix::fs::symlink(dir.path().join("target"), &lock).unwrap(),
            "fifo" => assert!(Command::new("mkfifo")
                .arg(&lock)
                .status()
                .unwrap()
                .success()),
            _ => fs::write(&lock, "").unwrap(),
        }
        entry
    };
    fs::write(dir.path().join("target"), "").unwrap();
    for kind in ["symlink", "fifo"] {
        let entry = entry(kind);
        private_rebase::cleanup(&store, &entry, Duration::ZERO).unwrap();
        assert!(
            entry.join(".aida-store").is_dir(),
            "{kind} lock entry was removed"
        );
    }
    let released = entry("file");
    private_rebase::cleanup(&store, &released, Duration::ZERO).unwrap();
    assert!(!released.exists());
}

// trace:BUG-2840 | ai:claude
#[test]
fn publication_git_is_hardened_and_lock_is_free_after_pull() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), SPEC, true);
    assert!(private_rebase::publication_git(&store).is_err());
    let hooks = resolve_store_hooks_dir(&store).unwrap().unwrap();
    crate::db::with_store_write_lock(&store, || {
        let cmd = private_rebase::publication_git(&store)?;
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.contains(&"core.fsmonitor=false"), "{args:?}");
        let pin = format!("core.hooksPath={}", hooks.display());
        assert!(args.contains(&pin.as_str()), "{args:?}");
        Ok(())
    })
    .unwrap();
    pull(&store).unwrap();
    assert!(try_store_lock(&store), "the lock outlived the pull");
    crate::db::with_store_write_lock_bounded(&store, || Ok(())).unwrap();
}

// trace:BUG-2840 | ai:claude
#[test]
fn publication_drains_large_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let (store, target) = fixture(dir.path(), SPEC, true);
    let action = "head -c 200000 /dev/zero >&2";
    let mut pull = child_command(
        &store,
        "*' update-ref -m aida pull --stdin '*",
        action,
        false,
    )
    .spawn()
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while pull.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let Some(status) = pull.try_wait().unwrap() else {
        let _ = pull.kill();
        let _ = pull.wait();
        panic!("pull did not finish in 60s: update-ref stderr was not drained");
    };
    assert!(status.success());
    assert_eq!(run(&store, &["rev-parse", "HEAD^"]), target);
}

// trace:BUG-2840 | ai:claude
const UNMERGED: &str = "*' ls-files --unmerged '*";

fn peer_commit(store: &Path, file: &str, text: &str) {
    fs::write(store.join(file), text).unwrap();
    run(store, &["add", file]);
    let peer = ["-c", "user.name=Peer", "-c", "user.email=peer@example.com"];
    run(store, &[&peer[..], &["commit", "-m", text]].concat());
}

fn log(repo: &Path) -> String {
    run(repo, &["log", "--format=%T %an <%ae> %aI %s"])
}

/// The rejected commit writes `e`; two peer commits by another author follow.
fn rejected(root: &Path, conflict: bool) -> (PathBuf, String) {
    let (store, _) = fixture(root, "new", false);
    change(&store, "e", "rejected");
    let rejected = head_sha(&store).unwrap();
    for text in ["peer 1", "peer 2"] {
        peer_commit(&store, if conflict { "e" } else { "p" }, text);
    }
    (store, rejected)
}

fn live_state(store: &Path) -> Vec<String> {
    assert!(!rebase_in_progress(store), "open rebase in the live store");
    let mut state: Vec<_> = [
        &["rev-parse", "HEAD"][..],
        &["symbolic-ref", "HEAD"],
        &["ls-files", "--stage"],
        &["status", "--porcelain"],
    ]
    .iter()
    .map(|args| run(store, args))
    .collect();
    state.push(fs::read_to_string(store.join("e")).unwrap());
    state
}

// trace:BUG-2840 | ai:claude
#[test]
fn pull_equals_a_plain_rebase_and_runs_the_store_hooks() {
    // No conflict on purpose: an auto-merge writes a history entry with a
    // random id and the present time, so its tree never equals a second run.
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = fixture(dir.path(), "new", false);
    change(&store, "local", "local 1");
    peer_commit(&store, "local", "local 2");
    let ordinary = ordinary_checkout(&store);
    run(&ordinary, &["rebase", "upstream"]);
    let trace = dir.path().join("trace.json");
    let mut pull = child_command(&store, PUBLISH, ":", false);
    pull.env("GIT_TRACE2_EVENT", &trace);
    assert!(pull.status().unwrap().success());
    assert_eq!(log(&store), log(&ordinary));
    let hooks: Vec<String> = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["child_class"] == "hook")
        .filter(|event| event["argv"].to_string().contains("/aida-store-hooks-"))
        .map(|event| event["hook_name"].as_str().unwrap().to_owned())
        .collect();
    let commit = ["prepare-commit-msg", "post-commit"];
    assert_eq!(hooks, [commit, commit].concat());
}

// trace:BUG-2840 | ai:claude
#[test]
fn failed_rollback_leaves_the_live_store_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let (store, rejected) = rejected(dir.path(), false);
    run(&store, &["config", "commit.gpgSign", "true"]);
    run(&store, &["config", "gpg.program", "/bin/false"]);
    refuses(&store, &rejected, "failed without conflict");
    run(&store, &["config", "--unset", "commit.gpgSign"]);
    fs::write(store.join("p"), "staged").unwrap();
    run(&store, &["add", "p"]);
    refuses(&store, &rejected, "uncommitted changes");
}

// trace:BUG-2840 | ai:claude
#[test]
fn rollback_keeps_a_live_only_unsigned_setting() {
    let dir = tempfile::tempdir().unwrap();
    let (store, rejected) = rejected(dir.path(), false);
    live_include(&store, "gitdir", "[commit]\ngpgSign=false\n");
    let sign = ["config", "--type=bool", "--get", "commit.gpgSign"];
    assert_eq!(run(&store, &sign).trim(), "false");
    assert_eq!(run(&ordinary_checkout(&store), &sign).trim(), "true");
    assert!(!rollback_commit_if_head_matches(&store, &rejected).unwrap());
    let log = log(&store);
    assert!(!log.contains("rejected"), "{log}");
    assert!(log.contains("peer 1") && log.contains("peer 2"), "{log}");
    assert!(run(&store, &["status", "--porcelain"]).is_empty());
}

fn refuses(store: &Path, rejected: &str, text: &str) {
    let before = live_state(store);
    let error = rollback_commit_if_head_matches(store, rejected).unwrap_err();
    assert!(format!("{error:#}").contains(text), "{error:#}");
    assert_eq!(live_state(store), before);
}

// trace:BUG-2840 | ai:claude
#[test]
fn killed_rollback_leaves_the_live_store_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let (store, rejected) = rejected(dir.path(), true);
    let before = live_state(&store);
    let mut rollback = child_command(&store, UNMERGED, r#"kill -KILL "$PPID""#, false);
    rollback.env("BUG_2840_ROLLBACK", &rejected);
    let killed = rollback.status().unwrap();
    assert_eq!(killed.signal(), Some(libc::SIGKILL));
    assert_eq!(live_state(&store), before);
    let root = scratch(&store);
    let entry = root.read_dir().unwrap().next().unwrap().unwrap().path();
    wait_for_lock(&entry.join("lock"));
    let reflog = run(&store, &["reflog"]);
    assert!(!rollback_commit_if_head_matches(&store, &rejected).unwrap());
    assert_eq!(live_state(&store), before);
    assert_eq!(run(&store, &["reflog"]), reflog, "retried in place");
    assert_eq!(scratch(&store).read_dir().unwrap().count(), 0);
    change(&store, "after", "after kill");
}

// trace:BUG-2840 | ai:claude
#[test]
fn rollback_drops_only_its_own_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (store, rejected) = rejected(dir.path(), false);
    let ordinary = ordinary_checkout(&store);
    let onto = format!("{rejected}~1");
    run(&ordinary, &["rebase", "--onto", &onto, &rejected]);
    run(&store, &["branch", "peer", "HEAD~1"]);
    run(&store, &["config", "rebase.updateRefs", "true"]);
    let peer = run(&store, &["rev-parse", "peer"]);
    assert!(!rollback_commit_if_head_matches(&store, &rejected).unwrap());
    assert_eq!(log(&store), log(&ordinary));
    assert_eq!(run(&store, &["rev-parse", "peer"]), peer);
    assert!(run(&store, &["status", "--porcelain"]).is_empty());
    assert_eq!(scratch(&store).read_dir().unwrap().count(), 0);
}

/// Signing fails by default; `body` is included only for the live store.
fn live_include(store: &Path, kind: &str, body: &str) {
    run(store, &["config", "commit.gpgSign", "true"]);
    run(store, &["config", "gpg.program", "/bin/false"]);
    let on = match kind {
        "gitdir" => run(store, &["rev-parse", "--absolute-git-dir"]),
        _ => run(store, &["branch", "--show-current"]),
    };
    include(store, &format!("includeIf.{kind}:{on}"), body);
}

/// `section` (`include` or `includeIf.<condition>`) includes `body`.
fn include(store: &Path, section: &str, body: impl AsRef<[u8]>) {
    let file = store.with_file_name(format!("include-{}", uuid()));
    fs::write(&file, body).unwrap();
    let key = format!("{section}.path");
    run(store, &["config", "--add", &key, file.to_str().unwrap()]);
}

const SIGNER: &str = "#!/bin/sh\n[ \"$3\" = live-key ] || exit 1\ncat > /dev/null\n\
printf '\\n[GNUPG:] SIG_CREATED \\n' >&2\n\
printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nx\\n-----END PGP SIGNATURE-----\\n'\n";

// trace:BUG-2840 | ai:claude
#[test]
fn rollback_signs_with_a_live_only_key() {
    let dir = tempfile::tempdir().unwrap();
    let (store, rejected) = rejected(dir.path(), false);
    run(&store, &["switch", "-c", "side", "HEAD~1"]);
    peer_commit(&store, "q", "side");
    run(&store, &["switch", "aida-store"]);
    run(&store, &["merge", "--no-ff", "-m", "merged", "side"]);
    let signer = dir.path().join("signer");
    fs::write(&signer, SIGNER).unwrap();
    fs::set_permissions(&signer, fs::Permissions::from_mode(0o755)).unwrap();
    let signer = signer.display();
    let key = format!("[user]\nsigningKey=live-key\n[gpg]\nprogram={signer}\n");
    live_include(&store, "gitdir", &key);
    live_include(&store, "onbranch", "[rebase]\nrebaseMerges=true\n");
    let get = ["config", "--get", "user.signingKey"];
    assert_eq!(run(&store, &get), "live-key");
    assert!(!git(&ordinary_checkout(&store), &get).unwrap().success);
    assert!(!rollback_commit_if_head_matches(&store, &rejected).unwrap());
    let log = log(&store);
    assert!(!log.contains("rejected"), "{log}");
    for text in ["peer 1", "peer 2"] {
        let peer = run(&store, &["log", "-1", "--format=%H", "--grep", text]);
        assert!(run(&store, &["cat-file", "commit", &peer]).contains("\ngpgsig "));
    }
    let merge = run(&store, &["log", "-1", "--format=%P", "--grep", "merged"]);
    assert_eq!(merge.split(' ').count(), 2, "{log}");
    assert!(run(&store, &["status", "--porcelain"]).is_empty());
}

/// Each store differs from a private checkout, so it keeps main's result.
// trace:BUG-2840 | ai:claude
#[test]
fn rollback_stays_in_place_where_git_settings_differ() {
    use std::os::unix::ffi::OsStrExt;
    for case in ["scratch", "backend", "signer"] {
        let dir = tempfile::tempdir().unwrap();
        let (store, rejected) = rejected(dir.path(), false);
        if case == "backend" {
            // Main's live merge backend keeps an intentionally empty peer commit.
            run(&store, &["commit", "--allow-empty", "-m", "empty peer"]);
            run(&store, &["config", "rebase.backend", "apply"]);
            include(
                &store,
                "includeIf.onbranch:aida-store",
                "[rebase]\nbackend=merge\n",
            );
        } else if case == "scratch" {
            let body = "[commit]\ngpgSign=true\n[gpg]\nprogram=/bin/false\n";
            include(&store, "includeIf.gitdir:**/worktrees/?aida-store?*", body);
            let other = store.with_file_name("x").join(".aida-store");
            run(
                &store,
                &["worktree", "add", "--detach", other.to_str().unwrap()],
            );
            let list = ["config", "-z", "--list"];
            assert_ne!(run(&store, &list), run(&other, &list));
        } else {
            // Relative to the live store, with a byte that is not UTF-8.
            let signer = store.with_file_name(std::ffi::OsStr::from_bytes(b"signer\xff"));
            fs::write(&signer, SIGNER).unwrap();
            fs::set_permissions(&signer, fs::Permissions::from_mode(0o755)).unwrap();
            let body =
                b"[commit]\ngpgSign\n[user]\nsigningKey=live-key\n[gpg]\nprogram=../signer\xff\n";
            include(&store, "include", body);
        }
        assert!(!rollback_commit_if_head_matches(&store, &rejected).expect(case));
        let log = log(&store);
        assert!(!log.contains("rejected") && log.contains("peer 2"), "{log}");
        assert_eq!(log.contains("empty peer"), case == "backend", "{log}");
        for text in ["peer 1", "peer 2"] {
            let peer = run(&store, &["log", "-1", "--format=%H", "--grep", text]);
            let signed = run(&store, &["cat-file", "commit", &peer]).contains("\ngpgsig ");
            assert_eq!(signed, case == "signer", "{case}");
        }
        assert!(run(&store, &["status", "--porcelain"]).is_empty());
    }
}
