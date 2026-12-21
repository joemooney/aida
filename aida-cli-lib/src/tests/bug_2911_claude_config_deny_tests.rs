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
    // Both compositions read XDG_RUNTIME_DIR, which sibling tests pin under
    // the env lock. trace:BUG-2911 | ai:claude
    let _env = crate::test_env::env_lock();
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

/// `path` is denied to the write tools AND `layer` is in sandbox `denyWrite`,
/// or else an ancestor of `layer` named `.claude` is, with that whole folder
/// closed to writes. trace:BUG-2978 | ai:claude
fn assert_denied(settings: &Json, main: &Path, path: &Path, layer: &Path) {
    let deny_write = settings["sandbox"]["filesystem"]["denyWrite"].as_array();
    let listed = |p: &Path| {
        let entry = Json::String(sandbox_allow_write_entries(&[p.to_path_buf()]).remove(0));
        deny_write.is_some_and(|e| e.contains(&entry))
    };
    assert!(!writable(settings, main, path), "{path:?}: {settings:#}");
    let claude = |a: &Path| a == layer || a.file_name() == Some(".claude".as_ref());
    let folder = layer.ancestors().find(|a| claude(a) && listed(a));
    assert!(folder.is_some(), "{layer:?}: {settings:#}");
    if let Some(f) = folder.filter(|f| *f != layer) {
        let probe = f.join("aida-probe.new");
        assert!(!writable(settings, main, &probe), "{probe:?}");
    }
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
        // BUG-2978: the folder entry, by a file no named rule covers.
        // trace:BUG-2978 | ai:claude
        let file = root.join(".claude/x.md");
        assert_denied(&settings, &main, &file, &root.join(".claude"));
    }
}

/// BUG-2978 reverses this BUG-2911 case: a settings-named directory is denied
/// by the folder rule, and the launch is not refused. trace:BUG-2978 | ai:claude
#[test]
fn bug_2978_settings_named_directory_denied_by_the_folder_rule() {
    let fixtures = ".claude/settings.fixtures.json";
    let (_tmp, main) = fixture(|main| {
        std::fs::create_dir(main.join(fixtures)).unwrap();
        std::fs::write(main.join(fixtures).join("a.json"), "{}").unwrap();
    });
    let (settings, file) = (launch(&main).0.unwrap(), main.join(fixtures).join("a.json"));
    assert_denied(&settings, &main, &file, &main.join(".claude"));
}

// BUG-2978: the whole `.claude` folder of each write root is closed to edits.
// trace:BUG-2978 | ai:claude
#[test]
fn bug_2978_unnamed_file_under_claude_denied_in_both_layers() {
    assert_fixed_path_denied(".claude/x.md", ".claude", |main| {
        std::fs::write(main.join(".claude/x.md"), "x\n").unwrap();
    });
}

#[test]
fn bug_2978_claude_folder_denied_even_when_missing() {
    assert_fixed_path_denied(".claude/x.md", ".claude", |main| {
        std::fs::remove_dir_all(main.join(".claude")).unwrap();
    });
}

#[cfg(unix)]
#[test]
fn bug_2978_plain_file_claude_refuses_launch() {
    let (_tmp, main) = fixture(|main| {
        std::fs::remove_dir_all(main.join(".claude")).unwrap();
        std::fs::write(main.join(".claude"), "").unwrap();
    });
    let error = format!("{:#}", launch(&main).0.unwrap_err());
    let why = format!("{}/.claude is a regular file", main.display());
    assert!(error.contains(&why), "{error}");
}

#[cfg(unix)]
#[test]
fn bug_2978_worktree_below_claude_folder_launches_alone_and_refuses_beside_it() {
    let refusal = "lies inside the .claude folder";
    let (_tmp, main) = fixture(|_| {});
    let x = main.join(".claude/worktrees/x");
    std::fs::create_dir_all(&x).unwrap();
    let settings = launch(&x).0.unwrap();
    assert!(writable(&settings, &x, &x.join("src/a.rs")), "{settings:#}");
    assert_denied(&settings, &x, &x.join(".claude/x.md"), &x.join(".claude"));
    let error = claude_config_deny_paths(&[main.clone(), x]).unwrap_err();
    assert!(format!("{error:#}").contains(refusal), "{error:#}");
}

