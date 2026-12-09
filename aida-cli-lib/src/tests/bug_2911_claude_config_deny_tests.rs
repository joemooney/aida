//! BUG-2911: a contained Claude seat cannot write the Claude Code settings,
//! hooks or MCP config that run on the host, nor the files they resolve to.
//! trace:BUG-2911 | ai:claude

use super::evaluator::allowed;
use super::*;
use std::path::{Path, PathBuf};

/// A `git init` main checkout at `<tmp>/real/proj` (`<tmp>/link` -> `real`).
fn fixture(settings: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let main = std::fs::canonicalize(tmp.path()).unwrap().join("real/proj");
    #[cfg(unix)]
    std::os::unix::fs::symlink("real", tmp.path().join("link")).unwrap();
    std::fs::create_dir_all(main.join(".claude/hooks")).unwrap();
    std::fs::create_dir_all(main.join("templates/hooks")).unwrap();
    std::fs::write(main.join("templates/settings.json"), settings).unwrap();
    let git = crate::test_git::git_command()
        .args(["init", "-q"])
        .current_dir(&main)
        .output();
    assert!(git.unwrap().status.success());
    (tmp, main)
}

fn launch(main: &Path) -> anyhow::Result<serde_json::Value> {
    let roots = contained_write_roots(main);
    let launcher = crate::seat_clone::launcher_main();
    let json = crate::session::claude_contained_settings_json(launcher.as_deref(), &roots)?;
    Ok(serde_json::from_str(&json).unwrap())
}

fn writable(settings: &serde_json::Value, main: &Path, path: &Path) -> bool {
    allowed(settings, "Write", path, main, Path::new("/h"))
}

/// `path` is denied to the write tools AND listed in sandbox `denyWrite`.
fn denied_in_both_layers(settings: &serde_json::Value, main: &Path, path: &Path) -> bool {
    let entry = sandbox_allow_write_entries(&[path.to_path_buf()]).remove(0);
    let deny_write = settings["sandbox"]["filesystem"]["denyWrite"].as_array();
    !writable(settings, main, path)
        && deny_write.is_some_and(|e| e.contains(&serde_json::Value::String(entry)))
}

#[test]
fn bug_2911_contained_settings_deny_claude_settings_hooks_and_mcp() {
    let (_tmp, main) = fixture("{}");
    let settings = launch(&main).unwrap();
    assert!(writable(&settings, &main, &main.join("src/a.rs")));
    for root in contained_write_roots(&main) {
        for name in [
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks",
            ".mcp.json",
        ] {
            let path = root.join(name);
            assert!(
                denied_in_both_layers(&settings, &main, &path),
                "{}",
                path.display()
            );
        }
        assert!(!writable(
            &settings,
            &main,
            &root.join(".claude/hooks/new.sh")
        ));
    }
}

#[cfg(unix)]
#[test]
fn bug_2911_symlinked_settings_and_hook_targets_denied() {
    let hook = r#""\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/x.sh claude""#;
    let (_tmp, main) = fixture(&format!(
        r#"{{"hooks":{{"Stop":[{{"hooks":[{{"command":{hook}}}]}}]}}}}"#
    ));
    std::fs::write(main.join("templates/hooks/x.sh"), "#!/bin/sh\n").unwrap();
    let link =
        |target: &str, name: &str| std::os::unix::fs::symlink(target, main.join(name)).unwrap();
    link("../templates/settings.json", ".claude/settings.json");
    link("../../templates/hooks/x.sh", ".claude/hooks/x.sh");
    let settings = launch(&main).unwrap();
    for target in ["templates/settings.json", "templates/hooks/x.sh"] {
        assert!(
            denied_in_both_layers(&settings, &main, &main.join(target)),
            "{target}: {settings:#}"
        );
    }
    assert!(writable(&settings, &main, &main.join("templates/a.md")));
}

