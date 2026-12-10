//! BUG-2911: a contained Claude seat cannot write its settings, hooks
//! directory or MCP config, denied by fixed path (and canonical target).
//! trace:BUG-2911 | ai:claude

use super::evaluator::allowed;
use super::*;
use crate::seat_clone::launcher_main;
use crate::session::contained_settings_json_with_boundary as with_boundary;
use crate::session::{claude_contained_settings_json, contained_write_set};
use serde_json::Value as Json;
use std::path::{Path, PathBuf};

/// A `git init` checkout with an empty `.claude/hooks`, set up by `setup`.
fn fixture(setup: impl Fn(&Path)) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let main = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
    std::fs::create_dir_all(main.join(".claude/hooks")).unwrap();
    let git = crate::test_git::git_command()
        .args(["init", "-q"])
        .current_dir(&main)
        .output();
    assert!(git.unwrap().status.success());
    setup(&main);
    (tmp, main)
}

/// The launch settings for `main`, and the allow list main's code builds for
/// it (the same write set without the BUG-2911 denies).
fn launch(main: &Path) -> (anyhow::Result<Json>, Json) {
    let (launcher, roots) = (launcher_main(), contained_write_roots(main));
    let host = launcher.as_deref();
    let set = contained_write_set(host, &roots).unwrap();
    let (grant, deny) = (&set.grant_paths, &set.deny_paths);
    let main_json = with_boundary(host, &[], false, &roots, grant, deny);
    let parse = |json: &str| serde_json::from_str::<Json>(json).unwrap();
    let settings = claude_contained_settings_json(host, &roots).map(|j| parse(&j));
    (settings, parse(&main_json)["permissions"]["allow"].clone())
}

fn writable(settings: &Json, main: &Path, path: &Path) -> bool {
    allowed(settings, "Write", path, main, Path::new("/h"))
}

/// `path` is denied to the write tools AND `layer` is in sandbox `denyWrite`.
fn assert_denied(settings: &Json, main: &Path, path: &Path, layer: &Path) {
    let entry = Json::String(sandbox_allow_write_entries(&[layer.to_path_buf()]).remove(0));
    let deny_write = settings["sandbox"]["filesystem"]["denyWrite"].as_array();
    assert!(!writable(settings, main, path), "{path:?}: {settings:#}");
    assert!(
        deny_write.is_some_and(|e| e.contains(&entry)),
        "{layer:?}: {settings:#}"
    );
}

/// `name` (sandbox entry `layer`) is denied in both layers, while a source edit
/// stays allowed under main's unchanged allow list.
fn assert_fixed_path_denied(name: &str, layer: &str, setup: impl Fn(&Path)) {
    let (_tmp, main) = fixture(setup);
    let (settings, main_allow) = launch(&main);
    let settings = settings.unwrap();
    assert_denied(&settings, &main, &main.join(name), &main.join(layer));
    assert!(writable(&settings, &main, &main.join("src/a.rs")));
    assert_eq!(settings["permissions"]["allow"], main_allow);
}

#[test]
fn bug_2911_settings_json_denied_even_when_missing() {
    let other = ".claude/settings.team.json";
    let setup = |main: &Path| std::fs::write(main.join(other), "{}").unwrap();
    assert_fixed_path_denied(".claude/settings.json", ".claude/settings.json", setup);
    // Every existing `.claude/settings*.json` is denied too.
    assert_fixed_path_denied(other, other, setup);
}

#[test]
fn bug_2911_settings_local_json_denied_even_when_missing() {
    let name = ".claude/settings.local.json";
    assert_fixed_path_denied(name, name, |_| {});
}

#[test]
fn bug_2911_hooks_directory_denied_recursively() {
    assert_fixed_path_denied(".claude/hooks/x.sh", ".claude/hooks", |main| {
        std::fs::write(main.join(".claude/hooks/x.sh"), "#!/bin/sh\n").unwrap();
    });
}

#[test]
fn bug_2911_mcp_json_denied() {
    assert_fixed_path_denied(".mcp.json", ".mcp.json", |_| {});
}

#[cfg(unix)]
#[test]
fn bug_2911_alias_and_canonical_target_both_denied() {
    let (_tmp, main) = fixture(|main| {
        std::fs::rename(main.join(".claude"), main.join("cfg")).unwrap();
        std::fs::write(main.join("cfg/settings.json"), "{}").unwrap();
        std::os::unix::fs::symlink("cfg", main.join(".claude")).unwrap();
    });
    let (settings, main_allow) = launch(&main);
    let settings = settings.unwrap();
    for name in ["settings.json", "hooks"] {
        for path in [main.join(".claude").join(name), main.join("cfg").join(name)] {
            assert_denied(&settings, &main, &path, &path);
        }
    }
    assert_eq!(settings["permissions"]["allow"], main_allow);
}

