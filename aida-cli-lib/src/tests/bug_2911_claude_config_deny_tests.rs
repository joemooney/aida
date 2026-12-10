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