/// A linked `.claude` folder is refused at launch, for every root. trace:BUG-2978 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2978_linked_claude_folder_refuses_launch() {
    let linked = |target: &'static str| {
        fixture(move |main| {
            std::fs::rename(main.join(".claude"), main.join("cfg")).unwrap();
            std::fs::create_dir(main.join("d[1]")).unwrap();
            std::os::unix::fs::symlink(target, main.join(".claude")).unwrap();
        })
    };
    let why = |main: &Path| format!("{}/.claude is a link", main.display());
    for target in ["cfg", "d[1]", "gone", ".."] {
        let (_tmp, main) = linked(target);
        let error = format!("{:#}", launch(&main).0.expect_err(target));
        assert!(error.contains(&why(&main)), "{target}: {error}");
    }
    let ((_a, first), (_b, second)) = (fixture(|_| {}), linked("cfg"));
    let error = claude_config_deny_paths(&[first, second.clone()]).unwrap_err();
    assert!(format!("{error:#}").contains(&why(&second)), "{error:#}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_2978_seat_clone_claude_folder_denied_in_both_layers() {
    use crate::seat_clone::bwrap_tests::linux::{fixture, launch_clone_seat, settings_for};
    let fx = fixture();
    let clone = launch_clone_seat(&fx);
    let settings = settings_for(&fx.main, &clone);
    let dir = clone.join(".claude");
    assert_denied(&settings, &clone, &dir.join("x.md"), &dir);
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

/// A name no deny rule can express is refused before the folder rule applies,
/// in a real `.claude` folder. trace:BUG-2978 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2978_unexpressible_path_below_the_folder_refuses_launch() {
    let why = |p: &Path| format!("cannot express a deny rule for {} (a glob", p.display());
    let team = ".claude/settings[team].json";
    let (_tmp, main) = fixture(|main| std::fs::write(main.join(team), "{}").unwrap());
    let error = format!("{:#}", launch(&main).0.unwrap_err());
    let refused = error.starts_with("contained launch refused: ");
    assert!(refused && error.contains(&why(&main.join(team))), "{error}");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("d[1]/proj");
    std::fs::create_dir_all(root.join(".claude")).unwrap();
    let error = claude_config_deny_paths(std::slice::from_ref(&root)).unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains(&why(&root.join(".claude"))), "{error}");
}

/// A root of 240 bytes below a fresh temp directory, whatever its length.
/// trace:BUG-2978 | ai:claude
fn root_of_240_bytes() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let filler = 240usize.saturating_sub(base.as_os_str().len() + 1).max(1);
    let root = base.join("r".repeat(filler));
    (tmp, root)
}

/// The folder entry replaces the settings files below it: a list that filled
/// the budget before is two entries now. trace:BUG-2978 | ai:claude
#[test]
fn bug_2978_folder_rule_leaves_the_settings_budget_alone() {
    let (_tmp, root) = root_of_240_bytes();
    let dir = root.join(".claude");
    std::fs::create_dir_all(&dir).unwrap();
    let cost = |p: &Path| 3 * p.as_os_str().len() + 20;
    let fixed = ["settings.json", "settings.local.json", "hooks"].map(|n| dir.join(n));
    let mut left =
        65536 - fixed.iter().map(|p| cost(p)).sum::<usize>() - cost(&root.join(".mcp.json"));
    // Each file costs 3 * (`dir/` + its name) + 20: spread the rest over the names.
    left -= 64 * (3 * (dir.as_os_str().len() + 1) + 20);
    let (base, extra) = ((left / 3) / 64, (left / 3) % 64);
    let name = |i: usize, len: usize| format!("settings{i:0>w$}.json", w = len - 13);
    let files: Vec<PathBuf> = (0..64)
        .map(|i| dir.join(name(i, base + usize::from(i < extra))))
        .collect();
    files.iter().for_each(|f| std::fs::write(f, "{}").unwrap());
    let denied = claude_config_deny_paths(std::slice::from_ref(&root)).unwrap();
    assert_eq!(denied, [dir, root.join(".mcp.json")]);
}