#[cfg(unix)]
#[test]
fn bug_2911_unexpressible_or_dangling_target_refuses_launch() {
    for (link, target, named, why) in [
        (".mcp.json", "c[1].json", "c[1].json", "express a deny"),
        (".mcp.json", "gone.json", ".mcp.json", "cannot resolve"),
    ] {
        let (_tmp, main) = fixture(|main| {
            std::fs::write(main.join("c[1].json"), "{}").unwrap();
            std::os::unix::fs::symlink(target, main.join(link)).unwrap();
        });
        // The launch fails: no settings, so no grant set, are produced.
        let error = format!("{:#}", launch(&main).0.expect_err(link));
        let named = main.join(named).display().to_string();
        let refused = error.starts_with("contained launch refused: ");
        assert!(refused && error.contains(why), "{error}");
        assert!(error.contains(&named), "{error}");
    }
}

#[cfg(unix)]
#[test]
fn bug_2911_every_write_root_spelling_denied_in_both_layers() {
    let team = ".claude/settings.team.json";
    let (tmp, main) = fixture(|main| std::fs::write(main.join(team), "{}").unwrap());
    let link = std::fs::canonicalize(tmp.path()).unwrap().join("link");
    std::os::unix::fs::symlink(&main, &link).unwrap();
    let roots = contained_write_roots(&link);
    assert_eq!(roots, [link.clone(), main.clone()]);
    let settings = launch(&link).0.unwrap();
    let names = [".claude/settings.json", ".claude/settings.local.json", team];
    for root in &roots {
        for name in names.into_iter().chain([".claude/hooks", ".mcp.json"]) {
            assert_denied(&settings, &main, &root.join(name), &root.join(name));
        }
    }
}

#[test]
fn bug_2911_settings_named_directory_stays_writable_in_both_layers() {
    let fixtures = ".claude/settings.fixtures.json";
    let (_tmp, main) = fixture(|main| {
        std::fs::create_dir(main.join(fixtures)).unwrap();
        std::fs::write(main.join(fixtures).join("a.json"), "{}").unwrap();
    });
    let (settings, file) = (launch(&main).0.unwrap(), main.join(fixtures).join("a.json"));
    assert!(writable(&settings, &main, &file), "{settings:#}");
    let entry = sandbox_allow_write_entries(&[file]).remove(0);
    let deny = settings["sandbox"]["filesystem"]["denyWrite"].as_array();
    let covers = |e: &Json| entry.starts_with(e.as_str().unwrap());
    assert!(!deny.unwrap().iter().any(covers), "{settings:#}");
}

#[cfg(unix)]
#[test]
fn bug_2911_fixed_name_of_wrong_kind_refuses_launch() {
    for (name, found, want) in [
        (".claude/settings.json", "directory", "regular file"),
        (".mcp.json", "directory", "regular file"),
        (".claude/hooks", "regular file", "directory"),
    ] {
        let (_tmp, main) = fixture(|main| {
            let path = main.join(name);
            match (name, found) {
                (".mcp.json", _) => std::os::unix::fs::symlink(".claude", &path),
                (_, "directory") => std::fs::create_dir(&path),
                _ => std::fs::remove_dir(&path).and_then(|()| std::fs::write(&path, "")),
            }
            .unwrap()
        });
        let error = format!("{:#}", launch(&main).0.expect_err(name));
        let path = main.join(name);
        let why = format!("{} is a {found}, expected a {want}", path.display());
        assert!(error.contains(&format!("launch refused: {why}")), "{error}");
    }
}

#[test]
fn bug_2911_discovered_settings_inventory_capped_at_64() {
    for n in [64, 65] {
        let (_tmp, main) = fixture(|main| {
            for i in 0..n {
                std::fs::write(main.join(format!(".claude/settings.n{i}.json")), "{}").unwrap();
            }
        });
        let error = launch(&main).0.err().map(|e| format!("{e:#}"));
        let refusal = "too many Claude settings files to deny (65, limit 64";
        let refused = error.as_deref().map(|e| e.contains(refusal));
        assert_eq!(refused, (n == 65).then_some(true), "{error:?}");
    }
}

/// Slice 2: `.claude/settings.json` running `commands` as hooks.
fn write_hooks(main: &Path, commands: &[&str]) {
    let hooks: Vec<Json> = commands
        .iter()
        .map(|c| serde_json::json!({"command": c}))
        .collect();
    let settings = serde_json::json!({"hooks": {"PreToolUse": [{"hooks": hooks}]}});
    std::fs::write(main.join(".claude/settings.json"), settings.to_string()).unwrap();
}

