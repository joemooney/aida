// trace:BUG-3113 | ai:codex
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

const OLD: &str = ".aida/cache.db\n# user  \r\nbuild/";
const ADDED: &str = "  ~ .gitignore (added the missing rules for .aida)";
const RULE: &str = ".aida/*\n!.aida/config.toml\n";

fn cli(root: &Path, args: &str) -> (String, String) {
    let out = Command::new(crate::test_exec::matching_aida_cli())
        .current_dir(root)
        .env_clear()
        .env("HOME", root.parent().unwrap())
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.org")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.org")
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert!(out.status.success(), "{args}: {out:?}");
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn project() -> (TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("repo");
    fs::create_dir(&root).unwrap();
    git(&root, "init -q", 0);
    cli(
        &root,
        "init --git-init --footprint full --no-hooks --agent claude",
    );
    (home, root)
}

fn git(root: &Path, args: &str, expected: i32) {
    let out = crate::test_git::git_command()
        .current_dir(root)
        .env_clear()
        .env("HOME", root.parent().unwrap())
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(expected), "{out:?}");
}

#[test]
fn bug_3113_upgrade() {
    for args in ["scaffold apply", "scaffold apply --force"] {
        let (_home, root) = project();
        let path = root.join(".gitignore");
        fs::write(&path, OLD).unwrap();
        assert_eq!(cli(&root, args).0.matches(ADDED).count(), 1);
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(OLD.as_bytes()));
        git(&root, "check-ignore --no-index .aida/paused.json", 0);
        git(&root, "check-ignore --no-index .aida/config.toml", 1);
        assert!(!cli(&root, args).0.contains(".gitignore"));
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn bug_3113_git_rules() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    fs::remove_file(&path).unwrap();
    assert!(cli(&root, "scaffold apply").0.contains(ADDED));
    git(&root, "check-ignore --no-index .aida/paused.json", 0);
    fs::remove_file(&path).unwrap();
    fs::write(root.join(".git/info/exclude"), RULE).unwrap();
    assert!(!cli(&root, "scaffold apply").0.contains(".gitignore"));
    assert!(!path.exists());
    fs::write(&path, "nested/.aida/*\n").unwrap();
    let nested = root.join("nested");
    fs::create_dir_all(nested.join(".aida")).unwrap();
    fs::write(nested.join(".aida/config.toml"), "").unwrap();
    let out = cli(&root, "scaffold apply --project-root nested").0;
    assert!(!out.contains(".gitignore"), "{out}");
    assert!(!nested.join(".gitignore").exists());
}

#[test]
fn bug_3113_dry_run() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    fs::write(&path, OLD).unwrap();
    let out = cli(&root, "scaffold apply --dry-run").0;
    assert!(out.contains("  ~ .gitignore (would add the missing rules for .aida)"));
    assert_eq!(fs::read_to_string(path).unwrap(), OLD);
}

#[test]
fn bug_3113_link() {
    let (home, root) = project();
    let path = root.join(".gitignore");
    let target = home.path().join("outside");
    fs::write(&target, OLD).unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let out = cli(&root, "scaffold apply --force").0;
    assert_eq!(fs::read_to_string(target).unwrap(), OLD);
    assert!(out
        .lines()
        .any(|l| l.contains(".gitignore") && l.contains("skipped — symlink")));
}

#[test]
fn bug_3113_reinit() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    let hint = ".gitignore lacks the rule for .aida; add it with: aida scaffold apply";
    for content in [OLD, RULE] {
        fs::write(&path, content).unwrap();
        let err = cli(&root, "init").1;
        assert!(err.contains("already initialized"), "{err}");
        assert_eq!(err.contains(hint), content == OLD);
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }
}

#[test]
fn bug_3113_doctor() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    let scan = || cli(&root, "doctor check local-files --json").0;
    let summary = ".gitignore does not cover AIDA's local files";
    fs::write(&path, OLD).unwrap();
    let report = scan();
    assert!(report.contains(summary), "{report}");
    assert!(report.contains("Run: aida scaffold apply"));
    fs::write(&path, RULE).unwrap();
    git(&root, "add -f .aida/config.toml", 0);
    assert!(!scan().contains(summary));
    git(&root, "add -f .aida/agents.toml", 0);
    for content in [RULE, OLD] {
        fs::write(&path, content).unwrap();
        let report = scan();
        assert!(report.contains(".aida/agents.toml"), "{report}");
        assert!(!report.contains(".aida/config.toml"));
    }
    let cache = root.join(".aida/cache-db");
    fs::create_dir_all(&cache).unwrap();
    for n in 0..5 {
        fs::write(cache.join(n.to_string()), "").unwrap();
        git(&root, &format!("add -f .aida/cache-db/{n}"), 0);
    }
    let report = scan();
    assert!(report.contains(".aida/cache-db/3"), "{report}");
    assert!(!report.contains(".aida/cache-db/4"));
    assert!(report.contains("1 more"));
    fs::rename(root.join(".git"), root.join("metadata")).unwrap();
    assert!(!scan().contains(summary));
}