/// Targets outside the folder (`.claude-files` only shares its text) and a hook
/// path through a link inside it stay listed and count. trace:BUG-2978 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2978_targets_outside_the_folder_stay_and_count() {
    let (_tmp, root) = root_of_240_bytes();
    let (dir, out) = (root.join(".claude"), root.join(".claude-files"));
    [&dir, &out].map(|d| std::fs::create_dir_all(d).unwrap());
    let cost = |p: &Path| 3 * p.as_os_str().len() + 20;
    let mut left = 65536 - cost(&dir) - cost(&root.join(".mcp.json"));
    left -= 64 * (3 * (out.as_os_str().len() + 1) + 20);
    let (base, extra) = ((left / 3) / 64, (left / 3) % 64);
    let name = |i: usize, len: usize| format!("t{i:0>w$}", w = len - 1);
    let link = |i: usize| dir.join(format!("settings{i:02}.json"));
    let targets: Vec<PathBuf> = (0..64)
        .map(|i| out.join(name(i, base + usize::from(i < extra))))
        .collect();
    for (i, t) in targets.iter().enumerate() {
        std::fs::write(t, "{}").unwrap();
        std::os::unix::fs::symlink(t, link(i)).unwrap();
    }
    let denied = claude_config_deny_paths(std::slice::from_ref(&root)).unwrap();
    assert!(targets.iter().all(|t| denied.contains(t)), "{denied:?}");
    assert!((0..64).all(|i| !denied.contains(&link(i))), "{denied:?}");
    let longer = out.join(name(63, base + 1));
    std::fs::rename(&targets[63], &longer).unwrap();
    std::fs::remove_file(link(63)).unwrap();
    std::os::unix::fs::symlink(&longer, link(63)).unwrap();
    let error = claude_config_deny_paths(std::slice::from_ref(&root)).unwrap_err();
    assert!(format!("{error:#}").contains("limit 65536"), "{error:#}");
    // A hook path through a linked folder inside `.claude` keeps its own rule.
    std::fs::remove_file(link(63)).unwrap();
    [root.join("tmpl"), dir.join("hooks")].map(|d| std::fs::create_dir_all(d).unwrap());
    std::os::unix::fs::symlink("../../tmpl", dir.join("hooks/ext")).unwrap();
    write_hooks(&root, &["$CLAUDE_PROJECT_DIR/.claude/hooks/ext/later.sh"]);
    let denied = claude_config_deny_paths(&[root]).unwrap();
    let later = dir.join("hooks/ext/later.sh");
    assert!(denied.contains(&later), "{denied:?}");
}

/// The final settings argument (JSON escapes too) fits. trace:BUG-2978 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2978_settings_argument_fits_with_a_long_root() {
    let tmp = tempfile::tempdir().unwrap();
    let mut main = std::fs::canonicalize(tmp.path()).unwrap();
    while main.as_os_str().len() < 1900 {
        main.push("\"".repeat(200));
    }
    main.push("proj");
    std::fs::create_dir_all(main.join(".claude")).unwrap();
    let git = crate::test_git::git_command()
        .args(["init", "-q"])
        .current_dir(&main)
        .status();
    assert!(git.unwrap().success());
    let settings = launch(&main).0.unwrap().to_string();
    let (root, arg) = (main.as_os_str().len(), settings.len());
    assert!(arg < 128 * 1024, "root {root} bytes, argument {arg} bytes");
}

/// A missing `.claude` is denied under every root spelling, not only the
/// first. trace:BUG-2978 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2978_missing_folder_denied_for_every_root_spelling() {
    let (tmp, main) = fixture(|main| std::fs::remove_dir_all(main.join(".claude")).unwrap());
    let link = std::fs::canonicalize(tmp.path()).unwrap().join("link");
    std::os::unix::fs::symlink(&main, &link).unwrap();
    let roots = contained_write_roots(&link);
    assert_eq!(roots, [link.clone(), main.clone()]);
    assert!(!main.join(".claude").exists());
    let settings = launch(&link).0.unwrap();
    for root in &roots {
        assert_exact_denies(&settings, &main, &root.join(".claude"));
    }
}

