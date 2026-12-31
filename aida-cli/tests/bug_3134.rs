// trace:BUG-3134 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;

use serde_json::Value;
use std::{fs, path::Path, process::Command};

const RULE: &str = ".aida/*\n!.aida/config.toml\n!.aida/discipline/\n!.aida/discipline/**\n";
const LOCAL: [&str; 7] = [
    "cache.db",
    "cache-db/1",
    "agents.toml",
    "capabilities.local.toml",
    "paused.json",
    "unknown",
    "own/file",
];
const SUMMARY: &str = "Git tracks files under .aida that belong to this computer only: ";

fn git(root: &Path, args: &str) -> Vec<u8> {
    let out = test_git::git_command()
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert!(out.status.success(), "{args}: {out:?}");
    out.stdout
}

fn cli(root: &Path, args: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_aida"))
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home"))
        .env(
            "TMPDIR",
            root.ancestors()
                .map(|p| p.join("scratch"))
                .find(|p| p.is_dir())
                .unwrap(),
        )
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert!(out.status.success(), "{args}: {out:?}");
    format!(
        "{}{}",
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap()
    )
}

fn repo() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, "init -q -b main");
    git(root, "config user.name Test");
    git(root, "config user.email t@example.org");
    fs::create_dir_all(root.join(".aida")).unwrap();
    fs::create_dir(root.join("scratch")).unwrap();
    fs::write(root.join(".aida/config.toml"), "").unwrap();
    temp
}

fn track(root: &Path, names: &[&str]) {
    for name in names {
        let path = root.join(".aida").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, name).unwrap();
    }
    git(root, "add -f -- .aida");
}

fn rows(root: &Path) -> Vec<Value> {
    let report = cli(root, "doctor check tracked-local-files --json");
    let data: Value = serde_json::from_str(&report).unwrap_or_else(|e| panic!("{e}: {report}"));
    data["findings"].as_array().unwrap().clone()
}

fn check(root: &Path, expected: &[&str]) -> Vec<Value> {
    let rows = rows(root);
    let mut actual = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["id"], format!("tracked-{}", i + 1));
        assert_eq!(row["safe_heal"], false);
        let summary = row["summary"]
            .as_str()
            .unwrap()
            .strip_prefix(SUMMARY)
            .unwrap();
        let names: Vec<_> = summary
            .split(", ")
            .map(|p| p.strip_prefix(".aida/").unwrap())
            .collect();
        assert!(names.len() <= 20);
        actual.extend(names);
    }
    actual.sort_unstable();
    let mut expected: Vec<_> = expected
        .iter()
        .map(|name| name.escape_debug().to_string())
        .collect();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    rows
}

#[test]
fn bug_3134_a_b_c_h_rules() {
    let temp = repo();
    let root = temp.path();
    track(root, &LOCAL);
    track(root, &["discipline/x.md"]);
    let ignore = root.join(".gitignore");
    let exclude = root.join(".git/info/exclude");
    let index = root.join(".git/index");
    let snapshot = || {
        let mut files = Vec::new();
        let mut dirs = vec![root.join(".aida")];
        while let Some(dir) = dirs.pop() {
            for item in fs::read_dir(dir).unwrap() {
                let path = item.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push((path.clone(), fs::read(path).unwrap()));
                }
            }
        }
        files.sort();
        files
    };
    let files = snapshot();
    let temp_dir = root.join("scratch");
    for (local, info) in [
        ("", ""),
        (RULE, ""),
        ("", RULE),
        ("!.aida/agents.toml\n", ""),
        (&format!("{RULE}!.aida/agents.toml\n"), ""),
    ] {
        fs::write(&ignore, local).unwrap();
        fs::write(&exclude, info).unwrap();
        let before = fs::read(&index).unwrap();
        let expected: Vec<_> = LOCAL
            .into_iter()
            .filter(|n| *n != "agents.toml" || !local.contains("agents.toml"))
            .collect();
        check(root, &expected);
        assert_eq!(fs::read(&index).unwrap(), before);
        assert_eq!(snapshot(), files);
        assert!(fs::read_dir(&temp_dir).unwrap().next().is_none());
        assert_eq!(fs::read_to_string(&ignore).unwrap(), local);
        assert_eq!(fs::read_to_string(&exclude).unwrap(), info);
    }
}

