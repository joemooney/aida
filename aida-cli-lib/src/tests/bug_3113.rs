// trace:BUG-3113 | ai:codex
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

// trace:BUG-3141 | ai:codex
#[path = "bug_3141.rs"]
mod bug_3141;

const OLD: &str = ".aida/cache.db\n# user  \r\nbuild/";
const ADDED: &str = "  ~ .gitignore (added the rule for .aida)";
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

fn git(root: &Path, args: &str, expected: i32) -> Vec<u8> {
    let out = crate::test_git::git_command()
        .current_dir(root)
        .env_clear()
        .env("HOME", root.parent().unwrap())
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(expected), "{out:?}");
    out.stdout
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
    assert!(out.contains("  ~ .gitignore (would add the rule for .aida)"));
    assert_eq!(fs::read_to_string(path).unwrap(), OLD);
}

#[test]
fn bug_3113_reinit() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    let hint = ".gitignore lacks the rule for .aida. Run: aida scaffold apply";
    for content in [OLD, RULE] {
        fs::write(&path, content).unwrap();
        let err = cli(&root, "init").1;
        assert!(err.contains("already initialized"), "{err}");
        assert_eq!(err.contains(hint), content == OLD);
        let updated = fs::read_to_string(&path).unwrap();
        assert_eq!(updated == content, content == OLD);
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
    assert!(!scan().contains(summary));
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

fn covered(root: &Path) {
    for path in "paused.json agents.toml cache-db/x cache.db".split(' ') {
        git(root, &format!("check-ignore --no-index .aida/{path}"), 0);
    }
}

// Apply twice: one line about the file, then the same bytes and silence.
fn twice(root: &Path, line: &str, repeat: bool) -> Vec<u8> {
    let out = cli(root, "scaffold apply").0;
    assert_eq!(out.matches(".gitignore").count(), 1, "{out}");
    assert!(out.contains(line), "{out}");
    let bytes = fs::read(root.join(".gitignore")).unwrap();
    let again = cli(root, "scaffold apply").0;
    assert_eq!(again.matches(".gitignore").count(), repeat as usize);
    assert!(!repeat || again.contains(line), "{again}");
    assert_eq!(fs::read(root.join(".gitignore")).unwrap(), bytes);
    bytes
}

#[test]
fn bug_3113_old_line() {
    let (_home, root) = project();
    fs::write(root.join(".gitignore"), ".aida/cache.db\n").unwrap();
    git(&root, "add -f .gitignore .aida/config.toml", 0);
    git(&root, "-c user.name=t -c user.email=t@e commit -qm old", 0);
    let index = git(&root, "ls-files -s", 0);
    assert!(twice(&root, ADDED, false).starts_with(b".aida/cache.db\n"));
    covered(&root);
    assert_eq!(git(&root, "ls-files -s", 0), index);
}

#[test]
fn bug_3113_partial() {
    for args in ["scaffold apply", "scaffold apply --force"] {
        let (_home, root) = project();
        let old = ".aida/cache.db\n.aida/paused.json\n";
        fs::write(root.join(".gitignore"), old).unwrap();
        assert!(cli(&root, args).0.contains(ADDED));
        covered(&root);
    }
    let (_home, root) = project();
    fs::write(root.join(".gitignore"), " .aida/*\n").unwrap();
    let bytes = String::from_utf8(twice(&root, ADDED, false)).unwrap();
    assert_eq!(bytes.matches("\n.aida/*\n").count(), 1, "{bytes}");
}

#[test]
fn bug_3113_bytes() {
    let (_home, root) = project();
    let old = b"# caf\xe9\n.aida/cache.db\n";
    fs::write(root.join(".gitignore"), old).unwrap();
    let hint = ".gitignore lacks the rule for .aida. Run: aida scaffold apply";
    assert!(cli(&root, "init").1.contains(hint));
    assert_eq!(findings(&root)[0]["action"], "Run: aida scaffold apply");
    assert!(twice(&root, ADDED, false).starts_with(old));
    covered(&root);
}

#[test]
fn bug_3113_links() {
    use std::os::unix::fs::symlink;
    let (home, root) = project();
    let (path, outside) = (root.join(".gitignore"), home.path().join("outside"));
    let fifo = home.path().join("fifo");
    fs::write(&outside, OLD).unwrap();
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    fs::write(root.join(".git/info/exclude"), "!.aida/paused.json\n").unwrap();
    let cases = [("is a link", &outside), ("has a second name", &outside)];
    for (what, target) in cases.into_iter().chain([("is a link", &fifo)]) {
        fs::remove_file(&path).unwrap();
        match what {
            "is a link" => symlink(target, &path).unwrap(),
            _ => fs::hard_link(target, &path).unwrap(),
        }
        // trace:BUG-3134 | ai:codex
        let line = if what == "is a link" {
            "  `.gitignore` is a link and git does not read it; put a regular file in its place, with the line .aida/*"
        } else {
            "  `.gitignore` has a second name and is not written; add the line .aida/* to it by hand"
        };
        for (args, secs) in [
            ("scaffold apply --dry-run", 10),
            ("scaffold apply --force", 300),
        ] {
            let (tx, rx) = std::sync::mpsc::channel();
            let root = root.clone();
            std::thread::spawn(move || tx.send(cli(&root, args).0));
            let out = rx
                .recv_timeout(std::time::Duration::from_secs(secs))
                .unwrap();
            assert_eq!(out.matches(".gitignore").count(), 1, "{out}");
            assert!(out.contains(line), "{out}");
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), OLD);
    }
}