/// The hook grammar for a launch whose only write root is `root`.
/// trace:BUG-2911 | ai:claude
fn hook_command_script(command: &str, root: &Path) -> Result<Option<(PathBuf, bool)>, String> {
    crate::contained_boundary::hook_command_script(command, root, &[root.to_path_buf()])
}

/// Slice 2: `.claude/settings.json` running `commands` as hooks.
fn write_hooks(main: &Path, commands: &[&str]) {
    write_hooks_in(main, "settings.json", commands);
}

/// `.claude/<file>` running `commands` as hooks. trace:BUG-2911 | ai:claude
fn write_hooks_in(main: &Path, file: &str, commands: &[&str]) {
    let hooks: Vec<Json> = commands
        .iter()
        .map(|c| serde_json::json!({"command": c}))
        .collect();
    let settings = serde_json::json!({"hooks": {"PreToolUse": [{"hooks": hooks}]}});
    std::fs::write(main.join(".claude").join(file), settings.to_string()).unwrap();
}

/// `path` carries exactly its own `Edit` deny rules and its own sandbox
/// `denyWrite` entry (both layers). trace:BUG-2911 | ai:claude
fn assert_exact_denies(settings: &Json, main: &Path, path: &Path) {
    let deny = settings["permissions"]["deny"].as_array().unwrap();
    let rules = crate::contained_boundary::path_deny_rules(path);
    assert_eq!(rules.len(), 2, "{path:?}");
    for rule in rules {
        assert!(
            deny.contains(&Json::String(rule.clone())),
            "{rule}: {settings:#}"
        );
    }
    assert_denied(settings, main, path, path);
}

#[test]
fn bug_2911_hooks_declared_only_in_settings_local_json_are_denied() {
    let (_tmp, main) = fixture(|main| {
        std::fs::create_dir(main.join("tools")).unwrap();
        std::fs::write(main.join("tools/local.sh"), "").unwrap();
        write_hooks_in(
            main,
            "settings.local.json",
            &["$CLAUDE_PROJECT_DIR/tools/local.sh"],
        );
    });
    assert!(!main.join(".claude/settings.json").exists());
    let settings = launch(&main).0.unwrap();
    assert_exact_denies(&settings, &main, &main.join("tools/local.sh"));
    assert!(writable(&settings, &main, &main.join("tools/other.sh")));
}

#[cfg(unix)]
#[test]
fn bug_2911_hook_alias_outside_hooks_directory_denied_with_its_target() {
    let (_tmp, main) = fixture(|main| {
        for dir in ["tmpl", "bin", "sub", "tools"] {
            std::fs::create_dir(main.join(dir)).unwrap();
        }
        std::fs::write(main.join("tmpl/run.sh"), "").unwrap();
        std::os::unix::fs::symlink("../tmpl/run.sh", main.join("bin/run.sh")).unwrap();
        std::fs::write(main.join("tools/up.sh"), "").unwrap();
        let commands = [
            "$CLAUDE_PROJECT_DIR/bin/run.sh",
            // An existing parent-directory spelling: no rule can express it.
            "$CLAUDE_PROJECT_DIR/sub/../tools/up.sh",
        ];
        write_hooks(main, &commands);
    });
    let (settings, main_allow) = launch(&main);
    let settings = settings.unwrap();
    // The expressible alias and its canonical target: both, in both layers.
    assert_exact_denies(&settings, &main, &main.join("bin/run.sh"));
    assert_exact_denies(&settings, &main, &main.join("tmpl/run.sh"));
    // The `..` spelling: only its canonical target is denied.
    assert_exact_denies(&settings, &main, &main.join("tools/up.sh"));
    let deny = settings["permissions"]["deny"].as_array().unwrap();
    let deny_write = settings["sandbox"]["filesystem"]["denyWrite"].as_array();
    let all = deny.iter().chain(deny_write.unwrap());
    let dotted = all.filter_map(Json::as_str).any(|r| r.contains("/sub/"));
    assert!(!dotted, "{settings:#}");
    assert!(writable(&settings, &main, &main.join("sub/a.sh")));
    assert_eq!(settings["permissions"]["allow"], main_allow);
}

