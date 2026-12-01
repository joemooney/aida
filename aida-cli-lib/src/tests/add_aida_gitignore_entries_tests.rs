use super::*;
use tempfile::TempDir;

/// Fresh project (no .gitignore) → file is created with both blocks.
/// Returns Ok(false) per the contract (a brand-new file isn't an
// "update"). trace:BUG-73 | ai:claude
#[test]
fn creates_gitignore_with_both_blocks() {
    let tmp = TempDir::new().unwrap();
    let updated = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(!updated, "creation isn't an update");
    let content = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(content.contains(".aida-store/"), "{}", content);
    assert!(has_aida_runtime_deny_pattern(&content), "{}", content);
    assert!(content.contains("!.aida/config.toml"), "{}", content);
    assert!(content.contains("!.aida/discipline/"), "{}", content);
    assert!(content.contains("!.aida/discipline/**"), "{}", content);
    // trace:BUG-484 — the per-user MCP-trust file must be gitignored so a
    // committed pre-approval can't become a clone-attack vector.
    assert!(
        content.contains(".claude/settings.local.json"),
        "{}",
        content
    );
    // trace:TASK-1744 | ai:antigravity
    assert!(content.contains(".agents/hooks/"), "{}", content);
    assert!(content.contains(".agents/hooks.json"), "{}", content);
}

// A posture backup beside the Codex config is ignored, so the scaffold
// commit (which stages `.codex`) never takes it, in a fresh or an existing
// .gitignore. trace:STORY-2838 | ai:claude
#[test]
fn ignores_codex_posture_backup_fresh_and_appended() {
    for existing in [None, Some(".claude/settings.local.json\n")] {
        let tmp = TempDir::new().unwrap();
        if let Some(body) = existing {
            std::fs::write(tmp.path().join(".gitignore"), body).unwrap();
        }
        add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
        let ok = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(tmp.path())
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(ok(&["init", "-q"]));
        assert!(ok(&["check-ignore", "-q", ".codex/config.toml.bak"]));
        assert!(!ok(&["check-ignore", "-q", ".codex/config.toml"]));
    }
}

/// Existing .gitignore that already covers all AIDA blocks (store,
/// runtime, project-manifest allow-line, CLAUDE.local.md,
/// rules/aida-specs/, docs/plans/_draft/, settings.local.json, .agents/hooks/, .agents/hooks.json) → no write,
/// returns Ok(false). The third block (CLAUDE.local.md) was added in commit
/// bf50e7c0 for TASK-572. The fourth (.claude/rules/aida-specs/) by SPIKE-31.
/// The fifth (docs/plans/_draft/) by TASK-383. The sixth
/// (settings.local.json) by BUG-484. The seventh (!.aida/project.toml) by
/// STORY-781 — note it must be its OWN block rather than a line inside the
/// runtime block, because that block is only written when `.aida/*` is
/// absent, so an already-initialized project would never receive it.
// trace:BUG-73 trace:TASK-572 trace:SPIKE-31 trace:TASK-383 trace:BUG-484
// trace:STORY-781 trace:TASK-1744 | ai:claude
#[test]
fn idempotent_when_both_blocks_present() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".gitignore");
    let original = "target/\n.aida-store/\n.aida/*\n!.aida/config.toml\n!.aida/discipline/\n!.aida/discipline/**\n!.aida/project.toml\nCLAUDE.local.md\n.claude/rules/aida-specs/\ndocs/plans/_draft/\n.claude/settings.local.json\n.agents/hooks/\n.agents/hooks.json\n.codex/*.bak\n";
    std::fs::write(&path, original).unwrap();
    let updated = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(
        !updated,
        "all eight blocks already present → expected no append"
    );
    let content = std::fs::read_to_string(&path).unwrap();
    assert_eq!(content, original);
}

