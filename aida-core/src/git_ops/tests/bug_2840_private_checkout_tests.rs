use super::*;
use crate::{exec_context::Environment, test_env::EnvVarGuard};

#[test]
fn bug_2840_private_checkout() {
    let name = std::thread::current().name().unwrap().to_owned();
    if Environment::capture().get("AIDA_TEST_PRIVATE_CHECKOUT") != Some(name.as_ref()) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env("AIDA_TEST_PRIVATE_CHECKOUT", name)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (main, store) = bug_1929_main_with_store(dir.path());
    run_git(&store, &["reset", "--hard", &head_sha(&main).unwrap()]);
    let gitdir = PathBuf::from(run_git(&store, &["rev-parse", "--absolute-git-dir"]));
    let private = gitdir.join("aida-pull/trial/checkout");
    let path = private.to_str().unwrap();
    run_git(&store, &["worktree", "add", "--detach", path]);
    for root in [&store, &private] {
        let marker = root.join("fake-git-ran");
        let fake = root.join("git");
        bug_1929_marker_hook(&fake, &marker, "fake");
        let script = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display());
        std::fs::write(fake, script).unwrap();
        let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
        assert!(git(&private, &["status"]).unwrap().success);
        assert!(!marker.exists(), "{} used as PATH", root.display());
    }
    let hooks = resolve_store_hooks_dir(&store).unwrap().unwrap();
    let snapshot = || {
        ["rev-parse HEAD", "ls-files --stage", "status --porcelain"]
            .map(|args| run_git(&store, &args.split_whitespace().collect::<Vec<_>>()))
    };
    let before = snapshot();
    let relative = Path::new("..").join(gitdir.strip_prefix(&main).unwrap());
    let env = EnvVarGuard::set("GIT_DIR", relative);
    let config = git(&private, &["config", "core.hooksPath"]).unwrap();
    assert_eq!(config.stdout.trim(), hooks.to_str().unwrap());
    let args = ["commit", "--allow-empty", "-m", "chore: replay"];
    let commit = git(&private, &[NO_AUTO_MAINTENANCE.as_slice(), &args].concat()).unwrap();
    assert!(
        commit.success && commit.stderr.contains("Commit message format valid"),
        "{commit:?}"
    );
    drop(env);
    assert_ne!(head_sha(&private).unwrap(), before[0]);
    assert_eq!(snapshot(), before);
    let backlink = gitdir.join("gitdir");
    std::fs::write(&backlink, main.join(".git").as_os_str().as_encoded_bytes()).unwrap();
    for missing in [false, true] {
        if missing {
            std::fs::remove_file(&backlink).unwrap();
        }
        let out = git(&private, &["--version"]).unwrap();
        assert!(!out.success && out.stderr.contains("gitdir"), "{out:?}");
    }
}

fn assert_independent_store(gitdir: &Path, repository: &str) {
    let repository = gitdir.join("aida-pull").join(repository);
    let checkout = gitdir.join("aida-pull/trial/checkout");
    std::fs::create_dir_all(checkout.join("objects")).unwrap();
    run_git(&repository, &["init"]);
    std::fs::write(checkout.join("metadata.yaml"), "{}").unwrap();
    let seat = crate::seat_clone_detect::seat_clone_root(&checkout);
    let expected = build_host_git_command(&checkout, &checkout, true, seat, None);
    let expected = format!("{expected:?}");
    let actual = host_git_command(&checkout);
    assert!(expected.contains("core.hooksPath="));
    assert_eq!(format!("{actual:?}"), expected);
}

#[test]
fn bug_2840_independent_repositories() {
    let dir = tempfile::tempdir().unwrap();
    let (main, store) = bug_1929_main_with_store(dir.path());
    assert_independent_store(&main.join(".git"), "trial/checkout");
    let gitdir = run_git(&store, &["rev-parse", "--absolute-git-dir"]);
    // First with the checkout as a plain subfolder of a repository above it.
    assert_independent_store(Path::new(&gitdir), "trial");
    assert_independent_store(Path::new(&gitdir), "trial/checkout");
    // The text names a private checkout, the filesystem opens another store.
    let trial = Path::new(&gitdir).join("aida-pull/linked");
    let private = trial.join(".aida-store");
    let path = private.to_str().unwrap();
    run_git(&main, &["worktree", "add", "--detach", path]);
    let (main, other) = bug_1929_main_with_store(&dir.path().join("other"));
    std::os::unix::fs::symlink(main.join(".git"), trial.join("link")).unwrap();
    let cwd = trial.join("link/../.aida-store");
    let used = git(&cwd, &["config", "core.hooksPath"]).unwrap().stdout;
    let hooks = resolve_store_hooks_dir(&other).unwrap().unwrap();
    assert_eq!(used.trim(), hooks.to_str().unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn bug_2840_native_pointer_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let (main, store) = bug_1929_main_with_store(dir.path());
    let gitdir = run_git(&store, &["rev-parse", "--absolute-git-dir"]);
    let private = Path::new(&gitdir).join("aida-pull/trial/checkout");
    let path = private.to_str().unwrap();
    run_git(&main, &["worktree", "add", "--detach", path]);
    let parent = dir.path().join(std::ffi::OsStr::from_bytes(b"native-\xff"));
    std::fs::create_dir(&parent).unwrap();
    let moved = parent.join(".aida-store");
    let mut command = crate::test_git::git_command();
    command.current_dir(main).args(["worktree", "move"]);
    let output = command.arg(store).arg(moved).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    for arg in ["--version", "status"] {
        let output = git(&private, &[arg]).unwrap();
        assert!(output.success, "{output:?}");
    }
}