#[test]
fn bug_2911_oversized_settings_file_refused_before_it_is_read() {
    let (_tmp, main) = fixture(|main| {
        // Sparse, so only a read that buffers it would cost the bytes.
        let file = std::fs::File::create(main.join(".claude/settings.local.json")).unwrap();
        file.set_len(1 << 36).unwrap();
    });
    let error = format!("{:#}", launch(&main).0.unwrap_err());
    let file = main
        .join(".claude/settings.local.json")
        .display()
        .to_string();
    let named = format!("contained launch refused: cannot read {file} as a regular file");
    assert!(error.contains(&named), "{error}");
    let cap = crate::contained_boundary::HOOK_SETTINGS_MAX_READ;
    let (_tmp, main) = fixture(|main| {
        let pad = " ".repeat(cap as usize - 2);
        std::fs::write(main.join(".claude/settings.json"), format!("{{{pad}}}")).unwrap();
    });
    assert!(launch(&main).0.is_ok(), "a file at the cap is read");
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

/// Each refused shell character on a command accepted without it, so that
/// character is the row's only reason. trace:BUG-2911 | ai:claude
#[test]
fn bug_2911_grammar_refuses_each_shell_character_alone() {
    let root = Path::new("/r/proj");
    for (tail, refused) in [
        (" && make", '&'),
        (" ; make", ';'),
        (" | make", '|'),
        (" `make`", '`'),
        (" <f", '<'),
        (" >f", '>'),
        (" (a", '('),
        (" a)", ')'),
        (" {a", '{'),
        (" a}", '}'),
        (" a?", '?'),
        (" [a", '['),
        (" a\\b", '\\'),
        (" a*", '*'),
        (" $a", '$'),
        ("\nmake", '\n'),
    ] {
        for program in ["$CLAUDE_PROJECT_DIR/x.sh", "aida x"] {
            let command = format!("{program}{tail}");
            let without = format!("{program}{}", tail.replace(refused, ""));
            let accepted = hook_command_script(&without, root);
            assert!(accepted.is_ok(), "{command:?} has a second reason");
            let why = format!("`{}` is not accepted", refused.escape_default());
            assert_eq!(hook_command_script(&command, root), Err(why), "{command:?}");
        }
    }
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

/// A symlinked worktree is a write root under both its spellings: a hook with
/// an argument may name either one. trace:BUG-2911 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2911_hook_with_argument_accepted_under_either_write_root_spelling() {
    let (tmp, main) = fixture(|main| {
        std::fs::create_dir(main.join("tools")).unwrap();
        std::fs::write(main.join("tools/report.sh"), "").unwrap();
    });
    let link = std::fs::canonicalize(tmp.path()).unwrap().join("link");
    std::os::unix::fs::symlink(&main, &link).unwrap();
    assert_eq!(contained_write_roots(&link), [link.clone(), main.clone()]);
    let scripts = [&main, &link].map(|root| root.join("tools/report.sh"));
    let commands = scripts
        .each_ref()
        .map(|s| format!("{} claude", s.display()));
    write_hooks(&main, &commands.each_ref().map(String::as_str));
    let settings = launch(&link).0.unwrap();
    // The canonical target and the expressible alias, each in both layers.
    for script in &scripts {
        assert_exact_denies(&settings, &main, script);
    }
    assert!(writable(&settings, &main, &main.join("tools/other.sh")));
}

/// A program whose literal path is under a write root but which resolves
/// outside every one refuses when given an argument, and only then.
/// trace:BUG-2911 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2911_hook_with_argument_resolving_outside_every_root_refuses_launch() {
    for (args, refuses) in [(" claude", true), ("", false)] {
        let (tmp, main) = fixture(|main| {
            let outside = main.parent().unwrap().join("outside.sh");
            std::fs::write(&outside, "").unwrap();
            std::fs::create_dir(main.join("tools")).unwrap();
            std::os::unix::fs::symlink(&outside, main.join("tools/out.sh")).unwrap();
        });
        let link = std::fs::canonicalize(tmp.path()).unwrap().join("link");
        std::os::unix::fs::symlink(&main, &link).unwrap();
        for root in [&main, &link] {
            let command = format!("{}/tools/out.sh{args}", root.display());
            write_hooks(&main, &[&command]);
            let error = launch(&link).0.err().map(|e| format!("{e:#}"));
            assert_eq!(error.is_some(), refuses, "{command}: {error:?}");
            let why = "with arguments outside every write root";
            assert!(error.is_none_or(|e| e.contains(why)), "{command}");
        }
    }
}