#[test]
fn appends_discipline_pack_allow_line_when_missing() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".gitignore");
    let original = "target/\n.aida-store/\n.aida-store\n.aida/*\n!.aida/config.toml\n!.aida/project.toml\nCLAUDE.local.md\n.claude/rules/aida-specs/\ndocs/plans/_draft/\n.claude/settings.local.json\n";
    std::fs::write(&path, original).unwrap();
    let updated = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(updated, "missing discipline allow-line -> expected append");
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains("!.aida/discipline/"), "{content}");
    assert!(content.contains("!.aida/discipline/**"), "{content}");
    assert_eq!(
        content.matches(".aida/*").count(),
        1,
        "must not re-append the runtime deny block:\n{content}"
    );
}

/// .gitignore lacking only the project-manifest allow-line → that block is
/// appended. This is the upgrade path for every project initialized before
/// STORY-781: without it the manifest is silently gitignored and never
/// reaches a second clone.
// trace:STORY-781 | ai:claude
#[test]
fn appends_project_manifest_allow_line_when_missing() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".gitignore");
    let original = "target/\n.aida-store/\n.aida-store\n.aida/*\n!.aida/config.toml\nCLAUDE.local.md\n.claude/rules/aida-specs/\ndocs/plans/_draft/\n.claude/settings.local.json\n";
    std::fs::write(&path, original).unwrap();
    let updated = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(updated, "missing allow-line → expected append");
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains("!.aida/project.toml"), "{content}");
    assert_eq!(
        content.matches(".aida/*").count(),
        1,
        "must not re-append the runtime deny block:\n{content}"
    );
}

/// .gitignore lacking only the settings.local.json block → that block is
// appended (and only that one). trace:BUG-484 | ai:claude
#[test]
fn appends_settings_local_when_missing() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".gitignore");
    let original = "target/\n.aida-store/\n.aida-store\n.aida/*\n!.aida/config.toml\n!.aida/project.toml\nCLAUDE.local.md\n.claude/rules/aida-specs/\ndocs/plans/_draft/\n";
    std::fs::write(&path, original).unwrap();
    let updated = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(
        updated,
        "settings.local.json block missing → expected append"
    );
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains(".claude/settings.local.json"));
    // Idempotent on a second pass.
    let updated2 = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(!updated2, "second pass should be a no-op");
}

/// Legacy .gitignore (has `.aida-store/` but pre-BUG-73 per-file ignores)
/// → the deny block is appended; the old per-file lines are left in place
/// (harmless but redundant). Migration path for existing projects.
// trace:BUG-73 | ai:claude
#[test]
fn appends_deny_block_when_only_legacy_per_file_entries() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".gitignore");
    std::fs::write(
        &path,
        "target/\n.aida-store/\n.aida/session-env.sh\n.aida/sessions/\n",
    )
    .unwrap();
    let updated = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(updated, "deny block missing → expected an append");
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(has_aida_runtime_deny_pattern(&content));
    assert!(content.contains("!.aida/config.toml"));
    // Legacy entries preserved
    assert!(content.starts_with("target/\n.aida-store/\n.aida/session-env.sh\n"));
}

/// .gitignore exists but no AIDA blocks → both get appended.
// trace:BUG-73 | ai:claude
#[test]
fn appends_both_when_neither_present() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".gitignore");
    std::fs::write(&path, "target/\n").unwrap();
    let updated = add_aida_gitignore_entries(tmp.path(), ".aida-store").unwrap();
    assert!(updated);
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains(".aida-store/"));
    assert!(has_aida_runtime_deny_pattern(&content));
    assert!(content.contains("!.aida/config.toml"));
}

/// Detection helper: matches a bare `.aida/*` line, ignores comments
/// that mention the string, ignores leading/trailing whitespace.
// trace:BUG-73 | ai:claude
#[test]
fn deny_pattern_detection() {
    assert!(has_aida_runtime_deny_pattern(".aida/*\n"));
    assert!(has_aida_runtime_deny_pattern("foo\n  .aida/*  \nbar\n"));
    assert!(!has_aida_runtime_deny_pattern("# .aida/* is a comment\n"));
    assert!(!has_aida_runtime_deny_pattern(".aida/session-env.sh\n"));
    assert!(!has_aida_runtime_deny_pattern(""));
}