#[test]
fn bug_3113_exception() {
    let (_home, root) = project();
    let old = ".aida/cache.db\n!.aida/agents.toml\n";
    fs::write(root.join(".gitignore"), old).unwrap();
    let line = "add the lines .aida/* and !.aida/config.toml by hand above it";
    assert!(cli(&root, "scaffold apply --dry-run").0.contains(line));
    assert_eq!(twice(&root, line, true), old.as_bytes());
    assert!(findings(&root).to_string().contains(line));
    let complete = format!("{RULE}!.aida/agents.toml\n");
    fs::write(root.join(".gitignore"), complete).unwrap();
    assert!(!cli(&root, "scaffold apply").0.contains(".gitignore"));
    assert!(!cli(&root, "init").1.contains("lacks the rule"));
    assert_eq!(findings(&root), serde_json::json!([]));
}

#[test]
fn bug_3113_doctor_inherited() {
    let (_home, root) = project();
    fs::write(root.join(".gitignore"), OLD).unwrap();
    fs::write(root.join(".git/info/exclude"), RULE).unwrap();
    assert_eq!(findings(&root), serde_json::json!([]));
    fs::write(root.join(".git/info/exclude"), "").unwrap();
    assert_eq!(findings(&root)[0]["action"], "Run: aida scaffold apply");
    // The ignore file of the folder that holds the four paths.
    fs::write(root.join(".aida/.gitignore"), "*\n!config.toml\n").unwrap();
    assert_eq!(findings(&root), serde_json::json!([]));
}

// Neither a file nor a link: no command waits for it, each says one line.
#[test]
fn bug_3113_no_regular_file() {
    let (_home, root) = project();
    let limited = |args: &'static str| {
        let (tx, rx) = std::sync::mpsc::channel();
        let root = root.clone();
        std::thread::spawn(move || tx.send(cli(&root, args)));
        let limit = std::time::Duration::from_secs(25);
        rx.recv_timeout(limit)
            .unwrap_or_else(|_| panic!("{args} waits"))
    };
    let path = root.join(".gitignore");
    let line = "`.gitignore` is no regular file and is not written";
    fs::remove_file(&path).unwrap();
    for kind in ["mkfifo", "mkdir"] {
        assert!(Command::new(kind).arg(&path).status().unwrap().success());
        for args in ["scaffold apply --dry-run", "scaffold apply"] {
            assert_eq!(limited(args).0.matches(line).count(), 1, "{kind} {args}");
        }
        assert!(limited("doctor check local-files --json").0.contains(line));
        // A second init asks git other questions too; those wait for a pipe.
        assert!(kind == "mkfifo" || limited("init").1.contains(line));
        fs::remove_file(&path)
            .or_else(|_| fs::remove_dir(&path))
            .unwrap();
    }
}

// Git itself waits for this pipe; the question to it has a time limit. Each
// command waits that limit out once, so the three run at the same time.
#[test]
fn bug_3113_git_does_not_answer() {
    let silent = "git did not answer; the rule for .aida was not checked";
    let commands = [
        "scaffold apply --dry-run",
        "scaffold apply",
        "doctor check local-files",
    ];
    let (tx, rx) = std::sync::mpsc::channel();
    for args in commands {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let (_home, root) = project();
            let path = root.join(".gitignore");
            fs::write(&path, OLD).unwrap();
            let inner = root.join(".aida/.gitignore");
            let _ = fs::remove_file(&inner);
            let made = Command::new("mkfifo").arg(&inner).status().unwrap();
            assert!(made.success());
            assert_eq!(cli(&root, args).1.matches(silent).count(), 1, "{args}");
            assert_eq!(fs::read_to_string(&path).unwrap(), OLD);
            tx.send(args).unwrap();
        });
    }
    drop(tx);
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(25);
    let mut done: Vec<_> = std::iter::from_fn(|| {
        rx.recv_timeout(limit.saturating_duration_since(std::time::Instant::now()))
            .ok()
    })
    .collect();
    done.sort();
    let mut expected = commands.to_vec();
    expected.sort();
    assert_eq!(done, expected, "one waits or failed, see above");
}

// trace:BUG-3134 | ai:codex
#[test]
fn bug_3134_k_other_messages() {
    let (_home, root) = project();
    let rule = super::Rule {
        missing: 4,
        exception: false,
    };
    let path = root.join(".gitignore");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let message = |dir: &Path, reason: &str| {
        assert_eq!(
            super::plan(dir, &rule).unwrap_err(),
            format!("`.gitignore` {reason} and is not written; add the line .aida/* to it by hand")
        );
    };
    message(&root, "is no regular file");
    fs::remove_dir(&path).unwrap();
    fs::write(&path, OLD).unwrap();
    fs::hard_link(&path, root.join("second")).unwrap();
    message(&root, "has a second name");
    message(&root.join("x".repeat(300)), "cannot be read");
}