/// A declared hook script that does not exist yet is denied by its literal
/// path, so the seat cannot create it. trace:BUG-2911 | ai:claude
#[test]
fn bug_2911_missing_hook_script_denied_by_its_literal_path() {
    let (_tmp, main) = fixture(|main| {
        std::fs::create_dir(main.join("tools")).unwrap();
        write_hooks(main, &["$CLAUDE_PROJECT_DIR/tools/later.sh"]);
    });
    let script = main.join("tools/later.sh");
    assert!(!script.exists());
    assert_exact_denies(&launch(&main).0.unwrap(), &main, &script);
}

/// A missing script has no canonical target to deny, so one whose path no rule
/// can express refuses the launch. trace:BUG-2911 | ai:claude
#[test]
fn bug_2911_missing_hook_script_with_an_inexpressible_path_refuses_launch() {
    let (_tmp, main) = fixture(|main| {
        for dir in ["sub", "tools"] {
            std::fs::create_dir(main.join(dir)).unwrap();
        }
        write_hooks(main, &["$CLAUDE_PROJECT_DIR/sub/../tools/later.sh"]);
    });
    assert!(!main.join("tools/later.sh").exists());
    let error = format!("{:#}", launch(&main).0.unwrap_err());
    let script = main.join("sub/../tools/later.sh").display().to_string();
    let why = format!("launch refused: cannot express a deny rule for {script} ");
    assert!(error.contains(&why), "{error}");
}

/// An in-root alias of an outside program launches without arguments, and the
/// seat cannot replace the alias. trace:BUG-2911 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2911_in_root_hook_alias_of_an_outside_target_denied() {
    let (_tmp, main) = fixture(|main| {
        let outside = main.parent().unwrap().join("outside.sh");
        std::fs::write(&outside, "").unwrap();
        std::fs::create_dir(main.join("tools")).unwrap();
        std::os::unix::fs::symlink(&outside, main.join("tools/out.sh")).unwrap();
        write_hooks(main, &["$CLAUDE_PROJECT_DIR/tools/out.sh"]);
    });
    let settings = launch(&main).0.unwrap();
    assert_exact_denies(&settings, &main, &main.join("tools/out.sh"));
}

/// A hook path outside every root that resolves inside one: the in-root target
/// is denied. trace:BUG-2911 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2911_outside_hook_path_resolving_in_root_denies_the_target() {
    let (_tmp, main) = fixture(|main| {
        std::fs::create_dir(main.join("tools")).unwrap();
        std::fs::write(main.join("tools/in.sh"), "").unwrap();
        let outside = main.parent().unwrap().join("outside.sh");
        std::os::unix::fs::symlink(main.join("tools/in.sh"), &outside).unwrap();
        write_hooks(main, &[outside.to_str().unwrap()]);
    });
    let settings = launch(&main).0.unwrap();
    assert_exact_denies(&settings, &main, &main.join("tools/in.sh"));
}

