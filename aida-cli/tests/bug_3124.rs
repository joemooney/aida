// trace:BUG-3124 | ai:codex
#![cfg(unix)]
#[path = "support/test_git.rs"]
mod test_git;

use aida_core::templates::EMBEDDED_TEMPLATES;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

const PACK: &str = ".aida/discipline";
const GUIDE: &str = ".aida/discipline/substrate-as-bouncer.md";
const NESTED: &str = ".aida/discipline/standing-orders/integration.md";
const OLD: &str = include_str!("fixtures/bug_3124/old.txt");
const OTHER: &str = include_str!("fixtures/bug_3124/nested.txt");
const REFRESH: &str = "scaffold refresh";

fn run(root: &Path, args: &str, code: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_aida"))
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home"))
        .env("AIDA_TELEMETRY", "0")
        .args(args.split_whitespace())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(code), "{args}: {text}");
    text
}

fn repo() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("home")).unwrap();
    for args in [
        "init -q -b main",
        "config user.name test",
        "config user.email t@example.org",
        "commit --allow-empty -qm initial",
    ] {
        git(root, args);
    }
    temp
}

fn project() -> tempfile::TempDir {
    let temp = repo();
    run(
        temp.path(),
        "init --no-skills --no-hooks --no-agent-config --no-roles",
        0,
    );
    temp
}

fn current(name: &str) -> String {
    format!("{}\n", EMBEDDED_TEMPLATES[name])
}

fn snapshot(root: &Path) -> Vec<(u64, Vec<u8>)> {
    EMBEDDED_TEMPLATES
        .keys()
        .filter(|k| k.starts_with(".aida/discipline/"))
        .map(|name| {
            let path = root.join(name);
            let bytes = fs::read(&path).unwrap();
            assert_eq!(bytes, current(name).as_bytes());
            (path.metadata().unwrap().ino(), bytes)
        })
        .collect()
}