#[cfg(unix)]
#[test]
fn bug_2911_unreadable_settings_refuses_contained_launch() {
    let hook = |c: &str| format!(r#"{{"hooks":{{"Stop":[{{"hooks":[{{"command":"{c}"}}]}}]}}}}"#);
    let (expansion, escape, dangling) =
        (hook("$(cat /x) run"), hook("a\\\\ b.sh"), hook("./gone.sh"));
    for (label, body) in [
        ("not json", Some("{ not json")),
        ("a directory", None),
        ("expansion", Some(&*expansion)),
        ("backslash", Some(&*escape)),
        ("dangling hook link", Some(&*dangling)),
    ] {
        let (_tmp, main) = fixture("{}");
        std::os::unix::fs::symlink("templates/missing.sh", main.join("gone.sh")).unwrap();
        let file = main.join(".claude/settings.local.json");
        match body {
            Some(body) => std::fs::write(&file, body).unwrap(),
            None => std::fs::create_dir(&file).unwrap(),
        }
        let error = format!("{:#}", launch(&main).expect_err(label));
        let names_file = error.contains(&*file.to_string_lossy());
        assert!(
            error.contains("contained launch refused") && names_file,
            "{label}: {error}"
        );
    }
}

#[test]
fn bug_2911_hook_outside_roots_not_denied() {
    let commands = r#"[{"command":"aida hook stop 2>/dev/null"},{"command":"/usr/bin/true"}]"#;
    let (_tmp, main) = fixture(&format!(
        r#"{{"hooks":{{"Stop":[{{"hooks":{commands}}}]}}}}"#
    ));
    std::fs::copy(
        main.join("templates/settings.json"),
        main.join(".claude/settings.json"),
    )
    .unwrap();
    let paths = claude_config_deny_paths(&contained_write_roots(&main)).unwrap();
    assert!(paths.iter().all(|p| p.starts_with(&main)), "{paths:?}");
    assert!(!launch(&main).unwrap().to_string().contains("/usr/bin/true"));
}

/// `<tmp>/link/proj`, after writing a `command` hook to settings.local.json.
fn linked_with_hook(main: &Path, command: &str) -> PathBuf {
    let hook = format!(r#"{{"hooks":{{"Stop":[{{"hooks":[{{"command":{command:?}}}]}}]}}}}"#);
    std::fs::write(main.join(".claude/settings.local.json"), hook).unwrap();
    main.parent().unwrap().parent().unwrap().join("link/proj")
}

/// The exact `Edit` deny rules for `path` and its exact sandbox `denyWrite`
/// entry are both present.
fn exact_denies(settings: &serde_json::Value, path: &Path) -> bool {
    let has = |list: &serde_json::Value, entry: String| {
        list.as_array()
            .is_some_and(|l| l.contains(&serde_json::Value::String(entry)))
    };
    let entry = sandbox_allow_write_entries(&[path.to_path_buf()]).remove(0);
    path_deny_rules(path)
        .into_iter()
        .all(|rule| has(&settings["permissions"]["deny"], rule))
        && has(&settings["sandbox"]["filesystem"]["denyWrite"], entry)
}

#[cfg(unix)]
#[test]
fn bug_2911_distinct_root_spellings_get_exact_denies_in_both_layers() {
    let (_tmp, main) = fixture("{}");
    std::fs::create_dir_all(main.join("scripts")).unwrap();
    std::fs::write(main.join("scripts/h.sh"), "#!/bin/sh\n").unwrap();
    let original = linked_with_hook(&main, "\"$CLAUDE_PROJECT_DIR\"/scripts/h.sh");
    let roots = contained_write_roots(&original);
    assert_eq!(roots, [original.clone(), main.clone()]);
    let settings = launch(&original).unwrap();
    for root in &roots {
        assert!(writable(&settings, &original, &root.join("src/a.rs")));
        for name in [
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks",
            ".mcp.json",
            "scripts/h.sh",
        ] {
            let path = root.join(name);
            assert!(exact_denies(&settings, &path), "{}", path.display());
        }
    }
}

#[cfg(unix)]
#[test]
fn bug_2911_parent_dir_hook_spelling_denied_by_canonical_form() {
    let (_tmp, main) = fixture("{}");
    std::fs::write(main.join("templates/hooks/y.sh"), "#!/bin/sh\n").unwrap();
    let original = linked_with_hook(&main, "./.claude/../templates/hooks/y.sh");
    let settings = launch(&original).unwrap();
    for root in contained_write_roots(&original) {
        assert!(writable(&settings, &original, &root.join("src/a.rs")));
        let hook = root.join("templates/hooks/y.sh");
        assert!(exact_denies(&settings, &hook), "{}", hook.display());
    }
    // A `..` spelling of a missing hook has no verified rule spelling.
    linked_with_hook(&main, "./.claude/../templates/hooks/missing.sh");
    let error = format!("{:#}", launch(&original).unwrap_err());
    let named = error.contains("/.claude/../templates/hooks/missing.sh");
    assert!(
        named && error.contains("cannot express a hook path"),
        "{error}"
    );
}

#[cfg(unix)]
#[test]
fn bug_2911_fifo_or_oversized_settings_refuses_without_blocking() {
    for (label, reason) in [("fifo", "not a regular file"), ("big", "256 KiB")] {
        let (_tmp, main) = fixture("{}");
        let file = main.join(".claude/settings.local.json");
        if label == "fifo" {
            let made = std::process::Command::new("mkfifo").arg(&file).status();
            assert!(made.unwrap().success());
        } else {
            std::fs::write(&file, format!(r#"{{"a":"{}"}}"#, "x".repeat(300 * 1024))).unwrap();
        }
        // Watchdog: a blocking open fails the test in 30s instead of hanging.
        let (send, recv) = std::sync::mpsc::channel();
        let seat = main.clone();
        std::thread::spawn(move || send.send(launch(&seat).map(|_| ())));
        let done = recv.recv_timeout(std::time::Duration::from_secs(30));
        let error = format!("{:#}", done.expect("launch blocked").expect_err(label));
        let names_file = error.contains(&*file.to_string_lossy());
        assert!(names_file && error.contains(reason), "{label}: {error}");
    }
}

#[test]
fn bug_2911_project_dir_data_argument_is_not_denied() {
    let (_tmp, main) = fixture("{}");
    linked_with_hook(&main, "aida hook stop --dir \"$CLAUDE_PROJECT_DIR\" ./src");
    std::fs::create_dir_all(main.join("src")).unwrap();
    let settings = launch(&main).unwrap();
    assert!(
        writable(&settings, &main, &main.join("src/a.rs")),
        "{settings:#}"
    );
    let paths = claude_config_deny_paths(&contained_write_roots(&main)).unwrap();
    assert!(!paths
        .iter()
        .any(|p| p.is_dir() && !p.ends_with(".claude/hooks")));
}

#[cfg(unix)]
#[test]
fn bug_2911_unexpressible_alias_denied_by_canonical_target() {
    let (_tmp, main) = fixture("{}");
    std::fs::write(main.join("templates/hooks/x.sh"), "#!/bin/sh\n").unwrap();
    let alias = main.join(".claude/hooks/a[1].sh");
    std::os::unix::fs::symlink("../../templates/hooks/x.sh", &alias).unwrap();
    linked_with_hook(&main, "\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/a[1].sh");
    let settings = launch(&main).unwrap();
    let target = main.join("templates/hooks/x.sh");
    assert!(exact_denies(&settings, &target), "{settings:#}");
    assert!(!writable(&settings, &main, &alias));
    assert!(writable(&settings, &main, &main.join("src/a.rs")));
}