/// The grammar covers only `command` run by bash: `args` (even empty) and any
/// other `shell` refuse. trace:BUG-2911 | ai:claude
#[test]
fn bug_2911_hook_entry_with_args_or_a_non_bash_shell_refuses_launch() {
    for (entry, refuses) in [
        (
            r#"{"command":"/usr/bin/timeout","args":["5","tools/x.sh"]}"#,
            true,
        ),
        (r#"{"command":"/usr/bin/true","args":[]}"#, true),
        (r#"{"command":"/usr/bin/true","args":null}"#, true),
        (r#"{"command":"/usr/bin/true","shell":"powershell"}"#, true),
        (r#"{"command":"/usr/bin/true","shell":"bash"}"#, false),
    ] {
        let (_tmp, main) = fixture(|main| {
            let settings = format!(r#"{{"hooks":{{"Stop":[{{"hooks":[{entry}]}}]}}}}"#);
            std::fs::write(main.join(".claude/settings.json"), settings).unwrap();
        });
        let error = launch(&main).0.err().map(|e| format!("{e:#}"));
        assert_eq!(error.is_some(), refuses, "{entry}: {error:?}");
        let why = "launch refused: hook entry with `args` or a `shell` other than bash";
        assert!(error.is_none_or(|e| e.contains(why)), "{entry}");
    }
}

#[test]
fn bug_2976_empty_settings_files_launch_and_stay_denied() {
    let names = [".claude/settings.json", ".claude/settings.local.json"];
    let (_tmp, main) = fixture(|m| {
        std::fs::write(m.join(names[0]), "").unwrap();
        std::fs::write(m.join(names[1]), "").unwrap();
    });
    let settings = launch(&main).0.unwrap();
    names.map(|n| assert_denied(&settings, &main, &main.join(n), &main.join(n)));
}

#[cfg(unix)]
#[test]
fn bug_2976_settings_link_to_an_empty_file_launches_with_both_denied() {
    let (_tmp, main) = fixture(|main| {
        std::fs::write(main.join("empty.json"), "").unwrap();
        std::os::unix::fs::symlink("../empty.json", main.join(".claude/settings.local.json"))
            .unwrap();
    });
    let settings = launch(&main).0.unwrap();
    [".claude/settings.local.json", "empty.json"]
        .map(|n| assert_denied(&settings, &main, &main.join(n), &main.join(n)));
}

#[test]
fn bug_2976_whitespace_or_partial_settings_still_refuse() {
    for text in [" ", "\n", "{"] {
        let file = |m: &Path| m.join(".claude/settings.json");
        let (_tmp, main) = fixture(|m| std::fs::write(file(m), text).unwrap());
        let error = format!("{:#}", launch(&main).0.unwrap_err());
        let shown = format!("refused: {}: EOF", file(&main).display());
        assert!(error.contains(&shown), "{text:?}: {error}");
    }
}

/// An empty settings.json ends only its own check: settings.local.json is
/// still read, its hooks denied and its malformed text refused.
/// trace:BUG-2976 | ai:claude
#[test]
fn bug_2976_empty_first_file_does_not_hide_the_local_one() {
    let (_tmp, main) = fixture(|m| {
        std::fs::write(m.join(".claude/settings.json"), "").unwrap();
        std::fs::create_dir(m.join("tools")).unwrap();
        std::fs::write(m.join("tools/local.sh"), "").unwrap();
        write_hooks_in(
            m,
            "settings.local.json",
            &["$CLAUDE_PROJECT_DIR/tools/local.sh"],
        );
    });
    let settings = launch(&main).0.unwrap();
    assert_exact_denies(&settings, &main, &main.join("tools/local.sh"));
    let local = |m: &Path| m.join(".claude/settings.local.json");
    let (_tmp, main) = fixture(|m| {
        std::fs::write(m.join(".claude/settings.json"), "").unwrap();
        std::fs::write(local(m), "{").unwrap();
    });
    let error = format!("{:#}", launch(&main).0.unwrap_err());
    let shown = format!("refused: {}: EOF", local(&main).display());
    assert!(error.contains(&shown), "{error}");
}
/// BUG-2985: missing or linked host hooks refuse; others unchanged. trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_claude_checks_host_hooks() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use crate::contained_boundary::hook_overlap_refusal as refusal;
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    crate::test_git::commit_fixture(&home);
    let err = launch(&home).0.unwrap_err().to_string();
    assert_eq!(err, refusal(&home, &home.join(".config/aida/hooks")));
    let (_tmp, main) = fixture(|main| std::fs::create_dir(main.join("cfg")).unwrap());
    let settings = launch(&main).0.unwrap();
    assert!(writable(&settings, &main, &main.join("src/a.rs")));
    std::os::unix::fs::symlink(main.join("cfg"), home.join(".config")).unwrap();
    let err = launch(&main).0.unwrap_err().to_string();
    assert_eq!(err, refusal(&main, &main.join("cfg/aida/hooks")));
    let _cwd = crate::session::contained_cwd_seam::pin(&home);
    let claude = crate::session::HeadlessVendor::Claude;
    let resume = crate::session::compose_headless_command_for;
    let (_, args) = resume(None, claude, "p", "sid", false, None, None, true).unwrap();
    let has = |flag: &str| args.join(" ").contains(flag);
    assert!(has("--resume sid") && has("--permission-mode bypassPermissions"));
    assert!(!has("sandbox"), "{args:?}");
}
/// BUG-2985: a resume checks its cwd outside Git. trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_claude_resume_checks_its_cwd() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use crate::contained_boundary::hook_overlap_refusal as refusal;
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    assert!(crate::session::contained_session_write_roots_from(&home).is_empty());
    let (agent, id) = ("claude".to_string(), "sid".to_string());
    let target = crate::session::ResumeTarget {
        agent,
        id,
        worktree: Some(home.clone()),
    };
    let launcher = tempfile::tempdir().unwrap();
    let err = crate::session::build_contained_resume_command(&target, launcher.path());
    let want = refusal(&home, &home.join(".config/aida/hooks"));
    assert_eq!(err.unwrap_err().to_string(), want);
}
/// BUG-2985: ambient Claude flags check the session folder, outside Git too. trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_ambient_claude_checks_its_session_folder() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    let cwd = home.join(".config");
    std::fs::create_dir(&cwd).unwrap();
    let _cwd = crate::session::contained_cwd_seam::pin(&cwd);
    let err = crate::session::claude_contained_flags(None).unwrap_err();
    let want = crate::contained_boundary::hook_overlap_refusal(&cwd, &cwd.join("aida/hooks"));
    assert_eq!(err.to_string(), want);
}
/// BUG-2985: a headless resume checks the child's worktree. trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_headless_resume_checks_its_worktree() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    let cwd = home.join(".config");
    std::fs::create_dir(&cwd).unwrap();
    let resume = crate::session::claude_headless_resume_args_with_posture;
    let err = resume(None, "p", "sid", Some(&cwd)).unwrap_err();
    let want = crate::contained_boundary::hook_overlap_refusal(&cwd, &cwd.join("aida/hooks"));
    assert_eq!(err.to_string(), want);
}
/// BUG-2985: both builders check the folder a relative or `..` spelling names. trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_builders_resolve_relative_folders() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    assert_eq!(
        std::fs::canonicalize(".").unwrap(),
        home,
        "relative to home"
    );
    let (child, over) = (home.join("child"), home.join(".config"));
    for dir in [&child, &over] {
        std::fs::create_dir_all(dir).unwrap();
        crate::test_git::commit_fixture(dir);
    }
    let resume = crate::session::claude_headless_resume_args_with_posture;
    let want = crate::contained_boundary::hook_overlap_refusal(&over, &over.join("aida/hooks"));
    for (dir, name) in [(&child, "child"), (&over, ".config")] {
        for given in [PathBuf::from(name), dir.join("..").join(name)] {
            let fresh = crate::session::claude_contained_flags_for(None, &given);
            for got in [fresh, resume(None, "p", "sid", Some(&given))] {
                if dir == &over {
                    assert_eq!(got.unwrap_err().to_string(), want, "{}", given.display());
                } else if let Err(e) = got {
                    // The fresh write roots keep the `..` spelling: refused later.
                    let later = format!("{}/.git cannot be denied exactly", given.display());
                    assert!(given.is_absolute() && e.to_string().contains(&later), "{e}");
                }
            }
        }
    }
}