#[test]
fn bug_3134_i_project_rule_alone() {
    let temp = repo();
    let root = temp.path();
    fs::write(root.join(".git/info/exclude"), "/.aida/\n").unwrap();
    track(root, &["cache.db", "discipline/x.md"]);
    check(root, &["cache.db"]);
}

#[test]
fn bug_3134_d_all_rows() {
    let temp = repo();
    let names: Vec<_> = (0..41).map(|i| format!("file-{i}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    track(temp.path(), &names);
    assert_eq!(check(temp.path(), &names).len(), 3);
}

#[cfg(unix)]
fn run_action(cwd: &Path, row: &Value) -> std::process::Output {
    let action = row["action"].as_str().unwrap();
    let rest = action.strip_prefix("Run: ").unwrap();
    let (command, _) = rest.split_once(" (the files stay on disk)").unwrap();
    Command::new("sh")
        .current_dir(cwd)
        .args(["-c", command])
        .output()
        .unwrap()
}

#[cfg(unix)]
fn remove(cwd: &Path, row: &Value) {
    let out = run_action(cwd, row);
    assert!(out.status.success(), "{row}: {out:?}");
}

#[cfg(unix)]
#[test]
fn bug_3134_deep_folder() {
    let temp = repo();
    let root = temp.path();
    track(root, &["cache.db"]);
    let expected = check(root, &["cache.db"]);
    let mut dir = root.to_path_buf();
    for level in 1..=12 {
        dir.push("d");
        fs::create_dir(&dir).unwrap();
        if [7, 8, 12].contains(&level) {
            assert_eq!(check(&dir, &["cache.db"]), expected, "{level}");
        }
    }
    // A project of its own between the folder and the checkout is the one that counts.
    let nested = root.join("d/d");
    fs::create_dir(nested.join(".aida")).unwrap();
    fs::write(nested.join(".aida/config.toml"), "").unwrap();
    track(&nested, &["paused.json"]);
    remove(&dir, &check(&dir, &["paused.json"])[0]);
    check(&dir, &[]);
    assert!(nested.join(".aida/paused.json").is_file());
    remove(&dir, &expected[0]);
    check(root, &[]);
    assert!(root.join(".aida/cache.db").is_file());
}

#[cfg(unix)]
#[test]
fn bug_3134_mixed_names() {
    use std::os::unix::ffi::OsStrExt;
    let temp = repo();
    let root = temp.path();
    let odd = root.join(std::ffi::OsStr::from_bytes(b".aida/bad-\xff"));
    fs::write(&odd, "").unwrap();
    track(root, &["cache.db", "a\nb"]);
    let row = &rows(root)[0];
    let action = row["action"].as_str().unwrap();
    let (_, by_hand) = action.split_once("by hand").unwrap();
    assert!(by_hand.contains("a\\nb") && by_hand.contains("bad-\\xff"));
    assert!(!by_hand.contains("cache.db"), "{action}");
    remove(root, row);
    let row = &rows(root)[0];
    assert!(!row["summary"].as_str().unwrap().contains("cache.db"));
    assert!(row["summary"].as_str().unwrap().contains("bad-\\xff"));
    assert!(root.join(".aida/cache.db").is_file() && odd.is_file());
}

#[cfg(unix)]
#[test]
fn bug_3134_other_staged_content() {
    let temp = repo();
    let root = temp.path();
    track(root, &["cache.db", "paused.json"]);
    git(root, "commit -qm A");
    let file = root.join(".aida/cache.db");
    fs::write(&file, "B").unwrap();
    git(root, "add -f -- .aida/cache.db");
    fs::write(&file, "C").unwrap();
    let before = git(root, "ls-files -s");
    let row = &check(root, &["cache.db", "paused.json"])[0];
    let action = row["action"].as_str().unwrap();
    assert!(action.ends_with(
        "If Git refuses because a file has other staged content, commit or unstage that file, then run aida doctor again."
    ));
    // Git takes nothing out, so the staged content is not lost.
    assert!(!run_action(root, row).status.success());
    assert_eq!(git(root, "ls-files -s"), before);
    for way_out in ["commit -qm B", "restore --staged -- .aida/cache.db"] {
        git(root, way_out);
        remove(root, &check(root, &["cache.db", "paused.json"])[0]);
        check(root, &[]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "C");
        // The same state again for the second way out.
        git(root, "reset -q");
        fs::write(&file, "D").unwrap();
        git(root, "add -f -- .aida/cache.db");
        fs::write(&file, "C").unwrap();
    }
}

#[cfg(unix)]
#[test]
fn bug_3134_staged_but_never_committed() {
    let temp = repo();
    let root = temp.path();
    track(root, &["cache.db"]);
    git(root, "commit -qm A");
    track(root, &["paused.json"]);
    fs::write(root.join(".aida/paused.json"), "C").unwrap();
    let row = &check(root, &["cache.db", "paused.json"])[0];
    assert!(!run_action(root, row).status.success());
    git(root, "restore --staged -- .aida/paused.json");
    // The old command names a file that Git no longer knows; a new report does not.
    assert!(!run_action(root, row).status.success());
    remove(root, &check(root, &["cache.db"])[0]);
    check(root, &[]);
    assert!(root.join(".aida/cache.db").is_file());
    assert_eq!(
        fs::read_to_string(root.join(".aida/paused.json")).unwrap(),
        "C"
    );
}

#[cfg(unix)]
#[test]
fn bug_3134_e_f_linked_checkout() {
    let temp = repo();
    let root = temp.path();
    let names = ["two words", "a'b", "wild*", "br[ab]", "-dash"];
    track(root, &names);
    track(root, &["wildcard", "bra"]);
    fs::write(root.join(".gitignore"), "!.aida/wildcard\n!.aida/bra\n").unwrap();
    git(root, "add .gitignore");
    git(root, "commit -qm initial");
    git(root, "worktree add -q -b other linked");
    let linked = root.join("linked");
    let before = git(&linked, "ls-files -z -- .aida");
    let row = &check(&linked, &names)[0];
    let action = row["action"].as_str().unwrap();
    for name in ["wild*", "br[ab]"] {
        assert!(
            action.contains(&format!(":(literal).aida/{name}")),
            "{action}"
        );
    }
    remove(&linked.join(".aida"), row);
    assert_eq!(git(&linked, "ls-files -z -- .aida"), before);
    assert_eq!(
        git(root, "ls-files -z -- .aida"),
        b".aida/bra\0.aida/config.toml\0.aida/wildcard\0"
    );
    for name in names {
        assert_eq!(
            fs::read_to_string(root.join(".aida").join(name)).unwrap(),
            name
        );
    }
    check(root, &[]);
    let temp = repo();
    let root = temp.path();
    track(root, &["a\nb"]);
    let row = &check(root, &["a\nb"])[0];
    let action = row["action"].as_str().unwrap();
    assert!(
        action.contains("by hand") && action.contains("a\\nb") && !action.contains("rm --cached")
    );
    use std::os::unix::ffi::OsStrExt;
    let invalid = std::ffi::OsStr::from_bytes(b".aida/invalid-\xff");
    fs::write(root.join(invalid), "").unwrap();
    git(root, "add -f -- .aida");
    let report = rows(root);
    assert!(report[0]["summary"]
        .as_str()
        .unwrap()
        .contains("invalid-\\xff"));
    let action = report[0]["action"].as_str().unwrap();
    assert!(
        action.contains("by hand")
            && action.contains("invalid-\\xff")
            && !action.contains("rm --cached")
    );
}

#[cfg(unix)]
#[test]
fn bug_3134_g_roots() {
    let temp = repo();
    let root = temp.path();
    check(root, &[]);
    fs::remove_file(root.join(".aida/config.toml")).unwrap();
    track(root, &["cache.db"]);
    check(root, &[]);
    let nested = root.join("nested");
    fs::create_dir_all(nested.join(".aida")).unwrap();
    fs::write(nested.join(".aida/config.toml"), "").unwrap();
    track(&nested, &["cache.db"]);
    remove(root, &check(&nested, &["cache.db"])[0]);
    check(&nested, &[]);
    assert!(nested.join(".aida/cache.db").is_file());
    fs::rename(root.join(".git"), root.join("metadata")).unwrap();
    check(&nested, &[]);
}

#[cfg(unix)]
#[test]
fn bug_3134_k_link() {
    let temp = repo();
    let root = temp.path();
    fs::remove_file(root.join(".aida/config.toml")).unwrap();
    cli(
        root,
        "init --git-init --footprint full --no-hooks --agent claude",
    );
    let path = root.join(".gitignore");
    let target = root.join("target");
    fs::rename(&path, &target).unwrap();
    let bytes = fs::read(&target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    for args in ["scaffold apply", "init"] {
        let text = cli(root, args);
        assert!(text.contains("`.gitignore` is a link and git does not read it; put a regular file in its place, with the line .aida/*"), "{text}");
        assert_eq!(fs::read_link(&path).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), bytes);
    }
}

#[test]
fn bug_3134_j_repository() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temp = repo();
    let root = temp.path();
    let names = if source.join(".git").exists() {
        git(source, "ls-files -z -- .aida")
    } else {
        // The lane freezes tracked files without Git metadata. Index that snapshot privately.
        let out = test_git::git_command()
            .current_dir(source)
            .arg("--git-dir")
            .arg(root.join(".git"))
            .arg("--work-tree")
            .arg(source)
            .args(["add", "-f", "--", ".aida"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        git(root, "ls-files -z -- .aida")
    };
    let paths: Vec<_> = std::str::from_utf8(&names)
        .unwrap()
        .split_terminator('\0')
        .map(|p| p.strip_prefix(".aida/").unwrap())
        .collect();
    assert!(paths.contains(&"config.toml"));
    track(root, &paths);
    fs::copy(source.join(".gitignore"), root.join(".gitignore")).unwrap();
    check(root, &[]);
}

#[test]
fn bug_3134_git_failure() {
    let temp = repo();
    let root = temp.path();
    track(root, &LOCAL);
    fs::write(root.join(".git/index"), "broken").unwrap();
    let report = rows(root);
    assert_eq!(report.len(), 1);
    assert!(report[0]["summary"]
        .as_str()
        .unwrap()
        .contains("could not be checked: git"));
}

#[test]
fn bug_3134_full_doctor() {
    let temp = repo();
    let root = temp.path();
    fs::remove_file(root.join(".aida/config.toml")).unwrap();
    cli(
        root,
        "init --git-init --footprint full --no-hooks --agent claude",
    );
    fs::write(root.join(".aida/cache.db"), "local").unwrap();
    git(root, "add -f -- .aida/cache.db");
    let report = cli(root, "doctor --json");
    assert!(
        report.contains(&format!("{SUMMARY}.aida/cache.db")),
        "{report}"
    );
}

#[cfg(unix)]
#[test]
fn bug_3134_timeout() {
    let temp = repo();
    let root = temp.path();
    track(root, &["cache.db"]);
    let fifo = root.join(".aida/.gitignore");
    assert!(Command::new("mkfifo").arg(fifo).status().unwrap().success());
    let report = rows(root);
    assert_eq!(report.len(), 1);
    assert!(report[0]["summary"]
        .as_str()
        .unwrap()
        .contains("could not be checked: git timed out"));
}
