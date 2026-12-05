// Linux-only like the other binary-driving first-run suites (BUG-688).
#![cfg(target_os = "linux")]
//! TASK-3956: the first-run loop `aida init` prints names the ID `aida add`
//! really issues next, instead of a hard-coded `TASK-1`.
// trace:TASK-3956 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::path::{Path, PathBuf};
use std::process::Command;

fn aida(repo: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.current_dir(repo);
    cmd.env("HOME", home);
    cmd.env("AIDA_TELEMETRY", "0");
    cmd.env("AIDA_AGENT_OUTPUT", "0");
    cmd.env("NO_COLOR", "1");
    cmd.env_remove("AIDA_SESSION_ROLE");
    cmd.env_remove("AIDA_PERMISSION_MODE");
    cmd
}

fn git(repo: &Path, args: &[&str]) {
    let status = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

/// A fresh repo plus HOME; `enroll` opts into the authoritative-ID fixture.
fn fresh_project(enroll: bool) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let base = tempfile::tempdir().expect("tempdir");
    let dir = base.path().canonicalize().unwrap();
    let (repo, home) = (dir.join("repo"), dir.join("home"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    if enroll {
        test_git::enroll_synthetic_home(&repo);
    }
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    (base, repo, home)
}

/// Run init, then add a task; return (init stdout, predicted ID, issued ID).
fn init_then_add(repo: &Path, home: &Path) -> (String, Option<String>, String) {
    let init = aida(repo, home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    let out = String::from_utf8_lossy(&init.stdout).to_string();
    assert!(init.status.success(), "aida init failed:\n{out}");
    let predicted = out
        .lines()
        .find_map(|l| l.split("AIDA will give it the ID ").nth(1))
        .map(|id| id.trim().to_string());

    let add = aida(repo, home)
        .args(["add", "--type", "task", "--title", "Build login page"])
        .output()
        .expect("run aida add");
    let add_out = String::from_utf8_lossy(&add.stdout).to_string();
    assert!(add.status.success(), "aida add failed:\n{add_out}");
    let issued = add_out
        .lines()
        .find_map(|l| l.strip_prefix("Added: "))
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no `Added:` line:\n{add_out}"))
        .to_string();
    (out, predicted, issued)
}

fn assert_loop_uses(out: &str, id: &str) {
    for cmd in [
        format!("aida done {id}"),
        format!("aida show {id}"),
        format!("({id})"),
    ] {
        assert!(out.contains(&cmd), "init loop lacks `{cmd}`:\n{out}");
    }
}

#[test]
fn local_only_init_names_the_long_id_add_really_issues() {
    let (_tmp, repo, home) = fresh_project(false);
    let (out, predicted, issued) = init_then_add(&repo, &home);
    assert_eq!(predicted.as_deref(), Some(issued.as_str()), "{out}");
    assert!(
        aida_core::id_identity::IdKey::parse(&issued).is_some_and(|k| k.is_node_local()),
        "a local-only clone issues a node-local ID, got {issued}"
    );
    assert_loop_uses(&out, &issued);
    assert!(
        !out.contains("TASK-1 ") && !out.contains("(TASK-1)"),
        "{out}"
    );
    assert!(out.contains("names this copy of the project"), "{out}");
}

/// An enrolled clone dispenses from an ID block claimed at add time, which
/// init cannot predict: it must then promise no ID at all, never a wrong one.
#[test]
fn block_allocating_init_promises_no_id_it_cannot_predict() {
    let (_tmp, repo, home) = fresh_project(true);
    let (out, predicted, issued) = init_then_add(&repo, &home);
    assert_eq!(
        predicted, None,
        "init guessed an ID before {issued} was claimed:\n{out}"
    );
    assert!(out.contains("prints the new task's ID"), "{out}");
    assert_loop_uses(&out, "<ID>");
    assert!(
        !out.contains("TASK-1 ") && !out.contains("(TASK-1)"),
        "{out}"
    );
}

// trace:TASK-3578 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn non_tty_init_scaffold_reminder_clears_after_commit() {
    let (_tmp, repo, home) = fresh_project(false);
    let run = |args: &[&str]| {
        let out = aida(&repo, &home)
            .env_remove("AIDA_INIT_COMMIT_SCAFFOLD")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    let init = run(&["init", "--agent", "claude", "--no-roles"]);
    assert!(String::from_utf8_lossy(&init).contains("They are not committed"));
    let settings = ".claude/settings.json";
    let hook = ".claude/hooks/aida-validate-commit.sh";
    let example = ".claude/skills/aida-pr/examples/pr-description-template.md";
    let odd_path = ".claude/hooks/aida-test\n\x1b`.sh";
    std::fs::write(repo.join(odd_path), "").unwrap();
    let check = || {
        let stdout = run(&["doctor", "check", "uncommitted-scaffold", "--json"]);
        serde_json::from_slice::<serde_json::Value>(&stdout).unwrap()
    };
    let report = check();
    let action = report["findings"][0]["action"].as_str().unwrap();
    for expected in [
        ".gitignore (pending scaffolding)",
        ".aida/config.toml (pending scaffolding)",
        ".claude/settings.json (pending scaffolding)",
        hook,
        r".claude/hooks/aida-test\n\u{1b}\x60.sh",
        "docs/getting-started.md",
    ] {
        assert!(action.contains(expected), "{action}");
    }
    for forbidden in ["git add", "git commit", "--only", "\n", "\x1b", "`"] {
        assert!(!action.contains(forbidden), "{action:?}");
    }
    assert_eq!(report["findings"][0]["safe_heal"], false);
    std::fs::remove_file(repo.join(odd_path)).unwrap();
    git(
        &repo,
        &[
            "add",
            "--",
            ".gitignore",
            ".aida/config.toml",
            ".claude",
            &format!(":(exclude,literal){example}"),
        ],
    );
    git(&repo, &["commit", "-qm", "chore: scaffold AIDA"]);
    for path in [settings, hook] {
        git(&repo, &["cat-file", "-e", &format!("HEAD:{path}")]);
    }
    let pending = check();
    let action = pending["findings"][0]["action"].as_str().unwrap();
    assert!(
        action.contains(&format!(" {example} (pending scaffolding)")),
        "{action}"
    );
    git(&repo, &["add", "--", example]);
    git(&repo, &["commit", "-qm", "chore: include PR skill example"]);
    let action = check()["findings"][0]["action"].to_string();
    assert!(
        action.contains("CLAUDE.md (pending scaffolding)"),
        "{action}"
    );
    git(&repo, &["add", "--", "CLAUDE.md"]);
    git(&repo, &["commit", "-qm", "chore: include scaffold import"]);
    let import = aida_core::scaffolding::CLAUDE_AIDA_IMPORT;
    std::fs::write(repo.join("CLAUDE.md"), format!("{import}\nProject notes\n")).unwrap();
    assert_eq!(check()["findings"], serde_json::json!([]));

    std::fs::remove_file(repo.join(example)).unwrap();
    let removed = check();
    let action = removed["findings"][0]["action"].as_str().unwrap();
    assert!(
        action.ends_with(&format!(" {example} (differs from HEAD)")),
        "{action}"
    );
    git(&repo, &["restore", "--", example]);

    // A staged deletion with a working-tree replacement also reports once.
    git(&repo, &["rm", "--", settings]);
    let removed = check();
    let removed = removed["findings"][0]["action"].as_str().unwrap();
    assert!(
        removed.contains(".claude/settings.json (differs from HEAD)"),
        "{removed}"
    );
    std::fs::write(repo.join(settings), "{}\n").unwrap();
    let replaced = check();
    let replaced = replaced["findings"][0]["action"].as_str().unwrap();
    assert_eq!(replaced.matches(settings).count(), 1, "{replaced}");
    assert!(
        replaced.contains(".claude/settings.json (differs from HEAD)"),
        "{replaced}"
    );
}

#[test]
// trace:TASK-3979 | ai:codex
fn init_scaffold_check_explains_escaped_display_paths() {
    let (_tmp, repo, home) = fresh_project(false);
    let dir = repo.join(".claude/hooks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("aida-ordinary.sh"), "").unwrap();
    let action = || {
        let out = aida(&repo, &home)
            .args(["doctor", "check", "uncommitted-scaffold", "--format=human"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("→ "))
            .expect("doctor action line")
            .to_owned()
    };
    let guide = "Review these paths in the primary checkout. See docs/getting-started.md for setup guidance.";
    let ordinary = ".claude/hooks/aida-ordinary.sh (pending scaffolding)";
    assert_eq!(action(), format!("{guide} {ordinary}"));
    std::fs::write(dir.join("aida-odd\x1b\n`.sh"), "").unwrap();
    assert_eq!(
        action(),
        format!(
            r"{guide} Some paths are escaped for display, so no copyable command is provided. .claude/hooks/aida-odd\u{{1b}}\n\x60.sh (pending scaffolding), {ordinary}"
        )
    );
}

#[test]
fn init_scaffold_check_ignores_git_overrides_from_a_linked_worktree() {
    let (_tmp, repo, home) = fresh_project(false);
    let (_other, alternate, _) = fresh_project(false);
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    std::fs::write(alternate.join(".gitignore"), "target/\n").unwrap();
    git(&repo, &["add", "--", ".gitignore"]);
    git(&repo, &["commit", "-qm", "chore: add ignore file"]);
    git(&repo, &["worktree", "add", "-q", "--detach", "linked"]);
    std::fs::write(repo.join(".gitignore"), "target/\n.aida/*\n").unwrap();
    let skill = ".claude/skills/aida-pr/examples/pr-description-template.md";
    let skill_path = repo.join(skill);
    std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    std::fs::write(skill_path, "Pending shipped template\n").unwrap();
    let doctor = || aida(&repo.join("linked"), &home);
    let mut repository_overrides = doctor();
    repository_overrides
        .env("GIT_DIR", alternate.join(".git"))
        .env("GIT_WORK_TREE", &alternate)
        .env("GIT_INDEX_FILE", alternate.join(".git/index"))
        .env("GIT_COMMON_DIR", alternate.join(".git"));
    let mut counted_config = doctor();
    counted_config
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.worktree")
        .env("GIT_CONFIG_VALUE_0", &alternate);
    let mut quoted_config = doctor();
    quoted_config.env(
        "GIT_CONFIG_PARAMETERS",
        format!("'core.worktree={}'", alternate.display()),
    );
    let mut literal_pathspecs = doctor();
    literal_pathspecs.env("GIT_LITERAL_PATHSPECS", "1");
    for mut cmd in [
        repository_overrides,
        counted_config,
        quoted_config,
        literal_pathspecs,
    ] {
        let out = cmd
            .args(["doctor", "check", "uncommitted-scaffold", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{cmd:?}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(".gitignore (differs from HEAD)"),
            "{cmd:?}: {stdout}"
        );
        assert!(
            stdout.contains(&format!("{skill} (pending scaffolding)")),
            "{cmd:?}: {stdout}"
        );
    }
}