#[cfg(unix)]
#[test]
fn bug_2911_grammar_accepts_template_forms_and_denies_canonical_scripts() {
    let names = ["g1.sh", "q.sh", "b.sh", "p.py"];
    let (_tmp, main) = fixture(|main| {
        std::fs::create_dir(main.join("tmpl")).unwrap();
        for name in names.iter().chain(&["other.sh"]) {
            std::fs::write(main.join("tmpl").join(name), "").unwrap();
            let link = main.join(".claude/hooks").join(name);
            std::os::unix::fs::symlink(Path::new("../../tmpl").join(name), link).unwrap();
        }
        write_hooks(
            main,
            &[
                "$CLAUDE_PROJECT_DIR/.claude/hooks/g1.sh",
                "\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/q.sh claude",
                "bash ${CLAUDE_PROJECT_DIR}/.claude/hooks/b.sh",
                "python3 \"${CLAUDE_PROJECT_DIR}/.claude/hooks/p.py\" x",
                "aida hook notice",
                "/usr/bin/true",
            ],
        );
    });
    let (settings, main_allow) = launch(&main);
    let settings = settings.unwrap();
    for name in names {
        let canonical = main.join("tmpl").join(name);
        assert_denied(&settings, &main, &canonical, &canonical);
    }
    assert!(writable(&settings, &main, &main.join("tmpl/other.sh")));
    assert!(writable(&settings, &main, &main.join("src/a.rs")));
    assert_eq!(settings["permissions"]["allow"], main_allow);
}

#[test]
fn bug_2911_grammar_refuses_every_other_form() {
    let root = Path::new("/r/proj");
    for command in [
        "x.sh",
        "./x.sh",
        ".claude/hooks/x.sh",
        "bash x.sh",
        "bash -c 'echo'",
        "python3 -m m",
        "bash",
        "A=1 $CLAUDE_PROJECT_DIR/x.sh",
        "$CLAUDE_PROJECT_DIR/x.sh 2>/dev/null",
        "$CLAUDE_PROJECT_DIR/*.sh",
        "cd sub && $CLAUDE_PROJECT_DIR/x.sh",
        "make",
        "$CLAUDE_PROJECT_DIR/x.sh ../y",
        "$CLAUDE_PROJECT_DIRX/x.sh",
        "/a/$CLAUDE_PROJECT_DIR",
        "$HOME/x.sh",
        "~/x.sh",
        "`x`",
        "/a/x.sh \"open",
        "/a/x\\ y.sh",
        "/a/x.sh\n/b.sh",
        "node /a/x.js",
        "aida x > /a/y",
        // Review r6: an absolute interpreter is not a rooted script.
        "/bin/bash x.sh",
        "/usr/bin/env bash x.sh",
        "/usr/bin/python3 x.py",
        "/bin/sh -c 'sh x.sh'",
        "/usr/bin/env",
        "/usr/local/bin/tool x",
        "$CLAUDE_PROJECT_DIR/../tool x",
        "bash /usr/local/bin/tool x",
        // r2: each half alone; trace:BUG-2911 | ai:claude
        "/bin/bash",
        "/opt/tool x.sh",
    ] {
        let result = hook_command_script(command, root);
        assert!(result.is_err(), "{command:?} accepted: {result:?}");
    }
    let script = hook_command_script("'$CLAUDE_PROJECT_DIR'/x.sh", root);
    assert_eq!(
        script,
        Err("`$` is not accepted".into()),
        "single quotes keep `$` literal"
    );
    let (_tmp, main) = fixture(|main| write_hooks(main, &["bash x.sh"]));
    let error = format!("{:#}", launch(&main).0.unwrap_err());
    let file = main.join(".claude/settings.json").display().to_string();
    let named = format!("outside the accepted grammar in {file}: bash x.sh: ");
    assert!(
        error.starts_with("contained launch refused: ") && error.contains(&named),
        "{error}"
    );
}

#[test]
fn bug_2911_hook_running_a_directory_or_malformed_settings_refuses_launch() {
    for (settings, why) in [
        (
            r#"{"hooks": {"Stop": [{"hooks": [{"command": "$CLAUDE_PROJECT_DIR"}]}]}}"#,
            "runs a directory",
        ),
        (r#"{"hooks": {"Stop": {"hooks": []}}}"#, "invalid type"),
    ] {
        let (_tmp, main) =
            fixture(|main| std::fs::write(main.join(".claude/settings.json"), settings).unwrap());
        let error = format!("{:#}", launch(&main).0.unwrap_err());
        assert!(
            error.starts_with("contained launch refused: ") && error.contains(why),
            "{error}"
        );
    }
}

#[cfg(unix)]
#[test]
fn bug_2911_hook_resolving_to_an_interpreter_refuses_launch() {
    // r2: each row has one reason: an interpreter without arguments, or a
    // non-interpreter outside every root with them. trace:BUG-2911 | ai:claude
    for (target, args) in [
        ("/usr/bin/env", " bash x.sh"),
        ("/bin/bash", ""),
        ("/usr/bin/true", " x"),
    ] {
        let (_tmp, main) = fixture(|main| {
            let link = main.join(".claude/hooks/run.sh");
            std::os::unix::fs::symlink(target, link).unwrap();
            let command = format!("$CLAUDE_PROJECT_DIR/.claude/hooks/run.sh{args}");
            write_hooks(main, &[&command]);
        });
        let error = format!("{:#}", launch(&main).0.expect_err(target));
        assert!(
            error.contains("as an interpreter or with arguments"),
            "{error}"
        );
    }
}
