// trace:TASK-3784 | ai:codex
pub(crate) use aida_testkit::test_git::*;

pub(crate) mod submodule {
    use std::path::Path;

    pub(crate) const IGNORE_SETTINGS: [&str; 2] = ["config", "gitmodules"];

    pub(crate) fn git(repo: &Path, args: &[&str]) -> String {
        let out = crate::test_git::git_command()
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    pub(crate) fn repo() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        super::commit_fixture(temp.path());
        git(temp.path(), &["config", "user.name", "Fixture"]);
        git(
            temp.path(),
            &["config", "user.email", "fixture@example.test"],
        );
        temp
    }

    pub(crate) fn stage(repo: &Path, path: &str, target: &str) {
        let target = git(repo, &["rev-parse", target]);
        git(
            repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{target},{path}"),
            ],
        );
    }

    pub(crate) fn commit(repo: &Path, subject: &str) -> String {
        git(repo, &["commit", "-qm", subject]);
        git(repo, &["rev-parse", "HEAD"])
    }

    pub(crate) fn hide(repo: &Path, path: &str, setting: &str) {
        match setting {
            "config" => {
                git(repo, &["config", "diff.ignoreSubmodules", "all"]);
            }
            "gitmodules" => {
                std::fs::write(
                    repo.join(".gitmodules"),
                    format!(
                        "[submodule \"fixture\"]\npath = {path}\nurl = ./fixture\nignore = all\n"
                    ),
                )
                .unwrap();
            }
            "log" => {
                git(repo, &["config", "diff.submodule", "log"]);
            }
            _ => panic!("unknown setting {setting}"),
        }
    }

    pub(crate) fn ignored_changes<T>(path: &str, read: impl Fn(&Path, &str) -> T) -> [T; 2] {
        IGNORE_SETTINGS.map(|setting| {
            let temp = repo();
            let repo = temp.path();
            stage(repo, path, "HEAD");
            let head = commit(repo, "add gitlink");
            hide(repo, path, setting);
            read(repo, &head)
        })
    }
}
