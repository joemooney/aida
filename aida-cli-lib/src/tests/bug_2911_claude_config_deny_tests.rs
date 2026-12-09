//! BUG-2911: a contained Claude seat cannot write the Claude Code settings,
//! hooks or MCP config that run on the host, nor the files they resolve to.
//! trace:BUG-2911 | ai:claude

use super::evaluator::allowed;
use super::*;
use std::path::{Path, PathBuf};

/// A `git init` main checkout with `.claude/settings.json` holding `settings`.
fn fixture(settings: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let main = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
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
