// trace:BUG-3141 | ai:codex
use super::{cli, fs, git, project, Path};

const SHARED: [&str; 3] = [
    ".aida/reserved-paths.toml",
    ".aida/review-rules.toml",
    ".aida/regen-check-map.toml",
];

const OLD: &str = ".aida-store/\n\
    .aida-store\n\
    .aida/*\n\
    !.aida/config.toml\n\
    !.aida/aliases.toml\n\
    !.aida/project.toml\n\
    !.aida/discipline/\n\
    !.aida/discipline/**\n\
    CLAUDE.local.md\n\
    .claude/rules/aida-specs/\n\
    docs/plans/_draft/\n\
    .claude/settings.local.json\n\
    .agents/hooks/\n\
    .agents/hooks.json\n";

fn check(root: &Path, path: &str, ignored: bool) {
    git(
        root,
        &format!("check-ignore --no-index -- {path}"),
        if ignored { 0 } else { 1 },
    );
}

#[test]
fn bug_3141_fresh_init() {
    let (_home, root) = project();
    for path in SHARED {
        check(&root, path, false);
        if !root.join(path).exists() {
            fs::write(root.join(path), "").unwrap();
        }
        git(&root, &format!("add -- {path}"), 0);
    }
    for path in [
        ".aida/agents.toml",
        ".aida/cache.db",
        ".aida/launch-profile.toml",
    ] {
        check(&root, path, true);
        if !root.join(path).exists() {
            fs::write(root.join(path), "").unwrap();
        }
        git(&root, &format!("add -- {path}"), 1);
    }
}

#[test]
fn bug_3141_upgrade_twice() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    fs::write(&path, OLD).unwrap();
    git(&root, "add .gitignore .aida/config.toml", 0);
    git(&root, "-c user.name=t -c user.email=t@e commit -qm old", 0);
    let before = git(&root, "log --format=%H", 0);
    let out = cli(&root, "init").0;
    assert!(out.contains("updated .gitignore"), "{out}");
    let updated = fs::read_to_string(&path).unwrap();
    assert!(updated.starts_with(OLD));
    for name in SHARED {
        check(&root, name, false);
        assert_eq!(updated.matches(&format!("!{name}\n")).count(), 1);
    }
    let report = cli(&root, "doctor check uncommitted-scaffold --json").0;
    assert!(
        report.contains(".gitignore (differs from HEAD)"),
        "{report}"
    );
    assert!(!cli(&root, "init").0.contains(".gitignore"));
    assert_eq!(fs::read_to_string(path).unwrap(), updated);
    assert_eq!(git(&root, "log --format=%H", 0), before);
}

#[test]
fn bug_3141_named_rules() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    let old = format!("{OLD}!.aida/reserved-paths.toml\n.aida/review-rules.toml");
    fs::write(&path, &old).unwrap();
    cli(&root, "init");
    check(&root, SHARED[0], false);
    check(&root, SHARED[1], true);
    check(&root, SHARED[2], false);
    let updated = fs::read_to_string(path).unwrap();
    assert!(updated.starts_with(&old));
    assert_eq!(updated.matches("!.aida/reserved-paths.toml").count(), 1);
    assert!(!updated.contains("!.aida/review-rules.toml"));
}

/// What belongs to one computer or one clone; a folder counts as a whole.
const LOCAL: [&str; 5] = [
    ".aida/agents.toml",                    // Launch defaults of this machine.
    ".aida/capabilities.local.toml",        // The tools found on this machine.
    ".aida/launch-profile.toml",            // How this clone starts its agents.
    ".aida/cache-db/",                      // Rebuilt from the store.
    ".aida/upstream-report-notice-version", // Which notice was shown here.
];

/// Every file a real first init leaves below `.aida/`, not a list of ours.
#[test]
fn bug_3141_every_init_file() {
    let (_home, root) = project();
    let mut folders = vec![root.join(".aida")];
    let mut seen = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
                continue;
            }
            let path = entry.path();
            let path = path.strip_prefix(&root).unwrap().to_str().unwrap();
            let local = LOCAL
                .iter()
                .any(|l| path == *l || l.ends_with('/') && path.starts_with(l));
            check(&root, path, local);
            seen.push(path.to_owned());
        }
    }
    for path in [".aida/project.toml", ".aida/config.toml", SHARED[0]] {
        assert!(seen.iter().any(|s| s == path), "{path}: {seen:?}");
    }
}

/// `scaffold apply` appends the whole block: a file the person named stays theirs.
#[test]
fn bug_3141_scaffold_apply() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    let fresh = fs::read_to_string(&path).unwrap();
    for (line, named) in [
        ("review-rules.toml\n", 1),
        ("**/regen-check-map.toml", 2),
        (".aida/reserved-paths.toml\n", 0),
    ] {
        fs::write(&path, line).unwrap();
        let out = cli(&root, "scaffold apply").0;
        assert!(out.contains("added the rule for .aida"), "{out}");
        for (i, name) in SHARED.iter().enumerate() {
            check(&root, name, i == named);
        }
        let now = fs::read_to_string(&path).unwrap();
        let without = fresh.replace(&format!("!{}\n", SHARED[named]), "");
        assert_eq!(now, format!("{}\n{without}", line.trim_end()));
    }
    fs::write(&path, "target/\n").unwrap();
    cli(&root, "scaffold apply");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("target/\n{fresh}")
    );
}

#[test]
fn bug_3141_user_names() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    for name in ["review-rules.toml", "**/review-rules.toml"] {
        fs::write(&path, format!("{OLD}{name}\n")).unwrap();
        cli(&root, "init");
        let updated = fs::read_to_string(&path).unwrap();
        for file in SHARED {
            check(&root, file, file == SHARED[1]);
            assert_eq!(updated.contains(&format!("!{file}")), file != SHARED[1]);
        }
    }
}

