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