fn git(root: &Path, args: &str) -> String {
    let out = test_git::git_command()
        .current_dir(root)
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert!(out.status.success(), "{args}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn bug_3124_init_commit() {
    let temp = repo();
    let root = temp.path();
    fs::create_dir_all(root.join(PACK)).unwrap();
    fs::write(root.join(GUIDE), OLD).unwrap();
    git(root, "add -f .aida/discipline");
    let before = git(root, "rev-parse HEAD");
    let text = run(root, "init --commit", 0);
    assert!(text.contains("look at them with git diff"), "{text}");
    snapshot(root);
    assert_ne!(git(root, "rev-parse HEAD"), before);
    let tree = git(root, "ls-tree -r --name-only HEAD");
    assert!(tree.lines().any(|p| p == ".aida/config.toml"), "{tree}");
    assert!(!tree.contains(PACK), "{tree}");
    assert_eq!(git(root, &format!("show :{GUIDE}")), OLD);
    assert!(!text.contains("onboarding task enqueued"));
    assert!(!run(root, "queue list --all", 0).contains("Commit AIDA scaffolding"));
}

#[test]
fn bug_3124_fresh_and_refresh() {
    let temp = project();
    let root = temp.path();
    snapshot(root);
    assert!(!EMBEDDED_TEMPLATES.contains_key("discipline-known-sums.txt"));
    let guide = root.join(GUIDE);
    for cmd in [REFRESH, "init --refresh", "init"] {
        fs::write(&guide, OLD).unwrap();
        fs::set_permissions(&guide, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(root.join(NESTED), OTHER).unwrap();
        fs::remove_file(root.join(PACK).join("README.md")).unwrap();
        let text = run(root, cmd, 0);
        for name in [GUIDE, NESTED] {
            assert!(text.contains(name), "{text}");
        }
        assert!(root.join(PACK).join("README.md").exists());
        assert_eq!(
            guide.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(text.contains("look at them with git diff."), "{text}");
        let before = snapshot(root);
        let again = run(root, cmd, 0);
        assert_eq!(snapshot(root), before);
        assert!(!again.contains("Discipline pack") && !again.contains(GUIDE));
    }
}

#[test]
fn bug_3124_edits() {
    let temp = project();
    let root = temp.path();
    let diff = format!("scaffold diff {GUIDE}");
    run(root, &diff, 0);
    for edit in [
        OLD.replacen('#', "!", 1),
        OLD.replace('\n', "\r\n"),
        format!("{OLD}added\n"),
        format!("{}future\n", current(GUIDE)),
        format!("{}\n", current(GUIDE)),
        current(GUIDE).replace('\n', "\r\n"),
    ] {
        fs::write(root.join(GUIDE), &edit).unwrap();
        let text = run(root, REFRESH, 0);
        assert_eq!(text.matches(&diff).count(), 1, "{text}");
        assert!(text.contains("your own changes, or a newer aida"));
        assert_eq!(fs::read_to_string(root.join(GUIDE)).unwrap(), edit);
        assert!(run(root, &diff, 1).contains("@@"));
    }
}

#[test]
fn bug_3124_tracked() {
    let temp = project();
    let root = temp.path();
    for cmd in [REFRESH, "init --refresh", "init"] {
        fs::write(root.join(GUIDE), OLD).unwrap();
        git(root, "add -f .aida/discipline");
        let head = git(root, "rev-parse HEAD");
        let index = git(root, "ls-files --stage");
        assert!(run(root, cmd, 0).contains("git diff and commit them."));
        assert_eq!(git(root, "rev-parse HEAD"), head);
        assert_eq!(git(root, "ls-files --stage"), index);
        assert_eq!(git(root, &format!("show :{GUIDE}")), OLD);
    }
}

#[test]
fn bug_3124_wrong_name() {
    let temp = project();
    let root = temp.path();
    fs::write(root.join(GUIDE), OTHER).unwrap();
    assert!(run(root, REFRESH, 0).contains("was left alone"));
    assert_eq!(fs::read_to_string(root.join(GUIDE)).unwrap(), OTHER);
}

#[test]
fn bug_3124_links() {
    let temp = project();
    let root = temp.path();
    fs::write(root.join(GUIDE), OLD).unwrap();
    for name in [GUIDE, PACK, ".aida"] {
        let dest = root.join(name);
        let target = root.join("saved");
        fs::rename(&dest, &target).unwrap();
        symlink(&target, &dest).unwrap();
        let text = run(root, REFRESH, 0);
        assert!(text.contains("symlink at"), "{text}");
        if name != GUIDE {
            assert_eq!(text.matches("was left alone").count(), 3);
            assert!(text.contains(" more"));
        }
        assert!(run(root, &format!("scaffold diff {GUIDE}"), 1).contains("symlink"));
        assert!(dest.is_symlink());
        assert_eq!(fs::read_to_string(root.join(GUIDE)).unwrap(), OLD);
        fs::remove_file(&dest).unwrap();
        fs::rename(&target, &dest).unwrap();
    }
}

/// What `init` adds below a hand-written `.aida/*`, and nothing of the pack.
// trace:BUG-3141 | ai:claude
const SHARED: &str = "
# Share project reservations, review rules and regeneration checks.
# Review and regeneration read these settings from committed revisions.
!.aida/reserved-paths.toml
!.aida/review-rules.toml
!.aida/regen-check-map.toml
";

// Only a newly installed guide may add the pack's lines to `.gitignore`.
// trace:BUG-3124 | ai:claude
fn gitignore(root: &Path, outside: Option<&Path>, missing: bool) {
    let ignore = root.join(".gitignore");
    let own = "target/\n.aida/*\n";
    for cmd in [REFRESH, "init --refresh"] {
        let _ = fs::remove_file(&ignore);
        fs::write(outside.unwrap_or(&ignore), own).unwrap();
        if let Some(outside) = outside {
            symlink(outside, &ignore).unwrap();
        }
        fs::write(root.join(GUIDE), OLD).unwrap();
        if missing {
            fs::remove_file(root.join(NESTED)).unwrap();
        }
        let text = run(root, cmd, 0);
        snapshot(root);
        let after = fs::read_to_string(&ignore).unwrap();
        if missing {
            assert!(after.starts_with(own), "{cmd}: {after}");
            assert!(after.contains("!.aida/discipline/**"), "{cmd}: {text}");
        } else {
            // `init` shares the project's settings; `scaffold` writes nothing here.
            // trace:BUG-3141 | ai:claude
            let shared = cmd == "init --refresh" && outside.is_none();
            let lines = if shared { SHARED } else { "" };
            assert_eq!(after, format!("{own}{lines}"), "{cmd}: {text}");
            let words: Vec<_> = text.lines().filter(|l| l.contains(".gitignore")).collect();
            // Git does not read a linked file: init says once that the rule is missing.
            // trace:BUG-3113 | ai:claude
            let said: &[&str] = match outside {
                _ if shared => &["  Done updated .gitignore"],
                Some(_) if cmd == "init --refresh" => &[".gitignore lacks the rule for .aida. `.gitignore` is a link and git does not read it; put a regular file in its place, with the line .aida/*"],
                _ => &[],
            };
            assert_eq!(words, said, "{cmd}: {text}");
        }
        assert_eq!(ignore.is_symlink(), outside.is_some());
    }
}

#[test]
fn bug_3124_replaced_leaves_outside_ignore_file() {
    let temp = project();
    let elsewhere = tempfile::tempdir().unwrap();
    gitignore(temp.path(), Some(&elsewhere.path().join("ignore")), false);
}

#[test]
fn bug_3124_replaced_leaves_ignore_file() {
    gitignore(project().path(), None, false);
}

#[test]
fn bug_3124_installed_adds_ignore_lines() {
    gitignore(project().path(), None, true);
}

#[test]
fn bug_3124_permissions() {
    let temp = project();
    let root = temp.path();
    let guide = root.join(GUIDE);
    fs::write(&guide, OLD).unwrap();
    for (path, mode) in [(&guide, 0), (&root.join(PACK), 0o555)] {
        let saved = path.metadata().unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        let text = run(root, REFRESH, 0);
        fs::set_permissions(path, saved).unwrap();
        assert!(
            text.contains(GUIDE) && text.contains("Permission denied"),
            "{text}"
        );
        assert_eq!(fs::read_to_string(&guide).unwrap(), OLD);
    }
    fs::remove_file(&guide).unwrap();
    fs::create_dir(&guide).unwrap();
    assert!(run(root, REFRESH, 0).contains("not a regular file"));
}

#[test]
fn bug_3124_limit_and_move() {
    let temp = project();
    let root = temp.path();
    let pack = root.join(PACK);
    let old = root.join("docs/aida/discipline");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    symlink(&pack, &old).unwrap();
    let text = run(root, REFRESH, 0);
    assert!(text.contains("docs/aida/discipline was left alone"));
    fs::remove_file(&old).unwrap();
    fs::create_dir(&old).unwrap();
    symlink(root.join(GUIDE), old.join("link")).unwrap();
    for (name, text) in [("substrate-as-bouncer.md", OLD), ("README.md", "mine")] {
        fs::remove_file(pack.join(name)).unwrap();
        fs::write(old.join(name), text).unwrap();
    }
    let text = run(root, REFRESH, 0);
    assert!(text.contains("docs/aida/discipline/link was left alone"));
    assert!(old.join("link").is_symlink());
    assert!(text.contains(GUIDE));
    let updated = fs::read_to_string(root.join(GUIDE)).unwrap();
    assert_eq!(updated, current(GUIDE));
    assert_eq!(fs::read_to_string(pack.join("README.md")).unwrap(), "mine");
    for path in pack
        .read_dir()
        .unwrap()
        .map(|p| p.unwrap().path())
        .filter(|p| p.is_file() && !p.ends_with("README.md"))
        .take(4)
    {
        fs::write(path, "mine").unwrap();
    }
    let text = run(root, REFRESH, 0);
    assert_eq!(text.matches("was left alone").count(), 3);
    assert!(text.contains("and 3 more"));
}

#[test]
fn bug_3124_other_commands() {
    let temp = project();
    let root = temp.path();
    fs::write(root.join(GUIDE), OLD).unwrap();
    for cmd in [
        "status",
        "doctor",
        "session start --no-pool --owns feature:guides --path work",
    ] {
        run(root, cmd, 0);
        assert_eq!(fs::read_to_string(root.join(GUIDE)).unwrap(), OLD);
    }
}
