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

#[test]
fn bug_3113_first_init_link() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("repo");
    fs::create_dir(&root).unwrap();
    git(&root, "init -q", 0);
    let target = home.path().join("outside");
    fs::write(&target, OLD).unwrap();
    std::os::unix::fs::symlink(&target, root.join(".gitignore")).unwrap();
    cli(
        &root,
        "init --git-init --footprint full --no-hooks --agent claude",
    );
    assert!(fs::read_to_string(target).unwrap().starts_with(OLD));
}

fn findings(root: &Path) -> serde_json::Value {
    let report = cli(root, "doctor check local-files --json").0;
    serde_json::from_str::<serde_json::Value>(&report).unwrap()["findings"].take()
}

#[test]
fn bug_3113_taken_back() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    let content = ".aida/*\n!.aida/paused.json\n";
    fs::write(&path, content).unwrap();
    let reason = ".gitignore:2 takes the rule for .aida back; remove that line";
    for args in [
        "scaffold apply",
        "scaffold apply",
        "scaffold apply --dry-run",
    ] {
        let out = cli(&root, args).0;
        assert_eq!(
            out.matches(&format!("  .gitignore: {reason}")).count(),
            1,
            "{out}"
        );
        assert!(!out.contains(ADDED), "{out}");
        assert!(!out.contains("would add the missing rules"), "{out}");
        assert!(!out.contains(".gitignore changed"), "{out}");
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }
    let err = cli(&root, "init").1;
    assert!(err.contains(&format!("  .gitignore: {reason}")), "{err}");
    assert!(err.contains("To refresh just the scaffolding (CLAUDE.md, .claude/skills/, hooks),"));
    assert!(err.contains("use `aida scaffold apply --force` instead — preserves your store."));
    assert_eq!(err.matches("aida scaffold apply").count(), 1, "{err}");
    let rows = findings(&root);
    assert_eq!(rows[0]["action"], reason);
    assert_eq!(fs::read_to_string(&path).unwrap(), content);
}

#[test]
fn bug_3113_nested_override() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    fs::write(&path, OLD).unwrap();
    fs::write(root.join(".aida/.gitignore"), "!paused.json\n").unwrap();
    let out = cli(&root, "scaffold apply").0;
    assert!(!out.contains(ADDED), "{out}");
    assert!(out.contains("  .gitignore: .aida/.gitignore:1 takes the rule for .aida back; remove that line (.gitignore changed)"), "{out}");
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.starts_with(OLD.as_bytes()));
    assert!(std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .any(|line| line == ".aida/*"));
    let out = cli(&root, "scaffold apply").0;
    assert!(!out.contains(ADDED), "{out}");
    assert!(
        out.contains(
            "  .gitignore: .aida/.gitignore:1 takes the rule for .aida back; remove that line"
        ),
        "{out}"
    );
    assert!(!out.contains(".gitignore changed"), "{out}");
    assert_eq!(fs::read(path).unwrap(), bytes);
}

fn track(root: &Path, name: &std::ffi::OsStr) {
    let added = crate::test_git::git_command()
        .current_dir(root)
        .env_clear()
        .env("HOME", root.parent().unwrap())
        .args(["add", "-f", "--"])
        .arg(name)
        .status()
        .unwrap();
    assert!(added.success());
}

#[cfg(unix)]
fn run_action<'a>(root: &Path, rows: &'a serde_json::Value) -> &'a str {
    let action = rows[0]["action"].as_str().unwrap();
    let command = action
        .strip_prefix("Run: ")
        .unwrap()
        .strip_suffix(" (the file stays on disk)")
        .unwrap();
    let result = Command::new("sh")
        .current_dir(root)
        .env_clear()
        .env("HOME", root.parent().unwrap())
        .env("PATH", "/usr/bin:/bin")
        .args(["-c", command])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    command
}

#[test]
#[cfg(unix)]
fn bug_3113_doctor_literal_path() {
    let (_home, root) = project();
    fs::write(root.join(".gitignore"), RULE).unwrap();
    for name in [".aida/a*", ".aida/abc"] {
        fs::write(root.join(name), "local").unwrap();
        track(&root, name.as_ref());
    }
    let rows = findings(&root);
    assert_eq!(
        run_action(&root, &rows),
        "git rm --cached -- ':(literal).aida/a*'"
    );
    git(&root, "ls-files --error-unmatch .aida/abc", 0);
    assert_eq!(
        findings(&root)[0]["summary"],
        "Git tracks AIDA's local files (tracked: .aida/abc)"
    );
}

#[test]
#[cfg(unix)]
fn bug_3113_doctor_untrack() {
    let (_home, root) = project();
    fs::write(root.join(".gitignore"), RULE).unwrap();
    let path = root.join(".aida/a b");
    fs::write(&path, "local").unwrap();
    track(&root, ".aida/a b".as_ref());
    let rows = findings(&root);
    assert_eq!(
        rows[0]["summary"],
        "Git tracks AIDA's local files (tracked: .aida/a b)"
    );
    let command = run_action(&root, &rows);
    assert_eq!(command, "git rm --cached -- '.aida/a b'");
    assert_eq!(fs::read_to_string(path).unwrap(), "local");
    assert_eq!(findings(&root), serde_json::json!([]));
}

#[test]
fn bug_3113_doctor_both() {
    let (_home, root) = project();
    fs::write(root.join(".gitignore"), OLD).unwrap();
    git(&root, "add -f .aida/agents.toml", 0);
    let rows = findings(&root);
    assert_eq!(
        rows[0]["action"],
        "Run: aida scaffold apply. Run: git rm --cached -- .aida/agents.toml (the file stays on disk)"
    );
    git(&root, "ls-files --error-unmatch .aida/agents.toml", 0);
}

#[test]
fn bug_3113_doctor_unsafe_names() {
    use std::os::unix::ffi::OsStrExt;

    for bytes in [b".aida/a\nb".as_slice(), b".aida/a\xffb"] {
        let (_home, root) = project();
        fs::write(root.join(".gitignore"), RULE).unwrap();
        let name = std::ffi::OsStr::from_bytes(bytes);
        fs::write(root.join(name), "local").unwrap();
        track(&root, name);
        assert_eq!(
            findings(&root)[0]["action"],
            "Take the named files out of Git and keep them on disk"
        );
    }
}
