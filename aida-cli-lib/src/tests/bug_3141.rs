// trace:BUG-3141 | ai:codex
use super::{cli, fs, git, project, Path};
use aida_core::scaffolding::{ScaffoldConfig, Scaffolder};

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

#[test]
fn bug_3141_preview() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("repo");
    fs::create_dir(&root).unwrap();
    git(&root, "init -q", 0);
    crate::add_aida_gitignore_entries(&root, ".aida-store").unwrap();
    let mut scaffold = Scaffolder::new(root.clone(), ScaffoldConfig::default());
    let preview = scaffold.preview(&aida_core::RequirementsStore::default());
    let local = [
        ".aida/agents.toml",         // Launch defaults for this machine.
        ".aida/launch-profile.toml", // Per clone.
    ];
    for artifact in preview.artifacts {
        if artifact.path.starts_with(".aida") {
            let path = artifact.path.to_str().unwrap();
            check(&root, path, local.contains(&path));
        }
    }
}
