// trace:BUG-2902 | ai:codex
use super::{commit_redaction_args, git, git_with_env, read_public_identity};
use anyhow::{ensure, Result};
use std::{fs::Permissions, os::unix::fs::PermissionsExt, path::Path};

/// Build a single-parent commit deleting exactly `rel`, without moving refs or
/// using the repository's index or checkout.
pub fn commit_without_path(repo: &Path, parent: &str, rel: &str, message: &str) -> Result<String> {
    let (_, email) = read_public_identity();
    commit_without_path_with_email(repo, parent, rel, message, email.as_deref())
}

fn commit_without_path_with_email(
    repo: &Path,
    parent: &str,
    rel: &str,
    message: &str,
    email: Option<&str>,
) -> Result<String> {
    let scratch = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let index = scratch.path().join("index");
    let index = index.to_str().expect("temporary index path is UTF-8");
    let config = [
        "-c",
        "core.splitIndex=false",
        "-c",
        "core.hooksPath=/dev/null",
    ];
    let run = |args: &[&str]| -> Result<String> {
        let argv = [&config[..], args].concat();
        let result = git_with_env(repo, &argv, &[("GIT_INDEX_FILE", index)])?;
        ensure!(result.success, "git {} failed: {}", args[0], result.stderr);
        Ok(result.stdout)
    };
    run(&["read-tree", parent])?;
    run(&["update-index", "--force-remove", "--", rel])?;
    let tree = run(&["write-tree"])?;

    let signing = git(repo, &["config", "--type=bool", "--get", "commit.gpgsign"])?;
    ensure!(
        signing.success || signing.code == Some(1),
        "cannot read commit.gpgsign: {}",
        signing.stderr
    );
    let redact = commit_redaction_args(email);
    let mut argv: Vec<&str> = redact.iter().map(String::as_str).collect();
    argv.extend(["commit-tree", &tree, "-p", parent, "-m", message]);
    argv.extend((signing.stdout == "true").then_some("-S"));
    let commit = run(&argv)?;

    let mut diff = vec!["diff-tree", "-r", "-z", "--no-renames", "--name-status"];
    diff.extend([parent, &commit]);
    let expected = format!("D\0{rel}\0");
    ensure!(run(&diff)? == expected, "expected only deletion of {rel}");
    Ok(commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_2902_removal_uses_private_index_and_public_email() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        super::super::init(repo).unwrap();
        super::super::configure_user(repo, "Test", "private@example.invalid").unwrap();
        let run = |args: &[&str]| {
            let result = git(repo, args).unwrap();
            assert!(result.success, "{args:?}: {}", result.stderr);
            result.stdout
        };
        let path = "folder/claim";
        std::fs::create_dir(repo.join("folder")).unwrap();
        std::fs::write(repo.join(path), "claim").unwrap();
        run(&["add", "--", path]);
        run(&["config", "commit.gpgsign", "false"]);
        run(&["commit", "-m", "seed"]);
        let parent = run(&["rev-parse", "HEAD"]);
        let index = repo.join(".git/index");
        let before = std::fs::read(&index).unwrap();
        let email = "public@example.invalid";
        let commit =
            commit_without_path_with_email(repo, &parent, path, "remove", Some(email)).unwrap();
        let author = run(&["show", "-s", "--format=%ae %ce %P", &commit]);
        assert_eq!(author, format!("{email} {email} {parent}"));
        assert!(run(&["ls-tree", &commit]).is_empty());
        let missing = commit_without_path_with_email(repo, &parent, "missing", "remove", None);
        assert!(missing.is_err());
        assert_eq!(std::fs::read(index).unwrap(), before);
        assert_eq!(run(&["rev-parse", "HEAD"]), parent);
    }
}