#[test]
fn bug_3141_comment() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    fs::write(&path, format!("{OLD}# keep {}\n", SHARED[2])).unwrap();
    cli(&root, "init");
    check(&root, SHARED[2], false);
    assert!(fs::read_to_string(path)
        .unwrap()
        .contains("!.aida/regen-check-map.toml"));
}

#[test]
fn bug_3141_first_user_name() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("repo");
    fs::create_dir(&root).unwrap();
    git(&root, "init -q", 0);
    fs::write(root.join(".gitignore"), "review-rules.toml\n").unwrap();
    cli(
        &root,
        "init --git-init --footprint full --no-hooks --agent claude",
    );
    check(&root, SHARED[1], true);
}

#[test]
fn bug_3141_hand_written() {
    let (_home, root) = project();
    let path = root.join(".gitignore");
    fs::write(&path, super::RULE).unwrap();
    cli(&root, "init");
    let updated = fs::read_to_string(&path).unwrap();
    assert!(updated.starts_with(super::RULE));
    for file in SHARED {
        check(&root, file, false);
        assert_eq!(updated.matches(&format!("!{file}\n")).count(), 1);
    }
    cli(&root, "init");
    assert_eq!(fs::read_to_string(path).unwrap(), updated);
}

fn unchanged(initial: Option<&str>, protected: bool) {
    use std::os::unix::fs::PermissionsExt;
    let (_home, root) = project();
    let path = root.join(".gitignore");
    if let Some(content) = initial {
        fs::write(&path, content).unwrap();
    }
    if protected {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        if fs::OpenOptions::new().append(true).open(&path).is_ok() {
            return;
        }
    }
    let before = fs::read(&path).unwrap();
    let (out, err) = cli(&root, "init");
    assert_eq!(fs::read(path).unwrap(), before);
    let messages = format!("{out}\n{err}");
    if initial == Some(OLD) {
        assert_eq!(messages.matches(".gitignore").count(), 1);
        let line = messages.lines().find(|l| l.contains(".gitignore")).unwrap();
        assert!(line.contains("Permission denied"), "{line}");
        for file in SHARED {
            assert!(line.contains(&format!("!{file}")), "{line}");
        }
    } else {
        assert!(!messages.contains(".gitignore"), "{messages}");
    }
}

#[test]
fn bug_3141_complete_read_only() {
    unchanged(None, true);
}

#[test]
fn bug_3141_incomplete_read_only() {
    unchanged(Some(OLD), true);
}

#[test]
fn bug_3141_directory() {
    unchanged(Some(".aida/\n"), false);
}

/// Long lines and many lines pass by and nothing of them is kept; a name counts
/// with any number of blanks around it. The answer is that of the whole text.
// trace:BUG-3141 | ai:claude
#[test]
fn bug_3141_long_and_many_lines() {
    use super::super::{has_aida_runtime_deny_pattern, named_lines, shared_entries};
    let (_home, root) = project();
    let path = root.join(".gitignore");
    let mut comment = vec![b'#'];
    comment.resize(3 << 20, 0xff);
    let many: String = (0..=1 << 17).map(|n| format!(".aida/x{n}\n")).collect();
    let (few, far) = (" ".repeat(256), " ".repeat(3 << 20));
    for name in ["review-rules.toml", ".aida/review-rules.toml"] {
        for (what, before, line, ignored) in [
            ("a long comment", &comment[..], name.to_string(), true),
            ("many lines", many.as_bytes(), name.to_string(), true),
            ("blanks behind", b"", format!("{name}{few}"), true),
            ("blanks in front", b"", format!("{few}{name}"), false),
            ("many blanks", b"", format!("{name}{far}"), true),
            ("many blanks in front", b"", format!("{far}{name}"), false),
            ("a longer line", b"", format!("{name}{few}{name}"), false),
        ] {
            for (command, rule) in [("scaffold apply", ".aida/cache.db"), ("init", ".aida/*")] {
                for end in ["", "\n"] {
                    let case = format!("{command}, {what}, {name}, {end:?}");
                    let rest = format!("\n{rule}\n{line}{end}");
                    let old = [before, rest.as_bytes()].concat();
                    fs::write(&path, &old).unwrap();
                    let (kept, ended) = named_lines(&mut fs::File::open(&path).unwrap()).unwrap();
                    let whole = String::from_utf8_lossy(&old);
                    assert_eq!(shared_entries(&kept), shared_entries(&whole), "{case}");
                    assert_eq!(
                        (has_aida_runtime_deny_pattern(&kept), ended, kept.len() < 64),
                        (command == "init", !end.is_empty(), true),
                        "{case}"
                    );
                    if name.starts_with('.') || end.is_empty() {
                        continue; // The commands themselves: once per kind of file.
                    }
                    cli(&root, command);
                    let now = fs::read(&path).unwrap();
                    assert!(now.starts_with(&old) && now.len() > old.len(), "{case}");
                    let named = shared_entries(&whole) != shared_entries("");
                    assert_eq!(named, what != "a longer line", "{case}");
                    if named {
                        let block = String::from_utf8_lossy(&now[old.len()..]).into_owned();
                        assert!(!block.contains("!.aida/review-rules.toml"), "{case}");
                    }
                    if ignored {
                        check(&root, SHARED[1], true);
                    }
                    check(&root, SHARED[0], false);
                    check(&root, ".aida/agents.toml", true);
                }
            }
        }
    }
}
