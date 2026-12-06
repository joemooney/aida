//! Races are injected through [`Hooks`], never timed. trace:BUG-2760 | ai:claude
use super::*;
use crate::worktree_registration::{inspect_missing_registration, RegistrationClearOutcome};

fn run(dir: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = crate::test_git::git_command();
    cmd.args(["-c", "user.name=t", "-c", "user.email=t@t"]);
    cmd.arg("-C").arg(dir).args(args).output().unwrap()
}

struct Fixture(tempfile::TempDir, PathBuf, PathBuf, PathBuf);

/// A repository, its linked worktree, and that worktree's admin dir.
fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (repo, wt) = (root.join("repo"), root.join("wt"));
    assert!(run(&root, &["init", "-q", "repo"]).status.success());
    fs::write(repo.join("base"), "base").unwrap();
    for args in [
        &["add", "base"][..],
        &["commit", "-qm", "init"],
        &["worktree", "add", "-q", "--detach", "../wt"],
    ] {
        assert!(run(&repo, args).status.success());
    }
    let admin = repo.join(".git/worktrees/wt");
    Fixture(tmp, repo, wt, admin)
}

impl Fixture {
    fn stage(&self) {
        fs::write(self.2.join("new"), "new").unwrap();
        assert!(run(&self.2, &["add", "new"]).status.success());
    }
    fn journals(&self) -> usize {
        fs::read_dir(self.1.join(".git/aida-removals")).map_or(0, |d| d.count())
    }
    fn remove(&self, force: bool, hooks: Hooks) -> Result<()> {
        remove_worktree_synchronized(&self.1, &self.2, force, &hooks)
    }
    fn assert_retained(&self, result: Result<()>, why: &str) {
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains(why), "{err}");
        assert!(self.3.join("index").exists() && self.2.join("base").exists());
        assert!(run(&self.2, &["status"]).status.success());
        assert_eq!(self.journals(), 0);
    }
    fn assert_removed(&self) {
        assert!(absent(&self.3) && absent(&self.2));
        assert_eq!(self.journals(), 0);
        assert_eq!(fs::read_dir(self.0.path()).unwrap().count(), 1, "only repo");
    }
}

#[test]
fn staged_work_survives_a_checkout_that_vanishes_after_the_sample() {
    let f = fixture();
    let race = || {
        f.stage();
        fs::remove_dir_all(&f.2).unwrap();
    };
    let err = f
        .remove(
            true,
            Hooks {
                after_pin: &race,
                ..Hooks::NONE
            },
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("retained"), "{err:#}");
    let index = fs::read(f.3.join("index")).unwrap();
    assert!(
        index.windows(3).any(|w| w == b"new"),
        "the staged entry is kept"
    );
    assert!(absent(&f.3.join("index.lock")));
}

#[test]
fn a_git_add_after_the_pin_restores_the_checkout() {
    let f = fixture();
    let result = f.remove(
        true,
        Hooks {
            after_pin: &|| f.stage(),
            ..Hooks::NONE
        },
    );
    f.assert_retained(result, "index or HEAD changed");
    assert!(f.2.join("new").exists() && absent(&f.3.join("index.lock")));
}

#[test]
fn the_held_lock_refuses_git_writers_and_missing_registration_retirement() {
    let f = fixture();
    let retire = |dry| inspect_missing_registration(&f.1, &f.2, None, dry, false, || {}, || {});
    let race = |quarantine: &Path| {
        fs::write(quarantine.join("x"), "x").unwrap();
        let add = run(quarantine, &["add", "x"]);
        assert!(
            String::from_utf8_lossy(&add.stderr).contains("index.lock"),
            "{add:?}"
        );
        // The index matches HEAD, so only the lock can make retirement decline.
        assert_eq!(retire(false), RegistrationClearOutcome::Declined);
        assert!(f.3.join("index").exists());
        fs::remove_file(f.3.join("index.lock")).unwrap();
        let control = retire(true);
        assert_eq!(control, RegistrationClearOutcome::Cleared);
    };
    f.remove(
        true,
        Hooks {
            after_rename: &race,
            ..Hooks::NONE
        },
    )
    .unwrap();
    f.assert_removed();
}

#[test]
fn dirt_present_at_the_pin_needs_force() {
    let f = fixture();
    f.stage();
    fs::write(f.2.join("untracked"), "u").unwrap();
    f.assert_retained(f.remove(false, Hooks::NONE), "modified or untracked");
    f.remove(true, Hooks::NONE).unwrap();
    f.assert_removed();
    let clean = fixture();
    clean.remove(false, Hooks::NONE).unwrap();
    clean.assert_removed();
}

#[test]
fn a_foreign_lock_and_a_failed_rename_retain_the_checkout() {
    let f = fixture();
    let lock = f.3.join("index.lock");
    fs::write(&lock, "theirs").unwrap();
    f.assert_retained(f.remove(true, Hooks::NONE), "never stolen");
    assert_eq!(fs::read(&lock).unwrap(), b"theirs");
    fs::remove_file(&lock).unwrap();
    let busy = |_: &Path, _: &Path| Err(std::io::Error::other("injected EXDEV"));
    let result = f.remove(
        true,
        Hooks {
            rename: &busy,
            ..Hooks::NONE
        },
    );
    f.assert_retained(result, "injected EXDEV");
    assert!(absent(&lock));
}

#[test]
fn a_recreated_path_strands_the_checkout_and_names_both_paths() {
    let f = fixture();
    f.stage();
    let recreate = || {
        fs::create_dir(&f.2)?;
        Ok(fs::write(f.2.join("theirs"), "t")?)
    };
    let err = f
        .remove(
            true,
            Hooks {
                before_commit: &recreate,
                ..Hooks::NONE
            },
        )
        .unwrap_err();
    let err = format!("{err:#}");
    let mut dirs = fs::read_dir(f.1.parent().unwrap()).unwrap();
    let kept = dirs.find_map(|e| {
        let path = e.unwrap().path();
        path.to_string_lossy().contains("removing").then_some(path)
    });
    let kept = kept.unwrap();
    for path in [&f.2, &kept] {
        assert!(err.contains(path.to_str().unwrap()), "{err}");
    }
    assert!(kept.join("new").exists() && f.2.join("theirs").exists());
    assert!(f.3.join("index").exists());
    assert_eq!(f.journals(), 1, "recovery can still find it");
}

#[test]
fn locked_split_submodule_and_foreign_registrations_are_refused() {
    let f = fixture();
    for (marker, why, force) in [
        ("locked", "it is locked", true),
        ("sharedindex.0", "index is split", true),
        ("modules", "submodules", false),
    ] {
        fs::create_dir_all(f.3.join(marker).join("x")).unwrap();
        f.assert_retained(f.remove(force, Hooks::NONE), why);
        fs::remove_dir_all(f.3.join(marker)).unwrap();
    }
    let gitlink = format!("160000,{},sub", "1".repeat(40));
    let add = ["update-index", "--add", "--cacheinfo", &gitlink];
    assert!(run(&f.2, &add).status.success());
    f.assert_retained(f.remove(false, Hooks::NONE), "submodules");
    let other = fixture();
    let foreign = remove_worktree_synchronized(&other.1, &f.2, true, &Hooks::NONE);
    f.assert_retained(foreign, "another repository");
    // A caller may name the worktree itself as the repository.
    remove_worktree_synchronized(&f.2, &f.2, true, &Hooks::NONE).unwrap();
    f.assert_removed();
}
