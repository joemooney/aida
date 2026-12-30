// trace:BUG-3124 | ai:codex
#![cfg(unix)]
#[path = "support/test_git.rs"]
mod test_git;

use aida_core::templates::EMBEDDED_TEMPLATES;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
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

fn project() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("home")).unwrap();
    for args in [
        "init -q -b main",
        "config user.name test",
        "config user.email t@example.org",
        "commit --allow-empty -qm initial",
    ] {
        assert!(test_git::git_command()
            .current_dir(root)
            .args(args.split_whitespace())
            .status()
            .unwrap()
            .success());
    }
    run(
        root,
        "init --no-skills --no-hooks --no-agent-config --no-roles",
        0,
    );
    temp
}

fn current(name: &str) -> String {
    format!("{}\n", EMBEDDED_TEMPLATES[name])
}

#[test]
fn bug_3124_fresh_and_refresh() {
    let temp = project();
    let root = temp.path();
    for name in EMBEDDED_TEMPLATES
        .keys()
        .filter(|k| k.starts_with(".aida/discipline/"))
    {
        assert_eq!(fs::read(root.join(name)).unwrap(), current(name).as_bytes());
    }
    assert!(!EMBEDDED_TEMPLATES.contains_key("discipline-known-sums.txt"));
    let guide = root.join(GUIDE);
    for cmd in [REFRESH, "init --refresh", "init"] {
        fs::write(&guide, OLD).unwrap();
        fs::set_permissions(&guide, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(root.join(NESTED), format!("{OTHER}\n")).unwrap();
        fs::remove_file(root.join(PACK).join("README.md")).unwrap();
        let text = run(root, cmd, 0);
        for name in [GUIDE, NESTED] {
            assert!(text.contains(name), "{text}");
            assert_eq!(fs::read(root.join(name)).unwrap(), current(name).as_bytes());
        }
        assert!(root.join(PACK).join("README.md").exists());
        assert_eq!(
            guide.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(text.contains("look at them with git diff."), "{text}");
        let again = run(root, cmd, 0);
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
    fs::write(root.join(GUIDE), OLD).unwrap();
    assert!(test_git::git_command()
        .current_dir(root)
        .args(["add", "-f", GUIDE])
        .status()
        .unwrap()
        .success());
    assert!(run(root, REFRESH, 0).contains("git diff and commit them."));
    let staged = test_git::git_command()
        .current_dir(root)
        .args(["show", &format!(":{GUIDE}")])
        .output()
        .unwrap();
    assert_eq!(staged.stdout, OLD.as_bytes());
}

#[test]
fn bug_3124_wrong_name() {
    let temp = project();
    fs::write(temp.path().join(GUIDE), OTHER).unwrap();
    assert!(run(temp.path(), REFRESH, 0).contains("was left alone"));
    assert_eq!(fs::read_to_string(temp.path().join(GUIDE)).unwrap(), OTHER);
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
    fs::create_dir_all(&old).unwrap();
    for (name, text) in [("substrate-as-bouncer.md", OLD), ("README.md", "mine")] {
        fs::remove_file(pack.join(name)).unwrap();
        fs::write(old.join(name), text).unwrap();
    }
    let text = run(root, REFRESH, 0);
    assert!(text.contains(GUIDE));
    assert_eq!(
        fs::read_to_string(root.join(GUIDE)).unwrap(),
        current(GUIDE)
    );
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
    assert!(text.contains("and 2 more"));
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
